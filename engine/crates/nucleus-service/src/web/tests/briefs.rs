use crate::tests::registry_fixture;
use nucleus_core::profiles::{BriefPolicy, Complexity};

use super::*;
use crate::MAX_BRIEF_BYTES;

pub(super) fn brief_with_bytes(size: usize) -> String {
    const HEADER: &str = "---\ntitle: Byte boundary\nqueue:\n  complexity: low\n---\n";
    // Backslashes expand in JSON, while this last character counts as two UTF-8 bytes.
    format!("{HEADER}{}é", "\\".repeat(size - HEADER.len() - "é".len()))
}

async fn assert_brief_size_refusal(response: Response, size: usize) {
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(response).await["error"],
        format!("brief is {size} UTF-8 bytes and exceeds the 65536-byte limit")
    );
}

async fn large_json(response: Response) -> Value {
    let bytes = to_bytes(response.into_body(), 4 * MAX_BRIEF_BYTES)
        .await
        .expect("brief response body");
    serde_json::from_slice(&bytes).expect("brief response JSON")
}

async fn assert_task_transport_limits(api: &Router, command_path: &str, exact: &str) {
    let hold = post_as(api, command_path, &BOARD_KEY, &json!({"hold": exact})).await;
    assert_eq!(hold.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(hold).await["error"], "invalid request");

    let text = "x".repeat(BRIEF_BODY_LIMIT);
    let response = post_as(api, command_path, &BOARD_KEY, &json!({"amend": text})).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        json_body(response).await["error"],
        "request exceeds the 458752-byte brief JSON body limit"
    );
    let response = post_as(
        api,
        "/v1/planning-current/tasks",
        &BOARD_KEY,
        &json!({"brief": text}),
    )
    .await;
    assert_brief_size_refusal(response, BRIEF_BODY_LIMIT).await;
}

async fn assert_stale_browser_amend(api: &Router, browser: &str, version: u64) {
    let response = browser_request(
        api,
        Method::POST,
        "/api/engine/tasks/legacy-large/commands",
        Some(browser),
        Some(&json!({"amend": "Second draft", "briefVersion": version})),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        json_body(response).await["error"],
        "The brief changed. Reopen Amend to edit the latest version."
    );
}

