use nucleus_store::{
    TellDelivery, TellState,
    planning::{
        ItemContent, ItemKind, ItemSource, LaneDocument, PromotionCheck, RunwayItemDefinition,
        RunwayItemInput, RunwayItemKind, WriteAt,
    },
};

use super::*;

const PLANNER: &str = "alpha-planner";
const OPERATOR: &str = "fixture-operator";

async fn project(registry: &Registry) -> String {
    registry.enroll(PLANNER).await;
    registry
        .service
        .state
        .lock()
        .await
        .live_planner_project(PLANNER)
        .unwrap()
        .into()
}

fn stamp(actor: &str) -> WriteAt<'_> {
    WriteAt {
        actor,
        at_ms: crate::now_ms(),
    }
}

async fn pending(registry: &Registry) -> TellDelivery {
    registry
        .service
        .state
        .lock()
        .await
        .store
        .next_tell()
        .unwrap()
        .unwrap()
}

async fn assert_superseded(registry: &Registry, row: &TellDelivery) {
    registry
        .service
        .advance_tell_with_clock(row, || row.retry_at.unwrap())
        .await
        .unwrap();
    let batch = registry
        .service
        .state
        .lock()
        .await
        .store
        .tell_batch(&row.id)
        .unwrap();
    assert!(matches!(batch[0].state, TellState::Superseded));
    assert_eq!(batch[0].retry_at, None);
}

/// Occupy a slot for a promoted task and observe its run as working. Returns the run's bearer.
async fn run_promoted(registry: &Registry, id: &str) -> [u8; 32] {
    let row = registry.service.task(id).await.unwrap();
    let mut task = row.task.clone();
    let credential = occupy_slot(&mut task, &"a".repeat(40).parse().unwrap());
    let instance = task.run().unwrap().launch().instance.clone();
    task.reconcile(&Observation {
        host: Observed::Known(Host::Current {
            instance,
            state: RunState::Running,
        }),
        forge: Observed::Known(Forge::Absent),
        workspace: Observed::Unknown,
    });
    let active = registry
        .service
        .save(&row, task, &event("fixture run observed"))
        .await
        .unwrap();
    assert_eq!(active.task.phase(), Phase::Working);
    credential
}

fn stage_brief(lane: &str, report_only: bool) -> String {
    if report_only {
        return format!(
            "---\nqueue:\n  complexity: low\n  lanes: [{lane}]\n  reportOnly: true\n  reportLane: {lane}\n---\n# Stage {lane}"
        );
    }
    format!("---\nqueue:\n  complexity: low\n  lanes: [{lane}]\n---\n# Stage {lane}")
}

/// Plan one lane runway with a phase per lead, and each lead as the stage's brief.
/// Each lead is `(id, report_only)`.
async fn plan_stages(registry: &Registry, project: &str, lane: &str, leads: &[(&str, bool)]) {
    let mut state = registry.service.state.lock().await;
    state
        .store
        .put_lane(
            project,
            lane,
            0,
            LaneDocument {
                title: lane.into(),
                aim: "Deliver the report stages".into(),
                document: "Fixture lane.".into(),
            },
            stamp(PLANNER),
        )
        .unwrap();
    for (lead, report_only) in leads {
        state
            .store
            .add_item_with_author_project(
                project,
                (*lead).into(),
                ItemKind::Lead,
                ItemContent {
                    title: (*lead).into(),
                    body: stage_brief(lane, *report_only),
                    lanes: vec![lane.into()],
                },
                None,
                stamp(PLANNER),
            )
            .unwrap();
    }
    let phases: Vec<RunwayItemInput> = leads
        .iter()
        .map(|(lead, _)| RunwayItemInput {
            id: None,
            definition: RunwayItemDefinition {
                title: (*lead).into(),
                kind: RunwayItemKind::Phase {
                    intent: format!("Finish stage {lead}"),
                },
            },
        })
        .collect();
    state
        .store
        .replace_lane_runway(project, lane, &phases, stamp(PLANNER))
        .unwrap();
    state.store.activate_lane_runway(project, lane).unwrap();
}

