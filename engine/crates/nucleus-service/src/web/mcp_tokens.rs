use super::{Api, ApiError, body};
use crate::{Service, now_ms};
use axum::{
    Extension, Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    routing::{get, post},
};
use nucleus_core::Authority;
use nucleus_store::{CreatedMcpToken, McpToken};
use serde::Deserialize;

/// Identity of a successfully authenticated MCP client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpActor {
    pub id: String,
    pub name: String,
}

/// Verify an MCP bearer credential and record its use.
///
/// # Errors
/// Returns 401 for invalid credentials or 500 if the store fails.
pub async fn authenticate_mcp_token(
    service: &Service,
    headers: &HeaderMap,
) -> Result<McpActor, StatusCode> {
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| {
            v.len() == 69
                && v.starts_with("nmcp_")
                && v[5..]
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let state = service.state.lock().await;
    let token = state
        .store
        .authenticate_mcp_token(token, i64::try_from(now_ms()).unwrap_or(i64::MAX))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::UNAUTHORIZED)?;
    Ok(McpActor {
        id: token.id,
        name: token.name,
    })
}

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route("/v1/settings/mcp-tokens", get(list).post(create))
        .route("/v1/settings/mcp-tokens/{id}/revoke", post(revoke))
}
fn operator(authority: &Authority) -> Result<(), ApiError> {
    if matches!(authority, Authority::Operator { .. }) {
        Ok(())
    } else {
        Err(ApiError::Unauthorized)
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    name: String,
}
async fn list(
    State(api): State<Api>,
    Extension(authority): Extension<Authority>,
) -> Result<Json<Vec<McpToken>>, ApiError> {
    operator(&authority)?;
    Ok(Json(
        api.service.state.lock().await.store.list_mcp_tokens()?,
    ))
}
async fn create(
    State(api): State<Api>,
    Extension(authority): Extension<Authority>,
    input: Result<Json<Create>, JsonRejection>,
) -> Result<Json<CreatedMcpToken>, ApiError> {
    operator(&authority)?;
    let input = body(input)?;
    let state = api.service.state.lock().await;
    let token = state
        .store
        .create_mcp_token(&input.name, i64::try_from(now_ms()).unwrap_or(i64::MAX))
        .map_err(|error| match error {
            nucleus_store::StoreError::PlanningInput => ApiError::Invalid,
            nucleus_store::StoreError::McpTokenNameConflict => {
                ApiError::Conflict("an active MCP token already has this name")
            }
            other => ApiError::from(other),
        })?;
    Ok(Json(token))
}

async fn revoke(
    State(api): State<Api>,
    Extension(authority): Extension<Authority>,
    Path(id): Path<String>,
) -> Result<Json<McpToken>, ApiError> {
    operator(&authority)?;
    let state = api.service.state.lock().await;
    Ok(Json(
        state
            .store
            .revoke_mcp_token(&id, i64::try_from(now_ms()).unwrap_or(i64::MAX))
            .map_err(ApiError::from)?
            .ok_or_else(|| ApiError::from(nucleus_store::StoreError::PlanningMissing))?,
    ))
}
