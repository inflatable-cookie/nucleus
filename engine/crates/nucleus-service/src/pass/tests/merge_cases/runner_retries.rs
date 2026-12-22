use std::sync::Mutex;

use axum::extract::{Path, State};
use nucleus_core::{ShortageFailure, ShortageLink, WorkflowRunRef};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::*;

mod dependents;

const ID: &str = "runner-shortage";
const RUN: u64 = 47_837_171_931;
const FIRST_JOB: u64 = 60_000_000_000;
/// A cancelled job whose annotations GitHub fails to return.
const UNREAD_JOB: u64 = 70_000_000_000;
const START: u64 = 1_800_000_000_000;
const MINUTE: u64 = 60_000;
const DAY: u64 = 24 * 60 * MINUTE;
/// The cancelled job in `pre_start_graph`.
const MACOS: &str = "macOS (arm64)";

struct GitHubFacts {
    head: Head,
    base: Head,
    attempt: u64,
    reported_job_attempt: Option<u64>,
    cancelled_ms: u64,
    run_status: &'static str,
    annotations: StatusCode,
    has_annotation: bool,
    runner_found: bool,
    check_conclusion: &'static str,
    reruns: usize,
    merged: bool,
    /// Checks reported beside the cancelled job.
    beside: Vec<Value>,
    optional: Vec<&'static str>,
    workflow: (StatusCode, String),
    run_read: StatusCode,
    event: &'static str,
    /// The workflow file's version at the fork point, then at each newer base
    /// commit. The head has `v1`.
    base_files: Vec<&'static str>,
    base_event: Option<&'static str>,
    /// Reruns of any run but the shortage's, in order.
    other_reruns: Vec<u64>,
    other_attempt: u64,
    other_status: &'static str,
    /// By default a rerun's delivery stays unknown.
    rerun_reply: StatusCode,
}

type Facts = Arc<Mutex<GitHubFacts>>;

/// The base's commits, oldest first. The first is in the head.
fn base_commit(index: usize) -> String {
    format!("{index:040x}")
}

impl GitHubFacts {
    /// Answer the query for the workflow file at each commit.
    fn files(&self, query: &str) -> Value {
        let events = self.base_event.map(|event| json!({"__typename": event}));
        let mut repository = json!({"pullRequest": {"timelineItems": {
            "nodes": events.into_iter().collect::<Vec<_>>()
        }}});
        for field in query
            .split_whitespace()
            .filter(|field| field.contains(":object("))
        {
            let (alias, rest) = field.split_once(':').unwrap();
            let expression = rest.split('"').nth(1).unwrap();
            let (sha, path) = expression.split_once(':').unwrap();
            assert_eq!(path, ".github/workflows/ci.yml");
            let version = if sha == self.head.to_string() {
                "v1"
            } else {
                let index = usize::from_str_radix(sha, 16).unwrap();
                self.base_files[index]
            };
            repository[alias] = json!({"oid": version});
        }
        json!({"data": {"repository": repository}})
    }

    fn graph(&self) -> Value {
        let mut graph = if self.check_conclusion == "SUCCESS" {
            forge_checks(&self.head)
        } else {
            let mut graph = pre_start_graph(&self.head, RUN, self.attempt);
            let check = &mut graph["data"]["repository"]["pullRequest"]["statusCheckRollup"]["contexts"]
                ["nodes"][1];
            check["detailsUrl"] = json!(format!(
                "https://github.com/{REPOSITORY}/actions/runs/{RUN}/job/{}",
                FIRST_JOB + self.attempt
            ));
            check["completedAt"] = json!(rfc3339(self.cancelled_ms));
            if self.check_conclusion == "FAILURE" {
                check["conclusion"] = json!("FAILURE");
                check["steps"]["totalCount"] = json!(4);
            }
            if self.check_conclusion == "RAN" {
                check["conclusion"] = json!("SUCCESS");
                check["steps"]["totalCount"] = json!(4);
            }
            check["isRequired"] = json!(!self.optional.contains(&MACOS));
            graph["data"]["repository"]["pullRequest"]["statusCheckRollup"]["contexts"]["nodes"]
                .as_array_mut()
                .unwrap()
                .extend(self.beside.iter().cloned());
            graph
        };
        graph["data"]["repository"]["pullRequest"]["baseRefOid"] = json!(self.base);
        graph
    }

