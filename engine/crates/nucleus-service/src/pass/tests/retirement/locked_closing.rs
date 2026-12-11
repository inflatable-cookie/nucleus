use std::os::unix::fs::MetadataExt as _;

use axum::body::{Body, to_bytes};
use tower::ServiceExt as _;

use super::*;

mod dirty;

const ID: &str = "closing";
const SOURCE: &str = "published source\n";
const LOCK_REASON: &str = "synthetic retention";
const PLANNER: &str = "closing-planner";
const KEY: [u8; 32] = [39; 32];

async fn closing_fixture() -> MergedCloseout {
    let fixture = MergedCloseout::with_source(ID, Some(SOURCE)).await;
    let repo = fixture.service.fixture().checkout;
    git(
        &repo,
        &[
            "push",
            "origin",
            "HEAD:refs/heads/main",
            "HEAD:refs/heads/ns-closing",
        ],
    );
    let remote = fixture.home.path().join("remote.git");
    let head = git(&fixture.checkout_path, &["rev-parse", "HEAD"]);
    for branch in ["refs/heads/main", "refs/heads/ns-closing"] {
        assert_eq!(git(&remote, &["rev-parse", branch]), head);
    }
    assert_eq!(fixture.row.task.phase(), Phase::Closing);
    assert_eq!(fixture.row.task.pull_request().unwrap().head.as_str(), head);
    assert!(
        git(
            &fixture.checkout_path,
            &["status", "--porcelain", "--untracked-files=all"]
        )
        .is_empty()
    );
    fixture.publish(1, |_| ());
    fixture
}

fn lock(fixture: &MergedCloseout, reason: &str) -> PathBuf {
    let repo = fixture.service.fixture().checkout;
    git(
        &repo,
        &[
            "worktree",
            "lock",
            "--reason",
            reason,
            fixture.checkout_path.to_str().unwrap(),
        ],
    );
    assert!(git(&repo, &["worktree", "list", "--porcelain"]).contains(&format!("locked {reason}")));
    PathBuf::from(git(
        &fixture.checkout_path,
        &["rev-parse", "--absolute-git-dir"],
    ))
}

fn unlock(fixture: &MergedCloseout) {
    git(
        &fixture.service.fixture().checkout,
        &[
            "worktree",
            "unlock",
            fixture.checkout_path.to_str().unwrap(),
        ],
    );
}

async fn scheduled(fixture: &MergedCloseout) -> Result<Action, ServiceError> {
    closeout_pass(&fixture.service).await
}

async fn closeout_pass(service: &Service) -> Result<Action, ServiceError> {
    service
        .state
        .lock()
        .await
        .schedule
        .wake(ID, tokio::time::Instant::now(), Priority::Closeout);
    task_pass(service).await
}

async fn due_pass(fixture: &MergedCloseout) -> Result<Action, ServiceError> {
    task_pass(&fixture.service).await
}

async fn task_pass(service: &Service) -> Result<Action, ServiceError> {
    service
        .pass()
        .await
        .unwrap()
        .into_iter()
        .find(|outcome| outcome.task == ID)
        .unwrap()
        .result
}

async fn cleanup_record(fixture: &MergedCloseout) -> Option<nucleus_store::CleanupRecord> {
    fixture
        .service
        .state
        .lock()
        .await
        .store
        .checkout_cleanup(ID)
        .unwrap()
}

