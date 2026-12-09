//! Spec 070 ruling 77: a merge whose response was lost.

use nucleus_core::{CommandError, Head, OperatorDecline, Phase, Repair};
use nucleus_store::{MergeAttempts, MergeBinding, MergeClaim, planning::DecisionAnswerInput};

use super::*;
use crate::planning::DecisionAnswerSource;

const START: u64 = 1_900_000_000_000;
const RECEIPT_SHA: &str = "ffffffffffffffffffffffffffffffffffffffff";
const OTHER_MERGE_SHA: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

#[derive(Clone, Copy)]
pub(super) enum MergeReply {
    /// The response is lost and GitHub did not merge.
    Lost,
    /// The response is lost after GitHub merged.
    LostAfterMerging,
    /// GitHub answered 200 OK with a positive merge receipt and readback confirms it.
    MergedReceipt,
    MismatchedReceipt,
    /// GitHub answered 200 OK with a positive merge receipt, while readback stays open.
    MergedReceiptStale,
    Answer(StatusCode),
    Redirect(StatusCode),
    RedirectThenUnreadableReadback(StatusCode),
    RateLimited,
}

pub(super) fn reply(remote: &ForgeFixture, reply: Option<MergeReply>) -> axum::response::Response {
    match reply {
        Some(MergeReply::Lost) => StatusCode::BAD_GATEWAY.into_response(),
        Some(MergeReply::LostAfterMerging) => {
            remote.merged.store(true, Ordering::Relaxed);
            StatusCode::BAD_GATEWAY.into_response()
        }
        Some(MergeReply::MergedReceipt | MergeReply::MismatchedReceipt) => {
            remote.merged.store(true, Ordering::Relaxed);
            let commit = if matches!(reply, Some(MergeReply::MismatchedReceipt)) {
                OTHER_MERGE_SHA
            } else {
                RECEIPT_SHA
            };
            (
                StatusCode::OK,
                Json(json!({
                    "merged": true,
                    "sha": commit,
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
        Some(MergeReply::Redirect(status)) => (
            status,
            [(axum::http::header::LOCATION, "/redirected/merge")],
            Json(json!({"message": "Moved"})),
        )
            .into_response(),
        Some(MergeReply::RedirectThenUnreadableReadback(status)) => {
            remote.pull_unreadable.store(true, Ordering::Relaxed);
            (
                status,
                [(axum::http::header::LOCATION, "/redirected/merge")],
                Json(json!({"message": "Moved"})),
            )
                .into_response()
        }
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
    let mut service = restart_service(service, remote);
    service.github_accounts = Arc::new(GitHubAccounts::with_fixture(
        service.settings.clone(),
        &format!("http://{}", remote.address.get().unwrap()),
    ));
    at(&service, elapsed_ms);
    service
}

fn sent(remote: &ForgeFixture) -> usize {
    remote.merges.lock().unwrap().len()
}

async fn recorded(service: &Service) -> Option<MergeAttempts> {
    let head = service.fixture().start.clone();
    let pull_url = forge_pull(&head)["html_url"].as_str().unwrap().to_owned();
    recorded_for(service, &pull_url, &head).await
}

async fn recorded_for(service: &Service, pull_url: &str, head: &Head) -> Option<MergeAttempts> {
    service
        .state
        .lock()
        .await
        .store
        .merge_attempts(TASK, pull_url, head)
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

#[tokio::test]
async fn merge_rechecks_project_policy_before_claiming_a_put() {
    let (remote, _home, service, server) = approved(&[MergeReply::MergedReceipt]).await;
    // The pass has read the PR and entered the forge's final target check.
    remote.hold_nth("pull", 3);
    let (result, ()) = tokio::join!(advance(&service), async {
        remote.held.notified().await;
        enable_up_to_date_base(&service).await;
        remote.release.notify_one();
    });
    assert!(matches!(
        result,
        Err(ServiceError::Store(nucleus_store::StoreError::StaleTask))
    ));
    assert_eq!(sent(&remote), 0);
    assert!(recorded(&service).await.is_none());
    server.abort();
}

#[tokio::test]
async fn project_writes_proceed_during_merge_and_the_receipt_survives_the_change() {
    let (remote, _home, service, server) = approved(&[MergeReply::MergedReceipt]).await;
    remote.hold_nth("merge", 1);
    let (result, ()) = tokio::join!(advance(&service), async {
        remote.held.notified().await;
        // The wire PUT cannot arrive before its durable claim.
        assert_eq!(unanswered(&service).await, Some(1));
        enable_up_to_date_base(&service).await;
        remote.release.notify_one();
    });
    assert!(matches!(
        result,
        Err(ServiceError::Store(nucleus_store::StoreError::StaleTask))
    ));
    let attempt = recorded(&service).await.unwrap();
    assert_eq!(attempt.receipt, Some(RECEIPT_SHA.parse().unwrap()));
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Advance(Phase::Closing)
    );
    assert_eq!(sent(&remote), 1);
    server.abort();
}

async fn enable_up_to_date_base(service: &Service) {
    let _projects = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        service.project_writes.write(),
    )
    .await
    .expect("project writes progress while GitHub is responding");
    let mut state = service.state.lock().await;
    let before = service.settings.read::<nucleus_store::Projects>().unwrap();
    service
        .publish_projects(
            &mut state,
            &before.revision,
            "fixture",
            "Require up-to-date base",
            |registry| {
                registry
                    .projects
                    .values_mut()
                    .next()
                    .unwrap()
                    .require_up_to_date_base = true;
                Ok(())
            },
        )
        .unwrap();
}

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
    let stored = recorded(&service).await.expect("recorded merge attempt");
    assert_eq!(
        stored.binding.pull_url,
        forge_pull(&head)["html_url"].as_str().unwrap()
    );
    assert_eq!(stored.binding.head, head);
    assert_eq!(stored.binding.base, head);
    assert_eq!(stored.unanswered, 3);
    assert_eq!(stored.last_attempt_ms, START + 120_000);
    assert_eq!(stored.receipt, None);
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
    let (remote, _home, service, server) = approved(&[]).await;
    let row = service.task(TASK).await.unwrap();
    let pr = row.task.pull_request().unwrap();
    let binding = MergeBinding {
        pull_url: pr.url.clone(),
        head: pr.head.clone(),
        base: service.fixture().start.clone(),
    };
    let mut task = row.task.clone();
    assert!(task.ask_operator_to_merge(&pr.head));
    {
        let mut state = service.state.lock().await;
        for elapsed_ms in [0, 60_000, 120_000] {
            assert!(matches!(
                state
                    .store
                    .claim_merge_attempt(TASK, binding.clone(), START + elapsed_ms)
                    .unwrap(),
                MergeClaim::Claimed(_)
            ));
        }
    }
    service
        .save(&row, task, &event("question_asked"))
        .await
        .unwrap();
    let service = restarted(service, &remote, 900_000);
    assert_eq!(unanswered(&service).await, Some(3));
    assert_eq!(
        service.task(TASK).await.unwrap().task.operator_question(),
        Some(&binding.head)
    );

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
    assert_eq!(sent(&remote), 0);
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
    for case in ["base", "base_after_lost_write", "head", "branch", "stop"] {
        let earlier = case == "base_after_lost_write";
        let replies = if earlier {
            &[MergeReply::Lost][..]
        } else {
            &[]
        };
        let (remote, _home, service, server) = approved(replies).await;
        if earlier {
            assert_eq!(advance(&service).await.unwrap(), WAITING);
            at(&service, 60_000);
        }
        let stored = recorded(&service).await;
        // The pass observation and the preflight read the PR before this one.
        remote.hold_nth("pull", 3);
        let change = async {
            remote.held.notified().await;
            let change = match case {
                "base" | "base_after_lost_write" => ("/base/sha", json!("e".repeat(40))),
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
            "base_after_lost_write" => {
                assert_eq!(result.unwrap(), HANDED_OVER);
                assert!(journal_detail(&service, "question_asked").contains("The base moved"));
            }
            "head" => assert_eq!(result.unwrap(), Action::Advance(Phase::Reviewing)),
            "branch" => assert!(matches!(
                result,
                Err(ServiceError::Forge(ForgeError::BaseChanged))
            )),
            _ => assert_eq!(result.unwrap(), Action::Wait(WaitReason::DispatchPaused)),
        }
        assert_eq!(sent(&remote), usize::from(earlier), "{case}");
        assert_eq!(recorded(&service).await, stored, "{case}");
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
            const RESPONSE_DELAY_MS: u64 = 70_000;
            let base = "e".repeat(40);
            remote
                .pull_changes
                .lock()
                .unwrap()
                .push(("/base/sha", json!(base)));
            remote.hold_nth("merge", 1);
            {
                let pass = advance(&service);
                tokio::pin!(pass);
                tokio::select! {
                    result = &mut pass => panic!("PUT reply should be blocked: {result:?}"),
                    () = remote.held.notified() => {}
                }
                at(&service, RESPONSE_DELAY_MS);
                remote.hold_nth("pull", 1);
                remote.release.notify_one();
                tokio::select! {
                    result = &mut pass => panic!("merge readback should be blocked: {result:?}"),
                    () = remote.held.notified() => {}
                }
                let head = &service.fixture().start;
                assert_eq!(
                    *remote.merges.lock().unwrap(),
                    [json!({"sha": head, "merge_method": "merge"})]
                );
                let stored = recorded(&service).await.expect("durable merge receipt");
                assert_eq!(
                    stored.binding.pull_url,
                    forge_pull(head)["html_url"].as_str().unwrap()
                );
                assert_eq!(stored.binding.head, *head);
                assert_eq!(stored.binding.base.as_str(), base);
                assert_eq!(stored.unanswered, 0);
                assert_eq!(stored.last_attempt_ms, START);
                assert_eq!(stored.receipt.as_ref().map(Head::as_str), Some(RECEIPT_SHA));
                // Dropping the pass interrupts the client while its GET is in flight.
            }
            remote.release.notify_one();
            service = restarted(service, &remote, RESPONSE_DELAY_MS + 59_999);
            assert_eq!(advance(&service).await.unwrap(), WAITING);
            assert!(service.task(TASK).await.unwrap().task.question().is_none());
            at(&service, RESPONSE_DELAY_MS + 60_000);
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

#[tokio::test]
async fn a_verified_different_merge_commit_hands_off_the_durable_receipt() {
    let (remote, _home, service, server) = approved(&[MergeReply::MismatchedReceipt]).await;
    let result = scheduled(&service).await;
    let stored = recorded(&service).await.unwrap();
    let receipt = "e".repeat(40);
    assert_eq!(stored.receipt.as_ref().unwrap().as_str(), receipt);
    assert_eq!(sent(&remote), 1);
    assert_eq!(result, RECEIPT_CONTRADICTED);
    let detail: Value = serde_json::from_str(&journal_detail(&service, "question_asked")).unwrap();
    assert_eq!(detail["receiptCommit"], receipt);
    assert_eq!(detail["observedCommit"], RECEIPT_SHA);
    assert_eq!(detail["observedState"], "merged");
    assert_eq!(detail["observedHead"], stored.binding.head.as_str());

    let service = restarted(service, &remote, 180_000);
    assert_eq!(
        scheduled(&service).await,
        Action::Wait(WaitReason::Question)
    );
    let row = service.task(TASK).await.unwrap();
    service.native_task_decision(&row).await.unwrap();
    {
        let state = service.state.lock().await;
        let project = state.settings.planning_projects().next().unwrap();
        let decision = state.store.decisions(project, true).unwrap().remove(0);
        assert!(decision.input.question.contains(&receipt));
        assert!(decision.input.question.contains(RECEIPT_SHA));
    }
    assert_eq!(recorded(&service).await, Some(stored));
    assert_eq!(sent(&remote), 1);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn the_final_closeout_read_hands_off_a_conflicting_receipt_before_touching_custody() {
    for with_checkout in [false, true] {
        let (remote, _home, service, server) = approved(&[MergeReply::MergedReceipt]).await;
        assert_eq!(scheduled(&service).await, Action::Advance(Phase::Closing));
        let before = service.task(TASK).await.unwrap();
        let stored = recorded(&service).await.unwrap();
        assert_eq!(stored.unanswered, 0);
        assert_eq!(stored.last_attempt_ms, START);
        assert_eq!(stored.receipt.as_ref().map(Head::as_str), Some(RECEIPT_SHA));
        let checkout_path = {
            let worktrees = service.worktrees();
            let checkout = worktrees
                .checkout(&service.fixture().checkout, REPOSITORY, TASK)
                .unwrap();
            if with_checkout {
                checkout.allocate(&stored.binding.head).unwrap();
            }
            checkout.path().to_owned()
        };

        let service = restarted(service, &remote, 1);
        // The scheduler sees the matching commit. Only the fresh closeout GET sees the change.
        let result = final_read(&service, &remote, || {
            set_merge_commit(&remote, OTHER_MERGE_SHA);
        })
        .await;
        assert_eq!(result.unwrap(), RECEIPT_CONTRADICTED);
        assert_eq!(checkout_path.exists(), with_checkout);
        let trash = service.storage.work().path().join(".trash");
        assert!(!trash.exists() || trash.read_dir().unwrap().next().is_none());
        let row = service.task(TASK).await.unwrap();
        assert_eq!(row.task.phase(), Phase::Merging);
        assert_eq!(row.task.verdict(), before.task.verdict());
        assert_eq!(row.task.operator_question(), Some(&stored.binding.head));
        let detail: Value =
            serde_json::from_str(&journal_detail(&service, "question_asked")).unwrap();
        assert_eq!(detail["receiptCommit"], RECEIPT_SHA);
        assert_eq!(detail["observedCommit"], OTHER_MERGE_SHA);
        assert_eq!(detail["observedState"], "merged");
        assert_eq!(detail["observedHead"], stored.binding.head.as_str());

        let service = restarted(service, &remote, 180_000);
        assert_eq!(
            scheduled(&service).await,
            Action::Wait(WaitReason::Question)
        );
        service.native_task_decision(&row).await.unwrap();
        {
            let state = service.state.lock().await;
            let project = state.settings.planning_projects().next().unwrap();
            let decision = state.store.decisions(project, true).unwrap().remove(0);
            assert!(decision.input.question.contains(RECEIPT_SHA));
            assert!(decision.input.question.contains(OTHER_MERGE_SHA));
        }
        assert_eq!(
            *remote.merges.lock().unwrap(),
            [json!({"sha": stored.binding.head, "merge_method": "merge"})]
        );
        assert_eq!(recorded(&service).await, Some(stored));
        assert_eq!(checkout_path.exists(), with_checkout);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test]
async fn closeout_waits_for_available_receipt_confirmation_and_accepts_a_merge_without_receipt() {
    for reply in [MergeReply::MergedReceipt, MergeReply::LostAfterMerging] {
        let (remote, _home, mut service, server) = approved(&[reply]).await;
        assert_eq!(scheduled(&service).await, Action::Advance(Phase::Closing));
        let stored = recorded(&service).await.unwrap();
        let expected = if stored.receipt.is_some() {
            assert!(matches!(
                final_read(&service, &remote, || {
                    remote.pull_unreadable.store(true, Ordering::Relaxed);
                })
                .await,
                Err(ServiceError::Forge(_))
            ));
            let task = service.task(TASK).await.unwrap().task;
            assert_eq!(task.phase(), Phase::Closing);
            assert!(task.question().is_none());
            remote.pull_unreadable.store(false, Ordering::Relaxed);
            service = restarted(service, &remote, 1);
            RECEIPT_SHA
        } else {
            OTHER_MERGE_SHA
        };
        assert!(matches!(
            final_read(&service, &remote, || set_merge_commit(&remote, expected)).await.unwrap(),
            Action::Close { commit, .. } if commit.as_str() == expected
        ));
        assert_eq!(service.task(TASK).await.unwrap().task.phase(), Phase::Done);
        let detail: Value =
            serde_json::from_str(&journal_detail(&service, "closed_checkout_absent")).unwrap();
        assert_eq!(detail["mergeCommit"], expected);
        assert_eq!(recorded(&service).await, Some(stored));
        assert_eq!(sent(&remote), 1);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test]
async fn a_reopened_pr_at_closeout_keeps_the_receipt_window_and_retry_binding() {
    let (remote, _home, service, server) = approved(&[MergeReply::MergedReceipt]).await;
    assert_eq!(scheduled(&service).await, Action::Advance(Phase::Closing));
    let stored = recorded(&service).await.unwrap();
    at(&service, 59_999);
    assert_eq!(
        final_read(&service, &remote, || remote
            .merged
            .store(false, Ordering::Relaxed))
        .await
        .unwrap(),
        WAITING
    );
    assert!(service.task(TASK).await.unwrap().task.question().is_none());
    at(&service, 60_000);
    assert_eq!(scheduled(&service).await, RECEIPT_CONTRADICTED);

    let service = restarted(service, &remote, 120_000);
    let retry = nucleus_core::Command::Answer(nucleus_core::Answer::Retry);
    remote
        .pull_changes
        .lock()
        .unwrap()
        .push(("/head/sha", json!(OTHER_MERGE_SHA)));
    assert!(matches!(
        service.command(TASK, &operator(), retry.clone()).await,
        Err(ServiceError::Core(
            CommandError::AnswerDoesNotMatch | CommandError::HeadChanged
        ))
    ));
    assert_eq!(recorded(&service).await, Some(stored.clone()));
    remote.pull_changes.lock().unwrap().clear();
    service.command(TASK, &operator(), retry).await.unwrap();
    let clearance: Value =
        serde_json::from_str(&journal_detail(&service, "merge_retry_authorized")).unwrap();
    assert_eq!(
        clearance,
        json!({
            "pullUrl": stored.binding.pull_url,
            "head": stored.binding.head,
            "question": "merge_receipt_contradicted",
        })
    );
    assert_eq!(recorded(&service).await, None);
    assert_eq!(sent(&remote), 1);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

async fn final_read(
    service: &Service,
    remote: &ForgeFixture,
    change: impl FnOnce(),
) -> Result<Action, ServiceError> {
    remote.hold_nth("pull", 2);
    let pass = advance(service);
    tokio::pin!(pass);
    tokio::select! {
        result = &mut pass => panic!("closeout finished before its fresh GET: {result:?}"),
        () = remote.held.notified() => {}
    }
    change();
    remote.release.notify_one();
    pass.await
}

fn set_merge_commit(remote: &ForgeFixture, commit: &str) {
    remote.merged.store(false, Ordering::Relaxed);
    *remote.pull_changes.lock().unwrap() = vec![
        ("/merged", json!(true)),
        ("/state", json!("closed")),
        ("/merge_commit_sha", json!(commit)),
    ];
}

#[tokio::test]
async fn a_later_verified_contradiction_hands_off_the_receipt_before_the_open_deadline() {
    for merged in [true, false] {
        let (remote, _home, service, server) = approved(&[MergeReply::MergedReceiptStale]).await;
        assert_eq!(scheduled(&service).await, WAITING);
        let stored = recorded(&service).await.unwrap();
        {
            let mut changes = remote.pull_changes.lock().unwrap();
            changes.push(("/state", json!("closed")));
            if merged {
                changes.extend([
                    ("/merged", json!(true)),
                    ("/merge_commit_sha", json!("e".repeat(40))),
                ]);
            }
        }
        let service = restarted(service, &remote, 1);
        assert_eq!(scheduled(&service).await, RECEIPT_CONTRADICTED);
        let detail: Value =
            serde_json::from_str(&journal_detail(&service, "question_asked")).unwrap();
        assert_eq!(detail["receiptCommit"], RECEIPT_SHA);
        assert_eq!(
            detail["observedState"],
            if merged { "merged" } else { "closed" }
        );
        assert_eq!(detail["observedHead"], stored.binding.head.as_str());
        assert_eq!(
            scheduled(&service).await,
            Action::Wait(WaitReason::Question)
        );
        assert_eq!(recorded(&service).await, Some(stored));
        assert_eq!(sent(&remote), 1);

        remote.pull_changes.lock().unwrap().clear();
        remote.merged.store(true, Ordering::Relaxed);
        assert_eq!(scheduled(&service).await, Action::Advance(Phase::Merging));
        assert_eq!(scheduled(&service).await, Action::Advance(Phase::Closing));
        assert_eq!(sent(&remote), 1);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test]
async fn three_unanswered_writes_take_precedence_over_worker_recovery() {
    let remote = ForgeFixture::new(10, Delivery::Saved);
    let (_home, service, server) = create_service(&remote).await;
    for (brief, at_readback) in [("worker-readback", true), ("worker-next-pass", false)] {
        three_unanswered_before_worker_recovery(&service, &remote, brief, at_readback).await;
    }
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

async fn three_unanswered_before_worker_recovery(
    service: &Service,
    remote: &ForgeFixture,
    brief: &str,
    at_readback: bool,
) {
    let before = sent(remote);
    *remote.graphql_reply.lock().unwrap() = None;
    remote
        .merge_replies
        .lock()
        .unwrap()
        .extend([MergeReply::Lost; 3]);
    *remote.pull_changes.lock().unwrap() = vec![("/head/ref", json!(format!("ns-{brief}")))];
    let head = &service.fixture().start;
    let (task, mut observation) = crate::tests::code_task_at_merge(brief, head);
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
    let pass = || async {
        let row = service.task(brief).await.unwrap();
        Box::pin(service.advance(&row, &service.host.fixture_pass()))
            .await
            .unwrap()
    };
    let attempts = || async {
        let pr = task.pull_request().unwrap();
        service
            .state
            .lock()
            .await
            .store
            .merge_attempts(brief, &pr.url, head)
            .unwrap()
            .unwrap()
            .unanswered
    };
    for elapsed_ms in [0, 60_000] {
        at(service, elapsed_ms);
        assert_eq!(pass().await, WAITING);
    }
    at(service, 120_000);
    let conflict = || {
        let mut checks = forge_checks(head);
        let pr = &mut checks["data"]["repository"]["pullRequest"];
        pr["mergeable"] = json!("CONFLICTING");
        pr["mergeStateStatus"] = json!("DIRTY");
        *remote.graphql_reply.lock().unwrap() = Some((StatusCode::OK, checks));
    };
    let result = if at_readback {
        remote.hold_nth("merge", 1);
        let release = async {
            remote.held.notified().await;
            assert_eq!(attempts().await, 3);
            at(service, 180_000);
            conflict();
            remote.release.notify_one();
        };
        tokio::join!(pass(), release).0
    } else {
        assert_eq!(pass().await, WAITING);
        conflict();
        at(service, 179_999);
        assert_eq!(pass().await, WAITING);
        at(service, 180_000);
        pass().await
    };
    assert_eq!(sent(remote) - before, 3, "{brief}");
    assert_eq!(attempts().await, 3, "{brief}");
    observation.forge = nucleus_core::Observed::Known(service.command_forge(&task).await.unwrap());
    assert_eq!(
        nucleus_core::decide(&task, &observation),
        Action::Advance(Phase::Working),
        "{brief}"
    );
    assert_eq!(result, HANDED_OVER, "{brief}");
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
                // Fault injection: the trigger fails the durable receipt write
                // that the service commits before it starts the readback.
                database
                    .execute_batch(
                        "CREATE TRIGGER inject_receipt_write_fault BEFORE INSERT ON events
                     WHEN NEW.kind = 'merge_attempt' AND json_extract(NEW.detail, '$.receipt') IS NOT NULL
                     BEGIN SELECT RAISE(ABORT, 'fixture rejects receipt'); END;",
                    )
                    .unwrap();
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
    let attempt = recorded(&service).await.expect("durable merge receipt");
    assert_eq!(
        attempt.binding.pull_url,
        forge_pull(&head)["html_url"].as_str().unwrap()
    );
    assert_eq!(attempt.binding.head, head);
    assert_eq!(attempt.binding.base, head);
    assert_eq!(attempt.unanswered, 0);
    assert_eq!(attempt.last_attempt_ms, START);
    assert_eq!(
        attempt.receipt.as_ref().map(Head::as_str),
        Some(RECEIPT_SHA)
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

async fn approve_head(service: &Service, head: &Head) {
    let row = service.task(TASK).await.unwrap();
    let pr = nucleus_core::PullRequest {
        url: forge_pull(head)["html_url"].as_str().unwrap().to_owned(),
        head: head.clone(),
    };
    let observation = nucleus_core::Observation {
        forge: Observed::Known(Forge::Open {
            pr,
            checks: nucleus_core::CheckState::Ready,
        }),
        host: Observed::Known(nucleus_core::Host::Retained {
            thread: format!("thread:{TASK}"),
            state: nucleus_core::RetainedThread::Queueable,
        }),
        workspace: Observed::Known(nucleus_core::Workspace::Clean(head.clone())),
    };
    let mut updated = row.task.clone();
    let _ = updated.reconcile(&observation);
    let credential = updated
        .reserve_grouped_launch(
            &observation,
            nucleus_core::LaunchInputs {
                scratch: None,
                thread: format!("thread:{TASK}"),
                started_at: 2,
                input: "fixture-only wire".into(),
            },
            &[3; 32],
            None,
            "fixture-group".into(),
        )
        .expect("reserve exact callback run");
    let instance = updated.run().unwrap().launch().instance.clone();
    service
        .save(&row, updated, &event("fixture_review_run"))
        .await
        .unwrap();
    service
        .report(
            TASK,
            &instance,
            credential.as_bytes(),
            Report::Review {
                head: head.clone(),
                decision: Review::Approve,
                summary: "Fresh approval".into(),
                finding_titles: Vec::new(),
                no_code_defect: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(scheduled(service).await, Action::Advance(Phase::Merging));
}

async fn inject_unrelated_retry_clearances(
    service: &Service,
    pull_url: &str,
    head_a: &Head,
    head_b: &Head,
) {
    {
        let mut state = service.state.lock().await;
        let binding_b = nucleus_store::MergeBinding {
            pull_url: pull_url.to_owned(),
            head: head_b.clone(),
            base: head_a.clone(),
        };
        assert!(matches!(
            state
                .store
                .claim_merge_attempt(TASK, binding_b, START + 180_000)
                .unwrap(),
            MergeClaim::Claimed(_)
        ));
    }
    let db = rusqlite::Connection::open(service.storage.database().path().join("engine.sqlite"))
        .unwrap();
    for detail in [
        String::new(),
        json!({
            "pullUrl": "https://github.com/example/other/pull/99",
            "head": head_a,
            "question": "merge_receipt_contradicted",
        })
        .to_string(),
        json!({
            "pullUrl": pull_url,
            "head": head_a,
            "question": "merge_unanswered",
        })
        .to_string(),
    ] {
        let seq: i64 = db
            .query_row(
                "SELECT coalesce(max(sequence), 0) + 1 FROM events WHERE task_id = ?1",
                [TASK],
                |row| row.get(0),
            )
            .unwrap();
        db.execute(
            "INSERT INTO events (task_id, sequence, at, kind, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                TASK,
                seq,
                i64::try_from(START + 190_000).unwrap(),
                nucleus_store::MERGE_RETRY_AUTHORIZED,
                detail,
            ],
        )
        .unwrap();
    }
}

#[tokio::test]
async fn a_positive_receipt_survives_head_churn_restart_and_unrelated_retry_clearance() {
    let (remote, _home, service, server) = approved(&[
        MergeReply::MergedReceiptStale,
        MergeReply::Lost,
        MergeReply::Lost,
        MergeReply::Lost,
        MergeReply::Lost,
    ])
    .await;
    let head_a = service.fixture().start.clone();
    let head_b: Head = "b".repeat(40).parse().unwrap();
    let pull_url = forge_pull(&head_a)["html_url"].as_str().unwrap().to_owned();
    let receipt: Head = RECEIPT_SHA.parse().unwrap();

    // Head A receives a positive merge receipt while readback stays open.
    assert_eq!(scheduled(&service).await, WAITING);
    assert_eq!(sent(&remote), 1);
    assert_eq!(
        recorded_for(&service, &pull_url, &head_a)
            .await
            .and_then(|attempt| attempt.receipt),
        Some(receipt.clone())
    );

    // Head changes to B: exact-head review runs, then B gets its own claims and retry clearance.
    remote
        .pull_changes
        .lock()
        .unwrap()
        .push(("/head/sha", json!(head_b)));
    assert_eq!(scheduled(&service).await, Action::Advance(Phase::Reviewing));
    approve_head(&service, &head_b).await;
    for (index, due) in [0_u64, 60_000, 120_000].into_iter().enumerate() {
        at(&service, due);
        assert_eq!(scheduled(&service).await, WAITING);
        assert_eq!(sent(&remote), index + 2);
    }
    at(&service, 180_000);
    assert_eq!(scheduled(&service).await, HANDED_OVER);
    service
        .command(
            TASK,
            &operator(),
            nucleus_core::Command::Answer(nucleus_core::Answer::Retry),
        )
        .await
        .unwrap();
    assert_eq!(recorded_for(&service, &pull_url, &head_b).await, None);

    // Unrelated PR target, wrong question for A, and legacy empty clearance after B cannot erase A.
    inject_unrelated_retry_clearances(&service, &pull_url, &head_a, &head_b).await;

    // Canonical PR URL matching recovers A's receipt across case and trailing slash.
    let mixed_case_url = format!(
        "{}/",
        pull_url.replacen("example/fixture", "Example/Fixture", 1)
    );
    assert_eq!(
        recorded_for(&service, &mixed_case_url, &head_a)
            .await
            .and_then(|attempt| attempt.receipt),
        Some(receipt)
    );

    // Process restarts; head returns to A with fresh approval; no new PUT for A is sent.
    let service = restarted(service, &remote, 240_000);
    remote
        .pull_changes
        .lock()
        .unwrap()
        .push(("/head/sha", json!(head_a)));
    assert_eq!(scheduled(&service).await, Action::Advance(Phase::Reviewing));
    approve_head(&service, &head_a).await;
    assert_eq!(scheduled(&service).await, RECEIPT_CONTRADICTED);
    assert_eq!(sent(&remote), 4);
    {
        let merges = remote.merges.lock().unwrap();
        assert_eq!(
            merges
                .iter()
                .filter(|body| body["sha"] == json!(head_a))
                .count(),
            1
        );
        assert_eq!(
            merges
                .iter()
                .filter(|body| body["sha"] == json!(head_b))
                .count(),
            3
        );
    }
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn three_unanswered_attempts_hand_off_with_pending_checks_and_never_send_a_fourth() {
    let (remote, _home, service, server) = approved(&[MergeReply::Lost; 4]).await;
    let head = service.fixture().start.clone();

    // Ordinary eligible retries happen 60 seconds apart up to three attempts.
    for attempt in 1..=3_u64 {
        let due = (attempt - 1) * 60_000;
        if attempt > 1 {
            at(&service, due - 1);
            assert_eq!(scheduled(&service).await, WAITING);
            assert_eq!(sent(&remote), usize::try_from(attempt - 1).unwrap());
            at(&service, due);
        }
        assert_eq!(scheduled(&service).await, WAITING);
        assert_eq!(sent(&remote), usize::try_from(attempt).unwrap());
        assert_eq!(
            unanswered(&service).await,
            Some(u8::try_from(attempt).unwrap())
        );
    }

    // Pending checks on the same open head must respect the 60s spacing, then hand off without a 4th PUT.
    remote.checks_pending.store(true, Ordering::Relaxed);
    let service = restarted(service, &remote, 179_999);
    assert_eq!(scheduled(&service).await, WAITING);
    assert!(service.task(TASK).await.unwrap().task.question().is_none());
    assert_eq!(sent(&remote), 3);

    at(&service, 180_000);
    assert_eq!(scheduled(&service).await, HANDED_OVER);
    assert_eq!(sent(&remote), 3);
    assert_eq!(
        service.task(TASK).await.unwrap().task.operator_question(),
        Some(&head)
    );

    // Across wakes and restart, exactly one operator handoff is recorded and no 4th PUT is sent.
    let mut service = restarted(service, &remote, 600_000);
    for _ in 0..2 {
        assert_eq!(
            scheduled(&service).await,
            Action::Wait(WaitReason::Question)
        );
        service = restarted(service, &remote, 900_000);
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
    assert_eq!(sent(&remote), 3);

    // Confirmed merge completes and closes the operator question without another PUT.
    remote.merged.store(true, Ordering::Relaxed);
    assert_eq!(scheduled(&service).await, Action::Advance(Phase::Merging));
    assert_eq!(scheduled(&service).await, Action::Advance(Phase::Closing));
    assert!(service.task(TASK).await.unwrap().task.question().is_none());
    assert_eq!(sent(&remote), 3);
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

fn unreadable_graphql_reply(label: &str, head: &Head) -> (StatusCode, Value) {
    match label {
        "http_502" => (StatusCode::BAD_GATEWAY, json!({"message": "Bad Gateway"})),
        "graphql_errors" => (
            StatusCode::OK,
            json!({"errors": [{"type": "INTERNAL", "message": "checks unavailable"}]}),
        ),
        "missing_rollup" => {
            let mut checks = forge_checks(head);
            checks["data"]["repository"]["pullRequest"]
                .as_object_mut()
                .unwrap()
                .remove("statusCheckRollup");
            (StatusCode::OK, checks)
        }
        "partial_error_matching" => {
            let mut checks = forge_checks(head);
            checks["errors"] = json!([{"type": "INTERNAL", "message": "check field unavailable"}]);
            (StatusCode::OK, checks)
        }
        "errors_null" => {
            let mut checks = forge_checks(head);
            checks["errors"] = Value::Null;
            (StatusCode::OK, checks)
        }
        "envelope_array" => (StatusCode::OK, json!([])),
        other => panic!("unexpected fixture label {other}"),
    }
}

#[tokio::test]
async fn unreadable_graphql_checks_hand_off_contradicted_receipt_and_exhausted_attempts() {
    for label in ["http_502", "graphql_errors"] {
        // Contradicted receipt: respects 60s deadline, then hands off without another write,
        // and later closes cleanly on a confirmed merge.
        let (remote, _home, service, server) = approved(&[MergeReply::MergedReceiptStale]).await;
        let head = service.fixture().start.clone();
        assert_eq!(scheduled(&service).await, WAITING, "{label}");
        assert_eq!(sent(&remote), 1, "{label}");

        *remote.graphql_reply.lock().unwrap() = Some(unreadable_graphql_reply(label, &head));
        let service = restarted(service, &remote, 59_999);
        assert_eq!(scheduled(&service).await, WAITING, "{label}");
        assert!(
            service.task(TASK).await.unwrap().task.question().is_none(),
            "{label}"
        );
        assert_eq!(sent(&remote), 1, "{label}");

        at(&service, 60_000);
        assert_eq!(scheduled(&service).await, RECEIPT_CONTRADICTED, "{label}");
        assert_eq!(sent(&remote), 1, "{label}");
        let asked_detail: Value =
            serde_json::from_str(&journal_detail(&service, "question_asked")).unwrap();
        assert_eq!(asked_detail["receiptCommit"], json!(RECEIPT_SHA));
        assert_eq!(asked_detail["observedHead"], json!(head));
        assert_eq!(asked_detail["observedState"], json!("open"));

        remote.merged.store(true, Ordering::Relaxed);
        assert_eq!(
            scheduled(&service).await,
            Action::Advance(Phase::Merging),
            "{label}"
        );
        assert_eq!(
            scheduled(&service).await,
            Action::Advance(Phase::Closing),
            "{label}"
        );
        assert_eq!(sent(&remote), 1, "{label}");
        server.abort();
    }
}

#[tokio::test]
async fn unreadable_graphql_checks_hand_off_three_unanswered_attempts_without_fourth_write() {
    for label in ["http_502", "graphql_errors"] {
        let (remote, _home, mut service, server) = approved(&[MergeReply::Lost; 4]).await;
        let head = service.fixture().start.clone();
        for attempt in 1..=3 {
            let due = u64::from(attempt - 1) * 60_000;
            at(&service, due);
            assert_eq!(advance(&service).await.unwrap(), WAITING, "{label}");
            assert_eq!(sent(&remote), usize::from(attempt), "{label}");
            assert_eq!(unanswered(&service).await, Some(attempt), "{label}");
        }

        *remote.graphql_reply.lock().unwrap() = Some(unreadable_graphql_reply(label, &head));
        service = restarted(service, &remote, 179_999);
        assert_eq!(scheduled(&service).await, WAITING, "{label}");
        assert!(
            service.task(TASK).await.unwrap().task.question().is_none(),
            "{label}"
        );
        assert_eq!(sent(&remote), 3, "{label}");

        at(&service, 180_000);
        assert_eq!(scheduled(&service).await, HANDED_OVER, "{label}");
        assert_eq!(sent(&remote), 3, "{label}");

        let service = restarted(service, &remote, 600_000);
        for _ in 0..2 {
            assert_eq!(
                scheduled(&service).await,
                Action::Wait(WaitReason::Question),
                "{label}"
            );
        }
        assert_eq!(sent(&remote), 3, "{label}");

        // Operator retry clears the question while GraphQL is still down,
        // yet unknown checks continue to block any 4th write.
        let retry = nucleus_core::Command::Answer(nucleus_core::Answer::Retry);
        service.command(TASK, &operator(), retry).await.unwrap();
        assert_eq!(scheduled(&service).await, WAITING, "{label}");
        assert_eq!(sent(&remote), 3, "{label}");
        server.abort();
    }
}

#[tokio::test]
async fn a_moved_rest_base_hands_off_one_or_two_unanswered_attempts_even_without_ready_checks() {
    for (attempts, label, moved) in [
        (1, "pending", true),
        (2, "pending", true),
        (1, "errors_null", true),
        (2, "errors_null", true),
        (1, "envelope_array", true),
        (2, "missing_rollup", true),
        (1, "pending", false),
        (2, "errors_null", false),
        (1, "graphql_errors", false),
        (1, "missing_rollup", false),
        (1, "partial_error_matching", false),
    ] {
        let (remote, _home, service, server) = approved(&[MergeReply::Lost; 3]).await;
        let head = service.fixture().start.clone();
        let base = "e".repeat(40);
        for attempt in 0..attempts {
            at(&service, u64::from(attempt) * 60_000);
            assert_eq!(scheduled(&service).await, WAITING, "{label}");
        }
        let stored = recorded(&service).await.unwrap();
        assert_eq!(stored.binding.base, head, "{label}");
        assert_eq!(stored.unanswered, attempts, "{label}");
        if moved {
            remote
                .pull_changes
                .lock()
                .unwrap()
                .push(("/base/sha", json!(base)));
        }
        if label == "pending" {
            remote.checks_pending.store(true, Ordering::Relaxed);
        } else {
            let (status, mut body) = unreadable_graphql_reply(label, &head);
            if moved && let Some(oid) = body.pointer_mut("/data/repository/pullRequest/baseRefOid")
            {
                *oid = json!(base);
            }
            *remote.graphql_reply.lock().unwrap() = Some((status, body));
        }

        let due = u64::from(attempts) * 60_000;
        let service = restarted(service, &remote, due - 1);
        let wait = if !moved && label == "pending" {
            Action::Wait(WaitReason::ChecksPending)
        } else {
            WAITING
        };
        assert_eq!(scheduled(&service).await, wait, "{label}, moved={moved}");
        assert!(
            service.task(TASK).await.unwrap().task.question().is_none(),
            "{label}"
        );
        at(&service, due);
        let expected = if moved { HANDED_OVER } else { wait };
        assert_eq!(
            scheduled(&service).await,
            expected,
            "{label}, moved={moved}"
        );
        assert_eq!(sent(&remote), usize::from(attempts), "{label}");
        assert_eq!(recorded(&service).await, Some(stored), "{label}");
        if moved {
            assert_eq!(
                service.task(TASK).await.unwrap().task.operator_question(),
                Some(&head)
            );
            assert!(journal_detail(&service, "question_asked").contains("The base moved"));
            assert_eq!(
                scheduled(&service).await,
                Action::Wait(WaitReason::Question)
            );
            assert_eq!(sent(&remote), usize::from(attempts));
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test]
async fn unknown_checks_read_failure_and_target_mismatch_block_writes_and_handoff() {
    // After 3 unanswered attempts past 60s, REST read failure or state/head/base mismatch
    // never hands off and never sends a 4th write.
    let moved = "e".repeat(40);
    for case in [
        "rest_500",
        "rest_base",
        "rest_url",
        "graphql_base",
        "graphql_head",
        "graphql_state",
        "graphql_base_oid",
        "graphql_partial_error_base",
        "graphql_partial_error_head",
        "graphql_partial_error_state",
        "graphql_partial_error_base_oid",
        "merged",
    ] {
        let (remote, _home, service, server) = approved(&[MergeReply::Lost; 4]).await;
        for attempt in 1_u64..=3 {
            at(&service, (attempt - 1) * 60_000);
            assert_eq!(advance(&service).await.unwrap(), WAITING, "{case}");
        }
        assert_eq!(sent(&remote), 3, "{case}");
        let head = service.fixture().start.clone();
        match case {
            "rest_500" => remote.pull_unreadable.store(true, Ordering::Relaxed),
            "rest_base" => remote
                .pull_changes
                .lock()
                .unwrap()
                .push(("/base/ref", json!("release"))),
            "rest_url" => remote
                .pull_changes
                .lock()
                .unwrap()
                .push(("/html_url", json!("https://github.com/other/repo/pull/1"))),
            "graphql_base"
            | "graphql_head"
            | "graphql_state"
            | "graphql_base_oid"
            | "graphql_partial_error_base"
            | "graphql_partial_error_head"
            | "graphql_partial_error_state"
            | "graphql_partial_error_base_oid" => {
                let mut checks = forge_checks(&head);
                let pr = &mut checks["data"]["repository"]["pullRequest"];
                match case {
                    "graphql_base" | "graphql_partial_error_base" => {
                        pr["baseRefName"] = json!("release");
                    }
                    "graphql_head" | "graphql_partial_error_head" => {
                        pr["headRefOid"] = json!(moved);
                    }
                    "graphql_state" | "graphql_partial_error_state" => {
                        pr["state"] = json!("CLOSED");
                    }
                    _ => pr["baseRefOid"] = json!(moved),
                }
                if case.starts_with("graphql_partial_error_") {
                    checks["errors"] =
                        json!([{"type": "INTERNAL", "message": "check field failed"}]);
                }
                *remote.graphql_reply.lock().unwrap() = Some((StatusCode::OK, checks));
            }
            _ => {
                remote.merged.store(true, Ordering::Relaxed);
                *remote.graphql_reply.lock().unwrap() =
                    Some((StatusCode::BAD_GATEWAY, json!({"message": "Bad Gateway"})));
            }
        }
        let service = restarted(service, &remote, 180_000);
        let result = advance(&service).await;
        match case {
            "rest_500" => assert!(matches!(result, Err(ServiceError::Forge(_))), "{case}"),
            "rest_base" | "graphql_base" | "graphql_partial_error_base" => assert!(
                matches!(result, Err(ServiceError::Forge(ForgeError::BaseChanged))),
                "{case}: {result:?}"
            ),
            "rest_url" => assert!(
                matches!(result, Err(ServiceError::Forge(ForgeError::Identity))),
                "{case}: {result:?}"
            ),
            "graphql_head"
            | "graphql_state"
            | "graphql_base_oid"
            | "graphql_partial_error_head"
            | "graphql_partial_error_state"
            | "graphql_partial_error_base_oid" => assert!(
                matches!(result, Err(ServiceError::Forge(ForgeError::Incomplete))),
                "{case}: {result:?}"
            ),
            _ => assert_eq!(result.unwrap(), Action::Advance(Phase::Closing), "{case}"),
        }
        assert!(
            service.task(TASK).await.unwrap().task.question().is_none(),
            "{case}"
        );
        assert_eq!(sent(&remote), 3, "{case}");
        server.abort();
    }
}

#[tokio::test]
async fn a_malformed_envelope_cannot_hide_disagreement_or_rate_limits_at_a_moved_base() {
    for (limited, attempts) in [(false, 1), (true, 1), (true, 3)] {
        let (remote, _home, service, server) = approved(&[MergeReply::Lost; 3]).await;
        for attempt in 0..attempts {
            at(&service, attempt * 60_000);
            assert_eq!(advance(&service).await.unwrap(), WAITING);
        }
        let stored = recorded(&service).await.unwrap();
        let base = "e".repeat(40);
        remote
            .pull_changes
            .lock()
            .unwrap()
            .push(("/base/sha", json!(base)));
        let (status, mut body) = unreadable_graphql_reply("errors_null", &stored.binding.head);
        let pr = &mut body["data"]["repository"]["pullRequest"];
        pr["baseRefOid"] = json!(base);
        pr["baseRefName"] = json!("release");
        if limited {
            body["errors"] = json!([null, {"type": "RATE_LIMITED"}]);
        }
        *remote.graphql_reply.lock().unwrap() = Some((status, body));
        at(&service, attempts * 60_000);
        let result = advance(&service).await;
        if limited {
            assert!(matches!(
                result,
                Err(ServiceError::Forge(ForgeError::Deferred { .. }))
            ));
        } else {
            assert!(matches!(
                result,
                Err(ServiceError::Forge(ForgeError::BaseChanged))
            ));
        }
        assert!(service.task(TASK).await.unwrap().task.question().is_none());
        assert_eq!(recorded(&service).await, Some(stored));
        assert_eq!(sent(&remote), usize::try_from(attempts).unwrap());
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test]
async fn redirected_merge_replies_stay_unanswered_and_never_hit_redirect_target() {
    for status in [
        StatusCode::MOVED_PERMANENTLY,
        StatusCode::FOUND,
        StatusCode::TEMPORARY_REDIRECT,
        StatusCode::PERMANENT_REDIRECT,
    ] {
        let (remote, _home, service, server) = approved(&[
            MergeReply::Lost,
            MergeReply::Lost,
            MergeReply::Redirect(status),
            MergeReply::Lost,
        ])
        .await;
        for attempt in 1..=3 {
            at(&service, u64::from(attempt - 1) * 60_000);
            assert_eq!(
                advance(&service).await.unwrap(),
                WAITING,
                "status {status} attempt {attempt}"
            );
            assert_eq!(
                unanswered(&service).await,
                Some(attempt),
                "status {status} attempt {attempt}"
            );
            assert_eq!(
                sent(&remote),
                usize::from(attempt),
                "status {status} attempt {attempt}"
            );
            assert_eq!(
                remote.redirect_hits.load(Ordering::Relaxed),
                0,
                "status {status} attempt {attempt}"
            );
        }
        assert!(
            service.task(TASK).await.unwrap().task.question().is_none(),
            "status {status} must not raise MergeBlocked"
        );
        at(&service, 179_999);
        assert_eq!(advance(&service).await.unwrap(), WAITING, "status {status}");
        assert_eq!(sent(&remote), 3, "status {status}");
        at(&service, 180_000);
        assert_eq!(
            advance(&service).await.unwrap(),
            HANDED_OVER,
            "status {status}"
        );
        let service = restarted(service, &remote, 240_000);
        assert_eq!(
            advance(&service).await.unwrap(),
            Action::Wait(WaitReason::Question),
            "status {status}"
        );
        assert_eq!(sent(&remote), 3, "status {status} must not send fourth PUT");
        assert_eq!(
            remote.redirect_hits.load(Ordering::Relaxed),
            0,
            "status {status} must not hit redirect target"
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test]
async fn redirected_merge_with_failed_readback_still_blocks_fourth_put() {
    let (remote, _home, service, server) = approved(&[
        MergeReply::Lost,
        MergeReply::Lost,
        MergeReply::RedirectThenUnreadableReadback(StatusCode::PERMANENT_REDIRECT),
        MergeReply::Lost,
    ])
    .await;
    for attempt in 1_u8..=2 {
        at(&service, u64::from(attempt - 1) * 60_000);
        assert_eq!(advance(&service).await.unwrap(), WAITING);
    }
    at(&service, 120_000);
    let result = advance(&service).await;
    assert!(
        matches!(
            result,
            Err(ServiceError::Forge(ForgeError::Status(
                StatusCode::INTERNAL_SERVER_ERROR
            )))
        ),
        "expected 500 readback failure, got {result:?}"
    );
    assert_eq!(unanswered(&service).await, Some(3));
    assert_eq!(sent(&remote), 3);
    assert_eq!(remote.redirect_hits.load(Ordering::Relaxed), 0);
    assert!(service.task(TASK).await.unwrap().task.question().is_none());

    remote.pull_unreadable.store(false, Ordering::Relaxed);
    let service = restarted(service, &remote, 179_999);
    assert_eq!(advance(&service).await.unwrap(), WAITING);
    assert_eq!(unanswered(&service).await, Some(3));
    assert_eq!(sent(&remote), 3);
    assert_eq!(remote.redirect_hits.load(Ordering::Relaxed), 0);

    at(&service, 180_000);
    assert_eq!(advance(&service).await.unwrap(), HANDED_OVER);
    assert_eq!(sent(&remote), 3);
    assert_eq!(remote.redirect_hits.load(Ordering::Relaxed), 0);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn fallback_checks_turning_pending_or_failed_during_pacing_record_no_attempt_or_put() {
    let fallback_reply = |head: &Head, state: &str, merge_state: &str, conclusion: Value| {
        let mut reply = forge_checks(head);
        let pr = &mut reply["data"]["repository"]["pullRequest"];
        pr["mergeStateStatus"] = json!(merge_state);
        pr["statusCheckRollup"] = json!({
            "state": state,
            "contexts": {
                "pageInfo": {"hasNextPage": false, "endCursor": null},
                "nodes": [{
                    "__typename": "CheckRun",
                    "name": "ci",
                    "conclusion": conclusion,
                    "isRequired": false,
                }],
            }
        });
        reply
    };
    for case in ["pending", "failed", "ready"] {
        let (remote, _home, service, server) = approved(&[MergeReply::MergedReceipt]).await;
        let head = service.fixture().start.clone();
        *remote.graphql_reply.lock().unwrap() = Some((
            StatusCode::OK,
            fallback_reply(&head, "SUCCESS", "CLEAN", json!("SUCCESS")),
        ));
        // Hold the post-pacing target read (after pass observation and merge preflight).
        remote.hold_nth("pull", 3);
        let mutate = async {
            remote.held.notified().await;
            match case {
                "pending" => {
                    *remote.graphql_reply.lock().unwrap() = Some((
                        StatusCode::OK,
                        fallback_reply(&head, "PENDING", "CLEAN", Value::Null),
                    ));
                }
                "failed" => {
                    *remote.graphql_reply.lock().unwrap() = Some((
                        StatusCode::OK,
                        fallback_reply(&head, "FAILURE", "UNSTABLE", json!("FAILURE")),
                    ));
                }
                "ready" => {}
                _ => unreachable!(),
            }
            remote.release.notify_one();
        };
        let (result, ()) = tokio::join!(advance(&service), mutate);
        let action = result.expect("advance merge");
        match case {
            "pending" => {
                assert_eq!(action, Action::Wait(WaitReason::ChecksPending));
                assert_eq!(sent(&remote), 0);
                assert!(recorded(&service).await.is_none());
                assert_eq!(
                    service.task(TASK).await.unwrap().task.phase(),
                    Phase::Merging
                );
            }
            "failed" => {
                assert_eq!(action, Action::Ask(Question::Repair(Repair::MergeBlocked)));
                assert_eq!(sent(&remote), 0);
                assert!(recorded(&service).await.is_none());
                assert_eq!(
                    service.task(TASK).await.unwrap().task.question(),
                    Some(&Question::Repair(Repair::MergeBlocked))
                );
            }
            "ready" => {
                assert_eq!(action, Action::Advance(Phase::Closing));
                assert_eq!(sent(&remote), 1);
                let attempts = recorded(&service).await.expect("merge receipt recorded");
                assert_eq!(attempts.unanswered, 0);
                assert_eq!(attempts.receipt, Some(RECEIPT_SHA.parse().unwrap()));
            }
            _ => unreachable!(),
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}
