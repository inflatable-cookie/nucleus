//! Merge execution, operator merge handoff, and pre-start cancelled check reruns.

mod runners;

#[cfg(test)]
use std::sync::atomic::Ordering;
use std::{collections::BTreeSet, ops::ControlFlow, time::SystemTime};

use nucleus_core::{
    Action, CheckState, Forge, Head, Observation, Observed, Phase, PreStartCancelled, Question,
    Repair, RunnerShortage, Task, Verdict, WaitReason, WorkflowRunRef, decide,
};
use nucleus_forge::{ForgeError, MergeAttempt, MergeWrite, PullTarget, RerunWrite};
use nucleus_store::{
    CheckRerunBinding, CheckRerunBlock, CheckRerunClaim, CheckRerunRecord, DispatchMode,
    MergeAnswer, MergeBinding, MergeBlock, MergeClaim, StoreError, TaskRow,
};
use tokio::sync::RwLockReadGuard;

use super::{ReconcileEvidence, capture_forge, record_forge_failure, seen, superseded};
use crate::{Service, ServiceError, event, now_ms, project::ProjectRoute};

enum RerunBatch {
    Exhausted,
    AllRefused,
}

/// The pre-start run to send next: one still without an outcome, else the one
/// after the last sent.
fn next_pre_start_run(
    earlier: Option<&CheckRerunRecord>,
    runs: &[WorkflowRunRef],
) -> Option<WorkflowRunRef> {
    let unsettled = |run: &&WorkflowRunRef| earlier.is_some_and(|sent| sent.is_unsettled(**run));
    let last = earlier.and_then(|sent| sent.workflow_runs.last());
    runs.iter()
        .find(unsettled)
        .or_else(|| {
            runs.iter()
                .find(|run| last.is_some_and(|last| run.run_id > last.run_id))
        })
        .or_else(|| runs.first())
        .copied()
}

impl Service {
    pub(super) async fn merge(
        &self,
        row: &TaskRow,
        target: &PullTarget,
        mut observation: Observation,
        intent: ControlFlow<MergeBlock, &Head>,
    ) -> Result<Action, ServiceError> {
        if intent == ControlFlow::Break(MergeBlock::NotDue) {
            return Ok(Action::Wait(WaitReason::ForgeUnknown));
        }
        let _fence = self.effect(row).await?;
        let task = &row.task;
        let route = self.project_for(task.identity()).await?;
        if route.slots.is_none() {
            return Ok(Action::Wait(WaitReason::ProjectArchived));
        }
        let head = match intent {
            ControlFlow::Break(block) => {
                let _projects = self.merge_project(row, &route).await?;
                return self.hand_over_merge(row, &observation.forge, block).await;
            }
            ControlFlow::Continue(head) => head,
        };
        if self.dependencies_blocked(row).await? {
            return Ok(Action::Wait(WaitReason::Prerequisite));
        }
        self.require_published_approval(row, target).await?;
        if self.dispatch_mode().await == DispatchMode::Stopped {
            return Ok(Action::Wait(WaitReason::DispatchPaused));
        }
        let attempt = match self.send_merge(row, target, &route, head).await? {
            ControlFlow::Continue(attempt) => attempt,
            ControlFlow::Break(block) => {
                let _projects = self.merge_project(row, &route).await?;
                return self.hand_over_merge(row, &observation.forge, block).await;
            }
        };
        if attempt.write == MergeWrite::Withheld {
            return Ok(Action::Wait(WaitReason::DispatchPaused));
        }
        let skipped_base = attempt.skipped_base.clone();
        let (write, observed) = attempt.readback(&self.forge).await;
        let observed = capture_forge(self, observed);
        if write == MergeWrite::HeadMismatch {
            return self
                .reconcile_refused_head(row, observation, head, observed)
                .await;
        }
        let observed = observed?;
        self.verify_external_merge(task, target, &observed).await?;
        observation.forge = Observed::Known(observed);
        if let MergeWrite::Refused { .. } = write
            && let Observed::Known(Forge::Open {
                checks: checks @ CheckState::Ready,
                ..
            }) = &mut observation.forge
        {
            *checks = CheckState::Blocked;
        }
        let next = decide(task, &observation);
        let projects = self.merge_project(row, &route).await?;
        if let Some(block) = self
            .merge_handoff(task, &observation.forge, skipped_base.as_ref(), &next)
            .await?
        {
            return self.hand_over_merge(row, &observation.forge, block).await;
        }
        if let Action::RerunChecks { head, cancelled } = next {
            drop(projects);
            return self
                .rerun_pre_start_checks_fenced(row, target, observation, &head, *cancelled)
                .await;
        }
        if matches!(next, Action::Merge { .. })
            || (matches!(write, MergeWrite::Unknown | MergeWrite::Merged { .. })
                && !matches!(observation.forge, Observed::Known(Forge::Merged { .. })))
        {
            return Ok(Action::Wait(WaitReason::ForgeUnknown));
        }
        self.apply(row, &observation, next).await
    }

