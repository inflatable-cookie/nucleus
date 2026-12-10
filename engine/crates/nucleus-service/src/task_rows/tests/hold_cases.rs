//! The parent hold as desired state, and custody of the thread's first message
//! (Spec 070 ruling 92).

use super::*;

/// A reviewer launch being prepared on a task thread that already exists.
async fn reviewing_parent_fixture() -> (Fixture, TaskRow) {
    let head = "1".repeat(40).parse().unwrap();
    let (mut task, _, mut observation) = crate::tests::reserved_reviewer(ID, &head);
    observation.host = Observed::Known(Host::Current {
        instance: task.run().unwrap().launch().instance.clone(),
        state: RunState::ParentEnded,
    });
    assert_eq!(
        task.reconcile(&observation),
        Action::Advance(Phase::Reviewing)
    );
    assert!(task.run().is_none());
    let fixture = Fixture::new(&task).await;
    let row = admit(&fixture, &task).await;
    fixture.publish_shell();
    (fixture, row)
}

/// A first launch whose task thread has not been created.
async fn first_launch_fixture() -> (Fixture, TaskRow) {
    let task = pending_task();
    let fixture = Fixture::new(&task).await;
    let row = admit(&fixture, &task).await;
    fixture.native.lock().unwrap().missing = true;
    fixture.publish_shell();
    (fixture, row)
}

async fn admit(fixture: &Fixture, task: &Task) -> TaskRow {
    let mut state = fixture.service.state.lock().await;
    state
        .store
        .create_with_facts(task, &event("fixture"), TaskAdmissionFacts::default())
        .unwrap();
    fixture.service.lookup(&state, ID).unwrap()
}

/// One preparing pass, with the wait it publishes.
async fn prepare(fixture: &Fixture, row: &TaskRow) -> Result<Action, ServiceError> {
    let service = &fixture.service;
    let worktrees = service.worktrees();
    let checkout = worktrees.registered(&service.fixture().checkout, REPOSITORY, ID)?;
    let result = service
        .reconcile_parent_hold(row, &checkout, &fixture.binding, true)
        .await
        .map(|_| Action::Wait(WaitReason::Starting));
    service
        .schedule_result(row, &result, Priority::Effect)
        .await
        .unwrap();
    result
}

async fn next(fixture: &Fixture) -> Value {
    fixture.task_view("/v1/tasks/row/next").await
}

async fn assert_waiting_on_t3(fixture: &Fixture) {
    let next = next(fixture).await;
    assert_eq!(next["attention"], "waiting", "{next}");
    assert_eq!(next["wait"], "host_unknown", "{next}");
    assert!(next["nextCheckAt"].as_u64().is_some());
}

fn command_ids(fixture: &Fixture) -> Vec<Value> {
    fixture
        .native
        .lock()
        .unwrap()
        .commands
        .iter()
        .map(|payload| payload["commandId"].clone())
        .collect()
}

#[tokio::test]
async fn a_busy_thread_gets_exactly_one_hold_once_it_is_quiet() {
    let (mut fixture, row) = reviewing_parent_fixture().await;
    {
        let mut native = fixture.native.lock().unwrap();
        native.live_holds = true;
        native.parent_runs.push(json!({
            "id":"operator-run", "status":"running", "userMessageId":"operator-message",
            "rootNodeId":"root-operator", "startedAt":native_timestamp(now_ms()),
        }));
    }
    fixture.publish_shell();
    prepare(&fixture, &row).await.unwrap();
    prepare(&fixture, &row).await.unwrap();
    assert!(fixture.commands().is_empty());

    fixture.native.lock().unwrap().finish_live_hold();
    fixture.publish_shell();
    prepare(&fixture, &row).await.unwrap();
    assert_eq!(fixture.commands(), ["message.dispatch"]);

    // The hold now shows as the thread's open turn, also after a restart.
    fixture.publish_shell();
    prepare(&fixture, &row).await.unwrap();
    fixture.restart();
    fixture.publish_shell();
    prepare(&fixture, &row).await.unwrap();
    assert_eq!(fixture.commands(), ["message.dispatch"]);
    assert!(
        fixture
            .service
            .host
            .live_parent(&fixture.binding, PROVIDER)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        fixture
            .service
            .state
            .lock()
            .await
            .store
            .current_parent_delivery(ID)
            .unwrap()
            .is_none(),
        "holds are not recorded"
    );
}

