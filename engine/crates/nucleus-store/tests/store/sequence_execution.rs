use std::{collections::BTreeMap, sync::Barrier, thread};

use nucleus_core::{Head, QuestionDelivery};
use nucleus_store::{
    TellDispatch, TellRows, TellState,
    planning::{
        AssessmentOutcome, CheckpointHandoffInput, EarlierStageTask, ItemContent, ItemKind,
        ItemSource, ItemState, LaneDocument, LaneSequence, PeerTarget, PeerTargetKey,
        PromotionCheck, SequenceAssessment, SequenceAssessmentInput, SequenceFence,
        SequenceGrantFence, SequenceLead, SequencePromotion, SequencePromotionProof, SequenceStep,
        SequenceStepEdit, SequenceTaskWait, WriteAt,
    },
};
use serde_json::{Value, json};

use super::*;

const PROJECT: &str = "fixture";
const LANE: &str = "delivery";
const REPO: &str = "example/fixture";
const STAMP: WriteAt<'_> = WriteAt {
    actor: "planner",
    at_ms: 100,
};

fn stage(id: &str, leads: &[&str]) -> SequenceStep {
    SequenceStep {
        id: id.into(),
        step_type: "stage".into(),
        title: id.into(),
        kind: None,
        instructions: String::new(),
        status: "pending".into(),
        targets: vec![],
        leads: leads
            .iter()
            .map(|lead| SequenceLead {
                lead_id: (*lead).into(),
                task_id: None,
                task: None,
            })
            .collect(),
    }
}

fn checkpoint(id: &str) -> SequenceStep {
    SequenceStep {
        step_type: "checkpoint".into(),
        kind: Some("replan".into()),
        ..stage(id, &[])
    }
}

fn fixture(store: &mut Store, steps: Vec<SequenceStep>) {
    store
        .put_lane(
            PROJECT,
            LANE,
            0,
            LaneDocument {
                title: "Delivery".into(),
                aim: "Ship delivery work".into(),
                document: String::new(),
            },
            STAMP,
        )
        .unwrap();
    for lead in steps.iter().flat_map(|step| &step.leads) {
        store
            .add_item_with_author_project(
                PROJECT,
                lead.lead_id.clone(),
                ItemKind::Lead,
                ItemContent {
                    title: lead.lead_id.clone(),
                    body: "Original brief".into(),
                    lanes: vec![LANE.into()],
                },
                None,
                STAMP,
            )
            .unwrap();
    }
    store
        .set_lane_sequence(PROJECT, LANE, 0, steps, "Initial sequence", STAMP)
        .unwrap();
}

fn source(lead: &str) -> ItemSource {
    ItemSource {
        project_id: PROJECT.into(),
        item_id: lead.into(),
    }
}

fn fence(step: &str, grant: &str, revision: i64) -> SequenceFence {
    SequenceFence {
        revision,
        step_id: step.into(),
        authorization_id: grant.into(),
    }
}

fn head() -> Head {
    "a".repeat(40).parse().unwrap()
}

fn grant(store: &mut Store, id: &str, revision: i64) {
    store
        .authorize_lane_sequence(PROJECT, LANE, revision, id, "operator", "Proceed", STAMP)
        .unwrap();
}

fn assess(
    store: &mut Store,
    lead: &str,
    fence: SequenceFence,
    outcome: AssessmentOutcome,
    repair: Option<&str>,
) -> Result<SequenceAssessment, StoreError> {
    let item_version = store
        .items_with_times(PROJECT)?
        .into_iter()
        .find(|saved| saved.item.id == lead)
        .unwrap()
        .version;
    store.assess_sequence_lead(
        &source(lead),
        LANE,
        REPO,
        SequenceAssessmentInput {
            fence,
            item_version,
            repository: None,
            head: head(),
            outcome,
            reason: "Observed integration and queue evidence".into(),
            repaired_brief: repair.map(str::to_owned),
        },
        STAMP,
    )
}

fn request(assessment: &SequenceAssessment) -> SequencePromotion {
    SequencePromotion {
        lane: LANE.into(),
        fence: assessment.fence.clone(),
        assessment_id: assessment.id.clone(),
    }
}

fn promote(
    store: &mut Store,
    lead: &str,
    id: &str,
    req: Option<&SequencePromotion>,
    tip: Head,
) -> Result<(), StoreError> {
    let body = store.item(PROJECT, lead)?.unwrap().content.body;
    let candidate = task(id, &format!("public-{id}"));
    let heads = BTreeMap::from([(REPO.to_owned(), tip)]);
    let proof = req.map(|request| SequencePromotionProof {
        request,
        published_heads: &heads,
    });
    let check = PromotionCheck {
        body: &body,
        version: None,
        source_body: None,
    };
    store.promote_planning_item(
        &source(lead),
        check,
        &candidate,
        &event("admitted"),
        STAMP,
        TaskAdmissionFacts::default(),
        proof,
    )?;
    Ok(())
}

fn phase(db: &Connection, id: &str, phase: &str) {
    assert_eq!(
        db.execute(
            "UPDATE tasks SET phase=?1,version=version+1 WHERE id=?2",
            [phase, id]
        )
        .unwrap(),
        1
    );
}

fn reconcile(store: &mut Store) -> bool {
    store
        .reconcile_sequences(200, |_| true, |_| SequenceTaskWait::Unobserved)
        .unwrap()
}

fn attention(store: &Store) -> Vec<Value> {
    store
        .pending_lane_wakeups(PROJECT)
        .unwrap()
        .iter()
        .map(|wake| json!(wake))
        .collect()
}

#[test]
fn sequence_reads_live_linked_task_state_and_pr() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(&mut store, vec![stage("first", &["a", "b"])]);
    assert!(
        store.lane_sequence(PROJECT, LANE).unwrap().steps[0].leads[0]
            .task
            .is_none()
    );
    grant(&mut store, "grant", 1);
    let assessment = request(
        &assess(
            &mut store,
            "a",
            fence("first", "grant", 1),
            AssessmentOutcome::Ready,
            None,
        )
        .unwrap(),
    );
    assess(
        &mut store,
        "b",
        fence("first", "grant", 1),
        AssessmentOutcome::Ready,
        None,
    )
    .unwrap();
    promote(&mut store, "a", "task-a", Some(&assessment), head()).unwrap();
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    phase(&db, "task-a", "reviewing");
    db.execute(
        "UPDATE tasks SET pr=?1 WHERE id='task-a'",
        [
            json!({"url":"https://github.com/example/fixture/pull/42", "head": "a".repeat(40)})
                .to_string(),
        ],
    )
    .unwrap();
    let read = serde_json::to_value(store.lane_sequence(PROJECT, LANE).unwrap()).unwrap();
    assert_eq!(
        read["steps"][0]["leads"][0]["task"],
        json!({"reference":"fixture#1", "state":"reviewing", "prNumber":42, "prUrl":"https://github.com/example/fixture/pull/42"})
    );
    assert!(read["steps"][0]["leads"][1].get("task").is_none());
    // A client can round-trip protected steps without fencing on live details.
    let steps: Vec<SequenceStep> = serde_json::from_value(read["steps"].clone()).unwrap();
    store
        .set_lane_sequence(PROJECT, LANE, 1, steps, "Keep the sequence", STAMP)
        .unwrap();
    phase(&db, "task-a", "done");
    let read = store.lane_sequence(PROJECT, LANE).unwrap();
    assert_eq!(read.steps[0].leads[0].task.as_ref().unwrap().state, "done");
}

