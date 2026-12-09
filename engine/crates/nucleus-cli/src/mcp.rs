use std::{env, io, net::SocketAddr, time::Duration};

use clap::Args as ClapArgs;
use reqwest::{Client, StatusCode, header};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter, Stdout};

use super::{Result, loopback};

const DEFAULT_TOKEN_ENV: &str = "NUCLEUS_MCP_TOKEN";
const PARSE_ERROR: i64 = -32700;
const INTERNAL_ERROR: i64 = -32603;
const AUTHENTICATION_FAILED: i64 = -32001;
const OUTCOME_UNKNOWN: i64 = -32002;
const REQUEST_TIMEOUT: Duration = Duration::from_mins(5);

#[derive(ClapArgs)]
pub(super) struct Args {
    /// Bearer token for authenticating with the Nucleus MCP endpoint.
    #[arg(long, conflicts_with = "token_env")]
    token: Option<String>,
    /// Environment variable containing the MCP bearer token [default: `NUCLEUS_MCP_TOKEN`].
    #[arg(long, conflicts_with = "token")]
    token_env: Option<String>,
}

/// Bridge newline-delimited MCP JSON-RPC 2.0 on stdio to the service `/mcp` endpoint.
///
/// Diagnostics are never written to stdout; stdout carries only JSON-RPC frames.
pub(super) async fn run(endpoint: SocketAddr, args: Args) -> Result<()> {
    loopback(endpoint)?;
    let token = resolve_token(&args)?;
    let mut authorization = header::HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| "invalid MCP token format")?;
    authorization.set_sensitive(true);

    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(REQUEST_TIMEOUT)
        .build()?;
    let url = format!("http://{endpoint}/mcp");

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = BufWriter::new(tokio::io::stdout());
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(error) => {
                let response = jsonrpc_error(
                    &Value::Null,
                    PARSE_ERROR,
                    format!("parse error: {error}"),
                    None,
                );
                write_json_line(&mut stdout, &response).await?;
                continue;
            }
        };
        forward_message(&client, &url, &authorization, &token, &message, &mut stdout).await?;
    }
    stdout.flush().await?;
    Ok(())
}

async fn forward_message(
    client: &Client,
    url: &str,
    authorization: &header::HeaderValue,
    token: &str,
    message: &Value,
    stdout: &mut BufWriter<Stdout>,
) -> Result<()> {
    let error_target = ErrorTarget::from_message(message);
    let response = match client
        .post(url)
        .header(header::AUTHORIZATION, authorization.clone())
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .json(message)
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            let detail = redact_token(&error.to_string(), token);
            eprintln!("nucleus mcp: request to {url} failed: {detail}");
            if let Some(target) = error_target {
                let rpc_error = if error.is_connect() {
                    target.jsonrpc_error(
                        INTERNAL_ERROR,
                        "Could not connect to Nucleus MCP service; the request was not sent",
                        Some(json!({ "outcome": "not_sent", "retryable": true, "cause": detail })),
                    )
                } else {
                    target.unknown_outcome_error(
                        None,
                        format!("Outcome unknown: the Nucleus MCP request may have completed before the connection timed out or closed: {detail}. Read current state (such as plan_get, items_list, tasks_list, or task_next) before retrying any write."),
                    )
                };
                write_json_line(stdout, &rpc_error).await?;
            }
            return Ok(());
        }
    };

    forward_http_response(url, token, response, error_target.as_ref(), stdout).await
}

