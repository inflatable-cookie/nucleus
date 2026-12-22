use std::{
    fs,
    io::Write,
    net::SocketAddr,
    path::Path as FilePath,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::Path,
    http::{HeaderMap, StatusCode, Uri, header::AUTHORIZATION},
    routing::{get, post},
};
use serde_json::json;
use tokio::{io::AsyncWriteExt, net::TcpListener, process::Child, time::timeout};

const REPORT: &str = r#"{"question":{"prompt":"Which option?","options":["A","B"]}}"#;
const REPORT_KEY: [u8; 32] = [7; 32];
const REPORT_PATH: &str = "/v1/runs/fixture/worker-1/report";

#[tokio::test]
async fn bind_acp_requests_read_only_access_with_or_without_the_legacy_flag() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("loopback");
    let endpoint = listener.local_addr().unwrap().to_string();
    let app = Router::new().route(
        "/v1/tasks/{task}/acp",
        post(|uri: Uri, Path(task): Path<String>| async move {
            assert_eq!(task, "fixture#7");
            assert_eq!(uri.query(), Some("readOnly=true"));
            Json(json!({"sessionId": "fixture-session", "bindingPath": "fixture.json"}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    for options in [&[][..], &["--read-only"][..]] {
        let output = timeout(
            Duration::from_secs(5),
            tokio::process::Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(["--endpoint", &endpoint, "bind-acp", "fixture#7"])
                .args(options)
                .env("NUCLEUS_ENGINE_CONTROL_KEY", hex::encode([1; 32]))
                .env_remove("NUCLEUS_ENGINE_T3_CALLER_KEY")
                .kill_on_drop(true)
                .output(),
        )
        .await
        .expect("bind-acp completed")
        .expect("CLI output");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["sessionId"], "fixture-session");
    }
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn control_errors_include_plain_text_and_redact_credentials() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("loopback");
    let endpoint = listener.local_addr().unwrap().to_string();
    let key = hex::encode([1; 32]);
    let response_key = key.clone();
    let app = Router::new().route(
        "/v1/tasks/{task}/acp",
        post(move || {
            let key = response_key.clone();
            async move { (StatusCode::BAD_GATEWAY, format!("upstream refused {key}")) }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let output = timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(["--endpoint", &endpoint, "bind-acp", "fixture"])
            .env("NUCLEUS_ENGINE_CONTROL_KEY", &key)
            .env_remove("NUCLEUS_ENGINE_T3_CALLER_KEY")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    server.abort();
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("upstream refused [redacted]"));
    assert!(!error.contains(&key));
}

#[tokio::test]
async fn task_add_sends_the_cli_brief_and_options_on_the_planning_route() {
    let directory = tempfile::tempdir().unwrap();
    let manifest_path = directory.path().join("manifest.json");
    std::fs::write(
        &manifest_path,
        r#"{"version":1,"items":[{"id":"item","payload":null}]}"#,
    )
    .unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("loopback");
    let endpoint = listener.local_addr().unwrap().to_string();
    let app = Router::new().route(
        "/v1/planning/fixture/tasks",
        post(|Json(body): Json<serde_json::Value>| async move {
            assert_eq!(
                body,
                json!({
                    "id": "fixture-id", "reference": "fixture-ref", "repository": "example/repo",
                    "brief": "---\nqueue: {complexity: low}\n---\n# Fixture\n",
                    "planningCommit": null, "authorDeclaration": null, "review": null, "lane": null,
                    "manifest": {"version":1,"items":[{"id":"item","payload":null}]}
                })
            );
            Json(json!({
                "accepted": true,
                "warning": "this brief reads as report-only but queue.reportOnly is unset; it will run as implementation work"
            }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args([
            "--endpoint",
            &endpoint,
            "task.add",
            "fixture",
            "--id",
            "fixture-id",
            "--reference",
            "fixture-ref",
            "--repository",
            "example/repo",
            "--manifest",
            manifest_path.to_str().unwrap(),
        ])
        .env("NUCLEUS_ENGINE_CONTROL_KEY", hex::encode([1; 32]))
        .env_remove("NUCLEUS_ENGINE_T3_CALLER_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start CLI");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"---\nqueue: {complexity: low}\n---\n# Fixture\n")
        .await
        .unwrap();
    let output = timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    server.abort();
    let _ = server.await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        json!({
            "accepted": true,
            "warning": "this brief reads as report-only but queue.reportOnly is unset; it will run as implementation work"
        })
    );
}

fn report_ticket(endpoint: SocketAddr) -> tempfile::NamedTempFile {
    let mut ticket = tempfile::NamedTempFile::new().expect("owner-only ticket");
    serde_json::to_writer(
        &mut ticket,
        &nucleus_service::ReportTicket {
            endpoint: format!("http://{endpoint}"),
            task: "fixture".into(),
            instance: "worker-1".into(),
            credential: REPORT_KEY,
        },
    )
    .expect("write report ticket");
    ticket
}

#[tokio::test]
async fn worker_notice_uses_the_ticket_endpoint_and_explicit_stdin_text() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ticket = report_ticket(listener.local_addr().unwrap());
    let app = Router::new().route(
        "/v1/runs/fixture/worker-1/notice",
        post(
            |headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
                assert_eq!(
                    headers[AUTHORIZATION],
                    format!("Bearer {}", hex::encode(REPORT_KEY))
                );
                assert!(!headers.contains_key("x-nucleus-t3-caller"));
                assert_eq!(
                    body,
                    json!({"to": "Dependency", "text": "Synthetic failure.\n"})
                );
                Json(json!({"deliveries": [{"status": "queued", "messageId": "fixture-notice"}]}))
            },
        ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["worker-notice", "Dependency", "-"])
        .env("NUCLEUS_CONTINUATION_TICKET", ticket.path())
        .env_remove("NUCLEUS_TICKET")
        .env_remove("NUCLEUS_ENGINE_CONTROL_KEY")
        .env_remove("NUCLEUS_ENGINE_T3_CALLER_KEY")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Synthetic failure.\n")
        .await
        .unwrap();
    let output = timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    server.abort();
    let _ = server.await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["deliveries"][0]["status"], "queued");
}

#[tokio::test]
async fn papercut_uses_the_ticket_endpoint_and_stdin_description() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ticket = report_ticket(listener.local_addr().unwrap());
    let app = Router::new().route(
        "/v1/runs/fixture/worker-1/papercut",
        post(
            |headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
                assert_eq!(
                    headers[AUTHORIZATION],
                    format!("Bearer {}", hex::encode(REPORT_KEY))
                );
                assert!(!headers.contains_key("x-nucleus-t3-caller"));
                assert_eq!(
                    body,
                    json!({
                        "title": "Flaky lint warning",
                        "body": "Seen while checking another crate.\n"
                    })
                );
                (
                    StatusCode::CREATED,
                    Json(json!({
                        "id": "i-papercut-1",
                        "kind": "papercut",
                        "title": "Flaky lint warning",
                        "body": "Seen while checking another crate.\n",
                        "sourceTask": "repo#7",
                        "sourceRole": "worker",
                        "authorLabel": "repo#7 worker"
                    })),
                )
            },
        ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["papercut", "--ticket"])
        .arg(ticket.path())
        .arg("Flaky lint warning")
        .env_remove("NUCLEUS_TICKET")
        .env_remove("NUCLEUS_CONTINUATION_TICKET")
        .env_remove("NUCLEUS_ENGINE_CONTROL_KEY")
        .env_remove("NUCLEUS_ENGINE_T3_CALLER_KEY")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Seen while checking another crate.\n")
        .await
        .unwrap();
    let output = timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    server.abort();
    let _ = server.await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["id"], "i-papercut-1");
    assert_eq!(result["sourceTask"], "repo#7");
    assert_eq!(result["sourceRole"], "worker");
}

async fn start_report(ticket: &FilePath, report: &str) -> Child {
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["report", "--ticket"])
        .arg(ticket)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start report CLI");
    child
        .stdin
        .take()
        .expect("report stdin")
        .write_all(report.as_bytes())
        .await
        .expect("write and close report stdin");
    child
}

#[tokio::test]
async fn report_waits_for_the_ticket_endpoint() {
    let reservation = TcpListener::bind(("127.0.0.1", 0)).await.expect("loopback");
    let endpoint = reservation.local_addr().expect("local address");
    drop(reservation);
    let ticket = report_ticket(endpoint);
    let mut child = start_report(ticket.path(), REPORT).await;
    tokio::time::sleep(Duration::from_millis(750)).await;
    assert!(child.try_wait().expect("CLI status").is_none());

    let listener = TcpListener::bind(endpoint)
        .await
        .expect("return to same port");
    let app = Router::new().route(
        REPORT_PATH,
        post(|headers: HeaderMap, body: Bytes| async move {
            assert_eq!(
                headers[AUTHORIZATION],
                format!("Bearer {}", hex::encode(REPORT_KEY))
            );
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).expect("report JSON"),
                serde_json::from_str::<serde_json::Value>(REPORT).expect("expected report JSON")
            );
            StatusCode::NO_CONTENT
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let output = timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .expect("report completed after endpoint returned")
        .expect("CLI output");
    server.abort();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn report_sends_the_code_change_declaration_as_written() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("loopback");
    let ticket = report_ticket(listener.local_addr().expect("local address"));
    let (sent_tx, mut sent_rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        REPORT_PATH,
        post(move |Json(body): Json<serde_json::Value>| {
            let sent_tx = sent_tx.clone();
            async move {
                sent_tx.send(body).expect("observe report");
                StatusCode::NO_CONTENT
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    for declaration in [Some(false), Some(true), None] {
        let mut report = json!({"work": {
            "url": "https://github.com/example/fixture/pull/1",
            "head": "a".repeat(40),
        }});
        if let Some(code_changed) = declaration {
            report["work"]["code_changed"] = json!(code_changed);
        }
        let child = start_report(ticket.path(), &report.to_string()).await;
        let output = timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .expect("report completed")
            .expect("CLI output");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(sent_rx.try_recv().expect("sent report"), report);
    }
    server.abort();
}

#[tokio::test]
async fn report_refusal_is_final_and_redacts_the_bearer() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("loopback");
    let ticket = report_ticket(listener.local_addr().expect("local address"));
    let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        REPORT_PATH,
        post(move || {
            let requests = requests.clone();
            async move {
                requests.send(()).expect("observe report request");
                (StatusCode::CONFLICT, Json(json!({"error": format!("conflicting report for {}", hex::encode(REPORT_KEY))})))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let output = timeout(
        Duration::from_secs(5),
        start_report(ticket.path(), REPORT).await.wait_with_output(),
    )
    .await
    .expect("refusal completed without waiting to retry")
    .expect("CLI output");
    server.abort();
    assert!(!output.status.success());
    assert!(received.try_recv().is_ok(), "no report arrived");
    assert!(received.try_recv().is_err(), "refusal was retried");
    let error = String::from_utf8(output.stderr).expect("CLI error");
    assert!(error.contains("conflicting report for [redacted]"));
    assert!(!error.contains(&hex::encode(REPORT_KEY)));
}

#[tokio::test]
async fn controller_key_comes_from_the_selected_environment_variable() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("loopback");
    let endpoint = listener.local_addr().expect("local address").to_string();
    let key = hex::encode([4; 32]);
    let expected = format!("Bearer {key}");
    let app = Router::new().route(
        "/v1/tasks/{task}/next",
        get(
            move |headers: HeaderMap, Path(task): Path<String>| async move {
                if headers
                    .get(AUTHORIZATION)
                    .is_some_and(|value| *value == expected)
                {
                    (StatusCode::OK, Json(json!({"task": task})))
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error": "wrong controller key"})),
                    )
                }
            },
        ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let command = tokio::task::spawn_blocking(move || {
        for task in ["fixture", "fixture#7", "#7", "org/fixture#7"] {
            let output = Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(["--endpoint", &endpoint, "next", task])
                .env("NUCLEUS_ENGINE_CONTROL_KEY", &key)
                .output()
                .expect("CLI output");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("CLI response"),
                json!({"task": task})
            );
        }
    });
    tokio::time::timeout(Duration::from_secs(5), command)
        .await
        .expect("CLI request completed")
        .expect("CLI process ran");
    server.abort();
}

#[tokio::test]
async fn promote_and_demote_cli_commands_send_unversioned_task_commands() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("loopback");
    let endpoint = listener.local_addr().expect("local address").to_string();
    let key = hex::encode([5; 32]);
    let (sent_tx, mut sent_rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/v1/tasks/{task}/commands",
        post(
            move |Path(task): Path<String>, Json(body): Json<serde_json::Value>| {
                let sent_tx = sent_tx.clone();
                async move {
                    sent_tx.send((task, body)).unwrap();
                    Json(json!({"ok": true}))
                }
            },
        ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let run = tokio::task::spawn_blocking(move || {
        for args in [
            ["--endpoint", &endpoint, "promote", "fixture#7"],
            ["--endpoint", &endpoint, "demote", "fixture#7"],
        ] {
            let output = Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(args)
                .env("NUCLEUS_ENGINE_CONTROL_KEY", &key)
                .output()
                .expect("CLI output");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    });
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("CLI commands completed")
        .expect("CLI process ran");
    server.abort();
    assert_eq!(
        sent_rx.recv().await.unwrap(),
        ("fixture#7".into(), json!({"promote": null}))
    );
    assert_eq!(
        sent_rx.recv().await.unwrap(),
        ("fixture#7".into(), json!({"demote": null}))
    );
}

#[tokio::test]
async fn report_ticket_parse_failure_does_not_print_the_credential() {
    let marker = "synthetic-credential-appearing-in-a-wrong-json-type";
    let mut file = tempfile::NamedTempFile::new().expect("owner-only ticket");
    let ticket = json!({
        "endpoint": "http://127.0.0.1:9",
        "task": "fixture",
        "instance": "worker-1",
        "credential": marker,
    });
    file.write_all(ticket.to_string().as_bytes())
        .expect("malformed ticket");
    let output = start_report(file.path(), REPORT)
        .await
        .wait_with_output()
        .await
        .expect("CLI output");
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).expect("CLI error");
    assert!(error.contains("invalid report ticket"));
    assert!(!error.contains(marker), "the CLI disclosed a credential");
}

#[test]
fn t3_status_reports_an_unconfigured_portable_profile() {
    let directory = tempfile::tempdir().expect("portable profile");
    let home = directory.path().canonicalize().expect("canonical home");
    let output = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["--endpoint", "127.0.0.1:9", "t3", "status", "--home"])
        .arg(&home)
        .env_remove("NUCLEUS_ENGINE_CONTROL_KEY")
        .env_remove("NUCLEUS_ENGINE_T3_INSTALL_BEARER")
        .env_remove("NUCLEUS_ENGINE_T3_BEARER")
        .output()
        .expect("CLI output");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");
    assert_eq!(status["provider"], "nucleus-rust");
    assert!(status["registered"].is_null());
    assert_eq!(status["launcherVerified"], false);
    assert_eq!(
        status["launcher"],
        home.join("bin/nucleus-rust-acp").to_str().unwrap()
    );
    assert_eq!(status["engineHealth"], "credential unavailable");
    assert!(status["storage"]["database"].is_string());
    assert_eq!(home.read_dir().expect("unchanged profile").count(), 0);
}

fn write_barge_fixture(
    barge_state: &FilePath,
    classes: &FilePath,
    fallback: &FilePath,
    uuid: &str,
) {
    fs::create_dir(barge_state).unwrap();
    fs::write(barge_state.join("volumes.json"), json!({
        "schema":"barge.volumes/1",
        "volumes":[{"name":"Scratch", "mount":classes,"uuid":uuid,"root_dir":"",
            "availability":"permanent","durability":"expendable","reserve_bytes":0,"floor_bytes":0}]
    }).to_string()).unwrap();
    fs::write(barge_state.join("layout.json"), json!({
        "schema":"barge.layout/1",
        "classes":{
            "worktrees":{"volume":"Scratch","path":"worktrees"},
            "scratch":{"volume":"Scratch","path":"scratch","absent":{"kind":"fallback","path":fallback}},
            "builds":{"volume":"Scratch","path":"builds"},
        }
    }).to_string()).unwrap();
}

#[test]
fn barge_is_optional_and_serve_refuses_an_absent_class_volume() {
    const VOLUME_UUID: &str = "A74E237F-A070-417C-B83E-AB5F4CFAF15D";
    let fixture = tempfile::tempdir().expect("storage fixture");
    let root = fixture.path().canonicalize().expect("fixture root");
    let account = root.join("account");
    let tools = root.join("bin");
    let classes = root.join("classes");
    let barge_state = root.join("barge");
    fs::create_dir(&account).expect("account home");
    fs::create_dir(&tools).expect("fixture tools directory");
    for class in ["worktrees", "scratch", "builds"] {
        fs::create_dir_all(classes.join(class)).expect("class directory");
    }
    let cli = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nucleus"));
        command
            .env("HOME", &account)
            .env("XDG_STATE_HOME", account.join("state"))
            .env("XDG_CACHE_HOME", account.join("cache"))
            .env("PATH", &tools)
            .env("BARGE_STATE_DIR", &barge_state)
            .env("BARGE_TEST_VOLUME_UUID", VOLUME_UUID)
            .env_remove("NUCLEUS_ENGINE_CONTROL_KEY")
            .env_remove("NUCLEUS_ENGINE_T3_INSTALL_BEARER")
            .env_remove("NUCLEUS_ENGINE_T3_BEARER");
        command
    };
    let configured = cli()
        .args(["configure", "--enable"])
        .output()
        .expect("configure");
    assert!(
        configured.status.success(),
        "{}",
        String::from_utf8_lossy(&configured.stderr)
    );
    let home = account.join(".nucleus/engine");
    assert!(home.join("state/engine.json").is_file());

    write_barge_fixture(&barge_state, &classes, &root.join("fallback"), VOLUME_UUID);
    let configured = cli()
        .args(["configure", "--enable", "--placement", "barge"])
        .output()
        .expect("configure Barge placement");
    assert!(
        configured.status.success(),
        "{}",
        String::from_utf8_lossy(&configured.stderr)
    );
    let status = cli().args(["t3", "status"]).output().expect("status");
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status JSON");
    assert_eq!(status["storage"]["home"], json!(home));
    assert_eq!(status["storage"]["placement"], "barge");
    for class in ["worktrees", "scratch", "builds"] {
        assert_eq!(
            status["storage"]["bargePaths"][class],
            json!(classes.join(class).join("nucleus"))
        );
    }

    let offline = root.join("offline");
    fs::rename(&classes, &offline).unwrap();
    let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("occupied endpoint");
    let endpoint = occupied.local_addr().expect("bound address").to_string();
    let refused = cli()
        .args([
            "--endpoint",
            &endpoint,
            "serve",
            "--actor",
            "fixture",
            "--acp-provider",
            "nucleus-rust",
            "--t3",
            "http://127.0.0.1:9",
        ])
        .env("NUCLEUS_ENGINE_GITHUB_TOKEN", "fixture")
        .env("NUCLEUS_ENGINE_T3_BEARER", "fixture")
        .env("NUCLEUS_ENGINE_CONTROL_KEY", hex::encode([1; 32]))
        .env("NUCLEUS_ENGINE_T3_CALLER_KEY", hex::encode([2; 32]))
        .output()
        .expect("serve refused");
    assert!(!refused.status.success());
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(
        error.contains("worktrees") && error.contains("configured volume is absent"),
        "{error}"
    );
    assert!(!home.join("data/databases/engine.sqlite").exists());
    assert!(!offline.join("scratch/nucleus").exists());
    assert!(!root.join("fallback").exists());
}

#[tokio::test]
async fn item_reopen_cli_round_trips_note_and_response() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("loopback");
    let endpoint = listener.local_addr().expect("local address").to_string();
    let app = Router::new().route(
        "/v1/planning/product/items/idea/reopen",
        post(|Json(body): Json<serde_json::Value>| async move {
            assert_eq!(body, json!({"note":"Revisit", "version":7}));
            Json(json!({"id":"idea", "state":"open"}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args([
            "--endpoint",
            &endpoint,
            "item.reopen",
            "product",
            "idea",
            "--note",
            "Revisit",
            "--version",
            "7",
        ])
        .env("NUCLEUS_ENGINE_CONTROL_KEY", hex::encode([4; 32]))
        .output()
        .await
        .expect("CLI output");
    server.abort();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        json!({"id":"idea", "state":"open"})
    );
}

#[tokio::test]
async fn watch_and_unwatch_cli_support_t3_identity_and_ticket() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("loopback");
    let endpoint = listener.local_addr().expect("local address").to_string();
    let ticket = report_ticket(listener.local_addr().expect("local address"));
    let t3_key = hex::encode([6; 32]);
    let expected_t3 = format!("Bearer {t3_key}");
    let expected_ticket = format!("Bearer {}", hex::encode(REPORT_KEY));
    let (requests_tx, mut requests_rx) = tokio::sync::mpsc::unbounded_channel::<(String, String)>();
    let tx_t3 = requests_tx.clone();
    let tx_ticket = requests_tx;
    let app = Router::new()
        .route(
            "/v1/tasks/{task}/{verb}",
            post(
                move |headers: HeaderMap, Path((task, verb)): Path<(String, String)>| {
                    let tx = tx_t3.clone();
                    let expected = expected_t3.clone();
                    async move {
                        assert_eq!(headers[AUTHORIZATION], expected);
                        assert_eq!(headers["x-nucleus-t3-caller"], "planner-thread");
                        tx.send((verb, task)).unwrap();
                        Json(json!({"reference": "repo#7", "title": "Fix", "phase": "working", "watching": true}))
                    }
                },
            ),
        )
        .route(
            "/v1/runs/fixture/worker-1/{verb}",
            post(
                move |headers: HeaderMap, Path(verb): Path<String>, Json(body): Json<serde_json::Value>| {
                    let tx = tx_ticket.clone();
                    let expected = expected_ticket.clone();
                    async move {
                        assert_eq!(headers[AUTHORIZATION], expected);
                        tx.send((format!("ticket-{verb}"), body["task"].as_str().unwrap().to_owned())).unwrap();
                        Json(json!({"reference": "repo#7", "title": "Fix", "phase": "working", "watching": false}))
                    }
                },
            ),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let ticket_path = ticket.path().to_path_buf();
    let run = tokio::task::spawn_blocking(move || {
        for verb in ["watch", "unwatch"] {
            let output = Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(["--endpoint", &endpoint, verb, "other/repo#7"])
                .env("NUCLEUS_ENGINE_T3_CALLER_KEY", &t3_key)
                .env("T3CODE_THREAD_ID", "planner-thread")
                .env("T3CODE_DESKTOP_HOST_SCOPE", "desktop")
                .env_remove("NUCLEUS_TICKET")
                .env_remove("NUCLEUS_CONTINUATION_TICKET")
                .output()
                .expect("CLI output");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );

            let ticket_output = Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args([verb, "other/repo#7"])
                .env("NUCLEUS_TICKET", &ticket_path)
                .output()
                .expect("ticket CLI output");
            assert!(
                ticket_output.status.success(),
                "{}",
                String::from_utf8_lossy(&ticket_output.stderr)
            );
        }
    });
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("CLI commands completed")
        .expect("CLI process ran");
    server.abort();
    assert_eq!(
        requests_rx.recv().await.unwrap(),
        ("watch".into(), "other/repo#7".into())
    );
    assert_eq!(
        requests_rx.recv().await.unwrap(),
        ("ticket-watch".into(), "other/repo#7".into())
    );
    assert_eq!(
        requests_rx.recv().await.unwrap(),
        ("unwatch".into(), "other/repo#7".into())
    );
    assert_eq!(
        requests_rx.recv().await.unwrap(),
        ("ticket-unwatch".into(), "other/repo#7".into())
    );
}

fn watcher_status_router(
    t3_key: &str,
    tx: tokio::sync::mpsc::UnboundedSender<(String, String)>,
) -> Router {
    let expected_t3 = format!("Bearer {t3_key}");
    let expected_watchers = expected_t3.clone();
    let expected_ticket = format!("Bearer {}", hex::encode(REPORT_KEY));
    let (tx_next, tx_watchers, tx_ticket) = (tx.clone(), tx.clone(), tx);
    Router::new()
        .route(
            "/v1/tasks/{task}/next",
            axum::routing::get(move |headers: HeaderMap, Path(task): Path<String>| {
                let (tx, expected) = (tx_next.clone(), expected_t3.clone());
                async move {
                    assert_eq!(headers[AUTHORIZATION], expected);
                    tx.send(("next".into(), task.clone())).unwrap();
                    if task == "my-task" {
                        (
                            axum::http::StatusCode::OK,
                            Json(json!({"phase": "working", "watchers": {"count": 1, "watching": true}})),
                        )
                    } else {
                        (
                            axum::http::StatusCode::UNAUTHORIZED,
                            Json(json!({"error": "out of scope"})),
                        )
                    }
                }
            }),
        )
        .route(
            "/v1/tasks/{task}/watchers",
            axum::routing::get(move |headers: HeaderMap, Path(task): Path<String>| {
                let (tx, expected) = (tx_watchers.clone(), expected_watchers.clone());
                async move {
                    assert_eq!(headers[AUTHORIZATION], expected);
                    assert_eq!(headers["x-nucleus-t3-caller"], "agent-thread");
                    tx.send(("watchers".into(), task)).unwrap();
                    Json(json!({"reference": "repo#7", "title": "Fix", "phase": "working", "watchers": {"count": 2, "watching": true}}))
                }
            }),
        )
        .route(
            "/v1/runs/fixture/worker-1/watchers",
            post(move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                let (tx, expected) = (tx_ticket.clone(), expected_ticket.clone());
                async move {
                    assert_eq!(headers[AUTHORIZATION], expected);
                    tx.send(("ticket-watchers".into(), body["task"].as_str().unwrap().to_owned())).unwrap();
                    Json(json!({"reference": "repo#7", "title": "Fix", "phase": "working", "watchers": {"count": 1, "watching": true}}))
                }
            }),
        )
}

#[tokio::test]
async fn next_cli_supports_cross_project_and_ticket_watcher_status() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("loopback");
    let endpoint = listener.local_addr().expect("local address").to_string();
    let ticket = report_ticket(listener.local_addr().expect("local address"));
    let t3_key = hex::encode([6; 32]);
    let (requests_tx, mut requests_rx) = tokio::sync::mpsc::unbounded_channel::<(String, String)>();
    let app = watcher_status_router(&t3_key, requests_tx);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let ticket_path = ticket.path().to_path_buf();
    let run = tokio::task::spawn_blocking(move || {
        for selector in ["my-task", "other/repo#7"] {
            let output = Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(["--endpoint", &endpoint, "next", selector])
                .env("NUCLEUS_ENGINE_T3_CALLER_KEY", &t3_key)
                .env("T3CODE_THREAD_ID", "agent-thread")
                .env("T3CODE_DESKTOP_HOST_SCOPE", "desktop")
                .env_remove("NUCLEUS_TICKET")
                .env_remove("NUCLEUS_CONTINUATION_TICKET")
                .output()
                .expect("CLI output");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let ticket_output = Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(["next", "other/repo#7"])
            .env("NUCLEUS_TICKET", &ticket_path)
            .output()
            .expect("ticket CLI output");
        assert!(
            ticket_output.status.success(),
            "{}",
            String::from_utf8_lossy(&ticket_output.stderr)
        );
    });
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("CLI commands completed")
        .expect("CLI process ran");
    server.abort();
    for expected in [
        ("next", "my-task"),
        ("next", "other/repo#7"),
        ("watchers", "other/repo#7"),
        ("ticket-watchers", "other/repo#7"),
    ] {
        assert_eq!(
            requests_rx.recv().await.unwrap(),
            (expected.0.into(), expected.1.into())
        );
    }
}

async fn planning_cli_server() -> (
    tempfile::TempDir,
    tokio::task::JoinHandle<std::io::Result<()>>,
    SocketAddr,
    [u8; 32],
) {
    use nucleus_core::Authority;
    use nucleus_forge::GitHub;
    use nucleus_hosts::T3;
    use nucleus_service::{Controller, Service, router};
    use nucleus_store::{
        EngineSettings, ProjectSettings, Projects, RepositorySettings, SettingsFile,
    };
    use std::collections::BTreeMap;

    let home = tempfile::tempdir().expect("temp home");
    let root = home.path().canonicalize().expect("canonical home");
    let repo_path = root.join("repo");
    fs::create_dir_all(&repo_path).expect("repo dir");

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
                "fixture".into(),
                ProjectSettings {
                    planner_claim: None,
                    claimed_planner_threads: Vec::new(),
                    name: "Fixture".into(),
                    archived: false,
                    archive_event: None,
                    repositories: vec![RepositorySettings {
                        origin: "example/planning-cli".into(),
                        path: repo_path.clone(),
                        base: "main".into(),
                        host_project: Some("fixture-host-project".into()),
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

    let key = [0x43; 32];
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
            credential: key,
            authority: Authority::Operator {
                actor: "fixture-operator".into(),
            },
        }],
    );
    let server = tokio::spawn(async move { axum::serve(listener, api).await });

    (home, server, address, key)
}

async fn planning_cli(
    address: SocketAddr,
    key: [u8; 32],
    args: Vec<String>,
    stdin: Option<String>,
) -> std::process::Output {
    let endpoint = address.to_string();
    let hex_key = hex::encode(key);
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["--endpoint", &endpoint])
        .args(&args)
        .env("NUCLEUS_ENGINE_CONTROL_KEY", hex_key)
        .env_remove("NUCLEUS_ENGINE_T3_CALLER_KEY")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    if let Some(input) = stdin {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .await
            .unwrap();
    }
    timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise the CLI flow from runway setup through activation, gates and edits"
)]
async fn runway_commands_use_the_real_planning_api() {
    const BRIEF: &str = "---\nqueue: {complexity: low}\n---\n# Runway fixture\n";
    let (home, server, address, key) = planning_cli_server().await;
    let run = |args: &[&str], input: Option<&str>| {
        planning_cli(
            address,
            key,
            args.iter().map(|arg| (*arg).to_owned()).collect(),
            input.map(str::to_owned),
        )
    };
    let ok = |out: std::process::Output| -> serde_json::Value {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let held = |out: std::process::Output, gate: &str| {
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(gate) && stderr.contains("--relayed"),
            "{stderr}"
        );
    };

    let runway_file = home.path().join("runway.json");
    fs::write(
        &runway_file,
        r#"[
            {"type":"gate","kind":"ui_check","title":"Visual check"},
            {"type":"phase","title":"Ship","intent":"Release the approved slice"}
        ]"#,
    )
    .unwrap();
    ok(run(
        &[
            "lane.put",
            "fixture",
            "visual",
            "0",
            "Visual",
            "Ship",
            "--runway",
            runway_file.to_str().unwrap(),
        ],
        Some("# Visual"),
    )
    .await);
    let read_visual = ["lane.runway.get", "fixture", "visual"];
    let visual_task = ["task.add", "fixture", "--lane", "visual"];
    assert_eq!(ok(run(&read_visual, None).await)["state"], "ready");
    held(run(&visual_task, Some(BRIEF)).await, "Visual check");
    assert_eq!(
        ok(run(&read_visual, None).await)["state"],
        "waiting_at_gate"
    );
    let untagged = ok(run(&["task.add", "fixture"], Some(BRIEF)).await);
    assert_eq!(untagged["number"], 1);
    let passed = ok(run(
        &[
            "lane.resume",
            "fixture",
            "visual",
            "--relayed",
            "Looks good.",
        ],
        None,
    )
    .await);
    assert_eq!(passed["state"], "running");
    assert_eq!(passed["history"][1]["actor"], "fixture-operator");
    assert_eq!(passed["history"][1]["relayed"], "Looks good.");
    assert_eq!(ok(run(&visual_task, Some(BRIEF)).await)["number"], 2);

    ok(run(
        &["lane.put", "fixture", "delivery", "0", "Delivery", "Ship"],
        Some("# Delivery\n"),
    )
    .await);
    let set_delivery = ["lane.runway.set", "fixture", "delivery"];
    let saved = ok(run(
        &set_delivery,
        Some(
            r#"[
        {"type":"phase","title":"Build","intent":"Ship a slice"},
        {"type":"gate","kind":"decision","title":"Choose direction"}
    ]"#,
        ),
    )
    .await);
    assert_eq!(saved["state"], "ready");
    let delivered = ok(run(&["task.add", "fixture", "--lane", "delivery"], Some(BRIEF)).await);
    assert_eq!(delivered["number"], 3);
    let read_delivery = ["lane.runway.get", "fixture", "delivery"];
    assert_eq!(ok(run(&read_delivery, None).await)["state"], "running");
    assert_eq!(
        ok(run(&["lane.pause", "fixture", "delivery"], None).await)["state"],
        "paused"
    );
    assert_eq!(
        ok(run(&["lane.resume", "fixture", "delivery"], None).await)["state"],
        "running"
    );
    let advanced = ok(run(&["lane.phase.done", "fixture", "delivery"], None).await);
    assert_eq!(advanced["state"], "waiting_at_gate");
    assert_eq!(advanced["items"][0]["status"], "done");
    held(
        run(&["task.add", "fixture", "--lane", "delivery"], Some(BRIEF)).await,
        "Choose direction",
    );

    let edit = json!([
        {"id": advanced["items"][1]["id"], "type":"gate", "kind":"decision", "title":"Choose direction"},
        {"type":"phase","title":"Follow-up","intent":"Apply the decision"}
    ]).to_string();
    let revised = ok(run(&set_delivery, Some(&edit)).await);
    assert_eq!(revised["items"][0], advanced["items"][0]);
    assert_eq!(revised["history"].as_array().unwrap().len(), 2);
    assert_eq!(revised["history"][1]["actor"], "fixture-operator");
    assert_eq!(revised["state"], "waiting_at_gate");

    server.abort();
    let _ = server.await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise the milestone CLI with the stored lifecycle and revision fencing"
)]
async fn milestone_cli_uses_the_real_planning_api() {
    let (_home, server, address, key) = planning_cli_server().await;
    let run = |args: &[&str], input: Option<&str>| {
        planning_cli(
            address,
            key,
            args.iter().map(|arg| (*arg).to_owned()).collect(),
            input.map(str::to_owned),
        )
    };
    let ok = |out: std::process::Output| -> serde_json::Value {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    for lane in ["delivery", "docs", "extra", "qa"] {
        ok(run(
            &["lane.put", "fixture", lane, "0", lane, "Ship"],
            Some("# Lane\n"),
        )
        .await);
    }
    let payload =
        r#"{"id":"ms-1","title":"CLI QA","targetKind":"milestone_qa","reportLaneKey":"qa"}"#;
    let missing_key = run(
        &["milestone.add", "fixture", "--lanes", "delivery,docs"],
        Some(payload),
    )
    .await;
    assert!(!missing_key.status.success());
    assert!(String::from_utf8_lossy(&missing_key.stderr).contains("requestId"));

    let create = [
        "milestone.add",
        "fixture",
        "--lanes",
        "delivery,docs",
        "--request-id",
        "cli-create",
    ];
    let created = ok(run(&create, Some(payload)).await);
    assert_eq!(created["status"], "open");
    assert_eq!(created["revision"], 1);
    assert_eq!(created["members"].as_array().unwrap().len(), 2);
    let list = ok(run(&["milestone.list", "fixture"], None).await);
    assert_eq!(list.as_array().unwrap().len(), 1);

    let add = ["milestone.lanes", "add", "fixture", "ms-1", "1", "extra"];
    let attached = ok(run(&add, None).await);
    assert_eq!(attached["revision"], 2);
    let stale = run(
        &[
            "milestone.lanes",
            "remove",
            "fixture",
            "ms-1",
            "1",
            "docs",
            "--reason",
            "Deferred",
        ],
        None,
    )
    .await;
    assert!(!stale.status.success());
    assert!(
        String::from_utf8_lossy(&stale.stderr).contains("current revision is 2"),
        "{stale:?}"
    );
    let remove = [
        "milestone.lanes",
        "remove",
        "fixture",
        "ms-1",
        "2",
        "docs",
        "--reason",
        "Deferred",
    ];
    let removed = ok(run(&remove, None).await);
    assert_eq!(removed["revision"], 3);
    for args in [&add[..], &remove[..]] {
        let stale = run(args, None).await;
        assert!(!stale.status.success());
        assert!(String::from_utf8_lossy(&stale.stderr).contains("current revision is 3"));
    }

    for lane in ["delivery", "extra"] {
        ok(run(
            &["lane.status", "fixture", lane, "done", "--note", "Complete"],
            None,
        )
        .await);
    }
    let qa = ok(run(&["milestone.get", "fixture", "ms-1"], None).await);
    assert_eq!(qa["status"], "qa");
    let replay = ok(run(&create, Some(payload)).await);
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["id"], created["id"]);
    assert_eq!(replay["revision"], qa["revision"]);

    let another = ok(run(&["milestone.add", "fixture"], Some(
        r#"{"id":"ms-2","title":"Next milestone","targetKind":"release","reportLaneKey":"qa","lanes":["docs"],"requestId":"cli-next"}"#
    )).await);
    assert_eq!(another["status"], "open");
    let cancelled = ok(run(
        &[
            "milestone.cancel",
            "fixture",
            "ms-2",
            "1",
            "--reason",
            "Superseded",
        ],
        None,
    )
    .await);
    assert_eq!(cancelled["status"], "cancelled");

    server.abort();
    let _ = server.await;
}

#[test]
fn removed_commands_fail_in_clap_and_help_hides_operator_commands() {
    // One removed command proves the path: every removed verb now fails in clap.
    let output = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .arg("complete")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("unrecognized subcommand"), "{stderr}");

    let help = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .arg("--help")
        .output()
        .unwrap();
    let all = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["help", "--all"])
        .output()
        .unwrap();
    assert!(help.status.success());
    assert!(
        all.status.success(),
        "{}",
        String::from_utf8_lossy(&all.stderr)
    );
    let help = String::from_utf8(help.stdout).unwrap();
    let all = String::from_utf8(all.stdout).unwrap();
    for command in [
        "acp",
        "mcp",
        "ensure",
        "configure",
        "serve",
        "t3",
        "bind-acp",
    ] {
        assert!(
            !help
                .lines()
                .any(|line| line.split_whitespace().next() == Some(command))
        );
        assert!(
            all.lines()
                .any(|line| line.split_whitespace().next() == Some(command)),
            "missing {command}"
        );
    }
    for command in [
        "projects.get",
        "project.remove",
        "dispatch.set",
        "hosts.get",
        "storage.set",
        "board.revoke",
        "profiles.pause",
        "mcp.token.create",
    ] {
        assert!(
            !help
                .lines()
                .any(|line| line.split_whitespace().next() == Some(command)),
            "operator command {command} shows in --help"
        );
        assert!(
            all.lines()
                .any(|line| line.split_whitespace().next() == Some(command)),
            "missing operator command {command} in help --all"
        );
    }
    assert!(help.contains("nucleus help --all"));
}

#[tokio::test]
async fn consolidated_cli_sends_commands_and_requires_relay_for_operator_hold() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/v1/tasks/{task}/commands",
        post(move |Json(body): Json<serde_json::Value>| {
            let tx = tx.clone();
            async move {
                tx.send(body).unwrap();
                Json(json!({"ok":true}))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    for args in [
        vec!["done", "fixture", "--reason", "finished"],
        vec![
            "done",
            "fixture",
            "--reason",
            "accepted",
            "--version",
            "4",
            "--lane",
            "qa",
            "--artifact-version",
            "2",
            "--digest",
            "abc",
        ],
        vec![
            "set-dependencies",
            "fixture",
            "--version",
            "4",
            "--reason",
            "wait",
            "other#1",
        ],
        vec![
            "release",
            "fixture",
            "--version",
            "4",
            "--hold-id",
            "hold",
            "--reason",
            "asked",
            "--relayed",
            "release it",
        ],
    ] {
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(["--endpoint", &endpoint])
            .args(args)
            .env("NUCLEUS_ENGINE_CONTROL_KEY", hex::encode([1; 32]))
            .env_remove("NUCLEUS_ENGINE_T3_CALLER_KEY")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(
        rx.recv().await.unwrap(),
        json!({"done":{"reason":"finished"}})
    );
    assert_eq!(
        rx.recv().await.unwrap(),
        json!({"done":{"version":4,"artifact":{"key":"qa","version":2,"digest":"abc"},"reason":"accepted"}})
    );
    assert_eq!(
        rx.recv().await.unwrap(),
        json!({"set_dependencies":{"version":4,"depends_on":["other#1"],"reason":"wait"}})
    );
    assert_eq!(
        rx.recv().await.unwrap(),
        json!({"release":{"version":4,"holdId":"hold","reason":"asked","relayed":"release it"}})
    );
    let refusal = tokio::process::Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args([
            "release",
            "fixture",
            "--version",
            "4",
            "--hold-id",
            "hold",
            "--reason",
            "asked",
        ])
        .output()
        .await
        .unwrap();
    assert!(!refusal.status.success());
    server.abort();
    let _ = server.await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end CLI coverage for one-call lane authoring, promotion, reportLane and author-model flags"
)]
async fn cleanup_c3_cli_covers_lane_put_item_promote_report_lane_and_author_models() {
    let (home, server, address, key) = planning_cli_server().await;
    let run = |args: &[&str], input: Option<&str>| {
        planning_cli(
            address,
            key,
            args.iter().map(|arg| (*arg).to_owned()).collect(),
            input.map(str::to_owned),
        )
    };
    let ok = |out: std::process::Output| -> serde_json::Value {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // 1. One-call lane creation with horizon, done-when, status-note, runway, and no plan version.
    let runway_file = home.path().join("c3-runway.json");
    fs::write(
        &runway_file,
        r#"[{"type":"phase","title":"Wave 1","intent":"Ship C3"}]"#,
    )
    .unwrap();
    let created = ok(run(
        &[
            "lane.put",
            "fixture",
            "c3",
            "0",
            "Cleanup C3",
            "Streamline authoring",
            "--horizon",
            "next",
            "--done-when",
            "CLI and admission pass",
            "--status-note",
            "Initial",
            "--runway",
            runway_file.to_str().unwrap(),
        ],
        Some("# Cleanup C3"),
    )
    .await);
    assert_eq!(created["version"], 1);

    // Partial update preserves horizon and doneWhen while updating statusNote.
    let updated = ok(run(
        &[
            "lane.put",
            "fixture",
            "c3",
            "1",
            "Cleanup C3",
            "Streamline authoring",
            "--status-note",
            "In progress",
        ],
        Some("# Cleanup C3 v2"),
    )
    .await);
    assert_eq!(updated["version"], 2);
    let plan = ok(run(&["plan.get", "fixture"], None).await);
    assert_eq!(plan["version"], 2);
    assert_eq!(
        plan["lanes"][0],
        json!({
            "key": "c3",
            "horizon": "next",
            "doneWhen": "CLI and admission pass",
            "statusNote": "In progress"
        })
    );
    assert_eq!(
        ok(run(&["lane.runway.get", "fixture", "c3"], None).await)["state"],
        "ready"
    );

    // 2. One-call item.promote --lane X --complexity C for both leads and papercuts.
    let lead = ok(run(
        &["item.add", "fixture", "lead", "Lead work"],
        Some("Implement lead via CLI."),
    )
    .await);
    let lead_id = lead["id"].as_str().unwrap();
    let promoted_lead = ok(run(
        &[
            "item.promote",
            "fixture",
            lead_id,
            "--lane",
            "c3",
            "--complexity",
            "medium",
        ],
        None,
    )
    .await);
    let lead_task_id = promoted_lead["identity"]["id"].as_str().unwrap();
    let lead_task = ok(run(&["task", lead_task_id], None).await);
    assert!(
        lead_task["brief"]["text"]
            .as_str()
            .unwrap()
            .contains("complexity: medium")
    );
    assert_eq!(
        ok(run(&["lane.runway.get", "fixture", "c3"], None).await)["state"],
        "running"
    );

    let papercut = ok(run(
        &["item.add", "fixture", "papercut", "Papercut work"],
        Some("Fix papercut via CLI."),
    )
    .await);
    let papercut_id = papercut["id"].as_str().unwrap();
    let promoted_cut = ok(run(
        &[
            "item.promote",
            "fixture",
            papercut_id,
            "--lane",
            "c3",
            "--complexity",
            "low",
        ],
        None,
    )
    .await);
    let cut_task_id = promoted_cut["identity"]["id"].as_str().unwrap();
    let cut_task = ok(run(&["task", cut_task_id], None).await);
    assert!(
        cut_task["brief"]["text"]
            .as_str()
            .unwrap()
            .contains("complexity: low")
    );

    // 3. reportLane implies reportOnly (refusing explicit reportOnly: false and requiring the named lane).
    let explicit_false = run(
        &["task.add", "fixture"],
        Some("---\nqueue:\n  complexity: low\n  reportOnly: false\n  reportLane: qa\n---\nVerify."),
    )
    .await;
    assert!(!explicit_false.status.success());
    assert!(
        String::from_utf8_lossy(&explicit_false.stderr).contains("requires queue.reportOnly: true")
    );
    let missing_lane = run(
        &["task.add", "fixture"],
        Some("---\nqueue:\n  complexity: low\n  reportLane: missing-qa\n---\nVerify."),
    )
    .await;
    assert!(!missing_lane.status.success());
    assert!(String::from_utf8_lossy(&missing_lane.stderr).contains("missing-qa"));

    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn declare_author_models_cli_uses_repeated_flags() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/v1/tasks/{task}/commands",
        post(move |Json(body): Json<serde_json::Value>| {
            let tx = tx.clone();
            async move {
                tx.send(body).unwrap();
                Json(json!({"ok":true}))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    for args in [
        vec![
            "declare-author-models",
            "fixture#1",
            "--author-model",
            "anthropic/claude-sonnet-4",
            "--author-model",
            "openai/gpt-5",
        ],
        vec![
            "declare-author-models",
            "fixture#1",
            "--author-model",
            "google/gemini-2.5-pro",
            "--relayed",
            "Used Gemini 2.5 Pro",
        ],
    ] {
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(["--endpoint", &endpoint])
            .args(args)
            .env("NUCLEUS_ENGINE_CONTROL_KEY", hex::encode([1; 32]))
            .env_remove("NUCLEUS_ENGINE_T3_CALLER_KEY")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(
        rx.recv().await.unwrap(),
        json!({"declareAuthorModels":["anthropic/claude-sonnet-4","openai/gpt-5"],"relayed":null})
    );
    assert_eq!(
        rx.recv().await.unwrap(),
        json!({"declareAuthorModels":["google/gemini-2.5-pro"],"relayed":"Used Gemini 2.5 Pro"})
    );

    server.abort();
    let _ = server.await;
}

#[test]
fn a_run_ticket_refused_for_a_planner_command_names_the_commands_it_can_use() {
    let ticket = report_ticket("127.0.0.1:9".parse().unwrap());
    let output = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["tell", "Fixture", "hello"])
        .env("NUCLEUS_TICKET", ticket.path())
        .env_remove("NUCLEUS_CONTINUATION_TICKET")
        .env_remove("NUCLEUS_ENGINE_CONTROL_KEY")
        .env_remove("NUCLEUS_ENGINE_T3_CALLER_KEY")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "use report, worker-notice, papercut, stage-report, next, watch, unwatch, lane.get, lane.put",
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("NUCLEUS_ENGINE_CONTROL_KEY"), "{stderr}");
}

#[test]
fn a_role_shell_without_a_ticket_variable_still_names_the_run_ticket_commands() {
    let output = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["tell", "Fixture", "hello"])
        .env_remove("NUCLEUS_TICKET")
        .env_remove("NUCLEUS_CONTINUATION_TICKET")
        .env_remove("NUCLEUS_ENGINE_CONTROL_KEY")
        .env_remove("NUCLEUS_ENGINE_T3_CALLER_KEY")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("set NUCLEUS_ENGINE_CONTROL_KEY"),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "use report, worker-notice, papercut, stage-report, next, watch, unwatch, lane.get, lane.put",
        ),
        "{stderr}"
    );
}

#[test]
fn report_help_documents_each_accepted_body() {
    let output = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["report", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    for shape in [
        "work",
        "review",
        "report_ready",
        "question",
        "blocked",
        "error",
    ] {
        assert!(
            help.contains(&format!("{{\"{shape}\":{{")),
            "{shape} missing from\n{help}"
        );
    }
}

#[tokio::test]
async fn item_cli_versions_reach_the_real_optimistic_guard() {
    let (_home, server, address, key) = planning_cli_server().await;
    let run = |args: Vec<String>, stdin: Option<&str>| {
        planning_cli(address, key, args, stdin.map(str::to_owned))
    };
    let added = run(
        vec![
            "item.add".into(),
            "fixture".into(),
            "papercut".into(),
            "Original".into(),
        ],
        Some("Original body"),
    )
    .await;
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let item: serde_json::Value = serde_json::from_slice(&added.stdout).unwrap();
    let id = item["id"].as_str().unwrap();
    let history: serde_json::Value = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!(
            "http://{address}/v1/planning/fixture/history/item/{id}"
        ))
        .bearer_auth(hex::encode(key))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let version = history.as_array().unwrap().last().unwrap()["sequence"]
        .as_i64()
        .unwrap();
    let edit = |v: i64| {
        vec![
            "item.edit".into(),
            "fixture".into(),
            id.into(),
            "Updated".into(),
            "--version".into(),
            v.to_string(),
        ]
    };
    let saved = run(edit(version), Some("Updated body")).await;
    assert!(
        saved.status.success(),
        "{}",
        String::from_utf8_lossy(&saved.stderr)
    );
    let saved: serde_json::Value = serde_json::from_slice(&saved.stdout).unwrap();
    let new_version = saved["version"].as_i64().unwrap();
    assert!(new_version > version);
    let stale = run(edit(version), Some("Stale body")).await;
    assert!(!stale.status.success());
    let stale_drop = run(
        vec![
            "item.drop".into(),
            "fixture".into(),
            id.into(),
            "--version".into(),
            version.to_string(),
        ],
        None,
    )
    .await;
    assert!(!stale_drop.status.success());
    let drop = run(
        vec![
            "item.drop".into(),
            "fixture".into(),
            id.into(),
            "--version".into(),
            new_version.to_string(),
        ],
        None,
    )
    .await;
    assert!(
        drop.status.success(),
        "{}",
        String::from_utf8_lossy(&drop.stderr)
    );
    server.abort();
}

#[tokio::test]
async fn lane_put_refuses_empty_stdin_and_lane_get_reads_versions_and_not_retained() {
    let (_home, server, address, key) = planning_cli_server().await;
    let run = |args: &[&str], input: Option<&str>| {
        planning_cli(
            address,
            key,
            args.iter().map(|arg| (*arg).to_owned()).collect(),
            input.map(str::to_owned),
        )
    };
    let ok = |out: std::process::Output| -> serde_json::Value {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let empty = run(
        &["lane.put", "fixture", "notes", "0", "Notes", "Track"],
        Some(""),
    )
    .await;
    assert!(!empty.status.success());
    let stderr = String::from_utf8_lossy(&empty.stderr);
    assert!(
        stderr.contains("empty") && stderr.contains("nothing changed"),
        "unexpected error: {stderr}"
    );

    let v1 = ok(run(
        &["lane.put", "fixture", "notes", "0", "Notes", "Track"],
        Some("# Notes v1\n"),
    )
    .await);
    assert_eq!(v1["version"], 1);

    let whitespace = run(
        &["lane.put", "fixture", "notes", "1", "Notes", "Track"],
        Some("   \n\t "),
    )
    .await;
    assert!(!whitespace.status.success());
    assert!(String::from_utf8_lossy(&whitespace.stderr).contains("nothing changed"));

    let v2 = ok(run(
        &["lane.put", "fixture", "notes", "1", "Notes", "Track"],
        Some("# Notes v2\nlonger"),
    )
    .await);
    let v3 = ok(run(
        &["lane.put", "fixture", "notes", "2", "Notes", "Track"],
        Some("# Notes v3\neven longer text"),
    )
    .await);
    assert_eq!(v2["version"], 2);
    assert_eq!(v3["version"], 3);

    let current = ok(run(&["lane.get", "fixture", "notes"], None).await);
    assert_eq!(current, v3);
    for (version, expected) in [(1, &v1), (2, &v2), (3, &v3)] {
        let fetched = ok(run(
            &[
                "lane.get",
                "fixture",
                "notes",
                "--version",
                &version.to_string(),
            ],
            None,
        )
        .await);
        assert_eq!(&fetched, expected);
    }

    let versions = ok(run(&["lane.get", "fixture", "notes", "--versions"], None).await);
    let rows = versions.as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["version"], 3);
    assert_eq!(
        rows[0]["documentBytes"],
        "# Notes v3\neven longer text".len()
    );
    assert!(rows[0]["atMs"].is_i64());
    assert!(rows[0]["actor"].is_string());
    assert_eq!(rows[2]["version"], 1);
    assert_eq!(rows[2]["documentBytes"], "# Notes v1\n".len());

    let not_retained = run(&["lane.get", "fixture", "notes", "--version", "99"], None).await;
    assert!(!not_retained.status.success());
    let stderr = String::from_utf8_lossy(&not_retained.stderr);
    assert!(
        stderr.contains("not retained"),
        "expected not retained error, got: {stderr}"
    );

    let missing = run(&["lane.get", "fixture", "unknown", "--version", "1"], None).await;
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("not found"));

    server.abort();
}
