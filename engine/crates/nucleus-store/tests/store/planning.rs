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
                document: String::new(),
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
        "milestone_wakeups",
        "milestone_barriers",
        "milestone_write_receipts",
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
                document: String::new(),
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
    reason = "exercise atomic scope, membership fences and durable receipt replay"
)]
fn milestone_membership_writes_are_atomic_and_replay_at_the_original_revision() {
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
    assert!(created.milestone.barriers.is_empty());
    assert!(matches!(
        store.create_milestone("project", &qa_milestone("other", &["one"]), Some("other"), STAMP),
        Err(StoreError::MilestoneMembershipConflict { lane, milestone }) if lane == "one" && milestone == "ms"
    ));

    let attached = store
        .attach_milestone_lane("project", "ms", 1, "three", None, STAMP)
        .unwrap();
    assert_eq!(attached.milestone.revision, 2);
    assert!(
        store
            .detach_milestone_lane("project", "ms", 2, "two", " ", None, STAMP)
            .is_err()
    );
    let removed = store
        .detach_milestone_lane("project", "ms", 2, "two", "Deferred", Some("remove"), STAMP)
        .unwrap();
    assert_eq!(removed.milestone.revision, 3);
    let ended = removed
        .milestone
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
        store.detach_milestone_lane("project", "ms", 1, "one", "Different write", None, STAMP),
        Err(StoreError::MilestoneConflict { current: 3 })
    ));
    assert!(
        store
            .detach_milestone_lane(
                "project",
                "ms",
                2,
                "two",
                "Different reason",
                Some("remove"),
                STAMP
            )
            .is_err()
    );
    let cancelled = store
        .cancel_milestone("project", "ms", 3, "Superseded", None, STAMP)
        .unwrap();
    assert_eq!(cancelled.milestone.status, MilestoneStatus::Cancelled);

    drop(store);
    let mut store = Store::open(&storage).unwrap();
    let replay = store
        .create_milestone("project", &input, Some("create"), STAMP)
        .unwrap();
    assert!(replay.receipt.replayed);
    assert_eq!(replay.milestone, created.milestone);
    let replay = store
        .attach_milestone_lane("project", "ms", 1, "three", None, STAMP)
        .unwrap();
    assert!(replay.receipt.replayed);
    assert_eq!(replay.receipt.receipt_id, attached.receipt.receipt_id);
    let replay = store
        .detach_milestone_lane("project", "ms", 2, "two", "Deferred", Some("remove"), STAMP)
        .unwrap();
    assert!(replay.receipt.replayed);
    assert_eq!(replay.receipt.receipt_id, removed.receipt.receipt_id);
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
    assert_eq!(immediate.milestone.barriers.len(), 1);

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
        .attach_milestone_lane("project", "ms", 1, "two", None, stamp(20))
        .unwrap();
    assert_eq!(attached.milestone.status, MilestoneStatus::Open);
    let removed = store
        .detach_milestone_lane("project", "ms", 2, "open", "Deferred", None, stamp(30))
        .unwrap();
    assert_eq!(removed.milestone.status, MilestoneStatus::Qa);
    assert_eq!(removed.milestone.barriers.len(), 1);
    let qa = store.milestone("project", "ms").unwrap().unwrap();
    assert_eq!(qa.status, MilestoneStatus::Qa);
    for result in [
        store.attach_milestone_lane("project", "ms", qa.revision, "open", None, stamp(40)),
        store.detach_milestone_lane("project", "ms", qa.revision, "one", "Late", None, stamp(40)),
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
    assert!(waiting.barriers.is_empty());

    // Finishing the runway phase starts QA immediately in the same transaction.
    store
        .mark_current_runway_phase_done("project", "delivery", stamp(40))
        .unwrap();
    let started = store.milestone("project", "ms").unwrap().unwrap();
    assert_eq!(started.status, MilestoneStatus::Qa);
    assert_eq!(started.barriers.len(), 1);
    assert_eq!(started.current_barrier.unwrap().attempt, 1);
}

