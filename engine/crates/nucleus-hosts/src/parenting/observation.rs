use std::path::Path;

use nucleus_core::acp::{session_id, task_session_id};
use serde_json::Value;

use crate::{
    Binding, HostError, T3, projection::Projection, task_row::timestamp_ms,
    thread_snapshots::ThreadRead,
};

/// Evidence for the exact active turn and root node that can parent a child.
#[derive(Clone)]
pub struct ParentRun {
    pub(crate) thread: String,
    pub(crate) run: String,
    pub(crate) node: String,
}

impl ParentRun {
    /// The live run on the task thread that one of Nucleus's messages started.
    pub(super) fn observe(projection: &Projection, thread: String) -> Option<Self> {
        let (hold, launch) = (format!("{thread}-hold-"), format!("{thread}-launch"));
        let (run, node) = projection.live_parent_run(|message| {
            message.starts_with(&hold) || message.starts_with(&launch)
        })?;
        Some(Self {
            thread,
            run: run.into(),
            node: node.into(),
        })
    }
}

/// Parent turn evidence from the synchronized shell.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParentTurn {
    pub latest_run: Option<String>,
    pub finished_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub queued: bool,
    pub busy: bool,
}

impl ParentTurn {
    pub(super) fn read(row: &Value) -> Self {
        let time = |field: &str| row[field].as_str().and_then(|at| timestamp_ms(at).ok());
        let status = row["status"].as_str();
        let finished_ms = matches!(
            status,
            Some("completed" | "failed" | "interrupted" | "cancelled" | "rolled_back")
        )
        .then(|| time("latestRunCompletedAt"))
        .flatten();
        Self {
            latest_run: row["latestRunId"].as_str().map(str::to_owned),
            finished_ms,
            duration_ms: time("latestRunStartedAt")
                .zip(finished_ms)
                .and_then(|(start, end)| end.checked_sub(start)),
            queued: status == Some("queued"),
            busy: status.is_none() || has_provider_turn(row),
        }
    }
}

pub(super) fn has_provider_turn(row: &Value) -> bool {
    !row["activeRunId"].is_null()
        || !row["pendingRuntimeRequest"].is_null()
        || matches!(
            row["activityRunStatus"].as_str().or(row["status"].as_str()),
            Some("preparing" | "starting" | "pending" | "running" | "waiting")
        )
}

/// Shell choice for the task parent. Only the quiet case can start a turn.
#[derive(Debug)]
pub enum ParentShell {
    Missing,
    Archived,
    Deleted,
    Listed(ParentTurn),
}

pub(super) fn parent_row_matches(row: &Value, binding: &Binding, provider: &str) -> bool {
    binding.matches_shell_row(row)
        && row["parentThreadId"].is_null()
        && row["lineage"]["parentThreadId"].is_null()
        && row["providerInstanceId"] == provider
        && row["modelSelection"]["instanceId"] == provider
        && row["modelSelection"]["model"] == "nucleus"
}

/// The deterministic native identity of the task's one visible thread.
#[must_use]
pub fn parent_thread(checkout: &Path) -> String {
    format!("thread:{}", session_id(checkout))
}

/// The deterministic native identity of a task's visible thread, incorporating
/// the task ID when the checkout uses a reused folder name.
#[must_use]
pub fn parent_thread_for_task(checkout: &Path, task_id: &str) -> String {
    format!("thread:{}", task_session_id(checkout, task_id))
}

impl T3 {
    /// Read the task parent's turn from the held shell.
    ///
    /// # Errors
    /// Returns an error if the shell is unavailable or the parent belongs to another binding.
    pub fn parent_shell(
        &self,
        binding: &Binding,
        provider: &str,
    ) -> Result<ParentShell, HostError> {
        let thread = binding.parent_thread();
        self.rpc.with_shell(|shell| {
            let Some(row) = shell.ok_or(HostError::Uncertain)?.marker(&thread) else {
                return Ok(ParentShell::Missing);
            };
            if !parent_row_matches(&row, binding, provider) {
                return Err(HostError::binding());
            }
            Ok(if !row["deletedAt"].is_null() {
                ParentShell::Deleted
            } else if !row["archivedAt"].is_null() {
                ParentShell::Archived
            } else {
                ParentShell::Listed(ParentTurn::read(&row))
            })
        })
    }

    /// A fresh parent needs the installed Nucleus ACP model.
    ///
    /// # Errors
    /// Returns an error if the provider is unavailable or cannot run that model.
    pub async fn check_parent_provider(&self, provider: &str) -> Result<(), HostError> {
        if !self.rpc.profile_catalog().await?.supports_parent(provider) {
            return Err(HostError::Configuration);
        }
        Ok(())
    }

    /// Find the exact live parent run and node needed by a delegated launch.
    ///
    /// # Errors
    /// Returns an error if a listed parent cannot be read with the configured binding.
    pub async fn live_parent(
        &self,
        binding: &Binding,
        provider: &str,
    ) -> Result<Option<ParentRun>, HostError> {
        let thread = binding.parent_thread();
        let Some(projection) = self
            .read_thread(binding, &thread, ThreadRead::Observation)
            .await?
        else {
            return Ok(None);
        };
        projection.require_parent_provider(provider)?;
        Ok(ParentRun::observe(&projection, thread))
    }
}
