//! Launch slots (Spec 070 rulings 66 and 68): admitted tasks, launches and
//! the label `nucleus next` returns.

use std::collections::BTreeSet;

use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use nucleus_core::{QueuePriority, profiles::TaskWeight};

use super::*;
use crate::web::Controller;

const KEY: [u8; 32] = [2; 32];
const WAITING_HEAVY: &str = "Waiting for a heavy slot (1/1)";
const SIBLING_REPO: &str = "example/sibling";
const SECOND_REPO: &str = "example/second";
const THIRD_REPO: &str = "example/third";

struct Fleet {
    service: Arc<Service>,
    api: Router,
    project_slots: u32,
    servers: Servers,
    home: tempfile::TempDir,
}

struct Servers([tokio::task::JoinHandle<()>; 2]);

impl Drop for Servers {
    fn drop(&mut self) {
        for server in &self.0 {
            server.abort();
        }
    }
}

fn brief(weight: Option<&str>, priority: QueuePriority, body: &str) -> String {
    let weight = weight.map_or_else(String::new, |weight| format!("  weight: {weight}\n"));
    let priority = if priority.is_promoted() {
        "  priority: promoted\n"
    } else {
        ""
    };
    format!("---\nqueue:\n  complexity: medium\n{weight}{priority}---\n{body}")
}

/// A service with these heavy and total slots, launching on a fixture host.
async fn fleet(slots: (u32, u32), project: u32) -> Fleet {
    let (forge, forge_server) = serve_forge(Router::new().route(
        &format!("/repos/{REPOSITORY}/pulls"),
        get(|| async { Json(Vec::<Value>::new()) }),
    ))
    .await;
    let (home, mut service) = fixture(forge);
    let root = service.fixture().checkout.clone();
    let runs = Arc::new(Mutex::new(NativeRuns::default()));
    let (host, native_server) = crate::tests::native_fixture(move |request| {
        native_response(request, &root, &mut runs.lock().expect("native runs"))
    })
    .await;
    service.host = host;
    assemble(
        service,
        slots,
        project,
        Servers([forge_server, native_server]),
        home,
    )
    .await
}

