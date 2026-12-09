use std::{
    fs,
    os::unix::fs::{PermissionsExt as _, symlink},
};

use serde_json::Value;

use super::*;
use crate::project::{LocalGit, git_gate};
use crate::tests::{archive_snapshot_reply, create_fixture_commit, git};

mod cleanup_obligation;
mod locked_closing;
mod registration_alias;

struct ReleaseGit(Arc<git_gate::Gate>);

impl Drop for ReleaseGit {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl ReleaseGit {
    async fn wait_for_call(&self, call: usize) {
        tokio::time::timeout(Duration::from_mins(1), async {
            loop {
                let notified = self.0.entered_notify.notified();
                if self.0.entered.load(Ordering::SeqCst) >= call {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("retirement reached the gated checkpoint");
    }
}

struct RemovalFixture {
    service: Arc<Service>,
    row: TaskRow,
    binding: Binding,
    path: PathBuf,
    admin: PathBuf,
    gate: PathBuf,
    servers: Vec<tokio::task::JoinHandle<()>>,
    home: tempfile::TempDir,
}

impl Drop for RemovalFixture {
    fn drop(&mut self) {
        self.release();
        for server in &self.servers {
            server.abort();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetirementOperation {
    Move,
    RemoveRegistration,
}

impl RemovalFixture {
    /// The real worktree has moved away and its Git registration still needs removal.
    async fn new() -> Self {
        Self::at(RetirementOperation::RemoveRegistration).await
    }

    async fn at(operation: RetirementOperation) -> Self {
        let (home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
        let (row, _) = settled_cleanup_task(&service, home.path(), false).await;
        let mut servers = Vec::new();
        if operation == RetirementOperation::Move {
            let (forge, server) = publish_checkout_forge(service.fixture().start).await;
            service.forge = forge;
            servers.push(server);
        }
        let gate = home.path().join("removal");
        fs::create_dir_all(gate.join("bin")).unwrap();
        let wrapper = gate.join("bin/git");
        fs::write(
            &wrapper,
            r#"#!/bin/sh
set -eu
if [ -f "$TMPDIR/after-remove" ]; then
    /usr/bin/git "$@"
fi
printf '%s\n' "$*" >> "$TMPDIR/started"
while [ ! -f "$TMPDIR/release" ]; do sleep 0.01; done
if [ -f "$TMPDIR/fail" ]; then
    echo 'fixture removal failure' >&2
    exit 1
fi
if [ ! -f "$TMPDIR/after-remove" ]; then
    exec /usr/bin/git "$@"
fi
"#,
        )
        .unwrap();
        fs::set_permissions(wrapper, fs::Permissions::from_mode(0o700)).unwrap();
        service.git = LocalGit(gate.clone());
        let (route, registered) = (
            service.project_for(row.task.identity()).await.unwrap(),
            service.fixture(),
        );
        let worktrees = service.worktrees();
        let checkout = worktrees
            .checkout(&registered.checkout, REPOSITORY, &row.task.identity().id)
            .unwrap();
        checkout.allocate(&registered.start).unwrap();
        let admin =
            PathBuf::from(git(checkout.path(), &["rev-parse", "--absolute-git-dir"]).trim());
        let binding = route.binding(&checkout).unwrap();
        let roles = archived_checkout_rows(&binding, &row.task);
        let path = checkout.path().to_owned();
        if operation == RetirementOperation::RemoveRegistration {
            fs::rename(&path, home.path().join("saved-checkout")).unwrap();
        }
        let (host, native) =
            native_fixture(move |request| archive_snapshot_reply(request, 1, &roles)).await;
        servers.push(native);
        service.host = host;
        service
            .host
            .fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
                "snapshotSequence":1,"projects":[],"threads":[]
            }}));
        Self {
            service: Arc::new(service),
            row,
            binding,
            path,
            admin,
            gate,
            servers,
            home,
        }
    }

    async fn wake(&self) {
        self.service.state.lock().await.schedule.wake(
            &self.row.task.identity().id,
            tokio::time::Instant::now(),
            Priority::Closeout,
        );
    }

    async fn pass(&self) -> Result<Action, ServiceError> {
        self.service
            .pass()
            .await
            .unwrap()
            .into_iter()
            .find(|outcome| outcome.task == self.row.task.identity().id)
            .expect("the scheduler advanced the retirement task")
            .result
    }

    async fn pending(&self) -> bool {
        self.service
            .state
            .lock()
            .await
            .store
            .terminal_archive_pending(&self.row)
            .unwrap()
    }

    fn starts(&self) -> usize {
        fs::read_to_string(self.gate.join("started")).map_or(0, |args| {
            assert!(args.lines().all(|line| !line.contains("--force")));
            args.lines().count()
        })
    }

    fn release(&self) {
        fs::write(self.gate.join("release"), []).unwrap();
    }

    async fn started(&self) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.starts() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the Git removal child started");
    }

    async fn stop(&self) {
        change_retirement_dispatch(&self.service, DispatchMode::Stopped).await;
    }

    fn checkpoint(&self, name: &'static str, skip: usize) -> ReleaseGit {
        let gate = git_gate::install_after(self.gate.clone(), skip);
        gate.only.set(name).unwrap();
        ReleaseGit(gate)
    }

    fn assert_untouched(&self, operation: RetirementOperation) {
        assert_eq!(self.path.is_dir(), operation == RetirementOperation::Move);
        assert!(self.admin.is_dir());
        assert_eq!(self.starts(), 0);
    }
}

#[tokio::test]
async fn retirement_claim_refuses_stop_route_change_and_shell_wake_for_both_operations() {
    for operation in [
        RetirementOperation::Move,
        RetirementOperation::RemoveRegistration,
    ] {
        let fixture = RemovalFixture::at(operation).await;
        let projects = fixture
            .service
            .settings
            .read::<nucleus_store::Projects>()
            .unwrap();
        for interruption in [
            Interruption::DispatchStop,
            Interruption::RouteChange,
            Interruption::RoleStart,
        ] {
            let before = fixture.checkpoint("before-claim", 0);
            fixture.wake().await;
            let interrupt = async {
                before.wait_for_call(1).await;
                match interruption {
                    Interruption::DispatchStop => fixture.stop().await,
                    Interruption::RouteChange => change_retirement_route(&fixture.service).await,
                    Interruption::RoleStart => {
                        let mut worker = live_checkout_rows(&fixture.binding, &fixture.row.task)
                            .into_iter()
                            .find(|thread| thread["id"] == "worker")
                            .unwrap();
                        worker["status"] = json!("running");
                        worker["activeRunId"] = json!("new-run");
                        fixture.service.host.fixture_held_shell(&json!({
                            "kind":"thread.updated","location":"active","sequence":2,"thread":worker
                        }));
                    }
                    Interruption::ArchiveChange => unreachable!(),
                }
                before.0.release();
            };
            let (outcome, ()) = tokio::join!(fixture.pass(), interrupt);
            assert!(
                matches!(outcome, Err(ServiceError::CheckoutRetained(_))),
                "{operation:?}: {outcome:?}"
            );
            fixture.assert_untouched(operation);
            assert!(fixture.pending().await);
            match interruption {
                Interruption::DispatchStop => {
                    change_retirement_dispatch(&fixture.service, DispatchMode::Running).await;
                }
                Interruption::RouteChange => {
                    let revision = fixture
                        .service
                        .settings
                        .read::<nucleus_store::Projects>()
                        .unwrap()
                        .revision;
                    let _projects = fixture.service.project_writes.write().await;
                    let mut state = fixture.service.state.lock().await;
                    fixture
                        .service
                        .publish_projects(
                            &mut state,
                            &revision,
                            "fixture",
                            "Restore route",
                            |current| {
                                *current = projects.value.clone();
                                Ok(())
                            },
                        )
                        .unwrap();
                }
                Interruption::RoleStart => {}
                Interruption::ArchiveChange => unreachable!(),
            }
        }
    }
}

async fn change_retirement_route(service: &Service) {
    let revision = service
        .settings
        .read::<nucleus_store::Projects>()
        .unwrap()
        .revision;
    let _projects = service.project_writes.write().await;
    let mut state = service.state.lock().await;
    service
        .publish_projects(
            &mut state,
            &revision,
            "fixture",
            "Change route",
            |current| {
                current.projects.values_mut().next().unwrap().repositories[0].host_project =
                    Some("replacement-fixture-project".into());
                Ok(())
            },
        )
        .unwrap();
}

#[tokio::test]
async fn a_timed_out_retirement_scratch_lookup_only_delays_its_own_task() {
    let mut fixture = RemovalFixture::at(RetirementOperation::Move).await;
    let service = Arc::get_mut(&mut fixture.service).unwrap();
    service.volume.unreturned = 1;
    let other = cancelled_cleanup_task(service).await;
    let other_path = nucleus_work::checkout_path(
        service.storage.work().path(),
        REPOSITORY,
        &other.task.identity().id,
    );
    fs::create_dir_all(&other_path).unwrap();
    fs::set_permissions(&other_path, fs::Permissions::from_mode(0o700)).unwrap();

    let route = service.project_for(other.task.identity()).await.unwrap();
    let branch = format!("ns-{}", other.task.identity().id);
    let binding = route.thread_binding(&other_path, &branch).unwrap();
    let mut archived = archived_checkout_rows(&fixture.binding, &fixture.row.task);
    archived.extend(archived_checkout_rows(&binding, &other.task));
    let (host, server) =
        native_fixture(move |request| archive_snapshot_reply(request, 1, &archived)).await;
    fixture.servers.push(server);
    service.host = host.with_quiet_fixture_processes();
    service
        .host
        .fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":1,"projects":[],"threads":[]
        }}));

