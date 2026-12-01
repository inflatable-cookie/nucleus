//! The controller API's planner routes for operator actions. The board keeps
//! its operator-only settings writes.

use axum::{
    Extension, Json, Router,
    extract::{State, rejection::JsonRejection},
    routing::{get, post},
};
use nucleus_store::PlannerAction;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Api, ApiError, ControllerScope, body};
use crate::{
    ServiceError,
    planner_action::{DispatchChanged, DispatchRequest},
};

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/v1/planner/actions", get(actions))
        .route("/v1/planner/settings/dispatch", post(set_dispatch))
        .route(
            "/v1/planner/board/revoke",
            get(board_revision).post(revoke_board),
        )
}

async fn actions(State(api): State<Api>) -> Result<Json<Vec<PlannerAction>>, ApiError> {
    Ok(Json(api.service.recent_planner_actions().await?))
}

async fn board_revision(State(api): State<Api>) -> Result<Json<Value>, ApiError> {
    let board = api.service.board.get().ok_or(ApiError::BoardUnavailable)?;
    Ok(Json(json!({"revision": board.revocation_revision()?})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BoardRevocationRequest {
    revision: String,
    reason: String,
}

async fn revoke_board(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    input: Result<Json<BoardRevocationRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let BoardRevocationRequest { revision, reason } = body(input)?;
    // Keep custody of the audit and revocation if the client disconnects.
    let revoked = tokio::spawn(async move {
        let service = &api.service;
        let board = service.board.get().ok_or(ApiError::BoardUnavailable)?;
        board
            .revoke_for_planner(service, &scope, &revision, &reason)
            .await
    })
    .await
    .map_err(|_| ApiError::BoardUnavailable)??;
    Ok(Json(json!({"revoked": revoked})))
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
