use super::*;

#[tokio::test]
async fn failed_snooze_waits_for_later_shell_evidence() {
    let pending = pending_task();
    let fixture = Fixture::new(&pending).await;
    {
        let mut state = fixture.service.state.lock().await;
        state
            .store
            .create_with_facts(
                &pending,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        fixture.service.desire_title(&mut state, &pending, None);
    }
    fixture.native.lock().unwrap().next_reply = NextReply::Lost;
    fixture.sync().await;
    fixture.sync().await;
    assert_eq!(fixture.commands(), ["thread.snooze"]);
    assert!(
        !fixture
            .service
            .host
            .host_calls()
            .contains_key("orchestration.subscribeThread")
    );
    let receipt = fixture
        .service
        .state
        .lock()
        .await
        .store
        .row_snooze(ID, &fixture.thread)
        .unwrap()
        .unwrap();
    assert_eq!(receipt.outcome, SnoozeOutcome::Unknown);
    {
        let mut native = fixture.native.lock().unwrap();
        assert!(native.until.is_null());
        native.until = native.commands[0]["snoozedUntil"].clone();
    }
    fixture.sync().await;
    assert_eq!(fixture.observed_snooze().await.until_ms, receipt.until_ms);
    assert_eq!(fixture.commands(), ["thread.snooze"]);
    assert!(
        !fixture
            .service
            .host
            .host_calls()
            .contains_key("orchestration.subscribeThread")
    );
}

#[tokio::test]
async fn a_delivered_parent_message_supersedes_an_unconfirmed_snooze_once() {
    let pending = pending_task();
    let fixture = Fixture::new(&pending).await;
    let service = &fixture.service;
    service
        .visibility_time
        .store(1_893_456_000_000, std::sync::atomic::Ordering::Relaxed);
    {
        let mut state = service.state.lock().await;
        state
            .store
            .create_with_facts(
                &pending,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        service.desire_title(&mut state, &pending, None);
    }
    fixture.sync().await;
    // Dispatch clears the snooze before the shell publishes its horizon.
    {
        let mut native = fixture.native.lock().unwrap();
        native.until = Value::Null;
        native.message_at = json!("2030-01-01T00:00:01Z");
    }
    fixture.elapse_visibility_ms(2_000);
    fixture.sync().await;
    fixture.sync().await;
    fixture.sync().await;
    assert_eq!(fixture.commands(), ["thread.snooze", "thread.snooze"]);
    {
        let native = fixture.native.lock().unwrap();
        assert_ne!(
            native.commands[0]["commandId"],
            native.commands[1]["commandId"]
        );
    }
    fixture.observed_snooze().await;
    assert!(fixture.sync().await.is_empty());
}

#[tokio::test]
async fn board_and_native_row_distinguish_a_recheck_from_an_owner_action() {
    let fixture = Fixture::new(&pending_task()).await;
    let service = &fixture.service;
    let (mut task, _, _) = reservation(ID, Entry::Brief, &service.fixture().start);
    let run = task.run().unwrap().launch().clone();
    task.record_send(&run.instance, 1).unwrap();
    let row = {
        let mut state = service.state.lock().await;
        state.role_observations.insert(
            ID.into(),
            (run.instance.clone(), RunState::IdleWithoutTerminalRun),
        );
        state
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        service.desire_title(&mut state, &task, None);
        service.lookup(&state, ID).unwrap()
    };
    let unknown = Ok(Action::Wait(WaitReason::HostUnknown));
    service
        .schedule_result(&row, &unknown, Priority::Effect)
        .await
        .unwrap();
    let checking = fixture.board_task().await;
    assert_eq!(checking["attention"], "waiting");
    assert_eq!(checking["wait"], "host_unknown");
    assert_eq!(checking["waitDetail"], "Waiting for delivery confirmation.");
    assert!(checking["nextCheckAt"].as_u64().unwrap() > now_ms());

    fixture.child(&run.thread, true);
    fixture.sync().await;
    assert!(fixture.commands().is_empty());
    fixture.child(&run.thread, false);
    fixture.sync().await;
    fixture.sync().await;
    assert_eq!(fixture.commands(), ["thread.snooze"]);
    fixture.observed_snooze().await;

    service
        .schedule_result(
            &row,
            &Ok(Action::Wait(WaitReason::HostObservationBlocked)),
            Priority::Effect,
        )
        .await
        .unwrap();
    let blocked = fixture.board_task().await;
    assert_eq!(blocked["version"], checking["version"]);
    assert_eq!(blocked["attention"], "attention");
    assert_eq!(blocked["wait"], "host_observation_blocked");
    assert_eq!(
        blocked["waitDetail"],
        "The T3 task turn failed. Open the task thread to check, then update the task to retry."
    );
    assert!(blocked["nextCheckAt"].is_null());
    fixture.sync().await;
    assert_eq!(fixture.commands(), ["thread.snooze"]);
}

#[tokio::test]
async fn a_hold_restores_an_operator_snooze_applied_after_preparation() {
    let task = pending_task();
    let fixture = Fixture::new(&task).await;
    let service = &fixture.service;
    let row = {
        let mut state = service.state.lock().await;
        state
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        service.lookup(&state, ID).unwrap()
    };
    fixture.publish_shell();
    let write = fixture.prepare_hold("Preparing the task thread.", None);
    let command = write.command_id().unwrap().to_owned();
    fixture.native.lock().unwrap().until = json!(OPERATOR_SNOOZE);
    fixture.publish_shell();

    assert!(service.deliver_parent(&row, write, None).await.unwrap());

    let pending = pending_delivery_snooze(service).await;
    assert_eq!(pending.command, command);
    assert_eq!(fixture.commands(), ["message.dispatch"]);
    fixture.publish_shell();
    let (restored, calls) =
        nucleus_hosts::T3::count_pass_calls(Box::pin(service.reconcile_delivery_snoozes())).await;
    restored.unwrap();
    assert_eq!(calls.get("orchestration.dispatchCommand"), Some(&1));
    assert!(!calls.contains_key("orchestration.subscribeThread"));
    observe_restored_delivery_snooze(&fixture).await;
    let stored = fixture.parent_record(&row).await;
    assert_eq!(stored.command, command);
    assert_eq!(stored.result, nucleus_store::ParentResult::Accepted);
    let wire: Value = serde_json::from_str(&stored.wire).unwrap();
    let native = fixture.native.lock().unwrap();
    let [hold, restore] = &native.commands[..] else {
        panic!("expected a hold followed by one snooze restoration");
    };
    assert_eq!(hold, &wire["payload"]);
    assert_eq!(hold["type"], "message.dispatch");
    assert_eq!(restore["type"], "thread.snooze");
    assert_eq!(restore["threadId"], fixture.thread);
    assert_eq!(restore["snoozedUntil"], OPERATOR_SNOOZE);
    assert_eq!(native.until, OPERATOR_SNOOZE);
}

#[tokio::test]
async fn a_snoozed_parent_reenters_without_waiting_for_its_horizon() {
    let (fixture, row) = instant_parent_fixture().await;
    let service = &fixture.service;
    service.reconcile_live_parent(&row).await.unwrap();
    {
        let mut native = fixture.native.lock().unwrap();
        let now = now_ms();
        let run = native.parent_runs.last_mut().unwrap();
        run["startedAt"] = json!(native_timestamp(now.saturating_sub(4_000)));
        run["completedAt"] = json!(native_timestamp(now));
        native.until = json!(OPERATOR_SNOOZE);
    }
    fixture.publish_shell();

    service.reconcile_live_parent(&row).await.unwrap();
    assert_eq!(fixture.commands(), ["message.dispatch"; 2]);
    fixture.publish_shell();
    fixture.restore_operator_horizons(&[&fixture.thread]).await;
}

#[tokio::test]
async fn a_planner_notice_restores_the_operator_horizon_on_its_destination() {
    let task = pending_task();
    let fixture = Fixture::new(&task).await;
    let service = &fixture.service;
    let planner = "thread:planner";
    fixture.snoozed_peer(planner, "fixture-planner-provider", None);
    let mut delivery =
        nucleus_hosts::T3::prepare_notice(planner.into(), "fixture-notice".into(), "Please decide")
            .unwrap();
    let authorization = service
        .host
        .authorize_notice(&delivery)
        .await
        .unwrap()
        .unwrap();
    fixture.native.lock().unwrap().peer.as_mut().unwrap()["snoozedAt"] =
        json!("2026-01-02T00:00:00Z");
    fixture.publish_shell();
    let dispatch = authorization.record(&mut delivery).unwrap();

    let result = service
        .send_notice_preserving_snooze(None, dispatch)
        .await
        .unwrap();
    assert_eq!(result, nucleus_hosts::NoticeOutcome::Accepted);
    assert_eq!(fixture.commands(), ["message.dispatch"]);
    fixture.publish_shell();
    fixture.restore_operator_horizons(&[planner]).await;
}

#[tokio::test]
async fn expired_operator_horizons_do_not_get_restored() {
    let task = pending_task();
    let fixture = Fixture::new(&task).await;
    let row = send_snoozed_hold(&fixture, &task).await;
    let service = &fixture.service;
    let pending = pending_delivery_snooze(service).await;
    // Advance the fixture clock past the recorded horizon instead of rewriting it.
    fixture.elapse_visibility_ms(pending.until_ms.saturating_sub(service.visibility_now()) + 1);
    fixture.publish_shell();

    let (result, calls) =
        nucleus_hosts::T3::count_pass_calls(Box::pin(service.reconcile_delivery_snoozes())).await;
    result.unwrap();
    assert!(calls.is_empty());
    assert_eq!(fixture.commands(), ["message.dispatch"]);
    assert!(
        service
            .state
            .lock()
            .await
            .store
            .next_delivery_snooze()
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fixture.parent_record(&row).await.result,
        nucleus_store::ParentResult::Accepted
    );
}

#[tokio::test]
async fn retained_role_continues_while_both_rows_are_snoozed() {
    let mut fixture = Fixture::new(&pending_task()).await;
    let head = fixture.service.fixture().start.clone();
    let (forge, _, forge_server) =
        crate::tests::forge_fixture_for_branch(&head, &fixture.binding.branch).await;
    Arc::get_mut(&mut fixture.service).unwrap().forge = forge;
    let role = "thread:retained-reviewer";
    let provider = "fixture-role-provider";
    let (task, _, _) = crate::tests::reserved_reviewer_with(ID, &head, |task| {
        nucleus_hosts::RunRequest {
            binding: fixture.binding.clone(),
            parent: Some(fixture.thread.clone()),
            dispatch: nucleus_hosts::Dispatch::Continue {
                profile: nucleus_hosts::RoleProfile {
                    instance_id: provider.into(),
                    model: "fixture-model".into(),
                    runtime_mode: "full-access".into(),
                    options: Vec::new(),
                },
            },
            text: "Review the current head.".into(),
        }
        .inputs(&task.next_launch_instance().unwrap(), role.into(), now_ms())
        .unwrap()
    });
    let service = &fixture.service;
    let row = {
        let mut state = service.state.lock().await;
        state
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        service.lookup(&state, ID).unwrap()
    };
    fixture.native.lock().unwrap().until = json!(OPERATOR_SNOOZE);
    fixture.snoozed_peer(role, provider, Some(&fixture.thread));

    let result = service
        .advance_due_task(&row, &service.host.fixture_pass())
        .await;
    assert!(
        matches!(
            result,
            Ok(Action::Launch {
                role: Role::Reviewer,
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(fixture.commands(), ["message.dispatch"; 2]);
    {
        let native = fixture.native.lock().unwrap();
        assert_eq!(native.commands[0]["threadId"], fixture.thread);
        assert_eq!(native.commands[1]["threadId"], role);
    }
    fixture.publish_shell();
    fixture
        .restore_operator_horizons(&[&fixture.thread, role])
        .await;
    assert_eq!(fixture.native.lock().unwrap().until, OPERATOR_SNOOZE);
    forge_server.abort();
    assert!(forge_server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn an_accepted_send_that_leaves_the_snooze_needs_no_restore() {
    let task = pending_task();
    let fixture = Fixture::new(&task).await;
    send_snoozed_hold(&fixture, &task).await;
    let service = &fixture.service;

    // An older shell row cannot settle the intent.
    assert!(
        service
            .reconcile_delivery_snoozes()
            .await
            .unwrap()
            .is_some()
    );
    fixture.native.lock().unwrap().until = json!(OPERATOR_SNOOZE);
    fixture.publish_shell();
    allow_delivery_snooze_retry(service).await;

    let (result, calls) =
        nucleus_hosts::T3::count_pass_calls(Box::pin(service.reconcile_delivery_snoozes())).await;
    assert!(result.unwrap().is_none());
    assert!(calls.is_empty());
    assert_eq!(fixture.commands(), ["message.dispatch"]);
}

#[tokio::test]
async fn delivery_snooze_survives_a_delayed_shell_and_engine_restart() {
    let task = pending_task();
    let mut fixture = Fixture::new(&task).await;
    let row = send_snoozed_hold(&fixture, &task).await;
    let recorded = pending_delivery_snooze(&fixture.service).await;
    let intent: Value = serde_json::from_str(&recorded.intent).unwrap();
    assert_eq!(intent["until"], OPERATOR_SNOOZE);
    assert!(intent["accepted_sequence"].is_number());
    assert_eq!(
        fixture.parent_record(&row).await.result,
        nucleus_store::ParentResult::Accepted
    );

    fixture.restart();
    fixture.service.reconcile_delivery_snoozes().await.unwrap();
    assert_eq!(fixture.commands(), ["message.dispatch"]);
    fixture.publish_shell();
    allow_delivery_snooze_retry(&fixture.service).await;
    fixture.service.reconcile_delivery_snoozes().await.unwrap();
    assert_eq!(fixture.commands(), ["message.dispatch", "thread.snooze"]);
    assert_eq!(fixture.native.lock().unwrap().until, OPERATOR_SNOOZE);
    observe_restored_delivery_snooze(&fixture).await;
}

#[tokio::test]
async fn delivery_snooze_replays_a_lost_reply_and_rotates_a_rejected_id() {
    let task = pending_task();
    let fixture = Fixture::new(&task).await;
    let row = send_snoozed_hold(&fixture, &task).await;
    fixture.publish_shell();
    let service = &fixture.service;
    for (reply, expected_attempt) in [(NextReply::Lost, 0), (NextReply::Rejected, 1)] {
        allow_delivery_snooze_retry(service).await;
        fixture.native.lock().unwrap().next_reply = reply;
        service.reconcile_delivery_snoozes().await.unwrap();
        assert_eq!(
            pending_delivery_snooze(service).await.attempt,
            expected_attempt
        );
        assert_eq!(
            fixture.parent_record(&row).await.result,
            nucleus_store::ParentResult::Accepted
        );
    }
    allow_delivery_snooze_retry(service).await;
    service.reconcile_delivery_snoozes().await.unwrap();
    observe_restored_delivery_snooze(&fixture).await;
    let native = fixture.native.lock().unwrap();
    let [_, first, replay, fresh] = &native.commands[..] else {
        panic!("expected the hold and three restoration requests");
    };
    assert_eq!(first, replay);
    assert_ne!(replay["commandId"], fresh["commandId"]);
    assert_eq!(fresh["type"], "thread.snooze");
    assert_eq!(fresh["threadId"], fixture.thread);
    assert_eq!(fresh["snoozedUntil"], OPERATOR_SNOOZE);
    assert_eq!(native.until, OPERATOR_SNOOZE);
}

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
    let row = {
        let mut state = fixture.service.state.lock().await;
        state
            .store
            .create_with_facts(
                &task,
                &event("delegated_parent_ended"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        fixture.service.lookup(&state, ID).unwrap()
    };
    fixture.publish_shell();
    (fixture, row)
}

async fn prepare_reviewer_parent(fixture: &Fixture, row: &TaskRow) -> Result<Action, ServiceError> {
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

#[tokio::test]
async fn an_old_worker_parent_delivery_replans_for_review_after_restart() {
    use nucleus_core::{Observation, PullRequest, Workspace};

    for (stage, version_bumped) in [("ready", false), ("ready", true), ("observing", false)] {
        let head = "1".repeat(40).parse().unwrap();
        let (mut task, credential, _) = reservation(ID, Entry::Brief, &head);
        let instance = task.run().unwrap().launch().instance.clone();
        task.record_send(&instance, 1).unwrap();
        let mut fixture = Fixture::new(&task).await;
        fixture.native.lock().unwrap().live_holds = true;
        fixture.publish_shell();
        let old = fixture.prepare_hold("Starting revisions", None);
        let command = old.command_id().unwrap().to_owned();
        let mut wire = serde_json::to_value(old.freeze()).unwrap();
        let sent_at = now_ms().saturating_sub(5 * 60 * 60_000);
        wire["stage"] = json!(stage);
        wire["checkpoint"]["preparing_launch"] = json!(false);
        wire["checkpoint"]["recorded_at_ms"] = json!(sent_at);
        let worker = {
            let mut state = fixture.service.state.lock().await;
            state
                .store
                .create_with_facts(&task, &event("fixture"), TaskAdmissionFacts::default())
                .unwrap();
            let row = fixture.service.lookup(&state, ID).unwrap();
            let record = nucleus_store::ParentDelivery {
                version: row.version,
                command: command.clone(),
                wire: wire.to_string(),
                due_ms: crate::acp::ms(sent_at),
                result: nucleus_store::ParentResult::Pending,
            };
            assert!(state.store.freeze_parent_delivery(ID, &record).unwrap());
            row
        };
        let pr = PullRequest {
            url: format!("https://github.com/{REPOSITORY}/pull/1"),
            head: head.clone(),
        };
        task.record_report(
            &instance,
            credential.as_bytes(),
            Report::Work(pr.clone().into()),
        )
        .unwrap();
        assert_eq!(
            task.reconcile(&Observation {
                host: Observed::Known(Host::Current {
                    instance,
                    state: RunState::Ended
                }),
                forge: Observed::Known(Forge::Open {
                    pr,
                    checks: CheckState::Ready
                }),
                workspace: Observed::Known(Workspace::Clean(head)),
            }),
            Action::Advance(Phase::Reviewing)
        );
        let reviewer = fixture
            .service
            .save(&worker, task, &event("phase_reconciled"))
            .await
            .unwrap();
        assert!(reviewer.task.run().is_none());
        if version_bumped {
            // An older retry could have already written the latest task version.
            let mut state = fixture.service.state.lock().await;
            let prior = state.store.current_parent_hold(ID).unwrap().unwrap();
            let next = nucleus_store::ParentDelivery {
                version: reviewer.version,
                command: prior.command.clone(),
                wire: prior.wire.clone(),
                ..prior
            };
            state
                .store
                .update_parent_delivery(ID, reviewer.version, &prior, &next, None)
                .unwrap();
        }

        fixture.restart();
        fixture.publish_shell();
        prepare_reviewer_parent(&fixture, &reviewer).await.unwrap();
        let accepted = fixture.parent_record(&reviewer).await;
        assert_eq!(accepted.result, nucleus_store::ParentResult::Accepted);
        assert_ne!(accepted.command, command);
        let write = crate::acp::frozen_parent(&accepted).unwrap();
        assert_eq!(write.hold_label(), Some("Starting reviewer round 1"));
        assert!(write.checkpoint().unwrap().preparing_launch);
        assert_eq!(fixture.commands(), ["message.dispatch"]);
        let history = fixture.service.history(ID, None, 20).await.unwrap();
        assert!(
            history
                .iter()
                .any(|event| event.content.kind == "parent_delivery_superseded")
        );
    }
}

#[tokio::test]
async fn recheck_replaces_an_old_hold_for_a_snoozed_idle_reviewer_parent() {
    for (project_changed, case) in [(false, "unchanged project"), (true, "changed project")] {
        recheck_parent_after_old_hold(project_changed, case).await;
    }
}

async fn recheck_parent_after_old_hold(project_changed: bool, case: &str) {
    let (fixture, row) = reviewing_parent_fixture().await;
    let record = freeze_old_parent_hold(&fixture, &row, project_changed);
    assert!(prepare_reviewer_parent(&fixture, &row).await.is_err());
    assert!(fixture.commands().is_empty());
    recheck_parent(&fixture, &row).await;
    let (result, calls) =
        nucleus_hosts::T3::count_pass_calls(Box::pin(prepare_reviewer_parent(&fixture, &row)))
            .await;
    assert_eq!(
        calls.get("orchestration.subscribeThread"),
        Some(&1),
        "{case}: {result:?}"
    );
    assert!(
        result.is_ok(),
        "{case}: {result:?} with native calls {calls:?}"
    );
    assert_eq!(fixture.commands(), ["message.dispatch"], "{case}");
    let accepted = fixture.parent_record(&row).await;
    assert_eq!(accepted.result, nucleus_store::ParentResult::Accepted);
    assert_ne!(accepted.command, record.command);
    let accepted_wire = crate::acp::frozen_parent(&accepted).unwrap();
    assert!(accepted_wire.matches(&fixture.binding, PROVIDER));
    assert!(accepted_wire.checkpoint().unwrap().preparing_launch);
    {
        let state = fixture.service.state.lock().await;
        let (prompt, _) = fixture.service.acp_turn_view(&state, &row).unwrap();
        assert_eq!(prompt.as_deref(), accepted_wire.prompt());
    }
    fixture.publish_shell();
    assert!(
        fixture
            .service
            .host
            .live_parent(&fixture.binding, PROVIDER, &accepted.command)
            .await
            .unwrap()
            .is_some()
    );
}

fn freeze_old_parent_hold(
    fixture: &Fixture,
    row: &TaskRow,
    project_changed: bool,
) -> nucleus_store::ParentDelivery {
    let finished = native_timestamp(now_ms().saturating_sub(10_000));
    {
        let mut native = fixture.native.lock().unwrap();
        native.live_holds = true;
        native.until = json!(OPERATOR_SNOOZE);
        native.parent_runs = vec![json!({
            "id":"parent-run-0","status":"completed","userMessageId":"older-message",
            "startedAt":finished,"completedAt":finished,
        })];
    }
    // The live shell can be ahead of the thread projection even though both
    // show the same completed turn and the same thread update time.
    fixture.publish_shell_at(Some(100));
    let write = fixture.prepare_hold("Starting reviewer round 1", None);
    let mut frozen = serde_json::to_value(write.freeze()).unwrap();
    frozen["checkpoint"]["preparing_launch"] = json!(false);
    frozen["checkpoint"]["after_run"] = json!("parent-run-0");
    frozen["stage"] = json!("blocked");
    frozen["replaced"] = json!(false);
    if project_changed {
        frozen["binding"]["projectId"] = json!("older-native-project");
    }
    let record = nucleus_store::ParentDelivery {
        version: row.version,
        command: write.command_id().unwrap().into(),
        wire: frozen.to_string(),
        due_ms: 0,
        result: nucleus_store::ParentResult::Pending,
    };
    let store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    assert!(store.freeze_parent_delivery(ID, &record).unwrap());
    record
}

async fn recheck_parent(fixture: &Fixture, row: &TaskRow) {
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
async fn a_parent_in_an_unregistered_project_keeps_its_message_and_names_the_wait() {
    let (mut fixture, row) = reviewing_parent_fixture().await;
    let original = freeze_old_parent_hold(&fixture, &row, false);
    assert!(prepare_reviewer_parent(&fixture, &row).await.is_err());
    fixture.native.lock().unwrap().parent_project = Some("unregistered-project".into());
    fixture.publish_shell();
    recheck_parent(&fixture, &row).await;
    let result = prepare_reviewer_parent(&fixture, &row).await;
    assert!(matches!(result, Err(ServiceError::ParentBindingBlocked(_))));
    assert!(fixture.commands().is_empty());
    assert_eq!(fixture.parent_record(&row).await.command, original.command);

    fixture.restart();
    fixture.publish_shell();
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentBindingBlocked(_))
    ));
    let next: Value = fixture.task_view("/v1/tasks/row/next").await;
    assert_eq!(next["wait"], "parent_binding_blocked");
    assert_eq!(next["attention"], "attention");
    assert!(
        next["waitDetail"]
            .as_str()
            .unwrap()
            .contains("registered project")
    );
    assert!(next["nextCheckAt"].is_null());

    fixture.native.lock().unwrap().parent_project = None;
    fixture.publish_shell();
    recheck_parent(&fixture, &row).await;
    prepare_reviewer_parent(&fixture, &row).await.unwrap();
    assert_eq!(fixture.commands(), ["message.dispatch"]);
}

#[tokio::test]
async fn a_lost_parent_reply_accepts_the_exact_observed_message_without_resending() {
    let (mut fixture, row) = reviewing_parent_fixture().await;
    fixture.native.lock().unwrap().next_reply = NextReply::Lost;
    let result = prepare_reviewer_parent(&fixture, &row).await;
    assert!(matches!(
        result,
        Err(ServiceError::ParentRetry {
            source: nucleus_hosts::HostError::Uncertain,
            ..
        })
    ));
    let first = fixture.parent_record(&row).await;
    let board = fixture.board_task().await;
    assert_eq!(board["attention"], "waiting");
    assert_eq!(
        board["waitDetail"],
        "Waiting for T3 task-turn confirmation."
    );
    assert!(board["nextCheckAt"].as_u64().unwrap() > now_ms());

    fixture.restart();
    fixture.publish_shell();
    assert!(matches!(
        crate::acp::parent_due(&fixture.parent_record(&row).await),
        Err(ServiceError::ParentRetry { until, .. }) if until > tokio::time::Instant::now()
    ));
    let store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    due_frozen_delivery(&store, &row);
    prepare_reviewer_parent(&fixture, &row).await.unwrap();
    let accepted = fixture.parent_record(&row).await;
    assert_eq!(accepted.command, first.command);
    assert_eq!(accepted.result, nucleus_store::ParentResult::Accepted);
    assert_eq!(fixture.commands(), ["message.dispatch"]);
}

#[tokio::test]
async fn restart_before_the_replacement_guard_recovers_a_late_original_message() {
    use crate::acp::{ParentRecovery, StoredParent};

    let (mut fixture, row) = reviewing_parent_fixture().await;
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    fixture.publish_shell();
    let store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    let original = due_frozen_delivery(&store, &row);
    let ParentRecovery::Replace(write) = fixture
        .service
        .reconcile_parent_delivery(
            &row,
            &original,
            StoredParent::read(&original).unwrap(),
            &fixture.binding,
            false,
            true,
        )
        .await
        .unwrap()
    else {
        panic!("the quiet thread proves the original message absent");
    };
    let (replacement, _) = fixture
        .service
        .begin_parent_delivery(&row, &write, Some(&original), true)
        .await
        .unwrap();
    assert_ne!(replacement.command, original.command);

    // Stop after the durable write but before the guarded host call can run.
    drop(write);
    {
        let mut native = fixture.native.lock().unwrap();
        let message = native.commands[0]["messageId"].clone();
        native.delivered_messages.push(json!({"id": message}));
        native.message_at = json!(native_timestamp(now_ms()));
    }
    drop(store);
    fixture.restart();
    fixture.publish_shell();
    let store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    assert_eq!(
        due_frozen_delivery(&store, &row).command,
        replacement.command
    );
    let (result, calls) =
        nucleus_hosts::T3::count_pass_calls(Box::pin(prepare_reviewer_parent(&fixture, &row)))
            .await;
    result.unwrap();
    assert_eq!(calls.get("orchestration.subscribeThread"), Some(&1));
    let accepted = fixture.parent_record(&row).await;
    assert_eq!(accepted.command, original.command);
    assert_eq!(accepted.result, nucleus_store::ParentResult::Accepted);
    assert_eq!(fixture.commands(), ["message.dispatch"]);
}

fn age_legacy_parent_delivery(
    fixture: &Fixture,
    row: &TaskRow,
    first: &nucleus_store::ParentDelivery,
    mut legacy: Value,
) {
    let mut store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    // The installed engine already has pending rows without recovery fields.
    let fields = legacy.as_object_mut().unwrap();
    fields.remove("stage").unwrap();
    fields.remove("replaced").unwrap();
    store
        .update_parent_delivery(
            ID,
            row.version,
            first,
            &nucleus_store::ParentDelivery {
                version: first.version,
                command: first.command.clone(),
                wire: legacy.to_string(),
                due_ms: crate::acp::ms(now_ms().saturating_sub(600_000)),
                result: first.result,
            },
            None,
        )
        .unwrap();
}

#[tokio::test]
async fn an_absent_parent_message_gets_one_new_delivery_then_needs_attention() {
    let (mut fixture, row) = reviewing_parent_fixture().await;
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentRetry {
            source: nucleus_hosts::HostError::Uncertain,
            ..
        })
    ));
    let first = fixture.parent_record(&row).await;
    let wire: Value = serde_json::from_str(&first.wire).unwrap();
    assert_eq!(wire["method"], "continue");
    assert!(first.due_ms > crate::acp::ms(now_ms()));
    fixture.publish_shell();
    let (result, calls) =
        nucleus_hosts::T3::count_pass_calls(Box::pin(prepare_reviewer_parent(&fixture, &row)))
            .await;
    assert!(matches!(result, Err(ServiceError::ParentRetry { .. })));
    assert!(calls.is_empty(), "{calls:?}");

    age_legacy_parent_delivery(&fixture, &row, &first, wire);
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentRetry {
            source: nucleus_hosts::HostError::Uncertain,
            ..
        })
    ));
    let second = fixture.parent_record(&row).await;
    assert_ne!(first.command, second.command);
    {
        let native = fixture.native.lock().unwrap();
        assert!(native.delivered_messages.is_empty());
        let [original, replacement] = &native.commands[..] else {
            panic!("expected one original send and one replacement");
        };
        assert_ne!(original["messageId"], replacement["messageId"]);
    }

    fixture.restart();
    fixture.publish_shell();
    let store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    due_frozen_delivery(&store, &row);
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentDeliveryBlocked(_))
    ));
    let next: Value = fixture.task_view("/v1/tasks/row/next").await;
    assert_eq!(next["attention"], "attention");
    assert_eq!(next["wait"], "host_observation_blocked");
    assert!(
        next["waitDetail"]
            .as_str()
            .unwrap()
            .contains("replacement message is absent")
    );
    assert!(
        next["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|command| command["name"] == "recheck")
    );
    assert!(next["nextCheckAt"].is_null());

    let (result, calls) =
        nucleus_hosts::T3::count_pass_calls(Box::pin(prepare_reviewer_parent(&fixture, &row)))
            .await;
    assert!(matches!(
        result,
        Err(ServiceError::ParentDeliveryBlocked(_))
    ));
    assert!(calls.is_empty(), "{calls:?}");
    assert_eq!(fixture.commands(), ["message.dispatch"; 2]);
    let events = fixture.service.history(ID, None, 100).await.unwrap();
    let [blocked] = events
        .iter()
        .filter(|entry| entry.content.kind == "parent_delivery_blocked")
        .collect::<Vec<_>>()[..]
    else {
        panic!("expected one blocked delivery event");
    };
    assert!(blocked.content.detail.contains(&second.command));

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
    prepare_reviewer_parent(&fixture, &row).await.unwrap();
    assert_eq!(fixture.commands(), ["message.dispatch"; 3]);
    assert_eq!(
        fixture.parent_record(&row).await.result,
        nucleus_store::ParentResult::Accepted
    );
}