    let id = &fixture.row.task.identity().id;
    let step = "finding run scratch";
    let (entered, release) = service.volume.gates.install(id, step);
    let (start_deadline, started) = tokio::sync::oneshot::channel();
    service
        .volume
        .gates
        .tighten(id, step, Duration::ZERO, started);
    let (outcome, ()) = tokio::join!(service.archive_done(&fixture.row), async {
        tokio::time::timeout(Duration::from_secs(10), entered)
            .await
            .unwrap()
            .unwrap();
        start_deadline.send(()).unwrap();
    });
    assert!(outcome.is_err(), "{outcome:?}");
    assert!(service.volume.refusal(id).is_some());
    assert_eq!(service.archive_done(&other).await.unwrap(), Action::Nothing);
    assert!(!other_path.exists());
    assert!(fixture.path.is_dir());
    drop(release);
    tokio::time::timeout(Duration::from_secs(5), async {
        while service.volume.refusal(id).is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn retirement_claim_refuses_abandoned_calls_for_both_operations() {
    for operation in [
        RetirementOperation::Move,
        RetirementOperation::RemoveRegistration,
    ] {
        let mut fixture = RemovalFixture::at(operation).await;
        let volume = &mut Arc::get_mut(&mut fixture.service).unwrap().volume;
        volume.change = Duration::from_secs(3);
        volume.unreturned = 1;
        let other = cancelled_cleanup_task(&fixture.service).await;
        let before = fixture.checkpoint("before-claim", 0);
        let outcome = fixture.pass_with_stalled_retirement(&before).await;
        assert!(
            matches!(
                outcome,
                Err(ServiceError::Workspace(WorkError::Storage(
                    nucleus_store::StorageError::VolumeUnavailable
                )))
            ),
            "{operation:?}: {outcome:?}"
        );
        fixture.assert_untouched(operation);
        tokio::time::timeout(Duration::from_secs(2), fixture.read_task(&other))
            .await
            .expect("unrelated HTTP read progressed while retirement admission was stalled");
        before.0.release();
        fixture.wait_for_custody().await;
        fixture.assert_untouched(operation);
        assert!(fixture.pending().await);
    }
}

#[tokio::test]
async fn claimed_retirement_keeps_http_stop_and_shell_responsive_past_the_volume_deadline() {
    for operation in [
        RetirementOperation::Move,
        RetirementOperation::RemoveRegistration,
    ] {
        let mut fixture = RemovalFixture::at(operation).await;
        let volume = &mut Arc::get_mut(&mut fixture.service).unwrap().volume;
        volume.change = Duration::from_secs(3);
        volume.unreturned = 1;
        let other = cancelled_cleanup_task(&fixture.service).await;
        let after = fixture.checkpoint("after-claim", 0);
        let outcome = fixture.pass_with_stalled_retirement(&after).await;
        assert_call_held(&outcome);
        fixture.assert_untouched(operation);
        let progress = tokio::time::timeout(Duration::from_secs(2), async {
            fixture.read_task(&other).await;
            let service = Arc::clone(&fixture.service);
            tokio::task::spawn_blocking(move || {
                assert!(service.host.archive_threads_closed(["worker"]));
            })
            .await
            .unwrap();
            fixture.stop().await;
        })
        .await;
        progress.expect("unrelated HTTP, shell and Stop progressed during the held claim");
        assert_call_held(&fixture.competing_work().await);

        after.0.release();
        if operation == RetirementOperation::RemoveRegistration {
            fixture.started().await;
            assert_call_held(&fixture.competing_work().await);
            fixture.release();
        }
        fixture.wait_for_custody().await;
        assert!(fixture.pending().await);
        assert!(!fixture.path.exists());
        if operation == RetirementOperation::Move {
            let trash = fixture.service.storage.work().path().join(".trash");
            let pending = fs::read_dir(&trash)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.extension().is_some_and(|ext| ext == "pending"))
                .unwrap();
            assert_eq!(fixture.starts(), 0);
            assert!(fixture.admin.is_dir());
            nucleus_work::prune_trash(fixture.service.storage.work(), u64::MAX, |_| true).unwrap();
            assert!(pending.join(".git").is_file());
            change_retirement_dispatch(&fixture.service, DispatchMode::Running).await;
            fixture.wake().await;
            let restored = fixture.pass().await;
            assert!(
                matches!(restored, Err(ServiceError::CheckoutRetained(_))),
                "{restored:?}"
            );
            assert!(fixture.path.join(".git").is_file(), "{restored:?}");
            assert!(!pending.exists());
        } else {
            assert_eq!(fixture.starts(), 1);
            assert!(!fixture.admin.exists());
        }
    }
}

#[tokio::test]
async fn stop_after_claim_allows_only_the_admitted_move_or_git_spawn() {
    for operation in [
        RetirementOperation::Move,
        RetirementOperation::RemoveRegistration,
    ] {
        let fixture = RemovalFixture::at(operation).await;
        let after = fixture.checkpoint("after-claim", 0);
        fixture.wake().await;
        let stop = async {
            after.wait_for_call(1).await;
            fixture.assert_untouched(operation);
            let stopped = tokio::time::timeout(Duration::from_secs(2), fixture.stop()).await;
            fixture.release();
            after.0.release();
            stopped.expect("Stop committed while the admitted step was stalled");
        };
        let (outcome, ()) = tokio::join!(fixture.pass(), stop);
        assert!(
            matches!(outcome, Err(ServiceError::CheckoutRetained(_))),
            "{operation:?}: {outcome:?}"
        );
        assert!(fixture.pending().await);
        assert!(!fixture.path.exists());
        assert_eq!(
            fixture.admin.is_dir(),
            operation == RetirementOperation::Move
        );
        assert_eq!(
            fixture.starts(),
            usize::from(operation == RetirementOperation::RemoveRegistration)
        );
        assert_eq!(after.0.entered.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn a_path_replaced_after_the_move_claim_is_preserved() {
    let fixture = RemovalFixture::at(RetirementOperation::Move).await;
    let after = fixture.checkpoint("after-claim", 0);
    fixture.wake().await;
    let pass = fixture.pass();
    tokio::pin!(pass);
    tokio::select! {
        result = &mut pass => panic!("retirement finished before the claim: {result:?}"),
        () = after.wait_for_call(1) => {}
    }
    fs::rename(&fixture.path, fixture.home.path().join("saved-checkout")).unwrap();
    fs::create_dir(&fixture.path).unwrap();
    fs::write(fixture.path.join("new-content"), "keep").unwrap();
    after.0.release();
    let outcome = pass.await;
    assert!(
        matches!(outcome, Err(ServiceError::CheckoutRetained(_))),
        "{outcome:?}"
    );
    assert!(fixture.pending().await);
    assert!(fixture.admin.is_dir());
    assert!(fixture.home.path().join("saved-checkout/.git").is_file());
    assert_eq!(
        fs::read_to_string(fixture.path.join("new-content")).unwrap(),
        "keep"
    );
    assert_eq!(
        fs::read_dir(fixture.service.storage.work().path().join(".trash"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn stop_after_git_confirmation_leaves_terminal_cleanup_outstanding() {
    let fixture = RemovalFixture::new().await;
    let confirmed = fixture.checkpoint("after-claim", 1);
    fixture.release();
    fixture.wake().await;
    let stop = async {
        confirmed.wait_for_call(2).await;
        assert!(!fixture.admin.exists());
        fixture.stop().await;
        confirmed.0.release();
    };
    let (outcome, ()) = tokio::join!(fixture.pass(), stop);
    assert!(
        matches!(outcome, Err(ServiceError::CheckoutRetained(_))),
        "{outcome:?}"
    );
    assert!(fixture.pending().await);
    assert_eq!(fixture.starts(), 1);
}

fn assert_call_held<T: std::fmt::Debug>(outcome: &Result<T, ServiceError>) {
    assert!(
        matches!(
            outcome,
            Err(ServiceError::Workspace(WorkError::Storage(
                nucleus_store::StorageError::CallHeld {
                    step: "removing the task checkout",
                    ..
                }
            )))
        ),
        "{outcome:?}"
    );
}

impl RemovalFixture {
    async fn pass_with_stalled_retirement(
        &self,
        checkpoint: &ReleaseGit,
    ) -> Result<Action, ServiceError> {
        let (deadline_ready, start_deadline) = self
            .service
            .volume
            .gates
            .install(&self.row.task.identity().id, "starting the volume deadline");
        self.wake().await;
        let pass = self.pass();
        tokio::pin!(pass);
        tokio::select! {
            result = &mut pass => panic!("retirement finished before the checkpoint: {result:?}"),
            () = async {
                checkpoint.wait_for_call(1).await;
                tokio::time::timeout(Duration::from_mins(1), deadline_ready)
                    .await
                    .expect("volume deadline readiness timed out")
                    .expect("volume deadline is ready");
            } => {}
        }
        start_deadline.send(()).expect("volume deadline is waiting");
        pass.await
    }

    async fn read_task(&self, other: &TaskRow) {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt as _;

        let credential = [7; 32];
        let api = crate::router(
            Arc::clone(&self.service),
            [crate::Controller {
                credential,
                authority: Authority::Operator {
                    actor: "fixture".into(),
                },
            }],
        );
        let request = Request::get(format!("/v1/tasks/{}", other.task.identity().id))
            .header("host", "127.0.0.1:9")
            .header(
                "authorization",
                format!("Bearer {}", hex::encode(credential)),
            )
            .body(Body::empty())
            .unwrap();
        assert_eq!(api.oneshot(request).await.unwrap().status(), StatusCode::OK);
    }

    async fn competing_work(&self) -> Result<(), ServiceError> {
        self.service
            .volume
            .run(
                &self.row.task.identity().id,
                "competing checkout work",
                Limit::Check,
                |_| (),
            )
            .await
            .map_err(WorkError::from)?;
        Ok(())
    }

    async fn wait_for_custody(&self) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.competing_work().await.is_err() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("late work released custody");
    }

    async fn assert_deletion_only_head_controls(
        &self,
        checkout_path: &std::path::Path,
        head: &Head,
    ) {
        let worktrees = self.service.worktrees();
        let checkout = worktrees
            .checkout(checkout_path, REPOSITORY, &self.row.task.identity().id)
            .unwrap();
        assert_eq!(
            self.service.deletion_only_head(&checkout).await.unwrap(),
            Some(head.clone())
        );
        let draft = self.path.join("draft.txt");
        fs::write(&draft, "keep").unwrap();
        assert_eq!(
            self.service.deletion_only_head(&checkout).await.unwrap(),
            None
        );
        fs::remove_file(draft).unwrap();
    }
}

#[tokio::test]
async fn retirement_proof_holds_same_owner_work_until_tempfile_cleanup() {
    for fail in [false, true] {
        let mut fixture = RemovalFixture::at(RetirementOperation::Move).await;
        fs::write(fixture.path.join(".gitignore"), "ignored.txt\n").unwrap();
        git(&fixture.path, &["add", ".gitignore"]);
        create_fixture_commit(&fixture.path, "Ignore generated output");
        let head: Head = git(&fixture.path, &["rev-parse", "HEAD"])
            .trim()
            .parse()
            .unwrap();
        for file in [".git", ".gitignore"] {
            fs::remove_file(fixture.path.join(file)).unwrap();
        }
        fs::write(fixture.path.join("ignored.txt"), "generated").unwrap();

        let registered = fixture.service.fixture();
        if !fail {
            fixture
                .assert_deletion_only_head_controls(&registered.checkout, &head)
                .await;
        }

        let volume = &mut Arc::get_mut(&mut fixture.service).unwrap().volume;
        volume.check = Duration::from_secs(3);
        volume.unreturned = 1;
        let worktrees = fixture.service.worktrees();
        let checkout = worktrees
            .checkout(
                &registered.checkout,
                REPOSITORY,
                &fixture.row.task.identity().id,
            )
            .unwrap();
        let gate = fixture.checkpoint("ls-files", 0);
        let scratch = fixture.service.storage.scratch().path();
        let (finished, late_result) = tokio::sync::oneshot::channel();
        let outcome = fixture.service.checkout_job(
            &checkout,
            "checking for deleted files",
            Limit::Check,
            move |checkout| {
                let result = checkout.deletion_only_head();
                let _ = finished.send(result);
                Ok(())
            },
        );
        let (outcome, ()) = tokio::join!(outcome, gate.wait_for_call(1));
        for result in [
            outcome.map_err(ServiceError::from),
            fixture.competing_work().await,
        ] {
            assert!(
                matches!(
                    result,
                    Err(ServiceError::Workspace(WorkError::Storage(
                        nucleus_store::StorageError::CallHeld {
                            step: "checking for deleted files",
                            ..
                        }
                    )))
                ),
                "{result:?}"
            );
        }
        let proof = fs::read_dir(scratch)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.is_file())
            .expect("retirement proof file");
        assert_eq!(fs::read_to_string(&proof).unwrap(), "ignored.txt");
        if fail {
            fs::rename(&fixture.path, fixture.home.path().join("saved-checkout")).unwrap();
        }
        gate.0.release();
        let result = tokio::time::timeout(Duration::from_secs(5), late_result)
            .await
            .unwrap()
            .unwrap();
        if fail {
            assert!(
                matches!(&result, Err(WorkError::Git { command, .. })
                    if command == "git ls-files --others"),
                "{result:?}"
            );
        } else {
            assert_eq!(result.unwrap(), Some(head));
        }
        fixture.wait_for_custody().await;
        assert!(!proof.exists());
    }
}

#[tokio::test]
async fn refused_move_cleans_staging_only_while_the_caller_waits() {
    for abandon in [false, true] {
        let mut fixture = RemovalFixture::at(RetirementOperation::Move).await;
        let volume = &mut Arc::get_mut(&mut fixture.service).unwrap().volume;
        volume.change = Duration::from_secs(3);
        volume.unreturned = 1;
        let gate = fixture.checkpoint("before-claim", 0);
        let trash = fixture.service.storage.work().path().join(".trash");
        let refuse = async {
            gate.wait_for_call(1).await;
            let entry = fs::read_dir(&trash)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let marker = entry.join(".nucleus-trash");
            assert!(marker.is_file());
            assert!(!entry.with_extension("pending").exists());
            if !abandon {
                fixture.stop().await;
                gate.0.release();
            }
            marker
        };
        fixture.wake().await;
        let (outcome, marker) = tokio::join!(fixture.pass(), refuse);
        if abandon {
            assert!(
                matches!(
                    outcome,
                    Err(ServiceError::Workspace(WorkError::Storage(
                        nucleus_store::StorageError::VolumeUnavailable
                    )))
                ),
                "{outcome:?}"
            );
            gate.0.release();
            fixture.wait_for_custody().await;
            assert!(marker.is_file());
        } else {
            assert!(
                matches!(outcome, Err(ServiceError::CheckoutRetained(_))),
                "{outcome:?}"
            );
            assert!(!marker.parent().unwrap().exists());
        }
        fixture.assert_untouched(RetirementOperation::Move);
        assert!(fixture.pending().await);
    }
}

#[tokio::test]
async fn removing_a_registration_leaves_the_scheduler_task_commands_and_shell_free() {
    let fixture = RemovalFixture::new().await;
    fixture.wake().await;
    let progress = async {
        fixture.started().await;
        let progress = tokio::time::timeout(Duration::from_secs(3), async {
            let service = Arc::clone(&fixture.service);
            tokio::task::spawn_blocking(move || {
                service.host.fixture_held_shell(&json!({
                    "kind":"thread.removed","location":"active","sequence":2,"threadId":"unrelated"
                }));
            })
            .await
            .unwrap();
            let independent = cancelled_cleanup_task(&fixture.service).await;
            let outcomes = fixture.service.pass().await.unwrap();
            assert!(
                outcomes
                    .iter()
                    .any(|outcome| outcome.task == independent.task.identity().id)
            );
            fixture.stop().await;
        })
        .await;
        fixture.release();
        progress.expect("other work and Stop completed while the remove child was stalled");
    };
    let (outcome, ()) = tokio::join!(fixture.pass(), progress);
    assert!(
        matches!(outcome, Err(ServiceError::CheckoutRetained(_))),
        "{outcome:?}"
    );
    assert!(fixture.pending().await);
    assert_eq!(fixture.starts(), 1);
    assert!(!fixture.admin.exists());
    assert!(
        !fixture
            .service
            .history(&fixture.row.task.identity().id, None, 25)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.content.kind == "checkout_process_sweep"),
        "an absent checkout only needs its Git registration removed"
    );
}

#[tokio::test]
async fn an_acknowledged_stop_or_changed_registration_before_spawn_prevents_git_removal() {
    for stop in [true, false] {
        let fixture = RemovalFixture::new().await;
        let preparation = fixture.checkpoint(if stop { "before-claim" } else { "after-claim" }, 0);
        fixture.wake().await;
        let interrupt = async {
            preparation.wait_for_call(1).await;
            let change = tokio::time::timeout(Duration::from_secs(3), async {
                if stop {
                    fixture.stop().await;
                } else {
                    fs::write(fixture.admin.join("HEAD"), "ref: refs/heads/main\n").unwrap();
                }
            })
            .await;
            preparation.0.release();
            fixture.release();
            change.expect("the change preceded guarded spawn");
        };
        let (outcome, ()) = tokio::join!(fixture.pass(), interrupt);
        assert!(
            matches!(outcome, Err(ServiceError::CheckoutRetained(_))),
            "{outcome:?}"
        );
        assert!(fixture.pending().await);
        assert_eq!(fixture.starts(), 0);
        assert!(fixture.admin.exists());
    }
}

#[tokio::test]
async fn late_removal_completion_cannot_settle_a_recreated_checkout() {
    for after_remove in [false, true] {
        let fixture = RemovalFixture::new().await;
        if after_remove {
            fs::write(fixture.gate.join("after-remove"), []).unwrap();
        }
        fixture.wake().await;
        let recreate = async {
            fixture.started().await;
            if after_remove {
                let registered = fixture.service.fixture();
                git(
                    &registered.checkout,
                    &[
                        "worktree",
                        "add",
                        fixture.path.to_str().unwrap(),
                        "ns-settled-custody",
                    ],
                );
            } else {
                // A valid, clean checkout with exactly the old registration.
                fs::rename(fixture.home.path().join("saved-checkout"), &fixture.path).unwrap();
            }
            fixture.release();
        };
        let (outcome, ()) = tokio::join!(fixture.pass(), recreate);
        if after_remove {
            assert!(
                matches!(outcome, Err(ServiceError::CheckoutRetained(_))),
                "{outcome:?}"
            );
        } else {
            assert!(
                matches!(outcome, Err(ServiceError::Workspace(WorkError::Git { .. }))),
                "{outcome:?}"
            );
        }
        assert!(fixture.pending().await);
        assert!(fixture.path.join(".git").is_file());
        assert!(fixture.admin.is_dir());
        assert_eq!(fixture.starts(), 1);
    }
}

#[tokio::test]
async fn unreadable_gitdir_keeps_retirement_pending() {
    for after_remove in [false, true] {
        assert_unreadable_gitdir_keeps_retirement_pending(after_remove).await;
    }
}

async fn assert_unreadable_gitdir_keeps_retirement_pending(after_remove: bool) {
    let fixture = RemovalFixture::new().await;
    let registered = fixture.service.fixture().checkout;
    // Even the same checkout basename can belong to a different registration.
    let unrelated = fixture.home.path().join(fixture.path.file_name().unwrap());
    git(
        &registered,
        &["worktree", "add", "--detach", unrelated.to_str().unwrap()],
    );
    let gitdir = fixture.admin.join("gitdir");
    let saved = fixture.home.path().join("saved-gitdir");
    let worktrees = fixture.service.worktrees();
    let checkout = worktrees
        .registered(&registered, REPOSITORY, &fixture.row.task.identity().id)
        .unwrap();
    let hide_backlink = || {
        fs::rename(&gitdir, &saved).unwrap();
        // The existing entry now fails the no-follow read, regardless of uid.
        symlink(&saved, &gitdir).unwrap();
    };

    if after_remove {
        fs::write(fixture.gate.join("after-remove"), []).unwrap();
    } else {
        hide_backlink();
    }
    fixture.wake().await;
    let interrupt = async {
        if after_remove {
            fixture.started().await;
            assert!(!fixture.admin.exists(), "Git removed the old registration");
            assert!(!checkout.has_retirement_cleanup().unwrap());
            git(
                &registered,
                &[
                    "worktree",
                    "add",
                    fixture.path.to_str().unwrap(),
                    "ns-settled-custody",
                ],
            );
            fs::rename(&fixture.path, fixture.home.path().join("second-checkout")).unwrap();
            hide_backlink();
        }
        fixture.release();
    };
    let (outcome, ()) = tokio::join!(fixture.pass(), interrupt);
    assert!(
        fixture.pending().await,
        "retirement settled with {outcome:?}"
    );
    assert!(
        fixture
            .service
            .state
            .lock()
            .await
            .store
            .pending_checkout_cleanup()
            .unwrap()
            .is_empty(),
        "an unreadable registration stays on retry"
    );
    assert!(
        matches!(
            outcome,
            Err(ServiceError::Workspace(WorkError::Filesystem(_)))
        ),
        "{outcome:?}"
    );
    assert!(!fixture.path.exists());
    assert_eq!(fixture.starts(), usize::from(after_remove));

    fs::rename(&saved, &gitdir).unwrap();
    fixture.wake().await;
    assert_eq!(fixture.pass().await.unwrap(), Action::Nothing);
    assert!(!fixture.pending().await);
    assert!(!fixture.path.exists());
    assert!(!checkout.has_retirement_cleanup().unwrap());
    assert_eq!(fixture.starts(), 1 + usize::from(after_remove));
    assert!(unrelated.join(".git").is_file());
    let listing = git(&registered, &["worktree", "list", "--porcelain", "-z"]);
    assert!(listing.split('\0').any(|entry| {
        entry.strip_prefix("worktree ").map(Path::new) == Some(unrelated.as_path())
    }));
}

#[tokio::test]
async fn timed_out_removal_keeps_checkout_custody_until_the_child_exits() {
    for fail in [false, true] {
        let mut fixture = RemovalFixture::new().await;
        Arc::get_mut(&mut fixture.service).unwrap().volume.change = Duration::from_secs(1);
        if fail {
            fs::write(fixture.gate.join("fail"), []).unwrap();
        }
        fixture.wake().await;
        let (outcome, ()) = tokio::join!(fixture.pass(), fixture.started());
        assert!(
            matches!(
                outcome,
                Err(ServiceError::Workspace(WorkError::Storage(
                    nucleus_store::StorageError::CallHeld { .. }
                )))
            ),
            "{outcome:?}"
        );
        fixture.wake().await;
        let duplicate = fixture.pass().await;
        assert!(
            matches!(
                duplicate,
                Err(ServiceError::Workspace(WorkError::Storage(
                    nucleus_store::StorageError::CallHeld { .. }
                )))
            ),
            "{duplicate:?}"
        );
        assert_eq!(fixture.starts(), 1);
        assert!(fixture.pending().await);
        fixture.release();
        // Wait for custody without running another retirement pass, so its late
        // result cannot be mistaken for a fresh settlement.
        let worktrees = fixture.service.worktrees();
        let registered = fixture.service.fixture();
        let checkout = worktrees
            .checkout(
                &registered.checkout,
                REPOSITORY,
                &fixture.row.task.identity().id,
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while fixture
                .service
                .observe_checkout_for_retirement(&checkout)
                .await
                .is_err()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the child released custody");
        assert!(fixture.pending().await);
        assert_eq!(fixture.admin.exists(), fail);
        assert_eq!(fixture.starts(), 1);
        if fail {
            fs::remove_file(fixture.gate.join("fail")).unwrap();
        }
        Arc::get_mut(&mut fixture.service).unwrap().volume.change = Duration::from_secs(30);
        fixture.wake().await;
        assert_eq!(fixture.pass().await.unwrap(), Action::Nothing);
        assert!(!fixture.pending().await);
        assert!(!fixture.admin.exists());
        assert_eq!(fixture.starts(), if fail { 2 } else { 1 });
    }
}

#[tokio::test]
async fn detached_git_discovery_allows_unrelated_task_and_shell_commands() {
    let (home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    let (host, _archive) = empty_archive_fixture(1).await;
    service.host = host;
    let (row, _) = settled_cleanup_task(&service, home.path(), false).await;
    let git_root = home.path().join("git-detached");
    std::fs::create_dir(&git_root).unwrap();
    service.git = LocalGit(git_root.clone());
    let service = Arc::new(service);
    let registered = service.fixture();
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&registered.checkout, REPOSITORY, &row.task.identity().id)
        .unwrap();
    checkout.allocate(&registered.start).unwrap();
    std::fs::remove_file(checkout.path().join(".git")).unwrap();
    git(&registered.checkout, &["worktree", "prune"]);
    let binding = service
        .project_for(row.task.identity())
        .await
        .unwrap()
        .binding(&checkout)
        .unwrap();
    service
        .host
        .fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":1,"projects":[],"threads":live_checkout_rows(&binding, &row.task)
        }}));
    let gate = ReleaseGit(git_gate::install(git_root));
    gate.0.only.set("list").unwrap();
    let _task = service.effect(&row).await.unwrap();
    let unrelated = async {
        gate.wait_for_call(1).await;
        let (shell_service, shell_binding, shell_task) =
            (service.clone(), binding.clone(), row.task.clone());
        let progress = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::task::spawn_blocking(move || {
                shell_service
                    .host
                    .require_idle_roles(&shell_binding, &shell_task)
            })
            .await
            .unwrap()
            .unwrap();
            cancelled_cleanup_task(&service).await
        })
        .await;
        gate.0.release();
        assert_eq!(
            progress
                .expect("unrelated task command finished during Git discovery")
                .task
                .phase(),
            Phase::Cancelled
        );
    };
    let (outcome, ()) = tokio::join!(
        service.retire_guarded_if_idle(&row.task, &binding, &checkout, RetireMode::Detached),
        unrelated
    );
    assert_eq!(outcome.unwrap(), Retirement::Removed);
    assert_eq!(
        gate.0.entered.load(Ordering::SeqCst),
        1,
        "rename must not repeat Git discovery"
    );
}

#[tokio::test]
async fn retirement_rechecks_dispatch_and_route_after_the_trash_move() {
    for detached in [false, true] {
        interrupted_registration_cleanup(detached).await;
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "exercise the same rename, interruption and retry in both modes"
)]
async fn interrupted_registration_cleanup(detached: bool) {
    use nucleus_store::{DispatchSettings, Projects};

    let (home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    let (host, _archive) = empty_archive_fixture(1).await;
    service.host = host;
    let (row, _) = settled_cleanup_task(&service, home.path(), false).await;
    let git_root = home.path().join("git-cleanup");
    std::fs::create_dir(&git_root).unwrap();
    service.git = LocalGit(git_root.clone());
    let registered = service.fixture();
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&registered.checkout, REPOSITORY, &row.task.identity().id)
        .unwrap();
    checkout.allocate(&registered.start).unwrap();
    let admin = PathBuf::from(git(checkout.path(), &["rev-parse", "--absolute-git-dir"]).trim());
    let saved_admin = home.path().join("saved-admin");
    let mode = if detached {
        std::fs::rename(&admin, &saved_admin).unwrap();
        std::fs::remove_file(checkout.path().join(".git")).unwrap();
        RetireMode::Detached
    } else {
        RetireMode::Checkout(
            Workspace::Clean(registered.start.clone()),
            Some(registered.start),
        )
    };
    let binding = service
        .project_for(row.task.identity())
        .await
        .unwrap()
        .binding(&checkout)
        .unwrap();
    service
        .host
        .fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":1,"projects":[],"threads":live_checkout_rows(&binding, &row.task)
        }}));
    // Gate the first repository identity read after the rename.
    let before_rename = 1;
    let gate = ReleaseGit(git_gate::install_after(git_root, before_rename));
    gate.0.only.set("--show-toplevel").unwrap();
    let projects = service.settings.read::<Projects>().unwrap();
    let dispatch = service.settings.read::<DispatchSettings>().unwrap();
    let _task = service.effect(&row).await.unwrap();
    let change = async {
        gate.wait_for_call(before_rename + 1).await;
        assert!(!checkout.path().exists());
        let _projects = service.project_writes.write().await;
        let mut state = service.state.lock().await;
        if detached {
            // A registration for the old path becomes visible only after the move.
            std::fs::rename(&saved_admin, &admin).unwrap();
            service
                .publish_projects(
                    &mut state,
                    &projects.revision,
                    "fixture",
                    "Change route",
                    |current| {
                        current.projects.values_mut().next().unwrap().repositories[0]
                            .host_project = Some("replacement-fixture-project".into());
                        Ok(())
                    },
                )
                .unwrap();
        } else {
            service
                .publish_dispatch(&mut state, dispatch.revision, |current| {
                    current.mode = DispatchMode::Stopped;
                    Ok(())
                })
                .await
                .unwrap();
            state.deliver_stop().unwrap();
        }
        gate.0.release();
    };
    let (outcome, ()) = tokio::join!(
        service.retire_guarded_if_idle(&row.task, &binding, &checkout, mode),
        change
    );
    assert_eq!(outcome.unwrap(), Retirement::Deferred);
    assert!(checkout.has_retirement_cleanup().unwrap());
    assert!(!checkout.path().exists());
    let trash = service.storage.work().path().join(".trash");
    let trashed = std::fs::read_dir(&trash)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join("checkout");
    assert!(trashed.is_dir());

    // Restore admission and retry from the absent path, leaving the original trash entry.
    {
        let _projects = service.project_writes.write().await;
        let mut state = service.state.lock().await;
        if detached {
            let revision = service.settings.read::<Projects>().unwrap().revision;
            service
                .publish_projects(
                    &mut state,
                    &revision,
                    "fixture",
                    "Restore route",
                    move |current| {
                        *current = projects.value;
                        Ok(())
                    },
                )
                .unwrap();
        } else {
            let revision = service
                .settings
                .read::<DispatchSettings>()
                .unwrap()
                .revision;
            service
                .publish_dispatch(&mut state, revision, |current| {
                    current.mode = DispatchMode::Running;
                    Ok(())
                })
                .await
                .unwrap();
        }
    }
    assert_eq!(
        service
            .retire_guarded_if_idle(
                &row.task,
                &binding,
                &checkout,
                RetireMode::Checkout(Workspace::Absent, None)
            )
            .await
            .unwrap(),
        Retirement::Removed
    );
    assert!(!checkout.has_retirement_cleanup().unwrap());
    assert!(trashed.is_dir());
    assert_eq!(std::fs::read_dir(trash).unwrap().count(), 1);
}

