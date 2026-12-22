use std::{collections::BTreeMap, net::SocketAddr, process::Stdio, sync::Arc, time::Duration};

use nucleus_core::Authority;
use nucleus_forge::GitHub;
use nucleus_hosts::T3;
use nucleus_service::{Controller, Service, router};
use nucleus_store::{EngineSettings, ProjectSettings, Projects, RepositorySettings, SettingsFile};
use reqwest::{Client, header};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines},
    net::{TcpListener, TcpStream},
    process::{ChildStdin, ChildStdout, Command},
    task::JoinHandle,
    time::timeout,
};

const CONTROL_KEY: [u8; 32] = [0x42; 32];
const PROJECT_KEY: &str = "fixture";
const REPO_ORIGIN: &str = "example/mcp-fixture";

struct TestMcpServer {
    _home: tempfile::TempDir,
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for TestMcpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TestMcpServer {
    async fn start() -> Self {
        let home = tempfile::tempdir().expect("temp home");
        let root = home.path().canonicalize().expect("canonical home");
        let repo_path = root.join("repo");
        std::fs::create_dir_all(&repo_path).expect("repo dir");

        let settings = SettingsFile::open(&root).expect("settings");
        let engine = settings.read::<EngineSettings>().expect("engine settings");
        settings
            .configure(&engine, |current| {
                current.enabled = true;
            })
            .expect("enable engine");

        let revision = settings.read::<Projects>().expect("projects").revision;
        settings
            .edit(&revision, |projects: &mut Projects| {
                projects.projects = BTreeMap::from([(
                    PROJECT_KEY.into(),
                    ProjectSettings {
                        planner_claim: None,
                        claimed_planner_threads: Vec::new(),
                        name: "Fixture".into(),
                        archived: false,
                        archive_event: None,
                        repositories: vec![RepositorySettings {
                            origin: REPO_ORIGIN.into(),
                            path: repo_path.clone(),
                            base: "main".into(),
                            host_project: None,
                            host_project_title: None,
                            planner_threads: Vec::new(),
                        }],
                        require_up_to_date_base: false,
                        pre_merge_check: None,
                        test_temp: nucleus_store::TestTempPlacement::Ram,
                        reuse_checkout_folders: false,
                    },
                )]);
                Ok(())
            })
            .expect("register project");

        let host = T3::new("http://127.0.0.1:9", "unused-fixture-key").expect("host");
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
        let address = listener.local_addr().expect("local addr");
        let service = Arc::new(
            Service::open_projects(
                settings.lock_profile().expect("lock profile"),
                "fixture-acp".into(),
                host,
                GitHub::new("fixture").expect("forge"),
                address,
                std::env::current_exe().expect("current exe"),
            )
            .expect("service"),
        );
        let api = router(
            service,
            [Controller {
                credential: CONTROL_KEY,
                authority: Authority::Operator {
                    actor: "fixture-operator".into(),
                },
            }],
        );
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, api).await;
        });
        Self {
            _home: home,
            address,
            task,
        }
    }

    async fn create_token(&self, name: &str) -> (String, String) {
        let client = Client::builder().no_proxy().build().expect("client");
        let response = client
            .post(format!("http://{}/v1/settings/mcp-tokens", self.address))
            .header(
                header::AUTHORIZATION,
                format!("Bearer {}", hex::encode(CONTROL_KEY)),
            )
            .json(&json!({ "name": name }))
            .send()
            .await
            .expect("create token");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let payload: Value = response.json().await.expect("token json");
        (
            payload["id"].as_str().expect("id").to_owned(),
            payload["token"].as_str().expect("token").to_owned(),
        )
    }

    async fn revoke_token(&self, id: &str) {
        let client = Client::builder().no_proxy().build().expect("client");
        let response = client
            .post(format!(
                "http://{}/v1/settings/mcp-tokens/{id}/revoke",
                self.address
            ))
            .header(
                header::AUTHORIZATION,
                format!("Bearer {}", hex::encode(CONTROL_KEY)),
            )
            .json(&json!({}))
            .send()
            .await
            .expect("revoke token");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }
}