#[tokio::test]
async fn a_failed_hold_is_sent_again_and_never_asks_for_attention() {
    let (fixture, row) = reviewing_parent_fixture().await;
    // A lost reply leaves the command unconfirmed, so it keeps its ID.
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry {
            source: nucleus_hosts::HostError::Uncertain,
            ..
        })
    ));
    assert_waiting_on_t3(&fixture).await;
    assert_eq!(
        next(&fixture).await["waitDetail"],
        "Waiting for T3 task-turn confirmation."
    );
    let (result, calls) =
        nucleus_hosts::T3::count_pass_calls(Box::pin(prepare(&fixture, &row))).await;
    assert!(matches!(result, Err(ServiceError::ParentRetry { .. })));
    assert!(calls.is_empty(), "the retry backs off: {calls:?}");

    // A refused command needs a new ID.
    fixture.age_hold(60_000).await;
    fixture.native.lock().unwrap().next_reply = NextReply::Rejected;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry {
            source: nucleus_hosts::HostError::ParentHoldRejected,
            ..
        })
    ));
    assert_waiting_on_t3(&fixture).await;
    fixture.age_hold(600_000).await;
    prepare(&fixture, &row).await.unwrap();
    let ids = command_ids(&fixture);
    assert_eq!(ids[0], ids[1]);
    assert_ne!(ids[1], ids[2]);
    assert!(
        fixture
            .service
            .history(ID, None, 100)
            .await
            .unwrap()
            .iter()
            .all(|entry| !entry.content.kind.starts_with("parent_delivery"))
    );
}

#[tokio::test]
async fn an_accepted_hold_that_never_shows_gets_a_new_command() {
    let (mut fixture, row) = reviewing_parent_fixture().await;
    prepare(&fixture, &row).await.unwrap();
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    fixture.age_hold(31_000).await;
    prepare(&fixture, &row).await.unwrap();
    let ids = command_ids(&fixture);
    assert_ne!(ids[0], ids[1]);

    // A restart forgets the attempt. T3 delivers a repeated command once.
    fixture.restart();
    fixture.publish_shell();
    prepare(&fixture, &row).await.unwrap();
    assert_eq!(command_ids(&fixture)[2], ids[0]);
    assert_eq!(fixture.native.lock().unwrap().delivered_messages.len(), 2);
}

include!("../../../../nucleus-store/tests/support/legacy_milestone_schema.rs");

#[tokio::test]
async fn a_restart_after_the_upgrade_drops_an_old_pending_hold() {
    let (mut fixture, row) = reviewing_parent_fixture().await;
    let database = fixture
        .service
        .storage
        .database()
        .path()
        .join("engine.sqlite");
    let wire = json!({
        "binding":fixture.binding, "method":"continue", "provider":PROVIDER, "stage":"blocked",
        "payload":{"type":"message.dispatch", "commandId":"old-hold", "threadId":fixture.thread,
            "messageId":"old-hold-message", "text":"Starting reviewer round 1 [0000000000000000]"},
    });
    {
        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute(
            "INSERT INTO parent_deliveries (task_id, version, command, wire, due_ms, result)
             VALUES (?1, ?2, 'old-hold', ?3, 0, 'pending')",
            rusqlite::params![ID, row.version, wire.to_string()],
        )
        .unwrap();
        restore_legacy_milestone_tables(&db);
        db.pragma_update(None, "user_version", 34).unwrap();
    }

    fixture.restart();
    fixture.publish_shell();
    assert!(
        fixture
            .service
            .state
            .lock()
            .await
            .store
            .current_parent_delivery(ID)
            .unwrap()
            .is_none()
    );
    prepare(&fixture, &row).await.unwrap();
    assert_eq!(fixture.commands(), ["message.dispatch"]);
    assert_ne!(command_ids(&fixture)[0], "old-hold");
}