#[tokio::test]
async fn retirement_refuses_interruptions_after_quiet_preparation() {
    for interruption in [
        Interruption::DispatchStop,
        Interruption::RoleStart,
        Interruption::ArchiveChange,
        Interruption::RouteChange,
    ] {
        interrupted_retirement(interruption).await;
    }
}

#[derive(Clone, Copy)]
enum Interruption {
    DispatchStop,
    RouteChange,
    RoleStart,
    ArchiveChange,
}

async fn interrupted_retirement(interruption: Interruption) {
    let (home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    let (host, _archive) = empty_archive_fixture(1).await;
    service.host = host;
    let (row, _) = settled_cleanup_task(&service, home.path(), false).await;
    let git_root = home.path().join("git-retirement");
    std::fs::create_dir(&git_root).unwrap();
    service.git = LocalGit(git_root.clone());
    let head = &service.fixture().start;
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(
            &service.fixture().checkout,
            REPOSITORY,
            &row.task.identity().id,
        )
        .unwrap();
    checkout.allocate(head).unwrap();
    let route = service.project_for(row.task.identity()).await.unwrap();
    let binding = route.binding(&checkout).unwrap();
    let mut roles = live_checkout_rows(&binding, &row.task);
    if matches!(interruption, Interruption::ArchiveChange) {
        roles.push(quiet_nested_child(&binding, checkout.path()));
    }
    service
        .host
        .fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":1,"projects":[],"threads":roles
        }}));
    let gate = ReleaseGit(git_gate::install(git_root));
    gate.0.only.set("--show-toplevel").unwrap();
    let _task = service.effect(&row).await.unwrap();
    let _project = service.project_writes.read().await;
    let change = async {
        let entered = tokio::time::timeout(Duration::from_secs(3), async {
            while gate.0.entered.load(Ordering::SeqCst) < 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        if entered.is_ok() {
            match interruption {
                Interruption::DispatchStop => service.state.lock().await.settings.dispatch =
                    Some(nucleus_store::DispatchSettings {
                        mode: DispatchMode::Stopped,
                        ..Default::default()
                    }),
                Interruption::RouteChange => service.state.lock().await.settings.projects = None,
                Interruption::RoleStart => {
                    let mut worker = roles.iter().find(|thread| thread["id"] == "worker").unwrap().clone();
                    worker["status"] = json!("running");
                    worker["activeRunId"] = json!("new-run");
                    service.host.fixture_held_shell(&json!({
                        "kind":"thread.updated","location":"active","sequence":2,"thread":worker
                    }));
                }
                Interruption::ArchiveChange => service.host.fixture_held_shell(&json!({
                    "kind":"thread.removed","location":"active","sequence":2,"threadId":"nested-child"
                })),
            }
        }
        gate.0.release();
        entered.expect("the retirement reached its Git custody check");
    };
    let (result, ()) = tokio::join!(
        service.retire_guarded_if_idle(
            &row.task,
            &binding,
            &checkout,
            RetireMode::Checkout(Workspace::Clean(head.clone()), Some(head.clone())),
        ),
        change
    );
    assert!(
        matches!(
            (interruption, &result),
            (
                Interruption::DispatchStop | Interruption::RouteChange,
                Ok(Retirement::Deferred)
            ) | (
                Interruption::RoleStart,
                Err(ServiceError::Host(HostError::RowChildBusy))
            ) | (
                Interruption::ArchiveChange,
                Err(ServiceError::Host(HostError::Uncertain))
            )
        ),
        "{result:?}"
    );
    assert_eq!(checkout.observe().unwrap(), Workspace::Clean(head.clone()));
    assert_eq!(
        std::fs::read_dir(service.storage.work().path().join(".trash"))
            .unwrap()
            .count(),
        0
    );
}

fn quiet_nested_child(binding: &Binding, path: &std::path::Path) -> Value {
    json!({
        "id":"nested-child", "projectId":binding.project_id, "branch":binding.branch,
        "worktreePath":binding.worktree_path, "parentThreadId":nucleus_hosts::parent_thread(path),
        "status":"idle", "activeRunId":null, "pendingRuntimeRequest":null, "pendingBackgroundTasks":[]
    })
}

fn live_checkout_rows(binding: &Binding, task: &Task) -> Vec<Value> {
    let mut rows = archived_checkout_rows(binding, task);
    for row in &mut rows {
        row["archivedAt"] = Value::Null;
    }
    rows
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "keep the closeout wait, stop and recheck sequence in one fixture"
)]
async fn closeout_releases_the_parent_hold_and_rechecks_reported_background_work() {
    let (_home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    let head = service.fixture().start.clone();
    let id = "closing";
    let (mut task, mut observation) = code_task_at_merge(id, &head);
    let (forge, _forge) = merged_closeout_forge(&head).await;
    service.forge = forge;
    let (host, stops, _archive) = recording_host(2, Arc::default()).await;
    service.host = host;
    let work = service.worktrees();
    let checkout = work
        .checkout(&service.fixture().checkout, REPOSITORY, id)
        .unwrap();
    checkout.allocate(&head).unwrap();
    let route = service.project_for(task.identity()).await.unwrap();
    let binding = route.binding(&checkout).unwrap();
    let project_root = route.checkout.to_str().unwrap().to_owned();
    observation.forge = Observed::Known(Forge::Merged {
        pr: task.pull_request().unwrap().clone(),
        commit: head,
    });
    assert_eq!(
        task.reconcile(&observation),
        Action::Advance(Phase::Closing)
    );
    let row = {
        let mut state = service.state.lock().await;
        state
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        let row = service.lookup(&state, id).unwrap();
        seed_old_accepted_hold(&state.store, &row, &binding);
        state.schedule.recover_workspace(
            id,
            tokio::time::Instant::now() - nucleus_hosts::T3_RETRY_DELAY,
            Phase::Closing,
        );
        row
    };
    let quiet = live_checkout_rows(&binding, &row.task);
    let mut busy = quiet.clone();
    busy.iter_mut()
        .find(|thread| thread["id"] == task.threads().get(Role::Worker).unwrap())
        .unwrap()["pendingBackgroundTasks"] = json!([{"kind":"command","taskId":"unfinished"}]);
    let publish_shell = |sequence, threads| {
        service.host.fixture_held_shell(&json!({
            "kind":"snapshot", "snapshot":{"snapshotSequence":sequence,"threads":threads,
                "projects":[{"id":binding.project_id,"workspaceRoot":project_root}]}
        }));
    };
    publish_shell(1, busy);
    assert!(service.active_parent_role(&row.task, checkout.path()));
    let state = service.state.lock().await;
    assert_eq!(service.acp_turn_view(&state, &row).unwrap(), (None, false));
    drop(state);
    let (result, calls) = T3::count_pass_calls(Box::pin(service.reconcile_live_parent(&row))).await;
    result.unwrap();
    assert!(calls.is_empty());

    let result = service.advance(&row, &service.host.fixture_pass()).await;
    assert!(
        matches!(result, Err(ServiceError::CloseoutQuiet)),
        "{result:?}"
    );
    assert_eq!(stops.lock().unwrap().len(), 1);
    service
        .schedule_result(&row, &result, crate::schedule::Priority::Effect)
        .await
        .unwrap();
    {
        let state = service.state.lock().await;
        assert_eq!(state.wait_reason(id), Some(WaitReason::WorkspaceBlocked));
        assert!(state.schedule.due(id).is_none());
        assert!(
            state
                .store
                .history(id, None, 10)
                .unwrap()
                .iter()
                .any(|event| event.content.kind == "closeout_quiet_blocked")
        );
    }
    assert!(checkout.path().exists());

    publish_shell(2, quiet);
    service
        .recheck(
            id,
            row.version,
            &Authority::Operator {
                actor: "fixture".into(),
            },
            None,
            &crate::ControllerScope::default(),
        )
        .await
        .unwrap();
    let result = service.advance(&row, &service.host.fixture_pass()).await;
    assert!(matches!(result, Ok(Action::Close { .. })), "{result:?}");
    assert_eq!(service.task(id).await.unwrap().task.phase(), Phase::Done);
    assert!(!checkout.path().exists());
}

async fn merged_closeout_forge(head: &Head) -> (GitHub, tokio::task::JoinHandle<()>) {
    let mut pull = forge_pull(head);
    pull["head"]["ref"] = json!("ns-closing");
    pull["state"] = json!("closed");
    pull["merged"] = json!(true);
    pull["merge_commit_sha"] = json!(head);
    serve_forge(Router::new().route(
        &format!("/repos/{REPOSITORY}/pulls/1"),
        get(move || async move { Json(pull) }),
    ))
    .await
}

fn seed_old_accepted_hold(store: &nucleus_store::Store, row: &TaskRow, binding: &Binding) {
    use nucleus_store::{ParentDelivery, ParentResult};

    let write = T3::prepare_parent_hold(
        binding,
        "fixture",
        "Fixture",
        "Starting work",
        ParentShell::Listed(ParentTurn::default()),
        None,
        HoldCheckpoint {
            after_run: None,
            recorded_at_ms: now_ms().saturating_sub(2 * 60 * 60_000),
            short_turns: 1,
            preparing_launch: false,
        },
    )
    .unwrap();
    let mut wire = serde_json::to_value(write.freeze()).unwrap();
    wire["stage"] = json!("observing");
    let delivery = ParentDelivery {
        version: row.version,
        command: write.command_id().unwrap().to_owned(),
        wire: wire.to_string(),
        due_ms: 0,
        result: ParentResult::Pending,
    };
    let id = &row.task.identity().id;
    assert!(store.freeze_parent_delivery(id, &delivery).unwrap());
    store
        .finish_parent_delivery(id, row.version, &delivery, ParentResult::Accepted, 0)
        .unwrap();
}

#[tokio::test]
async fn an_archived_descendant_blocks_sweep_and_retirement_with_all_bound_rows_visible() {
    let (home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    let (row, _) = settled_cleanup_task(&service, home.path(), false).await;
    let head = service.fixture().start.clone();
    let work = service.worktrees();
    let checkout = work
        .checkout(
            &service.fixture().checkout,
            REPOSITORY,
            &row.task.identity().id,
        )
        .unwrap();
    checkout.allocate(&head).unwrap();
    let route = service.project_for(row.task.identity()).await.unwrap();
    let binding = route.binding(&checkout).unwrap();
    let base = checkout.path().to_owned();
    let parent = nucleus_hosts::parent_thread(&base);
    let busy = Arc::new(AtomicBool::new(true));
    let (host, _archive) = native_fixture({
        let busy = Arc::clone(&busy);
        move |request| {
            let (sequence, pending) = if busy.load(Ordering::Relaxed) {
                (5, json!([{"kind":"command","taskId":"background-1"}]))
            } else {
                (6, json!([]))
            };
            archive_snapshot_reply(request, sequence, &[json!({
                "id":"nested-child","projectId":binding.project_id,"branch":binding.branch,
                "worktreePath":binding.worktree_path,"archivedAt":"2026-11-27T12:00:00Z",
                "lineage":{"rootThreadId":parent,"parentThreadId":"worker","relationshipToParent":"subagent"},
                "deletedAt":null,"status":"completed","activeRunId":null,
                "pendingRuntimeRequest":null,"pendingBackgroundTasks":pending
            })])
        }
    }).await;
    service.host = host;
    let work = service.worktrees();
    let checkout = work
        .checkout(
            &service.fixture().checkout,
            REPOSITORY,
            &row.task.identity().id,
        )
        .unwrap();
    let binding = route.binding(&checkout).unwrap();
    service
        .host
        .fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":5,"projects":[],"threads":live_checkout_rows(&binding, &row.task)
        }}));
    let _task = service.effect(&row).await.unwrap();
    let _project = service.project_writes.read().await;
    service
        .sweep_terminal_processes(&service.host.fixture_pass(), &row.task, &binding, &checkout)
        .await
        .unwrap();
    assert!(
        !service
            .history(&row.task.identity().id, None, 30)
            .await
            .unwrap()
            .iter()
            .any(|event| event.content.kind == "checkout_process_sweep")
    );
    let attempt = || {
        service.retire_guarded_if_idle(
            &row.task,
            &binding,
            &checkout,
            RetireMode::Checkout(Workspace::Clean(head.clone()), Some(head.clone())),
        )
    };
    assert!(matches!(
        attempt().await,
        Err(ServiceError::Host(HostError::RowChildBusy))
    ));
    assert!(base.is_dir());
    busy.store(false, Ordering::Relaxed);
    service.host.fixture_held_shell(&json!({
        "kind":"thread.removed","location":"active","sequence":6,"threadId":"nested-child"
    }));
    assert_eq!(attempt().await.unwrap(), Retirement::Removed);
    assert!(!base.exists());
}

