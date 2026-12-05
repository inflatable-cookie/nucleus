//! One wave at a time on each shard's existing checkout.

use std::{
    collections::BTreeSet, fmt::Write as _, fs::File, io::Read, ops::ControlFlow, path::Path,
};

use nucleus_core::batch::{ShardPhase, WaveCheckpoint, WaveRecovery, recover_wave, valid_outcomes};
use nucleus_store::batch::{Execution, ItemResult, WaveChange, WavePage};
use serde::Deserialize;

use nucleus_core::{
    Action, Forge, Head, Host, Observation, Observed, Phase, Report, Run, RunState, WaitReason,
    Workspace,
};
use nucleus_hosts::{Binding, HostError, ParentRun, TaskHost};
use nucleus_store::{StoreError, TaskRow};
use nucleus_work::{Checkout, Retirement};

use super::RetireMode;
use crate::{
    Service, ServiceError, event,
    project::ProjectRoute,
    prompt::{Assignment, bound_command},
    volume::Limit,
};

pub(super) struct BatchAssignment {
    pub assignment: Assignment,
    pub page: Option<WavePage>,
    pub artifact: (&'static str, Vec<u8>),
}

#[derive(Deserialize)]
struct ScratchCheckpoint {
    head: Head,
    #[serde(flatten)]
    checkpoint: WaveCheckpoint,
}

impl Service {
    pub(super) async fn batch_worker_assignment(
        &self,
        shard: &Execution,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        workspace: &Observed<Workspace>,
        scratch: &Path,
        ticket: &Path,
    ) -> Result<Option<BatchAssignment>, ServiceError> {
        if !matches!(shard.phase, ShardPhase::Working | ShardPhase::PrPublishing)
            || row.task.pull_request().is_some()
        {
            return Ok(None);
        }
        let state = self.state.lock().await;
        let parent = self.lookup(&state, &shard.task)?;
        let brief = &parent.task.brief().text;
        let callback = bound_command(&self.report_command, "report", ticket);
        let mut text = format!(
            "Nucleus batch assignment\n\n{} — Shard {}\nCheckout: {}\nBranch: {}\nBase: {}\n\n",
            parent.reference(),
            shard.index,
            checkout.path().display(),
            checkout.branch(),
            parent.task.identity().base,
        );
        if shard.phase == ShardPhase::PrPublishing {
            let head = shard.head.as_ref().ok_or(StoreError::StaleTask)?;
            let summary = state.store.wave_summary(shard)?;
            let name = "batch-summary.json";
            let _ = write!(
                text,
                "Publish this shard at {head}. Leave the checkout clean. Find and reuse any open PR for this exact branch before opening one non-draft PR. Push only this branch. Summarize done, skipped and failed items in the PR body using `{}`. Report `{{\"work\":{{\"head\":\"{head}\",\"url\":\"PR_URL\",\"summary\":\"SUMMARY\"}}}}` on stdin to `{callback}`. Exit status zero means accepted.\n\n{brief}\n",
                scratch.join(name).display(),
            );
            let artifact = serde_json::to_vec(&summary).map_err(StoreError::from)?;
            return Ok(Some(BatchAssignment {
                assignment: crate::prompt::batch_assignment(text),
                page: None,
                artifact: (name, artifact),
            }));
        }
        let config = state
            .store
            .batch_config(&shard.task)?
            .ok_or(ServiceError::Missing)?;
        let pending = state.store.read_wave(shard, true, config.wave_size)?;
        let previous = state.store.read_wave(shard, false, config.wave_size)?;
        drop(state);
        let initial = match workspace {
            Observed::Known(Workspace::Clean(head)) => Some(head.clone()),
            _ => None,
        };
        let page = shard.page(&parent, config.shard_count, initial, pending, previous)?;
        let name = "wave.json";
        let _ = write!(
            text,
            "Wave {} of shard {}. Work on the items in `{}`. Its previous verified head is {}. The `completedInWave` entries are settled. Before editing, inspect `git status` and commits since the verified head. For a resumed wave, preserve existing work and recover its outcomes.\n\n             Commit changes locally on this branch. Each wave commit must carry a `Nucleus-Wave-Checkpoint` Git trailer with JSON keys `task`, `shard`, `wave`, `done` (item IDs), `skipped` and `failed` (objects with `id` and `reason`). Use task ID {}, shard {}, wave {}. You may also write `wave-checkpoint.json` beside the wave file with the same fields and the exact `head`.\n\n             Leave the checkout clean. Send `{{\"wave_complete\":{{\"wave\":{},\"head\":\"FULL_SHA\",\"done_ids\":[],\"skipped\":[],\"failed\":[],\"context_pressure\":false,\"summary\":\"SUMMARY\"}}}}` on stdin to `{callback}`. Cover each listed item exactly once. Set `context_pressure` if the next wave needs a fresh thread. Exit status zero means accepted. End the turn after reporting. Keep all work local until publication is assigned.\n\n",
            page.wave_number,
            shard.index,
            scratch.join(name).display(),
            page.prev_wave_head,
            shard.task,
            shard.index,
            page.wave_number,
            page.wave_number,
        );
        if shard.resume_wave {
            let prior = page.prev_wave_head.clone();
            let observed = self
                .checkout_job(
                    checkout,
                    "reading the resumed wave",
                    Limit::Check,
                    move |checkout| checkout.observe_wave(&prior),
                )
                .await?;
            let _ = writeln!(
                text,
                "Recovery checkout head: {}. Clean: {}.",
                observed.head, observed.clean
            );
        }
        if let Some(instruction) = row.task.work_instruction() {
            let _ = writeln!(text, "\nPlanner instructions\n{instruction}");
        }
        let _ = writeln!(text, "\n{brief}");
        let artifact = serde_json::to_vec(&page).map_err(StoreError::from)?;
        Ok(Some(BatchAssignment {
            assignment: crate::prompt::batch_assignment(text),
            page: Some(page),
            artifact: (name, artifact),
        }))
    }

