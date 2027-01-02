//! Exact thread observation and quiet-row evidence on the T3 client.

use super::{
    Binding, HostError, Method, MissingReceipt, Projection, Read, Reply, RowChildren, Run,
    RunState, T3, ThreadFence, ThreadRead, ThreadReply, Value, Wire, json, retained_row_matches,
    role_reply_wait, row_activity, rpc, unprepared_child,
};

impl T3 {
    pub(super) async fn thread(
        &self,
        binding: &Binding,
        id: &str,
    ) -> Result<Option<Projection>, HostError> {
        self.read_thread(binding, id, ThreadRead::Exact).await
    }

    pub(super) async fn read_thread(
        &self,
        binding: &Binding,
        id: &str,
        policy: ThreadRead<'_>,
    ) -> Result<Option<Projection>, HostError> {
        Ok(self.observe_thread(binding, id, policy).await?.0)
    }

    pub(super) async fn observe_thread(
        &self,
        binding: &Binding,
        id: &str,
        policy: ThreadRead<'_>,
    ) -> Result<(Option<Projection>, rpc::ThreadFence), HostError> {
        self.observe_thread_with_legacy(binding, None, id, policy)
            .await
    }

    pub(crate) async fn observe_thread_with_legacy(
        &self,
        binding: &Binding,
        legacy_role_binding: Option<&Binding>,
        id: &str,
        policy: ThreadRead<'_>,
    ) -> Result<(Option<Projection>, rpc::ThreadFence), HostError> {
        let rpc::ThreadObservation { reply, fence } = self.rpc.observe_thread(id, policy).await?;
        let projection = match reply {
            ThreadReply::Closed { row, sequence } => Some(Projection::closed_with_legacy(
                &row,
                sequence,
                binding,
                legacy_role_binding,
                id,
            )?),
            ThreadReply::Snapshot(value) => {
                let mut projection =
                    Projection::parse_with_legacy(value, binding, legacy_role_binding, id)?;
                if let Some(row) = &fence.row {
                    projection.use_shell_failure(row, fence.covers(projection.sequence()));
                }
                Some(projection)
            }
            ThreadReply::Missing => None,
        };
        Ok((projection, fence))
    }

    pub(super) async fn delivery(
        &self,
        run: &Run,
        wire: &Wire,
        policy: ThreadRead<'_>,
        missing: MissingReceipt,
    ) -> Result<(Option<Projection>, RunState, ThreadFence), HostError> {
        let launch = run.launch();
        let (thread, fence) = self
            .observe_thread(&wire.binding, &launch.thread, policy)
            .await?;
        if let (Some(thread), Some(parent)) = (&thread, &wire.parent)
            && !thread.belongs_to_parent(parent, false)
        {
            return Err(HostError::binding());
        }
        let state = match &thread {
            Some(thread)
                if thread.archived()
                    && !thread.deleted()
                    && wire.method == Method::Continue
                    && run.last_send_at_ms().is_none()
                    && !run.revoked() =>
            {
                // This only permits unarchiving. A send still needs a live exact read.
                RunState::ReadyToSend
            }
            Some(thread) => thread.run(&wire.message_id(&launch.instance), missing, || {
                self.terminal_role_quiet(wire, &launch.thread, thread.sequence())
            })?,
            None if matches!(policy, ThreadRead::Stop) && fence.row.is_some() => {
                if !fence
                    .row
                    .as_deref()
                    .is_some_and(|row| retained_row_matches(wire, row))
                {
                    return Err(HostError::binding());
                }
                RunState::Gone
            }
            None if wire.method == Method::Continue => RunState::Gone,
            None => RunState::ReadyToSend,
        };
        Ok((thread, state, fence))
    }

    /// Check whether a terminal batch shard's sent role and its launch parent are gone.
    ///
    /// # Errors
    /// Returns an error if the launch or either exact thread observation cannot be verified.
    pub async fn terminal_shard_run_gone(&self, run: &Run, now_ms: u64) -> Result<bool, HostError> {
        if !run.revoked()
            || run.last_send_at_ms().is_none()
            || run.rejected_awaiting_archive()
            || role_reply_wait(run, now_ms).is_some()
        {
            return Ok(false);
        }
        let mut wire = Wire::read(run)?;
        wire.binding.unprepared = unprepared_child(run).map(Box::new);
        let Some(parent) = wire.parent.as_deref().filter(|_| wire.is_batch_shard()) else {
            return Ok(false);
        };
        let (parent_view, parent_fence) = self
            .observe_thread(wire.parent_binding(), parent, ThreadRead::Exact)
            .await?;
        if parent_view.is_some_and(|view| !view.deleted()) {
            return Ok(false);
        }
        // T3 serializes delegated creation and deletion on the parent. Read the
        // child after the parent is gone, so a creation admitted before deletion
        // has already committed and a later request cannot start that parent run.
        let thread = &run.launch().thread;
        let (role, role_fence) = self
            .observe_thread(&wire.binding, thread, ThreadRead::Exact)
            .await?;
        if !self.rpc.same_thread(parent, &parent_fence)
            || !self.rpc.same_thread(thread, &role_fence)
        {
            return Err(HostError::Uncertain);
        }
        Ok(role.is_none_or(|view| view.deleted()))
    }

    pub(super) fn terminal_role_quiet(&self, wire: &Wire, thread: &str, revision: u64) -> bool {
        self.quiet_row_at(thread, revision, |row| retained_row_matches(wire, row))
    }

    pub(super) fn quiet_row_at(
        &self,
        thread: &str,
        revision: u64,
        matches: impl FnOnce(&Value) -> bool,
    ) -> bool {
        self.rpc.with_shell(|shell| {
            shell.is_some_and(|shell| {
                shell
                    .row_revision(thread)
                    .is_some_and(|(seq, _)| seq >= revision)
                    && shell.marker(thread).is_some_and(|row| {
                        row_activity(&row) == RowChildren::Quiet && matches(&row)
                    })
            })
        })
    }

