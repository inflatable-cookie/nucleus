//! The host contract: errors, observations, outcomes and the `TaskHost` trait.

use std::{
    future::Future,
    path::{Path, PathBuf},
};

use nucleus_core::{Host, LaunchInputs, Run};

use super::{
    Binding, ControlDispatch, Launch, OrphanProcess, OrphanScan, ParentRun, ProcessEvidenceFailure,
    ProfileCatalog, ReplayAuthorization, RoleProfile, RunActivity, RunDispatch, SnoozeUpdate,
};

pub struct LaunchRequest<'a> {
    pub binding: Binding,
    pub parent: Option<ParentRun>,
    pub reuse_parent: bool,
    pub batch_shard: bool,
    pub via: &'a Launch,
    pub profile: &'a RoleProfile,
    pub title: String,
    pub instance: &'a str,
    pub started_at: u64,
    pub text: String,
}

impl std::fmt::Debug for LaunchRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchRequest")
            .field("title", &self.title)
            .field("instance", &self.instance)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum HostError {
    #[error("the host endpoint, credential or role profile is invalid")]
    Configuration,
    #[error("T3 rejected the configured credential")]
    Authentication,
    #[error("the host could not be reached")]
    Unavailable,
    #[error("the host read or mutation timed out")]
    Timeout,
    #[error("the host deferred requests until {until:?}")]
    Deferred { until: tokio::time::Instant },
    #[error("waiting for T3 to confirm the role assignment")]
    RoleReplyPending { until: tokio::time::Instant },
    #[error("the host reply could not be confirmed")]
    Protocol,
    #[error("the host thread does not match the configured project and checkout ({0})")]
    Binding(&'static std::panic::Location<'static>),
    #[error("T3 task thread binding changed ({0})")]
    ParentBinding(&'static str),
    #[error("T3 could not confirm the task turn ({0})")]
    ParentObservation(&'static str),
    #[error(
        "T3 could not confirm the task turn (the held shell does not show an idle task thread)"
    )]
    ParentThreadBusy,
    #[error("T3 could not confirm the task turn (the held shell is behind the thread snapshot)")]
    ParentShellBehind,
    #[error("the current task state no longer authorizes the parent send")]
    ParentNotAuthorized,
    #[error("T3 cannot confirm report completion: {0}")]
    ReportObservation(&'static str),
    #[error("the retained role thread binding changed before the send")]
    RetainedBindingChanged,
    #[error("the T3 thread fence changed before the command was sent")]
    ControlThreadChanged,
    #[error("the host observation or mutation outcome is unknown")]
    Uncertain,
    #[error("the host write was withheld before sending")]
    Withheld,
    #[error("T3 rejected the pinned parent hold")]
    ParentHoldRejected,
    #[error(
        "the retained thread read returned no thread while the held shell still listed it (held revision {revision:?})"
    )]
    HeldThreadMissing { revision: Option<u64> },
    #[error("the held shell could not confirm all recorded role children are quiet")]
    RowChildBusy,
    #[error("the local process census could not confirm workspace custody: {0}")]
    ProcessCoverage(ProcessEvidenceFailure),
    #[error("the frozen assignment exceeds T3's 120,000-character input limit")]
    AssignmentLimit,
    #[error("a process still occupies the task checkout or run scratch directory")]
    WorkspaceBusy,
}