    fn pull(&self) -> Value {
        let mut pull = forge_pull(&self.head);
        pull["head"]["ref"] = json!(format!("ns-{ID}"));
        pull["base"]["sha"] = json!(self.base);
        pull["draft"] = json!(false);
        if self.merged {
            pull["state"] = json!("closed");
            pull["merged"] = json!(true);
            pull["merge_commit_sha"] = json!("f".repeat(40));
        }
        pull
    }
}

fn rfc3339(ms: u64) -> String {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap()
        .format(&Rfc3339)
        .unwrap()
}

async fn github_job(State(facts): State<Facts>, Path(job): Path<u64>) -> Json<Value> {
    let facts = facts.lock().unwrap();
    assert!(job == UNREAD_JOB || job == FIRST_JOB + facts.attempt);
    let completed = rfc3339(facts.cancelled_ms);
    Json(json!({
        "id": job,
        "run_id": RUN,
        "run_attempt": facts.reported_job_attempt.unwrap_or(facts.attempt),
        "head_sha": facts.head,
        "check_run_url": format!("https://api.github.com/repos/{REPOSITORY}/check-runs/{job}"),
        "status": "completed",
        "conclusion": "cancelled",
        "completed_at": completed,
        "steps": [],
        "runner_id": if facts.runner_found { 789 } else { 0 },
        "runner_name": if facts.runner_found { "GitHub Actions 5" } else { "" }
    }))
}

async fn github_annotations(State(facts): State<Facts>, Path(job): Path<u64>) -> impl IntoResponse {
    let facts = facts.lock().unwrap();
    assert!(job == UNREAD_JOB || job == FIRST_JOB + facts.attempt);
    (
        if job == UNREAD_JOB {
            StatusCode::BAD_GATEWAY
        } else {
            facts.annotations
        },
        Json(if facts.has_annotation {
            json!([{
                "path": ".github",
                "start_line": 1,
                "end_line": 1,
                "annotation_level": "failure",
                "title": "Job cancelled",
                "message": "The job was not acquired by Runner of type hosted even after multiple attempts",
                "raw_details": null
            }])
        } else {
            json!([])
        }),
    )
}

/// What the forge reads about workflow runs and their job graph.
fn workflow_routes() -> Router<Facts> {
    Router::new()
        .route(
            &format!("/repos/{REPOSITORY}/actions/runs"),
            get(|State(facts): State<Facts>| async move {
                let facts = facts.lock().unwrap();
                Json(json!({"total_count": 3, "workflow_runs": [{
                    "id": RUN, "run_attempt": facts.attempt, "head_sha": facts.head,
                    "status": facts.run_status
                }, {
                    "id": RUN + 1, "run_attempt": facts.other_attempt, "head_sha": facts.head,
                    "status": facts.other_status
                }, {
                    "id": RUN + 2, "run_attempt": 1, "head_sha": facts.head,
                    "status": "completed"
                }]}))
            }),
        )
        .route(
            &format!("/repos/{REPOSITORY}/actions/runs/{RUN}"),
            get(|State(facts): State<Facts>| async move {
                let facts = facts.lock().unwrap();
                let body = Json(json!({
                    "id": RUN, "run_attempt": facts.attempt, "head_sha": facts.head,
                    "path": ".github/workflows/ci.yml", "event": facts.event,
                    "status": facts.run_status, "referenced_workflows": []
                }));
                (facts.run_read, body)
            }),
        )
        .route(
            &format!("/repos/{REPOSITORY}/compare/{{range}}"),
            get(
                |State(facts): State<Facts>, Path(range): Path<String>| async move {
                    let facts = facts.lock().unwrap();
                    assert_eq!(range, format!("{}...main", facts.head));
                    let commits = facts
                        .base_files
                        .iter()
                        .enumerate()
                        .skip(1)
                        .map(|(index, _)| {
                            json!({
                                "sha": base_commit(index),
                                "parents": [{"sha": base_commit(index - 1)}]
                            })
                        });
                    let commits = commits.collect::<Vec<_>>();
                    Json(json!({"total_commits": commits.len(), "commits": commits}))
                },
            ),
        )
        .route(
            &format!("/repos/{REPOSITORY}/contents/.github/workflows/ci.yml"),
            get(
                |State(facts): State<Facts>, uri: axum::http::Uri| async move {
                    let facts = facts.lock().unwrap();
                    assert_eq!(uri.query(), Some(format!("ref={}", facts.head).as_str()));
                    facts.workflow.clone()
                },
            ),
        )
}