#[tokio::test]
async fn a_windowed_parent_snapshot_cannot_authorize_a_replacement() {
    let (fixture, row) = reviewing_parent_fixture().await;
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    let store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    due_frozen_delivery(&store, &row);
    fixture.native.lock().unwrap().windowed = true;
    fixture.publish_shell();
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentDeliveryBlocked(reason)) if reason.contains("full message history")
    ));
    assert_eq!(fixture.commands(), ["message.dispatch"]);
}

#[tokio::test]
async fn a_busy_parent_thread_stays_observing_and_recovers_when_quiet() {
    let (fixture, row) = reviewing_parent_fixture().await;
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    let store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    due_frozen_delivery(&store, &row);
    {
        let mut native = fixture.native.lock().unwrap();
        native.live_holds = true;
        native.parent_runs.push(json!({
            "id": "prior-worker-run",
            "status": "running",
            "userMessageId": "prior-worker-message",
            "rootNodeId": "root-prior",
            "startedAt": native_timestamp(now_ms().saturating_sub(1_000)),
        }));
    }
    fixture.publish_shell();
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentRetry {
            source: nucleus_hosts::HostError::ParentThreadBusy,
            until,
        }) if until > tokio::time::Instant::now()
    ));
    let next: Value = fixture.task_view("/v1/tasks/row/next").await;
    assert_eq!(next["attention"], "waiting");
    assert_eq!(next["wait"], "host_unknown");
    assert_eq!(
        next["waitDetail"],
        "Waiting for the T3 task thread to become idle."
    );
    assert!(next["nextCheckAt"].as_u64().is_some());
    let pending = fixture.parent_record(&row).await;
    let wire: Value = serde_json::from_str(&pending.wire).unwrap();
    assert_eq!(wire["stage"], "observing");
    let events = fixture.service.history(ID, None, 100).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|entry| entry.content.kind == "parent_delivery_blocked")
    );
    assert_eq!(fixture.commands(), ["message.dispatch"]);

    fixture.native.lock().unwrap().finish_live_hold();
    fixture.publish_shell();
    prepare_reviewer_parent(&fixture, &row).await.unwrap();
    assert_eq!(fixture.commands(), ["message.dispatch"; 2]);
    assert_eq!(
        fixture.parent_record(&row).await.result,
        nucleus_store::ParentResult::Accepted
    );
}

