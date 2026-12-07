//! MCP tool handlers mapped directly onto [`Service`] with planner-level MCP authority.

use std::collections::BTreeSet;

use nucleus_core::{
    Answer, Authority, Command, Head, Phase, PullRequest, QueuePriority, ReportArtifact,
    profiles::Complexity,
};
use nucleus_store::{
    StoreError,
    planning::{
        CheckpointHandoffInput, CloseMilestoneInput, CreateMilestoneInput, DecisionInput,
        ItemContent, ItemDisposition, ItemKind, ItemState, LaneDisposition, LaneDocument,
        MilestoneCloseOutcome, MilestoneTargetKind, Plan, RunwayItemInput, SequenceAssessmentInput,
        SequencePromotion, SequenceStep, SequenceStepEdit, StagePromotionInput,
        UpdateMilestoneInput,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    DependencyCommand, McpActor, Service, ServiceError,
    attention::TaskAttention,
    planning::{ItemPromotion, LaneWrite, RunwayAction, TaskAdmission, new_id, stamp},
    presentation::HistoryEvent,
    web::{
        ControllerScope,
        planning::{BoardItem, LabeledItem, actor_label, build_plan_view, item_author_label_for},
        summary_after, task_detail_for,
        task_list::list_for_service,
        task_next_for,
    },
};

use super::protocol::ToolCallResult;

/// Execute a validated MCP tool call against [`Service`] on behalf of `actor`.
pub(super) async fn dispatch(
    service: &Service,
    actor: &McpActor,
    name: &str,
    arguments: Value,
) -> ToolCallResult {
    let outcome = match name {
        // Discovery & reads
        "projects_list" => projects_list(service, arguments).await,
        "plan_get" => plan_get(service, arguments).await,
        "items_list" => items_list(service, arguments).await,
        "decisions_list" => decisions_list(service, arguments).await,
        "tasks_list" => tasks_list(service, actor, arguments).await,
        "task_get" => task_get(service, actor, arguments).await,
        "task_next" => task_next(service, actor, arguments).await,
        "task_history" => task_history(service, arguments).await,
        "lane_sequence_get" => lane_sequence_get(service, arguments).await,
        "lane_runway_get" | "lane_pause" | "lane_phase_done" => {
            lane_runway_action(service, actor, name, arguments).await
        }
        "milestone_list" => milestone_list(service, arguments).await,
        "milestone_get" => milestone_get(service, arguments).await,
        "attention_list" => attention_list(service, actor, arguments).await,
        // Planning & item writes
        "milestone_add" => milestone_add(service, actor, arguments).await,
        "milestone_edit" => milestone_edit(service, actor, arguments).await,
        "milestone_lane_add" => milestone_lane_add(service, actor, arguments).await,
        "milestone_lane_remove" => milestone_lane_remove(service, actor, arguments).await,
        "milestone_reopen" => milestone_reopen(service, actor, arguments).await,
        "milestone_activate" => milestone_activate(service, actor, arguments).await,
        "milestone_close" => milestone_close(service, actor, arguments).await,
        "milestone_cancel" => milestone_cancel(service, actor, arguments).await,
        "milestone_wakeup_acknowledge" => {
            milestone_wakeup_acknowledge(service, actor, arguments).await
        }
        "lane_sequence_set" => lane_sequence_set(service, actor, arguments).await,
        "lane_runway_set" => lane_runway_set(service, actor, arguments).await,
        "lane_sequence_step_append" | "lane_sequence_step_insert" | "lane_sequence_step_remove" => {
            lane_sequence_step_edit(service, actor, name, arguments).await
        }
        "lane_checkpoint_prepare" => lane_checkpoint_prepare(service, actor, arguments).await,
        "lane_sequence_assess" => lane_sequence_assess(service, actor, arguments).await,
        "lane_sequence_promote_stage" => {
            Box::pin(lane_sequence_promote_stage(service, actor, arguments)).await
        }
        "lane_wakeup_acknowledge" => lane_wakeup_acknowledge(service, actor, arguments).await,
        "plan_set" => plan_set(service, actor, arguments).await,
        "lane_put" => lane_put(service, actor, arguments).await,
        "lane_status" => lane_status(service, actor, arguments).await,
        "item_add" => item_add(service, actor, arguments).await,
        "item_edit" => item_edit(service, actor, arguments).await,
        "item_park" => item_park(service, actor, arguments).await,
        "item_drop" => item_drop(service, actor, arguments).await,
        "item_reopen" => item_reopen(service, actor, arguments).await,
        "item_promote" => item_promote(service, actor, arguments).await,
        "decision_add" => decision_add(service, actor, arguments).await,
        // Task control
        "task_add" => task_add(service, actor, arguments).await,
        "task_move" => task_move(service, actor, arguments).await,
        "task_answer" => task_answer(service, actor, arguments).await,
        "task_amend" => task_amend(service, actor, arguments).await,
        "task_hold" => task_hold(service, actor, arguments).await,
        "task_release" => task_release(service, actor, arguments).await,
        "task_cancel" => task_cancel(service, actor, arguments).await,
        "task_promote" => task_priority(service, actor, arguments, QueuePriority::Promoted).await,
        "task_demote" => task_priority(service, actor, arguments, QueuePriority::Normal).await,
        "task_recheck" => task_recheck(service, actor, arguments).await,
        "task_done" => task_done(service, actor, arguments).await,
        "task_complete" => task_complete(service, actor, arguments).await,
        "task_set_dependencies" => task_set_dependencies(service, actor, arguments).await,
        "task_set_prerequisite_wait" => task_set_prerequisite_wait(service, actor, arguments).await,
        other => Err(ToolError::Message(format!("unknown tool: {other}"))),
    };

    match outcome {
        Ok(value) => ToolCallResult::ok(value),
        Err(error) => ToolCallResult::error(error.to_string()),
    }
}

enum ToolError {
    Service(ServiceError),
    Message(String),
}

impl From<ServiceError> for ToolError {
    fn from(error: ServiceError) -> Self {
        Self::Service(error)
    }
}

impl From<nucleus_store::StoreError> for ToolError {
    fn from(error: nucleus_store::StoreError) -> Self {
        Self::Service(ServiceError::from(error))
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Service(error) => write!(formatter, "{error}"),
            Self::Message(message) => formatter.write_str(message),
        }
    }
}

