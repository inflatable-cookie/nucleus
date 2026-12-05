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
        .timeout(Duration::from_mins(1))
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
                let response =
                    jsonrpc_error(&Value::Null, PARSE_ERROR, format!("parse error: {error}"));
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
    let error_id = request_id_for_error(message);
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
            if let Some(id) = error_id {
                write_json_line(
                    stdout,
                    &jsonrpc_error(&id, INTERNAL_ERROR, "Nucleus MCP service request failed"),
                )
                .await?;
            }
            return Ok(());
        }
    };

    let status = response.status();
    if status == StatusCode::ACCEPTED {
        return Ok(());
    }
    if status == StatusCode::UNAUTHORIZED {
        if let Some(id) = error_id {
            write_json_line(
                stdout,
                &jsonrpc_error(
                    &id,
                    AUTHENTICATION_FAILED,
                    "MCP authentication failed: invalid or revoked token",
                ),
            )
            .await?;
        }
        return Err("MCP authentication failed: invalid or revoked token".into());
    }

    let body = response.bytes().await?;
    if body.is_empty() {
        if !status.is_success() {
            eprintln!("nucleus mcp: endpoint returned HTTP {status} with empty body");
            if let Some(id) = error_id {
                write_json_line(
                    stdout,
                    &jsonrpc_error(
                        &id,
                        INTERNAL_ERROR,
                        format!("Nucleus MCP endpoint returned HTTP {status}"),
                    ),
                )
                .await?;
            }
        }
        return Ok(());
    }

    match serde_json::from_slice::<Value>(&body) {
        Ok(payload) => write_json_line(stdout, &payload).await?,
        Err(error) => {
            eprintln!("nucleus mcp: invalid JSON response from endpoint (HTTP {status}): {error}");
            if let Some(id) = error_id {
                write_json_line(
                    stdout,
                    &jsonrpc_error(
                        &id,
                        INTERNAL_ERROR,
                        format!("invalid MCP server response (HTTP {status})"),
                    ),
                )
                .await?;
            }
        }
    }
    Ok(())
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

fn request_id_for_error(message: &Value) -> Option<Value> {
    match message {
        Value::Object(map) => map.get("id").cloned(),
        Value::Array(items) if !items.is_empty() => Some(Value::Null),
        _ => None,
    }
}

fn jsonrpc_error(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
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