async fn send_line(stdin: &mut ChildStdin, value: &Value) {
    let mut bytes = serde_json::to_vec(value).expect("encode");
    bytes.push(b'\n');
    stdin.write_all(&bytes).await.expect("write stdin");
    stdin.flush().await.expect("flush stdin");
}

async fn rpc_round_trip(
    stdin: &mut ChildStdin,
    lines: &mut Lines<BufReader<ChildStdout>>,
    request: &Value,
) -> Value {
    send_line(stdin, request).await;
    let line = timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("rpc timeout")
        .expect("read line")
        .expect("rpc response");
    serde_json::from_str(&line).expect("response json")
}

async fn assert_rejected_token(address: SocketAddr, token: &str) {
    let init_request = format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "id": 9, "method": "initialize", "params": {}})
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["mcp", "--endpoint", &address.to_string(), "--token", token])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn rejected mcp");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(init_request.as_bytes())
        .await
        .unwrap();
    let output = timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .expect("rejected timeout")
        .expect("rejected output");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid or revoked token"), "{stderr}");
    assert!(!stderr.contains(token), "token leaked to stderr");
    let stdout: Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON-RPC error on stdout");
    assert_eq!(stdout["id"], 9);
    assert_eq!(stdout["error"]["code"], -32001);
}

#[tokio::test]
async fn nucleus_mcp_stdio_round_trip_shares_http_auth_and_actor_attribution() {
    let server = TestMcpServer::start().await;
    let (token_id, token) = server.create_token("stdio-client").await;
    let expected_actor = format!("mcp-client:{token_id}:stdio-client");

    let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["mcp", "--endpoint", &server.address.to_string()])
        .env("NUCLEUS_MCP_TOKEN", &token)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn nucleus mcp");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();

    let init = rpc_round_trip(
        &mut stdin,
        &mut lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test-stdio", "version": "0.1.0" }
            }
        }),
    )
    .await;
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "nucleus");

    // Notifications produce no stdout frame.
    send_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;

    let list = rpc_round_trip(
        &mut stdin,
        &mut lines,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(list["id"], 2);
    let tools = list["result"]["tools"].as_array().expect("tools array");
    assert!(tools.iter().any(|tool| tool["name"] == "projects_list"));
    assert!(tools.iter().any(|tool| tool["name"] == "item_add"));

    let projects = rpc_round_trip(
        &mut stdin,
        &mut lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "projects_list", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(projects["id"], 3);
    assert_eq!(projects["result"]["isError"], false);
    assert_eq!(
        projects["result"]["structuredContent"]["projects"][0]["key"],
        PROJECT_KEY
    );

    let added = rpc_round_trip(
        &mut stdin,
        &mut lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "item_add",
                "arguments": {
                    "project": PROJECT_KEY,
                    "kind": "lead",
                    "title": "Stdio MCP lead",
                    "body": "Created over nucleus mcp stdio."
                }
            }
        }),
    )
    .await;
    assert_eq!(added["id"], 4);
    assert_eq!(added["result"]["isError"], false);
    assert_eq!(
        added["result"]["structuredContent"]["author"],
        expected_actor
    );

    drop(stdin);
    let status = timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("exit timeout")
        .expect("wait");
    assert!(status.success(), "expected clean exit on stdin EOF");
}