#[tokio::test]
async fn retirement_requires_archive_or_deletion_evidence_for_omitted_roles() {
    let (home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    let (row, _) = settled_cleanup_task(&service, home.path(), false).await;
    let head = service.fixture().start.clone();
    let (forge, _forge) = publish_checkout_forge(head.clone()).await;
    service.forge = forge;
    service.set_fixture_acp_provider("fixture");
    let route = service.project_for(row.task.identity()).await.unwrap();
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(
            &service.fixture().checkout,
            REPOSITORY,
            &row.task.identity().id,
        )
        .unwrap();
    checkout.allocate(&head).unwrap();
    let binding = route.binding(&checkout).unwrap();
    let base = checkout.path().to_owned();
    let roles = archived_checkout_rows(&binding, &row.task);
    let mode = Arc::new(AtomicUsize::new(0));
    let (host, _host) = native_fixture({
        let mode = Arc::clone(&mode);
        move |request| {
            let id = &request["id"];
            let mode = mode.load(Ordering::Relaxed);
            match request["tag"].as_str() {
                Some("orchestration.getArchivedShellSnapshot") => {
                    let mut rows = roles.clone();
                    match mode {
                        0 => {
                            let worker = rows.iter_mut().find(|thread| thread["id"] == "worker").unwrap();
                            worker["pendingBackgroundTasks"] =
                                json!([{"kind":"command","taskId":"background-1"}]);
                        }
                        1 | 2 => rows.retain(|thread| thread["id"] != "worker"),
                        _ => unreachable!(),
                    }
                    archive_snapshot_reply(request, 5, &rows)
                }
                Some("orchestration.subscribeThread") => {
                    assert_eq!(request["payload"]["threadId"], "worker");
                    let cause = if mode == 2 {
                        json!({"name":"ProjectionStoreThreadNotFoundError",
                            "message":"No orchestration projection exists for thread worker."})
                    } else {
                        json!({"name":"OrchestratorProjectionError","message":"Temporarily unavailable"})
                    };
                    json!({"_tag":"Exit","requestId":id,"exit":{"_tag":"Failure","cause":[
                        {"_tag":"Fail","error":{"_tag":"OrchestrationV2GetThreadProjectionError",
                            "threadId":"worker","cause":cause}}
                    ]}})
                }
                tag => panic!("unexpected native request: {tag:?}"),
            }
        }
    }).await;
    service.host = host;
    service
        .host
        .fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":5,"projects":[],"threads":[]
        }}));
    assert!(matches!(
        service.archive_done(&row).await,
        Err(ServiceError::CheckoutRetained(cause)) if cause.contains("every task thread is idle")
    ));
    assert!(base.is_dir());
    mode.store(1, Ordering::Relaxed);
    assert!(matches!(
        service.archive_done(&row).await,
        Err(ServiceError::CheckoutRetained(cause)) if cause.contains("idle or gone")
    ));
    assert!(base.is_dir());
    mode.store(2, Ordering::Relaxed);
    assert_eq!(service.archive_done(&row).await.unwrap(), Action::Nothing);
    assert!(!base.exists());
}

