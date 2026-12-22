use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use longhorn_git_workspace::{Git, GitCredential, GitFailure, GitFailureCode, GitPolicy};
use longhorn_redact::{RedactionRules, Redactor};
use nucleus_core::{Head, Identity};
use nucleus_forge::Branches;
use nucleus_hosts::{Binding, HostError};
use nucleus_store::{RepositorySettings, StorageError, TestTempPlacement};
use nucleus_work::{Checkout, WorkError};

use crate::{Service, ServiceError, State, volume::Limit};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ProjectRoute {
    pub(super) project_id: String,
    pub(super) checkout: PathBuf,
    registered_base: String,
    pub(super) host_project: String,
    pub(super) slots: Option<u32>,
    pub(super) repositories: Vec<String>,
    pub(super) require_up_to_date_base: bool,
    pub(super) pre_merge_check: Option<String>,
    pub(super) test_temp: TestTempPlacement,
    pub(super) reuse_checkout_folders: bool,
}

impl ProjectRoute {
    pub(super) fn allows_retirement(&self, state: &State, identity: &Identity) -> bool {
        state.dispatch_mode() == nucleus_store::DispatchMode::Running
            && state
                .settings
                .project_for_task(identity)
                .is_some_and(|(id, _, repo)| {
                    id == self.project_id
                        && repo.path == self.checkout
                        && repo.base == self.registered_base
                        && repo.host_project.as_deref() == Some(&self.host_project)
                })
    }

    pub(super) fn binding(&self, checkout: &Checkout<'_>) -> Result<Binding, ServiceError> {
        if checkout.repository() != self.checkout {
            return Err(HostError::binding().into());
        }
        self.thread_binding(checkout.path(), checkout.branch())
    }

    pub(super) fn thread_binding(
        &self,
        path: &Path,
        branch: &str,
    ) -> Result<Binding, ServiceError> {
        Ok(Binding {
            project_id: self.host_project.clone(),
            worktree_path: path.to_str().ok_or(ServiceError::Project)?.into(),
            branch: branch.into(),
            unprepared: None,
        })
    }
}

impl Service {
    /// The local T3 ACP provider running the Rust session agent.
    pub(super) fn acp_provider(&self) -> &str {
        &self.acp_provider
    }

    /// Every stored task is in the registry's scope when its ID is well formed.
    #[expect(clippy::unused_self, reason = "task reads ask the service")]
    pub(super) fn task_scope(&self, identity: &Identity) -> Result<(), ServiceError> {
        let id = &identity.id;
        if id.len() > 64
            && let Some((parent, shard)) = id.rsplit_once("-s")
            && shard.len() <= 2
            && shard.bytes().all(|byte| byte.is_ascii_digit())
            && shard.parse::<u8>().is_ok_and(|index| index < 32)
        {
            // Admission still applies the regular limit to public task IDs.
            return check_task_id(parent);
        }
        check_task_id(id)
    }

    /// The registered repository and project which own a task's origin and base.
    pub(super) fn resolve_project(
        &self,
        state: &State,
        identity: &Identity,
    ) -> Result<ProjectRoute, ServiceError> {
        self.task_scope(identity)?;
        let (id, project, repo) = state
            .settings
            .project_for_task(identity)
            .ok_or(ServiceError::Project)?;
        Ok(ProjectRoute {
            project_id: id.into(),
            checkout: repo.path.clone(),
            registered_base: repo.base.clone(),
            host_project: repo.host_project.clone().ok_or(ServiceError::Project)?,
            slots: (!project.archived).then(|| state.settings.project_slots(id)),
            repositories: project
                .repositories
                .iter()
                .map(|repo| repo.origin.clone())
                .collect(),
            require_up_to_date_base: project.require_up_to_date_base,
            pre_merge_check: project.pre_merge_check.clone(),
            test_temp: project.test_temp,
            reuse_checkout_folders: project.reuse_checkout_folders,
        })
    }