#[test]
fn ready_wakeup_tracks_remaining_promotions_and_next_stage() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(
        &mut store,
        vec![stage("first", &["a", "b"]), stage("next", &["c"])],
    );
    grant(&mut store, "grant", 1);
    let wake = attention(&store)[0]["id"].as_str().unwrap().to_owned();
    let a = request(
        &assess(
            &mut store,
            "a",
            fence("first", "grant", 1),
            AssessmentOutcome::Ready,
            None,
        )
        .unwrap(),
    );
    let b = request(
        &assess(
            &mut store,
            "b",
            fence("first", "grant", 1),
            AssessmentOutcome::Ready,
            None,
        )
        .unwrap(),
    );
    promote(&mut store, "a", "task-a", Some(&a), head()).unwrap();
    assert!(
        store
            .prepare_lane_tell(&wake, None, 100_000, |_| SequenceTaskWait::Unobserved)
            .unwrap()
            .is_some()
    );
    assert_eq!(attention(&store).len(), 1);
    promote(&mut store, "b", "task-b", Some(&b), head()).unwrap();
    assert!(attention(&store).is_empty());
    assert!(
        store
            .prepare_lane_tell(&wake, None, 100_000, |_| SequenceTaskWait::Unobserved)
            .unwrap()
            .is_none()
    );

    // A legacy pending wakeup is rechecked and retired at delivery time too.
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.execute(
        "UPDATE lane_step_wakeups SET settled_at=NULL WHERE id=?1",
        [&wake],
    )
    .unwrap();
    db.execute(
        "UPDATE project_tell_deliveries SET state=json_quote('Pending'),retry_at=100 WHERE id=?1",
        [&wake],
    )
    .unwrap();
    assert!(
        store
            .prepare_lane_tell(&wake, None, 100_000, |_| SequenceTaskWait::Unobserved)
            .unwrap()
            .is_none()
    );
    assert!(attention(&store).is_empty());
    phase(&db, "task-a", "done");
    phase(&db, "task-b", "done");
    assert!(reconcile(&mut store));
    let next = attention(&store);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0]["stepId"], "next");
    assert!(
        store
            .prepare_lane_tell(next[0]["id"].as_str().unwrap(), None, 60_200, |_| {
                SequenceTaskWait::Unobserved
            })
            .unwrap()
            .is_some()
    );
}

/// Promote one stage lead in a second lane, as `task-x`.
fn promote_other_lane_stage(store: &mut Store) {
    store
        .put_lane(
            PROJECT,
            "other",
            0,
            LaneDocument {
                title: "Other".into(),
                aim: "Ship other work".into(),
                document: String::new(),
            },
            STAMP,
        )
        .unwrap();
    store
        .add_item_with_author_project(
            PROJECT,
            "x".into(),
            ItemKind::Lead,
            ItemContent {
                title: "x".into(),
                body: "Original brief".into(),
                lanes: vec!["other".into()],
            },
            None,
            STAMP,
        )
        .unwrap();
    store
        .set_lane_sequence(
            PROJECT,
            "other",
            0,
            vec![stage("other-first", &["x"])],
            "Other sequence",
            STAMP,
        )
        .unwrap();
    store
        .authorize_lane_sequence(
            PROJECT,
            "other",
            1,
            "other-grant",
            "operator",
            "Proceed",
            STAMP,
        )
        .unwrap();
    let item_version = store
        .items_with_times(PROJECT)
        .unwrap()
        .into_iter()
        .find(|saved| saved.item.id == "x")
        .unwrap()
        .version;
    let x = store
        .assess_sequence_lead(
            &source("x"),
            "other",
            REPO,
            SequenceAssessmentInput {
                fence: fence("other-first", "other-grant", 1),
                item_version,
                repository: None,
                head: head(),
                outcome: AssessmentOutcome::Ready,
                reason: "Observed integration and queue evidence".into(),
                repaired_brief: None,
            },
            STAMP,
        )
        .unwrap();
    let other = SequencePromotion {
        lane: "other".into(),
        fence: x.fence.clone(),
        assessment_id: x.id.clone(),
    };
    promote(store, "x", "task-x", Some(&other), head()).unwrap();
}

#[test]
fn earlier_stage_tasks_name_linked_stages_before_the_task_in_its_lane() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(
        &mut store,
        vec![stage("first", &["a", "b"]), stage("next", &["c"])],
    );
    grant(&mut store, "grant", 1);
    let a = assess(
        &mut store,
        "a",
        fence("first", "grant", 1),
        AssessmentOutcome::Ready,
        None,
    )
    .unwrap();
    let b = assess(
        &mut store,
        "b",
        fence("first", "grant", 1),
        AssessmentOutcome::Ready,
        None,
    )
    .unwrap();
    promote(&mut store, "a", "task-a", Some(&request(&a)), head()).unwrap();
    promote(&mut store, "b", "task-b", Some(&request(&b)), head()).unwrap();
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    phase(&db, "task-a", "done");
    phase(&db, "task-b", "done");
    drop(db);
    assert!(reconcile(&mut store));
    let c = assess(
        &mut store,
        "c",
        fence("next", "grant", 1),
        AssessmentOutcome::Ready,
        None,
    )
    .unwrap();
    promote(&mut store, "c", "task-c", Some(&request(&c)), head()).unwrap();

    assert_eq!(
        store.earlier_stage_tasks("task-c").unwrap(),
        vec![
            EarlierStageTask {
                task_id: "task-a".into(),
                position: 0,
            },
            EarlierStageTask {
                task_id: "task-b".into(),
                position: 0,
            },
        ]
    );
    assert!(store.earlier_stage_tasks("task-a").unwrap().is_empty());
    assert!(store.earlier_stage_tasks("not-a-stage").unwrap().is_empty());

    // A stage promoted in another lane is never earlier in this lane.
    promote_other_lane_stage(&mut store);
    assert!(store.earlier_stage_tasks("task-x").unwrap().is_empty());
    assert_eq!(store.earlier_stage_tasks("task-c").unwrap().len(), 2);

    // A later revision keeps task-c linked, so each predecessor is still named once.
    let current = store.lane_sequence(PROJECT, LANE).unwrap();
    store
        .edit_lane_sequence_step(
            PROJECT,
            LANE,
            current.revision,
            SequenceStepEdit::Append {
                step: SequenceStep {
                    step_type: "checkpoint".into(),
                    kind: Some("operator_review".into()),
                    ..stage("review", &[])
                },
            },
            "Add a later stage",
            STAMP,
        )
        .unwrap();
    assert_eq!(
        store.earlier_stage_tasks("task-c").unwrap(),
        vec![
            EarlierStageTask {
                task_id: "task-a".into(),
                position: 0,
            },
            EarlierStageTask {
                task_id: "task-b".into(),
                position: 0,
            },
        ]
    );
}

