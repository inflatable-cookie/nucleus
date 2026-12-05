use super::*;

#[tokio::test]
async fn an_equal_move_commits_a_revision_and_wakes_the_task() {
    let (_home, service) = registry_fixture(GitHub::new("unused-forge-fixture").expect("client"));
    let (reserved, _, _) = reservation("worker", Entry::Brief, &service.fixture().start);
    let task = Task::new(reserved.identity().clone(), "Synthetic change".into(), None);
    seed_task(&service, &task).await;
    let mut changes = service.changes();
    assert!(service.state.lock().await.schedule.due("worker").is_none());
    let result = service
        .command(
            "worker",
            &Authority::Operator {
                actor: "operator".into(),
            },
            Command::Move(Phase::Queued),
        )
        .await
        .expect("equal move");
    assert_eq!(result.version, 2);
    assert_eq!(result.task, task);
    let change = changes.try_recv().expect("move invalidation");
    assert_eq!(change.version, 2);
    assert_eq!(change.task_id, "worker");
    let now = tokio::time::Instant::now();
    let mut state = service.state.lock().await;
    for id in ["refresh-a", "refresh-b"] {
        state.schedule.wake(
            id,
            now - std::time::Duration::from_secs(1),
            crate::schedule::Priority::Refresh,
        );
    }
    let next = service
        .take_ready(
            &mut state,
            now,
            &std::collections::BTreeSet::new(),
            &mut None,
        )
        .expect("move wake");
    assert_eq!(next.id, "worker");
    assert_eq!(next.priority, crate::schedule::Priority::Wake);
}

#[tokio::test]
async fn done_permanently_revokes_a_legacy_writer_and_keeps_read_access() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").expect("client"));
    let head = service.fixture().start.clone();
    seed_held_acceptance(&service, &head).await;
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
    let binding = mint_binding(&api, "/v1/tasks/reviewer/acp", &BOARD_KEY).await;
    let writer = [0x42; 32];
    seed_legacy_writer(&service, "reviewer", &writer);
    let commands = "/v1/tasks/reviewer/commands";
    let task = service.task("reviewer").await.expect("reviewer");
    let forge = Observed::Known(Forge::Merged {
        pr: task.task.pull_request().expect("PR").clone(),
        commit: head.clone(),
    });
    service
        .observe_commands(&task, &forge)
        .await
        .expect("merge observation");
    assert_eq!(
        post_json(
            &api,
            commands,
            &writer,
            &json!({"answer":{"accept":{"head":head,"reason":"fixture acceptance"}}})
        )
        .await,
        StatusCode::OK
    );
    let task = service.task("reviewer").await.expect("accepted revision");
    service
        .observe_commands(&task, &forge)
        .await
        .expect("exact merge at accepted revision");
    assert_eq!(
        post_json(&api, commands, &BOARD_KEY, &json!({"move":"done"})).await,
        StatusCode::OK
    );
    assert_eq!(
        post_json(&api, commands, &writer, &json!("release")).await,
        StatusCode::UNAUTHORIZED
    );
    let detail = json_body(get_as(&api, "/v1/tasks/reviewer", &binding.credential).await).await;
    assert_eq!(detail["phase"], "done");
    assert_eq!(
        post_json(&api, commands, &BOARD_KEY, &json!({"move":"queued"})).await,
        StatusCode::OK
    );
    assert_eq!(
        post_json(&api, commands, &writer, &json!("release")).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn unlisted_done_threads_make_no_native_reads_after_restart() {
    let (_home, mut service) = registry_fixture(GitHub::new("fixture").expect("client"));
    let (host, native) = crate::tests::native_fixture(|_| {
        panic!("an archived task must not read T3 again");
    })
    .await;
    service.host = host;
    service.set_fixture_acp_provider("fixture-acp");
    let (row, _) = fixture_at_done(&service).await;
    assert_eq!(row.task.phase(), Phase::Done);
    assert!(
        service
            .state
            .lock()
            .await
            .store
            .archive_due_ids(None, 8)
            .unwrap()
            .is_empty()
    );
    service
        .host
        .fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":1,"projects":[],"threads":[]
        }}));
    let service = Arc::new(service);
    let api = settings_api(&service);
    service
        .state
        .lock()
        .await
        .set_wait("reviewer", Some(WaitReason::Stopping));
    for path in ["/v1/tasks/reviewer", "/v1/tasks/reviewer/next"] {
        let view = json_body(get_as(&api, path, &BOARD_KEY).await).await;
        assert_eq!(view["phase"], "done");
        assert_eq!(view["wait"], Value::Null);
        assert_eq!(view["nextCheckAt"], Value::Null);
    }
    {
        let operator = Authority::Operator {
            actor: "fixture".into(),
        };
        let mut row = service
            .command("reviewer", &operator, Command::Release)
            .await
            .unwrap();
        let mut state = service.state.lock().await;
        assert_eq!(
            state
                .store
                .archive_due_ids(None, 8)
                .expect("pending archive"),
            ["reviewer"]
        );
        for kind in ["role_threads_archived", "display_note"] {
            row.version = crate::tests::save_row(&mut state.store, &row, &row.task, &event(kind))
                .expect("append history");
        }
        seed_cancelled_notice(&service, &mut state, &row.task);
    }
    // A cold held shell resolves the already archived or absent threads.
    let outcomes = service.pass().await.expect("queued pass");
    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes
            .iter()
            .all(|outcome| matches!(outcome.result, Ok(Action::Nothing)))
    );
    assert!(service.state.lock().await.last_pass_calls.is_empty());
    assert!(service.host.host_calls().is_empty());
    native.abort();
}

