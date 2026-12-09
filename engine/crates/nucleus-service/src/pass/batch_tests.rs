use std::{os::unix::fs::PermissionsExt, sync::atomic::AtomicUsize};

use nucleus_core::{
    Entry, Identity,
    batch::{ItemReason, Manifest, ShardPhase, WaveComplete},
    profiles::{BatchPolicy, BatchReviewMode, ExceptionSweep},
};
use nucleus_forge::GitHub;
use nucleus_store::{DispatchSettings, Store, TaskAdmissionFacts, batch::Admission};
use serde_json::json;

use super::*;
use crate::tests::{Due, REPOSITORY, create_fixture_commit, git, registry_fixture};

fn bindings(scratch: &Path) -> crate::prompt::ScratchBindings<'_> {
    crate::prompt::ScratchBindings {
        scratch,
        test_temp: Path::new("test-temp"),
    }
}

const PARENT: &str = "t-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

async fn fixture(
    shards: u32,
    wave_size: u32,
    items: usize,
    heavy: bool,
) -> (tempfile::TempDir, Service, Vec<String>) {
    configured_fixture(shards, wave_size, items, heavy, BatchPolicy::default()).await
}

async fn configured_fixture(
    shards: u32,
    wave_size: u32,
    items: usize,
    heavy: bool,
    config: BatchPolicy,
) -> (tempfile::TempDir, Service, Vec<String>) {
    let (home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let brief = format!(
        "---\nqueue:\n  complexity: low\n  weight: {}\n---\n\n# Update the fixture",
        if heavy { "heavy" } else { "normal" }
    );
    let parent = Task::new(
        Identity {
            id: PARENT.into(),
            reference: "batch-fixture".into(),
            repository: REPOSITORY.into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        brief,
        None,
    );
    let policy = BatchPolicy {
        shards,
        wave_size,
        rotate_every_waves: config.rotate_every_waves.or(Some(1)),
        ..config
    };
    let manifest: Manifest = serde_json::from_value(json!({
        "version":1, "items":(0..items).map(|n| json!({"id":format!("item-{n}"),"payload":{"data":"private-to-wave"}})).collect::<Vec<_>>(),
    })).unwrap();
    let assignment = manifest.partition(shards).unwrap();
    let admission = Admission {
        policy,
        manifest,
        assignment,
    };
    let ids = {
        let mut state = service.state.lock().await;
        state
            .store
            .create_with_facts(
                &parent,
                &event("fixture"),
                TaskAdmissionFacts {
                    batch: Some(&admission),
                    ..TaskAdmissionFacts::default()
                },
            )
            .unwrap();
        assert_eq!(state.store.list().unwrap().readable.len(), 1);
        state.store.batch_execution_ids(PARENT).unwrap()
    };
    (home, service, ids)
}

fn host(state: RunState) -> Due {
    Due(AtomicUsize::new(0), Some(state))
}

async fn reserve_wave(
    service: &Service,
    id: &str,
    checkout: &Checkout<'_>,
    sent: bool,
) -> (String, [u8; 32], serde_json::Value) {
    let mut row = service.task(id).await.unwrap();
    if row.task.phase() == Phase::Queued {
        assert_eq!(
            Box::pin(service.advance(&row, &host(RunState::Gone)))
                .await
                .unwrap(),
            Action::Advance(Phase::Working)
        );
        row = service.task(id).await.unwrap();
    }
    let workspace = Observed::Known(checkout.observe().unwrap());
    let observed = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(Forge::Absent),
        workspace,
    };
    let shard = service.batch_execution(id).await.unwrap().unwrap();
    let instance = row.task.next_launch_instance().unwrap();
    let (ticket, scratch) = service.launch_paths(checkout, &instance).unwrap();
    let assignment = service
        .batch_worker_assignment(
            &shard,
            &row,
            checkout,
            &observed.workspace,
            bindings(&scratch),
            &ticket,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(assignment.assignment.text.contains("wave.json"));
    assert!(!assignment.assignment.text.contains("private-to-wave"));
    let page = assignment.page.as_ref().unwrap();
    let mut task = row.task.clone();
    let credential = task
        .reserve_grouped_launch(
            &observed,
            LaunchInputs {
                thread: format!("thread:{instance}"),
                started_at: now_ms(),
                input: "fixture".into(),
                scratch: Some(scratch.clone()),
            },
            &[42; 32],
            None,
            "fixture".into(),
        )
        .unwrap();
    let token = *credential.as_bytes();
    service
        .write_run_files(
            &row.task,
            &task,
            credential,
            (LaneContext::default(), assignment.assignment.size),
            Some(assignment.artifact),
        )
        .await
        .unwrap();
    service
        .save_batch_change(
            &row,
            &task,
            &event("run_reserved"),
            None,
            nucleus_store::batch::WaveChange::Lease {
                page,
                checkout: checkout.path(),
                fresh_worker: true,
            },
        )
        .await
        .unwrap();
    if sent {
        let row = service.task(id).await.unwrap();
        task.record_send(&instance, now_ms()).unwrap();
        service.save(&row, task, &event("host_send")).await.unwrap();
    }
    let path = scratch.join("wave.json");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o444
    );
    (
        instance,
        token,
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap(),
    )
}

fn commit(checkout: &Checkout<'_>, label: &str) -> Head {
    let path = checkout.path();
    create_fixture_commit(path, label);
    git(path, &["rev-parse", "HEAD"]).parse().unwrap()
}

fn item_ids(page: &serde_json::Value) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().into())
        .collect()
}

#[tokio::test]
async fn bounded_pages_authenticate_all_outcomes_and_rotate_on_the_same_branch() {
    let (_home, service, ids) = fixture(1, 3, 4, false).await;
    let project = service.fixture();
    let worktrees = service.worktrees();
    let id = &ids[0];
    let checkout = worktrees
        .checkout(&project.checkout, REPOSITORY, id)
        .unwrap();
    checkout.allocate(&project.start).unwrap();
    let (instance, token, page) = reserve_wave(&service, id, &checkout, true).await;
    let ids = item_ids(&page);
    assert_eq!(ids.len(), 3);
    let head = commit(&checkout, "Wave 1");
    let wave = WaveComplete {
        wave: 1,
        head: head.clone(),
        done_ids: vec![ids[0].clone()],
        skipped: vec![ItemReason {
            id: ids[1].clone(),
            reason: "Current".into(),
        }],
        failed: vec![ItemReason {
            id: ids[2].clone(),
            reason: "Invalid fixture".into(),
        }],
        context_pressure: false,
        code_changed: None,
        summary: "One fixture updated".into(),
    };
    assert!(
        service
            .report(id, &instance, &[0; 32], Report::WaveComplete(wave.clone()))
            .await
            .is_err()
    );
    let mut invalid = wave.clone();
    invalid.done_ids.push(ids[1].clone());
    assert!(
        service
            .report(id, &instance, &token, Report::WaveComplete(invalid))
            .await
            .is_err()
    );
    service
        .report(id, &instance, &token, Report::WaveComplete(wave.clone()))
        .await
        .unwrap();
    let row = service.task(id).await.unwrap();
    assert_eq!(
        service
            .advance(&row, &host(RunState::Running))
            .await
            .unwrap(),
        Action::Wait(WaitReason::Running)
    );
    assert_eq!(
        service.advance(&row, &host(RunState::Ended)).await.unwrap(),
        Action::Advance(Phase::Working)
    );
    let rotated = service.task(id).await.unwrap();
    assert!(rotated.task.threads().get(Role::Worker).is_none());
    assert_eq!(rotated.task.threads().rotated_workers().count(), 1);
    let (next, _, page) = reserve_wave(&service, id, &checkout, true).await;
    assert_ne!(next, instance);
    assert_eq!(page["waveNumber"], 2);
    assert_eq!(page["prevWaveHead"], head.as_str());
    assert_eq!(item_ids(&page), ["item-3"]);
    assert_eq!(checkout.observe().unwrap(), Workspace::Clean(head.clone()));
    service
        .report(id, &instance, &token, Report::WaveComplete(wave))
        .await
        .unwrap();
    let state = service.state.lock().await;
    let items = state.store.batch_items(PARENT, 0).unwrap();
    assert_eq!(
        items
            .iter()
            .map(|item| item.state.as_str())
            .collect::<Vec<_>>(),
        ["done", "skipped", "failed", "leased"]
    );
    assert_eq!(items[0].commit_sha.as_deref(), Some(head.as_str()));
    assert_eq!(items[2].attempts, 1);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "trace the same exception through planner guidance and closeout"
)]
async fn failures_from_a_prior_wave_require_planner_attention_without_a_pr() {
    let config = BatchPolicy {
        exception_sweep: ExceptionSweep {
            enabled: false,
            ..ExceptionSweep::default()
        },
        ..BatchPolicy::default()
    };
    let (_home, service, ids) = configured_fixture(1, 1, 2, false, config).await;
    let project = service.fixture();
    let work = service.worktrees();
    let id = &ids[0];
    let checkout = work.checkout(&project.checkout, REPOSITORY, id).unwrap();
    checkout.allocate(&project.start).unwrap();

    for wave in [1, 2] {
        let (instance, token, page) = reserve_wave(&service, id, &checkout, true).await;
        let item = ItemReason {
            id: item_ids(&page).remove(0),
            reason: if wave == 1 {
                "Invalid input"
            } else {
                "Already current"
            }
            .into(),
        };
        let (failed, skipped) = if wave == 1 {
            (vec![item], vec![])
        } else {
            (vec![], vec![item])
        };
        service
            .report(
                id,
                &instance,
                &token,
                Report::WaveComplete(WaveComplete {
                    wave,
                    head: project.start.clone(),
                    done_ids: vec![],
                    skipped,
                    failed,
                    context_pressure: false,
                    code_changed: None,
                    summary: "No changes committed".into(),
                }),
            )
            .await
            .unwrap();
        let row = service.task(id).await.unwrap();
        assert_eq!(
            Box::pin(service.advance(&row, &host(RunState::Ended)))
                .await
                .unwrap(),
            Action::Advance(Phase::Working)
        );
    }

    let row = service.task(id).await.unwrap();
    assert!(matches!(
        service.advance(&row, &host(RunState::Ended)).await.unwrap(),
        Action::Ask(Question::BatchExceptions { .. })
    ));
    service.state.lock().await.store = Store::open(&service.storage).unwrap();
    let row = service.task(id).await.unwrap();
    assert!(matches!(
        row.task.question(),
        Some(Question::BatchExceptions { .. })
    ));
    assert!(row.task.run().is_none() && row.task.pull_request().is_none());
    assert_eq!(
        checkout.observe().unwrap(),
        Workspace::Clean(project.start.clone())
    );

    let next = Box::pin(crate::web::task_next_for(
        &service,
        PARENT,
        &crate::web::ControllerScope::default(),
        &nucleus_core::Authority::Operator {
            actor: "fixture".into(),
        },
    ))
    .await
    .unwrap();
    let next = serde_json::to_value(next).unwrap();
    assert_eq!(next["phase"], "working");
    assert_eq!(next["attention"], "attention");
    assert!(
        next["waitDetail"]
            .as_str()
            .unwrap()
            .contains("item-0 (failed, 1 attempts) Invalid input")
    );

    let events = service.history(PARENT, None, 30).await.unwrap();
    let failure = events
        .iter()
        .find(|event| event.content.kind == "batch_wave_failures")
        .unwrap();
    let detail: serde_json::Value = serde_json::from_str(&failure.content.detail).unwrap();
    assert_eq!(
        detail["failed"],
        json!([{"id":"item-0","reason":"Invalid input"}])
    );
    let authority = nucleus_core::Authority::Operator {
        actor: "fixture".into(),
    };
    service
        .batch_command(
            PARENT,
            None,
            &authority,
            nucleus_core::Command::Answer(nucleus_core::Answer::Work(
                "Inspect the invalid input again".into(),
            )),
            None,
            &crate::web::ControllerScope::default(),
        )
        .await
        .unwrap();
    let retry = reserve_wave(&service, id, &checkout, true).await;
    assert_eq!(retry.2["isExceptionSweep"], true);
    assert_eq!(item_ids(&retry.2), ["item-0"]);
    let detail = crate::web::task_detail_for(
        &service,
        PARENT,
        &crate::web::ControllerScope::default(),
        Some(&authority),
    )
    .await
    .unwrap();
    let detail = serde_json::to_value(detail).unwrap();
    let labels: Vec<_> = detail["lifecycle"]["transcript"]["cards"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|card| card["batchLabel"].as_str())
        .collect();
    assert!(labels.contains(&"Shard 0 · Wave 1"));
    assert!(labels.contains(&"Shard 0 · Wave 2"));
    assert!(labels.contains(&"Shard 0 · Exception sweep"));

    complete_wave(
        &service,
        id,
        &retry,
        &project.start,
        vec![],
        item_ids(&retry.2),
    )
    .await;
    let row = service.task(id).await.unwrap();
    assert!(matches!(
        service.advance(&row, &host(RunState::Ended)).await.unwrap(),
        Action::Ask(Question::BatchExceptions { .. })
    ));
    service
        .command(
            id,
            &nucleus_core::Authority::Operator {
                actor: "fixture".into(),
            },
            nucleus_core::Command::Answer(nucleus_core::Answer::Accept {
                head: project.start,
                reason: "Keep the exceptions in the report".into(),
            }),
        )
        .await
        .unwrap();
    let row = service.task(id).await.unwrap();
    assert_eq!(
        service.advance(&row, &host(RunState::Ended)).await.unwrap(),
        Action::Advance(Phase::Closing)
    );
}

#[tokio::test]
async fn skipped_only_shard_queues_a_planner_notice_and_closes_without_a_commit() {
    let (_home, service, ids) = fixture(1, 1, 1, false).await;
    let project = service.fixture();
    let work = service.worktrees();
    let id = &ids[0];
    let checkout = work.checkout(&project.checkout, REPOSITORY, id).unwrap();
    checkout.allocate(&project.start).unwrap();

    let run = reserve_wave(&service, id, &checkout, true).await;
    Box::pin(complete_wave_with_skip(
        &service,
        id,
        &run,
        &project.start,
        None,
        "item-0",
    ))
    .await;
    let row = service.task(id).await.unwrap();
    assert_eq!(
        service.advance(&row, &host(RunState::Ended)).await.unwrap(),
        Action::Advance(Phase::Closing)
    );
    let closing = service.task(id).await.unwrap();
    assert!(closing.task.question().is_none());
    assert!(closing.task.pull_request().is_none());

    let mut state = service.state.lock().await;
    state.store = Store::open(&service.storage).unwrap();
    let notice = state.store.next_tell().unwrap().unwrap();
    assert!(notice.text.contains("Batch Exceptions"));
    assert!(
        notice
            .text
            .contains("item-0 (skipped, 0 attempts) Already current")
    );
    assert_eq!(notice.to_project, crate::tests::REGISTERED_PROJECT);
}

#[tokio::test]
async fn quiescent_restart_attributes_commits_and_keeps_unfinished_dirty_wave() {
    let (_home, service, ids) = fixture(1, 2, 3, false).await;
    let project = service.fixture();
    let worktrees = service.worktrees();
    let id = &ids[0];
    let checkout = worktrees
        .checkout(&project.checkout, REPOSITORY, id)
        .unwrap();
    checkout.allocate(&project.start).unwrap();
    let (_, _, page) = reserve_wave(&service, id, &checkout, true).await;
    let ids = item_ids(&page);
    let checkpoint =
        json!({"task":PARENT,"shard":0,"wave":1,"done":[&ids[0]],"skipped":[],"failed":[]});
    let head = commit(
        &checkout,
        &format!("Partial wave\n\nNucleus-Wave-Checkpoint: {checkpoint}"),
    );
    let empty_checkpoint =
        json!({"task":PARENT,"shard":0,"wave":1,"done":[],"skipped":[],"failed":[]});
    commit(
        &checkout,
        &format!("Unattributed work\n\nNucleus-Wave-Checkpoint: {empty_checkpoint}"),
    );
    std::fs::write(checkout.path().join("uncommitted"), "Keep").unwrap();
    service.state.lock().await.store = Store::open(&service.storage).unwrap();
    let row = service.task(id).await.unwrap();
    assert_eq!(
        service
            .advance(&row, &host(RunState::Running))
            .await
            .unwrap(),
        Action::Wait(WaitReason::Running)
    );
    assert_eq!(
        service.batch_execution(id).await.unwrap().unwrap().head,
        Some(project.start.clone())
    );
    assert_eq!(
        service.advance(&row, &host(RunState::Gone)).await.unwrap(),
        Action::Advance(Phase::Working)
    );
    let shard = service.batch_execution(id).await.unwrap().unwrap();
    assert_eq!(shard.head, Some(head));
    assert!(shard.resume_wave);
    assert_eq!(shard.wave, 1);
    let (_, _, resumed) = reserve_wave(&service, id, &checkout, true).await;
    assert_eq!(resumed["waveNumber"], 1);
    assert_eq!(item_ids(&resumed), [ids[1].clone()]);
    assert_eq!(resumed["completedInWave"][0]["id"], ids[0]);
    assert_eq!(
        std::fs::read_to_string(checkout.path().join("uncommitted")).unwrap(),
        "Keep"
    );
}

#[tokio::test]
async fn scheduler_caps_count_native_shard_runs_without_counting_the_parent() {
    let (_home, service, ids) = fixture(3, 1, 3, true).await;
    let project = service.fixture();
    let work = service.worktrees();
    let first = work
        .checkout(&project.checkout, REPOSITORY, &ids[0])
        .unwrap();
    let second = work
        .checkout(&project.checkout, REPOSITORY, &ids[1])
        .unwrap();
    let mut state = service.state.lock().await;
    state.settings.dispatch = Some(DispatchSettings {
        total_slots: 3,
        heavy_slots: 1,
        project_default_slots: 2,
        ..DispatchSettings::default()
    });
    service.wake_batch_executions(&mut state, &ids).unwrap();
    drop(state);
    first.allocate(&project.start).unwrap();
    reserve_wave(&service, &ids[0], &first, true).await;
    {
        let state = service.state.lock().await;
        let slots = state.store.slot_occupancy().unwrap().slots;
        assert_eq!((slots.total, slots.heavy), (1, 1));
        assert!(
            service
                .capacity_candidate(&state, |_| Some(()))
                .unwrap()
                .is_none()
        );
    }
    service
        .state
        .lock()
        .await
        .settings
        .dispatch
        .as_mut()
        .unwrap()
        .heavy_slots = 3;
    second.allocate(&project.start).unwrap();
    reserve_wave(&service, &ids[1], &second, true).await;
    {
        let mut state = service.state.lock().await;
        let occupancy = state.store.slot_occupancy().unwrap();
        assert_eq!(occupancy.slots.total, 2);
        assert_eq!(occupancy.repositories[REPOSITORY].active_in_flight, 2);
        assert!(
            service
                .capacity_candidate(&state, |_| Some(()))
                .unwrap()
                .is_none()
        );
        state
            .settings
            .dispatch
            .as_mut()
            .unwrap()
            .project_default_slots = 3;
        assert_eq!(
            service
                .capacity_candidate(&state, |_| Some(()))
                .unwrap()
                .map(|((), id)| id),
            Some(ids[2].as_str())
        );
    }
    let shard = service.batch_execution(&ids[0]).await.unwrap().unwrap();
    assert_eq!(shard.phase, ShardPhase::Working);
    assert!(first.path().starts_with(nucleus_work::checkout_path(
        service.storage.work().path(),
        REPOSITORY,
        PARENT
    )));
    assert_ne!(first.path(), second.path());
}

