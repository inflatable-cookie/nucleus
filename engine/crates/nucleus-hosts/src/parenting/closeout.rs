use std::{path::Path, sync::Arc};

use nucleus_core::{Role, Task};
use serde_json::{Value, json};

use super::observation::has_provider_turn;
use crate::{
    Binding, ControlDispatch, HostError, RowChildren, SendOutcome, T3,
    rpc::{CallError, Read, Reply, Rpc, ThreadFence, closed_row},
    thread_snapshots::{
        Leftover, ShellCustody, ThreadRead, ThreadSnapshots, belongs_to, row_activity,
    },
};

/// A recorded Nucleus stop of a role thread, keyed to the run it followed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleStop {
    pub thread: String,
    pub run: String,
}

impl RoleStop {
    fn of(row: &Value) -> Self {
        Self {
            thread: row["id"].as_str().unwrap_or_default().into(),
            run: ShellCustody(row).run().into(),
        }
    }
}

/// A role thread that ended its run but still shows a leftover, with the one stop to send.
pub struct RoleLeftover {
    pub stop: RoleStop,
    pub dispatch: ControlDispatch,
}

/// Closeout evidence that can be checked while a blocking checkout call mutates the disk.
pub struct QuietCheckout {
    rpc: Arc<Rpc>,
    binding: Binding,
    legacy_role_binding: Option<Binding>,
    parent: String,
    threads: Vec<String>,
    missing: Vec<String>,
    epoch: u64,
    archive_seq: u64,
    stopped: Vec<RoleStop>,
}

impl QuietCheckout {
    /// Run a mutation while the held shell still proves all task threads quiet.
    ///
    /// # Errors
    /// Returns an error if the shell or its evidence changed or a task thread is active.
    pub fn with_quiet_shell<T>(&self, mutate: impl FnOnce() -> T) -> Result<T, HostError> {
        self.rpc.with_shell(|shell| {
            let shell = shell.ok_or(HostError::Uncertain)?;
            check_live_threads(
                shell,
                &self.binding,
                self.legacy_role_binding.as_ref(),
                &self.parent,
                &self.threads,
                &self.stopped,
            )?;
            if self.rpc.shell_revision(Some(shell)).0 != self.epoch
                || shell.removed_since(&self.parent, &self.threads, self.archive_seq)
                || self
                    .threads
                    .iter()
                    .any(|id| shell.marker(id).is_none() && !self.missing.contains(id))
            {
                return Err(HostError::Uncertain);
            }
            Ok(mutate())
        })
    }
}

// A recorded stop leaves an open request, which a stop cannot answer, no longer blocking.
fn request_cleared(row: &Value, stopped: &[RoleStop]) -> bool {
    let custody = ShellCustody(row);
    custody.background() == Some(false)
        && custody.leftover().is_some_and(|left| left.request)
        && stopped.contains(&RoleStop::of(row))
}

fn check_quiet_thread(
    binding: &Binding,
    legacy_role_binding: Option<&Binding>,
    is_parent: bool,
    row: &Value,
    stopped: &[RoleStop],
) -> Result<(), HostError> {
    if !row["deletedAt"].is_string()
        && row_activity(row) != RowChildren::Quiet
        && !request_cleared(row, stopped)
    {
        return Err(HostError::RowChildBusy);
    }
    let matches = binding.matches_shell_row(row)
        || (!is_parent
            && legacy_role_binding
                .is_some_and(|legacy| legacy.matches_legacy_shard_row(row, binding)));
    if !matches {
        return Err(HostError::binding());
    }
    Ok(())
}

fn check_live_threads(
    shell: &ThreadSnapshots,
    binding: &Binding,
    legacy_role_binding: Option<&Binding>,
    parent: &str,
    threads: &[impl AsRef<str>],
    stopped: &[RoleStop],
) -> Result<(), HostError> {
    for id in threads
        .iter()
        .map(AsRef::as_ref)
        .chain(shell.children(parent))
    {
        if let Some(row) = shell.marker(id) {
            check_quiet_thread(binding, legacy_role_binding, id == parent, &row, stopped)?;
        }
    }
    Ok(())
}

impl T3 {
    /// Check that retained roles are quiet in the synchronized shell.
    ///
    /// # Errors
    /// Returns an error if a role is active, its binding differs, or its state is unknown.
    pub fn require_idle_roles(&self, binding: &Binding, task: &Task) -> Result<(), HostError> {
        self.rpc.with_shell(|shell| {
            for thread in [Role::Worker, Role::Reviewer]
                .into_iter()
                .filter_map(|role| task.threads().get(role))
            {
                let row = shell
                    .and_then(|shell| shell.marker(thread))
                    .ok_or(HostError::Uncertain)?;
                check_quiet_thread(binding, None, false, &row, &[])?;
            }
            Ok(())
        })
    }

