//! Spec 070 ruling 77: a merge whose response was lost.

use nucleus_core::{CommandError, OperatorDecline, Phase, Repair};
use nucleus_store::{MergeAttempts, MergeClaim, planning::DecisionAnswerInput};

use super::*;
use crate::planning::DecisionAnswerSource;

const START: u64 = 1_900_000_000_000;
const RECEIPT_SHA: &str = "ffffffffffffffffffffffffffffffffffffffff";

#[derive(Clone, Copy)]
pub(super) enum MergeReply {
    /// The response is lost and GitHub did not merge.
    Lost,
    /// The response is lost after GitHub merged.
    LostAfterMerging,
    /// GitHub answered 200 OK with a positive merge receipt and readback confirms it.
    MergedReceipt,
    /// GitHub answered 200 OK with a positive merge receipt, while readback stays open.
    MergedReceiptStale,
    Answer(StatusCode),
    RateLimited,
}

pub(super) fn reply(remote: &ForgeFixture, reply: Option<MergeReply>) -> axum::response::Response {
    match reply {
        Some(MergeReply::Lost) => StatusCode::BAD_GATEWAY.into_response(),
        Some(MergeReply::LostAfterMerging) => {
            remote.merged.store(true, Ordering::Relaxed);
            StatusCode::BAD_GATEWAY.into_response()
        }
        Some(MergeReply::MergedReceipt) => {
            remote.merged.store(true, Ordering::Relaxed);
            (
                StatusCode::OK,
                Json(json!({
                    "merged": true,
                    "sha": RECEIPT_SHA,
                    "message": "Pull Request successfully merged",
                })),
            )
                .into_response()
        }
        Some(MergeReply::MergedReceiptStale) => (
            StatusCode::OK,
            Json(json!({
                "merged": true,
                "sha": RECEIPT_SHA,
                "message": "Pull Request successfully merged",
            })),
        )
            .into_response(),
        Some(MergeReply::Answer(status)) => status.into_response(),
        Some(MergeReply::RateLimited) => {
            (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "1")]).into_response()
        }
        None => StatusCode::FORBIDDEN.into_response(),
    }
}

/// A published approval waiting to merge, with the clock at [`START`].
async fn approved(
    replies: &[MergeReply],
) -> (
    Arc<ForgeFixture>,
    tempfile::TempDir,
    Service,
    JoinHandle<()>,
) {
    let remote = ForgeFixture::new(10, Delivery::Saved);
    remote.merge_replies.lock().unwrap().extend(replies);
    let (home, service, server) = create_service(&remote).await;
    record_report(&service, Review::Approve).await;
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Advance(Phase::Merging)
    );
    at(&service, 0);
    (remote, home, service, server)
}

fn at(service: &Service, elapsed_ms: u64) {
    service
        .merge_time
        .store(START + elapsed_ms, Ordering::Relaxed);
}

fn restarted(service: Service, remote: &ForgeFixture, elapsed_ms: u64) -> Service {
    let service = restart_service(service, remote);
    at(&service, elapsed_ms);
    service
}

fn sent(remote: &ForgeFixture) -> usize {
    remote.merges.lock().unwrap().len()
}

async fn recorded(service: &Service) -> Option<MergeAttempts> {
    service
        .state
        .lock()
        .await
        .store
        .merge_attempts(TASK)
        .unwrap()
}

async fn unanswered(service: &Service) -> Option<u8> {
    recorded(service).await.map(|attempts| attempts.unanswered)
}

fn operator() -> nucleus_core::Authority {
    nucleus_core::Authority::Operator {
        actor: "fixture".into(),
    }
}

const WAITING: Action = Action::Wait(WaitReason::ForgeUnknown);
const HANDED_OVER: Action = Action::Ask(Question::Repair(Repair::MergeUnanswered));
const RECEIPT_CONTRADICTED: Action =
    Action::Ask(Question::Repair(Repair::MergeReceiptContradicted));

