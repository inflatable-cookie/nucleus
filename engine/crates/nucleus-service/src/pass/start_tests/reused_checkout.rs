//! Tests for opt-in reused checkout folder names (nucleus#2161).

use std::{path::PathBuf, sync::Arc};

use nucleus_core::acp::{Binding as AcpBinding, session_id, task_session_id};
use nucleus_hosts::{T3, TrashCensus, parent_thread, parent_thread_for_task};
use nucleus_store::CheckoutCleanup;
use serde_json::json;

use super::*;

async fn set_reuse_checkout_folders(fixture: &Registered, enabled: bool) {
    if enabled {
        fixture
            .service
            .oxide_drive
            .set_fixture(Some(Arc::new(|_| Ok(()))));
    }
    let mut state = fixture.service.state.lock().await;
    let projects = state.settings.projects.as_mut().expect("fixture projects");
    projects
        .projects
        .get_mut("product")
        .expect("product project")
        .reuse_checkout_folders = enabled;
}

async fn mark_done(fixture: &Registered, id: &str) {
    let row = fixture.service.task(id).await.expect("row");
    let mut done = serde_json::to_value(&row.task).expect("stored task");
    done["phase"] = json!("done");
    let done: Task = serde_json::from_value(done).expect("done task");
    fixture
        .service
        .save(&row, done, &event("phase_reconciled"))
        .await
        .expect("mark done");
}

fn slot_path(fixture: &Registered, slot: u32) -> PathBuf {
    nucleus_work::reused_checkout_path(fixture.service.storage.work().path(), REPOSITORY, slot)
        .expect("reused checkout slot path")
}

async fn allocate_and_retire(fixture: &Registered, id: &str, expected: &Path) {
    let row = fixture.seed(id).await;
    assert!(fixture.allocate(&row).await.unwrap().is_some());
    assert_eq!(
        fixture
            .service
            .task_checkout_path(REPOSITORY, id)
            .await
            .unwrap(),
        expected
    );
    git(
        &fixture.checkout,
        &["worktree", "remove", "--force", expected.to_str().unwrap()],
    );
    mark_done(fixture, id).await;
}

/// Acceptance 1: two tasks given the same reused name one after another get
/// different ACP session IDs and T3 parent thread IDs; the second task never
/// observes or binds the first task's session or thread.
#[tokio::test]
async fn consecutive_tasks_on_reused_name_get_distinct_sessions_and_threads() {
    let fixture = registered().await;
    set_reuse_checkout_folders(&fixture, true).await;
    fixture
        .service
        .set_fixture_reused_slot_census(Some(Arc::new(|| Ok(TrashCensus::fixture_quiet()))));

    let first = fixture.seed("t-first-reused").await;
    assert!(fixture.allocate(&first).await.unwrap().is_some());
    let first_path = fixture
        .service
        .task_checkout_path(REPOSITORY, "t-first-reused")
        .await
        .unwrap();
    let expected_slot1 = slot_path(&fixture, 1);
    assert_eq!(first_path, expected_slot1);

    fixture
        .service
        .ensure_parent_reader("t-first-reused", &first_path)
        .await
        .unwrap();
    let first_session = task_session_id(&first_path, "t-first-reused");
    let first_parent = parent_thread_for_task(&first_path, "t-first-reused");
    assert_ne!(first_session, session_id(&first_path));
    assert_ne!(first_parent, parent_thread(&first_path));

    // Retire first task and remove its worktree completely.
    git(
        &fixture.checkout,
        &[
            "worktree",
            "remove",
            "--force",
            first_path.to_str().unwrap(),
        ],
    );
    assert!(!first_path.exists());
    mark_done(&fixture, "t-first-reused").await;

    // Second task claims the exact same reused folder name.
    let second = fixture.seed("t-second-reused").await;
    assert!(fixture.allocate(&second).await.unwrap().is_some());
    let second_path = fixture
        .service
        .task_checkout_path(REPOSITORY, "t-second-reused")
        .await
        .unwrap();
    assert_eq!(second_path, expected_slot1);

    fixture
        .service
        .ensure_parent_reader("t-second-reused", &second_path)
        .await
        .unwrap();
    let second_session = task_session_id(&second_path, "t-second-reused");
    let second_parent = parent_thread_for_task(&second_path, "t-second-reused");
    assert_ne!(first_session, second_session);
    assert_ne!(first_parent, second_parent);

    // Binding and parent launch for task 2 target task 2's thread, never task 1's.
    let route = fixture
        .service
        .project_for(second.task.identity())
        .await
        .unwrap();
    let worktrees = fixture.service.worktrees();
    let second_checkout = fixture
        .service
        .task_checkout(&worktrees, &route.checkout, REPOSITORY, "t-second-reused")
        .await
        .unwrap();
    let second_binding = fixture
        .service
        .checkout_binding(second.task.identity(), &route, &second_checkout)
        .await
        .unwrap();
    assert_eq!(second_binding.parent_thread(), second_parent);
    assert_ne!(second_binding.parent_thread(), first_parent);

    let launch = T3::prepare_parent_launch(
        &second_binding,
        "nucleus-rust",
        "Second task",
        "Work prompt",
        None,
    );
    assert_eq!(launch.thread_id(), Some(second_parent.as_str()));
    assert_ne!(launch.thread_id(), Some(first_parent.as_str()));

    // The checkout-keyed ACP binding file now belongs exclusively to task 2.
    let bindings_dir = fixture
        .service
        .storage
        .database()
        .path()
        .join("acp-bindings");
    let path_binding_file = bindings_dir.join(format!("{}.json", session_id(&second_path)));
    let current_binding: AcpBinding =
        serde_json::from_slice(&std::fs::read(&path_binding_file).unwrap()).unwrap();
    assert_eq!(current_binding.task_id, "t-second-reused");
    assert_eq!(current_binding.session_id, second_session);
    assert_ne!(current_binding.session_id, first_session);
}

