use super::*;

const REFUSAL: &str = "the task's planner or the operator must release it";

fn held_brief(reason: &str) -> String {
    format!(
        "---\nqueue:\n  complexity: low\n  mergeHold: true\n  mergeHoldReason: {reason}\n---\nUse the synthetic repository."
    )
}

async fn submit_held(registry: &Registry, actor: &str, id: &str) {
    let brief = held_brief("Verify the release evidence");
    let body = json!({"id": id, "reference": id, "brief": brief});
    let response = caller_request(
        &registry.api,
        Method::POST,
        "/v1/planning/tasks",
        actor,
        body,
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
}

async fn command(registry: &Registry, actor: &str, id: &str, body: &Value) -> Response {
    let path = format!("/v1/tasks/{id}/commands");
    caller_request(&registry.api, Method::POST, &path, actor, body.clone()).await
}

async fn assert_refused(registry: &Registry, actor: &str, id: &str) {
    let before = registry.service.task(id).await.unwrap();
    for body in [
        json!("release"),
        json!({"amend": held_brief("Another condition")}),
    ] {
        let response = command(registry, actor, id, &body).await;
        assert!(!response.status().is_success(), "{actor}: {body}");
        let refusal = json_body(response).await;
        assert!(
            refusal["error"].as_str().unwrap().contains(REFUSAL),
            "{actor}: {refusal}"
        );
    }
    assert_eq!(registry.service.task(id).await.unwrap(), before);
    assert_eq!(release_preflight(registry, actor, id).await, "unavailable");
}

async fn release_preflight(registry: &Registry, actor: &str, id: &str) -> Value {
    let path = format!("/v1/tasks/{id}/next");
    let response = caller_request(&registry.api, Method::GET, &path, actor, Value::Null).await;
    let view = json_body(response).await;
    view["commands"]
        .as_array()
        .unwrap_or_else(|| panic!("{view}"))
        .iter()
        .find(|command| command["name"] == "release")
        .unwrap_or_else(|| panic!("{view}"))["preflight"]
        .clone()
}

async fn archive(registry: &Registry, thread: &str) {
    registry
        .notices
        .lock()
        .unwrap()
        .archived_threads
        .insert(thread.into());
    let archived = json!({
        "kind": "thread.updated", "sequence": 17,
        "thread": {"id": thread, "projectId": "alpha-native",
            "archivedAt": "2026-11-23T18:10:00Z"},
    });
    registry.service.host.fixture_shell_delta(&archived);
    registry
        .service
        .wake_from_host(nucleus_hosts::ThreadHint::fixture(&archived).expect("archive event"))
        .await;
}

#[tokio::test]
async fn a_claimed_planner_takes_over_an_archived_planners_merge_hold() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    submit_held(&registry, "alpha-planner", "held").await;
    registry.enroll("next-planner").await;
    claim(&registry, "next-planner").await;
    // Verified after the claimant, so recency alone would choose this thread.
    registry.enroll("later-planner").await;
    registry.enroll("beta-planner").await;

    // The routable origin remains the responsible planner despite the claim.
    assert_refused(&registry, "next-planner", "held").await;
    archive(&registry, "alpha-planner").await;
    for unrelated in ["later-planner", "beta-planner"] {
        assert_refused(&registry, unrelated, "held").await;
    }
    assert_eq!(
        release_preflight(&registry, "next-planner", "held").await,
        "ready"
    );

    let amend = json!({"amend": held_brief("Wait for the successor's check")});
    let response = command(&registry, "next-planner", "held", &amend).await;
    assert_eq!(response.status(), StatusCode::OK);
    let task = registry.service.task("held").await.unwrap().task;
    let hold = task.merge_hold().unwrap();
    assert_eq!(hold.reason, "Wait for the successor's check");
    assert_eq!(hold.actor.as_deref(), Some("next-planner"));

    // A routable origin can release the successor's hold while the claim stays with the successor.
    registry
        .notices
        .lock()
        .unwrap()
        .archived_threads
        .remove("alpha-planner");
    let reopened = json!({
        "kind": "thread.updated", "sequence": 18,
        "thread": {"id": "alpha-planner", "projectId": "alpha-native", "archivedAt": null},
    });
    registry.service.host.fixture_shell_delta(&reopened);
    registry
        .service
        .wake_from_host(nucleus_hosts::ThreadHint::fixture(&reopened).expect("reopen event"))
        .await;
    assert!(
        registry
            .service
            .check_registered_planner("alpha-planner")
            .await
            .unwrap()
    );
    let response = command(&registry, "alpha-planner", "held", &json!("release")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let task = registry.service.task("held").await.unwrap().task;
    assert_eq!(task.merge_hold(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_claim_cannot_release_or_amend_a_merge_hold() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    submit_held(&registry, "alpha-planner", "release-held").await;
    submit_held(&registry, "alpha-planner", "amend-held").await;
    archive(&registry, "alpha-planner").await;
    registry.enroll("next-planner").await;
    registry.enroll("later-planner").await;

    for (id, body, event) in [
        ("release-held", json!("release"), "command"),
        (
            "amend-held",
            json!({"amend": held_brief("Successor check")}),
            "brief_merge_hold_changed",
        ),
    ] {
        claim(&registry, "next-planner").await;
        let before = registry.service.task(id).await.unwrap();
        let history = registry.service.history(id, None, 20).await.unwrap();
        let (started, reading) = tokio::sync::oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        registry.notices.lock().unwrap().paused_thread_read =
            Some(("next-planner", started, paused));
        let api = registry.api.clone();
        let path = format!("/v1/tasks/{id}/commands");
        let request_body = body.clone();
        let pending_command = tokio::spawn(async move {
            caller_request(&api, Method::POST, &path, "next-planner", request_body).await
        });
        tokio::time::timeout(Duration::from_secs(5), reading)
            .await
            .expect("claimant verification started")
            .expect("claimant thread read is paused");
        claim(&registry, "later-planner").await;
        resume
            .send(())
            .expect("claimant verification is still paused");

        let refused = pending_command.await.unwrap();
        assert_eq!(refused.status(), StatusCode::CONFLICT, "{id}");
        assert!(
            json_body(refused).await["error"]
                .as_str()
                .unwrap()
                .contains(REFUSAL)
        );
        {
            let state = registry.service.state.lock().await;
            assert!(state.live_planner_project("next-planner").is_some());
        }
        assert_eq!(registry.service.task(id).await.unwrap(), before);
        assert_eq!(
            registry.service.history(id, None, 20).await.unwrap(),
            history
        );

        let accepted = command(&registry, "later-planner", id, &body).await;
        assert_eq!(accepted.status(), StatusCode::OK, "{id}");
        let after = registry.service.task(id).await.unwrap();
        if id == "release-held" {
            assert_eq!(after.task.merge_hold(), None);
        } else {
            let hold = after.task.merge_hold().unwrap();
            assert_eq!(hold.reason, "Successor check");
            assert_eq!(hold.actor.as_deref(), Some("later-planner"));
        }
        let updated = registry.service.history(id, None, 20).await.unwrap();
        assert_eq!(updated[0].content.kind, event);
        assert_eq!(updated[1..], history);
    }
}

#[tokio::test]
async fn an_absent_or_unavailable_claim_gives_no_successor_authority() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    submit_held(&registry, "alpha-planner", "held").await;
    registry.enroll("next-planner").await;
    registry.enroll("later-planner").await;
    archive(&registry, "alpha-planner").await;
    // Unclaimed, so even the planner which would receive the task's mail is refused.
    for unclaimed in ["next-planner", "later-planner"] {
        assert_refused(&registry, unclaimed, "held").await;
    }

    claim(&registry, "next-planner").await;
    archive(&registry, "next-planner").await;
    assert_refused(&registry, "later-planner", "held").await;

    claim(&registry, "later-planner").await;
    let response = command(&registry, "later-planner", "held", &json!("release")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let task = registry.service.task("held").await.unwrap().task;
    assert_eq!(task.merge_hold(), None);
}

#[tokio::test]
async fn the_placing_planner_releases_its_own_hold_and_an_operator_hold_stays() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    submit_held(&registry, "alpha-planner", "own").await;
    let response = command(&registry, "alpha-planner", "own", &json!("release")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let task = registry.service.task("own").await.unwrap().task;
    assert_eq!(task.merge_hold(), None);

    registry
        .service
        .admit_to(
            Some(ALPHA_REPO),
            "operator-held".into(),
            "operator-held".into(),
            held_brief("Operator check"),
            &Authority::Operator {
                actor: "fixture-operator".into(),
            },
        )
        .await
        .unwrap();
    claim(&registry, "alpha-planner").await;
    assert_refused(&registry, "alpha-planner", "operator-held").await;
}

const ACTIONS: &str = "/v1/planner/actions";

fn unheld_brief() -> &'static str {
    "---\nqueue:\n  complexity: low\n---\nUse the synthetic repository."
}

async fn admit_operator_held(registry: &Registry, id: &str, reason: &str) {
    registry
        .service
        .admit_to(
            Some(ALPHA_REPO),
            id.into(),
            id.into(),
            held_brief(reason),
            &Authority::Operator {
                actor: "fixture-operator".into(),
            },
        )
        .await
        .unwrap();
}

async fn next_as(registry: &Registry, actor: &str, id: &str) -> Value {
    let path = format!("/v1/tasks/{id}/next");
    let response = caller_request(&registry.api, Method::GET, &path, actor, Value::Null).await;
    assert_eq!(response.status(), StatusCode::OK);
    json_body(response).await
}

async fn delegated_release(registry: &Registry, actor: &str, id: &str, body: Value) -> Response {
    let path = format!("/v1/tasks/{id}/commands");
    let mut body = body;
    body["relayed"] = json!("The operator asked to change the hold");
    caller_request(
        &registry.api,
        Method::POST,
        &path,
        actor,
        json!({"release": body}),
    )
    .await
}

async fn delegated_amend(registry: &Registry, actor: &str, id: &str, body: Value) -> Response {
    let path = format!("/v1/tasks/{id}/commands");
    let mut body = body;
    body["relayed"] = json!("The operator asked to change the hold");
    caller_request(
        &registry.api,
        Method::POST,
        &path,
        actor,
        json!({"amend": body}),
    )
    .await
}

async fn actions_as(registry: &Registry, actor: &str) -> Vec<Value> {
    let response = caller_request(&registry.api, Method::GET, ACTIONS, actor, Value::Null).await;
    assert_eq!(response.status(), StatusCode::OK);
    json_body(response).await.as_array().unwrap().clone()
}

fn database(registry: &Registry) -> rusqlite::Connection {
    let root = registry.service.storage.database().path();
    rusqlite::Connection::open(root.join("engine.sqlite")).unwrap()
}

#[tokio::test]
async fn a_verified_planner_releases_an_operator_merge_hold_with_reason_and_audit() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    registry.enroll("beta-planner").await;
    admit_operator_held(&registry, "operator-held", "Operator check").await;

    // Standard planner release remains refused for operator-owned merge holds.
    assert_refused(&registry, "alpha-planner", "operator-held").await;

    let before = next_as(&registry, "alpha-planner", "operator-held").await;
    let version = before["version"].as_i64().unwrap();
    let hold_id = before["mergeHold"]["id"].as_str().unwrap().to_owned();
    assert_eq!(before["mergeHold"]["by"], "operator");
    assert_eq!(before["mergeHold"]["actor"], "fixture-operator");
    assert_eq!(before["mergeHold"]["reason"], "Operator check");

    let response = delegated_release(
        &registry,
        "alpha-planner",
        "operator-held",
        json!({
            "version": version,
            "holdId": hold_id,
            "reason": "  Operator asked in chat \n",
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["changed"], true);
    assert!(body["version"].as_i64().unwrap() > version);
    assert_eq!(
        registry
            .service
            .task("operator-held")
            .await
            .unwrap()
            .task
            .merge_hold(),
        None
    );

    let recorded = actions_as(&registry, "alpha-planner").await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["actor"], "alpha-planner");
    assert_eq!(recorded[0]["action"], "merge_hold.release");
    assert_eq!(recorded[0]["target"], "operator-held");
    assert_eq!(
        recorded[0]["change"],
        json!({"version": version, "holdId": hold_id, "relayed": "The operator asked to change the hold"})
    );
    assert_eq!(recorded[0]["reason"], "Operator asked in chat");
    assert_eq!(recorded[0]["outcome"], "applied");
    assert!(recorded[0]["atMs"].as_u64().unwrap() > 0);

    // Exact retry returns changed: false and adds no second audit row.
    let retry = delegated_release(
        &registry,
        "alpha-planner",
        "operator-held",
        json!({
            "version": version,
            "holdId": hold_id,
            "reason": "Operator asked in chat",
        }),
    )
    .await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(json_body(retry).await["changed"], false);
    assert_eq!(actions_as(&registry, "alpha-planner").await.len(), 1);

    // Cross-project verified planner can also release on operator instruction.
    admit_operator_held(&registry, "cross-held", "Cross-project operator check").await;
    let cross_next = next_as(&registry, "beta-planner", "cross-held").await;
    let cross_version = cross_next["version"].as_i64().unwrap();
    let cross_hold_id = cross_next["mergeHold"]["id"].as_str().unwrap().to_owned();
    let cross = delegated_release(
        &registry,
        "beta-planner",
        "cross-held",
        json!({
            "version": cross_version,
            "holdId": cross_hold_id,
            "reason": "Operator asked beta planner",
        }),
    )
    .await;
    assert_eq!(cross.status(), StatusCode::OK);
    assert_eq!(json_body(cross).await["changed"], true);

    // Audit and cleared hold survive restart.
    let registry = registry.reopen();
    let after_reopen = json_body(get_as(&registry.api, ACTIONS, &BOARD_KEY).await).await;
    let rows = after_reopen.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["actor"], "beta-planner");
    assert_eq!(rows[0]["target"], "cross-held");
    assert_eq!(rows[0]["outcome"], "applied");
    assert_eq!(rows[1]["actor"], "alpha-planner");
    assert_eq!(rows[1]["target"], "operator-held");
    assert_eq!(rows[1]["outcome"], "applied");
    assert_eq!(
        registry
            .service
            .task("operator-held")
            .await
            .unwrap()
            .task
            .merge_hold(),
        None
    );
}

#[tokio::test]
async fn delegated_release_preserves_standard_task_hold_and_refuses_planner_owned_holds() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    registry.enroll("beta-planner").await;
    admit_operator_held(&registry, "both-holds", "Operator merge hold").await;

    // Place a standard task hold on top of the operator merge hold.
    let hold_resp = post_as(
        &registry.api,
        "/v1/tasks/both-holds/commands",
        &BOARD_KEY,
        &json!({"hold": "Pause dispatch"}),
    )
    .await;
    assert_eq!(hold_resp.status(), StatusCode::OK);

    let next = next_as(&registry, "alpha-planner", "both-holds").await;
    assert_eq!(next["hold"]["reason"], "Pause dispatch");
    assert_eq!(next["mergeHold"]["reason"], "Operator merge hold");
    let version = next["version"].as_i64().unwrap();
    let hold_id = next["mergeHold"]["id"].as_str().unwrap().to_owned();

    let response = delegated_release(
        &registry,
        "alpha-planner",
        "both-holds",
        json!({
            "version": version,
            "holdId": hold_id,
            "reason": "Lift merge hold only",
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let task = registry.service.task("both-holds").await.unwrap().task;
    assert_eq!(task.merge_hold(), None);
    assert_eq!(
        task.hold().map(|h| h.reason.as_str()),
        Some("Pause dispatch")
    );

    // Planner-owned merge hold must be refused by the delegated operator-hold route.
    submit_held(&registry, "alpha-planner", "planner-held").await;
    let planner_next = next_as(&registry, "beta-planner", "planner-held").await;
    let planner_version = planner_next["version"].as_i64().unwrap();
    let planner_hold_id = planner_next["mergeHold"]["id"].as_str().unwrap().to_owned();
    assert_eq!(planner_next["mergeHold"]["by"], "planner");

    for actor in ["beta-planner", "alpha-planner"] {
        let refused = delegated_release(
            &registry,
            actor,
            "planner-held",
            json!({
                "version": planner_version,
                "holdId": planner_hold_id,
                "reason": "Should not bypass planner ownership",
            }),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::CONFLICT);
    }
    assert!(
        registry
            .service
            .task("planner-held")
            .await
            .unwrap()
            .task
            .merge_hold()
            .is_some()
    );
    let recorded = actions_as(&registry, "alpha-planner").await;
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0]["outcome"], "refused");
    assert_eq!(recorded[1]["outcome"], "refused");
    assert_eq!(recorded[2]["outcome"], "applied");
}

#[tokio::test]
async fn delegated_release_requires_reason_authority_version_and_hold_identity() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    registry.enroll(SCRATCH_AGENT).await;
    admit_operator_held(&registry, "guarded", "Operator check").await;

    let next = next_as(&registry, "alpha-planner", "guarded").await;
    let version = next["version"].as_i64().unwrap();
    let hold_id = next["mergeHold"]["id"].as_str().unwrap().to_owned();

    // Missing/blank/oversized reason and unknown fields are rejected without audit.
    let too_long = "x".repeat(4001);
    for (status, body) in [
        (
            StatusCode::BAD_REQUEST,
            json!({"version": version, "holdId": hold_id, "reason": "   "}),
        ),
        (
            StatusCode::BAD_REQUEST,
            json!({"version": version, "holdId": hold_id, "reason": too_long}),
        ),
        (
            StatusCode::BAD_REQUEST,
            json!({
                "version": version,
                "holdId": hold_id,
                "reason": "Spoofed actor",
                "actor": "other-planner",
            }),
        ),
    ] {
        let response = delegated_release(&registry, "alpha-planner", "guarded", body).await;
        assert_eq!(response.status(), status);
    }

    let missing_quote = caller_request(
        &registry.api,
        Method::POST,
        "/v1/tasks/guarded/commands",
        "alpha-planner",
        json!({"release": {"version": version, "holdId": hold_id, "reason": "Operator asked"}}),
    )
    .await;
    assert_eq!(missing_quote.status(), StatusCode::BAD_REQUEST);

    // Operator key (no planner thread) and scratch thread (no active project) are forbidden without audit.
    let valid = json!({
        "version": version,
        "holdId": hold_id,
        "reason": "Operator asked",
    });
    let operator_resp = post_as(
        &registry.api,
        "/v1/tasks/guarded/commands",
        &BOARD_KEY,
        &json!({"release": {"version": version, "holdId": hold_id, "reason": "Operator asked", "relayed": "Release it"}}),
    )
    .await;
    assert_eq!(operator_resp.status(), StatusCode::FORBIDDEN);
    let scratch_resp = delegated_release(&registry, SCRATCH_AGENT, "guarded", valid.clone()).await;
    assert_eq!(scratch_resp.status(), StatusCode::FORBIDDEN);
    let unauth_resp = post_as(
        &registry.api,
        "/v1/tasks/guarded/commands",
        &[99; 32],
        &json!({"release": valid}),
    )
    .await;
    assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);
    assert!(actions_as(&registry, "alpha-planner").await.is_empty());

    // Stale version and wrong hold identity are refused and audited as refused.
    let stale_version = delegated_release(
        &registry,
        "alpha-planner",
        "guarded",
        json!({"version": version + 1, "holdId": hold_id, "reason": "Stale version"}),
    )
    .await;
    assert_eq!(stale_version.status(), StatusCode::CONFLICT);
    let wrong_hold = delegated_release(
        &registry,
        "alpha-planner",
        "guarded",
        json!({"version": version, "holdId": "mh_wrong", "reason": "Wrong hold"}),
    )
    .await;
    assert_eq!(wrong_hold.status(), StatusCode::CONFLICT);

    assert!(
        registry
            .service
            .task("guarded")
            .await
            .unwrap()
            .task
            .merge_hold()
            .is_some()
    );
    let recorded = actions_as(&registry, "alpha-planner").await;
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0]["outcome"], "refused");
    assert_eq!(recorded[1]["outcome"], "refused");
}