    pub(super) async fn batch_parent_for_launch(
        &self,
        id: &str,
        role_binding: &Binding,
        continuing: bool,
    ) -> Result<ControlFlow<WaitReason, (Option<ParentRun>, Option<Binding>)>, ServiceError> {
        let parent = self
            .batch_execution_parent(id)
            .await?
            .ok_or(StoreError::StaleTask)?;
        if parent.task.hold().is_some() || parent.task.phase().is_terminal() {
            return Ok(ControlFlow::Break(WaitReason::Hold));
        }
        let identity = parent.task.identity();
        let route = self.project_for(identity).await?;
        let work = self.worktrees();
        let checkout = work.registered(&route.checkout, &identity.repository, &identity.id)?;
        let binding = route.binding(&checkout)?;
        if binding.project_id != role_binding.project_id {
            return Err(HostError::Binding.into());
        }
        if continuing {
            return Ok(ControlFlow::Continue((None, Some(binding))));
        }
        let _fence = self.effect(&parent).await?;
        self.ensure_batch_parent_directory(&checkout).await?;
        match self
            .reconcile_parent_hold(&parent, &checkout, &binding, true)
            .await?
        {
            Some(run) => Ok(ControlFlow::Continue((Some(run), Some(binding)))),
            None => Ok(ControlFlow::Break(WaitReason::Starting)),
        }
    }

    pub(super) async fn batch_report_settlement_wait(
        &self,
        row: &TaskRow,
        run: &Run,
        host: &impl TaskHost,
    ) -> Result<Option<WaitReason>, ServiceError> {
        let (seen, error, _) = self.read_current_run(row, run, host).await?;
        if let Some(error) = error {
            return Err(error.into());
        }
        Ok(match exact_state(run, &seen) {
            Some(state) if state.quiescent() && state != RunState::ReadyToSend => None,
            Some(state) => Some(wait_for_turn(state)),
            None => Some(WaitReason::HostUnknown),
        })
    }