#[tokio::test]
async fn a_first_message_with_a_lost_reply_is_observed_not_resent() {
    let (mut fixture, row) = first_launch_fixture().await;
    fixture.native.lock().unwrap().next_reply = NextReply::Lost;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    let first = fixture.parent_record(&row).await;
    let wire: Value = serde_json::from_str(&first.wire).unwrap();
    assert_eq!(wire["method"], "create");
    assert_eq!(wire["stage"], "observing");

    fixture.restart();
    fixture.publish_shell();
    assert!(matches!(
        crate::acp::parent_due(&fixture.parent_record(&row).await),
        Err(ServiceError::ParentRetry { until, .. }) if until > tokio::time::Instant::now()
    ));
    let store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    due_frozen_delivery(&store, &row);
    prepare(&fixture, &row).await.unwrap();
    let accepted = fixture.parent_record(&row).await;
    assert_eq!(accepted.command, first.command);
    assert_eq!(accepted.result, nucleus_store::ParentResult::Accepted);
    assert_eq!(fixture.commands(), ["thread.launch"]);
}

#[tokio::test]
async fn an_absent_first_message_is_replaced_once_then_needs_attention() {
    let (mut fixture, row) = first_launch_fixture().await;
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    let first = fixture.parent_record(&row).await;
    let (result, calls) =
        nucleus_hosts::T3::count_pass_calls(Box::pin(prepare(&fixture, &row))).await;
    assert!(matches!(result, Err(ServiceError::ParentRetry { .. })));
    assert!(calls.is_empty(), "{calls:?}");

    let store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    due_frozen_delivery(&store, &row);
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    let second = fixture.parent_record(&row).await;
    assert_ne!(first.command, second.command);

    fixture.restart();
    fixture.publish_shell();
    let store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    due_frozen_delivery(&store, &row);
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentDeliveryBlocked(_))
    ));
    let blocked = next(&fixture).await;
    assert_eq!(blocked["attention"], "attention");
    assert_eq!(blocked["wait"], "host_observation_blocked");
    assert!(
        blocked["waitDetail"]
            .as_str()
            .unwrap()
            .contains("replacement message is absent")
    );
    assert!(blocked["nextCheckAt"].is_null());
    assert_eq!(fixture.commands(), ["thread.launch"; 2]);

    recheck(&fixture, &row).await;
    prepare(&fixture, &row).await.unwrap();
    assert_eq!(fixture.commands(), ["thread.launch"; 3]);
    assert_eq!(
        fixture.parent_record(&row).await.result,
        nucleus_store::ParentResult::Accepted
    );
}

async fn recheck(fixture: &Fixture, row: &TaskRow) {
    fixture
        .service
        .recheck(
            ID,
            row.version,
            &Authority::Operator {
                actor: "fixture".into(),
            },
            None,
            &crate::ControllerScope::default(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_first_message_for_another_project_is_not_replaced() {
    let (fixture, row) = first_launch_fixture().await;
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    let db = rusqlite::Connection::open(
        fixture
            .service
            .storage
            .database()
            .path()
            .join("engine.sqlite"),
    )
    .unwrap();
    db.execute(
        "UPDATE parent_deliveries
         SET wire=json_set(wire, '$.binding.projectId', 'older-native-project'), due_ms=0",
        [],
    )
    .unwrap();
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentBindingBlocked(_))
    ));
    let next = next(&fixture).await;
    assert_eq!(next["wait"], "parent_binding_blocked");
    assert!(
        next["waitDetail"]
            .as_str()
            .unwrap()
            .contains("registered T3 project")
    );
    assert_eq!(fixture.commands(), ["thread.launch"]);
}