#[tokio::test]
async fn terminal_worktree_without_dot_git_is_trashed_once_and_next_pass_is_quiet() {
    let (home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    let (row, _) = settled_cleanup_task(&service, home.path(), false).await;
    let head = service.fixture().start.clone();
    let (forge, _forge) = publish_checkout_forge(head.clone()).await;
    service.forge = forge;
    service.set_fixture_acp_provider("fixture");
    let route = service.project_for(row.task.identity()).await.unwrap();
    let (base, roles) = {
        let worktrees = service.worktrees();
        let checkout = worktrees
            .checkout(
                &service.fixture().checkout,
                REPOSITORY,
                &row.task.identity().id,
            )
            .unwrap();
        checkout.allocate(&head).unwrap();
        let binding = route.binding(&checkout).unwrap();
        (
            checkout.path().to_owned(),
            archived_checkout_rows(&binding, &row.task),
        )
    };
    let (host, _host) =
        native_fixture(move |request| archive_snapshot_reply(request, 5, &roles)).await;
    service.host = host;
    service
        .host
        .fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":5,"projects":[],"threads":[]
        }}));

    std::fs::remove_file(base.join(".git")).unwrap();
    assert_eq!(service.archive_done(&row).await.unwrap(), Action::Nothing);
    assert!(!base.exists());
    assert!(
        service
            .history(&row.task.identity().id, None, 25)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.content.kind == "checkout_process_sweep"),
        "a detached checkout gets the terminal process sweep"
    );
    let trash_dir = service.storage.work().path().join(".trash");
    let trashed: Vec<_> = std::fs::read_dir(&trash_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(trashed.len(), 1);
    assert!(trashed[0].join(".nucleus-trash").is_file());
    let listed = String::from_utf8(
        std::process::Command::new("git")
            .args(["worktree", "list", "--porcelain"])
            .current_dir(&service.fixture().checkout)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(!listed.contains(&row.task.identity().id));

    let logs_before = crate::diagnostics::TEST_LINES.lock().unwrap().len();
    assert_eq!(service.archive_done(&row).await.unwrap(), Action::Nothing);
    assert_eq!(std::fs::read_dir(&trash_dir).unwrap().count(), 1);
    let new_logs: Vec<_> = crate::diagnostics::TEST_LINES.lock().unwrap()[logs_before..]
        .iter()
        .filter(|line| line.contains(&row.task.identity().id))
        .cloned()
        .collect();
    assert!(
        new_logs.is_empty(),
        "unexpected logs on second pass: {new_logs:?}"
    );
}

#[tokio::test]
async fn non_terminal_worktree_without_dot_git_is_left_alone() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let head = service.fixture().start.clone();
    let id = "active-missing-git";
    let (template, _, _) = reservation(id, Entry::Brief, &head);
    let task = Task::new(template.identity().clone(), "Active task".into(), None);
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &task,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    let row = service.task(id).await.unwrap();
    assert!(!row.task.phase().is_terminal());

    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&service.fixture().checkout, REPOSITORY, id)
        .unwrap();
    checkout.allocate(&head).unwrap();
    std::fs::write(checkout.path().join("CLAUDE.md"), "keep").unwrap();
    std::fs::create_dir_all(checkout.path().join("apps")).unwrap();
    std::fs::remove_file(checkout.path().join(".git")).unwrap();
    let status = std::process::Command::new("git")
        .args(["worktree", "prune"])
        .current_dir(&service.fixture().checkout)
        .status()
        .unwrap();
    assert!(status.success());

    assert_eq!(service.archive_done(&row).await.unwrap(), Action::Nothing);
    assert!(checkout.path().is_dir());
    assert_eq!(
        std::fs::read_to_string(checkout.path().join("CLAUDE.md")).unwrap(),
        "keep"
    );
    let trash_dir = service.storage.work().path().join(".trash");
    assert!(!trash_dir.exists() || std::fs::read_dir(&trash_dir).unwrap().count() == 0);
}

