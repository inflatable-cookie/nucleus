//! Service entry points for the isolated Rust task engine.

macro_rules! service_log {
    ($($arg:tt)*) => {
        crate::diagnostics::line(format_args!($($arg)*))
    };
}

mod acp;
mod allowance;
mod attention;
mod background_work;
mod batch;
mod checkout_cleanup;
mod checkout_io;
mod checkout_update;
mod dependencies;
mod diagnostics;
mod done;
mod enrollment;
pub mod github_accounts;
mod inbox;
mod lane_wake;
pub mod mcp;
mod milestone;
mod native_inbox;
mod numbers;
mod pass;
mod planner_action;
mod planner_launch;
mod planning;
mod presentation;
mod profiles;
mod project;
mod project_archive;
mod prompt;
mod question;
mod report_only;
mod review_publication;
pub use review_publication::PublicationError;
mod schedule;
mod scratch;
mod stage_report;
mod task_rows;
mod tell;
#[cfg(test)]
mod tests;
mod ticket;
mod titles;
mod volume;
mod web;

pub use background_work::{ActiveOperation, BackgroundWork};

use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use diagnostics::StateMutex;
use longhorn_redact::{RedactionRules, Redactor};
use nucleus_core::{
    Action, Authority, Command, CommandError, Forge, Observation, Observed, OperatorDecline, Phase,
    QueuePriority, Report, ReportAcceptance, Role, Task, WaitReason, Workspace,
    profiles::{SlotBlock, Slots},
};
use nucleus_forge::{Branches, ForgeError, GitHub};
use nucleus_hosts::{HostCalls, HostError, RunActivity, T3, T3_RETRY_DELAY, ThreadHint};
use nucleus_store::{
    CheckoutCleanup, CheckoutObject, DispatchMode, EngineStorage, Event, EventDraft, LockedProfile,
    MERGE_RETRY_AUTHORIZED, MergeAttempts, SettingsFile, StorageDirectory, StorageError, Store,
    StoreError, TaskRow,
};
use nucleus_work::{Checkout, WorkError, Worktrees, checkout_path};
use schedule::{DueTask, PASS_BATCH, Priority, Schedule};
use tokio::{
    sync::{Mutex, Notify, OwnedMutexGuard, RwLock, broadcast, mpsc, watch},
    task::JoinSet,
    time::Instant,
};