/// Acceptance 2 (part A): a name is skipped while an old folder, trash entry,
/// quarantined checkout, or unfinished cleanup obligation exists for it.
#[tokio::test]
async fn reused_name_skips_folder_trash_quarantine_and_cleanup_obligation() {
    let fixture = registered().await;
    set_reuse_checkout_folders(&fixture, true).await;
    fixture
        .service
        .set_fixture_reused_slot_census(Some(Arc::new(|| Ok(TrashCensus::fixture_quiet()))));

    let slot1 = slot_path(&fixture, 1);
    let slot2 = slot_path(&fixture, 2);
    let bucket = slot1.parent().unwrap().to_path_buf();
    let bucket_name = bucket.file_name().unwrap().to_str().unwrap().to_owned();
    std::fs::create_dir_all(&bucket).unwrap();

    // Retained/dirty folder on disk at slot 1 -> skips to slot 2.
    std::fs::create_dir_all(&slot1).unwrap();
    allocate_and_retire(&fixture, "t-skip-folder", &slot2).await;
    std::fs::remove_dir_all(&slot1).unwrap();

    // Trash entry for a prior task that recorded slot 1 -> skips to slot 2.
    let prior = fixture.seed("t-prior-trash").await;
    assert!(
        fixture
            .service
            .state
            .lock()
            .await
            .store
            .claim_checkout_path(&prior.task.identity().id, &slot1)
            .unwrap()
    );
    mark_done(&fixture, "t-prior-trash").await;
    let trash_dir = fixture
        .service
        .storage
        .work()
        .path()
        .join(".trash")
        .join(format!("{bucket_name}-t-prior-trash-1000-1"));
    std::fs::create_dir_all(&trash_dir).unwrap();
    allocate_and_retire(&fixture, "t-skip-trash", &slot2).await;
    std::fs::remove_dir_all(&trash_dir).unwrap();

    // Quarantined checkout for a prior task that recorded slot 1 -> skips to slot 2.
    let quarantine_dir = fixture
        .service
        .storage
        .scratch()
        .path()
        .join("quarantine")
        .join("t-prior-trash-1000");
    std::fs::create_dir_all(&quarantine_dir).unwrap();
    allocate_and_retire(&fixture, "t-skip-quarantine", &slot2).await;
    std::fs::remove_dir_all(&quarantine_dir).unwrap();

    // Unfinished checkout cleanup obligation for slot 1 -> skips to slot 2.
    let t_cleanup_owner = fixture.seed("t-cleanup-owner").await;
    assert!(
        fixture
            .service
            .state
            .lock()
            .await
            .store
            .open_checkout_cleanup(
                &t_cleanup_owner.task.identity().id,
                CheckoutCleanup {
                    checkout: slot1.to_str().unwrap().into(),
                    reason: "Retained changes".into(),
                },
                None,
                1000,
            )
            .unwrap()
    );
    mark_done(&fixture, "t-cleanup-owner").await;
    allocate_and_retire(&fixture, "t-skip-cleanup", &slot2).await;
}

