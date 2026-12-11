use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use nucleus_core::{
    Action, Authority, Command, Host, Observation, Observed, Phase, Report, Review, RunState,
    WaitReason, Workspace,
};
use nucleus_forge::GitHub;
use nucleus_hosts::{Binding, Dispatch, HostError, RoleProfile, RunRequest, T3, ThreadHint};
use nucleus_store::{SettingsFile, TaskRow};
use serde_json::{Value, json};
use tokio::time::Instant;
use tower::ServiceExt as _;

use super::*;
use crate::{
    event,
    schedule::Priority,
    tests::{fixture, reservation},
    web::{Controller, router},
};

const ID: &str = "idle-task";

async fn causes(service: &Service) -> Vec<(String, bool, bool)> {
    let state = service.state.lock().await;
    state
        .store
        .idle_segments(0)
        .unwrap()
        .into_iter()
        .map(|segment| {
            (
                segment.cause,
                segment.holds_slot,
                segment.until_ms.is_none(),
            )
        })
        .collect()
}

fn open(cause: &str, holds_slot: bool) -> (String, bool, bool) {
    (cause.into(), holds_slot, true)
}

async fn report_fixture_review(service: &Service) -> (TaskRow, Observation, String) {
    let head: nucleus_core::Head = "1".repeat(40).parse().unwrap();
    let (mut task, credential, observation) = crate::tests::reserved_reviewer(ID, &head);
    let instance = task.run().unwrap().launch().instance.clone();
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
        service.lookup(&state, ID).unwrap()
    };
    task.record_send(&instance, 2).unwrap();
    service.save(&row, task, &event("host_send")).await.unwrap();
    assert_eq!(causes(service).await, [], "the role is at work");
    service
        .observe_role_state(
            &service.task(ID).await.unwrap(),
            &Observed::Known(Host::Current {
                instance: instance.clone(),
                state: RunState::Running,
            }),
        )
        .await
        .unwrap();

    let report = Report::Review {
        head,
        decision: Review::Approve,
        summary: "Approved.".into(),
        finding_titles: Vec::new(),
        no_code_defect: false,
    };
    service
        .report(ID, &instance, credential.as_bytes(), report)
        .await
        .unwrap();
    (service.task(ID).await.unwrap(), observation, instance)
}

