use std::{sync::Barrier, thread};

use nucleus_store::planning::{
    ItemContent, ItemKind, ItemState, LaneDocument, PeerTarget, RunwayGate, RunwayItem,
    RunwayItemDefinition, RunwayItemInput, RunwayItemKind, RunwayItemStatus, RunwayState,
    SequenceLead, SequenceStep, SequenceStepEdit, WaitTarget, WriteAt,
};

use super::*;

const PROJECT: &str = "runway-fixture";
const LANE: &str = "delivery";
const STAMP: WriteAt<'_> = WriteAt {
    actor: "planner",
    at_ms: 100,
};

fn put_lane(store: &mut Store, lane: &str) {
    store
        .put_lane(
            PROJECT,
            lane,
            0,
            LaneDocument {
                title: lane.into(),
                aim: "Ship delivery work".into(),
                document: String::new(),
            },
            STAMP,
        )
        .unwrap();
}

fn item(title: &str, kind: RunwayItemKind) -> RunwayItemInput {
    RunwayItemInput {
        id: None,
        definition: RunwayItemDefinition {
            title: title.into(),
            kind,
        },
    }
}

fn phase(title: &str) -> RunwayItemInput {
    item(
        title,
        RunwayItemKind::Phase {
            intent: "Ship a slice".into(),
        },
    )
}

fn gate(title: &str, gate: RunwayGate) -> RunwayItemInput {
    item(title, RunwayItemKind::Gate { gate })
}

fn revised(old: &RunwayItem, mut input: RunwayItemInput) -> RunwayItemInput {
    input.id = Some(old.id.clone());
    input
}

fn statuses(items: &[RunwayItem]) -> Vec<RunwayItemStatus> {
    items.iter().map(|item| item.status).collect()
}

#[test]
fn runway_edits_preserve_done_items_and_record_one_history_entry_per_edit() {
    use RunwayItemStatus::{Current, Done, Pending};

    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    put_lane(&mut store, LANE);
    assert_eq!(
        store.lane_runway(PROJECT, LANE).unwrap().state,
        RunwayState::None
    );
    let saved = store
        .replace_lane_runway(
            PROJECT,
            LANE,
            &[phase("First"), phase("Second"), phase("Scrapped")],
            STAMP,
        )
        .unwrap();
    assert_eq!(saved.state, RunwayState::Ready);
    assert_eq!(statuses(&saved.items), [Pending, Pending, Pending]);

    let active = store.activate_lane_runway(PROJECT, LANE).unwrap();
    assert_eq!(active.state, RunwayState::Running);
    let advanced = store.mark_current_runway_phase_done(PROJECT, LANE).unwrap();
    assert_eq!(statuses(&advanced.items), [Done, Current, Pending]);

    assert!(matches!(
        store.replace_lane_runway(
            PROJECT,
            LANE,
            &[revised(&advanced.items[0], phase("Changed"))],
            STAMP
        ),
        Err(StoreError::PlanningInput)
    ));

    let edit = WriteAt {
        actor: "another planner",
        at_ms: 101,
    };
    let updated = store
        .replace_lane_runway(
            PROJECT,
            LANE,
            &[
                revised(&advanced.items[1], phase("Refined\nphase")),
                gate("Check delivery", RunwayGate::UiCheck),
            ],
            edit,
        )
        .unwrap();
    assert_eq!(statuses(&updated.items), [Done, Current, Pending]);
    assert_eq!(updated.items[0], advanced.items[0]);
    assert_eq!(updated.items[1].id, advanced.items[1].id);
    assert_eq!(updated.items[1].definition.title, "Refined\nphase");
    assert_eq!(updated.history.len(), 2);
    assert_eq!(updated.history[0].at_ms, 100);
    assert_eq!(updated.history[1].actor, edit.actor);
    assert_eq!(updated.history[1].at_ms, 101);
    assert_eq!(
        updated.history[1].summary,
        "Set the upcoming runway to Refined phase, Check delivery"
    );

    let held = store.mark_current_runway_phase_done(PROJECT, LANE).unwrap();
    assert_eq!(held.state, RunwayState::WaitingAtGate);
    assert_eq!(statuses(&held.items), [Done, Done, Current]);
    assert_eq!(held.history, updated.history);
    assert!(store.mark_current_runway_phase_done(PROJECT, LANE).is_err());
    assert_eq!(
        store.pause_lane_runway(PROJECT, LANE).unwrap().state,
        RunwayState::Paused
    );
    assert!(store.activate_lane_runway(PROJECT, LANE).is_err());

    drop(store);
    let mut reopened = Store::open(&storage).unwrap();
    assert_eq!(
        reopened.lane_runway(PROJECT, LANE).unwrap().state,
        RunwayState::Paused
    );
    assert_eq!(reopened.unpause_lane_runway(PROJECT, LANE).unwrap(), held);
}