type ToolResult = Result<Value, ToolError>;

fn parse_args<T: for<'de> Deserialize<'de>>(arguments: Value) -> Result<T, ToolError> {
    serde_json::from_value(arguments)
        .map_err(|error| ToolError::Message(format!("invalid arguments: {error}")))
}

fn to_json<T: Serialize>(value: &T) -> ToolResult {
    serde_json::to_value(value)
        .map_err(|error| ToolError::Message(format!("serialization error: {error}")))
}

async fn resolve_task_id(
    service: &Service,
    selector: &str,
    scope: &ControllerScope,
) -> Result<String, ServiceError> {
    if selector.contains('#') {
        service.resolve_task_reference(selector, scope).await
    } else {
        Ok(selector.to_owned())
    }
}

// ---------------------------------------------------------------------------
// Discovery & reads
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyArgs {}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct McpRepositoryView {
    origin: String,
    base: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct McpProjectView {
    key: String,
    name: String,
    has_planner_claim: bool,
    require_up_to_date_base: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pre_merge_check: Option<String>,
    repositories: Vec<McpRepositoryView>,
}

async fn projects_list(service: &Service, arguments: Value) -> ToolResult {
    let _: EmptyArgs = parse_args(arguments)?;
    let state = service.state.lock().await;
    let projects: Vec<McpProjectView> = state
        .settings
        .projects
        .as_ref()
        .map(|registry| {
            registry
                .projects
                .iter()
                .filter(|(_, project)| !project.archived)
                .map(|(key, project)| McpProjectView {
                    key: key.clone(),
                    name: project.name.clone(),
                    has_planner_claim: project.planner_claim.is_some(),
                    require_up_to_date_base: project.require_up_to_date_base,
                    pre_merge_check: project.pre_merge_check.clone(),
                    repositories: project
                        .repositories
                        .iter()
                        .map(|repo| McpRepositoryView {
                            origin: repo.origin.clone(),
                            base: repo.base.clone(),
                        })
                        .collect(),
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({ "projects": projects }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectArgs {
    project: String,
}

async fn plan_get(service: &Service, arguments: Value) -> ToolResult {
    let args: ProjectArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let (state, project) = service
        .planning_read_in_scope(Some(&args.project), &scope)
        .await?;
    let view = build_plan_view(&state, &project)?;
    to_json(&view)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ItemStateFilter {
    Open,
    Parked,
    Promoted,
    Dropped,
}

impl ItemStateFilter {
    const fn matches(&self, state: &ItemState) -> bool {
        matches!(
            (self, state),
            (Self::Open, ItemState::Open)
                | (Self::Parked, ItemState::Parked { .. })
                | (Self::Promoted, ItemState::Promoted { .. })
                | (Self::Dropped, ItemState::Dropped { .. })
        )
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemsListArgs {
    project: String,
    kind: Option<ItemKind>,
    state: Option<ItemStateFilter>,
}

async fn items_list(service: &Service, arguments: Value) -> ToolResult {
    let args: ItemsListArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let (state, project) = service
        .planning_read_in_scope(Some(&args.project), &scope)
        .await?;
    let projects = state.settings.projects.as_ref();
    let items: Vec<BoardItem> = state
        .store
        .items_with_times(&project)?
        .into_iter()
        .filter(|entry| args.kind.is_none_or(|kind| entry.item.kind == kind))
        .filter(|entry| {
            args.state
                .as_ref()
                .is_none_or(|filter| filter.matches(&entry.item.state))
        })
        .map(|entry| {
            let author_label = item_author_label_for(service, projects, &project, &entry.item);
            BoardItem::new(entry, author_label)
        })
        .collect();
    Ok(json!({ "project": project, "items": items }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionsListArgs {
    project: String,
    #[serde(default)]
    pending: bool,
}

async fn decisions_list(service: &Service, arguments: Value) -> ToolResult {
    let args: DecisionsListArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let (state, project) = service
        .planning_read_in_scope(Some(&args.project), &scope)
        .await?;
    let projects = state.settings.projects.as_ref();
    let decisions: Vec<LabeledItem<_>> = state
        .store
        .decisions(&project, args.pending)?
        .into_iter()
        .map(|item| {
            let author_label = actor_label(service, projects, &project, &item.author);
            LabeledItem { item, author_label }
        })
        .collect();
    Ok(json!({ "project": project, "decisions": decisions }))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum AttentionFilter {
    Attention,
    Active,
    Waiting,
    Finished,
}

impl AttentionFilter {
    const fn matches(&self, attention: TaskAttention) -> bool {
        matches!(
            (self, attention),
            (Self::Attention, TaskAttention::Attention)
                | (Self::Active, TaskAttention::Active)
                | (Self::Waiting, TaskAttention::Waiting)
                | (Self::Finished, TaskAttention::Finished)
        )
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TasksListArgs {
    project: Option<String>,
    phase: Option<Phase>,
    lane: Option<String>,
    attention: Option<AttentionFilter>,
}

async fn tasks_list(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: TasksListArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let project_repos = resolve_project_repo_filter(service, args.project.as_deref()).await?;
    let tasks: Vec<_> = list_for_service(service, &scope, &authority)
        .await?
        .into_iter()
        .filter(|task| {
            project_repos
                .as_ref()
                .is_none_or(|repos| repos.contains(&task.summary.card.identity.repository))
        })
        .filter(|task| {
            args.phase
                .is_none_or(|phase| task.summary.card.phase == phase)
        })
        .filter(|task| {
            args.lane
                .as_deref()
                .is_none_or(|lane| task.lanes.iter().any(|entry| entry == lane))
        })
        .filter(|task| {
            args.attention
                .as_ref()
                .is_none_or(|filter| filter.matches(task.summary.card.attention))
        })
        .collect();
    Ok(json!({ "tasks": tasks }))
}

async fn resolve_project_repo_filter(
    service: &Service,
    project: Option<&str>,
) -> Result<Option<BTreeSet<String>>, ServiceError> {
    let Some(selector) = project else {
        return Ok(None);
    };
    let scope = ControllerScope::default();
    let (state, project_id) = service
        .planning_read_in_scope(Some(selector), &scope)
        .await?;
    let repos = state
        .settings
        .projects
        .as_ref()
        .and_then(|registry| registry.projects.get(&project_id))
        .map(|project| {
            project
                .repositories
                .iter()
                .map(|repo| repo.origin.clone())
                .collect()
        })
        .unwrap_or_default();
    Ok(Some(repos))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskArgs {
    task: String,
}

async fn task_get(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: TaskArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let id = resolve_task_id(service, &args.task, &scope).await?;
    let detail = task_detail_for(service, &id, &scope, Some(&authority)).await?;
    to_json(&detail)
}

async fn task_next(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: TaskArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let id = resolve_task_id(service, &args.task, &scope).await?;
    let view = task_next_for(service, &id, &scope, &authority).await?;
    to_json(&view)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskHistoryArgs {
    task: String,
    before: Option<i64>,
    limit: Option<u32>,
}

async fn task_history(service: &Service, arguments: Value) -> ToolResult {
    let args: TaskHistoryArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let id = resolve_task_id(service, &args.task, &scope).await?;
    let limit = args.limit.unwrap_or(30).clamp(1, 200);
    let events: Vec<HistoryEvent> = service
        .history_in_scope(&id, args.before, limit, &scope)
        .await?
        .into_iter()
        .map(HistoryEvent::from)
        .collect();
    Ok(json!({ "task": id, "events": events }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttentionListArgs {
    project: Option<String>,
}

async fn attention_list(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: AttentionListArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let project_repos = resolve_project_repo_filter(service, args.project.as_deref()).await?;

    let tasks: Vec<_> = list_for_service(service, &scope, &authority)
        .await?
        .into_iter()
        .filter(|task| {
            project_repos
                .as_ref()
                .is_none_or(|repos| repos.contains(&task.summary.card.identity.repository))
        })
        .filter(|task| {
            let card = &task.summary.card;
            !card.phase.is_terminal()
                && (card.attention == TaskAttention::Attention
                    || card.question.is_some()
                    || card.hold.is_some()
                    || card.wait.is_some())
        })
        .collect();

    let (pending_decisions, lane_wakeups, milestone_wakeups) = {
        let state = service.state.lock().await;
        let project_ids: Vec<String> = if let Some(selector) = args.project.as_deref() {
            vec![state.selected_project(&scope, Some(selector))?.to_owned()]
        } else {
            state
                .settings
                .projects
                .as_ref()
                .map(|registry| {
                    registry
                        .projects
                        .iter()
                        .filter(|(_, project)| !project.archived)
                        .map(|(id, _)| id.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        let projects = state.settings.projects.as_ref();
        let mut decisions = Vec::new();
        let mut lane_wakeups = Vec::new();
        let mut milestone_wakeups = Vec::new();
        for project_id in project_ids {
            if state.settings.require_active_project(&project_id).is_ok() {
                lane_wakeups.extend(state.store.pending_lane_wakeups(&project_id)?);
                milestone_wakeups.extend(state.store.pending_milestone_wakeups(&project_id)?);
            }
            for item in state.store.decisions(&project_id, true)? {
                let author_label = actor_label(service, projects, &project_id, &item.author);
                decisions.push(LabeledItem { item, author_label });
            }
        }
        (decisions, lane_wakeups, milestone_wakeups)
    };

    Ok(json!({
        "tasks": tasks,
        "pendingDecisions": pending_decisions,
        "laneWakeups": lane_wakeups,
        "milestoneWakeups": milestone_wakeups,
    }))
}

// ---------------------------------------------------------------------------
// Planning & item writes
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaneArgs {
    project: String,
    lane: String,
}

async fn lane_sequence_get(service: &Service, arguments: Value) -> ToolResult {
    let args: LaneArgs = parse_args(arguments)?;
    let (state, project) = service
        .planning_read_in_scope(Some(&args.project), &ControllerScope::default())
        .await?;
    to_json(&state.store.lane_sequence(&project, &args.lane)?)
}

async fn lane_runway_action(
    service: &Service,
    actor: &McpActor,
    name: &str,
    arguments: Value,
) -> ToolResult {
    let args: LaneArgs = parse_args(arguments)?;
    let project = Some(args.project.as_str());
    let scope = ControllerScope::default();
    let action = match name {
        "lane_runway_get" => {
            return to_json(
                &service
                    .read_lane_runway(project, &args.lane, &scope)
                    .await?,
            );
        }
        "lane_pause" => RunwayAction::Pause,
        "lane_phase_done" => RunwayAction::PhaseDone,
        _ => return Err(ToolError::Message(format!("unknown tool: {name}"))),
    };
    to_json(
        &service
            .change_lane_runway(project, &args.lane, action, &scope, &actor.authority())
            .await?,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunwaySetArgs {
    project: String,
    lane: String,
    runway: Vec<RunwayItemInput>,
}

async fn lane_runway_set(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: RunwaySetArgs = parse_args(arguments)?;
    to_json(
        &service
            .set_lane_runway(
                Some(&args.project),
                &args.lane,
                &args.runway,
                &ControllerScope::default(),
                &actor.authority(),
            )
            .await?,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaneSequenceSetArgs {
    project: String,
    lane: String,
    revision: i64,
    reason: String,
    steps: Vec<SequenceStep>,
}

async fn lane_sequence_set(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let mut args: LaneSequenceSetArgs = parse_args(arguments)?;
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &ControllerScope::default())
        .await?;
    service.resolve_peer_targets(&state, &mut args.steps)?;
    let saved = state.store.set_lane_sequence(
        &project,
        &args.lane,
        args.revision,
        args.steps,
        &args.reason,
        stamp(&actor.authority()),
    )?;
    service.checkin_changed();
    to_json(&saved)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LaneSequenceStepEditArgs {
    project: String,
    lane: String,
    revision: i64,
    reason: String,
    step: Option<SequenceStep>,
    before_step_id: Option<String>,
    step_id: Option<String>,
}

async fn lane_sequence_step_edit(
    service: &Service,
    actor: &McpActor,
    name: &str,
    arguments: Value,
) -> ToolResult {
    let args: LaneSequenceStepEditArgs = parse_args(arguments)?;
    let mut edit = match (name, args.step, args.before_step_id, args.step_id) {
        ("lane_sequence_step_append", Some(step), None, None) => SequenceStepEdit::Append { step },
        ("lane_sequence_step_insert", Some(step), Some(before_step_id), None) => {
            SequenceStepEdit::Insert {
                before_step_id,
                step,
            }
        }
        ("lane_sequence_step_remove", None, None, Some(step_id)) => {
            SequenceStepEdit::Remove { step_id }
        }
        _ => return Err(StoreError::PlanningInput.into()),
    };
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &ControllerScope::default())
        .await?;
    service.resolve_peer_step_edit(&state, &mut edit)?;
    let saved = state.store.edit_lane_sequence_step(
        &project,
        &args.lane,
        args.revision,
        edit,
        &args.reason,
        stamp(&actor.authority()),
    )?;
    service.checkin_changed();
    to_json(&saved)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaneSequenceAssessArgs {
    project: String,
    lane: String,
    lead: String,
    assessment: SequenceAssessmentInput,
}

async fn lane_sequence_assess(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: LaneSequenceAssessArgs = parse_args(arguments)?;
    let assessment = service
        .assess_sequence_lead(
            Some(&args.project),
            &args.lane,
            &args.lead,
            args.assessment,
            &actor.authority(),
            &ControllerScope::default(),
        )
        .await?;
    to_json(&assessment)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaneSequencePromoteStageArgs {
    project: String,
    lane: String,
    stage: StagePromotionInput,
}

async fn lane_sequence_promote_stage(
    service: &Service,
    actor: &McpActor,
    arguments: Value,
) -> ToolResult {
    let args: LaneSequencePromoteStageArgs = parse_args(arguments)?;
    let result = service
        .promote_sequence_stage(
            Some(&args.project),
            &args.lane,
            args.stage,
            &actor.authority(),
            &ControllerScope::default(),
        )
        .await?;
    to_json(&result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaneCheckpointPrepareArgs {
    project: String,
    lane: String,
    handoff: CheckpointHandoffInput,
}

async fn lane_checkpoint_prepare(
    service: &Service,
    actor: &McpActor,
    arguments: Value,
) -> ToolResult {
    let args: LaneCheckpointPrepareArgs = parse_args(arguments)?;
    let saved = service
        .prepare_checkpoint_handoff(
            Some(&args.project),
            &args.lane,
            args.handoff,
            &actor.authority(),
            &ControllerScope::default(),
        )
        .await?;
    to_json(&saved)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaneWakeupArgs {
    project: String,
    id: String,
}

async fn lane_wakeup_acknowledge(
    service: &Service,
    actor: &McpActor,
    arguments: Value,
) -> ToolResult {
    let args: LaneWakeupArgs = parse_args(arguments)?;
    service
        .acknowledge_lane_wakeup(
            Some(&args.project),
            &args.id,
            &actor.authority(),
            &ControllerScope::default(),
        )
        .await?;
    Ok(json!({ "id": args.id }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MilestoneGetArgs {
    project: String,
    id: String,
}

async fn milestone_list(service: &Service, arguments: Value) -> ToolResult {
    let args: ProjectArgs = parse_args(arguments)?;
    let (state, project) = service
        .planning_read_in_scope(Some(&args.project), &ControllerScope::default())
        .await?;
    let milestones = state.store.milestones(&project)?;
    Ok(json!({ "project": project, "milestones": milestones }))
}

async fn milestone_get(service: &Service, arguments: Value) -> ToolResult {
    let args: MilestoneGetArgs = parse_args(arguments)?;
    let (state, project) = service
        .planning_read_in_scope(Some(&args.project), &ControllerScope::default())
        .await?;
    let milestone = state
        .store
        .milestone(&project, &args.id)?
        .ok_or(StoreError::PlanningMissing)?;
    to_json(&milestone)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MilestoneAddArgs {
    project: String,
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

async fn milestone_add(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: MilestoneAddArgs = parse_args(arguments)?;
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &ControllerScope::default())
        .await?;
    let saved = state.store.create_milestone(
        &project,
        &CreateMilestoneInput {
            id: args.id,
            title: args.title,
            scope: args.scope,
            target_kind: args.target_kind,
            report_lane_key: args.report_lane_key,
            lanes: args.lanes,
        },
        args.request_id.as_deref(),
        stamp(&actor.authority()),
    )?;
    if !saved.receipt.replayed {
        service.planning_changes.send_replace(());
    }
    to_json(&saved)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MilestoneEditArgs {
    project: String,
    id: String,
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

async fn milestone_edit(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: MilestoneEditArgs = parse_args(arguments)?;
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &ControllerScope::default())
        .await?;
    let saved = state.store.update_milestone(
        &project,
        &args.id,
        args.revision,
        &UpdateMilestoneInput {
            title: args.title,
            scope: args.scope,
            target_kind: args.target_kind,
            report_lane_key: args.report_lane_key,
            reason: args.reason,
        },
        args.request_id.as_deref(),
        stamp(&actor.authority()),
    )?;
    if !saved.receipt.replayed {
        service.planning_changes.send_replace(());
    }
    to_json(&saved)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MilestoneLaneAddArgs {
    project: String,
    id: String,
    revision: i64,
    lane: String,
    #[serde(default)]
    request_id: Option<String>,
}

async fn milestone_lane_add(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: MilestoneLaneAddArgs = parse_args(arguments)?;
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &ControllerScope::default())
        .await?;
    let saved = state.store.attach_milestone_lane(
        &project,
        &args.id,
        args.revision,
        &args.lane,
        args.request_id.as_deref(),
        stamp(&actor.authority()),
    )?;
    if !saved.receipt.replayed {
        service.planning_changes.send_replace(());
    }
    to_json(&saved)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MilestoneLaneRemoveArgs {
    project: String,
    id: String,
    revision: i64,
    lane: String,
    reason: String,
    #[serde(default)]
    request_id: Option<String>,
}

async fn milestone_lane_remove(
    service: &Service,
    actor: &McpActor,
    arguments: Value,
) -> ToolResult {
    let args: MilestoneLaneRemoveArgs = parse_args(arguments)?;
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &ControllerScope::default())
        .await?;
    let saved = state.store.detach_milestone_lane(
        &project,
        &args.id,
        args.revision,
        &args.lane,
        &args.reason,
        args.request_id.as_deref(),
        stamp(&actor.authority()),
    )?;
    if !saved.receipt.replayed {
        service.planning_changes.send_replace(());
    }
    to_json(&saved)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MilestoneReasonArgs {
    project: String,
    id: String,
    revision: i64,
    reason: String,
    #[serde(default)]
    request_id: Option<String>,
}

async fn milestone_reopen(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: MilestoneReasonArgs = parse_args(arguments)?;
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &ControllerScope::default())
        .await?;
    let saved = state.store.reopen_milestone(
        &project,
        &args.id,
        args.revision,
        &args.reason,
        args.request_id.as_deref(),
        stamp(&actor.authority()),
    )?;
    if !saved.receipt.replayed {
        service.planning_changes.send_replace(());
    }
    to_json(&saved)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MilestoneRevisionArgs {
    project: String,
    id: String,
    revision: i64,
    #[serde(default)]
    request_id: Option<String>,
}

async fn milestone_activate(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: MilestoneRevisionArgs = parse_args(arguments)?;
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &ControllerScope::default())
        .await?;
    let saved = state.store.activate_milestone(
        &project,
        &args.id,
        args.revision,
        args.request_id.as_deref(),
        stamp(&actor.authority()),
    )?;
    if !saved.receipt.replayed {
        service.milestone_changed();
    }
    to_json(&saved)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MilestoneCloseArgs {
    project: String,
    id: String,
    revision: i64,
    #[serde(default)]
    outcome: Option<MilestoneCloseOutcome>,
    reason: String,
    #[serde(default)]
    relayed: Option<String>,
    #[serde(default)]
    request_id: Option<String>,
}

async fn milestone_close(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: MilestoneCloseArgs = parse_args(arguments)?;
    let saved = service
        .close_milestone(crate::milestone::MilestoneCloseCall {
            project: Some(&args.project),
            id: &args.id,
            expected_revision: args.revision,
            input: CloseMilestoneInput {
                outcome: args.outcome,
                reason: args.reason,
                relayed: args.relayed,
            },
            request_id: args.request_id.as_deref(),
            caller: &actor.authority(),
            scope: &ControllerScope::default(),
        })
        .await?;
    to_json(&saved)
}

async fn milestone_cancel(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: MilestoneReasonArgs = parse_args(arguments)?;
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &ControllerScope::default())
        .await?;
    let saved = state.store.cancel_milestone(
        &project,
        &args.id,
        args.revision,
        &args.reason,
        args.request_id.as_deref(),
        stamp(&actor.authority()),
    )?;
    if !saved.receipt.replayed {
        service.milestone_changed();
    }
    to_json(&saved)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MilestoneWakeupArgs {
    project: String,
    id: String,
}

async fn milestone_wakeup_acknowledge(
    service: &Service,
    actor: &McpActor,
    arguments: Value,
) -> ToolResult {
    let args: MilestoneWakeupArgs = parse_args(arguments)?;
    service
        .acknowledge_milestone_wakeup(
            Some(&args.project),
            &args.id,
            &actor.authority(),
            &ControllerScope::default(),
        )
        .await?;
    Ok(json!({ "id": args.id }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PlanSetArgs {
    project: String,
    version: u64,
    lanes: Vec<nucleus_store::planning::PlanLane>,
}

async fn plan_set(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: PlanSetArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &scope)
        .await?;
    let saved = state.store.set_plan(
        &project,
        Plan {
            version: args.version,
            lanes: args.lanes,
        },
        stamp(&authority),
    )?;
    service.planning_changes.send_replace(());
    to_json(&saved)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LanePutArgs {
    project: String,
    key: String,
    version: u64,
    title: String,
    aim: String,
    document: String,
    runway: Option<Vec<RunwayItemInput>>,
}

async fn lane_put(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: LanePutArgs = parse_args(arguments)?;
    let saved = service
        .write_lane(
            Some(&args.project),
            &args.key,
            LaneWrite {
                version: args.version,
                document: LaneDocument {
                    title: args.title,
                    aim: args.aim,
                    document: args.document,
                },
                runway: args.runway,
            },
            &ControllerScope::default(),
            &actor.authority(),
        )
        .await?;
    to_json(&saved)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaneStatusArgs {
    project: String,
    key: String,
    status: String,
    note: Option<String>,
}

async fn lane_status(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: LaneStatusArgs = parse_args(arguments)?;
    let disposition = match args.status.as_str() {
        "open" => LaneDisposition::Open,
        "done" => LaneDisposition::Done {
            note: args.note.unwrap_or_default(),
        },
        "dropped" => LaneDisposition::Dropped {
            note: args.note.unwrap_or_default(),
        },
        other => {
            return Err(ToolError::Message(format!(
                "invalid lane status `{other}`; expected `open`, `done`, or `dropped`"
            )));
        }
    };
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &scope)
        .await?;
    let saved = state
        .store
        .set_lane_status(&project, &args.key, disposition, stamp(&authority))?;
    service.milestone_changed();
    to_json(&saved)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemAddArgs {
    project: String,
    kind: ItemKind,
    title: String,
    body: String,
    #[serde(default)]
    lanes: Vec<String>,
}

async fn item_add(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: ItemAddArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &scope)
        .await?;
    let item = state.store.add_item_with_author_project(
        &project,
        new_id("i")?,
        args.kind,
        ItemContent {
            title: args.title,
            body: args.body,
            lanes: args.lanes,
        },
        None,
        stamp(&authority),
    )?;
    let author_label =
        item_author_label_for(service, state.settings.projects.as_ref(), &project, &item);
    service.planning_changes.send_replace(());
    to_json(&LabeledItem { item, author_label })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemEditArgs {
    project: String,
    id: String,
    title: String,
    body: String,
    #[serde(default)]
    lanes: Vec<String>,
    version: Option<i64>,
}

async fn item_edit(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: ItemEditArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &scope)
        .await?;
    let saved = state.store.edit_item(
        &project,
        &args.id,
        ItemContent {
            title: args.title,
            body: args.body,
            lanes: args.lanes,
        },
        args.version,
        stamp(&authority),
    )?;
    let author_label = item_author_label_for(
        service,
        state.settings.projects.as_ref(),
        &project,
        &saved.item,
    );
    service.sequence_changed();
    to_json(&LabeledItem {
        item: saved,
        author_label,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ItemParkArgs {
    project: String,
    id: String,
    reason: String,
    revisit_at: Option<String>,
}

async fn item_park(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: ItemParkArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &scope)
        .await?;
    let saved = state.store.set_item_state(
        &project,
        &args.id,
        ItemState::Parked {
            reason: args.reason,
            revisit_at: args.revisit_at,
        },
        stamp(&authority),
    )?;
    let author_label =
        item_author_label_for(service, state.settings.projects.as_ref(), &project, &saved);
    service.planning_changes.send_replace(());
    to_json(&LabeledItem {
        item: saved,
        author_label,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemDropArgs {
    project: String,
    id: String,
    #[serde(default)]
    disposition: ItemDisposition,
    reason: Option<String>,
    version: Option<i64>,
}

async fn item_drop(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: ItemDropArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &scope)
        .await?;
    let saved = state.store.set_item_state_at_version(
        &project,
        &args.id,
        ItemState::Dropped {
            reason: args.reason,
            disposition: args.disposition,
        },
        args.version,
        stamp(&authority),
    )?;
    let author_label =
        item_author_label_for(service, state.settings.projects.as_ref(), &project, &saved);
    service.planning_changes.send_replace(());
    to_json(&LabeledItem {
        item: saved,
        author_label,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemReopenArgs {
    project: String,
    id: String,
    note: Option<String>,
    version: Option<i64>,
}

async fn item_reopen(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: ItemReopenArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let (mut state, project) = service
        .planning_state_in_scope(Some(&args.project), &scope)
        .await?;
    let saved = state.store.reopen_item(
        &project,
        &args.id,
        args.version,
        args.note.as_deref(),
        stamp(&authority),
    )?;
    let author_label = item_author_label_for(
        service,
        state.settings.projects.as_ref(),
        &project,
        &saved.item,
    );
    service.planning_changes.send_replace(());
    to_json(&LabeledItem {
        item: saved,
        author_label,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemPromoteArgs {
    project: String,
    id: String,
    repository: Option<String>,
    complexity: Option<Complexity>,
    version: Option<i64>,
    sequence: Option<SequencePromotion>,
}

async fn item_promote(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: ItemPromoteArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let (created, row) = service
        .promote_planning_item(
            Some(&args.project),
            &args.id,
            ItemPromotion {
                repository: args.repository.as_deref(),
                complexity: args.complexity,
                version: args.version,
                sequence: args.sequence.as_ref(),
            },
            &authority,
            &scope,
        )
        .await?;
    service.planning_changes.send_replace(());
    let summary = summary_after(service, &row, &scope, &authority).await?;
    Ok(json!({ "created": created, "task": summary }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionAddArgs {
    project: String,
    question: String,
    options: Vec<nucleus_store::planning::DecisionOption>,
}

async fn decision_add(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: DecisionAddArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let decision = service
        .add_decision_in_scope(
            Some(&args.project),
            DecisionInput {
                question: args.question,
                options: args.options,
            },
            &authority,
            &scope,
        )
        .await?;
    to_json(&decision)
}

// ---------------------------------------------------------------------------
// Task control
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskAddArgs {
    project: String,
    brief: String,
    repository: Option<String>,
    lane: Option<String>,
    id: Option<String>,
    reference: Option<String>,
    review: Option<PullRequest>,
    planning_commit: Option<Head>,
    manifest: Option<nucleus_core::batch::Manifest>,
}

async fn task_add(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: TaskAddArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let row = service
        .add_planned_task(
            Some(&args.project),
            TaskAdmission {
                id: args.id,
                reference: args.reference,
                repository: args.repository,
                lane: args.lane,
                brief: args.brief,
                review: args.review,
                author_declaration: None,
                planning_commit: args.planning_commit,
                manifest: args.manifest,
            },
            &authority,
            &scope,
        )
        .await?;
    let summary = summary_after(service, &row, &scope, &authority).await?;
    to_json(&summary)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskMoveArgs {
    task: String,
    shard: Option<i64>,
    phase: Phase,
    instruction: Option<String>,
}

async fn task_move(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: TaskMoveArgs = parse_args(arguments)?;
    let command = match args.instruction {
        Some(instruction) => {
            if args.phase != Phase::Working {
                return Err(ToolError::Message(
                    "`instruction` is only supported when moving a task to `working`".into(),
                ));
            }
            Command::MoveWork { instruction }
        }
        None => Command::Move(args.phase),
    };
    run_batch_command(service, actor, &args.task, args.shard, command).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskAnswerArgs {
    task: String,
    shard: Option<i64>,
    kind: String,
    text: Option<String>,
    head: Option<Head>,
    reason: Option<String>,
}

async fn task_answer(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: TaskAnswerArgs = parse_args(arguments)?;
    let answer = match args.kind.as_str() {
        "work" => {
            let text = args.text.ok_or_else(|| {
                ToolError::Message("`text` is required when `kind` is `work`".into())
            })?;
            Answer::Work(text)
        }
        "retry" => Answer::Retry,
        "extend" => Answer::Extend,
        "accept" => {
            let head = args.head.ok_or_else(|| {
                ToolError::Message("`head` is required when `kind` is `accept`".into())
            })?;
            let reason = args.reason.ok_or_else(|| {
                ToolError::Message("`reason` is required when `kind` is `accept`".into())
            })?;
            Answer::Accept { head, reason }
        }
        other => {
            return Err(ToolError::Message(format!(
                "invalid answer kind `{other}`; expected `work`, `retry`, `extend`, or `accept`"
            )));
        }
    };
    run_batch_command(
        service,
        actor,
        &args.task,
        args.shard,
        Command::Answer(answer),
    )
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskAmendArgs {
    task: String,
    brief: String,
    brief_version: Option<u64>,
}

async fn task_amend(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: TaskAmendArgs = parse_args(arguments)?;
    run_task_command(
        service,
        actor,
        &args.task,
        Command::Amend(args.brief),
        args.brief_version,
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskHoldArgs {
    task: String,
    reason: String,
}

async fn task_hold(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: TaskHoldArgs = parse_args(arguments)?;
    run_task_command(service, actor, &args.task, Command::Hold(args.reason), None).await
}

async fn task_release(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: TaskArgs = parse_args(arguments)?;
    run_task_command(service, actor, &args.task, Command::Release, None).await
}

async fn task_cancel(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: TaskArgs = parse_args(arguments)?;
    run_task_command(service, actor, &args.task, Command::Cancel, None).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskVersionArgs {
    task: String,
    version: i64,
}

async fn task_priority(
    service: &Service,
    actor: &McpActor,
    arguments: Value,
    priority: QueuePriority,
) -> ToolResult {
    let args: TaskVersionArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let id = resolve_task_id(service, &args.task, &scope).await?;
    let row = service
        .set_queue_priority(&id, args.version, priority, &authority, None, &scope)
        .await?;
    let summary = summary_after(service, &row, &scope, &authority).await?;
    to_json(&summary)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskRecheckArgs {
    task: String,
    version: i64,
    shard: Option<i64>,
}

async fn task_recheck(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: TaskRecheckArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let id = resolve_task_id(service, &args.task, &scope).await?;
    let row = service
        .batch_recheck(&id, args.shard, args.version, &authority, None, &scope)
        .await?;
    let summary = summary_after(service, &row, &scope, &authority).await?;
    to_json(&summary)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskDoneArgs {
    task: String,
    reason: String,
}

async fn task_done(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: TaskDoneArgs = parse_args(arguments)?;
    run_task_command(
        service,
        actor,
        &args.task,
        Command::Done {
            reason: args.reason,
        },
        None,
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskCompleteArgs {
    task: String,
    version: i64,
    artifact: ReportArtifact,
    reason: String,
}

async fn task_complete(service: &Service, actor: &McpActor, arguments: Value) -> ToolResult {
    let args: TaskCompleteArgs = parse_args(arguments)?;
    run_task_command(
        service,
        actor,
        &args.task,
        Command::Complete {
            version: args.version,
            artifact: args.artifact,
            reason: args.reason,
        },
        None,
    )
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskSetDependenciesArgs {
    task: String,
    version: i64,
    depends_on: Vec<String>,
}

async fn task_set_dependencies(
    service: &Service,
    actor: &McpActor,
    arguments: Value,
) -> ToolResult {
    let args: TaskSetDependenciesArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let id = resolve_task_id(service, &args.task, &scope).await?;
    let row = service
        .command_dependencies_in_scope(
            &id,
            &authority,
            DependencyCommand::SetDependencies {
                version: args.version,
                depends_on: args.depends_on,
            },
            None,
            &scope,
        )
        .await?;
    let summary = summary_after(service, &row, &scope, &authority).await?;
    to_json(&summary)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskSetPrerequisiteWaitArgs {
    task: String,
    version: i64,
    waits_for: Vec<String>,
    reason: String,
}

async fn task_set_prerequisite_wait(
    service: &Service,
    actor: &McpActor,
    arguments: Value,
) -> ToolResult {
    let args: TaskSetPrerequisiteWaitArgs = parse_args(arguments)?;
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let id = resolve_task_id(service, &args.task, &scope).await?;
    let row = service
        .command_dependencies_in_scope(
            &id,
            &authority,
            DependencyCommand::SetPrerequisiteWait {
                version: args.version,
                waits_for: args.waits_for,
                reason: args.reason,
            },
            None,
            &scope,
        )
        .await?;
    let summary = summary_after(service, &row, &scope, &authority).await?;
    to_json(&summary)
}

async fn run_task_command(
    service: &Service,
    actor: &McpActor,
    selector: &str,
    command: Command,
    brief_version: Option<u64>,
) -> ToolResult {
    let scope = ControllerScope::default();
    let authority: Authority = actor.authority();
    let id = resolve_task_id(service, selector, &scope).await?;
    let row = service
        .command_with_session(&id, &authority, command, brief_version, None, &scope)
        .await?;
    let summary = summary_after(service, &row, &scope, &authority).await?;
    to_json(&summary)
}

async fn run_batch_command(
    service: &Service,
    actor: &McpActor,
    selector: &str,
    shard: Option<i64>,
    command: Command,
) -> ToolResult {
    let scope = ControllerScope::default();
    let authority = actor.authority();
    let id = resolve_task_id(service, selector, &scope).await?;
    let row = service
        .batch_command(&id, shard, &authority, command, None, &scope)
        .await?;
    to_json(&summary_after(service, &row, &scope, &authority).await?)
}