    /// Resolve a task's checkout path from its durable record, falling back to
    /// the deterministic `ns-<task>` path for tasks without a record.
    pub(super) fn task_checkout_path_in(
        &self,
        state: &State,
        repository: &str,
        task_id: &str,
    ) -> PathBuf {
        state
            .store
            .task_checkout_path(task_id)
            .ok()
            .flatten()
            .unwrap_or_else(|| {
                nucleus_work::checkout_path(self.storage.work().path(), repository, task_id)
            })
    }

    /// Async version of [`Self::task_checkout_path_in`].
    pub(super) async fn task_checkout_path(
        &self,
        repository: &str,
        task_id: &str,
    ) -> Result<PathBuf, ServiceError> {
        let recorded = self.state.lock().await.store.task_checkout_path(task_id)?;
        Ok(recorded.unwrap_or_else(|| {
            nucleus_work::checkout_path(self.storage.work().path(), repository, task_id)
        }))
    }

    /// Construct a [`Checkout`] using the task's recorded path when present.
    pub(super) fn task_checkout_in<'a>(
        &self,
        worktrees: &'a nucleus_work::Worktrees<'a>,
        state: &State,
        route_checkout: &Path,
        repository: &str,
        task_id: &str,
    ) -> Result<Checkout<'a>, ServiceError> {
        let path = self.task_checkout_path_in(state, repository, task_id);
        Ok(worktrees.registered_at(route_checkout, path, task_id)?)
    }

    /// Async version of [`Self::task_checkout_in`].
    pub(super) async fn task_checkout<'a>(
        &self,
        worktrees: &'a nucleus_work::Worktrees<'a>,
        route_checkout: &Path,
        repository: &str,
        task_id: &str,
    ) -> Result<Checkout<'a>, ServiceError> {
        let path = self.task_checkout_path(repository, task_id).await?;
        Ok(worktrees.registered_at(route_checkout, path, task_id)?)
    }

    pub(super) async fn project_for(
        &self,
        identity: &Identity,
    ) -> Result<ProjectRoute, ServiceError> {
        let state = self.state.lock().await;
        self.resolve_project(&state, identity)
    }

    /// Resolve a task's project route, attempting deferred T3 host binding for
    /// registered-but-unbound repositories (such as MCP-admitted tasks).
    pub(super) async fn ensure_project_route(
        &self,
        identity: &Identity,
    ) -> Result<ProjectRoute, ServiceError> {
        match self.project_for(identity).await {
            Ok(route) => Ok(route),
            Err(ServiceError::Project)
                if self
                    .state
                    .lock()
                    .await
                    .has_unbound_registered_repository(identity) =>
            {
                if self.try_bind_deferred_project(identity).await? {
                    self.project_for(identity).await
                } else {
                    Err(ServiceError::DeferredRepositoryBinding)
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Attempt to bind a registered repository's `host_project` from T3's project
    /// snapshot when it was admitted before T3 discovered the checkout.
    pub(super) async fn try_bind_deferred_project(
        &self,
        identity: &Identity,
    ) -> Result<bool, ServiceError> {
        let (project_id, origin, checkout) = {
            let state = self.state.lock().await;
            let Some((project_id, project, repo)) = state.settings.project_for_task(identity)
            else {
                return Ok(false);
            };
            if project.archived {
                return Ok(false);
            }
            if repo.host_project.is_some() {
                return Ok(true);
            }
            (
                project_id.to_owned(),
                repo.origin.clone(),
                repo.path.clone(),
            )
        };
        let Ok(nucleus_hosts::RepositoryProject::Found(host_project, native)) =
            self.host.repository_project(&origin, &checkout).await
        else {
            return Ok(false);
        };
        let _projects = self.project_writes.write().await;
        let mut state = self.state.lock().await;
        if let Some((_, _, repo)) = state.settings.project_for_task(identity)
            && repo.host_project.is_some()
        {
            return Ok(true);
        }
        if state.has_native_project(&host_project) {
            return Ok(false);
        }
        let before = self.settings.read::<nucleus_store::Projects>()?;
        if state.settings.projects.as_ref() != Some(&before.value) {
            return Ok(false);
        }
        self.publish_projects(
            &mut state,
            &before.revision,
            "Nucleus",
            "Bound T3 checkout before dispatch",
            |registry| {
                let repo = registry
                    .projects
                    .get_mut(&project_id)
                    .filter(|project| !project.archived)
                    .and_then(|project| {
                        project
                            .repositories
                            .iter_mut()
                            .find(|repo| repo.origin == origin && repo.host_project.is_none())
                    })
                    .ok_or(StorageError::SettingsConflict)?;
                repo.host_project = Some(host_project.clone());
                repo.host_project_title = crate::enrollment::host_project_title(native.title);
                Ok(())
            },
        )?;
        Ok(true)
    }
}

impl State {
    pub(super) fn has_unbound_registered_repository(&self, identity: &Identity) -> bool {
        self.settings
            .project_for_task(identity)
            .is_some_and(|(_, project, repo)| !project.archived && repo.host_project.is_none())
    }
}

impl Service {
    pub(super) async fn verify_route(
        &self,
        identity: &Identity,
        route: &ProjectRoute,
    ) -> Result<Head, ServiceError> {
        self.verify_registered_checkout(identity, &route.checkout, &route.registered_base)
            .await
    }

    pub(super) async fn verify_registered_checkout(
        &self,
        identity: &Identity,
        checkout: &Path,
        base: &str,
    ) -> Result<Head, ServiceError> {
        let repository = identity.repository.clone();
        let checkout = checkout.to_owned();
        let base = base.to_owned();
        let git = self.git.clone();
        let (work, scratch) = (self.storage.work().clone(), self.storage.scratch().clone());
        let verify = move |_| {
            verify_repository(&repository, &checkout, &base, &git).or_else(|refused| {
                // A refusal with the volume or checkout unavailable says nothing
                // about the project.
                work.verify().map_err(WorkError::from)?;
                scratch.verify().map_err(WorkError::from)?;
                if !checkout.is_dir() {
                    return Err(WorkError::from(StorageError::VolumeUnavailable).into());
                }
                Err(refused)
            })
        };
        self.volume
            .run(
                &identity.id,
                "verifying the project checkout",
                Limit::Check,
                verify,
            )
            .await
            .map_err(WorkError::from)?
    }

    pub(super) async fn verify_linked_checkout(
        &self,
        owner: &str,
        project: PathBuf,
        checkout: PathBuf,
    ) -> Result<bool, ServiceError> {
        let git = self.git.clone();
        self.volume
            .run(
                owner,
                "verifying a linked checkout",
                Limit::Check,
                move |_| linked_checkout(&project, &checkout, &git),
            )
            .await
            .map_err(|error| match error {
                StorageError::VolumeBusy => ServiceError::from(WorkError::from(error)),
                _ => HostError::Uncertain.into(),
            })?
            .map_err(ServiceError::from)
    }

    pub(super) async fn check_project_route(
        &self,
        identity: &Identity,
        route: &ProjectRoute,
    ) -> Result<(), ServiceError> {
        self.verify_route(identity, route).await?;
        let root = route.checkout.to_str().ok_or(ServiceError::Project)?;
        self.host.check_project(&route.host_project, root).await?;
        Ok(())
    }
}

pub(super) fn check_task_id(id: &str) -> Result<(), ServiceError> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(ServiceError::Project);
    }
    Ok(())
}

pub(super) fn verify_repository(
    repository: &str,
    checkout: &Path,
    base: &str,
    policy: &LocalGit,
) -> Result<Head, ServiceError> {
    if !checkout.is_absolute() || checkout.canonicalize()? != checkout || !checkout.is_dir() {
        return Err(ServiceError::Project);
    }
    Branches::new(repository, base, "ns-binding")?;
    let git = Git::new(policy, Redactor::new([], RedactionRules::common()));
    let identity = git
        .worktree_identity(checkout)
        .map_err(|_| ServiceError::Project)?;
    if identity.root() != checkout || identity.branch() != Some(base) {
        return Err(ServiceError::Project);
    }
    for args in [
        &["remote", "get-url", "--all", "origin"][..],
        &["remote", "get-url", "--push", "--all", "origin"][..],
    ] {
        let url = git
            .run(
                checkout,
                args,
                GitFailureCode::CommandUnavailable,
                Duration::from_secs(5),
            )
            .map_err(|_| ServiceError::Project)?;
        if !matches_origin(repository, &url) {
            return Err(ServiceError::Project);
        }
    }
    identity
        .head_oid()
        .parse()
        .map_err(|_| ServiceError::Project)
}

fn matches_origin(repository: &str, url: &str) -> bool {
    github_origin(url).is_some_and(|origin| origin.eq_ignore_ascii_case(repository))
}

fn github_origin(url: &str) -> Option<&str> {
    let url = url.strip_suffix(".git").unwrap_or(url);
    url.strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("git@github.com:"))
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
}