/// Acceptance 2 (part B): a live cwd process skips to the next slot, stale
/// unlocked git worktree metadata is pruned first, and an unprovable census
/// falls back to `ns-<task id>`.
#[tokio::test]
async fn reused_name_skips_live_cwd_prunes_stale_git_metadata_and_falls_back() {
    let fixture = registered().await;
    set_reuse_checkout_folders(&fixture, true).await;

    let slot1 = slot_path(&fixture, 1);
    let slot2 = slot_path(&fixture, 2);
    std::fs::create_dir_all(slot1.parent().unwrap()).unwrap();

    // Live process with cwd under slot 1 -> skips to slot 2.
    let cwd_under_slot1 = slot1.join("sub");
    fixture
        .service
        .set_fixture_reused_slot_census(Some(Arc::new(move || {
            Ok(TrashCensus::fixture_cwd(&cwd_under_slot1))
        })));
    allocate_and_retire(&fixture, "t-skip-cwd", &slot2).await;

    // Stale unlocked git worktree registration for slot 1 is pruned first -> reuses slot 1.
    fixture
        .service
        .set_fixture_reused_slot_census(Some(Arc::new(|| Ok(TrashCensus::fixture_quiet()))));
    git(
        &fixture.checkout,
        &[
            "worktree",
            "add",
            "-b",
            "ns-stale-owner",
            slot1.to_str().unwrap(),
            fixture.local.as_str(),
        ],
    );
    std::fs::remove_dir_all(&slot1).unwrap();
    allocate_and_retire(&fixture, "t-prunes-stale", &slot1).await;

    // Unprovable census (unreadable process cwd) -> falls back to ns-<task id>.
    fixture
        .service
        .set_fixture_reused_slot_census(Some(Arc::new(|| {
            Ok(TrashCensus::fixture_unreadable_child())
        })));
    let t_fallback = fixture.seed("t-unprovable-fallback").await;
    assert!(fixture.allocate(&t_fallback).await.unwrap().is_some());
    assert_eq!(
        fixture
            .service
            .task_checkout_path(REPOSITORY, "t-unprovable-fallback")
            .await
            .unwrap(),
        nucleus_work::checkout_path(
            fixture.service.storage.work().path(),
            REPOSITORY,
            "t-unprovable-fallback",
        )
    );
}

/// Acceptance 3: a crash after the durable claim and before worktree creation
/// never leaves two tasks on one path after restart.
#[tokio::test]
async fn crash_after_claim_before_worktree_creation_prevents_shared_path_on_restart() {
    let fixture = registered().await;
    set_reuse_checkout_folders(&fixture, true).await;
    fixture
        .service
        .set_fixture_reused_slot_census(Some(Arc::new(|| Ok(TrashCensus::fixture_quiet()))));

    let slot1 = slot_path(&fixture, 1);
    let slot2 = slot_path(&fixture, 2);

    // Task 1 durably claims slot 1, then crashes before creating the worktree.
    let task1 = fixture.seed("t-crash-1").await;
    assert!(
        fixture
            .service
            .state
            .lock()
            .await
            .store
            .claim_checkout_path("t-crash-1", &slot1)
            .unwrap()
    );
    assert!(!slot1.exists(), "simulated crash before worktree creation");

    // Simulate restart by reopening the SQLite store against the same database.
    {
        let reopened = nucleus_store::Store::open(&fixture.service.storage).unwrap();
        fixture.service.state.lock().await.store = reopened;
    }

    // After restart, task 2 allocates first: it must NOT steal slot 1 even though
    // slot 1 does not exist on disk yet.
    let task2 = fixture.seed("t-crash-2").await;
    assert!(fixture.allocate(&task2).await.unwrap().is_some());
    let task2_path = fixture
        .service
        .task_checkout_path(REPOSITORY, "t-crash-2")
        .await
        .unwrap();
    assert_eq!(task2_path, slot2);
    assert!(slot2.exists());

    // Now task 1 resumes and allocates: it keeps its claimed slot 1.
    assert!(fixture.allocate(&task1).await.unwrap().is_some());
    let task1_path = fixture
        .service
        .task_checkout_path(REPOSITORY, "t-crash-1")
        .await
        .unwrap();
    assert_eq!(task1_path, slot1);
    assert!(slot1.exists());
    assert_ne!(task1_path, task2_path);
}

