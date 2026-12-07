use std::collections::BTreeMap;

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, FromRequestParts, Path, Query, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, request::Parts},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use nucleus_core::{
    Authority, ReportArtifact,
    profiles::{BriefPolicy, Complexity},
};
use nucleus_store::{
    StoreError,
    planning::{
        CheckpointHandoff, CheckpointHandoffInput, CloseMilestoneInput, CreateMilestoneInput,
        Decision, DecisionAnswerInput, DecisionInput, History, Horizon, Item, ItemContent,
        ItemDisposition, ItemKind, ItemState, ItemWithTimes, Lane, LaneDisposition, LaneRunway,
        LaneSequence, MAX_TEXT_BYTES, Milestone, MilestoneCloseOutcome, MilestoneTargetKind,
        MilestoneWakeup, MilestoneWriteResult, Plan, PlanLane, RecordKind, RunwayItemInput,
        SequenceAssessment, SequenceAssessmentInput, SequenceGrantFence, SequencePromotion,
        SequenceStep, SequenceStepEdit, StagePromotionInput, UpdateMilestoneInput,
    },
};
use serde::{Deserialize, Serialize};

use super::{Api, ApiError, ControllerScope, Summary, body, credential, run_api_error};
use crate::{
    Service, ServiceError,
    diagnostics::StateGuard,
    lane_sequence::StagePromotion,
    planning::{
        DecisionAnswerSource, ItemPromotion, LaneWrite, RunwayAction, TaskAdmission, new_id, stamp,
    },
    project_archive::ProjectArchived,
};

// A JSON string can use six bytes to escape one input byte.
pub(crate) const PLANNING_BODY_LIMIT: usize = 6 * MAX_TEXT_BYTES + 64 * 1024;

/// Tells the board that planning changed and answers with the labeled item.
fn changed_item<T: Serialize>(api: &Api, item: T, author_label: String) -> Response {
    api.service.planning_changes.send_replace(());
    Json(LabeledItem { item, author_label }).into_response()
}

/// The state for reading the request's project, which may be archived.
async fn reading_in<'a>(
    api: &'a Api,
    project: Option<&str>,
    scope: &ControllerScope,
) -> Result<(StateGuard<'a>, String), ApiError> {
    Ok(api.service.planning_read_in_scope(project, scope).await?)
}

/// The planning state for changing the request's active project, and the
/// project it resolves to.
async fn planning_in<'a>(
    api: &'a Api,
    project: Option<&str>,
    scope: &ControllerScope,
) -> Result<(StateGuard<'a>, String), ApiError> {
    Ok(api.service.planning_state_in_scope(project, scope).await?)
}

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route(
            "/v1/planning/tasks",
            post(add_task).layer(DefaultBodyLimit::disable()),
        )
        .route("/v1/planning/items/{id}/promote", post(promote))
        .nest("/v1/projects/{project}", milestone_routes())
        .nest("/v1/planning/{project}", controller_project_routes())
        // A separate prefix keeps unqualified record paths out of the project namespace.
        .nest("/v1/planning-current", controller_project_routes())
}

/// The board archives through its operator-only settings write, so only the
/// controller API mounts the planner's archive commands.
fn controller_project_routes() -> Router<Api> {
    project_routes()
        .route("/archive", post(archive_project))
        .route("/restore", post(restore_project))
}

/// GET and PUT are bound to one run and its one durable delivery lane.
pub(super) fn report_lane_routes() -> Router<Api> {
    Router::new().route(
        "/v1/runs/{task}/{instance}/lanes/{project}/{key}",
        get(run_lane)
            .put(put_run_lane)
            .layer(DefaultBodyLimit::max(PLANNING_BODY_LIMIT)),
    )
}

#[derive(Serialize)]
struct ReportLane {
    #[serde(flatten)]
    lane: Lane,
    artifact: ReportArtifact,
}

