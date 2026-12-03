use super::*;
use crate::tests::REGISTERED_PROJECT;

const EDIT: &str = "local tracked changes\n";
const UNTRACKED: &str = "local untracked changes\n";

fn dirty_checkout(path: &Path) {
    fs::write(path.join("source"), EDIT).unwrap();
    fs::write(path.join("notes"), UNTRACKED).unwrap();
    assert_eq!(
        git(path, &["status", "--porcelain", "--untracked-files=all"])
            .lines()
            .collect::<Vec<_>>(),
        [" M source", "?? notes"]
    );
}

fn removal_api(service: &Arc<Service>) -> axum::Router {
    crate::router(
        service.clone(),
        [crate::Controller {
            credential: KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    )
}

async fn removal(api: &axum::Router, digest: Option<&Value>) -> (StatusCode, Value) {
    let request = axum::http::Request::builder()
        .method(if digest.is_some() { "POST" } else { "GET" })
        .uri(format!(
            "/v1/settings/projects/{REGISTERED_PROJECT}/removal"
        ))
        .header("host", "127.0.0.1:9")
        .header("authorization", format!("Bearer {}", hex::encode(KEY)))
        .header("content-type", "application/json")
        .body(digest.map_or_else(Body::empty, |digest| {
            Body::from(json!({"digest": digest, "reason": "Fixture removal"}).to_string())
        }))
        .unwrap();
    let (parts, body) = api.clone().oneshot(request).await.unwrap().into_parts();
    let body = serde_json::from_slice(&to_bytes(body, 1024 * 1024).await.unwrap()).unwrap();
    (parts.status, body)
}

fn close_gate(fixture: &mut MergedCloseout) -> ReleaseGit {
    let git_root = fixture.home.path().join("dirty-close-gate");
    fs::create_dir(&git_root).unwrap();
    fixture.service.git = LocalGit(git_root.clone());
    let gate = ReleaseGit(git_gate::install(git_root));
    gate.0.only.set("dirty-closeout").unwrap();
    gate
}

async fn close_across_removal_barrier(mut fixture: MergedCloseout) -> (MergedCloseout, Value) {
    let gate = close_gate(&mut fixture);
    let service = Arc::new(fixture.service);
    let api = removal_api(&service);
    let (start_retry, retry) = tokio::sync::oneshot::channel();
    let before_commit = async {
        gate.wait_for_call(1).await;
        start_retry.send(()).unwrap();
        let (status, preview) = removal(&api, None).await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(preview["tasks"][0]["taskId"], ID);
        assert_eq!(preview["checkoutCleanups"], json!([]));
        let (status, refusal) = removal(&api, Some(&preview["digest"])).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
        assert!(refusal["error"].as_str().unwrap().contains("open tasks"));
        assert_eq!(service.task(ID).await.unwrap(), fixture.row);
        assert!(
            service
                .state
                .lock()
                .await
                .store
                .checkout_cleanup(ID)
                .unwrap()
                .is_none()
        );
        gate.0.release();
        preview["digest"].clone()
    };
    let competing_close = async {
        retry.await.unwrap();
        service
            .advance(&fixture.row, &service.host.fixture_pass())
            .await
    };
    let (result, stale, competing) =
        tokio::join!(closeout_pass(&service), before_commit, competing_close);
    assert!(
        matches!(
            result,
            Ok(Action::Close {
                workspace: CloseWorkspace::Retain,
                ..
            })
        ),
        "{result:?}"
    );
    assert!(
        matches!(competing, Err(ServiceError::Store(StoreError::StaleTask))),
        "{competing:?}"
    );
    let done = service.task(ID).await.unwrap();
    assert_eq!(done.task.phase(), Phase::Done);
    assert_eq!(done.version, fixture.row.version + 1);
    let (status, preview) = removal(&api, None).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["tasks"], json!([]));
    assert_eq!(preview["checkoutCleanups"][0]["taskId"], ID);
    assert_eq!(preview["checkoutCleanups"].as_array().unwrap().len(), 1);
    for digest in [&stale, &preview["digest"]] {
        let (status, refusal) = removal(&api, Some(digest)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
        assert!(
            refusal["error"]
                .as_str()
                .unwrap()
                .contains("checkout cleanup")
        );
    }
    drop(api);
    fixture.service = Arc::into_inner(service).unwrap_or_else(|| panic!("requests have finished"));
    (fixture, preview)
}

fn assert_retained_files(path: &Path) {
    assert_eq!(fs::read_to_string(path.join("source")).unwrap(), EDIT);
    assert_eq!(fs::read_to_string(path.join("notes")).unwrap(), UNTRACKED);
}

#[derive(Clone, Copy)]
enum Settlement {
    Automatic,
    Planner,
}

async fn settle(
    fixture: MergedCloseout,
    settlement: Settlement,
    obligation: i64,
    inode: u64,
) -> MergedCloseout {
    let (fixture, list, detail) = match settlement {
        Settlement::Automatic => {
            fs::write(fixture.checkout_path.join("source"), SOURCE).unwrap();
            fs::remove_file(fixture.checkout_path.join("notes")).unwrap();
            assert_eq!(scheduled(&fixture).await.unwrap(), Action::Nothing);
            assert!(!fixture.checkout_path.exists());
            let trash = fixture.service.storage.work().path().join(".trash");
            let entry = fs::read_dir(trash).unwrap().next().unwrap().unwrap().path();
            assert_eq!(
                nucleus_work::trash_cleanup_obligation(&entry),
                Some(obligation)
            );
            assert_eq!(fs::metadata(entry.join("checkout")).unwrap().ino(), inode);
            assert_eq!(
                fs::read_to_string(entry.join("checkout/source")).unwrap(),
                SOURCE
            );
            let (fixture, list, detail) = cleanup_wire(fixture).await;
            assert_eq!(detail["resolution"], json!({"source":"automatic"}));
            (fixture, list, detail)
        }
        Settlement::Planner => {
            let retained = fixture.home.path().join("retained-by-planner");
            fs::rename(&fixture.checkout_path, &retained).unwrap();
            let disposition = json!({"outcome":"retained","location":retained});
            let reason = "Moved the local files";
            let (fixture, list, detail) = planner_cleanup(
                fixture,
                Some(json!({
                    "obligationId": obligation, "reason": reason, "disposition": disposition
                })),
            )
            .await;
            assert_eq!(
                detail["resolution"],
                json!({
                    "source":"planner", "actor":PLANNER, "reason":reason, "disposition":disposition
                })
            );
            assert_eq!(fs::metadata(&retained).unwrap().ino(), inode);
            assert_retained_files(&retained);
            (fixture, list, detail)
        }
    };
    assert_eq!(list, json!([]));
    assert_eq!(detail["obligationId"], obligation);
    fixture
}

async fn assert_removal_after_settlement(
    mut fixture: MergedCloseout,
    blocked_digest: &str,
) -> MergedCloseout {
    let service = Arc::new(fixture.service);
    let api = removal_api(&service);
    let (status, refusal) = removal(&api, Some(&json!(blocked_digest))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
    let (status, fresh) = removal(&api, None).await;
    assert_eq!(status, StatusCode::OK, "{fresh}");
    assert_eq!(fresh["tasks"], json!([]));
    assert_eq!(fresh["checkoutCleanups"], json!([]));
    let (status, receipt) = removal(&api, Some(&fresh["digest"])).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(
        removal(&api, Some(&fresh["digest"])).await,
        (status, receipt)
    );
    assert!(
        service
            .state
            .lock()
            .await
            .store
            .task_project_removed(ID)
            .unwrap()
    );
    drop(api);
    fixture.service = Arc::into_inner(service).unwrap_or_else(|| panic!("requests have finished"));
    fixture
}

async fn check_dirty_removal(settlement: Settlement) {
    let fixture = closing_fixture().await;
    dirty_checkout(&fixture.checkout_path);
    let metadata = fs::metadata(&fixture.checkout_path).unwrap();
    let inode = metadata.ino();
    let prior = fixture.service.history(ID, None, 100).await.unwrap();
    let (mut fixture, blocked) = Box::pin(close_across_removal_barrier(fixture)).await;
    let done = fixture.service.task(ID).await.unwrap();
    let shell = archived_roles(&mut fixture, &done).await;

    let fixture = fixture.restart().await;
    fixture.service.host.fixture_held_shell(&shell);
    let opening = cleanup_record(&fixture)
        .await
        .expect("retained close commits its cleanup obligation");
    assert_eq!(
        opening.object,
        Some(CheckoutObject {
            device: metadata.dev(),
            inode,
            created: metadata.created().unwrap(),
        })
    );
    assert_eq!(blocked["checkoutCleanups"][0]["obligationId"], opening.id);
    assert_eq!(fixture.row, done);
    assert_retained_files(&fixture.checkout_path);
    let history = fixture.service.history(ID, None, 100).await.unwrap();
    assert!(history.ends_with(&prior));
    let recent = &history[..history.len() - prior.len()];
    assert_eq!(
        recent
            .iter()
            .map(|event| event.content.kind.as_str())
            .collect::<Vec<_>>(),
        [
            "phase_transition",
            "closed_checkout_retained",
            "entered_done",
            "checkout_cleanup_opened"
        ]
    );
    let close: Value = serde_json::from_str(&recent[1].content.detail).unwrap();
    assert_eq!(close["cleanupObligationId"], opening.id);
    assert_eq!(
        close["mergeCommit"],
        json!(done.task.pull_request().unwrap().head)
    );

    assert!(matches!(
        scheduled(&fixture).await,
        Err(ServiceError::CheckoutRetained(_))
    ));
    let (fixture, list, detail) = cleanup_wire(fixture).await;
    assert_eq!(list, json!([detail]));
    assert_eq!(detail["obligationId"], opening.id);
    assert_eq!(detail["reason"], "The checkout contains local changes.");
    assert!(detail.get("object").is_none());
    let current = fixture
        .service
        .state
        .lock()
        .await
        .store
        .project_removal_preview(&fixture.service.settings, REGISTERED_PROJECT, |task| {
            fixture.service.removal_task_live(task)
        })
        .unwrap();
    assert_eq!(current.checkout_cleanups.len(), 1);
    let fixture = Box::pin(settle(fixture, settlement, opening.id, inode)).await;
    let fixture = assert_removal_after_settlement(fixture, &current.digest).await;
    let settled_history = fixture.service.history(ID, None, 100).await.unwrap();
    assert!(settled_history.ends_with(&history));
    assert_eq!(
        settled_history
            .iter()
            .filter(|event| event.content.kind == "checkout_cleanup_resolved")
            .count(),
        1,
    );
    stop_servers(fixture).await;
}

#[tokio::test]
async fn dirty_closeout_blocks_removal_until_verified_cleanup() {
    Box::pin(check_dirty_removal(Settlement::Automatic)).await;
}

#[tokio::test]
async fn dirty_closeout_blocks_removal_until_planner_disposition() {
    Box::pin(check_dirty_removal(Settlement::Planner)).await;
}

#[tokio::test]
async fn dirty_closeout_rechecks_the_captured_directory() {
    let mut fixture = closing_fixture().await;
    dirty_checkout(&fixture.checkout_path);
    let original = fixture.home.path().join("original");
    let replacement = fixture.home.path().join("replacement");
    let gate = close_gate(&mut fixture);
    let swap = async {
        gate.wait_for_call(1).await;
        fs::rename(&fixture.checkout_path, &original).unwrap();
        fs::create_dir(&fixture.checkout_path).unwrap();
        fs::copy(original.join(".git"), fixture.checkout_path.join(".git")).unwrap();
        dirty_checkout(&fixture.checkout_path);
        gate.0.release();
    };
    let (outcome, ()) = tokio::join!(scheduled(&fixture), swap);
    assert_eq!(outcome.unwrap(), Action::Wait(WaitReason::WorkspaceUnknown));
    assert_eq!(fixture.service.task(ID).await.unwrap(), fixture.row);
    assert!(cleanup_record(&fixture).await.is_none());
    assert_retained_files(&original);
    assert_retained_files(&fixture.checkout_path);

    fs::rename(&fixture.checkout_path, &replacement).unwrap();
    fs::rename(&original, &fixture.checkout_path).unwrap();
    assert!(matches!(
        scheduled(&fixture).await,
        Ok(Action::Close {
            workspace: CloseWorkspace::Retain,
            ..
        })
    ));
    assert_eq!(
        cleanup_record(&fixture)
            .await
            .unwrap()
            .object
            .unwrap()
            .inode,
        fs::metadata(&fixture.checkout_path).unwrap().ino(),
    );
    assert_retained_files(&replacement);
    stop_servers(fixture).await;
}

#[tokio::test]
async fn dirty_closeout_rechecks_dispatch_before_committing() {
    let mut fixture = closing_fixture().await;
    dirty_checkout(&fixture.checkout_path);
    let gate = close_gate(&mut fixture);
    let stop = async {
        gate.wait_for_call(1).await;
        change_retirement_dispatch(&fixture.service, DispatchMode::Stopped).await;
        gate.0.release();
    };
    let (outcome, ()) = tokio::join!(scheduled(&fixture), stop);
    assert_eq!(outcome.unwrap(), Action::Wait(WaitReason::Stopping));
    assert_eq!(fixture.service.task(ID).await.unwrap(), fixture.row);
    assert!(cleanup_record(&fixture).await.is_none());
    assert_retained_files(&fixture.checkout_path);
    stop_servers(fixture).await;
}

#[tokio::test]
async fn dirty_closeout_rechecks_that_local_changes_remain() {
    let mut fixture = closing_fixture().await;
    dirty_checkout(&fixture.checkout_path);
    let gate = close_gate(&mut fixture);
    let clean = async {
        gate.wait_for_call(1).await;
        fs::write(fixture.checkout_path.join("source"), SOURCE).unwrap();
        fs::remove_file(fixture.checkout_path.join("notes")).unwrap();
        gate.0.release();
    };
    let (outcome, ()) = tokio::join!(scheduled(&fixture), clean);
    assert_eq!(outcome.unwrap(), Action::Wait(WaitReason::WorkspaceUnknown));
    assert_eq!(fixture.service.task(ID).await.unwrap(), fixture.row);
    assert!(cleanup_record(&fixture).await.is_none());
    assert!(matches!(
        scheduled(&fixture).await,
        Ok(Action::Close {
            workspace: CloseWorkspace::RemoveClean { .. },
            ..
        })
    ));
    assert!(cleanup_record(&fixture).await.is_none());
    stop_servers(fixture).await;
}

#[tokio::test]
async fn dirty_closeout_requires_the_exact_local_head() {
    let fixture = closing_fixture().await;
    fs::write(fixture.checkout_path.join("local-commit"), "local commit").unwrap();
    git(&fixture.checkout_path, &["add", "local-commit"]);
    create_fixture_commit(&fixture.checkout_path, "Local commit after merge");
    dirty_checkout(&fixture.checkout_path);
    assert_eq!(
        scheduled(&fixture).await.unwrap(),
        Action::Wait(WaitReason::WorkspaceUnknown)
    );
    assert_eq!(fixture.service.task(ID).await.unwrap(), fixture.row);
    assert!(cleanup_record(&fixture).await.is_none());
    assert_retained_files(&fixture.checkout_path);
    stop_servers(fixture).await;
}

#[tokio::test]
async fn clean_or_absent_merged_closeout_allows_ordinary_removal() {
    for absent in [false, true] {
        let mut fixture = closing_fixture().await;
        if absent {
            git(
                &fixture.service.fixture().checkout,
                &[
                    "worktree",
                    "remove",
                    fixture.checkout_path.to_str().unwrap(),
                ],
            );
        }
        let outcome = scheduled(&fixture).await;
        assert!(
            matches!(
                (absent, &outcome),
                (
                    true,
                    Ok(Action::Close {
                        workspace: CloseWorkspace::AlreadyAbsent,
                        ..
                    })
                ) | (
                    false,
                    Ok(Action::Close {
                        workspace: CloseWorkspace::RemoveClean { .. },
                        ..
                    })
                )
            ),
            "{outcome:?}"
        );
        assert_eq!(
            fixture.service.task(ID).await.unwrap().task.phase(),
            Phase::Done
        );
        assert!(!fixture.checkout_path.exists());
        assert!(cleanup_record(&fixture).await.is_none());
        let service = Arc::new(fixture.service);
        let api = removal_api(&service);
        let (status, preview) = removal(&api, None).await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(preview["tasks"], json!([]));
        assert_eq!(preview["checkoutCleanups"], json!([]));
        let (status, receipt) = removal(&api, Some(&preview["digest"])).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        drop(api);
        fixture.service =
            Arc::into_inner(service).unwrap_or_else(|| panic!("requests have finished"));
        stop_servers(fixture).await;
    }
}
