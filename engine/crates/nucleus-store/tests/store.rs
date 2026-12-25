use std::{collections::BTreeMap, path::Path};

use nucleus_core::{
    Action, Authority, CheckState, Command, Entry, Forge, Host, Identity, LaunchInputs,
    Observation, Observed, Phase, PullRequest, Role, RunState, Task, Workspace,
    profiles::{
        Candidate, Capability, LaunchPolicy, Profile, Provider, RotationCounts, UsageLevel, Weight,
        decide_profile_launch, decide_weighted_launch,
    },
};
use nucleus_store::{
    AllowanceObservation, DependencyEdit, EngineSettings, EngineStorage, EventDraft, SettingsFile,
    StorageError, Store, StoreError, SubscriptionPause, TaskAdmissionFacts, TaskRow,
};

use rusqlite::Connection;

#[path = "store/numbers.rs"]
mod numbers;
#[path = "store/planning.rs"]
mod planning;
#[path = "store/runway.rs"]
mod runway;
#[path = "store/tells.rs"]
mod tells;

/// A save that charges no allowance time.
const IDLE: AllowanceObservation = AllowanceObservation {
    elapsed_ms: 0,
    charging: false,
    extension: None,
};

fn publish(file: &SettingsFile, settings: &EngineSettings) -> Result<(), StorageError> {
    file.configure(&file.read()?, |current| current.clone_from(settings))
}

fn stored(store: &Store, id: &str) -> Result<Option<Task>, StoreError> {
    Ok(store.row(id)?.map(|row| row.task))
}

fn save_row(
    store: &mut Store,
    expected: &TaskRow,
    task: &Task,
    event: &EventDraft,
) -> Result<i64, StoreError> {
    store.save_accounted(expected, task, event, None, IDLE, false)
}

fn save_launch(
    store: &mut Store,
    expected: &TaskRow,
    task: &Task,
    event: &EventDraft,
    group: &str,
) -> Result<i64, StoreError> {
    store.save_accounted(expected, task, event, Some(group), IDLE, false)
}

fn pause(store: &Store, group: &str, until_ms: u64, now_ms: u64) -> Result<(), StoreError> {
    let pause = SubscriptionPause {
        until_ms,
        fallback: false,
    };
    store.set_subscription_pause(group, pause, now_ms)?;
    Ok(())
}

fn template_cache_root() -> std::path::PathBuf {
    use sha2::{Digest, Sha256};

    let exe = std::env::current_exe().expect("current test binary");
    let meta = std::fs::metadata(&exe).expect("test binary metadata");
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let mut hasher = Sha256::new();
    hasher.update(exe.as_os_str().as_encoded_bytes());
    hasher.update(meta.len().to_le_bytes());
    hasher.update(modified.to_le_bytes());
    let build_id = hex::encode(&hasher.finalize()[..6]);
    let scope = std::env::var("NEXTEST_RUN_ID")
        .ok()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| format!("pid-{}", std::process::id()));
    std::env::temp_dir().join(format!("nucleus-fixture-templates-{scope}-{build_id}"))
}

fn fixture_storage(home: &Path) -> EngineStorage {
    static ENGINE_JSON: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    nucleus_core::enable_test_fsync_elision!();
    let engine_json = ENGINE_JSON.get_or_init(|| {
        let base = template_cache_root();
        let cached = base.join("store-engine.json");
        if let Ok(bytes) = std::fs::read(&cached) {
            return bytes;
        }
        std::fs::create_dir_all(&base).expect("create template cache root");
        let template = tempfile::tempdir().expect("template settings dir");
        let settings = SettingsFile::open(&template.path().canonicalize().unwrap())
            .expect("open template settings");
        publish(
            &settings,
            &EngineSettings {
                enabled: true,
                ..EngineSettings::default()
            },
        )
        .expect("save template settings");
        let bytes =
            std::fs::read(template.path().join("state/engine.json")).expect("read template engine");
        if let Ok(mut staging) = tempfile::NamedTempFile::new_in(&base) {
            use std::io::Write;
            if staging.write_all(&bytes).is_ok() {
                let _ = staging.persist_noclobber(&cached);
            }
        }
        bytes
    });
    let home = home.canonicalize().expect("canonical fixture home");
    let state_dir = home.join("state");
    std::fs::create_dir_all(&state_dir).expect("prepare fixture state directory");
    std::fs::write(state_dir.join("engine.json"), engine_json).expect("write fixture engine");
    let settings = SettingsFile::open(&home).expect("open fixture settings");
    let storage = settings.storage().expect("resolve fixture storage");
    storage
        .database()
        .ensure()
        .expect("prepare fixture database directory");
    storage
}

#[test]
fn issued_reply_handles_resolve_in_both_forms_until_they_expire() {
    use nucleus_core::QuestionDelivery;
    use nucleus_store::{TellDispatch, TellRows, TellSubmission};
    const WEEK_MS: i64 = 7 * 24 * 3_600_000;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(&fixture_storage(home.path())).unwrap();
    for (id, handle) in [
        ("message-short", "r6e39f1a"),
        ("message-long", "nreply_legacy"),
    ] {
        let submission = TellSubmission {
            key: id,
            sender: "sender",
            from_project: "origin",
            direct: None,
            reply_to: None,
            text: "Hello",
            recorded_at: 100,
            no_live_planners: &[],
        };
        store
            .record_tell(&submission, &[(format!("target-{id}"), id.into())])
            .unwrap();
        store
            .settle_tells(
                TellRows::Receipt(id),
                TellDispatch::Send {
                    notice: QuestionDelivery {
                        thread: "recipient".into(),
                        command: id.into(),
                        payload: String::new(),
                        last_send_at_ms: None,
                    },
                    handle: handle.into(),
                },
                100,
            )
            .unwrap();
    }
    for handle in ["r6e39f1a", "nreply_legacy"] {
        assert!(store.tell_reply_handle_issued(handle).unwrap());
        assert_eq!(
            store
                .tell_reply_route(handle, "recipient", 101)
                .unwrap()
                .map(|(_, sender)| sender),
            Some("sender".into())
        );
        assert!(
            store
                .tell_reply_route(handle, "someone-else", 101)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .tell_reply_route(handle, "recipient", 100 + WEEK_MS)
                .unwrap()
                .is_none()
        );
    }
    assert!(!store.tell_reply_handle_issued("r00000000").unwrap());
}

#[test]
fn rejected_and_unsent_tells_keep_and_grow_backoff_until_accepted() {
    use nucleus_core::QuestionDelivery;
    use nucleus_store::{TellDispatch, TellRows, TellState, TellSubmission};

    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(&fixture_storage(home.path())).unwrap();
    let submission = TellSubmission {
        key: "tell-backoff",
        sender: "sender",
        from_project: "origin",
        direct: None,
        reply_to: None,
        text: "Hello",
        recorded_at: 1_000,
        no_live_planners: &[],
    };
    store
        .record_tell(&submission, &[("target".into(), "tell-1".into())])
        .unwrap();

    let notice = |command: &str| QuestionDelivery {
        thread: "recipient".into(),
        command: command.into(),
        payload: String::new(),
        last_send_at_ms: Some(1_000),
    };

    // Repeated Send -> Retry grows backoff: 5s -> 10s -> 20s -> 40s.
    let mut now = 1_000;
    for (attempt, expected_delay) in [(1, 5_000), (2, 10_000), (3, 20_000), (4, 40_000)] {
        store
            .settle_tells(
                TellRows::Receipt("tell-1"),
                TellDispatch::Send {
                    notice: notice(&format!("cmd-{attempt}")),
                    handle: format!("nreply_{attempt}"),
                },
                now,
            )
            .unwrap();
        store
            .settle_tells(TellRows::Receipt("tell-1"), TellDispatch::Retry, now)
            .unwrap();
        let row = &store.tell_batch("tell-backoff").unwrap()[0];
        assert!(matches!(row.state, TellState::Pending));
        assert_eq!(row.retry_at, Some(now + expected_delay));
        now += expected_delay;
    }

    // Advance(InFlight) -> Retry (the planner launch path) also preserves and grows backoff: 80s.
    store
        .settle_tells(
            TellRows::Receipt("tell-1"),
            TellDispatch::Advance(TellState::InFlight(notice("assess-launch-1"))),
            now,
        )
        .unwrap();
    store
        .settle_tells(TellRows::Receipt("tell-1"), TellDispatch::Retry, now)
        .unwrap();
    let row = &store.tell_batch("tell-backoff").unwrap()[0];
    assert!(matches!(row.state, TellState::Pending));
    assert_eq!(row.retry_at, Some(now + 80_000));
    now += 80_000;

    // A confirmed Accepted transition resets backoff to 5s.
    let accepted = notice("cmd-accepted");
    store
        .settle_tells(
            TellRows::Receipt("tell-1"),
            TellDispatch::Advance(TellState::Accepted(accepted)),
            now,
        )
        .unwrap();
    store
        .settle_tells(TellRows::Receipt("tell-1"), TellDispatch::Defer, now)
        .unwrap();
    let row = &store.tell_batch("tell-backoff").unwrap()[0];
    assert_eq!(row.retry_at, Some(now + 5_000));
}

