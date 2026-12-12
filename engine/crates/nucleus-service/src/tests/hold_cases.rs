//! A planner hold placed on a worker question, or while a worker turn is in
//! flight, must not wake the worker just to acknowledge it (nucleus#2149).
//! Every report here is the worker's own wire JSON, so the stored shapes are real.

use nucleus_core::{
    Action, Answer, Authority, Command, CommandError, Entry, Head, Host, Observed, Question,
    Report, RetainedThread, Role, Task, decide,
};
use serde_json::json;

use crate::tests::{LaunchInputs, reservation};

const HEAD: &str = "1111111111111111111111111111111111111111";
const HOLD: &str = "Keep #2073 as a draft and held.";

fn planner() -> Authority {
    Authority::Planner {
        actor: "planner".into(),
    }
}

fn question_report() -> Report {
    serde_json::from_value(json!({"question": {
        "prompt": "Keep #2073 as a draft, or close it?",
        "options": ["Keep it draft and held", "Close it"],
    }}))
    .unwrap()
}

fn blocked_report() -> Report {
    serde_json::from_value(json!({"blocked": {"summary": "Held: acknowledged."}})).unwrap()
}

/// A worker run that has settled with an open work question.
fn open_question(
    id: &str,
) -> (
    Task,
    nucleus_core::CallbackCredential,
    nucleus_core::Observation,
) {
    let head: Head = HEAD.parse().unwrap();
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
    assert!(matches!(task.question(), Some(Question::Work { .. })));
    (task, credential, observation)
}

/// Start the next worker turn the way the service does: reserve, then record the send.
fn launch_worker(
    task: &mut Task,
    observation: &nucleus_core::Observation,
    started_at: u64,
) -> nucleus_core::CallbackCredential {
    let action = decide(task, observation);
    assert!(
        matches!(
            action,
            Action::Launch {
                role: Role::Worker,
                ..
            }
        ),
        "{action:?}"
    );
    let thread = task
        .threads()
        .get(Role::Worker)
        .expect("the worker is bound to a thread")
        .to_owned();
    let credential = task
        .reserve_grouped_launch(
            observation,
            LaunchInputs {
                scratch: None,
                thread,
                started_at,
                input: "fixture-only wire".into(),
            },
            &[4; 32],
            None,
            "fixture-group".into(),
        )
        .expect("reserve the next worker turn");
    let instance = task.run().unwrap().launch().instance.clone();
    task.record_send(&instance, started_at + 1).unwrap();
    credential
}

#[test]
fn a_hold_closes_an_open_question_without_a_worker_turn() {
    let (mut task, _credential, observation) = open_question("hold-first");

    task.command(Command::Hold(HOLD.into()), &planner(), &observation)
        .unwrap();

    assert!(task.question().is_none(), "the hold closes the question");
    assert!(task.hold().is_some());
    assert_eq!(
        task.work_instruction().map(|text| text.contains(HOLD)),
        Some(true)
    );
    // A planner answer that arrives after the hold has no open question to answer.
    assert_eq!(
        task.command(
            Command::Answer(Answer::Work("Keep it held.".into())),
            &planner(),
            &observation,
        ),
        Err(CommandError::AnswerDoesNotMatch)
    );
    // No worker turn may launch while the hold is in place.
    let action = task.reconcile(&observation);
    assert!(!matches!(action, Action::Launch { .. }), "{action:?}");
    assert!(task.hold().is_some());
}

#[test]
fn an_answer_then_a_hold_before_the_send_sends_no_worker_turn() {
    let (mut task, _credential, observation) = open_question("answer-then-hold");

    task.command(
        Command::Answer(Answer::Work("Keep it held.".into())),
        &planner(),
        &observation,
    )
    .unwrap();
    assert!(task.question().is_none());
    task.command(Command::Hold(HOLD.into()), &planner(), &observation)
        .unwrap();

    let action = task.reconcile(&observation);
    assert!(!matches!(action, Action::Launch { .. }), "{action:?}");
    assert!(task.hold().is_some());
}

#[test]
fn an_in_flight_turn_acknowledges_a_hold_and_resumes_once_on_release() {
    let (mut task, _credential, mut observation) = open_question("answer-then-in-flight");
    task.command(
        Command::Answer(Answer::Work("Keep it held.".into())),
        &planner(),
        &observation,
    )
    .unwrap();
    // The worker's retained thread is queueable, so the answer's turn can start.
    observation.host = Observed::Known(Host::Retained {
        thread: "thread:answer-then-in-flight".into(),
        state: RetainedThread::Queueable,
    });
    // The answer's turn is sent before the hold lands.
    let turn = launch_worker(&mut task, &observation, 3);

    task.command(Command::Hold(HOLD.into()), &planner(), &observation)
        .unwrap();
    assert!(task.question().is_none());

    // The in-flight worker may not open a question under the hold...
    let instance = task.run().unwrap().launch().instance.clone();
    assert_eq!(
        task.record_report(&instance, turn.as_bytes(), question_report()),
        Err(CommandError::HeldQuestionRefused)
    );
    // ...but it can acknowledge the hold with a blocked report.
    task.record_report(&instance, turn.as_bytes(), blocked_report())
        .unwrap();
    let action = task.reconcile(&observation);
    assert!(!matches!(action, Action::Launch { .. }), "{action:?}");
    assert!(task.question().is_none());

    // Release resumes the worker once, with the hold reason in the turn.
    task.command(Command::Release, &planner(), &observation)
        .unwrap();
    assert!(task.hold().is_none());
    assert!(
        task.work_instruction()
            .is_some_and(|text| text.contains(HOLD)),
        "{:?}",
        task.work_instruction()
    );
}
