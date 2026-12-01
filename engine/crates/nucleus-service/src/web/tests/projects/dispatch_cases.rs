use super::*;

use nucleus_store::{DispatchMode, DispatchSettings};

const SETTINGS: &str = "/v1/settings/dispatch";
const CHANGE: &str = "/v1/planner/settings/dispatch";
const ACTIONS: &str = "/v1/planner/actions";
const PLANNER: &str = "alpha-planner";

async fn read(registry: &Registry, path: &str) -> Value {
    let response = caller_request(&registry.api, Method::GET, path, PLANNER, Value::Null).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    json_body(response).await
}

async fn change(registry: &Registry, actor: &str, revision: &Value, change: Value) -> Response {
    let body = json!({"revision": revision, "reason": "Asked in chat", "change": change});
    caller_request(&registry.api, Method::POST, CHANGE, actor, body).await
}

/// Each recorded action's requested change and outcome, oldest first.
async fn audit(registry: &Registry) -> Vec<(Value, String)> {
    let actions = read(registry, ACTIONS).await;
    let mut audit: Vec<_> = actions
        .as_array()
        .expect("actions")
        .iter()
        .map(|action| {
            assert_eq!(action["actor"], PLANNER);
            assert_eq!(action["action"], "dispatch.set");
            assert_eq!(action["target"], "dispatch");
            assert_eq!(action["reason"], "Asked in chat");
            assert!(action["atMs"].as_u64().unwrap() > 0);
            (
                action["change"].clone(),
                action["outcome"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    audit.reverse();
    audit
}

fn saved(registry: &Registry) -> DispatchSettings {
    registry
        .service
        .settings
        .read::<DispatchSettings>()
        .unwrap()
        .value
}

async fn published(registry: &Registry) -> Option<DispatchSettings> {
    registry
        .service
        .state
        .lock()
        .await
        .settings
        .dispatch
        .clone()
}

fn database(registry: &Registry) -> rusqlite::Connection {
    let root = registry.service.storage.database().path();
    rusqlite::Connection::open(root.join("engine.sqlite")).unwrap()
}

#[tokio::test]
async fn a_planner_changes_every_dispatch_setting_with_an_audited_reason() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    registry.enroll("beta-planner").await;
    let (_, beta) = planner_projects(&registry).await;
    let before = read(&registry, SETTINGS).await;
    let requested = json!({
        "mode": "held",
        "usage": "high",
        "usageUntilMs": now_ms() + 60_000,
        "heavySlots": 2,
        "totalSlots": 7,
        "projectDefaultSlots": 3,
        "projectSlotOverrides": {&beta: 1},
        "threadRetentionDays": 9,
        "threadRetentionIntervalHours": 6,
        "plannerModel": {"provider": "codex", "model": "fixture-model", "effort": "low"},
    });
    // The request names every stored field, so a new one needs a case here.
    assert_eq!(
        requested.as_object().unwrap().keys().collect::<Vec<_>>(),
        before["value"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>()
    );
    let changes = registry.service.settings_changes.subscribe();
    let body = json!({
        "revision": before["revision"], "reason": "  Asked in chat \n", "change": requested,
    });
    let response = caller_request(&registry.api, Method::POST, CHANGE, PLANNER, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let answer = json_body(response).await;
    assert_eq!(answer["changed"], true);
    assert_eq!(answer["value"], requested);
    assert_ne!(answer["revision"], before["revision"]);
    assert!(changes.has_changed().unwrap(), "the board resyncs");
    let after = read(&registry, SETTINGS).await;
    assert_eq!(after["value"], requested);
    assert_eq!(after["revision"], answer["revision"]);
    assert_eq!(published(&registry).await, Some(saved(&registry)));
    assert_eq!(audit(&registry).await, [(requested, "applied".to_owned())]);

    // One field leaves the others alone, and the record outlives a restart.
    let narrow = json!({"totalSlots": 8});
    let response = change(&registry, PLANNER, &after["revision"], narrow.clone()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut expected = after["value"].clone();
    expected["totalSlots"] = json!(8);
    assert_eq!(json_body(response).await["value"], expected);
    let recorded = read(&registry, ACTIONS).await;
    assert_eq!(recorded.as_array().unwrap().len(), 2);
    assert_eq!(recorded[0]["change"], narrow);
    let registry = registry.reopen();
    let operator = json_body(get_as(&registry.api, ACTIONS, &BOARD_KEY).await).await;
    assert_eq!(operator, recorded);
}

#[tokio::test]
async fn a_planner_stop_wakes_held_runs() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let head: Head = "a".repeat(40).parse().unwrap();
    let (mut holder, _, _) = crate::tests::reservation("holder", Entry::Brief, &head);
    let instance = holder.run().unwrap().launch().instance.clone();
    holder.record_send(&instance, 1).unwrap();
    let revision = read(&registry, SETTINGS).await["revision"].clone();
    let later = tokio::time::Instant::now() + Duration::from_hours(1);
    {
        let mut state = registry.service.state.lock().await;
        state
            .store
            .create_with_facts(
                &holder,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        state
            .schedule
            .wake("holder", later, crate::schedule::Priority::Refresh);
    }
    let response = change(&registry, PLANNER, &revision, json!({"mode": "stopped"})).await;
    assert_eq!(response.status(), StatusCode::OK);
    let state = registry.service.state.lock().await;
    assert_eq!(
        state.settings.dispatch.as_ref().unwrap().mode,
        DispatchMode::Stopped
    );
    assert!(state.schedule.due("holder").expect("stop wake") <= tokio::time::Instant::now());
}

#[tokio::test]
async fn dispatch_changes_need_a_reason_and_a_project_bound_planner() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let before = read(&registry, SETTINGS).await;
    let revision = &before["revision"];
    let request = |reason: &str| json!({"revision": revision, "reason": reason, "change": {"mode": "paused"}});
    let send = |actor: &'static str, body: Value| {
        caller_request(&registry.api, Method::POST, CHANGE, actor, body)
    };

    for reason in ["", " \n\t ", &"x".repeat(4001)] {
        let response = send(PLANNER, request(reason)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            json_body(response).await["error"],
            ServiceError::PlannerActionReason.to_string()
        );
    }
    let missing = json!({"revision": revision, "change": {"mode": "paused"}});
    assert_eq!(
        send(PLANNER, missing).await.status(),
        StatusCode::BAD_REQUEST
    );
    // The caller's thread is the actor. A request can't name another.
    let mut named = request("Not mine to name");
    named["actor"] = json!("beta-planner");
    assert_eq!(send(PLANNER, named).await.status(), StatusCode::BAD_REQUEST);

    for actor in ["child", "closed"] {
        let response = registry
            .inline_command(actor, send(actor, request("Not mine to do")))
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{actor}");
    }
    // A verified thread with no project keeps its reads but not this command.
    let scratch = registry
        .inline_command(
            SCRATCH_AGENT,
            send(SCRATCH_AGENT, request("From a scratch folder")),
        )
        .await;
    assert_eq!(scratch.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(scratch).await["error"],
        ServiceError::PlannerActionAuthority.to_string()
    );
    let scratch_read = caller_request(
        &registry.api,
        Method::GET,
        SETTINGS,
        SCRATCH_AGENT,
        Value::Null,
    )
    .await;
    assert_eq!(scratch_read.status(), StatusCode::OK);
    let operator = post_as(&registry.api, CHANGE, &BOARD_KEY, &request("Operator")).await;
    assert_eq!(operator.status(), StatusCode::FORBIDDEN);
    let forged = post_as(&registry.api, CHANGE, &[1; 32], &request("Forged")).await;
    assert_eq!(forged.status(), StatusCode::UNAUTHORIZED);
    let direct = caller_request(
        &registry.api,
        Method::PUT,
        SETTINGS,
        PLANNER,
        json!({"revision": revision, "value": before["value"]}),
    )
    .await;
    assert_eq!(direct.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(direct).await["error"],
        "settings writes require an operator"
    );

    assert_eq!(read(&registry, SETTINGS).await, before);
    assert_eq!(read(&registry, ACTIONS).await, json!([]));
    let longest = send(PLANNER, request(&"x".repeat(4000))).await;
    assert_eq!(longest.status(), StatusCode::OK);
}

#[tokio::test]
async fn refused_changes_are_audited_and_a_repeat_of_the_stored_state_is_done() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let first = read(&registry, SETTINGS).await["revision"].clone();
    let pause = json!({"mode": "paused"});
    let applied = json_body(change(&registry, PLANNER, &first, pause.clone()).await).await;

    // A retry after a lost answer is done and records nothing.
    let changes = registry.service.settings_changes.subscribe();
    let retry = change(&registry, PLANNER, &first, pause.clone()).await;
    assert_eq!(retry.status(), StatusCode::OK);
    let retry = json_body(retry).await;
    assert_eq!(retry["changed"], false);
    assert_eq!(retry["revision"], applied["revision"]);
    assert!(!changes.has_changed().unwrap());
    assert_eq!(audit(&registry).await.len(), 1);

    // Once the operator moves on, the old request is stale.
    let mut value = applied["value"].clone();
    value["mode"] = json!("running");
    let operator = put_settings(
        &registry.api,
        SETTINGS,
        &BOARD_KEY,
        &json!({"revision": applied["revision"], "value": value}),
    )
    .await;
    assert_eq!(operator.status(), StatusCode::OK);
    let current = read(&registry, SETTINGS).await;
    let stale = change(&registry, PLANNER, &first, pause.clone()).await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);

    let invalid = json!({"heavySlots": 9, "totalSlots": 2});
    let response = change(&registry, PLANNER, &current["revision"], invalid.clone()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(response).await["error"],
        "heavy slots cannot exceed total slots"
    );
    // A request that doesn't name Dispatch fields never reaches the audit.
    for unusable in [
        json!({"globalSlots": 1}),
        json!({"totalSlots": "many"}),
        json!({"plannerModel": {"provider": "codex", "model": "m", "token": "secret"}}),
    ] {
        let response = change(&registry, PLANNER, &current["revision"], unusable).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(read(&registry, SETTINGS).await, current);
    assert_eq!(published(&registry).await, Some(saved(&registry)));
    // The operator's own write adds no planner action.
    assert_eq!(
        audit(&registry).await,
        [
            (pause.clone(), "applied".to_owned()),
            (pause, "refused".to_owned()),
            (invalid, "refused".to_owned()),
        ]
    );
}

#[tokio::test]
async fn a_proof_that_goes_stale_before_the_change_refuses_it() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let before = read(&registry, SETTINGS).await;
    let request = change(
        &registry,
        PLANNER,
        &before["revision"],
        json!({"mode": "stopped"}),
    );
    tokio::pin!(request);
    // Queue on the state lock behind the request's admission check, so the
    // proof is withdrawn before the handler takes the lock to change anything.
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
    let response = registry.inline_command(PLANNER, request).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        saved(&registry),
        serde_json::from_value(before["value"].clone()).unwrap()
    );
    let state = registry.service.state.lock().await;
    assert!(state.store.planner_actions(10).unwrap().is_empty());
}

#[tokio::test]
async fn a_dispatch_change_is_never_reported_done_without_its_record() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let before = read(&registry, SETTINGS).await;
    let pause = json!({"mode": "paused"});
    database(&registry)
        .execute_batch(
            "CREATE TRIGGER fail_intent BEFORE INSERT ON planner_actions
             BEGIN SELECT RAISE(ABORT, 'injected intent failure'); END;",
        )
        .unwrap();
    let response = change(&registry, PLANNER, &before["revision"], pause.clone()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(read(&registry, SETTINGS).await, before);
    assert!(audit(&registry).await.is_empty());

    database(&registry)
        .execute_batch(
            "DROP TRIGGER fail_intent;
             CREATE TRIGGER fail_outcome BEFORE UPDATE ON planner_actions
             BEGIN SELECT RAISE(ABORT, 'injected outcome failure'); END;",
        )
        .unwrap();
    let response = change(&registry, PLANNER, &before["revision"], pause.clone()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        json_body(response).await["error"]
            .as_str()
            .unwrap()
            .starts_with("The change was saved, but its audit outcome could not be recorded.")
    );
    assert_eq!(saved(&registry).mode, DispatchMode::Paused);
    assert_eq!(published(&registry).await, Some(saved(&registry)));
    assert_eq!(
        audit(&registry).await,
        [(pause.clone(), "pending".to_owned())]
    );
    let retry = change(&registry, PLANNER, &before["revision"], pause).await;
    assert_eq!(json_body(retry).await["changed"], false);
    assert_eq!(audit(&registry).await.len(), 1);
}
