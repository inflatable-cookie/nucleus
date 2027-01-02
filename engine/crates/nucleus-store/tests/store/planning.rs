use nucleus_store::planning::{
    Decision, DecisionAnswerInput, DecisionAnswerOrigin, DecisionInput, DecisionKind,
    DecisionOption, DecisionTarget, Horizon, Item, ItemAssessment, ItemContent, ItemDisposition,
    ItemKind, ItemSource, ItemState, LaneDisposition, LaneDocument, LanePlanFields,
    LaneWriteOptions, Plan, PlanLane, ProjectRemovalConfirmation, PromotionCheck, QaTaskAdmission,
    RecordKind, WriteAt,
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
                document: "Fixture lane.".into(),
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
            Err(StoreError::PlanningInput(_))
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
                document: "Fixture lane.".into(),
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
                document: "Fixture lane.".into(),
            },
            STAMP,
        )
        .unwrap();
    store
        .create_milestone(
            project,
            &CreateMilestoneInput {
                id: Some("ms-delivery".into()),
                title: "Delivery milestone".into(),
                scope: "Scope".into(),
                target_kind: MilestoneTargetKind::MilestoneQa,
                report_lane_key: Some("milestone-member".into()),
                lanes: vec!["milestone-member".into()],
            },
            Some("create-milestone"),
            STAMP,
        )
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
                document: "Fixture lane.".into(),
            },
            STAMP,
        )
        .unwrap();
    add_removal_milestone(&mut store, "other");
    add_removal_runway(&mut store, "other");
    // Writes for the surviving project must precede the cached plan's clock.
    let old_clock = save_finished_step(&mut store, "Old");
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
    }
    let tables = [
        "task_runway_links",
        "lane_runway_history",
        "lane_runway_items",
        "lane_runways",
        "milestone_lanes",
        "milestones",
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
        .project_removal_preview(&settings, "project", |_, _| false)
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
                |_, _| false,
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
                document: "Fixture lane.".into(),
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
            Err(StoreError::PlanningInput(_))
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
fn item_cards_tolerate_a_snapshot_without_a_text_body() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    for id in ["with-body", "without-body"] {
        store
            .add_item_with_author_project(
                "project",
                id.into(),
                ItemKind::Lead,
                ItemContent {
                    title: format!("Title {id}"),
                    body: "A stored body.".into(),
                    lanes: vec![],
                },
                None,
                STAMP,
            )
            .expect("add item");
    }
    drop(store);
    let db = Connection::open(storage.database().path().join("engine.sqlite")).expect("fixture");
    db.execute(
        "UPDATE planning_items SET snapshot = json_remove(snapshot, '$.body') WHERE project = 'project' AND id = 'without-body'",
        [],
    )
    .expect("strip body");
    drop(db);
    let store = Store::open(&storage).expect("store");
    let cards = store.item_cards("project").expect("item cards");
    assert_eq!(cards.len(), 2);
    let missing = cards
        .iter()
        .find(|card| card.id == "without-body")
        .expect("body-less card");
    assert_eq!(missing.preview, "");
    assert_eq!(missing.title, "Title without-body");
    let present = cards
        .iter()
        .find(|card| card.id == "with-body")
        .expect("card with body");
    assert_eq!(present.preview, "A stored body.");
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
        reply_to: None,
        from_project: "project",
        text: "Assess Lead i-1",
        recorded_at: 1000,
        no_live_planners: &[],
    };
    let saved = store
        .assess_item(
            "project",
            "i-1",
            ItemAssessment {
                version: Some(version),
                recipient: "planner-1",
                stamp: STAMP,
                tell: &tell,
                tell_id: "tell-1",
            },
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
                ItemAssessment {
                    version: Some(saved.version),
                    recipient: "planner-1",
                    stamp: STAMP,
                    tell: &duplicate,
                    tell_id: "tell-1",
                },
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

fn milestone_lane(store: &mut Store, key: &str) {
    store
        .put_lane(
            "project",
            key,
            0,
            LaneDocument {
                title: key.into(),
                aim: "Ship".into(),
                document: "Fixture lane.".into(),
            },
            STAMP,
        )
        .unwrap();
}

fn done_milestone_lane(store: &mut Store, key: &str, stamp: WriteAt<'_>) {
    store
        .set_lane_status(
            "project",
            key,
            LaneDisposition::Done {
                note: "Complete".into(),
            },
            stamp,
        )
        .unwrap();
}

fn qa_milestone(id: &str, lanes: &[&str]) -> nucleus_store::planning::CreateMilestoneInput {
    use nucleus_store::planning::{CreateMilestoneInput, MilestoneTargetKind};
    CreateMilestoneInput {
        id: Some(id.into()),
        title: id.into(),
        scope: String::new(),
        target_kind: MilestoneTargetKind::MilestoneQa,
        report_lane_key: Some("qa".into()),
        lanes: lanes.iter().map(|lane| (*lane).into()).collect(),
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise atomic scope, membership fences and create replay"
)]
fn milestone_membership_is_atomic_and_create_replays_current_state() {
    use nucleus_store::planning::{MilestoneMemberEndReason, MilestoneStatus};

    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    for lane in ["one", "two", "three", "dropped", "qa"] {
        milestone_lane(&mut store, lane);
    }
    store
        .set_lane_status(
            "project",
            "dropped",
            LaneDisposition::Dropped {
                note: "Abandoned".into(),
            },
            STAMP,
        )
        .unwrap();
    for lanes in [
        &["one", "missing"][..],
        &["one", "dropped"],
        &["one", "one"],
        &[],
    ] {
        assert!(
            store
                .create_milestone("project", &qa_milestone("ms", lanes), Some("create"), STAMP)
                .is_err()
        );
        assert!(store.milestones("project").unwrap().is_empty());
    }

    let input = qa_milestone("ms", &["one", "two"]);
    assert!(
        store
            .create_milestone("project", &input, None, STAMP)
            .is_err()
    );
    let created = store
        .create_milestone("project", &input, Some("create"), STAMP)
        .unwrap();
    assert_eq!(created.milestone.status, MilestoneStatus::Open);
    assert_eq!(created.milestone.revision, 1);
    assert_eq!(created.milestone.members.len(), 2);
    assert!(created.milestone.qa_task_id.is_none());
    assert!(matches!(
        store.create_milestone("project", &qa_milestone("other", &["one"]), Some("other"), STAMP),
        Err(StoreError::MilestoneMembershipConflict { lane, milestone }) if lane == "one" && milestone == "ms"
    ));

    let attached = store
        .attach_milestone_lane("project", "ms", 1, "three", STAMP)
        .unwrap();
    assert_eq!(attached.revision, 2);
    assert!(
        store
            .detach_milestone_lane("project", "ms", 2, "two", " ", STAMP)
            .is_err()
    );
    let removed = store
        .detach_milestone_lane("project", "ms", 2, "two", "Deferred", STAMP)
        .unwrap();
    assert_eq!(removed.revision, 3);
    let ended = removed
        .members
        .iter()
        .find(|member| member.lane_key == "two")
        .unwrap();
    assert_eq!(ended.ended_reason, Some(MilestoneMemberEndReason::Removed));
    assert_eq!(ended.reason.as_deref(), Some("Deferred"));
    assert!(
        store
            .create_milestone(
                "project",
                &qa_milestone("other", &["two"]),
                Some("other"),
                STAMP
            )
            .is_ok()
    );
    assert!(matches!(
        store.detach_milestone_lane("project", "ms", 1, "one", "Different write", STAMP),
        Err(StoreError::MilestoneConflict { current: 3 })
    ));
    assert!(
        store
            .detach_milestone_lane("project", "ms", 2, "two", "Different reason", STAMP)
            .is_err()
    );
    let cancelled = store
        .cancel_milestone("project", "ms", 3, "Superseded", STAMP)
        .unwrap();
    assert_eq!(cancelled.status, MilestoneStatus::Cancelled);

    drop(store);
    let mut store = Store::open(&storage).unwrap();
    let replay = store
        .create_milestone("project", &input, Some("create"), STAMP)
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.milestone, cancelled);
    let mut different = input;
    different.title = "Different title".into();
    assert!(matches!(
        store.create_milestone("project", &different, Some("create"), STAMP),
        Err(StoreError::MilestoneRule(_))
    ));
    assert!(matches!(
        store.attach_milestone_lane("project", "ms", 1, "three", STAMP),
        Err(StoreError::MilestoneConflict { current: 4 })
    ));
    assert_eq!(
        store.milestone("project", "ms").unwrap().unwrap().revision,
        4
    );
}

