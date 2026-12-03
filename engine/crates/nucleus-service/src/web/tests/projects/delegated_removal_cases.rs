use super::*;

const AUDIT: &str = "/v1/planner/actions";
const PLANNER: &str = "beta-planner";

async fn setup() -> (Registry, String, String) {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    registry.enroll(PLANNER).await;
    let (alpha, beta) = planner_projects(&registry).await;
    (registry, alpha, beta)
}

fn removal_path(project: &str) -> String {
    format!("/v1/planner/settings/projects/{project}/removal")
}

async fn preview(registry: &Registry, actor: &str, project: &str) -> Response {
    caller_request(
        &registry.api,
        Method::GET,
        &removal_path(project),
        actor,
        Value::Null,
    )
    .await
}

async fn confirm(registry: &Registry, actor: &str, project: &str, body: Value) -> Response {
    caller_request(
        &registry.api,
        Method::POST,
        &removal_path(project),
        actor,
        body,
    )
    .await
}

async fn audit_rows(registry: &Registry) -> Value {
    let response = caller_request(&registry.api, Method::GET, AUDIT, PLANNER, Value::Null).await;
    assert_eq!(response.status(), StatusCode::OK);
    json_body(response).await
}

fn database(registry: &Registry) -> rusqlite::Connection {
    rusqlite::Connection::open(
        registry
            .service
            .storage
            .database()
            .path()
            .join("engine.sqlite"),
    )
    .unwrap()
}

fn assert_record(record: &Value, target: &str, digest: &str, reason: &str, outcome: &str) {
    assert_eq!(record["action"], "project.remove");
    assert_eq!(record["target"], target);
    assert_eq!(record["actor"], PLANNER);
    assert_eq!(record["reason"], reason);
    assert_eq!(record["change"], json!({"digest": digest}));
    assert_eq!(record["outcome"], outcome);
    assert!(record["atMs"].as_u64().unwrap() > 0);
}

