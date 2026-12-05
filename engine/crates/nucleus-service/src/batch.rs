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
use nucleus_work::WorkError;
use tokio::time::Instant;

use crate::{Service, ServiceError, State, event, schedule::Priority, volume::Limit};

pub(super) const BATCH_EXCEPTION_NOTICE_PREFIX: &str = "batch-exceptions-";

impl Service {
    pub(super) async fn advance_batch_parent(&self, row: &TaskRow) -> Result<Action, ServiceError> {
        self.ensure_project_route(row.task.identity()).await?;
        self.reconcile_live_parent(row).await?;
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
        let question = updated.ask_batch_exceptions(head.clone(), prompt);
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

    pub(super) async fn batch_execution_parent(
        &self,
        id: &str,
    ) -> Result<Option<TaskRow>, ServiceError> {
        let state = self.state.lock().await;
        state
            .store
            .batch_execution(id)?
            .map(|shard| self.lookup(&state, &shard.task))
            .transpose()
    }

    pub(super) fn batch_has_active_children(
        &self,
        state: &State,
        task: &Task,
    ) -> Result<bool, ServiceError> {
        for id in state.store.batch_execution_ids(&task.identity().id)? {
            let row = self.lookup(state, &id)?;
            let path = nucleus_work::checkout_path(
                self.storage.work().path(),
                &task.identity().repository,
                &id,
            );
            if self.active_parent_role(&row.task, &path)
                || row
                    .task
                    .run()
                    .is_some_and(|run| !run.revoked() && run.report().is_none())
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path is not general over the checkout lifetime"
    )]
    pub(super) async fn ensure_batch_parent_directory(
        &self,
        parent: &nucleus_work::Checkout<'_>,
    ) -> Result<(), WorkError> {
        self.checkout_job(
            parent,
            "preparing the batch task directory",
            Limit::Change,
            |checkout| checkout.ensure_batch_parent(),
        )
        .await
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