/// Spend all three attempts across restarts and reach the operator.
async fn exhaust(mut service: Service, remote: &ForgeFixture) -> Service {
    for attempt in 1..=3 {
        let due = u64::from(attempt - 1) * 60_000;
        if attempt > 1 {
            at(&service, due - 1);
            assert_eq!(advance(&service).await.unwrap(), WAITING);
            assert_eq!(sent(remote), usize::from(attempt) - 1);
            at(&service, due);
        }
        // Two wakes of the same due task send once.
        let row = service.task(TASK).await.unwrap();
        let host = service.host.fixture_pass();
        let (first, second) = tokio::join!(
            Box::pin(service.advance(&row, &host)),
            Box::pin(service.advance(&row, &host))
        );
        assert_eq!(first.unwrap(), WAITING);
        assert_eq!(second.unwrap(), WAITING);
        drop(host);
        assert_eq!(sent(remote), usize::from(attempt));
        assert_eq!(unanswered(&service).await, Some(attempt));
        service = restarted(service, remote, due);
        assert_eq!(advance(&service).await.unwrap(), WAITING);
        assert_eq!(sent(remote), usize::from(attempt));
    }
    at(&service, 179_999);
    assert_eq!(advance(&service).await.unwrap(), WAITING);
    at(&service, 180_000);
    assert_eq!(advance(&service).await.unwrap(), HANDED_OVER);
    let mut service = restarted(service, remote, 600_000);
    for _ in 0..2 {
        assert_eq!(
            advance(&service).await.unwrap(),
            Action::Wait(WaitReason::Question)
        );
        service = restarted(service, remote, 900_000);
    }
    assert_eq!(sent(remote), 3);
    service
}

#[tokio::test]
async fn an_unanswered_merge_is_resent_a_minute_apart_then_handed_to_the_operator() {
    let (remote, _home, service, server) = approved(&[MergeReply::Lost; 3]).await;
    let service = exhaust(service, &remote).await;
    let head = service.fixture().start.clone();
    for body in remote.merges.lock().unwrap().iter() {
        assert_eq!(*body, json!({"sha": head, "merge_method": "merge"}));
    }
    let stored: String =
        rusqlite::Connection::open(service.storage.database().path().join("engine.sqlite"))
            .unwrap()
            .query_row(
                "SELECT detail FROM events WHERE task_id = ?1 AND kind = 'merge_attempt'
             ORDER BY sequence DESC LIMIT 1",
                [TASK],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stored).unwrap(),
        json!({
            "pullUrl": forge_pull(&head)["html_url"], "head": head, "base": head,
            "unanswered": 3, "lastAttemptMs": START + 120_000,
        })
    );
    let row = service.task(TASK).await.unwrap();
    assert_eq!(row.task.operator_question(), Some(&head));
    let planner = nucleus_core::Authority::Planner {
        actor: "planner".into(),
    };
    let retry = nucleus_core::Command::Answer(nucleus_core::Answer::Retry);
    assert!(matches!(
        service.command(TASK, &planner, retry.clone()).await,
        Err(ServiceError::Core(CommandError::OperatorRequired))
    ));
    service.command(TASK, &operator(), retry).await.unwrap();
    assert_eq!(recorded(&service).await, None);
    // The operator's answer permits one more write, which GitHub refuses.
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Ask(Question::Repair(Repair::MergeBlocked))
    );
    assert_eq!((sent(&remote), unanswered(&service).await), (4, Some(0)));
    server.abort();
}

#[tokio::test]
async fn a_merge_made_on_github_closes_the_operator_question_without_another_send() {
    let (remote, _home, service, server) = approved(&[MergeReply::Lost; 3]).await;
    let service = exhaust(service, &remote).await;
    remote.merged.store(true, Ordering::Relaxed);
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Advance(Phase::Merging)
    );
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Advance(Phase::Closing)
    );
    assert!(service.task(TASK).await.unwrap().task.question().is_none());
    assert_eq!(sent(&remote), 3);
    server.abort();
}