#[tokio::test]
async fn nucleus_mcp_supports_token_and_token_env_flags_and_http_endpoint_url() {
    let server = TestMcpServer::start().await;
    let (_id_one, token_one) = server.create_token("flag-token").await;
    let (_id_two, token_two) = server.create_token("env-token").await;
    let http_endpoint = format!("http://{}/mcp", server.address);

    let init_request = format!(
        "{}\n",
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})
    );

    // --token with http://.../mcp URL
    let mut with_flag = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["mcp", "--endpoint", &http_endpoint, "--token", &token_one])
        .env_remove("NUCLEUS_MCP_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn with --token");
    with_flag
        .stdin
        .as_mut()
        .unwrap()
        .write_all(init_request.as_bytes())
        .await
        .unwrap();
    let out_flag = timeout(Duration::from_secs(5), with_flag.wait_with_output())
        .await
        .expect("timeout")
        .expect("output");
    assert!(
        out_flag.status.success(),
        "{}",
        String::from_utf8_lossy(&out_flag.stderr)
    );
    let parsed_flag: Value = serde_json::from_slice(&out_flag.stdout).expect("stdout json");
    assert_eq!(parsed_flag["result"]["serverInfo"]["name"], "nucleus");

    // --token-env with custom env var
    let mut with_env = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args([
            "--endpoint",
            &server.address.to_string(),
            "mcp",
            "--token-env",
            "CUSTOM_MCP_TOKEN",
        ])
        .env_remove("NUCLEUS_MCP_TOKEN")
        .env("CUSTOM_MCP_TOKEN", &token_two)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn with --token-env");
    with_env
        .stdin
        .as_mut()
        .unwrap()
        .write_all(init_request.as_bytes())
        .await
        .unwrap();
    let out_env = timeout(Duration::from_secs(5), with_env.wait_with_output())
        .await
        .expect("timeout")
        .expect("output");
    assert!(
        out_env.status.success(),
        "{}",
        String::from_utf8_lossy(&out_env.stderr)
    );
    let parsed_env: Value = serde_json::from_slice(&out_env.stdout).expect("stdout json");
    assert_eq!(parsed_env["result"]["serverInfo"]["name"], "nucleus");
}

#[tokio::test]
async fn nucleus_mcp_reports_clean_errors_for_missing_invalid_and_revoked_tokens() {
    let server = TestMcpServer::start().await;

    let missing = timeout(
        Duration::from_secs(5),
        Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(["mcp", "--endpoint", &server.address.to_string()])
            .env_remove("NUCLEUS_MCP_TOKEN")
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .expect("missing timeout")
    .expect("missing output");
    assert!(!missing.status.success());
    assert!(
        missing.stdout.is_empty(),
        "diagnostics must stay off stdout"
    );
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("NUCLEUS_MCP_TOKEN"),
        "{}",
        String::from_utf8_lossy(&missing.stderr)
    );

    let invalid_token = format!("nmcp_{}", "f".repeat(64));
    assert_rejected_token(server.address, &invalid_token).await;

    let (token_id, token) = server.create_token("revoked-client").await;
    server.revoke_token(&token_id).await;
    assert_rejected_token(server.address, &token).await;
}

#[derive(Clone, Copy)]
enum FaultyResponse {
    DropBeforeHeaders,
    TruncateBody,
    EmptyAccepted,
    EmptyOk,
}

async fn read_http_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.expect("read socket");
        assert!(n > 0, "unexpected EOF reading HTTP request");
        buffer.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buffer.len() < header_end + content_length {
        let n = stream.read(&mut chunk).await.expect("read body");
        assert!(n > 0, "unexpected EOF reading HTTP body");
        buffer.extend_from_slice(&chunk[..n]);
    }
    (
        head,
        buffer[header_end..header_end + content_length].to_vec(),
    )
}

