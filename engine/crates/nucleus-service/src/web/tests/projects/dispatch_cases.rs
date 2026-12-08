use super::*;

use std::os::unix::fs::PermissionsExt;

use nucleus_core::{Action, Forge, Identity, Observed, Phase, WaitReason};
use nucleus_hosts::{Dispatch, RoleProfile, RunRequest};
use nucleus_store::{DispatchMode, DispatchSettings, TaskRow};

const SETTINGS: &str = "/v1/settings/dispatch";
const CHANGE: &str = "/v1/planner/settings/dispatch";
const ACTIONS: &str = "/v1/planner/actions";
const PLANNER: &str = "alpha-planner";

async fn read(registry: &Registry, path: &str) -> Value {
    let response = caller_request(&registry.api, Method::GET, path, PLANNER, Value::Null).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    json_body(response).await
}

async fn change(registry: &Registry, actor: &str, revision: &Value, change: Value) -> Response {
    let body = json!({"revision": revision, "reason": "Asked in chat", "change": change});
    caller_request(&registry.api, Method::POST, CHANGE, actor, body).await
}

/// Each recorded action's requested change and outcome, oldest first.
async fn audit(registry: &Registry) -> Vec<(Value, String)> {
    let actions = read(registry, ACTIONS).await;
    let mut audit: Vec<_> = actions
        .as_array()
        .expect("actions")
        .iter()
        .map(|action| {
            assert_eq!(action["actor"], PLANNER);
            assert_eq!(action["action"], "dispatch.set");
            assert_eq!(action["target"], "dispatch");
            assert_eq!(action["reason"], "Asked in chat");
            assert!(action["atMs"].as_u64().unwrap() > 0);
            (
                action["change"].clone(),
                action["outcome"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    audit.reverse();
    audit
}

fn saved(registry: &Registry) -> DispatchSettings {
    registry
        .service
        .settings
        .read::<DispatchSettings>()
        .unwrap()
        .value
}

async fn published(registry: &Registry) -> Option<DispatchSettings> {
    registry
        .service
        .state
        .lock()
        .await
        .settings
        .dispatch
        .clone()
}

fn database(registry: &Registry) -> rusqlite::Connection {
    let root = registry.service.storage.database().path();
    rusqlite::Connection::open(root.join("engine.sqlite")).unwrap()
}

#[tokio::test]
async fn a_planner_changes_every_dispatch_setting_with_an_audited_reason() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    registry.enroll("beta-planner").await;
    let (_, beta) = planner_projects(&registry).await;
    let before = read(&registry, SETTINGS).await;
    let requested = json!({
        "mode": "held",
        "usage": "high",
        "usageUntilMs": now_ms() + 60_000,
        "heavySlots": 2,
        "totalSlots": 7,
        "projectDefaultSlots": 3,
        "projectSlotOverrides": {&beta: 1},
        "threadRetentionDays": 9,
        "threadRetentionIntervalHours": 6,
        "plannerModel": {"provider": "codex", "model": "fixture-model", "effort": "low"},
    });
    // The request names every stored field, so a new one needs a case here.
    assert_eq!(
        requested.as_object().unwrap().keys().collect::<Vec<_>>(),
        before["value"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>()
    );
    let changes = registry.service.settings_changes.subscribe();
    let body = json!({
        "revision": before["revision"], "reason": "  Asked in chat \n", "change": requested,
    });
    let response = caller_request(&registry.api, Method::POST, CHANGE, PLANNER, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let answer = json_body(response).await;
    assert_eq!(answer["changed"], true);
    assert_eq!(answer["value"], requested);
    assert_ne!(answer["revision"], before["revision"]);
    assert!(changes.has_changed().unwrap(), "the board resyncs");
    let after = read(&registry, SETTINGS).await;
    assert_eq!(after["value"], requested);
    assert_eq!(after["revision"], answer["revision"]);
    assert_eq!(published(&registry).await, Some(saved(&registry)));
    assert_eq!(audit(&registry).await, [(requested, "applied".to_owned())]);

    // One field leaves the others alone, and the record outlives a restart.
    let narrow = json!({"totalSlots": 8});
    let response = change(&registry, PLANNER, &after["revision"], narrow.clone()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut expected = after["value"].clone();
    expected["totalSlots"] = json!(8);
    assert_eq!(json_body(response).await["value"], expected);
    let recorded = read(&registry, ACTIONS).await;
    assert_eq!(recorded.as_array().unwrap().len(), 2);
    assert_eq!(recorded[0]["change"], narrow);
    let registry = registry.reopen();
    let operator = json_body(get_as(&registry.api, ACTIONS, &BOARD_KEY).await).await;
    assert_eq!(operator, recorded);
}

/// Store a task with a sent run which the scheduler won't look at for an hour.
async fn hold_run(registry: &Registry) {
    let head: Head = "a".repeat(40).parse().unwrap();
    let (mut holder, _, _) = crate::tests::reservation("holder", Entry::Brief, &head);
    let instance = holder.run().unwrap().launch().instance.clone();
    holder.record_send(&instance, 1).unwrap();
    store_held_run(registry, &holder).await;
}

async fn store_held_run(registry: &Registry, holder: &Task) {
    let later = tokio::time::Instant::now() + Duration::from_hours(1);
    let mut state = registry.service.state.lock().await;
    state
        .store
        .create_with_facts(
            holder,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    state
        .schedule
        .wake("holder", later, crate::schedule::Priority::Refresh);
}

async fn hold_running_run(registry: &Registry) -> TaskRow {
    let service = &registry.service;
    let identity = Identity {
        id: "holder".into(),
        reference: "holder".into(),
        repository: ALPHA_REPO.into(),
        base: "main".into(),
        entry: Entry::Brief,
        origin_thread: None,
    };
    let route = service.ensure_project_route(&identity).await.unwrap();
    let worktrees = service.worktrees();
    let checkout = worktrees
        .registered(&route.checkout, ALPHA_REPO, &identity.id)
        .unwrap();
    let head = git(&route.checkout, &["rev-parse", "HEAD"])
        .parse()
        .unwrap();
    let observation = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(Forge::Absent),
        workspace: Observed::Known(checkout.allocate(&head).unwrap()),
    };
    let mut task = Task::new_report_only(identity, BRIEF.into(), route.project_id.clone(), None);
    assert_eq!(
        task.reconcile(&observation),
        Action::Advance(Phase::Working)
    );
    let instance = task.next_launch_instance().unwrap();
    let inputs = RunRequest {
        binding: route.binding(&checkout).unwrap(),
        dispatch: Dispatch::Create {
            title: "Held fixture".into(),
            profile: RoleProfile {
                instance_id: "codex".into(),
                model: "fixture".into(),
                runtime_mode: "auto".into(),
                options: Vec::new(),
            },
        },
        parent: None,
        text: "Fixture assignment".into(),
    }
    .inputs(&instance, "thread:holder".into(), 1)
    .unwrap();
    let wire: Value = serde_json::from_str(&inputs.input).unwrap();
    task.reserve_grouped_launch(&observation, inputs, &[3; 32], None, "fixture-group".into())
        .unwrap();
    task.record_send(&instance, 2).unwrap();
    {
        let mut native = registry.notices.lock().unwrap();
        let launch = &wire["payload"];
        native.launches.push(launch.clone());
        native.started = true;
        native.sends.push(json!({
            "threadId": launch["threadId"], "messageId": launch["initialMessage"]["messageId"],
            "accepted": true,
        }));
    }
    store_held_run(registry, &task).await;
    service.task("holder").await.unwrap()
}

async fn assert_running_run_stopped(registry: &Registry, before: &TaskRow) {
    let service = &registry.service;
    let outcomes = tokio::time::timeout(
        Duration::from_secs(10),
        service.pass_with_host(&service.host.fixture_pass()),
    )
    .await
    .expect("Stop wakes a scheduler pass")
    .unwrap();
    let outcome = outcomes
        .iter()
        .find(|outcome| outcome.task == "holder")
        .unwrap();
    assert_eq!(
        *outcome.result.as_ref().unwrap(),
        Action::Wait(WaitReason::Stopping)
    );
    let after = service.task("holder").await.unwrap();
    let prior = before.task.run().unwrap();
    let revoked = after.task.run().unwrap();
    assert_eq!(after.version, before.version + 1);
    assert!(revoked.revoked());
    assert_eq!(revoked.launch().instance, prior.launch().instance);
    assert_eq!(revoked.last_send_at_ms(), prior.last_send_at_ms());
    assert_eq!(
        registry.notices.lock().unwrap().controls,
        [json!({
            "type": "run.interrupt", "commandId": format!("{}-run.interrupt", prior.launch().instance),
            "threadId": prior.launch().thread, "runId": "notice-run",
        })]
    );
}

async fn run_is_woken(registry: &Registry) -> bool {
    let state = registry.service.state.lock().await;
    state.schedule.due("holder").expect("held run") <= tokio::time::Instant::now()
}

/// Rename the column a Stop reads to find its runs, so that read fails.
fn rename_column(registry: &Registry, from: &str, to: &str) {
    database(registry)
        .execute_batch(&format!("ALTER TABLE tasks RENAME COLUMN {from} TO {to}"))
        .unwrap();
}

async fn schedule(registry: &Registry) -> bool {
    let mut failure = None;
    tokio::time::timeout(
        Duration::from_secs(10),
        registry.service.wait_due_task(&mut failure),
    )
    .await
    .expect("a scheduler pass")
    .is_ok()
}

async fn assert_incomplete(response: Response) {
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        json_body(response).await["error"]
            .as_str()
            .unwrap()
            .starts_with("The change was saved, but Stop has not reached every run.")
    );
}

#[tokio::test]
async fn a_planner_stop_wakes_held_runs() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let before = hold_running_run(&registry).await;
    let service = &registry.service;
    assert_eq!(
        Box::pin(service.advance(&before, &service.host.fixture_pass()))
            .await
            .unwrap(),
        Action::Wait(WaitReason::Running),
    );
    assert!(!run_is_woken(&registry).await);
    let revision = read(&registry, SETTINGS).await["revision"].clone();
    let stop = json!({"mode": "stopped"});
    let response = change(&registry, PLANNER, &revision, stop.clone()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(saved(&registry).mode, DispatchMode::Stopped);
    assert!(run_is_woken(&registry).await);
    assert_running_run_stopped(&registry, &before).await;
    assert_eq!(audit(&registry).await, [(stop, "applied".to_owned())]);
}

#[tokio::test]
async fn a_stop_which_misses_its_runs_fails_until_a_retry_delivers_it() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    hold_run(&registry).await;
    let revision = read(&registry, SETTINGS).await["revision"].clone();
    let stop = json!({"mode": "stopped"});
    rename_column(&registry, "run", "hidden_run");
    let incomplete = [(stop.clone(), "incomplete".to_owned())];

    // The request and its repeat both fail while the runs can't be read.
    for _ in 0..2 {
        assert_incomplete(change(&registry, PLANNER, &revision, stop.clone()).await).await;
        assert_eq!(saved(&registry).mode, DispatchMode::Stopped);
        assert_eq!(published(&registry).await, Some(saved(&registry)));
        assert!(!run_is_woken(&registry).await);
        assert_eq!(audit(&registry).await, incomplete);
    }

    rename_column(&registry, "hidden_run", "run");
    let retry = change(&registry, PLANNER, &revision, stop.clone()).await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(json_body(retry).await["changed"], false);
    assert!(run_is_woken(&registry).await);
    // The record keeps what happened when the action ran.
    assert_eq!(audit(&registry).await, incomplete);
}

#[tokio::test]
async fn the_scheduler_delivers_an_owed_stop_including_after_a_restart() {
    for restart in [false, true] {
        let mut registry = registry().await;
        registry.enroll(PLANNER).await;
        let before = hold_running_run(&registry).await;
        let revision = read(&registry, SETTINGS).await["revision"].clone();
        rename_column(&registry, "run", "hidden_run");
        let stop = json!({"mode": "stopped"});
        assert_incomplete(change(&registry, PLANNER, &revision, stop).await).await;
        assert!(!schedule(&registry).await);
        rename_column(&registry, "hidden_run", "run");
        if restart {
            registry = registry.reopen();
            assert_eq!(
                published(&registry).await.unwrap().mode,
                DispatchMode::Stopped
            );
            assert_eq!(registry.service.task("holder").await.unwrap(), before);
        }

        assert_running_run_stopped(&registry, &before).await;
        assert!(!registry.service.state.lock().await.stop_owed);
        let actions = json_body(get_as(&registry.api, ACTIONS, &BOARD_KEY).await).await;
        assert_eq!(actions[0]["outcome"], "incomplete", "restart: {restart}");
    }
}

#[tokio::test]
async fn a_later_stop_never_completes_one_which_was_replaced() {
    for restart in [false, true] {
        let mut registry = registry().await;
        registry.enroll(PLANNER).await;
        hold_run(&registry).await;
        let before = read(&registry, SETTINGS).await;
        rename_column(&registry, "run", "hidden_run");
        let stop = json!({"mode": "stopped"});
        assert_incomplete(change(&registry, PLANNER, &before["revision"], stop.clone()).await)
            .await;
        let incomplete = [(stop, "incomplete".to_owned())];

        // Dispatch runs and stops again while no audit record can be rewritten.
        fail_outcome_writes(&registry);
        assert_eq!(set_mode(&registry, "running").await, StatusCode::OK);
        // The operator's own writes keep working, and owe the new Stop.
        assert_eq!(
            set_mode(&registry, "stopped").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(!run_is_woken(&registry).await);
        allow_outcome_writes(&registry);
        rename_column(&registry, "hidden_run", "run");
        if restart {
            registry = registry.reopen();
        }

        assert!(schedule(&registry).await);
        assert!(!registry.service.state.lock().await.stop_owed);
        let actions = json_body(get_as(&registry.api, ACTIONS, &BOARD_KEY).await).await;
        assert_eq!(actions.as_array().unwrap().len(), incomplete.len());
        assert_eq!(actions[0]["outcome"], "incomplete", "restart: {restart}");
    }
}

/// An operator's Settings write of the Dispatch mode.
async fn set_mode(registry: &Registry, mode: &str) -> StatusCode {
    let mut current = read(registry, SETTINGS).await;
    current["value"]["mode"] = json!(mode);
    let body = json!({"revision": current["revision"], "value": current["value"]});
    put_settings(&registry.api, SETTINGS, &BOARD_KEY, &body)
        .await
        .status()
}

fn fail_outcome_writes(registry: &Registry) {
    database(registry)
        .execute_batch(
            "CREATE TRIGGER fail_outcome BEFORE UPDATE ON planner_actions
             BEGIN SELECT RAISE(ABORT, 'injected outcome failure'); END;",
        )
        .unwrap();
}

fn allow_outcome_writes(registry: &Registry) {
    database(registry)
        .execute_batch("DROP TRIGGER fail_outcome")
        .unwrap();
}

#[tokio::test]
async fn a_repeat_delivers_a_stop_without_proving_a_lost_or_uncertain_outcome() {
    for (unconfirmed, lost, restart) in [
        (false, true, false),
        (false, true, true),
        (true, false, false),
        (true, false, true),
        (true, true, true),
    ] {
        let case = format!("unconfirmed: {unconfirmed}, lost: {lost}, restart: {restart}");
        let mut registry = registry().await;
        registry.enroll(PLANNER).await;
        hold_run(&registry).await;
        let revision = read(&registry, SETTINGS).await["revision"].clone();
        let stop = json!({"mode": "stopped"});
        registry
            .service
            .unconfirmed_settings_saves
            .store(unconfirmed, Ordering::Relaxed);
        rename_column(&registry, "run", "hidden_run");
        if lost {
            fail_outcome_writes(&registry);
        }

        let response = change(&registry, PLANNER, &revision, stop.clone()).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{case}");
        assert_eq!(saved(&registry).mode, DispatchMode::Stopped, "{case}");
        let recorded = [(
            stop.clone(),
            if lost { "pending" } else { "uncertain" }.to_owned(),
        )];
        assert_eq!(audit(&registry).await, recorded, "{case}");

        rename_column(&registry, "hidden_run", "run");
        if lost {
            allow_outcome_writes(&registry);
        }
        if restart {
            registry = registry.reopen();
            registry.enroll(PLANNER).await;
        }
        let retry = change(&registry, PLANNER, &revision, stop).await;
        assert_eq!(retry.status(), StatusCode::OK, "{case}");
        assert_eq!(json_body(retry).await["changed"], false, "{case}");
        assert!(run_is_woken(&registry).await, "{case}");
        assert!(!registry.service.state.lock().await.stop_owed, "{case}");
        // A delivered wake says nothing about whether this save is durable.
        assert_eq!(audit(&registry).await, recorded, "{case}");
    }
}

#[tokio::test]
async fn a_wake_never_confirms_an_unconfirmed_save() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    hold_run(&registry).await;
    let revision = read(&registry, SETTINGS).await["revision"].clone();
    registry
        .service
        .unconfirmed_settings_saves
        .store(true, Ordering::Relaxed);
    let stop = json!({"mode": "stopped"});
    let response = change(&registry, PLANNER, &revision, stop.clone()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(run_is_woken(&registry).await);
    assert!(!registry.service.state.lock().await.stop_owed);
    let uncertain = [(stop, "uncertain".to_owned())];
    assert_eq!(audit(&registry).await, uncertain);

    let registry = registry.reopen();
    assert!(schedule(&registry).await);
    let actions = json_body(get_as(&registry.api, ACTIONS, &BOARD_KEY).await).await;
    assert_eq!(actions[0]["outcome"], "uncertain");
}

#[tokio::test]
async fn an_operator_stop_is_owed_again_after_a_restart() {
    for unconfirmed in [false, true] {
        let registry = registry().await;
        registry.enroll(PLANNER).await;
        hold_run(&registry).await;
        let mut current = read(&registry, SETTINGS).await;
        current["value"]["mode"] = json!("stopped");
        let body = json!({"revision": current["revision"], "value": current["value"]});
        registry
            .service
            .unconfirmed_settings_saves
            .store(unconfirmed, Ordering::Relaxed);
        rename_column(&registry, "run", "hidden_run");
        let response = put_settings(&registry.api, SETTINGS, &BOARD_KEY, &body).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        rename_column(&registry, "hidden_run", "run");

        let registry = registry.reopen();
        registry.enroll(PLANNER).await;
        // No scheduler pass has seen the run in this process.
        assert!(
            registry
                .service
                .state
                .lock()
                .await
                .schedule
                .due("holder")
                .is_none()
        );
        let stored = read(&registry, SETTINGS).await["revision"].clone();
        let repeat = change(&registry, PLANNER, &stored, json!({"mode": "stopped"})).await;
        assert_eq!(repeat.status(), StatusCode::OK);
        assert!(run_is_woken(&registry).await, "unconfirmed: {unconfirmed}");
        assert!(audit(&registry).await.is_empty());
    }
}

#[tokio::test]
async fn a_lost_refusal_stays_pending_after_an_identical_operator_stop() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    hold_run(&registry).await;
    let before = read(&registry, SETTINGS).await;
    // Save once so the settings file and its folder exist.
    let seed = change(
        &registry,
        PLANNER,
        &before["revision"],
        json!({"totalSlots": 8}),
    )
    .await;
    assert_eq!(seed.status(), StatusCode::OK);
    let current = read(&registry, SETTINGS).await;
    let config = registry.service.settings.home().join("config");
    let writable = std::fs::metadata(&config).unwrap().permissions();

    // A Stop at the current revision fails before it publishes, and the
    // outcome which would say so is lost.
    fail_outcome_writes(&registry);
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o500)).unwrap();
    let stop = json!({"mode": "stopped"});
    let failed = change(&registry, PLANNER, &current["revision"], stop.clone()).await;
    std::fs::set_permissions(&config, writable).unwrap();
    assert!(!failed.status().is_success());
    assert_eq!(read(&registry, SETTINGS).await, current);
    allow_outcome_writes(&registry);

    // The operator then saves exactly the settings that request asked for.
    let mut value = current["value"].clone();
    value["mode"] = json!("stopped");
    let body = json!({"revision": current["revision"], "value": value});
    let operator = put_settings(&registry.api, SETTINGS, &BOARD_KEY, &body).await;
    assert_eq!(operator.status(), StatusCode::OK);
    assert!(run_is_woken(&registry).await);
    let recorded = [
        (json!({"totalSlots": 8}), "applied".to_owned()),
        (stop.clone(), "pending".to_owned()),
    ];
    assert_eq!(audit(&registry).await, recorded);

    let registry = registry.reopen();
    registry.enroll(PLANNER).await;
    let stored = read(&registry, SETTINGS).await["revision"].clone();
    let repeat = change(&registry, PLANNER, &stored, stop).await;
    assert_eq!(repeat.status(), StatusCode::OK);
    assert!(run_is_woken(&registry).await);
    assert_eq!(audit(&registry).await, recorded);
}

#[tokio::test]
async fn dispatch_changes_need_a_reason_and_a_project_bound_planner() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let before = read(&registry, SETTINGS).await;
    let revision = &before["revision"];
    let request = |reason: &str| json!({"revision": revision, "reason": reason, "change": {"mode": "paused"}});
    let send = |actor: &'static str, body: Value| {
        caller_request(&registry.api, Method::POST, CHANGE, actor, body)
    };

    for reason in ["", " \n\t ", &"x".repeat(4001)] {
        let response = send(PLANNER, request(reason)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            json_body(response).await["error"],
            ServiceError::PlannerActionReason.to_string()
        );
    }
    let missing = json!({"revision": revision, "change": {"mode": "paused"}});
    assert_eq!(
        send(PLANNER, missing).await.status(),
        StatusCode::BAD_REQUEST
    );
    // The caller's thread is the actor. A request can't name another.
    let mut named = request("Not mine to name");
    named["actor"] = json!("beta-planner");
    assert_eq!(send(PLANNER, named).await.status(), StatusCode::BAD_REQUEST);

    for actor in ["child", "closed"] {
        let response = send(actor, request("Not mine to do")).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{actor}");
    }
    // A verified thread with no project keeps its reads but not this command.
    let scratch = send(SCRATCH_AGENT, request("From a scratch folder")).await;
    assert_eq!(scratch.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(scratch).await["error"],
        ServiceError::PlannerActionAuthority.to_string()
    );
    let scratch_read = caller_request(
        &registry.api,
        Method::GET,
        SETTINGS,
        SCRATCH_AGENT,
        Value::Null,
    )
    .await;
    assert_eq!(scratch_read.status(), StatusCode::OK);
    let operator = post_as(&registry.api, CHANGE, &BOARD_KEY, &request("Operator")).await;
    assert_eq!(operator.status(), StatusCode::FORBIDDEN);
    let forged = post_as(&registry.api, CHANGE, &[1; 32], &request("Forged")).await;
    assert_eq!(forged.status(), StatusCode::UNAUTHORIZED);
    let direct = caller_request(
        &registry.api,
        Method::PUT,
        SETTINGS,
        PLANNER,
        json!({"revision": revision, "value": before["value"]}),
    )
    .await;
    assert_eq!(direct.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        json_body(direct).await["error"],
        "settings writes require an operator"
    );

    assert_eq!(read(&registry, SETTINGS).await, before);
    assert_eq!(read(&registry, ACTIONS).await, json!([]));
    let longest = send(PLANNER, request(&"x".repeat(4000))).await;
    assert_eq!(longest.status(), StatusCode::OK);
}