pub use dependencies::{
    DependencyCommand, DependencyEdits, DependencyFact, DependencyState, DependencyStatus,
    PrerequisiteWaitView,
};
pub use native_inbox::native_inbox_directory;
pub use ticket::ReportTicket;
use web::ControllerScope;
pub use web::mcp_tokens::{McpActor, authenticate_mcp_token};
pub use web::{
    Controller, router, router_with_board, router_with_board_and_t3_callers, router_with_t3_callers,
};

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("{0}")]
    ArchiveEvidence(String),
    /// A checkout stays until its changes, publication, roles or Dispatch move.
    #[error("{0}")]
    CheckoutRetained(String),
    #[error("{0}")]
    CheckoutUnproved(&'static str),
    #[error("Explain what happened to the files and supply a location for retained work.")]
    CheckoutDispositionInput,
    #[error("The checkout cleanup obligation is already settled. Read it before retrying.")]
    CheckoutCleanupSettled,
    #[error("T3 has yet to show that all task threads are idle")]
    CloseoutQuiet,
    #[error(
        "Thread {0} still shows background work after Nucleus stopped it. Check the process, then use `move done`"
    )]
    CloseoutLeftover(String),
    #[error("T3 parent message was not sent: {reason}")]
    ParentNotSent {
        reason: String,
        retry_at: Option<Instant>,
    },
    #[error("T3 parent delivery pending: {source}")]
    ParentRetry { source: HostError, until: Instant },
    #[error("{0}. Check the T3 task thread, then use Recheck.")]
    ParentDeliveryBlocked(String),
    #[error(
        "{0}. Restore the task's registered T3 project and checkout binding, then use Recheck."
    )]
    ParentBindingBlocked(String),
    #[error("The T3 task turn ended in under a second. The next hold is scheduled automatically.")]
    ParentHoldBackoff { until: Instant },
    #[error("run scratch is already reserved for another run")]
    RunScratchConflict,
    #[error("waiting for T3 to discover the registered repository checkout")]
    DeferredRepositoryBinding,
    #[error("the task is outside this engine's configured project")]
    Project,
    #[error("The task changed or has no mechanical wait to recheck. Read Next again.")]
    RecheckUnavailable,
    #[error("promote and demote apply only to queued or capacity-waiting tasks")]
    QueuePriorityUnavailable,
    #[error("The brief changed. Reopen Amend to edit the latest version.")]
    BriefConflict,
    #[error("name a project to run this command, using its ID, name or repository")]
    ProjectRequired,
    #[error("{0}")]
    PlannerEnrollmentRefused(&'static str),
    #[error("{0}")]
    PlannerEnrollmentUnavailable(&'static str),
    #[error("task was not found")]
    Missing,
    #[error("task reference was not found")]
    TaskReferenceMissing,
    #[error("task reference is ambiguous. Use owner/repo#N.")]
    TaskReferenceAmbiguous,
    #[error("bare task numbers require a project with exactly one repository. Use repo#N.")]
    TaskReferenceNeedsRepository,
    #[error("{0}")]
    ReportInput(String),
    #[error("report completion is waiting for a verified idle worker")]
    ReportWorkerBusy,
    #[error("the report task branch has an open pull request")]
    ReportOpenPullRequest,
    #[error("the report checkout is preserved: {0}")]
    ReportCheckout(&'static str),
    #[error("only the task's planner or the operator can mark it done")]
    DoneAuthority,
    #[error("the task has an open pull request")]
    DoneOpenPullRequest,
    #[error("the task has a merged pull request awaiting normal closeout")]
    DoneMergedPullRequest,
    #[error("the pushed task branch has commits outside its base")]
    DoneBranchAhead,
    #[error("could not confirm the task has no code to merge before the command deadline")]
    DoneEvidenceTimeout,
    #[error("{0}")]
    DependencyInput(String),
    #[error("{0}")]
    DependencyEdit(&'static str),
    #[error("task input is invalid")]
    Input,
    #[error("Could not verify the pull request base. {0}.")]
    ReviewBase(#[source] ForgeError),
    #[error("{0}")]
    AuthorDeclaration(&'static str),
    #[error("queue.complexity is required: very_low, low, medium, high or very_high")]
    ComplexityRequired,
    #[error("brief is {bytes} UTF-8 bytes and exceeds the {MAX_BRIEF_BYTES}-byte limit")]
    BriefTooLarge { bytes: usize },
    #[error("{0}")]
    BriefPolicy(#[from] nucleus_core::profiles::BriefPolicyError),
    #[error("tell requires project recipients and between 1 and 4000 characters of text")]
    TellInput,
    #[error("the destination is outside this worker run's brief authorization")]
    WorkerNoticeDenied,
    #[error("This reply route is unavailable. Nothing was sent.")]
    TellReply,
    #[error("watching a task requires a verified planner thread or active run ticket")]
    WatchAgentRequired,
    #[error(
        "the task is not an earlier phase in this run's lane runway or a recorded prerequisite"
    )]
    StageReportScope,
    #[error("the task has no delivered report")]
    StageReportUndelivered,
    #[error("no project named {0}. Use a registered project ID, name or repository.")]
    TellUnknownProject(String),
    #[error("no project named {selector}; repository {repository} belongs to project {project}")]
    RepositoryOwner {
        selector: String,
        repository: String,
        project: String,
    },
    #[error(
        "repository {repository} has no verified T3 checkout in project {project}. Check that T3 has an active project at the registered checkout with the matching GitHub origin."
    )]
    UnboundCheckout {
        repository: String,
        project: String,
        planner: bool,
    },
    #[error("project {0:?} has no registered repository. Register a repository in Projects first.")]
    AdmissionNoRepository(String),
    #[error("choose a repository in project {0:?} with --repository OWNER/REPO")]
    AdmissionRepositoryRequired(String),
    #[error(
        "the checkout for {repository} could not be verified. Check the registered path, fetch and push origin, and branch {base}."
    )]
    AdmissionGitCheckout { repository: String, base: String },
    #[error("project name {0:?} is ambiguous. Use its project ID.")]
    TellAmbiguousProject(String),
    #[error("project {0:?} is archived")]
    TellArchivedProject(String),
    #[error(
        "archiving or restoring a project by command requires a verified planner thread; the operator uses the board or Settings → Projects"
    )]
    ProjectArchivePlanner,
    #[error("a project archive or restore needs a reason of 1 to 4000 characters")]
    ProjectArchiveReason,
    #[error("this command requires a verified planner thread attached to an active project")]
    PlannerActionAuthority,
    #[error("a planner action needs a reason of 1 to 4000 characters")]
    PlannerActionReason,
    #[error("The estimated pause changed. Refresh Profiles.")]
    FallbackPauseChanged,
    #[error(
        "The change was saved, but its audit outcome could not be recorded. Run planner.actions before retrying."
    )]
    PlannerActionUnrecorded(#[source] nucleus_store::StoreError),
    #[error(
        "The change was saved, but Stop has not reached every run. Nucleus keeps retrying. Repeat the command to check it."
    )]
    PlannerActionIncomplete(#[source] nucleus_store::StoreError),
    #[error("amendment does not change or remove the operator-owned merge hold; use nucleus amend")]
    MergeHoldUnchanged,
    #[error("answering an operator decision requires the operator binding")]
    DecisionOperator,
    #[error("The question has not been delivered to a planner. Read Next after delivery.")]
    QuestionUnassigned,
    #[error("GitHub did not verify the PR head before the command deadline. Retry the command.")]
    CommandForgeTimeout,
    #[error(
        "GitHub did not confirm the PR head required by this command. Read Next before retrying."
    )]
    CommandHeadUnconfirmed,
    #[error("the caller is no longer the responsible planner for this task")]
    PlannerAuthorityRefused,
    #[error("a task effect is still in progress. Retry shortly.")]
    EffectInProgress,
    #[error("the callback configuration or ticket is invalid")]
    Ticket,
    #[error("the ACP binding could not be saved")]
    AcpBinding,
    #[error(transparent)]
    Profile(#[from] nucleus_core::profiles::ProfileLaunchError),
    #[error("{detail}")]
    ProfileRefused {
        reason: WaitReason,
        label: String,
        detail: String,
    },
    #[error("project dispatch requires a configured Profiles domain")]
    ProfileConfiguration,
    #[error("set NUCLEUS_RUST_NATIVE_INBOX to 0 or 1")]
    InboxConfiguration,
    #[error("the Rust Inbox is unavailable")]
    InboxUnavailable { until: Instant },
    #[error("answer this operator question in the pinned Inbox")]
    AnswerInInbox,
    #[error("authentication failed")]
    AcpUnauthorized,
    #[error("local I/O failed")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Core(#[from] nucleus_core::CommandError),
    #[error(transparent)]
    Settings(#[from] StorageError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Workspace(#[from] WorkError),
    #[error(transparent)]
    Host(#[from] HostError),
    #[error(transparent)]
    Forge(#[from] ForgeError),
    #[error(transparent)]
    ReviewPublication(#[from] PublicationError),
    #[error("review transition deferred")]
    ReviewTransitionDeferred { until: SystemTime },
}

pub struct Service {
    storage: EngineStorage,
    volume: volume::WorkVolume,
    git: project::LocalGit,
    settings: SettingsFile,
    acp_provider: String,
    host: T3,
    forge: GitHub,
    pub(crate) github_accounts: Arc<github_accounts::GitHubAccounts>,
    _github_account_lifetime: github_accounts::AccountLifetime,
    native_inbox: Option<Arc<native_inbox::NativeInbox>>,
    board: std::sync::OnceLock<web::Board>,
    callback: SocketAddr,
    report_command: PathBuf,
    state: Arc<StateMutex>,
    /// Held shared only from a project check to the write it admits, never
    /// across checkout work: a waiting writer holds back every later reader.
    project_writes: Arc<RwLock<()>>,
    /// Tasks whose checkout is being allocated. Each counts toward its
    /// project's workspace budget before its directory exists.
    allocations: schedule::Claims,
    checkout_io: Arc<checkout_io::CheckoutIo>,
    merges: checkout_update::Merges,
    watch_lock: Mutex<()>,
    changes: broadcast::Sender<TaskChange>,
    project_changes: watch::Sender<()>,
    settings_changes: watch::Sender<()>,
    storage_changes: watch::Sender<()>,
    decision_changes: watch::Sender<()>,
    profile_usage_changes: watch::Sender<()>,
    planning_changes: watch::Sender<()>,
    /// The environment's board theme inputs, cached from the host's config stream.
    theme: watch::Sender<Option<serde_json::Value>>,
    wake: Arc<Notify>,
    /// Scheduler wait counts, read by tests to see that every pass has parked.
    #[cfg(test)]
    waits: schedule::WaitCounts,
    title_wake: Arc<Notify>,
    enrollment_git: Arc<tokio::sync::Semaphore>,
    /// Report saved settings edits as not confirmed durable.
    #[cfg(test)]
    unconfirmed_settings_saves: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    prune_test_gate: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    prune_ready: Notify,
    #[cfg(test)]
    prune_continue: Notify,
    #[cfg(test)]
    prune_busy: Notify,
    trash_wake: Notify,
    test_temp_failures: Arc<std::sync::Mutex<scratch::FailureLog>>,
    #[cfg(test)]
    trash_now: AtomicU64,
    #[cfg(test)]
    trash_sweeps: AtomicU64,
    #[cfg(test)]
    trash_skips: AtomicU64,
    #[cfg(test)]
    trash_swept: Notify,
    #[cfg(test)]
    trash_retry_wakes: AtomicU64,
    backup_failed: std::sync::atomic::AtomicBool,
    tell_wake: Arc<Notify>,
    #[cfg(test)]
    visibility_time: AtomicU64,
    #[cfg(test)]
    merge_time: AtomicU64,
    forge_until: AtomicU64,
    forge_retry_secs: AtomicU64,
    // Keep the exclusive OS lock for the service lifetime.
    profile_lock: Arc<OwnedFd>,
}

#[derive(Clone, PartialEq, Eq)]
struct TaskWait {
    reason: Option<WaitReason>,
    since: Instant,
    timed: bool,
    detail: Option<WaitDetail>,
}

#[derive(Clone, PartialEq, Eq)]
enum WaitDetail {
    BeforeSend(Option<&'static str>),
    ConfirmingDelivery(&'static str),
    Observation(&'static str),
    Blocked(String),
    Profile {
        label: String,
        detail: String,
    },
    /// The slot pool and counts shown on the board and in Next.
    SlotCap(String),
    Archive(String),
    Prerequisites(Vec<String>),
}

struct State {
    store: Store,
    allowance_clock: allowance::Clock,
    settings: web::RuntimeSettings,
    /// A saved Stop has yet to wake every run in this process.
    stop_owed: bool,
    schedule: Schedule,
    last_pass_calls: HostCalls,
    scheduler_error: Option<&'static str>,
    archive_shell_retry: bool,
    fences: BTreeMap<String, Arc<Mutex<()>>>,
    waits: BTreeMap<String, TaskWait>,
    role_observations: BTreeMap<String, (String, nucleus_core::RunState)>,
    quiet_roles: BTreeMap<String, String>,
    capacity_waiters: schedule::CapacityWaiters,
    /// In-memory dispatch slot reservations for tasks admitted to launch before
    /// their first durable send timestamp commits.
    slot_reservations: BTreeMap<String, SlotReservation>,
    group_waits: BTreeMap<String, profiles::GroupPause>,
    observed_forge: BTreeMap<String, (i64, Forge)>,
    forge_requested: BTreeSet<String>,
    activity: BTreeMap<String, presentation::ActivityAt>,
    planner_authority_epoch: u64,
    enrollment_cache: enrollment::EnrollmentCache,
    enrolled_planners: BTreeMap<String, enrollment::EnrolledPlanner>,
    planner_notice_waiters: BTreeSet<String>,
    thread_tasks: BTreeMap<String, BTreeMap<String, TrackedThread>>,
    title_candidates: BTreeMap<String, titles::TitleCandidate>,
    /// The held call last logged for each task, by when that call began.
    held_calls: BTreeMap<String, std::time::Instant>,
    /// Most recent dispatch `(timestamp_ms, dispatch_seq)` per lowercase repository origin.
    last_dispatched: BTreeMap<String, (u64, u64)>,
    dispatch_seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SlotReservation {
    repository: String,
    weight: nucleus_core::profiles::TaskWeight,
}

#[derive(Default)]
struct TrackedThread {
    seen: Option<ThreadHint>,
    role: bool,
    due: bool,
}

/// One authenticated command, rechecked under each fence it takes.
struct CommandCall<'a> {
    id: &'a str,
    parent: Option<&'a str>,
    automatic_shard: bool,
    authority: &'a Authority,
    command: Command,
    brief_version: Option<u64>,
    session: Option<&'a acp::WriteAccess>,
    scope: &'a ControllerScope,
}

/// What a command reads from GitHub while its task fence is free.
enum Proof {
    /// The PR head, with the merge record as it stood before the read.
    Head(Option<MergeAttempts>, Observed<Forge>),
    /// No open PR on the report task's branch.
    NoOpenPull(Branches),
}

enum Fenced {
    Committed(TaskRow),
    /// Read this proof for exactly this row, then take the fence again.
    Prove(TaskRow, Proof),
}

enum Preflight {
    Ready,
    NeedsHead,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskChange {
    pub task_id: String,
    pub version: i64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub detail_only: bool,
}

impl ServiceError {
    /// A task held on a write or removal is logged once, not at every retry.
    #[must_use]
    pub const fn is_held_call(&self) -> bool {
        matches!(
            self,
            Self::Workspace(WorkError::Storage(StorageError::CallHeld { .. }))
        )
    }
}

pub struct PassOutcome {
    pub task: String,
    pub result: Result<Action, ServiceError>,
}

/// Deduplicates repeated unchanged scheduler pass errors per task so a wait
/// that cannot progress logs once per state change rather than on every pass.
#[derive(Debug, Default)]
pub struct PassErrorLog {
    tasks: BTreeMap<String, String>,
    pass_error: Option<String>,
}

impl PassErrorLog {
    /// Record one scheduler pass result and return the lines that represent a
    /// new or changed failure.
    pub fn record(&mut self, pass: &Result<Vec<PassOutcome>, ServiceError>) -> Vec<String> {
        let mut lines = Vec::new();
        match pass {
            Ok(outcomes) => {
                self.pass_error = None;
                for outcome in outcomes {
                    match &outcome.result {
                        Err(error) if !error.is_held_call() => {
                            let message = error.to_string();
                            if self
                                .tasks
                                .get(&outcome.task)
                                .is_none_or(|previous| previous != &message)
                            {
                                lines.push(format!("{}: {message}", outcome.task));
                                self.tasks.insert(outcome.task.clone(), message);
                            }
                        }
                        Ok(_) | Err(_) => {
                            self.tasks.remove(&outcome.task);
                        }
                    }
                }
            }
            Err(error) => {
                let message = error.to_string();
                if self.pass_error.as_deref() != Some(message.as_str()) {
                    lines.push(message.clone());
                    self.pass_error = Some(message);
                }
            }
        }
        lines
    }
}

impl Service {
    /// Use the daemon's activity tracker for work the service starts.
    #[must_use]
    pub fn with_background_work(mut self, work: BackgroundWork) -> Self {
        self.volume.background = work;
        self
    }

    /// Open one service for the repositories registered in Projects settings.
    ///
    /// # Errors
    /// Returns an error if service configuration or storage is invalid.
    #[expect(
        clippy::too_many_lines,
        reason = "one constructor initializes every service field"
    )]
    pub fn open_projects(
        profile: LockedProfile,
        acp_provider: String,
        host: T3,
        forge: GitHub,
        callback: SocketAddr,
        report_command: PathBuf,
    ) -> Result<Self, ServiceError> {
        if acp_provider.trim().is_empty() || acp_provider.trim() != acp_provider {
            return Err(ServiceError::Project);
        }
        let (settings, mut storage, lock) = profile.into_storage()?;
        #[cfg(not(test))]
        storage.pin_roots()?;
        #[cfg(test)]
        storage.pin_fixture_roots()?;
        storage.builds().ensure()?;
        storage.log().ensure()?;
        let git = project::LocalGit(storage.scratch().path().into());
        if !callback.ip().is_loopback()
            || callback.port() == 0
            || !report_command.is_absolute()
            || !report_command.is_file()
        {
            return Err(ServiceError::Ticket);
        }
        let mut runtime_settings = web::RuntimeSettings::open(&settings)?;
        let mut store = Store::open(&storage)?;
        if runtime_settings
            .projects
            .as_ref()
            .is_some_and(nucleus_store::Projects::has_pending_removals)
        {
            runtime_settings.projects = Some(store.clean_removed_projects(&settings)?.value);
        }
        native_inbox::supersede_obsolete_decisions(&mut store, &runtime_settings)?;
        let allowance_clock = allowance::Clock::new(store.allowance_elapsed()?);
        let dispatch_seed = store.latest_dispatches_by_repository()?;
        // A stored Stop owes its runs a wake in every new process, whoever saved it.
        let stop_owed = runtime_settings
            .dispatch
            .as_ref()
            .is_some_and(|dispatch| dispatch.mode == DispatchMode::Stopped);
        host.use_held_shell();
        let github_accounts = Arc::new(github_accounts::GitHubAccounts::new(settings.clone()));
        let wake = Arc::new(Notify::new());
        Ok(Self {
            storage,
            volume: volume::WorkVolume::new(Arc::clone(&wake)),
            git,
            settings,
            acp_provider,
            host,
            forge,
            _github_account_lifetime: github_accounts.lifetime(),
            github_accounts,
            native_inbox: None,
            board: std::sync::OnceLock::new(),
            callback,
            report_command,
            state: Arc::new(StateMutex::new(State {
                store,
                allowance_clock,
                settings: runtime_settings,
                stop_owed,
                schedule: Schedule::new(),
                last_pass_calls: HostCalls::new(),
                scheduler_error: None,
                archive_shell_retry: false,
                fences: BTreeMap::new(),
                waits: BTreeMap::new(),
                role_observations: BTreeMap::new(),
                quiet_roles: BTreeMap::new(),
                capacity_waiters: BTreeSet::new(),
                slot_reservations: BTreeMap::new(),
                group_waits: BTreeMap::new(),
                observed_forge: BTreeMap::new(),
                forge_requested: BTreeSet::new(),
                activity: BTreeMap::new(),
                planner_authority_epoch: 0,
                enrollment_cache: enrollment::EnrollmentCache::default(),
                enrolled_planners: BTreeMap::new(),
                planner_notice_waiters: BTreeSet::new(),
                thread_tasks: BTreeMap::new(),
                title_candidates: BTreeMap::new(),
                held_calls: BTreeMap::new(),
                last_dispatched: dispatch_seed.repositories,
                dispatch_seq: dispatch_seed.max_event_sequence,
            })),
            project_writes: Arc::default(),
            allocations: schedule::Claims::default(),
            checkout_io: Arc::default(),
            merges: checkout_update::Merges::default(),
            watch_lock: Mutex::new(()),
            changes: broadcast::Sender::new(64),
            project_changes: watch::Sender::new(()),
            settings_changes: watch::channel(()).0,
            storage_changes: watch::channel(()).0,
            decision_changes: watch::channel(()).0,
            profile_usage_changes: watch::channel(()).0,
            planning_changes: watch::channel(()).0,
            theme: watch::channel(None).0,
            wake,
            #[cfg(test)]
            waits: schedule::WaitCounts::default(),
            title_wake: Arc::default(),
            enrollment_git: Arc::new(tokio::sync::Semaphore::new(
                enrollment::DISCOVERY_CONCURRENCY,
            )),
            #[cfg(test)]
            unconfirmed_settings_saves: std::sync::atomic::AtomicBool::default(),
            #[cfg(test)]
            prune_test_gate: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            prune_ready: Notify::new(),
            #[cfg(test)]
            prune_continue: Notify::new(),
            #[cfg(test)]
            prune_busy: Notify::new(),
            trash_wake: Notify::new(),
            test_temp_failures: Arc::new(std::sync::Mutex::new(scratch::FailureLog::default())),
            #[cfg(test)]
            trash_now: AtomicU64::new(0),
            #[cfg(test)]
            trash_sweeps: AtomicU64::new(0),
            #[cfg(test)]
            trash_skips: AtomicU64::new(0),
            #[cfg(test)]
            trash_swept: Notify::new(),
            #[cfg(test)]
            trash_retry_wakes: AtomicU64::new(0),
            backup_failed: std::sync::atomic::AtomicBool::default(),
            tell_wake: Arc::default(),
            #[cfg(test)]
            visibility_time: AtomicU64::new(0),
            #[cfg(test)]
            merge_time: AtomicU64::new(0),
            forge_until: AtomicU64::new(0),
            forge_retry_secs: AtomicU64::new(0),
            profile_lock: lock,
        })
    }

    #[cfg(test)]
    async fn admit_in_scope(
        &self,
        repository: Option<&str>,
        id: String,
        reference: String,
        brief: String,
        caller: &Authority,
        scope: &ControllerScope,
    ) -> Result<TaskRow, ServiceError> {
        self.add_planned_task(
            None,
            planning::TaskAdmission {
                id: Some(id),
                reference: Some(reference),
                repository: repository.map(str::to_owned),
                lane: None,
                brief,
                review: None,
                author_declaration: None,
                planning_commit: None,
                manifest: None,
            },
            caller,
            scope,
        )
        .await
    }

    /// Run the scheduler's concurrent passes and report each result. It
    /// returns only if one stops, which no result causes.
    pub async fn run_scheduler(
        self: Arc<Self>,
        report: impl Fn(Result<Vec<PassOutcome>, ServiceError>) + Clone + Send + 'static,
    ) {
        let mut passes = JoinSet::new();
        for _ in 0..schedule::CONCURRENT_PASSES {
            let (service, report) = (Arc::clone(&self), report.clone());
            passes.spawn(async move {
                loop {
                    let pass = service.pass().await;
                    let failed = pass.is_err();
                    report(pass);
                    if failed {
                        tokio::time::sleep(schedule::RETRY).await;
                    }
                }
            });
        }
        passes.join_next().await;
    }

    /// Wait for due scheduler work and process one bounded batch. Passes may
    /// run beside each other; none takes a task another is advancing.
    ///
    /// # Errors
    /// Returns an error if the engine cannot verify its volume or read its rows.
    pub async fn pass(&self) -> Result<Vec<PassOutcome>, ServiceError> {
        let host = self.host.pass(self.storage.scratch().path());
        diagnostics::scheduler(Box::pin(self.pass_with_host(&host))).await
    }

    async fn pass_with_host(
        &self,
        host: &nucleus_hosts::T3Pass<'_>,
    ) -> Result<Vec<PassOutcome>, ServiceError> {
        let (result, calls) = Box::pin(T3::count_pass_calls(self.run_batch(host))).await;
        let mut state = self.state.lock().await;
        state.last_pass_calls = calls;
        state.scheduler_error = result.as_ref().err().map(|error| match error {
            ServiceError::Project => "the task is outside this engine's configured project",
            ServiceError::Settings(_) | ServiceError::Store(_) => {
                "could not read or update scheduler storage"
            }
            _ => "a scheduler pass could not complete",
        });
        result
    }

    async fn run_batch(
        &self,
        host: &nucleus_hosts::T3Pass<'_>,
    ) -> Result<Vec<PassOutcome>, ServiceError> {
        self.storage.database().verify()?;
        let mut selection_failure = None;
        let Some(first) = self.wait_due_task(&mut selection_failure).await? else {
            return Ok(Vec::new());
        };
        let mut first = Some(first);
        let mut results = Vec::with_capacity(PASS_BATCH);
        let mut visited = BTreeSet::new();
        for _ in 0..PASS_BATCH {
            let next = match first.take() {
                Some(first) => Some(first),
                None => self.take_ready(
                    &mut *self.state.lock().await,
                    Instant::now(),
                    &visited,
                    &mut selection_failure,
                ),
            };
            let Some(task) = next else {
                break;
            };
            visited.insert(task.id.clone());
            let advanced = self.run_due_task(&task, host).await;
            if advanced.is_err() {
                self.state.lock().await.schedule.wake(
                    &task.id,
                    Instant::now() + schedule::RETRY,
                    task.priority,
                );
            }
            // Release the task, then let an idle pass see any wake it received.
            drop(task.claim);
            self.wake.notify_one();
            if let Some(result) = advanced? {
                results.push(PassOutcome {
                    task: task.id,
                    result,
                });
            }
        }
        selection_failure.map_or(Ok(results), Err)
    }

    async fn run_due_task(
        &self,
        due: &DueTask,
        host: &nucleus_hosts::T3Pass<'_>,
    ) -> Result<Option<Result<Action, ServiceError>>, ServiceError> {
        let DueTask { id, priority, .. } = due;
        self.storage.database().verify()?;
        let (row, first_service) = {
            let mut state = self.state.lock().await;
            let started = due.timing.as_ref().map(|_| Instant::now());
            let row = match self.lookup(&state, id) {
                Ok(row) => row,
                Err(ServiceError::Missing) => return Ok(None),
                Err(error @ ServiceError::Store(StoreError::UnreadableTask(_))) => {
                    state.set_wait(id, None);
                    return Ok(Some(Err(error)));
                }
                Err(error) => return Err(error),
            };
            self.track(&mut state, &row.task);
            state.group_waits.remove(id);
            let first_service = state.schedule.first_service(due).zip(started);
            (row, first_service)
        };
        if let Some((first, started)) = first_service {
            first.record(id, row.task.phase(), *priority, started);
        }
        let advance = async {
            let scratch = match Box::pin(self.existing_run_roots(&row.task)).await {
                // A settled task rereads its roots before any removal, so its
                // notices need not wait for the volume.
                Err(_) if row.task.run().is_none() => [None, None],
                found => found?,
            };
            Box::pin(self.advance_due_task(&row, &host.for_task(&row.task, scratch))).await
        };
        let (result, contended) = volume::CONTENTION
            .scope(std::cell::Cell::new(None), async {
                let result = volume::watched(id, advance).await;
                (result, volume::CONTENTION.with(std::cell::Cell::get))
            })
            .await;
        if let Err(ServiceError::Workspace(error)) = &result
            && volume::busy(error)
            && let Some(limit) = contended
        {
            let now = Instant::now();
            self.state
                .lock()
                .await
                .schedule
                .defer_volume(id, *priority, limit, now);
            return Ok(None);
        }
        self.schedule_result(&row, &result, *priority).await?;
        if let Err(error) = &result
            && let Some((wait, WaitDetail::Profile { detail, .. })) = profiles::refusal(error)
        {
            let text = format!("{} is waiting to launch. {detail}", row.reference());
            let notice = self
                .advance_planner_notice(&row, report_only::PlannerNotice::Profile, &text)
                .await;
            if matches!(notice, Ok(report_only::NoticeProgress::Pending) | Err(_)) {
                self.recheck_effect(&row, WaitReason::Question).await;
            }
            return Ok(Some(Ok(Action::Wait(wait))));
        }
        // The commit can wake the watcher while this task's send fence is still held.
        if matches!(result, Ok(Action::Launch { .. })) {
            self.title_wake.notify_one();
        }
        Ok(Some(result))
    }

    async fn advance_due_task(
        &self,
        row: &TaskRow,
        host: &impl nucleus_hosts::TaskHost,
    ) -> Result<Action, ServiceError> {
        let task = &row.task;
        if !task.phase().is_terminal()
            && self
                .state
                .lock()
                .await
                .store
                .is_batch(&task.identity().id)?
        {
            self.reconcile_prerequisites(row).await?;
            self.notify_prerequisite_release(row).await?;
            return self.advance_batch_parent(row).await;
        }
        if task.phase().is_terminal() {
            return Box::pin(self.advance_terminal_task(row, host)).await;
        }
        let parent = self.reconcile_live_parent(row).await;
        if self.reconcile_prerequisites(row).await? {
            return Ok(Action::Nothing);
        }
        // A planner's availability must not hold the dependent after release.
        // Any unsent notice remains due through the store's scheduler scan.
        if self.notify_prerequisite_release(row).await.unwrap_or(true) {
            self.recheck_effect(row, WaitReason::Question).await;
        }
        if dependencies::checks_prerequisites(task)
            && self.dependencies_blocked(row).await?
            && !self
                .state
                .lock()
                .await
                .forge_requested
                .contains(&task.identity().id)
        {
            return Ok(Action::Wait(WaitReason::Prerequisite));
        }
        {
            let mut state = self.state.lock().await;
            if let Some(wait) = self.usage_permission_wait(&mut state, row)? {
                return Ok(Action::Wait(wait));
            }
        }
        if self.clear_surpassed_allowance_question(row).await? {
            return Ok(Action::Advance(row.task.phase()));
        }
        if row.task.phase() == Phase::ReportReady {
            return Box::pin(self.notify_report_ready(row)).await;
        }
        if self
            .state
            .lock()
            .await
            .has_unbound_registered_repository(task.identity())
            && !self.try_bind_deferred_project(task.identity()).await?
        {
            return Err(ServiceError::DeferredRepositoryBinding);
        }
        if task.first_launch() && task.hold().is_none() && task.question().is_none() {
            let state = self.state.lock().await;
            if !state.forge_requested.contains(&task.identity().id)
                && let Some((wait, _)) = self.launch_wait_in(&state, task, false)?
            {
                return Ok(Action::Wait(wait));
            }
        }
        // This pass registers the task again if it still waits for a planner.
        self.state
            .lock()
            .await
            .planner_notice_waiters
            .remove(&task.identity().id);
        let action = self.advance(row, host).await?;
        if matches!(
            action,
            Action::Wait(WaitReason::Running | WaitReason::Starting | WaitReason::HostUnknown)
                | Action::Nothing
        ) {
            parent?;
        }
        Ok(action)
    }

    async fn advance_terminal_task(
        &self,
        row: &TaskRow,
        host: &impl nucleus_hosts::TaskHost,
    ) -> Result<Action, ServiceError> {
        let task = &row.task;
        if self.state.lock().await.retired_with_project(task)? {
            return Ok(Action::Nothing);
        }
        if self
            .state
            .lock()
            .await
            .has_unbound_registered_repository(task.identity())
            && !self.try_bind_deferred_project(task.identity()).await?
        {
            return Err(ServiceError::DeferredRepositoryBinding);
        }
        if task.run().is_some() {
            return self.advance(row, host).await;
        }
        Box::pin(self.notify_completion(row)).await?;
        if !self
            .state
            .lock()
            .await
            .store
            .terminal_archive_pending(row)?
        {
            return Ok(Action::Nothing);
        }
        let _fence = self.effect(row).await?;
        let (action, evidence) = self.archive_done_in_pass(row, host).await?;
        if action == Action::Nothing {
            let identity = task.identity();
            let checkout = checkout_path(
                self.storage.work().path(),
                &identity.repository,
                &identity.id,
            );
            let parent = nucleus_hosts::parent_thread(&checkout);
            let threads = [
                Some(parent.as_str()),
                task.threads().get(Role::Worker),
                task.threads().get(Role::Reviewer),
            ];
            // A new shell hint either precedes this read or can rearm the receipt.
            let state = self.state.lock().await;
            if let Some(evidence) = evidence {
                evidence
                    .recheck(&state, task)
                    .map_err(pass::checkout_retirement_wait)?;
            }
            if !self.host.archive_threads_closed(
                threads
                    .into_iter()
                    .flatten()
                    .chain(task.threads().rotated_workers()),
            ) {
                return Err(ServiceError::ArchiveEvidence(
                    "Waiting for T3 to confirm all task threads are archived or absent.".into(),
                ));
            }
            state
                .store
                .set_archive_settled(&identity.id, row.version, true)?;
        }
        Ok(action)
    }

    /// Use native thread changes to advance due times. Exact reads still own
    /// every decision, and the due queue stays live across stream failures.
    pub async fn watch_host(&self) {
        let _subscription = self.watch_lock.lock().await;
        self.host.use_held_shell();
        tokio::join!(
            self.watch_thread_hints(),
            Box::pin(self.watch_titles()),
            Box::pin(self.watch_housekeeping()),
            Box::pin(self.watch_trash()),
            Box::pin(self.watch_merges()),
            Box::pin(self.watch_tells()),
            Box::pin(self.watch_lane_runways()),
            Box::pin(self.watch_milestones()),
            Box::pin(self.watch_inbox()),
            Box::pin(self.watch_theme())
        );
    }

    /// Keep the board theme current from the host's config stream. Board reads
    /// use the cached value only; a dropped stream reconnects after the host delay.
    async fn watch_theme(&self) {
        loop {
            self.host.wait_for_requests().await;
            let _ = self.host.watch_theme(&self.theme).await;
            tokio::time::sleep(T3_RETRY_DELAY).await;
        }
    }

    async fn watch_thread_hints(&self) {
        loop {
            self.host.wait_for_requests().await;
            let (sender, mut hints) = mpsc::channel(128);
            let inbox = self.native_inbox.as_ref();
            let watch = self.host.watch_threads(
                &sender,
                Some(self.acp_provider()),
                inbox.map(|_| nucleus_hosts::INBOX_THREAD),
            );
            tokio::pin!(watch);
            let outcome = loop {
                tokio::select! {
                    result = &mut watch => break result,
                    Some(hint) = hints.recv() => self.wake_from_host(hint).await,
                }
            };
            if let Some(inbox) = inbox {
                inbox.host_stream_ended(outcome);
            }
            {
                let mut state = self.state.lock().await;
                self.set_cached_host(&mut state, web::CachedHost::Unavailable);
                state.invalidate_planner_authority();
                if !state.enrolled_planners.is_empty() {
                    state.enrolled_planners.clear();
                    self.planner_routes_changed(&mut state);
                }
                for seen in state
                    .thread_tasks
                    .values_mut()
                    .flat_map(|threads| threads.values_mut())
                {
                    seen.seen = None;
                }
            }
            tokio::time::sleep(T3_RETRY_DELAY).await;
        }
    }

    async fn wake_from_host(&self, hint: ThreadHint) {
        if let Some(inbox) = &self.native_inbox
            && hint.thread == nucleus_hosts::INBOX_THREAD
        {
            if hint.synchronized()
                && let Some(identity) = self.host.runtime_identity()
            {
                inbox.host_synchronized(identity);
            }
            inbox.wake();
        }
        let reopened = (!hint.closed())
            .then(|| {
                self.host.open_archive_threads(
                    self.storage.work().path(),
                    (!hint.synchronized()).then_some(hint.thread.as_str()),
                )
            })
            .flatten();
        let mut state = self.state.lock().await;
        self.set_cached_host(&mut state, web::CachedHost::Reachable);
        if let Some(threads) = reopened {
            self.reopen_terminal_archives(&mut state, threads);
        }
        match state.store.wake_delivery_snooze(&hint.thread) {
            Ok(true) => self.title_wake.notify_one(),
            Ok(false) => {}
            Err(error) => service_log!("operator snooze shell update: {error}"),
        }
        if state.invalidate_enrolled_planner(&hint) {
            self.planner_routes_changed(&mut state);
        }
        let State {
            thread_tasks,
            schedule,
            ..
        } = &mut *state;
        let now = Instant::now();
        for (id, threads) in thread_tasks {
            if hint
                .parent_thread()
                .is_some_and(|parent| threads.contains_key(parent))
            {
                self.title_wake.notify_one();
            }
            if let Some(tracked) = threads.get_mut(&hint.thread) {
                let prior = tracked.seen.as_ref();
                if tracked.role && prior != Some(&hint) {
                    self.title_wake.notify_one();
                }
                if (tracked.due || tracked.role) && prior != Some(&hint) {
                    schedule.wake(id, now, Priority::Decision);
                    self.wake.notify_one();
                }
                tracked.seen = Some(hint.clone());
            }
        }
    }

    fn reopen_terminal_archives(&self, state: &mut State, threads: Vec<(String, PathBuf)>) {
        let root = self.storage.work().path();
        for (thread, checkout) in threads {
            let Some(name) = checkout.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let nested;
            let id = if let Some(id) = name.strip_prefix("ns-") {
                id
            } else if let Some(parent) = checkout
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix("ns-"))
            {
                nested = format!("{parent}-{name}");
                &nested
            } else {
                continue;
            };
            let result = (|| -> Result<bool, StoreError> {
                let parent = nucleus_hosts::parent_thread(&checkout) == thread;
                let Some((repository, version)) =
                    state.store.settled_archive_binding(id, &thread, parent)?
                else {
                    return Ok(false);
                };
                Ok(checkout == checkout_path(root, &repository, id)
                    && state.store.set_archive_settled(id, version, false)?)
            })();
            match result {
                Ok(true) => {
                    state.schedule.wake(id, Instant::now(), Priority::Closeout);
                    self.wake.notify_one();
                }
                Ok(false) => {}
                Err(error) => {
                    state.archive_shell_retry = true;
                    service_log!("terminal archive shell recovery: {error}");
                }
            }
        }
    }

    fn set_cached_host(&self, state: &mut State, status: web::CachedHost) {
        if state.settings.host != status {
            state.settings.host = status;
            state.refresh_allowance_clock();
            self.settings_changes.send_replace(());
        }
    }

    /// The operator's global dispatch mode from the in-memory read model.
    async fn dispatch_mode(&self) -> DispatchMode {
        self.state.lock().await.dispatch_mode()
    }

    /// Admit a merge or review write as it leaves (ruling 60). A settings write
    /// publishes the mode under this lock, so an acknowledged Stop is seen here.
    /// The lock is released before the request is sent.
    async fn admits_forge_write(&self) -> bool {
        self.dispatch_mode().await != DispatchMode::Stopped
    }

    async fn launch_wait(
        &self,
        task: &Task,
        recovery: bool,
    ) -> Result<Option<WaitReason>, ServiceError> {
        Ok(self
            .launch_wait_in(&*self.state.lock().await, task, recovery)?
            .map(|(reason, _)| reason))
    }

    fn launch_wait_in(
        &self,
        state: &State,
        task: &Task,
        recovery: bool,
    ) -> Result<Option<(WaitReason, Option<WaitDetail>)>, ServiceError> {
        let blocked = |pool, running, limit| {
            let label = format!("Waiting for a {pool} slot ({running}/{limit})");
            Ok(Some((
                WaitReason::Capacity,
                Some(WaitDetail::SlotCap(label)),
            )))
        };
        if !recovery && let Some(wait) = state.batch_launch_wait(task)? {
            return Ok(Some((wait, None)));
        }
        if !recovery
            && !state
                .dispatch_mode()
                .allows_launch(state.first_launch(task)?)
        {
            return Ok(Some((WaitReason::DispatchPaused, None)));
        }
        let identity = task.identity();
        let route = match self.resolve_project(state, identity) {
            Ok(route) => route,
            Err(ServiceError::Project) if state.has_unbound_registered_repository(identity) => {
                return Ok(Some((
                    WaitReason::HostUnknown,
                    Some(WaitDetail::Observation(
                        "Waiting for T3 to discover the registered repository checkout.",
                    )),
                )));
            }
            Err(error) => return Err(error),
        };
        if let Some(limit) = route.slots {
            let running = state
                .store
                .occupied_project_slots(&identity.id, &route.repositories)?
                .saturating_add(state.reserved_project_slots(&identity.id, &route.repositories));
            if running >= limit {
                return blocked("project", running, limit);
            }
        } else if !recovery {
            return Ok(Some((WaitReason::ProjectArchived, None)));
        }
        let limits = slot_limits(state);
        let mut occupied = state.store.occupied_slots(&identity.id)?;
        for (id, reservation) in &state.slot_reservations {
            if id != &identity.id {
                occupied.add(reservation.weight);
            }
        }
        match limits.blocks(occupied, task.weight()) {
            Some(SlotBlock::Total) => blocked("total", occupied.total, limits.total),
            Some(SlotBlock::Heavy { running, limit }) => blocked("heavy", running, limit),
            None => Ok(None),
        }
    }

    async fn watch_housekeeping(&self) {
        let mut backup_due = Instant::now();
        let mut ticks = tokio::time::interval(Duration::from_mins(1));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            {
                let mut state = self.state.lock().await;
                if state.archive_shell_retry
                    && let Some(threads) = self
                        .host
                        .open_archive_threads(self.storage.work().path(), None)
                {
                    state.archive_shell_retry = false;
                    self.reopen_terminal_archives(&mut state, threads);
                }
            }
            let backup = async {
                if Instant::now() < backup_due {
                    return;
                }
                let home = self.storage.home().to_owned();
                let database = self.storage.database().clone();
                let isolated = self.storage.backup().clone();
                let background = self.volume.background.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let _operation = background.start("scheduled database backup");
                    let root = EngineStorage::scheduled_directory(&home, &isolated)?;
                    let now = now_ms();
                    if let Some(sequence) = Store::scheduled_backup(&database, &root, now)? {
                        Store::compact_planning_history(&database, sequence, now)?;
                    }
                    Ok::<_, StoreError>(())
                })
                .await;
                let failed = match result {
                    Ok(Ok(())) => false,
                    Ok(Err(error)) => {
                        service_log!("scheduled database backup: {error}");
                        true
                    }
                    Err(error) => {
                        service_log!("scheduled database backup worker: {error}");
                        true
                    }
                };
                self.backup_failed.store(failed, Ordering::Release);
                self.storage_changes.send_replace(());
                backup_due = Instant::now() + Duration::from_hours(1);
            };
            let (pruned, ()) = tokio::join!(self.prune_archived_threads(), backup);
            if let Err(error) = pruned {
                service_log!("archived thread housekeeping: {error}");
            }
        }
    }

    async fn watch_trash(&self) {
        let mut ticks = tokio::time::interval_at(
            Instant::now() + Duration::from_mins(1),
            Duration::from_mins(1),
        );
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut quarantine_due = Instant::now();
        let cursor = Arc::new(std::sync::Mutex::new(
            nucleus_work::TrashPruneCursor::default(),
        ));
        let scratch_cursor = Arc::new(std::sync::Mutex::new(scratch::RunScratchCursor::default()));
        let mut quarantine_failures = scratch::FailureLog::default();
        loop {
            let retry = self.trash_sweep(Arc::clone(&cursor)).await;
            #[cfg(test)]
            self.trash_swept.notify_one();
            if Instant::now() >= quarantine_due {
                if let Some(failures) = self
                    .prune(
                        "checkout quarantine",
                        self.storage.scratch(),
                        nucleus_work::prune_quarantines,
                    )
                    .await
                {
                    let present: Vec<_> = failures.iter().map(|f| f.entry.clone()).collect();
                    for failure in &failures {
                        if let Some(line) =
                            quarantine_failures.record(&failure.entry, &failure.error)
                        {
                            service_log!("checkout quarantine housekeeping: {line}");
                        }
                    }
                    quarantine_failures.retain_keys(&present);
                }
                self.sweep_run_scratch(Arc::clone(&scratch_cursor)).await;
                #[cfg(not(test))]
                self.sweep_released_test_temp().await;
                quarantine_due = Instant::now() + Duration::from_mins(1);
            }
            tokio::select! {
                _ = ticks.tick() => {}
                () = self.trash_wake.notified() => {}
                () = async {
                    if let Some(delay) = retry {
                        tokio::time::sleep(delay).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    // Only a sweep's own retry wakes here; the tick and the trash
                    // signal are counted separately by the tests that need them.
                    #[cfg(test)]
                    self.trash_retry_wakes.fetch_add(1, Ordering::Release);
                }
            }
        }
    }

    async fn sweep_run_scratch(&self, cursor: Arc<std::sync::Mutex<scratch::RunScratchCursor>>) {
        let runtime = tokio::runtime::Handle::current();
        #[cfg(test)]
        let fixture_census = self.host.fixture_trash_census();
        let _ = self
            .sweep_run_scratch_with(now_ms(), cursor, None, move |root| {
                root.verify().map_err(|_| HostError::Unavailable)?;
                #[cfg(test)]
                if let Some(census) = fixture_census {
                    return Ok(census);
                }
                runtime.block_on(nucleus_hosts::TrashCensus::capture(root.path()))
            })
            .await;
    }

    async fn sweep_run_scratch_with(
        &self,
        now_ms: u64,
        cursor: Arc<std::sync::Mutex<scratch::RunScratchCursor>>,
        barge: Option<barge::Barge>,
        capture: impl FnOnce(&StorageDirectory) -> Result<nucleus_hosts::TrashCensus, HostError>
        + Send
        + 'static,
    ) -> Option<scratch::ReclaimReport> {
        let runtime = tokio::runtime::Handle::current();
        let root = self.storage.scratch().clone();
        let state = Arc::clone(&self.state);
        let result = self
            .volume
            .run(
                "run scratch",
                "reclaiming expired run scratch",
                volume::Limit::Change,
                move |custody| {
                    root.verify().map_err(WorkError::from)?;
                    let mut census = None;
                    let mut capture = Some(capture);
                    let mut cursor = cursor.lock().expect("run scratch cursor lock poisoned");
                    scratch::sweep_run_scratch(
                        &root,
                        &custody,
                        now_ms,
                        &mut cursor,
                        barge.as_ref(),
                        |task_id| {
                            runtime.block_on(async {
                                match state
                                    .lock()
                                    .await
                                    .store
                                    .run_scratch_reclaimable_since(task_id)
                                {
                                    Ok(since) => since,
                                    Err(error) => {
                                        service_log!(
                                            "reading run scratch retention for {task_id}: {error}"
                                        );
                                        None
                                    }
                                }
                            })
                        },
                        |path| {
                            if let Some(capture) = capture.take() {
                                census = Some(capture(&root));
                            }
                            matches!(
                                &census,
                                Some(Ok(evidence)) if runtime.block_on(evidence.can_remove(path))
                            )
                        },
                    )
                },
            )
            .await;
        match result {
            Ok(Ok(report)) => {
                if report.removed_directories > 0 || report.reclaimed_bytes > 0 {
                    service_log!(
                        "run scratch housekeeping: removed {} directories, reclaimed {} bytes",
                        report.removed_directories,
                        report.reclaimed_bytes
                    );
                }
                if !report.failures.is_empty() {
                    service_log!("run scratch housekeeping: {}", report.failures.join(", "));
                }
                Some(report)
            }
            Ok(Err(error)) => {
                service_log!("run scratch housekeeping: {error}");
                None
            }
            Err(_) => None,
        }
    }

    #[cfg(not(test))]
    async fn sweep_released_test_temp(&self) {
        let runtime = tokio::runtime::Handle::current();
        self.sweep_released_test_temp_with(None, move |root| {
            runtime.block_on(nucleus_hosts::TrashCensus::capture(root.path()))
        })
        .await;
    }

    async fn sweep_released_test_temp_with(
        &self,
        barge: Option<barge::Barge>,
        capture: impl FnOnce(&StorageDirectory) -> Result<nucleus_hosts::TrashCensus, HostError>
        + Send
        + 'static,
    ) {
        let runtime = tokio::runtime::Handle::current();
        let root = self.storage.scratch().clone();
        let state = Arc::clone(&self.state);
        let failure_log = Arc::clone(&self.test_temp_failures);
        let result = self
            .volume
            .run(
                "test temp",
                "releasing test scratch",
                volume::Limit::Change,
                move |custody| {
                    root.verify().map_err(WorkError::from)?;
                    let mut census = None;
                    let mut capture = Some(capture);
                    let mut failure_log = failure_log
                        .lock()
                        .expect("test temp failure log lock poisoned");
                    scratch::collect_released_test_temp_with_failures(
                        &root,
                        &custody,
                        &mut failure_log,
                        |instance| {
                            let Some(task) = scratch::task_id_from_instance(instance) else {
                                return false;
                            };
                            runtime.block_on(async {
                                state.lock().await.store.row(task).is_ok_and(|row| {
                                    row.is_none_or(|row| {
                                        let active = row
                                            .task
                                            .run()
                                            .is_some_and(|run| run.launch().instance == instance);
                                        let launching = !row.task.phase().is_terminal()
                                            && row.task.next_launch_instance().ok().as_deref()
                                                == Some(instance);
                                        !active && !launching
                                    })
                                })
                            })
                        },
                        |path| {
                            if let Some(capture) = capture.take() {
                                census = Some(capture(&root));
                            }
                            matches!(
                                &census,
                                Some(Ok(evidence)) if runtime.block_on(evidence.can_remove(path))
                            )
                        },
                        |lease| scratch::release_test_temp_attempt(&root, lease, barge.as_ref()),
                    )
                },
            )
            .await;
        match result {
            Ok(Ok(failures)) => {
                if !failures.is_empty() {
                    service_log!("run test scratch housekeeping: {}", failures.join(", "));
                }
            }
            Ok(Err(error)) => {
                service_log!("run test scratch housekeeping: {error}");
            }
            Err(_) => {}
        }
    }

    /// Yield to allocation, and retry promptly only while trash is making progress.
    async fn trash_sweep(
        &self,
        cursor: Arc<std::sync::Mutex<nucleus_work::TrashPruneCursor>>,
    ) -> Option<Duration> {
        let runtime = tokio::runtime::Handle::current();
        #[cfg(test)]
        let fixture_census = self.host.fixture_trash_census();
        self.trash_sweep_with_census(cursor, move |root| {
            root.verify().map_err(|_| HostError::Unavailable)?;
            #[cfg(test)]
            if let Some(census) = fixture_census {
                return Ok(census);
            }
            runtime.block_on(nucleus_hosts::TrashCensus::capture(root.path()))
        })
        .await
    }

    async fn trash_sweep_with_census(
        &self,
        cursor: Arc<std::sync::Mutex<nucleus_work::TrashPruneCursor>>,
        capture: impl FnOnce(&StorageDirectory) -> Result<nucleus_hosts::TrashCensus, HostError>
        + Send
        + 'static,
    ) -> Option<Duration> {
        #[cfg(test)]
        self.trash_sweeps.fetch_add(1, Ordering::Release);
        if !self.checkout_io.pruning_available() {
            #[cfg(test)]
            self.trash_skips.fetch_add(1, Ordering::Release);
            return Some(schedule::RETRY);
        }
        let runtime = tokio::runtime::Handle::current();
        let census_root = self.storage.scratch().clone();
        let cleanup_released = self.checkout_trash_prune_guard();
        let checkout_io = Arc::clone(&self.checkout_io);
        #[cfg(test)]
        let test_now = self.trash_now.load(Ordering::Acquire);
        let result = self
            .prune("checkout trash", self.storage.work(), move |work, now| {
                #[cfg(test)]
                let now = if test_now == 0 { now } else { test_now };
                let mut permit = None;
                let mut busy = false;
                let mut census = None;
                let mut capture = Some(capture);
                let mut cursor = cursor.lock().expect("trash cursor lock poisoned");
                let result = nucleus_work::prune_trash_batch(work, now, &mut cursor, |entry| {
                    if permit.is_none() && !checkout_io.pruning_available() {
                        busy = true;
                        return false;
                    }
                    if !cleanup_released(entry) {
                        return false;
                    }
                    if let Some(capture) = capture.take() {
                        census = Some(capture(&census_root));
                    }
                    let clear = matches!(&census, Some(Ok(census))
                        if runtime.block_on(census.can_remove(entry)));
                    if clear && permit.is_none() {
                        permit = checkout_io.pruning();
                        busy |= permit.is_none();
                    }
                    clear && permit.is_some()
                })?;
                let retry = busy || matches!(census, Some(Err(HostError::Timeout)));
                Ok((result, retry))
            })
            .await?;
        let (result, retry) = result;
        if result.removed_entries > 0 || result.reclaimed_bytes > 0 {
            service_log!(
                "checkout trash housekeeping: removed {} entries, reclaimed {} bytes of checkout files",
                result.removed_entries,
                result.reclaimed_bytes
            );
        }
        if result.verification_skips > 0 {
            service_log!(
                "checkout trash housekeeping: left {} expired entries in place (ownership unverified)",
                result.verification_skips
            );
        }
        if !result.failures.is_empty() {
            service_log!(
                "checkout trash housekeeping: {}",
                result.failures.join(", ")
            );
        }
        if retry {
            Some(schedule::RETRY)
        } else if result.more {
            Some(Duration::from_secs(1))
        } else {
            None
        }
    }

    async fn prune<T: Send + 'static>(
        &self,
        kind: &'static str,
        root: &StorageDirectory,
        job: impl FnOnce(&StorageDirectory, u64) -> Result<T, WorkError> + Send + 'static,
    ) -> Option<T> {
        let root = root.clone();
        let result = self
            .volume
            .run(kind, "pruning", volume::Limit::Change, move |custody| {
                root.verify()?;
                let _step = custody.mutate()?;
                job(&root, now_ms())
            })
            .await;
        match result.map_err(WorkError::from).and_then(|done| done) {
            Ok(value) => Some(value),
            Err(WorkError::Storage(StorageError::CallHeld { .. })) => None,
            Err(error) => {
                service_log!("{kind} housekeeping: {error}");
                None
            }
        }
    }

    async fn prune_archived_threads(&self) -> Result<(), ServiceError> {
        if !self.host.can_prune() {
            return Ok(());
        }
        let now = now_ms();
        let (days, owners, refusals) = {
            let state = self.state.lock().await;
            let settings = state.settings.dispatch.clone().unwrap_or_default();
            if settings.mode != DispatchMode::Running
                || !state.store.start_housekeeping(
                    "archived_threads",
                    i64::try_from(now).unwrap_or(i64::MAX),
                    i64::from(settings.thread_retention_interval_hours) * 3_600_000,
                )?
            {
                return Ok(());
            }
            (
                settings.thread_retention_days,
                state.store.prune_owners()?,
                state.store.prune_refusals()?,
            )
        };
        if owners.is_empty() {
            self.state
                .lock()
                .await
                .store
                .finish_housekeeping("archived_threads")?;
            return Ok(());
        }
        let eligible = |id: &str, stamp: i64| {
            refusals.get(&(id.to_owned(), stamp)).copied().unwrap_or(0) < 3
                && owners.get(id).is_some_and(|(_, prior)| {
                    !prior.is_some_and(|(when, attempts)| when == stamp && attempts >= 4)
                })
        };
        let (candidates, mut more) = self
            .host
            .prune_candidates(eligible, now.saturating_sub(u64::from(days) * 86_400_000))
            .await?;
        for write in candidates {
            let task = &owners[&write.thread].0;
            let _fence = self.task_fence(task).await.lock_owned().await;
            #[cfg(test)]
            self.wait_prune_test_gate().await;
            let outcome = self
                .host
                .prune_thread(&write, || {
                    self.claim_archived_prune(task, &write.thread, write.archived_ms)
                })
                .await?;
            if outcome == nucleus_hosts::PruneOutcome::Deferred {
                return Ok(());
            }
            let previous = refusals
                .get(&(write.thread.clone(), write.archived_ms))
                .copied()
                .unwrap_or(0);
            more |= self
                .record_prune_outcome(&write.thread, write.archived_ms, outcome, previous)
                .await?;
        }
        if !more {
            self.state
                .lock()
                .await
                .store
                .finish_housekeeping("archived_threads")?;
        }
        Ok(())
    }

    fn claim_archived_prune(
        &self,
        task: &str,
        thread: &str,
        archived_ms: i64,
    ) -> Result<nucleus_hosts::PruneOutcome, HostError> {
        let Ok(state) = self.state.try_lock() else {
            #[cfg(test)]
            self.prune_busy.notify_one();
            return Ok(nucleus_hosts::PruneOutcome::Busy);
        };
        if state
            .settings
            .dispatch
            .as_ref()
            .is_some_and(|s| s.mode != DispatchMode::Running)
        {
            return Ok(nucleus_hosts::PruneOutcome::Deferred);
        }
        if state.settings.dispatch.as_ref().is_some_and(|s| {
            u64::try_from(archived_ms).unwrap_or(u64::MAX)
                >= now_ms().saturating_sub(u64::from(s.thread_retention_days) * 86_400_000)
        }) {
            return Ok(nucleus_hosts::PruneOutcome::Refused);
        }
        let row = self
            .lookup(&state, task)
            .map_err(|_| HostError::Uncertain)?;
        if !row.task.phase().is_terminal() || row.task.run().is_some() {
            return Ok(nucleus_hosts::PruneOutcome::Refused);
        }
        state
            .store
            .claim_thread_prune(thread, archived_ms)
            .map(|claimed| {
                if claimed {
                    nucleus_hosts::PruneOutcome::Pruned
                } else {
                    nucleus_hosts::PruneOutcome::Refused
                }
            })
            .map_err(|_| HostError::Uncertain)
    }

    #[cfg(test)]
    async fn wait_prune_test_gate(&self) {
        if self.prune_test_gate.load(Ordering::Relaxed) {
            self.prune_ready.notify_one();
            self.prune_continue.notified().await;
        }
    }

    async fn record_prune_outcome(
        &self,
        thread: &str,
        stamp: i64,
        outcome: nucleus_hosts::PruneOutcome,
        previous: i64,
    ) -> Result<bool, ServiceError> {
        let state = self.state.lock().await;
        match outcome {
            nucleus_hosts::PruneOutcome::Pruned => {
                state.store.confirm_thread_prune(thread, stamp)?;
                Ok(false)
            }
            nucleus_hosts::PruneOutcome::Busy => {
                state.store.record_prune_refusal(thread, stamp, true)?;
                Ok(previous + 1 < 3)
            }
            nucleus_hosts::PruneOutcome::Refused => {
                state.store.record_prune_refusal(thread, stamp, false)?;
                Ok(false)
            }
            nucleus_hosts::PruneOutcome::Deferred => Ok(true),
        }
    }

    async fn wait_due_task(
        &self,
        selection_failure: &mut Option<ServiceError>,
    ) -> Result<Option<DueTask>, ServiceError> {
        loop {
            let (ready, next, capacity_due) = {
                let mut state = self.state.lock().await;
                if let Err(error) = state.deliver_stop() {
                    *selection_failure = Some(error.into());
                }
                let now = Instant::now();
                let State {
                    store,
                    schedule,
                    allowance_clock,
                    thread_tasks,
                    capacity_waiters,
                    ..
                } = &mut *state;
                if !thread_tasks.is_empty() {
                    allowance_clock.checkpoint(store, now)?;
                }
                schedule.seed(store, now, capacity_waiters);
                let capacity_due = schedule.capacity_due(now);
                let ready = self.take_ready(&mut state, now, &BTreeSet::new(), selection_failure);
                (ready, state.schedule.next(), capacity_due)
            };
            if ready.is_some() {
                return Ok(ready);
            }
            if let Some(error) = selection_failure.take() {
                return Err(error);
            }
            if capacity_due {
                return Ok(None);
            }
            #[cfg(test)]
            self.waits.parked.fetch_add(1, Ordering::SeqCst);
            tokio::select! {
                () = self.wake.notified() => {},
                () = tokio::time::sleep_until(next) => {},
            }
            #[cfg(test)]
            self.waits.woke.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "preserve scheduling and the published wait under one state lock"
    )]
    async fn schedule_result(
        &self,
        row: &TaskRow,
        result: &Result<Action, ServiceError>,
        previous: Priority,
    ) -> Result<(), ServiceError> {
        let id = &row.task.identity().id;
        let mut state = self.state.lock().await;
        let mut current = self.lookup(&state, id)?;
        let held = held_call(result);
        if let Some((cause, since)) = held
            && since.elapsed() >= self.volume.stuck
            && state.held_calls.insert(id.clone(), since) != Some(since)
        {
            service_log!("{id}: {cause}");
        }
        let (mut wait, mut detail) = task_wait(row, result);
        let retry_after = if backs_off(&current.task, wait, result) {
            Some(state.schedule.back_off(id))
        } else {
            state.schedule.reset_failures(id);
            None
        };
        let owner_action = matches!(
            wait,
            Some(
                WaitReason::HostObservationBlocked
                    | WaitReason::ParentBindingBlocked
                    | WaitReason::ReviewPublicationBlocked
                    | WaitReason::ExternalMergeBlocked
            )
        );
        // A cancelled task shows an archive cause only for a failure which backs off
        // or parks on owner action.
        let archive_due = (current.task.phase() == Phase::Done
            || (current.task.phase() == Phase::Cancelled
                && (retry_after.is_some() || owner_action)))
            && current.task.run().is_none()
            && !matches!(result, Ok(Action::Nothing));
        let retired = state.retired_with_project(&current.task)?;
        if retired
            || !archive_due
                && held.is_none()
                && !active(&current.task)
                && !state.forge_requested.contains(id)
        {
            if state.release_slot(id) {
                state.wake_capacity(Instant::now());
            }
            if state.observe_wait(&current.task, None)? {
                self.title_wake.notify_one();
                self.publish(id, current.version);
            }
            state.schedule.reset_workspace(id);
            if state.store.pending_prerequisite_notice(id)?.is_none()
                && state.store.completion_notice(id)?.is_none()
            {
                state.planner_notice_waiters.remove(id);
            }
            return Ok(());
        }
        if current.version != row.version {
            if state.schedule.due(id).is_none() {
                state.schedule.wake(
                    id,
                    Instant::now(),
                    Priority::Decision.for_phase(current.task.phase()),
                );
            }
            return Ok(());
        }
        // Another pass can free the slot while this one still reports it taken.
        let mut freed = false;
        if wait == Some(WaitReason::Capacity) {
            if state.release_slot(id) {
                state.wake_capacity(Instant::now());
            }
            let recovery = current.task.run().is_some_and(nucleus_core::Run::revoked);
            let current_wait = self.launch_wait_in(&state, &current.task, recovery)?;
            freed = current_wait.is_none();
            let (current_wait, current_detail) =
                current_wait.unwrap_or((WaitReason::Starting, None));
            (wait, detail) = (Some(current_wait), current_detail);
        } else if !keeps_slot_reservation(result, wait) && state.release_slot(id) {
            state.wake_capacity(Instant::now());
        }
        if wait == Some(WaitReason::Capacity)
            && current.task.phase() == Phase::Working
            && current.task.first_launch()
            && !state
                .store
                .pending_parent_preparation(id, current.version)?
            && current.task.reconcile_capacity() == Action::Advance(Phase::Queued)
        {
            current.version = self.commit(
                &mut state,
                row,
                &current.task,
                &event("queue_capacity"),
                None,
            )?;
        }
        let row = &current;
        record_incomplete_observation(&mut state, row, result)?;
        let now = Instant::now();
        let checking_workspace = wait == Some(WaitReason::WorkspaceUnknown);
        if volume_unavailable(result) {
            // A missing volume clears by itself, so it never becomes a blocked checkout.
            state.schedule.await_volume(id, now, row.task.phase());
        } else if checking_workspace {
            if state.schedule.recover_workspace(id, now, row.task.phase()) {
                wait = Some(WaitReason::WorkspaceBlocked);
                detail = Some(WaitDetail::Blocked(workspace_cause(result)));
                if let Err(
                    error @ (ServiceError::CloseoutQuiet | ServiceError::CloseoutLeftover(_)),
                ) = result
                {
                    let mut audit = event("closeout_quiet_blocked");
                    audit.detail =
                        serde_json::json!({"version": row.version, "reason": error.to_string()})
                            .to_string();
                    state.store.claim_task_effect(id, &audit, false)?;
                }
            }
        } else {
            state.schedule.reset_workspace(id);
        }
        if archive_due
            && !checking_workspace
            && let Err(error) = result
        {
            detail = Some(WaitDetail::Archive(error_cause(error)));
        }
        if let Some((cause, _)) = held {
            // A terminal task shows only its archive cause.
            let cause = cause.to_string();
            detail = Some(if row.task.phase().is_terminal() {
                WaitDetail::Archive(cause)
            } else {
                WaitDetail::Blocked(cause)
            });
        }
        if state.observe_task_allowance(&row.task, wait)? {
            self.publish_detail(id, row.version);
        }
        if owner_action {
            state.schedule.park(id);
        } else if !checking_workspace {
            let waiting_on_forge = matches!(
                wait,
                Some(WaitReason::ForgeUnknown | WaitReason::ForgeBaseChanged)
            );
            let (mut delay, priority) = if freed {
                (schedule::RETRY, Priority::Effect)
            } else {
                schedule::retry(wait)
            };
            if matches!(&detail, Some(WaitDetail::Observation(_)))
                && wait == Some(WaitReason::HostUnknown)
                && row
                    .task
                    .run()
                    .is_some_and(|run| run.last_send_at_ms().is_some())
            {
                delay = schedule::LIVE_CHECK;
            }
            let due = match result {
                Err(ServiceError::Host(HostError::Deferred { until })) => (*until).max(now + delay),
                Err(ServiceError::ReviewTransitionDeferred { until }) => {
                    now + until
                        .duration_since(SystemTime::now())
                        .unwrap_or_default()
                        .max(self.forge_backoff())
                        .max(delay)
                }
                Err(ServiceError::ParentNotSent { retry_at, .. }) => {
                    (now + delay).max(retry_at.unwrap_or(now))
                }
                Err(
                    ServiceError::InboxUnavailable { until }
                    | ServiceError::Host(HostError::RoleReplyPending { until })
                    | ServiceError::ParentHoldBackoff { until }
                    | ServiceError::ParentRetry { until, .. },
                ) => *until,
                _ if waiting_on_forge => now + self.forge_backoff().max(delay),
                _ if archive_due || wait == Some(WaitReason::HostUnknown) => {
                    (now + delay).max(self.host.request_retry_at().unwrap_or(now))
                }
                _ => now + delay,
            };
            let due = retry_after.map_or(due, |backoff| due.max(now + backoff));
            let priority = if wait == Some(WaitReason::Capacity) {
                priority
            } else if row
                .task
                .run()
                .is_some_and(|run| run.revoked() || run.last_send_at_ms().is_none())
                || matches!(result, Err(ServiceError::ParentRetry { .. }))
                || (previous == Priority::Effect && result.is_err())
                || (row.task.phase() == Phase::Merging && waiting_on_forge)
            {
                Priority::Effect
            } else if state.forge_requested.contains(id) {
                Priority::Wake
            } else {
                priority
            };
            let priority = priority.for_phase(row.task.phase());
            match state
                .group_waits
                .get(id)
                .cloned()
                .filter(|_| wait.is_some_and(WaitReason::is_profile_wait))
            {
                Some(profiles::GroupPause::Until { reset, .. }) => state.schedule.wake(
                    id,
                    now + Duration::from_millis(reset.saturating_sub(now_ms())),
                    priority,
                ),
                Some(profiles::GroupPause::Manual { .. }) => state.schedule.park(id),
                None => state.schedule.wake(id, due, priority),
            }
        }
        if wait == Some(WaitReason::ProfilePaused) && detail.is_none() {
            detail = state.group_waits.get(id).map(|pause| WaitDetail::Profile {
                label: format!("Profile paused · {}", pause.group()),
                detail: pause.cause(),
            });
        }
        let prior_wait = state.wait_reason(id);
        let changed = state.observe_wait_detail(&row.task, wait, detail)?;
        if (owner_action || prior_wait == Some(WaitReason::Capacity)) && prior_wait != wait {
            state.wake_capacity(now);
            self.wake.notify_one();
        }
        self.desire_title(&mut state, &row.task, row.number);
        if changed {
            self.title_wake.notify_one();
            self.publish(id, current.version);
            self.publish_batch_progress(&mut state, id)?;
        }
        Ok(())
    }

    /// Read the current task and its committed row version.
    ///
    /// # Errors
    /// Returns an error if the task is missing, unreadable or outside the project.
    pub async fn task(&self, id: &str) -> Result<TaskRow, ServiceError> {
        self.storage.database().verify()?;
        let state = self.state.lock().await;
        self.lookup(&state, id)
    }

    /// Read a page of display-only task history.
    ///
    /// # Errors
    /// Returns an error for lost task scope or unreadable storage.
    pub async fn history(
        &self,
        id: &str,
        before: Option<i64>,
        limit: u32,
    ) -> Result<Vec<Event>, ServiceError> {
        self.history_in_scope(id, before, limit, &ControllerScope::default())
            .await
    }

    async fn history_in_scope(
        &self,
        id: &str,
        before: Option<i64>,
        limit: u32,
        scope: &ControllerScope,
    ) -> Result<Vec<Event>, ServiceError> {
        let state = self.state.lock().await;
        let row = self.lookup(&state, id)?;
        scope.task(&state, row.task.identity())?;
        Ok(state.store.history(id, before, limit.min(200))?)
    }

    /// Subscribe to revision changes. A subscriber refetches its own task views.
    #[must_use]
    pub fn changes(&self) -> broadcast::Receiver<TaskChange> {
        self.changes.subscribe()
    }

    /// Apply an authenticated command using the pass's observation for this
    /// row revision, reading missing remote proof before returning.
    ///
    /// # Errors
    /// Returns an error if the task, authorization gate or store refuses it.
    pub async fn command(
        &self,
        id: &str,
        authority: &Authority,
        command: Command,
    ) -> Result<TaskRow, ServiceError> {
        self.command_with_session(
            id,
            authority,
            command,
            None,
            None,
            &ControllerScope::default(),
        )
        .await
    }

    async fn command_fence(
        &self,
        id: &str,
        nonblocking: bool,
    ) -> Result<OwnedMutexGuard<()>, ServiceError> {
        let fence = self.task_fence(id).await;
        if nonblocking {
            fence
                .try_lock_owned()
                .map_err(|_| ServiceError::EffectInProgress)
        } else {
            Ok(fence.lock_owned().await)
        }
    }

    fn command_row(
        &self,
        state: &State,
        id: &str,
        scope: &ControllerScope,
        session: Option<&acp::WriteAccess>,
    ) -> Result<TaskRow, ServiceError> {
        let row = self.lookup(state, id)?;
        scope.task(state, row.task.identity())?;
        if let Some(writer) = session
            && acp::writer_controller(state, id, &writer.credential) != Some(writer.controller)
        {
            return Err(ServiceError::AcpUnauthorized);
        }
        Ok(row)
    }

    async fn recheck(
        &self,
        id: &str,
        version: i64,
        authority: &Authority,
        session: Option<&acp::WriteAccess>,
        scope: &ControllerScope,
    ) -> Result<TaskRow, ServiceError> {
        let _fence = self.command_fence(id, session.is_some()).await?;
        self.storage.database().verify()?;
        let mut state = self.state.lock().await;
        let row = self.command_row(&state, id, scope, session)?;
        state.command_authority(authority)?;
        if version != row.version || !state.recheckable(&row.task) {
            return Err(ServiceError::RecheckUnavailable);
        }
        acp::recheck_parent_delivery(&mut state, &row)?;
        state.schedule.recheck(id, Instant::now());
        self.wake.notify_one();
        Ok(row)
    }

    async fn set_queue_priority(
        &self,
        id: &str,
        priority: QueuePriority,
        authority: &Authority,
        session: Option<&acp::WriteAccess>,
        scope: &ControllerScope,
    ) -> Result<TaskRow, ServiceError> {
        let _fence = self.command_fence(id, session.is_some()).await?;
        self.storage.database().verify()?;
        let mut state = self.state.lock().await;
        let prior = self.command_row(&state, id, scope, session)?;
        state.command_authority(authority)?;
        if !state.can_change_queue_priority(&prior.task) {
            return Err(ServiceError::QueuePriorityUnavailable);
        }
        if prior.task.queue_priority() == priority {
            return Ok(prior);
        }
        let mut task = prior.task.clone();
        task.set_queue_priority(priority);
        let kind = if priority.is_promoted() {
            "queue_promoted"
        } else {
            "queue_demoted"
        };
        let mut audit = event(kind);
        note_mcp_actor(&mut audit, authority);
        let version = self.commit(&mut state, &prior, &task, &audit, None)?;
        Ok(TaskRow {
            task,
            version,
            number: prior.number,
        })
    }

    /// A missing head is the only preflight result that needs an inline forge read.
    fn prepare_command(
        &self,
        state: &mut State,
        prior: &Task,
        (authority, task_planner): (&Authority, bool),
        observation: &Observation,
        command: Command,
    ) -> Result<Option<Task>, ServiceError> {
        let id = &prior.identity().id;
        if matches!(
            command,
            Command::Move(Phase::Merging | Phase::Closing | Phase::Done) | Command::Complete { .. }
        ) && !prior.phase().is_terminal()
            && state.store.dependency_blocked(id)?
        {
            return Err(ServiceError::DependencyEdit(
                "this task has unfinished prerequisites",
            ));
        }
        let mut task = prior.clone();
        match state.preflight(&mut task, (authority, task_planner), observation, command) {
            Ok(Preflight::Ready) => Ok(Some(task)),
            Ok(Preflight::NeedsHead) => Ok(None),
            Err(error) => {
                if matches!(
                    error,
                    ServiceError::Core(CommandError::MergeAuthorityRequired)
                ) && matches!(observation.forge, Observed::Known(Forge::Merged { .. }))
                {
                    state.command_authority(authority)?;
                    // Let reconciliation offer external source acceptance even at capacity.
                    state.forge_requested.insert(id.clone());
                    state.schedule.wake(id, Instant::now(), Priority::Wake);
                    self.wake.notify_one();
                }
                Err(error)
            }
        }
    }

    async fn command_with_session(
        &self,
        id: &str,
        authority: &Authority,
        command: Command,
        brief_version: Option<u64>,
        session: Option<&acp::WriteAccess>,
        scope: &ControllerScope,
    ) -> Result<TaskRow, ServiceError> {
        if let Command::Done { reason } = command {
            return Box::pin(self.done(id, &reason, authority, session, scope)).await;
        }
        let call = CommandCall {
            id,
            parent: None,
            automatic_shard: false,
            authority,
            command,
            brief_version,
            session,
            scope,
        };
        self.run_command(&call).await
    }

    async fn run_command(&self, call: &CommandCall<'_>) -> Result<TaskRow, ServiceError> {
        let mut proved = None;
        loop {
            match Box::pin(self.fenced_command(call, proved.as_ref())).await? {
                Fenced::Committed(row) => return Ok(row),
                Fenced::Prove(row, mut proof) => {
                    Box::pin(self.prove_command(&row.task, &mut proof)).await?;
                    proved = Some((row, proof));
                }
            }
        }
    }

    /// Read GitHub without the task fence, so same-task writes can proceed.
    async fn prove_command(&self, task: &Task, proof: &mut Proof) -> Result<(), ServiceError> {
        match proof {
            Proof::Head(_, forge) => {
                *forge = Observed::Known(
                    tokio::time::timeout(Duration::from_secs(10), self.command_forge(task))
                        .await
                        .map_err(|_| ServiceError::CommandForgeTimeout)??,
                );
            }
            Proof::NoOpenPull(branches) => {
                if self.forge.has_open_branch_pr(branches).await? {
                    return Err(ServiceError::ReportOpenPullRequest);
                }
            }
        }
        Ok(())
    }

    fn routed_command_row(
        &self,
        state: &State,
        call: &CommandCall<'_>,
    ) -> Result<TaskRow, ServiceError> {
        let Some(parent) = call.parent else {
            return self.command_row(state, call.id, call.scope, call.session);
        };
        let parent_row = self.command_row(state, parent, call.scope, call.session)?;
        if call.automatic_shard
            && matches!(call.command, Command::Answer(_))
            && parent_row.task.question().is_some()
        {
            return Err(StoreError::StaleTask.into());
        }
        if call.automatic_shard
            && self.batch_target(state, &parent_row, None, Some(&call.command))? != call.id
        {
            return Err(StoreError::StaleTask.into());
        }
        let execution = state
            .store
            .batch_execution(call.id)?
            .ok_or(ServiceError::Missing)?;
        if execution.task != parent {
            return Err(ServiceError::Missing);
        }
        self.lookup(state, call.id)
    }

    /// Decide a command on the current row under its task fence. Commit it, or
    /// name the proof still to be read. A proof for an older row is discarded.
    #[expect(
        clippy::too_many_lines,
        reason = "revalidate and commit one fenced command"
    )]
    async fn fenced_command(
        &self,
        call: &CommandCall<'_>,
        proved: Option<&(TaskRow, Proof)>,
    ) -> Result<Fenced, ServiceError> {
        let &CommandCall {
            id,
            parent: _,
            automatic_shard: _,
            authority,
            ref command,
            brief_version,
            session,
            scope,
        } = call;
        let nonblocking = session.is_some()
            || (matches!(command, Command::Answer(_))
                && matches!(authority, Authority::Planner { .. }));
        let _fence = self.command_fence(id, nonblocking).await?;
        self.storage.database().verify()?;
        let checked = {
            let state = self.state.lock().await;
            self.routed_command_row(&state, call)?
        };
        let standing = self
            .merge_hold_standing(&checked.task, command, authority)
            .await?;
        let mut state = self.state.lock().await;
        let prior = self.routed_command_row(&state, call)?;
        if standing.is_some() && checked != prior || proved.is_some_and(|(row, _)| *row != prior) {
            return Err(StoreError::StaleTask.into());
        }
        let caller = (
            authority,
            standing.is_some_and(|standing| standing.is_current(&state, &prior.task, authority)),
        );
        if self.uses_operator_inbox()
            && prior.task.operator_question().is_some()
            && matches!(command, Command::Answer(_))
        {
            return Err(ServiceError::AnswerInInbox);
        }
        check_amendment(&prior.task, command, brief_version)?;
        let amendment = matches!(command, Command::Amend(_));
        let explicit_move = matches!(command, Command::Move(_) | Command::MoveWork { .. });
        let mut observation = state.command_observation(&prior);
        if let Some((_, Proof::Head(merges, read))) = proved {
            // A merge write, or a different pass observation, outdates the read.
            if pull_merge_attempts(&state.store, &prior.task)? != *merges
                || observation.forge != Observed::Unknown && observation.forge != *read
            {
                return Err(StoreError::StaleTask.into());
            }
            observation.forge = read.clone();
        }
        let Some(mut task) = self.prepare_command(
            &mut state,
            &prior.task,
            caller,
            &observation,
            command.clone(),
        )?
        else {
            if proved.is_some() {
                return Err(ServiceError::CommandHeadUnconfirmed);
            }
            let proof = Proof::Head(
                pull_merge_attempts(&state.store, &prior.task)?,
                Observed::Unknown,
            );
            drop(state);
            return Ok(Fenced::Prove(prior, proof));
        };
        if let Some(acceptance) = newly_accepted(&prior.task, &task) {
            if prior.version != acceptance.version {
                return Err(StoreError::StaleTask.into());
            }
            state.verify_report_artifact(&prior.task, &acceptance.artifact, false)?;
            if !matches!(proved, Some((_, Proof::NoOpenPull(_)))) {
                drop(state);
                let branches = self.report_completion_branches(&prior.task).await?;
                return Ok(Fenced::Prove(prior, Proof::NoOpenPull(branches)));
            }
            self.require_idle_report_worker(&state, &prior.task)?;
        }
        let audit = command_audit(
            &state,
            command,
            &prior.task,
            &task,
            &observation.forge,
            authority,
        )?;
        let version = if amendment {
            self.commit_amendment(&mut state, &prior, &mut task, audit, scope, caller)?
        } else if explicit_move || prior.task != task {
            self.commit(&mut state, &prior, &task, &audit, None)?
        } else {
            prior.version
        };
        Ok(Fenced::Committed(TaskRow {
            task,
            version,
            number: prior.number,
        }))
    }

    /// Accept an idempotent report only for the current unrevoked run.
    ///
    /// # Errors
    /// Returns an error for a stale credential, an invalid or conflicting report,
    /// or a failed write.
    pub async fn report(
        &self,
        id: &str,
        instance: &str,
        credential: &[u8; 32],
        mut report: Report,
    ) -> Result<(), ServiceError> {
        let _fence = self.report_fence(id).await;
        self.storage.database().verify()?;
        if let Report::WaveComplete(wave) = report {
            return self
                .record_batch_callback(id, instance, credential, wave)
                .await;
        }
        if let Report::Work(work) = &report {
            self.verify_batch_publication(id, instance, credential, &work.pull_request)
                .await?;
        }
        let mut state = self.state.lock().await;
        let prior = self.lookup(&state, id)?;
        let mut task = prior.task.clone();
        if task.replay_report(instance, credential, &report)? {
            return Ok(());
        }
        let current = task.authenticate_run(instance, credential)?;
        if current.last_send_at_ms().is_none() && state.store.batch_execution(id)?.is_some() {
            return Err(CommandError::InvalidReportCredential.into());
        }

        if let Report::ReportReady(delivery) = &report
            && current.report().is_none()
        {
            if delivery.summary.trim().is_empty() {
                return Err(ServiceError::ReportInput(
                    "report_ready requires a summary".into(),
                ));
            }
            if let Some(artifact) = &delivery.artifact {
                state.verify_report_artifact(&task, artifact, true)?;
            } else if task
                .report_task()
                .is_some_and(|report| report.lane.is_some())
            {
                return Err(ServiceError::ReportInput(
                    "report_ready for a lane requires its artifact".into(),
                ));
            } else if delivery
                .headline
                .as_ref()
                .is_none_or(|headline| headline.trim().is_empty())
            {
                return Err(ServiceError::ReportInput(
                    "report_ready without a lane requires a headline".into(),
                ));
            }
        }
        if let Report::Work(work) = &mut report
            && current.launch().role == Role::Worker
            && task.report_task().is_none()
        {
            let identity = task.identity();
            let branches = Branches::new(
                &identity.repository,
                &identity.base,
                &format!("ns-{}", identity.id),
            )?;
            let recorded = task.pull_request();
            let url = work.pull_request.url.as_str();
            let reported_url = if recorded.is_some() {
                url.split_once(['?', '#']).map_or(url, |(url, _)| url)
            } else {
                url
            };
            let target = branches.target(reported_url).map_err(|_| {
                ServiceError::ReportInput(
                    "work report requires a GitHub pull request URL in the task repository".into(),
                )
            })?;
            if let Some(pr) = recorded {
                if branches.target(&pr.url)? != target {
                    return Err(ServiceError::ReportInput(format!(
                        "work report must name the task's existing pull request ({})",
                        pr.url
                    )));
                }
                work.pull_request.url.clone_from(&pr.url);
            }
        }
        task.record_report(instance, credential, report)?;
        if task != prior.task {
            let mut audit = event("reported");
            if let Some(Report::Work(work)) = task.run().and_then(nucleus_core::Run::report) {
                // The full work report stays in history, so a later stage can read it
                // without an observed pull request.
                let mut detail = serde_json::json!({ "workReport": work });
                if let Some(summary) = &work.summary {
                    detail["workerSummary"] = serde_json::json!(summary);
                }
                audit.detail = detail.to_string();
            }
            self.commit(&mut state, &prior, &task, &audit, None)?;
        }
        Ok(())
    }

    fn lookup(&self, state: &State, id: &str) -> Result<TaskRow, ServiceError> {
        let row = state.store.row(id)?.ok_or(ServiceError::Missing)?;
        self.task_scope(row.task.identity())?;
        Ok(row)
    }

    async fn fence(&self, id: &str) -> OwnedMutexGuard<()> {
        self.task_fence(id).await.lock_owned().await
    }

    /// The task fence, or `None` while its holder waits on the work volume. A run
    /// callback never waits for that: no host write is in flight then, and the
    /// holder's next effect rechecks the row.
    async fn report_fence(&self, id: &str) -> Option<OwnedMutexGuard<()>> {
        tokio::select! {
            biased;
            fence = self.fence(id) => Some(fence),
            () = self.volume.waiting(id) => None,
        }
    }

    async fn task_fence(&self, id: &str) -> Arc<Mutex<()>> {
        let mut state = self.state.lock().await;
        Arc::clone(state.fences.entry(id.into()).or_default())
    }

    async fn effect(&self, expected: &TaskRow) -> Result<OwnedMutexGuard<()>, ServiceError> {
        let id = &expected.task.identity().id;
        let fence = self.fence(id).await;
        if self.task(id).await? != *expected {
            return Err(StoreError::StaleTask.into());
        }
        Ok(fence)
    }

    fn worktrees(&self) -> Worktrees<'_> {
        let worktrees = Worktrees::new(
            &self.storage,
            &self.git,
            Redactor::new([], RedactionRules::common()),
        );
        #[cfg(test)]
        let worktrees = worktrees.with_git_timeout(Duration::from_mins(2));
        worktrees
    }

    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path is not general over the checkout's lifetime"
    )]
    async fn observe_checkout(&self, checkout: &Checkout<'_>) -> Result<Workspace, WorkError> {
        self.checkout_job(
            checkout,
            "observing the task checkout",
            volume::Limit::Check,
            |checkout| checkout.observe(),
        )
        .await
    }

    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path is not general over the checkout's lifetime"
    )]
    async fn observe_checkout_for_retirement(
        &self,
        checkout: &Checkout<'_>,
    ) -> Result<Workspace, WorkError> {
        self.checkout_job(
            checkout,
            "observing the task checkout",
            volume::Limit::Check,
            |checkout| checkout.observe_for_retirement(),
        )
        .await
    }

    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path is not general over the checkout's lifetime"
    )]
    async fn observe_checkout_for_terminal_retirement(
        &self,
        checkout: &Checkout<'_>,
    ) -> Result<nucleus_work::TerminalWorkspace, ServiceError> {
        self.checkout_job(
            checkout,
            "observing the task checkout",
            volume::Limit::Check,
            |checkout| checkout.observe_terminal_retirement(),
        )
        .await
        .map_err(|error| match error {
            WorkError::WrongCheckout => ServiceError::CheckoutUnproved(
                "The checkout's Git ownership could not be verified.",
            ),
            WorkError::MissingIndex => {
                ServiceError::CheckoutUnproved("The checkout's Git index is missing.")
            }
            WorkError::Git {
                source: longhorn_git_workspace::GitFailure::NotWorktree { .. },
                ..
            } => ServiceError::CheckoutUnproved("The checkout is not usable as a Git worktree."),
            error => error.into(),
        })
    }

    fn save<'a>(
        &'a self,
        prior: &'a TaskRow,
        task: Task,
        audit: &'a EventDraft,
    ) -> impl std::future::Future<Output = Result<TaskRow, ServiceError>> + 'a {
        self.save_with(prior, task, audit, |_| Ok(None))
    }

    async fn save_with(
        &self,
        prior: &TaskRow,
        task: Task,
        audit: &EventDraft,
        before_commit: impl FnOnce(
            &State,
        )
            -> Result<Option<(CheckoutCleanup, CheckoutObject)>, ServiceError>,
    ) -> Result<TaskRow, ServiceError> {
        if prior.task == task {
            return Ok(prior.clone());
        }
        self.storage.database().verify()?;
        let version = {
            let mut state = self.state.lock().await;
            let cleanup = before_commit(&state)?;
            self.commit_with_cleanup(&mut state, prior, &task, audit, None, cleanup)?
        };
        if task.run().is_none()
            && let Some(run) = prior.task.run()
        {
            self.clear_ticket(&task.identity().id, run).await;
        }
        Ok(TaskRow {
            task,
            version,
            number: prior.number,
        })
    }

    fn commit_amendment(
        &self,
        state: &mut State,
        prior: &TaskRow,
        task: &mut Task,
        mut audit: EventDraft,
        scope: &ControllerScope,
        (authority, task_planner): (&Authority, bool),
    ) -> Result<i64, ServiceError> {
        use nucleus_core::profiles::BriefPolicy;

        let before = BriefPolicy::parse(&prior.task.brief().text).unwrap_or_default();
        let after = before.amended(&task.brief().text)?;
        let reason = after.merge_hold_reason();
        if before.merge_hold_reason() != reason {
            task.set_brief_merge_hold(reason, authority, task_planner, now_ms())?;
            audit.kind = "brief_merge_hold_changed".into();
        }
        let Some(ids) = self.amended_dependencies(
            state,
            scope,
            &prior.task,
            &before.depends_on,
            &after.depends_on,
        )?
        else {
            return self.commit(state, prior, task, &audit, None);
        };
        audit.detail = serde_json::json!({ "prerequisites": ids }).to_string();
        note_mcp_actor(&mut audit, authority);
        let version = state
            .edit_board_dependency(task, |store, clock| {
                store.save_brief_with_dependencies(prior, task, &audit, &ids, Some(clock))
            })
            .map_err(|error| dependencies::describe_dependency_error(state, scope, error))?;
        self.task_committed(state, prior, task, &audit, version);
        Ok(version)
    }

    fn commit(
        &self,
        state: &mut State,
        prior: &TaskRow,
        task: &Task,
        audit: &EventDraft,
        subscription_group: Option<&str>,
    ) -> Result<i64, ServiceError> {
        self.commit_with_cleanup(state, prior, task, audit, subscription_group, None)
    }

    fn commit_with_cleanup(
        &self,
        state: &mut State,
        prior: &TaskRow,
        task: &Task,
        audit: &EventDraft,
        subscription_group: Option<&str>,
        cleanup: Option<(CheckoutCleanup, CheckoutObject)>,
    ) -> Result<i64, ServiceError> {
        let audit = presentation::decorate(&prior.task, task, audit, &state.store)?;
        let allowance = state.allowance_transition(&prior.task, task, &audit.kind);
        let (wait, state_changed) = state.task_wait_transition(&prior.task, task)?;
        let version = if let Some(cleanup) = cleanup {
            state.store.save_accounted_with_checkout_cleanup(
                prior,
                task,
                &audit,
                allowance,
                state_changed,
                cleanup,
            )?
        } else {
            state.store.save_accounted(
                prior,
                task,
                &audit,
                subscription_group,
                allowance,
                state_changed,
            )?
        };
        state.apply_task_wait(task, wait, state_changed);
        if subscription_group.is_some() {
            self.profile_usage_changes.send_replace(());
        }
        self.task_committed(state, prior, task, &audit, version);
        Ok(version)
    }

    fn task_committed(
        &self,
        state: &mut State,
        prior: &TaskRow,
        task: &Task,
        audit: &EventDraft,
        version: i64,
    ) {
        let id = &task.identity().id;
        if let Some(run) = task.run() {
            let prior_run = prior.task.run();
            let new_instance =
                prior_run.map(|prev| &prev.launch().instance) != Some(&run.launch().instance);
            let sent = run
                .last_send_at_ms()
                .filter(|ts| prior_run.and_then(nucleus_core::Run::last_send_at_ms) != Some(*ts));
            let audit_at = matches!(audit.kind.as_str(), "host_send" | "run_reserved")
                .then(|| u64::try_from(audit.at).ok())
                .flatten()
                .unwrap_or(0);
            if let Some(ts) = sent {
                state.record_project_dispatch(&task.identity().repository, ts.max(audit_at));
            } else if new_instance {
                state.record_project_dispatch(
                    &task.identity().repository,
                    run.launch().started_at.max(audit_at),
                );
            }
        } else if let Some(prev_run) = prior.task.run() {
            let ts = prev_run
                .last_send_at_ms()
                .unwrap_or(prev_run.launch().started_at);
            state.seed_project_dispatch(&task.identity().repository, ts);
        }
        if prior.task.phase() != task.phase() || prior.task.brief() != task.brief() {
            self.wake_dependents(state, id);
        }
        self.retire_native_decision(state, prior);
        if let Some(commit) = presentation::landing(&prior.task, task, audit) {
            self.merges.landed(task.identity().clone(), commit);
        }
        self.track(state, task);
        state.clear_stale_role_observation(&prior.task, task);
        let shard = self.publish_batch_progress(state, id).unwrap_or(false);
        if shard
            && task.run().is_none()
            && task.hold().is_none()
            && task.question().is_none()
            && matches!(
                task.phase(),
                Phase::Queued | Phase::Working | Phase::Reviewing
            )
        {
            let _ = state.enqueue_capacity(task);
        }
        if titles::phase_label(&prior.task) != titles::phase_label(task)
            || prior.task.brief() != task.brief()
        {
            self.desire_phase_title(state, task, prior.number);
        } else {
            self.desire_title(state, task, prior.number);
        }
        if !shard
            && let Ok(ids) = state.store.batch_execution_ids(id)
            && !ids.is_empty()
        {
            let _ = self.wake_batch_executions(state, &ids);
        }
        state.schedule.reset_workspace(id);
        state.schedule.reset_failures(id);
        state.observed_forge.remove(id);
        state.forge_requested.remove(id);
        state.activity.remove(id);
        let reweighed = prior.task.brief() != task.brief() && prior.task.weight() != task.weight();
        state.reconcile_slot_reservation(task, reweighed);
        if (prior.task.queue_priority() != task.queue_priority() || reweighed)
            && state.remove_capacity_waiter(id)
        {
            let _ = state.enqueue_capacity(task);
        }
        if occupied_slot(&prior.task) != occupied_slot(task) || (occupied_slot(task) && reweighed) {
            state.wake_capacity(Instant::now());
        }
        if task.run().is_none()
            && task.hold().is_none()
            && task.question().is_none()
            && !task.phase().is_terminal()
            && (prior.task.hold().is_some() || prior.task.question().is_some())
            && !state.store.dependency_blocked(id).unwrap_or(true)
            && !state.has_open_usage_decision(task).unwrap_or(true)
        {
            let _ = state.enqueue_capacity(task);
        }
        self.wake_task(
            state,
            id,
            version,
            commit_priority(&prior.task, task, audit),
        );
    }

    async fn observe_commands(
        &self,
        row: &TaskRow,
        forge: &Observed<Forge>,
    ) -> Result<(), ServiceError> {
        let id = &row.task.identity().id;
        let mut state = self.state.lock().await;
        if self.lookup(&state, id)?.version != row.version {
            return Err(StoreError::StaleTask.into());
        }
        let prior = match forge {
            Observed::Known(forge) => {
                state.forge_requested.remove(id);
                state
                    .observed_forge
                    .insert(id.clone(), (row.version, forge.clone()))
            }
            Observed::Unknown => state.observed_forge.remove(id),
        };
        if prior.as_ref() != state.observed_forge.get(id) {
            self.publish_detail(id, row.version);
        }
        Ok(())
    }

    fn forge_backoff(&self) -> Duration {
        Duration::from_millis(
            self.forge_until
                .load(Ordering::Relaxed)
                .saturating_sub(now_ms()),
        )
    }

    async fn recheck_effect(&self, row: &TaskRow, wait: WaitReason) {
        let (delay, _) = schedule::retry(Some(wait));
        self.state.lock().await.schedule.wake(
            &row.task.identity().id,
            Instant::now() + delay,
            Priority::Effect.for_phase(row.task.phase()),
        );
        self.wake.notify_one();
    }

    async fn observe_activity(
        &self,
        row: &TaskRow,
        activity: Option<RunActivity>,
    ) -> Result<(), ServiceError> {
        let id = &row.task.identity().id;
        let mut state = self.state.lock().await;
        let current = self.lookup(&state, id)?;
        let instance = |row: &TaskRow| row.task.run().map(|run| run.launch().instance.clone());
        if current.version != row.version || instance(&current) != instance(row) {
            return Err(StoreError::StaleTask.into());
        }
        let observed =
            activity
                .zip(instance(row))
                .map(|(activity, instance)| presentation::ActivityAt {
                    version: row.version,
                    instance,
                    activity,
                });
        if state.activity.get(id) != observed.as_ref() {
            match observed {
                Some(observed) => {
                    state.activity.insert(id.clone(), observed);
                }
                None => {
                    state.activity.remove(id);
                }
            }
            self.publish_detail(id, row.version);
        }
        Ok(())
    }

    fn wake_task(&self, state: &mut State, id: &str, version: i64, priority: Priority) {
        state.schedule.wake(id, Instant::now(), priority);
        self.title_wake.notify_one();
        self.wake.notify_one();
        self.publish(id, version);
    }

    fn publish(&self, id: &str, version: i64) {
        self.publish_change(id, version, false);
    }

    fn publish_detail(&self, id: &str, version: i64) {
        self.publish_change(id, version, true);
    }

    fn publish_change(&self, id: &str, version: i64, detail_only: bool) {
        let _ = self.changes.send(TaskChange {
            task_id: id.into(),
            version,
            detail_only,
        });
    }
}

