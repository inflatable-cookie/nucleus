use super::{Api, ApiError, settings::settings_body};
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
use serde_json::Value;

/// Identity of a successfully authenticated MCP client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpActor {
    pub id: String,
    pub name: String,
}

impl McpActor {
    /// Canonical actor identifier recorded in task origins and audit records.
    #[must_use]
    pub fn actor_id(&self) -> String {
        format!("mcp-client:{}:{}", self.id, self.name)
    }

    /// Planner-level authority carrying this MCP actor's identity.
    #[must_use]
    pub fn authority(&self) -> Authority {
        Authority::Planner {
            actor: self.actor_id(),
        }
    }
}

/// Whether an actor identifier belongs to an authenticated MCP client token.
#[must_use]
pub(crate) fn is_mcp_actor(actor: &str) -> bool {
    actor.starts_with("mcp-client:")
}

/// Human-readable label for an MCP actor identifier (`mcp-client:<id>:<name>`).
#[must_use]
pub(crate) fn mcp_actor_label(actor: &str) -> Option<String> {
    let rest = actor.strip_prefix("mcp-client:")?;
    let (_, name) = rest.split_once(':')?;
    let name = name.trim();
    (!name.is_empty()).then(|| format!("MCP: {name}"))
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

pub(super) fn routes(prefix: &str) -> Router<Api> {
    Router::new()
        .route(prefix, get(list).post(create))
        .route(&format!("{prefix}/{{id}}/revoke"), post(revoke))
}
fn operator(authority: &Authority) -> Result<(), ApiError> {
    if matches!(authority, Authority::Operator { .. }) {
        Ok(())
    } else {
        Err(ApiError::McpTokensOperator)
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
    input: Result<Json<Value>, JsonRejection>,
) -> Result<Json<CreatedMcpToken>, ApiError> {
    operator(&authority)?;
    let input: Create = settings_body(input)?;
    let state = api.service.state.lock().await;
    let token = state
        .store
        .create_mcp_token(&input.name, i64::try_from(now_ms()).unwrap_or(i64::MAX))
        .map_err(|error| match error {
            nucleus_store::StoreError::PlanningInput(_) => ApiError::from(
                nucleus_store::StorageError::InvalidSettings("name must not be empty".into()),
            ),
            nucleus_store::StoreError::McpTokenNameConflict => {
                ApiError::Conflict("an active MCP token already has this name")
            }
            other => ApiError::from(other),
        })?;
    drop(state);
    api.service.settings_changes.send_replace(());
    Ok(Json(token))
}

async fn revoke(
    State(api): State<Api>,
    Extension(authority): Extension<Authority>,
    Path(id): Path<String>,
) -> Result<Json<McpToken>, ApiError> {
    operator(&authority)?;
    let state = api.service.state.lock().await;
    let revoked = state
        .store
        .revoke_mcp_token(&id, i64::try_from(now_ms()).unwrap_or(i64::MAX))
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(nucleus_store::StoreError::PlanningMissing))?;
    drop(state);
    api.service.settings_changes.send_replace(());
    Ok(Json(revoked))
}