    pub(super) async fn projection_quiet(
        &self,
        thread: &str,
        view: &Projection,
        matches: impl FnOnce(&Value) -> bool + Send,
    ) -> Result<bool, HostError> {
        let revision = view.sequence();
        if view.archived() {
            Ok(self
                .quiet_archive_at(thread, revision, matches)
                .await?
                .is_some())
        } else {
            Ok(self.quiet_row_at(thread, revision, matches))
        }
    }

    pub(super) async fn stopped_projection_quiet(
        &self,
        thread: &str,
        view: &Projection,
        wire: &Wire,
        fence: &ThreadFence,
    ) -> Result<bool, HostError> {
        let matches = |row: &Value| wire.binding.matches_shell_row(row) && no_pending_turn(row);
        if self.projection_quiet(thread, view, matches).await? {
            return Ok(true);
        }
        if !self.rpc.uses_held_shell() || !self.rpc.same_thread(thread, fence) {
            return Ok(false);
        }
        if view.archived() && fence.row.is_none() {
            return Ok(false); // projection_quiet already read the archive.
        }
        self.current_row_quiet(thread, view, wire, fence).await
    }

    /// Whether a live run's ended turn is quiet although the held row cannot say so.
    ///
    /// T3 sends no shell update for a thread event that leaves the row unchanged,
    /// such as the end of an idle provider session. The held row then stays behind
    /// the thread for good. Work that T3 still lists needs no further read.
    pub(super) async fn lagging_row_quiet(
        &self,
        thread: &str,
        view: &Projection,
        wire: &Wire,
        fence: &ThreadFence,
    ) -> Result<bool, HostError> {
        let lagging = self.rpc.uses_held_shell()
            && !view.archived()
            && !fence.at_or_after(view.sequence())
            && fence.row.as_deref().is_some_and(|row| {
                row_activity(row) == RowChildren::Quiet || !view.lists_background_work()
            });
        Ok(lagging
            && self.current_row_quiet(thread, view, wire, fence).await?
            && self.rpc.same_thread(thread, fence))
    }

    /// Ask T3 for the thread's current row, because an exact projection can
    /// advance without the held shell row reflecting it.
    async fn current_row_quiet(
        &self,
        thread: &str,
        view: &Projection,
        wire: &Wire,
        fence: &ThreadFence,
    ) -> Result<bool, HostError> {
        let value = if view.archived() {
            self.archived_shell().await?
        } else {
            let reply = self
                .rpc
                .call(
                    "orchestration.getThreadFamily",
                    json!({"threadId":thread}),
                    Read::One,
                )
                .await?;
            let Reply::Value(value) = reply else {
                return Err(HostError::Uncertain);
            };
            value
        };
        let sequence = value["snapshotSequence"]
            .as_u64()
            .ok_or(HostError::Protocol)?;
        let rows = value["threads"].as_array().ok_or(HostError::Protocol)?;
        Ok(sequence >= view.sequence()
            && !fence.newer_than(sequence)
            && rows
                .iter()
                .find(|row| row["id"] == thread)
                .is_some_and(|row| {
                    row["deletedAt"].is_null()
                        && row["archivedAt"].is_string() == view.archived()
                        && retained_row_matches(wire, row)
                        && no_pending_turn(row)
                        && row_activity(row) == RowChildren::Quiet
                }))
    }

    // The live subscription omits archived rows. Fetch archive evidence only
    // for an exact, already-bound archive, and fence it by live shell changes.
    pub(super) async fn quiet_archive_at(
        &self,
        thread: &str,
        revision: u64,
        matches: impl FnOnce(&Value) -> bool + Send,
    ) -> Result<Option<ThreadFence>, HostError> {
        let Some(fence) = self
            .rpc
            .with_shell(|shell| shell.map(|shell| self.rpc.fence_at(thread, Some(shell))))
        else {
            return Ok(None);
        };
        let quiet = |row: &Value| {
            row["deletedAt"].is_null()
                && row["archivedAt"].is_string()
                && row_activity(row) == RowChildren::Quiet
                && matches(row)
        };
        let confirmed = if let Some(row) = &fence.row {
            fence.at_or_after(revision) && quiet(row)
        } else {
            let archive = self.archived_shell().await?;
            let rows = archive["threads"].as_array().ok_or(HostError::Protocol)?;
            archive["snapshotSequence"]
                .as_u64()
                .is_some_and(|seq| seq >= revision)
                && rows
                    .iter()
                    .find(|row| row["id"] == thread)
                    .is_some_and(quiet)
        };
        Ok((confirmed && self.rpc.same_thread(thread, &fence)).then_some(fence))
    }

    pub(super) async fn archived_shell(&self) -> Result<Value, HostError> {
        match self
            .rpc
            .call(
                "orchestration.getArchivedShellSnapshot",
                json!({}),
                Read::Background,
            )
            .await?
        {
            Reply::Value(value) => Ok(value),
            Reply::Failure(_) => Err(HostError::Uncertain),
        }
    }

    pub(super) fn verify_retained_target(
        &self,
        wire: &Wire,
        thread: &str,
    ) -> Result<(), HostError> {
        self.rpc
            .thread_row(thread)
            .filter(|row| !rpc::closed_row(row) && retained_row_matches(wire, row))
            .map(|_| ())
            .ok_or(HostError::RetainedBindingChanged)
    }
}

fn no_pending_turn(row: &Value) -> bool {
    row["handoffBlocked"] != true && row["activityRunStatus"].is_null()
}