    pub(super) async fn advance_batch_wave(
        &self,
        row: &TaskRow,
        shard: &Execution,
        checkout: &Checkout<'_>,
        host: &impl TaskHost,
        run: &Run,
    ) -> Result<Action, ServiceError> {
        let task = &row.task;
        let (seen, error, _) = self.read_current_run(row, run, host).await?;
        if let Some(error) = error {
            return Err(error.into());
        }
        let Some(state) = exact_state(run, &seen) else {
            return Ok(Action::Wait(WaitReason::HostUnknown));
        };
        let observation = Observation {
            host: seen,
            workspace: Observed::Unknown,
            forge: Observed::Known(Forge::Absent),
        };
        if !state.quiescent() {
            return Ok(Action::Wait(wait_for_turn(state)));
        }
        if state == RunState::ReadyToSend {
            if run.report().is_some() {
                return Ok(Action::Wait(WaitReason::HostUnknown));
            }
            return if task.hold().is_some() {
                Ok(Action::Wait(WaitReason::Hold))
            } else {
                self.send_prepared(row, checkout, observation, host).await
            };
        }
        if run.report().is_none() && state == RunState::Ended && run.report_reminder_for().is_none()
        {
            if task.hold().is_some() {
                return Ok(Action::Wait(WaitReason::Hold));
            }
            return self
                .reserve_report_reminder(row, checkout, &observation)
                .await;
        }
        self.settle_batch_wave(row, shard, checkout, observation, state)
            .await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "keep attribution and settlement under the exact-run fence"
    )]
    pub(super) async fn settle_batch_wave(
        &self,
        row: &TaskRow,
        shard: &Execution,
        checkout: &Checkout<'_>,
        observation: Observation,
        state: RunState,
    ) -> Result<Action, ServiceError> {
        let task = &row.task;
        let run = task.run().ok_or(ServiceError::Input)?;
        let _fence = self.effect(row).await?;
        let checkpoint = shard.head.as_ref().ok_or(StoreError::StaleTask)?;
        let observed = {
            let checkpoint = checkpoint.clone();
            self.checkout_job(
                checkout,
                "reconciling a quiescent wave",
                Limit::Check,
                move |checkout| checkout.observe_wave(&checkpoint),
            )
            .await?
        };
        let (config, wave_items, pending) = {
            let state = self.state.lock().await;
            let config = state
                .store
                .batch_config(&shard.task)?
                .ok_or(ServiceError::Missing)?;
            let items = state.store.read_wave(shard, false, config.wave_size)?;
            let pending = state.store.wave_has_pending(shard)?;
            (config, items, pending)
        };
        let receipt = run.report().and_then(|report| match report {
            Report::WaveComplete(wave) => Some(wave),
            _ => None,
        });
        let mut leased: BTreeSet<_> = wave_items
            .iter()
            .filter(|item| item.state == "leased")
            .map(|item| item.id.as_str())
            .collect();
        let scratch_paths = [
            run.launch().scratch.as_deref(),
            task.earlier_run_scratch().next().and_then(|(_, path)| path),
        ];
        let mut scratch_checkpoint = None;
        if receipt.is_none() && &observed.head != checkpoint {
            for scratch in scratch_paths
                .into_iter()
                .flatten()
                .take(1 + usize::from(run.report_reminder_for().is_some()))
            {
                if let Some(saved) = read_checkpoint(scratch).filter(|saved| {
                    saved.head == observed.head && checkpoint_matches(shard, &saved.checkpoint)
                }) {
                    scratch_checkpoint = Some(saved);
                    break;
                }
            }
        }
        let checkpoints: Vec<_> = observed
            .commits
            .iter()
            .map(|(head, trailer)| {
                let checkpoint = trailer
                    .as_deref()
                    .and_then(|text| serde_json::from_str::<WaveCheckpoint>(text).ok())
                    .filter(|checkpoint| checkpoint_matches(shard, checkpoint));
                (head, checkpoint)
            })
            .collect();
        let mut results = Vec::new();
        let mut latest = checkpoint;
        let mut contiguous = true;
        let previous_items = wave_items.len() - leased.len();
        for (head, checkpoint) in &checkpoints {
            if let Some(checkpoint) = checkpoint
                && valid_outcomes(leased.clone(), checkpoint.outcomes(), false)
            {
                for outcome in checkpoint.outcomes() {
                    leased.remove(outcome.id());
                    results.push(ItemResult { outcome, head });
                }
                if contiguous {
                    latest = head;
                }
            } else {
                contiguous = false;
            }
        }
        if let Some(saved) = &scratch_checkpoint {
            // A scratch checkpoint can cover the whole wave. Already attributed
            // trailer outcomes retain their original commit identity.
            let reported_ids: BTreeSet<_> = results
                .iter()
                .map(|result| result.outcome.id())
                .chain(
                    wave_items
                        .iter()
                        .filter(|item| item.state != "leased")
                        .map(|item| item.id.as_str()),
                )
                .collect();
            let mut outcomes = saved
                .checkpoint
                .outcomes()
                .filter(|outcome| !reported_ids.contains(outcome.id()));
            if valid_outcomes(leased.clone(), outcomes.by_ref(), false) {
                for outcome in saved
                    .checkpoint
                    .outcomes()
                    .filter(|outcome| leased.remove(outcome.id()))
                {
                    results.push(ItemResult {
                        outcome,
                        head: &saved.head,
                    });
                }
                latest = &saved.head;
            }
        }
        let attributed = previous_items > 0 || !results.is_empty();
        let recovery = recover_wave(
            !leased.is_empty(),
            attributed,
            observed.clean && latest == &observed.head,
        );
        let complete = recovery == WaveRecovery::Complete;
        let rotate = matches!(
            state,
            RunState::Gone | RunState::AssignmentRejected | RunState::ContextPressure
        ) || receipt.is_some_and(|wave| wave.context_pressure)
            || (complete
                && config
                    .rotate_every_waves
                    .is_some_and(|limit| shard.waves_since_rotation + 1 >= limit));
        let mut updated = task.clone();
        let action = if !run.revoked() && matches!(run.report(), Some(Report::Question { .. })) {
            let action = updated.reconcile(&observation);
            if !matches!(action, Action::Ask(_)) {
                return Ok(action);
            }
            action
        } else {
            if !updated.settle_wave_worker(&observation, rotate) {
                return Err(StoreError::StaleTask.into());
            }
            if complete && !pending && Some(latest) == shard.base_head.as_ref() {
                // Recovery at the base has no commits to attribute. Any failures
                // from this or earlier waves are already durable in the store.
                let failed = self.state.lock().await.store.shard_failed_count(shard)?;
                updated.set_batch_phase(if failed == 0 {
                    Phase::Closing
                } else {
                    Phase::Blocked
                });
            }
            Action::Advance(updated.phase())
        };
        let mut audit = event(if complete {
            "batch_wave_settled"
        } else {
            "batch_wave_reconciled"
        });
        audit.detail = serde_json::json!({"wave":shard.wave,"head":latest,"rotate":rotate,"remaining":leased.len()}).to_string();
        self.save_batch_change(
            row,
            &updated,
            &audit,
            None,
            WaveChange::Reconcile {
                head: latest,
                items: &results,
                release: recovery == WaveRecovery::ReleaseLease,
                complete,
            },
        )
        .await?;
        self.clear_ticket(&shard.id, run).await;
        Ok(action)
    }