pub(super) fn discover_repository(
    path: PathBuf,
    policy: &LocalGit,
) -> Result<RepositorySettings, ServiceError> {
    let refused = ServiceError::PlannerEnrollmentRefused;
    if !path.is_absolute() || !path.canonicalize().is_ok_and(|root| root == path) || !path.is_dir()
    {
        return Err(refused(
            "The checkout registered in T3 is missing or is not a canonical directory.",
        ));
    }
    let git = Git::new(policy, Redactor::new([], RedactionRules::common()));
    let read = |args: &[&str], reason| {
        git.run(
            &path,
            args,
            GitFailureCode::CommandUnavailable,
            Duration::from_secs(5),
        )
        .map_err(|_| refused(reason))
    };
    let identity = git
        .worktree_identity(&path)
        .map_err(|_| refused("The checkout registered in T3 is not a Git worktree."))?;
    if identity.root() != path {
        return Err(refused("T3 must register the exact Git checkout root."));
    }
    let fetch_failure = "The T3 checkout needs one GitHub fetch URL for origin.";
    let fetch = read(&["remote", "get-url", "--all", "origin"], fetch_failure)?;
    let origin = github_origin(&fetch)
        .ok_or_else(|| refused(fetch_failure))?
        .to_ascii_lowercase();
    let push_failure = "The origin fetch and push URLs must identify the same GitHub repository.";
    let push = read(
        &["remote", "get-url", "--push", "--all", "origin"],
        push_failure,
    )?;
    if !matches_origin(&origin, &push) {
        return Err(refused(push_failure));
    }
    let default_failure = "The checkout needs a local origin/HEAD for the default branch.";
    let default = read(
        &["symbolic-ref", "refs/remotes/origin/HEAD"],
        default_failure,
    )?;
    let base = default
        .strip_prefix("refs/remotes/origin/")
        .ok_or_else(|| refused(default_failure))?;
    if identity.branch() != Some(base) {
        return Err(refused(
            "The T3 checkout must be on the repository's default branch.",
        ));
    }
    Branches::new(&origin, base, "ns-binding").map_err(|_| refused(fetch_failure))?;
    Ok(RepositorySettings {
        origin,
        path,
        base: base.into(),
        host_project: None,
        host_project_title: None,
        planner_threads: Vec::new(),
    })
}