fn task(id: &str, reference: &str) -> Task {
    Task::new(
        Identity {
            id: id.into(),
            reference: reference.into(),
            repository: "example/fixture".into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        "Add a greeting".into(),
        None,
    )
}

fn event(kind: &str) -> EventDraft {
    EventDraft {
        at: 1,
        kind: kind.into(),
        detail: kind.into(),
    }
}

fn row(store: &Store, id: &str) -> TaskRow {
    store.row(id).expect("read row").expect("versioned row")
}

fn observation() -> Observation {
    Observation {
        host: Observed::Unknown,
        forge: Observed::Unknown,
        workspace: Observed::Known(Workspace::Absent),
    }
}

#[test]
fn merge_receipt_replay_uses_the_answer_event_time() {
    use nucleus_store::{MergeBlock, MergeClaim};
    use serde_json::json;

    const ID: &str = "fixture";
    const URL: &str = "https://github.com/example/fixture/pull/1";
    let head = "a".repeat(40).parse().unwrap();
    let commit = "c".repeat(40).parse().unwrap();
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let mut store = Store::open(&storage).unwrap();
    store
        .create_with_facts(
            &task(ID, ID),
            &event("admitted"),
            TaskAdmissionFacts::default(),
        )
        .unwrap();

    // A deferred reply left a previous write unanswered. Spacing follows the last PUT.
    let mut detail = json!({
        "pullUrl": URL, "head": head, "base": head,
        "unanswered": 1, "lastAttemptMs": 1_000,
    });
    store
        .record_task_effect(
            ID,
            &EventDraft {
                at: 61_000,
                kind: "merge_attempt".into(),
                detail: detail.to_string(),
            },
        )
        .unwrap();
    let unanswered = store.merge_attempts(ID, URL, &head).unwrap().unwrap();
    assert_eq!(
        unanswered.block(Some(&head), 60_999),
        Some(MergeBlock::NotDue)
    );
    assert_eq!(unanswered.block(Some(&head), 61_000), None);

    // The positive answer arrives more than a minute after its claimed PUT.
    detail["unanswered"] = json!(0);
    detail["lastAttemptMs"] = json!(61_000);
    detail["receipt"] = json!(commit);
    store
        .record_task_effect(
            ID,
            &EventDraft {
                at: 131_000,
                kind: "merge_attempt".into(),
                detail: detail.to_string(),
            },
        )
        .unwrap();
    drop(store);
    let mut store = Store::open(&storage).unwrap();
    let receipt = store.merge_attempts(ID, URL, &head).unwrap().unwrap();
    assert_eq!(serde_json::to_value(&receipt).unwrap(), detail);
    for (now_ms, expected) in [
        (131_000, MergeBlock::NotDue),
        (190_999, MergeBlock::NotDue),
        (191_000, MergeBlock::ReceiptContradicted { commit }),
    ] {
        assert_eq!(
            store
                .claim_merge_attempt(ID, receipt.binding.clone(), now_ms)
                .unwrap(),
            MergeClaim::Blocked(expected)
        );
    }

    for (question, clears) in [
        ("merge_unanswered", false),
        ("merge_receipt_contradicted", true),
    ] {
        let detail = json!({"pullUrl": URL, "head": head, "question": question});
        store
            .record_task_effect(
                ID,
                &EventDraft {
                    at: 191_001,
                    kind: "merge_retry_authorized".into(),
                    detail: detail.to_string(),
                },
            )
            .unwrap();
        assert_eq!(
            store.merge_attempts(ID, URL, &head).unwrap().is_none(),
            clears
        );
    }
    assert!(matches!(
        store
            .claim_merge_attempt(ID, receipt.binding, 191_002)
            .unwrap(),
        MergeClaim::Claimed(_)
    ));
}

#[test]
fn board_activity_keeps_the_work_time_after_done_housekeeping() {
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let mut store = Store::open(&storage).unwrap();
    store
        .create_with_facts(
            &task("closed", "closed"),
            &event("admitted"),
            TaskAdmissionFacts::default(),
        )
        .unwrap();
    for (at, kind) in (2..).zip([
        "entered_done",
        "role_archive_progress",
        "role_threads_archived",
        "closed_checkout_removed",
        "worktree_pruned",
        "host_observation_incomplete",
        "run_routing_observed",
        "allowance_wait_cleared",
        "task_title_set",
        "row_snoozed",
        "telemetry_stage",
        "project_removed",
    ]) {
        store
            .record_task_effect("closed", &EventDraft { at, ..event(kind) })
            .unwrap();
    }
    assert_eq!(store.board_times("closed").unwrap().latest_event, Some(2));
}

#[test]
fn claiming_a_task_effect_twice_preserves_the_first_board_timestamp() {
    let home = tempfile::tempdir().expect("fixture volume");
    let storage = fixture_storage(home.path());
    let version = {
        let mut store = Store::open(&storage).expect("open before failure");
        let version = store
            .create_with_facts(
                &task("fixture", "fixture"),
                &event("admitted"),
                TaskAdmissionFacts::default(),
            )
            .expect("admit");
        let mut receipt = event("native_turn_failed");
        receipt.at += 1;
        receipt.detail = serde_json::json!({
            "version":version,"session":"before-restart","command":"hold-3",
        })
        .to_string();
        let sequence = store
            .claim_task_effect("fixture", &receipt, true)
            .expect("claim")
            .expect("new event");
        assert_eq!(
            store.history("fixture", None, 1).unwrap()[0].sequence,
            sequence
        );
        let entered_at = u64::try_from(receipt.at).unwrap();
        let times = store.board_times("fixture").unwrap();
        assert_eq!(times.since, Some(entered_at));
        assert_eq!(times.admitted, Some(entered_at - 1));
        assert_eq!(times.latest_event, times.admitted);
        receipt.at += 1;
        assert_eq!(
            store
                .claim_task_effect("fixture", &receipt, true)
                .expect("duplicate"),
            None
        );
        assert_eq!(
            store.board_times("fixture").unwrap().since,
            Some(entered_at)
        );
        version
    };
    let store = Store::open(&storage).expect("reopen");
    assert_eq!(row(&store, "fixture").version, version);
}

#[test]
fn inbox_ui_messages_cannot_repeat_their_open_across_restarts() {
    let home = tempfile::tempdir().expect("fixture volume");
    let storage = fixture_storage(home.path());
    let mut store = Store::open(&storage).expect("before restart");
    assert!(
        store
            .claim_inbox_message("fixture-ui-1", 1)
            .expect("first message")
    );
    drop(store);
    let mut store = Store::open(&storage).expect("after restart");
    assert!(
        !store
            .claim_inbox_message("fixture-ui-1", 2)
            .expect("old message")
    );
    assert!(
        store
            .claim_inbox_message("fixture-ui-2", 3)
            .expect("new message")
    );
}

#[test]
fn provider_pauses_survive_reopen_and_expire_at_the_deadline() {
    let home = tempfile::tempdir().expect("fixture volume");
    let storage = fixture_storage(home.path());
    {
        let store = Store::open(&storage).expect("open before pause");
        pause(&store, "shared", 5_000, 1_000).expect("first limit");
        pause(&store, "shared", 6_000, 2_000).expect("later deadline");
        pause(&store, "shared", 5_500, 3_000).expect("shorter deadline");
        pause(&store, "stale", 4_000, 4_000).expect("expired input");
    }
    let store = Store::open(&storage).expect("reopen after limits");
    assert_eq!(
        store.active_provider_pauses(5_999).expect("still paused"),
        [("shared".into(), 6_000)].into()
    );
    assert!(
        store
            .active_provider_pauses(6_000)
            .expect("at deadline")
            .is_empty()
    );
    assert_eq!(
        store.provider_pause("shared", 6_000).expect("expired"),
        None
    );
}

#[test]
fn the_displayed_fallback_can_be_cleared_after_reopen() {
    use nucleus_store::SubscriptionPause;
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let estimate = SubscriptionPause {
        until_ms: 80_000,
        fallback: true,
    };
    let store = Store::open(&storage).unwrap();
    assert!(store.set_subscription_pause("group", estimate, 5).unwrap());
    drop(store);
    let store = Store::open(&storage).unwrap();
    assert_eq!(
        store.subscription_pause("group", 5).unwrap(),
        Some(estimate)
    );
    assert_eq!(store.fallback_pause_groups(5).unwrap(), ["group"]);
    assert!(!store.clear_subscription_pause("group", 60_000).unwrap());
    pause(&store, "group", 70_000, 6).unwrap();
    assert!(!store.set_subscription_pause("group", estimate, 7).unwrap());
    assert!(!store.clear_subscription_pause("group", 80_000).unwrap());
    assert!(store.fallback_pause_groups(7).unwrap().is_empty());
    assert!(
        store
            .set_subscription_pause("group", estimate, 70_000)
            .unwrap()
    );
    assert!(store.clear_subscription_pause("group", 80_000).unwrap());
    assert_eq!(store.provider_pause("group", 70_000).unwrap(), None);
}

#[test]
fn a_reported_pause_can_only_be_cleared_at_the_displayed_deadline() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::open(&fixture_storage(home.path())).unwrap();
    pause(&store, "group", 70_000, 5).unwrap();
    assert!(store.fallback_pause_groups(5).unwrap().is_empty());
    assert!(!store.clear_subscription_pause("group", 80_000).unwrap());
    assert_eq!(store.provider_pause("group", 5).unwrap(), Some(70_000));
    assert!(store.clear_subscription_pause("group", 70_000).unwrap());
    assert_eq!(store.provider_pause("group", 5).unwrap(), None);
    assert!(!store.clear_subscription_pause("group", 70_000).unwrap());
}

#[test]
fn a_stale_writer_cannot_change_state_or_append_history() {
    let root = tempfile::tempdir().expect("scratch directory");
    let storage = fixture_storage(root.path());
    let mut first = Store::open(&storage).expect("open");
    let mut second = Store::open(&storage).expect("open another connection");
    let initial = task("1", "fixture#1");
    first
        .create_with_facts(&initial, &event("accepted"), TaskAdmissionFacts::default())
        .expect("admit");
    assert!(
        first
            .create_with_facts(
                &task("2", "fixture#1"),
                &event("duplicate"),
                TaskAdmissionFacts::default()
            )
            .is_err()
    );
    let prior = row(&second, "1");
    let mut working = initial.clone();
    assert_eq!(
        working.reconcile(&observation()),
        Action::Advance(Phase::Working)
    );
    save_row(&mut first, &prior, &working, &event("working")).expect("save");
    assert!(matches!(
        save_row(&mut second, &prior, &initial, &event("stale")),
        Err(StoreError::StaleTask)
    ));
    assert_eq!(stored(&second, "1").expect("read"), Some(working.clone()));
    assert_eq!(stored(&second, "2").expect("read absent"), None);
    let newest = second.history("1", None, 1).expect("latest event");
    assert_eq!(newest[0].content.kind, "phase_transition");
    assert_eq!(newest[0].content.at, event("working").at);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&newest[0].content.detail).unwrap(),
        serde_json::json!({"from":"queued", "to":"working"})
    );
    let older = first
        .history("1", Some(newest[0].sequence), 5)
        .expect("history before cursor");
    assert_eq!(older.len(), 2);
    assert_eq!(older[0].content.kind, "working");
    assert_eq!(older[1].content.kind, "accepted");
    drop(first);
    drop(second);
    let reopened = Store::open(&storage).expect("reopen older and new rows");
    assert_eq!(stored(&reopened, "1").unwrap(), Some(working));
    assert_eq!(reopened.lifecycle_events("1").unwrap().len(), 1);
}

