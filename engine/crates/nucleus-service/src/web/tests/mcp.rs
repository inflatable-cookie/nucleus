use std::collections::BTreeSet;

use axum::http::header::{ALLOW, CONTENT_TYPE};
use nucleus_core::{Answer, Hold, HoldBy, Question};

use super::*;

const SAMPLE_BRIEF: &str = "\
---
queue:
  complexity: medium
  weight: normal
  lanes:
    - mcp-server
---

# Sample MCP task

Implement something cleanly without local filesystem access.
";

const AMENDED_BRIEF: &str = "\
---
queue:
  complexity: high
  weight: normal
  lanes:
    - mcp-server
---

# Sample MCP task (amended)

Updated scope from external MCP client.
";

async fn create_mcp_token(api: &Router, name: &str) -> (String, String) {
    let response = post_as(
        api,
        "/v1/settings/mcp-tokens",
        &BOARD_KEY,
        &json!({ "name": name }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let created = json_body(response).await;
    (
        created["id"].as_str().unwrap().to_owned(),
        created["token"].as_str().unwrap().to_owned(),
    )
}

async fn post_mcp(api: &Router, token: Option<&str>, body: &Value) -> Response {
    let mut builder = Request::post("/mcp")
        .header(HOST, LOCAL_HOST)
        .header(CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    api.clone()
        .oneshot(builder.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
}

async fn call_tool(api: &Router, token: &str, name: &str, arguments: Value) -> Value {
    let response = post_mcp(
        api,
        Some(token),
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments
            }
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let envelope = json_body(response).await;
    assert!(
        envelope.get("error").is_none(),
        "unexpected JSON-RPC error calling {name}: {envelope}"
    );
    envelope["result"].clone()
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end HTTP MCP protocol, auth, and boundary test"
)]
async fn mcp_protocol_handshake_catalog_auth_and_http_boundary() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let (token_id, token) = create_mcp_token(&api, "gemini-desktop").await;

    // Missing, malformed, and unknown tokens must be rejected with 401.
    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
    assert_eq!(
        post_mcp(&api, None, &ping).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post_mcp(&api, Some("not-a-token"), &ping).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post_mcp(&api, Some(&format!("nmcp_{}", "0".repeat(64))), &ping)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Non-loopback Host or mismatched Origin must be rejected at the HTTP boundary.
    let bad_host = api
        .clone()
        .oneshot(
            Request::post("/mcp")
                .header(HOST, "evil.example:9")
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(ping.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);

    let bad_origin = api
        .clone()
        .oneshot(
            Request::post("/mcp")
                .header(HOST, LOCAL_HOST)
                .header(ORIGIN, "https://evil.example")
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(ping.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

    // Streamable HTTP GET (405 Method Not Allowed) and DELETE (204 No Content).
    let get_unauth = api
        .clone()
        .oneshot(
            Request::get("/mcp")
                .header(HOST, LOCAL_HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_unauth.status(), StatusCode::UNAUTHORIZED);

    let get_auth = api
        .clone()
        .oneshot(
            Request::get("/mcp")
                .header(HOST, LOCAL_HOST)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_auth.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        get_auth.headers().get(ALLOW).and_then(|v| v.to_str().ok()),
        Some("POST, DELETE")
    );

    let delete_auth = api
        .clone()
        .oneshot(
            Request::delete("/mcp")
                .header(HOST, LOCAL_HOST)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(delete_auth.status(), StatusCode::NO_CONTENT);

    // initialize -> notifications/initialized -> ping -> tools/list
    let init_resp = post_mcp(
        &api,
        Some(&token),
        &json!({
            "jsonrpc": "2.0",
            "id": "init-1",
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "clientInfo": { "name": "gemini-desktop", "version": "1.0.0" },
                "capabilities": {}
            }
        }),
    )
    .await;
    assert_eq!(init_resp.status(), StatusCode::OK);
    let init = json_body(init_resp).await;
    assert_eq!(init["id"], "init-1");
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "nucleus");

    let notif_resp = post_mcp(
        &api,
        Some(&token),
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    )
    .await;
    assert_eq!(notif_resp.status(), StatusCode::ACCEPTED);

    let ping_resp = post_mcp(&api, Some(&token), &ping).await;
    assert_eq!(ping_resp.status(), StatusCode::OK);
    let ping_body = json_body(ping_resp).await;
    assert_eq!(ping_body["result"], json!({}));

    let list_resp = post_mcp(
        &api,
        Some(&token),
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_body = json_body(list_resp).await;
    let listed_names: BTreeSet<&str> = list_body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();

    let expected: BTreeSet<&str> = [
        "projects_list",
        "plan_get",
        "items_list",
        "decisions_list",
        "tasks_list",
        "task_get",
        "task_next",
        "task_history",
        "attention_list",
        "lane_runway_get",
        "lane_runway_set",
        "lane_phase_done",
        "lane_pause",
        "milestone_list",
        "milestone_get",
        "milestone_add",
        "milestone_lanes",
        "milestone_close",
        "milestone_cancel",
        "plan_set",
        "lane_put",
        "lane_status",
        "item_add",
        "item_edit",
        "item_park",
        "item_drop",
        "item_reopen",
        "item_promote",
        "decision_add",
        "task_add",
        "task_move",
        "task_answer",
        "task_amend",
        "task_hold",
        "task_release",
        "task_cancel",
        "task_promote",
        "task_demote",
        "task_recheck",
        "task_done",
        "task_set_dependencies",
    ]
    .into_iter()
    .collect();
    assert_eq!(listed_names, expected);

    // Ensure no forbidden settings/operator tool names exist.
    for forbidden in [
        "lane_resume",
        "settings_put",
        "dispatch_set",
        "profiles_set",
        "hosts_set",
        "storage_set",
        "project_archive",
        "project_restore",
        "project_remove",
        "board_revoke",
        "decision_answer",
        "inbox_answer",
        "mcp_token_create",
        "mcp_token_revoke",
    ] {
        assert!(
            !listed_names.contains(forbidden),
            "must not expose {forbidden}"
        );
    }

    // Revoking the token must immediately produce HTTP 401.
    let revoke_path = format!("/v1/settings/mcp-tokens/{token_id}/revoke");
    assert_eq!(
        post_json(&api, &revoke_path, &BOARD_KEY, &json!({})).await,
        StatusCode::OK
    );
    assert_eq!(
        post_mcp(&api, Some(&token), &ping).await.status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise quiet-role attention through board and MCP projections"
)]
async fn a_quiet_role_flows_through_project_attention_and_clears_on_progress() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let old = crate::now_ms() - 7_200_000;
    let (mut quiet_task, _, _) =
        crate::tests::reservation_at("quiet-role", Entry::Brief, &service.fixture().start, old);
    let quiet_instance = quiet_task.run().unwrap().launch().instance.clone();
    quiet_task.record_send(&quiet_instance, old).unwrap();
    seed_task(&service, &quiet_task).await;

    let (mut recent_task, _, _) =
        crate::tests::reservation_at("recent-role", Entry::Brief, &service.fixture().start, old);
    let recent_instance = recent_task.run().unwrap().launch().instance.clone();
    recent_task.record_send(&recent_instance, old).unwrap();
    seed_task(&service, &recent_task).await;

    let quiet_row = service.task("quiet-role").await.unwrap();
    let recent_row = service.task("recent-role").await.unwrap();
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let (_, token) = create_mcp_token(&api, "quiet-role-regression").await;
    let running = |instance: String| {
        Observed::Known(Host::Current {
            instance,
            state: RunState::Running,
        })
    };
    let quiet_observation = running(quiet_instance.clone());
    let recent_observation = running(recent_instance.clone());

    service
        .observe_role_state(&quiet_row, &quiet_observation)
        .await
        .unwrap();
    service
        .observe_role_progress(
            &quiet_row,
            quiet_task.run().unwrap(),
            &quiet_observation,
            Some(old),
        )
        .await
        .unwrap();
    service
        .observe_role_state(&recent_row, &recent_observation)
        .await
        .unwrap();
    service
        .observe_role_progress(
            &recent_row,
            recent_task.run().unwrap(),
            &recent_observation,
            Some(crate::now_ms()),
        )
        .await
        .unwrap();

    let list = json_body(get_as(&api, "/v1/tasks", &BOARD_KEY).await).await;
    let task_rows = list.as_array().unwrap();
    let attention_count = task_rows
        .iter()
        .filter(|task| task["attention"] == "attention")
        .count();
    assert_eq!(attention_count, 1, "only the quiet role needs attention");
    assert_eq!(
        task_rows
            .iter()
            .find(|task| task["identity"]["id"] == "quiet-role")
            .unwrap()["attention"],
        "attention",
        "the task feed marks a quiet role for Needs you"
    );

    let attention = call_tool(
        &api,
        &token,
        "attention_list",
        json!({ "project": crate::tests::REGISTERED_PROJECT }),
    )
    .await;
    assert_eq!(attention["isError"], false);
    let attention_tasks = attention["structuredContent"]["tasks"].as_array().unwrap();
    assert!(
        attention_tasks
            .iter()
            .any(|task| task["identity"]["id"] == "quiet-role"),
        "quiet role should appear in attention_list: {attention}"
    );
    assert!(
        attention_tasks
            .iter()
            .all(|task| task["identity"]["id"] != "recent-role"),
        "a role with recent progress should not appear in attention_list: {attention}"
    );

    service
        .observe_role_progress(
            &quiet_row,
            quiet_task.run().unwrap(),
            &quiet_observation,
            Some(crate::now_ms()),
        )
        .await
        .unwrap();
    let resumed_list = json_body(get_as(&api, "/v1/tasks", &BOARD_KEY).await).await;
    let resumed_rows = resumed_list.as_array().unwrap();
    assert!(
        resumed_rows
            .iter()
            .all(|task| task["attention"] != "attention"),
        "fresh role progress clears project attention"
    );
    let resumed_attention = call_tool(
        &api,
        &token,
        "attention_list",
        json!({ "project": crate::tests::REGISTERED_PROJECT }),
    )
    .await;
    let resumed_tasks = resumed_attention["structuredContent"]["tasks"]
        .as_array()
        .unwrap();
    assert!(
        resumed_tasks
            .iter()
            .all(|task| task["identity"]["id"] != "quiet-role"),
        "a resumed role should leave attention_list: {resumed_attention}"
    );
}

#[tokio::test]
async fn mcp_runway_commands_share_admission_and_gate_rules() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let api = router(
        Arc::new(service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let (token_id, token) = create_mcp_token(&api, "runway-client").await;
    let actor = format!("mcp-client:{token_id}:runway-client");
    let project = "fixture-product";
    let lane = json!({"project":project, "lane":"delivery"});
    let put = call_tool(&api, &token, "lane_put", json!({
        "project":project, "key":"delivery", "version":0, "title":"Delivery", "aim":"Ship", "document":"Fixture lane.",
        "runway":[{"type":"phase","title":"Build","intent":"Ship a slice"}]
    })).await;
    assert_eq!(put["isError"], false, "{put}");
    let ready = call_tool(&api, &token, "lane_runway_get", lane.clone()).await;
    assert_eq!(ready["structuredContent"]["state"], "ready");
    let retired = call_tool(
        &api,
        &token,
        "lane_runway_set",
        json!({
            "project": project, "lane": "delivery",
            "runway": [{"type":"gate","kind":"wait","title":"Peer work"}]
        }),
    )
    .await;
    assert_eq!(retired["isError"], true, "{retired}");
    assert!(
        retired["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("queue.dependsOn")
    );
    let revision = call_tool(&api, &token, "lane_runway_set", json!({
        "project":project, "lane":"delivery",
        "runway":[
            {"id": ready["structuredContent"]["items"][0]["id"], "type":"phase", "title":"Build", "intent":"Ship a slice"},
            {"type":"gate", "kind":"decision", "title":"Choose the next slice"}
        ]
    })).await;
    assert_eq!(revision["structuredContent"]["history"][1]["actor"], actor);
    let task = json!({"project":project, "lane":"delivery", "brief":SAMPLE_BRIEF});
    let admitted = call_tool(&api, &token, "task_add", task.clone()).await;
    assert_eq!(admitted["isError"], false, "{admitted}");
    let advanced = call_tool(&api, &token, "lane_phase_done", lane.clone()).await;
    assert_eq!(advanced["structuredContent"]["state"], "waiting_at_gate");
    let skipped = call_tool(
        &api,
        &token,
        "lane_runway_set",
        json!({
            "project": project, "lane": "delivery", "runway": []
        }),
    )
    .await;
    assert_eq!(skipped["isError"], true, "{skipped}");
    let refused = call_tool(&api, &token, "task_add", task).await;
    assert_eq!(refused["isError"], true, "{refused}");
    assert!(
        refused["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Choose the next slice")
    );
    let paused = call_tool(&api, &token, "lane_pause", lane).await;
    assert_eq!(paused["structuredContent"]["state"], "paused");
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end HTTP MCP planning and task lifecycle test"
)]
async fn mcp_end_to_end_planning_and_task_lifecycle_without_filesystem_access() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let (token_id, token) = create_mcp_token(&api, "gemini-desktop").await;
    let expected_actor = format!("mcp-client:{token_id}:gemini-desktop");

    // 1. Discover projects without filesystem paths.
    let projects = call_tool(&api, &token, "projects_list", json!({})).await;
    assert_eq!(projects["isError"], false);
    let project_list = projects["structuredContent"]["projects"]
        .as_array()
        .unwrap();
    assert_eq!(project_list.len(), 1);
    let project_key = project_list[0]["key"].as_str().unwrap().to_owned();
    assert!(project_list[0]["repositories"][0].get("path").is_none());
    let repo_origin = project_list[0]["repositories"][0]["origin"]
        .as_str()
        .unwrap()
        .to_owned();

    // 2. Plan & lane writes + reads.
    let initial_plan = call_tool(&api, &token, "plan_get", json!({ "project": project_key })).await;
    assert_eq!(initial_plan["isError"], false);
    assert_eq!(initial_plan["structuredContent"]["version"], 0);

    let lane = call_tool(
        &api,
        &token,
        "lane_put",
        json!({
            "project": project_key,
            "key": "mcp-server",
            "version": 0,
            "title": "External MCP Server",
            "aim": "Expose planning and task control over MCP.",
            "document": "# External MCP Server\n\nLoopback Streamable HTTP first."
        }),
    )
    .await;
    assert_eq!(lane["isError"], false);
    assert_eq!(lane["structuredContent"]["version"], 1);

    let updated_plan = call_tool(
        &api,
        &token,
        "plan_set",
        json!({
            "project": project_key,
            "version": 0,
            "lanes": [{
                "key": "mcp-server",
                "horizon": "now",
                "doneWhen": "Gemini desktop can manage tasks end to end.",
                "statusNote": "In progress"
            }]
        }),
    )
    .await;
    assert_eq!(updated_plan["isError"], false);
    assert_eq!(updated_plan["structuredContent"]["version"], 1);

    // 3. Item add -> items_list -> item_edit -> item_park -> item_reopen.
    let added_item = call_tool(
        &api,
        &token,
        "item_add",
        json!({
            "project": project_key,
            "kind": "lead",
            "title": "Add stdio transport",
            "body": "Follow-up stdio transport for local CLI agents.",
            "lanes": ["mcp-server"]
        }),
    )
    .await;
    assert_eq!(added_item["isError"], false);
    assert_eq!(added_item["structuredContent"]["author"], expected_actor);
    assert_eq!(
        added_item["structuredContent"]["authorLabel"],
        "MCP: gemini-desktop"
    );
    let item_id = added_item["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let edited = call_tool(
        &api,
        &token,
        "item_edit",
        json!({"project": project_key, "id": item_id, "title": "Edited", "body": "Updated"}),
    )
    .await;
    assert_eq!(edited["structuredContent"]["lanes"], json!(["mcp-server"]));
    let detached = call_tool(
        &api, &token, "item_edit",
        json!({"project": project_key, "id": item_id, "title": "Edited", "body": "Updated", "lanes": []}),
    ).await;
    assert_eq!(detached["structuredContent"]["lanes"], json!([]));

    let parked = call_tool(
        &api,
        &token,
        "item_park",
        json!({
            "project": project_key,
            "id": item_id,
            "reason": "Waiting on HTTP transport first"
        }),
    )
    .await;
    assert_eq!(parked["isError"], false);
    assert_eq!(parked["structuredContent"]["state"], "parked");

    let reopened = call_tool(
        &api,
        &token,
        "item_reopen",
        json!({
            "project": project_key,
            "id": item_id,
            "note": "Ready to resume"
        }),
    )
    .await;
    assert_eq!(reopened["isError"], false);
    assert_eq!(reopened["structuredContent"]["state"], "open");

    // 4. Admit task directly without T3 thread or filesystem access.
    let admitted = call_tool(
        &api,
        &token,
        "task_add",
        json!({
            "project": project_key,
            "repository": repo_origin,
            "brief": SAMPLE_BRIEF
        }),
    )
    .await;
    assert_eq!(admitted["isError"], false, "task_add failed: {admitted}");
    let task_id = admitted["structuredContent"]["identity"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        admitted["structuredContent"]["identity"]["origin_thread"],
        expected_actor
    );

    // 5. Inspect via task_get, task_next, task_history, tasks_list.
    let detail = call_tool(&api, &token, "task_get", json!({ "task": task_id })).await;
    assert_eq!(detail["isError"], false);
    assert_eq!(detail["structuredContent"]["phase"], "queued");

    let next = call_tool(&api, &token, "task_next", json!({ "task": task_id })).await;
    assert_eq!(next["isError"], false);
    assert_eq!(next["structuredContent"]["phase"], "queued");

    let history = call_tool(&api, &token, "task_history", json!({ "task": task_id })).await;
    assert_eq!(history["isError"], false);
    let events = history["structuredContent"]["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|event| event["content"]["detail"].as_str() == Some(expected_actor.as_str())),
        "expected MCP actor in task history: {events:?}"
    );

    {
        let mut state = service.state.lock().await;
        for n in 0..205 {
            state
                .store
                .record_task_effect(
                    &task_id,
                    &EventDraft {
                        at: n,
                        kind: "fixture".into(),
                        detail: format!("event {n}"),
                    },
                )
                .unwrap();
        }
    }
    let history = call_tool(
        &api,
        &token,
        "task_history",
        json!({"task": task_id, "limit": 200}),
    )
    .await;
    assert_eq!(
        history["structuredContent"]["events"]
            .as_array()
            .unwrap()
            .len(),
        200
    );
    let history = call_tool(
        &api,
        &token,
        "task_history",
        json!({"task": task_id, "limit": 500}),
    )
    .await;
    assert_eq!(
        history["structuredContent"]["events"]
            .as_array()
            .unwrap()
            .len(),
        200
    );

    // 6. Hold -> attention_list surfaces held task & pending decision -> release -> amend -> cancel.
    let held = call_tool(
        &api,
        &token,
        "task_hold",
        json!({ "task": task_id, "reason": "Waiting on external review" }),
    )
    .await;
    assert_eq!(held["isError"], false);
    assert_eq!(
        held["structuredContent"]["hold"]["reason"],
        "Waiting on external review"
    );

    let decision = call_tool(
        &api,
        &token,
        "decision_add",
        json!({
            "project": project_key,
            "question": "Should we expose SSE streaming on GET /mcp in a follow-up?",
            "options": [
                { "id": "later", "label": "Defer until clients require server push" },
                { "id": "now", "label": "Implement immediately" }
            ]
        }),
    )
    .await;
    assert_eq!(decision["isError"], false);
    assert_eq!(decision["structuredContent"]["author"], expected_actor);

    let attention = call_tool(
        &api,
        &token,
        "attention_list",
        json!({ "project": project_key }),
    )
    .await;
    assert_eq!(attention["isError"], false);
    let attention_tasks = attention["structuredContent"]["tasks"].as_array().unwrap();
    assert!(
        attention_tasks
            .iter()
            .any(|task| task["identity"]["id"] == task_id),
        "held task should appear in attention_list: {attention}"
    );
    let pending_decisions = attention["structuredContent"]["pendingDecisions"]
        .as_array()
        .unwrap();
    assert_eq!(pending_decisions.len(), 1);
    assert_eq!(pending_decisions[0]["author"], expected_actor);

    let released = call_tool(&api, &token, "task_release", json!({ "task": task_id })).await;
    assert_eq!(released["isError"], false);
    assert!(released["structuredContent"]["hold"].is_null());

    let amended = call_tool(
        &api,
        &token,
        "task_amend",
        json!({
            "task": task_id,
            "brief": AMENDED_BRIEF,
            "briefVersion": 1
        }),
    )
    .await;
    assert_eq!(amended["isError"], false);

    let cancelled = call_tool(&api, &token, "task_cancel", json!({ "task": task_id })).await;
    assert_eq!(cancelled["isError"], false);
    assert_eq!(cancelled["structuredContent"]["phase"], "cancelled");

    // 7. Verify non-T3 MCP origin skips T3 planner_routable lookup cleanly.
    let row = service.task(&task_id).await.unwrap();
    assert_eq!(service.responsible_planner(&row.task).await.unwrap(), None);
}

#[tokio::test]
async fn mcp_enforces_operator_authority_boundary_for_merge_holds_and_operator_questions() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let head = service.fixture().start.clone();
    seed_held_acceptance(&service, &head).await;

    // Also place an operator-owned merge hold on a queued task.
    let (reserved, _, _) = reservation("op-held", Entry::Brief, &head);
    let mut held_task = Task::new(reserved.identity().clone(), SAMPLE_BRIEF.into(), None);
    held_task
        .set_brief_merge_hold(
            Some("Operator freeze"),
            &Authority::Operator {
                actor: "operator".into(),
            },
            false,
            100,
        )
        .unwrap();
    assert_eq!(
        held_task.merge_hold().and_then(|h: &Hold| h.by),
        Some(HoldBy::Operator)
    );
    seed_task(&service, &held_task).await;

    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let (_token_id, token) = create_mcp_token(&api, "gemini-desktop").await;

    // MCP caller must NOT be able to release an operator-owned merge hold.
    let release = call_tool(&api, &token, "task_release", json!({ "task": "op-held" })).await;
    assert_eq!(
        release["isError"], true,
        "MCP must not override an operator-owned merge hold: {release}"
    );

    // MCP caller must NOT be able to answer an operator-only acceptance question.
    let task = service.task("reviewer").await.unwrap();
    assert!(matches!(
        task.task.question(),
        Some(Question::Accept { .. })
    ));
    let _ = Answer::Accept {
        head: head.clone(),
        reason: "attempt".into(),
    };
    let answer = call_tool(
        &api,
        &token,
        "task_answer",
        json!({
            "task": "reviewer",
            "kind": "accept",
            "head": head,
            "reason": "MCP attempting operator acceptance"
        }),
    )
    .await;
    assert_eq!(
        answer["isError"], true,
        "MCP must not answer an operator-only question: {answer}"
    );
}

#[tokio::test]
async fn mcp_external_merge_acceptance_requires_responsible_owner() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let head = service.fixture().start.clone();
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let (owner_id, owner_token) = create_mcp_token(&api, "owner-client").await;
    let (_other_id, other_token) = create_mcp_token(&api, "unrelated-client").await;
    let owner_actor = format!("mcp-client:{owner_id}:owner-client");

    // Seed an ordinary brief task owned by `owner-client` with an external-merge accept question.
    let (reserved, _, _) = reservation("ext-merge", Entry::Brief, &head);
    let mut identity = reserved.identity().clone();
    identity.origin_thread = Some(owner_actor.clone());
    let mut task = Task::new(identity, SAMPLE_BRIEF.into(), None);
    let merged = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(Forge::Merged {
            pr: PullRequest {
                url: PR.into(),
                head: head.clone(),
            },
            commit: head.clone(),
        }),
        workspace: Observed::Unknown,
    };
    let action = task.reconcile(&merged);
    assert_eq!(action, Action::Ask(Question::Accept { head: head.clone() }));
    seed_task(&service, &task).await;
    let row = service.task("ext-merge").await.unwrap();
    service
        .observe_commands(&row, &merged.forge)
        .await
        .expect("merged observation");

    // Unrelated MCP token must be refused when trying to accept the externally merged head.
    let refused = call_tool(
        &api,
        &other_token,
        "task_answer",
        json!({
            "task": "ext-merge",
            "kind": "accept",
            "head": head,
            "reason": "Unrelated client trying to clear review gate"
        }),
    )
    .await;
    assert_eq!(
        refused["isError"], true,
        "unrelated MCP token must not accept external merge: {refused}"
    );

    // Originating MCP owner token is authorized to accept its ordinary brief's merged head.
    let accepted = call_tool(
        &api,
        &owner_token,
        "task_answer",
        json!({
            "task": "ext-merge",
            "kind": "accept",
            "head": head,
            "reason": "Owner verified merged head"
        }),
    )
    .await;
    assert_eq!(
        accepted["isError"], false,
        "originating MCP owner should be able to accept external merge: {accepted}"
    );
    let updated = service.task("ext-merge").await.unwrap();
    assert!(matches!(
        updated.task.verdict(),
        Some(Verdict::Accepted { acceptance, .. })
            if acceptance.authority == Authority::Planner { actor: owner_actor.clone() }
    ));
}

#[tokio::test]
async fn mcp_admits_and_promotes_tasks_for_unbound_registered_repository() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    // Clear host_project on the registered repository to simulate a first-contact unbound repo.
    {
        let projects = service.settings.read::<nucleus_store::Projects>().unwrap();
        let mut state = service.state.lock().await;
        service
            .publish_projects(
                &mut state,
                &projects.revision,
                "fixture",
                "clear host_project for unbound repo test",
                |registry| {
                    for project in registry.projects.values_mut() {
                        for repo in &mut project.repositories {
                            repo.host_project = None;
                            repo.host_project_title = None;
                        }
                    }
                    Ok(())
                },
            )
            .unwrap();
    }

    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let (token_id, token) = create_mcp_token(&api, "gemini-desktop").await;
    let expected_actor = format!("mcp-client:{token_id}:gemini-desktop");

    let projects = call_tool(&api, &token, "projects_list", json!({})).await;
    assert_eq!(projects["isError"], false);
    let project_key = projects["structuredContent"]["projects"][0]["key"]
        .as_str()
        .unwrap()
        .to_owned();
    let repo_origin = projects["structuredContent"]["projects"][0]["repositories"][0]["origin"]
        .as_str()
        .unwrap()
        .to_owned();

    // Direct task_add must succeed on the initially unbound registered repository.
    let admitted = call_tool(
        &api,
        &token,
        "task_add",
        json!({
            "project": project_key,
            "repository": repo_origin,
            "brief": SAMPLE_BRIEF
        }),
    )
    .await;
    assert_eq!(
        admitted["isError"], false,
        "task_add must succeed on unbound registered repository: {admitted}"
    );
    assert_eq!(
        admitted["structuredContent"]["identity"]["origin_thread"],
        expected_actor
    );

    // item_add + item_promote must also succeed on the unbound registered repository.
    let item = call_tool(
        &api,
        &token,
        "item_add",
        json!({
            "project": project_key,
            "kind": "lead",
            "title": "Unbound promote lead",
            "body": SAMPLE_BRIEF
        }),
    )
    .await;
    assert_eq!(item["isError"], false);
    let item_id = item["structuredContent"]["id"].as_str().unwrap().to_owned();

    let promoted = call_tool(
        &api,
        &token,
        "item_promote",
        json!({
            "project": project_key,
            "id": item_id,
            "repository": repo_origin
        }),
    )
    .await;
    assert_eq!(
        promoted["isError"], false,
        "item_promote must succeed on unbound registered repository: {promoted}"
    );
    assert_eq!(promoted["structuredContent"]["created"], true);
    assert_eq!(
        promoted["structuredContent"]["task"]["identity"]["origin_thread"],
        expected_actor
    );
}

#[tokio::test]
async fn mcp_task_add_surfaces_report_only_warning_without_changing_admission() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let (_, token) = create_mcp_token(&api, "gemini-desktop").await;
    let projects = call_tool(&api, &token, "projects_list", json!({})).await;
    let project = &projects["structuredContent"]["projects"][0];
    let project_key = project["key"].as_str().unwrap();
    let repo_origin = project["repositories"][0]["origin"].as_str().unwrap();
    let admitted = call_tool(
        &api,
        &token,
        "task_add",
        json!({
            "project": project_key,
            "repository": repo_origin,
            "brief": "---\nqueue:\n  complexity: low\n---\nRead-only review; no PR."
        }),
    )
    .await;
    assert_eq!(admitted["isError"], false, "task_add failed: {admitted}");
    assert_eq!(
        admitted["structuredContent"]["warning"],
        "this brief reads as report-only but queue.reportOnly is unset; it will run as implementation work"
    );
    let task_id = admitted["structuredContent"]["identity"]["id"]
        .as_str()
        .unwrap();
    assert!(
        service
            .task(task_id)
            .await
            .unwrap()
            .task
            .report_task()
            .is_none()
    );
}

#[tokio::test]
async fn mcp_task_add_persists_the_manifest_and_creates_shard_executions() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let (_, token) = create_mcp_token(&api, "batch-fixture").await;
    let id = "a".repeat(64);
    let admitted = call_tool(
        &api,
        &token,
        "task_add",
        json!({
            "project": REPOSITORY,
            "id": id,
            "brief": "---\nqueue:\n  complexity: low\n  batch: {shards: 2, waveSize: 1}\n---\n# Apply the manifest",
            "manifest": {
                "version": 1,
                "items": [{"id": "first", "payload": 1}, {"id": "second", "payload": 2}]
            }
        }),
    )
    .await;
    assert_eq!(admitted["isError"], false, "{admitted}");
    let state = service.state.lock().await;
    let ids = state.store.batch_execution_ids(&id).unwrap();
    assert_eq!(ids.len(), 2);
    for (index, execution) in ids.iter().enumerate() {
        let row = state.store.row(execution).unwrap().unwrap();
        assert!(service.resolve_project(&state, row.task.identity()).is_ok());
        assert_eq!(
            state
                .store
                .batch_items(&id, i64::try_from(index).unwrap())
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn mcp_attributes_task_control_audit_events_to_second_client() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let head = service.fixture().start.clone();
    let (reserved, _, _) = reservation("existing-task", Entry::Brief, &head);
    let task = Task::new(reserved.identity().clone(), SAMPLE_BRIEF.into(), None);
    seed_task(&service, &task).await;

    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let (steerer_id, steerer_token) = create_mcp_token(&api, "steerer-client").await;
    let steerer_actor = format!("mcp-client:{steerer_id}:steerer-client");

    let hold_result = call_tool(
        &api,
        &steerer_token,
        "task_hold",
        json!({ "task": "existing-task", "reason": "Pausing from second client" }),
    )
    .await;
    assert_eq!(hold_result["isError"], false);

    let released = call_tool(
        &api,
        &steerer_token,
        "task_release",
        json!({ "task": "existing-task" }),
    )
    .await;
    assert_eq!(released["isError"], false);

    let promoted = call_tool(
        &api,
        &steerer_token,
        "task_promote",
        json!({ "task": "existing-task" }),
    )
    .await;
    assert_eq!(promoted["isError"], false);

    let demoted = call_tool(
        &api,
        &steerer_token,
        "task_demote",
        json!({ "task": "existing-task" }),
    )
    .await;
    assert_eq!(demoted["isError"], false);

    let amended = call_tool(
        &api,
        &steerer_token,
        "task_amend",
        json!({ "task": "existing-task", "brief": AMENDED_BRIEF, "briefVersion": 1 }),
    )
    .await;
    assert_eq!(amended["isError"], false);

    let cancelled = call_tool(
        &api,
        &steerer_token,
        "task_cancel",
        json!({ "task": "existing-task" }),
    )
    .await;
    assert_eq!(cancelled["isError"], false);

    let history = call_tool(
        &api,
        &steerer_token,
        "task_history",
        json!({ "task": "existing-task", "limit": 50 }),
    )
    .await;
    assert_eq!(history["isError"], false);
    let events = history["structuredContent"]["events"].as_array().unwrap();
    let attributed: Vec<&str> = events
        .iter()
        .filter(|event| {
            let detail = event["content"]["detail"].as_str().unwrap_or("");
            serde_json::from_str::<Value>(detail)
                .ok()
                .and_then(|v| v.get("actor").and_then(Value::as_str).map(str::to_owned))
                .as_deref()
                == Some(steerer_actor.as_str())
        })
        .filter_map(|event| event["content"]["kind"].as_str())
        .collect();

    assert!(
        attributed.contains(&"queue_promoted"),
        "expected queue_promoted attributed to {steerer_actor}: {events:?}"
    );
    assert!(
        attributed.contains(&"queue_demoted"),
        "expected queue_demoted attributed to {steerer_actor}: {events:?}"
    );
    let command_count = attributed.iter().filter(|kind| **kind == "command").count();
    assert!(
        command_count >= 4,
        "expected hold, release, amend, and cancel command events attributed to {steerer_actor}, got {command_count}: {events:?}"
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end test of deferred T3 binding from uncached admission through dispatch readiness"
)]
async fn mcp_defers_binding_when_t3_project_is_uncached_then_dispatches_on_discovery() {
    let (_home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    let checkout = service.fixture().checkout.clone();
    let discovered = Arc::new(AtomicBool::new(false));
    let discovered_flag = Arc::clone(&discovered);
    let root_for_host = checkout.clone();
    let (host, server) = crate::tests::native_fixture(move |request| {
        if request["tag"] == "orchestration.subscribeShell" {
            let projects = if discovered_flag.load(Ordering::Relaxed) {
                json!([{
                    "id": "deferred-host-project",
                    "workspaceRoot": root_for_host,
                    "title": "Deferred Fixture",
                    "repositoryIdentity": {
                        "canonicalKey": format!("github.com/{REPOSITORY}")
                    }
                }])
            } else {
                json!([])
            };
            return json!([
                {"_tag": "Chunk", "requestId": request["id"], "values": [
                    {"kind": "snapshot", "snapshot": {"projects": projects, "threads": []}}
                ]},
                {"_tag": "Chunk", "requestId": request["id"], "values": [{"kind": "synchronized"}]}
            ]);
        }
        json!({"_tag": "Exit", "requestId": request["id"], "exit": {"_tag": "Success", "value": null}})
    })
    .await;
    service.host = host;

    // Clear host_project on the registered repository while T3 has NO cached projects.
    {
        let projects = service.settings.read::<nucleus_store::Projects>().unwrap();
        let mut state = service.state.lock().await;
        service
            .publish_projects(
                &mut state,
                &projects.revision,
                "fixture",
                "clear host_project with uncached T3",
                |registry| {
                    for project in registry.projects.values_mut() {
                        for repo in &mut project.repositories {
                            repo.host_project = None;
                            repo.host_project_title = None;
                        }
                    }
                    Ok(())
                },
            )
            .unwrap();
    }

    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let (_token_id, token) = create_mcp_token(&api, "gemini-desktop").await;
    let projects = call_tool(&api, &token, "projects_list", json!({})).await;
    let project_key = projects["structuredContent"]["projects"][0]["key"]
        .as_str()
        .unwrap()
        .to_owned();
    let repo_origin = projects["structuredContent"]["projects"][0]["repositories"][0]["origin"]
        .as_str()
        .unwrap()
        .to_owned();

    // 1. Admit task while T3 has NOT yet discovered the repository checkout.
    let admitted = call_tool(
        &api,
        &token,
        "task_add",
        json!({
            "project": project_key,
            "repository": repo_origin,
            "brief": SAMPLE_BRIEF
        }),
    )
    .await;
    assert_eq!(
        admitted["isError"], false,
        "task_add must succeed even when T3 has not cached the project: {admitted}"
    );
    let task_id = admitted["structuredContent"]["identity"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Confirm host_project is still None (deferred branch was exercised).
    {
        let state = service.state.lock().await;
        let saved_host = state.settings.projects.as_ref().unwrap().projects[&project_key]
            .repositories[0]
            .host_project
            .clone();
        assert_eq!(
            saved_host, None,
            "binding must remain deferred while T3 is uncached"
        );
    }

    // 2. Reconciliation pass while uncached preserves a meaningful wait instead of failing fatally.
    let _ = service.pass().await.unwrap();
    let next = call_tool(&api, &token, "task_next", json!({ "task": task_id })).await;
    assert_eq!(next["isError"], false);
    assert_eq!(next["structuredContent"]["wait"], "host_unknown");
    assert_eq!(
        next["structuredContent"]["waitDetail"],
        "Waiting for T3 to discover the registered repository checkout."
    );

    // 3. T3 later discovers the repository checkout and synchronizes its shell snapshot.
    discovered.store(true, Ordering::Relaxed);
    service
        .host
        .check_project("deferred-host-project", checkout.to_str().unwrap())
        .await
        .expect("T3 shell now exposes the discovered project");

    // 4. Next reconciliation pass binds host_project automatically and unblocks dispatch.
    {
        let mut state = service.state.lock().await;
        state.schedule.wake(
            &task_id,
            tokio::time::Instant::now(),
            crate::schedule::Priority::Wake,
        );
    }
    let _ = service.pass().await.unwrap();

    let row = service.task(&task_id).await.unwrap();
    let route = service
        .project_for(row.task.identity())
        .await
        .expect("deferred repository binding should now be persisted");
    assert_eq!(route.host_project, "deferred-host-project");
    let launch_wait = {
        let state = service.state.lock().await;
        service.launch_wait_in(&state, &row.task, false).unwrap()
    };
    assert!(
        launch_wait.is_none(),
        "task must now pass launch capacity/route gate after deferred binding"
    );
    server.abort();
}

const NO_CLOSEOUT_NOTICE_BRIEF: &str = "\
---
queue:
  complexity: medium
  weight: normal
  notifyOriginOnCloseout: false
---

# Sample MCP task without closeout notice

Cancelled before T3 discovers the repository checkout.
";

#[tokio::test]
async fn mcp_cancelled_unbound_task_settles_after_t3_discovery() {
    let (_home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    let checkout = service.fixture().checkout.clone();
    let discovered = Arc::new(AtomicBool::new(false));
    let discovered_flag = Arc::clone(&discovered);
    let root_for_host = checkout.clone();
    let (host, server) = crate::tests::native_fixture(move |request| {
        if request["tag"] == "orchestration.subscribeShell" {
            let projects = if discovered_flag.load(Ordering::Relaxed) {
                json!([{
                    "id": "deferred-host-project",
                    "workspaceRoot": root_for_host,
                    "title": "Deferred Fixture",
                    "repositoryIdentity": {
                        "canonicalKey": format!("github.com/{REPOSITORY}")
                    }
                }])
            } else {
                json!([])
            };
            return json!([
                {"_tag": "Chunk", "requestId": request["id"], "values": [
                    {"kind": "snapshot", "snapshot": {"projects": projects, "threads": []}}
                ]},
                {"_tag": "Chunk", "requestId": request["id"], "values": [{"kind": "synchronized"}]}
            ]);
        }
        json!({"_tag": "Exit", "requestId": request["id"], "exit": {"_tag": "Success", "value": null}})
    })
    .await;
    service.host = host;

    let service = Arc::new(service);
    for (name, brief) in [
        ("notices-enabled", SAMPLE_BRIEF),
        ("notices-disabled", NO_CLOSEOUT_NOTICE_BRIEF),
    ] {
        Box::pin(assert_cancelled_unbound_task_settles(
            &service,
            &discovered,
            name,
            brief,
        ))
        .await;
    }
    server.abort();
}

#[expect(
    clippy::too_many_lines,
    reason = "end-to-end helper for cancelled unbound MCP task settlement"
)]
async fn assert_cancelled_unbound_task_settles(
    service: &Arc<Service>,
    discovered: &AtomicBool,
    name: &str,
    brief: &str,
) {
    discovered.store(false, Ordering::Relaxed);
    {
        let (sender, mut hints) = tokio::sync::mpsc::channel(4);
        let hint = tokio::select! {
            result = service.host.watch_threads(&sender, None, None) => panic!("shell ended: {result:?}"),
            hint = hints.recv() => hint.unwrap(),
        };
        assert!(hint.synchronized());
    }
    {
        let projects = service.settings.read::<nucleus_store::Projects>().unwrap();
        let mut state = service.state.lock().await;
        service
            .publish_projects(
                &mut state,
                &projects.revision,
                "fixture",
                "clear host_project for cancelled unbound test",
                |registry| {
                    for project in registry.projects.values_mut() {
                        for repo in &mut project.repositories {
                            repo.host_project = None;
                            repo.host_project_title = None;
                        }
                    }
                    Ok(())
                },
            )
            .unwrap();
    }

    let api = router(
        Arc::clone(service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let (_token_id, token) = create_mcp_token(&api, name).await;
    let projects = call_tool(&api, &token, "projects_list", json!({})).await;
    let project_key = projects["structuredContent"]["projects"][0]["key"]
        .as_str()
        .unwrap()
        .to_owned();
    let repo_origin = projects["structuredContent"]["projects"][0]["repositories"][0]["origin"]
        .as_str()
        .unwrap()
        .to_owned();

    // Admit and immediately cancel before T3 discovers the repository checkout.
    let admitted = call_tool(
        &api,
        &token,
        "task_add",
        json!({
            "project": project_key,
            "repository": repo_origin,
            "brief": brief
        }),
    )
    .await;
    assert_eq!(admitted["isError"], false, "task_add failed: {admitted}");
    let task_id = admitted["structuredContent"]["identity"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let cancelled = call_tool(&api, &token, "task_cancel", json!({ "task": task_id })).await;
    assert_eq!(
        cancelled["isError"], false,
        "task_cancel failed: {cancelled}"
    );
    assert_eq!(cancelled["structuredContent"]["phase"], "cancelled");

    // Pass while uncached: must not deadlock or fail permanently, and host_project stays None.
    let outcomes = tokio::time::timeout(std::time::Duration::from_secs(15), service.pass())
        .await
        .expect("uncached terminal pass must not deadlock")
        .unwrap();
    assert!(!outcomes.is_empty());
    {
        let state = service.state.lock().await;
        assert_eq!(
            state.settings.projects.as_ref().unwrap().projects[&project_key].repositories[0]
                .host_project,
            None
        );
    }

    // T3 discovers the repository checkout and synchronizes its shell; next pass must bind and settle without deadlocking.
    discovered.store(true, Ordering::Relaxed);
    {
        let (sender, mut hints) = tokio::sync::mpsc::channel(4);
        let hint = tokio::select! {
            result = service.host.watch_threads(&sender, None, None) => panic!("shell ended: {result:?}"),
            hint = hints.recv() => hint.unwrap(),
        };
        assert!(hint.synchronized());
    }
    {
        let mut state = service.state.lock().await;
        state.schedule.wake(
            &task_id,
            tokio::time::Instant::now(),
            crate::schedule::Priority::Wake,
        );
    }
    let settled = tokio::time::timeout(std::time::Duration::from_secs(15), service.pass())
        .await
        .expect("discovered terminal pass must not deadlock")
        .unwrap();
    assert!(!settled.is_empty());

    let row = service.task(&task_id).await.unwrap();
    let route = service
        .project_for(row.task.identity())
        .await
        .expect("deferred binding must persist during terminal settlement");
    assert_eq!(route.host_project, "deferred-host-project");
    assert_eq!(row.task.phase(), Phase::Cancelled);
    let archive_pending = service
        .state
        .lock()
        .await
        .store
        .terminal_archive_pending(&row)
        .unwrap();
    assert!(
        !archive_pending,
        "cancelled task must finish terminal archive settlement"
    );
}

#[tokio::test]
async fn board_browser_session_manages_mcp_tokens_with_operator_authority() {
    let (_home, service, api, host) = board_pair_fixture().await;
    let mut settings_changes = service.settings_changes.subscribe();
    let cookie = pair_board(&api, &BOARD_KEY).await;

    let initial = browser_request(
        &api,
        Method::GET,
        "/api/engine/settings/mcp-tokens",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(initial.status(), StatusCode::OK);
    assert_eq!(json_body(initial).await, json!([]));

    let created_response = browser_request(
        &api,
        Method::POST,
        "/api/engine/settings/mcp-tokens",
        Some(&cookie),
        Some(&json!({ "name": "gemini-desktop" })),
    )
    .await;
    assert_eq!(created_response.status(), StatusCode::OK);
    assert!(settings_changes.has_changed().unwrap());
    settings_changes.borrow_and_update();
    let created = json_body(created_response).await;
    let id = created["id"].as_str().unwrap().to_owned();
    let token = created["token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("nmcp_"));
    assert_eq!(created["name"], "gemini-desktop");

    let listed = browser_request(
        &api,
        Method::GET,
        "/api/engine/settings/mcp-tokens",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(listed.status(), StatusCode::OK);
    let list_body = json_body(listed).await;
    assert_eq!(list_body.as_array().unwrap().len(), 1);
    assert_eq!(list_body[0]["id"], id);
    assert!(list_body[0].get("token").is_none());

    let duplicate = browser_request(
        &api,
        Method::POST,
        "/api/engine/settings/mcp-tokens",
        Some(&cookie),
        Some(&json!({ "name": "gemini-desktop" })),
    )
    .await;
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);

    let revoked_response = browser_request(
        &api,
        Method::POST,
        &format!("/api/engine/settings/mcp-tokens/{id}/revoke"),
        Some(&cookie),
        Some(&json!({})),
    )
    .await;
    assert_eq!(revoked_response.status(), StatusCode::OK);
    assert!(settings_changes.has_changed().unwrap());
    let revoked = json_body(revoked_response).await;
    assert!(revoked["revokedAtMs"].is_number());

    // Unauthenticated browser requests must be rejected.
    let unauthenticated = browser_request(
        &api,
        Method::GET,
        "/api/engine/settings/mcp-tokens",
        None,
        None,
    )
    .await;
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

    host.abort();
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise MCP milestone parity, conflict reporting, and token standing"
)]
async fn http_and_mcp_milestone_parity_and_token_standing() {
    const PROJECT: &str = crate::tests::REGISTERED_PROJECT;
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let api = router(
        Arc::new(service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "operator".into(),
            },
        }],
    );
    let (token_id, token) = create_mcp_token(&api, "milestone-planner").await;

    for key in ["qa", "delivery"] {
        let res = call_tool(
            &api,
            &token,
            "lane_put",
            json!({
                "project": PROJECT,
                "key": key,
                "version": 0,
                "title": key,
                "aim": "Ship",
                "document": "Fixture lane.",
            }),
        )
        .await;
        assert_eq!(res["isError"], false, "{res}");
    }

    // MCP actor cannot impersonate a T3 caller on HTTP controller routes.
    let impersonate = api
        .clone()
        .oneshot(
            Request::get(format!("/v1/projects/{PROJECT}/milestones"))
                .header("host", LOCAL_HOST)
                .header(
                    "authorization",
                    format!("Bearer {}", hex::encode(BOARD_KEY)),
                )
                .header(
                    "x-nucleus-t3-caller",
                    format!("mcp:{token_id}:milestone-planner"),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(impersonate.status(), StatusCode::UNAUTHORIZED);

    let create = json!({
        "project": PROJECT, "id": "ms-mcp", "title": "MCP milestone",
        "targetKind": "milestone_qa", "reportLaneKey": "qa", "lanes": ["qa"], "requestId": "mcp-create"
    });
    let created = call_tool(&api, &token, "milestone_add", create.clone()).await;
    assert_eq!(created["isError"], false, "{created}");
    assert_eq!(created["structuredContent"]["status"], "open");
    assert_eq!(created["structuredContent"]["members"][0]["laneKey"], "qa");

    let add = json!({"project": PROJECT, "id": "ms-mcp", "revision": 1, "lane": "delivery", "action": "add"});
    let attached = call_tool(&api, &token, "milestone_lanes", add.clone()).await;
    assert_eq!(attached["isError"], false, "{attached}");
    assert_eq!(attached["structuredContent"]["revision"], 2);

    let mut remove = json!({"project": PROJECT, "id": "ms-mcp", "revision": 2, "lane": "delivery", "action": "remove"});
    let no_reason = call_tool(&api, &token, "milestone_lanes", remove.clone()).await;
    assert_eq!(no_reason["isError"], true);
    remove["reason"] = json!("Deferred");
    let removed = call_tool(&api, &token, "milestone_lanes", remove).await;
    assert_eq!(removed["isError"], false, "{removed}");
    assert_eq!(removed["structuredContent"]["revision"], 3);
    let replay = call_tool(&api, &token, "milestone_lanes", add).await;
    assert_eq!(replay["isError"], true);

    // Removed tools now fail as unknown; one representative proves the path.
    let response = post_mcp(
        &api,
        Some(&token),
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "milestone_edit"}
        }),
    )
    .await;
    let refused = json_body(response).await;
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("unknown tool")),
        "{refused}"
    );

    let cancelled = call_tool(
        &api,
        &token,
        "milestone_cancel",
        json!({"project": PROJECT, "id": "ms-mcp", "revision": 3, "reason": "Superseded"}),
    )
    .await;
    assert_eq!(cancelled["isError"], false, "{cancelled}");
    assert_eq!(cancelled["structuredContent"]["status"], "cancelled");
    let replay = call_tool(&api, &token, "milestone_add", create).await;
    assert_eq!(replay["structuredContent"]["replayed"], true);
    assert_eq!(replay["structuredContent"]["status"], "cancelled");

    // Verify HTTP and MCP return identical milestone state.
    let mcp_get = call_tool(
        &api,
        &token,
        "milestone_get",
        json!({"project": PROJECT, "id": "ms-mcp"}),
    )
    .await;
    assert_eq!(mcp_get["isError"], false, "{mcp_get}");
    let http_get = json_body(
        get_as(
            &api,
            &format!("/v1/projects/{PROJECT}/milestones/ms-mcp"),
            &BOARD_KEY,
        )
        .await,
    )
    .await;
    assert_eq!(mcp_get["structuredContent"], http_get);

    let mcp_list = call_tool(&api, &token, "milestone_list", json!({"project": PROJECT})).await;
    assert_eq!(mcp_list["isError"], false, "{mcp_list}");
    assert!(
        mcp_list["structuredContent"]["milestones"]
            .as_array()
            .unwrap()
            .contains(&http_get)
    );

    // Revoking the MCP token fails closed on subsequent milestone calls.
    let revoke = post_as(
        &api,
        &format!("/v1/settings/mcp-tokens/{token_id}/revoke"),
        &BOARD_KEY,
        &json!({}),
    )
    .await;
    assert_eq!(revoke.status(), StatusCode::OK);
    let revoked_call = post_mcp(
        &api,
        Some(&token),
        &json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": { "name": "milestone_list", "arguments": { "project": PROJECT } }
        }),
    )
    .await;
    assert_eq!(revoked_call.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise the attention digest before and after a milestone member reopens"
)]
async fn mcp_milestone_attention_tracks_current_readiness() {
    const PROJECT: &str = crate::tests::REGISTERED_PROJECT;
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let api = router(
        Arc::new(service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "operator".into(),
            },
        }],
    );
    let (_token_id, token) = create_mcp_token(&api, "milestone-cut2-planner").await;

    assert_eq!(
        call_tool(
            &api,
            &token,
            "lane_put",
            json!({
                "project": PROJECT,
                "key": "delivery",
                "version": 0,
                "title": "Delivery",
                "aim": "Ship",
                "document": "Fixture lane.",
            }),
        )
        .await["isError"],
        false
    );
    assert_eq!(
        call_tool(
            &api,
            &token,
            "lane_status",
            json!({
                "project": PROJECT,
                "key": "delivery",
                "status": "done",
                "note": "Ready"
            }),
        )
        .await["isError"],
        false
    );

    assert_eq!(
        call_tool(
            &api,
            &token,
            "lane_put",
            json!({
                "project": PROJECT,
                "key": "qa",
                "version": 0,
                "title": "QA",
                "aim": "Verify",
                "document": "Fixture lane.",
            }),
        )
        .await["isError"],
        false
    );

    let created = call_tool(
        &api,
        &token,
        "milestone_add",
        json!({
            "project": PROJECT,
            "id": "ms-qa-mcp",
            "title": "MCP QA Milestone",
            "scope": "Cut 2 MCP",
            "targetKind": "release",
            "reportLaneKey": "qa",
            "lanes": ["delivery"],
            "requestId": "mcp-create-qa"
        }),
    )
    .await;
    assert_eq!(created["isError"], false, "{created}");
    assert_eq!(created["structuredContent"]["status"], "qa");
    assert!(created["structuredContent"].get("qaTaskId").is_none());

    // Milestone readiness appears in the attention digest.
    let pending = call_tool(
        &api,
        &token,
        "decisions_list",
        json!({"project": PROJECT, "pending": true}),
    )
    .await;
    assert_eq!(pending["structuredContent"]["decisions"], json!([]));

    let attention = call_tool(&api, &token, "attention_list", json!({"project": PROJECT})).await;
    assert_eq!(attention["isError"], false, "{attention}");
    let milestones = attention["structuredContent"]["milestones"]
        .as_array()
        .unwrap();
    assert_eq!(milestones.len(), 1, "{attention}");
    assert_eq!(milestones[0]["id"], "ms-qa-mcp");
    assert_eq!(milestones[0]["status"], "qa");
    assert!(
        attention["structuredContent"]["milestoneNotices"][PROJECT][0]
            .as_str()
            .is_some_and(|notice| notice.contains("reached Milestone QA readiness"))
    );

    let reopened = call_tool(
        &api,
        &token,
        "lane_status",
        json!({"project": PROJECT, "key": "delivery", "status": "open", "note": "Follow-up"}),
    )
    .await;
    assert_eq!(reopened["isError"], false, "{reopened}");

    let attention_after_reopen =
        call_tool(&api, &token, "attention_list", json!({"project": PROJECT})).await;
    assert_eq!(
        attention_after_reopen["structuredContent"]["milestones"],
        json!([])
    );

    let stale_close = call_tool(
        &api,
        &token,
        "milestone_close",
        json!({
            "project": PROJECT,
            "id": "ms-qa-mcp",
            "revision": 3,
            "outcome": "held",
            "reason": "Release follow-up"
        }),
    )
    .await;
    assert_eq!(stale_close["isError"], true);
    assert!(
        stale_close["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("milestone is open")
    );
}

