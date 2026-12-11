use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use std::sync::atomic::{AtomicBool, Ordering};
use tower::ServiceExt;

use super::*;

const T3_KEY: [u8; 32] = [38; 32];
const LIST: &str = "/v1/planner/checkout-cleanup";
const DETAIL: &str = "/v1/planner/tasks/settled-custody/checkout-cleanup";
const CLAIM: &str = "/v1/planning/claim";
const FIRST: &str = "cleanup-first";
const NEXT: &str = "cleanup-next";
const OUTSIDE: &str = "outside-planner";
const OPERATOR: &str = "fixture-operator";
const OPERATOR_KEY: [u8; 32] = [37; 32];
const CONTENTS: &[u8] = b"unpublished\0\xff\n";

struct CleanupFixture {
    service: Arc<Service>,
    home: tempfile::TempDir,
    servers: Servers,
    row: TaskRow,
    shell: Value,
    path: PathBuf,
    closed_first: Arc<AtomicBool>,
    notices: Arc<std::sync::Mutex<Vec<Value>>>,
}

impl CleanupFixture {
    async fn new() -> Self {
        let (home, mut service) = registry_fixture(GitHub::new("fixture").unwrap());
        let (row, _) = settled_cleanup_task(&service, home.path(), false).await;
        let registered = service.fixture();
        let (forge, forge_server) = publish_checkout_forge(registered.start.clone()).await;
        service.forge = forge;
        let route = service.project_for(row.task.identity()).await.unwrap();
        let checkout_path = {
            let worktrees = service.worktrees();
            let checkout = worktrees
                .checkout(&registered.checkout, REPOSITORY, &row.task.identity().id)
                .unwrap();
            checkout.allocate(&registered.start).unwrap();
            checkout.path().to_owned()
        };
        let binding = route
            .thread_binding(&checkout_path, "ns-settled-custody")
            .unwrap();
        let roles = archived_checkout_rows(&binding, &row.task);
        let host_project = registered.host_project;
        let shell = json!({"kind":"snapshot","snapshot":{
            "snapshotSequence":5,"projects":[{"id":host_project,"workspaceRoot":registered.checkout}],
            "threads":[], "archivedThreads":roles
        }});
        let closed_first = Arc::new(AtomicBool::new(false));
        let closed = closed_first.clone();
        let notices = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sent_notices = notices.clone();
        let (host, host_server) = native_fixture(move |request| {
            if request["tag"] == "orchestration.getArchivedShellSnapshot" {
                return archive_snapshot_reply(request, 5, &roles);
            }
            if request["tag"] == "orchestration.dispatchCommand" {
                sent_notices
                    .lock()
                    .unwrap()
                    .push(request["payload"].clone());
                return json!({
                    "_tag": "Exit",
                    "requestId": request["id"],
                    "exit": {"_tag": "Success", "value": {"sequence": 17}}
                });
            }
            assert_eq!(request["tag"], "orchestration.subscribeThread");
            let id = request["payload"]["threadId"].as_str().unwrap();
            assert!(
                matches!(id, FIRST | NEXT | OUTSIDE),
                "unexpected planner {id}"
            );
            let project = if id == OUTSIDE {
                "unregistered-host"
            } else {
                &host_project
            };
            let archived_at =
                (id == FIRST && closed.load(Ordering::Relaxed)).then_some("2026-12-03T14:00:00Z");
            json!({"_tag":"Chunk","requestId":request["id"],"values":[
                {"kind":"snapshot","snapshotSequence":5,"projection":{
                    "thread":{"id":id,"projectId":project,"archivedAt":archived_at},
                    "runs":[],
                    "messages":[]
                }},
                {"kind":"synchronized"}
            ]})
        })
        .await;
        service.host = host;
        service.host.fixture_held_shell(&shell);
        Self {
            service: Arc::new(service),
            home,
            servers: Servers([forge_server, host_server]),
            row,
            shell,
            path: checkout_path,
            closed_first,
            notices,
        }
    }

