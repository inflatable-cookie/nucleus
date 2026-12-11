use super::report_only::{ReportFixture, ReportTurn, TASK as REPORT_TASK};
use super::*;

/// Paired devices the pairing fixtures hold before eviction. Least-recently-used
/// eviction needs two devices to show which one is reclaimed, so two is the
/// smallest store that proves it. Production keeps its own capacity.
const PAIRING_CAPACITY: usize = 2;

/// Reopen over the same store and settings, as a fresh process would.
fn reopened_housekeeping_service(service: Service) -> Service {
    let (settings, registered) = (service.settings.clone(), service.fixture());
    let forge = GitHub::new("fixture").unwrap();
    drop(service);
    reopen_fixture(&settings, &registered, forge)
}

#[tokio::test]
async fn a_finished_role_reopened_during_downtime_reenters_housekeeping() {
    let (_home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    service.set_fixture_acp_provider("fixture-acp");
    fixture_at_done(&service).await;
    let operator = Authority::Operator {
        actor: "fixture".into(),
    };
    let done = service
        .command("reviewer", &operator, Command::Release)
        .await
        .unwrap();
    let id = &done.task.identity().id;
    let root = service.fixture().checkout.clone();
    let project = json!({"id":"local-fixture","workspaceRoot":root});
    service
        .host
        .fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":1, "projects":[project], "threads":[]
        }}));
    let first = service.pass().await.unwrap();
    assert!(
        matches!(first.as_slice(), [crate::PassOutcome { task, result: Ok(Action::Nothing) }] if task == id)
    );
    let mut service = reopened_housekeeping_service(service);
    let due = service
        .state
        .lock()
        .await
        .store
        .archive_due_ids(None, 8)
        .unwrap();
    assert!(due.is_empty(), "restart re-archives nothing: {due:?}");

    let checkout = nucleus_work::checkout_path(
        service.storage.work().path(),
        &done.task.identity().repository,
        id,
    );
    let branch = checkout.file_name().unwrap().to_str().unwrap();
    let child = done
        .task
        .threads()
        .get(nucleus_core::Role::Reviewer)
        .unwrap();
    let mut open = json!({"id":child,"projectId":"local-fixture","worktreePath":checkout,
        "branch":branch,"status":"idle","activeRunId":null,"pendingRuntimeRequest":null,
        "pendingBackgroundTasks":[],"updatedAt":"2026-11-23T15:01:00Z",
        "archivedAt":null,"deletedAt":null});
    let shell = open.clone();
    let (host, server) = crate::tests::native_fixture(move |request| match request["tag"].as_str() {
        Some("orchestration.subscribeShell") => json!({"_tag":"Chunk","requestId":request["id"],"values":[
            {"kind":"snapshot","snapshot":{"snapshotSequence":2,"projects":[project],"threads":[shell]}},
            {"kind":"synchronized"}
        ]}),
        Some("orchestration.dispatchCommand") => {
            assert_eq!(request["payload"]["type"], "thread.archive");
            assert_eq!(request["payload"]["threadId"], shell["id"]);
            json!({"_tag":"Exit","requestId":request["id"],"exit":{"_tag":"Success","value":{"sequence":3}}})
        }
        _ => panic!("unexpected request: {request}"),
    }).await;
    service.host = host;
    let archive_due = async || {
        service
            .state
            .lock()
            .await
            .store
            .archive_due_ids(None, 8)
            .unwrap()
    };
    let (sender, mut hints) = tokio::sync::mpsc::channel(4);
    let hint = tokio::select! {
        result = service.host.watch_threads(&sender, None, None) => panic!("shell ended: {result:?}"),
        hint = hints.recv() => hint.unwrap(),
    };
    assert!(hint.synchronized());
    service.wake_from_host(hint).await;
    let second = service.pass().await.unwrap();
    assert!(
        matches!(second.as_slice(), [crate::PassOutcome { task, result: Ok(Action::Wait(WaitReason::Stopping)) }] if task == id)
    );
    assert_eq!(archive_due().await, [id.as_str()]);

    open["archivedAt"] = json!("2026-11-23T15:02:00Z");
    service
        .host
        .fixture_shell_delta(&json!({"kind":"thread.updated","sequence":3,"thread":open}));
    service.state.lock().await.schedule.wake(
        id,
        tokio::time::Instant::now(),
        crate::Priority::Closeout,
    );
    assert!(matches!(
        service.pass().await.unwrap().as_slice(),
        [crate::PassOutcome {
            result: Ok(Action::Nothing),
            ..
        }]
    ));
    assert!(archive_due().await.is_empty());
    server.abort();
}

#[tokio::test]
async fn done_archival_follows_the_held_shell_after_a_thread_reopens() {
    let (_home, mut service) = registry_fixture(GitHub::new("fixture").expect("client"));
    service.set_fixture_acp_provider("fixture-acp");
    let (mut first, merged) = fixture_at_done(&service).await;
    {
        let mut state = service.state.lock().await;
        first.version = crate::tests::save_row(
            &mut state.store,
            &first,
            &first.task,
            &event("role_threads_archived"),
        )
        .expect("first receipt");
    }
    let second = reopen_and_finish_review(&service, &first, &merged).await;
    let child = second
        .task
        .threads()
        .get(nucleus_core::Role::Reviewer)
        .expect("new child");
    let (host, parent, archived, publish, native) = archive_shell_fixture(&service, child).await;
    service.host = host.with_quiet_fixture_processes();
    let (forge, readable, _, reads, server) = serve_merged_forge(&service.fixture().start).await;
    service.forge = forge;
    let draft = {
        let work = service.worktrees();
        let project = service.fixture();
        let identity = second.task.identity();
        let checkout = work
            .checkout(&project.checkout, &identity.repository, &identity.id)
            .unwrap();
        checkout.allocate(&project.start).unwrap();
        let draft = checkout.path().join("unfinished-draft");
        std::fs::write(&draft, "keep this draft").unwrap();
        draft
    };
    let registered = service.fixture().checkout.clone();
    let moved = registered.with_file_name("moved-registered-checkout");
    std::fs::rename(&registered, &moved).unwrap();
    for _ in 0..2 {
        publish(&service.host, None);
        assert!(matches!(
            service.archive_done(&second).await.expect("archive effect"),
            Action::Wait(WaitReason::Stopping)
        ));
    }
    assert!(draft.is_file());
    std::fs::rename(moved, registered).unwrap();
    publish(&service.host, None);
    assert!(
        matches!(service.archive_done(&second).await,Err(ServiceError::CheckoutRetained(cause)) if cause.contains("retained"))
    );
    assert_eq!(std::fs::read_to_string(&draft).unwrap(), "keep this draft");
    assert_eq!(
        *archived.lock().expect("archive writes"),
        [child, parent.as_str()]
    );
    publish(&service.host, Some(child));
    assert!(matches!(
        service
            .archive_done(&second)
            .await
            .expect("archive reopened child"),
        Action::Wait(WaitReason::Stopping)
    ));
    assert_eq!(
        *archived.lock().expect("archive writes"),
        [child, parent.as_str(), child]
    );
    publish(&service.host, None);
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    std::fs::remove_file(&draft).unwrap();
    let checkout = draft.parent().unwrap();
    assert!(
        matches!(service.archive_done(&second).await, Err(ServiceError::Forge(ForgeError::Status(status))) if status == StatusCode::SERVICE_UNAVAILABLE)
    );
    assert!(checkout.is_dir());
    assert_eq!(reads.load(Ordering::Relaxed), 1);

    readable.store(true, Ordering::Relaxed);
    service.forge_until.store(0, Ordering::Relaxed);
    assert_eq!(
        service.archive_done(&second).await.unwrap(),
        Action::Nothing
    );
    assert!(!checkout.exists());
    server.abort();
    native.abort();
}

#[tokio::test]
async fn done_archival_recovers_interrupted_cleanup_without_dot_git_and_prunes_trash() {
    let (_home, mut service) = fixture(GitHub::new("fixture").expect("client"));
    service.set_fixture_acp_provider("fixture-acp");
    {
        let repo = &service.fixture().checkout;
        std::fs::write(repo.join(".gitignore"), "node_modules/\n").unwrap();
        std::fs::write(repo.join("tracked.txt"), "published").unwrap();
        crate::tests::git(repo, &["add", ".gitignore", "tracked.txt"]);
        crate::tests::git(
            repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                "Add tracked inputs",
            ],
        );
        crate::tests::git(repo, &["push", "origin", "main"]);
    }
    let (done, _) = fixture_at_done(&service).await;
    assert!(matches!(
        service
            .command(
                &done.task.identity().id,
                &Authority::Operator {
                    actor: "fixture".into(),
                },
                Command::Release,
            )
            .await
            .expect("release hold"),
        nucleus_store::TaskRow { task, .. } if task.hold().is_none()
    ));
    let done = service.task(&done.task.identity().id).await.unwrap();
    let (native, _archive) = empty_archive_fixture(1).await;
    service.host = native.with_quiet_fixture_processes();
    service.host.use_held_shell();
    let (forge, readable, _, _, server) = serve_merged_forge(&service.fixture().start).await;
    readable.store(true, Ordering::Relaxed);
    service.forge = forge;

    let checkout_path = {
        let work = service.worktrees();
        let project = service.fixture();
        let identity = done.task.identity();
        let checkout = work
            .checkout(&project.checkout, &identity.repository, &identity.id)
            .unwrap();
        checkout.allocate(&project.start).unwrap();
        checkout.path().to_owned()
    };
    hold_archived_workspace(&service, &done.task, &checkout_path);
    let deps = checkout_path.join("node_modules/pkg");
    std::fs::create_dir_all(&deps).unwrap();
    std::fs::write(deps.join("index.js"), "ignored build artifact").unwrap();
    std::fs::remove_file(checkout_path.join("tracked.txt")).unwrap();
    std::fs::remove_file(checkout_path.join(".git")).unwrap();

    // Unpublished work must still retain the checkout even when .git was already deleted.
    let draft = checkout_path.join("draft.md");
    std::fs::write(&draft, "keep local work").unwrap();
    let retained_outcome = service.archive_done(&done).await;
    assert!(
        matches!(
            &retained_outcome,
            Err(ServiceError::CheckoutRetained(cause)) if cause.contains("retained")
        ),
        "{retained_outcome:?}"
    );
    assert_eq!(std::fs::read_to_string(&draft).unwrap(), "keep local work");
    std::fs::remove_file(&draft).unwrap();

    assert_eq!(service.archive_done(&done).await.unwrap(), Action::Nothing);
    assert!(!checkout_path.exists());

    let trash_root = service.storage.work().path().join(".trash");
    assert!(trash_root.is_dir());
    nucleus_work::prune_trash(service.storage.work(), u64::MAX, |_| true).unwrap();
    assert_eq!(std::fs::read_dir(&trash_root).unwrap().count(), 0);
    server.abort();
}