async fn assemble(
    service: Service,
    (heavy, total): (u32, u32),
    project: u32,
    servers: Servers,
    home: tempfile::TempDir,
) -> Fleet {
    {
        let mut state = service.state.lock().await;
        state.settings.dispatch = Some(DispatchSettings {
            heavy_slots: heavy,
            total_slots: total,
            project_default_slots: project,
            ..DispatchSettings::default()
        });
        state.settings.profiles = Some(Arc::new(
            serde_json::from_value(json!({"profiles": [
                {"name":"Worker","selection":{"id":"worker","provider":"codex","model":"first"}},
                {"name":"Reviewer","selection":{"id":"review","provider":"codex","model":"second",
                    "capability":"mechanical"}}
            ]}))
            .expect("profiles"),
        ));
    }
    let service = Arc::new(service);
    let api = crate::web::router(
        Arc::clone(&service),
        [Controller {
            credential: KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    Fleet {
        service,
        api,
        project_slots: project,
        servers,
        home,
    }
}

impl Fleet {
    /// Open a new service over the same stored rows, as a process restart does.
    async fn restart(self, slots: (u32, u32), prepare: impl FnOnce(&mut Service)) -> Self {
        let Self {
            service,
            api,
            project_slots,
            servers,
            home,
        } = self;
        drop(api);
        let Ok(mut old) = Arc::try_unwrap(service) else {
            panic!("the stopped service is still shared");
        };
        let settings = old.settings.clone();
        let host = nucleus_hosts::T3::new(old.host.endpoint(), "fixture").expect("fixture host");
        let unused = nucleus_forge::GitHub::new("unused-fixture").expect("unused forge");
        let forge = std::mem::replace(&mut old.forge, unused);
        let (callback, command) = (old.callback, old.report_command.clone());
        drop(old);
        let mut service = Service::open_projects(
            settings.lock_profile().unwrap(),
            "fixture-acp".into(),
            host,
            forge,
            callback,
            command,
        )
        .expect("restarted service");
        prepare(&mut service);
        assemble(service, slots, project_slots, servers, home).await
    }

    /// Store a new task without running any decision for it.
    async fn queue(&self, id: &str, weight: &str) {
        self.service
            .admit_to(
                Some(crate::tests::REPOSITORY),
                id.into(),
                id.into(),
                brief(Some(weight), QueuePriority::Normal, "Fixture"),
                &Authority::Operator {
                    actor: "fixture".into(),
                },
            )
            .await
            .expect("admit task");
    }

    async fn admit(&self, id: &str, weight: Option<&str>, priority: QueuePriority) {
        self.service
            .admit_to(
                Some(crate::tests::REPOSITORY),
                id.into(),
                id.into(),
                brief(weight, priority, "Fixture"),
                &Authority::Operator {
                    actor: "fixture".into(),
                },
            )
            .await
            .expect("admit task");
        self.settle().await;
    }

    async fn add(&self, id: &str, weight: &str) {
        self.admit(id, Some(weight), QueuePriority::Normal).await;
    }

    /// Run every due decision. Waiting and running tasks then wait for a later one.
    async fn settle(&self) {
        for _ in 0..64 {
            // A pass with nothing due would sleep until the next recheck.
            if self.service.state.lock().await.schedule.next() > tokio::time::Instant::now() {
                return;
            }
            pass(&self.service).await;
        }
        panic!("the scheduler did not settle");
    }

    /// The tasks holding a slot, with the run each one holds.
    async fn running(&self) -> BTreeMap<String, String> {
        let state = self.service.state.lock().await;
        state
            .store
            .run_ids()
            .expect("run rows")
            .into_iter()
            .filter_map(|id| {
                let row = state.store.row(&id).expect("row").expect("running task");
                let run = row.task.run().expect("run");
                run.last_send_at_ms()
                    .map(|_| (id, run.launch().instance.clone()))
            })
            .collect()
    }

    async fn assert_running(&self, expected: &[&str]) {
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(
            self.running().await.keys().collect::<Vec<_>>(),
            expected.iter().collect::<Vec<_>>()
        );
    }

    /// Finish a running task, which frees its slot.
    async fn finish(&self, id: &str) {
        finish_slot_task(&self.service, id).await;
        self.settle().await;
    }

    async fn request(&self, method: Method, path: &str, body: &Value) -> Value {
        let response = self
            .api
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("host", "127.0.0.1:9")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {}", hex::encode(KEY)))
                    .body(Body::from(body.to_string()))
                    .expect("request"),
            )
            .await
            .expect("response");
        let status = response.status();
        let body = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("response bytes");
        let body: Value = serde_json::from_slice(&body).expect("response JSON");
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    }

    async fn next(&self, id: &str) -> Value {
        self.request(Method::GET, &format!("/v1/tasks/{id}/next"), &Value::Null)
            .await
    }

    /// Re-decide a waiting task and return the label it then shows.
    async fn label(&self, id: &str) -> String {
        wake(&self.service, &[id]).await;
        self.settle().await;
        self.next(id).await["stateLabel"]
            .as_str()
            .expect("state label")
            .to_owned()
    }

    async fn amend(&self, id: &str, weight: &str) {
        self.request(
            Method::POST,
            &format!("/v1/tasks/{id}/commands"),
            &json!({"amend": brief(Some(weight), QueuePriority::Normal, "Amended")}),
        )
        .await;
        self.settle().await;
    }

    async fn save_slots(&self, heavy: u32, total: u32) {
        let path = "/v1/settings/dispatch";
        let current = self.request(Method::GET, path, &Value::Null).await;
        // The fixture's settings are in memory, so the file still holds defaults.
        let held = self.service.state.lock().await.settings.dispatch.clone();
        let mut value = serde_json::to_value(held.expect("dispatch settings")).expect("value");
        value["heavySlots"] = json!(heavy);
        value["totalSlots"] = json!(total);
        self.request(
            Method::PUT,
            path,
            &json!({"revision": current["revision"], "value": value}),
        )
        .await;
        self.settle().await;
    }

    /// No slot idles while a waiting task fits it.
    async fn assert_no_idle_slot(&self) {
        let state = self.service.state.lock().await;
        let limits = state.settings.dispatch.as_ref().expect("dispatch").slots();
        let occupied = state.store.occupied_slots("").expect("occupied slots");
        assert!(!state.capacity_waiters.is_empty());
        for (_, _, _, id) in &state.capacity_waiters {
            let row = state
                .store
                .row(id)
                .expect("read waiter")
                .expect("waiting task");
            assert!(
                limits.blocks(occupied, row.task.weight()).is_some(),
                "{id} fits {limits:?} with {occupied:?}"
            );
        }
    }
}

/// Scheduler fixtures use persisted tasks and synthetic send records.
fn configure_project_slots(state: &mut crate::State, total: u32) {
    state.settings.dispatch = Some(DispatchSettings {
        heavy_slots: total,
        total_slots: total,
        project_default_slots: total,
        ..DispatchSettings::default()
    });
    let projects = &mut state.settings.projects.as_mut().unwrap().projects;
    let first_project = projects.values_mut().next().unwrap();
    let fixture = first_project.clone();
    let mut sibling = fixture.repositories[0].clone();
    sibling.origin = SIBLING_REPO.into();
    first_project.repositories.push(sibling);
    for repository in [SECOND_REPO, THIRD_REPO] {
        let mut project = fixture.clone();
        project.repositories[0].origin = repository.into();
        projects.insert(repository.into(), project);
    }
}

async fn project_slots(total: u32) -> (tempfile::TempDir, Service) {
    let (home, service) =
        crate::tests::registry_fixture(nucleus_forge::GitHub::new("fixture").unwrap());
    {
        let mut state = service.state.lock().await;
        configure_project_slots(&mut state, total);
    }
    (home, service)
}

async fn store_slot_task(
    service: &Service,
    (repository, id, weight): (&str, &str, &str),
    priority: QueuePriority,
) {
    let mut state = service.state.lock().await;
    let task = Task::new(
        Identity {
            id: id.into(),
            reference: id.into(),
            repository: repository.into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        brief(Some(weight), priority, "Fixture"),
        None,
    );
    state
        .store
        .create_with_facts(
            &task,
            &crate::event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    state
        .observe_wait(&task, Some(WaitReason::Capacity))
        .unwrap();
    state.schedule.park(id);
}

fn record_slot_send(task: &mut Task, observation: &Observation) -> Role {
    task.reconcile(observation);
    task.reserve_grouped_launch(
        observation,
        LaunchInputs {
            scratch: None,
            thread: "fixture-role".into(),
            started_at: 1,
            input: "fixture wire".into(),
        },
        &[3; 32],
        None,
        "fixture-group".into(),
    )
    .unwrap();
    let launch = task.run().unwrap().launch();
    let role = launch.role;
    let instance = launch.instance.clone();
    task.record_send(&instance, 1).unwrap();
    role
}

async fn occupy_worker_slot(service: &Service, id: &str) {
    let row = service.task(id).await.unwrap();
    let mut task = row.task.clone();
    let observation = Observation {
        forge: Observed::Known(Forge::Absent),
        host: Observed::Unknown,
        workspace: Observed::Known(Workspace::Clean(service.fixture().start)),
    };
    assert_eq!(record_slot_send(&mut task, &observation), Role::Worker);
    service
        .save(&row, task, &crate::event("host_send"))
        .await
        .unwrap();
    service.state.lock().await.schedule.park(id);
}

async fn finish_slot_task(service: &Service, id: &str) {
    let row = service.task(id).await.unwrap();
    let mut done = serde_json::to_value(&row.task).unwrap();
    done["phase"] = json!("done");
    done["run"] = Value::Null;
    service
        .save(
            &row,
            serde_json::from_value(done).unwrap(),
            &crate::event("done"),
        )
        .await
        .unwrap();
    service.state.lock().await.schedule.park(id);
}

async fn assert_next_slot(service: &Service, expected: &str) {
    let mut state = service.state.lock().await;
    let due = service
        .take_ready(
            &mut state,
            tokio::time::Instant::now(),
            &BTreeSet::new(),
            &mut None,
        )
        .unwrap();
    assert_eq!(due.id, expected);
}

#[tokio::test]
async fn an_unreadable_possibly_sent_run_keeps_all_its_slots() {
    let (_home, service) = project_slots(2).await;
    store_slot_task(
        &service,
        (REPOSITORY, "sent", "heavy"),
        QueuePriority::Normal,
    )
    .await;
    occupy_worker_slot(&service, "sent").await;
    let database =
        rusqlite::Connection::open(service.storage.database().path().join("engine.sqlite"))
            .expect("fixture database");
    assert_eq!(
        database
            .execute(
                "UPDATE tasks SET brief = json_set(brief, '$.text', 42) WHERE id = 'sent'",
                [],
            )
            .unwrap(),
        1
    );
    store_slot_task(
        &service,
        (SECOND_REPO, "heavy", "heavy"),
        QueuePriority::Normal,
    )
    .await;
    store_slot_task(
        &service,
        (SECOND_REPO, "normal", "normal"),
        QueuePriority::Normal,
    )
    .await;
    store_slot_task(
        &service,
        (SIBLING_REPO, "sibling", "normal"),
        QueuePriority::Normal,
    )
    .await;

    let mut state = service.state.lock().await;
    assert!(matches!(
        state.store.row("sent"),
        Err(nucleus_store::StoreError::UnreadableTask(_))
    ));
    let dispatch = state.settings.dispatch.as_mut().unwrap();
    dispatch.heavy_slots = 1;
    dispatch.project_default_slots = 1;
    for (id, expected) in [
        ("heavy", WAITING_HEAVY),
        ("sibling", "Waiting for a project slot (1/1)"),
    ] {
        let row = state.store.row(id).unwrap().unwrap();
        assert!(matches!(
            service.launch_wait_in(&state, &row.task, false).unwrap(),
            Some((WaitReason::Capacity, Some(crate::WaitDetail::SlotCap(label)))) if label == expected
        ));
    }
    assert_eq!(
        service.capacity_candidate(&state, |_| Some(())).unwrap(),
        Some(((), "normal")),
        "normal work in another project can use the spare slot"
    );
    state.settings.dispatch.as_mut().unwrap().total_slots = 1;
    let normal = state.store.row("normal").unwrap().unwrap();
    assert!(matches!(
        service.launch_wait_in(&state, &normal.task, false).unwrap(),
        Some((WaitReason::Capacity, Some(crate::WaitDetail::SlotCap(label)))) if label == "Waiting for a total slot (1/1)"
    ));
    assert!(
        service
            .capacity_candidate(&state, |_| Some(()))
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_project_with_no_runs_takes_the_freed_slot_ahead_of_a_project_with_three() {
    let (_home, service) = project_slots(4).await;
    for id in ["running-a", "running-b", "running-c", "blocker"] {
        store_slot_task(&service, (REPOSITORY, id, "normal"), QueuePriority::Normal).await;
        occupy_worker_slot(&service, id).await;
    }
    store_slot_task(
        &service,
        (REPOSITORY, "busy-heavy", "heavy"),
        QueuePriority::Normal,
    )
    .await;
    store_slot_task(
        &service,
        (SECOND_REPO, "idle-normal", "normal"),
        QueuePriority::Normal,
    )
    .await;

    finish_slot_task(&service, "blocker").await;
    assert_next_slot(&service, "idle-normal").await;
}

#[tokio::test]
async fn promoted_work_goes_first_and_a_running_reviewer_counts_toward_its_project() {
    let (_home, service) = project_slots(2).await;
    let head = service.fixture().start;
    let pr = PullRequest {
        url: format!("https://github.com/{SIBLING_REPO}/pull/1"),
        head: head.clone(),
    };
    let mut review = Task::new(
        Identity {
            id: "review".into(),
            reference: "review".into(),
            repository: SIBLING_REPO.into(),
            base: "main".into(),
            entry: Entry::ReviewEntry,
            origin_thread: None,
        },
        brief(Some("normal"), QueuePriority::Normal, "Fixture"),
        Some(pr.clone()),
    );
    let observation = Observation {
        forge: Observed::Known(Forge::Open {
            pr,
            checks: CheckState::Ready,
        }),
        host: Observed::Unknown,
        workspace: Observed::Known(Workspace::Clean(head)),
    };
    assert_eq!(record_slot_send(&mut review, &observation), Role::Reviewer);
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &review,
            &crate::event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();

    store_slot_task(
        &service,
        (REPOSITORY, "blocker", "normal"),
        QueuePriority::Normal,
    )
    .await;
    occupy_worker_slot(&service, "blocker").await;
    store_slot_task(
        &service,
        (REPOSITORY, "busy-heavy", "heavy"),
        QueuePriority::Normal,
    )
    .await;
    store_slot_task(
        &service,
        (SECOND_REPO, "idle-normal", "normal"),
        QueuePriority::Normal,
    )
    .await;
    store_slot_task(
        &service,
        (REPOSITORY, "busy-promoted", "light"),
        QueuePriority::Promoted,
    )
    .await;

    finish_slot_task(&service, "blocker").await;
    assert_next_slot(&service, "busy-promoted").await;
    occupy_worker_slot(&service, "busy-promoted").await;
    finish_slot_task(&service, "busy-promoted").await;
    assert_next_slot(&service, "idle-normal").await;
}

#[tokio::test]
async fn a_burst_of_free_slots_gives_each_waiting_project_one_run() {
    let (_home, service) = project_slots(3).await;
    for id in ["running-a", "running-b", "running-c"] {
        store_slot_task(&service, (REPOSITORY, id, "normal"), QueuePriority::Normal).await;
        occupy_worker_slot(&service, id).await;
    }
    for (repository, id) in [
        (REPOSITORY, "a-first"),
        (REPOSITORY, "a-next"),
        (SECOND_REPO, "b-first"),
        (SECOND_REPO, "b-next"),
        (THIRD_REPO, "c-first"),
    ] {
        store_slot_task(&service, (repository, id, "normal"), QueuePriority::Normal).await;
    }
    for id in ["running-a", "running-b", "running-c"] {
        finish_slot_task(&service, id).await;
    }
    for id in ["b-first", "c-first", "a-first"] {
        assert_next_slot(&service, id).await;
        occupy_worker_slot(&service, id).await;
    }
    let mut state = service.state.lock().await;
    assert!(
        service
            .take_ready(
                &mut state,
                tokio::time::Instant::now(),
                &BTreeSet::new(),
                &mut None
            )
            .is_none()
    );
}

#[tokio::test]
async fn a_restarted_backlog_ranks_repeated_picks_with_four_reads_each() {
    let (_home, service) = project_slots(6).await;
    store_slot_task(
        &service,
        (SIBLING_REPO, "busy", "normal"),
        QueuePriority::Normal,
    )
    .await;
    occupy_worker_slot(&service, "busy").await;
    for (repo, id, weight, priority) in [
        (REPOSITORY, "a-promoted", "normal", QueuePriority::Promoted),
        (SECOND_REPO, "b-heavy", "heavy", QueuePriority::Normal),
        (THIRD_REPO, "c-heavy", "heavy", QueuePriority::Normal),
        (THIRD_REPO, "c-normal", "normal", QueuePriority::Normal),
    ] {
        store_slot_task(&service, (repo, id, weight), priority).await;
    }
    for i in 0..24 {
        for (label, repo) in [("a", REPOSITORY), ("b", SECOND_REPO), ("c", THIRD_REPO)] {
            let id = format!("backlog-{label}-{i:02}");
            store_slot_task(&service, (repo, &id, "normal"), QueuePriority::Normal).await;
        }
    }
    {
        let mut state = service.state.lock().await;
        state.schedule = crate::Schedule::new();
        state.capacity_waiters.clear();
        let dispatch = state.settings.dispatch.as_mut().unwrap();
        dispatch.heavy_slots = 1;
        dispatch.project_default_slots = 2;
        let crate::State {
            store,
            schedule,
            capacity_waiters,
            ..
        } = &mut *state;
        let now = schedule.next();
        schedule.seed(store, now, capacity_waiters);
        assert_eq!(capacity_waiters.len(), 76);
        schedule.park("busy");
        // A real effect is ready even though a slot waiter has an older effect deadline.
        schedule.wake("a-promoted", now, crate::Priority::Effect);
        let later = now + std::time::Duration::from_millis(1);
        schedule.wake("busy", later, crate::Priority::Effect);
        state.wake_capacity(now);
        state.wake_capacity(later);
        let mut failure = None;
        let effect = service
            .take_ready(&mut state, later, &BTreeSet::new(), &mut failure)
            .unwrap();
        assert_eq!(
            (effect.id.as_str(), effect.priority),
            ("busy", crate::Priority::Effect)
        );
        assert!(failure.is_none());
        assert_eq!(state.schedule.ranking_reads.get(), 0);
    }

    for (index, expected) in ["a-promoted", "b-heavy", "c-normal", "backlog-b-00"]
        .into_iter()
        .enumerate()
    {
        assert_next_slot(&service, expected).await;
        let state = service.state.lock().await;
        // At Normal usage: occupancy, origins, the winning row and its prerequisite gate.
        assert_eq!(state.schedule.ranking_reads.get(), 4 * (index + 1));
        drop(state);
        occupy_worker_slot(&service, expected).await;
    }
}

#[tokio::test]
async fn an_unreadable_waiter_is_skipped_but_a_failed_gate_fails_the_pass() {
    let (_home, service) = project_slots(2).await;
    store_slot_task(
        &service,
        (REPOSITORY, "unreadable", "heavy"),
        QueuePriority::Promoted,
    )
    .await;
    store_slot_task(
        &service,
        (SECOND_REPO, "healthy", "normal"),
        QueuePriority::Normal,
    )
    .await;
    store_slot_task(
        &service,
        (REPOSITORY, "closed", "normal"),
        QueuePriority::Normal,
    )
    .await;
    finish_slot_task(&service, "closed").await;

    let database =
        rusqlite::Connection::open(service.storage.database().path().join("engine.sqlite"))
            .unwrap();
    database
        .execute(
            "UPDATE tasks SET brief = json_set(brief, '$.text', 42) WHERE id = 'unreadable'",
            [],
        )
        .unwrap();
    {
        let mut state = service.state.lock().await;
        let crate::State {
            store,
            schedule,
            capacity_waiters,
            ..
        } = &mut *state;
        let now = schedule.next();
        schedule.seed(store, now, capacity_waiters);
        assert!(matches!(
            store.row("unreadable"),
            Err(nucleus_store::StoreError::UnreadableTask(_))
        ));
        // The waiter was enqueued before its row became unreadable.
        assert!(capacity_waiters.iter().any(|key| key.3 == "unreadable"));
        assert_eq!(
            service.capacity_candidate(&state, |_| Some(())).unwrap(),
            Some(((), "healthy"))
        );

        state
            .schedule
            .wake("healthy", now, crate::Priority::Decision);
        state
            .schedule
            .wake("closed", now, crate::Priority::Closeout);
        let closed = service
            .take_ready(&mut state, now, &BTreeSet::new(), &mut None)
            .expect("closeout is selected first");
        assert_eq!(closed.id, "closed");
        drop(closed);
        state
            .schedule
            .wake("closed", now, crate::Priority::Closeout);
    }
    database
        .execute(
            "ALTER TABLE task_dependencies RENAME TO unavailable_dependencies",
            [],
        )
        .unwrap();

    let result = service.pass().await;
    assert!(matches!(
        result,
        Err(ServiceError::Store(nucleus_store::StoreError::Sqlite(_)))
    ));
    {
        let state = service.state.lock().await;
        assert_eq!(
            state.scheduler_error,
            Some("could not read or update scheduler storage")
        );
        assert!(
            state.schedule.due("closed").is_none(),
            "closeout should still run after a failed rank"
        );
        assert!(state.schedule.due("healthy").unwrap() <= tokio::time::Instant::now());
        assert!(state.last_pass_calls.is_empty());
        let healthy = state.store.row("healthy").unwrap().unwrap();
        assert_eq!(healthy.task.phase(), Phase::Queued);
        assert!(healthy.task.run().is_none());
    }

    database
        .execute(
            "ALTER TABLE unavailable_dependencies RENAME TO task_dependencies",
            [],
        )
        .unwrap();
    assert_next_slot(&service, "healthy").await;
}

#[tokio::test]
async fn within_one_project_a_freed_slot_goes_to_promoted_then_heaviest_then_oldest() {
    let fleet = fleet((1, 1), 32).await;
    fleet.add("blocker", "normal").await;
    for (id, weight, priority) in [
        ("light-old", "light", QueuePriority::Normal),
        ("normal", "normal", QueuePriority::Normal),
        ("light-promoted", "light", QueuePriority::Promoted),
        ("heavy", "heavy", QueuePriority::Normal),
        ("heavy-newer", "heavy", QueuePriority::Normal),
    ] {
        fleet.admit(id, Some(weight), priority).await;
    }
    fleet.assert_running(&["blocker"]).await;
    assert_eq!(fleet.label("heavy").await, "Waiting for a total slot (1/1)");

    let mut running = "blocker";
    for next in [
        "light-promoted",
        "heavy",
        "heavy-newer",
        "light-old",
        "normal",
    ] {
        fleet.finish(running).await;
        fleet.assert_running(&[next]).await;
        running = next;
    }
}

#[tokio::test]
async fn a_new_slot_goes_to_the_heavy_task_when_every_waiter_wakes() {
    let fleet = fleet((1, 1), 32).await;
    fleet.add("blocker", "normal").await;
    fleet.add("a-light", "light").await;
    fleet.add("b-normal", "normal").await;
    fleet.add("c-heavy", "heavy").await;

    // One heavy slot becomes free beside the running task.
    fleet.save_slots(2, 2).await;
    fleet.assert_running(&["blocker", "c-heavy"]).await;
    fleet.assert_no_idle_slot().await;
}

#[tokio::test]
async fn a_full_heavy_cap_leaves_all_remaining_slots_available() {
    let fleet = fleet((1, 4), 32).await;
    fleet.add("heavy-run", "heavy").await;
    fleet.add("heavy-wait", "heavy").await;
    assert_eq!(fleet.label("heavy-wait").await, WAITING_HEAVY);
    let next = fleet.next("heavy-wait").await;
    assert_eq!(next["wait"], "capacity");
    assert_eq!(next["waitDetail"], WAITING_HEAVY);

    fleet.add("normal-run", "normal").await;
    fleet.add("second-normal", "normal").await;
    fleet.add("light-run", "light").await;
    fleet.add("normal-wait", "normal").await;
    fleet
        .assert_running(&["heavy-run", "light-run", "normal-run", "second-normal"])
        .await;
    assert_eq!(
        fleet.label("normal-wait").await,
        "Waiting for a total slot (4/4)"
    );
    assert_eq!(
        fleet.label("heavy-wait").await,
        "Waiting for a total slot (4/4)"
    );
    fleet.assert_no_idle_slot().await;

    // A freed slot goes to the fitting waiter even with a heavy task ahead of it.
    fleet.finish("light-run").await;
    fleet
        .assert_running(&["heavy-run", "normal-run", "normal-wait", "second-normal"])
        .await;
    fleet.finish("normal-run").await;
    assert_eq!(fleet.label("heavy-wait").await, WAITING_HEAVY);
    fleet.assert_no_idle_slot().await;
}

#[tokio::test]
async fn a_missing_weight_is_normal() {
    let fleet = fleet((0, 2), 32).await;
    fleet.admit("first", None, QueuePriority::Normal).await;
    fleet.admit("second", None, QueuePriority::Normal).await;
    fleet.assert_running(&["first", "second"]).await;
    assert_eq!(
        fleet.service.task("second").await.unwrap().task.weight(),
        TaskWeight::Normal
    );
}

#[tokio::test]
async fn project_caps_apply_to_a_task_which_fits_its_weight() {
    let fleet = fleet((2, 6), 1).await;
    fleet.add("first", "heavy").await;
    fleet.add("second", "light").await;
    fleet.assert_running(&["first"]).await;
    assert_eq!(
        fleet.label("second").await,
        "Waiting for a project slot (1/1)"
    );
}

#[tokio::test]
async fn running_work_is_never_preempted_and_a_new_weight_counts_at_once() {
    let fleet = fleet((1, 2), 32).await;
    fleet.add("first", "heavy").await;
    fleet.add("second", "light").await;
    let held = fleet.running().await;
    fleet.add("third", "heavy").await;
    fleet.add("fourth", "normal").await;
    assert_eq!(fleet.running().await, held);

    // Lowering a limit and making a running task heavier stop nothing.
    fleet.save_slots(0, 1).await;
    assert_eq!(fleet.running().await, held);
    fleet.save_slots(1, 2).await;
    fleet.amend("second", "heavy").await;
    assert_eq!(fleet.running().await, held);
    // Two heavy runs exceed the heavy cap. Normal work still takes the new slot.
    fleet.save_slots(1, 3).await;
    fleet.assert_running(&["first", "fourth", "second"]).await;

    // Running heavy work made light frees the heavy cap for the waiter.
    fleet.finish("fourth").await;
    assert_eq!(fleet.label("third").await, "Waiting for a heavy slot (2/1)");
    fleet.amend("first", "light").await;
    fleet.amend("second", "light").await;
    fleet.assert_running(&["first", "second", "third"]).await;
}

#[tokio::test]
async fn a_restart_ranks_a_heavy_task_beyond_the_first_scan_page() {
    let fleet = fleet((0, 0), 32).await;
    fleet.queue("early-light", "light").await;
    // One scan page holds 32 tasks, so the heavy task is on the next one.
    for number in 0..32 {
        fleet.queue(&format!("filler-{number:02}"), "light").await;
    }
    fleet.queue("late-heavy", "heavy").await;
    fleet.settle().await;
    fleet.assert_running(&[]).await;

    let fleet = fleet.restart((1, 1), |_| {}).await;
    fleet.settle().await;
    fleet.assert_running(&["late-heavy"]).await;
}

#[tokio::test]
async fn a_restart_ranks_a_waiting_heavy_reviewer_before_an_earlier_light_task() {
    let profile = |id: &str, model: &str| -> Profile {
        serde_json::from_value(json!({"id": id, "provider": "codex", "model": model}))
            .expect("profile")
    };
    let (author, reviewer) = (profile("author", "first"), profile("review", "second"));
    let fleet = fleet((0, 0), 32).await;
    fleet.queue("early-light", "light").await;
    // A stored task between its second worker report and the next review. The
    // stopped service never decided either task.
    let (task, binding) = retained_role_task(
        &fleet.service,
        "heavy-review",
        &author,
        &reviewer,
        Role::Reviewer,
        "---\nqueue: {complexity: medium, weight: heavy}\n---\nFix a typo.",
    );
    assert_eq!(task.phase(), Phase::Reviewing);
    assert!(task.run().is_none());
    fleet
        .service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &task,
            &crate::event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .expect("stored reviewer");

    let published = task.pull_request().expect("published pull").clone();
    let mut pull = forge_pull(&published.head);
    pull["head"]["ref"] = json!(binding.branch);
    let checks = forge_checks(&published.head);
    let (forge, forge_server) = serve_forge(
        Router::new()
            .route(
                &format!("/repos/{REPOSITORY}/pulls"),
                get(|| async { Json(Vec::<Value>::new()) }),
            )
            .route(
                &format!("/repos/{REPOSITORY}/pulls/1"),
                get(move || async { Json(pull) }),
            )
            .route("/graphql", post(move || async { Json(checks) })),
    )
    .await;
    let fleet = fleet.restart((1, 1), |service| service.forge = forge).await;
    fleet.settle().await;
    fleet.assert_running(&["heavy-review"]).await;
    let row = fleet.service.task("heavy-review").await.expect("review");
    assert_eq!(
        row.task.run().expect("review run").launch().role,
        Role::Reviewer
    );
    forge_server.abort();
}

#[tokio::test]
async fn active_in_flight_tasks_without_send_yield_to_idle_projects_without_blocking_caps() {
    let (_home, service) = project_slots(2).await;
    // Two tasks on REPOSITORY in working/reviewing without last_send_at_ms.
    store_slot_task(
        &service,
        (REPOSITORY, "alpha-working", "normal"),
        QueuePriority::Normal,
    )
    .await;
    store_slot_task(
        &service,
        (REPOSITORY, "alpha-reviewing", "normal"),
        QueuePriority::Normal,
    )
    .await;
    for (id, phase) in [
        ("alpha-working", "working"),
        ("alpha-reviewing", "reviewing"),
    ] {
        let row = service.task(id).await.unwrap();
        let mut value = serde_json::to_value(&row.task).unwrap();
        value["phase"] = json!(phase);
        let updated: Task = serde_json::from_value(value).unwrap();
        service
            .save(&row, updated, &crate::event("phase"))
            .await
            .unwrap();
        let mut state = service.state.lock().await;
        state.set_wait(id, None);
        state.schedule.park(id);
    }

    // Admitted earlier on Alpha, later on Beta (which has 0 active tasks).
    store_slot_task(
        &service,
        (REPOSITORY, "alpha-wait", "normal"),
        QueuePriority::Normal,
    )
    .await;
    store_slot_task(
        &service,
        (SECOND_REPO, "beta-wait", "normal"),
        QueuePriority::Normal,
    )
    .await;

    // Beta wins despite Alpha having running=0, because Alpha has active_in_flight=2.
    service
        .state
        .lock()
        .await
        .wake_capacity(tokio::time::Instant::now());
    assert_next_slot(&service, "beta-wait").await;
    occupy_worker_slot(&service, "beta-wait").await;

    // Hard slot caps still only count occupied running slots: Alpha has running=0 < project_default_slots=2,
    // so Alpha's waiting task still fits the remaining free slot instead of idling it.
    service
        .state
        .lock()
        .await
        .wake_capacity(tokio::time::Instant::now());
    assert_next_slot(&service, "alpha-wait").await;
}

#[tokio::test]
async fn tied_projects_alternate_round_robin_by_last_dispatched_even_with_an_older_batch() {
    let (_home, service) = project_slots(1).await;
    for id in ["alpha-1", "alpha-2", "alpha-3"] {
        store_slot_task(&service, (REPOSITORY, id, "normal"), QueuePriority::Normal).await;
    }
    for id in ["beta-1", "beta-2"] {
        store_slot_task(&service, (SECOND_REPO, id, "normal"), QueuePriority::Normal).await;
    }

    service
        .state
        .lock()
        .await
        .wake_capacity(tokio::time::Instant::now());
    let mut order = Vec::new();
    for _ in 0..5 {
        let next = {
            let mut state = service.state.lock().await;
            service
                .take_ready(
                    &mut state,
                    tokio::time::Instant::now(),
                    &BTreeSet::new(),
                    &mut None,
                )
                .expect("next candidate")
                .id
        };
        occupy_worker_slot(&service, &next).await;
        finish_slot_task(&service, &next).await;
        order.push(next);
    }
    assert_eq!(
        order,
        vec!["alpha-1", "beta-1", "alpha-2", "beta-2", "alpha-3"]
    );
}

#[tokio::test]
async fn promoted_tasks_stay_ahead_and_spread_across_projects() {
    let (_home, service) = project_slots(1).await;
    store_slot_task(
        &service,
        (REPOSITORY, "alpha-p1", "normal"),
        QueuePriority::Promoted,
    )
    .await;
    store_slot_task(
        &service,
        (REPOSITORY, "alpha-p2", "normal"),
        QueuePriority::Promoted,
    )
    .await;
    store_slot_task(
        &service,
        (REPOSITORY, "alpha-n1", "normal"),
        QueuePriority::Normal,
    )
    .await;
    store_slot_task(
        &service,
        (SECOND_REPO, "beta-p1", "normal"),
        QueuePriority::Promoted,
    )
    .await;
    store_slot_task(
        &service,
        (SECOND_REPO, "beta-n1", "normal"),
        QueuePriority::Normal,
    )
    .await;

    service
        .state
        .lock()
        .await
        .wake_capacity(tokio::time::Instant::now());
    let mut order = Vec::new();
    for _ in 0..5 {
        let next = {
            let mut state = service.state.lock().await;
            service
                .take_ready(
                    &mut state,
                    tokio::time::Instant::now(),
                    &BTreeSet::new(),
                    &mut None,
                )
                .expect("next candidate")
                .id
        };
        occupy_worker_slot(&service, &next).await;
        finish_slot_task(&service, &next).await;
        order.push(next);
    }
    assert_eq!(
        order,
        vec!["alpha-p1", "beta-p1", "alpha-p2", "beta-n1", "alpha-n1"]
    );
}

#[tokio::test]
async fn restarted_service_preserves_dispatch_recency_across_settled_runs() {
    let (_home, mut service) = project_slots(1).await;
    // Alpha's waiter is admitted earlier than Beta's.
    store_slot_task(
        &service,
        (REPOSITORY, "alpha-wait", "normal"),
        QueuePriority::Normal,
    )
    .await;
    store_slot_task(
        &service,
        (SECOND_REPO, "beta-wait", "normal"),
        QueuePriority::Normal,
    )
    .await;

    // Beta runs and settles first, then Alpha runs and settles more recently.
    for (repo, id) in [(SECOND_REPO, "beta-ran"), (REPOSITORY, "alpha-ran")] {
        store_slot_task(&service, (repo, id, "normal"), QueuePriority::Normal).await;
        occupy_worker_slot(&service, id).await;
        finish_slot_task(&service, id).await;
        assert!(service.task(id).await.unwrap().task.run().is_none());
    }
    let db = rusqlite::Connection::open(service.storage.database().path().join("engine.sqlite"))
        .expect("fixture database");
    db.execute(
        "UPDATE tasks SET archive_settled = 1 WHERE id IN ('beta-ran', 'alpha-ran')",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE completion_notices SET retry = NULL WHERE task_id IN ('beta-ran', 'alpha-ran')",
        [],
    )
    .unwrap();
    drop(db);

    // Reopen a fresh Service over the same settings & database, as a process restart does.
    let settings = service.settings.clone();
    let host = nucleus_hosts::T3::new(service.host.endpoint(), "fixture").expect("fixture host");
    let unused = nucleus_forge::GitHub::new("unused-fixture").expect("unused forge");
    let forge = std::mem::replace(&mut service.forge, unused);
    let (callback, command) = (service.callback, service.report_command.clone());
    drop(service);

    let restarted = Service::open_projects(
        settings.lock_profile().unwrap(),
        "fixture-acp".into(),
        host,
        forge,
        callback,
        command,
    )
    .expect("restarted service");
    {
        let mut state = restarted.state.lock().await;
        configure_project_slots(&mut state, 1);
        let crate::State {
            store,
            schedule,
            capacity_waiters,
            ..
        } = &mut *state;
        let now = schedule.next();
        schedule.seed(store, now, capacity_waiters);
        state.wake_capacity(now);
    }

    // Beta was less recently dispatched than Alpha even though both prior runs settled,
    // so Beta wins ahead of Alpha's older waiter after restart.
    assert_next_slot(&restarted, "beta-wait").await;
    occupy_worker_slot(&restarted, "beta-wait").await;
    finish_slot_task(&restarted, "beta-wait").await;
    assert_next_slot(&restarted, "alpha-wait").await;
}