#[expect(
    clippy::too_many_lines,
    reason = "fixture checks the assignment and binds the corresponding run"
)]
async fn reserve_pr_role(
    service: &Service,
    row: &TaskRow,
    checkout: &Checkout<'_>,
    pr: Option<&nucleus_core::PullRequest>,
) -> (String, [u8; 32]) {
    let mut task = row.task.clone();
    let instance = task.next_launch_instance().unwrap();
    let (ticket, scratch) = service.launch_paths(checkout, &instance).unwrap();
    let mut observation = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(pr.map_or(Forge::Absent, |pr| Forge::Open {
            pr: pr.clone(),
            checks: CheckState::Ready,
        })),
        workspace: Observed::Known(checkout.observe().unwrap()),
    };
    let role = if task.phase() == Phase::Reviewing {
        Role::Reviewer
    } else {
        Role::Worker
    };
    if let Some(thread) = task.threads().get(role) {
        observation.host = Observed::Known(Host::Retained {
            thread: thread.into(),
            state: nucleus_core::RetainedThread::Queueable,
        });
    }
    let thread = if let Action::Launch {
        via: Launch::Continue { thread },
        ..
    } = decide(&task, &observation)
    {
        thread
    } else {
        format!("thread:{instance}")
    };
    let callback = task
        .reserve_grouped_launch(
            &observation,
            LaunchInputs {
                thread,
                started_at: now_ms(),
                input: "fixture".into(),
                scratch: Some(scratch.clone()),
            },
            &[7; 32],
            None,
            "fixture".into(),
        )
        .unwrap();
    let artifacts = if task.wave_review_head().is_some() {
        let shard = service
            .batch_execution(&row.task.identity().id)
            .await
            .unwrap()
            .unwrap();
        let head = task.wave_review_head().unwrap();
        let assignment = service
            .batch_review_assignment(&shard, head, bindings(&scratch), &ticket, checkout, None)
            .await
            .unwrap();
        let base = shard.review_base().unwrap();
        assert!(
            assignment
                .assignment
                .text
                .contains(&format!("git diff {base}..{head}"))
        );
        assert!(assignment.assignment.text.contains("read-only"));
        (assignment.assignment.size, Some(assignment.artifact))
    } else if role == Role::Worker {
        let shard = service
            .batch_execution(&row.task.identity().id)
            .await
            .unwrap()
            .unwrap();
        let assignment = service
            .batch_worker_assignment(
                &shard,
                row,
                checkout,
                &observation.workspace,
                bindings(&scratch),
                &ticket,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(assignment.assignment.text.contains("one non-draft PR"));
        (assignment.assignment.size, Some(assignment.artifact))
    } else {
        (
            crate::prompt::batch_assignment(bindings(Path::new("scratch")), "fixture review").size,
            None,
        )
    };
    let token = *callback.as_bytes();
    service
        .write_run_files(
            &row.task,
            &task,
            callback,
            (LaneContext::default(), artifacts.0),
            artifacts.1,
        )
        .await
        .unwrap();
    let row = service
        .save(row, task.clone(), &event("run_reserved"))
        .await
        .unwrap();
    task.record_send(&instance, now_ms()).unwrap();
    service.save(&row, task, &event("host_send")).await.unwrap();
    (instance, token)
}

struct PullFixture {
    wire: serde_json::Value,
    graph: serde_json::Value,
    approval: Option<serde_json::Value>,
    merges: usize,
    review_post: Option<std::sync::Arc<ReviewPost>>,
}

#[derive(Default)]
struct ReviewPost {
    arrived: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

async fn batch_forge(
    pulls: Vec<PullFixture>,
) -> (
    GitHub,
    std::net::SocketAddr,
    std::sync::Arc<std::sync::Mutex<Vec<PullFixture>>>,
    tokio::task::JoinHandle<()>,
) {
    use axum::{
        Json, Router,
        extract::{Path as RoutePath, State},
        routing::{get, post, put},
    };
    use std::sync::{Arc, Mutex};
    type Pulls = Arc<Mutex<Vec<PullFixture>>>;
    let pulls = Arc::new(Mutex::new(pulls));
    let app = Router::new()
        .route("/user",get(|| async { Json(json!({"id":42,"login":"review-fixture"})) }))
        .route(&format!("/repos/{REPOSITORY}/pulls/{{number}}"),get(
            |State(pulls): State<Pulls>,RoutePath(number): RoutePath<usize>| async move {
                Json(pulls.lock().unwrap()[number-1].wire.clone())
            }
        ))
        .route("/graphql",post(
            |State(pulls): State<Pulls>, Json(request): Json<serde_json::Value>| async move {
                let number = request["variables"]["number"].as_u64().or_else(|| request["variables"]["pull"].as_u64()).unwrap_or(1);
                let pulls = pulls.lock().unwrap();
                let pull = &pulls[usize::try_from(number).unwrap()-1];
                let mut graph = pull.graph.clone();
                let node = &mut graph["data"]["repository"]["pullRequest"];
                node["state"] = if pull.merges > 0 { "MERGED" } else { "OPEN" }.into();
                if pull.merges > 0 {
                    node["mergeCommit"] = json!({"oid":pull.wire["merge_commit_sha"]});
                }
                Json(graph)
            }
        ))
        .route(&format!("/repos/{REPOSITORY}/pulls/{{number}}/reviews"),get(
            |State(pulls): State<Pulls>,RoutePath(number): RoutePath<usize>| async move {
                let reviews: Vec<_> = pulls.lock().unwrap()[number-1].approval.clone().into_iter().collect();
                Json(reviews)
            }
        ).post(
            |State(pulls): State<Pulls>, RoutePath(number): RoutePath<usize>, Json(request): Json<serde_json::Value>| async move {
                let paused = pulls.lock().unwrap()[number-1].review_post.take();
                if let Some(paused) = paused {
                    paused.arrived.notify_one();
                    paused.release.notified().await;
                }
                let mut pulls = pulls.lock().unwrap();
                let pull = &mut pulls[number-1];
                assert_eq!(request["commit_id"],pull.wire["head"]["sha"]);
                assert_eq!(request["event"],"APPROVE");
                assert!(pull.approval.is_none());
                let reply = json!({"id":17,"user":{"id":42,"login":"review-fixture"},"commit_id":request["commit_id"],"state":"APPROVED","body":request["body"]});
                pull.approval = Some(reply.clone());
                (axum::http::StatusCode::CREATED,Json(reply))
            }
        ))
        .route(&format!("/repos/{REPOSITORY}/pulls/{{number}}/reviews/17"),get(
            |State(pulls): State<Pulls>,RoutePath(number): RoutePath<usize>| async move {
                Json(pulls.lock().unwrap()[number-1].approval.clone().unwrap())
            }
        ))
        .route(&format!("/repos/{REPOSITORY}/pulls/{{number}}/merge"),put(
            |State(pulls): State<Pulls>,RoutePath(number): RoutePath<usize>,Json(request): Json<serde_json::Value>| async move {
                let mut pulls = pulls.lock().unwrap();
                let pull = &mut pulls[number-1];
                assert_eq!(request["sha"],pull.wire["head"]["sha"]);
                assert_eq!(pull.approval.as_ref().unwrap()["commit_id"],request["sha"]);
                pull.merges += 1;
                pull.wire["state"] = "closed".into();
                pull.wire["merged"] = true.into();
                pull.wire["merge_commit_sha"] = request["sha"].clone();
                Json(json!({"merged":true,"sha":request["sha"],"message":"merged"}))
            }
        ))
        .with_state(pulls.clone());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (
        GitHub::loopback_fixture(address).unwrap(),
        address,
        pulls,
        server,
    )
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one trace covers two published shards and their standard merge gates"
)]
async fn final_mode_closes_after_each_shard_publishes_and_merges_its_own_reviewed_head() {
    let (_home, mut service, ids) = fixture(2, 1, 2, false).await;
    let project = service.fixture();
    let mut ready = Vec::new();
    let mut pulls = Vec::new();
    for (index, id) in ids.iter().enumerate() {
        let work = service.worktrees();
        let checkout = work.checkout(&project.checkout, REPOSITORY, id).unwrap();
        checkout.allocate(&project.start).unwrap();
        let (run, token, page) = reserve_wave(&service, id, &checkout, true).await;
        let ids = item_ids(&page);
        let head = commit(&checkout, &format!("Shard {index} result"));
        service
            .report(
                id,
                &run,
                &token,
                Report::WaveComplete(WaveComplete {
                    wave: 1,
                    head: head.clone(),
                    done_ids: ids,
                    skipped: vec![],
                    failed: vec![],
                    context_pressure: false,
                    code_changed: None,
                    summary: "Updated fixture".into(),
                }),
            )
            .await
            .unwrap();
        let row = service.task(id).await.unwrap();
        service.advance(&row, &host(RunState::Ended)).await.unwrap();
        let row = service.task(id).await.unwrap();
        service.advance(&row, &host(RunState::Ended)).await.unwrap();
        assert_eq!(
            service.batch_execution(id).await.unwrap().unwrap().phase,
            ShardPhase::PrPublishing
        );
        let mut pull = crate::tests::forge_pull(&head);
        let number = index + 1;
        let url = format!("https://github.com/{REPOSITORY}/pull/{number}");
        pull["number"] = json!(number);
        pull["html_url"] = json!(url);
        pull["head"]["ref"] = json!(checkout.branch());
        pull["user"] = json!({"id":11,"login":"fixture-author"});
        pull["draft"] = false.into();
        pulls.push(PullFixture {
            wire: pull,
            graph: crate::tests::forge_checks(&head),
            approval: None,
            merges: 0,
            review_post: None,
        });
        ready.push(nucleus_core::PullRequest { head, url });
    }
    let (forge, address, pulls, forge_server) = batch_forge(pulls).await;
    service.forge = forge;
    let (native, native_server) = crate::tests::empty_archive_fixture(3).await;
    let mut shell_rows = Vec::new();
    service.github_accounts =
        std::sync::Arc::new(crate::github_accounts::GitHubAccounts::with_fixture(
            service.settings.clone(),
            &format!("http://{address}"),
        ));
    service
        .github_accounts
        .seed_reviewer_fixture(
            &nucleus_store::GitHubAccount {
                host: "github.com".into(),
                user_id: "42".into(),
                login: "review-fixture".into(),
            },
            "selected-reviewer",
        )
        .unwrap();
    for (id, pr) in ids.iter().zip(&ready) {
        let work = service.worktrees();
        let checkout = work.checkout(&project.checkout, REPOSITORY, id).unwrap();
        let row = service.task(id).await.unwrap();
        let (run, token) = reserve_pr_role(&service, &row, &checkout, None).await;
        service
            .report(id, &run, &token, Report::Work(pr.clone().into()))
            .await
            .unwrap();
        let row = service.task(id).await.unwrap();
        assert_eq!(
            service.advance(&row, &host(RunState::Ended)).await.unwrap(),
            Action::Advance(Phase::Reviewing)
        );
        let row = service.task(id).await.unwrap();
        let (run, token) = reserve_pr_role(&service, &row, &checkout, Some(pr)).await;
        service
            .report(
                id,
                &run,
                &token,
                Report::Review {
                    head: pr.head.clone(),
                    decision: nucleus_core::Review::Approve,
                    summary: "Reviewed fixture head".into(),
                    finding_titles: vec![],
                    no_code_defect: false,
                },
            )
            .await
            .unwrap();
        let row = service.task(id).await.unwrap();
        assert_eq!(
            service.advance(&row, &host(RunState::Ended)).await.unwrap(),
            Action::Advance(Phase::Merging)
        );
        let reviewed = service.task(id).await.unwrap();
        let binding = service.binding(&checkout).unwrap();
        shell_rows.extend(crate::tests::archived_checkout_rows(
            &binding,
            &reviewed.task,
        ));
        shell_rows.extend(reviewed.task.threads().rotated_workers().map(|thread| json!({
            "id":thread,"projectId":binding.project_id,"worktreePath":binding.worktree_path,
            "branch":binding.branch,"status":"completed","activeRunId":null,
            "archivedAt":"2026-11-27T12:00:00Z","pendingRuntimeRequest":null,"pendingBackgroundTasks":[]
        })));
    }
    service.host = native.with_quiet_fixture_processes();
    service.host.fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
        "snapshotSequence":3,"projects":[{"id":project.host_project,"workspaceRoot":project.checkout}],"threads":[],"archivedThreads":shell_rows
    }}));
    for (index, id) in ids.iter().enumerate() {
        let row = service.task(id).await.unwrap();
        assert_eq!(
            service
                .advance(&row, &service.host.fixture_pass())
                .await
                .unwrap(),
            Action::Advance(Phase::Closing),
        );
        let row = service.task(id).await.unwrap();
        assert_eq!(row.task.phase(), Phase::Closing);
        let action = service
            .advance(&row, &service.host.fixture_pass())
            .await
            .unwrap();
        assert!(matches!(action, Action::Close { .. }));
        assert_eq!(service.task(id).await.unwrap().task.phase(), Phase::Done);
        assert!(
            !nucleus_work::checkout_path(service.storage.work().path(), REPOSITORY, id).exists()
        );
        assert_eq!(
            service.task(PARENT).await.unwrap().task.phase(),
            if index == 0 {
                Phase::Merging
            } else {
                Phase::Done
            }
        );
    }
    assert!(
        pulls
            .lock()
            .unwrap()
            .iter()
            .all(|pull| pull.merges == 1 && pull.approval.is_some())
    );
    forge_server.abort();
    native_server.abort();
}

async fn complete_wave_with_skip(
    service: &Service,
    id: &str,
    run: &(String, [u8; 32], serde_json::Value),
    head: &Head,
    done: Option<String>,
    skipped: &str,
) {
    service
        .report(
            id,
            &run.0,
            &run.1,
            Report::WaveComplete(WaveComplete {
                wave: run.2["waveNumber"].as_i64().unwrap(),
                head: head.clone(),
                done_ids: done.into_iter().collect(),
                skipped: vec![ItemReason {
                    id: skipped.into(),
                    reason: "Already current".into(),
                }],
                failed: vec![],
                context_pressure: false,
                code_changed: None,
                summary: "Skipped an already current item".into(),
            }),
        )
        .await
        .unwrap();
    let row = service.task(id).await.unwrap();
    service.advance(&row, &host(RunState::Ended)).await.unwrap();
}

async fn complete_wave(
    service: &Service,
    id: &str,
    run: &(String, [u8; 32], serde_json::Value),
    head: &Head,
    done_ids: Vec<String>,
    failures: Vec<String>,
) -> Action {
    service
        .report(
            id,
            &run.0,
            &run.1,
            Report::WaveComplete(WaveComplete {
                wave: run.2["waveNumber"].as_i64().unwrap(),
                head: head.clone(),
                done_ids,
                skipped: vec![],
                failed: failures
                    .into_iter()
                    .map(|id| ItemReason {
                        id,
                        reason: "Fixture is still invalid".into(),
                    })
                    .collect(),
                context_pressure: false,
                code_changed: None,
                summary: "Updated fixture".into(),
            }),
        )
        .await
        .unwrap();
    let row = service.task(id).await.unwrap();
    // Boxed to keep callers under clippy's future size limit.
    Box::pin(service.advance(&row, &host(RunState::Ended)))
        .await
        .unwrap()
}

async fn review_wave(
    service: &Service,
    id: &str,
    checkout: &Checkout<'_>,
    head: &Head,
    decision: nucleus_core::Review,
) {
    let row = service.task(id).await.unwrap();
    assert_eq!(row.task.wave_review_head(), Some(head));
    let (run, token) = reserve_pr_role(service, &row, checkout, None).await;
    let active = service.task(id).await.unwrap();
    let scratch = active
        .task
        .run()
        .unwrap()
        .launch()
        .scratch
        .as_ref()
        .unwrap();
    let page: serde_json::Value =
        serde_json::from_slice(&std::fs::read(scratch.join("wave.json")).unwrap()).unwrap();
    assert!(item_ids(&page).is_empty());
    assert!(!page["completedInWave"].as_array().unwrap().is_empty());
    assert_ne!(
        active.task.threads().get(Role::Reviewer),
        active.task.threads().get(Role::Worker)
    );
    assert!(
        service
            .report(
                id,
                &run,
                &token,
                Report::Review {
                    head: head.clone(),
                    decision,
                    summary: "Reviewed the scoped fixture diff".into(),
                    finding_titles: vec![],
                    no_code_defect: false,
                }
            )
            .await
            .is_ok()
    );
    let active = service.task(id).await.unwrap();
    assert_eq!(
        Box::pin(service.advance(&active, &host(RunState::Running)))
            .await
            .unwrap(),
        Action::Wait(WaitReason::Running)
    );
    assert_eq!(
        Box::pin(service.advance(&active, &host(RunState::Ended)))
            .await
            .unwrap(),
        Action::Advance(Phase::Working)
    );
}

#[tokio::test]
async fn dirty_wave_review_surfaces_paths_and_shard_recovery() {
    let config = BatchPolicy {
        review_mode: BatchReviewMode::Wave,
        ..BatchPolicy::default()
    };
    let (_home, service, ids) = configured_fixture(1, 1, 1, false, config).await;
    let id = &ids[0];
    let project = service.fixture();
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&project.checkout, REPOSITORY, id)
        .unwrap();
    checkout.allocate(&project.start).unwrap();
    let wave = reserve_wave(&service, id, &checkout, true).await;
    let head = commit(&checkout, "First page");
    assert_eq!(
        complete_wave(&service, id, &wave, &head, item_ids(&wave.2), vec![]).await,
        Action::Advance(Phase::Reviewing)
    );
    let row = service.task(id).await.unwrap();
    let (run, token) = reserve_pr_role(&service, &row, &checkout, None).await;
    service
        .report(
            id,
            &run,
            &token,
            Report::Review {
                head,
                decision: nucleus_core::Review::Approve,
                summary: "Reviewed".into(),
                finding_titles: vec![],
                no_code_defect: false,
            },
        )
        .await
        .unwrap();
    std::fs::write(checkout.path().join("dirty.txt"), "keep").unwrap();
    let row = service.task(id).await.unwrap();
    let action = Box::pin(service.advance(&row, &host(RunState::Ended)))
        .await
        .unwrap();
    let Action::Ask(Question::DirtyReview { paths, recovery }) = action else {
        panic!("expected dirty review: {action:?}")
    };
    assert!(paths.contains("dirty.txt"));
    assert_eq!(
        recovery,
        format!("nucleus move {PARENT} reviewing --shard 0")
    );
    assert_eq!(
        std::fs::read_to_string(checkout.path().join("dirty.txt")).unwrap(),
        "keep"
    );
    let parent = service.task(PARENT).await.unwrap();
    assert_eq!(
        service.state.lock().await.task_attention(&parent).unwrap(),
        crate::attention::TaskAttention::Attention
    );
}

