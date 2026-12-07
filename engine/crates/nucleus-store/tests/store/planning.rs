use nucleus_store::planning::{
    Decision, DecisionAnswerInput, DecisionAnswerOrigin, DecisionInput, DecisionKind,
    DecisionOption, DecisionTarget, Horizon, Item, ItemContent, ItemDisposition, ItemKind,
    ItemSource, ItemState, LaneDisposition, LaneDocument, Plan, PlanLane,
    ProjectRemovalConfirmation, PromotionCheck, RecordKind, WriteAt,
};

use super::*;

const STAMP: WriteAt<'_> = WriteAt {
    actor: "planner",
    at_ms: 10,
};

fn promote_item(
    store: &mut Store,
    source: &ItemSource,
    task: &Task,
    event: &EventDraft,
    stamp: WriteAt<'_>,
) -> Result<(Item, i64), StoreError> {
    let check = PromotionCheck {
        body: &task.brief().text,
        version: None,
        source_body: None,
    };
    store.promote_item_with_facts(
        source,
        check,
        task,
        event,
        stamp,
        TaskAdmissionFacts::default(),
    )
}

fn answer_decision(
    store: &mut Store,
    project: &str,
    id: &str,
    input: DecisionAnswerInput,
    stamp: WriteAt<'_>,
) -> Result<Decision, StoreError> {
    let (decision, _) = store.answer_decision_with_notice(
        project,
        id,
        input,
        stamp,
        DecisionAnswerOrigin::Direct,
        None,
    )?;
    Ok(decision)
}

#[test]
fn plan_write_checks_completion_criteria_and_keeps_the_last_valid_order() {
    let scratch = tempfile::tempdir().expect("scratch");
    let mut store = Store::open(&fixture_storage(scratch.path())).expect("store");
    store
        .put_lane(
            "project",
            "delivery",
            0,
            LaneDocument {
                title: "Delivery".into(),
                aim: "Ship".into(),
                document: String::new(),
            },
            STAMP,
        )
        .expect("create lane");
    let mut plan = Plan {
        version: 0,
        lanes: vec![PlanLane {
            key: "delivery".into(),
            horizon: Horizon::Now,
            done_when: String::new(),
            status_note: "a long status note ".repeat(30),
        }],
    };
    plan = store
        .set_plan("project", plan, STAMP)
        .expect("empty criterion");
    plan.lanes[0].done_when = "📦".repeat(150);
    let saved = store
        .set_plan("project", plan, STAMP)
        .expect("exact boundary");
    for invalid in [
        format!("{}x", saved.lanes[0].done_when),
        "a\rb".into(),
        "a\nb".into(),
    ] {
        let mut changed = saved.clone();
        changed.lanes[0].done_when = invalid;
        assert!(matches!(
            store.set_plan("project", changed, STAMP),
            Err(StoreError::PlanningInput)
        ));
    }
    assert_eq!(store.plan("project").expect("read back"), saved);
}

fn save_finished_step(store: &mut Store, note: &str) -> i64 {
    store
        .put_lane(
            "project",
            "delivery",
            0,
            LaneDocument {
                title: "Delivery".into(),
                aim: "Ship".into(),
                document: String::new(),
            },
            STAMP,
        )
        .unwrap();
    store
        .set_plan(
            "project",
            Plan {
                version: 0,
                lanes: vec![PlanLane {
                    key: "delivery".into(),
                    horizon: Horizon::Now,
                    done_when: "Done".into(),
                    status_note: note.into(),
                }],
            },
            STAMP,
        )
        .unwrap();
    let clock = store
        .planning_history("project", RecordKind::Plan, "project")
        .unwrap()[0]
        .sequence;
    store
        .set_lane_status(
            "project",
            "delivery",
            LaneDisposition::Done {
                note: "Closed".into(),
            },
            STAMP,
        )
        .unwrap();
    clock
}

#[derive(Clone, Copy)]
enum RemovalPath {
    Initial,
    Retry,
    Recovery,
}

fn add_removal_sequence(store: &mut Store, project: &str, lane: &str) {
    use nucleus_store::planning::{SequenceLead, SequenceStep};
    store
        .add_item_with_author_project(
            project,
            "lead".into(),
            ItemKind::Lead,
            ItemContent {
                title: "Lead".into(),
                body: String::new(),
                lanes: vec![],
            },
            None,
            STAMP,
        )
        .unwrap();
    let stage = SequenceStep {
        id: format!("{project}-stage"),
        step_type: "stage".into(),
        kind: None,
        title: "Stage".into(),
        instructions: String::new(),
        status: "pending".into(),
        targets: vec![],
        leads: vec![SequenceLead {
            lead_id: "lead".into(),
            task_id: None,
            task: None,
        }],
    };
    let checkpoint = SequenceStep {
        id: format!("{project}-check"),
        step_type: "checkpoint".into(),
        kind: Some("decision".into()),
        title: "Review".into(),
        instructions: String::new(),
        status: "pending".into(),
        targets: vec![],
        leads: vec![],
    };
    store
        .set_lane_sequence(project, lane, 0, vec![stage, checkpoint], "Initial", STAMP)
        .unwrap();
    store
        .authorize_lane_sequence(
            project,
            lane,
            1,
            &format!("{project}-auth"),
            "operator",
            "Proceed",
            STAMP,
        )
        .unwrap();
}

fn add_removal_milestone(store: &mut Store, project: &str) {
    use nucleus_store::planning::{CreateMilestoneInput, MilestoneTargetKind};

    store
        .put_lane(
            project,
            "milestone-member",
            0,
            LaneDocument {
                title: "Milestone member".into(),
                aim: "Ship".into(),
                document: String::new(),
            },
            STAMP,
        )
        .unwrap();
    let milestone = store
        .create_milestone(
            project,
            &CreateMilestoneInput {
                id: Some("ms-delivery".into()),
                title: "Delivery milestone".into(),
                scope: "Scope".into(),
                target_kind: MilestoneTargetKind::Checkpoint,
                report_lane_key: None,
                lanes: vec!["milestone-member".into()],
            },
            Some("create-milestone"),
            STAMP,
        )
        .unwrap()
        .milestone;
    store
        .activate_milestone(project, &milestone.id, milestone.revision, None, STAMP)
        .unwrap();
    store
        .set_lane_status(
            project,
            "milestone-member",
            LaneDisposition::Done {
                note: "Shipped".into(),
            },
            STAMP,
        )
        .unwrap();
}

fn add_removal_runway(store: &mut Store, project: &str) {
    use nucleus_store::planning::{RunwayItemDefinition, RunwayItemInput, RunwayItemKind};

    let id = format!("{project}-runway-task");
    store
        .create_with_facts(
            &task(&id, &id),
            &event("admitted"),
            TaskAdmissionFacts::default(),
        )
        .unwrap();
    store
        .replace_lane_runway(
            project,
            "delivery",
            &[RunwayItemInput {
                id: None,
                definition: RunwayItemDefinition {
                    title: "Initial phase".into(),
                    kind: RunwayItemKind::Phase {
                        intent: "Ship".into(),
                    },
                },
            }],
            STAMP,
        )
        .unwrap();
    store.activate_lane_runway(project, "delivery").unwrap();
    store
        .link_task_to_runway_phase(project, "delivery", &id)
        .unwrap();
}

#[expect(
    clippy::too_many_lines,
    reason = "exercise each project-removal path and verify isolation"
)]
fn assert_removal_evicts_finished_steps(path: RemovalPath) {
    use nucleus_store::{ProjectSettings, Projects, RemovedProject};
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let settings = SettingsFile::open(&scratch.path().canonicalize().unwrap()).unwrap();
    let project: ProjectSettings =
        serde_json::from_value(serde_json::json!({"name":"Fixture", "repositories":[]})).unwrap();
    let revision = settings.read::<Projects>().unwrap().revision;
    settings
        .edit::<Projects>(&revision, |registry| {
            registry.projects.insert("project".into(), project.clone());
            Ok(())
        })
        .unwrap();
    let mut store = Store::open(&storage).unwrap();
    store
        .put_lane(
            "other",
            "delivery",
            0,
            LaneDocument {
                title: "Other".into(),
                aim: "Ship".into(),
                document: String::new(),
            },
            STAMP,
        )
        .unwrap();
    add_removal_sequence(&mut store, "other", "delivery");
    add_removal_milestone(&mut store, "other");
    add_removal_runway(&mut store, "other");
    // Writes for the surviving project must precede the cached plan's clock.
    let old_clock = save_finished_step(&mut store, "Old");
    add_removal_sequence(&mut store, "project", "delivery");
    add_removal_milestone(&mut store, "project");
    add_removal_runway(&mut store, "project");
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    for project in ["project", "other"] {
        db.execute(
            "INSERT INTO planning_decisions (project, id, snapshot) VALUES (?1, 'decision', '{}')",
            [project],
        )
        .unwrap();
        db.execute("INSERT INTO checkpoint_checkins (id, project_id, lane_key, revision, step_id, cause_key, decision_id, created_at, updated_at) VALUES (?1, ?2, 'delivery', 1, ?3, 'reached', 'decision', 10, 10)", rusqlite::params![format!("{project}-checkin"), project, format!("{project}-check")]).unwrap();
    }
    let tables = [
        "task_runway_links",
        "lane_runway_history",
        "lane_runway_items",
        "lane_runways",
        "milestone_wakeups",
        "milestone_barriers",
        "milestone_write_receipts",
        "milestone_lanes",
        "milestones",
        "lane_step_wakeups",
        "checkpoint_checkins",
        "lane_authorizations",
        "lane_step_leads",
        "lane_steps",
        "lane_sequence_revisions",
    ];
    let count = |table: &str, project: &str| -> i64 {
        db.query_row(
            &format!("SELECT count(*) FROM {table} WHERE project_id = ?1"),
            [project],
            |row| row.get(0),
        )
        .unwrap()
    };
    let other_rows = tables.map(|table| {
        assert!(count(table, "project") > 0, "seeded {table} for project");
        let rows = count(table, "other");
        assert!(rows > 0, "seeded {table} for other project");
        rows
    });
    assert_eq!(
        store
            .finished_plan_lanes("project", &store.lanes("project").unwrap())
            .unwrap()[0]
            .0
            .status_note,
        "Old"
    );
    let digest = store
        .project_removal_preview(&settings, "project", |_| false)
        .unwrap()
        .digest;
    if matches!(path, RemovalPath::Retry | RemovalPath::Recovery) {
        let revision = settings.read::<Projects>().unwrap().revision;
        settings
            .edit::<Projects>(&revision, |registry| {
                registry.projects.remove("project");
                registry.removed.insert(
                    "project".into(),
                    RemovedProject {
                        repositories: vec![],
                        blocked_origins: std::collections::BTreeSet::new(),
                        cleanup_pending: true,
                        digest: digest.clone(),
                        reason: "Retired".into(),
                        removed_at_ms: 20,
                        confirmed_by: None,
                    },
                );
                Ok(())
            })
            .unwrap();
    }
    if matches!(path, RemovalPath::Recovery) {
        store.clean_removed_projects(&settings).unwrap();
    } else {
        store
            .remove_project(
                &settings,
                "project",
                ProjectRemovalConfirmation {
                    digest,
                    reason: "Retired".into(),
                    removed_at_ms: 20,
                    confirmed_by: None,
                },
                |_| false,
            )
            .unwrap();
    }
    for (table, rows) in tables.into_iter().zip(other_rows) {
        assert_eq!(count(table, "project"), 0, "{table} removed");
        assert_eq!(
            count(table, "other"),
            rows,
            "{table} for other project survives"
        );
    }
    let revision = settings.read::<Projects>().unwrap().revision;
    settings
        .edit::<Projects>(&revision, |registry| {
            registry.projects.insert("project".into(), project);
            Ok(())
        })
        .unwrap();
    let new_clock = save_finished_step(&mut store, "New");
    assert_eq!(new_clock, old_clock, "fixture must reproduce clock reuse");
    assert_eq!(
        store
            .finished_plan_lanes("project", &store.lanes("project").unwrap())
            .unwrap()[0]
            .0
            .status_note,
        "New"
    );
}

#[test]
fn project_removal_forgets_cached_finished_steps() {
    assert_removal_evicts_finished_steps(RemovalPath::Initial);
}

#[test]
fn interrupted_project_removal_forgets_cached_finished_steps() {
    assert_removal_evicts_finished_steps(RemovalPath::Recovery);
}

#[test]
fn retried_project_removal_forgets_cached_finished_steps() {
    assert_removal_evicts_finished_steps(RemovalPath::Retry);
}