#[test]
fn membership_changes_start_qa_immediately_and_lock_when_qa_starts() {
    use nucleus_store::planning::MilestoneStatus;
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    for lane in ["one", "two", "open", "done_solo", "qa"] {
        milestone_lane(&mut store, lane);
    }
    let stamp = |at_ms| WriteAt { at_ms, ..STAMP };
    done_milestone_lane(&mut store, "one", stamp(1));
    done_milestone_lane(&mut store, "two", stamp(1));
    done_milestone_lane(&mut store, "done_solo", stamp(1));

    // Creating a milestone whose initial lanes are all complete starts QA immediately.
    let immediate = store
        .create_milestone(
            "project",
            &qa_milestone("ms-now", &["done_solo"]),
            Some("create-now"),
            stamp(5),
        )
        .unwrap();
    assert_eq!(immediate.milestone.status, MilestoneStatus::Qa);

    // Creating with an incomplete member stays open until membership removes it.
    let created = store
        .create_milestone(
            "project",
            &qa_milestone("ms", &["one", "open"]),
            Some("create"),
            stamp(10),
        )
        .unwrap();
    assert_eq!(created.milestone.status, MilestoneStatus::Open);
    let attached = store
        .attach_milestone_lane("project", "ms", 1, "two", stamp(20))
        .unwrap();
    assert_eq!(attached.status, MilestoneStatus::Open);
    let removed = store
        .detach_milestone_lane("project", "ms", 2, "open", "Deferred", stamp(30))
        .unwrap();
    assert_eq!(removed.status, MilestoneStatus::Qa);
    let qa = store.milestone("project", "ms").unwrap().unwrap();
    assert_eq!(qa.status, MilestoneStatus::Qa);
    for result in [
        store.attach_milestone_lane("project", "ms", qa.revision, "open", stamp(40)),
        store.detach_milestone_lane("project", "ms", qa.revision, "one", "Late", stamp(40)),
    ] {
        assert!(
            matches!(result, Err(StoreError::MilestoneStateConflict { status, current })
            if status == "qa" && current == qa.revision)
        );
    }
}

#[test]
fn milestone_starts_immediately_when_a_done_members_runway_drains() {
    use nucleus_store::planning::{
        MilestoneStatus, RunwayItemDefinition, RunwayItemInput, RunwayItemKind,
    };

    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    for lane in ["delivery", "qa"] {
        milestone_lane(&mut store, lane);
    }
    let stamp = |at_ms| WriteAt { at_ms, ..STAMP };
    store
        .replace_lane_runway(
            "project",
            "delivery",
            &[RunwayItemInput {
                id: None,
                definition: RunwayItemDefinition {
                    title: "Follow-up".into(),
                    kind: RunwayItemKind::Phase {
                        intent: "Complete the remaining runway work".into(),
                    },
                },
            }],
            stamp(10),
        )
        .unwrap();
    store.activate_lane_runway("project", "delivery").unwrap();
    store
        .create_milestone(
            "project",
            &qa_milestone("ms", &["delivery"]),
            Some("create"),
            stamp(20),
        )
        .unwrap();

    // Marking the lane done while its runway phase is still active keeps the milestone open.
    done_milestone_lane(&mut store, "delivery", stamp(30));
    let waiting = store.milestone("project", "ms").unwrap().unwrap();
    assert_eq!(waiting.status, MilestoneStatus::Open);
    assert!(!waiting.members[0].complete);

    // Finishing the runway phase starts QA immediately in the same transaction.
    store
        .mark_current_runway_phase_done("project", "delivery", stamp(40))
        .unwrap();
    let started = store.milestone("project", "ms").unwrap().unwrap();
    assert_eq!(started.status, MilestoneStatus::Qa);
    assert!(started.members[0].complete);
}

#[test]
fn lane_put_that_clears_a_done_members_runway_starts_qa() {
    use nucleus_store::planning::{
        MilestoneStatus, RunwayItemDefinition, RunwayItemInput, RunwayItemKind,
    };

    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    for lane in ["delivery", "qa"] {
        milestone_lane(&mut store, lane);
    }
    let follow_up = RunwayItemInput {
        id: None,
        definition: RunwayItemDefinition {
            title: "Follow-up".into(),
            kind: RunwayItemKind::Phase {
                intent: "Complete the remaining runway work".into(),
            },
        },
    };
    store
        .replace_lane_runway("project", "delivery", &[follow_up], STAMP)
        .unwrap();
    store
        .create_milestone(
            "project",
            &qa_milestone("ms", &["delivery"]),
            Some("create"),
            STAMP,
        )
        .unwrap();
    done_milestone_lane(&mut store, "delivery", STAMP);
    let waiting = store.milestone("project", "ms").unwrap().unwrap();
    assert_eq!(waiting.status, MilestoneStatus::Open);

    store
        .put_lane_with_runway(
            "project",
            "delivery",
            1,
            LaneDocument {
                title: "delivery".into(),
                aim: "Ship".into(),
                document: "Fixture lane.".into(),
            },
            Some(&[]),
            STAMP,
        )
        .unwrap();
    let started = store.milestone("project", "ms").unwrap().unwrap();
    assert_eq!(started.status, MilestoneStatus::Qa);
    assert!(started.members[0].complete);
}

#[test]
fn an_unreadable_qa_task_does_not_stop_the_other_milestones() {
    use nucleus_core::Head;
    use nucleus_store::planning::MilestoneStatus;

    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    for lane in ["one", "two", "qa"] {
        milestone_lane(&mut store, lane);
    }
    let pin = "11111111111111111111111111111111111111ab";
    let head: Head = pin.parse().unwrap();
    let observed = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(nucleus_core::Forge::Absent),
        workspace: Observed::Known(Workspace::Clean(head.clone())),
    };
    for (at_ms, milestone, lane) in [(20, "damaged", "one"), (30, "healthy", "two")] {
        done_milestone_lane(&mut store, lane, STAMP);
        store
            .create_milestone(
                "project",
                &qa_milestone(milestone, &[lane]),
                Some(milestone),
                WriteAt { at_ms, ..STAMP },
            )
            .unwrap();
        let mut qa = Task::new_report_only(
            Identity {
                id: format!("qa-{milestone}"),
                reference: format!("milestone:project:{milestone}:1"),
                repository: "example/repo".into(),
                base: "main".into(),
                entry: Entry::Brief,
                origin_thread: Some("planner".into()),
            },
            "---\nqueue:\n  complexity: medium\n  lanes: [qa]\n  reportOnly: true\n  reportLane: qa\n---\nQA".into(),
            "project".into(),
            Some(("qa".into(), head.clone())),
        );
        qa.reconcile(&observed);
        let pending = store
            .pending_milestone_qa_admissions(|_| true)
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.milestone_id == milestone)
            .unwrap();
        store
            .admit_milestone_qa_task(QaTaskAdmission {
                pending: &pending,
                task: &qa,
                event: &event("admitted"),
                facts: TaskAdmissionFacts::default(),
                at_ms,
            })
            .unwrap()
            .unwrap();
    }

    let before = store.row("qa-healthy").unwrap().unwrap();
    let mut cancelled = before.task.clone();
    cancelled
        .command(Command::Cancel, &operator(), &observed)
        .unwrap();
    save_row(&mut store, &before, &cancelled, &event("cancelled")).unwrap();
    Connection::open(storage.database().path().join("engine.sqlite"))
        .unwrap()
        .execute(
            "UPDATE tasks SET brief=json_set(brief, '$.text', 'Changed') WHERE id='qa-damaged'",
            [],
        )
        .unwrap();

    assert!(store.reconcile_milestones_store(200, |_| true).unwrap());
    let healthy = store.milestone("project", "healthy").unwrap().unwrap();
    assert_eq!(healthy.status, MilestoneStatus::Open);
    assert_eq!(healthy.qa_task_id.as_deref(), Some("qa-healthy"));
    let damaged = store.milestone("project", "damaged").unwrap().unwrap();
    assert_eq!(damaged.status, MilestoneStatus::Qa);
}

