use std::os::unix::fs::PermissionsExt;

use super::*;

mod runner_retries;

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one loopback trace crosses forge, native host, callback, and restart"
)]
async fn conflict_continues_the_bound_worker_once_across_a_lost_reply_and_restart() {
    let (home, mut service) = fixture(GitHub::new("unused-fixture").unwrap());
    let project = service.fixture().clone();
    let old_head = project.start.clone();
    let pr = PullRequest {
        url: format!("https://github.com/{REPOSITORY}/pull/1"),
        head: old_head.clone(),
    };
    let mut task = Task::new(
        nucleus_core::Identity {
            id: "worker".into(),
            reference: "worker".into(),
            repository: REPOSITORY.into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        "---\ncomplexity: normal\n---\nResolve the fixture conflict.".into(),
        None,
    );
    let mut observation = Observation {
        host: Observed::Unknown,
        forge: Observed::Known(Forge::Absent),
        workspace: Observed::Known(Workspace::Clean(old_head.clone())),
    };
    assert_eq!(
        task.reconcile(&observation),
        Action::Advance(Phase::Working)
    );
    let worker: nucleus_core::profiles::Profile = serde_json::from_value(
        json!({"id":"fixture", "capability":"worker", "provider":"codex", "model":"fixture"}),
    )
    .unwrap();
    let reviewer: nucleus_core::profiles::Profile = serde_json::from_value(
        json!({"id":"reviewer", "capability":"worker", "provider":"codex", "model":"other"}),
    )
    .unwrap();
    crate::profiles::tests::finish_profile_run(
        &mut task,
        &mut observation,
        (&worker, "worker", "thread:worker"),
        Report::Work(pr.into()),
        Phase::Reviewing,
    );
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&project.checkout, REPOSITORY, "worker")
        .unwrap();
    checkout.allocate(&old_head).unwrap();
    let binding = service.binding(&checkout).unwrap();
    let reviewer_wire = RunRequest {
        binding: binding.clone(),
        dispatch: Dispatch::Create {
            title: "Reviewer".into(),
            profile: nucleus_hosts::RoleProfile {
                instance_id: "provider".into(),
                model: "other".into(),
                options: vec![],
                runtime_mode: "full-access".into(),
            },
        },
        parent: None,
        text: "Review".into(),
    }
    .inputs(
        &task.next_launch_instance().unwrap(),
        "thread:reviewer".into(),
        1,
    )
    .unwrap()
    .input;
    crate::profiles::tests::finish_profile_run_with_input(
        &mut task,
        &mut observation,
        (&reviewer, "reviewer", "thread:reviewer"),
        Report::Review {
            head: old_head.clone(),
            decision: Review::Approve,
            summary: "Approved the original head".into(),
            finding_titles: vec![],
            no_code_defect: false,
        },
        Phase::Merging,
        reviewer_wire,
    );

    let owned = checkout.path().to_owned();
    crate::tests::git(
        &owned,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "Resolve the merge conflict",
        ],
    );
    let new_head: Head = crate::tests::git(&owned, &["rev-parse", "HEAD"])
        .parse()
        .unwrap();
    crate::tests::git(&owned, &["reset", "--hard", old_head.as_str()]);

    let published = Arc::new(AtomicBool::new(false));
    let merge_requests = Arc::new(AtomicUsize::new(0));
    let pull = |head| {
        let mut wire = forge_pull(head);
        wire["head"]["ref"] = json!("ns-worker");
        wire
    };
    let checks = {
        let mut wire = forge_checks(&old_head);
        wire["data"]["repository"]["pullRequest"]["mergeable"] = json!("CONFLICTING");
        wire["data"]["repository"]["pullRequest"]["mergeStateStatus"] = json!("DIRTY");
        wire
    };
    let (old_pull, new_pull, new_checks) =
        (pull(&old_head), pull(&new_head), forge_checks(&new_head));
    let (pull_published, checks_published) = (Arc::clone(&published), Arc::clone(&published));
    let writes = Arc::clone(&merge_requests);
    let api = Router::new()
        .route(
            &format!("/repos/{REPOSITORY}/pulls/1"),
            get(move || async move {
                Json(if pull_published.load(Ordering::Relaxed) {
                    new_pull
                } else {
                    old_pull
                })
            }),
        )
        .route(
            "/graphql",
            post(move || async move {
                Json(if checks_published.load(Ordering::Relaxed) {
                    new_checks
                } else {
                    checks
                })
            }),
        )
        .route(
            &format!("/repos/{REPOSITORY}/pulls/1/merge"),
            put(move || async move {
                writes.fetch_add(1, Ordering::Relaxed);
                StatusCode::FORBIDDEN
            }),
        );
    let (forge, forge_server) = serve_forge(api).await;
    service.forge = forge;

    let parent_thread = nucleus_hosts::parent_thread(Path::new(&binding.worktree_path));
    let selection = json!({"instanceId":"provider","model":"fixture"});
    let native_selection = selection.clone();
    let root = project.checkout.clone();
    let instance = task.next_launch_instance().unwrap();
    let accepted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let returns = Arc::new(AtomicBool::new(false));
    let (native_accepted, native_returns) = (Arc::clone(&accepted), Arc::clone(&returns));
    let parent_runs = Arc::new(std::sync::Mutex::new(
        crate::profiles::tests::NativeRuns::default(),
    ));
    let parent_root = root.clone();
    let (host, native_server) = native_fixture(move |request| {
        let payload = &request["payload"];
        if request["tag"] == "orchestration.launchThread"
            || (request["tag"] == "orchestration.subscribeThread" && payload["threadId"] == parent_thread)
        {
            return crate::profiles::tests::native_response(request, &parent_root, &mut parent_runs.lock().unwrap());
        }
        let id = &request["id"];
        let snapshot = match request["tag"].as_str() {
            Some("orchestration.subscribeShell") => json!({"snapshot":{
                "projects":[{"id":binding.project_id,"workspaceRoot":root}]
            }}),
            Some("orchestration.subscribeThread") => {
                let payloads = native_accepted.lock().unwrap();
                let runs = if payloads.is_empty() || payload["threadId"] != "thread:worker" {
                    json!([])
                } else {
                    let status = if native_returns.load(Ordering::Relaxed) { "completed" } else { "running" };
                    json!([{"id":"native-continuation","status":status,"userMessageId":payloads[0]}])
                };
                json!({"projection":{
                    "thread":{"id":payload["threadId"],"projectId":binding.project_id, "parentThreadId":parent_thread,
                        "worktreePath":binding.worktree_path,"branch":binding.branch,
                        "providerInstanceId":"provider","modelSelection":if payload["threadId"] == "thread:reviewer" { json!({"instanceId":"provider","model":"other"}) } else { native_selection.clone() }},
                    "runs":runs,"messages":[],"runtimeRequests":[],"providerThreads":[],"turnItems":[]
                }})
            }
            Some("orchestration.dispatchCommand") => {
                assert_eq!(payload["type"], "message.dispatch");
                assert_eq!(payload["threadId"], "thread:worker");
                assert_eq!(payload["commandId"], instance);
                assert_eq!(payload["modelSelection"], native_selection);
                assert!(payload["text"].as_str().unwrap().contains("resolve the conflicts"));
                native_accepted.lock().unwrap().push(payload["messageId"].clone());
                return serde_json::Value::Null;
            }
            Some("server.getConfig") => {
                return json!({"_tag": "Exit", "requestId": id, "exit": {
                    "_tag": "Success", "value": {
                        "environment": {"orchestrationProtocolVersion": 2},
                        "providers": [{"instanceId": "provider", "driver":"codex", "enabled": true,
                            "status": "ready", "models": [{"slug": "fixture"}, {"slug":"other"}]},
                            {"instanceId":"fixture-acp", "driver":"acpRegistry", "enabled":true, "status":"ready", "models":[{"slug":"nucleus"}]}]
                    }
                }});
            }
            _ => panic!("unexpected native request {request}"),
        };
        let mut snapshot = snapshot;
        snapshot["kind"] = json!("snapshot");
        snapshot["snapshotSequence"] = json!(12);
        json!({"_tag":"Chunk","requestId":id,"values":[snapshot,{"kind":"synchronized"}]})
    }).await;
    service.host = host;
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &task,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    let advance = async |service: &Service| {
        let row = service.task("worker").await.unwrap();
        Box::pin(service.advance(&row, &service.host.fixture_pass())).await
    };

    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Advance(Phase::Working)
    );
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Launch {
            via: Launch::Continue {
                thread: "thread:worker".into()
            },
            role: Role::Worker
        }
    );
    let retained = service.task("worker").await.unwrap();
    let launch = retained.task.run().unwrap().launch();
    let wire: serde_json::Value = serde_json::from_str(&launch.input).unwrap();
    assert_eq!(wire["selection"], selection);
    assert_eq!(wire["payload"]["modelSelection"], selection);
    assert!(
        advance(&service).await.is_err(),
        "the accepted send loses its reply"
    );
    assert_eq!(
        *accepted.lock().unwrap(),
        vec![wire["payload"]["messageId"].clone()]
    );
    let sent = service.task("worker").await.unwrap();
    assert!(sent.task.run().unwrap().last_send_at_ms().is_some());

    let host = nucleus_hosts::T3::new(service.host.endpoint(), "fixture").unwrap();
    let forge = std::mem::replace(&mut service.forge, GitHub::new("unused-fixture").unwrap());
    drop(service);
    let settings = nucleus_store::SettingsFile::open(&home.path().canonicalize().unwrap()).unwrap();
    // The continuation is reused under the ACP parent, which is what the recheck guards.
    host.fixture_project_shell(
        &serde_json::json!({
            "projects": [{"id": project.host_project, "workspaceRoot": project.checkout}],
            "threads": []
        }),
        "fixture-acp",
    );
    let service = Service::open_projects(
        settings.lock_profile().unwrap(),
        "fixture-acp".into(),
        host,
        forge,
        "127.0.0.1:9".parse().unwrap(),
        std::env::current_exe().unwrap(),
    )
    .unwrap();
    service.state.lock().await.settings.profiles = Some(Arc::new(serde_json::from_value(json!({"profiles":[
        {"name":"Worker", "providerInstanceId":"provider", "selection":{"id":"fixture", "provider":"codex", "model":"fixture"}},
        {"name":"Reviewer", "providerInstanceId":"provider", "selection":{"id":"reviewer", "provider":"codex", "model":"other"}}
    ]})).unwrap()));
    assert_eq!(service.task("worker").await.unwrap().task, sent.task);
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Wait(WaitReason::Running)
    );

    crate::tests::git(&owned, &["reset", "--hard", new_head.as_str()]);
    published.store(true, Ordering::Relaxed);
    returns.store(true, Ordering::Relaxed);
    let file = ticket::path(service.storage.scratch(), &launch.instance);
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o400
    );
    assert_eq!(file.file_name().unwrap(), "ticket.json");
    let binding: ticket::ReportTicket =
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    let new_pr = PullRequest {
        url: task.pull_request().unwrap().url.clone(),
        head: new_head.clone(),
    };
    service
        .report(
            "worker",
            &launch.instance,
            &binding.credential,
            Report::Work(new_pr.into()),
        )
        .await
        .unwrap();
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Advance(Phase::Reviewing)
    );
    let review = service.task("worker").await.unwrap();
    assert_eq!(review.task.pull_request().unwrap().head, new_head);
    assert!(review.task.verdict().is_none());
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Wait(WaitReason::Starting)
    );
    crate::profiles::tests::publish_parent_shell(&service).await;
    assert_eq!(
        advance(&service).await.unwrap(),
        Action::Launch {
            via: Launch::Continue {
                thread: "thread:reviewer".into()
            },
            role: Role::Reviewer
        }
    );
    assert_eq!(accepted.lock().unwrap().len(), 1);
    assert_eq!(merge_requests.load(Ordering::Relaxed), 0);

    native_server.abort();
    forge_server.abort();
}