#[tokio::test]
async fn wave_review_reworks_the_same_page_and_advances_only_the_approved_watermark() {
    let config = BatchPolicy {
        review_mode: BatchReviewMode::Wave,
        ..BatchPolicy::default()
    };
    let (_home, service, ids) = configured_fixture(1, 1, 2, false, config).await;
    let id = &ids[0];
    let project = service.fixture();
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&project.checkout, REPOSITORY, id)
        .unwrap();
    checkout.allocate(&project.start).unwrap();

    let first = reserve_wave(&service, id, &checkout, true).await;
    let head = commit(&checkout, "First page");
    assert_eq!(
        complete_wave(&service, id, &first, &head, item_ids(&first.2), vec![]).await,
        Action::Advance(Phase::Reviewing)
    );
    Box::pin(review_wave(
        &service,
        id,
        &checkout,
        &head,
        nucleus_core::Review::Changes,
    ))
    .await;
    let shard = service.batch_execution(id).await.unwrap().unwrap();
    assert_eq!(shard.phase, ShardPhase::WaveChanges);
    assert!(shard.reviewed_head.is_none());
    assert_eq!(shard.review_base(), Some(&project.start));

    let revision = reserve_wave(&service, id, &checkout, true).await;
    assert_eq!(item_ids(&revision.2), item_ids(&first.2));
    assert_eq!(revision.2["waveNumber"], 1);
    let revised_head = commit(&checkout, "Rework the first page");
    complete_wave(
        &service,
        id,
        &revision,
        &revised_head,
        item_ids(&revision.2),
        vec![],
    )
    .await;
    Box::pin(review_wave(
        &service,
        id,
        &checkout,
        &revised_head,
        nucleus_core::Review::Approve,
    ))
    .await;
    let shard = service.batch_execution(id).await.unwrap().unwrap();
    assert_eq!(shard.reviewed_wave, 1);
    assert_eq!(shard.reviewed_head.as_ref(), Some(&revised_head));
    let settled = service.task(id).await.unwrap();
    assert!(settled.task.threads().get(Role::Reviewer).is_none());
    let next = reserve_wave(&service, id, &checkout, true).await;
    assert_eq!(next.2["waveNumber"], 2);
    assert_eq!(item_ids(&next.2), ["item-1"]);
    assert_eq!(
        service
            .state
            .lock()
            .await
            .store
            .batch_items(PARENT, 0)
            .unwrap()[0]
            .state,
        "approved"
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "trace both exact and divergent heads through publication"
)]
async fn wave_approval_publishes_only_at_the_unchanged_head() {
    let config = BatchPolicy {
        review_mode: BatchReviewMode::Wave,
        rotate_every_waves: Some(20),
        ..BatchPolicy::default()
    };
    let (_home, mut service, ids) = configured_fixture(2, 2, 4, false, config).await;
    let project = service.fixture();
    let mut pulls = Vec::new();
    let mut requests = Vec::new();
    for (index, id) in ids.iter().enumerate() {
        let worktrees = service.worktrees();
        let checkout = worktrees
            .checkout(&project.checkout, REPOSITORY, id)
            .unwrap();
        checkout.allocate(&project.start).unwrap();
        let page = reserve_wave(&service, id, &checkout, true).await;
        let head = commit(&checkout, "Complete wave");
        let mut items = item_ids(&page.2);
        if index == 0 {
            let skipped = items.pop().unwrap();
            Box::pin(complete_wave_with_skip(
                &service,
                id,
                &page,
                &head,
                items.pop(),
                &skipped,
            ))
            .await;
        } else {
            complete_wave(&service, id, &page, &head, items, vec![]).await;
        }
        Box::pin(review_wave(
            &service,
            id,
            &checkout,
            &head,
            nucleus_core::Review::Approve,
        ))
        .await;
        let row = service.task(id).await.unwrap();
        service.advance(&row, &host(RunState::Ended)).await.unwrap();
        let published = if index == 0 {
            head
        } else {
            git(
                checkout.path(),
                &["reset", "--hard", project.start.as_str()],
            );
            commit(&checkout, "Divergent published head")
        };
        let mut wire = crate::tests::forge_pull(&published);
        let number = index + 1;
        let url = format!("https://github.com/{REPOSITORY}/pull/{number}");
        wire["number"] = json!(number);
        wire["html_url"] = json!(url);
        wire["head"]["ref"] = json!(checkout.branch());
        wire["user"] = json!({"id":11,"login":"fixture-author"});
        wire["draft"] = false.into();
        pulls.push(PullFixture {
            wire,
            graph: crate::tests::forge_checks(&published),
            approval: None,
            merges: 0,
            review_post: None,
        });
        requests.push(nucleus_core::PullRequest {
            head: published,
            url,
        });
    }
    let (forge, _, pulls, server) = batch_forge(pulls).await;
    service.forge = forge;
    for (id, pr) in ids.iter().zip(&requests) {
        let worktrees = service.worktrees();
        let checkout = worktrees
            .checkout(&project.checkout, REPOSITORY, id)
            .unwrap();
        let row = service.task(id).await.unwrap();
        let (run, token) = reserve_pr_role(&service, &row, &checkout, None).await;
        service
            .report(id, &run, &token, Report::Work(pr.clone().into()))
            .await
            .unwrap();
        let row = service.task(id).await.unwrap();
        assert_eq!(
            service.advance(&row, &host(RunState::Ended)).await.unwrap(),
            Action::Advance(Phase::Reviewing)
        );
    }
    pulls.lock().unwrap()[0].wire["user"]["id"] = json!(42);
    let row = service.task(&ids[0]).await.unwrap();
    assert!(matches!(
        service.advance(&row, &host(RunState::Ended)).await,
        Err(ServiceError::ReviewPublication(
            crate::review_publication::PublicationError::SameAuthor
        ))
    ));
    assert!(pulls.lock().unwrap()[0].approval.is_none());
    let notice = service
        .state
        .lock()
        .await
        .store
        .next_tell()
        .unwrap()
        .unwrap();
    assert!(notice.text.contains("Batch Exceptions"));
    assert!(notice.text.contains("skipped, 0 attempts) Already current"));
    assert!(
        service
            .task(&ids[0])
            .await
            .unwrap()
            .task
            .question()
            .is_none()
    );
    // Make the first receipt terminal so an accidental second enqueue is observable.
    service
        .state
        .lock()
        .await
        .store
        .settle_tells(
            nucleus_store::TellRows::Receipt(&notice.id),
            nucleus_store::TellDispatch::Advance(nucleus_store::TellState::Delivered {
                at_ms: notice.recorded_at,
                thread: "fixture-planner".into(),
            }),
            notice.recorded_at,
        )
        .unwrap();
    pulls.lock().unwrap()[0].wire["user"]["id"] = json!(11);
    let review_post = std::sync::Arc::new(ReviewPost::default());
    pulls.lock().unwrap()[0].review_post = Some(review_post.clone());
    let row = service.task(&ids[0]).await.unwrap();
    let ended = host(RunState::Ended);
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(Box::pin(service.advance(&row, &ended)), async {
            review_post.arrived.notified().await;
            let _projects = service.project_writes.write().await;
            let mut state = service.state.lock().await;
            let before = service.settings.read::<nucleus_store::Projects>().unwrap();
            service
                .publish_projects(
                    &mut state,
                    &before.revision,
                    "fixture",
                    "Require up-to-date base",
                    |registry| {
                        let project = registry.projects.values_mut().next().unwrap();
                        project.require_up_to_date_base = true;
                        Ok(())
                    },
                )
                .unwrap();
            review_post.release.notify_one();
        })
    })
    .await
    .expect("project settings can change while GitHub is accepting a batch approval");
    assert!(matches!(
        result,
        Err(ServiceError::Store(StoreError::StaleTask))
    ));
    assert!(pulls.lock().unwrap()[0].approval.is_some());
    assert_eq!(service.task(&ids[0]).await.unwrap(), row);
    // The next pass reads back the same review. The forge fixture refuses a duplicate.
    assert_eq!(
        service.advance(&row, &host(RunState::Ended)).await.unwrap(),
        Action::Advance(Phase::Merging)
    );
    assert!(
        service
            .state
            .lock()
            .await
            .store
            .next_tell()
            .unwrap()
            .is_none()
    );
    let approved = service.task(&ids[0]).await.unwrap();
    let instance = approved.task.applied_review_instance().unwrap();
    let publication = service
        .state
        .lock()
        .await
        .store
        .review_publication(&ids[0], &instance)
        .unwrap()
        .unwrap();
    assert!(matches!(
        publication.outcome,
        nucleus_store::ReviewPublicationOutcome::Verified(_)
    ));
    assert_eq!(publication.intent.head, requests[0].head);

    let shard = service.batch_execution(&ids[1]).await.unwrap().unwrap();
    assert_eq!(shard.phase, ShardPhase::PrReviewing);
    assert!(shard.reviewed_head.is_none());
    let row = service.task(&ids[1]).await.unwrap();
    assert!(row.task.verdict().is_none());
    assert!(row.task.threads().get(Role::Reviewer).is_none());
    assert!(pulls.lock().unwrap()[1].approval.is_none());
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&project.checkout, REPOSITORY, &ids[1])
        .unwrap();
    let (run, _) = reserve_pr_role(&service, &row, &checkout, Some(&requests[1])).await;
    let fresh = service.task(&ids[1]).await.unwrap();
    let launch = fresh.task.run().unwrap().launch();
    assert_eq!(launch.instance, run);
    assert_eq!(launch.role, Role::Reviewer);
    assert_eq!(launch.review_head.as_ref(), Some(&requests[1].head));
    server.abort();
    let _ = server.await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "trace a sweep across clean and partial crashes"
)]
async fn sweep_releases_only_clean_unattributed_leases_and_reviews_recovered_commits() {
    let config = BatchPolicy {
        review_mode: BatchReviewMode::Wave,
        ..BatchPolicy::default()
    };
    let (_home, service, ids) = configured_fixture(1, 2, 4, false, config).await;
    let id = &ids[0];
    let project = service.fixture();
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&project.checkout, REPOSITORY, id)
        .unwrap();
    checkout.allocate(&project.start).unwrap();
    let first = reserve_wave(&service, id, &checkout, true).await;
    let head = commit(&checkout, "Normal wave");
    complete_wave(
        &service,
        id,
        &first,
        &head,
        vec!["item-0".into()],
        vec!["item-1".into()],
    )
    .await;
    Box::pin(review_wave(
        &service,
        id,
        &checkout,
        &head,
        nucleus_core::Review::Approve,
    ))
    .await;
    let second = reserve_wave(&service, id, &checkout, true).await;
    complete_wave(&service, id, &second, &head, vec![], item_ids(&second.2)).await;
    let row = service.task(id).await.unwrap();
    service.advance(&row, &host(RunState::Ended)).await.unwrap();

    let aborted = reserve_wave(&service, id, &checkout, true).await;
    assert_eq!(aborted.2["isExceptionSweep"], true);
    assert_eq!(item_ids(&aborted.2), ["item-1", "item-2"]);
    assert_eq!(aborted.2["items"][0]["priorAttempts"], 1);
    let row = service.task(id).await.unwrap();
    service.advance(&row, &host(RunState::Gone)).await.unwrap();
    let items = service
        .state
        .lock()
        .await
        .store
        .batch_items(PARENT, 0)
        .unwrap();
    assert_eq!(items[1].state, "failed");
    assert!(items[1].sweep_eligible);

    let re_leased = reserve_wave(&service, id, &checkout, true).await;
    assert_eq!(item_ids(&re_leased.2), item_ids(&aborted.2));
    let wave = re_leased.2["waveNumber"].as_i64().unwrap();
    let trailer =
        json!({"task":PARENT,"shard":0,"wave":wave,"done":["item-1"],"skipped":[],"failed":[]});
    let recovered = commit(
        &checkout,
        &format!("Fixed one exception\n\nNucleus-Wave-Checkpoint: {trailer}"),
    );
    service.state.lock().await.store = Store::open(&service.storage).unwrap();
    let row = service.task(id).await.unwrap();
    service.advance(&row, &host(RunState::Gone)).await.unwrap();
    let shard = service.batch_execution(id).await.unwrap().unwrap();
    assert_eq!(shard.wave, wave);
    assert!(shard.resume_wave);
    assert_eq!(shard.reviewed_head.as_ref(), Some(&head));
    let items = service
        .state
        .lock()
        .await
        .store
        .batch_items(PARENT, 0)
        .unwrap();
    assert_eq!(items[2].state, "leased");
    assert!(!items[2].sweep_eligible);

    let resumed = reserve_wave(&service, id, &checkout, true).await;
    assert_eq!(resumed.2["waveNumber"], wave);
    assert_eq!(resumed.2["completedInWave"][0]["id"], "item-1");
    assert_eq!(item_ids(&resumed.2), ["item-2"]);
    assert_eq!(
        complete_wave(
            &service,
            id,
            &resumed,
            &recovered,
            vec![],
            item_ids(&resumed.2)
        )
        .await,
        Action::Advance(Phase::Reviewing)
    );
    Box::pin(review_wave(
        &service,
        id,
        &checkout,
        &recovered,
        nucleus_core::Review::Approve,
    ))
    .await;

    let last = reserve_wave(&service, id, &checkout, true).await;
    assert_eq!(item_ids(&last.2), ["item-3"]);
    complete_wave(&service, id, &last, &recovered, vec![], item_ids(&last.2)).await;
    let row = service.task(id).await.unwrap();
    service.advance(&row, &host(RunState::Ended)).await.unwrap();
    let shard = service.batch_execution(id).await.unwrap().unwrap();
    assert_eq!(shard.phase, ShardPhase::PrPublishing);
    assert_eq!(shard.reviewed_head.as_ref(), Some(&recovered));
    let state = service.state.lock().await;
    let summary = serde_json::to_value(state.store.wave_summary(&shard).unwrap()).unwrap();
    assert_eq!(
        summary,
        json!({"done":2,"exceptions":[
            {"id":"item-2","state":"failed","reason":"Fixture is still invalid","attempts":2},
            {"id":"item-3","state":"failed","reason":"Fixture is still invalid","attempts":2}
        ]})
    );
    let items = state.store.batch_items(PARENT, 0).unwrap();
    assert!(items.iter().all(|item| !item.sweep_eligible));
}

#[tokio::test]
async fn batch_projections_include_shards_and_item_counts() {
    let (_home, service, _ids) = fixture(2, 1, 4, false).await;
    let authority = nucleus_core::Authority::Operator {
        actor: "fixture".into(),
    };
    let scope = crate::web::ControllerScope::default();
    let next = serde_json::to_value(
        crate::web::task_next_for(&service, PARENT, &scope, &authority)
            .await
            .unwrap(),
    )
    .unwrap();
    let detail = serde_json::to_value(
        crate::web::task_detail_for(&service, PARENT, &scope, Some(&authority))
            .await
            .unwrap(),
    )
    .unwrap();
    let listed = crate::web::task_list::list_for_service(&service, &scope, &authority)
        .await
        .unwrap();
    let listed = serde_json::to_value(listed).unwrap();
    assert_eq!(listed[0]["batch"]["totalItems"], 4);
    assert_eq!(listed[0]["batch"]["doneItems"], 0);
    assert_eq!(listed[0]["batch"]["shardStates"]["queued"], 2);
    for view in [&next, &detail] {
        assert_eq!(view["batch"]["shardCount"], 2);
        assert_eq!(view["batch"]["shardStates"]["queued"], 2);
        assert_eq!(view["batch"]["totalItems"], 4);
        assert_eq!(view["batch"]["pending"], 4);
        assert_eq!(view["batch"]["doneItems"], 0);
        assert_eq!(view["shards"].as_array().unwrap().len(), 2);
        assert_eq!(view["shards"][0]["shardIndex"], 0);
        assert_eq!(view["shards"][0]["itemCounts"]["pending"], 2);
    }
}

#[tokio::test]
async fn batch_projection_counts_states_from_stored_shards() {
    let (_home, service, ids) = fixture(8, 1, 8, false).await;
    let project = service.fixture();
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&project.checkout, REPOSITORY, &ids[0])
        .unwrap();
    checkout.allocate(&project.start).unwrap();

    let row = service.task(&ids[0]).await.unwrap();
    assert_eq!(
        Box::pin(service.advance(&row, &host(RunState::Gone)))
            .await
            .unwrap(),
        Action::Advance(Phase::Working)
    );
    let row = service.task(&ids[0]).await.unwrap();
    let observation = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(Forge::Absent),
        workspace: Observed::Known(checkout.observe().unwrap()),
    };
    let mut task = row.task.clone();
    task.reserve_grouped_launch(
        &observation,
        LaunchInputs {
            thread: "thread:active-shard".into(),
            started_at: now_ms(),
            input: "fixture".into(),
            scratch: None,
        },
        &[42; 32],
        None,
        "fixture".into(),
    )
    .unwrap();
    service
        .save(&row, task, &event("run_reserved"))
        .await
        .unwrap();

    {
        let mut state = service.state.lock().await;
        state.waits.insert(
            ids[1].clone(),
            crate::TaskWait {
                reason: Some(WaitReason::Capacity),
                since: tokio::time::Instant::now(),
                timed: false,
                detail: None,
            },
        );
        for (index, phase) in [
            (1, "queued"),
            (2, "queued"),
            (3, "pr_reviewing"),
            (4, "done"),
            (5, "cancelled"),
            (6, "blocked"),
            (7, "error"),
        ] {
            let mut shard = state
                .store
                .batch_shards(PARENT)
                .unwrap()
                .into_iter()
                .find(|shard| shard.index == index)
                .unwrap();
            shard.phase = phase.into();
            state.store.update_batch_shard(PARENT, &shard).unwrap();
        }
    }

    let next = serde_json::to_value(
        crate::web::task_next_for(
            &service,
            PARENT,
            &crate::web::ControllerScope::default(),
            &nucleus_core::Authority::Operator {
                actor: "fixture".into(),
            },
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        next["batch"]["shardStates"],
        json!({
            "running": 1,
            "waitingCapacity": 1,
            "queued": 1,
            "inReview": 1,
            "done": 2,
            "blockedOrError": 2,
        })
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "the real pass admits, launches and reads back in one test"
)]
#[tokio::test]
async fn batch_projection_reads_capacity_from_live_slot_accounting() {
    let (_home, service, ids) = fixture(3, 1, 3, false).await;
    {
        let mut state = service.state.lock().await;
        state.settings.dispatch = Some(DispatchSettings {
            total_slots: 8,
            heavy_slots: 8,
            project_default_slots: 1,
            ..DispatchSettings::default()
        });
    }
    let project = service.fixture();
    let worktrees = service.worktrees();
    let mut checkouts = Vec::new();
    for id in &ids {
        let checkout = worktrees
            .checkout(&project.checkout, REPOSITORY, id)
            .unwrap();
        checkout.allocate(&project.start).unwrap();
        checkouts.push(checkout);
    }
    // The real pass: admit and launch the first shard, filling the project slot.
    reserve_wave(&service, &ids[0], &checkouts[0], true).await;
    // The remaining shards no longer fit; the pass turns them away at the slot gate.
    for id in &ids[1..] {
        let row = service.task(id).await.unwrap();
        assert_eq!(
            Box::pin(service.advance(&row, &host(RunState::Gone)))
                .await
                .unwrap(),
            Action::Wait(WaitReason::Capacity)
        );
    }
    // The pass records no stored wait for the turned-away shards, so the
    // projection must read the live slot accounting instead.
    {
        let state = service.state.lock().await;
        for id in &ids[1..] {
            assert_eq!(
                state
                    .effective_wait(&state.store.row(id).unwrap().unwrap().task)
                    .unwrap(),
                None
            );
        }
    }
    let read_next = || async {
        serde_json::to_value(
            crate::web::task_next_for(
                &service,
                PARENT,
                &crate::web::ControllerScope::default(),
                &nucleus_core::Authority::Operator {
                    actor: "fixture".into(),
                },
            )
            .await
            .unwrap(),
        )
        .unwrap()
    };
    let next = read_next().await;
    assert_eq!(
        next["batch"]["shardStates"],
        json!({
            "running": 1,
            "waitingCapacity": 2,
            "queued": 0,
            "inReview": 0,
            "done": 0,
            "blockedOrError": 0,
        })
    );
    assert_eq!(next["shards"][1]["waitReason"], "capacity");
    assert_eq!(next["shards"][2]["waitReason"], "capacity");
    // Freeing one project slot admits the next shard without launching it.
    service
        .state
        .lock()
        .await
        .settings
        .dispatch
        .as_mut()
        .unwrap()
        .project_default_slots = 2;
    let row = service.task(&ids[1]).await.unwrap();
    assert_eq!(
        Box::pin(service.advance(&row, &host(RunState::Gone)))
            .await
            .unwrap(),
        Action::Advance(Phase::Working)
    );
    // The cap fills again while the admitted shard still has no run. A later
    // pass hits the slot gate and records the capacity observation, exactly
    // as the live scheduler stores it.
    service
        .state
        .lock()
        .await
        .settings
        .dispatch
        .as_mut()
        .unwrap()
        .project_default_slots = 1;
    {
        let mut state = service.state.lock().await;
        let row = state.store.row(&ids[1]).unwrap().unwrap();
        state
            .observe_wait_detail(
                &row.task,
                Some(WaitReason::Capacity),
                Some(crate::WaitDetail::SlotCap(
                    "Waiting for a project slot (1/1)".into(),
                )),
            )
            .unwrap();
    }
    let row = service.task(&ids[2]).await.unwrap();
    assert_eq!(
        Box::pin(service.advance(&row, &host(RunState::Gone)))
            .await
            .unwrap(),
        Action::Wait(WaitReason::Capacity)
    );
    // The recorded wait and the live slot accounting disagree: the shard
    // between launches must still read as starting.
    {
        let state = service.state.lock().await;
        for (id, expected) in [(&ids[1], Some(WaitReason::Capacity)), (&ids[2], None)] {
            assert_eq!(
                state
                    .effective_wait(&state.store.row(id).unwrap().unwrap().task)
                    .unwrap(),
                expected
            );
        }
    }
    let next = read_next().await;
    assert_eq!(
        next["batch"]["shardStates"],
        json!({
            "running": 2,
            "waitingCapacity": 1,
            "queued": 0,
            "inReview": 0,
            "done": 0,
            "blockedOrError": 0,
        })
    );
    assert_eq!(next["shards"][1]["waitReason"], "starting");
    assert_eq!(next["shards"][2]["waitReason"], "capacity");
}

