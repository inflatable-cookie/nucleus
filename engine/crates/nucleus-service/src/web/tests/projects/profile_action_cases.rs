use super::*;

use nucleus_store::SubscriptionPause;

const PLANNER: &str = "alpha-planner";
const SETTINGS: &str = "/v1/settings/profiles";
const PAUSES: &str = "/v1/settings/profiles/pauses";
const EDIT: &str = "/v1/planner/settings/profiles";
const PAUSE: &str = "/v1/planner/settings/profiles/pauses";
const ACTIONS: &str = "/v1/planner/actions";
const GROUP: &str = "team / monthly";

async fn read(registry: &Registry, path: &str) -> Value {
    let response = get_as(&registry.api, path, &BOARD_KEY).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    json_body(response).await
}

async fn send(registry: &Registry, path: &str, body: Value) -> Response {
    caller_request(&registry.api, Method::POST, path, PLANNER, body).await
}

fn profile_edit(revision: &Value, change: &Value) -> Value {
    json!({"revision":revision, "reason":"  Asked in chat\n", "change":change})
}

fn pause_edit(action: &str, until_ms: u64) -> Value {
    json!({"action":action, "group":GROUP, "untilMs":until_ms, "reason":"  Asked in chat\n"})
}

fn profile() -> Value {
    json!({
        "name":"Synthetic profile", "group":GROUP,
        "selection":{"id":"fixture","provider":"codex","model":"fixture"},
        "notes":"fixture private note", "featureValues":{"option":"fixture private value"}
    })
}

fn assert_action(action: &Value, command: &str, target: &str, outcome: &str) {
    assert_eq!(action["actor"], PLANNER);
    assert_eq!(action["action"], command);
    assert_eq!(action["target"], target);
    assert_eq!(action["reason"], "Asked in chat");
    assert_eq!(action["outcome"], outcome);
    assert!(action["atMs"].as_u64().unwrap() > 0);
}

async fn configured() -> Registry {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let before = read(&registry, SETTINGS).await;
    let initial = json!({
        "revision":before["revision"], "value":{"profiles":[profile()], "pausedGroups":[GROUP]},
    });
    let response = put_settings(&registry.api, SETTINGS, &BOARD_KEY, &initial).await;
    assert_eq!(response.status(), StatusCode::OK);
    registry
}

#[tokio::test]
async fn profile_edits_share_revision_rules_and_redact_audit_details() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let before = read(&registry, SETTINGS).await;
    let change = json!({"profiles":[profile()], "pausedGroups":[GROUP]});
    let request = profile_edit(&before["revision"], &change);
    let settings_changes = registry.service.settings_changes.subscribe();

    let response = send(&registry, EDIT, request.clone()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let answer = json_body(response).await;
    let saved = read(&registry, SETTINGS).await;
    assert_eq!(answer, json!({"revision":saved["revision"],"changed":true}));
    assert_ne!(saved["revision"], before["revision"]);
    assert_eq!(saved["value"]["profiles"][0]["notes"], profile()["notes"]);
    assert_eq!(
        saved["value"]["profiles"][0]["featureValues"],
        profile()["featureValues"]
    );
    assert_eq!(saved["value"]["pausedGroups"], json!([GROUP]));
    assert!(settings_changes.has_changed().unwrap());

    let response = send(&registry, EDIT, request).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let repeat = send(&registry, EDIT, profile_edit(&saved["revision"], &change)).await;
    assert_eq!(repeat.status(), StatusCode::OK);
    assert_eq!(
        json_body(repeat).await,
        json!({"revision":saved["revision"],"changed":false})
    );

    let mut invalid = profile();
    invalid["token"] = json!("fixture token");
    let bad = send(
        &registry,
        EDIT,
        profile_edit(&saved["revision"], &json!({"profiles":[invalid]})),
    )
    .await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    assert!(!json_body(bad).await.to_string().contains("fixture token"));

    let (left, right) = tokio::join!(
        send(
            &registry,
            EDIT,
            profile_edit(&saved["revision"], &json!({"pausedGroups":[]}))
        ),
        send(
            &registry,
            EDIT,
            profile_edit(&saved["revision"], &json!({"pausedGroups":[GROUP,"other"]}))
        ),
    );
    let mut statuses = [left.status(), right.status()];
    statuses.sort_unstable();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    let current = read(&registry, SETTINGS).await;
    assert_eq!(current["value"]["profiles"], saved["value"]["profiles"]);

    let audit = read(&registry, ACTIONS).await;
    assert_eq!(audit.as_array().unwrap().len(), 4);
    for (action, outcome) in audit
        .as_array()
        .unwrap()
        .iter()
        .zip(["refused", "applied", "refused", "applied"])
    {
        assert_action(action, "profiles.set", "profiles", outcome);
    }
    assert_eq!(
        audit[3]["change"],
        json!({"fields":["pausedGroups","profiles"]})
    );
    assert!(!audit.to_string().contains("fixture private"));
    assert_eq!(read(&registry.reopen(), ACTIONS).await, audit);
}