pub(crate) fn pull_merge_attempts(
    store: &Store,
    task: &Task,
) -> Result<Option<MergeAttempts>, StoreError> {
    task.pull_request()
        .map(|pr| store.merge_attempts(&task.identity().id, &pr.url, &pr.head))
        .transpose()
        .map(Option::flatten)
}

fn command_event(task: &Task, command: &Command) -> &'static str {
    match command {
        Command::Answer(nucleus_core::Answer::Work(_))
            if matches!(
                task.question(),
                Some(nucleus_core::Question::BatchExceptions { .. })
            ) =>
        {
            "batch_exception_retry"
        }
        Command::Answer(nucleus_core::Answer::Retry) if inbox::asks_to_merge(task) => {
            MERGE_RETRY_AUTHORIZED
        }
        Command::Answer(nucleus_core::Answer::Extend) => "allowance_extended",
        _ => "command",
    }
}

/// The report acceptance this command records as it completes the task.
fn newly_accepted<'a>(prior: &Task, task: &'a Task) -> Option<&'a ReportAcceptance> {
    task.report_task()
        .and_then(|report| report.acceptance.as_ref())
        .filter(|_| prior.phase() != Phase::Done && task.phase() == Phase::Done)
}

fn note_mcp_actor(audit: &mut EventDraft, authority: &Authority) {
    let Authority::Planner { actor } = authority else {
        return;
    };
    if !crate::web::mcp_tokens::is_mcp_actor(actor) {
        return;
    }
    if audit.detail.trim().is_empty() {
        audit.detail = serde_json::json!({ "actor": actor }).to_string();
    } else if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&audit.detail)
        && let Some(map) = value.as_object_mut()
    {
        map.entry("actor")
            .or_insert_with(|| serde_json::json!(actor));
        audit.detail = value.to_string();
    }
}