/// T3 made the thread and refused its first message.
async fn rejected_first_message_fixture() -> (Fixture, TaskRow, nucleus_store::ParentDelivery) {
    let (fixture, row) = first_launch_fixture().await;
    fixture.native.lock().unwrap().next_reply = NextReply::Rejected;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry {
            source: nucleus_hosts::HostError::ParentHoldRejected,
            ..
        })
    ));
    let record = fixture.parent_record(&row).await;
    assert_eq!(record.result, nucleus_store::ParentResult::Pending);
    fixture.publish_shell();
    (fixture, row, record)
}

fn make_due(fixture: &Fixture, row: &TaskRow) {
    let store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    due_frozen_delivery(&store, row);
}

fn run_parent_turn(fixture: &Fixture) {
    let mut native = fixture.native.lock().unwrap();
    native.live_holds = true;
    native.parent_runs.push(json!({
        "id":"operator-run", "status":"running", "userMessageId":"operator-message",
        "rootNodeId":"root-operator", "startedAt":native_timestamp(now_ms()),
    }));
}

#[tokio::test]
async fn a_rejected_first_message_goes_to_the_new_thread_under_custody() {
    let (fixture, row, record) = rejected_first_message_fixture().await;
    let (result, calls) =
        nucleus_hosts::T3::count_pass_calls(Box::pin(prepare(&fixture, &row))).await;
    assert!(matches!(result, Err(ServiceError::ParentRetry { .. })));
    assert!(calls.is_empty(), "{calls:?}");

    make_due(&fixture, &row);
    run_parent_turn(&fixture);
    fixture.publish_shell();
    prepare(&fixture, &row).await.unwrap();
    assert_eq!(fixture.commands(), ["thread.launch"], "the thread is busy");

    fixture.native.lock().unwrap().finish_live_hold();
    fixture.publish_shell();
    prepare(&fixture, &row).await.unwrap();
    assert_eq!(fixture.commands(), ["thread.launch", "message.dispatch"]);
    {
        let commands = &fixture.native.lock().unwrap().commands;
        assert_eq!(commands[1]["commandId"], record.command);
        assert_eq!(commands[1]["text"], commands[0]["initialMessage"]["text"]);
    }
    assert_eq!(
        fixture.parent_record(&row).await.result,
        nucleus_store::ParentResult::Accepted
    );
}

#[tokio::test]
async fn a_resent_first_message_with_a_lost_reply_is_found_on_the_thread() {
    let (mut fixture, row, record) = rejected_first_message_fixture().await;
    make_due(&fixture, &row);
    fixture.native.lock().unwrap().next_reply = NextReply::Lost;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));

    fixture.restart();
    fixture.publish_shell();
    make_due(&fixture, &row);
    prepare(&fixture, &row).await.unwrap();
    let accepted = fixture.parent_record(&row).await;
    assert_eq!(accepted.command, record.command);
    assert_eq!(accepted.result, nucleus_store::ParentResult::Accepted);
    assert_eq!(fixture.commands(), ["thread.launch", "message.dispatch"]);
}

#[tokio::test]
async fn a_resent_first_message_that_stays_absent_is_replaced_once() {
    let (fixture, row, record) = rejected_first_message_fixture().await;
    make_due(&fixture, &row);
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));

    // A busy thread cannot show that the message is absent.
    make_due(&fixture, &row);
    run_parent_turn(&fixture);
    fixture.publish_shell();
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry {
            source: nucleus_hosts::HostError::ParentThreadBusy,
            ..
        })
    ));
    assert_waiting_on_t3(&fixture).await;

    // Its window already ran out, so the first quiet pass replaces it.
    fixture.native.lock().unwrap().finish_live_hold();
    fixture.publish_shell();
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    assert_ne!(fixture.parent_record(&row).await.command, record.command);

    fixture.publish_shell();
    make_due(&fixture, &row);
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentDeliveryBlocked(_))
    ));
    assert_eq!(
        fixture.commands(),
        ["thread.launch", "message.dispatch", "message.dispatch"]
    );
}