#[tokio::test]
async fn time_between_a_report_and_the_next_turn_is_read_back_by_cause() {
    let (_home, service) = fixture(GitHub::new("fixture").unwrap());
    let service = std::sync::Arc::new(service);
    let (row, mut observation, instance) = report_fixture_review(&service).await;
    assert_eq!(
        causes(&service).await,
        [open("turn_settling_unknown", true)]
    );

    service
        .observe_role_state(
            &row,
            &Observed::Known(Host::Current {
                instance: instance.clone(),
                state: RunState::Ended,
            }),
        )
        .await
        .unwrap();
    service
        .schedule_result(&row, &Ok(Action::Wait(WaitReason::Running)), Priority::Wake)
        .await
        .unwrap();
    assert_eq!(
        causes(&service).await.last(),
        Some(&open("turn_settling_ended", true))
    );

    let uncertain = Err(ServiceError::ParentRetry {
        source: HostError::Uncertain,
        until: Instant::now(),
    });
    service
        .schedule_result(&row, &uncertain, Priority::Wake)
        .await
        .unwrap();
    assert_eq!(
        causes(&service).await.last(),
        Some(&open("parent_delivery", true))
    );

    // The turn settles and the run goes, so the task waits without a slot.
    let mut settled = row.task.clone();
    observation.host = Observed::Known(Host::Current {
        instance,
        state: RunState::Ended,
    });
    observation.workspace = Observed::Known(Workspace::Absent);
    settled.reconcile(&observation);
    assert!(settled.run().is_none());
    service
        .save(&row, settled, &event("phase_reconciled"))
        .await
        .unwrap();
    let row = service.task(ID).await.unwrap();
    service
        .schedule_result(
            &row,
            &Ok(Action::Wait(WaitReason::ChecksPending)),
            Priority::Wake,
        )
        .await
        .unwrap();
    assert_eq!(
        causes(&service).await.last(),
        Some(&open("checks_pending", false))
    );

    let report = read(&service, "/v1/idle?hours=1").await;
    assert_eq!(report["hours"], 1);
    assert_eq!(report["stretches"]["tasks"], 1);
    assert_eq!(report["stretches"]["count"], 1);
    let named: Vec<_> = report["causes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|cause| cause["cause"].as_str().unwrap())
        .collect();
    for cause in [
        "turn_settling_unknown",
        "turn_settling_ended",
        "parent_delivery",
        "checks_pending",
    ] {
        assert!(named.contains(&cause), "{named:?}");
    }

    let mut cancelled = row.task.clone();
    cancelled
        .command(
            Command::Cancel,
            &Authority::Operator {
                actor: "fixture".into(),
            },
            &observation,
        )
        .unwrap();
    service
        .save(&row, cancelled, &event("command"))
        .await
        .unwrap();
    assert!(causes(&service).await.iter().all(|(.., open)| !open));
}

#[tokio::test]
async fn a_shell_end_wakes_a_reported_role_without_a_snapshot_read() {
    Box::pin(check_reported_turn_wake(false)).await;
}

#[tokio::test]
async fn a_resynchronized_shell_catches_a_turn_that_ended_while_disconnected() {
    Box::pin(check_reported_turn_wake(true)).await;
}

struct ReportedWork {
    home: tempfile::TempDir,
    service: Service,
    shell: Value,
    forge: tokio::task::JoinHandle<()>,
}

#[expect(
    clippy::too_many_lines,
    reason = "persist an accepted report with its native and forge fixtures"
)]
async fn reported_work() -> ReportedWork {
    let (home, mut service) = fixture(GitHub::new("fixture").unwrap());
    let project = service.fixture();
    let head = project.start;
    let branch = format!("ns-{ID}");
    let (forge, server) = crate::tests::serve_forge(
        axum::Router::new()
            .route(
                &format!("/repos/{}/pulls/1", project.repository),
                axum::routing::get({
                    let head = head.clone();
                    let branch = branch.clone();
                    move || async move {
                        let mut pull = crate::tests::forge_pull(&head);
                        pull["head"]["ref"] = json!(branch);
                        axum::Json(pull)
                    }
                }),
            )
            .route(
                "/graphql",
                axum::routing::post({
                    let head = head.clone();
                    move || async move { axum::Json(crate::tests::forge_checks(&head)) }
                }),
            ),
    )
    .await;
    service.forge = forge;
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&project.checkout, &project.repository, ID)
        .unwrap();
    checkout.allocate(&head).unwrap();
    let (mut task, _, observation) = reservation(ID, nucleus_core::Entry::Brief, &head);
    // Recreate the fixture reservation with a real frozen native binding.
    task = Task::new(task.identity().clone(), "Test handoff".into(), None);
    task.reconcile(&observation);
    let instance = task.next_launch_instance().unwrap();
    let thread = format!("thread:{instance}");
    let binding = Binding {
        project_id: project.host_project,
        worktree_path: checkout.path().to_str().unwrap().into(),
        branch,
        unprepared: None,
    };
    let request = RunRequest {
        binding: binding.clone(),
        dispatch: Dispatch::Create {
            title: "Fixture".into(),
            profile: RoleProfile {
                instance_id: "fixture-worker".into(),
                model: "fixture".into(),
                runtime_mode: "full-access".into(),
                options: Vec::new(),
            },
        },
        parent: None,
        text: "Fixture work".into(),
    };
    let credential = task
        .reserve_grouped_launch(
            &observation,
            request.inputs(&instance, thread.clone(), 1_000).unwrap(),
            &[4; 32],
            None,
            "fixture-group".into(),
        )
        .unwrap();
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
        service.lookup(&state, ID).unwrap()
    };
    task.record_send(&instance, 2_000).unwrap();
    service.save(&row, task, &event("host_send")).await.unwrap();
    let native_row = json!({
        "id":thread, "projectId":binding.project_id, "worktreePath":binding.worktree_path,
        "branch":binding.branch, "status":"running", "activeRunId":"native-run",
        "latestRunId":"native-run", "latestRunStartedAt":"1970-01-01T00:00:03Z",
        "pendingBackgroundTasks":[], "pendingRuntimeRequest":null,
    });
    let parent = json!({
        "id":nucleus_hosts::parent_thread(checkout.path()), "projectId":binding.project_id,
        "worktreePath":binding.worktree_path, "branch":binding.branch, "status":"running",
        "activeRunId":"parent-run", "providerInstanceId":"fixture-acp",
        "modelSelection":{"instanceId":"fixture-acp", "model":"nucleus"},
    });
    let shell = json!({"kind":"snapshot", "snapshot":{
        "snapshotSequence":1, "projects":[{"id":binding.project_id, "workspaceRoot":project.checkout}],
        "threads":[native_row, parent],
    }});
    service.host.fixture_held_shell(&shell);
    service
        .report(
            ID,
            &instance,
            credential.as_bytes(),
            Report::Work(
                nucleus_core::PullRequest {
                    url: format!("https://github.com/{}/pull/1", project.repository),
                    head,
                }
                .into(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        causes(&service).await,
        [open("turn_settling_running", true)]
    );
    ReportedWork {
        home,
        service,
        shell,
        forge: server,
    }
}

impl ReportedWork {
    fn restart(self, host: T3) -> Self {
        let Self {
            home,
            mut service,
            shell,
            forge,
        } = self;
        let github = std::mem::replace(&mut service.forge, GitHub::new("fixture").unwrap());
        drop(service);
        let settings = SettingsFile::open(&home.path().canonicalize().unwrap()).unwrap();
        let service = Service::open_projects(
            settings.lock_profile().unwrap(),
            "fixture-acp".into(),
            host,
            github,
            "127.0.0.1:9".parse().unwrap(),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        Self {
            home,
            service,
            shell,
            forge,
        }
    }

    fn settled_worker(&self) -> Value {
        let mut worker = self.shell["snapshot"]["threads"][0].clone();
        worker["status"] = json!("completed");
        worker["activeRunId"] = Value::Null;
        worker["settledAt"] = json!("1970-01-01T00:00:04Z");
        worker
    }

    fn install_shell(&self, worker: Option<Value>) {
        let mut shell = self.shell.clone();
        let threads = shell["snapshot"]["threads"].as_array_mut().unwrap();
        if let Some(worker) = worker {
            threads[0] = worker;
        } else {
            threads.remove(0);
        }
        self.service.host.fixture_held_shell(&shell);
    }

    async fn synchronize(&self) {
        let hint = ThreadHint::fixture(&json!({"kind":"synchronized"})).unwrap();
        self.service.wake_from_host(hint).await;
    }

    async fn assert_parked(&self) -> TaskRow {
        let result = self.service.pass().await.unwrap();
        assert!(matches!(
            result[0].result,
            Ok(Action::Wait(WaitReason::Running))
        ));
        assert!(self.service.state.lock().await.last_pass_calls.is_empty());
        let row = self.service.task(ID).await.unwrap();
        let mut state = self.service.state.lock().await;
        assert!(state.schedule.due(ID).is_none());
        state
            .schedule
            .hold_scans_until(Instant::now() + std::time::Duration::from_mins(5));
        row
    }

    async fn assert_reviewing(&self) {
        let service = &self.service;
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), service.pass())
            .await
            .expect("the report is due without the backstop scan")
            .unwrap();
        assert!(
            matches!(result[0].result, Ok(Action::Advance(Phase::Reviewing))),
            "{:?}",
            result[0].result
        );
        assert!(service.state.lock().await.last_pass_calls.is_empty());
        let saved = service.task(ID).await.unwrap();
        assert_eq!(saved.task.phase(), Phase::Reviewing);
        assert!(saved.task.run().is_none());
    }
}