#[tokio::test]
async fn the_inbox_answer_resends_or_leaves_the_merge_with_the_planner() {
    for (option, resent) in [("accept", true), ("decline", false)] {
        let (remote, _home, service, server) = approved(&[MergeReply::Lost; 4]).await;
        let service = exhaust(service, &remote).await;
        let row = service.task(TASK).await.unwrap();
        // The pass reads the PR, which the answer is checked against.
        advance(&service).await.unwrap();
        service.native_task_decision(&row).await.unwrap();
        {
            let mut state = service.state.lock().await;
            let project = state
                .settings
                .planning_projects()
                .next()
                .unwrap()
                .to_owned();
            let decision = state.store.decisions(&project, true).unwrap().remove(0);
            assert!(decision.input.question.contains("never answered the merge"));
            assert_eq!(
                decision
                    .input
                    .options
                    .iter()
                    .map(|option| option.label.as_str())
                    .collect::<Vec<_>>(),
                ["Send merge again", "Leave unmerged"]
            );
            service
                .record_decision_answer(
                    &mut state,
                    &project,
                    &decision.id,
                    DecisionAnswerInput {
                        option_id: option.into(),
                        answer: None,
                        based_on_option_id: None,
                        note: None,
                    },
                    DecisionAnswerSource::Operator(&operator()),
                )
                .unwrap();
        }
        service.native_task_decision(&row).await.unwrap();
        let service = restarted(service, &remote, 900_000);
        let task = service.task(TASK).await.unwrap().task;
        if resent {
            assert!(task.question().is_none());
            assert_eq!(advance(&service).await.unwrap(), WAITING);
            assert_eq!((sent(&remote), unanswered(&service).await), (4, Some(1)));
        } else {
            assert_eq!(
                task.operator_decline(),
                Some(OperatorDecline::NoticePending)
            );
            assert_eq!(
                advance(&service).await.unwrap(),
                Action::Wait(WaitReason::Question)
            );
            assert_eq!((sent(&remote), unanswered(&service).await), (3, Some(3)));
        }
        server.abort();
    }
}

#[tokio::test]
async fn a_confirmed_readback_completes_a_lost_merge_without_another_send() {
    for immediately in [true, false] {
        let reply = if immediately {
            MergeReply::LostAfterMerging
        } else {
            MergeReply::Lost
        };
        let (remote, _home, mut service, server) = approved(&[reply]).await;
        if !immediately {
            assert_eq!(advance(&service).await.unwrap(), WAITING);
            service = restarted(service, &remote, 1);
            remote.merged.store(true, Ordering::Relaxed);
        }
        assert_eq!(
            advance(&service).await.unwrap(),
            Action::Advance(Phase::Closing)
        );
        assert_eq!(sent(&remote), 1);
        server.abort();
    }
}

#[tokio::test]
async fn no_other_readback_of_a_lost_merge_sends_it_again() {
    let moved = "e".repeat(40);
    for case in ["base", "head", "closed", "branch", "unreadable"] {
        let (remote, _home, service, server) = approved(&[MergeReply::Lost]).await;
        assert_eq!(advance(&service).await.unwrap(), WAITING);
        match case {
            "base" => remote
                .pull_changes
                .lock()
                .unwrap()
                .push(("/base/sha", json!(moved))),
            "head" => remote
                .pull_changes
                .lock()
                .unwrap()
                .push(("/head/sha", json!(moved))),
            "closed" => remote
                .pull_changes
                .lock()
                .unwrap()
                .push(("/state", json!("closed"))),
            "branch" => remote
                .pull_changes
                .lock()
                .unwrap()
                .push(("/base/ref", json!("release"))),
            _ => remote.pull_unreadable.store(true, Ordering::Relaxed),
        }
        let mut service = restarted(service, &remote, 59_999);
        if case == "base" {
            // Inside the minute nothing is decided.
            assert_eq!(advance(&service).await.unwrap(), WAITING);
        }
        at(&service, 60_000);
        let result = advance(&service).await;
        match case {
            "base" => assert_eq!(result.unwrap(), HANDED_OVER),
            "head" => assert_eq!(result.unwrap(), Action::Advance(Phase::Reviewing)),
            "closed" => assert_eq!(
                result.unwrap(),
                Action::Ask(Question::Repair(Repair::PullRequestUnavailable))
            ),
            "branch" => assert!(matches!(
                result,
                Err(ServiceError::Forge(ForgeError::BaseChanged))
            )),
            _ => assert!(matches!(result, Err(ServiceError::Forge(_)))),
        }
        service = restarted(service, &remote, 120_000);
        let _ = advance(&service).await;
        assert_eq!(sent(&remote), 1, "{case}");
        assert_eq!(unanswered(&service).await, Some(1), "{case}");
        server.abort();
    }
}