/// Acceptance 4 (part A): with the setting off, or for existing unrecorded tasks,
/// paths and IDs are identical to today; turning the setting off returns new
/// tasks to `ns-<task id>` while existing tasks keep their recorded path.
#[tokio::test]
async fn setting_off_and_legacy_tasks_preserve_paths_and_ids() {
    let fixture = registered().await;
    fixture
        .service
        .set_fixture_reused_slot_census(Some(Arc::new(|| Ok(TrashCensus::fixture_quiet()))));

    let t_off = fixture.seed("t-setting-off").await;
    assert!(fixture.allocate(&t_off).await.unwrap().is_some());
    let off_path = fixture
        .service
        .task_checkout_path(REPOSITORY, "t-setting-off")
        .await
        .unwrap();
    let expected_off = nucleus_work::checkout_path(
        fixture.service.storage.work().path(),
        REPOSITORY,
        "t-setting-off",
    );
    assert_eq!(off_path, expected_off);
    assert_eq!(
        task_session_id(&off_path, "t-setting-off"),
        session_id(&off_path)
    );
    assert_eq!(
        parent_thread_for_task(&off_path, "t-setting-off"),
        parent_thread(&off_path)
    );

    // Existing legacy task with NULL checkout_path falls back to checkout_path().
    let _legacy = fixture.seed("t-legacy-unrecorded").await;
    assert_eq!(
        fixture
            .service
            .state
            .lock()
            .await
            .store
            .task_checkout_path("t-legacy-unrecorded")
            .unwrap(),
        None
    );
    let legacy_path = fixture
        .service
        .task_checkout_path(REPOSITORY, "t-legacy-unrecorded")
        .await
        .unwrap();
    assert_eq!(
        legacy_path,
        nucleus_work::checkout_path(
            fixture.service.storage.work().path(),
            REPOSITORY,
            "t-legacy-unrecorded",
        )
    );
    assert_eq!(
        task_session_id(&legacy_path, "t-legacy-unrecorded"),
        session_id(&legacy_path)
    );
    assert_eq!(
        parent_thread_for_task(&legacy_path, "t-legacy-unrecorded"),
        parent_thread(&legacy_path)
    );

    // Enable -> slot 1; disable -> existing keeps slot 1, new task gets ns-<id>.
    set_reuse_checkout_folders(&fixture, true).await;
    let t_reused = fixture.seed("t-reused-kept").await;
    assert!(fixture.allocate(&t_reused).await.unwrap().is_some());
    let slot1 = slot_path(&fixture, 1);
    assert_eq!(
        fixture
            .service
            .task_checkout_path(REPOSITORY, "t-reused-kept")
            .await
            .unwrap(),
        slot1
    );

    set_reuse_checkout_folders(&fixture, false).await;
    let t_after_off = fixture.seed("t-after-off").await;
    assert!(fixture.allocate(&t_after_off).await.unwrap().is_some());
    assert_eq!(
        fixture
            .service
            .task_checkout_path(REPOSITORY, "t-after-off")
            .await
            .unwrap(),
        nucleus_work::checkout_path(
            fixture.service.storage.work().path(),
            REPOSITORY,
            "t-after-off",
        )
    );
    assert_eq!(
        fixture
            .service
            .task_checkout_path(REPOSITORY, "t-reused-kept")
            .await
            .unwrap(),
        slot1,
        "existing task keeps its recorded reused path after setting is turned off"
    );
}

/// Acceptance 4 (part B): terminal archive reverse lookup works for both
/// recorded reused paths and legacy unrecorded `ns-` paths.
#[tokio::test]
async fn reverse_archive_lookup_reopens_recorded_reused_and_legacy_paths() {
    let fixture = registered().await;
    set_reuse_checkout_folders(&fixture, true).await;
    fixture
        .service
        .set_fixture_reused_slot_census(Some(Arc::new(|| Ok(TrashCensus::fixture_quiet()))));

    let t_reused = fixture.seed("t-archive-reused").await;
    assert!(fixture.allocate(&t_reused).await.unwrap().is_some());
    let slot1 = slot_path(&fixture, 1);
    let _t_legacy = fixture.seed("t-archive-legacy").await;
    let legacy_path = nucleus_work::checkout_path(
        fixture.service.storage.work().path(),
        REPOSITORY,
        "t-archive-legacy",
    );

    mark_done(&fixture, "t-archive-reused").await;
    mark_done(&fixture, "t-archive-legacy").await;
    let reused_row = fixture.service.task("t-archive-reused").await.unwrap();
    let legacy_row = fixture.service.task("t-archive-legacy").await.unwrap();

    let mut state = fixture.service.state.lock().await;
    assert!(
        state
            .store
            .set_archive_settled("t-archive-reused", reused_row.version, true)
            .unwrap()
    );
    assert!(
        state
            .store
            .set_archive_settled("t-archive-legacy", legacy_row.version, true)
            .unwrap()
    );
    let reused_parent = parent_thread_for_task(&slot1, "t-archive-reused");
    let legacy_parent = parent_thread(&legacy_path);
    fixture.service.reopen_terminal_archives(
        &mut state,
        vec![
            (reused_parent, slot1.clone()),
            (legacy_parent, legacy_path.clone()),
        ],
    );
    assert!(
        state.store.terminal_archive_pending(&reused_row).unwrap(),
        "reused-name task archive reopened via recorded checkout_path lookup"
    );
    assert!(
        state.store.terminal_archive_pending(&legacy_row).unwrap(),
        "legacy task archive reopened via ns- fallback"
    );
}

