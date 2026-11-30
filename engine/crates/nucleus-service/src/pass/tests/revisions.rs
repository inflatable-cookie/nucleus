use axum::{
    body::{Body, to_bytes},
    http::Request,
    response::Response,
};
use nucleus_core::RetainedThread;
use nucleus_store::TaskAdmissionFacts;
use tower::ServiceExt;

use super::*;
use crate::tests::{create_fixture_commit, forge_pull, git, reserved_reviewer};

const OLD_DESCRIPTION: &str = "Validation is pending.";
const UPDATED_DESCRIPTION: &str = "Validation completed with the scoped regression test.";

#[derive(Clone, Copy)]
enum Revision {
    Proof,
    Description,
    NewHead,
    Contradiction,
}

impl Revision {
    fn assert_review(self, prompt: &str, summary: &str) {
        let same_head = !matches!(self, Self::NewHead);
        assert_eq!(prompt.contains("Worker report at the same head"), same_head);
        if same_head {
            assert!(prompt.contains(summary));
        }
        if matches!(self, Self::Description) {
            assert!(prompt.contains(&format!(
                "----- BEGIN PR DESCRIPTION -----\n{UPDATED_DESCRIPTION}\n----- END PR DESCRIPTION -----"
            )));
            assert!(!prompt.contains(OLD_DESCRIPTION));
        }
    }
}

async fn revision_forge(
    head: Arc<std::sync::Mutex<Head>>,
) -> (
    GitHub,
    Arc<std::sync::Mutex<&'static str>>,
    tokio::task::JoinHandle<()>,
) {
    let description = Arc::new(std::sync::Mutex::new(OLD_DESCRIPTION));
    let current = Arc::clone(&description);
    let pull_head = Arc::clone(&head);
    let router = Router::new()
        .route(
            &format!("/repos/{REPOSITORY}/pulls/1"),
            get(move || async move {
                let mut pull = forge_pull(&pull_head.lock().unwrap());
                pull["head"]["ref"] = json!("ns-revision");
                pull["body"] = json!(*current.lock().unwrap());
                Json(pull)
            }),
        )
        .route(
            "/graphql",
            post(move || async move { Json(forge_checks(&head.lock().unwrap())) }),
        );
    let (forge, server) = serve_forge(router).await;
    (forge, description, server)
}

async fn after_changes(service: &Service, head: &Head) -> (TaskRow, Observation) {
    let (mut task, key, mut observation) = reserved_reviewer("revision", head);
    let instance = task.run().unwrap().launch().instance.clone();
    task.record_send(&instance, 1).unwrap();
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(&task, &event("fixture"), TaskAdmissionFacts::default())
        .unwrap();
    service
        .report(
            "revision",
            &instance,
            key.as_bytes(),
            Report::Review {
                head: head.clone(),
                decision: Review::Changes,
                summary: "Address the outstanding review finding".into(),
                finding_titles: Vec::new(),
            },
        )
        .await
        .unwrap();
    observation.host = Observed::Known(Host::Current {
        instance,
        state: RunState::Ended,
    });
    let row = service.task("revision").await.unwrap();
    let action = decide(&row.task, &observation);
    assert_eq!(action, Action::Advance(Phase::Working));
    service.apply(&row, &observation, action).await.unwrap();
    (service.task("revision").await.unwrap(), observation)
}

