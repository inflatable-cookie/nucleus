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
            Json(json!({"accepted": true}))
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
        json!({"accepted": true})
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
async fn promote_and_demote_cli_commands_send_versioned_task_commands() {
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
            [
                "--endpoint",
                &endpoint,
                "promote",
                "fixture#7",
                "--version",
                "3",
            ],
            [
                "--endpoint",
                &endpoint,
                "demote",
                "fixture#7",
                "--version",
                "4",
            ],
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
        ("fixture#7".into(), json!({"promote": 3}))
    );
    assert_eq!(
        sent_rx.recv().await.unwrap(),
        ("fixture#7".into(), json!({"demote": 4}))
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

#[test]
fn the_former_volume_pin_flags_are_refused_without_changing_the_profile() {
    let directory = tempfile::tempdir().expect("fixture home");
    let home = directory.path().canonicalize().expect("canonical home");
    let configure = |flags: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(["configure", "--enable", "--home"])
            .arg(&home)
            .args(flags)
            .output()
            .expect("configure")
    };
    assert!(configure(&[]).status.success());
    let stored = fs::read(home.join("state/engine.json")).expect("saved settings");
    for flags in [
        &["--clear-legacy-volume"][..],
        &["--volume", "/fixture/volume"],
    ] {
        let refused = configure(flags);
        assert_eq!(refused.status.code(), Some(2));
        let error = String::from_utf8_lossy(&refused.stderr);
        assert!(error.contains(flags[0]), "{error}");
        assert_eq!(fs::read(home.join("state/engine.json")).unwrap(), stored);
    }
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

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise the full milestone CLI lifecycle against loopback HTTP routes"
)]
async fn milestone_cli_commands_drive_the_milestone_http_routes() {
    use axum::routing::delete;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();
    let state = Arc::new(tokio::sync::Mutex::new(json!({
        "id": "ms-1",
        "revision": 1,
        "title": "Round 10",
        "scope": "Cut 1",
        "targetKind": "milestone_qa",
        "reportLaneKey": "qa",
        "status": "draft",
        "members": []
    })));
    let app = Router::new()
        .route(
            "/v1/projects/fixture/milestones",
            get({
                let state = Arc::clone(&state);
                move || {
                    let state = Arc::clone(&state);
                    async move { Json(json!([state.lock().await.clone()])) }
                }
            })
            .post({
                let state = Arc::clone(&state);
                move |Json(body): Json<serde_json::Value>| {
                    let state = Arc::clone(&state);
                    async move {
                        assert_eq!(body["title"], "Round 10");
                        (StatusCode::CREATED, Json(state.lock().await.clone()))
                    }
                }
            }),
        )
        .route(
            "/v1/projects/fixture/milestones/ms-1",
            get({
                let state = Arc::clone(&state);
                move || {
                    let state = Arc::clone(&state);
                    async move { Json(state.lock().await.clone()) }
                }
            })
            .put({
                let state = Arc::clone(&state);
                move |Json(body): Json<serde_json::Value>| {
                    let state = Arc::clone(&state);
                    async move {
                        assert_eq!(body["revision"], 1);
                        let mut value = state.lock().await;
                        value["revision"] = json!(2);
                        value["title"] = body["title"].clone();
                        Json(value.clone())
                    }
                }
            }),
        )
        .route(
            "/v1/projects/fixture/milestones/ms-1/lanes",
            post({
                let state = Arc::clone(&state);
                move |Json(body): Json<serde_json::Value>| {
                    let state = Arc::clone(&state);
                    async move {
                        assert_eq!(body["revision"], 2);
                        assert_eq!(body["lane"], "delivery");
                        let mut value = state.lock().await;
                        value["revision"] = json!(3);
                        value["members"] = json!([{"laneKey":"delivery","state":"active"}]);
                        Json(value.clone())
                    }
                }
            }),
        )
        .route(
            "/v1/projects/fixture/milestones/ms-1/lanes/delivery",
            delete({
                let state = Arc::clone(&state);
                move |Json(body): Json<serde_json::Value>| {
                    let state = Arc::clone(&state);
                    async move {
                        assert_eq!(body["revision"], 5);
                        assert_eq!(body["reason"], "Deferred");
                        let mut value = state.lock().await;
                        value["revision"] = json!(6);
                        value["members"] = json!([{"laneKey":"delivery","state":"ended"}]);
                        Json(value.clone())
                    }
                }
            }),
        )
        .route(
            "/v1/projects/fixture/milestones/ms-1/activate",
            post({
                let state = Arc::clone(&state);
                move |Json(body): Json<serde_json::Value>| {
                    let state = Arc::clone(&state);
                    async move {
                        assert_eq!(body["revision"], 3);
                        let mut value = state.lock().await;
                        value["revision"] = json!(4);
                        value["status"] = json!("open");
                        Json(value.clone())
                    }
                }
            }),
        )
        .route(
            "/v1/projects/fixture/milestones/ms-1/reopen",
            post({
                let state = Arc::clone(&state);
                move |Json(body): Json<serde_json::Value>| {
                    let state = Arc::clone(&state);
                    async move {
                        assert_eq!(body["revision"], 4);
                        assert_eq!(body["reason"], "Remove lane");
                        let mut value = state.lock().await;
                        value["revision"] = json!(5);
                        value["status"] = json!("draft");
                        Json(value.clone())
                    }
                }
            }),
        )
        .route(
            "/v1/projects/fixture/milestones/ms-1/cancel",
            post({
                let state = Arc::clone(&state);
                move |Json(body): Json<serde_json::Value>| {
                    let state = Arc::clone(&state);
                    async move {
                        assert_eq!(body["revision"], 6);
                        assert_eq!(body["reason"], "Done");
                        let mut value = state.lock().await;
                        value["revision"] = json!(7);
                        value["status"] = json!("cancelled");
                        Json(value.clone())
                    }
                }
            }),
        )
        .route(
            "/v1/projects/fixture/milestones/ms-1/close",
            post({
                let state = Arc::clone(&state);
                move |Json(body): Json<serde_json::Value>| {
                    let state = Arc::clone(&state);
                    async move {
                        assert_eq!(body["revision"], 7);
                        assert_eq!(body["outcome"], "release_approved");
                        assert_eq!(body["reason"], "Approved in chat");
                        assert_eq!(body["relayed"], "Ship it");
                        assert_eq!(body["requestId"], "loopback-close-1");
                        let mut value = state.lock().await;
                        value["revision"] = json!(8);
                        value["status"] = json!("settled");
                        value["outcome"] = json!("release_approved");
                        Json(value.clone())
                    }
                }
            }),
        )
        .route(
            "/v1/projects/fixture/milestones/wakeups",
            get(|| async {
                Json(json!([{"id": "mw-1", "transition": "milestone_checkin_raised"}]))
            }),
        )
        .route(
            "/v1/projects/fixture/milestones/wakeups/mw-1/acknowledge",
            post(|| async { Json(json!({"id": "mw-1"})) }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let run = |args: Vec<&'static str>, stdin: Option<&'static str>| {
        let endpoint = endpoint.clone();
        async move {
            let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(["--endpoint", &endpoint])
                .args(args)
                .env("NUCLEUS_ENGINE_CONTROL_KEY", hex::encode([1; 32]))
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
            let output = timeout(Duration::from_secs(10), child.wait_with_output())
                .await
                .unwrap()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
        }
    };
    let created = run(
        vec!["milestone.add", "fixture", "--request-id", "loopback-add-1"],
        Some(r#"{"title":"Round 10","scope":"Cut 1","targetKind":"milestone_qa","reportLaneKey":"qa"}"#),
    )
    .await;
    assert_eq!(created["revision"], 1);
    let listed = run(vec!["milestone.list", "fixture"], None).await;
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let edited = run(
        vec!["milestone.edit", "fixture", "ms-1", "1"],
        Some(r#"{"title":"Round 10 Edited","scope":"Cut 1","targetKind":"milestone_qa","reportLaneKey":"qa"}"#),
    )
    .await;
    assert_eq!(edited["revision"], 2);
    let added = run(
        vec!["milestone.lane.add", "fixture", "ms-1", "2", "delivery"],
        None,
    )
    .await;
    assert_eq!(added["revision"], 3);
    let activated = run(vec!["milestone.activate", "fixture", "ms-1", "3"], None).await;
    assert_eq!(activated["status"], "open");
    let reopened = run(
        vec![
            "milestone.reopen",
            "fixture",
            "ms-1",
            "4",
            "--reason",
            "Remove lane",
        ],
        None,
    )
    .await;
    assert_eq!(reopened["status"], "draft");
    let removed = run(
        vec![
            "milestone.lane.remove",
            "fixture",
            "ms-1",
            "5",
            "delivery",
            "--reason",
            "Deferred",
        ],
        None,
    )
    .await;
    assert_eq!(removed["revision"], 6);
    let cancelled = run(
        vec![
            "milestone.cancel",
            "fixture",
            "ms-1",
            "6",
            "--reason",
            "Done",
        ],
        None,
    )
    .await;
    assert_eq!(cancelled["status"], "cancelled");
    let fetched = run(vec!["milestone.get", "fixture", "ms-1"], None).await;
    assert_eq!(fetched["revision"], 7);
    let wakeups = run(vec!["milestone.wakeups", "fixture"], None).await;
    assert_eq!(wakeups[0]["id"], "mw-1");
    let acked = run(
        vec!["milestone.wakeup.acknowledge", "fixture", "mw-1"],
        None,
    )
    .await;
    assert_eq!(acked["id"], "mw-1");
    let closed = run(
        vec![
            "milestone.close",
            "fixture",
            "ms-1",
            "7",
            "--outcome",
            "release_approved",
            "--reason",
            "Approved in chat",
            "--relayed",
            "Ship it",
            "--request-id",
            "loopback-close-1",
        ],
        None,
    )
    .await;
    assert_eq!(closed["status"], "settled");
    assert_eq!(closed["outcome"], "release_approved");
    server.abort();
    let _ = server.await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise stale revision conflicts, fallback revision reporting, and --request-id replay"
)]
async fn milestone_cli_reports_stale_revision_conflicts_and_replays_write_receipts() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();
    let app = Router::new()
        .route(
            "/v1/projects/fixture/milestones/ms-1",
            axum::routing::put(|Json(body): Json<serde_json::Value>| async move {
                match (body["revision"].as_i64(), body["requestId"].as_str()) {
                    (Some(1), Some("req-edit-replay")) => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "ms-1",
                            "revision": 2,
                            "title": body["title"],
                            "scope": body["scope"],
                            "targetKind": body["targetKind"],
                            "reportLaneKey": body["reportLaneKey"],
                            "status": "draft",
                            "members": [],
                            "receipt": {
                                "receiptId": "msrec-1",
                                "requestId": "req-edit-replay",
                                "milestoneId": "ms-1",
                                "operation": "edit",
                                "expectedRevision": 1,
                                "revision": 2,
                                "actor": "controller",
                                "recordedAt": 100,
                                "replayed": true
                            }
                        })),
                    ),
                    _ => (
                        StatusCode::CONFLICT,
                        Json(json!({
                            "error": "milestone changed; current revision is 3",
                            "currentRevision": 3
                        })),
                    ),
                }
            }),
        )
        .route(
            "/v1/projects/fixture/milestones/ms-1/activate",
            post(|Json(_body): Json<serde_json::Value>| async move {
                (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "milestone changed",
                        "currentRevision": 3
                    })),
                )
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let run_raw = |args: Vec<&'static str>, stdin: Option<&'static str>| {
        let endpoint = endpoint.clone();
        async move {
            let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(["--endpoint", &endpoint])
                .args(args)
                .env("NUCLEUS_ENGINE_CONTROL_KEY", hex::encode([1; 32]))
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
    };

    // Stale revision edit must fail non-zero and surface the current revision.
    let stale_edit = run_raw(
        vec!["milestone.edit", "fixture", "ms-1", "1"],
        Some(
            r#"{"title":"Stale","scope":"Cut 1","targetKind":"milestone_qa","reportLaneKey":"qa"}"#,
        ),
    )
    .await;
    assert!(!stale_edit.status.success());
    let stale_edit_err = String::from_utf8_lossy(&stale_edit.stderr);
    assert!(
        stale_edit_err.contains("current revision is 3"),
        "expected current revision in CLI stderr, got: {stale_edit_err}"
    );

    // Fallback when error text omits the number still surfaces currentRevision.
    let stale_activate = run_raw(vec!["milestone.activate", "fixture", "ms-1", "1"], None).await;
    assert!(!stale_activate.status.success());
    let stale_activate_err = String::from_utf8_lossy(&stale_activate.stderr);
    assert!(
        stale_activate_err.contains("current revision: 3"),
        "expected currentRevision fallback in CLI stderr, got: {stale_activate_err}"
    );

    // Replaying with --request-id succeeds and exposes the durable replayed receipt.
    let replayed = run_raw(
        vec![
            "milestone.edit",
            "fixture",
            "ms-1",
            "1",
            "--request-id",
            "req-edit-replay",
        ],
        Some(r#"{"title":"Recovered","scope":"Cut 1","targetKind":"milestone_qa","reportLaneKey":"qa"}"#),
    )
    .await;
    assert!(
        replayed.status.success(),
        "{}",
        String::from_utf8_lossy(&replayed.stderr)
    );
    let replayed_json: serde_json::Value = serde_json::from_slice(&replayed.stdout).unwrap();
    assert_eq!(replayed_json["revision"], 2);
    assert_eq!(replayed_json["receipt"]["receiptId"], "msrec-1");
    assert_eq!(replayed_json["receipt"]["requestId"], "req-edit-replay");
    assert_eq!(replayed_json["receipt"]["replayed"], true);

    server.abort();
    let _ = server.await;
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
    held(
        run(&["lane.resume", "fixture", "visual"], None).await,
        "Visual check",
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
        Some(""),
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
    reason = "exercise unkeyed and keyed CLI milestone retries plus stale conflict against real Service"
)]
async fn milestone_cli_unkeyed_and_keyed_retries_replay_against_real_service() {
    let (_home, server, address, key) = planning_cli_server().await;
    let run_cli = |args, stdin| planning_cli(address, key, args, stdin);

    for lane in ["qa", "delivery"] {
        let out = run_cli(
            vec![
                "lane.put".into(),
                "fixture".into(),
                lane.into(),
                "0".into(),
                lane.into(),
                "Ship".into(),
            ],
            Some(String::new()),
        )
        .await;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 1. milestone.add without requestId fails closed cleanly without creating a milestone.
    let add_payload = r#"{"title":"CLI Create","scope":"Lost create","targetKind":"milestone_qa","reportLaneKey":"qa"}"#;
    let missing_key = run_cli(
        vec!["milestone.add".into(), "fixture".into()],
        Some(add_payload.into()),
    )
    .await;
    assert!(!missing_key.status.success());
    assert!(String::from_utf8_lossy(&missing_key.stderr).contains("requestId"));

    // Distinct identical creates with different --request-id create two separate milestones, and
    // retrying the first requestId after subsequent edits or cancellation still replays its receipt.
    let first_add = run_cli(
        vec![
            "milestone.add".into(),
            "fixture".into(),
            "--request-id".into(),
            "cli-create-a".into(),
        ],
        Some(add_payload.into()),
    )
    .await;
    assert!(
        first_add.status.success(),
        "{}",
        String::from_utf8_lossy(&first_add.stderr)
    );
    let first_json: serde_json::Value = serde_json::from_slice(&first_add.stdout).unwrap();
    let id = first_json["id"].as_str().unwrap().to_owned();
    assert_eq!(first_json["receipt"]["replayed"], false);

    let second_add = run_cli(
        vec![
            "milestone.add".into(),
            "fixture".into(),
            "--request-id".into(),
            "cli-create-b".into(),
        ],
        Some(add_payload.into()),
    )
    .await;
    assert!(
        second_add.status.success(),
        "{}",
        String::from_utf8_lossy(&second_add.stderr)
    );
    let second_json: serde_json::Value = serde_json::from_slice(&second_add.stdout).unwrap();
    assert_ne!(second_json["id"].as_str().unwrap(), id);

    let listed = run_cli(vec!["milestone.list".into(), "fixture".into()], None).await;
    assert!(listed.status.success());
    let listed_json: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed_json.as_array().unwrap().len(), 2);

    // 2. Unkeyed edit at rev 1 -> subsequent lane attach bumps to rev 3 -> unkeyed edit retry
    // recovers rev-2 result, while competing stale edit at rev 1 fails reporting rev 3.
    let edit_v2 = r#"{"title":"CLI V2","scope":"Unkeyed edit","targetKind":"milestone_qa","reportLaneKey":"qa"}"#;
    let first_edit = run_cli(
        vec![
            "milestone.edit".into(),
            "fixture".into(),
            id.clone(),
            "1".into(),
        ],
        Some(edit_v2.into()),
    )
    .await;
    assert!(
        first_edit.status.success(),
        "{}",
        String::from_utf8_lossy(&first_edit.stderr)
    );
    let first_edit_json: serde_json::Value = serde_json::from_slice(&first_edit.stdout).unwrap();
    assert_eq!(first_edit_json["revision"], 2);

    let attached = run_cli(
        vec![
            "milestone.lane.add".into(),
            "fixture".into(),
            id.clone(),
            "2".into(),
            "qa".into(),
        ],
        None,
    )
    .await;
    assert!(
        attached.status.success(),
        "{}",
        String::from_utf8_lossy(&attached.stderr)
    );

    let retry_edit = run_cli(
        vec![
            "milestone.edit".into(),
            "fixture".into(),
            id.clone(),
            "1".into(),
        ],
        Some(edit_v2.into()),
    )
    .await;
    assert!(
        retry_edit.status.success(),
        "{}",
        String::from_utf8_lossy(&retry_edit.stderr)
    );
    let retry_edit_json: serde_json::Value = serde_json::from_slice(&retry_edit.stdout).unwrap();
    assert_eq!(retry_edit_json["revision"], 2);
    assert_eq!(retry_edit_json["receipt"]["replayed"], true);
    assert_eq!(
        retry_edit_json["receipt"]["receiptId"],
        first_edit_json["receipt"]["receiptId"]
    );

    let stale_competing = run_cli(
        vec![
            "milestone.edit".into(),
            "fixture".into(),
            id.clone(),
            "1".into(),
        ],
        Some(r#"{"title":"CLI Competing Stale","scope":"Fail","targetKind":"checkpoint"}"#.into()),
    )
    .await;
    assert!(!stale_competing.status.success());
    let stale_err = String::from_utf8_lossy(&stale_competing.stderr);
    assert!(
        stale_err.contains("current revision is 3"),
        "expected current revision in CLI stderr, got: {stale_err}"
    );

    // 3. Keyed --request-id edit replays cleanly as well.
    let keyed = run_cli(
        vec![
            "milestone.edit".into(),
            "fixture".into(),
            id.clone(),
            "3".into(),
            "--request-id".into(),
            "cli-keyed-4".into(),
        ],
        Some(
            r#"{"title":"CLI Keyed V4","scope":"Done","targetKind":"milestone_qa","reportLaneKey":"qa"}"#
                .into(),
        ),
    )
    .await;
    assert!(
        keyed.status.success(),
        "{}",
        String::from_utf8_lossy(&keyed.stderr)
    );
    let keyed_json: serde_json::Value = serde_json::from_slice(&keyed.stdout).unwrap();
    assert_eq!(keyed_json["revision"], 4);
    assert_eq!(keyed_json["receipt"]["replayed"], false);

    let keyed_replay = run_cli(
        vec![
            "milestone.edit".into(),
            "fixture".into(),
            id.clone(),
            "3".into(),
            "--request-id".into(),
            "cli-keyed-4".into(),
        ],
        Some(
            r#"{"title":"CLI Keyed V4","scope":"Done","targetKind":"milestone_qa","reportLaneKey":"qa"}"#
                .into(),
        ),
    )
    .await;
    assert!(
        keyed_replay.status.success(),
        "{}",
        String::from_utf8_lossy(&keyed_replay.stderr)
    );
    let keyed_replay_json: serde_json::Value =
        serde_json::from_slice(&keyed_replay.stdout).unwrap();
    assert_eq!(keyed_replay_json["revision"], 4);
    assert_eq!(keyed_replay_json["receipt"]["replayed"], true);
    assert_eq!(
        keyed_replay_json["receipt"]["receiptId"],
        keyed_json["receipt"]["receiptId"]
    );

    let cancelled = run_cli(
        vec![
            "milestone.cancel".into(),
            "fixture".into(),
            id.clone(),
            "4".into(),
            "--reason".into(),
            "Terminal cancel".into(),
        ],
        None,
    )
    .await;
    assert!(
        cancelled.status.success(),
        "{}",
        String::from_utf8_lossy(&cancelled.stderr)
    );

    // Late retry of cli-create-a after cancellation still returns its original rev-1 receipt.
    let late_create = run_cli(
        vec![
            "milestone.add".into(),
            "fixture".into(),
            "--request-id".into(),
            "cli-create-a".into(),
        ],
        Some(add_payload.into()),
    )
    .await;
    assert!(
        late_create.status.success(),
        "{}",
        String::from_utf8_lossy(&late_create.stderr)
    );
    let late_create_json: serde_json::Value = serde_json::from_slice(&late_create.stdout).unwrap();
    assert_eq!(late_create_json["id"], id);
    assert_eq!(late_create_json["revision"], 1);
    assert_eq!(late_create_json["receipt"]["replayed"], true);
    assert_eq!(
        late_create_json["receipt"]["receiptId"],
        first_json["receipt"]["receiptId"]
    );

    server.abort();
    let _ = server.await;
}