async fn spawn_faulty_proxy(
    upstream: SocketAddr,
    fault: FaultyResponse,
) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("proxy bind");
    let proxy_addr = listener.local_addr().expect("proxy addr");
    let task = tokio::spawn(async move {
        let mut request_index = 0usize;
        while let Ok((mut client_stream, _)) = listener.accept().await {
            request_index += 1;
            let current = request_index;
            tokio::spawn(async move {
                let (head, body) = read_http_request(&mut client_stream).await;
                let auth = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("authorization")
                            .then(|| value.trim().to_owned())
                    })
                    .expect("authorization header");
                let upstream_resp = Client::builder()
                    .no_proxy()
                    .build()
                    .unwrap()
                    .post(format!("http://{upstream}/mcp"))
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body)
                    .send()
                    .await
                    .expect("forward to upstream");
                let status = upstream_resp.status();
                let resp_bytes = upstream_resp.bytes().await.expect("upstream bytes");

                // Commit the first request (`item_add`) upstream, then drop or empty the response.
                if current == 1 {
                    match fault {
                        FaultyResponse::DropBeforeHeaders => {
                            let _ = client_stream.shutdown().await;
                            return;
                        }
                        FaultyResponse::TruncateBody => {
                            let partial = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{{\"jsonrpc\":\"2.0\",",
                                resp_bytes.len().max(200)
                            );
                            let _ = client_stream.write_all(partial.as_bytes()).await;
                            let _ = client_stream.shutdown().await;
                            return;
                        }
                        FaultyResponse::EmptyAccepted => {
                            let _ = client_stream
                                .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
                                .await;
                            return;
                        }
                        FaultyResponse::EmptyOk => {
                            let _ = client_stream
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                                .await;
                            return;
                        }
                    }
                }

                let response_head = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                    status.as_u16(),
                    status.canonical_reason().unwrap_or("OK"),
                    resp_bytes.len()
                );
                let _ = client_stream.write_all(response_head.as_bytes()).await;
                let _ = client_stream.write_all(&resp_bytes).await;
            });
        }
    });
    (proxy_addr, task)
}

fn assert_unknown_outcome_error(
    err: &Value,
    expected_id: &Value,
    expected_http_status: Option<u16>,
) {
    assert_eq!(&err["id"], expected_id);
    assert_eq!(err["error"]["code"], -32002);
    assert_eq!(err["error"]["data"]["outcome"], "unknown");
    assert_eq!(err["error"]["data"]["retryable"], false);
    if let Some(status) = expected_http_status {
        assert_eq!(err["error"]["data"]["httpStatus"], status);
    }
    let message = err["error"]["message"].as_str().expect("message");
    assert!(message.contains("Outcome unknown"), "{message}");
    assert!(message.contains("before retrying"), "{message}");
}

async fn verify_committed_write_fault(
    fault: FaultyResponse,
    title: &str,
    expected_http_status: Option<u16>,
) {
    let server = TestMcpServer::start().await;
    let (_id, token) = server.create_token("fault-proxy").await;
    let (proxy_addr, proxy_task) = spawn_faulty_proxy(server.address, fault).await;

    let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args([
            "mcp",
            "--endpoint",
            &proxy_addr.to_string(),
            "--token",
            &token,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn nucleus mcp");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();

    let write_err = rpc_round_trip(
        &mut stdin,
        &mut lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "item_add",
                "arguments": {
                    "project": PROJECT_KEY,
                    "kind": "lead",
                    "title": title,
                    "body": "Committed upstream before response loss."
                }
            }
        }),
    )
    .await;
    assert_unknown_outcome_error(&write_err, &json!(10), expected_http_status);

    // Stdio loop remains healthy and lets the client reconcile current state.
    let items = rpc_round_trip(
        &mut stdin,
        &mut lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "items_list", "arguments": { "project": PROJECT_KEY } }
        }),
    )
    .await;
    assert_eq!(items["id"], 11);
    assert_eq!(items["result"]["isError"], false);
    assert_eq!(
        items["result"]["structuredContent"]["items"][0]["title"],
        title
    );

    drop(stdin);
    let status = timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("exit timeout")
        .expect("wait");
    assert!(status.success());
    proxy_task.abort();
}