fn command_audit(
    state: &State,
    command: &Command,
    prior: &Task,
    task: &Task,
    forge: &Observed<Forge>,
    authority: &Authority,
) -> Result<EventDraft, StoreError> {
    let returned = prior
        .report_task()
        .and_then(|report| report.delivery.as_ref())
        .filter(|_| matches!(command, Command::MoveWork { .. }));
    let mut audit = event(command_event(prior, command));
    if matches!(command, Command::Move(Phase::Reviewing))
        && state
            .store
            .batch_execution(&prior.identity().id)?
            .is_some_and(|shard| shard.phase == nucleus_core::batch::ShardPhase::PrReviewing)
    {
        audit.kind = "batch_force_pr_review".into();
    }
    if let Some(nucleus_core::Question::BatchExceptions { head, .. }) = prior.question() {
        match command {
            Command::Answer(nucleus_core::Answer::Accept { reason, .. }) => {
                audit = event("batch_exceptions_accepted");
                audit.detail = serde_json::json!({ "head": head, "reason": reason }).to_string();
            }
            Command::Answer(nucleus_core::Answer::Work(instruction)) => {
                audit.detail =
                    serde_json::json!({ "head": head, "instruction": instruction }).to_string();
            }
            _ => {}
        }
    }
    if audit.kind == MERGE_RETRY_AUTHORIZED
        && let Some(detail) = inbox::merge_retry_detail(prior)
    {
        audit.detail = detail.to_string();
    }
    if let Some(acceptance) = newly_accepted(prior, task) {
        audit = event("report_only_completed");
        audit.detail = serde_json::json!({ "acceptance": acceptance }).to_string();
    } else if let Some(delivery) = returned {
        audit = event("report_returned_to_work");
        audit.detail = serde_json::json!({
            "artifact": delivery.artifact, "summary": delivery.summary,
            "instruction": task.report_task().and_then(|report| report.instruction.as_deref()),
        })
        .to_string();
    } else if prior.phase() != task.phase() && matches!(task.phase(), Phase::Closing | Phase::Done)
    {
        presentation::note_merge(&mut audit, forge);
    }
    note_mcp_actor(&mut audit, authority);
    if prior.phase() != task.phase() && state.store.task_runway_link(&task.identity().id)?.is_some()
    {
        let mut detail =
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&audit.detail)
                .unwrap_or_default();
        detail.insert(
            "runwayActor".into(),
            serde_json::json!(planning::stamp(authority).actor),
        );
        audit.detail = serde_json::Value::Object(detail).to_string();
    }
    Ok(audit)
}