#[test]
fn a_row_that_returns_to_the_same_task_still_invalidates_old_decisions() {
    let root = tempfile::tempdir().expect("scratch directory");
    let storage = fixture_storage(root.path());
    let mut store = Store::open(&storage).expect("open store");
    let initial = task("1", "fixture#1");
    store
        .create_with_facts(&initial, &event("admitted"), TaskAdmissionFacts::default())
        .expect("admit");
    let stale = store.row("1").expect("row").expect("versioned row");
    let mut working = initial.clone();
    let _ = working.reconcile(&observation());
    let next = save_row(&mut store, &stale, &working, &event("working")).expect("advance");
    let current = store.row("1").expect("row").expect("advanced row");
    assert_eq!(current.version, next);
    save_row(&mut store, &current, &initial, &event("moved back")).expect("move back");
    assert!(matches!(
        save_row(&mut store, &stale, &working, &event("stale")),
        Err(StoreError::StaleTask)
    ));
    assert_eq!(stored(&store, "1").expect("read row"), Some(initial));
    let transitions = store.lifecycle_events("1").unwrap();
    let details: Vec<serde_json::Value> = transitions
        .iter()
        .map(|entry| serde_json::from_str(&entry.content.detail).unwrap())
        .collect();
    assert_eq!(
        details,
        [
            serde_json::json!({"from":"queued", "to":"working"}),
            serde_json::json!({"from":"working", "to":"queued"})
        ]
    );
}

#[test]
fn cancellation_frees_slots_while_the_revoked_run_stays_bound() {
    let root = tempfile::tempdir().expect("scratch directory");
    let storage = fixture_storage(root.path());
    let mut task = task("1", "fixture#1");
    let scratch = root.path().join("r/abcdef001122");
    let observation = observation();
    task.reconcile(&observation);
    task.reserve_grouped_launch(
        &observation,
        LaunchInputs {
            scratch: Some(scratch.clone()),
            thread: "worker".into(),
            started_at: 1,
            input: "first launch".into(),
        },
        &[7; 32],
        None,
        "fixture-group".into(),
    )
    .expect("reserve");
    let mut store = Store::open(&storage).expect("open");
    store
        .create_with_facts(&task, &event("launched"), TaskAdmissionFacts::default())
        .expect("admit");
    let before = row(&store, "1");
    assert_eq!(
        before.task.run().unwrap().launch().scratch.as_deref(),
        Some(scratch.as_path())
    );
    assert_eq!(store.occupied_slots("other").expect("unsent run").total, 0);
    let instance = task.run().expect("prepared run").launch().instance.clone();
    task.record_send(&instance, 1).expect("record dispatch");
    save_row(&mut store, &before, &task, &event("sent")).expect("save send marker");
    assert_eq!(store.occupied_slots("other").expect("sent run").total, 1);
    assert_eq!(
        store.occupied_slots("1").expect("own slot excluded").total,
        0
    );
    let before = row(&store, "1");
    task.command(
        Command::Cancel,
        &Authority::Operator {
            actor: "fixture".into(),
        },
        &observation,
    )
    .expect("cancel");
    save_row(&mut store, &before, &task, &event("cancelled")).expect("save");
    drop(store);

    let mut store = Store::open(&storage).expect("reopen");
    assert_eq!(
        store.active_ids(None, 1).expect("first page"),
        [nucleus_store::TaskSeed {
            id: "1".into(),
            admission_order: None,
            closeout: true,
            queue_priority: nucleus_core::QueuePriority::Normal,
            weight: nucleus_core::profiles::TaskWeight::Normal,
        }]
    );
    assert!(
        store
            .active_ids(Some("1"), 1)
            .expect("after cursor")
            .is_empty()
    );
    let before = row(&store, "1");
    assert_eq!(before.task.phase(), Phase::Cancelled);
    assert!(before.task.run().unwrap().last_send_at_ms().is_some());
    assert_eq!(store.occupied_slots("other").unwrap().total, 0);
    assert_eq!(
        store
            .occupied_project_slots("other", &[task.identity().repository.clone()])
            .unwrap(),
        0
    );
    let settled = Observation {
        host: Observed::Known(Host::Current {
            instance: task.run().expect("revoked run").launch().instance.clone(),
            state: RunState::Ended,
        }),
        ..observation
    };
    assert_eq!(task.reconcile(&settled), Action::Advance(Phase::Cancelled));
    save_row(&mut store, &before, &task, &event("stopped")).expect("save");
    assert_eq!(stored(&store, "1").expect("stored task"), Some(task));
    assert!(store.active_ids(None, 1).expect("active").is_empty());
    assert_eq!(store.occupied_slots("other").expect("settled run").total, 0);
}

#[test]
fn an_unrelated_database_is_never_initialized_as_engine_state() {
    let root = tempfile::tempdir().expect("scratch directory");
    let storage = fixture_storage(root.path());
    let db = storage.database().path().join("engine.sqlite");
    let other = Connection::open(&db).expect("open unrelated file");
    other
        .execute_batch("CREATE TABLE unrelated (value TEXT);")
        .expect("create unrelated table");
    assert!(matches!(
        Store::open(&storage),
        Err(StoreError::Incompatible {
            application: 0,
            version: 0
        })
    ));
    let count: i64 = other
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table'",
            [],
            |row| row.get(0),
        )
        .expect("inspect schema");
    assert_eq!(count, 1);
}

#[test]
fn title_receipts_keep_the_same_request_across_restart_and_retry() {
    let root = tempfile::tempdir().expect("scratch directory");
    let storage = fixture_storage(root.path());
    let mut store = Store::open(&storage).expect("open");
    store
        .create_with_facts(
            &task("1", "fixture#1"),
            &event("admitted"),
            TaskAdmissionFacts::default(),
        )
        .expect("admit");
    assert!(
        store
            .desire_title("1", "thread", "Working")
            .expect("new title")
    );
    let first = store
        .pending_title("thread")
        .expect("pending")
        .expect("desired");
    assert!(store.defer_title(&first, 100).expect("begin send"));
    drop(store);

    let store = Store::open(&storage).expect("restart");
    let retry = store
        .pending_title("thread")
        .expect("pending")
        .expect("retry");
    assert_eq!(retry.generation, first.generation);
    assert_eq!(retry.retry_at, 5_100);
    assert!(store.defer_title(&retry, retry.retry_at).expect("retry"));
    assert_eq!(
        store
            .pending_title("thread")
            .expect("pending")
            .expect("backoff")
            .retry_at,
        15_100
    );
    assert!(
        store
            .desire_title("1", "thread", "Reviewing")
            .expect("phase changed")
    );
    store.confirm_title(&retry).expect("late receipt");
    let next = store
        .pending_title("thread")
        .expect("pending")
        .expect("new intent");
    assert_eq!(next.generation, first.generation + 1);
    assert_eq!(next.retry_at, 0);
    assert!(
        !store
            .desire_title("1", "thread", "Reviewing")
            .expect("same desired title")
    );
    store.confirm_title(&next).expect("settled title");
    assert!(store.pending_title("thread").expect("pending").is_none());

    store
        .desire_title("1", "thread", "Waiting for capacity")
        .expect("new wait");
    let uncertain = store
        .pending_title("thread")
        .expect("pending")
        .expect("wait intent");
    store.defer_title(&uncertain, 0).expect("attempted rename");
    store
        .desire_title("1", "thread", "Reviewing")
        .expect("wait cleared");
    let restored = store
        .pending_title("thread")
        .expect("pending")
        .expect("a possibly delivered rename needs correcting");
    assert_eq!(restored.generation, uncertain.generation + 1);
}

#[test]
fn title_redesire_keeps_command_id_and_preserves_newer_generations() {
    let root = tempfile::tempdir().expect("scratch directory");
    let storage = fixture_storage(root.path());
    let mut store = Store::open(&storage).expect("open");
    store
        .create_with_facts(
            &task("1", "fixture#1"),
            &event("admitted"),
            TaskAdmissionFacts::default(),
        )
        .expect("admit");
    assert!(
        store
            .desire_title("1", "thread", "Reviewing")
            .expect("initial title")
    );
    let first = store
        .pending_title("thread")
        .expect("pending")
        .expect("row");

    // Re-desiring while pending must not reset backoff or clear anything.
    assert!(!store.redesire_title(&first).expect("pending no-op"));
    store.confirm_title(&first).expect("confirm first");
    assert!(store.pending_title("thread").expect("pending").is_none());

    // A stale shell re-desires the confirmed receipt under the same command generation.
    assert!(store.redesire_title(&first).expect("re-desire confirmed"));
    let reopened = store
        .pending_title("thread")
        .expect("pending")
        .expect("reopened");
    assert_eq!(reopened.generation, first.generation);
    assert_eq!(reopened.retry_at, 0);
    assert_eq!(reopened.desired, "Reviewing");

    // Advancing to a newer generation preserves it against older confirm/defer/redesire receipts.
    assert!(
        store
            .desire_title("1", "thread", "Closing")
            .expect("newer desire")
    );
    let newer = store
        .pending_title("thread")
        .expect("pending")
        .expect("newer");
    assert_eq!(newer.generation, first.generation + 1);
    store
        .confirm_title(&reopened)
        .expect("stale confirm ignored");
    assert!(
        !store
            .defer_title(&reopened, 500)
            .expect("stale defer ignored")
    );
    assert!(
        !store
            .redesire_title(&reopened)
            .expect("stale redesire ignored")
    );
    let still_newer = store
        .pending_title("thread")
        .expect("pending")
        .expect("newer preserved");
    assert_eq!(still_newer.generation, newer.generation);
    assert_eq!(still_newer.retry_at, 0);
    assert_eq!(still_newer.desired, "Closing");

    // Confirming and re-desiring also preserve Inbox generations.
    store
        .desire_inbox_title("inbox", "All quiet")
        .expect("inbox title");
    let inbox_first = store
        .pending_inbox_title("inbox")
        .expect("pending inbox")
        .expect("inbox receipt");
    store.confirm_title(&inbox_first).expect("confirm inbox");
    assert!(store.redesire_title(&inbox_first).expect("redesire inbox"));
    let inbox_reopened = store
        .pending_inbox_title("inbox")
        .expect("pending inbox")
        .expect("reopened inbox");
    assert_eq!(inbox_reopened.generation, inbox_first.generation);
    store
        .desire_inbox_title("inbox", "1 task running")
        .expect("newer inbox title");
    assert!(
        !store
            .redesire_title(&inbox_reopened)
            .expect("stale inbox redesire")
    );
    assert_eq!(
        store
            .pending_inbox_title("inbox")
            .expect("pending inbox")
            .expect("newer inbox preserved")
            .generation,
        inbox_first.generation + 1
    );
}