impl From<Lane> for ReportLane {
    fn from(lane: Lane) -> Self {
        Self {
            artifact: lane.artifact(),
            lane,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReportLaneEdit {
    version: u64,
    document: String,
}

async fn run_lane(
    State(api): State<Api>,
    Path((task, instance, project, key)): Path<(String, String, String, String)>,
    headers: HeaderMap,
) -> Result<Json<ReportLane>, ApiError> {
    let credential = credential(&headers)?;
    let lane = api
        .service
        .report_lane(&task, &instance, &credential, &project, &key, None)
        .await
        .map_err(run_api_error)?;
    Ok(Json(lane.into()))
}

async fn put_run_lane(
    State(api): State<Api>,
    Path((task, instance, project, key)): Path<(String, String, String, String)>,
    headers: HeaderMap,
    input: Result<Json<ReportLaneEdit>, JsonRejection>,
) -> Result<Json<ReportLane>, ApiError> {
    let credential = credential(&headers)?;
    let input = body(input)?;
    let lane = api
        .service
        .report_lane(
            &task,
            &instance,
            &credential,
            &project,
            &key,
            Some((input.version, input.document)),
        )
        .await
        .map_err(run_api_error)?;
    Ok(Json(lane.into()))
}

/// The controller API and the paired board mount the same planning handlers.
pub(super) fn project_routes() -> Router<Api> {
    lane_routes()
        .merge(milestone_routes())
        .route("/items", get(items).post(add_item))
        .route("/items/{id}", put(edit_item))
        .route("/items/{id}/park", post(park_item))
        .route("/items/{id}/drop", post(drop_item))
        .route("/items/{id}/reopen", post(reopen_item))
        .route("/items/{id}/assess", post(assess_item))
        .route("/items/{id}/promote", post(promote))
        .route("/tasks", post(add_task).layer(DefaultBodyLimit::disable()))
        .route("/decisions", get(decisions).post(add_decision))
        .route("/decisions/{id}/answer", post(answer_decision))
        .route("/checkins/{id}/answer", post(answer_checkin))
        .route("/history/{kind}/{id}", get(history))
        .layer(DefaultBodyLimit::max(PLANNING_BODY_LIMIT))
}

fn lane_routes() -> Router<Api> {
    Router::new()
        .route("/plan", get(plan).put(set_plan))
        .route("/lanes/{key}", put(put_lane))
        .route("/lanes/{key}/status", post(lane_status))
        .route("/lanes/{key}/runway", get(get_runway).put(set_runway))
        .route("/lanes/{key}/runway/{action}", post(change_runway))
        .route(
            "/lanes/{key}/sequence/leads/{id}/assessment",
            post(assess_sequence_lead),
        )
        .route(
            "/lanes/{key}/sequence/promote-stage",
            post(promote_sequence_stage),
        )
        .route(
            "/lane-wakeups/{id}/acknowledge",
            post(acknowledge_lane_wakeup),
        )
        .route(
            "/lanes/{key}/sequence/handoff",
            put(prepare_checkpoint_handoff),
        )
        .route("/lanes/{key}/sequence", get(get_sequence).put(set_sequence))
        .route("/lanes/{key}/sequence/steps", post(edit_sequence_step))
        .route(
            "/lanes/{key}/sequence/authorizations",
            post(authorize_sequence),
        )
        .route(
            "/lanes/{key}/sequence/authorizations/{id}/revoke",
            post(revoke_sequence),
        )
        .layer(DefaultBodyLimit::max(PLANNING_BODY_LIMIT))
}

fn milestone_routes() -> Router<Api> {
    Router::new()
        .route("/milestones", get(milestones).post(create_milestone))
        .route("/milestones/wakeups", get(milestone_wakeups))
        .route(
            "/milestones/wakeups/{id}/acknowledge",
            post(acknowledge_milestone_wakeup),
        )
        .route("/milestones/{id}", get(get_milestone).put(edit_milestone))
        .route("/milestones/{id}/lanes", post(add_milestone_lane))
        .route(
            "/milestones/{id}/lanes/{lane}",
            delete(remove_milestone_lane),
        )
        .route("/milestones/{id}/reopen", post(reopen_milestone))
        .route("/milestones/{id}/activate", post(activate_milestone))
        .route("/milestones/{id}/close", post(close_milestone))
        .route("/milestones/{id}/cancel", post(cancel_milestone))
        .layer(DefaultBodyLimit::max(PLANNING_BODY_LIMIT))
}

#[derive(Deserialize)]
struct ProjectSelector {
    project: Option<String>,
}

impl FromRequestParts<Api> for ProjectSelector {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, api: &Api) -> Result<Self, ApiError> {
        let path = Option::<Path<Self>>::from_request_parts(parts, api)
            .await
            .map_err(|_| ApiError::Invalid)?;
        if let Some(Path(selector)) = path
            && selector.project.is_some()
        {
            return Ok(selector);
        }
        let Query(selector) = Query::<Self>::from_request_parts(parts, api)
            .await
            .map_err(|_| ApiError::Invalid)?;
        Ok(selector)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveReason {
    reason: String,
}

async fn archive_project(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    input: Result<Json<ArchiveReason>, JsonRejection>,
) -> Result<Json<ProjectArchived>, ApiError> {
    set_archived(api, scope, project, true, body(input)?).await
}

async fn restore_project(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    input: Result<Json<ArchiveReason>, JsonRejection>,
) -> Result<Json<ProjectArchived>, ApiError> {
    set_archived(api, scope, project, false, body(input)?).await
}

async fn set_archived(
    api: Api,
    scope: ControllerScope,
    project: Option<String>,
    archived: bool,
    ArchiveReason { reason }: ArchiveReason,
) -> Result<Json<ProjectArchived>, ApiError> {
    // Finish publishing the local read model even if the HTTP client disconnects.
    let saved = tokio::spawn(async move {
        api.service
            .set_project_archived(&scope, project.as_deref(), archived, &reason)
            .await
    })
    .await
    .map_err(|_| ServiceError::Input)??;
    Ok(Json(saved))
}

#[derive(Deserialize)]
struct LanePath {
    key: String,
}

#[derive(Deserialize)]
struct RecordPath {
    id: String,
}

#[derive(Deserialize)]
struct HistoryPath {
    kind: RecordKind,
    id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlanView {
    #[serde(flatten)]
    pub(crate) plan: Plan,
    pub(crate) documents: Vec<Lane>,
    pub(crate) active_lanes: Vec<PlanLane>,
    pub(crate) finished_lanes: Vec<FinishedPlanLane>,
    pub(crate) idle: bool,
    pub(crate) stalled_runways: u32,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) sequences: BTreeMap<String, BoardLaneSequence>,
    pub(crate) runways: BTreeMap<String, BoardRunway>,
}

#[derive(Serialize)]
pub(crate) struct BoardRunway {
    #[serde(flatten)]
    runway: LaneRunway,
    tasks: Vec<BoardRunwayTask>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoardRunwayTask {
    id: String,
    phase_id: Option<String>,
    reference: String,
    phase: nucleus_core::Phase,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BoardLaneSequence {
    #[serde(flatten)]
    sequence: LaneSequence,
    tasks: BTreeMap<String, SequenceTask>,
}

#[derive(Serialize)]
struct SequenceTask {
    reference: String,
    phase: nucleus_core::Phase,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FinishedPlanLane {
    #[serde(flatten)]
    pub(crate) step: PlanLane,
    pub(crate) status: &'static str,
    pub(crate) closed_at_ms: Option<i64>,
}

pub(crate) fn build_plan_view(
    state: &crate::State,
    project: &str,
) -> Result<PlanView, ServiceError> {
    let plan = state.store.plan(project)?;
    let documents = state.store.lanes(project)?;
    let active_lanes: Vec<_> = plan
        .lanes
        .iter()
        .filter(|entry| {
            documents.iter().any(|lane| {
                lane.key == entry.key && matches!(lane.disposition, LaneDisposition::Open)
            })
        })
        .cloned()
        .collect();
    let idle = !active_lanes
        .iter()
        .any(|entry| entry.horizon == Horizon::Now);
    let finished_lanes = state
        .store
        .finished_plan_lanes(project, &documents)?
        .into_iter()
        .filter_map(|(step, closed_at_ms)| {
            let lane = documents.iter().find(|lane| lane.key == step.key)?;
            let status = match lane.disposition {
                LaneDisposition::Done { .. } => "done",
                LaneDisposition::Dropped { .. } => "abandoned",
                LaneDisposition::Open => return None,
            };
            Some(FinishedPlanLane {
                step,
                status,
                closed_at_ms,
            })
        })
        .collect();
    let sequences = state
        .store
        .lane_sequences(project)?
        .into_iter()
        .map(|(key, sequence)| {
            let mut tasks = BTreeMap::new();
            for id in sequence
                .steps
                .iter()
                .flat_map(|step| &step.leads)
                .filter_map(|lead| lead.task_id.as_ref())
            {
                if let Some(row) = state.store.row(id)? {
                    tasks.insert(
                        id.clone(),
                        SequenceTask {
                            reference: row.task.identity().reference.clone(),
                            phase: row.task.phase(),
                        },
                    );
                }
            }
            Ok::<_, nucleus_store::StoreError>((key, BoardLaneSequence { sequence, tasks }))
        })
        .collect::<Result<_, _>>()?;
    let runways = board_runways(state, project, &documents)?;
    Ok(PlanView {
        plan,
        documents,
        active_lanes,
        finished_lanes,
        idle,
        stalled_runways: state.store.stalled_runway_count(project)?,
        sequences,
        runways,
    })
}

fn board_runways(
    state: &crate::State,
    project: &str,
    documents: &[Lane],
) -> Result<BTreeMap<String, BoardRunway>, ServiceError> {
    let mut runways = BTreeMap::new();
    let mut links: BTreeMap<String, Vec<BoardRunwayTask>> = BTreeMap::new();
    let rows = state
        .store
        .list()?
        .readable
        .into_iter()
        .map(|row| (row.task.identity().id.clone(), row))
        .collect::<BTreeMap<_, _>>();
    for (id, link) in state.store.project_runway_links(project)? {
        if let Some(row) = rows.get(&id) {
            links
                .entry(link.lane_key)
                .or_default()
                .push(BoardRunwayTask {
                    id,
                    phase_id: link.phase_id,
                    reference: row.task.identity().reference.clone(),
                    phase: row.task.phase(),
                });
        }
    }
    for lane in documents {
        let runway = state.store.lane_runway(project, &lane.key)?;
        if runway.state != nucleus_store::planning::RunwayState::None {
            runways.insert(
                lane.key.clone(),
                BoardRunway {
                    runway,
                    tasks: links.remove(&lane.key).unwrap_or_default(),
                },
            );
        }
    }
    Ok(runways)
}

async fn plan(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
) -> Result<Json<PlanView>, ApiError> {
    let (state, project) = reading_in(&api, project.as_deref(), &scope).await?;
    Ok(Json(build_plan_view(&state, &project)?))
}

async fn set_plan(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Extension(caller): Extension<Authority>,
    input: Result<Json<Plan>, JsonRejection>,
) -> Result<Json<Plan>, ApiError> {
    let input = body(input)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let saved = state.store.set_plan(&project, input, stamp(&caller))?;
    api.service.planning_changes.send_replace(());
    Ok(Json(saved))
}

async fn put_lane(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(LanePath { key }): Path<LanePath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<LaneWrite>, JsonRejection>,
) -> Result<Json<Lane>, ApiError> {
    Ok(Json(
        api.service
            .write_lane(project.as_deref(), &key, body(input)?, &scope, &caller)
            .await?,
    ))
}

async fn get_runway(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(LanePath { key }): Path<LanePath>,
) -> Result<Json<LaneRunway>, ApiError> {
    Ok(Json(
        api.service
            .read_lane_runway(project.as_deref(), &key, &scope)
            .await?,
    ))
}

async fn set_runway(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(LanePath { key }): Path<LanePath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<Vec<RunwayItemInput>>, JsonRejection>,
) -> Result<Json<LaneRunway>, ApiError> {
    Ok(Json(
        api.service
            .set_lane_runway(project.as_deref(), &key, &body(input)?, &scope, &caller)
            .await?,
    ))
}

#[derive(Deserialize)]
struct RunwayPath {
    key: String,
    action: RunwayVerb,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum RunwayVerb {
    PhaseDone,
    Pause,
    Resume,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RunwayRelay {
    relayed: Option<String>,
    expected_gate_id: Option<String>,
}

async fn change_runway(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(RunwayPath { key, action }): Path<RunwayPath>,
    Extension(caller): Extension<Authority>,
    input: Result<Option<Json<RunwayRelay>>, JsonRejection>,
) -> Result<Json<LaneRunway>, ApiError> {
    let input = input
        .map_err(|_| ApiError::Invalid)?
        .map(|Json(input)| input);
    let relay = input.as_ref().and_then(|input| input.relayed.clone());
    let expected_gate_id = input.and_then(|input| input.expected_gate_id);
    let action = match (action, relay, expected_gate_id) {
        (RunwayVerb::PhaseDone, None, None) => RunwayAction::PhaseDone,
        (RunwayVerb::Pause, None, None) => RunwayAction::Pause,
        (RunwayVerb::Resume, relayed, expected_gate_id) => RunwayAction::Resume {
            relayed,
            expected_gate_id,
        },
        _ => return Err(ApiError::Invalid),
    };
    Ok(Json(
        api.service
            .change_lane_runway(project.as_deref(), &key, action, &scope, &caller)
            .await?,
    ))
}

async fn lane_status(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(LanePath { key }): Path<LanePath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<LaneDisposition>, JsonRejection>,
) -> Result<Json<Lane>, ApiError> {
    let input = body(input)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let saved = state
        .store
        .set_lane_status(&project, &key, input, stamp(&caller))?;
    api.service.milestone_changed();
    Ok(Json(saved))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SequenceEdit {
    revision: i64,
    steps: Vec<SequenceStep>,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SequenceGrant {
    revision: i64,
    start_step_id: Option<String>,
    reason: Option<String>,
    relayed: Option<String>,
    drift_wakeup_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SequenceRevocation {
    revision: i64,
    reason: String,
    relayed: Option<String>,
}

#[derive(Deserialize)]
struct SequenceAuthorizationPath {
    key: String,
    id: String,
}

async fn get_sequence(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(LanePath { key }): Path<LanePath>,
) -> Result<Json<LaneSequence>, ApiError> {
    let (state, project) = reading_in(&api, project.as_deref(), &scope).await?;
    Ok(Json(state.store.lane_sequence(&project, &key)?))
}

async fn set_sequence(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(LanePath { key }): Path<LanePath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<SequenceEdit>, JsonRejection>,
) -> Result<Json<LaneSequence>, ApiError> {
    let mut input = body(input)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    api.service.resolve_peer_targets(&state, &mut input.steps)?;
    let saved = state.store.set_lane_sequence(
        &project,
        &key,
        input.revision,
        input.steps,
        &input.reason,
        stamp(&caller),
    )?;
    // A revision can withdraw check-ins independently of the saved handoff.
    api.service.checkin_changed();
    Ok(Json(saved))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SequenceStepEditRequest {
    revision: i64,
    reason: String,
    #[serde(flatten)]
    edit: SequenceStepEdit,
}

async fn edit_sequence_step(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(LanePath { key }): Path<LanePath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<SequenceStepEditRequest>, JsonRejection>,
) -> Result<Json<LaneSequence>, ApiError> {
    let mut input = body(input)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    api.service
        .resolve_peer_step_edit(&state, &mut input.edit)?;
    let saved = state.store.edit_lane_sequence_step(
        &project,
        &key,
        input.revision,
        input.edit,
        &input.reason,
        stamp(&caller),
    )?;
    api.service.checkin_changed();
    Ok(Json(saved))
}

#[derive(Deserialize)]
struct SequenceLeadPath {
    key: String,
    id: String,
}

async fn assess_sequence_lead(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(SequenceLeadPath { key, id }): Path<SequenceLeadPath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<SequenceAssessmentInput>, JsonRejection>,
) -> Result<Json<SequenceAssessment>, ApiError> {
    Ok(Json(
        api.service
            .assess_sequence_lead(project.as_deref(), &key, &id, body(input)?, &caller, &scope)
            .await?,
    ))
}

async fn promote_sequence_stage(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(LanePath { key }): Path<LanePath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<StagePromotionInput>, JsonRejection>,
) -> Result<Json<StagePromotion>, ApiError> {
    Ok(Json(
        api.service
            .promote_sequence_stage(project.as_deref(), &key, body(input)?, &caller, &scope)
            .await?,
    ))
}

async fn prepare_checkpoint_handoff(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(LanePath { key }): Path<LanePath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<CheckpointHandoffInput>, JsonRejection>,
) -> Result<Json<CheckpointHandoff>, ApiError> {
    Ok(Json(
        api.service
            .prepare_checkpoint_handoff(project.as_deref(), &key, body(input)?, &caller, &scope)
            .await?,
    ))
}

async fn acknowledge_lane_wakeup(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
) -> Result<Json<serde_json::Value>, ApiError> {
    api.service
        .acknowledge_lane_wakeup(project.as_deref(), &id, &caller, &scope)
        .await?;
    Ok(Json(serde_json::json!({"id": id})))
}

async fn authorize_sequence(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(LanePath { key }): Path<LanePath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<SequenceGrant>, JsonRejection>,
) -> Result<Json<LaneSequence>, ApiError> {
    let input = body(input)?;
    let (source, reason) = match (&caller, input.relayed, input.reason) {
        (Authority::Operator { .. }, None, reason) => (
            "operator".to_owned(),
            reason.unwrap_or_else(|| "Operator authorized sequence".into()),
        ),
        (Authority::Planner { actor }, Some(quote), reason)
            if scope.actor() == Some(actor) && !quote.trim().is_empty() =>
        {
            (
                format!("operator instruction relayed by planner {actor}: {quote}"),
                reason.unwrap_or_else(|| "Operator authorized sequence".into()),
            )
        }
        _ => return Err(ServiceError::DecisionOperator.into()),
    };
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let saved = state.store.authorize_lane_sequence_fenced(
        &project,
        &key,
        SequenceGrantFence {
            revision: input.revision,
            start_step_id: input.start_step_id.as_deref(),
            material_drift_wakeup_id: input.drift_wakeup_id.as_deref(),
        },
        &new_id("la")?,
        &source,
        &reason,
        stamp(&caller),
    )?;
    // A relayed go-ahead can resolve a check-in and withdraw its legacy decision.
    api.service.checkin_changed();
    Ok(Json(saved))
}

async fn revoke_sequence(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(SequenceAuthorizationPath { key, id }): Path<SequenceAuthorizationPath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<SequenceRevocation>, JsonRejection>,
) -> Result<Json<LaneSequence>, ApiError> {
    let input = body(input)?;
    if input.reason.trim().is_empty() {
        return Err(ServiceError::Input.into());
    }
    match (&caller, &input.relayed) {
        (Authority::Operator { .. }, None) => (),
        (Authority::Planner { actor }, Some(quote))
            if scope.actor() == Some(actor) && !quote.trim().is_empty() => {}
        _ => return Err(ServiceError::DecisionOperator.into()),
    }
    let reason = match &input.relayed {
        Some(quote) => format!("{}; operator instruction: {}", input.reason, quote),
        None => input.reason.clone(),
    };
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let saved = state.store.revoke_lane_sequence(
        &project,
        &key,
        input.revision,
        &id,
        &reason,
        stamp(&caller),
    )?;
    api.service.sequence_changed();
    Ok(Json(saved))
}

async fn items(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    session: Option<Extension<super::board::BrowserSession>>,
    ProjectSelector { project }: ProjectSelector,
) -> Result<Response, ApiError> {
    let (state, project) = reading_in(&api, project.as_deref(), &scope).await?;
    let store = &state.store;
    if session.is_some() {
        let projects = state.settings.projects.as_ref();
        let items: Vec<BoardItem> = store
            .items_with_times(&project)?
            .into_iter()
            .map(|item| {
                let author_label = item_author_label(&api, projects, &project, &item.item);
                BoardItem::new(item, author_label)
            })
            .collect();
        Ok(Json(items).into_response())
    } else {
        let projects = state.settings.projects.as_ref();
        let items: Vec<LabeledItem<Item>> = store
            .items(&project)?
            .into_iter()
            .map(|item| {
                let author_label = item_author_label(&api, projects, &project, &item);
                LabeledItem { item, author_label }
            })
            .collect();
        Ok(Json(items).into_response())
    }
}

#[derive(Deserialize)]
struct ItemInput {
    kind: ItemKind,
    #[serde(flatten)]
    content: ItemContent,
}

async fn add_item(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Extension(caller): Extension<Authority>,
    input: Result<Json<ItemInput>, JsonRejection>,
) -> Result<Response, ApiError> {
    let input = body(input)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let actor = stamp(&caller).actor;
    let author_project_id = state
        .settings
        .projects
        .as_ref()
        .and_then(|projects| projects.projects.get(&project))
        .filter(|project_settings| is_claimed_planner(project_settings, actor))
        .map(|_| project.clone());
    let item = state.store.add_item_with_author_project(
        &project,
        new_id("i")?,
        input.kind,
        input.content,
        author_project_id,
        stamp(&caller),
    )?;
    let author_label = item_author_label(&api, state.settings.projects.as_ref(), &project, &item);
    api.service.sequence_changed();
    Ok((
        StatusCode::CREATED,
        Json(LabeledItem { item, author_label }),
    )
        .into_response())
}

/// A board item with the complexity its brief declares, read by the same brief
/// policy admission uses. Only a lead's body is its task brief.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BoardItem {
    #[serde(flatten)]
    pub(crate) item: ItemWithTimes,
    pub(crate) author_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) complexity: Option<Complexity>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LabeledItem<T> {
    #[serde(flatten)]
    pub(crate) item: T,
    pub(crate) author_label: String,
}

impl BoardItem {
    pub(crate) fn new(item: ItemWithTimes, author_label: String) -> Self {
        let complexity = (item.item.kind == ItemKind::Lead)
            .then(|| BriefPolicy::submitted(&item.item.content.body).ok())
            .flatten()
            .and_then(|policy| policy.complexity);
        Self {
            item,
            author_label,
            complexity,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoardHistory {
    #[serde(flatten)]
    history: History,
    actor_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    recipient_label: Option<String>,
}

fn is_claimed_planner(project: &nucleus_store::ProjectSettings, actor: &str) -> bool {
    project
        .claimed_planner_threads
        .iter()
        .any(|thread| thread == actor)
        || project
            .planner_claim
            .as_ref()
            .is_some_and(|claim| claim.thread == actor || claim.replaced.as_deref() == Some(actor))
}

fn is_operator_actor(actor: &str) -> bool {
    actor.eq_ignore_ascii_case("operator")
        || actor.eq_ignore_ascii_case("nucleus:operator")
        || actor.eq_ignore_ascii_case("fixture-operator")
        || actor.to_ascii_lowercase().starts_with("operator via ")
}

pub(crate) fn actor_label(
    service: &Service,
    projects: Option<&nucleus_store::Projects>,
    project_id: &str,
    actor: &str,
) -> String {
    if is_operator_actor(actor) {
        return "Operator".into();
    }
    if actor == "Nucleus" {
        return actor.into();
    }
    if let Some(label) = super::mcp_tokens::mcp_actor_label(actor) {
        return label;
    }
    if let Some(project) = projects.and_then(|projects| {
        projects
            .projects
            .get(project_id)
            .filter(|project| is_claimed_planner(project, actor))
            .or_else(|| {
                projects
                    .projects
                    .values()
                    .find(|project| is_claimed_planner(project, actor))
            })
    }) {
        return format!("{} planner", project.name);
    }
    service
        .host
        .cached_thread_title(actor)
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| "Agent thread".into())
}

fn history_recipient_label(
    api: &Api,
    projects: Option<&nucleus_store::Projects>,
    project_id: &str,
    history: &History,
) -> Option<String> {
    let recipient = history.snapshot.get("recipient")?.as_str()?;
    Some(if recipient == "new planner thread" {
        recipient.to_owned()
    } else {
        actor_label(&api.service, projects, project_id, recipient)
    })
}

pub(crate) fn item_author_label_for(
    service: &Service,
    projects: Option<&nucleus_store::Projects>,
    project_id: &str,
    item: &Item,
) -> String {
    item.author_project_id
        .as_deref()
        .and_then(|project_id| projects?.projects.get(project_id))
        .map_or_else(
            || actor_label(service, projects, project_id, &item.author),
            |project| format!("{} planner", project.name),
        )
}

fn item_author_label(
    api: &Api,
    projects: Option<&nucleus_store::Projects>,
    project_id: &str,
    item: &Item,
) -> String {
    item_author_label_for(&api.service, projects, project_id, item)
}

#[derive(Deserialize)]
struct ItemEdit {
    version: Option<i64>,
    #[serde(flatten)]
    content: ItemContent,
}

async fn edit_item(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    session: Option<Extension<super::board::BrowserSession>>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<ItemEdit>, JsonRejection>,
) -> Result<Response, ApiError> {
    let input = body(input)?;
    if session.is_some() && input.version.is_none_or(|version| version <= 0) {
        return Err(ApiError::Invalid);
    }
    let (mut state, resolved) = planning_in(&api, project.as_deref(), &scope).await?;
    if session.is_some() && project.as_deref() != Some(resolved.as_str()) {
        return Err(ServiceError::Project.into());
    }
    let saved =
        state
            .store
            .edit_item(&resolved, &id, input.content, input.version, stamp(&caller))?;
    api.service.sequence_changed();
    let projects = state.settings.projects.as_ref();
    let author_label = item_author_label(&api, projects, &resolved, &saved.item);
    Ok(if input.version.is_some() {
        Json(LabeledItem {
            item: saved,
            author_label,
        })
        .into_response()
    } else {
        Json(LabeledItem {
            item: saved.item,
            author_label,
        })
        .into_response()
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Park {
    reason: String,
    revisit_at: Option<String>,
}

async fn park_item(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<Park>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Park { reason, revisit_at } = body(input)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let saved = state.store.set_item_state(
        &project,
        &id,
        ItemState::Parked { reason, revisit_at },
        stamp(&caller),
    )?;
    let author_label = item_author_label(&api, state.settings.projects.as_ref(), &project, &saved);
    Ok(changed_item(&api, saved, author_label))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DropItem {
    #[serde(default)]
    disposition: ItemDisposition,
    reason: Option<String>,
    version: Option<i64>,
}

async fn drop_item(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<DropItem>, JsonRejection>,
) -> Result<Response, ApiError> {
    let DropItem {
        reason,
        disposition,
        version,
    } = body(input)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let saved = state.store.set_item_state_at_version(
        &project,
        &id,
        ItemState::Dropped {
            reason,
            disposition,
        },
        version,
        stamp(&caller),
    )?;
    let author_label = item_author_label(&api, state.settings.projects.as_ref(), &project, &saved);
    Ok(changed_item(&api, saved, author_label))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReopenItem {
    note: Option<String>,
    version: Option<i64>,
}

async fn reopen_item(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<ReopenItem>, JsonRejection>,
) -> Result<Response, ApiError> {
    let input = body(input)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let saved = state.store.reopen_item(
        &project,
        &id,
        input.version,
        input.note.as_deref(),
        stamp(&caller),
    )?;
    let author_label = item_author_label(
        &api,
        state.settings.projects.as_ref(),
        &project,
        &saved.item,
    );
    Ok(changed_item(&api, saved, author_label))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AssessItem {
    version: Option<i64>,
}

async fn assess_item(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    session: Option<Extension<super::board::BrowserSession>>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
    input: Result<Json<AssessItem>, JsonRejection>,
) -> Result<Response, ApiError> {
    let input = body(input)?;
    if session.is_some() && input.version.is_none_or(|version| version <= 0) {
        return Err(ApiError::Invalid);
    }
    let saved = api
        .service
        .assess_planning_item(project.as_deref(), &id, input.version, &caller, &scope)
        .await?;
    let (state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let author_label = item_author_label(
        &api,
        state.settings.projects.as_ref(),
        &project,
        &saved.item,
    );
    Ok(changed_item(&api, saved, author_label))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Promotion {
    repository: Option<String>,
    complexity: Option<Complexity>,
    /// The item version the caller saw; a later change refuses the promotion.
    version: Option<i64>,
    sequence: Option<SequencePromotion>,
}

async fn promote(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
    input: Result<Option<Json<Promotion>>, JsonRejection>,
) -> Result<(StatusCode, Json<Summary>), ApiError> {
    let Promotion {
        repository,
        complexity,
        version,
        sequence,
    } = input
        .map_err(|_| ApiError::Invalid)?
        .map(|Json(input)| input)
        .unwrap_or_default();
    let (created, row) = api
        .service
        .promote_planning_item(
            project.as_deref(),
            &id,
            ItemPromotion {
                repository: repository.as_deref(),
                complexity,
                version,
                sequence: sequence.as_ref(),
            },
            &caller,
            &scope,
        )
        .await?;
    api.service.planning_changes.send_replace(());
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        Json(super::summary_after(&api.service, &row, &scope, &caller).await?),
    ))
}

async fn add_task(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Extension(caller): Extension<Authority>,
    input: Result<Json<TaskAdmission>, JsonRejection>,
) -> Result<(StatusCode, Json<Summary>), ApiError> {
    let task = api
        .service
        .add_planned_task(project.as_deref(), body(input)?, &caller, &scope)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(super::summary_after(&api.service, &task, &scope, &caller).await?),
    ))
}

#[derive(Deserialize)]
struct DecisionQuery {
    #[serde(default)]
    pending: bool,
}

async fn decisions(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Query(query): Query<DecisionQuery>,
) -> Result<Json<Vec<LabeledItem<Decision>>>, ApiError> {
    let (state, project) = reading_in(&api, project.as_deref(), &scope).await?;
    Ok(Json(
        state
            .store
            .decisions(&project, query.pending)?
            .into_iter()
            .map(|item| {
                let author_label = actor_label(
                    &api.service,
                    state.settings.projects.as_ref(),
                    &project,
                    &item.author,
                );
                LabeledItem { item, author_label }
            })
            .collect(),
    ))
}

async fn add_decision(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Extension(caller): Extension<Authority>,
    input: Result<Json<DecisionInput>, JsonRejection>,
) -> Result<(StatusCode, Json<Decision>), ApiError> {
    let decision = api
        .service
        .add_decision_in_scope(project.as_deref(), body(input)?, &caller, &scope)
        .await?;
    Ok((StatusCode::CREATED, Json(decision)))
}

#[derive(Deserialize)]
struct DecisionAnswerRequest {
    #[serde(flatten)]
    input: DecisionAnswerInput,
    relayed: Option<String>,
}

async fn answer_decision(
    State(api): State<Api>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
    Extension(scope): Extension<ControllerScope>,
    input: Result<Json<DecisionAnswerRequest>, JsonRejection>,
) -> Result<Json<Decision>, ApiError> {
    let DecisionAnswerRequest { input, relayed } = body(input)?;
    let project = project.ok_or(ServiceError::Project)?;
    let decision = if let Some(quote) = relayed {
        api.service
            .relay_decision_answer(&project, &id, input, quote, &scope)
            .await?
    } else {
        api.service
            .answer_decision(&project, &id, input, &caller)
            .await?
    };
    Ok(Json(decision))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CheckinAnswerRequest {
    option_id: String,
    reason: Option<String>,
    relayed: Option<String>,
}

async fn answer_checkin(
    State(api): State<Api>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
    Extension(scope): Extension<ControllerScope>,
    input: Result<Json<CheckinAnswerRequest>, JsonRejection>,
) -> Result<Json<Decision>, ApiError> {
    let input = body(input)?;
    let source = match (&caller, input.relayed) {
        (Authority::Operator { .. }, None) => DecisionAnswerSource::Operator(&caller),
        (Authority::Planner { actor }, Some(quote)) if scope.actor() == Some(actor) => {
            DecisionAnswerSource::Relayed {
                thread: actor,
                quote,
            }
        }
        (Authority::Planner { actor }, None) if scope.actor() == Some(actor) => {
            let reason = input
                .reason
                .as_deref()
                .ok_or(ServiceError::DecisionOperator)?;
            return Ok(Json(
                api.service
                    .answer_checkin_for_planner(
                        &scope,
                        project.as_deref(),
                        &id,
                        input.option_id,
                        reason,
                    )
                    .await?,
            ));
        }
        _ => return Err(ServiceError::DecisionOperator.into()),
    };
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let decision_id = state.store.checkin_decision_id(&project, &id)?;
    let answer = DecisionAnswerInput {
        option_id: input.option_id,
        answer: None,
        based_on_option_id: None,
        note: input.reason,
    };
    Ok(Json(api.service.record_decision_answer(
        &mut state,
        &project,
        &decision_id,
        answer,
        source,
    )?))
}

#[derive(Deserialize)]
struct MilestoneLanePath {
    id: String,
    lane: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MilestoneCreateRequest {
    id: Option<String>,
    title: String,
    #[serde(default)]
    scope: String,
    target_kind: MilestoneTargetKind,
    #[serde(default)]
    report_lane_key: Option<String>,
    #[serde(default)]
    lanes: Vec<String>,
    #[serde(default)]
    request_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MilestoneEditRequest {
    revision: i64,
    title: String,
    #[serde(default)]
    scope: String,
    target_kind: MilestoneTargetKind,
    #[serde(default)]
    report_lane_key: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    request_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MilestoneLaneAddRequest {
    revision: i64,
    #[serde(alias = "laneKey")]
    lane: String,
    #[serde(default)]
    request_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MilestoneReasonRevisionRequest {
    revision: i64,
    reason: String,
    #[serde(default)]
    request_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MilestoneRevisionRequest {
    revision: i64,
    #[serde(default)]
    request_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MilestoneCloseRequest {
    revision: i64,
    #[serde(default)]
    outcome: Option<MilestoneCloseOutcome>,
    reason: String,
    #[serde(default)]
    relayed: Option<String>,
    #[serde(default)]
    request_id: Option<String>,
}

fn resolve_milestone_request_id(
    headers: &HeaderMap,
    body_request_id: Option<String>,
) -> Result<Option<String>, ApiError> {
    let header_request_id = headers
        .get("idempotency-key")
        .map(|value| value.to_str().map_err(|_| ApiError::Invalid))
        .transpose()?
        .map(str::to_owned);
    match (body_request_id, header_request_id) {
        (Some(body), Some(header)) if body != header => Err(ApiError::Invalid),
        (Some(body), _) => Ok(Some(body)),
        (None, header) => Ok(header),
    }
}

async fn milestones(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
) -> Result<Json<Vec<Milestone>>, ApiError> {
    let (state, project) = reading_in(&api, project.as_deref(), &scope).await?;
    Ok(Json(state.store.milestones(&project)?))
}

async fn get_milestone(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
) -> Result<Json<Milestone>, ApiError> {
    let (state, project) = reading_in(&api, project.as_deref(), &scope).await?;
    let milestone = state
        .store
        .milestone(&project, &id)?
        .ok_or(ServiceError::Store(StoreError::PlanningMissing))?;
    Ok(Json(milestone))
}

async fn create_milestone(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Extension(caller): Extension<Authority>,
    headers: HeaderMap,
    input: Result<Json<MilestoneCreateRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<MilestoneWriteResult>), ApiError> {
    let input = body(input)?;
    let request_id = resolve_milestone_request_id(&headers, input.request_id)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let saved = state.store.create_milestone(
        &project,
        &CreateMilestoneInput {
            id: input.id,
            title: input.title,
            scope: input.scope,
            target_kind: input.target_kind,
            report_lane_key: input.report_lane_key,
            lanes: input.lanes,
        },
        request_id.as_deref(),
        stamp(&caller),
    )?;
    if !saved.receipt.replayed {
        api.service.planning_changes.send_replace(());
    }
    let status = if saved.receipt.replayed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(saved)))
}

async fn edit_milestone(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
    headers: HeaderMap,
    input: Result<Json<MilestoneEditRequest>, JsonRejection>,
) -> Result<Json<MilestoneWriteResult>, ApiError> {
    let input = body(input)?;
    let request_id = resolve_milestone_request_id(&headers, input.request_id)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let saved = state.store.update_milestone(
        &project,
        &id,
        input.revision,
        &UpdateMilestoneInput {
            title: input.title,
            scope: input.scope,
            target_kind: input.target_kind,
            report_lane_key: input.report_lane_key,
            reason: input.reason,
        },
        request_id.as_deref(),
        stamp(&caller),
    )?;
    if !saved.receipt.replayed {
        api.service.planning_changes.send_replace(());
    }
    Ok(Json(saved))
}

async fn add_milestone_lane(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
    headers: HeaderMap,
    input: Result<Json<MilestoneLaneAddRequest>, JsonRejection>,
) -> Result<Json<MilestoneWriteResult>, ApiError> {
    let input = body(input)?;
    let request_id = resolve_milestone_request_id(&headers, input.request_id)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let saved = state.store.attach_milestone_lane(
        &project,
        &id,
        input.revision,
        &input.lane,
        request_id.as_deref(),
        stamp(&caller),
    )?;
    if !saved.receipt.replayed {
        api.service.planning_changes.send_replace(());
    }
    Ok(Json(saved))
}

#[expect(
    clippy::too_many_arguments,
    reason = "axum handler accepts idempotency headers alongside optional query or JSON body"
)]
async fn remove_milestone_lane(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(MilestoneLanePath { id, lane }): Path<MilestoneLanePath>,
    Extension(caller): Extension<Authority>,
    headers: HeaderMap,
    query: Result<Query<MilestoneReasonRevisionRequest>, axum::extract::rejection::QueryRejection>,
    raw_body: Bytes,
) -> Result<Json<MilestoneWriteResult>, ApiError> {
    let input: MilestoneReasonRevisionRequest = if raw_body.is_empty() {
        query
            .map(|Query(value)| value)
            .map_err(|_| ApiError::Invalid)?
    } else {
        serde_json::from_slice(&raw_body).map_err(|_| ApiError::Invalid)?
    };
    let request_id = resolve_milestone_request_id(&headers, input.request_id)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let saved = state.store.detach_milestone_lane(
        &project,
        &id,
        input.revision,
        &lane,
        &input.reason,
        request_id.as_deref(),
        stamp(&caller),
    )?;
    if !saved.receipt.replayed {
        api.service.planning_changes.send_replace(());
    }
    Ok(Json(saved))
}

async fn reopen_milestone(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
    headers: HeaderMap,
    input: Result<Json<MilestoneReasonRevisionRequest>, JsonRejection>,
) -> Result<Json<MilestoneWriteResult>, ApiError> {
    let input = body(input)?;
    let request_id = resolve_milestone_request_id(&headers, input.request_id)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let saved = state.store.reopen_milestone(
        &project,
        &id,
        input.revision,
        &input.reason,
        request_id.as_deref(),
        stamp(&caller),
    )?;
    if !saved.receipt.replayed {
        api.service.planning_changes.send_replace(());
    }
    Ok(Json(saved))
}

async fn activate_milestone(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
    headers: HeaderMap,
    input: Result<Json<MilestoneRevisionRequest>, JsonRejection>,
) -> Result<Json<MilestoneWriteResult>, ApiError> {
    let input = body(input)?;
    let request_id = resolve_milestone_request_id(&headers, input.request_id)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let saved = state.store.activate_milestone(
        &project,
        &id,
        input.revision,
        request_id.as_deref(),
        stamp(&caller),
    )?;
    if !saved.receipt.replayed {
        api.service.milestone_changed();
    }
    Ok(Json(saved))
}

async fn close_milestone(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
    headers: HeaderMap,
    input: Result<Json<MilestoneCloseRequest>, JsonRejection>,
) -> Result<Json<MilestoneWriteResult>, ApiError> {
    let input = body(input)?;
    let request_id = resolve_milestone_request_id(&headers, input.request_id)?;
    Ok(Json(
        api.service
            .close_milestone(crate::milestone::MilestoneCloseCall {
                project: project.as_deref(),
                id: &id,
                expected_revision: input.revision,
                input: CloseMilestoneInput {
                    outcome: input.outcome,
                    reason: input.reason,
                    relayed: input.relayed,
                },
                request_id: request_id.as_deref(),
                caller: &caller,
                scope: &scope,
            })
            .await?,
    ))
}

async fn milestone_wakeups(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
) -> Result<Json<Vec<MilestoneWakeup>>, ApiError> {
    Ok(Json(
        api.service
            .milestone_wakeups(project.as_deref(), &scope)
            .await?,
    ))
}

async fn acknowledge_milestone_wakeup(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
) -> Result<Json<serde_json::Value>, ApiError> {
    api.service
        .acknowledge_milestone_wakeup(project.as_deref(), &id, &caller, &scope)
        .await?;
    Ok(Json(serde_json::json!({ "id": id })))
}

async fn cancel_milestone(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(RecordPath { id }): Path<RecordPath>,
    Extension(caller): Extension<Authority>,
    headers: HeaderMap,
    input: Result<Json<MilestoneReasonRevisionRequest>, JsonRejection>,
) -> Result<Json<MilestoneWriteResult>, ApiError> {
    let input = body(input)?;
    let request_id = resolve_milestone_request_id(&headers, input.request_id)?;
    let (mut state, project) = planning_in(&api, project.as_deref(), &scope).await?;
    let saved = state.store.cancel_milestone(
        &project,
        &id,
        input.revision,
        &input.reason,
        request_id.as_deref(),
        stamp(&caller),
    )?;
    if !saved.receipt.replayed {
        api.service.milestone_changed();
    }
    Ok(Json(saved))
}

async fn history(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    ProjectSelector { project }: ProjectSelector,
    Path(HistoryPath { kind, id }): Path<HistoryPath>,
) -> Result<Response, ApiError> {
    let (state, project) = reading_in(&api, project.as_deref(), &scope).await?;
    let history = state.store.planning_history(&project, kind, &id)?;
    let projects = state.settings.projects.as_ref();
    let history: Vec<BoardHistory> = history
        .into_iter()
        .map(|history| BoardHistory {
            actor_label: actor_label(&api.service, projects, &project, &history.actor),
            recipient_label: history_recipient_label(&api, projects, &project, &history),
            history,
        })
        .collect();
    Ok(Json(history).into_response())
}