#[test]
fn pending_lane_tell_without_attention_leaves_the_queue() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(&mut store, vec![stage("first", &["a"])]);
    grant(&mut store, "grant", 1);
    let pending = store.next_tell().unwrap().unwrap();

    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    assert_eq!(
        db.execute("DELETE FROM lane_step_wakeups WHERE id=?1", [&pending.id])
            .unwrap(),
        1
    );
    assert!(
        store
            .prepare_lane_tell(&pending.id, None, pending.retry_at.unwrap(), |_| {
                SequenceTaskWait::Unobserved
            })
            .unwrap()
            .is_none()
    );
    assert!(store.next_tell().unwrap().is_none());
    let delivery = store.tell_batch(&pending.id).unwrap().pop().unwrap();
    assert!(matches!(delivery.state, TellState::Superseded));
    assert_eq!(delivery.retry_at, None);
}

#[test]
fn a_stage_requires_current_authorization_and_every_current_assessment() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    let steps = vec![
        stage("first", &["a", "b"]),
        checkpoint("review"),
        stage("beyond", &["c"]),
    ];
    fixture(&mut store, steps.clone());
    let first = fence("first", "grant", 1);
    assert!(
        assess(
            &mut store,
            "a",
            first.clone(),
            AssessmentOutcome::Ready,
            None
        )
        .is_err()
    );
    assert!(promote(&mut store, "a", "invalid", None, head()).is_err());
    assert!(!reconcile(&mut store));
    assert!(attention(&store).is_empty());
    grant(&mut store, "grant", 1);
    assert!(
        assess(
            &mut store,
            "c",
            fence("beyond", "grant", 1),
            AssessmentOutcome::Ready,
            None
        )
        .is_err()
    );
    let a = assess(
        &mut store,
        "a",
        first.clone(),
        AssessmentOutcome::Ready,
        None,
    )
    .unwrap();
    assert!(promote(&mut store, "a", "invalid", Some(&request(&a)), head()).is_err());
    assess(&mut store, "b", first, AssessmentOutcome::Ready, None).unwrap();
    assert!(
        promote(
            &mut store,
            "a",
            "invalid",
            Some(&request(&a)),
            "b".repeat(40).parse().unwrap()
        )
        .is_err()
    );
    store
        .set_lane_sequence(PROJECT, LANE, 1, steps, "Revise upcoming work", STAMP)
        .unwrap();
    assert!(promote(&mut store, "a", "invalid", Some(&request(&a)), head()).is_err());
    assert!(promote(&mut store, "a", "invalid", None, head()).is_err());
    assert!(!reconcile(&mut store));
    assert!(attention(&store).is_empty());
    assert!(store.row("invalid").unwrap().is_none());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise the same stage through competing writers and restart"
)]
fn competing_writers_restart_and_settle_only_after_all_linked_tasks_finish() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(
        &mut store,
        vec![
            stage("first", &["a", "b"]),
            stage("next", &["c"]),
            checkpoint("review"),
            stage("beyond", &["d"]),
        ],
    );
    grant(&mut store, "grant", 1);
    let a = request(
        &assess(
            &mut store,
            "a",
            fence("first", "grant", 1),
            AssessmentOutcome::Ready,
            None,
        )
        .unwrap(),
    );
    let b = request(
        &assess(
            &mut store,
            "b",
            fence("first", "grant", 1),
            AssessmentOutcome::Ready,
            None,
        )
        .unwrap(),
    );
    let start = Barrier::new(2);
    let winners: Vec<_> = thread::scope(|scope| {
        ["candidate-one", "candidate-two"]
            .into_iter()
            .map(|id| {
                let (storage, start, a) = (&storage, &start, &a);
                scope.spawn(move || {
                    let mut store = Store::open(storage).unwrap();
                    start.wait();
                    promote(&mut store, "a", id, Some(a), head())
                        .is_ok()
                        .then_some(id)
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|thread| thread.join().unwrap())
            .collect()
    });
    assert_eq!(winners.len(), 1);
    let winner = winners[0];
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    phase(&db, winner, "done");
    assert!(!reconcile(&mut store));
    assert_eq!(store.lane_sequence(PROJECT, LANE).unwrap().status, "active");
    assert_eq!(attention(&store)[0]["stepId"], "first");
    promote(&mut store, "b", "task-b", Some(&b), head()).unwrap();
    phase(&db, "task-b", "done");
    drop(store);
    let mut store = Store::open(&storage).unwrap();
    assert!(reconcile(&mut store));
    let next = attention(&store).pop().unwrap();
    assert_eq!(next["predecessor"], "first");
    assert_eq!(next["successor"], "next");
    assert_eq!(next["evidence"].as_array().unwrap().len(), 2);
    assert!(!reconcile(&mut store));
    assert_eq!(attention(&store), std::slice::from_ref(&next));

    let wake = next["id"].as_str().unwrap();
    let notice = QuestionDelivery {
        thread: "planner".into(),
        command: "seeded-intent".into(),
        payload: "{}".into(),
        last_send_at_ms: Some(60_200),
    };
    store
        .settle_tells(
            TellRows::Receipt(wake),
            TellDispatch::Send {
                notice: notice.clone(),
                handle: "r12345678".into(),
            },
            60_200,
        )
        .unwrap();
    drop(store);
    let mut store = Store::open(&storage).unwrap();
    assert!(!reconcile(&mut store));
    let batch = store.tell_batch(wake).unwrap();
    assert_eq!(batch.len(), 1);
    assert!(
        matches!(&batch[0].state, TellState::InFlight(attempt) if attempt.command == notice.command)
    );

    let c = request(
        &assess(
            &mut store,
            "c",
            fence("next", "grant", 1),
            AssessmentOutcome::Ready,
            None,
        )
        .unwrap(),
    );
    promote(&mut store, "c", "task-c", Some(&c), head()).unwrap();
    phase(&db, "task-c", "done");
    assert!(reconcile(&mut store));
    let read = store.lane_sequence(PROJECT, LANE).unwrap();
    assert_eq!(read.steps[2].status, "reached");
    assert_eq!(read.steps[3].status, "pending");
    assert_eq!(read.authorization.unwrap().state, "superseded");
    let reached = attention(&store);
    assert_eq!(reached.len(), 1);
    assert_eq!(reached[0]["transition"], "reached");
    assert_eq!(reached[0]["boundary"], "review");
    assert!(
        assess(
            &mut store,
            "d",
            fence("beyond", "grant", 1),
            AssessmentOutcome::Ready,
            None
        )
        .is_err()
    );
    assert!(!reconcile(&mut store));
    assert_eq!(attention(&store), reached);
}

#[test]
fn parked_lead_and_unrecovered_task_wait_halt_then_recover_at_the_same_barrier() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(&mut store, vec![stage("first", &["a"])]);
    store
        .set_item_state(
            PROJECT,
            "a",
            ItemState::Parked {
                reason: "Resolve ownership".into(),
                revisit_at: None,
            },
            STAMP,
        )
        .unwrap();
    grant(&mut store, "grant", 1);
    let halted = attention(&store);
    assert_eq!(halted[0]["transition"], "halted");
    assert!(
        halted[0]["evidence"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("Resolve ownership")
    );
    assert!(!reconcile(&mut store));
    store.reopen_item(PROJECT, "a", None, None, STAMP).unwrap();
    assert!(reconcile(&mut store));
    let a = request(
        &assess(
            &mut store,
            "a",
            fence("first", "grant", 1),
            AssessmentOutcome::Ready,
            None,
        )
        .unwrap(),
    );
    promote(&mut store, "a", "task-a", Some(&a), head()).unwrap();
    store
        .reconcile_sequences(
            300,
            |_| true,
            |_| SequenceTaskWait::Blocked {
                state: "workspace_blocked".into(),
                reason: "Inspect checkout ownership before Recheck".into(),
            },
        )
        .unwrap();
    let halt = attention(&store);
    assert_eq!(halt.len(), 1);
    assert_eq!(halt[0]["evidence"][0]["taskId"], "task-a");
    assert_eq!(halt[0]["evidence"][0]["state"], "workspace_blocked");
    drop(store);
    let mut store = Store::open(&storage).unwrap();
    assert!(!reconcile(&mut store));
    assert_eq!(attention(&store), halt);
    assert!(
        store
            .reconcile_sequences(400, |_| true, |_| SequenceTaskWait::Clear)
            .unwrap()
    );
    assert_eq!(store.lane_sequence(PROJECT, LANE).unwrap().status, "active");
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    phase(&db, "task-a", "done");
    assert!(reconcile(&mut store));
    assert_eq!(attention(&store)[0]["transition"], "drained");
    assert_eq!(
        store.lane_sequence(PROJECT, LANE).unwrap().status,
        "complete"
    );
}

#[test]
fn linked_failure_and_cancellation_never_advance_the_stage() {
    for (terminal_state, evidence) in [
        ("error", "failed"),
        ("cancelled", "cancelled"),
        ("blocked", "blocked"),
    ] {
        let scratch = tempfile::tempdir().unwrap();
        let storage = fixture_storage(scratch.path());
        let mut store = Store::open(&storage).unwrap();
        fixture(
            &mut store,
            vec![stage("first", &["a"]), stage("next", &["b"])],
        );
        grant(&mut store, "grant", 1);
        let a = request(
            &assess(
                &mut store,
                "a",
                fence("first", "grant", 1),
                AssessmentOutcome::Ready,
                None,
            )
            .unwrap(),
        );
        promote(&mut store, "a", "task-a", Some(&a), head()).unwrap();
        let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
        let reason = "The worker could not verify the fixture artifact.";
        if terminal_state != "cancelled" {
            let admitted = row(&store, "task-a").task;
            let report = Task::new_report_only(
                admitted.identity().clone(),
                admitted.brief().text.clone(),
                PROJECT.into(),
                None,
            );
            let mut stored_report = json!(report.report_task().unwrap());
            stored_report["failure"] = json!(reason);
            db.execute(
                "UPDATE tasks SET report_task=?1 WHERE id='task-a'",
                [stored_report.to_string()],
            )
            .unwrap();
        }
        phase(&db, "task-a", terminal_state);
        assert!(reconcile(&mut store));
        assert!(!reconcile(&mut store));
        let halted = attention(&store);
        assert_eq!(halted.len(), 1);
        assert_eq!(halted[0]["evidence"][0]["state"], evidence);
        if terminal_state == "cancelled" {
            assert!(
                halted[0]["evidence"][0]["reason"]
                    .as_str()
                    .unwrap()
                    .contains("cancelled")
            );
        } else {
            assert_eq!(halted[0]["evidence"][0]["reason"], reason);
        }
        assert_eq!(
            store.lane_sequence(PROJECT, LANE).unwrap().steps[1].status,
            "pending"
        );
    }
}

#[test]
fn mundane_repairs_are_versioned_and_material_drift_needs_operator_acknowledgement() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(
        &mut store,
        vec![stage("first", &["a", "b"]), checkpoint("review")],
    );
    grant(&mut store, "grant", 1);
    let original = fence("first", "grant", 1);
    let repaired = "Repaired brief with queue dependencies";
    let a = assess(
        &mut store,
        "a",
        original.clone(),
        AssessmentOutcome::Repaired,
        Some(repaired),
    )
    .unwrap();
    assert!(a.previous_item_version.unwrap() < a.item_version);
    assert_eq!(
        store.item(PROJECT, "a").unwrap().unwrap().content.body,
        repaired
    );
    assess(
        &mut store,
        "b",
        original,
        AssessmentOutcome::MaterialDrift,
        None,
    )
    .unwrap();
    assert!(!reconcile(&mut store));
    let wake = attention(&store).pop().unwrap();
    assert_eq!(wake["evidence"][0]["state"], "material_drift");
    assert_eq!(
        store
            .lane_sequence(PROJECT, LANE)
            .unwrap()
            .authorization
            .unwrap()
            .state,
        "revoked"
    );
    assert!(promote(&mut store, "a", "task-a", Some(&request(&a)), head()).is_err());
    assert!(
        store
            .authorize_lane_sequence(PROJECT, LANE, 1, "unsafe", "operator", "Proceed", STAMP)
            .is_err()
    );
    let sequence = store.lane_sequence(PROJECT, LANE).unwrap();
    assert_eq!(sequence.handoff.unwrap().wakeup_id, wake["id"]);
    assert!(store.decisions(PROJECT, true).unwrap().is_empty());
    go_ahead(&mut store, "relayed", 1, "first", wake["id"].as_str()).unwrap();
    let resumed = store.lane_sequence(PROJECT, LANE).unwrap();
    let authorization = resumed.authorization.unwrap();
    assert_eq!(authorization.start_step_id, "first");
    assert_eq!(authorization.end_step_id.as_deref(), Some("review"));
    assert!(resumed.material_drift_wakeup_id.is_none());
    assert!(promote(&mut store, "a", "task-a", Some(&request(&a)), head()).is_err());
    let updated = fence("first", &authorization.id, 1);
    let a = request(
        &assess(
            &mut store,
            "a",
            updated.clone(),
            AssessmentOutcome::Ready,
            None,
        )
        .unwrap(),
    );
    assess(&mut store, "b", updated, AssessmentOutcome::Ready, None).unwrap();
    promote(&mut store, "a", "task-a", Some(&a), head()).unwrap();
}

#[test]
fn regrant_wakes_the_remaining_leads_of_a_partially_promoted_stage() {
    for revise in [false, true] {
        let scratch = tempfile::tempdir().unwrap();
        let storage = fixture_storage(scratch.path());
        let mut store = Store::open(&storage).unwrap();
        fixture(
            &mut store,
            vec![stage("first", &["a", "b"]), checkpoint("review")],
        );
        grant(&mut store, "original", 1);
        let original = fence("first", "original", 1);
        let a = assess(
            &mut store,
            "a",
            original.clone(),
            AssessmentOutcome::Ready,
            None,
        )
        .unwrap();
        let b = assess(&mut store, "b", original, AssessmentOutcome::Ready, None).unwrap();
        promote(&mut store, "a", "task-a", Some(&request(&a)), head()).unwrap();
        let first_wakeup = attention(&store).pop().unwrap();

        let current = if revise {
            let mut steps = store.lane_sequence(PROJECT, LANE).unwrap().steps;
            steps[1].instructions = "Confirm the stage outcome".into();
            store
                .set_lane_sequence(PROJECT, LANE, 1, steps, "Update the checkpoint", STAMP)
                .unwrap()
        } else {
            store
                .revoke_lane_sequence(PROJECT, LANE, 1, "original", "Pause promotion", STAMP)
                .unwrap()
        };
        assert_eq!(current.status, "active");
        assert!(!reconcile(&mut store));
        assert!(attention(&store).is_empty());

        grant(&mut store, "resumed", current.revision);
        let wakes = attention(&store);
        assert_eq!(wakes.len(), 1);
        let wake = &wakes[0];
        assert_ne!(wake["id"], first_wakeup["id"]);
        assert_eq!(wake["authorizationId"], "resumed");
        assert_eq!(wake["revision"], current.revision);
        assert_eq!(wake["transition"], "ready");
        assert_eq!(wake["evidence"][0]["taskId"], "task-a");
        assert_eq!(wake["evidence"][1]["state"], "awaiting_promotion");
        assert!(promote(&mut store, "b", "task-b", Some(&request(&b)), head()).is_err());
        drop(store);

        let mut store = Store::open(&storage).unwrap();
        assert!(!reconcile(&mut store));
        assert_eq!(attention(&store), wakes);
        let tell = store.tell_batch(wake["id"].as_str().unwrap()).unwrap();
        assert_eq!(tell.len(), 1);
        assert!(matches!(tell[0].state, TellState::Pending));
        let resumed = fence("first", "resumed", current.revision);
        let b = assess(&mut store, "b", resumed, AssessmentOutcome::Ready, None).unwrap();
        promote(&mut store, "b", "task-b", Some(&request(&b)), head()).unwrap();
    }
}

fn drift_receipt(store: &Store) -> Option<String> {
    store
        .lane_sequence(PROJECT, LANE)
        .unwrap()
        .material_drift_wakeup_id
}

#[test]
fn regrant_acknowledges_only_the_latest_material_drift() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(&mut store, vec![stage("first", &["a", "b"])]);
    grant(&mut store, "original", 1);
    let drift = assess(
        &mut store,
        "a",
        fence("first", "original", 1),
        AssessmentOutcome::MaterialDrift,
        None,
    )
    .unwrap();
    let receipt = drift_receipt(&store).unwrap();
    store
        .set_item_state(
            PROJECT,
            "b",
            ItemState::Parked {
                reason: "Resolve dependency".into(),
                revisit_at: None,
            },
            STAMP,
        )
        .unwrap();
    assert!(reconcile(&mut store));
    assert_eq!(drift_receipt(&store).as_deref(), Some(receipt.as_str()));
    assert!(store.decisions(PROJECT, true).unwrap().is_empty());
    let resumed = store
        .authorize_lane_sequence_fenced(
            PROJECT,
            LANE,
            SequenceGrantFence {
                revision: 1,
                start_step_id: Some("first"),
                material_drift_wakeup_id: Some(&receipt),
            },
            "resumed",
            "operator",
            "Accept drift",
            WriteAt {
                at_ms: STAMP.at_ms - 1,
                ..STAMP
            },
        )
        .unwrap();
    assert_eq!(resumed.status, "halted");
    assert!(resumed.material_drift_wakeup_id.is_none());
    assert!(
        resumed
            .assessments
            .iter()
            .any(|assessment| assessment.id == drift.id)
    );
    let wakes = attention(&store);
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0]["evidence"][0]["state"], "awaiting_promotion");
    assert_eq!(wakes[0]["evidence"][1]["state"], "unpromotable");

    store
        .revoke_lane_sequence(PROJECT, LANE, 1, "resumed", "Pause promotion", STAMP)
        .unwrap();
    drop(store);
    let mut store = Store::open(&storage).unwrap();
    assert!(!reconcile(&mut store));
    assert!(drift_receipt(&store).is_none());
    store.reopen_item(PROJECT, "b", None, None, STAMP).unwrap();
    grant(&mut store, "later", 1);
    assert_eq!(
        store.lane_sequence(PROJECT, LANE).unwrap().status,
        "pending"
    );

    assess(
        &mut store,
        "b",
        fence("first", "later", 1),
        AssessmentOutcome::MaterialDrift,
        None,
    )
    .unwrap();
    let new_receipt = drift_receipt(&store).unwrap();
    assert_ne!(new_receipt, receipt);
    assert!(matches!(
        store.authorize_lane_sequence_fenced(
            PROJECT,
            LANE,
            SequenceGrantFence {
                revision: 1,
                start_step_id: Some("first"),
                material_drift_wakeup_id: Some(&receipt),
            },
            "stale",
            "operator",
            "Replay old drift",
            STAMP,
        ),
        Err(StoreError::SequenceFence(_))
    ));
}