#[test]
fn a_new_work_instruction_persists_across_reopen() {
    let root = tempfile::tempdir().expect("scratch directory");
    let storage = fixture_storage(root.path());
    let mut store = Store::open(&storage).expect("fixture store");
    let mut task = task("merge-recovery", "fixture#1");
    store
        .create_with_facts(&task, &event("admitted"), TaskAdmissionFacts::default())
        .unwrap();
    let prior = row(&store, "merge-recovery");
    let instruction = "Rebase the existing branch";
    task.command(
        Command::MoveWork {
            instruction: instruction.into(),
        },
        &Authority::Operator {
            actor: "operator".into(),
        },
        &observation(),
    )
    .unwrap();
    save_row(&mut store, &prior, &task, &event("owner_move")).unwrap();
    drop(store);
    let reopened = Store::open(&storage).expect("reopen the store");
    let current = row(&reopened, "merge-recovery");
    assert_eq!(current.version, prior.version + 1);
    assert_eq!(current.number, prior.number);
    assert_eq!(current.task.work_instruction(), Some(instruction));
}

#[test]
fn dependency_edges_survive_reopen() {
    let root = tempfile::tempdir().expect("scratch directory");
    let storage = fixture_storage(root.path());
    let mut store = Store::open(&storage).expect("fixture store");
    let first = task("first", "fixture#first");
    assert_eq!(
        store
            .create_with_facts(&first, &event("admitted"), TaskAdmissionFacts::default())
            .unwrap(),
        1
    );
    let second = task("second", "fixture#second");
    assert_eq!(
        store
            .create_with_facts(
                &second,
                &event("admitted"),
                nucleus_store::TaskAdmissionFacts {
                    prerequisites: &["first".into()],
                    ..Default::default()
                }
            )
            .unwrap(),
        2,
    );
    drop(store);

    let store = Store::open(&storage).expect("reopen dependency edges");
    assert_eq!(
        store.dependencies("second").unwrap().before_dispatch,
        ["first"]
    );
    assert_eq!(store.dependents("first").unwrap(), [("second".into(), 1)]);
    assert!(store.dependency_blocked("second").unwrap());
    assert_eq!(store.history("first", None, 1).unwrap().len(), 1);
}

#[test]
fn prerequisite_waits_cannot_close_a_cycle() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(&fixture_storage(home.path())).unwrap();
    for id in ["first", "second", "third"] {
        store
            .create_with_facts(
                &task(id, id),
                &event("admitted"),
                TaskAdmissionFacts::default(),
            )
            .unwrap();
    }
    let second = ["second".to_owned()];
    let third = ["third".to_owned()];
    let first = ["first".to_owned()];
    let wait = |ids| DependencyEdit::Wait {
        ids,
        reason: "publish the prerequisite",
    };
    let audit = event("dependencies_changed");
    let mut edit =
        |id, version, edit| store.edit_dependencies(id, version, edit, &audit, &mut |_| false);
    edit("first", 1, wait(&second)).unwrap();
    let error = edit("second", 1, wait(&first)).unwrap_err();
    assert!(
        matches!(error, StoreError::DependencyCycle { path } if path == ["second", "first", "second"])
    );
    edit("second", 1, DependencyEdit::BeforeDispatch(&third))
        .expect("a refused wait leaves the version unchanged");
    let error = edit("third", 1, wait(&first)).unwrap_err();
    assert!(
        matches!(error, StoreError::DependencyCycle { path } if path == ["third", "first", "second", "third"])
    );
    edit("first", 2, wait(&[])).unwrap();
    edit("third", 1, wait(&first)).expect("clearing the first wait removes the cycle");
    assert!(store.dependencies("second").unwrap().wait.is_none());
    assert_eq!(
        store.dependencies("third").unwrap().wait.unwrap().ids,
        first
    );
}

fn profile_reservation(store: &mut Store, id: &str, role: Role) -> (TaskRow, Task) {
    let initial = task(id, id);
    let mut identity = initial.identity().clone();
    let head = "a".repeat(40).parse().expect("synthetic head");
    let pr = PullRequest {
        url: "https://github.com/example/fixture/pull/1".into(),
        head,
    };
    let mut observation = observation();
    observation.forge = Observed::Known(Forge::Absent);
    let mut task = match role {
        Role::Worker => initial,
        Role::Reviewer => {
            identity.entry = Entry::ReviewEntry;
            observation.forge = Observed::Known(Forge::Open {
                pr: pr.clone(),
                checks: CheckState::Ready,
            });
            observation.workspace = Observed::Known(Workspace::Clean(pr.head.clone()));
            Task::new(identity, "Review the greeting".into(), Some(pr))
                .with_author_declaration(nucleus_core::AuthorDeclaration {
                    models: vec!["fixture/author-model".into()],
                    github_author: "fixture-author".into(),
                    authoring_system: "fixture".into(),
                    attested_by: "operator".into(),
                    provenance: "Fixture evidence.".into(),
                })
                .unwrap()
        }
    };
    let _ = task.reconcile(&observation);
    store
        .create_with_facts(&task, &event("admitted"), TaskAdmissionFacts::default())
        .expect("admit");
    let row = row(store, id);
    assert_eq!(row.task.review_author(), task.review_author());
    let profile = Profile {
        id: "greeting".into(),
        capability: Capability::Worker,
        weight: Weight::More,
        provider: Provider::Codex,
        model: "different-model".into(),
        effort: None,
    };
    let counts = store
        .rotation_counts(role, &profile.id, "shared-subscription")
        .unwrap_or_default();
    let policy = LaunchPolicy {
        usage: UsageLevel::Normal,
        candidates: &[Candidate {
            profile: &profile,
            group_available: true,
            supported_efforts: &[],
            counts,
        }],
    };
    let intent = if counts == RotationCounts::default() {
        decide_weighted_launch(&task, &observation, &policy, 42)
    } else {
        decide_profile_launch(&task, &observation, &policy)
    }
    .expect("eligible choice")
    .expect("launch decision");
    task.reserve_grouped_launch(
        &observation,
        LaunchInputs {
            scratch: None,
            thread: format!("fixture-thread-{id}"),
            started_at: 42,
            input: "synthetic launch".into(),
        },
        &[1; 32],
        Some(intent),
        "fixture-group".into(),
    )
    .expect("freeze profiled launch");
    (row, task)
}

#[test]
fn an_empty_usage_store_allows_a_profiled_launch() {
    let root = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(root.path());
    let mut store = Store::open(&storage).expect("open");
    assert_eq!(
        store.profile_usage().expect("usage"),
        nucleus_store::ProfileUsage::default()
    );
    let group = "shared-subscription";
    assert_eq!(
        store.rotation_counts(Role::Worker, "greeting", group),
        Some(RotationCounts::default())
    );
    let (prior, task) = profile_reservation(&mut store, "initial", Role::Worker);
    save_launch(&mut store, &prior, &task, &event("run_reserved"), group)
        .expect("launch from an empty history");
    let mut sent = row(&store, "initial");
    let instance = task.run().expect("run").launch().instance.clone();
    sent.task.record_send(&instance, 43).expect("record send");
    let prior = row(&store, "initial");
    save_row(&mut store, &prior, &sent.task, &event("run_sent"))
        .expect("send marker does not charge again");
    assert_eq!(
        store.rotation_counts(Role::Worker, "greeting", group),
        Some(RotationCounts {
            profile_recent: 1,
            group_recent: 1,
            profile_lifetime: 1,
            group_lifetime: 1,
        })
    );
}

#[test]
fn reopening_keeps_the_role_window_and_lifetime_counts() {
    let root = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(root.path());
    let group = "shared-subscription";
    let mut store = Store::open(&storage).expect("open");
    for i in 0..54 {
        let role = if i < 52 { Role::Worker } else { Role::Reviewer };
        let (prior, task) = profile_reservation(&mut store, &i.to_string(), role);
        save_launch(&mut store, &prior, &task, &event("run_reserved"), group)
            .expect("charge frozen instance");
    }
    drop(store);
    let store = Store::open(&storage).expect("reopen");
    let usage = store.profile_usage().expect("usage");
    assert_eq!(usage.recent.sample, 50);
    assert_eq!(usage.worker.counts["greeting"], 50);
    assert_eq!(usage.reviewer.counts["greeting"], 2);
    assert_eq!(usage.totals["greeting"], 54);
    assert_eq!(usage.group_totals[group], 54);
    for (role, recent, lifetime) in [(Role::Worker, 50, 52), (Role::Reviewer, 2, 2)] {
        assert_eq!(
            store.rotation_counts(role, "greeting", group),
            Some(RotationCounts {
                profile_recent: recent,
                group_recent: 50,
                profile_lifetime: lifetime,
                group_lifetime: 54,
            })
        );
    }
    let db = Connection::open(storage.database().path().join("engine.sqlite")).expect("inspect");
    assert_eq!(
        db.query_row("SELECT count(*) FROM profile_assignments", [], |row| row
            .get::<_, u32>(0))
            .expect("bounded history"),
        52
    );
}

#[test]
fn history_failure_does_not_lose_the_launch_or_leave_a_partial_charge() {
    let root = tempfile::tempdir().expect("scratch");
    let storage = fixture_storage(root.path());
    let mut store = Store::open(&storage).expect("open");
    let db = Connection::open(storage.database().path().join("engine.sqlite")).expect("inspect");
    db.execute_batch(
        "CREATE TRIGGER fail_charge BEFORE INSERT ON profile_assignment_totals
         BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END;",
    )
    .expect("fail the second usage write");
    let (prior, task) = profile_reservation(&mut store, "fallback", Role::Worker);
    save_launch(
        &mut store,
        &prior,
        &task,
        &event("run_reserved"),
        "shared-subscription",
    )
    .expect("usage failure leaves task writes available");
    assert_eq!(row(&store, "fallback").task, task);
    assert_eq!(
        store.rotation_counts(Role::Worker, "greeting", "shared-subscription"),
        Some(RotationCounts::default())
    );
    db.execute("DROP TABLE profile_assignment_totals", [])
        .expect("make the rotation read unavailable");
    assert_eq!(
        store.rotation_counts(Role::Worker, "greeting", "shared-subscription"),
        None
    );
    let (prior, task) = profile_reservation(&mut store, "unreadable", Role::Worker);
    save_launch(
        &mut store,
        &prior,
        &task,
        &event("run_reserved"),
        "shared-subscription",
    )
    .expect("unreadable rotation falls back to weights");
    assert_eq!(row(&store, "unreadable").task, task);
}

