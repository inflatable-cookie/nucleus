use super::*;

const REFUSAL: &str = "the task's planner or the operator must release it";

fn held_brief(reason: &str) -> String {
    format!(
        "---\nqueue:\n  complexity: low\n  mergeHold: true\n  mergeHoldReason: {reason}\n---\nUse the synthetic repository."
    )
}

async fn submit_held(registry: &Registry, actor: &str, id: &str) {
    let brief = held_brief("Verify the release evidence");
    let body = json!({"id": id, "reference": id, "brief": brief});
    let response = caller_request(
        &registry.api,
        Method::POST,
        "/v1/planning/tasks",
        actor,
        body,
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
}

async fn command(registry: &Registry, actor: &str, id: &str, body: &Value) -> Response {
    let path = format!("/v1/tasks/{id}/commands");
    caller_request(&registry.api, Method::POST, &path, actor, body.clone()).await
}

async fn assert_refused(registry: &Registry, actor: &str, id: &str) {
    let before = registry.service.task(id).await.unwrap();
    for body in [
        json!("release"),
        json!({"amend": held_brief("Another condition")}),
    ] {
        let response = command(registry, actor, id, &body).await;
        assert!(!response.status().is_success(), "{actor}: {body}");
        let refusal = json_body(response).await;
        assert!(
            refusal["error"].as_str().unwrap().contains(REFUSAL),
            "{actor}: {refusal}"
        );
    }
    assert_eq!(registry.service.task(id).await.unwrap(), before);
    assert_eq!(release_preflight(registry, actor, id).await, "unavailable");
}

async fn release_preflight(registry: &Registry, actor: &str, id: &str) -> Value {
    let path = format!("/v1/tasks/{id}/next");
    let response = caller_request(&registry.api, Method::GET, &path, actor, Value::Null).await;
    let view = json_body(response).await;
    view["commands"]
        .as_array()
        .unwrap_or_else(|| panic!("{view}"))
        .iter()
        .find(|command| command["name"] == "release")
        .unwrap_or_else(|| panic!("{view}"))["preflight"]
        .clone()
}

async fn archive(registry: &Registry, thread: &str) {
    registry
        .notices
        .lock()
        .unwrap()
        .archived_threads
        .insert(thread.into());
    let archived = json!({
        "kind": "thread.updated", "sequence": 17,
        "thread": {"id": thread, "projectId": "alpha-native",
            "archivedAt": "2026-11-23T18:10:00Z"},
    });
    registry.service.host.fixture_shell_delta(&archived);
    registry
        .service
        .wake_from_host(nucleus_hosts::ThreadHint::fixture(&archived).expect("archive event"))
        .await;
}

#[tokio::test]
async fn a_claimed_planner_takes_over_an_archived_planners_merge_hold() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    submit_held(&registry, "alpha-planner", "held").await;
    registry.enroll("next-planner").await;
    claim(&registry, "next-planner").await;
    // Verified after the claimant, so recency alone would choose this thread.
    registry.enroll("later-planner").await;
    registry.enroll("beta-planner").await;

    // The routable origin remains the responsible planner despite the claim.
    assert_refused(&registry, "next-planner", "held").await;
    archive(&registry, "alpha-planner").await;
    for unrelated in ["later-planner", "beta-planner"] {
        assert_refused(&registry, unrelated, "held").await;
    }
    assert_eq!(
        release_preflight(&registry, "next-planner", "held").await,
        "ready"
    );

    let amend = json!({"amend": held_brief("Wait for the successor's check")});
    let response = command(&registry, "next-planner", "held", &amend).await;
    assert_eq!(response.status(), StatusCode::OK);
    let task = registry.service.task("held").await.unwrap().task;
    let hold = task.merge_hold().unwrap();
    assert_eq!(hold.reason, "Wait for the successor's check");
    assert_eq!(hold.actor.as_deref(), Some("next-planner"));

    let response = command(&registry, "next-planner", "held", &json!("release")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let task = registry.service.task("held").await.unwrap().task;
    assert_eq!(task.merge_hold(), None);
}

#[tokio::test]
async fn an_absent_or_unavailable_claim_gives_no_successor_authority() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    submit_held(&registry, "alpha-planner", "held").await;
    registry.enroll("next-planner").await;
    registry.enroll("later-planner").await;
    archive(&registry, "alpha-planner").await;
    // Unclaimed, so even the planner which would receive the task's mail is refused.
    for unclaimed in ["next-planner", "later-planner"] {
        assert_refused(&registry, unclaimed, "held").await;
    }

    claim(&registry, "next-planner").await;
    archive(&registry, "next-planner").await;
    assert_refused(&registry, "later-planner", "held").await;

    claim(&registry, "later-planner").await;
    let response = command(&registry, "later-planner", "held", &json!("release")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let task = registry.service.task("held").await.unwrap().task;
    assert_eq!(task.merge_hold(), None);
}

#[tokio::test]
async fn the_placing_planner_releases_its_own_hold_and_an_operator_hold_stays() {
    let registry = registry().await;
    registry.enroll("alpha-planner").await;
    submit_held(&registry, "alpha-planner", "own").await;
    let response = command(&registry, "alpha-planner", "own", &json!("release")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let task = registry.service.task("own").await.unwrap().task;
    assert_eq!(task.merge_hold(), None);

    registry
        .service
        .admit_to(
            Some(ALPHA_REPO),
            "operator-held".into(),
            "operator-held".into(),
            held_brief("Operator check"),
            &Authority::Operator {
                actor: "fixture-operator".into(),
            },
        )
        .await
        .unwrap();
    claim(&registry, "alpha-planner").await;
    assert_refused(&registry, "alpha-planner", "operator-held").await;
}
