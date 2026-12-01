//! The controller API's planner routes for operator actions. The board keeps
//! its operator-only settings writes.

use axum::{
    Extension, Json, Router,
    extract::{State, rejection::JsonRejection},
    routing::{get, post},
};
use nucleus_store::PlannerAction;

use super::{Api, ApiError, ControllerScope, body};
use crate::{
    ServiceError,
    planner_action::{DispatchChanged, DispatchRequest},
};

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/v1/planner/actions", get(actions))
        .route("/v1/planner/settings/dispatch", post(set_dispatch))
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