    pub(super) async fn close_empty_batch_shard(
        &self,
        row: &TaskRow,
        shard: &Execution,
        checkout: &Checkout<'_>,
        route: &ProjectRoute,
        host: &impl TaskHost,
    ) -> Result<Action, ServiceError> {
        let task = &row.task;
        let head = shard.base_head.as_ref().ok_or(StoreError::StaleTask)?;
        if shard.head.as_ref() != Some(head) {
            return Err(StoreError::StaleTask.into());
        }
        let _fence = self.effect(row).await?;
        let failed = self.state.lock().await.store.shard_failed_count(shard)?;
        if failed > 0 {
            let mut updated = task.clone();
            updated.set_batch_phase(Phase::Blocked);
            self.save(row, updated, &event("batch_shard_blocked_without_pr"))
                .await?;
            return Ok(Action::Advance(Phase::Blocked));
        }
        let binding = route.binding(checkout)?;
        let workspace = self.observe_checkout_for_retirement(checkout).await?;
        let already_absent = workspace == Workspace::Absent;
        if !already_absent && workspace != Workspace::Clean(head.clone()) {
            return Ok(Action::Wait(WaitReason::WorkspaceBlocked));
        }
        let stopped = self
            .stop_role_leftovers(task, &binding, checkout, false)
            .await?;
        if !already_absent {
            self.sweep_terminal_processes(host, task, &binding, checkout)
                .await?;
        }
        let (outcome, evidence) = self
            .retire_with_evidence(
                task,
                route,
                &binding,
                checkout,
                RetireMode::Closing((!already_absent).then(|| head.clone())),
            )
            .await
            .map_err(|error| self.closeout_wait(error, task, &binding, &stopped))?;
        if outcome == Retirement::Deferred {
            return Ok(Action::Wait(WaitReason::Stopping));
        }
        if outcome == Retirement::Retained || matches!(outcome, Retirement::Locked(_)) {
            return Ok(Action::Wait(WaitReason::WorkspaceBlocked));
        }
        let mut updated = task.clone();
        updated.set_batch_phase(Phase::Done);
        self.save_with(
            row,
            updated,
            &event("batch_shard_closed_without_pr"),
            |state| {
                if let Some(evidence) = &evidence {
                    evidence
                        .recheck(state, task)
                        .map_err(|error| self.closeout_wait(error, task, &binding, &stopped))?;
                }
                Ok(None)
            },
        )
        .await?;
        Ok(Action::Advance(Phase::Done))
    }
}