fn admit_test_qa(
    store: &mut Store,
    pending: &nucleus_store::planning::PendingMilestoneQaAdmission,
    id: &str,
    head: &nucleus_core::Head,
) -> Option<i64> {
    let task = Task::new_report_only(
        Identity {
            id: id.into(),
            reference: id.into(),
            repository: "example/repo".into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: Some("planner".into()),
        },
        "---\nqueue:\n  complexity: medium\n  reportLane: qa\n---\nQA".into(),
        "project".into(),
        Some(("qa".into(), head.clone())),
    );
    store
        .admit_milestone_qa_task(QaTaskAdmission {
            pending,
            task: &task,
            event: &event("admitted"),
            facts: TaskAdmissionFacts::default(),
            at_ms: 20,
        })
        .unwrap()
}

fn accept_test_qa(
    store: &mut Store,
    id: &str,
    head: &nucleus_core::Head,
    recorded_pin: &str,
    verdict: &str,
) {
    use nucleus_core::{Report, ReportDelivery};
    let version = store.lane("project", "qa").unwrap().unwrap().version;
    let lane = store.put_lane("project", "qa", version, LaneDocument {
        title: "QA".into(),
        aim: "Qualify the pinned scope".into(),
        document: format!("---\npinSha: {recorded_pin}\nverdict: {verdict}\nslices:\n  - selector: check\n    runKey: qa-check\n    exitCode: {code}\n    counts: \"1 check\"\n    log: qa-check\n    failing: {failing}\nfaults: []\n---\n", code = i32::from(verdict != "pass"), failing = verdict != "pass"),
    }, STAMP).unwrap();
    let before = store.row(id).unwrap().unwrap();
    let mut qa = before.task.clone();
    let mut observed = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(nucleus_core::Forge::Absent),
        workspace: Observed::Known(Workspace::Clean(head.clone())),
    };
    qa.reconcile(&observed);
    let credential = qa
        .reserve_grouped_launch(
            &observed,
            LaunchInputs {
                scratch: None,
                thread: "qa-worker".into(),
                started_at: 30,
                input: "qa".into(),
            },
            &[9; 32],
            None,
            "grp".into(),
        )
        .unwrap();
    let instance = qa.run().unwrap().launch().instance.clone();
    qa.record_send(&instance, 31).unwrap();
    qa.record_report(
        &instance,
        credential.as_bytes(),
        Report::ReportReady(ReportDelivery {
            artifact: Some(lane.artifact()),
            headline: None,
            summary: "QA delivered".into(),
            head: Some(head.clone()),
        }),
    )
    .unwrap();
    observed.host = Observed::Known(nucleus_core::Host::Current {
        instance,
        state: RunState::Ended,
    });
    qa.reconcile(&observed);
    qa.command(
        Command::Complete {
            version: before.version,
            artifact: lane.artifact(),
            reason: "Accepted QA".into(),
        },
        &operator(),
        &observed,
    )
    .unwrap();
    store
        .save_accounted(
            &before,
            &qa,
            &event("completed"),
            None,
            nucleus_store::AllowanceObservation {
                elapsed_ms: 0,
                charging: false,
                extension: None,
            },
            true,
        )
        .unwrap();
}

#[test]
fn late_verdict_and_stale_admission_cannot_affect_reopened_milestone() {
    use nucleus_store::planning::{MilestoneOutcome, MilestoneStatus};
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    for lane in ["one", "two", "qa"] {
        milestone_lane(&mut store, lane);
    }
    store
        .create_milestone(
            "project",
            &qa_milestone("scope", &["one", "two"]),
            Some("scope"),
            STAMP,
        )
        .unwrap();
    done_milestone_lane(&mut store, "one", STAMP);
    assert!(
        store
            .pending_milestone_qa_admissions(|_| true)
            .unwrap()
            .is_empty()
    );
    done_milestone_lane(&mut store, "two", STAMP);
    let mut pending = store.pending_milestone_qa_admissions(|_| true).unwrap();
    assert_eq!(pending.len(), 1);
    let first = pending.pop().unwrap();
    let head: nucleus_core::Head = "11111111111111111111111111111111111111ab".parse().unwrap();
    assert!(admit_test_qa(&mut store, &first, "qa-old", &head).is_some());
    assert!(admit_test_qa(&mut store, &first, "qa-duplicate", &head).is_none());
    assert!(store.row("qa-duplicate").unwrap().is_none());

    store
        .set_lane_status("project", "one", LaneDisposition::Open, STAMP)
        .unwrap();
    let reopened = store.milestone("project", "scope").unwrap().unwrap();
    assert_eq!(reopened.status, MilestoneStatus::Open);
    assert!(reopened.qa_task_id.is_none());
    done_milestone_lane(&mut store, "one", STAMP);
    let second = store
        .pending_milestone_qa_admissions(|_| true)
        .unwrap()
        .pop()
        .unwrap();
    assert!(admit_test_qa(&mut store, &first, "qa-stale", &head).is_none());
    assert!(admit_test_qa(&mut store, &second, "qa-new", &head).is_some());

    accept_test_qa(&mut store, "qa-old", &head, head.as_str(), "pass");
    assert!(!store.reconcile_milestones_store(50, |_| true).unwrap());
    let current = store.milestone("project", "scope").unwrap().unwrap();
    assert_eq!(current.status, MilestoneStatus::Qa);
    assert_eq!(current.qa_task_id.as_deref(), Some("qa-new"));
    assert_eq!(
        store.row("qa-old").unwrap().unwrap().task.phase(),
        Phase::Done
    );

    accept_test_qa(&mut store, "qa-new", &head, head.as_str(), "pass");
    assert!(store.reconcile_milestones_store(60, |_| true).unwrap());
    assert!(!store.reconcile_milestones_store(70, |_| true).unwrap());
    let settled = store.milestone("project", "scope").unwrap().unwrap();
    assert_eq!(settled.outcome, Some(MilestoneOutcome::Passed));
    assert_eq!(settled.qa_task_id.as_deref(), Some("qa-new"));
}

