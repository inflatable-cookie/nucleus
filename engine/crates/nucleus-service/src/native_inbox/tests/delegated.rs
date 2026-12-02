use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::Response,
};
use nucleus_core::{CheckState, Command, Forge, Observed, Phase, Verdict};
use nucleus_store::{MergeAnswer, MergeBinding, TaskAdmissionFacts};
use tower::ServiceExt as _;

use super::*;

const PLANNER: &str = "alpha-planner";
const ASKING: &str = "next-planner";
const AUDIT: &str = "/v1/planner/actions";

fn endpoint(id: &str) -> String {
    format!("/v1/planner/decisions/{id}/answer")
}

fn answer(project: &str, option: &str) -> Value {
    json!({"project":project, "answer":{"optionId":option}, "reason":"  Proceed as requested.  "})
}

async fn controller(
    fixture: &DecisionNoticeFixture,
    method: Method,
    path: &str,
    key: &[u8; 32],
    body: Value,
) -> Response {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "127.0.0.1:9")
        .header("authorization", format!("Bearer {}", hex::encode(key)))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    fixture.api.clone().oneshot(request).await.unwrap()
}

async fn audit(fixture: &DecisionNoticeFixture) -> Vec<Value> {
    let response = controller(fixture, Method::GET, AUDIT, &OPERATOR_KEY, Value::Null).await;
    assert_eq!(response.status(), StatusCode::OK);
    json_body(response).await.as_array().unwrap().clone()
}

async fn ask(fixture: &DecisionNoticeFixture, actor: &str) -> (String, String) {
    fixture.enroll(actor).await;
    let project = fixture.project_id(actor).await;
    let decision = fixture
        .t3_post(
            actor,
            &format!("/v1/planning/{project}/decisions"),
            serde_json::to_value(decision_input("Ship the fixture release?")).unwrap(),
        )
        .await;
    (project, decision["id"].as_str().unwrap().into())
}

#[tokio::test]
async fn instructed_answer_has_one_author_audit_and_notice_under_concurrent_retries() {
    let fixture = DecisionNoticeFixture::open().await;
    let (project, id) = ask(&fixture, ASKING).await;
    fixture.enroll(PLANNER).await;
    let path = endpoint(&id);
    let body = answer(&project, "ship");
    for invalid in [
        json!({"project":project,"answer":{"optionId":"ship"}}),
        json!({"project":project,"answer":{"optionId":"ship"},"reason":"  \n "}),
        json!({"project":project,"answer":{"optionId":"ship"},"reason":"x".repeat(4001)}),
        json!({"project":project,"answer":{"optionId":"ship"},"reason":"Reason","actor":ASKING}),
        answer(&project, "Ship now"),
    ] {
        assert_eq!(
            fixture.t3_request(PLANNER, &path, invalid).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    for (key, status) in [
        (&OPERATOR_KEY, StatusCode::FORBIDDEN),
        (&[11; 32], StatusCode::UNAUTHORIZED),
    ] {
        assert_eq!(
            controller(&fixture, Method::POST, &path, key, body.clone())
                .await
                .status(),
            status
        );
    }
    assert!(audit(&fixture).await.is_empty());

    let (first, retry) = tokio::join!(
        fixture.t3_request(PLANNER, &path, body.clone()),
        fixture.t3_request(PLANNER, &path, body),
    );
    let (applied, refused) = if first.status() == StatusCode::OK {
        (first, retry)
    } else {
        (retry, first)
    };
    assert_eq!(applied.status(), StatusCode::OK);
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let decision = json_body(applied).await;
    assert_eq!(decision["answer"]["author"], PLANNER);
    assert_eq!(decision["answer"]["onOperatorInstruction"], true);
    assert_eq!(decision["answer"]["note"], "Proceed as requested.");
    assert!(decision["answer"].get("relayed").is_none());
    let records = audit(&fixture).await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["actor"], PLANNER);
    assert_eq!(records[0]["action"], "decision.answer");
    assert_eq!(records[0]["target"], format!("{project}/{id}"));
    assert_eq!(records[0]["change"]["optionId"], "ship");
    assert_eq!(records[0]["reason"], "Proceed as requested.");
    assert_eq!(records[0]["outcome"], "applied");
    assert!(records[0]["atMs"].as_u64().unwrap() > 0);

    fixture.advance_tell().await.unwrap();
    fixture.started.store(true, Ordering::Relaxed);
    fixture.advance_tell().await.unwrap();
    assert!(!fixture.has_pending_tell().await);
    let sends = fixture.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0]["threadId"], ASKING);
    assert!(
        sends[0]["text"]
            .as_str()
            .unwrap()
            .contains("Recorded by planner alpha-planner on the operator's instruction.")
    );
}