#[test]
fn an_audit_insert_failure_rolls_back_the_task_update() {
    let root = tempfile::tempdir().expect("scratch directory");
    let storage = fixture_storage(root.path());
    let mut store = Store::open(&storage).expect("open");
    let initial = task("1", "fixture#1");
    store
        .create_with_facts(&initial, &event("admitted"), TaskAdmissionFacts::default())
        .expect("admit");
    let db = Connection::open(storage.database().path().join("engine.sqlite"))
        .expect("fixture connection");
    db.execute_batch("CREATE TRIGGER fail_audit BEFORE INSERT ON events WHEN NEW.kind = 'reject' BEGIN SELECT RAISE(ABORT, 'fixture failure'); END;").expect("install fixture trigger");
    let mut changed = initial.clone();
    changed.reconcile(&observation());
    let before = row(&store, "1");
    assert!(save_row(&mut store, &before, &changed, &event("reject")).is_err());
    assert_eq!(row(&store, "1"), before);
    assert_eq!(
        stored(&store, "1").expect("read rolled back task"),
        Some(initial)
    );
    assert_eq!(store.history("1", None, 10).expect("audit").len(), 1);
}

#[test]
fn restore_checks_the_digest_of_each_stored_brief() {
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let mut store = Store::open(&storage).unwrap();
    let healthy = task("healthy", "fixture#1");
    store
        .create_with_facts(&healthy, &event("admitted"), TaskAdmissionFacts::default())
        .unwrap();
    store
        .create_with_facts(
            &task("damaged", "fixture#2"),
            &event("admitted"),
            TaskAdmissionFacts::default(),
        )
        .unwrap();
    drop(store);
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.execute(
        "UPDATE tasks SET brief=json_set(brief, '$.text', 'Different text') WHERE id='damaged'",
        [],
    )
    .unwrap();
    drop(db);
    let reopened = Store::open(&storage).unwrap();
    let listing = reopened.list().unwrap();
    assert_eq!(listing.readable[0].task, healthy);
    assert_eq!(listing.unreadable[0].identity.id, "damaged");
    assert_eq!(stored(&reopened, "healthy").unwrap(), Some(healthy));
    let Err(StoreError::UnreadableTask(error)) = stored(&reopened, "damaged") else {
        panic!("expected a brief integrity error");
    };
    assert!(
        error
            .cause
            .contains("stored brief digest does not match the text for task damaged")
    );
}

#[test]
fn heads_read_the_board_before_any_snapshot_is_decoded() {
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let mut store = Store::open(&storage).unwrap();
    let healthy = task("healthy", "fixture#1");
    for row in [&healthy, &task("damaged", "fixture#2")] {
        store
            .create_with_facts(row, &event("admitted"), TaskAdmissionFacts::default())
            .unwrap();
    }
    drop(store);
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.execute(
        "UPDATE tasks SET brief=json_set(brief, '$.text', 'Different text') WHERE id='damaged'",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO task_board_state (task_id, since_ms) VALUES ('healthy', 1700000000000)
         ON CONFLICT(task_id) DO UPDATE SET since_ms = excluded.since_ms",
        [],
    )
    .unwrap();
    drop(db);

    let reopened = Store::open(&storage).unwrap();
    let heads = reopened.card_heads().unwrap();
    assert_eq!(
        heads
            .iter()
            .map(|head| head.identity.id.as_str())
            .collect::<Vec<_>>(),
        ["damaged", "healthy"],
        "heads keep the board order and survive a damaged snapshot"
    );
    let healthy_head = &heads[1];
    assert_eq!(healthy_head.version, 1);
    assert_eq!(healthy_head.number, Some(1));
    assert_eq!(healthy_head.papercut_title, None);
    assert!(healthy_head.journal > 0);
    assert_eq!(healthy_head.board_since, Some(1_700_000_000_000));
    assert_ne!(heads[0].board_since, Some(1_700_000_000_000));

    let listed = reopened
        .listed_rows(&[healthy_head.identity.id.as_str()])
        .unwrap();
    assert_eq!(listed.readable.len(), 1);
    assert_eq!(listed.readable[0].task, healthy);
    assert!(
        listed.unreadable.is_empty(),
        "only the requested snapshot is decoded"
    );
    let damaged = reopened.listed_rows(&["damaged"]).unwrap();
    assert!(damaged.readable.is_empty());
    assert_eq!(damaged.unreadable[0].identity.id, "damaged");
    let empty = reopened.listed_rows(&[]).unwrap();
    assert!(empty.readable.is_empty() && empty.unreadable.is_empty());
}

#[test]
fn configure_refuses_a_stale_revision_and_preserves_retention_on_retry() {
    let home = tempfile::tempdir().unwrap();
    let cli = SettingsFile::open(&home.path().canonicalize().unwrap()).unwrap();
    let stale = cli.read::<EngineSettings>().unwrap();
    let board = SettingsFile::open(&home.path().canonicalize().unwrap()).unwrap();
    board
        .edit::<EngineSettings>(&stale.revision, |settings| {
            settings.retention.keep_newest = 17;
            Ok(())
        })
        .unwrap();
    let enable = |settings: &mut EngineSettings| settings.enabled = true;
    assert!(matches!(
        cli.configure(&stale, enable),
        Err(StorageError::SettingsConflict)
    ));
    let current = cli.read::<EngineSettings>().unwrap();
    assert!(!current.value.enabled);
    cli.configure(&current, enable).unwrap();
    let saved = board.load().unwrap();
    assert!(saved.enabled);
    assert_eq!(saved.retention.keep_newest, 17);
}

#[test]
fn saving_settings_creates_no_storage_roots() {
    let root = tempfile::tempdir().expect("scratch directory");
    let home = root.path().canonicalize().expect("canonical home");
    let file = SettingsFile::open(&home).expect("open empty fixture home");
    assert_eq!(file.load().expect("defaults"), EngineSettings::default());
    assert!(matches!(file.storage(), Err(StorageError::Disabled)));
    let settings = EngineSettings {
        enabled: true,
        ..EngineSettings::default()
    };
    publish(&file, &settings).expect("publish versioned settings");
    assert_eq!(file.load().expect("read settings back"), settings);
    let storage = file.storage().expect("resolve roots");
    assert_eq!(storage.work().path(), home.join("work"));
    assert!(!storage.database().path().exists());
    assert!(!storage.scratch().path().exists());
}

#[test]
fn profile_domain_defaults_are_read_only_and_stable_ids_survive_name_edits() {
    use nucleus_store::Profiles;

    let home = tempfile::tempdir().expect("portable root");
    let home = home.path().canonicalize().expect("canonical fixture");
    fixture_storage(&home);
    let file = SettingsFile::open(&home).expect("fixture settings");
    let original = file.read::<Profiles>().expect("default profiles");
    assert_eq!(original.revision, "default");
    assert!(
        !home.join("config").exists(),
        "a read creates no config root"
    );

    let value: Profiles = serde_json::from_value(serde_json::json!({"profiles": [{
        "name": "Heavy",
        "selection": {
            "id": "stable-profile", "capability": "heavyweight", "weight": "fewer",
            "provider": "codex", "model": "fixture-model", "effort": "high"
        }
    }]}))
    .expect("canonical profile shape");
    let (first, changed) = file
        .edit::<Profiles>(&original.revision, |profiles| {
            *profiles = value;
            Ok(())
        })
        .expect("save profiles");
    assert!(changed);
    let path = home.join("config/profiles.json");
    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).expect("published settings"))
            .expect("versioned JSON");
    assert_eq!(document["schemaVersion"], 2);
    let reopened = SettingsFile::open(&home).expect("reopen settings");
    let loaded = reopened.read::<Profiles>().expect("load profiles");
    assert_eq!(loaded.value, first.value);
    let (saved, changed) = reopened
        .edit::<Profiles>(&loaded.revision, |profiles| {
            profiles.profiles[0].name = "Renamed".into();
            Ok(())
        })
        .expect("rename profile");
    assert!(changed);
    assert_eq!(saved.value.profiles[0].selection.id, "stable-profile");
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        written["value"],
        serde_json::to_value(&saved.value).unwrap()
    );
    let (same, changed) = reopened
        .edit::<Profiles>(&saved.revision, |_| Ok(()))
        .expect("no-op");
    assert!(!changed);
    assert_eq!(same.revision, saved.revision);
}

#[test]
fn storage_settings_reject_a_symlink_without_publishing() {
    let root = tempfile::tempdir().expect("portable root");
    let home = root.path().canonicalize().expect("canonical fixture");
    let storage = fixture_storage(&home);
    let file = SettingsFile::open(&home).expect("fixture settings");
    let original = file.read::<EngineSettings>().expect("active settings");
    let redirect = home.join("redirect");
    std::os::unix::fs::symlink(storage.database().path(), &redirect).expect("redirect fixture");
    assert!(
        file.edit::<EngineSettings>(&original.revision, |settings| {
            settings.scratch_root = Some(redirect);
            Ok(())
        })
        .is_err()
    );
    assert_eq!(
        file.read::<EngineSettings>().expect("settings").revision,
        original.revision
    );
    let backups = storage.backups().expect("verify absent backup root");
    assert!(backups.complete);
    assert!(backups.verified.is_empty());
}

/// Load the rows a schema 14 engine wrote.
fn schema_fourteen(storage: &EngineStorage) -> Connection {
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.execute_batch(include_str!("fixtures/schema-14.sql"))
        .unwrap();
    db
}

include!("support/legacy_milestone_schema.rs");

fn stored_version(db: &Connection) -> i32 {
    db.pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap()
}

fn current_schema_version() -> i32 {
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let _store = Store::open(&storage).expect("initialize current schema");
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    stored_version(&db)
}

#[test]
fn a_database_older_than_schema_fourteen_is_refused_by_name_and_left_untouched() {
    for version in [1, 13] {
        let home = tempfile::tempdir().unwrap();
        let storage = fixture_storage(home.path());
        let db = schema_fourteen(&storage);
        db.execute_batch("ALTER TABLE tasks DROP COLUMN merge_hold")
            .unwrap();
        db.pragma_update(None, "user_version", version).unwrap();
        drop(db);
        let path = storage.database().path().join("engine.sqlite");
        let before = std::fs::read(&path).unwrap();

        let error = Store::open(&storage).err().expect("refused");

        assert!(
            matches!(error, StoreError::SchemaTooOld { version: found } if found == version),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!(
                "the engine database is schema {version}. This engine opens schema 14 or later"
            )
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!storage.backup().path().exists());
    }
}