    /// Role threads whose run ended but whose shell row still carries background work or an
    /// open request, and that have no recorded stop. Reads only the held shell.
    #[must_use]
    pub fn role_leftovers(
        &self,
        binding: &Binding,
        task: &Task,
        stopped: &[RoleStop],
    ) -> Vec<RoleLeftover> {
        self.role_rows(binding, task, |row, _, fence| {
            let stop = RoleStop::of(row);
            (!stopped.contains(&stop)).then(|| RoleLeftover {
                dispatch: ControlDispatch {
                    binding: binding.clone(),
                    fence: Some(fence),
                    payload: json!({
                        "type":"thread.stop", "threadId":stop.thread,
                        "commandId":format!("{}-leftover-stop-{}", stop.thread, stop.run),
                        "reason":"Closeout after merge",
                    }),
                },
                stop,
            })
        })
    }

    /// Whether the thread's shell row is still the one this stop was planned from.
    #[must_use]
    pub fn stop_is_current(&self, dispatch: &ControlDispatch) -> bool {
        let thread = dispatch.payload["threadId"].as_str().unwrap_or_default();
        dispatch
            .fence
            .as_ref()
            .is_some_and(|fence| self.rpc.same_thread(thread, fence))
    }

    /// Send a fenced stop. `NotSent` means nothing reached T3, for example because the
    /// thread row changed first, so the same stop may be planned and sent again.
    ///
    /// # Errors
    /// Returns an error when T3 may have received the stop and the outcome is unknown.
    pub async fn write_stop(&self, dispatch: ControlDispatch) -> Result<SendOutcome, HostError> {
        let thread = dispatch.payload["threadId"]
            .as_str()
            .ok_or(HostError::binding())?
            .to_owned();
        let fence = dispatch.fence;
        let check = || {
            let unchanged = fence
                .as_ref()
                .is_some_and(|fence| self.rpc.same_thread(&thread, fence));
            if unchanged {
                Ok(true)
            } else {
                Err(HostError::ControlThreadChanged)
            }
        };
        match self
            .rpc
            .call_write(
                "orchestration.dispatchCommand",
                dispatch.payload,
                Read::One,
                check,
            )
            .await
        {
            Ok(Reply::Value(_)) => Ok(SendOutcome::Sent),
            Ok(Reply::Failure(_)) => Err(HostError::Uncertain),
            Err(CallError::NotSent(error)) => Ok(SendOutcome::NotSent(error)),
            Err(CallError::Unknown(error)) => Err(error),
        }
    }

    /// A role thread that still shows background work after its recorded stop.
    #[must_use]
    pub fn surviving_background(
        &self,
        binding: &Binding,
        task: &Task,
        stopped: &[RoleStop],
    ) -> Option<String> {
        self.role_rows(binding, task, |row, left, _| {
            (left.background && stopped.contains(&RoleStop::of(row)))
                .then(|| RoleStop::of(row).thread)
        })
        .into_iter()
        .next()
    }

    fn role_rows<T>(
        &self,
        binding: &Binding,
        task: &Task,
        mut pick: impl FnMut(&Value, Leftover, ThreadFence) -> Option<T>,
    ) -> Vec<T> {
        self.rpc.with_shell(|shell| {
            [Role::Worker, Role::Reviewer]
                .into_iter()
                .filter_map(|role| task.threads().get(role))
                .chain(task.threads().rotated_workers())
                .filter_map(|thread| shell?.marker(thread))
                .filter(|row| !closed_row(row) && binding.matches_shell_row(row))
                .filter_map(|row| {
                    let left = ShellCustody(&row).leftover()?;
                    let id = row["id"].as_str()?;
                    pick(&row, left, self.rpc.fence_at(id, shell))
                })
                .collect()
        })
    }

    /// Check both shell inventories and resolve omitted bound threads before checkout closeout.
    ///
    /// # Errors
    /// Returns an error if any task thread is active, its binding differs, or the evidence is incomplete.
    pub async fn prepare_quiet_checkout(
        &self,
        binding: &Binding,
        task: &Task,
        stopped: &[RoleStop],
    ) -> Result<QuietCheckout, HostError> {
        self.prepare_quiet_checkout_with_legacy(binding, None, task, stopped)
            .await
    }