fn check_amendment(
    task: &Task,
    command: &Command,
    expected: Option<u64>,
) -> Result<(), ServiceError> {
    if let Command::Amend(text) = command {
        if expected.is_some_and(|version| version != task.brief().version) {
            return Err(ServiceError::BriefConflict);
        }
        check_brief_size(text.len())?;
    }
    Ok(())
}

/// The decoded UTF-8 byte limit for a new or replacement task brief.
pub const MAX_BRIEF_BYTES: usize = 65_536;

/// Check the size of a submitted brief. An existing stored brief remains readable.
///
/// # Errors
/// Returns the actual size and limit when the submitted brief is too large.
pub fn check_brief_size(bytes: usize) -> Result<(), ServiceError> {
    if bytes > MAX_BRIEF_BYTES {
        return Err(ServiceError::BriefTooLarge { bytes });
    }
    Ok(())
}

fn workspace_cause(result: &Result<Action, ServiceError>) -> String {
    use longhorn_git_workspace::GitFailure;
    let cause = match result {
        Err(error @ ServiceError::CloseoutQuiet) => {
            return format!("{error}. Check the task threads, then use Recheck.");
        }
        Err(error @ ServiceError::CloseoutLeftover(_)) => return format!("{error}."),
        Err(ServiceError::Workspace(WorkError::Git {
            source: GitFailure::NotWorktree { .. },
            ..
        })) => "The task path is occupied and could not be verified as a Git checkout".into(),
        Err(ServiceError::Workspace(WorkError::Git {
            operation, source, ..
        })) => {
            let failure = match source {
                GitFailure::TimedOut { .. } => "timed out",
                GitFailure::Unavailable { .. } => "could not complete",
                _ => "failed",
            };
            format!("{operation} {failure}")
        }
        Err(ServiceError::Workspace(error)) => error.to_string(),
        _ => "The task checkout could not be verified".into(),
    };
    format!("{cause}. Check the checkout. Use Recheck after the repair.")
}

