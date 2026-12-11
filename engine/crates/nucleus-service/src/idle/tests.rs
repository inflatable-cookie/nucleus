use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use nucleus_core::{
    Action, Authority, Command, Host, Observed, Report, Review, RunState, WaitReason, Workspace,
};
use nucleus_forge::GitHub;
use nucleus_hosts::HostError;
use serde_json::Value;
use tokio::time::Instant;
use tower::ServiceExt as _;

use super::*;
use crate::{
    event,
    schedule::Priority,
    tests::{fixture, reserved_reviewer},
    web::{Controller, router},
};

const ID: &str = "idle-task";

async fn causes(service: &Service) -> Vec<(String, bool, bool)> {
    let state = service.state.lock().await;
    state
        .store
        .idle_segments(0)
        .unwrap()
        .into_iter()
        .map(|segment| {
            (
                segment.cause,
                segment.holds_slot,
                segment.until_ms.is_none(),
            )
        })
        .collect()
}

fn open(cause: &str, holds_slot: bool) -> (String, bool, bool) {
    (cause.into(), holds_slot, true)
}

#[tokio::test]
async fn time_between_a_report_and_the_next_turn_is_read_back_by_cause() {
    let (_home, service) = fixture(GitHub::new("fixture").unwrap());
    let service = std::sync::Arc::new(service);
    let head: nucleus_core::Head = "1".repeat(40).parse().unwrap();
    let (mut task, credential, mut observation) = reserved_reviewer(ID, &head);
    let instance = task.run().unwrap().launch().instance.clone();
    let row = {
        let mut state = service.state.lock().await;
        state
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        service.lookup(&state, ID).unwrap()
    };
    task.record_send(&instance, 2).unwrap();
    service.save(&row, task, &event("host_send")).await.unwrap();
    assert_eq!(causes(&service).await, [], "the role is at work");

    let report = Report::Review {
        head,
        decision: Review::Approve,
        summary: "Approved.".into(),
        finding_titles: Vec::new(),
        no_code_defect: false,
    };
    service
        .report(ID, &instance, credential.as_bytes(), report)
        .await
        .unwrap();
    assert_eq!(causes(&service).await, [open("turn_settling", true)]);

    let row = service.task(ID).await.unwrap();
    let uncertain = Err(ServiceError::ParentRetry {
        source: HostError::Uncertain,
        until: Instant::now(),
    });
    service
        .schedule_result(&row, &uncertain, Priority::Wake)
        .await
        .unwrap();
    assert_eq!(
        causes(&service).await.last(),
        Some(&open("parent_delivery", true))
    );

    // The turn settles and the run goes, so the task waits without a slot.
    let mut settled = row.task.clone();
    observation.host = Observed::Known(Host::Current {
        instance,
        state: RunState::Ended,
    });
    observation.workspace = Observed::Known(Workspace::Absent);
    settled.reconcile(&observation);
    assert!(settled.run().is_none());
    service
        .save(&row, settled, &event("phase_reconciled"))
        .await
        .unwrap();
    let row = service.task(ID).await.unwrap();
    service
        .schedule_result(
            &row,
            &Ok(Action::Wait(WaitReason::ChecksPending)),
            Priority::Wake,
        )
        .await
        .unwrap();
    assert_eq!(
        causes(&service).await.last(),
        Some(&open("checks_pending", false))
    );

    let report = read(&service, "/v1/idle?hours=1").await;
    assert_eq!(report["hours"], 1);
    assert_eq!(report["stretches"]["tasks"], 1);
    assert_eq!(report["stretches"]["count"], 1);
    let named: Vec<_> = report["causes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|cause| cause["cause"].as_str().unwrap())
        .collect();
    for cause in ["turn_settling", "parent_delivery", "checks_pending"] {
        assert!(named.contains(&cause), "{named:?}");
    }

    let mut cancelled = row.task.clone();
    cancelled
        .command(
            Command::Cancel,
            &Authority::Operator {
                actor: "fixture".into(),
            },
            &observation,
        )
        .unwrap();
    service
        .save(&row, cancelled, &event("command"))
        .await
        .unwrap();
    assert!(causes(&service).await.iter().all(|(.., open)| !open));
}

async fn read(service: &std::sync::Arc<Service>, path: &str) -> Value {
    let key = [3; 32];
    let api = router(
        std::sync::Arc::clone(service),
        [Controller {
            credential: key,
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let response = api
        .oneshot(
            Request::get(path)
                .header("host", "127.0.0.1:9")
                .header("authorization", format!("Bearer {}", hex::encode(key)))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_success());
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[test]
fn spreads_join_one_tasks_causes_into_a_stretch_and_clip_to_the_window() {
    let segment = |task: &str, cause: &str, since, until| IdleSegment {
        task_id: task.into(),
        cause: cause.into(),
        holds_slot: true,
        since_ms: since,
        until_ms: until,
    };
    let report = summarise(
        &[
            segment("a", "turn_settling", 0, Some(40_000)),
            segment("a", "capacity", 40_000, Some(100_000)),
            segment("b", "capacity", 90_000, None),
        ],
        1,
        10_000,
        200_000,
    );
    assert_eq!(
        report.stretches,
        Spread {
            count: 2,
            tasks: 2,
            total_seconds: 200,
            p50_seconds: 90,
            p90_seconds: 110,
            max_seconds: 110,
            open: 1,
        }
    );
    assert_eq!(report.causes[0].cause, "capacity");
    assert_eq!(report.causes[0].spread.total_seconds, 170);
}