fn add_task(store: &mut Store, id: &str) {
    store
        .create_with_facts(
            &task(id, id),
            &event("admitted"),
            TaskAdmissionFacts::default(),
        )
        .unwrap();
}

#[test]
fn an_edit_cannot_remove_a_phase_with_live_tasks() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    put_lane(&mut store, LANE);
    store
        .replace_lane_runway(PROJECT, LANE, &[phase("First")], STAMP)
        .unwrap();
    add_task(&mut store, "delivery-task");
    assert_eq!(store.task_runway_link("delivery-task").unwrap(), None);
    assert!(
        store
            .link_task_to_runway_phase(PROJECT, LANE, "delivery-task")
            .is_err()
    );

    let active = store.activate_lane_runway(PROJECT, LANE).unwrap();
    let link = store
        .link_task_to_runway_phase(PROJECT, LANE, "delivery-task")
        .unwrap();
    assert_eq!(link.phase_id.as_deref(), Some(active.items[0].id.as_str()));

    let replacement = gate("Check", RunwayGate::Decision);
    assert!(matches!(
        store.replace_lane_runway(PROJECT, LANE, std::slice::from_ref(&replacement), STAMP),
        Err(StoreError::RunwayRule(_))
    ));
    assert_eq!(store.lane_runway(PROJECT, LANE).unwrap(), active);
    let edit = store
        .replace_lane_runway(
            PROJECT,
            LANE,
            &[revised(&active.items[0], phase("Renamed"))],
            STAMP,
        )
        .unwrap();
    assert_eq!(link.phase_id.as_deref(), Some(edit.items[0].id.as_str()));

    drop(store);
    let mut reopened = Store::open(&storage).unwrap();
    assert_eq!(
        reopened.task_runway_link("delivery-task").unwrap(),
        Some(link.clone())
    );

    let before = row(&reopened, "delivery-task");
    let mut cancelled = before.task.clone();
    cancelled
        .command(
            Command::Cancel,
            &Authority::Operator {
                actor: "fixture".into(),
            },
            &observation(),
        )
        .unwrap();
    save_row(&mut reopened, &before, &cancelled, &event("cancelled")).unwrap();

    let edited = reopened
        .replace_lane_runway(PROJECT, LANE, &[replacement], STAMP)
        .unwrap();
    assert_eq!(edited.state, RunwayState::WaitingAtGate);
    assert_ne!(Some(edited.items[0].id.as_str()), link.phase_id.as_deref());
    assert_eq!(
        reopened
            .link_task_to_runway_phase(PROJECT, LANE, "delivery-task")
            .unwrap(),
        link
    );
    add_task(&mut reopened, "unrelated");
    assert!(
        reopened
            .link_task_to_runway_phase(PROJECT, LANE, "unrelated")
            .is_err()
    );
    assert_eq!(reopened.task_runway_link("unrelated").unwrap(), None);
}

#[test]
fn a_concurrent_link_and_current_phase_removal_cannot_both_commit() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    put_lane(&mut store, LANE);
    add_task(&mut store, "racing-task");
    store
        .replace_lane_runway(PROJECT, LANE, &[phase("First")], STAMP)
        .unwrap();
    store.activate_lane_runway(PROJECT, LANE).unwrap();

    let mut other = Store::open(&storage).unwrap();
    let barrier = Barrier::new(2);
    let (link, edit) = thread::scope(|scope| {
        let link = scope.spawn(|| {
            barrier.wait();
            other.link_task_to_runway_phase(PROJECT, LANE, "racing-task")
        });
        barrier.wait();
        let edit =
            store.replace_lane_runway(PROJECT, LANE, &[gate("Check", RunwayGate::UiCheck)], STAMP);
        (link.join().unwrap(), edit)
    });

    let saved = store.lane_runway(PROJECT, LANE).unwrap();
    match (link, edit) {
        (Ok(link), Err(StoreError::RunwayRule(_))) => {
            assert_eq!(saved.state, RunwayState::Running);
            assert_eq!(saved.history.len(), 1);
            assert_eq!(link.phase_id.as_deref(), Some(saved.items[0].id.as_str()));
        }
        (Err(StoreError::RunwayRule(_)), Ok(edited)) => {
            assert_eq!(saved, edited);
            assert_eq!(saved.state, RunwayState::WaitingAtGate);
            assert_eq!(saved.history.len(), 2);
            assert_eq!(store.task_runway_link("racing-task").unwrap(), None);
        }
        outcome => panic!("unexpected concurrent outcome: {outcome:?}"),
    }
}