#[tokio::test]
async fn stopped_dispatch_waits_then_merges_the_approved_head() {
    let (_home, mut service) = registry_fixture(GitHub::new("unused-fixture").unwrap());
    let head = service.fixture().start.clone();
    let (task, _) = code_task_at_merge("worker", &head);
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &task,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    let merged = Arc::new(AtomicBool::new(false));
    let puts = Arc::new(AtomicUsize::new(0));
    let read_merged = Arc::clone(&merged);
    let write_merged = Arc::clone(&merged);
    let writes = Arc::clone(&puts);
    let mut pull = forge_pull(&head);
    pull["head"]["ref"] = json!("ns-worker");
    let checks = forge_checks(&head);
    let app = Router::new()
        .route(
            &format!("/repos/{REPOSITORY}/pulls/1"),
            get(move || async move {
                let mut pull = pull;
                if read_merged.load(Ordering::Relaxed) {
                    pull["merged"] = json!(true);
                    pull["state"] = json!("closed");
                    pull["merge_commit_sha"] = json!("f".repeat(40));
                }
                Json(pull)
            }),
        )
        .route("/graphql", post(move || async move { Json(checks) }))
        .route(
            &format!("/repos/{REPOSITORY}/pulls/1/merge"),
            put(move || async move {
                writes.fetch_add(1, Ordering::Relaxed);
                write_merged.store(true, Ordering::Relaxed);
                Json(json!({"sha": "f".repeat(40), "merged": true, "message": "merged"}))
            }),
        );
    let (forge, server) = serve_forge(app).await;
    service.forge = forge;
    service.state.lock().await.settings.dispatch = Some(nucleus_store::DispatchSettings {
        mode: DispatchMode::Stopped,
        ..Default::default()
    });
    let host = service.host.fixture_pass();
    let row = service.task("worker").await.unwrap();
    let result = Box::pin(service.advance(&row, &host)).await;
    assert!(matches!(
        result,
        Ok(Action::Wait(WaitReason::DispatchPaused))
    ));
    assert_eq!(puts.load(Ordering::Relaxed), 0);
    let (wait, detail) = crate::task_wait(&row, &result);
    assert_eq!(wait, Some(WaitReason::DispatchPaused));
    assert!(
        matches!(detail, Some(crate::WaitDetail::Observation(cause)) if cause.contains("Dispatch"))
    );
    assert_eq!(
        service.task("worker").await.unwrap().task.phase(),
        Phase::Merging
    );

    service
        .state
        .lock()
        .await
        .settings
        .dispatch
        .as_mut()
        .unwrap()
        .mode = DispatchMode::Running;
    let result = Box::pin(service.advance(&row, &host)).await.unwrap();
    assert_eq!(result, Action::Advance(Phase::Closing));
    assert_eq!(puts.load(Ordering::Relaxed), 1);
    server.abort();
}

#[tokio::test]
async fn merge_writes_wait_until_the_forge_confirms_the_next_fact() {
    for status in [StatusCode::CONFLICT, StatusCode::METHOD_NOT_ALLOWED] {
        let (_home, mut service) = registry_fixture(GitHub::new("unused-fixture").expect("client"));
        let head = service.fixture().start.clone();
        let new_head: Head = "b".repeat(40).parse().expect("changed head");
        let next = Arc::new(AtomicBool::new(false));
        let puts = Arc::new(AtomicUsize::new(0));
        let app = merge_fixture(&head, &new_head, status, &next, &puts);
        let (forge, server) = serve_forge(app).await;
        service.forge = forge;
        let (mut task, credential, mut observation) =
            reservation("reviewer", Entry::ReviewEntry, &head);
        let instance = task.run().expect("run").launch().instance.clone();
        task.record_report(
            &instance,
            credential.as_bytes(),
            Report::Review {
                head: head.clone(),
                decision: Review::Approve,
                summary: "Approved exact head".into(),
                finding_titles: Vec::new(),
                no_code_defect: false,
            },
        )
        .expect("report");
        observation.host = Observed::Known(Host::Current {
            instance,
            state: RunState::Ended,
        });
        assert_eq!(
            task.reconcile(&observation),
            Action::Advance(Phase::Merging)
        );
        service
            .state
            .lock()
            .await
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .expect("seed merge");
        let host = service.host.pass(service.storage.scratch().path());
        let row = service.task("reviewer").await.expect("old approval");
        let first = Box::pin(service.advance(&row, &host)).await;
        let row = service.task("reviewer").await.expect("waiting task");
        assert_eq!(row.task.phase(), Phase::Merging);
        assert!(row.task.question().is_none());
        let second = Box::pin(service.advance(&row, &host)).await;
        assert_eq!(puts.load(Ordering::Relaxed), 1);
        if status == StatusCode::CONFLICT {
            for result in [first, second] {
                assert!(matches!(result, Ok(Action::Wait(WaitReason::ForgeUnknown))));
            }
            assert!(row.task.verdict().is_none());
            assert_eq!(
                row.task.pull_request().expect("keep the bound PR").head,
                head
            );
            next.store(true, Ordering::Relaxed);
            assert_eq!(
                Box::pin(service.advance(&row, &host))
                    .await
                    .expect("fresh head"),
                Action::Advance(Phase::Reviewing)
            );
            let updated = service.task("reviewer").await.expect("new head bound");
            assert_eq!(updated.task.pull_request().expect("PR").head, new_head);
        } else {
            for result in [first, second] {
                assert!(matches!(
                    result,
                    Err(ServiceError::Forge(ForgeError::Deferred { .. }))
                ));
            }
            assert!(service.forge_until.load(Ordering::Relaxed) > now_ms());
        }
        server.abort();
    }
}