#[expect(
    clippy::too_many_lines,
    reason = "one revision lifecycle verifies the resulting review"
)]
async fn revision(summary: &str, kind: Revision) {
    let (_home, mut service) = fixture(GitHub::new("unused-fixture").unwrap());
    let root = service.fixture().checkout.clone();
    let runs = Arc::new(std::sync::Mutex::new(
        crate::profiles::tests::NativeRuns::default(),
    ));
    let (host, native) = native_fixture(move |request| {
        crate::profiles::tests::native_response(request, &root, &mut runs.lock().unwrap())
    })
    .await;
    service.host = host;
    crate::profiles::tests::publish_parent_shell(&service).await;
    let reviewed_head = &service.fixture().start;
    let pushed_head = Arc::new(std::sync::Mutex::new(reviewed_head.clone()));
    let (forge, description, server) = revision_forge(Arc::clone(&pushed_head)).await;
    service.forge = forge;
    let service = Arc::new(service);
    let (row, mut observation) = after_changes(&service, reviewed_head).await;
    let worktrees = service.worktrees();
    let project = service.fixture();
    let checkout = worktrees
        .checkout(&project.checkout, &project.repository, "revision")
        .unwrap();
    checkout.allocate(reviewed_head).unwrap();
    let host = service.host.fixture_pass();
    observation.host = Observed::Known(Host::Retained {
        thread: "thread:revision".into(),
        state: RetainedThread::Queueable,
    });
    let Action::Launch { role, .. } = decide(&row.task, &observation) else {
        panic!("expected the retained worker to resume");
    };
    let first = Box::pin(service.reserve(&row, &checkout, observation.clone(), role, &host))
        .await
        .unwrap();
    if first == Action::Wait(WaitReason::Starting) {
        crate::profiles::tests::publish_parent_shell(&service).await;
        Box::pin(service.reserve(&row, &checkout, observation.clone(), role, &host))
            .await
            .unwrap();
    }
    let row = service.task("revision").await.unwrap();
    let head = if matches!(kind, Revision::NewHead) {
        std::fs::write(
            checkout.path().join("fix.rs"),
            "const FIXED: bool = true;\n",
        )
        .unwrap();
        git(checkout.path(), &["add", "fix.rs"]);
        create_fixture_commit(checkout.path(), "revision");
        git(checkout.path(), &["push", "origin", checkout.branch()]);
        git(checkout.path(), &["ls-remote", "origin", checkout.branch()])
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    } else {
        reviewed_head.clone()
    };
    *pushed_head.lock().unwrap() = head.clone();
    let pr = PullRequest {
        url: row.task.pull_request().unwrap().url.clone(),
        head: head.clone(),
    };
    if matches!(kind, Revision::Description) {
        let target = task_branches(&row.task, &checkout)
            .unwrap()
            .target(&pr.url)
            .unwrap();
        assert_eq!(
            service
                .forge
                .open_description(&target, reviewed_head)
                .await
                .unwrap()
                .as_deref(),
            Some(OLD_DESCRIPTION)
        );
        *description.lock().unwrap() = UPDATED_DESCRIPTION;
    }
    if let Some(instance) = report_revision(&service, &row, &pr, summary, kind).await {
        observation.host = Observed::Known(Host::Current {
            instance,
            state: RunState::Ended,
        });
        observation.workspace = Observed::Known(Workspace::Clean(head.clone()));
        let row = service.task("revision").await.unwrap();
        observation.forge =
            Observed::Known(service.read_forge(&row.task, &checkout).await.unwrap().0);
        let action = decide(&row.task, &observation);
        assert_eq!(action, Action::Advance(Phase::Reviewing));
        service.apply(&row, &observation, action).await.unwrap();
        let row = service.task("revision").await.unwrap();
        assert_eq!(row.task.pull_request(), Some(&pr));
        assert!(row.task.question().is_none());
        let prompt = reviewer_prompt(&service, &row, &checkout, observation, &head).await;
        kind.assert_review(&prompt, summary);
    }
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    native.abort();
}

async fn report_revision(
    service: &Arc<Service>,
    row: &TaskRow,
    pr: &PullRequest,
    summary: &str,
    kind: Revision,
) -> Option<String> {
    let instance = row.task.run().unwrap().launch().instance.clone();
    let mut sent = row.task.clone();
    sent.record_send(&instance, now_ms()).unwrap();
    service.save(row, sent, &event("host_send")).await.unwrap();
    let binding: ticket::ReportTicket = serde_json::from_slice(
        &std::fs::read(ticket::path(service.storage.scratch(), &instance)).unwrap(),
    )
    .unwrap();
    let api = crate::router(Arc::clone(service), []);
    let mut payload = json!({"work": {
        "url": pr.url, "head": pr.head, "summary": summary,
    }});
    if matches!(kind, Revision::Contradiction) {
        assert_refusal(
            &api,
            &binding,
            &payload,
            StatusCode::CONFLICT,
            "requires a new head",
        )
        .await;
        assert!(
            service
                .task("revision")
                .await
                .unwrap()
                .task
                .run()
                .unwrap()
                .report()
                .is_none()
        );
        return None;
    }
    if matches!(kind, Revision::NewHead) {
        let old_head = &row.task.pull_request().unwrap().head;
        let unchanged = json!({"work": {"url": pr.url, "head": old_head}});
        assert_refusal(
            &api,
            &binding,
            &unchanged,
            StatusCode::CONFLICT,
            "requires a new head",
        )
        .await;
        payload["work"]["url"] = json!(format!("https://github.com/{REPOSITORY}/pull/2"));
        assert_refusal(
            &api,
            &binding,
            &payload,
            StatusCode::BAD_REQUEST,
            "existing pull request",
        )
        .await;
        payload["work"]["url"] = json!(format!(
            "{}?notification_referrer_id=fixture#pullrequestreview-1",
            pr.url
        ));
    }
    let response = post_revision(&api, &binding, &payload).await;
    let status = response.status();
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&body)
    );
    payload["work"]["url"] = json!(pr.url);
    assert_eq!(
        post_revision(&api, &binding, &payload).await.status(),
        StatusCode::NO_CONTENT
    );
    let reported = service
        .state
        .lock()
        .await
        .store
        .lifecycle_events("revision")
        .unwrap()
        .pop()
        .unwrap();
    let detail: serde_json::Value = serde_json::from_str(&reported.content.detail).unwrap();
    assert_eq!(detail["presentation"][0]["outcome"]["revision"], true);
    Some(instance)
}