#[tokio::test]
async fn shard_selection_reports_ambiguity_and_invalid_indices() {
    let (_home, service, ids) = fixture(2, 1, 2, false).await;
    let head = service.fixture().start;
    for id in &ids {
        let row = service.task(id).await.unwrap();
        let mut task = row.task.clone();
        assert!(
            task.ask_batch_exceptions(head.clone(), "Needs guidance".into())
                .is_some()
        );
        service
            .save(&row, task, &event("fixture_question"))
            .await
            .unwrap();
    }
    let authority = nucleus_core::Authority::Operator {
        actor: "fixture".into(),
    };
    let command = nucleus_core::Command::Answer(nucleus_core::Answer::Work("Continue".into()));
    let scope = crate::web::ControllerScope::default();
    let error = service
        .batch_command(PARENT, None, &authority, command.clone(), None, &scope)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("0, 1") && error.contains("--shard"));
    let error = service
        .batch_command(PARENT, Some(2), &authority, command, None, &scope)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("invalid shard index"));
}

#[tokio::test]
async fn parent_transcript_aggregates_shard_role_cards() {
    let (_home, service, ids) = fixture(2, 1, 2, false).await;
    let project = service.fixture();
    for id in &ids {
        let work = service.worktrees();
        let checkout = work.checkout(&project.checkout, REPOSITORY, id).unwrap();
        checkout.allocate(&project.start).unwrap();
        reserve_wave(&service, id, &checkout, true).await;
    }
    let scope = crate::web::ControllerScope::default();
    let detail = serde_json::to_value(
        crate::web::task_detail_for(&service, PARENT, &scope, None)
            .await
            .unwrap(),
    )
    .unwrap();
    let cards = detail["lifecycle"]["transcript"]["cards"]
        .as_array()
        .unwrap();
    assert_eq!(cards.len(), 2);
    assert_eq!(cards[0]["batchLabel"], "Shard 0 · Wave 1");
    assert_eq!(cards[1]["batchLabel"], "Shard 1 · Wave 1");
    assert_ne!(cards[0]["instance"], cards[1]["instance"]);
    assert_eq!(
        cards[0]["active"], true,
        "a sent, unreported shard run is active"
    );
    assert_eq!(
        cards[1]["active"], true,
        "a sent, unreported shard run is active"
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise both authenticated transports over the same shard states"
)]
async fn http_and_mcp_route_shard_commands_using_parent_reference() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let (_home, service, ids) = fixture(2, 1, 2, false).await;
    let start = service.fixture().start;
    let row = service.task(&ids[0]).await.unwrap();
    let mut task = row.task.clone();
    assert!(
        task.ask_batch_exceptions(start.clone(), "Needs guidance".into())
            .is_some()
    );
    service
        .save(&row, task, &event("fixture_question"))
        .await
        .unwrap();
    let (number, token) = {
        let state = service.state.lock().await;
        (
            state.store.row(PARENT).unwrap().unwrap().number.unwrap(),
            state.store.create_mcp_token("fixture", 1).unwrap().token,
        )
    };
    let service = std::sync::Arc::new(service);
    let key = [7_u8; 32];
    let api = crate::web::router(
        std::sync::Arc::clone(&service),
        [crate::web::Controller {
            credential: key,
            authority: nucleus_core::Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let reference = format!("{REPOSITORY}#{number}");
    let post = |path: String, body: serde_json::Value| {
        api.clone().oneshot(
            Request::post(path)
                .header("host", "127.0.0.1:9")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", hex::encode(key)))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    };
    let answer = json!({"answer":{"work":"Continue"}});
    let response = post(format!("/v1/tasks/{PARENT}/commands"), answer)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        service
            .task(&ids[0])
            .await
            .unwrap()
            .task
            .question()
            .is_none()
    );
    let response = post(
        format!("/v1/tasks/{PARENT}/commands?shard=1"),
        json!({"move":"working"}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = post(
        format!("/v1/tasks/{PARENT}/commands"),
        json!({"move":"working", "shard":99}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    {
        let mut state = service.state.lock().await;
        state.set_wait(&ids[1], Some(WaitReason::WorkspaceBlocked));
    }
    let version = service.task(PARENT).await.unwrap().version;
    let response = post(
        format!("/v1/tasks/{PARENT}/commands"),
        json!({"recheck":version}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let row = service.task(&ids[0]).await.unwrap();
    let mut task = row.task.clone();
    assert!(
        task.ask_batch_exceptions(start, "Needs guidance again".into())
            .is_some()
    );
    service
        .save(&row, task, &event("fixture_question"))
        .await
        .unwrap();
    let mcp = |name: &str, arguments: serde_json::Value| {
        let payload = json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":name,"arguments":arguments}});
        api.clone().oneshot(
            Request::post("/mcp")
                .header("host", "127.0.0.1:9")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
    };
    let response = mcp(
        "task_answer",
        json!({"task":reference, "shard":0, "kind":"work", "text":"Continue"}),
    )
    .await
    .unwrap();
    let result: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(result["result"]["isError"], false, "{result}");
    let response = mcp(
        "task_move",
        json!({"task":PARENT, "shard":1, "phase":"working"}),
    )
    .await
    .unwrap();
    let result: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(result["result"]["isError"], false, "{result}");
    let version = service.task(PARENT).await.unwrap().version;
    let response = mcp(
        "task_recheck",
        json!({"task":PARENT, "shard":1, "version":version}),
    )
    .await
    .unwrap();
    let result: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(result["result"]["isError"], false, "{result}");
}

#[tokio::test]
async fn recheck_requires_one_eligible_shard_and_parent_version() {
    let (_home, service, ids) = fixture(2, 1, 2, false).await;
    let scope = crate::web::ControllerScope::default();
    let authority = nucleus_core::Authority::Operator {
        actor: "fixture".into(),
    };
    let version = service.task(PARENT).await.unwrap().version;
    assert!(matches!(
        service
            .batch_recheck(PARENT, None, version, &authority, None, &scope)
            .await,
        Err(ServiceError::RecheckUnavailable)
    ));
    {
        let mut state = service.state.lock().await;
        for id in &ids {
            state.set_wait(id, Some(WaitReason::WorkspaceBlocked));
        }
    }
    let error = service
        .batch_recheck(PARENT, None, version, &authority, None, &scope)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("0, 1") && error.contains("--shard"));
    assert!(
        service
            .batch_recheck(PARENT, Some(1), version, &authority, None, &scope)
            .await
            .is_ok()
    );
    assert!(matches!(
        service
            .batch_recheck(PARENT, Some(1), version + 1, &authority, None, &scope)
            .await,
        Err(ServiceError::RecheckUnavailable)
    ));
    assert!(matches!(
        service
            .batch_recheck(&ids[1], None, version, &authority, None, &scope)
            .await,
        Err(ServiceError::Missing)
    ));
}

#[tokio::test]
async fn shard_move_requires_parent_and_rejects_ambiguous_omission() {
    let (_home, service, ids) = fixture(2, 1, 2, false).await;
    let scope = crate::web::ControllerScope::default();
    let authority = nucleus_core::Authority::Operator {
        actor: "fixture".into(),
    };
    let command = nucleus_core::Command::Move(Phase::Working);
    let error = service
        .batch_command(PARENT, None, &authority, command.clone(), None, &scope)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("0, 1") && error.contains("--shard"));
    assert!(matches!(
        service
            .batch_command(&ids[0], None, &authority, command.clone(), None, &scope)
            .await,
        Err(ServiceError::Missing)
    ));
    service
        .batch_command(PARENT, Some(1), &authority, command, None, &scope)
        .await
        .unwrap();
    assert_eq!(
        service.task(&ids[0]).await.unwrap().task.phase(),
        Phase::Queued
    );
    assert_eq!(
        service.task(&ids[1]).await.unwrap().task.phase(),
        Phase::Working
    );
}

#[tokio::test]
async fn older_role_card_does_not_invent_a_wave() {
    let (_home, service, ids) = fixture(1, 1, 1, false).await;
    let row = service.task(&ids[0]).await.unwrap();
    let mut audit = event("legacy_role");
    audit.detail = json!({"presentation":[{"kind":"run_started", "instance":"legacy", "role":"worker", "purpose":"Work", "reviewHead":null, "thread":null, "provider":null, "model":null, "startedAtMs":1, "round":null}]}).to_string();
    {
        let mut state = service.state.lock().await;
        crate::tests::save_row(&mut state.store, &row, &row.task, &audit).unwrap();
    }
    let detail = crate::web::task_detail_for(
        &service,
        PARENT,
        &crate::web::ControllerScope::default(),
        None,
    )
    .await
    .unwrap();
    let detail = serde_json::to_value(detail).unwrap();
    assert_eq!(
        detail["lifecycle"]["transcript"]["cards"][0]["batchLabel"], "Shard 0",
        "{detail}"
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise two shards across the real T3 loopback wire and quiet gate"
)]
async fn shard_launches_bind_per_shard_parent_threads_and_run_on_real_t3_wire() {
    use std::sync::{Arc, Mutex};

    let (_home, mut service, ids) = fixture(2, 1, 2, false).await;
    let project = service.fixture();
    let root = project.checkout.clone();
    let recorded_parents = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let recorded_delegations = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let runs = Arc::new(Mutex::new(crate::profiles::tests::NativeRuns::default()));
    let (host, server) = crate::tests::native_fixture_with_traffic(
        {
            let root = root.clone();
            let runs = Arc::clone(&runs);
            let recorded_parents = Arc::clone(&recorded_parents);
            let recorded_delegations = Arc::clone(&recorded_delegations);
            move |request| {
                let payload = &request["payload"];
                if request["tag"] == "orchestration.launchThread"
                    && payload["modelSelection"]["instanceId"] == "fixture-acp"
                {
                    recorded_parents.lock().unwrap().push(payload.clone());
                }
                if request["tag"] == "orchestration.dispatchCommand"
                    && payload["type"] == "delegated_task.request"
                {
                    assert!(
                        payload.get("workspaceStrategy").is_none(),
                        "delegated_task.request must inherit the per-shard parent checkout instead of sending workspaceStrategy: {payload}"
                    );
                    recorded_delegations.lock().unwrap().push(payload.clone());
                }
                crate::profiles::tests::native_response(request, &root, &mut runs.lock().unwrap())
            }
        },
        None,
    )
    .await;
    service.host = host;
    service.state.lock().await.settings.profiles = Some(Arc::new(
        serde_json::from_value(json!({
            "profiles": [
                {"name":"Worker","selection":{"id":"worker","provider":"codex","model":"first","capability":"mechanical"}}
            ]
        }))
        .unwrap(),
    ));
    crate::profiles::tests::publish_parent_shell(&service).await;

    for (index, id) in ids.iter().enumerate() {
        let mut action = None;
        for _ in 0..8 {
            let row = service.task(id).await.unwrap();
            let step = Box::pin(service.advance_due_task(&row, &service.host.fixture_pass()))
                .await
                .unwrap();
            crate::profiles::tests::publish_parent_shell(&service).await;
            if step == Action::Wait(WaitReason::Running) {
                action = Some(step);
                break;
            }
        }
        assert_eq!(
            action,
            Some(Action::Wait(WaitReason::Running)),
            "shard {index} should reach Running on the real T3 wire"
        );
    }

    let parents = recorded_parents.lock().unwrap().clone();
    assert_eq!(parents.len(), 2, "each shard owns its own T3 parent thread");
    let delegations = recorded_delegations.lock().unwrap().clone();
    assert_eq!(delegations.len(), 2);

    for (index, id) in ids.iter().enumerate() {
        let checkout = nucleus_work::checkout_path(service.storage.work().path(), REPOSITORY, id);
        let expected_parent = nucleus_hosts::parent_thread(&checkout);
        let expected_branch = format!("ns-{PARENT}-s{index}");
        let parent = parents
            .iter()
            .find(|payload| payload["threadId"] == expected_parent)
            .unwrap_or_else(|| panic!("missing parent thread for shard {index}: {parents:?}"));
        assert_eq!(
            parent["title"],
            format!("nucleus-fixture#1 · Shard {index} · Update the fixture")
        );
        assert_eq!(
            parent["workspaceStrategy"],
            json!({
                "type": "existing_worktree",
                "worktreePath": checkout.to_string_lossy(),
                "branch": expected_branch,
            })
        );
        assert!(
            delegations
                .iter()
                .any(|payload| payload["parentThreadId"] == expected_parent),
            "shard {index} must delegate under its own parent thread {expected_parent}"
        );
        let row = service.task(id).await.unwrap();
        let child_thread = row.task.run().unwrap().launch().thread.clone();
        let binding = nucleus_hosts::Binding {
            project_id: "local-fixture".into(),
            worktree_path: checkout.to_string_lossy().into_owned(),
            branch: expected_branch.clone(),
            unprepared: None,
        };
        service.host.fixture_project_shell(
            &json!({
                "snapshotSequence": 20 + index as u64,
                "projects": [{"id": "local-fixture", "workspaceRoot": root}],
                "threads": [{
                    "id": child_thread,
                    "projectId": "local-fixture",
                    "worktreePath": checkout.to_string_lossy(),
                    "branch": expected_branch,
                    "status": "completed",
                    "activeRunId": null,
                    "latestRunId": "native-run",
                    "pendingRuntimeRequest": null,
                    "pendingBackgroundTasks": []
                }]
            }),
            "fixture-acp",
        );
        assert_eq!(service.host.require_idle_roles(&binding, &row.task), Ok(()));
    }
    server.abort();
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "trace a stalled preparing shard through attention surfacing, interrupt and relaunch"
)]
async fn stalled_preparing_shard_surfaces_attention_and_recovers() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    let (_home, mut service, ids) = fixture(1, 1, 1, false).await;
    let id = ids[0].clone();
    let project = service.fixture();
    let root = project.checkout.clone();
    let first_thread = Arc::new(Mutex::new(Option::<String>::None));
    let interrupted = Arc::new(AtomicBool::new(false));
    let runs = Arc::new(Mutex::new(crate::profiles::tests::NativeRuns::default()));
    let (host, server) = crate::tests::native_fixture_with_traffic(
        {
            let root = root.clone();
            let runs = Arc::clone(&runs);
            let first_thread = Arc::clone(&first_thread);
            let interrupted = Arc::clone(&interrupted);
            move |request| {
                let payload = &request["payload"];
                if request["tag"] == "orchestration.dispatchCommand"
                    && payload["type"] == "delegated_task.request"
                {
                    let instance = payload["commandId"].as_str().unwrap();
                    let mut first = first_thread.lock().unwrap();
                    if first.is_none() {
                        *first = Some(format!("thread:delegated-task:{instance}"));
                    }
                }
                if request["tag"] == "orchestration.dispatchCommand"
                    && payload["type"] == "run.interrupt"
                {
                    interrupted.store(true, Ordering::SeqCst);
                    return json!({
                        "_tag": "Exit",
                        "requestId": request["id"],
                        "exit": {"_tag": "Success", "value": {"sequence": 9}}
                    });
                }
                let mut reply = crate::profiles::tests::native_response(
                    request,
                    &root,
                    &mut runs.lock().unwrap(),
                );
                if request["tag"] == "orchestration.subscribeThread"
                    && first_thread.lock().unwrap().as_deref() == payload["threadId"].as_str()
                {
                    let status = if interrupted.load(Ordering::SeqCst) {
                        "interrupted"
                    } else {
                        "preparing"
                    };
                    reply["values"][0]["projection"]["runs"][0]["status"] = json!(status);
                }
                reply
            }
        },
        None,
    )
    .await;
    service.host = host;
    service.state.lock().await.settings.profiles = Some(Arc::new(
        serde_json::from_value(json!({
            "profiles": [
                {"name":"Worker","selection":{"id":"worker","provider":"codex","model":"first","capability":"mechanical"}}
            ]
        }))
        .unwrap(),
    ));
    crate::profiles::tests::publish_parent_shell(&service).await;

    // Advance until run-1 is sent and observed as Starting (preparing within bound).
    for _ in 0..8 {
        let row = service.task(&id).await.unwrap();
        let step = Box::pin(service.advance_due_task(&row, &service.host.fixture_pass()))
            .await
            .unwrap();
        crate::profiles::tests::publish_parent_shell(&service).await;
        if step == Action::Wait(WaitReason::Starting)
            && service
                .task(&id)
                .await
                .unwrap()
                .task
                .run()
                .and_then(nucleus_core::Run::last_send_at_ms)
                .is_some()
        {
            break;
        }
    }
    let sent_row = service.task(&id).await.unwrap();
    let first_instance = sent_row.task.run().unwrap().launch().instance.clone();
    let first_thread_id = sent_row.task.run().unwrap().launch().thread.clone();

    // Backdate last_send_at_ms past PREPARING_STALL_MS so the run is stalled in preparing.
    let stale_send = now_ms().saturating_sub(nucleus_hosts::PREPARING_STALL_MS + 1_000);
    {
        let mut raw = serde_json::to_value(&sent_row.task).unwrap();
        raw["run"]["last_send_at_ms"] = json!(stale_send);
        let aged: Task = serde_json::from_value(raw).unwrap();
        service
            .save(&sent_row, aged, &event("fixture_age_send"))
            .await
            .unwrap();
    }

    // Pass 1: engine detects PreparingStalled, revokes run-1, sends run.interrupt, and surfaces Attention.
    let row = service.task(&id).await.unwrap();
    let result = Box::pin(service.advance_due_task(&row, &service.host.fixture_pass())).await;
    assert_eq!(
        result.as_ref().unwrap(),
        &Action::Wait(WaitReason::PreparingStalled)
    );
    service
        .schedule_result(&row, &result, crate::schedule::Priority::Refresh)
        .await
        .unwrap();
    assert!(interrupted.load(Ordering::SeqCst));

    let next = crate::web::task_next_for(
        &service,
        PARENT,
        &crate::web::ControllerScope::default(),
        &nucleus_core::Authority::Operator {
            actor: "fixture".into(),
        },
    )
    .await
    .unwrap();
    let next = serde_json::to_value(next).unwrap();
    assert_eq!(next["attention"], "attention", "{next}");
    assert_eq!(next["wait"], "preparing_stalled", "{next}");
    assert_eq!(next["stateLabel"], "Stalled while preparing", "{next}");
    assert_eq!(
        next["shards"][0]["waitReason"], "preparing_stalled",
        "{next}"
    );

    // The revoked shard run stays bound and its card unended, but it is not active.
    let detail = serde_json::to_value(
        crate::web::task_detail_for(
            &service,
            PARENT,
            &crate::web::ControllerScope::default(),
            None,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let shard_cards: Vec<_> = detail["lifecycle"]["transcript"]["cards"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|card| {
            card["batchLabel"]
                .as_str()
                .is_some_and(|label| label.starts_with("Shard 0"))
        })
        .collect();
    assert_eq!(shard_cards.len(), 1, "{detail}");
    assert!(
        shard_cards[0]["active"].is_null(),
        "a revoked shard run must not read as active: {}",
        shard_cards[0]
    );

    // Publish the interrupted shell row so T3 confirms quiescence for run-1.
    let checkout = nucleus_work::checkout_path(service.storage.work().path(), REPOSITORY, &id);
    let parent_id = nucleus_hosts::parent_thread(&checkout);
    service.host.fixture_project_shell(
        &json!({
            "snapshotSequence": 10,
            "projects": [{"id": "local-fixture", "workspaceRoot": root}],
            "threads": [
                {
                    "id": parent_id,
                    "projectId": "local-fixture",
                    "worktreePath": checkout.to_string_lossy(),
                    "branch": format!("ns-{PARENT}-s0"),
                    "providerInstanceId": "fixture-acp",
                    "modelSelection": {"instanceId": "fixture-acp", "model": "nucleus"},
                    "status": "running",
                    "activeRunId": "parent-run",
                    "latestRunId": "parent-run",
                    "pendingRuntimeRequest": null,
                    "pendingBackgroundTasks": []
                },
                {
                    "id": first_thread_id,
                    "projectId": "local-fixture",
                    "worktreePath": checkout.to_string_lossy(),
                    "branch": format!("ns-{PARENT}-s0"),
                    "status": "interrupted",
                    "activeRunId": null,
                    "latestRunId": "native-run",
                    "pendingRuntimeRequest": null,
                    "pendingBackgroundTasks": []
                }
            ]
        }),
        "fixture-acp",
    );

    // Subsequent passes settle the interrupted run, rotate to a fresh thread, and launch run-2 to Running.
    let mut recovered = false;
    for _ in 0..8 {
        let row = service.task(&id).await.unwrap();
        let step = Box::pin(service.advance_due_task(&row, &service.host.fixture_pass()))
            .await
            .unwrap();
        if step == Action::Wait(WaitReason::Running) {
            recovered = true;
            break;
        }
    }
    assert!(
        recovered,
        "stalled preparing shard should recover and reach Running"
    );
    let final_row = service.task(&id).await.unwrap();
    let second_run = final_row.task.run().unwrap();
    assert_ne!(second_run.launch().instance, first_instance);
    assert_ne!(second_run.launch().thread, first_thread_id);
    assert_eq!(final_row.task.attempts(), 1);
    server.abort();
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise three consecutive preparing stalls to verify the retry question bound"
)]
async fn repeated_preparing_stalls_stop_at_attempt_bound_and_ask_retry() {
    use std::{
        collections::BTreeSet,
        sync::{Arc, Mutex},
    };

    let (_home, mut service, ids) = fixture(1, 1, 1, false).await;
    let id = ids[0].clone();
    let project = service.fixture();
    let root = project.checkout.clone();
    let interrupted = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let runs = Arc::new(Mutex::new(crate::profiles::tests::NativeRuns::default()));
    let (host, server) = crate::tests::native_fixture_with_traffic(
        {
            let root = root.clone();
            let runs = Arc::clone(&runs);
            let interrupted = Arc::clone(&interrupted);
            move |request| {
                let payload = &request["payload"];
                if request["tag"] == "orchestration.dispatchCommand"
                    && payload["type"] == "run.interrupt"
                {
                    let thread = payload["threadId"].as_str().unwrap().to_owned();
                    interrupted.lock().unwrap().insert(thread);
                    return json!({
                        "_tag": "Exit",
                        "requestId": request["id"],
                        "exit": {"_tag": "Success", "value": {"sequence": 9}}
                    });
                }
                let mut reply = crate::profiles::tests::native_response(
                    request,
                    &root,
                    &mut runs.lock().unwrap(),
                );
                if request["tag"] == "orchestration.subscribeThread"
                    && let Some(thread) = payload["threadId"].as_str()
                    && thread.starts_with("thread:delegated-task:")
                    && let Some(run) = reply.pointer_mut("/values/0/projection/runs/0")
                {
                    let status = if interrupted.lock().unwrap().contains(thread) {
                        "interrupted"
                    } else {
                        "preparing"
                    };
                    run["status"] = json!(status);
                }
                reply
            }
        },
        None,
    )
    .await;
    service.host = host;
    service.state.lock().await.settings.profiles = Some(Arc::new(
        serde_json::from_value(json!({
            "profiles": [
                {"name":"Worker","selection":{"id":"worker","provider":"codex","model":"first","capability":"mechanical"}}
            ]
        }))
        .unwrap(),
    ));
    crate::profiles::tests::publish_parent_shell(&service).await;

    let checkout = nucleus_work::checkout_path(service.storage.work().path(), REPOSITORY, &id);
    let parent_id = nucleus_hosts::parent_thread(&checkout);
    let mut sequence = 10_u64;

    for cycle in 1..=3 {
        // Advance until the fresh attempt is sent and observed as Starting.
        for _ in 0..8 {
            let row = service.task(&id).await.unwrap();
            let step = Box::pin(service.advance_due_task(&row, &service.host.fixture_pass()))
                .await
                .unwrap();
            crate::profiles::tests::publish_parent_shell(&service).await;
            if step == Action::Wait(WaitReason::Starting)
                && service
                    .task(&id)
                    .await
                    .unwrap()
                    .task
                    .run()
                    .and_then(nucleus_core::Run::last_send_at_ms)
                    .is_some()
            {
                break;
            }
        }
        let sent_row = service.task(&id).await.unwrap();
        let thread_id = sent_row.task.run().unwrap().launch().thread.clone();
        let stale_send = now_ms().saturating_sub(nucleus_hosts::PREPARING_STALL_MS + 1_000);
        {
            let mut raw = serde_json::to_value(&sent_row.task).unwrap();
            raw["run"]["last_send_at_ms"] = json!(stale_send);
            let aged: Task = serde_json::from_value(raw).unwrap();
            service
                .save(&sent_row, aged, &event("fixture_age_send"))
                .await
                .unwrap();
        }

        // Stall detection revokes and interrupts the run.
        let row = service.task(&id).await.unwrap();
        let step = Box::pin(service.advance_due_task(&row, &service.host.fixture_pass()))
            .await
            .unwrap();
        assert_eq!(step, Action::Wait(WaitReason::PreparingStalled));

        // Publish the interrupted shell row so T3 confirms quiescence.
        sequence += 1;
        service.host.fixture_project_shell(
            &json!({
                "snapshotSequence": sequence,
                "projects": [{"id": "local-fixture", "workspaceRoot": root}],
                "threads": [
                    {
                        "id": parent_id,
                        "projectId": "local-fixture",
                        "worktreePath": checkout.to_string_lossy(),
                        "branch": format!("ns-{PARENT}-s0"),
                        "providerInstanceId": "fixture-acp",
                        "modelSelection": {"instanceId": "fixture-acp", "model": "nucleus"},
                        "status": "running",
                        "activeRunId": "parent-run",
                        "latestRunId": "parent-run",
                        "pendingRuntimeRequest": null,
                        "pendingBackgroundTasks": []
                    },
                    {
                        "id": thread_id,
                        "projectId": "local-fixture",
                        "worktreePath": checkout.to_string_lossy(),
                        "branch": format!("ns-{PARENT}-s0"),
                        "status": "interrupted",
                        "activeRunId": null,
                        "latestRunId": "native-run",
                        "pendingRuntimeRequest": null,
                        "pendingBackgroundTasks": []
                    }
                ]
            }),
            "fixture-acp",
        );

        let row = service.task(&id).await.unwrap();
        let settled = Box::pin(service.advance_due_task(&row, &service.host.fixture_pass()))
            .await
            .unwrap();
        if cycle < 3 {
            assert_eq!(settled, Action::Relaunch(Role::Worker));
            assert_eq!(service.task(&id).await.unwrap().task.attempts(), cycle);
        } else {
            assert_eq!(
                settled,
                Action::Ask(nucleus_core::Question::Retry { role: Role::Worker })
            );
        }
    }

    let final_row = service.task(&id).await.unwrap();
    assert_eq!(final_row.task.attempts(), 3);
    assert!(final_row.task.run().is_none());
    assert_eq!(
        final_row.task.question(),
        Some(&nucleus_core::Question::Retry { role: Role::Worker })
    );

    // Another pass must not relaunch a 4th run; it waits on the open Retry question.
    let next_step = Box::pin(service.advance_due_task(&final_row, &service.host.fixture_pass()))
        .await
        .unwrap();
    assert_eq!(next_step, Action::Wait(WaitReason::Question));
    assert!(service.task(&id).await.unwrap().task.run().is_none());

    let next = crate::web::task_next_for(
        &service,
        PARENT,
        &crate::web::ControllerScope::default(),
        &nucleus_core::Authority::Operator {
            actor: "fixture".into(),
        },
    )
    .await
    .unwrap();
    let next = serde_json::to_value(next).unwrap();
    assert_eq!(next["attention"], "attention", "{next}");
    assert_eq!(next["shards"][0]["waitReason"], "question", "{next}");
    assert_eq!(
        next["shards"][0]["question"]["retry"]["role"], "worker",
        "{next}"
    );
    server.abort();
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "settle one item in wave 1, then verify three consecutive preparing stalls still hit the retry bound"
)]
async fn repeated_preparing_stalls_on_partly_settled_wave_hit_attempt_bound() {
    use std::{
        collections::BTreeSet,
        sync::{Arc, Mutex},
    };

    let (_home, mut service, ids) = fixture(1, 2, 2, false).await;
    let id = ids[0].clone();
    let project = service.fixture();
    let work = service.worktrees();
    let checkout = work.checkout(&project.checkout, REPOSITORY, &id).unwrap();
    checkout.allocate(&project.start).unwrap();

    // Settle item-0 in wave 1 via a checkpoint trailer while leaving item-1 leased.
    let (_first, _, page) = reserve_wave(&service, &id, &checkout, true).await;
    let leased_ids = item_ids(&page);
    assert_eq!(leased_ids, ["item-0", "item-1"]);
    let trailer = serde_json::json!({
        "task": PARENT,
        "shard": 0,
        "wave": 1,
        "done": ["item-0"],
        "skipped": [],
        "failed": [],
    });
    std::fs::write(checkout.path().join("item-0.txt"), "done\n").unwrap();
    git(checkout.path(), &["add", "item-0.txt"]);
    git(
        checkout.path(),
        &[
            "commit",
            "-m",
            &format!("Partial wave 1\n\nNucleus-Wave-Checkpoint: {trailer}"),
        ],
    );
    let partial_row = service.task(&id).await.unwrap();
    let mut revoked = partial_row.task.clone();
    revoked.revoke_run();
    let revoked_row = service
        .save(&partial_row, revoked, &event("fixture_partial_stop"))
        .await
        .unwrap();
    let partial_obs = Observation {
        host: Observed::Known(Host::Current {
            instance: revoked_row.task.run().unwrap().launch().instance.clone(),
            state: RunState::Ended,
        }),
        forge: Observed::Known(Forge::Absent),
        workspace: Observed::Unknown,
    };
    let shard = service.batch_execution(&id).await.unwrap().unwrap();
    assert_eq!(
        service
            .settle_batch_wave(
                &revoked_row,
                &shard,
                &checkout,
                partial_obs,
                RunState::Ended
            )
            .await
            .unwrap(),
        Action::Advance(Phase::Working)
    );
    {
        let state = service.state.lock().await;
        let items = state.store.batch_items(PARENT, 0).unwrap();
        assert_eq!(
            items
                .iter()
                .map(|item| item.state.as_str())
                .collect::<Vec<_>>(),
            ["done", "leased"]
        );
    }

    let checkout_path = checkout.path().to_path_buf();
    drop(checkout);
    drop(work);

    // Now wire a real loopback T3 where every replacement worker stays in `preparing`.
    let root = project.checkout.clone();
    let interrupted = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let runs = Arc::new(Mutex::new(crate::profiles::tests::NativeRuns::default()));
    let (host, server) = crate::tests::native_fixture_with_traffic(
        {
            let root = root.clone();
            let runs = Arc::clone(&runs);
            let interrupted = Arc::clone(&interrupted);
            move |request| {
                let payload = &request["payload"];
                if request["tag"] == "orchestration.dispatchCommand"
                    && payload["type"] == "run.interrupt"
                {
                    let thread = payload["threadId"].as_str().unwrap().to_owned();
                    interrupted.lock().unwrap().insert(thread);
                    return json!({
                        "_tag": "Exit",
                        "requestId": request["id"],
                        "exit": {"_tag": "Success", "value": {"sequence": 9}}
                    });
                }
                let mut reply = crate::profiles::tests::native_response(
                    request,
                    &root,
                    &mut runs.lock().unwrap(),
                );
                if request["tag"] == "orchestration.subscribeThread"
                    && let Some(thread) = payload["threadId"].as_str()
                    && thread.starts_with("thread:delegated-task:")
                    && let Some(run) = reply.pointer_mut("/values/0/projection/runs/0")
                {
                    let status = if interrupted.lock().unwrap().contains(thread) {
                        "interrupted"
                    } else {
                        "preparing"
                    };
                    run["status"] = json!(status);
                }
                reply
            }
        },
        None,
    )
    .await;
    service.host = host;
    service.state.lock().await.settings.profiles = Some(Arc::new(
        serde_json::from_value(json!({
            "profiles": [
                {"name":"Worker","selection":{"id":"worker","provider":"codex","model":"first","capability":"mechanical"}}
            ]
        }))
        .unwrap(),
    ));
    crate::profiles::tests::publish_parent_shell(&service).await;

    let parent_id = nucleus_hosts::parent_thread(&checkout_path);
    let mut sequence = 10_u64;

    for cycle in 1..=3 {
        for _ in 0..8 {
            let row = service.task(&id).await.unwrap();
            let step = Box::pin(service.advance_due_task(&row, &service.host.fixture_pass()))
                .await
                .unwrap();
            crate::profiles::tests::publish_parent_shell(&service).await;
            if step == Action::Wait(WaitReason::Starting)
                && service
                    .task(&id)
                    .await
                    .unwrap()
                    .task
                    .run()
                    .and_then(nucleus_core::Run::last_send_at_ms)
                    .is_some()
            {
                break;
            }
        }
        let sent_row = service.task(&id).await.unwrap();
        let thread_id = sent_row.task.run().unwrap().launch().thread.clone();
        let stale_send = now_ms().saturating_sub(nucleus_hosts::PREPARING_STALL_MS + 1_000);
        {
            let mut raw = serde_json::to_value(&sent_row.task).unwrap();
            raw["run"]["last_send_at_ms"] = json!(stale_send);
            let aged: Task = serde_json::from_value(raw).unwrap();
            service
                .save(&sent_row, aged, &event("fixture_age_send"))
                .await
                .unwrap();
        }

        let row = service.task(&id).await.unwrap();
        let step = Box::pin(service.advance_due_task(&row, &service.host.fixture_pass()))
            .await
            .unwrap();
        assert_eq!(step, Action::Wait(WaitReason::PreparingStalled));

        sequence += 1;
        service.host.fixture_project_shell(
            &json!({
                "snapshotSequence": sequence,
                "projects": [{"id": "local-fixture", "workspaceRoot": root}],
                "threads": [
                    {
                        "id": parent_id,
                        "projectId": "local-fixture",
                        "worktreePath": checkout_path.to_string_lossy(),
                        "branch": format!("ns-{PARENT}-s0"),
                        "providerInstanceId": "fixture-acp",
                        "modelSelection": {"instanceId": "fixture-acp", "model": "nucleus"},
                        "status": "running",
                        "activeRunId": "parent-run",
                        "latestRunId": "parent-run",
                        "pendingRuntimeRequest": null,
                        "pendingBackgroundTasks": []
                    },
                    {
                        "id": thread_id,
                        "projectId": "local-fixture",
                        "worktreePath": checkout_path.to_string_lossy(),
                        "branch": format!("ns-{PARENT}-s0"),
                        "status": "interrupted",
                        "activeRunId": null,
                        "latestRunId": "native-run",
                        "pendingRuntimeRequest": null,
                        "pendingBackgroundTasks": []
                    }
                ]
            }),
            "fixture-acp",
        );

        let row = service.task(&id).await.unwrap();
        let settled = Box::pin(service.advance_due_task(&row, &service.host.fixture_pass()))
            .await
            .unwrap();
        if cycle < 3 {
            assert_eq!(settled, Action::Relaunch(Role::Worker));
            assert_eq!(service.task(&id).await.unwrap().task.attempts(), cycle);
        } else {
            assert_eq!(
                settled,
                Action::Ask(nucleus_core::Question::Retry { role: Role::Worker })
            );
        }
    }

    let final_row = service.task(&id).await.unwrap();
    assert_eq!(final_row.task.attempts(), 3);
    assert!(final_row.task.run().is_none());
    assert_eq!(
        final_row.task.question(),
        Some(&nucleus_core::Question::Retry { role: Role::Worker })
    );
    let next_step = Box::pin(service.advance_due_task(&final_row, &service.host.fixture_pass()))
        .await
        .unwrap();
    assert_eq!(next_step, Action::Wait(WaitReason::Question));
    {
        let state = service.state.lock().await;
        let items = state.store.batch_items(PARENT, 0).unwrap();
        assert_eq!(
            items
                .iter()
                .map(|item| item.state.as_str())
                .collect::<Vec<_>>(),
            ["done", "leased"]
        );
    }
    server.abort();
}

async fn settle_batch_passes(service: &Service) {
    for _ in 0..32 {
        if service.state.lock().await.schedule.next() > tokio::time::Instant::now() {
            break;
        }
        let outcomes = service.pass().await.unwrap();
        crate::profiles::tests::publish_parent_shell(service).await;
        let now = tokio::time::Instant::now();
        let mut state = service.state.lock().await;
        for outcome in &outcomes {
            if matches!(outcome.result, Ok(Action::Wait(WaitReason::Starting)))
                && state.store.row(&outcome.task).unwrap().is_some_and(|row| {
                    row.task
                        .run()
                        .and_then(nucleus_core::Run::last_send_at_ms)
                        .is_none()
                })
            {
                state
                    .schedule
                    .wake(&outcome.task, now, crate::schedule::Priority::Effect);
            }
        }
    }
}

async fn finish_shard_for_slot_test(service: &Service, id: &str) {
    let row = service.task(id).await.unwrap();
    let mut done = serde_json::to_value(&row.task).unwrap();
    done["phase"] = json!("done");
    done["run"] = serde_json::Value::Null;
    let done: nucleus_core::Task = serde_json::from_value(done).unwrap();
    service
        .save(&row, done, &event("fixture_shard_done"))
        .await
        .unwrap();
}

fn worker_profiles() -> std::sync::Arc<nucleus_store::Profiles> {
    std::sync::Arc::new(
        serde_json::from_value(json!({
            "profiles": [
                {"name":"Worker","selection":{"id":"worker","provider":"codex","model":"first","capability":"mechanical"}}
            ]
        }))
        .unwrap(),
    )
}

async fn assert_shard_launched(
    service: &Service,
    id: &str,
    checkout: &Path,
    touched_threads: &std::sync::Mutex<BTreeSet<String>>,
    parent_thread: &str,
) {
    let row = service.task(id).await.unwrap();
    assert_eq!(row.task.phase(), Phase::Working, "{id} started");
    assert!(
        row.task
            .run()
            .and_then(nucleus_core::Run::last_send_at_ms)
            .is_some(),
        "{id} sent"
    );
    assert!(checkout.exists(), "{id} checkout exists");
    assert!(
        touched_threads.lock().unwrap().contains(parent_thread),
        "{id} parent thread created"
    );
}

async fn assert_shard_waiting_for_slot(
    service: &Service,
    id: &str,
    checkout: &Path,
    touched_threads: &std::sync::Mutex<BTreeSet<String>>,
    parent_thread: &str,
) {
    let row = service.task(id).await.unwrap();
    assert_eq!(row.task.phase(), Phase::Queued, "{id} stays queued");
    assert!(row.task.run().is_none(), "{id} has no run");
    assert_eq!(
        service.batch_execution(id).await.unwrap().unwrap().phase,
        ShardPhase::Queued
    );
    assert!(
        !checkout.exists(),
        "{id} must not allocate checkout while waiting for a slot"
    );
    assert!(
        !touched_threads.lock().unwrap().contains(parent_thread),
        "{id} must not request a T3 parent thread while waiting for a slot"
    );
    let state = service.state.lock().await;
    assert_eq!(
        state.effective_wait(&row.task).unwrap(),
        Some(WaitReason::Capacity)
    );
}

async fn slot_test_host(
    root: std::path::PathBuf,
    touched_threads: std::sync::Arc<std::sync::Mutex<BTreeSet<String>>>,
) -> (nucleus_hosts::T3, tokio::task::JoinHandle<()>) {
    let runs = std::sync::Arc::new(std::sync::Mutex::new(
        crate::profiles::tests::NativeRuns::default(),
    ));
    crate::tests::native_fixture_with_traffic(
        move |request| {
            let payload = &request["payload"];
            if request["tag"] == "orchestration.getArchivedShellSnapshot" {
                return json!({
                    "_tag": "Exit",
                    "requestId": request["id"],
                    "exit": {"_tag": "Success", "value": {"threads": []}}
                });
            }
            if matches!(
                request["tag"].as_str(),
                Some("orchestration.launchThread" | "orchestration.dispatchCommand")
            ) {
                for key in ["threadId", "parentThreadId"] {
                    if let Some(thread) = payload[key].as_str() {
                        touched_threads.lock().unwrap().insert(thread.to_owned());
                    }
                }
            }
            crate::profiles::tests::native_response(request, &root, &mut runs.lock().unwrap())
        },
        None,
    )
    .await
}

#[tokio::test]
async fn shards_beyond_the_slot_cap_stay_queued_without_threads_or_checkouts_until_a_slot_frees() {
    use std::sync::{Arc, Mutex};

    let (_home, mut service, ids) = fixture(4, 1, 4, false).await;
    let touched_threads = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let (host, server) = slot_test_host(
        service.fixture().checkout.clone(),
        Arc::clone(&touched_threads),
    )
    .await;
    service.host = host;
    {
        let mut state = service.state.lock().await;
        state.settings.dispatch = Some(DispatchSettings {
            total_slots: 2,
            heavy_slots: 2,
            project_default_slots: 2,
            ..DispatchSettings::default()
        });
        state.settings.profiles = Some(worker_profiles());
        service.wake_batch_executions(&mut state, &ids).unwrap();
    }
    crate::profiles::tests::publish_parent_shell(&service).await;

    let checkout_paths: Vec<_> = ids
        .iter()
        .map(|id| nucleus_work::checkout_path(service.storage.work().path(), REPOSITORY, id))
        .collect();
    let parent_threads: Vec<_> = checkout_paths
        .iter()
        .map(|path| nucleus_hosts::parent_thread(path))
        .collect();

    settle_batch_passes(&service).await;
    for index in 0..2 {
        assert_shard_launched(
            &service,
            &ids[index],
            &checkout_paths[index],
            &touched_threads,
            &parent_threads[index],
        )
        .await;
    }
    for index in 2..4 {
        assert_shard_waiting_for_slot(
            &service,
            &ids[index],
            &checkout_paths[index],
            &touched_threads,
            &parent_threads[index],
        )
        .await;
    }

    finish_shard_for_slot_test(&service, &ids[0]).await;
    settle_batch_passes(&service).await;
    assert_shard_launched(
        &service,
        &ids[2],
        &checkout_paths[2],
        &touched_threads,
        &parent_threads[2],
    )
    .await;
    assert_shard_waiting_for_slot(
        &service,
        &ids[3],
        &checkout_paths[3],
        &touched_threads,
        &parent_threads[3],
    )
    .await;

    finish_shard_for_slot_test(&service, &ids[1]).await;
    settle_batch_passes(&service).await;
    assert_shard_launched(
        &service,
        &ids[3],
        &checkout_paths[3],
        &touched_threads,
        &parent_threads[3],
    )
    .await;
    server.abort();
}

#[tokio::test]
async fn newly_launched_shard_reports_starting_before_first_host_observation() {
    use std::sync::{Arc, Mutex};

    let (_home, mut service, ids) = fixture(1, 1, 1, false).await;
    let id = ids[0].clone();
    let root = service.fixture().checkout.clone();
    let runs = Arc::new(Mutex::new(crate::profiles::tests::NativeRuns::default()));
    let (host, server) = crate::tests::native_fixture_with_traffic(
        {
            let root = root.clone();
            let runs = Arc::clone(&runs);
            move |request| {
                let payload = &request["payload"];
                if request["tag"] == "orchestration.subscribeThread"
                    && let Some(thread) = payload["threadId"].as_str()
                    && thread.starts_with("thread:delegated-task:")
                {
                    return json!({
                        "_tag": "Exit",
                        "requestId": request["id"],
                        "exit": {"_tag": "Failure", "cause": [{
                            "_tag": "Fail",
                            "error": {
                                "_tag": "OrchestrationV2GetThreadProjectionError",
                                "threadId": thread,
                                "cause": {
                                    "name": "ProjectionStoreThreadNotFoundError",
                                    "message": format!("No orchestration projection exists for thread {thread}.")
                                }
                            }
                        }]}
                    });
                }
                crate::profiles::tests::native_response(request, &root, &mut runs.lock().unwrap())
            }
        },
        None,
    )
    .await;
    service.host = host;
    {
        let mut state = service.state.lock().await;
        state.settings.profiles = Some(worker_profiles());
        service.wake_batch_executions(&mut state, &ids).unwrap();
    }
    crate::profiles::tests::publish_parent_shell(&service).await;
    settle_batch_passes(&service).await;

    let row = service.task(&id).await.unwrap();
    assert_eq!(row.task.phase(), Phase::Working);
    assert!(
        row.task
            .run()
            .and_then(nucleus_core::Run::last_send_at_ms)
            .is_some()
    );
    {
        let state = service.state.lock().await;
        assert_eq!(
            state.effective_wait(&row.task).unwrap(),
            Some(WaitReason::Starting)
        );
        let shards = crate::batch::shards(&state, PARENT).unwrap();
        assert_eq!(shards.len(), 1);
        assert_eq!(
            serde_json::to_value(&shards[0]).unwrap()["waitReason"],
            "starting"
        );
        let parent = service.lookup(&state, PARENT).unwrap();
        assert_eq!(
            state.task_attention(&parent).unwrap(),
            crate::attention::TaskAttention::Active
        );
    }

    // A genuine host outage on a sent run still reports host_unknown.
    service
        .schedule_result(
            &row,
            &Err(ServiceError::Host(nucleus_hosts::HostError::Unavailable)),
            crate::schedule::Priority::Effect,
        )
        .await
        .unwrap();
    assert_eq!(
        service
            .state
            .lock()
            .await
            .effective_wait(&row.task)
            .unwrap(),
        Some(WaitReason::HostUnknown)
    );
    server.abort();
}

async fn cancel_shard_with_worker(service: &Service, id: &str) -> String {
    let fixture = service.fixture();
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&fixture.checkout, REPOSITORY, id)
        .unwrap();
    checkout.allocate(&fixture.start).unwrap();
    let (instance, _, _) = reserve_wave(service, id, &checkout, true).await;
    let row = service.task(id).await.unwrap();
    let worker = row.task.threads().get(Role::Worker).unwrap().to_owned();
    let mut settled = row.task.clone();
    assert!(settled.settle_wave_worker(
        &Observation {
            host: Observed::Known(Host::Current {
                instance,
                state: RunState::Ended,
            }),
            workspace: Observed::Known(Workspace::Clean(fixture.start.clone())),
            forge: Observed::Known(Forge::Absent),
        },
        false,
    ));
    service
        .save(&row, settled, &event("fixture_settled"))
        .await
        .unwrap();
    service
        .command(
            id,
            &nucleus_core::Authority::Operator {
                actor: "fixture".into(),
            },
            nucleus_core::Command::Cancel,
        )
        .await
        .unwrap();
    let row = service.task(id).await.unwrap();
    assert_eq!(row.task.phase(), Phase::Cancelled);
    assert!(row.task.run().is_none());
    worker
}

async fn legacy_archive_host(
    project_id: String,
    parent_path_str: String,
    parent_branch: String,
) -> (nucleus_hosts::T3, tokio::task::JoinHandle<()>) {
    use std::sync::{Arc, Mutex};

    let archived = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let archived_server = Arc::clone(&archived);
    crate::tests::native_fixture_with_traffic(
        move |request| match request["tag"].as_str() {
            Some("orchestration.dispatchCommand") => {
                let thread_id = request["payload"]["threadId"].as_str().unwrap().to_owned();
                assert_eq!(request["payload"]["type"], "thread.archive");
                archived_server.lock().unwrap().push(json!({
                    "id": thread_id, "projectId": project_id, "worktreePath": parent_path_str,
                    "branch": parent_branch, "updatedAt": "2026-12-07T10:00:00Z",
                    "archivedAt": "2026-12-07T10:05:00Z", "status": "idle",
                    "activeRunId": null, "pendingRuntimeRequest": null, "pendingBackgroundTasks": []
                }));
                json!({"_tag": "Exit", "requestId": request["id"], "exit": {"_tag": "Success", "value": {"sequence": 10}}})
            }
            Some("orchestration.getArchivedShellSnapshot") => json!({
                "_tag": "Exit", "requestId": request["id"],
                "exit": {"_tag": "Success", "value": {"snapshotSequence": 10, "threads": archived_server.lock().unwrap().clone()}}
            }),
            Some("orchestration.subscribeThread") => missing_thread_reply(request),
            other => panic!("unexpected T3 RPC: {other:?}"),
        },
        None,
    )
    .await
}

fn missing_thread_reply(request: &serde_json::Value) -> serde_json::Value {
    let thread = request["payload"]["threadId"].as_str().unwrap();
    json!({
        "_tag": "Exit", "requestId": request["id"],
        "exit": {"_tag": "Failure", "cause": [{"_tag": "Fail", "error": {
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": thread,
            "cause": {
                "name": "ProjectionStoreThreadNotFoundError",
                "message": format!("No orchestration projection exists for thread {thread}.")
            }
        }}]}
    })
}

async fn mcp_attention_tasks(service: &Service) -> Vec<serde_json::Value> {
    let actor = crate::McpActor {
        id: "fixture".into(),
        name: "fixture".into(),
    };
    let response = crate::mcp::handle_message(
        service,
        &actor,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "attention_list",
                "arguments": {}
            }
        }),
    )
    .await
    .unwrap();
    let payload = serde_json::to_value(&response).unwrap();
    let result = &payload["result"];
    assert_eq!(result["isError"], false, "{payload}");
    result["structuredContent"]["tasks"]
        .as_array()
        .unwrap()
        .clone()
}

async fn cancel_shard_with_legacy_run(
    service: &Service,
    id: &str,
    sent_at: u64,
) -> (serde_json::Value, serde_json::Value) {
    let project = service.fixture();
    let work = service.storage.work().path();
    let shard_path = nucleus_work::checkout_path(work, REPOSITORY, id);
    let parent_path = nucleus_work::checkout_path(work, REPOSITORY, PARENT);
    let binding = Binding {
        project_id: project.host_project.clone(),
        worktree_path: shard_path.to_str().unwrap().into(),
        branch: format!("ns-{id}"),
        unprepared: None,
    };
    let parent_binding = Binding {
        project_id: binding.project_id.clone(),
        worktree_path: parent_path.to_str().unwrap().into(),
        branch: format!("ns-{PARENT}"),
        unprepared: None,
    };
    let parent = nucleus_hosts::parent_thread(&parent_path);
    let row = service.task(id).await.unwrap();
    let mut task = row.task.clone();
    assert!(task.set_batch_phase(Phase::Working));
    let instance = task.next_launch_instance().unwrap();
    let worker = format!("thread:delegated-task:{instance}");
    task.reserve_grouped_launch(
        &Observation {
            host: Observed::Unknown,
            forge: Observed::Known(Forge::Absent),
            workspace: Observed::Known(Workspace::Clean(project.start)),
        },
        LaunchInputs {
            thread: worker.clone(),
            started_at: sent_at,
            input: json!({
                "binding": binding, "parent": parent, "parent_binding": parent_binding,
                "method": "delegate", "payload": {
                    "type": "delegated_task.request", "commandId": instance,
                    "parentThreadId": parent, "parentRunId": "fixture-run",
                    "completionWake": "settled_only", "workspaceStrategy": {
                        "type": "existing_worktree", "worktreePath": binding.worktree_path,
                        "branch": binding.branch,
                    }
                }
            })
            .to_string(),
            scratch: None,
        },
        &[42; 32],
        None,
        "fixture".into(),
    )
    .unwrap();
    task.record_send(&instance, sent_at).unwrap();
    service.save(&row, task, &event("host_send")).await.unwrap();
    service
        .command(
            id,
            &nucleus_core::Authority::Operator {
                actor: "fixture".into(),
            },
            nucleus_core::Command::Cancel,
        )
        .await
        .unwrap();
    let cancelled = service.task(id).await.unwrap();
    assert_eq!(cancelled.task.phase(), Phase::Cancelled);
    assert!(cancelled.task.run().unwrap().revoked());
    let row = |id: &str, binding: &Binding| {
        json!({
            "id": id, "projectId": binding.project_id, "worktreePath": binding.worktree_path,
            "branch": binding.branch, "updatedAt": "2026-12-07T10:00:00Z", "status": "idle",
            "activeRunId": null, "pendingRuntimeRequest": null, "pendingBackgroundTasks": []
        })
    };
    let mut role = row(&worker, &binding);
    role["parentThreadId"] = json!(parent);
    (row(&parent, &parent_binding), role)
}

async fn legacy_closeout_host(
    service: &Service,
    threads: &[serde_json::Value],
    response: impl Fn(&serde_json::Value) -> serde_json::Value + Clone + Send + Sync + 'static,
) -> (nucleus_hosts::T3, tokio::task::JoinHandle<()>) {
    let project = service.fixture();
    let (native, server) = crate::tests::native_fixture_with_traffic(
        move |request| {
            assert_eq!(request["tag"], "orchestration.subscribeThread");
            response(request)
        },
        None,
    )
    .await;
    native.fixture_held_shell(&json!({
        "kind": "snapshot", "snapshot": {
            "snapshotSequence": 5, "projects": [{"id": project.host_project, "workspaceRoot": project.checkout}],
            "threads": threads, "archivedThreads": []
        }
    }));
    (native.with_quiet_fixture_processes(), server)
}

fn legacy_thread_projection(
    request: &serde_json::Value,
    row: &serde_json::Value,
    messages: &[serde_json::Value],
) -> serde_json::Value {
    json!({
        "_tag": "Chunk", "requestId": request["id"], "values": [{
            "kind": "snapshot", "snapshotSequence": 6,
            "projection": {"thread": row, "messages": messages, "runs": [], "runtimeRequests": []}
        }, {"kind": "synchronized"}]
    })
}

async fn advance_retained_legacy_run(service: &Service, id: &str) -> Result<Action, ServiceError> {
    let row = service.task(id).await.unwrap();
    let action = Box::pin(service.advance_due_task(&row, &service.host.fixture_pass())).await;
    assert_eq!(service.task(id).await.unwrap(), row, "retain the exact run");
    action
}

#[tokio::test]
async fn cancelled_shard_with_a_missing_legacy_launch_parent_and_worker_settles() {
    let (_home, mut service, ids) = fixture(1, 1, 1, false).await;
    let id = &ids[0];
    let (parent, role) =
        cancel_shard_with_legacy_run(&service, id, now_ms() - nucleus_hosts::LATE_REPLY_MS).await;
    let reads = std::sync::Arc::new(AtomicUsize::new(0));
    let recorded_reads = reads.clone();
    let (native, server) = legacy_closeout_host(&service, &[], move |request| {
        let expected =
            [&parent, &role][recorded_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed)];
        assert_eq!(request["payload"]["threadId"], expected["id"]);
        missing_thread_reply(request)
    })
    .await;
    service.host = native;
    for expected in [Action::Advance(Phase::Cancelled), Action::Nothing] {
        let outcome = service
            .pass()
            .await
            .unwrap()
            .into_iter()
            .find(|outcome| outcome.task == *id)
            .expect("terminal shard should be due");
        assert_eq!(outcome.result.unwrap(), expected);
    }
    let row = service.task(id).await.unwrap();
    let state = service.state.lock().await;
    assert!(row.task.run().is_none());
    assert!(!state.store.terminal_archive_pending(&row).unwrap());
    assert_eq!(
        state.task_attention(&row).unwrap(),
        crate::attention::TaskAttention::Finished
    );
    assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 2);
    server.abort();
}