#[test]
fn lane_put_that_clears_a_done_members_runway_starts_the_barrier() {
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
                document: String::new(),
            },
            Some(&[]),
            STAMP,
        )
        .unwrap();
    let started = store.milestone("project", "ms").unwrap().unwrap();
    assert_eq!(started.status, MilestoneStatus::Qa);
    assert_eq!(started.barriers.len(), 1);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "keep one damaged and one healthy QA attempt in one reconcile fixture"
)]
fn an_unreadable_qa_task_does_not_stop_the_other_milestones() {
    use nucleus_core::{Head, Report, ReportDelivery};
    use nucleus_store::planning::{MilestoneStatus, MilestoneWakeupTransition};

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
        store
            .admit_milestone_qa_task(QaTaskAdmission {
                project: "project",
                milestone_id: milestone,
                attempt: 1,
                pin_sha: pin,
                task: &qa,
                event: &event("admitted"),
                facts: TaskAdmissionFacts::default(),
                at_ms,
            })
            .unwrap()
            .unwrap();
    }

    // Report the first attempt so that it owes a notice before its row is damaged.
    let before = store.row("qa-damaged").unwrap().unwrap();
    let mut reported = before.task.clone();
    let credential = reported
        .reserve_grouped_launch(
            &observed,
            LaunchInputs {
                scratch: None,
                thread: "qa-worker".into(),
                started_at: 40,
                input: "qa".into(),
            },
            &[9; 32],
            None,
            "grp".into(),
        )
        .unwrap();
    let instance = reported.run().unwrap().launch().instance.clone();
    reported.record_send(&instance, 41).unwrap();
    reported
        .record_report(
            &instance,
            credential.as_bytes(),
            Report::ReportReady(ReportDelivery {
                artifact: Some(store.lane("project", "qa").unwrap().unwrap().artifact()),
                headline: None,
                summary: "Green".into(),
                head: Some(head),
            }),
        )
        .unwrap();
    let mut ended = observed.clone();
    ended.host = Observed::Known(nucleus_core::Host::Current {
        instance,
        state: RunState::Ended,
    });
    reported.reconcile(&ended);
    assert_eq!(reported.phase(), Phase::ReportReady);
    save_row(&mut store, &before, &reported, &event("reported")).unwrap();
    store.reconcile_milestones_store(100, |_| true).unwrap();
    let owed = store
        .milestone("project", "damaged")
        .unwrap()
        .unwrap()
        .pending_wakeups
        .into_iter()
        .find(|wake| wake.transition == MilestoneWakeupTransition::MilestoneQaReported)
        .unwrap();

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
    assert_eq!(healthy.status, MilestoneStatus::QaFailed);
    let damaged = store.milestone("project", "damaged").unwrap().unwrap();
    assert_eq!(damaged.status, MilestoneStatus::Qa);
    assert!(store.milestone_wakeup_owed(&owed.id, 210).unwrap());
}

