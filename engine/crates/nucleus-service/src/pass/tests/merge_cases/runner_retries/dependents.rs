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
    json!({
        "__typename": "CheckRun",
        "name": name,
        "detailsUrl": format!("https://github.com/{REPOSITORY}/actions/runs/{run}/job/157948084062"),
        "startedAt": rfc3339(started_ms),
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

fn next_attempt(facts: &Facts, attempt: u64, cancelled_ms: u64) {
    let mut facts = facts.lock().unwrap();
    facts.attempt = attempt;
    facts.cancelled_ms = cancelled_ms;
    facts.beside[0] = in_attempt(failed(COVERAGE, RUN, cancelled_ms + 14_000), attempt);
}

#[tokio::test]
async fn a_failed_graph_read_is_repeated_without_spending_the_rerun() {
    let (_home, service, facts, server) = shortage().await;
    {
        let mut facts = facts.lock().unwrap();
        facts.workflow.0 = StatusCode::BAD_GATEWAY;
        facts.beside = vec![failed(COVERAGE, RUN, START + 14_000)];
    }
    let reason = "the workflow file couldn't be read";
    let read_until = START + 7 * MINUTE;
    assert_waiting_with(
        &service,
        START + 2 * MINUTE,
        (0, Some(read_until), false),
        &[failure(1, ShortageLink::Unread(reason.into()))],
    )
    .await;
    {
        let mut facts = facts.lock().unwrap();
        assert_eq!(facts.reruns, 0);
        facts.workflow.0 = StatusCode::OK;
    }
    assert_waiting_with(
        &service,
        START + 3 * MINUTE,
        (1, Some(START + 7 * MINUTE), false),
        &[failure(1, ShortageLink::Needs(MACOS.into()))],
    )
    .await;
    server.abort();
}

#[tokio::test]
async fn a_lasting_graph_read_error_becomes_unproven_within_the_budget() {
    for break_run in [false, true] {
        let (_home, service, facts, server) = shortage().await;
        {
            let mut facts = facts.lock().unwrap();
            if break_run {
                facts.run_read = StatusCode::BAD_GATEWAY;
            } else {
                facts.workflow.0 = StatusCode::BAD_GATEWAY;
            }
            facts.beside = vec![failed(COVERAGE, RUN, START + 14_000)];
        }
        let waits = |action: &Action| matches!(action, Action::WaitForGitHubRunners { .. });
        for (offset, reruns) in [(1, 0), (5, 0), (6, 1), (12, 1)] {
            assert!(waits(&step(&service, START + offset * MINUTE).await));
            assert_eq!(facts.lock().unwrap().reruns, reruns, "{offset}");
        }
        next_attempt(&facts, 2, START + 13 * MINUTE);
        for offset in [14, 18] {
            assert!(waits(&step(&service, START + offset * MINUTE).await));
        }
        assert_eq!(
            step(&service, START + 19 * MINUTE).await,
            Action::Advance(Phase::Working)
        );
        assert_eq!(facts.lock().unwrap().reruns, 1);
        server.abort();
    }
}

#[tokio::test]
async fn unreadable_evidence_does_not_stop_the_shortage_deadline() {
    // The graph can't be read, then the cancelled job itself can't.
    for break_job in [false, true] {
        let (_home, service, facts, server) = shortage().await;
        {
            let mut facts = facts.lock().unwrap();
            facts.workflow.0 = StatusCode::BAD_GATEWAY;
            facts.beside = vec![failed(COVERAGE, RUN, START + 14_000)];
        }
        step(&service, START + MINUTE).await;
        if break_job {
            facts.lock().unwrap().annotations = StatusCode::BAD_GATEWAY;
            step(&service, START + 2 * MINUTE).await;
        }
        assert!(matches!(
            step(&service, START + DAY).await,
            Action::WaitForGitHubRunners {
                exhausted: true,
                ..
            }
        ));
        let head = facts.lock().unwrap().head.clone();
        let key = format!("runner-shortage-{ID}-{head}");
        let notices = service.state.lock().await.store.tell_batch(&key).unwrap();
        assert_eq!(notices.len(), 1);
        server.abort();
    }
}

#[tokio::test]
async fn only_a_workflow_no_merge_could_change_proves_the_link() {
    let cases: [(&str, Vec<&str>, Option<&str>, bool); 8] = [
        ("pull_request", vec!["v1", "v1", "v1"], None, true),
        // The PR changed the file and the base never did.
        ("pull_request", vec!["v0", "v0", "v0"], None, true),
        // The base caught up with the head before the first merge.
        ("pull_request", vec!["v0", "v1"], None, true),
        ("pull_request", vec!["v1", "v2"], None, false),
        // A later merge restored the file, which hides `v2` from its history.
        ("pull_request", vec!["v1", "v2", "v1"], None, false),
        ("pull_request", vec!["v0", "v2", "v0"], None, false),
        (
            "pull_request",
            vec!["v1"],
            Some("BaseRefForcePushedEvent"),
            false,
        ),
        ("pull_request_target", vec!["v1"], None, false),
    ];
    for (event, base_files, base_event, proven) in cases {
        let case = format!("{event} {base_files:?} {base_event:?}");
        let (_home, service, facts, server) = shortage().await;
        {
            let mut facts = facts.lock().unwrap();
            facts.event = event;
            facts.base_files = base_files;
            facts.base_event = base_event;
            facts.beside = vec![failed(COVERAGE, RUN, START + 14_000)];
        }
        let reason = "GitHub may have run a different version of the workflow file";
        let link = if proven {
            ShortageLink::Needs(MACOS.into())
        } else {
            ShortageLink::Unproven(reason.into())
        };
        assert_waiting_with(
            &service,
            START + 2 * MINUTE,
            (1, Some(START + 6 * MINUTE), false),
            &[failure(1, link)],
        )
        .await;
        // A rerun uses the same workflow, so later base changes don't matter.
        facts.lock().unwrap().base_files.push("v3");
        next_attempt(&facts, 2, START + 6 * MINUTE);
        let action = step(&service, START + 7 * MINUTE).await;
        assert_eq!(
            action == Action::Advance(Phase::Working),
            !proven,
            "{case}: {action:?}"
        );
        assert_eq!(facts.lock().unwrap().reruns, 1, "{case}");
        server.abort();
    }
}

fn unexplained(run: u64, attempt: u64) -> Value {
    let mut windows = in_attempt(failed("Windows", run, START), attempt);
    windows["conclusion"] = json!("CANCELLED");
    windows["steps"]["totalCount"] = json!(0);
    windows["detailsUrl"] = Value::Null;
    windows
}

/// Step once and expect the shortage to wait after these reruns.
async fn assert_reruns(
    service: &Service,
    facts: &Facts,
    minute: u64,
    shortage: usize,
    other: &[u64],
) {
    let action = step(service, START + minute * MINUTE).await;
    assert!(
        matches!(action, Action::WaitForGitHubRunners { .. }),
        "{minute}: {action:?}"
    );
    let facts = facts.lock().unwrap();
    assert_eq!(
        (facts.reruns, facts.other_reruns.as_slice()),
        (shortage, other),
        "{minute}"
    );
}

#[tokio::test]
async fn an_unexplained_cancellation_in_another_run_keeps_the_shortage() {
    const OTHER: u64 = RUN + 1;
    for proven in [true, false] {
        let (_home, service, facts, server) = shortage().await;
        {
            let mut facts = facts.lock().unwrap();
            if !proven {
                facts.workflow.0 = StatusCode::NOT_FOUND;
            }
            facts.beside = vec![failed(COVERAGE, RUN, START + 14_000), unexplained(OTHER, 1)];
        }
        // The shortage is due at minute 2, but every rerun of the other run is
        // answered with a 502. Spending its allowance doesn't settle the last.
        for (minute, other) in [(1, 1), (2, 2), (3, 3), (4, 3), (6, 3), (60, 3)] {
            assert_reruns(&service, &facts, minute, 0, &vec![OTHER; other]).await;
        }
        {
            let mut facts = facts.lock().unwrap();
            facts.other_attempt = 2;
            facts.beside[1] = unexplained(OTHER, 2);
        }
        assert_reruns(&service, &facts, 61, 1, &[OTHER; 3]).await;
        next_attempt(&facts, 2, START + 62 * MINUTE);
        let action = step(&service, START + 66 * MINUTE).await;
        if proven {
            assert!(matches!(action, Action::WaitForGitHubRunners { .. }));
            assert_eq!(facts.lock().unwrap().reruns, 2);
            // The spent cancellation reaches the worker once the budget ends.
            assert_eq!(
                step(&service, START + DAY).await,
                Action::Advance(Phase::Working)
            );
        } else {
            assert_eq!(action, Action::Advance(Phase::Working));
            assert_eq!(facts.lock().unwrap().reruns, 1);
        }
        server.abort();
    }
}

#[tokio::test]
async fn a_refused_rerun_is_settled() {
    let (_home, service, facts, server) = shortage().await;
    {
        let mut facts = facts.lock().unwrap();
        facts.rerun_reply = StatusCode::FORBIDDEN;
        facts.beside = vec![unexplained(RUN + 1, 1)];
    }
    assert_reruns(&service, &facts, 1, 0, &[RUN + 1]).await;
    facts.lock().unwrap().rerun_reply = StatusCode::BAD_GATEWAY;
    assert_reruns(&service, &facts, 2, 1, &[RUN + 1]).await;
    server.abort();
}

#[tokio::test]
async fn a_refused_retry_does_not_settle_an_earlier_uncertain_send() {
    let (_home, service, facts, server) = shortage().await;
    facts.lock().unwrap().beside = vec![unexplained(RUN + 1, 1), unexplained(RUN + 2, 1)];
    assert_reruns(&service, &facts, 1, 0, &[RUN + 1]).await;
    facts.lock().unwrap().rerun_reply = StatusCode::FORBIDDEN;
    // GitHub still shows the first attempt, so no other run may be sent.
    assert_reruns(&service, &facts, 2, 0, &[RUN + 1; 2]).await;
    assert_reruns(&service, &facts, 3, 0, &[RUN + 1; 3]).await;
    assert_reruns(&service, &facts, 10, 0, &[RUN + 1; 3]).await;
    {
        let mut facts = facts.lock().unwrap();
        facts.other_attempt = 2;
        facts.beside[0] = unexplained(RUN + 1, 2);
    }
    assert_reruns(&service, &facts, 11, 1, &[RUN + 1; 3]).await;
    server.abort();
}

/// GitHub's own list of runs settles a rerun, whatever its check now gates.
#[tokio::test]
async fn an_unsettled_rerun_holds_the_head_after_its_check_becomes_optional() {
    let optional = |mut check: Value| {
        check["isRequired"] = json!(false);
        check
    };
    // The pre-start rerun has no outcome, and the shortage is due.
    let (_home, service, facts, server) = shortage().await;
    facts.lock().unwrap().beside = vec![unexplained(RUN + 1, 1)];
    assert_reruns(&service, &facts, 1, 0, &[RUN + 1]).await;
    facts.lock().unwrap().beside = vec![optional(unexplained(RUN + 1, 1))];
    for minute in [2, 10] {
        assert_reruns(&service, &facts, minute, 0, &[RUN + 1]).await;
    }
    facts.lock().unwrap().other_attempt = 2;
    assert_reruns(&service, &facts, 11, 1, &[RUN + 1]).await;
    server.abort();

    // Then the other way round, until GitHub or the budget settles it.
    for advances in [true, false] {
        let (_home, service, facts, server) = shortage().await;
        assert_reruns(&service, &facts, 2, 1, &[]).await;
        {
            let mut facts = facts.lock().unwrap();
            facts.optional = vec![MACOS];
            facts.beside = vec![unexplained(RUN + 1, 1)];
        }
        let waits = Action::Wait(WaitReason::ChecksPending);
        for minute in [3, 10] {
            assert_eq!(step(&service, START + minute * MINUTE).await, waits);
            assert!(facts.lock().unwrap().other_reruns.is_empty());
        }
        if advances {
            facts.lock().unwrap().attempt = 2;
            for minute in [11, 12, 13] {
                assert_eq!(step(&service, START + minute * MINUTE).await, waits);
            }
            assert_eq!(facts.lock().unwrap().other_reruns, [RUN + 1; 3]);
        }
        let end = START + if advances { 14 * MINUTE } else { DAY };
        assert_eq!(step(&service, end).await, Action::Advance(Phase::Working));
        assert_eq!(facts.lock().unwrap().reruns, 1);
        server.abort();
    }
}

/// The shortage leaves the gate before it ever sent a rerun of its own.
#[tokio::test]
async fn a_head_that_had_a_shortage_keeps_one_rerun_in_flight() {
    for advances in [false, true] {
        let (_home, service, facts, server) = shortage().await;
        facts.lock().unwrap().beside = vec![unexplained(RUN + 1, 1), unexplained(RUN + 2, 1)];
        assert_reruns(&service, &facts, 1, 0, &[RUN + 1]).await;
        {
            let mut facts = facts.lock().unwrap();
            facts.optional = vec![MACOS];
            if advances {
                facts.other_attempt = 2;
                facts.beside[0] = unexplained(RUN + 1, 2);
            }
        }
        let expected = if advances {
            [RUN + 1, RUN + 2, RUN + 2]
        } else {
            [RUN + 1; 3]
        };
        for (minute, sent) in [(2, 2), (3, 3)] {
            assert_eq!(
                step(&service, START + minute * MINUTE).await,
                Action::Wait(WaitReason::ChecksPending)
            );
            assert_eq!(facts.lock().unwrap().other_reruns, expected[..sent]);
        }
        assert_eq!(
            step(&service, START + 4 * MINUTE).await,
            Action::Advance(Phase::Working)
        );
        let facts = facts.lock().unwrap();
        assert_eq!((facts.reruns, facts.other_reruns.len()), (0, 3));
        server.abort();
    }
}

/// GitHub never confirmed a shortage, so its budget doesn't apply either.
#[tokio::test]
async fn an_unconfirmed_shortage_leaves_ordinary_pre_start_reruns_alone() {
    for start in [2 * MINUTE, DAY] {
        let (_home, service, facts, server) = shortage().await;
        {
            let mut facts = facts.lock().unwrap();
            facts.annotations = StatusCode::BAD_GATEWAY;
            facts.beside = vec![failed(COVERAGE, RUN, START + 14_000)];
        }
        assert_eq!(
            step(&service, START + MINUTE).await,
            Action::Wait(WaitReason::ForgeUnknown)
        );
        assert_eq!(journal(&service).await["confirmed"], json!(false));
        {
            let mut facts = facts.lock().unwrap();
            facts.optional = vec![MACOS];
            facts.beside = vec![unexplained(RUN + 1, 1), unexplained(RUN + 2, 1)];
        }
        for round in 0..3 {
            assert_eq!(
                step(&service, START + start + round * MINUTE).await,
                Action::Wait(WaitReason::ChecksPending)
            );
        }
        // The usual three batches of both runs, then the worker.
        assert_eq!(
            facts.lock().unwrap().other_reruns,
            [RUN + 1, RUN + 2].repeat(3)
        );
        assert_eq!(
            step(&service, START + start + 3 * MINUTE).await,
            Action::Advance(Phase::Working)
        );
        server.abort();
    }
}

#[tokio::test]
async fn two_unexplained_runs_are_rerun_one_at_a_time() {
    for reply in [StatusCode::BAD_GATEWAY, StatusCode::CREATED] {
        let (_home, service, facts, server) = shortage().await;
        {
            let mut facts = facts.lock().unwrap();
            facts.rerun_reply = reply;
            facts.beside = vec![unexplained(RUN + 1, 1), unexplained(RUN + 2, 1)];
        }
        assert_reruns(&service, &facts, 0, 0, &[RUN + 1]).await;
        assert_reruns(&service, &facts, 1, 0, &[RUN + 1; 2]).await;
        {
            let mut facts = facts.lock().unwrap();
            facts.other_attempt = 2;
            facts.beside[0] = unexplained(RUN + 1, 2);
        }
        assert_reruns(&service, &facts, 1, 0, &[RUN + 1, RUN + 1, RUN + 2]).await;
        // The second run never shows an outcome, so the shortage stays behind it.
        assert_reruns(&service, &facts, 10, 0, &[RUN + 1, RUN + 1, RUN + 2]).await;
        server.abort();
    }
}

#[tokio::test]
async fn reruns_on_one_head_never_overlap() {
    let (_home, service, facts, server) = shortage().await;
    // The shortage's rerun goes first and GitHub doesn't confirm it.
    facts.lock().unwrap().beside = vec![failed(COVERAGE, RUN, START + 14_000)];
    assert_reruns(&service, &facts, 2, 1, &[]).await;
    facts.lock().unwrap().beside.push(unexplained(RUN + 1, 1));
    for minute in [3, 10] {
        assert_reruns(&service, &facts, minute, 1, &[]).await;
    }
    // The next attempt settles it, but another run is still active.
    next_attempt(&facts, 2, START + 11 * MINUTE);
    facts.lock().unwrap().other_status = "in_progress";
    assert_reruns(&service, &facts, 12, 1, &[]).await;
    facts.lock().unwrap().other_status = "completed";
    assert_reruns(&service, &facts, 13, 1, &[RUN + 1]).await;
    server.abort();
}

#[tokio::test]
async fn the_budget_does_not_settle_a_lost_rerun() {
    let (_home, service, facts, server) = shortage().await;
    assert_reruns(&service, &facts, 2, 1, &[]).await;
    facts.lock().unwrap().beside = vec![unexplained(RUN + 1, 1)];
    assert_reruns(&service, &facts, 10, 1, &[]).await;
    assert_eq!(
        step(&service, START + DAY).await,
        Action::Advance(Phase::Working)
    );
    assert!(facts.lock().unwrap().other_reruns.is_empty());
    server.abort();
}

/// An optional job in the same run whose cancellation can't be read.
fn unread_optional(cancelled_ms: u64) -> Value {
    let mut check = failed("Benchmarks", RUN, cancelled_ms - MINUTE);
    check["completedAt"] = json!(rfc3339(cancelled_ms));
    check["conclusion"] = json!("CANCELLED");
    check["steps"]["totalCount"] = json!(0);
    check["isRequired"] = json!(false);
    check["detailsUrl"] = json!(format!(
        "https://github.com/{REPOSITORY}/actions/runs/{RUN}/job/{UNREAD_JOB}"
    ));
    check
}

#[tokio::test]
async fn unread_evidence_only_covers_failures_it_could_explain() {
    let after = START + 14_000;
    for (case, failing, wakes) in [
        (
            "started before either cancellation",
            failed("Linux", RUN, START - 5 * MINUTE),
            true,
        ),
        (
            "started later, but needs neither job",
            failed("Unit tests", RUN, after),
            true,
        ),
        (
            "needs the confirmed job",
            failed(COVERAGE, RUN, after),
            false,
        ),
        (
            "needs the unread job",
            failed("Benchmark report", RUN, after),
            false,
        ),
    ] {
        let (_home, service, facts, server) = shortage().await;
        {
            let mut facts = facts.lock().unwrap();
            facts.workflow.1 = format!(
                "{CI}  bench:\n    name: Benchmarks\n    runs-on: macos-15\n  report:\n    name: Benchmark report\n    needs: bench\n    runs-on: ubuntu-latest\n"
            );
            facts.beside = vec![failing, unread_optional(START)];
        }
        let action = step(&service, START + MINUTE).await;
        let unread = case == "needs the unread job";
        if wakes {
            assert_eq!(action, Action::Advance(Phase::Working), "{case}");
        } else {
            // The confirmed shortage is on record, so its deadline runs.
            assert!(
                matches!(action, Action::WaitForGitHubRunners { .. }),
                "{case}: {action:?}"
            );
            assert_eq!(journal(&service).await["firstCancelledMs"], json!(START));
            step(&service, START + 5 * MINUTE).await;
            assert_eq!(facts.lock().unwrap().reruns, usize::from(!unread), "{case}");
            let later = step(&service, START + 6 * MINUTE).await;
            assert_eq!(later == Action::Advance(Phase::Working), unread, "{case}");
            assert_eq!(facts.lock().unwrap().reruns, usize::from(!unread), "{case}");
        }
        server.abort();
    }
}

#[tokio::test]
async fn an_unread_cancellation_never_permits_a_rerun() {
    // The graph proves the link, then can't be read either.
    for workflow in [StatusCode::OK, StatusCode::NOT_FOUND] {
        for recovers in [false, true] {
            let (_home, service, facts, server) = shortage().await;
            {
                let mut facts = facts.lock().unwrap();
                facts.annotations = StatusCode::BAD_GATEWAY;
                facts.workflow.0 = workflow;
                facts.beside = vec![
                    failed(COVERAGE, RUN, START + 14_000),
                    unexplained(RUN + 1, 1),
                ];
            }
            for minute in [1, 3, 5] {
                assert_eq!(
                    step(&service, START + minute * MINUTE).await,
                    Action::Wait(WaitReason::ForgeUnknown)
                );
            }
            if recovers {
                let mut facts = facts.lock().unwrap();
                facts.annotations = StatusCode::OK;
                facts.beside.pop();
            }
            let action = step(&service, START + 6 * MINUTE).await;
            {
                let facts = facts.lock().unwrap();
                assert_eq!(facts.reruns, usize::from(recovers));
                assert!(facts.other_reruns.is_empty());
            }
            if recovers {
                assert!(
                    matches!(action, Action::WaitForGitHubRunners { .. }),
                    "{action:?}"
                );
            } else {
                assert_eq!(action, Action::Advance(Phase::Working));
            }
            server.abort();
        }
    }
}

/// The proof is on record, so a new process keeps it through an outage that
/// outlasts the five minutes allowed for unread evidence.
#[tokio::test]
async fn a_restart_during_an_outage_keeps_the_proof() {
    let aggregator = || failed(COVERAGE, RUN, START + 14_000);
    for (before, after, workflow) in [
        (vec![aggregator()], vec![aggregator()], StatusCode::OK),
        (
            vec![aggregator()],
            vec![aggregator()],
            StatusCode::BAD_GATEWAY,
        ),
        // Only the cancellation was confirmed before the restart.
        (vec![], vec![aggregator()], StatusCode::OK),
        (vec![], vec![], StatusCode::OK),
    ] {
        let (_home, mut service, facts, server) = shortage().await;
        facts.lock().unwrap().beside = before;
        assert_reruns(&service, &facts, 1, 0, &[]).await;
        let (cold, cold_server) = serve_forge(routes(&facts)).await;
        service.forge = cold;
        let failures = if after.is_empty() {
            Vec::new()
        } else {
            vec![failure(1, ShortageLink::Needs(MACOS.into()))]
        };
        {
            let mut facts = facts.lock().unwrap();
            facts.annotations = StatusCode::BAD_GATEWAY;
            facts.workflow.0 = workflow;
            facts.beside = after;
            facts.other_status = "in_progress";
        }
        for minute in [2, 8] {
            let at = START + minute * MINUTE;
            assert_waiting_with(&service, at, (0, None, false), &failures).await;
        }
        facts.lock().unwrap().other_status = "completed";
        let next = Some(START + 13 * MINUTE);
        assert_waiting_with(&service, START + 9 * MINUTE, (1, next, false), &failures).await;
        assert_eq!(facts.lock().unwrap().reruns, 1);
        server.abort();
        cold_server.abort();
    }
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