/// Acceptance 4: enabling the setting is refused, and allocation falls back to
/// `ns-<task id>`, whenever the worktrees root is not on Oxide's permanent
/// drive (different device, Oxide missing or unavailable); allowed when device
/// identity matches.
#[tokio::test]
async fn oxide_permanent_drive_gate_controls_setting_and_allocation() {
    let fixture = registered().await;
    fixture
        .service
        .set_fixture_reused_slot_census(Some(Arc::new(|| Ok(TrashCensus::fixture_quiet()))));
    let slot1 = slot_path(&fixture, 1);
    let pool_json = serde_json::to_vec(&json!({
        "schema": "oxide.pool.describe/1",
        "removable": { "mount_point": "/fixture/permanent-drive", "mode": "permanent", "available": true }
    }))
    .unwrap();

    // 4a. Allowed: matching st_dev on permanent available Oxide drive.
    let allowed_json = pool_json.clone();
    let allowed = crate::oxide_drive::parse_and_check_drive(
        &allowed_json,
        fixture.service.storage.work().path(),
        |_| Ok(77),
        |_| Ok(77),
    );
    assert_eq!(allowed, Ok(()));
    fixture
        .service
        .oxide_drive
        .set_fixture(Some(Arc::new(move |root| {
            crate::oxide_drive::parse_and_check_drive(&allowed_json, root, |_| Ok(77), |_| Ok(77))
        })));
    {
        let mut projects = fixture
            .service
            .state
            .lock()
            .await
            .settings
            .projects
            .clone()
            .unwrap();
        let mut edits = projects.projects["product"].clone();
        edits.reuse_checkout_folders = true;
        crate::web::edit_registered_project(&mut projects, "product".into(), edits, &allowed)
            .unwrap();
        fixture.service.state.lock().await.settings.projects = Some(projects);
    }
    allocate_and_retire(&fixture, "t-oxide-allowed", &slot1).await;

    // 4b. Different volume (st_dev mismatch): setting refused & allocation falls back.
    let diff_vol = crate::oxide_drive::parse_and_check_drive(
        &pool_json,
        fixture.service.storage.work().path(),
        |_| Ok(2),
        |_| Ok(1),
    );
    assert!(diff_vol.is_err());
    {
        let mut projects = fixture
            .service
            .state
            .lock()
            .await
            .settings
            .projects
            .clone()
            .unwrap();
        let mut new_project = projects.projects["product"].clone();
        new_project.reuse_checkout_folders = true;
        let err = crate::web::edit_registered_project(
            &mut projects,
            "new-project".into(),
            new_project,
            &diff_vol,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            nucleus_store::StorageError::InvalidSettings(_)
        ));
    }
    fixture
        .service
        .oxide_drive
        .set_fixture(Some(Arc::new(move |root| {
            crate::oxide_drive::parse_and_check_drive(&pool_json, root, |_| Ok(2), |_| Ok(1))
        })));
    let t_diff = fixture.seed("t-oxide-diff-vol").await;
    assert!(fixture.allocate(&t_diff).await.unwrap().is_some());
    assert_eq!(
        fixture
            .service
            .task_checkout_path(REPOSITORY, "t-oxide-diff-vol")
            .await
            .unwrap(),
        nucleus_work::checkout_path(
            fixture.service.storage.work().path(),
            REPOSITORY,
            "t-oxide-diff-vol",
        )
    );
}

/// Acceptance 4 (part B): when Oxide is missing or unavailable, allocation
/// falls back to `ns-<task id>` even when the project setting is enabled.
#[tokio::test]
async fn oxide_missing_or_unavailable_falls_back_to_default_checkout() {
    let fixture = registered().await;
    set_reuse_checkout_folders(&fixture, true).await;
    fixture
        .service
        .set_fixture_reused_slot_census(Some(Arc::new(|| Ok(TrashCensus::fixture_quiet()))));

    fixture
        .service
        .oxide_drive
        .set_fixture(Some(Arc::new(|_| Err("Oxide is unavailable.".to_owned()))));
    let t_missing = fixture.seed("t-oxide-missing").await;
    assert!(fixture.allocate(&t_missing).await.unwrap().is_some());
    assert_eq!(
        fixture
            .service
            .task_checkout_path(REPOSITORY, "t-oxide-missing")
            .await
            .unwrap(),
        nucleus_work::checkout_path(
            fixture.service.storage.work().path(),
            REPOSITORY,
            "t-oxide-missing",
        )
    );
}

