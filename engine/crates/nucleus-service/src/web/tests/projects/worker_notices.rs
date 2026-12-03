use super::*;

const TASK: &str = "notice-task";
const TEXT: &str = "The synthetic dependency refused the job.";

struct NoticeCase {
    registry: Registry,
    ticket: crate::ReportTicket,
    alpha: String,
    beta: String,
}

impl NoticeCase {
    async fn new() -> Self {
        let registry = registry().await;
        registry.enroll("alpha-planner").await;
        registry.enroll("beta-planner").await;
        let (alpha, beta) = planner_projects(&registry).await;
        let service = &registry.service;
        let settings = &service.settings;
        let before = settings.read::<nucleus_store::Projects>().unwrap();
        let (saved, _) = settings
            .edit(&before.revision, |all: &mut nucleus_store::Projects| {
                let projects = &mut all.projects;
                projects.get_mut(&beta).unwrap().name = "Exact T3 Beta".into();
                let mut unbound = projects[&beta].clone();
                unbound.name = "Unbound project".into();
                unbound.repositories.clear();
                projects.insert("unbound".into(), unbound);
                Ok(())
            })
            .unwrap();
        service.state.lock().await.settings.projects = Some(saved.value);
        let admission = caller_request(
                &registry.api,
                Method::POST,
                "/v1/planning/tasks",
                "alpha-planner",
                json!({
                    "id": TASK,
                    "brief": "---\nqueue:\n  complexity: low\n  mergeHold: true\n  mergeHoldReason: PRIVATE HOLD\n  workerNoticeProjects: [Exact T3 Beta, unbound]\n---\nPRIVATE BRIEF",
                }),
            )
            .await;
        assert_eq!(
            admission.status(),
            StatusCode::CREATED,
            "{}",
            json_body(admission).await
        );
        let row = service.task(TASK).await.unwrap();
        assert_eq!(
            row.task
                .brief()
                .worker_notice_projects
                .iter()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([beta.as_str(), "unbound"])
        );
        let mut task = row.task.clone();
        let head = "a".repeat(40).parse().unwrap();
        let observation = Observation {
            forge: Observed::Known(Forge::Absent),
            host: Observed::Unknown,
            workspace: Observed::Known(Workspace::Clean(head)),
        };
        let _ = task.reconcile(&observation);
        let credential = task
            .reserve_grouped_launch(
                &observation,
                LaunchInputs {
                    scratch: None,
                    thread: "worker-thread".into(),
                    started_at: 1,
                    input: "PRIVATE RUN INPUT".into(),
                },
                &[3; 32],
                None,
                "fixture-group".into(),
            )
            .unwrap();
        let instance = task.run().unwrap().launch().instance.clone();
        task.record_send(&instance, 1).unwrap();
        service.save(&row, task, &event("fixture")).await.unwrap();
        Self {
            registry,
            ticket: crate::ReportTicket {
                endpoint: format!("http://{LOCAL_HOST}"),
                task: TASK.into(),
                instance,
                credential: *credential.as_bytes(),
            },
            alpha,
            beta,
        }
    }

    async fn request(&self, to: Value, text: &str) -> Response {
        post_as(
            &self.registry.api,
            &format!("/v1/runs/{TASK}/{}/notice", self.ticket.instance),
            &self.ticket.credential,
            &json!({"to": to, "text": text}),
        )
        .await
    }