async fn assert_planning_cleared(registry: &Registry, project: &str) {
    use nucleus_store::planning::RecordKind;

    let state = registry.service.state.lock().await;
    assert_eq!(state.store.plan(project).unwrap().version, 0);
    assert!(state.store.lanes(project).unwrap().is_empty());
    assert!(state.store.items(project).unwrap().is_empty());
    assert!(state.store.decisions(project, false).unwrap().is_empty());
    assert!(
        state
            .store
            .planning_history(project, RecordKind::Lane, "release")
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn delegated_removal_previews_confirms_binds_receipt_replays_and_audits() {
    let (registry, alpha, _) = setup().await;
    registry.task("alpha-planner", "delegated-finished").await;
    finish_removal_task(&registry, "delegated-finished", None).await;
    seed_removal_planning(&registry, &alpha).await;

    let preview_response = preview(&registry, PLANNER, &alpha).await;
    assert_eq!(preview_response.status(), StatusCode::OK);
    let shown = json_body(preview_response).await;
    assert_eq!(shown["tasks"], json!([]));
    let digest = shown["digest"].as_str().unwrap().to_owned();
    let original = removal_settings(&registry).value.projects[&alpha].repositories[0].clone();

    let resync = registry.service.project_changes.subscribe();
    let body = json!({
        "digest": digest,
        "reason": "  Operator asked to retire alpha \n",
    });
    let removed = confirm(&registry, PLANNER, &alpha, body.clone()).await;
    assert_eq!(removed.status(), StatusCode::OK);
    let receipt = json_body(removed).await;
    let saved = removal_settings(&registry);
    assert!(!saved.value.projects.contains_key(&alpha));
    assert!(saved.value.removed_origin(ALPHA_REPO));
    let stored = &saved.value.removed[&alpha];
    assert!(!stored.cleanup_pending);
    assert_eq!(stored.digest, digest);
    assert_eq!(stored.reason, "Operator asked to retire alpha");
    assert_eq!(stored.confirmed_by.as_deref(), Some(PLANNER));
    assert_eq!(
        receipt,
        json!({
            "repositories": [{"origin": original.origin, "path": original.path}],
            "removedAtMs": stored.removed_at_ms,
            "confirmedBy": PLANNER,
            "changed": true,
        })
    );
    assert!(resync.has_changed().unwrap());

    // Projects view keeps removal receipts private.
    let projects_view = json_body(get_as(&registry.api, PROJECTS, &BOARD_KEY).await).await;
    assert!(projects_view["settings"]["value"].get("removed").is_none());

    // Planning records are deleted and finished task history stays readable but closed.
    assert_planning_cleared(&registry, &alpha).await;
    let task_path = "/v1/tasks/delegated-finished";
    let task = json_body(get_as(&registry.api, task_path, &BOARD_KEY).await).await;
    assert_eq!(task["phase"], "done");
    assert_eq!(task["identity"]["repository"], ALPHA_REPO);

    let audit = audit_rows(&registry).await;
    assert_eq!(audit.as_array().unwrap().len(), 1);
    assert_record(
        &audit[0],
        &alpha,
        &digest,
        "Operator asked to retire alpha",
        "applied",
    );
    assert!(!audit.to_string().contains(original.path.to_str().unwrap()));

    // Replay survives restart, returns changed: false without duplicating audit,
    // and rejects mismatched reason or mismatched confirming actor.
    let registry = registry.reopen();
    registry.enroll(PLANNER).await;
    let replay = confirm(&registry, PLANNER, &alpha, body).await;
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(
        json_body(replay).await,
        json!({
            "repositories": [{"origin": original.origin, "path": original.path}],
            "removedAtMs": stored.removed_at_ms,
            "confirmedBy": PLANNER,
            "changed": false,
        })
    );
    assert_eq!(audit_rows(&registry).await, audit);

    // First-contact re-enrollment stays blocked by the tombstone.
    registry.enroll("alpha-planner").await;
    assert!(
        !removal_settings(&registry)
            .value
            .projects
            .contains_key(&alpha)
    );
    assert_retirement_history(&registry, task_path).await;

    // A different reason or an operator replay against a planner-bound receipt conflicts.
    let wrong_reason = confirm(
        &registry,
        PLANNER,
        &alpha,
        json!({"digest": digest, "reason": "Different reason"}),
    )
    .await;
    assert_eq!(wrong_reason.status(), StatusCode::CONFLICT);
    let operator_replay = post_as(
        &registry.api,
        &format!("{PROJECTS}/{alpha}/removal"),
        &BOARD_KEY,
        &json!({"digest": digest, "reason": "Operator asked to retire alpha"}),
    )
    .await;
    assert_eq!(operator_replay.status(), StatusCode::CONFLICT);

    let after_refusal = audit_rows(&registry).await;
    assert_eq!(after_refusal.as_array().unwrap().len(), 2);
    assert_record(
        &after_refusal[0],
        &alpha,
        &digest,
        "Different reason",
        "refused",
    );
}

#[tokio::test]
async fn delegated_removal_requires_fresh_preview_after_checkout_cleanup() {
    let (registry, alpha, beta) = setup().await;
    let task = registry.task("alpha-planner", "retained-checkout").await;
    let id = &task.identity().id;
    finish_removal_task(&registry, id, None).await;
    let clean = json_body(preview(&registry, PLANNER, &alpha).await).await;
    let clean_digest = clean["digest"].as_str().unwrap();
    let reason = "Operator asked to retire alpha";
    let request = |digest: &Value| json!({"digest":digest, "reason":reason});

    let open = {
        let mut state = registry.service.state.lock().await;
        assert!(
            state
                .store
                .open_checkout_cleanup(
                    id,
                    nucleus_store::CheckoutCleanup {
                        checkout: "/fixture/retained-checkout".into(),
                        reason: "The checkout contains local changes.".into(),
                    },
                    None,
                    now_ms(),
                )
                .unwrap()
        );
        state.store.checkout_cleanup(id).unwrap().unwrap()
    };
    let blocked = json_body(preview(&registry, PLANNER, &alpha).await).await;
    assert_eq!(blocked["checkoutCleanups"][0]["obligationId"], open.id);
    assert_eq!(
        json_body(preview(&registry, PLANNER, &beta).await).await["checkoutCleanups"],
        json!([])
    );
    let refusal = confirm(&registry, PLANNER, &alpha, request(&clean["digest"])).await;
    assert_eq!(refusal.status(), StatusCode::CONFLICT);
    assert!(
        json_body(refusal).await["error"]
            .as_str()
            .unwrap()
            .contains("checkout cleanup")
    );
    assert_record(
        &audit_rows(&registry).await[0],
        &alpha,
        clean_digest,
        reason,
        "refused",
    );
    assert!(
        removal_settings(&registry)
            .value
            .projects
            .contains_key(&alpha)
    );

    let disposition = caller_request(
        &registry.api,
        Method::POST,
        &format!("/v1/planner/tasks/{id}/checkout-cleanup"),
        "alpha-planner",
        json!({
            "obligationId":open.id, "reason":"Moved the files to a retained directory",
            "disposition":{"outcome":"retained","location":"/fixture/recovered"},
        }),
    )
    .await;
    assert_eq!(disposition.status(), StatusCode::OK);
    for stale in [&clean["digest"], &blocked["digest"]] {
        assert_eq!(
            confirm(&registry, PLANNER, &alpha, request(stale))
                .await
                .status(),
            StatusCode::CONFLICT
        );
    }
    let fresh = json_body(preview(&registry, PLANNER, &alpha).await).await;
    assert_eq!(fresh["checkoutCleanups"], json!([]));
    assert_eq!(
        confirm(&registry, PLANNER, &alpha, request(&fresh["digest"]))
            .await
            .status(),
        StatusCode::OK
    );
    assert!(removal_settings(&registry).value.removed_origin(ALPHA_REPO));
}

#[tokio::test]
async fn delegated_removal_enforces_blockers_fresh_digest_and_preserves_operator_route() {
    let (registry, alpha, _) = setup().await;
    let task = registry.task("alpha-planner", "delegated-blocker").await;

    // Open task blocks removal.
    let blocked = json_body(preview(&registry, PLANNER, &alpha).await).await;
    assert_eq!(blocked["tasks"][0]["taskId"], "delegated-blocker");
    let refused = confirm(
        &registry,
        PLANNER,
        &alpha,
        json!({"digest": blocked["digest"], "reason": "Operator asked"}),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert!(
        json_body(refused).await["error"]
            .as_str()
            .unwrap()
            .contains("open tasks")
    );

    // Finished task with live worker activity still blocks removal.
    let head = "a".repeat(40).parse::<Head>().unwrap();
    finish_removal_task(&registry, &task.identity().id, Some(&head)).await;
    let clean = json_body(preview(&registry, PLANNER, &alpha).await).await;
    assert_eq!(clean["tasks"], json!([]));
    let clean_digest = clean["digest"].as_str().unwrap().to_owned();
    terminal_removal_worker(&registry, &task, true);
    let active = confirm(
        &registry,
        PLANNER,
        &alpha,
        json!({"digest": clean_digest, "reason": "Operator asked"}),
    )
    .await;
    assert_eq!(active.status(), StatusCode::CONFLICT);
    assert!(
        json_body(active).await["error"]
            .as_str()
            .unwrap()
            .contains("open tasks")
    );
    terminal_removal_worker(&registry, &task, false);

    // Planning mutation invalidates the digest.
    seed_removal_planning(&registry, &alpha).await;
    let stale_planning = confirm(
        &registry,
        PLANNER,
        &alpha,
        json!({"digest": clean_digest, "reason": "Operator asked"}),
    )
    .await;
    assert_eq!(stale_planning.status(), StatusCode::CONFLICT);

    // Operator removal route remains operator-only and does not bind a planner actor.
    let operator_path = format!("{PROJECTS}/{alpha}/removal");
    let fresh = json_body(get_as(&registry.api, &operator_path, &BOARD_KEY).await).await;
    let fresh_digest = fresh["digest"].as_str().unwrap().to_owned();
    assert_eq!(
        caller_request(
            &registry.api,
            Method::POST,
            &operator_path,
            PLANNER,
            json!({"digest": fresh_digest, "reason": "Operator asked"}),
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    let operator_removed = post_as(
        &registry.api,
        &operator_path,
        &BOARD_KEY,
        &json!({"digest": fresh_digest, "reason": "Removed in settings"}),
    )
    .await;
    assert_eq!(operator_removed.status(), StatusCode::OK);
    assert!(
        removal_settings(&registry).value.removed[&alpha]
            .confirmed_by
            .is_none()
    );

    // A planner cannot replay an operator-confirmed receipt.
    let planner_replay = confirm(
        &registry,
        PLANNER,
        &alpha,
        json!({"digest": fresh_digest, "reason": "Removed in settings"}),
    )
    .await;
    assert_eq!(planner_replay.status(), StatusCode::CONFLICT);

    let audit = audit_rows(&registry).await;
    assert_eq!(audit.as_array().unwrap().len(), 4);
    for entry in audit.as_array().unwrap() {
        assert_eq!(entry["action"], "project.remove");
        assert_eq!(entry["outcome"], "refused");
    }
}

#[tokio::test]
async fn delegated_removal_requires_reason_and_current_project_proof() {
    let (registry, alpha, _) = setup().await;
    let shown = json_body(preview(&registry, PLANNER, &alpha).await).await;
    let digest = shown["digest"].as_str().unwrap().to_owned();
    let valid = json!({"digest": digest, "reason": "Operator asked"});

    // Missing, blank, or overlong reason; blank digest; spoofed actor field.
    assert_eq!(
        confirm(&registry, PLANNER, &alpha, json!({"digest": digest}))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    for bad_reason in [" \t\n", &"é".repeat(4001)] {
        assert_eq!(
            confirm(
                &registry,
                PLANNER,
                &alpha,
                json!({"digest": digest, "reason": bad_reason}),
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        confirm(
            &registry,
            PLANNER,
            &alpha,
            json!({"digest": "   ", "reason": "Operator asked"}),
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        confirm(
            &registry,
            PLANNER,
            &alpha,
            json!({"digest": digest, "reason": "Operator asked", "actor": "alpha-planner"}),
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    // Operator credential, invalid credential, child and scratch threads are rejected.
    let path = removal_path(&alpha);
    assert_eq!(
        get_as(&registry.api, &path, &BOARD_KEY).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_as(&registry.api, &path, &BOARD_KEY, &valid)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_as(&registry.api, &path, &[1; 32], &valid)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    for actor in ["child", SCRATCH_AGENT] {
        let get_call = preview(&registry, actor, &alpha);
        assert_eq!(
            registry.inline_command(actor, get_call).await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            confirm(&registry, actor, &alpha, valid.clone())
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    // Stale proof under the project_writes fence is refused without mutating or auditing.
    let blocked = registry.service.project_writes.write().await;
    let pending = confirm(&registry, "alpha-planner", &alpha, valid);
    tokio::pin!(pending);
    assert!(futures_util::poll!(&mut pending).is_pending());
    registry
        .service
        .state
        .lock()
        .await
        .enrolled_planners
        .remove("alpha-planner");
    registry.archived.store(true, Ordering::Relaxed);
    drop(blocked);
    let response = registry.inline_command("alpha-planner", pending).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(
        removal_settings(&registry)
            .value
            .projects
            .contains_key(&alpha)
    );
    assert_eq!(audit_rows(&registry).await, json!([]));
}

#[tokio::test]
async fn delegated_removal_preserves_audit_custody_and_interrupted_cleanup() {
    let (registry, alpha, _) = setup().await;
    seed_removal_planning(&registry, &alpha).await;
    let shown = json_body(preview(&registry, PLANNER, &alpha).await).await;
    let digest = shown["digest"].as_str().unwrap().to_owned();
    let body = json!({"digest": digest, "reason": "Operator asked"});

    // If intent cannot be written, nothing changes.
    let db = database(&registry);
    db.execute_batch(
        "CREATE TRIGGER fail_intent BEFORE INSERT ON planner_actions
        BEGIN SELECT RAISE(ABORT, 'injected intent failure'); END;",
    )
    .unwrap();
    assert_eq!(
        confirm(&registry, PLANNER, &alpha, body.clone())
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(
        removal_settings(&registry)
            .value
            .projects
            .contains_key(&alpha)
    );
    assert_eq!(audit_rows(&registry).await, json!([]));

    // If finishing the outcome fails, the caller gets 503 and the audit stays pending.
    db.execute_batch(
        "DROP TRIGGER fail_intent;
        CREATE TRIGGER fail_outcome BEFORE UPDATE ON planner_actions
        BEGIN SELECT RAISE(ABORT, 'injected outcome failure'); END;",
    )
    .unwrap();
    let failed_outcome = confirm(&registry, PLANNER, &alpha, body.clone()).await;
    assert_eq!(failed_outcome.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        json_body(failed_outcome).await["error"]
            .as_str()
            .unwrap()
            .contains("audit outcome could not be recorded")
    );
    let saved = removal_settings(&registry);
    assert!(!saved.value.projects.contains_key(&alpha));
    assert_eq!(
        saved.value.removed[&alpha].confirmed_by.as_deref(),
        Some(PLANNER)
    );
    let audit = audit_rows(&registry).await;
    assert_eq!(audit.as_array().unwrap().len(), 1);
    assert_record(&audit[0], &alpha, &digest, "Operator asked", "pending");
    db.execute_batch("DROP TRIGGER fail_outcome;").unwrap();

    // Retry after completed removal returns changed: false and leaves the pending row intact.
    let retry = confirm(&registry, PLANNER, &alpha, body).await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(json_body(retry).await["changed"], false);
    assert_eq!(audit_rows(&registry).await, audit);
}

#[tokio::test]
async fn delegated_removal_completes_interrupted_cleanup_on_matching_retry() {
    // Interrupted cleanup (cleanupPending: true) is completed on retry with matching planner + reason.
    let (registry, alpha, _) = setup().await;
    seed_removal_planning(&registry, &alpha).await;
    let before = removal_settings(&registry);
    let shown = json_body(preview(&registry, PLANNER, &alpha).await).await;
    let digest = shown["digest"].as_str().unwrap().to_owned();
    let repo = &before.value.projects[&alpha].repositories[0];
    registry
        .service
        .settings
        .edit(
            &before.revision,
            |projects: &mut nucleus_store::Projects| {
                projects.projects.remove(&alpha);
                projects.removed.insert(
                    alpha.clone(),
                    serde_json::from_value(json!({
                        "repositories": [{"origin": repo.origin, "path": repo.path}],
                        "blockedOrigins": [ALPHA_REPO.to_ascii_lowercase()],
                        "cleanupPending": true,
                        "digest": digest,
                        "reason": "Interrupted cleanup",
                        "removedAtMs": 42,
                        "confirmedBy": PLANNER,
                    }))
                    .unwrap(),
                );
                Ok(())
            },
        )
        .unwrap();

    let body = json!({"digest": digest, "reason": "Interrupted cleanup"});
    let finished = confirm(&registry, PLANNER, &alpha, body.clone()).await;
    assert_eq!(finished.status(), StatusCode::OK);
    let reply = json_body(finished).await;
    assert_eq!(reply["changed"], true);
    assert_eq!(reply["confirmedBy"], PLANNER);
    assert_eq!(reply["removedAtMs"], 42);
    assert!(!removal_settings(&registry).value.removed[&alpha].cleanup_pending);
    assert_eq!(
        registry
            .service
            .state
            .lock()
            .await
            .store
            .plan(&alpha)
            .unwrap()
            .version,
        0
    );
    let audit = audit_rows(&registry).await;
    assert_eq!(audit.as_array().unwrap().len(), 1);
    assert_record(&audit[0], &alpha, &digest, "Interrupted cleanup", "applied");

    let second = confirm(&registry, PLANNER, &alpha, body).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(json_body(second).await["changed"], false);
    assert_eq!(audit_rows(&registry).await, audit);
}

fn read_projects_json(registry: &Registry) -> Value {
    let path = registry.service.settings.home().join("state/projects.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn defer_removal_commit_failure(registry: &Registry, project: &str) {
    let db = database(registry);
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS removal_commit_fail(
            project TEXT NOT NULL,
            id TEXT NOT NULL,
            FOREIGN KEY (project, id) REFERENCES planning_plans(project, id)
                DEFERRABLE INITIALLY DEFERRED
        );",
    )
    .unwrap();
    db.execute(
        "INSERT INTO removal_commit_fail SELECT project, id FROM planning_plans WHERE project = ?1",
        [project],
    )
    .unwrap();
}

#[tokio::test]
async fn shared_removal_recovery_completes_partial_publication_for_planner() {
    let (registry, alpha, _) = setup().await;
    seed_removal_planning(&registry, &alpha).await;
    defer_removal_commit_failure(&registry, &alpha);

    let shown = json_body(preview(&registry, PLANNER, &alpha).await).await;
    let digest = shown["digest"].as_str().unwrap().to_owned();
    let body = json!({"digest": digest, "reason": "Planner partial removal"});
    let resync = registry.service.project_changes.subscribe();

    let failed = confirm(&registry, PLANNER, &alpha, body.clone()).await;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(resync.has_changed().unwrap());
    {
        let state = registry.service.state.lock().await;
        assert!(
            !state
                .settings
                .projects
                .as_ref()
                .unwrap()
                .projects
                .contains_key(&alpha)
        );
        assert!(state.store.plan(&alpha).unwrap().version > 0);
    }
    let disk = read_projects_json(&registry);
    let receipt = &disk["value"]["removed"][&alpha];
    assert_eq!(receipt["cleanupPending"], true);
    assert_eq!(receipt["digest"], digest);
    assert_eq!(receipt["reason"], "Planner partial removal");
    assert_eq!(receipt["confirmedBy"], PLANNER);
    let audit = audit_rows(&registry).await;
    assert_eq!(audit.as_array().unwrap().len(), 1);
    assert_record(
        &audit[0],
        &alpha,
        &digest,
        "Planner partial removal",
        "incomplete",
    );

    database(&registry)
        .execute("DROP TABLE removal_commit_fail", [])
        .unwrap();
    let replayed = confirm(&registry, PLANNER, &alpha, body.clone()).await;
    assert_eq!(replayed.status(), StatusCode::OK);
    let payload = json_body(replayed).await;
    assert_eq!(payload["changed"], true);
    assert_eq!(payload["confirmedBy"], PLANNER);
    assert_eq!(payload["removedAtMs"], receipt["removedAtMs"]);
    assert_planning_cleared(&registry, &alpha).await;
    assert_eq!(
        read_projects_json(&registry)["value"]["removed"][&alpha]["cleanupPending"],
        false
    );
    let audit = audit_rows(&registry).await;
    assert_eq!(audit.as_array().unwrap().len(), 2);
    assert_record(
        &audit[0],
        &alpha,
        &digest,
        "Planner partial removal",
        "applied",
    );

    let second = confirm(&registry, PLANNER, &alpha, body).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(json_body(second).await["changed"], false);
    assert_eq!(audit_rows(&registry).await, audit);
}

#[tokio::test]
async fn shared_removal_recovery_completes_partial_publication_for_operator() {
    let (registry, _, beta) = setup().await;
    seed_removal_planning(&registry, &beta).await;
    defer_removal_commit_failure(&registry, &beta);

    let operator_path = format!("{PROJECTS}/{beta}/removal");
    let shown = json_body(get_as(&registry.api, &operator_path, &BOARD_KEY).await).await;
    let digest = shown["digest"].as_str().unwrap().to_owned();
    let body = json!({"digest": digest, "reason": "Operator partial removal"});
    let resync = registry.service.project_changes.subscribe();

    let failed = post_as(&registry.api, &operator_path, &BOARD_KEY, &body).await;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(resync.has_changed().unwrap());
    {
        let state = registry.service.state.lock().await;
        assert!(
            !state
                .settings
                .projects
                .as_ref()
                .unwrap()
                .projects
                .contains_key(&beta)
        );
        assert!(state.store.plan(&beta).unwrap().version > 0);
    }
    let disk = read_projects_json(&registry);
    let receipt = &disk["value"]["removed"][&beta];
    assert_eq!(receipt["cleanupPending"], true);
    assert_eq!(receipt["digest"], digest);
    assert_eq!(receipt["reason"], "Operator partial removal");
    assert!(receipt.get("confirmedBy").is_none());

    database(&registry)
        .execute("DROP TABLE removal_commit_fail", [])
        .unwrap();
    let replayed = post_as(&registry.api, &operator_path, &BOARD_KEY, &body).await;
    assert_eq!(replayed.status(), StatusCode::OK);
    let payload = json_body(replayed).await;
    assert_eq!(payload["removedAtMs"], receipt["removedAtMs"]);
    assert_planning_cleared(&registry, &beta).await;
    assert_eq!(
        read_projects_json(&registry)["value"]["removed"][&beta]["cleanupPending"],
        false
    );
    let second = post_as(&registry.api, &operator_path, &BOARD_KEY, &body).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(json_body(second).await, payload);
}

#[tokio::test]
async fn shared_removal_recovery_falls_back_to_default_routes_when_settings_unreadable() {
    let (registry, alpha, _) = setup().await;
    let operator_path = format!("{PROJECTS}/{alpha}/removal");
    let shown = json_body(get_as(&registry.api, &operator_path, &BOARD_KEY).await).await;
    let digest = shown["digest"].as_str().unwrap().to_owned();

    let path = registry.service.settings.home().join("state/projects.json");
    std::fs::write(&path, "{not valid json").unwrap();
    let resync = registry.service.project_changes.subscribe();

    let failed = post_as(
        &registry.api,
        &operator_path,
        &BOARD_KEY,
        &json!({"digest": digest, "reason": "Corrupted settings"}),
    )
    .await;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(resync.has_changed().unwrap());
    assert_eq!(
        registry.service.state.lock().await.settings.projects,
        Some(nucleus_store::Projects::default())
    );
}

#[tokio::test]
async fn shared_removal_sqlite_failure_before_publication_refuses_planner_audit() {
    let (registry, alpha, _) = setup().await;
    seed_removal_planning(&registry, &alpha).await;
    let shown = json_body(preview(&registry, PLANNER, &alpha).await).await;
    let digest = shown["digest"].as_str().unwrap().to_owned();

    let db = database(&registry);
    db.execute_batch(
        "CREATE TRIGGER fail_planning_delete BEFORE DELETE ON planning_plans
        BEGIN SELECT RAISE(ABORT, 'injected planning delete failure'); END;",
    )
    .unwrap();

    let failed = confirm(
        &registry,
        PLANNER,
        &alpha,
        json!({"digest": digest, "reason": "SQLite delete failure"}),
    )
    .await;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        removal_settings(&registry)
            .value
            .projects
            .contains_key(&alpha)
    );
    let audit = audit_rows(&registry).await;
    assert_eq!(audit.as_array().unwrap().len(), 1);
    assert_record(
        &audit[0],
        &alpha,
        &digest,
        "SQLite delete failure",
        "refused",
    );
}

#[tokio::test]
async fn delegated_removal_accepts_240_byte_registry_project_id_and_rejects_invalid_ids() {
    let (registry, _, _) = setup().await;
    let id_129 = format!("p-_.{}", "a".repeat(125));
    let id_240 = format!("p-_.{}", "b".repeat(236));
    assert_eq!(id_129.len(), 129);
    assert_eq!(id_240.len(), 240);

    let snapshot = removal_settings(&registry);
    let (saved, _) = registry
        .service
        .settings
        .edit(
            &snapshot.revision,
            |projects: &mut nucleus_store::Projects| {
                for id in [&id_129, &id_240] {
                    projects.projects.insert(
                        id.clone(),
                        nucleus_store::ProjectSettings {
                            planner_claim: None,
                            claimed_planner_threads: Vec::new(),
                            name: format!("Project {}", id.len()),
                            archived: false,
                            archive_event: None,
                            repositories: Vec::new(),
                            require_up_to_date_base: false,
                            pre_merge_check: None,
                        },
                    );
                }
                Ok(())
            },
        )
        .expect("register long-ID projects");
    registry.service.state.lock().await.settings.projects = Some(saved.value);

    for id in [&id_129, &id_240] {
        seed_removal_planning(&registry, id).await;
        let preview_response = preview(&registry, PLANNER, id).await;
        assert_eq!(preview_response.status(), StatusCode::OK);
        let digest = json_body(preview_response).await["digest"]
            .as_str()
            .unwrap()
            .to_owned();

        let removed = confirm(
            &registry,
            PLANNER,
            id,
            json!({"digest": digest, "reason": "Retire long-ID project"}),
        )
        .await;
        assert_eq!(removed.status(), StatusCode::OK);
        assert_eq!(json_body(removed).await["changed"], true);
        assert_planning_cleared(&registry, id).await;
    }

    let overlong = "p".repeat(241);
    for invalid in [overlong.as_str(), "a%2Fb", "%2e%2e", "."] {
        assert_eq!(
            preview(&registry, PLANNER, invalid).await.status(),
            StatusCode::BAD_REQUEST,
            "preview should reject {invalid:?}"
        );
        assert_eq!(
            confirm(
                &registry,
                PLANNER,
                invalid,
                json!({"digest": "digest-1", "reason": "Invalid project ID"}),
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST,
            "confirm should reject {invalid:?}"
        );
    }
}
