use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use nucleus_hosts::{HostError, PlannerIdentity, RepositoryProject, T3, ThreadHint};
use nucleus_store::{
    ProjectSettings, Projects, RepositorySettings, SettingsFile, SettingsSnapshot, StorageError,
};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{Notify, RwLock, Semaphore, watch},
    time::Instant,
};

use crate::{
    ControllerScope, Service, ServiceError, State,
    diagnostics::StateMutex,
    native_inbox::NativeInbox,
    project::{LocalGit, discover_repository},
    schedule::Priority,
};

pub(super) const DISCOVERY_CONCURRENCY: usize = 4;
const MAX_PENDING: usize = 128;
const RETRY_DELAY: Duration = Duration::from_secs(5);
const VERIFICATION_WAIT: Duration = Duration::from_secs(15);
const CLOSED_THREAD: &str = "The T3 planner thread is archived or gone.";
const CHANGED_IDENTITY: &str =
    "The T3 planner identity changed during verification. Retry shortly.";

type Verification = Shared<BoxFuture<'static, Result<(), EnrollmentFailure>>>;

#[derive(Default)]
pub(super) struct EnrollmentCache(
    HashMap<String, Contact>,
    #[cfg(test)] pub(crate) EnrollmentWriteHooks,
);

#[cfg(test)]
type PublicationFailureHook = Box<dyn FnOnce(&SettingsFile) -> StorageError + Send>;

#[cfg(test)]
#[derive(Default)]
pub(crate) struct EnrollmentWriteHooks {
    pub(crate) pause: Option<EnrollmentWritePause>,
    pub(crate) publication_failure: Option<PublicationFailureHook>,
}

#[cfg(test)]
pub(crate) struct EnrollmentWritePause {
    pub(crate) entered: tokio::sync::oneshot::Sender<()>,
    pub(crate) release: tokio::sync::oneshot::Receiver<()>,
}

enum Contact {
    Checking {
        verification: Verification,
        observed: Option<EnrollmentHint>,
    },
    Failed {
        epoch: u64,
        until: Instant,
        failure: EnrollmentFailure,
    },
}

enum EnrollmentHint {
    Identity(Box<ThreadHint>),
    Closed,
    Reopened,
}

#[derive(Clone, Copy)]
enum EnrollmentFailure {
    Refused(&'static str),
    Unavailable(&'static str),
    Host(HostError),
    Deadline,
    Capacity,
    AuthorityChanged,
}

impl From<ServiceError> for EnrollmentFailure {
    fn from(error: ServiceError) -> Self {
        match error {
            ServiceError::PlannerEnrollmentRefused(reason) => Self::Refused(reason),
            ServiceError::PlannerEnrollmentUnavailable(CHANGED_IDENTITY) => Self::AuthorityChanged,
            ServiceError::PlannerEnrollmentUnavailable(reason) => Self::Unavailable(reason),
            ServiceError::Settings(StorageError::InvalidSettings(_)) => Self::Refused(
                "The GitHub repository is already bound to a different checkout or T3 project.",
            ),
            ServiceError::Host(error) => Self::Host(error),
            _ => Self::Unavailable("Nucleus could not save the Projects binding. Retry shortly."),
        }
    }
}

impl From<EnrollmentFailure> for ServiceError {
    fn from(failure: EnrollmentFailure) -> Self {
        match failure {
            EnrollmentFailure::Refused(reason) => Self::PlannerEnrollmentRefused(reason),
            EnrollmentFailure::Unavailable(reason) => Self::PlannerEnrollmentUnavailable(reason),
            EnrollmentFailure::Host(_) => Self::PlannerEnrollmentUnavailable(
                "Nucleus could not save the Projects binding. Retry shortly.",
            ),
            EnrollmentFailure::Deadline => Self::PlannerEnrollmentUnavailable(
                "T3 planner and repository verification exceeded the request deadline. Retry the request.",
            ),
            EnrollmentFailure::Capacity => Self::PlannerEnrollmentUnavailable(
                "The T3 enrollment queue is full. Retry shortly.",
            ),
            EnrollmentFailure::AuthorityChanged => Self::PlannerEnrollmentUnavailable(
                "The T3 project or planner proof changed during verification. Retry shortly.",
            ),
        }
    }
}

#[derive(Clone, Copy)]
enum EnrollmentUse {
    Controller,
    ActiveRoute,
    SavedRoute,
    DeliveryRoute,
}

/// Owns an attempt so a request timing out cannot interrupt a Projects write.
struct EnrollmentAttempt {
    state: Arc<StateMutex>,
    project_writes: Arc<RwLock<()>>,
    discovery: Arc<Semaphore>,
    host: T3,
    git: LocalGit,
    settings: SettingsFile,
    acp_provider: String,
    wakes: ProjectWakes,
    _profile: Arc<std::os::fd::OwnedFd>,
}

pub(super) struct ProjectWakes {
    pub(super) title: Arc<Notify>,
    tell: Arc<Notify>,
    routes: watch::Sender<()>,
    pub(super) scheduler: Arc<Notify>,
    pub(super) inbox: Option<Arc<NativeInbox>>,
}

impl ProjectWakes {
    pub(super) fn routes_changed(&self, state: &mut State) {
        let now = Instant::now();
        for id in &state.planner_notice_waiters {
            state.schedule.wake(id, now, Priority::Wake);
        }
        for (id, notice) in &mut state.quiet_notices {
            notice.due = now;
            state.schedule.wake(id, now, Priority::Wake);
        }
        self.scheduler.notify_one();
        self.tell.notify_one();
        self.routes.send_replace(());
    }
}

#[derive(Default)]
struct EnrollmentTiming {
    identity: Option<u64>,
    checkout: Option<u64>,
    saved: Option<u64>,
    state_wait: Duration,
}

impl EnrollmentTiming {
    async fn lock_state<'a>(
        &mut self,
        state: &'a StateMutex,
    ) -> crate::diagnostics::StateGuard<'a> {
        let start = Instant::now();
        let state = state.lock().await;
        self.state_wait += start.elapsed();
        state
    }
}

