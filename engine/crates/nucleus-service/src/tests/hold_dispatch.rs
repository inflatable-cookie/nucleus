//! A held worker question through the real service: commands, the pass and the
//! stored rows (nucleus#2149). While the hold stands, the pass starts no worker
//! turn. Release stores one resume instruction that carries the hold reason and
//! the release note.

use std::sync::{Arc, Mutex};

use nucleus_core::{Action, Answer, Authority, Command, Entry, Question, Report};
use nucleus_store::TaskAdmissionFacts;
use serde_json::{Value, json};

use crate::tests::{fixture, native_fixture, reservation, verified_native_fixture};

const HOLD: &str = "Keep #2073 as a draft and held.";
const NOTE: &str = "Use the draft PR as the base.";

fn operator() -> Authority {
    Authority::Operator {
        actor: "operator".into(),
    }
}

fn question_report() -> Report {
    serde_json::from_value(json!({"question": {
        "prompt": "Keep #2073 as a draft, or close it?",
        "options": ["Keep it draft and held", "Close it"],
    }}))
    .unwrap()
}

/// Store a worker task whose run has settled with an open work question.
async fn stored_question(service: &crate::Service, id: &str) {
    let head = service.fixture().start.clone();
    let (mut task, credential, observation) = reservation(id, Entry::Brief, &head);
    let instance = task.run().unwrap().launch().instance.clone();
    task.record_send(&instance, 2).unwrap();
    task.record_report(&instance, credential.as_bytes(), question_report())
        .unwrap();
    let action = task.reconcile(&observation);
    assert!(
        matches!(action, Action::Ask(Question::Work { .. })),
        "{action:?}"
    );
    let mut state = service.state.lock().await;
    state
        .store
        .create_with_facts(
            &task,
            &crate::event("fixture"),
            TaskAdmissionFacts::default(),
        )
        .unwrap();
}

/// A native T3 that records every launch and dispatch. The thread projection is
/// missing, so a turn would start a thread and carry its text in the payload.
async fn recording_host(
    service: &mut crate::Service,
    home: &std::path::Path,
) -> (Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let project = service.fixture().clone();
    let shell = json!({"snapshotSequence": 17, "projects":[{
        "id": project.host_project, "workspaceRoot": project.checkout
    }], "threads": []});
    let sends = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recorded = Arc::clone(&sends);
    let (host, native) = native_fixture(move |request| {
        let id = &request["id"];
        let value = match request["tag"].as_str() {
            Some("server.getConfig") => json!({
                "environment":{"orchestrationProtocolVersion":2},
                "providers":[
                    {"instanceId":"fixture-acp","driver":"acpRegistry","enabled":true,"status":"ready","models":[{"slug":"nucleus"}]}
                ]
            }),
            Some("orchestration.subscribeThread") => {
                return json!({"_tag":"Exit","requestId":id,"exit":{"_tag":"Failure","cause":[
                    {"_tag":"Fail","error":{"_tag":"OrchestrationV2GetThreadProjectionError",
                        "threadId":request["payload"]["threadId"],
                        "cause":{"name":"ProjectionStoreThreadNotFoundError",
                            "message":"No orchestration projection exists for this thread."}}}
                ]}});
            }
            Some("orchestration.launchThread") => {
                recorded.lock().unwrap().push(json!({"launch": request["payload"].clone()}));
                json!({"sequence":1})
            }
            Some("orchestration.dispatchCommand") => {
                recorded.lock().unwrap().push(json!({"dispatch": request["payload"].clone()}));
                json!({"sequence":2})
            }
            tag => panic!("unexpected RPC {tag:?}"),
        };
        json!({"_tag":"Exit","requestId":id,"exit":{"_tag":"Success","value":value}})
    })
    .await;
    host.fixture_project_shell(&shell, "fixture-acp");
    service.host = verified_native_fixture(host, home);
    (sends, native)
}

/// Worker turns the host received: thread launches and dispatches.
fn turns_sent(sends: &Arc<Mutex<Vec<Value>>>) -> usize {
    sends.lock().unwrap().len()
}

#[tokio::test]
async fn hold_first_stores_one_resume_instruction_and_starts_no_turn_while_held() {
    let (home, mut service) = fixture(nucleus_forge::GitHub::new("fixture").unwrap());
    service.set_fixture_acp_provider("fixture-acp");
    let (sends, native) = recording_host(&mut service, home.path()).await;
    let id = "hold-first-dispatch";
    stored_question(&service, id).await;

    service
        .command(id, &operator(), Command::Hold(HOLD.into()))
        .await
        .unwrap();
    let held = service.task(id).await.unwrap();
    assert!(
        held.task.question().is_none(),
        "the hold closes the question"
    );
    assert!(held.task.hold().is_some());
    service.pass().await.unwrap();
    assert_eq!(turns_sent(&sends), 0, "no turn starts while held");

    service
        .command(id, &operator(), Command::ReleaseNote(NOTE.into()))
        .await
        .unwrap();
    let released = service.task(id).await.unwrap();
    assert!(released.task.hold().is_none());
    let instruction = released
        .task
        .work_instruction()
        .expect("the stored resume turn");
    assert!(instruction.contains(HOLD), "{instruction}");
    assert!(instruction.contains(NOTE), "{instruction}");
    native.abort();
}

#[tokio::test]
async fn answer_then_hold_keeps_the_reason_for_the_release_turn() {
    let (home, mut service) = fixture(nucleus_forge::GitHub::new("fixture").unwrap());
    service.set_fixture_acp_provider("fixture-acp");
    let (sends, native) = recording_host(&mut service, home.path()).await;
    let id = "answer-then-hold-dispatch";
    stored_question(&service, id).await;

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
    service.pass().await.unwrap();
    assert_eq!(turns_sent(&sends), 0, "no turn starts while held");

    service
        .command(id, &operator(), Command::ReleaseNote(NOTE.into()))
        .await
        .unwrap();
    let released = service.task(id).await.unwrap();
    let instruction = released
        .task
        .work_instruction()
        .expect("the stored resume turn");
    assert!(instruction.contains(HOLD), "{instruction}");
    assert!(instruction.contains(NOTE), "{instruction}");
    native.abort();
}