#[tokio::test]
async fn a_stale_proof_before_merge_hold_release_refuses_without_audit() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    admit_operator_held(&registry, "stale-proof", "Operator check").await;
    let next = next_as(&registry, "alpha-planner", "stale-proof").await;
    let body = json!({
        "version": next["version"],
        "holdId": next["mergeHold"]["id"],
        "reason": "Operator asked",
    });

    let request = delegated_release(&registry, "alpha-planner", "stale-proof", body);
    tokio::pin!(request);
    let held = registry.service.state.lock().await;
    assert!(futures_util::poll!(&mut request).is_pending());
    let withdraw = registry.service.state.lock();
    tokio::pin!(withdraw);
    assert!(futures_util::poll!(&mut withdraw).is_pending());
    drop(held);
    assert!(futures_util::poll!(&mut request).is_pending());
    {
        let mut state = withdraw.await;
        state.enrolled_planners.clear();
        registry.archived.store(true, Ordering::Relaxed);
    }
    let response = request.await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(
        registry
            .service
            .task("stale-proof")
            .await
            .unwrap()
            .task
            .merge_hold()
            .is_some()
    );
    let state = registry.service.state.lock().await;
    assert!(state.store.planner_actions(10).unwrap().is_empty());
}

#[tokio::test]
async fn a_merge_hold_release_is_never_reported_done_without_its_audit_record() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    admit_operator_held(&registry, "audited", "Operator check").await;
    let next = next_as(&registry, "alpha-planner", "audited").await;
    let body = json!({
        "version": next["version"],
        "holdId": next["mergeHold"]["id"],
        "reason": "Operator asked",
    });

    // If the pre-mutation audit write fails, nothing changes.
    database(&registry)
        .execute_batch(
            "CREATE TRIGGER fail_intent BEFORE INSERT ON planner_actions
             BEGIN SELECT RAISE(ABORT, 'injected intent failure'); END;",
        )
        .unwrap();
    let failed_intent =
        delegated_release(&registry, "alpha-planner", "audited", body.clone()).await;
    assert_eq!(failed_intent.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        registry
            .service
            .task("audited")
            .await
            .unwrap()
            .task
            .merge_hold()
            .is_some()
    );
    assert!(actions_as(&registry, "alpha-planner").await.is_empty());

    // If the outcome write fails after mutation, caller gets 503 and pending row stays durable.
    database(&registry)
        .execute_batch(
            "DROP TRIGGER fail_intent;
             CREATE TRIGGER fail_outcome BEFORE UPDATE ON planner_actions
             BEGIN SELECT RAISE(ABORT, 'injected outcome failure'); END;",
        )
        .unwrap();
    let failed_outcome =
        delegated_release(&registry, "alpha-planner", "audited", body.clone()).await;
    assert_eq!(failed_outcome.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        json_body(failed_outcome).await["error"]
            .as_str()
            .unwrap()
            .starts_with("The change was saved, but its audit outcome could not be recorded.")
    );
    assert_eq!(
        registry
            .service
            .task("audited")
            .await
            .unwrap()
            .task
            .merge_hold(),
        None
    );
    let recorded = actions_as(&registry, "alpha-planner").await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["outcome"], "pending");

    // Retrying while outcome writes still fail must NOT report 200 OK or add a duplicate row.
    let still_failing =
        delegated_release(&registry, "alpha-planner", "audited", body.clone()).await;
    assert_eq!(still_failing.status(), StatusCode::SERVICE_UNAVAILABLE);
    let while_pending = actions_as(&registry, "alpha-planner").await;
    assert_eq!(while_pending.len(), 1);
    assert_eq!(while_pending[0]["outcome"], "pending");

    // Once outcome writes recover, retry records `applied` on that exact record and returns 200.
    database(&registry)
        .execute_batch("DROP TRIGGER fail_outcome;")
        .unwrap();
    let retry = delegated_release(&registry, "alpha-planner", "audited", body).await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(json_body(retry).await["changed"], false);
    let after_retry = actions_as(&registry, "alpha-planner").await;
    assert_eq!(after_retry.len(), 1);
    assert_eq!(after_retry[0]["outcome"], "applied");
}