async fn serve_runners(head: &Head) -> (GitHub, Facts, tokio::task::JoinHandle<()>) {
    let facts = Arc::new(Mutex::new(GitHubFacts {
        head: head.clone(),
        base: head.clone(),
        attempt: 1,
        reported_job_attempt: None,
        cancelled_ms: START,
        run_status: "completed",
        annotations: StatusCode::OK,
        has_annotation: true,
        runner_found: false,
        check_conclusion: "CANCELLED",
        reruns: 0,
        merged: false,
        beside: Vec::new(),
        optional: Vec::new(),
        workflow: (StatusCode::NOT_FOUND, String::new()),
        run_read: StatusCode::OK,
        event: "pull_request",
        base_files: vec!["v1"],
        base_event: None,
        other_reruns: Vec::new(),
        other_attempt: 1,
        other_status: "completed",
        rerun_reply: StatusCode::BAD_GATEWAY,
    }));
    let (forge, server) = serve_forge(
        Router::new()
            .route(
                &format!("/repos/{REPOSITORY}/pulls/1"),
                get(|State(facts): State<Facts>| async move { Json(facts.lock().unwrap().pull()) }),
            )
            .route(
                "/graphql",
                post(
                    |State(facts): State<Facts>, Json(body): Json<Value>| async move {
                        let facts = facts.lock().unwrap();
                        let query = body["query"].as_str().unwrap();
                        Json(if query.contains(":object(") {
                            facts.files(query)
                        } else {
                            facts.graph()
                        })
                    },
                ),
            )
            .route(
                &format!("/repos/{REPOSITORY}/actions/jobs/{{job}}"),
                get(github_job),
            )
            .route(
                &format!("/repos/{REPOSITORY}/check-runs/{{job}}/annotations"),
                get(github_annotations),
            )
            .merge(workflow_routes())
            .route(
                &format!("/repos/{REPOSITORY}/actions/runs/{{run}}/rerun-failed-jobs"),
                post(
                    |State(facts): State<Facts>, Path(run): Path<u64>| async move {
                        let mut facts = facts.lock().unwrap();
                        assert_eq!(facts.run_status, "completed");
                        if run == RUN {
                            facts.reruns += 1;
                        } else {
                            facts.other_reruns.push(run);
                        }
                        // Keep replaying the old check and run until the test advances them.
                        facts.rerun_reply
                    },
                ),
            )
            .route(
                &format!("/repos/{REPOSITORY}/pulls/1/merge"),
                put(
                    |State(facts): State<Facts>, Json(body): Json<Value>| async move {
                        let mut facts = facts.lock().unwrap();
                        assert_eq!(facts.check_conclusion, "SUCCESS");
                        assert_eq!(body["sha"], json!(facts.head));
                        facts.merged = true;
                        Json(json!({"merged": true, "sha": "f".repeat(40)}))
                    },
                ),
            )
            .with_state(Arc::clone(&facts)),
    )
    .await;
    (forge, facts, server)
}