fn task_wait(
    row: &TaskRow,
    result: &Result<Action, ServiceError>,
) -> (Option<WaitReason>, Option<WaitDetail>) {
    use WaitReason as Wait;
    let pre_wire = |cause| (Some(Wait::HostUnknown), Some(WaitDetail::BeforeSend(cause)));
    let observation = |wait, cause| (Some(wait), Some(WaitDetail::Observation(cause)));
    match result {
        Err(
            error @ (ServiceError::ArchiveEvidence(_)
            | ServiceError::CheckoutRetained(_)
            | ServiceError::ReportCheckout(_)),
        ) => (
            Some(Wait::Stopping),
            Some(WaitDetail::Blocked(error.to_string())),
        ),
        Err(ServiceError::ParentHoldBackoff { .. }) => observation(
            Wait::HostUnknown,
            "The T3 task turn ended in under a second. The next hold is scheduled automatically.",
        ),
        Ok(Action::Wait(Wait::HostObservationBlocked)) => observation(
            Wait::HostObservationBlocked,
            "The T3 task turn failed. Open the task thread to check, then update the task to retry.",
        ),
        Err(ServiceError::ParentNotSent { .. }) => pre_wire(None),
        Err(error @ ServiceError::ParentDeliveryBlocked(_)) => (
            Some(Wait::HostObservationBlocked),
            Some(WaitDetail::Blocked(error.to_string())),
        ),
        Err(error @ ServiceError::ParentBindingBlocked(_)) => (
            Some(Wait::ParentBindingBlocked),
            Some(WaitDetail::Blocked(error.to_string())),
        ),
        Err(ServiceError::ParentRetry { source, .. }) => (
            Some(Wait::HostUnknown),
            Some(WaitDetail::Observation(
                if matches!(source, HostError::ParentHoldRejected) {
                    "T3 rejected the task turn. A new attempt is scheduled."
                } else {
                    "Waiting for T3 task-turn confirmation."
                },
            )),
        ),
        Err(ServiceError::Host(error)) => host_wait(row, error),
        Ok(Action::Wait(Wait::HostUnknown)) if row.task.run().is_some_and(unsent) => pre_wire(None),
        Ok(Action::Wait(Wait::HostUnknown))
            if row
                .task
                .run()
                .is_some_and(|run| run.report().is_none() && run.last_send_at_ms().is_some()) =>
        {
            observation(Wait::HostUnknown, "Waiting for delivery confirmation.")
        }
        Err(ServiceError::Workspace(WorkError::Storage(_))) => {
            observation(Wait::WorkspaceUnknown, VOLUME_WAIT)
        }
        Err(error @ ServiceError::CloseoutLeftover(_)) => (
            Some(Wait::WorkspaceUnknown),
            Some(WaitDetail::Blocked(format!("{error}."))),
        ),
        Err(ServiceError::CloseoutQuiet) => observation(
            Wait::WorkspaceUnknown,
            "Waiting for T3 to show all task threads are idle.",
        ),
        Err(ServiceError::Workspace(_)) => (Some(Wait::WorkspaceUnknown), None),
        Err(ServiceError::ReviewPublication(error)) => {
            let (wait, detail) = error.wait();
            (Some(wait), Some(detail))
        }
        Err(ServiceError::Forge(
            error @ (ForgeError::UnpublishedMerge | ForgeError::UnverifiedSource),
        )) => (
            Some(Wait::ExternalMergeBlocked),
            Some(WaitDetail::Blocked(format!(
                "{error}. Use Recheck after the repair."
            ))),
        ),
        Err(ServiceError::Forge(ForgeError::BaseChanged)) => observation(
            Wait::ForgeBaseChanged,
            "The pull request base changed on GitHub.",
        ),
        Err(ServiceError::Forge(_) | ServiceError::ReviewTransitionDeferred { .. }) => {
            (Some(Wait::ForgeUnknown), None)
        }
        Err(ServiceError::InboxUnavailable { .. }) => (Some(Wait::Question), None),
        Err(ServiceError::DeferredRepositoryBinding) => observation(
            Wait::HostUnknown,
            "Waiting for T3 to discover the registered repository checkout.",
        ),
        Ok(Action::Wait(Wait::DispatchPaused)) => {
            observation(Wait::DispatchPaused, "Waiting for Dispatch to resume.")
        }
        Err(error) if let Some((reason, detail)) = profiles::refusal(error) => {
            (Some(reason), Some(detail))
        }
        Ok(Action::Wait(reason)) => (Some(*reason), None),
        Ok(_) => (None, None),
        Err(error) => unmapped_wait(error),
    }
}