#[tokio::test]
async fn normal_terminal_worktree_still_retires_as_today() {
    let (home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    let (row, _) = settled_cleanup_task(&service, home.path(), false).await;
    let head = service.fixture().start.clone();
    let (forge, _forge) = publish_checkout_forge(head.clone()).await;
    service.forge = forge;
    service.set_fixture_acp_provider("fixture");
    let route = service.project_for(row.task.identity()).await.unwrap();
    let (base, roles) = {
        let worktrees = service.worktrees();
        let checkout = worktrees
            .checkout(
                &service.fixture().checkout,
                REPOSITORY,
                &row.task.identity().id,
            )
            .unwrap();
        checkout.allocate(&head).unwrap();
        let binding = route.binding(&checkout).unwrap();
        (
            checkout.path().to_owned(),
            archived_checkout_rows(&binding, &row.task),
        )
    };
    let (host, _host) =
        native_fixture(move |request| archive_snapshot_reply(request, 5, &roles)).await;
    service.host = host;
    service
        .host
        .fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":5,"projects":[],"threads":[]
        }}));

    // A normal worktree with local changes is still retained by custody checks.
    let draft = base.join("draft.md");
    std::fs::write(&draft, "unpublished").unwrap();
    assert!(matches!(
        service.archive_done(&row).await,
        Err(ServiceError::CheckoutRetained(_))
    ));
    assert!(base.is_dir());
    std::fs::remove_file(&draft).unwrap();

    // Once clean at the published head, it retires to trash and removes its registration.
    assert_eq!(service.archive_done(&row).await.unwrap(), Action::Nothing);
    assert!(!base.exists());
    let trash_dir = service.storage.work().path().join(".trash");
    assert_eq!(std::fs::read_dir(&trash_dir).unwrap().count(), 1);
    let listed = String::from_utf8(
        std::process::Command::new("git")
            .args(["worktree", "list", "--porcelain"])
            .current_dir(&service.fixture().checkout)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(!listed.contains(&row.task.identity().id));
    assert_eq!(service.archive_done(&row).await.unwrap(), Action::Nothing);
    assert_eq!(std::fs::read_dir(&trash_dir).unwrap().count(), 1);
}

// A native host that accepts control commands and records them.
async fn recording_host(
    archive_sequence: u64,
    refuse: Arc<AtomicBool>,
) -> (
    T3,
    Arc<std::sync::Mutex<Vec<Value>>>,
    tokio::task::JoinHandle<()>,
) {
    let commands = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let (host, server) = native_fixture({
        let commands = Arc::clone(&commands);
        move |request| match request["tag"].as_str() {
            Some("orchestration.getArchivedShellSnapshot") => {
                archive_snapshot_reply(request, archive_sequence, &[])
            }
            Some("orchestration.dispatchCommand") => {
                commands.lock().unwrap().push(request["payload"].clone());
                if refuse.load(Ordering::Relaxed) {
                    return json!({"_tag":"Exit","requestId":request["id"],"exit":{"_tag":"Failure",
                        "cause":[{"_tag":"Fail","error":{"_tag":"Unavailable"}}]}});
                }
                json!({"_tag":"Exit","requestId":request["id"],"exit":{"_tag":"Success","value":{}}})
            }
            tag => panic!("unexpected native request: {tag:?}"),
        }
    })
    .await;
    (host, commands, server)
}