async fn verify_mixed_batch_empty_response(
    fault: FaultyResponse,
    title: &str,
    expected_http_status: u16,
) {
    let server = TestMcpServer::start().await;
    let (_id, token) = server.create_token("batch-fault-proxy").await;
    let (proxy_addr, proxy_task) = spawn_faulty_proxy(server.address, fault).await;

    let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args([
            "mcp",
            "--endpoint",
            &proxy_addr.to_string(),
            "--token",
            &token,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn nucleus mcp");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();

    let batch_err = rpc_round_trip(
        &mut stdin,
        &mut lines,
        &json!([
            { "jsonrpc": "2.0", "method": "notifications/initialized" },
            {
                "jsonrpc": "2.0",
                "id": 20,
                "method": "tools/call",
                "params": {
                    "name": "item_add",
                    "arguments": {
                        "project": PROJECT_KEY,
                        "kind": "lead",
                        "title": title,
                        "body": "Committed upstream inside mixed batch."
                    }
                }
            },
            { "jsonrpc": "2.0", "id": 21, "method": "ping", "params": {} }
        ]),
    )
    .await;
    let errors = batch_err.as_array().expect("batch error response array");
    assert_eq!(errors.len(), 2, "only identified requests receive errors");
    assert_unknown_outcome_error(&errors[0], &json!(20), Some(expected_http_status));
    assert_unknown_outcome_error(&errors[1], &json!(21), Some(expected_http_status));

    let items = rpc_round_trip(
        &mut stdin,
        &mut lines,
        &json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": { "name": "items_list", "arguments": { "project": PROJECT_KEY } }
        }),
    )
    .await;
    assert_eq!(items["id"], 22);
    assert_eq!(items["result"]["isError"], false);
    assert_eq!(
        items["result"]["structuredContent"]["items"][0]["title"],
        title
    );

    drop(stdin);
    let status = timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("exit timeout")
        .expect("wait");
    assert!(status.success());
    proxy_task.abort();
}

#[tokio::test]
async fn nucleus_mcp_preserves_unknown_outcome_when_committed_write_loses_headers_or_body() {
    verify_committed_write_fault(
        FaultyResponse::DropBeforeHeaders,
        "Committed before header drop",
        None,
    )
    .await;
    verify_committed_write_fault(
        FaultyResponse::TruncateBody,
        "Committed before body drop",
        Some(200),
    )
    .await;
}

