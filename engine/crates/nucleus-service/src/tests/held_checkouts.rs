//! One task's slow checkout work leaves planner requests and other tasks moving
//! (Spec 070, Pass and persistence).
//! Each case holds a real Git command at a barrier while the normal scheduler
//! and API keep running.

use std::{ops::ControlFlow, time::Duration};

use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use tokio::task::JoinHandle;
use tower::ServiceExt as _;

use super::*;
use crate::{
    profiles::tests::{NativeRuns, native_response, publish_parent_shell},
    project::{LocalGit, git_gate},
    schedule::Priority,
};

const KEY: [u8; 32] = [7; 32];
const T3_KEY: [u8; 32] = [8; 32];
const PLANNER: &str = "fixture-planner";
/// Bounds every wait in these fixtures. A loaded host runs each Git step far
/// slower than an idle one, so this is generous.
const DEADLINE: Duration = Duration::from_mins(3);

/// Make the running scheduler re-read the timers a test has just changed, and
/// wait until all `passes` have parked again with them. Each wait consumed
/// what this wake left behind, so no stored wake is left for a later release.
/// The wake only re-reads timers; it never starts a task.
pub(super) async fn reread_timers(service: &crate::Service, passes: u64) {
    use std::sync::atomic::Ordering::SeqCst;
    // Read `woke` first: it never passes `parked`, so the difference holds.
    let woke = service.waits.woke.load(SeqCst);
    service.wake.notify_one();
    tokio::time::timeout(DEADLINE, async {
        loop {
            let woke_now = service.waits.woke.load(SeqCst);
            let parked = service.waits.parked.load(SeqCst);
            if woke_now > woke && parked - woke_now == passes {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("every scheduler pass parked again with its timers re-read");
}

/// A held checkout call outlasts every case here, so no ordering fixture
/// reaches its volume deadline. Tests about a deadline bound their own call.
const HELD_CALL: Duration = Duration::from_hours(1);
const SLOW: &str = "slow";
const SECOND: &str = "second";
const BY_PLANNER: &str = "by-planner";

/// An isolated service over synthetic repositories, a loopback T3 and GitHub.
struct Fixture {
    _home: tempfile::TempDir,
    held_git: PathBuf,
    service: Arc<Service>,
    api: Router,
    gate: Arc<git_gate::Gate>,
    running: Vec<JoinHandle<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Release held Git calls even when an assertion fails.
        self.gate.release();
        for task in &self.running {
            task.abort();
        }
    }
}

fn planner_thread(request: &Value) -> Value {
    json!({"_tag":"Chunk", "requestId":request["id"], "values":[
        {"kind":"snapshot", "snapshotSequence":16, "projection":{"thread":{
            "id":PLANNER, "projectId":HOST_PROJECT, "archivedAt":null,
            "parentThreadId":null, "providerInstanceId":null, "settledAt":null,
        }, "messages":[], "runs":[]}},
        {"kind":"synchronized"},
    ]})
}

/// Hold the engine's first Git command carrying `held`, after `skip` others.
async fn fixture_service(held: &'static str, skip: usize) -> Fixture {
    let api = Router::new().route(
        &format!("/repos/{REPOSITORY}/pulls"),
        get(|| async { Json(Vec::<Value>::new()) }),
    );
    fixture_service_with_forge(held, skip, api).await
}

async fn fixture_service_with_forge(held: &'static str, skip: usize, api: Router) -> Fixture {
    let (forge, forge_server) = serve_forge(api).await;
    let (home, mut service) = registry_fixture(forge);
    let root = service.fixture().checkout.clone();
    let runs = Arc::new(std::sync::Mutex::new(NativeRuns::default()));
    let native_root = root.clone();
    let (host, native) = native_fixture(move |request| {
        if request["tag"] == "orchestration.subscribeThread"
            && request["payload"]["threadId"] == PLANNER
        {
            return planner_thread(request);
        }
        if request["tag"] == "orchestration.getArchivedShellSnapshot" {
            return json!({"_tag":"Exit", "requestId":request["id"],
                "exit":{"_tag":"Success", "value":{"snapshotSequence":16, "threads":[]}}});
        }
        // The planner accepts any notice.
        if request["payload"]["type"] == "message.dispatch"
            && request["payload"]["threadId"] == PLANNER
        {
            return json!({"_tag":"Exit", "requestId":request["id"],
                "exit":{"_tag":"Success", "value":{"sequence":17}}});
        }
        native_response(request, &native_root, &mut runs.lock().unwrap())
    })
    .await;
    service.host = host.with_quiet_fixture_processes();
    service.set_fixture_acp_provider("fixture-acp");
    service.volume.check = HELD_CALL;
    service.volume.change = HELD_CALL;
    let held_git = home.path().join("held-git");
    std::fs::create_dir(&held_git).unwrap();
    let gate = git_gate::install_after(held_git.clone(), skip);
    gate.only.set(held).unwrap();
    gate.holds.store(1, Ordering::SeqCst);
    service.git = LocalGit(held_git.clone());
    publish_parent_shell(&service).await;
    let service = Arc::new(service);
    let api = crate::router_with_t3_callers(
        Arc::clone(&service),
        [crate::Controller {
            credential: KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
        Some(T3_KEY),
    );
    Fixture {
        _home: home,
        held_git,
        service,
        api,
        gate,
        running: vec![forge_server, native],
    }
}

impl Fixture {
    /// The scheduler as the engine runs it.
    fn start(&mut self) {
        let scheduler = Arc::clone(&self.service).run_scheduler(|pass| {
            for outcome in pass.expect("scheduler pass") {
                if let Err(error) = outcome.result {
                    eprintln!("{}: {error}", outcome.task);
                }
            }
        });
        self.running.push(tokio::spawn(scheduler));
    }

    fn entered(&self) -> usize {
        self.gate.entered.load(Ordering::SeqCst)
    }

    async fn held(&self, count: usize) {
        tokio::time::timeout(DEADLINE, async {
            while self.entered() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the held Git call started");
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        planner: bool,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let key = if planner { T3_KEY } else { KEY };
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:9")
            .header("authorization", format!("Bearer {}", hex::encode(key)))
            .header("content-type", "application/json");
        if planner {
            request = request.header("x-nucleus-t3-caller", PLANNER);
        }
        let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
        let response = tokio::time::timeout(
            DEADLINE,
            self.api.clone().oneshot(request.body(body).unwrap()),
        )
        .await
        .expect("the request answers while checkout work is held")
        .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn admit(&self, id: &str, planner: bool) {
        let (status, body) = self
            .request(
                Method::POST,
                "/v1/planning/tasks",
                planner,
                Some(json!({
                    "id":id, "reference":id, "repository":REPOSITORY,
                    "brief":"---\nqueue:\n  complexity: medium\n---\n# Synthetic change",
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    async fn row(&self, id: &str) -> TaskRow {
        self.service.task(id).await.expect("stored task")
    }

    /// Let the fake host start parent turns until `done` holds.
    async fn drive(
        &self,
        id: &str,
        what: &str,
        done: impl Fn(&TaskRow, Option<WaitReason>) -> bool,
    ) {
        let driven = tokio::time::timeout(DEADLINE, async {
            loop {
                let row = self.row(id).await;
                let wait = self.service.state.lock().await.wait_reason(id);
                if done(&row, wait) {
                    return;
                }
                // The fake host starts accepted parent turns before the next
                // decision. A shell it publishes during a send leaves that
                // send unknown, so ask again without the host's retry delay.
                if matches!(wait, Some(WaitReason::Starting | WaitReason::HostUnknown)) {
                    publish_parent_shell(&self.service).await;
                    let mut state = self.service.state.lock().await;
                    state.schedule.wake(id, Instant::now(), Priority::Wake);
                    self.service.wake.notify_one();
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        if driven.is_err() {
            let wait = self.service.state.lock().await.wait_reason(id);
            panic!(
                "{id} did not reach {what}: {wait:?} {:?}",
                self.row(id).await.task
            );
        }
    }

    async fn launched(&self, id: &str) {
        self.drive(id, "a sent run", |row, _| sent(row)).await;
    }

    /// Repeated wakes for a task in progress stay pending and start nothing.
    async fn wake_repeatedly(&self, id: &str) {
        let before = self.row(id).await;
        for _ in 0..8 {
            self.service
                .state
                .lock()
                .await
                .schedule
                .wake(id, Instant::now(), Priority::Wake);
            self.service.wake.notify_one();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let state = self.service.state.lock().await;
        assert!(
            state.schedule.due(id).is_some(),
            "no pass may take a task another is advancing"
        );
        assert_eq!(state.store.row(id).unwrap().unwrap(), before);
    }

    fn checkout(&self, id: &str) -> PathBuf {
        checkout_path(self.service.storage.work().path(), REPOSITORY, id)
    }

    /// The registered repository holds exactly one worktree for the task.
    fn assert_one_checkout(&self, id: &str) {
        let listed = git(&self.service.fixture().checkout, &["worktree", "list"]);
        let branch = format!("[ns-{id}]");
        assert_eq!(listed.matches(&branch).count(), 1, "{listed}");
        assert_eq!(
            git(&self.checkout(id), &["rev-parse", "HEAD"]),
            self.service.fixture().start.as_str()
        );
    }
}

fn one_slot() -> nucleus_store::DispatchSettings {
    nucleus_store::DispatchSettings {
        heavy_slots: 1,
        total_slots: 1,
        project_default_slots: 1,
        ..Default::default()
    }
}

async fn allocate(
    service: Arc<Service>,
    id: &'static str,
) -> Result<ControlFlow<WaitReason, Workspace>, ServiceError> {
    let row = service.task(id).await.unwrap();
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&service.fixture().checkout, REPOSITORY, id)
        .unwrap();
    service.allocate_checkout(&row.task, &checkout, None).await
}

fn sent(row: &TaskRow) -> bool {
    row.task
        .run()
        .is_some_and(|run| run.last_send_at_ms().is_some())
}

#[tokio::test]
async fn a_held_allocation_leaves_the_planner_moving_and_queues_other_checkouts() {
    let mut fixture = fixture_service("add", 0).await;
    fixture.admit(SLOW, false).await;
    fixture.start();
    fixture.held(1).await;

    // A first-contact planner is verified, which writes Projects, and admits.
    fixture.admit(BY_PLANNER, true).await;
    fixture.admit(SECOND, false).await;
    fixture
        .drive(SECOND, "allocation retry", |_, wait| {
            wait == Some(WaitReason::Starting)
        })
        .await;
    fixture
        .drive(BY_PLANNER, "allocation retry", |_, wait| {
            wait == Some(WaitReason::Starting)
        })
        .await;
    fixture.wake_repeatedly(SLOW).await;
    assert_eq!(fixture.entered(), 1, "same-repository checkouts wait");
    assert!(fixture.row(SLOW).await.task.run().is_none());

    // A project change completes while the allocation is held.
    let (status, body) = fixture
        .request(
            Method::POST,
            "/v1/planning-current/archive?project=Fixture",
            true,
            Some(json!({"reason":"Synthetic racing change"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The late allocation launches nothing in the archived project.
    fixture.gate.release();
    fixture
        .drive(SLOW, "the archived wait", |_, wait| {
            wait == Some(WaitReason::ProjectArchived)
        })
        .await;
    assert!(fixture.row(SLOW).await.task.run().is_none());
    fixture.assert_one_checkout(SLOW);

    let (_, mut view) = fixture
        .request(Method::GET, "/v1/settings/projects", false, None)
        .await;

    let settings = &mut view["settings"];
    settings["value"]["projects"][REGISTERED_PROJECT]["archived"] = json!(false);
    let (status, body) = fixture
        .request(
            Method::PUT,
            "/v1/settings/projects",
            false,
            Some(json!({"revision":settings["revision"], "value":settings["value"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    fixture.launched(SLOW).await;
    fixture.launched(SECOND).await;
    fixture.launched(BY_PLANNER).await;
    fixture.assert_one_checkout(SLOW);
    assert_eq!(fixture.entered(), 3, "the retained checkout is adopted");
}

#[tokio::test]
async fn a_failed_held_allocation_is_shown_and_recovers() {
    let mut fixture = fixture_service("add", 0).await;
    fixture.admit(SLOW, false).await;
    fixture.start();
    fixture.held(1).await;
    fixture.admit(SECOND, false).await;

    // The branch appears behind the held add, so Git refuses it.
    let registered = fixture.service.fixture().checkout.clone();
    git(&registered, &["branch", "ns-slow"]);
    fixture.gate.release();
    fixture
        .drive(SLOW, "the failed allocation", |_, wait| {
            matches!(
                wait,
                Some(WaitReason::WorkspaceUnknown | WaitReason::WorkspaceBlocked)
            )
        })
        .await;
    assert!(fixture.row(SLOW).await.task.run().is_none());
    assert!(!fixture.checkout(SLOW).exists());

    git(&registered, &["branch", "-D", "ns-slow"]);
    fixture
        .service
        .state
        .lock()
        .await
        .schedule
        .recheck(SLOW, Instant::now());
    fixture.service.wake.notify_one();
    fixture.launched(SLOW).await;
    fixture.assert_one_checkout(SLOW);
}

#[tokio::test]
async fn a_held_observation_allows_planner_requests_and_discards_its_late_result() {
    let mut fixture = fixture_service("status", 0).await;
    // The checkout already exists, so the first pass observes it.
    {
        let head = fixture.service.fixture().start.clone();
        let registered = fixture.service.fixture().checkout.clone();
        git(
            &registered,
            &[
                "worktree",
                "add",
                "-b",
                "ns-slow",
                fixture.checkout(SLOW).to_str().unwrap(),
                head.as_str(),
            ],
        );
    }
    fixture.admit(SLOW, false).await;
    fixture.start();
    fixture.held(1).await;

    fixture.admit(BY_PLANNER, true).await;
    fixture.admit(SECOND, false).await;
    fixture.volume_fallback(SECOND).await;
    assert!(fixture.row(SECOND).await.task.run().is_none());
    fixture.wake_repeatedly(SLOW).await;

    // The task changes while its observation is held.
    let (status, body) = fixture
        .request(
            Method::POST,
            "/v1/tasks/slow/commands",
            false,
            Some(json!({"hold":"Synthetic racing hold"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let held = fixture.row(SLOW).await;

    fixture.gate.release();
    fixture
        .drive(SLOW, "the hold", |_, wait| wait == Some(WaitReason::Hold))
        .await;
    let after = fixture.row(SLOW).await;
    assert_eq!(
        after.task, held.task,
        "the late observation changed nothing"
    );
    assert_eq!(after.task.phase(), Phase::Queued);
    fixture.launched(SECOND).await;

    fixture
        .service
        .command(
            SLOW,
            &Authority::Operator {
                actor: "fixture".into(),
            },
            Command::Release,
        )
        .await
        .unwrap();
    fixture.launched(SLOW).await;
    fixture.assert_one_checkout(SLOW);
}

#[tokio::test]
async fn a_send_checked_before_the_last_slot_filled_does_not_take_it() {
    let mut fixture = fixture_service("never", 0).await;
    fixture.service.state.lock().await.settings.dispatch = Some(one_slot());
    fixture.admit(SLOW, false).await;
    // Single passes stop at the reservation, before its send.
    tokio::time::timeout(DEADLINE, async {
        while fixture.row(SLOW).await.task.run().is_none() {
            publish_parent_shell(&fixture.service).await;
            fixture
                .service
                .state
                .lock()
                .await
                .schedule
                .wake(SLOW, Instant::now(), Priority::Wake);
            fixture.service.pass().await.unwrap();
        }
    })
    .await
    .expect("a reserved run");
    let row = fixture.row(SLOW).await;
    assert!(!sent(&row));

    // Hold the second status read: the one the send's dispatch check makes.
    fixture.gate = git_gate::install_after(fixture.held_git.clone(), 1);
    fixture.gate.only.set("status").unwrap();
    fixture.gate.holds.store(1, Ordering::SeqCst);
    let checking = {
        let service = Arc::clone(&fixture.service);
        let row = row.clone();
        tokio::spawn(async move {
            let host = service.host.fixture_pass();
            service.advance(&row, &host).await
        })
    };
    fixture.held(2).await;
    // The dispatch check holds no project lock: a new planner is verified,
    // which writes Projects, and admits.
    fixture.admit(BY_PLANNER, true).await;

    let head = fixture.service.fixture().start.clone();
    let (mut other, _, _) = reservation("occupant", Entry::Brief, &head);
    let instance = other.run().unwrap().launch().instance.clone();
    other.record_send(&instance, 2).unwrap();
    fixture
        .service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &other,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    fixture.gate.release();
    let result = checking.await.unwrap();
    assert!(
        matches!(result, Ok(Action::Wait(WaitReason::Capacity))),
        "{result:?}"
    );
    assert_eq!(fixture.row(SLOW).await, row, "no send was recorded");
}

#[tokio::test]
async fn a_slot_freed_during_an_advance_is_retried_at_once() {
    let fixture = fixture_service("never", 0).await;
    fixture.admit(SLOW, false).await;
    let row = fixture.row(SLOW).await;
    // Drop the admission wake, so only this result can schedule a retry.
    fixture.service.state.lock().await.schedule.park(SLOW);
    // The advance saw no free slot. One is free when it publishes that result.
    fixture
        .service
        .schedule_result(
            &row,
            &Ok(Action::Wait(WaitReason::Capacity)),
            Priority::Decision,
        )
        .await
        .unwrap();
    let state = fixture.service.state.lock().await;
    let due = state.schedule.due(SLOW).expect("a retry");
    assert!(due <= Instant::now() + crate::schedule::RETRY);
}

#[tokio::test]
async fn a_start_finding_its_repository_allocating_retries_shortly() {
    let fixture = fixture_service("add", 0).await;
    fixture.admit(SLOW, false).await;
    fixture.admit(SECOND, false).await;
    let allocate = |id: &'static str| allocate(Arc::clone(&fixture.service), id);
    let slow = tokio::spawn(allocate(SLOW));
    fixture.held(1).await;
    fixture.service.state.lock().await.schedule.park(SECOND);
    let second = tokio::time::timeout(DEADLINE, allocate(SECOND))
        .await
        .expect("allocation queues promptly");
    assert!(matches!(
        second,
        Ok(ControlFlow::Break(WaitReason::Starting))
    ));
    assert_eq!(fixture.entered(), 1);
    assert!(!fixture.checkout(SECOND).exists());
    assert!(
        fixture
            .service
            .state
            .lock()
            .await
            .schedule
            .due(SECOND)
            .is_some()
    );
    fixture.gate.release();
    assert!(matches!(slow.await.unwrap(), Ok(ControlFlow::Continue(_))));
    assert!(matches!(
        allocate(SECOND).await,
        Ok(ControlFlow::Continue(_))
    ));
    fixture.assert_one_checkout(SECOND);
}

#[tokio::test]
async fn a_start_finding_its_repository_fetching_retries_shortly() {
    let fixture = fixture_service("fetch", 0).await;
    fixture.admit(SLOW, false).await;
    fixture.admit(SECOND, false).await;
    let allocate = |id: &'static str| allocate(Arc::clone(&fixture.service), id);
    let slow = tokio::spawn(allocate(SLOW));
    fixture.held(1).await;
    // Drop the admission wake, so only the allocation can schedule a retry.
    fixture.service.state.lock().await.schedule.park(SECOND);
    // The second start neither waits behind the fetch nor starts its own.
    let second = tokio::time::timeout(DEADLINE, allocate(SECOND))
        .await
        .expect("no wait for another task's fetch");
    assert!(matches!(
        second,
        Ok(ControlFlow::Break(WaitReason::Starting))
    ));
    assert_eq!(fixture.entered(), 1);
    assert!(!fixture.checkout(SECOND).exists());
    {
        let state = fixture.service.state.lock().await;
        let due = state.schedule.due(SECOND).expect("a retry");
        assert!(due <= Instant::now() + crate::schedule::RETRY);
    }
    fixture.gate.release();
    assert!(matches!(slow.await.unwrap(), Ok(ControlFlow::Continue(_))));
    assert!(matches!(
        allocate(SECOND).await,
        Ok(ControlFlow::Continue(_))
    ));
    fixture.assert_one_checkout(SECOND);
}

#[tokio::test]
async fn an_allocation_in_progress_counts_toward_the_workspace_budget() {
    let fixture = fixture_service("add", 0).await;
    // One project slot allows two checkouts.
    fixture.service.state.lock().await.settings.dispatch = Some(one_slot());
    let head = fixture.service.fixture().start.clone();
    for id in ["present", SLOW, SECOND] {
        let (shape, _, _) = reservation(id, Entry::Brief, &head);
        let task = Task::new(shape.identity().clone(), "Fixture".into(), None);
        fixture
            .service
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
    }
    git(
        &fixture.service.fixture().checkout,
        &[
            "worktree",
            "add",
            "-b",
            "ns-present",
            fixture.checkout("present").to_str().unwrap(),
            head.as_str(),
        ],
    );
    let allocate = |id: &'static str| allocate(Arc::clone(&fixture.service), id);
    let slow = tokio::spawn(allocate(SLOW));
    fixture.held(1).await;
    assert!(matches!(
        allocate(SECOND).await,
        Ok(ControlFlow::Break(WaitReason::WorkspaceCapacity))
    ));
    assert!(!fixture.checkout(SECOND).exists());
    fixture.gate.release();
    assert!(matches!(slow.await.unwrap(), Ok(ControlFlow::Continue(_))));
    fixture.assert_one_checkout(SLOW);
}

mod volume_capacity;