#[tokio::test]
async fn external_merge_at_the_refused_head_requires_verified_source_acceptance() {
    for merged_during_readback in [false, true] {
        let (_home, mut service) = registry_fixture(GitHub::new("unused-fixture").unwrap());
        let head = service.fixture().start.clone();
        let (task, _) = code_task_at_merge("worker", &head);
        service
            .state
            .lock()
            .await
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();

        let merged = Arc::new(AtomicBool::new(false));
        let published = Arc::new(AtomicBool::new(false));
        let puts = Arc::new(AtomicUsize::new(0));
        let (read_merge, write_merge) = (merged.clone(), merged.clone());
        let (read_base, writes) = (published.clone(), puts.clone());
        let checks = forge_checks(&head);
        let mut pull = forge_pull(&head);
        pull["head"]["ref"] = json!("ns-worker");
        let path = format!("/repos/{REPOSITORY}/pulls/1");
        let commit = "f".repeat(40);
        let tip = "b".repeat(40);
        let comparison = format!("/repos/{REPOSITORY}/compare/{commit}...{tip}");
        let app = Router::new()
            .route(&path, get(move || async move {
                let mut pull = pull;
                if read_merge.load(Ordering::Relaxed) {
                    pull["merged"] = json!(true);
                    pull["state"] = json!("closed");
                    pull["merge_commit_sha"] = json!(commit);
                }
                Json(pull)
            }))
            .route("/graphql", post(move || async move { Json(checks) }))
            .route(&format!("{path}/merge"), put(move || async move {
                writes.fetch_add(1, Ordering::Relaxed);
                write_merge.store(merged_during_readback, Ordering::Relaxed);
                StatusCode::CONFLICT
            }))
            .route(&format!("/repos/{REPOSITORY}/branches/main"), get(move || async move {
                Json(json!({"name":"main", "commit":{"sha":tip}}))
            }))
            .route(&comparison, get(move || async move {
                Json(json!({"status": if read_base.load(Ordering::Relaxed) { "ahead" } else { "diverged" }}))
            }));
        let (forge, server) = serve_forge(app).await;
        service.forge = forge;
        let host = service.host.fixture_pass();
        let approved = service.task("worker").await.unwrap();
        assert!(matches!(
            Box::pin(service.advance(&approved, &host)).await,
            Ok(Action::Wait(WaitReason::ForgeUnknown))
                | Err(ServiceError::Forge(ForgeError::UnpublishedMerge))
        ));
        let refused = service.task("worker").await.unwrap();
        assert!(refused.task.verdict().is_none());
        assert!(refused.task.question().is_none());

        merged.store(true, Ordering::Relaxed);
        assert!(matches!(
            Box::pin(service.advance(&refused, &host)).await,
            Err(ServiceError::Forge(ForgeError::UnpublishedMerge))
        ));
        assert!(
            service
                .task("worker")
                .await
                .unwrap()
                .task
                .question()
                .is_none()
        );
        published.store(true, Ordering::Relaxed);
        let question = Action::Ask(nucleus_core::Question::Accept { head });
        assert_eq!(
            Box::pin(service.advance(&refused, &host)).await.unwrap(),
            question
        );
        let asked = service.task("worker").await.unwrap();
        assert!(asked.task.verdict().is_none());
        assert!(asked.task.question().is_some());
        assert_eq!(puts.load(Ordering::Relaxed), 1);
        server.abort();
    }
}

#[derive(Clone, Copy, Debug)]
enum MissingCheckoutVariant {
    Cancelled,
    ExternallyMergedReviewing,
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "table-driven real stored task/run custody check across cancelled and externally merged phases"
)]
async fn absent_checkout_and_scratch_settle_when_quiet_and_wait_while_a_deleted_cwd_process_lives()
{
    for variant in [
        MissingCheckoutVariant::Cancelled,
        MissingCheckoutVariant::ExternallyMergedReviewing,
    ] {
        let (_home, mut service) = registry_fixture(GitHub::new("unused-fixture").unwrap());
        let id = match variant {
            MissingCheckoutVariant::Cancelled => "cancelled-absent",
            MissingCheckoutVariant::ExternallyMergedReviewing => "merged-absent",
        };
        let head = service.fixture().start.clone();
        let (mut task, credential, mut observation) = reservation(id, Entry::Brief, &head);
        let run = task.run().unwrap().launch().clone();
        let operator = Authority::Operator {
            actor: "fixture".into(),
        };

        let binding = {
            let worktrees = service.worktrees();
            let checkout = worktrees
                .checkout(&service.fixture().checkout, REPOSITORY, id)
                .unwrap();
            checkout.allocate(&head).unwrap();
            service.binding(&checkout).unwrap()
        };
        let worktree_path = PathBuf::from(&binding.worktree_path);
        let parent = nucleus_hosts::parent_thread(&worktree_path);

        match variant {
            MissingCheckoutVariant::Cancelled => {
                // Real cancelled task with a sent, revoked run and no report.
                let mut cancelled = Task::new(
                    task.identity().clone(),
                    task.brief().text.clone(),
                    task.pull_request().cloned(),
                );
                assert_eq!(
                    cancelled.reconcile(&observation),
                    Action::Advance(Phase::Working)
                );
                let instance = cancelled.next_launch_instance().unwrap();
                let scratch = service
                    .storage
                    .scratch()
                    .path()
                    .join("r")
                    .join(format!("absent-{id}"));
                let launch = RunRequest {
                    binding: binding.clone(),
                    dispatch: Dispatch::Create {
                        title: "Absent checkout".into(),
                        profile: nucleus_hosts::RoleProfile {
                            instance_id: "fixture-provider".into(),
                            model: "fixture-model".into(),
                            options: vec![],
                            runtime_mode: "full-access".into(),
                        },
                    },
                    parent: None,
                    text: "Implement the brief".into(),
                }
                .inputs(&instance, run.thread.clone(), 2)
                .unwrap();
                let launch = nucleus_core::LaunchInputs {
                    scratch: Some(scratch.clone()),
                    ..launch
                };
                cancelled
                    .reserve_grouped_launch(
                        &observation,
                        launch,
                        &[5; 32],
                        None,
                        "fixture-group".into(),
                    )
                    .unwrap();
                cancelled.record_send(&instance, 3).unwrap();
                cancelled
                    .command(Command::Cancel, &operator, &observation)
                    .unwrap();
                assert_eq!(cancelled.phase(), Phase::Cancelled);
                assert!(
                    cancelled
                        .run()
                        .is_some_and(|r| r.revoked() && r.report().is_none())
                );
                assert!(!scratch.exists());
                task = cancelled;
            }
            MissingCheckoutVariant::ExternallyMergedReviewing => {
                let pr = PullRequest {
                    url: format!("https://github.com/{REPOSITORY}/pull/1"),
                    head: head.clone(),
                };
                task.record_report(
                    &run.instance,
                    credential.as_bytes(),
                    Report::Work(pr.clone().into()),
                )
                .unwrap();
                observation.host = Observed::Known(current(&task, RunState::Ended).unwrap());
                observation.forge = Observed::Known(Forge::Open {
                    pr,
                    checks: CheckState::Ready,
                });
                assert_eq!(
                    task.reconcile(&observation),
                    Action::Advance(Phase::Reviewing)
                );
                task.command(Command::Move(Phase::Working), &operator, &observation)
                    .unwrap();
                observation.host = Observed::Known(Host::Retained {
                    thread: run.thread.clone(),
                    state: nucleus_core::RetainedThread::Queueable,
                });
                let instance = task.next_launch_instance().unwrap();
                let scratch = service
                    .storage
                    .scratch()
                    .path()
                    .join("r")
                    .join(format!("absent-{id}"));
                let launch = RunRequest {
                    binding: binding.clone(),
                    dispatch: Dispatch::Continue {
                        profile: nucleus_hosts::RoleProfile {
                            instance_id: "fixture-provider".into(),
                            model: "fixture-model".into(),
                            options: vec![],
                            runtime_mode: "full-access".into(),
                        },
                    },
                    parent: Some(parent.clone()),
                    text: "Revise the PR".into(),
                }
                .inputs(&instance, run.thread, 2)
                .unwrap();
                let launch = nucleus_core::LaunchInputs {
                    scratch: Some(scratch.clone()),
                    ..launch
                };
                task.reserve_grouped_launch(
                    &observation,
                    launch,
                    &[5; 32],
                    None,
                    "fixture-group".into(),
                )
                .unwrap();
                task.record_send(&instance, 3).unwrap();
                task.command(Command::Move(Phase::Reviewing), &operator, &observation)
                    .unwrap();
                assert_eq!(task.phase(), Phase::Reviewing);
                assert!(task.run().is_some_and(nucleus_core::Run::revoked));
                assert!(!scratch.exists());
            }
        }

        // Spawn a live process inside the worktree, then remove the worktree
        // so its cwd points at the deleted checkout path.
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .current_dir(&worktree_path)
            .kill_on_drop(true)
            .spawn()
            .expect("spawn live process in checkout");
        crate::tests::git(
            &service.fixture().checkout,
            &["worktree", "remove", "--force", &binding.worktree_path],
        );
        assert!(!worktree_path.exists());

        service
            .state
            .lock()
            .await
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();

        let mut pull = forge_pull(&head);
        pull["head"]["ref"] = json!(format!("ns-{id}"));
        pull["merged"] = json!(true);
        pull["state"] = json!("closed");
        pull["merge_commit_sha"] = json!(head);
        let (forge, forge_server) = serve_forge(
            Router::new()
                .route(
                    &format!("/repos/{REPOSITORY}/pulls/1"),
                    get(move || async move { Json(pull) }),
                )
                .route(
                    &format!("/repos/{REPOSITORY}/branches/main"),
                    get({
                        let head = head.clone();
                        move || async move { Json(json!({"name":"main", "commit":{"sha":head}})) }
                    }),
                ),
        )
        .await;
        service.forge = forge;

        let (host, native_server) = native_fixture(move |request| {
            if request["tag"] == "orchestration.getArchivedShellSnapshot" {
                return crate::tests::archive_snapshot_reply(request, 1, &[]);
            }
            assert_eq!(request["tag"], "orchestration.subscribeThread");
            let thread = &request["payload"]["threadId"];
            json!({"_tag":"Exit","requestId":request["id"],"exit":{"_tag":"Failure","cause":[
                {"_tag":"Fail","error":{"_tag":"OrchestrationV2GetThreadProjectionError",
                    "threadId":thread,"cause":{
                        "name":"ProjectionStoreThreadNotFoundError",
                        "threadId":thread
                    }}}
            ]}})
        })
        .await;
        host.fixture_held_shell(&json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":1,
            "projects":[{"id":binding.project_id,"workspaceRoot":service.fixture().checkout}],
            "threads":[]
        }}));
        service.host = host.with_native_fixture_processes();

        // While the live process holds the deleted path, the real census keeps waiting.
        service.state.lock().await.schedule.wake(
            id,
            tokio::time::Instant::now(),
            crate::schedule::Priority::Closeout,
        );
        let busy = service.pass().await.unwrap();
        assert!(
            busy.iter()
                .any(|o| o.task == id && matches!(o.result, Ok(Action::Wait(WaitReason::Stopping)))),
            "{variant:?}: expected stopping wait while live process holds deleted cwd, got {:?}",
            busy.iter()
                .map(|o| (o.task.as_str(), &o.result))
                .collect::<Vec<_>>()
        );
        assert!(service.task(id).await.unwrap().task.run().is_some());

        // Once the process exits, the absent checkout and scratch settle custody.
        child.kill().await.expect("stop fixture child");
        let _ = child.wait().await;
        service.state.lock().await.schedule.wake(
            id,
            tokio::time::Instant::now(),
            crate::schedule::Priority::Closeout,
        );
        let settled_pass = service.pass().await.unwrap();
        let settled = service.task(id).await.unwrap();
        assert!(
            settled.task.run().is_none(),
            "{variant:?}: expected revoked run to be released, pass={:?}",
            settled_pass
                .iter()
                .map(|o| (o.task.as_str(), &o.result))
                .collect::<Vec<_>>()
        );

        match variant {
            MissingCheckoutVariant::Cancelled => {
                // Follow-up archive pass clears any remaining terminal wait and settles.
                service.state.lock().await.schedule.wake(
                    id,
                    tokio::time::Instant::now(),
                    crate::schedule::Priority::Closeout,
                );
                let archived = service.pass().await.unwrap();
                assert!(
                    archived
                        .iter()
                        .any(|o| o.task == id && matches!(o.result, Ok(Action::Nothing))),
                    "{variant:?}: expected clean settlement, got {:?}",
                    archived
                        .iter()
                        .map(|o| (o.task.as_str(), &o.result))
                        .collect::<Vec<_>>()
                );
                let state = service.state.lock().await;
                let final_row = service.lookup(&state, id).unwrap();
                assert!(!state.waits.contains_key(id));
                assert!(!state.store.terminal_archive_pending(&final_row).unwrap());
            }
            MissingCheckoutVariant::ExternallyMergedReviewing => {
                assert!(
                    settled_pass.iter().any(|o| o.task == id
                        && matches!(o.result, Ok(Action::Advance(Phase::Reviewing)))),
                    "{variant:?}: expected reviewing advance, got {:?}",
                    settled_pass
                        .iter()
                        .map(|o| (o.task.as_str(), &o.result))
                        .collect::<Vec<_>>()
                );
                service.state.lock().await.schedule.wake(
                    id,
                    tokio::time::Instant::now(),
                    crate::schedule::Priority::Decision,
                );
                let asked = service.pass().await.unwrap();
                assert!(
                    asked.iter().any(|o| o.task == id
                        && matches!(o.result, Ok(Action::Ask(Question::Accept { .. })))),
                    "{variant:?}: expected acceptance question, got {:?}",
                    asked
                        .iter()
                        .map(|o| (o.task.as_str(), &o.result))
                        .collect::<Vec<_>>()
                );
                assert!(matches!(
                    service.task(id).await.unwrap().task.question(),
                    Some(Question::Accept { .. })
                ));
            }
        }

        native_server.abort();
        forge_server.abort();
    }
}