async fn forward_http_response(
    url: &str,
    token: &str,
    response: reqwest::Response,
    error_target: Option<&ErrorTarget>,
    stdout: &mut BufWriter<Stdout>,
) -> Result<()> {
    let status = response.status();
    let body = match response.bytes().await {
        Ok(body) => body,
        Err(error) => {
            let detail = redact_token(&error.to_string(), token);
            eprintln!("nucleus mcp: response body from {url} (HTTP {status}) failed: {detail}");
            if status == StatusCode::UNAUTHORIZED {
                if let Some(target) = error_target {
                    write_json_line(
                        stdout,
                        &target.jsonrpc_error(
                            AUTHENTICATION_FAILED,
                            "MCP authentication failed: invalid or revoked token",
                            Some(json!({"httpStatus": status.as_u16(), "cause": detail})),
                        ),
                    )
                    .await?;
                }
                return Err("MCP authentication failed: invalid or revoked token".into());
            }
            if let Some(target) = error_target {
                let rpc_error = target.unknown_outcome_error(
                    Some(status),
                    format!(
                        "Outcome unknown: the Nucleus MCP response body was lost (HTTP {status}): {detail}. The operation may have committed; read current state (such as plan_get, items_list, tasks_list, or task_next) before retrying any write."
                    ),
                );
                write_json_line(stdout, &rpc_error).await?;
            }
            return Ok(());
        }
    };
    if status == StatusCode::UNAUTHORIZED {
        if let Some(target) = error_target {
            let cause = redact_token(&String::from_utf8_lossy(&body), token);
            write_json_line(
                stdout,
                &target.jsonrpc_error(
                    AUTHENTICATION_FAILED,
                    "MCP authentication failed: invalid or revoked token",
                    Some(json!({"httpStatus": status.as_u16(), "cause": cause})),
                ),
            )
            .await?;
        }
        return Err("MCP authentication failed: invalid or revoked token".into());
    }
    if body.is_empty() {
        if let Some(target) = error_target {
            write_empty_response_error(status, target, stdout).await?;
        } else if !status.is_success() {
            eprintln!("nucleus mcp: endpoint returned HTTP {status} with empty body");
        }
        return Ok(());
    }

    let parsed = serde_json::from_slice::<Value>(&body);
    if let Ok(payload) = &parsed
        && is_jsonrpc_response(payload)
    {
        if !status.is_success() {
            eprintln!("nucleus mcp: JSON-RPC response returned HTTP {status}");
        }
        write_json_line(stdout, payload).await?;
        return Ok(());
    }
    let cause = match &parsed {
        Ok(payload) => redact_token(&payload.to_string(), token),
        Err(_) => redact_token(&String::from_utf8_lossy(&body), token),
    };
    eprintln!("nucleus mcp: endpoint returned HTTP {status}: {cause}");
    if let Some(target) = error_target {
        let uncertain = status.is_success() || is_uncertain_http_status(status);
        let error = target.jsonrpc_error(
            if uncertain { OUTCOME_UNKNOWN } else { INTERNAL_ERROR },
            if uncertain {
                "Outcome unknown: the MCP endpoint returned an invalid or unsuccessful response; read current state before retrying a write"
            } else {
                "MCP endpoint rejected the request"
            },
            Some(json!({
                "httpStatus": status.as_u16(),
                "cause": cause,
                "outcome": if uncertain { "unknown" } else { "rejected" },
                "retryable": false,
            })),
        );
        write_json_line(stdout, &error).await?;
    }
    Ok(())
}

fn is_jsonrpc_response(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            map.get("jsonrpc") == Some(&json!("2.0"))
                && map.contains_key("id")
                && (map.contains_key("result") ^ map.contains_key("error"))
        }
        Value::Array(items) => !items.is_empty() && items.iter().all(is_jsonrpc_response),
        _ => false,
    }
}

async fn write_empty_response_error(
    status: StatusCode,
    target: &ErrorTarget,
    stdout: &mut BufWriter<Stdout>,
) -> Result<()> {
    eprintln!("nucleus mcp: endpoint returned HTTP {status} with empty body");
    let rpc_error = if status.is_success() || is_uncertain_http_status(status) {
        target.unknown_outcome_error(
            Some(status),
            format!(
                "Outcome unknown: the Nucleus MCP endpoint returned HTTP {status} without a response body. Read current state (such as plan_get, items_list, tasks_list, or task_next) before retrying any write."
            ),
        )
    } else {
        target.jsonrpc_error(
            INTERNAL_ERROR,
            format!("Nucleus MCP endpoint returned HTTP {status}"),
            Some(json!({"httpStatus": status.as_u16(), "cause": "empty response body"})),
        )
    };
    write_json_line(stdout, &rpc_error).await?;
    Ok(())
}

fn is_uncertain_http_status(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::REQUEST_TIMEOUT
}

enum ErrorTarget {
    Single(Value),
    Batch(Vec<Value>),
}

impl ErrorTarget {
    fn from_message(message: &Value) -> Option<Self> {
        match message {
            Value::Object(map) => map.get("id").cloned().map(Self::Single),
            Value::Array(items) => {
                let ids: Vec<Value> = items
                    .iter()
                    .filter_map(|item| item.as_object()?.get("id").cloned())
                    .collect();
                (!ids.is_empty()).then_some(Self::Batch(ids))
            }
            _ => None,
        }
    }

