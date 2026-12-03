//! Recorded actions available through the controller API's planner routes.

use axum::{
    Extension, Json, Router,
    extract::{Path, Request, State, rejection::JsonRejection},
    routing::{get, post},
};
use nucleus_core::Authority;
use nucleus_store::{
    PlannerAction, StoreError,
    planning::{Decision, ProjectRemoval},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Api, ApiError, ControllerScope, Summary, TaskPath, body, brief_json, summary_after};
use crate::{
    ServiceError,
    checkout_cleanup::{CleanupView, DispositionRequest},
    planner_action::{
        DispatchChanged, InboxAnswerRequest, MergeHoldAmendRequest, MergeHoldReleaseRequest,
        PauseChange, ProjectRemovalRequest, ProjectRemoved, ProjectsChanged, ProjectsRequest,
        SettingsChange, SettingsViewChanged,
    },
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MergeHoldChanged {
    #[serde(flatten)]
    summary: Summary,
    changed: bool,
}

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/v1/planner/actions", get(actions))
        .route("/v1/planner/settings/dispatch", post(set_dispatch))
        .route("/v1/planner/settings/hosts", post(set_hosts))
        .route("/v1/planner/settings/storage", post(set_storage))
        .route("/v1/planner/settings/projects", post(edit_projects))
        .route(
            "/v1/planner/settings/projects/{project}/removal",
            get(preview_project_removal).post(remove_project),
        )
        .route("/v1/planner/decisions/{id}/answer", post(answer_inbox))
        .route("/v1/planner/settings/profiles", post(set_profiles))
        .route("/v1/planner/settings/profiles/pauses", post(change_pause))
        .route(
            "/v1/planner/board/revoke",
            get(board_revision).post(revoke_board),
        )
        .route(
            "/v1/planner/tasks/{id}/merge-hold/release",
            post(release_merge_hold),
        )
        .route(
            "/v1/planner/tasks/{id}/merge-hold/amend",
            post(amend_merge_hold),
        )
}

pub(super) fn cleanup_routes() -> Router<Api> {
    Router::new()
        .route("/v1/planner/checkout-cleanup", get(checkout_cleanups))
        .route(
            "/v1/planner/tasks/{id}/checkout-cleanup",
            get(checkout_cleanup).post(dispose_checkout),
        )
}

async fn checkout_cleanups(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
) -> Result<Json<Vec<CleanupView>>, ApiError> {
    Ok(Json(api.service.planner_checkout_cleanups(&scope).await?))
}

async fn checkout_cleanup(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    Path(selector): Path<String>,
) -> Result<Json<CleanupView>, ApiError> {
    let id = api
        .service
        .resolve_cleanup_reference(&selector, &scope)
        .await?;
    Ok(Json(
        api.service.planner_checkout_cleanup(&scope, &id).await?,
    ))
}

async fn dispose_checkout(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    Path(selector): Path<String>,
    input: Result<Json<DispositionRequest>, JsonRejection>,
) -> Result<Json<CleanupView>, ApiError> {
    let id = api
        .service
        .resolve_cleanup_reference(&selector, &scope)
        .await?;
    Ok(Json(
        api.service
            .dispose_checkout(&scope, &id, body(input)?)
            .await?,
    ))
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
    input: Result<Json<SettingsChange>, JsonRejection>,
) -> Result<Json<DispatchChanged>, ApiError> {
    let request = body(input)?;
    // Finish the change and its record even if the HTTP client disconnects.
    let changed =
        tokio::spawn(async move { api.service.set_dispatch_for_planner(&scope, request).await })
            .await
            .map_err(|_| ServiceError::Input)??;
    Ok(Json(changed))
}

async fn set_hosts(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    input: Result<Json<SettingsChange>, JsonRejection>,
) -> Result<Json<SettingsViewChanged>, ApiError> {
    let request = body(input)?;
    // Finish the change and its record even if the HTTP client disconnects.
    let changed =
        tokio::spawn(async move { api.service.set_hosts_for_planner(&scope, request).await })
            .await
            .map_err(|_| ServiceError::Input)??;
    Ok(Json(changed))
}

