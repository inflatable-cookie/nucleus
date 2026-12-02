use nucleus_store::Projects;

use super::*;

const DESTINATION: &str = "/v1/planning/product";

async fn registered_destination(single: bool) -> (Registry, PathBuf) {
    configure_registered_destination(registry_with_options(BETA_REPO, true).await, single).await
}

async fn configure_registered_destination(registry: Registry, single: bool) -> (Registry, PathBuf) {
    let service = &registry.service;
    let root = |id| PathBuf::from(service.host.cached_project(id).unwrap().root);
    let alpha = root("alpha-native");
    let beta = root("beta-native");
    let scratch = root("scratch-native");
    let before = service.settings.read::<Projects>().unwrap();
    let (saved, _) = service
        .settings
        .edit(&before.revision, |all: &mut Projects| {
            let product = all.projects.get_mut("product").unwrap();
            product.repositories[0].path.clone_from(&alpha);
            product.repositories[1].path.clone_from(&beta);
            product.repositories[1].base = "trunk".into();
            if single {
                let mut foreign = product.clone();
                foreign.name = "Foreign project".into();
                foreign.repositories.truncate(1);
                product.repositories.remove(0);
                all.projects.insert("foreign".into(), foreign);
            }
            Ok(())
        })
        .unwrap();
    service.state.lock().await.settings.projects = Some(saved.value);
    service.host.fixture_project_shell(
        &json!({"projects": [
            t3_project("alpha-native", &alpha, Some(&format!("github.com/{ALPHA_REPO}")), &Value::Null),
            t3_project("beta-native", &beta, Some(BETA_KEY), &Value::Null),
            {"id":"scratch-native", "workspaceRoot":scratch}
        ], "threads":[]}),
        "fixture-acp",
    );
    (registry, beta)
}

async fn assert_destination_binding(registry: &Registry, task_id: &str, origin: &str) {
    let service = &registry.service;
    let saved = service.settings.read::<Projects>().unwrap().value;
    let project = &saved.projects["product"];
    let repo = project
        .repositories
        .iter()
        .find(|repo| repo.origin == BETA_REPO)
        .unwrap();
    assert_eq!(repo.host_project.as_deref(), Some("beta-native"));
    assert!(
        project
            .repositories
            .iter()
            .all(|repo| repo.planner_threads.is_empty())
    );
    assert!(project.planner_claim.is_none());
    assert!(project.claimed_planner_threads.is_empty());
    let row = service.task(task_id).await.unwrap();
    let identity = row.task.identity();
    assert_eq!(identity.repository, BETA_REPO);
    assert_eq!(identity.base, "trunk");
    assert_eq!(identity.origin_thread.as_deref(), Some(origin));
    assert_eq!(
        service.project_for(identity).await.unwrap().project_id,
        "product"
    );
    {
        let state = service.state.lock().await;
        assert_eq!(
            state
                .enrolled_planners
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [origin]
        );
        assert!(state.planner_candidates_for("product").is_empty());
    }
    assert!(service.take_enrollment().await.is_none());

    service
        .command(
            task_id,
            &Authority::Operator {
                actor: "fixture".into(),
            },
            Command::Cancel,
        )
        .await
        .unwrap();
    service
        .notify_completion(&service.task(task_id).await.unwrap())
        .await
        .unwrap();
    let notices = registry.notices.lock().unwrap();
    assert!(notices.launches.is_empty());
    assert_eq!(notices.sends.len(), 1);
    assert_eq!(notices.sends[0]["threadId"], origin);
}

#[tokio::test]
async fn foreign_planner_admits_to_a_single_registered_repository_with_no_planner() {
    let (registry, _) = registered_destination(true).await;
    registry.enroll("alpha-planner").await;
    let response = caller_request(
        &registry.api,
        Method::POST,
        &format!("{DESTINATION}/tasks"),
        "alpha-planner",
        json!({"id":"foreign-dispatch", "brief":BRIEF}),
    )
    .await;
    let status = response.status();
    assert_eq!(status, StatusCode::CREATED, "{}", json_body(response).await);
    assert_destination_binding(&registry, "foreign-dispatch", "alpha-planner").await;
}