/// Promote one stage lead at the store boundary, link its task to the lane's
/// current phase, then start its run. A report-only candidate carries the
/// planning pin, so the stage's report can name it.
async fn admit_stage(
    registry: &Registry,
    project: &str,
    lane: &str,
    lead: &str,
    report_only: bool,
) -> (String, [u8; 32]) {
    let mut state = registry.service.state.lock().await;
    let source = ItemSource {
        project_id: project.into(),
        item_id: lead.into(),
    };
    let body = stage_brief(lane, report_only);
    let id = format!("{lead}-task");
    let identity = nucleus_core::Identity {
        id: id.clone(),
        reference: format!("legacy-{id}#999999"),
        repository: ALPHA_REPO.into(),
        base: "main".into(),
        entry: nucleus_core::Entry::Brief,
        origin_thread: None,
    };
    let head: Head = "a".repeat(40).parse().unwrap();
    let candidate = if report_only {
        Task::new_report_only(
            identity,
            body.clone(),
            project.into(),
            Some((lane.into(), head)),
        )
    } else {
        Task::new(identity, body.clone(), None)
    };
    state
        .store
        .promote_planning_item(
            &source,
            PromotionCheck {
                body: &body,
                version: None,
                source_body: None,
            },
            &candidate,
            &event("admitted"),
            stamp(PLANNER),
            nucleus_store::TaskAdmissionFacts::default(),
        )
        .unwrap();
    state
        .store
        .link_task_to_runway_phase(project, lane, &id)
        .unwrap();
    drop(state);
    let credential = run_promoted(registry, &id).await;
    (id, credential)
}

async fn instance_of(registry: &Registry, task: &str) -> String {
    registry
        .service
        .task(task)
        .await
        .unwrap()
        .task
        .run()
        .unwrap()
        .launch()
        .instance
        .clone()
}

/// Record the worker's delivered report through the core callback, as the route does.
async fn deliver_stage_report(
    registry: &Registry,
    task: &str,
    lane: &str,
    summary: &str,
    credential: &[u8; 32],
) {
    let row = registry.service.task(task).await.unwrap();
    let mut updated = row.task.clone();
    let instance = instance_of(registry, task).await;
    updated
        .record_report(
            &instance,
            credential,
            Report::ReportReady(ReportDelivery {
                artifact: Some(ReportArtifact {
                    key: lane.into(),
                    version: 1,
                    digest: "0".repeat(64),
                }),
                headline: Some(format!("{lane} findings")),
                summary: summary.into(),
                head: None,
            }),
        )
        .unwrap();
    registry
        .service
        .save(&row, updated, &event("stage report delivered"))
        .await
        .unwrap();
}

/// Deliver an ordinary worker's work report through the service callback route.
async fn deliver_work_stage(
    registry: &Registry,
    task: &str,
    url: &str,
    summary: &str,
    credential: &[u8; 32],
) {
    let instance = instance_of(registry, task).await;
    registry
        .service
        .report(
            task,
            &instance,
            credential,
            Report::Work(nucleus_core::WorkReport {
                pull_request: nucleus_core::PullRequest {
                    url: url.into(),
                    head: "a".repeat(40).parse().unwrap(),
                },
                summary: Some(summary.into()),
                code_changed: None,
            }),
        )
        .await
        .unwrap();
}

/// Record a work report the way the engine did before whole reports were kept:
/// the accepted report, with a history event that carries only its summary.
async fn deliver_legacy_work_stage(
    registry: &Registry,
    task: &str,
    url: &str,
    summary: &str,
    credential: &[u8; 32],
) {
    let row = registry.service.task(task).await.unwrap();
    let mut updated = row.task.clone();
    let instance = instance_of(registry, task).await;
    updated
        .record_report(
            &instance,
            credential,
            Report::Work(nucleus_core::WorkReport {
                pull_request: nucleus_core::PullRequest {
                    url: url.into(),
                    head: "a".repeat(40).parse().unwrap(),
                },
                summary: Some(summary.into()),
                code_changed: None,
            }),
        )
        .unwrap();
    let mut audit = event("reported");
    audit.detail = serde_json::json!({ "workerSummary": summary }).to_string();
    registry.service.save(&row, updated, &audit).await.unwrap();
}