fn linked_checkout(project: &Path, path: &Path, policy: &LocalGit) -> Result<bool, HostError> {
    if !path.is_absolute() {
        return Ok(false);
    }
    let root = match path.canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(HostError::Uncertain),
    };
    if root != path {
        return Ok(false);
    }
    let git = Git::new(policy, Redactor::new([], RedactionRules::common()));
    let checkout = git
        .worktree_identity(&root)
        .map_err(|_| HostError::Uncertain)?;
    let repository = git
        .worktree_identity(project)
        .map_err(|_| HostError::Uncertain)?;
    Ok(checkout.root() == root
        && repository.root() == project
        && checkout.same_repository(&repository))
}

#[derive(Clone)]
pub(crate) struct LocalGit(pub(crate) PathBuf);

#[cfg(test)]
pub(crate) mod git_gate {
    use std::{
        collections::BTreeMap,
        path::PathBuf,
        sync::{
            Arc, Condvar, Mutex, OnceLock,
            atomic::{AtomicUsize, Ordering},
        },
    };

    #[derive(Default)]
    pub struct Gate {
        pub entered: AtomicUsize,
        pub entered_notify: tokio::sync::Notify,
        /// Hold only this many calls. Zero holds every call until release.
        pub holds: AtomicUsize,
        /// Count and hold only Git commands with this argument.
        pub only: OnceLock<&'static str>,
        skip: usize,
        released: Mutex<bool>,
        ready: Condvar,
    }