#[tokio::test]
async fn a_change_seen_at_the_final_read_sends_and_records_nothing() {
    for case in ["base", "head", "branch", "stop"] {
        let (remote, _home, service, server) = approved(&[]).await;
        // The pass observation and the preflight read the PR before this one.
        remote.hold_nth("pull", 3);
        let change = async {
            remote.held.notified().await;
            let change = match case {
                "base" => ("/base/sha", json!("e".repeat(40))),
                "head" => ("/head/sha", json!("e".repeat(40))),
                "branch" => ("/base/ref", json!("release")),
                _ => {
                    let dispatch = nucleus_store::DispatchSettings {
                        mode: DispatchMode::Stopped,
                        ..Default::default()
                    };
                    service.state.lock().await.settings.dispatch = Some(dispatch);
                    remote.release.notify_one();
                    return;
                }
            };
            remote.pull_changes.lock().unwrap().push(change);
            remote.release.notify_one();
        };
        let (result, ()) = tokio::join!(advance(&service), change);
        match case {
            // A review entry has no worker to take the new base.
            "base" => assert_eq!(
                result.unwrap(),
                Action::Ask(Question::Repair(Repair::MergeBlocked))
            ),
            "head" => assert_eq!(result.unwrap(), Action::Advance(Phase::Reviewing)),
            "branch" => assert!(matches!(
                result,
                Err(ServiceError::Forge(ForgeError::BaseChanged))
            )),
            _ => assert_eq!(result.unwrap(), Action::Wait(WaitReason::DispatchPaused)),
        }
        assert_eq!(sent(&remote), 0, "{case}");
        assert_eq!(recorded(&service).await, None, "{case}");
        server.abort();
    }
}

#[tokio::test]
async fn an_answered_merge_write_does_not_count_as_unanswered() {
    for (reply, earlier) in [
        (MergeReply::Answer(StatusCode::METHOD_NOT_ALLOWED), false),
        (MergeReply::Answer(StatusCode::CONFLICT), false),
        (MergeReply::RateLimited, false),
        (MergeReply::Answer(StatusCode::METHOD_NOT_ALLOWED), true),
        (MergeReply::RateLimited, true),
    ] {
        let replies = if earlier {
            vec![MergeReply::Lost, reply]
        } else {
            vec![reply]
        };
        let (remote, _home, service, server) = approved(&replies).await;
        if earlier {
            assert_eq!(advance(&service).await.unwrap(), WAITING);
            at(&service, 60_000);
        }
        let _ = advance(&service).await;
        assert_eq!(sent(&remote), replies.len());
        // A rate limit says nothing about the earlier lost write.
        let expected = u8::from(earlier && matches!(reply, MergeReply::RateLimited));
        assert_eq!(unanswered(&service).await, Some(expected));
        server.abort();
    }
}