#[test]
fn schema_twenty_one_authorization_recovers_its_initial_wakeup_on_restart() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(&mut store, vec![stage("first", &["a"])]);
    grant(&mut store, "legacy-grant", 1);
    drop(store);
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.execute_batch(
        "DROP VIEW lane_wakeup_deliveries;
         DROP TABLE lane_runway_wakeups;
         DROP TABLE lane_runway_loop;
         DROP TABLE lane_step_wakeups;
         DROP INDEX lane_step_leads_item;
         ALTER TABLE checkpoint_checkins DROP COLUMN handoff_actor;
         DELETE FROM project_tell_deliveries WHERE id LIKE 'lane-wakeup-%';
         DELETE FROM project_tell_requests WHERE key LIKE 'lane-wakeup-%';
         PRAGMA user_version=21;",
    )
    .unwrap();
    drop(db);
    let mut store = Store::open(&storage).unwrap();
    assert!(reconcile(&mut store));
    let pending = attention(&store);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["authorizationId"], "legacy-grant");
    assert!(!reconcile(&mut store));
    assert_eq!(attention(&store), pending);
}

#[test]
fn task_failure_fences_promotion_even_before_the_next_reconcile() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(&mut store, vec![stage("first", &["a", "b"])]);
    grant(&mut store, "grant", 1);
    let a = request(
        &assess(
            &mut store,
            "a",
            fence("first", "grant", 1),
            AssessmentOutcome::Ready,
            None,
        )
        .unwrap(),
    );
    let b = request(
        &assess(
            &mut store,
            "b",
            fence("first", "grant", 1),
            AssessmentOutcome::Ready,
            None,
        )
        .unwrap(),
    );
    promote(&mut store, "a", "first-task", Some(&a), head()).unwrap();
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    phase(&db, "first-task", "cancelled");
    assert!(matches!(
        promote(&mut store, "b", "second-task", Some(&b), head()),
        Err(StoreError::SequenceFence(_))
    ));
    assert!(store.row("second-task").unwrap().is_none());
    assert!(reconcile(&mut store));
    assert_eq!(attention(&store)[0]["transition"], "halted");
}