#[test]
fn release_ready_can_be_held_or_redirected_and_pin_mismatch_stays_open() {
    use nucleus_store::planning::{
        CloseMilestoneInput, MilestoneCloseOutcome, MilestoneOutcome, MilestoneStatus,
        MilestoneTargetKind,
    };
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    for lane in ["held", "redirected", "wrong-pin", "qa"] {
        milestone_lane(&mut store, lane);
    }
    let head: nucleus_core::Head = "11111111111111111111111111111111111111ab".parse().unwrap();
    for (lane, decision, outcome) in [
        (
            "held",
            MilestoneCloseOutcome::Held,
            Some(MilestoneOutcome::Held),
        ),
        ("redirected", MilestoneCloseOutcome::Redirected, None),
        ("wrong-pin", MilestoneCloseOutcome::ReleaseApproved, None),
    ] {
        done_milestone_lane(&mut store, lane, STAMP);
        let mut input = qa_milestone(lane, &[lane]);
        input.target_kind = MilestoneTargetKind::Release;
        store
            .create_milestone("project", &input, Some(lane), STAMP)
            .unwrap();
        let pending = store
            .pending_milestone_qa_admissions(|_| true)
            .unwrap()
            .pop()
            .unwrap();
        let task_id = format!("qa-{lane}");
        assert!(admit_test_qa(&mut store, &pending, &task_id, &head).is_some());
        let pin = if lane == "wrong-pin" {
            "2222222222222222222222222222222222222222"
        } else {
            head.as_str()
        };
        accept_test_qa(&mut store, &task_id, &head, pin, "pass");
        assert!(store.reconcile_milestones_store(50, |_| true).unwrap());
        let milestone = store.milestone("project", lane).unwrap().unwrap();
        assert_eq!(milestone.qa_task_id.as_deref(), Some(task_id.as_str()));
        let result = store.close_milestone(
            "project",
            lane,
            milestone.revision,
            &CloseMilestoneInput {
                outcome: decision,
                reason: "Operator direction".into(),
                relayed: None,
            },
            STAMP,
        );
        if lane == "wrong-pin" {
            assert_eq!(milestone.status, MilestoneStatus::Open);
            assert!(matches!(
                result,
                Err(StoreError::MilestoneStateConflict { .. })
            ));
        } else {
            assert_eq!(milestone.status, MilestoneStatus::Ready);
            let closed = result.unwrap();
            assert_eq!(closed.outcome, outcome);
            assert_eq!(
                closed.status,
                if outcome.is_some() {
                    MilestoneStatus::Settled
                } else {
                    MilestoneStatus::Open
                }
            );
        }
        assert!(!store.reconcile_milestones_store(60, |_| true).unwrap());
        store
            .replace_lane_runway("project", lane, &[], STAMP)
            .unwrap();
        assert!(
            store
                .pending_milestone_qa_admissions(|_| true)
                .unwrap()
                .is_empty()
        );
    }
}

fn schema_35_milestones(storage: &EngineStorage) -> Connection {
    // Generated at 3081fc2f using Store::create_milestone, set_lane_status,
    // admit_milestone_qa_task, report acceptance, reconciliation and cancellation.
    // Load the SQL dump into a fresh database and let Store::open migrate it.
    let path = storage.database().path().join("engine.sqlite");
    let db = Connection::open(path).unwrap();
    db.execute_batch(include_str!("../fixtures/schema-35-milestones.sql"))
        .unwrap();
    db
}

#[test]
fn schema_35_migrates_all_milestone_statuses_and_links_their_qa_tasks() {
    use nucleus_store::planning::{MilestoneOutcome, MilestoneStatus};
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let db = schema_35_milestones(&storage);
    assert_eq!(stored_version(&db), 35);
    let cases = [
        ("open", "open", MilestoneStatus::Open, None, None),
        (
            "running",
            "qa",
            MilestoneStatus::Qa,
            Some("qa-running"),
            None,
        ),
        (
            "failed",
            "qa_failed",
            MilestoneStatus::Open,
            Some("qa-failed"),
            None,
        ),
        (
            "release",
            "check_in",
            MilestoneStatus::Ready,
            Some("qa-release"),
            None,
        ),
        (
            "settled",
            "settled",
            MilestoneStatus::Settled,
            Some("qa-settled"),
            Some(MilestoneOutcome::Passed),
        ),
        (
            "cancelled",
            "cancelled",
            MilestoneStatus::Cancelled,
            None,
            Some(MilestoneOutcome::Cancelled),
        ),
    ];
    let before: Vec<_> = cases
        .iter()
        .map(|(id, old, ..)| {
            let (status, revision): (String, i64) = db
                .query_row(
                    "SELECT status, revision FROM milestones WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(&status, old);
            revision
        })
        .collect();
    let mut store = Store::open(&storage).unwrap();
    assert_eq!(stored_version(&db), nucleus_store::SCHEMA_VERSION);
    for ((id, _, status, qa_task_id, outcome), revision) in cases.into_iter().zip(before) {
        let milestone = store.milestone("project", id).unwrap().unwrap();
        assert_eq!(milestone.status, status);
        assert_eq!(milestone.revision, revision);
        assert_eq!(milestone.outcome, outcome);
        assert_eq!(milestone.qa_task_id.as_deref(), qa_task_id);
        assert_eq!(milestone.members[0].lane_key, id);
        if let Some(task_id) = qa_task_id {
            assert!(store.row(task_id).unwrap().is_some());
        }
    }
    for obsolete in [
        "milestone_barriers",
        "milestone_wakeups",
        "milestone_write_receipts",
    ] {
        assert!(
            !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = ?1)",
                [obsolete],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
        );
    }
    assert!(
        db.prepare("PRAGMA foreign_key_check")
            .unwrap()
            .exists([])
            .is_ok_and(|exists| !exists)
    );
    assert!(!store.reconcile_milestones_store(100, |_| true).unwrap());
    let replay = store
        .create_milestone(
            "project",
            &qa_milestone("open", &["open"]),
            Some("open"),
            STAMP,
        )
        .unwrap();
    assert!(replay.replayed);
}

#[test]
fn older_milestone_schemas_upgrade_with_membership_and_create_identity() {
    use nucleus_store::planning::MilestoneStatus;
    for version in [23, 30] {
        let scratch = tempfile::tempdir().unwrap();
        let storage = fixture_storage(scratch.path());
        let db = schema_35_milestones(&storage);
        db.execute_batch(
            "PRAGMA foreign_keys=OFF;
            DELETE FROM milestone_barriers;
            DELETE FROM milestone_wakeups;
            DELETE FROM milestone_write_receipts WHERE milestone_id <> 'open';
            DELETE FROM milestone_lanes WHERE milestone_id <> 'open';
            DELETE FROM milestones WHERE id <> 'open';",
        )
        .unwrap();
        if version == 23 {
            db.execute_batch("DROP TABLE milestone_barriers; DROP TABLE milestone_wakeups;")
                .unwrap();
            db.execute_batch(include_str!("../../src/planning/legacy/sequence.sql"))
                .unwrap();
            db.execute_batch(include_str!("../../src/planning/legacy/sequence_steps.sql"))
                .unwrap();
            db.execute_batch(include_str!(
                "../../src/planning/legacy/sequence_execution.sql"
            ))
            .unwrap();
        } else {
            db.execute_batch(
                "ALTER TABLE milestones ADD COLUMN barrier_after INTEGER;
                              UPDATE milestones SET barrier_after = 999999;",
            )
            .unwrap();
        }
        db.pragma_update(None, "user_version", version).unwrap();
        drop(db);
        let mut store = Store::open(&storage).unwrap();
        let replay = store
            .create_milestone(
                "project",
                &qa_milestone("open", &["open"]),
                Some("open"),
                STAMP,
            )
            .unwrap();
        assert!(replay.replayed);
        assert_eq!(replay.milestone.members[0].lane_key, "open");
        done_milestone_lane(&mut store, "open", STAMP);
        assert_eq!(
            store.milestone("project", "open").unwrap().unwrap().status,
            MilestoneStatus::Qa
        );
    }
}