fn host_wait(row: &TaskRow, error: &HostError) -> (Option<WaitReason>, Option<WaitDetail>) {
    if row.task.phase().is_terminal() && matches!(error, HostError::Binding(_)) {
        return (
            Some(WaitReason::ParentBindingBlocked),
            Some(WaitDetail::Archive(error.to_string())),
        );
    }
    if matches!(error, HostError::RoleReplyPending { .. }) {
        return (
            Some(WaitReason::Starting),
            Some(WaitDetail::Observation(
                "Waiting for T3 to confirm the role assignment.",
            )),
        );
    }
    let cause = match error {
        HostError::Authentication => Some("T3 rejected the configured credential."),
        HostError::Unavailable => Some("Couldn’t reach T3. Checking again."),
        HostError::Timeout => Some("T3 didn’t respond in time. Checking again."),
        HostError::ProcessCoverage(failure) => Some(process_check_detail(*failure)),
        _ => None,
    };
    let detail = if row.task.run().is_none_or(unsent) {
        WaitDetail::BeforeSend(cause)
    } else {
        WaitDetail::Observation(cause.unwrap_or("Waiting for T3."))
    };
    (Some(WaitReason::HostUnknown), Some(detail))
}

fn keeps_slot_reservation(result: &Result<Action, ServiceError>, wait: Option<WaitReason>) -> bool {
    wait == Some(WaitReason::Starting)
        || matches!(
            result,
            Ok(Action::Advance(Phase::Working) | Action::Launch { .. })
                | Err(ServiceError::Store(StoreError::StaleTask)
                    | ServiceError::EffectInProgress
                    | ServiceError::ParentRetry { .. })
        )
}

/// An error with no more specific wait still names its cause, except where a
/// later pass reads the newer row or free fence.
fn unmapped_wait(error: &ServiceError) -> (Option<WaitReason>, Option<WaitDetail>) {
    if matches!(
        error,
        ServiceError::Store(StoreError::StaleTask) | ServiceError::EffectInProgress
    ) {
        return (None, None);
    }
    let cause = error_cause(error);
    let cause = format!(
        "{}. Use Recheck after the repair.",
        cause.trim_end_matches('.')
    );
    (
        Some(WaitReason::EngineBlocked),
        Some(WaitDetail::Blocked(cause)),
    )
}

fn error_cause(error: &ServiceError) -> String {
    match error {
        ServiceError::Project => "The task's project checkout can't be used. Check its path, base branch and origin against Projects settings".into(),
        error => error.to_string(),
    }
}

/// Failures which the next few seconds are unlikely to clear: a step with no
/// known wait, and a finished task's retained checkout.
fn backs_off(task: &Task, wait: Option<WaitReason>, result: &Result<Action, ServiceError>) -> bool {
    wait == Some(WaitReason::EngineBlocked)
        || task.phase().is_terminal()
            && matches!(
                result,
                Err(ServiceError::CheckoutRetained(_) | ServiceError::ReportCheckout(_))
            )
}

const VOLUME_WAIT: &str = "The work volume or layout cannot be verified. Checking again.";

fn volume_unavailable(result: &Result<Action, ServiceError>) -> bool {
    matches!(result, Err(ServiceError::Workspace(WorkError::Storage(_))))
}

/// The write or removal which keeps this task waiting, and when it began.
fn held_call(result: &Result<Action, ServiceError>) -> Option<(&StorageError, std::time::Instant)> {
    match result {
        Err(ServiceError::Workspace(WorkError::Storage(
            held @ StorageError::CallHeld { since, .. },
        ))) => Some((held, *since)),
        _ => None,
    }
}

fn unsent(run: &nucleus_core::Run) -> bool {
    !run.revoked() && run.last_send_at_ms().is_none() && run.report().is_none()
}

