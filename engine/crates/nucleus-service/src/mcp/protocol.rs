//! MCP JSON-RPC 2.0 protocol framing and method dispatch.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{McpActor, Service};

use super::{catalog, tools};

/// Default MCP protocol version advertised by Nucleus (Streamable HTTP era).
pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const SERVER_INSTRUCTIONS: &str = "\
Nucleus manages software engineering projects, planning lanes, leads, papercuts, decisions, and autonomous coding tasks.\n\
Start with `projects_list` to discover active project keys and registered repositories.\n\
Use `plan_get`, `items_list`, `decisions_list`, `tasks_list`, and `attention_list` to inspect state without local filesystem access.\n\
Task briefs use YAML frontmatter with `queue.complexity` (`very_low`, `low`, `medium`, `high`, `very_high`), optional `queue.weight` (`light`, `normal`, `heavy`), optional `queue.lanes`, and optional `queue.dependsOn`.\n\
Version-fenced mutations (`plan_set`, `lane_put`, `task_promote`, `task_demote`, `task_recheck`, `task_complete`, `task_set_dependencies`, `task_set_prerequisite_wait`) require the current version from the corresponding read tool.";

/// Standard JSON-RPC 2.0 error codes.
pub(crate) const PARSE_ERROR: i64 = -32700;
pub(crate) const INVALID_REQUEST: i64 = -32600;
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
pub(crate) const INVALID_PARAMS: i64 = -32602;

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// JSON-RPC 2.0 response envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    #[must_use]
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    #[must_use]
    pub fn err(id: Value, code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

/// MCP `tools/call` result envelope containing both text content and structured JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallResult {
    pub content: Vec<ContentBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    pub is_error: bool,
}

/// MCP content block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContentBlock {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub text: String,
}

impl ToolCallResult {
    /// Build a successful tool result carrying both serialized JSON text and structured output.
    #[must_use]
    pub fn ok(value: Value) -> Self {
        let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".into());
        let structured_content = value.is_object().then_some(value);
        Self {
            content: vec![ContentBlock { kind: "text", text }],
            structured_content,
            is_error: false,
        }
    }

    /// Build an error tool result surfaced to the model with `isError: true`.
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![ContentBlock {
                kind: "text",
                text: message.into(),
            }],
            structured_content: None,
            is_error: true,
        }
    }
}

#[derive(Deserialize)]
struct RawRequest {
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitializeParams {
    protocol_version: Option<String>,
}

#[derive(Deserialize)]
struct ToolCallParams {
    name: String,
    #[serde(default)]
    arguments: Option<Value>,
}

/// Handle one decoded JSON-RPC 2.0 message for an authenticated MCP client.
///
/// Returns `None` for JSON-RPC notifications (messages without an `id`), which do not
/// expect a response body.
pub async fn handle_message(
    service: &Service,
    actor: &McpActor,
    raw: Value,
) -> Option<JsonRpcResponse> {
    if !raw.is_object() {
        return Some(JsonRpcResponse::err(
            Value::Null,
            INVALID_REQUEST,
            "JSON-RPC request must be an object",
            None,
        ));
    }
    let has_id = raw.get("id").is_some();
    let request: RawRequest = match serde_json::from_value(raw) {
        Ok(request) => request,
        Err(error) => {
            return Some(JsonRpcResponse::err(
                Value::Null,
                INVALID_REQUEST,
                format!("invalid JSON-RPC request: {error}"),
                None,
            ));
        }
    };
    let id = request.id.clone().unwrap_or(Value::Null);
    if request.jsonrpc.as_deref() != Some("2.0") {
        return Some(JsonRpcResponse::err(
            id,
            INVALID_REQUEST,
            "jsonrpc must be \"2.0\"",
            None,
        ));
    }
    let Some(method) = request.method.filter(|method| !method.is_empty()) else {
        return Some(JsonRpcResponse::err(
            id,
            INVALID_REQUEST,
            "method must be a non-empty string",
            None,
        ));
    };

    if !has_id {
        // JSON-RPC notifications (e.g. `notifications/initialized`, `notifications/cancelled`)
        // never return a response object.
        return None;
    }

    match method.as_str() {
        "initialize" => Some(handle_initialize(id, request.params)),
        "ping" | "notifications/initialized" => Some(JsonRpcResponse::ok(id, json!({}))),
        "tools/list" => Some(JsonRpcResponse::ok(
            id,
            json!({ "tools": catalog::definitions() }),
        )),
        "tools/call" => Some(handle_tool_call(service, actor, id, request.params).await),
        other => Some(JsonRpcResponse::err(
            id,
            METHOD_NOT_FOUND,
            format!("method not found: {other}"),
            None,
        )),
    }
}

fn handle_initialize(id: Value, params: Option<Value>) -> JsonRpcResponse {
    let parsed: InitializeParams = match params {
        Some(value) if !value.is_null() => match serde_json::from_value(value) {
            Ok(parsed) => parsed,
            Err(error) => {
                return JsonRpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    format!("invalid initialize params: {error}"),
                    None,
                );
            }
        },
        _ => InitializeParams::default(),
    };
    let negotiated = parsed
        .protocol_version
        .as_deref()
        .filter(|version| SUPPORTED_PROTOCOL_VERSIONS.contains(version))
        .unwrap_or(MCP_PROTOCOL_VERSION);

    JsonRpcResponse::ok(
        id,
        json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": {
                    "listChanged": false
                }
            },
            "serverInfo": {
                "name": "nucleus",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": SERVER_INSTRUCTIONS
        }),
    )
}

async fn handle_tool_call(
    service: &Service,
    actor: &McpActor,
    id: Value,
    params: Option<Value>,
) -> JsonRpcResponse {
    let Some(params) = params else {
        return JsonRpcResponse::err(id, INVALID_PARAMS, "tools/call requires params", None);
    };
    let call: ToolCallParams = match serde_json::from_value(params) {
        Ok(call) => call,
        Err(error) => {
            return JsonRpcResponse::err(
                id,
                INVALID_PARAMS,
                format!("invalid tools/call params: {error}"),
                None,
            );
        }
    };
    if let Some(message) = catalog::retired_milestone_tool(&call.name) {
        return JsonRpcResponse::err(id, INVALID_PARAMS, message, None);
    }
    if !catalog::is_known_tool(&call.name) {
        return JsonRpcResponse::err(
            id,
            INVALID_PARAMS,
            format!("unknown tool: {}", call.name),
            None,
        );
    }
    let arguments = match call.arguments {
        Some(Value::Object(map)) => Value::Object(map),
        Some(Value::Null) | None => json!({}),
        Some(_) => {
            return JsonRpcResponse::err(
                id,
                INVALID_PARAMS,
                "tool arguments must be a JSON object",
                None,
            );
        }
    };
    let result = tools::dispatch(service, actor, &call.name, arguments).await;
    match serde_json::to_value(result) {
        Ok(value) => JsonRpcResponse::ok(id, value),
        Err(error) => JsonRpcResponse::err(
            id,
            -32603,
            format!("failed to serialize tool result: {error}"),
            None,
        ),
    }
}
