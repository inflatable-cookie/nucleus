use super::*;
use nucleus_core::{Action, Forge, Observed, Phase, Task};
use nucleus_store::{CheckoutCleanup, CheckoutObject};
use std::os::unix::fs::MetadataExt;

const ORIGIN: &str = "alpha-planner";
const DESTINATION: &str = "beta-planner";
const SUCCESSOR: &str = "beta-successor";
const TASK: &str = "cross-project-cleanup";
const LIST: &str = "/v1/planner/checkout-cleanup";

struct CrossProjectCleanup {
    registry: Registry,
    origin_project: String,
    destination_project: String,
    detail: String,
    obligation: i64,
    checkout: PathBuf,
}

impl CrossProjectCleanup {
    async fn new() -> Self {
        let registry = registry().await;
        registry.enroll(ORIGIN).await;
        registry.enroll(DESTINATION).await;
        let (origin_project, destination_project) = planner_projects(&registry).await;
        assert_ne!(origin_project, destination_project);
        claim(&registry, DESTINATION).await;

        let response = caller_request(
            &registry.api,
            Method::POST,
            &format!("/v1/planning/{destination_project}/tasks"),
            ORIGIN,
            json!({"id": TASK, "repository": BETA_REPO, "brief": BRIEF}),
        )
        .await;
        let status = response.status();
        assert_eq!(status, StatusCode::CREATED, "{}", json_body(response).await);
        let row = registry.service.task(TASK).await.unwrap();
        assert_eq!(row.task.identity().origin_thread.as_deref(), Some(ORIGIN));
        let route = registry
            .service
            .project_for(row.task.identity())
            .await
            .unwrap();
        assert_eq!(route.project_id, destination_project);
        let head = git(&route.checkout, &["rev-parse", "HEAD"])
            .parse()
            .unwrap();

        let checkout = registry.home.path().join("retained-checkout");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::write(checkout.join("draft.txt"), "Synthetic draft").unwrap();
        let metadata = checkout.metadata().unwrap();
        let object = CheckoutObject {
            inode: metadata.ino(),
            created: metadata.created().unwrap(),
        };
        let obligation = record_retained_closeout(
            &registry.service,
            &head,
            CheckoutCleanup {
                checkout: checkout.to_str().unwrap().into(),
                reason: "The checkout contains local changes.".into(),
            },
            object,
        )
        .await;
        let reference = row.reference();
        assert!(reference.contains('#'), "{reference}");
        Self {
            registry,
            origin_project,
            destination_project,
            detail: format!(
                "/v1/planner/tasks/{}/checkout-cleanup",
                reference.replace('#', "%23")
            ),
            obligation,
            checkout,
        }
    }

    async fn project_archive(&self, actor: &str, project: &str, verb: &str) {
        let response = caller_request(
            &self.registry.api,
            Method::POST,
            &format!("/v1/planning/{project}/{verb}"),
            actor,
            json!({"reason": "Synthetic cleanup handover"}),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{}",
            json_body(response).await
        );
    }

    async fn archive_origin(&self) {
        self.project_archive(DESTINATION, &self.origin_project, "archive")
            .await;
        assert!(
            self.registry
                .service
                .host
                .planner_routable(ORIGIN)
                .await
                .unwrap()
        );
        let state = self.registry.service.state.lock().await;
        assert_eq!(
            state.registered_planner_project(ORIGIN),
            Some(self.origin_project.as_str())
        );
        assert!(!state.verified_controller(ORIGIN));
        assert!(state.verified_controller(DESTINATION));
    }

    async fn request(
        &self,
        actor: &str,
        method: Method,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let response = caller_request(&self.registry.api, method.clone(), path, actor, body).await;
        let status = response.status();
        let body = json_body(response).await;
        eprintln!("{actor} {method} {path} -> {status} {body}");
        (status, body)
    }

    fn disposition(&self, obligation: i64) -> Value {
        json!({
            "obligationId": obligation,
            "reason": "Inspected and kept the synthetic draft",
            "disposition": {"outcome": "retained", "location": self.checkout},
        })
    }

