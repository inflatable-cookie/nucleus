//! Manifest-parent coordination and authenticated shard callbacks.

use std::fmt::Write as _;

use nucleus_core::{
    Action, CommandError, Head, Phase, Report, Review, Role, Task, Verdict, WaitReason,
    batch::{ShardPhase, WaveComplete, valid_outcomes},
};
use nucleus_store::{
    EventDraft, StoreError, TaskRow, TellSubmission,
    batch::{Execution, ItemResult, ShardException, WaveChange},
};
use tokio::time::Instant;

use crate::{Service, ServiceError, State, event, schedule::Priority, volume::Limit};

pub(super) const BATCH_EXCEPTION_NOTICE_PREFIX: &str = "batch-exceptions-";

impl Service {
    pub(super) async fn advance_batch_parent(&self, row: &TaskRow) -> Result<Action, ServiceError> {
        self.ensure_project_route(row.task.identity()).await?;
        let id = &row.task.identity().id;
        if row.task.question().is_some() {
            if self.clear_surpassed_allowance_question(row).await? {
                return Ok(Action::Advance(row.task.phase()));
            }
            return self.notify_question(row).await;
        }
        let mut state = self.state.lock().await;
        if state.store.dependency_blocked(id)? {
            return Ok(Action::Wait(WaitReason::Prerequisite));
        }
        if let Some(wait) = self.usage_permission_wait(&mut state, row)? {
            return Ok(Action::Wait(wait));
        }
        let mut ids = state.store.batch_execution_ids(id)?;
        if ids.is_empty() {
            ids = state
                .store
                .enable_batch_executions(&row.task, event("batch_enabled").at)?;
        }
        if row.task.phase() == Phase::Queued {
            self.wake_batch_executions(&mut state, &ids)?;
        }
        Ok(row
            .task
            .hold()
            .map_or(Action::Nothing, |_| Action::Wait(WaitReason::Hold)))
    }

    pub(super) fn wake_batch_executions(
        &self,
        state: &mut State,
        ids: &[String],
    ) -> Result<(), ServiceError> {
        for id in ids {
            let row = self.lookup(state, id)?;
            state.remove_capacity_waiter(id);
            if row.task.run().is_none()
                && row.task.hold().is_none()
                && row.task.question().is_none()
                && matches!(
                    row.task.phase(),
                    Phase::Queued | Phase::Working | Phase::Reviewing
                )
            {
                state.enqueue_capacity(&row.task)?;
            }
            state.schedule.wake(
                id,
                Instant::now(),
                Priority::Wake.for_phase(row.task.phase()),
            );
        }
        self.wake.notify_one();
        Ok(())
    }

    pub(super) fn publish_batch_progress(
        &self,
        state: &mut State,
        id: &str,
    ) -> Result<bool, ServiceError> {
        let Some(shard) = state.store.batch_execution(id)? else {
            return Ok(false);
        };
        let parent = self.lookup(state, &shard.task)?;
        self.publish(&shard.task, parent.version);
        if parent.task.phase() == Phase::Done {
            self.wake_dependents(state, &shard.task);
        }
        self.wake_task(
            state,
            &shard.task,
            parent.version,
            Priority::Wake.for_phase(parent.task.phase()),
        );
        Ok(true)
    }

