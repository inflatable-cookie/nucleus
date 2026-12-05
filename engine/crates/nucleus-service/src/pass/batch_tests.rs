use std::{os::unix::fs::PermissionsExt, sync::atomic::AtomicUsize};

use nucleus_core::{
    Entry, Identity,
    batch::{ItemReason, Manifest, ShardPhase, WaveComplete},
    profiles::BatchPolicy,
};
use nucleus_forge::GitHub;
use nucleus_store::{DispatchSettings, Store, TaskAdmissionFacts, batch::Admission};
use serde_json::json;

use super::*;
use crate::tests::{Due, REPOSITORY, create_fixture_commit, git, registry_fixture};

const PARENT: &str = "t-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

async fn fixture(
    shards: u32,
    wave_size: u32,
    items: usize,
    heavy: bool,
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
        rotate_every_waves: Some(1),
        ..BatchPolicy::default()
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
            &scratch,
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
async fn failures_from_a_prior_wave_block_unchanged_shard_closeout() {
    let (_home, service, ids) = fixture(1, 1, 2, false).await;
    let project = service.fixture();
    let work = service.worktrees();
    let id = &ids[0];
    let checkout = work.checkout(&project.checkout, REPOSITORY, id).unwrap();
    checkout.allocate(&project.start).unwrap();

    for (wave, expected) in [(1, Phase::Working), (2, Phase::Blocked)] {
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
            Action::Advance(expected)
        );
    }

    service.state.lock().await.store = Store::open(&service.storage).unwrap();
    let row = service.task(id).await.unwrap();
    assert_eq!(row.task.phase(), Phase::Blocked);
    assert!(row.task.run().is_none() && row.task.pull_request().is_none());
    assert_eq!(checkout.observe().unwrap(), Workspace::Clean(project.start));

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
    assert_eq!(next["phase"], "blocked");
    assert_eq!(next["attention"], "attention");
    assert!(
        next["waitDetail"]
            .as_str()
            .unwrap()
            .contains("1 total, starting with item-0")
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
    if let Some(thread) = task.threads().get(Role::Worker).filter(|_| pr.is_none()) {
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
    let artifacts = if pr.is_none() {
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
                &scratch,
                &ticket,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(assignment.assignment.text.contains("one non-draft PR"));
        (assignment.assignment.size, Some(assignment.artifact))
    } else {
        (
            crate::prompt::batch_assignment("fixture review".into()).size,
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
                    summary: "Updated fixture".into(),
                }),
            )
            .await
            .unwrap();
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
