use serde_json::Value;

use super::*;
use crate::project::{LocalGit, git_gate};
use crate::tests::archive_snapshot_reply;

struct ReleaseGit(Arc<git_gate::Gate>);

impl Drop for ReleaseGit {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[tokio::test]
async fn retirement_refuses_a_dispatch_stop_after_admission() {
    interrupted_retirement(Interruption::DispatchStop).await;
}

#[tokio::test]
async fn retirement_refuses_a_role_start_after_admission() {
    interrupted_retirement(Interruption::RoleStart).await;
}

#[tokio::test]
async fn retirement_refuses_an_archive_change_after_admission() {
    interrupted_retirement(Interruption::ArchiveChange).await;
}

#[tokio::test]
async fn retirement_refuses_a_project_route_change_after_admission() {
    interrupted_retirement(Interruption::RouteChange).await;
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
    let roles = live_checkout_rows(&binding, &row.task);
    service
        .host
        .fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":1,"projects":[],"threads":roles
        }}));
    let gate = ReleaseGit(git_gate::install_after(git_root, 1));
    gate.0.only.set("status").unwrap();
    let _task = service.effect(&row).await.unwrap();
    let _project = service.project_writes.read().await;
    let change = async {
        let entered = tokio::time::timeout(Duration::from_secs(3), async {
            while gate.0.entered.load(Ordering::SeqCst) < 2 {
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
        entered.expect("the retirement Git recheck reached its status call");
    };
    let (result, ()) = tokio::join!(
        service.retire_if_idle(&row.task, &binding, &checkout, Some(head)),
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
                )
                | (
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

fn live_checkout_rows(binding: &Binding, task: &Task) -> Vec<Value> {
    let mut rows = archived_checkout_rows(binding, task);
    for row in &mut rows {
        row["archivedAt"] = Value::Null;
    }
    rows
}

#[tokio::test]
async fn closeout_releases_the_parent_hold_and_rechecks_reported_background_work() {
    let (_home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    let head = service.fixture().start.clone();
    let id = "closing";
    let (mut task, mut observation) = code_task_at_merge(id, &head);
    let (forge, _forge) = merged_closeout_forge(&head).await;
    service.forge = forge;
    let (host, _archive) = empty_archive_fixture(2).await;
    service.host = host;
    let work = service.worktrees();
    let checkout = work
        .checkout(&service.fixture().checkout, REPOSITORY, id)
        .unwrap();
    checkout.allocate(&head).unwrap();
    let route = service.project_for(task.identity()).await.unwrap();
    let binding = route.binding(&checkout).unwrap();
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
            "kind":"snapshot", "snapshot":{"snapshotSequence":sequence,"projects":[],"threads":threads}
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
        .await;
    assert!(
        !service
            .history(&row.task.identity().id, None, 30)
            .await
            .unwrap()
            .iter()
            .any(|event| event.content.kind == "checkout_process_sweep")
    );
    let attempt = || service.retire_if_idle(&row.task, &binding, &checkout, Some(&head));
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
    for prune_first in [true, false] {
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
        if prune_first {
            std::fs::write(base.join("CLAUDE.md"), "leftover").unwrap();
            std::fs::create_dir_all(base.join("apps/web")).unwrap();
            std::fs::write(base.join("apps/web/index.ts"), "export {};").unwrap();
            let status = std::process::Command::new("git")
                .args(["worktree", "prune"])
                .current_dir(&service.fixture().checkout)
                .status()
                .unwrap();
            assert!(status.success());
        }

        assert_eq!(service.archive_done(&row).await.unwrap(), Action::Nothing);
        assert!(!base.exists());
        let trash_dir = service.storage.work().path().join(".trash");
        let trashed: Vec<_> = std::fs::read_dir(&trash_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(trashed.len(), 1);
        assert!(trashed[0].join(".nucleus-trash").is_file());
        if prune_first {
            assert_eq!(
                std::fs::read_to_string(trashed[0].join("checkout/CLAUDE.md")).unwrap(),
                "leftover"
            );
            assert!(trashed[0].join("checkout/apps/web/index.ts").is_file());
        }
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
