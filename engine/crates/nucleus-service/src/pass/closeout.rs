//! Terminal closeout, checkout process sweeping, leftover role stops, and guarded retirement.

use std::{ops::ControlFlow, path::PathBuf, time::Duration};

use nucleus_core::{
    Action, CloseWorkspace, Forge, Head, Observation, Observed, Task, WaitReason, Workspace, decide,
};
use nucleus_forge::PullTarget;
use nucleus_hosts::{
    Binding, HostError, QuietCheckout, RoleLeftover, RoleStop, SendOutcome, TaskHost,
};
use nucleus_store::{CheckoutObject, DispatchMode, TaskRow};
use nucleus_work::{Checkout, Retirement, RetirementStep, WorkError};

use super::{
    DispatchTarget, capture_forge, external_test_temp, find_run_scratch, retained_scratch_path,
    seen_workspace,
};
use crate::{
    Service, ServiceError,
    checkout_cleanup::{DIRTY_CHECKOUT, LOCKED_CHECKOUT, closeout_checkout_cleanup},
    event,
    project::ProjectRoute,
    volume::Limit,
};

pub(super) enum RetireMode {
    Checkout(Workspace, Option<Head>),
    Closing(Option<Head>),
    Detached,
}

pub(crate) struct RetirementEvidence {
    route: ProjectRoute,
    quiet: QuietCheckout,
}

impl RetirementEvidence {
    pub(crate) fn recheck(&self, state: &crate::State, task: &Task) -> Result<(), ServiceError> {
        if !self.route.allows_retirement(state, task.identity()) {
            return Err(retirement_deferred());
        }
        self.quiet.with_quiet_shell(|| ())?;
        Ok(())
    }
}

impl Service {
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
    pub(super) async fn sweep_terminal_processes(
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

    pub(super) async fn role_stops(&self, id: &str) -> Result<Vec<RoleStop>, ServiceError> {
        let stops = self.state.lock().await.store.role_leftover_stops(id)?;
        Ok(stops
            .into_iter()
            .map(|(thread, run)| RoleStop { thread, run })
            .collect())
    }

    /// After a merge, stop each ended role thread that still carries background work or an
    /// open request, once per thread and run. Returns the stops recorded before this pass.
    pub(super) async fn stop_role_leftovers(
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
    pub(super) async fn send_leftover_stop(
        &self,
        id: &str,
        left: RoleLeftover,
    ) -> Result<(), ServiceError> {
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

    pub(super) fn closeout_wait(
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
    pub(super) async fn retire_guarded_if_idle(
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
    pub(super) async fn retire_with_evidence(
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
    pub(super) async fn close(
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
            if self
                .checkout_binding(task.identity(), &current, checkout)
                .await?
                != binding
            {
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
            self.checkout_binding(task.identity(), route, checkout)
                .await?;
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

fn closeout_quiet_wait(error: ServiceError) -> ServiceError {
    match error {
        ServiceError::Host(HostError::RowChildBusy) => ServiceError::CloseoutQuiet,
        error => error,
    }
}

pub(super) fn terminal_retirement(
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

pub(crate) fn checkout_retained() -> ServiceError {
    ServiceError::CheckoutRetained(
        "The task checkout was retained. Inspect its local changes.".into(),
    )
}

pub(crate) fn retirement_deferred() -> ServiceError {
    ServiceError::CheckoutRetained(
        "Waiting for running Dispatch before removing the checkout.".into(),
    )
}

pub(crate) fn checkout_retirement_wait(error: ServiceError) -> ServiceError {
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