    pub(super) async fn record_batch_callback(
        &self,
        id: &str,
        instance: &str,
        credential: &[u8; 32],
        report: WaveComplete,
    ) -> Result<(), ServiceError> {
        let (row, shard, leased) = {
            let state = self.state.lock().await;
            let row = self.lookup(&state, id)?;
            let shard = state
                .store
                .batch_execution(id)?
                .ok_or(CommandError::ReportDoesNotMatch)?;
            let parent = self.lookup(&state, &shard.task)?;
            if parent.task.phase() == Phase::Cancelled {
                return Err(CommandError::InvalidReportCredential.into());
            }
            if let Some(receipt) = state.store.wave_receipt(id, instance)? {
                if !receipt.authenticates(instance, credential) {
                    return Err(CommandError::InvalidReportCredential.into());
                }
                return if receipt.report() == Some(&Report::WaveComplete(report)) {
                    Ok(())
                } else {
                    Err(CommandError::ReportAlreadyReceived.into())
                };
            }
            let run = row.task.authenticate_run(instance, credential)?;
            if run.launch().role != Role::Worker
                || run.last_send_at_ms().is_none()
                || !shard.phase.wave_worker()
                || report.wave != shard.wave
            {
                return Err(CommandError::ReportDoesNotMatch.into());
            }
            let limit = state
                .store
                .batch_config(&shard.task)?
                .ok_or(ServiceError::Missing)?
                .wave_size;
            (
                row,
                shard.clone(),
                state.store.read_wave(&shard, false, limit)?,
            )
        };
        let ids = leased
            .iter()
            .filter(|item| item.state == "leased")
            .map(|item| item.id.as_str())
            .collect();
        if report.summary.trim().is_empty() || !valid_outcomes(ids, report.outcomes(), true) {
            return Err(ServiceError::ReportInput(
                "wave_complete requires a summary and exactly one outcome for each leased item"
                    .into(),
            ));
        }
        let previous = shard.head.as_ref().ok_or(StoreError::StaleTask)?;
        let require_commit = wave_requires_commit(&row.task, &shard, previous, &report)?;
        self.verify_batch_head(&row.task, &report.head, Some(previous), require_commit)
            .await?;
        let mut updated = row.task.clone();
        let head = report.head.clone();
        updated.record_wave_report(instance, credential, report.clone())?;
        let items: Vec<_> = report
            .outcomes()
            .map(|outcome| ItemResult {
                outcome,
                head: &head,
            })
            .collect();
        let mut audit = event("batch_wave_reported");
        audit.detail =
            serde_json::json!({"wave":report.wave,"head":head,"workerSummary":report.summary})
                .to_string();
        self.save_batch_change(
            &row,
            &updated,
            &audit,
            None,
            WaveChange::Report {
                head: &head,
                items: &items,
            },
        )
        .await?;
        Ok(())
    }

    pub(super) async fn surface_batch_exceptions(
        &self,
        row: &TaskRow,
        shard: &Execution,
        head: &Head,
        has_failures: bool,
    ) -> Result<Option<Action>, ServiceError> {
        if row.task.batch_exceptions_accepted() {
            return Ok(None);
        }
        if has_failures {
            return self.ask_batch_exceptions(row, shard, head).await.map(Some);
        }

        let mut state = self.state.lock().await;
        let key = format!("{BATCH_EXCEPTION_NOTICE_PREFIX}{}-{}", shard.id, shard.wave);
        if state.store.has_tell_request(&key)? {
            return Ok(None);
        }
        let exceptions = state
            .store
            .batch_exceptions(&shard.task, Some(shard.index))?;
        if exceptions.is_empty() {
            return Ok(None);
        }
        let parent = self.lookup(&state, &shard.task)?;
        let (project, _, _) = state
            .settings
            .project_for_task(parent.task.identity())
            .ok_or(ServiceError::Project)?;
        let project = project.to_owned();
        let mut notice = format!(
            "Batch Exceptions for {} shard {}\n\nSkipped items\n",
            parent.reference(),
            shard.index,
        );
        append_batch_exceptions(&mut notice, &exceptions);
        notice.push_str("\nThe shard can proceed without a planner decision.");
        let direct = parent
            .task
            .identity()
            .origin_thread
            .as_deref()
            .filter(|origin| !crate::web::mcp_tokens::is_mcp_actor(origin));
        if state.store.queue_internal_tell(
            &project,
            &TellSubmission {
                key: &key,
                sender: "",
                direct,
                reply_to: None,
                from_project: &project,
                text: &notice,
                recorded_at: event("batch_exceptions").at,
                no_live_planners: &[],
            },
        )? {
            self.tell_wake.notify_one();
        }
        Ok(None)
    }