#[tokio::test]
async fn a_rejected_replacement_of_the_first_message_needs_attention() {
    let (fixture, row) = first_launch_fixture().await;
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    make_due(&fixture, &row);
    fixture.native.lock().unwrap().next_reply = NextReply::Rejected;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentDeliveryBlocked(_))
    ));
    assert_eq!(next(&fixture).await["wait"], "host_observation_blocked");
    assert_eq!(fixture.commands(), ["thread.launch"; 2]);
}

#[tokio::test]
async fn a_message_refused_twice_on_its_thread_needs_attention() {
    let (mut fixture, row, _) = rejected_first_message_fixture().await;
    make_due(&fixture, &row);
    fixture.native.lock().unwrap().next_reply = NextReply::Rejected;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentDeliveryBlocked(_))
    ));
    assert_eq!(next(&fixture).await["wait"], "host_observation_blocked");

    fixture.restart();
    fixture.publish_shell();
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentDeliveryBlocked(_))
    ));
    assert_eq!(fixture.commands(), ["thread.launch", "message.dispatch"]);

    // Recheck allows one more command.
    recheck(&fixture, &row).await;
    prepare(&fixture, &row).await.unwrap();
    assert_eq!(
        fixture.commands(),
        ["thread.launch", "message.dispatch", "message.dispatch"]
    );
    assert_eq!(
        fixture.parent_record(&row).await.result,
        nucleus_store::ParentResult::Accepted
    );
}

#[tokio::test]
async fn a_thread_refused_twice_needs_attention() {
    let (fixture, row) = first_launch_fixture().await;
    fixture.native.lock().unwrap().next_reply = NextReply::Refused;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    make_due(&fixture, &row);
    fixture.native.lock().unwrap().next_reply = NextReply::Refused;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentDeliveryBlocked(_))
    ));
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentDeliveryBlocked(_))
    ));
    assert_eq!(fixture.commands(), ["thread.launch"; 2]);
}

#[tokio::test]
async fn a_replaced_message_that_lands_late_is_still_recognised() {
    let (fixture, row, record) = rejected_first_message_fixture().await;
    let original: Value = serde_json::from_str(&record.wire).unwrap();
    make_due(&fixture, &row);
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    make_due(&fixture, &row);
    fixture.publish_shell();
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    assert_ne!(fixture.parent_record(&row).await.command, record.command);

    fixture
        .native
        .lock()
        .unwrap()
        .delivered_messages
        .push(json!({"id":original["payload"]["messageId"]}));
    make_due(&fixture, &row);
    fixture.publish_shell();
    prepare(&fixture, &row).await.unwrap();
    assert_eq!(
        fixture.parent_record(&row).await.result,
        nucleus_store::ParentResult::Accepted
    );
    assert_eq!(
        fixture.commands(),
        ["thread.launch", "message.dispatch", "message.dispatch"]
    );
}

#[tokio::test]
async fn a_hold_ends_with_closeout_and_is_not_sent_again() {
    let (fixture, row) = reviewing_parent_fixture().await;
    fixture.native.lock().unwrap().live_holds = true;
    prepare(&fixture, &row).await.unwrap();
    let service = &fixture.service;
    {
        let state = service.state.lock().await;
        assert!(service.acp_turn_view(&state, &row).unwrap().is_some());
    }
    let operator = Authority::Operator {
        actor: "fixture".into(),
    };
    let row = service
        .command(ID, &operator, Command::Cancel)
        .await
        .unwrap();
    fixture.native.lock().unwrap().finish_live_hold();
    fixture.publish_shell();
    prepare(&fixture, &row).await.unwrap();
    assert_eq!(fixture.commands(), ["message.dispatch"]);
    service.reconcile_live_parent(&row).await.unwrap();
    let state = service.state.lock().await;
    assert_eq!(service.acp_turn_view(&state, &row).unwrap(), None);
    assert!(state.parent_holds.is_empty(), "an ended hold is forgotten");
}
