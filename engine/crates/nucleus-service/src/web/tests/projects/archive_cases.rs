use super::*;

use nucleus_store::{ProjectAction, ProjectEvent, Projects};

const BOARD_PROJECTS: &str = "/api/engine/settings/projects";

async fn command(registry: &Registry, actor: &str, path: &str, reason: &str) -> Response {
    caller_request(
        &registry.api,
        Method::POST,
        path,
        actor,
        json!({"reason": reason}),
    )
    .await
}

async fn events(registry: &Registry, project: &str) -> Vec<ProjectEvent> {
    let state = registry.service.state.lock().await;
    state.store.project_events(project).unwrap()
}

/// Each event's action, actor and reason.
async fn audit(registry: &Registry, project: &str) -> Vec<(ProjectAction, String, String)> {
    events(registry, project)
        .await
        .into_iter()
        .map(|event| {
            assert_eq!(event.project, project);
            assert!(event.at_ms > 0);
            (event.action, event.actor, event.reason)
        })
        .collect()
}

fn is_archived(registry: &Registry, project: &str) -> bool {
    registry
        .service
        .settings
        .read::<Projects>()
        .unwrap()
        .value
        .projects[project]
        .archived
}

async fn read_planning(registry: &Registry, actor: &str, path: &str) -> Value {
    let response = caller_request(&registry.api, Method::GET, path, actor, Value::Null).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    json_body(response).await
}

/// Every planning read of a project: its plan, items, decisions and record history.
async fn planning(registry: &Registry, actor: &str, project: &str) -> Vec<Value> {
    let root = format!("/v1/planning/{project}");
    let mut read = Vec::new();
    for path in ["plan", "items", "decisions", "history/lane/kept"] {
        read.push(read_planning(registry, actor, &format!("{root}/{path}")).await);
    }
    for (kind, list) in [("item", 1), ("decision", 2)] {
        let id = read[list][0]["id"].as_str().expect("record ID");
        let path = format!("{root}/history/{kind}/{id}");
        let history = read_planning(registry, actor, &path).await;
        assert!(!history.as_array().unwrap().is_empty(), "{path}");
        read.push(history);
    }
    assert_eq!(read[0]["documents"][0]["document"], "## Steps");
    assert_eq!(read[1].as_array().unwrap().len(), 2);
    read
}

/// The paired board's reads of the same records.
async fn board_planning(board: &Router, cookie: &str, project: &str) -> Vec<Value> {
    let mut read = Vec::new();
    for path in ["plan", "items", "decisions", "history/lane/kept"] {
        let path = format!("/api/engine/planning/{project}/{path}");
        let response = browser_request(board, Method::GET, &path, Some(cookie), None).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        read.push(json_body(response).await);
    }
    read
}

/// An archived project takes no planning change.
async fn assert_planning_writes_refused(registry: &Registry, project: &str, read: &[Value]) {
    let lead = read[1]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "lead")
        .and_then(|item| item["id"].as_str())
        .expect("lead ID");
    let decision = read[2][0]["id"].as_str().expect("decision ID");
    let item = json!({"title":"Changed", "body":"Changed", "lanes":[]});
    for (method, path, body) in [
        (
            Method::PUT,
            "lanes/kept".to_owned(),
            json!({"version":1, "title":"Lane", "aim":"Changed", "document":""}),
        ),
        (
            Method::POST,
            "lanes/kept/status".to_owned(),
            json!({"status":"done", "note":"Changed"}),
        ),
        (
            Method::PUT,
            "plan".to_owned(),
            json!({"version":1, "lanes":[]}),
        ),
        (
            Method::POST,
            "items".to_owned(),
            json!({"kind":"lead", "title":"New", "body":"New", "lanes":[]}),
        ),
        (Method::PUT, format!("items/{lead}"), item),
        (
            Method::POST,
            format!("items/{lead}/park"),
            json!({"reason":"Changed", "revisitAt":null}),
        ),
        (
            Method::POST,
            format!("items/{lead}/promote"),
            json!({"complexity":"low"}),
        ),
        (
            Method::POST,
            "decisions".to_owned(),
            question("Another question?"),
        ),
        (
            Method::POST,
            format!("decisions/{decision}/answer"),
            json!({"optionId":"yes", "relayed":"Yes"}),
        ),
    ] {
        let path = format!("/v1/planning/{project}/{path}");
        let response = caller_request(&registry.api, method, &path, "alpha-planner", body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(
            json_body(response).await["error"],
            ServiceError::TellArchivedProject(project.into()).to_string(),
            "{path}"
        );
    }
}