#[tokio::test]
async fn standalone_board_serves_assets_and_local_apis_without_a_typescript_service() {
    let (home, service, _planner_host) =
        enrolled_fixture(GitHub::new("unused-forge-fixture").expect("client")).await;
    let assets = home.path().join("board");
    std::fs::create_dir(&assets).expect("assets directory");
    std::fs::write(assets.join("index.html"), "<script src='/app.js'></script>")
        .expect("board HTML");
    std::fs::write(assets.join("app.js"), "document.title = 'Fixture Board';")
        .expect("board script");
    let api = router_with_board(
        Arc::new(service),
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
    .expect("board router");
    assert_board_assets(&api).await;

    let tasks = "/api/engine/tasks";
    let dispatch = "/api/engine/settings/dispatch";
    assert_eq!(
        get_as(&api, tasks, &BOARD_KEY).await.status(),
        StatusCode::UNAUTHORIZED,
        "the browser route requires a paired session"
    );
    let operator = pair_board(&api, &BOARD_KEY).await;
    let planner = pair_board(&api, &PLANNER_KEY).await;
    let view = json_body(
        browser_request(
            &api,
            Method::GET,
            "/api/engine/session",
            Some(&planner),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(view["canEditSettings"], false);

    assert_browser_origin(&api, &operator).await;

    let response = browser_request(
        &api,
        Method::GET,
        "/api/engine/events",
        Some(&operator),
        None,
    )
    .await;
    let mut events = response.into_body().into_data_stream();
    assert_event(&mut events, &["event: refresh"]).await;
    let starting =
        json_body(browser_request(&api, Method::GET, dispatch, Some(&operator), None).await).await;
    assert_eq!(starting["value"]["mode"], "running");
    let mut update = json!({"revision": starting["revision"], "value": starting["value"]});
    update["value"]["heavySlots"] = json!(3);
    update["value"]["mode"] = json!("held");
    assert_eq!(
        browser_request(&api, Method::PUT, dispatch, Some(&planner), Some(&update))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let saved = json_body(
        browser_request(&api, Method::PUT, dispatch, Some(&operator), Some(&update)).await,
    )
    .await;
    assert_eq!(saved["value"]["heavySlots"], 3);
    assert_eq!(saved["value"]["mode"], "held");
    assert_event(&mut events, &["event: settings"]).await;
    let admission = json!({"repository":REPOSITORY, "id":"board-task","reference":"D1","brief":"---\nqueue:\n  complexity: low\n---\n# Standalone task"});
    let response =
        browser_request(&api, Method::POST, tasks, Some(&operator), Some(&admission)).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_event(&mut events, &["event: invalidate", "board-task"]).await;
    let listed =
        json_body(browser_request(&api, Method::GET, tasks, Some(&operator), None).await).await;
    assert_eq!(listed[0]["phase"], "queued");
    assert_eq!(listed[0]["title"], "Standalone task");
    let hold = json!({"hold":"Wait for the fixture"});
    let response = browser_request(
        &api,
        Method::POST,
        "/api/engine/tasks/board-task/commands",
        Some(&operator),
        Some(&hold),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["phase"], "queued");
    assert_event(&mut events, &["event: invalidate", "board-task"]).await;
    assert_eq!(
        json_body(get_as(&api, "/v1/tasks/board-task", &BOARD_KEY).await).await["wait"],
        "hold"
    );
    assert_browser_lanes(&api, &operator, &mut events).await;
}

#[tokio::test]
async fn mounted_task_detail_uses_the_paired_stored_task() {
    let (home, mut service) = fixture(GitHub::new("unused-forge-fixture").unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    service.callback = address;
    let assets = home.path().join("board");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "Fixture Board").unwrap();
    std::fs::write(assets.join("app.js"), "").unwrap();
    let api = router_with_board(
        Arc::new(service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
        &assets,
    )
    .unwrap();
    let request = |method, path: &str, credential: &str, body: Body| {
        Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, address.to_string())
            .header(ORIGIN, format!("http://{address}"))
            .header("x-nucleus-board", "1")
            .header(AUTHORIZATION, format!("Bearer {credential}"))
            .header("content-type", "application/json")
            .body(body)
            .unwrap()
    };
    let link = json_body(
        api.clone()
            .oneshot(request(
                Method::POST,
                "/v1/board/link",
                &hex::encode(BOARD_KEY),
                Body::from("{}"),
            ))
            .await
            .unwrap(),
    )
    .await;
    let token = link["url"]
        .as_str()
        .unwrap()
        .split("#token=")
        .nth(1)
        .unwrap();
    let pair = api
        .clone()
        .oneshot(request(
            Method::POST,
            "/api/engine/pair",
            token,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(pair.status(), StatusCode::NO_CONTENT);
    let cookie = pair.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let admission = json!({"repository":REPOSITORY, "id":"board-task", "reference":"D1", "brief":"---\nqueue:\n  complexity: low\n---\n# Standalone task"});
    let response = api
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/engine/tasks")
                .header(HOST, address.to_string())
                .header(ORIGIN, format!("http://{address}"))
                .header("x-nucleus-board", "1")
                .header("content-type", "application/json")
                .header("cookie", &cookie)
                .body(Body::from(admission.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let output = run_mounted_task_board(address, &cookie).await;
    server.abort();
    assert!(
        output.status.success(),
        "mounted board failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "proves store persistence, GET /api/engine/tasks JSON shape, cache invalidation, and mounted browser lane labels together"
)]
async fn mounted_lane_recently_finished_projects_retained_pr_and_no_pr_outcomes() {
    let (home, mut service) = registry_fixture(GitHub::new("fixture").expect("client"));
    let head = service.fixture().start.clone();
    let forge_head = head.clone();
    let forge_branches_head = head.clone();
    let (forge, forge_server) = serve_forge(
        Router::new()
            .route(
                &format!("/repos/{REPOSITORY}/branches/main"),
                get(
                    move || async move { Json(json!({"name":"main","commit":{"sha":forge_head}})) },
                ),
            )
            .route(
                &format!("/repos/{REPOSITORY}/branches"),
                get(move || async move {
                    Json(json!([{"name":"main","commit":{"sha":forge_branches_head}}]))
                }),
            )
            .route(
                &format!("/repos/{REPOSITORY}/compare/{{comparison}}"),
                get(|| async { Json(json!({"status":"behind"})) }),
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    service.callback = address;
    let project_checkout = service.fixture().checkout.clone();
    let host_project = service.fixture().host_project.clone();
    let report_checkout =
        nucleus_work::checkout_path(service.storage.work().path(), REPOSITORY, "report-task");
    service
        .worktrees()
        .checkout(&project_checkout, REPOSITORY, "report-task")
        .unwrap()
        .allocate(&head)
        .unwrap();
    service.host = service.host.with_quiet_fixture_processes();
    service.host.fixture_held_shell(&json!({
        "kind": "snapshot",
        "snapshot": {
            "snapshotSequence": 1,
            "projects": [{"id": host_project, "workspaceRoot": project_checkout}],
            "threads": [{
                "id": "thread-report",
                "projectId": host_project,
                "worktreePath": report_checkout,
                "branch": "ns-report-task",
                "status": "completed",
                "latestRunId": "native-run",
                "activeRunId": null,
                "pendingRuntimeRequest": null,
            }]
        }
    }));

    let assets = home.path().join("board");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "Fixture Board").unwrap();
    std::fs::write(assets.join("app.js"), "").unwrap();
    let service = Arc::new(service);
    let api = router_with_board(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
        &assets,
    )
    .unwrap();
    let paired_request =
        |method, path: &str, credential: Option<&str>, cookie: Option<&str>, body: Body| {
            let mut builder = Request::builder()
                .method(method)
                .uri(path)
                .header(HOST, address.to_string())
                .header(ORIGIN, format!("http://{address}"))
                .header("x-nucleus-board", "1")
                .header("content-type", "application/json");
            if let Some(credential) = credential {
                builder = builder.header(AUTHORIZATION, format!("Bearer {credential}"));
            }
            if let Some(cookie) = cookie {
                builder = builder.header("cookie", cookie);
            }
            builder.body(body).unwrap()
        };
    let link = json_body(
        api.clone()
            .oneshot(paired_request(
                Method::POST,
                "/v1/board/link",
                Some(&hex::encode(BOARD_KEY)),
                None,
                Body::from("{}"),
            ))
            .await
            .unwrap(),
    )
    .await;
    let token = link["url"]
        .as_str()
        .unwrap()
        .split("#token=")
        .nth(1)
        .unwrap();
    let pair = api
        .clone()
        .oneshot(paired_request(
            Method::POST,
            "/api/engine/pair",
            Some(token),
            None,
            Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(pair.status(), StatusCode::NO_CONTENT);
    let cookie = pair.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    let board_call = |method, path: &str, body: Option<Value>| {
        let api = api.clone();
        let payload = body.map_or_else(Body::empty, |value| Body::from(value.to_string()));
        let req = paired_request(method, path, None, Some(&cookie), payload);
        async move { api.oneshot(req).await.unwrap() }
    };

    let lane_res = board_call(
        Method::PUT,
        "/api/engine/planning/fixture-product/lanes/delivery",
        Some(json!({"version":0,"title":"Delivery","aim":"Ship features","document":"## Steps"})),
    )
    .await;
    assert_eq!(lane_res.status(), StatusCode::OK);
    let plan_res = board_call(
        Method::PUT,
        "/api/engine/planning/fixture-product/plan",
        Some(json!({"version":0,"lanes":[{"key":"delivery","horizon":"now","doneWhen":"Outcomes show","statusNote":"Ready"}]})),
    )
    .await;
    assert_eq!(plan_res.status(), StatusCode::OK);

    // 1. Admit and finish a report-only task without a PR via the normal store & command path.
    let report_admit = board_call(
        Method::POST,
        "/api/engine/tasks",
        Some(json!({
            "repository": REPOSITORY,
            "id": "report-task",
            "reference": "R1",
            "brief": "---\nqueue:\n  complexity: low\n  lanes: [delivery]\n  reportOnly: true\n  notifyOriginOnCloseout: false\n---\n# Report-only fixture"
        })),
    )
    .await;
    assert_eq!(report_admit.status(), StatusCode::CREATED);
    let lane_doc = service
        .state
        .lock()
        .await
        .store
        .lane("fixture-product", "delivery")
        .unwrap()
        .unwrap();
    let lane_artifact = lane_doc.artifact();
    let report_start = crate::now_ms();
    let report_row = service.task("report-task").await.unwrap();
    let obs_report_work = Observation {
        forge: Observed::Known(Forge::Absent),
        host: Observed::Unknown,
        workspace: Observed::Known(nucleus_core::Workspace::Clean(head.clone())),
    };
    let mut working_report = report_row.task.clone();
    assert_eq!(
        working_report.reconcile(&obs_report_work),
        Action::Advance(Phase::Working)
    );
    let report_row = service
        .save(
            &report_row,
            working_report,
            &at_event("phase_reconciled", report_start.saturating_sub(4_000)),
        )
        .await
        .unwrap();
    let report_ready = Box::pin(run_routed_report(
        &service,
        report_row,
        &obs_report_work,
        "thread-report",
        ("claude-fixture", "claude-model-1"),
        (
            report_start.saturating_sub(3_000),
            report_start.saturating_sub(2_000),
            report_start.saturating_sub(1_000),
        ),
        (
            10,
            Report::ReportReady(nucleus_core::ReportDelivery {
                artifact: Some(nucleus_core::ReportArtifact {
                    key: lane_artifact.key.clone(),
                    version: lane_artifact.version,
                    digest: lane_artifact.digest.clone(),
                }),
                headline: Some("Audit complete".into()),
                summary: "No PR needed.".into(),
                head: Some(head.clone()),
            }),
        ),
    ))
    .await;
    assert_eq!(report_ready.task.phase(), Phase::ReportReady);
    let completed_report = board_call(
        Method::POST,
        "/api/engine/tasks/report-task/commands",
        Some(json!({
            "done": {
                "version": report_ready.version,
                "artifact": {
                    "key": lane_artifact.key,
                    "version": lane_artifact.version,
                    "digest": lane_artifact.digest,
                },
                "reason": "Report accepted"
            }
        })),
    )
    .await;
    assert_eq!(completed_report.status(), StatusCode::OK);
    assert_eq!(json_body(completed_report).await["phase"], "done");

    // 2. Admit a code task (starts with pullRequest: null in GET /api/engine/tasks), then run it to Done with a PR.
    let pr_admit = board_call(
        Method::POST,
        "/api/engine/tasks",
        Some(json!({
            "repository": REPOSITORY,
            "id": "merged-pr",
            "reference": "M1",
            "brief": "---\nqueue:\n  complexity: low\n  lanes: [delivery]\n---\n# Merged PR fixture"
        })),
    )
    .await;
    assert_eq!(pr_admit.status(), StatusCode::CREATED);
    let initial_list = json_body(board_call(Method::GET, "/api/engine/tasks", None).await).await;
    let queued_pr_row = initial_list
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["identity"]["id"] == "merged-pr")
        .unwrap();
    assert!(
        queued_pr_row["pullRequest"].is_null(),
        "queued task starts without a pull request"
    );

    let finish_base = crate::now_ms().saturating_add(10_000);
    let pr = PullRequest {
        url: PR.into(),
        head: head.clone(),
    };
    let pr_row = service.task("merged-pr").await.unwrap();
    let obs_pr_work = Observation {
        forge: Observed::Known(Forge::Absent),
        host: Observed::Unknown,
        workspace: Observed::Known(nucleus_core::Workspace::Clean(head.clone())),
    };
    let mut working_pr = pr_row.task.clone();
    assert_eq!(
        working_pr.reconcile(&obs_pr_work),
        Action::Advance(Phase::Working)
    );
    let pr_row = service
        .save(
            &pr_row,
            working_pr,
            &at_event("phase_reconciled", finish_base + 1_000),
        )
        .await
        .unwrap();
    let pr_row = Box::pin(run_routed_report(
        &service,
        pr_row,
        &obs_pr_work,
        "thread-w-pr",
        ("claude-fixture", "claude-model-1"),
        (
            finish_base + 2_000,
            finish_base + 3_000,
            finish_base + 4_000,
        ),
        (
            11,
            Report::Work(nucleus_core::WorkReport {
                pull_request: pr.clone(),
                code_changed: None,
                summary: Some("Implemented PR fixture".into()),
            }),
        ),
    ))
    .await;
    let obs_pr_review = Observation {
        forge: Observed::Known(Forge::Open {
            pr: pr.clone(),
            checks: CheckState::Ready,
        }),
        host: Observed::Known(Host::Retained {
            thread: "thread-r-pr".into(),
            state: RetainedThread::Queueable,
        }),
        workspace: Observed::Known(nucleus_core::Workspace::Clean(head.clone())),
    };
    let pr_row = Box::pin(run_routed_report(
        &service,
        pr_row,
        &obs_pr_review,
        "thread-r-pr",
        ("codex-fixture", "codex-model-1"),
        (
            finish_base + 5_000,
            finish_base + 6_000,
            finish_base + 7_000,
        ),
        (
            12,
            Report::Review {
                head: head.clone(),
                decision: Review::Approve,
                summary: "Approved".into(),
                finding_titles: Vec::new(),
                no_code_defect: false,
            },
        ),
    ))
    .await;
    let obs_merged = Observation {
        forge: Observed::Known(Forge::Merged {
            pr: pr.clone(),
            commit: head.clone(),
        }),
        host: Observed::Unknown,
        workspace: Observed::Known(nucleus_core::Workspace::Absent),
    };
    let mut closing_pr = pr_row.task.clone();
    assert_eq!(
        closing_pr.reconcile(&obs_merged),
        Action::Advance(Phase::Closing)
    );
    let mut merge_audit = at_event("phase_reconciled", finish_base + 8_000);
    crate::presentation::note_merge(&mut merge_audit, &obs_merged.forge);
    let pr_row = service
        .save(&pr_row, closing_pr, &merge_audit)
        .await
        .unwrap();
    let mut done_pr = pr_row.task.clone();
    assert!(done_pr.finish_close(&obs_merged));
    service
        .save(
            &pr_row,
            done_pr,
            &at_event("phase_reconciled", finish_base + 9_000),
        )
        .await
        .unwrap();

    // 3. Verify GET /api/engine/tasks serialized shape (twice to cover ListCard invalidation & cache reuse).
    for pass in 0..2 {
        let listed = json_body(board_call(Method::GET, "/api/engine/tasks", None).await).await;
        // The controller route and the service listing share one presentation,
        // so both must answer with exactly the same cards.
        let service_list = crate::web::task_list::list_for_service(
            &service,
            &crate::web::ControllerScope::default(),
            &Authority::Operator {
                actor: "fixture".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            listed,
            serde_json::to_value(&service_list).unwrap(),
            "controller and board list parity, pass {pass}"
        );
        let items = listed.as_array().expect("task list array");
        let merged = items
            .iter()
            .find(|row| row["identity"]["id"] == "merged-pr")
            .expect("merged-pr in list");
        assert_eq!(merged["phase"], "done", "pass {pass}");
        assert_eq!(merged["title"], "Merged PR fixture", "pass {pass}");
        assert_eq!(merged["lanes"], json!(["delivery"]), "pass {pass}");
        assert_eq!(
            merged["pullRequest"],
            json!({"url": PR, "head": head}),
            "pass {pass}"
        );
        let report = items
            .iter()
            .find(|row| row["identity"]["id"] == "report-task")
            .expect("report-task in list");
        assert_eq!(report["phase"], "done", "pass {pass}");
        assert_eq!(report["title"], "Report-only fixture", "pass {pass}");
        assert_eq!(report["lanes"], json!(["delivery"]), "pass {pass}");
        assert!(report["pullRequest"].is_null(), "pass {pass}");
        assert!(
            merged["lifecycle"]["finishedAtMs"].as_u64().unwrap()
                > report["lifecycle"]["finishedAtMs"].as_u64().unwrap(),
            "pass {pass}"
        );
    }

    // 4. Verify the built board renders the visible lane labels from GET /api/engine/tasks with no detail fetches.
    let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let output =
        run_mounted_board("test/support/mounted-lane-outcomes.mjs", address, &cookie).await;
    server.abort();
    forge_server.abort();
    assert!(
        output.status.success(),
        "mounted lane outcomes failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn board_age_survives_an_amendment_and_restart_only_baselines_the_wait() {
    let forge = || GitHub::new("unused-fixture-forge").unwrap();
    let (home, service) = fixture(forge());
    let assets = home.path().join("board");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "Fixture Board").unwrap();
    std::fs::write(assets.join("app.js"), "").unwrap();
    let settings = service.settings.clone();
    let project = service.fixture().clone();
    let service = Arc::new(service);
    let setup = |service| {
        router_with_board(
            service,
            [Controller {
                credential: BOARD_KEY,
                authority: Authority::Operator {
                    actor: "fixture".into(),
                },
            }],
            &assets,
        )
        .unwrap()
    };
    let api = setup(Arc::clone(&service));
    let cookie = pair_board(&api, &BOARD_KEY).await;
    let list = "/api/engine/tasks";
    let detail = "/api/engine/tasks/age";
    let next = "/api/engine/tasks/age/next";
    let admitted = json!({"repository":REPOSITORY, "id":"age","reference":"age","brief":"---\nqueue:\n  complexity: low\n---\n# Initial title"});
    let response = browser_request(&api, Method::POST, list, Some(&cookie), Some(&admitted)).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let queued = read_paired_task(&api, detail, &cookie).await;
    assert_eq!(queued["stateLabel"], "Queued");
    let created = &queued["createdAtMs"];
    assert!(created.is_u64());
    assert_eq!(&queued["stateSinceMs"], created);

    observe_task_wait(&service, WaitReason::Capacity).await;
    let since = 1_700_000_000_000_i64;
    service
        .state
        .lock()
        .await
        .store
        .record_board_entry("age", since)
        .unwrap();
    let capacity = read_paired_task(&api, list, &cookie).await[0].clone();
    assert_eq!(capacity["stateLabel"], "Waiting for a total slot (1/1)");
    assert_eq!(capacity["stateSinceMs"], since);

    let amend = json!({"amend": "---\nqueue:\n  complexity: low\n---\n# Renamed title"});
    let response = browser_request(
        &api,
        Method::POST,
        "/api/engine/tasks/age/commands",
        Some(&cookie),
        Some(&amend),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let changed = json_body(response).await;
    assert_eq!(changed["title"], "Renamed title");
    assert_eq!(changed["stateSinceMs"], since);
    assert!(
        service.host.host_calls().is_empty(),
        "board GETs do not read the host"
    );
    drop(api);
    drop(service);

    let reopened = Arc::new(reopen_fixture(&settings, &project, forge()));
    let api = setup(Arc::clone(&reopened));
    observe_task_wait(&reopened, WaitReason::Capacity).await;
    let recorded = reopened
        .state
        .lock()
        .await
        .store
        .board_times("age")
        .unwrap()
        .since;
    assert_eq!(
        recorded,
        u64::try_from(since).ok(),
        "restart did not write a clock"
    );

    for (path, array) in [(list, true), (detail, false), (next, false)] {
        let dto = read_paired_task(&api, path, &cookie).await;
        let view = if array { &dto[0] } else { &dto };
        assert_eq!(view["stateLabel"], capacity["stateLabel"], "{path}");
        assert!(
            view["stateSinceMs"].is_null(),
            "{path} has no verified entry"
        );
    }
    observe_task_wait(&reopened, WaitReason::ForgeUnknown).await;
    let changed = read_paired_task(&api, detail, &cookie).await;
    assert_eq!(changed["stateLabel"], "Queued · GitHub");
    assert_eq!(
        changed["lifecycle"]["steps"][0]["note"],
        changed["stateLabel"]
    );
    assert!(changed["stateSinceMs"].as_i64().unwrap() > since);
    assert_eq!(&changed["createdAtMs"], created);
}

#[tokio::test]
async fn operator_hold_keeps_its_state_entry_across_restart() {
    let forge = || GitHub::new("unused-fixture-forge").unwrap();
    let (_home, service) = registry_fixture(forge());
    let settings = service.settings.clone();
    let project = service.fixture().clone();
    seed_planner_task(&service, "held", "fixture-planner").await;
    let operator = Authority::Operator {
        actor: "fixture".into(),
    };
    service
        .command("held", &operator, Command::Hold("Wait for approval".into()))
        .await
        .unwrap();
    let api = settings_api(&Arc::new(service));
    let path = "/v1/tasks/held";
    let before = json_body(get_as(&api, path, &BOARD_KEY).await).await;
    assert_eq!(before["stateLabel"], "Queued · Tom");
    assert!(before["stateSinceMs"].is_u64());
    assert!(before["latestEventAtMs"].is_u64());
    drop(api);

    let reopened = Arc::new(reopen_fixture(&settings, &project, forge()));
    let after = json_body(get_as(&settings_api(&reopened), path, &BOARD_KEY).await).await;
    assert_eq!(after["stateLabel"], before["stateLabel"]);
    assert_eq!(after["stateSinceMs"], before["stateSinceMs"]);
    assert_eq!(after["latestEventAtMs"], before["latestEventAtMs"]);
}

#[tokio::test]
async fn a_cached_card_serves_its_revision_before_decoding_the_row() {
    let (home, service) = fixture(GitHub::new("unused-fixture-forge").unwrap());
    let assets = home.path().join("board");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "Fixture Board").unwrap();
    std::fs::write(assets.join("app.js"), "").unwrap();
    let service = Arc::new(service);
    let api = router_with_board(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
        &assets,
    )
    .unwrap();
    let cookie = pair_board(&api, &BOARD_KEY).await;
    let admitted = json!({"repository":REPOSITORY, "id":"cached", "reference":"C1", "brief":"---\nqueue:\n  complexity: low\n---\n# Cached revision"});
    let response = browser_request(
        &api,
        Method::POST,
        "/api/engine/tasks",
        Some(&cookie),
        Some(&admitted),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let first = read_paired_task(&api, "/api/engine/tasks", &cookie).await;
    assert_eq!(first[0]["title"], "Cached revision");

    // Damage the stored snapshot without moving the head the cache keys on.
    let db = rusqlite::Connection::open(service.storage.database().path().join("engine.sqlite"))
        .unwrap();
    db.execute("UPDATE tasks SET question='[1]' WHERE id='cached'", [])
        .unwrap();
    let second = read_paired_task(&api, "/api/engine/tasks", &cookie).await;
    assert_eq!(
        second, first,
        "an unchanged revision is served from the cached card, not decoded again"
    );

    // A version bump moves the head, so the row is decoded and reports the damage.
    db.execute(
        "UPDATE tasks SET version = version + 1 WHERE id='cached'",
        [],
    )
    .unwrap();
    let third = read_paired_task(&api, "/api/engine/tasks", &cookie).await;
    assert_eq!(third[0]["phase"], "error");
    assert_eq!(third[0]["title"], "Unreadable task");
}

#[tokio::test]
async fn board_cookie_survives_a_service_restart_and_operator_revocation() {
    use std::os::unix::fs::PermissionsExt;

    let forge = || GitHub::new("unused-fixture-forge").expect("fixture forge");
    let (home, service, _planner_host) = enrolled_fixture(forge()).await;
    let assets = home.path().join("board");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "Fixture Board").unwrap();
    std::fs::write(assets.join("app.js"), "").unwrap();
    let controllers = || {
        [
            Controller {
                credential: BOARD_KEY,
                authority: Authority::Operator {
                    actor: "operator".into(),
                },
            },
            planner_controller(PLANNER_KEY, "planner"),
        ]
    };
    let endpoint = service.host.endpoint().to_owned();
    let settings = service.settings.clone();
    let project = service.fixture().clone();
    let file = service.storage.database().path().join("web-sessions.json");
    let setup = |service| router_with_board(service, controllers(), &assets).unwrap();
    let api = setup(Arc::new(service));
    let cookie = pair_board(&api, &BOARD_KEY).await;
    assert_eq!(
        post_as(&api, "/v1/board/revoke", &PLANNER_KEY, &json!({}))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let cookie_secret = cookie.split_once('=').unwrap().1;
    let stored = std::fs::read_to_string(&file).unwrap();
    assert!(!stored.contains(cookie_secret));
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    drop(api);

    let reopen = || Arc::new(reopen_fixture_at(&settings, &project, forge(), &endpoint));
    let restarted = reopen();
    let api = setup(Arc::clone(&restarted));
    {
        let empty = json!({});
        let request = post_as(&api, "/v1/board/revoke", &PLANNER_KEY, &empty);
        assert_eq!(request.await.status(), StatusCode::FORBIDDEN);
    }
    let session_path = "/api/engine/session";
    let session = browser_request(&api, Method::GET, session_path, Some(&cookie), None).await;
    assert_eq!(json_body(session).await["canEditSettings"], true);
    let mut events = browser_request(&api, Method::GET, "/api/engine/events", Some(&cookie), None)
        .await
        .into_body()
        .into_data_stream();
    assert_event(&mut events, &["event: refresh"]).await;
    assert_eq!(
        json_body(post_as(&api, "/v1/board/revoke", &BOARD_KEY, &json!({})).await).await["revoked"],
        1
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), events.next())
            .await
            .unwrap()
            .is_none()
    );
    drop(events);
    drop(api);
    drop(restarted);
    let api = setup(reopen());
    let revoked = browser_request(&api, Method::GET, session_path, Some(&cookie), None).await;
    assert_eq!(revoked.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn board_pairing_at_capacity_reclaims_the_least_recently_used_device() {
    let forge = || GitHub::new("unused-fixture-forge").expect("fixture forge");
    let (home, service) = registry_fixture(forge());
    let assets = home.path().join("board");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "Fixture Board").unwrap();
    std::fs::write(assets.join("app.js"), "").unwrap();
    let controllers = [Controller {
        credential: BOARD_KEY,
        authority: Authority::Operator {
            actor: "operator".into(),
        },
    }];
    let service = Arc::new(service);
    let api = router_with_board(service.clone(), controllers, &assets).unwrap();
    service
        .board
        .get()
        .unwrap()
        .set_session_limit_for_test(PAIRING_CAPACITY);
    let session_path = "/api/engine/session";
    let mut cookies = Vec::new();
    for _ in 0..PAIRING_CAPACITY {
        cookies.push(pair_board(&api, &BOARD_KEY).await);
    }
    // Device 1 opens an event stream first, then every other device is used
    // again. Device 1 is therefore the least recently used device at capacity.
    let mut idle_events = browser_request(
        &api,
        Method::GET,
        "/api/engine/events",
        Some(cookies[1].as_str()),
        None,
    )
    .await
    .into_body()
    .into_data_stream();
    assert_event(&mut idle_events, &["event: refresh"]).await;
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    for (index, cookie) in cookies.iter().enumerate().filter(|(index, _)| *index != 1) {
        let used = browser_request(&api, Method::GET, session_path, Some(cookie), None).await;
        assert_eq!(used.status(), StatusCode::OK, "device {index}");
    }

    let fresh = pair_board(&api, &BOARD_KEY).await;

    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), idle_events.next())
            .await
            .unwrap()
            .is_none()
    );
    let fresh_session = browser_request(&api, Method::GET, session_path, Some(&fresh), None).await;
    assert_eq!(fresh_session.status(), StatusCode::OK);
    let recent = browser_request(
        &api,
        Method::GET,
        session_path,
        Some(cookies[0].as_str()),
        None,
    )
    .await;
    assert_eq!(recent.status(), StatusCode::OK);
    let evicted = browser_request(
        &api,
        Method::GET,
        session_path,
        Some(cookies[1].as_str()),
        None,
    )
    .await;
    assert_eq!(evicted.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn planner_extend_via_http_raises_the_exhausted_allowance_once() {
    let (_root, mut service, _planner_host) =
        enrolled_fixture(GitHub::new("unused").unwrap()).await;
    let (host, _, _, native) = planner_roster_fixture("planner", "other").await;
    service.host = host;
    let (asked, limit) = exhaust_legacy_allowance(&service).await;
    let mut assigned = asked.task.clone();
    let notice =
        T3::prepare_notice("planner".into(), "notice".into(), "Extend the allowance?").unwrap();
    assert!(assigned.bind_question_delivery(notice));
    service
        .save(&asked, assigned, &event("question_delivery"))
        .await
        .unwrap();
    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [
            planner_controller(PLANNER_KEY, "planner"),
            Controller {
                credential: BOARD_KEY,
                authority: Authority::Operator {
                    actor: "board".into(),
                },
            },
        ],
    );
    let next = "/v1/tasks/legacy/next";
    let commands = "/v1/tasks/legacy/commands";
    let before = json_body(get_as(&api, next, &BOARD_KEY).await).await;
    assert_eq!(before["allowance"]["exhausted"], true);
    assert_eq!(before["allowance"]["limitMs"], 2 * limit);
    let answer = json!({"answer":"extend"});
    assert_eq!(
        post_json(&api, commands, &PLANNER_KEY, &answer).await,
        StatusCode::OK
    );
    let after = json_body(get_as(&api, next, &BOARD_KEY).await).await;
    let used_before = before["allowance"]["usedMs"].as_u64().unwrap();
    let extended_limit = after["allowance"]["limitMs"].as_u64().unwrap();
    assert!(used_before >= 2 * limit + 1_000);
    assert!(
        extended_limit >= used_before + limit,
        "new limit {extended_limit}, used {used_before}"
    );
    assert_eq!(after["allowance"]["exhausted"], false);
    assert!(after["question"].is_null());
    assert!(
        !post_as(&api, commands, &PLANNER_KEY, &answer)
            .await
            .status()
            .is_success()
    );
    let row = service.task("legacy").await.unwrap();
    assert!(
        row.task.run().is_some(),
        "the unsent reservation still belongs to the task"
    );
    let store = nucleus_store::Store::open(&service.storage).unwrap();
    let restored = store
        .allowance("legacy")
        .unwrap()
        .view(&row.task, store.allowance_elapsed().unwrap());
    assert_eq!(restored.limit_ms, extended_limit);
    assert!(!restored.exhausted);
    native.abort();
}

#[tokio::test]
async fn board_detail_serves_full_transcript_and_per_step_times_without_t3_calls() {
    let (_home, mut service) =
        registry_fixture(GitHub::new("unused-forge-fixture").expect("client"));
    let (host, native) = crate::tests::native_fixture(|_| {
        panic!("reading task detail must not call T3");
    })
    .await;
    service.host = host;
    let head1 = service.fixture().start.clone();
    let head2 = nucleus_core::Head::try_from("b".repeat(40)).unwrap();
    let (row, pr1) = Box::pin(start_full_cycle_task(&service, head1)).await;
    Box::pin(finish_full_cycle_task(&service, row, pr1, head2)).await;

    let service = Arc::new(service);
    let api = router(
        Arc::clone(&service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "board".into(),
            },
        }],
    );
    let detail = json_body(get_as(&api, "/v1/tasks/full-cycle", &BOARD_KEY).await).await;
    assert_full_cycle_detail(&detail);
    assert!(service.host.host_calls().is_empty());
    native.abort();
}

#[tokio::test]
async fn board_detail_serves_pre_1601_nulls_and_failure_outcomes() {
    let (_home, service) = registry_fixture(GitHub::new("unused-forge-fixture").expect("client"));
    let head = service.fixture().start.clone();
    Box::pin(seed_pre_1601_task(&service, &head)).await;
    Box::pin(seed_outcome_runs(&service, &head)).await;

    let api = router(
        Arc::new(service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "board".into(),
            },
        }],
    );

    let legacy_detail = json_body(get_as(&api, "/v1/tasks/pre-1601", &BOARD_KEY).await).await;
    let legacy_steps = legacy_detail["lifecycle"]["steps"].as_array().unwrap();
    assert_eq!(legacy_steps[0]["enteredAtMs"], 1_000);
    assert!(legacy_steps[0]["leftAtMs"].is_null());
    for step in &legacy_steps[1..=3] {
        assert!(step["enteredAtMs"].is_null());
        assert!(step["leftAtMs"].is_null());
    }
    assert!(legacy_steps[4]["enteredAtMs"].is_null());
    assert_eq!(legacy_steps[4]["leftAtMs"], 10_000);
    assert_eq!(
        legacy_detail["lifecycle"]["transcript"]["cards"][0]["endedAtMs"],
        10_000
    );

    let outcomes_detail = json_body(get_as(&api, "/v1/tasks/outcomes", &BOARD_KEY).await).await;
    let cards = outcomes_detail["lifecycle"]["transcript"]["cards"]
        .as_array()
        .unwrap();
    assert_eq!(cards.len(), 3);
    assert_eq!(cards[0]["outcome"]["kind"], "provider_limit");
    assert_eq!(cards[0]["outcome"]["group"], "shared");
    assert_eq!(cards[0]["outcome"]["reset_at_ms"], 90_000);
    assert_eq!(cards[0]["endedAtMs"], 25_000);
    assert_eq!(cards[1]["outcome"]["kind"], "question");
    assert_eq!(
        cards[1]["outcome"]["question"]["work"]["prompt"],
        "Which strategy?"
    );
    assert_eq!(cards[1]["endedAtMs"], 29_000);
    assert_eq!(cards[2]["outcome"]["kind"], "blocked");
    assert_eq!(cards[2]["endedAtMs"], 35_000);
}

#[tokio::test]
async fn acp_server_error_is_logged_with_timestamp() {
    use tower::ServiceExt as _;
    let app = Router::new()
        .route(
            "/v1/acp/inbox",
            axum::routing::get(|| async {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error": "fixture-1622-store-error"})),
                )
            }),
        )
        .layer(axum::middleware::from_fn(super::log_acp_error));
    let response = app
        .oneshot(Request::get("/v1/acp/inbox").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let lines = crate::diagnostics::TEST_LINES.lock().unwrap();
    let line = lines
        .iter()
        .find(|line| line.contains("fixture-1622-store-error"))
        .unwrap();
    assert!(line.contains("+00:00"));
    assert!(line.contains("route=/v1/acp/inbox status=503"));
    assert_eq!(line.lines().count(), 1);
}

#[tokio::test]
async fn a_retained_checkout_backs_off_to_a_long_cap_for_done_and_cancelled_tasks() {
    for phase in ["done", "cancelled"] {
        let (_home, mut service) = registry_fixture(GitHub::new("fixture").expect("client"));
        service.set_fixture_acp_provider("fixture-acp");
        let (done, _) = fixture_at_done(&service).await;
        let id = done.task.identity().id.clone();
        service
            .command(
                &id,
                &Authority::Operator {
                    actor: "fixture".into(),
                },
                Command::Release,
            )
            .await
            .expect("release hold");
        let current = service.task(&id).await.unwrap();
        let mut stored = serde_json::to_value(&current.task).unwrap();
        stored["phase"] = json!(phase);
        let row = service
            .save(
                &current,
                serde_json::from_value(stored).unwrap(),
                &event("fixture_finished"),
            )
            .await
            .unwrap();
        let (native, _archive) = empty_archive_fixture(1).await;
        service.host = native.with_quiet_fixture_processes();
        service.host.use_held_shell();
        let (forge, readable, _, _, server) = serve_merged_forge(&service.fixture().start).await;
        readable.store(true, Ordering::Relaxed);
        service.forge = forge;
        let draft = {
            let work = service.worktrees();
            let project = service.fixture();
            let identity = row.task.identity();
            let checkout = work
                .checkout(&project.checkout, &identity.repository, &identity.id)
                .unwrap();
            checkout.allocate(&project.start).unwrap();
            checkout.path().join("unfinished-draft")
        };
        hold_archived_workspace(&service, &row.task, draft.parent().unwrap());
        std::fs::write(&draft, "keep this draft").unwrap();
        let mut cause = String::new();

        for expected in [3, 6, 12, 24, 48, 96, 192, 384, 600, 600] {
            let result = service.archive_done(&row).await;
            assert!(
                matches!(result, Err(ServiceError::CheckoutRetained(_))),
                "{phase}: {result:?}"
            );
            assert_delay(settle_pass(&service, &id, &result).await, expected);
            cause = result.unwrap_err().to_string();
        }
        let service = Arc::new(service);
        let api = settings_api(&service);
        let view = json_body(get_as(&api, &format!("/v1/tasks/{id}"), &BOARD_KEY).await).await;
        assert_eq!(view["phase"], phase);
        assert_eq!(view["wait"], "stopping", "{phase}");
        assert_eq!(view["waitDetail"], cause.as_str(), "{phase}");
        assert!(cause.contains("Inspect its local changes"), "{cause}");
        {
            // The periodic scan finds the row and must keep the later deadline.
            let mut state = service.state.lock().await;
            let due = state.schedule.due(&id).unwrap();
            let crate::State {
                schedule,
                store,
                capacity_waiters,
                ..
            } = &mut *state;
            schedule.seed(store, tokio::time::Instant::now(), capacity_waiters);
            assert_eq!(schedule.due(&id), Some(due), "{phase}");
        }
        if phase == "done" {
            // A retirement which succeeds forgets the earlier failures.
            std::fs::remove_file(&draft).unwrap();
            let result = service.archive_done(&row).await;
            assert_eq!(result.as_ref().unwrap(), &Action::Nothing);
            service
                .schedule_result(&row, &result, crate::schedule::Priority::Closeout)
                .await
                .unwrap();
            let mut state = service.state.lock().await;
            assert_eq!(state.schedule.back_off(&id), crate::schedule::RETRY);
        }
        server.abort();
    }
}

#[tokio::test]
async fn an_unmapped_error_shows_its_cause_backs_off_and_accepts_recheck() {
    let (_home, mut service) = registry_fixture(GitHub::new("fixture").expect("client"));
    service.set_fixture_acp_provider("fixture-acp");
    let project = service.fixture().clone();
    let (reserved, _, _) =
        crate::tests::reservation("wrong-branch", nucleus_core::Entry::Brief, &project.start);
    let task = Task::new(reserved.identity().clone(), "Fixture".into(), None);
    {
        let mut state = service.state.lock().await;
        state.settings.profiles = Some(Arc::new(nucleus_store::Profiles::default()));
        state
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
    }
    let id = "wrong-branch";
    crate::tests::git(&project.checkout, &["switch", "-c", "other"]);
    let route = service.project_for(task.identity()).await.unwrap();
    let operator = Authority::Operator {
        actor: "fixture".into(),
    };

    for expected in [3, 6, 12] {
        let error = service
            .verify_route(task.identity(), &route)
            .await
            .expect_err("the registered checkout left its base branch");
        let delay = settle_pass(&service, id, &Err(error)).await;
        assert_delay(delay, expected);
    }
    let service = Arc::new(service);
    let api = settings_api(&service);
    let view = json_body(get_as(&api, &format!("/v1/tasks/{id}"), &BOARD_KEY).await).await;
    assert_eq!(view["wait"], "engine_blocked");
    assert_eq!(view["stateLabel"], "Queued · blocked");
    let cause = view["waitDetail"].as_str().unwrap();
    assert!(
        cause.contains("base branch") && cause.ends_with("Use Recheck after the repair."),
        "{cause}"
    );

    let version = service.task(id).await.unwrap().version;
    service
        .recheck(id, version, &operator, None, &ControllerScope::default())
        .await
        .unwrap();
    assert!(service.state.lock().await.schedule.due(id).unwrap() <= tokio::time::Instant::now());
    let error = service
        .verify_route(task.identity(), &route)
        .await
        .unwrap_err();
    assert_delay(settle_pass(&service, id, &Err(error)).await, 3);

    // A cancelled task keeps the cause of a closeout which fails the same way.
    service
        .command(id, &operator, Command::Cancel)
        .await
        .unwrap();
    for expected in [3, 6] {
        let error = service
            .verify_route(task.identity(), &route)
            .await
            .unwrap_err();
        assert_delay(settle_pass(&service, id, &Err(error)).await, expected);
    }
    let view = json_body(get_as(&api, &format!("/v1/tasks/{id}"), &BOARD_KEY).await).await;
    assert_eq!(view["phase"], "cancelled");
    assert_eq!(view["wait"], "stopping");
    let cause = view["waitDetail"].as_str().unwrap();
    assert!(cause.contains("base branch"), "{cause}");
}

#[tokio::test]
async fn board_pair_code_pairs_device_with_issuer_authority_and_revokes() {
    let (_home, _service, api, _planner_host) = board_pair_fixture().await;
    assert_eq!(
        browser_request(&api, Method::POST, "/api/engine/pair/code", None, None)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let operator = pair_board(&api, &BOARD_KEY).await;
    let planner = pair_board(&api, &PLANNER_KEY).await;

    let code = issue_pair_code(&api, &operator).await;
    assert_eq!(code.len(), 9);
    assert_eq!(code.as_bytes()[4], b'-');
    let redeemed = redeem_code(&api, &code.replace('-', "").to_lowercase()).await;
    assert_eq!(redeemed.status(), StatusCode::NO_CONTENT);
    let set_cookie = redeemed.headers()["set-cookie"].to_str().expect("cookie");
    assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Strict"));
    let device_cookie = set_cookie.split(';').next().expect("cookie").to_owned();
    let session = json_body(
        browser_request(
            &api,
            Method::GET,
            "/api/engine/session",
            Some(&device_cookie),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(session["canEditSettings"], true);
    assert_eq!(
        redeem_code(&api, &code).await.status(),
        StatusCode::UNAUTHORIZED
    );

    let first = issue_pair_code(&api, &operator).await;
    let second = issue_pair_code(&api, &planner).await;
    assert_eq!(
        redeem_code(&api, &first).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let redeemed_planner = redeem_code(&api, &second).await;
    assert_eq!(redeemed_planner.status(), StatusCode::NO_CONTENT);
    let planner_device = redeemed_planner.headers()["set-cookie"]
        .to_str()
        .expect("planner cookie")
        .split(';')
        .next()
        .expect("cookie")
        .to_owned();
    let planner_session = json_body(
        browser_request(
            &api,
            Method::GET,
            "/api/engine/session",
            Some(&planner_device),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(planner_session["canEditSettings"], false);

    assert_eq!(
        post_as(&api, "/v1/board/revoke", &BOARD_KEY, &json!({}))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        browser_request(
            &api,
            Method::GET,
            "/api/engine/session",
            Some(&device_cookie),
            None,
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
}

const PLANNER_REVOKE: &str = "/v1/planner/board/revoke";
const PLANNER_ACTIONS: &str = "/v1/planner/actions";

async fn revoke_revision(api: &Router) -> Value {
    let response = get_as(api, PLANNER_REVOKE, &PLANNER_KEY).await;
    assert_eq!(response.status(), StatusCode::OK);
    json_body(response).await["revision"].clone()
}

async fn assert_board_session(api: &Router, cookie: &str, status: StatusCode) {
    let session =
        browser_request(api, Method::GET, "/api/engine/session", Some(cookie), None).await;
    assert_eq!(session.status(), status);
}

#[tokio::test]
async fn planner_board_revocation_clears_pairings_and_audits_once() {
    use std::time::Duration;

    let (_home, service, api, _planner_host) = board_pair_fixture().await;
    let operator = pair_board(&api, &BOARD_KEY).await;
    let planner = pair_board(&api, &PLANNER_KEY).await;
    let before_code = revoke_revision(&api).await;
    let code = issue_pair_code(&api, &planner).await;
    let link = json_body(post_as(&api, "/v1/board/link", &BOARD_KEY, &json!({})).await).await;
    let pending_token = link["url"]
        .as_str()
        .unwrap()
        .split_once("#token=")
        .unwrap()
        .1;
    let mut events = browser_request(
        &api,
        Method::GET,
        "/api/engine/events",
        Some(&operator),
        None,
    )
    .await
    .into_body()
    .into_data_stream();
    assert_event(&mut events, &["event: refresh"]).await;

    let revoke = |revision| json!({"revision": revision, "reason": "  Operator asked to disconnect every device.  "});
    let stale = post_as(&api, PLANNER_REVOKE, &PLANNER_KEY, &revoke(before_code)).await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert_eq!(
        json_body(get_as(&api, PLANNER_ACTIONS, &BOARD_KEY).await).await,
        json!([])
    );

    let revision = revoke_revision(&api).await;
    let request = revoke(revision.clone());
    let first_at = now_ms();
    let (first, second) = tokio::join!(
        post_as(&api, PLANNER_REVOKE, &PLANNER_KEY, &request),
        post_as(&api, PLANNER_REVOKE, &PLANNER_KEY, &request),
    );
    let (applied, replay) = if first.status() == StatusCode::OK {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(applied.status(), StatusCode::OK);
    assert_eq!(json_body(applied).await, json!({"revoked": 4}));
    assert_eq!(replay.status(), StatusCode::CONFLICT);
    for cookie in [&operator, &planner] {
        assert_board_session(&api, cookie, StatusCode::UNAUTHORIZED).await;
    }
    assert_eq!(
        redeem_code(&api, &code).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let pair = Request::post("/api/engine/pair")
        .header(HOST, LOCAL_HOST)
        .header("x-nucleus-board", "1")
        .header(AUTHORIZATION, format!("Bearer {pending_token}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        api.clone().oneshot(pair).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(1), events.next())
            .await
            .unwrap()
            .is_none()
    );
    let file = service.storage.database().path().join("web-sessions.json");
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(file).unwrap()).unwrap(),
        json!({})
    );

    let new_device = pair_board(&api, &BOARD_KEY).await;
    assert_eq!(
        post_as(&api, PLANNER_REVOKE, &PLANNER_KEY, &request)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_board_session(&api, &new_device, StatusCode::OK).await;
    let audit = json_body(get_as(&api, PLANNER_ACTIONS, &BOARD_KEY).await).await;
    let [record] = audit.as_array().unwrap().as_slice() else {
        panic!("one revocation record")
    };
    assert!(record["id"].as_i64().unwrap() > 0);
    assert!(record["atMs"].as_u64().unwrap() >= first_at);
    assert_eq!(
        record,
        &json!({
            "id": record["id"], "atMs": record["atMs"], "actor": "planner",
            "action": "board.revoke", "target": "board", "change": {"revision": revision},
            "reason": "Operator asked to disconnect every device.", "outcome": "applied",
        })
    );
}

#[tokio::test]
async fn planner_board_revocation_requires_a_trusted_caller_and_reason() {
    let (_home, _service, api, _planner_host) = board_pair_fixture().await;
    let cookie = pair_board(&api, &PLANNER_KEY).await;
    let revision = revoke_revision(&api).await;
    let valid = json!({"revision": revision, "reason": "Operator instruction"});
    for (key, expected) in [
        (&BOARD_KEY, StatusCode::FORBIDDEN),
        (&[1; 32], StatusCode::UNAUTHORIZED),
    ] {
        assert_eq!(
            post_as(&api, PLANNER_REVOKE, key, &valid).await.status(),
            expected
        );
    }
    assert_eq!(
        browser_request(
            &api,
            Method::POST,
            PLANNER_REVOKE,
            Some(&cookie),
            Some(&valid)
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    for invalid in [
        json!({"revision": revision}),
        json!({"revision": revision, "reason": " \t\n "}),
        json!({"revision": revision, "reason": "é".repeat(4001)}),
        json!({"revision": revision, "reason": "Operator instruction", "actor": "injected"}),
    ] {
        assert_eq!(
            post_as(&api, PLANNER_REVOKE, &PLANNER_KEY, &invalid)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(revoke_revision(&api).await, revision);
    assert_eq!(
        json_body(get_as(&api, PLANNER_ACTIONS, &BOARD_KEY).await).await,
        json!([])
    );
    assert_board_session(&api, &cookie, StatusCode::OK).await;
}

#[tokio::test]
async fn planner_board_revocation_rechecks_proof_after_admission() {
    use std::time::Duration;

    let (_home, service, api, _planner_host) = board_pair_fixture().await;
    let cookie = pair_board(&api, &BOARD_KEY).await;
    let revision = revoke_revision(&api).await;
    let payload = json!({"revision": revision, "reason": "Operator instruction"});
    let (admitted, entered_body) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    let body = Body::from_stream(futures_util::stream::once(async move {
        admitted.send(()).unwrap();
        wait.await.unwrap();
        Ok::<_, std::convert::Infallible>(payload.to_string())
    }));
    let request = Request::post(PLANNER_REVOKE)
        .header(HOST, LOCAL_HOST)
        .header(
            AUTHORIZATION,
            format!("Bearer {}", hex::encode(PLANNER_KEY)),
        )
        .header("x-nucleus-t3-caller", "planner")
        .header("content-type", "application/json")
        .body(body)
        .unwrap();
    let reply = tokio::spawn(api.clone().oneshot(request));
    tokio::time::timeout(Duration::from_secs(1), entered_body)
        .await
        .unwrap()
        .unwrap();
    let archived = json!({
        "kind": "thread.updated", "sequence": 17,
        "thread": {"id": "planner", "projectId": "local-fixture", "archivedAt": "2026-11-23T18:10:00Z"},
    });
    service.host.fixture_shell_delta(&archived);
    service
        .wake_from_host(nucleus_hosts::ThreadHint::fixture(&archived).unwrap())
        .await;
    resume.send(()).unwrap();
    assert_eq!(
        reply.await.unwrap().unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        json_body(get_as(&api, PLANNER_ACTIONS, &BOARD_KEY).await).await,
        json!([])
    );
    assert_board_session(&api, &cookie, StatusCode::OK).await;
}

#[tokio::test]
async fn planner_board_revocation_requires_both_audit_writes() {
    let (_home, service, api, _planner_host) = board_pair_fixture().await;
    let cookie = pair_board(&api, &BOARD_KEY).await;
    let directory = service.storage.database().path();
    let database = rusqlite::Connection::open(directory.join("engine.sqlite")).unwrap();
    let file = directory.join("web-sessions.json");
    let request =
        json!({"revision": revoke_revision(&api).await, "reason": "Operator instruction"});

    database
        .execute_batch(
            "CREATE TRIGGER fail_intent BEFORE INSERT ON planner_actions
         BEGIN SELECT RAISE(ABORT, 'injected intent failure'); END;",
        )
        .unwrap();
    let first = post_as(&api, PLANNER_REVOKE, &PLANNER_KEY, &request).await;
    assert_eq!(first.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        json_body(get_as(&api, PLANNER_ACTIONS, &BOARD_KEY).await).await,
        json!([])
    );
    assert_board_session(&api, &cookie, StatusCode::OK).await;

    database.execute_batch("DROP TRIGGER fail_intent;").unwrap();
    let original = file.with_extension("backup");
    std::fs::rename(&file, &original).unwrap();
    std::fs::create_dir(&file).unwrap();
    let refused = post_as(&api, PLANNER_REVOKE, &PLANNER_KEY, &request).await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    std::fs::remove_dir(&file).unwrap();
    std::fs::rename(original, &file).unwrap();
    assert_board_session(&api, &cookie, StatusCode::OK).await;

    database
        .execute_batch(
            "CREATE TRIGGER fail_outcome BEFORE UPDATE ON planner_actions
         BEGIN SELECT RAISE(ABORT, 'injected outcome failure'); END;",
        )
        .unwrap();
    let response = post_as(&api, PLANNER_REVOKE, &PLANNER_KEY, &request).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        json_body(response).await["error"]
            .as_str()
            .unwrap()
            .contains("audit outcome could not be recorded")
    );
    assert_board_session(&api, &cookie, StatusCode::UNAUTHORIZED).await;
    assert_eq!(
        post_as(&api, PLANNER_REVOKE, &PLANNER_KEY, &request)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let audit = json_body(get_as(&api, PLANNER_ACTIONS, &BOARD_KEY).await).await;
    let [write_failed, refused] = audit.as_array().unwrap().as_slice() else {
        panic!("two revocation records")
    };
    assert_eq!(write_failed["outcome"], "pending");
    assert_eq!(refused["outcome"], "refused");
}

#[tokio::test]
async fn revoked_session_cannot_finish_issuing_a_pair_code() {
    let (_home, service, api, _planner_host) = board_pair_fixture().await;
    let cookie = pair_board(&api, &PLANNER_KEY).await;
    let code = browser_request(
        &api,
        Method::POST,
        "/api/engine/pair/code",
        Some(&cookie),
        None,
    );
    tokio::pin!(code);
    // The browser middleware has read the session and is waiting to recheck
    // its planner proof. An operator revocation can run while that lock is held.
    let held = service.state.lock().await;
    assert!(futures_util::poll!(&mut code).is_pending());
    let revoked = post_as(&api, "/v1/board/revoke", &BOARD_KEY, &json!({})).await;
    assert_eq!(revoked.status(), StatusCode::OK);
    drop(held);
    assert_eq!(code.await.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn board_pair_code_burns_after_five_wrong_attempts_and_expires() {
    let (_home, service, api, _planner_host) = board_pair_fixture().await;
    let operator = pair_board(&api, &BOARD_KEY).await;

    let burned = issue_pair_code(&api, &operator).await;
    for _ in 0..5 {
        assert_eq!(
            redeem_code(&api, "AAAA-AAAA").await.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        redeem_code(&api, &burned).await.status(),
        StatusCode::UNAUTHORIZED
    );

    let expiring = issue_pair_code(&api, &operator).await;
    service
        .board
        .get()
        .expect("board")
        .expire_pair_code_for_test();
    assert_eq!(
        redeem_code(&api, &expiring).await.status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn board_pair_code_redeem_enforces_host_origin_and_board_header() {
    let (_home, _service, api, _planner_host) = board_pair_fixture().await;
    let operator = pair_board(&api, &BOARD_KEY).await;
    let code = issue_pair_code(&api, &operator).await;
    let payload = json!({"code": code}).to_string();

    let bad_host = api
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/engine/pair/redeem")
                .header(HOST, "evil.example:9")
                .header(ORIGIN, "http://evil.example:9")
                .header("x-nucleus-board", "1")
                .header("content-type", "application/json")
                .body(Body::from(payload.clone()))
                .expect("bad host request"),
        )
        .await
        .expect("bad host response");
    assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);

    let bad_origin = api
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/engine/pair/redeem")
                .header(HOST, LOCAL_HOST)
                .header(ORIGIN, "http://127.0.0.1:10")
                .header("x-nucleus-board", "1")
                .header("content-type", "application/json")
                .body(Body::from(payload.clone()))
                .expect("bad origin request"),
        )
        .await
        .expect("bad origin response");
    assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

    let missing_header = api
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/engine/pair/redeem")
                .header(HOST, LOCAL_HOST)
                .header(ORIGIN, "http://127.0.0.1:9")
                .header("content-type", "application/json")
                .body(Body::from(payload))
                .expect("missing header request"),
        )
        .await
        .expect("missing header response");
    assert_eq!(missing_header.status(), StatusCode::UNAUTHORIZED);
}

async fn full_board_fixture() -> (
    tempfile::TempDir,
    Arc<Service>,
    Router,
    tokio::task::JoinHandle<()>,
    Vec<String>,
    BodyDataStream,
) {
    let (home, service, api, host) = board_pair_fixture().await;
    service
        .board
        .get()
        .unwrap()
        .set_session_limit_for_test(PAIRING_CAPACITY);
    let mut cookies = Vec::new();
    for _ in 0..PAIRING_CAPACITY {
        cookies.push(pair_board(&api, &BOARD_KEY).await);
    }
    let mut idle_events = browser_request(
        &api,
        Method::GET,
        "/api/engine/events",
        Some(cookies[1].as_str()),
        None,
    )
    .await
    .into_body()
    .into_data_stream();
    assert_event(&mut idle_events, &["event: refresh"]).await;
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    for (index, cookie) in cookies.iter().enumerate().filter(|(index, _)| *index != 1) {
        let used =
            browser_request(&api, Method::GET, "/api/engine/session", Some(cookie), None).await;
        assert_eq!(used.status(), StatusCode::OK, "device {index}");
    }
    (home, service, api, host, cookies, idle_events)
}

async fn pair_with_link(api: &Router) -> Response {
    let link = json_body(post_as(api, "/v1/board/link", &BOARD_KEY, &json!({})).await).await;
    let token = link["url"]
        .as_str()
        .expect("pairing link")
        .strip_prefix("http://127.0.0.1:9/#token=")
        .expect("token in fragment");
    api.clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/engine/pair")
                .header(HOST, LOCAL_HOST)
                .header(ORIGIN, "http://127.0.0.1:9")
                .header("x-nucleus-board", "1")
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .expect("pair request"),
        )
        .await
        .expect("pair response")
}

async fn assert_failed_pairing_response(response: Response) {
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        response
            .headers()
            .get(axum::http::header::SET_COOKIE)
            .is_none()
    );
    assert_eq!(
        json_body(response).await,
        json!({"error": "board unavailable"})
    );
}

#[tokio::test]
async fn board_pairing_failure_before_rename_leaves_sessions_and_streams_in_force() {
    let (_home, service, api, _planner_host, cookies, mut idle_events) = full_board_fixture().await;
    service.board.get().unwrap().flush_sessions_for_test().await;
    let file = service.storage.database().path().join("web-sessions.json");
    let code = issue_pair_code(&api, &cookies[0]).await;
    service.board.get().unwrap().flush_sessions_for_test().await;
    let before = std::fs::read(&file).unwrap();

    let backup = file.with_extension("backup");
    std::fs::rename(&file, &backup).unwrap();
    std::fs::create_dir(&file).unwrap();
    assert_failed_pairing_response(pair_with_link(&api).await).await;
    assert_failed_pairing_response(redeem_code(&api, &code).await).await;
    std::fs::remove_dir(&file).unwrap();
    std::fs::rename(backup, &file).unwrap();

    assert_eq!(std::fs::read(&file).unwrap(), before);
    service.settings_changes.send_replace(());
    assert_event(&mut idle_events, &["event: settings"]).await;
    assert_board_session(&api, &cookies[1], StatusCode::OK).await;
    assert_board_session(&api, &cookies[0], StatusCode::OK).await;
}

#[tokio::test]
async fn board_pairing_eviction_closes_stream_when_directory_sync_fails() {
    use std::time::Duration;

    let (_home, service, api, _planner_host, cookies, mut idle_events) = full_board_fixture().await;
    let file = service.storage.database().path().join("web-sessions.json");
    let before: serde_json::Map<String, Value> =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(before.len(), PAIRING_CAPACITY);

    service
        .board
        .get()
        .unwrap()
        .fail_directory_sync_for_test(true);
    assert_failed_pairing_response(pair_with_link(&api).await).await;

    assert!(
        tokio::time::timeout(Duration::from_secs(1), idle_events.next())
            .await
            .unwrap()
            .is_none()
    );
    assert_board_session(&api, &cookies[1], StatusCode::UNAUTHORIZED).await;
    assert_eq!(
        browser_request(
            &api,
            Method::GET,
            "/api/engine/events",
            Some(&cookies[1]),
            None
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_board_session(&api, &cookies[0], StatusCode::OK).await;
    let after: serde_json::Map<String, Value> =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(after.len(), PAIRING_CAPACITY);
    assert_ne!(
        after.keys().collect::<Vec<_>>(),
        before.keys().collect::<Vec<_>>()
    );

    let (_home, service, api, _planner_host, cookies, mut idle_events) = full_board_fixture().await;
    let code = issue_pair_code(&api, &cookies[0]).await;
    service
        .board
        .get()
        .unwrap()
        .fail_directory_sync_for_test(true);
    assert_failed_pairing_response(redeem_code(&api, &code).await).await;

    assert!(
        tokio::time::timeout(Duration::from_secs(1), idle_events.next())
            .await
            .unwrap()
            .is_none()
    );
    assert_board_session(&api, &cookies[1], StatusCode::UNAUTHORIZED).await;
    assert_eq!(
        browser_request(
            &api,
            Method::GET,
            "/api/engine/events",
            Some(&cookies[1]),
            None
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_board_session(&api, &cookies[0], StatusCode::OK).await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises two paired boards across refusal, stop delivery failure, and uncertain publication"
)]
async fn paired_boards_notify_when_a_dispatch_save_took_effect_before_returning_an_error() {
    use std::time::Duration;

    let (home, service, _planner_host) =
        enrolled_fixture(GitHub::new("fixture").expect("client")).await;
    let service = Arc::new(service);
    let assets = home.path().join("board");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "Board").unwrap();
    std::fs::write(assets.join("app.js"), "").unwrap();
    let api = router_with_board(
        Arc::clone(&service),
        [
            Controller {
                credential: BOARD_KEY,
                authority: Authority::Operator {
                    actor: "operator".into(),
                },
            },
            Controller {
                credential: PLANNER_KEY,
                authority: Authority::Planner {
                    actor: "planner".into(),
                },
            },
        ],
        &assets,
    )
    .unwrap();

    // Seed a live run that won't be due for an hour so Stop must wake it.
    {
        let head: nucleus_core::Head = "a".repeat(40).parse().unwrap();
        let (mut holder, _, _) = crate::tests::reservation("holder", Entry::Brief, &head);
        let instance = holder.run().unwrap().launch().instance.clone();
        holder.record_send(&instance, 1).unwrap();
        let later = tokio::time::Instant::now() + Duration::from_hours(1);
        let mut state = service.state.lock().await;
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

    let board_a = pair_board(&api, &BOARD_KEY).await;
    let board_b = pair_board(&api, &BOARD_KEY).await;
    let planner = pair_board(&api, &PLANNER_KEY).await;
    let mut events_a = browser_request(
        &api,
        Method::GET,
        "/api/engine/events",
        Some(&board_a),
        None,
    )
    .await
    .into_body()
    .into_data_stream();
    let mut events_b = browser_request(
        &api,
        Method::GET,
        "/api/engine/events",
        Some(&board_b),
        None,
    )
    .await
    .into_body()
    .into_data_stream();
    assert_event(&mut events_a, &["event: refresh"]).await;
    assert_event(&mut events_b, &["event: refresh"]).await;
    let storage_changes = service.storage_changes.subscribe();

    let path = "/api/engine/settings/dispatch";
    let initial = read_paired_task(&api, path, &board_a).await;

    // Pre-publication refusals (conflict, invalid, forbidden) keep both streams quiet.
    let mut invalid = json!({"revision": initial["revision"], "value": initial["value"]});
    invalid["value"]["totalSlots"] = json!(0);
    assert_eq!(
        browser_request(&api, Method::PUT, path, Some(&board_a), Some(&invalid))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let outdated = json!({"revision": "stale-rev", "value": initial["value"]});
    assert_eq!(
        browser_request(&api, Method::PUT, path, Some(&board_a), Some(&outdated))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        browser_request(
            &api,
            Method::PUT,
            path,
            Some(&planner),
            Some(&json!({"revision": initial["revision"], "value": initial["value"]})),
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    for stream in [&mut events_a, &mut events_b] {
        assert!(
            tokio::time::timeout(Duration::from_millis(100), stream.next())
                .await
                .is_err(),
            "pre-publication refusal must not wake paired boards"
        );
    }

    // Post-persistence Stop delivery error: save succeeds on disk and in state,
    // operator gets 503 (distinct from planner incomplete error), and BOTH boards wake.
    let db_path = service.storage.database().path().join("engine.sqlite");
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute_batch("ALTER TABLE tasks RENAME COLUMN run TO hidden_run")
        .unwrap();
    let mut stop = json!({"revision": initial["revision"], "value": initial["value"]});
    stop["value"]["mode"] = json!("stopped");
    let failed_stop = browser_request(&api, Method::PUT, path, Some(&board_a), Some(&stop)).await;
    assert_eq!(failed_stop.status(), StatusCode::SERVICE_UNAVAILABLE);
    let stop_error = json_body(failed_stop).await["error"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        !stop_error.starts_with("The change was saved, but Stop has not reached every run."),
        "operator error stays distinct from planner incomplete error: {stop_error}"
    );
    assert_event(&mut events_a, &["event: settings"]).await;
    assert_event(&mut events_b, &["event: settings"]).await;
    assert!(!storage_changes.has_changed().unwrap());

    let after_stop = read_paired_task(&api, path, &board_b).await;
    assert_eq!(after_stop["value"]["mode"], "stopped");
    assert_ne!(after_stop["revision"], initial["revision"]);
    assert!(service.state.lock().await.stop_owed);

    // Restore the column and confirm Stop delivery retry clears stop_owed and wakes the run.
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute_batch("ALTER TABLE tasks RENAME COLUMN hidden_run TO run")
        .unwrap();
    {
        let mut state = service.state.lock().await;
        state.deliver_stop().unwrap();
        assert!(!state.stop_owed);
        assert!(state.schedule.due("holder").expect("held run") <= tokio::time::Instant::now());
    }

    // Uncertain publication / recovery: file is replaced but directory sync fails.
    // Operator gets 503, in-memory state recovers the saved edit, and BOTH boards wake.
    service
        .unconfirmed_settings_saves
        .store(true, Ordering::Relaxed);
    let mut pause = json!({"revision": after_stop["revision"], "value": after_stop["value"]});
    pause["value"]["mode"] = json!("paused");
    pause["value"]["totalSlots"] = json!(12);
    let uncertain = browser_request(&api, Method::PUT, path, Some(&board_a), Some(&pause)).await;
    assert_eq!(uncertain.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_event(&mut events_a, &["event: settings"]).await;
    assert_event(&mut events_b, &["event: settings"]).await;
    assert!(!storage_changes.has_changed().unwrap());

    let recovered = read_paired_task(&api, path, &board_b).await;
    assert_eq!(recovered["value"]["mode"], "paused");
    assert_eq!(recovered["value"]["totalSlots"], 12);
    assert_ne!(recovered["revision"], after_stop["revision"]);
    let installed = service
        .state
        .lock()
        .await
        .settings
        .dispatch
        .clone()
        .unwrap();
    assert_eq!(installed.mode, nucleus_store::DispatchMode::Paused);
    assert_eq!(installed.total_slots, 12);
}

#[tokio::test]
async fn mounted_roadmap_tracks_native_lane_dispositions() {
    let (home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    service.callback = address;
    let assets = home.path().join("board");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "Fixture Board").unwrap();
    std::fs::write(assets.join("app.js"), "").unwrap();
    let api = router_with_board(
        Arc::new(service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
        &assets,
    )
    .unwrap();
    let request = |method, path: &str, token: Option<&str>| {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, address.to_string())
            .header(ORIGIN, format!("http://{address}"))
            .header("x-nucleus-board", "1")
            .header("content-type", "application/json");
        if let Some(token) = token {
            builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        builder.body(Body::from("{}")).unwrap()
    };
    let link = json_body(
        api.clone()
            .oneshot(request(
                Method::POST,
                "/v1/board/link",
                Some(&hex::encode(BOARD_KEY)),
            ))
            .await
            .unwrap(),
    )
    .await;
    let token = link["url"]
        .as_str()
        .unwrap()
        .split("#token=")
        .nth(1)
        .unwrap();
    let pair = api
        .clone()
        .oneshot(request(Method::POST, "/api/engine/pair", Some(token)))
        .await
        .unwrap();
    assert_eq!(pair.status(), StatusCode::NO_CONTENT);
    let cookie = pair.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let output = run_mounted_board(
        "test/support/mounted-finished-roadmap.mjs",
        address,
        &cookie,
    )
    .await;
    server.abort();
    assert!(
        output.status.success(),
        "mounted roadmap failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The report fixture's engine names `LOCAL_HOST` as its callback, and its helpers
/// send that host. A browser on a real listener sends its own port instead, so
/// the listener rewrites Host and Origin to the callback. The loopback guard
/// still runs on every board request.
async fn as_engine_callback(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    request
        .headers_mut()
        .insert(HOST, axum::http::HeaderValue::from_static(LOCAL_HOST));
    if request.headers().contains_key(ORIGIN) {
        let origin = format!("http://{LOCAL_HOST}");
        request
            .headers_mut()
            .insert(ORIGIN, axum::http::HeaderValue::from_str(&origin).unwrap());
    }
    next.run(request).await
}

#[tokio::test]
async fn mounted_report_session_accepts_the_exact_delivered_artifact() {
    let fixture = ReportFixture::new().await;
    fixture.admit().await;
    let turn = fixture.reserve().await;
    let written = fixture.write(&turn, 1, "slice 1").await;
    let delivered = written["artifact"].clone();
    let ready = fixture
        .deliver(&turn, &ReportTurn::report(&delivered, &fixture.head))
        .await;
    assert_eq!(ready.task.phase(), Phase::ReportReady);
    // Acceptance needs the retained worker in the shell, as a real worker is.
    fixture.observe_worker(&fixture.idle_worker());

    let output =
        run_mounted_report_board(&fixture, "test/support/mounted-report-session.mjs", None).await;
    assert!(
        output.status.success(),
        "mounted report session failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // The board sent the delivered artifact; the engine stored exactly that artifact.
    let accepted = fixture.service.task(REPORT_TASK).await.unwrap();
    assert_eq!(accepted.task.phase(), Phase::Done);
    let acceptance = accepted
        .task
        .report_task()
        .and_then(|report| report.acceptance.as_ref())
        .expect("the mounted session recorded an acceptance");
    assert_eq!(
        serde_json::to_value(&acceptance.artifact).unwrap(),
        delivered
    );
    assert_eq!(acceptance.version, ready.version);
    assert_eq!(acceptance.owner.reason, "Accepted from the mounted board");
    assert!(
        matches!(&acceptance.owner.authority, Authority::Operator { actor } if actor == "fixture")
    );
}

/// Serves the fixture's board on a real listener and runs one mounted driver
/// against it with the cookie a paired browser keeps. When `reconnect` is set, the
/// retained worker's shell returns to that frame as the board hears the first
/// refused command, so the board's next command meets a readable shell.
async fn run_mounted_report_board(
    fixture: &ReportFixture,
    script: &str,
    reconnect: Option<Value>,
) -> std::process::Output {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let assets = tempfile::tempdir().unwrap();
    std::fs::write(assets.path().join("index.html"), "Fixture Board").unwrap();
    std::fs::write(assets.path().join("app.js"), "").unwrap();
    let api = router_with_board(
        Arc::clone(&fixture.service),
        [Controller {
            credential: BOARD_KEY,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
        assets.path(),
    )
    .unwrap();
    let request = |method, path: &str, token: Option<&str>| {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, LOCAL_HOST)
            .header(ORIGIN, format!("http://{LOCAL_HOST}"))
            .header("x-nucleus-board", "1")
            .header("content-type", "application/json");
        if let Some(token) = token {
            builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        builder.body(Body::from("{}")).unwrap()
    };
    let link_response = api
        .clone()
        .oneshot(request(
            Method::POST,
            "/v1/board/link",
            Some(&hex::encode(BOARD_KEY)),
        ))
        .await
        .unwrap();
    let link_status = link_response.status();
    let link = json_body(link_response).await;
    assert_eq!(link_status, StatusCode::OK, "pairing link: {link}");
    let token = link["url"]
        .as_str()
        .unwrap()
        .split("#token=")
        .nth(1)
        .unwrap();
    let pair = api
        .clone()
        .oneshot(request(Method::POST, "/api/engine/pair", Some(token)))
        .await
        .unwrap();
    assert_eq!(pair.status(), StatusCode::NO_CONTENT);
    let cookie = pair.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let board = api.layer(axum::middleware::from_fn(as_engine_callback));
    let board = match reconnect {
        None => board,
        Some(shell) => {
            let service = Arc::clone(&fixture.service);
            let refused = Arc::new(AtomicBool::new(false));
            board.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let (service, shell, refused) =
                        (Arc::clone(&service), shell.clone(), Arc::clone(&refused));
                    async move {
                        let is_command = request.uri().path().ends_with("/commands");
                        let response = next.run(request).await;
                        if is_command
                            && response.status() == StatusCode::SERVICE_UNAVAILABLE
                            && !refused.swap(true, Ordering::Relaxed)
                        {
                            service.host.fixture_held_shell(&shell);
                        }
                        response
                    }
                },
            ))
        }
    };
    let server = tokio::spawn(async move { axum::serve(listener, board).await.unwrap() });
    let output = run_mounted_board(script, address, &cookie).await;
    server.abort();
    output
}

#[tokio::test]
async fn mounted_report_session_refuses_an_unknown_shell_then_accepts_after_it_reconnects() {
    let fixture = ReportFixture::new().await;
    fixture.admit().await;
    let turn = fixture.reserve().await;
    let written = fixture.write(&turn, 1, "slice 1").await;
    let delivered = written["artifact"].clone();
    let ready = fixture
        .deliver(&turn, &ReportTurn::report(&delivered, &fixture.head))
        .await;
    assert_eq!(ready.task.phase(), Phase::ReportReady);
    // The shell has lost the retained worker's turn state, so acceptance is refused.
    let idle = fixture.idle_worker();
    let mut unknown = idle.clone();
    unknown.as_object_mut().unwrap().remove("activeRunId");
    fixture.observe_worker(&unknown);

    let output = run_mounted_report_board(
        &fixture,
        "test/support/mounted-shell-refusal.mjs",
        Some(fixture.worker_shell(&idle)),
    )
    .await;
    assert!(
        output.status.success(),
        "mounted shell refusal failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // The retried acceptance is the one the engine stores, for the version on screen.
    let accepted = fixture.service.task(REPORT_TASK).await.unwrap();
    assert_eq!(accepted.task.phase(), Phase::Done);
    let acceptance = accepted
        .task
        .report_task()
        .and_then(|report| report.acceptance.as_ref())
        .expect("the retried acceptance was recorded");
    assert_eq!(
        serde_json::to_value(&acceptance.artifact).unwrap(),
        delivered
    );
    assert_eq!(acceptance.version, ready.version);
    assert_eq!(
        acceptance.owner.reason,
        "Accepted after the shell reconnected"
    );
}

#[tokio::test]
async fn board_session_use_does_not_block_async_workers_and_coalesces_writes() {
    use std::time::Duration;

    let (_home, service, api, _planner_host) = board_pair_fixture().await;
    let board = service.board.get().unwrap().clone();
    let hook = board.install_session_write_hook_for_test();
    let tokio_thread = std::thread::current().id();

    let cookie = pair_board(&api, &BOARD_KEY).await;
    let (entered_after_pair, _, sync_after_pair, threads_after_pair) = hook.snapshot();
    assert!(
        threads_after_pair
            .iter()
            .all(|thread| *thread != tokio_thread),
        "pairing write must run off the Tokio async worker thread"
    );

    hook.pause();
    tokio::time::sleep(Duration::from_millis(2)).await;
    let first = tokio::time::timeout(
        Duration::from_millis(500),
        browser_request(
            &api,
            Method::GET,
            "/api/engine/session",
            Some(&cookie),
            None,
        ),
    )
    .await
    .expect("non-renewing session check must not wait on disk");
    assert_eq!(first.status(), StatusCode::OK);
    assert!(
        hook.wait_entered(entered_after_pair + 1, Duration::from_secs(2))
            .await,
        "background flush should begin on a blocking thread"
    );

    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(2)).await;
        let response = tokio::time::timeout(
            Duration::from_millis(500),
            browser_request(
                &api,
                Method::GET,
                "/api/engine/session",
                Some(&cookie),
                None,
            ),
        )
        .await
        .expect("burst session checks must not wait on disk");
        assert_eq!(response.status(), StatusCode::OK);
    }

    hook.resume();
    board.flush_sessions_for_test().await;

    let (entered_final, completed_final, sync_final, threads_final) = hook.snapshot();
    let writes_for_six_uses = entered_final - entered_after_pair;
    assert!(
        writes_for_six_uses <= 2,
        "expected coalesced background writes (<= 2), got {writes_for_six_uses}"
    );
    assert_eq!(entered_final, completed_final);
    assert_eq!(
        sync_final, sync_after_pair,
        "non-renewing session touches must not fsync"
    );
    assert!(
        threads_final.iter().all(|thread| *thread != tokio_thread),
        "session writes must never run on the Tokio async worker thread"
    );

    let file = service.storage.database().path().join("web-sessions.json");
    let stored: serde_json::Map<String, Value> =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let session = stored.values().next().unwrap();
    assert!(session["lastUsedAt"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn board_session_renewal_persists_durably_off_async_worker() {
    let (_home, service, api, _planner_host) = board_pair_fixture().await;
    let board = service.board.get().unwrap().clone();
    let hook = board.install_session_write_hook_for_test();
    let tokio_thread = std::thread::current().id();

    let cookie = pair_board(&api, &BOARD_KEY).await;
    let file = service.storage.database().path().join("web-sessions.json");
    let now = crate::now_ms();
    // Age the session so its remaining lifetime is within the 1-day renewal window.
    board.age_session_for_test(&cookie, now + 60_000).await;
    let (_, _, sync_before, _) = hook.snapshot();

    let backup = file.with_extension("backup");
    std::fs::rename(&file, &backup).unwrap();
    std::fs::create_dir(&file).unwrap();
    let failed = browser_request(
        &api,
        Method::GET,
        "/api/engine/session",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        failed
            .headers()
            .get(axum::http::header::SET_COOKIE)
            .is_none()
    );
    std::fs::remove_dir(&file).unwrap();
    std::fs::rename(backup, &file).unwrap();

    let renewed = browser_request(
        &api,
        Method::GET,
        "/api/engine/session",
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(renewed.status(), StatusCode::OK);
    assert!(
        renewed
            .headers()
            .get(axum::http::header::SET_COOKIE)
            .is_some()
    );

    let (_, _, sync_after, threads_after) = hook.snapshot();
    // Both the failed renewal attempt (pre-rename error) and the successful
    // renewal invoked durable sync writes off the async worker thread.
    assert_eq!(sync_after, sync_before + 2);
    assert!(
        threads_after.iter().all(|thread| *thread != tokio_thread),
        "durable session renewal must run off the Tokio async worker thread"
    );

    let stored: serde_json::Map<String, Value> =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let session = stored.values().next().unwrap();
    assert!(
        session["expiresAt"].as_u64().unwrap() > now + 29 * 24 * 60 * 60 * 1000,
        "renewed expiry must be persisted before returning Set-Cookie"
    );
}

#[tokio::test]
async fn board_pair_and_code_expiring_while_session_write_stalls_are_rejected() {
    use std::time::Duration;

    let (_home, service, api, _planner_host) = board_pair_fixture().await;
    let board = service.board.get().unwrap().clone();
    let cookie = pair_board(&api, &BOARD_KEY).await;
    let link = json_body(post_as(&api, "/v1/board/link", &BOARD_KEY, &json!({})).await).await;
    let token = link["url"]
        .as_str()
        .unwrap()
        .strip_prefix("http://127.0.0.1:9/#token=")
        .unwrap();
    let code = issue_pair_code(&api, &cookie).await;
    board.flush_sessions_for_test().await;
    let hook = board.install_session_write_hook_for_test();
    let (entered_before, _, _, _) = hook.snapshot();
    hook.pause();
    let write_task = tokio::spawn({
        let board = board.clone();
        let cookie = cookie.clone();
        async move {
            board
                .age_session_for_test(&cookie, crate::now_ms() + 60_000)
                .await;
        }
    });
    assert!(
        hook.wait_entered(entered_before + 1, Duration::from_secs(2))
            .await
    );

    let pair = api.clone().oneshot(
        Request::builder()
            .method(Method::POST)
            .uri("/api/engine/pair")
            .header(HOST, LOCAL_HOST)
            .header(ORIGIN, "http://127.0.0.1:9")
            .header("x-nucleus-board", "1")
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    );
    let redeem = redeem_code(&api, &code);
    tokio::pin!(pair, redeem);
    assert!(futures_util::poll!(&mut pair).is_pending());
    assert!(futures_util::poll!(&mut redeem).is_pending());
    board.expire_pair_links_for_test();
    board.expire_pair_code_for_test();
    hook.resume();
    write_task.await.unwrap();

    for response in [pair.await.unwrap(), redeem.await] {
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(
            response
                .headers()
                .get(axum::http::header::SET_COOKIE)
                .is_none()
        );
    }
}

#[tokio::test]
async fn board_pair_and_code_redemption_do_not_survive_concurrent_revocation() {
    use std::time::Duration;

    let (_home, service, api, _planner_host) = board_pair_fixture().await;
    let board = service.board.get().unwrap().clone();
    let hook = board.install_session_write_hook_for_test();
    let file = service.storage.database().path().join("web-sessions.json");

    let cookie = pair_board(&api, &BOARD_KEY).await;
    let link = json_body(post_as(&api, "/v1/board/link", &BOARD_KEY, &json!({})).await).await;
    let token = link["url"]
        .as_str()
        .unwrap()
        .strip_prefix("http://127.0.0.1:9/#token=")
        .unwrap()
        .to_owned();
    let code = issue_pair_code(&api, &cookie).await;
    board.flush_sessions_for_test().await;

    let (entered_before, _, _, _) = hook.snapshot();
    hook.pause();
    let revoke_task = tokio::spawn({
        let api = api.clone();
        async move { post_as(&api, "/v1/board/revoke", &BOARD_KEY, &json!({})).await }
    });
    assert!(
        hook.wait_entered(entered_before + 1, Duration::from_secs(2))
            .await,
        "revocation should hold session_disk while writing"
    );

    let pair_task = tokio::spawn({
        let api = api.clone();
        async move {
            api.oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/engine/pair")
                    .header(HOST, LOCAL_HOST)
                    .header(ORIGIN, "http://127.0.0.1:9")
                    .header("x-nucleus-board", "1")
                    .header(AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    });
    let code_task = tokio::spawn({
        let api = api.clone();
        async move { redeem_code(&api, &code).await }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;

    hook.resume();
    assert_eq!(revoke_task.await.unwrap().status(), StatusCode::OK);
    let pair_response = pair_task.await.unwrap();
    assert_eq!(pair_response.status(), StatusCode::UNAUTHORIZED);
    assert!(
        pair_response
            .headers()
            .get(axum::http::header::SET_COOKIE)
            .is_none()
    );
    let code_response = code_task.await.unwrap();
    assert_eq!(code_response.status(), StatusCode::UNAUTHORIZED);
    assert!(
        code_response
            .headers()
            .get(axum::http::header::SET_COOKIE)
            .is_none()
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap(),
        json!({})
    );
}

#[tokio::test]
async fn board_revocation_finishes_after_request_is_dropped() {
    use std::time::Duration;
    let (_home, service, api, _planner_host) = board_pair_fixture().await;
    let board = service.board.get().unwrap().clone();
    let cookie = pair_board(&api, &BOARD_KEY).await;
    let hook = board.install_session_write_hook_for_test();
    let (entered, _, _, _) = hook.snapshot();
    hook.pause();
    let request = tokio::spawn({
        let api = api.clone();
        async move { post_as(&api, "/v1/board/revoke", &BOARD_KEY, &json!({})).await }
    });
    assert!(hook.wait_entered(entered + 1, Duration::from_secs(2)).await);
    request.abort();
    let _ = request.await;
    hook.resume();
    // Taking the same disk lock waits for the detached revocation to commit.
    board.flush_sessions_for_test().await;
    let response =
        browser_request(&api, Method::GET, "/api/engine/tasks", Some(&cookie), None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn planner_cannot_manage_mcp_tokens() {
    let (_home, _service, api, _planner_host) = board_pair_fixture().await;
    let path = "/v1/settings/mcp-tokens";
    let response = get_as(&api, path, &PLANNER_KEY).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(response).await["error"],
        "MCP token management requires an operator"
    );
    let response = post_as(&api, path, &PLANNER_KEY, &json!({"name":"fixture"})).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = post_as(
        &api,
        "/v1/settings/mcp-tokens/fixture/revoke",
        &PLANNER_KEY,
        &json!({}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}