#[tokio::test]
async fn a_pre_mutation_interruption_never_claims_an_independent_operator_change() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    // Pre-mutation interruption (pending intent with no linked task event) followed by an
    // independent operator release must NOT be falsely attributed to the pending intent.
    admit_operator_held(&registry, "interrupted", "Operator check").await;
    let interrupted_next = next_as(&registry, "alpha-planner", "interrupted").await;
    let interrupted_version = interrupted_next["version"].as_i64().unwrap();
    let interrupted_hold_id = interrupted_next["mergeHold"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let pending_change = json!({
        "version": interrupted_version,
        "holdId": interrupted_hold_id,
    });
    {
        let state = registry.service.state.lock().await;
        state
            .store
            .begin_planner_action(&nucleus_store::PlannerActionIntent {
                actor: "alpha-planner",
                action: "merge_hold.release",
                target: "interrupted",
                change: &pending_change,
                reason: "Interrupted before commit",
                at_ms: now_ms(),
            })
            .unwrap();
    }
    let operator_release = post_as(
        &registry.api,
        "/v1/tasks/interrupted/commands",
        &BOARD_KEY,
        &json!("release"),
    )
    .await;
    assert_eq!(operator_release.status(), StatusCode::OK);

    let after_operator = delegated_release(
        &registry,
        "alpha-planner",
        "interrupted",
        json!({
            "version": interrupted_version,
            "holdId": interrupted_hold_id,
            "reason": "Retry after pre-mutation crash",
        }),
    )
    .await;
    assert_eq!(after_operator.status(), StatusCode::CONFLICT);
    let all_actions = actions_as(&registry, "alpha-planner").await;
    let interrupted_actions: Vec<_> = all_actions
        .iter()
        .filter(|row| row["target"] == "interrupted")
        .collect();
    assert_eq!(interrupted_actions.len(), 2);
    assert_eq!(interrupted_actions[0]["outcome"], "refused");
    assert_eq!(interrupted_actions[1]["outcome"], "pending");
}