fn question(text: &str) -> Value {
    json!({"question": text, "options": [
        {"id":"yes", "label":"Yes"}, {"id":"no", "label":"No"}
    ]})
}

async fn seed_planning(registry: &Registry, actor: &str, project: &str) {
    let lane = json!({"version":0, "title":"Lane", "aim":"Keep it", "document":"## Steps"});
    let plan = json!({"version":0, "lanes":[
        {"key":"kept", "horizon":"now", "doneWhen":"Done", "statusNote":"Open"}
    ]});
    for (method, path, body) in [
        (Method::PUT, "lanes/kept", lane),
        (Method::PUT, "plan", plan),
        (
            Method::POST,
            "items",
            json!({"kind":"lead", "title":"Lead", "body":"Later", "lanes":["kept"]}),
        ),
        (
            Method::POST,
            "items",
            json!({"kind":"papercut", "title":"Papercut", "body":"Rough", "lanes":[]}),
        ),
        (Method::POST, "decisions", question("Keep it?")),
    ] {
        let path = format!("/v1/planning/{project}/{path}");
        let response = caller_request(&registry.api, method, &path, actor, body).await;
        assert!(response.status().is_success(), "{path}");
    }
}

/// `nucleus settings` carries the same record as the board's project read.
async fn assert_settings_record(registry: &Registry, project: &str, shown: &Value) {
    let settings = caller_request(
        &registry.api,
        Method::GET,
        "/v1/settings",
        "alpha-planner",
        Value::Null,
    )
    .await;
    assert_eq!(
        &json_body(settings).await["projects"]["archives"][project],
        shown
    );
}

#[tokio::test]
async fn a_planner_archives_and_restores_a_project_without_losing_its_planning() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    registry.enroll("beta-planner").await;
    let (_, beta) = planner_projects(&registry).await;
    seed_planning(&registry, "beta-planner", &beta).await;
    registry.task("beta-planner", "beta-task").await;
    let before = planning(&registry, "alpha-planner", &beta).await;
    let name = registry
        .service
        .settings
        .read::<Projects>()
        .unwrap()
        .value
        .projects[&beta]
        .name
        .clone();
    let board = registry_board_api(&registry);
    let operator = pair_board(&board, &BOARD_KEY).await;
    let board_view = || async {
        let response =
            browser_request(&board, Method::GET, BOARD_PROJECTS, Some(&operator), None).await;
        json_body(response).await
    };
    let board_before = board_planning(&board, &operator, &beta).await;
    let mut changes = registry.service.project_changes.subscribe();

    let archive = format!("/v1/planning/{beta}/archive");
    let response = command(&registry, "alpha-planner", &archive, "  Asked in chat  ").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await,
        json!({"project": beta, "name": name, "archived": true, "changed": true})
    );
    assert!(changes.has_changed().unwrap(), "the board resyncs");
    changes.mark_unchanged();
    let view = board_view().await;
    assert_eq!(
        view["settings"]["value"]["projects"][&beta]["archived"],
        true
    );
    assert_eq!(view["resolvedPlanners"][&beta], Value::Null);
    let shown = &view["archives"][&beta];
    assert_eq!(shown["action"], "archive");
    assert_eq!(shown["actor"], "alpha-planner");
    assert_eq!(shown["actorLabel"], "Agent thread");
    assert_eq!(shown["reason"], "Asked in chat");
    assert!(shown["atMs"].as_u64().is_some_and(|at| at > 0));
    assert_settings_record(&registry, &beta, shown).await;

    // The archived project's planning and task history stay readable.
    assert_eq!(planning(&registry, "alpha-planner", &beta).await, before);
    assert_eq!(board_planning(&board, &operator, &beta).await, board_before);
    let by_name = format!("/v1/planning-current/items?project={name}");
    assert_eq!(
        read_planning(&registry, "alpha-planner", &by_name).await,
        before[1]
    );
    let history = get_as(&registry.api, "/v1/tasks/beta-task/history", &BOARD_KEY).await;
    assert_eq!(history.status(), StatusCode::OK);
    assert_planning_writes_refused(&registry, &beta, &before).await;
    assert_eq!(planning(&registry, "alpha-planner", &beta).await, before);

    // A repeat, here by display name, is done and records nothing.
    let by_name = format!("/v1/planning-current/archive?project={name}");
    let response = command(&registry, "alpha-planner", &by_name, "Again").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["changed"], false);
    assert!(!changes.has_changed().unwrap());
    assert_eq!(events(&registry, &beta).await.len(), 1);

    let restore = format!("/v1/planning-current/restore?project={name}");
    let response = command(&registry, "alpha-planner", &restore, "Still in use").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await,
        json!({"project": beta, "name": name, "archived": false, "changed": true})
    );
    assert!(!is_archived(&registry, &beta));
    assert_eq!(planning(&registry, "alpha-planner", &beta).await, before);
    let view = board_view().await;
    assert_eq!(
        view["settings"]["value"]["projects"][&beta]["archived"],
        false
    );
    assert_eq!(view["archives"], json!({}));
    let restore = format!("/v1/planning/{beta}/restore");
    let response = command(&registry, "alpha-planner", &restore, "Again").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["changed"], false);

    let expected = [
        (ProjectAction::Archive, "Asked in chat"),
        (ProjectAction::Restore, "Still in use"),
    ]
    .map(|(action, reason)| (action, "alpha-planner".to_owned(), reason.to_owned()));
    assert_eq!(audit(&registry, &beta).await, expected);
    drop(board);
}