#[tokio::test]
async fn refused_changes_are_audited_and_a_repeat_of_the_stored_state_is_done() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let first = read(&registry, SETTINGS).await["revision"].clone();
    let pause = json!({"mode": "paused"});
    let applied = json_body(change(&registry, PLANNER, &first, pause.clone()).await).await;

    // A retry after a lost answer is done and records nothing.
    let changes = registry.service.settings_changes.subscribe();
    let retry = change(&registry, PLANNER, &first, pause.clone()).await;
    assert_eq!(retry.status(), StatusCode::OK);
    let retry = json_body(retry).await;
    assert_eq!(retry["changed"], false);
    assert_eq!(retry["revision"], applied["revision"]);
    assert!(!changes.has_changed().unwrap());
    assert_eq!(audit(&registry).await.len(), 1);

    // Once the operator moves on, the old request is stale.
    let mut value = applied["value"].clone();
    value["mode"] = json!("running");
    let operator = put_settings(
        &registry.api,
        SETTINGS,
        &BOARD_KEY,
        &json!({"revision": applied["revision"], "value": value}),
    )
    .await;
    assert_eq!(operator.status(), StatusCode::OK);
    let current = read(&registry, SETTINGS).await;
    let stale = change(&registry, PLANNER, &first, pause.clone()).await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);

    let invalid = json!({"heavySlots": 9, "totalSlots": 2});
    let response = change(&registry, PLANNER, &current["revision"], invalid.clone()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(response).await["error"],
        "heavy slots cannot exceed total slots"
    );
    // A request that doesn't name Dispatch fields never reaches the audit.
    for unusable in [
        json!({"globalSlots": 1}),
        json!({"totalSlots": "many"}),
        json!({"plannerModel": {"provider": "codex", "model": "m", "token": "secret"}}),
    ] {
        let response = change(&registry, PLANNER, &current["revision"], unusable).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(read(&registry, SETTINGS).await, current);
    assert_eq!(published(&registry).await, Some(saved(&registry)));
    // The operator's own write adds no planner action.
    assert_eq!(
        audit(&registry).await,
        [
            (pause.clone(), "applied".to_owned()),
            (pause, "refused".to_owned()),
            (invalid, "refused".to_owned()),
        ]
    );
}