/// Regression: when a finished task's archive is reopened after an active
/// successor has claimed the same reused folder name, the finished task's
/// terminal pass must not touch the successor's checkout or open a cleanup
/// obligation against it.
#[tokio::test]
async fn reopened_terminal_archive_does_not_open_cleanup_against_active_successor() {
    let fixture = registered().await;
    set_reuse_checkout_folders(&fixture, true).await;
    fixture
        .service
        .set_fixture_reused_slot_census(Some(Arc::new(|| Ok(TrashCensus::fixture_quiet()))));

    let slot1 = slot_path(&fixture, 1);
    allocate_and_retire(&fixture, "t-old-reopened", &slot1).await;
    let old_row = fixture.service.task("t-old-reopened").await.unwrap();
    {
        let state = fixture.service.state.lock().await;
        assert!(
            state
                .store
                .set_archive_settled("t-old-reopened", old_row.version, true)
                .unwrap()
        );
    }

    // Active successor claims slot 1 and creates a live worktree there.
    let successor = fixture.seed("t-active-successor").await;
    assert!(fixture.allocate(&successor).await.unwrap().is_some());
    assert_eq!(
        fixture
            .service
            .task_checkout_path(REPOSITORY, "t-active-successor")
            .await
            .unwrap(),
        slot1
    );
    assert!(slot1.exists());

    // Reopen t-old's archive via reopen_terminal_archives, then run archive_done.
    let old_parent = parent_thread_for_task(&slot1, "t-old-reopened");
    {
        let mut state = fixture.service.state.lock().await;
        fixture
            .service
            .reopen_terminal_archives(&mut state, vec![(old_parent, slot1.clone())]);
        assert!(state.store.terminal_archive_pending(&old_row).unwrap());
    }
    fixture.service.host.fixture_held_shell(&json!({
        "kind": "snapshot",
        "snapshot": { "snapshotSequence": 1, "projects": [], "threads": [] }
    }));
    let action = fixture.service.archive_done(&old_row).await.unwrap();
    assert_eq!(action, Action::Nothing);

    // No cleanup obligation was opened for t-old, and t-active-successor's worktree is intact.
    assert!(
        fixture
            .service
            .state
            .lock()
            .await
            .store
            .checkout_cleanup("t-old-reopened")
            .unwrap()
            .is_none(),
        "reopened terminal pass must not open a cleanup obligation against successor's checkout"
    );
    assert!(slot1.exists());
    assert_eq!(
        git(&slot1, &["symbolic-ref", "--short", "HEAD"]),
        "ns-t-active-successor"
    );
}

/// Regression: even after the successor task finishes (done) with its worktree
/// still awaiting retirement, a reopened archive pass for the earlier task
/// must not open a cleanup obligation against the successor's folder, and the
/// successor's own terminal pass must still retire its folder cleanly.
#[tokio::test]
async fn reopened_terminal_archive_does_not_open_cleanup_against_done_successor() {
    let mut fixture = registered().await;
    set_reuse_checkout_folders(&fixture, true).await;
    fixture
        .service
        .set_fixture_reused_slot_census(Some(Arc::new(|| Ok(TrashCensus::fixture_quiet()))));

    let slot1 = slot_path(&fixture, 1);
    allocate_and_retire(&fixture, "t-old-done-succ", &slot1).await;
    let old_row = fixture.service.task("t-old-done-succ").await.unwrap();
    {
        let state = fixture.service.state.lock().await;
        assert!(
            state
                .store
                .set_archive_settled("t-old-done-succ", old_row.version, true)
                .unwrap()
        );
    }

    // Successor claims slot 1, creates its worktree, and reaches Done BEFORE retiring it.
    let successor = fixture.seed("t-done-successor").await;
    assert!(fixture.allocate(&successor).await.unwrap().is_some());
    assert_eq!(
        fixture
            .service
            .task_checkout_path(REPOSITORY, "t-done-successor")
            .await
            .unwrap(),
        slot1
    );
    let mut done_successor = serde_json::to_value(&successor.task).unwrap();
    done_successor["phase"] = json!("done");
    let done_successor: Task = serde_json::from_value(done_successor).unwrap();
    fixture
        .service
        .save(&successor, done_successor, &event("done_without_pr"))
        .await
        .unwrap();
    let successor_row = fixture.service.task("t-done-successor").await.unwrap();
    assert!(slot1.exists());

    // Reopen t-old's archive and run archive_done while t-done-successor still holds slot 1.
    let old_parent = parent_thread_for_task(&slot1, "t-old-done-succ");
    {
        let mut state = fixture.service.state.lock().await;
        fixture
            .service
            .reopen_terminal_archives(&mut state, vec![(old_parent, slot1.clone())]);
        assert!(state.store.terminal_archive_pending(&old_row).unwrap());
    }
    let (forge, _forge) = crate::pass::tests::publish_checkout_forge(fixture.local.clone()).await;
    fixture.service.forge = forge;
    let route = fixture
        .service
        .project_for(successor_row.task.identity())
        .await
        .unwrap();
    let successor_parent = parent_thread_for_task(&slot1, "t-done-successor");
    let archived_rows = vec![json!({
        "id": successor_parent,
        "projectId": route.host_project,
        "branch": "ns-t-done-successor",
        "worktreePath": slot1.to_str().unwrap(),
        "archivedAt": "2026-11-27T12:00:00Z",
        "deletedAt": null,
        "status": "completed",
        "activeRunId": null,
        "pendingRuntimeRequest": null,
        "pendingBackgroundTasks": []
    })];
    let (host, native) = crate::tests::native_fixture(move |request| {
        crate::tests::archive_snapshot_reply(request, 1, &archived_rows)
    })
    .await;
    host.fixture_held_shell(&json!({
        "kind": "snapshot",
        "snapshot": { "snapshotSequence": 1, "projects": [], "threads": [] }
    }));
    fixture.service.host = host;
    assert_eq!(
        fixture.service.archive_done(&old_row).await.unwrap(),
        Action::Nothing
    );
    assert!(
        fixture
            .service
            .state
            .lock()
            .await
            .store
            .checkout_cleanup("t-old-done-succ")
            .unwrap()
            .is_none(),
        "reopened old task must not open cleanup obligation against done successor"
    );
    assert!(slot1.exists());

    // The done successor still owns slot 1 and its own terminal pass retires it.
    assert_eq!(
        fixture.service.archive_done(&successor_row).await.unwrap(),
        Action::Nothing
    );
    assert!(
        !slot1.exists(),
        "done successor's own terminal pass must still retire its folder"
    );
    native.abort();
}

