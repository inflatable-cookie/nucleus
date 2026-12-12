//! A planner hold placed on a worker question, or while a worker turn is in
//! flight, must not wake the worker just to acknowledge it (nucleus#2149).
//! Every report here is the worker's own wire JSON, so the stored shapes are real.

use nucleus_core::{
    Action, Answer, Authority, Command, CommandError, Entry, Forge, Head, Host, Identity,
    LaunchInputs, Observation, Observed, Phase, Question, Report, RetainedThread, Role, Task,
    Workspace, decide,
};
use serde_json::json;

use crate::tests::{REPOSITORY, reservation, reserved_reviewer};

const HEAD: &str = "1111111111111111111111111111111111111111";
const HOLD: &str = "Keep #2073 as a draft and held.";
const NOTE: &str = "Use the draft PR as the base.";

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

/// Observe the worker's retained thread as queueable, so its next turn can start.
fn queueable(id: &str, observation: &mut nucleus_core::Observation) {
    observation.host = Observed::Known(Host::Retained {
        thread: format!("thread:{id}"),
        state: RetainedThread::Queueable,
    });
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
fn a_hold_closes_the_question_and_the_release_turn_carries_reason_and_note() {
    let (mut task, _credential, observation) = open_question("hold-first");

    task.command(Command::Hold(HOLD.into()), &planner(), &observation)
        .unwrap();
    assert!(task.question().is_none(), "the hold closes the question");
    assert!(task.hold().is_some());
    // No turn before release.
    assert_eq!(task.work_instruction(), None);
    let action = task.reconcile(&observation);
    assert!(!matches!(action, Action::Launch { .. }), "{action:?}");

    // A planner answer after the hold finds no open question.
    assert_eq!(
        task.command(
            Command::Answer(Answer::Work("Keep it held.".into())),
            &planner(),
            &observation,
        ),
        Err(CommandError::AnswerDoesNotMatch)
    );

    task.command(Command::ReleaseNote(NOTE.into()), &planner(), &observation)
        .unwrap();
    assert!(task.hold().is_none());
    let instruction = task.work_instruction().expect("one resume turn");
    assert!(instruction.contains(HOLD), "{instruction}");
    assert!(instruction.contains(NOTE), "{instruction}");
}

#[test]
fn an_answer_that_holds_is_one_command_and_resumes_once_on_release() {
    let (mut task, _credential, observation) = open_question("answer-hold");

    task.command(
        Command::Answer(Answer::Hold(HOLD.into())),
        &planner(),
        &observation,
    )
    .unwrap();
    assert!(task.question().is_none());
    assert!(task.hold().is_some());
    assert_eq!(task.work_instruction(), None);
    let action = task.reconcile(&observation);
    assert!(!matches!(action, Action::Launch { .. }), "{action:?}");

    task.command(Command::Release, &planner(), &observation)
        .unwrap();
    let instruction = task.work_instruction().expect("one resume turn");
    assert!(instruction.contains(HOLD), "{instruction}");
    assert!(!instruction.contains("Release note"), "{instruction}");
}

#[test]
fn an_answer_then_a_hold_before_the_send_keeps_the_reason_for_release() {
    let (mut task, _credential, mut observation) = open_question("answer-then-hold");

    task.command(
        Command::Answer(Answer::Work("Keep it held.".into())),
        &planner(),
        &observation,
    )
    .unwrap();
    assert!(task.question().is_none());
    queueable("answer-then-hold", &mut observation);
    task.command(Command::Hold(HOLD.into()), &planner(), &observation)
        .unwrap();

    let action = task.reconcile(&observation);
    assert!(!matches!(action, Action::Launch { .. }), "{action:?}");

    task.command(Command::ReleaseNote(NOTE.into()), &planner(), &observation)
        .unwrap();
    let instruction = task.work_instruction().expect("one resume turn");
    assert!(instruction.contains(HOLD), "{instruction}");
    assert!(instruction.contains(NOTE), "{instruction}");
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
    queueable("answer-then-in-flight", &mut observation);
    // The answer's turn is sent before the hold lands.
    let turn = launch_worker(&mut task, &observation, 3);

    task.command(Command::Hold(HOLD.into()), &planner(), &observation)
        .unwrap();
    let instance = task.run().unwrap().launch().instance.clone();
    // The in-flight worker may not open a question under the hold...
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

    task.command(Command::ReleaseNote(NOTE.into()), &planner(), &observation)
        .unwrap();
    assert!(task.hold().is_none());
    let instruction = task.work_instruction().expect("one resume turn");
    assert!(instruction.contains(HOLD), "{instruction}");
    assert!(instruction.contains(NOTE), "{instruction}");
}

#[test]
fn a_release_note_without_a_task_hold_is_refused() {
    let (mut task, _credential, observation) = open_question("note-without-hold");
    assert_eq!(
        task.command(Command::ReleaseNote(NOTE.into()), &planner(), &observation),
        Err(CommandError::ReleaseNoteNeedsHold)
    );
    assert!(task.question().is_some());
}

#[test]
fn a_report_only_worker_resumes_on_release_with_the_hold_context() {
    let head: Head = HEAD.parse().unwrap();
    let mut task = Task::new_report_only(
        Identity {
            id: "report-only".into(),
            reference: "report-only".into(),
            repository: REPOSITORY.into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        "---\nqueue:\n  complexity: low\n  reportOnly: true\n  notifyOriginOnCloseout: false\n---\nAudit the fixture.".into(),
        "fixture-project".into(),
        None,
    );
    let observation = Observation {
        forge: Observed::Known(Forge::Absent),
        host: Observed::Unknown,
        workspace: Observed::Known(Workspace::Clean(head.clone())),
    };
    let _ = task.reconcile(&observation);
    let credential = task
        .reserve_grouped_launch(
            &observation,
            LaunchInputs {
                scratch: None,
                thread: "thread:report-only".into(),
                started_at: 1,
                input: "fixture-only wire".into(),
            },
            &[5; 32],
            None,
            "fixture-group".into(),
        )
        .expect("reserve the report-only worker");
    let instance = task.run().unwrap().launch().instance.clone();
    task.record_send(&instance, 2).unwrap();
    // A report-only worker acknowledges a hold with blocked, which the engine accepts.
    task.record_report(&instance, credential.as_bytes(), blocked_report())
        .unwrap();
    task.command(Command::Hold(HOLD.into()), &planner(), &observation)
        .unwrap();
    let action = task.reconcile(&observation);
    assert!(!matches!(action, Action::Launch { .. }), "{action:?}");

    task.command(Command::ReleaseNote(NOTE.into()), &planner(), &observation)
        .unwrap();
    assert_eq!(task.phase(), Phase::Working);
    assert!(task.run().is_none_or(nucleus_core::Run::revoked));
    let instruction = task
        .report_task()
        .and_then(|report| report.instruction.clone())
        .expect("the report-only resume carries its instruction");
    assert!(instruction.contains(HOLD), "{instruction}");
    assert!(instruction.contains(NOTE), "{instruction}");
}

/// A worker whose live run has not acknowledged the hold yet, and whose hold has
/// been released. Its turn is the one the release queued.
fn released_before_acknowledgement(
    id: &str,
) -> (Task, nucleus_core::CallbackCredential, Observation, String) {
    let (mut task, _credential, mut observation) = open_question(id);
    task.command(
        Command::Answer(Answer::Work("Keep it held.".into())),
        &planner(),
        &observation,
    )
    .unwrap();
    queueable(id, &mut observation);
    let turn = launch_worker(&mut task, &observation, 3);
    let instance = task.run().unwrap().launch().instance.clone();
    task.command(Command::Hold(HOLD.into()), &planner(), &observation)
        .unwrap();
    task.command(Command::ReleaseNote(NOTE.into()), &planner(), &observation)
        .unwrap();
    (task, turn, observation, instance)
}

#[test]
fn a_release_before_the_acknowledgement_keeps_the_run_and_resumes_once_on_the_ack() {
    let (mut task, turn, observation, instance) =
        released_before_acknowledgement("release-before-ack");

    // The live run keeps its credential. No new turn starts while it runs.
    assert!(task.run().is_some_and(|run| !run.revoked()));
    assert!(task.hold().is_some_and(|hold| hold.released));
    let action = task.reconcile(&observation);
    assert!(!matches!(action, Action::Launch { .. }), "{action:?}");
    assert!(task.run().is_some_and(|run| !run.revoked()));

    // Its acknowledgement resumes the worker once, carrying the reason and the note.
    task.record_report(&instance, turn.as_bytes(), blocked_report())
        .unwrap();
    assert!(task.hold().is_none());
    assert!(task.run().is_none_or(nucleus_core::Run::revoked));
    let instruction = task.work_instruction().expect("one resume turn");
    assert!(instruction.contains(HOLD), "{instruction}");
    assert!(instruction.contains(NOTE), "{instruction}");
    assert_eq!(instruction.matches(HOLD).count(), 1, "{instruction}");
}

#[test]
fn a_finished_report_during_a_pending_release_settles_without_a_turn() {
    let (mut task, turn, observation, instance) = released_before_acknowledgement("pending-finish");
    let work: Report = serde_json::from_value(json!({"work": {
        "url": "https://github.com/inflatable-cookie/nucleus-fixture/pull/1",
        "head": HEAD,
        "summary": "Finished before the hold was acknowledged.",
    }}))
    .unwrap();
    task.record_report(&instance, turn.as_bytes(), work)
        .unwrap();

    // The finished report ends the hold without a resume turn.
    assert!(task.hold().is_none());
    let action = task.reconcile(&observation);
    assert!(!matches!(action, Action::Launch { .. }), "{action:?}");
}

#[test]
fn a_reviewer_question_survives_a_hold_and_its_release() {
    let head: Head = HEAD.parse().unwrap();
    let (mut task, credential, observation) = reserved_reviewer("reviewer-hold", &head);
    let instance = task.run().expect("reviewer run").launch().instance.clone();
    task.record_report(&instance, credential.as_bytes(), question_report())
        .unwrap();
    assert!(matches!(
        task.reconcile(&observation),
        Action::Ask(Question::Work { .. })
    ));

    // A hold on a reviewing task does not answer the reviewer's question.
    task.command(Command::Hold(HOLD.into()), &planner(), &observation)
        .unwrap();
    assert!(matches!(task.question(), Some(Question::Work { .. })));
    task.command(Command::Release, &planner(), &observation)
        .unwrap();
    assert_eq!(task.phase(), Phase::Reviewing);
    assert!(matches!(task.question(), Some(Question::Work { .. })));
    assert!(task.work_instruction().is_none());
}
