//! Shard parent threads follow the ordinary task row rule through the held shell.

use nucleus_core::{Identity, batch::Manifest, profiles::BatchPolicy};
use nucleus_store::batch::Admission;

use super::*;
use crate::tests::code_task_at_merge;

const PARENT: &str = "t-shard-row-parent";
const BATCH_TITLE: &str = "Update the fixture";

/// Store a two-shard batch through the real admission path and attach a native
/// row fixture to one of its shard executions.
async fn shard_fixture(index: usize) -> (Fixture, String) {
    let (home, service) = fixture(GitHub::new("fixture").unwrap());
    let (shard, id) = {
        let mut state = service.state.lock().await;
        let parent = Task::new(
            Identity {
                id: PARENT.into(),
                reference: "batch-fixture".into(),
                repository: REPOSITORY.into(),
                base: "main".into(),
                entry: Entry::Brief,
                origin_thread: None,
            },
            format!("---\nqueue:\n  complexity: low\n  weight: normal\n---\n\n# {BATCH_TITLE}"),
            None,
        );
        let manifest: Manifest = serde_json::from_value(json!({
            "version": 1,
            "items": [
                {"id": "item-0", "payload": {"data": "synthetic"}},
                {"id": "item-1", "payload": {"data": "synthetic"}}
            ],
        }))
        .unwrap();
        let assignment = manifest.partition(2).unwrap();
        let admission = Admission {
            policy: BatchPolicy {
                shards: 2,
                wave_size: 1,
                rotate_every_waves: Some(1),
                ..BatchPolicy::default()
            },
            manifest,
            assignment,
        };
        state
            .store
            .create_with_facts(
                &parent,
                &event("fixture"),
                TaskAdmissionFacts {
                    batch: Some(&admission),
                    ..TaskAdmissionFacts::default()
                },
            )
            .unwrap();
        let id = state.store.batch_execution_ids(PARENT).unwrap()[index].clone();
        let shard = state.store.row(&id).unwrap().unwrap().task;
        (shard, id)
    };
    (Fixture::attach(home, service, &shard).await, id)
}

async fn desire_title(fixture: &Fixture, id: &str) {
    let mut state = fixture.service.state.lock().await;
    let row = fixture.service.lookup(&state, id).unwrap();
    fixture
        .service
        .desire_title(&mut state, &row.task, row.number);
}

async fn record_wait(fixture: &Fixture, id: &str, wait: WaitReason) {
    let row = fixture.service.task(id).await.unwrap();
    fixture
        .service
        .state
        .lock()
        .await
        .observe_wait_detail(&row.task, Some(wait), None)
        .unwrap();
}

#[tokio::test]
async fn a_queued_shard_waiting_for_capacity_snoozes_its_parent_row() {
    let (fixture, id) = shard_fixture(0).await;
    let row = fixture.service.task(&id).await.unwrap();
    assert_eq!(row.task.phase(), Phase::Queued);
    record_wait(&fixture, &id, WaitReason::WorkspaceCapacity).await;
    desire_title(&fixture, &id).await;

    fixture.sync().await;
    assert_eq!(fixture.commands(), ["thread.snooze"]);
    // The shell reports the horizon on the next pass, which confirms the receipt.
    fixture.sync().await;
    assert_eq!(fixture.commands(), ["thread.snooze"]);
    let receipt = {
        let state = fixture.service.state.lock().await;
        state
            .store
            .row_snooze(&id, &fixture.thread)
            .unwrap()
            .unwrap()
    };
    assert_eq!(receipt.outcome, SnoozeOutcome::Observed);
    assert!(receipt.until_ms > crate::now_ms());
    assert!(fixture.sync().await.is_empty());
}