    fn restart(self) -> Self {
        let Self {
            service,
            home,
            servers,
            row,
            shell,
            path,
            closed_first,
            notices,
        } = self;
        let mut service = Arc::into_inner(service).expect("all requests have finished");
        let endpoint = service.host.endpoint().to_owned();
        let settings = service.settings.clone();
        let forge = std::mem::replace(&mut service.forge, GitHub::new("fixture").unwrap());
        drop(service);
        let service = Service::open_projects(
            settings.lock_profile().unwrap(),
            "fixture-acp".into(),
            T3::new(&endpoint, "fixture").unwrap(),
            forge,
            "127.0.0.1:9".parse().unwrap(),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        service.host.fixture_held_shell(&shell);
        Self {
            service: Arc::new(service),
            home,
            servers,
            row,
            shell,
            path,
            closed_first,
            notices,
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        actor: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let api = crate::router_with_t3_callers(
            self.service.clone(),
            [crate::Controller {
                credential: OPERATOR_KEY,
                authority: Authority::Operator {
                    actor: OPERATOR.into(),
                },
            }],
            Some(T3_KEY),
        );
        let key = if actor == OPERATOR {
            OPERATOR_KEY
        } else {
            T3_KEY
        };
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:9")
            .header("authorization", format!("Bearer {}", hex::encode(key)))
            .header("content-type", "application/json");
        if actor != OPERATOR {
            request = request.header("x-nucleus-t3-caller", actor);
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let response = api.oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let body = serde_json::from_slice(&to_bytes(body, 1024 * 1024).await.unwrap()).unwrap();
        (parts.status, body)
    }

    async fn claim(&self, actor: &str) {
        let (status, body) = self.request(Method::POST, CLAIM, actor, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn get(&self, path: &str, actor: &str) -> Value {
        let (status, body) = self.request(Method::GET, path, actor, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn pass(&self) -> Result<Action, ServiceError> {
        let id = &self.row.task.identity().id;
        self.service.state.lock().await.schedule.wake(
            id,
            tokio::time::Instant::now(),
            Priority::Closeout,
        );
        self.service
            .pass()
            .await
            .unwrap()
            .into_iter()
            .find(|outcome| &outcome.task == id)
            .unwrap()
            .result
    }

    async fn history(&self) -> Vec<nucleus_store::Event> {
        self.service
            .history(&self.row.task.identity().id, None, 100)
            .await
            .unwrap()
    }

    async fn open_dirty(&self) -> Value {
        self.claim(FIRST).await;
        fs::write(self.path.join("draft.bin"), CONTENTS).unwrap();
        assert!(matches!(
            self.pass().await,
            Err(ServiceError::CheckoutRetained(_))
        ));
        let open = self.get(DETAIL, FIRST).await;
        assert!(
            open.get("object").is_none(),
            "the planner wire format is unchanged"
        );
        open
    }

    fn trash_entries(&self) -> Vec<PathBuf> {
        fs::read_dir(self.service.storage.work().path().join(".trash"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    async fn prune_expired(&self) {
        let work = self.service.storage.work().clone();
        let guard = self.service.checkout_trash_prune_guard();
        tokio::task::spawn_blocking(move || {
            nucleus_work::prune_trash(&work, now_ms() + 61 * 60 * 1000, guard)
        })
        .await
        .unwrap()
        .unwrap();
    }

    async fn interrupt_retirement(&mut self, checkpoint: &'static str, skip: usize) {
        let root = self.home.path().join("cleanup-interrupt");
        fs::create_dir(&root).unwrap();
        Arc::get_mut(&mut self.service).unwrap().git = LocalGit(root.clone());
        let gate = ReleaseGit(git_gate::install_after(root, skip));
        gate.0.only.set(checkpoint).unwrap();
        let stop = async {
            gate.wait_for_call(skip + 1).await;
            change_retirement_dispatch(&self.service, DispatchMode::Stopped).await;
            gate.0.release();
        };
        let (result, ()) = tokio::join!(self.pass(), stop);
        assert!(
            matches!(result, Err(ServiceError::CheckoutRetained(_))),
            "{result:?}"
        );
    }

    async fn assert_history(&self, prior: &[nucleus_store::Event]) {
        let history = self.history().await;
        assert!(
            history.ends_with(prior),
            "the original terminal history survives"
        );
        for kind in ["checkout_cleanup_opened", "checkout_cleanup_resolved"] {
            assert_eq!(
                history
                    .iter()
                    .filter(|event| event.content.kind == kind)
                    .count(),
                1
            );
        }
        assert_eq!(
            self.service
                .task(&self.row.task.identity().id)
                .await
                .unwrap(),
            self.row
        );
    }
}

struct Servers([tokio::task::JoinHandle<()>; 2]);

impl Drop for Servers {
    fn drop(&mut self) {
        for server in &self.0 {
            server.abort();
        }
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "follow one archived obligation through planner handover and removal"
)]
async fn archived_checkout_cleanup_follows_the_live_planner() {
    let mut fixture = CleanupFixture::new().await;
    let project = fixture
        .service
        .project_for(fixture.row.task.identity())
        .await
        .unwrap()
        .project_id;
    let removal = format!("/v1/settings/projects/{project}/removal");
    let reason = "Retire the fixture project";
    // Register a fallback without replacing the current claim.
    fixture.get("/v1/health", NEXT).await;
    let open = fixture.open_dirty().await;
    let reference = open["task"].as_str().unwrap();
    assert!(reference.contains('#'), "{reference}");
    let detail = format!(
        "/v1/planner/tasks/{}/checkout-cleanup",
        reference.replace('#', "%23")
    );
    assert_eq!(
        fixture.get(&removal, OPERATOR).await["checkoutCleanups"],
        json!([])
    );

    let (status, archived) = fixture
        .request(
            Method::POST,
            &format!("/v1/planning/{project}/archive"),
            FIRST,
            json!({"reason":"Finished dispatching work"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{archived}");
    assert_eq!(archived["archived"], true);
    let archived_preview = fixture.get(&removal, OPERATOR).await;
    assert_eq!(archived_preview["tasks"], json!([]));
    assert_eq!(archived_preview["checkoutCleanups"], json!([]));
    assert_eq!(fixture.get(LIST, FIRST).await, json!([open]));
    assert_eq!(fixture.get(&detail, FIRST).await, open);
    assert_ne!(
        fixture
            .request(Method::GET, "/v1/health", FIRST, Value::Null)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(fixture.get(LIST, NEXT).await, json!([]));

    // The original claimed thread closes in T3. After a restart, the registered
    // fallback proves its own binding and becomes responsible while still archived.
    fixture.closed_first.store(true, Ordering::Relaxed);
    fixture = fixture.restart();
    assert_eq!(fixture.get(LIST, NEXT).await, json!([open]));
    assert_eq!(fixture.get(&detail, NEXT).await, open);
    assert_eq!(fixture.get(LIST, OUTSIDE).await, json!([]));
    assert_eq!(
        fixture
            .request(Method::GET, &detail, OUTSIDE, Value::Null)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let disposition = json!({
        "obligationId":open["obligationId"], "reason":"Reviewed and kept the draft",
        "disposition":{"outcome":"retained","location":fixture.path},
    });
    for actor in [FIRST, OUTSIDE, OPERATOR] {
        assert_eq!(
            fixture
                .request(Method::POST, &detail, actor, disposition.clone())
                .await
                .0,
            StatusCode::FORBIDDEN,
            "{actor}"
        );
    }
    let (status, settled) = fixture
        .request(Method::POST, &detail, NEXT, disposition)
        .await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["resolution"]["actor"], NEXT);
    assert_eq!(fixture.get(LIST, NEXT).await, json!([]));

    let fresh = fixture.get(&removal, OPERATOR).await;
    assert_eq!(fresh["checkoutCleanups"], json!([]));
    let prior = fixture.history().await;
    let removed = fixture
        .request(
            Method::POST,
            &removal,
            OPERATOR,
            json!({
                "digest":fresh["digest"], "reason":reason
            }),
        )
        .await;
    assert_eq!(removed.0, StatusCode::OK, "{removed:?}");
    assert_eq!(
        fixture
            .request(Method::GET, &removal, OPERATOR, Value::Null)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let history = fixture.history().await;
    assert_eq!(history[0].content.kind, "project_removed");
    assert_eq!(&history[1..], prior);
    assert_eq!(
        fixture.service.task("settled-custody").await.unwrap(),
        fixture.row
    );
    assert_eq!(fixture.get(LIST, OUTSIDE).await, json!([]));
    assert_eq!(fs::read(fixture.path.join("draft.bin")).unwrap(), CONTENTS);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "follow one obligation through reassignment, disposition and replay"
)]
async fn detached_bytes_and_one_planner_cleanup_survive_claim_change_restart_and_replay() {
    let mut fixture = CleanupFixture::new().await;
    let prior = fixture.history().await;
    let draft = fixture.path.join("draft.bin");
    fs::write(&draft, CONTENTS).unwrap();
    fs::remove_file(fixture.path.join(".git")).unwrap();
    git(&fixture.service.fixture().checkout, &["worktree", "prune"]);
    fixture.claim(FIRST).await;

    let (_, replay) = tokio::join!(fixture.pass(), fixture.service.archive_done(&fixture.row),);
    assert!(matches!(replay, Err(ServiceError::CheckoutRetained(_))));
    for _ in 0..2 {
        assert!(matches!(
            fixture.pass().await,
            Err(ServiceError::CheckoutRetained(_))
        ));
    }
    assert_eq!(fs::read(&draft).unwrap(), CONTENTS);
    let original = fixture.get(LIST, FIRST).await;
    let entry = &original[0];
    assert_eq!(original.as_array().unwrap().len(), 1);
    assert_eq!(entry["task"], fixture.row.reference().as_ref());
    assert_eq!(entry["checkout"], fixture.path.to_str().unwrap());
    assert!(
        entry["reason"]
            .as_str()
            .unwrap()
            .contains("without a Git worktree registration")
    );
    assert!(
        entry["nextAction"]
            .as_str()
            .unwrap()
            .contains("checkout.dispose")
    );

    fixture = fixture.restart();
    fixture.claim(NEXT).await;
    assert_eq!(fixture.get(LIST, FIRST).await, json!([]));
    assert_eq!(fixture.get(LIST, NEXT).await, original);
    assert_eq!(fixture.get(DETAIL, NEXT).await, *entry);
    assert_eq!(fs::read(&draft).unwrap(), CONTENTS);
    let saved_draft = fixture.home.path().join("saved-detached-draft");
    fs::rename(&draft, &saved_draft).unwrap();
    assert!(matches!(
        fixture.pass().await,
        Err(ServiceError::CheckoutRetained(_))
    ));
    assert_eq!(fixture.get(LIST, NEXT).await, original);
    fs::rename(saved_draft, &draft).unwrap();
    let aside = fixture.home.path().join("detached-aside");
    fs::rename(&fixture.path, &aside).unwrap();
    assert!(matches!(
        fixture.pass().await,
        Err(ServiceError::CheckoutRetained(_))
    ));
    assert_eq!(fixture.get(LIST, NEXT).await, original);
    fs::rename(aside, &fixture.path).unwrap();

    let obligation_id = &entry["obligationId"];
    for mut disposition in [
        json!({"reason":"Reviewed the files","disposition":{"outcome":"retained"}}),
        json!({"reason":"Reviewed the files","disposition":{"outcome":"retained","location":" "}}),
        json!({"reason":" ","disposition":{"outcome":"removed"}}),
    ] {
        disposition["obligationId"] = obligation_id.clone();
        assert_eq!(
            fixture
                .request(Method::POST, DETAIL, NEXT, disposition)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    let disposition = json!({
        "reason":"Reviewed the draft and kept it in place",
        "disposition":{"outcome":"retained","location":fixture.path},
    });
    assert_eq!(
        fixture
            .request(Method::POST, DETAIL, FIRST, disposition.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, settled) = fixture
        .request(Method::POST, DETAIL, NEXT, disposition.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["resolution"]["actor"], NEXT);
    assert_eq!(settled["resolution"]["reason"], disposition["reason"]);
    assert_eq!(
        settled["resolution"]["disposition"],
        disposition["disposition"]
    );

    fixture = fixture.restart();
    assert_eq!(fixture.pass().await.unwrap(), Action::Nothing);
    assert_eq!(fixture.get(LIST, NEXT).await, json!([]));
    assert_eq!(fixture.get(DETAIL, NEXT).await, settled);
    assert_eq!(
        fixture
            .request(Method::POST, DETAIL, NEXT, disposition.clone())
            .await,
        (StatusCode::OK, settled)
    );
    assert_eq!(
        fixture
            .request(
                Method::POST,
                DETAIL,
                NEXT,
                json!({
                    "obligationId":obligation_id, "reason":"Different evidence", "disposition":{"outcome":"removed"},
                })
            )
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(fs::read(&draft).unwrap(), CONTENTS);
    fixture.assert_history(&prior).await;
    let mut fenced_disposition = disposition;
    fenced_disposition["obligationId"] = obligation_id.clone();
    reopen_checkout_cleanup(&fixture, fenced_disposition).await;
}

async fn reopen_checkout_cleanup(fixture: &CleanupFixture, old_disposition: Value) {
    let history = fixture.history().await;
    let owner = Authority::Operator {
        actor: "fixture".into(),
    };
    for command in [Command::Move(Phase::Queued), Command::Cancel] {
        fixture
            .service
            .command(&fixture.row.task.identity().id, &owner, command)
            .await
            .unwrap();
    }
    assert!(matches!(
        fixture.pass().await,
        Err(ServiceError::CheckoutRetained(_))
    ));
    let open = fixture.get(LIST, NEXT).await;
    assert_eq!(open.as_array().unwrap().len(), 1);
    assert_ne!(open[0]["obligationId"], old_disposition["obligationId"]);
    let (status, _) = fixture
        .request(Method::POST, DETAIL, NEXT, old_disposition)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(fixture.get(LIST, NEXT).await, open);
    assert!(fixture.history().await.ends_with(&history));
}

#[tokio::test]
async fn restored_git_proof_settles_checkout_cleanup_to_recoverable_trash() {
    let mut fixture = CleanupFixture::new().await;
    let prior = fixture.history().await;
    fixture.claim(FIRST).await;
    let draft = fixture.path.join("draft.bin");
    fs::write(&draft, CONTENTS).unwrap();
    assert!(matches!(
        fixture.pass().await,
        Err(ServiceError::CheckoutRetained(_))
    ));
    let first = fixture.get(LIST, FIRST).await;
    assert_eq!(first.as_array().unwrap().len(), 1);
    let aside = fixture.home.path().join("saved-draft");
    fs::rename(&draft, &aside).unwrap();
    // An outage leaves the proof and disposition unchanged and keeps the retry alive.
    fixture
        .service
        .forge_until
        .store(now_ms() + 60_000, Ordering::Relaxed);
    assert!(fixture.pass().await.is_err());
    assert_eq!(fixture.get(LIST, FIRST).await, first);
    assert!(fixture.path.is_dir());
    fixture.service.forge_until.store(0, Ordering::Relaxed);

    assert_eq!(fixture.pass().await.unwrap(), Action::Nothing);
    assert_eq!(fixture.get(LIST, FIRST).await, json!([]));
    assert_eq!(
        fixture.get(DETAIL, FIRST).await["resolution"],
        json!({"source":"automatic"})
    );
    assert_eq!(fs::read(aside).unwrap(), CONTENTS);
    assert!(!fixture.path.exists());
    let registered = fixture.service.fixture().checkout;
    assert!(!git(&registered, &["worktree", "list", "--porcelain"]).contains("ns-settled-custody"));
    let storage = fixture.service.storage.work();
    let now = now_ms();
    nucleus_work::prune_trash(storage, now + 59 * 60 * 1000, |_| true).unwrap();
    let trash: Vec<_> = fs::read_dir(storage.path().join(".trash"))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(trash.len(), 1);
    assert!(trash[0].path().join("checkout").is_dir());

    fixture = fixture.restart();
    assert_eq!(
        fixture.service.archive_done(&fixture.row).await.unwrap(),
        Action::Nothing
    );
    assert_eq!(fixture.get(LIST, FIRST).await, json!([]));
    assert_eq!(
        fixture.get(DETAIL, FIRST).await["resolution"],
        json!({"source":"automatic"})
    );
    fixture.assert_history(&prior).await;
}

#[tokio::test]
async fn retiring_a_clean_replacement_cannot_settle_the_original_obligation() {
    let mut fixture = CleanupFixture::new().await;
    let open = fixture.open_dirty().await;
    let aside = fixture.home.path().join("original-checkout");
    fs::rename(&fixture.path, &aside).unwrap();
    let registered = fixture.service.fixture();
    git(&registered.checkout, &["worktree", "prune"]);
    let route = fixture
        .service
        .project_for(fixture.row.task.identity())
        .await
        .unwrap();
    {
        let worktrees = fixture.service.worktrees();
        let checkout = worktrees
            .checkout(
                &registered.checkout,
                REPOSITORY,
                &fixture.row.task.identity().id,
            )
            .unwrap();
        checkout.allocate(&registered.start).unwrap();
        let workspace = checkout.observe_for_retirement().unwrap();
        assert_eq!(workspace, Workspace::Clean(registered.start.clone()));
        assert!(matches!(
            fixture.pass().await,
            Err(ServiceError::CheckoutRetained(_))
        ));
        assert!(fixture.path.is_dir());
        let binding = route
            .thread_binding(&fixture.path, "ns-settled-custody")
            .unwrap();
        assert_eq!(
            fixture
                .service
                .retire_guarded_if_idle(
                    &fixture.row.task,
                    &binding,
                    &checkout,
                    RetireMode::Checkout(workspace, Some(registered.start)),
                )
                .await
                .unwrap(),
            Retirement::Removed
        );
    }
    assert!(!fixture.path.exists());
    assert_eq!(fixture.trash_entries().len(), 1);
    fixture = fixture.restart();
    assert!(matches!(
        fixture.pass().await,
        Err(ServiceError::CheckoutRetained(_))
    ));
    assert_eq!(fixture.get(DETAIL, FIRST).await, open);
    fixture.prune_expired().await;
    assert!(fixture.trash_entries().is_empty());
    assert_eq!(fs::read(aside.join("draft.bin")).unwrap(), CONTENTS);
    assert_eq!(fixture.get(LIST, FIRST).await, json!([open]));
}

#[tokio::test]
async fn finalized_original_survives_expiry_and_settles_once_across_restart() {
    // Interrupt both after the final rename and after the durable proof read.
    for (checkpoint, skip) in [("before-claim", 2), ("cleanup-proof", 0)] {
        let mut fixture = CleanupFixture::new().await;
        let prior = fixture.history().await;
        let open = fixture.open_dirty().await;
        fs::remove_file(fixture.path.join("draft.bin")).unwrap();
        fixture.interrupt_retirement(checkpoint, skip).await;
        assert!(!fixture.path.exists());
        let entries = fixture.trash_entries();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert!(entry.join("checkout").is_dir());
        assert_eq!(
            nucleus_work::trash_cleanup_obligation(entry),
            open["obligationId"].as_i64()
        );
        fixture.prune_expired().await;
        assert_eq!(fixture.trash_entries(), entries);
        assert_eq!(fixture.get(DETAIL, FIRST).await, open);

        fixture = fixture.restart();
        assert!(matches!(
            fixture.pass().await,
            Err(ServiceError::CheckoutRetained(_))
        ));
        change_retirement_dispatch(&fixture.service, DispatchMode::Running).await;
        assert_eq!(fixture.pass().await.unwrap(), Action::Nothing);
        assert_eq!(fixture.trash_entries(), entries);
        assert_eq!(
            fixture.get(DETAIL, FIRST).await["resolution"],
            json!({"source":"automatic"})
        );
        fixture.assert_history(&prior).await;
        fixture.prune_expired().await;
        assert!(fixture.trash_entries().is_empty());

        fixture = fixture.restart();
        fs::create_dir(&fixture.path).unwrap();
        assert_eq!(
            fixture.service.archive_done(&fixture.row).await.unwrap(),
            Action::Nothing
        );
        assert!(fixture.path.is_dir());
        assert!(fixture.trash_entries().is_empty());
        fixture.assert_history(&prior).await;
    }
}

#[tokio::test]
async fn a_staged_original_returns_for_reverification_after_restart() {
    let mut fixture = CleanupFixture::new().await;
    let prior = fixture.history().await;
    let open = fixture.open_dirty().await;
    fs::remove_file(fixture.path.join("draft.bin")).unwrap();
    fixture.interrupt_retirement("before-claim", 1).await;
    assert!(!fixture.path.exists());
    assert!(fixture.trash_entries().iter().any(|entry| {
        entry
            .extension()
            .is_some_and(|extension| extension == "pending")
    }));
    fixture.prune_expired().await;

    fixture = fixture.restart();
    change_retirement_dispatch(&fixture.service, DispatchMode::Running).await;
    assert!(matches!(
        fixture.pass().await,
        Err(ServiceError::CheckoutRetained(_))
    ));
    assert!(fixture.path.join(".git").is_file());
    assert!(fixture.trash_entries().is_empty());
    assert_eq!(fixture.get(DETAIL, FIRST).await, open);
    assert_eq!(fixture.pass().await.unwrap(), Action::Nothing);
    assert_eq!(
        fixture.get(DETAIL, FIRST).await["resolution"],
        json!({"source":"automatic"})
    );
    fixture.assert_history(&prior).await;
}

#[tokio::test]
async fn legacy_opening_preserves_checkout_and_requires_explicit_disposition() {
    let mut fixture = CleanupFixture::new().await;
    let prior = fixture.history().await;
    fixture.claim(FIRST).await;
    let id = &fixture.row.task.identity().id;
    let finding = nucleus_store::CheckoutCleanup {
        checkout: fixture.path.display().to_string(),
        reason: "The checkout contains local changes.".into(),
    };
    assert!(
        fixture
            .service
            .state
            .lock()
            .await
            .store
            .open_checkout_cleanup(id, finding, None, now_ms())
            .unwrap()
    );
    let open = fixture.get(DETAIL, FIRST).await;
    fixture = fixture.restart();
    assert!(matches!(
        fixture.pass().await,
        Err(ServiceError::CheckoutRetained(_))
    ));
    assert_eq!(fixture.get(DETAIL, FIRST).await, open);
    assert!(fixture.path.join(".git").is_file());

    let disposition = json!({
        "obligationId":open["obligationId"], "reason":"Reviewed the checkout and kept it in place",
        "disposition":{"outcome":"retained","location":fixture.path},
    });
    let (status, resolved) = fixture
        .request(Method::POST, DETAIL, FIRST, disposition.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    assert_eq!(resolved["resolution"]["source"], "planner");
    assert_eq!(
        fixture
            .request(Method::POST, DETAIL, FIRST, disposition)
            .await,
        (status, resolved)
    );
    assert_eq!(fixture.pass().await.unwrap(), Action::Nothing);
    assert!(fixture.path.join(".git").is_file());
    fixture.assert_history(&prior).await;
}

#[tokio::test]
async fn an_obsolete_obligations_trash_cannot_settle_the_same_directory_again() {
    let mut fixture = CleanupFixture::new().await;
    let old = fixture.open_dirty().await;
    fs::remove_file(fixture.path.join("draft.bin")).unwrap();
    fixture.interrupt_retirement("cleanup-proof", 0).await;
    let old_trash = fixture.trash_entries()[0].join("checkout");
    fs::rename(&old_trash, &fixture.path).unwrap();
    let (status, _) = fixture
        .request(
            Method::POST,
            DETAIL,
            FIRST,
            json!({
                "obligationId":old["obligationId"], "reason":"Restored the original checkout",
                "disposition":{"outcome":"retained","location":fixture.path},
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let owner = Authority::Operator {
        actor: "fixture".into(),
    };
    for command in [Command::Move(Phase::Queued), Command::Cancel] {
        fixture
            .service
            .command(&fixture.row.task.identity().id, &owner, command)
            .await
            .unwrap();
    }
    change_retirement_dispatch(&fixture.service, DispatchMode::Running).await;
    fs::remove_file(fixture.path.join(".git")).unwrap();
    fs::write(fixture.path.join("draft.bin"), CONTENTS).unwrap();
    assert!(matches!(
        fixture.pass().await,
        Err(ServiceError::CheckoutRetained(_))
    ));
    let new = fixture.get(DETAIL, FIRST).await;
    assert_ne!(new["obligationId"], old["obligationId"]);
    fs::rename(&fixture.path, &old_trash).unwrap();
    fixture = fixture.restart();
    assert!(matches!(
        fixture.pass().await,
        Err(ServiceError::CheckoutRetained(_))
    ));
    assert_eq!(fixture.get(DETAIL, FIRST).await, new);
    assert_eq!(fs::read(old_trash.join("draft.bin")).unwrap(), CONTENTS);
}

#[tokio::test]
async fn new_obligation_notifies_responsible_planner_once_and_logs_once_across_passes_and_restart()
{
    let mut fixture = CleanupFixture::new().await;
    fixture.claim(FIRST).await;
    fs::write(fixture.path.join("draft.bin"), CONTENTS).unwrap();

    let id = fixture.row.task.identity().id.clone();
    let needle = format!("{id}: The task checkout was retained");
    let matching_logs = || {
        crate::diagnostics::TEST_LINES
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains(&needle))
            .count()
    };

    let mut pass_errors = crate::PassErrorLog::default();
    for _ in 0..3 {
        fixture.service.state.lock().await.schedule.wake(
            &id,
            tokio::time::Instant::now(),
            Priority::Closeout,
        );
        let outcomes = fixture.service.pass().await;
        assert!(
            pass_errors.record(&outcomes).is_empty(),
            "checkout cleanup obligations must not repeat via PassErrorLog"
        );
        let error = outcomes
            .unwrap()
            .into_iter()
            .find(|outcome| outcome.task == id)
            .unwrap()
            .result
            .unwrap_err();
        assert!(matches!(error, ServiceError::CheckoutRetained(_)));
    }

    assert_eq!(matching_logs(), 1, "expected exactly one cleanup log line");
    {
        let sent = fixture.notices.lock().unwrap();
        assert_eq!(sent.len(), 1, "expected one planner notice: {sent:?}");
        assert_eq!(sent[0]["threadId"], FIRST);
        let message = sent[0]["text"].as_str().unwrap_or("");
        assert!(message.contains("checkout.cleanup"), "{message}");
        assert!(message.contains("checkout.dispose"), "{message}");
    }

    fixture = fixture.restart();
    for _ in 0..2 {
        assert!(matches!(
            fixture.pass().await,
            Err(ServiceError::CheckoutRetained(_))
        ));
    }

    assert_eq!(
        matching_logs(),
        1,
        "restart and repeat passes must not log a second line for the same obligation"
    );
    assert_eq!(
        fixture.notices.lock().unwrap().len(),
        1,
        "restart and repeat passes must not send a second notice for the same obligation"
    );
}

#[tokio::test]
async fn unclaimed_project_obligation_falls_back_to_operator_attention_and_disposal() {
    let fixture = CleanupFixture::new().await;
    fs::write(fixture.path.join("draft.bin"), CONTENTS).unwrap();
    let id = fixture.row.task.identity().id.clone();
    let needle = format!("{id}: The task checkout was retained");
    let matching_logs = || {
        crate::diagnostics::TEST_LINES
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains(&needle))
            .count()
    };

    for _ in 0..2 {
        assert!(matches!(
            fixture.pass().await,
            Err(ServiceError::CheckoutRetained(_))
        ));
    }

    assert!(
        fixture.notices.lock().unwrap().is_empty(),
        "an unclaimed project has no planner to notify"
    );
    assert_eq!(matching_logs(), 1);

    let (status, list) = fixture
        .request(Method::GET, LIST, OPERATOR, Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
    let obligation_id = list[0]["obligationId"].as_i64().unwrap();

    let (status, next) = fixture
        .request(
            Method::GET,
            &format!("/v1/tasks/{id}/next"),
            OPERATOR,
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{next}");
    assert_eq!(next["attention"], "attention");
    assert_eq!(next["checkoutCleanup"]["obligationId"], obligation_id);

    let (status, detail) = fixture
        .request(
            Method::GET,
            &format!("/v1/tasks/{id}"),
            OPERATOR,
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["attention"], "attention");

    let (status, resolved) = fixture
        .request(
            Method::POST,
            DETAIL,
            OPERATOR,
            json!({
                "obligationId": obligation_id,
                "reason": "Operator removed the synthetic retained checkout",
                "disposition": {"outcome": "removed"}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    assert_eq!(resolved["resolution"]["source"], "operator");

    let (status, list_after) = fixture
        .request(Method::GET, LIST, OPERATOR, Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK, "{list_after}");
    assert_eq!(list_after, json!([]));

    let (status, next_after) = fixture
        .request(
            Method::GET,
            &format!("/v1/tasks/{id}/next"),
            OPERATOR,
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{next_after}");
    assert_eq!(next_after["attention"], "finished");
    assert!(next_after.get("checkoutCleanup").is_none());
}