#[test]
fn repeated_unchanged_census_outcome_produces_one_log_line() {
    use nucleus_hosts::ProcessEvidenceFailure;

    let mut log = crate::PassErrorLog::default();
    let scope_pass = || {
        Ok(vec![crate::PassOutcome {
            task: "t-census".into(),
            result: Err(ServiceError::Host(HostError::ProcessCoverage(
                ProcessEvidenceFailure::Scope,
            ))),
        }])
    };
    let cwd_pass = Ok(vec![crate::PassOutcome {
        task: "t-census".into(),
        result: Err(ServiceError::Host(HostError::ProcessCoverage(
            ProcessEvidenceFailure::Cwd { pid: 42 },
        ))),
    }]);
    let ok_pass = Ok(vec![crate::PassOutcome {
        task: "t-census".into(),
        result: Ok(Action::Wait(WaitReason::Stopping)),
    }]);

    let first = log.record(&scope_pass());
    assert_eq!(first.len(), 1);
    assert!(first[0].contains("t-census:"));
    assert!(first[0].contains("could not confirm workspace custody"));

    // Repeating the unchanged census failure emits no additional lines.
    assert!(log.record(&scope_pass()).is_empty());
    assert!(log.record(&scope_pass()).is_empty());

    // A state change (different census failure) logs once, then suppresses repeats.
    let changed = log.record(&cwd_pass);
    assert_eq!(changed.len(), 1);
    assert!(changed[0].contains("PID 42"));
    assert!(log.record(&cwd_pass).is_empty());

    // Clearing via a non-error outcome resets the task so a later recurrence logs once.
    assert!(log.record(&ok_pass).is_empty());
    assert_eq!(log.record(&scope_pass()).len(), 1);
    assert!(log.record(&scope_pass()).is_empty());
}

#[tokio::test]
async fn a_forge_outage_defers_other_tasks_without_sending_a_request() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&requests);
    let (forge, server) = serve_forge(Router::new().route(
        &format!("/repos/{}/pulls/1", crate::tests::REPOSITORY),
        get(move || async move {
            count.fetch_add(1, Ordering::Relaxed);
            StatusCode::SERVICE_UNAVAILABLE
        }),
    ))
    .await;
    let (_home, service) = fixture(forge);
    for id in ["first", "second"] {
        let (reserved, _, _) = reservation(id, Entry::ReviewEntry, &service.fixture().start);
        let task = Task::new(
            reserved.identity().clone(),
            reserved.brief().text.clone(),
            reserved.pull_request().cloned(),
        )
        .with_author_declaration(crate::tests::author_declaration())
        .expect("attested review entry");
        service
            .state
            .lock()
            .await
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .expect("seed");
    }
    let started = tokio::time::Instant::now();
    let outcomes = service.pass().await.expect("process both due tasks");
    assert!(matches!(
        outcomes.as_slice(),
        [
            crate::PassOutcome { task: first, result: Err(ServiceError::Forge(ForgeError::Status(StatusCode::SERVICE_UNAVAILABLE))) },
            crate::PassOutcome { task: second, result: Err(ServiceError::Forge(ForgeError::Deferred { .. })) }
        ] if first == "first" && second == "second"
    ));
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    assert_eq!(service.forge_retry_secs.load(Ordering::Relaxed), 30);
    let state = service.state.lock().await;
    for id in ["first", "second"] {
        assert_eq!(state.wait_reason(id), Some(WaitReason::ForgeUnknown));
        assert!(
            state
                .schedule
                .due(id)
                .is_some_and(|due| { due >= started + Duration::from_secs(30) })
        );
        assert_eq!(
            state
                .store
                .row(id)
                .expect("read unchanged row")
                .expect("task")
                .version,
            1
        );
    }
    server.abort();
}

#[tokio::test]
async fn prepared_and_revoked_reviews_recheck_the_actual_forge_and_checkout() {
    for (revoked, changed_head, dirty, allowed) in [
        (false, false, true, false),
        (true, false, true, false),
        (true, false, false, true),
        (true, true, true, true),
    ] {
        let (_home, mut service) = registry_fixture(GitHub::new("unused-fixture").expect("client"));
        let head = service.fixture().start.clone();
        let latest = if changed_head {
            "b".repeat(40).parse().expect("new head")
        } else {
            head.clone()
        };
        let (forge, reads, server) = forge_fixture(&latest).await;
        service.forge = forge;
        let worktrees = service.worktrees();
        let checkout = worktrees
            .checkout(
                &service.fixture().checkout,
                &service.fixture().repository,
                "reviewer",
            )
            .expect("checkout");
        assert_eq!(
            checkout.allocate(&head).expect("allocate"),
            Workspace::Clean(head.clone())
        );
        let (mut task, _, mut cached) = reservation("reviewer", Entry::ReviewEntry, &head);
        let instance = task.run().expect("run").launch().instance.clone();
        if revoked {
            task.record_send(&instance, 1).expect("prior delivery");
            task.revoke_run();
        } else {
            cached.host = Observed::Known(Host::Current {
                instance,
                state: RunState::ReadyToSend,
            });
        }
        if dirty {
            std::fs::write(checkout.path().join("local-edit.txt"), "local changes")
                .expect("edit after observation");
        }
        let host = Due(std::sync::atomic::AtomicUsize::new(0), None);
        service
            .state
            .lock()
            .await
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .expect("fixture row");
        let row = service
            .task(&task.identity().id)
            .await
            .expect("fixture version");
        let result = if revoked {
            Box::pin(service.stop_run(&row, &checkout, cached, &host)).await
        } else {
            service.send_prepared(&row, &checkout, cached, &host).await
        };
        assert_eq!(reads.load(Ordering::Relaxed), 1, "fresh forge read");
        assert_eq!(host.0.load(Ordering::Relaxed), usize::from(allowed));
        if allowed {
            assert!(matches!(
                result,
                Err(ServiceError::Host(nucleus_hosts::HostError::Uncertain))
            ));
        } else if revoked {
            assert_eq!(
                result.expect("dirty current head waits"),
                Action::Wait(WaitReason::Stopping)
            );
        } else {
            assert_eq!(
                result.expect("discard unsent review"),
                Action::Advance(Phase::Reviewing)
            );
            let row = service.task("reviewer").await.expect("cleared reservation");
            assert!(row.task.run().is_none());
            assert_eq!(row.task.attempts(), 0);
        }
        server.abort();
    }
}

