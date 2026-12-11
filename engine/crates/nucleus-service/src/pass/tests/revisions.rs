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

async fn revision_forge(
    head: Arc<std::sync::Mutex<Head>>,
) -> (GitHub, tokio::task::JoinHandle<()>) {
    let pull_head = Arc::clone(&head);
    let router = Router::new()
        .route(
            &format!("/repos/{REPOSITORY}/pulls/1"),
            get(move || async move {
                let mut pull = forge_pull(&pull_head.lock().unwrap());
                pull["head"]["ref"] = json!("ns-revision");
                Json(pull)
            }),
        )
        .route(
            "/graphql",
            post(move || async move { Json(forge_checks(&head.lock().unwrap())) }),
        );
    serve_forge(router).await
}

async fn after_changes(
    service: &Service,
    head: &Head,
    no_code_defect: bool,
) -> (TaskRow, Observation) {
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
    let review = serde_json::from_value(json!({"review": {
        "head": head, "decision": "changes", "finding_titles": ["Outstanding finding"],
        "summary": "Address the outstanding review finding", "no_code_defect": no_code_defect,
    }}))
    .unwrap();
    service
        .report("revision", &instance, key.as_bytes(), review)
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

#[tokio::test]
async fn a_declared_unchanged_head_is_stored_and_returns_to_exact_head_review() {
    let (_home, mut service) = fixture(GitHub::new("unused-fixture").unwrap());
    let native = serve_native(&mut service).await;
    let head = service.fixture().start.clone();
    let (forge, server) = revision_forge(Arc::new(std::sync::Mutex::new(head.clone()))).await;
    service.forge = forge;
    let service = Arc::new(service);
    let worktrees = service.worktrees();
    let project = service.fixture();
    let checkout = worktrees
        .checkout(&project.checkout, &project.repository, "revision")
        .unwrap();
    checkout.allocate(&head).unwrap();
    let (row, mut observation) = after_changes(&service, &head, false).await;
    let row = resume_worker(&service, &row, &checkout, &mut observation).await;
    let input = &row.task.run().unwrap().launch().input;
    assert!(input.contains("code_changed"), "{input}");
    let (api, binding) = bound_report(&service, &row).await;
    let omitted = json!({"work": {
        "url": row.task.pull_request().unwrap().url, "head": head,
        "summary": "Published the requested code fix.",
    }});
    let declared = |code_changed: bool| {
        let mut payload = omitted.clone();
        payload["work"]["code_changed"] = json!(code_changed);
        payload
    };
    for refused in [&omitted, &declared(true)] {
        assert_refusal(
            &api,
            &binding,
            refused,
            StatusCode::CONFLICT,
            "requires a new head",
        )
        .await;
    }
    for _ in 0..2 {
        let response = post_revision(&api, &binding, &declared(false)).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
    for conflicting in [&omitted, &declared(true)] {
        assert_eq!(
            post_revision(&api, &binding, conflicting).await.status(),
            StatusCode::CONFLICT
        );
    }
    let row = service.task("revision").await.unwrap();
    let stored = serde_json::to_value(&row.task).unwrap();
    assert_eq!(stored["run"]["report"]["work"]["code_changed"], false);
    observation.host = Observed::Known(Host::Current {
        instance: binding.instance.clone(),
        state: RunState::Ended,
    });
    observation.workspace = Observed::Known(Workspace::Clean(head.clone()));
    observation.forge = Observed::Known(service.read_forge(&row.task, &checkout).await.unwrap().0);
    let action = decide(&row.task, &observation);
    assert_eq!(action, Action::Advance(Phase::Reviewing));
    service.apply(&row, &observation, action).await.unwrap();
    let row = service.task("revision").await.unwrap();
    assert!(row.task.question().is_none());
    assert_reviewer_launch(&service, &row, &checkout, observation, &head).await;
    server.abort();
    native.abort();
}

#[tokio::test]
async fn new_head_review_retries_a_failed_fetch_and_uses_the_refreshed_base() {
    let (_home, mut service) = fixture(GitHub::new("unused-fixture").unwrap());
    let native = serve_native(&mut service).await;
    let reviewed_head = &service.fixture().start;
    let pushed_head = Arc::new(std::sync::Mutex::new(reviewed_head.clone()));
    let (forge, server) = revision_forge(Arc::clone(&pushed_head)).await;
    service.forge = forge;
    let service = Arc::new(service);
    let (row, mut observation) = after_changes(&service, reviewed_head, false).await;
    let worktrees = service.worktrees();
    let project = service.fixture();
    let checkout = worktrees
        .checkout(&project.checkout, &project.repository, "revision")
        .unwrap();
    checkout.allocate(reviewed_head).unwrap();
    let row = resume_worker(&service, &row, &checkout, &mut observation).await;

    // Publish a base change without updating either base ref in the checkout.
    git(
        checkout.path(),
        &[
            "update-ref",
            "refs/remotes/origin/main",
            reviewed_head.as_str(),
        ],
    );
    std::fs::write(checkout.path().join("unrelated.txt"), "Already on main\n").unwrap();
    git(checkout.path(), &["add", "unrelated.txt"]);
    create_fixture_commit(checkout.path(), "published base change");
    let published_base = git(checkout.path(), &["rev-parse", "HEAD"]);
    git(
        checkout.path(),
        &[
            "push",
            project
                .checkout
                .with_file_name("remote.git")
                .to_str()
                .unwrap(),
            "HEAD:refs/heads/main",
        ],
    );
    std::fs::write(
        checkout.path().join("fix.rs"),
        "const FIXED: bool = true;\n",
    )
    .unwrap();
    git(checkout.path(), &["add", "fix.rs"]);
    create_fixture_commit(checkout.path(), "revision");
    git(checkout.path(), &["push", "origin", checkout.branch()]);
    let head: Head = git(checkout.path(), &["ls-remote", "origin", checkout.branch()])
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    *pushed_head.lock().unwrap() = head.clone();
    let pr = PullRequest {
        url: row.task.pull_request().unwrap().url.clone(),
        head: head.clone(),
    };
    let instance = report_revision(&service, &row, &pr).await;
    observation.host = Observed::Known(Host::Current {
        instance,
        state: RunState::Ended,
    });
    observation.workspace = Observed::Known(Workspace::Clean(head.clone()));
    let row = service.task("revision").await.unwrap();
    observation.forge = Observed::Known(service.read_forge(&row.task, &checkout).await.unwrap().0);
    let action = decide(&row.task, &observation);
    assert_eq!(action, Action::Advance(Phase::Reviewing));
    service.apply(&row, &observation, action).await.unwrap();
    let row = service.task("revision").await.unwrap();
    assert_eq!(row.task.pull_request(), Some(&pr));
    assert!(row.task.question().is_none());
    assert_eq!(
        git(checkout.path(), &["rev-parse", "origin/main"]),
        reviewed_head.as_str(),
    );
    assert_eq!(
        git(checkout.path(), &["diff", "--name-only", "main...HEAD"]),
        "fix.rs\nunrelated.txt",
    );
    assert_reviewer_recovers_after_fetch_failure(&service, &row, &checkout, &head).await;
    assert_eq!(
        git(checkout.path(), &["rev-parse", "origin/main"]),
        published_base
    );
    assert_eq!(
        git(checkout.path(), &["rev-parse", "main"]),
        reviewed_head.as_str()
    );
    assert_eq!(git(checkout.path(), &["rev-parse", "HEAD"]), head.as_str());
    assert_eq!(
        git(
            checkout.path(),
            &["diff", "--name-only", &format!("{published_base}...{head}")]
        ),
        "fix.rs",
    );
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    native.abort();
}

async fn assert_reviewer_recovers_after_fetch_failure(
    service: &Service,
    row: &TaskRow,
    checkout: &Checkout<'_>,
    head: &Head,
) {
    let id = &row.task.identity().id;
    let repository = checkout.repository();
    let host = service.host.fixture_pass();
    let stale_base = git(repository, &["rev-parse", "origin/main"]);
    let transport = git(repository, &["config", "--get", "core.sshCommand"]);
    git(repository, &["config", "core.sshCommand", "false"]);
    let failed = Box::pin(service.advance(row, &host)).await;
    git(repository, &["config", "core.sshCommand", &transport]);

    assert!(
        matches!(
            failed,
            Err(ServiceError::Workspace(WorkError::Git {
                operation: nucleus_work::GitOperation::Fetch,
                ..
            }))
        ),
        "expected a failed reviewer fetch, got {failed:?}"
    );
    service
        .schedule_result(row, &failed, Priority::Effect)
        .await
        .unwrap();
    {
        let state = service.state.lock().await;
        assert_eq!(state.wait_reason(id), Some(WaitReason::WorkspaceUnknown));
        assert!(
            state.schedule.due(id).is_some(),
            "the review remains scheduled"
        );
    }
    assert_eq!(
        &service.task(id).await.unwrap(),
        row,
        "no reviewer reservation"
    );
    assert_eq!(git(repository, &["rev-parse", "origin/main"]), stale_base);

    let mut action = Box::pin(service.advance(row, &host)).await.unwrap();
    if action == Action::Wait(WaitReason::Starting) {
        crate::profiles::tests::publish_parent_shell(service).await;
        let host = service.host.fixture_pass();
        action = Box::pin(service.advance(row, &host)).await.unwrap();
    }
    assert_eq!(
        action,
        Action::Launch {
            role: Role::Reviewer,
            via: Launch::Create
        }
    );
    let review = service.task(id).await.unwrap();
    assert_reviewer_assignment(&review, checkout, head);

    let host = service.host.fixture_pass();
    assert_eq!(
        Box::pin(service.advance(&review, &host)).await.unwrap(),
        Action::Launch {
            role: Role::Reviewer,
            via: Launch::SendPrepared
        },
    );
    let sent = service.task(id).await.unwrap();
    assert!(sent.task.run().unwrap().last_send_at_ms().is_some());
}

async fn serve_native(service: &mut Service) -> tokio::task::JoinHandle<()> {
    let root = service.fixture().checkout.clone();
    let runs = Arc::new(std::sync::Mutex::new(
        crate::profiles::tests::NativeRuns::default(),
    ));
    let (host, native) = native_fixture(move |request| {
        crate::profiles::tests::native_response(request, &root, &mut runs.lock().unwrap())
    })
    .await;
    service.host = host;
    crate::profiles::tests::publish_parent_shell(service).await;
    native
}

async fn resume_worker(
    service: &Service,
    row: &TaskRow,
    checkout: &Checkout<'_>,
    observation: &mut Observation,
) -> TaskRow {
    let host = service.host.fixture_pass();
    observation.host = Observed::Known(Host::Retained {
        thread: "thread:revision".into(),
        state: RetainedThread::Queueable,
    });
    let Action::Launch { role, .. } = decide(&row.task, observation) else {
        panic!("expected the retained worker to resume");
    };
    let first = Box::pin(service.reserve(row, checkout, observation.clone(), role, &host))
        .await
        .unwrap();
    if first == Action::Wait(WaitReason::Starting) {
        crate::profiles::tests::publish_parent_shell(service).await;
        Box::pin(service.reserve(row, checkout, observation.clone(), role, &host))
            .await
            .unwrap();
    }
    service.task("revision").await.unwrap()
}

/// Record the send and open the run's real report route with its ticket.
async fn bound_report(service: &Arc<Service>, row: &TaskRow) -> (Router, ticket::ReportTicket) {
    let instance = row.task.run().unwrap().launch().instance.clone();
    let mut sent = row.task.clone();
    sent.record_send(&instance, now_ms()).unwrap();
    service.save(row, sent, &event("host_send")).await.unwrap();
    let binding = serde_json::from_slice(
        &std::fs::read(ticket::path(service.storage.scratch(), &instance)).unwrap(),
    )
    .unwrap();
    (crate::router(Arc::clone(service), []), binding)
}

async fn report_revision(service: &Arc<Service>, row: &TaskRow, pr: &PullRequest) -> String {
    let instance = row.task.run().unwrap().launch().instance.clone();
    let (api, binding) = bound_report(service, row).await;
    let old_head = &row.task.pull_request().unwrap().head;
    let mut unchanged = json!({"work": {"url": pr.url, "head": old_head}});
    for summary in [
        "",
        "Head unchanged. Added proof of empty-input handling.",
        "Head unchanged. Updated the PR description.",
        "Published the requested code fix.",
    ] {
        unchanged["work"]["summary"] = json!(summary);
        assert_refusal(
            &api,
            &binding,
            &unchanged,
            StatusCode::CONFLICT,
            "requires a new head",
        )
        .await;
    }
    let mut payload = json!({"work": {
        "url": format!("https://github.com/{REPOSITORY}/pull/2"),
        "head": pr.head,
        "summary": "Published the requested code fix.",
    }});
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
    instance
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

async fn assert_reviewer_launch(
    service: &Service,
    row: &TaskRow,
    checkout: &Checkout<'_>,
    mut observation: Observation,
    head: &Head,
) {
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
    assert_reviewer_assignment(&review, checkout, head);
}

fn assert_reviewer_assignment(review: &TaskRow, checkout: &Checkout<'_>, head: &Head) {
    let launch = review.task.run().unwrap().launch();
    assert_eq!(launch.review_head.as_ref(), Some(head));
    let wire: serde_json::Value = serde_json::from_str(&launch.input).unwrap();
    let payload = &wire["payload"];
    let prompt = payload["text"]
        .as_str()
        .or_else(|| payload["initialMessage"]["text"].as_str())
        .or_else(|| payload["task"].as_str())
        .expect("reviewer prompt");
    assert!(prompt.contains(&format!("Checkout head: {head}")));
    assert!(prompt.contains(&format!("PR head: {head}")));
    let base = git(checkout.path(), &["rev-parse", "origin/main"]);
    assert!(prompt.contains(&format!("Base: origin/main at {base}\n")));
    assert!(prompt.contains(&format!("`git diff {base}...{head}`")));
    assert!(prompt.contains("Read the current PR description from the forge"));
}

#[derive(Debug, Clone, Copy)]
enum SameHead {
    DescriptionOnly,
    CheckFlake,
}

/// A required check fails, then passes on rerun beside a failing optional check.
/// Only the merge gate's named read can tell that nothing gating still fails.
async fn flake_forge(head: &Head, rerun: Arc<AtomicBool>) -> (GitHub, tokio::task::JoinHandle<()>) {
    let mut pull = forge_pull(head);
    pull["head"]["ref"] = json!("ns-revision");
    let checks = forge_checks(head);
    let router = Router::new()
        .route(
            &format!("/repos/{REPOSITORY}/pulls/1"),
            get(move || async move { Json(pull) }),
        )
        .route(
            "/graphql",
            post(move |Json(query): Json<serde_json::Value>| async move {
                let mut reply = checks;
                let required = if rerun.load(Ordering::Relaxed) {
                    "SUCCESS"
                } else {
                    "FAILURE"
                };
                let check = |name, conclusion, required| {
                    json!({"__typename":"CheckRun", "name":name, "conclusion":conclusion, "isRequired":required})
                };
                let pull = &mut reply["data"]["repository"]["pullRequest"];
                pull["mergeStateStatus"] = json!("UNSTABLE");
                pull["statusCheckRollup"] = json!({"state": "FAILURE"});
                if query["variables"]["namedChecks"] == true {
                    pull["statusCheckRollup"]["contexts"] = json!({
                        "pageInfo": {"hasNextPage": false, "endCursor": null},
                        "nodes": [check("test", required, true), check("optional", "FAILURE", false)],
                    });
                }
                Json(reply)
            }),
        );
    serve_forge(router).await
}

/// An approved task whose roles hold real profiles and a replayable reviewer wire.
fn profiled_at_merge(
    service: &Service,
    checkout: &Checkout<'_>,
    head: &Head,
) -> (Task, Observation) {
    let identity = reserved_reviewer("revision", head).0.identity().clone();
    let mut task = Task::new(
        identity,
        "---\ncomplexity: normal\n---\nFixture.".into(),
        None,
    );
    let mut observation = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(Forge::Absent),
        workspace: Observed::Known(Workspace::Clean(head.clone())),
    };
    task.reconcile(&observation);
    let profile = |id, model| -> nucleus_core::profiles::Profile {
        serde_json::from_value(
            json!({"id":id, "capability":"worker", "provider":"codex", "model":model}),
        )
        .unwrap()
    };
    let pr = PullRequest {
        url: format!("https://github.com/{REPOSITORY}/pull/1"),
        head: head.clone(),
    };
    crate::profiles::tests::finish_profile_run(
        &mut task,
        &mut observation,
        (&profile("fixture", "fixture"), "worker", "thread:revision"),
        Report::Work(pr.into()),
        Phase::Reviewing,
    );
    let wire = RunRequest {
        binding: service.binding(checkout).unwrap(),
        dispatch: Dispatch::Create {
            title: "Reviewer".into(),
            profile: nucleus_hosts::RoleProfile {
                instance_id: "provider".into(),
                model: "other".into(),
                options: vec![],
                runtime_mode: "full-access".into(),
            },
        },
        parent: None,
        text: "Review".into(),
    }
    .inputs(
        &task.next_launch_instance().unwrap(),
        "thread:reviewer".into(),
        1,
    )
    .unwrap()
    .input;
    crate::profiles::tests::finish_profile_run_with_input(
        &mut task,
        &mut observation,
        (&profile("reviewer", "other"), "reviewer", "thread:reviewer"),
        Report::Review {
            head: head.clone(),
            decision: Review::Approve,
            summary: "Approved the head".into(),
            finding_titles: vec![],
            no_code_defect: false,
        },
        Phase::Merging,
        wire,
    );
    (task, observation)
}

#[tokio::test]
async fn a_declared_head_after_a_description_fix_or_flake_returns_to_exact_head_review() {
    for case in [SameHead::DescriptionOnly, SameHead::CheckFlake] {
        let (_home, mut service) = fixture(GitHub::new("unused-fixture").unwrap());
        let native = serve_native(&mut service).await;
        let head = service.fixture().start.clone();
        let rerun = Arc::new(AtomicBool::new(false));
        let (forge, server) = match case {
            SameHead::DescriptionOnly => {
                revision_forge(Arc::new(std::sync::Mutex::new(head.clone()))).await
            }
            SameHead::CheckFlake => flake_forge(&head, Arc::clone(&rerun)).await,
        };
        service.forge = forge;
        let service = Arc::new(service);
        let worktrees = service.worktrees();
        let project = service.fixture();
        let checkout = worktrees
            .checkout(&project.checkout, &project.repository, "revision")
            .unwrap();
        checkout.allocate(&head).unwrap();
        let (row, mut observation) = match case {
            SameHead::DescriptionOnly => after_changes(&service, &head, true).await,
            SameHead::CheckFlake => {
                let (task, observation) = profiled_at_merge(&service, &checkout, &head);
                service
                    .state
                    .lock()
                    .await
                    .store
                    .create_with_facts(&task, &event("fixture"), TaskAdmissionFacts::default())
                    .unwrap();
                let row = service.task("revision").await.unwrap();
                let host = service.host.fixture_pass();
                assert_eq!(
                    Box::pin(service.advance(&row, &host)).await.unwrap(),
                    Action::Advance(Phase::Working)
                );
                (service.task("revision").await.unwrap(), observation)
            }
        };
        observation.forge =
            Observed::Known(service.read_forge(&row.task, &checkout).await.unwrap().0);
        observation.workspace = Observed::Known(Workspace::Clean(head.clone()));
        let row = resume_worker(&service, &row, &checkout, &mut observation).await;
        let input = &row.task.run().unwrap().launch().input;
        assert!(input.contains("code_changed"), "{input}");
        assert!(
            input.contains(match case {
                SameHead::DescriptionOnly => "you may report the unchanged head",
                SameHead::CheckFlake => "then report the unchanged head",
            }),
            "{case:?}: {input}"
        );
        let (api, binding) = bound_report(&service, &row).await;
        let mut payload = json!({"work": {
            "url": row.task.pull_request().unwrap().url, "head": head,
            "summary": "Head unchanged. Reran the job and corrected the description.",
        }});
        assert_refusal(
            &api,
            &binding,
            &payload,
            StatusCode::CONFLICT,
            "requires a new head",
        )
        .await;
        payload["work"]["code_changed"] = json!(false);
        let response = post_revision(&api, &binding, &payload).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT, "{case:?}");
        rerun.store(true, Ordering::Relaxed);
        observation.host = Observed::Known(Host::Current {
            instance: binding.instance.clone(),
            state: RunState::Ended,
        });
        let row = service.task("revision").await.unwrap();
        observation.forge =
            Observed::Known(service.read_forge(&row.task, &checkout).await.unwrap().0);
        let action = decide(&row.task, &observation);
        assert_eq!(action, Action::Advance(Phase::Reviewing), "{case:?}");
        service.apply(&row, &observation, action).await.unwrap();
        let row = service.task("revision").await.unwrap();
        assert!(row.task.question().is_none());
        assert_reviewer_launch(&service, &row, &checkout, observation, &head).await;
        let review = service.task("revision").await.unwrap();
        let input = &review.task.run().unwrap().launch().input;
        assert!(input.contains("Worker report at the same head"), "{input}");
        assert!(
            input.contains("Pending checks are not a finding"),
            "{input}"
        );
        assert!(input.contains("no_code_defect"), "{input}");
        server.abort();
        native.abort();
    }
}

async fn base_failure_forge(
    head: &Head,
    base_tip: Arc<std::sync::Mutex<Head>>,
    fix_merged: Arc<AtomicBool>,
) -> (GitHub, tokio::task::JoinHandle<()>) {
    let mut pull = forge_pull(head);
    pull["head"]["ref"] = json!("ns-revision");
    let fix_pull = forge_pull(head);
    let checks = forge_checks(head);
    let router = Router::new()
        .route(
            &format!("/repos/{REPOSITORY}/pulls/1"),
            get(move || async move { Json(pull) }),
        )
        .route(
            &format!("/repos/{REPOSITORY}/pulls/723"),
            get(move || async move {
                let mut reply = fix_pull;
                reply["number"] = json!(723);
                reply["html_url"] = json!(format!("https://github.com/{REPOSITORY}/pull/723"));
                if fix_merged.load(Ordering::Relaxed) {
                    reply["state"] = json!("closed");
                    reply["merged"] = json!(true);
                }
                Json(reply)
            }),
        )
        .route(
            &format!("/repos/{REPOSITORY}/branches/main"),
            get(move || async move {
                let sha = base_tip.lock().unwrap().clone();
                Json(json!({ "name": "main", "commit": { "sha": sha } }))
            }),
        )
        .route(
            "/graphql",
            post(move |Json(query): Json<serde_json::Value>| async move {
                let mut reply = checks;
                let check = json!({
                    "__typename": "CheckRun",
                    "name": "Codex fixture",
                    "conclusion": "FAILURE",
                    "isRequired": true,
                });
                let pull = &mut reply["data"]["repository"]["pullRequest"];
                pull["mergeStateStatus"] = json!("UNSTABLE");
                pull["statusCheckRollup"] = json!({"state": "FAILURE"});
                if query["variables"]["namedChecks"] == true {
                    pull["statusCheckRollup"]["contexts"] = json!({
                        "pageInfo": {"hasNextPage": false, "endCursor": null},
                        "nodes": [check],
                    });
                }
                Json(reply)
            }),
        );
    serve_forge(router).await
}

#[tokio::test]
async fn ci_repair_base_failure_waits_for_published_fix_and_resumes_worker() {
    let (_home, mut service) = fixture(GitHub::new("unused-fixture").unwrap());
    let native = serve_native(&mut service).await;
    let head = service.fixture().start.clone();
    let broken_base: Head = "1".repeat(40).parse().unwrap();
    let unrelated_base: Head = "2".repeat(40).parse().unwrap();
    let repaired_base: Head = "3".repeat(40).parse().unwrap();
    let base_tip = Arc::new(std::sync::Mutex::new(broken_base.clone()));
    let fix_merged = Arc::new(AtomicBool::new(false));
    let (forge, server) =
        base_failure_forge(&head, Arc::clone(&base_tip), Arc::clone(&fix_merged)).await;
    service.forge = forge;
    let service = Arc::new(service);
    let worktrees = service.worktrees();
    let project = service.fixture();
    let checkout = worktrees
        .checkout(&project.checkout, &project.repository, "revision")
        .unwrap();
    checkout.allocate(&head).unwrap();

    let (task, mut observation) = profiled_at_merge(&service, &checkout, &head);
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(&task, &event("fixture"), TaskAdmissionFacts::default())
        .unwrap();
    let row = service.task("revision").await.unwrap();
    let host = service.host.fixture_pass();
    assert_eq!(
        Box::pin(service.advance(&row, &host)).await.unwrap(),
        Action::Advance(Phase::Working)
    );
    let row = service.task("revision").await.unwrap();
    observation.forge = Observed::Known(service.read_forge(&row.task, &checkout).await.unwrap().0);
    observation.workspace = Observed::Known(Workspace::Clean(head.clone()));
    let row = resume_worker(&service, &row, &checkout, &mut observation).await;
    let input = &row.task.run().unwrap().launch().input;
    assert!(input.contains("base_failure"), "{input}");
    assert!(input.contains("base_head"), "{input}");

    // Validate intake refusals before accepting the real base_failure report.
    let (api, binding) = bound_report(&service, &row).await;
    assert_base_failure_refusals(&api, &binding, &broken_base).await;
    let row =
        record_and_settle_base_failure(&service, &api, &binding, &mut observation, &broken_base)
            .await;
    assert_eq!(
        stored_worker_outcome(&service, &row.task).await,
        Some(nucleus_core::acp::lifecycle::Outcome::BaseFailure {
            summary: "Codex fixture broken by #714 on main".into(),
        })
    );

    // While the named fix PR is open, an unrelated base move keeps the task parked.
    *base_tip.lock().unwrap() = unrelated_base;
    assert_eq!(
        Box::pin(service.advance(&row, &host)).await.unwrap(),
        Action::Wait(WaitReason::BaseFixPending)
    );
    assert!(
        service
            .task("revision")
            .await
            .unwrap()
            .task
            .waiting_on_base_fix()
            .is_some()
    );

    // Once the fix PR merges and base moves past broken_base, the task resumes.
    fix_merged.store(true, Ordering::Relaxed);
    *base_tip.lock().unwrap() = repaired_base.clone();
    assert_eq!(
        Box::pin(service.advance(&row, &host)).await.unwrap(),
        Action::Advance(Phase::Working)
    );
    let resumed = service.task("revision").await.unwrap();
    assert!(resumed.task.waiting_on_base_fix().is_none() && resumed.task.allows_base_failure());
    let instruction = resumed
        .task
        .work_instruction()
        .expect("resumed instruction");
    assert!(
        instruction.contains(repaired_base.as_str()) && instruction.contains("pull/723"),
        "{instruction}"
    );

    server.abort();
    native.abort();
}

async fn record_and_settle_base_failure(
    service: &Service,
    api: &Router,
    binding: &ticket::ReportTicket,
    observation: &mut Observation,
    broken_base: &Head,
) -> TaskRow {
    let response = post_revision(
        api,
        binding,
        &json!({
            "base_failure": {
                "base_head": broken_base,
                "summary": "Codex fixture broken by #714 on main",
                "fix_url": format!("https://github.com/{REPOSITORY}/pull/723?tab=files")
            }
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let row = service.task("revision").await.unwrap();
    observation.host = Observed::Known(Host::Current {
        instance: binding.instance.clone(),
        state: RunState::Ended,
    });
    let action = decide(&row.task, observation);
    assert_eq!(action, Action::Advance(Phase::Working));
    service.apply(&row, observation, action).await.unwrap();
    let row = service.task("revision").await.unwrap();
    let wait = row.task.waiting_on_base_fix().expect("parked");
    assert_eq!(wait.base_head, *broken_base);
    assert_eq!(
        wait.fix_url.as_deref(),
        Some(format!("https://github.com/{REPOSITORY}/pull/723").as_str())
    );
    assert!(row.task.question().is_none());
    row
}

/// Reads the worker's outcome back through the projection the board's detail view uses.
async fn stored_worker_outcome(
    service: &Service,
    task: &nucleus_core::Task,
) -> Option<nucleus_core::acp::lifecycle::Outcome> {
    let state = service.state.lock().await;
    let label = crate::titles::task_state_label(task, None, None);
    let lifecycle = crate::presentation::task_lifecycle(
        task,
        &state.store,
        &label,
        None,
        None,
        Some(crate::presentation::TranscriptRequest { activity: None }),
    )
    .expect("project stored lifecycle");
    lifecycle
        .transcript
        .expect("transcript requested")
        .cards
        .into_iter()
        .find(|card| card.role == nucleus_core::Role::Worker)
        .and_then(|card| card.outcome)
}

async fn assert_base_failure_refusals(
    api: &Router,
    binding: &ticket::ReportTicket,
    broken_base: &Head,
) {
    assert_refusal(
        api,
        binding,
        &json!({"base_failure": {"base_head": broken_base, "summary": "   "}}),
        StatusCode::BAD_REQUEST,
        "requires a summary",
    )
    .await;
    assert_refusal(
        api,
        binding,
        &json!({
            "base_failure": {
                "base_head": broken_base,
                "summary": "broken main",
                "fix_url": "https://github.com/other/repo/pull/723"
            }
        }),
        StatusCode::BAD_REQUEST,
        "task repository",
    )
    .await;
    assert_refusal(
        api,
        binding,
        &json!({
            "base_failure": {
                "base_head": broken_base,
                "summary": "broken main",
                "fix_url": format!("https://github.com/{REPOSITORY}/pull/1")
            }
        }),
        StatusCode::BAD_REQUEST,
        "not this task's pull request",
    )
    .await;
}