struct MergedCloseout {
    home: tempfile::TempDir,
    servers: Vec<tokio::task::JoinHandle<()>>,
    service: Service,
    row: TaskRow,
    binding: Binding,
    checkout_path: PathBuf,
    project_root: String,
    rows: Vec<Value>,
    worker: String,
    commands: Arc<std::sync::Mutex<Vec<Value>>>,
    refuse: Arc<AtomicBool>,
}

impl MergedCloseout {
    async fn new(id: &str) -> Self {
        Self::with_source(id, None).await
    }

    async fn with_source(id: &str, source: Option<&str>) -> Self {
        let (home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
        if let Some(source) = source {
            let repo = service.fixture().checkout;
            fs::write(repo.join("source"), source).unwrap();
            git(&repo, &["add", "source"]);
            crate::tests::create_fixture_commit(&repo, "Fixture source");
        }
        let head = service.fixture().start.clone();
        let (mut task, mut observation) = code_task_at_merge(id, &head);
        let (forge, forge_server) = merged_closeout_forge(&head).await;
        service.forge = forge;
        let refuse = Arc::new(AtomicBool::new(false));
        let (host, commands, host_server) = recording_host(100, Arc::clone(&refuse)).await;
        service.host = host;
        let (binding, checkout_path, project_root) = {
            let worktrees = service.worktrees();
            let checkout = worktrees
                .checkout(&service.fixture().checkout, REPOSITORY, id)
                .unwrap();
            checkout.allocate(&head).unwrap();
            let route = service.project_for(task.identity()).await.unwrap();
            (
                route.binding(&checkout).unwrap(),
                checkout.path().to_owned(),
                route.checkout.to_str().unwrap().to_owned(),
            )
        };
        observation.forge = Observed::Known(Forge::Merged {
            pr: task.pull_request().unwrap().clone(),
            commit: head,
        });
        assert_eq!(
            task.reconcile(&observation),
            Action::Advance(Phase::Closing)
        );
        let row = {
            let mut state = service.state.lock().await;
            state
                .store
                .create_with_facts(
                    &task,
                    &event("fixture"),
                    nucleus_store::TaskAdmissionFacts::default(),
                )
                .unwrap();
            service.lookup(&state, id).unwrap()
        };
        let mut rows = live_checkout_rows(&binding, &row.task);
        for row in &mut rows {
            row["latestRunId"] = json!("run-1");
        }
        let worker = task.threads().get(Role::Worker).unwrap().to_owned();
        Self {
            home,
            servers: vec![forge_server, host_server],
            service,
            row,
            binding,
            checkout_path,
            project_root,
            rows,
            worker,
            commands,
            refuse,
        }
    }

    // A new service over the same durable store, with the same T3 and forge servers.
    async fn restart(mut self) -> Self {
        let endpoint = self.service.host.endpoint().to_owned();
        let forge = std::mem::replace(&mut self.service.forge, GitHub::new("fixture").unwrap());
        let id = self.row.task.identity().id.clone();
        let Self {
            home,
            servers,
            service,
            binding,
            checkout_path,
            project_root,
            rows,
            worker,
            commands,
            refuse,
            ..
        } = self;
        drop(service);
        let settings = crate::SettingsFile::open(&home.path().canonicalize().unwrap()).unwrap();
        let service = Service::open_projects(
            settings.lock_profile().unwrap(),
            "fixture-acp".into(),
            T3::new(&endpoint, "fixture").unwrap(),
            forge,
            "127.0.0.1:9".parse().unwrap(),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        let row = service.task(&id).await.unwrap();
        Self {
            home,
            servers,
            service,
            row,
            binding,
            checkout_path,
            project_root,
            rows,
            worker,
            commands,
            refuse,
        }
    }

    fn publish(&self, sequence: u64, leftover: impl FnOnce(&mut Value)) {
        let mut rows = self.rows.clone();
        leftover(
            rows.iter_mut()
                .find(|thread| thread["id"] == self.worker.as_str())
                .unwrap(),
        );
        self.service.host.fixture_held_shell(&json!({
            "kind":"snapshot","snapshot":{"snapshotSequence":sequence,"threads":rows,
                "projects":[{"id":self.binding.project_id,"workspaceRoot":self.project_root}]}
        }));
    }

    async fn advance(&self) -> Result<Action, ServiceError> {
        self.service
            .advance(&self.row, &self.service.host.fixture_pass())
            .await
    }

    async fn assert_restore_refuses_recreated_path(&mut self) {
        // Recreate the original path after recovery has proved it absent.
        // The pending checkout and its Git registration must survive.
        let git_root = self.home.path().join("restore-gate");
        fs::create_dir(&git_root).unwrap();
        self.service.git = LocalGit(git_root.clone());
        let gate = ReleaseGit(git_gate::install(git_root));
        gate.0.only.set("after-claim").unwrap();
        let recreate = async {
            gate.wait_for_call(1).await;
            fs::create_dir(&self.checkout_path).unwrap();
            fs::write(self.checkout_path.join("keep"), "recreated").unwrap();
            gate.0.release();
        };
        let worktrees = self.service.worktrees();
        let checkout = worktrees
            .checkout(
                &self.service.fixture().checkout,
                REPOSITORY,
                &self.row.task.identity().id,
            )
            .unwrap();
        let _fence = self.service.effect(&self.row).await.unwrap();
        let (result, ()) = tokio::join!(
            self.service.retire_guarded_if_idle(
                &self.row.task,
                &self.binding,
                &checkout,
                RetireMode::Checkout(Workspace::Absent, None),
            ),
            recreate
        );
        assert_eq!(result.unwrap(), Retirement::Retained);
        assert_eq!(
            fs::read_to_string(self.checkout_path.join("keep")).unwrap(),
            "recreated"
        );
        fs::rename(&self.checkout_path, self.home.path().join("recreated")).unwrap();
    }

    fn stops(&self) -> Vec<Value> {
        self.commands.lock().unwrap().clone()
    }
}

fn background_leftover(worker: &mut Value) {
    worker["pendingBackgroundTasks"] = json!([{"kind":"command","taskId":"ghost"}]);
}

fn request_leftover(worker: &mut Value) {
    worker["pendingRuntimeRequest"] = json!({"kind":"user-input","requestId":"report-ticket"});
}

#[tokio::test]
async fn stop_after_git_confirmation_keeps_a_merged_task_closing() {
    let mut closeout = MergedCloseout::new("closing").await;
    closeout.publish(1, |_| ());
    let git_root = closeout.home.path().join("confirmed-removal");
    fs::create_dir(&git_root).unwrap();
    closeout.service.git = LocalGit(git_root.clone());
    // Move to pending, finalize the trash move, remove the registration, then confirm.
    let gate = ReleaseGit(git_gate::install_after(git_root, 3));
    gate.0.only.set("after-claim").unwrap();
    let stop = async {
        gate.wait_for_call(4).await;
        change_retirement_dispatch(&closeout.service, DispatchMode::Stopped).await;
        gate.0.release();
    };
    let (result, ()) = tokio::join!(closeout.advance(), stop);
    assert!(
        matches!(result, Ok(Action::Wait(WaitReason::Stopping))),
        "{result:?}"
    );
    assert_eq!(
        closeout.service.task("closing").await.unwrap().task.phase(),
        Phase::Closing
    );
    assert!(!closeout.checkout_path.exists());
    for server in closeout.servers {
        server.abort();
    }
}

#[tokio::test]
async fn interrupted_retirement_recovers_late_source_changes_after_restart() {
    use std::io::Write as _;

    for advance_ref in [false, true] {
        let mut closeout = MergedCloseout::with_source("closing", Some("published source")).await;
        let repo = closeout.service.fixture().checkout;
        let head = git(&repo, &["rev-parse", "HEAD"]);
        let branch = "refs/heads/ns-closing";
        // The new commit has the same tree, so status alone cannot see the changed ref.
        let new_tip = git(
            &repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                &head,
                "-m",
                "Unpublished tip",
            ],
        );
        let admin = PathBuf::from(git(
            &closeout.checkout_path,
            &["rev-parse", "--absolute-git-dir"],
        ));
        let symbolic_head = fs::read(admin.join("HEAD")).unwrap();
        let mut source = fs::OpenOptions::new()
            .write(true)
            .open(closeout.checkout_path.join("source"))
            .unwrap();
        let git_root = closeout.home.path().join("late-git");
        fs::create_dir(&git_root).unwrap();
        closeout.service.git = LocalGit(git_root.clone());
        let gate = ReleaseGit(git_gate::install(git_root));
        gate.0.only.set("--work-tree").unwrap();
        closeout.publish(1, |_| ());
        let interrupt = async {
            gate.wait_for_call(1).await;
            assert!(!closeout.checkout_path.exists());
            if advance_ref {
                git(&repo, &["update-ref", branch, &new_tip, &head]);
            } else {
                // Same inode and file length. The edit is through an already-open handle.
                source.write_all(b"modified source!").unwrap();
            }
            change_retirement_dispatch(&closeout.service, DispatchMode::Stopped).await;
            gate.0.release();
        };
        let (result, ()) = tokio::join!(closeout.advance(), interrupt);
        assert!(
            matches!(result, Ok(Action::Wait(WaitReason::Stopping))),
            "{result:?}"
        );
        assert!(!closeout.checkout_path.exists());
        let trash = closeout.service.storage.work().path().join(".trash");
        let pending = fs::read_dir(&trash)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "pending"))
            .unwrap();
        let bytes = if advance_ref {
            "published source"
        } else {
            "modified source!"
        };
        let tip = if advance_ref { &new_tip } else { &head };
        let assert_git = || {
            assert_eq!(fs::read(admin.join("HEAD")).unwrap(), symbolic_head);
            assert_eq!(git(&repo, &["rev-parse", branch]), *tip);
            assert_eq!(git(&repo, &["rev-parse", "refs/heads/main"]), head);
            assert!(git(&repo, &["worktree", "list", "--porcelain"]).contains(branch));
        };
        assert_git();
        assert_eq!(fs::read_to_string(pending.join("source")).unwrap(), bytes);
        nucleus_work::prune_trash(closeout.service.storage.work(), u64::MAX, |_| true).unwrap();
        assert_eq!(fs::read_to_string(pending.join("source")).unwrap(), bytes);

