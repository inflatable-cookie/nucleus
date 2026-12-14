//! A held worker question through the real service: the pass launches the planner
//! thread, delegates the worker, and the worker reports through its ticket route.
//! The host records every send. While the hold stands, the pass sends nothing.
//! Release sends exactly one turn to the worker, and that turn carries the hold
//! reason and the release note (nucleus#2149).

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    routing::get,
};
use nucleus_core::{Answer, Authority, Command, Entry, Task};
use nucleus_store::TaskAdmissionFacts;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::tests::{
    REPOSITORY, fixture, native_fixture, reservation, serve_forge, verified_native_fixture,
};

const HOLD: &str = "Keep #2073 as a draft and held.";
const NOTE: &str = "Use the draft PR as the base.";

fn operator() -> Authority {
    Authority::Operator {
        actor: "operator".into(),
    }
}

fn question_report() -> Value {
    json!({"question": {
        "prompt": "Keep #2073 as a draft, or close it?",
        "options": ["Keep it draft and held", "Close it"],
    }})
}

/// The registered fixture with one dispatch slot and an empty pull-request list.
async fn worker_service() -> (
    tempfile::TempDir,
    crate::Service,
    tokio::task::JoinHandle<()>,
) {
    let (forge, forge_server) = serve_forge(Router::new().route(
        &format!("/repos/{REPOSITORY}/pulls"),
        get(|| async { Json(Vec::<Value>::new()) }),
    ))
    .await;
    let (home, mut service) = fixture(forge);
    service.state.lock().await.settings.dispatch = Some(nucleus_store::DispatchSettings {
        total_slots: 1,
        heavy_slots: 1,
        ..nucleus_store::DispatchSettings::default()
    });
    service.set_fixture_acp_provider("fixture-acp");
    (home, service, forge_server)
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

/// What the fake host has accepted, in order: `launch` for the planner thread,
/// `delegate` for a worker, `dispatch` for a turn on a worker's thread.
type Sent = Vec<(&'static str, Value)>;

/// The thread a delegated worker runs on, as the engine names it.
fn child_thread(delegate: &Value) -> String {
    format!(
        "thread:delegated-task:{}",
        delegate["commandId"].as_str().unwrap_or_default()
    )
}

/// A delegated worker's lineage: it belongs to the planner thread as its parent and root.
fn lineage(planner: &Value) -> serde_json::Map<String, Value> {
    let parent = planner["threadId"].clone();
    json!({"parentThreadId": parent, "rootThreadId": parent,
        "lineage": {"parentThreadId": parent, "rootThreadId": parent, "relationshipToParent": "subagent"}})
        .as_object()
        .unwrap()
        .clone()
}

/// A synchronized snapshot chunk for one thread, shaped as the host streams it.
fn chunk(
    id: &Value,
    thread: &str,
    planner: &Value,
    model: &Value,
    runs: &[Value],
    messages: &[Value],
) -> Value {
    let mut object = json!({"id":thread,"projectId":planner["projectId"],
        "branch":planner["workspaceStrategy"]["branch"],
        "worktreePath":planner["workspaceStrategy"]["worktreePath"],
        "modelSelection":model,
        "providerInstanceId":model["instanceId"]});
    if thread != planner["threadId"] {
        object.as_object_mut().unwrap().extend(lineage(planner));
    }
    json!({"_tag":"Chunk","requestId":id,"values":[
        {"kind":"snapshot","snapshotSequence":17,"projection":{
            "thread":object,
            "runs":runs,"messages":messages,"runtimeRequests":[],"providerThreads":[],"turnItems":[]
        }},
        {"kind":"synchronized"}
    ]})
}

/// The snapshot a thread read returns. The planner shows its launch run. Each
/// worker shows its delegated run and one run per turn sent to it. A thread in
/// `done` has finished its turns.
fn thread_snapshot(sent: &Sent, done: &HashSet<String>, id: &Value, thread: &str) -> Option<Value> {
    let planner = sent
        .iter()
        .find_map(|(kind, payload)| (*kind == "launch").then_some(payload))?;
    if planner["threadId"] == thread {
        let message = &planner["initialMessage"]["messageId"];
        let run = json!({
            "id": "run-parent", "status": "running", "rootNodeId": "node-parent",
            "userMessageId": message, "startedAt": now_rfc3339(),
        });
        return Some(chunk(
            id,
            thread,
            planner,
            &planner["modelSelection"],
            &[run],
            &[json!({"id": message})],
        ));
    }
    let delegate = sent.iter().find_map(|(kind, payload)| {
        (*kind == "delegate" && child_thread(payload) == thread).then_some(payload)
    })?;
    let instance = delegate["commandId"].as_str().unwrap_or_default();
    let status = if done.contains(thread) {
        "completed"
    } else {
        "running"
    };
    let mut runs = vec![json!({
        "id": format!("run-{instance}"), "status": status, "rootNodeId": format!("node-{instance}"),
        "userMessageId": format!("message:delegated-task:{instance}"), "startedAt": now_rfc3339(),
    })];
    let mut messages = vec![json!({"id": format!("message:delegated-task:{instance}")})];
    for (index, (_, dispatch)) in sent
        .iter()
        .enumerate()
        .filter(|(_, (kind, dispatch))| *kind == "dispatch" && dispatch["threadId"] == thread)
    {
        runs.push(json!({
            "id": format!("run-{index}"), "status": status, "rootNodeId": format!("node-{index}"),
            "userMessageId": dispatch["messageId"], "startedAt": now_rfc3339(),
        }));
        messages.push(json!({"id": dispatch["messageId"]}));
    }
    Some(chunk(
        id,
        thread,
        planner,
        &delegate["modelSelection"],
        &runs,
        &messages,
    ))
}

/// A native T3 that accepts the planner launch, the worker delegation and the worker
/// turns, and serves each thread's snapshot from what it accepted.
async fn worker_host(
    service: &mut crate::Service,
    home: &std::path::Path,
) -> (Host, tokio::task::JoinHandle<()>) {
    let project = service.fixture().clone();
    let shell = json!({"projects":[{
        "id": project.host_project, "workspaceRoot": project.checkout
    }], "threads":[]});
    let sent = Arc::new(Mutex::new(Sent::new()));
    let done = Arc::new(Mutex::new(HashSet::<String>::new()));
    let (recorded, finished) = (Arc::clone(&sent), Arc::clone(&done));
    let (native_host, native) = native_fixture(move |request| {
        let id = &request["id"];
        let payload = &request["payload"];
        let value = match request["tag"].as_str() {
            Some("server.getConfig") => json!({
                "environment":{"orchestrationProtocolVersion":2},
                "providers":[
                    {"instanceId":"provider","driver":"codex","enabled":true,"status":"ready","models":[{"slug":"fixture"}]},
                    {"instanceId":"fixture-acp","driver":"acpRegistry","enabled":true,"status":"ready","models":[{"slug":"nucleus"}]}
                ]
            }),
            Some("orchestration.subscribeThread") => {
                let sent = recorded.lock().unwrap().clone();
                let done = finished.lock().unwrap().clone();
                let thread = payload["threadId"].as_str().unwrap_or_default();
                return thread_snapshot(&sent, &done, id, thread).unwrap_or_else(|| {
                    json!({"_tag":"Exit","requestId":id,"exit":{"_tag":"Failure","cause":[
                        {"_tag":"Fail","error":{"_tag":"OrchestrationV2GetThreadProjectionError",
                            "threadId":thread,
                            "cause":{"name":"ProjectionStoreThreadNotFoundError",
                                "message":format!("No orchestration projection exists for thread {thread}.")}}}
                    ]}})
                });
            }
            Some("orchestration.launchThread") => {
                recorded.lock().unwrap().push(("launch", payload.clone()));
                json!({"sequence":1})
            }
            Some("orchestration.dispatchCommand") => {
                let kind = match payload["type"].as_str() {
                    Some("delegated_task.request") => "delegate",
                    _ => "dispatch",
                };
                recorded.lock().unwrap().push((kind, payload.clone()));
                json!({"sequence":2})
            }
            tag => panic!("unexpected RPC {tag:?}"),
        };
        json!({"_tag":"Exit","requestId":id,"exit":{"_tag":"Success","value":value}})
    })
    .await;
    native_host.fixture_project_shell(&shell, "fixture-acp");
    service.host = verified_native_fixture(native_host, home);
    (
        Host {
            sent,
            done,
            project_shell: shell,
        },
        native,
    )
}

/// What the test shares with the fake host: the sends it recorded, which worker
/// threads have finished, and the project shell the engine reads back.
struct Host {
    sent: Arc<Mutex<Sent>>,
    done: Arc<Mutex<HashSet<String>>>,
    project_shell: Value,
}

impl Host {
    /// Publish the planner and each worker beside the project, as the host would.
    fn publish(&self, service: &crate::Service) {
        let sent = self.sent.lock().unwrap().clone();
        let done = self.done.lock().unwrap().clone();
        let Some(planner) = sent
            .iter()
            .find_map(|(kind, payload)| (*kind == "launch").then_some(payload))
        else {
            return;
        };
        let now = now_rfc3339();
        let mut rows = vec![json!({
            "id": planner["threadId"], "projectId": planner["projectId"],
            "branch": planner["workspaceStrategy"]["branch"],
            "worktreePath": planner["workspaceStrategy"]["worktreePath"],
            "modelSelection": planner["modelSelection"],
            "providerInstanceId": planner["modelSelection"]["instanceId"],
            "status": "running", "activeRunId": "run-parent", "latestRunId": "run-parent",
            "latestRunStartedAt": now, "latestRunCompletedAt": null,
            "pendingRuntimeRequest": null, "pendingBackgroundTasks": [],
        })];
        for (_, delegate) in sent.iter().filter(|(kind, _)| *kind == "delegate") {
            let thread = child_thread(delegate);
            let instance = delegate["commandId"].as_str().unwrap_or_default();
            let finished = done.contains(&thread);
            rows.push(json!({
                "id": thread, "projectId": planner["projectId"],
                "branch": planner["workspaceStrategy"]["branch"],
                "worktreePath": planner["workspaceStrategy"]["worktreePath"],
                "modelSelection": delegate["modelSelection"],
                "providerInstanceId": delegate["modelSelection"]["instanceId"],
                "status": if finished { "idle" } else { "running" },
                "activeRunId": (!finished).then_some(format!("run-{instance}")),
                "latestRunId": format!("run-{instance}"),
                "latestRunStartedAt": now,
                "latestRunCompletedAt": finished.then_some(now.clone()),
                "pendingRuntimeRequest": null, "pendingBackgroundTasks": [],
            }));
        }
        let mut shell = self.project_shell.clone();
        shell["snapshotSequence"] = json!(17);
        shell["threads"] = json!(rows);
        service.host.fixture_project_shell(&shell, "fixture-acp");
    }

    /// How many sends the host has accepted.
    fn sent_count(&self) -> usize {
        self.sent.lock().unwrap().len()
    }

    /// The text of each send after `before`, in order. A delegation carries its text
    /// in `task`, a turn in `text`, and a planner launch in its initial message.
    fn texts_since(&self, before: usize) -> Vec<String> {
        self.sent.lock().unwrap()[before..]
            .iter()
            .map(|(_, payload)| {
                payload["text"]
                    .as_str()
                    .or_else(|| payload["task"].as_str())
                    .or_else(|| payload["initialMessage"]["text"].as_str())
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }
}

/// One pass after the host shows the current state of the planner and workers.
/// Publishing that snapshot is the thread change the real host announces, so wake
/// the task instead of waiting out the scheduler's host-recheck delay.
async fn pass(service: &crate::Service, host: &Host, id: &str) -> Vec<crate::PassOutcome> {
    host.publish(service);
    service.state.lock().await.schedule.wake(
        id,
        tokio::time::Instant::now(),
        crate::schedule::Priority::Decision,
    );
    service.pass().await.unwrap()
}

/// Run `count` passes.
async fn passes(service: &crate::Service, host: &Host, id: &str, count: usize) {
    for _ in 0..count {
        pass(service, host, id).await;
    }
}

/// Pass until the host has accepted a send after `before`, then one more pass, so a
/// second send would show.
async fn pass_until_sent(service: &crate::Service, host: &Host, id: &str, before: usize) {
    for _ in 0..6 {
        pass(service, host, id).await;
        if host.sent_count() > before {
            break;
        }
    }
    pass(service, host, id).await;
}

/// Store a queued worker task, pass until the worker is delegated, and have the
/// worker report its question through the ticket route. Returns the task id.
async fn worker_with_open_question(
    service: &Arc<crate::Service>,
    api: &axum::Router,
    host: &Host,
    id: &str,
) -> String {
    let head = service.fixture().start.clone();
    let (shape, _, _) = reservation(id, Entry::Brief, &head);
    let queued = Task::new(shape.identity().clone(), shape.brief().text.clone(), None);
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &queued,
            &crate::event("fixture"),
            TaskAdmissionFacts::default(),
        )
        .unwrap();
    for _ in 0..12 {
        pass(service, host, id).await;
        let delegated = host
            .sent
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, _)| *kind == "delegate");
        if delegated && service.task(id).await.unwrap().task.run().is_some() {
            break;
        }
    }
    let launch = service
        .task(id)
        .await
        .unwrap()
        .task
        .run()
        .expect("the worker run")
        .launch()
        .clone();
    let ticket: crate::ticket::ReportTicket = serde_json::from_slice(
        &std::fs::read(crate::ticket::path(
            service.storage.scratch(),
            &launch.instance,
        ))
        .unwrap(),
    )
    .unwrap();
    let response = post_report(api, &ticket, &question_report()).await;
    let status = response.status();
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&body)
    );
    host.done.lock().unwrap().insert(launch.thread.clone());
    passes(service, host, id, 3).await;
    assert!(
        service.task(id).await.unwrap().task.question().is_some(),
        "the worker's question is open"
    );
    id.to_owned()
}