#[tokio::test]
async fn a_proof_that_goes_stale_before_the_change_refuses_it() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let before = read(&registry, SETTINGS).await;
    let request = change(
        &registry,
        PLANNER,
        &before["revision"],
        json!({"mode": "stopped"}),
    );
    tokio::pin!(request);
    // Queue on the state lock behind the request's admission check, so the
    // proof is withdrawn before the handler takes the lock to change anything.
    let held = registry.service.state.lock().await;
    assert!(futures_util::poll!(&mut request).is_pending());
    let withdraw = registry.service.state.lock();
    tokio::pin!(withdraw);
    assert!(futures_util::poll!(&mut withdraw).is_pending());
    drop(held);
    assert!(futures_util::poll!(&mut request).is_pending());
    {
        let mut state = withdraw.await;
        state.enrolled_planners.clear();
        registry.archived.store(true, Ordering::Relaxed);
    }
    let response = request.await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        saved(&registry),
        serde_json::from_value(before["value"].clone()).unwrap()
    );
    let state = registry.service.state.lock().await;
    assert!(state.store.planner_actions(10).unwrap().is_empty());
}

#[tokio::test]
async fn a_dispatch_change_is_never_reported_done_without_its_record() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    let before = read(&registry, SETTINGS).await;
    let pause = json!({"mode": "paused"});
    database(&registry)
        .execute_batch(
            "CREATE TRIGGER fail_intent BEFORE INSERT ON planner_actions
             BEGIN SELECT RAISE(ABORT, 'injected intent failure'); END;",
        )
        .unwrap();
    let response = change(&registry, PLANNER, &before["revision"], pause.clone()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(read(&registry, SETTINGS).await, before);
    assert!(audit(&registry).await.is_empty());

    database(&registry)
        .execute_batch(
            "DROP TRIGGER fail_intent;
             CREATE TRIGGER fail_outcome BEFORE UPDATE ON planner_actions
             BEGIN SELECT RAISE(ABORT, 'injected outcome failure'); END;",
        )
        .unwrap();
    let response = change(&registry, PLANNER, &before["revision"], pause.clone()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        json_body(response).await["error"]
            .as_str()
            .unwrap()
            .starts_with("The change was saved, but its audit outcome could not be recorded.")
    );
    assert_eq!(saved(&registry).mode, DispatchMode::Paused);
    assert_eq!(published(&registry).await, Some(saved(&registry)));
    assert_eq!(
        audit(&registry).await,
        [(pause.clone(), "pending".to_owned())]
    );
    let retry = change(&registry, PLANNER, &before["revision"], pause).await;
    assert_eq!(json_body(retry).await["changed"], false);
    assert_eq!(audit(&registry).await.len(), 1);
}

