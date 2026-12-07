use super::*;

const TASK: &str = "papercut-task";
const REVIEW_TASK: &str = "papercut-review-task";
const TITLE: &str = "Unrelated test helper drops line endings";
const DESCRIPTION: &str = "Observed outside this task while running local checks.";

struct PapercutCase {
    registry: Registry,
    alpha: String,
    beta: String,
    worker_ticket: crate::ReportTicket,
    reviewer_ticket: crate::ReportTicket,
}

impl PapercutCase {
    async fn new() -> Self {
        let registry = registry().await;
        registry.enroll("alpha-planner").await;
        registry.enroll("beta-planner").await;
        let (alpha, beta) = planner_projects(&registry).await;
        let service = &registry.service;

        let admission = caller_request(
            &registry.api,
            Method::POST,
            "/v1/planning/tasks",
            "alpha-planner",
            json!({
                "id": TASK,
                "brief": "---\nqueue:\n  complexity: low\n---\n# Alpha fixture task",
            }),
        )
        .await;
        assert_eq!(admission.status(), StatusCode::CREATED);

        let row = service.task(TASK).await.unwrap();
        let mut task = row.task.clone();
        let head: Head = "a".repeat(40).parse().unwrap();
        let observation = Observation {
            forge: Observed::Known(Forge::Absent),
            host: Observed::Unknown,
            workspace: Observed::Known(Workspace::Clean(head.clone())),
        };
        let _ = task.reconcile(&observation);
        let worker_credential = task
            .reserve_grouped_launch(
                &observation,
                LaunchInputs {
                    scratch: None,
                    thread: "worker-thread".into(),
                    started_at: 1,
                    input: "Worker input".into(),
                },
                &[4; 32],
                None,
                "fixture-group".into(),
            )
            .unwrap();
        let worker_instance = task.run().unwrap().launch().instance.clone();
        task.record_send(&worker_instance, 1).unwrap();
        service.save(&row, task, &event("fixture")).await.unwrap();

        let (mut review_task, review_key, _) = reservation(REVIEW_TASK, Entry::ReviewEntry, &head);
        let reviewer_instance = review_task.run().unwrap().launch().instance.clone();
        review_task.record_send(&reviewer_instance, 2).unwrap();
        seed_task(service, &review_task).await;

        Self {
            registry,
            alpha,
            beta,
            worker_ticket: crate::ReportTicket {
                endpoint: format!("http://{LOCAL_HOST}"),
                task: TASK.into(),
                instance: worker_instance,
                credential: *worker_credential.as_bytes(),
            },
            reviewer_ticket: crate::ReportTicket {
                endpoint: format!("http://{LOCAL_HOST}"),
                task: REVIEW_TASK.into(),
                instance: reviewer_instance,
                credential: *review_key.as_bytes(),
            },
        }
    }

    async fn post_ticket(&self, ticket: &crate::ReportTicket, payload: &Value) -> Response {
        post_as(
            &self.registry.api,
            &format!("/v1/runs/{}/{}/papercut", ticket.task, ticket.instance),
            &ticket.credential,
            payload,
        )
        .await
    }

    async fn planner_get(&self, path: &str, actor: &str) -> Value {
        json_body(caller_request(&self.registry.api, Method::GET, path, actor, Value::Null).await)
            .await
    }
}

fn ticket_with(
    base: &crate::ReportTicket,
    task: &str,
    instance: &str,
    credential: [u8; 32],
) -> crate::ReportTicket {
    crate::ReportTicket {
        endpoint: base.endpoint.clone(),
        task: task.into(),
        instance: instance.into(),
        credential,
    }
}