#[test]
fn schema_30_with_barrier_after_upgrades_cleanly_to_31() {
    use nucleus_store::planning::MilestoneStatus;
    let scratch = tempfile::tempdir().unwrap();
    let storage = fixture_storage(scratch.path());
    let mut store = Store::open(&storage).unwrap();
    for lane in ["one", "qa"] {
        milestone_lane(&mut store, lane);
    }
    let input = qa_milestone("ms", &["one"]);
    store
        .create_milestone("project", &input, Some("create"), STAMP)
        .unwrap();
    drop(store);

    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.pragma_update(None, "foreign_keys", false).unwrap();
    db.execute_batch(
        "CREATE TABLE milestones_v30 (
           project_id TEXT NOT NULL,
           id TEXT NOT NULL,
           revision INTEGER NOT NULL CHECK(revision > 0),
           title TEXT NOT NULL CHECK(length(trim(title)) > 0),
           scope TEXT NOT NULL,
           target_kind TEXT NOT NULL CHECK(target_kind IN ('milestone_qa', 'release', 'checkpoint')),
           report_lane_key TEXT,
           status TEXT NOT NULL CHECK(status IN ('open', 'qa', 'qa_failed', 'check_in', 'settled', 'cancelled')),
           outcome TEXT CHECK(outcome IS NULL OR outcome IN ('passed', 'release_approved', 'checked', 'held', 'cancelled')),
           actor TEXT NOT NULL,
           created_at INTEGER NOT NULL,
           updated_at INTEGER NOT NULL,
           settled_at INTEGER,
           barrier_after INTEGER,
           PRIMARY KEY (project_id, id),
           FOREIGN KEY (project_id, report_lane_key) REFERENCES planning_lanes(project, id)
         ) STRICT;
         INSERT INTO milestones_v30
         SELECT project_id, id, revision, title, scope, target_kind, report_lane_key,
                status, outcome, actor, created_at, updated_at, settled_at, 999999
         FROM milestones;
         DROP TABLE milestones;
         ALTER TABLE milestones_v30 RENAME TO milestones;
         PRAGMA user_version = 30;",
    )
    .unwrap();
    drop(db);

    let mut store = Store::open(&storage).unwrap();
    assert!(!store.reconcile_milestones_store(500_000, |_| true).unwrap());
    let milestone = store.milestone("project", "ms").unwrap().unwrap();
    assert_eq!(milestone.status, MilestoneStatus::Open);
    assert_eq!(milestone.members.len(), 1);
    assert!(milestone.barriers.is_empty());
    let replay = store
        .create_milestone("project", &input, Some("create"), STAMP)
        .unwrap();
    assert!(replay.receipt.replayed);
    assert_eq!(replay.milestone.status, MilestoneStatus::Open);
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    let has_barrier_after: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('milestones') WHERE name = 'barrier_after')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!has_barrier_after);
    assert!(
        db.prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query([])
            .unwrap()
            .next()
            .unwrap()
            .is_none()
    );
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
            MilestoneWakeupTransition, Plan, PlanLane, RunwayItemDefinition, RunwayItemInput,
            RunwayItemKind,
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

    // A runway lane starts with a pending phase, and lane-a is marked done.
    store
        .replace_lane_runway(
            "project",
            "lane-seq",
            &[RunwayItemInput {
                id: None,
                definition: RunwayItemDefinition {
                    title: "Seed phase".into(),
                    kind: RunwayItemKind::Phase {
                        intent: "Finish the seed phase".into(),
                    },
                },
            }],
            STAMP,
        )
        .unwrap();
    store.activate_lane_runway("project", "lane-seq").unwrap();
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
    // Setting lane-seq status to done while its runway has a pending phase does NOT count as complete.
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
                target_kind: MilestoneTargetKind::Release,
                report_lane_key: Some("qa".into()),
                lanes: vec!["lane-a".into(), "lane-b".into(), "lane-seq".into()],
            },
            Some("req-ms-qa"),
            STAMP,
        )
        .unwrap()
        .milestone;
    assert_eq!(ms.revision, 1);

    assert_eq!(ms.status, MilestoneStatus::Open);
    assert_eq!(ms.waiting_state, Some(MilestoneWaitingState::OpenMembers));
    assert!(ms.current_barrier.is_none());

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

    // Finishing the last runway phase on a done member starts the barrier immediately.
    store
        .mark_current_runway_phase_done("project", "lane-seq", STAMP)
        .unwrap();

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
            .admit_milestone_qa_task(QaTaskAdmission {
                project: "project",
                milestone_id: "ms-qa",
                attempt: 2,
                pin_sha: pin,
                task: &qa_task,
                event: &EventDraft {
                    at: 200,
                    kind: "admitted".into(),
                    detail: "Nucleus".into(),
                },
                facts: TaskAdmissionFacts::default(),
                at_ms: 200,
            })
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

    // Reopening a member recovers failed QA and settles the failure wake.
    store
        .set_lane_status("project", "lane-a", LaneDisposition::Open, STAMP)
        .unwrap();
    let open = store.milestone("project", "ms-qa").unwrap().unwrap();
    assert_eq!(open.status, MilestoneStatus::Open);
    assert!(open.pending_wakeups.is_empty());
    done_milestone_lane(&mut store, "lane-a", STAMP);
    let act3 = store.milestone("project", "ms-qa").unwrap().unwrap();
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
            .admit_milestone_qa_task(QaTaskAdmission {
                project: "project",
                milestone_id: "ms-qa",
                attempt: 3,
                pin_sha: pin,
                task: &qa_task3,
                event: &EventDraft {
                    at: 300,
                    kind: "admitted".into(),
                    detail: "Nucleus".into(),
                },
                facts: TaskAdmissionFacts::default(),
                at_ms: 300,
            })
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

    // Close release milestone after operator approval -> settled + milestone_settled wakeup.
    let closed = store
        .close_milestone(
            "project",
            "ms-qa",
            ms.revision,
            &CloseMilestoneInput {
                outcome: MilestoneCloseOutcome::ReleaseApproved,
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
                outcome: MilestoneCloseOutcome::Held,
                reason: "Too late".into(),
                relayed: None,
            },
            None,
            STAMP,
        ),
        Err(StoreError::MilestoneStaleAttempt { .. })
    ));
}