#[tokio::test]
async fn nucleus_mcp_returns_unknown_outcome_for_empty_successful_responses_and_keeps_notifications_silent()
 {
    verify_committed_write_fault(
        FaultyResponse::EmptyAccepted,
        "Committed before 202 Accepted",
        Some(202),
    )
    .await;
    verify_committed_write_fault(
        FaultyResponse::EmptyOk,
        "Committed before empty 200 OK",
        Some(200),
    )
    .await;
    verify_mixed_batch_empty_response(
        FaultyResponse::EmptyAccepted,
        "Batch committed before 202 Accepted",
        202,
    )
    .await;
    verify_mixed_batch_empty_response(
        FaultyResponse::EmptyOk,
        "Batch committed before empty 200 OK",
        200,
    )
    .await;

    // Pure single notifications and pure-notification batches stay silent on 200 OK empty and 202 Accepted.
    let server = TestMcpServer::start().await;
    let (_id, token) = server.create_token("silent-notifications").await;
    let (proxy_addr, proxy_task) =
        spawn_faulty_proxy(server.address, FaultyResponse::EmptyOk).await;

    let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args([
            "mcp",
            "--endpoint",
            &proxy_addr.to_string(),
            "--token",
            &token,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn nucleus mcp");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();

    // First request hits proxy `EmptyOk` (200 OK with empty body).
    send_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;
    // Second request hits real upstream server and receives `202 Accepted`.
    send_line(
        &mut stdin,
        &json!([
            { "jsonrpc": "2.0", "method": "notifications/initialized" },
            { "jsonrpc": "2.0", "method": "notifications/cancelled" }
        ]),
    )
    .await;

    // The very first frame on stdout must be the response to id 30.
    let list = rpc_round_trip(
        &mut stdin,
        &mut lines,
        &json!({ "jsonrpc": "2.0", "id": 30, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(list["id"], 30);
    assert!(list["result"]["tools"].is_array());

    drop(stdin);
    let status = timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("exit timeout")
        .expect("wait");
    assert!(status.success());
    proxy_task.abort();
}

#[tokio::test]
async fn nucleus_mcp_distinguishes_connect_failure_from_unknown_outcome() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let closed_addr = listener.local_addr().expect("addr");
    drop(listener);
    let token = format!("nmcp_{}", "a".repeat(64));

    let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args([
            "mcp",
            "--endpoint",
            &closed_addr.to_string(),
            "--token",
            &token,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn nucleus mcp");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
    let err = rpc_round_trip(
        &mut stdin,
        &mut lines,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    assert_eq!(err["id"], 1);
    assert_eq!(err["error"]["code"], -32603);
    assert_eq!(err["error"]["data"]["outcome"], "not_sent");
    assert_eq!(err["error"]["data"]["retryable"], true);
    let cause = err["error"]["data"]["cause"].as_str().unwrap();
    assert!(!cause.is_empty());
    assert!(!cause.contains(&token));
    drop(stdin);
    let status = timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("exit timeout")
        .expect("wait");
    assert!(status.success());
}

#[tokio::test]
async fn stdio_bridge_preserves_http_failure_details_and_only_forwards_rpc() {
    for (status, body, expected_code, outcome) in [
        (
            "400 Bad Request",
            r#"{"error":"invalid host"}"#,
            -32603,
            "rejected",
        ),
        ("503 Service Unavailable", "backend down", -32002, "unknown"),
        (
            "200 OK",
            r#"{"message":"not an rpc response"}"#,
            -32002,
            "unknown",
        ),
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args([
                "mcp",
                "--endpoint",
                &address.to_string(),
                "--token",
                "fixture-token",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let result = rpc_round_trip(
            &mut stdin,
            &mut lines,
            &json!({"jsonrpc":"2.0", "id": 17, "method":"ping"}),
        )
        .await;
        assert_eq!(result["jsonrpc"], "2.0");
        assert_eq!(result["id"], 17);
        assert_eq!(result["error"]["code"], expected_code);
        assert_eq!(
            result["error"]["data"]["httpStatus"],
            status[..3].parse::<u16>().unwrap()
        );
        assert_eq!(result["error"]["data"]["outcome"], outcome);
        assert!(
            !result["error"]["data"]["cause"]
                .as_str()
                .unwrap()
                .is_empty()
        );
        drop(stdin);
        assert!(child.wait().await.unwrap().success());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn empty_batch_forwards_the_servers_invalid_request_and_keeps_the_bridge_running() {
    let server = TestMcpServer::start().await;
    let (_, token) = server.create_token("empty-batch").await;
    let response = Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("http://{}/mcp", server.address))
        .bearer_auth(&token)
        .json(&json!([]))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let expected: Value = response.json().await.unwrap();
    assert_eq!(expected["id"], Value::Null);
    assert_eq!(expected["error"]["code"], -32600);

    let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args([
            "mcp",
            "--endpoint",
            &server.address.to_string(),
            "--token",
            &token,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let actual = rpc_round_trip(&mut stdin, &mut lines, &json!([])).await;
    assert_eq!(actual, expected);
    let ping = rpc_round_trip(
        &mut stdin,
        &mut lines,
        &json!({"jsonrpc":"2.0", "id":1, "method":"ping"}),
    )
    .await;
    assert_eq!(ping["id"], 1);
    assert!(ping.get("result").is_some(), "{ping}");
    drop(stdin);
    assert!(child.wait().await.unwrap().success());
}

#[tokio::test]
async fn unauthorized_response_keeps_status_and_redacts_cause_even_when_body_is_lost() {
    const TOKEN: &str = "fixture-secret-token";
    for truncated in [false, true] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            let body = format!("invalid token {TOKEN}");
            let length = body.len() + if truncated { 100 } else { 0 };
            let response = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(["mcp", "--endpoint", &address.to_string(), "--token", TOKEN])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        send_line(
            child.stdin.as_mut().unwrap(),
            &json!({"jsonrpc":"2.0", "id": 3, "method":"ping"}),
        )
        .await;
        let output = timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(!output.status.success());
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["error"]["code"], -32001);
        assert_eq!(result["error"]["data"]["httpStatus"], 401);
        let cause = result["error"]["data"]["cause"].as_str().unwrap();
        assert!(!cause.is_empty());
        assert!(!cause.contains(TOKEN));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(TOKEN));
        server.await.unwrap();
    }
}