/// The planner's relayed go-ahead, as `lane.sequence.authorize --relayed` sends it.
/// `start` is the open check-in's step, which the command must name.
fn go_ahead(
    store: &mut Store,
    id: &str,
    revision: i64,
    start: &str,
    drift: Option<&str>,
) -> Result<LaneSequence, StoreError> {
    store.authorize_lane_sequence_fenced(
        PROJECT,
        LANE,
        SequenceGrantFence {
            revision,
            start_step_id: Some(start),
            material_drift_wakeup_id: drift,
        },
        id,
        "operator instruction relayed by planner test: Proceed",
        "Operator authorized the sequence",
        STAMP,
    )
}

#[test]
fn checkpoint_waits_for_the_planner_thread_without_an_inbox_decision() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(
        &mut store,
        vec![
            checkpoint("review"),
            stage("ship", &["a"]),
            checkpoint("verify"),
        ],
    );
    grant(&mut store, "initial", 1);
    assert!(reconcile(&mut store));
    let waiting = store.lane_sequence(PROJECT, LANE).unwrap();
    assert_eq!(waiting.status, "reached");
    let checkin = waiting.handoff.unwrap();
    assert_eq!(checkin.revision, 1);
    assert!(checkin.decision_id.is_none());
    assert!(store.decisions(PROJECT, true).unwrap().is_empty());
    assert!(matches!(
        store.checkin_decision_id(PROJECT, &checkin.id),
        Err(StoreError::SequenceFence(_))
    ));
    assert!(matches!(
        store.prepare_checkpoint_handoff(
            PROJECT,
            LANE,
            CheckpointHandoffInput {
                revision: 1,
                wakeup_id: checkin.wakeup_id.clone(),
                previous_summary: None,
                summary: "Review outcomes.".into(),
                recommendation: None,
            },
            STAMP,
        ),
        Err(StoreError::SequenceFence(_))
    ));
    assert_eq!(attention(&store)[0]["transition"], "reached");
    assert!(!reconcile(&mut store));
    assert!(store.decisions(PROJECT, true).unwrap().is_empty());

    let saved = go_ahead(&mut store, "relayed", 1, "review", None).unwrap();
    assert_eq!(saved.steps[0].status, "done");
    assert!(saved.handoff.is_none());
    let authorization = saved.authorization.unwrap();
    assert_eq!(authorization.state, "active");
    assert_eq!(authorization.start_step_id, "ship");
    assert_eq!(authorization.end_step_id.as_deref(), Some("verify"));
    assert!(store.decisions(PROJECT, true).unwrap().is_empty());
    assert!(go_ahead(&mut store, "again", 1, "review", None).is_err());
    let wakes = attention(&store);
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0]["successor"], "ship");
}