#[tokio::test]
async fn mcp_lane_put_sets_plan_fields_and_item_promote_takes_lane_and_complexity() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let api = router(
        Arc::new(service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let (_, token) = create_mcp_token(&api, "c3-mcp").await;
    let project = "fixture-product";

    let created = call_tool(
        &api,
        &token,
        "lane_put",
        json!({
            "project": project, "key": "one-call", "version": 0,
            "title": "One Call", "aim": "Author in one call", "document": "# One Call",
            "horizon": "next", "doneWhen": "All shipped", "statusNote": "Drafted",
            "runway": [{"type": "phase", "title": "Build", "intent": "Ship a slice"}]
        }),
    )
    .await;
    assert_eq!(created["isError"], false, "{created}");
    assert_eq!(created["structuredContent"]["version"], 1);

    let updated = call_tool(
        &api,
        &token,
        "lane_put",
        json!({
            "project": project, "key": "one-call", "version": 1,
            "title": "One Call", "aim": "Author in one call", "document": "# One Call v2",
            "statusNote": "Ready"
        }),
    )
    .await;
    assert_eq!(updated["isError"], false, "{updated}");
    assert_eq!(updated["structuredContent"]["version"], 2);

    let plan = call_tool(&api, &token, "plan_get", json!({"project": project})).await;
    assert_eq!(plan["structuredContent"]["version"], 2);
    assert_eq!(
        plan["structuredContent"]["lanes"][0],
        json!({"key": "one-call", "horizon": "next", "doneWhen": "All shipped", "statusNote": "Ready"})
    );

    let lead = call_tool(
        &api,
        &token,
        "item_add",
        json!({"project": project, "kind": "lead", "title": "Lead one call", "body": "Implement feature."}),
    )
    .await;
    let lead_id = lead["structuredContent"]["id"].as_str().unwrap();
    let promoted = call_tool(
        &api,
        &token,
        "item_promote",
        json!({"project": project, "id": lead_id, "lane": "one-call", "complexity": "medium"}),
    )
    .await;
    assert_eq!(promoted["isError"], false, "{promoted}");
    assert_eq!(promoted["structuredContent"]["created"], true);
    let task_id = promoted["structuredContent"]["task"]["identity"]["id"]
        .as_str()
        .unwrap();
    let runway = call_tool(
        &api,
        &token,
        "lane_runway_get",
        json!({"project": project, "lane": "one-call"}),
    )
    .await;
    assert_eq!(runway["structuredContent"]["state"], "running");
    let task = call_tool(&api, &token, "task_get", json!({"task": task_id})).await;
    assert!(
        task["structuredContent"]["brief"]["text"]
            .as_str()
            .unwrap()
            .contains("complexity: medium")
    );
}

#[tokio::test]
async fn mcp_item_writes_share_http_versions_and_readback() {
    const PROJECT: &str = crate::tests::REGISTERED_PROJECT;
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let api = router(
        Arc::new(service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "operator".into(),
            },
        }],
    );
    let (_, token) = create_mcp_token(&api, "item-client").await;
    let created = call_tool(
        &api,
        &token,
        "item_add",
        json!({
            "project": PROJECT, "kind": "papercut", "title": "Original", "body": "Original body"
        }),
    )
    .await;
    assert_eq!(created["isError"], false, "{created}");
    let id = created["structuredContent"]["id"].as_str().unwrap();
    let list = call_tool(&api, &token, "items_list", json!({"project": PROJECT})).await;
    assert_eq!(list["isError"], false, "{list}");
    let item = &list["structuredContent"]["items"][0];
    assert_eq!(item["id"], id);
    let version = item["version"].as_i64().unwrap();
    let edit = json!({"project": PROJECT, "id": id, "title": "Edited", "body": "New body", "version": version});
    let edited = call_tool(&api, &token, "item_edit", edit.clone()).await;
    assert_eq!(edited["isError"], false, "{edited}");
    let new_version = edited["structuredContent"]["version"].as_i64().unwrap();
    assert!(new_version > version);
    let stale_edit = call_tool(&api, &token, "item_edit", edit).await;
    assert_eq!(stale_edit["isError"], true, "{stale_edit}");
    let stale_drop = call_tool(
        &api,
        &token,
        "item_drop",
        json!({"project": PROJECT, "id": id, "version": version}),
    )
    .await;
    assert_eq!(stale_drop["isError"], true, "{stale_drop}");
    let dropped = call_tool(&api, &token, "item_drop", json!({"project": PROJECT, "id": id, "version": new_version, "disposition": "completed", "reason": "fixed"})).await;
    assert_eq!(dropped["isError"], false, "{dropped}");
    assert_eq!(dropped["structuredContent"]["state"], "dropped");
    let response = get_as(&api, &format!("/v1/planning/{PROJECT}/items"), &BOARD_KEY).await;
    assert_eq!(response.status(), StatusCode::OK);
    let readback = json_body(response).await;
    assert!(readback.to_string().contains("Edited"), "{readback}");
    assert!(readback.to_string().contains("completed"), "{readback}");
}