#[tokio::test]
async fn a_parent_shell_behind_snapshot_stays_observing_and_recovers() {
    let (fixture, row) = reviewing_parent_fixture().await;
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    let store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    due_frozen_delivery(&store, &row);
    fixture.publish_shell_at(Some(1));
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentRetry {
            source: nucleus_hosts::HostError::ParentShellBehind,
            until,
        }) if until > tokio::time::Instant::now()
    ));
    let next: Value = fixture.task_view("/v1/tasks/row/next").await;
    assert_eq!(next["attention"], "waiting");
    assert_eq!(next["wait"], "host_unknown");
    assert_eq!(
        next["waitDetail"],
        "Waiting for the T3 shell to catch up with the task thread."
    );
    assert!(next["nextCheckAt"].as_u64().is_some());
    let pending = fixture.parent_record(&row).await;
    let wire: Value = serde_json::from_str(&pending.wire).unwrap();
    assert_eq!(wire["stage"], "observing");
    assert_eq!(fixture.commands(), ["message.dispatch"]);

    fixture.publish_shell();
    prepare_reviewer_parent(&fixture, &row).await.unwrap();
    assert_eq!(fixture.commands(), ["message.dispatch"; 2]);
    assert_eq!(
        fixture.parent_record(&row).await.result,
        nucleus_store::ParentResult::Accepted
    );
}