    impl Gate {
        pub fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.ready.notify_all();
        }
    }

    fn gates() -> &'static Mutex<BTreeMap<PathBuf, Arc<Gate>>> {
        static GATES: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Gate>>>> = OnceLock::new();
        GATES.get_or_init(|| Mutex::new(BTreeMap::new()))
    }

    pub fn install(path: PathBuf) -> Arc<Gate> {
        install_after(path, 0)
    }

    pub fn install_after(path: PathBuf, skip: usize) -> Arc<Gate> {
        let gate = Arc::new(Gate {
            skip,
            ..Gate::default()
        });
        gates().lock().unwrap().insert(path, Arc::clone(&gate));
        gate
    }

    pub fn enter(path: &PathBuf, command: &std::process::Command) {
        hold(path, |only| {
            command.get_args().any(|argument| argument == only)
        });
    }

    pub fn retirement_checkpoint(path: &PathBuf, checkpoint: &str) {
        hold(path, |only| only == checkpoint);
    }

    fn hold(path: &PathBuf, matches: impl FnOnce(&str) -> bool) {
        let gate = gates().lock().unwrap().get(path).cloned();
        if let Some(gate) = gate.filter(|gate| gate.only.get().is_none_or(|only| matches(only))) {
            let earlier = gate.entered.fetch_add(1, Ordering::SeqCst);
            gate.entered_notify.notify_one();
            let holds = gate.holds.load(Ordering::SeqCst);
            if earlier < gate.skip || (holds != 0 && earlier - gate.skip >= holds) {
                return;
            }
            let released = gate.released.lock().unwrap();
            drop(
                gate.ready
                    .wait_while(released, |released| !*released)
                    .unwrap(),
            );
        }
    }
}