#[tokio::test]
async fn mcp_task_list_dependencies_and_done_use_stored_state_and_guards() {
    const PROJECT: &str = crate::tests::REGISTERED_PROJECT;
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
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
    let (_, token) = create_mcp_token(&api, "task-client").await;
    let projects = call_tool(&api, &token, "projects_list", json!({})).await;
    let origin = projects["structuredContent"]["projects"][0]["repositories"][0]["origin"]
        .as_str()
        .unwrap();
    let added = call_tool(
        &api,
        &token,
        "task_add",
        json!({"project": PROJECT, "repository": origin, "brief": SAMPLE_BRIEF}),
    )
    .await;
    assert_eq!(added["isError"], false, "{added}");
    let id = added["structuredContent"]["identity"]["id"]
        .as_str()
        .unwrap();
    let list = call_tool(
        &api,
        &token,
        "tasks_list",
        json!({"project": PROJECT, "phase": "queued"}),
    )
    .await;
    assert_eq!(list["isError"], false, "{list}");
    assert!(
        list["structuredContent"]["tasks"].to_string().contains(id),
        "{list}"
    );
    let row = service.task(id).await.unwrap();
    let changed = call_tool(
        &api,
        &token,
        "task_set_dependencies",
        json!({"task": id, "version": row.version, "dependsOn": []}),
    )
    .await;
    assert_eq!(changed["isError"], false, "{changed}");
    let stale = call_tool(
        &api,
        &token,
        "task_set_dependencies",
        json!({"task": id, "version": 0, "dependsOn": []}),
    )
    .await;
    assert_eq!(stale["isError"], true, "{stale}");
    let done = call_tool(
        &api,
        &token,
        "task_done",
        json!({"task": id, "reason": "not yet complete"}),
    )
    .await;
    assert_eq!(done["isError"], true, "{done}");
    assert_eq!(service.task(id).await.unwrap().task.phase(), Phase::Queued);
}

