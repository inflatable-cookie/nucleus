//! Host observation and delivery for the isolated Rust task engine.

#![cfg_attr(
    not(test),
    warn(clippy::unwrap_used, clippy::allow_attributes, clippy::unreachable)
)]

macro_rules! host_log {
    ($($arg:tt)*) => {{
        let message = format!($($arg)*).replace(['\r', '\n'], " ");
        if log::log_enabled!(target: "nucleus::serve", log::Level::Warn) {
            log::warn!(target: "nucleus::serve", "{message}");
        } else {
            eprintln!("{} {message}", ::time::OffsetDateTime::now_utc());
        }
    }};
}

mod admission;
mod assignment;
mod catalog;
mod contract;
mod dispatch;
mod inbox;
mod launch;
mod parenting;
mod pass;
mod process;
mod projection;
mod provider_setup;
mod questions;
mod rejection;
mod rpc;
mod run_state;
mod runtime;
#[cfg(test)]
mod t3_tests;
mod task_host;
mod task_row;
mod theme;
mod thread_reads;
mod thread_snapshots;
mod title_shell;
mod traffic;

use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub use assignment::{T3_ASSIGNMENT_LIMIT, assignment_units};
pub use catalog::{ProfileCatalog, ProfileOffer};
pub use contract::{
    HostError, LaunchRequest, ProviderLimit, RunObservation, RunRouting, SendOutcome, StopMode,
    StopProgress, TaskHost,
};
pub use dispatch::{ControlDispatch, ReplayAuthorization, RunDispatch};
pub use inbox::{
    INBOX_THREAD, InboxOperatorMessage, InboxPreviewError, InboxStatus, InboxStep, InboxTarget,
    InboxWrite,
};
pub use launch::{
    Binding, Dispatch, ModelOption, RoleProfile, RunRequest, UnpreparedChild,
    child_origin_instance, launch_binding, launch_diagnostic, launch_provider_instance,
    retained_worker_continuation, unprepared_child,
};
use launch::{Method, Wire, delegated_child, message_id};
use nucleus_core::{Host, Launch, LaunchInputs, RetainedThread, Role, Run, RunState, Task};
pub use parenting::{
    ArchiveWrite, DoneArchive, FrozenParentWrite, ParentDeliveryEvidence, ParentRun,
    ParentSendError, ParentShell, ParentTurn, ParentWrite, PruneOutcome, QuietCheckout,
    RoleLeftover, RoleStop, parent_thread, parent_thread_for_task,
};
/// A link within the same T3 environment as the task thread.
#[must_use]
pub fn thread_link(thread: &str) -> Option<String> {
    (!thread.is_empty()
        && thread
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:%".contains(&byte)))
    .then(|| format!("t3-thread://v1/{thread}"))
}

pub use pass::TrashCensus;
use process::Inventory;
pub use process::ProcessEvidenceFailure;
pub use process::orphans::{OrphanProcess, OrphanScan, verify_orphans};
pub use projection::RunActivity;
use projection::{MissingReceipt, Projection};
pub use provider_setup::{
    NUCLEUS_RUST_PROVIDER, ProviderRegistration, ProviderSetup, ProviderSetupError,
};
pub use questions::{
    NoticeAuthorization, NoticeDispatch, NoticeObservation, NoticeOutcome, NoticeState,
    NoticeTarget, PlannerIdentity,
};
use rejection::{
    LaunchRejection, available, command_failure, command_rejected, defect_named, dispatch_rejected,
    launch_rejection, rejected,
};
pub use rpc::ThreadHint;
use rpc::{CallError, Read, Reply, Rpc, ThreadFence, ThreadReply, closed_row};
use run_state::{
    archive_command, assignment_rejected, clock_ms, current, is_preparing_stalled, missing_receipt,
    queued_continuation, retained_row_matches, role_reply_wait, worker_continuation,
};
use runtime::ServerRuntime;
use serde_json::{Value, json};
pub use task_row::{
    DeliverySnooze, RowChange, RowChildren, RowVisibility, SnoozeRestoration, SnoozeUpdate,
    snooze_deadline,
};
use thread_snapshots::{ShellCustody, ThreadRead, row_activity};
pub use title_shell::TitleTarget;
use tokio::sync::OnceCell;
pub use traffic::HostCalls;

pub const LATE_REPLY_MS: u64 = 10 * 60 * 1000;
/// Maximum time a sent run may remain in T3 `preparing` before it is treated as stalled.
pub const PREPARING_STALL_MS: u64 = 3 * 60 * 1000;
pub const T3_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(15);

pub struct RegisteredProject {
    pub root: String,
    pub title: Option<String>,
    pub default_model_selection: Option<Value>,
    /// T3's canonical `host/owner/name` key for the checkout's origin remote.
    /// Absent until T3 has identified the repository.
    pub origin_key: Option<String>,
}

/// The synchronized shell's answer for one repository checkout.
pub enum RepositoryProject {
    Found(String, RegisteredProject),
    /// T3 holds the folder but hasn't identified its repository yet.
    Unidentified,
    Missing,
}

impl RegisteredProject {
    fn read(row: &Value) -> Option<Self> {
        Some(Self {
            root: row["workspaceRoot"]
                .as_str()
                .filter(|root| !closed_row(row) && !root.is_empty())?
                .into(),
            title: row["title"].as_str().map(str::to_owned),
            default_model_selection: row
                .get("defaultModelSelection")
                .filter(|value| value.is_object())
                .cloned(),
            // A fork's canonical key names its upstream; `origin` then names the origin remote.
            origin_key: row
                .pointer("/repositoryIdentity/origin/canonicalKey")
                .or_else(|| row.pointer("/repositoryIdentity/canonicalKey"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
}

/// A clone shares the connection, shell cache and host traffic accounting.
#[derive(Clone)]
pub struct T3 {
    #[cfg(any(test, feature = "loopback-fixture"))]
    fixture_quiet_processes: bool,
    rpc: Arc<Rpc>,
    runtime_descriptor: Option<PathBuf>,
    /// Run sends which may have started processes, across every pass.
    sends: Arc<AtomicU64>,
}

/// Exact T3 reads share a single bounded process inventory within each pass.
pub struct T3Pass<'a> {
    host: &'a T3,
    evidence: Arc<PassEvidence>,
    scratch: Option<&'a Path>,
    run_roots: [Option<PathBuf>; 2],
    role_threads: [Option<String>; 2],
}

impl std::fmt::Debug for T3 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("T3")
            .field("runtime_descriptor", &self.runtime_descriptor)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for T3Pass<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("T3Pass")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct PassEvidence {
    profiles: OnceCell<Result<Arc<ProfileCatalog>, HostError>>,
    processes: OnceCell<Result<Inventory, HostError>>,
    sent: AtomicBool,
    /// The send count when this evidence was begun.
    sends: u64,
}

#[cfg(test)]
impl T3Pass<'_> {
    pub(crate) fn sent_for_test(&self) -> bool {
        self.evidence.sent.load(Ordering::Acquire)
    }
}

impl T3 {
    /// Observe a reported role's turn from its bound row in the held shell.
    /// A quiet row from before this assignment was sent cannot settle it.
    #[must_use]
    pub fn reported_turn(&self, run: &Run) -> RowChildren {
        let Some(sent) = run.last_send_at_ms() else {
            return RowChildren::Unknown;
        };
        let Ok(wire) = Wire::read(run) else {
            return RowChildren::Unknown;
        };
        let Some(row) = self
            .rpc
            .thread_row(&run.launch().thread)
            .filter(|row| retained_row_matches(&wire, row))
        else {
            return RowChildren::Unknown;
        };
        Self::reported_turn_at(&row, sent)
    }

    fn reported_turn_at(row: &Value, sent: u64) -> RowChildren {
        let time = |field: &str| {
            row[field]
                .as_str()
                .and_then(|at| task_row::timestamp_ms(at).ok())
        };
        match ShellCustody(row).turn_activity() {
            RowChildren::Quiet
                if time("latestRunStartedAt")
                    .zip(time("latestRunCompletedAt").or_else(|| time("settledAt")))
                    .is_some_and(|(start, end)| start >= sent && end >= start) =>
            {
                RowChildren::Quiet
            }
            RowChildren::Active => RowChildren::Active,
            _ => RowChildren::Unknown,
        }
    }

    fn quiet_reported_run(&self, run: &Run, wire: &Wire) -> Option<ThreadFence> {
        let sent = run.last_send_at_ms()?;
        self.rpc.with_shell(|shell| {
            let fence = self.rpc.fence_at(&run.launch().thread, Some(shell?));
            let row = fence.row.as_deref()?;
            (!closed_row(row)
                && retained_row_matches(wire, row)
                && row_activity(row) == RowChildren::Quiet
                && Self::reported_turn_at(row, sent) == RowChildren::Quiet)
                .then_some(fence)
        })
    }

    /// Read a thread title from the synchronized shell snapshot without a host call.
    #[must_use]
    pub fn cached_thread_title(&self, id: &str) -> Option<String> {
        self.rpc
            .thread_row(id)
            .and_then(|row| row["title"].as_str().map(str::to_owned))
            .filter(|title| !title.trim().is_empty())
    }

    /// Check the recorded worker's turn in the synchronized shell for owner acceptance.
    ///
    /// # Errors
    /// Returns the missing evidence or a refusal if the workspace binding changed.
    pub fn report_worker_idle(&self, binding: &Binding, thread: &str) -> Result<bool, HostError> {
        self.rpc.with_shell(|shell| {
            let row = shell
                .ok_or(HostError::ReportObservation(
                    "the shell is not synchronized",
                ))?
                .marker(thread)
                .ok_or(HostError::ReportObservation(
                    "the retained worker is missing from the shell",
                ))?;
            if !row["deletedAt"].is_null()
                || row["projectId"] != binding.project_id
                || row["worktreePath"] != binding.worktree_path
                || row["branch"] != binding.branch
            {
                return Err(HostError::binding());
            }
            match ShellCustody(&row).turn_activity() {
                RowChildren::Active => Ok(false),
                RowChildren::Quiet
                    if row["status"] == "idle"
                        || row["latestRunId"].as_str().is_some_and(|id| !id.is_empty()) =>
                {
                    Ok(true)
                }
                _ => Err(HostError::ReportObservation(
                    "the retained worker's turn or input state is unknown",
                )),
            }
        })
    }

    #[cfg(feature = "loopback-fixture")]
    #[doc(hidden)]
    pub fn fixture_disconnect_shell(&self) {
        self.rpc.clear_shell();
    }

    /// Start serving shell reads from the service's sole live subscription.
    pub fn use_held_shell(&self) {
        self.rpc.use_held_shell();
    }

    /// The next time a transport request may be attempted.
    #[must_use]
    pub fn request_retry_at(&self) -> Option<tokio::time::Instant> {
        self.rpc.retry_at()
    }

    #[must_use]
    pub fn host_calls(&self) -> HostCalls {
        self.rpc.traffic.totals()
    }

    /// Counts native thread reads by the evidence the caller needed.
    #[must_use]
    pub fn thread_read_reasons(&self) -> HostCalls {
        self.rpc.traffic.thread_reads()
    }

    pub async fn wait_for_requests(&self) {
        while let Some(until) = self.request_retry_at() {
            tokio::time::sleep_until(until).await;
        }
    }

    pub async fn count_pass_calls<T>(work: impl Future<Output = T>) -> (T, HostCalls) {
        traffic::measure(work).await
    }

    /// Construct a client for a local version-2 T3 RPC endpoint.
    ///
    /// # Errors
    /// Returns an error for an invalid endpoint or bearer.
    pub fn new(endpoint: &str, bearer: &str) -> Result<Self, HostError> {
        Ok(Self {
            #[cfg(any(test, feature = "loopback-fixture"))]
            fixture_quiet_processes: false,
            rpc: Arc::new(Rpc::new(endpoint, bearer)?),
            runtime_descriptor: None,
            sends: Arc::default(),
        })
    }

    #[must_use]
    pub fn endpoint(&self) -> &str {
        self.rpc.endpoint().as_str()
    }

    /// Identify the local host session without issuing another host request.
    /// Hosts without a configured descriptor use their endpoint identity.
    #[must_use]
    pub fn runtime_identity(&self) -> Option<String> {
        match self.runtime_descriptor.as_deref() {
            Some(_) => self.described_runtime().map(|server| server.identity()),
            None => Some(self.endpoint().to_owned()),
        }
    }

    fn described_runtime(&self) -> Option<ServerRuntime> {
        ServerRuntime::read(self.runtime_descriptor.as_deref()?, self.rpc.endpoint())
    }

    /// Use the connected T3 server's own runtime descriptor for custody checks.
    #[must_use]
    pub fn with_runtime_descriptor(mut self, path: PathBuf) -> Self {
        self.runtime_descriptor = Some(path);
        self
    }

    #[must_use]
    pub fn pass<'a>(&'a self, scratch: &'a Path) -> T3Pass<'a> {
        #[cfg(any(test, feature = "loopback-fixture"))]
        if self.fixture_quiet_processes {
            return self.fixture_pass();
        }
        T3Pass {
            host: self,
            evidence: Arc::new(PassEvidence {
                sends: self.sends.load(Ordering::Acquire),
                ..PassEvidence::default()
            }),
            scratch: Some(scratch),
            run_roots: [None, None],
            role_threads: [None, None],
        }
    }

    /// Use the quiet process census for passes started inside a loopback service fixture.
    #[cfg(any(test, feature = "loopback-fixture"))]
    #[must_use]
    pub fn with_quiet_fixture_processes(mut self) -> Self {
        self.fixture_quiet_processes = true;
        self
    }

    /// Read actual processes when a loopback fixture is testing process custody.
    #[cfg(feature = "loopback-fixture")]
    #[must_use]
    pub fn with_native_fixture_processes(mut self) -> Self {
        self.fixture_quiet_processes = false;
        self
    }

    /// Use the same quiet fixture census for trash housekeeping as for task passes.
    #[cfg(feature = "loopback-fixture")]
    #[must_use]
    pub fn fixture_trash_census(&self) -> Option<TrashCensus> {
        self.fixture_quiet_processes
            .then(|| TrashCensus(Inventory::quiet_fixture()))
    }

    /// Drop the cached RPC socket so the next request opens a new connection.
    #[cfg(any(test, feature = "loopback-fixture"))]
    #[doc(hidden)]
    pub fn fixture_disconnect(&self) {
        self.rpc.socket_clear_for_test();
    }

    /// Give a loopback RPC fixture a known process census.
    #[cfg(any(test, feature = "loopback-fixture"))]
    #[must_use]
    pub fn fixture_pass(&self) -> T3Pass<'_> {
        T3Pass {
            host: self,
            evidence: Arc::new(PassEvidence {
                processes: OnceCell::new_with(Some(Ok(Inventory::quiet_fixture()))),
                ..PassEvidence::default()
            }),
            scratch: None,
            run_roots: [None, None],
            role_threads: [None, None],
        }
    }

    /// Stream thread change hints over a socket independent of exact reads.
    /// A successful return means the synchronized stream reached planned rotation.
    /// # Errors
    /// Returns an error on disconnect or if the listener missed a hint.
    pub async fn watch_threads(
        &self,
        hints: &tokio::sync::mpsc::Sender<ThreadHint>,
        _title_provider: Option<&str>,
        inbox_thread: Option<&str>,
    ) -> Result<(), HostError> {
        let result = self
            .rpc
            .watch_threads(hints, inbox_thread)
            .await
            .inspect_err(|error| {
                self.rpc
                    .stream_failed("orchestration.subscribeShell", *error);
            });
        self.rpc.clear_shell();
        result
    }

    /// Follow the environment's theme settings and published themes. The
    /// cached value stays while the stream reconnects.
    /// # Errors
    /// Returns an error on disconnect or a malformed stream.
    pub async fn watch_theme(
        &self,
        theme: &tokio::sync::watch::Sender<Option<Value>>,
    ) -> Result<(), HostError> {
        let outcome = self.rpc.watch_theme(theme).await;
        self.rpc.invalidate_catalog();
        outcome.inspect_err(|error| {
            self.rpc.stream_failed("subscribeServerConfig", *error);
        })
    }

    /// Resolve an observed provider instance from the current cached catalog.
    #[must_use]
    pub fn cached_provider_family(
        &self,
        instance: &str,
    ) -> Option<nucleus_core::profiles::Provider> {
        self.rpc.cached_provider_family(instance)
    }

    /// Read the current launch catalog from the cache without calling the host.
    #[must_use]
    pub fn cached_profile_catalog(&self) -> Option<std::sync::Arc<ProfileCatalog>> {
        self.rpc.cached_profile_catalog()
    }

    /// Read the board-safe projection of the cached provider catalog.
    #[must_use]
    pub fn board_catalog(&self) -> Value {
        self.rpc.board_catalog()
    }

    /// Subscribe to changes in the cached provider catalog.
    #[must_use]
    pub fn catalog_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.rpc.catalog_changes()
    }

    /// Verify that the selected project is active at the expected local root.
    /// This configuration read is independent of cycle observations.
    ///
    /// # Errors
    /// Returns an error when the project or snapshot cannot be verified.
    pub async fn check_project(&self, id: &str, root: &str) -> Result<(), HostError> {
        if self.registered_project(id).await?.root != root {
            return Err(HostError::binding());
        }
        Ok(())
    }

    /// Resolve the exact registered local root for an active native project.
    ///
    /// # Errors
    /// Returns an error when the project or snapshot cannot be verified.
    pub async fn registered_project(&self, id: &str) -> Result<RegisteredProject, HostError> {
        if self.projects_synchronized() {
            return self.cached_project(id);
        }
        let snapshot = self.rpc.shell(json!({"requestCompletionMarker": true, "omitIdleSubagents": true, "omitOlderSettled": true})).await?;
        let projects = snapshot
            .pointer("/snapshot/projects")
            .and_then(Value::as_array)
            .ok_or(HostError::Protocol)?;
        let mut matched = projects.iter().filter(|project| project["id"] == id);
        let project = matched
            .next()
            .and_then(RegisteredProject::read)
            .ok_or(HostError::binding())?;
        if matched.next().is_some() {
            return Err(HostError::binding());
        }
        Ok(project)
    }

    /// Find the active project holding a repository checkout, falling back to a direct
    /// shell read when the background shell stream is not yet synchronized.
    ///
    /// # Errors
    /// Returns an error when T3 is unavailable or returns an invalid snapshot.
    pub async fn repository_project(
        &self,
        origin: &str,
        root: &Path,
    ) -> Result<RepositoryProject, HostError> {
        if self.projects_synchronized() {
            return self.cached_repository_project(origin, root);
        }
        let snapshot = self
            .rpc
            .shell(json!({
                "requestCompletionMarker": true,
                "omitIdleSubagents": true,
                "omitOlderSettled": true
            }))
            .await?;
        let projects = snapshot
            .pointer("/snapshot/projects")
            .and_then(Value::as_array)
            .ok_or(HostError::Protocol)?;
        let key = format!("github.com/{origin}");
        let mut unidentified = false;
        for row in projects {
            let Some(project) =
                RegisteredProject::read(row).filter(|project| Path::new(&project.root) == root)
            else {
                continue;
            };
            let Some(id) = row["id"].as_str() else {
                continue;
            };
            match &project.origin_key {
                Some(found) if found.eq_ignore_ascii_case(&key) => {
                    return Ok(RepositoryProject::Found(id.to_owned(), project));
                }
                Some(_) => {}
                None => unidentified = true,
            }
        }
        Ok(if unidentified {
            RepositoryProject::Unidentified
        } else {
            RepositoryProject::Missing
        })
    }
}