#[tokio::test]
async fn merge_gate_uses_only_github_required_checks() {
    let (_home, mut service) = registry_fixture(GitHub::new("unused-fixture").unwrap());
    let project = service.fixture().clone();
    let head = project.start.clone();

    let (task, _) = code_task_at_merge("worker", &head);
    {
        let worktrees = service.worktrees();
        worktrees
            .checkout(&project.checkout, REPOSITORY, "worker")
            .unwrap()
            .allocate(&head)
            .unwrap();
    }
    let mut pull = forge_pull(&head);
    pull["head"]["ref"] = json!("ns-worker");

    let check = |name, conclusion: Option<&str>, required| json!({"__typename":"CheckRun","name":name,"conclusion":conclusion,"isRequired":required});
    let rollup = |state, has_next, nodes| json!({"state":state,"contexts":{"pageInfo":{"hasNextPage":has_next,"endCursor":null},"nodes":nodes}});
    let ci_fail = check("CI", Some("FAILURE"), true);
    let ci_ok = check("CI", Some("SUCCESS"), true);
    let opt_fail = check("optional-lint", Some("FAILURE"), false);
    let web_fail = check("web", Some("FAILURE"), false);
    let web_pending = check("web", None, false);
    let web_ok = check("web", Some("SUCCESS"), false);
    let lint_ok = check("lint", Some("SUCCESS"), false);
    let docs_skip = check("docs", Some("SKIPPED"), false);
    let info_neutral = check("info", Some("NEUTRAL"), false);
    let cases = [
        (
            "BLOCKED",
            rollup("FAILURE", false, json!([ci_fail])),
            CheckState::FailedRequired(vec!["CI".into()]),
        ),
        (
            "UNSTABLE",
            rollup("FAILURE", false, json!([ci_ok, opt_fail])),
            CheckState::Ready,
        ),
        (
            "CLEAN",
            rollup("SUCCESS", true, json!([])),
            CheckState::Unknown,
        ),
        (
            "UNSTABLE",
            rollup("FAILURE", false, json!([web_fail.clone(), lint_ok.clone()])),
            CheckState::FailedRequired(vec!["web".into()]),
        ),
        (
            "CLEAN",
            rollup("PENDING", false, json!([web_pending, lint_ok])),
            CheckState::Pending,
        ),
        (
            "CLEAN",
            rollup("SUCCESS", false, json!([web_ok, docs_skip, info_neutral])),
            CheckState::Ready,
        ),
        ("CLEAN", serde_json::Value::Null, CheckState::Ready),
        (
            "CLEAN",
            rollup("SUCCESS", false, json!([])),
            CheckState::Ready,
        ),
        (
            "UNSTABLE",
            rollup("FAILURE", true, json!([web_fail])),
            CheckState::Unknown,
        ),
    ];
    for (merge_state, rollup, expected) in cases {
        let mut reply = forge_checks(&head);
        let pr = &mut reply["data"]["repository"]["pullRequest"];
        pr["mergeStateStatus"] = json!(merge_state);
        pr["statusCheckRollup"] = rollup;
        let pr_wire = pull.clone();
        let (forge, server) = serve_forge(
            Router::new()
                .route(
                    &format!("/repos/{REPOSITORY}/pulls/1"),
                    get(move || async move { Json(pr_wire) }),
                )
                .route("/graphql", post(move || async move { Json(reply) })),
        )
        .await;
        service.forge = forge;
        let (observed, ..) = {
            let worktrees = service.worktrees();
            let checkout = worktrees
                .checkout(&project.checkout, REPOSITORY, "worker")
                .unwrap();
            service.read_forge(&task, &checkout).await.unwrap()
        };
        assert!(
            matches!(observed, Forge::Open { checks, .. } if checks == expected),
            "expected {expected:?} for {merge_state}"
        );
        server.abort();
    }
}

#[tokio::test]
async fn fallback_merge_gate_waits_pending_and_returns_failing_to_worker() {
    let (_home, mut service) = registry_fixture(GitHub::new("unused-fixture").unwrap());
    let project = service.fixture().clone();
    let head = project.start.clone();
    let (task, _) = code_task_at_merge("worker", &head);
    service
        .worktrees()
        .checkout(&project.checkout, REPOSITORY, "worker")
        .unwrap()
        .allocate(&head)
        .unwrap();
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &task,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();

    let mut pull = forge_pull(&head);
    pull["head"]["ref"] = json!("ns-worker");
    let check = |name, conclusion: Option<&str>| json!({"__typename":"CheckRun","name":name,"conclusion":conclusion,"isRequired":false});
    let cases = [
        (
            "CLEAN",
            "PENDING",
            json!([check("web", None)]),
            Action::Wait(WaitReason::ChecksPending),
        ),
        (
            "UNSTABLE",
            "FAILURE",
            json!([
                check("web", Some("FAILURE")),
                check("lint", Some("SUCCESS"))
            ]),
            Action::Advance(Phase::Working),
        ),
    ];
    for (merge_state, rollup_state, nodes, expected) in cases {
        if expected == Action::Advance(Phase::Working) {
            seed_unanswered_merge(&service, &task, "e".repeat(40).parse().unwrap(), 1).await;
        }
        let puts = Arc::new(AtomicUsize::new(0));
        let mut reply = forge_checks(&head);
        let pr = &mut reply["data"]["repository"]["pullRequest"];
        pr["mergeStateStatus"] = json!(merge_state);
        pr["statusCheckRollup"] = json!({
            "state": rollup_state,
            "contexts": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": nodes},
        });
        let pull_wire = pull.clone();
        let merge_puts = Arc::clone(&puts);
        let (forge, server) = serve_forge(
            Router::new()
                .route(
                    &format!("/repos/{REPOSITORY}/pulls/1"),
                    get(move || async move { Json(pull_wire) }),
                )
                .route("/graphql", post(move || async move { Json(reply) }))
                .route(
                    &format!("/repos/{REPOSITORY}/pulls/1/merge"),
                    put(move || async move {
                        merge_puts.fetch_add(1, Ordering::Relaxed);
                        StatusCode::FORBIDDEN
                    }),
                ),
        )
        .await;
        service.forge = forge;
        let row = service.task("worker").await.unwrap();
        assert_eq!(
            service
                .advance(&row, &service.host.fixture_pass())
                .await
                .unwrap(),
            expected
        );
        assert_eq!(puts.load(Ordering::Relaxed), 0);
        server.abort();
    }
    let returned = service.task("worker").await.unwrap();
    assert_eq!(returned.task.phase(), Phase::Working);
    let instruction = returned
        .task
        .work_instruction()
        .expect("worker continuation for failed check");
    assert!(
        instruction.contains("web"),
        "expected failing check name in continuation: {instruction}"
    );
}

async fn seed_unanswered_merge(service: &Service, task: &Task, base: Head, attempts: u64) {
    let pr = task.pull_request().unwrap();
    let binding = nucleus_store::MergeBinding {
        pull_url: pr.url.clone(),
        head: pr.head.clone(),
        base,
    };
    let mut state = service.state.lock().await;
    for attempt in 0..attempts {
        assert!(matches!(
            state
                .store
                .claim_merge_attempt(&task.identity().id, binding.clone(), attempt * 60_000)
                .unwrap(),
            nucleus_store::MergeClaim::Claimed(_)
        ));
    }
}

