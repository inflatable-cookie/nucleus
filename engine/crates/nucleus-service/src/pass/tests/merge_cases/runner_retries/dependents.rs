//! Checks that fail beside a runner shortage: consequences, doubts and real failures.

use super::*;

const COVERAGE: &str = "Process coverage";
const CI: &str = "
name: CI
on:
  pull_request:
jobs:
  platform-changes:
    name: Classify platform-sensitive changes
    runs-on: ubuntu-latest
  linux:
    name: Linux
    runs-on: ubuntu-latest
  macos-process-nextest:
    name: macOS (arm64)
    needs: platform-changes
    runs-on: macos-15
  process-coverage:
    name: Process coverage
    needs: [platform-changes, linux, macos-process-nextest]
    if: always()
    runs-on: ubuntu-latest
  unit:
    name: Unit tests
    runs-on: ubuntu-latest
";

fn failed(name: &str, run: u64, started_ms: u64) -> Value {
    let at = OffsetDateTime::from_unix_timestamp_nanos(i128::from(started_ms) * 1_000_000)
        .unwrap()
        .format(&Rfc3339)
        .unwrap();
    json!({
        "__typename": "CheckRun",
        "name": name,
        "detailsUrl": format!("https://github.com/{REPOSITORY}/actions/runs/{run}/job/157948084062"),
        "startedAt": at,
        "conclusion": "FAILURE",
        "isRequired": true,
        "steps": { "totalCount": 3 },
        "checkSuite": { "workflowRun": { "databaseId": run, "runAttempt": 1 } }
    })
}

fn in_attempt(mut check: Value, attempt: u64) -> Value {
    check["checkSuite"]["workflowRun"]["runAttempt"] = json!(attempt);
    check
}

fn failure(attempt: u64, link: ShortageLink) -> ShortageFailure {
    ShortageFailure {
        check: COVERAGE.into(),
        run: WorkflowRunRef {
            run_id: RUN,
            run_attempt: attempt,
        },
        link,
    }
}

async fn shortage() -> (
    tempfile::TempDir,
    Service,
    Facts,
    tokio::task::JoinHandle<()>,
) {
    let (home, mut service) = registry_fixture(GitHub::new("unused-fixture").unwrap());
    let head = service.fixture().start.clone();
    let (forge, facts, server) = serve_runners(&head).await;
    service.forge = forge;
    seed(&service, &head).await;
    facts.lock().unwrap().workflow = (StatusCode::OK, CI.into());
    (home, service, facts, server)
}

async fn journal(service: &Service) -> Value {
    let history = service.history(ID, None, 50).await.unwrap();
    let entry = history
        .iter()
        .find(|entry| entry.content.kind == "runner_rerun")
        .unwrap();
    serde_json::from_str(&entry.content.detail).unwrap()
}

#[tokio::test]
async fn an_aggregator_that_needs_the_starved_job_stays_part_of_the_shortage() {
    // The aggregator is often the only required check.
    for optional in [Vec::new(), vec![MACOS]] {
        let (_home, service, facts, server) = shortage().await;
        let mut cancelled = START;
        facts.lock().unwrap().optional = optional;
        for attempt in 1_u32..=3 {
            {
                let mut facts = facts.lock().unwrap();
                facts.attempt = attempt.into();
                facts.cancelled_ms = cancelled;
                facts.beside = vec![in_attempt(
                    failed(COVERAGE, RUN, cancelled + 14_000),
                    attempt.into(),
                )];
            }
            let failures = [failure(attempt.into(), ShortageLink::Needs(MACOS.into()))];
            let retry = cancelled + ((2 * MINUTE) << (attempt - 1));
            assert_waiting_with(
                &service,
                retry - 1,
                (attempt - 1, Some(retry), false),
                &failures,
            )
            .await;
            let next = retry + ((2 * MINUTE) << attempt);
            assert_waiting_with(&service, retry, (attempt, Some(next), false), &failures).await;
            assert_eq!(
                facts.lock().unwrap().reruns,
                usize::try_from(attempt).unwrap()
            );
            assert_eq!(
                journal(&service).await["failures"][0]["link"],
                json!({"needs": MACOS})
            );
            cancelled = next;
        }
        facts.lock().unwrap().check_conclusion = "SUCCESS";
        assert_eq!(
            step(&service, cancelled).await,
            Action::Advance(Phase::Closing)
        );
        server.abort();
    }
}

