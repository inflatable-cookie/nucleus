use super::*;
use serde_json::Value;

#[tokio::test]
async fn a_cancelled_worker_closes_its_pending_question_once_and_settles() {
    revoked_worker_request(false).await;
}

#[tokio::test]
async fn an_uncertain_request_stop_waits_for_readback_without_resending() {
    revoked_worker_request(true).await;
}

async fn revoked_worker_request(uncertain: bool) {
    let (_home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
    let project = service.fixture();
    let git = service.git.clone();
    let worktrees = crate::Worktrees::new(
        &service.storage,
        &git,
        crate::Redactor::new([], crate::RedactionRules::common()),
    );
    let checkout = worktrees
        .checkout(&project.checkout, REPOSITORY, "worker")
        .unwrap();
    checkout.allocate(&project.start).unwrap();
    let (task, _, observation) = reservation("worker", Entry::Brief, &project.start);
    let launch = task.run().unwrap().launch();
    let instance = launch.instance.clone();
    let thread = launch.thread.clone();
    let binding = service.binding(&checkout).unwrap();
    let inputs = RunRequest {
        parent: None,
        binding: binding.clone(),
        dispatch: Dispatch::Continue {
            profile: nucleus_hosts::RoleProfile {
                instance_id: "fixture-codex".into(),
                model: "fixture-model".into(),
                runtime_mode: "auto".into(),
                options: vec![],
            },
        },
        text: "Continue the fixture".into(),
    }
    .inputs(&instance, thread.clone(), 1)
    .unwrap();
    let mut saved = serde_json::to_value(task).unwrap();
    saved["run"]["launch"]["input"] = json!(inputs.input);
    let mut task: Task = serde_json::from_value(saved).unwrap();
    task.record_send(&instance, 1).unwrap();
    task.command(
        Command::Cancel,
        &Authority::Operator {
            actor: "fixture".into(),
        },
        &observation,
    )
    .unwrap();
    let open = Arc::new(AtomicBool::new(true));
    let writes = Arc::new(AtomicUsize::new(0));
    let (host, server) = native_request_fixture(
        binding,
        thread,
        instance,
        project.checkout.clone(),
        uncertain,
        Arc::clone(&open),
        Arc::clone(&writes),
    )
    .await;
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
    let row = service.task("worker").await.unwrap();
    let stop = async || {
        Box::pin(service.stop_run(
            &row,
            &checkout,
            observation.clone(),
            &service.host.fixture_pass(),
        ))
        .await
    };
    let first = stop().await;
    assert_eq!(writes.load(Ordering::Relaxed), 1, "{first:?}");
    if uncertain {
        assert!(matches!(
            first,
            Err(ServiceError::Host(HostError::Uncertain))
        ));
        assert_eq!(stop().await.unwrap(), Action::Wait(WaitReason::Stopping));
        assert!(service.task("worker").await.unwrap().task.run().is_some());
        open.store(false, Ordering::Relaxed);
    } else {
        assert_eq!(first.unwrap(), Action::Wait(WaitReason::Stopping));
    }
    let next = stop().await.unwrap();
    let current = service.task("worker").await.unwrap();
    assert_eq!(current.task.phase(), Phase::Cancelled);
    assert!(current.task.run().is_none(), "{next:?}");
    assert_eq!(writes.load(Ordering::Relaxed), 1);
    server.abort();
}

async fn native_request_fixture(
    binding: nucleus_hosts::Binding,
    thread: String,
    instance: String,
    root: PathBuf,
    uncertain: bool,
    pending: Arc<AtomicBool>,
    attempts: Arc<AtomicUsize>,
) -> (nucleus_hosts::T3, tokio::task::JoinHandle<()>) {
    let request_kind = if uncertain {
        "permission"
    } else {
        "user_input"
    };
    let open_row = json!({
        "id":thread, "projectId":binding.project_id, "worktreePath":binding.worktree_path,
        "branch":binding.branch, "status":"completed", "activeRunId":null,
        "latestRunId":"native-turn", "pendingRequestCount":1, "settled":false,
        "pendingRuntimeRequest":{"id":"native-request","kind":request_kind},
        "pendingBackgroundTasks":[]
    });
    let held = open_row.clone();
    let project_root = root.clone();
    let (host, server) = native_fixture(move |req| {
        let request_id = &req["id"];
        let is_open = pending.load(Ordering::Relaxed);
        let mut row = open_row.clone();
        let sequence = if is_open { 11 } else { 12 };
        if !is_open {
            row["pendingRuntimeRequest"] = Value::Null;
            row["pendingRequestCount"] = json!(0);
            row["settled"] = json!(true);
        }
        let success = |value| json!({
            "_tag":"Exit", "requestId":request_id,
            "exit":{"_tag":"Success","value":value}
        });
        let snapshot = match req["tag"].as_str() {
            Some("orchestration.subscribeThread") => {
                let requests = if is_open {
                    json!([{"id":"native-request","kind":request_kind,"status":"pending"}])
                } else {
                    json!([])
                };
                json!({"snapshotSequence":sequence,"projection":{
                    "thread":row,
                    "runs":[{"id":"native-turn","status":"completed","userMessageId":format!("{instance}-message")}],
                    "messages":[],"runtimeRequests":requests,"turnItems":[],
                    "providerThreads":[{"id":"fixture-codex","status":"idle","pendingBackgroundTasks":[]}]
                }})
            }
            Some("orchestration.getThreadFamily") => {
                return success(json!({"snapshotSequence":sequence,"threads":[row]}));
            }
            Some("orchestration.subscribeShell") => json!({"snapshot":{
                "snapshotSequence":sequence,
                "projects":[{"id":"local-fixture","workspaceRoot":project_root}],"threads":[row]
            }}),
            Some("orchestration.dispatchCommand") => {
                assert_eq!(req["payload"]["type"], "runtime-request.respond");
                assert_eq!(req["payload"]["threadId"], row["id"]);
                assert_eq!(req["payload"]["requestId"], "native-request");
                assert_eq!(req["payload"]["decision"], if uncertain { "decline" } else { "cancel" });
                assert!(req["payload"].get("answers").is_none());
                attempts.fetch_add(1, Ordering::Relaxed);
                if uncertain {
                    return json!({"_tag":"Exit","requestId":request_id,
                        "exit":{"_tag":"Failure","cause":[{"_tag":"Fail","error":"Unconfirmed"}]}});
                }
                pending.store(false, Ordering::Relaxed);
                return success(json!({"sequence":12}));
            }
            method => panic!("unexpected native method {method:?}"),
        };
        let mut snapshot = snapshot;
        snapshot["kind"] = json!("snapshot");
        json!({"_tag":"Chunk","requestId":request_id,"values":[snapshot,{"kind":"synchronized"}]})
    }).await;
    host.use_held_shell();
    host.fixture_project_shell(
        &json!({
            "snapshotSequence":11, "threads":[held],
            "projects":[{"id":"local-fixture","workspaceRoot":root}]
        }),
        "fixture-codex",
    );
    (host, server)
}