/// Store a worker task whose run has settled with an open work question.
async fn seed_worker_question(service: &crate::Service, id: &str) {
    let head = service.fixture().start.clone();
    let (mut task, credential, observation) = reservation(id, Entry::Brief, &head);
    let instance = task.run().unwrap().launch().instance.clone();
    task.record_send(&instance, 2).unwrap();
    let report: nucleus_core::Report = serde_json::from_value(json!({"question": {
        "prompt": "Keep #2073 as a draft, or close it?",
        "options": ["Keep it draft and held", "Close it"],
    }}))
    .unwrap();
    task.record_report(&instance, credential.as_bytes(), report)
        .unwrap();
    assert!(matches!(
        task.reconcile(&observation),
        nucleus_core::Action::Ask(Question::Work { .. })
    ));
    seed_task(service, &task).await;
}

#[tokio::test]
async fn mcp_holds_a_worker_question_and_releases_it_with_a_note() {
    const HOLD_REASON: &str = "Keep #2073 as a draft and held.";
    const RELEASE_NOTE: &str = "Use the draft PR as the base.";
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    seed_worker_question(&service, "worker-question").await;

    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let (_token_id, token) = create_mcp_token(&api, "gemini-desktop").await;

    // The tool schema lists the hold answer and the release note.
    let list = post_mcp(
        &api,
        Some(&token),
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    let list = json_body(list).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    let schema =
        |name: &str| tools.iter().find(|tool| tool["name"] == name).unwrap()["inputSchema"].clone();
    assert!(
        schema("task_answer")["properties"]["kind"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("hold"))
    );
    assert!(schema("task_release")["properties"]["note"].is_object());

    // A hold without its reason is refused, and the question stays open.
    let refused = call_tool(
        &api,
        &token,
        "task_answer",
        json!({ "task": "worker-question", "kind": "hold" }),
    )
    .await;
    assert_eq!(refused["isError"], true, "{refused}");
    assert!(
        service
            .task("worker-question")
            .await
            .unwrap()
            .task
            .question()
            .is_some()
    );

    let answered = call_tool(
        &api,
        &token,
        "task_answer",
        json!({ "task": "worker-question", "kind": "hold", "reason": HOLD_REASON }),
    )
    .await;
    assert_ne!(answered["isError"], true, "{answered}");
    let held_task = service.task("worker-question").await.unwrap().task;
    assert!(
        held_task.question().is_none(),
        "the hold closes the question"
    );
    assert!(held_task.hold().is_some());

    // The release carries its note, and the hold is gone once it is released.
    let released = call_tool(
        &api,
        &token,
        "task_release",
        json!({ "task": "worker-question", "note": RELEASE_NOTE }),
    )
    .await;
    assert_ne!(released["isError"], true, "{released}");
    assert!(
        service
            .task("worker-question")
            .await
            .unwrap()
            .task
            .hold()
            .is_none()
    );

    // A note needs a hold to attach to.
    let unheld = call_tool(
        &api,
        &token,
        "task_release",
        json!({ "task": "worker-question", "note": RELEASE_NOTE }),
    )
    .await;
    assert_eq!(unheld["isError"], true, "{unheld}");
}
