use super::*;

use std::os::unix::fs::symlink;

use nucleus_store::{EngineSettings, Hosts, StoragePlacement};

const HOSTS_SETTINGS: &str = "/v1/settings/hosts";
const HOSTS_CHANGE: &str = "/v1/planner/settings/hosts";
const STORAGE_SETTINGS: &str = "/v1/settings/storage";
const STORAGE_CHANGE: &str = "/v1/planner/settings/storage";
const ACTIONS: &str = "/v1/planner/actions";
const PLANNER: &str = "alpha-planner";

async fn read(registry: &Registry, path: &str) -> Value {
    let response = caller_request(&registry.api, Method::GET, path, PLANNER, Value::Null).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    json_body(response).await
}

async fn send_change(
    registry: &Registry,
    path: &str,
    actor: &str,
    revision: &Value,
    change: Value,
) -> Response {
    let body = json!({"revision": revision, "reason": "Asked in chat", "change": change});
    caller_request(&registry.api, Method::POST, path, actor, body).await
}

/// Each recorded action's (action, target, change, outcome), oldest first.
async fn audit(registry: &Registry) -> Vec<(String, String, Value, String)> {
    let actions = read(registry, ACTIONS).await;
    let mut audit: Vec<_> = actions
        .as_array()
        .expect("actions")
        .iter()
        .map(|action| {
            assert_eq!(action["actor"], PLANNER);
            assert_eq!(action["reason"], "Asked in chat");
            assert!(action["atMs"].as_u64().unwrap() > 0);
            (
                action["action"].as_str().unwrap().to_owned(),
                action["target"].as_str().unwrap().to_owned(),
                action["change"].clone(),
                action["outcome"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    audit.reverse();
    audit
}

fn database(registry: &Registry) -> rusqlite::Connection {
    let root = registry.service.storage.database().path();
    rusqlite::Connection::open(root.join("engine.sqlite")).unwrap()
}

fn saved_hosts(registry: &Registry) -> Hosts {
    registry.service.settings.read::<Hosts>().unwrap().value
}

fn saved_storage(registry: &Registry) -> EngineSettings {
    registry
        .service
        .settings
        .read::<EngineSettings>()
        .unwrap()
        .value
}

#[tokio::test]
async fn a_planner_updates_hosts_with_audit_while_active_host_stays_unchanged() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let before = read(&registry, HOSTS_SETTINGS).await;
    let requested = json!({
        "t3": {
            "endpoint": "http://127.0.0.1:4100/",
            "credentialRef": "T3_SYNTHETIC_KEY",
        }
    });
    assert_eq!(
        requested.as_object().unwrap().keys().collect::<Vec<_>>(),
        before["settings"]["value"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>()
    );
    let changes = registry.service.settings_changes.subscribe();
    let body = json!({
        "revision": before["settings"]["revision"],
        "reason": "  Asked in chat \n",
        "change": requested,
    });
    let response = caller_request(&registry.api, Method::POST, HOSTS_CHANGE, PLANNER, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let answer = json_body(response).await;
    assert_eq!(answer["changed"], true);
    assert_eq!(answer["settings"]["value"], requested);
    assert_ne!(
        answer["settings"]["revision"],
        before["settings"]["revision"]
    );
    assert_eq!(answer["active"], before["active"]);
    assert!(changes.has_changed().unwrap(), "the board resyncs");

    let after = read(&registry, HOSTS_SETTINGS).await;
    assert_eq!(after["settings"], answer["settings"]);
    assert_eq!(after["active"], before["active"]);
    assert_eq!(
        saved_hosts(&registry).t3.unwrap().credential_ref,
        "T3_SYNTHETIC_KEY"
    );
    assert_eq!(
        audit(&registry).await,
        [(
            "hosts.set".to_owned(),
            "hosts".to_owned(),
            requested,
            "applied".to_owned(),
        )]
    );

    // Clearing t3 back to null is audited and outlives a restart.
    let cleared = json!({"t3": null});
    let response = send_change(
        &registry,
        HOSTS_CHANGE,
        PLANNER,
        &after["settings"]["revision"],
        cleared.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["settings"]["value"], cleared);
    assert!(saved_hosts(&registry).t3.is_none());
    let recorded = read(&registry, ACTIONS).await;
    assert_eq!(recorded.as_array().unwrap().len(), 2);
    let registry = registry.reopen();
    let operator = json_body(get_as(&registry.api, ACTIONS, &BOARD_KEY).await).await;
    assert_eq!(operator, recorded);
}

#[tokio::test]
async fn hosts_validators_and_secret_hygiene_keep_secrets_out_of_audit_and_errors() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let before = read(&registry, HOSTS_SETTINGS).await;
    let revision = &before["settings"]["revision"];

    // Secret-bearing or malformed payloads are rejected before recording audit intent.
    let secret_cases = [
        (
            json!({"t3": {"endpoint": "http://user:fixture-password@localhost:8000", "credentialRef": "T3_TEST_KEY"}}),
            "fixture-password",
        ),
        (
            json!({"t3": {"endpoint": "http://localhost:8000/?token=fixture-query-secret", "credentialRef": "T3_TEST_KEY"}}),
            "fixture-query-secret",
        ),
        (
            json!({"t3": {"endpoint": "http://localhost:8000/#fixture-frag-secret", "credentialRef": "T3_TEST_KEY"}}),
            "fixture-frag-secret",
        ),
        (
            json!({"t3": {"endpoint": "http://localhost:8000", "credentialRef": "fixture-raw-bearer"}}),
            "fixture-raw-bearer",
        ),
        (
            json!({"t3": {"endpoint": "http://localhost:8000", "credentialRef": "T3_TEST_KEY", "bearer": "fixture-extra-secret"}}),
            "fixture-extra-secret",
        ),
        (
            json!({"t3": "http://user:probe-wrong-type-secret@127.0.0.1:4500/"}),
            "probe-wrong-type-secret",
        ),
        (
            json!({"t3": {"endpoint": "http://127.0.0.1:4500/", "credentialRef": ["probe-wrong-field-secret"]}}),
            "probe-wrong-field-secret",
        ),
        (json!({"unknownHost": true}), "unknownHost"),
    ];
    for (payload, secret) in &secret_cases {
        let response =
            send_change(&registry, HOSTS_CHANGE, PLANNER, revision, payload.clone()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{payload}");
        let body = json_body(response).await.to_string();
        if *secret != "unknownHost" {
            assert!(!body.contains(secret), "error leaked secret: {body}");
        }
    }
    assert_eq!(read(&registry, ACTIONS).await, json!([]));
    assert_eq!(read(&registry, HOSTS_SETTINGS).await, before);

    // Non-secret host domain violations are audited as refused.
    let non_loopback =
        json!({"t3": {"endpoint": "http://example.com/", "credentialRef": "T3_TEST_KEY"}});
    let bad_path =
        json!({"t3": {"endpoint": "http://localhost:8000/api", "credentialRef": "T3_TEST_KEY"}});
    for invalid in [&non_loopback, &bad_path] {
        let response =
            send_change(&registry, HOSTS_CHANGE, PLANNER, revision, invalid.clone()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{invalid}");
    }
    assert_eq!(read(&registry, HOSTS_SETTINGS).await, before);
    assert_eq!(
        audit(&registry).await,
        [
            (
                "hosts.set".to_owned(),
                "hosts".to_owned(),
                non_loopback,
                "refused".to_owned(),
            ),
            (
                "hosts.set".to_owned(),
                "hosts".to_owned(),
                bad_path,
                "refused".to_owned(),
            ),
        ]
    );
}

#[tokio::test]
async fn a_planner_stages_every_storage_setting_while_active_placement_and_roots_stay_retained() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let before = read(&registry, STORAGE_SETTINGS).await;
    let roots = tempfile::tempdir().unwrap();
    let root = roots.path().canonicalize().unwrap();
    let work = root.join("work");
    let scratch = root.join("scratch");
    let builds = root.join("builds");
    let logs = root.join("logs");
    for dir in [&work, &scratch, &builds, &logs] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let requested = json!({
        "enabled": true,
        "placement": "barge",
        "workRoot": work,
        "scratchRoot": scratch,
        "buildsRoot": builds,
        "logRoot": logs,
        "retention": {"keepNewest": 4, "maxAgeDays": 14},
    });
    // The request names every stored field, so a new one needs a case here.
    assert_eq!(
        requested.as_object().unwrap().keys().collect::<Vec<_>>(),
        before["settings"]["value"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>()
    );
    let changes = registry.service.storage_changes.subscribe();
    let body = json!({
        "revision": before["settings"]["revision"],
        "reason": "  Asked in chat \n",
        "change": requested,
    });
    let response = caller_request(&registry.api, Method::POST, STORAGE_CHANGE, PLANNER, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let answer = json_body(response).await;
    assert_eq!(answer["changed"], true);
    assert_eq!(answer["settings"]["value"], requested);
    assert_ne!(
        answer["settings"]["revision"],
        before["settings"]["revision"]
    );
    // Active placement and pinned roots stay on the running engine's startup roots.
    assert_eq!(answer["active"]["placement"], "internal");
    assert_eq!(answer["active"]["workRoot"], before["active"]["workRoot"]);
    assert_eq!(
        answer["active"]["scratchRoot"],
        before["active"]["scratchRoot"]
    );
    assert_eq!(
        answer["active"]["databaseRoot"],
        before["active"]["databaseRoot"]
    );
    assert!(changes.has_changed().unwrap(), "the board resyncs storage");

    let stored = saved_storage(&registry);
    assert_eq!(stored.placement, StoragePlacement::Barge);
    assert_eq!(stored.work_root.as_deref(), Some(work.as_path()));
    assert_eq!(stored.retention.keep_newest, 4);
    assert_eq!(stored.retention.max_age_days, Some(14));

    // A narrow update replaces only the named field and keeps the rest.
    let narrow = json!({"retention": {"keepNewest": 6, "maxAgeDays": null}});
    let response = send_change(
        &registry,
        STORAGE_CHANGE,
        PLANNER,
        &answer["settings"]["revision"],
        narrow.clone(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let updated = json_body(response).await;
    assert_eq!(updated["settings"]["value"]["placement"], "barge");
    assert_eq!(updated["settings"]["value"]["workRoot"], json!(work));
    assert_eq!(
        updated["settings"]["value"]["retention"],
        json!({"keepNewest": 6, "maxAgeDays": null})
    );
    assert_eq!(
        audit(&registry).await,
        [
            (
                "storage.set".to_owned(),
                "storage".to_owned(),
                requested,
                "applied".to_owned(),
            ),
            (
                "storage.set".to_owned(),
                "storage".to_owned(),
                narrow,
                "applied".to_owned(),
            ),
        ]
    );
}

#[tokio::test]
async fn storage_real_volume_and_retention_validators_refuse_bad_roots() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let before = read(&registry, STORAGE_SETTINGS).await;
    let revision = &before["settings"]["revision"];
    let dir = tempfile::tempdir().unwrap();
    let real_target = dir.path().join("real");
    std::fs::create_dir_all(&real_target).unwrap();
    let link_root = dir.path().join("symlink-work");
    symlink(&real_target, &link_root).unwrap();
    let file_root = dir.path().join("not-a-dir");
    std::fs::write(&file_root, b"fixture").unwrap();

    // Unknown or wrongly-typed fields are rejected before recording an audit intent.
    for unusable in [
        json!({"workVolume": {"mount": "/fixture/volume", "volumeId": "fixture"}}),
        json!({"retention": {"keepNewest": 3, "token": "fixture-secret"}}),
        json!({"placement": "remote"}),
    ] {
        let response = send_change(&registry, STORAGE_CHANGE, PLANNER, revision, unusable).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(read(&registry, ACTIONS).await, json!([]));

    // Real volume/path and retention checks refuse and audit the attempt.
    let refused = [
        json!({"workRoot": link_root}),
        json!({"scratchRoot": file_root}),
        json!({"logRoot": "relative/logs"}),
        json!({"retention": {"keepNewest": 0, "maxAgeDays": null}}),
        json!({"retention": {"keepNewest": 3, "maxAgeDays": 0}}),
    ];
    for invalid in &refused {
        let response = send_change(
            &registry,
            STORAGE_CHANGE,
            PLANNER,
            revision,
            invalid.clone(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{invalid}");
    }
    assert_eq!(
        read(&registry, STORAGE_SETTINGS).await["settings"],
        before["settings"]
    );
    assert_eq!(
        audit(&registry).await,
        refused
            .into_iter()
            .map(|change| (
                "storage.set".to_owned(),
                "storage".to_owned(),
                change,
                "refused".to_owned(),
            ))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn hosts_and_storage_changes_require_a_reason_and_project_bound_planner() {
    for (settings_path, change_path, payload) in [
        (
            HOSTS_SETTINGS,
            HOSTS_CHANGE,
            json!({"t3": {"endpoint": "http://127.0.0.1:4101/", "credentialRef": "T3_KEY_ONE"}}),
        ),
        (
            STORAGE_SETTINGS,
            STORAGE_CHANGE,
            json!({"retention": {"keepNewest": 5, "maxAgeDays": null}}),
        ),
    ] {
        let registry = registry().await;
        registry.enroll(PLANNER).await;
        let before = read(&registry, settings_path).await;
        let revision = &before["settings"]["revision"];
        let request =
            |reason: &str| json!({"revision": revision, "reason": reason, "change": payload});
        let send = |actor: &'static str, body: Value| {
            caller_request(&registry.api, Method::POST, change_path, actor, body)
        };

        for reason in ["", " \n\t ", &"x".repeat(4001)] {
            let response = send(PLANNER, request(reason)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{change_path}");
            assert_eq!(
                json_body(response).await["error"],
                ServiceError::PlannerActionReason.to_string()
            );
        }
        let missing = json!({"revision": revision, "change": payload});
        assert_eq!(
            send(PLANNER, missing).await.status(),
            StatusCode::BAD_REQUEST
        );
        let mut spoofed = request("Not mine to name");
        spoofed["actor"] = json!("beta-planner");
        assert_eq!(
            send(PLANNER, spoofed).await.status(),
            StatusCode::BAD_REQUEST
        );

        for actor in ["child", "closed"] {
            let response = registry
                .inline_command(actor, send(actor, request("Not mine to do")))
                .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{actor}");
        }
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
        let operator = post_as(&registry.api, change_path, &BOARD_KEY, &request("Operator")).await;
        assert_eq!(operator.status(), StatusCode::FORBIDDEN);
        let forged = post_as(&registry.api, change_path, &[1; 32], &request("Forged")).await;
        assert_eq!(forged.status(), StatusCode::UNAUTHORIZED);
        let direct = caller_request(
            &registry.api,
            Method::PUT,
            settings_path,
            PLANNER,
            json!({"revision": revision, "value": before["settings"]["value"]}),
        )
        .await;
        assert_eq!(direct.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            json_body(direct).await["error"],
            "settings writes require an operator"
        );
        assert_eq!(
            read(&registry, settings_path).await["settings"],
            before["settings"]
        );
        assert_eq!(read(&registry, ACTIONS).await, json!([]));
        // Exact 4,000-character reason is accepted.
        let longest = send(PLANNER, request(&"x".repeat(4000))).await;
        assert_eq!(longest.status(), StatusCode::OK, "{change_path}");
    }
}

async fn assert_retry_and_stale_revision(
    registry: &Registry,
    settings_path: &str,
    change_path: &str,
    planned: &Value,
    operator_next: impl FnOnce(Value) -> Value,
    watch: &tokio::sync::watch::Sender<()>,
) {
    let first = read(registry, settings_path).await["settings"]["revision"].clone();
    let applied =
        json_body(send_change(registry, change_path, PLANNER, &first, planned.clone()).await).await;
    let changes = watch.subscribe();
    let retry = send_change(registry, change_path, PLANNER, &first, planned.clone()).await;
    assert_eq!(retry.status(), StatusCode::OK, "{change_path}");
    let retry = json_body(retry).await;
    assert_eq!(retry["changed"], false);
    assert_eq!(
        retry["settings"]["revision"],
        applied["settings"]["revision"]
    );
    assert!(!changes.has_changed().unwrap());

    let next_value = operator_next(applied["settings"]["value"].clone());
    let operator = put_settings(
        &registry.api,
        settings_path,
        &BOARD_KEY,
        &json!({"revision": applied["settings"]["revision"], "value": next_value}),
    )
    .await;
    assert_eq!(operator.status(), StatusCode::OK, "{settings_path}");
    let stale = send_change(registry, change_path, PLANNER, &first, planned.clone()).await;
    assert_eq!(stale.status(), StatusCode::CONFLICT, "{change_path}");
}

#[tokio::test]
async fn retry_and_stale_revision_follow_the_shared_audit_contract() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;

    let host_change =
        json!({"t3": {"endpoint": "http://127.0.0.1:4200/", "credentialRef": "T3_KEY_ONE"}});
    assert_retry_and_stale_revision(
        &registry,
        HOSTS_SETTINGS,
        HOSTS_CHANGE,
        &host_change,
        |_| json!({"t3": {"endpoint": "http://127.0.0.1:4201/", "credentialRef": "T3_KEY_TWO"}}),
        &registry.service.settings_changes,
    )
    .await;

    let storage_change = json!({"retention": {"keepNewest": 7, "maxAgeDays": null}});
    assert_retry_and_stale_revision(
        &registry,
        STORAGE_SETTINGS,
        STORAGE_CHANGE,
        &storage_change,
        |mut value| {
            value["retention"]["keepNewest"] = json!(9);
            value
        },
        &registry.service.storage_changes,
    )
    .await;

    assert_eq!(
        audit(&registry).await,
        [
            (
                "hosts.set".to_owned(),
                "hosts".to_owned(),
                host_change.clone(),
                "applied".to_owned(),
            ),
            (
                "hosts.set".to_owned(),
                "hosts".to_owned(),
                host_change,
                "refused".to_owned(),
            ),
            (
                "storage.set".to_owned(),
                "storage".to_owned(),
                storage_change.clone(),
                "applied".to_owned(),
            ),
            (
                "storage.set".to_owned(),
                "storage".to_owned(),
                storage_change,
                "refused".to_owned(),
            ),
        ]
    );
}

#[tokio::test]
async fn a_stale_proof_refuses_hosts_and_storage_changes_without_recording_audit() {
    for (settings_path, change_path, payload) in [
        (
            HOSTS_SETTINGS,
            HOSTS_CHANGE,
            json!({"t3": {"endpoint": "http://127.0.0.1:4300/", "credentialRef": "T3_KEY_STALE"}}),
        ),
        (
            STORAGE_SETTINGS,
            STORAGE_CHANGE,
            json!({"retention": {"keepNewest": 2, "maxAgeDays": null}}),
        ),
    ] {
        let registry = registry().await;
        registry.enroll(PLANNER).await;
        let before = read(&registry, settings_path).await;
        let request = send_change(
            &registry,
            change_path,
            PLANNER,
            &before["settings"]["revision"],
            payload,
        );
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
        let response = registry.inline_command(PLANNER, request).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{change_path}");
        let after = json_body(get_as(&registry.api, settings_path, &BOARD_KEY).await).await;
        assert_eq!(after["settings"], before["settings"]);
        let state = registry.service.state.lock().await;
        assert!(state.store.planner_actions(10).unwrap().is_empty());
    }
}

async fn assert_audit_custody(
    settings_path: &str,
    change_path: &str,
    action: &str,
    target: &str,
    first_change: Value,
    second_change: Value,
) {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let before = read(&registry, settings_path).await;
    let rev = &before["settings"]["revision"];

    database(&registry)
        .execute_batch(
            "CREATE TRIGGER fail_intent BEFORE INSERT ON planner_actions
             BEGIN SELECT RAISE(ABORT, 'injected intent failure'); END;",
        )
        .unwrap();
    let failed = send_change(&registry, change_path, PLANNER, rev, first_change.clone()).await;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE, "{action}");
    assert_eq!(
        read(&registry, settings_path).await["settings"],
        before["settings"]
    );
    assert!(audit(&registry).await.is_empty());

    database(&registry)
        .execute_batch(
            "DROP TRIGGER fail_intent;
             CREATE TRIGGER fail_outcome BEFORE UPDATE ON planner_actions
             BEGIN SELECT RAISE(ABORT, 'injected outcome failure'); END;",
        )
        .unwrap();
    let unrecorded = send_change(&registry, change_path, PLANNER, rev, first_change.clone()).await;
    assert_eq!(
        unrecorded.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "{action}"
    );
    assert!(
        json_body(unrecorded).await["error"]
            .as_str()
            .unwrap()
            .starts_with("The change was saved, but its audit outcome could not be recorded.")
    );
    let retry = send_change(&registry, change_path, PLANNER, rev, first_change.clone()).await;
    assert_eq!(retry.status(), StatusCode::OK, "{action}");
    assert_eq!(json_body(retry).await["changed"], false);

    database(&registry)
        .execute_batch("DROP TRIGGER fail_outcome;")
        .unwrap();
    let current = read(&registry, settings_path).await;
    registry
        .service
        .unconfirmed_settings_saves
        .store(true, Ordering::Relaxed);
    let uncertain = send_change(
        &registry,
        change_path,
        PLANNER,
        &current["settings"]["revision"],
        second_change.clone(),
    )
    .await;
    assert_eq!(
        uncertain.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "{action}"
    );
    assert_eq!(
        audit(&registry).await,
        [
            (
                action.to_owned(),
                target.to_owned(),
                first_change,
                "pending".to_owned(),
            ),
            (
                action.to_owned(),
                target.to_owned(),
                second_change,
                "uncertain".to_owned(),
            ),
        ]
    );
}

#[tokio::test]
async fn unaudited_or_unconfirmed_hosts_and_storage_changes_are_never_reported_done() {
    assert_audit_custody(
        HOSTS_SETTINGS,
        HOSTS_CHANGE,
        "hosts.set",
        "hosts",
        json!({"t3": {"endpoint": "http://127.0.0.1:4400/", "credentialRef": "T3_KEY_AUDIT"}}),
        json!({"t3": {"endpoint": "http://127.0.0.1:4401/", "credentialRef": "T3_KEY_UNCERTAIN"}}),
    )
    .await;
    assert_audit_custody(
        STORAGE_SETTINGS,
        STORAGE_CHANGE,
        "storage.set",
        "storage",
        json!({"retention": {"keepNewest": 4, "maxAgeDays": null}}),
        json!({"retention": {"keepNewest": 5, "maxAgeDays": null}}),
    )
    .await;
}