async fn move_repository_to_another_project(service: &Service, new_host_project: &str) {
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
            "Move repository to another project",
            |current| {
                let (_, mut project) = current.projects.pop_first().expect("fixture project");
                project.name = "Moved Fixture Project".into();
                project.repositories[0].host_project = Some(new_host_project.into());
                current.projects.insert("moved-project".into(), project);
                Ok(())
            },
        )
        .unwrap();
}

async fn assert_cancelled_batch_settled_without_attention(service: &Service, shard_id: &str) {
    let row = service.task(shard_id).await.unwrap();
    let parent_row = service.task(PARENT).await.unwrap();
    {
        let state = service.state.lock().await;
        assert!(row.task.run().is_none());
        assert!(!state.store.terminal_archive_pending(&row).unwrap());
        assert_eq!(
            state.task_attention(&row).unwrap(),
            crate::attention::TaskAttention::Finished
        );
        assert_eq!(parent_row.task.phase(), Phase::Cancelled);
        assert_eq!(
            state.task_attention(&parent_row).unwrap(),
            crate::attention::TaskAttention::Finished
        );
    }
    let attention_tasks = mcp_attention_tasks(service).await;
    assert!(
        !attention_tasks
            .iter()
            .any(|task| task["identity"]["id"] == PARENT),
        "settled cancelled batch should drop out of Needs You: {attention_tasks:?}"
    );
}