    /// Check both shell inventories before checkout closeout, accepting legacy shared
    /// batch-parent bindings for stored shard role threads.
    ///
    /// # Errors
    /// Returns an error if any task thread is active, its binding differs, or the evidence is incomplete.
    pub async fn prepare_quiet_checkout_with_legacy(
        &self,
        binding: &Binding,
        legacy_role_binding: Option<&Binding>,
        task: &Task,
        stopped: &[RoleStop],
    ) -> Result<QuietCheckout, HostError> {
        self.prepare_checkout_threads(binding, legacy_role_binding, task, stopped.to_vec())
            .await
    }

    async fn prepare_checkout_threads(
        &self,
        binding: &Binding,
        legacy_role_binding: Option<&Binding>,
        task: &Task,
        stopped: Vec<RoleStop>,
    ) -> Result<QuietCheckout, HostError> {
        let parent = binding.parent_thread();
        let threads: Vec<_> = [Role::Reviewer, Role::Worker]
            .into_iter()
            .filter_map(|role| task.threads().get(role))
            .chain(task.threads().rotated_workers())
            .chain(std::iter::once(parent.as_str()))
            .map(str::to_owned)
            .collect();
        let (revision, missing) = self.rpc.with_shell(|shell| {
            let shell = shell.ok_or(HostError::Uncertain)?;
            check_live_threads(
                shell,
                binding,
                legacy_role_binding,
                &parent,
                &threads,
                &stopped,
            )?;
            let missing = threads
                .iter()
                .filter(|id| shell.marker(id).is_none())
                .cloned()
                .collect::<Vec<_>>();
            Ok::<_, HostError>((self.rpc.shell_revision(Some(shell)), missing))
        })?;
        // The live subscription omits archived descendants even when every bound role is visible.
        let archive = self.archived_shell().await?;
        let seq = archive["snapshotSequence"]
            .as_u64()
            .ok_or(HostError::Protocol)?;
        let rows = archive["threads"].as_array().ok_or(HostError::Protocol)?;
        if revision.1.is_none_or(|live| seq < live) {
            return Err(HostError::Uncertain);
        }
        for row in rows.iter().filter(|row| {
            belongs_to(row, &parent) || threads.iter().any(|id| row["id"] == id.as_str())
        }) {
            if row["archivedAt"].is_null() && row["deletedAt"].is_null() {
                return Err(HostError::Protocol);
            }
            check_quiet_thread(
                binding,
                legacy_role_binding,
                row["id"] == parent.as_str(),
                row,
                &stopped,
            )?;
        }
        for id in &missing {
            if !rows.iter().any(|row| row["id"] == id.as_str()) {
                let legacy = (id != &parent).then_some(legacy_role_binding).flatten();
                let (thread, _) = self
                    .observe_thread_with_legacy(binding, legacy, id, ThreadRead::Exact)
                    .await?;
                if thread.is_some_and(|thread| !thread.deleted()) {
                    return Err(HostError::Uncertain);
                }
            }
        }
        let guard = QuietCheckout {
            rpc: self.rpc.clone(),
            binding: binding.clone(),
            legacy_role_binding: legacy_role_binding.cloned(),
            parent,
            threads,
            missing,
            epoch: revision.0,
            archive_seq: seq,
            stopped,
        };
        guard.with_quiet_shell(|| ())?;
        Ok(guard)
    }

    /// A role with positive activity can still own its checkout during project removal.
    #[must_use]
    pub fn bound_child_active(&self, thread: &str, checkout: &Path) -> bool {
        self.rpc.thread_row(thread).is_some_and(|row| {
            !closed_row(&row)
                && row["worktreePath"].as_str().map(Path::new) == Some(checkout)
                && (ShellCustody(&row).background() == Some(true)
                    || (row["activeRunId"].is_string()
                        && matches!(row["status"].as_str(), Some("running" | "waiting"))))
        })
    }

    /// Whether a bound role in this task's checkout has a live turn or background work.
    #[must_use]
    pub fn parent_role_active(&self, thread: &str, checkout: &Path, task_id: &str) -> bool {
        self.rpc.with_shell(|shell| {
            let Some(shell) = shell else { return false };
            let Some(child) = shell.marker(thread) else {
                return false;
            };
            !closed_row(&child)
                && child["worktreePath"].as_str().map(Path::new) == Some(checkout)
                && shell
                    .marker(&crate::parent_thread_for_task(checkout, task_id))
                    .is_none_or(|parent| {
                        child["projectId"] == parent["projectId"]
                            && child["branch"] == parent["branch"]
                    })
                && (has_provider_turn(&child) || ShellCustody(&child).background() == Some(true))
        })
    }
}