        let mut closeout = closeout.restart().await;
        closeout.publish(2, |_| ());
        assert_eq!(
            closeout.service.dispatch_mode().await,
            DispatchMode::Stopped
        );
        assert_eq!(fs::read_to_string(pending.join("source")).unwrap(), bytes);
        assert_git();
        change_retirement_dispatch(&closeout.service, DispatchMode::Running).await;
        if advance_ref {
            closeout.assert_restore_refuses_recreated_path().await;
            assert_eq!(fs::read_to_string(pending.join("source")).unwrap(), bytes);
        }
        let result = closeout.advance().await;
        assert!(matches!(result, Ok(Action::Close { .. })), "{result:?}");
        assert_eq!(
            fs::read_to_string(closeout.checkout_path.join("source")).unwrap(),
            bytes
        );
        assert_git();
        assert_eq!(fs::read_dir(trash).unwrap().count(), 0);
        for server in closeout.servers {
            server.abort();
        }
    }
}

async fn change_retirement_dispatch(service: &Service, mode: DispatchMode) {
    let revision = service
        .settings
        .read::<nucleus_store::DispatchSettings>()
        .unwrap()
        .revision;
    let mut state = service.state.lock().await;
    service
        .publish_dispatch(&mut state, revision, move |dispatch| {
            dispatch.mode = mode;
            Ok(())
        })
        .await
        .unwrap();
    if mode == DispatchMode::Stopped {
        state.deliver_stop().unwrap();
    }
}

#[tokio::test]
async fn a_merged_task_with_an_open_request_finishes_after_one_stop() {
    let closeout = MergedCloseout::new("closing").await;
    closeout.publish(1, request_leftover);
    let result = closeout.advance().await;
    assert!(matches!(result, Ok(Action::Close { .. })), "{result:?}");
    let id = &closeout.row.task.identity().id;
    assert_eq!(
        closeout.service.task(id).await.unwrap().task.phase(),
        Phase::Done
    );
    assert!(!closeout.checkout_path.exists());
    // Only the stop is sent. Nucleus never answers the request.
    let stops = closeout.stops();
    assert_eq!(stops.len(), 1, "{stops:?}");
    assert_eq!(stops[0]["type"], "thread.stop");
    assert_eq!(stops[0]["threadId"], closeout.worker.as_str());
}

#[tokio::test]
async fn a_stop_is_not_sent_when_the_thread_starts_a_new_turn_before_dispatch() {
    let closeout = MergedCloseout::new("closing").await;
    closeout.publish(1, request_leftover);
    let worktrees = closeout.service.worktrees();
    let checkout = worktrees
        .checkout(
            &closeout.service.fixture().checkout,
            REPOSITORY,
            &closeout.row.task.identity().id,
        )
        .unwrap();
    // The dispatch gate waits on this lock while the thread starts a new turn.
    let projects = closeout.service.project_writes.write().await;
    let stop = closeout.service.stop_role_leftovers(
        &closeout.row.task,
        &closeout.binding,
        &checkout,
        true,
    );
    let new_turn = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        closeout.publish(2, |worker| {
            worker["status"] = json!("running");
            worker["activeRunId"] = json!("run-2");
            worker["latestRunId"] = json!("run-2");
        });
        drop(projects);
    };
    let (result, ()) = tokio::join!(stop, new_turn);
    assert!(result.unwrap().is_empty());
    assert!(closeout.stops().is_empty());
    let id = &closeout.row.task.identity().id;
    let state = closeout.service.state.lock().await;
    assert!(state.store.role_leftover_stops(id).unwrap().is_empty());
}

#[tokio::test]
async fn a_stop_refused_before_the_wire_is_planned_again_and_sent_once() {
    for (leftover, background) in [
        (background_leftover as fn(&mut Value), true),
        (request_leftover, false),
    ] {
        let closeout = MergedCloseout::new("closing").await;
        let id = closeout.row.task.identity().id.clone();
        closeout.publish(1, leftover);
        let stopped = closeout.service.role_stops(&id).await.unwrap();
        let mut planned =
            closeout
                .service
                .host
                .role_leftovers(&closeout.binding, &closeout.row.task, &stopped);
        assert_eq!(planned.len(), 1);
        // The row changes after the stop is planned and before it is written. It keeps the
        // same latest run and the same leftover.
        closeout.publish(2, |worker| {
            leftover(worker);
            worker["updatedAt"] = json!("2026-12-01T12:00:00Z");
        });
        closeout
            .service
            .send_leftover_stop(&id, planned.remove(0))
            .await
            .unwrap();
        assert!(closeout.stops().is_empty());
        let state = closeout.service.state.lock().await;
        assert!(state.store.role_leftover_stops(&id).unwrap().is_empty());
        drop(state);
        // A later pass plans a fresh stop for the same run and sends it once.
        let result = closeout.advance().await;
        assert_eq!(closeout.stops().len(), 1, "{result:?}");
        if background {
            assert!(
                matches!(result, Err(ServiceError::CloseoutQuiet)),
                "{result:?}"
            );
            closeout.publish(3, background_leftover);
            let result = closeout.advance().await;
            assert!(
                matches!(result, Err(ServiceError::CloseoutLeftover(_))),
                "{result:?}"
            );
        } else {
            assert!(matches!(result, Ok(Action::Close { .. })), "{result:?}");
        }
        assert_eq!(closeout.stops().len(), 1);
    }
}

#[tokio::test]
async fn a_failed_stop_is_never_retried_across_passes_or_a_restart() {
    let closeout = MergedCloseout::new("closing").await;
    closeout.refuse.store(true, Ordering::Relaxed);
    closeout.publish(1, background_leftover);
    let first = closeout.advance().await;
    assert!(
        matches!(first, Err(ServiceError::CloseoutQuiet)),
        "{first:?}"
    );
    let id = closeout.row.task.identity().id.clone();
    let result = closeout
        .service
        .history(&id, None, 30)
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.content.kind == "role_leftover_stop_result")
        .expect("the refused stop is recorded");
    assert!(result.content.detail.contains(&closeout.worker));
    let closeout = closeout.restart().await;
    closeout.publish(2, background_leftover);
    for _ in 0..2 {
        let result = closeout.advance().await;
        assert!(
            matches!(&result, Err(ServiceError::CloseoutLeftover(thread)) if *thread == closeout.worker),
            "{result:?}"
        );
    }
    assert_eq!(closeout.stops().len(), 1);
}

#[tokio::test]
async fn a_failed_stop_still_releases_an_open_request() {
    let closeout = MergedCloseout::new("closing").await;
    closeout.refuse.store(true, Ordering::Relaxed);
    closeout.publish(1, request_leftover);
    let result = closeout.advance().await;
    assert!(matches!(result, Ok(Action::Close { .. })), "{result:?}");
    assert_eq!(closeout.stops().len(), 1);
}

#[tokio::test]
async fn one_stop_survives_an_engine_restart() {
    let closeout = MergedCloseout::new("closing").await;
    closeout.publish(1, background_leftover);
    let first = closeout.advance().await;
    assert!(
        matches!(first, Err(ServiceError::CloseoutQuiet)),
        "{first:?}"
    );
    let closeout = closeout.restart().await;
    closeout.publish(2, background_leftover);
    let result = closeout.advance().await;
    assert!(
        matches!(&result, Err(ServiceError::CloseoutLeftover(thread)) if *thread == closeout.worker),
        "{result:?}"
    );
    closeout.publish(3, |_| ());
    let result = closeout.advance().await;
    assert!(matches!(result, Ok(Action::Close { .. })), "{result:?}");
    assert_eq!(closeout.stops().len(), 1);
}

#[tokio::test]
async fn a_surviving_background_entry_keeps_blocking_and_names_its_thread() {
    let closeout = MergedCloseout::new("closing").await;
    let id = &closeout.row.task.identity().id;
    closeout.publish(1, background_leftover);
    // The pass that sends the stop cannot yet tell whether the stop worked.
    let first = closeout.advance().await;
    assert!(
        matches!(first, Err(ServiceError::CloseoutQuiet)),
        "{first:?}"
    );
    assert_eq!(closeout.stops().len(), 1);
    let stored = closeout
        .service
        .state
        .lock()
        .await
        .store
        .role_leftover_stops(id)
        .unwrap();
    assert_eq!(stored, [(closeout.worker.clone(), "run-1".to_owned())]);

    // Later passes and a repeated shell never send the stop again.
    for sequence in 2..4 {
        closeout.publish(sequence, background_leftover);
        let result = closeout.advance().await;
        assert!(
            matches!(&result, Err(ServiceError::CloseoutLeftover(thread)) if *thread == closeout.worker),
            "{result:?}"
        );
        let message = result.unwrap_err().to_string();
        assert!(message.contains(&closeout.worker) && message.contains("move done"));
    }
    assert_eq!(closeout.stops().len(), 1);
    assert!(closeout.checkout_path.exists());

    // Once T3 clears the entry the task finishes without a second stop.
    closeout.publish(4, |_| ());
    let result = closeout.advance().await;
    assert!(matches!(result, Ok(Action::Close { .. })), "{result:?}");
    assert_eq!(closeout.stops().len(), 1);
}

#[tokio::test]
async fn an_unmerged_task_with_the_same_leftovers_still_waits() {
    for leftover in [background_leftover, request_leftover] {
        let closeout = MergedCloseout::new("closing").await;
        closeout.publish(1, leftover);
        let worktrees = closeout.service.worktrees();
        let checkout = worktrees
            .checkout(
                &closeout.service.fixture().checkout,
                REPOSITORY,
                &closeout.row.task.identity().id,
            )
            .unwrap();
        let stopped = closeout
            .service
            .stop_role_leftovers(&closeout.row.task, &closeout.binding, &checkout, false)
            .await
            .unwrap();
        assert!(stopped.is_empty());
        let result = closeout
            .service
            .retire_guarded_if_idle(
                &closeout.row.task,
                &closeout.binding,
                &checkout,
                RetireMode::Checkout(Workspace::Absent, None),
            )
            .await;
        assert!(
            matches!(result, Err(ServiceError::Host(HostError::RowChildBusy))),
            "{result:?}"
        );
        assert!(matches!(
            closeout
                .service
                .host
                .require_idle_roles(&closeout.binding, &closeout.row.task),
            Err(HostError::RowChildBusy)
        ));
        assert!(closeout.stops().is_empty());
        assert!(closeout.checkout_path.exists());
    }
}
