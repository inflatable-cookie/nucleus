//! One wave at a time on each shard's existing checkout.

use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs::File,
    io::Read,
    ops::ControlFlow,
    path::{Path, PathBuf},
};

use nucleus_core::batch::{ShardPhase, WaveCheckpoint, WaveRecovery, recover_wave, valid_outcomes};
use nucleus_store::batch::{Execution, ItemResult, WaveChange, WavePage};
use serde::Deserialize;

use nucleus_core::{
    Action, Forge, Head, Host, Observation, Observed, Phase, Report, ReportKind, Review, Run,
    RunState, Verdict, WaitReason, Workspace,
};
use nucleus_hosts::TaskHost;
use nucleus_store::{DispatchMode, StoreError, TaskRow};
use nucleus_work::{Checkout, Retirement, WorkError};

use super::RetireMode;
use crate::{
    Service, ServiceError, event,
    project::ProjectRoute,
    prompt::{Assignment, ScratchBindings, batch_assignment, bound_command},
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

/// The `wave_complete` body a wave worker sends for `wave`.
fn wave_complete_example(wave: i64) -> serde_json::Value {
    ReportKind::WaveComplete { wave, head: None }.example()
}

impl Service {
    pub(super) async fn batch_worker_assignment(
        &self,
        shard: &Execution,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        workspace: &Observed<Workspace>,
        bindings: ScratchBindings<'_>,
        ticket: &Path,
    ) -> Result<Option<BatchAssignment>, ServiceError> {
        if !shard.phase.wave_worker() && shard.phase != ShardPhase::PrPublishing {
            return Ok(None);
        }
        let state = self.state.lock().await;
        let parent = self.lookup(&state, &shard.task)?;
        let brief = &parent.task.brief().text;
        let callback = bound_command(&self.report_command, "report", ticket);
        let mut text = format!(
            "Nucleus batch assignment\n\n{} — Shard {}\nCheckout: {}\nBranch: {}\nBase: origin/{}\n\n",
            parent.reference(),
            shard.index,
            checkout.path().display(),
            checkout.branch(),
            parent.task.identity().base,
        );
        if shard.phase == ShardPhase::PrPublishing {
            return Self::batch_publication_assignment(
                &state.store,
                shard,
                row,
                bindings,
                &callback,
                text,
                brief,
            );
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
        let wave_example = wave_complete_example(page.wave_number);
        let _ = write!(
            text,
            "Wave {} of shard {}. Work on the items in `{}`. Its previous verified head is {}. The `completedInWave` entries are settled. Before editing, inspect `git status` and commits since the verified head. For a resumed wave, preserve existing work and recover its outcomes.\n\n             Commit changes locally on this branch. Each wave commit must carry a `Nucleus-Wave-Checkpoint` Git trailer with JSON keys `task`, `shard`, `wave`, `done` (item IDs), `skipped` and `failed` (objects with `id` and `reason`). Use task ID {}, shard {}, wave {}. You may also write `wave-checkpoint.json` beside the wave file with the same fields and the exact `head`.\n\n             Leave the checkout clean. Send `{wave_example}` on stdin to `{callback}`. Cover each listed item exactly once. Set `context_pressure` if the next wave needs a fresh thread. The ticket is a credential; never write the report to it. Exit status zero means accepted. End the turn after reporting. Keep all work local until publication is assigned.\n\n",
            page.wave_number,
            shard.index,
            bindings.scratch.join(name).display(),
            page.prev_wave_head,
            shard.task,
            shard.index,
            page.wave_number,
        );
        if page.is_exception_sweep {
            text.push_str("This is an exception sweep. Use the saved attempts and notes to address previously failed items.\n");
        }
        if shard.phase == ShardPhase::WaveChanges
            && let Some(Verdict::Reviewed {
                summary,
                no_code_defect,
                ..
            }) = row.task.verdict()
        {
            let _ = writeln!(
                text,
                "\nRework every re-leased item in this wave. Reviewer findings: {summary}"
            );
            if *no_code_defect {
                text.push_str(
                    "If no code needs to change, include `code_changed: false` in wave_complete.\n",
                );
            }
        }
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
            assignment: batch_assignment(bindings, &text),
            page: Some(page),
            artifact: (name, artifact),
        }))
    }

    fn batch_publication_assignment(
        store: &nucleus_store::Store,
        shard: &Execution,
        row: &TaskRow,
        bindings: ScratchBindings<'_>,
        callback: &str,
        mut text: String,
        brief: &str,
    ) -> Result<Option<BatchAssignment>, ServiceError> {
        if row.task.pull_request().is_some()
            && (row.task.work_instruction().is_some()
                || matches!(
                    row.task.verdict(),
                    Some(Verdict::Reviewed {
                        decision: Review::Changes,
                        ..
                    })
                ))
        {
            return Ok(None);
        }
        let head = shard.head.as_ref().ok_or(StoreError::StaleTask)?;
        let summary = store.wave_summary(shard)?;
        let name = "batch-summary.json";
        let _ = write!(
            text,
            "Publish this shard at {head}. Leave the checkout clean. Find and reuse any open PR for this exact branch before opening one non-draft PR. Use the branch name after `origin/` as the PR base. Push only this branch. Use `{}` to summarize completed work and include a Batch Exceptions section listing every failed and skipped item, its attempt count, and its latest note. Report the exact clean published head as `{{\"work\":{{\"head\":\"FULL_SHA\",\"url\":\"PR_URL\",\"summary\":\"SUMMARY\"}}}}` on stdin to `{callback}`. The ticket is a credential; never write the report to it. Exit status zero means accepted.\n\n{brief}\n",
            bindings.scratch.join(name).display(),
        );
        let artifact = serde_json::to_vec(&summary).map_err(StoreError::from)?;
        Ok(Some(BatchAssignment {
            assignment: batch_assignment(bindings, &text),
            page: None,
            artifact: (name, artifact),
        }))
    }

    pub(super) async fn batch_review_assignment(
        &self,
        shard: &Execution,
        head: &Head,
        bindings: ScratchBindings<'_>,
        ticket: &Path,
        checkout: &Checkout<'_>,
        shared_model: Option<&str>,
    ) -> Result<BatchAssignment, ServiceError> {
        let state = self.state.lock().await;
        let parent = self.lookup(&state, &shard.task)?;
        let config = state
            .store
            .batch_config(&shard.task)?
            .ok_or(ServiceError::Missing)?;
        let wave = state.store.read_wave(shard, false, config.wave_size)?;
        let mut page = shard.page(&parent, config.shard_count, None, Vec::new(), wave)?;
        let base = shard.review_base().ok_or(StoreError::StaleTask)?;
        page.prev_wave_head = base.clone();
        let callback = bound_command(&self.report_command, "report", ticket);
        let name = "wave.json";
        let brief = &parent.task.brief().text;
        let model_notice = shared_model.unwrap_or_default();
        let text = format!(
            "Nucleus batch review for {} shard {} wave {}\n\nReview `git diff {base}..{head}` in `{}` against the full wave item slice in `{}`. The checkout is read-only. Leave files, commits and GitHub unchanged. {model_notice}\n\nSend `{{\"review\":{{\"head\":\"{head}\",\"decision\":\"approve or changes\",\"summary\":\"SUMMARY\",\"finding_titles\":[]}}}}` as JSON on stdin to `{callback}`. Include actionable findings for local rework; set `no_code_defect` only if no finding needs a code change. The ticket is a credential; never write the report to it. Exit status zero means accepted. End the turn after reporting.\n\n{brief}\n",
            parent.reference(),
            shard.index,
            shard.wave,
            checkout.path().display(),
            bindings.scratch.join(name).display(),
        );
        Ok(BatchAssignment {
            assignment: batch_assignment(bindings, &text),
            page: None,
            artifact: (name, serde_json::to_vec(&page).map_err(StoreError::from)?),
        })
    }

    pub(super) async fn finish_batch_review(
        &self,
        row: &TaskRow,
        shard: &Execution,
        observation: &Observation,
    ) -> Result<Action, ServiceError> {
        let _fence = self.effect(row).await?;
        let run = row.task.run().ok_or(StoreError::StaleTask)?;
        let Some(Report::Review {
            decision,
            head,
            summary,
            finding_titles,
            ..
        }) = run.report()
        else {
            return Err(StoreError::StaleTask.into());
        };
        let config = self
            .state
            .lock()
            .await
            .store
            .batch_config(&shard.task)?
            .ok_or(ServiceError::Missing)?;
        let rotate = config
            .rotate_every_waves
            .is_some_and(|limit| shard.wave / limit > shard.reviewed_wave / limit);
        let mut updated = row.task.clone();
        if !updated.finish_wave_review(observation, rotate) {
            return Ok(Action::Wait(WaitReason::WorkspaceBlocked));
        }
        let mut audit = event(match decision {
            Review::Approve => "batch_wave_approved",
            Review::Changes => "batch_wave_changes",
        });
        audit.detail = serde_json::json!({
            "wave": shard.wave, "base": shard.review_base(), "head": head,
            "summary": summary, "findingTitles": finding_titles,
        })
        .to_string();
        self.save_batch_change(row, &updated, &audit, None, WaveChange::Review(*decision))
            .await?;
        self.clear_ticket(&shard.id, run).await;
        Ok(Action::Advance(Phase::Working))
    }

    pub(super) async fn plan_batch_wave(
        &self,
        row: &TaskRow,
        shard: &Execution,
    ) -> Result<Option<Action>, ServiceError> {
        let head = shard.head.as_ref().ok_or(StoreError::StaleTask)?;
        let (review, sweep, failed) = {
            let state = self.state.lock().await;
            let config = state
                .store
                .batch_config(&shard.task)?
                .ok_or(ServiceError::Missing)?;
            let review = config.review_mode == "wave" && Some(head) != shard.review_base();
            if !review && state.store.wave_has_pending(shard)? {
                return Ok(None);
            }
            let sweep = !shard.sweep_started && config.exception_sweep["enabled"] == true;
            (review, sweep, state.store.shard_failed_count(shard)?)
        };
        let _fence = self.effect(row).await?;
        if review {
            // A planner question can have settled the wave before review dispatch.
            let mut updated = row.task.clone();
            if !updated.begin_wave_review(head.clone()) {
                return Err(StoreError::StaleTask.into());
            }
            self.save(row, updated, &event("batch_wave_review_ready"))
                .await?;
            return Ok(Some(Action::Advance(Phase::Reviewing)));
        }
        if sweep && failed > 0 {
            self.save_batch_change(
                row,
                &row.task,
                &event("batch_sweep_started"),
                None,
                WaveChange::StartSweep,
            )
            .await?;
            return Ok(Some(Action::Advance(Phase::Working)));
        }
        if Some(head) != shard.base_head.as_ref() || row.task.pull_request().is_some() {
            let mut updated = row.task.clone();
            updated.finish_batch_waves();
            self.save_batch_change(
                row,
                &updated,
                &event("batch_shard_ready_to_publish"),
                None,
                WaveChange::Publish,
            )
            .await?;
            return Ok(Some(Action::Advance(Phase::Working)));
        }
        if let Some(action) = self
            .surface_batch_exceptions(row, shard, head, failed > 0)
            .await?
        {
            return Ok(Some(action));
        }
        let mut updated = row.task.clone();
        if !updated.set_batch_phase(Phase::Closing) {
            return Err(StoreError::StaleTask.into());
        }
        self.save(row, updated, &event("batch_shard_empty")).await?;
        Ok(Some(Action::Advance(Phase::Closing)))
    }

    pub(super) async fn observe_batch_report_settlement(
        &self,
        row: &TaskRow,
        run: &Run,
        host: &impl TaskHost,
    ) -> Result<ControlFlow<WaitReason, Observed<Host>>, ServiceError> {
        let (seen, error, _) = self.read_current_run(row, run, host).await?;
        if let Some(error) = error {
            return Err(error.into());
        }
        Ok(match exact_state(run, &seen) {
            Some(state) if state.quiescent() && state != RunState::ReadyToSend => {
                ControlFlow::Continue(seen)
            }
            Some(state) => ControlFlow::Break(wait_for_turn(state)),
            None => ControlFlow::Break(WaitReason::HostUnknown),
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
        let observed = self.read_current_run(row, run, host).await;
        let mut observation = Observation {
            host: Observed::Unknown,
            workspace: Observed::Unknown,
            forge: Observed::Known(Forge::Absent),
        };
        if self.dispatch_mode().await == DispatchMode::Stopped {
            return Box::pin(self.stop_run(row, checkout, observation, host)).await;
        }
        let (seen, error, _) = observed?;
        if let Some(error) = error {
            return Err(error.into());
        }
        let Some(state) = exact_state(run, &seen) else {
            return Ok(Action::Wait(WaitReason::HostUnknown));
        };
        observation.host = seen;
        if state == RunState::PreparingStalled {
            return Box::pin(self.stop_stalled_run(row, checkout, observation, host)).await;
        }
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
        let (config, wave_items) = {
            let state = self.state.lock().await;
            let config = state
                .store
                .batch_config(&shard.task)?
                .ok_or(ServiceError::Missing)?;
            let items = state.store.read_wave(shard, false, config.wave_size)?;
            (config, items)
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
        let scratch_checkpoint = if receipt.is_none() && &observed.head != checkpoint {
            let candidates = [
                run.launch().scratch.as_deref(),
                task.earlier_run_scratch().next().and_then(|(_, path)| path),
            ]
            .into_iter()
            .flatten()
            .take(1 + usize::from(run.report_reminder_for().is_some()))
            .map(Path::to_path_buf)
            .collect();
            self.read_wave_checkpoint(shard, &observed.head, candidates)
                .await?
        } else {
            None
        };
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
        let attributed =
            previous_items > 0 || !results.is_empty() || shard.phase == ShardPhase::WaveChanges;
        let recovery = recover_wave(
            !leased.is_empty(),
            attributed,
            observed.clean && latest == &observed.head,
        );
        let complete = recovery == WaveRecovery::Complete;
        let rotate = matches!(
            state,
            RunState::Gone | RunState::AssignmentRejected | RunState::ContextPressure
        ) || run.preparing_stalled()
            || (run.revoked() && !attributed && results.is_empty())
            || receipt.is_some_and(|wave| wave.context_pressure)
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
        } else if run.preparing_stalled() {
            let action = updated.settle_stalled_wave_worker(&observation);
            if matches!(action, Action::Nothing) {
                return Err(StoreError::StaleTask.into());
            }
            if complete
                && config.review_mode == "wave"
                && Some(latest) != shard.review_base()
                && !updated.begin_wave_review(latest.clone())
            {
                return Err(StoreError::StaleTask.into());
            }
            action
        } else {
            if !updated.settle_wave_worker(&observation, rotate) {
                return Err(StoreError::StaleTask.into());
            }
            if complete
                && config.review_mode == "wave"
                && Some(latest) != shard.review_base()
                && !updated.begin_wave_review(latest.clone())
            {
                return Err(StoreError::StaleTask.into());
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

    async fn read_wave_checkpoint(
        &self,
        shard: &Execution,
        expected_head: &Head,
        candidates: Vec<PathBuf>,
    ) -> Result<Option<ScratchCheckpoint>, ServiceError> {
        if candidates.is_empty() {
            return Ok(None);
        }
        let owned_shard = shard.clone();
        let expected_head = expected_head.clone();
        self.scratch_job(&shard.id, "reading wave checkpoint", move |root, _| {
            for scratch in candidates {
                if let Some(saved) = read_checkpoint(&scratch).filter(|saved| {
                    saved.head == expected_head
                        && checkpoint_matches(&owned_shard, &saved.checkpoint)
                }) {
                    return Ok(Some(saved));
                }
            }
            // Absence or unreadable files only count while the scratch root is still verified.
            root.verify().map_err(WorkError::from)?;
            Ok(None)
        })
        .await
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
        if !updated.set_batch_phase(Phase::Done) {
            return Err(StoreError::StaleTask.into());
        }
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

pub(super) fn exact_state(run: &Run, seen: &Observed<Host>) -> Option<RunState> {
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

pub(super) const fn wait_for_turn(state: RunState) -> WaitReason {
    match state {
        RunState::Input => WaitReason::Input,
        RunState::Permission => WaitReason::Permission,
        RunState::Starting => WaitReason::Starting,
        RunState::PreparingStalled => WaitReason::PreparingStalled,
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