#[tokio::test]
async fn withdrawn_planner_proof_cannot_record_an_answer() {
    let fixture = DecisionNoticeFixture::open().await;
    let (project, id) = ask(&fixture, PLANNER).await;
    fixture.service.enrollment_wake.notified().await;
    let path = endpoint(&id);
    let request = fixture.t3_request(PLANNER, &path, answer(&project, "ship"));
    tokio::pin!(request);
    let held = fixture.service.state.lock().await;
    assert!(futures_util::poll!(&mut request).is_pending());
    let withdraw = fixture.service.state.lock();
    tokio::pin!(withdraw);
    assert!(futures_util::poll!(&mut withdraw).is_pending());
    drop(held);
    assert!(futures_util::poll!(&mut request).is_pending());
    {
        let mut state = withdraw.await;
        state.enrolled_planners.clear();
        fixture.archived.store(true, Ordering::Relaxed);
    }

    tokio::select! {
        biased;
        () = fixture.service.enrollment_wake.notified() => {}
        _ = &mut request => panic!("request completed without reproving its caller"),
    }
    assert_eq!(
        fixture.service.take_enrollment().await.as_deref(),
        Some(PLANNER)
    );
    fixture.service.complete_enrollment(PLANNER).await;
    assert_eq!(request.await.status(), StatusCode::FORBIDDEN);
    assert!(audit(&fixture).await.is_empty());
    assert!(
        fixture
            .service
            .decisions(&project, true)
            .await
            .unwrap()
            .iter()
            .any(|decision| decision.id == id)
    );
}

#[tokio::test]
async fn audit_write_failure_cannot_return_a_success_or_be_hidden_by_retry() {
    let fixture = DecisionNoticeFixture::open().await;
    let (project, id) = ask(&fixture, PLANNER).await;
    let path = endpoint(&id);
    let db = rusqlite::Connection::open(
        fixture
            .service
            .storage
            .database()
            .path()
            .join("engine.sqlite"),
    )
    .unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_intent BEFORE INSERT ON planner_actions
                      BEGIN SELECT RAISE(ABORT, 'fixture intent failure'); END;",
    )
    .unwrap();
    assert_eq!(
        fixture
            .t3_request(PLANNER, &path, answer(&project, "ship"))
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(audit(&fixture).await.is_empty());
    assert_eq!(
        fixture.service.decisions(&project, true).await.unwrap()[0].id,
        id
    );

    db.execute_batch(
        "DROP TRIGGER fail_intent;
                      CREATE TRIGGER fail_outcome BEFORE UPDATE ON planner_actions
                      BEGIN SELECT RAISE(ABORT, 'fixture outcome failure'); END;",
    )
    .unwrap();
    let body = json!({"project":project,"answer":{"answer":"After checks"},"reason":"Operator asked to wait for checks"});
    let failed = fixture.t3_request(PLANNER, &path, body.clone()).await;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        json_body(failed).await["error"]
            .as_str()
            .unwrap()
            .contains("audit outcome could not be recorded")
    );
    assert_eq!(
        fixture.t3_request(PLANNER, &path, body).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        fixture.service.decisions(&project, false).await.unwrap()[0]
            .answer
            .as_ref()
            .unwrap()
            .input
            .answer
            .as_deref(),
        Some("After checks")
    );
    let records = audit(&fixture).await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["outcome"], "pending");
    assert!(!fixture.has_pending_tell().await);
}

