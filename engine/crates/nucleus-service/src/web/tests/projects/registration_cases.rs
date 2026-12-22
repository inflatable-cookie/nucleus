use super::*;

const EDIT: &str = "/v1/planner/settings/projects";
const AUDIT: &str = "/v1/planner/actions";
const PLANNER: &str = "beta-planner";

async fn setup() -> (Registry, String, String) {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    registry.enroll(PLANNER).await;
    let (alpha, beta) = planner_projects(&registry).await;
    (registry, alpha, beta)
}

async fn read(registry: &Registry, path: &str) -> Value {
    let response = caller_request(&registry.api, Method::GET, path, PLANNER, Value::Null).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    json_body(response).await
}

async fn send(registry: &Registry, body: Value) -> Response {
    caller_request(&registry.api, Method::POST, EDIT, PLANNER, body).await
}

fn request(revision: &str, change: Value) -> Value {
    let mut body = json!({"revision": revision, "reason": "  Asked in chat \n"});
    body["change"] = change;
    body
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

async fn applied(registry: &Registry, body: Value) -> Value {
    let response = send(registry, body).await;
    let status = response.status();
    let answer = json_body(response).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["changed"], true);
    answer
}

fn assert_record(record: &Value, action: &str, target: &str, outcome: &str) {
    assert_eq!(record["action"], action);
    assert_eq!(record["target"], target);
    assert_eq!(record["actor"], PLANNER);
    assert_eq!(record["reason"], "Asked in chat");
    assert_eq!(record["outcome"], outcome);
    assert!(record["atMs"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn metadata_edit_is_revisioned_audited_and_safe_to_repeat() {
    let (registry, alpha, beta) = setup().await;
    let before = read(&registry, PROJECTS).await;
    let revision = before["settings"]["revision"].as_str().unwrap();
    let entry = &before["settings"]["value"]["projects"][&alpha];
    let mut details = entry.clone();
    details["name"] = json!("Renamed project");
    details["requireUpToDateBase"] = json!(true);
    details["preMergeCheck"] = json!("printf '%s' fixture-command-argument");
    let body = request(
        revision,
        json!({"action":"update", "project":alpha, "value":details}),
    );
    let resync = registry.service.project_changes.subscribe();
    let saved = applied(&registry, body.clone()).await;
    assert_ne!(saved["revision"], revision);
    let after = read(&registry, PROJECTS).await;
    let projects = &after["settings"]["value"]["projects"];
    assert_eq!(projects[&alpha], details);
    assert_eq!(
        projects[&beta],
        before["settings"]["value"]["projects"][&beta]
    );
    assert_eq!(after["settings"]["revision"], saved["revision"]);
    assert!(resync.has_changed().unwrap());

    let retry = send(&registry, body).await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(
        json_body(retry).await,
        json!({"revision": saved["revision"], "changed": false})
    );
    let stale = request(
        revision,
        json!({"action":"update", "project":alpha, "value":entry}),
    );
    assert_eq!(send(&registry, stale).await.status(), StatusCode::CONFLICT);
    assert_eq!(read(&registry, PROJECTS).await, after);

    let audit = read(&registry, AUDIT).await;
    assert_eq!(audit.as_array().unwrap().len(), 2);
    assert_record(&audit[0], "project.update", &alpha, "refused");
    assert_record(&audit[1], "project.update", &alpha, "applied");
    assert_eq!(
        audit[1]["change"],
        json!({"fields":["name","requireUpToDateBase","preMergeCheck"], "registerOrigins":[]})
    );
    assert!(!audit.to_string().contains("fixture-command-argument"));
    let registry = registry.reopen();
    let response = get_as(&registry.api, AUDIT, &BOARD_KEY).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await, audit);
}

#[tokio::test]
async fn reassign_and_clear_preserve_route_binding_and_claim_custody() {
    let (registry, alpha, beta) = setup().await;
    registry.enroll("next-planner").await;
    claim(&registry, "alpha-planner").await;
    claim(&registry, "next-planner").await;
    let before = removal_settings(&registry);
    let body = request(
        &before.revision,
        json!({"action":"clear-planner","project":alpha}),
    );
    let cleared = applied(&registry, body.clone()).await;
    let saved = removal_settings(&registry);
    let project = &saved.value.projects[&alpha];
    assert!(project.planner_claim.is_none());
    assert_eq!(
        project.claimed_planner_threads,
        ["alpha-planner", "next-planner"]
    );
    assert_eq!(
        project.repositories,
        before.value.projects[&alpha].repositories
    );
    assert_eq!(
        registry
            .service
            .state
            .lock()
            .await
            .store
            .next_tell()
            .unwrap()
            .unwrap()
            .direct
            .as_deref(),
        Some("alpha-planner")
    );
    let retry = send(&registry, body.clone()).await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(
        json_body(retry).await,
        json!({"revision": cleared["revision"], "changed": false})
    );
    claim(&registry, "alpha-planner").await;
    assert_eq!(send(&registry, body).await.status(), StatusCode::CONFLICT);
    assert_eq!(
        removal_settings(&registry).value.projects[&alpha]
            .planner_claim
            .as_ref()
            .unwrap()
            .thread,
        "alpha-planner"
    );

    let before = removal_settings(&registry);
    let body = request(
        &before.revision,
        json!({"action":"reassign","origin":BETA_REPO.to_ascii_uppercase(),"toProject":alpha}),
    );
    applied(&registry, body.clone()).await;
    let saved = removal_settings(&registry).value;
    assert_eq!(
        saved.projects[&alpha].repositories.last(),
        before.value.projects[&beta].repositories.first()
    );
    assert!(saved.projects[&beta].repositories.is_empty());
    let retry = send(&registry, body).await;
    let status = retry.status();
    let retry = json_body(retry).await;
    assert_eq!(status, StatusCode::OK, "{retry}");
    assert_eq!(retry["changed"], false);
    assert_eq!(
        registry
            .service
            .state
            .lock()
            .await
            .live_planner_project(PLANNER),
        Some(alpha.as_str())
    );
    let audit = read(&registry, AUDIT).await;
    assert_eq!(audit.as_array().unwrap().len(), 3);
    assert_record(&audit[0], "project.reassign", BETA_REPO, "applied");
    assert_eq!(audit[0]["change"], json!({"toProject":alpha}));
    assert_record(&audit[1], "project.clear-planner", &alpha, "refused");
    assert_record(&audit[2], "project.clear-planner", &alpha, "applied");
}

#[tokio::test]
async fn reregistration_uses_the_removal_fence_and_requires_fresh_t3_binding() {
    let (registry, alpha, _) = setup().await;
    let before = removal_settings(&registry);
    let mut restored = before.value.projects[&alpha].clone();
    let repo = restored.repositories.first_mut().unwrap();
    repo.host_project = None;
    repo.host_project_title = None;
    repo.planner_threads.clear();
    let change = json!({"action":"update", "project":alpha, "value":restored});

    let confirmation = json!({"digest":"fixture-digest", "reason":"private removal receipt"});
    seed_pending_project_removal(&registry, &before, &alpha, &confirmation);
    let current = removal_settings(&registry);
    let response = send(&registry, request(&current.revision, change.clone())).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(removal_settings(&registry).value.removed_origin(ALPHA_REPO));

    let registry = registry.reopen();
    registry.enroll(PLANNER).await;
    let contact = caller_request(
        &registry.api,
        Method::GET,
        PROJECTS,
        "alpha-planner",
        Value::Null,
    );
    assert_eq!(contact.await.status(), StatusCode::FORBIDDEN);
    let current = removal_settings(&registry);
    assert!(!current.value.removed[&alpha].cleanup_pending);

    let mut forged = change.clone();
    forged["value"]["repositories"][0]["hostProject"] = json!("alpha-native");
    assert_eq!(
        send(&registry, request(&current.revision, forged))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(removal_settings(&registry).value.removed_origin(ALPHA_REPO));
    let applied = applied(&registry, request(&current.revision, change)).await;
    let current = removal_settings(&registry);
    assert!(!current.value.removed_origin(ALPHA_REPO));
    assert_eq!(current.value.projects[&alpha], restored);
    assert_eq!(current.revision, applied["revision"]);
    let registry = registry.reopen();
    registry.enroll("alpha-planner").await;
    registry.enroll(PLANNER).await;
    let current = removal_settings(&registry);
    assert_eq!(
        current.value.projects[&alpha].repositories[0]
            .host_project
            .as_deref(),
        Some("alpha-native")
    );

    let audit = read(&registry, AUDIT).await;
    assert_eq!(audit.as_array().unwrap().len(), 3);
    assert_record(&audit[0], "project.update", &alpha, "applied");
    assert_eq!(audit[0]["change"]["registerOrigins"], json!([ALPHA_REPO]));
    for entry in &audit.as_array().unwrap()[1..] {
        assert_record(entry, "project.update", &alpha, "refused");
    }
    assert!(!audit.to_string().contains("private removal receipt"));
}

#[tokio::test]
async fn registration_mutations_require_a_reason_and_current_project_proof() {
    let (registry, alpha, _) = setup().await;
    let before = removal_settings(&registry);
    let mut details = before.value.projects[&alpha].clone();
    details.name = "Changed".into();
    let body = request(
        &before.revision,
        json!({"action":"update", "project":alpha,"value":details}),
    );
    let mut missing = body.clone();
    missing.as_object_mut().unwrap().remove("reason");
    assert_eq!(
        send(&registry, missing).await.status(),
        StatusCode::BAD_REQUEST
    );
    for reason in [" \t", &"é".repeat(4001)] {
        let mut invalid = body.clone();
        invalid["reason"] = json!(reason);
        assert_eq!(
            send(&registry, invalid).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    let mut named = body.clone();
    named["actor"] = json!("alpha-planner");
    assert_eq!(
        send(&registry, named).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post_as(&registry.api, EDIT, &BOARD_KEY, &body)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_as(&registry.api, EDIT, &[1; 32], &body).await.status(),
        StatusCode::UNAUTHORIZED
    );
    for actor in ["child", SCRATCH_AGENT] {
        let call = caller_request(&registry.api, Method::POST, EDIT, actor, body.clone());
        assert_eq!(call.await.status(), StatusCode::FORBIDDEN);
    }

    let blocked = registry.service.project_writes.write().await;
    let pending = caller_request(&registry.api, Method::POST, EDIT, "alpha-planner", body);
    tokio::pin!(pending);
    // Admission can see the proof while the publication fence is held.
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
    let response = pending.await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    // Enrollment retires the archived caller's binding while refusing the edit.
    let mut expected = before.value;
    expected.projects.get_mut(&alpha).unwrap().repositories[0]
        .planner_threads
        .clear();
    assert_eq!(removal_settings(&registry).value, expected);
    assert_eq!(read(&registry, AUDIT).await, json!([]));
}

#[tokio::test]
async fn registry_update_cannot_remove_a_repository_or_inject_a_project_removal() {
    let (registry, alpha, _) = setup().await;
    let before = removal_settings(&registry);
    let mut details = before.value.projects[&alpha].clone();
    details.repositories.clear();
    let overwrite = request(
        &before.revision,
        json!({"action":"update","project":alpha,"value":details}),
    );
    assert_eq!(
        send(&registry, overwrite).await.status(),
        StatusCode::BAD_REQUEST
    );
    let remove = request(&before.revision, json!({"action":"remove","project":alpha}));
    assert_eq!(
        send(&registry, remove).await.status(),
        StatusCode::BAD_REQUEST
    );
    let direct = caller_request(
        &registry.api,
        Method::PUT,
        PROJECTS,
        PLANNER,
        json!({"revision": before.revision, "value": before.value}),
    )
    .await;
    assert_eq!(direct.status(), StatusCode::FORBIDDEN);
    assert_eq!(removal_settings(&registry).value, before.value);
    let audit = read(&registry, AUDIT).await;
    assert_eq!(audit.as_array().unwrap().len(), 1);
    assert_record(&audit[0], "project.update", &alpha, "refused");
}

#[tokio::test]
async fn registry_change_needs_an_intent_and_reports_a_failed_outcome_write() {
    let (registry, alpha, _) = setup().await;
    let before = removal_settings(&registry);
    let mut details = before.value.projects[&alpha].clone();
    details.name = "Changed".into();
    let body = request(
        &before.revision,
        json!({"action":"update", "project":alpha, "value":details}),
    );
    let db = database(&registry);
    db.execute_batch(
        "CREATE TRIGGER fail_intent BEFORE INSERT ON planner_actions
        BEGIN SELECT RAISE(ABORT, 'injected intent failure'); END;",
    )
    .unwrap();
    assert_eq!(
        send(&registry, body.clone()).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(removal_settings(&registry).value, before.value);
    assert_eq!(read(&registry, AUDIT).await, json!([]));

    db.execute_batch(
        "DROP TRIGGER fail_intent;
        CREATE TRIGGER fail_outcome BEFORE UPDATE ON planner_actions
        BEGIN SELECT RAISE(ABORT, 'injected outcome failure'); END;",
    )
    .unwrap();
    let response = send(&registry, body.clone()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        json_body(response).await["error"]
            .as_str()
            .unwrap()
            .contains("audit outcome could not be recorded")
    );
    assert_eq!(removal_settings(&registry).value.projects[&alpha], details);
    let audit = read(&registry, AUDIT).await;
    assert_eq!(audit.as_array().unwrap().len(), 1);
    assert_record(&audit[0], "project.update", &alpha, "pending");
    let retry = send(&registry, body).await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(json_body(retry).await["changed"], false);
    assert_eq!(read(&registry, AUDIT).await, audit);
}

#[tokio::test]
async fn failed_archive_event_commit_records_uncertain_after_registry_publication() {
    let (registry, alpha, _) = setup().await;
    let before = removal_settings(&registry);
    let mut details = before.value.projects[&alpha].clone();
    details.archived = true;
    let body = request(
        &before.revision,
        json!({"action":"update", "project":alpha, "value":details}),
    );

    // The foreign key fails at commit, after the registry file has published.
    database(&registry)
        .execute_batch(
            "CREATE TABLE fixture_parent (id INTEGER PRIMARY KEY);
            CREATE TABLE fixture_child (
                parent_id INTEGER REFERENCES fixture_parent(id) DEFERRABLE INITIALLY DEFERRED
            );
            CREATE TRIGGER fail_archive_commit AFTER INSERT ON project_events
            BEGIN INSERT INTO fixture_child (parent_id) VALUES (1); END;",
        )
        .unwrap();
    let response = send(&registry, body.clone()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let projects = read(&registry, PROJECTS).await;
    assert_eq!(
        projects["settings"]["value"]["projects"][&alpha]["archived"],
        true
    );
    assert!(projects["archives"].get(&alpha).is_none());
    let audit = read(&registry, AUDIT).await;
    assert_eq!(audit.as_array().unwrap().len(), 1);
    assert_record(&audit[0], "project.update", &alpha, "uncertain");

    let retry = send(&registry, body).await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(json_body(retry).await["changed"], false);
    assert_eq!(read(&registry, AUDIT).await, audit);
}

#[tokio::test]
async fn planner_project_edit_refuses_reused_checkout_folders_when_oxide_drive_fails() {
    let (registry, alpha, _) = setup().await;
    let before = read(&registry, PROJECTS).await;
    let revision = before["settings"]["revision"].as_str().unwrap();
    let mut details = before["settings"]["value"]["projects"][&alpha].clone();
    details["reuseCheckoutFolders"] = json!(true);
    let body = request(
        revision,
        json!({"action":"update", "project":alpha, "value":details}),
    );

    registry
        .service
        .oxide_drive
        .set_fixture(Some(std::sync::Arc::new(|_| {
            Err("Worktrees root is not on Oxide's permanent drive.".to_owned())
        })));
    let refused = send(&registry, body.clone()).await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let refused_body = json_body(refused).await;
    let message = refused_body["error"].as_str().unwrap_or_default();
    assert!(
        message.contains("reuseCheckoutFolders")
            && message.contains("not on Oxide's permanent drive"),
        "expected plain Oxide refusal reason, got {refused_body}"
    );
    assert_eq!(
        read(&registry, PROJECTS).await["settings"]["value"]["projects"][&alpha]
            .get("reuseCheckoutFolders"),
        None
    );

    // Allowed once Oxide's permanent drive matches.
    registry
        .service
        .oxide_drive
        .set_fixture(Some(std::sync::Arc::new(|_| Ok(()))));
    let saved = applied(&registry, body).await;
    assert_ne!(saved["revision"], revision);
    assert_eq!(
        read(&registry, PROJECTS).await["settings"]["value"]["projects"][&alpha]["reuseCheckoutFolders"],
        json!(true)
    );
}