#[tokio::test]
async fn an_unproven_failure_gets_one_rerun_before_the_worker() {
    let unmapped = CI.replace("name: Process coverage", "name: Renamed");
    for workflow in [
        (StatusCode::NOT_FOUND, String::new()),
        (StatusCode::OK, "jobs: [".into()),
        (StatusCode::OK, unmapped),
    ] {
        let (_home, service, facts, server) = shortage().await;
        {
            let mut facts = facts.lock().unwrap();
            facts.workflow = workflow;
            facts.beside = vec![failed(COVERAGE, RUN, START + 14_000)];
        }
        for (offset, reruns) in [(0, 0), (2, 1), (3, 1), (7, 1)] {
            let action = step(&service, START + offset * MINUTE).await;
            assert!(
                matches!(
                    &action,
                    Action::WaitForGitHubRunners { failures, .. }
                        if matches!(failures[0].link, ShortageLink::Unproven(_))
                ),
                "{action:?}"
            );
            let row = service.task(ID).await.unwrap();
            assert_eq!(row.task.phase(), Phase::Merging);
            let (_, detail) = crate::wait::task_wait(&row, &Ok(action));
            let Some(crate::WaitDetail::GitHubRunners(detail)) = detail else {
                panic!("runner wait detail");
            };
            assert!(detail.contains("It gets one rerun"), "{detail}");
            assert_eq!(facts.lock().unwrap().reruns, reruns);
        }
        {
            let mut facts = facts.lock().unwrap();
            facts.attempt = 2;
            facts.cancelled_ms = START + 8 * MINUTE;
            facts.beside = vec![in_attempt(
                failed(COVERAGE, RUN, START + 8 * MINUTE + 14_000),
                2,
            )];
        }
        assert_eq!(
            step(&service, START + 9 * MINUTE).await,
            Action::Advance(Phase::Working)
        );
        assert_eq!(facts.lock().unwrap().reruns, 1);
        assert_eq!(journal(&service).await["workerChecks"], json!([COVERAGE]));
        server.abort();
    }
}

#[tokio::test]
async fn a_failed_graph_read_is_repeated_without_spending_the_rerun() {
    let (_home, service, facts, server) = shortage().await;
    {
        let mut facts = facts.lock().unwrap();
        facts.workflow.0 = StatusCode::BAD_GATEWAY;
        facts.beside = vec![failed(COVERAGE, RUN, START + 14_000)];
    }
    assert_eq!(
        step(&service, START + 2 * MINUTE).await,
        Action::Wait(WaitReason::ForgeUnknown)
    );
    {
        let mut facts = facts.lock().unwrap();
        assert_eq!(facts.reruns, 0);
        facts.workflow.0 = StatusCode::OK;
    }
    assert_waiting_with(
        &service,
        START + 2 * MINUTE,
        (1, Some(START + 6 * MINUTE), false),
        &[failure(1, ShortageLink::Needs(MACOS.into()))],
    )
    .await;
    server.abort();
}

#[tokio::test]
async fn failures_that_are_not_consequences_wake_the_worker() {
    let after = START + 14_000;
    for (case, beside, macos) in [
        (
            "no needs path to the cancelled job",
            failed("Unit tests", RUN, after),
            "CANCELLED",
        ),
        (
            "another workflow run",
            failed(COVERAGE, RUN + 1, after),
            "CANCELLED",
        ),
        (
            "started before the cancellation",
            failed(COVERAGE, RUN, START - 1_000),
            "CANCELLED",
        ),
        (
            "no runner-unavailable job in the run",
            failed(COVERAGE, RUN, after),
            "FAILURE",
        ),
    ] {
        let (_home, service, facts, server) = shortage().await;
        {
            let mut facts = facts.lock().unwrap();
            facts.beside = vec![beside];
            facts.check_conclusion = macos;
        }
        assert_eq!(
            step(&service, START + 2 * MINUTE).await,
            Action::Advance(Phase::Working),
            "{case}"
        );
        assert_eq!(facts.lock().unwrap().reruns, 0, "{case}");
        server.abort();
    }
}

#[tokio::test]
async fn a_dependent_failure_that_recurs_once_the_job_ran_wakes_the_worker() {
    let (_home, service, facts, server) = shortage().await;
    facts.lock().unwrap().beside = vec![failed(COVERAGE, RUN, START + 14_000)];
    assert_waiting_with(
        &service,
        START + 2 * MINUTE,
        (1, Some(START + 6 * MINUTE), false),
        &[failure(1, ShortageLink::Needs(MACOS.into()))],
    )
    .await;
    {
        let mut facts = facts.lock().unwrap();
        facts.attempt = 2;
        facts.check_conclusion = "RAN";
        facts.beside = vec![in_attempt(failed(COVERAGE, RUN, START + 5 * MINUTE), 2)];
    }
    assert_eq!(
        step(&service, START + 6 * MINUTE).await,
        Action::Advance(Phase::Working)
    );
    assert_eq!(facts.lock().unwrap().reruns, 1);
    server.abort();
}