#[tokio::test]
async fn pre_send_unavailable_restores_reserved_run_and_records_host_send_not_sent() {
    let (_home, mut service) = crate::tests::fixture(GitHub::new("unused-test-forge").unwrap());
    let (row, thread) = {
        let worktrees = service.worktrees();
        let checkout = worktrees
            .checkout(&service.fixture().checkout, REPOSITORY, "role-not-sent")
            .unwrap();
        seed_reserved_role_launch(&service, "role-not-sent", &checkout).await
    };
    let reject_tickets = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (host, server) = crate::tests::native_fixture_with_ticket_gate(
        Arc::clone(&reject_tickets),
        move |req| {
            assert_eq!(req["tag"], "orchestration.subscribeThread");
            json!({
                "_tag": "Exit",
                "requestId": req["id"],
                "exit": {
                    "_tag": "Failure",
                    "cause": [{"_tag": "Fail", "error": {
                        "_tag": "OrchestrationV2GetThreadProjectionError",
                        "threadId": thread,
                        "cause": {
                            "name": "ProjectionStoreThreadNotFoundError",
                            "message": format!("No orchestration projection exists for thread {thread}.")
                        }
                    }}]
                }
            })
        },
    )
    .await;
    host.fixture_held_shell(&json!({
        "kind":"snapshot","snapshot":{
            "snapshotSequence":1,
            "projects":[{"id":"local-fixture","workspaceRoot":service.fixture().checkout}],
            "threads":[]
        }
    }));
    service.host = host;
    let worktrees = service.worktrees();
    let checkout = worktrees
        .checkout(&service.fixture().checkout, REPOSITORY, "role-not-sent")
        .unwrap();
    let host = DisconnectingPass {
        host: &service.host,
        pass: service.host.fixture_pass(),
        reject_tickets,
    };
    let err = service.send(&row, &checkout, &host).await.err().unwrap();
    assert!(matches!(err, ServiceError::Host(HostError::Unavailable)));
    let restored = service.task("role-not-sent").await.unwrap();
    assert_eq!(restored.task.run().unwrap().last_send_at_ms(), None);
    let history = service.history("role-not-sent", None, 20).await.unwrap();
    assert!(
        history
            .iter()
            .any(|entry| entry.content.kind == "host_send_not_sent")
    );
    server.abort();
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "covers opted-in behind, opted-in up-to-date, not-opted-in, and projects domain round-trip"
)]
async fn up_to_date_base_merge_gate_checks_compare_and_passes_pre_merge_check() {
    let (_home, mut service) = registry_fixture(GitHub::new("unused-fixture").unwrap());
    let project = service.fixture().clone();
    let head = project.start.clone();
    let merge_commit: Head = "f".repeat(40).parse().unwrap();
    let base_sha: Head = "d".repeat(40).parse().unwrap();

    // Round-trip the setting through the projects domain and check validation.
    let current = service.settings.read::<nucleus_store::Projects>().unwrap();
    assert!(
        service
            .settings
            .edit(
                &current.revision,
                |projects: &mut nucleus_store::Projects| {
                    let entry = projects.projects.values_mut().next().unwrap();
                    entry.pre_merge_check = Some("effigy a\neffigy b".into());
                    Ok(())
                }
            )
            .is_err(),
        "multiline pre-merge check must be rejected"
    );
    let (saved, _) = service
        .settings
        .edit(
            &current.revision,
            |projects: &mut nucleus_store::Projects| {
                let entry = projects.projects.values_mut().next().unwrap();
                entry.require_up_to_date_base = true;
                entry.pre_merge_check = Some("effigy farmyard/host:check".into());
                Ok(())
            },
        )
        .unwrap();
    let reread = service.settings.read::<nucleus_store::Projects>().unwrap();
    let saved_project = reread.value.projects.values().next().unwrap();
    assert!(saved_project.require_up_to_date_base);
    assert_eq!(
        saved_project.pre_merge_check.as_deref(),
        Some("effigy farmyard/host:check")
    );
    service.state.lock().await.settings.projects = Some(saved.value);

    let seed_merge_task = |service: &Service, id: &str| {
        let (task, _) = code_task_at_merge(id, &head);
        service
            .worktrees()
            .checkout(&project.checkout, REPOSITORY, id)
            .unwrap()
            .allocate(&head)
            .unwrap();
        task
    };

    let mut checks = forge_checks(&head);
    checks["data"]["repository"]["pullRequest"]["baseRefOid"] = json!(base_sha);

    // 1. Opted-in project with head behind or diverged from base returns to worker
    //    with the named pre-merge check and skips the merge write.
    for (id, status, attempts) in [
        ("behind-opted-in", "behind", 1),
        ("diverged-opted-in", "diverged", 2),
    ] {
        let task = seed_merge_task(&service, id);
        service
            .state
            .lock()
            .await
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        seed_unanswered_merge(&service, &task, head.clone(), attempts).await;
        let mut pull = forge_pull(&head);
        pull["head"]["ref"] = json!(format!("ns-{id}"));
        pull["base"]["sha"] = json!(base_sha);
        let compares = Arc::new(AtomicUsize::new(0));
        let puts = Arc::new(AtomicUsize::new(0));
        let (c_count, p_count) = (Arc::clone(&compares), Arc::clone(&puts));
        let checks_wire = checks.clone();
        let (forge, server) = serve_forge(
            Router::new()
                .route(
                    &format!("/repos/{REPOSITORY}/pulls/1"),
                    get(move || async move { Json(pull) }),
                )
                .route("/graphql", post(move || async move { Json(checks_wire) }))
                .route(
                    &format!("/repos/{REPOSITORY}/compare/{base_sha}...{head}"),
                    get(move || async move {
                        c_count.fetch_add(1, Ordering::Relaxed);
                        Json(json!({"status": status}))
                    }),
                )
                .route(
                    &format!("/repos/{REPOSITORY}/pulls/1/merge"),
                    put(move || async move {
                        p_count.fetch_add(1, Ordering::Relaxed);
                        StatusCode::FORBIDDEN
                    }),
                ),
        )
        .await;
        service.forge = forge;
        let row = service.task(id).await.unwrap();
        assert_eq!(
            service
                .advance(&row, &service.host.fixture_pass())
                .await
                .unwrap(),
            Action::Advance(Phase::Working),
            "expected worker return for compare status {status}"
        );
        assert_eq!(compares.load(Ordering::Relaxed), 1);
        assert_eq!(puts.load(Ordering::Relaxed), 0);
        let returned = service.task(id).await.unwrap();
        assert_eq!(returned.task.phase(), Phase::Working);
        let instruction = returned
            .task
            .work_instruction()
            .expect("base-moved worker instruction");
        assert!(
            instruction.contains("The base moved")
                && instruction.contains("effigy farmyard/host:check")
                && instruction.contains("report its result"),
            "unexpected base-moved instruction for {status}: {instruction}"
        );
        server.abort();
    }

    // 1b. Unavailable or malformed compare never permits a merge PUT and is never
    //     mistaken for base-moved evidence: the task stays in Merging and returns an error.
    let error_task = seed_merge_task(&service, "compare-error-opted-in");
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &error_task,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    for (http_status, body) in [
        (StatusCode::OK, json!({"status": "unexpected"})),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"message": "unavailable"}),
        ),
    ] {
        service.forge_until.store(0, Ordering::Relaxed);
        let mut pull = forge_pull(&head);
        pull["head"]["ref"] = json!("ns-compare-error-opted-in");
        pull["base"]["sha"] = json!(base_sha);
        let compares = Arc::new(AtomicUsize::new(0));
        let puts = Arc::new(AtomicUsize::new(0));
        let (c_count, p_count) = (Arc::clone(&compares), Arc::clone(&puts));
        let checks_wire = checks.clone();
        let (forge, server) = serve_forge(
            Router::new()
                .route(
                    &format!("/repos/{REPOSITORY}/pulls/1"),
                    get(move || async move { Json(pull) }),
                )
                .route("/graphql", post(move || async move { Json(checks_wire) }))
                .route(
                    &format!("/repos/{REPOSITORY}/compare/{base_sha}...{head}"),
                    get(move || async move {
                        c_count.fetch_add(1, Ordering::Relaxed);
                        (http_status, Json(body))
                    }),
                )
                .route(
                    &format!("/repos/{REPOSITORY}/pulls/1/merge"),
                    put(move || async move {
                        p_count.fetch_add(1, Ordering::Relaxed);
                        StatusCode::FORBIDDEN
                    }),
                ),
        )
        .await;
        service.forge = forge;
        let row = service.task("compare-error-opted-in").await.unwrap();
        let outcome = service.advance(&row, &service.host.fixture_pass()).await;
        assert!(
            matches!(outcome, Err(ServiceError::Forge(_))),
            "expected forge error for compare reply {http_status}, got {outcome:?}"
        );
        assert_eq!(compares.load(Ordering::Relaxed), 1);
        assert_eq!(puts.load(Ordering::Relaxed), 0);
        let preserved = service.task("compare-error-opted-in").await.unwrap();
        assert_eq!(preserved.task.phase(), Phase::Merging);
        assert!(preserved.task.work_instruction().is_none());
        assert_eq!(preserved.task.verdict(), row.task.verdict());
        server.abort();
    }
    service.forge_until.store(0, Ordering::Relaxed);

    // 2. Same opted-in project with head containing base merges.
    let up_to_date_task = seed_merge_task(&service, "ahead-opted-in");
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &up_to_date_task,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    let merged = Arc::new(AtomicBool::new(false));
    let compares = Arc::new(AtomicUsize::new(0));
    let puts = Arc::new(AtomicUsize::new(0));
    let mut open_pull = forge_pull(&head);
    open_pull["head"]["ref"] = json!("ns-ahead-opted-in");
    open_pull["base"]["sha"] = json!(base_sha);
    let mut merged_pull = open_pull.clone();
    merged_pull["state"] = json!("closed");
    merged_pull["merged"] = json!(true);
    merged_pull["merge_commit_sha"] = json!(merge_commit);
    let (m_read, m_write, c_count, p_count) = (
        Arc::clone(&merged),
        Arc::clone(&merged),
        Arc::clone(&compares),
        Arc::clone(&puts),
    );
    let checks_wire = checks.clone();
    let commit_wire = merge_commit.clone();
    let (forge, server) = serve_forge(
        Router::new()
            .route(
                &format!("/repos/{REPOSITORY}/pulls/1"),
                get(move || async move {
                    Json(if m_read.load(Ordering::Relaxed) {
                        merged_pull
                    } else {
                        open_pull
                    })
                }),
            )
            .route("/graphql", post(move || async move { Json(checks_wire) }))
            .route(
                &format!("/repos/{REPOSITORY}/compare/{base_sha}...{head}"),
                get(move || async move {
                    c_count.fetch_add(1, Ordering::Relaxed);
                    Json(json!({"status": "ahead"}))
                }),
            )
            .route(
                &format!("/repos/{REPOSITORY}/pulls/1/merge"),
                put(move || async move {
                    p_count.fetch_add(1, Ordering::Relaxed);
                    m_write.store(true, Ordering::Relaxed);
                    Json(json!({"merged": true, "sha": commit_wire}))
                }),
            ),
    )
    .await;
    service.forge = forge;
    let row = service.task("ahead-opted-in").await.unwrap();
    assert_eq!(
        service
            .advance(&row, &service.host.fixture_pass())
            .await
            .unwrap(),
        Action::Advance(Phase::Closing)
    );
    assert_eq!(compares.load(Ordering::Relaxed), 1);
    assert_eq!(puts.load(Ordering::Relaxed), 1);
    server.abort();

    // 3. Project that has not opted in merges a behind head without calling compare.
    let current = service.settings.read::<nucleus_store::Projects>().unwrap();
    let (saved, _) = service
        .settings
        .edit(
            &current.revision,
            |projects: &mut nucleus_store::Projects| {
                projects
                    .projects
                    .values_mut()
                    .next()
                    .unwrap()
                    .require_up_to_date_base = false;
                Ok(())
            },
        )
        .unwrap();
    service.state.lock().await.settings.projects = Some(saved.value);

    let default_task = seed_merge_task(&service, "behind-default");
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &default_task,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    let merged = Arc::new(AtomicBool::new(false));
    let compares = Arc::new(AtomicUsize::new(0));
    let puts = Arc::new(AtomicUsize::new(0));
    let mut open_pull = forge_pull(&head);
    open_pull["head"]["ref"] = json!("ns-behind-default");
    open_pull["base"]["sha"] = json!(base_sha);
    let mut merged_pull = open_pull.clone();
    merged_pull["state"] = json!("closed");
    merged_pull["merged"] = json!(true);
    merged_pull["merge_commit_sha"] = json!(merge_commit);
    let (m_read, m_write, c_count, p_count) = (
        Arc::clone(&merged),
        Arc::clone(&merged),
        Arc::clone(&compares),
        Arc::clone(&puts),
    );
    let (forge, server) = serve_forge(
        Router::new()
            .route(
                &format!("/repos/{REPOSITORY}/pulls/1"),
                get(move || async move {
                    Json(if m_read.load(Ordering::Relaxed) {
                        merged_pull
                    } else {
                        open_pull
                    })
                }),
            )
            .route("/graphql", post(move || async move { Json(checks) }))
            .route(
                &format!("/repos/{REPOSITORY}/compare/{base_sha}...{head}"),
                get(move || async move {
                    c_count.fetch_add(1, Ordering::Relaxed);
                    Json(json!({"status": "behind"}))
                }),
            )
            .route(
                &format!("/repos/{REPOSITORY}/pulls/1/merge"),
                put(move || async move {
                    p_count.fetch_add(1, Ordering::Relaxed);
                    m_write.store(true, Ordering::Relaxed);
                    Json(json!({"merged": true, "sha": merge_commit}))
                }),
            ),
    )
    .await;
    service.forge = forge;
    let row = service.task("behind-default").await.unwrap();
    assert_eq!(
        service
            .advance(&row, &service.host.fixture_pass())
            .await
            .unwrap(),
        Action::Advance(Phase::Closing)
    );
    assert_eq!(compares.load(Ordering::Relaxed), 0);
    assert_eq!(puts.load(Ordering::Relaxed), 1);
    server.abort();
}