#[tokio::test]
async fn a_planner_that_archives_its_own_project_needs_another_planner_to_restore_it() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    registry.enroll("beta-planner").await;
    let (alpha, _) = planner_projects(&registry).await;
    let archive = format!("/v1/planning/{alpha}/archive");
    let restore = format!("/v1/planning/{alpha}/restore");
    assert_eq!(
        command(&registry, "alpha-planner", &archive, "Retire it")
            .await
            .status(),
        StatusCode::OK
    );

    // An archived project's thread is no longer a verified planner.
    let refused = registry
        .inline_command(
            "alpha-planner",
            command(&registry, "alpha-planner", &restore, "Undo"),
        )
        .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert!(is_archived(&registry, &alpha));

    assert_eq!(
        command(&registry, "beta-planner", &restore, "Undo")
            .await
            .status(),
        StatusCode::OK
    );
    assert!(!is_archived(&registry, &alpha));
    let recorded = audit(&registry, &alpha).await;
    assert_eq!(
        recorded
            .iter()
            .map(|(_, actor, _)| actor.as_str())
            .collect::<Vec<_>>(),
        ["alpha-planner", "beta-planner"]
    );
    let registry = registry.reopen();
    assert_eq!(audit(&registry, &alpha).await, recorded);
}

#[tokio::test]
async fn project_archive_refuses_blank_reasons_and_unverified_callers() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    registry.enroll("beta-planner").await;
    let (_, beta) = planner_projects(&registry).await;
    for verb in ["archive", "restore"] {
        let path = format!("/v1/planning/{beta}/{verb}");
        for reason in ["", " \n\t ", &"x".repeat(4001)] {
            let response = command(&registry, "alpha-planner", &path, reason).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(
                json_body(response).await["error"],
                ServiceError::ProjectArchiveReason.to_string()
            );
        }
        let missing = caller_request(
            &registry.api,
            Method::POST,
            &path,
            "alpha-planner",
            json!({}),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::BAD_REQUEST);

        for actor in ["child", "closed"] {
            let request = command(&registry, actor, &path, "Not mine to do");
            // The first request proves the caller; the refusal then stays cached.
            let response = if verb == "archive" {
                registry.inline_command(actor, request).await
            } else {
                request.await
            };
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{actor}");
        }
        // The operator key alone is not a planner thread; the board is their route.
        let operator = post_as(
            &registry.api,
            &path,
            &BOARD_KEY,
            &json!({"reason":"Operator"}),
        )
        .await;
        assert_eq!(operator.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            json_body(operator).await["error"],
            ServiceError::ProjectArchivePlanner.to_string()
        );
        let forged = post_as(&registry.api, &path, &[1; 32], &json!({"reason":"Forged"})).await;
        assert_eq!(forged.status(), StatusCode::UNAUTHORIZED);
    }
    let unknown = command(
        &registry,
        "alpha-planner",
        "/v1/planning/nowhere/archive",
        "Typo",
    )
    .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    let unnamed = command(
        &registry,
        "alpha-planner",
        "/v1/planning-current/archive",
        "No project",
    )
    .await;
    assert_eq!(unnamed.status(), StatusCode::BAD_REQUEST);
    assert!(!is_archived(&registry, &beta));
    assert!(events(&registry, &beta).await.is_empty());
}