async fn assert_retired_routes(api: &Router, service: &Service, browser: &str, exact: &str) {
    let retired =
        json!({"repository": REPOSITORY, "id": "retired", "reference": "retired", "brief": exact});
    assert_eq!(
        post_as(api, "/v1/tasks", &PLANNER_KEY, &retired)
            .await
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert!(matches!(
        service.task("retired").await,
        Err(ServiceError::Missing)
    ));
    assert_eq!(
        get_as(api, "/v1/settings", &BOARD_KEY).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        browser_request(
            api,
            Method::GET,
            "/api/engine/settings",
            Some(browser),
            None
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn task_add_and_explicit_amend_check_decoded_brief_bytes() {
    let (home, service, _planner_host) =
        enrolled_fixture(GitHub::new("fixture").expect("client")).await;
    let service = Arc::new(service);
    let assets = home.path().join("board");
    std::fs::create_dir(&assets).expect("assets directory");
    std::fs::write(assets.join("index.html"), "<script src='/app.js'></script>").unwrap();
    std::fs::write(assets.join("app.js"), "document.title = 'Fixture Board';").unwrap();
    let api = router_with_board(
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
        &assets,
    )
    .expect("board router");
    let browser = pair_board(&api, &BOARD_KEY).await;
    let exact = brief_with_bytes(MAX_BRIEF_BYTES);
    let oversized = format!("{exact}x");

    assert_retired_routes(&api, &service, &browser, &exact).await;

    let add = json!({"repository":REPOSITORY, "id":"boundary", "reference":"boundary", "brief":exact, "review":null, "authorDeclaration":null, "planningCommit":null});
    assert!(add.to_string().len() > DEFAULT_BODY_LIMIT);
    assert_eq!(
        post_as(&api, "/v1/planning-current/tasks", &PLANNER_KEY, &add)
            .await
            .status(),
        StatusCode::CREATED
    );
    let invalid =
        json!({"repository":REPOSITORY, "id":"too-big", "reference":"too-big", "brief":oversized});
    assert_brief_size_refusal(
        browser_request(
            &api,
            Method::POST,
            "/api/engine/tasks",
            Some(&browser),
            Some(&invalid),
        )
        .await,
        MAX_BRIEF_BYTES + 1,
    )
    .await;
    assert_brief_size_refusal(
        post_as(&api, "/v1/planning-current/tasks", &PLANNER_KEY, &invalid).await,
        MAX_BRIEF_BYTES + 1,
    )
    .await;
    assert!(matches!(
        service.task("too-big").await,
        Err(ServiceError::Missing)
    ));

    let (legacy, _, _) = reservation("legacy-large", Entry::Brief, &service.fixture().start);
    seed_task(
        &service,
        &Task::new(legacy.identity().clone(), oversized.clone(), None),
    )
    .await;
    let response = get_as(&api, "/v1/tasks/legacy-large", &PLANNER_KEY).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(large_json(response).await["brief"]["text"], oversized);
    let before = service.task("legacy-large").await.expect("stored task");

    let path = "/v1/tasks/legacy-large/commands";
    assert_brief_size_refusal(
        post_as(&api, path, &BOARD_KEY, &json!({"amend": oversized})).await,
        MAX_BRIEF_BYTES + 1,
    )
    .await;
    assert_task_transport_limits(&api, path, &exact).await;
    assert_eq!(service.task("legacy-large").await.unwrap(), before);

    let response = browser_request(
        &api,
        Method::POST,
        "/api/engine/tasks/legacy-large/commands",
        Some(&browser),
        Some(&json!({"amend": exact, "briefVersion": before.task.brief().version})),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let updated = service
        .task("legacy-large")
        .await
        .expect("amended legacy task");
    assert_eq!(updated.version, before.version + 1);
    assert_eq!(updated.task.brief().text, exact);
    assert_eq!(
        updated.task.brief().version,
        before.task.brief().version + 1
    );

    assert_stale_browser_amend(&api, &browser, before.task.brief().version).await;
    assert_eq!(service.task("legacy-large").await.unwrap(), updated);
}

#[tokio::test]
async fn a_live_brief_can_be_amended_with_its_existing_scope() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").unwrap());
    let service = Arc::new(service);
    let api = settings_api(&service);
    let (legacy, _, _) = reservation("legacy-scope", Entry::Brief, &service.fixture().start);
    let brief = "---\nqueue:\n  complexity: high\n  scope: complex\n---\n# Original work";
    seed_task(
        &service,
        &Task::new(legacy.identity().clone(), brief.into(), None),
    )
    .await;

    let path = "/v1/tasks/legacy-scope/commands";
    let amended = brief.replace("Original work", "Updated work");
    let response = post_as(&api, path, &BOARD_KEY, &json!({"amend": amended})).await;
    assert_eq!(response.status(), StatusCode::OK);
    let saved = service.task("legacy-scope").await.unwrap();
    assert_eq!(saved.task.brief().text, amended);
    assert_eq!(saved.task.brief().version, 2);

    let extra = amended.replace("scope: complex", "scope: complex\n  mergeHlod: true");
    let response = post_as(&api, path, &BOARD_KEY, &json!({"amend": extra})).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(response).await["error"],
        "unknown queue key: queue.mergeHlod"
    );
    assert_eq!(service.task("legacy-scope").await.unwrap(), saved);
}

#[tokio::test]
async fn promotion_checks_the_final_brief_without_limiting_lane_documents() {
    let (_home, service, _planner_host) =
        enrolled_fixture(GitHub::new("fixture").expect("client")).await;
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let exact = brief_with_bytes(MAX_BRIEF_BYTES);
    let items = "/v1/planning/fixture-product/items";
    let raw = "é".repeat(MAX_BRIEF_BYTES / 2);
    let added = post_as(
        &api,
        items,
        &PLANNER_KEY,
        &json!({"kind":"papercut", "title":"Adds frontmatter", "body":raw}),
    )
    .await;
    assert_eq!(added.status(), StatusCode::CREATED);
    let added = large_json(added).await;
    let id = added["id"].as_str().unwrap();
    let final_size = BriefPolicy::with_complexity(&raw, Complexity::Low)
        .unwrap()
        .len();
    assert!(final_size > raw.len());
    assert_brief_size_refusal(
        post_as(
            &api,
            &format!("{items}/{id}/promote"),
            &PLANNER_KEY,
            &json!({"complexity":"low"}),
        )
        .await,
        final_size,
    )
    .await;
    let state = service.state.lock().await;
    assert_eq!(
        state
            .store
            .item("fixture-product", id)
            .unwrap()
            .unwrap()
            .state,
        nucleus_store::planning::ItemState::Open
    );
    drop(state);

    let added = post_as(
        &api,
        items,
        &PLANNER_KEY,
        &json!({"kind":"lead", "title":"Exact brief", "body":exact}),
    )
    .await;
    assert_eq!(added.status(), StatusCode::CREATED);
    let added = large_json(added).await;
    let id = added["id"].as_str().unwrap();
    let response = post_as(
        &api,
        &format!("{items}/{id}/promote"),
        &PLANNER_KEY,
        &json!({}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(json_body(response).await["number"], 1);

    let lane = super::planning::put_as(
        &api, "/v1/planning/fixture-product/lanes/evidence", &PLANNER_KEY,
        &json!({"version":0,"title":"Evidence","aim":"Keep the source material","document":format!("{exact}x")}),
    ).await;
    assert_eq!(lane.status(), StatusCode::OK);
}

#[tokio::test]
async fn batch_manifest_is_admitted_separately_from_brief() {
    let (_home, service, _host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [planner_controller(PLANNER_KEY, "planner")],
    );
    let brief = "---\nqueue:\n  complexity: low\n  batch: {shards: 4}\n---\nWork";
    let items: Vec<_> = (0..1001).map(|n| json!({"id":format!("item-{n}"),"shardKey":format!("group-{}",n%3),"payload":{"n":n,"padding":"x".repeat(1024)}})).collect();
    let response = post_as(&api, "/v1/planning-current/tasks", &PLANNER_KEY, &json!({"repository":REPOSITORY,"id":"batch-admission","reference":"batch-admission","brief":brief,"manifest":{"version":1,"items":items}})).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let no_manifest = post_as(&api, "/v1/planning-current/tasks", &PLANNER_KEY, &json!({"repository":REPOSITORY,"id":"missing-manifest","reference":"missing-manifest","brief":brief})).await;
    assert_eq!(no_manifest.status(), StatusCode::BAD_REQUEST);
    let duplicate = post_as(&api, "/v1/planning-current/tasks", &PLANNER_KEY, &json!({"repository":REPOSITORY,"id":"duplicate","reference":"duplicate","brief":brief,"manifest":{"version":1,"items":[{"id":"a","payload":null},{"id":"a","payload":null}]}})).await;
    assert_eq!(duplicate.status(), StatusCode::BAD_REQUEST);
    let state = service.state.lock().await;
    assert!(state.store.row("duplicate").unwrap().is_none());
    assert_eq!(
        state
            .store
            .row("batch-admission")
            .unwrap()
            .unwrap()
            .task
            .brief()
            .text,
        brief
    );
    assert_eq!(
        state
            .store
            .batch_config("batch-admission")
            .unwrap()
            .unwrap()
            .total_items,
        1001
    );
    assert_eq!(
        state.store.batch_shards("batch-admission").unwrap().len(),
        3
    );
}

#[tokio::test]
async fn paired_board_admits_a_manifest() {
    let (home, service, _host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let service = Arc::new(service);
    let assets = home.path().join("batch-board");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "<script src='/app.js'></script>").unwrap();
    std::fs::write(assets.join("app.js"), "document.title = 'Fixture Board';").unwrap();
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
    .unwrap();
    let browser = pair_board(&api, &BOARD_KEY).await;
    let brief = "---\nqueue: {complexity: low}\n---\nWork";
    let input = json!({"repository":REPOSITORY,"id":"board-batch","reference":"board-batch","brief":brief,"manifest":{"version":1,"items":[{"id":"a","payload":null}]}});
    let response = browser_request(
        &api,
        Method::POST,
        "/api/engine/tasks",
        Some(&browser),
        Some(&input),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let state = service.state.lock().await;
    assert_eq!(
        state
            .store
            .batch_config("board-batch")
            .unwrap()
            .unwrap()
            .total_items,
        1
    );
}

fn streaming_oversized_body(limit: usize) -> (Body, Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::{AtomicBool, Ordering};

    const CHUNK: usize = 64 * 1024;
    let polled_past_limit = Arc::new(AtomicBool::new(false));
    let tail_flag = Arc::clone(&polled_past_limit);
    let body = Body::from_stream(futures_util::stream::unfold(
        (0usize, false),
        move |(sent, trailing_done)| {
            let tail_flag = Arc::clone(&tail_flag);
            async move {
                if trailing_done {
                    return None;
                }
                if sent > limit {
                    tail_flag.store(true, Ordering::SeqCst);
                    return Some((
                        Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(vec![
                            b'x';
                            CHUNK
                        ])),
                        (sent + CHUNK, true),
                    ));
                }
                let prefix = if sent == 0 {
                    b"{\"brief\":\"".as_slice()
                } else {
                    b""
                };
                let mut chunk = Vec::with_capacity(CHUNK);
                chunk.extend_from_slice(prefix);
                chunk.resize(CHUNK, b'x');
                Some((
                    Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(chunk)),
                    (sent + CHUNK, false),
                ))
            }
        },
    ));
    (body, polled_past_limit)
}

#[tokio::test]
async fn task_admission_routes_refuse_oversized_bodies_with_413_before_buffering_in_full() {
    use std::sync::atomic::Ordering;

    let (home, service, _host) = enrolled_fixture(GitHub::new("fixture").unwrap()).await;
    let service = Arc::new(service);
    let assets = home.path().join("limit-board");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "Fixture Board").unwrap();
    std::fs::write(assets.join("app.js"), "").unwrap();
    let api = router_with_board(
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
        &assets,
    )
    .unwrap();
    let browser = pair_board(&api, &BOARD_KEY).await;
    let limit = crate::web::planning::PLANNING_BODY_LIMIT;
    let expected_error = format!("request exceeds the {limit}-byte planning JSON body limit");

    let (body, polled_past_limit) = streaming_oversized_body(limit);
    let board_request = Request::builder()
        .method(Method::POST)
        .uri("/api/engine/tasks")
        .header(HOST, LOCAL_HOST)
        .header(ORIGIN, "http://127.0.0.1:9")
        .header("x-nucleus-board", "1")
        .header("content-type", "application/json")
        .header("cookie", &browser)
        .body(body)
        .unwrap();
    let board_response = api.clone().oneshot(board_request).await.unwrap();
    assert_eq!(board_response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(json_body(board_response).await["error"], expected_error);
    assert!(
        !polled_past_limit.load(Ordering::SeqCst),
        "POST /api/engine/tasks must reject before buffering the full oversized body"
    );

    for path in ["/v1/planning/tasks", "/v1/planning/fixture-product/tasks"] {
        let (body, polled_past_limit) = streaming_oversized_body(limit);
        let req = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(HOST, LOCAL_HOST)
            .header(
                AUTHORIZATION,
                format!("Bearer {}", hex::encode(PLANNER_KEY)),
            )
            .header("x-nucleus-t3-caller", "planner")
            .header("content-type", "application/json")
            .body(body)
            .unwrap();
        let res = api.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE, "path {path}");
        assert_eq!(json_body(res).await["error"], expected_error);
        assert!(
            !polled_past_limit.load(Ordering::SeqCst),
            "POST {path} must reject before buffering the full oversized body"
        );
    }
}