#[test]
fn revised_checkpoint_is_reraised_and_fences_stale_go_aheads() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(&mut store, vec![checkpoint("review"), checkpoint("verify")]);
    grant(&mut store, "initial", 1);
    reconcile(&mut store);
    let stale = store.lane_sequence(PROJECT, LANE).unwrap().handoff.unwrap();
    let mut steps = store.lane_sequence(PROJECT, LANE).unwrap().steps;
    steps[1].title = "Revised verification".into();
    store
        .set_lane_sequence(PROJECT, LANE, 1, steps, "Revise the next checkpoint", STAMP)
        .unwrap();
    assert!(go_ahead(&mut store, "stale", 1, "review", None).is_err());
    let revised = store.lane_sequence(PROJECT, LANE).unwrap();
    assert_eq!(revised.revision, 2);
    let reraised = revised.handoff.unwrap();
    assert_eq!(reraised.revision, 2);
    assert_ne!(reraised.id, stale.id);
    go_ahead(&mut store, "fresh", 2, "review", None).unwrap();
    let reached = store.lane_sequence(PROJECT, LANE).unwrap();
    assert_eq!(reached.status, "reached");
    assert_eq!(reached.barrier.as_deref(), Some("verify"));
    go_ahead(&mut store, "final", 2, "verify", None).unwrap();
    assert_eq!(
        store.lane_sequence(PROJECT, LANE).unwrap().status,
        "complete"
    );
    assert_eq!(attention(&store)[0]["transition"], "drained");
}

#[test]
fn drift_check_in_lets_the_planner_revise_the_stage_before_a_fresh_go_ahead() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(
        &mut store,
        vec![stage("first", &["a"]), checkpoint("review")],
    );
    grant(&mut store, "initial", 1);
    assess(
        &mut store,
        "a",
        fence("first", "initial", 1),
        AssessmentOutcome::MaterialDrift,
        None,
    )
    .unwrap();
    let checkin = store.lane_sequence(PROJECT, LANE).unwrap().handoff.unwrap();
    assert!(checkin.decision_id.is_none());
    assert!(store.decisions(PROJECT, true).unwrap().is_empty());
    assert!(!reconcile(&mut store));
    assert!(go_ahead(&mut store, "unacknowledged", 1, "first", None).is_err());
    store
        .set_lane_sequence(
            PROJECT,
            LANE,
            1,
            vec![checkpoint("review")],
            "Replace the drifted stage",
            STAMP,
        )
        .unwrap();
    assert!(
        store
            .lane_sequence(PROJECT, LANE)
            .unwrap()
            .handoff
            .is_none()
    );
    grant(&mut store, "fresh", 2);
    assert!(reconcile(&mut store));
    assert_eq!(
        store.lane_sequence(PROJECT, LANE).unwrap().status,
        "reached"
    );
    assert!(store.decisions(PROJECT, true).unwrap().is_empty());
}

#[test]
fn consecutive_checkpoints_each_need_their_own_go_ahead() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(&mut store, vec![checkpoint("first"), checkpoint("second")]);
    grant(&mut store, "initial", 1);
    assert!(reconcile(&mut store));
    let waiting = store.lane_sequence(PROJECT, LANE).unwrap();
    assert_eq!(waiting.handoff.as_ref().unwrap().step_id, "first");

    // A go-ahead that names no step is refused, so it cannot pass a check-in
    // by accident.
    assert!(matches!(
        store.authorize_lane_sequence_fenced(
            PROJECT,
            LANE,
            SequenceGrantFence {
                revision: 1,
                start_step_id: None,
                material_drift_wakeup_id: None,
            },
            "unnamed",
            "operator instruction relayed by planner test: Proceed",
            "Operator authorized the sequence",
            STAMP,
        ),
        Err(StoreError::SequenceFence(_))
    ));

    // The first go-ahead passes the first checkpoint and reaches the second at
    // the same revision.
    go_ahead(&mut store, "first-ok", 1, "first", None).unwrap();
    let second = store.lane_sequence(PROJECT, LANE).unwrap();
    assert_eq!(second.status, "reached");
    assert_eq!(second.barrier.as_deref(), Some("second"));
    assert_eq!(second.handoff.as_ref().unwrap().step_id, "second");

    // A lost response retried with the same request is refused rather than
    // passing the second checkpoint on the first conversation's approval.
    assert!(go_ahead(&mut store, "retry", 1, "first", None).is_err());
    let unchanged = store.lane_sequence(PROJECT, LANE).unwrap();
    assert_eq!(unchanged.barrier.as_deref(), Some("second"));
    assert_eq!(unchanged.handoff.as_ref().unwrap().step_id, "second");

    go_ahead(&mut store, "second-ok", 1, "second", None).unwrap();
    assert_eq!(
        store.lane_sequence(PROJECT, LANE).unwrap().status,
        "complete"
    );
}