#[derive(Clone)]
pub(super) struct EnrolledPlanner {
    pub(super) identity: PlannerIdentity,
    pub(super) verified_at: Instant,
    binding: Option<PlannerBinding>,
}

impl EnrolledPlanner {
    fn matches_host_snapshot(&self, host: &T3) -> bool {
        let Some(binding) = &self.binding else {
            return false;
        };
        host.cached_thread_identity(&self.identity.id)
            .is_ok_and(|identity| identity.as_ref() == Some(&self.identity))
            && host
                .cached_project(&binding.native_project)
                .is_ok_and(|project| {
                    std::path::Path::new(&project.root) == binding.checkout
                        && project.origin_key.is_none_or(|origin| {
                            origin
                                .eq_ignore_ascii_case(&format!("github.com/{}", binding.repository))
                        })
                })
    }
}

#[derive(Clone, PartialEq, Eq)]
struct PlannerBinding {
    project: String,
    native_project: String,
    checkout: PathBuf,
    repository: String,
    base: String,
}

impl PlannerBinding {
    fn matches(&self, project: &str, repo: &RepositorySettings) -> bool {
        self.project == project
            && repo.host_project.as_deref() == Some(&self.native_project)
            && self.checkout == repo.path
            && self.repository == repo.origin
            && self.base == repo.base
    }
}

impl State {
    pub(super) fn enroll_launched_planner(&mut self, identity: PlannerIdentity) {
        if let Some(binding) = self.planner_binding(&identity.id) {
            self.record_enrollment(identity, Some(binding));
        }
    }

    fn record_enrollment(&mut self, identity: PlannerIdentity, binding: Option<PlannerBinding>) {
        self.enrolled_planners.insert(
            identity.id.clone(),
            EnrolledPlanner {
                identity,
                verified_at: Instant::now(),
                binding,
            },
        );
    }

    pub(super) fn has_native_project(&self, id: &str) -> bool {
        self.settings
            .projects
            .iter()
            .flat_map(|registry| registry.projects.values())
            .flat_map(|project| &project.repositories)
            .any(|repo| repo.host_project.as_deref() == Some(id))
    }

    fn planner_binding(&self, actor: &str) -> Option<PlannerBinding> {
        let (project, repo) = self.settings.registered_planner_route(actor)?;
        Some(PlannerBinding {
            project: project.into(),
            native_project: repo.host_project.clone()?,
            checkout: repo.path.clone(),
            repository: repo.origin.clone(),
            base: repo.base.clone(),
        })
    }

    pub(super) fn planner_candidates_for(&self, project: &str) -> Vec<String> {
        if self.settings.require_active_project(project).is_err() {
            return Vec::new();
        }
        self.registered_planner_candidates(project)
    }

    pub(super) fn registered_planner_candidates(&self, project: &str) -> Vec<String> {
        let Some(project) = self
            .settings
            .projects
            .as_ref()
            .and_then(|s| s.projects.get(project))
        else {
            return Vec::new();
        };
        let mut candidates: Vec<_> = project
            .repositories
            .iter()
            .rev()
            .flat_map(|repo| repo.planner_threads.iter().rev())
            .cloned()
            .collect();
        candidates.sort_by_key(|actor| {
            std::cmp::Reverse(
                self.enrolled_planners
                    .get(actor)
                    .map(|proof| proof.verified_at),
            )
        });
        candidates
    }