    async fn assert_visibility(&self, actor: &str, visible: bool) {
        let (list_status, listed) = self.request(actor, Method::GET, LIST, Value::Null).await;
        let (detail_status, detail) = self
            .request(actor, Method::GET, &self.detail, Value::Null)
            .await;
        assert_eq!(list_status, StatusCode::OK);
        if visible {
            assert_eq!(detail_status, StatusCode::OK, "{detail}");
            assert_eq!(detail["obligationId"], self.obligation);
            assert_eq!(detail["checkout"], json!(self.checkout));
            assert!(detail.get("resolution").is_none());
            assert_eq!(listed, json!([detail]));
        } else {
            assert_eq!(listed, json!([]));
            assert_eq!(detail_status, StatusCode::NOT_FOUND);
        }
    }

    async fn assert_disposition(&self, actor: &str, eligible: bool) {
        let service = &self.registry.service;
        let before = service.history(TASK, None, 20).await.unwrap();
        let request = self.disposition(self.obligation);
        let (status, body) = self
            .request(actor, Method::POST, &self.detail, request.clone())
            .await;
        let after = service.history(TASK, None, 20).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(self.checkout.join("draft.txt")).unwrap(),
            "Synthetic draft"
        );
        if eligible {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["obligationId"], self.obligation);
            assert_eq!(
                body["resolution"],
                json!({
                    "source":"planner", "actor": actor, "reason": request["reason"], "disposition": request["disposition"],
                })
            );
            assert_eq!(after[0].content.kind, "checkout_cleanup_resolved");
            let entry: Value = serde_json::from_str(&after[0].content.detail).unwrap();
            assert_eq!(entry["obligationId"], self.obligation);
            assert_eq!(entry["actor"], actor);
            assert_eq!(&after[1..], before);
            assert_eq!(
                self.request(actor, Method::GET, LIST, Value::Null).await,
                (StatusCode::OK, json!([]))
            );
            assert_eq!(
                self.request(actor, Method::GET, &self.detail, Value::Null)
                    .await,
                (StatusCode::OK, body)
            );
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(after, before);
        }
    }
}

async fn record_retained_closeout(
    service: &Service,
    head: &Head,
    cleanup: CheckoutCleanup,
    object: CheckoutObject,
) -> i64 {
    let mut state = service.state.lock().await;
    let admitted = state.store.row(TASK).unwrap().unwrap();
    let (merged, mut observation) = crate::tests::code_task_at_merge(TASK, head);
    let mut stored = serde_json::to_value(merged).unwrap();
    stored["identity"] = json!(admitted.task.identity());
    stored["brief"] = json!(admitted.task.brief());
    stored["pr"]["url"] = json!(format!("https://github.com/{BETA_REPO}/pull/1"));
    let mut task: Task = serde_json::from_value(stored).unwrap();
    observation.forge = Observed::Known(Forge::Merged {
        pr: task.pull_request().unwrap().clone(),
        commit: head.clone(),
    });
    observation.workspace = Observed::Known(Workspace::Dirty);
    assert_eq!(
        task.reconcile(&observation),
        Action::Advance(Phase::Closing)
    );
    let mut merging = event("fixture_merge_observed");
    crate::presentation::note_merge(&mut merging, &observation.forge);
    crate::tests::save_row(&mut state.store, &admitted, &task, &merging).unwrap();

    let closing = state.store.row(TASK).unwrap().unwrap();
    assert!(task.finish_close(&observation));
    let mut closed = event("closed_checkout_retained");
    crate::presentation::note_merge(&mut closed, &observation.forge);
    service
        .commit_with_cleanup(
            &mut state,
            &closing,
            &task,
            &closed,
            None,
            Some((cleanup, object)),
        )
        .unwrap();
    state.store.checkout_cleanup(TASK).unwrap().unwrap().id
}

#[tokio::test]
async fn archived_origin_cannot_read_or_dispose_destination_cleanup() {
    let fixture = CrossProjectCleanup::new().await;
    fixture.archive_origin().await;
    fixture.assert_visibility(ORIGIN, false).await;
    fixture.assert_disposition(ORIGIN, false).await;
}

#[tokio::test]
async fn destination_can_read_cleanup_when_routable_origin_is_ineligible() {
    let fixture = CrossProjectCleanup::new().await;
    fixture.archive_origin().await;
    fixture.assert_visibility(DESTINATION, true).await;
}

