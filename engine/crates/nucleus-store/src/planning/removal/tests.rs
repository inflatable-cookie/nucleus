use std::time::Duration;

use nucleus_core::{Entry, Identity};
use rusqlite::{ErrorCode, TransactionBehavior};

use super::*;
use crate::{EventDraft, TaskAdmissionFacts, settings::test_store};

#[test]
fn removal_rechecks_cleanup_after_a_competing_writer_commits() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let mut store = test_store(&home.join("engine"));
    let settings = SettingsFile::open(&home).unwrap();
    let project = "fixture-project";
    let repository = "fixture/repo";
    settings
        .edit::<Projects>(&settings.read::<Projects>().unwrap().revision, |settings| {
            settings.projects.insert(
                project.into(),
                serde_json::from_value(json!({
                    "name":"Fixture", "archived":true,
                    "repositories":[{"origin":repository,"path":home.join("repo"),"base":"main"}]
                }))
                .unwrap(),
            );
            Ok(())
        })
        .unwrap();
    let task = Task::new(
        Identity {
            id: "finished".into(),
            reference: "Fixture task".into(),
            repository: repository.into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        "Fixture".into(),
        None,
    );
    let mut value = serde_json::to_value(task).unwrap();
    value["phase"] = json!("done");
    store
        .create_with_facts(
            &serde_json::from_value(value).unwrap(),
            &EventDraft {
                at: 1,
                kind: "finished".into(),
                detail: String::new(),
            },
            TaskAdmissionFacts::default(),
        )
        .unwrap();

    // Stage the journal shape of the earlier locked close on a separate connection.
    let mut writer = Connection::open(store.connection.path().unwrap()).unwrap();
    let tx = writer
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    tx.execute(
        "INSERT INTO events (task_id, at, kind, detail)
        VALUES ('finished', 2, 'checkout_cleanup_opened', ?1)",
        [json!({
            "checkout":"/fixture/retained", "reason":"The Git worktree is locked.",
            "object":{"device":1,"inode":2,"created":{"secs_since_epoch":1,"nanos_since_epoch":0}}
        })
        .to_string()],
    )
    .unwrap();
    let obligation = tx.last_insert_rowid();
    tx.execute_batch(
        "INSERT INTO events (task_id, at, kind, detail) VALUES
         ('finished', 2, 'entered_done', ''),
         ('finished', 2, 'closed_checkout_retained', '{}'),
         ('finished', 2, 'phase_transition', '{\"from\":\"closing\",\"to\":\"done\"}');",
    )
    .unwrap();
    tx.execute(
        "INSERT INTO task_checkout_cleanup (task_id, opened) VALUES ('finished', ?1)",
        [obligation],
    )
    .unwrap();
    let preview = store
        .project_removal_preview(&settings, project, |_, _| false)
        .unwrap();
    assert!(preview.checkout_cleanups.is_empty());
    let confirmation = ProjectRemovalConfirmation {
        digest: preview.digest,
        reason: "Retire fixture".into(),
        confirmed_by: None,
        removed_at_ms: 3,
    };
    store.connection.busy_timeout(Duration::ZERO).unwrap();
    assert!(matches!(
        store.remove_project(&settings, project, confirmation.clone(), |_, _| false),
        Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == ErrorCode::DatabaseBusy
    ));
    tx.commit().unwrap();
    assert!(matches!(
        store.remove_project(&settings, project, confirmation, |_, _| false),
        Err(StoreError::ProjectCleanupPending)
    ));
    assert!(store.checkout_cleanup_pending(obligation).unwrap());
    assert!(!store.task_project_removed("finished").unwrap());
    let current = settings.read::<Projects>().unwrap();
    assert!(current.value.projects.contains_key(project));
}