#[tokio::test]
async fn archived_and_missing_parent_rows_still_block_for_recheck() {
    let (fixture, row) = reviewing_parent_fixture().await;
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    let store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    due_frozen_delivery(&store, &row);
    fixture.native.lock().unwrap().archived_at = json!("2030-01-01T00:05:00Z");
    fixture.publish_shell();
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentDeliveryBlocked(reason)) if reason.contains("archived or deleted")
    ));
    let next: Value = fixture.task_view("/v1/tasks/row/next").await;
    assert_eq!(next["attention"], "attention");
    assert_eq!(next["wait"], "host_observation_blocked");
    assert!(next["nextCheckAt"].is_null());

    let (fixture, row) = reviewing_parent_fixture().await;
    fixture.native.lock().unwrap().next_reply = NextReply::Dropped;
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    let store = nucleus_store::Store::open(&fixture.service.storage).unwrap();
    due_frozen_delivery(&store, &row);
    let empty_shell = json!({
        "projects": [{"id": fixture.binding.project_id, "workspaceRoot": fixture.service.fixture().checkout}],
        "threads": [],
        "snapshotSequence": 2,
    });
    fixture
        .service
        .host
        .fixture_project_shell(&empty_shell, PROVIDER);
    assert!(matches!(
        prepare_reviewer_parent(&fixture, &row).await,
        Err(ServiceError::ParentDeliveryBlocked(reason)) if reason.contains("no row for the task thread")
    ));
    let next: Value = fixture.task_view("/v1/tasks/row/next").await;
    assert_eq!(next["attention"], "attention");
    assert_eq!(next["wait"], "host_observation_blocked");
    assert!(next["nextCheckAt"].is_null());
}

