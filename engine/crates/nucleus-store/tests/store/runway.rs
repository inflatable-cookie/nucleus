use std::{sync::Barrier, thread};

use nucleus_store::planning::{
    Item, ItemContent, ItemKind, ItemSource, ItemState, LaneDocument, PromotionCheck, RunwayGate,
    RunwayItem, RunwayItemDefinition, RunwayItemInput, RunwayItemKind, RunwayItemStatus,
    RunwayResumeAuthority, RunwayState, WaitTarget, WriteAt,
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
    let advanced = store
        .mark_current_runway_phase_done(PROJECT, LANE, STAMP)
        .unwrap();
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

    let held = store
        .mark_current_runway_phase_done(PROJECT, LANE, STAMP)
        .unwrap();
    assert_eq!(held.state, RunwayState::WaitingAtGate);
    assert_eq!(statuses(&held.items), [Done, Done, Current]);
    assert_eq!(held.history, updated.history);
    assert!(
        store
            .mark_current_runway_phase_done(PROJECT, LANE, STAMP)
            .is_err()
    );
    assert_eq!(
        store.pause_lane_runway(PROJECT, LANE, STAMP).unwrap().state,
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

// Replay schema 25's multi-lead stages, a reached visual check with a spent
// grant, and a peer wait whose active grant survived a later revision.
fn remove_wave_loop(db: &Connection) {
    db.execute_batch(
        "DROP VIEW lane_wakeup_deliveries;
         DROP TABLE lane_runway_wakeups;
         DROP TABLE lane_runway_loop;",
    )
    .unwrap();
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
    remove_wave_loop(&db);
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
    assert_eq!(stored_version(&db), 30);
    assert_eq!(upgraded.lane_runway(PROJECT, LANE).unwrap(), before);
    assert_eq!(upgraded.task_runway_link("linked").unwrap(), Some(link));
}

mod wave_loop {
    use nucleus_core::{QuestionDelivery, Report, ReportFailure};
    use nucleus_store::{
        TellDispatch, TellRows, TellState,
        planning::{Horizon, Plan, PlanLane, RunwayWakeup, WaitObservation},
    };

    use super::*;

    const SETTLE: i64 = 60_000;
    const RESPONSE: i64 = 30 * 60_000;
    const OPERATOR: WriteAt<'_> = WriteAt {
        actor: "operator",
        at_ms: 110,
    };

    fn runway(store: &mut Store, items: &[RunwayItemInput]) {
        put_lane(store, LANE);
        store
            .replace_lane_runway(PROJECT, LANE, items, STAMP)
            .unwrap();
    }

    fn linked(store: &mut Store, id: &str, report_only: bool) {
        let fixture = task(id, id);
        let mut identity = fixture.identity().clone();
        identity.origin_thread = Some(STAMP.actor.into());
        let task = if report_only {
            Task::new_report_only(identity, "Report the slice".into(), PROJECT.into(), None)
        } else {
            Task::new(identity, "Deliver the slice".into(), None)
        };
        store
            .create_with_facts(
                &task,
                &event("admitted"),
                TaskAdmissionFacts {
                    runway_lane: Some((PROJECT, LANE)),
                    ..TaskAdmissionFacts::default()
                },
            )
            .unwrap();
    }

    fn command(store: &mut Store, id: &str, command: Command) {
        let before = row(store, id);
        let mut task = before.task.clone();
        task.command(
            command,
            &Authority::Operator {
                actor: OPERATOR.actor.into(),
            },
            &observation(),
        )
        .unwrap();
        save_row(store, &before, &task, &event("task_command")).unwrap();
    }

    fn done(store: &mut Store, id: &str) {
        command(
            store,
            id,
            Command::Done {
                reason: "Verified delivery".into(),
            },
        );
    }

    fn fail(store: &mut Store, id: &str) {
        let before = row(store, id);
        let mut task = before.task.clone();
        let mut observed = observation();
        observed.forge = Observed::Known(Forge::Absent);
        task.reconcile(&observed);
        let credential = task
            .reserve_grouped_launch(
                &observed,
                LaunchInputs {
                    scratch: None,
                    thread: "worker".into(),
                    started_at: 20,
                    input: "Run check".into(),
                },
                &[1; 32],
                None,
                "group".into(),
            )
            .unwrap();
        let instance = task.run().unwrap().launch().instance.clone();
        task.record_send(&instance, 21).unwrap();
        task.record_report(
            &instance,
            credential.as_bytes(),
            Report::Error(ReportFailure {
                summary: "The fixture failed.\nInspect Next for the output.".into(),
                headline: None,
                head: None,
            }),
        )
        .unwrap();
        observed.host = Observed::Known(Host::Current {
            instance,
            state: RunState::Ended,
        });
        assert_eq!(task.reconcile(&observed), Action::Advance(Phase::Error));
        save_row(store, &before, &task, &event("report_failed")).unwrap();
    }

    fn tick(store: &mut Store, now: i64) -> bool {
        store
            .reconcile_runways(
                u64::try_from(now).unwrap(),
                |_| true,
                |_| WaitObservation::Unobserved,
                |_| None,
            )
            .unwrap()
    }

    fn wake(store: &Store) -> RunwayWakeup {
        store.lane_runway(PROJECT, LANE).unwrap().wakeup.unwrap()
    }

    fn prepare(store: &mut Store, id: &str, now: i64) -> Option<String> {
        store
            .prepare_runway_tell(
                id,
                Some(STAMP.actor),
                now,
                |_| WaitObservation::Unobserved,
                |_| None,
            )
            .unwrap()
    }

    fn claim(store: &mut Store, id: &str, now: i64) -> String {
        let payload = prepare(store, id, now).expect("current notice due");
        store
            .settle_tells(
                TellRows::Receipt(id),
                TellDispatch::Send {
                    notice: QuestionDelivery {
                        thread: STAMP.actor.into(),
                        command: format!("send-{id}"),
                        payload: payload.clone(),
                        last_send_at_ms: Some(u64::try_from(now).unwrap()),
                    },
                    handle: format!("handle-{id}"),
                },
                now,
            )
            .unwrap();
        payload
    }

    fn delivered(store: &mut Store, id: &str, now: i64) -> String {
        let payload = claim(store, id, now);
        store
            .settle_tells(
                TellRows::Attempt(&format!("send-{id}")),
                TellDispatch::Advance(TellState::Delivered {
                    at_ms: now,
                    thread: STAMP.actor.into(),
                }),
                now,
            )
            .unwrap();
        payload
    }

    #[test]
    fn wave_end_reconciles_after_restart_and_delivers_a_digest_once() {
        let scratch = tempfile::tempdir().unwrap();
        let storage = fixture_storage(scratch.path());
        let mut store = Store::open(&storage).unwrap();
        runway(
            &mut store,
            &[
                phase("Build"),
                phase("Check"),
                phase("Roll"),
                phase("Verify"),
                phase("Finish"),
            ],
        );
        store
            .set_plan(
                PROJECT,
                Plan {
                    version: 0,
                    lanes: vec![PlanLane {
                        key: LANE.into(),
                        horizon: Horizon::Now,
                        done_when: "Every check passes".into(),
                        status_note: String::new(),
                    }],
                },
                STAMP,
            )
            .unwrap();
        assert!(!tick(&mut store, 200));
        linked(&mut store, "first", false);
        linked(&mut store, "second", false);
        done(&mut store, "first");
        assert!(!tick(&mut store, 300));
        done(&mut store, "second");
        drop(store);

        let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
        remove_wave_loop(&db);
        db.pragma_update(None, "user_version", 27).unwrap();
        drop(db);

        let mut store = Store::open(&storage).unwrap();
        assert!(tick(&mut store, 400));
        let notice = wake(&store);
        assert_eq!(prepare(&mut store, &notice.id, 400 + SETTLE - 1), None);
        drop(store);

        let mut store = Store::open(&storage).unwrap();
        assert!(!tick(&mut store, 500));
        assert_eq!(wake(&store), notice);
        let digest = delivered(&mut store, &notice.id, 400 + SETTLE);
        for expected in [
            "Every check passes",
            "Build · Ship a slice",
            "fixture#1 · done",
            "fixture#2 · done",
            "Check → Roll → Verify",
        ] {
            assert!(digest.contains(expected), "{digest}");
        }
        assert!(!digest.contains("Finish"));
        assert_eq!(prepare(&mut store, &notice.id, 400 + SETTLE), None);
        assert!(!tick(&mut store, 500 + SETTLE));
    }

    #[test]
    fn failure_and_question_wake_mid_wave_and_the_next_digest_uses_the_delivery_cursor() {
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open(&fixture_storage(scratch.path())).unwrap();
        runway(&mut store, &[phase("Build")]);
        linked(&mut store, "fail", true);
        linked(&mut store, "other", false);
        linked(&mut store, "ask", false);
        fail(&mut store, "fail");
        assert!(tick(&mut store, 800));
        assert!(!tick(&mut store, 900));
        let first = wake(&store).id;
        let digest = delivered(&mut store, &first, 800 + SETTLE);
        assert_eq!(digest.matches("fixture#1 · failed").count(), 1);
        assert!(!digest.contains("no live tasks"));

        let before = row(&store, "ask");
        let mut task = before.task.clone();
        assert!(task.ask_allowance(100, 100));
        save_row(&mut store, &before, &task, &event("question_asked")).unwrap();
        assert!(tick(&mut store, 1_000 + SETTLE));
        let question = wake(&store).id;
        let digest = delivered(&mut store, &question, 1_000 + 2 * SETTLE);
        assert!(digest.contains("fixture#3 · question"));
        assert!(!digest.contains("fixture#1 · failed"));

        command(&mut store, "other", Command::Cancel);
        assert!(tick(&mut store, 1_100 + 2 * SETTLE));
        let cancelled = wake(&store).id;
        assert_ne!(first, cancelled);
        assert!(!tick(&mut store, 1_200 + 2 * SETTLE));
        let digest = delivered(&mut store, &cancelled, 1_100 + 3 * SETTLE);
        assert!(digest.contains("fixture#2 · cancelled"));
    }

    #[test]
    fn pause_and_planner_commands_are_quiet_and_drained_runways_ask_for_closeout() {
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open(&fixture_storage(scratch.path())).unwrap();
        runway(&mut store, &[phase("Build")]);
        store
            .resume_lane_runway(
                PROJECT,
                LANE,
                RunwayResumeAuthority::Planner { relayed: None },
                STAMP,
            )
            .unwrap();
        tick(&mut store, 500);
        let own = wake(&store).id;
        assert_eq!(prepare(&mut store, &own, 500 + SETTLE), None);
        assert!(!tick(&mut store, 600 + SETTLE));
        assert!(store.next_tell().unwrap().is_none());

        linked(&mut store, "paused-work", false);
        store.pause_lane_runway(PROJECT, LANE, STAMP).unwrap();
        command(&mut store, "paused-work", Command::Cancel);
        assert!(!tick(&mut store, 700 + SETTLE));
        assert!(store.next_tell().unwrap().is_none());
        store
            .resume_lane_runway(
                PROJECT,
                LANE,
                RunwayResumeAuthority::Planner { relayed: None },
                STAMP,
            )
            .unwrap();
        store
            .mark_current_runway_phase_done(PROJECT, LANE, OPERATOR)
            .unwrap();
        assert!(tick(&mut store, 800 + SETTLE));
        store
            .create_milestone(
                PROJECT,
                &nucleus_store::planning::CreateMilestoneInput {
                    id: None,
                    title: "v0.4".into(),
                    scope: String::new(),
                    target_kind: nucleus_store::planning::MilestoneTargetKind::MilestoneQa,
                    report_lane_key: Some(LANE.into()),
                    lanes: vec![LANE.into()],
                },
                Some("runway-milestone"),
                STAMP,
            )
            .unwrap();
        let drained = wake(&store).id;
        let digest = delivered(&mut store, &drained, 800 + 2 * SETTLE);
        assert!(digest.contains("Extend it or close the lane"));
        assert!(
            digest.contains(
                "Last open lane in milestone v0.4. `lane.status done` starts Milestone QA."
            )
        );
        assert!(!digest.contains("task.add"));
        assert!(!tick(&mut store, 900 + 2 * SETTLE));
    }

    #[test]
    fn wait_gate_halts_on_cancelled_target_or_parked_lead_and_passes_after_recovery() {
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open(&fixture_storage(scratch.path())).unwrap();
        add_task(&mut store, "peer");
        let target = WaitTarget::Task {
            project_id: PROJECT.into(),
            task_id: "peer".into(),
        };
        let wait = |targets| gate("Wait for the peer", RunwayGate::Wait { targets });
        let lead = store
            .add_item_with_author_project(
                PROJECT,
                "peer-lead".into(),
                ItemKind::Lead,
                ItemContent {
                    title: "Peer lead".into(),
                    body: "Deliver the peer work".into(),
                    lanes: vec![],
                },
                None,
                STAMP,
            )
            .unwrap();
        let lead_target = WaitTarget::Lead {
            project_id: PROJECT.into(),
            lead_id: lead.id.clone(),
        };
        runway(
            &mut store,
            &[
                wait(vec![target.clone(), lead_target]),
                gate("Inspect", RunwayGate::Decision),
            ],
        );
        store
            .resume_lane_runway(
                PROJECT,
                LANE,
                RunwayResumeAuthority::Planner { relayed: None },
                STAMP,
            )
            .unwrap();
        assert!(!tick(&mut store, 200));
        command(&mut store, "peer", Command::Cancel);
        assert!(tick(&mut store, 300));
        let cancelled = wake(&store).id;
        assert!(!tick(&mut store, 400));
        assert!(delivered(&mut store, &cancelled, 300 + SETTLE).contains("fixture#1 · cancelled"));
        store
            .set_item_state(
                PROJECT,
                &lead.id,
                ItemState::Parked {
                    reason: "Waiting on the owner".into(),
                    revisit_at: None,
                },
                STAMP,
            )
            .unwrap();
        assert!(tick(&mut store, 400 + SETTLE));
        let parked = wake(&store).id;
        assert!(!tick(&mut store, 500 + SETTLE));
        assert!(delivered(&mut store, &parked, 400 + 2 * SETTLE).contains("peer-lead · parked"));
        assert_eq!(
            store.lane_runway(PROJECT, LANE).unwrap().state,
            RunwayState::WaitingAtGate
        );

        add_task(&mut store, "replacement");
        let replacement = WaitTarget::Task {
            project_id: PROJECT.into(),
            task_id: "replacement".into(),
        };
        let current = store.lane_runway(PROJECT, LANE).unwrap();
        store
            .replace_lane_runway(
                PROJECT,
                LANE,
                &[
                    wait(vec![replacement]),
                    revised(&current.items[1], gate("Inspect", RunwayGate::Decision)),
                ],
                STAMP,
            )
            .unwrap();
        done(&mut store, "replacement");
        assert!(tick(&mut store, 600 + 2 * SETTLE));
        let saved = store.lane_runway(PROJECT, LANE).unwrap();
        assert_eq!(
            statuses(&saved.items),
            [RunwayItemStatus::Done, RunwayItemStatus::Current]
        );
        let passed = saved.wakeup.unwrap().id;
        assert!(
            delivered(&mut store, &passed, 600 + 3 * SETTLE)
                .contains("Passed gate Wait for the peer")
        );
        assert!(!tick(&mut store, 700 + 3 * SETTLE));
    }

    #[test]
    fn a_wait_gate_pass_during_live_work_wakes_once_the_lane_is_idle() {
        let scratch = tempfile::tempdir().unwrap();
        let storage = fixture_storage(scratch.path());
        let mut store = Store::open(&storage).unwrap();
        add_task(&mut store, "peer");
        runway(
            &mut store,
            &[
                phase("Build"),
                gate(
                    "Wait for peer",
                    RunwayGate::Wait {
                        targets: vec![WaitTarget::Task {
                            project_id: PROJECT.into(),
                            task_id: "peer".into(),
                        }],
                    },
                ),
                gate("Inspect", RunwayGate::Decision),
            ],
        );
        linked(&mut store, "live-task", false);
        store
            .mark_current_runway_phase_done(PROJECT, LANE, STAMP)
            .unwrap();
        assert!(!tick(&mut store, 200));

        done(&mut store, "peer");
        assert!(tick(&mut store, 300));
        let runway = store.lane_runway(PROJECT, LANE).unwrap();
        assert_eq!(
            statuses(&runway.items),
            [
                RunwayItemStatus::Done,
                RunwayItemStatus::Done,
                RunwayItemStatus::Current
            ]
        );
        assert!(runway.wakeup.is_none());
        assert!(store.next_tell().unwrap().is_none());

        drop(store);
        let mut store = Store::open(&storage).unwrap();
        assert!(!tick(&mut store, 400));
        done(&mut store, "live-task");
        assert!(tick(&mut store, 500));
        let notice = wake(&store).id;
        let digest = delivered(&mut store, &notice, 500 + SETTLE);
        assert!(digest.contains("Passed gate Wait for peer"), "{digest}");
        assert!(digest.contains("Current gate · Inspect"), "{digest}");
        assert!(!tick(&mut store, 600 + SETTLE));
        assert_eq!(wake(&store).id, notice);
        assert!(store.next_tell().unwrap().is_none());
    }

    #[test]
    fn a_passed_gate_stays_observed_across_the_following_wave() {
        for gate_passed_by_planner in [false, true] {
            let scratch = tempfile::tempdir().unwrap();
            let storage = fixture_storage(scratch.path());
            let mut store = Store::open(&storage).unwrap();
            let kind = if gate_passed_by_planner {
                RunwayGate::Decision
            } else {
                add_task(&mut store, "peer");
                done(&mut store, "peer");
                RunwayGate::Wait {
                    targets: vec![WaitTarget::Task {
                        project_id: PROJECT.into(),
                        task_id: "peer".into(),
                    }],
                }
            };
            runway(&mut store, &[gate("Proceed", kind), phase("Build")]);
            store
                .resume_lane_runway(
                    PROJECT,
                    LANE,
                    RunwayResumeAuthority::Planner { relayed: None },
                    STAMP,
                )
                .unwrap();
            if gate_passed_by_planner {
                store
                    .resume_lane_runway(
                        PROJECT,
                        LANE,
                        RunwayResumeAuthority::Planner {
                            relayed: Some("Proceed"),
                        },
                        STAMP,
                    )
                    .unwrap();
            }
            assert!(tick(&mut store, 300));
            let initial = wake(&store).id;
            if gate_passed_by_planner {
                assert_eq!(prepare(&mut store, &initial, 300 + SETTLE), None);
            } else {
                assert!(
                    delivered(&mut store, &initial, 300 + SETTLE).contains("Passed gate Proceed")
                );
            }

            linked(&mut store, "next-wave", false);
            assert!(!tick(&mut store, 400 + SETTLE));
            drop(store);
            let mut store = Store::open(&storage).unwrap();
            done(&mut store, "next-wave");
            assert!(tick(&mut store, 500 + SETTLE));
            let wave = wake(&store).id;
            assert_ne!(wave, initial);
            let digest = delivered(&mut store, &wave, 500 + 2 * SETTLE);
            assert!(digest.contains("The lane has no live tasks."));
            assert!(!digest.contains("Passed gate Proceed"), "{digest}");

            store.pause_lane_runway(PROJECT, LANE, STAMP).unwrap();
            store
                .resume_lane_runway(
                    PROJECT,
                    LANE,
                    RunwayResumeAuthority::Operator {
                        relayed: None,
                        expected_gate_id: None,
                    },
                    OPERATOR,
                )
                .unwrap();
            assert!(tick(&mut store, 600 + 2 * SETTLE));
            let resumed = wake(&store).id;
            assert!(
                !delivered(&mut store, &resumed, 600 + 3 * SETTLE).contains("Passed gate Proceed")
            );
        }
    }

    #[test]
    fn only_confirmed_delivery_starts_the_reminder_and_stall_clocks() {
        let scratch = tempfile::tempdir().unwrap();
        let storage = fixture_storage(scratch.path());
        let mut store = Store::open(&storage).unwrap();
        runway(&mut store, &[phase("Build")]);
        store
            .resume_lane_runway(
                PROJECT,
                LANE,
                RunwayResumeAuthority::Operator {
                    relayed: None,
                    expected_gate_id: None,
                },
                OPERATOR,
            )
            .unwrap();
        assert!(tick(&mut store, 300));
        let initial = wake(&store).id;
        claim(&mut store, &initial, 300 + SETTLE);
        drop(store);
        let mut store = Store::open(&storage).unwrap();
        let first_seen = 300 + SETTLE + RESPONSE;
        assert!(!tick(&mut store, first_seen));
        assert!(wake(&store).reminder_id.is_none());
        store
            .settle_tells(
                TellRows::Attempt(&format!("send-{initial}")),
                TellDispatch::Advance(TellState::Delivered {
                    at_ms: first_seen,
                    thread: STAMP.actor.into(),
                }),
                first_seen,
            )
            .unwrap();

        assert!(!tick(&mut store, first_seen + RESPONSE - 1));
        assert!(tick(&mut store, first_seen + RESPONSE));
        let reminder = wake(&store).reminder_id.unwrap();
        drop(store);
        let mut store = Store::open(&storage).unwrap();
        assert!(!tick(&mut store, first_seen + RESPONSE + 1));
        assert_eq!(wake(&store).reminder_id.as_deref(), Some(reminder.as_str()));
        let second_seen = first_seen + RESPONSE + SETTLE;
        delivered(&mut store, &reminder, second_seen);
        assert!(!tick(&mut store, second_seen + RESPONSE - 1));
        assert!(tick(&mut store, second_seen + RESPONSE));
        assert!(wake(&store).stalled);
        assert_eq!(store.stalled_runway_count(PROJECT).unwrap(), 1);
        assert!(!tick(&mut store, second_seen + 2 * RESPONSE));

        linked(&mut store, "new-wave", false);
        assert_eq!(store.stalled_runway_count(PROJECT).unwrap(), 0);
        done(&mut store, "new-wave");
        let now = second_seen + 2 * RESPONSE;
        assert!(tick(&mut store, now));
        let initial = wake(&store).id;
        delivered(&mut store, &initial, now + SETTLE);
        assert!(tick(&mut store, now + SETTLE + RESPONSE));
        let reminder = wake(&store).reminder_id.unwrap();
        delivered(&mut store, &reminder, now + 2 * SETTLE + RESPONSE);
        assert!(tick(&mut store, now + 2 * SETTLE + 2 * RESPONSE));
        assert!(wake(&store).stalled);
        let paused = store.pause_lane_runway(PROJECT, LANE, STAMP).unwrap();
        assert!(!paused.stalled);
        assert!(paused.wakeup.is_none());
        assert_eq!(store.stalled_runway_count(PROJECT).unwrap(), 0);
    }

    #[test]
    fn churn_counts_tasks_and_waves_per_phase_without_blocking_admission() {
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open(&fixture_storage(scratch.path())).unwrap();
        runway(&mut store, &[phase("Build"), phase("Check")]);
        for wave in 0..4 {
            let id = format!("wave-{wave}");
            linked(&mut store, &id, false);
            done(&mut store, &id);
            let now = 300 + wave * (SETTLE + 1);
            assert!(tick(&mut store, now));
            let saved = store.lane_runway(PROJECT, LANE).unwrap();
            assert_eq!(saved.churn, wave == 3);
            let digest = delivered(&mut store, &saved.wakeup.unwrap().id, now + SETTLE);
            assert_eq!(digest.contains("Churn flagged"), wave == 3);
        }
        assert!(
            !store
                .mark_current_runway_phase_done(PROJECT, LANE, STAMP)
                .unwrap()
                .churn
        );
        for task in 0..8 {
            linked(&mut store, &format!("parallel-{task}"), false);
            assert_eq!(store.lane_runway(PROJECT, LANE).unwrap().churn, task == 7);
        }
    }

    #[test]
    fn an_acknowledged_or_superseded_wake_cannot_send_after_settle() {
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open(&fixture_storage(scratch.path())).unwrap();
        runway(&mut store, &[phase("Build")]);
        store
            .resume_lane_runway(
                PROJECT,
                LANE,
                RunwayResumeAuthority::Operator {
                    relayed: None,
                    expected_gate_id: None,
                },
                OPERATOR,
            )
            .unwrap();
        assert!(tick(&mut store, 300));
        let idle = wake(&store).id;
        linked(&mut store, "new-work", false);
        assert_eq!(prepare(&mut store, &idle, 300 + SETTLE), None);
        done(&mut store, "new-work");
        assert!(tick(&mut store, 400 + SETTLE));
        let end = wake(&store).id;
        assert_ne!(idle, end);
        store.acknowledge_lane_wakeup(PROJECT, &end, STAMP).unwrap();
        assert_eq!(prepare(&mut store, &end, 400 + 2 * SETTLE), None);
        assert!(!tick(&mut store, 400 + 2 * SETTLE + RESPONSE));
        assert!(store.next_tell().unwrap().is_none());
    }
}

#[test]
fn schema_28_drops_the_sequence_tables_and_keeps_the_runway() {
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    put_lane(&mut store, LANE);
    add_task(&mut store, "linked");
    store
        .replace_lane_runway(PROJECT, LANE, &[phase("Build")], STAMP)
        .unwrap();
    store.activate_lane_runway(PROJECT, LANE).unwrap();
    store
        .link_task_to_runway_phase(PROJECT, LANE, "linked")
        .unwrap();
    drop(store);

    // Schema 28 still carried the Spec 074 tables and a wake view over both wake tables.
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.execute_batch(include_str!("../../src/planning/legacy/sequence.sql"))
        .unwrap();
    db.execute_batch(include_str!("../../src/planning/legacy/sequence_steps.sql"))
        .unwrap();
    db.execute_batch(include_str!(
        "../../src/planning/legacy/sequence_execution.sql"
    ))
    .unwrap();
    db.execute_batch(
        "DROP VIEW lane_wakeup_deliveries;
         CREATE VIEW lane_wakeup_deliveries AS
           SELECT id, project_id, lane_key, settled_at FROM lane_step_wakeups
           UNION ALL SELECT id, project_id, lane_key, settled_at FROM lane_runway_wakeups
           UNION ALL SELECT reminder_id, project_id, lane_key, settled_at
             FROM lane_runway_wakeups WHERE reminder_id IS NOT NULL;
         PRAGMA user_version=28;",
    )
    .unwrap();
    // An unsent Spec 074 wake must be superseded, while a runway wake stays pending.
    for (id, state) in [
        ("lane-wakeup-step-1", "Pending"),
        ("lane-wakeup-runway-1", "Pending"),
    ] {
        db.execute(
            "INSERT INTO project_tell_deliveries
             (id, request_key, sender, from_project, to_project, text, recorded_at, state, retry_at)
             VALUES (?1, 'key', 'sender', 'p', 'p', 'text', 1, json_quote(?2), 1)",
            rusqlite::params![id, state],
        )
        .unwrap();
    }
    drop(db);

    let store = Store::open(&storage).unwrap();
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    let state = |id: &str| -> String {
        db.query_row(
            "SELECT state FROM project_tell_deliveries WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(state("lane-wakeup-step-1"), "\"Superseded\"");
    assert_eq!(state("lane-wakeup-runway-1"), "\"Pending\"");
    drop(db);
    let runway = store.lane_runway(PROJECT, LANE).unwrap();
    assert_eq!(runway.items.len(), 1);
    assert_eq!(runway.items[0].definition.title, "Build");
    assert_eq!(
        store
            .task_runway_link("linked")
            .unwrap()
            .and_then(|link| link.phase_id),
        Some(runway.items[0].id.clone())
    );
    drop(store);

    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    let retired: i64 = db
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name IN (
               'lane_steps', 'lane_step_leads', 'lane_step_wakeups', 'lane_authorizations',
               'checkpoint_checkins', 'lane_sequence_revisions')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(retired, 0);
    let version: i32 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 30);
}

fn lead(store: &mut Store, id: &str, body: &str) -> Item {
    store
        .add_item_with_author_project(
            PROJECT,
            id.into(),
            ItemKind::Lead,
            ItemContent {
                title: id.into(),
                body: body.into(),
                lanes: vec![],
            },
            None,
            STAMP,
        )
        .unwrap()
}

/// Promote a lead through the same store path `item.promote --lane` uses.
fn promote_into_lane(
    store: &mut Store,
    lead: &Item,
    task: &Task,
    lane: &str,
) -> Result<(Item, i64), StoreError> {
    let source = ItemSource {
        project_id: PROJECT.into(),
        item_id: lead.id.clone(),
    };
    let check = PromotionCheck {
        body: &task.brief().text,
        version: None,
        source_body: None,
    };
    store.promote_item_with_facts(
        &source,
        check,
        task,
        &event("admitted"),
        STAMP,
        TaskAdmissionFacts {
            runway_lane: Some((PROJECT, lane)),
            ..TaskAdmissionFacts::default()
        },
    )
}

#[test]
fn promoting_a_lead_into_a_lane_links_its_phase_and_holds_at_a_gate() {
    let scratch = tempfile::tempdir().unwrap();
    let mut store = Store::open(&fixture_storage(scratch.path())).unwrap();
    put_lane(&mut store, LANE);
    store
        .replace_lane_runway(PROJECT, LANE, &[phase("Ship slice")], STAMP)
        .unwrap();
    store.activate_lane_runway(PROJECT, LANE).unwrap();
    put_lane(&mut store, "review");
    store
        .replace_lane_runway(
            PROJECT,
            "review",
            &[gate("Check", RunwayGate::Decision)],
            STAMP,
        )
        .unwrap();
    store.activate_lane_runway(PROJECT, "review").unwrap();

    let phased = task("1", "runway-fixture#1");
    let phased_lead = lead(&mut store, "phased-idea", &phased.brief().text);
    promote_into_lane(&mut store, &phased_lead, &phased, LANE).unwrap();
    let link = store
        .task_runway_link("1")
        .unwrap()
        .expect("promoted task links to its lane");
    let runway = store.lane_runway(PROJECT, LANE).unwrap();
    assert_eq!(link.phase_id.as_deref(), Some(runway.items[0].id.as_str()));

    let gated = task("2", "runway-fixture#2");
    let gated_lead = lead(&mut store, "gated-idea", &gated.brief().text);
    assert!(matches!(
        promote_into_lane(&mut store, &gated_lead, &gated, "review"),
        Err(StoreError::RunwayGate { .. })
    ));
    assert_eq!(store.task_runway_link("2").unwrap(), None);
    assert_eq!(
        store.item(PROJECT, "gated-idea").unwrap().unwrap().state,
        ItemState::Open
    );
}

#[test]
fn admission_into_a_ready_runway_that_starts_at_a_gate_persists_the_wait() {
    let scratch = tempfile::tempdir().unwrap();
    let mut store = Store::open(&fixture_storage(scratch.path())).unwrap();
    let lane = "gate-first";
    put_lane(&mut store, lane);
    // Ready, not yet active: the first admission must move it to the gate and keep that move.
    store
        .replace_lane_runway(PROJECT, lane, &[gate("Check", RunwayGate::Decision)], STAMP)
        .unwrap();

    let created = task("3", "runway-fixture#3");
    assert!(matches!(
        store.create_with_facts(
            &created,
            &event("admitted"),
            TaskAdmissionFacts {
                runway_lane: Some((PROJECT, lane)),
                ..TaskAdmissionFacts::default()
            },
        ),
        Err(StoreError::RunwayGate { .. })
    ));
    assert!(matches!(
        store.lane_runway(PROJECT, lane).unwrap().state,
        RunwayState::WaitingAtGate
    ));
    assert_eq!(store.task_runway_link("3").unwrap(), None);

    let promote_lane = "promote-gate";
    put_lane(&mut store, promote_lane);
    store
        .replace_lane_runway(
            PROJECT,
            promote_lane,
            &[gate("Check", RunwayGate::Decision)],
            STAMP,
        )
        .unwrap();
    let promoted = task("4", "runway-fixture#4");
    let promoted_lead = lead(&mut store, "gate-first-lead", &promoted.brief().text);
    assert!(matches!(
        promote_into_lane(&mut store, &promoted_lead, &promoted, promote_lane),
        Err(StoreError::RunwayGate { .. })
    ));
    assert_eq!(
        store
            .item(PROJECT, "gate-first-lead")
            .unwrap()
            .unwrap()
            .state,
        ItemState::Open
    );
    assert!(matches!(
        store.lane_runway(PROJECT, "promote-gate").unwrap().state,
        RunwayState::WaitingAtGate
    ));
    assert_eq!(store.task_runway_link("4").unwrap(), None);
}