#[tokio::test]
async fn a_positive_merge_receipt_followed_by_a_confirming_readback_completes() {
    for immediately in [true, false] {
        let reply = if immediately {
            MergeReply::MergedReceipt
        } else {
            MergeReply::MergedReceiptStale
        };
        let (remote, _home, mut service, server) = approved(&[reply]).await;
        if !immediately {
            let base = "e".repeat(40);
            remote
                .pull_changes
                .lock()
                .unwrap()
                .push(("/base/sha", json!(base)));
            // The pass observation, preflight and final target check come first.
            remote.hold_nth("pull", 4);
            {
                let pass = advance(&service);
                tokio::pin!(pass);
                tokio::select! {
                    result = &mut pass => panic!("merge readback should be blocked: {result:?}"),
                    () = remote.held.notified() => {}
                }
                let head = &service.fixture().start;
                assert_eq!(
                    *remote.merges.lock().unwrap(),
                    [json!({"sha": head, "merge_method": "merge"})]
                );
                assert_eq!(
                    serde_json::from_str::<Value>(&journal_detail(&service, "merge_attempt"))
                        .unwrap(),
                    json!({
                        "pullUrl": forge_pull(head)["html_url"],
                        "head": head,
                        "base": base,
                        "unanswered": 0,
                        "lastAttemptMs": START,
                        "receipt": RECEIPT_SHA,
                    })
                );
                // Dropping the pass interrupts the client while its GET is in flight.
            }
            remote.release.notify_one();
            service = restarted(service, &remote, 59_999);
            assert_eq!(advance(&service).await.unwrap(), WAITING);
            at(&service, 60_000);
            assert_eq!(advance(&service).await.unwrap(), RECEIPT_CONTRADICTED);
            assert_eq!(sent(&remote), 1);
            remote.merged.store(true, Ordering::Relaxed);
            assert_eq!(
                advance(&service).await.unwrap(),
                Action::Advance(Phase::Merging)
            );
        }
        assert_eq!(
            advance(&service).await.unwrap(),
            Action::Advance(Phase::Closing)
        );
        assert_eq!(sent(&remote), 1);
        server.abort();
    }
}