async fn seed(service: &Service, head: &Head) {
    let project = service.fixture();
    service
        .worktrees()
        .checkout(&project.checkout, REPOSITORY, ID)
        .unwrap()
        .allocate(head)
        .unwrap();
    let (task, _) = code_task_at_merge(ID, head);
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
}

async fn step(service: &Service, at: u64) -> Action {
    service.merge_time.store(at, Ordering::Relaxed);
    let row = service.task(ID).await.unwrap();
    Box::pin(service.advance(&row, &service.host.fixture_pass()))
        .await
        .unwrap()
}

async fn assert_waiting(
    service: &Service,
    at: u64,
    attempts: u32,
    next: Option<u64>,
    exhausted: bool,
) {
    assert_waiting_with(service, at, (attempts, next, exhausted), &[]).await;
}

async fn assert_waiting_with(
    service: &Service,
    at: u64,
    (attempts, next_retry_ms, exhausted): (u32, Option<u64>, bool),
    failures: &[ShortageFailure],
) {
    let before = service.task(ID).await.unwrap();
    let expected = Action::WaitForGitHubRunners {
        attempts,
        next_retry_ms,
        exhausted,
        failures: failures.to_vec(),
    };
    assert_eq!(step(service, at).await, expected);
    let after = service.task(ID).await.unwrap();
    assert_eq!(after.task.phase(), Phase::Merging);
    assert_eq!(after.task.verdict(), before.task.verdict());
    assert_eq!(
        after.version, before.version,
        "waiting must not change the task or launch a worker"
    );
    assert!(after.task.run().is_none());
    let (reason, detail) = crate::wait::task_wait(&after, &Ok(expected));
    assert_eq!(reason, Some(WaitReason::GitHubRunners));
    assert_eq!(
        crate::titles::task_state_label(&after.task, reason, detail.as_ref()),
        "Merging · waiting for GitHub runners"
    );
}

#[tokio::test]
async fn runner_shortage_backs_off_checks_active_runs_and_deduplicates_unknown_delivery() {
    let (_home, mut service) = registry_fixture(GitHub::new("unused-fixture").unwrap());
    let head = service.fixture().start.clone();
    let (forge, facts, server) = serve_runners(&head).await;
    service.forge = forge;
    seed(&service, &head).await;

    assert_waiting(
        &service,
        START + 2 * MINUTE - 1,
        0,
        Some(START + 2 * MINUTE),
        false,
    )
    .await;
    for (offset, state) in [(2, "queued"), (3, "in_progress")] {
        facts.lock().unwrap().run_status = state;
        assert_waiting(&service, START + offset * MINUTE, 0, None, false).await;
        assert_eq!(facts.lock().unwrap().reruns, 0);
    }
    {
        let mut facts = facts.lock().unwrap();
        facts.run_status = "completed";
        facts.attempt = 2;
        facts.reported_job_attempt = Some(1);
    }
    assert_eq!(
        step(&service, START + 4 * MINUTE).await,
        Action::Wait(WaitReason::ForgeUnknown)
    );
    assert_eq!(facts.lock().unwrap().reruns, 0);
    facts.lock().unwrap().reported_job_attempt = None;

    let mut cancelled = START + 2 * MINUTE;
    for (number, delay) in (1_u32..).zip([2, 4, 8, 16, 32, 60, 60]) {
        let retry = cancelled + delay * MINUTE;
        if number > 1 {
            assert_waiting(&service, retry - 1, number - 1, Some(retry), false).await;
        }
        let next_delay = (delay * 2).min(60) * MINUTE;
        assert_waiting(&service, retry, number, Some(retry + next_delay), false).await;
        assert_eq!(
            facts.lock().unwrap().reruns,
            usize::try_from(number).unwrap()
        );
        let replay = retry + next_delay;
        assert_waiting(&service, replay, number, None, false).await;
        assert_eq!(
            facts.lock().unwrap().reruns,
            usize::try_from(number).unwrap()
        );

        cancelled = replay;
        let mut facts = facts.lock().unwrap();
        facts.attempt += 1;
        facts.cancelled_ms = cancelled;
    }

    facts.lock().unwrap().check_conclusion = "SUCCESS";
    assert_eq!(
        step(&service, cancelled).await,
        Action::Advance(Phase::Closing)
    );
    assert!(facts.lock().unwrap().merged);
    server.abort();
}