/// The ACP session bound before the upgrade, which no thread had claimed.
fn assert_stored_session(store: &Store) {
    let session = store.acp_session("live").unwrap().unwrap();
    assert_eq!(
        (session.reader, session.writer, session.controller),
        ([1; 32], Some([2; 32]), [3; 32])
    );
    assert!(session.controller_thread.is_none());
}

#[test]
fn a_schema_fourteen_database_upgrades_with_its_rows() {
    use nucleus_store::ParentResult::{Accepted, Pending};

    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    // A first message still in flight, beside the fixture's holds.
    let first = r#"{"method":"create","payload":{"initialMessage":{"text":"Starting worker"}}}"#;
    schema_fourteen(&storage)
        .execute(
            "INSERT INTO parent_deliveries
                 (task_id, version, command, refresh, wire, due_ms, result)
             VALUES ('done', 1, 'first-message', 0, ?1, 200, 'pending')",
            [first],
        )
        .unwrap();

    let mut store = Store::open(&storage).expect("upgrade");

    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    assert_eq!(stored_version(&db), current_schema_version());
    let live = row(&store, "live");
    assert_eq!((live.version, live.number), (1, Some(1)));
    assert_eq!(
        live.task.merge_hold().unwrap().reason,
        "Verify the candidate"
    );
    assert_eq!(
        store.completion_notices("done").unwrap(),
        [nucleus_store::CompletionNotice {
            watcher: None,
            retry: false,
        }]
    );
    assert_stored_session(&store);
    assert!(store.watch_task("live", "watcher", 1).unwrap().unwrap().1);
    assert_eq!(
        store
            .lane("synthetic", "delivery")
            .unwrap()
            .unwrap()
            .version,
        1
    );

    // Holds and refreshes are no longer recorded.
    assert!(store.current_parent_delivery("live").unwrap().is_none());
    assert!(store.current_parent_delivery("unframed").unwrap().is_none());
    assert!(!store.pending_parent_preparation("live", 1).unwrap());
    assert!(
        !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='parent_refresh_deliveries')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    );
    let delivery = store.current_parent_delivery("done").unwrap().unwrap();
    assert_eq!(delivery.command, "first-message");
    assert_eq!((delivery.due_ms, delivery.result), (200, Pending));
    assert_eq!(delivery.wire, first);
    assert!(store.pending_parent_preparation("done", 1).unwrap());

    let backup = std::fs::read_dir(storage.backup().path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("engine-before-v14-")
        })
        .expect("verified pre-upgrade backup");
    let copy =
        Connection::open_with_flags(backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(stored_version(&copy), 14);

    let done = store.row("done").unwrap().unwrap().version;
    let replacement = nucleus_store::ParentDelivery {
        version: done,
        command: "replacement".into(),
        wire: delivery.wire.clone(),
        due_ms: 789,
        result: Pending,
    };
    assert!(!store.freeze_parent_delivery("done", &delivery).unwrap());
    assert!(store.freeze_parent_delivery("done", &replacement).unwrap());
    assert!(!store.freeze_parent_delivery("done", &replacement).unwrap());
    assert!(matches!(
        store.finish_parent_delivery("done", done, &delivery, Accepted, 0),
        Err(StoreError::StaleTask)
    ));
    assert!(
        db.execute(
            "INSERT INTO parent_deliveries SELECT * FROM parent_deliveries",
            []
        )
        .is_err()
    );
    drop(store);
    let reopened = Store::open(&storage).expect("reopen the upgraded store");
    assert_eq!(
        reopened
            .current_parent_delivery("done")
            .unwrap()
            .unwrap()
            .command,
        "replacement"
    );
}

#[derive(Debug, PartialEq, Eq)]
struct ColumnShape {
    name: String,
    data_type: String,
    not_null: bool,
    default_value: Option<String>,
    pk: i64,
}