fn journal_detail(service: &Service, kind: &str) -> String {
    rusqlite::Connection::open(service.storage.database().path().join("engine.sqlite"))
        .unwrap()
        .query_row(
            "SELECT detail FROM events WHERE task_id = ?1 AND kind = ?2
             ORDER BY sequence DESC LIMIT 1",
            [TASK, kind],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn a_positive_reply_whose_receipt_cannot_be_saved_does_not_start_readback() {
    for stale in [false, true] {
        let (remote, _home, service, server) = approved(&[MergeReply::MergedReceiptStale]).await;
        let database =
            rusqlite::Connection::open(service.storage.database().path().join("engine.sqlite"))
                .unwrap();
        remote.hold_nth("merge", 1);
        let result = {
            let pass = advance(&service);
            tokio::pin!(pass);
            tokio::select! {
                result = &mut pass => panic!("PUT reply should be blocked: {result:?}"),
                () = remote.held.notified() => {}
            }
            if stale {
                let binding = recorded(&service).await.unwrap().binding;
                assert!(matches!(
                    service
                        .state
                        .lock()
                        .await
                        .store
                        .claim_merge_attempt(TASK, binding, START + 60_000)
                        .unwrap(),
                    MergeClaim::Claimed(_)
                ));
            } else {
                database.execute_batch(
                    "CREATE TRIGGER reject_receipt BEFORE INSERT ON events
                     WHEN NEW.kind = 'merge_attempt' AND json_extract(NEW.detail, '$.receipt') IS NOT NULL
                     BEGIN SELECT RAISE(ABORT, 'fixture rejects receipt'); END;"
                ).unwrap();
            }
            remote.hold_nth("pull", 1);
            remote.release.notify_one();
            tokio::select! {
                result = &mut pass => result,
                () = remote.held.notified() => panic!("readback started without a durable receipt"),
            }
        };
        assert!(
            matches!(
                (stale, &result),
                (
                    true,
                    Err(ServiceError::Store(nucleus_store::StoreError::StaleTask))
                ) | (
                    false,
                    Err(ServiceError::Store(nucleus_store::StoreError::Sqlite(_)))
                )
            ),
            "stale={stale}: {result:?}"
        );
        let attempts = recorded(&service).await.unwrap();
        assert_eq!(attempts.unanswered, if stale { 2 } else { 1 });
        assert_eq!(attempts.receipt, None);
        assert_eq!(remote.hold.lock().unwrap().take(), Some(("pull", 1)));
        remote.merged.store(true, Ordering::Relaxed);
        assert_eq!(
            advance(&service).await.unwrap(),
            Action::Advance(Phase::Closing)
        );
        assert_eq!(sent(&remote), 1);
        server.abort();
    }
}

#[tokio::test]
async fn pending_checks_after_a_positive_merge_receipt_still_leave_the_merge_with_the_operator() {
    let (remote, _home, service, server) = approved(&[MergeReply::MergedReceiptStale]).await;
    let head = service.fixture().start.clone();
    assert_eq!(scheduled(&service).await, WAITING);
    assert_eq!(sent(&remote), 1);

    remote.checks_pending.store(true, Ordering::Relaxed);
    let service = restarted(service, &remote, 59_999);
    let attempt: Value = serde_json::from_str(&journal_detail(&service, "merge_attempt")).unwrap();
    assert_eq!(
        attempt,
        json!({
            "pullUrl": forge_pull(&head)["html_url"], "head": head, "base": head,
            "unanswered": 0, "lastAttemptMs": START, "receipt": RECEIPT_SHA,
        })
    );
    assert_eq!(scheduled(&service).await, WAITING);
    assert!(service.task(TASK).await.unwrap().task.question().is_none());
    assert_eq!(sent(&remote), 1);

    at(&service, 60_000);
    assert_eq!(scheduled(&service).await, RECEIPT_CONTRADICTED);
    assert_eq!(sent(&remote), 1);

    let asked_detail = journal_detail(&service, "question_asked");
    let asked_detail: Value = serde_json::from_str(&asked_detail).unwrap();
    assert_eq!(asked_detail["receiptCommit"], json!(RECEIPT_SHA));
    assert_eq!(asked_detail["observedHead"], json!(head));
    assert_eq!(asked_detail["observedState"], json!("open"));

    let service = restarted(service, &remote, 600_000);
    for _ in 0..2 {
        assert_eq!(
            scheduled(&service).await,
            Action::Wait(WaitReason::Question)
        );
    }
    let questions: i64 =
        rusqlite::Connection::open(service.storage.database().path().join("engine.sqlite"))
            .unwrap()
            .query_row(
                "SELECT count(*) FROM events WHERE task_id = ?1 AND kind = 'question_asked'",
                [TASK],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(questions, 1);
    assert_eq!(sent(&remote), 1);

    // Inbox decision carries both the receipt commit and the open PR head.
    let row = service.task(TASK).await.unwrap();
    assert_eq!(row.task.operator_question(), Some(&head));
    service.native_task_decision(&row).await.unwrap();
    {
        let state = service.state.lock().await;
        let project = state
            .settings
            .planning_projects()
            .next()
            .unwrap()
            .to_owned();
        let decision = state.store.decisions(&project, true).unwrap().remove(0);
        assert!(decision.input.question.contains(RECEIPT_SHA));
        assert!(decision.input.question.contains(head.as_str()));
        assert!(decision.input.question.contains("open"));
        assert_eq!(
            decision
                .input
                .options
                .iter()
                .map(|option| option.label.as_str())
                .collect::<Vec<_>>(),
            ["Send merge again", "Leave unmerged"]
        );
    }

    // Only the operator can answer; a planner is refused.
    let planner = nucleus_core::Authority::Planner {
        actor: "planner".into(),
    };
    let retry = nucleus_core::Command::Answer(nucleus_core::Answer::Retry);
    assert!(matches!(
        service.command(TASK, &planner, retry).await,
        Err(ServiceError::Core(CommandError::OperatorRequired))
    ));
    assert_eq!(sent(&remote), 1);

    // If GitHub later confirms the merge, the question closes without another PUT.
    remote.merged.store(true, Ordering::Relaxed);
    assert_eq!(scheduled(&service).await, Action::Advance(Phase::Merging));
    assert_eq!(scheduled(&service).await, Action::Advance(Phase::Closing));
    assert!(service.task(TASK).await.unwrap().task.question().is_none());
    assert_eq!(sent(&remote), 1);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

async fn scheduled(service: &Service) -> Action {
    // Wake at the advanced test clock without waiting for the real retry interval.
    service
        .state
        .lock()
        .await
        .schedule
        .recheck(TASK, tokio::time::Instant::now());
    let mut outcomes = service
        .pass_with_host(&service.host.fixture_pass())
        .await
        .unwrap();
    assert_eq!(outcomes.len(), 1);
    let outcome = outcomes.pop().unwrap();
    assert_eq!(outcome.task, TASK);
    outcome.result.unwrap()
}