#[test]
fn run_papercut_records_source_replays_idempotently_and_cleans_up_on_removal() {
    use nucleus_store::{ProjectSettings, Projects};
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let settings = SettingsFile::open(&home.path().canonicalize().unwrap()).unwrap();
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
    let stamp = |actor, at_ms| WriteAt { actor, at_ms };
    let content = |title: &str, body: &str| ItemContent {
        title: title.into(),
        body: body.into(),
        lanes: Vec::new(),
    };

    let (first, replayed) = store
        .add_run_papercut(
            "project",
            "pc-run-1".into(),
            content("Stale cache key", "Observed while updating tests."),
            "repo#42",
            nucleus_core::Role::Worker,
            "req-run-1-first",
            stamp("worker-thread-1", 100),
        )
        .unwrap();
    assert!(!replayed);
    assert_eq!(first.kind, ItemKind::Papercut);
    assert_eq!(first.source_task.as_deref(), Some("repo#42"));
    assert_eq!(first.source_role, Some(nucleus_core::Role::Worker));

    let (replay, replayed_again) = store
        .add_run_papercut(
            "project",
            "pc-run-duplicate".into(),
            content("Stale cache key", "Observed while updating tests."),
            "repo#42",
            nucleus_core::Role::Worker,
            "req-run-1-first",
            stamp("worker-thread-1", 105),
        )
        .unwrap();
    assert!(replayed_again);
    assert_eq!(replay, first);
    assert_eq!(
        store.run_papercut_replay("req-run-1-first").unwrap(),
        Some(first)
    );
    assert_eq!(store.items("project").unwrap().len(), 1);

    let (second, replayed_second) = store
        .add_run_papercut(
            "project",
            "pc-run-2".into(),
            content("Another friction", "Reviewer noticed a doc typo."),
            "repo#42",
            nucleus_core::Role::Reviewer,
            "req-run-2-second",
            stamp("reviewer-thread-1", 110),
        )
        .unwrap();
    assert!(!replayed_second);
    assert_eq!(second.source_role, Some(nucleus_core::Role::Reviewer));
    assert_eq!(store.items("project").unwrap().len(), 2);

    let digest = store
        .project_removal_preview(&settings, "project", |_, _| false)
        .unwrap()
        .digest;
    store
        .remove_project(
            &settings,
            "project",
            ProjectRemovalConfirmation {
                digest,
                reason: "Cleanup".into(),
                removed_at_ms: 120,
                confirmed_by: None,
            },
            |_, _| false,
        )
        .unwrap();
    assert!(store.items("project").unwrap().is_empty());
    assert_eq!(store.run_papercut_replay("req-run-1-first").unwrap(), None);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario of per-field plan edits; each write is a single struct literal"
)]
fn put_lane_with_options_updates_plan_fields_per_field_without_plan_version() {
    let scratch = tempfile::tempdir().expect("scratch");
    let mut store = Store::open(&fixture_storage(scratch.path())).expect("store");
    let first = store
        .put_lane_with_options(
            "project",
            "alpha",
            0,
            LaneDocument {
                title: "Alpha".into(),
                aim: "Ship alpha".into(),
                document: "# Alpha".into(),
            },
            LaneWriteOptions {
                plan_fields: &LanePlanFields {
                    horizon: Some(Horizon::Now),
                    done_when: Some("Alpha done".into()),
                    status_note: Some("Starting".into()),
                },
                runway: None,
                stamp: STAMP,
            },
        )
        .expect("create alpha");
    assert_eq!(first.version, 1);

    store
        .put_lane_with_options(
            "project",
            "beta",
            0,
            LaneDocument {
                title: "Beta".into(),
                aim: "Ship beta".into(),
                document: "# Beta".into(),
            },
            LaneWriteOptions {
                plan_fields: &LanePlanFields {
                    horizon: Some(Horizon::Later),
                    done_when: Some("Beta done".into()),
                    status_note: Some("Queued".into()),
                },
                runway: None,
                stamp: STAMP,
            },
        )
        .expect("create beta");

    // Partial update on alpha preserves lane order, horizon, and done_when.
    let second = store
        .put_lane_with_options(
            "project",
            "alpha",
            1,
            LaneDocument {
                title: "Alpha".into(),
                aim: "Ship alpha".into(),
                document: "# Alpha v2".into(),
            },
            LaneWriteOptions {
                plan_fields: &LanePlanFields {
                    horizon: None,
                    done_when: None,
                    status_note: Some("Halfway".into()),
                },
                runway: None,
                stamp: STAMP,
            },
        )
        .expect("update alpha note only");
    assert_eq!(second.version, 2);

    let plan = store.plan("project").expect("read plan");
    assert_eq!(plan.version, 3);
    assert_eq!(
        plan.lanes,
        vec![
            PlanLane {
                key: "alpha".into(),
                horizon: Horizon::Now,
                done_when: "Alpha done".into(),
                status_note: "Halfway".into(),
            },
            PlanLane {
                key: "beta".into(),
                horizon: Horizon::Later,
                done_when: "Beta done".into(),
                status_note: "Queued".into(),
            },
        ]
    );

    // Invalid doneWhen fails before writing.
    assert!(matches!(
        store.put_lane_with_options(
            "project",
            "alpha",
            2,
            LaneDocument {
                title: "Alpha".into(),
                aim: "Ship alpha".into(),
                document: "# Alpha v3".into(),
            },
            LaneWriteOptions {
                plan_fields: &LanePlanFields {
                    horizon: None,
                    done_when: Some("bad\nline".into()),
                    status_note: None,
                },
                runway: None,
                stamp: STAMP,
            },
        ),
        Err(StoreError::PlanningInput(_))
    ));
}

#[test]
fn compaction_preserves_pinned_baseline_versions_while_report_task_is_open() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    let mut document = LaneDocument {
        title: "Quality".into(),
        aim: "Scorecard".into(),
        document: "scorecard v1".into(),
    };
    for version in 0..25 {
        document.document = format!("scorecard v{}", version + 1);
        store
            .put_lane(
                "project",
                "quality-v1",
                version,
                document.clone(),
                WriteAt {
                    actor: "planner",
                    at_ms: 1,
                },
            )
            .unwrap();
    }
    let pinned = store
        .lane_version("project", "quality-v1", 1)
        .unwrap()
        .unwrap();

    let mut report = Task::new_report_only(
        Identity {
            id: "t-baseline-retain".into(),
            reference: "repo#1".into(),
            repository: "fixture/repo".into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        "---\nqueue:\n  complexity: low\n  reportLane: quality-v2\n  baselineLane: quality-v1\n---\nCompare."
            .into(),
        "project".into(),
        Some(("quality-v2".into(), "1".repeat(40).parse().unwrap())),
    );
    report.set_report_baselines(vec![pinned.artifact()]);
    store
        .create_with_facts(&report, &event("admitted"), TaskAdmissionFacts::default())
        .unwrap();

    Store::compact_planning_history(storage.database(), i64::MAX, 60 * 86_400_000).unwrap();
    let retained = store
        .lane_version("project", "quality-v1", 1)
        .unwrap()
        .expect("pinned baseline v1 survives compaction while report task is open");
    assert_eq!(retained.document.document, "scorecard v1");
    assert!(
        store
            .lane_version("project", "quality-v1", 2)
            .unwrap()
            .is_none(),
        "unpinned old versions beyond retention window are trimmed"
    );
}