async fn post_revision(
    api: &Router,
    ticket: &ticket::ReportTicket,
    payload: &serde_json::Value,
) -> Response {
    let request = Request::post(format!(
        "/v1/runs/{}/{}/report",
        ticket.task, ticket.instance
    ))
    .header("host", ticket.endpoint.strip_prefix("http://").unwrap())
    .header(
        "authorization",
        format!("Bearer {}", hex::encode(ticket.credential)),
    )
    .header("content-type", "application/json")
    .body(Body::from(payload.to_string()))
    .unwrap();
    api.clone().oneshot(request).await.unwrap()
}

async fn assert_refusal(
    api: &Router,
    ticket: &ticket::ReportTicket,
    payload: &serde_json::Value,
    status: StatusCode,
    message: &str,
) {
    let response = post_revision(api, ticket, payload).await;
    let actual = response.status();
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let error = String::from_utf8_lossy(&body);
    assert_eq!(actual, status, "{error}");
    assert!(error.contains(message), "{error}");
}

async fn reviewer_prompt(
    service: &Service,
    row: &TaskRow,
    checkout: &Checkout<'_>,
    mut observation: Observation,
    head: &Head,
) -> String {
    observation.host = Observed::Known(Host::Retained {
        thread: "thread:reviewer".into(),
        state: RetainedThread::Queueable,
    });
    let Action::Launch { role, .. } = decide(&row.task, &observation) else {
        panic!("expected a new reviewer round");
    };
    assert_eq!(role, Role::Reviewer);
    let first = Box::pin(service.reserve(
        row,
        checkout,
        observation.clone(),
        role,
        &service.host.fixture_pass(),
    ))
    .await
    .unwrap();
    if first == Action::Wait(WaitReason::Starting) {
        crate::profiles::tests::publish_parent_shell(service).await;
        Box::pin(service.reserve(
            row,
            checkout,
            observation,
            role,
            &service.host.fixture_pass(),
        ))
        .await
        .unwrap();
    }
    let review = service.task("revision").await.unwrap();
    let launch = review.task.run().unwrap().launch();
    assert_eq!(launch.review_head.as_ref(), Some(head));
    let wire: serde_json::Value = serde_json::from_str(&launch.input).unwrap();
    let payload = &wire["payload"];
    let prompt = payload["text"]
        .as_str()
        .or_else(|| payload["initialMessage"]["text"].as_str())
        .or_else(|| payload["task"].as_str())
        .expect("reviewer prompt");
    assert!(prompt.contains(&format!("PR head: {head}")));
    assert!(prompt.contains("Read the current PR description from the forge"));
    prompt.to_owned()
}

#[tokio::test]
async fn same_head_proof_returns_to_review_with_the_worker_summary() {
    Box::pin(revision(
        "Head unchanged. Published proof of the requested code fix.",
        Revision::Proof,
    ))
    .await;
}

#[tokio::test]
async fn same_head_code_coverage_results_return_to_review() {
    Box::pin(revision(
        "Head unchanged. Added code coverage results for the scoped tests.",
        Revision::Proof,
    ))
    .await;
}

#[tokio::test]
async fn same_head_proof_about_original_and_updated_code_returns_to_review() {
    Box::pin(revision(
        "Head unchanged. Added evidence from the original and updated code.",
        Revision::Proof,
    ))
    .await;
}

#[tokio::test]
async fn same_head_description_fix_returns_to_review_with_the_current_body() {
    Box::pin(revision(
        "Head unchanged. Updated the PR description to explain the code fix.",
        Revision::Description,
    ))
    .await;
}

#[tokio::test]
async fn new_head_revision_returns_to_review_at_the_new_head() {
    Box::pin(revision(
        "Published the requested code fix.",
        Revision::NewHead,
    ))
    .await;
}

#[tokio::test]
async fn same_head_code_change_claim_is_refused() {
    Box::pin(revision(
        "Published the requested code fix.",
        Revision::Contradiction,
    ))
    .await;
}

#[tokio::test]
async fn same_head_claim_in_present_perfect_is_refused() {
    Box::pin(revision(
        "I have fixed the parser.",
        Revision::Contradiction,
    ))
    .await;
}

#[tokio::test]
async fn same_head_report_with_proof_and_bare_code_claim_is_refused() {
    Box::pin(revision(
        "Head unchanged. Added proof and changed code.",
        Revision::Contradiction,
    ))
    .await;
}