    // The scoped CLI suite exercises the binary with an HTTP fixture on every run.
    // An explicit binary path also runs this complete service and T3 fixture through it.
    async fn send(&self, project: &str) -> Value {
        let Some(cli) = std::env::var_os("NUCLEUS_TEST_WORKER_NOTICE_CLI") else {
            let response = self.request(json!(project), TEXT).await;
            assert_eq!(response.status(), StatusCode::OK);
            return json_body(response).await;
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        // The reusable registry fixture's HTTP authority is fixed at LOCAL_HOST.
        let api = self
            .registry
            .api
            .clone()
            .layer(axum::middleware::map_request(
                |mut request: Request<Body>| async move {
                    request
                        .headers_mut()
                        .insert(HOST, LOCAL_HOST.parse().unwrap());
                    request
                },
            ));
        let mut server = NativeServer(tokio::spawn(async move {
            axum::serve(listener, api).await.unwrap();
        }));
        let file = tempfile::NamedTempFile::new_in(self.registry.home.path()).unwrap();
        serde_json::to_writer(
            &file,
            &crate::ReportTicket {
                endpoint: format!("http://{endpoint}"),
                task: self.ticket.task.clone(),
                instance: self.ticket.instance.clone(),
                credential: self.ticket.credential,
            },
        )
        .unwrap();
        let output = tokio::process::Command::new(cli)
            .args(["worker-notice", project, TEXT])
            .env("NUCLEUS_TICKET", file.path())
            .env_remove("NUCLEUS_ENGINE_CONTROL_KEY")
            .env_remove("NUCLEUS_ENGINE_T3_CALLER_KEY")
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        server.0.abort();
        let _ = (&mut server.0).await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

#[tokio::test]
async fn worker_notice_reaches_the_claimed_planner_once_and_keeps_the_report_route() {
    let case = NoticeCase::new().await;
    let registry = &case.registry;
    let service = &registry.service;
    let before = service.task(TASK).await.unwrap();
    assert_eq!(
        caller_request(
            &registry.api,
            Method::POST,
            "/v1/planning/claim",
            "beta-planner",
            json!({})
        )
        .await
        .status(),
        StatusCode::OK
    );
    let first = case.send("Exact T3 Beta").await;
    let receipt = &first["deliveries"][0];
    assert_eq!(receipt["status"], "queued");
    assert_eq!(receipt["to"], case.beta);
    assert_eq!(receipt["fromProject"], case.alpha);
    assert_eq!(case.send(&case.beta).await, first);
    let queued = service
        .state
        .lock()
        .await
        .store
        .next_tell()
        .unwrap()
        .unwrap();
    registry.advance_tell().await.unwrap();
    registry.notices.lock().unwrap().started = true;
    registry.advance_tell().await.unwrap();
    let replay = case.send(&case.beta).await;
    assert_eq!(replay["deliveries"][0]["messageId"], receipt["messageId"]);
    assert_eq!(replay["deliveries"][0]["status"], "delivered");
    let reopened = nucleus_store::Store::open(&service.storage).unwrap();
    let durable = reopened
        .tell_replay(&queued.request_key, i64::MAX)
        .unwrap()
        .unwrap();
    assert_eq!(durable.deliveries[0].id, queued.id);
    let handle = {
        let fixture = registry.notices.lock().unwrap();
        assert_eq!(fixture.sends.len(), 1);
        assert!(fixture.launches.is_empty());
        let send = &fixture.sends[0];
        assert_eq!(send["threadId"], "beta-planner");
        let text = send["text"].as_str().unwrap();
        assert!(text.contains(&format!(
            "Worker notice for {} (task {TASK}, run {})\n\n{TEXT}",
            before.reference(),
            case.ticket.instance
        )));
        assert!(!text.contains("PRIVATE"));
        text.split("Reply: nucleus reply ")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned()
    };
    assert_eq!(service.task(TASK).await.unwrap(), before);
    let response = registry
        .tell(
            "beta-planner",
            json!({"reply": handle}),
            "Planner follow-up",
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    registry.advance_tell().await.unwrap();
    assert_eq!(
        registry.notices.lock().unwrap().sends[1]["threadId"],
        "alpha-planner"
    );

    let report = json!({"question": {"prompt": "Continue the fixture?", "options": ["A", "B"]}});
    let path = format!("/v1/runs/{TASK}/{}/report", case.ticket.instance);
    assert_eq!(
        post_json(&registry.api, &path, &case.ticket.credential, &report).await,
        StatusCode::NO_CONTENT
    );
    assert!(
        service
            .task(TASK)
            .await
            .unwrap()
            .task
            .run()
            .unwrap()
            .report()
            .is_some()
    );
}

#[tokio::test]
async fn worker_notice_pins_destinations_and_limits_new_admissions() {
    let case = NoticeCase::new().await;
    {
        let mut state = case.registry.service.state.lock().await;
        let projects = &mut state.settings.projects.as_mut().unwrap().projects;
        projects.get_mut(&case.beta).unwrap().name = "Renamed dependency".into();
        projects.get_mut(&case.alpha).unwrap().name = "Exact T3 Beta".into();
    }
    for to in [
        json!("Exact T3 Beta"),
        json!("all"),
        json!([&case.beta]),
        json!({"reply": "r12345678"}),
    ] {
        assert_eq!(case.request(to, TEXT).await.status(), StatusCode::FORBIDDEN);
    }
    let unavailable = case.request(json!("unbound"), TEXT).await;
    assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        json_body(unavailable).await["error"],
        "Destination planner is unavailable. Nothing was queued."
    );
    assert_eq!(
        case.request(json!(&case.beta), &"x".repeat(4001))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let first = case.send("Renamed dependency").await;
    for message in ["Second notice", "Third notice"] {
        assert_eq!(
            case.request(json!(&case.beta), message).await.status(),
            StatusCode::OK
        );
    }
    assert_eq!(
        case.request(json!(&case.beta), "Fourth notice")
            .await
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(case.send(&case.beta).await, first);
    assert!(case.registry.notices.lock().unwrap().launches.is_empty());
}

#[tokio::test]
async fn worker_notice_replays_the_receipt_after_destination_archival_and_removal() {
    let case = NoticeCase::new().await;
    let first = case.send(&case.beta).await;
    assert_eq!(first["deliveries"][0]["status"], "queued");

    for removed in [false, true] {
        {
            let mut state = case.registry.service.state.lock().await;
            let projects = &mut state.settings.projects.as_mut().unwrap().projects;
            if removed {
                projects.remove(&case.beta).unwrap();
            } else {
                projects.get_mut(&case.beta).unwrap().archived = true;
            }
        }
        assert_eq!(case.send(&case.beta).await, first);
        let response = case.request(json!(&case.beta), "A new notice").await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            json_body(response).await["error"],
            "Destination planner is unavailable. Nothing was queued."
        );
    }
    assert!(case.registry.notices.lock().unwrap().sends.is_empty());
}

#[tokio::test]
async fn worker_notice_requires_the_current_worker_ticket() {
    let case = NoticeCase::new().await;
    let service = &case.registry.service;
    let head = "a".repeat(40).parse().unwrap();
    let (worker, worker_key, _) = reservation("other-worker", Entry::Brief, &head);
    let (mut reviewer, reviewer_key, _) = reservation("reviewer", Entry::ReviewEntry, &head);
    reviewer.set_worker_notice_projects(vec![case.beta.clone()]);
    for task in [&worker, &reviewer] {
        seed_task(service, task).await;
    }
    let api = &case.registry.api;
    let body = json!({"to": case.beta, "text": TEXT});
    assert_eq!(
        post_json(api, TELL, &case.ticket.credential, &body).await,
        StatusCode::UNAUTHORIZED
    );
    let post = |task, instance, key| {
        let path = format!("/v1/runs/{task}/{instance}/notice");
        let body = &body;
        async move { post_json(api, &path, key, body).await }
    };
    let instance = case.ticket.instance.as_str();
    let key = &case.ticket.credential;
    assert_eq!(
        post(TASK, instance, &BOARD_KEY).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(TASK, instance, worker_key.as_bytes()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post("other-worker", instance, key).await,
        StatusCode::UNAUTHORIZED
    );
    let other = &worker.run().unwrap().launch().instance;
    assert_eq!(
        post("other-worker", other, worker_key.as_bytes()).await,
        StatusCode::FORBIDDEN
    );
    let review = &reviewer.run().unwrap().launch().instance;
    assert_eq!(
        post("reviewer", review, reviewer_key.as_bytes()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(TASK, "task-notice-task-run-2", key).await,
        StatusCode::UNAUTHORIZED
    );

    let row = service.task(TASK).await.unwrap();
    let mut revoked = row.task.clone();
    revoked.revoke_run();
    service
        .save(&row, revoked, &event("fixture"))
        .await
        .unwrap();
    assert_eq!(post(TASK, instance, key).await, StatusCode::UNAUTHORIZED);
    assert!(
        service
            .state
            .lock()
            .await
            .store
            .next_tell()
            .unwrap()
            .is_none()
    );
}