#[tokio::test]
async fn planner_dispatch_saves_wake_settings_readers_after_effect_and_stay_quiet_on_refusal() {
    let registry = registry().await;
    registry.enroll(PLANNER).await;
    hold_run(&registry).await;
    let initial = read(&registry, SETTINGS).await;
    let mut settings_changes = registry.service.settings_changes.subscribe();
    let storage_changes = registry.service.storage_changes.subscribe();

    // Pre-publication refusals record refusal audit and never wake Settings readers.
    let stale = change(
        &registry,
        PLANNER,
        &json!("stale-rev"),
        json!({"mode": "paused"}),
    )
    .await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let invalid = change(
        &registry,
        PLANNER,
        &initial["revision"],
        json!({"heavySlots": 9, "totalSlots": 2}),
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert!(!settings_changes.has_changed().unwrap());
    assert!(!storage_changes.has_changed().unwrap());

    // Post-persistence Stop delivery error wakes Settings readers, preserves planner error and audit.
    rename_column(&registry, "run", "hidden_run");
    let stop = json!({"mode": "stopped"});
    assert_incomplete(change(&registry, PLANNER, &initial["revision"], stop.clone()).await).await;
    assert!(settings_changes.has_changed().unwrap());
    assert!(!storage_changes.has_changed().unwrap());
    settings_changes.mark_unchanged();
    assert_eq!(saved(&registry).mode, DispatchMode::Stopped);
    assert_eq!(published(&registry).await, Some(saved(&registry)));

    // Restore run column and deliver owed Stop on retry without extra settings wake.
    rename_column(&registry, "hidden_run", "run");
    let after_stop = read(&registry, SETTINGS).await;
    let retry = change(&registry, PLANNER, &after_stop["revision"], stop.clone()).await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(json_body(retry).await["changed"], false);
    assert!(run_is_woken(&registry).await);
    assert!(!settings_changes.has_changed().unwrap());

    // Uncertain publication wakes Settings readers, recovers state, and records uncertain audit.
    registry
        .service
        .unconfirmed_settings_saves
        .store(true, Ordering::Relaxed);
    let pause = json!({"mode": "paused", "totalSlots": 10});
    let uncertain = change(&registry, PLANNER, &after_stop["revision"], pause.clone()).await;
    assert_eq!(uncertain.status(), StatusCode::SERVICE_UNAVAILABLE);
    let uncertain_error = json_body(uncertain).await["error"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        !uncertain_error.starts_with("The change was saved, but Stop has not reached every run.")
    );
    assert!(settings_changes.has_changed().unwrap());
    assert!(!storage_changes.has_changed().unwrap());
    assert_eq!(saved(&registry).mode, DispatchMode::Paused);
    assert_eq!(saved(&registry).total_slots, 10);
    assert_eq!(published(&registry).await, Some(saved(&registry)));
    assert_eq!(
        audit(&registry).await,
        [
            (json!({"mode": "paused"}), "refused".to_owned()),
            (
                json!({"heavySlots": 9, "totalSlots": 2}),
                "refused".to_owned()
            ),
            (stop, "incomplete".to_owned()),
            (pause, "uncertain".to_owned()),
        ]
    );
}