#[tokio::test]
async fn a_verified_planner_amends_an_operator_merge_hold_with_reason_and_audit() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    admit_operator_held(&registry, "amend-held", "Operator check").await;

    let next = next_as(&registry, "alpha-planner", "amend-held").await;
    let version = next["version"].as_i64().unwrap();
    let hold_id = next["mergeHold"]["id"].as_str().unwrap().to_owned();

    // Unchanged merge hold is refused and audited as refused.
    let unchanged = delegated_amend(
        &registry,
        "alpha-planner",
        "amend-held",
        json!({
            "version": version,
            "holdId": hold_id,
            "reason": "Did not change hold",
            "brief": held_brief("Operator check"),
        }),
    )
    .await;
    assert_eq!(unchanged.status(), StatusCode::CONFLICT);

    // Stale briefVersion is refused.
    let stale_brief = delegated_amend(
        &registry,
        "alpha-planner",
        "amend-held",
        json!({
            "version": version,
            "holdId": hold_id,
            "reason": "Remove hold",
            "brief": unheld_brief(),
            "briefVersion": 99,
        }),
    )
    .await;
    assert_eq!(stale_brief.status(), StatusCode::CONFLICT);

    // Removing the operator-owned merge hold via delegated amendment succeeds and audits without brief text.
    let removed = delegated_amend(
        &registry,
        "alpha-planner",
        "amend-held",
        json!({
            "version": version,
            "holdId": hold_id,
            "reason": "Operator asked to remove brief hold",
            "brief": unheld_brief(),
            "briefVersion": 1,
        }),
    )
    .await;
    assert_eq!(removed.status(), StatusCode::OK);
    let body = json_body(removed).await;
    assert_eq!(body["changed"], true);
    assert_eq!(
        registry
            .service
            .task("amend-held")
            .await
            .unwrap()
            .task
            .merge_hold(),
        None
    );

    // Exact retry returns changed: false.
    let retry = delegated_amend(
        &registry,
        "alpha-planner",
        "amend-held",
        json!({
            "version": version,
            "holdId": hold_id,
            "reason": "Operator asked to remove brief hold",
            "brief": unheld_brief(),
            "briefVersion": 1,
        }),
    )
    .await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(json_body(retry).await["changed"], false);

    // Audit contains digest/version/holdId, never the brief text.
    let recorded = actions_as(&registry, "alpha-planner").await;
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0]["action"], "merge_hold.amend");
    assert_eq!(recorded[0]["outcome"], "applied");
    assert!(recorded[0]["change"]["briefDigest"].is_string());
    assert!(recorded[0]["change"].get("brief").is_none());
    assert_eq!(recorded[1]["outcome"], "refused");
    assert_eq!(recorded[2]["outcome"], "refused");

    // Planner-owned merge hold cannot be amended through the delegated operator-hold route.
    submit_held(&registry, "alpha-planner", "planner-amend").await;
    let p_next = next_as(&registry, "alpha-planner", "planner-amend").await;
    let p_refused = delegated_amend(
        &registry,
        "alpha-planner",
        "planner-amend",
        json!({
            "version": p_next["version"],
            "holdId": p_next["mergeHold"]["id"],
            "reason": "Should not use delegated route for planner hold",
            "brief": unheld_brief(),
        }),
    )
    .await;
    assert_eq!(p_refused.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn delegated_amend_replacement_preserves_operator_ownership() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    claim(&registry, "alpha-planner").await;
    admit_operator_held(&registry, "replace-held", "Initial operator check").await;

    let before = next_as(&registry, "alpha-planner", "replace-held").await;
    let version = before["version"].as_i64().unwrap();
    let old_hold_id = before["mergeHold"]["id"].as_str().unwrap().to_owned();

    // Replace the operator merge hold reason through the delegated amendment route.
    let replaced = delegated_amend(
        &registry,
        "alpha-planner",
        "replace-held",
        json!({
            "version": version,
            "holdId": old_hold_id,
            "reason": "Operator asked to narrow the merge hold reason",
            "brief": held_brief("Updated operator check"),
        }),
    )
    .await;
    assert_eq!(replaced.status(), StatusCode::OK);
    assert_eq!(json_body(replaced).await["changed"], true);

    // The replacement hold stays operator-owned with a fresh hold identity, while
    // the audit records the verified planner as the delegated actor.
    let after = next_as(&registry, "alpha-planner", "replace-held").await;
    assert_eq!(after["mergeHold"]["by"], "operator");
    assert_eq!(after["mergeHold"]["actor"], "fixture-operator");
    assert_eq!(after["mergeHold"]["reason"], "Updated operator check");
    let new_hold_id = after["mergeHold"]["id"].as_str().unwrap().to_owned();
    assert_ne!(new_hold_id, old_hold_id);

    let recorded = actions_as(&registry, "alpha-planner").await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["actor"], "alpha-planner");
    assert_eq!(recorded[0]["action"], "merge_hold.amend");
    assert_eq!(recorded[0]["outcome"], "applied");

    // Ordinary release and amendment by the acting / claimed planner remain refused!
    assert_refused(&registry, "alpha-planner", "replace-held").await;

    // Delegated release with the stale hold ID is refused; the new hold ID succeeds.
    let stale_id = delegated_release(
        &registry,
        "alpha-planner",
        "replace-held",
        json!({
            "version": after["version"],
            "holdId": old_hold_id,
            "reason": "Old hold id",
        }),
    )
    .await;
    assert_eq!(stale_id.status(), StatusCode::CONFLICT);

    let lifted = delegated_release(
        &registry,
        "alpha-planner",
        "replace-held",
        json!({
            "version": after["version"],
            "holdId": new_hold_id,
            "reason": "Operator later approved lifting the updated hold",
        }),
    )
    .await;
    assert_eq!(lifted.status(), StatusCode::OK);
    assert_eq!(
        registry
            .service
            .task("replace-held")
            .await
            .unwrap()
            .task
            .merge_hold(),
        None
    );
}
