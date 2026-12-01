//! The controller API's planner routes for operator actions.

use axum::{
    Extension, Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    routing::{get, post},
};
use nucleus_store::{PlannerAction, planning::Decision};

use super::{Api, ApiError, ControllerScope, body};
use crate::{
    ServiceError,
    planner_action::{DispatchChanged, DispatchRequest, InboxAnswerRequest},
};

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/v1/planner/actions", get(actions))
        .route("/v1/planner/settings/dispatch", post(set_dispatch))
        .route("/v1/planner/decisions/{id}/answer", post(answer_inbox))
}

async fn answer_inbox(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    Path(id): Path<String>,
    input: Result<Json<InboxAnswerRequest>, JsonRejection>,
) -> Result<Json<Decision>, ApiError> {
    let request = body(input)?;
    let decision = tokio::spawn(async move {
        api.service
            .answer_inbox_for_planner(&scope, &id, request)
            .await
    })
    .await
    .map_err(|_| ServiceError::Input)??;
    Ok(Json(decision))
}

async fn actions(State(api): State<Api>) -> Result<Json<Vec<PlannerAction>>, ApiError> {
    Ok(Json(api.service.recent_planner_actions().await?))
}

async fn set_dispatch(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    input: Result<Json<DispatchRequest>, JsonRejection>,
) -> Result<Json<DispatchChanged>, ApiError> {
    let request = body(input)?;
    // Finish the change and its record even if the HTTP client disconnects.
    let changed =
        tokio::spawn(async move { api.service.set_dispatch_for_planner(&scope, request).await })
            .await
            .map_err(|_| ServiceError::Input)??;
    Ok(Json(changed))
}