#[tokio::test]
async fn cancelled_shard_settles_after_repository_moves_to_another_project() {
    let (_home, mut service, ids) = fixture(1, 1, 1, false).await;
    let id = &ids[0];
    let (parent, role) =
        cancel_shard_with_legacy_run(&service, id, now_ms() - nucleus_hosts::LATE_REPLY_MS).await;
    let moved_host_project = "moved-host-project";
    move_repository_to_another_project(&service, moved_host_project).await;

    // Seed the parked pre-roll wait on the shard and confirm the cancelled batch
    // parent inherits Needs You attention before the pass runs.
    {
        let shard_row = service.task(id).await.unwrap();
        let parent_row = service.task(PARENT).await.unwrap();
        let mut state = service.state.lock().await;
        state
            .observe_wait(&shard_row.task, Some(WaitReason::ParentBindingBlocked))
            .unwrap();
        assert_eq!(
            state.task_attention(&parent_row).unwrap(),
            crate::attention::TaskAttention::Attention
        );
    }
    assert!(
        mcp_attention_tasks(&service)
            .await
            .iter()
            .any(|task| task["identity"]["id"] == PARENT),
        "parked shard should surface its cancelled batch parent in Needs You"
    );

    let reads = std::sync::Arc::new(AtomicUsize::new(0));
    let recorded_reads = reads.clone();
    let (native, server) = legacy_closeout_host(&service, &[], move |request| {
        let expected =
            [&parent, &role][recorded_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed)];
        assert_eq!(request["payload"]["threadId"], expected["id"]);
        missing_thread_reply(request)
    })
    .await;
    let project = service.fixture();
    native.fixture_held_shell(&json!({
        "kind": "snapshot",
        "snapshot": {
            "snapshotSequence": 6,
            "projects": [{"id": moved_host_project, "workspaceRoot": project.checkout}],
            "threads": [],
            "archivedThreads": []
        }
    }));
    service.host = native;

    for expected in [Action::Advance(Phase::Cancelled), Action::Nothing] {
        let outcome = service
            .pass()
            .await
            .unwrap()
            .into_iter()
            .find(|outcome| outcome.task == *id)
            .expect("terminal shard should be due");
        assert_eq!(outcome.result.unwrap(), expected);
    }
    Box::pin(assert_cancelled_batch_settled_without_attention(
        &service, id,
    ))
    .await;
    assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 2);
    server.abort();
}