async fn post_report(
    api: &axum::Router,
    ticket: &crate::ticket::ReportTicket,
    payload: &Value,
) -> axum::response::Response {
    let request = Request::post(format!(
        "/v1/runs/{}/{}/report",
        ticket.task, ticket.instance
    ))
    .header("host", ticket.endpoint.strip_prefix("http://").unwrap())
    .header(
        "authorization",
        format!("Bearer {}", hex::encode(ticket.credential)),
    )
    .header("content-type", "application/json")
    .body(Body::from(payload.to_string()))
    .unwrap();
    api.clone().oneshot(request).await.unwrap()
}

#[tokio::test]
async fn hold_first_sends_one_release_turn_with_the_reason_and_note() {
    let (home, mut service, forge_server) = worker_service().await;
    let (host, native) = worker_host(&mut service, home.path()).await;
    let service = Arc::new(service);
    let api = crate::router(Arc::clone(&service), []);
    let id = "hold-first-dispatch";
    worker_with_open_question(&service, &api, &host, id).await;
    let before = host.sent_count();

    service
        .command(id, &operator(), Command::Hold(HOLD.into()))
        .await
        .unwrap();
    assert!(service.task(id).await.unwrap().task.question().is_none());
    passes(&service, &host, id, 3).await;
    assert_eq!(host.sent_count(), before, "no send while held");

    service
        .command(id, &operator(), Command::ReleaseNote(NOTE.into()))
        .await
        .unwrap();
    pass_until_sent(&service, &host, id, before).await;
    let released = host.texts_since(before);
    assert_eq!(released.len(), 1, "exactly one send after release");
    assert!(released[0].contains(HOLD), "{}", released[0]);
    assert!(released[0].contains(NOTE), "{}", released[0]);
    native.abort();
    forge_server.abort();
}