async fn set_storage(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    input: Result<Json<SettingsChange>, JsonRejection>,
) -> Result<Json<SettingsViewChanged>, ApiError> {
    let request = body(input)?;
    // Finish the change and its record even if the HTTP client disconnects.
    let changed =
        tokio::spawn(async move { api.service.set_storage_for_planner(&scope, request).await })
            .await
            .map_err(|_| ServiceError::Input)??;
    Ok(Json(changed))
}

async fn set_profiles(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    input: Result<Json<SettingsChange>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let request = body(input)?;
    Ok(Json(
        tokio::spawn(async move { api.service.set_profiles_for_planner(&scope, request).await })
            .await
            .map_err(|_| ServiceError::Input)??,
    ))
}

async fn change_pause(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    input: Result<Json<PauseChange>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let request = body(input)?;
    Ok(Json(
        tokio::spawn(async move { api.service.change_pause_for_planner(&scope, request).await })
            .await
            .map_err(|_| ServiceError::Input)??,
    ))
}

async fn edit_projects(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    input: Result<Json<ProjectsRequest>, JsonRejection>,
) -> Result<Json<ProjectsChanged>, ApiError> {
    let request = body(input)?;
    // Keep publication and its audit together even if the client disconnects.
    let changed =
        tokio::spawn(async move { api.service.edit_projects_for_planner(&scope, request).await })
            .await
            .map_err(|_| ServiceError::Input)??;
    Ok(Json(changed))
}

async fn preview_project_removal(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    Path(project): Path<String>,
) -> Result<Json<ProjectRemoval>, ApiError> {
    let preview = api
        .service
        .preview_project_removal_for_planner(&scope, &project)
        .await
        .map_err(removal_api_error)?;
    Ok(Json(preview))
}

async fn remove_project(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    Path(project): Path<String>,
    input: Result<Json<ProjectRemovalRequest>, JsonRejection>,
) -> Result<Json<ProjectRemoved>, ApiError> {
    let request = body(input)?;
    // Keep removal, cleanup and audit custody together even if the client disconnects.
    let removed = tokio::spawn(async move {
        api.service
            .remove_project_for_planner(&scope, &project, request)
            .await
    })
    .await
    .map_err(|_| ServiceError::Input)?
    .map_err(removal_api_error)?;
    Ok(Json(removed))
}

fn removal_api_error(error: ServiceError) -> ApiError {
    match error {
        ServiceError::Store(StoreError::PlanningConflict) => ApiError::ProjectOpenTasks,
        ServiceError::Store(StoreError::Storage(error)) => error.into(),
        error => error.into(),
    }
}

async fn release_merge_hold(
    State(api): State<Api>,
    Extension(authority): Extension<Authority>,
    Extension(scope): Extension<ControllerScope>,
    TaskPath(id): TaskPath,
    input: Result<Json<MergeHoldReleaseRequest>, JsonRejection>,
) -> Result<Json<MergeHoldChanged>, ApiError> {
    let request = body(input)?;
    let service = api.service.clone();
    let task_scope = scope.clone();
    let mutation = tokio::spawn(async move {
        service
            .release_operator_merge_hold_for_planner(&id, &task_scope, request)
            .await
    })
    .await
    .map_err(|_| ServiceError::Input)??;
    let summary = summary_after(&api.service, &mutation.row, &scope, &authority).await?;
    Ok(Json(MergeHoldChanged {
        summary,
        changed: mutation.changed,
    }))
}

async fn amend_merge_hold(
    State(api): State<Api>,
    Extension(authority): Extension<Authority>,
    Extension(scope): Extension<ControllerScope>,
    TaskPath(id): TaskPath,
    request: Request,
) -> Result<Json<MergeHoldChanged>, ApiError> {
    let input: MergeHoldAmendRequest = brief_json(request, &api).await?;
    let service = api.service.clone();
    let task_scope = scope.clone();
    let mutation = tokio::spawn(async move {
        service
            .amend_operator_merge_hold_for_planner(&id, &task_scope, input)
            .await
    })
    .await
    .map_err(|_| ServiceError::Input)??;
    let summary = summary_after(&api.service, &mutation.row, &scope, &authority).await?;
    Ok(Json(MergeHoldChanged {
        summary,
        changed: mutation.changed,
    }))
}