#[tokio::test]
async fn ordinary_failures_and_unproven_runner_shortages_use_legacy_repair() {
    for (annotations, has_annotation, runner_found, checks_fail) in [
        (StatusCode::OK, false, false, false),
        (StatusCode::FORBIDDEN, false, false, false),
        (StatusCode::OK, true, true, false),
        (StatusCode::OK, true, false, true),
    ] {
        let (_home, mut service) = registry_fixture(GitHub::new("unused-fixture").unwrap());
        let head = service.fixture().start.clone();
        let (forge, facts, server) = serve_runners(&head).await;
        service.forge = forge;
        seed(&service, &head).await;
        {
            let mut facts = facts.lock().unwrap();
            facts.annotations = annotations;
            facts.has_annotation = has_annotation;
            facts.runner_found = runner_found;
            if checks_fail {
                facts.check_conclusion = "FAILURE";
            }
        }
        if !checks_fail {
            for offset in 0..3 {
                assert_eq!(
                    step(&service, START + offset * MINUTE).await,
                    Action::Wait(WaitReason::ChecksPending)
                );
            }
        }
        assert_eq!(
            step(&service, START + 3 * MINUTE).await,
            Action::Advance(Phase::Working)
        );
        assert_eq!(
            facts.lock().unwrap().reruns,
            if checks_fail { 0 } else { 3 }
        );
        assert!(service.task(ID).await.unwrap().task.awaits_check_rerun());
        server.abort();
    }
}

#[tokio::test]
async fn expired_runner_budget_notifies_once_and_the_new_head_has_its_own_budget() {
    let (_home, mut service) = registry_fixture(GitHub::new("unused-fixture").unwrap());
    let head = service.fixture().start.clone();
    let (forge, facts, server) = serve_runners(&head).await;
    service.forge = forge;
    seed(&service, &head).await;

    assert_waiting(&service, START, 0, Some(START + 2 * MINUTE), false).await;
    assert_waiting(&service, START + DAY, 0, None, true).await;
    assert_waiting(&service, START + 2 * DAY, 0, None, true).await;
    assert_eq!(facts.lock().unwrap().reruns, 0);
    let key = format!("runner-shortage-{ID}-{head}");
    let deliveries = service.state.lock().await.store.tell_batch(&key).unwrap();
    assert_eq!(deliveries.len(), 1);
    assert!(deliveries[0].text.contains("never got a runner"));

    let new_head: Head = "e".repeat(40).parse().unwrap();
    {
        let mut facts = facts.lock().unwrap();
        facts.head = new_head.clone();
        facts.cancelled_ms = START + 2 * DAY;
    }
    assert_eq!(
        step(&service, START + 2 * DAY).await,
        Action::Advance(Phase::Reviewing)
    );
    assert_eq!(facts.lock().unwrap().reruns, 0);
    // Apply a fresh approval to exercise the new head's budget independently of the review fixture.
    let (approved, _) = code_task_at_merge(ID, &new_head);
    let row = service.task(ID).await.unwrap();
    service
        .save(&row, approved, &event("fixture_approval"))
        .await
        .unwrap();
    assert_waiting(
        &service,
        START + 2 * DAY,
        0,
        Some(START + 2 * DAY + 2 * MINUTE),
        false,
    )
    .await;
    assert_waiting(
        &service,
        START + 2 * DAY + 2 * MINUTE,
        1,
        Some(START + 2 * DAY + 6 * MINUTE),
        false,
    )
    .await;
    assert_eq!(facts.lock().unwrap().reruns, 1);
    server.abort();
}