#[tokio::test]
async fn answer_then_hold_sends_one_release_turn_with_the_reason_and_note() {
    let (home, mut service, forge_server) = worker_service().await;
    let (host, native) = worker_host(&mut service, home.path()).await;
    let service = Arc::new(service);
    let api = crate::router(Arc::clone(&service), []);
    let id = "answer-then-hold-dispatch";
    worker_with_open_question(&service, &api, &host, id).await;
    let before = host.sent_count();

    service
        .command(
            id,
            &operator(),
            Command::Answer(Answer::Work("Keep it held.".into())),
        )
        .await
        .unwrap();
    // The hold lands before any pass sends the answered turn.
    service
        .command(id, &operator(), Command::Hold(HOLD.into()))
        .await
        .unwrap();
    assert!(service.task(id).await.unwrap().task.question().is_none());
    passes(&service, &host, id, 3).await;
    assert_eq!(host.sent_count(), before, "no send while held");

    service
        .command(id, &operator(), Command::ReleaseNote(NOTE.into()))
        .await
        .unwrap();
    pass_until_sent(&service, &host, id, before).await;
    let released = host.texts_since(before);
    assert_eq!(released.len(), 1, "exactly one send after release");
    assert!(released[0].contains(HOLD), "{}", released[0]);
    assert!(released[0].contains(NOTE), "{}", released[0]);
    native.abort();
    forge_server.abort();
}
