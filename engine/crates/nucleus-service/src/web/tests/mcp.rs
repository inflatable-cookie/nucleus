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
        "lane_sequence_get",
        "lane_sequence_set",
        "lane_sequence_step_append",
        "lane_sequence_step_insert",
        "lane_sequence_step_remove",
        "lane_sequence_assess",
        "lane_sequence_promote_stage",
        "lane_checkpoint_prepare",
        "lane_wakeup_acknowledge",
        "milestone_list",
        "milestone_get",
        "milestone_add",
        "milestone_edit",
        "milestone_lane_add",
        "milestone_lane_remove",
        "milestone_reopen",
        "milestone_activate",
        "milestone_close",
        "milestone_cancel",
        "milestone_wakeup_acknowledge",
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
        "task_complete",
        "task_set_dependencies",
        "task_set_prerequisite_wait",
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
        "lane_sequence_authorize",
        "lane_sequence_revoke",
        "lane_checkin_answer",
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
        "project":project, "key":"delivery", "version":0, "title":"Delivery", "aim":"Ship", "document":"",
        "runway":[{"type":"phase","title":"Build","intent":"Ship a slice"}]
    })).await;
    assert_eq!(put["isError"], false, "{put}");
    let ready = call_tool(&api, &token, "lane_runway_get", lane.clone()).await;
    assert_eq!(ready["structuredContent"]["state"], "ready");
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
#[expect(
    clippy::too_many_lines,
    reason = "multi-step MCP task-control audit attribution test"
)]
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

    let version = released["structuredContent"]["version"].as_i64().unwrap();
    let promoted = call_tool(
        &api,
        &steerer_token,
        "task_promote",
        json!({ "task": "existing-task", "version": version }),
    )
    .await;
    assert_eq!(promoted["isError"], false);

    let version = promoted["structuredContent"]["version"].as_i64().unwrap();
    let demoted = call_tool(
        &api,
        &steerer_token,
        "task_demote",
        json!({ "task": "existing-task", "version": version }),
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
    reason = "exercise real MCP and operator HTTP gates with concurrent promotion"
)]
async fn mcp_lane_sequence_promotion_uses_operator_grant_and_current_integration_head() {
    const PROJECT: &str = crate::tests::REGISTERED_PROJECT;
    let tip = Arc::new(AtomicBool::new(false));
    let moved = Arc::clone(&tip);
    let (forge, forge_server) = serve_forge(Router::new().route(
        &format!("/repos/{REPOSITORY}/branches/main"),
        axum::routing::get(move || async move {
            let head = if moved.load(Ordering::Relaxed) {
                "b"
            } else {
                "a"
            };
            Json(json!({"name":"main", "commit":{"sha":head.repeat(40)}}))
        }),
    ))
    .await;
    let (_home, service) = registry_fixture(forge);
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
    let (_, token) = create_mcp_token(&api, "planner-one").await;
    let (_, other_token) = create_mcp_token(&api, "planner-two").await;
    let lane = call_tool(&api,&token,"lane_put",json!({
        "project":PROJECT, "key":"mcp-server","version":0,"title":"Sequence","aim":"Ship staged work","document":"",
    })).await;
    assert_eq!(lane["isError"], false, "{lane}");
    let lead = call_tool(&api,&token,"item_add",json!({
        "project":PROJECT,"kind":"lead","title":"Implement example","body":SAMPLE_BRIEF,"lanes":["mcp-server"],
    })).await;
    assert_eq!(lead["isError"], false, "{lead}");
    let lead = lead["structuredContent"]["id"].as_str().unwrap();
    let plan = json!({"project":PROJECT,"lane":"mcp-server","revision":0,"reason":"First sequence","steps":[
        {"id":"stage","type":"stage","title":"Implement","leads":[{"leadId":lead}]},
        {"id":"review","type":"checkpoint","kind":"operator_review","title":"Review delivery"},
    ]});
    let saved = call_tool(&api, &token, "lane_sequence_set", plan.clone()).await;
    assert_eq!(saved["structuredContent"]["revision"], 1, "{saved}");
    let read = call_tool(
        &api,
        &token,
        "lane_sequence_get",
        json!({"project":PROJECT,"lane":"mcp-server"}),
    )
    .await;
    assert_eq!(read["structuredContent"]["authorization"], Value::Null);
    assert_eq!(
        call_tool(&api, &token, "lane_sequence_set", plan).await["isError"],
        true
    );
    let lane = call_tool(&api, &token, "lane_put", json!({"project":PROJECT,"key":"edits","version":0,"title":"Edits","aim":"Test edits","document":""})).await;
    assert_eq!(lane["isError"], false);
    let initial = call_tool(&api, &token, "lane_sequence_set", json!({"project":PROJECT,"lane":"edits","revision":0,"reason":"Initial","steps":[{"id":"initial-edit","type":"checkpoint","title":"Initial","kind":"replan"}]})).await;
    assert_eq!(initial["structuredContent"]["revision"], 1);
    for (tool, revision, extra) in [
        (
            "lane_sequence_step_append",
            1,
            json!({"step":{"id":"extra","type":"checkpoint","title":"Extra","kind":"replan"}}),
        ),
        (
            "lane_sequence_step_insert",
            2,
            json!({"beforeStepId":"extra","step":{"id":"inserted","type":"checkpoint","title":"Inserted","kind":"replan"}}),
        ),
        ("lane_sequence_step_remove", 3, json!({"stepId":"inserted"})),
        ("lane_sequence_step_remove", 4, json!({"stepId":"extra"})),
    ] {
        let mut input =
            json!({"project":PROJECT,"lane":"edits","revision":revision,"reason":"Edit"});
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let result = call_tool(&api, &token, tool, input).await;
        assert_eq!(
            result["structuredContent"]["revision"],
            revision + 1,
            "{result}"
        );
    }
    let ordinary = json!({"project":PROJECT,"id":lead});
    let unauthorized = call_tool(&api, &token, "item_promote", ordinary.clone()).await;
    assert_eq!(unauthorized["isError"], true);
    assert!(
        unauthorized.to_string().contains(&format!(
            "nucleus lane.sequence.authorize {PROJECT} mcp-server 1"
        )),
        "{unauthorized}"
    );

    let grant_path = format!("/v1/planning/{PROJECT}/lanes/mcp-server/sequence/authorizations");
    let response = api
        .clone()
        .oneshot(
            Request::post(&grant_path)
                .header(HOST, LOCAL_HOST)
                .header(CONTENT_TYPE, "application/json")
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::from(r#"{"revision":1}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ));
    let grant =
        json_body(post_as(&api, &grant_path, &BOARD_KEY, &json!({"revision":1})).await).await;
    let fence =
        json!({"revision":1,"stepId":"stage","authorizationId":grant["authorization"]["id"]});
    let missing = call_tool(&api, &token, "item_promote", ordinary.clone()).await;
    assert_eq!(missing["isError"], true);
    assert!(
        missing.to_string().contains(&format!(
            "nucleus lane.sequence.assess {PROJECT} mcp-server {lead}"
        )),
        "{missing}"
    );
    let attention = call_tool(&api, &token, "attention_list", json!({"project":PROJECT})).await;
    let wake = &attention["structuredContent"]["laneWakeups"][0];
    assert_eq!(wake["kind"], "lane_step_ready");
    assert_eq!(wake["transition"], "ready");
    assert_eq!(wake["boundary"], "review");

    let assessment = |main: &str| {
        json!({
            "project":PROJECT,"lane":"mcp-server","lead":lead,
            "assessment":{"fence":fence,"itemVersion":grant["leadVersions"][lead],"head":main.repeat(40),"outcome":"ready","reason":"Integration and queue checked"},
        })
    };
    let checked = call_tool(&api, &token, "lane_sequence_assess", assessment("a")).await;
    assert_eq!(checked["isError"], false, "{checked}");
    let promote = |assessment: &Value| {
        json!({
            "project":PROJECT,"id":lead,"sequence":{"lane":"mcp-server","fence":fence,"assessmentId":assessment["structuredContent"]["id"]},
        })
    };
    tip.store(true, Ordering::Relaxed);
    let stale = call_tool(&api, &token, "item_promote", promote(&checked)).await;
    assert_eq!(stale["isError"], true);
    assert!(
        stale.to_string().contains("integration head changed"),
        "{stale}"
    );
    let current = call_tool(&api, &token, "lane_sequence_assess", assessment("b")).await;
    let stale_id = call_tool(&api, &token, "item_promote", promote(&checked)).await;
    assert_eq!(stale_id["isError"], true, "{stale_id}");
    assert!(
        stale_id.to_string().contains("differs from current state"),
        "{stale_id}"
    );
    let (first, second) = tokio::join!(
        call_tool(&api, &token, "item_promote", ordinary.clone()),
        call_tool(&api, &other_token, "item_promote", ordinary),
    );
    assert_eq!(first["isError"], false, "{first}");
    assert_eq!(second["isError"], false, "{second}");
    assert_ne!(
        first["structuredContent"]["created"],
        second["structuredContent"]["created"]
    );
    let a = &first["structuredContent"]["task"]["identity"]["id"];
    let b = &second["structuredContent"]["task"]["identity"]["id"];
    assert_eq!(a, b);
    assert!(a.is_string(), "{first}");
    let explicit_retry = call_tool(&api, &token, "item_promote", promote(&current)).await;
    assert_eq!(
        explicit_retry["structuredContent"]["created"], false,
        "{explicit_retry}"
    );
    let mismatched_retry = call_tool(&api, &token, "item_promote", promote(&checked)).await;
    assert_eq!(mismatched_retry["isError"], true, "{mismatched_retry}");
    let sequence = call_tool(
        &api,
        &token,
        "lane_sequence_get",
        json!({"project":PROJECT,"lane":"mcp-server"}),
    )
    .await;
    let task = &sequence["structuredContent"]["steps"][0]["leads"][0]["task"];
    assert!(task["reference"].as_str().unwrap().contains('#'));
    assert_eq!(task["state"], "queued");
    let http = api
        .clone()
        .oneshot(
            Request::get(format!("/v1/planning/{PROJECT}/lanes/mcp-server/sequence"))
                .header(HOST, LOCAL_HOST)
                .header(AUTHORIZATION, format!("Bearer {}", hex::encode(BOARD_KEY)))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let http = json_body(http).await;
    assert_eq!(sequence["structuredContent"]["steps"], http["steps"]);
    let wake_id = wake["id"].as_str().unwrap();
    {
        let engine = service.state.lock().await;
        assert!(engine.store.next_tell().unwrap().is_none());
        let batch = engine.store.tell_batch(wake_id).unwrap();
        assert!(matches!(
            batch[0].state,
            nucleus_store::TellState::Superseded
        ));
    }
    let cancelled = call_tool(&api, &token, "task_cancel", json!({"task":a})).await;
    assert_eq!(cancelled["isError"], false, "{cancelled}");
    service.reconcile_lane_sequences().await.unwrap();
    service.reconcile_lane_sequences().await.unwrap();
    let attention = call_tool(&api, &token, "attention_list", json!({"project":PROJECT})).await;
    let wakes = attention["structuredContent"]["laneWakeups"]
        .as_array()
        .unwrap();
    assert_eq!(wakes.len(), 1, "{attention}");
    assert_eq!(wakes[0]["transition"], "halted");
    assert_eq!(wakes[0]["evidence"][0]["state"], "cancelled");
    let acknowledged = call_tool(
        &api,
        &token,
        "lane_wakeup_acknowledge",
        json!({"project":PROJECT,"id":wakes[0]["id"]}),
    )
    .await;
    assert_eq!(acknowledged["isError"], false);
    let attention = call_tool(&api, &token, "attention_list", json!({"project":PROJECT})).await;
    assert_eq!(attention["structuredContent"]["laneWakeups"], json!([]));
    forge_server.abort();
    assert!(forge_server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "verify stage admission and replay across both transports"
)]
async fn stage_promotion_records_all_assessments_before_admitting_any_lead() {
    const PROJECT: &str = crate::tests::REGISTERED_PROJECT;
    let head = "a".repeat(40);
    let published = head.clone();
    let (forge, forge_server) = serve_forge(Router::new().route(
        &format!("/repos/{REPOSITORY}/branches/main"),
        axum::routing::get(move || async move {
            Json(json!({"name":"main","commit":{"sha":published}}))
        }),
    ))
    .await;
    let (_home, service) = registry_fixture(forge);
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
    let (_, token) = create_mcp_token(&api, "stage-planner").await;

    for (lane, last_outcome, partially_promoted) in [
        ("ship", "ready", false),
        ("drift", "material_drift", false),
        ("partial", "material_drift", true),
        ("blocked", "unpromotable", false),
    ] {
        let path = format!("/v1/planning/{PROJECT}/lanes/{lane}/sequence");
        let saved = call_tool(
            &api,
            &token,
            "lane_put",
            json!({
                "project":PROJECT, "key":lane, "version":0, "title":"Sequence",
                "aim":"Ship staged work", "document":"",
            }),
        )
        .await;
        assert_eq!(saved["isError"], false, "{saved}");
        let mut ids = Vec::new();
        for title in ["First", "Second", "Third"] {
            let saved = call_tool(&api, &token, "item_add", json!({
                "project":PROJECT, "kind":"lead", "title":title, "body":SAMPLE_BRIEF, "lanes":[lane],
            })).await;
            assert_eq!(saved["isError"], false, "{saved}");
            ids.push(
                saved["structuredContent"]["id"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
        let saved = call_tool(
            &api,
            &token,
            "lane_sequence_set",
            json!({
                "project":PROJECT, "lane":lane, "revision":0, "reason":"Plan one stage",
                "steps":[{"id":lane, "type":"stage", "title":"Stage",
                    "leads":ids.iter().map(|id| json!({"leadId":id})).collect::<Vec<_>>()
                }],
            }),
        )
        .await;
        assert_eq!(saved["isError"], false, "{saved}");
        let grant = post_as(
            &api,
            &format!("{path}/authorizations"),
            &BOARD_KEY,
            &json!({"revision":1}),
        )
        .await;
        assert_eq!(grant.status(), StatusCode::OK);
        let grant = json_body(grant).await;
        let fence =
            json!({"revision":1,"stepId":lane,"authorizationId":grant["authorization"]["id"]});
        let prior_reference = if partially_promoted {
            for id in &ids {
                let evidence = call_tool(&api, &token, "lane_sequence_assess", json!({
                    "project":PROJECT, "lane":lane, "lead":id,
                    "assessment":{"fence":fence,"head":head,"itemVersion":grant["leadVersions"][id],
                        "outcome":"ready","reason":"Checked before partial promotion"}
                })).await;
                assert_eq!(evidence["isError"], false, "{evidence}");
            }
            let path = format!("/v1/planning/{PROJECT}/items/{}/promote", ids[0]);
            let first = post_as(&api, &path, &BOARD_KEY, &json!({})).await;
            assert_eq!(first.status(), StatusCode::CREATED);
            json_body(first).await["reference"].clone()
        } else {
            Value::Null
        };
        let repair = format!("{SAMPLE_BRIEF}\nUpdate the affected paths.\n");
        let assessments = json!([
            {"leadId":ids[0],"itemVersion":grant["leadVersions"][&ids[0]],"outcome":"ready","reason":"Checked"},
            {"leadId":ids[1],"itemVersion":grant["leadVersions"][&ids[1]],"outcome":"repaired","reason":"Paths changed","repairedBrief":repair},
            {"leadId":ids[2],"itemVersion":grant["leadVersions"][&ids[2]],"outcome":last_outcome,"reason":"Checked the final lead"},
        ]);
        let input = json!({"fence":fence,"head":head,"assessments":assessments});
        let promotion = format!("{path}/promote-stage");
        if last_outcome == "ready" {
            let mut outdated = input.clone();
            outdated["assessments"][2]["itemVersion"] = json!(1);
            let refused = post_as(&api, &promotion, &BOARD_KEY, &outdated).await;
            assert_eq!(refused.status(), StatusCode::CONFLICT);
            let state = service.state.lock().await;
            let sequence = state.store.lane_sequence(PROJECT, lane).unwrap();
            assert!(sequence.assessments.is_empty());
            assert_eq!(
                sequence.lead_versions[&ids[1]],
                grant["leadVersions"][&ids[1]].as_i64().unwrap()
            );
        }
        let result = post_as(&api, &promotion, &BOARD_KEY, &input).await;
        assert_eq!(result.status(), StatusCode::OK);
        let result = json_body(result).await;
        let retry = call_tool(
            &api,
            &token,
            "lane_sequence_promote_stage",
            json!({
                "project":PROJECT, "lane":lane, "stage":input,
            }),
        )
        .await;
        assert_eq!(retry["isError"], false, "{retry}");
        let retry = &retry["structuredContent"];
        let expected = if last_outcome == "ready" {
            ["promoted"; 3]
        } else if partially_promoted {
            ["already_promoted", "held", last_outcome]
        } else {
            ["held", "held", last_outcome]
        };
        let checked = call_tool(
            &api,
            &token,
            "lane_sequence_get",
            json!({"project":PROJECT,"lane":lane}),
        )
        .await;
        let checked = &checked["structuredContent"];
        assert_eq!(checked["assessments"].as_array().unwrap().len(), 3);
        assert_eq!(result["fence"], fence);
        for (index, outcome) in expected.into_iter().enumerate() {
            let lead = &result["leads"][index];
            let replay = &retry["leads"][index];
            let linked = &checked["steps"][0]["leads"][index];
            assert_eq!(lead["leadId"], ids[index]);
            assert_eq!(lead["outcome"], outcome, "{result}");
            if outcome == "promoted" {
                assert_eq!(replay["outcome"], "already_promoted", "{retry}");
                assert!(lead["taskReference"].as_str().unwrap().contains('#'));
                assert_eq!(replay["taskReference"], lead["taskReference"]);
                assert_eq!(linked["task"]["reference"], lead["taskReference"]);
            } else if outcome == "already_promoted" {
                assert_eq!(replay, lead, "{retry}");
                assert_eq!(lead["taskReference"], prior_reference);
                assert_eq!(linked["task"]["reference"], prior_reference);
            } else {
                assert_eq!(replay, lead, "{retry}");
                assert!(linked["taskId"].is_null(), "{checked}");
            }
        }
        if last_outcome != "ready" {
            assert_eq!(checked["status"], "halted");
            assert_eq!(
                checked["materialDriftWakeupId"].is_string(),
                last_outcome == "material_drift"
            );
        }
    }
    forge_server.abort();
    assert!(forge_server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn mcp_checkpoint_waits_in_the_planner_thread_until_relayed_authority_advances_it() {
    const PROJECT: &str = crate::tests::REGISTERED_PROJECT;
    let (_home, service, _host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [
            Controller {
                credential: BOARD_KEY,
                authority: Authority::Operator {
                    actor: "fixture".into(),
                },
            },
            planner_controller(PLANNER_KEY, "checkpoint-planner"),
        ],
    );
    let (_, token) = create_mcp_token(&api, "checkpoint-planner").await;
    let lane = call_tool(&api,&token,"lane_put",json!({
        "project":PROJECT,"key":"release","version":0,"title":"Release","aim":"Review the release","document":"",
    })).await;
    assert_eq!(lane["isError"], false, "{lane}");
    let sequence = call_tool(
        &api,
        &token,
        "lane_sequence_set",
        json!({
            "project":PROJECT,"lane":"release","revision":0,"reason":"Stage review","steps":[
                {"id":"review","type":"checkpoint","kind":"decision","title":"Review"}
            ],
        }),
    )
    .await;
    assert_eq!(sequence["isError"], false, "{sequence}");
    let grant = format!("/v1/planning/{PROJECT}/lanes/release/sequence/authorizations");
    assert_eq!(
        post_as(&api, &grant, &BOARD_KEY, &json!({"revision":1}))
            .await
            .status(),
        StatusCode::OK
    );
    service.reconcile_lane_sequences().await.unwrap();
    let attention = call_tool(&api, &token, "attention_list", json!({"project":PROJECT})).await;
    let wake = &attention["structuredContent"]["laneWakeups"][0];
    assert_eq!(wake["transition"], "reached");
    assert_eq!(wake["boundary"], "review");
    assert!(
        wake["action"]
            .as_str()
            .unwrap()
            .contains("lane.sequence.authorize")
    );
    let pending = format!("/v1/planning/{PROJECT}/decisions?pending=true");
    assert_eq!(
        json_body(get_as(&api, &pending, &BOARD_KEY).await).await,
        json!([])
    );
    let next = call_tool(
        &api,
        &token,
        "lane_sequence_get",
        json!({"project":PROJECT,"lane":"release"}),
    )
    .await;
    let reached = &next["structuredContent"];
    assert_eq!(reached["status"], "reached");
    assert!(reached["handoff"]["decisionId"].is_null());
    assert_eq!(reached["handoff"]["wakeupId"], wake["id"]);
    assert_eq!(reached["wakeup"], *wake);

    // Publishing a handoff is retired and fails closed; no Inbox decision appears.
    let retired = call_tool(&api,&token,"lane_checkpoint_prepare",json!({
        "project":PROJECT,"lane":"release","handoff":{"revision":1,"wakeupId":wake["id"],"summary":"Checks clear."},
    })).await;
    assert_eq!(retired["isError"], true);
    assert!(retired.to_string().contains("retired"));
    assert_eq!(
        json_body(get_as(&api, &pending, &BOARD_KEY).await).await,
        json!([])
    );

    // The planner's relayed go-ahead passes the checkpoint through the planner's own authority.
    let relayed = post_as(
        &api,
        &grant,
        &PLANNER_KEY,
        &json!({"revision":1,"startStepId":"review","relayed":"Checks reviewed. Proceed."}),
    )
    .await;
    assert_eq!(relayed.status(), StatusCode::OK);
    let advanced = json_body(relayed).await;
    assert!(advanced["handoff"].is_null());
    assert_eq!(advanced["steps"][0]["status"], "done");
    assert_eq!(advanced["status"], "complete");
    assert_eq!(
        json_body(get_as(&api, &pending, &BOARD_KEY).await).await,
        json!([])
    );
}

#[tokio::test]
async fn http_and_mcp_sequence_revisions_refresh_withdrawn_drift_checkins() {
    for via_mcp in [false, true] {
        assert_revision_refreshes_drift_checkin(via_mcp).await;
    }
}

async fn assert_revision_refreshes_drift_checkin(via_mcp: bool) {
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
    let (_, token) = create_mcp_token(&api, "drift-planner").await;
    let lane = call_tool(&api, &token, "lane_put", json!({
        "project":PROJECT,"key":"delivery","version":0,"title":"Delivery","aim":"Ship the change","document":"",
    })).await;
    assert_eq!(lane["isError"], false, "{lane}");
    let lead = call_tool(&api, &token, "item_add", json!({
        "project":PROJECT,"kind":"lead","title":"Ship the change","body":SAMPLE_BRIEF.replace("mcp-server", "delivery"),"lanes":["delivery"],
    })).await;
    assert_eq!(lead["isError"], false, "{lead}");
    let lead = lead["structuredContent"]["id"].as_str().unwrap();
    let path = format!("/v1/planning/{PROJECT}/lanes/delivery/sequence");
    let replace = |revision, steps: Value| {
        let api = &api;
        let token = &token;
        let path = &path;
        async move {
            let input =
                json!({"revision":revision, "steps":steps, "reason":"Update delivery sequence"});
            if via_mcp {
                let mut input = input;
                input["project"] = json!(PROJECT);
                input["lane"] = json!("delivery");
                let saved = call_tool(api, token, "lane_sequence_set", input).await;
                assert_eq!(saved["isError"], false, "{saved}");
                saved["structuredContent"].clone()
            } else {
                let response = super::planning::put_as(api, path, &BOARD_KEY, &input).await;
                assert_eq!(response.status(), StatusCode::OK);
                json_body(response).await
            }
        }
    };
    let decisions = service.decision_changes.subscribe();
    let saved = replace(
        0,
        json!([{"id":"ship","type":"stage","title":"Ship","leads":[{"leadId":lead}]}]),
    )
    .await;
    assert!(saved["handoff"].is_null());
    assert!(decisions.has_changed().unwrap());

    let response = post_as(
        &api,
        &format!("{path}/authorizations"),
        &BOARD_KEY,
        &json!({"revision":1}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let grant = json_body(response).await;
    let assessment = call_tool(&api, &token, "lane_sequence_assess", json!({
        "project":PROJECT,"lane":"delivery","lead":lead,
        "assessment":{
            "fence":{"revision":1,"stepId":"ship","authorizationId":grant["authorization"]["id"]},
            "itemVersion":grant["leadVersions"][lead],"head":"a".repeat(40),
            "outcome":"material_drift","reason":"The rollout needs more operator review",
        },
    })).await;
    assert_eq!(assessment["isError"], false, "{assessment}");
    let halted = json_body(get_as(&api, &path, &BOARD_KEY).await).await;
    assert!(halted["handoff"]["decisionId"].is_null());
    let pending = format!("/v1/planning/{PROJECT}/decisions?pending=true");
    assert_eq!(
        json_body(get_as(&api, &pending, &BOARD_KEY).await).await,
        json!([])
    );

    // Revising the drifted stage needs no Inbox round trip, and the old check-in is not carried over.
    let revised = replace(
        1,
        json!([{"id":"ship","type":"stage","title":"Ship the revised change","leads":[{"leadId":lead}]}]),
    )
    .await;
    assert_eq!(revised["revision"], 2);
    assert!(revised["handoff"].is_null());
    assert_eq!(
        json_body(get_as(&api, &pending, &BOARD_KEY).await).await,
        json!([])
    );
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
                "document": "",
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

    let created = call_tool(
        &api,
        &token,
        "milestone_add",
        json!({
            "project": PROJECT,
            "id": "ms-mcp",
            "title": "MCP Milestone",
            "scope": "Cut 1",
            "targetKind": "milestone_qa",
            "reportLaneKey": "qa",
            "requestId": "mcp-create-ms-mcp"
        }),
    )
    .await;
    assert_eq!(created["isError"], false, "{created}");
    assert_eq!(created["structuredContent"]["revision"], 1);
    assert_eq!(created["structuredContent"]["receipt"]["replayed"], false);
    assert_eq!(
        created["structuredContent"]["receipt"]["requestId"],
        "mcp-create-ms-mcp"
    );

    // Unkeyed milestone_add fails closed without requestId.
    let unkeyed_create = call_tool(
        &api,
        &token,
        "milestone_add",
        json!({
            "project": PROJECT,
            "title": "MCP Unkeyed Rejected",
            "targetKind": "checkpoint"
        }),
    )
    .await;
    assert_eq!(unkeyed_create["isError"], true);
    assert!(
        unkeyed_create["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("requestId")
    );

    // Identical milestone_add calls with distinct requestIds create distinct milestones, and
    // unkeyed edits replay unambiguously even across cancellation.
    let ident_a = call_tool(
        &api,
        &token,
        "milestone_add",
        json!({
            "project": PROJECT,
            "title": "MCP Identical",
            "scope": "Distinct",
            "targetKind": "checkpoint",
            "requestId": "mcp-ident-a"
        }),
    )
    .await;
    assert_eq!(ident_a["isError"], false, "{ident_a}");
    let ident_a_id = ident_a["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ident_b = call_tool(
        &api,
        &token,
        "milestone_add",
        json!({
            "project": PROJECT,
            "title": "MCP Identical",
            "scope": "Distinct",
            "targetKind": "checkpoint",
            "requestId": "mcp-ident-b"
        }),
    )
    .await;
    assert_eq!(ident_b["isError"], false, "{ident_b}");
    assert_ne!(
        ident_a_id,
        ident_b["structuredContent"]["id"].as_str().unwrap()
    );

    // Unkeyed edit replays original rev-2 result after rev moves to 3 and after cancellation.
    let unkeyed_edit_args = json!({
        "project": PROJECT,
        "id": ident_a_id,
        "revision": 1,
        "title": "MCP Unkeyed V2",
        "targetKind": "checkpoint"
    });
    let unkeyed_edited = call_tool(&api, &token, "milestone_edit", unkeyed_edit_args.clone()).await;
    assert_eq!(unkeyed_edited["isError"], false, "{unkeyed_edited}");
    assert_eq!(unkeyed_edited["structuredContent"]["revision"], 2);
    let bump = call_tool(
        &api,
        &token,
        "milestone_edit",
        json!({
            "project": PROJECT,
            "id": ident_a_id,
            "revision": 2,
            "title": "MCP Unkeyed V3",
            "targetKind": "checkpoint"
        }),
    )
    .await;
    assert_eq!(bump["isError"], false, "{bump}");
    let cancel_ident_a = call_tool(
        &api,
        &token,
        "milestone_cancel",
        json!({"project": PROJECT, "id": ident_a_id, "revision": 3, "reason": "Cleanup unkeyed"}),
    )
    .await;
    assert_eq!(cancel_ident_a["isError"], false, "{cancel_ident_a}");
    let unkeyed_edit_replay = call_tool(&api, &token, "milestone_edit", unkeyed_edit_args).await;
    assert_eq!(
        unkeyed_edit_replay["isError"], false,
        "{unkeyed_edit_replay}"
    );
    assert_eq!(unkeyed_edit_replay["structuredContent"]["revision"], 2);
    assert_eq!(
        unkeyed_edit_replay["structuredContent"]["receipt"]["replayed"],
        true
    );

    // Auto-generated ID create with requestId replays original milestone & receipt even after
    // cancellation, without creating a duplicate or conflicting on lanes.
    let auto_args = json!({
        "project": PROJECT,
        "title": "MCP Auto ID",
        "scope": "Replay",
        "targetKind": "checkpoint",
        "lanes": ["delivery"],
        "requestId": "mcp-create-auto"
    });
    let auto_created = call_tool(&api, &token, "milestone_add", auto_args.clone()).await;
    assert_eq!(auto_created["isError"], false, "{auto_created}");
    let auto_id = auto_created["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // Cancel the auto-created milestone so delivery lane is released for ms-mcp.
    let cancel_auto = call_tool(
        &api,
        &token,
        "milestone_cancel",
        json!({"project": PROJECT, "id": auto_id, "revision": 1, "reason": "Cleanup fixture"}),
    )
    .await;
    assert_eq!(cancel_auto["isError"], false, "{cancel_auto}");
    let auto_replayed = call_tool(&api, &token, "milestone_add", auto_args).await;
    assert_eq!(auto_replayed["isError"], false, "{auto_replayed}");
    assert_eq!(auto_replayed["structuredContent"]["id"], auto_id);
    assert_eq!(
        auto_replayed["structuredContent"]["receipt"]["replayed"],
        true
    );
    assert_eq!(
        auto_replayed["structuredContent"]["receipt"]["receiptId"],
        auto_created["structuredContent"]["receipt"]["receiptId"]
    );

    let attach_args = json!({
        "project": PROJECT,
        "id": "ms-mcp",
        "revision": 1,
        "lane": "delivery",
        "requestId": "mcp-attach-delivery"
    });
    let attached = call_tool(&api, &token, "milestone_lane_add", attach_args.clone()).await;
    assert_eq!(attached["isError"], false, "{attached}");
    assert_eq!(attached["structuredContent"]["revision"], 2);
    assert_eq!(attached["structuredContent"]["receipt"]["replayed"], false);

    // Stale revision surfaces current revision via MCP error text.
    let stale = call_tool(
        &api,
        &token,
        "milestone_edit",
        json!({
            "project": PROJECT,
            "id": "ms-mcp",
            "revision": 1,
            "title": "Stale",
            "targetKind": "checkpoint",
            "requestId": "mcp-stale-competing"
        }),
    )
    .await;
    assert_eq!(stale["isError"], true);
    assert!(stale["content"][0]["text"].as_str().unwrap().contains('2'));

    let edited = call_tool(
        &api,
        &token,
        "milestone_edit",
        json!({
            "project": PROJECT,
            "id": "ms-mcp",
            "revision": 2,
            "title": "MCP Milestone Edited",
            "scope": "Expanded",
            "targetKind": "milestone_qa",
            "reportLaneKey": "qa",
            "requestId": "mcp-edit-3"
        }),
    )
    .await;
    assert_eq!(edited["isError"], false, "{edited}");
    assert_eq!(edited["structuredContent"]["revision"], 3);

    // Replay earlier attach receipt at rev 1 after rev moved to 3.
    let attach_replay = call_tool(&api, &token, "milestone_lane_add", attach_args).await;
    assert_eq!(attach_replay["isError"], false, "{attach_replay}");
    assert_eq!(attach_replay["structuredContent"]["revision"], 2);
    assert_eq!(
        attach_replay["structuredContent"]["receipt"]["replayed"],
        true
    );
    assert_eq!(
        attach_replay["structuredContent"]["receipt"]["receiptId"],
        attached["structuredContent"]["receipt"]["receiptId"]
    );

    let activated = call_tool(
        &api,
        &token,
        "milestone_activate",
        json!({"project": PROJECT, "id": "ms-mcp", "revision": 3}),
    )
    .await;
    assert_eq!(activated["isError"], false, "{activated}");
    assert_eq!(activated["structuredContent"]["status"], "open");

    let reopened = call_tool(
        &api,
        &token,
        "milestone_reopen",
        json!({"project": PROJECT, "id": "ms-mcp", "revision": 4, "reason": "Remove lane"}),
    )
    .await;
    assert_eq!(reopened["isError"], false, "{reopened}");
    assert_eq!(reopened["structuredContent"]["status"], "draft");

    let removed = call_tool(
        &api,
        &token,
        "milestone_lane_remove",
        json!({"project": PROJECT, "id": "ms-mcp", "revision": 5, "lane": "delivery", "reason": "Deferred"}),
    )
    .await;
    assert_eq!(removed["isError"], false, "{removed}");
    assert_eq!(removed["structuredContent"]["revision"], 6);

    let cancelled = call_tool(
        &api,
        &token,
        "milestone_cancel",
        json!({"project": PROJECT, "id": "ms-mcp", "revision": 6, "reason": "Done testing"}),
    )
    .await;
    assert_eq!(cancelled["isError"], false, "{cancelled}");
    assert_eq!(cancelled["structuredContent"]["status"], "cancelled");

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
    reason = "exercise MCP attention_list milestoneWakeups, milestone_close, and milestone_wakeup_acknowledge"
)]
async fn mcp_milestone_cut2_exposes_wakeups_attention_and_close() {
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
                "document": "",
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

    let created = call_tool(
        &api,
        &token,
        "milestone_add",
        json!({
            "project": PROJECT,
            "id": "ms-ckpt-mcp",
            "title": "MCP Checkpoint",
            "scope": "Cut 2 MCP",
            "targetKind": "checkpoint",
            "lanes": ["delivery"],
            "requestId": "mcp-create-ckpt"
        }),
    )
    .await;
    assert_eq!(created["isError"], false, "{created}");

    let activated = call_tool(
        &api,
        &token,
        "milestone_activate",
        json!({"project": PROJECT, "id": "ms-ckpt-mcp", "revision": 1}),
    )
    .await;
    assert_eq!(activated["isError"], false, "{activated}");
    assert_eq!(activated["structuredContent"]["status"], "check_in");
    assert_eq!(
        activated["structuredContent"]["waitingState"],
        "operator_conversation"
    );

    // Zero Inbox decisions created; milestoneWakeups surfaced in attention_list.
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
    let wakes = attention["structuredContent"]["milestoneWakeups"]
        .as_array()
        .unwrap();
    assert_eq!(wakes.len(), 1, "{attention}");
    assert_eq!(wakes[0]["transition"], "milestone_barrier_ready");
    let wake_id = wakes[0]["id"].as_str().unwrap().to_owned();

    // Close via MCP (redirect first, then re-activate, then settle as checked).
    let redirected = call_tool(
        &api,
        &token,
        "milestone_close",
        json!({
            "project": PROJECT,
            "id": "ms-ckpt-mcp",
            "revision": 2,
            "outcome": "redirected",
            "reason": "Adjust scope after operator chat"
        }),
    )
    .await;
    assert_eq!(redirected["isError"], false, "{redirected}");
    assert_eq!(redirected["structuredContent"]["status"], "draft");

    let attention_after_redirect =
        call_tool(&api, &token, "attention_list", json!({"project": PROJECT})).await;
    let redirect_wakes = attention_after_redirect["structuredContent"]["milestoneWakeups"]
        .as_array()
        .unwrap();
    assert!(redirect_wakes.iter().all(|w| w["id"] != wake_id));
    let redirect_wake_id = redirect_wakes[0]["id"].as_str().unwrap().to_owned();

    let ack = call_tool(
        &api,
        &token,
        "milestone_wakeup_acknowledge",
        json!({"project": PROJECT, "id": redirect_wake_id}),
    )
    .await;
    assert_eq!(ack["isError"], false, "{ack}");

    let reactivated = call_tool(
        &api,
        &token,
        "milestone_activate",
        json!({"project": PROJECT, "id": "ms-ckpt-mcp", "revision": 3}),
    )
    .await;
    assert_eq!(reactivated["isError"], false, "{reactivated}");
    let settled = call_tool(
        &api,
        &token,
        "milestone_close",
        json!({
            "project": PROJECT,
            "id": "ms-ckpt-mcp",
            "revision": 4,
            "outcome": "checked",
            "reason": "Operator confirmed checkpoint",
            "relayed": "Looks good, proceed"
        }),
    )
    .await;
    assert_eq!(settled["isError"], false, "{settled}");
    assert_eq!(settled["structuredContent"]["status"], "settled");
    assert_eq!(settled["structuredContent"]["outcome"], "checked");

    // Stale close fails with stale_attempt.
    let stale_close = call_tool(
        &api,
        &token,
        "milestone_close",
        json!({
            "project": PROJECT,
            "id": "ms-ckpt-mcp",
            "revision": 5,
            "outcome": "held",
            "reason": "Too late"
        }),
    )
    .await;
    assert_eq!(stale_close["isError"], true);
    assert!(
        stale_close["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stale_attempt")
    );
}