#[tokio::test]
async fn worker_and_reviewer_file_papercuts_in_their_project_with_source_and_idempotency() {
    let case = PapercutCase::new().await;
    let service = &case.registry.service;
    let expected_task_ref = service.task(TASK).await.unwrap().reference().into_owned();

    let created = case
        .post_ticket(
            &case.worker_ticket,
            &json!({"title": TITLE, "body": DESCRIPTION}),
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created_json = json_body(created).await;
    assert_eq!(created_json["kind"], "papercut");
    assert_eq!(created_json["title"], TITLE);
    assert_eq!(created_json["body"], DESCRIPTION);
    assert_eq!(created_json["state"], "open");
    assert_eq!(created_json["sourceTask"], expected_task_ref);
    assert_eq!(created_json["sourceRole"], "worker");
    assert_eq!(
        created_json["authorLabel"],
        format!("{expected_task_ref} worker")
    );

    let retry = case
        .post_ticket(
            &case.worker_ticket,
            &json!({"title": TITLE, "body": DESCRIPTION}),
        )
        .await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(json_body(retry).await, created_json);

    let expected_review_ref = service
        .task(REVIEW_TASK)
        .await
        .unwrap()
        .reference()
        .into_owned();
    let review_created = case
        .post_ticket(
            &case.reviewer_ticket,
            &json!({"title": "Missing failure test", "body": "Reviewer spotted a gap elsewhere."}),
        )
        .await;
    assert_eq!(review_created.status(), StatusCode::CREATED);
    let review_json = json_body(review_created).await;
    assert_eq!(review_json["sourceTask"], expected_review_ref);
    assert_eq!(review_json["sourceRole"], "reviewer");
    assert_eq!(
        review_json["authorLabel"],
        format!("{expected_review_ref} reviewer")
    );

    let alpha_items = case
        .planner_get(
            &format!("/v1/planning/{}/items", case.alpha),
            "alpha-planner",
        )
        .await;
    assert_eq!(alpha_items.as_array().unwrap().len(), 2);

    let item_id = created_json["id"].as_str().unwrap();
    let history = case
        .planner_get(
            &format!("/v1/planning/{}/history/item/{item_id}", case.alpha),
            "alpha-planner",
        )
        .await;
    assert_eq!(
        history[0]["actorLabel"],
        format!("{expected_task_ref} worker")
    );

    let beta_items = case
        .planner_get(&format!("/v1/planning/{}/items", case.beta), "beta-planner")
        .await;
    assert!(beta_items.as_array().unwrap().is_empty());

    // Replay still returns the existing item even after archival; new filings are refused.
    {
        let mut state = service.state.lock().await;
        let projects = &mut state.settings.projects.as_mut().unwrap().projects;
        projects.get_mut(&case.alpha).unwrap().archived = true;
    }
    let replay_archived = case
        .post_ticket(
            &case.worker_ticket,
            &json!({"title": TITLE, "body": DESCRIPTION}),
        )
        .await;
    assert_eq!(replay_archived.status(), StatusCode::OK);
    assert_eq!(json_body(replay_archived).await, created_json);

    let new_archived = case
        .post_ticket(
            &case.worker_ticket,
            &json!({"title": "New on archived", "body": "Refused"}),
        )
        .await;
    assert_eq!(new_archived.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn run_papercut_refuses_other_projects_leads_edits_promotion_and_invalid_tickets() {
    let case = PapercutCase::new().await;
    let api = &case.registry.api;
    let service = &case.registry.service;

    let created = case
        .post_ticket(
            &case.worker_ticket,
            &json!({"title": TITLE, "body": DESCRIPTION}),
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let item_id = json_body(created).await["id"].as_str().unwrap().to_owned();

    for bad_payload in [
        json!({"kind": "lead", "title": "Sneaky lead", "body": "Nope"}),
        json!({"project": case.beta, "title": "Cross project", "body": "Nope"}),
        json!({"lanes": ["ui"], "title": "With lane", "body": "Nope"}),
        json!({"title": "   ", "body": "Blank title"}),
    ] {
        let refused = case.post_ticket(&case.worker_ticket, &bad_payload).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{bad_payload}");
    }

    for (method, path, payload) in [
        (
            Method::POST,
            format!("/v1/planning/{}/items", case.beta),
            json!({"kind": "papercut", "title": "Other project", "body": "Nope"}),
        ),
        (
            Method::POST,
            format!("/v1/planning/{}/items", case.alpha),
            json!({"kind": "lead", "title": "Lead", "body": "Nope"}),
        ),
        (
            Method::PUT,
            format!("/v1/planning/{}/items/{item_id}", case.alpha),
            json!({"title": "Edited", "body": "Nope"}),
        ),
        (
            Method::POST,
            format!("/v1/planning/{}/items/{item_id}/promote", case.alpha),
            json!({"complexity": "low"}),
        ),
    ] {
        let resp = api
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header(HOST, LOCAL_HOST)
                    .header(
                        AUTHORIZATION,
                        format!("Bearer {}", hex::encode(case.worker_ticket.credential)),
                    )
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    let wt = &case.worker_ticket;
    for bad_ticket in [
        ticket_with(wt, TASK, &wt.instance, BOARD_KEY),
        ticket_with(wt, REVIEW_TASK, &wt.instance, wt.credential),
        ticket_with(wt, TASK, "task-papercut-task-run-99", wt.credential),
    ] {
        let resp = case
            .post_ticket(&bad_ticket, &json!({"title": "Bad", "body": "Body"}))
            .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    let row = service.task(TASK).await.unwrap();
    let mut revoked = row.task.clone();
    revoked.revoke_run();
    service
        .save(&row, revoked, &event("fixture"))
        .await
        .unwrap();
    let after_revoke = case
        .post_ticket(wt, &json!({"title": "After revoke", "body": "Nope"}))
        .await;
    assert_eq!(after_revoke.status(), StatusCode::UNAUTHORIZED);
}