    /// The named project, or the calling planner's own. It may be archived.
    pub(super) fn selected_project<'a>(
        &'a self,
        scope: &ControllerScope,
        selector: Option<&str>,
    ) -> Result<&'a str, ServiceError> {
        match selector {
            Some(name) => self.settings.resolve_planning_project(name),
            None => scope
                .actor()
                .and_then(|actor| self.live_planner_project(actor))
                .ok_or(ServiceError::ProjectRequired),
        }
    }

    /// The named project, or the calling planner's own. It must be active.
    pub(super) fn planning_project<'a>(
        &'a self,
        scope: &ControllerScope,
        selector: Option<&str>,
    ) -> Result<&'a str, ServiceError> {
        let id = self.selected_project(scope, selector)?;
        self.settings.require_active_project(id)?;
        Ok(id)
    }

    pub(super) fn verified_controller(&self, actor: &str) -> bool {
        self.settings
            .registered_planner_route(actor)
            .is_none_or(|(id, _)| self.settings.require_active_project(id).is_ok())
            && self.verified_cleanup_controller(actor)
    }

    pub(super) fn verified_cleanup_controller(&self, actor: &str) -> bool {
        match self.enrolled_planners.get(actor) {
            Some(proof) if proof.binding.is_some() => {
                self.registered_planner_project(actor).is_some()
            }
            Some(_) => self.settings.registered_planner_route(actor).is_none(),
            None => false,
        }
    }

    pub(super) fn registered_planner_project(&self, actor: &str) -> Option<&str> {
        let (id, repo) = self.settings.registered_planner_route(actor)?;
        self.enrolled_planners
            .get(actor)?
            .binding
            .as_ref()?
            .matches(id, repo)
            .then_some(id)
    }

    pub(crate) fn live_planner_project(&self, actor: &str) -> Option<&str> {
        self.live_planner_route(actor).map(|(id, _)| id)
    }

    pub(super) fn live_planner_route(&self, actor: &str) -> Option<(&str, &RepositorySettings)> {
        let proof = self.enrolled_planners.get(actor)?;
        let (id, repository) = self.settings.planner_route(actor)?;
        proof
            .binding
            .as_ref()?
            .matches(id, repository)
            .then_some((id, repository))
    }

    pub(super) fn invalidate_planner_authority(&mut self) {
        self.planner_authority_epoch += 1;
        // Attempts from the previous epoch recheck. Completed proofs can carry
        // forward when the registry still authorizes their exact binding.
        self.enrolled_planners.retain(|actor, proof| {
            match self.settings.registered_planner_route(actor) {
                Some((project, repo)) => proof
                    .binding
                    .as_ref()
                    .is_some_and(|binding| binding.matches(project, repo)),
                None => proof.binding.is_none(),
            }
        });
    }

    pub(super) fn invalidate_enrolled_planner(&mut self, hint: &ThreadHint) -> bool {
        let changed = self
            .enrolled_planners
            .get(&hint.thread)
            .is_some_and(|planner| hint.is_identity_change(Some(&planner.identity)));
        if changed {
            self.enrolled_planners.remove(&hint.thread);
        }
        if let Some(Contact::Checking { observed, .. }) =
            self.enrollment_cache.0.get_mut(&hint.thread)
        {
            if hint.is_identity_change(None) {
                *observed = Some(match observed {
                    _ if hint.closed() => EnrollmentHint::Closed,
                    // Even a matching identity needs a new proof after a closure.
                    Some(EnrollmentHint::Closed | EnrollmentHint::Reopened) => {
                        EnrollmentHint::Reopened
                    }
                    _ => EnrollmentHint::Identity(Box::new(hint.clone())),
                });
            }
        } else if hint.closed()
            && self
                .settings
                .registered_planner_route(&hint.thread)
                .is_some()
        {
            self.enrollment_cache.0.insert(
                hint.thread.clone(),
                Contact::Failed {
                    epoch: self.planner_authority_epoch,
                    until: Instant::now() + RETRY_DELAY,
                    failure: EnrollmentFailure::Refused(CLOSED_THREAD),
                },
            );
        } else if !hint.closed()
            && hint.is_identity_change(None)
            && matches!(
                self.enrollment_cache.0.get(&hint.thread),
                Some(Contact::Failed {
                    failure: EnrollmentFailure::Refused(CLOSED_THREAD),
                    ..
                })
            )
        {
            // A live identity supersedes the closure. It still needs proof.
            self.enrollment_cache.0.remove(&hint.thread);
        }
        changed
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct PlanningRepository {
    pub(crate) project_id: String,
    pub(crate) checkout: std::path::PathBuf,
    pub(crate) repository: String,
    pub(crate) base: String,
    pub(super) host_project: Option<String>,
}

impl Service {
    pub(super) fn require_controller(state: &State, actor: &str) -> Result<(), ServiceError> {
        if state.verified_controller(actor) {
            Ok(())
        } else {
            Err(ServiceError::PlannerAuthorityRefused)
        }
    }

    /// Resolve an admission's local route after proving the caller.
    pub(crate) fn planning_repository(
        &self,
        state: &State,
        scope: &ControllerScope,
        selector: Option<&str>,
        origin: Option<&str>,
        mcp: bool,
    ) -> Result<PlanningRepository, ServiceError> {
        if let Some(actor) = scope.actor() {
            Self::require_controller(state, actor)?;
        }
        self.resolve_admission_route(state, scope, selector, origin, mcp)
    }

    pub(super) fn admission_project<'a>(
        state: &'a State,
        scope: &ControllerScope,
        selector: Option<&str>,
        origin: Option<&str>,
    ) -> Result<&'a str, ServiceError> {
        if scope.actor().is_some() || selector.is_some() {
            state
                .planning_project(scope, selector)
                .map_err(|error| match error {
                    ServiceError::TellUnknownProject(selector) => {
                        match origin.and_then(|origin| state.settings.project_for_origin(origin)) {
                            Some((_, project, repo)) if !project.archived => {
                                ServiceError::RepositoryOwner {
                                    selector,
                                    repository: repo.origin.clone(),
                                    project: project.name.clone(),
                                }
                            }
                            _ => ServiceError::TellUnknownProject(selector),
                        }
                    }
                    other => other,
                })
        } else if let Some(origin) = origin {
            state
                .settings
                .project_for_origin(origin)
                .map(|(id, _, _)| id)
                .ok_or_else(|| ServiceError::TellUnknownProject(origin.into()))
        } else {
            Err(ServiceError::ProjectRequired)
        }
    }

    fn resolve_admission_route(
        &self,
        state: &State,
        scope: &ControllerScope,
        selector: Option<&str>,
        origin: Option<&str>,
        mcp: bool,
    ) -> Result<PlanningRepository, ServiceError> {
        let native = scope
            .actor()
            .and_then(|actor| state.live_planner_route(actor));
        let id = Self::admission_project(state, scope, selector, origin)?;
        let own_repo = native
            .filter(|(project, _)| *project == id)
            .map(|(_, repo)| repo);
        let planner = scope.actor().is_some();
        let project = state
            .settings
            .projects
            .as_ref()
            .and_then(|registry| registry.projects.get(id))
            .ok_or(ServiceError::Project)?;
        let origin = origin
            .or_else(|| own_repo.map(|repo| repo.origin.as_str()))
            .or_else(|| state.settings.only_bound_repository(id))
            .or(match project.repositories.as_slice() {
                [repo] => Some(repo.origin.as_str()),
                _ => None,
            })
            .ok_or_else(|| {
                if project.repositories.is_empty() {
                    ServiceError::AdmissionNoRepository(project.name.clone())
                } else {
                    ServiceError::AdmissionRepositoryRequired(project.name.clone())
                }
            })?;
        let repo = state.settings.repository(id, origin)?;
        let unavailable = || ServiceError::UnboundCheckout {
            repository: repo.origin.clone(),
            project: project.name.clone(),
            planner,
        };
        let host_project = match &repo.host_project {
            Some(host) => {
                if planner
                    && !self.host.cached_project(host).is_ok_and(|native| {
                        std::path::Path::new(&native.root) == repo.path
                            && native.origin_key.is_none_or(|key| {
                                key.eq_ignore_ascii_case(&format!("github.com/{}", repo.origin))
                            })
                    })
                {
                    return Err(ServiceError::PlannerEnrollmentUnavailable(
                        "The T3 project bound to the repository changed or is unavailable. Check its checkout and GitHub origin in T3, then retry.",
                    ));
                }
                Some(host.clone())
            }
            None if planner => match self
                .host
                .cached_repository_project(&repo.origin, &repo.path)
            {
                Ok(RepositoryProject::Found(host, _)) if !state.has_native_project(&host) => {
                    Some(host)
                }
                Ok(RepositoryProject::Unidentified) => {
                    return Err(ServiceError::PlannerEnrollmentUnavailable(
                        "T3 has not identified the repository at the registered checkout yet. Retry once T3 shows its repository.",
                    ));
                }
                Err(_) => {
                    return Err(ServiceError::PlannerEnrollmentUnavailable(
                        "The T3 project snapshot is unavailable. Retry shortly.",
                    ));
                }
                Ok(_) => return Err(unavailable()),
            },
            None if mcp => match self
                .host
                .cached_repository_project(&repo.origin, &repo.path)
            {
                Ok(RepositoryProject::Found(host, _)) if !state.has_native_project(&host) => {
                    Some(host)
                }
                // Authenticated MCP admission succeeds from registered records even before
                // T3 has opened or cached the matching repository checkout.
                _ => None,
            },
            None => return Err(unavailable()),
        };
        Ok(PlanningRepository {
            project_id: id.into(),
            checkout: repo.path.clone(),
            repository: repo.origin.clone(),
            base: repo.base.clone(),
            host_project,
        })
    }

    pub(super) fn project_wakes(&self) -> ProjectWakes {
        ProjectWakes {
            title: self.title_wake.clone(),
            tell: self.tell_wake.clone(),
            routes: self.project_changes.clone(),
            scheduler: self.wake.clone(),
            inbox: self.native_inbox.clone(),
        }
    }

    pub(super) async fn ensure_enrolled(&self, actor: &str) -> Result<(), ServiceError> {
        self.enrollment(actor, EnrollmentUse::Controller).await?;
        Ok(())
    }

    /// A negative result settles this broadcast recipient. An exhausted wait
    /// fails the broadcast before any receipts are written.
    pub(super) async fn verify_broadcast_recipient(&self, actor: &str) -> Result<(), ServiceError> {
        match self.enrollment(actor, EnrollmentUse::ActiveRoute).await {
            Err(failure @ (EnrollmentFailure::Deadline | EnrollmentFailure::Capacity)) => {
                Err(failure.into())
            }
            _ => Ok(()),
        }
    }

    pub(super) async fn check_registered_planner(&self, actor: &str) -> Result<bool, ServiceError> {
        self.check_saved_planner(actor, EnrollmentUse::DeliveryRoute)
            .await
    }

    pub(super) async fn check_cleanup_planner(&self, actor: &str) -> Result<bool, ServiceError> {
        self.check_saved_planner(actor, EnrollmentUse::SavedRoute)
            .await
    }

    async fn check_saved_planner(
        &self,
        actor: &str,
        usage: EnrollmentUse,
    ) -> Result<bool, ServiceError> {
        match self.enrollment(actor, usage).await {
            Ok(verified) => Ok(verified),
            Err(EnrollmentFailure::Refused(CLOSED_THREAD)) => Ok(false),
            Err(_)
                if self
                    .state
                    .lock()
                    .await
                    .settings
                    .registered_planner_route(actor)
                    .is_none() =>
            {
                Ok(false)
            }
            Err(EnrollmentFailure::Host(error)) => Err(error.into()),
            Err(_) => Err(HostError::Uncertain.into()),
        }
    }

    async fn enrollment(
        &self,
        actor: &str,
        usage: EnrollmentUse,
    ) -> Result<bool, EnrollmentFailure> {
        tokio::time::timeout(VERIFICATION_WAIT, async {
            let mut checked = false;
            loop {
                let verification = {
                    let mut state = self.state.lock().await;
                    let active = state.settings.planner_route(actor).is_some();
                    let saved = state.settings.registered_planner_route(actor).is_some();
                    match usage {
                        EnrollmentUse::Controller if saved && !active => {
                            return Err(EnrollmentFailure::Refused(
                                "The GitHub repository is already bound to a different checkout or T3 project.",
                            ));
                        }
                        EnrollmentUse::ActiveRoute | EnrollmentUse::DeliveryRoute if !active => {
                            return Ok(false);
                        }
                        EnrollmentUse::SavedRoute if !saved => return Ok(false),
                        _ => {}
                    }
                    // When delivery or cleanup lacks current shell evidence,
                    // it joins verification to recheck the exact route.
                    if state.verified_cleanup_controller(actor)
                        && (checked
                            || matches!(usage, EnrollmentUse::Controller | EnrollmentUse::ActiveRoute)
                            || state.enrolled_planners[actor].matches_host_snapshot(&self.host))
                    {
                        return Ok(true);
                    }
                    self.enrollment_flight(&mut state, actor)?
                };
                match verification.await {
                    Ok(()) => checked = true,
                    Err(EnrollmentFailure::AuthorityChanged) => checked = false,
                    Err(failure) => return Err(failure),
                }
                // Recheck the route after the flight. A registry edit can also
                // invalidate a proof between its publication and this wake.
            }
        })
        .await
        .map_err(|_| EnrollmentFailure::Deadline)?
    }

    fn enrollment_flight(
        &self,
        state: &mut State,
        actor: &str,
    ) -> Result<Verification, EnrollmentFailure> {
        let now = Instant::now();
        let epoch = state.planner_authority_epoch;
        match state.enrollment_cache.0.get(actor) {
            Some(Contact::Checking { verification, .. }) => return Ok(verification.clone()),
            Some(Contact::Failed {
                epoch: checked,
                until,
                failure,
            }) if *checked == epoch && now < *until => return Err(*failure),
            _ => {}
        }
        let binding = state.planner_binding(actor);
        let cache = &mut state.enrollment_cache.0;
        if cache.len() >= MAX_PENDING {
            cache.retain(|_, contact| match contact {
                Contact::Checking { .. } => true,
                Contact::Failed {
                    epoch: checked,
                    until,
                    ..
                } => *checked == epoch && now < *until,
            });
            if cache.len() >= MAX_PENDING {
                return Err(EnrollmentFailure::Capacity);
            }
        }
        let attempt = EnrollmentAttempt {
            state: self.state.clone(),
            project_writes: self.project_writes.clone(),
            discovery: self.enrollment_git.clone(),
            host: self.host.clone(),
            git: self.git.clone(),
            settings: self.settings.clone(),
            acp_provider: self.acp_provider.clone(),
            wakes: self.project_wakes(),
            _profile: self.profile_lock.clone(),
        };
        let actor = actor.to_owned();
        let work = tokio::spawn(attempt.run(actor.clone(), binding, epoch, crate::now_ms()));
        let verification = async move {
            work.await.unwrap_or(Err(EnrollmentFailure::Unavailable(
                "Nucleus could not finish T3 planner verification. Retry shortly.",
            )))
        }
        .boxed()
        .shared();
        cache.insert(
            actor,
            Contact::Checking {
                verification: verification.clone(),
                observed: None,
            },
        );
        Ok(verification)
    }
}