fn pre_start_graph(head: &Head, run_id: u64, attempt: u64) -> serde_json::Value {
    let mut graph = forge_checks(head);
    let pr = &mut graph["data"]["repository"]["pullRequest"];
    pr["mergeStateStatus"] = json!("BLOCKED");
    pr["statusCheckRollup"] = json!({
        "state": "FAILURE",
        "contexts": {
            "pageInfo": { "hasNextPage": false, "endCursor": null },
            "nodes": [
                {
                    "__typename": "CheckRun",
                    "name": "Linux",
                    "conclusion": "SUCCESS",
                    "isRequired": true,
                    "steps": { "totalCount": 5 },
                    "checkSuite": { "workflowRun": { "databaseId": run_id, "runAttempt": attempt } }
                },
                {
                    "__typename": "CheckRun",
                    "name": "macOS (arm64)",
                    "conclusion": "CANCELLED",
                    "isRequired": true,
                    "steps": { "totalCount": 0 },
                    "checkSuite": { "workflowRun": { "databaseId": run_id, "runAttempt": attempt } }
                }
            ]
        }
    });
    graph
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "covers bounded pre-start reruns, cooldown dedup, and exhaustion wake"
)]
async fn pre_start_cancelled_checks_rerun_boundedly_before_waking_worker() {
    use std::sync::Mutex;

    let (_home, mut service) = registry_fixture(GitHub::new("unused-fixture").unwrap());
    let project = service.fixture().clone();
    let head = project.start.clone();
    let merge_commit: Head = "f".repeat(40).parse().unwrap();
    let run_id = 47_837_171_931_u64;

    let seed = |service: &Service, id: &str| {
        let (task, _) = code_task_at_merge(id, &head);
        service
            .worktrees()
            .checkout(&project.checkout, REPOSITORY, id)
            .unwrap()
            .allocate(&head)
            .unwrap();
        task
    };

    let pre_start_graph = |attempt: u64| pre_start_graph(&head, run_id, attempt);

    // 1. Two consecutive pre-start cancellations rerun without waking the worker,
    //    cooldown suppresses duplicate POSTs for the same run_attempt, and passing merges.
    let task = seed(&service, "pre-start-recovers");
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &task,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    let mut open_pull = forge_pull(&head);
    open_pull["head"]["ref"] = json!("ns-pre-start-recovers");
    let mut merged_pull = open_pull.clone();
    merged_pull["state"] = json!("closed");
    merged_pull["merged"] = json!(true);
    merged_pull["merge_commit_sha"] = json!(merge_commit);

    let graph_state = Arc::new(Mutex::new(pre_start_graph(1)));
    let merged = Arc::new(AtomicBool::new(false));
    let reruns = Arc::new(AtomicUsize::new(0));
    let (g_read, m_read, m_write, r_count) = (
        Arc::clone(&graph_state),
        Arc::clone(&merged),
        Arc::clone(&merged),
        Arc::clone(&reruns),
    );
    let (forge, server) = serve_forge(
        Router::new()
            .route(
                &format!("/repos/{REPOSITORY}/pulls/1"),
                get(move || async move {
                    Json(if m_read.load(Ordering::Relaxed) {
                        merged_pull
                    } else {
                        open_pull
                    })
                }),
            )
            .route(
                "/graphql",
                post(move || async move { Json(g_read.lock().unwrap().clone()) }),
            )
            .route(
                &format!("/repos/{REPOSITORY}/actions/runs/{run_id}/rerun-failed-jobs"),
                post(move || async move {
                    r_count.fetch_add(1, Ordering::Relaxed);
                    (axum::http::StatusCode::CREATED, Json(json!({})))
                }),
            )
            .route(
                &format!("/repos/{REPOSITORY}/pulls/1/merge"),
                put(move || async move {
                    m_write.store(true, Ordering::Relaxed);
                    Json(json!({"merged": true, "sha": merge_commit}))
                }),
            ),
    )
    .await;
    service.forge = forge;
    service.merge_time.store(100_000, Ordering::Relaxed);

    // Attempt 1 cancelled pre-start -> rerun #1, stay in Merging (ChecksPending).
    let row = service.task("pre-start-recovers").await.unwrap();
    assert_eq!(
        service
            .advance(&row, &service.host.fixture_pass())
            .await
            .unwrap(),
        Action::Wait(WaitReason::ChecksPending)
    );
    assert_eq!(reruns.load(Ordering::Relaxed), 1);
    assert_eq!(
        service
            .task("pre-start-recovers")
            .await
            .unwrap()
            .task
            .phase(),
        Phase::Merging
    );

    // Poll 15s later still seeing attempt 1 -> wait without a duplicate POST.
    service.merge_time.fetch_add(15_000, Ordering::Relaxed);
    let row = service.task("pre-start-recovers").await.unwrap();
    assert_eq!(
        service
            .advance(&row, &service.host.fixture_pass())
            .await
            .unwrap(),
        Action::Wait(WaitReason::ChecksPending)
    );
    assert_eq!(reruns.load(Ordering::Relaxed), 1);

    // Attempt 2 also cancelled pre-start -> rerun #2, still no worker wake.
    *graph_state.lock().unwrap() = pre_start_graph(2);
    service.merge_time.fetch_add(15_000, Ordering::Relaxed);
    let row = service.task("pre-start-recovers").await.unwrap();
    assert_eq!(
        service
            .advance(&row, &service.host.fixture_pass())
            .await
            .unwrap(),
        Action::Wait(WaitReason::ChecksPending)
    );
    assert_eq!(reruns.load(Ordering::Relaxed), 2);
    assert_eq!(
        service
            .task("pre-start-recovers")
            .await
            .unwrap()
            .task
            .phase(),
        Phase::Merging
    );

    // Attempt 3 passes -> merges cleanly.
    *graph_state.lock().unwrap() = forge_checks(&head);
    let row = service.task("pre-start-recovers").await.unwrap();
    assert_eq!(
        service
            .advance(&row, &service.host.fixture_pass())
            .await
            .unwrap(),
        Action::Advance(Phase::Closing)
    );
    server.abort();

    // 2. Repeated exhaustion beyond MAX_PRE_START_RERUNS wakes the worker.
    let task = seed(&service, "pre-start-exhausted");
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &task,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    let mut open_pull = forge_pull(&head);
    open_pull["head"]["ref"] = json!("ns-pre-start-exhausted");
    let graph_state = Arc::new(Mutex::new(pre_start_graph(1)));
    let reruns = Arc::new(AtomicUsize::new(0));
    let (g_read, r_count) = (Arc::clone(&graph_state), Arc::clone(&reruns));
    let (forge, server) = serve_forge(
        Router::new()
            .route(
                &format!("/repos/{REPOSITORY}/pulls/1"),
                get(move || async move { Json(open_pull) }),
            )
            .route(
                "/graphql",
                post(move || async move { Json(g_read.lock().unwrap().clone()) }),
            )
            .route(
                &format!("/repos/{REPOSITORY}/actions/runs/{run_id}/rerun-failed-jobs"),
                post(move || async move {
                    r_count.fetch_add(1, Ordering::Relaxed);
                    (axum::http::StatusCode::CREATED, Json(json!({})))
                }),
            ),
    )
    .await;
    service.forge = forge;
    for attempt in 1..=u64::from(nucleus_store::MAX_PRE_START_RERUNS) {
        *graph_state.lock().unwrap() = pre_start_graph(attempt);
        service.merge_time.fetch_add(15_000, Ordering::Relaxed);
        let row = service.task("pre-start-exhausted").await.unwrap();
        assert_eq!(
            service
                .advance(&row, &service.host.fixture_pass())
                .await
                .unwrap(),
            Action::Wait(WaitReason::ChecksPending)
        );
    }
    assert_eq!(
        reruns.load(Ordering::Relaxed),
        usize::from(nucleus_store::MAX_PRE_START_RERUNS)
    );

    // Next pre-start cancellation exhausts the bound and returns to Working.
    *graph_state.lock().unwrap() =
        pre_start_graph(u64::from(nucleus_store::MAX_PRE_START_RERUNS) + 1);
    service.merge_time.fetch_add(15_000, Ordering::Relaxed);
    let row = service.task("pre-start-exhausted").await.unwrap();
    assert_eq!(
        service
            .advance(&row, &service.host.fixture_pass())
            .await
            .unwrap(),
        Action::Advance(Phase::Working)
    );
    let updated = service.task("pre-start-exhausted").await.unwrap().task;
    assert_eq!(updated.phase(), Phase::Working);
    assert!(updated.awaits_check_rerun());
    assert!(
        updated
            .work_instruction()
            .unwrap()
            .contains("macOS (arm64)")
    );
    assert_eq!(
        reruns.load(Ordering::Relaxed),
        usize::from(nucleus_store::MAX_PRE_START_RERUNS)
    );
    server.abort();
}