/// End the run, observing the pull request when one is given, then let the
/// planner complete the stage with `done`.
async fn finish_work_stage(registry: &Registry, task: &str, observed_pr: Option<(&str, &str)>) {
    let row = registry.service.task(task).await.unwrap();
    let mut updated = row.task.clone();
    let forge = match observed_pr {
        Some((url, head)) => Forge::Open {
            pr: nucleus_core::PullRequest {
                url: url.into(),
                head: head.parse().unwrap(),
            },
            checks: nucleus_core::CheckState::Unknown,
        },
        None => Forge::Absent,
    };
    let observation = Observation {
        host: Observed::Known(Host::Current {
            instance: instance_of(registry, task).await,
            state: RunState::Ended,
        }),
        forge: Observed::Known(forge),
        workspace: Observed::Unknown,
    };
    updated.reconcile(&observation);
    updated
        .command(
            nucleus_core::Command::Done {
                reason: "Stage changes delivered".into(),
            },
            &nucleus_core::Authority::Planner {
                actor: PLANNER.into(),
            },
            &observation,
        )
        .unwrap();
    registry
        .service
        .save(&row, updated, &event("work stage done"))
        .await
        .unwrap();
    registry.service.reconcile_lane_runways().await.unwrap();
}

/// End the run and let the planner accept the delivered report, which finishes the stage.
async fn accept_stage_report(registry: &Registry, task: &str, lane: &str) {
    let row = registry.service.task(task).await.unwrap();
    let mut updated = row.task.clone();
    let observation = Observation {
        host: Observed::Known(Host::Current {
            instance: instance_of(registry, task).await,
            state: RunState::Ended,
        }),
        forge: Observed::Known(Forge::Absent),
        workspace: Observed::Unknown,
    };
    updated.reconcile(&observation);
    updated
        .command(
            nucleus_core::Command::Complete {
                version: row.version,
                artifact: ReportArtifact {
                    key: lane.into(),
                    version: 1,
                    digest: "0".repeat(64),
                },
                reason: "Stage findings accepted".into(),
            },
            &nucleus_core::Authority::Planner {
                actor: PLANNER.into(),
            },
            &observation,
        )
        .unwrap();
    registry
        .service
        .save(&row, updated, &event("stage report accepted"))
        .await
        .unwrap();
    registry.service.reconcile_lane_runways().await.unwrap();
}

/// Mark the lane's current phase done, as the planner does once a stage is settled.
async fn finish_phase(registry: &Registry, project: &str, lane: &str) {
    let mut state = registry.service.state.lock().await;
    state
        .store
        .mark_current_runway_phase_done(project, lane, stamp(PLANNER))
        .unwrap();
    drop(state);
    registry.service.reconcile_lane_runways().await.unwrap();
}

async fn assert_prerequisite_reports(
    registry: &Registry,
    second: &str,
    second_key: &[u8; 32],
    first: &str,
    side: &str,
    side_key: &[u8; 32],
) {
    // Recorded prerequisites may be outside the runway. An undelivered one is
    // eligible but has no report, and overlap with an earlier phase is listed once.
    {
        let mut state = registry.service.state.lock().await;
        let row = state.store.row(second).unwrap().unwrap();
        state
            .store
            .edit_dependencies(
                second,
                row.version,
                nucleus_store::DependencyEdit::BeforeDispatch(&[first.to_owned(), side.to_owned()]),
                &event("dependencies_changed"),
                &mut |_| false,
            )
            .unwrap();
    }
    let instance = instance_of(registry, second).await;
    let missing = post_as(
        &registry.api,
        &format!("/v1/runs/{second}/{instance}/stage-report"),
        second_key,
        &json!({"task": side}),
    )
    .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    deliver_stage_report(registry, side, "side", "Prerequisite findings", side_key).await;
    accept_stage_report(registry, side, "side").await;
    let read = post_as(
        &registry.api,
        &format!("/v1/runs/{second}/{instance}/stage-report"),
        second_key,
        &json!({"task": side}),
    )
    .await;
    assert_eq!(read.status(), StatusCode::OK);
    assert_eq!(
        json_body(read).await["delivery"]["summary"],
        "Prerequisite findings"
    );
    {
        let state = registry.service.state.lock().await;
        let row = state.store.row(second).unwrap().unwrap();
        let references = registry
            .service
            .readable_predecessors(&state, &row.task)
            .unwrap();
        let first_ref = registry
            .service
            .lookup(&state, first)
            .unwrap()
            .reference()
            .into_owned();
        let side_ref = registry
            .service
            .lookup(&state, side)
            .unwrap()
            .reference()
            .into_owned();
        assert_eq!(references.iter().filter(|r| **r == first_ref).count(), 1);
        assert!(references.contains(&side_ref));
    }
}