#[tokio::test]
async fn board_archives_record_the_operator_and_planner_sessions_cannot_write_settings() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    registry.enroll("beta-planner").await;
    let (_, beta) = planner_projects(&registry).await;
    let board = registry_board_api(&registry);
    let operator = pair_board(&board, &BOARD_KEY).await;
    let link = json_body(
        caller_request(
            &board,
            Method::POST,
            "/v1/board/link",
            "alpha-planner",
            json!({}),
        )
        .await,
    )
    .await;
    let planner = pair_board_link(&board, link["url"].as_str().unwrap()).await;
    let edit = |cookie: String, archived: bool, name: &'static str| {
        let (board, beta) = (&board, &beta);
        async move {
            let view = json_body(
                browser_request(board, Method::GET, BOARD_PROJECTS, Some(&cookie), None).await,
            )
            .await;
            let mut value = view["settings"]["value"].clone();
            value["projects"][beta]["archived"] = json!(archived);
            value["projects"][beta]["name"] = json!(name);
            let body = json!({"revision": view["settings"]["revision"], "value": value});
            browser_request(
                board,
                Method::PUT,
                BOARD_PROJECTS,
                Some(&cookie),
                Some(&body),
            )
            .await
        }
    };

    let refused = edit(planner.clone(), true, "Second").await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(refused).await["error"],
        "settings writes require an operator"
    );
    // The planner's command is not mounted on the board.
    let unmounted = browser_request(
        &board,
        Method::POST,
        &format!("/api/engine/planning/{beta}/archive"),
        Some(&planner),
        Some(&json!({"reason":"From the board"})),
    )
    .await;
    assert_eq!(unmounted.status(), StatusCode::NOT_FOUND);
    assert!(!is_archived(&registry, &beta));
    assert!(events(&registry, &beta).await.is_empty());

    let saved = edit(operator.clone(), true, "Second").await;
    assert_eq!(saved.status(), StatusCode::OK);
    let shown = json_body(saved).await["archives"][&beta].clone();
    assert_eq!(shown["actor"], "fixture-operator");
    assert_eq!(shown["actorLabel"], "Operator");
    assert_eq!(shown["reason"], "Changed in project settings");
    assert!(shown["atMs"].as_u64().is_some_and(|at| at > 0));
    // A rename leaves the flag, and the audit, alone.
    assert_eq!(
        edit(operator.clone(), true, "Renamed").await.status(),
        StatusCode::OK
    );
    // A planner's repeat of the operator's archive keeps the operator's record.
    let path = format!("/v1/planning/{beta}/archive");
    let repeat = command(&registry, "alpha-planner", &path, "Already done").await;
    assert_eq!(json_body(repeat).await["changed"], false);
    assert_eq!(
        edit(operator.clone(), false, "Renamed").await.status(),
        StatusCode::OK
    );
    let expected = [ProjectAction::Archive, ProjectAction::Restore].map(|action| {
        (
            action,
            "fixture-operator".to_owned(),
            "Changed in project settings".to_owned(),
        )
    });
    assert_eq!(audit(&registry, &beta).await, expected);

    // A stale settings write publishes neither the flag nor an event.
    let mut stale = json!({
        "revision": "stale",
        "value": registry.service.settings.read::<Projects>().unwrap().value,
    });
    stale["value"]["projects"][&beta]["archived"] = json!(true);
    let response = browser_request(
        &board,
        Method::PUT,
        BOARD_PROJECTS,
        Some(&operator),
        Some(&stale),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(!is_archived(&registry, &beta));
    assert_eq!(events(&registry, &beta).await.len(), 2);
}