    async fn ask_batch_exceptions(
        &self,
        row: &TaskRow,
        shard: &Execution,
        head: &Head,
    ) -> Result<Action, ServiceError> {
        let exceptions = self
            .state
            .lock()
            .await
            .store
            .batch_exceptions(&shard.task, Some(shard.index))?;
        let mut prompt = format!("Shard {} has unresolved batch exceptions.\n", shard.index);
        append_batch_exceptions(&mut prompt, &exceptions);
        let mut updated = row.task.clone();
        let question = updated
            .ask_batch_exceptions(head.clone(), prompt)
            .ok_or(StoreError::StaleTask)?;
        self.save(row, updated, &event("batch_exceptions")).await?;
        Ok(Action::Ask(question))
    }

    pub(super) async fn verify_batch_publication(
        &self,
        id: &str,
        instance: &str,
        credential: &[u8; 32],
        pull: &nucleus_core::PullRequest,
    ) -> Result<(), ServiceError> {
        let (row, shard, wave_review) = {
            let state = self.state.lock().await;
            let Some(shard) = state.store.batch_execution(id)? else {
                return Ok(());
            };
            let row = self.lookup(&state, id)?;
            row.task.authenticate_run(instance, credential)?;
            let config = state
                .store
                .batch_config(&shard.task)?
                .ok_or(ServiceError::Missing)?;
            (row, shard, config.review_mode == "wave")
        };
        let first = row.task.pull_request().is_none();
        if shard.phase != ShardPhase::PrPublishing
            || (first && !wave_review && shard.head.as_ref() != Some(&pull.head))
        {
            return Err(CommandError::ReportDoesNotMatch.into());
        }
        self.verify_batch_head(&row.task, &pull.head, None, false)
            .await?;
        if first || row.task.work_instruction().is_none() {
            let identity = row.task.identity();
            let branches = nucleus_forge::Branches::new(
                &identity.repository,
                &identity.base,
                &format!("ns-{}", identity.id),
            )?;
            let target = branches.target(&pull.url)?;
            self.check_forge_ready()?;
            if !crate::pass::capture_forge(
                self,
                self.forge.open_reviewable(&target, &pull.head).await,
            )? {
                return Err(ServiceError::ReportInput(
                    "batch publication needs an open non-draft pull request at the shard head"
                        .into(),
                ));
            }
        }
        Ok(())
    }

    pub(super) async fn verify_batch_head(
        &self,
        task: &Task,
        head: &Head,
        previous: Option<&Head>,
        require_commit: bool,
    ) -> Result<(), ServiceError> {
        let identity = task.identity();
        let route = self.project_for(identity).await?;
        let work = self.worktrees();
        let checkout = work.registered(&route.checkout, &identity.repository, &identity.id)?;
        let (head, previous) = (head.clone(), previous.cloned());
        let verified = self
            .checkout_job(
                &checkout,
                "verifying a batch commit",
                Limit::Check,
                move |checkout| {
                    if checkout.observe()? != nucleus_core::Workspace::Clean(head.clone()) {
                        return Ok(false);
                    }
                    match previous {
                        Some(previous) if previous == head => Ok(!require_commit),
                        Some(previous) => checkout.contains_in_graph(
                            &previous,
                            &head,
                            nucleus_work::CommitGraph::Original,
                        ),
                        None => Ok(true),
                    }
                },
            )
            .await?;
        if !verified {
            return Err(ServiceError::ReportInput(
                "report head must match the clean shard checkout and preserve its prior wave"
                    .into(),
            ));
        }
        Ok(())
    }

    pub(super) async fn save_batch_change(
        &self,
        row: &TaskRow,
        task: &Task,
        audit: &EventDraft,
        group: Option<&str>,
        change: WaveChange<'_>,
    ) -> Result<i64, ServiceError> {
        let mut state = self.state.lock().await;
        let allowance = state.allowance_transition(&row.task, task, &audit.kind);
        let version = state
            .store
            .save_batch_wave(row, task, audit, group, allowance, change)?;
        if group.is_some() {
            self.profile_usage_changes.send_replace(());
        }
        self.task_committed(&mut state, row, task, audit, version);
        Ok(version)
    }

    pub(super) async fn batch_execution(
        &self,
        id: &str,
    ) -> Result<Option<Execution>, ServiceError> {
        Ok(self.state.lock().await.store.batch_execution(id)?)
    }
}