#[test]
fn terminal_go_ahead_keeps_its_relayed_provenance_across_restart() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(&mut store, vec![checkpoint("review")]);
    grant(&mut store, "initial", 1);
    assert!(reconcile(&mut store));
    go_ahead(&mut store, "final", 1, "review", None).unwrap();
    drop(store);

    let store = Store::open(&storage).unwrap();
    let sequence = store.lane_sequence(PROJECT, LANE).unwrap();
    assert_eq!(sequence.status, "complete");
    let authorization = sequence.authorization.unwrap();
    assert_eq!(authorization.id, "final");
    assert_eq!(authorization.start_step_id, "review");
    assert_eq!(authorization.actor, "planner");
    assert_eq!(
        authorization.source,
        "operator instruction relayed by planner test: Proceed"
    );
    assert_eq!(authorization.reason, "Operator authorized the sequence");
    assert_eq!(authorization.state, "superseded");
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise the complete revision history"
)]
fn atomic_step_edits_fence_revisions_and_authorization() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(
        &mut store,
        vec![
            stage("first", &["a"]),
            checkpoint("gate"),
            checkpoint("later"),
        ],
    );
    grant(&mut store, "grant", 1);
    let saved = store
        .edit_lane_sequence_step(
            PROJECT,
            LANE,
            1,
            SequenceStepEdit::Append {
                step: checkpoint("appended"),
            },
            "append",
            STAMP,
        )
        .unwrap();
    assert_eq!(saved.revision, 2);
    let auth = saved.authorization.unwrap();
    assert_eq!(auth.state, "active");
    assert_eq!(auth.end_step_id.as_deref(), Some("gate"));
    assert!(matches!(
        store.edit_lane_sequence_step(
            PROJECT,
            LANE,
            1,
            SequenceStepEdit::Remove {
                step_id: "later".into()
            },
            "stale",
            STAMP
        ),
        Err(StoreError::SequenceConflict { current: 2 })
    ));
    let saved = store
        .edit_lane_sequence_step(
            PROJECT,
            LANE,
            2,
            SequenceStepEdit::Insert {
                before_step_id: "gate".into(),
                step: checkpoint("inserted"),
            },
            "insert",
            STAMP,
        )
        .unwrap();
    assert_eq!(saved.revision, 3);
    assert_eq!(saved.authorization.unwrap().state, "revoked");
    let saved = store
        .edit_lane_sequence_step(
            PROJECT,
            LANE,
            3,
            SequenceStepEdit::Remove {
                step_id: "inserted".into(),
            },
            "remove",
            STAMP,
        )
        .unwrap();
    assert_eq!(saved.revision, 4);
    assert_eq!(
        saved
            .steps
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        vec!["first", "gate", "later", "appended"]
    );
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    let reasons: Vec<String> = db
        .prepare("SELECT reason FROM lane_sequence_revisions ORDER BY revision")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        reasons,
        vec![
            "Initial sequence",
            "append [authorization: kept]",
            "insert [authorization: ended]",
            "remove [authorization: absent]"
        ]
    );
    for status in ["active", "done", "reached"] {
        db.execute(
            "UPDATE lane_steps SET status=?1 WHERE id='first' AND revision=4",
            [status],
        )
        .unwrap();
        assert!(matches!(
            store.edit_lane_sequence_step(
                PROJECT,
                LANE,
                4,
                SequenceStepEdit::Insert {
                    before_step_id: "first".into(),
                    step: checkpoint("new")
                },
                "insert",
                STAMP
            ),
            Err(StoreError::PlanningInput)
        ));
        assert!(matches!(
            store.edit_lane_sequence_step(
                PROJECT,
                LANE,
                4,
                SequenceStepEdit::Remove {
                    step_id: "first".into()
                },
                "remove",
                STAMP
            ),
            Err(StoreError::PlanningInput)
        ));
    }
}

#[test]
fn append_after_lane_end_does_not_authorize_the_new_step() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(&mut store, vec![stage("first", &["a"])]);
    grant(&mut store, "grant", 1);
    let saved = store
        .edit_lane_sequence_step(
            PROJECT,
            LANE,
            1,
            SequenceStepEdit::Append {
                step: checkpoint("new"),
            },
            "append",
            STAMP,
        )
        .unwrap();
    let auth = saved.authorization.unwrap();
    assert_eq!(auth.state, "active");
    assert_eq!(auth.end_step_id, None);
    assert_eq!(auth.revision, 1);
}

#[test]
fn lane_end_grant_stops_before_appended_stage() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(
        &mut store,
        vec![stage("first", &["a"]), stage("second", &["b"])],
    );
    store
        .set_lane_sequence(
            PROJECT,
            LANE,
            1,
            vec![stage("first", &["a"])],
            "trim",
            STAMP,
        )
        .unwrap();
    grant(&mut store, "grant", 2);
    store
        .edit_lane_sequence_step(
            PROJECT,
            LANE,
            2,
            SequenceStepEdit::Append {
                step: stage("second", &["b"]),
            },
            "append",
            STAMP,
        )
        .unwrap();
    let assessment = request(
        &assess(
            &mut store,
            "a",
            fence("first", "grant", 3),
            AssessmentOutcome::Ready,
            None,
        )
        .unwrap(),
    );
    promote(&mut store, "a", "task-a", Some(&assessment), head()).unwrap();
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    phase(&db, "task-a", "done");
    assert!(reconcile(&mut store));
    let saved = store.lane_sequence(PROJECT, LANE).unwrap();
    assert_eq!(saved.steps[0].status, "done");
    assert_eq!(saved.steps[1].status, "pending");
    let authorization = saved.authorization.unwrap();
    assert_eq!(authorization.state, "superseded");
    assert_eq!(
        authorization.end_reason.as_deref(),
        Some("Authorized segment complete; next step needs a go-ahead")
    );
    let wake = attention(&store);
    assert_eq!(wake.len(), 1);
    assert_eq!(wake[0]["transition"], "authorization_needed");
    assert_eq!(wake[0]["stepId"], "second");
    let id = wake[0]["id"].as_str().unwrap();
    let notice = store
        .prepare_lane_tell(id, None, 60_200, |_| SequenceTaskWait::Unobserved)
        .unwrap()
        .unwrap();
    assert!(notice.contains("go-ahead"), "{notice}");
    assert!(
        assess(
            &mut store,
            "b",
            fence("second", "grant", 3),
            AssessmentOutcome::Ready,
            None
        )
        .is_err()
    );
}

const PEER_PROJECT: &str = "peer-registry-id";
const PEER_LEAD: &str = "peer-lead";

fn peer_checkpoint(store: &mut Store) -> SequenceStep {
    store
        .add_item_with_author_project(
            PEER_PROJECT,
            PEER_LEAD.into(),
            ItemKind::Lead,
            ItemContent {
                title: "Publish peer contract".into(),
                body: "Peer brief".into(),
                lanes: vec![],
            },
            None,
            STAMP,
        )
        .unwrap();
    SequenceStep {
        kind: Some("peer_work".into()),
        targets: vec![PeerTarget {
            key: PeerTargetKey::Lead {
                project_id: PEER_PROJECT.into(),
                lead_id: PEER_LEAD.into(),
            },
            progress: None,
        }],
        ..checkpoint("wait")
    }
}

