use super::*;

// Set NUCLEUS_UPDATE_WIRE_FIXTURES=1 when deliberately accepting a wire change.
#[tokio::test]
async fn board_wire_fixtures_match_engine_responses() {
    let (_home, service) = registry_fixture(GitHub::new("fixture").expect("client"));
    let task = Task::new(
        Identity {
            id: "wire-task".into(),
            reference: "fixture#1".into(),
            repository: REPOSITORY.into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        },
        "---\nqueue:\n  complexity: low\n---\n# Wire fixture".into(),
        None,
    );
    let mut admitted = at_event("admitted", 1_700_000_000_000);
    admitted.detail = json!({"presentation": [{"kind":"run_started", "instance":"run-1", "role":"worker", "purpose":"Implement", "reviewHead":null}]}).to_string();
    service
        .state
        .lock()
        .await
        .store
        .create_with_facts(
            &task,
            &admitted,
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .expect("create task");
    let api = settings_api(&Arc::new(service));
    for (path, body) in [
        (
            "/v1/planning/fixture-product/lanes/delivery",
            json!({"version":0,"title":"Delivery","aim":"Ship","document":"Steps"}),
        ),
        (
            "/v1/planning/fixture-product/plan",
            json!({"version":0,"lanes":[{"key":"delivery","horizon":"now","doneWhen":"Shipped","statusNote":"Ready"}]}),
        ),
    ] {
        assert_eq!(
            planning::put_as(&api, path, &BOARD_KEY, &body)
                .await
                .status(),
            StatusCode::OK
        );
    }
    for (name, path) in [
        ("rust-list.json", "/v1/tasks"),
        ("rust-detail.json", "/v1/tasks/wire-task"),
        ("rust-history.json", "/v1/tasks/wire-task/history"),
        ("rust-planning.json", "/v1/planning/fixture-product/plan"),
        ("rust-settings.json", "/v1/settings/dispatch"),
    ] {
        let response = get_as(&api, path, &BOARD_KEY).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let actual = json_body(response).await;
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../test/fixtures")
            .join(name);
        if std::env::var_os("NUCLEUS_UPDATE_WIRE_FIXTURES").is_some() {
            std::fs::write(
                &path,
                format!("{}\n", serde_json::to_string_pretty(&actual).unwrap()),
            )
            .expect("write fixture");
        }
        let expected: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
                .expect("fixture JSON");
        assert_eq!(
            actual, expected,
            "{name} drifted; regenerate and review the fixture"
        );
    }
}