#[tokio::test]
async fn lane_backed_admission_checks_the_published_pin_before_binding() {
    let published = Arc::new(SyncMutex::new(None::<Head>));
    let tip = Arc::clone(&published);
    let (forge, server) = crate::tests::serve_forge(Router::new().route(
        "/repos/example/second/branches/trunk",
        axum::routing::get(move || async move {
            axum::Json(json!({"name":"trunk", "commit":{"sha":*tip.lock().unwrap()}}))
        }),
    ))
    .await;
    let _forge = NativeServer(server);
    let (registry, beta) =
        configure_registered_destination(registry_with_forge(BETA_REPO, true, forge).await, true)
            .await;
    let head: Head = git(&beta, &["rev-parse", "HEAD"]).parse().unwrap();
    *published.lock().unwrap() = Some(head.clone());
    registry.enroll(SCRATCH_AGENT).await;
    let lane = caller_request(
        &registry.api,
        Method::PUT,
        &format!("{DESTINATION}/lanes/qa"),
        SCRATCH_AGENT,
        json!({"version":0, "title":"QA", "aim":"Qualify the pin", "document":"Fixture"}),
    )
    .await;
    assert_eq!(lane.status(), StatusCode::OK);
    let tasks = format!("{DESTINATION}/tasks");
    let brief = "---\nqueue:\n  complexity: low\n  reportOnly: true\n  lanes: [qa]\n---\nReview the fixture.";
    let admit = |pin| {
        caller_request(
            &registry.api,
            Method::POST,
            &tasks,
            SCRATCH_AGENT,
            json!({"id":"pinned-report", "brief":brief, "planningCommit":pin}),
        )
    };
    let different: Head = "a".repeat(40).parse().unwrap();
    assert_eq!(admit(different).await.status(), StatusCode::BAD_REQUEST);
    let before = registry.service.settings.read::<Projects>().unwrap().value;
    assert!(
        before.projects["product"].repositories[0]
            .host_project
            .is_none()
    );
    let created = admit(head.clone()).await;
    let status = created.status();
    assert_eq!(status, StatusCode::CREATED, "{}", json_body(created).await);
    let row = registry.service.task("pinned-report").await.unwrap();
    assert_eq!(
        row.task.report_task().unwrap().planning_base.as_ref(),
        Some(&head)
    );
}

#[tokio::test]
async fn scratch_planner_promotes_a_papercut_to_the_selected_unbound_repository() {
    let (registry, _) = registered_destination(false).await;
    registry.enroll(SCRATCH_AGENT).await;
    let items = format!("{DESTINATION}/items");
    let item = json_body(
        caller_request(
            &registry.api,
            Method::POST,
            &items,
            SCRATCH_AGENT,
            json!({"kind":"papercut", "title":"Fixture", "body":"Synthetic papercut."}),
        )
        .await,
    )
    .await;
    let promote = format!("{items}/{}/promote", item["id"].as_str().unwrap());
    let request = |body| caller_request(&registry.api, Method::POST, &promote, SCRATCH_AGENT, body);
    let ambiguous = request(json!({"complexity":"low"})).await;
    assert_eq!(ambiguous.status(), StatusCode::BAD_REQUEST);
    assert!(
        json_body(ambiguous).await["error"]
            .as_str()
            .unwrap()
            .contains("--repository OWNER/REPO")
    );
    let created = request(json!({"repository":BETA_REPO, "complexity":"low"})).await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = json_body(created).await;
    let retry = request(json!({})).await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(json_body(retry).await["identity"], created["identity"]);
    assert_destination_binding(
        &registry,
        created["identity"]["id"].as_str().unwrap(),
        SCRATCH_AGENT,
    )
    .await;
    let saved = registry.service.settings.read::<Projects>().unwrap().value;
    assert!(
        saved.projects["product"].repositories[0]
            .host_project
            .is_none()
    );
}

#[tokio::test]
async fn admission_refuses_a_t3_match_with_a_different_git_origin() {
    let (registry, beta) = registered_destination(true).await;
    registry.enroll(SCRATCH_AGENT).await;
    git(
        &beta,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            "git@github.com:example/wrong.git",
        ],
    );
    let response = caller_request(
        &registry.api,
        Method::POST,
        &format!("{DESTINATION}/tasks"),
        SCRATCH_AGENT,
        json!({"id":"wrong-origin", "brief":BRIEF}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        json_body(response).await["error"]
            .as_str()
            .unwrap()
            .contains("fetch and push origin")
    );
    assert!(registry.service.task("wrong-origin").await.is_err());
    let saved = registry.service.settings.read::<Projects>().unwrap().value;
    assert!(
        saved.projects["product"].repositories[0]
            .host_project
            .is_none()
    );
}

#[tokio::test]
async fn a_binding_to_a_different_t3_project_during_admission_refuses_the_task() {
    let (registry, beta) = registered_destination(true).await;
    registry.enroll(SCRATCH_AGENT).await;
    let service = &registry.service;
    let gate = crate::project::git_gate::install(service.git.0.clone());
    let api = registry.api.clone();
    let request = tokio::spawn(async move {
        caller_request(
            &api,
            Method::POST,
            &format!("{DESTINATION}/tasks"),
            SCRATCH_AGENT,
            json!({"id":"stale-route", "brief":BRIEF}),
        )
        .await
    });
    super::super::planning::wait_for_git(&gate, 1).await;
    service.host.fixture_project_shell(
        &json!({"projects":[t3_project("other-native", &beta, Some(BETA_KEY), &Value::Null)], "threads":[]}),
        "fixture-acp",
    );
    {
        let _projects = service.project_writes.write().await;
        let mut state = service.state.lock().await;
        let before = service.settings.read::<Projects>().unwrap();
        service
            .publish_projects(
                &mut state,
                &before.revision,
                "fixture",
                "Concurrent binding",
                |all| {
                    all.projects.get_mut("product").unwrap().repositories[0].host_project =
                        Some("other-native".into());
                    Ok(())
                },
            )
            .unwrap();
    }
    gate.release();
    assert_eq!(request.await.unwrap().status(), StatusCode::CONFLICT);
    assert!(service.task("stale-route").await.is_err());
    let saved = service.settings.read::<Projects>().unwrap().value;
    assert_eq!(
        saved.projects["product"].repositories[0]
            .host_project
            .as_deref(),
        Some("other-native")
    );
}