async fn check_reported_turn_wake(resynchronized: bool) {
    let fixture = reported_work().await;
    let service = &fixture.service;
    let row = fixture.assert_parked().await;
    let mut ended = fixture.settled_worker();
    ended["latestRunCompletedAt"] = json!("1970-01-01T00:00:04Z");
    let mut stale = ended.clone();
    stale["latestRunStartedAt"] = json!("1970-01-01T00:00:01Z");
    fixture.install_shell(Some(stale));
    assert_eq!(
        service.host.reported_turn(row.task.run().unwrap()),
        RowChildren::Unknown
    );
    let update = json!({"kind":"thread.updated", "sequence":2, "thread":ended});
    if resynchronized {
        fixture.install_shell(Some(ended));
        fixture.synchronize().await;
    } else {
        service.host.fixture_held_shell(&update);
        service
            .wake_from_host(ThreadHint::fixture(&update).unwrap())
            .await;
    }
    assert_eq!(
        causes(service).await.last(),
        Some(&open("turn_settling_ended", true))
    );
    fixture.assert_reviewing().await;
    fixture.forge.abort();
}

#[tokio::test]
async fn a_cold_shell_wakes_an_accepted_report_from_before_restart() {
    let fixture = reported_work().await;
    let prior = fixture.service.task(ID).await.unwrap();
    fixture.install_shell(Some(fixture.settled_worker()));
    let host = T3::new("http://127.0.0.1:9", "fixture")
        .unwrap()
        .with_quiet_fixture_processes();
    let fixture = fixture.restart(host);
    let service = &fixture.service;
    assert_eq!(service.task(ID).await.unwrap(), prior);
    {
        let mut state = service.state.lock().await;
        assert!(state.waits.is_empty());
        assert!(state.role_observations.is_empty());
        assert!(state.thread_tasks.is_empty());
        assert!(state.schedule.due(ID).is_none());
        state
            .schedule
            .hold_scans_until(Instant::now() + std::time::Duration::from_mins(5));
    }
    fixture.install_shell(Some(fixture.settled_worker()));
    fixture.synchronize().await;
    assert_eq!(
        causes(service).await.last(),
        Some(&open("turn_settling_ended", true))
    );
    fixture.assert_reviewing().await;
    fixture.forge.abort();
}