async fn estimated_pause(registry: &Registry, until_ms: u64) {
    let state = registry.service.state.lock().await;
    assert!(
        state
            .store
            .set_subscription_pause(
                GROUP,
                SubscriptionPause {
                    until_ms,
                    fallback: true
                },
                now_ms(),
            )
            .unwrap()
    );
}

#[tokio::test]
async fn recording_and_clearing_a_reported_pause_uses_its_exact_deadline() {
    let registry = configured().await;
    let until = now_ms() + 60_000;
    estimated_pause(&registry, until + 60_000).await;

    let expired = pause_edit("record", now_ms() - 1);
    let mut unknown = pause_edit("record", until);
    unknown["group"] = json!("unknown subscription");
    for invalid in [expired, unknown] {
        let response = send(&registry, PAUSE, invalid).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(read(&registry, ACTIONS).await, json!([]));

    let old = read(&registry, PAUSES).await;
    assert_eq!(old["limitedGroups"][GROUP], until + 60_000);
    assert_eq!(old["fallbackGroups"], json!([GROUP]));
    let changes = registry.service.profile_usage_changes.subscribe();
    let request = pause_edit("record", until);
    let response = send(&registry, PAUSE, request.clone()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await,
        json!({"group":GROUP,"untilMs":until,"changed":true})
    );
    assert!(changes.has_changed().unwrap());

    for retry in [request, pause_edit("record", until - 1)] {
        let response = send(&registry, PAUSE, retry).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            json_body(response).await,
            json!({"group":GROUP,"untilMs":until,"changed":false})
        );
    }
    let reported = read(&registry, PAUSES).await;
    assert_eq!(reported["limitedGroups"][GROUP], until);
    assert!(reported.get("fallbackGroups").is_none());
    let stale = send(
        &registry,
        PAUSE,
        pause_edit("clear_fallback", until + 60_000),
    )
    .await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let clear = send(&registry, PAUSE, pause_edit("clear_fallback", until)).await;
    assert_eq!(clear.status(), StatusCode::OK);
    assert_eq!(read(&registry, PAUSES).await["limitedGroups"], json!({}));
    assert_eq!(
        read(&registry, SETTINGS).await["value"]["pausedGroups"],
        json!([GROUP])
    );
    let audit = read(&registry, ACTIONS).await;
    assert_eq!(audit.as_array().unwrap().len(), 3);
    assert_action(&audit[0], "profiles.clear-pause", GROUP, "applied");
    assert_eq!(audit[0]["change"], json!({"untilMs":until}));
    assert_action(&audit[1], "profiles.clear-pause", GROUP, "refused");
    assert_action(&audit[2], "profiles.pause", GROUP, "applied");
    assert_eq!(audit[2]["change"], json!({"untilMs":until}));
}

#[tokio::test]
async fn clearing_an_estimate_needs_the_exact_deadline_and_wakes_waiters() {
    let registry = configured().await;
    let until = now_ms() + 60_000;
    estimated_pause(&registry, until).await;
    {
        let mut state = registry.service.state.lock().await;
        state.set_wait("waiting", Some(WaitReason::ProfilePaused));
        state.schedule.park("waiting");
    }
    let changes = registry.service.profile_usage_changes.subscribe();
    let mismatch = send(&registry, PAUSE, pause_edit("clear_fallback", until - 1)).await;
    assert_eq!(mismatch.status(), StatusCode::CONFLICT);
    assert_eq!(read(&registry, PAUSES).await["limitedGroups"][GROUP], until);
    assert!(!changes.has_changed().unwrap());

    let request = pause_edit("clear_fallback", until);
    let cleared = send(&registry, PAUSE, request.clone()).await;
    assert_eq!(cleared.status(), StatusCode::OK);
    assert_eq!(
        json_body(cleared).await,
        json!({"group":GROUP,"changed":true})
    );
    assert!(changes.has_changed().unwrap());
    {
        let state = registry.service.state.lock().await;
        assert!(state.schedule.due("waiting").unwrap() <= tokio::time::Instant::now());
    }
    assert_eq!(
        read(&registry, SETTINGS).await["value"]["pausedGroups"],
        json!([GROUP])
    );
    assert_eq!(read(&registry, PAUSES).await["limitedGroups"], json!({}));

    let repeated = send(&registry, PAUSE, request).await;
    assert_eq!(repeated.status(), StatusCode::CONFLICT);
    let audit = read(&registry, ACTIONS).await;
    assert_eq!(audit.as_array().unwrap().len(), 3);
    assert_action(&audit[0], "profiles.clear-pause", GROUP, "refused");
    assert_action(&audit[1], "profiles.clear-pause", GROUP, "applied");
    assert_action(&audit[2], "profiles.clear-pause", GROUP, "refused");
    assert_eq!(audit[1]["change"], json!({"untilMs":until}));
}