impl EnrollmentAttempt {
    async fn run(
        self,
        actor: String,
        binding: Option<PlannerBinding>,
        epoch: u64,
        requested_ms: u64,
    ) -> Result<(), EnrollmentFailure> {
        let result = self
            .verify_enrollment(&actor, binding.as_ref(), epoch, requested_ms)
            .await;
        let mut state = self.state.lock().await;
        let observed = match state.enrollment_cache.0.remove(&actor) {
            Some(Contact::Checking { observed, .. }) => observed,
            _ => None,
        };
        let reopened = matches!(observed, Some(EnrollmentHint::Reopened));
        // A reopen or an epoch change invalidates the proof. The waiting request
        // still receives a storage failure before another request can verify again.
        let result = if matches!(observed, Some(EnrollmentHint::Closed)) {
            Err(EnrollmentFailure::Refused(CLOSED_THREAD))
        } else if (reopened || state.planner_authority_epoch != epoch)
            && !matches!(&result, Err(ServiceError::Settings(_)))
        {
            Err(EnrollmentFailure::AuthorityChanged)
        } else {
            result.map_err(EnrollmentFailure::from)
        };
        if let Err(failure) = result
            && !matches!(failure, EnrollmentFailure::AuthorityChanged)
        {
            if binding.is_some() && state.enrolled_planners.remove(&actor).is_some() {
                self.wakes.routes_changed(&mut state);
            }
            if !reopened {
                state.enrollment_cache.0.insert(
                    actor,
                    Contact::Failed {
                        epoch,
                        until: Instant::now() + RETRY_DELAY,
                        failure,
                    },
                );
            }
        }
        result
    }