#[test]
fn admission_rejects_baseline_compacted_before_write_transaction() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    let mut document = LaneDocument {
        title: "Quality".into(),
        aim: "Scorecard".into(),
        document: "scorecard v1".into(),
    };
    for version in 0..25 {
        document.document = format!("scorecard v{}", version + 1);
        store
            .put_lane(
                "project",
                "quality-v1",
                version,
                document.clone(),
                WriteAt {
                    actor: "planner",
                    at_ms: 1,
                },
            )
            .unwrap();
    }
    let pinned = store
        .lane_version("project", "quality-v1", 1)
        .unwrap()
        .unwrap()
        .artifact();
    let item = store
        .add_item_with_author_project(
            "project",
            "lead-1".into(),
            ItemKind::Lead,
            ItemContent {
                title: "Re-score".into(),
                body: "---\nqueue:\n  complexity: low\n  reportLane: quality-v2\n  baselineLane: quality-v1\n---\nCompare."
                    .into(),
                lanes: vec![],
            },
            None,
            STAMP,
        )
        .unwrap();

    // Simulate scheduled housekeeping compacting history on a separate SQLite
    // connection after service-level baseline lookup and before task insert.
    Store::compact_planning_history(storage.database(), i64::MAX, 60 * 86_400_000).unwrap();

    let make_task = |id: &str| {
        let mut report = Task::new_report_only(
            Identity {
                id: id.into(),
                reference: format!("repo#{id}"),
                repository: "fixture/repo".into(),
                base: "main".into(),
                entry: Entry::Brief,
                origin_thread: None,
            },
            item.content.body.clone(),
            "project".into(),
            Some(("quality-v2".into(), "1".repeat(40).parse().unwrap())),
        );
        report.set_report_baselines(vec![pinned.clone()]);
        report
    };

    let direct = make_task("t-direct-race");
    assert!(matches!(
        store.create_with_facts(&direct, &event("admitted"), TaskAdmissionFacts::default()),
        Err(StoreError::BaselineUnavailable { ref key, version: 1 }) if key == "quality-v1"
    ));
    assert!(store.row("t-direct-race").unwrap().is_none());

    let promoted = make_task("t-promote-race");
    let source = ItemSource {
        project_id: "project".into(),
        item_id: item.id.clone(),
    };
    assert!(matches!(
        promote_item(&mut store, &source, &promoted, &event("admitted"), STAMP),
        Err(StoreError::BaselineUnavailable { ref key, version: 1 }) if key == "quality-v1"
    ));
    assert!(store.row("t-promote-race").unwrap().is_none());
    assert_eq!(
        store.item("project", &item.id).unwrap().unwrap().state,
        ItemState::Open
    );
}

fn seed_item_edits(store: &mut Store, id: &str, kind: ItemKind, edits: usize, start_ms: u64) {
    let content = |v: usize| ItemContent {
        title: format!("{id} v{v}"),
        body: format!("body {id} v{v}"),
        lanes: vec![],
    };
    store
        .add_item_with_author_project(
            "project",
            id.into(),
            kind,
            content(0),
            None,
            WriteAt {
                actor: "planner",
                at_ms: start_ms,
            },
        )
        .unwrap();
    for v in 1..=edits {
        store
            .edit_item(
                "project",
                id,
                content(v),
                None,
                WriteAt {
                    actor: "planner",
                    at_ms: start_ms + u64::try_from(v).unwrap() * 1_000,
                },
            )
            .unwrap();
    }
}

fn seed_import_era_item(db: &Connection, id: &str, state: &str, iso: &str, at_ms: i64) {
    let mut final_snap = serde_json::json!({
        "id": id,
        "kind": "lead",
        "author": "legacy-import",
        "title": format!("{id} title"),
        "body": format!("{id} body"),
        "lanes": [],
        "state": state,
    });
    if state == "promoted" {
        final_snap["taskId"] = serde_json::json!(format!("legacy-task-{id}"));
    }
    db.execute(
        "INSERT INTO planning_items (project, id, snapshot) VALUES ('project', ?1, ?2)",
        rusqlite::params![id, final_snap.to_string()],
    )
    .unwrap();
    let legacy_version = serde_json::json!({
        "id": id,
        "createdAt": iso,
        "title": format!("{id} legacy v1"),
        "body": format!("{id} legacy body v1"),
    });
    let legacy_snapshot = serde_json::json!({
        "id": id,
        "createdAt": iso,
        "updatedAt": iso,
        "state": state,
        "title": format!("{id} legacy snap"),
        "body": format!("{id} legacy body snap"),
    });
    let import_snap = serde_json::json!({
        "id": id,
        "kind": "lead",
        "author": "legacy-import",
        "title": format!("{id} import"),
        "body": format!("{id} body import"),
        "lanes": [],
        "state": state,
    });
    for (action, snap) in [
        ("legacy_version", legacy_version),
        ("legacy_snapshot", legacy_snapshot),
        ("import", import_snap),
        ("project_import", final_snap),
    ] {
        db.execute(
            "INSERT INTO planning_history (project, kind, id, actor, at_ms, action, snapshot)
             VALUES ('project', 'item', ?1, 'import', ?2, ?3, ?4)",
            rusqlite::params![id, at_ms, action, snap.to_string()],
        )
        .unwrap();
    }
}

fn seed_promoted_item(
    store: &mut Store,
    db: &Connection,
    item_id: &str,
    task_id: &str,
    phase: &str,
    day: u64,
) {
    let t = task(task_id, &format!("fixture#{task_id}"));
    let make = |title: String| ItemContent {
        title,
        body: t.brief().text.clone(),
        lanes: vec![],
    };
    store
        .add_item_with_author_project(
            "project",
            item_id.into(),
            ItemKind::Lead,
            make(item_id.into()),
            None,
            WriteAt {
                actor: "planner",
                at_ms: 10 * day,
            },
        )
        .unwrap();
    for v in 1..=3 {
        store
            .edit_item(
                "project",
                item_id,
                make(format!("{item_id} v{v}")),
                None,
                WriteAt {
                    actor: "planner",
                    at_ms: 10 * day + u64::try_from(v).unwrap() * 1_000,
                },
            )
            .unwrap();
    }
    promote_item(
        store,
        &ItemSource {
            project_id: "project".into(),
            item_id: item_id.into(),
        },
        &t,
        &event("admitted"),
        WriteAt {
            actor: "planner",
            at_ms: 12 * day,
        },
    )
    .unwrap();
    db.execute(
        "UPDATE tasks SET phase = ?1 WHERE id = ?2",
        rusqlite::params![phase, task_id],
    )
    .unwrap();
}