async fn apply_command(fixture: &Registered, id: &str, command: nucleus_core::Command, kind: &str) {
    let row = fixture.service.task(id).await.expect("row");
    let operator = nucleus_core::Authority::Operator {
        actor: "operator".into(),
    };
    let observation = nucleus_core::Observation {
        host: Observed::Unknown,
        forge: Observed::Unknown,
        workspace: Observed::Unknown,
    };
    let mut updated = row.task.clone();
    updated
        .command(command, &operator, &observation)
        .expect("command");
    fixture
        .service
        .save(&row, updated, &event(kind))
        .await
        .expect("save command");
}

async fn attach_archived_parent_host(
    fixture: &mut Registered,
    id: &str,
    checkout: &Path,
) -> (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>) {
    let (forge, forge_handle) =
        crate::pass::tests::publish_checkout_forge(fixture.local.clone()).await;
    fixture.service.forge = forge;
    let row = fixture.service.task(id).await.expect("row");
    let route = fixture
        .service
        .project_for(row.task.identity())
        .await
        .expect("route");
    let parent = parent_thread_for_task(checkout, id);
    let archived_rows = vec![json!({
        "id": parent,
        "projectId": route.host_project,
        "branch": format!("ns-{id}"),
        "worktreePath": checkout.to_str().unwrap(),
        "archivedAt": "2026-11-27T12:00:00Z",
        "deletedAt": null,
        "status": "completed",
        "activeRunId": null,
        "pendingRuntimeRequest": null,
        "pendingBackgroundTasks": []
    })];
    let (host, native) = crate::tests::native_fixture(move |request| {
        crate::tests::archive_snapshot_reply(request, 1, &archived_rows)
    })
    .await;
    host.fixture_held_shell(&json!({
        "kind": "snapshot",
        "snapshot": { "snapshotSequence": 1, "projects": [], "threads": [] }
    }));
    fixture.service.host = host;
    (forge_handle, native)
}

