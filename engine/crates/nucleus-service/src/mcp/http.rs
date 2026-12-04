//! Loopback Streamable HTTP `/mcp` endpoint for external MCP clients.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header::ALLOW},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::Value;

use crate::{
    authenticate_mcp_token,
    web::{Api, BRIEF_BODY_LIMIT, planning::PLANNING_BODY_LIMIT},
};

use super::protocol::{INVALID_REQUEST, JsonRpcResponse, PARSE_ERROR, handle_message};

const MCP_BODY_LIMIT: usize = if BRIEF_BODY_LIMIT > PLANNING_BODY_LIMIT {
    BRIEF_BODY_LIMIT
} else {
    PLANNING_BODY_LIMIT
};

pub(crate) fn routes() -> Router<Api> {
    Router::new().route(
        "/mcp",
        post(handle_post)
            .get(handle_get)
            .delete(handle_delete)
            .layer(DefaultBodyLimit::max(MCP_BODY_LIMIT)),
    )
}

async fn handle_post(State(api): State<Api>, headers: HeaderMap, body: Bytes) -> Response {
    let actor = match authenticate_mcp_token(&api.service, &headers).await {
        Ok(actor) => actor,
        Err(status) => return status.into_response(),
    };

    let payload: Value = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(JsonRpcResponse::err(
                    Value::Null,
                    PARSE_ERROR,
                    format!("parse error: {error}"),
                    None,
                )),
            )
                .into_response();
        }
    };

    if let Value::Array(items) = payload {
        if items.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(JsonRpcResponse::err(
                    Value::Null,
                    INVALID_REQUEST,
                    "JSON-RPC batch must not be empty",
                    None,
                )),
            )
                .into_response();
        }
        let mut responses = Vec::with_capacity(items.len());
        for item in items {
            if let Some(response) = handle_message(&api.service, &actor, item).await {
                responses.push(response);
            }
        }
        if responses.is_empty() {
            return StatusCode::ACCEPTED.into_response();
        }
        return (StatusCode::OK, Json(responses)).into_response();
    }

    match handle_message(&api.service, &actor, payload).await {
        Some(response) => (StatusCode::OK, Json(response)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn handle_get(State(api): State<Api>, headers: HeaderMap) -> Response {
    if let Err(status) = authenticate_mcp_token(&api.service, &headers).await {
        return status.into_response();
    }
    (StatusCode::METHOD_NOT_ALLOWED, [(ALLOW, "POST, DELETE")]).into_response()
}

async fn handle_delete(State(api): State<Api>, headers: HeaderMap) -> Response {
    if let Err(status) = authenticate_mcp_token(&api.service, &headers).await {
        return status.into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}