#[tokio::test]
async fn instructed_low_usage_permission_requires_the_exact_gate_option() {
    let fixture = DecisionNoticeFixture::open().await;
    fixture.enroll(PLANNER).await;
    fixture.enroll(ASKING).await;
    let project = fixture.project_id(PLANNER).await;
    fixture.service.state.lock().await.settings.dispatch = Some(DispatchSettings {
        usage: nucleus_core::profiles::UsageLevel::Low,
        ..DispatchSettings::default()
    });
    let id = "gated-task";
    fixture
        .t3_post(
            ASKING,
            "/v1/planning/tasks",
            json!({
                "id":id,"reference":id,"brief":"---\nqueue:\n  complexity: high\n---\nGated work."
            }),
        )
        .await;
    let row = fixture.service.task(id).await.unwrap();
    let path = endpoint(&format!("usage-permission-{id}"));
    assert_eq!(fixture.t3_request(PLANNER, &path, json!({
        "project":project,"answer":{"answer":"Approve at Low usage"},"reason":"Operator approved"
    })).await.status(), StatusCode::BAD_REQUEST);
    fixture
        .t3_post(PLANNER, &path, answer(&project, USAGE_APPROVE))
        .await;
    let records = audit(&fixture).await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["change"]["task"]["kind"], "usage_permission");
    let mut state = fixture.service.state.lock().await;
    assert!(
        fixture
            .service
            .usage_permission_wait(&mut state, &row)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn review_entry_answer_needs_current_forge_proof_and_the_open_question() {
    let fixture = DecisionNoticeFixture::open().await;
    fixture.enroll(PLANNER).await;
    let project = fixture.project_id(PLANNER).await;
    let (row, forge) = open_external_merge_decision(&fixture).await;
    let path = endpoint("task-review-entry-task-1");
    let body = answer(&project, ACCEPT);
    let service = &fixture.service;
    let newer = service
        .command(
            &row.task.identity().id,
            &Authority::Operator {
                actor: "operator".into(),
            },
            Command::Hold("Check provenance".into()),
        )
        .await
        .unwrap();
    assert_ne!(newer.version, row.version);
    assert_eq!(
        fixture
            .t3_request(PLANNER, &path, body.clone())
            .await
            .status(),
        StatusCode::CONFLICT
    );

    let current = service
        .command(
            &row.task.identity().id,
            &Authority::Operator {
                actor: "operator".into(),
            },
            Command::Release,
        )
        .await
        .unwrap();
    service.operator_decision(&current).await.unwrap();
    let path = endpoint(&format!("task-review-entry-task-{}", current.version));
    fixture.t3_post(PLANNER, &path, body).await;
    let mut wrong_pr = current.task.pull_request().unwrap().clone();
    wrong_pr.head = "b".repeat(40).parse().unwrap();
    service
        .observe_commands(
            &current,
            &Observed::Known(Forge::Merged {
                commit: wrong_pr.head.clone(),
                pr: wrong_pr,
            }),
        )
        .await
        .unwrap();
    service.operator_decision(&current).await.unwrap();
    assert_eq!(
        service.task(&row.task.identity().id).await.unwrap(),
        current
    );
    service.observe_commands(&current, &forge).await.unwrap();
    service.operator_decision(&current).await.unwrap();
    let accepted = service.task(&row.task.identity().id).await.unwrap();
    let Some(Verdict::Accepted { head, acceptance }) = accepted.task.verdict() else {
        panic!("the confirmed merge should be accepted");
    };
    assert_eq!(Some(head), current.task.operator_question());
    assert_eq!(acceptance.reason, "Proceed as requested.");
    assert_eq!(
        acceptance.authority,
        Authority::Operator {
            actor: "planner alpha-planner on the operator's instruction".into(),
        }
    );
    assert_eq!(
        audit(&fixture).await[0]["change"]["task"]["taskVersion"],
        current.version
    );
}

async fn open_unresolved_merge(
    fixture: &DecisionNoticeFixture,
    receipt: bool,
) -> (TaskRow, MergeBinding) {
    let service = &fixture.service;
    let head: nucleus_core::Head = "a".repeat(40).parse().unwrap();
    let task = nucleus_core::Task::new(
        nucleus_core::Identity {
            id: "merging-task".into(),
            reference: "merging-task".into(),
            repository: crate::tests::REPOSITORY.into(),
            base: "main".into(),
            entry: nucleus_core::Entry::ReviewEntry,
            origin_thread: Some(ASKING.into()),
        },
        "Finish the fixture merge".into(),
        Some(nucleus_core::PullRequest {
            url: format!("https://github.com/{}/pull/1", crate::tests::REPOSITORY),
            head: head.clone(),
        }),
    );
    let mut snapshot = serde_json::to_value(&task).unwrap();
    snapshot["phase"] = json!(Phase::Merging);
    snapshot["verdict"] = json!(Verdict::Reviewed {
        head: head.clone(),
        decision: nucleus_core::Review::Approve,
        summary: "Fixture approval".into(),
        no_code_defect: false,
    });
    let mut task: nucleus_core::Task = serde_json::from_value(snapshot).unwrap();
    assert!(if receipt {
        task.ask_operator_about_merge_receipt(&head)
    } else {
        task.ask_operator_to_merge(&head)
    });
    let binding = MergeBinding {
        pull_url: task.pull_request().unwrap().url.clone(),
        head,
        base: "b".repeat(40).parse().unwrap(),
    };
    {
        let mut state = service.state.lock().await;
        state
            .store
            .create_with_facts(
                &task,
                &crate::event("admitted"),
                TaskAdmissionFacts::default(),
            )
            .unwrap();
        for at in [1, 60_001, 120_001] {
            let nucleus_store::MergeClaim::Claimed(attempt) = state
                .store
                .claim_merge_attempt("merging-task", binding.clone(), at)
                .unwrap()
            else {
                panic!("fixture attempt should be admitted");
            };
            if receipt {
                state
                    .store
                    .answer_merge_attempt(
                        "merging-task",
                        &attempt,
                        MergeAnswer::Merged {
                            commit: "c".repeat(40).parse().unwrap(),
                        },
                        at,
                    )
                    .unwrap();
                break;
            }
        }
    }
    let row = service.task("merging-task").await.unwrap();
    service.operator_decision(&row).await.unwrap();
    (row, binding)
}

#[tokio::test]
async fn instructed_retry_and_decline_keep_unresolved_merge_custody() {
    for (option, receipt) in [(ACCEPT, false), (DECLINE, true)] {
        let fixture = DecisionNoticeFixture::open().await;
        fixture.enroll(PLANNER).await;
        let project = fixture.project_id(PLANNER).await;
        let (row, binding) = open_unresolved_merge(&fixture, receipt).await;
        let service = &fixture.service;
        let path = endpoint("task-merging-task-1");
        fixture
            .t3_post(PLANNER, &path, answer(&project, option))
            .await;
        let pr = row.task.pull_request().unwrap();
        service
            .observe_commands(&row, &Observed::Known(Forge::Closed(pr.clone())))
            .await
            .unwrap();
        service.operator_decision(&row).await.unwrap();
        assert_eq!(service.task("merging-task").await.unwrap(), row);

        service
            .observe_commands(
                &row,
                &Observed::Known(Forge::Open {
                    pr: pr.clone(),
                    checks: CheckState::Ready,
                }),
            )
            .await
            .unwrap();
        service.operator_decision(&row).await.unwrap();
        let resolved = service.task("merging-task").await.unwrap();
        let attempts = service
            .state
            .lock()
            .await
            .store
            .merge_attempts("merging-task", &binding.pull_url, &binding.head)
            .unwrap();
        if option == ACCEPT {
            assert!(resolved.task.question().is_none());
            assert!(attempts.is_none());
        } else {
            assert_eq!(resolved.task.operator_decline_planner(), Some(PLANNER));
            assert_eq!(
                resolved.task.operator_decline(),
                Some(nucleus_core::OperatorDecline::NoticePending)
            );
            assert_eq!(attempts.unwrap().binding, binding);
            service.notify_question(&resolved).await.unwrap();
            let sends = fixture.sends.lock().unwrap();
            assert!(sends.iter().any(|send| send["threadId"] == ASKING
                && send["text"].as_str().unwrap().contains(
                    "Planner alpha-planner, acting on the operator's instruction, chose not to resend"
                )));
        }
        assert_eq!(
            fixture
                .t3_request(PLANNER, &path, answer(&project, option))
                .await
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(audit(&fixture).await.len(), 1);
    }
}