async fn assert_prompt_report_scope(
    registry: &Registry,
    project: &str,
    second: &str,
    second_key: &[u8; 32],
    first: &str,
    side: &str,
) {
    let (other, other_key) = admit_stage(registry, project, "unrelated", "other", true).await;
    deliver_stage_report(registry, &other, "unrelated", "Other findings", &other_key).await;
    accept_stage_report(registry, &other, "unrelated").await;
    // Leave the earlier phase out of before_dispatch for this prompt.
    {
        let mut state = registry.service.state.lock().await;
        let row = state.store.row(second).unwrap().unwrap();
        state
            .store
            .edit_dependencies(
                second,
                row.version,
                nucleus_store::DependencyEdit::BeforeDispatch(&[side.to_owned()]),
                &event("dependencies_changed"),
                &mut |_| false,
            )
            .unwrap();
    }
    let (text, references) = report_prompt(registry, second, &[first, side, &other]).await;
    let (prerequisites, earlier) = text.split_once("\nEarlier phase reports: ").unwrap();
    assert!(prerequisites.contains(&references[1]));
    assert!(!prerequisites.contains(&references[0]));
    assert!(earlier.contains(&references[0]));
    assert!(!earlier.contains(&references[1]));
    assert!(text.contains("stage-report REF"));
    assert_eq!(text.matches(" stage-report ").count(), 1);
    let instance = instance_of(registry, second).await;
    for reference in &references {
        let lines = text.lines().filter(|line| line.contains(reference));
        assert_eq!(
            lines.count(),
            usize::from(reference != &references[2]),
            "{reference}"
        );
    }
    for (reference, expected) in
        references
            .iter()
            .zip([StatusCode::OK, StatusCode::OK, StatusCode::FORBIDDEN])
    {
        let response = post_as(
            &registry.api,
            &format!("/v1/runs/{second}/{instance}/stage-report"),
            second_key,
            &json!({"task": reference}),
        )
        .await;
        assert_eq!(response.status(), expected, "{reference}");
    }
}

async fn report_prompt(registry: &Registry, caller: &str, ids: &[&str]) -> (String, Vec<String>) {
    let (text, references) = {
        let state = registry.service.state.lock().await;
        let row = state.store.row(caller).unwrap().unwrap();
        let dependencies =
            crate::DependencyStatus::read(&state, &row, &crate::ControllerScope::default())
                .unwrap();
        let readable = registry
            .service
            .readable_predecessors(&state, &row.task)
            .unwrap();
        let references: Vec<_> = ids
            .iter()
            .map(|id| {
                registry
                    .service
                    .lookup(&state, id)
                    .unwrap()
                    .reference()
                    .into_owned()
            })
            .collect();
        let lanes = crate::prompt::LaneContext::default();
        let prompt = crate::prompt::Prompt {
            row: &row,
            target: crate::prompt::LaunchTarget::worker(&row.task, None, None),
            via: &nucleus_core::Launch::Create,
            replaced_thread: None,
            instance: "fixture-run",
            checkout: std::path::Path::new("/fixture/checkout"),
            scratch: std::path::Path::new("/fixture/scratch"),
            test_temp: std::path::Path::new("/fixture/temp"),
            branch: "fixture",
            pr_description: None,
            model: "fixture",
            shared_model: None,
            lanes: &lanes,
            dependencies: &dependencies,
            readable_reports: &readable,
            command: std::path::Path::new("/bin/nucleus"),
            ticket: std::path::Path::new("/fixture/ticket"),
        };
        (prompt.render().text, references)
    };
    (text, references)
}

async fn assert_unresolvable_report_omitted(
    registry: &Registry,
    caller: &str,
    key: &[u8; 32],
    earlier: &str,
    prerequisite: &str,
) {
    // Model a legacy unseeded row whose stored reference is not resolvable.
    let db = rusqlite::Connection::open(
        registry
            .service
            .storage
            .database()
            .path()
            .join("engine.sqlite"),
    )
    .unwrap();
    assert_eq!(
        db.execute("DELETE FROM task_numbers WHERE task_id=?1", [earlier])
            .unwrap(),
        1
    );
    let (text, references) = report_prompt(registry, caller, &[earlier, prerequisite]).await;
    assert_eq!(text.matches(" stage-report ").count(), 1);
    assert!(text.contains("stage-report REF"));
    assert!(!text.lines().any(|line| line.contains(&references[0])));
    assert!(
        text.lines()
            .filter(|line| line.contains(&references[1]))
            .count()
            >= 1
    );
    let instance = instance_of(registry, caller).await;
    for (selector, expected) in [
        (&references[0][..], StatusCode::FORBIDDEN),
        (earlier, StatusCode::OK),
    ] {
        let response = post_as(
            &registry.api,
            &format!("/v1/runs/{caller}/{instance}/stage-report"),
            key,
            &json!({"task": selector}),
        )
        .await;
        assert_eq!(response.status(), expected, "{selector}");
    }
}