    async fn verify_enrollment(
        &self,
        actor: &str,
        binding: Option<&PlannerBinding>,
        epoch: u64,
        requested_ms: u64,
    ) -> Result<(), ServiceError> {
        let mut timing = EnrollmentTiming::default();
        let result = self
            .resolve_enrollment(actor, binding, epoch, &mut timing)
            .await;
        let outcome = result
            .as_ref()
            .map_or_else(|error| format!("failed: {error}"), |()| "bound".to_owned());
        let stamp =
            |ms: Option<u64>| ms.map_or_else(|| "unresolved".to_owned(), |ms| ms.to_string());
        service_log!(
            "T3 planner enrollment for {actor:?}: requested_ms={requested_ms} identity_resolved_ms={} checkout_verified_ms={} binding_saved_ms={} state_lock_wait_ms={} finished_ms={} {outcome}",
            stamp(timing.identity),
            stamp(timing.checkout),
            stamp(timing.saved),
            timing.state_wait.as_millis(),
            crate::now_ms()
        );
        result
    }

    async fn resolve_enrollment(
        &self,
        actor: &str,
        binding: Option<&PlannerBinding>,
        epoch: u64,
        timing: &mut EnrollmentTiming,
    ) -> Result<(), ServiceError> {
        self.host.wait_for_requests().await;
        if !self.host.projects_synchronized() {
            return Err(ServiceError::PlannerEnrollmentUnavailable(
                "The T3 project snapshot has not synchronized. Retry shortly.",
            ));
        }
        let planner = self.host.planner_identity(actor).await.map_err(|_| {
            ServiceError::PlannerEnrollmentUnavailable(
                "T3 could not prove the exact calling thread. Retry shortly.",
            )
        })?;
        timing.identity = Some(crate::now_ms());
        let refused = match planner.as_ref() {
            None => Some("The T3 planner thread is archived or gone."),
            Some(planner) if planner.is_child() => {
                Some("Submit from a top-level T3 planner thread.")
            }
            Some(planner)
                if binding.is_some_and(|binding| binding.native_project != planner.project_id) =>
            {
                Some("The T3 planner thread changed projects.")
            }
            Some(_) => None,
        };
        if let Some(reason) = refused {
            if let Some(binding) = binding {
                self.revoke_planner(epoch, actor, binding, timing).await?;
            }
            return Err(ServiceError::PlannerEnrollmentRefused(reason));
        }
        let planner = planner.ok_or(ServiceError::Input)?;
        if planner.provider_instance_id.as_deref() == Some(self.acp_provider.as_str()) {
            return Err(ServiceError::PlannerEnrollmentRefused(
                "Submit from a top-level T3 planner thread.",
            ));
        }
        let known_project = binding.is_some()
            || timing
                .lock_state(&self.state)
                .await
                .has_native_project(&planner.project_id);
        let registered = match self.host.cached_project(&planner.project_id) {
            Ok(project) => Some(project),
            Err(HostError::Binding(_)) if !known_project => None,
            Err(HostError::Binding(_)) => {
                return Err(ServiceError::PlannerEnrollmentRefused(
                    "T3 did not report an active project and exact checkout root.",
                ));
            }
            Err(_) => {
                return Err(ServiceError::PlannerEnrollmentUnavailable(
                    "The T3 project snapshot is unavailable. Retry shortly.",
                ));
            }
        };
        let Some(registered) = registered.filter(|project| {
            let root = std::path::Path::new(&project.root);
            known_project
                || !root.is_dir()
                || !root
                    .join(".git")
                    .symlink_metadata()
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        }) else {
            return self
                .save_enrollment(epoch, planner, None, binding, timing)
                .await;
        };
        let checkout = PathBuf::from(registered.root);
        let git = self.git.clone();
        let permit = self
            .discovery
            .clone()
            .acquire_owned()
            .await
            .expect("discovery semaphore stays open");
        let mut repository = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            discover_repository(checkout, &git)
        })
        .await
        .map_err(|_| {
            ServiceError::PlannerEnrollmentUnavailable(
                "Nucleus could not inspect the registered Git checkout. Retry shortly.",
            )
        })??;
        timing.checkout = Some(crate::now_ms());
        repository.host_project = Some(planner.project_id.clone());
        repository.host_project_title = host_project_title(registered.title);
        self.save_enrollment(epoch, planner, Some(repository), binding, timing)
            .await?;
        timing.saved = Some(crate::now_ms());
        Ok(())
    }

    async fn save_enrollment(
        &self,
        epoch: u64,
        planner: PlannerIdentity,
        repository: Option<RepositorySettings>,
        binding: Option<&PlannerBinding>,
        timing: &mut EnrollmentTiming,
    ) -> Result<(), ServiceError> {
        let _projects = self.project_writes.write().await;
        let mut state = timing.lock_state(&self.state).await;
        let checkout = repository.as_ref().map(|repo| repo.path.as_path());
        self.check_enrollment_proof(&state, epoch, &planner, binding, checkout)?;
        let Some(repository) = repository else {
            state.record_enrollment(planner, None);
            return Ok(());
        };
        if let Some(binding) = binding {
            if binding.checkout != repository.path
                || !binding.repository.eq_ignore_ascii_case(&repository.origin)
                || binding.base != repository.base
            {
                return Err(ServiceError::PlannerEnrollmentUnavailable(
                    "The registered T3 checkout changed or is unavailable. Retry shortly.",
                ));
            }
            if state
                .enrolled_planners
                .get(&planner.id)
                .is_none_or(|proof| {
                    proof.binding.as_ref() != Some(binding) || proof.identity != planner
                })
            {
                state.record_enrollment(planner, Some(binding.clone()));
                self.wakes.routes_changed(&mut state);
            }
            return Ok(());
        }
        drop(state);
        let checkout = repository.path.clone();
        let actor = planner.id.clone();
        let (mut state, snapshot, changed) = self
            .write_projects(
                timing,
                |state| {
                    self.check_enrollment_proof(state, epoch, &planner, binding, Some(&checkout))
                },
                move |projects| register(projects, repository, actor),
            )
            .await?;
        state.settings.projects = Some(snapshot.value);
        let binding = state
            .planner_binding(&planner.id)
            .ok_or(ServiceError::Project)?;
        state.record_enrollment(planner, Some(binding));
        if changed {
            self.wakes.settings_changed(&mut state);
        } else {
            self.wakes.routes_changed(&mut state);
        }
        Ok(())
    }

    fn check_enrollment_proof(
        &self,
        state: &State,
        epoch: u64,
        planner: &PlannerIdentity,
        binding: Option<&PlannerBinding>,
        checkout: Option<&Path>,
    ) -> Result<(), ServiceError> {
        if let Some(Contact::Checking {
            observed: Some(observed),
            ..
        }) = state.enrollment_cache.0.get(&planner.id)
        {
            let changed = match observed {
                EnrollmentHint::Closed => {
                    return Err(ServiceError::PlannerEnrollmentRefused(CLOSED_THREAD));
                }
                EnrollmentHint::Reopened => true,
                EnrollmentHint::Identity(hint) => hint.is_identity_change(Some(planner)),
            };
            if changed {
                return Err(ServiceError::PlannerEnrollmentUnavailable(CHANGED_IDENTITY));
            }
        }
        if state.planner_authority_epoch != epoch
            || state.planner_binding(&planner.id).as_ref() != binding
            || checkout.is_some_and(|checkout| {
                !self
                    .host
                    .cached_project(&planner.project_id)
                    .is_ok_and(|project| Path::new(&project.root) == checkout)
            })
        {
            return Err(ServiceError::PlannerEnrollmentUnavailable(
                "The T3 project or planner proof changed during verification. Retry shortly.",
            ));
        }
        if state.store.is_task_role_thread(&planner.id)? {
            return Err(ServiceError::PlannerEnrollmentRefused(
                "A task role cannot enroll as a project planner.",
            ));
        }
        Ok(())
    }

    async fn revoke_planner(
        &self,
        epoch: u64,
        actor: &str,
        binding: &PlannerBinding,
        timing: &mut EnrollmentTiming,
    ) -> Result<(), ServiceError> {
        let _projects = self.project_writes.write().await;
        let check = |state: &State| {
            if state.planner_authority_epoch != epoch
                || state.planner_binding(actor).as_ref() != Some(binding)
                || matches!(
                    state.enrollment_cache.0.get(actor),
                    Some(Contact::Checking {
                        observed: Some(_),
                        ..
                    })
                )
            {
                return Err(ServiceError::PlannerEnrollmentUnavailable(CHANGED_IDENTITY));
            }
            Ok(())
        };
        {
            let mut state = timing.lock_state(&self.state).await;
            check(&state)?;
            if state.enrolled_planners.remove(actor).is_some() {
                self.wakes.routes_changed(&mut state);
            }
        }
        let saved_binding = binding.clone();
        let remove = actor.to_owned();
        let (mut state, snapshot, _) = self
            .write_projects(timing, check, move |projects| {
                if let Some(repo) =
                    projects
                        .projects
                        .get_mut(&saved_binding.project)
                        .and_then(|project| {
                            project
                                .repositories
                                .iter_mut()
                                .find(|repo| saved_binding.matches(&saved_binding.project, repo))
                        })
                {
                    repo.planner_threads.retain(|thread| thread != &remove);
                }
                Ok(())
            })
            .await?;
        state.settings.projects = Some(snapshot.value);
        self.wakes.settings_changed(&mut state);
        Ok(())
    }

    /// The caller holds the project-write fence through disk and State publication.
    async fn write_projects<'a>(
        &'a self,
        timing: &mut EnrollmentTiming,
        check: impl FnOnce(&State) -> Result<(), ServiceError>,
        patch: impl FnOnce(&mut Projects) -> Result<(), StorageError> + Send + 'static,
    ) -> Result<
        (
            crate::diagnostics::StateGuard<'a>,
            SettingsSnapshot<Projects>,
            bool,
        ),
        ServiceError,
    > {
        #[cfg(test)]
        let hooks = std::mem::take(&mut self.state.lock().await.enrollment_cache.1);
        let file = self.settings.clone();
        let (before, proposed, write) = tokio::task::spawn_blocking(move || {
            let before = file.read::<Projects>()?;
            let mut proposed = before.value.clone();
            patch(&mut proposed)?;
            let write = file.edit::<Projects>(&before.revision, |current| {
                #[cfg(test)]
                if let Some(pause) = hooks.pause {
                    let _ = pause.entered.send(());
                    let _ = pause.release.blocking_recv();
                }
                current.clone_from(&proposed);
                Ok(())
            });
            #[cfg(test)]
            let write = match (write, hooks.publication_failure) {
                (Ok((_, true)), Some(fail)) => Err(fail(&file)),
                (write, _) => write,
            };
            Ok::<_, StorageError>((before.value, proposed, write))
        })
        .await
        .map_err(|_| HostError::Uncertain)??;

        let (saved, changed) = match write {
            Ok(saved) => saved,
            Err(error) => {
                if error.may_have_published() {
                    self.restore_projects(before, proposed, timing).await?;
                }
                return Err(error.into());
            }
        };
        let state = timing.lock_state(&self.state).await;
        if let Err(error) = check(&state) {
            drop(state);
            if changed {
                self.restore_projects(before, proposed, timing).await?;
            }
            return Err(error);
        }
        Ok((state, saved, changed))
    }

    async fn restore_projects(
        &self,
        before: Projects,
        proposed: Projects,
        timing: &mut EnrollmentTiming,
    ) -> Result<(), ServiceError> {
        // Longhorn can report a directory sync failure after replacing the file.
        // Restore only this write, and reconcile from disk if it cannot be undone.
        let file = self.settings.clone();
        let failed_restore = tokio::task::spawn_blocking(move || {
            let result = file.read::<Projects>().and_then(|current| {
                if current.value != proposed {
                    return Err(StorageError::SettingsConflict);
                }
                file.edit(&current.revision, |value| {
                    *value = before;
                    Ok(())
                })?;
                Ok(())
            });
            result
                .err()
                .map(|error| (error, file.read::<Projects>().ok().map(|saved| saved.value)))
        })
        .await
        .map_err(|_| HostError::Uncertain)?;
        if let Some((error, projects)) = failed_restore {
            let mut state = timing.lock_state(&self.state).await;
            if state.settings.projects != projects {
                state.settings.projects = projects;
                state.invalidate_planner_authority();
                self.wakes.settings_changed(&mut state);
            }
            return Err(error.into());
        }
        Ok(())
    }
}