fn promote_peer(store: &mut Store) -> String {
    let id = "peer-task";
    let peer = Task::new(
        Identity {
            id: id.into(),
            reference: "peer-public".into(),
            repository: "example/peer".into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        "Publish peer contract".into(),
        None,
    );
    store
        .promote_planning_item(
            &ItemSource {
                project_id: PEER_PROJECT.into(),
                item_id: PEER_LEAD.into(),
            },
            PromotionCheck {
                body: "Peer brief",
                version: None,
                source_body: None,
            },
            &peer,
            &event("admitted"),
            STAMP,
            TaskAdmissionFacts::default(),
            None,
        )
        .unwrap();
    id.into()
}

#[test]
fn peer_checkpoint_passes_under_the_same_grant_and_wakes_the_successor_once() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    let mut peer = peer_checkpoint(&mut store);
    let second = "second-peer-task";
    store
        .create_with_facts(
            &task(second, "second-public"),
            &event("admitted"),
            TaskAdmissionFacts::default(),
        )
        .unwrap();
    peer.targets.push(PeerTarget {
        key: PeerTargetKey::Task {
            project_id: PROJECT.into(),
            task_id: second.into(),
        },
        progress: None,
    });
    fixture(
        &mut store,
        vec![peer, stage("next", &["consumer"]), checkpoint("review")],
    );
    grant(&mut store, "grant", 1);
    let waiting = json!(store.lane_sequence(PROJECT, LANE).unwrap());
    assert_eq!(
        waiting["steps"][0]["targets"][0]["progress"]["state"],
        "awaiting_promotion"
    );
    let task = promote_peer(&mut store);
    let pending = json!(store.lane_sequence(PROJECT, LANE).unwrap());
    assert_eq!(pending["authorization"]["endStepId"], "review");
    assert_eq!(
        pending["steps"][0]["targets"][0]["progress"]["taskReference"],
        "peer#1"
    );
    assert_eq!(
        pending["steps"][0]["targets"][0]["progress"]["state"],
        "queued"
    );
    assert_eq!(pending["handoff"], Value::Null);
    assert!(attention(&store).is_empty());
    let extended = store
        .edit_lane_sequence_step(
            PROJECT,
            LANE,
            1,
            SequenceStepEdit::Append {
                step: checkpoint("final-review"),
            },
            "Add a later review",
            STAMP,
        )
        .unwrap();
    assert_eq!(extended.authorization.unwrap().state, "active");
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    phase(&db, &task, "done");
    assert!(!reconcile(&mut store));
    assert!(attention(&store).is_empty());

    phase(&db, second, "done");
    drop(db);
    drop(store);
    let mut store = Store::open(&storage).unwrap();
    assert!(reconcile(&mut store));
    let passed = store.lane_sequence(PROJECT, LANE).unwrap();
    assert_eq!(passed.steps[0].status, "done");
    assert_eq!(passed.barrier.as_deref(), Some("next"));
    assert_eq!(passed.authorization.unwrap().id, "grant");
    let wakes = attention(&store);
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0]["transition"], "ready");
    assert_eq!(wakes[0]["stepId"], "next");
    assert_eq!(wakes[0]["predecessor"], "wait");
    assert_eq!(
        wakes[0]["evidence"][0]["peerTarget"]["projectId"],
        PEER_PROJECT
    );
    drop(store);
    let mut store = Store::open(&storage).unwrap();
    assert!(!reconcile(&mut store));
    assert_eq!(attention(&store), wakes);
    assess(
        &mut store,
        "consumer",
        fence("next", "grant", 2),
        AssessmentOutcome::Ready,
        None,
    )
    .unwrap();
}

#[test]
fn cancelled_peer_reconciles_a_single_halt_after_restart() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    let peer = peer_checkpoint(&mut store);
    fixture(&mut store, vec![peer, stage("next", &["consumer"])]);
    grant(&mut store, "grant", 1);
    let task = promote_peer(&mut store);
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    phase(&db, &task, "cancelled");
    drop(db);
    drop(store);
    let mut store = Store::open(&storage).unwrap();
    assert!(reconcile(&mut store));
    let sequence = store.lane_sequence(PROJECT, LANE).unwrap();
    assert_eq!(sequence.status, "halted");
    assert!(sequence.handoff.is_none());
    assert_eq!(sequence.steps[1].status, "pending");
    let wakes = attention(&store);
    assert_eq!(wakes.len(), 1);
    let evidence = &wakes[0]["evidence"][0];
    assert_eq!(wakes[0]["transition"], "halted");
    assert_eq!(evidence["peerTarget"]["projectId"], PEER_PROJECT);
    assert_eq!(evidence["peerTarget"]["leadId"], PEER_LEAD);
    assert_eq!(evidence["taskReference"], "peer#1");
    assert_eq!(evidence["state"], "cancelled");
    assert!(evidence["reason"].as_str().unwrap().contains("cancelled"));
    drop(store);
    let mut store = Store::open(&storage).unwrap();
    assert!(!reconcile(&mut store));
    assert_eq!(attention(&store), wakes);
}

#[test]
fn peer_lead_halts_again_after_reopening_and_parking() {
    let scratch = tempfile::tempdir().unwrap();
    let mut store = Store::open(&fixture_storage(scratch.path())).unwrap();
    let peer = peer_checkpoint(&mut store);
    fixture(&mut store, vec![peer, stage("next", &["consumer"])]);
    grant(&mut store, "grant", 1);
    let parked = ItemState::Parked {
        reason: "Peer design needs revision".into(),
        revisit_at: None,
    };
    store
        .set_item_state(PEER_PROJECT, PEER_LEAD, parked.clone(), STAMP)
        .unwrap();
    assert!(reconcile(&mut store));
    let first = attention(&store).pop().unwrap();
    assert_eq!(first["evidence"][0]["reason"], "Peer design needs revision");
    store
        .reopen_item(PEER_PROJECT, PEER_LEAD, None, None, STAMP)
        .unwrap();
    assert!(reconcile(&mut store));
    assert!(attention(&store).is_empty());
    store
        .set_item_state(PEER_PROJECT, PEER_LEAD, parked, STAMP)
        .unwrap();
    assert!(reconcile(&mut store));
    let second = attention(&store).pop().unwrap();
    assert_ne!(first["id"], second["id"]);
    assert_eq!(second["evidence"][0]["state"], "parked");
    assert!(!reconcile(&mut store));
    let revised = store
        .edit_lane_sequence_step(
            PROJECT,
            LANE,
            1,
            SequenceStepEdit::Remove {
                step_id: "wait".into(),
            },
            "Peer work is no longer required",
            STAMP,
        )
        .unwrap();
    assert_eq!(revised.authorization.unwrap().state, "revoked");
    assert_eq!(revised.barrier.as_deref(), Some("next"));
}

#[test]
fn sequence_schema_upgrade_preserves_foreign_keys_and_authorization() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    fixture(
        &mut store,
        vec![stage("first", &["lead"]), checkpoint("review")],
    );
    grant(&mut store, "grant", 1);
    let before = json!(store.lane_sequence(PROJECT, LANE).unwrap());
    drop(store);
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.pragma_update(None, "user_version", 24).unwrap();
    drop(db);
    let mut store = Store::open(&storage).unwrap();
    assert_eq!(json!(store.lane_sequence(PROJECT, LANE).unwrap()), before);
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    assert!(
        !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |row| row.get::<_, bool>(0)
        )
        .unwrap()
    );
    let assessment = request(
        &assess(
            &mut store,
            "lead",
            fence("first", "grant", 1),
            AssessmentOutcome::Ready,
            None,
        )
        .unwrap(),
    );
    promote(
        &mut store,
        "lead",
        "implementation",
        Some(&assessment),
        head(),
    )
    .unwrap();
}
