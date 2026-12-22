//! The `TaskHost` implementation: observing, authorizing, sending and stopping runs.

use super::{
    Arc, Binding, CallError, ControlDispatch, DeliverySnooze, Dispatch, Host, HostError, Launch,
    LaunchInputs, LaunchRequest, Method, MissingReceipt, OrphanProcess, OrphanScan, Path, PathBuf,
    ProfileCatalog, Read, ReplayAuthorization, Reply, RetainedThread, Run, RunDispatch,
    RunObservation, RunRequest, RunState, SendOutcome, SnoozeUpdate, StopMode, StopProgress,
    T3Pass, TaskHost, ThreadRead, Wire, archive_command, assignment_rejected, clock_ms, current,
    delegated_child, is_preparing_stalled, json, missing_receipt, parent_thread,
    queued_continuation, rejected, retained_row_matches, role_reply_wait, worker_continuation,
};

impl TaskHost for T3Pass<'_> {
    async fn terminal_orphans(
        &self,
        checkout: &Path,
        scratch: &Path,
    ) -> Result<OrphanScan, HostError> {
        let inventory = self.process_inventory().await?;
        inventory.terminal_orphans(checkout, scratch).await
    }

    async fn terminal_helpers(
        &self,
        roots: &[PathBuf],
        scratch: &Path,
    ) -> Result<Vec<OrphanProcess>, HostError> {
        let inventory = self.process_inventory().await?;
        inventory.terminal_helpers(roots, scratch).await
    }

    async fn profile_catalog(&self) -> Result<&ProfileCatalog, HostError> {
        self.evidence
            .profiles
            .get_or_init(|| self.host.rpc.profile_catalog())
            .await
            .as_ref()
            .map(Arc::as_ref)
            .map_err(|error| *error)
    }

    fn prepare_launch(&self, request: LaunchRequest<'_>) -> Result<LaunchInputs, HostError> {
        let parent = request
            .parent
            .as_ref()
            .map(|parent| parent.thread.clone())
            .or_else(|| {
                request
                    .reuse_parent
                    .then(|| parent_thread(Path::new(&request.binding.worktree_path)))
            });
        let (dispatch, thread) = match request.via {
            Launch::Create if let Some(parent) = request.parent => (
                Dispatch::Delegate {
                    title: request.title,
                    profile: request.profile.clone(),
                    parent,
                },
                delegated_child(request.instance),
            ),
            Launch::Create => (
                Dispatch::Create {
                    title: request.title,
                    profile: request.profile.clone(),
                },
                format!("thread:{}", request.instance),
            ),
            Launch::Continue { thread } => (
                Dispatch::Continue {
                    profile: request.profile.clone(),
                },
                thread.clone(),
            ),
            Launch::SendPrepared => return Err(HostError::binding()),
        };
        RunRequest {
            binding: request.binding,
            parent,
            dispatch,
            text: request.text,
        }
        .inputs_for_launch(
            request.instance,
            thread,
            request.started_at,
            request.batch_shard,
        )
    }
    async fn observe_retained_role(
        &self,
        binding: &Binding,
        thread: &str,
    ) -> Result<Host, HostError> {
        let projection = self
            .host
            .read_thread(binding, thread, ThreadRead::Observation)
            .await?;
        let state = if projection.is_some_and(|view| !view.deleted()) {
            RetainedThread::Queueable
        } else {
            RetainedThread::Gone
        };
        Ok(Host::Retained {
            thread: thread.into(),
            state,
        })
    }

    async fn observe_run(&self, run: &Run, now_ms: u64) -> Result<RunObservation, HostError> {
        if run.revoked() {
            return Err(HostError::binding());
        }
        let wire = Wire::read(run)?;
        // A batch callback records the outcome while its child is still alive.
        // The shard keeps its slot until this exact turn settles.
        if run.report().is_some() && !wire.is_batch_shard() {
            return Err(HostError::binding());
        }
        if run.last_send_at_ms().is_none() && wire.assignment_too_large() {
            return Ok(assignment_rejected(run));
        }
        let message = wire.message_id(&run.launch().instance);
        let policy = if run.last_send_at_ms().is_some() {
            ThreadRead::SentRun(&message)
        } else {
            ThreadRead::Observation
        };
        let (thread, state, _) = self
            .host
            .delivery(run, &wire, policy, missing_receipt(run, &wire))
            .await?;
        if thread.is_none() && self.closed_delegation(run, &wire).await? {
            return Ok(RunObservation {
                host: current(run, RunState::ParentEnded),
                activity: None,
                progress_at_ms: None,
                provider_limit: None,
                routing: None,
            });
        }
        if state == RunState::ReadyToSend
            && !queued_continuation(run, &wire)
            && let Some(remaining) = role_reply_wait(run, now_ms)
        {
            return Err(HostError::RoleReplyPending {
                until: tokio::time::Instant::now() + remaining,
            });
        }
        let background_pending =
            if let Some(view) = thread.as_ref().filter(|_| state == RunState::Ended) {
                !self
                    .host
                    .projection_quiet(&run.launch().thread, view, |row| {
                        retained_row_matches(&wire, row)
                    })
                    .await?
            } else {
                false
            };
        if !background_pending
            && state == RunState::Ended
            && thread
                .as_ref()
                .is_some_and(|thread| thread.rejected_assignment(&message))
        {
            return Ok(assignment_rejected(run));
        }
        let routing = thread
            .as_ref()
            .and_then(|thread| thread.run_routing(&message));
        let provider_limit = thread
            .as_ref()
            .filter(|_| state == RunState::Ended)
            .and_then(|thread| self.terminal_limit(thread, &message, routing.as_ref()));
        let state = if background_pending {
            RunState::Running
        } else if state == RunState::Starting
            && is_preparing_stalled(run, thread.as_ref(), &message, now_ms)
        {
            RunState::PreparingStalled
        } else if state == RunState::Ended
            && wire.is_batch_shard()
            && thread
                .as_ref()
                .is_some_and(|thread| thread.context_pressure(&message))
        {
            RunState::ContextPressure
        } else if provider_limit.is_some() {
            RunState::UsageLimited
        } else if state == RunState::Ended
            && !thread
                .as_ref()
                .is_some_and(|thread| thread.has_exact_run(&message))
        {
            // A steer's linked turn can settle a report or a stop, but it
            // cannot prove that the assignment ran without reporting.
            RunState::IdleWithoutTerminalRun
        } else {
            state
        };
        let progress_at_ms = thread
            .as_ref()
            .and_then(|thread| thread.progress_at(&message));
        let activity = thread.and_then(|thread| thread.activity(&message));
        Ok(RunObservation {
            host: current(run, state),
            activity,
            progress_at_ms,
            provider_limit,
            routing,
        })
    }

    async fn authorize_send(&self, run: &Run) -> Result<ReplayAuthorization, HostError> {
        if run.rejected_awaiting_archive()
            || (run.revoked() && run.last_send_at_ms().is_none())
            || (!run.revoked() && run.report().is_some())
        {
            return Err(HostError::Uncertain);
        }
        let wire = Wire::read(run)?;
        if wire.assignment_too_large() {
            return Err(HostError::AssignmentLimit);
        }
        let continuation = wire.method == Method::Continue;
        let worker = worker_continuation(run, &wire);
        let queued = queued_continuation(run, &wire);
        if !queued && (worker || role_reply_wait(run, clock_ms()?).is_some()) {
            return Err(HostError::Uncertain);
        }
        if !queued && let Some(parent) = &wire.parent {
            let projection = self
                .host
                .thread(wire.parent_binding(), parent)
                .await?
                .ok_or(HostError::Uncertain)?;
            if let Some(run) = wire.delegated_parent_run()?
                && !projection.active_run(&run)
            {
                return Err(HostError::Uncertain);
            }
        }
        let policy = if queued {
            ThreadRead::Observation
        } else {
            ThreadRead::Exact
        };
        let (thread, state, _) = self
            .host
            .delivery(run, &wire, policy, missing_receipt(run, &wire))
            .await?;
        if continuation
            && ((!worker && run.launch().profile().is_some())
                || run.report_reminder_for().is_some())
            && !wire.selection.as_ref().is_some_and(|selection| {
                thread
                    .as_ref()
                    .is_some_and(|thread| thread.matches_selection(selection))
            })
        {
            return Err(HostError::binding());
        }
        if state != RunState::ReadyToSend {
            return Err(HostError::Uncertain);
        }
        let id = &run.launch().thread;
        let unarchive_fence = if let Some(archived) = thread
            .as_ref()
            .filter(|view| continuation && view.archived())
        {
            Some(
                self.host
                    .quiet_archive_at(id, archived.sequence(), |row| {
                        retained_row_matches(&wire, row)
                    })
                    .await?
                    .ok_or(HostError::WorkspaceBusy)?,
            )
        } else {
            None
        };
        // The unarchive fence already proves native quiet. A revoked replay also checks local writers.
        let unchecked_thread = thread.as_ref().filter(|_| unarchive_fence.is_none());
        if run.revoked() && !self.quiet(&wire.binding, id, unchecked_thread).await? {
            return Err(HostError::WorkspaceBusy);
        }
        Ok(ReplayAuthorization {
            instance: run.launch().instance.clone(),
            thread: run.launch().thread.clone(),
            input: run.launch().input.clone(),
            unarchive_fence,
            wire,
            prior_send: run.last_send_at_ms(),
            revoked: run.revoked(),
            queued_continuation: queued,
        })
    }

    async fn write_control(&self, dispatch: ControlDispatch) -> Result<(), HostError> {
        let thread = dispatch.payload["threadId"]
            .as_str()
            .ok_or(HostError::binding())?
            .to_owned();
        match self
            .host
            .rpc
            .call_guarded(
                "orchestration.dispatchCommand",
                dispatch.payload,
                Read::One,
                || {
                    if dispatch
                        .fence
                        .as_ref()
                        .is_some_and(|fence| !self.host.rpc.same_thread(&thread, fence))
                    {
                        return Err(HostError::Uncertain);
                    }
                    Ok(true)
                },
            )
            .await?
        {
            Reply::Value(_) => Ok(()),
            Reply::Failure(_) => Err(HostError::Uncertain),
        }
    }

    async fn send<L: Send>(
        &self,
        dispatch: RunDispatch,
        ready: impl Future<Output = L> + Send,
        mut record_snooze: impl FnMut(SnoozeUpdate) -> Result<(), HostError> + Send,
    ) -> Result<SendOutcome, HostError> {
        let wire = dispatch.wire;
        let reply = self
            .host
            .rpc
            .call_write_when(
                wire.method.rpc(),
                wire.payload.as_ref(),
                Read::One,
                ready,
                || {
                    if dispatch.queued_continuation && self.host.rpc.uses_held_shell() {
                        self.host.verify_retained_target(&wire, &dispatch.thread)?;
                    }
                    if wire.method == Method::Continue
                        && let Some(update) = self.host.capture_snooze(
                            &dispatch.thread,
                            &dispatch.instance,
                            &wire.message_id(&dispatch.instance),
                        )?
                    {
                        record_snooze(update)?;
                    }
                    Ok(true)
                },
            )
            .await;
        match &reply {
            Ok(Reply::Failure(cause)) => host_log!(
                "{}: T3 {} refused with {:?}",
                dispatch.instance,
                wire.diagnostic(),
                self.host.rpc.failure_detail(cause)
            ),
            Err(CallError::NotSent(error) | CallError::Unknown(error)) => {
                host_log!("{}: T3 {}: {error}", dispatch.instance, wire.diagnostic());
            }
            Ok(Reply::Value(_)) => {}
        }
        let refused = matches!(&reply, Ok(Reply::Failure(cause)) if rejected(cause, &wire, &dispatch.instance));
        DeliverySnooze::after_send(
            (wire.method == Method::Continue).then(|| dispatch.instance.clone()),
            reply.as_ref().ok().and_then(DeliverySnooze::sequence),
            refused,
            record_snooze,
        );
        match reply {
            Err(CallError::NotSent(error)) => Ok(SendOutcome::NotSent(error)),
            Err(CallError::Unknown(error)) => {
                self.mark_sent();
                Err(error)
            }
            Ok(Reply::Failure(_)) if refused => Ok(SendOutcome::Rejected),
            Ok(Reply::Value(_)) => {
                self.mark_sent();
                Ok(SendOutcome::Sent)
            }
            Ok(Reply::Failure(_)) => {
                self.mark_sent();
                Err(HostError::Uncertain)
            }
        }
    }

    async fn stop(
        &self,
        run: &Run,
        expected: &Binding,
        now_ms: u64,
        mode: StopMode,
    ) -> Result<StopProgress, HostError> {
        if !run.revoked() {
            return Err(HostError::binding());
        }
        if run.last_send_at_ms().is_none() {
            return Ok(StopProgress::Settled(current(run, RunState::ReadyToSend)));
        }
        let launch = run.launch();
        let mut wire = Wire::read(run)?;
        // The caller names the unprepared child only for a terminal task.
        wire.binding.unprepared.clone_from(&expected.unprepared);
        // A cancelled run's terminal stop judges threads against its launch-recorded
        // bindings even if the repository later moved to another project. Live
        // non-terminal stops still require the current project and checkout binding.
        if mode != StopMode::Cancel && wire.binding != *expected {
            return Err(HostError::binding());
        }
        if run.rejected_awaiting_archive() {
            return self.observe_rejected_archive(run, &wire).await;
        }
        // The authenticated report already proves delivery of this assignment.
        // For an ordinary move, the bound shell can settle its stop even when
        // the exact projection no longer links the report to a native run.
        if mode == (StopMode::Reconcile { archive: false })
            && !wire.is_batch_shard()
            && run.report().is_some()
            && let Some(fence) = self.host.quiet_reported_run(run, &wire)
        {
            return if self.quiet(&wire.binding, &launch.thread, None).await?
                && self.host.rpc.same_thread(&launch.thread, &fence)
            {
                Ok(StopProgress::Settled(current(run, RunState::Ended)))
            } else {
                Ok(StopProgress::Waiting)
            };
        }
        let missing = match mode {
            // A bounded read can omit an existing delivery. Cancellation can
            // settle absence only from complete history or an absent thread.
            StopMode::Cancel => MissingReceipt::Fresh,
            StopMode::Reconcile { .. } => missing_receipt(run, &wire),
        };
        let (thread, state, fence) = self
            .host
            .delivery(run, &wire, ThreadRead::Stop, missing)
            .await?;
        let message = wire.message_id(&launch.instance);
        if let Some((command, target)) = thread
            .as_ref()
            .and_then(|thread| thread.stop_command(&message))
        {
            let stalled = mode != StopMode::Cancel
                && is_preparing_stalled(run, thread.as_ref(), &message, now_ms);
            let dispatch = ControlDispatch {
                binding: wire.binding,
                fence: None,
                payload: json!({
                    "type": command, "commandId": format!("{}-{command}", launch.instance),
                    "threadId": launch.thread, "runId": target,
                }),
            };
            if stalled {
                return Ok(StopProgress::PreparingStalled(dispatch));
            }
            return Ok(StopProgress::Write(dispatch));
        }
        if thread.is_none()
            && state == RunState::ReadyToSend
            && self.closed_delegation(run, &wire).await?
        {
            return Ok(StopProgress::Settled(current(run, RunState::ParentEnded)));
        }
        match state {
            RunState::Gone if thread.is_none() && role_reply_wait(run, now_ms).is_some() => {
                Ok(StopProgress::Waiting)
            }
            RunState::ReadyToSend if mode == StopMode::Cancel => {
                if role_reply_wait(run, now_ms).is_none()
                    && self
                        .quiet_stop(&wire, &launch.thread, thread.as_ref(), &fence)
                        .await?
                {
                    Ok(StopProgress::Settled(current(run, RunState::Gone)))
                } else {
                    Ok(StopProgress::Waiting)
                }
            }
            RunState::ReadyToSend if worker_continuation(run, &wire) => Ok(StopProgress::Waiting),
            RunState::ReadyToSend if role_reply_wait(run, now_ms).is_none() => {
                Ok(StopProgress::ReplayDue)
            }
            RunState::Ended | RunState::Gone
                if self
                    .quiet_stop(&wire, &launch.thread, thread.as_ref(), &fence)
                    .await? =>
            {
                if matches!(mode, StopMode::Reconcile { archive: true })
                    && state == RunState::Ended
                    && thread.is_some_and(|thread| !thread.archived())
                {
                    return Ok(archive_command(run, &wire, fence));
                }
                Ok(StopProgress::Settled(current(run, state)))
            }
            _ => Ok(StopProgress::Waiting),
        }
    }
}