#[test]
fn finished_plan_step_survives_later_saves_and_history_compaction() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    let document = LaneDocument {
        title: "Delivery".into(),
        aim: "Ship".into(),
        document: "first".into(),
    };
    store
        .put_lane("project", "delivery", 0, document.clone(), STAMP)
        .unwrap();
    let step = PlanLane {
        key: "delivery".into(),
        horizon: Horizon::Now,
        done_when: "Shipped".into(),
        status_note: "Last saved".into(),
    };
    store
        .set_plan(
            "project",
            Plan {
                version: 0,
                lanes: vec![step.clone()],
            },
            STAMP,
        )
        .unwrap();
    store
        .set_lane_status(
            "project",
            "delivery",
            LaneDisposition::Done {
                note: "Landed".into(),
            },
            WriteAt { at_ms: 20, ..STAMP },
        )
        .unwrap();
    let mut version = 1;
    for _ in 0..25 {
        version = store
            .set_plan(
                "project",
                Plan {
                    version,
                    lanes: vec![],
                },
                STAMP,
            )
            .unwrap()
            .version;
    }
    for version in 1..=25 {
        let mut edit = document.clone();
        edit.document = format!("edit {version}");
        store
            .put_lane("project", "delivery", version, edit, STAMP)
            .unwrap();
    }
    Store::compact_planning_history(storage.database(), i64::MAX, 60 * 86_400_000).unwrap();
    assert_eq!(
        store
            .finished_plan_lanes("project", &store.lanes("project").unwrap())
            .unwrap(),
        vec![(step, Some(20))]
    );
    store
        .set_lane_status("project", "delivery", LaneDisposition::Open, STAMP)
        .unwrap();
    assert!(
        store
            .finished_plan_lanes("project", &store.lanes("project").unwrap())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn finished_plan_step_uses_saved_version_order_for_legacy_history() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    store
        .put_lane(
            "project",
            "delivery",
            0,
            LaneDocument {
                title: "Delivery".into(),
                aim: "Ship".into(),
                document: String::new(),
            },
            STAMP,
        )
        .unwrap();
    store
        .set_plan(
            "project",
            Plan {
                version: 0,
                lanes: vec![PlanLane {
                    key: "delivery".into(),
                    horizon: Horizon::Next,
                    done_when: "New".into(),
                    status_note: "Latest".into(),
                }],
            },
            STAMP,
        )
        .unwrap();
    store
        .set_lane_status(
            "project",
            "delivery",
            LaneDisposition::Dropped {
                note: "Stopped".into(),
            },
            STAMP,
        )
        .unwrap();
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.execute("INSERT INTO planning_history (project,kind,id,actor,at_ms,action,snapshot) VALUES ('project','plan','project','import',100,'legacy_version',?1)", [r#"{"version":0,"entries":[{"lane":"delivery","horizon":"now","note":"Older"}]}"#]).unwrap();
    let result = store
        .finished_plan_lanes("project", &store.lanes("project").unwrap())
        .unwrap();
    assert_eq!(result[0].0.status_note, "Latest");
    db.execute("INSERT INTO planning_history (project,kind,id,actor,at_ms,action,snapshot) VALUES ('project','plan','project','import',101,'legacy_version',?1)", [r#"{"version":2,"entries":[{"lane":"delivery","horizon":"later","note":"Imported"}]}"#]).unwrap();
    let result = store
        .finished_plan_lanes("project", &store.lanes("project").unwrap())
        .unwrap();
    assert_eq!(result[0].0.status_note, "Imported");
    assert_eq!(result[0].0.horizon, Horizon::Later);
}

#[test]
fn restored_pending_project_import_keeps_its_journal_and_fences_startup() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    store
        .create_with_facts(
            &task("1", "fixture#1"),
            &event("admitted"),
            TaskAdmissionFacts::default(),
        )
        .expect("admit");
    drop(store);

    let db = Connection::open(storage.database().path().join("engine.sqlite")).expect("fixture");
    let pending = r#"{"revision":"before-publication","registry":{"projects":{}}}"#;
    db.execute(
        "INSERT INTO legacy_project_import (singleton, pending) VALUES (1, ?1)",
        [pending],
    )
    .expect("interrupted publication");
    assert!(matches!(
        Store::open(&storage),
        Err(StoreError::ProjectImportPending)
    ));
    let saved: String = db
        .query_row("SELECT pending FROM legacy_project_import", [], |row| {
            row.get(0)
        })
        .expect("preserved journal");
    assert_eq!(saved, pending);

    db.execute("UPDATE legacy_project_import SET pending = NULL", [])
        .expect("fixture completed publication");
    let reopened = Store::open(&storage).expect("completed publication opens");
    assert_eq!(row(&reopened, "1").number, Some(1));
}

#[test]
fn promotion_rolls_back_on_task_conflict_and_retains_the_source() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    let existing = task("1", "fixture#1");
    store
        .create_with_facts(&existing, &event("admitted"), TaskAdmissionFacts::default())
        .expect("existing task");
    let lead = store
        .add_item_with_author_project(
            "project",
            "idea".into(),
            ItemKind::Lead,
            ItemContent {
                title: "A greeting".into(),
                body: existing.brief().text.clone(),
                lanes: vec![],
            },
            None,
            STAMP,
        )
        .expect("add lead");
    let source = ItemSource {
        project_id: "project".into(),
        item_id: lead.id,
    };
    let duplicate = task("2", "fixture#1");
    assert!(promote_item(&mut store, &source, &duplicate, &event("admitted"), STAMP).is_err());
    assert!(stored(&store, "2").expect("task read").is_none());
    assert_eq!(
        store
            .item("project", "idea")
            .expect("item read")
            .unwrap()
            .state,
        ItemState::Open
    );
    assert_eq!(
        store
            .planning_history("project", RecordKind::Item, "idea")
            .expect("item history")
            .len(),
        1
    );

    let admitted = task("3", "fixture#2");
    let (promoted, number) =
        promote_item(&mut store, &source, &admitted, &event("admitted"), STAMP).expect("promote");
    assert_eq!(number, 2);
    assert_eq!(
        promoted.state,
        ItemState::Promoted {
            task_id: "3".into()
        }
    );
    assert_eq!(store.task_source("3").expect("source read"), Some(source));
    assert_eq!(store.history("3", None, 5).expect("task history").len(), 1);
    assert_eq!(
        store
            .planning_history("project", RecordKind::Item, "idea")
            .expect("item history")
            .len(),
        2
    );
}

#[test]
fn legacy_duplicate_decision_labels_remain_answerable_by_id() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    let input = DecisionInput {
        question: "Choose a route".into(),
        options: [
            ("first", "Same"),
            ("second", " Same "),
            ("third", "Third"),
            ("fourth", "Fourth"),
        ]
        .into_iter()
        .map(|(id, label)| DecisionOption {
            id: id.into(),
            label: label.into(),
        })
        .collect(),
    };
    assert!(matches!(
        store.add_decision("project", "new".into(), input.clone(), STAMP),
        Err(StoreError::DuplicateDecisionOptionLabel)
    ));
    assert!(store.decisions("project", false).unwrap().is_empty());
    drop(store);
    let snapshot = nucleus_store::planning::Decision {
        id: "legacy".into(),
        project_id: "project".into(),
        input: input.clone(),
        author: "planner".into(),
        created_at_ms: 10,
        answer: None,
        task: None,
        checkin: None,
        withdrawn: false,
    };
    let db = Connection::open(storage.database().path().join("engine.sqlite"))
        .expect("fixture database");
    db.execute(
        "INSERT INTO planning_decisions (project, id, snapshot) VALUES ('project', 'legacy', ?1)",
        [serde_json::to_string(&snapshot).unwrap()],
    )
    .unwrap();
    drop(db);
    let mut store = Store::open(&storage).expect("reopen legacy row");
    assert_eq!(store.decisions("project", true).unwrap(), [snapshot]);
    let answer = DecisionAnswerInput {
        option_id: "second".into(),
        answer: None,
        based_on_option_id: None,
        note: None,
    };
    let result = answer_decision(&mut store, "project", "legacy", answer.clone(), STAMP).unwrap();
    assert_eq!(result.input, input);
    assert_eq!(result.answer.unwrap().input, answer);
}

#[test]
fn task_decision_keeps_one_answer_and_hides_obsolete_questions() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    let head = "a".repeat(40).parse().expect("head");
    let pr = PullRequest {
        url: "https://github.com/example/fixture/pull/1".into(),
        head,
    };
    let observed = Observation {
        forge: Observed::Known(Forge::Merged {
            pr: pr.clone(),
            commit: pr.head.clone(),
        }),
        ..observation()
    };
    let input = DecisionInput {
        question: "Accept the merge?".into(),
        options: [("accept", "Accept"), ("decline", "Decline")]
            .into_iter()
            .map(|(id, label)| DecisionOption {
                id: id.into(),
                label: label.into(),
            })
            .collect(),
    };
    for id in ["answered", "stale"] {
        let mut identity = task(id, id).identity().clone();
        identity.entry = Entry::ReviewEntry;
        let mut task = Task::new(identity, "Review entry.".into(), Some(pr.clone()));
        assert!(matches!(task.reconcile(&observed), Action::Ask(_)));
        store
            .create_with_facts(&task, &event("admitted"), TaskAdmissionFacts::default())
            .expect("task");
        let target = DecisionTarget {
            task_id: id.into(),
            task_version: 1,
            kind: DecisionKind::Question,
        };
        let decision = store
            .ensure_task_decision("project", target.clone(), input.clone(), STAMP)
            .expect("ensure");
        let repeated = store
            .ensure_task_decision("project", target.clone(), input.clone(), STAMP)
            .expect("ensure again");
        assert_eq!(decision, repeated);

        let custom = DecisionAnswerInput {
            option_id: String::new(),
            answer: Some("Please review first".into()),
            based_on_option_id: Some("accept".into()),
            note: None,
        };
        assert!(matches!(
            answer_decision(&mut store, "project", &decision.id, custom, STAMP),
            Err(StoreError::PlanningInput)
        ));

        let answer = DecisionAnswerInput {
            option_id: "accept".into(),
            answer: None,
            based_on_option_id: None,
            note: Some("Accepted.".into()),
        };
        if id == "answered" {
            let answered =
                answer_decision(&mut store, "project", &decision.id, answer.clone(), STAMP)
                    .expect("answer");
            store
                .withdraw_task_decision("project", &target, STAMP)
                .expect("cleanup");
            assert_eq!(
                store.decision("project", &decision.id).expect("decision"),
                Some(answered)
            );
        } else {
            task.command(
                Command::Cancel,
                &Authority::Operator {
                    actor: "operator".into(),
                },
                &observed,
            )
            .expect("cancel");
            let current = row(&store, id);
            save_row(&mut store, &current, &task, &event("cancel")).expect("cancel row");
        }
        assert!(matches!(
            answer_decision(&mut store, "project", &decision.id, answer, STAMP),
            Err(StoreError::PlanningConflict)
        ));
        assert!(
            store
                .decisions("project", true)
                .expect("pending")
                .is_empty()
        );
    }
}

#[test]
fn retained_history_preserves_item_times_and_edit_versions() {
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let mut store = Store::open(&storage).unwrap();
    let body = |v: u32| ItemContent {
        title: format!("Item {v}"),
        body: "details".into(),
        lanes: vec![],
    };
    store
        .add_item_with_author_project(
            "project",
            "i".into(),
            ItemKind::Papercut,
            body(0),
            None,
            STAMP,
        )
        .unwrap();
    let mut last = 0;
    for v in 1..=25 {
        last = store
            .edit_item(
                "project",
                "i",
                body(v),
                None,
                WriteAt {
                    at_ms: 100 + u64::from(v),
                    ..STAMP
                },
            )
            .unwrap()
            .version;
    }
    // A byte-identical final write still advances the editor's optimistic revision.
    let saved = store
        .edit_item(
            "project",
            "i",
            body(25),
            Some(last),
            WriteAt {
                at_ms: 300,
                ..STAMP
            },
        )
        .unwrap();
    let now = 60 * 86_400_000;
    assert_eq!(
        Store::compact_planning_history(storage.database(), saved.version, now).unwrap(),
        7
    );
    assert_eq!(
        Store::compact_planning_history(storage.database(), saved.version, now).unwrap(),
        0
    );
    drop(store);
    let mut store = Store::open(&storage).unwrap();
    let current = store.items_with_times("project").unwrap().pop().unwrap();
    assert_eq!(
        (
            current.created_at_ms,
            current.updated_at_ms,
            current.version
        ),
        (Some(10), Some(300), saved.version)
    );
    assert!(matches!(
        store.edit_item("project", "i", body(26), Some(last), STAMP),
        Err(StoreError::PlanningConflict)
    ));
    let next = store
        .edit_item("project", "i", body(26), Some(saved.version), STAMP)
        .unwrap();
    assert!(next.version > saved.version);
}

#[test]
fn item_author_project_survives_store_reopen() {
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let mut store = Store::open(&storage).unwrap();
    let saved = store
        .add_item_with_author_project(
            "project",
            "i-planner".into(),
            ItemKind::Papercut,
            ItemContent {
                title: "Readable author".into(),
                body: "A stored planner attribution.".into(),
                lanes: vec![],
            },
            Some("project".into()),
            STAMP,
        )
        .unwrap();
    assert_eq!(saved.author_project_id.as_deref(), Some("project"));
    drop(store);

    let reopened = Store::open(&storage).unwrap();
    assert_eq!(
        reopened
            .item("project", "i-planner")
            .unwrap()
            .unwrap()
            .author_project_id
            .as_deref(),
        Some("project")
    );
}

#[test]
fn versioned_edits_apply_to_leads_at_their_current_version() {
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let mut store = Store::open(&storage).unwrap();
    let content = |title: &str| ItemContent {
        title: title.into(),
        body: "details".into(),
        lanes: vec![],
    };
    store
        .add_item_with_author_project(
            "project",
            "lead".into(),
            ItemKind::Lead,
            content("Lead"),
            None,
            STAMP,
        )
        .unwrap();
    let current = store.items_with_times("project").unwrap().pop().unwrap();
    let saved = store
        .edit_item(
            "project",
            "lead",
            content("Edited"),
            Some(current.version),
            STAMP,
        )
        .unwrap();
    assert_eq!(saved.item.content.title, "Edited");
    assert!(matches!(
        store.edit_item(
            "project",
            "lead",
            content("Stale"),
            Some(current.version),
            STAMP
        ),
        Err(StoreError::PlanningConflict)
    ));
}

#[test]
fn config_inventory_recognizes_only_real_schema_backup_files() {
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    storage.backup().ensure().unwrap();
    let root = storage.backup().path();
    let path = root.join("engine-before-v11-abc123.sqlite");
    let store = Store::open(&storage).unwrap();
    drop(store);
    std::fs::copy(storage.database().path().join("engine.sqlite"), &path).unwrap();
    let db = Connection::open(&path).unwrap();
    db.pragma_update(None, "user_version", 11).unwrap();
    drop(db);
    assert_eq!(storage.backups().unwrap().issues, 0);
    std::fs::write(root.join("engine-before-v11-ABC123.sqlite"), b"unrelated").unwrap();
    assert_eq!(storage.backups().unwrap().issues, 1);
}

#[test]
fn compaction_uses_original_dates_and_the_verified_backup_boundary() {
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let store = Store::open(&storage).unwrap();
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    let now = 1_795_612_000_000_i64;
    for seq in 1..=25 {
        // First is a recent native edit, second is an old imported version
        // recorded today. The final two simulate writes after capture.
        let action = if seq == 2 { "legacy_version" } else { "put" };
        let snapshot = serde_json::json!({"version":seq,"createdAt":"2020-01-01T00:00:00Z"});
        let at_ms = if seq < 3 { now } else { 10 };
        db.execute(
            "INSERT INTO planning_history VALUES (?1,'project','lane','key','planner',?2,?3,?4)",
            rusqlite::params![seq, at_ms, action, snapshot.to_string()],
        )
        .unwrap();
    }
    assert_eq!(
        Store::compact_planning_history(storage.database(), 23, now.cast_unsigned()).unwrap(),
        2
    );
    let saved: Vec<_> = store
        .planning_history("project", RecordKind::Lane, "key")
        .unwrap()
        .into_iter()
        .map(|v| v.sequence)
        .collect();
    assert_eq!(saved, [vec![1], (4..=25).collect()].concat());
}

#[test]
fn reopen_retains_history_and_fences_stale_versions() {
    let scratch = tempfile::tempdir().expect("scratch");
    let mut store = Store::open(&fixture_storage(scratch.path())).expect("store");
    for (id, state) in [
        (
            "parked",
            ItemState::Parked {
                reason: "Later".into(),
                revisit_at: Some("2026-01-01".into()),
            },
        ),
        (
            "dropped",
            ItemState::Dropped {
                disposition: ItemDisposition::Completed,
                reason: Some("Done".into()),
            },
        ),
    ] {
        store
            .add_item_with_author_project(
                "project",
                id.into(),
                ItemKind::Papercut,
                ItemContent {
                    title: id.into(),
                    body: "Body".into(),
                    lanes: vec![],
                },
                None,
                STAMP,
            )
            .unwrap();
        let stale = store
            .items_with_times("project")
            .unwrap()
            .into_iter()
            .find(|i| i.item.id == id)
            .unwrap()
            .version;
        store.set_item_state("project", id, state, STAMP).unwrap();
        assert!(matches!(
            store.reopen_item("project", id, Some(stale), Some("Again"), STAMP),
            Err(StoreError::PlanningConflict)
        ));
        let version = store
            .items_with_times("project")
            .unwrap()
            .into_iter()
            .find(|i| i.item.id == id)
            .unwrap()
            .version;
        assert_eq!(
            store
                .reopen_item("project", id, Some(version), Some("Again"), STAMP)
                .unwrap()
                .item
                .state,
            ItemState::Open
        );
        let history = store
            .planning_history("project", RecordKind::Item, id)
            .unwrap();
        assert_eq!(history.len(), 3);
        assert_eq!(history[2].action, "reopen");
        assert_eq!(history[2].snapshot["note"], "Again");
        if id == "dropped" {
            assert_eq!(history[1].snapshot["disposition"], "completed");
        }
    }
}