#[tokio::test]
async fn destination_can_dispose_cleanup_when_routable_origin_is_ineligible() {
    let fixture = CrossProjectCleanup::new().await;
    fixture.archive_origin().await;
    let blocked = format!(
        "/v1/settings/projects/{}/removal",
        fixture.destination_project
    );
    let preview = json_body(get_as(&fixture.registry.api, &blocked, &BOARD_KEY).await).await;
    assert_eq!(
        preview["checkoutCleanups"][0]["obligationId"],
        fixture.obligation
    );
    let response = post_as(
        &fixture.registry.api,
        &blocked,
        &BOARD_KEY,
        &json!({
            "digest": preview["digest"], "reason": "Retire the synthetic project",
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let (stale, _) = fixture
        .request(
            DESTINATION,
            Method::POST,
            &fixture.detail,
            fixture.disposition(fixture.obligation + 1),
        )
        .await;
    // Exercise the exact obligation independently of the stale attempt.
    fixture.assert_disposition(DESTINATION, true).await;
    assert_eq!(stale, StatusCode::CONFLICT);
    let after = json_body(get_as(&fixture.registry.api, &blocked, &BOARD_KEY).await).await;
    assert_eq!(after["checkoutCleanups"], json!([]));
    assert_ne!(after["digest"], preview["digest"]);
}

#[tokio::test]
async fn eligible_origin_keeps_cleanup_with_active_or_archived_destination() {
    for archived in [false, true] {
        for (actor, eligible) in [(ORIGIN, true), (DESTINATION, false)] {
            let fixture = CrossProjectCleanup::new().await;
            if archived {
                fixture
                    .project_archive(ORIGIN, &fixture.destination_project, "archive")
                    .await;
            }
            fixture.assert_visibility(actor, eligible).await;
            fixture.assert_disposition(actor, eligible).await;
        }
    }
}

#[tokio::test]
async fn unrelated_controller_cannot_reach_cross_project_cleanup() {
    let fixture = CrossProjectCleanup::new().await;
    fixture.archive_origin().await;
    fixture.registry.enroll(SCRATCH_AGENT).await;
    fixture.assert_visibility(SCRATCH_AGENT, false).await;
    fixture.assert_disposition(SCRATCH_AGENT, false).await;
}

#[tokio::test]
async fn restoring_origin_returns_cleanup_to_it() {
    let fixture = CrossProjectCleanup::new().await;
    fixture.archive_origin().await;
    fixture
        .project_archive(DESTINATION, &fixture.origin_project, "restore")
        .await;
    fixture.assert_visibility(DESTINATION, false).await;
    fixture.assert_disposition(DESTINATION, false).await;
    fixture.assert_visibility(ORIGIN, true).await;
    fixture.assert_disposition(ORIGIN, true).await;
}

#[tokio::test]
async fn cleanup_follows_the_claim_of_the_reassigned_repository() {
    let fixture = CrossProjectCleanup::new().await;
    let new_claim = "next-planner";
    fixture.registry.enroll(new_claim).await;
    claim(&fixture.registry, new_claim).await;
    fixture.registry.archived.store(true, Ordering::Relaxed);
    fixture.assert_visibility(DESTINATION, true).await;

    let revision = removal_settings(&fixture.registry).revision;
    let (status, body) = fixture.request(new_claim, Method::POST, "/v1/planner/settings/projects", json!({
        "revision": revision, "reason": "Reassign the synthetic repository",
        "change": {"action": "reassign", "origin": BETA_REPO, "toProject": fixture.origin_project},
    })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["changed"], true);

    let list = fixture.request(DESTINATION, Method::GET, LIST, Value::Null);
    let response = list.await;
    assert_eq!(response, (StatusCode::OK, json!([])));
    fixture.assert_visibility(DESTINATION, false).await;
    fixture.assert_disposition(DESTINATION, false).await;
    fixture.assert_visibility(new_claim, true).await;
    fixture.assert_disposition(new_claim, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_destination_claim_cannot_commit_an_inflight_disposition() {
    let fixture = CrossProjectCleanup::new().await;
    fixture.archive_origin().await;
    fixture.registry.enroll(SUCCESSOR).await;
    let service = &fixture.registry.service;
    let before = service.history(TASK, None, 20).await.unwrap();
    let (started, reading) = tokio::sync::oneshot::channel();
    let (resume, paused) = std::sync::mpsc::channel();
    fixture.registry.notices.lock().unwrap().paused_thread_read =
        Some((DESTINATION, started, paused));

    let api = fixture.registry.api.clone();
    let path = fixture.detail.clone();
    let body = fixture.disposition(fixture.obligation);
    let mut pending =
        tokio::spawn(
            async move { caller_request(&api, Method::POST, &path, DESTINATION, body).await },
        );
    tokio::select! {
        reached = tokio::time::timeout(Duration::from_secs(5), reading) => {
            reached.expect("destination verification started").expect("destination verification paused");
        }
        response = &mut pending => {
            let response = response.unwrap();
            panic!("disposition returned before checking the destination claim: {} {}", response.status(), json_body(response).await);
        }
    }
    claim(&fixture.registry, SUCCESSOR).await;
    resume.send(()).unwrap();
    let response = pending.await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::CONFLICT,
        "{}",
        json_body(response).await
    );
    assert_eq!(service.history(TASK, None, 20).await.unwrap(), before);
    fixture.assert_visibility(DESTINATION, false).await;
    fixture.assert_visibility(SUCCESSOR, true).await;
    fixture.assert_disposition(SUCCESSOR, true).await;
}

#[tokio::test]
async fn other_tasks_obligations_do_not_require_an_explicit_identity() {
    let fixture = CrossProjectCleanup::new().await;
    let response = caller_request(
        &fixture.registry.api,
        Method::POST,
        &format!("/v1/planning/{}/tasks", fixture.destination_project),
        ORIGIN,
        json!({"id": "second-cleanup", "repository": BETA_REPO, "brief": BRIEF}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let _second = {
        let mut state = fixture.registry.service.state.lock().await;
        state
            .store
            .open_checkout_cleanup(
                "second-cleanup",
                CheckoutCleanup {
                    checkout: "/synthetic/second".into(),
                    reason: "Retained files".into(),
                },
                None,
                1,
            )
            .unwrap();
        state
            .store
            .checkout_cleanup("second-cleanup")
            .unwrap()
            .unwrap()
            .id
    };
    let mut disposition = fixture.disposition(fixture.obligation);
    disposition.as_object_mut().unwrap().remove("obligationId");
    let (status, settled) = fixture
        .request(ORIGIN, Method::POST, &fixture.detail, disposition)
        .await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["obligationId"], fixture.obligation);
    assert_eq!(
        fixture
            .request(ORIGIN, Method::GET, LIST, Value::Null)
            .await
            .1
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn operator_can_dispose_only_when_no_responsible_planner_qualifies() {
    let fixture = CrossProjectCleanup::new().await;
    let body = fixture.disposition(fixture.obligation);

    // While ORIGIN qualifies, the operator stays fenced out.
    assert_eq!(
        json_body(get_as(&fixture.registry.api, LIST, &BOARD_KEY).await).await,
        json!([])
    );
    assert_eq!(
        get_as(&fixture.registry.api, &fixture.detail, &BOARD_KEY)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post_as(&fixture.registry.api, &fixture.detail, &BOARD_KEY, &body)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    // Archive origin, mark the destination planner gone, and clear its claim so neither qualifies.
    fixture.archive_origin().await;
    fixture
        .registry
        .notices
        .lock()
        .unwrap()
        .missing_threads
        .insert(DESTINATION.into());
    let revision = removal_settings(&fixture.registry).revision;
    let clear = post_as(
        &fixture.registry.api,
        &format!(
            "/v1/settings/projects/{}/clear-planner",
            fixture.destination_project
        ),
        &BOARD_KEY,
        &json!({"revision": revision}),
    )
    .await;
    assert_eq!(clear.status(), StatusCode::OK, "{}", json_body(clear).await);

    fixture.registry.enroll(SCRATCH_AGENT).await;
    fixture.assert_visibility(SCRATCH_AGENT, false).await;
    fixture.assert_disposition(SCRATCH_AGENT, false).await;
    fixture.assert_visibility(ORIGIN, false).await;
    fixture.assert_disposition(ORIGIN, false).await;

    let list = get_as(&fixture.registry.api, LIST, &BOARD_KEY).await;
    assert_eq!(list.status(), StatusCode::OK);
    let listed = json_body(list).await;
    assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed[0]["obligationId"], fixture.obligation);

    let disposed = post_as(&fixture.registry.api, &fixture.detail, &BOARD_KEY, &body).await;
    assert_eq!(disposed.status(), StatusCode::OK);
    let resolved = json_body(disposed).await;
    assert_eq!(resolved["resolution"]["source"], "operator");
}

async fn register_unclaimed_beta_project(registry: &Registry, project: &str) {
    let snapshot = removal_settings(registry);
    let alpha_path = {
        let state = registry.service.state.lock().await;
        let alpha = state.live_planner_project(ORIGIN).unwrap();
        snapshot.value.projects[alpha].repositories[0].path.clone()
    };
    let beta_path = alpha_path.with_file_name("second");
    let (saved, _) = registry
        .service
        .settings
        .edit(&snapshot.revision, |all: &mut nucleus_store::Projects| {
            all.projects.insert(
                project.into(),
                nucleus_store::ProjectSettings {
                    planner_claim: None,
                    claimed_planner_threads: Vec::new(),
                    name: "Beta Unclaimed".into(),
                    archived: false,
                    archive_event: None,
                    repositories: vec![nucleus_store::RepositorySettings {
                        origin: BETA_REPO.into(),
                        path: beta_path.clone(),
                        base: "trunk".into(),
                        host_project: Some("beta-native".into()),
                        host_project_title: None,
                        planner_threads: Vec::new(),
                    }],
                    require_up_to_date_base: false,
                    pre_merge_check: None,
                    test_temp: nucleus_store::TestTempPlacement::default(),
                    reuse_checkout_folders: false,
                },
            );
            Ok(())
        })
        .unwrap();
    registry.service.state.lock().await.settings.projects = Some(saved.value);
}

#[tokio::test]
async fn active_project_planner_can_dispose_for_project_with_no_planner() {
    let registry = registry().await;
    registry.enroll(ORIGIN).await;
    registry.enroll(SCRATCH_AGENT).await;
    let beta_project = "beta-unclaimed";
    register_unclaimed_beta_project(&registry, beta_project).await;

    let created = post_as(
        &registry.api,
        &format!("/v1/planning/{beta_project}/tasks"),
        &BOARD_KEY,
        &json!({"id": TASK, "repository": BETA_REPO, "brief": BRIEF}),
    )
    .await;
    assert_eq!(
        created.status(),
        StatusCode::CREATED,
        "{}",
        json_body(created).await
    );
    let row = registry.service.task(TASK).await.unwrap();
    let route = registry
        .service
        .project_for(row.task.identity())
        .await
        .unwrap();
    let head = git(&route.checkout, &["rev-parse", "HEAD"])
        .parse()
        .unwrap();
    let checkout = registry.home.path().join("unowned-retained");
    std::fs::create_dir(&checkout).unwrap();
    std::fs::write(checkout.join("draft.txt"), "Synthetic draft").unwrap();
    let metadata = checkout.metadata().unwrap();
    let object = CheckoutObject {
        inode: metadata.ino(),
        created: metadata.created().unwrap(),
    };
    let obligation = record_retained_closeout(
        &registry.service,
        &head,
        CheckoutCleanup {
            checkout: checkout.to_str().unwrap().into(),
            reason: "The checkout contains local changes.".into(),
        },
        object,
    )
    .await;
    let reference = row.reference().replace('#', "%23");
    let detail = format!("/v1/planner/tasks/{reference}/checkout-cleanup");
    let body = json!({
        "obligationId": obligation,
        "reason": "Disposed by active planner on behalf of project with no planner",
        "disposition": {"outcome": "removed"},
    });

    // Scratch agent without an active project cannot inspect or dispose.
    assert_eq!(
        caller_request(&registry.api, Method::GET, LIST, SCRATCH_AGENT, Value::Null)
            .await
            .status(),
        StatusCode::OK
    );
    let scratch_list = json_body(
        caller_request(&registry.api, Method::GET, LIST, SCRATCH_AGENT, Value::Null).await,
    )
    .await;
    assert_eq!(scratch_list, json!([]));
    assert_eq!(
        caller_request(
            &registry.api,
            Method::POST,
            &detail,
            SCRATCH_AGENT,
            body.clone()
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );

    // An active-project planner qualifies as fallback when the task project has no planner.
    let list_res = caller_request(&registry.api, Method::GET, LIST, ORIGIN, Value::Null).await;
    assert_eq!(list_res.status(), StatusCode::OK);
    let list = json_body(list_res).await;
    assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list[0]["obligationId"], obligation);

    let detail_res = caller_request(&registry.api, Method::GET, &detail, ORIGIN, Value::Null).await;
    assert_eq!(detail_res.status(), StatusCode::OK);

    let dispose_res = caller_request(&registry.api, Method::POST, &detail, ORIGIN, body).await;
    assert_eq!(dispose_res.status(), StatusCode::OK);
    let resolved = json_body(dispose_res).await;
    assert_eq!(resolved["resolution"]["source"], "planner");
    assert_eq!(
        json_body(caller_request(&registry.api, Method::GET, LIST, ORIGIN, Value::Null).await)
            .await,
        json!([])
    );
}