async fn reserve_revoked_legacy_shard_run(
    service: &Service,
    id: &str,
    sent_at: u64,
) -> (String, String, serde_json::Value, serde_json::Value) {
    let project = service.fixture().clone();
    let work = service.storage.work().path();
    let shard_path = nucleus_work::checkout_path(work, REPOSITORY, id);
    let parent_path = nucleus_work::checkout_path(work, REPOSITORY, PARENT);
    let binding = Binding {
        project_id: project.host_project.clone(),
        worktree_path: shard_path.to_str().unwrap().into(),
        branch: format!("ns-{id}"),
        unprepared: None,
    };
    let parent_binding = Binding {
        project_id: binding.project_id.clone(),
        worktree_path: parent_path.to_str().unwrap().into(),
        branch: format!("ns-{PARENT}"),
        unprepared: None,
    };
    let parent_id = nucleus_hosts::parent_thread(&parent_path);
    let row = service.task(id).await.unwrap();
    let mut task = row.task.clone();
    assert!(task.set_batch_phase(Phase::Working));
    let instance = task.next_launch_instance().unwrap();
    let worker_id = format!("thread:delegated-task:{instance}");
    task.reserve_grouped_launch(
        &Observation {
            host: Observed::Unknown,
            forge: Observed::Known(Forge::Absent),
            workspace: Observed::Known(Workspace::Clean(project.start.clone())),
        },
        LaunchInputs {
            thread: worker_id.clone(),
            started_at: sent_at,
            input: json!({
                "binding": binding, "parent": parent_id, "parent_binding": parent_binding,
                "method": "delegate", "payload": {
                    "type": "delegated_task.request", "commandId": instance,
                    "parentThreadId": parent_id, "parentRunId": "fixture-run",
                    "completionWake": "settled_only", "workspaceStrategy": {
                        "type": "existing_worktree", "worktreePath": binding.worktree_path,
                        "branch": binding.branch,
                    }
                }
            })
            .to_string(),
            scratch: None,
        },
        &[42; 32],
        None,
        "fixture".into(),
    )
    .unwrap();
    task.record_send(&instance, sent_at).unwrap();
    task.revoke_run();
    service
        .save(&row, task, &event("run_stopped"))
        .await
        .unwrap();
    let parent_row = json!({
        "id": parent_id, "projectId": parent_binding.project_id,
        "worktreePath": parent_binding.worktree_path, "branch": parent_binding.branch,
        "updatedAt": "2026-12-07T10:00:00Z", "status": "idle",
        "activeRunId": null, "pendingRuntimeRequest": null, "pendingBackgroundTasks": []
    });
    let active_role = json!({
        "id": worker_id, "projectId": binding.project_id,
        "worktreePath": binding.worktree_path, "branch": binding.branch,
        "parentThreadId": parent_id, "updatedAt": "2026-12-07T10:00:00Z",
        "status": "running", "activeRunId": "native-run-1",
        "pendingRuntimeRequest": null, "pendingBackgroundTasks": []
    });
    (instance, worker_id, parent_row, active_role)
}

async fn moved_active_shard_host(
    service: &Service,
    moved_host_project: &str,
    instance: &str,
    worker_id: String,
    parent_row: serde_json::Value,
    active_role: serde_json::Value,
    interrupted: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (nucleus_hosts::T3, tokio::task::JoinHandle<()>) {
    use std::sync::atomic::Ordering;

    let active_message = json!({
        "id": format!("message:delegated-task:{instance}"),
        "runId": "native-run-1"
    });
    let active_run = json!({
        "id": "native-run-1",
        "status": "running",
        "requestMessageId": format!("message:delegated-task:{instance}")
    });
    let (native, server) = crate::tests::native_fixture_with_traffic(
        move |request| {
            if request["tag"] == "orchestration.dispatchCommand" {
                assert_eq!(request["payload"]["type"], "run.interrupt");
                assert_eq!(request["payload"]["threadId"], worker_id);
                assert_eq!(request["payload"]["runId"], "native-run-1");
                interrupted.store(true, Ordering::SeqCst);
                return json!({
                    "_tag": "Exit", "requestId": request["id"],
                    "exit": {"_tag": "Success", "value": {}}
                });
            }
            assert_eq!(request["tag"], "orchestration.subscribeThread");
            if interrupted.load(Ordering::SeqCst) {
                return missing_thread_reply(request);
            }
            if request["payload"]["threadId"] == parent_row["id"] {
                return legacy_thread_projection(request, &parent_row, &[]);
            }
            assert_eq!(request["payload"]["threadId"], active_role["id"]);
            json!({
                "_tag": "Chunk", "requestId": request["id"], "values": [{
                    "kind": "snapshot", "snapshotSequence": 6,
                    "projection": {
                        "thread": active_role, "messages": [active_message],
                        "runs": [active_run], "runtimeRequests": []
                    }
                }, {"kind": "synchronized"}]
            })
        },
        None,
    )
    .await;
    native.fixture_held_shell(&json!({
        "kind": "snapshot",
        "snapshot": {
            "snapshotSequence": 6,
            "projects": [{"id": moved_host_project, "workspaceRoot": service.fixture().checkout}],
            "threads": [],
            "archivedThreads": []
        }
    }));
    (native.with_quiet_fixture_processes(), server)
}

#[tokio::test]
async fn cancelled_shard_stop_uses_launch_binding_after_move_while_live_run_stays_strict() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let (_home, mut service, ids) = fixture(1, 1, 1, false).await;
    let id = &ids[0];
    let (instance, worker_id, parent_row, active_role) =
        reserve_revoked_legacy_shard_run(&service, id, now_ms() - nucleus_hosts::LATE_REPLY_MS)
            .await;
    let moved_host_project = "moved-host-project";
    move_repository_to_another_project(&service, moved_host_project).await;

    let interrupted = Arc::new(AtomicBool::new(false));
    let (native, server) = moved_active_shard_host(
        &service,
        moved_host_project,
        &instance,
        worker_id,
        parent_row,
        active_role,
        interrupted.clone(),
    )
    .await;
    service.host = native;

    // Non-terminal revoked run still fails strictly when the project binding moved.
    let live_row = service.task(id).await.unwrap();
    let live_result =
        Box::pin(service.advance_due_task(&live_row, &service.host.fixture_pass())).await;
    assert!(matches!(
        live_result,
        Err(ServiceError::Host(HostError::Binding(_)))
    ));

    // Once cancelled, stop_run falls through terminal_shard_run_gone (parent is still live),
    // interrupts the worker via its launch-recorded binding, and settles once both are gone.
    service
        .command(
            id,
            &nucleus_core::Authority::Operator {
                actor: "fixture".into(),
            },
            nucleus_core::Command::Cancel,
        )
        .await
        .unwrap();
    for expected in [
        Action::Wait(WaitReason::Stopping),
        Action::Advance(Phase::Cancelled),
        Action::Nothing,
    ] {
        service.state.lock().await.schedule.wake(
            id,
            tokio::time::Instant::now(),
            crate::schedule::Priority::Closeout,
        );
        let outcome = service
            .pass()
            .await
            .unwrap()
            .into_iter()
            .find(|outcome| outcome.task == *id)
            .expect("cancelled shard should be due");
        assert_eq!(outcome.result.unwrap(), expected);
    }
    assert!(interrupted.load(Ordering::SeqCst));
    Box::pin(assert_cancelled_batch_settled_without_attention(
        &service, id,
    ))
    .await;
    server.abort();
}

#[tokio::test]
async fn recent_cancelled_shard_keeps_its_launch_when_the_child_arrives_late() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let (_home, mut service, ids) = fixture(1, 1, 1, false).await;
    let id = &ids[0];
    let (parent, role) = cancel_shard_with_legacy_run(&service, id, now_ms()).await;
    let row = service.task(id).await.unwrap();
    let instance = &row.task.run().unwrap().launch().instance;
    let message = json!({"id": format!("message:delegated-task:{instance}"), "runId": null});
    let child_created = Arc::new(AtomicBool::new(false));
    let visible = child_created.clone();
    let (native, server) = legacy_closeout_host(&service, &[], move |request| {
        let thread = &request["payload"]["threadId"];
        assert!(thread == &parent["id"] || thread == &role["id"]);
        if thread == &role["id"] && visible.swap(false, Ordering::Relaxed) {
            return legacy_thread_projection(request, &role, std::slice::from_ref(&message));
        }
        missing_thread_reply(request)
    })
    .await;
    service.host = native;
    assert_eq!(
        advance_retained_legacy_run(&service, id).await.unwrap(),
        Action::Wait(WaitReason::Stopping)
    );
    child_created.store(true, Ordering::Relaxed);
    assert_eq!(
        advance_retained_legacy_run(&service, id).await.unwrap(),
        Action::Wait(WaitReason::Stopping)
    );
    assert!(
        !child_created.load(Ordering::Relaxed),
        "observe the late child"
    );
    server.abort();
}

#[derive(Clone, Copy, Debug)]
enum LegacyThreadRead {
    Missing,
    Present,
    Foreign,
    Unknown,
}

#[tokio::test]
async fn legacy_run_absence_requires_matching_and_complete_thread_evidence() {
    use LegacyThreadRead::{Foreign, Missing, Present, Unknown};

    for (parent_read, role_read, expected_error) in [
        (Foreign, Missing, Some(HostError::binding())),
        (Missing, Foreign, Some(HostError::binding())),
        (Missing, Present, None),
        (Missing, Unknown, Some(HostError::Uncertain)),
    ] {
        Box::pin(assert_legacy_run_waits_for_evidence(
            parent_read,
            role_read,
            expected_error,
        ))
        .await;
    }

    // With a live parent and an absent role past LATE_REPLY_MS, the legacy
    // shortcut stays off and ordinary stop custody settles the absent checkout.
    let (_home, mut service, ids) = fixture(1, 1, 1, false).await;
    let id = &ids[0];
    let (parent, role) =
        cancel_shard_with_legacy_run(&service, id, now_ms() - nucleus_hosts::LATE_REPLY_MS).await;
    let (native, server) = legacy_closeout_host(&service, &[], move |request| {
        if request["payload"]["threadId"] == parent["id"] {
            legacy_thread_projection(request, &parent, &[])
        } else {
            assert_eq!(request["payload"]["threadId"], role["id"]);
            missing_thread_reply(request)
        }
    })
    .await;
    service.host = native;
    let row = service.task(id).await.unwrap();
    assert!(
        !service
            .host
            .terminal_shard_run_gone(row.task.run().unwrap(), now_ms())
            .await
            .unwrap()
    );
    assert_eq!(
        Box::pin(service.advance_due_task(&row, &service.host.fixture_pass()))
            .await
            .unwrap(),
        Action::Advance(Phase::Cancelled)
    );
    assert!(service.task(id).await.unwrap().task.run().is_none());
    server.abort();
}

async fn assert_legacy_run_waits_for_evidence(
    parent_read: LegacyThreadRead,
    role_read: LegacyThreadRead,
    expected_error: Option<HostError>,
) {
    let (_home, mut service, ids) = fixture(1, 1, 1, false).await;
    let id = &ids[0];
    let (parent, role) =
        cancel_shard_with_legacy_run(&service, id, now_ms() - nucleus_hosts::LATE_REPLY_MS).await;
    let row = service.task(id).await.unwrap();
    let instance = &row.task.run().unwrap().launch().instance;
    let message = json!({"id": format!("message:delegated-task:{instance}"), "runId": null});
    let (native, server) = legacy_closeout_host(&service, &[], move |request| {
        let (row, messages, read) = if request["payload"]["threadId"] == parent["id"] {
            (&parent, &[][..], parent_read)
        } else {
            assert_eq!(request["payload"]["threadId"], role["id"]);
            (&role, std::slice::from_ref(&message), role_read)
        };
        match read {
            LegacyThreadRead::Missing => missing_thread_reply(request),
            LegacyThreadRead::Present => legacy_thread_projection(request, row, messages),
            LegacyThreadRead::Foreign => {
                let mut foreign = row.clone();
                foreign["worktreePath"] = json!("/foreign/checkout");
                legacy_thread_projection(request, &foreign, messages)
            }
            LegacyThreadRead::Unknown => json!({
                "_tag": "Exit", "requestId": request["id"], "exit": {"_tag": "Failure", "cause": []}
            }),
        }
    })
    .await;
    service.host = native;
    let outcome = advance_retained_legacy_run(&service, id).await;
    if let Some(error) = expected_error {
        assert!(
            matches!(
                &outcome,
                Err(ServiceError::Host(actual))
                    if matches!((actual, error), (HostError::Binding(_), HostError::Binding(_)))
                        || *actual == error
            ),
            "{parent_read:?}/{role_read:?}: {outcome:?}"
        );
    } else {
        assert_eq!(outcome.unwrap(), Action::Wait(WaitReason::Stopping));
    }
    server.abort();
}

#[tokio::test]
async fn legacy_run_stays_owned_when_its_parent_observation_changes_during_the_child_read() {
    use std::sync::{Arc, OnceLock};

    let (_home, mut service, ids) = fixture(1, 1, 1, false).await;
    let id = &ids[0];
    let (parent, role) =
        cancel_shard_with_legacy_run(&service, id, now_ms() - nucleus_hosts::LATE_REPLY_MS).await;
    let host = Arc::<OnceLock<nucleus_hosts::T3>>::default();
    let shell_host = host.clone();
    let mut deleted = role.clone();
    deleted["deletedAt"] = json!("2026-12-07T10:01:00Z");
    let (native, server) = legacy_closeout_host(&service, &[role], move |request| {
        let thread = &request["payload"]["threadId"];
        if thread == &parent["id"] {
            return missing_thread_reply(request);
        }
        assert_eq!(thread, &deleted["id"]);
        shell_host.get().unwrap().fixture_held_shell(&json!({
            "kind": "thread.updated", "sequence": 6, "thread": parent
        }));
        legacy_thread_projection(request, &deleted, &[])
    })
    .await;
    assert!(host.set(native.clone()).is_ok());
    service.host = native;
    assert!(matches!(
        advance_retained_legacy_run(&service, id).await,
        Err(ServiceError::Host(HostError::Uncertain))
    ));
    server.abort();
}

#[tokio::test]
async fn cancelled_pre_per_shard_batch_shards_archive_and_settle_cleanly() {
    let (_home, mut service, ids) = fixture(2, 1, 2, false).await;
    let project = service.fixture().clone();
    let (forge, forge_server) = super::tests::publish_checkout_forge(project.start.clone()).await;
    service.forge = forge;
    let parent_path =
        nucleus_work::checkout_path(service.storage.work().path(), REPOSITORY, PARENT);
    let parent_branch = format!("ns-{PARENT}");
    let mut workers = Vec::new();
    for id in &ids {
        workers.push(Box::pin(cancel_shard_with_worker(&service, id)).await);
    }

    let (native, server) = legacy_archive_host(
        project.host_project.clone(),
        parent_path.to_str().unwrap().to_owned(),
        parent_branch.clone(),
    )
    .await;
    service.host = native.with_quiet_fixture_processes();
    let live_rows: Vec<serde_json::Value> = workers
        .iter()
        .map(|worker| {
            json!({
                "id": worker, "projectId": project.host_project, "worktreePath": parent_path,
                "branch": parent_branch, "updatedAt": "2026-12-07T10:00:00Z", "status": "idle",
                "activeRunId": null, "pendingRuntimeRequest": null, "pendingBackgroundTasks": []
            })
        })
        .collect();
    service.host.fixture_held_shell(&json!({
        "kind": "snapshot",
        "snapshot": {
            "snapshotSequence": 5,
            "projects": [{"id": project.host_project, "workspaceRoot": project.checkout}],
            "threads": live_rows, "archivedThreads": []
        }
    }));

    for (id, worker) in ids.iter().zip(&workers) {
        let row = service.task(id).await.unwrap();
        assert_eq!(
            service.archive_done(&row).await.unwrap(),
            Action::Wait(WaitReason::Stopping)
        );
        service.host.fixture_held_shell(
            &json!({"kind": "thread.removed", "sequence": 10, "threadId": worker}),
        );
    }
    for id in &ids {
        service.state.lock().await.schedule.wake(
            id,
            tokio::time::Instant::now(),
            crate::schedule::Priority::Closeout,
        );
        let outcomes = service.pass().await.unwrap();
        assert!(
            outcomes
                .iter()
                .any(|o| o.task == *id && matches!(o.result, Ok(Action::Nothing))),
            "expected clean archive settlement for {id}, got {:?}",
            outcomes
                .iter()
                .map(|o| (o.task.as_str(), &o.result))
                .collect::<Vec<_>>()
        );
        let row = service.task(id).await.unwrap();
        assert!(
            !service
                .state
                .lock()
                .await
                .store
                .terminal_archive_pending(&row)
                .unwrap()
        );
        assert!(
            !nucleus_work::checkout_path(service.storage.work().path(), REPOSITORY, id).exists()
        );
    }
    {
        let state = service.state.lock().await;
        let parent = service.lookup(&state, PARENT).unwrap();
        assert_eq!(parent.task.phase(), Phase::Cancelled);
        assert_eq!(
            state.task_attention(&parent).unwrap(),
            crate::attention::TaskAttention::Finished
        );
    }
    let attention_tasks = mcp_attention_tasks(&service).await;
    assert!(
        attention_tasks
            .iter()
            .all(|task| task["identity"]["id"] != PARENT),
        "cleanly settled terminal batch should not appear in attention_list: {attention_tasks:?}"
    );
    server.abort();
    forge_server.abort();
}