fn sequence_stage(store: &mut Store, id: &str) -> SequenceStep {
    let leads = ["design", "delivery"]
        .map(|work| {
            let lead_id = format!("{id}-{work}");
            store
                .add_item_with_author_project(
                    PROJECT,
                    lead_id.clone(),
                    ItemKind::Lead,
                    ItemContent {
                        title: format!("{id} {work}"),
                        body: "Plan a coherent slice of work".into(),
                        lanes: vec![],
                    },
                    None,
                    STAMP,
                )
                .unwrap();
            SequenceLead {
                lead_id,
                task_id: None,
                task: None,
            }
        })
        .to_vec();
    SequenceStep {
        id: id.into(),
        step_type: "stage".into(),
        kind: None,
        title: format!("Stage {id}"),
        instructions: "Deliver both leads".into(),
        status: "pending".into(),
        leads,
        targets: vec![],
    }
}

fn checkpoint(id: &str, kind: &str) -> SequenceStep {
    SequenceStep {
        id: id.into(),
        step_type: "checkpoint".into(),
        kind: Some(kind.into()),
        title: format!("Checkpoint {id}"),
        instructions: "Look at the result".into(),
        status: "pending".into(),
        leads: vec![],
        targets: vec![],
    }
}

// Replay schema 25's multi-lead stages, a reached visual check with a spent
// grant, and a peer wait whose active grant survived a later revision.
fn legacy_sequences(store: &mut Store, target: &WaitTarget) {
    put_lane(store, "visual");
    let completed = sequence_stage(store, "completed");
    let upcoming = sequence_stage(store, "upcoming");
    store
        .set_lane_sequence(
            PROJECT,
            "visual",
            0,
            vec![
                completed,
                checkpoint("visual-check", "ui_check"),
                upcoming,
                checkpoint("operator", "operator_review"),
                checkpoint("decision", "decision"),
                checkpoint("replan", "replan"),
            ],
            "Ship the UI",
            STAMP,
        )
        .unwrap();
    store
        .authorize_lane_sequence(
            PROJECT,
            "visual",
            1,
            "visual-grant",
            "operator",
            "Proceed",
            STAMP,
        )
        .unwrap();

    put_lane(store, "peer");
    let first = sequence_stage(store, "first");
    let wait = SequenceStep {
        targets: vec![PeerTarget {
            key: target.clone(),
            progress: None,
        }],
        ..checkpoint("wait", "peer_work")
    };
    store
        .set_lane_sequence(
            PROJECT,
            "peer",
            0,
            vec![first, wait, checkpoint("review", "decision")],
            "Review after peer work",
            STAMP,
        )
        .unwrap();
    store
        .authorize_lane_sequence(
            PROJECT,
            "peer",
            1,
            "peer-grant",
            "operator",
            "Proceed",
            STAMP,
        )
        .unwrap();
    let next = sequence_stage(store, "next");
    store
        .edit_lane_sequence_step(
            PROJECT,
            "peer",
            1,
            SequenceStepEdit::Append { step: next },
            "Extend after review",
            STAMP,
        )
        .unwrap();

    put_lane(store, "ready");
    let ready = sequence_stage(store, "unstarted");
    store
        .set_lane_sequence(PROJECT, "ready", 0, vec![ready], "Plan ahead", STAMP)
        .unwrap();
}