#[test]
fn compaction_trims_finished_items_older_than_30_days_and_keeps_active_items() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    let day = 86_400_000_u64;
    let now = 90 * day;

    seed_item_edits(&mut store, "old-dropped", ItemKind::Papercut, 4, 10 * day);
    store
        .set_item_state(
            "project",
            "old-dropped",
            ItemState::Dropped {
                disposition: ItemDisposition::Deprecated,
                reason: Some("Done".into()),
            },
            WriteAt {
                actor: "planner",
                at_ms: 11 * day,
            },
        )
        .unwrap();

    seed_item_edits(&mut store, "recent-dropped", ItemKind::Lead, 3, 10 * day);
    store
        .set_item_state(
            "project",
            "recent-dropped",
            ItemState::Dropped {
                disposition: ItemDisposition::Completed,
                reason: Some("Recently closed".into()),
            },
            WriteAt {
                actor: "planner",
                at_ms: 80 * day,
            },
        )
        .unwrap();

    for (item_id, task_id, phase) in [
        ("promoted-done", "t-done", "done"),
        ("promoted-cancelled", "t-cancelled", "cancelled"),
        ("promoted-working", "t-working", "working"),
    ] {
        seed_promoted_item(&mut store, &db, item_id, task_id, phase, day);
    }

    seed_item_edits(&mut store, "old-open", ItemKind::Lead, 4, 10 * day);
    seed_item_edits(&mut store, "old-parked", ItemKind::Papercut, 3, 10 * day);
    store
        .set_item_state(
            "project",
            "old-parked",
            ItemState::Parked {
                reason: "Later".into(),
                revisit_at: None,
            },
            WriteAt {
                actor: "planner",
                at_ms: 11 * day,
            },
        )
        .unwrap();

    Store::compact_planning_history(storage.database(), i64::MAX, now).unwrap();

    for (id, expected_action) in [
        ("old-dropped", "drop"),
        ("promoted-done", "promote"),
        ("promoted-cancelled", "promote"),
    ] {
        let history = store
            .planning_history("project", RecordKind::Item, id)
            .unwrap();
        assert_eq!(history.len(), 1, "{id} should keep only its latest version");
        assert_eq!(history[0].action, expected_action);
    }
    assert!(matches!(
        store.item("project", "old-dropped").unwrap().unwrap().state,
        ItemState::Dropped { .. }
    ));

    for id in [
        "recent-dropped",
        "promoted-working",
        "old-open",
        "old-parked",
    ] {
        assert_eq!(
            store
                .planning_history("project", RecordKind::Item, id)
                .unwrap()
                .len(),
            5,
            "{id} should keep today's retention rule"
        );
    }
}

#[test]
fn compaction_collapses_import_era_item_rows_respecting_30_day_guard() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    let day = 86_400_000_u64;
    let now = 90 * day;
    let old_iso = "1970-01-11T00:00:00.000Z";
    let recent_iso = "1970-03-22T00:00:00.000Z";

    seed_import_era_item(
        &db,
        "open-imported",
        "open",
        old_iso,
        (10 * day).cast_signed(),
    );
    for v in 1..=2 {
        store
            .edit_item(
                "project",
                "open-imported",
                ItemContent {
                    title: format!("native v{v}"),
                    body: format!("native body v{v}"),
                    lanes: vec![],
                },
                None,
                WriteAt {
                    actor: "planner",
                    at_ms: 15 * day + v * 1_000,
                },
            )
            .unwrap();
    }
    seed_import_era_item(
        &db,
        "legacy-promoted",
        "promoted",
        old_iso,
        (10 * day).cast_signed(),
    );
    seed_import_era_item(
        &db,
        "recent-imported",
        "open",
        recent_iso,
        (80 * day).cast_signed(),
    );

    let max_seq: i64 = db
        .query_row("SELECT max(sequence) FROM planning_history", [], |r| {
            r.get(0)
        })
        .unwrap();
    Store::compact_planning_history(storage.database(), max_seq, now).unwrap();

    let open_imported: Vec<_> = store
        .planning_history("project", RecordKind::Item, "open-imported")
        .unwrap()
        .into_iter()
        .map(|h| h.action)
        .collect();
    assert_eq!(open_imported, vec!["project_import", "edit", "edit"]);

    let legacy_promoted = store
        .planning_history("project", RecordKind::Item, "legacy-promoted")
        .unwrap();
    assert_eq!(legacy_promoted.len(), 1);
    assert_eq!(legacy_promoted[0].action, "project_import");

    assert_eq!(
        store
            .planning_history("project", RecordKind::Item, "recent-imported")
            .unwrap()
            .len(),
        4
    );
}

#[test]
fn compaction_preserves_lane_versions_delivered_by_report_tasks() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    let day = 86_400_000_u64;
    let now = 90 * day;

    let mut lane_doc = LaneDocument {
        title: "Report lane".into(),
        aim: "Deliver".into(),
        document: "delivery v1".into(),
    };
    for version in 0..25 {
        lane_doc.document = format!("delivery v{}", version + 1);
        store
            .put_lane(
                "project",
                "report-lane",
                version,
                lane_doc.clone(),
                WriteAt {
                    actor: "planner",
                    at_ms: 10 * day + version * 1_000,
                },
            )
            .unwrap();
    }
    let delivered_v1 = store
        .lane_version("project", "report-lane", 1)
        .unwrap()
        .unwrap()
        .artifact();
    let report = Task::new_report_only(
        Identity {
            id: "t-report-delivered".into(),
            reference: "fixture#report".into(),
            repository: "fixture/repo".into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        "---\nqueue:\n  complexity: low\n  reportLane: report-lane\n---\nReport.".into(),
        "project".into(),
        Some(("report-lane".into(), "1".repeat(40).parse().unwrap())),
    );
    store
        .create_with_facts(&report, &event("admitted"), TaskAdmissionFacts::default())
        .unwrap();
    db.execute(
        "UPDATE tasks SET phase = 'done', report_task = json_set(report_task, '$.delivery', json(?1)) WHERE id = 't-report-delivered'",
        [serde_json::json!({
            "headline": "Delivered",
            "summary": "Done",
            "artifact": delivered_v1,
        })
        .to_string()],
    )
    .unwrap();

    Store::compact_planning_history(storage.database(), i64::MAX, now).unwrap();

    let survived = store
        .lane_version("project", "report-lane", 1)
        .unwrap()
        .expect("delivered report artifact version survives compaction");
    assert_eq!(survived.document.document, "delivery v1");
    assert!(
        store
            .lane_version("project", "report-lane", 2)
            .unwrap()
            .is_none(),
        "unpinned old lane version is trimmed"
    );
}

fn seed_large_dropped_items(store: &mut Store, prefix: &str, day: u64) {
    let big_body = "x".repeat(64 * 1024);
    for item_idx in 0..8 {
        let id = format!("{prefix}-{item_idx}");
        store
            .add_item_with_author_project(
                "project",
                id.clone(),
                ItemKind::Lead,
                ItemContent {
                    title: format!("{id} v0"),
                    body: format!("{prefix}-v0-{big_body}"),
                    lanes: vec![],
                },
                None,
                WriteAt {
                    actor: "planner",
                    at_ms: 10 * day,
                },
            )
            .unwrap();
        for v in 1..=6 {
            store
                .edit_item(
                    "project",
                    &id,
                    ItemContent {
                        title: format!("{id} v{v}"),
                        body: format!("{prefix}-v{v}-{big_body}"),
                        lanes: vec![],
                    },
                    None,
                    WriteAt {
                        actor: "planner",
                        at_ms: 10 * day + u64::try_from(v).unwrap() * 1_000,
                    },
                )
                .unwrap();
        }
        store
            .set_item_state(
                "project",
                &id,
                ItemState::Dropped {
                    disposition: ItemDisposition::Deprecated,
                    reason: Some("Done".into()),
                },
                WriteAt {
                    actor: "planner",
                    at_ms: 11 * day,
                },
            )
            .unwrap();
    }
}