    async fn reconcile_refused_head(
        &self,
        row: &TaskRow,
        mut observation: Observation,
        head: &Head,
        observed: Result<Forge, ForgeError>,
    ) -> Result<Action, ServiceError> {
        let task = &row.task;
        // The refusal invalidates this approval even if project settings changed.
        let _projects = self.project_writes.read().await;
        // Persist the refused approval first. The next pass verifies a merged
        // readback against the base and source without that approval.
        observation.forge = match observed {
            Ok(Forge::Merged { .. }) => Observed::Unknown,
            other => seen(other),
        };
        let next = decide(task, &observation);
        if next == Action::Advance(Phase::Working) {
            // Returning to work retires the same approval as the mismatch path.
            return self
                .apply_with_limit(
                    row,
                    &observation,
                    next,
                    None,
                    Some(ReconcileEvidence::MergeHeadMismatch),
                    |_| Ok(()),
                )
                .await;
        }
        let mut updated = task.clone();
        if updated.merge_head_mismatched(head) {
            let next = updated.reconcile(&observation);
            let mut history = event("merge_head_changed");
            history.detail = serde_json::json!({
                "refusedHead": head, "priorVerdict": task.verdict()
            })
            .to_string();
            self.save(row, updated, &history).await?;
            return Ok(next);
        }
        Ok(Action::Wait(WaitReason::ForgeUnknown))
    }