impl State {
    pub(super) fn first_launch(&self, task: &Task) -> Result<bool, StoreError> {
        if !task.first_launch() {
            return Ok(false);
        }
        let id = &task.identity().id;
        let shard = self.store.batch_execution(id)?;
        self.store
            .batch_first_launch(shard.as_ref().map_or(id, |shard| &shard.task))
    }

    pub(super) fn batch_launch_wait(
        &self,
        task: &Task,
    ) -> Result<Option<WaitReason>, ServiceError> {
        let Some(shard) = self.store.batch_execution(&task.identity().id)? else {
            return Ok(None);
        };
        let parent = self
            .store
            .row(&shard.task)?
            .ok_or(StoreError::StaleTask)?
            .task;
        if parent.hold().is_some() || parent.phase().is_terminal() {
            return Ok(Some(WaitReason::Hold));
        }
        if parent.question().is_some() {
            return Ok(Some(WaitReason::Question));
        }
        if crate::profiles::usage(self) == nucleus_core::profiles::UsageLevel::Low
            && self
                .store
                .usage_permission(&shard.task)?
                .is_some_and(|decision| {
                    !decision.withdrawn
                        && decision.answer.as_ref().is_none_or(|answer| {
                            answer.input.option_id != nucleus_store::planning::USAGE_APPROVE
                        })
                })
        {
            return Ok(Some(WaitReason::UsagePermission));
        }
        Ok(None)
    }

    /// The live reason a shard is not running, through the real launch gates.
    ///
    /// A queued shard waits in the scheduler's capacity queue without a stored
    /// wait ever being recorded, so the stored wait alone always reads empty.
    /// The slot check below is the same accounting the launch pass runs before
    /// admitting, so the shard view matches the pass outcome.
    fn shard_wait(&self, row: &TaskRow) -> Result<Option<WaitReason>, ServiceError> {
        let task = &row.task;
        if let Some(wait) = self.effective_wait(task)? {
            // A Working shard with no active role is between launches even when
            // an earlier pass recorded a capacity wait at the slot gate, which
            // only gates the next launch.
            let launched = task
                .run()
                .is_some_and(|run| !run.revoked() && run.report().is_none());
            if wait == WaitReason::Capacity && task.phase() == Phase::Working && !launched {
                return Ok(Some(WaitReason::Starting));
            }
            return Ok(Some(wait));
        }
        if task.hold().is_some() || task.phase().is_terminal() {
            return Ok(None);
        }
        if let Some(wait) = self.batch_launch_wait(task)? {
            return Ok(Some(wait));
        }
        if task
            .run()
            .is_some_and(|run| !run.revoked() && run.report().is_none())
        {
            return Ok(None);
        }
        if task.phase() == Phase::Working {
            // Admitted but between launches: the next wave has no run yet.
            // This wins over a full slot, which only gates the next launch.
            return Ok(Some(WaitReason::Starting));
        }
        if matches!(task.phase(), Phase::Queued | Phase::Reviewing)
            && self.shard_slot_blocked(task)?
        {
            return Ok(Some(WaitReason::Capacity));
        }
        Ok(None)
    }

    /// The launch pass's slot gates, read live so `next` matches the pass outcome.
    fn shard_slot_blocked(&self, task: &Task) -> Result<bool, ServiceError> {
        if !self.dispatch_mode().allows_launch(self.first_launch(task)?) {
            return Ok(false);
        }
        let Some((project_id, project, _)) = self.settings.project_for_task(task.identity()) else {
            return Ok(false);
        };
        if project.archived {
            return Ok(false);
        }
        let repositories: Vec<String> = project
            .repositories
            .iter()
            .map(|repo| repo.origin.clone())
            .collect();
        if self
            .store
            .occupied_project_slots(&task.identity().id, &repositories)?
            >= self.settings.project_slots(project_id)
        {
            return Ok(true);
        }
        let limits = crate::slot_limits(self);
        let occupied = self.store.occupied_slots(&task.identity().id)?;
        Ok(limits.blocks(occupied, task.weight()).is_some())
    }
}