async fn assert_current_archive_projection(
    registry: &Registry,
    board: &Router,
    operator: &str,
    project: &str,
    actor: &str,
    actor_label: &str,
    reason: &str,
) {
    let view =
        json_body(browser_request(board, Method::GET, BOARD_PROJECTS, Some(operator), None).await)
            .await;
    let shown = &view["archives"][project];
    assert_eq!(shown["action"], "archive");
    assert_eq!(shown["actor"], actor);
    assert_eq!(shown["actorLabel"], actor_label);
    assert_eq!(shown["reason"], reason);
    assert!(shown["atMs"].as_u64().is_some_and(|at| at > 0));
    assert_settings_record(registry, project, shown).await;
}

async fn assert_unavailable_archive_projection(
    registry: &Registry,
    board: &Router,
    operator: &str,
    project: &str,
) {
    for path in ["/api/engine/settings/projects", "/api/engine/settings"] {
        let response = browser_request(board, Method::GET, path, Some(operator), None).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let body = json_body(response).await;
        let projects = if path == "/api/engine/settings" {
            &body["projects"]
        } else {
            &body
        };
        assert_eq!(
            projects["settings"]["value"]["projects"][project]["archived"], true,
            "{path}"
        );
        assert!(
            projects["archives"].get(project).is_none(),
            "{path} must not present an earlier archive as current: {projects}"
        );
    }
    let response = get_as(&registry.api, "/v1/settings", &BOARD_KEY).await;
    assert_eq!(response.status(), StatusCode::OK);
    let cli_settings = json_body(response).await;
    assert_eq!(
        cli_settings["projects"]["settings"]["value"]["projects"][project]["archived"],
        true
    );
    assert!(cli_settings["projects"]["archives"].get(project).is_none());
}

fn open_database(registry: &Registry) -> rusqlite::Connection {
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

fn install_archive_commit_failure(db: &rusqlite::Connection) {
    db.execute_batch(
        "CREATE TABLE fixture_parent (id INTEGER PRIMARY KEY);
        CREATE TABLE fixture_child (
            parent_id INTEGER REFERENCES fixture_parent(id) DEFERRABLE INITIALLY DEFERRED
        );
        CREATE TRIGGER fail_archive_commit AFTER INSERT ON project_events
        BEGIN INSERT INTO fixture_child (parent_id) VALUES (1); END;",
    )
    .unwrap();
}

fn entry(action: ProjectAction, actor: &str, reason: &str) -> (ProjectAction, String, String) {
    (action, actor.to_owned(), reason.to_owned())
}

#[tokio::test]
async fn settings_projection_hides_earlier_archive_after_restore_and_commit_failure() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    registry.enroll("beta-planner").await;
    let (_, beta) = planner_projects(&registry).await;
    let planner_label = "Agent thread";
    let board = registry_board_api(&registry);
    let operator = pair_board(&board, &BOARD_KEY).await;

    let archive = format!("/v1/planning/{beta}/archive");
    let restore = format!("/v1/planning/{beta}/restore");
    assert_eq!(
        command(&registry, "alpha-planner", &archive, "First archive")
            .await
            .status(),
        StatusCode::OK
    );
    assert_current_archive_projection(
        &registry,
        &board,
        &operator,
        &beta,
        "alpha-planner",
        planner_label,
        "First archive",
    )
    .await;

    assert_eq!(
        command(&registry, "alpha-planner", &restore, "Needed again")
            .await
            .status(),
        StatusCode::OK
    );
    let first = entry(ProjectAction::Archive, "alpha-planner", "First archive");
    let second = entry(ProjectAction::Restore, "alpha-planner", "Needed again");
    assert_eq!(
        audit(&registry, &beta).await,
        [first.clone(), second.clone()]
    );

    // Fail the next project_events commit after Projects registry publication.
    let db = open_database(&registry);
    install_archive_commit_failure(&db);

    let failed = command(&registry, "alpha-planner", &archive, "Second archive").await;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(is_archived(&registry, &beta));
    assert_eq!(
        audit(&registry, &beta).await,
        [first.clone(), second.clone()]
    );
    assert_unavailable_archive_projection(&registry, &board, &operator, &beta).await;

    // A repeat archive while already archived stays a no-op and records nothing.
    let repeat = command(&registry, "alpha-planner", &archive, "Repeat after failure").await;
    assert_eq!(repeat.status(), StatusCode::OK);
    assert_eq!(json_body(repeat).await["changed"], false);
    assert_eq!(events(&registry, &beta).await.len(), 2);

    // Clearing the trigger lets restore and a subsequent clean archive record normally.
    db.execute_batch("DROP TRIGGER fail_archive_commit;")
        .unwrap();
    for (path, reason) in [
        (&restore, "Restored after failure"),
        (&archive, "Third archive"),
    ] {
        let response = command(&registry, "alpha-planner", path, reason).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await["changed"], true);
    }

    assert_eq!(
        audit(&registry, &beta).await,
        [
            first,
            second,
            entry(
                ProjectAction::Restore,
                "alpha-planner",
                "Restored after failure"
            ),
            entry(ProjectAction::Archive, "alpha-planner", "Third archive"),
        ]
    );
    assert_current_archive_projection(
        &registry,
        &board,
        &operator,
        &beta,
        "alpha-planner",
        planner_label,
        "Third archive",
    )
    .await;
    drop(board);
}