#[test]
fn incremental_vacuum_converts_legacy_store_once_and_shrinks_file_after_compaction() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let store = Store::open(&storage).expect("store");
    let db_path = storage.database().path().join("engine.sqlite");

    assert!(!Store::needs_incremental_vacuum(storage.database()).unwrap());
    assert!(!Store::enable_incremental_vacuum(storage.database()).unwrap());
    drop(store);

    // Simulate a legacy store created with auto_vacuum = 0 (NONE).
    {
        let db = Connection::open(&db_path).unwrap();
        db.pragma_update(None, "auto_vacuum", "NONE").unwrap();
        db.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    assert!(Store::needs_incremental_vacuum(storage.database()).unwrap());

    let day = 86_400_000_u64;
    let now = 90 * day;
    let mut store = Store::open(&storage).expect("reopen legacy store");
    seed_large_dropped_items(&mut store, "big-old", day);
    drop(store);
    Connection::open(&db_path)
        .unwrap()
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    let size_before_conversion = std::fs::metadata(&db_path).unwrap().len();
    assert!(size_before_conversion > 2 * 1024 * 1024);

    assert_eq!(
        Store::compact_planning_history(storage.database(), i64::MAX, now).unwrap(),
        8 * 7
    );
    assert!(Store::enable_incremental_vacuum(storage.database()).unwrap());
    assert!(!Store::needs_incremental_vacuum(storage.database()).unwrap());
    let size_after_conversion = std::fs::metadata(&db_path).unwrap().len();
    assert!(size_after_conversion < size_before_conversion / 2);

    // One-off conversion runs only once.
    assert!(!Store::enable_incremental_vacuum(storage.database()).unwrap());

    // Subsequent compaction shrinks the file via PRAGMA incremental_vacuum alone.
    let mut store = Store::open(&storage).expect("reopen incremental store");
    seed_large_dropped_items(&mut store, "big-next", day);
    drop(store);
    Connection::open(&db_path)
        .unwrap()
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    let size_after_growth = std::fs::metadata(&db_path).unwrap().len();
    assert!(size_after_growth > size_after_conversion + 2 * 1024 * 1024);

    assert_eq!(
        Store::compact_planning_history(storage.database(), i64::MAX, now).unwrap(),
        8 * 7
    );
    let size_after_incremental = std::fs::metadata(&db_path).unwrap().len();
    assert!(size_after_incremental < size_after_growth / 2);
    let freelist: i64 = Connection::open(&db_path)
        .unwrap()
        .pragma_query_value(None, "freelist_count", |r| r.get(0))
        .unwrap();
    assert_eq!(freelist, 0);
}

#[test]
fn empty_and_whitespace_lane_and_item_markdown_are_refused() {
    let scratch = tempfile::tempdir().expect("scratch");
    let mut store = Store::open(&fixture_storage(scratch.path())).expect("store");
    let expected = nucleus_store::planning::EMPTY_MARKDOWN_ERROR;
    let lane_doc = |document: &str| LaneDocument {
        title: "Delivery".into(),
        aim: "Ship".into(),
        document: document.into(),
    };
    let item_content = |title: &str, body: &str| ItemContent {
        title: title.into(),
        body: body.into(),
        lanes: vec![],
    };

    for blank in ["", "   ", "\n\t\r\n"] {
        assert!(matches!(
            store.put_lane("project", "delivery", 0, lane_doc(blank), STAMP),
            Err(StoreError::PlanningInput(message)) if message == expected
        ));
    }
    assert!(store.lane("project", "delivery").unwrap().is_none());

    let created = store
        .put_lane(
            "project",
            "delivery",
            0,
            lane_doc("# Delivery\n\nInitial plan."),
            STAMP,
        )
        .expect("non-empty lane");
    for blank in ["", "  \n "] {
        assert!(matches!(
            store.put_lane(
                "project",
                "delivery",
                created.version,
                lane_doc(blank),
                STAMP
            ),
            Err(StoreError::PlanningInput(message)) if message == expected
        ));
    }
    assert_eq!(store.lane("project", "delivery").unwrap(), Some(created));

    for blank in ["", "  \n "] {
        assert!(matches!(
            store.add_item_with_author_project(
                "project",
                "i-empty".into(),
                ItemKind::Papercut,
                item_content("Empty", blank),
                None,
                STAMP,
            ),
            Err(StoreError::PlanningInput(message)) if message == expected
        ));
    }
    let item = store
        .add_item_with_author_project(
            "project",
            "i-1".into(),
            ItemKind::Papercut,
            item_content("Original", "Non-empty body."),
            None,
            STAMP,
        )
        .expect("non-empty item");
    let before = store.item_with_times("project", &item.id).unwrap().unwrap();
    for blank in ["", "\t\n "] {
        assert!(matches!(
            store.edit_item(
                "project",
                &item.id,
                item_content("Wiped", blank),
                Some(before.version),
                STAMP,
            ),
            Err(StoreError::PlanningInput(message)) if message == expected
        ));
    }
    let after = store.item_with_times("project", &item.id).unwrap().unwrap();
    assert_eq!(after.version, before.version);
    assert_eq!(after.item.content, before.item.content);
}

#[test]
fn lane_versions_read_history_and_report_pruned_versions_as_not_retained() {
    let scratch = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).expect("store");
    let docs = [
        ("planner-1", 100u64, "# v1\nshort"),
        ("planner-2", 200u64, "# v2\nmedium body"),
        ("worker-1", 300u64, "# v3\nlongest body text"),
    ];
    let mut saved = Vec::new();
    for (index, (actor, at_ms, text)) in docs.iter().enumerate() {
        let lane = store
            .put_lane(
                "project",
                "delivery",
                index as u64,
                LaneDocument {
                    title: "Delivery".into(),
                    aim: "Ship".into(),
                    document: (*text).into(),
                },
                WriteAt {
                    actor,
                    at_ms: *at_ms,
                },
            )
            .expect("write lane version");
        saved.push(lane);
    }

    // Status change writes a history row without creating a new document version.
    store
        .set_lane_status(
            "project",
            "delivery",
            LaneDisposition::Done {
                note: "Wrapped".into(),
            },
            WriteAt {
                actor: "closer",
                at_ms: 400,
            },
        )
        .expect("close lane");

    for (version, expected) in saved.iter().enumerate() {
        let version = (version + 1) as u64;
        let loaded = store
            .lane_version_checked("project", "delivery", version)
            .expect("retained version");
        assert_eq!(loaded.version, expected.version);
        assert_eq!(loaded.document, expected.document);
    }

    let list = store
        .lane_versions("project", "delivery")
        .expect("version list");
    assert_eq!(list.len(), 3);
    assert_eq!(list[0].version, 3);
    assert_eq!(list[0].actor, "worker-1");
    assert_eq!(list[0].at_ms, 300);
    assert_eq!(list[0].document_bytes, docs[2].2.len());
    assert_eq!(list[1].version, 2);
    assert_eq!(list[1].actor, "planner-2");
    assert_eq!(list[1].at_ms, 200);
    assert_eq!(list[1].document_bytes, docs[1].2.len());
    assert_eq!(list[2].version, 1);
    assert_eq!(list[2].actor, "planner-1");
    assert_eq!(list[2].at_ms, 100);
    assert_eq!(list[2].document_bytes, docs[0].2.len());

    // Compact beyond the 20-version retention window so v1 is pruned.
    for version in 3..=25 {
        store
            .put_lane(
                "project",
                "delivery",
                version,
                LaneDocument {
                    title: "Delivery".into(),
                    aim: "Ship".into(),
                    document: format!("# v{}\nretained", version + 1),
                },
                WriteAt {
                    actor: "planner",
                    at_ms: 500 + version,
                },
            )
            .expect("write version");
    }
    Store::compact_planning_history(storage.database(), i64::MAX, 60 * 86_400_000)
        .expect("compact");
    assert!(matches!(
        store.lane_version_checked("project", "delivery", 1),
        Err(StoreError::LaneVersionNotRetained { ref key, version: 1 }) if key == "delivery"
    ));
    assert!(matches!(
        store.lane_version_checked("project", "missing", 1),
        Err(StoreError::PlanningMissing)
    ));
    assert!(matches!(
        store.lane_versions("project", "missing"),
        Err(StoreError::PlanningMissing)
    ));
}