/// A T3 project title that the registry can store.
pub(super) fn host_project_title(title: Option<String>) -> Option<String> {
    title.filter(|title| {
        !title.trim().is_empty() && title.len() <= 240 && !title.chars().any(char::is_control)
    })
}

fn register(
    projects: &mut Projects,
    mut repository: RepositorySettings,
    actor: String,
) -> Result<(), StorageError> {
    let conflict =
        || StorageError::InvalidSettings("the T3 caller or repository is already bound".into());
    if projects.removed_origin(&repository.origin) {
        return Err(StorageError::InvalidSettings(
            "This repository's project was removed".into(),
        ));
    }
    if projects
        .projects
        .values()
        .flat_map(|project| &project.repositories)
        .any(|existing| {
            !existing.origin.eq_ignore_ascii_case(&repository.origin)
                && (existing.host_project.is_some()
                    && existing.host_project == repository.host_project
                    || existing.planner_threads.contains(&actor))
        })
    {
        return Err(conflict());
    }
    for project in projects.projects.values_mut() {
        if let Some(existing) = project
            .repositories
            .iter_mut()
            .find(|existing| existing.origin.eq_ignore_ascii_case(&repository.origin))
        {
            if project.archived
                || existing.host_project.as_ref().is_some_and(|id| {
                    Some(id) != repository.host_project.as_ref()
                        || existing.path != repository.path
                        || existing.base != repository.base
                })
            {
                return Err(conflict());
            }
            existing.path = repository.path;
            existing.base = repository.base;
            existing.host_project = repository.host_project;
            existing.host_project_title = repository.host_project_title;
            if !existing.planner_threads.contains(&actor) {
                existing.planner_threads.push(actor);
            }
            return Ok(());
        }
    }
    let id = format!("repo-{}", hex::encode(Sha256::digest(&repository.origin)));
    if projects.projects.contains_key(&id) {
        return Err(conflict());
    }
    let name = repository.host_project_title.clone().unwrap_or(
        repository
            .origin
            .split_once('/')
            .ok_or_else(conflict)?
            .1
            .into(),
    );
    repository.planner_threads.push(actor);
    projects.projects.insert(
        id,
        ProjectSettings {
            planner_claim: None,
            claimed_planner_threads: Vec::new(),
            name,
            archived: false,
            archive_event: None,
            repositories: vec![repository],
            require_up_to_date_base: false,
            pre_merge_check: None,
            test_temp: nucleus_store::TestTempPlacement::Ram,
            reuse_checkout_folders: false,
        },
    );
    Ok(())
}