impl T3Pass<'_> {
    async fn closed_delegation(&self, run: &Run, wire: &Wire) -> Result<bool, HostError> {
        let (Some(parent), Some(parent_run)) = (&wire.parent, wire.delegated_parent_run()?) else {
            return Ok(false);
        };
        if !self
            .host
            .thread(wire.parent_binding(), parent)
            .await?
            .is_some_and(|projection| projection.terminal_run(&parent_run))
        {
            return Ok(false);
        }
        // Observe the exact child again after proving its parent can no longer launch it.
        // With no send intent, discarding the reservation cannot abandon child work.
        let (child, state, _) = self
            .host
            .delivery(run, wire, ThreadRead::Exact, missing_receipt(run, wire))
            .await?;
        Ok(child.is_none()
            && state == RunState::ReadyToSend
            && (run.last_send_at_ms().is_none()
                || self
                    .quiet(&wire.binding, &run.launch().thread, None)
                    .await?))
    }

    async fn observe_rejected_archive(
        &self,
        run: &Run,
        wire: &Wire,
    ) -> Result<StopProgress, HostError> {
        let settled = StopProgress::Settled(current(run, RunState::Rejected));
        let id = &run.launch().thread;
        let (thread, fence) = self
            .host
            .observe_thread(&wire.binding, id, ThreadRead::Stop)
            .await?;
        let Some(thread) = thread else {
            if let Some(row) = &fence.row {
                if !retained_row_matches(wire, row) {
                    return Err(HostError::binding());
                }
                if !self.quiet_stop(wire, id, None, &fence).await? {
                    return Ok(StopProgress::Waiting);
                }
            }
            return Ok(settled);
        };
        if thread.deleted() {
            return Ok(settled);
        }
        if !self.quiet_stop(wire, id, Some(&thread), &fence).await? {
            return Ok(StopProgress::Waiting);
        }
        Ok(if thread.archived() {
            settled
        } else {
            archive_command(run, wire, fence)
        })
    }
}