#[tokio::test]
async fn stage_report_reads_only_an_earlier_delivered_stage_in_its_own_lane() {
    let (forge, forge_server) = serve_forge(Router::new().route(
        &format!("/repos/{ALPHA_REPO}/branches/main"),
        axum::routing::get(|| async {
            Json(json!({"name":"main","commit":{"sha":"a".repeat(40)}}))
        }),
    ))
    .await;
    let registry = registry_with_forge(BETA_REPO, false, forge).await;
    let project = project(&registry).await;
    let lane = "delivery";
    plan_stages(&registry, &project, lane, &[("one", true), ("two", true)]).await;
    plan_stages(&registry, &project, "side", &[("side", true)]).await;
    plan_stages(&registry, &project, "unrelated", &[("other", true)]).await;

    let (first, first_key) = admit_stage(&registry, &project, lane, "one", true).await;
    deliver_stage_report(
        &registry,
        &first,
        lane,
        "Stage one found the cache race",
        &first_key,
    )
    .await;
    accept_stage_report(&registry, &first, lane).await;
    finish_phase(&registry, &project, lane).await;
    let (second, second_key) = admit_stage(&registry, &project, lane, "two", true).await;
    let (side, side_key) = admit_stage(&registry, &project, "side", "side", true).await;

    let read = post_as(
        &registry.api,
        &format!(
            "/v1/runs/{second}/{}/stage-report",
            instance_of(&registry, &second).await
        ),
        &second_key,
        &json!({"task": first}),
    )
    .await;
    assert_eq!(read.status(), StatusCode::OK);
    let body = json_body(read).await;
    assert_eq!(
        body["delivery"]["summary"],
        "Stage one found the cache race"
    );
    assert_eq!(body["delivery"]["headline"], "delivery findings");
    assert_eq!(body["phase"], "done");

    // Another lane's stage and the caller's own task are outside its runway. The
    // other lane's caller cannot read this lane's stage either.
    for (caller, key, target) in [
        (&second, &second_key, &side),
        (&second, &second_key, &second),
        (&side, &side_key, &first),
    ] {
        let instance = instance_of(&registry, caller).await;
        let refused = post_as(
            &registry.api,
            &format!("/v1/runs/{caller}/{instance}/stage-report"),
            key,
            &json!({"task": target}),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert!(
            json_body(refused).await["error"]
                .as_str()
                .unwrap()
                .contains("not an earlier phase")
        );
    }

    assert_prerequisite_reports(&registry, &second, &second_key, &first, &side, &side_key).await;

    assert_prompt_report_scope(&registry, &project, &second, &second_key, &first, &side).await;
    assert_unresolvable_report_omitted(&registry, &second, &second_key, &first, &side).await;

    let instance = instance_of(&registry, &second).await;
    let unauthorized = post_as(
        &registry.api,
        &format!("/v1/runs/{second}/{instance}/stage-report"),
        &[9; 32],
        &json!({"task": first}),
    )
    .await;
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    forge_server.abort();
    assert!(forge_server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn stage_report_reads_an_ordinary_work_stage_pull_request_and_summary() {
    let (forge, forge_server) = serve_forge(Router::new().route(
        &format!("/repos/{ALPHA_REPO}/branches/main"),
        axum::routing::get(|| async {
            Json(json!({"name":"main","commit":{"sha":"a".repeat(40)}}))
        }),
    ))
    .await;
    let registry = registry_with_forge(BETA_REPO, false, forge).await;
    let project = project(&registry).await;
    let lane = "build";
    plan_stages(
        &registry,
        &project,
        lane,
        &[("compile", false), ("verify", true)],
    )
    .await;

    let url = format!("https://github.com/{ALPHA_REPO}/pull/7");
    let (first, first_key) = admit_stage(&registry, &project, lane, "compile", false).await;
    deliver_work_stage(
        &registry,
        &first,
        &url,
        "Stage compile changed the cache",
        &first_key,
    )
    .await;
    finish_work_stage(&registry, &first, Some((&url, &"a".repeat(40)))).await;
    finish_phase(&registry, &project, lane).await;
    let (second, second_key) = admit_stage(&registry, &project, lane, "verify", true).await;

    let read = post_as(
        &registry.api,
        &format!(
            "/v1/runs/{second}/{}/stage-report",
            instance_of(&registry, &second).await
        ),
        &second_key,
        &json!({"task": first}),
    )
    .await;
    assert_eq!(read.status(), StatusCode::OK);
    let body = json_body(read).await;
    assert_eq!(body["phase"], "done");
    assert_eq!(body["delivery"]["kind"], "work");
    assert_eq!(body["delivery"]["url"], url);
    assert_eq!(body["delivery"]["head"], "a".repeat(40));
    assert_eq!(
        body["delivery"]["summary"],
        "Stage compile changed the cache"
    );
    forge_server.abort();
    assert!(forge_server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn stage_report_reads_a_work_stage_done_without_an_observed_pull_request() {
    let (forge, forge_server) = serve_forge(Router::new().route(
        &format!("/repos/{ALPHA_REPO}/branches/main"),
        axum::routing::get(|| async {
            Json(json!({"name":"main","commit":{"sha":"a".repeat(40)}}))
        }),
    ))
    .await;
    let registry = registry_with_forge(BETA_REPO, false, forge).await;
    let project = project(&registry).await;
    let lane = "build";
    plan_stages(
        &registry,
        &project,
        lane,
        &[("compile", false), ("verify", true)],
    )
    .await;

    let url = format!("https://github.com/{ALPHA_REPO}/pull/8");
    let summary = "Stage compile reported without a visible pull request";
    let (first, first_key) = admit_stage(&registry, &project, lane, "compile", false).await;
    deliver_work_stage(&registry, &first, &url, summary, &first_key).await;
    // The forge shows no open pull request at closeout, and the planner completes the stage.
    finish_work_stage(&registry, &first, None).await;
    let finished = registry.service.task(&first).await.unwrap();
    assert_eq!(finished.task.phase(), nucleus_core::Phase::Done);
    assert!(finished.task.pull_request().is_none());
    finish_phase(&registry, &project, lane).await;
    let (second, second_key) = admit_stage(&registry, &project, lane, "verify", true).await;

    // The role prompt names the delivered predecessor, which the store lookup found.
    let verify = registry.service.task(&second).await.unwrap();
    let predecessors = {
        let state = registry.service.state.lock().await;
        registry
            .service
            .readable_predecessors(&state, &verify.task)
            .unwrap()
    };
    assert_eq!(predecessors, vec![finished.reference().into_owned()]);

    let read = post_as(
        &registry.api,
        &format!(
            "/v1/runs/{second}/{}/stage-report",
            instance_of(&registry, &second).await
        ),
        &second_key,
        &json!({"task": first}),
    )
    .await;
    assert_eq!(read.status(), StatusCode::OK);
    let body = json_body(read).await;
    assert_eq!(body["phase"], "done");
    assert_eq!(body["delivery"]["kind"], "work");
    assert_eq!(body["delivery"]["url"], url);
    assert_eq!(body["delivery"]["head"], "a".repeat(40));
    assert_eq!(body["delivery"]["summary"], summary);
    forge_server.abort();
    assert!(forge_server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn stage_report_reads_a_work_stage_reported_before_whole_reports_were_kept() {
    let (forge, forge_server) = serve_forge(Router::new().route(
        &format!("/repos/{ALPHA_REPO}/branches/main"),
        axum::routing::get(|| async {
            Json(json!({"name":"main","commit":{"sha":"a".repeat(40)}}))
        }),
    ))
    .await;
    let registry = registry_with_forge(BETA_REPO, false, forge).await;
    let project = project(&registry).await;
    let lane = "build";
    plan_stages(
        &registry,
        &project,
        lane,
        &[("compile", false), ("verify", true)],
    )
    .await;

    let url = format!("https://github.com/{ALPHA_REPO}/pull/9");
    let summary = "Stage compile reported before whole reports were kept";
    let (first, first_key) = admit_stage(&registry, &project, lane, "compile", false).await;
    deliver_legacy_work_stage(&registry, &first, &url, summary, &first_key).await;
    // The observed head differs from anything the legacy report recorded, so the
    // read must not borrow it.
    finish_work_stage(&registry, &first, Some((&url, &"b".repeat(40)))).await;
    let finished = registry.service.task(&first).await.unwrap();
    finish_phase(&registry, &project, lane).await;
    let (second, second_key) = admit_stage(&registry, &project, lane, "verify", true).await;

    let verify = registry.service.task(&second).await.unwrap();
    let predecessors = {
        let state = registry.service.state.lock().await;
        registry
            .service
            .readable_predecessors(&state, &verify.task)
            .unwrap()
    };
    assert_eq!(predecessors, vec![finished.reference().into_owned()]);

    let read = post_as(
        &registry.api,
        &format!(
            "/v1/runs/{second}/{}/stage-report",
            instance_of(&registry, &second).await
        ),
        &second_key,
        &json!({"task": first}),
    )
    .await;
    assert_eq!(read.status(), StatusCode::OK);
    let body = json_body(read).await;
    assert_eq!(body["phase"], "done");
    assert_eq!(body["delivery"]["kind"], "work");
    assert_eq!(body["delivery"]["url"], url);
    assert!(body["delivery"]["head"].is_null());
    assert_eq!(body["delivery"]["summary"], summary);
    forge_server.abort();
    assert!(forge_server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn stage_report_reads_a_legacy_work_stage_closed_without_an_observed_pull_request() {
    let (forge, forge_server) = serve_forge(Router::new().route(
        &format!("/repos/{ALPHA_REPO}/branches/main"),
        axum::routing::get(|| async {
            Json(json!({"name":"main","commit":{"sha":"a".repeat(40)}}))
        }),
    ))
    .await;
    let registry = registry_with_forge(BETA_REPO, false, forge).await;
    let project = project(&registry).await;
    let lane = "build";
    plan_stages(
        &registry,
        &project,
        lane,
        &[("compile", false), ("verify", true)],
    )
    .await;

    let url = format!("https://github.com/{ALPHA_REPO}/pull/10");
    let summary = "Legacy stage compile closed without a visible pull request";
    let (first, first_key) = admit_stage(&registry, &project, lane, "compile", false).await;
    deliver_legacy_work_stage(&registry, &first, &url, summary, &first_key).await;
    finish_work_stage(&registry, &first, None).await;
    let finished = registry.service.task(&first).await.unwrap();
    assert!(finished.task.pull_request().is_none());
    finish_phase(&registry, &project, lane).await;
    let (second, second_key) = admit_stage(&registry, &project, lane, "verify", true).await;

    let verify = registry.service.task(&second).await.unwrap();
    let predecessors = {
        let state = registry.service.state.lock().await;
        registry
            .service
            .readable_predecessors(&state, &verify.task)
            .unwrap()
    };
    assert_eq!(predecessors, vec![finished.reference().into_owned()]);

    let read = post_as(
        &registry.api,
        &format!(
            "/v1/runs/{second}/{}/stage-report",
            instance_of(&registry, &second).await
        ),
        &second_key,
        &json!({"task": first}),
    )
    .await;
    assert_eq!(read.status(), StatusCode::OK);
    let body = json_body(read).await;
    assert_eq!(body["delivery"]["kind"], "work");
    assert_eq!(body["delivery"]["url"], url);
    assert!(body["delivery"]["head"].is_null());
    assert_eq!(body["delivery"]["summary"], summary);
    forge_server.abort();
    assert!(forge_server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn stage_report_names_the_reported_head_not_a_later_observed_head() {
    let (forge, forge_server) = serve_forge(Router::new().route(
        &format!("/repos/{ALPHA_REPO}/branches/main"),
        axum::routing::get(|| async {
            Json(json!({"name":"main","commit":{"sha":"a".repeat(40)}}))
        }),
    ))
    .await;
    let registry = registry_with_forge(BETA_REPO, false, forge).await;
    let project = project(&registry).await;
    let lane = "build";
    plan_stages(
        &registry,
        &project,
        lane,
        &[("compile", false), ("verify", true)],
    )
    .await;

    let url = format!("https://github.com/{ALPHA_REPO}/pull/11");
    let summary = "Stage compile reported at one head and observed at another";
    let (first, first_key) = admit_stage(&registry, &project, lane, "compile", false).await;
    deliver_work_stage(&registry, &first, &url, summary, &first_key).await;
    // The forge later shows the pull request at a different head.
    finish_work_stage(&registry, &first, Some((&url, &"b".repeat(40)))).await;
    let finished = registry.service.task(&first).await.unwrap();
    assert_eq!(
        String::from(finished.task.pull_request().unwrap().head.clone()),
        "b".repeat(40)
    );
    finish_phase(&registry, &project, lane).await;
    let (second, second_key) = admit_stage(&registry, &project, lane, "verify", true).await;

    let read = post_as(
        &registry.api,
        &format!(
            "/v1/runs/{second}/{}/stage-report",
            instance_of(&registry, &second).await
        ),
        &second_key,
        &json!({"task": first}),
    )
    .await;
    assert_eq!(read.status(), StatusCode::OK);
    let body = json_body(read).await;
    assert_eq!(body["delivery"]["head"], "a".repeat(40));
    assert_eq!(body["delivery"]["url"], url);
    forge_server.abort();
    assert!(forge_server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn runway_uses_the_planner_delivery_and_includes_the_published_head() {
    let (forge, forge_server) = serve_forge(Router::new().route(
        &format!("/repos/{ALPHA_REPO}/branches/main"),
        axum::routing::get(|| async {
            Json(json!({"name":"main","commit":{"sha":"d".repeat(40)}}))
        }),
    ))
    .await;
    let registry = registry_with_forge(BETA_REPO, false, forge).await;
    let project = project(&registry).await;
    let lane = "runway";
    let path = format!("/v1/planning/{project}/lanes/{lane}");
    let edit = json!({"version":0,"title":"Fixture runway","aim":"Ship the change","document":"Fixture lane.",
        "runway":[{"type":"phase","title":"Build","intent":"Ship a slice"}]});
    assert_eq!(
        crate::web::tests::planning::put_as(&registry.api, &path, &BOARD_KEY, &edit)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        caller_request(
            &registry.api,
            Method::POST,
            &format!("{path}/runway/resume"),
            PLANNER,
            json!({})
        )
        .await
        .status(),
        StatusCode::OK
    );
    registry.service.reconcile_lane_runways().await.unwrap();
    let own = pending(&registry).await;
    assert_superseded(&registry, &own).await;
    assert!(registry.notices.lock().unwrap().sends.is_empty());

    let admission = caller_request(
        &registry.api,
        Method::POST,
        &format!("/v1/planning/{project}/tasks"),
        PLANNER,
        json!({"id":"runway-job", "lane":lane, "brief":BRIEF}),
    )
    .await;
    assert_eq!(admission.status(), StatusCode::CREATED);
    let before = registry.service.task("runway-job").await.unwrap();
    let mut task = before.task.clone();
    task.command(
        Command::Done {
            reason: "Verified".into(),
        },
        &Authority::Operator {
            actor: OPERATOR.into(),
        },
        &Observation {
            host: Observed::Unknown,
            forge: Observed::Unknown,
            workspace: Observed::Unknown,
        },
    )
    .unwrap();
    registry
        .service
        .save(&before, task, &event("done_without_pr"))
        .await
        .unwrap();
    registry.service.reconcile_lane_runways().await.unwrap();
    let wake = pending(&registry).await;
    let due = wake.retry_at.unwrap();
    registry
        .service
        .advance_tell_with_clock(&wake, || due - 1)
        .await
        .unwrap();
    assert!(registry.notices.lock().unwrap().sends.is_empty());
    registry
        .service
        .advance_tell_with_clock(&wake, || due)
        .await
        .unwrap();
    registry
        .service
        .advance_tell_with_clock(&wake, || due)
        .await
        .unwrap();
    {
        let notices = registry.notices.lock().unwrap();
        assert_eq!(notices.sends.len(), 1);
        assert_eq!(notices.sends[0]["threadId"], PLANNER);
        let digest = notices.sends[0]["text"].as_str().unwrap();
        assert!(digest.contains("Build · Ship a slice"));
        assert!(digest.contains("· done"));
        assert!(digest.contains(&format!("{ALPHA_REPO} main {}", "d".repeat(40))));
    }
    forge_server.abort();
    assert!(forge_server.await.unwrap_err().is_cancelled());
}