#[tokio::test]
async fn profile_actions_require_a_reason_and_verified_actor() {
    let registry = configured().await;
    let before = read(&registry, SETTINGS).await;
    for (path, request) in [
        (
            EDIT,
            profile_edit(&before["revision"], &json!({"pausedGroups":[]})),
        ),
        (PAUSE, pause_edit("record", now_ms() + 60_000)),
        (PAUSE, pause_edit("clear_fallback", now_ms() + 60_000)),
    ] {
        let disabled = post_as(&registry.api, path, &BOARD_KEY, &request).await;
        assert_eq!(disabled.status(), StatusCode::FORBIDDEN);
        let unauthenticated = post_as(&registry.api, path, &[1; 32], &request).await;
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
        for reason in [Value::Null, json!(" \t "), json!("x".repeat(4001))] {
            let mut invalid = request.clone();
            if reason.is_null() {
                invalid.as_object_mut().unwrap().remove("reason");
            } else {
                invalid["reason"] = reason;
            }
            assert_eq!(
                send(&registry, path, invalid).await.status(),
                StatusCode::BAD_REQUEST
            );
        }
        let mut spoof = request;
        spoof["actor"] = json!("beta-planner");
        assert_eq!(
            send(&registry, path, spoof).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    let scratch = caller_request(
        &registry.api,
        Method::POST,
        PAUSE,
        SCRATCH_AGENT,
        pause_edit("record", now_ms() + 60_000),
    )
    .await;
    assert_eq!(scratch.status(), StatusCode::FORBIDDEN);
    assert_eq!(read(&registry, SETTINGS).await, before);
    assert_eq!(read(&registry, PAUSES).await["limitedGroups"], json!({}));
    assert_eq!(read(&registry, ACTIONS).await, json!([]));
}

#[tokio::test]
async fn profile_actions_recheck_planner_proof_at_mutation() {
    let registry = configured().await;
    let before = read(&registry, SETTINGS).await;
    let profile = profile_edit(&before["revision"], &json!({"pausedGroups":[]}));
    assert_stale_proof(registry, EDIT, profile).await;

    let registry = configured().await;
    let pause = pause_edit("record", now_ms() + 60_000);
    assert_stale_proof(registry, PAUSE, pause).await;
}

async fn assert_stale_proof(registry: Registry, path: &str, body: Value) {
    let before = read(&registry, SETTINGS).await;
    let request = send(&registry, path, body);
    tokio::pin!(request);
    // Withdraw proof after controller admission and before the mutating handler.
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
    assert_eq!(read(&registry, SETTINGS).await, before);
    assert_eq!(read(&registry, PAUSES).await["limitedGroups"], json!({}));
    assert_eq!(read(&registry, ACTIONS).await, json!([]));
}

#[tokio::test]
async fn profile_and_pause_effects_require_audit_custody() {
    let registry = configured().await;
    let before = read(&registry, SETTINGS).await;
    let until = now_ms() + 60_000;
    estimated_pause(&registry, until).await;
    let db = rusqlite::Connection::open(
        registry
            .service
            .storage
            .database()
            .path()
            .join("engine.sqlite"),
    )
    .unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_intent BEFORE INSERT ON planner_actions
         BEGIN SELECT RAISE(ABORT, 'fixture intent failure'); END;",
    )
    .unwrap();
    let edit = profile_edit(&before["revision"], &json!({"pausedGroups":[]}));
    let clear = pause_edit("clear_fallback", until);
    for (path, request) in [(EDIT, edit.clone()), (PAUSE, clear.clone())] {
        let response = send(&registry, path, request).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
    assert_eq!(read(&registry, SETTINGS).await, before);
    assert_eq!(read(&registry, PAUSES).await["limitedGroups"][GROUP], until);
    assert_eq!(read(&registry, ACTIONS).await, json!([]));

    db.execute_batch(
        "DROP TRIGGER fail_intent;
         CREATE TRIGGER fail_outcome BEFORE UPDATE ON planner_actions
         BEGIN SELECT RAISE(ABORT, 'fixture outcome failure'); END;",
    )
    .unwrap();
    for (path, request) in [(EDIT, edit), (PAUSE, clear)] {
        let response = send(&registry, path, request).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            json_body(response).await["error"]
                .as_str()
                .unwrap()
                .contains("audit outcome could not be recorded")
        );
    }
    assert_eq!(
        read(&registry, SETTINGS).await["value"]["pausedGroups"],
        json!([])
    );
    assert_eq!(read(&registry, PAUSES).await["limitedGroups"], json!({}));
    let audit = read(&registry, ACTIONS).await;
    assert_eq!(audit.as_array().unwrap().len(), 2);
    assert_action(&audit[0], "profiles.clear-pause", GROUP, "pending");
    assert_action(&audit[1], "profiles.set", "profiles", "pending");
}