    fn jsonrpc_error(&self, code: i64, message: impl AsRef<str>, data: Option<Value>) -> Value {
        let message = message.as_ref();
        match self {
            Self::Single(id) => jsonrpc_error(id, code, message, data),
            Self::Batch(ids) => Value::Array(
                ids.iter()
                    .map(|id| jsonrpc_error(id, code, message, data.clone()))
                    .collect(),
            ),
        }
    }

    fn unknown_outcome_error(&self, status: Option<StatusCode>, message: impl AsRef<str>) -> Value {
        let data = match status {
            Some(status) => json!({
                "outcome": "unknown",
                "httpStatus": status.as_u16(),
                "retryable": false,
            }),
            None => json!({
                "outcome": "unknown",
                "retryable": false,
            }),
        };
        self.jsonrpc_error(OUTCOME_UNKNOWN, message, Some(data))
    }
}

fn resolve_token(args: &Args) -> Result<String> {
    let token = if let Some(token) = &args.token {
        token.clone()
    } else if let Some(var) = &args.token_env {
        env::var(var).map_err(|_| format!("MCP token environment variable {var} is not set"))?
    } else {
        env::var(DEFAULT_TOKEN_ENV)
            .map_err(|_| format!("set {DEFAULT_TOKEN_ENV}, --token, or --token-env"))?
    };
    if token.trim().is_empty() {
        return Err("MCP token must not be empty".into());
    }
    Ok(token)
}

fn jsonrpc_error(id: &Value, code: i64, message: impl Into<String>, data: Option<Value>) -> Value {
    let mut error = serde_json::Map::from_iter([
        ("code".into(), json!(code)),
        ("message".into(), json!(message.into())),
    ]);
    if let Some(data) = data {
        error.insert("data".into(), data);
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": Value::Object(error),
    })
}

fn redact_token(text: &str, token: &str) -> String {
    text.replace(token, "[redacted]")
}

async fn write_json_line(stdout: &mut BufWriter<Stdout>, value: &Value) -> io::Result<()> {
    let mut encoded = serde_json::to_vec(value).map_err(io::Error::other)?;
    encoded.push(b'\n');
    stdout.write_all(&encoded).await?;
    stdout.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_jsonrpc_responses_are_forwarded() {
        assert!(is_jsonrpc_response(
            &json!({"jsonrpc":"2.0","id":1,"result":{}})
        ));
        assert!(is_jsonrpc_response(
            &json!([{"jsonrpc":"2.0","id":null,"error":{"code":-1,"message":"failed"}}])
        ));
        assert!(!is_jsonrpc_response(&json!({"message":"failure"})));
        assert!(!is_jsonrpc_response(
            &json!({"jsonrpc":"2.0","id":1,"result":{},"error":{}})
        ));
        assert!(!is_jsonrpc_response(&json!([])));
    }

    #[test]
    fn error_target_distinguishes_identified_requests_from_notifications() {
        let single_req = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
        assert!(matches!(
            ErrorTarget::from_message(&single_req),
            Some(ErrorTarget::Single(id)) if id == json!(1)
        ));

        let null_id_req = json!({ "jsonrpc": "2.0", "id": null, "method": "ping" });
        assert!(matches!(
            ErrorTarget::from_message(&null_id_req),
            Some(ErrorTarget::Single(Value::Null))
        ));

        let single_notif = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert!(ErrorTarget::from_message(&single_notif).is_none());

        let pure_notif_batch = json!([
            { "jsonrpc": "2.0", "method": "notifications/initialized" },
            { "jsonrpc": "2.0", "method": "notifications/cancelled" }
        ]);
        assert!(ErrorTarget::from_message(&pure_notif_batch).is_none());

        let mixed_batch = json!([
            { "jsonrpc": "2.0", "method": "notifications/initialized" },
            { "jsonrpc": "2.0", "id": 7, "method": "tools/call" },
            { "jsonrpc": "2.0", "id": "eight", "method": "ping" }
        ]);
        let target = ErrorTarget::from_message(&mixed_batch).expect("mixed batch target");
        let err = target.unknown_outcome_error(Some(StatusCode::ACCEPTED), "Outcome unknown");
        let items = err.as_array().expect("batch error array");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], 7);
        assert_eq!(items[0]["error"]["code"], OUTCOME_UNKNOWN);
        assert_eq!(items[0]["error"]["data"]["httpStatus"], 202);
        assert_eq!(items[1]["id"], "eight");
        assert_eq!(items[1]["error"]["code"], OUTCOME_UNKNOWN);
    }
}