fn wave_requires_commit(
    task: &Task,
    shard: &Execution,
    previous: &Head,
    report: &WaveComplete,
) -> Result<bool, CommandError> {
    let reworking = shard.phase == ShardPhase::WaveChanges;
    let unchanged_allowed = reworking
        && report.code_changed == Some(false)
        && matches!(
            task.verdict(),
            Some(Verdict::Reviewed {
                decision: Review::Changes,
                no_code_defect: true,
                ..
            })
        );
    if report.code_changed == Some(false) && &report.head != previous {
        return Err(CommandError::ReportDoesNotMatch);
    }
    let new_revision_required = reworking
        && matches!(task.verdict(),
            Some(Verdict::Reviewed { head, .. }) if head == previous
        );
    Ok((!report.done_ids.is_empty() || new_revision_required) && !unchanged_allowed)
}

pub(super) fn append_batch_exceptions(text: &mut String, exceptions: &[ShardException]) {
    for item in exceptions {
        let reason = item.reason.as_deref().unwrap_or_default();
        let _ = writeln!(
            text,
            "- {} ({}, {} attempts) {}",
            item.id, item.state, item.attempts, reason
        );
    }
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct BatchSummary {
    shard_count: i64,
    shard_states: ShardStateCounts,
    total_items: i64,
    done_items: i64,
    failed_items: i64,
    review_mode: String,
    #[serde(flatten)]
    counts: nucleus_store::batch::ItemCounts,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ShardStateCounts {
    running: i64,
    waiting_capacity: i64,
    queued: i64,
    in_review: i64,
    done: i64,
    blocked_or_error: i64,
}

pub(super) struct BatchProjection {
    pub(super) summary: Option<BatchSummary>,
    pub(super) shards: Vec<ShardView>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ShardView {
    shard_index: i64,
    phase: String,
    current_wave: i64,
    reviewed_wave: i64,
    reviewed_head: Option<String>,
    head: Option<String>,
    pr: Option<serde_json::Value>,
    item_counts: nucleus_store::batch::ItemCounts,
    active_role: Option<Role>,
    wait_reason: Option<WaitReason>,
    question: Option<nucleus_core::Question>,
}

pub(super) fn projection(state: &State, id: &str) -> Result<BatchProjection, ServiceError> {
    let Some(config) = state.store.batch_config(id)? else {
        return Ok(BatchProjection {
            summary: None,
            shards: Vec::new(),
        });
    };
    let shards = shards(state, id)?;
    let counts = state.store.batch_item_counts(id, None)?;
    Ok(BatchProjection {
        summary: Some(BatchSummary {
            shard_count: config.shard_count,
            shard_states: shard_state_counts(&shards),
            total_items: config.total_items,
            done_items: counts.done + counts.approved,
            failed_items: counts.failed,
            review_mode: config.review_mode,
            counts,
        }),
        shards,
    })
}

fn shard_state_counts(shards: &[ShardView]) -> ShardStateCounts {
    let mut counts = ShardStateCounts {
        running: 0,
        waiting_capacity: 0,
        queued: 0,
        in_review: 0,
        done: 0,
        blocked_or_error: 0,
    };
    for shard in shards {
        match shard.phase.as_str() {
            "blocked" | "error" => counts.blocked_or_error += 1,
            "done" | "cancelled" => counts.done += 1,
            _ if shard.active_role.is_some() => counts.running += 1,
            _ if shard.wait_reason == Some(WaitReason::Capacity) => {
                counts.waiting_capacity += 1;
            }
            // Between launches: admitted with no run yet, so not queued.
            _ if shard.wait_reason == Some(WaitReason::Starting) => counts.running += 1,
            "wave_reviewing" | "pr_reviewing" => counts.in_review += 1,
            _ => counts.queued += 1,
        }
    }
    counts
}

pub(super) fn shards(state: &State, id: &str) -> Result<Vec<ShardView>, ServiceError> {
    let mut executions = std::collections::HashMap::new();
    for id in state.store.batch_execution_ids(id)? {
        let execution = state
            .store
            .batch_execution(&id)?
            .ok_or(StoreError::StaleTask)?;
        let row = state.store.row(&id)?.ok_or(StoreError::StaleTask)?;
        executions.insert(execution.index, row);
    }
    let mut views = Vec::new();
    for shard in state.store.batch_shards(id)? {
        let row = executions.get(&shard.index);
        let active_role = row
            .and_then(|row| row.task.run())
            .filter(|run| !run.revoked() && run.report().is_none())
            .map(|run| run.launch().role);
        let question = row.and_then(|row| row.task.question()).cloned();
        let wait_reason = match row {
            None => None,
            Some(_) if question.is_some() => Some(WaitReason::Question),
            Some(row) => state.shard_wait(row)?,
        };
        views.push(ShardView {
            shard_index: shard.index,
            phase: shard.phase,
            current_wave: shard.current_wave,
            reviewed_wave: shard.reviewed_wave,
            reviewed_head: shard.reviewed_head,
            head: shard.head,
            pr: shard.pr,
            item_counts: state.store.batch_item_counts(id, Some(shard.index))?,
            active_role,
            wait_reason,
            question,
        });
    }
    Ok(views)
}

impl Service {
    pub(super) fn batch_target(
        &self,
        state: &State,
        parent: &TaskRow,
        requested: Option<i64>,
        command: Option<&nucleus_core::Command>,
    ) -> Result<String, ServiceError> {
        let mut candidates = Vec::new();
        let ids = state
            .store
            .batch_execution_ids(&parent.task.identity().id)?;
        for id in ids {
            let execution = state
                .store
                .batch_execution(&id)?
                .ok_or(StoreError::StaleTask)?;
            if requested.is_some_and(|index| index != execution.index) {
                continue;
            }
            let row = self.lookup(state, &id)?;
            if requested.is_some() {
                return Ok(id);
            }
            let eligible = match command {
                Some(nucleus_core::Command::Answer(_)) => row.task.question().is_some(),
                Some(command) => {
                    let mut task = row.task.clone();
                    let authority = nucleus_core::Authority::Operator {
                        actor: "batch-preflight".into(),
                    };
                    matches!(
                        task.command(
                            command.clone(),
                            &authority,
                            &state.command_observation(&row)
                        ),
                        Ok(()) | Err(CommandError::HeadUnverified)
                    )
                }
                None => state.recheckable(&row.task),
            };
            if eligible {
                candidates.push((execution.index, id));
            }
        }
        if let Some(index) = requested {
            let exists = state
                .store
                .batch_shards(&parent.task.identity().id)?
                .iter()
                .any(|shard| shard.index == index);
            if !exists {
                return Err(ServiceError::ReportInput("invalid shard index".into()));
            }
        }
        match candidates.as_slice() {
            [(_, id)] => Ok(id.clone()),
            [] => match command {
                None => Err(ServiceError::RecheckUnavailable),
                Some(nucleus_core::Command::Answer(_)) => {
                    Err(CommandError::AnswerDoesNotMatch.into())
                }
                _ => Err(ServiceError::ReportInput(
                    "no shard is eligible for this action".into(),
                )),
            },
            _ => Err(ServiceError::ReportInput(format!(
                "multiple shards are eligible: {}; pass --shard <INDEX>",
                candidates
                    .iter()
                    .map(|(index, _)| index.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    async fn authorize_batch_planner(
        &self,
        parent: &Task,
        authority: &nucleus_core::Authority,
    ) -> Result<(), ServiceError> {
        if let nucleus_core::Authority::Planner { actor } = authority
            && !crate::web::mcp_tokens::is_mcp_actor(actor)
            && !self.is_task_planner(parent, actor).await?
        {
            return Err(ServiceError::PlannerAuthorityRefused);
        }
        Ok(())
    }

    pub(super) async fn batch_command(
        &self,
        id: &str,
        shard: Option<i64>,
        authority: &nucleus_core::Authority,
        command: nucleus_core::Command,
        session: Option<&crate::acp::WriteAccess>,
        scope: &crate::web::ControllerScope,
    ) -> Result<TaskRow, ServiceError> {
        let fence = self.command_fence(id, session.is_some()).await?;
        self.storage.database().verify()?;
        let parent = {
            let state = self.state.lock().await;
            let parent = self.command_row(&state, id, scope, session)?;
            state.command_authority(authority)?;
            if state.store.batch_execution(id)?.is_some() {
                return Err(ServiceError::Missing);
            }
            let is_batch = state.store.is_batch(id)?;
            if is_batch
                && state
                    .settings
                    .project_for_task(parent.task.identity())
                    .is_none()
            {
                return Err(ServiceError::Project);
            }
            is_batch.then_some(parent)
        };
        if let Some(parent) = &parent {
            self.authorize_batch_planner(&parent.task, authority)
                .await?;
        }
        let target = {
            let state = self.state.lock().await;
            let parent = self.command_row(&state, id, scope, session)?;
            state.command_authority(authority)?;
            if !state.store.is_batch(id)? {
                if shard.is_some() {
                    return Err(ServiceError::ReportInput(
                        "--shard requires a batch task".into(),
                    ));
                }
                None
            } else if shard.is_none()
                && matches!(command, nucleus_core::Command::Answer(_))
                && parent.task.question().is_some()
            {
                None
            } else {
                Some(self.batch_target(&state, &parent, shard, Some(&command))?)
            }
        };
        if let Some(target) = target {
            let call = crate::CommandCall {
                id: &target,
                parent: Some(id),
                automatic_shard: shard.is_none(),
                authority,
                command,
                brief_version: None,
                session,
                scope,
            };
            self.run_command(&call).await?;
            let state = self.state.lock().await;
            self.command_row(&state, id, scope, session)
        } else {
            drop(fence);
            self.command_with_session(id, authority, command, None, session, scope)
                .await
        }
    }

    pub(super) async fn batch_recheck(
        &self,
        id: &str,
        shard: Option<i64>,
        version: i64,
        authority: &nucleus_core::Authority,
        session: Option<&crate::acp::WriteAccess>,
        scope: &crate::web::ControllerScope,
    ) -> Result<TaskRow, ServiceError> {
        let fence = self.command_fence(id, session.is_some()).await?;
        self.storage.database().verify()?;
        let parent = {
            let state = self.state.lock().await;
            let parent = self.command_row(&state, id, scope, session)?;
            state.command_authority(authority)?;
            if state.store.batch_execution(id)?.is_some() {
                return Err(ServiceError::Missing);
            }
            let is_batch = state.store.is_batch(id)?;
            if is_batch
                && state
                    .settings
                    .project_for_task(parent.task.identity())
                    .is_none()
            {
                return Err(ServiceError::Project);
            }
            is_batch.then_some(parent)
        };
        if let Some(parent) = &parent {
            self.authorize_batch_planner(&parent.task, authority)
                .await?;
        }
        let state = self.state.lock().await;
        let parent = self.command_row(&state, id, scope, session)?;
        state.command_authority(authority)?;
        if !state.store.is_batch(id)? {
            if shard.is_some() {
                return Err(ServiceError::ReportInput(
                    "--shard requires a batch task".into(),
                ));
            }
            drop(state);
            drop(fence);
            return self.recheck(id, version, authority, session, scope).await;
        }
        if parent.version != version {
            return Err(ServiceError::RecheckUnavailable);
        }
        let target = self.batch_target(&state, &parent, shard, None)?;
        drop(state);
        let _shard_fence = self.command_fence(&target, session.is_some()).await?;
        let mut state = self.state.lock().await;
        let parent = self.command_row(&state, id, scope, session)?;
        state.command_authority(authority)?;
        if parent.version != version {
            return Err(ServiceError::RecheckUnavailable);
        }
        if self.batch_target(&state, &parent, shard, None)? != target {
            return Err(StoreError::StaleTask.into());
        }
        let row = self.lookup(&state, &target)?;
        if !state.recheckable(&row.task) {
            return Err(ServiceError::RecheckUnavailable);
        }
        crate::acp::recheck_parent_delivery(&mut state, &row)?;
        state.schedule.recheck(&target, Instant::now());
        self.wake.notify_one();
        Ok(parent)
    }
}
