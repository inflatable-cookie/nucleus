use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use tower::ServiceExt;

use super::*;

const T3_KEY: [u8; 32] = [38; 32];
const LIST: &str = "/v1/planner/checkout-cleanup";
const DETAIL: &str = "/v1/planner/tasks/settled-custody/checkout-cleanup";
const CLAIM: &str = "/v1/planning/claim";
const FIRST: &str = "cleanup-first";
const NEXT: &str = "cleanup-next";
const CONTENTS: &[u8] = b"unpublished\0\xff\n";

struct CleanupFixture {
    service: Arc<Service>,
    home: tempfile::TempDir,
    servers: Servers,
    row: TaskRow,
    shell: Value,
    path: PathBuf,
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
        let (host, host_server) = native_fixture(move |request| {
            if request["tag"] == "orchestration.getArchivedShellSnapshot" {
                return archive_snapshot_reply(request, 5, &roles);
            }
            assert_eq!(request["tag"], "orchestration.subscribeThread");
            let id = request["payload"]["threadId"].as_str().unwrap();
            assert!(matches!(id, FIRST | NEXT), "unexpected planner {id}");
            json!({"_tag":"Chunk","requestId":request["id"],"values":[
                {"kind":"snapshot","projection":{"thread":{
                    "id":id,"projectId":host_project,"archivedAt":null
                }}},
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
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        actor: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let api = crate::router_with_t3_callers(self.service.clone(), [], Some(T3_KEY));
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:9")
            .header("authorization", format!("Bearer {}", hex::encode(T3_KEY)))
            .header("x-nucleus-t3-caller", actor)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let service = self.service.clone();
        let enrollments = tokio::spawn(async move { service.watch_enrollments().await });
        let response = api.oneshot(request).await.unwrap();
        enrollments.abort();
        assert!(enrollments.await.unwrap_err().is_cancelled());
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
        "obligationId":obligation_id,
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
    reopen_checkout_cleanup(&fixture, disposition).await;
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
    nucleus_work::prune_trash(storage, now + 23 * 60 * 60 * 1000, |_| true).unwrap();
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
