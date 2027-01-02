use super::*;
use crate::tests::registry_fixture;

const PROJECT: &str = "/v1/planning/fixture-product";

#[tokio::test]
async fn task_add_warns_about_read_only_prose_without_reclassifying_the_task() {
    let (_home, service, _planner_host) =
        enrolled_fixture(GitHub::new("fixture").expect("client")).await;
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let brief = "---\nqueue:\n  complexity: low\n---\nRead-only audit; no PR will be opened.";
    let response = post_as(
        &api,
        &format!("{PROJECT}/tasks"),
        &PLANNER_KEY,
        &json!({"id":"read-only-warning", "brief":brief}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let admitted = json_body(response).await;
    assert_eq!(
        admitted["warning"],
        "this brief reads as report-only but queue.reportOnly is unset; it will run as implementation work"
    );
    let row = service
        .task("read-only-warning")
        .await
        .expect("the warned task is admitted");
    assert!(row.task.report_task().is_none());

    let explicit = post_as(
        &api,
        &format!("{PROJECT}/tasks"),
        &PLANNER_KEY,
        &json!({
            "id":"explicit-report-only",
            "brief":"---\nqueue:\n  complexity: low\n  reportOnly: true\n---\nReport-only audit."
        }),
    )
    .await;
    assert_eq!(explicit.status(), StatusCode::CREATED);
    let explicit = json_body(explicit).await;
    assert!(explicit.get("warning").is_none());
    assert!(
        service
            .task("explicit-report-only")
            .await
            .expect("explicit report-only task is admitted")
            .task
            .report_task()
            .is_some()
    );
}

pub(super) async fn put_as(api: &Router, path: &str, key: &[u8; 32], body: &Value) -> Response {
    let mut request = Request::put(path)
        .header("host", LOCAL_HOST)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {}", hex::encode(key)));
    if key == &PLANNER_KEY {
        request = request.header("x-nucleus-t3-caller", "planner");
    }
    api.clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
}

async fn assert_board_runway_projection(api: &Router, service: &Service, phase_id: &Value) {
    let snapshot = json_body(get_as(api, &format!("{PROJECT}/plan"), &PLANNER_KEY).await).await;
    let projected = &snapshot["runways"]["delivery"];
    assert_eq!(projected["state"], "running");
    assert_eq!(&projected["items"][0]["id"], phase_id);
    assert_eq!(projected["history"][0]["actor"], "planner");
    let tasks = projected["tasks"].as_array().unwrap();
    let linked = tasks
        .iter()
        .find(|task| task["id"] == "runway-task")
        .unwrap();
    assert_eq!(&linked["phaseId"], phase_id);
    assert_eq!(linked["phase"], "queued");
    let row = service
        .state
        .lock()
        .await
        .store
        .row("runway-task")
        .unwrap()
        .unwrap();
    assert!(row.number.is_some(), "the admitted task must have a number");
    assert_ne!(row.reference(), row.task.identity().reference);
    assert_eq!(linked["reference"], row.reference().as_ref());
}

async fn add_unreadable_unrelated_task(
    api: &Router,
    service: &Service,
    tasks: &str,
) -> rusqlite::Connection {
    // An unrelated row whose identity cannot be decoded must not make a plan
    // read scan the task listing, even when the project has no runway links.
    assert_eq!(
        post_as(
            api,
            tasks,
            &PLANNER_KEY,
            &json!({"id":"unrelated", "brief":"---\nqueue: {complexity: low}\n---\n# Unrelated"}),
        )
        .await
        .status(),
        StatusCode::CREATED
    );
    let db = rusqlite::Connection::open(service.storage.database().path().join("engine.sqlite"))
        .unwrap();
    db.execute_batch("PRAGMA ignore_check_constraints=ON;")
        .unwrap();
    db.execute("UPDATE tasks SET entry='invalid' WHERE id='unrelated'", [])
        .unwrap();
    assert_eq!(
        get_as(api, &format!("{PROJECT}/plan"), &PLANNER_KEY)
            .await
            .status(),
        StatusCode::OK
    );

    db
}

async fn assert_damaged_link_is_omitted(api: &Router, db: &rusqlite::Connection) {
    // A linked snapshot with a damaged brief remains omitted from the projection.
    db.execute(
        "UPDATE tasks SET brief=json_set(brief, '$.text', 'Changed') WHERE id='runway-task'",
        [],
    )
    .unwrap();
    let snapshot = json_body(get_as(api, &format!("{PROJECT}/plan"), &PLANNER_KEY).await).await;
    assert!(
        snapshot["runways"]["delivery"]["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["id"] != "runway-task")
    );
}

#[tokio::test]
async fn runway_admission_links_tasks_under_the_planners_current_phase() {
    let (_home, service, _host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let lane = format!("{PROJECT}/lanes/delivery");
    let runway_path = format!("{lane}/runway");
    let tasks = format!("{PROJECT}/tasks");
    let mut edit = json!({"version":0,"title":"Delivery","aim":"Ship","document":"Fixture lane."});
    assert_eq!(
        put_as(&api, &lane, &PLANNER_KEY, &edit).await.status(),
        StatusCode::OK
    );

    let db = add_unreadable_unrelated_task(&api, &service, &tasks).await;

    let add = |id: &str| {
        json!({
            "id": id, "lane": "delivery",
            "brief": "---\nqueue: {complexity: low}\n---\n# Deliver fixture"
        })
    };
    assert_eq!(
        post_as(&api, &tasks, &PLANNER_KEY, &add("plain-tag"))
            .await
            .status(),
        StatusCode::CREATED
    );
    let plain = service
        .state
        .lock()
        .await
        .store
        .task_runway_link("plain-tag")
        .unwrap()
        .unwrap();
    assert_eq!(plain.lane_key, "delivery");
    assert_eq!(plain.phase_id, None);

    edit["version"] = json!(1);
    edit["runway"] = json!([
        {"type":"phase","title":"Build","intent":"Ship the fixture"},
        {"type":"gate","kind":"decision","title":"Decide what ships next"}
    ]);
    assert_eq!(
        put_as(&api, &lane, &PLANNER_KEY, &edit).await.status(),
        StatusCode::OK
    );
    let ready = json_body(get_as(&api, &runway_path, &PLANNER_KEY).await).await;
    assert_eq!(ready["state"], "ready");
    assert!(
        !post_as(&api, &tasks, &PLANNER_KEY, &add("plain-tag"))
            .await
            .status()
            .is_success()
    );
    assert_eq!(
        json_body(get_as(&api, &runway_path, &PLANNER_KEY).await).await,
        ready
    );
    assert_eq!(
        post_as(&api, &tasks, &PLANNER_KEY, &add("runway-task"))
            .await
            .status(),
        StatusCode::CREATED
    );
    let link = service
        .state
        .lock()
        .await
        .store
        .task_runway_link("runway-task")
        .unwrap()
        .unwrap();
    assert_eq!(link.phase_id.as_deref(), ready["items"][0]["id"].as_str());

    assert_board_runway_projection(&api, &service, &ready["items"][0]["id"]).await;

    assert_damaged_link_is_omitted(&api, &db).await;

    // A bad runway edit must roll back the lane document and its version too.
    edit["version"] = json!(2);
    edit["title"] = json!("Title that must not be saved");
    edit["runway"] = json!([]);
    assert_eq!(
        put_as(&api, &lane, &PLANNER_KEY, &edit).await.status(),
        StatusCode::CONFLICT
    );
    let state = service.state.lock().await;
    let saved = state
        .store
        .lane("fixture-product", "delivery")
        .unwrap()
        .unwrap();
    assert_eq!(saved.document.title, "Delivery");
    assert_eq!(saved.version, 2);
}

#[tokio::test]
async fn runway_writes_reject_wait_gates_with_dependency_guidance() {
    let (_home, service, _host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let api = router(
        Arc::new(service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let lane = "/v1/planning-current/lanes/delivery";
    let runway_path = format!("{lane}/runway");
    let mut edit = json!({
        "version":0,"title":"Delivery","aim":"Ship","document":"Fixture lane.",
        "runway":[{"type":"gate","kind":"ui_check","title":"Visual sign-off"}]
    });
    assert_eq!(
        put_as(&api, lane, &PLANNER_KEY, &edit).await.status(),
        StatusCode::OK
    );
    let ready = json_body(get_as(&api, &runway_path, &PLANNER_KEY).await).await;

    edit["version"] = json!(1);
    edit["runway"] = json!([{
        "type":"gate","kind":"wait","title":"Peer work",
        "targets":[{"type":"task_ref","reference":"other-project#42"}]
    }]);
    for response in [
        put_as(&api, lane, &PLANNER_KEY, &edit).await,
        put_as(&api, &runway_path, &PLANNER_KEY, &edit["runway"]).await,
    ] {
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            json_body(response).await["error"],
            nucleus_store::planning::RETIRED_WAIT_GATE
        );
    }
    assert_eq!(
        json_body(get_as(&api, &runway_path, &PLANNER_KEY).await).await,
        ready
    );
}

#[tokio::test]
async fn verified_planner_resume_records_the_exact_operator_relay() {
    let (_home, service, _host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let api = router(
        Arc::new(service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let lane = "/v1/planning-current/lanes/delivery";
    let resume = format!("{lane}/runway/resume");
    let put = put_as(
        &api,
        lane,
        &PLANNER_KEY,
        &json!({
            "version":0,"title":"Delivery","aim":"Ship","document":"Fixture lane.",
            "runway":[{"type":"gate","kind":"ui_check","title":"Visual sign-off"}]
        }),
    )
    .await;
    assert_eq!(put.status(), StatusCode::OK);
    let active = post_as(&api, &resume, &PLANNER_KEY, &json!({})).await;
    assert_eq!(active.status(), StatusCode::OK);
    assert_eq!(json_body(active).await["state"], "waiting_at_gate");
    for empty in [json!({}), json!({"relayed": "  "})] {
        let missing = post_as(&api, &resume, &PLANNER_KEY, &empty).await;
        assert_eq!(missing.status(), StatusCode::CONFLICT);
        assert!(
            json_body(missing).await["error"]
                .as_str()
                .unwrap()
                .contains("Visual sign-off")
        );
    }
    let quote = "Looks good.\n\nGo ahead.";
    let passed = post_as(&api, &resume, &PLANNER_KEY, &json!({"relayed":quote})).await;
    assert_eq!(passed.status(), StatusCode::OK);
    let passed = json_body(passed).await;
    assert_eq!(passed["state"], "drained");
    assert_eq!(passed["history"][1]["actor"], "planner");
    assert_eq!(passed["history"][1]["relayed"], quote);
}

#[tokio::test]
async fn operator_passes_board_gates_without_a_relay_and_records_history() {
    let (_home, service, _host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let api = router(
        Arc::new(service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "board operator".into(),
            },
        }],
    );
    for kind in ["ui_check", "decision"] {
        let lane = format!("{PROJECT}/lanes/{}", kind.replace('_', "-"));
        let resume = format!("{lane}/runway/resume");
        assert_eq!(
            put_as(
                &api,
                &lane,
                &BOARD_KEY,
                &json!({
                    "version":0,"title":"Gate","aim":"Ship","document":"Fixture lane.",
                    "runway":[{"type":"gate","kind":kind,"title":"Sign-off"}]
                })
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            post_as(&api, &resume, &BOARD_KEY, &json!({}))
                .await
                .status(),
            StatusCode::OK
        );
        let passed = post_as(&api, &resume, &BOARD_KEY, &json!({})).await;
        assert_eq!(passed.status(), StatusCode::OK);
        let passed = json_body(passed).await;
        assert_eq!(passed["state"], "drained");
        assert_eq!(passed["history"][1]["actor"], "board operator");
        assert_eq!(passed["history"][1]["summary"], "Passed gate Sign-off");
        assert!(passed["history"][1].get("relayed").is_none());
    }
}

#[tokio::test]
async fn operator_gate_resume_rejects_a_delayed_retry_at_the_next_gate() {
    let (_home, service, _host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let api = router(
        Arc::new(service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "board operator".into(),
            },
        }],
    );
    let lane = format!("{PROJECT}/lanes/gates");
    let resume = format!("{lane}/runway/resume");
    assert_eq!(
        put_as(
            &api,
            &lane,
            &BOARD_KEY,
            &json!({
                "version":0,"title":"Gates","aim":"Ship","document":"Fixture lane.",
                "runway":[{"type":"gate","kind":"ui_check","title":"First"},
                          {"type":"gate","kind":"decision","title":"Second"}]
            })
        )
        .await
        .status(),
        StatusCode::OK
    );
    let active = json_body(post_as(&api, &resume, &BOARD_KEY, &json!({})).await).await;
    let first = active["items"][0]["id"].as_str().unwrap();
    let second = active["items"][1]["id"].as_str().unwrap();
    let first_request = json!({"expectedGateId": first});
    assert_eq!(
        post_as(&api, &resume, &BOARD_KEY, &first_request)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        post_as(&api, &resume, &BOARD_KEY, &first_request)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let current = json_body(get_as(&api, &format!("{lane}/runway"), &BOARD_KEY).await).await;
    assert_eq!(current["state"], "waiting_at_gate");
    assert_eq!(current["items"][1]["status"], "current");
    assert_eq!(current["history"].as_array().unwrap().len(), 2);
    assert_eq!(
        post_as(&api, &resume, &BOARD_KEY, &json!({"expectedGateId":second}))
            .await
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn dropped_items_keep_the_disposition_and_note_on_readback() {
    let (_home, service, _planner_host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let api = router(
        Arc::new(service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let items = format!("{PROJECT}/items");
    for disposition in [Some("completed"), Some("deprecated"), None] {
        let created = json_body(
            post_as(
                &api,
                &items,
                &PLANNER_KEY,
                &json!({
                    "kind":"papercut","title":"Review defaults","body":"A stored item."
                }),
            )
            .await,
        )
        .await;
        let id = created["id"].as_str().unwrap();
        let mut wire = json!({"reason":"Reviewed on main."});
        if let Some(value) = disposition {
            wire["disposition"] = json!(value);
        }
        let response = post_as(&api, &format!("{items}/{id}/drop"), &PLANNER_KEY, &wire).await;
        assert_eq!(response.status(), StatusCode::OK);
        let listed = json_body(get_as(&api, &items, &PLANNER_KEY).await).await;
        let row = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap();
        assert_eq!(row["state"], "dropped");
        assert_eq!(row["disposition"], disposition.unwrap_or("deprecated"));
        assert_eq!(row["reason"], wire["reason"]);
    }
    let historical = json!({"state":"dropped","reason":"Original note"});
    let restored: nucleus_store::planning::ItemState = serde_json::from_value(historical).unwrap();
    assert_eq!(json!(restored)["disposition"], "deprecated");
}

#[tokio::test]
async fn a_linked_papercut_rename_refreshes_the_card_without_fencing_a_transition() {
    let (_home, service, _planner_host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let items = format!("{PROJECT}/items");
    let body = "A synthetic task brief.";
    let item = json_body(
        post_as(
            &api,
            &items,
            &PLANNER_KEY,
            &json!({"kind":"papercut", "title":"Original title", "body":body}),
        )
        .await,
    )
    .await;
    let path = format!("{items}/{}", item["id"].as_str().unwrap());
    let promoted = post_as(
        &api,
        &format!("{path}/promote"),
        &PLANNER_KEY,
        &json!({"complexity":"low"}),
    )
    .await;
    assert_eq!(promoted.status(), StatusCode::CREATED);
    let promoted = json_body(promoted).await;
    let id = promoted["identity"]["id"].as_str().unwrap();
    let prior = service.task(id).await.unwrap();
    let listed = json_body(get_as(&api, "/v1/tasks", &PLANNER_KEY).await).await;
    assert_eq!(listed[0]["title"], "Original title");
    assert_eq!(listed[0]["version"], prior.version);

    let edit = json!({"title":"Renamed papercut", "body":body, "lanes":[]});
    assert_eq!(
        put_as(&api, &path, &PLANNER_KEY, &edit).await.status(),
        StatusCode::OK
    );
    let listed = json_body(get_as(&api, "/v1/tasks", &PLANNER_KEY).await).await;
    assert_eq!(listed[0]["title"], "Renamed papercut");
    assert_eq!(listed[0]["version"], prior.version);

    let mut task = prior.task.clone();
    task.command(
        Command::Cancel,
        &Authority::Operator {
            actor: "fixture".into(),
        },
        &nucleus_core::Observation {
            host: Observed::Unknown,
            forge: Observed::Unknown,
            workspace: Observed::Unknown,
        },
    )
    .unwrap();
    let fence = service
        .effect(&prior)
        .await
        .expect("title edit permits effect");
    service
        .save(&prior, task, &event("cancelled"))
        .await
        .expect("title edit permits commit");
    drop(fence);

    let listed = json_body(get_as(&api, "/v1/tasks", &PLANNER_KEY).await).await;
    assert_eq!(listed[0]["title"], "Renamed papercut");
    assert_eq!(listed[0]["phase"], "cancelled");
    assert_eq!(listed[0]["version"], prior.version + 1);
    assert!(matches!(
        service.effect(&prior).await,
        Err(ServiceError::Store(nucleus_store::StoreError::StaleTask))
    ));
}

#[tokio::test]
async fn drop_rejects_an_intervening_edit_without_history_or_state_changes() {
    let (_home, service, _planner_host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let api = router(
        Arc::new(service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let items = format!("{PROJECT}/items");
    let created = json_body(
        post_as(
            &api,
            &items,
            &PLANNER_KEY,
            &json!({"kind":"papercut", "title":"Original", "body":"Body"}),
        )
        .await,
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let history_path = format!("{PROJECT}/history/item/{id}");
    let history = json_body(get_as(&api, &history_path, &PLANNER_KEY).await).await;
    let version = history[0]["sequence"].as_i64().unwrap();
    let edit = json!({"version":version, "title":"Edited", "body":"Body", "lanes":[]});
    assert_eq!(
        put_as(&api, &format!("{items}/{id}"), &PLANNER_KEY, &edit)
            .await
            .status(),
        StatusCode::OK
    );
    let before = json_body(get_as(&api, &history_path, &PLANNER_KEY).await).await;
    let drop_path = format!("{items}/{id}/drop");
    let drop = json!({"version":version, "disposition":"completed", "reason":"Done"});
    assert_eq!(
        post_as(&api, &drop_path, &PLANNER_KEY, &drop)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        json_body(get_as(&api, &history_path, &PLANNER_KEY).await).await,
        before
    );
    let listed = json_body(get_as(&api, &items, &PLANNER_KEY).await).await;
    let item = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap();
    assert_eq!(item["state"], "open");
    assert_eq!(item["title"], "Edited");
    let current = before.as_array().unwrap().last().unwrap()["sequence"]
        .as_i64()
        .unwrap();
    assert_eq!(
        post_as(
            &api,
            &drop_path,
            &PLANNER_KEY,
            &json!({"version":current, "disposition":"completed", "reason":"Done"})
        )
        .await
        .status(),
        StatusCode::OK
    );
    let history = json_body(get_as(&api, &history_path, &PLANNER_KEY).await).await;
    assert_eq!(history.as_array().unwrap().len(), 3);
    assert_eq!(history[2]["snapshot"]["state"], "dropped");
    assert_eq!(history[2]["snapshot"]["reason"], "Done");
}

#[tokio::test]
async fn a_lead_promotes_at_the_version_seen_and_keeps_a_chosen_level_only_with_its_task() {
    let (_home, service, _planner_host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let api = router(
        Arc::new(service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let items = format!("{PROJECT}/items");
    let body = "---\ntitle: Lead brief\nqueue:\n  complexity: high\n---\nShip it.\n";
    let add = |title: &str| json!({"kind":"lead","title":title,"body":body});
    let lead = json_body(post_as(&api, &items, &PLANNER_KEY, &add("Lead")).await).await;
    let id = lead["id"].as_str().expect("lead ID").to_owned();
    let version = |api: Router, id: String| async move {
        let history =
            json_body(get_as(&api, &format!("{PROJECT}/history/item/{id}"), &PLANNER_KEY).await)
                .await;
        history.as_array().expect("history").last().expect("entry")["sequence"]
            .as_i64()
            .expect("sequence")
    };
    let row = |listed: &Value, id: &str| {
        listed
            .as_array()
            .expect("items")
            .iter()
            .find(|item| item["id"] == id)
            .expect("item")
            .clone()
    };
    let seen = version(api.clone(), id.clone()).await;
    let promote = format!("{items}/{id}/promote");

    // A view older than the item is refused, and the lead keeps its brief.
    let stale = json!({"complexity":"low","version":seen - 1});
    let refused = post_as(&api, &promote, &PLANNER_KEY, &stale).await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    // An admission refusal (an unknown repository) leaves the brief as filed too.
    let elsewhere = json!({"complexity":"low","version":seen,"repository":"example/missing"});
    let refused = post_as(&api, &promote, &PLANNER_KEY, &elsewhere).await;
    assert!(refused.status().is_client_error(), "{}", refused.status());
    let listed = json_body(get_as(&api, &items, &PLANNER_KEY).await).await;
    assert_eq!(row(&listed, &id)["body"], body);
    assert_eq!(row(&listed, &id)["state"], "open");
    assert_eq!(version(api.clone(), id.clone()).await, seen);

    // At the version seen, the chosen level is admitted and saved with the promotion.
    let chosen = json!({"complexity":"low","version":seen});
    let admitted = post_as(&api, &promote, &PLANNER_KEY, &chosen).await;
    assert_eq!(admitted.status(), StatusCode::CREATED);
    let task_id = json_body(admitted).await["identity"]["id"]
        .as_str()
        .expect("task ID")
        .to_owned();
    let task = json_body(get_as(&api, &format!("/v1/tasks/{task_id}"), &PLANNER_KEY).await).await;
    let brief = task["brief"]["text"].as_str().expect("brief").to_owned();
    assert!(brief.contains("complexity: low"), "{brief}");
    assert!(brief.contains("title: Lead brief"), "{brief}");
    assert!(brief.ends_with("Ship it.\n"), "{brief}");
    let listed = json_body(get_as(&api, &items, &PLANNER_KEY).await).await;
    assert_eq!(row(&listed, &id)["body"], brief);
    assert_eq!(row(&listed, &id)["state"], "promoted");

    // The level the brief already declares leaves the brief byte for byte.
    let same = json_body(post_as(&api, &items, &PLANNER_KEY, &add("Same")).await).await;
    let same_id = same["id"].as_str().expect("lead ID");
    let request = json!({"complexity":"high"});
    let admitted = post_as(
        &api,
        &format!("{items}/{same_id}/promote"),
        &PLANNER_KEY,
        &request,
    )
    .await;
    assert_eq!(admitted.status(), StatusCode::CREATED);
    let task_id = json_body(admitted).await["identity"]["id"]
        .as_str()
        .expect("task ID")
        .to_owned();
    let task = json_body(get_as(&api, &format!("/v1/tasks/{task_id}"), &PLANNER_KEY).await).await;
    assert_eq!(task["brief"]["text"], body);
    let listed = json_body(get_as(&api, &items, &PLANNER_KEY).await).await;
    assert_eq!(row(&listed, same_id)["body"], body);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "covers the no-frontmatter, queued-frontmatter and declared-title promotion paths together"
)]
async fn promoted_leads_keep_their_nucleus_title_when_the_brief_declares_none() {
    let (_home, service, _planner_host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let api = router(
        Arc::new(service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let items = format!("{PROJECT}/items");
    let item_body = |listed: &Value, id: &str| {
        listed
            .as_array()
            .expect("items")
            .iter()
            .find(|item| item["id"] == id)
            .expect("item")["body"]
            .as_str()
            .expect("body")
            .to_owned()
    };

    // No frontmatter at all: the stored lead title is injected with the chosen level.
    let lead = json_body(
        post_as(
            &api,
            &items,
            &PLANNER_KEY,
            &json!({"kind":"lead","title":"Ship the export","body":"# Goal\n\nDo the thing.\n"}),
        )
        .await,
    )
    .await;
    let id = lead["id"].as_str().expect("lead ID").to_owned();
    let admitted = post_as(
        &api,
        &format!("{items}/{id}/promote"),
        &PLANNER_KEY,
        &json!({"complexity":"low"}),
    )
    .await;
    assert_eq!(admitted.status(), StatusCode::CREATED);
    let promoted = json_body(admitted).await;
    assert!(
        promoted["title"]
            .as_str()
            .unwrap()
            .contains("Ship the export"),
        "{}",
        promoted["title"]
    );
    let task_id = promoted["identity"]["id"]
        .as_str()
        .expect("task ID")
        .to_owned();
    let task = json_body(get_as(&api, &format!("/v1/tasks/{task_id}"), &PLANNER_KEY).await).await;
    let brief = task["brief"]["text"].as_str().expect("brief").to_owned();
    assert!(brief.contains("title: Ship the export"), "{brief}");
    assert!(brief.contains("complexity: low"), "{brief}");
    assert!(brief.contains("# Goal"), "{brief}");
    let listed = json_body(get_as(&api, &items, &PLANNER_KEY).await).await;
    assert_eq!(item_body(&listed, &id), brief);
    // A retried promotion returns the same task and brief.
    let retry = post_as(
        &api,
        &format!("{items}/{id}/promote"),
        &PLANNER_KEY,
        &json!({"complexity":"low"}),
    )
    .await;
    assert_eq!(retry.status(), StatusCode::OK);
    let repeated = json_body(retry).await;
    assert_eq!(repeated["identity"]["id"], task_id);
    let reread = json_body(get_as(&api, &format!("/v1/tasks/{task_id}"), &PLANNER_KEY).await).await;
    assert_eq!(reread["brief"]["text"].as_str().expect("brief"), brief);

    // Frontmatter without a title gets one added.
    let queued = "---\nqueue:\n  complexity: low\n---\n\n# Goal\n\nDo the thing.\n";
    let lead = json_body(
        post_as(
            &api,
            &items,
            &PLANNER_KEY,
            &json!({"kind":"lead","title":"Ship the export","body":queued}),
        )
        .await,
    )
    .await;
    let queued_id = lead["id"].as_str().expect("lead ID").to_owned();
    let admitted = post_as(
        &api,
        &format!("{items}/{queued_id}/promote"),
        &PLANNER_KEY,
        &json!({}),
    )
    .await;
    assert_eq!(admitted.status(), StatusCode::CREATED);
    let promoted = json_body(admitted).await;
    assert!(
        promoted["title"]
            .as_str()
            .unwrap()
            .contains("Ship the export"),
        "{}",
        promoted["title"]
    );
    let queued_task = promoted["identity"]["id"]
        .as_str()
        .expect("task ID")
        .to_owned();
    let task =
        json_body(get_as(&api, &format!("/v1/tasks/{queued_task}"), &PLANNER_KEY).await).await;
    let brief = task["brief"]["text"].as_str().expect("brief").to_owned();
    assert!(brief.contains("title: Ship the export"), "{brief}");
    assert!(brief.contains("complexity: low"), "{brief}");
    let listed = json_body(get_as(&api, &items, &PLANNER_KEY).await).await;
    assert_eq!(item_body(&listed, &queued_id), brief);

    // A declared title wins and the brief stays byte for byte.
    let declared =
        "---\ntitle: Keep me\nqueue:\n  complexity: low\n---\n\n# Goal\n\nDo the thing.\n";
    let lead = json_body(
        post_as(
            &api,
            &items,
            &PLANNER_KEY,
            &json!({"kind":"lead","title":"Ship the export","body":declared}),
        )
        .await,
    )
    .await;
    let declared_id = lead["id"].as_str().expect("lead ID").to_owned();
    let admitted = post_as(
        &api,
        &format!("{items}/{declared_id}/promote"),
        &PLANNER_KEY,
        &json!({}),
    )
    .await;
    assert_eq!(admitted.status(), StatusCode::CREATED);
    let promoted = json_body(admitted).await;
    assert!(
        promoted["title"].as_str().unwrap().contains("Keep me"),
        "{}",
        promoted["title"]
    );
    let declared_task = promoted["identity"]["id"]
        .as_str()
        .expect("task ID")
        .to_owned();
    let task =
        json_body(get_as(&api, &format!("/v1/tasks/{declared_task}"), &PLANNER_KEY).await).await;
    assert_eq!(task["brief"]["text"].as_str().expect("brief"), declared);
    let listed = json_body(get_as(&api, &items, &PLANNER_KEY).await).await;
    assert_eq!(item_body(&listed, &declared_id), declared);
}

#[tokio::test]
async fn board_lane_dispositions_survive_native_validation_and_readback() {
    let (_home, service, _planner_host) =
        enrolled_fixture(GitHub::new("fixture").expect("client")).await;
    let api = router(
        Arc::new(service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let path = format!("{PROJECT}/lanes/Delivery_Q4");
    let status = format!("{path}/status");
    let doc = json!({"version":0, "title":"Delivery", "aim":"Ship", "document":"Release"});
    assert_eq!(
        put_as(&api, &path, &PLANNER_KEY, &doc).await.status(),
        StatusCode::OK
    );
    let cases: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../../../test/fixtures/lane-dispositions.json"
    ))
    .unwrap();
    for wire in cases {
        let response = post_as(&api, &status, &PLANNER_KEY, &wire).await;
        assert_eq!(response.status(), StatusCode::OK);
        let plan = json_body(get_as(&api, &format!("{PROJECT}/plan"), &PLANNER_KEY).await).await;
        let lane = &plan["documents"][0];
        assert_eq!(lane["status"], wire["status"]);
        assert_eq!(lane["note"], wire["note"]);
    }
}

#[tokio::test]
async fn planning_routes_fence_document_versions_and_admit_tasks_without_host_io() {
    let (_home, service, _planner_host) =
        enrolled_fixture(GitHub::new("fixture").expect("client")).await;
    let api = router(
        Arc::new(service),
        [
            planner_controller(PLANNER_KEY, "planner"),
            Controller {
                credential: BOARD_KEY,
                authority: Authority::Operator {
                    actor: "operator".into(),
                },
            },
        ],
    );

    let plan = format!("{PROJECT}/plan");
    let lane = format!("{PROJECT}/lanes/ui");
    let response = get_as(&api, &plan, &PLANNER_KEY).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["idle"], true);
    let unknown = get_as(&api, "/v1/planning/other/plan", &PLANNER_KEY).await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        json_body(unknown).await["error"],
        ServiceError::TellUnknownProject("other".into()).to_string()
    );
    assert_eq!(
        get_as(&api, &plan, &[0; 32]).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let doc = json!({"version":0,"title":"UI","aim":"Simplify the board","document":"## Board"});
    assert_eq!(
        json_body(put_as(&api, &lane, &PLANNER_KEY, &doc).await).await["version"],
        1
    );
    assert_eq!(
        put_as(&api, &lane, &PLANNER_KEY, &doc).await.status(),
        StatusCode::CONFLICT
    );
    let result = json_body(
        post_as(
            &api,
            &format!("{lane}/status"),
            &PLANNER_KEY,
            &json!({"status":"done", "note":"Landed."}),
        )
        .await,
    )
    .await;
    assert_eq!(result["version"], 1);
    assert_eq!(result["status"], "done");

    let updated = json!({"version":0,"lanes":[{"key":"ui","horizon":"now","doneWhen":"Stable","statusNote":"Ready"}]});
    assert_eq!(
        put_as(&api, &plan, &PLANNER_KEY, &updated).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        put_as(&api, &plan, &PLANNER_KEY, &updated).await.status(),
        StatusCode::CONFLICT
    );
    assert_finished_projection(&api, &plan, &lane, &updated).await;

    let brief = "---\ntitle: From planning\n---\nAdd a fixture.";
    let items = format!("{PROJECT}/items");
    let item = json_body(post_as(&api, &items, &PLANNER_KEY, &json!({
        "kind":"papercut","title":"Add a fixture","body":brief,"lanes":["ui"],"author":"spoofed"
    })).await).await;
    assert_eq!(item["author"], "planner");
    let id = item["id"].as_str().expect("item ID");
    let promote = format!("{items}/{id}/promote");
    let missing = post_as(&api, &promote, &PLANNER_KEY, &json!({})).await;
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    let first = post_as(&api, &promote, &PLANNER_KEY, &json!({"complexity":"low"})).await;
    assert_eq!(first.status(), StatusCode::CREATED);
    let admitted = json_body(first).await;
    assert_eq!(admitted["number"], 1);
    assert_eq!(admitted["reference"], "nucleus-fixture#1");
    let repeated = post_as(&api, &promote, &PLANNER_KEY, &json!({})).await;
    assert_eq!(repeated.status(), StatusCode::OK);
    assert_eq!(json_body(repeated).await["identity"], admitted["identity"]);
    let task_id = admitted["identity"]["id"].as_str().expect("task ID");
    let task = json_body(get_as(&api, &format!("/v1/tasks/{task_id}"), &PLANNER_KEY).await).await;
    assert_eq!(
        task["source"],
        json!({"projectId":"fixture-product","itemId":id})
    );
    let promoted = task["brief"]["text"].as_str().unwrap();
    assert!(promoted.contains("title: From planning"));
    assert!(promoted.contains("complexity: low"));
    assert!(promoted.ends_with("Add a fixture."));
    let source = json_body(get_as(&api, &items, &PLANNER_KEY).await).await;
    assert_eq!(source[0]["body"], brief);
    assert_eq!(task["reference"], "nucleus-fixture#1");
    assert_eq!(task["identity"]["reference"], task_id);
    assert_eq!(task["identity"]["origin_thread"], "planner");

    assert_direct_admission_numbers(&api).await;
}

async fn assert_finished_projection(api: &Router, plan: &str, lane: &str, updated: &Value) {
    let response = json_body(get_as(api, plan, &PLANNER_KEY).await).await;
    assert_eq!(response["idle"], true);
    assert_eq!(response["documents"][0]["note"], "Landed.");
    assert_eq!(response["lanes"], updated["lanes"]);
    assert_eq!(response["activeLanes"], json!([]));
    assert_eq!(response["finishedLanes"][0]["key"], "ui");
    assert_eq!(response["finishedLanes"][0]["status"], "done");
    assert!(response["finishedLanes"][0]["closedAtMs"].is_number());
    assert_eq!(
        put_as(api, plan, &PLANNER_KEY, &json!({"version":1,"lanes":[]}))
            .await
            .status(),
        StatusCode::OK
    );
    let omitted = json_body(get_as(api, plan, &PLANNER_KEY).await).await;
    assert_eq!(omitted["finishedLanes"][0]["statusNote"], "Ready");
    post_as(
        api,
        &format!("{lane}/status"),
        &PLANNER_KEY,
        &json!({"status":"open"}),
    )
    .await;
    let reopened = json_body(get_as(api, plan, &PLANNER_KEY).await).await;
    assert_eq!(reopened["finishedLanes"], json!([]));
    assert_eq!(reopened["documents"][0]["status"], "open");
}

async fn assert_direct_admission_numbers(api: &Router) {
    let missing = post_as(
        api,
        &format!("{PROJECT}/tasks"),
        &PLANNER_KEY,
        &json!({"brief":"A plain brief."}),
    )
    .await;
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    assert!(
        json_body(missing).await["error"]
            .as_str()
            .unwrap()
            .starts_with("queue.complexity is required")
    );
    let direct = post_as(
        api,
        &format!("{PROJECT}/tasks"),
        &PLANNER_KEY,
        &json!({"brief":"---\nqueue:\n  complexity: low\n---\nA fixture brief."}),
    )
    .await;
    assert_eq!(direct.status(), StatusCode::CREATED);
    assert_eq!(json_body(direct).await["number"], 2);
    let legacy = post_as(
        api,
        &format!("{PROJECT}/tasks"),
        &PLANNER_KEY,
        &json!({
            "id":"legacy-admission","reference":"legacy-alias","brief":"---\nqueue:\n  complexity: low\n---\nAn existing CLI admission."
        }),
    )
    .await;
    assert_eq!(legacy.status(), StatusCode::CREATED);
    let legacy = json_body(legacy).await;
    assert_eq!(legacy["number"], 3);
    assert_eq!(legacy["reference"], "nucleus-fixture#3");
    assert_eq!(legacy["identity"]["reference"], "legacy-alias");
    assert_eq!(legacy["identity"]["id"], "legacy-admission");
    assert_eq!(legacy["identity"]["origin_thread"], "planner");
    let duplicate = post_as(
        api,
        &format!("{PROJECT}/tasks"),
        &PLANNER_KEY,
        &json!({
            "id":"legacy-admission", "reference":"legacy-alias", "repository":null,
            "brief":"---\nqueue: {complexity: low}\n---\nDuplicate", "review":null,
            "authorDeclaration":null, "planningCommit":null
        }),
    )
    .await;
    assert!(!duplicate.status().is_success());
    let tasks = json_body(get_as(api, "/v1/tasks", &PLANNER_KEY).await).await;
    assert_eq!(tasks.as_array().expect("task summaries").len(), 3);
}

async fn recover_rewritten_source(service: &Service, api: &Router, restored: &AtomicBool) {
    service.pass().await.expect("observe source mismatch");
    let card = json_body(get_as(api, "/v1/tasks/external", &BOARD_KEY).await).await;
    assert_eq!(card["wait"], "external_merge_blocked");
    assert_eq!(card["attention"], "attention");
    assert_eq!(
        card["waitDetail"],
        "the merged pull request source could not be verified against the task’s recorded head. Use Recheck after the repair."
    );
    assert!(card["nextCheckAt"].is_null());
    restored.store(true, Ordering::Relaxed);
    let owner = Authority::Operator {
        actor: "operator".into(),
    };
    service
        .command("external", &owner, Command::Hold("Source checked".into()))
        .await
        .unwrap();
    service
        .command("external", &owner, Command::Release)
        .await
        .unwrap();
}

fn external_review_forge(
    head: &nucleus_core::Head,
    replacement: &nucleus_core::Head,
    latest: Arc<AtomicBool>,
    restored: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
) -> Router {
    let remote = restored;
    let original = head.clone();
    let descendant = replacement.clone();
    let changed = latest;
    let moved = replacement.clone();
    let first = head.clone();
    Router::new()
        .route(
            &format!("/repos/{REPOSITORY}/git/ref/pull/1/head"),
            get(move || async move {
                let sha = if remote.load(Ordering::Relaxed) {
                    descendant
                } else {
                    original
                };
                Json(json!({"ref":"refs/pull/1/head","object":{"type":"commit","sha":sha}}))
            }),
        )
        .route(
            &format!("/repos/{REPOSITORY}/compare/{head}...{replacement}"),
            get(|| async { Json(json!({"status":"ahead"})) }),
        )
        .route(
            &format!("/repos/{REPOSITORY}/pulls/1"),
            get(move || {
                calls.fetch_add(1, Ordering::Relaxed);
                let seen = if changed.load(Ordering::Relaxed) {
                    &moved
                } else {
                    &first
                };
                let mut pull = forge_pull(seen);
                pull["head"]["ref"] = json!("existing-topic");
                pull["merged"] = json!(true);
                pull["state"] = json!("closed");
                pull["merge_commit_sha"] = json!("f".repeat(40));
                std::future::ready(Json(pull))
            }),
        )
        .route(
            &format!("/repos/{REPOSITORY}/branches/main"),
            get(|| async { Json(json!({"name":"main","commit":{"sha":"f".repeat(40)}})) }),
        )
}

#[tokio::test]
async fn review_entry_names_a_retargeted_pull_in_the_task_wait() {
    let (_home, mut service, planner_server) =
        enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let head = service.fixture().start;
    let retargeted = Arc::new(AtomicBool::new(false));
    let (forge, server) = serve_forge(Router::new().route(
        &format!("/repos/{REPOSITORY}/pulls/1"),
        get({
            let retargeted = retargeted.clone();
            let head = head.clone();
            move || {
                let mut pull = forge_pull(&head);
                pull["base"]["ref"] = json!(if retargeted.load(Ordering::Relaxed) {
                    "main"
                } else {
                    "release/x"
                });
                std::future::ready(Json(pull))
            }
        }),
    ))
    .await;
    service.forge = forge;
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [
            planner_controller(PLANNER_KEY, "planner"),
            Controller {
                credential: BOARD_KEY,
                authority: Authority::Operator {
                    actor: "fixture".into(),
                },
            },
        ],
    );
    let admitted = post_as(
        &api,
        &format!("{PROJECT}/tasks"),
        &BOARD_KEY,
        &json!({
            "id":"release-review",
            "brief":"---\nqueue: {complexity: low}\n---\nReview the release patch.",
            "review":{"url":PR,"head":head},
            "authorDeclaration":crate::tests::author_declaration(),
        }),
    )
    .await;
    assert_eq!(admitted.status(), StatusCode::CREATED);
    assert_eq!(json_body(admitted).await["identity"]["base"], "release/x");

    retargeted.store(true, Ordering::Relaxed);
    let outcomes = service.pass().await.unwrap();
    assert!(matches!(
        outcomes[0].result,
        Err(ServiceError::Forge(ForgeError::BaseChanged))
    ));
    let detail = json_body(get_as(&api, "/v1/tasks/release-review", &PLANNER_KEY).await).await;
    assert_eq!(detail["identity"]["base"], "release/x");
    assert_eq!(detail["wait"], "forge_base_changed");
    assert_eq!(
        detail["waitDetail"],
        "The pull request base changed on GitHub."
    );
    assert!(
        service
            .task("release-review")
            .await
            .unwrap()
            .task
            .run()
            .is_none()
    );
    server.abort();
    planner_server.abort();
}

#[tokio::test]
async fn review_entry_requires_a_readable_base_in_the_selected_repository() {
    let (_home, mut service) = fixture(GitHub::new("fixture").unwrap());
    let head = service.fixture().start;
    let mut foreign = forge_pull(&head);
    foreign["base"]["repo"]["full_name"] = json!("fixture/other");
    let (forge, server) = serve_forge(
        Router::new()
            .route(
                &format!("/repos/{REPOSITORY}/pulls/1"),
                get(move || async { Json(foreign) }),
            )
            .route(
                &format!("/repos/{REPOSITORY}/pulls/2"),
                get(|| async { StatusCode::BAD_GATEWAY }),
            ),
    )
    .await;
    service.forge = forge;
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "operator".into(),
            },
        }],
    );
    for (number, reason) in [(1, "identity does not match"), (2, "HTTP 502")] {
        let refused = post_as(
            &api,
            &format!("{PROJECT}/tasks"),
            &BOARD_KEY,
            &json!({
                "id":"unverified-review",
                "brief":"---\nqueue: {complexity: low}\n---\nReview the fixture patch.",
                "review":{"url":format!("https://github.com/{REPOSITORY}/pull/{number}"),"head":head},
            }),
        )
        .await;
        assert!(!refused.status().is_success());
        let refused = json_body(refused).await;
        let error = refused["error"].as_str().unwrap();
        assert!(
            error.contains("Could not verify the pull request base"),
            "{error}"
        );
        assert!(error.contains(reason), "{error}");
        assert!(matches!(
            service.task("unverified-review").await,
            Err(ServiceError::Missing)
        ));
    }
    server.abort();
}

#[tokio::test]
async fn review_entry_admission_retires_acceptance_when_the_exact_head_changes() {
    let (_home, mut service) = fixture(GitHub::new("fixture").unwrap());
    let head = service.fixture().start.clone();
    let replacement: nucleus_core::Head = "b".repeat(40).parse().unwrap();
    let restored = Arc::new(AtomicBool::new(false));
    let latest = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let app = external_review_forge(
        &head,
        &replacement,
        latest.clone(),
        restored.clone(),
        reads.clone(),
    );
    let (forge, server) = serve_forge(app).await;
    service.forge = forge;
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "operator".into(),
            },
        }],
    );
    let path = format!("{PROJECT}/tasks");
    let input = json!({
        "id":"external",
        "brief":"---\nqueue:\n  complexity: low\n---\nReview the existing fixture change.",
        "review":{"url":PR,"head":head},
    });
    let admitted = post_as(&api, &path, &BOARD_KEY, &input).await;
    assert_eq!(admitted.status(), StatusCode::CREATED);
    assert_eq!(
        json_body(admitted).await["identity"]["entry"],
        "review_entry"
    );
    assert_eq!(reads.load(Ordering::Relaxed), 1);

    let _ = service.pass().await.expect("observe admitted PR");
    let asked = service.task("external").await.expect("task");
    assert_eq!(
        asked.task.question(),
        Some(&Question::Accept { head: head.clone() })
    );
    latest.store(true, Ordering::Relaxed);
    {
        let mut state = service.state.lock().await;
        service.wake_task(
            &mut state,
            "external",
            asked.version,
            crate::schedule::Priority::Wake,
        );
    }
    recover_rewritten_source(&service, &api, &restored).await;
    let _ = service.pass().await.expect("observe replacement head");
    let row = service.task("external").await.expect("reconciled task");
    assert_eq!(row.task.pull_request().expect("PR").head, replacement);
    assert_eq!(row.task.question(), None);
    assert_eq!(
        post_json(
            &api,
            "/v1/tasks/external/commands",
            &BOARD_KEY,
            &json!({"answer":{"accept":{"head":head,"reason":"stale question"}}}),
        )
        .await,
        StatusCode::CONFLICT,
    );
    assert!(
        service
            .task("external")
            .await
            .expect("task")
            .task
            .verdict()
            .is_none()
    );
    server.abort();
}

#[tokio::test]
async fn planning_decision_history_identifies_authenticated_actors() {
    let (_home, service, _planner_host) =
        enrolled_fixture(GitHub::new("fixture").expect("client")).await;
    let api = router(
        Arc::new(service),
        [
            planner_controller(PLANNER_KEY, "planner"),
            Controller {
                credential: BOARD_KEY,
                authority: Authority::Operator {
                    actor: "operator".into(),
                },
            },
        ],
    );
    let decisions = format!("{PROJECT}/decisions");
    let duplicate = post_as(
        &api,
        &decisions,
        &PLANNER_KEY,
        &json!({
            "question":"Ship?", "options":[{"id":"yes","label":"Ship"},{"id":"no","label":" Ship "}]
        }),
    )
    .await;
    assert_eq!(duplicate.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(duplicate).await["error"],
        "decision option labels must be distinct"
    );
    let added = post_as(
        &api,
        &decisions,
        &PLANNER_KEY,
        &json!({
            "question":"Ship?",
            "options":[{"id":"yes","label":"Ship"},{"id":"no","label":"Hold"},
                {"id":"revise","label":"Revise"},{"id":"wait","label":"Wait"}],
            "author":"spoofed"
        }),
    )
    .await;
    assert_eq!(added.status(), StatusCode::CREATED);
    let decision = json_body(added).await;
    assert_eq!(decision["author"], "planner");
    assert_eq!(decision["options"].as_array().unwrap().len(), 4);
    let id = decision["id"].as_str().expect("decision ID");
    let answer = format!("{decisions}/{id}/answer");
    assert_eq!(
        post_as(&api, &answer, &PLANNER_KEY, &json!({"optionId":"yes"}))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_as(&api, &answer, &BOARD_KEY, &json!({"optionId":"unknown"}))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    for option in ["yes", "no"] {
        let answered = json_body(
            post_as(
                &api,
                &answer,
                &BOARD_KEY,
                &json!({"optionId":option,"author":"spoofed"}),
            )
            .await,
        )
        .await;
        assert_eq!(answered["answer"]["author"], "operator");
        assert_eq!(answered["answer"]["optionId"], option);
    }
    let custom = json_body(
        post_as(
            &api,
            &answer,
            &BOARD_KEY,
            &json!({"answer":"Ship after checks", "basedOnOptionId":"yes"}),
        )
        .await,
    )
    .await;
    assert_eq!(custom["answer"]["answer"], "Ship after checks");
    assert_eq!(custom["answer"]["basedOnOptionId"], "yes");
    let pending = format!("{decisions}?pending=true");
    assert_eq!(
        json_body(get_as(&api, &pending, &BOARD_KEY).await).await,
        json!([])
    );
    let history = format!("{PROJECT}/history/decision/{id}");
    let history = json_body(get_as(&api, &history, &BOARD_KEY).await).await;
    assert_eq!(history[0]["actor"], "planner");
    assert_eq!(history[1]["snapshot"]["answer"]["optionId"], "yes");
    assert_eq!(history[2]["snapshot"]["answer"]["optionId"], "no");
    assert_eq!(
        history[3]["snapshot"]["answer"]["answer"],
        "Ship after checks"
    );
}

// Pause the real Git invocation after admission has released the state lock.
fn gated_git(service: &mut Service, home: &std::path::Path) -> Arc<crate::project::git_gate::Gate> {
    service.git = crate::project::LocalGit(home.to_path_buf());
    crate::project::git_gate::install(home.to_path_buf())
}

pub(super) async fn wait_for_git(gate: &crate::project::git_gate::Gate, count: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while gate.entered.load(Ordering::SeqCst) < count {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Git consultations entered");
}

#[tokio::test]
async fn reopened_promoted_item_conflicts_without_another_admission() {
    let (_home, service, _planner_host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let items = format!("{PROJECT}/items");
    let item = json_body(
        post_as(
            &api,
            &items,
            &PLANNER_KEY,
            &json!({
                "kind":"papercut", "title":"Reopen", "body":"A fixture."
            }),
        )
        .await,
    )
    .await;
    let id = item["id"].as_str().unwrap();
    let path = format!("{items}/{id}/promote");
    let first = post_as(&api, &path, &PLANNER_KEY, &json!({"complexity":"low"})).await;
    assert_eq!(first.status(), StatusCode::CREATED);
    let task = json_body(first).await;
    let task_id = task["identity"]["id"].as_str().unwrap();
    let retry = post_as(&api, &path, &PLANNER_KEY, &json!({})).await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(json_body(retry).await["identity"], task["identity"]);
    assert_eq!(
        post_as(
            &api,
            &format!("/v1/tasks/{task_id}/commands"),
            &PLANNER_KEY,
            &json!("cancel")
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        post_as(
            &api,
            &format!("{items}/{id}/drop"),
            &PLANNER_KEY,
            &json!({"reason":"Cancelled", "disposition":"deprecated"})
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        post_as(
            &api,
            &format!("{items}/{id}/reopen"),
            &PLANNER_KEY,
            &json!({"note":"Again"})
        )
        .await
        .status(),
        StatusCode::OK
    );
    let history_path = format!("{PROJECT}/history/item/{id}");
    let history = json_body(get_as(&api, &history_path, &PLANNER_KEY).await).await;
    let before = json_body(get_as(&api, &format!("/v1/tasks/{task_id}"), &PLANNER_KEY).await).await;
    let response = post_as(&api, &path, &PLANNER_KEY, &json!({})).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        json_body(get_as(&api, &history_path, &PLANNER_KEY).await).await,
        history
    );
    assert_eq!(
        json_body(get_as(&api, &format!("/v1/tasks/{task_id}"), &PLANNER_KEY).await).await,
        before
    );
    let listed = json_body(get_as(&api, &items, &PLANNER_KEY).await).await;
    assert_eq!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == id)
            .unwrap()["state"],
        "open"
    );
    {
        let state = service.state.lock().await;
        assert_eq!(state.store.list().unwrap().readable.len(), 1);
        assert_eq!(
            state
                .store
                .source_task(&nucleus_store::planning::ItemSource {
                    project_id: "fixture-product".into(),
                    item_id: id.into()
                })
                .unwrap()
                .as_deref(),
            Some(task_id)
        );
    }
    assert_next_promotion_number(&api, &items).await;
}

async fn assert_next_promotion_number(api: &Router, items: &str) {
    let other = json_body(
        post_as(
            api,
            items,
            &PLANNER_KEY,
            &json!({"kind":"papercut", "title":"Next", "body":"Another fixture."}),
        )
        .await,
    )
    .await;
    let next = post_as(
        api,
        &format!("{items}/{}/promote", other["id"].as_str().unwrap()),
        &PLANNER_KEY,
        &json!({"complexity":"low"}),
    )
    .await;
    assert_eq!(next.status(), StatusCode::CREATED);
    assert_eq!(json_body(next).await["number"], 2);
}

#[tokio::test]
async fn concurrent_promotions_return_one_task_and_publish_one_wake() {
    let (home, mut service, _planner_host) =
        enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let gate = gated_git(&mut service, home.path());
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let items = format!("{PROJECT}/items");
    let item = json_body(
        post_as(
            &api,
            &items,
            &PLANNER_KEY,
            &json!({
                "kind":"papercut", "title":"Concurrent", "body":"A fixture."
            }),
        )
        .await,
    )
    .await;
    let path = format!("{items}/{}/promote", item["id"].as_str().unwrap());
    let mut changes = service.changes.subscribe();
    let request = |api: Router, path: String| {
        tokio::spawn(async move {
            post_as(&api, &path, &PLANNER_KEY, &json!({"complexity":"low"})).await
        })
    };
    let first = request(api.clone(), path.clone());
    let second = request(api.clone(), path);
    wait_for_git(&gate, 2).await;
    gate.release();
    let first = first.await.unwrap();
    let second = second.await.unwrap();
    assert!(matches!(
        (first.status(), second.status()),
        (StatusCode::CREATED, StatusCode::OK) | (StatusCode::OK, StatusCode::CREATED)
    ));
    let first = json_body(first).await;
    let second = json_body(second).await;
    assert_eq!(first["identity"], second["identity"]);
    assert_eq!(first["number"], second["number"]);
    assert_eq!(first["number"], 1);
    let change = changes.try_recv().expect("one admission wake");
    assert_eq!(change.task_id, first["identity"]["id"].as_str().unwrap());
    assert!(changes.try_recv().is_err());
    let state = service.state.lock().await;
    assert_eq!(state.capacity_waiters.len(), 1);
}

#[tokio::test]
async fn admission_rechecks_scope_after_git_consultation() {
    let (home, mut service, _planner_host) =
        enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let gate = gated_git(&mut service, home.path());
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let request = tokio::spawn(async move {
        post_as(
            &api,
            &format!("{PROJECT}/tasks"),
            &PLANNER_KEY,
            &json!({"brief":"---\nqueue:\n  complexity: low\n---\nA fixture."}),
        )
        .await
    });
    wait_for_git(&gate, 1).await;
    service.state.lock().await.settings.projects = Some(nucleus_store::Projects::default());
    gate.release();
    let response = request.await.unwrap();
    assert_ne!(response.status(), StatusCode::CREATED);
    let state = service.state.lock().await;
    assert!(state.capacity_waiters.is_empty());
}

#[tokio::test]
async fn reopen_items_preserves_history_and_rejects_stale_versions() {
    let (_home, service, _planner_host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let api = router(
        Arc::new(service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let items = format!("{PROJECT}/items");
    for (action, body) in [
        ("park", json!({"reason":"Later", "revisitAt":"2026-01-01"})),
        ("drop", json!({"reason":"Done", "disposition":"completed"})),
    ] {
        let created = json_body(
            post_as(
                &api,
                &items,
                &PLANNER_KEY,
                &json!({"kind":"papercut", "title":action, "body":"Body"}),
            )
            .await,
        )
        .await;
        let id = created["id"].as_str().unwrap();
        let history =
            json_body(get_as(&api, &format!("{PROJECT}/history/item/{id}"), &PLANNER_KEY).await)
                .await;
        let version = history[0]["sequence"].as_i64().unwrap();
        assert_eq!(
            post_as(&api, &format!("{items}/{id}/{action}"), &PLANNER_KEY, &body)
                .await
                .status(),
            StatusCode::OK
        );
        let reopen = format!("{items}/{id}/reopen");
        assert_eq!(
            post_as(
                &api,
                &reopen,
                &PLANNER_KEY,
                &json!({"version":version, "note":"Again"})
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
        let result =
            json_body(post_as(&api, &reopen, &PLANNER_KEY, &json!({"note":"Again"})).await).await;
        assert_eq!(result["state"], "open");
        let history =
            json_body(get_as(&api, &format!("{PROJECT}/history/item/{id}"), &PLANNER_KEY).await)
                .await;
        assert_eq!(result["version"], history[2]["sequence"]);
        assert_eq!(history[2]["snapshot"]["note"], "Again");
        let edit =
            json!({"version":result["version"], "title":"Updated", "body":"Body", "lanes":[]});
        assert_eq!(
            put_as(&api, &format!("{items}/{id}"), &PLANNER_KEY, &edit)
                .await
                .status(),
            StatusCode::OK
        );
        if action == "park" {
            assert_park_version_guard(&api, &items, id, &result).await;
        } else {
            assert_eq!(history[1]["snapshot"]["disposition"], "completed");
        }
    }
}

async fn assert_park_version_guard(
    api: &Router,
    items: &str,
    id: &str,
    result: &serde_json::Value,
) {
    let park = format!("{items}/{id}/park");
    let stale = json!({"reason":"Stale", "revisitAt":"2027-01-01", "version":result["version"]});
    assert_eq!(
        post_as(api, &park, &PLANNER_KEY, &stale).await.status(),
        StatusCode::CONFLICT
    );
    let after_edit =
        json_body(get_as(api, &format!("{PROJECT}/history/item/{id}"), &PLANNER_KEY).await).await;
    assert_eq!(after_edit.as_array().unwrap().len(), 4);
    assert_eq!(after_edit[3]["snapshot"]["state"], "open");
    assert_eq!(after_edit[3]["snapshot"]["title"], "Updated");
    let current = after_edit[3]["sequence"].as_i64().unwrap();
    assert_eq!(
        post_as(
            api,
            &park,
            &PLANNER_KEY,
            &json!({"reason":"Current", "revisitAt":"2027-01-01", "version":current}),
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        post_as(api, &park, &PLANNER_KEY, &stale).await.status(),
        StatusCode::CONFLICT
    );
    let parked =
        json_body(get_as(api, &format!("{PROJECT}/history/item/{id}"), &PLANNER_KEY).await).await;
    assert_eq!(parked.as_array().unwrap().len(), 5);
    assert_eq!(parked[4]["snapshot"]["reason"], "Current");
    assert_eq!(parked[4]["snapshot"]["revisitAt"], "2027-01-01");
    let current = parked[4]["sequence"].as_i64().unwrap();
    assert_eq!(
        post_as(
            api,
            &park,
            &PLANNER_KEY,
            &json!({"reason":"Current", "revisitAt":"2028-01-01", "version":current}),
        )
        .await
        .status(),
        StatusCode::OK
    );
}

async fn stored_label_fixture() -> (tempfile::TempDir, Service) {
    let (home, service) = registry_fixture(GitHub::new("fixture").expect("client"));
    service.host.fixture_project_shell(
        &json!({
            "projects": [{
                "id": "local-fixture",
                "workspaceRoot": service.fixture().checkout,
            }],
            "threads": [{"id":"named-thread", "title":"Longhorn filer"}],
            "archivedThreads": [{"id":"archived-thread", "title":"Archived collaborator"}],
        }),
        "fixture-acp",
    );
    let current = service.settings.read::<nucleus_store::Projects>().unwrap();
    let (updated, _) = service
        .settings
        .edit(
            &current.revision,
            |projects: &mut nucleus_store::Projects| {
                projects.projects.insert(
                    "local-fixture".into(),
                    nucleus_store::ProjectSettings {
                        planner_claim: None,
                        claimed_planner_threads: vec!["past-planner".into()],
                        name: "Longhorn".into(),
                        archived: false,
                        archive_event: None,
                        repositories: Vec::new(),
                        require_up_to_date_base: false,
                        pre_merge_check: None,
                        test_temp: nucleus_store::TestTempPlacement::Ram,
                        reuse_checkout_folders: false,
                    },
                );
                Ok(())
            },
        )
        .unwrap();
    service.state.lock().await.settings.projects = Some(updated.value);

    let rows = [
        ("past-planner", "past-planner", Some("local-fixture")),
        ("named-thread-item", "named-thread", None),
        ("archived-thread-item", "archived-thread", None),
        (
            "attested-operator-item",
            "operator via T3 Inbox (attested)",
            None,
        ),
        ("fixture-operator-item", "fixture-operator", None),
        ("unknown-item", "unknown-thread-id", None),
    ];
    {
        let mut state = service.state.lock().await;
        for (id, actor, author_project_id) in rows {
            state
                .store
                .add_item_with_author_project(
                    "local-fixture",
                    id.into(),
                    nucleus_store::planning::ItemKind::Papercut,
                    nucleus_store::planning::ItemContent {
                        title: id.into(),
                        body: "A real stored planning row.".into(),
                        lanes: Vec::new(),
                    },
                    author_project_id.map(str::to_owned),
                    nucleus_store::planning::WriteAt { actor, at_ms: 42 },
                )
                .expect("persist item and history row");
        }
    }

    (home, service)
}

#[tokio::test]
async fn paired_item_authors_and_actors_have_labels_from_stored_rows() {
    let (home, service) = stored_label_fixture().await;
    let assets = home.path().join("board");
    std::fs::create_dir(&assets).expect("assets directory");
    std::fs::write(assets.join("index.html"), "<script src='/app.js'></script>")
        .expect("board HTML");
    std::fs::write(assets.join("app.js"), "document.title = 'Fixture Board';")
        .expect("board JavaScript");
    let api = router_with_board(
        Arc::new(service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "operator via T3 Inbox (attested)".into(),
            },
        }],
        &assets,
    )
    .expect("paired board router");
    let cookie = pair_board(&api, &BOARD_KEY).await;
    let listed = json_body(
        browser_request(
            &api,
            Method::GET,
            "/api/engine/planning/local-fixture/items",
            Some(&cookie),
            None,
        )
        .await,
    )
    .await;
    let author_labels = listed
        .as_array()
        .expect("stored item rows")
        .iter()
        .map(|row| {
            (
                row["id"].as_str().unwrap(),
                row["authorLabel"].as_str().unwrap(),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(author_labels["past-planner"], "Longhorn planner");
    assert_eq!(author_labels["named-thread-item"], "Longhorn filer");
    assert_eq!(
        author_labels["archived-thread-item"],
        "Archived collaborator"
    );
    assert_eq!(author_labels["attested-operator-item"], "Operator");
    assert_eq!(author_labels["fixture-operator-item"], "Operator");
    assert_eq!(author_labels["unknown-item"], "Agent thread");

    for (id, expected) in [
        ("past-planner", "Longhorn planner"),
        ("named-thread-item", "Longhorn filer"),
        ("archived-thread-item", "Archived collaborator"),
        ("attested-operator-item", "Operator"),
        ("fixture-operator-item", "Operator"),
        ("unknown-item", "Agent thread"),
    ] {
        let history = json_body(
            browser_request(
                &api,
                Method::GET,
                &format!("/api/engine/planning/local-fixture/history/item/{id}"),
                Some(&cookie),
                None,
            )
            .await,
        )
        .await;
        assert_eq!(history[0]["actorLabel"], expected, "{id}");
    }
}

/// A plan of 205 steps is past the board's old 200-entry cap. The native store
/// keeps every step in saved order through an edit that crosses the old cutoff.
#[tokio::test]
async fn native_plan_round_trips_more_than_two_hundred_steps() {
    const STEPS: usize = 205;
    const BODY_BOUND: usize = 6 * nucleus_store::planning::MAX_TEXT_BYTES + 64 * 1024;
    let (_home, service, _planner_host) =
        enrolled_fixture(GitHub::new("fixture").expect("client")).await;
    let api = router(
        Arc::new(service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let plan = format!("{PROJECT}/plan");
    for index in 0..STEPS {
        let path = format!("{PROJECT}/lanes/{}", plan_lane_key(index));
        let doc = json!({"version": 0, "title": format!("Lane {index}"), "aim": "Ship", "document": "Release"});
        assert_eq!(
            put_as(&api, &path, &PLANNER_KEY, &doc).await.status(),
            StatusCode::OK
        );
    }
    let horizons = ["now", "next", "later"];
    let seeded: Vec<Value> = (0..STEPS)
        .map(|index| {
            json!({
                "key": plan_lane_key(index),
                "horizon": horizons[index % 3],
                "doneWhen": if index % 4 == 0 { format!("Shipped {index}") } else { String::new() },
                "statusNote": format!("Note {index}"),
            })
        })
        .collect();
    let saved = put_as(
        &api,
        &plan,
        &PLANNER_KEY,
        &json!({"version": 0, "lanes": seeded}),
    )
    .await;
    assert_eq!(saved.status(), StatusCode::OK);
    assert_eq!(json_body(saved).await["version"], 1);
    let read = plan_view(&api, &plan).await;
    assert_eq!(read["version"], 1);
    assert_eq!(
        read["lanes"],
        json!(seeded),
        "the first read is the saved order"
    );

    let mut edited = seeded.clone();
    let moved = edited.remove(10);
    edited.insert(202, moved);
    edited[199]["statusNote"] = json!("Edited before the cutoff");
    edited[201]["doneWhen"] = json!("Edited across the cutoff");
    edited[202]["horizon"] = json!("next");
    let body = json!({"version": 1, "lanes": edited});
    assert!(
        body.to_string().len() < BODY_BOUND,
        "a 205-step save is within the native bound"
    );
    let save = put_as(&api, &plan, &PLANNER_KEY, &body).await;
    assert_eq!(save.status(), StatusCode::OK);
    assert_eq!(json_body(save).await["version"], 2);

    let stored = plan_view(&api, &plan).await;
    assert_eq!(stored["version"], 2);
    assert_eq!(stored["lanes"].as_array().map(Vec::len), Some(STEPS));
    assert_eq!(
        stored["lanes"],
        json!(edited),
        "the readback is the saved order"
    );
    assert_eq!(stored["lanes"][202]["key"], json!(plan_lane_key(10)));

    // The same route refuses what the store refuses, and a refused save changes nothing.
    let current = json!(edited);
    let stale = put_as(
        &api,
        &plan,
        &PLANNER_KEY,
        &json!({"version": 1, "lanes": current}),
    )
    .await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let mut duplicate = edited.clone();
    duplicate.push(edited[0].clone());
    let mut unknown = edited.clone();
    unknown[STEPS - 1]["key"] = json!("no_such_lane");
    let mut newline = edited.clone();
    newline[150]["doneWhen"] = json!("first\nsecond");
    let mut too_long = edited.clone();
    too_long[150]["doneWhen"] = json!("x".repeat(301));
    for refused in [duplicate, unknown, newline, too_long] {
        let response = put_as(
            &api,
            &plan,
            &PLANNER_KEY,
            &json!({"version": 2, "lanes": refused}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let after = plan_view(&api, &plan).await;
    assert_eq!(after["version"], 2);
    assert_eq!(after["lanes"], json!(edited));
}

fn plan_lane_key(index: usize) -> String {
    format!("lane_{index:03}")
}

fn native_lane_title(index: usize) -> String {
    format!("Lane {index:03}")
}

async fn plan_view(api: &Router, plan: &str) -> Value {
    json_body(get_as(api, plan, &PLANNER_KEY).await).await
}

/// The built board, driven in Chrome against the native router on loopback.
///
/// Ignored by default: it needs a built board (`NUCLEUS_BOARD_ASSETS`), an
/// installed Chrome, Playwright Core (`NUCLEUS_PLAYWRIGHT_CORE`), and the driver
/// named by `NUCLEUS_BOARD_DRIVER`, which is `scripts/acceptance/native-board-round-trip.mjs`.
/// The driver pairs, edits and saves through the board's own routes. This test
/// checks the saved request and the board's read-back against the order it
/// computes itself, and the native store against the same order.
#[tokio::test]
#[ignore = "drives Chrome against the built board; see scripts/acceptance/native-board-round-trip.mjs"]
async fn built_board_round_trips_a_plan_of_more_than_two_hundred_steps() {
    const STEPS: usize = 205;
    const BODY_BOUND: usize = 6 * nucleus_store::planning::MAX_TEXT_BYTES + 64 * 1024;
    let assets = std::path::PathBuf::from(
        std::env::var("NUCLEUS_BOARD_ASSETS").expect("NUCLEUS_BOARD_ASSETS names the built board"),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("loopback listener");
    let address = listener.local_addr().expect("loopback address");
    let (_home, service) = built_board_fixture(address, STEPS).await;
    let service = Arc::new(service);
    let api = router_with_board(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "operator".into(),
            },
        }],
        &assets,
    )
    .expect("board router");

    let seeded = seeded_plan(STEPS);
    let first = request_at(
        &api,
        Method::PUT,
        "/v1/planning/local-fixture/plan",
        &BOARD_KEY,
        Some(&json!({"version": 0, "lanes": seeded})),
        address,
    )
    .await;
    let first_status = first.status();
    let first_body = json_body(first).await;
    assert_eq!(
        first_status,
        StatusCode::OK,
        "seed the first native plan: {first_body}"
    );
    let link = json_body(
        request_at(
            &api,
            Method::POST,
            "/v1/board/link",
            &BOARD_KEY,
            Some(&json!({})),
            address,
        )
        .await,
    )
    .await;
    let url = link["url"].as_str().expect("one-use board link").to_owned();
    assert!(
        url.starts_with(&format!("http://{address}/#token=")),
        "link names the served address"
    );

    let app = api.clone();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let report = run_board_driver(&url).await;
    server.abort();

    let expected = expected_after_native_edits(&seeded);
    let saved_bytes = assert_board_save(&report, &expected, BODY_BOUND);
    let stored = service
        .state
        .lock()
        .await
        .store
        .plan("local-fixture")
        .expect("stored native plan");
    let native = serde_json::to_value(&stored).expect("plan wire shape");
    assert_eq!(
        native["version"], 2,
        "the native store holds the save: {native}"
    );
    assert_eq!(native["lanes"].as_array().map(Vec::len), Some(STEPS));
    assert_eq!(
        native["lanes"],
        json!(expected),
        "the native read-back is the saved order and fields"
    );
    std::fs::write(
        std::env::temp_dir().join("native-board-evidence.json"),
        serde_json::to_vec_pretty(&json!({
            "savedRequestBytes": saved_bytes,
            "bodyBound": BODY_BOUND,
            "steps": STEPS,
            "version": native["version"],
            "lanesAfterEdit": native["lanes"],
        }))
        .expect("evidence JSON"),
    )
    .expect("evidence file");
}

/// The isolated native project the board edits: 205 lanes, a registered
/// project, and this service's loopback address for its one-use board link.
async fn built_board_fixture(
    address: std::net::SocketAddr,
    steps: usize,
) -> (tempfile::TempDir, Service) {
    let (home, mut service) = registry_fixture(GitHub::new("fixture").expect("client"));
    service.callback = address;
    service.host.fixture_project_shell(
        &json!({
            "projects": [{"id": "local-fixture", "workspaceRoot": service.fixture().checkout}],
            "threads": [],
        }),
        "fixture-acp",
    );
    let current = service.settings.read::<nucleus_store::Projects>().unwrap();
    let (updated, _) = service
        .settings
        .edit(
            &current.revision,
            |projects: &mut nucleus_store::Projects| {
                projects.projects.insert(
                    "local-fixture".into(),
                    nucleus_store::ProjectSettings {
                        planner_claim: None,
                        claimed_planner_threads: Vec::new(),
                        name: "Longhorn".into(),
                        archived: false,
                        archive_event: None,
                        repositories: Vec::new(),
                        require_up_to_date_base: false,
                        pre_merge_check: None,
                        test_temp: nucleus_store::TestTempPlacement::Ram,
                        reuse_checkout_folders: false,
                    },
                );
                Ok(())
            },
        )
        .unwrap();
    service.state.lock().await.settings.projects = Some(updated.value);
    let mut state = service.state.lock().await;
    for index in 0..steps {
        state
            .store
            .put_lane(
                "local-fixture",
                &plan_lane_key(index),
                0,
                nucleus_store::planning::LaneDocument {
                    title: native_lane_title(index),
                    aim: "Ship the step".into(),
                    document: "Release notes".into(),
                },
                nucleus_store::planning::WriteAt {
                    actor: "operator",
                    at_ms: 42,
                },
            )
            .expect("seed lane");
    }
    drop(state);
    (home, service)
}

/// The starting plan: every step Now, with a completion criterion on every
/// fourth step and a status note on each.
fn seeded_plan(steps: usize) -> Vec<Value> {
    (0..steps)
        .map(|index| {
            json!({
                "key": plan_lane_key(index),
                "horizon": "now",
                "doneWhen": if index % 4 == 0 { format!("Shipped {index}") } else { String::new() },
                "statusNote": format!("Note {index}"),
            })
        })
        .collect()
}

/// Run the Chrome driver against the served board and return its report.
async fn run_board_driver(url: &str) -> Value {
    let driver =
        std::env::var("NUCLEUS_BOARD_DRIVER").expect("NUCLEUS_BOARD_DRIVER names the driver");
    let output = std::env::temp_dir().join(format!("native-board-{}.json", std::process::id()));
    let run = tokio::process::Command::new("node")
        .arg(&driver)
        .env("NUCLEUS_BOARD_URL", url)
        .env("NUCLEUS_BOARD_OUTPUT", &output)
        .env("NUCLEUS_BOARD_PROJECT", "Longhorn")
        .output()
        .await
        .expect("driver runs");
    assert!(
        run.status.success(),
        "driver failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let report = serde_json::from_slice(&std::fs::read(&output).expect("driver report"))
        .expect("driver JSON");
    let _ = std::fs::remove_file(&output);
    report
}

/// A request addressed to the served loopback address, as the board's own browser requests are.
async fn request_at(
    api: &Router,
    method: Method,
    path: &str,
    key: &[u8; 32],
    body: Option<&Value>,
    address: std::net::SocketAddr,
) -> Response {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(HOST, address.to_string())
        .header(AUTHORIZATION, format!("Bearer {}", hex::encode(key)));
    if key == &PLANNER_KEY {
        request = request.header("x-nucleus-t3-caller", "planner");
    }
    let body = match body {
        Some(body) => {
            request = request.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    api.clone()
        .oneshot(request.body(body).expect("request"))
        .await
        .expect("response")
}

/// Check the board's saved request and its read-back. Returns the request size.
fn assert_board_save(report: &Value, expected: &[Value], bound: usize) -> usize {
    let bytes = usize::try_from(
        report["savedRequest"]["bytes"]
            .as_u64()
            .expect("saved request bytes"),
    )
    .expect("request size fits");
    assert!(
        bytes < bound,
        "the board's save is {bytes} bytes, within {bound}"
    );
    assert_eq!(
        report["savedRequest"]["status"], 200,
        "the board's save was accepted"
    );
    assert_eq!(
        report["savedRequest"]["body"]["version"], 1,
        "the board saved at the version it read"
    );
    assert_eq!(
        report["savedRequest"]["body"]["lanes"],
        json!(expected),
        "the board sent the exact order"
    );
    assert_eq!(report["boardReadBack"]["version"], 2);
    assert_eq!(
        report["boardReadBack"]["lanes"],
        json!(expected),
        "the board re-read the saved order"
    );
    bytes
}

/// The order the board's edits must produce: lane 198 moves down six places,
/// across the old cutoff at 200; then lane 000 moves to Next. With no Later
/// steps in the plan, a step moved to Next lands at the end.
fn expected_after_native_edits(seeded: &[Value]) -> Vec<Value> {
    let position = |lanes: &[Value], key: &str| {
        lanes
            .iter()
            .position(|lane| lane["key"] == key)
            .expect("lane in plan")
    };
    let mut lanes = seeded.to_vec();
    for _ in 0..6 {
        let index = position(&lanes, &plan_lane_key(198));
        lanes.swap(index, index + 1);
    }
    let index = position(&lanes, &plan_lane_key(0));
    let mut moved = lanes.remove(index);
    moved["horizon"] = json!("next");
    lanes.push(moved);
    lanes
}

async fn delete_as(api: &Router, path: &str, key: &[u8; 32], body: Option<&Value>) -> Response {
    let mut request = Request::delete(path)
        .header("host", LOCAL_HOST)
        .header("authorization", format!("Bearer {}", hex::encode(key)));
    if key == &PLANNER_KEY {
        request = request.header("x-nucleus-t3-caller", "planner");
    }
    let body = match body {
        Some(value) => {
            request = request.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    api.clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise milestone HTTP routes, conflicts, membership, archive, and auth fences"
)]
async fn milestone_http_routes_enforce_auth_fences_and_membership_rules() {
    let (_home, service, _host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [
            planner_controller(PLANNER_KEY, "planner"),
            Controller {
                credential: BOARD_KEY,
                authority: Authority::Operator {
                    actor: "operator".into(),
                },
            },
        ],
    );
    for key in ["qa", "delivery", "docs", "dropped-lane"] {
        assert_eq!(
            put_as(
                &api,
                &format!("{PROJECT}/lanes/{key}"),
                &PLANNER_KEY,
                &json!({"version":0,"title":key,"aim":"Ship","document":"Fixture lane."}),
            )
            .await
            .status(),
            StatusCode::OK
        );
    }
    assert_eq!(
        post_as(
            &api,
            &format!("{PROJECT}/lanes/dropped-lane/status"),
            &PLANNER_KEY,
            &json!({"status":"dropped","note":"No longer needed"}),
        )
        .await
        .status(),
        StatusCode::OK
    );

    let milestones = "/v1/projects/fixture-product/milestones";
    // Unauthenticated requests fail closed.
    let unauth = api
        .clone()
        .oneshot(
            Request::get(milestones)
                .header("host", LOCAL_HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Unverified T3 caller fails closed.
    let unverified_req = api.clone().oneshot(
        Request::get(milestones)
            .header("host", LOCAL_HOST)
            .header(
                "authorization",
                format!("Bearer {}", hex::encode(PLANNER_KEY)),
            )
            .header("x-nucleus-t3-caller", "unrelated-planner")
            .body(Body::empty())
            .unwrap(),
    );
    assert_eq!(
        unverified_req.await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    let input = json!({
        "id": "round-10", "title": "Round 10 QA", "targetKind": "milestone_qa",
        "reportLaneKey": "qa", "lanes": ["delivery"], "requestId": "http-create-round-10"
    });
    let create = post_as(&api, milestones, &PLANNER_KEY, &input).await;
    assert_eq!(create.status(), StatusCode::CREATED);
    let created = json_body(create).await;
    assert_eq!(created["status"], "open");
    assert_eq!(created["members"][0]["laneKey"], "delivery");
    assert_eq!(created["revision"], 1);

    let path = format!("{milestones}/round-10");
    let lanes = format!("{path}/lanes");
    let attach = json!({"revision": 1, "lane": "docs"});
    let attached = json_body(post_as(&api, &lanes, &PLANNER_KEY, &attach).await).await;
    assert_eq!(attached["revision"], 2);
    let stale = post_as(
        &api,
        &lanes,
        &PLANNER_KEY,
        &json!({"revision": 1, "lane": "qa"}),
    )
    .await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert_eq!(json_body(stale).await["currentRevision"], 2);

    let removed = delete_as(
        &api,
        &format!("{lanes}/delivery?revision=2&reason=Deferred"),
        &PLANNER_KEY,
        None,
    )
    .await;
    assert_eq!(removed.status(), StatusCode::OK);
    assert_eq!(json_body(removed).await["revision"], 3);
    let stale = post_as(&api, &lanes, &PLANNER_KEY, &attach).await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert_eq!(json_body(stale).await["currentRevision"], 3);

    let cancelled = post_as(
        &api,
        &format!("{path}/cancel"),
        &PLANNER_KEY,
        &json!({"revision": 3, "reason": "Superseded"}),
    )
    .await;
    assert_eq!(cancelled.status(), StatusCode::OK);
    assert_eq!(json_body(cancelled).await["status"], "cancelled");
    let replay = post_as(&api, milestones, &PLANNER_KEY, &input).await;
    assert_eq!(replay.status(), StatusCode::OK);
    let replay = json_body(replay).await;
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["id"], created["id"]);
    assert_eq!(replay["status"], "cancelled");

    assert_eq!(
        post_as(
            &api,
            &format!("{PROJECT}/archive"),
            &PLANNER_KEY,
            &json!({"reason":"Pause project"})
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        get_as(&api, milestones, &BOARD_KEY).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        post_as(&api, milestones, &BOARD_KEY, &input).await.status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise origin/main pinning, idempotency, QA fail/pass, release approval, and planner notices"
)]
async fn milestone_admits_pinned_qa_and_tells_planner_about_verdict_and_settlement() {
    use nucleus_core::{
        LaunchInputs, Observation, Observed, Report, ReportDelivery, RunState, Workspace,
    };
    use std::sync::Mutex as StdMutex;

    let (home, mut service) = registry_fixture(GitHub::new("fixture").expect("forge"));
    let head = service.fixture().start.clone();
    let checkout = service.fixture().checkout.clone();
    crate::tests::git(
        &checkout,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    let forge_head = head.clone();
    let (forge, forge_server) = serve_forge(
        Router::new()
            .route(
                &format!("/repos/{}/branches/main", crate::tests::REPOSITORY),
                get({
                    let h = forge_head.clone();
                    move || async move { Json(json!({"name": "main", "commit": {"sha": h}})) }
                }),
            )
            .route(
                &format!("/repos/{}/branches", crate::tests::REPOSITORY),
                get({
                    let h = forge_head.clone();
                    move || async move { Json(vec![json!({"name": "main", "commit": {"sha": h}})]) }
                }),
            )
            .route(
                "/graphql",
                post(|| async {
                    Json(json!({"data":{"repository":{"pullRequests":{"totalCount":0}}}}))
                }),
            ),
    )
    .await;
    service.forge = forge;

    let deliveries = Arc::new(StdMutex::new(Vec::<Value>::new()));
    let sent_log = Arc::clone(&deliveries);
    let root = checkout.clone();
    let (host, host_server) = crate::tests::native_fixture(move |request| {
        let planner = json!({"id": "planner", "projectId": crate::tests::HOST_PROJECT, "updatedAt": "2026-12-05T10:00:00Z"});
        let worker = json!({"id": "qa-worker", "projectId": crate::tests::HOST_PROJECT, "status": "completed", "activeRunId": null, "pendingRuntimeRequest": null});
        let snapshot = match request["tag"].as_str() {
            Some("orchestration.subscribeShell") => json!({
                "kind": "snapshot",
                "snapshot": {
                    "projects": [{"id": crate::tests::HOST_PROJECT, "workspaceRoot": root}],
                    "threads": [planner, worker],
                }
            }),
            Some("orchestration.subscribeThread") => {
                let id = request["payload"]["threadId"].as_str().unwrap_or("planner");
                let sent: Vec<Value> = sent_log
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|p| p["threadId"] == id && p["type"] == "message.dispatch")
                    .cloned()
                    .collect();
                let messages: Vec<Value> = sent
                    .iter()
                    .filter_map(|p| {
                        p["messageId"]
                            .as_str()
                            .map(|msg_id| json!({"id": msg_id, "runId": format!("run-{msg_id}")}))
                    })
                    .collect();
                let runs: Vec<Value> = sent
                    .iter()
                    .filter_map(|p| {
                        p["messageId"].as_str().map(|msg_id| {
                            json!({
                                "id": format!("run-{msg_id}"),
                                "userMessageId": msg_id,
                                "status": "running",
                                "startedAt": "2026-12-05T10:00:01Z",
                            })
                        })
                    })
                    .collect();
                json!({
                    "kind": "snapshot",
                    "snapshotSequence": 1,
                    "projection": {
                        "thread": if id == "planner" { planner } else { worker },
                        "runs": runs,
                        "messages": messages,
                    }
                })
            }
            Some("orchestration.dispatchCommand") => {
                let mut payload = request["payload"].clone();
                payload["accepted"] = json!(true);
                sent_log.lock().unwrap().push(payload);
                return json!({"_tag": "Exit", "requestId": request["id"], "exit": {"_tag": "Success", "value": {"sequence": 17}}});
            }
            _ => panic!("unexpected host request: {request}"),
        };
        json!({"_tag": "Chunk", "requestId": request["id"], "values": [snapshot, {"kind": "synchronized"}]})
    })
    .await;
    host.fixture_project_shell(
        &json!({
            "projects": [{"id": crate::tests::HOST_PROJECT, "workspaceRoot": checkout}],
            "threads": []
        }),
        "fixture-acp",
    );
    service.host = host.with_quiet_fixture_processes();
    let service = Arc::new(service);
    let api = router_with_t3_callers(
        Arc::clone(&service),
        [
            planner_controller(PLANNER_KEY, "planner"),
            Controller {
                credential: BOARD_KEY,
                authority: Authority::Operator {
                    actor: "operator".into(),
                },
            },
        ],
        Some(PLANNER_KEY),
    );
    // Enroll and claim the T3 planner thread.
    let enroll = api.clone().oneshot(
        Request::get("/v1/tasks")
            .header("host", LOCAL_HOST)
            .header(
                "authorization",
                format!("Bearer {}", hex::encode(PLANNER_KEY)),
            )
            .header("x-nucleus-t3-caller", "planner")
            .body(Body::empty())
            .unwrap(),
    );
    assert_eq!(enroll.await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        post_as(&api, "/v1/planning/claim", &PLANNER_KEY, &json!({}))
            .await
            .status(),
        StatusCode::OK
    );

    // Seed the delivery lane and the member lanes.
    for key in ["qa", "lane-a", "lane-b"] {
        assert_eq!(
            put_as(
                &api,
                &format!("{PROJECT}/lanes/{key}"),
                &PLANNER_KEY,
                &json!({"version": 0, "title": key, "aim": "Ship", "document": "Fixture lane."}),
            )
            .await
            .status(),
            StatusCode::OK
        );
    }
    let flush_tells = || {
        let service = Arc::clone(&service);
        async move {
            for _ in 0..32 {
                let Some(tell) = service.state.lock().await.store.next_tell().unwrap() else {
                    return;
                };
                service.advance_tell(&tell).await.unwrap();
            }
            panic!("tell queue did not drain within 32 steps");
        }
    };

    // 1. Create an open release milestone with 2 lanes; complete both -> pins origin/main & admits 1 QA task.
    let milestones = format!(
        "/v1/projects/{}/milestones",
        crate::tests::REGISTERED_PROJECT
    );
    assert_eq!(
        post_as(
            &api,
            &milestones,
            &PLANNER_KEY,
            &json!({
                "id": "ms-release",
                "title": "Release QA",
                "scope": "Verify release scope",
                "targetKind": "release",
                "reportLaneKey": "qa",
                "lanes": ["lane-a", "lane-b"],
                "requestId": "create-ms-release"
            }),
        )
        .await
        .status(),
        StatusCode::CREATED
    );
    for lane in ["lane-a", "lane-b"] {
        assert_eq!(
            post_as(
                &api,
                &format!("{PROJECT}/lanes/{lane}/status"),
                &PLANNER_KEY,
                &json!({"status": "done", "note": "Complete"}),
            )
            .await
            .status(),
            StatusCode::OK
        );
    }

    service.reconcile_milestones().await.unwrap();
    // Duplicate reconciliation leaves one task and one planner notice.
    service.reconcile_milestones().await.unwrap();
    flush_tells().await;

    let view =
        json_body(get_as(&api, &format!("{milestones}/ms-release"), &PLANNER_KEY).await).await;
    assert_eq!(view["status"], "qa");
    let qa_task_id = view["qaTaskId"].as_str().unwrap().to_owned();
    let qa_task = service.task(&qa_task_id).await.unwrap();
    let report = qa_task.task.report_task().unwrap();
    assert_eq!(report.planning_base.as_ref(), Some(&head));
    assert_eq!(report.lane.as_deref(), Some("qa"));
    assert_eq!(
        deliveries
            .lock()
            .unwrap()
            .iter()
            .filter(|d| d["threadId"] == "planner")
            .count(),
        1,
        "planner thread received one QA readiness notice"
    );

    // An incomplete or malformed QA record cannot be delivered or accepted.
    let bad_records = [
        (
            format!(
                "```yaml\npinSha: {head}\nverdict: pass\nslices:\n  - selector: engine:nextest\n    runKey: qa-partial-nextest\n    exitCode: 0\nfaults: []\n```\n"
            ),
            vec!["`counts`", "`log`", "`failing`", "engine:nextest"],
        ),
        (
            format!(
                "```yaml\npinSha: {head}\nverdict: pass\nslices:\n  - selector: engine:nextest\n    runKey: qa-typed-nextest\n    exitCode: 0\n    counts: \"1 passed\"\n    log:\n      path: x\n    failing: false\nfaults:\n  - code: 1\n```\n"
            ),
            vec!["`log` must be text", "`faults` must be text"],
        ),
        (
            format!("```yaml\npinSha: {head}\nverdict: pass\nslices: []\nfaults: []\n```\n"),
            vec!["at least one slice"],
        ),
    ];
    for (index, (doc, expected)) in bad_records.iter().enumerate() {
        assert_eq!(
            put_as(
                &api,
                &format!("{PROJECT}/lanes/qa"),
                &PLANNER_KEY,
                &json!({"version": index + 1, "title": "qa", "aim": "Ship", "document": doc}),
            )
            .await
            .status(),
            StatusCode::OK
        );
        let state = service.state.lock().await;
        let artifact = state
            .store
            .lane(crate::tests::REGISTERED_PROJECT, "qa")
            .unwrap()
            .unwrap()
            .artifact();
        let task = state.store.row(&qa_task_id).unwrap().unwrap().task;
        for latest_required in [true, false] {
            let error = state
                .verify_report_artifact(&task, &artifact, latest_required)
                .expect_err("malformed QA evidence must be refused");
            let text = error.to_string();
            for needle in expected {
                assert!(text.contains(needle), "{needle} missing from: {text}");
            }
        }
    }

    // 2. Accept a failing report and retain its linked task.
    let fail_doc = format!(
        "```yaml\npinSha: {head}\nverdict: fail\nslices:\n  - selector: engine:nextest\n    runKey: qa-fail-nextest\n    exitCode: 101\n    counts: \"1 failed\"\n    log: effigy run logs qa-fail-nextest\n    failing: true\nfaults: []\n```\n"
    );
    let _lane_saved = json_body(
        put_as(
            &api,
            &format!("{PROJECT}/lanes/qa"),
            &PLANNER_KEY,
            &json!({"version": 4, "title": "qa", "aim": "Ship", "document": fail_doc}),
        )
        .await,
    )
    .await;
    // Use stored lane artifact digest cleanly.
    let artifact = service
        .state
        .lock()
        .await
        .store
        .lane(crate::tests::REGISTERED_PROJECT, "qa")
        .unwrap()
        .unwrap()
        .artifact();
    {
        let mut state = service.state.lock().await;
        let row = state.store.row(&qa_task_id).unwrap().unwrap();
        let mut task = row.task.clone();
        let mut obs = Observation {
            host: Observed::Unknown,
            forge: Observed::Known(nucleus_core::Forge::Absent),
            workspace: Observed::Known(Workspace::Clean(head.clone())),
        };
        task.reconcile(&obs);
        let cred = task
            .reserve_grouped_launch(
                &obs,
                LaunchInputs {
                    scratch: None,
                    thread: "qa-worker".into(),
                    started_at: 10,
                    input: "qa".into(),
                },
                &[5; 32],
                None,
                "grp".into(),
            )
            .unwrap();
        let inst = task.run().unwrap().launch().instance.clone();
        task.record_send(&inst, 11).unwrap();
        task.record_report(
            &inst,
            cred.as_bytes(),
            Report::ReportReady(ReportDelivery {
                artifact: Some(artifact.clone()),
                headline: None,
                summary: "Nextest slice failed".into(),
                head: Some(head.clone()),
            }),
        )
        .unwrap();
        obs.host = Observed::Known(nucleus_core::Host::Current {
            instance: inst,
            state: RunState::Ended,
        });
        task.reconcile(&obs);
        let version =
            crate::tests::save_row(&mut state.store, &row, &task, &crate::event("reported"))
                .unwrap();
        drop(state);

        service.reconcile_milestones().await.unwrap();
        let row = service.task(&qa_task_id).await.unwrap();
        assert_eq!(row.version, version);
        let mut task = row.task.clone();
        task.command(
            nucleus_core::Command::Complete {
                version,
                artifact,
                reason: "Accept failing QA evidence".into(),
            },
            &Authority::Planner {
                actor: "planner".into(),
            },
            &obs,
        )
        .unwrap();
        let mut state = service.state.lock().await;
        crate::tests::save_row(&mut state.store, &row, &task, &crate::event("completed")).unwrap();
    }
    service.reconcile_milestones().await.unwrap();
    flush_tells().await;

    let failed =
        json_body(get_as(&api, &format!("{milestones}/ms-release"), &PLANNER_KEY).await).await;
    assert_eq!(failed["status"], "open");
    assert_eq!(failed["qaTaskId"], qa_task_id);
    service.reconcile_milestones().await.unwrap();
    let still_open =
        json_body(get_as(&api, &format!("{milestones}/ms-release"), &PLANNER_KEY).await).await;
    assert_eq!(still_open, failed);
    assert!(deliveries.lock().unwrap().iter().any(|delivery| {
        delivery["threadId"] == "planner"
            && delivery["text"]
                .as_str()
                .is_some_and(|text| text.contains("Milestone QA failed"))
    }));

    // 3. Reopen and complete a member to qualify the release again.
    for status in ["open", "done"] {
        assert_eq!(
            post_as(
                &api,
                &format!("{PROJECT}/lanes/lane-a/status"),
                &PLANNER_KEY,
                &json!({"status": status, "note": "Repair completed"})
            )
            .await
            .status(),
            StatusCode::OK
        );
    }
    service.reconcile_milestones().await.unwrap();
    let qa2 =
        json_body(get_as(&api, &format!("{milestones}/ms-release"), &PLANNER_KEY).await).await;
    let qa2_id = qa2["qaTaskId"].as_str().unwrap().to_owned();
    assert_ne!(qa2_id, qa_task_id);
    let pass_doc = format!(
        "```yaml\npinSha: {head}\nverdict: pass\nslices:\n  - selector: engine:nextest\n    runKey: qa-pass-nextest\n    exitCode: 0\n    counts: \"10 passed\"\n    log: effigy run logs qa-pass-nextest\n    failing: false\nfaults: []\n```\n"
    );
    assert_eq!(
        put_as(
            &api,
            &format!("{PROJECT}/lanes/qa"),
            &PLANNER_KEY,
            &json!({"version": 5, "title": "qa", "aim": "Ship", "document": pass_doc}),
        )
        .await
        .status(),
        StatusCode::OK
    );
    let pass_artifact = service
        .state
        .lock()
        .await
        .store
        .lane(crate::tests::REGISTERED_PROJECT, "qa")
        .unwrap()
        .unwrap()
        .artifact();
    {
        let mut state = service.state.lock().await;
        let row = state.store.row(&qa2_id).unwrap().unwrap();
        let mut task = row.task.clone();
        let mut obs = Observation {
            host: Observed::Unknown,
            forge: Observed::Known(nucleus_core::Forge::Absent),
            workspace: Observed::Known(Workspace::Clean(head.clone())),
        };
        task.reconcile(&obs);
        let cred = task
            .reserve_grouped_launch(
                &obs,
                LaunchInputs {
                    scratch: None,
                    thread: "qa-worker".into(),
                    started_at: 20,
                    input: "qa2".into(),
                },
                &[6; 32],
                None,
                "grp".into(),
            )
            .unwrap();
        let inst = task.run().unwrap().launch().instance.clone();
        task.record_send(&inst, 21).unwrap();
        task.record_report(
            &inst,
            cred.as_bytes(),
            Report::ReportReady(ReportDelivery {
                artifact: Some(pass_artifact.clone()),
                headline: None,
                summary: "All green".into(),
                head: Some(head.clone()),
            }),
        )
        .unwrap();
        obs.host = Observed::Known(nucleus_core::Host::Current {
            instance: inst,
            state: RunState::Ended,
        });
        task.reconcile(&obs);
        let version =
            crate::tests::save_row(&mut state.store, &row, &task, &crate::event("reported"))
                .unwrap();
        let row2 = state.store.row(&qa2_id).unwrap().unwrap();
        task.command(
            nucleus_core::Command::Complete {
                version,
                artifact: pass_artifact,
                reason: "Accept green QA".into(),
            },
            &Authority::Planner {
                actor: "planner".into(),
            },
            &obs,
        )
        .unwrap();
        crate::tests::save_row(&mut state.store, &row2, &task, &crate::event("completed")).unwrap();
    }
    service.reconcile_milestones().await.unwrap();
    flush_tells().await;

    // Release readiness notifies the planner and creates no Inbox decision.
    assert_eq!(
        json_body(
            get_as(
                &api,
                &format!("{PROJECT}/decisions?pending=true"),
                &BOARD_KEY
            )
            .await
        )
        .await,
        json!([])
    );
    let ready =
        json_body(get_as(&api, &format!("{milestones}/ms-release"), &PLANNER_KEY).await).await;
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["qaTaskId"], qa2_id);
    let rr_rev = ready["revision"].as_i64().unwrap();
    assert!(
        deliveries
            .lock()
            .unwrap()
            .iter()
            .any(|d| d["threadId"] == "planner"
                && d["text"].as_str().is_some_and(
                    |m| m.contains("Milestone QA passed") && m.contains("milestone.close")
                )),
        "planner thread received the passed release verdict"
    );

    // Omitting `outcome` on a `release` close refuses rather than granting release_approved.
    let missing_outcome = post_as(
        &api,
        &format!("{milestones}/ms-release/close"),
        &PLANNER_KEY,
        &json!({
            "revision": rr_rev,
            "reason": "Hold until follow-up"
        }),
    )
    .await;
    assert_eq!(missing_outcome.status(), StatusCode::BAD_REQUEST);
    let still_ready =
        json_body(get_as(&api, &format!("{milestones}/ms-release"), &PLANNER_KEY).await).await;
    assert_eq!(still_ready["status"], "ready");

    // Record release approval and notify the planner of settlement.
    let closed = post_as(
        &api,
        &format!("{milestones}/ms-release/close"),
        &PLANNER_KEY,
        &json!({
            "revision": rr_rev,
            "outcome": "release_approved",
            "reason": "Operator approved release in planner thread",
            "relayed": "Go ahead and ship"
        }),
    )
    .await;
    assert_eq!(closed.status(), StatusCode::OK);
    let closed_body = json_body(closed).await;
    assert_eq!(closed_body["status"], "settled");
    assert_eq!(closed_body["outcome"], "release_approved");
    flush_tells().await;
    assert!(
        deliveries
            .lock()
            .unwrap()
            .iter()
            .any(|d| d["threadId"] == "planner"
                && d["text"]
                    .as_str()
                    .is_some_and(|m| m.contains("release_approved"))),
        "planner thread received the release settlement"
    );

    // 4. milestone_qa green QA path settles automatically without milestone.close.
    assert_eq!(
        post_as(
            &api,
            &milestones,
            &PLANNER_KEY,
            &json!({
                "id": "ms-qa-pass",
                "title": "Direct QA Pass",
                "scope": "Verify direct milestone_qa pass settlement",
                "targetKind": "milestone_qa",
                "reportLaneKey": "qa",
                "lanes": ["lane-a"],
                "requestId": "create-ms-qa-pass"
            }),
        )
        .await
        .status(),
        StatusCode::CREATED
    );
    let pass_act =
        json_body(get_as(&api, &format!("{milestones}/ms-qa-pass"), &PLANNER_KEY).await).await;
    assert_eq!(pass_act["status"], "qa");
    service.reconcile_milestones().await.unwrap();
    let qa_pass_view =
        json_body(get_as(&api, &format!("{milestones}/ms-qa-pass"), &PLANNER_KEY).await).await;
    let qa3_id = qa_pass_view["qaTaskId"].as_str().unwrap().to_owned();
    let pass_artifact3 = service
        .state
        .lock()
        .await
        .store
        .lane(crate::tests::REGISTERED_PROJECT, "qa")
        .unwrap()
        .unwrap()
        .artifact();
    {
        let mut state = service.state.lock().await;
        let row = state.store.row(&qa3_id).unwrap().unwrap();
        let mut task = row.task.clone();
        let mut obs = Observation {
            host: Observed::Unknown,
            forge: Observed::Known(nucleus_core::Forge::Absent),
            workspace: Observed::Known(Workspace::Clean(head.clone())),
        };
        task.reconcile(&obs);
        let cred = task
            .reserve_grouped_launch(
                &obs,
                LaunchInputs {
                    scratch: None,
                    thread: "qa-worker".into(),
                    started_at: 30,
                    input: "qa3".into(),
                },
                &[7; 32],
                None,
                "grp".into(),
            )
            .unwrap();
        let inst = task.run().unwrap().launch().instance.clone();
        task.record_send(&inst, 31).unwrap();
        task.record_report(
            &inst,
            cred.as_bytes(),
            Report::ReportReady(ReportDelivery {
                artifact: Some(pass_artifact3.clone()),
                headline: None,
                summary: "All green".into(),
                head: Some(head.clone()),
            }),
        )
        .unwrap();
        obs.host = Observed::Known(nucleus_core::Host::Current {
            instance: inst,
            state: RunState::Ended,
        });
        task.reconcile(&obs);
        let version =
            crate::tests::save_row(&mut state.store, &row, &task, &crate::event("reported"))
                .unwrap();
        let row3 = state.store.row(&qa3_id).unwrap().unwrap();
        task.command(
            nucleus_core::Command::Complete {
                version,
                artifact: pass_artifact3,
                reason: "Accept green milestone QA".into(),
            },
            &Authority::Planner {
                actor: "planner".into(),
            },
            &obs,
        )
        .unwrap();
        crate::tests::save_row(&mut state.store, &row3, &task, &crate::event("completed")).unwrap();
    }
    service.reconcile_milestones().await.unwrap();
    flush_tells().await;
    let qa_settled =
        json_body(get_as(&api, &format!("{milestones}/ms-qa-pass"), &PLANNER_KEY).await).await;
    assert_eq!(qa_settled["status"], "settled");
    assert_eq!(qa_settled["outcome"], "passed");
    assert_eq!(qa_settled["qaTaskId"], qa3_id);
    assert_eq!(qa_settled["members"][0]["endedReason"], "settled");
    drop(home);
    forge_server.abort();
    host_server.abort();
}

async fn large_json_body(response: Response, limit: usize) -> Value {
    let body = axum::body::to_bytes(response.into_body(), limit)
        .await
        .expect("large response bytes");
    serde_json::from_slice(&body).expect("large response JSON")
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies paired item-cards, single-item reads, full-item paths, guards and store invariants end to end"
)]
async fn paired_item_cards_bound_previews_cover_closed_and_keep_single_and_controller_reads() {
    let (home, service, _planner_host) =
        enrolled_fixture(GitHub::new("fixture").expect("client")).await;
    let service = Arc::new(service);
    let assets = home.path().join("board");
    std::fs::create_dir(&assets).expect("assets directory");
    std::fs::write(assets.join("index.html"), "").expect("board HTML");
    std::fs::write(assets.join("app.js"), "").expect("board JavaScript");
    let api = router_with_board(
        Arc::clone(&service),
        [
            Controller {
                credential: BOARD_KEY,
                authority: Authority::Operator {
                    actor: "operator".into(),
                },
            },
            planner_controller(PLANNER_KEY, "planner"),
        ],
        &assets,
    )
    .expect("paired board router");
    let cookie = pair_board(&api, &BOARD_KEY).await;
    let cookie = Some(cookie.as_str());
    let items = format!("{PROJECT}/items");

    // 1. Open lead with a large body (>512 KiB) and YAML complexity.
    let prefix = "---\nqueue:\n  complexity: high\n---\n";
    let large_body = format!("{prefix}{}", "a".repeat(512 * 1024));
    let open_lead = large_json_body(
        post_as(
            &api,
            &items,
            &PLANNER_KEY,
            &json!({"kind":"lead","title":"Large lead","body":large_body,"lanes":["delivery"]}),
        )
        .await,
        1024 * 1024,
    )
    .await;
    let open_id = open_lead["id"].as_str().expect("open lead id").to_owned();

    // 2. Parked papercut with non-BMP emoji spanning the 280 UTF-16 unit boundary.
    let emoji_body = "🦀".repeat(300);
    let parked_item = json_body(
        post_as(
            &api,
            &items,
            &PLANNER_KEY,
            &json!({"kind":"papercut","title":"Emoji cut","body":emoji_body}),
        )
        .await,
    )
    .await;
    let parked_id = parked_item["id"].as_str().expect("parked id").to_owned();
    assert_eq!(
        post_as(
            &api,
            &format!("{items}/{parked_id}/park"),
            &PLANNER_KEY,
            &json!({"reason":"Waiting","revisitAt":"2026-12-31"}),
        )
        .await
        .status(),
        StatusCode::OK
    );

    // 3. Promoted lead (Closed candidate) and 4. Dropped papercut (Closed).
    let promoted_item = json_body(
        post_as(
            &api,
            &items,
            &PLANNER_KEY,
            &json!({"kind":"lead","title":"Promoted lead","body":"---\nqueue:\n  complexity: low\n---\nShip it."}),
        )
        .await,
    )
    .await;
    let promoted_id = promoted_item["id"]
        .as_str()
        .expect("promoted id")
        .to_owned();
    let promoted_task = json_body(
        post_as(
            &api,
            &format!("{items}/{promoted_id}/promote"),
            &PLANNER_KEY,
            &json!({"complexity":"low"}),
        )
        .await,
    )
    .await;
    let promoted_task_id = promoted_task["identity"]["id"]
        .as_str()
        .expect("task id")
        .to_owned();

    let dropped_item = json_body(
        post_as(
            &api,
            &items,
            &PLANNER_KEY,
            &json!({"kind":"papercut","title":"Dropped cut","body":"Done already."}),
        )
        .await,
    )
    .await;
    let dropped_id = dropped_item["id"].as_str().expect("dropped id").to_owned();
    assert_eq!(
        post_as(
            &api,
            &format!("{items}/{dropped_id}/drop"),
            &PLANNER_KEY,
            &json!({"disposition":"completed","reason":"Fixed"}),
        )
        .await
        .status(),
        StatusCode::OK
    );

    // Unauthenticated paired reads are rejected by the guard.
    assert_eq!(
        browser_request(
            &api,
            Method::GET,
            "/api/engine/planning/fixture-product/item-cards",
            None,
            None,
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        browser_request(
            &api,
            Method::GET,
            "/api/engine/planning/missing-project/item-cards",
            cookie,
            None,
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );

    // Paired card list omits bodies, bounds previews, and covers Closed items.
    let cards_response = browser_request(
        &api,
        Method::GET,
        "/api/engine/planning/fixture-product/item-cards",
        cookie,
        None,
    )
    .await;
    assert_eq!(cards_response.status(), StatusCode::OK);
    let raw_bytes = axum::body::to_bytes(cards_response.into_body(), 64 * 1024)
        .await
        .expect("card response stays small without 512 KiB bodies");
    assert!(raw_bytes.len() < 16 * 1024, "got {} bytes", raw_bytes.len());
    let cards: Value = serde_json::from_slice(&raw_bytes).expect("valid card JSON");
    let card_list = cards.as_array().expect("cards array");
    assert_eq!(card_list.len(), 4);
    for card in card_list {
        assert!(card.get("body").is_none(), "card must omit body: {card}");
    }
    let find_card = |id: &str| {
        card_list
            .iter()
            .find(|card| card["id"] == id)
            .expect("card present")
    };

    let open_card = find_card(&open_id);
    assert_eq!(open_card["kind"], "lead");
    assert_eq!(open_card["state"], "open");
    assert_eq!(open_card["lanes"], json!(["delivery"]));
    let open_preview = open_card["preview"].as_str().expect("open preview");
    assert!(open_preview.starts_with(prefix));
    assert_eq!(open_preview.encode_utf16().count(), 280);
    assert!(open_card["version"].as_i64().is_some());
    assert!(open_card["createdAtMs"].is_i64());
    assert!(open_card["updatedAtMs"].is_i64());

    let parked_card = find_card(&parked_id);
    assert_eq!(parked_card["state"], "parked");
    assert_eq!(parked_card["reason"], "Waiting");
    assert_eq!(parked_card["revisitAt"], "2026-12-31");
    let parked_preview = parked_card["preview"].as_str().expect("parked preview");
    assert_eq!(parked_preview, "🦀".repeat(140));
    assert_eq!(parked_preview.encode_utf16().count(), 280);

    let promoted_card = find_card(&promoted_id);
    assert_eq!(promoted_card["state"], "promoted");
    assert_eq!(promoted_card["taskId"], promoted_task_id);

    let dropped_card = find_card(&dropped_id);
    assert_eq!(dropped_card["state"], "dropped");
    assert_eq!(dropped_card["disposition"], "completed");
    assert_eq!(dropped_card["reason"], "Fixed");

    // Paired single-item read returns full body, complexity and timestamps.
    let detail_response = browser_request(
        &api,
        Method::GET,
        &format!("/api/engine/planning/fixture-product/items/{open_id}"),
        cookie,
        None,
    )
    .await;
    assert_eq!(detail_response.status(), StatusCode::OK);
    let detail = large_json_body(detail_response, 1024 * 1024).await;
    assert_eq!(detail["id"], open_id);
    assert_eq!(detail["body"], large_body);
    assert_eq!(detail["complexity"], "high");
    assert_eq!(detail["authorLabel"], "Agent thread");
    assert_eq!(detail["version"], open_card["version"]);

    assert_eq!(
        browser_request(
            &api,
            Method::GET,
            "/api/engine/planning/fixture-product/items/missing",
            cookie,
            None,
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );

    // Controller single-item and list paths keep returning full items.
    let controller_single = get_as(&api, &format!("{items}/{open_id}"), &PLANNER_KEY).await;
    assert_eq!(controller_single.status(), StatusCode::OK);
    let controller_single = large_json_body(controller_single, 1024 * 1024).await;
    assert_eq!(controller_single["body"], large_body);
    assert!(controller_single.get("complexity").is_none());
    assert_eq!(
        get_as(&api, &format!("{items}/missing"), &PLANNER_KEY)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );

    let controller_list =
        large_json_body(get_as(&api, &items, &PLANNER_KEY).await, 1024 * 1024).await;
    assert_eq!(
        controller_list
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == open_id)
            .unwrap()["body"],
        large_body
    );
    let paired_full_list = large_json_body(
        browser_request(
            &api,
            Method::GET,
            "/api/engine/planning/fixture-product/items",
            cookie,
            None,
        )
        .await,
        1024 * 1024,
    )
    .await;
    let paired_open = paired_full_list
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == open_id)
        .unwrap();
    assert_eq!(paired_open["body"], large_body);
    assert_eq!(paired_open["complexity"], "high");

    // Store single-item read and malformed-snapshot failure check.
    {
        let state = service.state.lock().await;
        assert!(
            state
                .store
                .item_with_times("fixture-product", "missing")
                .expect("missing lookup")
                .is_none()
        );
        assert_eq!(
            state
                .store
                .item_with_times("fixture-product", &open_id)
                .expect("present lookup")
                .expect("item")
                .item
                .content
                .body,
            large_body
        );
    }
    let db = rusqlite::Connection::open(service.storage.database().path().join("engine.sqlite"))
        .expect("sqlite");
    db.execute(
        "UPDATE planning_items SET snapshot = json_remove(snapshot, '$.body') WHERE id = ?1",
        [&dropped_id],
    )
    .expect("remove body from stored row");
    let cards_without_body = browser_request(
        &api,
        Method::GET,
        "/api/engine/planning/fixture-product/item-cards",
        cookie,
        None,
    )
    .await;
    assert_eq!(cards_without_body.status(), StatusCode::OK);
    let cards_without_body = large_json_body(cards_without_body, 1024 * 1024).await;
    let bodyless_card = cards_without_body
        .as_array()
        .expect("cards array")
        .iter()
        .find(|card| card["id"] == dropped_id)
        .expect("body-less item card present");
    assert_eq!(bodyless_card["preview"], "");
}
