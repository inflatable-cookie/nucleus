use std::{path::Path, sync::Arc};

use serde_json::{Value, json};

use super::observation::parent_thread;
use crate::{
    Binding, HostError, RowChildren, T3,
    rpc::{Read, Reply, closed_row},
    thread_snapshots::row_activity,
};

/// Next housekeeping action for the known threads of a Done task.
pub enum DoneArchive {
    Finished,
    Write(ArchiveWrite),
    Wait(String),
}

/// A listed, idle thread at the revision that authorized its archival.
pub struct ArchiveWrite {
    thread: String,
    command: String,
    marker: Arc<Value>,
}

impl T3 {
    /// Choose an idle, unarchived thread from the synchronized shell.
    ///
    /// # Errors
    /// Returns an error if a listed destination belongs to another checkout.
    pub fn prepare_archive(
        &self,
        binding: &Binding,
        reviewer: Option<&str>,
        worker: Option<&str>,
    ) -> Result<DoneArchive, HostError> {
        self.prepare_archive_with_rotations(binding, None, reviewer, worker, std::iter::empty())
    }

    /// Archive retired batch workers with the same held identity check, accepting
    /// legacy shared batch-parent bindings for stored shard role threads.
    ///
    /// # Errors
    /// Returns an error if a listed role belongs to another checkout.
    pub fn prepare_archive_with_rotations<'a>(
        &self,
        binding: &Binding,
        legacy_role_binding: Option<&Binding>,
        reviewer: Option<&'a str>,
        worker: Option<&'a str>,
        rotated: impl IntoIterator<Item = &'a str>,
    ) -> Result<DoneArchive, HostError> {
        let parent = parent_thread(Path::new(&binding.worktree_path));
        self.rpc.with_shell(|shell| {
            let Some(shell) = shell else {
                return Ok(DoneArchive::Wait("Waiting for T3 to synchronize.".into()));
            };
            let mut wait = None;
            let roles = [("reviewer", reviewer), ("worker", worker)]
                .into_iter()
                .filter_map(|(role, thread)| thread.map(|thread| (role, thread)))
                .chain(rotated.into_iter().map(|thread| ("worker", thread)))
                .chain(std::iter::once(("task", parent.as_str())));
            for (role, thread) in roles {
                let Some(marker) = shell.marker(thread).filter(|row| !closed_row(row)) else {
                    continue;
                };
                let matches = binding.matches_shell_row(&marker)
                    || (role != "task"
                        && legacy_role_binding.is_some_and(|legacy| {
                            legacy.matches_legacy_shard_row(&marker, binding)
                        }));
                if !matches {
                    return Err(HostError::binding());
                }
                let reason = match row_activity(&marker) {
                    RowChildren::Active => format!("The {role} thread is still active in T3."),
                    RowChildren::Quiet => {
                        let updated = marker["updatedAt"].as_str().ok_or(HostError::Uncertain)?;
                        return Ok(DoneArchive::Write(ArchiveWrite {
                            thread: thread.into(),
                            command: format!("{thread}-archive-{updated}"),
                            marker,
                        }));
                    }
                    RowChildren::Unknown => {
                        format!("Waiting for T3 to show the {role} thread is idle.")
                    }
                };
                wait.get_or_insert(reason);
            }
            Ok(wait.map_or(DoneArchive::Finished, DoneArchive::Wait))
        })
    }

    /// Archive the prepared thread if its held row still matches at the wire.
    ///
    /// # Errors
    /// Returns an error if T3 refuses the command or delivery is uncertain.
    pub async fn write_archive(
        &self,
        write: ArchiveWrite,
        dispatch_running: impl FnOnce() -> bool + Send,
    ) -> Result<bool, HostError> {
        let same_row = || {
            self.rpc
                .thread_row(&write.thread)
                .is_some_and(|current| Arc::ptr_eq(&current, &write.marker))
        };
        if !same_row() {
            return Ok(false);
        }
        let reply = self
            .rpc
            .call_guarded(
                "orchestration.dispatchCommand",
                json!({
                    "type": "thread.archive",
                    "threadId": write.thread,
                    "commandId": write.command,
                }),
                Read::Background,
                || Ok(same_row() && dispatch_running()),
            )
            .await;
        match reply {
            Ok(Reply::Value(_)) => Ok(true),
            Err(HostError::Withheld) => Ok(false),
            Ok(Reply::Failure(_)) => Err(HostError::Uncertain),
            Err(error) => Err(error),
        }
    }
}
