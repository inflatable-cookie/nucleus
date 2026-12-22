use crate::tests::registry_fixture;
use std::{
    collections::VecDeque,
    future::{Future, poll_fn},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::Poll,
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderMap, Request, StatusCode},
    response::IntoResponse,
    routing::{get, post, put},
};
use nucleus_core::{Entry, Question};
use nucleus_store::{GitHubAccount, Store};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Notify, task::JoinHandle};
use tower::ServiceExt as _;

use super::*;
use crate::{
    github_accounts::GitHubAccounts,
    tests::{REPOSITORY, forge_checks, forge_pull, reservation},
};

mod approval_refresh;
mod lost_merge;
use lost_merge::MergeReply;

const TASK: &str = "reviewer";
const OPERATOR: &str = "Bearer fixture-token";
const REVIEWER: &str = "Bearer selected-reviewer";
const REPLACEMENT: &str = "Bearer replacement-reviewer";
/// Writes stay ordered without production's one-second gap between them.
const WRITE_PACING: std::time::Duration = std::time::Duration::from_millis(1);

fn fixture_forge(address: std::net::SocketAddr) -> GitHub {
    GitHub::loopback_fixture(address)
        .unwrap()
        .with_write_pacing(WRITE_PACING)
}

#[derive(Clone, Copy)]
enum Delivery {
    Saved,
    Lost,
    Denied(StatusCode),
    StopAtUnauthorized,
    MissingById,
    Throttle(&'static str),
}

struct ForgeFixture {
    address: std::sync::OnceLock<std::net::SocketAddr>,
    author: u64,
    delivery: Delivery,
    merged: AtomicBool,
    visible: AtomicBool,
    visible_at_inventory: AtomicUsize,
    dismissed: AtomicBool,
    posted: Notify,
    respond: Notify,
    posts: Mutex<Vec<(String, Value)>>,
    remote: Mutex<Option<Value>>,
    reads: AtomicUsize,
    traffic: Mutex<Vec<&'static str>>,
    merges: Mutex<Vec<Value>>,
    redirect_hits: AtomicUsize,
    /// Replies to the next merge PUTs. Later ones are refused.
    merge_replies: Mutex<VecDeque<MergeReply>>,
    /// JSON pointers and values written over the PR REST reply.
    pull_changes: Mutex<Vec<(&'static str, Value)>>,
    checks_pending: AtomicBool,
    compare_status: Mutex<Option<&'static str>>,
    graphql_reply: Mutex<Option<(StatusCode, Value)>>,
    pull_unreadable: AtomicBool,
    hold: Mutex<Option<(&'static str, usize)>>,
    held: Notify,
    release: Notify,
}

impl ForgeFixture {
    fn new(author: u64, delivery: Delivery) -> Arc<Self> {
        Arc::new(Self {
            address: std::sync::OnceLock::default(),
            author,
            delivery,
            merged: AtomicBool::new(false),
            visible: AtomicBool::new(true),
            visible_at_inventory: AtomicUsize::new(usize::MAX),
            dismissed: AtomicBool::new(false),
            posted: Notify::new(),
            respond: Notify::new(),
            posts: Mutex::default(),
            remote: Mutex::default(),
            reads: AtomicUsize::new(0),
            traffic: Mutex::default(),
            merges: Mutex::default(),
            redirect_hits: AtomicUsize::new(0),
            merge_replies: Mutex::default(),
            pull_changes: Mutex::default(),
            checks_pending: AtomicBool::new(false),
            compare_status: Mutex::default(),
            graphql_reply: Mutex::default(),
            pull_unreadable: AtomicBool::new(false),
            hold: Mutex::default(),
            held: Notify::new(),
            release: Notify::new(),
        })
    }

    /// Apply the test's changes to the PR, and keep the checks reply on the
    /// same head and base.
    fn changed(&self, mut pull: Value, mut checks: Value) -> (Value, Value) {
        for (pointer, value) in self.pull_changes.lock().unwrap().iter() {
            *pull.pointer_mut(pointer).unwrap() = value.clone();
        }
        let graph = &mut checks["data"]["repository"]["pullRequest"];
        graph["headRefOid"] = pull["head"]["sha"].clone();
        graph["baseRefOid"] = pull["base"]["sha"].clone();
        if self.checks_pending.load(Ordering::Relaxed) {
            graph["statusCheckRollup"]["state"] = json!("PENDING");
        }
        (pull, checks)
    }

    /// Stall the nth request to `route` from now until the test releases it.
    fn hold_nth(&self, route: &'static str, nth: usize) {
        *self.hold.lock().unwrap() = Some((route, nth));
    }

    async fn arrive(&self, route: &'static str) {
        let stalled = self
            .hold
            .lock()
            .unwrap()
            .take_if(|(held, nth)| {
                *nth -= usize::from(*held == route);
                *nth == 0
            })
            .is_some();
        if stalled {
            self.held.notify_one();
            self.release.notified().await;
        }
    }
}

fn bearer(headers: &HeaderMap) -> &str {
    headers["authorization"].to_str().unwrap()
}

fn reviewer_id(headers: &HeaderMap) -> u64 {
    match bearer(headers) {
        REVIEWER => 42,
        REPLACEMENT => 43,
        OPERATOR => 11,
        value => panic!("unexpected synthetic credential {value}"),
    }
}

async fn post_review(
    State(remote): State<Arc<ForgeFixture>>,
    headers: HeaderMap,
    Json(input): Json<Value>,
) -> impl IntoResponse {
    let id = reviewer_id(&headers);
    remote.traffic.lock().unwrap().push("post");
    let attempt = {
        let mut posts = remote.posts.lock().unwrap();
        posts.push((bearer(&headers).into(), input.clone()));
        posts.len()
    };
    if let Delivery::Throttle(after) = remote.delivery
        && attempt <= 2
    {
        let status = if attempt == 1 {
            StatusCode::TOO_MANY_REQUESTS
        } else {
            StatusCode::FORBIDDEN
        };
        return (
            status,
            [("retry-after", after), ("x-ratelimit-remaining", "0")],
        )
            .into_response();
    }
    if let Delivery::Denied(status) = remote.delivery {
        return (
            status,
            Json(json!({"message": "Review publication refused by repository policy"})),
        )
            .into_response();
    }
    if matches!(remote.delivery, Delivery::StopAtUnauthorized) {
        remote.posted.notify_one();
        remote.respond.notified().await;
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let state = match input["event"].as_str() {
        Some("COMMENT") => "COMMENTED",
        Some("APPROVE") if id != remote.author => "APPROVED",
        Some("REQUEST_CHANGES") if id != remote.author => "CHANGES_REQUESTED",
        _ => return StatusCode::UNPROCESSABLE_ENTITY.into_response(),
    };
    let review = json!({
        "id": 17,
        "user": {"id": id, "login": "review-fixture"},
        "commit_id": input["commit_id"],
        "state": state,
        "body": input["body"],
    });
    *remote.remote.lock().unwrap() = Some(review.clone());
    match remote.delivery {
        Delivery::Saved | Delivery::MissingById | Delivery::Throttle(_) => {
            (StatusCode::CREATED, Json(review)).into_response()
        }
        Delivery::Lost => {
            (StatusCode::BAD_GATEWAY, [("x-ratelimit-remaining", "0")]).into_response()
        }
        Delivery::Denied(_) | Delivery::StopAtUnauthorized => unreachable!(),
    }
}

async fn list_reviews(
    State(remote): State<Arc<ForgeFixture>>,
    headers: HeaderMap,
) -> Json<Vec<Value>> {
    assert_eq!(bearer(&headers), OPERATOR);
    remote.traffic.lock().unwrap().push("inventory");
    remote.arrive("inventory").await;
    let inventory = remote.reads.fetch_add(1, Ordering::Relaxed) + 1;
    let visible = remote.visible.load(Ordering::Relaxed)
        || inventory >= remote.visible_at_inventory.load(Ordering::Relaxed);
    let review = remote.remote.lock().unwrap();
    Json(review.iter().filter(|_| visible).cloned().collect())
}

async fn read_review(
    State(remote): State<Arc<ForgeFixture>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    assert_eq!(bearer(&headers), OPERATOR);
    if matches!(remote.delivery, Delivery::MissingById) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(mut review) = remote.remote.lock().unwrap().clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if remote.dismissed.load(Ordering::Relaxed) {
        review["state"] = "DISMISSED".into();
    }
    Json(review).into_response()
}

async fn create_service(
    remote: &Arc<ForgeFixture>,
) -> (tempfile::TempDir, Service, JoinHandle<()>) {
    let (home, mut service) = registry_fixture(GitHub::new("unused-fixture").unwrap());
    let head = service.fixture().start.clone();
    let mut pull = forge_pull(&head);
    pull["user"] = json!({"id": remote.author, "login": "author"});
    let checks = forge_checks(&head);
    let graph = (pull.clone(), checks.clone());
    let pr_path = format!("/repos/{REPOSITORY}/pulls/1");
    let router = Router::new()
        .route(
            &format!("/repos/{REPOSITORY}/branches/main"),
            get(|| async { Json(json!({"name":"main","commit":{"sha":"f".repeat(40)}})) }),
        )
        .route(
            "/user",
            get(
                |State(remote): State<Arc<ForgeFixture>>, headers: HeaderMap| async move {
                    remote.arrive("user").await;
                    Json(json!({"id": reviewer_id(&headers), "login": "review-fixture"}))
                },
            ),
        )
        .route(
            &pr_path,
            get(
                move |State(remote): State<Arc<ForgeFixture>>, headers: HeaderMap| async move {
                    assert_eq!(bearer(&headers), OPERATOR);
                    remote.arrive("pull").await;
                    if remote.pull_unreadable.load(Ordering::Relaxed) {
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    let (mut pull, _) = remote.changed(pull, checks);
                    if remote.merged.load(Ordering::Relaxed) {
                        pull["merged"] = true.into();
                        pull["state"] = "closed".into();
                        pull["merge_commit_sha"] = "f".repeat(40).into();
                    }
                    Json(pull).into_response()
                },
            ),
        )
        .route(
            "/graphql",
            post(
                move |State(remote): State<Arc<ForgeFixture>>, headers: HeaderMap| async move {
                    assert_eq!(bearer(&headers), OPERATOR);
                    remote.arrive("graphql").await;
                    if let Some((status, body)) = remote.graphql_reply.lock().unwrap().clone() {
                        return (status, Json(body)).into_response();
                    }
                    Json(remote.changed(graph.0, graph.1).1).into_response()
                },
            ),
        )
        .route(
            &format!("{pr_path}/reviews"),
            get(list_reviews).post(post_review),
        )
        .route(&format!("{pr_path}/reviews/17"), get(read_review))
        .route(
            &format!("{pr_path}/merge"),
            put(
                |State(remote): State<Arc<ForgeFixture>>, Json(input): Json<Value>| async move {
                    remote.merges.lock().unwrap().push(input);
                    remote.arrive("merge").await;
                    let reply = remote.merge_replies.lock().unwrap().pop_front();
                    lost_merge::reply(&remote, reply)
                },
            ),
        )
        .route(
            &format!("/repos/{REPOSITORY}/compare/{{range}}"),
            get(|State(remote): State<Arc<ForgeFixture>>| async move {
                match *remote.compare_status.lock().unwrap() {
                    Some(status) => Json(json!({"status": status})).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }),
        )
        .route(
            "/redirected/merge",
            axum::routing::any(|State(remote): State<Arc<ForgeFixture>>| async move {
                remote.redirect_hits.fetch_add(1, Ordering::Relaxed);
                StatusCode::OK
            }),
        )
        .with_state(remote.clone());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    remote.address.set(address).unwrap();
    service.forge = fixture_forge(address);
    service.github_accounts = Arc::new(GitHubAccounts::with_fixture(
        service.settings.clone(),
        &format!("http://{address}"),
    ));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (home, service, server)
}

fn select_reviewer(service: &Service, id: u64, token: &str) {
    service
        .github_accounts
        .seed_reviewer_fixture(
            &GitHubAccount {
                host: "github.com".into(),
                user_id: id.to_string(),
                login: "review-fixture".into(),
            },
            token,
        )
        .unwrap();
}

async fn record_report(service: &Service, decision: Review) -> String {
    let head = service.fixture().start.clone();
    let (task, credential, _) = reservation(TASK, Entry::ReviewEntry, &head);
    let instance = task.run().unwrap().launch().instance.clone();
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &task,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    service
        .report(
            TASK,
            &instance,
            credential.as_bytes(),
            Report::Review {
                head,
                decision,
                summary: "Synthetic summary".into(),
                finding_titles: if decision == Review::Changes {
                    vec!["Add coverage".into()]
                } else {
                    Vec::new()
                },
                no_code_defect: false,
            },
        )
        .await
        .unwrap();
    instance
}

fn restart_service(service: Service, remote: &ForgeFixture) -> Service {
    let settings = service.settings.clone();
    let forge = fixture_forge(*remote.address.get().unwrap());
    let callback = service.callback;
    let report_command = service.report_command.clone();
    drop(service);
    let host = nucleus_hosts::T3::new("http://127.0.0.1:9", "unused-fixture-key").unwrap();
    Service::open_projects(
        settings.lock_profile().unwrap(),
        "fixture-acp".into(),
        host,
        forge,
        callback,
        report_command,
    )
    .unwrap()
}

async fn advance(service: &Service) -> Result<Action, ServiceError> {
    let row = service.task(TASK).await.unwrap();
    Box::pin(service.advance(&row, &service.host.fixture_pass())).await
}

#[tokio::test]
async fn formal_review_reconciles_once_under_the_original_account_and_fences_merge() {
    let remote = ForgeFixture::new(10, Delivery::Lost);
    remote.visible.store(false, Ordering::Relaxed);
    let (_home, service, server) = create_service(&remote).await;
    select_reviewer(&service, 42, "selected-reviewer");
    let instance = record_report(&service, Review::Approve).await;
    let mut inventories = 0;
    for _ in 0..2 {
        assert!(matches!(
            advance(&service).await,
            Err(ServiceError::ReviewPublication(
                PublicationError::UnknownDelivery
            ))
        ));
        let reads = remote.reads.load(Ordering::Relaxed);
        assert!(
            reads > inventories,
            "each pass reads GitHub's review inventory"
        );
        inventories = reads;
    }
    assert!(remote.reads.load(Ordering::Relaxed) <= 4);
    assert_eq!(remote.posts.lock().unwrap().len(), 1);
    let store = Store::open(&service.storage).unwrap();
    let retained = store.review_publication(TASK, &instance).unwrap().unwrap();
    assert_eq!(retained.outcome, ReviewPublicationOutcome::Pending);
    assert_eq!(retained.response.as_deref(), Some("GitHub HTTP 502"));
    let row = service.task(TASK).await.unwrap();
    let (wait, detail) = crate::task_wait(&row, &Err(PublicationError::UnknownDelivery.into()));
    assert_eq!(
        crate::titles::task_state_label(&row.task, wait, detail.as_ref()),
        "Reviewing · confirming review"
    );
    let (wait, detail) = crate::task_wait(&row, &Err(ForgeError::Incomplete.into()));
    assert_eq!(
        crate::titles::task_state_label(&row.task, wait, detail.as_ref()),
        "Reviewing · GitHub"
    );
    assert_eq!(retained.intent.author.get(), 42);
    assert_eq!(retained.intent.head, service.fixture().start);
    assert!(service.task(TASK).await.unwrap().task.verdict().is_none());

    select_reviewer(&service, 43, "replacement-reviewer");
    remote.visible.store(true, Ordering::Relaxed);
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Advance(Phase::Merging)
    );
    assert_eq!(remote.posts.lock().unwrap()[0].0, REVIEWER);
    assert_eq!(remote.posts.lock().unwrap().len(), 1);
    assert!(matches!(
        store.review_publication(TASK, &instance).unwrap().unwrap().outcome,
        ReviewPublicationOutcome::Verified(id) if id.get() == 17
    ));

    remote.dismissed.store(true, Ordering::Relaxed);
    assert!(matches!(
        advance(&service).await,
        Err(ServiceError::ReviewPublication(
            PublicationError::Unverified
        ))
    ));
    assert!(remote.merges.lock().unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn planner_change_during_review_inventory_refuses_the_send() {
    let remote = ForgeFixture::new(10, Delivery::Saved);
    let (_home, service, server) = create_service(&remote).await;
    let instance = record_report(&service, Review::Approve).await;
    remote.hold_nth("inventory", 1);
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(advance(&service), async {
            remote.held.notified().await;
            let _projects = service.project_writes.write().await;
            let mut state = service.state.lock().await;
            let before = service.settings.read::<nucleus_store::Projects>().unwrap();
            service
                .publish_projects(
                    &mut state,
                    &before.revision,
                    "fixture",
                    "Changed planner",
                    |registry| {
                        registry
                            .projects
                            .values_mut()
                            .next()
                            .unwrap()
                            .set_planner_claim("fixture-planner".into(), "fixture-claim".into());
                        Ok(())
                    },
                )
                .unwrap();
            remote.release.notify_one();
        })
    })
    .await
    .expect("project settings can change while GitHub lists reviews");
    assert!(matches!(
        result,
        Err(ServiceError::Store(StoreError::StaleTask))
    ));
    assert!(remote.posts.lock().unwrap().is_empty());
    assert!(
        service
            .state
            .lock()
            .await
            .store
            .review_publication(TASK, &instance)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Advance(Phase::Merging)
    );
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn a_queued_project_writer_withholds_review_without_a_claim() {
    let remote = ForgeFixture::new(10, Delivery::Saved);
    let (_home, service, server) = create_service(&remote).await;
    let instance = record_report(&service, Review::Approve).await;
    let reader = service.project_writes.read().await;
    let mut writer = Box::pin(service.project_writes.write());
    remote.hold_nth("inventory", 1);
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(advance(&service), async {
            remote.held.notified().await;
            let queued = poll_fn(|cx| Poll::Ready(writer.as_mut().poll(cx))).await;
            assert!(queued.is_pending());
            remote.release.notify_one();
        })
    })
    .await
    .expect("review admission yields to the queued writer");
    assert!(matches!(
        result,
        Err(ServiceError::Store(StoreError::StaleTask))
    ));
    assert!(remote.posts.lock().unwrap().is_empty());
    assert!(
        service
            .state
            .lock()
            .await
            .store
            .review_publication(TASK, &instance)
            .unwrap()
            .is_none()
    );
    drop(reader);
    drop(writer.await);
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn formal_changes_use_installed_gh_when_unset_and_keep_findings() {
    for (author, expected) in [(10, "REQUEST_CHANGES"), (11, "COMMENT")] {
        let remote = ForgeFixture::new(author, Delivery::Saved);
        let (_home, service, server) = create_service(&remote).await;
        let instance = record_report(&service, Review::Changes).await;
        assert_eq!(
            advance(&service).await.unwrap(),
            Action::Advance(Phase::Working)
        );
        let posts = remote.posts.lock().unwrap();
        assert_eq!(posts.len(), 1);
        let (bearer, input) = &posts[0];
        assert_eq!(bearer, OPERATOR);
        assert_eq!(input["event"], expected);
        assert_eq!(input["commit_id"], json!(service.fixture().start));
        let body = input["body"].as_str().unwrap();
        assert!(body.contains("Synthetic summary"));
        assert!(body.contains("- Add coverage"));
        assert!(body.contains(&digest(&instance)));
        server.abort();
    }
}

#[tokio::test]
async fn formal_approval_refuses_the_same_author_and_inaccessible_role() {
    for (author, delivery) in [
        (42, Delivery::Saved),
        (10, Delivery::Denied(StatusCode::FORBIDDEN)),
        (10, Delivery::Denied(StatusCode::NOT_FOUND)),
        (10, Delivery::Denied(StatusCode::UNPROCESSABLE_ENTITY)),
    ] {
        let remote = ForgeFixture::new(author, delivery);
        let (_home, service, server) = create_service(&remote).await;
        select_reviewer(&service, 42, "selected-reviewer");
        let instance = record_report(&service, Review::Approve).await;
        let error = advance(&service).await.unwrap_err();
        let ServiceError::ReviewPublication(error) = error else {
            panic!("expected a typed publication blocker")
        };
        assert_eq!(error.wait().0, WaitReason::ReviewPublicationBlocked);
        let store = service.state.lock().await;
        let record = store.store.review_publication(TASK, &instance).unwrap();
        let posts = remote.posts.lock().unwrap();
        if author == 42 {
            assert!(matches!(error, PublicationError::SameAuthor));
            assert!(record.is_none());
            assert!(posts.is_empty());
        } else {
            let Delivery::Denied(status) = delivery else {
                unreachable!()
            };
            let record = record.unwrap();
            assert_eq!(
                record.outcome,
                if status == StatusCode::UNPROCESSABLE_ENTITY {
                    ReviewPublicationOutcome::Refused
                } else {
                    ReviewPublicationOutcome::AccessRefused
                }
            );
            let receipt = format!(
                "GitHub HTTP {}: Review publication refused by repository policy",
                status.as_u16()
            );
            assert_eq!(record.response.as_deref(), Some(receipt.as_str()));
            let (_, WaitDetail::Blocked(cause)) = error.wait() else {
                panic!("expected owner action detail")
            };
            assert_eq!(error.to_string(), cause);
            assert!(
                cause.contains(&receipt)
                    && cause.contains(&record.intent.pull_url)
                    && cause.contains("Move to review")
            );
            assert_eq!(posts.len(), 1);
            assert_eq!(posts[0].0, REVIEWER);
        }
        server.abort();
    }
}

#[tokio::test]
async fn an_external_merge_with_only_a_pending_report_requires_source_acceptance() {
    let remote = ForgeFixture::new(10, Delivery::Saved);
    remote.merged.store(true, Ordering::Relaxed);
    let (_home, service, server) = create_service(&remote).await;
    record_report(&service, Review::Approve).await;
    assert!(matches!(
        advance(&service).await.unwrap(),
        Action::Ask(Question::Accept { .. })
    ));
    assert!(service.task(TASK).await.unwrap().task.verdict().is_none());
    assert!(remote.posts.lock().unwrap().is_empty());
    server.abort();
}

async fn aged_claim(service: &Service, instance: &str) -> (ReviewIntent, ReviewBody) {
    let row = service.task(TASK).await.unwrap();
    let body = review_body(
        &row.task.run().unwrap().launch().instance,
        "Synthetic summary",
        &[],
    );
    let intent = ReviewIntent {
        instance: instance.into(),
        pull_url: forge_pull(&service.fixture().start)["html_url"]
            .as_str()
            .unwrap()
            .into(),
        head: service.fixture().start.clone(),
        decision: Review::Approve,
        author: NonZeroU64::new(11).unwrap(),
        pull_author: NonZeroU64::new(10).unwrap(),
        body_digest: body.digest.clone(),
    };
    let mut state = service.state.lock().await;
    let at = event("fixture").at - FINAL_RETRY_DELAY_MS - REVIEW_GRACE_MS;
    assert!(
        state
            .store
            .claim_review_publication(TASK, &intent, None, at)
            .unwrap()
            .is_some()
    );
    (intent, body)
}

#[tokio::test]
async fn claimed_review_survives_reopen_and_resubmits_once_after_complete_absence() {
    let remote = ForgeFixture::new(10, Delivery::Lost);
    remote.visible.store(false, Ordering::Relaxed);
    let (_home, mut service, server) = create_service(&remote).await;
    let instance = record_report(&service, Review::Approve).await;
    let (intent, body) = aged_claim(&service, &instance).await;
    service = restart_service(service, &remote);
    assert!(remote.posts.lock().unwrap().is_empty());
    for _ in 0..2 {
        assert!(matches!(
            advance(&service).await,
            Err(ServiceError::ReviewPublication(
                PublicationError::UnknownDelivery
            ))
        ));
        service = restart_service(service, &remote);
        let state = service.state.lock().await;
        let record = state
            .store
            .review_publication(TASK, &instance)
            .unwrap()
            .unwrap();
        assert_eq!(record.intent, intent);
        assert_eq!(record.outcome, ReviewPublicationOutcome::Resubmitted);
    }
    assert!(remote.reads.load(Ordering::Relaxed) <= 5);
    let traffic = remote.traffic.lock().unwrap().clone();
    let post = traffic.iter().position(|event| *event == "post").unwrap();
    assert!(
        traffic[..post].contains(&"inventory"),
        "absence must be checked before resubmission"
    );
    remote.visible.store(true, Ordering::Relaxed);
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Advance(Phase::Merging)
    );
    let posts = remote.posts.lock().unwrap();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].0, OPERATOR);
    assert_eq!(
        posts[0].1,
        json!({"body":body.text, "event":"APPROVE","commit_id":intent.head})
    );
    server.abort();
}

#[tokio::test]
async fn late_marker_at_claim_time_settles_the_original_without_another_post() {
    let remote = ForgeFixture::new(10, Delivery::Saved);
    remote.visible.store(false, Ordering::Relaxed);
    remote.visible_at_inventory.store(2, Ordering::Relaxed);
    let (_home, service, server) = create_service(&remote).await;
    let instance = record_report(&service, Review::Approve).await;
    let (intent, body) = aged_claim(&service, &instance).await;
    *remote.remote.lock().unwrap() = Some(json!({
        "id": 17, "user": {"id": intent.author, "login": "fixture-reviewer"},
        "commit_id": intent.head, "state": "APPROVED", "body": body.text
    }));
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Advance(Phase::Merging)
    );
    assert!(remote.posts.lock().unwrap().is_empty());
    let state = service.state.lock().await;
    let record = state
        .store
        .review_publication(TASK, &instance)
        .unwrap()
        .unwrap();
    assert!(matches!(record.outcome, ReviewPublicationOutcome::Verified(id) if id.get() == 17));
    server.abort();
}

#[tokio::test]
async fn aged_marker_free_resubmission_gets_one_final_bound_attempt() {
    for visible in [true, false] {
        let remote = ForgeFixture::new(10, Delivery::Lost);
        remote.visible.store(visible, Ordering::Relaxed);
        let (_home, mut service, server) = create_service(&remote).await;
        let instance = record_report(&service, Review::Approve).await;
        let (intent, body) = aged_claim(&service, &instance).await;
        {
            let mut state = service.state.lock().await;
            let previous = state
                .store
                .review_publication(TASK, &instance)
                .unwrap()
                .unwrap();
            let at = event("fixture").at - FINAL_RETRY_DELAY_MS;
            assert_eq!(
                state
                    .store
                    .claim_review_publication(TASK, &intent, Some(&previous), at)
                    .unwrap(),
                Some(ReviewPublicationOutcome::Resubmitted)
            );
        }
        service = restart_service(service, &remote);
        let result = advance(&service).await;
        // The simulated gateway also advertises an empty quota. Its account-wide
        // deferral keeps the immediate readback off the wire. Reopen the service
        // to observe exactly what the persisted final claim permits.
        assert!(matches!(
            result,
            Err(ServiceError::ReviewTransitionDeferred { .. })
        ));
        service = restart_service(service, &remote);
        let result = advance(&service).await;
        if visible {
            assert_eq!(result.unwrap(), Action::Advance(Phase::Merging));
        } else {
            let error = result.unwrap_err();
            let ServiceError::ReviewPublication(blocked) = error else {
                panic!("expected owner action")
            };
            let (wait, WaitDetail::Blocked(cause)) = blocked.wait() else {
                panic!("expected owner action detail")
            };
            assert!(cause.contains("GitHub HTTP 502") && cause.contains(&intent.pull_url));
            assert_eq!(wait, WaitReason::ReviewPublicationBlocked);
            assert!(cause.contains("Move to review"));
            service = restart_service(service, &remote);
            assert_eq!(
                advance(&service).await.unwrap_err().to_string(),
                blocked.to_string()
            );
            remote.visible.store(true, Ordering::Relaxed);
            assert_eq!(
                advance(&service).await.unwrap(),
                Action::Advance(Phase::Merging)
            );
        }
        let posts = remote.posts.lock().unwrap();
        assert_eq!(
            posts.as_slice(),
            &[(
                OPERATOR.to_owned(),
                json!({
                    "body": body.text, "event": "APPROVE", "commit_id": intent.head,
                })
            )]
        );
        server.abort();
    }
}

#[tokio::test]
async fn dispatch_stopped_after_unauthorized_post_keeps_the_claim_pending() {
    let remote = ForgeFixture::new(10, Delivery::StopAtUnauthorized);
    let (_home, service, server) = create_service(&remote).await;
    select_reviewer(&service, 42, "selected-reviewer");
    let instance = record_report(&service, Review::Approve).await;
    let (result, ()) = tokio::join!(advance(&service), async {
        remote.posted.notified().await;
        service
            .state
            .lock()
            .await
            .settings
            .dispatch
            .get_or_insert_with(Default::default)
            .mode = DispatchMode::Stopped;
        remote.respond.notify_one();
    });
    assert_eq!(result.unwrap(), Action::Wait(WaitReason::Stopping));
    let store = Store::open(&service.storage).unwrap();
    assert_eq!(
        store
            .review_publication(TASK, &instance)
            .unwrap()
            .unwrap()
            .outcome,
        ReviewPublicationOutcome::Pending
    );
    assert_eq!(remote.posts.lock().unwrap().len(), 1);
    server.abort();
}

/// Save the Dispatch mode the way the board does.
async fn set_dispatch(api: &Router, mode: &str) {
    let request = |method: &str, body: String| {
        Request::builder()
            .method(method)
            .uri("/v1/settings/dispatch")
            .header("host", "127.0.0.1:9")
            .header("authorization", format!("Bearer {}", "02".repeat(32)))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    };
    let saved = api.clone().oneshot(request("GET", String::new())).await;
    let saved = to_bytes(saved.unwrap().into_body(), 64 * 1024).await;
    let mut saved: Value = serde_json::from_slice(&saved.unwrap()).unwrap();
    saved["value"]["mode"] = mode.into();
    let update = json!({"revision": saved["revision"], "value": saved["value"]});
    let response = api
        .clone()
        .oneshot(request("PUT", update.to_string()))
        .await;
    assert_eq!(response.unwrap().status(), StatusCode::OK);
}

/// Publish Stop while the pass is inside its last preflight read, or while its
/// write waits for the account behind another request.
async fn stop_before_egress(
    service: &Service,
    remote: &ForgeFixture,
    api: &Router,
    write: &str,
    queued: bool,
) {
    let (route, nth, waiting) = if write == "merge" {
        assert_eq!(
            service.task(TASK).await.unwrap().task.phase(),
            Phase::Merging
        );
        // The pass and the merge preflight each read the PR and its checks.
        // The merge's third PR read already holds the write's account turn, so a
        // queued request has to join ahead of it, during the preflight checks.
        let (route, nth) = if queued { ("graphql", 2) } else { ("pull", 3) };
        (route, nth, WaitReason::DispatchPaused)
    } else {
        ("inventory", 1, WaitReason::Stopping)
    };
    let sent = || {
        if write == "merge" {
            remote.merges.lock().unwrap().len()
        } else {
            remote.posts.lock().unwrap().len()
        }
    };
    remote.hold_nth(route, nth);
    let (result, ()) = tokio::join!(advance(service), async {
        remote.held.notified().await;
        if !queued {
            set_dispatch(api, "stopped").await;
            remote.release.notify_one();
            return;
        }
        let mut ahead = std::pin::pin!(service.forge.authenticated_user());
        // One poll joins the account queue behind the stalled preflight.
        let joined = poll_fn(|context| Poll::Ready(ahead.as_mut().poll(context))).await;
        assert!(joined.is_pending());
        remote.hold_nth("user", 1);
        remote.release.notify_one();
        let (user, ()) = tokio::join!(ahead, async {
            remote.held.notified().await;
            set_dispatch(api, "stopped").await;
            remote.release.notify_one();
        });
        user.unwrap();
    });
    assert_eq!(result.unwrap(), Action::Wait(waiting));
    assert_eq!(sent(), 0, "{write}, queued: {queued}");
    // A withheld merge was never sent, so there is no attempt on record.
    let head = service.fixture().start.clone();
    let pull_url = forge_pull(&head)["html_url"].as_str().unwrap().to_owned();
    let attempts = service
        .state
        .lock()
        .await
        .store
        .merge_attempts(TASK, &pull_url, &head);
    assert_eq!(attempts.unwrap(), None);
    // Paused drains admitted work, so it permits the write again.
    set_dispatch(api, if queued { "paused" } else { "running" }).await;
    let resumed = advance(service).await;
    assert_eq!(sent(), 1, "{write}, queued: {queued}: {resumed:?}");
    if write == "merge" {
        assert_eq!(
            remote.merges.lock().unwrap()[0],
            json!({"sha": head, "merge_method": "merge"})
        );
    } else {
        assert_eq!(resumed.unwrap(), Action::Advance(Phase::Merging));
        let posts = remote.posts.lock().unwrap();
        assert_eq!(posts[0].1["commit_id"], json!(head));
        assert_eq!(posts[0].1["event"], "APPROVE");
    }
}

#[tokio::test]
async fn acknowledged_stop_withholds_review_and_merge_until_dispatch_permits_them() {
    for queued in [false, true] {
        let remote = ForgeFixture::new(10, Delivery::Saved);
        let (_home, service, server) = create_service(&remote).await;
        let service = Arc::new(service);
        let operator = crate::Controller {
            credential: [2; 32],
            authority: nucleus_core::Authority::Operator {
                actor: "fixture".into(),
            },
        };
        let api = crate::router(service.clone(), [operator]);
        record_report(&service, Review::Approve).await;
        for write in ["review", "merge"] {
            if queued && write == "merge" {
                set_dispatch(&api, "running").await;
            }
            Box::pin(stop_before_egress(&service, &remote, &api, write, queued)).await;
        }
        server.abort();
    }
}

#[tokio::test]
async fn missing_submitted_review_gives_unverified_attention() {
    let remote = ForgeFixture::new(10, Delivery::MissingById);
    let (_home, service, server) = create_service(&remote).await;
    record_report(&service, Review::Approve).await;
    for _ in 0..2 {
        assert!(matches!(
            advance(&service).await,
            Err(ServiceError::ReviewPublication(
                PublicationError::Unverified
            ))
        ));
    }
    assert_eq!(remote.posts.lock().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn throttled_resubmission_waits_for_the_server_deadline_after_restart() {
    let remote = ForgeFixture::new(10, Delivery::Throttle("3600"));
    let (_home, service, server) = create_service(&remote).await;
    let instance = record_report(&service, Review::Approve).await;
    aged_claim(&service, &instance).await;
    let before = SystemTime::now();
    let result = advance(&service).await;
    let Err(ServiceError::ReviewTransitionDeferred { until }) = &result else {
        panic!("expected a definite throttle");
    };
    let until = *until;
    assert!(until >= before + std::time::Duration::from_hours(1));
    let row = service.task(TASK).await.unwrap();
    {
        let mut state = service.state.lock().await;
        assert!(
            service
                .take_ready(
                    &mut state,
                    tokio::time::Instant::now(),
                    &std::collections::BTreeSet::new(),
                    &mut None,
                )
                .is_some()
        );
    }
    service
        .schedule_result(&row, &result, crate::schedule::Priority::Effect)
        .await
        .unwrap();
    assert_eq!(
        crate::task_wait(&row, &result).0,
        Some(WaitReason::ForgeUnknown)
    );
    let deadline = {
        let mut state = service.state.lock().await;
        let deadline = state.schedule.due(TASK).unwrap();
        assert!(deadline >= tokio::time::Instant::now() + std::time::Duration::from_mins(59));
        state
            .observe_wait_detail(
                &row.task,
                Some(WaitReason::ForgeUnknown),
                Some(WaitDetail::Observation("Updated wording.")),
            )
            .unwrap();
        assert_eq!(state.schedule.due(TASK), Some(deadline));
        assert_eq!(state.wait_reason(TASK), Some(WaitReason::ForgeUnknown));
        deadline
    };
    assert_eq!(
        service.state.lock().await.schedule.due(TASK),
        Some(deadline)
    );
    let service = restart_service(service, &remote);
    assert!(matches!(advance(&service).await,
        Err(ServiceError::ReviewTransitionDeferred { until: retained }) if retained == until));
    assert_eq!(remote.posts.lock().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn changed_review_authority_invalidates_publication_wait_with_same_label() {
    let remote = ForgeFixture::new(42, Delivery::Saved);
    let (_home, service, server) = create_service(&remote).await;
    select_reviewer(&service, 42, "selected-reviewer");
    let head = service.fixture().start.clone();
    let (seed, credential, _) = reservation(TASK, Entry::ReviewEntry, &head);
    let instance = seed.run().unwrap().launch().instance.clone();
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &seed,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    let (_other_home, other) = registry_fixture(GitHub::new("fixture").unwrap());
    other
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &seed,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    for (target, decision) in [(&service, Review::Approve), (&other, Review::Changes)] {
        target
            .report(
                TASK,
                &instance,
                credential.as_bytes(),
                Report::Review {
                    head: head.clone(),
                    decision,
                    summary: "Synthetic summary".into(),
                    finding_titles: Vec::new(),
                    no_code_defect: false,
                },
            )
            .await
            .unwrap();
    }
    let result = advance(&service).await;
    assert!(matches!(
        result,
        Err(ServiceError::ReviewPublication(
            PublicationError::SameAuthor
        ))
    ));
    let operator = nucleus_core::Authority::Operator {
        actor: "fixture".into(),
    };
    for target in [&service, &other] {
        target
            .command(
                TASK,
                &operator,
                nucleus_core::Command::Hold("fixture".into()),
            )
            .await
            .unwrap();
    }
    let changed = other.task(TASK).await.unwrap();
    let row = service.task(TASK).await.unwrap();
    assert_ne!(
        row.task.run().unwrap().report(),
        changed.task.run().unwrap().report()
    );
    let (wait, detail) = crate::task_wait(&row, &result);
    assert_eq!(wait, Some(WaitReason::ReviewPublicationBlocked));
    let mut state = service.state.lock().await;
    state.observe_wait_detail(&row.task, wait, detail).unwrap();
    let before = crate::titles::task_state_label(
        &row.task,
        state.wait_reason(TASK),
        state.wait_detail(TASK),
    );
    let (after_wait, changed_label) = state
        .task_wait_transition(&row.task, &changed.task)
        .unwrap();
    assert_eq!(after_wait, None);
    assert!(!changed_label);
    assert_eq!(
        before,
        crate::titles::task_state_label(&changed.task, after_wait, state.wait_detail(TASK))
    );
    service
        .commit(&mut state, &row, &changed.task, &event("fixture"), None)
        .unwrap();
    assert_eq!(state.wait_reason(TASK), None);
    server.abort();
}

#[tokio::test]
async fn repeated_throttles_allow_later_publication_and_recheck_the_original_on_resubmission() {
    for resubmission in [false, true] {
        Box::pin(assert_throttled_publication(resubmission)).await;
    }
}

async fn assert_throttled_publication(resubmission: bool) {
    let remote = ForgeFixture::new(10, Delivery::Throttle("0"));
    let (_home, mut service, server) = create_service(&remote).await;
    let instance = record_report(&service, Review::Approve).await;
    if resubmission {
        aged_claim(&service, &instance).await;
    }
    for attempt in 1..=2 {
        let Err(ServiceError::ReviewTransitionDeferred { until }) = advance(&service).await else {
            panic!("expected GitHub to defer attempt {attempt}");
        };
        service = restart_service(service, &remote);
        let retained = service
            .state
            .lock()
            .await
            .store
            .review_publication(TASK, &instance)
            .unwrap()
            .unwrap();
        assert_eq!(
            retained.outcome,
            if resubmission {
                ReviewPublicationOutcome::ResubmissionDeferred(until)
            } else {
                ReviewPublicationOutcome::Deferred(until)
            }
        );
    }
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Advance(Phase::Merging)
    );
    let posts = remote.posts.lock().unwrap();
    assert_eq!(posts.len(), 3);
    // Each resubmission reconciles the original, including after the successful POST.
    assert!(remote.reads.load(Ordering::Relaxed) <= if resubmission { 9 } else { 7 });
    if resubmission {
        let traffic = remote.traffic.lock().unwrap();
        for (index, event) in traffic
            .iter()
            .enumerate()
            .filter(|(_, event)| **event == "post")
        {
            let previous = traffic[..index]
                .iter()
                .rposition(|event| *event == "post")
                .map_or(0, |i| i + 1);
            assert!(
                traffic[previous..index].contains(&"inventory"),
                "resubmission requires a fresh inventory before {event}"
            );
        }
    }
    assert!(posts.iter().all(|post| post == &posts[0]));
    server.abort();
}
