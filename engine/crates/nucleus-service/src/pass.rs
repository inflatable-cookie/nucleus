use std::{
    borrow::Cow,
    collections::BTreeSet,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use longhorn_redact::{RedactionRules, Redactor};
use nucleus_core::{
    Action, AuthorDeclaration, CallbackCredential, CheckState, CloseWorkspace, Forge, Head, Host,
    Launch, LaunchInputs, Observation, Observed, Phase, PreStartCancelled, Question, Repair,
    Report, Role, Run, RunState, Task, Verdict, WaitReason, WorkflowRunRef, Workspace, decide,
    profiles::trailer_models,
};
use nucleus_forge::{Branches, ForgeError, MergeAttempt, MergeWrite, PullTarget, RerunWrite};
use nucleus_hosts::{
    Binding, ControlDispatch, DoneArchive, FrozenParentWrite, HoldCheckpoint, HostError,
    LaunchRequest, NoticeAuthorization, ParentRun, ParentShell, ParentTurn, QuietCheckout,
    RoleLeftover, RoleStop, SendOutcome, StopMode, StopProgress, T3, TaskHost, launch_diagnostic,
    unprepared_child,
};
use nucleus_store::{
    CheckRerunBinding, CheckRerunBlock, CheckRerunClaim, CheckRerunRecord, CheckoutObject,
    CriticalReviewFallback, DispatchMode, EventDraft, MergeAnswer, MergeBinding, MergeBlock,
    MergeClaim, ParentDelivery, ParentResult, StoreError, TaskRow, TestTempPlacement,
    UNPREPARED_CHILD_LAUNCH,
};
use nucleus_work::{
    Checkout, CheckoutEntry, CommitGraph, Retirement, RetirementStep, TerminalWorkspace, WorkError,
};
use tokio::sync::{OwnedMutexGuard, RwLockReadGuard};

use crate::{
    Service, ServiceError,
    acp::{ParentRecovery, StoredParent},
    active,
    checkout_cleanup::{
        DIRTY_CHECKOUT, LOCKED_CHECKOUT, cleanup_unverified, closeout_checkout_cleanup,
    },
    event, now_ms,
    profiles::{LaunchSelection, SelectedLaunch},
    project::ProjectRoute,
    prompt::{
        Assignment, LaneContext, LaunchTarget, Prompt, PromptSize, ScratchBindings,
        batch_assignment, report_reminder,
    },
    schedule::{self, Priority},
    scratch, ticket,
    volume::{Limit, Step},
};

mod batch;
#[cfg(test)]
mod batch_tests;

type BatchArtifact = (&'static str, Vec<u8>);

const MAX_FORGE_RETRY: Duration = Duration::from_mins(4);

fn write_prompt_artifacts(
    root: &nucleus_store::StorageDirectory,
    run: &Run,
    task: &Task,
    lanes: &LaneContext,
    size: &PromptSize,
    artifact: Option<(&str, &[u8])>,
) -> Result<(), ServiceError> {
    let launch = run.launch();
    let directory = launch.scratch.as_deref().ok_or(ServiceError::Ticket)?;
    scratch::allocate(root, &launch.instance, directory)?;
    scratch::materialize_lane_documents(directory, &lanes.pins)?;
    let role = match launch.role {
        Role::Reviewer => "reviewer",
        Role::Worker if task.threads().get(Role::Worker).is_some() => "revision",
        Role::Worker => "worker",
    };
    if let Some((name, bytes)) = artifact {
        scratch::write_owned(directory, &directory.join(name), bytes, 0o444)?;
    }
    scratch::write_prompt_size(directory, &launch.instance, role, size)
}

fn external_test_temp(run_scratch: &Path) -> Result<Option<PathBuf>, ServiceError> {
    let path = scratch::TestTemp::read(run_scratch)?.and_then(scratch::TestTemp::external_path);
    // RAM contents can disappear on reboot. There is then no directory to
    // include in the process census, and the recorded assignment stays frozen.
    Ok(path.filter(|path| !matches!(path.try_exists(), Ok(false))))
}

/// The scratch directory of the current or settled run. This can read the volume.
fn find_run_scratch(root: &Path, task: &Task) -> Option<PathBuf> {
    let id = &task.identity().id;
    if let Some(run) = task.run() {
        let launch = run.launch();
        return Some(scratch::bound_path(
            root,
            id,
            &launch.instance,
            launch.scratch.as_deref(),
        ));
    }
    if !matches!(
        task.phase(),
        Phase::Closing | Phase::Done | Phase::Cancelled
    ) {
        return None;
    }
    let (instance, recorded) = task.settled_scratch()?;
    retained_scratch_path(root, id, &instance, recorded)
}

fn retained_scratch_path(
    root: &Path,
    id: &str,
    instance: &str,
    recorded: Option<&Path>,
) -> Option<PathBuf> {
    let path = if let Some(path) = recorded {
        path.to_owned()
    } else {
        // Pre-upgrade settled rows retain the sequence but omit the absolute path.
        let short = root.join(scratch::relative_path(instance));
        if matches!(short.try_exists(), Ok(false)) {
            scratch::bound_path(root, id, instance, None)
        } else {
            short
        }
    };
    // Retention may already have removed the directory. Other errors stay fenced.
    (!matches!(path.try_exists(), Ok(false))).then_some(path)
}

const SHORT_HOLD_MS: u64 = 1_000;
const HOLD_BACKOFF_BASE_MS: u64 = 3_000;
const HOLD_BACKOFF_CAP_MS: u64 = 5 * 60_000;

enum HoldAction {
    Wait,
    Replay,
    Replace(u8),
}

fn next_parent_hold(
    turn: &ParentTurn,
    prior: Option<&ParentDelivery>,
    checkpoint: Option<&HoldCheckpoint>,
    now: u64,
) -> Result<HoldAction, ServiceError> {
    if turn.busy {
        return Ok(HoldAction::Wait);
    }
    let Some(prior) = prior else {
        return Ok(if turn.queued {
            HoldAction::Wait
        } else {
            HoldAction::Replace(0)
        });
    };
    if prior.result == ParentResult::Pending {
        crate::acp::parent_due(prior)?;
        return Ok(HoldAction::Replay);
    }
    if let Some(checkpoint) = checkpoint
        && turn.latest_run != checkpoint.after_run
        && let Some(end) = turn
            .finished_ms
            .filter(|&end| end >= checkpoint.recorded_at_ms)
    {
        if turn
            .duration_ms
            .is_none_or(|duration| duration >= SHORT_HOLD_MS)
        {
            return Ok(HoldAction::Replace(0));
        }
        let count = checkpoint.short_turns.saturating_add(1);
        let delay =
            (HOLD_BACKOFF_BASE_MS << count.saturating_sub(1).min(7)).min(HOLD_BACKOFF_CAP_MS);
        let remaining = end.saturating_add(delay).saturating_sub(now);
        if remaining > 0 {
            return Err(ServiceError::ParentHoldBackoff {
                until: tokio::time::Instant::now() + std::time::Duration::from_millis(remaining),
            });
        }
        return Ok(HoldAction::Replace(count));
    }
    if crate::acp::ms(now) < prior.due_ms {
        return Err(crate::acp::parent_delivery_retry(
            HostError::Uncertain,
            prior.due_ms,
        ));
    }
    // A visible queued run can already have a new ID. It has no start time.
    // Only an accepted command with an expired start deadline can advance here.
    Ok(HoldAction::Replace(0))
}

fn parent_hold_write(
    row: &TaskRow,
    binding: &Binding,
    provider: &str,
    (title, prompt): (&str, &str),
    shell: ParentShell,
    prior: Option<&ParentDelivery>,
    preparing_launch: bool,
) -> Result<Option<nucleus_hosts::ParentWrite>, ServiceError> {
    let stored = prior.map(StoredParent::read).transpose()?;
    let obsolete = prior.zip(stored.as_ref()).is_some_and(|(record, stored)| {
        record.result == ParentResult::Pending
            && stored.obsolete_ready_hold(record.version == row.version, prompt, preparing_launch)
    });
    let checkpoint = stored
        .as_ref()
        .filter(|_| !obsolete)
        .map(StoredParent::write)
        .and_then(FrozenParentWrite::checkpoint);
    let empty = ParentTurn::default();
    let turn = match &shell {
        ParentShell::Listed(turn) => turn,
        _ => &empty,
    };
    let now = now_ms();
    let planned = |short_turns| HoldCheckpoint {
        after_run: turn.latest_run.clone(),
        recorded_at_ms: now,
        short_turns,
        preparing_launch,
    };
    let (replace, checkpoint) =
        match next_parent_hold(turn, prior.filter(|_| !obsolete), checkpoint, now)? {
            HoldAction::Wait => return Ok(None),
            HoldAction::Replay => (false, checkpoint.cloned().unwrap_or_else(|| planned(0))),
            HoldAction::Replace(short_turns) => (true, planned(short_turns)),
        };
    Ok(T3::prepare_parent_hold(
        binding,
        provider,
        title,
        prompt,
        shell,
        prior.map(|record| (record.command.as_str(), replace)),
        checkpoint,
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopCause {
    Ordinary,
    PreparingStalled,
}

enum RetireMode {
    Checkout(Workspace, Option<Head>),
    Closing(Option<Head>),
    Detached,
}

pub(super) struct RetirementEvidence {
    route: ProjectRoute,
    quiet: QuietCheckout,
}

impl RetirementEvidence {
    pub(super) fn recheck(&self, state: &crate::State, task: &Task) -> Result<(), ServiceError> {
        if !self.route.allows_retirement(state, task.identity()) {
            return Err(retirement_deferred());
        }
        self.quiet.with_quiet_shell(|| ())?;
        Ok(())
    }
}

enum SendAttempt {
    Deferred,
    Prerequisite,
    Allowance,
    Stopped,
    Wait(WaitReason),
    Sent(Box<(TaskRow, SendOutcome, bool)>),
}

pub(super) enum DispatchTarget<'a> {
    Run {
        frozen: &'a Binding,
        checkout: &'a Checkout<'a>,
        launch: bool,
    },
    Presentation {
        frozen: &'a Binding,
        checkout: &'a Checkout<'a>,
    },
    Planner(&'a NoticeAuthorization),
}

pub(super) struct DispatchPermit<'a> {
    _projects: RwLockReadGuard<'a, ()>,
    superseded: bool,
}

enum RerunBatch {
    Exhausted,
    AllRefused,
}

impl Service {
    pub(super) async fn existing_run_roots(
        &self,
        task: &Task,
    ) -> Result<[Option<PathBuf>; 2], ServiceError> {
        if task.run().is_none()
            && !matches!(
                task.phase(),
                Phase::Closing | Phase::Done | Phase::Cancelled
            )
        {
            return Ok([None, None]);
        }
        let task = task.clone();
        let id = task.identity().id.clone();
        self.scratch_job(&id, "finding run scratch", move |root, custody| {
            let found = find_run_scratch(root.path(), &task);
            if let Some(run) = task.run()
                && let Some(directory) = found.as_deref()
            {
                scratch::recover_test_temp(
                    root,
                    &run.launch().instance,
                    directory,
                    custody,
                    scratch::ready_test_temp_area,
                    |scratch| scratch::release_test_temp_with(root, scratch, None),
                )?;
            }
            let test_temp = found
                .as_deref()
                .map(external_test_temp)
                .transpose()?
                .flatten();
            // Absence counts only while the root it was read under is still there.
            root.verify().map_err(WorkError::from)?;
            Ok([found, test_temp])
        })
        .await
    }

    pub(super) async fn clear_ticket(&self, task: &str, run: &Run) {
        let run = run.clone();
        // A ticket left behind names no current run, so it cannot report.
        let _ = self
            .scratch_job(task, "clearing a report ticket", move |root, custody| {
                // Read first: a read which hangs must not count as a running write.
                root.verify().map_err(WorkError::from)?;
                let _step = custody.mutate().map_err(WorkError::from)?;
                ticket::clear(root, &run);
                Ok(())
            })
            .await;
    }

    #[cfg(test)]
    pub(super) async fn archive_done(&self, row: &TaskRow) -> Result<Action, ServiceError> {
        let pass = self.host.pass(self.storage.scratch().path());
        let scratch = self.existing_run_roots(&row.task).await?;
        let _fence = self.effect(row).await?;
        self.archive_done_in_pass(row, &pass.for_task(&row.task, scratch))
            .await
            .map(|(action, _)| action)
    }

    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path is not general over the checkout lifetime"
    )]
    pub(super) async fn archive_done_in_pass(
        &self,
        row: &TaskRow,
        host: &impl TaskHost,
    ) -> Result<(Action, Option<RetirementEvidence>), ServiceError> {
        let task = &row.task;
        if !task.phase().is_terminal() || task.hold().is_some() {
            return Ok((Action::Nothing, None));
        }
        let identity = task.identity();
        // Resolve any deferred binding before taking the project_writes read lock.
        let _ = self.ensure_project_route(identity).await?;
        let route = {
            let _projects = self.project_writes.read().await;
            let route = self.project_for(identity).await?;
            let legacy_parent = self
                .legacy_batch_parent_binding(task, &route.host_project)
                .await?;
            match self
                .prepare_terminal_archive(task, &route, legacy_parent.as_ref())
                .await?
            {
                DoneArchive::Finished => route,
                DoneArchive::Wait(cause) => return Err(ServiceError::ArchiveEvidence(cause)),
                DoneArchive::Write(write) => {
                    let running = || {
                        self.state
                            .try_lock()
                            .is_ok_and(|state| state.dispatch_mode() == DispatchMode::Running)
                    };
                    if !self.host.write_archive(write, running).await? {
                        return Err(ServiceError::ArchiveEvidence(
                            "Waiting for running Dispatch and an unchanged idle T3 thread before archiving.".into(),
                        ));
                    }
                    self.recheck_effect(row, WaitReason::Stopping).await;
                    return Ok((Action::Wait(WaitReason::Stopping), None));
                }
            }
        };
        let id = &task.identity().id;
        if self.state.lock().await.store.is_batch(id)? {
            let work = self.worktrees();
            let checkout = work.registered(&route.checkout, &identity.repository, id)?;
            self.checkout_job(
                &checkout,
                "retiring an empty batch directory",
                Limit::Change,
                |checkout| checkout.remove_empty_batch_parent(),
            )
            .await?;
            return Ok((Action::Nothing, None));
        }
        let pending = {
            let state = self.state.lock().await;
            if state.store.checkout_cleanup_resolution(id)?.is_some() {
                return Ok((Action::Nothing, None));
            }
            state.store.checkout_cleanup(id)?
        };
        let worktrees = self.worktrees();
        let checkout = worktrees.registered(&route.checkout, &task.identity().repository, id)?;
        let observed = self.retained_checkout_entry(&checkout).await?;
        let checkout = if let Some(pending) = &pending {
            let object = pending.object.ok_or_else(cleanup_unverified)?;
            if checkout.path().to_str() != Some(&pending.finding.checkout)
                || (observed != CheckoutEntry::Absent
                    && observed != CheckoutEntry::Identified(object))
            {
                return Err(cleanup_unverified());
            }
            checkout.for_cleanup(pending.id, object)
        } else {
            checkout
        };
        let result = self
            .retire_terminal_checkout(row, &route, host, &checkout, pending.is_some())
            .await;
        let evidence = match result {
            Ok(evidence) => evidence,
            Err(error) => {
                return Err(self
                    .record_checkout_retention(row, &checkout, observed, error)
                    .await?);
            }
        };
        if let Some(pending) = pending {
            self.confirm_checkout_cleanup(row, &checkout, pending.id, evidence.as_ref())
                .await?;
        }
        Ok((Action::Nothing, evidence))
    }

    async fn retire_terminal_checkout(
        &self,
        row: &TaskRow,
        route: &ProjectRoute,
        host: &impl TaskHost,
        checkout: &Checkout<'_>,
        pending: bool,
    ) -> Result<Option<RetirementEvidence>, ServiceError> {
        let task = &row.task;
        let identity = task.identity();
        let binding = self.checkout_binding(identity, route, checkout)?;
        let binding = Box::pin(self.accept_unprepared_child(task, binding)).await?;
        let workspace = self
            .observe_checkout_for_terminal_retirement(checkout)
            .await?;
        if workspace == TerminalWorkspace::Workspace(Workspace::Absent) {
            if pending || self.has_retirement_cleanup(checkout).await? {
                return terminal_retirement(
                    self.retire_with_evidence(
                        task,
                        route,
                        &binding,
                        checkout,
                        RetireMode::Checkout(Workspace::Absent, None),
                    )
                    .await,
                );
            }
            return Ok(None);
        }
        self.sweep_terminal_processes(host, task, &binding, checkout)
            .await?;
        if workspace == TerminalWorkspace::DetachedWithFiles {
            return Err(ServiceError::CheckoutUnproved(
                "The task directory contains files without a Git worktree registration.",
            ));
        }
        let TerminalWorkspace::Workspace(workspace) = workspace else {
            if pending {
                return Err(ServiceError::CheckoutRetained(
                    "The detached directory is empty, but cleanup of its retained files could not be verified."
                        .into(),
                ));
            }
            return terminal_retirement(
                self.retire_with_evidence(task, route, &binding, checkout, RetireMode::Detached)
                    .await,
            );
        };
        let published_only = task.phase() == Phase::Cancelled
            || (task.report_task().is_none()
                && self
                    .state
                    .lock()
                    .await
                    .store
                    .done_without_pr(&identity.id)?);
        let head = self
            .archive_retirement_head(row, route, checkout, &workspace, published_only)
            .await?;
        let Some(head) = head else {
            return Err(ServiceError::CheckoutUnproved(
                "The checkout could not be verified at a published head.",
            ));
        };
        if workspace == Workspace::Dirty
            && self.deletion_only_head(checkout).await?.as_ref() != Some(&head)
        {
            return Err(ServiceError::CheckoutUnproved(DIRTY_CHECKOUT));
        }
        if !published_only && task.phase() == Phase::Done && task.report_task().is_none() {
            if matches!(&workspace, Workspace::Clean(local) if *local != head) {
                return Err(ServiceError::CheckoutUnproved(
                    "The local head differs from the task's recorded merge head.",
                ));
            }
            let publication = self.read_forge(task, checkout).await?.0;
            if !matches!(publication, Forge::Merged { ref pr, .. } if Some(pr) == task.pull_request())
            {
                return Err(ServiceError::CheckoutUnproved(
                    "The merged pull request does not confirm the checkout's recorded head.",
                ));
            }
        }
        let retired = self
            .retire_with_evidence(
                task,
                route,
                &binding,
                checkout,
                RetireMode::Checkout(workspace, Some(head)),
            )
            .await;
        terminal_retirement(retired)
    }

    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path is not general over the checkout's lifetime"
    )]
    async fn has_retirement_cleanup(&self, checkout: &Checkout<'_>) -> Result<bool, WorkError> {
        self.checkout_job(
            checkout,
            "reading the Git registration",
            Limit::Check,
            |checkout| checkout.has_retirement_cleanup(),
        )
        .await
    }

    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path is not general over the checkout's lifetime"
    )]
    pub(super) async fn deletion_only_head(
        &self,
        checkout: &Checkout<'_>,
    ) -> Result<Option<Head>, WorkError> {
        self.checkout_job(
            checkout,
            "checking for deleted files",
            Limit::Check,
            |checkout| checkout.deletion_only_head(),
        )
        .await
    }

    pub(super) async fn legacy_batch_parent_binding(
        &self,
        task: &Task,
        project_id: &str,
    ) -> Result<Option<Binding>, ServiceError> {
        let identity = task.identity();
        let Some(shard) = self.batch_execution(&identity.id).await? else {
            return Ok(None);
        };
        let path = nucleus_work::checkout_path(
            self.storage.work().path(),
            &identity.repository,
            &shard.task,
        );
        Ok(Some(Binding {
            project_id: project_id.into(),
            worktree_path: path.to_str().ok_or(ServiceError::Project)?.into(),
            branch: format!("ns-{}", shard.task),
            unprepared: None,
        }))
    }

    /// Record a terminal task's unprepared child before its stop drops the run.
    /// The archive and retirement checks come after that.
    async fn keep_unprepared_child(&self, task: &Task) -> Result<(), ServiceError> {
        if task.phase().is_terminal()
            && let Some(run) = task.run().filter(|run| run.revoked())
            && let Some(child) = unprepared_child(run)
        {
            let mut record = event(UNPREPARED_CHILD_LAUNCH);
            record.detail = serde_json::to_string(&child).map_err(StoreError::from)?;
            self.state
                .lock()
                .await
                .store
                .claim_task_effect(&task.identity().id, &record, false)?;
        }
        Ok(())
    }

    /// Let a terminal task's binding accept its own child that T3 never prepared.
    pub(super) async fn accept_unprepared_child(
        &self,
        task: &Task,
        mut binding: Binding,
    ) -> Result<Binding, ServiceError> {
        if task.phase().is_terminal() {
            let record = self
                .state
                .lock()
                .await
                .store
                .unprepared_child_launch(&task.identity().id)?;
            binding.unprepared = record
                .map(|record| serde_json::from_str(&record))
                .transpose()
                .map_err(StoreError::from)?;
        }
        Ok(binding)
    }

    pub(super) async fn prepare_terminal_archive(
        &self,
        task: &Task,
        route: &ProjectRoute,
        legacy_parent: Option<&Binding>,
    ) -> Result<DoneArchive, ServiceError> {
        let identity = task.identity();
        let path = nucleus_work::checkout_path(
            self.storage.work().path(),
            &identity.repository,
            &identity.id,
        );
        let branch = format!("ns-{}", identity.id);
        let binding = route.thread_binding(&path, &branch)?;
        let binding = Box::pin(self.accept_unprepared_child(task, binding)).await?;
        Ok(self.host.prepare_archive_with_rotations(
            &binding,
            legacy_parent,
            task.threads().get(Role::Reviewer),
            task.threads().get(Role::Worker),
            task.threads().rotated_workers(),
        )?)
    }

    async fn archive_retirement_head(
        &self,
        row: &TaskRow,
        route: &ProjectRoute,
        checkout: &Checkout<'_>,
        workspace: &Workspace,
        published_only: bool,
    ) -> Result<Option<Head>, ServiceError> {
        let task = &row.task;
        if published_only {
            let candidate = match workspace {
                Workspace::Clean(head) => Some(head.clone()),
                Workspace::Dirty | Workspace::ReviewDirty { .. } => {
                    self.deletion_only_head(checkout).await?
                }
                Workspace::Absent => None,
            };
            let Some(head) = candidate else {
                return Ok(None);
            };
            let identity = task.identity();
            self.verify_route(identity, route).await?;
            return Ok(self
                .is_published_checkout(identity, checkout, &head, CommitGraph::Original)
                .await?
                .then_some(head));
        }
        if task.report_task().is_some() {
            return self.report_archive_head(row, checkout).await;
        }
        Ok((task.phase() == Phase::Done)
            .then(|| task.pull_request().map(|pr| pr.head.clone()))
            .flatten())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "keep the ordered task pass and its effect gates together"
    )]
    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path is not general over the checkout lifetime"
    )]
    pub(super) async fn advance(
        &self,
        row: &TaskRow,
        host: &impl TaskHost,
    ) -> Result<Action, ServiceError> {
        let task = &row.task;
        let identity = task.identity();
        if self.state.lock().await.store.is_batch(&identity.id)? {
            return Box::pin(self.advance_batch_parent(row)).await;
        }
        let shard = self.batch_execution(&identity.id).await?;
        let route = self.ensure_project_route(identity).await?;
        let forge_requested = self
            .state
            .lock()
            .await
            .forge_requested
            .contains(&task.identity().id);
        if !active(task) && !forge_requested {
            return Ok(Action::Nothing);
        }
        let worktrees = self.worktrees();
        let checkout = worktrees.registered(&route.checkout, &identity.repository, &identity.id)?;
        if task.phase() == Phase::Cancelled && task.run().is_some() {
            let observation = Observation {
                host: Observed::Unknown,
                forge: Observed::Unknown,
                workspace: Observed::Unknown,
            };
            return Box::pin(self.stop_run(row, &checkout, observation, host)).await;
        }
        if let Some(shard) = &shard {
            if shard.phase.wave_worker()
                && let Some(run) = task.run().filter(|run| !run.revoked())
                && self.dispatch_mode().await != DispatchMode::Stopped
            {
                return Box::pin(self.advance_batch_wave(row, shard, &checkout, host, run)).await;
            }
            if task.phase() == Phase::Closing
                && task.pull_request().is_none()
                && task.run().is_none()
            {
                return Box::pin(self.close_empty_batch_shard(row, shard, &checkout, &route, host))
                    .await;
            }
        }
        let settled_host = if shard.is_some()
            && let Some(run) = task
                .run()
                .filter(|run| !run.revoked() && run.report().is_some())
            && self.dispatch_mode().await != DispatchMode::Stopped
        {
            let settlement = Box::pin(self.observe_batch_report_settlement(row, run, host)).await;
            if self.dispatch_mode().await == DispatchMode::Stopped {
                Observed::Unknown
            } else {
                match settlement? {
                    ControlFlow::Continue(seen) => seen,
                    ControlFlow::Break(wait) => return Ok(Action::Wait(wait)),
                }
            }
        } else {
            Observed::Unknown
        };
        let run_host = if let Some(run) = task
            .run()
            .filter(|run| !run.revoked() && run.report().is_none())
            && self.dispatch_mode().await != DispatchMode::Stopped
        {
            let (state, error, limit) = self.read_current_run(row, run, host).await?;
            if !forge_requested
                && run.last_send_at_ms().is_some()
                && task.question().is_none()
                && let Some(wait) = waiting_on_run(task, &state, error)
            {
                self.observe_commands(row, &Observed::Unknown).await?;
                if self.dispatch_mode().await != DispatchMode::Stopped {
                    return wait.map_err(ServiceError::Host);
                }
            }
            Some((state, error, limit))
        } else {
            None
        };
        let (forge, target, base_tip, forge_error) = if task.report_task().is_some() {
            (Observed::Unknown, None, None, None)
        } else if shard.as_ref().is_some_and(|shard| {
            shard.phase.wave_worker()
                || task.wave_review_head().is_some()
                || recorded_source(task).is_none()
        }) {
            (Observed::Known(Forge::Absent), None, None, None)
        } else {
            match self.read_forge(task, &checkout).await {
                Ok((forge, target, base)) => (Observed::Known(forge), target, base, None),
                Err(error) => (Observed::Unknown, None, None, Some(error)),
            }
        };
        self.observe_commands(row, &forge).await?;
        if !active(task) {
            return forge_error.map_or(Ok(Action::Nothing), Err);
        }
        if task.phase() != Phase::Closing
            && task.run().is_none()
            && task.question().is_none()
            && task.hold().is_none()
            && !matches!(forge, Observed::Known(Forge::Merged { .. }))
            && self.dependencies_blocked(row).await?
        {
            return Ok(Action::Wait(WaitReason::Prerequisite));
        }
        let binding = route.binding(&checkout)?;
        let workspace = self.observe_checkout(&checkout).await;
        let mut observation = Observation {
            host: Observed::Unknown,
            forge,
            workspace: if matches!(workspace, Err(WorkError::Initializing))
                && self.initialization_due(task).await
            {
                Observed::Known(Workspace::Absent)
            } else {
                seen(workspace.as_ref().cloned())
            },
        };
        if task.run().is_some_and(nucleus_core::Run::revoked)
            || (task.run().is_some() && self.dispatch_mode().await == DispatchMode::Stopped)
        {
            return Box::pin(self.stop_run(row, &checkout, observation, host)).await;
        }
        let preparing_stalled = run_host
            .as_ref()
            .and_then(|(seen, _, _)| {
                task.run().and_then(|run| match seen {
                    Observed::Known(Host::Current { instance, state })
                        if *instance == run.launch().instance
                            && *state == RunState::PreparingStalled =>
                    {
                        Some(())
                    }
                    _ => None,
                })
            })
            .is_some();
        if preparing_stalled {
            return Box::pin(self.stop_stalled_run(row, &checkout, observation, host)).await;
        }
        let workspace = match workspace {
            Err(error) if crate::volume::busy(&error) => return Err(error.into()),
            workspace => workspace,
        };
        if let Some(shard) = &shard
            && let Some(head) = &shard.head
            && matches!(task.phase(), Phase::Working | Phase::Reviewing)
            && (observation.workspace == Observed::Known(Workspace::Absent)
                || (shard.phase == nucleus_core::batch::ShardPhase::Working
                    && task.run().is_none()
                    && !shard.resume_wave
                    && observation.workspace != Observed::Known(Workspace::Clean(head.clone()))))
        {
            return Ok(Action::Wait(WaitReason::WorkspaceBlocked));
        }
        if let Some(shard) = &shard
            && task.run().is_none()
            && task.hold().is_none()
            && task.question().is_none()
        {
            if shard.phase.wave_worker()
                && shard.head.is_some()
                && !shard.resume_wave
                && let Some(action) = self.plan_batch_wave(row, shard).await?
            {
                return Ok(action);
            }
            if shard.phase == nucleus_core::batch::ShardPhase::PrReviewing
                && let (Some(target), Observed::Known(Forge::Open { pr, .. })) =
                    (&target, &observation.forge)
                && task.pull_request() == Some(pr)
                && let Some(action) = self
                    .batch_pr_review(row, shard, target, pr, &observation.workspace)
                    .await?
            {
                return Ok(action);
            }
        }
        if task.hold().is_none()
            && let Some(
                error @ ServiceError::Forge(
                    ForgeError::UnpublishedMerge | ForgeError::UnverifiedSource,
                ),
            ) = forge_error
        {
            return Err(error);
        }
        if task.phase() == Phase::Reviewing
            && task.run().is_none()
            && task.question().is_none()
            && task.hold().is_none()
            && observation.workspace == Observed::Known(Workspace::Absent)
            && let Observed::Known(Forge::Open { pr, .. }) = &observation.forge
            && task.pull_request() == Some(pr)
            && let Some(target) = &target
        {
            let _fence = self.effect(row).await?;
            match self
                .allocate_checkout(task, &checkout, Some((&pr.head, target.number())))
                .await?
            {
                ControlFlow::Continue(workspace) => {
                    observation.workspace = Observed::Known(workspace);
                }
                ControlFlow::Break(wait) => return Ok(Action::Wait(wait)),
            }
        }
        let (host_state, mut host_error, limit) = run_host.unwrap_or((settled_host, None, None));
        observation.host = host_state;
        if task.phase() == Phase::Reviewing
            && (task.question().is_none()
                || matches!(
                    task.question(),
                    Some(Question::Repair(Repair::WorkspaceHeadMismatch))
                ))
            && task.hold().is_none()
            && observation.workspace == Observed::Known(Workspace::Dirty)
        {
            if let Some(run) = task.run() {
                if run.report().is_some() && observation.host == Observed::Unknown {
                    let (host_state, _, _) = self.read_current_run(row, run, host).await?;
                    observation.host = host_state;
                }
                if let Some(wait) = dirty_review_wait(run, &observation.host) {
                    if self.dispatch_mode().await == DispatchMode::Stopped {
                        return Box::pin(self.stop_run(row, &checkout, observation, host)).await;
                    }
                    return Ok(Action::Wait(wait));
                }
            }
            let mut review_workspace = self
                .checkout_job(
                    &checkout,
                    "reading dirty review paths",
                    Limit::Check,
                    |checkout| checkout.observe_review(),
                )
                .await?;
            if let (Some(shard), Workspace::ReviewDirty { recovery, .. }) =
                (&shard, &mut review_workspace)
            {
                *recovery = Some(format!(
                    "nucleus move {} reviewing --shard {}",
                    shard.task, shard.index
                ));
            }
            observation.workspace = Observed::Known(review_workspace);
        }
        let planned_action = |observation: &Observation| {
            let plan = task.plan_reconciliation(observation);
            (plan.action(), plan.requires_review_publication())
        };
        let (mut action, mut publish_review) = planned_action(&observation);
        if let Some(target) = target.as_ref()
            && let Some(block) = self
                .merge_handoff(task, &observation.forge, base_tip.as_ref(), &action)
                .await?
        {
            if task.question().is_some() {
                return self.notify_question(row).await;
            }
            return self
                .merge(row, target, observation, ControlFlow::Break(block))
                .await;
        }
        if task.run().is_none()
            && matches!(
                action,
                Action::Launch { .. } | Action::Wait(WaitReason::HostUnknown)
            )
        {
            let launch_allowed = {
                let state = self.state.lock().await;
                state
                    .dispatch_mode()
                    .allows_launch(state.first_launch(task)?)
            };
            if !launch_allowed {
                return Ok(Action::Wait(WaitReason::DispatchPaused));
            }
            // A runless task needs retained-thread custody only when it can launch.
            if action == Action::Wait(WaitReason::HostUnknown) {
                match read_retained(host, task, &binding).await {
                    Ok(state) => observation.host = state,
                    Err(error) => host_error = Some(error),
                }
                (action, publish_review) = planned_action(&observation);
            }
        }
        match action {
            Action::Advance(Phase::Working) if task.phase() == Phase::Queued => {
                if forge_requested && let Some(error) = forge_error {
                    return Err(error);
                }
                if observation.workspace == Observed::Unknown {
                    return Err(workspace.err().unwrap_or(WorkError::MissingCheckout).into());
                }
                let _fence = self.effect(row).await?;
                let route = self.ensure_project_route(identity).await?;
                let Some(slots) = route.slots else {
                    return Ok(Action::Wait(WaitReason::ProjectArchived));
                };
                let allocating = self.allocations.held().clone();
                if observation.workspace == Observed::Known(Workspace::Absent)
                    && !self
                        .workspace_capacity(identity, &route, slots, allocating)
                        .await?
                {
                    return Ok(Action::Wait(WaitReason::WorkspaceCapacity));
                }
                let mut state = self.state.lock().await;
                if let Some((wait, _)) = self.launch_wait_in(&state, task, false)? {
                    return Ok(Action::Wait(wait));
                }
                if state.settings.profiles.is_none() {
                    return Err(ServiceError::ProfileConfiguration);
                }
                if state.store.dependency_blocked(&identity.id)? {
                    return Ok(Action::Wait(WaitReason::Prerequisite));
                }
                let mut admitted = task.clone();
                admitted.reconcile(&observation);
                self.commit(&mut state, row, &admitted, &event("queue_admitted"), None)?;
                state.reserve_slot(&admitted);
                Ok(action)
            }
            Action::Wait(WaitReason::WorkspaceUnknown) if let Err(error) = workspace => {
                Err(error.into())
            }
            Action::Wait(WaitReason::WorkspaceUnknown)
                if observation.workspace == Observed::Known(Workspace::Absent) =>
            {
                Err(WorkError::MissingCheckout.into())
            }
            Action::Wait(WaitReason::HostUnknown) if let Some(error) = host_error => {
                Err(ServiceError::Host(error))
            }
            Action::Wait(WaitReason::Question) => self.notify_question(row).await,
            Action::Launch {
                via: Launch::SendPrepared,
                ..
            } => self.send_prepared(row, &checkout, observation, host).await,
            Action::Launch { role, .. } => {
                Box::pin(self.reserve(row, &checkout, observation, role, host)).await
            }
            Action::RemindReport => {
                self.reserve_report_reminder(row, &checkout, &observation)
                    .await
            }
            Action::Advance(Phase::Working)
                if task.wave_review_head().is_some()
                    && let Some(shard) = &shard =>
            {
                self.finish_batch_review(row, shard, &observation).await
            }
            action @ Action::Advance(_)
                if let Some(target) = target.as_ref()
                    && publish_review =>
            {
                self.apply_reviewer_transition(row, target, &observation, action)
                    .await
            }
            Action::Merge { head } if let Some(target) = target.as_ref() => {
                self.merge(row, target, observation, ControlFlow::Continue(&head))
                    .await
            }
            Action::RerunChecks { head, cancelled } if let Some(target) = target.as_ref() => {
                self.rerun_pre_start_checks(row, target, observation, &head, *cancelled)
                    .await
            }
            Action::Close { workspace, .. } if let Some(target) = target.as_ref() => {
                Box::pin(self.close(host, row, &checkout, &route, target, workspace)).await
            }
            Action::Wait(WaitReason::ForgeUnknown) if let Some(error) = forge_error => Err(error),
            Action::Wait(_) if forge_requested && let Some(error) = forge_error => Err(error),
            action => {
                self.apply_with_limit(row, &observation, action, limit.as_ref())
                    .await
            }
        }
    }

    async fn read_current_run(
        &self,
        row: &TaskRow,
        run: &Run,
        host: &impl TaskHost,
    ) -> Result<(Observed<Host>, Option<HostError>, Option<serde_json::Value>), ServiceError> {
        let _step = Step::enter("observing the T3 run");
        let _operation = self.volume.background.start("observing a T3 run");
        let mut limited = None;
        let mut limit_fact = None;
        let (state, activity, progress, error) = match host.observe_run(run, now_ms()).await {
            Ok(seen) => {
                if run.launch().role == Role::Worker
                    && let Some(routing) = &seen.routing
                {
                    self.observe_run_routing(row, run, routing).await?;
                }
                if let Some(limit) = &seen.provider_limit {
                    let (cause, group, reset_at_ms) =
                        self.record_provider_limit(row, run, limit).await?;
                    if let Host::Current {
                        instance,
                        state: RunState::UsageLimited,
                    } = &seen.host
                    {
                        limit_fact = Some(serde_json::json!({
                            "instance": instance, "group": group, "resetAtMs": reset_at_ms,
                        }));
                        limited = Some(Observed::Known(Host::ProviderLimited {
                            instance: instance.clone(),
                            cause,
                        }));
                    }
                }
                (
                    Observed::Known(seen.host),
                    seen.activity,
                    seen.progress_at_ms,
                    None,
                )
            }
            Err(error) => {
                if run.last_send_at_ms().is_none() {
                    service_log!(
                        "{}: before reading T3 launch state for {}: {error}",
                        run.launch().instance,
                        launch_diagnostic(run)
                    );
                }
                (Observed::Unknown, None, None, Some(error))
            }
        };
        self.observe_role_state(row, &state).await?;
        self.observe_role_progress(row, run, &state, progress)
            .await?;
        self.observe_activity(row, activity).await?;
        Ok((limited.unwrap_or(state), error, limit_fact))
    }

    pub(super) fn check_forge_ready(&self) -> Result<(), ForgeError> {
        let deadline = self.forge_until.load(Ordering::Relaxed);
        if now_ms() < deadline {
            return Err(ForgeError::Deferred {
                until: UNIX_EPOCH + std::time::Duration::from_millis(deadline),
            });
        }
        Ok(())
    }

    pub(super) async fn command_forge(&self, task: &Task) -> Result<Forge, ServiceError> {
        let identity = task.identity();
        let route = self.ensure_project_route(identity).await?;
        let worktrees = self.worktrees();
        let checkout = worktrees.registered(&route.checkout, &identity.repository, &identity.id)?;
        self.read_forge(task, &checkout)
            .await
            .map(|(forge, ..)| forge)
    }

    async fn read_forge(
        &self,
        task: &Task,
        checkout: &Checkout<'_>,
    ) -> Result<(Forge, Option<PullTarget>, Option<Head>), ServiceError> {
        self.check_forge_ready()?;
        let _step = Step::enter("reading GitHub");
        let _operation = self.volume.background.start("reading GitHub");
        let identity = task.identity();
        let route = self.ensure_project_route(identity).await?;
        route.binding(checkout)?;
        let review_entry = task.identity().entry == nucleus_core::Entry::ReviewEntry;
        let branches = task_branches(task, checkout)?;
        let target = match recorded_source(task) {
            Some(pr) => Some(branches.target(&pr.url)?),
            None if review_entry => return Err(ForgeError::Identity.into()),
            None if task.phase() == Phase::Queued => None,
            None => capture_forge(self, self.forge.find_open(&branches).await)?,
        };
        let Some(target) = target else {
            return Ok((Forge::Absent, None, None));
        };
        let merge_gate = task.phase() == Phase::Merging && task.verdict().is_some();
        let (forge, base) = if merge_gate || task.awaits_check_rerun() {
            let (forge, base) =
                capture_forge(self, self.forge.observe_merge_with_base(&target).await)?;
            (forge, Some(base))
        } else {
            (
                capture_forge(self, self.forge.observe(&target).await)?,
                None,
            )
        };
        self.verify_external_merge(task, &target, &forge).await?;
        Ok((forge, Some(target), base))
    }

    async fn verify_external_merge(
        &self,
        task: &Task,
        target: &PullTarget,
        forge: &Forge,
    ) -> Result<(), ServiceError> {
        let Forge::Merged { pr, commit } = forge else {
            return Ok(());
        };
        if matches!(task.verdict(), Some(nucleus_core::Verdict::Reviewed { head, decision: nucleus_core::Review::Approve, .. }) if head == &pr.head)
        {
            return Ok(());
        }
        let source = recorded_source(task).ok_or(ForgeError::UnverifiedSource)?;
        if source.url != pr.url
            || (source.head != pr.head
                && !capture_forge(
                    self,
                    self.forge
                        .pull_descends_from(target, &source.head, &pr.head)
                        .await,
                )?)
        {
            return Err(ForgeError::UnverifiedSource.into());
        }
        Ok(capture_forge(
            self,
            self.forge.verify_merge_base(target, commit).await,
        )?)
    }

    pub(super) async fn allocate_checkout(
        &self,
        task: &Task,
        checkout: &Checkout<'_>,
        review: Option<(&Head, i32)>,
    ) -> Result<ControlFlow<WaitReason, Workspace>, ServiceError> {
        let identity = task.identity();
        let route = self.ensure_project_route(identity).await?;
        let Some(slots) = route.slots else {
            return Ok(ControlFlow::Break(WaitReason::ProjectArchived));
        };
        // Claimed before the count, so allocations beside this one count it.
        let (claim, earlier) = self.allocations.claim(&identity.id);
        if review.is_none()
            && identity.entry == nucleus_core::Entry::Brief
            && task.threads().get(Role::Worker).is_none()
            && !self
                .workspace_capacity(identity, &route, slots, earlier)
                .await?
        {
            return Ok(ControlFlow::Break(WaitReason::WorkspaceCapacity));
        }
        self.checkout_binding(identity, &route, checkout)?;
        let base_head = self.verify_route(identity, &route).await?;
        if self.initialization_due(task).await
            && self
                .checkout_job(
                    checkout,
                    "reading the task checkout",
                    Limit::Check,
                    |checkout| Ok(checkout.path().try_exists()?),
                )
                .await?
        {
            if let Some(wait) = self.launch_wait(task, false).await? {
                return Ok(ControlFlow::Break(wait));
            }
            self.checkout_job(
                checkout,
                "quarantining the interrupted checkout",
                Limit::Change,
                |checkout| checkout.quarantine_initialization(now_ms()),
            )
            .await?;
        }
        let step = "allocating the task checkout";
        // The claim moves into the job: it lasts as long as the Git call does.
        let workspace = if let Some((head, pull)) = review {
            let head = head.clone();
            let Some(permit) = self.checkout_io.allocation(identity.repository.clone()) else {
                return Ok(ControlFlow::Break(self.retry_checkout_start(task).await));
            };
            self.checkout_job(checkout, step, Limit::Change, move |checkout| {
                let _claim = claim;
                let _permit = permit;
                checkout.allocate_review(&head, pull)
            })
            .await?
        } else {
            let start = if let Some(pin) = task
                .report_task()
                .and_then(|report| report.planning_base.clone())
            {
                pin
            } else if identity.entry == nucleus_core::Entry::Brief {
                match self.published_start(identity, checkout).await? {
                    Some(start) => start,
                    None => return Ok(ControlFlow::Break(self.retry_checkout_start(task).await)),
                }
            } else {
                base_head
            };
            let Some(permit) = self.checkout_io.allocation(identity.repository.clone()) else {
                return Ok(ControlFlow::Break(self.retry_checkout_start(task).await));
            };
            self.checkout_job(checkout, step, Limit::Change, move |checkout| {
                let _claim = claim;
                let _permit = permit;
                checkout.allocate(&start)
            })
            .await?
        };
        // A project change made meanwhile discards this result. The checkout
        // stays the task's own, and a later pass adopts it.
        let current = self.project_for(identity).await?;
        if current.slots.is_none() {
            return Ok(ControlFlow::Break(WaitReason::ProjectArchived));
        }
        if current != route {
            return Ok(ControlFlow::Break(self.retry_checkout_start(task).await));
        }
        Ok(ControlFlow::Continue(workspace))
    }

    /// Retry checkout preparation after short-lived contention or a route change.
    async fn retry_checkout_start(&self, task: &Task) -> WaitReason {
        self.state.lock().await.schedule.wake(
            &task.identity().id,
            tokio::time::Instant::now() + schedule::RETRY,
            Priority::Effect.for_phase(task.phase()),
        );
        WaitReason::Starting
    }

    /// A brief task starts from the fetched published base, which must hold
    /// every landed prerequisite. The registered checkout's local branch can be
    /// behind it. `None` while another fetch has the repository: waiting here
    /// would hold this pass on another task's work.
    async fn published_start(
        &self,
        identity: &nucleus_core::Identity,
        checkout: &Checkout<'_>,
    ) -> Result<Option<Head>, ServiceError> {
        let Ok(turn) = self
            .merges
            .fetch_turn(checkout.repository())
            .try_lock_owned()
        else {
            return Ok(None);
        };
        let landings = self.prerequisite_landings(identity).await?;
        let base = identity.base.clone();
        Ok(Some(
            self.fetch_registered(checkout, turn, Limit::Change, move |checkout| {
                checkout.published_start(&base, &landings)
            })
            .await?,
        ))
    }

    /// Run a fetch in the registered repository, holding its turn: concurrent
    /// moves of one tracking ref fail.
    pub(super) async fn fetch_registered<T: Send + 'static>(
        &self,
        checkout: &Checkout<'_>,
        _turn: OwnedMutexGuard<()>,
        limit: Limit,
        operation: impl FnOnce(&Checkout<'_>) -> Result<T, WorkError> + Send + 'static,
    ) -> Result<T, WorkError> {
        let fetch = checkout.job(
            self.git.clone(),
            Redactor::new([], RedactionRules::common()),
            operation,
        );
        // The fetch moves a ref every task of the repository reads, so a fetch
        // still running holds back all of them.
        let repository = checkout.repository().to_string_lossy();
        self.volume
            .run_with_deadline(
                &repository,
                "fetching the published base",
                limit,
                self.volume.check,
                fetch,
            )
            .await?
    }

    async fn initialization_due(&self, task: &Task) -> bool {
        // A possible send binds its role durably, even after the run settles.
        // A volume wait carries a detail and says nothing about initialization.
        let id = &task.identity().id;
        (task.first_launch() || task.phase() == Phase::Reviewing)
            && task.run().is_none()
            && task.threads().get(Role::Worker).is_none()
            && task.threads().get(Role::Reviewer).is_none()
            && {
                let state = self.state.lock().await;
                state.wait_reason(id) == Some(WaitReason::WorkspaceUnknown)
                    && state.wait_detail(id).is_none()
            }
    }

    /// Whether the project's workspace budget has room, counting each checkout
    /// present on disk or named in `allocating`.
    pub(super) async fn workspace_capacity(
        &self,
        identity: &nucleus_core::Identity,
        route: &ProjectRoute,
        slots: u32,
        allocating: BTreeSet<String>,
    ) -> Result<bool, ServiceError> {
        let candidates = self
            .state
            .lock()
            .await
            .store
            .project_workspace_candidates(&identity.id, &route.repositories)?;
        let work = self.storage.work().clone();
        let count = move |_| {
            work.verify()?;
            let mut in_flight = 0_u32;
            for (task, repository) in candidates {
                if allocating.contains(&task) {
                    in_flight += 1;
                    continue;
                }
                let path = nucleus_work::checkout_path(work.path(), &repository, &task);
                match std::fs::symlink_metadata(path) {
                    Ok(_) => in_flight += 1,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(WorkError::from(error)),
                }
            }
            work.verify()?;
            Ok(in_flight)
        };
        let in_flight = self
            .volume
            .run(&identity.id, "counting task checkouts", Limit::Check, count)
            .await
            .map_err(WorkError::from)??;
        Ok(in_flight < slots.saturating_mul(2))
    }

    async fn rotate_outdated_wave_reviewer(&self, updated: &mut Task) -> Result<(), ServiceError> {
        if updated.phase() == Phase::Reviewing
            && let Some(pr) = updated.pull_request()
            && let Some(shard) = self.batch_execution(&updated.identity().id).await?
            && shard
                .reviewed_head
                .as_ref()
                .is_some_and(|head| head != &pr.head)
        {
            updated.rotate_wave_reviewer();
        }
        Ok(())
    }

    async fn configured_pre_merge_check(&self, task: &Task) -> Option<String> {
        let route = self.project_for(task.identity()).await.ok()?;
        route
            .pre_merge_check
            .filter(|_| route.require_up_to_date_base)
    }

    pub(super) async fn apply(
        &self,
        row: &TaskRow,
        observation: &Observation,
        action: Action,
    ) -> Result<Action, ServiceError> {
        self.apply_with_limit(row, observation, action, None).await
    }

    async fn apply_with_limit(
        &self,
        row: &TaskRow,
        observation: &Observation,
        action: Action,
        limit: Option<&serde_json::Value>,
    ) -> Result<Action, ServiceError> {
        let reconciliation = row.task.plan_reconciliation(observation);
        let merge_recovery = reconciliation.returns_to_work_after_merge_check();
        let kind = match &action {
            Action::Advance(_)
                if matches!(
                    observation.host,
                    Observed::Known(Host::Current {
                        state: RunState::AssignmentRejected,
                        ..
                    })
                ) =>
            {
                "assignment_input_rejected"
            }
            Action::Advance(_) | Action::Relaunch(_) | Action::Ask(_)
                if matches!(
                    observation.host,
                    Observed::Known(Host::ProviderLimited { .. })
                ) && row
                    .task
                    .run()
                    .is_some_and(|run| !run.revoked() && run.report().is_none()) =>
            {
                "provider_limit"
            }
            Action::Advance(_)
                if matches!(
                    observation.host,
                    Observed::Known(Host::Current {
                        state: RunState::ParentEnded,
                        ..
                    })
                ) =>
            {
                "delegated_parent_ended"
            }
            Action::Advance(_) if merge_recovery => "merge_returned_to_work",
            Action::Advance(Phase::ReportReady) => "report_ready",
            Action::Advance(Phase::Blocked | Phase::Error) => "report_only_worker_returned",
            Action::Advance(_) => "phase_reconciled",
            Action::Revoke => "run_revoked",
            Action::Relaunch(_) => "run_failed",
            Action::Ask(_) => "question_asked",
            _ => return Ok(action),
        };
        let pre_merge_check = if merge_recovery {
            self.configured_pre_merge_check(&row.task).await
        } else {
            None
        };
        let mut updated = reconciliation.into_updated_task(pre_merge_check.as_deref());
        self.rotate_outdated_wave_reviewer(&mut updated).await?;
        let mut audit = event(kind);
        if kind == "provider_limit" {
            audit.detail =
                serde_json::json!({"cause": updated.threads().last_provider_limit, "providerLimit": limit}).to_string();
        }
        if kind == "merge_returned_to_work" {
            audit.detail = serde_json::json!({
                "instruction": updated.work_instruction(),
                "priorVerdict": row.task.verdict(),
            })
            .to_string();
        }
        if matches!(kind, "delegated_parent_ended" | "assignment_input_rejected")
            && let Some(run) = row.task.run()
        {
            audit.detail = serde_json::json!({
                "instance": run.launch().instance,
                "thread": run.launch().thread,
                "outcome": if kind == "delegated_parent_ended" {
                    "parent ended before the delegated child started"
                } else {
                    "assignment failed the host input-size check before execution"
                },
            })
            .to_string();
        }
        self.note_report_ready(row, &mut updated, &mut audit)
            .await?;
        if row.task.phase() != updated.phase() && updated.phase() == Phase::Closing {
            crate::presentation::note_merge(&mut audit, &observation.forge);
        }
        self.save(row, updated, &audit).await?;
        Ok(action)
    }

    async fn note_report_ready(
        &self,
        row: &TaskRow,
        updated: &mut Task,
        audit: &mut EventDraft,
    ) -> Result<(), ServiceError> {
        if updated.phase() == Phase::ReportReady
            && let Some(report) = updated.report_task()
            && let Some(delivery) = &report.delivery
            && let Some(artifact) = &delivery.artifact
        {
            audit.detail =
                serde_json::json!({ "artifact": delivery.artifact, "summary": delivery.summary })
                    .to_string();
            if row.task.phase() != Phase::ReportReady
                && report.notice_attempted
                && self
                    .state
                    .lock()
                    .await
                    .store
                    .last_report_artifact(&updated.identity().id)?
                    .is_some_and(|prior| prior != *artifact)
            {
                updated.reopen_report_notice();
            }
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "freeze the assignment, workspace and parent together"
    )]
    async fn reserve(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        mut observation: Observation,
        role: Role,
        host: &impl TaskHost,
    ) -> Result<Action, ServiceError> {
        let _fence = self.effect(row).await?;
        if self.dependencies_blocked(row).await? {
            return Ok(Action::Wait(WaitReason::Prerequisite));
        }
        let authored = self.with_trailer_authors(row).await;
        let task = &authored.task;
        let identity = task.identity();
        let route = self.ensure_project_route(identity).await?;
        {
            let mut state = self.state.lock().await;
            if let Some((wait, _)) = self.launch_wait_in(&state, task, false)? {
                if state.release_slot(&identity.id) {
                    state.wake_capacity(tokio::time::Instant::now());
                }
                return Ok(Action::Wait(wait));
            }
            state.reserve_slot(task);
        }
        let selected = match self.select_launch(task, &observation, role, host).await? {
            LaunchSelection::Profile(selected) => selected,
            LaunchSelection::Paused => return Ok(Action::Wait(WaitReason::DispatchPaused)),
        };
        if let Some(wait) = self.gate_allowance(row).await? {
            return Ok(wait);
        }
        let via = selected.intent.via().clone();
        if role == Role::Worker && observation.workspace == Observed::Known(Workspace::Absent) {
            match self.allocate_checkout(task, checkout, None).await? {
                ControlFlow::Continue(workspace) => {
                    observation.workspace = Observed::Known(workspace);
                }
                ControlFlow::Break(wait) => return Ok(Action::Wait(wait)),
            }
        }
        let instance = task.next_launch_instance()?;
        let binding = route.binding(checkout)?;
        let target = match self
            .run_target(task, checkout, &route, &observation, role)
            .await?
        {
            ControlFlow::Continue(target) => target,
            ControlFlow::Break(wait) => return Ok(Action::Wait(wait)),
        };
        let (ticket_path, run_scratch, test_temp) = self
            .reserve_run_scratch(&identity.id, checkout, &instance, route.test_temp)
            .await?;
        let scratch = run_scratch.path;
        let bindings = ScratchBindings {
            scratch: &scratch,
            test_temp: &test_temp,
        };
        let profile = &selected.native;
        let shard = self.batch_execution(&identity.id).await?;
        let batch = match (shard.as_ref(), &target) {
            (Some(shard), LaunchTarget::Worker { .. } | LaunchTarget::ReportOnly { .. }) => {
                self.batch_worker_assignment(
                    shard,
                    row,
                    checkout,
                    &observation.workspace,
                    bindings,
                    &ticket_path,
                )
                .await?
            }
            (Some(shard), LaunchTarget::WaveReview { head }) => Some(
                self.batch_review_assignment(
                    shard,
                    head,
                    bindings,
                    &ticket_path,
                    checkout,
                    selected.intent.shared_model(),
                )
                .await?,
            ),
            _ => None,
        };
        let (lanes, dependencies, readable_reports) = self.prompt_context(row, &route).await?;
        let wave_review = matches!(target, LaunchTarget::WaveReview { .. });
        let (assignment, page, artifact) = if let Some(batch) = batch {
            (batch.assignment, batch.page, Some(batch.artifact))
        } else {
            let assignment = {
                let description = self.revision_description(task, checkout, &target).await;
                Prompt {
                    row: &authored,
                    target,
                    via: &via,
                    replaced_thread: selected.intent.replaced_thread(),
                    instance: &instance,
                    checkout: checkout.path(),
                    scratch: &scratch,
                    test_temp: &test_temp,
                    branch: checkout.branch(),
                    pr_description: description.as_deref(),
                    model: &profile.model,
                    shared_model: selected.intent.shared_model(),
                    lanes: &lanes,
                    dependencies: &dependencies,
                    readable_reports: &readable_reports,
                    command: &self.report_command,
                    ticket: &ticket_path,
                }
                .render()
            };
            (assignment, None, None)
        };
        if self.assignment_blocked(row, &assignment).await? {
            return Ok(Action::Wait(WaitReason::AssignmentTooLarge));
        }
        let continuing_worker = role == Role::Worker && matches!(via, Launch::Continue { .. });
        let continuing_batch_role = shard.is_some() && matches!(via, Launch::Continue { .. });
        let parent = match self
            .prepare_run_parent(
                row,
                checkout,
                &binding,
                continuing_worker || continuing_batch_role,
            )
            .await?
        {
            ControlFlow::Continue(parent) => parent,
            ControlFlow::Break(reason) => return Ok(Action::Wait(reason)),
        };
        let title = if let Some(shard) = &shard {
            match (role, page.as_ref()) {
                (Role::Worker, Some(page)) if page.is_exception_sweep => {
                    format!("Shard {} · Exception sweep", shard.index)
                }
                (Role::Worker, Some(page)) => {
                    format!("Shard {} · Wave {}", shard.index, page.wave_number)
                }
                (Role::Worker, None) => format!("Shard {} · Publish or revise PR", shard.index),
                (Role::Reviewer, _) if wave_review => {
                    format!("Shard {} · Review wave {}", shard.index, shard.wave)
                }
                (Role::Reviewer, _) => format!("Shard {} · Review PR", shard.index),
            }
        } else {
            crate::titles::child_title(task, row.number, role)
        };
        let mut inputs = host.prepare_launch(LaunchRequest {
            binding,
            parent,
            reuse_parent: continuing_worker || continuing_batch_role,
            batch_shard: shard.is_some(),
            title,
            profile,
            via: &via,
            instance: &instance,
            started_at: now_ms(),
            text: assignment.text,
        })?;
        inputs.scratch = Some(scratch);
        let (mut updated, credential) = freeze_launch(task, &observation, inputs, &selected)?;
        if let Some(root_id) = run_scratch.barge_root_id {
            updated.set_run_scratch_root_id(root_id);
        }
        if shard.is_some() {
            updated.retain_replaced_batch_role();
        }
        let prompt = (lanes, assignment.size);
        let wave = page
            .as_ref()
            .map(|page| nucleus_store::batch::WaveChange::Lease {
                checkout: checkout.path(),
                page,
                fresh_worker: matches!(via, Launch::Create),
            });
        self.persist_reservation(
            row,
            &updated,
            credential,
            &selected,
            (via, prompt, artifact),
            wave,
        )
        .await
    }

    /// Fix what a new run works on from one observation. A PR review also reads
    /// the base it diffs against.
    async fn run_target<'a>(
        &self,
        task: &'a Task,
        checkout: &Checkout<'_>,
        route: &ProjectRoute,
        observation: &'a Observation,
        role: Role,
    ) -> Result<ControlFlow<WaitReason, LaunchTarget<'a>>, ServiceError> {
        let open = match &observation.forge {
            Observed::Known(Forge::Open { pr, .. }) => Some(pr),
            _ => None,
        };
        if role == Role::Worker {
            let head = match &observation.workspace {
                Observed::Known(Workspace::Clean(head)) => Some(head),
                _ => None,
            };
            let pr = open.or_else(|| task.pull_request());
            return Ok(ControlFlow::Continue(LaunchTarget::worker(task, head, pr)));
        }
        if let Some(head) = task.wave_review_head() {
            return Ok(ControlFlow::Continue(LaunchTarget::WaveReview { head }));
        }
        let Some(pr) = open else {
            return Ok(ControlFlow::Break(WaitReason::ForgeUnknown));
        };
        let identity = task.identity();
        let Ok(turn) = self
            .merges
            .fetch_turn(checkout.repository())
            .try_lock_owned()
        else {
            return Ok(ControlFlow::Break(self.retry_checkout_start(task).await));
        };
        self.verify_route(identity, route).await?;
        let base = identity.base.clone();
        let base = self
            .fetch_registered(checkout, turn, Limit::Change, move |checkout| {
                checkout.fetch_base(&base)
            })
            .await?;
        Ok(ControlFlow::Continue(LaunchTarget::PrReview { pr, base }))
    }

    /// An unlaunched review entry with no declaration takes its authors from
    /// commit trailers. A failed read never holds the launch.
    async fn with_trailer_authors<'row>(&self, row: &'row TaskRow) -> Cow<'row, TaskRow> {
        if !row.task.can_declare_author_models() {
            return Cow::Borrowed(row);
        }
        match self.read_trailer_authors(&row.task).await {
            Ok(Some(task)) => Cow::Owned(TaskRow {
                task,
                ..row.clone()
            }),
            Ok(None) => Cow::Borrowed(row),
            Err(error) => {
                service_log!(
                    "{}: commit trailers unread: {error}",
                    row.task.identity().id
                );
                Cow::Borrowed(row)
            }
        }
    }

    async fn read_trailer_authors(&self, task: &Task) -> Result<Option<Task>, ServiceError> {
        let pr = task.pull_request().ok_or(ServiceError::Input)?;
        let identity = task.identity();
        let target =
            Branches::for_review_entry(&identity.repository, &identity.base)?.target(&pr.url)?;
        self.check_forge_ready()?;
        let messages = capture_forge(
            self,
            self.forge.review_entry_messages(&target, &pr.head).await,
        )?;
        let models = trailer_models(messages.iter().flatten().map(String::as_str));
        if models.is_empty() {
            return Ok(None);
        }
        let author = capture_forge(
            self,
            self.forge.review_entry_author(&target, &pr.head).await,
        )?;
        Ok(author.and_then(|github_author| {
            task.clone().with_author_declaration(AuthorDeclaration {
                models,
                github_author,
                authoring_system: "commit trailers".into(),
                attested_by: "commit trailers".into(),
                provenance: format!("Co-Authored-By commit trailers up to {}", pr.head),
            })
        }))
    }

    async fn reserve_report_reminder(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        observation: &Observation,
    ) -> Result<Action, ServiceError> {
        let _fence = self.effect(row).await?;
        let task = &row.task;
        if !self.dispatch_mode().await.allows_launch(false) {
            return Ok(Action::Wait(WaitReason::DispatchPaused));
        }
        if self.dependencies_blocked(row).await? {
            return Ok(Action::Wait(WaitReason::Prerequisite));
        }
        let prior = task.run().ok_or(ServiceError::Input)?;
        let instance = task.next_launch_instance()?;
        let route = self.project_for(task.identity()).await?;
        let (ticket_path, run_scratch, test_temp) = self
            .reserve_run_scratch(&task.identity().id, checkout, &instance, route.test_temp)
            .await?;
        let scratch = run_scratch.path;
        let bindings = ScratchBindings {
            scratch: &scratch,
            test_temp: &test_temp,
        };
        let assignment = if let Some(shard) = self.batch_execution(&task.identity().id).await?
            && shard.phase.wave_worker()
        {
            let directory = prior
                .launch()
                .scratch
                .as_deref()
                .ok_or(ServiceError::Ticket)?;
            let callback =
                crate::prompt::bound_command(&self.report_command, "report", &ticket_path);
            batch_assignment(
                bindings,
                &format!(
                    "Recover the actual result for shard {} wave {} from `{}` and the current checkout. Do not redo work. If the complete result can be proven and the checkout is clean, send the same wave_complete JSON format on stdin to `{callback}`. Exit status zero means accepted. If the result is incomplete, end this turn and the engine will reconcile it.",
                    shard.index,
                    shard.wave,
                    directory.join("wave.json").display()
                ),
            )
        } else {
            report_reminder(task, prior, &self.report_command, &ticket_path, bindings)
        };
        let binding = self.checkout_binding(task.identity(), &route, checkout)?;
        let mut inputs =
            T3::prepare_report_reminder(prior, &binding, &instance, now_ms(), &assignment.text)?;
        inputs.scratch = Some(scratch);
        let mut seed = [0; 32];
        getrandom::fill(&mut seed).map_err(|_| ServiceError::Ticket)?;
        let mut updated = task.clone();
        let credential = updated.reserve_report_reminder(observation, inputs, &seed)?;
        if let Some(root_id) = run_scratch.barge_root_id {
            updated.set_run_scratch_root_id(root_id);
        }
        let run = updated.run().ok_or(ServiceError::Input)?;
        self.storage.database().verify()?;
        let prompt = (LaneContext::default(), assignment.size);
        self.write_run_files(task, &updated, credential, prompt, None)
            .await?;
        let mut audit = event("run_reserved");
        audit.detail = serde_json::json!({
            "reportReminderFor": prior.launch().instance,
            "instance": instance,
        })
        .to_string();
        let id = &task.identity().id;
        if let Err(error) = self.save(row, updated.clone(), &audit).await {
            self.clear_ticket(id, run).await;
            return Err(error);
        }
        self.clear_ticket(id, prior).await;
        Ok(Action::RemindReport)
    }

    #[cfg(test)]
    fn launch_paths(
        &self,
        checkout: &Checkout<'_>,
        instance: &str,
    ) -> Result<(PathBuf, PathBuf), ServiceError> {
        let root = self.storage.scratch();
        let ticket = ticket::path(root, instance);
        let scratch = root.path().join(scratch::relative_path(instance));
        if ticket.starts_with(checkout.path()) || scratch.starts_with(checkout.path()) {
            return Err(ServiceError::Ticket);
        }
        Ok((ticket, scratch))
    }

    async fn reserve_run_scratch(
        &self,
        task: &str,
        checkout: &Checkout<'_>,
        instance: &str,
        placement: TestTempPlacement,
    ) -> Result<(PathBuf, scratch::RunScratch, PathBuf), ServiceError> {
        let ticket = ticket::path(self.storage.scratch(), instance);
        if ticket.starts_with(checkout.path()) {
            return Err(ServiceError::Ticket);
        }
        let checkout_path = checkout.path().to_path_buf();
        let instance = instance.to_owned();
        let (run_scratch, test_temp) = self
            .scratch_job(task, "preparing run scratch", move |root, custody| {
                root.verify().map_err(WorkError::from)?;
                let _step = custody.mutate().map_err(WorkError::from)?;
                let run_scratch = scratch::prepare_run_scratch(root, &instance)?;
                if run_scratch.path.starts_with(&checkout_path) {
                    return Err(ServiceError::Ticket);
                }
                let test_temp =
                    scratch::prepare_test_temp(root, &instance, &run_scratch.path, placement)?;
                Ok((run_scratch, test_temp))
            })
            .await?;
        Ok((ticket, run_scratch, test_temp))
    }

    async fn assignment_blocked(
        &self,
        row: &TaskRow,
        assignment: &Assignment,
    ) -> Result<bool, ServiceError> {
        let Some(mut cause) = assignment.too_large() else {
            return Ok(false);
        };
        cause["version"] = serde_json::json!(row.version);
        let mut audit = event("assignment_too_large");
        audit.detail = cause.to_string();
        let id = &row.task.identity().id;
        if self
            .state
            .lock()
            .await
            .store
            .claim_task_effect(id, &audit, false)?
            .is_some()
        {
            service_log!(
                "{id}: assignment exceeds the T3 message limit: {}",
                audit.detail
            );
        }
        Ok(true)
    }

    pub(super) async fn reconcile_live_parent(&self, row: &TaskRow) -> Result<(), ServiceError> {
        let task = &row.task;
        let identity = task.identity();
        if self.state.lock().await.store.is_batch(&identity.id)? {
            return Ok(());
        }
        let path = nucleus_work::checkout_path(
            self.storage.work().path(),
            &identity.repository,
            &identity.id,
        );
        if !self.host.projects_synchronized()
            || !crate::acp::wants_parent_hold(
                row,
                self.dispatch_mode().await,
                false,
                self.active_parent_role(task, &path),
                now_ms(),
            )
        {
            return Ok(());
        }

        let _fence = self.effect(row).await?;
        let route = self.ensure_project_route(identity).await?;
        let worktrees = self.worktrees();
        let checkout = worktrees.registered(&route.checkout, &identity.repository, &identity.id)?;
        let binding = self.checkout_binding(identity, &route, &checkout)?;
        self.reconcile_parent_hold(row, &checkout, &binding, false)
            .await?;
        Ok(())
    }

    async fn prepare_run_parent(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        binding: &Binding,
        continuing_worker: bool,
    ) -> Result<ControlFlow<WaitReason, Option<ParentRun>>, ServiceError> {
        if continuing_worker {
            return Ok(ControlFlow::Continue(None));
        }
        if let Some(wait) = self.launch_wait(&row.task, false).await? {
            return Ok(ControlFlow::Break(wait));
        }
        match self
            .reconcile_parent_hold(row, checkout, binding, true)
            .await?
        {
            Some(parent) => Ok(ControlFlow::Continue(Some(parent))),
            None => Ok(ControlFlow::Break(WaitReason::Starting)),
        }
    }

    async fn parent_hold_context(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        preparing_launch: bool,
        now: u64,
    ) -> Result<Option<(Option<ParentDelivery>, String, String)>, ServiceError> {
        let task = &row.task;
        let id = &task.identity().id;
        let state = self.state.lock().await;
        if !crate::acp::wants_parent_hold(
            row,
            state.dispatch_mode(),
            preparing_launch
                && state
                    .dispatch_mode()
                    .allows_launch(state.first_launch(task)?),
            self.active_parent_role(task, checkout.path()),
            now,
        ) {
            return Ok(None);
        }
        let title = match state.shard_thread_title(task)? {
            Some(title) => title,
            None => task.identity().reference.clone(),
        };
        Ok(Some((
            state.store.current_parent_hold(id)?,
            title,
            crate::presentation::role_start_line(task, &state.store),
        )))
    }

    pub(super) async fn reconcile_parent_hold(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        binding: &Binding,
        preparing_launch: bool,
    ) -> Result<Option<ParentRun>, ServiceError> {
        let provider = self.acp_provider();
        let now = now_ms();
        let Some((prior, title, prompt)) = self
            .parent_hold_context(row, checkout, preparing_launch, now)
            .await?
        else {
            return Ok(None);
        };
        let shell = self.host.parent_shell(binding, provider);
        let live = preparing_launch && matches!(&shell, Ok(ParentShell::Listed(turn)) if turn.busy);
        if let Some(prior) = &prior
            && prior.result == ParentResult::Pending
        {
            let stored = StoredParent::read(prior)?;
            if stored.unresolved() {
                return match self
                    .reconcile_parent_delivery(row, prior, stored, binding, live, preparing_launch)
                    .await?
                {
                    ParentRecovery::Settled(parent) => Ok(parent),
                    ParentRecovery::Replace(mut write) => {
                        write.set_hold_label(&prompt);
                        self.send_run_parent(row, checkout, *write, Some(prior), true)
                            .await?;
                        Ok(None)
                    }
                };
            }
        } else if let Some(prior) = &prior
            && live
        {
            return Ok(self
                .host
                .live_parent(binding, provider, &prior.command)
                .await?);
        }
        let shell = shell.map_err(|error| self.parent_not_sent(error))?;
        if matches!(shell, ParentShell::Deleted) {
            return Ok(None);
        }
        let launch = format!("{}-launch", nucleus_hosts::parent_thread(checkout.path()));
        let missing_dispatch = matches!(shell, ParentShell::Missing)
            && prior
                .as_ref()
                .is_some_and(|record| !record.command.starts_with(&launch));
        let missing_after_start_deadline = matches!(shell, ParentShell::Missing)
            && prior.as_ref().is_some_and(|record| {
                record.result == ParentResult::Accepted && record.due_ms <= crate::acp::ms(now)
            });
        if matches!(shell, ParentShell::Archived)
            || missing_dispatch
            || missing_after_start_deadline
        {
            if let Some(write) = self
                .host
                .prepare_parent_unarchive(binding, provider)
                .await?
            {
                self.send_run_parent(row, checkout, write, None, false)
                    .await?;
                return Ok(None);
            }
            if !missing_after_start_deadline || missing_dispatch {
                return Ok(None);
            }
        }
        if let Some(write) = parent_hold_write(
            row,
            binding,
            provider,
            (&title, &prompt),
            shell,
            prior.as_ref(),
            preparing_launch,
        )? {
            if write.creates_thread() {
                self.host.check_parent_provider(provider).await?;
            }
            self.send_run_parent(row, checkout, write, prior.as_ref(), false)
                .await?;
        }
        Ok(None)
    }

    async fn send_run_parent(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        write: nucleus_hosts::ParentWrite,
        prior: Option<&ParentDelivery>,
        replaced: bool,
    ) -> Result<(), ServiceError> {
        let Some(_permit) = self
            .dispatch_gate(
                &row.task,
                DispatchTarget::Run {
                    frozen: write.binding(),
                    checkout,
                    launch: false,
                },
            )
            .await?
        else {
            return Err(self.parent_not_sent(HostError::Uncertain));
        };
        self.ensure_parent_reader(&row.task.identity().id, checkout.path())
            .await?;
        if replaced {
            self.send_parent_attempt(row, write, prior, true).await?;
        } else {
            self.deliver_parent(row, write, prior).await?;
        }
        self.recheck_effect(row, WaitReason::HostUnknown).await;
        Ok(())
    }

    async fn prompt_context(
        &self,
        row: &TaskRow,
        route: &ProjectRoute,
    ) -> Result<(LaneContext, crate::DependencyStatus, Vec<String>), ServiceError> {
        let task = &row.task;
        let policy = nucleus_core::profiles::BriefPolicy::parse(&task.brief().text)
            .map_err(nucleus_core::profiles::ProfileLaunchError::Brief)?;
        let state = self.state.lock().await;
        let dependencies =
            crate::DependencyStatus::read(&state, row, &crate::ControllerScope::default())?;
        let mut context = LaneContext::default();
        let project = &route.project_id;
        let mut keys = if let Some(lane) = task.report_task().and_then(|report| report.lane.clone())
        {
            vec![lane]
        } else {
            policy.lanes().to_vec()
        };
        if let Some(link) = state.store.task_runway_link(&task.identity().id)?
            && link.project_id == *project
            && !keys.contains(&link.lane_key)
        {
            keys.push(link.lane_key);
        }
        if task.report_task().is_none()
            && let Some(source) = state.store.task_source(&task.identity().id)?
            && source.project_id == *project
            && let Some(item) = state.store.item(project, &source.item_id)?
        {
            for key in item.content.lanes {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        for key in keys {
            if let Some(lane) = state.store.lane_context(project, &key)? {
                context.memberships.push(lane);
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for key in policy.lane_documents {
            if !seen.insert(key.clone()) {
                continue;
            }
            if let Some(lane) = state
                .store
                .lane(project, &key)?
                .filter(|lane| !lane.document.document.is_empty())
            {
                context.pins.push(lane);
            } else {
                context.missing.push(key);
            }
        }
        let readable_reports = self.readable_predecessors(&state, task)?;
        Ok((context, dependencies, readable_reports))
    }

    async fn persist_reservation(
        &self,
        row: &TaskRow,
        updated: &Task,
        credential: CallbackCredential,
        selected: &SelectedLaunch,
        (via, prompt, artifact): (Launch, (LaneContext, PromptSize), Option<BatchArtifact>),
        wave: Option<nucleus_store::batch::WaveChange<'_>>,
    ) -> Result<Action, ServiceError> {
        let run = updated.run().ok_or(ServiceError::Input)?;
        self.storage.database().verify()?;
        let mut audit = event("run_reserved");
        let pins: Vec<_> = prompt
            .0
            .pins
            .iter()
            .map(nucleus_store::planning::Lane::artifact)
            .collect();
        self.write_run_files(&row.task, updated, credential, prompt, artifact)
            .await?;
        let mut detail = serde_json::Map::new();
        if !pins.is_empty() {
            detail.insert("laneDocumentPins".into(), serde_json::json!(pins));
        }
        // Only commit trailers add an author record while reserving a launch.
        if row.task.review_author().is_none()
            && let Some(author) = updated.review_author()
        {
            detail.insert(
                "authorModels".into(),
                serde_json::json!({"source": "trailers", "models": author.models}),
            );
        }
        let intent = &selected.intent;
        if let Some(ceiling) = intent.step_up_from() {
            detail.insert(
                "profileStepUp".into(),
                serde_json::json!({
                    "ordinaryCeiling": ceiling,
                    "selectedCapability": intent.profile().capability,
                    "reason": "Every eligible profile within the ordinary ceiling is paused."
                }),
            );
        }
        if let Some(worker) = intent.critical_fallback_worker() {
            let receipt = CriticalReviewFallback {
                at_ms: run.launch().started_at,
                run_instance: run.launch().instance.clone(),
                worker_profile_id: worker.into(),
                reviewer_profile_id: intent.profile().id.clone(),
                reason: "The selected reviewer is below the worker's capability bracket.".into(),
            };
            detail.insert("criticalReviewFallback".into(), serde_json::json!(receipt));
        }
        if let Some(message) = intent.shared_model() {
            detail.insert(
                "sharedModel".into(),
                serde_json::json!({
                    "runInstance": intent.instance(),
                    "message": message
                }),
            );
        }
        if !detail.is_empty() {
            audit.detail = serde_json::Value::Object(detail).to_string();
        }
        let saved = {
            let mut state = self.state.lock().await;
            if state.store.dependency_blocked(&row.task.identity().id)? {
                Ok(Action::Wait(WaitReason::Prerequisite))
            } else if selected.is_current(&state) {
                let version = if let Some(wave) = wave {
                    let allowance = state.allowance_transition(&row.task, updated, &audit.kind);
                    let version = state.store.save_batch_wave(
                        row,
                        updated,
                        &audit,
                        Some(&selected.group),
                        allowance,
                        wave,
                    )?;
                    self.profile_usage_changes.send_replace(());
                    self.task_committed(&mut state, row, updated, &audit, version);
                    Ok(version)
                } else {
                    self.commit(&mut state, row, updated, &audit, Some(&selected.group))
                };
                version.map(|_| Action::Launch {
                    role: run.launch().role,
                    via,
                })
            } else {
                Ok(Action::Wait(WaitReason::Starting))
            }
        };
        if !matches!(saved, Ok(Action::Launch { .. })) {
            self.clear_ticket(&row.task.identity().id, run).await;
        }
        saved
    }

    /// Write the reserved run's prompt artifacts and report ticket.
    async fn write_run_files(
        &self,
        prior: &Task,
        reserved: &Task,
        credential: CallbackCredential,
        (lanes, size): (LaneContext, PromptSize),
        artifact: Option<BatchArtifact>,
    ) -> Result<(), ServiceError> {
        let (prior, reserved) = (prior.clone(), reserved.clone());
        let endpoint = format!("http://{}", self.callback);
        let id = prior.identity().id.clone();
        self.scratch_job(&id, "writing run scratch", move |root, custody| {
            let run = reserved.run().ok_or(ServiceError::Input)?;
            root.verify().map_err(WorkError::from)?;
            {
                let _step = custody.mutate().map_err(WorkError::from)?;
                write_prompt_artifacts(
                    root,
                    run,
                    &prior,
                    &lanes,
                    &size,
                    artifact
                        .as_ref()
                        .map(|(name, bytes)| (*name, bytes.as_slice())),
                )?;
            }
            let _step = custody.mutate().map_err(WorkError::from)?;
            ticket::prepare(root, &reserved, run, &credential, &endpoint)
        })
        .await
    }

    async fn send_prepared(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        mut observation: Observation,
        host: &impl TaskHost,
    ) -> Result<Action, ServiceError> {
        let task = &row.task;
        if task
            .run()
            .is_some_and(|run| run.last_send_at_ms().is_none())
            && self.dependencies_blocked(row).await?
        {
            return Ok(Action::Wait(WaitReason::Prerequisite));
        }
        let role = task.run().ok_or(ServiceError::Input)?.launch().role;
        if role == Role::Reviewer {
            if task.wave_review_head().is_none() {
                observation.forge = Observed::Known(self.read_forge(task, checkout).await?.0);
            }
            observation.workspace = seen_workspace(self.observe_checkout(checkout).await)?;
        }
        let action = decide(task, &observation);
        if !matches!(
            action,
            Action::Launch {
                via: Launch::SendPrepared,
                ..
            }
        ) {
            return self.apply(row, &observation, action).await;
        }
        if let Some(wait) = self.pause_prepared(row, &observation).await? {
            return Ok(wait);
        }
        if let Some(wait) = self.launch_wait(task, false).await? {
            return Ok(Action::Wait(wait));
        }
        let (sent, result, _) = match self.send(row, checkout, host).await? {
            SendAttempt::Sent(sent) => *sent,
            SendAttempt::Allowance => return Ok(Action::Wait(WaitReason::Question)),
            SendAttempt::Prerequisite => return Ok(Action::Wait(WaitReason::Prerequisite)),
            SendAttempt::Stopped => {
                return Box::pin(self.stop_run(row, checkout, observation, host)).await;
            }
            SendAttempt::Wait(wait) => return Ok(Action::Wait(wait)),
            SendAttempt::Deferred => {
                return Ok(self
                    .pause_prepared(row, &observation)
                    .await?
                    .unwrap_or(Action::Wait(WaitReason::HostUnknown)));
            }
        };
        if result == SendOutcome::Rejected {
            observation.host = Observed::Known(current(&sent.task, RunState::Rejected)?);
            let next = decide(&sent.task, &observation);
            return self.apply(&sent, &observation, next).await;
        }
        Ok(action)
    }

    async fn revision_description(
        &self,
        task: &Task,
        checkout: &Checkout<'_>,
        target: &LaunchTarget<'_>,
    ) -> Option<String> {
        let LaunchTarget::PrReview { pr, .. } = target else {
            return None;
        };
        if !matches!(task.verdict(), Some(Verdict::Reviewed { head, decision: nucleus_core::Review::Changes, .. }) if *head == pr.head)
        {
            return None;
        }
        self.check_forge_ready().ok()?;
        let target = task_branches(task, checkout).ok()?.target(&pr.url).ok()?;
        // The reviewer can fetch the body directly if it cannot travel in the assignment.
        capture_forge(self, self.forge.open_description(&target, &pr.head).await)
            .ok()?
            .filter(|body| body.len() <= 4_096)
            .map(|body| crate::presentation::excerpt(&body, usize::MAX))
    }

    async fn send(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        host: &impl TaskHost,
    ) -> Result<SendAttempt, ServiceError> {
        let _step = Step::enter("sending to T3");
        let _operation = self.volume.background.start("sending to T3");
        let task = &row.task;
        let run = task.run().ok_or(ServiceError::Input)?;
        let _fence = self.effect(row).await?;
        let authorization = host.authorize_send(run).await.inspect_err(|error| {
            service_log!(
                "{}: before sending T3 {}: {error}",
                run.launch().instance,
                launch_diagnostic(run)
            );
        })?;
        if task
            .run()
            .is_some_and(|run| run.last_send_at_ms().is_none())
            && self.dependencies_blocked(row).await?
        {
            return Ok(SendAttempt::Prerequisite);
        }
        let target = DispatchTarget::Run {
            frozen: authorization.binding(),
            checkout,
            launch: true,
        };
        let Some(permit) = self.dispatch_gate(task, target).await? else {
            return Ok(SendAttempt::Deferred);
        };
        if !task.run().is_some_and(nucleus_core::Run::revoked)
            && self.gate_allowance(row).await?.is_some()
        {
            return Ok(SendAttempt::Allowance);
        }
        if let Some(unarchive) = authorization.unarchive() {
            host.write_control(unarchive).await?;
            self.recheck_effect(row, WaitReason::HostUnknown).await;
            return Ok(SendAttempt::Deferred);
        }
        let archive = permit.superseded;
        self.storage.database().verify()?;
        let (mut sent, dispatch) = {
            let mut state = self.state.lock().await;
            // Stop and the possible send commit under the same lock. Revoked
            // runs can still replay the exact request to settle old delivery.
            if !run.revoked() && state.dispatch_mode() == DispatchMode::Stopped {
                return Ok(SendAttempt::Stopped);
            }
            if run.last_send_at_ms().is_none()
                && state.store.dependency_blocked(&task.identity().id)?
            {
                return Ok(SendAttempt::Prerequisite);
            }
            if !run.revoked() && state.prepared_pause(run)?.is_some() {
                return Ok(SendAttempt::Deferred);
            }
            // This commit takes the slot, and another pass may have taken it.
            if !run.revoked()
                && run.last_send_at_ms().is_none()
                && let Some((wait, _)) = self.launch_wait_in(&state, task, false)?
            {
                return Ok(SendAttempt::Wait(wait));
            }
            let mut task = task.clone();
            let dispatch = authorization.record(&mut task)?;
            let version = self.commit(&mut state, row, &task, &event("host_send"), None)?;
            (
                TaskRow {
                    task,
                    version,
                    number: row.number,
                },
                dispatch,
            )
        };
        let mut journal = self.delivery_snooze_journal(Some(&task.identity().id));
        let result = host.send(dispatch, |update| journal.record(update)).await;
        journal.settle().await;
        let result = match result? {
            SendOutcome::NotSent(error) => {
                let mut audit = event("host_send_not_sent");
                audit.detail = serde_json::json!({"command":run.launch().instance}).to_string();
                self.save(&sent, row.task.clone(), &audit).await?;
                return Err(error.into());
            }
            outcome => outcome,
        };
        if archive && result == SendOutcome::Rejected {
            let mut updated = sent.task.clone();
            let instance = &sent
                .task
                .run()
                .ok_or(ServiceError::Input)?
                .launch()
                .instance;
            updated.record_rejected_stop(instance)?;
            sent = self
                .save(&sent, updated, &event("review_rejected_awaiting_archive"))
                .await?;
        }
        Ok(SendAttempt::Sent(Box::new((sent, result, archive))))
    }

    /// The planner checkout a notice must still be addressed to, from held
    /// state alone. `None` for the task's origin, which is an exact thread
    /// address, even in a scratch folder.
    async fn planner_notice_root(
        &self,
        identity: &nucleus_core::Identity,
        route: &ProjectRoute,
        authorization: &NoticeAuthorization,
    ) -> Result<Option<PathBuf>, ServiceError> {
        let target = authorization.target();
        self.host.check_notice_target(authorization)?;
        if identity.origin_thread.as_deref() == Some(&target.thread) {
            return Ok(None);
        }
        let root = {
            let state = self.state.lock().await;
            state
                .live_planner_route(&target.thread)
                .filter(|(id, repo)| {
                    *id == route.project_id
                        && repo.host_project.as_deref() == Some(target.project_id.as_str())
                        && state
                            .enrolled_planners
                            .get(&target.thread)
                            .is_some_and(|proof| authorization.matches_planner(&proof.identity))
                        && self
                            .host
                            .cached_project(&target.project_id)
                            .is_ok_and(|project| Path::new(&project.root) == repo.path)
                })
                .map(|(_, repo)| repo.path.clone())
        };
        Ok(Some(root.ok_or(HostError::binding())?))
    }

    async fn check_planner_notice_route(
        &self,
        identity: &nucleus_core::Identity,
        route: &ProjectRoute,
        authorization: &NoticeAuthorization,
    ) -> Result<(), ServiceError> {
        let Some(root) = self
            .planner_notice_root(identity, route, authorization)
            .await?
        else {
            return Ok(());
        };
        let target = authorization.target();
        if target.project_id != route.host_project {
            self.host
                .check_project(
                    &target.project_id,
                    root.to_str().ok_or(ServiceError::Project)?,
                )
                .await?;
        }
        if let Some(path) = &target.worktree_path
            && !self
                .verify_linked_checkout(&identity.id, root, PathBuf::from(path))
                .await?
        {
            return Err(HostError::binding().into());
        }
        Ok(())
    }

    fn check_dispatch_target_binding(
        &self,
        task: &Task,
        route: &ProjectRoute,
        target: &DispatchTarget<'_>,
    ) -> Result<(), ServiceError> {
        let identity = task.identity();
        let (frozen, expected) = match target {
            DispatchTarget::Run {
                frozen,
                checkout,
                launch,
            } => {
                let expected = if !*launch
                    && task.phase() == Phase::Cancelled
                    && let Some(run) = task.run().filter(|run| run.revoked())
                {
                    nucleus_hosts::launch_binding(run)?
                } else {
                    self.checkout_binding(identity, route, checkout)?
                };
                (*frozen, expected)
            }
            DispatchTarget::Presentation { frozen, checkout } => {
                (*frozen, self.checkout_binding(identity, route, checkout)?)
            }
            DispatchTarget::Planner(_) => return Ok(()),
        };
        if *frozen != expected {
            return Err(HostError::binding().into());
        }
        Ok(())
    }

    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path is not general over the checkout lifetime"
    )]
    pub(super) async fn dispatch_gate(
        &self,
        task: &Task,
        target: DispatchTarget<'_>,
    ) -> Result<Option<DispatchPermit<'_>>, ServiceError> {
        let identity = task.identity();
        let route = self.ensure_project_route(identity).await?;
        self.check_dispatch_target_binding(task, &route, &target)?;
        if route.slots.is_none()
            && match &target {
                DispatchTarget::Planner(_) => true,
                DispatchTarget::Run { launch, .. } => task
                    .run()
                    .is_none_or(|run| *launch && run.last_send_at_ms().is_none()),
                DispatchTarget::Presentation { .. } => false,
            }
        {
            return Ok(None);
        }
        if !matches!(target, DispatchTarget::Presentation { .. }) {
            self.check_project_route(identity, &route).await?;
        }
        let result = match &target {
            DispatchTarget::Presentation { checkout, .. } => {
                // Exact native destination and project came from the synchronized
                // shell. Keep the usual local identity and ownership fence.
                self.verify_route(identity, &route).await?;
                let present = self.observe_checkout(checkout).await? != Workspace::Absent;
                (present || task.phase().is_terminal()).then_some(false)
            }
            DispatchTarget::Run {
                checkout, launch, ..
            } => {
                if *launch {
                    let run = task.run().ok_or(ServiceError::Input)?;
                    if let Some(head) = run.launch().review_head.as_ref() {
                        let forge = Observed::Known(self.read_forge(task, checkout).await?.0);
                        let workspace = self.observe_checkout(checkout).await?;
                        if workspace == Workspace::Absent {
                            return Ok(None);
                        }
                        let fresh = Observation {
                            forge,
                            workspace: Observed::Known(workspace),
                            host: Observed::Unknown,
                        };
                        replay_policy(Some(head), &fresh)
                            .filter(|&superseded| !superseded || run.revoked())
                    } else {
                        if identity.entry == nucleus_core::Entry::ReviewEntry
                            && !matches!(self.read_forge(task, checkout).await?.0,
                                Forge::Open { pr, .. } if task.pull_request() == Some(&pr))
                        {
                            return Ok(None);
                        }
                        (self.observe_checkout(checkout).await? != Workspace::Absent)
                            .then_some(false)
                    }
                } else if task.phase() == Phase::Cancelled {
                    // The stop targets the exact native run, even if the worktree is gone.
                    Some(false)
                } else if self.state.lock().await.store.is_batch(&identity.id)? {
                    self.checkout_job(
                        checkout,
                        "checking the batch parent directory",
                        Limit::Check,
                        |checkout| checkout.batch_parent_exists(),
                    )
                    .await?
                    .then_some(false)
                } else {
                    (self.observe_checkout(checkout).await? != Workspace::Absent).then_some(false)
                }
            }
            DispatchTarget::Planner(authorization) => {
                self.check_planner_notice_route(identity, &route, authorization)
                    .await?;
                Some(false)
            }
        };
        // Those checks held no project lock. Take it now, and discard them if
        // the project or the planner route changed meanwhile.
        let projects = self.project_writes.read().await;
        if self.project_for(identity).await? != route {
            return Ok(None);
        }
        if let DispatchTarget::Planner(authorization) = &target {
            self.planner_notice_root(identity, &route, authorization)
                .await?;
        }
        self.require_unchanged(task).await?;
        Ok(result.map(|superseded| DispatchPermit {
            _projects: projects,
            superseded,
        }))
    }

    // A report is accepted while an effect waits on the work volume. Such an
    // effect may not send for the row it saw before that wait.
    pub(super) async fn require_unchanged(&self, task: &Task) -> Result<(), ServiceError> {
        let state = self.state.lock().await;
        let current = state.store.row(&task.identity().id)?;
        if current.is_some_and(|row| row.task != *task) {
            return Err(StoreError::StaleTask.into());
        }
        Ok(())
    }

    pub(super) fn checkout_binding(
        &self,
        identity: &nucleus_core::Identity,
        route: &ProjectRoute,
        checkout: &Checkout<'_>,
    ) -> Result<Binding, ServiceError> {
        let expected = nucleus_work::checkout_path(
            self.storage.work().path(),
            &identity.repository,
            &identity.id,
        );
        if checkout.path() != expected {
            return Err(HostError::binding().into());
        }
        route.binding(checkout)
    }

    pub(super) async fn stop_stalled_run(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        observation: Observation,
        host: &impl TaskHost,
    ) -> Result<Action, ServiceError> {
        self.stop_run_with_cause(
            row,
            checkout,
            observation,
            host,
            StopCause::PreparingStalled,
        )
        .await
    }

    async fn stop_run(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        observation: Observation,
        host: &impl TaskHost,
    ) -> Result<Action, ServiceError> {
        let task = &row.task;
        Box::pin(self.keep_unprepared_child(task)).await?;
        if task.phase().is_terminal()
            && let Some(run) = task.run().filter(|run| run.revoked())
            && self.batch_execution(&task.identity().id).await?.is_some()
        {
            let _fence = self.effect(row).await?;
            if self.host.terminal_shard_run_gone(run, now_ms()).await? {
                return self
                    .apply_stopped_run(row, checkout, observation, current(task, RunState::Gone)?)
                    .await;
            }
        }
        self.stop_run_with_cause(row, checkout, observation, host, StopCause::Ordinary)
            .await
    }

    async fn stop_run_with_cause(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        mut observation: Observation,
        host: &impl TaskHost,
        cause: StopCause,
    ) -> Result<Action, ServiceError> {
        let stopped = if row.task.run().is_some_and(|run| !run.revoked()) {
            let mut task = row.task.clone();
            let audit = match cause {
                StopCause::Ordinary => {
                    task.revoke_run();
                    "run_stopped"
                }
                StopCause::PreparingStalled => {
                    task.revoke_stalled_run();
                    "run_preparing_stalled"
                }
            };
            Some(self.save(row, task, &event(audit)).await?)
        } else {
            None
        };
        let row = stopped.as_ref().unwrap_or(row);
        let task = &row.task;
        let run = task.run().ok_or(ServiceError::Input)?;
        let head = run.launch().review_head.as_ref();
        let mode = match task.phase() {
            Phase::Cancelled => StopMode::Cancel,
            _ => StopMode::Reconcile {
                archive: superseded(head, &observation.forge),
            },
        };
        let stopping = Action::Wait(WaitReason::Stopping);
        let binding = self.project_for(task.identity()).await?.binding(checkout)?;
        let binding = Box::pin(self.accept_unprepared_child(task, binding)).await?;
        if matches!(observation.forge, Observed::Known(Forge::Merged { .. }))
            && observation.workspace == Observed::Known(Workspace::Absent)
            && !run.rejected_awaiting_archive()
            && let Ok(absent) = self.host.prepare_absent_run(&binding, task).await
            && self.retained_checkout_entry(checkout).await? == CheckoutEntry::Absent
            && absent.with_quiet_shell(|| ()).is_ok()
        {
            // With the checkout and its T3 participants gone, settle the role
            // through the ordinary stop transition so the merge can be considered.
            return self
                .apply_stopped_run(row, checkout, observation, current(task, RunState::Gone)?)
                .await;
        }
        let progress = host.stop(run, &binding, now_ms(), mode).await?;
        match progress {
            StopProgress::Waiting => Ok(stopping),
            StopProgress::Write(dispatch) => self.write_stop(row, checkout, host, dispatch).await,
            StopProgress::PreparingStalled(dispatch) => {
                self.write_stalled_stop(row, checkout, host, dispatch).await
            }
            StopProgress::Settled(host) => {
                if mode != StopMode::Cancel
                    && head.is_some()
                    && run.last_send_at_ms().is_some()
                    && !run.rejected_awaiting_archive()
                    && observation.forge == Observed::Unknown
                {
                    return Ok(stopping);
                }
                self.apply_stopped_run(row, checkout, observation, host)
                    .await
            }
            StopProgress::ReplayDue if mode == StopMode::Cancel => Ok(stopping),
            StopProgress::ReplayDue => {
                if head.is_some() {
                    observation.forge = Observed::Known(self.read_forge(task, checkout).await?.0);
                    observation.workspace = seen_workspace(self.observe_checkout(checkout).await)?;
                }
                if replay_policy(head, &observation).is_none() {
                    return Ok(stopping);
                }
                if let Some(wait) = self.launch_wait(task, true).await? {
                    return Ok(Action::Wait(wait));
                }
                let SendAttempt::Sent(sent) = self.send(row, checkout, host).await? else {
                    return Ok(stopping);
                };
                let (sent, outcome, archive) = *sent;
                let run = sent.task.run().ok_or(ServiceError::Input)?;
                let observed = if outcome == SendOutcome::Rejected && !archive {
                    StopProgress::Settled(current(&sent.task, RunState::Rejected)?)
                } else {
                    host.stop(run, &binding, now_ms(), StopMode::Reconcile { archive })
                        .await?
                };
                match observed {
                    StopProgress::Write(dispatch) => {
                        self.write_stop(&sent, checkout, host, dispatch).await
                    }
                    StopProgress::PreparingStalled(dispatch) => {
                        self.write_stalled_stop(&sent, checkout, host, dispatch)
                            .await
                    }
                    StopProgress::Settled(host) => {
                        self.apply_stopped_run(&sent, checkout, observation, host)
                            .await
                    }
                    _ => Ok(stopping),
                }
            }
        }
    }

    async fn apply_stopped_run(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        mut observation: Observation,
        host: Host,
    ) -> Result<Action, ServiceError> {
        let task = &row.task;
        if !task.phase().is_terminal()
            && let Host::Current { instance, state } = &host
            && task
                .run()
                .is_some_and(|run| *instance == run.launch().instance)
            && state.quiescent()
            && let Some(shard) = self.batch_execution(&task.identity().id).await?
            && shard.phase.wave_worker()
        {
            let state = *state;
            observation.host = Observed::Known(host);
            return Box::pin(self.settle_batch_wave(row, &shard, checkout, observation, state))
                .await;
        }
        observation.host = Observed::Known(host);
        let action = decide(task, &observation);
        self.apply(row, &observation, action).await
    }

    async fn write_stalled_stop(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        host: &impl TaskHost,
        dispatch: ControlDispatch,
    ) -> Result<Action, ServiceError> {
        self.write_stop(row, checkout, host, dispatch).await?;
        let id = &row.task.identity().id;
        let mut state = self.state.lock().await;
        if self.lookup(&state, id)?.version == row.version
            && state.observe_wait(&row.task, Some(WaitReason::PreparingStalled))?
        {
            self.title_wake.notify_one();
            self.publish(id, row.version);
            self.publish_batch_progress(&mut state, id)?;
        }
        Ok(Action::Wait(WaitReason::PreparingStalled))
    }

    async fn write_stop(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        host: &impl TaskHost,
        dispatch: ControlDispatch,
    ) -> Result<Action, ServiceError> {
        let _fence = self.effect(row).await?;
        let target = DispatchTarget::Run {
            frozen: dispatch.binding(),
            checkout,
            launch: false,
        };
        if let Some(_permit) = self.dispatch_gate(&row.task, target).await? {
            host.write_control(dispatch).await?;
        }
        Ok(Action::Wait(WaitReason::Stopping))
    }

    async fn merge(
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
                return self.apply(row, &observation, next).await;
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
            return Ok(Action::Wait(WaitReason::ForgeUnknown));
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

    async fn rerun_pre_start_checks(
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
        } = cancelled;
        let task = &row.task;
        let id = &task.identity().id;
        let url = &task.pull_request().ok_or(ServiceError::Input)?.url;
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
            .send_check_reruns(target, id, url, head, &checks, &workflow_runs)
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
                    Ok((
                        fresh @ Forge::Open {
                            checks: CheckState::PreStartCancelled(_),
                            ..
                        },
                        _,
                    )) => {
                        observation.forge = Observed::Known(fresh);
                        self.fall_back_from_pre_start_cancellation(row, observation, checks)
                            .await
                    }
                    Ok((fresh, _)) => {
                        observation.forge = Observed::Known(fresh);
                        let next = decide(task, &observation);
                        match next {
                            Action::Merge { .. } => Ok(Action::Wait(WaitReason::ChecksPending)),
                            _ => self.apply(row, &observation, next).await,
                        }
                    }
                    Err(_) => Ok(Action::Wait(WaitReason::ForgeUnknown)),
                }
            }
        }
    }

    async fn send_check_reruns(
        &self,
        target: &PullTarget,
        id: &str,
        url: &str,
        head: &Head,
        checks: &[String],
        workflow_runs: &[WorkflowRunRef],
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
        let mut any_queued = false;
        let mut any_unknown = false;
        let mut deferred_until: Option<SystemTime> = None;
        let mut withheld = false;
        for run_id in run_ids {
            let mut claim_result: Result<Option<CheckRerunClaim>, ServiceError> = Ok(None);
            let slot = &mut claim_result;
            let already_claimed = claimed.is_some();
            let write = self
                .forge
                .rerun_failed_jobs(target, run_id, || async {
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
                })
                .await;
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
                RerunWrite::Queued => any_queued = true,
                RerunWrite::Unknown => any_unknown = true,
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
        if let Some(until) = deferred_until {
            if !any_queued
                && !any_unknown
                && let Some(record) = claimed.as_ref()
            {
                let mut state = self.state.lock().await;
                state
                    .store
                    .defer_check_rerun(id, record, self.merge_now())?;
            }
            let error = ForgeError::Deferred { until };
            record_forge_failure(self, &error);
            return Err(error.into());
        }
        if withheld && !any_queued && !any_unknown {
            return Ok(ControlFlow::Break(Action::Wait(WaitReason::DispatchPaused)));
        }
        if any_queued || any_unknown {
            return Ok(ControlFlow::Break(Action::Wait(WaitReason::ChecksPending)));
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
    async fn merge_handoff(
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

    async fn retirement_roots(
        &self,
        task: &Task,
        checkout: &Checkout<'_>,
    ) -> Result<Vec<PathBuf>, ServiceError> {
        let (task, checkout_path) = (task.clone(), checkout.path().to_owned());
        self.scratch_job(checkout.task(), "finding run scratch", move |root, _| {
            let earlier = task
                .earlier_run_scratch()
                .filter_map(|(instance, recorded)| {
                    retained_scratch_path(root.path(), &task.identity().id, &instance, recorded)
                });
            let mut roots: Vec<_> = std::iter::once(checkout_path)
                .chain(find_run_scratch(root.path(), &task))
                .chain(earlier)
                .collect();
            let multiple = roots[1..]
                .iter()
                .map(|directory| external_test_temp(directory))
                .collect::<Result<Vec<_>, _>>()?;
            roots.extend(multiple.into_iter().flatten());
            root.verify().map_err(WorkError::from)?;
            Ok(roots)
        })
        .await
    }

    // Claim the sweep once, while Dispatch and the held shell permit signalling.
    async fn sweep_terminal_processes(
        &self,
        host: &impl TaskHost,
        task: &Task,
        binding: &Binding,
        checkout: &Checkout<'_>,
    ) -> Result<(), ServiceError> {
        const SWEEP: &str = "checkout_process_sweep";
        let id = &task.identity().id;
        #[cfg(test)]
        self.volume.gates.pause(id, "before process sweep").await;
        let sweep = async {
            if self.dispatch_mode().await != DispatchMode::Running {
                return Ok(());
            }
            let stopped = self.role_stops(id).await?;
            let legacy_parent = self
                .legacy_batch_parent_binding(task, &binding.project_id)
                .await?;
            let Ok(quiet) = self
                .host
                .prepare_quiet_checkout_with_legacy(binding, legacy_parent.as_ref(), task, &stopped)
                .await
            else {
                return Ok(());
            };
            let detail = task
                .settled_scratch()
                .map_or_else(String::new, |(instance, _)| instance);
            {
                let state = self.state.lock().await;
                if state.dispatch_mode() != DispatchMode::Running
                    || state.store.task_effect_recorded(id, SWEEP, &detail)?
                {
                    return Ok(());
                }
            }
            // A busy permit means the lookup never started. Keep the sweep
            // available for the scheduler retry before the checkout moves.
            let roots = match self.retirement_roots(task, checkout).await {
                Err(ServiceError::Workspace(error)) if crate::volume::busy(&error) => {
                    return Err(error.into());
                }
                roots => roots,
            };
            let mut state = self.state.lock().await;
            if state.dispatch_mode() != DispatchMode::Running
                || quiet.with_quiet_shell(|| ()).is_err()
            {
                return Ok(());
            }
            let mut claim = event(SWEEP);
            claim.detail = detail;
            if state.store.claim_task_effect(id, &claim, false)?.is_none() {
                return Ok(());
            }
            drop(state);
            self.stop_checkout_processes(host, task, &roots?, &quiet)
                .await
        };
        let error = match tokio::time::timeout(Duration::from_secs(20), sweep).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(ServiceError::Workspace(error))) if crate::volume::busy(&error) => {
                return Err(error.into());
            }
            Ok(Err(error)) => error.to_string(),
            Err(_) => "Process cleanup timed out.".into(),
        };
        self.record_process_result(id, "checkout_process_sweep_failed", &error)
            .await;
        Ok(())
    }

    async fn stop_checkout_processes(
        &self,
        host: &impl TaskHost,
        task: &Task,
        roots: &[PathBuf],
        quiet: &QuietCheckout,
    ) -> Result<(), ServiceError> {
        let scratch = self.storage.scratch().path();
        let id = &task.identity().id;
        let mut targets = Vec::new();
        let mut retained = Vec::new();
        for root in roots {
            match host.terminal_orphans(root, scratch).await {
                Ok(scan) => {
                    targets.extend(scan.targets);
                    retained.extend(scan.retained);
                }
                Err(error) => {
                    self.record_process_result(
                        id,
                        "checkout_process_sweep_failed",
                        &error.to_string(),
                    )
                    .await;
                }
            }
        }
        if !retained.is_empty() {
            self.record_process_result(
                id,
                "checkout_process_retained",
                &serde_json::json!({"processes":retained}).to_string(),
            )
            .await;
        }
        match host.terminal_helpers(roots, scratch).await {
            Ok(helpers) => targets.extend(helpers),
            Err(error) => {
                self.record_process_result(id, "checkout_process_sweep_failed", &error.to_string())
                    .await;
            }
        }
        for force in [false, true] {
            if targets.is_empty() {
                break;
            }
            if force {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            let signal = if force { "SIGKILL" } else { "SIGTERM" };
            let mut intent = event("checkout_process_stop");
            intent.detail = serde_json::json!({"signal":signal,"processes":targets}).to_string();
            {
                let mut state = self.state.lock().await;
                if state.dispatch_mode() != DispatchMode::Running {
                    break;
                }
                quiet.with_quiet_shell(|| ())?;
                state.store.claim_task_effect(id, &intent, false)?;
            }
            targets = nucleus_hosts::verify_orphans(&targets, roots, scratch, force).await?;
            if targets.is_empty() {
                break;
            }
            // Skip a contended signal rather than age the process identity evidence.
            let mut state = self.state.try_lock().map_err(|_| HostError::Uncertain)?;
            if state.dispatch_mode() != DispatchMode::Running {
                break;
            }
            let results = quiet.with_quiet_shell(|| {
                let mut results = Vec::new();
                targets.retain(|process| {
                    let result = process.signal(force);
                    let outcome = match &result {
                        Ok(true) => "sent".to_owned(),
                        Ok(false) => "exited".to_owned(),
                        Err(error) => error.to_string(),
                    };
                    results.push(serde_json::json!({"process":process,"outcome":outcome}));
                    matches!(result, Ok(true))
                });
                results
            })?;
            let mut outcome = event("checkout_process_result");
            outcome.detail = serde_json::json!({"signal":signal,"results":results}).to_string();
            state.store.claim_task_effect(id, &outcome, false)?;
        }
        Ok(())
    }

    async fn record_process_result(&self, task: &str, kind: &str, detail: &str) {
        let mut audit = event(kind);
        audit.detail = detail.into();
        if let Err(error) = self
            .state
            .lock()
            .await
            .store
            .claim_task_effect(task, &audit, false)
        {
            service_log!("{task}: recording terminal process cleanup: {error}");
        }
    }

    async fn role_stops(&self, id: &str) -> Result<Vec<RoleStop>, ServiceError> {
        let stops = self.state.lock().await.store.role_leftover_stops(id)?;
        Ok(stops
            .into_iter()
            .map(|(thread, run)| RoleStop { thread, run })
            .collect())
    }

    /// After a merge, stop each ended role thread that still carries background work or an
    /// open request, once per thread and run. Returns the stops recorded before this pass.
    async fn stop_role_leftovers(
        &self,
        task: &Task,
        binding: &Binding,
        checkout: &Checkout<'_>,
        merged: bool,
    ) -> Result<Vec<RoleStop>, ServiceError> {
        let id = &task.identity().id;
        let stopped = self.role_stops(id).await?;
        if !merged || self.dispatch_mode().await != DispatchMode::Running {
            return Ok(stopped);
        }
        for left in self.host.role_leftovers(binding, task, &stopped) {
            let target = DispatchTarget::Run {
                frozen: left.dispatch.binding(),
                checkout,
                launch: false,
            };
            let Some(_permit) = self.dispatch_gate(task, target).await? else {
                break;
            };
            // The gate may have waited. A thread that changed since it was read, for example
            // by starting a new turn, is read again on the next pass and never stopped here.
            if !self.host.stop_is_current(&left.dispatch) {
                continue;
            }
            self.send_leftover_stop(id, left).await?;
        }
        Ok(stopped)
    }

    // Record the intent, then send the fenced stop once.
    async fn send_leftover_stop(&self, id: &str, left: RoleLeftover) -> Result<(), ServiceError> {
        let mut intent = event("role_leftover_stop");
        intent.detail =
            serde_json::json!({"thread":left.stop.thread, "run":left.stop.run}).to_string();
        let claimed = self.state.lock().await.store.claim_task_effect_after(
            id,
            &intent,
            false,
            Some("role_leftover_stop_refused"),
        )?;
        if claimed.is_none() {
            return Ok(());
        }
        // The intent is recorded first, so an unknown outcome is never retried. A write
        // refused before it reached T3, such as one whose fence no longer holds, withdraws
        // the intent so the next pass can plan a fresh stop for the same run.
        let outcome = match self.host.write_stop(left.dispatch).await {
            Ok(SendOutcome::NotSent(error)) => {
                let mut refused = event("role_leftover_stop_refused");
                refused.detail = intent.detail.clone();
                self.state
                    .lock()
                    .await
                    .store
                    .record_task_effect(id, &refused)?;
                service_log!("{id}: leftover stop not sent: {error}");
                return Ok(());
            }
            Ok(_) => "sent".to_owned(),
            Err(error) => error.to_string(),
        };
        let detail = serde_json::json!({"thread":left.stop.thread, "outcome":outcome});
        self.record_process_result(id, "role_leftover_stop_result", &detail.to_string())
            .await;
        Ok(())
    }

    fn closeout_wait(
        &self,
        error: ServiceError,
        task: &Task,
        binding: &Binding,
        stopped: &[RoleStop],
    ) -> ServiceError {
        if matches!(error, ServiceError::Host(HostError::RowChildBusy))
            && let Some(thread) = self.host.surviving_background(binding, task, stopped)
        {
            return ServiceError::CloseoutLeftover(thread);
        }
        closeout_quiet_wait(error)
    }

    #[cfg(test)]
    async fn retire_guarded_if_idle(
        &self,
        task: &Task,
        binding: &Binding,
        checkout: &Checkout<'_>,
        mode: RetireMode,
    ) -> Result<Retirement, ServiceError> {
        let route = self.project_for(task.identity()).await?;
        self.retire_with_evidence(task, &route, binding, checkout, mode)
            .await
            .map(|(outcome, _)| outcome)
    }

    // Callers keep the task fence through retirement and closeout. Shared locks
    // cover only the checks and the in-memory claim of one volume step.
    async fn retire_with_evidence(
        &self,
        task: &Task,
        route: &ProjectRoute,
        binding: &Binding,
        checkout: &Checkout<'_>,
        mode: RetireMode,
    ) -> Result<(Retirement, Option<RetirementEvidence>), ServiceError> {
        let identity = task.identity().clone();
        {
            let state = self.state.lock().await;
            if !route.allows_retirement(&state, &identity) {
                return Ok((Retirement::Deferred, None));
            }
        }
        let stopped = self.role_stops(&task.identity().id).await?;
        let legacy_parent = self
            .legacy_batch_parent_binding(task, &binding.project_id)
            .await?;
        let evidence = RetirementEvidence {
            route: route.clone(),
            quiet: self
                .host
                .prepare_quiet_checkout_with_legacy(binding, legacy_parent.as_ref(), task, &stopped)
                .await?,
        };
        let state = self.state.clone();
        #[cfg(test)]
        let checkpoint_path = self.git.0.clone();
        let (outcome, evidence, host_error) = self
            .checkout_job(
                checkout,
                "removing the task checkout",
                Limit::Retire,
                move |checkout| {
                    let mut host_error = None;
                    let admit = |step| {
                        #[cfg(test)]
                        crate::project::git_gate::retirement_checkpoint(
                            &checkpoint_path,
                            "before-claim",
                        );
                        let permit = {
                            let Ok(state) = state.try_lock() else {
                                return Ok(None);
                            };
                            if !evidence.route.allows_retirement(&state, &identity) {
                                return Ok(None);
                            }
                            match evidence
                                .quiet
                                .with_quiet_shell(|| RetirementStep::claim(step))
                            {
                                Ok(result) => result?,
                                Err(error) => {
                                    host_error = Some(error);
                                    return Ok(None);
                                }
                            }
                        };
                        #[cfg(test)]
                        crate::project::git_gate::retirement_checkpoint(
                            &checkpoint_path,
                            "after-claim",
                        );
                        Ok(Some(permit))
                    };
                    let outcome = match mode {
                        RetireMode::Checkout(initial, head) => {
                            checkout.finish_retirement_guarded(initial, head.as_ref(), admit)?
                        }
                        RetireMode::Closing(head) => {
                            checkout.finish_closeout_retirement_guarded(head.as_ref(), admit)?
                        }
                        RetireMode::Detached => checkout.retire_detached_guarded(admit)?,
                    };
                    #[cfg(test)]
                    if matches!(outcome, Retirement::Locked(_)) {
                        crate::project::git_gate::retirement_checkpoint(
                            &checkpoint_path,
                            "locked-checkout",
                        );
                    }
                    Ok((outcome, evidence, host_error))
                },
            )
            .await?;
        if outcome == Retirement::Removed {
            self.trash_wake.notify_one();
        }
        if let Some(error) = host_error {
            return Err(error.into());
        }
        Ok((outcome, Some(evidence)))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "keep the task fence alive from retirement through the closeout commit"
    )]
    async fn close(
        &self,
        host: &impl TaskHost,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        route: &ProjectRoute,
        target: &PullTarget,
        workspace: CloseWorkspace,
    ) -> Result<Action, ServiceError> {
        let task = &row.task;
        let forge = capture_forge(self, self.forge.observe(target).await)?;
        self.verify_external_merge(task, target, &forge).await?;
        let merged = matches!(forge, Forge::Merged { .. });
        let mut observed = Observation {
            host: Observed::Unknown,
            forge: Observed::Known(forge),
            workspace: seen_workspace(self.observe_checkout_for_retirement(checkout).await)?,
        };
        let mut action = decide(task, &observed);
        if let Some(block) = self
            .merge_handoff(task, &observed.forge, None, &action)
            .await?
        {
            return self
                .merge(row, target, observed, ControlFlow::Break(block))
                .await;
        }
        let retirement = match &action {
            Action::Close {
                workspace: CloseWorkspace::RemoveClean { head },
                ..
            } => Some(Some(head)),
            Action::Close {
                workspace: CloseWorkspace::AlreadyAbsent,
                ..
            } if self.has_retirement_cleanup(checkout).await? => Some(None),
            _ => None,
        };
        let _fence =
            if retirement.is_some() || observed.workspace == Observed::Known(Workspace::Dirty) {
                Some(self.effect(row).await?)
            } else {
                None
            };
        let binding = route.binding(checkout)?;
        let (retirement, locked) = if let Some(head) = retirement {
            let current = self.project_for(task.identity()).await?;
            if self.checkout_binding(task.identity(), &current, checkout)? != binding {
                return Err(HostError::binding().into());
            }
            let stopped = self
                .stop_role_leftovers(task, &binding, checkout, merged)
                .await?;
            if head.is_some() {
                self.sweep_terminal_processes(host, task, &binding, checkout)
                    .await?;
            }
            let (outcome, evidence) = self
                .retire_with_evidence(
                    task,
                    &current,
                    &binding,
                    checkout,
                    RetireMode::Closing(head.cloned()),
                )
                .await
                .map_err(|error| self.closeout_wait(error, task, &binding, &stopped))?;
            let Some(evidence) = evidence.filter(|_| outcome != Retirement::Deferred) else {
                return Ok(Action::Wait(WaitReason::Stopping));
            };
            let locked = if let Retirement::Locked(object) = outcome {
                Some(object)
            } else {
                observed.workspace =
                    seen_workspace(self.observe_checkout_for_retirement(checkout).await)?;
                if outcome == Retirement::Retained
                    && observed.workspace == Observed::Known(Workspace::Absent)
                {
                    return Ok(Action::Wait(WaitReason::WorkspaceUnknown));
                }
                None
            };
            (Some((evidence, stopped)), locked)
        } else {
            (None, None)
        };
        let mut updated = task.clone();
        if locked.is_some() {
            action = updated
                .finish_close_with_locked_checkout(&observed)
                .ok_or(WorkError::Locked)?;
        } else if !updated.finish_close(&observed) {
            return Ok(decide(task, &observed));
        }
        let mut audit = event(match (&observed.workspace, workspace) {
            (Observed::Known(Workspace::Absent), CloseWorkspace::RemoveClean { .. }) => {
                "closed_checkout_removed"
            }
            (Observed::Known(Workspace::Absent), _) => "closed_checkout_absent",
            _ => "closed_checkout_retained",
        });
        crate::presentation::note_merge(&mut audit, &observed.forge);
        self.note_close_fallbacks(task, &mut audit).await?;
        let cleanup = if let Some(object) = locked {
            Some((object, LOCKED_CHECKOUT))
        } else if observed.workspace == Observed::Known(Workspace::Dirty) {
            let Observed::Known(forge @ Forge::Merged { pr, .. }) = &observed.forge else {
                return Ok(Action::Wait(WaitReason::ForgeUnknown));
            };
            if task.pull_request() != Some(pr) {
                return Ok(Action::Wait(WaitReason::ForgeUnknown));
            }
            self.checkout_binding(task.identity(), route, checkout)?;
            let object = match self
                .dirty_closeout_object(checkout, target, forge, &pr.head)
                .await?
            {
                ControlFlow::Continue(object) => object,
                ControlFlow::Break(wait) => return Ok(Action::Wait(wait)),
            };
            action = decide(task, &observed);
            Some((object, DIRTY_CHECKOUT))
        } else {
            None
        };
        match self
            .save_with(row, updated, &audit, |state| {
                if let Some((evidence, stopped)) = &retirement {
                    evidence
                        .recheck(state, task)
                        .map_err(|error| self.closeout_wait(error, task, &binding, stopped))?;
                }
                if observed.workspace == Observed::Known(Workspace::Dirty)
                    && !route.allows_retirement(state, task.identity())
                {
                    return Err(retirement_deferred());
                }
                cleanup
                    .map(|(object, reason)| {
                        closeout_checkout_cleanup(state, checkout, object, reason)
                    })
                    .transpose()
            })
            .await
        {
            Err(ServiceError::CheckoutRetained(_)) => Ok(Action::Wait(WaitReason::Stopping)),
            result => result.map(|_| action),
        }
    }

    async fn dirty_closeout_object(
        &self,
        checkout: &Checkout<'_>,
        target: &PullTarget,
        forge: &Forge,
        head: &Head,
    ) -> Result<ControlFlow<WaitReason, CheckoutObject>, ServiceError> {
        #[cfg(test)]
        let checkpoint = self.git.0.clone();
        let expected = head.clone();
        let object = self
            .checkout_job(
                checkout,
                "identifying the dirty checkout",
                Limit::Check,
                move |checkout| {
                    let object = checkout.dirty_closeout_object(&expected)?;
                    #[cfg(test)]
                    crate::project::git_gate::retirement_checkpoint(&checkpoint, "dirty-closeout");
                    Ok(object)
                },
            )
            .await?;
        let Some(object) = object else {
            return Ok(ControlFlow::Break(WaitReason::WorkspaceUnknown));
        };
        if capture_forge(self, self.forge.observe(target).await)? != *forge {
            return Ok(ControlFlow::Break(WaitReason::ForgeUnknown));
        }
        let expected = head.clone();
        let current = self
            .checkout_job(
                checkout,
                "rechecking the dirty checkout",
                Limit::Check,
                move |checkout| checkout.dirty_closeout_object(&expected),
            )
            .await?;
        Ok(if current == Some(object) {
            ControlFlow::Continue(object)
        } else {
            ControlFlow::Break(WaitReason::WorkspaceUnknown)
        })
    }

    async fn note_close_fallbacks(
        &self,
        task: &Task,
        audit: &mut nucleus_store::EventDraft,
    ) -> Result<(), ServiceError> {
        let fallbacks = self
            .state
            .lock()
            .await
            .store
            .critical_review_fallbacks(&task.identity().id)?;
        if !fallbacks.is_empty() {
            let mut detail: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(&audit.detail).map_err(nucleus_store::StoreError::from)?;
            detail.insert(
                "criticalReviewFallbacks".into(),
                serde_json::json!(fallbacks),
            );
            audit.detail = serde_json::Value::Object(detail).to_string();
        }
        Ok(())
    }
}

fn dirty_review_wait(run: &Run, host: &Observed<Host>) -> Option<WaitReason> {
    match batch::exact_state(run, host) {
        Some(state) if state.quiescent() => None,
        Some(state) => Some(batch::wait_for_turn(state)),
        None => Some(WaitReason::HostUnknown),
    }
}

fn freeze_launch(
    task: &Task,
    observation: &Observation,
    inputs: LaunchInputs,
    selected: &SelectedLaunch,
) -> Result<(Task, CallbackCredential), ServiceError> {
    let mut seed = [0; 32];
    getrandom::fill(&mut seed).map_err(|_| ServiceError::Ticket)?;
    let mut updated = task.clone();
    let credential = updated.reserve_grouped_launch(
        observation,
        inputs,
        &seed,
        Some(selected.intent.clone()),
        selected.group.clone(),
    )?;
    Ok((updated, credential))
}

fn waiting_on_run(
    task: &Task,
    state: &Observed<Host>,
    error: Option<HostError>,
) -> Option<Result<Action, HostError>> {
    match decide(
        task,
        &Observation {
            host: state.clone(),
            forge: Observed::Unknown,
            workspace: Observed::Unknown,
        },
    ) {
        Action::Wait(WaitReason::HostUnknown) => error.map(Err),
        action @ Action::Wait(
            WaitReason::Running
            | WaitReason::Starting
            | WaitReason::IdleWithoutTerminalRun
            | WaitReason::Permission
            | WaitReason::Input
            | WaitReason::Hold,
        ) => Some(Ok(action)),
        _ => None,
    }
}

async fn read_retained(
    host: &impl TaskHost,
    task: &Task,
    binding: &Binding,
) -> Result<Observed<Host>, HostError> {
    let role = match task.phase() {
        Phase::Working => Role::Worker,
        Phase::Reviewing => Role::Reviewer,
        _ => return Ok(Observed::Unknown),
    };
    match task.threads().get(role) {
        Some(thread) => host
            .observe_retained_role(binding, thread)
            .await
            .map(Observed::Known),
        None => Ok(Observed::Unknown),
    }
}

fn current(task: &Task, state: RunState) -> Result<Host, ServiceError> {
    let run = task.run().ok_or(ServiceError::Input)?;
    Ok(Host::Current {
        instance: run.launch().instance.clone(),
        state,
    })
}

pub(super) fn capture_forge<T>(
    service: &Service,
    result: Result<T, ForgeError>,
) -> Result<T, ForgeError> {
    match &result {
        Ok(_) => {
            service.forge_retry_secs.store(0, Ordering::Relaxed);
            service.forge_until.store(0, Ordering::Relaxed);
        }
        Err(error) => record_forge_failure(service, error),
    }
    result
}

pub(super) fn record_forge_failure(service: &Service, error: &ForgeError) {
    if let ForgeError::Deferred { until } = error {
        defer(service, *until);
    } else if matches!(error, ForgeError::Http(_))
        || matches!(error, ForgeError::Status(status)
            if status.is_server_error() || *status == axum::http::StatusCode::REQUEST_TIMEOUT)
    {
        let seconds = service
            .forge_retry_secs
            .load(Ordering::Relaxed)
            .saturating_mul(2)
            .clamp(
                crate::schedule::FORGE_RETRY.as_secs(),
                MAX_FORGE_RETRY.as_secs(),
            );
        service.forge_retry_secs.store(seconds, Ordering::Relaxed);
        defer(service, SystemTime::now() + Duration::from_secs(seconds));
    }
}

fn defer(service: &Service, until: SystemTime) {
    let millis = until
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    service
        .forge_until
        .fetch_max(u64::try_from(millis).unwrap_or(u64::MAX), Ordering::Relaxed);
}

fn seen_workspace(value: Result<Workspace, WorkError>) -> Result<Observed<Workspace>, WorkError> {
    match value {
        Err(error) if crate::volume::busy(&error) => Err(error),
        value => Ok(seen(value)),
    }
}

fn seen<T, E>(value: Result<T, E>) -> Observed<T> {
    seen_from(value.ok())
}

fn seen_from<T>(value: Option<T>) -> Observed<T> {
    value.map_or(Observed::Unknown, Observed::Known)
}

fn task_branches(task: &Task, checkout: &Checkout<'_>) -> Result<Branches, ForgeError> {
    let identity = task.identity();
    if identity.entry == nucleus_core::Entry::ReviewEntry {
        Branches::for_review_entry(&identity.repository, &identity.base)
    } else {
        Branches::new(&identity.repository, &identity.base, checkout.branch())
    }
}

fn recorded_source(task: &Task) -> Option<&nucleus_core::PullRequest> {
    if task.identity().entry != nucleus_core::Entry::ReviewEntry
        && let Some(run) = task.run()
        && !run.revoked()
        && let Some(Report::Work(report)) = run.report()
    {
        return Some(&report.pull_request);
    }
    task.pull_request()
}

fn superseded(head: Option<&Head>, forge: &Observed<Forge>) -> bool {
    let Observed::Known(Forge::Open { pr, .. } | Forge::Closed(pr) | Forge::Merged { pr, .. }) =
        forge
    else {
        return false;
    };
    head.is_some_and(|head| &pr.head != head)
}

/// Check whether a revoked request can replay and whether its thread should
/// be archived after it settles.
fn replay_policy(head: Option<&Head>, observation: &Observation) -> Option<bool> {
    let Some(head) = head else { return Some(false) };
    if superseded(Some(head), &observation.forge) {
        return Some(true);
    }
    let open_at_head =
        matches!(&observation.forge, Observed::Known(Forge::Open { pr, .. }) if &pr.head == head);
    let clean_at_head =
        matches!(&observation.workspace, Observed::Known(Workspace::Clean(clean)) if clean == head);
    (open_at_head && clean_at_head).then_some(false)
}

fn closeout_quiet_wait(error: ServiceError) -> ServiceError {
    match error {
        ServiceError::Host(HostError::RowChildBusy) => ServiceError::CloseoutQuiet,
        error => error,
    }
}

fn terminal_retirement(
    result: Result<(Retirement, Option<RetirementEvidence>), ServiceError>,
) -> Result<Option<RetirementEvidence>, ServiceError> {
    let (outcome, evidence) = result.map_err(checkout_retirement_wait)?;
    match outcome {
        Retirement::Retained => Err(checkout_retained()),
        Retirement::Locked(_) => Err(WorkError::Locked.into()),
        Retirement::Deferred => Err(retirement_deferred()),
        Retirement::Removed | Retirement::Absent => Ok(evidence),
    }
}

pub(super) fn checkout_retained() -> ServiceError {
    ServiceError::CheckoutRetained(
        "The task checkout was retained. Inspect its local changes.".into(),
    )
}

pub(super) fn retirement_deferred() -> ServiceError {
    ServiceError::CheckoutRetained(
        "Waiting for running Dispatch before removing the checkout.".into(),
    )
}

pub(super) fn checkout_retirement_wait(error: ServiceError) -> ServiceError {
    let cause = match error {
        ServiceError::Host(HostError::RowChildBusy) => {
            "Waiting for T3 to show every task thread is idle."
        }
        ServiceError::Host(HostError::Uncertain) => {
            "Waiting for T3 to confirm the task threads are idle or gone."
        }
        error => return error,
    };
    ServiceError::CheckoutRetained(cause.into())
}

#[cfg(test)]
mod start_tests;

#[cfg(test)]
mod tests;