#[tokio::test]
async fn terminal_shard_with_foreign_thread_binding_parks_once_without_retrying() {
    let (_home, service, ids) = fixture(1, 1, 1, false).await;
    let id = ids[0].clone();
    let project = service.fixture().clone();
    let worker = Box::pin(cancel_shard_with_worker(&service, &id)).await;

    // Put the shard's worker thread on a genuinely foreign project and checkout.
    service.host.fixture_held_shell(&json!({
        "kind": "snapshot",
        "snapshot": {
            "snapshotSequence": 5,
            "projects": [{"id": project.host_project, "workspaceRoot": project.checkout}],
            "threads": [{
                "id": worker,
                "projectId": "foreign-project",
                "worktreePath": "/foreign/ns-other",
                "branch": "ns-other",
                "updatedAt": "2026-12-07T10:00:00Z",
                "status": "idle",
                "activeRunId": null,
                "pendingRuntimeRequest": null,
                "pendingBackgroundTasks": []
            }],
            "archivedThreads": []
        }
    }));

    {
        let mut state = service.state.lock().await;
        state.schedule.wake(
            &id,
            tokio::time::Instant::now(),
            crate::schedule::Priority::Closeout,
        );
    }
    let outcomes = service.pass().await.unwrap();
    assert!(outcomes.iter().any(|outcome| {
        outcome.task == id
            && matches!(
                outcome.result,
                Err(ServiceError::Host(nucleus_hosts::HostError::Binding(_)))
            )
    }));

    let mut state = service.state.lock().await;
    assert_eq!(
        state.wait_reason(&id),
        Some(WaitReason::ParentBindingBlocked)
    );
    assert!(matches!(
        state.wait_detail(&id),
        Some(crate::WaitDetail::Archive(message))
            if message.contains("the host thread does not match the configured project and checkout")
                && message.contains(".rs:")
    ));
    let shard_row = service.lookup(&state, &id).unwrap();
    let parent_row = service.lookup(&state, PARENT).unwrap();
    assert_eq!(shard_row.task.phase(), Phase::Cancelled);
    assert_eq!(parent_row.task.phase(), Phase::Cancelled);
    assert_eq!(
        state.task_attention(&shard_row).unwrap(),
        crate::attention::TaskAttention::Attention
    );
    assert_eq!(
        state.task_attention(&parent_row).unwrap(),
        crate::attention::TaskAttention::Attention
    );
    let shards = crate::batch::shards(&state, PARENT).unwrap();
    assert_eq!(shards.len(), 1);
    assert_eq!(
        serde_json::to_value(&shards[0]).unwrap()["waitReason"],
        "parent_binding_blocked"
    );
    // Parked: due() is None and subsequent archive scans do not re-wake it.
    assert_eq!(state.schedule.due(&id), None);
    let crate::State {
        store,
        schedule,
        capacity_waiters,
        ..
    } = &mut *state;
    schedule.seed(
        store,
        tokio::time::Instant::now() + std::time::Duration::from_mins(2),
        capacity_waiters,
    );
    assert_eq!(schedule.due(&id), None);
    drop(state);

    let attention_tasks = mcp_attention_tasks(&service).await;
    let listed = attention_tasks
        .iter()
        .find(|task| task["identity"]["id"] == PARENT)
        .unwrap_or_else(|| {
            panic!("blocked terminal batch should appear in attention_list: {attention_tasks:?}")
        });
    assert_eq!(listed["phase"], "cancelled");
    assert_eq!(listed["attention"], "attention");
}

#[derive(Clone, Copy, Debug)]
enum ShardChild {
    Unprepared,
    OtherParent,
    OtherWorktree,
}

struct UnpreparedShard {
    _home: tempfile::TempDir,
    service: Service,
    id: String,
    child: String,
    archived: std::sync::Arc<std::sync::atomic::AtomicBool>,
    servers: [tokio::task::JoinHandle<()>; 2],
}

impl UnpreparedShard {
    async fn pass(&self) -> Result<Action, ServiceError> {
        self.service.state.lock().await.schedule.wake(
            &self.id,
            tokio::time::Instant::now(),
            crate::schedule::Priority::Closeout,
        );
        self.service
            .pass()
            .await
            .unwrap()
            .into_iter()
            .find(|outcome| outcome.task == self.id)
            .expect("the shard should be due")
            .result
    }

    fn abort(&self) {
        for server in &self.servers {
            server.abort();
        }
    }
}

fn leave_unprepared(child: ShardChild, parent: &serde_json::Value, role: &mut serde_json::Value) {
    let recorded_parent = match child {
        ShardChild::OtherParent => json!("thread:nucleus-another-parent"),
        _ => parent["id"].clone(),
    };
    role["worktreePath"] = match child {
        ShardChild::OtherWorktree => json!("/foreign/checkout"),
        _ => serde_json::Value::Null,
    };
    role["branch"] = serde_json::Value::Null;
    role["status"] = json!("interrupted");
    role["activeRunId"] = serde_json::Value::Null;
    role["latestRunId"] = json!("native-run-1");
    role["parentThreadId"] = recorded_parent.clone();
    role["lineage"] = json!({
        "parentThreadId": recorded_parent, "rootThreadId": recorded_parent,
        "relationshipToParent": "subagent"
    });
}

async fn unprepared_shard_host(
    parent: serde_json::Value,
    role: serde_json::Value,
    message: String,
    archived: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (nucleus_hosts::T3, tokio::task::JoinHandle<()>) {
    use std::sync::atomic::Ordering;

    crate::tests::native_fixture_with_traffic(
        move |request| {
            let mut child = role.clone();
            if archived.load(Ordering::SeqCst) {
                child["archivedAt"] = json!("2026-12-08T09:00:00Z");
            }
            let value = match request["tag"].as_str() {
                Some("orchestration.getArchivedShellSnapshot") => {
                    let mut threads = vec![parent.clone()];
                    if archived.load(Ordering::SeqCst) {
                        threads.push(child);
                    }
                    json!({"snapshotSequence": 10, "threads": threads})
                }
                Some("orchestration.dispatchCommand") => {
                    assert_eq!(request["payload"]["type"], "thread.archive");
                    assert_eq!(request["payload"]["threadId"], child["id"]);
                    archived.store(true, Ordering::SeqCst);
                    json!({"sequence": 10})
                }
                Some("orchestration.subscribeThread") => {
                    let thread = &request["payload"]["threadId"];
                    if thread == &parent["id"] {
                        return legacy_thread_projection(request, &parent, &[]);
                    }
                    if thread != &child["id"] {
                        return missing_thread_reply(request);
                    }
                    return json!({"_tag": "Chunk", "requestId": request["id"], "values": [{
                        "kind": "snapshot", "snapshotSequence": 6, "projection": {
                            "thread": child, "runtimeRequests": [],
                            "messages": [{"id": message, "runId": "native-run-1"}],
                            "runs": [{"id": "native-run-1", "status": "interrupted",
                                "requestMessageId": message}]
                        }
                    }, {"kind": "synchronized"}]});
                }
                other => panic!("unexpected T3 RPC: {other:?}"),
            };
            json!({"_tag": "Exit", "requestId": request["id"],
                "exit": {"_tag": "Success", "value": value}})
        },
        None,
    )
    .await
}

// A shard run delegated under the batch parent with a workspace strategy, whose
// child T3 never prepared: the launch project and parent, no worktree or branch,
// and an interrupted turn. The batch parent is archived.
async fn unprepared_shard(child: ShardChild, moved: bool, cancel: bool) -> UnpreparedShard {
    use std::{
        os::unix::fs::PermissionsExt,
        sync::{Arc, atomic::AtomicBool},
    };

    let (home, mut service, ids) = fixture(1, 1, 1, false).await;
    let id = ids[0].clone();
    let project = service.fixture().clone();
    let (forge, forge_server) = super::tests::publish_checkout_forge(project.start.clone()).await;
    service.forge = forge;
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&project.checkout, REPOSITORY, &id)
        .unwrap();
    checkout.allocate(&project.start).unwrap();
    // The process census requires the private modes a live shard checkout has.
    for path in [checkout.path(), checkout.path().parent().unwrap()] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let sent_at = now_ms() - nucleus_hosts::LATE_REPLY_MS;
    let (mut parent, mut role) = if cancel {
        cancel_shard_with_legacy_run(&service, &id, sent_at).await
    } else {
        let (_, _, parent, role) = reserve_revoked_legacy_shard_run(&service, &id, sent_at).await;
        (parent, role)
    };
    let instance = service
        .task(&id)
        .await
        .unwrap()
        .task
        .run()
        .unwrap()
        .launch()
        .instance
        .clone();
    // A sent run keeps its scratch directory, and the process census reads it.
    let scratch = service.storage.scratch().path().join(&id).join(&instance);
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o700)).unwrap();
    parent["archivedAt"] = json!("2026-12-07T22:07:35Z");
    leave_unprepared(child, &parent, &mut role);
    let host_project = if moved {
        move_repository_to_another_project(&service, "moved-host-project").await;
        "moved-host-project".to_owned()
    } else {
        project.host_project.clone()
    };
    let message = format!("message:delegated-task:{instance}");
    let archived = Arc::new(AtomicBool::new(false));
    let (native, server) =
        unprepared_shard_host(parent, role.clone(), message, archived.clone()).await;
    native.fixture_held_shell(&json!({"kind": "snapshot", "snapshot": {
        "snapshotSequence": 6,
        "projects": [{"id": host_project, "workspaceRoot": project.checkout}],
        "threads": [role], "archivedThreads": []
    }}));
    service.host = native.with_quiet_fixture_processes();
    UnpreparedShard {
        _home: home,
        service,
        id,
        child: role["id"].as_str().unwrap().to_owned(),
        archived,
        servers: [server, forge_server],
    }
}

#[tokio::test]
async fn cancelled_shard_settles_with_its_own_unprepared_child() {
    for moved in [false, true] {
        let shard = Box::pin(unprepared_shard(ShardChild::Unprepared, moved, true)).await;
        // Stop the run, then archive the child with no run left on the task.
        assert_eq!(
            shard.pass().await.unwrap(),
            Action::Advance(Phase::Cancelled),
            "moved={moved}"
        );
        assert!(
            shard
                .service
                .task(&shard.id)
                .await
                .unwrap()
                .task
                .run()
                .is_none()
        );
        assert_eq!(
            shard.pass().await.unwrap(),
            Action::Wait(WaitReason::Stopping),
            "moved={moved}"
        );
        assert!(shard.archived.load(std::sync::atomic::Ordering::SeqCst));
        shard.service.host.fixture_held_shell(
            &json!({"kind": "thread.removed", "sequence": 10, "threadId": shard.child}),
        );
        // Retirement then reads the archived child and removes the checkout.
        assert_eq!(
            shard.pass().await.unwrap(),
            Action::Nothing,
            "moved={moved}"
        );
        assert!(
            !nucleus_work::checkout_path(
                shard.service.storage.work().path(),
                REPOSITORY,
                &shard.id
            )
            .exists()
        );
        Box::pin(assert_cancelled_batch_settled_without_attention(
            &shard.service,
            &shard.id,
        ))
        .await;
        shard.abort();
    }
}

#[tokio::test]
async fn unprepared_child_rule_refuses_other_threads_and_live_tasks() {
    for (child, cancel) in [
        (ShardChild::OtherParent, true),
        (ShardChild::OtherWorktree, true),
        (ShardChild::Unprepared, false),
    ] {
        let shard = Box::pin(unprepared_shard(child, false, cancel)).await;
        let outcome = shard.pass().await;
        assert!(
            matches!(outcome, Err(ServiceError::Host(HostError::Binding(_)))),
            "{child:?} cancel={cancel}: {outcome:?}"
        );
        assert!(
            shard
                .service
                .task(&shard.id)
                .await
                .unwrap()
                .task
                .run()
                .is_some()
        );
        shard.abort();
    }
}

async fn prepare_unreported_wave<'a>(
    service: &'a Service,
    id: &str,
) -> (
    nucleus_work::Worktrees<'a>,
    TaskRow,
    nucleus_store::batch::Execution,
    Observation,
    Head,
    std::path::PathBuf,
) {
    let project = service.fixture();
    let work = service.worktrees();
    let checkout = work.checkout(&project.checkout, REPOSITORY, id).unwrap();
    checkout.allocate(&project.start).unwrap();
    let _ = reserve_wave(service, id, &checkout, true).await;
    std::fs::write(checkout.path().join("wave.txt"), "work\n").unwrap();
    git(checkout.path(), &["add", "wave.txt"]);
    git(
        checkout.path(),
        &["commit", "-m", "Wave work without trailer"],
    );
    let head: Head = git(checkout.path(), &["rev-parse", "HEAD"])
        .parse()
        .unwrap();
    let row = service.task(id).await.unwrap();
    let scratch = row
        .task
        .run()
        .unwrap()
        .launch()
        .scratch
        .as_deref()
        .unwrap()
        .to_path_buf();
    let mut revoked = row.task.clone();
    revoked.revoke_run();
    let revoked_row = service
        .save(&row, revoked, &event("fixture_wave_stop"))
        .await
        .unwrap();
    let observation = Observation {
        host: Observed::Known(Host::Current {
            instance: revoked_row.task.run().unwrap().launch().instance.clone(),
            state: RunState::Ended,
        }),
        forge: Observed::Known(Forge::Absent),
        workspace: Observed::Unknown,
    };
    let shard = service.batch_execution(id).await.unwrap().unwrap();
    drop(checkout);
    (work, revoked_row, shard, observation, head, scratch)
}

#[tokio::test]
async fn wave_checkpoint_recovery_applies_present_checkpoint() {
    let (_home, service, ids) = fixture(1, 2, 2, false).await;
    let id = ids[0].clone();
    let (work, row, shard, observation, head, scratch) =
        Box::pin(prepare_unreported_wave(&service, &id)).await;
    let project = service.fixture();
    let checkout = work.checkout(&project.checkout, REPOSITORY, &id).unwrap();
    std::fs::write(
        scratch.join("wave-checkpoint.json"),
        serde_json::to_vec(&json!({
            "head": head.as_str(),
            "task": PARENT,
            "shard": 0,
            "wave": 1,
            "done": ["item-0", "item-1"],
            "skipped": [],
            "failed": [],
        }))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        service
            .settle_batch_wave(&row, &shard, &checkout, observation, RunState::Ended)
            .await
            .unwrap(),
        Action::Advance(Phase::Working)
    );
    let state = service.state.lock().await;
    let items = state.store.batch_items(PARENT, 0).unwrap();
    assert_eq!(
        items
            .iter()
            .map(|item| item.state.as_str())
            .collect::<Vec<_>>(),
        ["done", "done"]
    );
}

#[tokio::test]
async fn wave_checkpoint_recovery_ignores_missing_and_unreadable_checkpoints() {
    for case in ["missing", "malformed_json", "directory"] {
        let (_home, service, ids) = fixture(1, 2, 2, false).await;
        let id = ids[0].clone();
        let (work, row, shard, observation, _head, scratch) =
            Box::pin(prepare_unreported_wave(&service, &id)).await;
        let project = service.fixture();
        let checkout = work.checkout(&project.checkout, REPOSITORY, &id).unwrap();
        let checkpoint_path = scratch.join("wave-checkpoint.json");
        match case {
            "missing" => assert!(!checkpoint_path.exists()),
            "malformed_json" => std::fs::write(&checkpoint_path, b"{not valid json").unwrap(),
            "directory" => std::fs::create_dir(&checkpoint_path).unwrap(),
            _ => unreachable!(),
        }
        assert_eq!(
            service
                .settle_batch_wave(&row, &shard, &checkout, observation, RunState::Ended)
                .await
                .unwrap(),
            Action::Advance(Phase::Working),
            "case={case}"
        );
        let state = service.state.lock().await;
        let items = state.store.batch_items(PARENT, 0).unwrap();
        assert_eq!(
            items
                .iter()
                .map(|item| item.state.as_str())
                .collect::<Vec<_>>(),
            ["leased", "leased"],
            "case={case}"
        );
        assert!(
            state
                .store
                .batch_execution(&id)
                .unwrap()
                .unwrap()
                .resume_wave,
            "case={case}"
        );
    }
}

#[tokio::test]
async fn wave_checkpoint_read_goes_through_the_volume_gate() {
    // Slow volume: holding the volume gate on "reading wave checkpoint" times out through
    // the volume gate instead of stalling the pass.
    {
        let (_home, service, ids) = fixture(1, 2, 2, false).await;
        let id = ids[0].clone();
        let (work, row, shard, observation, _head, _scratch) =
            Box::pin(prepare_unreported_wave(&service, &id)).await;
        let project = service.fixture();
        let checkout = work.checkout(&project.checkout, REPOSITORY, &id).unwrap();
        let (entered, release) = service.volume.gates.install(&id, "reading wave checkpoint");
        service.volume.gates.tighten(
            &id,
            "reading wave checkpoint",
            std::time::Duration::from_millis(50),
            entered,
        );
        let outcome = service
            .settle_batch_wave(&row, &shard, &checkout, observation, RunState::Ended)
            .await;
        let _ = release.send(());
        assert!(
            matches!(
                outcome,
                Err(ServiceError::Workspace(nucleus_work::WorkError::Storage(
                    nucleus_store::StorageError::VolumeUnavailable
                )))
            ),
            "expected volume unavailable timeout from wave checkpoint read, got {outcome:?}"
        );
    }

    // Missing scratch volume: when the scratch root cannot be verified, an absent checkpoint
    // surfaces as a storage/volume error rather than silently settling as missing.
    {
        let (_home, service, ids) = fixture(1, 2, 2, false).await;
        let id = ids[0].clone();
        let (work, row, shard, observation, _head, _scratch) =
            Box::pin(prepare_unreported_wave(&service, &id)).await;
        let project = service.fixture();
        let checkout = work.checkout(&project.checkout, REPOSITORY, &id).unwrap();
        std::fs::remove_dir_all(service.storage.scratch().path()).unwrap();
        let outcome = service
            .settle_batch_wave(&row, &shard, &checkout, observation, RunState::Ended)
            .await;
        assert!(
            matches!(
                outcome,
                Err(ServiceError::Workspace(nucleus_work::WorkError::Storage(_)))
            ),
            "expected storage error when scratch root is missing, got {outcome:?}"
        );
    }
}