/// Regression: when task A uses `-01` and is cancelled, task B uses `-01`,
/// finishes and retires it, and A is reopened (`Move(Working)`), A's stale
/// recorded path must be cleared on reopen so A re-runs the free-name proof,
/// claims ownership of `-01`, and retires its folder when A finishes again.
#[tokio::test]
async fn reopened_task_after_successor_retired_reclaims_ownership_and_retires_folder() {
    let mut fixture = registered().await;
    set_reuse_checkout_folders(&fixture, true).await;
    fixture
        .service
        .set_fixture_reused_slot_census(Some(Arc::new(|| Ok(TrashCensus::fixture_quiet()))));

    let slot1 = slot_path(&fixture, 1);

    // Task A claims slot 1, then is cancelled and its worktree retired.
    let task_a = fixture.seed("t-reopen-a").await;
    assert!(fixture.allocate(&task_a).await.unwrap().is_some());
    assert_eq!(
        fixture
            .service
            .task_checkout_path(REPOSITORY, "t-reopen-a")
            .await
            .unwrap(),
        slot1
    );
    apply_command(
        &fixture,
        "t-reopen-a",
        nucleus_core::Command::Cancel,
        "cancelled",
    )
    .await;
    git(
        &fixture.checkout,
        &["worktree", "remove", "--force", slot1.to_str().unwrap()],
    );
    assert!(!slot1.exists());

    // Task B claims slot 1, finishes, and retires it.
    allocate_and_retire(&fixture, "t-reopen-b", &slot1).await;
    assert!(!slot1.exists());

    // Reopen task A via Move(Working): stale checkout_path must be cleared because B owns slot 1.
    apply_command(
        &fixture,
        "t-reopen-a",
        nucleus_core::Command::Move(Phase::Working),
        "moved",
    )
    .await;
    assert!(
        fixture
            .service
            .state
            .lock()
            .await
            .store
            .task_checkout_path("t-reopen-a")
            .unwrap()
            .is_none(),
        "reopening A after B owned slot 1 must clear A's stale recorded path"
    );

    // A allocates again: proves slot 1 free, claims slot 1, and becomes latest owner.
    let task_a = fixture.service.task("t-reopen-a").await.unwrap();
    assert!(fixture.allocate(&task_a).await.unwrap().is_some());
    assert_eq!(
        fixture
            .service
            .task_checkout_path(REPOSITORY, "t-reopen-a")
            .await
            .unwrap(),
        slot1
    );
    assert!(slot1.exists());

    // Cancel A again and run its terminal archive pass: A must retire and delete slot 1.
    apply_command(
        &fixture,
        "t-reopen-a",
        nucleus_core::Command::Cancel,
        "cancelled",
    )
    .await;
    let task_a = fixture.service.task("t-reopen-a").await.unwrap();
    let (forge_handle, native) =
        attach_archived_parent_host(&mut fixture, "t-reopen-a", &slot1).await;

    assert_eq!(
        fixture.service.archive_done(&task_a).await.unwrap(),
        Action::Nothing
    );
    assert!(
        !slot1.exists(),
        "reopened task A must retire and delete its folder after reclaiming ownership"
    );
    forge_handle.abort();
    native.abort();
}

/// Regression: if task B finished on `-01` and its folder is still on disk when
/// cancelled task A is reopened, A must not be handed B's occupied `-01` path
/// and must instead allocate `-02`.
#[tokio::test]
async fn reopened_task_while_done_successor_folder_exists_allocates_fresh_slot() {
    let fixture = registered().await;
    set_reuse_checkout_folders(&fixture, true).await;
    fixture
        .service
        .set_fixture_reused_slot_census(Some(Arc::new(|| Ok(TrashCensus::fixture_quiet()))));

    let slot1 = slot_path(&fixture, 1);
    let slot2 = slot_path(&fixture, 2);

    // Task A claims slot 1, is cancelled, and its worktree is retired.
    let task_a = fixture.seed("t-reopen-occ-a").await;
    assert!(fixture.allocate(&task_a).await.unwrap().is_some());
    apply_command(
        &fixture,
        "t-reopen-occ-a",
        nucleus_core::Command::Cancel,
        "cancelled",
    )
    .await;
    git(
        &fixture.checkout,
        &["worktree", "remove", "--force", slot1.to_str().unwrap()],
    );

    // Task B claims slot 1 and finishes, leaving its worktree on disk (not yet retired).
    let task_b = fixture.seed("t-reopen-occ-b").await;
    assert!(fixture.allocate(&task_b).await.unwrap().is_some());
    assert_eq!(
        fixture
            .service
            .task_checkout_path(REPOSITORY, "t-reopen-occ-b")
            .await
            .unwrap(),
        slot1
    );
    mark_done(&fixture, "t-reopen-occ-b").await;
    assert!(slot1.exists());

    // Reopen task A while B's folder still exists at slot 1.
    apply_command(
        &fixture,
        "t-reopen-occ-a",
        nucleus_core::Command::Move(Phase::Working),
        "moved",
    )
    .await;

    // A must skip occupied slot 1 and allocate slot 2; B's worktree at slot 1 stays untouched.
    let task_a = fixture.service.task("t-reopen-occ-a").await.unwrap();
    assert!(fixture.allocate(&task_a).await.unwrap().is_some());
    assert_eq!(
        fixture
            .service
            .task_checkout_path(REPOSITORY, "t-reopen-occ-a")
            .await
            .unwrap(),
        slot2
    );
    assert!(slot1.exists());
    assert!(slot2.exists());
    assert_eq!(
        git(&slot1, &["symbolic-ref", "--short", "HEAD"]),
        "ns-t-reopen-occ-b"
    );
    assert_eq!(
        git(&slot2, &["symbolic-ref", "--short", "HEAD"]),
        "ns-t-reopen-occ-a"
    );
}