#[test]
fn schema_26_replays_stored_sequences_without_changing_the_legacy_rows() {
    use RunwayItemStatus::{Current, Done, Pending};

    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    add_task(&mut store, "peer-task");
    let target = WaitTarget::Task {
        project_id: "peer-project".into(),
        task_id: "peer-task".into(),
    };
    legacy_sequences(&mut store, &target);

    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.execute_batch(
        "UPDATE lane_steps SET status='done' WHERE id IN ('completed','first');
         UPDATE lane_steps SET status='reached' WHERE id='visual-check';
         UPDATE lane_authorizations SET state='superseded', ended_at=200, ended_by='engine',
           end_reason='Checkpoint reached' WHERE id='visual-grant';
         DROP TABLE task_runway_links;
         DROP TABLE lane_runway_history;
         DROP TABLE lane_runway_items;
         DROP TABLE lane_runways;
         PRAGMA user_version=25;",
    )
    .unwrap();
    let before = ["visual", "peer", "ready"]
        .map(|lane| serde_json::to_value(store.lane_sequence(PROJECT, lane).unwrap()).unwrap());
    assert_eq!(before[1]["revision"], 2);
    assert_eq!(before[1]["authorization"]["revision"], 1);
    assert_eq!(before[1]["authorization"]["state"], "active");
    drop(store);

    let upgraded = Store::open(&storage).unwrap();
    assert_eq!(stored_version(&db), 27);
    let visual = upgraded.lane_runway(PROJECT, "visual").unwrap();
    assert_eq!(visual.state, RunwayState::WaitingAtGate);
    assert_eq!(
        statuses(&visual.items),
        [Done, Current, Pending, Pending, Pending, Pending]
    );
    assert_eq!(
        visual.items[0].definition.kind,
        RunwayItemKind::Phase {
            intent: "Deliver both leads".into()
        }
    );
    assert_eq!(
        visual.items[1].definition,
        gate("Checkpoint visual-check", RunwayGate::UiCheck).definition
    );
    assert_eq!(visual.items[2].definition.title, "Stage upcoming");
    for item in &visual.items[3..] {
        assert_eq!(
            item.definition.kind,
            RunwayItemKind::Gate {
                gate: RunwayGate::Decision
            }
        );
    }

    let peer = upgraded.lane_runway(PROJECT, "peer").unwrap();
    assert_eq!(peer.state, RunwayState::WaitingAtGate);
    assert_eq!(statuses(&peer.items), [Done, Current, Pending, Pending]);
    assert_eq!(
        peer.items[1].definition.kind,
        RunwayItemKind::Gate {
            gate: RunwayGate::Wait {
                targets: vec![target]
            }
        }
    );
    let ready = upgraded.lane_runway(PROJECT, "ready").unwrap();
    assert_eq!(ready.state, RunwayState::Ready);
    assert_eq!(statuses(&ready.items), [Pending]);
    assert_eq!(upgraded.task_runway_link("peer-task").unwrap(), None);
    assert!(
        upgraded
            .items_with_times(PROJECT)
            .unwrap()
            .iter()
            .any(|lead| lead.item.id == "upcoming-delivery" && lead.item.state == ItemState::Open)
    );

    drop(upgraded);
    let restarted = Store::open(&storage).unwrap();
    for (index, (lane, runway)) in [("visual", visual), ("peer", peer), ("ready", ready)]
        .into_iter()
        .enumerate()
    {
        assert_eq!(restarted.lane_runway(PROJECT, lane).unwrap(), runway);
        assert_eq!(
            serde_json::to_value(restarted.lane_sequence(PROJECT, lane).unwrap()).unwrap(),
            before[index]
        );
    }
    assert!(
        !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |row| row.get::<_, bool>(0)
        )
        .unwrap()
    );
}

#[test]
fn schema_27_preserves_the_existing_runway_and_phase_link() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    put_lane(&mut store, LANE);
    add_task(&mut store, "linked");
    store
        .replace_lane_runway(PROJECT, LANE, &[phase("Build")], STAMP)
        .unwrap();
    let before = store.activate_lane_runway(PROJECT, LANE).unwrap();
    let link = store
        .link_task_to_runway_phase(PROJECT, LANE, "linked")
        .unwrap();
    drop(store);

    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.execute_batch(
        "ALTER TABLE lane_runway_history DROP COLUMN relayed;
         ALTER TABLE task_runway_links RENAME TO task_runway_links_v27;
         DROP INDEX task_runway_links_phase;
         CREATE TABLE task_runway_links (
           task_id TEXT PRIMARY KEY REFERENCES tasks(id),
           project_id TEXT NOT NULL, lane_key TEXT NOT NULL, phase_id TEXT NOT NULL,
           FOREIGN KEY(project_id, lane_key) REFERENCES lane_runways(project_id, lane_key)
         ) STRICT;
         CREATE INDEX task_runway_links_phase ON task_runway_links(project_id, lane_key, phase_id);
         INSERT INTO task_runway_links SELECT * FROM task_runway_links_v27;
         DROP TABLE task_runway_links_v27;
         PRAGMA user_version=26;",
    )
    .unwrap();

    let upgraded = Store::open(&storage).unwrap();
    assert_eq!(stored_version(&db), 27);
    assert_eq!(upgraded.lane_runway(PROJECT, LANE).unwrap(), before);
    assert_eq!(upgraded.task_runway_link("linked").unwrap(), Some(link));
}
