use nucleus_store::{
    TellDelivery, TellState,
    planning::{
        AssessmentOutcome, ItemContent, ItemKind, ItemSource, LaneDocument, PromotionCheck,
        SequenceAssessment, SequenceAssessmentInput, SequenceFence, SequencePromotion,
        SequencePromotionProof, WriteAt,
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

fn stage(lane: &str) -> Value {
    json!({"id":lane,"type":"stage","title":lane,"leads":[{"leadId":lane}]})
}

fn checkpoint(lane: &str) -> Value {
    json!({"id":format!("{lane}-review"),"type":"checkpoint","kind":"operator_review","title":"Review"})
}

async fn plan(registry: &Registry, project: &str, lane: &str, steps: Value, brief: &str) {
    let mut state = registry.service.state.lock().await;
    state
        .store
        .put_lane(
            project,
            lane,
            0,
            LaneDocument {
                title: lane.into(),
                aim: "Deliver the stage".into(),
                document: String::new(),
            },
            stamp(PLANNER),
        )
        .unwrap();
    if !brief.is_empty() {
        state
            .store
            .add_item_with_author_project(
                project,
                lane.into(),
                ItemKind::Lead,
                ItemContent {
                    title: lane.into(),
                    body: brief.into(),
                    lanes: vec![lane.into()],
                },
                None,
                stamp(PLANNER),
            )
            .unwrap();
    }
    state
        .store
        .set_lane_sequence(
            project,
            lane,
            0,
            serde_json::from_value(steps).unwrap(),
            "Plan the lane",
            stamp(PLANNER),
        )
        .unwrap();
}

async fn authorize(registry: &Registry, project: &str, lane: &str, input: Value, actor: &str) {
    let path = format!("/v1/planning/{project}/lanes/{lane}/sequence/authorizations");
    let response = if actor == OPERATOR {
        post_as(&registry.api, &path, &BOARD_KEY, &input).await
    } else {
        caller_request(&registry.api, Method::POST, &path, actor, input).await
    };
    assert_eq!(response.status(), StatusCode::OK);
    registry.service.reconcile_lane_sequences().await.unwrap();
}

async fn assess(
    registry: &Registry,
    project: &str,
    lane: &str,
    outcome: AssessmentOutcome,
) -> SequenceAssessment {
    let mut state = registry.service.state.lock().await;
    let sequence = state.store.lane_sequence(project, lane).unwrap();
    let source = ItemSource {
        project_id: project.into(),
        item_id: lane.into(),
    };
    state
        .store
        .assess_sequence_lead(
            &source,
            lane,
            ALPHA_REPO,
            SequenceAssessmentInput {
                fence: SequenceFence {
                    revision: sequence.revision,
                    step_id: lane.into(),
                    authorization_id: sequence.authorization.unwrap().id,
                },
                item_version: sequence.lead_versions[lane],
                repository: None,
                head: "a".repeat(40).parse().unwrap(),
                outcome,
                reason: "Review live main".into(),
                repaired_brief: None,
            },
            stamp(PLANNER),
        )
        .unwrap()
}

async fn promote(
    registry: &Registry,
    project: &str,
    lane: &str,
    assessment: &SequenceAssessment,
) -> Response {
    caller_request(
        &registry.api,
        Method::POST,
        &format!("/v1/planning/{project}/items/{lane}/promote"),
        PLANNER,
        json!({"sequence":{"lane":lane,"fence":assessment.fence,"assessmentId":assessment.id}}),
    )
    .await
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

async fn start_task(registry: &Registry, response: Response) -> String {
    let status = response.status();
    let promoted = json_body(response).await;
    assert_eq!(status, StatusCode::CREATED, "{promoted}");
    let id = promoted["identity"]["id"].as_str().unwrap().to_owned();
    run_promoted(registry, &id).await;
    id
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

#[tokio::test]
async fn same_turn_lane_changes_produce_no_notices_for_running_steps() {
    let (forge, forge_server) = serve_forge(Router::new().route(
        &format!("/repos/{ALPHA_REPO}/branches/main"),
        axum::routing::get(|| async {
            Json(json!({"name":"main","commit":{"sha":"a".repeat(40)}}))
        }),
    ))
    .await;
    let registry = registry_with_forge(BETA_REPO, false, forge).await;
    let project = project(&registry).await;

    clear_checkpoint_and_start_tooling(&registry, &project).await;
    fix_brief_and_start_polish(&registry, &project).await;
    let state = registry.service.state.lock().await;
    assert!(state.store.next_tell().unwrap().is_none());
    assert!(
        state
            .store
            .pending_lane_wakeups(&project)
            .unwrap()
            .is_empty()
    );
    assert!(registry.notices.lock().unwrap().sends.is_empty());
    forge_server.abort();
    assert!(forge_server.await.unwrap_err().is_cancelled());
}

async fn clear_checkpoint_and_start_tooling(registry: &Registry, project: &str) {
    let tooling = "shared-tooling";
    plan(
        registry,
        project,
        tooling,
        json!([checkpoint(tooling), stage(tooling)]),
        BRIEF,
    )
    .await;
    authorize(registry, project, tooling, json!({"revision":1}), OPERATOR).await;
    let reached = pending(registry).await;
    authorize(
        registry,
        project,
        tooling,
        json!({
            "revision":1,"startStepId":format!("{tooling}-review"),"relayed":"Checkpoint approved",
        }),
        PLANNER,
    )
    .await;
    let ready = pending(registry).await;
    assert_eq!(ready.sender, PLANNER);
    let assessment = assess(registry, project, tooling, AssessmentOutcome::Ready).await;
    start_task(
        registry,
        promote(registry, project, tooling, &assessment).await,
    )
    .await;
    assert_superseded(registry, &reached).await;
    assert_superseded(registry, &ready).await;

    // Older stores can still contain an open, queued checkpoint after its grant.
    let db = rusqlite::Connection::open(
        registry
            .service
            .storage
            .database()
            .path()
            .join("engine.sqlite"),
    )
    .unwrap();
    db.execute(
        "UPDATE lane_step_wakeups SET settled_at=NULL WHERE id=?1",
        [&reached.id],
    )
    .unwrap();
    db.execute(
        "UPDATE project_tell_deliveries SET state=json_quote('Pending'),retry_at=?1 WHERE id=?2",
        rusqlite::params![reached.retry_at, reached.id],
    )
    .unwrap();
    drop(db);
    assert_superseded(registry, &reached).await;
}

async fn fix_brief_and_start_polish(registry: &Registry, project: &str) {
    let polish = "question-polish";
    let typo = BRIEF.replace("complexity: low", "complexity: typo");
    plan(registry, project, polish, json!([stage(polish)]), &typo).await;
    let mut sequence = registry
        .service
        .state
        .lock()
        .await
        .store
        .lane_sequence(project, polish)
        .unwrap();
    sequence.steps[0].title = "Revised work".into();
    registry
        .service
        .state
        .lock()
        .await
        .store
        .set_lane_sequence(
            project,
            polish,
            1,
            sequence.steps,
            "Revise upcoming work",
            stamp(PLANNER),
        )
        .unwrap();
    authorize(
        registry,
        project,
        polish,
        json!({"revision":2,"relayed":"Proceed"}),
        PLANNER,
    )
    .await;
    let ready = pending(registry).await;
    let assessment = assess(registry, project, polish, AssessmentOutcome::Ready).await;
    assert!(
        !promote(registry, project, polish, &assessment)
            .await
            .status()
            .is_success()
    );
    let halted = pending(registry).await;
    assert_ne!(halted.id, ready.id);
    assert_eq!(halted.sender, PLANNER);
    assert_superseded(registry, &ready).await;

    let edited = caller_request(
        &registry.api,
        Method::PUT,
        &format!("/v1/planning/{project}/items/{polish}"),
        PLANNER,
        json!({"title":polish,"body":BRIEF,"lanes":[polish]}),
    )
    .await;
    assert_eq!(edited.status(), StatusCode::OK);
    let recovered = pending(registry).await;
    assert_eq!(recovered.sender, PLANNER);
    assert_ne!(recovered.id, halted.id);
    assert_superseded(registry, &halted).await;
    let assessment = assess(registry, project, polish, AssessmentOutcome::Ready).await;
    start_task(
        registry,
        promote(registry, project, polish, &assessment).await,
    )
    .await;
    assert_superseded(registry, &recovered).await;
}

#[tokio::test]
async fn planner_gets_one_current_notice_after_settling_and_skips_its_own_change() {
    let registry = registry().await;
    let project = project(&registry).await;
    let other_planner = "alpha-successor";
    registry.enroll(other_planner).await;
    claim(&registry, PLANNER).await;

    let self_changed = "self-changed";
    plan(
        &registry,
        &project,
        self_changed,
        json!([stage(self_changed)]),
        BRIEF,
    )
    .await;
    authorize(
        &registry,
        &project,
        self_changed,
        json!({"revision":1,"relayed":"Proceed"}),
        PLANNER,
    )
    .await;
    let ready = pending(&registry).await;
    assert_superseded(&registry, &ready).await;
    assert!(registry.notices.lock().unwrap().sends.is_empty());
    {
        let state = registry.service.state.lock().await;
        assert!(
            state
                .store
                .pending_lane_wakeups(&project)
                .unwrap()
                .is_empty()
        );
        assert!(
            state
                .store
                .lane_sequence(&project, self_changed)
                .unwrap()
                .wakeup
                .is_none()
        );
    }

    let review = "new-checkpoint";
    plan(&registry, &project, review, json!([checkpoint(review)]), "").await;
    authorize(
        &registry,
        &project,
        review,
        json!({"revision":1,"relayed":"Open the checkpoint"}),
        other_planner,
    )
    .await;
    let reached = pending(&registry).await;
    let due = reached.retry_at.unwrap();
    assert_eq!(due, reached.recorded_at + 60_000);
    registry
        .service
        .advance_tell_with_clock(&reached, || due - 1)
        .await
        .unwrap();
    assert!(registry.notices.lock().unwrap().sends.is_empty());
    registry
        .service
        .advance_tell_with_clock(&reached, || due)
        .await
        .unwrap();
    registry
        .service
        .advance_tell_with_clock(&reached, || due)
        .await
        .unwrap();
    let notices = registry.notices.lock().unwrap();
    assert_eq!(notices.sends.len(), 1);
    assert_eq!(notices.sends[0]["threadId"], PLANNER);
    assert_eq!(
        notices.sends[0]["text"],
        format!(
            "Lane {review} (reached). Discuss the checkpoint with the operator. Read with `nucleus lane.sequence.get {project} {review}`."
        )
    );
}

#[tokio::test]
async fn halting_then_recovering_delivers_only_the_new_ready_notice() {
    let registry = registry().await;
    let project = project(&registry).await;
    let lane = "recovering";
    plan(&registry, &project, lane, json!([stage(lane)]), BRIEF).await;
    authorize(
        &registry,
        &project,
        lane,
        json!({"revision":1,"relayed":"Proceed"}),
        PLANNER,
    )
    .await;
    assess(&registry, &project, lane, AssessmentOutcome::Unpromotable).await;
    let halted = pending(&registry).await;
    registry
        .service
        .state
        .lock()
        .await
        .store
        .edit_item(
            &project,
            lane,
            ItemContent {
                title: lane.into(),
                body: format!("{BRIEF}\nThe prerequisite is resolved."),
                lanes: vec![lane.into()],
            },
            None,
            stamp(OPERATOR),
        )
        .unwrap();
    let ready = pending(&registry).await;
    assert_ne!(ready.id, halted.id);
    assert!(ready.recorded_at < halted.retry_at.unwrap());
    assert_superseded(&registry, &halted).await;

    let due = ready.retry_at.unwrap();
    registry
        .service
        .advance_tell_with_clock(&ready, || due - 1)
        .await
        .unwrap();
    assert!(registry.notices.lock().unwrap().sends.is_empty());
    registry
        .service
        .advance_tell_with_clock(&ready, || due)
        .await
        .unwrap();
    registry
        .service
        .advance_tell_with_clock(&ready, || due)
        .await
        .unwrap();
    let notices = registry.notices.lock().unwrap();
    assert_eq!(notices.sends.len(), 1);
    assert!(
        notices.sends[0]["text"]
            .as_str()
            .unwrap()
            .starts_with("Lane recovering (ready).")
    );
}

#[tokio::test]
async fn material_drift_reaches_the_responsible_planner_once_after_settling() {
    let registry = registry().await;
    let project = project(&registry).await;
    let recipient = "alpha-successor";
    registry.enroll(recipient).await;
    claim(&registry, recipient).await;
    let lane = "drift";
    plan(&registry, &project, lane, json!([stage(lane)]), BRIEF).await;
    authorize(&registry, &project, lane, json!({"revision":1}), OPERATOR).await;
    assess(&registry, &project, lane, AssessmentOutcome::MaterialDrift).await;

    let halted = pending(&registry).await;
    let due = halted.retry_at.unwrap();
    registry
        .service
        .advance_tell_with_clock(&halted, || due - 1)
        .await
        .unwrap();
    assert!(registry.notices.lock().unwrap().sends.is_empty());
    for _ in 0..2 {
        registry
            .service
            .advance_tell_with_clock(&halted, || due)
            .await
            .unwrap();
    }
    {
        let notices = registry.notices.lock().unwrap();
        assert_eq!(notices.sends.len(), 1);
        assert_eq!(notices.sends[0]["threadId"], recipient);
        assert_eq!(
            notices.sends[0]["text"],
            format!(
                "Lane {lane} (halted). Discuss the material drift with the operator. Read with `nucleus lane.sequence.get {project} {lane}`."
            )
        );
    }
    let state = registry.service.state.lock().await;
    let sequence = state.store.lane_sequence(&project, lane).unwrap();
    assert_eq!(sequence.handoff.unwrap().wakeup_id, halted.id);
    assert_eq!(sequence.wakeup.unwrap().id, halted.id);
}

#[tokio::test]
async fn peer_task_reference_keeps_its_registry_id_through_rename_and_restart() {
    let registry = registry().await;
    let alpha = project(&registry).await;
    registry.enroll("beta-planner").await;
    let (_, beta) = planner_projects(&registry).await;
    clear_project_planners(&registry, &beta, "Peer Project").await;
    {
        let mut state = registry.service.state.lock().await;
        let peer = Task::new(
            nucleus_core::Identity {
                id: "peer-task".into(),
                reference: "peer-task".into(),
                repository: BETA_REPO.into(),
                base: "main".into(),
                entry: nucleus_core::Entry::Brief,
                origin_thread: None,
            },
            "Publish peer contract".into(),
            None,
        );
        assert_eq!(
            state
                .store
                .create_with_facts(
                    &peer,
                    &event("admitted"),
                    nucleus_store::TaskAdmissionFacts::default()
                )
                .unwrap(),
            1
        );
    }
    let lane = "peer-delivery";
    plan(&registry, &alpha, lane, json!([stage(lane)]), BRIEF).await;
    let path = format!("/v1/planning/{alpha}/lanes/{lane}/sequence/steps");
    let saved = post_as(
        &registry.api,
        &path,
        &BOARD_KEY,
        &json!({
            "revision": 1, "reason": "Wait for the peer contract", "operation": "insert",
            "beforeStepId": lane,
            "step": {
                "id": "peer-check", "type": "checkpoint", "kind": "peer_work",
                "title": "Wait for peer contract",
                "targets": [{"type": "task_ref", "reference": "Peer Project#1"}]
            }
        }),
    )
    .await;
    assert_eq!(saved.status(), StatusCode::OK);
    let saved = json_body(saved).await;
    assert_eq!(saved["steps"][0]["targets"][0]["projectId"], beta);
    assert_eq!(
        saved["steps"][0]["targets"][0]["progress"]["state"],
        "queued"
    );
    authorize(&registry, &alpha, lane, json!({"revision":2}), OPERATOR).await;
    clear_project_planners(&registry, &beta, "Renamed Peer").await;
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
        db.execute(
            "UPDATE tasks SET phase='done', version=version+1 WHERE id='peer-task'",
            []
        )
        .unwrap(),
        1
    );
    drop(db);
    let registry = registry.reopen();
    registry.service.reconcile_lane_sequences().await.unwrap();
    let state = registry.service.state.lock().await;
    assert_eq!(
        state
            .settings
            .resolve_planning_project("Renamed Peer")
            .unwrap(),
        beta
    );
    let saved = state.store.lane_sequence(&alpha, lane).unwrap();
    assert_eq!(saved.steps[0].status, "done");
    assert_eq!(saved.barrier.as_deref(), Some(lane));
    assert_eq!(json!(saved)["steps"][0]["targets"][0]["projectId"], beta);
    assert_eq!(
        json!(saved)["steps"][0]["targets"][0]["progress"]["state"],
        "done"
    );
}

fn stage_brief(lane: &str, report_only: bool) -> String {
    if report_only {
        return format!(
            "---\nqueue:\n  complexity: low\n  lanes: [{lane}]\n  reportOnly: true\n  reportLane: {lane}\n---\n# Stage {lane}"
        );
    }
    format!("---\nqueue:\n  complexity: low\n  lanes: [{lane}]\n---\n# Stage {lane}")
}

/// Plan one lane sequence of stages. Each lead is `(id, report_only)`.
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
                document: String::new(),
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
    let steps: Vec<Value> = leads.iter().map(|(lead, _)| stage(lead)).collect();
    state
        .store
        .set_lane_sequence(
            project,
            lane,
            0,
            serde_json::from_value(Value::Array(steps)).unwrap(),
            "Plan the report stages",
            stamp(PLANNER),
        )
        .unwrap();
}

/// Assess and promote one stage lead through the planner route, then start its run.
async fn admit_stage(
    registry: &Registry,
    project: &str,
    lane: &str,
    lead: &str,
    report_only: bool,
) -> (String, [u8; 32]) {
    let mut state = registry.service.state.lock().await;
    let sequence = state.store.lane_sequence(project, lane).unwrap();
    let source = ItemSource {
        project_id: project.into(),
        item_id: lead.into(),
    };
    let assessment = state
        .store
        .assess_sequence_lead(
            &source,
            lane,
            ALPHA_REPO,
            SequenceAssessmentInput {
                fence: SequenceFence {
                    revision: sequence.revision,
                    step_id: lead.into(),
                    authorization_id: sequence.authorization.unwrap().id,
                },
                item_version: sequence.lead_versions[lead],
                repository: None,
                head: "a".repeat(40).parse().unwrap(),
                outcome: AssessmentOutcome::Ready,
                reason: "Review live main".into(),
                repaired_brief: None,
            },
            stamp(PLANNER),
        )
        .unwrap();
    // Promotion's planning-pin proof reads a real checkout, so this admits the
    // report-only candidate at the store boundary with the sequence proof.
    let request = SequencePromotion {
        lane: lane.into(),
        fence: assessment.fence.clone(),
        assessment_id: assessment.id.clone(),
    };
    let head: Head = "a".repeat(40).parse().unwrap();
    let heads = BTreeMap::from([(ALPHA_REPO.to_owned(), head.clone())]);
    let body = stage_brief(lane, report_only);
    let id = format!("{lead}-task");
    let identity = nucleus_core::Identity {
        id: id.clone(),
        reference: id.clone(),
        repository: ALPHA_REPO.into(),
        base: "main".into(),
        entry: nucleus_core::Entry::Brief,
        origin_thread: None,
    };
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
            Some(SequencePromotionProof {
                request: &request,
                published_heads: &heads,
            }),
        )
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
    registry.service.reconcile_lane_sequences().await.unwrap();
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
    registry.service.reconcile_lane_sequences().await.unwrap();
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
    plan(
        &registry,
        &project,
        "side",
        json!([stage("side")]),
        &stage_brief("side", true),
    )
    .await;
    authorize(&registry, &project, lane, json!({"revision":1}), OPERATOR).await;
    authorize(&registry, &project, "side", json!({"revision":1}), OPERATOR).await;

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

    // Another lane's stage and the caller's own task are outside its sequence. The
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
                .contains("not an earlier stage")
        );
    }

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
    authorize(&registry, &project, lane, json!({"revision":1}), OPERATOR).await;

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
    authorize(&registry, &project, lane, json!({"revision":1}), OPERATOR).await;

    let url = format!("https://github.com/{ALPHA_REPO}/pull/8");
    let summary = "Stage compile reported without a visible pull request";
    let (first, first_key) = admit_stage(&registry, &project, lane, "compile", false).await;
    deliver_work_stage(&registry, &first, &url, summary, &first_key).await;
    // The forge shows no open pull request at closeout, and the planner completes the stage.
    finish_work_stage(&registry, &first, None).await;
    let finished = registry.service.task(&first).await.unwrap();
    assert_eq!(finished.task.phase(), nucleus_core::Phase::Done);
    assert!(finished.task.pull_request().is_none());
    let (second, second_key) = admit_stage(&registry, &project, lane, "verify", true).await;

    // The role prompt names the delivered predecessor, which the store lookup found.
    let verify = registry.service.task(&second).await.unwrap();
    let predecessors = {
        let state = registry.service.state.lock().await;
        registry
            .service
            .predecessor_references(&state, &verify.task)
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
    authorize(&registry, &project, lane, json!({"revision":1}), OPERATOR).await;

    let url = format!("https://github.com/{ALPHA_REPO}/pull/9");
    let summary = "Stage compile reported before whole reports were kept";
    let (first, first_key) = admit_stage(&registry, &project, lane, "compile", false).await;
    deliver_legacy_work_stage(&registry, &first, &url, summary, &first_key).await;
    // The observed head differs from anything the legacy report recorded, so the
    // read must not borrow it.
    finish_work_stage(&registry, &first, Some((&url, &"b".repeat(40)))).await;
    let finished = registry.service.task(&first).await.unwrap();
    let (second, second_key) = admit_stage(&registry, &project, lane, "verify", true).await;

    let verify = registry.service.task(&second).await.unwrap();
    let predecessors = {
        let state = registry.service.state.lock().await;
        registry
            .service
            .predecessor_references(&state, &verify.task)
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
    authorize(&registry, &project, lane, json!({"revision":1}), OPERATOR).await;

    let url = format!("https://github.com/{ALPHA_REPO}/pull/10");
    let summary = "Legacy stage compile closed without a visible pull request";
    let (first, first_key) = admit_stage(&registry, &project, lane, "compile", false).await;
    deliver_legacy_work_stage(&registry, &first, &url, summary, &first_key).await;
    finish_work_stage(&registry, &first, None).await;
    let finished = registry.service.task(&first).await.unwrap();
    assert!(finished.task.pull_request().is_none());
    let (second, second_key) = admit_stage(&registry, &project, lane, "verify", true).await;

    let verify = registry.service.task(&second).await.unwrap();
    let predecessors = {
        let state = registry.service.state.lock().await;
        registry
            .service
            .predecessor_references(&state, &verify.task)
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
    authorize(&registry, &project, lane, json!({"revision":1}), OPERATOR).await;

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
    let edit = json!({"version":0,"title":"Fixture runway","aim":"Ship the change","document":"",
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
    registry.service.reconcile_lane_sequences().await.unwrap();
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
    registry.service.reconcile_lane_sequences().await.unwrap();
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