#[tokio::test]
async fn a_running_shard_unsnoozes_its_parent_row_to_working() {
    let (fixture, id) = shard_fixture(0).await;
    record_wait(&fixture, &id, WaitReason::WorkspaceCapacity).await;
    desire_title(&fixture, &id).await;
    fixture.sync().await;
    assert_eq!(fixture.commands(), ["thread.snooze"]);

    let start = fixture.service.fixture().start.clone();
    let (mut worker, _credential, _observation) = reservation(&id, Entry::Brief, &start);
    let instance = worker.run().unwrap().launch().instance.clone();
    worker.record_send(&instance, 1).unwrap();
    {
        let mut state = fixture.service.state.lock().await;
        let row = fixture.service.lookup(&state, &id).unwrap();
        fixture
            .service
            .commit(&mut state, &row, &worker, &event("run_reserved"), None)
            .unwrap();
    }
    fixture.child(&worker.run().unwrap().launch().thread, true);
    fixture.sync().await;
    assert_eq!(fixture.commands(), ["thread.snooze", "thread.unsnooze"]);

    let child_thread = worker.run().unwrap().launch().thread.clone();
    fixture.child(&child_thread, false);
    fixture.native.lock().unwrap().child.as_mut().unwrap()["latestRunCompletedAt"] =
        json!(native_timestamp(fixture.service.visibility_now()));
    fixture.sync().await;
    assert_eq!(
        fixture.commands(),
        ["thread.snooze", "thread.unsnooze", "thread.snooze"]
    );

    record_wait(&fixture, &id, WaitReason::Permission).await;
    fixture.sync().await;
    assert_eq!(
        fixture.commands(),
        [
            "thread.snooze",
            "thread.unsnooze",
            "thread.snooze",
            "thread.unsnooze"
        ]
    );
}

#[tokio::test]
async fn a_finished_shard_archives_its_parent_row() {
    let (fixture, id) = shard_fixture(1).await;
    desire_title(&fixture, &id).await;
    let head = fixture.service.fixture().start.clone();
    let (mut task, mut observation) = code_task_at_merge(&id, &head);
    observation.forge = Observed::Known(Forge::Merged {
        pr: task.pull_request().unwrap().clone(),
        commit: head.clone(),
    });
    assert_eq!(
        task.reconcile(&observation),
        Action::Advance(Phase::Closing)
    );
    observation.workspace = Observed::Known(nucleus_core::Workspace::Absent);
    assert!(task.finish_close(&observation));
    assert_eq!(task.phase(), Phase::Done);
    {
        let mut state = fixture.service.state.lock().await;
        let row = fixture.service.lookup(&state, &id).unwrap();
        fixture
            .service
            .commit(&mut state, &row, &task, &event("fixture"), None)
            .unwrap();
    }

    fixture.sync().await;
    assert_eq!(fixture.commands(), ["thread.archive"]);
    assert!(!fixture.native.lock().unwrap().archived_at.is_null());
    assert!(fixture.sync().await.is_empty());
}

#[tokio::test]
async fn a_shard_parent_title_leads_with_reference_shard_and_batch_title() {
    let (fixture, id) = shard_fixture(0).await;
    desire_title(&fixture, &id).await;
    let thread = fixture.thread.clone();
    let state = fixture.service.state.lock().await;
    let desired = state
        .store
        .title_state(&thread)
        .unwrap()
        .unwrap()
        .receipt
        .desired;
    let reference = state
        .store
        .row(PARENT)
        .unwrap()
        .unwrap()
        .reference()
        .into_owned();
    assert_eq!(desired, format!("{reference} · Shard 0 · {BATCH_TITLE}"));
}

#[tokio::test]
async fn an_unreadable_shard_or_parent_does_not_stop_the_task_list_or_titles() {
    let (fixture, id) = shard_fixture(0).await;
    let sibling = fixture
        .service
        .state
        .lock()
        .await
        .store
        .batch_execution_ids(PARENT)
        .unwrap()[1]
        .clone();
    let database = rusqlite::Connection::open(
        fixture
            .service
            .storage
            .database()
            .path()
            .join("engine.sqlite"),
    )
    .unwrap();
    let damage = |task: &str| {
        database
            .execute(
                "UPDATE tasks SET brief=json_set(brief, '$.text', 'Changed') WHERE id=?1",
                [task],
            )
            .unwrap()
    };

    assert_eq!(damage(&sibling), 1);
    {
        let state = fixture.service.state.lock().await;
        let parent = state.store.row(PARENT).unwrap().unwrap();
        assert_eq!(
            state
                .task_attention_with_dependencies(&parent, || Ok(false))
                .unwrap(),
            crate::attention::TaskAttention::Attention
        );
        assert!(!state.has_preparing_stalled_shard(&parent.task).unwrap());
    }

    assert_eq!(damage(PARENT), 1);
    desire_title(&fixture, &id).await;
    let state = fixture.service.state.lock().await;
    let desired = state
        .store
        .title_state(&fixture.thread)
        .unwrap()
        .expect("the healthy shard still titles its parent thread")
        .receipt
        .desired;
    assert!(desired.ends_with("Shard 0"), "{desired}");
}