#[test]
fn assess_item_writes_history_and_tell_atomically() {
    let scratch = tempfile::tempdir().expect("scratch");
    let mut store = Store::open(&fixture_storage(scratch.path())).expect("store");
    store
        .add_item_with_author_project(
            "project",
            "i-1".into(),
            ItemKind::Lead,
            ItemContent {
                title: "Assess me".into(),
                body: "Body".into(),
                lanes: vec![],
            },
            None,
            STAMP,
        )
        .unwrap();
    let version = store.items_with_times("project").unwrap()[0].version;
    let tell = nucleus_store::TellSubmission {
        key: "assess-1",
        sender: "Nucleus",
        direct: None,
        from_project: "project",
        text: "Assess Lead i-1",
        recorded_at: 1000,
        no_live_planners: &[],
    };
    let saved = store
        .assess_item(
            "project",
            "i-1",
            Some(version),
            "planner-1",
            STAMP,
            &tell,
            "tell-1",
        )
        .unwrap();
    assert!(saved.version > version);
    assert_eq!(
        store
            .planning_history("project", RecordKind::Item, "i-1")
            .unwrap()
            .len(),
        2
    );
    assert_eq!(store.next_tell().unwrap().unwrap().id, "tell-1");

    // Reusing the same tell ID forces a SQLite constraint error inside the transaction;
    // the history entry must roll back with it.
    let duplicate = nucleus_store::TellSubmission {
        key: "assess-2",
        ..tell
    };
    assert!(
        store
            .assess_item(
                "project",
                "i-1",
                Some(saved.version),
                "planner-1",
                STAMP,
                &duplicate,
                "tell-1"
            )
            .is_err()
    );
    assert_eq!(
        store
            .planning_history("project", RecordKind::Item, "i-1")
            .unwrap()
            .len(),
        2
    );
}

/// Admit a lead with the fixture brief as a papercut-style source, then promote it to task `1`.
fn promoted_lead(store: &mut Store) -> (ItemSource, Task) {
    let first = task("1", "fixture#1");
    let lead = store
        .add_item_with_author_project(
            "project",
            "idea".into(),
            ItemKind::Lead,
            ItemContent {
                title: "A greeting".into(),
                body: first.brief().text.clone(),
                lanes: vec![],
            },
            None,
            STAMP,
        )
        .expect("add lead");
    let source = ItemSource {
        project_id: "project".into(),
        item_id: lead.id,
    };
    promote_item(store, &source, &first, &event("admitted"), STAMP).expect("promote");
    (source, first)
}

fn operator() -> Authority {
    Authority::Operator {
        actor: "operator".into(),
    }
}

#[test]
fn a_promoted_item_drops_only_after_its_linked_task_is_cancelled() {
    let scratch = tempfile::tempdir().expect("scratch");
    let mut store = Store::open(&fixture_storage(scratch.path())).expect("store");
    let (source, first) = promoted_lead(&mut store);
    let dropped = ItemState::Dropped {
        disposition: ItemDisposition::Deprecated,
        reason: Some("Superseded".into()),
    };
    // An active linked task fences the drop, and the item stays promoted.
    assert!(matches!(
        store.set_item_state("project", "idea", dropped.clone(), STAMP),
        Err(StoreError::PlanningConflict)
    ));

    let mut cancelled = first.clone();
    cancelled
        .command(Command::Cancel, &operator(), &observation())
        .expect("cancel");
    let current = row(&store, "1");
    save_row(&mut store, &current, &cancelled, &event("cancel")).expect("save");
    let before = row(&store, "1");

    store
        .set_item_state("project", "idea", dropped.clone(), STAMP)
        .expect("drop the cancelled promotion");
    assert_eq!(
        store
            .item("project", "idea")
            .expect("item read")
            .expect("item")
            .state,
        dropped
    );
    // The task, its source link and its row version are unchanged by the drop.
    assert_eq!(row(&store, "1"), before);
    assert_eq!(store.task_source("1").expect("link"), Some(source.clone()));
    let history = store
        .planning_history("project", RecordKind::Item, "idea")
        .expect("history");
    assert_eq!(history.len(), 3);
    assert_eq!(history[2].action, "drop");
    assert_eq!(history[2].snapshot["disposition"], "deprecated");
    assert_eq!(history[2].snapshot["reason"], "Superseded");
    let promoted: Item = serde_json::from_value(history[1].snapshot.clone()).expect("promote");
    assert_eq!(
        promoted.state,
        ItemState::Promoted {
            task_id: "1".into()
        }
    );

    // A dropped item cannot be promoted again, parked, or admitted as a second task.
    let repeat = task("2", "fixture#2");
    assert!(matches!(
        promote_item(&mut store, &source, &repeat, &event("admitted"), STAMP),
        Err(StoreError::PlanningConflict)
    ));
    assert_eq!(stored(&store, "2").expect("read"), None);
    assert!(matches!(
        store.set_item_state(
            "project",
            "idea",
            ItemState::Parked {
                reason: "Later".into(),
                revisit_at: None,
            },
            STAMP,
        ),
        Err(StoreError::PlanningConflict)
    ));

    // Reopening the dropped item keeps its source link. The preserved UNIQUE(project, item_id)
    // row refuses a second admission from the same item, and the attempt rolls back.
    store
        .reopen_item("project", "idea", None, None, STAMP)
        .expect("reopen");
    assert!(matches!(
        promote_item(&mut store, &source, &repeat, &event("admitted"), STAMP),
        Err(StoreError::PlanningConflict)
    ));
    assert_eq!(stored(&store, "2").expect("read"), None);
    assert_eq!(store.task_source("2").expect("link"), None);
    assert_eq!(store.task_source("1").expect("link"), Some(source.clone()));
    assert_eq!(
        store
            .item("project", "idea")
            .expect("item")
            .expect("present")
            .state,
        ItemState::Open
    );
}

#[test]
fn a_promoted_item_stays_promoted_while_its_task_is_resumed_or_done() {
    let scratch = tempfile::tempdir().expect("scratch");
    let mut store = Store::open(&fixture_storage(scratch.path())).expect("store");
    let (source, first) = promoted_lead(&mut store);
    let dropped = ItemState::Dropped {
        disposition: ItemDisposition::Completed,
        reason: None,
    };

    // A resume after cancellation returns the task to the queue, so the drop is refused.
    let mut task_now = first.clone();
    task_now
        .command(Command::Cancel, &operator(), &observation())
        .expect("cancel");
    let current = row(&store, "1");
    save_row(&mut store, &current, &task_now, &event("cancel")).expect("save cancel");
    task_now
        .command(Command::Move(Phase::Queued), &operator(), &observation())
        .expect("resume");
    let current = row(&store, "1");
    save_row(&mut store, &current, &task_now, &event("resume")).expect("save resume");
    assert!(matches!(
        store.set_item_state("project", "idea", dropped.clone(), STAMP),
        Err(StoreError::PlanningConflict)
    ));
    assert_eq!(
        store
            .item("project", "idea")
            .expect("item")
            .expect("present")
            .state,
        ItemState::Promoted {
            task_id: "1".into()
        }
    );

    // A done task is never a cancelled promotion, even though its item is still linked.
    let mut value = serde_json::to_value(&task_now).expect("task value");
    value["phase"] = serde_json::json!("done");
    let done: Task = serde_json::from_value(value).expect("done task");
    let current = row(&store, "1");
    save_row(&mut store, &current, &done, &event("done")).expect("save done");
    assert!(matches!(
        store.set_item_state("project", "idea", dropped, STAMP),
        Err(StoreError::PlanningConflict)
    ));
    assert_eq!(store.task_source("1").expect("link"), Some(source));
}

/// Snapshot what a refused drop must leave untouched: the item, its history, the task row
/// and its source link.
fn refused_drop_snapshot(
    store: &Store,
    project: &str,
    id: &str,
) -> (Item, usize, TaskRow, Option<ItemSource>) {
    (
        store.item(project, id).expect("item").expect("present"),
        store
            .planning_history(project, RecordKind::Item, id)
            .expect("history")
            .len(),
        row(store, "1"),
        store.task_source("1").expect("link"),
    )
}

#[test]
fn a_cancelled_task_does_not_authorize_a_drop_of_another_items_link() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    let (source, first) = promoted_lead(&mut store);
    let mut cancelled = first.clone();
    cancelled
        .command(Command::Cancel, &operator(), &observation())
        .expect("cancel");
    let current = row(&store, "1");
    save_row(&mut store, &current, &cancelled, &event("cancel")).expect("save cancel");
    let dropped = ItemState::Dropped {
        disposition: ItemDisposition::Deprecated,
        reason: Some("Wrong item".into()),
    };
    let db = Connection::open(storage.database().path().join("engine.sqlite")).expect("fixture");

    // A same-project item that names the cancelled task but is not its link.
    store
        .add_item_with_author_project(
            "project",
            "other".into(),
            ItemKind::Lead,
            ItemContent {
                title: "Another lead".into(),
                body: first.brief().text.clone(),
                lanes: vec![],
            },
            None,
            STAMP,
        )
        .expect("other lead");
    db.execute(
        "UPDATE planning_items SET snapshot = json_set(snapshot, '$.state', 'promoted', '$.taskId', '1') WHERE project = 'project' AND id = 'other'",
        [],
    )
    .expect("claim cancelled task");
    assert_eq!(
        store
            .item("project", "other")
            .expect("item")
            .expect("present")
            .state,
        ItemState::Promoted {
            task_id: "1".into()
        }
    );
    let before_other = refused_drop_snapshot(&store, "project", "other");
    assert!(matches!(
        store.set_item_state("project", "other", dropped.clone(), STAMP),
        Err(StoreError::PlanningConflict)
    ));
    assert_eq!(
        refused_drop_snapshot(&store, "project", "other"),
        before_other
    );

    // The same item id in another project names the cancelled task too.
    store
        .add_item_with_author_project(
            "elsewhere",
            "idea".into(),
            ItemKind::Lead,
            ItemContent {
                title: "Same id elsewhere".into(),
                body: first.brief().text.clone(),
                lanes: vec![],
            },
            None,
            STAMP,
        )
        .expect("elsewhere lead");
    db.execute(
        "UPDATE planning_items SET snapshot = json_set(snapshot, '$.state', 'promoted', '$.taskId', '1') WHERE project = 'elsewhere' AND id = 'idea'",
        [],
    )
    .expect("claim cancelled task elsewhere");
    assert!(matches!(
        store.set_item_state("elsewhere", "idea", dropped.clone(), STAMP),
        Err(StoreError::PlanningConflict)
    ));
    assert_eq!(
        store.task_source("1").expect("link"),
        Some(source.clone()),
        "the task keeps its original link"
    );

    // A link that was lost: the cancelled promotion has no source row left.
    db.execute("DELETE FROM planning_task_sources WHERE task_id = '1'", [])
        .expect("sever link");
    let before = refused_drop_snapshot(&store, "project", "idea");
    assert_eq!(before.3, None);
    assert!(matches!(
        store.set_item_state("project", "idea", dropped, STAMP),
        Err(StoreError::PlanningConflict)
    ));
    assert_eq!(refused_drop_snapshot(&store, "project", "idea"), before);
}