fn exact_state(run: &Run, seen: &Observed<Host>) -> Option<RunState> {
    match seen {
        Observed::Known(Host::Current { instance, state })
            if *instance == run.launch().instance =>
        {
            Some(*state)
        }
        Observed::Known(Host::ProviderLimited { instance, .. })
            if *instance == run.launch().instance =>
        {
            Some(RunState::UsageLimited)
        }
        _ => None,
    }
}

const fn wait_for_turn(state: RunState) -> WaitReason {
    match state {
        RunState::Input => WaitReason::Input,
        RunState::Permission => WaitReason::Permission,
        RunState::Starting => WaitReason::Starting,
        RunState::Running => WaitReason::Running,
        RunState::IdleWithoutTerminalRun => WaitReason::IdleWithoutTerminalRun,
        _ => WaitReason::HostUnknown,
    }
}

fn checkpoint_matches(shard: &Execution, checkpoint: &WaveCheckpoint) -> bool {
    checkpoint.task == shard.task
        && checkpoint.shard == shard.index
        && checkpoint.wave == shard.wave
        && checkpoint.outcomes().next().is_some()
}

fn read_checkpoint(directory: &Path) -> Option<ScratchCheckpoint> {
    use rustix::fs::{Mode, OFlags};

    let fd = rustix::fs::open(
        directory.join("wave-checkpoint.json"),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let file = File::from(fd);
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > 1024 * 1024 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}