#[tokio::test]
async fn done_archive_wait_flows_into_the_shared_board_lifecycle() {
    let (_home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    service.set_fixture_acp_provider("fixture-acp");
    let (done, _) = fixture_at_done(&service).await;
    let id = &done.task.identity().id;
    let cause = "The reviewer thread is still active in T3.";
    service
        .schedule_result(
            &done,
            &Err(ServiceError::ArchiveEvidence(cause.into())),
            crate::schedule::Priority::Effect,
        )
        .await
        .unwrap();
    let service = Arc::new(service);
    let api = settings_api(&service);
    let view = json_body(get_as(&api, &format!("/v1/tasks/{id}"), &BOARD_KEY).await).await;
    assert_eq!(view["phase"], "done");
    assert_eq!(view["stateLabel"], "Done");
    assert_eq!(view["wait"], "stopping");
    assert_eq!(view["waitDetail"], cause);
    assert_eq!(
        view["lifecycle"]["steps"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["note"],
        cause
    );
    let next = json_body(get_as(&api, &format!("/v1/tasks/{id}/next"), &BOARD_KEY).await).await;
    assert_eq!(next["waitDetail"], cause);
}

#[tokio::test]
async fn only_the_operator_key_authenticates_without_a_t3_caller() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").expect("client"));
    let (reserved, _, _) = reservation("worker", Entry::Brief, &service.fixture().start);
    let task = Task::new(reserved.identity().clone(), "Synthetic change".into(), None);
    seed_task(&service, &task).await;
    let api = settings_api(&Arc::new(service));
    for (key, expected) in [
        (BOARD_KEY, StatusCode::OK),
        (PLANNER_KEY, StatusCode::UNAUTHORIZED),
    ] {
        let request = Request::get("/v1/tasks/worker")
            .header(HOST, LOCAL_HOST)
            .header(AUTHORIZATION, format!("Bearer {}", hex::encode(key)))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            api.clone().oneshot(request).await.unwrap().status(),
            expected
        );
    }
}

#[tokio::test]
async fn mcp_prefixed_t3_thread_ids_authenticate_without_spoofing_mcp_clients() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").expect("client"));
    let service = Arc::new(service);
    let api = crate::web::Api {
        list_cards: Arc::default(),
        service: Arc::clone(&service),
        controllers: Arc::from([]),
        t3_caller_key: Some(PLANNER_KEY),
    };

    for actor in [
        "mcp:launch:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "mcp:123e4567-e89b-12d3-a456-426614174000",
    ] {
        let mut headers = HeaderMap::new();
        headers.insert("x-nucleus-t3-caller", actor.parse().expect("caller header"));

        assert!(crate::web::request_controller(&api, &PLANNER_KEY, &headers).is_some());
        assert!(!crate::web::mcp_tokens::is_mcp_actor(actor));
        assert_eq!(crate::web::mcp_tokens::mcp_actor_label(actor), None);
    }

    let spoofed_mcp_actor = "mcp-client:token-id:client-name";
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-nucleus-t3-caller",
        spoofed_mcp_actor.parse().expect("caller header"),
    );
    assert!(crate::web::request_controller(&api, &PLANNER_KEY, &headers).is_none());
    assert!(crate::web::mcp_tokens::is_mcp_actor(spoofed_mcp_actor));

    let routes = crate::router_with_t3_callers(service, [], Some(PLANNER_KEY));
    let response = routes
        .oneshot(
            Request::post("/v1/planning/claim")
                .header(HOST, LOCAL_HOST)
                .header(
                    AUTHORIZATION,
                    format!("Bearer {}", hex::encode(PLANNER_KEY)),
                )
                .header("x-nucleus-t3-caller", spoofed_mcp_actor)
                .body(Body::empty())
                .expect("spoof request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn mcp_token_management_and_bearer_authentication() {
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
    let path = "/v1/settings/mcp-tokens";
    let response = post_as(&api, path, &BOARD_KEY, &json!({"name":"desktop"})).await;
    assert_eq!(response.status(), StatusCode::OK);
    let created = json_body(response).await;
    let token = created["token"].as_str().unwrap();
    let mut headers = HeaderMap::new();
    assert_eq!(
        authenticate_mcp(&service, &headers).await,
        Err(StatusCode::UNAUTHORIZED)
    );
    headers.insert(AUTHORIZATION, "Bearer malformed".parse().unwrap());
    assert_eq!(
        authenticate_mcp(&service, &headers).await,
        Err(StatusCode::UNAUTHORIZED)
    );
    headers.insert(
        AUTHORIZATION,
        format!("Bearer nmcp_{}", "0".repeat(64)).parse().unwrap(),
    );
    assert_eq!(
        authenticate_mcp(&service, &headers).await,
        Err(StatusCode::UNAUTHORIZED)
    );
    headers.insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
    assert_eq!(
        authenticate_mcp(&service, &headers).await.unwrap().name,
        "desktop"
    );
    let listed = json_body(get_as(&api, path, &BOARD_KEY).await).await;
    assert!(listed[0]["lastUsedAtMs"].is_number());
    assert!(!listed.to_string().contains(token));
    for target in [path, "/v1/settings/dispatch"] {
        let response = api
            .clone()
            .oneshot(
                Request::get(target)
                    .header("host", LOCAL_HOST)
                    .header(AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let revoke = format!("{path}/{}/revoke", created["id"].as_str().unwrap());
    assert_eq!(
        post_json(&api, &revoke, &BOARD_KEY, &json!({})).await,
        StatusCode::OK
    );
    assert_eq!(
        authenticate_mcp(&service, &headers).await,
        Err(StatusCode::UNAUTHORIZED)
    );
}

async fn authenticate_mcp(
    service: &Service,
    headers: &HeaderMap,
) -> Result<crate::McpActor, StatusCode> {
    crate::authenticate_mcp_token(service, headers).await
}