async fn seed_pre_start_merge_task(service: &Service, id: &str, head: &Head) -> String {
    let (task, _) = code_task_at_merge(id, head);
    let pr_url = task.pull_request().unwrap().url.clone();
    service
        .worktrees()
        .checkout(&service.fixture().checkout, REPOSITORY, id)
        .unwrap()
        .allocate(head)
        .unwrap();
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &task,
            &event("fixture"),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    pr_url
}

#[tokio::test]
async fn pre_start_check_reruns_withhold_when_stopped_and_roll_back_on_deferral() {
    let (_home, mut service) = registry_fixture(GitHub::new("unused-fixture").unwrap());
    let head = service.fixture().start.clone();
    let run_id = 47_837_171_932_u64;
    let pr_url = seed_pre_start_merge_task(&service, "pre-start-stop-defer", &head).await;

    let mut open_pull = forge_pull(&head);
    open_pull["head"]["ref"] = json!("ns-pre-start-stop-defer");
    let graph = pre_start_graph(&head, run_id, 1);
    let reruns = Arc::new(AtomicUsize::new(0));
    let r_count = Arc::clone(&reruns);
    let (forge, server) = serve_forge(
        Router::new()
            .route(
                &format!("/repos/{REPOSITORY}/pulls/1"),
                get(move || async move { Json(open_pull) }),
            )
            .route("/graphql", post(move || async move { Json(graph) }))
            .route(
                &format!("/repos/{REPOSITORY}/actions/runs/{run_id}/rerun-failed-jobs"),
                post(move || async move {
                    r_count.fetch_add(1, Ordering::Relaxed);
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        [(axum::http::header::RETRY_AFTER, "60")],
                        Json(json!({"message": "API rate limit exceeded"})),
                    )
                }),
            ),
    )
    .await;
    service.forge = forge;
    service.merge_time.store(200_000, Ordering::Relaxed);

    // 1. DispatchMode::Stopped withholds the POST and records no check_rerun claim.
    service.state.lock().await.settings.dispatch = Some(nucleus_store::DispatchSettings {
        mode: DispatchMode::Stopped,
        ..Default::default()
    });
    let row = service.task("pre-start-stop-defer").await.unwrap();
    assert_eq!(
        service
            .advance(&row, &service.host.fixture_pass())
            .await
            .unwrap(),
        Action::Wait(WaitReason::DispatchPaused)
    );
    assert_eq!(reruns.load(Ordering::Relaxed), 0);
    assert!(
        service
            .state
            .lock()
            .await
            .store
            .check_reruns("pre-start-stop-defer", &pr_url, &head)
            .unwrap()
            .is_none()
    );

    // 2. When running, a 429 deferral rolls back the claimed attempt so budget is preserved.
    service.state.lock().await.settings.dispatch = Some(nucleus_store::DispatchSettings::default());
    let row = service.task("pre-start-stop-defer").await.unwrap();
    let err = service
        .advance(&row, &service.host.fixture_pass())
        .await
        .unwrap_err();
    assert!(
        matches!(err, ServiceError::Forge(ForgeError::Deferred { .. })),
        "expected Deferred, got {err:?}"
    );
    assert_eq!(reruns.load(Ordering::Relaxed), 1);
    assert_eq!(
        service
            .state
            .lock()
            .await
            .store
            .check_reruns("pre-start-stop-defer", &pr_url, &head)
            .unwrap()
            .unwrap()
            .attempts,
        0
    );
    assert_eq!(
        service
            .task("pre-start-stop-defer")
            .await
            .unwrap()
            .task
            .phase(),
        Phase::Merging
    );
    server.abort();
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "covers refused rerun with cancelled readback, pending readback, and readback error"
)]
async fn pre_start_check_reruns_handle_refusal_readback_outcomes() {
    use axum::http::StatusCode;

    let (_home, mut service) = registry_fixture(GitHub::new("unused-fixture").unwrap());
    let project = service.fixture().clone();
    let head = project.start.clone();
    let run_id = 47_837_171_933_u64;

    let mut pending_graph = forge_checks(&head);
    pending_graph["data"]["repository"]["pullRequest"]["statusCheckRollup"] = json!({
        "state": "PENDING",
        "contexts": {
            "pageInfo": { "hasNextPage": false, "endCursor": null },
            "nodes": [
                {
                    "__typename": "CheckRun",
                    "name": "macOS (arm64)",
                    "conclusion": null,
                    "isRequired": true
                }
            ]
        }
    });

    let cases = [
        (
            "refused-still-cancelled",
            StatusCode::FORBIDDEN,
            Some(pre_start_graph(&head, run_id, 1)),
            Action::Advance(Phase::Working),
            Phase::Working,
        ),
        (
            "refused-now-pending",
            StatusCode::UNPROCESSABLE_ENTITY,
            Some(pending_graph),
            Action::Wait(WaitReason::ChecksPending),
            Phase::Merging,
        ),
        (
            "refused-readback-error",
            StatusCode::FORBIDDEN,
            None,
            Action::Wait(WaitReason::ForgeUnknown),
            Phase::Merging,
        ),
    ];

    for (id, refusal_status, readback_graph, expected_action, expected_phase) in cases {
        seed_pre_start_merge_task(&service, id, &head).await;

        let mut open_pull = forge_pull(&head);
        open_pull["head"]["ref"] = json!(format!("ns-{id}"));
        let initial_graph = pre_start_graph(&head, run_id, 1);
        let pull_calls = Arc::new(AtomicUsize::new(0));
        let graph_calls = Arc::new(AtomicUsize::new(0));
        let p_calls = Arc::clone(&pull_calls);
        let g_calls = Arc::clone(&graph_calls);
        let fail_readback = readback_graph.is_none();
        let (forge, server) =
            serve_forge(
                Router::new()
                    .route(
                        &format!("/repos/{REPOSITORY}/pulls/1"),
                        get(move || async move {
                            let call = p_calls.fetch_add(1, Ordering::Relaxed);
                            if call > 0 && fail_readback {
                                (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    Json(json!({"message": "transient"})),
                                )
                            } else {
                                (StatusCode::OK, Json(open_pull))
                            }
                        }),
                    )
                    .route(
                        "/graphql",
                        post(move || async move {
                            let call = g_calls.fetch_add(1, Ordering::Relaxed);
                            if call == 0 {
                                (StatusCode::OK, Json(initial_graph))
                            } else if let Some(reply) = readback_graph {
                                (StatusCode::OK, Json(reply))
                            } else {
                                (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    Json(json!({"message": "transient"})),
                                )
                            }
                        }),
                    )
                    .route(
                        &format!("/repos/{REPOSITORY}/actions/runs/{run_id}/rerun-failed-jobs"),
                        post(move || async move {
                            (refusal_status, Json(json!({"message": "refused"})))
                        }),
                    ),
            )
            .await;
        service.forge = forge;
        let row = service.task(id).await.unwrap();
        assert_eq!(
            service
                .advance(&row, &service.host.fixture_pass())
                .await
                .unwrap(),
            expected_action,
            "{id}"
        );
        let updated = service.task(id).await.unwrap().task;
        assert_eq!(updated.phase(), expected_phase, "{id}");
        if expected_phase == Phase::Working {
            assert!(updated.awaits_check_rerun(), "{id}");
            assert!(
                updated
                    .work_instruction()
                    .unwrap()
                    .contains("macOS (arm64)"),
                "{id}"
            );
        }
        server.abort();
    }
}