#[tokio::test]
async fn a_rejected_hold_persists_its_replacement_before_retrying() {
    let task = pending_task();
    let mut fixture = Fixture::new(&task).await;
    let row = {
        let mut state = fixture.service.state.lock().await;
        state
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        fixture.service.lookup(&state, ID).unwrap()
    };
    fixture.publish_shell();
    let write = fixture.prepare_hold("Original hold", None);
    let command = write.command_id().unwrap().to_owned();
    fixture.native.lock().unwrap().next_reply = NextReply::Rejected;
    let error = fixture
        .service
        .deliver_parent(&row, write, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ServiceError::ParentRetry {
            source: nucleus_hosts::HostError::ParentHoldRejected,
            ..
        }
    ));
    fixture
        .service
        .schedule_result(&row, &Err(error), Priority::Effect)
        .await
        .unwrap();
    assert_eq!(fixture.attention().await, TaskAttention::Waiting);
    assert_eq!(fixture.commands(), ["message.dispatch"]);
    fixture.restart();
    fixture.publish_shell();

    let service = &fixture.service;
    let store = nucleus_store::Store::open(&service.storage).unwrap();
    let replacement = due_frozen_delivery(&store, &row);
    assert_ne!(replacement.command, command);
    let fresh = fixture.prepare_hold("Later role label", Some(&replacement.command));
    assert_eq!(fresh.command_id(), Some(replacement.command.as_str()));
    assert!(
        service
            .deliver_parent(&row, fresh, Some(&replacement))
            .await
            .unwrap()
    );
    let accepted = fixture.parent_record(&row).await;
    assert_eq!(accepted.result, nucleus_store::ParentResult::Accepted);
    let native = fixture.native.lock().unwrap();
    let [first, second] = &native.commands[..] else {
        panic!("expected the rejected command and one fresh send");
    };
    assert_eq!(first["commandId"], command);
    assert_eq!(second["commandId"], accepted.command);
    assert_ne!(first["messageId"], second["messageId"]);
    assert_ne!(first["text"], second["text"]);
    assert!(
        second["text"]
            .as_str()
            .unwrap()
            .starts_with("Original hold [")
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercise ACP, the native queue and reviewer send together"
)]
async fn a_successor_prompt_releases_the_previous_acp_turn_and_anchors_the_reserved_reviewer() {
    let mut fixture = Fixture::new(&pending_task()).await;
    fixture.native.lock().unwrap().live_holds = true;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let head = fixture.service.fixture().start.clone();
    let (forge, _, forge_server) =
        crate::tests::forge_fixture_for_branch(&head, &fixture.binding.branch).await;
    let service = Arc::get_mut(&mut fixture.service).unwrap();
    service.callback = listener.local_addr().unwrap();
    service.forge = forge;
    let (task, _, _) = crate::tests::reserved_reviewer_with(ID, &head, |task| {
        let instance = task.next_launch_instance().unwrap();
        nucleus_core::LaunchInputs {
            thread: format!("thread:delegated-task:{instance}"),
            started_at: crate::now_ms(),
            input: json!({
                "binding":fixture.binding, "parent":fixture.thread, "method":"delegate",
                "payload":{"type":"delegated_task.request","commandId":instance,
                    "parentThreadId":fixture.thread,"parentRunId":"parent-run-1","parentNodeId":"root-1",
                    "completionWake":"settled_only",
                    "task":"Review the fixture.","modelSelection":{"instanceId":"provider","model":"fixture"}}
            })
            .to_string(),
            scratch: None,
        }
    });
    let service = &fixture.service;
    let row = {
        let mut state = service.state.lock().await;
        state
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        service.lookup(&state, ID).unwrap()
    };
    let deadline = crate::acp::run_hold_deadline(&row).unwrap();
    let app = router(
        Arc::clone(service),
        [crate::Controller {
            credential: [2; 32],
            authority: Authority::Operator {
                actor: "fixture".into(),
            },
        }],
    );
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::post(format!("/v1/tasks/{ID}/acp?readOnly=true"))
                .header("host", service.callback.to_string())
                .header("authorization", format!("Bearer {}", hex::encode([2; 32])))
                .header("content-type", "application/json")
                .body(axum::body::Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let mint: Value = serde_json::from_slice(&body).unwrap();
    let binding_path = std::path::PathBuf::from(mint["bindingPath"].as_str().unwrap());
    let binding = || -> nucleus_core::acp::Binding {
        serde_json::from_slice(&std::fs::read(&binding_path).unwrap()).unwrap()
    };
    let callback = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    fixture.publish_shell();
    let label = "Starting reviewer round 1";
    let old = fixture.prepare_hold(label, None);
    let old_prompt = old.freeze().prompt().unwrap().to_owned();
    assert!(service.deliver_parent(&row, old, None).await.unwrap());

    let (output, mut frames) = tokio::sync::mpsc::unbounded_channel();
    let cwd = PathBuf::from(&fixture.binding.worktree_path);
    let old_binding = binding();
    let old_cwd = cwd.clone();
    let held_prompt = old_prompt.clone();
    let turn = tokio::spawn(async move {
        nucleus_acp::fixture_task_prompt(old_binding, &old_cwd, &held_prompt, &output).await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), frames.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !turn.is_finished(),
        "the old ACP client is holding its turn"
    );
    fixture.native.lock().unwrap().finish_live_hold();
    fixture.publish_shell();
    fixture.native.lock().unwrap().next_reply = NextReply::Lost;
    assert!(matches!(
        service.reconcile_live_parent(&row).await,
        Err(ServiceError::ParentRetry { .. })
    ));
    let record = fixture.parent_record(&row).await;
    let new_prompt = crate::acp::frozen_parent(&record)
        .unwrap()
        .prompt()
        .unwrap()
        .to_owned();
    assert_ne!(old_prompt, new_prompt);
    fixture.publish_shell();
    {
        let native = fixture.native.lock().unwrap();
        assert_eq!(native.parent_runs[0]["status"], "completed");
        assert_eq!(native.parent_runs[1]["status"], "running");
    }
    let before_release = service.host.host_calls();
    tokio::time::timeout(std::time::Duration::from_secs(5), turn)
        .await
        .expect("the newer hold releases ACP before its deadline")
        .unwrap()
        .unwrap();
    assert_eq!(service.host.host_calls(), before_release);
    let row = {
        let mut state = service.state.lock().await;
        let version = service
            .commit(&mut state, &row, &task, &event("fixture_version"), None)
            .unwrap();
        assert!(version > row.version);
        let reserved = service.lookup(&state, ID).unwrap();
        assert_eq!(
            service.acp_turn_view(&state, &reserved).unwrap(),
            (Some(new_prompt.clone()), false)
        );
        reserved
    };
    let (output, mut frames) = tokio::sync::mpsc::unbounded_channel();
    let new_binding = binding();
    let successor = tokio::spawn(async move {
        nucleus_acp::fixture_task_prompt(new_binding, &cwd, &new_prompt, &output).await
    });
    let before_attach = service.host.host_calls();
    tokio::time::timeout(std::time::Duration::from_secs(5), frames.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !successor.is_finished(),
        "the new parent prompt owns the turn"
    );
    assert_eq!(service.host.host_calls(), before_attach);
    fixture.native.lock().unwrap().until = json!(OPERATOR_SNOOZE);
    fixture.publish_shell();
    let (result, calls) = nucleus_hosts::T3::count_pass_calls(Box::pin(
        service.advance_due_task(&row, &service.host.fixture_pass()),
    ))
    .await;
    assert!(
        matches!(
            result,
            Ok(Action::Launch {
                role: nucleus_core::Role::Reviewer,
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(calls.get("orchestration.dispatchCommand"), Some(&1));
    eprintln!("reserved reviewer send T3 calls: {calls:?}");
    assert!(crate::now_ms() < deadline);
    assert_eq!(fixture.native.lock().unwrap().until, OPERATOR_SNOOZE);
    assert_eq!(
        fixture.commands(),
        [
            "message.dispatch",
            "message.dispatch",
            "delegated_task.request"
        ]
    );
    assert!(
        fixture
            .native
            .lock()
            .unwrap()
            .parent_runs
            .iter()
            .all(|run| run["status"] != "queued")
    );
    successor.abort();
    callback.abort();
    forge_server.abort();
    assert!(successor.await.unwrap_err().is_cancelled());
    assert!(callback.await.unwrap_err().is_cancelled());
    assert!(forge_server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn a_reserved_role_waiting_to_send_keeps_the_parent_snoozed() {
    let fixture = Fixture::new(&pending_task()).await;
    let service = &fixture.service;
    let (mut worker, _, _) = reservation(ID, Entry::Brief, &service.fixture().start);
    let launch = worker.run().unwrap().launch().clone();
    fixture.child(&launch.thread, false);
    let row = {
        let mut state = service.state.lock().await;
        state
            .store
            .create_with_facts(
                &worker,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        state.set_wait(ID, Some(WaitReason::HostUnknown));
        service.desire_title(&mut state, &worker, None);
        service.lookup(&state, ID).unwrap()
    };
    let board = fixture.board_task().await;
    assert_eq!(board["stateLabel"], "Starting");
    assert!(board["waitDetail"].is_null());
    assert!(
        board["lifecycle"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|step| step["note"] == "Starting")
    );
    let ready = Observed::Known(Host::Current {
        instance: launch.instance.clone(),
        state: RunState::ReadyToSend,
    });
    service.observe_role_state(&row, &ready).await.unwrap();
    fixture.sync().await;
    assert_eq!(fixture.commands(), ["thread.snooze"]);

    worker.record_send(&launch.instance, now_ms()).unwrap();
    let sent = service
        .save(&row, worker, &event("host_send"))
        .await
        .unwrap();
    assert_eq!(
        crate::titles::task_state_label(&sent.task, Some(WaitReason::Starting), None),
        "Working"
    );
    service.observe_role_state(&sent, &ready).await.unwrap();
    fixture.sync().await;
    assert_eq!(fixture.commands(), ["thread.snooze"]);
}

#[tokio::test]
async fn restart_preserves_a_prerequisite_snooze_before_the_first_dispatch_decision() {
    let mut fixture = Fixture::new(&pending_task()).await;
    let (worker, _, _) = reservation(ID, Entry::Brief, &fixture.service.fixture().start);
    fixture.seed_prerequisite(&worker).await;
    let row = fixture.service.task(ID).await.unwrap();
    let wait = Ok(Action::Wait(WaitReason::Prerequisite));
    fixture
        .service
        .schedule_result(&row, &wait, Priority::Decision)
        .await
        .unwrap();
    fixture.sync().await;
    assert_eq!(fixture.commands(), ["thread.snooze"]);
    fixture.sync().await;
    let receipt = fixture.observed_snooze().await;

    fixture.restart();
    assert_eq!(fixture.attention().await, TaskAttention::Waiting);
    assert!(fixture.sync().await.is_empty());
    let row = fixture.service.task(ID).await.unwrap();
    fixture
        .service
        .schedule_result(&row, &wait, Priority::Decision)
        .await
        .unwrap();
    assert!(fixture.sync().await.is_empty());
    assert_eq!(fixture.commands(), ["thread.snooze"]);
    assert_eq!(fixture.observed_snooze().await, receipt);
}

#[tokio::test]
async fn a_reserved_reviewer_without_a_native_thread_allows_the_capacity_snooze() {
    let fixture = Fixture::new(&pending_task()).await;
    let service = &fixture.service;
    let (task, _, _) = crate::tests::reserved_reviewer(ID, &service.fixture().start);
    let run = task.run().unwrap().launch();
    let worker = task.threads().get(Role::Worker).unwrap();
    assert_ne!(worker, run.thread);
    fixture.child(worker, false);
    let row = {
        let mut state = service.state.lock().await;
        state
            .store
            .create_with_facts(
                &task,
                &event("run_reserved"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        service.desire_title(&mut state, &task, None);
        service.lookup(&state, ID).unwrap()
    };
    service
        .observe_role_state(
            &row,
            &Observed::Known(Host::Current {
                instance: run.instance.clone(),
                state: RunState::ReadyToSend,
            }),
        )
        .await
        .unwrap();
    service
        .schedule_result(
            &row,
            &Err(service.parent_not_sent("waiting for shell confirmation")),
            Priority::Effect,
        )
        .await
        .unwrap();
    assert_eq!(
        fixture.sync().await.get("orchestration.dispatchCommand"),
        Some(&1)
    );
    assert!(fixture.sync().await.is_empty());
    fixture.record_capacity_wait(&row).await;
    let card = fixture.board_task().await;
    assert_eq!(card["stateLabel"], "Waiting for a total slot (1/1)");
    assert_eq!(card["attention"], "waiting");
    fixture
        .native
        .lock()
        .unwrap()
        .child
        .as_mut()
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("pendingBackgroundTasks");
    assert!(fixture.sync().await.is_empty());
    fixture.child(worker, true);
    fixture.sync().await;
    assert_eq!(fixture.commands(), ["thread.snooze", "thread.unsnooze"]);
    fixture.child(worker, false);
    fixture.native.lock().unwrap().child.as_mut().unwrap()["latestRunCompletedAt"] =
        json!(native_timestamp(fixture.service.visibility_now()));
    fixture.sync().await;
    assert!(fixture.sync().await.is_empty());
    assert_eq!(
        fixture.commands(),
        ["thread.snooze", "thread.unsnooze", "thread.snooze"]
    );
    fixture.observed_snooze().await;
}