async fn stop_servers(fixture: MergedCloseout) {
    for server in fixture.servers {
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}

async fn archived_roles(fixture: &mut MergedCloseout, done: &TaskRow) -> Value {
    let roles = archived_checkout_rows(&fixture.binding, &done.task);
    let project = fixture.binding.project_id.clone();
    let shell = json!({"kind":"snapshot","snapshot":{
        "snapshotSequence":1,
        "projects":[{"id":project,"workspaceRoot":fixture.project_root}],
        "threads":[], "archivedThreads":roles
    }});
    let (host, server) = native_fixture(move |request| {
        if request["tag"] == "orchestration.getArchivedShellSnapshot" {
            return archive_snapshot_reply(request, 1, &roles);
        }
        if request["tag"] == "orchestration.dispatchCommand" {
            return json!({
                "_tag": "Exit",
                "requestId": request["id"],
                "exit": {"_tag": "Success", "value": {"sequence": 17}}
            });
        }
        assert_eq!(request["tag"], "orchestration.subscribeThread");
        assert_eq!(request["payload"]["threadId"], PLANNER);
        json!({"_tag":"Chunk","requestId":request["id"],"values":[
            {"kind":"snapshot","snapshotSequence":1,"projection":{
                "thread":{"id":PLANNER,"projectId":project,"archivedAt":null},
                "runs":[],
                "messages":[]
            }},
            {"kind":"synchronized"}
        ]})
    })
    .await;
    host.fixture_held_shell(&shell);
    fixture.service.host = host;
    fixture.servers.push(server);
    shell
}

async fn cleanup_wire(fixture: MergedCloseout) -> (MergedCloseout, Value, Value) {
    planner_cleanup(fixture, None).await
}

async fn planner_cleanup(
    mut fixture: MergedCloseout,
    disposition: Option<Value>,
) -> (MergedCloseout, Value, Value) {
    let service = Arc::new(fixture.service);
    let api = crate::router_with_t3_callers(service.clone(), [], Some(KEY));
    let request = |method, path, body| {
        axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:9")
            .header("authorization", format!("Bearer {}", hex::encode(KEY)))
            .header("x-nucleus-t3-caller", PLANNER)
            .header("content-type", "application/json")
            .body(body)
            .unwrap()
    };
    let response = api
        .clone()
        .oneshot(request("POST", "/v1/planning/claim", Body::empty()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    if let Some(disposition) = disposition {
        let response = api
            .clone()
            .oneshot(request(
                "POST",
                "/v1/planner/tasks/closing/checkout-cleanup",
                Body::from(disposition.to_string()),
            ))
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        assert_eq!(
            parts.status,
            StatusCode::OK,
            "{:?}",
            to_bytes(body, 1024 * 1024).await.unwrap()
        );
    }
    let mut read = Vec::new();
    for path in [
        "/v1/planner/checkout-cleanup",
        "/v1/planner/tasks/closing/checkout-cleanup",
    ] {
        let response = api
            .clone()
            .oneshot(request("GET", path, Body::empty()))
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let json: Value =
            serde_json::from_slice(&to_bytes(body, 1024 * 1024).await.unwrap()).unwrap();
        assert_eq!(parts.status, StatusCode::OK, "{json}");
        read.push(json);
    }
    drop(api);
    fixture.service = Arc::into_inner(service).expect("all planner requests have finished");
    let [list, detail] = <[_; 2]>::try_from(read).unwrap();
    (fixture, list, detail)
}

#[tokio::test]
async fn locked_closing_commits_one_obligation_and_settles_after_unlock() {
    let mut fixture = closing_fixture().await;
    let admin = lock(&fixture, LOCK_REASON);
    let checkout_inode = fs::metadata(&fixture.checkout_path).unwrap().ino();
    let repo = fixture.service.fixture().checkout;
    let registration = git(&repo, &["worktree", "list", "--porcelain"]);
    let prior_history = fixture.service.history(ID, None, 100).await.unwrap();
    let outcome = scheduled(&fixture).await;
    assert!(
        matches!(
            outcome,
            Ok(Action::Close {
                workspace: CloseWorkspace::Retain,
                ..
            })
        ),
        "{outcome:?}"
    );
    let done = fixture.service.task(ID).await.unwrap();
    assert_eq!(done.task.phase(), Phase::Done);
    assert_eq!(done.version, fixture.row.version + 1);
    let opening = cleanup_record(&fixture).await.unwrap();
    assert_eq!(opening.object.unwrap().inode, checkout_inode);

    let shell = archived_roles(&mut fixture, &done).await;
    let (fixture, list, detail) = cleanup_wire(fixture).await;
    assert_eq!(list, json!([detail]));
    assert_eq!(detail["obligationId"], opening.id);
    assert_eq!(detail["reason"], "The Git worktree is locked.");
    assert_eq!(detail["checkout"], fixture.checkout_path.to_str().unwrap());
    assert!(detail.get("resolution").is_none() && detail.get("object").is_none());

    let fixture = fixture.restart().await;
    fixture.service.host.fixture_held_shell(&shell);
    for _ in 0..2 {
        let outcome = scheduled(&fixture).await;
        assert!(
            matches!(outcome, Err(ServiceError::CheckoutRetained(_))),
            "{outcome:?}"
        );
    }
    let (fixture, list, reopened) = cleanup_wire(fixture).await;
    assert_eq!(list, json!([detail]));
    assert_eq!(reopened, detail);
    assert_eq!(fixture.service.task(ID).await.unwrap(), done);
    assert_eq!(
        fs::metadata(&fixture.checkout_path).unwrap().ino(),
        checkout_inode
    );
    assert_eq!(
        git(&repo, &["worktree", "list", "--porcelain"]),
        registration
    );
    assert_eq!(
        fs::read_to_string(fixture.checkout_path.join("source")).unwrap(),
        SOURCE
    );
    assert_eq!(
        fs::read_to_string(admin.join("locked")).unwrap().trim_end(),
        LOCK_REASON
    );
    assert!(
        !fixture
            .service
            .storage
            .work()
            .path()
            .join(".trash")
            .exists()
    );

    unlock(&fixture);
    assert_eq!(scheduled(&fixture).await.unwrap(), Action::Nothing);
    assert!(!fixture.checkout_path.exists());
    assert!(!admin.exists());
    let trash = fixture.service.storage.work().path().join(".trash");
    let entry = fs::read_dir(trash).unwrap().next().unwrap().unwrap().path();
    assert_eq!(
        nucleus_work::trash_cleanup_obligation(&entry),
        Some(opening.id)
    );
    let moved = entry.join("checkout");
    assert_eq!(fs::metadata(&moved).unwrap().ino(), checkout_inode);
    assert_eq!(fs::read_to_string(moved.join("source")).unwrap(), SOURCE);
    let (fixture, list, settled) = cleanup_wire(fixture).await;
    assert_eq!(list, json!([]));
    assert_eq!(settled["obligationId"], opening.id);
    assert_eq!(settled["resolution"], json!({"source":"automatic"}));
    let history = fixture.service.history(ID, None, 100).await.unwrap();
    assert!(history.ends_with(&prior_history));
    for kind in [
        "checkout_cleanup_opened",
        "checkout_cleanup_resolved",
        "closed_checkout_retained",
    ] {
        assert_eq!(
            history
                .iter()
                .filter(|event| event.content.kind == kind)
                .count(),
            1
        );
    }
    stop_servers(fixture).await;
}

#[tokio::test]
async fn unlocked_closing_retires_normally_and_terminal_lock_uses_same_obligation() {
    let mut fixture = closing_fixture().await;
    let repo = fixture.service.fixture().checkout;
    let outcome = scheduled(&fixture).await;
    assert!(
        matches!(
            outcome,
            Ok(Action::Close {
                workspace: CloseWorkspace::RemoveClean { .. },
                ..
            })
        ),
        "{outcome:?}"
    );
    let done = fixture.service.task(ID).await.unwrap();
    assert_eq!(done.task.phase(), Phase::Done);
    assert!(!fixture.checkout_path.exists());
    assert!(!git(&repo, &["worktree", "list", "--porcelain"]).contains("ns-closing"));
    assert!(cleanup_record(&fixture).await.is_none());

    // Re-create the exact published worktree before terminal housekeeping.
    git(
        &repo,
        &[
            "worktree",
            "add",
            fixture.checkout_path.to_str().unwrap(),
            "ns-closing",
        ],
    );
    let admin = lock(&fixture, LOCK_REASON);
    archived_roles(&mut fixture, &done).await;
    assert!(matches!(
        scheduled(&fixture).await,
        Err(ServiceError::CheckoutRetained(_))
    ));
    let (fixture, list, detail) = cleanup_wire(fixture).await;
    assert_eq!(list, json!([detail]));
    assert_eq!(detail["reason"], "The Git worktree is locked.");
    assert_eq!(fixture.service.task(ID).await.unwrap(), done);
    assert!(admin.join("locked").is_file());
    stop_servers(fixture).await;
}

async fn no_handoff(fixture: &MergedCloseout, admin: &Path) {
    let state = fixture.service.state.lock().await;
    assert_eq!(fixture.service.lookup(&state, ID).unwrap(), fixture.row);
    assert!(state.store.checkout_cleanup(ID).unwrap().is_none());
    assert!(state.store.pending_checkout_cleanup().unwrap().is_empty());
    assert!(admin.join("locked").is_file());
    assert_eq!(
        fs::read_to_string(fixture.checkout_path.join("source")).unwrap(),
        SOURCE
    );
}

#[tokio::test]
async fn locked_closing_refuses_unverified_merge_head_and_foreign_git_custody() {
    for different_head in [true, false] {
        let mut fixture = closing_fixture().await;
        let admin = lock(&fixture, LOCK_REASON);
        if different_head {
            let other = "b".repeat(40).parse().unwrap();
            let (forge, server) = merged_closeout_forge(&other).await;
            fixture.service.forge = forge;
            fixture.servers.push(server);
        } else {
            git(&fixture.checkout_path, &["checkout", "--detach"]);
        }
        let outcome = scheduled(&fixture).await;
        if different_head {
            assert!(
                matches!(outcome, Err(ServiceError::Forge(_))),
                "{outcome:?}"
            );
        } else {
            assert!(
                matches!(
                    outcome,
                    Err(ServiceError::Workspace(WorkError::WrongCheckout))
                ),
                "{outcome:?}"
            );
        }
        no_handoff(&fixture, &admin).await;
        stop_servers(fixture).await;
    }
}

#[tokio::test]
async fn stop_after_locked_checkout_proof_prevents_the_handoff() {
    let mut fixture = closing_fixture().await;
    let admin = lock(&fixture, LOCK_REASON);
    let git_root = fixture.home.path().join("locked-commit-gate");
    fs::create_dir(&git_root).unwrap();
    fixture.service.git = LocalGit(git_root.clone());
    let checkpoint = ReleaseGit(git_gate::install(git_root));
    checkpoint.0.only.set("locked-checkout").unwrap();
    let stop = async {
        checkpoint.wait_for_call(1).await;
        change_retirement_dispatch(&fixture.service, DispatchMode::Stopped).await;
        checkpoint.0.release();
    };
    let (outcome, ()) = tokio::join!(scheduled(&fixture), stop);
    assert_eq!(outcome.unwrap(), Action::Wait(WaitReason::Stopping));
    no_handoff(&fixture, &admin).await;

    let fixture = fixture.restart().await;
    fixture.publish(2, |_| ());
    no_handoff(&fixture, &admin).await;
    change_retirement_dispatch(&fixture.service, DispatchMode::Running).await;
    assert!(matches!(
        scheduled(&fixture).await,
        Ok(Action::Close {
            workspace: CloseWorkspace::Retain,
            ..
        })
    ));
    assert!(cleanup_record(&fixture).await.is_some());
    stop_servers(fixture).await;
}

#[tokio::test]
async fn initializing_lock_stays_on_retry_and_unlock_recheck() {
    let fixture = closing_fixture().await;
    let admin = lock(&fixture, "initializing");
    assert!(matches!(
        scheduled(&fixture).await,
        Err(ServiceError::Workspace(WorkError::Initializing))
    ));
    let due = fixture.service.state.lock().await.schedule.due(ID).unwrap();
    tokio::time::sleep_until(due).await;
    assert!(matches!(
        due_pass(&fixture).await,
        Err(ServiceError::Workspace(WorkError::Initializing))
    ));
    no_handoff(&fixture, &admin).await;
    {
        let state = fixture.service.state.lock().await;
        assert_eq!(state.wait_reason(ID), Some(WaitReason::WorkspaceBlocked));
        assert!(state.recheckable(&fixture.row.task));
    }
    unlock(&fixture);
    fixture
        .service
        .recheck(
            ID,
            fixture.row.version,
            &Authority::Operator {
                actor: "fixture".into(),
            },
            None,
            &crate::ControllerScope::default(),
        )
        .await
        .unwrap();
    assert!(matches!(
        due_pass(&fixture).await,
        Ok(Action::Close {
            workspace: CloseWorkspace::RemoveClean { .. },
            ..
        })
    ));
    assert_eq!(
        fixture.service.task(ID).await.unwrap().task.phase(),
        Phase::Done
    );
    assert!(!admin.exists());
    assert!(cleanup_record(&fixture).await.is_none());
    stop_servers(fixture).await;
}