async fn board_set_archived(board: &Router, operator: &str, project: &str, archived: bool) {
    let view =
        json_body(browser_request(board, Method::GET, BOARD_PROJECTS, Some(operator), None).await)
            .await;
    let mut value = view["settings"]["value"].clone();
    value["projects"][project]["archived"] = json!(archived);
    let response = browser_request(
        board,
        Method::PUT,
        BOARD_PROJECTS,
        Some(operator),
        Some(&json!({"revision": view["settings"]["revision"], "value": value})),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn settings_projection_hides_earlier_archive_after_consecutive_failed_commits() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    registry.enroll("beta-planner").await;
    let (alpha, beta) = planner_projects(&registry).await;
    let board = registry_board_api(&registry);
    let operator = pair_board(&board, &BOARD_KEY).await;

    let archive = format!("/v1/planning/{beta}/archive");
    let restore = format!("/v1/planning/{beta}/restore");
    assert_eq!(
        command(&registry, "alpha-planner", &archive, "First archive")
            .await
            .status(),
        StatusCode::OK
    );
    let first = entry(ProjectAction::Archive, "alpha-planner", "First archive");
    assert_eq!(audit(&registry, &beta).await, std::slice::from_ref(&first));
    assert_current_archive_projection(
        &registry,
        &board,
        &operator,
        &beta,
        "alpha-planner",
        "Agent thread",
        "First archive",
    )
    .await;

    // Consecutive commit failures on restore and then archive leave only the earlier
    // archive event in SQLite, while the registry's archive_event correspondence advances.
    let db = open_database(&registry);
    install_archive_commit_failure(&db);

    let failed_restore = command(&registry, "alpha-planner", &restore, "Failed restore").await;
    assert_eq!(failed_restore.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!is_archived(&registry, &beta));
    assert_eq!(audit(&registry, &beta).await, std::slice::from_ref(&first));

    let failed_archive = command(&registry, "alpha-planner", &archive, "Failed archive").await;
    assert_eq!(failed_archive.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(is_archived(&registry, &beta));
    assert_eq!(audit(&registry, &beta).await, std::slice::from_ref(&first));
    assert_unavailable_archive_projection(&registry, &board, &operator, &beta).await;

    // Even if another project takes the rolled-back sequence number, beta stays unavailable.
    db.execute_batch("DROP TRIGGER fail_archive_commit;")
        .unwrap();
    let alpha_archive = format!("/v1/planning/{alpha}/archive");
    let other = command(
        &registry,
        "alpha-planner",
        &alpha_archive,
        "Sibling archive",
    )
    .await;
    assert_eq!(other.status(), StatusCode::OK);
    assert_unavailable_archive_projection(&registry, &board, &operator, &beta).await;
    board_set_archived(&board, &operator, &alpha, false).await;

    // Repeat remains a no-op; subsequent restore + archive establishes a fresh correspondence.
    let repeat = command(&registry, "alpha-planner", &archive, "Repeat").await;
    assert_eq!(repeat.status(), StatusCode::OK);
    assert_eq!(json_body(repeat).await["changed"], false);
    assert_eq!(events(&registry, &beta).await.len(), 1);

    for (path, reason) in [(&restore, "Clean restore"), (&archive, "Recovered archive")] {
        let response = command(&registry, "alpha-planner", path, reason).await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert_eq!(
        audit(&registry, &beta).await,
        [
            first,
            entry(ProjectAction::Restore, "alpha-planner", "Clean restore"),
            entry(ProjectAction::Archive, "alpha-planner", "Recovered archive"),
        ]
    );
    assert_current_archive_projection(
        &registry,
        &board,
        &operator,
        &beta,
        "alpha-planner",
        "Agent thread",
        "Recovered archive",
    )
    .await;
    drop(board);
}

#[tokio::test]
async fn pre_binding_archived_project_hides_audit_despite_persisted_event() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    registry.enroll("beta-planner").await;
    let (_, beta) = planner_projects(&registry).await;
    let board = registry_board_api(&registry);
    let operator = pair_board(&board, &BOARD_KEY).await;

    let archive = format!("/v1/planning/{beta}/archive");
    let restore = format!("/v1/planning/{beta}/restore");
    assert_eq!(
        command(&registry, "alpha-planner", &archive, "Legacy archive")
            .await
            .status(),
        StatusCode::OK
    );
    let legacy = entry(ProjectAction::Archive, "alpha-planner", "Legacy archive");
    assert_eq!(audit(&registry, &beta).await, std::slice::from_ref(&legacy));

    // Clear archive_event so projects.json matches an archived row persisted before binding existed.
    let current = registry.service.settings.read::<Projects>().unwrap();
    assert!(current.value.projects[&beta].archive_event.is_some());
    let (updated, _) = registry
        .service
        .settings
        .edit(&current.revision, |projects: &mut Projects| {
            let project = projects.projects.get_mut(&beta).unwrap();
            assert!(project.archived);
            project.archive_event = None;
            Ok(())
        })
        .unwrap();
    assert!(updated.value.projects[&beta].archive_event.is_none());
    registry.service.state.lock().await.settings.projects = Some(updated.value);

    // The persisted SQLite event remains, while every settings read omits an unverified archive.
    assert_eq!(audit(&registry, &beta).await, std::slice::from_ref(&legacy));
    assert_unavailable_archive_projection(&registry, &board, &operator, &beta).await;

    // An unrelated settings edit while archived keeps archive_event unset and does not expose the event.
    let view = json_body(
        browser_request(&board, Method::GET, BOARD_PROJECTS, Some(&operator), None).await,
    )
    .await;
    let mut value = view["settings"]["value"].clone();
    assert!(value["projects"][&beta].get("archiveEvent").is_none());
    value["projects"][&beta]["name"] = json!("Beta Legacy");
    let renamed = browser_request(
        &board,
        Method::PUT,
        BOARD_PROJECTS,
        Some(&operator),
        Some(&json!({"revision": view["settings"]["revision"], "value": value})),
    )
    .await;
    assert_eq!(renamed.status(), StatusCode::OK);
    let renamed_body = json_body(renamed).await;
    assert!(renamed_body["archives"].get(&beta).is_none());
    assert_eq!(audit(&registry, &beta).await, std::slice::from_ref(&legacy));
    assert_unavailable_archive_projection(&registry, &board, &operator, &beta).await;

    // Restoring and archiving again creates a fresh archive_event binding.
    for (path, reason) in [(&restore, "Clean restore"), (&archive, "Re-archived")] {
        let response = command(&registry, "alpha-planner", path, reason).await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert_current_archive_projection(
        &registry,
        &board,
        &operator,
        &beta,
        "alpha-planner",
        "Agent thread",
        "Re-archived",
    )
    .await;
    drop(board);
}