impl GitPolicy for LocalGit {
    fn isolate(&self, command: &mut Command) {
        #[cfg(test)]
        git_gate::enter(&self.0, command);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .envs(["TMPDIR", "TMP", "TEMP"].map(|name| (name, &self.0)));
        #[cfg(test)]
        command
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "core.fsync")
            .env("GIT_CONFIG_VALUE_0", "none");
        #[cfg(test)]
        if command.get_args().any(|arg| arg == "remove") && self.0.join("bin/git").is_file() {
            command.env(
                "PATH",
                std::env::join_paths([self.0.join("bin"), "/usr/bin".into(), "/bin".into()])
                    .expect("fixture Git path"),
            );
        }
    }

    fn credential(&self, _remote: &str) -> Result<Option<GitCredential>, GitFailure> {
        Ok(None)
    }

    fn refresh_credential(&self, _rejected: &GitCredential) -> Option<GitCredential> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use nucleus_core::{Entry, Task};
    use nucleus_forge::GitHub;
    use nucleus_hosts::{Binding, HostError};
    use nucleus_store::TaskAdmissionFacts;
    use serde_json::json;

    use super::*;
    use crate::{
        pass::DispatchTarget,
        tests::{REGISTERED_PROJECT, REPOSITORY, fixture, git, native_fixture, reservation},
    };

    #[test]
    fn both_remotes_must_name_the_repository() {
        let (_home, service) = fixture(GitHub::new("unused-fixture").expect("forge"));
        let project = service.fixture();
        let (checkout, base) = (project.checkout, project.base);
        verify_repository(&project.repository, &checkout, &base, &service.git)
            .expect("registered repository");
        let check = |git_policy: &LocalGit| {
            verify_repository("example/greeter", &checkout, &base, git_policy)
        };
        assert!(matches!(check(&service.git), Err(ServiceError::Project)));
        git(
            &checkout,
            &[
                "remote",
                "set-url",
                "origin",
                "ssh://git@github.com/example/greeter.git",
            ],
        );
        check(&service.git).expect("origin names the repository");

        git(
            &checkout,
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                "git@github.com:example/other.git",
            ],
        );
        assert!(matches!(check(&service.git), Err(ServiceError::Project)));
        git(
            &checkout,
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                "git@github.com:EXAMPLE/greeter.git",
            ],
        );
        check(&service.git).expect("both GitHub remotes identify the bound repository");
        git(
            &checkout,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/example/other.git",
            ],
        );
        assert!(matches!(check(&service.git), Err(ServiceError::Project)));
    }

    #[tokio::test]
    async fn a_stored_task_routes_only_through_its_registered_repository_and_base() {
        let (_home, service) = fixture(GitHub::new("unused-fixture").expect("forge"));
        let registered = service.fixture();
        let (task, _, _) = reservation("routed", Entry::Brief, &registered.start);
        service
            .state
            .lock()
            .await
            .store
            .create_with_facts(
                &task,
                &crate::event("fixture"),
                TaskAdmissionFacts::default(),
            )
            .expect("stored task");
        let identity = service
            .task("routed")
            .await
            .unwrap()
            .task
            .identity()
            .clone();
        let route = service.project_for(&identity).await.expect("registered");
        assert_eq!(route.project_id, REGISTERED_PROJECT);
        assert_eq!(route.checkout, registered.checkout);
        assert_eq!(route.host_project, registered.host_project);
        assert_eq!(route.repositories, [registered.repository]);
        assert!(route.slots.is_some());
        for (id, repository, base) in [
            ("routed", "example/unregistered", "main"),
            ("routed", REPOSITORY, "other"),
            ("not/an id", REPOSITORY, "main"),
        ] {
            let mut other = identity.clone();
            (other.id, other.repository, other.base) = (id.into(), repository.into(), base.into());
            assert!(matches!(
                service.project_for(&other).await,
                Err(ServiceError::Project)
            ));
        }
        service
            .state
            .lock()
            .await
            .settings
            .projects
            .as_mut()
            .and_then(|registry| registry.projects.get_mut(REGISTERED_PROJECT))
            .expect("registered project")
            .archived = true;
        let archived = service.project_for(&identity).await.expect("still routed");
        assert_eq!(archived.slots, None, "an archived project launches nothing");
    }

    #[tokio::test]
    async fn native_write_gate_requires_the_explicit_project_at_its_registered_checkout() {
        let (_home, mut service) = fixture(GitHub::new("unused-fixture").expect("forge"));
        service.set_fixture_acp_provider("fixture-acp");
        let root = service.fixture().checkout.clone();
        let retargeted = Arc::new(AtomicBool::new(false));
        let moved = Arc::clone(&retargeted);
        let (host, server) = native_fixture(move |request| {
            assert_eq!(request["tag"], "orchestration.subscribeShell");
            let registered = if moved.load(Ordering::Relaxed) { Path::new("/other/checkout") } else { &root };
            json!({"_tag":"Chunk","requestId":request["id"],"values":[
                {"kind":"snapshot","snapshot":{"projects":[{"id":"local-fixture","workspaceRoot":registered}]}},
                {"kind":"synchronized"},
            ]})
        }).await;
        service.host = host;
        let task = Task::new(
            Identity {
                id: "greeter".into(),
                reference: "fixture#1".into(),
                repository: service.fixture().repository.clone(),
                base: service.fixture().base.clone(),
                entry: Entry::Brief,
                origin_thread: None,
            },
            "Add a synthetic greeting.".into(),
            None,
        );
        let worktrees = service.worktrees();
        let checkout = worktrees
            .checkout(
                &service.fixture().checkout,
                &service.fixture().repository,
                &task.identity().id,
            )
            .expect("bound checkout");
        checkout
            .allocate(&service.fixture().start)
            .expect("allocate");
        let binding = Binding {
            project_id: service.fixture().host_project.clone(),
            worktree_path: checkout.path().to_str().expect("checkout path").into(),
            branch: checkout.branch().into(),
            unprepared: None,
        };
        let gate = || {
            service.dispatch_gate(
                &task,
                DispatchTarget::Run {
                    frozen: &binding,
                    checkout: &checkout,
                    launch: false,
                },
            )
        };
        assert!(gate().await.expect("verified native destination").is_some());
        retargeted.store(true, Ordering::Relaxed);
        assert!(matches!(
            gate().await,
            Err(ServiceError::Host(HostError::Binding(_)))
        ));
        server.abort();
    }
}