impl HostError {
    /// Constructs a binding error tagged with the caller's source location.
    #[track_caller]
    #[must_use]
    pub const fn binding() -> Self {
        Self::Binding(std::panic::Location::caller())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    Sent,
    /// T3 returned a durable rejection for this exact native command ID.
    Rejected,
    /// The failure happened before any bytes were written to T3.
    NotSent(HostError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopProgress {
    Waiting,
    Write(ControlDispatch),
    /// The revoked run is still stuck in `preparing` past the startup bound.
    PreparingStalled(ControlDispatch),
    /// No matching delivery was visible after the late-reply window. Persist a
    /// new send timestamp before replaying the reserved wire, then stop again.
    ReplayDue,
    Settled(Host),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopMode {
    Reconcile { archive: bool },
    Cancel,
}

/// Decision evidence and optional presentation from the same exact native read.
#[derive(Debug)]
pub struct RunObservation {
    pub host: Host,
    pub activity: Option<RunActivity>,
    /// Last update of the exact run’s thread, when the host can prove it.
    pub progress_at_ms: Option<u64>,
    pub provider_limit: Option<ProviderLimit>,
    pub routing: Option<RunRouting>,
}

/// Provider and model recorded on the exact native run after it started.
#[derive(Debug, PartialEq, Eq)]
pub struct RunRouting {
    pub provider: String,
    pub model: String,
}

/// Terminal usage-limit evidence for the exact native run.
#[derive(Debug, PartialEq, Eq)]
pub struct ProviderLimit {
    pub instance: String,
    pub ended_at_ms: u64,
    pub reset_at_ms: Option<u64>,
}

/// The service serializes commands and effects for each task and persists
/// the authorized send marker immediately before using it on the wire.
pub trait TaskHost: Send + Sync {
    fn profile_catalog(&self) -> impl Future<Output = Result<&ProfileCatalog, HostError>> + Send;

    /// Prepare the host's immutable launch inputs and native identity.
    /// # Errors
    /// Returns an error when the launch is unsupported or cannot be encoded.
    fn prepare_launch(&self, request: LaunchRequest<'_>) -> Result<LaunchInputs, HostError>;

    /// Identify checkout-owned orphan trees for a terminal task, and the shared
    /// services that only inherited its cwd.
    /// # Errors
    /// Missing host identity or process evidence prevents cleanup.
    fn terminal_orphans(
        &self,
        checkout: &Path,
        scratch: &Path,
    ) -> impl Future<Output = Result<OrphanScan, HostError>> + Send;

    /// Identify helpers a provider app-server left in a terminal task's checkout
    /// (the first root) or run scratch. The caller proves every role has ended.
    /// # Errors
    /// Missing process or checkout evidence prevents cleanup.
    fn terminal_helpers(
        &self,
        roots: &[PathBuf],
        scratch: &Path,
    ) -> impl Future<Output = Result<Vec<OrphanProcess>, HostError>> + Send;

    fn observe_retained_role(
        &self,
        binding: &Binding,
        thread: &str,
    ) -> impl Future<Output = Result<Host, HostError>> + Send;

    fn observe_run(
        &self,
        run: &Run,
        now_ms: u64,
    ) -> impl Future<Output = Result<RunObservation, HostError>> + Send;

    fn authorize_send(
        &self,
        run: &Run,
    ) -> impl Future<Output = Result<ReplayAuthorization, HostError>> + Send;

    /// `ready` is awaited before the send check, and its value is held while the
    /// check records the operator's snooze.
    fn send<L: Send>(
        &self,
        dispatch: RunDispatch,
        ready: impl Future<Output = L> + Send,
        record_snooze: impl FnMut(SnoozeUpdate) -> Result<(), HostError> + Send,
    ) -> impl Future<Output = Result<SendOutcome, HostError>> + Send;

    fn write_control(
        &self,
        dispatch: ControlDispatch,
    ) -> impl Future<Output = Result<(), HostError>> + Send;

    /// Observe the revoked run and propose any native write for the service to
    /// authorize. Cancellation only stops or settles delivery already made.
    fn stop(
        &self,
        run: &Run,
        expected: &Binding,
        now_ms: u64,
        mode: StopMode,
    ) -> impl Future<Output = Result<StopProgress, HostError>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_error_display_includes_caller_location() {
        let line = line!() + 1;
        let error = HostError::binding();
        let display = error.to_string();
        assert!(
            display.contains(&format!("{}:{line}:", file!())),
            "unexpected binding display: {display}"
        );
    }
}