#[test]
fn a_cancelled_task_that_still_holds_a_run_refuses_the_drop() {
    let scratch = tempfile::tempdir().expect("scratch");
    let mut store = Store::open(&fixture_storage(scratch.path())).expect("store");
    let (_source, first) = promoted_lead(&mut store);
    let mut running = first.clone();
    running.reconcile(&observation());
    running
        .reserve_grouped_launch(
            &observation(),
            LaunchInputs {
                scratch: Some(scratch.path().join("r/abcdef001122")),
                thread: "worker".into(),
                started_at: 1,
                input: "first launch".into(),
            },
            &[7; 32],
            None,
            "fixture-group".into(),
        )
        .expect("reserve run");
    let current = row(&store, "1");
    save_row(&mut store, &current, &running, &event("launched")).expect("save run");
    let mut cancelled = running.clone();
    cancelled
        .command(Command::Cancel, &operator(), &observation())
        .expect("cancel");
    let current = row(&store, "1");
    save_row(&mut store, &current, &cancelled, &event("cancel")).expect("save cancel");
    assert!(cancelled.run().is_some(), "the revoked run stays bound");
    let before = refused_drop_snapshot(&store, "project", "idea");
    assert!(matches!(
        store.set_item_state(
            "project",
            "idea",
            ItemState::Dropped {
                disposition: ItemDisposition::Completed,
                reason: None,
            },
            STAMP,
        ),
        Err(StoreError::PlanningConflict)
    ));
    assert_eq!(refused_drop_snapshot(&store, "project", "idea"), before);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise the full sequence and authorization lifecycle"
)]
fn sequence_revisions_validate_membership_and_bound_authority() {
    use nucleus_store::planning::{SequenceLead, SequenceStep};
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    store
        .put_lane(
            "project",
            "delivery",
            0,
            LaneDocument {
                title: "Delivery".into(),
                aim: "Ship".into(),
                document: String::new(),
            },
            STAMP,
        )
        .unwrap();
    for id in ["one", "two"] {
        store
            .add_item_with_author_project(
                "project",
                id.into(),
                ItemKind::Lead,
                ItemContent {
                    title: id.into(),
                    body: String::new(),
                    lanes: vec![],
                },
                None,
                STAMP,
            )
            .unwrap();
    }
    assert_eq!(
        store.lane_sequence("project", "delivery").unwrap().revision,
        0
    );
    let stage = |id: &str, lead: &str| SequenceStep {
        id: id.into(),
        step_type: "stage".into(),
        kind: None,
        title: id.into(),
        instructions: String::new(),
        status: "pending".into(),
        targets: vec![],
        leads: vec![SequenceLead {
            lead_id: lead.into(),
            task_id: None,
            task: None,
        }],
    };
    let checkpoint = |id: &str| SequenceStep {
        id: id.into(),
        step_type: "checkpoint".into(),
        kind: Some("ui_check".into()),
        title: id.into(),
        instructions: String::new(),
        status: "pending".into(),
        targets: vec![],
        leads: vec![],
    };
    let steps = vec![
        stage("first", "one"),
        checkpoint("check"),
        checkpoint("again"),
        stage("last", "two"),
        checkpoint("end"),
    ];
    let saved = store
        .set_lane_sequence("project", "delivery", 0, steps.clone(), "initial", STAMP)
        .unwrap();
    assert_eq!(saved.revision, 1);
    let granted = store
        .authorize_lane_sequence("project", "delivery", 1, "auth", "operator", "go", STAMP)
        .unwrap()
        .authorization
        .unwrap();
    assert_eq!(granted.start_step_id, "first");
    assert_eq!(granted.end_step_id.as_deref(), Some("check"));
    assert!(matches!(
        store.set_lane_sequence("project", "delivery", 0, vec![], "stale", STAMP),
        Err(StoreError::SequenceConflict { current: 1 })
    ));
    for invalid in [
        vec![stage("a", "one"), stage("b", "one")],
        vec![SequenceStep {
            title: " ".into(),
            ..checkpoint("blank")
        }],
        vec![SequenceStep {
            leads: vec![],
            ..stage("empty", "one")
        }],
        vec![SequenceStep {
            kind: Some("unknown".into()),
            ..checkpoint("bad")
        }],
    ] {
        assert!(matches!(
            store.set_lane_sequence("project", "delivery", 1, invalid, "invalid", STAMP),
            Err(StoreError::PlanningInput)
        ));
    }
    let revised = store
        .set_lane_sequence(
            "project",
            "delivery",
            1,
            vec![checkpoint("leading"), stage("last", "two")],
            "redirect",
            STAMP,
        )
        .unwrap();
    assert_eq!(revised.authorization.unwrap().state, "revoked");
    let grant = store
        .authorize_lane_sequence("project", "delivery", 2, "auth2", "operator", "go", STAMP)
        .unwrap()
        .authorization
        .unwrap();
    assert_eq!(grant.end_step_id.as_deref(), Some("leading"));
    let revoked = store
        .revoke_lane_sequence(
            "project",
            "delivery",
            2,
            "auth2",
            "pause",
            WriteAt {
                actor: "operator",
                at_ms: 11,
            },
        )
        .unwrap()
        .authorization
        .unwrap();
    assert_eq!(revoked.ended_by.as_deref(), Some("operator"));
    assert_eq!(revoked.end_reason.as_deref(), Some("pause"));
    assert_eq!(revoked.ended_at, Some(11));
    store
        .set_lane_sequence(
            "project",
            "delivery",
            2,
            vec![stage("last", "two")],
            "No checkpoint",
            STAMP,
        )
        .unwrap();
    let lane_end = store
        .authorize_lane_sequence(
            "project", "delivery", 3, "auth3", "operator", "Proceed", STAMP,
        )
        .unwrap()
        .authorization
        .unwrap();
    assert_eq!(lane_end.start_step_id, "last");
    assert_eq!(lane_end.end_step_id, None);
    drop(store);
    let store = Store::open(&storage).unwrap();
    assert_eq!(
        store.lane_sequence("project", "delivery").unwrap().revision,
        3
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verify migration and retained stage evidence across reopen"
)]
fn sequence_upgrade_preserves_existing_lanes_and_completed_steps_are_immutable() {
    use nucleus_store::planning::{
        AssessmentOutcome, ItemSource, SequenceAssessmentInput, SequenceFence, SequenceLead,
        SequenceStep,
    };
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    store
        .put_lane(
            "project",
            "delivery",
            0,
            LaneDocument {
                title: "Delivery".into(),
                aim: "Ship".into(),
                document: String::new(),
            },
            STAMP,
        )
        .unwrap();
    store
        .add_item_with_author_project(
            "project",
            "lead".into(),
            ItemKind::Lead,
            ItemContent {
                title: "Lead".into(),
                body: String::new(),
                lanes: vec![],
            },
            None,
            STAMP,
        )
        .unwrap();
    let linked_task = task("sequence-task", "fixture#3");
    store
        .create_with_facts(
            &linked_task,
            &event("admitted"),
            TaskAdmissionFacts::default(),
        )
        .unwrap();
    drop(store);
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    db.execute_batch("INSERT INTO batch_shards (task_id, shard_index, phase, branch, threads) VALUES ('sequence-task', 0, 'queued', 'fixture', '{}');
        INSERT INTO batch_executions (execution_id, task_id, shard_index) VALUES ('sequence-task', 'sequence-task', 0);
        INSERT INTO batch_wave_receipts (execution_id, instance, run) VALUES ('sequence-task', 'instance', '{}');
        DROP TABLE lane_step_wakeups; DROP TABLE checkpoint_checkins; DROP TABLE lane_authorizations; DROP TABLE lane_step_leads; DROP TABLE lane_steps; DROP TABLE lane_sequence_revisions; PRAGMA user_version=20;").unwrap();
    drop(db);
    let mut store = Store::open(&storage).unwrap();
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    let preserved: i64 = db.query_row("SELECT count(*) FROM batch_wave_receipts WHERE execution_id='sequence-task' AND instance='instance'", [], |row| row.get(0)).unwrap();
    assert_eq!(
        preserved, 1,
        "schema 20 batch execution evidence survives the sequence upgrade"
    );
    drop(db);
    assert_eq!(
        store.lane_sequence("project", "delivery").unwrap().revision,
        0
    );
    let stage = SequenceStep {
        id: "stage".into(),
        step_type: "stage".into(),
        kind: None,
        title: "Stage".into(),
        instructions: String::new(),
        status: "pending".into(),
        targets: vec![],
        leads: vec![SequenceLead {
            lead_id: "lead".into(),
            task_id: None,
            task: None,
        }],
    };
    store
        .set_lane_sequence("project", "delivery", 0, vec![stage], "initial", STAMP)
        .unwrap();
    store
        .authorize_lane_sequence(
            "project",
            "delivery",
            1,
            "first-grant",
            "operator",
            "go",
            STAMP,
        )
        .unwrap();
    let item_version = store.items_with_times("project").unwrap()[0].version;
    let assessment = store
        .assess_sequence_lead(
            &ItemSource {
                project_id: "project".into(),
                item_id: "lead".into(),
            },
            "delivery",
            "example/fixture",
            SequenceAssessmentInput {
                fence: SequenceFence {
                    revision: 1,
                    step_id: "stage".into(),
                    authorization_id: "first-grant".into(),
                },
                item_version,
                repository: None,
                head: "a".repeat(40).parse().unwrap(),
                outcome: AssessmentOutcome::Ready,
                reason: "Reviewed integration".into(),
                repaired_brief: None,
            },
            STAMP,
        )
        .unwrap();
    drop(store);
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.execute("UPDATE lane_steps SET status='active' WHERE id='stage'", [])
        .unwrap();
    db.execute(
        "UPDATE lane_step_leads SET task_id='sequence-task' WHERE step_id='stage'",
        [],
    )
    .unwrap();
    drop(db);
    let mut store = Store::open(&storage).unwrap();
    let current = store.lane_sequence("project", "delivery").unwrap();
    let mut changed = current.steps.clone();
    changed[0].leads[0].task_id = None;
    assert!(matches!(
        store.set_lane_sequence("project", "delivery", 1, changed, "invalid", STAMP),
        Err(StoreError::PlanningInput)
    ));
    let saved = store
        .set_lane_sequence("project", "delivery", 1, current.steps, "retain", STAMP)
        .unwrap();
    assert_eq!(
        saved.steps[0].leads[0].task_id.as_deref(),
        Some("sequence-task")
    );
    drop(store);
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    let evidence: String = db
        .query_row(
            "SELECT assessment FROM lane_step_leads WHERE revision=2",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(evidence, serde_json::to_string(&assessment).unwrap());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verify schema 22 to 23 upgrade preserves planning, batch, and sequence records"
)]
fn schema_22_upgrades_preserving_records_and_rejecting_stale_revisions() {
    use nucleus_store::planning::{
        CreateMilestoneInput, MilestoneStatus, MilestoneTargetKind, SequenceStep,
        UpdateMilestoneInput,
    };

    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    for (key, title) in [("delivery", "Delivery"), ("qa", "QA")] {
        store
            .put_lane(
                "project",
                key,
                0,
                LaneDocument {
                    title: title.into(),
                    aim: "Ship".into(),
                    document: String::new(),
                },
                STAMP,
            )
            .unwrap();
    }
    let linked_task = task("ms-upgrade-task", "fixture#22");
    store
        .create_with_facts(
            &linked_task,
            &event("admitted"),
            TaskAdmissionFacts::default(),
        )
        .unwrap();
    store
        .set_lane_sequence(
            "project",
            "delivery",
            0,
            vec![SequenceStep {
                id: "check".into(),
                step_type: "checkpoint".into(),
                kind: Some("ui_check".into()),
                title: "Check".into(),
                instructions: String::new(),
                status: "pending".into(),
                targets: vec![],
                leads: vec![],
            }],
            "Initial",
            STAMP,
        )
        .unwrap();
    drop(store);

    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    db.execute_batch(
        "INSERT INTO batch_shards (task_id, shard_index, phase, branch, threads)
             VALUES ('ms-upgrade-task', 0, 'queued', 'fixture', '{}');
         INSERT INTO batch_executions (execution_id, task_id, shard_index)
             VALUES ('ms-upgrade-task', 'ms-upgrade-task', 0);
         INSERT INTO batch_wave_receipts (execution_id, instance, run)
             VALUES ('ms-upgrade-task', 'instance', '{}');
         DROP TABLE milestone_wakeups;
         DROP TABLE milestone_barriers;
         DROP TABLE milestone_write_receipts;
         DROP TABLE milestone_lanes;
         DROP TABLE milestones;
         PRAGMA user_version = 22;",
    )
    .unwrap();
    drop(db);

    let mut store = Store::open(&storage).unwrap();
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    let version: i32 = db
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, current_schema_version());
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM batch_wave_receipts WHERE execution_id = 'ms-upgrade-task'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap(),
        1
    );
    assert_eq!(
        store.lane_sequence("project", "delivery").unwrap().revision,
        1
    );

    let created = store
        .create_milestone(
            "project",
            &CreateMilestoneInput {
                id: Some("ms-1".into()),
                title: "Round 10 QA".into(),
                scope: "Cut 1".into(),
                target_kind: MilestoneTargetKind::MilestoneQa,
                report_lane_key: Some("qa".into()),
                lanes: vec!["delivery".into()],
            },
            Some("upgrade-create-1"),
            STAMP,
        )
        .unwrap();
    assert_eq!(created.milestone.revision, 1);
    assert_eq!(created.milestone.status, MilestoneStatus::Draft);
    assert_eq!(created.receipt.revision, 1);
    assert!(!created.receipt.replayed);

    let edited = store
        .update_milestone(
            "project",
            "ms-1",
            1,
            &UpdateMilestoneInput {
                title: "Round 10 QA (Updated)".into(),
                scope: "Cut 1 + Cut 2".into(),
                target_kind: MilestoneTargetKind::MilestoneQa,
                report_lane_key: Some("qa".into()),
                reason: Some("Clarify scope".into()),
            },
            Some("upgrade-edit-1"),
            STAMP,
        )
        .unwrap();
    assert_eq!(edited.milestone.revision, 2);

    assert!(matches!(
        store.update_milestone(
            "project",
            "ms-1",
            1,
            &UpdateMilestoneInput {
                title: "Stale".into(),
                scope: String::new(),
                target_kind: MilestoneTargetKind::Checkpoint,
                report_lane_key: None,
                reason: None,
            },
            None,
            STAMP,
        ),
        Err(StoreError::MilestoneConflict { current: 2 })
    ));
    assert_eq!(
        store.milestone("project", "ms-1").unwrap().unwrap().title,
        "Round 10 QA (Updated)"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise milestone membership invariants, partial unique index, and history"
)]
fn milestone_membership_invariants_and_partial_unique_index() {
    use nucleus_store::planning::{
        CreateMilestoneInput, MilestoneMemberEndReason, MilestoneMemberState, MilestoneOutcome,
        MilestoneStatus, MilestoneTargetKind, UpdateMilestoneInput,
    };

    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    for (key, title) in [
        ("qa", "QA"),
        ("open-lane", "Open Lane"),
        ("done-lane", "Done Lane"),
        ("dropped-lane", "Dropped Lane"),
    ] {
        store
            .put_lane(
                "project",
                key,
                0,
                LaneDocument {
                    title: title.into(),
                    aim: "Ship".into(),
                    document: String::new(),
                },
                STAMP,
            )
            .unwrap();
    }
    store
        .set_lane_status(
            "project",
            "done-lane",
            LaneDisposition::Done {
                note: "Completed".into(),
            },
            STAMP,
        )
        .unwrap();
    store
        .set_lane_status(
            "project",
            "dropped-lane",
            LaneDisposition::Dropped {
                note: "Abandoned".into(),
            },
            STAMP,
        )
        .unwrap();

    // checkpoint forbids report_lane_key; milestone_qa requires an existing lane.
    assert!(matches!(
        store.create_milestone(
            "project",
            &CreateMilestoneInput {
                id: Some("bad-checkpoint".into()),
                title: "Bad".into(),
                scope: String::new(),
                target_kind: MilestoneTargetKind::Checkpoint,
                report_lane_key: Some("qa".into()),
                lanes: vec![],
            },
            Some("inv-bad-checkpoint"),
            STAMP,
        ),
        Err(StoreError::PlanningInput)
    ));
    assert!(matches!(
        store.create_milestone(
            "project",
            &CreateMilestoneInput {
                id: Some("bad-qa".into()),
                title: "Bad".into(),
                scope: String::new(),
                target_kind: MilestoneTargetKind::MilestoneQa,
                report_lane_key: None,
                lanes: vec![],
            },
            Some("inv-bad-qa"),
            STAMP,
        ),
        Err(StoreError::PlanningInput)
    ));

    let ms1 = store
        .create_milestone(
            "project",
            &CreateMilestoneInput {
                id: Some("ms-1".into()),
                title: "Release v0.3".into(),
                scope: "Initial".into(),
                target_kind: MilestoneTargetKind::Release,
                report_lane_key: Some("qa".into()),
                lanes: vec![],
            },
            Some("inv-ms-1"),
            STAMP,
        )
        .unwrap()
        .milestone;
    assert_eq!(ms1.revision, 1);

    // Activating an empty milestone fails.
    assert!(matches!(
        store.activate_milestone("project", "ms-1", 1, None, STAMP),
        Err(StoreError::MilestoneRule(_))
    ));

    // Dropped lane cannot join.
    assert!(matches!(
        store.attach_milestone_lane("project", "ms-1", 1, "dropped-lane", None, STAMP),
        Err(StoreError::MilestoneRule(_))
    ));

    // Done lane can join in draft without starting a barrier.
    let ms1 = store
        .attach_milestone_lane("project", "ms-1", 1, "done-lane", None, STAMP)
        .unwrap()
        .milestone;
    assert_eq!(ms1.revision, 2);
    assert_eq!(ms1.status, MilestoneStatus::Draft);
    assert_eq!(ms1.members[0].lane_status.as_deref(), Some("done"));

    let ms1 = store
        .attach_milestone_lane("project", "ms-1", 2, "open-lane", None, STAMP)
        .unwrap()
        .milestone;
    assert_eq!(ms1.revision, 3);

    // Partial unique index refuses another active membership for the same lane.
    let ms2 = store
        .create_milestone(
            "project",
            &CreateMilestoneInput {
                id: Some("ms-2".into()),
                title: "Check-in".into(),
                scope: String::new(),
                target_kind: MilestoneTargetKind::Checkpoint,
                report_lane_key: None,
                lanes: vec![],
            },
            Some("inv-ms-2"),
            STAMP,
        )
        .unwrap()
        .milestone;
    assert_eq!(ms2.revision, 1);
    assert!(matches!(
        store.attach_milestone_lane("project", "ms-2", 1, "open-lane", None, STAMP),
        Err(StoreError::MilestoneMembershipConflict { lane, milestone })
        if lane == "open-lane" && milestone == "ms-1"
    ));

    // Direct SQL insertion also fails against the partial unique index.
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    assert!(
        db.execute(
            "INSERT INTO milestone_lanes
             VALUES ('project', 'ms-2', 'open-lane', 'active', 1, 'planner', 10, NULL, NULL, NULL, NULL)",
            [],
        )
        .is_err()
    );
    drop(db);

    // Removal requires a nonblank reason.
    assert!(matches!(
        store.detach_milestone_lane("project", "ms-1", 3, "open-lane", "   ", None, STAMP),
        Err(StoreError::PlanningInput)
    ));
    let ms1 = store
        .detach_milestone_lane(
            "project",
            "ms-1",
            3,
            "open-lane",
            "Deferred out",
            None,
            STAMP,
        )
        .unwrap()
        .milestone;
    assert_eq!(ms1.revision, 4);
    assert_eq!(ms1.members[1].state, MilestoneMemberState::Ended);
    assert_eq!(
        ms1.members[1].ended_reason,
        Some(MilestoneMemberEndReason::Removed)
    );
    assert_eq!(ms1.members[1].reason.as_deref(), Some("Deferred out"));

    // Now open-lane can reattach to ms-1 in draft, keeping the historical ended row.
    let ms1 = store
        .attach_milestone_lane("project", "ms-1", 4, "open-lane", None, STAMP)
        .unwrap()
        .milestone;
    assert_eq!(ms1.revision, 5);
    assert_eq!(ms1.members.len(), 3);

    // Activate ms-1 -> open; membership edits and edits are refused with current revision.
    let ms1 = store
        .activate_milestone("project", "ms-1", 5, None, STAMP)
        .unwrap()
        .milestone;
    assert_eq!(ms1.revision, 6);
    assert_eq!(ms1.status, MilestoneStatus::Open);
    assert!(matches!(
        store.attach_milestone_lane("project", "ms-1", 6, "qa", None, STAMP),
        Err(StoreError::MilestoneStateConflict { status, current: 6 }) if status == "open"
    ));
    assert!(matches!(
        store.detach_milestone_lane(
            "project",
            "ms-1",
            6,
            "open-lane",
            "Too late",
            None,
            STAMP,
        ),
        Err(StoreError::MilestoneStateConflict { status, current: 6 }) if status == "open"
    ));
    assert!(matches!(
        store.update_milestone(
            "project",
            "ms-1",
            6,
            &UpdateMilestoneInput {
                title: "Blocked".into(),
                scope: String::new(),
                target_kind: MilestoneTargetKind::Checkpoint,
                report_lane_key: None,
                reason: None,
            },
            None,
            STAMP,
        ),
        Err(StoreError::MilestoneStateConflict { status, current: 6 }) if status == "open"
    ));

    // Reopen returns to draft and keeps active memberships.
    let ms1 = store
        .reopen_milestone("project", "ms-1", 6, "Adjust scope", None, STAMP)
        .unwrap()
        .milestone;
    assert_eq!(ms1.revision, 7);
    assert_eq!(ms1.status, MilestoneStatus::Draft);
    assert_eq!(
        ms1.members
            .iter()
            .filter(|m| m.state == MilestoneMemberState::Active)
            .count(),
        2
    );

    // Cancel ends active memberships so lanes can join ms-2.
    let ms1 = store
        .cancel_milestone("project", "ms-1", 7, "Superseded", None, STAMP)
        .unwrap()
        .milestone;
    assert_eq!(ms1.revision, 8);
    assert_eq!(ms1.status, MilestoneStatus::Cancelled);
    assert_eq!(ms1.outcome, Some(MilestoneOutcome::Cancelled));
    assert!(ms1.settled_at.is_some());
    assert!(
        ms1.members
            .iter()
            .all(|m| m.state == MilestoneMemberState::Ended)
    );
    assert!(matches!(
        store.reopen_milestone("project", "ms-1", 8, "Retry", None, STAMP),
        Err(StoreError::MilestoneStateConflict { status, current: 8 }) if status == "cancelled"
    ));

    let ms2 = store
        .attach_milestone_lane("project", "ms-2", 1, "open-lane", None, STAMP)
        .unwrap()
        .milestone;
    assert_eq!(ms2.revision, 2);

    let history = store
        .planning_history("project", RecordKind::Milestone, "ms-1")
        .unwrap();
    assert_eq!(history.len(), 8);
    assert_eq!(history[0].action, "create");
    assert_eq!(history[7].action, "cancel");
    assert_eq!(history[7].snapshot["reason"], "Superseded");
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise create, edit, activate, and cancel receipt replays against stale writes"
)]
fn milestone_write_receipts_replay_after_bumps_and_reject_stale_competing_writes() {
    use nucleus_store::planning::{
        CreateMilestoneInput, MilestoneStatus, MilestoneTargetKind, UpdateMilestoneInput,
    };
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    for key in ["qa", "delivery"] {
        store
            .put_lane(
                "project",
                key,
                0,
                LaneDocument {
                    title: key.into(),
                    aim: "Ship".into(),
                    document: String::new(),
                },
                STAMP,
            )
            .unwrap();
    }

    // 0. Create without requestId fails closed (even when explicit id is set).
    assert!(matches!(
        store.create_milestone(
            "project",
            &CreateMilestoneInput {
                id: None,
                title: "Missing Key".into(),
                scope: String::new(),
                target_kind: MilestoneTargetKind::Checkpoint,
                report_lane_key: None,
                lanes: vec![],
            },
            None,
            STAMP,
        ),
        Err(StoreError::MilestoneInput(_))
    ));
    assert!(matches!(
        store.create_milestone(
            "project",
            &CreateMilestoneInput {
                id: Some("explicit-missing-key".into()),
                title: "Missing Key".into(),
                scope: String::new(),
                target_kind: MilestoneTargetKind::Checkpoint,
                report_lane_key: None,
                lanes: vec![],
            },
            None,
            STAMP,
        ),
        Err(StoreError::MilestoneInput(_))
    ));
    assert!(store.milestones("project").unwrap().is_empty());

    // Distinct identical creates with different requestIds create two separate milestones.
    let identical_checkpoint = CreateMilestoneInput {
        id: None,
        title: "Identical Checkpoint".into(),
        scope: "Same payload".into(),
        target_kind: MilestoneTargetKind::Checkpoint,
        report_lane_key: None,
        lanes: vec![],
    };
    let distinct_a = store
        .create_milestone("project", &identical_checkpoint, Some("req-ident-a"), STAMP)
        .unwrap();
    let distinct_b = store
        .create_milestone("project", &identical_checkpoint, Some("req-ident-b"), STAMP)
        .unwrap();
    assert_ne!(distinct_a.milestone.id, distinct_b.milestone.id);
    assert_eq!(store.milestones("project").unwrap().len(), 2);

    // 1. Auto-generated milestone ID with requestId replays the first milestone rather than
    // creating a second one or hitting a lane membership conflict.
    let create_input = CreateMilestoneInput {
        id: None,
        title: "Round 11".into(),
        scope: "Receipt check".into(),
        target_kind: MilestoneTargetKind::MilestoneQa,
        report_lane_key: Some("qa".into()),
        lanes: vec!["delivery".into()],
    };
    let created = store
        .create_milestone("project", &create_input, Some("req-create-auto"), STAMP)
        .unwrap();
    assert_eq!(created.milestone.revision, 1);
    assert!(!created.receipt.replayed);
    assert_eq!(
        created.receipt.request_id.as_deref(),
        Some("req-create-auto")
    );
    let generated_id = created.milestone.id.clone();

    let created_replay = store
        .create_milestone("project", &create_input, Some("req-create-auto"), STAMP)
        .unwrap();
    assert_eq!(created_replay.milestone, created.milestone);
    assert!(created_replay.receipt.replayed);
    assert_eq!(
        created_replay.receipt.receipt_id,
        created.receipt.receipt_id
    );
    assert_eq!(store.milestones("project").unwrap().len(), 3);

    // Reusing the same requestId with different parameters is rejected cleanly.
    let mismatched_create = CreateMilestoneInput {
        title: "Round 11 Different".into(),
        ..create_input.clone()
    };
    assert!(matches!(
        store.create_milestone(
            "project",
            &mismatched_create,
            Some("req-create-auto"),
            STAMP
        ),
        Err(StoreError::MilestoneRule(_))
    ));

    // 2. Failed write leaves no receipt behind, so fixing the request with the same requestId succeeds.
    assert!(matches!(
        store.attach_milestone_lane(
            "project",
            &generated_id,
            1,
            "missing-lane",
            Some("req-attach-qa"),
            STAMP,
        ),
        Err(StoreError::PlanningInput)
    ));
    let attached = store
        .attach_milestone_lane(
            "project",
            &generated_id,
            1,
            "qa",
            Some("req-attach-qa"),
            STAMP,
        )
        .unwrap();
    assert_eq!(attached.milestone.revision, 2);
    assert!(!attached.receipt.replayed);

    // 3. Edit at rev 2 -> competing edit bumps to rev 4 -> replay of rev 2->3 edit returns its
    // original rev-3 result while a genuinely stale competing write at rev 2 fails with 4.
    let edit_v3 = UpdateMilestoneInput {
        title: "Round 11 V3".into(),
        scope: "Lost response edit".into(),
        target_kind: MilestoneTargetKind::MilestoneQa,
        report_lane_key: Some("qa".into()),
        reason: Some("Original edit".into()),
    };
    let original_edit = store
        .update_milestone(
            "project",
            &generated_id,
            2,
            &edit_v3,
            Some("req-edit-3"),
            STAMP,
        )
        .unwrap();
    assert_eq!(original_edit.milestone.revision, 3);
    assert!(!original_edit.receipt.replayed);

    let competing_edit = store
        .update_milestone(
            "project",
            &generated_id,
            3,
            &UpdateMilestoneInput {
                title: "Round 11 V4".into(),
                scope: "Competing edit".into(),
                target_kind: MilestoneTargetKind::MilestoneQa,
                report_lane_key: Some("qa".into()),
                reason: Some("Competing".into()),
            },
            Some("req-edit-4"),
            STAMP,
        )
        .unwrap();
    assert_eq!(competing_edit.milestone.revision, 4);

    let replayed_edit = store
        .update_milestone(
            "project",
            &generated_id,
            2,
            &edit_v3,
            Some("req-edit-3"),
            STAMP,
        )
        .unwrap();
    assert!(replayed_edit.receipt.replayed);
    assert_eq!(
        replayed_edit.receipt.receipt_id,
        original_edit.receipt.receipt_id
    );
    assert_eq!(replayed_edit.milestone, original_edit.milestone);
    assert_eq!(replayed_edit.milestone.revision, 3);
    assert_eq!(
        store
            .milestone("project", &generated_id)
            .unwrap()
            .unwrap()
            .revision,
        4
    );

    // Genuinely stale competing write with a distinct (or absent) requestId fails with current=4.
    assert!(matches!(
        store.update_milestone(
            "project",
            &generated_id,
            2,
            &edit_v3,
            Some("req-competing-stale"),
            STAMP,
        ),
        Err(StoreError::MilestoneConflict { current: 4 })
    ));
    assert!(matches!(
        store.activate_milestone("project", &generated_id, 2, None, STAMP),
        Err(StoreError::MilestoneConflict { current: 4 })
    ));

    // Replaying earlier activate/cancel receipts remains idempotent even after terminal settlement.
    let activated = store
        .activate_milestone("project", &generated_id, 4, Some("req-activate"), STAMP)
        .unwrap();
    assert_eq!(activated.milestone.status, MilestoneStatus::Open);
    let cancelled = store
        .cancel_milestone(
            "project",
            &generated_id,
            5,
            "Finished",
            Some("req-cancel"),
            STAMP,
        )
        .unwrap();
    assert_eq!(cancelled.milestone.status, MilestoneStatus::Cancelled);

    let activated_replay = store
        .activate_milestone("project", &generated_id, 4, Some("req-activate"), STAMP)
        .unwrap();
    assert!(activated_replay.receipt.replayed);
    assert_eq!(activated_replay.milestone, activated.milestone);

    // Late retry of the lost create response after cancellation still returns the original receipt
    // instead of creating another milestone or failing.
    let late_create_replay = store
        .create_milestone("project", &create_input, Some("req-create-auto"), STAMP)
        .unwrap();
    assert!(late_create_replay.receipt.replayed);
    assert_eq!(
        late_create_replay.receipt.receipt_id,
        created.receipt.receipt_id
    );
    assert_eq!(late_create_replay.milestone, created.milestone);
    assert_eq!(store.milestones("project").unwrap().len(), 3);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise unkeyed revisioned replay (including after cancellation) alongside competing stale rejections"
)]
fn milestone_unkeyed_writes_replay_lost_responses_and_reject_competing_writes() {
    use nucleus_store::planning::{
        CreateMilestoneInput, MilestoneStatus, MilestoneTargetKind, UpdateMilestoneInput,
    };
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    for key in ["qa", "delivery"] {
        store
            .put_lane(
                "project",
                key,
                0,
                LaneDocument {
                    title: key.into(),
                    aim: "Ship".into(),
                    document: String::new(),
                },
                STAMP,
            )
            .unwrap();
    }

    let create_input = CreateMilestoneInput {
        id: None,
        title: "Round 12 Keyed Create".into(),
        scope: "Lost response recovery".into(),
        target_kind: MilestoneTargetKind::MilestoneQa,
        report_lane_key: Some("qa".into()),
        lanes: vec!["delivery".into()],
    };
    let first = store
        .create_milestone("project", &create_input, Some("req-round-12"), STAMP)
        .unwrap();
    assert!(!first.receipt.replayed);
    let milestone_id = first.milestone.id.clone();
    let retry_stamp = WriteAt {
        actor: STAMP.actor,
        at_ms: STAMP.at_ms + 50,
    };

    // Unkeyed edit at rev 1 -> competing operator edit bumps to rev 3 -> unkeyed retry recovers
    // rev-2 result, while competing actor or differing payload at rev 1 fails with current=3.
    let edit_v2 = UpdateMilestoneInput {
        title: "Round 12 V2".into(),
        scope: "Unkeyed edit".into(),
        target_kind: MilestoneTargetKind::MilestoneQa,
        report_lane_key: Some("qa".into()),
        reason: Some("Planner edit".into()),
    };
    let edited = store
        .update_milestone("project", &milestone_id, 1, &edit_v2, None, STAMP)
        .unwrap();
    assert_eq!(edited.milestone.revision, 2);
    assert!(!edited.receipt.replayed);
    assert!(edited.receipt.request_id.is_none());

    let op_stamp = WriteAt {
        actor: "operator",
        at_ms: STAMP.at_ms + 100,
    };
    let competing = store
        .update_milestone(
            "project",
            &milestone_id,
            2,
            &UpdateMilestoneInput {
                title: "Round 12 V3".into(),
                scope: "Competing operator edit".into(),
                target_kind: MilestoneTargetKind::MilestoneQa,
                report_lane_key: Some("qa".into()),
                reason: Some("Operator edit".into()),
            },
            None,
            op_stamp,
        )
        .unwrap();
    assert_eq!(competing.milestone.revision, 3);

    let replayed_edit = store
        .update_milestone("project", &milestone_id, 1, &edit_v2, None, retry_stamp)
        .unwrap();
    assert!(replayed_edit.receipt.replayed);
    assert_eq!(replayed_edit.receipt.receipt_id, edited.receipt.receipt_id);
    assert_eq!(replayed_edit.milestone, edited.milestone);

    // Competing actor retrying same payload at stale rev 1 fails with current=3.
    assert!(matches!(
        store.update_milestone("project", &milestone_id, 1, &edit_v2, None, op_stamp),
        Err(StoreError::MilestoneConflict { current: 3 })
    ));
    // Same actor sending a different edit at stale rev 1 fails with current=3.
    assert!(matches!(
        store.update_milestone(
            "project",
            &milestone_id,
            1,
            &UpdateMilestoneInput {
                title: "Different Stale".into(),
                ..edit_v2.clone()
            },
            None,
            retry_stamp,
        ),
        Err(StoreError::MilestoneConflict { current: 3 })
    ));

    // Cancellation ends the milestone, yet both keyed create and unkeyed revisioned retries still
    // replay their original recorded results across the terminal transition.
    let cancelled = store
        .cancel_milestone("project", &milestone_id, 3, "Superseded", None, STAMP)
        .unwrap();
    assert_eq!(cancelled.milestone.status, MilestoneStatus::Cancelled);

    let cancelled_retry = store
        .cancel_milestone("project", &milestone_id, 3, "Superseded", None, retry_stamp)
        .unwrap();
    assert!(cancelled_retry.receipt.replayed);
    assert_eq!(
        cancelled_retry.receipt.receipt_id,
        cancelled.receipt.receipt_id
    );

    let post_cancel_edit_replay = store
        .update_milestone("project", &milestone_id, 1, &edit_v2, None, retry_stamp)
        .unwrap();
    assert!(post_cancel_edit_replay.receipt.replayed);
    assert_eq!(
        post_cancel_edit_replay.receipt.receipt_id,
        edited.receipt.receipt_id
    );

    let post_cancel_create_replay = store
        .create_milestone("project", &create_input, Some("req-round-12"), retry_stamp)
        .unwrap();
    assert!(post_cancel_create_replay.receipt.replayed);
    assert_eq!(
        post_cancel_create_replay.receipt.receipt_id,
        first.receipt.receipt_id
    );
    assert_eq!(store.milestones("project").unwrap().len(), 1);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise multi-lane barrier start, sequenced completion, attempt retirement, QA verdicts, release/checkpoint close without Inbox decisions, and settlement wakeups"
)]
fn milestone_barrier_lifecycle_retirement_sequenced_completion_and_wakeups() {
    use nucleus_core::{
        Entry, Head, Identity, LaunchInputs, Observation, Observed, Report, ReportDelivery,
        RunState, Task, Workspace,
    };
    use nucleus_store::{
        EventDraft, TaskAdmissionFacts,
        planning::{
            CloseMilestoneInput, CreateMilestoneInput, Horizon, ItemContent, ItemKind,
            MilestoneBarrierPhase, MilestoneBarrierState, MilestoneCloseOutcome, MilestoneOutcome,
            MilestoneRetiredCause, MilestoneStatus, MilestoneTargetKind, MilestoneWaitingState,
            MilestoneWakeupTransition, Plan, PlanLane, SequenceStep,
        },
    };

    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    for key in ["qa", "lane-a", "lane-b", "lane-seq", "next-lane"] {
        store
            .put_lane(
                "project",
                key,
                0,
                LaneDocument {
                    title: key.into(),
                    aim: format!("Aim for {key}"),
                    document: String::new(),
                },
                STAMP,
            )
            .unwrap();
    }
    store
        .set_plan(
            "project",
            Plan {
                version: 0,
                lanes: vec![
                    PlanLane {
                        key: "lane-a".into(),
                        horizon: Horizon::Now,
                        done_when: "Done A".into(),
                        status_note: String::new(),
                    },
                    PlanLane {
                        key: "next-lane".into(),
                        horizon: Horizon::Next,
                        done_when: "Ship next".into(),
                        status_note: "Queued next".into(),
                    },
                ],
            },
            STAMP,
        )
        .unwrap();
    store
        .add_item_with_author_project(
            "project",
            "pc-open".into(),
            ItemKind::Papercut,
            ItemContent {
                title: "Open papercut".into(),
                body: "Needs follow-up".into(),
                lanes: vec!["next-lane".into()],
            },
            None,
            STAMP,
        )
        .unwrap();

    // Sequenced lane starts with a pending step, and lane-a is marked done.
    store
        .set_lane_sequence(
            "project",
            "lane-seq",
            0,
            vec![SequenceStep {
                id: "s1".into(),
                step_type: "checkpoint".into(),
                kind: Some("ui_check".into()),
                title: "UI Check".into(),
                instructions: String::new(),
                status: "pending".into(),
                targets: vec![],
                leads: vec![],
            }],
            "Seed sequence",
            STAMP,
        )
        .unwrap();
    store
        .set_lane_status(
            "project",
            "lane-a",
            LaneDisposition::Done {
                note: "Lane A complete".into(),
            },
            STAMP,
        )
        .unwrap();
    // Setting lane-seq status to done while its sequence has a pending step does NOT count as complete.
    store
        .set_lane_status(
            "project",
            "lane-seq",
            LaneDisposition::Done {
                note: "Premature done".into(),
            },
            STAMP,
        )
        .unwrap();

    let ms = store
        .create_milestone(
            "project",
            &CreateMilestoneInput {
                id: Some("ms-qa".into()),
                title: "Round 13 QA".into(),
                scope: "Cut 2 barrier".into(),
                target_kind: MilestoneTargetKind::MilestoneQa,
                report_lane_key: Some("qa".into()),
                lanes: vec!["lane-a".into(), "lane-b".into(), "lane-seq".into()],
            },
            Some("req-ms-qa"),
            STAMP,
        )
        .unwrap()
        .milestone;
    assert_eq!(ms.revision, 1);

    let activated = store
        .activate_milestone("project", "ms-qa", 1, None, STAMP)
        .unwrap()
        .milestone;
    assert_eq!(activated.status, MilestoneStatus::Open);
    assert_eq!(
        activated.waiting_state,
        Some(MilestoneWaitingState::OpenMembers)
    );
    assert!(activated.current_barrier.is_none());

    // Complete lane-b; lane-seq still has pending step s1, so barrier stays open.
    store
        .set_lane_status(
            "project",
            "lane-b",
            LaneDisposition::Done {
                note: "Lane B complete".into(),
            },
            STAMP,
        )
        .unwrap();
    assert_eq!(
        store.milestone("project", "ms-qa").unwrap().unwrap().status,
        MilestoneStatus::Open
    );

    // Mark sequence step done -> reconciliation starts the barrier!
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.execute(
        "UPDATE lane_steps SET status = 'done' WHERE project_id = 'project' AND lane_key = 'lane-seq'",
        [],
    )
    .unwrap();
    drop(db);
    assert!(store.reconcile_milestones_store(100, |_| true).unwrap());

    let ms = store.milestone("project", "ms-qa").unwrap().unwrap();
    assert_eq!(ms.status, MilestoneStatus::Qa);
    assert_eq!(ms.waiting_state, Some(MilestoneWaitingState::QaAdmission));
    let barrier = ms.current_barrier.as_ref().unwrap();
    assert_eq!(barrier.attempt, 1);
    assert_eq!(barrier.state, MilestoneBarrierState::Running);
    assert_eq!(barrier.phase, MilestoneBarrierPhase::Qa);
    assert_eq!(ms.pending_wakeups.len(), 1);
    let wake1_id = ms.pending_wakeups[0].id.clone();
    assert_eq!(
        ms.pending_wakeups[0].transition,
        MilestoneWakeupTransition::MilestoneBarrierReady
    );
    assert!(store.milestone_wakeup_owed(&wake1_id, 110).unwrap());

    // Reopening lane-a during QA retires attempt 1, settles wake1, returns to open, and emits retired wakeup.
    store
        .set_lane_status("project", "lane-a", LaneDisposition::Open, STAMP)
        .unwrap();
    assert!(!store.milestone_wakeup_owed(&wake1_id, 120).unwrap());
    let ms = store.milestone("project", "ms-qa").unwrap().unwrap();
    assert_eq!(ms.status, MilestoneStatus::Open);
    assert_eq!(ms.barriers[0].state, MilestoneBarrierState::Retired);
    assert_eq!(
        ms.barriers[0].retired_cause,
        Some(MilestoneRetiredCause::MemberReopened)
    );
    assert!(
        ms.pending_wakeups
            .iter()
            .any(|w| w.transition == MilestoneWakeupTransition::MilestoneAttemptRetired)
    );

    // Completing lane-a again starts attempt 2!
    store
        .set_lane_status(
            "project",
            "lane-a",
            LaneDisposition::Done {
                note: "Lane A redone".into(),
            },
            STAMP,
        )
        .unwrap();
    let ms = store.milestone("project", "ms-qa").unwrap().unwrap();
    assert_eq!(ms.status, MilestoneStatus::Qa);
    assert_eq!(ms.current_barrier.as_ref().unwrap().attempt, 2);

    // Admit QA task for attempt 2 at PIN, then test pin_mismatch failure path!
    let pin = "0123456789abcdef0123456789abcdef01234567";
    let wrong_pin = "fedcba9876543210fedcba9876543210fedcba98";
    let pin_head: Head = pin.parse().unwrap();
    let mut qa_task = Task::new_report_only(
        Identity {
            id: "qa-task-2".into(),
            reference: "milestone:project:ms-qa:2".into(),
            repository: "example/repo".into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: Some("planner".into()),
        },
        "---\nqueue:\n  complexity: medium\n  lanes: [qa]\n  reportOnly: true\n  reportLane: qa\n---\nQA".into(),
        "project".into(),
        Some(("qa".into(), pin_head.clone())),
    );
    let mut obs = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(nucleus_core::Forge::Absent),
        workspace: Observed::Known(Workspace::Clean(pin_head.clone())),
    };
    qa_task.reconcile(&obs);
    assert!(
        store
            .admit_milestone_qa_task(
                "project",
                "ms-qa",
                2,
                pin,
                &qa_task,
                &EventDraft {
                    at: 200,
                    kind: "admitted".into(),
                    detail: "Nucleus".into(),
                },
                TaskAdmissionFacts::default(),
                200,
            )
            .unwrap()
            .is_some()
    );

    // Write lane doc with mismatched pinSha and accept report -> qa_failed with pin_mismatch.
    let bad_doc = format!(
        "```yaml\npinSha: {wrong_pin}\nverdict: pass\nslices:\n  - selector: engine:fmt\n    runKey: qa-bad\n    exitCode: 0\n    failing: false\n```\n"
    );
    let lane = store
        .put_lane(
            "project",
            "qa",
            1,
            LaneDocument {
                title: "qa".into(),
                aim: "Aim for qa".into(),
                document: bad_doc,
            },
            STAMP,
        )
        .unwrap();
    let artifact = lane.artifact();
    let row = store.row("qa-task-2").unwrap().unwrap();
    let cred = qa_task
        .reserve_grouped_launch(
            &obs,
            LaunchInputs {
                scratch: None,
                thread: "worker".into(),
                started_at: 210,
                input: "run".into(),
            },
            &[7; 32],
            None,
            "grp".into(),
        )
        .unwrap();
    let inst = qa_task.run().unwrap().launch().instance.clone();
    qa_task.record_send(&inst, 211).unwrap();
    qa_task
        .record_report(
            &inst,
            cred.as_bytes(),
            Report::ReportReady(ReportDelivery {
                artifact: Some(artifact.clone()),
                headline: None,
                summary: "Done".into(),
                head: Some(pin_head.clone()),
            }),
        )
        .unwrap();
    obs.host = Observed::Known(nucleus_core::Host::Current {
        instance: inst,
        state: RunState::Ended,
    });
    qa_task.reconcile(&obs);
    store
        .save_accounted(
            &row,
            &qa_task,
            &EventDraft {
                at: 212,
                kind: "reported".into(),
                detail: String::new(),
            },
            None,
            nucleus_store::AllowanceObservation {
                elapsed_ms: 0,
                charging: false,
                extension: None,
            },
            true,
        )
        .unwrap();
    assert!(store.reconcile_milestones_store(215, |_| true).unwrap());
    let ms = store.milestone("project", "ms-qa").unwrap().unwrap();
    assert_eq!(ms.waiting_state, Some(MilestoneWaitingState::QaReportReady));
    assert!(
        ms.pending_wakeups
            .iter()
            .any(|w| w.transition == MilestoneWakeupTransition::MilestoneQaReported)
    );

    let row = store.row("qa-task-2").unwrap().unwrap();
    qa_task
        .command(
            nucleus_core::Command::Complete {
                version: row.version,
                artifact: artifact.clone(),
                reason: "Accept mismatch QA".into(),
            },
            &Authority::Planner {
                actor: "planner".into(),
            },
            &obs,
        )
        .unwrap();
    store
        .save_accounted(
            &row,
            &qa_task,
            &EventDraft {
                at: 220,
                kind: "completed".into(),
                detail: String::new(),
            },
            None,
            nucleus_store::AllowanceObservation {
                elapsed_ms: 0,
                charging: false,
                extension: None,
            },
            true,
        )
        .unwrap();
    assert!(store.reconcile_milestones_store(225, |_| true).unwrap());
    let ms = store.milestone("project", "ms-qa").unwrap().unwrap();
    assert_eq!(ms.status, MilestoneStatus::QaFailed);
    assert_eq!(ms.waiting_state, Some(MilestoneWaitingState::QaFailed));
    assert_eq!(
        ms.current_barrier.as_ref().unwrap().cause.as_deref(),
        Some("pin_mismatch")
    );
    let failed_wake = ms
        .pending_wakeups
        .iter()
        .find(|w| w.transition == MilestoneWakeupTransition::MilestoneQaFailed)
        .unwrap();
    assert_eq!(failed_wake.payload["cause"], "pin_mismatch");
    assert_eq!(failed_wake.payload["nextAction"], "reopen");

    // Reopen -> edit to release -> re-activate -> admit attempt 3 -> passing QA enters check_in with ZERO Inbox decisions!
    let rev = ms.revision;
    store
        .reopen_milestone("project", "ms-qa", rev, "Switch to release", None, STAMP)
        .unwrap();
    store
        .update_milestone(
            "project",
            "ms-qa",
            rev + 1,
            &nucleus_store::planning::UpdateMilestoneInput {
                title: "Round 13 Release".into(),
                scope: "Cut 2 release".into(),
                target_kind: MilestoneTargetKind::Release,
                report_lane_key: Some("qa".into()),
                reason: Some("Promote to release".into()),
            },
            None,
            STAMP,
        )
        .unwrap();
    let act3 = store
        .activate_milestone("project", "ms-qa", rev + 2, None, STAMP)
        .unwrap()
        .milestone;
    assert_eq!(act3.status, MilestoneStatus::Qa);
    assert_eq!(act3.current_barrier.as_ref().unwrap().attempt, 3);

    let mut qa_task3 = Task::new_report_only(
        Identity {
            id: "qa-task-3".into(),
            reference: "milestone:project:ms-qa:3".into(),
            repository: "example/repo".into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: Some("planner".into()),
        },
        "---\nqueue:\n  complexity: medium\n  lanes: [qa]\n  reportOnly: true\n  reportLane: qa\n---\nQA".into(),
        "project".into(),
        Some(("qa".into(), pin_head.clone())),
    );
    let mut obs3 = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(nucleus_core::Forge::Absent),
        workspace: Observed::Known(Workspace::Clean(pin_head.clone())),
    };
    qa_task3.reconcile(&obs3);
    assert!(
        store
            .admit_milestone_qa_task(
                "project",
                "ms-qa",
                3,
                pin,
                &qa_task3,
                &EventDraft {
                    at: 300,
                    kind: "admitted".into(),
                    detail: "Nucleus".into(),
                },
                TaskAdmissionFacts::default(),
                300,
            )
            .unwrap()
            .is_some()
    );
    let good_doc = format!(
        "```yaml\npinSha: {pin}\nverdict: pass\nslices:\n  - selector: engine:fmt\n    runKey: qa-good\n    exitCode: 0\n    counts: \"1 passed\"\n    log: effigy run logs qa-good\n    failing: false\nfaults: []\n```\n"
    );
    let lane = store
        .put_lane(
            "project",
            "qa",
            lane.version,
            LaneDocument {
                title: "qa".into(),
                aim: "Aim for qa".into(),
                document: good_doc,
            },
            STAMP,
        )
        .unwrap();
    let row3 = store.row("qa-task-3").unwrap().unwrap();
    let cred3 = qa_task3
        .reserve_grouped_launch(
            &obs3,
            LaunchInputs {
                scratch: None,
                thread: "worker".into(),
                started_at: 310,
                input: "run".into(),
            },
            &[8; 32],
            None,
            "grp".into(),
        )
        .unwrap();
    let inst3 = qa_task3.run().unwrap().launch().instance.clone();
    qa_task3.record_send(&inst3, 311).unwrap();
    qa_task3
        .record_report(
            &inst3,
            cred3.as_bytes(),
            Report::ReportReady(ReportDelivery {
                artifact: Some(lane.artifact()),
                headline: None,
                summary: "All green".into(),
                head: Some(pin_head),
            }),
        )
        .unwrap();
    obs3.host = Observed::Known(nucleus_core::Host::Current {
        instance: inst3,
        state: RunState::Ended,
    });
    qa_task3.reconcile(&obs3);
    qa_task3
        .command(
            nucleus_core::Command::Complete {
                version: row3.version,
                artifact: lane.artifact(),
                reason: "Accept green QA".into(),
            },
            &Authority::Planner {
                actor: "planner".into(),
            },
            &obs3,
        )
        .unwrap();
    store
        .save_accounted(
            &row3,
            &qa_task3,
            &EventDraft {
                at: 320,
                kind: "completed".into(),
                detail: String::new(),
            },
            None,
            nucleus_store::AllowanceObservation {
                elapsed_ms: 0,
                charging: false,
                extension: None,
            },
            true,
        )
        .unwrap();
    assert!(store.reconcile_milestones_store(325, |_| true).unwrap());
    // Restart idempotency: second reconcile does nothing.
    assert!(!store.reconcile_milestones_store(326, |_| true).unwrap());
    assert!(store.decisions("project", true).unwrap().is_empty());

    let ms = store.milestone("project", "ms-qa").unwrap().unwrap();
    assert_eq!(ms.status, MilestoneStatus::CheckIn);
    assert_eq!(
        ms.waiting_state,
        Some(MilestoneWaitingState::OperatorConversation)
    );
    assert_eq!(
        ms.current_barrier.as_ref().unwrap().verdict,
        Some(nucleus_core::MilestoneQaVerdict::Pass)
    );
    let rr_wake = ms
        .pending_wakeups
        .iter()
        .find(|w| w.transition == MilestoneWakeupTransition::MilestoneCheckinRaised)
        .unwrap();
    assert_eq!(rr_wake.payload["pinSha"], pin);
    assert_eq!(rr_wake.payload["openPapercuts"][0]["id"], "pc-open");
    assert_eq!(rr_wake.payload["nextLanes"][0]["key"], "next-lane");

    // Omitting `outcome` on a `release` close refuses rather than granting approval.
    assert!(matches!(
        store.close_milestone(
            "project",
            "ms-qa",
            ms.revision,
            &CloseMilestoneInput {
                outcome: None,
                reason: "Hold release pending check".into(),
                relayed: None,
            },
            None,
            STAMP,
        ),
        Err(StoreError::PlanningInput)
    ));
    assert_eq!(
        store.milestone("project", "ms-qa").unwrap().unwrap().status,
        MilestoneStatus::CheckIn
    );

    // Close release milestone after operator approval -> settled + milestone_settled wakeup.
    let closed = store
        .close_milestone(
            "project",
            "ms-qa",
            ms.revision,
            &CloseMilestoneInput {
                outcome: Some(MilestoneCloseOutcome::ReleaseApproved),
                reason: "Operator confirmed release in planner thread".into(),
                relayed: Some("Ship it at that SHA".into()),
            },
            Some("req-close-release"),
            STAMP,
        )
        .unwrap();
    assert_eq!(closed.milestone.status, MilestoneStatus::Settled);
    assert_eq!(
        closed.milestone.outcome,
        Some(MilestoneOutcome::ReleaseApproved)
    );
    let settled_wake = closed
        .milestone
        .pending_wakeups
        .iter()
        .find(|w| w.transition == MilestoneWakeupTransition::MilestoneSettled)
        .unwrap();
    assert_eq!(settled_wake.payload["outcome"], "release_approved");
    assert_eq!(settled_wake.payload["openPapercuts"][0]["id"], "pc-open");
    assert_eq!(settled_wake.payload["nextLanes"][0]["key"], "next-lane");

    // Stale close on settled milestone fails with stale_attempt.
    assert!(matches!(
        store.close_milestone(
            "project",
            "ms-qa",
            closed.milestone.revision,
            &CloseMilestoneInput {
                outcome: Some(MilestoneCloseOutcome::Held),
                reason: "Too late".into(),
                relayed: None,
            },
            None,
            STAMP,
        ),
        Err(StoreError::MilestoneStaleAttempt { .. })
    ));

    // Acknowledge wakeup.
    store
        .acknowledge_milestone_wakeup("project", &settled_wake.id, STAMP)
        .unwrap();
    assert!(
        store
            .pending_milestone_wakeups("project")
            .unwrap()
            .is_empty()
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "simulate a schema 23 database and verify upgrade to v24 barrier and close receipts"
)]
fn schema_23_upgrades_to_24_preserving_milestones_and_enabling_barriers() {
    use nucleus_store::planning::{
        CloseMilestoneInput, CreateMilestoneInput, MilestoneCloseOutcome, MilestoneOutcome,
        MilestoneStatus, MilestoneTargetKind,
    };

    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    {
        let mut store = Store::open(&storage).unwrap();
        store
            .put_lane(
                "project",
                "delivery",
                0,
                LaneDocument {
                    title: "Delivery".into(),
                    aim: "Ship".into(),
                    document: String::new(),
                },
                STAMP,
            )
            .unwrap();
        let created = store
            .create_milestone(
                "project",
                &CreateMilestoneInput {
                    id: Some("ms-v23".into()),
                    title: "Pre-upgrade Checkpoint".into(),
                    scope: "Check v23 upgrade".into(),
                    target_kind: MilestoneTargetKind::Checkpoint,
                    report_lane_key: None,
                    lanes: vec!["delivery".into()],
                },
                Some("v23-create"),
                STAMP,
            )
            .unwrap();
        store
            .activate_milestone(
                "project",
                "ms-v23",
                created.milestone.revision,
                Some("v23-activate"),
                STAMP,
            )
            .unwrap();
    }

    // Downgrade schema shape back to v23: drop v24 barrier/wakeup tables and restore v23 write receipts CHECK.
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.execute_batch(
        "DROP TABLE milestone_wakeups;
         DROP TABLE milestone_barriers;
         CREATE TABLE milestone_write_receipts_v23 (
           project_id TEXT NOT NULL,
           receipt_id TEXT NOT NULL CHECK(length(trim(receipt_id)) > 0),
           request_id TEXT CHECK(request_id IS NULL OR length(trim(request_id)) > 0),
           recovery_key TEXT CHECK(recovery_key IS NULL OR length(trim(recovery_key)) > 0),
           operation TEXT NOT NULL CHECK(operation IN ('create', 'edit', 'lane_add', 'lane_remove', 'activate', 'reopen', 'cancel')),
           milestone_id TEXT NOT NULL,
           expected_revision INTEGER CHECK(expected_revision IS NULL OR expected_revision > 0),
           resulting_revision INTEGER NOT NULL CHECK(resulting_revision > 0),
           request_digest TEXT NOT NULL,
           actor TEXT NOT NULL,
           recorded_at INTEGER NOT NULL,
           response_json TEXT NOT NULL CHECK(json_valid(response_json)),
           PRIMARY KEY (project_id, receipt_id),
           FOREIGN KEY (project_id, milestone_id) REFERENCES milestones(project_id, id)
         ) STRICT;
         INSERT INTO milestone_write_receipts_v23
           SELECT project_id, receipt_id, request_id, recovery_key, operation, milestone_id,
                  expected_revision, resulting_revision, request_digest, actor, recorded_at, response_json
           FROM milestone_write_receipts;
         DROP TABLE milestone_write_receipts;
         ALTER TABLE milestone_write_receipts_v23 RENAME TO milestone_write_receipts;
         CREATE UNIQUE INDEX milestone_write_receipts_request
           ON milestone_write_receipts (project_id, request_id)
           WHERE request_id IS NOT NULL;
         CREATE INDEX milestone_write_receipts_recovery
           ON milestone_write_receipts (project_id, recovery_key)
           WHERE recovery_key IS NOT NULL;
         PRAGMA user_version = 23;",
    )
    .unwrap();
    drop(db);

    let mut upgraded = Store::open(&storage).unwrap();
    let ms = upgraded.milestone("project", "ms-v23").unwrap().unwrap();
    assert_eq!(ms.status, MilestoneStatus::Open);

    upgraded
        .set_lane_status(
            "project",
            "delivery",
            LaneDisposition::Done {
                note: "Done after upgrade".into(),
            },
            STAMP,
        )
        .unwrap();
    let check_in = upgraded.milestone("project", "ms-v23").unwrap().unwrap();
    assert_eq!(check_in.status, MilestoneStatus::CheckIn);

    let closed = upgraded
        .close_milestone(
            "project",
            "ms-v23",
            check_in.revision,
            &CloseMilestoneInput {
                outcome: Some(MilestoneCloseOutcome::Checked),
                reason: "Confirmed after v24 upgrade".into(),
                relayed: Some("Continue".into()),
            },
            Some("v24-close"),
            STAMP,
        )
        .unwrap();
    assert_eq!(closed.milestone.status, MilestoneStatus::Settled);
    assert_eq!(closed.milestone.outcome, Some(MilestoneOutcome::Checked));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises milestone_qa pass settlement, ended memberships, wakeup payload, and cross-project isolation"
)]
fn milestone_qa_pass_settlement_and_cross_project_isolation() {
    use nucleus_core::{
        Entry, Head, Identity, LaunchInputs, MilestoneQaVerdict, Observation, Observed, Report,
        ReportDelivery, RunState, Task, Workspace,
    };
    use nucleus_store::{
        EventDraft, TaskAdmissionFacts,
        planning::{
            CreateMilestoneInput, Horizon, ItemContent, ItemKind, MilestoneBarrierState,
            MilestoneMemberEndReason, MilestoneMemberState, MilestoneOutcome, MilestoneStatus,
            MilestoneTargetKind, MilestoneWakeupTransition, Plan, PlanLane,
        },
    };

    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    for (proj, lanes) in [
        (
            "project",
            ["qa", "work-a", "work-b", "next-proj"].as_slice(),
        ),
        ("other-project", ["qa", "other-work"].as_slice()),
    ] {
        for key in lanes {
            store
                .put_lane(
                    proj,
                    key,
                    0,
                    LaneDocument {
                        title: (*key).into(),
                        aim: "Ship".into(),
                        document: String::new(),
                    },
                    STAMP,
                )
                .unwrap();
        }
    }
    store
        .set_plan(
            "project",
            Plan {
                version: 0,
                lanes: vec![
                    PlanLane {
                        key: "work-a".into(),
                        horizon: Horizon::Now,
                        done_when: "Done".into(),
                        status_note: String::new(),
                    },
                    PlanLane {
                        key: "next-proj".into(),
                        horizon: Horizon::Next,
                        done_when: "Queued".into(),
                        status_note: "Up next".into(),
                    },
                ],
            },
            STAMP,
        )
        .unwrap();
    store
        .add_item_with_author_project(
            "project",
            "pc-1".into(),
            ItemKind::Papercut,
            ItemContent {
                title: "Post-QA papercut".into(),
                body: "Handle later".into(),
                lanes: vec!["next-proj".into()],
            },
            None,
            STAMP,
        )
        .unwrap();

    for (proj, members) in [
        ("project", vec!["work-a".into(), "work-b".into()]),
        ("other-project", vec!["other-work".into()]),
    ] {
        let created = store
            .create_milestone(
                proj,
                &CreateMilestoneInput {
                    id: Some("round-10".into()),
                    title: format!("QA {proj}"),
                    scope: "Verify pass settlement".into(),
                    target_kind: MilestoneTargetKind::MilestoneQa,
                    report_lane_key: Some("qa".into()),
                    lanes: members,
                },
                Some(&format!("req-create-{proj}-round-10")),
                STAMP,
            )
            .unwrap();
        store
            .activate_milestone(proj, "round-10", created.milestone.revision, None, STAMP)
            .unwrap();
    }
    for (proj, key) in [
        ("project", "work-a"),
        ("project", "work-b"),
        ("other-project", "other-work"),
    ] {
        store
            .set_lane_status(
                proj,
                key,
                LaneDisposition::Done {
                    note: "Complete".into(),
                },
                STAMP,
            )
            .unwrap();
    }

    let pin = "11111111111111111111111111111111111111ab";
    let pin_head: Head = pin.parse().unwrap();
    let mut qa_task = Task::new_report_only(
        Identity {
            id: "qa-proj-1".into(),
            reference: "milestone:project:round-10:1".into(),
            repository: "example/repo".into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: Some("planner".into()),
        },
        "---\nqueue:\n  complexity: medium\n  lanes: [qa]\n  reportOnly: true\n  reportLane: qa\n---\nQA".into(),
        "project".into(),
        Some(("qa".into(), pin_head.clone())),
    );
    let mut obs = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(nucleus_core::Forge::Absent),
        workspace: Observed::Known(Workspace::Clean(pin_head.clone())),
    };
    qa_task.reconcile(&obs);
    assert!(
        store
            .admit_milestone_qa_task(
                "project",
                "round-10",
                1,
                pin,
                &qa_task,
                &EventDraft {
                    at: 100,
                    kind: "admitted".into(),
                    detail: "Nucleus".into(),
                },
                TaskAdmissionFacts::default(),
                100,
            )
            .unwrap()
            .is_some()
    );
    // Same milestone ID in another project keeps its own project-scoped key without colliding.
    assert!(
        store
            .existing_milestone_qa_task("other-project", "milestone:other-project:round-10:1")
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .existing_milestone_qa_task("other-project", "milestone:project:round-10:1")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .existing_milestone_qa_task("project", "milestone:project:round-10:1")
            .unwrap()
            .as_deref(),
        Some("qa-proj-1")
    );
    let mut other_task = Task::new_report_only(
        Identity {
            id: "qa-other-1".into(),
            reference: "milestone:other-project:round-10:1".into(),
            repository: "example/repo".into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        "---\nqueue:\n  complexity: medium\n  lanes: [qa]\n  reportOnly: true\n  reportLane: qa\n---\nQA".into(),
        "other-project".into(),
        Some(("qa".into(), pin_head.clone())),
    );
    other_task.reconcile(&obs);
    assert!(
        store
            .admit_milestone_qa_task(
                "other-project",
                "round-10",
                1,
                pin,
                &other_task,
                &EventDraft {
                    at: 105,
                    kind: "admitted".into(),
                    detail: "Nucleus".into(),
                },
                TaskAdmissionFacts::default(),
                105,
            )
            .unwrap()
            .is_some()
    );

    let pass_doc = format!(
        "```yaml\npinSha: {pin}\nverdict: pass\nslices:\n  - selector: engine:nextest\n    runKey: pass-1\n    exitCode: 0\n    counts: \"5 passed\"\n    log: effigy run logs pass-1\n    failing: false\nfaults: []\n```\n"
    );
    let qa_lane = store
        .put_lane(
            "project",
            "qa",
            1,
            LaneDocument {
                title: "QA".into(),
                aim: "Ship".into(),
                document: pass_doc,
            },
            STAMP,
        )
        .unwrap();
    let row = store.row("qa-proj-1").unwrap().unwrap();
    let cred = qa_task
        .reserve_grouped_launch(
            &obs,
            LaunchInputs {
                scratch: None,
                thread: "qa-worker".into(),
                started_at: 110,
                input: "qa".into(),
            },
            &[9; 32],
            None,
            "grp".into(),
        )
        .unwrap();
    let inst = qa_task.run().unwrap().launch().instance.clone();
    qa_task.record_send(&inst, 111).unwrap();
    qa_task
        .record_report(
            &inst,
            cred.as_bytes(),
            Report::ReportReady(ReportDelivery {
                artifact: Some(qa_lane.artifact()),
                headline: None,
                summary: "Green".into(),
                head: Some(pin_head),
            }),
        )
        .unwrap();
    obs.host = Observed::Known(nucleus_core::Host::Current {
        instance: inst,
        state: RunState::Ended,
    });
    qa_task.reconcile(&obs);
    qa_task
        .command(
            nucleus_core::Command::Complete {
                version: row.version,
                artifact: qa_lane.artifact(),
                reason: "Accept green milestone QA".into(),
            },
            &Authority::Planner {
                actor: "planner".into(),
            },
            &obs,
        )
        .unwrap();
    store
        .save_accounted(
            &row,
            &qa_task,
            &EventDraft {
                at: 120,
                kind: "completed".into(),
                detail: String::new(),
            },
            None,
            nucleus_store::AllowanceObservation {
                elapsed_ms: 0,
                charging: false,
                extension: None,
            },
            true,
        )
        .unwrap();

    assert!(store.reconcile_milestones_store(125, |_| true).unwrap());
    let settled = store.milestone("project", "round-10").unwrap().unwrap();
    assert_eq!(settled.status, MilestoneStatus::Settled);
    assert_eq!(settled.outcome, Some(MilestoneOutcome::Passed));
    assert!(settled.members.iter().all(|m| {
        m.state == MilestoneMemberState::Ended
            && m.ended_reason == Some(MilestoneMemberEndReason::Settled)
            && m.reason.as_deref() == Some("Milestone QA passed")
    }));
    let barrier = settled.current_barrier.as_ref().unwrap();
    assert_eq!(barrier.state, MilestoneBarrierState::Closed);
    assert_eq!(barrier.verdict, Some(MilestoneQaVerdict::Pass));
    assert_eq!(settled.pending_wakeups.len(), 1);
    let wake = &settled.pending_wakeups[0];
    assert_eq!(wake.transition, MilestoneWakeupTransition::MilestoneSettled);
    assert_eq!(wake.payload["outcome"], "passed");
    assert_eq!(wake.payload["qa"]["pinSha"], pin);
    assert_eq!(wake.payload["qa"]["verdict"], "pass");
    assert_eq!(wake.payload["openPapercuts"][0]["id"], "pc-1");
    assert_eq!(wake.payload["nextLanes"][0]["key"], "next-proj");
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers member_dropped retirement, late verdict ignored after retirement, qa_cancelled, and cancel wakeup"
)]
fn milestone_dropped_retirement_late_verdict_qa_cancelled_and_cancel_wakeup() {
    use nucleus_core::{
        Command, Entry, Head, Identity, LaunchInputs, MilestoneQaVerdict, Observation, Observed,
        Report, ReportDelivery, RunState, Task, Workspace,
    };
    use nucleus_store::{
        EventDraft, TaskAdmissionFacts,
        planning::{
            CreateMilestoneInput, MilestoneBarrierState, MilestoneMemberEndReason,
            MilestoneMemberState, MilestoneOutcome, MilestoneRetiredCause, MilestoneStatus,
            MilestoneTargetKind, MilestoneWaitingState, MilestoneWakeupTransition,
        },
    };

    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    for key in ["qa", "r1", "r2"] {
        store
            .put_lane(
                "project",
                key,
                0,
                LaneDocument {
                    title: key.into(),
                    aim: "Ship".into(),
                    document: String::new(),
                },
                STAMP,
            )
            .unwrap();
    }
    let created = store
        .create_milestone(
            "project",
            &CreateMilestoneInput {
                id: Some("ms-edge".into()),
                title: "Edge Transitions".into(),
                scope: "Verify retirement, late verdict, cancel".into(),
                target_kind: MilestoneTargetKind::MilestoneQa,
                report_lane_key: Some("qa".into()),
                lanes: vec!["r1".into(), "r2".into()],
            },
            Some("req-create-ms-edge"),
            STAMP,
        )
        .unwrap();
    store
        .activate_milestone(
            "project",
            "ms-edge",
            created.milestone.revision,
            None,
            STAMP,
        )
        .unwrap();
    for key in ["r1", "r2"] {
        store
            .set_lane_status(
                "project",
                key,
                LaneDisposition::Done {
                    note: "Done".into(),
                },
                STAMP,
            )
            .unwrap();
    }

    let pin = "22222222222222222222222222222222222222ab";
    let pin_head: Head = pin.parse().unwrap();
    let mut qa1 = Task::new_report_only(
        Identity {
            id: "qa-edge-1".into(),
            reference: "milestone:project:ms-edge:1".into(),
            repository: "example/repo".into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        "---\nqueue:\n  complexity: medium\n  lanes: [qa]\n  reportOnly: true\n  reportLane: qa\n---\nQA".into(),
        "project".into(),
        Some(("qa".into(), pin_head.clone())),
    );
    let mut obs1 = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(nucleus_core::Forge::Absent),
        workspace: Observed::Known(Workspace::Clean(pin_head.clone())),
    };
    qa1.reconcile(&obs1);
    store
        .admit_milestone_qa_task(
            "project",
            "ms-edge",
            1,
            pin,
            &qa1,
            &EventDraft {
                at: 100,
                kind: "admitted".into(),
                detail: "Nucleus".into(),
            },
            TaskAdmissionFacts::default(),
            100,
        )
        .unwrap();

    // Dropping a done member retires attempt 1 with `member_dropped` and returns to `open`.
    store
        .set_lane_status(
            "project",
            "r2",
            LaneDisposition::Dropped {
                note: "Cut from milestone".into(),
            },
            STAMP,
        )
        .unwrap();
    let after_drop = store.milestone("project", "ms-edge").unwrap().unwrap();
    assert_eq!(after_drop.status, MilestoneStatus::Open);
    assert_eq!(
        after_drop.waiting_state,
        Some(MilestoneWaitingState::OpenMembers)
    );
    assert_eq!(after_drop.barriers[0].state, MilestoneBarrierState::Retired);
    assert_eq!(
        after_drop.barriers[0].retired_cause,
        Some(MilestoneRetiredCause::MemberDropped)
    );
    assert!(after_drop.pending_wakeups.iter().any(|w| {
        w.transition == MilestoneWakeupTransition::MilestoneAttemptRetired
            && w.payload["retiredCause"] == "member_dropped"
    }));

    // Completing the retired attempt's QA task after retirement does not touch the milestone.
    let pass_doc = format!(
        "```yaml\npinSha: {pin}\nverdict: pass\nslices:\n  - selector: engine:nextest\n    runKey: late-1\n    exitCode: 0\n    counts: \"1 passed\"\n    log: log\n    failing: false\nfaults: []\n```\n"
    );
    let qa_lane = store
        .put_lane(
            "project",
            "qa",
            1,
            LaneDocument {
                title: "QA".into(),
                aim: "Ship".into(),
                document: pass_doc,
            },
            STAMP,
        )
        .unwrap();
    let row1 = store.row("qa-edge-1").unwrap().unwrap();
    let cred1 = qa1
        .reserve_grouped_launch(
            &obs1,
            LaunchInputs {
                scratch: None,
                thread: "qa-worker".into(),
                started_at: 110,
                input: "qa".into(),
            },
            &[8; 32],
            None,
            "grp".into(),
        )
        .unwrap();
    let inst1 = qa1.run().unwrap().launch().instance.clone();
    qa1.record_send(&inst1, 111).unwrap();
    qa1.record_report(
        &inst1,
        cred1.as_bytes(),
        Report::ReportReady(ReportDelivery {
            artifact: Some(qa_lane.artifact()),
            headline: None,
            summary: "Late green".into(),
            head: Some(pin_head.clone()),
        }),
    )
    .unwrap();
    obs1.host = Observed::Known(nucleus_core::Host::Current {
        instance: inst1,
        state: RunState::Ended,
    });
    qa1.reconcile(&obs1);
    qa1.command(
        Command::Complete {
            version: row1.version,
            artifact: qa_lane.artifact(),
            reason: "Late verdict".into(),
        },
        &Authority::Planner {
            actor: "planner".into(),
        },
        &obs1,
    )
    .unwrap();
    store
        .save_accounted(
            &row1,
            &qa1,
            &EventDraft {
                at: 120,
                kind: "completed".into(),
                detail: String::new(),
            },
            None,
            nucleus_store::AllowanceObservation {
                elapsed_ms: 0,
                charging: false,
                extension: None,
            },
            true,
        )
        .unwrap();
    assert!(!store.reconcile_milestones_store(125, |_| true).unwrap());
    let still_open = store.milestone("project", "ms-edge").unwrap().unwrap();
    assert_eq!(still_open.status, MilestoneStatus::Open);
    assert!(still_open.barriers[0].verdict.is_none());

    // Bring r2 back through Open -> Done -> starts attempt 2, then cancel its QA task -> qa_failed(qa_cancelled).
    store
        .set_lane_status("project", "r2", LaneDisposition::Open, STAMP)
        .unwrap();
    store
        .set_lane_status(
            "project",
            "r2",
            LaneDisposition::Done {
                note: "Re-completed".into(),
            },
            STAMP,
        )
        .unwrap();
    let mut qa2 = Task::new_report_only(
        Identity {
            id: "qa-edge-2".into(),
            reference: "milestone:project:ms-edge:2".into(),
            repository: "example/repo".into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        "---\nqueue:\n  complexity: medium\n  lanes: [qa]\n  reportOnly: true\n  reportLane: qa\n---\nQA".into(),
        "project".into(),
        Some(("qa".into(), pin_head.clone())),
    );
    let obs2 = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(nucleus_core::Forge::Absent),
        workspace: Observed::Known(Workspace::Clean(pin_head)),
    };
    qa2.reconcile(&obs2);
    store
        .admit_milestone_qa_task(
            "project",
            "ms-edge",
            2,
            pin,
            &qa2,
            &EventDraft {
                at: 200,
                kind: "admitted".into(),
                detail: "Nucleus".into(),
            },
            TaskAdmissionFacts::default(),
            200,
        )
        .unwrap();
    let row2 = store.row("qa-edge-2").unwrap().unwrap();
    qa2.command(
        Command::Cancel,
        &Authority::Planner {
            actor: "planner".into(),
        },
        &obs2,
    )
    .unwrap();
    store
        .save_accounted(
            &row2,
            &qa2,
            &EventDraft {
                at: 210,
                kind: "cancelled".into(),
                detail: String::new(),
            },
            None,
            nucleus_store::AllowanceObservation {
                elapsed_ms: 0,
                charging: false,
                extension: None,
            },
            true,
        )
        .unwrap();
    assert!(store.reconcile_milestones_store(215, |_| true).unwrap());
    let qa_failed = store.milestone("project", "ms-edge").unwrap().unwrap();
    assert_eq!(qa_failed.status, MilestoneStatus::QaFailed);
    let failed_barrier = qa_failed.current_barrier.as_ref().unwrap();
    assert_eq!(failed_barrier.state, MilestoneBarrierState::Closed);
    assert_eq!(failed_barrier.cause.as_deref(), Some("qa_cancelled"));
    assert_eq!(failed_barrier.verdict, Some(MilestoneQaVerdict::Incomplete));
    assert!(qa_failed.pending_wakeups.iter().any(|w| {
        w.transition == MilestoneWakeupTransition::MilestoneQaFailed
            && w.payload["cause"] == "qa_cancelled"
            && w.payload["nextAction"] == "reopen"
    }));

    // Cancel the qa_failed milestone -> status cancelled, memberships ended cancelled, milestone_settled wakeup.
    let cancelled = store
        .cancel_milestone(
            "project",
            "ms-edge",
            qa_failed.revision,
            "Superseded by next cycle",
            None,
            STAMP,
        )
        .unwrap()
        .milestone;
    assert_eq!(cancelled.status, MilestoneStatus::Cancelled);
    assert_eq!(cancelled.outcome, Some(MilestoneOutcome::Cancelled));
    assert!(cancelled.members.iter().all(|m| {
        m.state == MilestoneMemberState::Ended
            && m.ended_reason == Some(MilestoneMemberEndReason::Cancelled)
    }));
    let settled_wake = cancelled
        .pending_wakeups
        .iter()
        .find(|w| w.transition == MilestoneWakeupTransition::MilestoneSettled)
        .unwrap();
    assert_eq!(settled_wake.payload["outcome"], "cancelled");
}