fn record_incomplete_observation(
    state: &mut State,
    row: &TaskRow,
    result: &Result<Action, ServiceError>,
) -> Result<(), StoreError> {
    let id = &row.task.identity().id;
    if let Err(ServiceError::Host(error)) = result {
        let checkpoint = match error {
            HostError::ProcessCoverage(nucleus_hosts::ProcessEvidenceFailure::Cwd { pid }) => {
                Some(("cwd_followup", Some(*pid)))
            }
            HostError::HeldThreadMissing { .. } => Some(("retained_thread_read", None)),
            _ => None,
        };
        if let Some((checkpoint, pid)) = checkpoint {
            let mut audit = event("host_observation_incomplete");
            audit.detail = serde_json::json!({"version":row.version, "stage":checkpoint,
                "pid":pid, "reason":error.to_string()})
            .to_string();
            state.store.claim_task_effect(id, &audit, false)?;
        }
    }
    Ok(())
}

fn process_check_detail(failure: nucleus_hosts::ProcessEvidenceFailure) -> &'static str {
    use nucleus_hosts::ProcessEvidenceFailure;
    match failure {
        ProcessEvidenceFailure::Timeout => "The local process check timed out. Checking again.",
        ProcessEvidenceFailure::Truncated => {
            "The local process listing was cut short. Checking again."
        }
        ProcessEvidenceFailure::Scope => {
            "Couldn’t verify the checkout and scratch paths. Checking again."
        }
        ProcessEvidenceFailure::Incomplete | ProcessEvidenceFailure::Cwd { .. } => {
            "Checking whether the checkout is idle."
        }
    }
}

fn commit_priority(prior: &Task, task: &Task, audit: &EventDraft) -> Priority {
    if matches!(
        task.phase(),
        Phase::Closing | Phase::Done | Phase::Cancelled
    ) {
        return Priority::Closeout;
    }
    if (task.phase() != prior.phase() && task.phase() == Phase::Merging)
        || (task.run().is_some_and(nucleus_core::Run::revoked)
            && !prior.run().is_some_and(nucleus_core::Run::revoked))
    {
        return Priority::Effect;
    }
    match audit.kind.as_str() {
        "command" | "brief_merge_hold_changed" | "reported" => Priority::Wake,
        "queue_admitted"
        | "run_reserved"
        | "host_send"
        | "run_revoked"
        | "review_rejected_awaiting_archive"
        | "question_asked"
        | "question_delivery" => Priority::Effect,
        _ => Priority::Decision,
    }
}

impl State {
    /// Dispatch which was never configured is running.
    fn dispatch_mode(&self) -> DispatchMode {
        self.settings
            .dispatch
            .as_ref()
            .map_or(DispatchMode::Running, |dispatch| dispatch.mode)
    }

    /// Removal keeps a finished task as history which routes nowhere.
    fn retired_with_project(&self, task: &Task) -> Result<bool, StoreError> {
        Ok(task.phase().is_terminal() && self.store.task_project_removed(&task.identity().id)?)
    }

    fn recheckable(&self, task: &Task) -> bool {
        let id = &task.identity().id;
        task.hold().is_none()
            && !task.phase().is_terminal()
            && match self.wait_reason(id) {
                Some(
                    WaitReason::WorkspaceBlocked
                    | WaitReason::ExternalMergeBlocked
                    | WaitReason::ParentBindingBlocked
                    | WaitReason::ReviewPublicationBlocked
                    | WaitReason::EngineBlocked,
                ) => true,
                Some(WaitReason::HostObservationBlocked) => {
                    matches!(self.wait_detail(id), Some(WaitDetail::Blocked(_)))
                }
                _ => false,
            }
    }

    fn can_change_queue_priority(&self, task: &Task) -> bool {
        !task.phase().is_terminal()
            && (task.phase() == Phase::Queued
                || self.wait_reason(&task.identity().id) == Some(WaitReason::Capacity))
    }

    fn wait_reason(&self, id: &str) -> Option<WaitReason> {
        self.waits.get(id).and_then(|wait| wait.reason)
    }

    fn wait_detail(&self, id: &str) -> Option<&WaitDetail> {
        self.waits.get(id).and_then(|wait| wait.detail.as_ref())
    }

    fn enqueue_capacity(&mut self, task: &Task) -> Result<(), StoreError> {
        let id = &task.identity().id;
        if self.slot_reservations.contains_key(id) {
            return Ok(());
        }
        if !self
            .capacity_waiters
            .iter()
            .any(|(_, _, _, waiting)| waiting == id)
        {
            self.capacity_waiters.insert((
                std::cmp::Reverse(task.weight().is_heavy()),
                task.queue_priority(),
                self.store.admission_order(id)?,
                id.clone(),
            ));
        }
        Ok(())
    }

    fn reserve_slot(&mut self, task: &Task) {
        if occupied_slot(task) {
            return;
        }
        let id = &task.identity().id;
        self.remove_capacity_waiter(id);
        self.slot_reservations.insert(
            id.clone(),
            SlotReservation {
                repository: task.identity().repository.to_ascii_lowercase(),
                weight: task.weight(),
            },
        );
    }

    fn release_slot(&mut self, id: &str) -> bool {
        self.slot_reservations.remove(id).is_some()
    }

    fn clear_stale_role_observation(&mut self, prior: &Task, task: &Task) {
        let id = &task.identity().id;
        let sent_now = prior
            .run()
            .and_then(nucleus_core::Run::last_send_at_ms)
            .is_none()
            && task
                .run()
                .and_then(nucleus_core::Run::last_send_at_ms)
                .is_some();
        if task.run().is_none_or(nucleus_core::Run::revoked)
            || task.run().map(|run| &run.launch().instance)
                != prior.run().map(|run| &run.launch().instance)
            || sent_now
        {
            self.role_observations.remove(id);
            self.quiet_roles.remove(id);
        }
    }

    fn reconcile_slot_reservation(&mut self, task: &Task, reweighed: bool) {
        let id = &task.identity().id;
        if occupied_slot(task) {
            self.slot_reservations.remove(id);
        } else if task.phase().is_terminal()
            || task.phase() == Phase::Queued
            || task.hold().is_some()
            || task.question().is_some()
        {
            if self.release_slot(id) {
                self.wake_capacity(Instant::now());
            }
        } else if reweighed && let Some(reservation) = self.slot_reservations.get_mut(id) {
            reservation.weight = task.weight();
            self.wake_capacity(Instant::now());
        }
    }

    fn slot_occupancy_with_reservations(&self) -> Result<nucleus_store::SlotOccupancy, StoreError> {
        let mut occupancy = self.store.slot_occupancy()?;
        for reservation in self.slot_reservations.values() {
            occupancy.slots.add(reservation.weight);
            let entry = occupancy
                .repositories
                .entry(reservation.repository.clone())
                .or_default();
            entry.running = entry.running.saturating_add(1);
        }
        Ok(occupancy)
    }

    fn reserved_project_slots(&self, except: &str, repositories: &[String]) -> u32 {
        self.slot_reservations
            .iter()
            .filter(|(id, reservation)| {
                id.as_str() != except
                    && repositories
                        .iter()
                        .any(|repo| repo.eq_ignore_ascii_case(&reservation.repository))
            })
            .count()
            .try_into()
            .unwrap_or(u32::MAX)
    }

    fn remove_capacity_waiter(&mut self, id: &str) -> bool {
        let before = self.capacity_waiters.len();
        self.capacity_waiters
            .retain(|(_, _, _, waiting)| waiting != id);
        self.capacity_waiters.len() != before
    }

    fn record_project_dispatch(&mut self, repository: &str, at_ms: u64) {
        self.dispatch_seq = self.dispatch_seq.saturating_add(1);
        let origin = repository.to_ascii_lowercase();
        let next = (at_ms, self.dispatch_seq);
        self.last_dispatched
            .entry(origin)
            .and_modify(|current| {
                if next > *current {
                    *current = next;
                }
            })
            .or_insert(next);
    }

    fn seed_project_dispatch(&mut self, repository: &str, at_ms: u64) {
        if at_ms == 0 {
            return;
        }
        let origin = repository.to_ascii_lowercase();
        let seeded = (at_ms, 0);
        self.last_dispatched
            .entry(origin)
            .and_modify(|current| {
                if seeded > *current {
                    *current = seeded;
                }
            })
            .or_insert(seeded);
    }

    fn wake_capacity(&mut self, now: Instant) {
        if !self.capacity_waiters.is_empty() {
            self.schedule.wake_capacity(now);
        }
    }

    fn set_wait(&mut self, id: &str, reason: Option<WaitReason>) -> bool {
        if !reason.is_some_and(WaitReason::is_profile_wait) {
            self.group_waits.remove(id);
        }
        if reason != Some(WaitReason::Capacity) {
            self.remove_capacity_waiter(id);
        }
        let entry = self.waits.entry(id.into()).or_insert_with(|| TaskWait {
            reason: None,
            since: Instant::now(),
            timed: false,
            detail: None,
        });
        let prior = std::mem::replace(&mut entry.reason, reason);
        if prior == reason {
            return false;
        }
        entry.since = Instant::now();
        entry.detail = None;
        true
    }

    fn observe_wait(
        &mut self,
        task: &Task,
        reason: Option<WaitReason>,
    ) -> Result<bool, StoreError> {
        self.observe_wait_detail(task, reason, None)
    }

    fn observe_wait_detail(
        &mut self,
        task: &Task,
        reason: Option<WaitReason>,
        detail: Option<WaitDetail>,
    ) -> Result<bool, StoreError> {
        let id = &task.identity().id;
        if reason == Some(WaitReason::Capacity) && self.wait_reason(id) != reason {
            self.enqueue_capacity(task)?;
        }
        // The first pass after restart establishes a baseline for a volatile wait.
        let entered = self.wait_label_changed(task, reason, detail.as_ref());
        if entered {
            self.store
                .record_board_entry(id, i64::try_from(now_ms()).unwrap_or(i64::MAX))?;
        }
        let changed = if matches!(detail, Some(WaitDetail::Archive(_))) {
            self.set_wait(id, reason)
        } else {
            self.apply_observed_wait(task, reason, entered)
        };
        let detail_changed = self.waits.get_mut(id).is_some_and(|wait| {
            if wait.detail == detail {
                return false;
            }
            wait.detail = detail;
            true
        });
        Ok(changed || detail_changed)
    }

    fn wait_label_changed(
        &self,
        task: &Task,
        reason: Option<WaitReason>,
        detail: Option<&WaitDetail>,
    ) -> bool {
        self.waits.get(&task.identity().id).is_some_and(|wait| {
            titles::task_state_label(task, wait.reason, wait.detail.as_ref())
                != titles::task_state_label(task, reason, detail)
        })
    }

    fn apply_observed_wait(
        &mut self,
        task: &Task,
        reason: Option<WaitReason>,
        entered: bool,
    ) -> bool {
        let id = &task.identity().id;
        if task.phase().is_terminal() && task.run().is_none() {
            let changed = self.set_wait(id, None);
            self.waits.remove(id);
            return changed;
        }
        let changed = self.set_wait(id, reason);
        self.waits.get_mut(id).expect("observed wait").timed |= entered;
        changed
    }

    fn apply_task_wait(&mut self, task: &Task, reason: Option<WaitReason>, entered: bool) {
        if entered || self.waits.contains_key(&task.identity().id) {
            self.apply_observed_wait(task, reason, entered);
        }
    }

    fn command_observation(&self, row: &TaskRow) -> Observation {
        let forge = self
            .observed_forge
            .get(&row.task.identity().id)
            .filter(|(version, _)| *version == row.version)
            .map_or(Observed::Unknown, |(_, forge)| {
                Observed::Known(forge.clone())
            });
        Observation {
            host: Observed::Unknown,
            forge,
            workspace: Observed::Unknown,
        }
    }
}

fn occupied_slot(task: &Task) -> bool {
    !task.phase().is_terminal()
        && task
            .run()
            .and_then(nucleus_core::Run::last_send_at_ms)
            .is_some()
}

impl Service {
    fn track(&self, state: &mut State, task: &Task) {
        let id = &task.identity().id;
        if !active(task) {
            state.thread_tasks.remove(id);
            return;
        }
        let roles = task_rows::visibility_roles(task);
        let current_role = task.run().map(|run| run.launch().thread.as_str());
        let thread = current_role.or_else(|| {
            let role = match task.phase() {
                Phase::Working => nucleus_core::Role::Worker,
                Phase::Reviewing => nucleus_core::Role::Reviewer,
                _ => return None,
            };
            task.threads().get(role)
        });
        let mut threads: Vec<_> = thread.into_iter().map(str::to_owned).collect();
        let checkout = checkout_path(self.storage.work().path(), &task.identity().repository, id);
        threads.push(nucleus_hosts::parent_thread(&checkout));
        if let Some(binding) = task.question_delivery() {
            threads.push(binding.thread.clone());
        }
        let tracked = state.thread_tasks.entry(id.clone()).or_default();
        tracked.retain(|thread, _| threads.contains(thread) || roles.contains(&thread.as_str()));
        for thread in roles
            .iter()
            .copied()
            .chain(threads.iter().map(String::as_str))
        {
            let tracked = tracked.entry(thread.to_owned()).or_default();
            tracked.role = current_role == Some(thread) || roles.contains(&thread);
            tracked.due = threads.iter().any(|due| due == thread);
        }
    }
}

fn slot_limits(state: &State) -> Slots {
    state.settings.dispatch.as_ref().map_or_else(
        || nucleus_store::DispatchSettings::default().slots(),
        nucleus_store::DispatchSettings::slots,
    )
}

fn active(task: &Task) -> bool {
    !matches!(
        task.phase(),
        Phase::ReportReady | Phase::Blocked | Phase::Error | Phase::Done | Phase::Cancelled
    ) && task.operator_decline() != Some(OperatorDecline::Notified)
        || task.run().is_some()
        || task.phase() == Phase::ReportReady
            && task
                .report_task()
                .is_some_and(|report| !report.notice_attempted)
}

impl State {
    /// A planner writes only while the engine holds proof of its enrollment,
    /// or when authenticated as an MCP client actor.
    fn command_authority(&self, actor: &Authority) -> Result<(), ServiceError> {
        match actor {
            Authority::Planner { actor }
                if !crate::web::mcp_tokens::is_mcp_actor(actor)
                    && !self.verified_controller(actor) =>
            {
                Err(ServiceError::PlannerAuthorityRefused)
            }
            Authority::Planner { .. } | Authority::Operator { .. } => Ok(()),
        }
    }

    fn preflight(
        &self,
        task: &mut Task,
        (actor, task_planner): (&Authority, bool),
        observation: &Observation,
        command: Command,
    ) -> Result<Preflight, ServiceError> {
        if self.store.is_batch(&task.identity().id)?
            && matches!(command, Command::Move(_) | Command::MoveWork { .. })
        {
            return Err(ServiceError::ReportInput(
                "batch phase follows the shard lifecycle".into(),
            ));
        }
        if matches!(command, Command::Answer(nucleus_core::Answer::Extend))
            && !self.allowance_view(task)?.exhausted
        {
            return Err(StoreError::AllowanceNotExhausted.into());
        }
        if matches!(
            (&command, actor),
            (
                Command::Answer(nucleus_core::Answer::Accept { .. }),
                Authority::Planner { actor }
            ) if crate::web::mcp_tokens::is_mcp_actor(actor)
                && task.identity().origin_thread.as_deref() != Some(actor.as_str())
        ) {
            return Err(ServiceError::PlannerAuthorityRefused);
        }
        let awaiting_planner = matches!(
            (&command, actor),
            (Command::Answer(_), Authority::Planner { actor })
                if !crate::web::mcp_tokens::is_mcp_actor(actor)
        ) && task.question_delivery().is_none();
        let authority = self.command_authority(actor);
        let was_terminal = task.phase().is_terminal();
        let ready = match task.command_as(command, actor, task_planner, observation) {
            Ok(()) => Preflight::Ready,
            Err(CommandError::HeadUnverified) => Preflight::NeedsHead,
            Err(error) => return Err(error.into()),
        };
        authority?;
        if awaiting_planner {
            return Err(ServiceError::QuestionUnassigned);
        }
        if was_terminal
            && !task.phase().is_terminal()
            && (self.store.task_project_removed(&task.identity().id)?
                || self.settings.projects.as_ref().is_some_and(|projects| {
                    projects.removed_origin(&task.identity().repository)
                        || task.report_task().is_some_and(|report| {
                            projects.removed.contains_key(&report.project)
                                && !projects.projects.contains_key(&report.project)
                        })
                }))
        {
            return Err(ServiceError::Project);
        }
        Ok(ready)
    }
}

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

fn event(kind: &str) -> EventDraft {
    EventDraft {
        at: i64::try_from(now_ms()).unwrap_or(i64::MAX),
        kind: kind.into(),
        detail: String::new(),
    }
}