#[tokio::test]
async fn a_resync_wakes_a_parked_report_when_its_role_disappears() {
    let fixture = reported_work().await;
    fixture.assert_parked().await;
    fixture.install_shell(None);
    fixture.synchronize().await;
    assert_eq!(
        causes(&fixture.service).await.last(),
        Some(&open("turn_settling_unknown", true))
    );
    fixture.assert_reviewing().await;
    fixture.forge.abort();
}

#[tokio::test]
async fn a_running_result_cannot_park_a_report_after_its_role_disappears() {
    let fixture = reported_work().await;
    let row = fixture.assert_parked().await;
    fixture.install_shell(None);
    fixture
        .service
        .schedule_result(&row, &Ok(Action::Wait(WaitReason::Running)), Priority::Wake)
        .await
        .unwrap();
    fixture.assert_reviewing().await;
    fixture.forge.abort();
}

#[tokio::test]
async fn a_settled_reported_worker_stops_after_a_move_and_stale_pass() {
    let mut fixture = reported_work().await;
    let prior = fixture.service.task(ID).await.unwrap();
    let run = prior.task.run().unwrap();
    let wire: Value = serde_json::from_str(&run.launch().input).unwrap();
    let message = &wire["payload"]["initialMessage"]["messageId"];
    assert!(message.is_string());
    let native_row = fixture.settled_worker();
    let projection = json!({"kind":"snapshot", "snapshotSequence":2, "projection":{
        "thread": native_row,
        "runs":[
            {"id":"crashed-run", "ordinal":1, "status":"cancelled", "userMessageId":message},
            {"id":"native-run", "ordinal":2, "status":"completed"},
        ],
        "messages":[], "runtimeRequests":[], "providerThreads":[], "turnItems":[],
    }});
    let (host, native_server) = crate::tests::native_fixture(move |request| {
        assert_eq!(request["tag"], "orchestration.subscribeThread");
        json!({"_tag":"Chunk", "requestId":request["id"], "values":[projection,{"kind":"synchronized"}]})
    }).await;
    fixture.service.host = host;
    // Local custody still matters for a finished turn with background work.
    let mut busy = native_row.clone();
    busy["pendingBackgroundTasks"] = json!([{"id":"background"}]);
    fixture.install_shell(Some(busy));
    let service = &fixture.service;
    let moved = service
        .command(
            ID,
            &Authority::Operator {
                actor: "fixture".into(),
            },
            Command::Move(Phase::Reviewing),
        )
        .await
        .unwrap();
    assert!(
        moved
            .task
            .run()
            .is_some_and(|run| run.revoked() && run.report().is_some())
    );
    service
        .schedule_result(
            &prior,
            &Err(nucleus_store::StoreError::StaleTask.into()),
            Priority::Wake,
        )
        .await
        .unwrap();
    let before = service.pass().await.unwrap();
    assert!(
        matches!(before[0].result, Ok(Action::Wait(WaitReason::Stopping))),
        "{:?}",
        before[0].result
    );

    fixture.install_shell(Some(native_row));
    fixture.synchronize().await;
    assert!(
        service
            .state
            .lock()
            .await
            .schedule
            .due(ID)
            .is_some_and(|due| due <= Instant::now())
    );
    fixture.assert_reviewing().await;
    native_server.abort();
    fixture.forge.abort();
}

async fn read(service: &std::sync::Arc<Service>, path: &str) -> Value {
    let key = [3; 32];
    let api = router(
        std::sync::Arc::clone(service),
        [Controller {
            credential: key,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let response = api
        .oneshot(
            Request::get(path)
                .header("host", "127.0.0.1:9")
                .header("authorization", format!("Bearer {}", hex::encode(key)))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_success());
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[test]
fn spreads_join_one_tasks_causes_into_a_stretch_and_clip_to_the_window() {
    let segment = |task: &str, cause: &str, since, until| IdleSegment {
        task_id: task.into(),
        cause: cause.into(),
        holds_slot: true,
        since_ms: since,
        until_ms: until,
    };
    let report = summarise(
        &[
            segment("a", "turn_settling", 0, Some(40_000)),
            segment("a", "capacity", 40_000, Some(100_000)),
            segment("b", "capacity", 90_000, None),
        ],
        1,
        10_000,
        200_000,
    );
    assert_eq!(
        report.stretches,
        Spread {
            count: 2,
            tasks: 2,
            total_seconds: 200,
            p50_seconds: 90,
            p90_seconds: 110,
            max_seconds: 110,
            open: 1,
        }
    );
    assert_eq!(report.causes[0].cause, "capacity");
    assert_eq!(report.causes[0].spread.total_seconds, 170);
}