    /// Hold the project route stable only while applying merge evidence locally.
    async fn merge_project(
        &self,
        row: &TaskRow,
        route: &ProjectRoute,
    ) -> Result<RwLockReadGuard<'_, ()>, ServiceError> {
        let projects = self.project_writes.read().await;
        if self.project_for(row.task.identity()).await? != *route {
            return Err(StoreError::StaleTask.into());
        }
        Ok(projects)
    }

    pub(super) async fn rerun_pre_start_checks(
        &self,
        row: &TaskRow,
        target: &PullTarget,
        observation: Observation,
        head: &Head,
        cancelled: PreStartCancelled,
    ) -> Result<Action, ServiceError> {
        let _fence = self.effect(row).await?;
        self.rerun_pre_start_checks_fenced(row, target, observation, head, cancelled)
            .await
    }

    async fn rerun_shortage(
        &self,
        row: &TaskRow,
        target: &PullTarget,
        observation: Observation,
        head: &Head,
        shortage: RunnerShortage,
        workflow_runs: Vec<WorkflowRunRef>,
    ) -> Result<Action, ServiceError> {
        // A run can move between the two kinds as its evidence is read.
        let observed = workflow_runs
            .iter()
            .chain(
                shortage
                    .unexplained
                    .iter()
                    .flat_map(|unexplained| &unexplained.workflow_runs),
            )
            .copied()
            .collect::<Vec<_>>();
        match self
            .retry_runner_shortage(row, target, head, &shortage, &workflow_runs, &observed)
            .await?
        {
            ControlFlow::Continue(waiting) => match shortage.unexplained {
                Some(unexplained)
                    if !shortage.checks_pending
                        && matches!(waiting, Action::WaitForGitHubRunners { .. }) =>
                {
                    self.rerun_beside_shortage(
                        row,
                        target,
                        observation,
                        head,
                        *unexplained,
                        &observed,
                        waiting,
                    )
                    .await
                }
                _ => Ok(waiting),
            },
            ControlFlow::Break(failed) => {
                self.fall_back_from_pre_start_cancellation(row, observation, failed)
                    .await
            }
        }
    }

    async fn rerun_pre_start_checks_fenced(
        &self,
        row: &TaskRow,
        target: &PullTarget,
        mut observation: Observation,
        head: &Head,
        cancelled: PreStartCancelled,
    ) -> Result<Action, ServiceError> {
        let PreStartCancelled {
            checks,
            workflow_runs,
            runner_shortage,
        } = cancelled;
        if let Some(shortage) = runner_shortage {
            return self
                .rerun_shortage(row, target, observation, head, shortage, workflow_runs)
                .await;
        }
        let task = &row.task;
        let id = &task.identity().id;
        let url = &task.pull_request().ok_or(ServiceError::Input)?.url;
        if self
            .shortage_record(row, head)
            .await?
            .is_some_and(|record| !record.sent().is_empty())
        {
            // The shortage left the gate, but its reruns may still be in flight.
            let observed = workflow_runs.clone();
            let cancelled = PreStartCancelled {
                checks,
                workflow_runs,
                runner_shortage: None,
            };
            let waiting = if self.dispatch_mode().await == DispatchMode::Stopped {
                WaitReason::DispatchPaused
            } else {
                WaitReason::ChecksPending
            };
            return self
                .rerun_beside_shortage(
                    row,
                    target,
                    observation,
                    head,
                    cancelled,
                    &observed,
                    Action::Wait(waiting),
                )
                .await;
        }
        let earlier = self.state.lock().await.store.check_reruns(id, url, head)?;
        if let Some(block) =
            earlier.and_then(|record| record.block(&workflow_runs, self.merge_now()))
        {
            return match block {
                CheckRerunBlock::Waiting => Ok(Action::Wait(WaitReason::ChecksPending)),
                CheckRerunBlock::Exhausted => {
                    self.fall_back_from_pre_start_cancellation(row, observation, checks)
                        .await
                }
            };
        }
        if self.dispatch_mode().await == DispatchMode::Stopped {
            return Ok(Action::Wait(WaitReason::DispatchPaused));
        }
        let outcome = self
            .send_check_reruns(target, id, url, head, &checks, &workflow_runs, false)
            .await?;
        match outcome {
            ControlFlow::Break(action) => Ok(action),
            ControlFlow::Continue(RerunBatch::Exhausted) => {
                self.fall_back_from_pre_start_cancellation(row, observation, checks)
                    .await
            }
            ControlFlow::Continue(RerunBatch::AllRefused) => {
                // Every rerun POST was refused by GitHub (e.g. missing actions:write
                // or the workflow run is already in progress). Re-read once before
                // waking the worker so a concurrent manual rerun or transient read
                // error does not trigger work.
                match capture_forge(self, self.forge.observe_merge_with_base(target).await) {
                    Ok((fresh, _))
                        if matches!(
                            &fresh,
                            Forge::Open { checks: CheckState::PreStartCancelled(cancelled), .. }
                                if cancelled.runner_shortage.is_none()
                        ) =>
                    {
                        observation.forge = Observed::Known(fresh);
                        self.fall_back_from_pre_start_cancellation(row, observation, checks)
                            .await
                    }
                    Ok((fresh, _)) => {
                        observation.forge = Observed::Known(fresh);
                        let next = decide(task, &observation);
                        match next {
                            Action::Merge { .. } | Action::RerunChecks { .. } => {
                                Ok(Action::Wait(WaitReason::ChecksPending))
                            }
                            _ => self.apply(row, &observation, next).await,
                        }
                    }
                    Err(_) => Ok(Action::Wait(WaitReason::ForgeUnknown)),
                }
            }
        }
    }

    /// Give cancellations without runner evidence their own bounded reruns on a
    /// head that has, or had, a shortage in another run. Only one rerun is in flight on the head:
    /// a run is sent alone, and the next waits until GitHub refuses it or shows
    /// its next attempt. Once spent, they reach the worker when the shortage
    /// ends or its budget runs out.
    #[expect(
        clippy::too_many_arguments,
        reason = "one pass's evidence for both kinds of rerun"
    )]
    async fn rerun_beside_shortage(
        &self,
        row: &TaskRow,
        target: &PullTarget,
        observation: Observation,
        head: &Head,
        unexplained: PreStartCancelled,
        observed: &[WorkflowRunRef],
        waiting: Action,
    ) -> Result<Action, ServiceError> {
        let PreStartCancelled {
            checks,
            workflow_runs,
            ..
        } = unexplained;
        let task = &row.task;
        let id = &task.identity().id;
        let url = &task.pull_request().ok_or(ServiceError::Input)?.url;
        let earlier = self.state.lock().await.store.check_reruns(id, url, head)?;
        let Some(run) = next_pre_start_run(earlier.as_ref(), &workflow_runs) else {
            return Ok(waiting);
        };
        let block = earlier.and_then(|record| record.block(&[run], self.merge_now()));
        let expired = self
            .shortage_record(row, head)
            .await?
            .is_some_and(|record| self.merge_now() >= record.expires_ms());
        let shortage_gates = matches!(waiting, Action::WaitForGitHubRunners { .. });
        let for_worker = match block {
            Some(CheckRerunBlock::Exhausted) if expired || !shortage_gates => true,
            Some(_) => return Ok(waiting),
            None => {
                let unsettled = self
                    .rerun_unsettled(row, target, head, observed, Some(run))
                    .await?;
                if unsettled && !expired {
                    return Ok(waiting);
                }
                unsettled
            }
        };
        if for_worker {
            return self
                .fall_back_from_pre_start_cancellation(row, observation, checks)
                .await;
        }
        if self.dispatch_mode().await != DispatchMode::Stopped {
            // Each claim is counted, so any outcome leaves these reruns bounded.
            let _ = self
                .send_check_reruns(target, id, url, head, &checks, &[run], true)
                .await?;
        }
        Ok(waiting)
    }

    /// Send one counted batch. `when_idle` first confirms that nothing on the
    /// head is running and that these runs are still at the observed attempts.
    #[expect(clippy::too_many_arguments, reason = "one rerun batch and its guard")]
    async fn send_check_reruns(
        &self,
        target: &PullTarget,
        id: &str,
        url: &str,
        head: &Head,
        checks: &[String],
        workflow_runs: &[WorkflowRunRef],
        when_idle: bool,
    ) -> Result<ControlFlow<Action, RerunBatch>, ServiceError> {
        let _operation = self
            .volume
            .background
            .start("rerunning pre-start cancelled GitHub checks");
        let run_ids = workflow_runs
            .iter()
            .map(|run| run.run_id)
            .collect::<BTreeSet<_>>();
        let mut claimed: Option<CheckRerunRecord> = None;
        // Runs whose rerun GitHub accepted or may have received.
        let mut sent = BTreeSet::new();
        let mut deferred_until: Option<SystemTime> = None;
        let mut withheld = false;
        for run_id in run_ids {
            let mut claim_result: Result<Option<CheckRerunClaim>, ServiceError> = Ok(None);
            let slot = &mut claim_result;
            let already_claimed = claimed.is_some();
            let admit = async {
                if already_claimed {
                    return self.dispatch_mode().await != DispatchMode::Stopped;
                }
                let binding = CheckRerunBinding {
                    pull_url: url.to_owned(),
                    head: head.clone(),
                };
                *slot = self
                    .claim_check_rerun(id, binding, checks.to_vec(), workflow_runs.to_vec())
                    .await;
                matches!(slot, Ok(Some(CheckRerunClaim::Claimed(_))))
            };
            let write = if when_idle && !already_claimed {
                self.forge
                    .rerun_runner_shortage(target, head, run_id, workflow_runs, || admit)
                    .await
            } else {
                self.forge.rerun_failed_jobs(target, run_id, || admit).await
            };
            if !already_claimed {
                match claim_result? {
                    Some(CheckRerunClaim::Blocked(CheckRerunBlock::Waiting)) => {
                        return Ok(ControlFlow::Break(Action::Wait(WaitReason::ChecksPending)));
                    }
                    Some(CheckRerunClaim::Blocked(CheckRerunBlock::Exhausted)) => {
                        return Ok(ControlFlow::Continue(RerunBatch::Exhausted));
                    }
                    Some(CheckRerunClaim::Claimed(record)) => claimed = Some(record),
                    None => {}
                }
            }
            match write {
                RerunWrite::Queued | RerunWrite::Unknown => {
                    sent.insert(run_id);
                }
                RerunWrite::Refused { .. } => {}
                RerunWrite::Deferred { until } => {
                    deferred_until = Some(deferred_until.map_or(until, |prev| prev.max(until)));
                    break;
                }
                RerunWrite::Withheld => {
                    withheld = true;
                    break;
                }
            }
        }
        if let Some(record) = claimed.as_ref() {
            let settled = workflow_runs
                .iter()
                .filter(|run| !sent.contains(&run.run_id))
                .copied()
                .collect::<Vec<_>>();
            let now = self.merge_now();
            let mut state = self.state.lock().await;
            if deferred_until.is_some() && sent.is_empty() {
                state.store.defer_check_rerun(id, record, now)?;
            } else if !settled.is_empty() {
                state.store.settle_check_rerun(id, record, settled, now)?;
            }
        }
        if let Some(until) = deferred_until {
            let error = ForgeError::Deferred { until };
            record_forge_failure(self, &error);
            return Err(error.into());
        }
        if !sent.is_empty() {
            return Ok(ControlFlow::Break(Action::Wait(WaitReason::ChecksPending)));
        }
        if withheld {
            return Ok(ControlFlow::Break(Action::Wait(WaitReason::DispatchPaused)));
        }
        Ok(ControlFlow::Continue(RerunBatch::AllRefused))
    }

    async fn claim_check_rerun(
        &self,
        task: &str,
        binding: CheckRerunBinding,
        checks: Vec<String>,
        workflow_runs: Vec<WorkflowRunRef>,
    ) -> Result<Option<CheckRerunClaim>, ServiceError> {
        let mut state = self.state.lock().await;
        if state.dispatch_mode() == DispatchMode::Stopped {
            return Ok(None);
        }
        self.storage.database().verify()?;
        let at = self.merge_now();
        Ok(Some(state.store.claim_check_rerun(
            task,
            binding,
            checks,
            workflow_runs,
            at,
        )?))
    }

    async fn fall_back_from_pre_start_cancellation(
        &self,
        row: &TaskRow,
        mut observation: Observation,
        checks: Vec<String>,
    ) -> Result<Action, ServiceError> {
        if let Observed::Known(Forge::Open { checks: state, .. }) = &mut observation.forge {
            *state = CheckState::FailedRequired(checks);
        }
        let next = decide(&row.task, &observation);
        self.apply(row, &observation, next).await
    }

    /// Send the approved merge unless an earlier lost response bars it. The
    /// attempt is recorded before the PUT leaves. Commit a positive receipt
    /// before handing the attempt back for readback.
    async fn send_merge(
        &self,
        row: &TaskRow,
        target: &PullTarget,
        route: &ProjectRoute,
        head: &Head,
    ) -> Result<ControlFlow<MergeBlock, MergeAttempt>, ServiceError> {
        let task = &row.task;
        let id = &task.identity().id;
        let url = &task.pull_request().ok_or(ServiceError::Input)?.url;
        let earlier = self
            .state
            .lock()
            .await
            .store
            .merge_attempts(id, url, head)?;
        if let Some(block) = earlier.and_then(|earlier| earlier.block(None, self.merge_now())) {
            return Ok(ControlFlow::Break(block));
        }
        let _operation = self.volume.background.start("sending a GitHub merge");
        let mut claim = Ok(None);
        let slot = &mut claim;
        let attempt = self
            .forge
            .merge(
                task,
                target,
                route.require_up_to_date_base,
                |base| async move {
                    let binding = MergeBinding {
                        pull_url: url.clone(),
                        head: head.clone(),
                        base,
                    };
                    *slot = self.claim_merge(row, route, binding).await;
                    matches!(slot, Ok(Some(MergeClaim::Claimed(_))))
                },
            )
            .await
            .inspect_err(|error| record_forge_failure(self, error))?;
        match claim? {
            Some(MergeClaim::Blocked(block)) => return Ok(ControlFlow::Break(block)),
            Some(MergeClaim::Claimed(claimed)) => {
                let answer = match &attempt.write {
                    MergeWrite::Refused { .. } | MergeWrite::HeadMismatch => {
                        Some(MergeAnswer::Refused)
                    }
                    MergeWrite::Deferred { .. } => Some(MergeAnswer::Deferred),
                    MergeWrite::Merged { commit } => Some(MergeAnswer::Merged {
                        commit: commit.clone(),
                    }),
                    MergeWrite::Unknown | MergeWrite::Skipped | MergeWrite::Withheld => None,
                };
                if let Some(answer) = answer {
                    // The receipt belongs to the durable claim even if the route changed.
                    let _projects = self.project_writes.read().await;
                    let mut state = self.state.lock().await;
                    state
                        .store
                        .answer_merge_attempt(id, &claimed, answer, self.merge_now())?;
                }
            }
            None => {}
        }
        Ok(ControlFlow::Continue(attempt))
    }

    /// The last check before the merge PUT leaves: Dispatch permits it, and the
    /// attempt is on record. `None` means Dispatch is Stopped.
    async fn claim_merge(
        &self,
        row: &TaskRow,
        route: &ProjectRoute,
        binding: MergeBinding,
    ) -> Result<Option<MergeClaim>, ServiceError> {
        // The caller owns the GitHub account turn. A project reader could be
        // waiting for that turn, so yield if a project writer has queued.
        let _projects = self
            .project_writes
            .try_read()
            .map_err(|_| StoreError::StaleTask)?;
        let mut state = self.state.lock().await;
        if state.dispatch_mode() == DispatchMode::Stopped {
            return Ok(None);
        }
        let identity = row.task.identity();
        if self.lookup(&state, &identity.id)? != *row
            || self.resolve_project(&state, identity)? != *route
            || state.store.dependency_blocked(&identity.id)?
        {
            return Err(StoreError::StaleTask.into());
        }
        self.storage.database().verify()?;
        let at = self.merge_now();
        Ok(Some(state.store.claim_merge_attempt(
            &identity.id,
            binding,
            at,
        )?))
    }

    // Callers bind the observation to the task's canonical PR via PullTarget.
    pub(super) async fn merge_handoff(
        &self,
        task: &Task,
        forge: &Observed<Forge>,
        base: Option<&Head>,
        ordinary: &Action,
    ) -> Result<Option<MergeBlock>, ServiceError> {
        let pr = match forge {
            Observed::Known(Forge::Open { pr, .. }) if task.question().is_none() => pr,
            Observed::Known(Forge::Merged { pr, .. } | Forge::Closed(pr))
                if matches!(
                    task.question(),
                    None | Some(Question::Repair(Repair::MergeReceiptContradicted))
                ) =>
            {
                pr
            }
            _ => return Ok(None),
        };
        let Some(Verdict::Reviewed {
            head,
            decision: nucleus_core::Review::Approve,
            ..
        }) = task.verdict()
        else {
            return Ok(None);
        };
        if !matches!(task.phase(), Phase::Merging | Phase::Closing)
            || task.run().is_some()
            || task.hold().is_some()
            || head != &pr.head
            || task
                .pull_request()
                .is_none_or(|current| current.head != *head)
        {
            return Ok(None);
        }
        // Ready checks still need preflight. A moved base alone yields to worker recovery.
        let base = match ordinary {
            Action::Advance(Phase::Working) | Action::Merge { .. } => None,
            _ => base,
        };
        let attempts =
            self.state
                .lock()
                .await
                .store
                .merge_attempts(&task.identity().id, &pr.url, head)?;
        Ok(attempts.and_then(|attempt| match forge {
            _ if task.phase() == Phase::Closing && attempt.receipt.is_none() => None,
            Observed::Known(Forge::Open { .. }) => {
                let moved = base.is_some_and(|tip| *tip != attempt.binding.base);
                (attempt.needs_handoff() || moved)
                    .then(|| attempt.block(base, self.merge_now()))
                    .flatten()
            }
            Observed::Known(Forge::Merged { commit, .. })
                if attempt.receipt.as_ref() == Some(commit) =>
            {
                None
            }
            _ => attempt
                .receipt
                .map(|commit| MergeBlock::ReceiptContradicted { commit }),
        }))
    }

    async fn hand_over_merge(
        &self,
        row: &TaskRow,
        forge: &Observed<Forge>,
        block: MergeBlock,
    ) -> Result<Action, ServiceError> {
        let head = &row.task.pull_request().ok_or(ServiceError::Input)?.head;
        if block == MergeBlock::NotDue || superseded(Some(head), forge) {
            return Ok(Action::Wait(WaitReason::ForgeUnknown));
        }
        if self.dispatch_mode().await == DispatchMode::Stopped {
            return Ok(Action::Wait(WaitReason::DispatchPaused));
        }
        let mut updated = row.task.clone();
        let (asked, repair, detail) = match block {
            MergeBlock::ReceiptContradicted { commit } => {
                let (state, observed) = match forge {
                    Observed::Known(Forge::Merged { commit, .. }) => ("merged", Some(commit)),
                    Observed::Known(Forge::Closed(_)) => ("closed", None),
                    Observed::Known(Forge::Open { .. }) => ("open", None),
                    _ => return Ok(Action::Wait(WaitReason::ForgeUnknown)),
                };
                let readback = observed.map_or_else(
                    || format!("shows the PR {state}"),
                    |commit| format!("shows merge commit {commit}"),
                );
                (
                    updated.ask_operator_about_merge_receipt(head),
                    Repair::MergeReceiptContradicted,
                    serde_json::json!({
                        "reason": format!("GitHub returned a merge receipt, but readback {readback} at the same head."),
                        "receiptCommit": commit, "observedHead": head,
                        "observedState": state, "observedCommit": observed, "mergeReadback": readback,
                    }),
                )
            }
            block => (
                updated.ask_operator_to_merge(head),
                Repair::MergeUnanswered,
                serde_json::json!({
                    "reason": if block == MergeBlock::BaseMoved {
                        "The base moved after a merge response was lost."
                    } else {
                        "Three merge attempts went unanswered."
                    },
                }),
            ),
        };
        if !asked {
            return Ok(Action::Wait(WaitReason::ForgeUnknown));
        }
        let mut audit = event("question_asked");
        audit.detail = detail.to_string();
        self.save(row, updated, &audit).await?;
        Ok(Action::Ask(Question::Repair(repair)))
    }

    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "tests advance the clock per service")
    )]
    fn merge_now(&self) -> u64 {
        #[cfg(test)]
        {
            let time = self.merge_time.load(Ordering::Relaxed);
            if time != 0 {
                return time;
            }
        }
        now_ms()
    }
}