#[derive(Debug, PartialEq, Eq)]
struct IndexShape {
    table: String,
    columns: Vec<Option<String>>,
    sql: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct SchemaShape {
    user_version: i32,
    tables: BTreeMap<String, Vec<ColumnShape>>,
    indexes: BTreeMap<String, IndexShape>,
}

fn read_schema_shape(db: &Connection) -> SchemaShape {
    let user_version = stored_version(db);
    let mut table_stmt = db
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap();
    let table_names: Vec<String> = table_stmt
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut tables = BTreeMap::new();
    for table in table_names {
        let mut col_stmt = db
            .prepare(&format!("PRAGMA table_info(\"{table}\")"))
            .unwrap();
        let cols: Vec<ColumnShape> = col_stmt
            .query_map([], |row| {
                Ok(ColumnShape {
                    name: row.get(1)?,
                    data_type: row.get(2)?,
                    not_null: row.get::<_, i64>(3)? != 0,
                    default_value: row.get(4)?,
                    pk: row.get(5)?,
                })
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        tables.insert(table, cols);
    }

    let mut idx_stmt = db
        .prepare(
            "SELECT name, tbl_name, sql FROM sqlite_schema
             WHERE type = 'index' AND name NOT LIKE 'sqlite_autoindex_%'
             ORDER BY name",
        )
        .unwrap();
    let raw_indexes: Vec<(String, String, Option<String>)> = idx_stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut indexes = BTreeMap::new();
    for (name, table, sql) in raw_indexes {
        let mut info_stmt = db
            .prepare(&format!("PRAGMA index_info(\"{name}\")"))
            .unwrap();
        let columns: Vec<Option<String>> = info_stmt
            .query_map([], |row| row.get(2))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let sql = sql.map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "));
        indexes.insert(
            name,
            IndexShape {
                table,
                columns,
                sql,
            },
        );
    }

    SchemaShape {
        user_version,
        tables,
        indexes,
    }
}

#[test]
fn fresh_and_upgraded_from_oldest_schema_have_identical_shape() {
    let fresh_home = tempfile::tempdir().unwrap();
    let fresh_storage = fixture_storage(fresh_home.path());
    let _fresh_store = Store::open(&fresh_storage).expect("initialize fresh schema");
    let fresh_db = Connection::open(fresh_storage.database().path().join("engine.sqlite")).unwrap();

    let upgraded_home = tempfile::tempdir().unwrap();
    let upgraded_storage = fixture_storage(upgraded_home.path());
    drop(schema_fourteen(&upgraded_storage));
    let _upgraded_store = Store::open(&upgraded_storage).expect("upgrade from schema 14");
    let upgraded_db =
        Connection::open(upgraded_storage.database().path().join("engine.sqlite")).unwrap();

    let fresh = read_schema_shape(&fresh_db);
    let upgraded = read_schema_shape(&upgraded_db);

    assert_eq!(
        upgraded.user_version, fresh.user_version,
        "user_version mismatch between fresh and upgraded schema"
    );
    assert_eq!(
        upgraded.tables.keys().collect::<Vec<_>>(),
        fresh.tables.keys().collect::<Vec<_>>(),
        "table list mismatch between fresh and upgraded schema"
    );
    for (table, fresh_cols) in &fresh.tables {
        assert_eq!(
            upgraded.tables.get(table),
            Some(fresh_cols),
            "column mismatch on table {table}"
        );
    }
    assert_eq!(
        upgraded.indexes.keys().collect::<Vec<_>>(),
        fresh.indexes.keys().collect::<Vec<_>>(),
        "index list mismatch between fresh and upgraded schema"
    );
    for (index, fresh_index) in &fresh.indexes {
        assert_eq!(
            upgraded.indexes.get(index),
            Some(fresh_index),
            "index definition mismatch on index {index}"
        );
    }
}

#[test]
fn a_schema_fifteen_database_keeps_its_notices_per_recipient() {
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let db = schema_fourteen(&storage);
    db.execute_batch(
        "DROP TABLE completion_notices;
         CREATE TABLE completion_notices (
            task_id TEXT NOT NULL REFERENCES tasks(id),
            recipient TEXT NOT NULL,
            retry INTEGER CHECK (retry IN (0,1)),
            PRIMARY KEY (task_id, recipient)
         ) STRICT;
         INSERT INTO completion_notices VALUES ('done', '', 1), ('done', 'watcher', 0);
         PRAGMA user_version = 15;",
    )
    .unwrap();

    let store = Store::open(&storage).expect("upgrade");

    assert_eq!(stored_version(&db), current_schema_version());
    assert_eq!(
        store.completion_notices("done").unwrap(),
        [
            nucleus_store::CompletionNotice {
                watcher: None,
                retry: true,
            },
            nucleus_store::CompletionNotice {
                watcher: Some("watcher".into()),
                retry: false,
            },
        ]
    );
    let done = store.row("done").unwrap().unwrap();
    assert!(store.terminal_archive_pending(&done).unwrap());
    assert!(
        store
            .set_archive_settled("done", done.version, true)
            .unwrap()
    );
    drop(store);
    let store = Store::open(&storage).expect("restart after settling archive");
    assert!(!store.terminal_archive_pending(&done).unwrap());
    assert_eq!(store.archive_due_ids(None, 8).unwrap(), ["done"]);
    assert_stored_session(&store);
}

#[test]
fn a_stored_delivery_without_a_frozen_wire_is_never_read_and_gives_way() {
    use nucleus_store::{ParentDelivery, ParentResult};

    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    drop(schema_fourteen(&storage));
    let store = Store::open(&storage).expect("upgrade");
    let command = "thread:nucleus-synthetic-hold-acp-0:nucleus";
    assert!(store.current_parent_delivery("unframed").unwrap().is_none());
    assert!(!store.pending_parent_preparation("unframed", 1).unwrap());

    // The same row as an earlier schema 16 engine carried it forward.
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    db.execute_batch("DELETE FROM parent_deliveries WHERE task_id='unframed'")
        .unwrap();
    db.execute(
        "INSERT INTO parent_deliveries (task_id, version, command, legacy_prompt, due_ms, result)
         VALUES ('unframed', 1, ?1, 'Starting worker', 400, 'pending')",
        [command],
    )
    .unwrap();
    assert!(store.current_parent_delivery("unframed").unwrap().is_none());
    assert!(!store.pending_parent_preparation("unframed", 1).unwrap());

    let wire =
        r#"{"method":"create","payload":{"initialMessage":{"text":"Starting worker"}}}"#.to_owned();
    let next = ParentDelivery {
        version: 1,
        command: command.into(),
        wire,
        due_ms: 500,
        result: ParentResult::Pending,
    };
    assert!(store.freeze_parent_delivery("unframed", &next).unwrap());
    let stored = store.current_parent_delivery("unframed").unwrap().unwrap();
    assert_eq!((stored.wire, stored.due_ms), (next.wire, 500));
}

#[test]
fn retention_keeps_other_tasks_and_remembers_its_interval_and_archive_attempts() {
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let mut store = Store::open(&storage).unwrap();
    for id in ["active", "finished"] {
        store
            .create_with_facts(
                &task(id, id),
                &event("admitted"),
                TaskAdmissionFacts::default(),
            )
            .unwrap();
    }
    let conn = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    conn.execute_batch(r#"UPDATE tasks SET threads='{"worker":"shared","reviewer":"review"}',phase='done' WHERE id='finished';
    UPDATE tasks SET threads='{"worker":"shared"}',origin_thread='planner' WHERE id='active';"#).unwrap();
    store
        .desire_title("finished", "parent", "Finished")
        .unwrap();
    assert_eq!(
        store
            .prune_owners()
            .unwrap()
            .into_keys()
            .collect::<Vec<_>>(),
        ["parent", "review"]
    );
    assert!(
        store
            .start_housekeeping("archived_threads", 100, 12)
            .unwrap()
    );
    for _ in 0..4 {
        assert!(store.claim_thread_prune("parent", 71).unwrap());
    }
    store.finish_housekeeping("archived_threads").unwrap();
    drop(store);
    let reopened = Store::open(&storage).unwrap();
    assert!(
        !reopened
            .start_housekeeping("archived_threads", 111, 12)
            .unwrap()
    );
    assert!(
        reopened
            .start_housekeeping("archived_threads", 112, 12)
            .unwrap()
    );
    assert!(!reopened.claim_thread_prune("parent", 71).unwrap());
    assert!(reopened.claim_thread_prune("parent", 120).unwrap());
}

#[test]
fn retention_partial_batches_survive_restart_and_finish_inside_the_interval() {
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let interval = 12 * 3_600_000;
    for now in [1000, 31_000, 61_000] {
        let store = Store::open(&storage).unwrap();
        assert!(
            store
                .start_housekeeping("archived_threads", now, interval)
                .unwrap()
        );
        assert!(
            !store
                .start_housekeeping("archived_threads", now + 29_999, interval)
                .unwrap()
        );
    }
    let store = Store::open(&storage).unwrap();
    store.finish_housekeeping("archived_threads").unwrap();
    assert!(
        !store
            .start_housekeeping("archived_threads", 91_000, interval)
            .unwrap()
    );
    assert!(
        store
            .start_housekeeping("archived_threads", 61_000 + interval, interval)
            .unwrap()
    );
}

#[test]
fn scheduled_backup_restores_the_live_rows_and_rotates_verified_utc_tiers() {
    use flate2::read::MultiGzDecoder;
    use std::{fs, io, os::unix::fs::MetadataExt};
    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let mut store = Store::open(&storage).unwrap();
    store
        .create_with_facts(
            &task("kept", "project#1"),
            &event("created"),
            TaskAdmissionFacts::default(),
        )
        .unwrap();
    let archives = EngineStorage::scheduled_directory(home.path(), storage.backup()).unwrap();
    archives.ensure().unwrap();
    let root = archives.path();
    let list = || {
        fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect::<Vec<_>>()
    };
    // Existing TS recovery points participate only in their exact owned filename tiers.
    for n in 1..=28 {
        for tier in ["hourly", "daily", "weekly"] {
            fs::write(root.join(format!("2026-09-{n:02}T00-00-00-000Z-00000000-0000-4000-8000-000000000000.{tier}.sqlite.gz")),b"legacy fixture").unwrap();
        }
    }
    let foreign = root.join("operator.hourly.sqlite.gz");
    fs::write(&foreign, b"keep").unwrap();
    let at = 1_795_612_000_000;
    let capture = |ms| Store::scheduled_backup(storage.database(), &archives, ms).unwrap();
    capture(at);
    let files = list();
    for (tier, keep) in [("hourly", 24), ("daily", 14), ("weekly", 8)] {
        assert_eq!(
            files
                .iter()
                .filter(|p| p != &&foreign
                    && p.to_string_lossy().ends_with(&format!(".{tier}.sqlite.gz")))
                .count(),
            keep
        );
    }
    let recent: Vec<_> = files
        .iter()
        .filter(|p| p.file_name().unwrap().to_string_lossy().contains("-rust-"))
        .collect();
    assert_eq!(recent.len(), 3);
    assert!(
        recent
            .iter()
            .all(|p| p.metadata().unwrap().ino() == recent[0].metadata().unwrap().ino())
    );
    let restored = tempfile::NamedTempFile::new_in(home.path()).unwrap();
    let mut decoder = MultiGzDecoder::new(fs::File::open(recent[0]).unwrap());
    io::copy(&mut decoder, &mut restored.reopen().unwrap()).unwrap();
    let copy =
        Connection::open_with_flags(restored.path(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    assert_eq!(
        copy.query_row("select id from tasks", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "kept"
    );
    assert_eq!(
        copy.pragma_query_value(None, "integrity_check", |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    capture(at + 6 * 3_600_000 - 1);
    assert_eq!(list().len(), files.len());
    capture(at + 6 * 3_600_000);
    assert_eq!(storage.scheduled_list().unwrap().verified.len(), 2);
    assert_eq!(fs::read(foreign).unwrap(), b"keep");

    // A future-dated newest backup does not suppress captures once six hours
    // have elapsed since the latest valid backup, and does not bypass the
    // six-hour throttle before then.
    let future_file = root.join(format!(
        "2099-01-01T00-00-00-000Z-rust-{}.hourly.sqlite.gz",
        uuid::Uuid::new_v4()
    ));
    fs::write(&future_file, b"future fixture").unwrap();
    assert!(
        Store::scheduled_backup(storage.database(), &archives, at + 6 * 3_600_000 + 1_000)
            .unwrap()
            .is_none()
    );
    assert_eq!(storage.scheduled_list().unwrap().verified.len(), 3);
    assert!(
        Store::scheduled_backup(storage.database(), &archives, at + 12 * 3_600_000)
            .unwrap()
            .is_some()
    );
    assert_eq!(storage.scheduled_list().unwrap().verified.len(), 4);
}

fn occupancy_task(id: &str, repository: &str, weight: &str, phase: Option<&str>) -> Task {
    let task = Task::new(
        Identity {
            id: id.into(),
            reference: id.into(),
            repository: repository.into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        format!("---\nqueue: {{weight: {weight}}}\n---\nFixture"),
        None,
    );
    let Some(phase) = phase else {
        return task;
    };
    let mut value = serde_json::to_value(&task).unwrap();
    value["phase"] = serde_json::json!(phase);
    serde_json::from_value(value).unwrap()
}

fn reserve_occupancy_run(
    task: &mut Task,
    clean: &Observation,
    started_at: u64,
    send_at: Option<u64>,
) {
    task.reconcile(clean);
    task.reserve_grouped_launch(
        clean,
        LaunchInputs {
            scratch: None,
            thread: format!("thread-{}", task.identity().id),
            started_at,
            input: "wire".into(),
        },
        &[1; 32],
        None,
        "group-1".into(),
    )
    .unwrap();
    if let Some(at) = send_at {
        let instance = task.run().unwrap().launch().instance.clone();
        task.record_send(&instance, at).unwrap();
    }
}

#[test]
fn slot_occupancy_tracks_running_active_in_flight_and_last_dispatched() {
    use nucleus_store::RepositoryOccupancy;

    let root = tempfile::tempdir().expect("scratch directory");
    let storage = fixture_storage(root.path());
    let mut store = Store::open(&storage).expect("open");
    let head = "a".repeat(40).parse().unwrap();
    let clean = Observation {
        forge: Observed::Known(Forge::Absent),
        host: Observed::Unknown,
        workspace: Observed::Known(Workspace::Clean(head)),
    };

    let mut unsent = occupancy_task("alpha-unsent", "Example/Alpha", "light", None);
    reserve_occupancy_run(&mut unsent, &clean, 2_500, None);
    let reviewing = occupancy_task("alpha-review", "example/alpha", "normal", Some("reviewing"));
    let merging = occupancy_task("alpha-merge", "example/alpha", "normal", Some("merging"));
    let mut running = occupancy_task("beta-running", "example/beta", "heavy", None);
    reserve_occupancy_run(&mut running, &clean, 3_000, Some(4_000));
    let queued = occupancy_task("gamma-queued", "example/gamma", "normal", None);
    let done = occupancy_task("gamma-done", "example/gamma", "normal", Some("done"));

    for row in [&unsent, &reviewing, &merging, &running, &queued, &done] {
        store
            .create_with_facts(row, &event("admitted"), TaskAdmissionFacts::default())
            .unwrap();
    }

    let occupancy = store.slot_occupancy().expect("slot occupancy");
    assert_eq!(occupancy.slots.total, 1);
    assert_eq!(occupancy.slots.heavy, 1);
    assert_eq!(
        occupancy.repositories.get("example/alpha"),
        Some(&RepositoryOccupancy {
            running: 0,
            active_in_flight: 3,
            last_dispatched_at_ms: 2_500,
        })
    );
    assert_eq!(
        occupancy.repositories.get("example/beta"),
        Some(&RepositoryOccupancy {
            running: 1,
            active_in_flight: 1,
            last_dispatched_at_ms: 4_000,
        })
    );
    assert!(!occupancy.repositories.contains_key("example/gamma"));

    // Settled runs still retain their durable dispatch recency via host_send/run_reserved events.
    let mut settled_alpha = occupancy_task("alpha-settled", "example/alpha", "normal", None);
    reserve_occupancy_run(&mut settled_alpha, &clean, 5_000, Some(6_000));
    store
        .create_with_facts(
            &settled_alpha,
            &event("admitted"),
            TaskAdmissionFacts::default(),
        )
        .unwrap();
    let expected = row(&store, "alpha-settled");
    let send_event = EventDraft {
        at: 6_000,
        kind: "host_send".into(),
        detail: "host_send".into(),
    };
    save_row(&mut store, &expected, &settled_alpha, &send_event).unwrap();
    let expected = row(&store, "alpha-settled");
    let done_alpha = occupancy_task("alpha-settled", "example/alpha", "normal", Some("done"));
    save_row(&mut store, &expected, &done_alpha, &event("done")).unwrap();
    drop(store);

    let reopened = Store::open(&storage).expect("reopen");
    let seed = reopened
        .latest_dispatches_by_repository()
        .expect("latest dispatches");
    assert!(seed.max_event_sequence > 0);
    assert_eq!(
        seed.repositories.get("example/alpha").map(|(at, _)| *at),
        Some(6_000)
    );
    assert_eq!(seed.repositories.get("example/beta"), Some(&(4_000, 0)));
    assert!(!seed.repositories.contains_key("example/gamma"));
}

#[test]
fn dispatch_seed_backfills_and_updates_by_timestamp_then_sequence() {
    use std::collections::BTreeMap;

    let root = tempfile::tempdir().expect("scratch directory");
    let storage = fixture_storage(root.path());
    let mut store = Store::open(&storage).expect("open");
    for (id, origin) in [
        ("old", "Example/Alpha"),
        ("new", "example/ALPHA"),
        ("other", "example/beta"),
    ] {
        let task = occupancy_task(id, origin, "normal", Some("done"));
        store
            .create_with_facts(&task, &event("admitted"), TaskAdmissionFacts::default())
            .unwrap();
    }
    let db = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
    restore_legacy_milestone_tables(&db);
    db.execute_batch(
        "DROP TRIGGER dispatch_recency_event;
         DROP TABLE dispatch_recency;
         PRAGMA user_version = 33;",
    )
    .unwrap();

    let record = |store: &mut Store, id: &str, kind: &str, at| {
        store
            .record_task_effect(
                id,
                &EventDraft {
                    at,
                    kind: kind.into(),
                    detail: "{}".into(),
                },
            )
            .unwrap();
        u64::try_from(store.history(id, None, 1).unwrap()[0].sequence).unwrap()
    };
    record(&mut store, "old", "run_reserved", 20);
    let tied = record(&mut store, "new", "host_send", 20);
    record(&mut store, "old", "host_send", 10);
    let other = record(&mut store, "other", "run_reserved", 15);
    let last = record(&mut store, "new", "reported", 30);
    drop(store);

    let mut store = Store::open(&storage).expect("upgrade schema 33");
    assert_eq!(stored_version(&db), current_schema_version());
    let seed = store.latest_dispatches_by_repository().unwrap();
    assert_eq!(
        seed.repositories,
        BTreeMap::from([
            ("example/alpha".into(), (20, tied)),
            ("example/beta".into(), (15, other)),
        ])
    );
    assert_eq!(seed.max_event_sequence, last);

    let tied = record(&mut store, "old", "run_reserved", 20);
    let seed = store.latest_dispatches_by_repository().unwrap();
    assert_eq!(seed.repositories["example/alpha"], (20, tied));
    let newer = record(&mut store, "new", "host_send", 25);
    let last = record(&mut store, "old", "host_send", 20);
    drop(store);

    let reopened = Store::open(&storage).expect("reopen the upgraded store");
    let seed = reopened.latest_dispatches_by_repository().unwrap();
    assert_eq!(
        seed.repositories,
        BTreeMap::from([
            ("example/alpha".into(), (25, newer)),
            ("example/beta".into(), (15, other)),
        ])
    );
    assert_eq!(seed.max_event_sequence, last);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "tests spacing, deferral rollback, exhaustion, and head-scoped budget reset"
)]
fn check_reruns_enforce_spacing_limit_head_scope_and_defer_rollback() {
    use nucleus_core::{Head, WorkflowRunRef};
    use nucleus_store::{
        CheckRerunBinding, CheckRerunBlock, CheckRerunClaim, MAX_PRE_START_RERUNS, RERUN_SPACING_MS,
    };

    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let mut store = Store::open(&storage).expect("open store");
    let task = occupancy_task("rerun-budget", "example/alpha", "normal", None);
    store
        .create_with_facts(&task, &event("created"), TaskAdmissionFacts::default())
        .unwrap();

    let head_a: Head = "a".repeat(40).parse().unwrap();
    let head_b: Head = "b".repeat(40).parse().unwrap();
    let binding = CheckRerunBinding {
        pull_url: "https://github.com/Example/Alpha/pull/666".into(),
        head: head_a.clone(),
    };
    let checks = vec!["macOS (arm64)".into()];
    let run = |attempt| {
        vec![WorkflowRunRef {
            run_id: 42_000_000_001,
            run_attempt: attempt,
        }]
    };

    // Claim attempt 1; same run_attempt within spacing waits without claiming again.
    let first = match store
        .claim_check_rerun(
            "rerun-budget",
            binding.clone(),
            checks.clone(),
            run(1),
            1_000,
        )
        .unwrap()
    {
        CheckRerunClaim::Claimed(record) => record,
        other @ CheckRerunClaim::Blocked(_) => panic!("expected first claim, got {other:?}"),
    };
    assert_eq!(first.attempts, 1);
    assert_eq!(
        store
            .claim_check_rerun(
                "rerun-budget",
                binding.clone(),
                checks.clone(),
                run(1),
                1_000 + RERUN_SPACING_MS - 1,
            )
            .unwrap(),
        CheckRerunClaim::Blocked(CheckRerunBlock::Waiting)
    );

    // Deferring rolls back the claimed attempt so rate limits do not burn budget.
    store
        .defer_check_rerun("rerun-budget", &first, 2_000)
        .unwrap();
    assert_eq!(
        store
            .check_reruns(
                "rerun-budget",
                "https://github.com/example/alpha/pull/666",
                &head_a,
            )
            .unwrap()
            .unwrap()
            .attempts,
        0
    );

    // Claim all MAX_PRE_START_RERUNS attempts across successive run_attempts.
    for attempt in 1..=MAX_PRE_START_RERUNS {
        let claimed = match store
            .claim_check_rerun(
                "rerun-budget",
                binding.clone(),
                checks.clone(),
                run(u64::from(attempt)),
                10_000 + u64::from(attempt) * 1_000,
            )
            .unwrap()
        {
            CheckRerunClaim::Claimed(record) => record,
            other @ CheckRerunClaim::Blocked(_) => {
                panic!("expected claim {attempt}, got {other:?}")
            }
        };
        assert_eq!(claimed.attempts, attempt);
    }

    // Immediately after the final rerun, seeing the same run_attempt still waits.
    let final_ts = 10_000 + u64::from(MAX_PRE_START_RERUNS) * 1_000;
    assert_eq!(
        store
            .claim_check_rerun(
                "rerun-budget",
                binding.clone(),
                checks.clone(),
                run(u64::from(MAX_PRE_START_RERUNS)),
                final_ts + 15_000,
            )
            .unwrap(),
        CheckRerunClaim::Blocked(CheckRerunBlock::Waiting)
    );

    // Once the next run_attempt also cancels pre-start (or spacing elapses), it exhausts.
    assert_eq!(
        store
            .claim_check_rerun(
                "rerun-budget",
                binding.clone(),
                checks.clone(),
                run(u64::from(MAX_PRE_START_RERUNS) + 1),
                final_ts + 20_000,
            )
            .unwrap(),
        CheckRerunClaim::Blocked(CheckRerunBlock::Exhausted)
    );
    assert_eq!(
        store
            .claim_check_rerun(
                "rerun-budget",
                binding,
                checks.clone(),
                run(u64::from(MAX_PRE_START_RERUNS)),
                final_ts + RERUN_SPACING_MS,
            )
            .unwrap(),
        CheckRerunClaim::Blocked(CheckRerunBlock::Exhausted)
    );

    // A new head starts with a fresh budget.
    let new_head = CheckRerunBinding {
        pull_url: "https://github.com/example/alpha/pull/666".into(),
        head: head_b,
    };
    assert!(matches!(
        store
            .claim_check_rerun("rerun-budget", new_head, checks, run(1), final_ts + 90_000)
            .unwrap(),
        CheckRerunClaim::Claimed(record) if record.attempts == 1
    ));
}

/// Later replies on the same head say nothing about an earlier uncertain send.
#[test]
fn an_uncertain_check_rerun_outlives_later_outcomes() {
    use nucleus_core::WorkflowRunRef;
    use nucleus_store::{CheckRerunBinding, CheckRerunClaim};

    let home = tempfile::tempdir().unwrap();
    let storage = fixture_storage(home.path());
    let mut store = Store::open(&storage).expect("open store");
    let id = "uncertain-rerun";
    let task = occupancy_task(id, "example/alpha", "normal", None);
    store
        .create_with_facts(&task, &event("created"), TaskAdmissionFacts::default())
        .unwrap();
    let binding = CheckRerunBinding {
        pull_url: "https://github.com/example/alpha/pull/667".into(),
        head: "a".repeat(40).parse().unwrap(),
    };
    let run = |run_id| WorkflowRunRef {
        run_id,
        run_attempt: 1,
    };
    let claim = |store: &mut Store, runs: Vec<WorkflowRunRef>, minute: u64| match store
        .claim_check_rerun(id, binding.clone(), Vec::new(), runs, minute * 60_000)
        .unwrap()
    {
        CheckRerunClaim::Claimed(record) => record,
        other @ CheckRerunClaim::Blocked(_) => panic!("{other:?}"),
    };
    let unsettled = |store: &Store| {
        let record = store
            .check_reruns(id, &binding.pull_url, &binding.head)
            .unwrap()
            .unwrap();
        [1, 2].map(|id| record.is_unsettled(run(id)))
    };

    // One batch: the first run's outcome is unknown, the second is refused.
    let batch = claim(&mut store, vec![run(1), run(2)], 1);
    assert_eq!(unsettled(&store), [true, true]);
    store
        .settle_check_rerun(id, &batch, vec![run(2)], 60_000)
        .unwrap();
    assert_eq!(unsettled(&store), [true, false]);
    // A deferred retry, then a refused one, leave the first send open.
    let deferred = claim(&mut store, vec![run(1)], 2);
    store.defer_check_rerun(id, &deferred, 120_000).unwrap();
    assert_eq!(unsettled(&store), [true, false]);
    let refused = claim(&mut store, vec![run(1)], 3);
    store
        .settle_check_rerun(id, &refused, vec![run(1)], 180_000)
        .unwrap();
    drop(store);
    let store = Store::open(&storage).expect("reopen store");
    assert_eq!(unsettled(&store), [true, false]);
}