#[test]
fn schema_23_upgrades_to_24_preserving_milestones_and_enabling_barriers() {
    use nucleus_store::planning::{CreateMilestoneInput, MilestoneStatus, MilestoneTargetKind};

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
        store
            .create_milestone(
                "project",
                &CreateMilestoneInput {
                    id: Some("ms-v23".into()),
                    title: "Pre-upgrade QA".into(),
                    scope: "Check v23 upgrade".into(),
                    target_kind: MilestoneTargetKind::MilestoneQa,
                    report_lane_key: Some("delivery".into()),
                    lanes: vec!["delivery".into()],
                },
                Some("v23-create"),
                STAMP,
            )
            .unwrap();
    }

    // Downgrade schema shape back to v23: drop v24 barrier/wakeup tables and restore v23 write receipts CHECK.
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    // Schema 23 still carried the Spec 074 sequence tables, which the upgrade reshapes before schema 29 drops them.
    db.execute_batch(include_str!("../../src/planning/legacy/sequence.sql"))
        .unwrap();
    db.execute_batch(include_str!("../../src/planning/legacy/sequence_steps.sql"))
        .unwrap();
    db.execute_batch(include_str!(
        "../../src/planning/legacy/sequence_execution.sql"
    ))
    .unwrap();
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
    let qa = upgraded.milestone("project", "ms-v23").unwrap().unwrap();
    assert_eq!(qa.status, MilestoneStatus::Qa);
    assert_eq!(qa.barriers.len(), 1);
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
        store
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
            .admit_milestone_qa_task(QaTaskAdmission {
                project: "project",
                milestone_id: "round-10",
                attempt: 1,
                pin_sha: pin,
                task: &qa_task,
                event: &EventDraft {
                    at: 100,
                    kind: "admitted".into(),
                    detail: "Nucleus".into(),
                },
                facts: TaskAdmissionFacts::default(),
                at_ms: 100,
            })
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
            .admit_milestone_qa_task(QaTaskAdmission {
                project: "other-project",
                milestone_id: "round-10",
                attempt: 1,
                pin_sha: pin,
                task: &other_task,
                event: &EventDraft {
                    at: 105,
                    kind: "admitted".into(),
                    detail: "Nucleus".into(),
                },
                facts: TaskAdmissionFacts::default(),
                at_ms: 105,
            })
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
    store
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
        .admit_milestone_qa_task(QaTaskAdmission {
            project: "project",
            milestone_id: "ms-edge",
            attempt: 1,
            pin_sha: pin,
            task: &qa1,
            event: &EventDraft {
                at: 100,
                kind: "admitted".into(),
                detail: "Nucleus".into(),
            },
            facts: TaskAdmissionFacts::default(),
            at_ms: 100,
        })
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
        .admit_milestone_qa_task(QaTaskAdmission {
            project: "project",
            milestone_id: "ms-edge",
            attempt: 2,
            pin_sha: pin,
            task: &qa2,
            event: &EventDraft {
                at: 200,
                kind: "admitted".into(),
                detail: "Nucleus".into(),
            },
            facts: TaskAdmissionFacts::default(),
            at_ms: 200,
        })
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
        .project_removal_preview(&settings, "project", |_| false)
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
            |_| false,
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
        Err(StoreError::PlanningInput)
    ));
}
