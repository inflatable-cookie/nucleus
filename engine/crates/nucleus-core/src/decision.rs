use crate::model::{
    BaseFailureReport, Head, Phase, PullRequest, Question, Repair, Report, Review, Role, Task,
    WorkContinuation,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observed<T> {
    Unknown,
    Known(T),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub host: Observed<Host>,
    pub forge: Observed<Forge>,
    pub workspace: Observed<Workspace>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Host {
    ProviderLimited {
        instance: String,
        cause: String,
    },
    Retained {
        thread: String,
        state: RetainedThread,
    },
    Current {
        instance: String,
        state: RunState,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetainedThread {
    /// This retained role can receive a pinned continuation through the native queue.
    Queueable,
    /// Host-authoritative absence or a tombstone for the exact thread ID.
    Gone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    /// The exact request can be sent or replayed under the same native receipt
    /// identity. For a revoked run this means no send was ever recorded.
    ReadyToSend,
    Starting,
    /// The exact native run stayed in `preparing` past the startup bound.
    PreparingStalled,
    Running,
    IdleWithoutTerminalRun,
    Permission,
    Input,
    /// The exact native turn associated with this reservation is terminal.
    Ended,
    /// The exact native turn ended on a provider usage limit.
    UsageLimited,
    /// The frozen parent ended and the exact delegated child is absent.
    ParentEnded,
    /// A host input-size check rejected the frozen assignment before execution.
    AssignmentRejected,
    /// The exact provider turn ended after rejecting its context size.
    ContextPressure,
    /// A previously confirmed run or thread disappeared on an authoritative read.
    Gone,
    /// A checked receipt or a proven pre-send failure confirms that the exact
    /// reservation failed. Timeouts, deferrals and ambiguous errors are unknown.
    Rejected,
}

impl RunState {
    #[must_use]
    pub const fn quiescent(self) -> bool {
        matches!(
            self,
            Self::ReadyToSend
                | Self::Ended
                | Self::UsageLimited
                | Self::ParentEnded
                | Self::AssignmentRejected
                | Self::ContextPressure
                | Self::Gone
                | Self::Rejected
        )
    }

    pub(crate) const fn ended(self) -> bool {
        matches!(self, Self::Ended | Self::UsageLimited)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Forge {
    Absent,
    Open { pr: PullRequest, checks: CheckState },
    Closed(PullRequest),
    Merged { pr: PullRequest, commit: Head },
}

impl Forge {
    pub(crate) const fn pr(&self) -> Option<&PullRequest> {
        match self {
            Self::Absent => None,
            Self::Open { pr, .. } | Self::Closed(pr) | Self::Merged { pr, .. } => Some(pr),
        }
    }
}

/// Identifies one GitHub Actions workflow run attempt for a pre-start cancelled check.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRunRef {
    pub run_id: u64,
    pub run_attempt: u64,
}

/// Gating GitHub Actions checks that ended `cancelled` with zero steps run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreStartCancelled {
    pub checks: Vec<String>,
    pub workflow_runs: Vec<WorkflowRunRef>,
    pub runner_shortage: Option<RunnerShortage>,
}

/// GitHub's evidence for a shortage of runners on one head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerShortage {
    pub first_cancelled_ms: u64,
    pub last_cancelled_ms: u64,
    /// GitHub confirmed that a cancelled job never had a runner. Without that
    /// there is no shortage to rerun for, only evidence to read again.
    pub confirmed: bool,
    /// The jobs GitHub confirmed.
    pub jobs: Vec<StarvedJob>,
    pub checks_pending: bool,
    /// Failed gating checks that started after a cancellation in the same attempt.
    pub failures: Vec<ShortageFailure>,
    /// Gating cancellations in other runs that have no runner evidence. They
    /// keep their own bounded reruns.
    pub unexplained: Option<Box<PreStartCancelled>>,
}

/// A job GitHub cancelled because no runner took it. Its record is final.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StarvedJob {
    pub job_id: u64,
    pub run: WorkflowRunRef,
    pub cancelled_ms: u64,
}

/// What earlier observations settled about one head's runner shortage. A later
/// read that fails can't undo it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortageProof {
    pub head: Head,
    pub jobs: Vec<StarvedJob>,
    /// Failures shown to need a starved job.
    pub needs: Vec<ShortageFailure>,
}

/// A failed check that is, or may be, a consequence of a runner shortage.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShortageFailure {
    pub check: String,
    pub run: WorkflowRunRef,
    pub link: ShortageLink,
}

/// What ties a failed check to the runner shortage.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ShortageLink {
    /// The workflow's `needs:` leads to this cancelled check.
    Needs(String),
    /// The job graph couldn't settle it, for this reason.
    Unproven(String),
    /// The job graph couldn't be read this time, for this reason.
    Unread(String),
    /// It could only depend on this cancelled check, and GitHub's evidence for
    /// that one couldn't be read this time.
    Unconfirmed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckState {
    Unknown,
    Pending,
    Blocked,
    Conflict,
    BaseMoved,
    /// The base needs refreshing, with other gating evidence still unready.
    BaseMovedWithUnreadyChecks,
    FailedRequired(Vec<String>),
    /// Required GitHub Actions checks ended `cancelled` with zero steps run
    /// and can be rerun by workflow run.
    PreStartCancelled(Box<PreStartCancelled>),
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Workspace {
    /// The expected task checkout is definitively absent.
    Absent,
    Dirty,
    /// A dirty review checkout and its Git status records.
    ReviewDirty {
        paths: String,
        recovery: Option<String>,
    },
    /// Fresh Git evidence from the owned checkout binds its current head and
    /// confirms no staged, modified, conflicted or non-ignored untracked files. The adapter
    /// rechecks this immediately before any unforced removal.
    Clean(Head),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    Create,
    Continue { thread: String },
    SendPrepared,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseWorkspace {
    AlreadyAbsent,
    Retain,
    RemoveClean { head: Head },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    Hold,
    MergeHold,
    Question,
    OperatorDeclined,
    HostUnknown,
    HostObservationBlocked,
    ParentBindingBlocked,
    Starting,
    PreparingStalled,
    Running,
    IdleWithoutTerminalRun,
    Permission,
    UsagePermission,
    Input,
    Stopping,
    ForgeUnknown,
    ForgeBaseChanged,
    ReviewPublicationBlocked,
    ExternalMergeBlocked,
    WorkspaceUnknown,
    WorkspaceBlocked,
    ChecksPending,
    #[serde(rename = "github_runners")]
    GitHubRunners,
    BaseFixPending,
    Prerequisite,
    Capacity,
    DispatchPaused,
    ProjectArchived,
    WorkspaceCapacity,
    RequiredProfileUnavailable,
    NoEligibleProfile,
    ProfilePaused,
    AssignmentTooLarge,
    /// A step failed for a cause with no more specific wait. It retries with backoff.
    EngineBlocked,
}

impl WaitReason {
    /// Whether a profile or subscription change can clear this wait.
    #[must_use]
    pub const fn is_profile_wait(self) -> bool {
        matches!(
            self,
            Self::RequiredProfileUnavailable | Self::NoEligibleProfile | Self::ProfilePaused
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Launch {
        role: Role,
        via: Launch,
    },
    Wait(WaitReason),
    WaitForGitHubRunners {
        attempts: u32,
        next_retry_ms: Option<u64>,
        exhausted: bool,
        failures: Vec<ShortageFailure>,
    },
    Advance(Phase),
    Revoke,
    Merge {
        head: Head,
    },
    RerunChecks {
        head: Head,
        cancelled: Box<PreStartCancelled>,
    },
    Close {
        commit: Head,
        workspace: CloseWorkspace,
    },
    Relaunch(Role),
    RemindReport,
    Ask(Question),
    Nothing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewSettlement {
    Open(Review),
    Merged(Review),
}

impl ReviewSettlement {
    const fn phase(self) -> Phase {
        match self {
            Self::Open(Review::Changes) => Phase::Working,
            Self::Open(Review::Approve) => Phase::Merging,
            Self::Merged(_) => Phase::Closing,
        }
    }

    pub(crate) const fn applied_verdict(self) -> Option<Review> {
        match self {
            Self::Open(review) | Self::Merged(review @ Review::Approve) => Some(review),
            Self::Merged(Review::Changes) => None,
        }
    }
}

pub(crate) enum Transition {
    Phase(Phase),
    /// A report-only worker spent its last attempt, so the task parks as blocked.
    Exhausted,
    SettleReview(ReviewSettlement),
    RecoverMerge(MergeRecovery),
    RecordBaseFailure(BaseFailureReport),
}

impl Transition {
    pub(crate) const fn phase(&self) -> Phase {
        match self {
            Self::Phase(phase) => *phase,
            Self::Exhausted => Phase::Blocked,
            Self::SettleReview(settlement) => settlement.phase(),
            Self::RecoverMerge(_) | Self::RecordBaseFailure(_) => Phase::Working,
        }
    }
}

pub(crate) enum Decision {
    Action(Action),
    Advance(Transition),
}

impl Decision {
    pub(crate) fn action(&self) -> Action {
        match self {
            Self::Action(action) => action.clone(),
            Self::Advance(transition) => Action::Advance(transition.phase()),
        }
    }

    pub(crate) fn into_action(self) -> Action {
        match self {
            Self::Action(action) => action,
            Self::Advance(transition) => Action::Advance(transition.phase()),
        }
    }
}

enum Signal {
    Finished,
    Wait(WaitReason),
    Stopped(Phase),
    ReservationDiscarded(Phase),
    Refresh(Phase),
    Admitted,
    Start(Role, Launch),
    Failed(Role),
    RemindReport,
    WorkerReported,
    BaseFailureRecorded(BaseFailureReport),
    ReportSettled(Phase),
    ReviewSettled(ReviewSettlement),
    NeedsReview,
    MergeConfirmed,
    RecoverMerge(MergeRecovery),
    RerunChecks {
        head: Head,
        cancelled: Box<PreStartCancelled>,
    },
    ReadyToMerge(Head),
    ReadyToClose(Head, CloseWorkspace),
    Question(Question),
}

/// Choose an action from current facts. Unknown observations grant no authority.
#[must_use]
pub fn decide(task: &Task, observation: &Observation) -> Action {
    decision(task, observation).into_action()
}

pub(crate) fn decision(task: &Task, observation: &Observation) -> Decision {
    let action = match signal(task, observation) {
        Signal::Finished => Action::Nothing,
        Signal::Wait(reason) => Action::Wait(reason),
        Signal::ReservationDiscarded(_)
            if task
                .run()
                .is_some_and(|run| run.last_send_at_ms().is_some()) =>
        {
            Action::Revoke
        }
        Signal::Stopped(phase) | Signal::Refresh(phase) | Signal::ReservationDiscarded(phase) => {
            Action::Advance(phase)
        }
        Signal::Admitted => Action::Advance(Phase::Working),
        Signal::ReportSettled(phase) => Action::Advance(phase),
        Signal::WorkerReported | Signal::NeedsReview => Action::Advance(Phase::Reviewing),
        Signal::BaseFailureRecorded(failure) => {
            return Decision::Advance(Transition::RecordBaseFailure(failure));
        }
        Signal::ReviewSettled(settlement) => {
            return Decision::Advance(Transition::SettleReview(settlement));
        }
        Signal::MergeConfirmed => Action::Advance(Phase::Closing),
        Signal::RecoverMerge(recovery) => {
            return Decision::Advance(Transition::RecoverMerge(recovery));
        }
        Signal::Start(role, via) => Action::Launch { role, via },
        Signal::Failed(role) if task.attempts < 2 => Action::Relaunch(role),
        Signal::Failed(_) if task.report_task().is_some() => {
            return Decision::Advance(Transition::Exhausted);
        }
        Signal::Failed(role) => Action::Ask(Question::Retry { role }),
        Signal::RemindReport => Action::RemindReport,
        Signal::RerunChecks { head, cancelled } => Action::RerunChecks { head, cancelled },
        Signal::ReadyToMerge(head) => Action::Merge { head },
        Signal::ReadyToClose(commit, workspace) => Action::Close { commit, workspace },
        Signal::Question(question) => Action::Ask(question),
    };
    match action {
        Action::Advance(phase) => Decision::Advance(Transition::Phase(phase)),
        action => Decision::Action(action),
    }
}

pub(crate) fn capacity_blocked(task: &Task) -> Action {
    if task.phase == Phase::Working && task.first_launch() {
        Action::Advance(Phase::Queued)
    } else {
        Action::Wait(WaitReason::Capacity)
    }
}

fn signal(task: &Task, observation: &Observation) -> Signal {
    if let Some(run) = task.run().filter(|run| run.revoked()) {
        return match observation.current(&run.launch.instance) {
            Some(RunState::Rejected) if run.rejected_awaiting_archive() => {
                Signal::Stopped(task.phase)
            }
            _ if run.rejected_awaiting_archive() => Signal::Wait(WaitReason::Stopping),
            Some(state)
                if state.quiescent() && run.preparing_stalled() && !task.phase.is_terminal() =>
            {
                Signal::Failed(run.launch.role)
            }
            Some(state) if state.quiescent() => Signal::Stopped(task.phase),
            _ => Signal::Wait(WaitReason::Stopping),
        };
    }
    if task.phase.is_terminal() {
        return Signal::Finished;
    }
    if observation.supersedes_question(task) || observation.resolves_repair(task) {
        return Signal::Refresh(task.phase);
    }
    // A released hold whose worker has not acknowledged keeps its run. The run is
    // settled like any other, and its acknowledgement resumes the worker.
    if task.hold.as_ref().is_some_and(|hold| !hold.released) {
        return Signal::Wait(WaitReason::Hold);
    }
    if task.phase == Phase::Reviewing
        && (task.wave_review_head().is_some()
            || matches!(&observation.forge, Observed::Known(Forge::Open { pr, .. }) if Some(pr) == task.pr.as_ref()))
        && (task.question.is_none()
            || matches!(
                task.question(),
                Some(Question::Repair(Repair::WorkspaceHeadMismatch))
            ))
        && let Observed::Known(Workspace::ReviewDirty { paths, recovery }) = &observation.workspace
    {
        let command = recovery
            .clone()
            .unwrap_or_else(|| format!("nucleus move {} reviewing", task.identity.reference));
        return Signal::Question(Question::DirtyReview {
            paths: paths.clone(),
            recovery: command,
        });
    }
    if task.question.is_some() {
        return Signal::Wait(WaitReason::Question);
    }
    if let Some(run) = task.run() {
        let role = run.launch.role;
        if let Some(report) = run.report() {
            return settled(task, observation, role, Ok(report));
        }
        if role == Role::Reviewer
            && run.last_send_at_ms().is_none()
            && observation.workspace == Observed::Known(Workspace::Absent)
        {
            return Signal::ReservationDiscarded(Phase::Reviewing);
        }
        return match observation.current(&run.launch.instance) {
            Some(RunState::ReadyToSend) => {
                if task.wave_review_head().is_some() {
                    local_review_workspace(observation, run.launch.review_head.as_ref(), || {
                        Signal::Start(role, Launch::SendPrepared)
                    })
                } else {
                    prepared(observation, role, run.launch.review_head.as_ref())
                }
            }
            Some(RunState::Starting) => Signal::Wait(WaitReason::Starting),
            Some(RunState::PreparingStalled) => Signal::Wait(WaitReason::PreparingStalled),
            Some(RunState::Running) => Signal::Wait(WaitReason::Running),
            Some(RunState::IdleWithoutTerminalRun) => {
                Signal::Wait(WaitReason::IdleWithoutTerminalRun)
            }
            Some(RunState::Permission) => Signal::Wait(WaitReason::Permission),
            Some(RunState::Input) => Signal::Wait(WaitReason::Input),
            Some(RunState::UsageLimited) => Signal::Failed(role),
            Some(
                RunState::ParentEnded | RunState::AssignmentRejected | RunState::ContextPressure,
            ) => Signal::Stopped(task.phase),
            None => Signal::Wait(WaitReason::HostUnknown),
            Some(state @ (RunState::Ended | RunState::Gone | RunState::Rejected)) => {
                settled(task, observation, role, Err(state))
            }
        };
    }
    if task.report_task().is_some() {
        return match task.phase {
            Phase::Queued => Signal::Admitted,
            Phase::Working if observation.workspace == Observed::Unknown => {
                Signal::Wait(WaitReason::WorkspaceUnknown)
            }
            Phase::Working => launch(task, observation, Role::Worker),
            _ => Signal::Finished,
        };
    }
    unbound(task, observation)
}

fn local_review_workspace(
    observation: &Observation,
    expected: Option<&Head>,
    ready: impl FnOnce() -> Signal,
) -> Signal {
    match &observation.workspace {
        Observed::Unknown => Signal::Wait(WaitReason::WorkspaceUnknown),
        Observed::Known(Workspace::Clean(head)) if Some(head) == expected => ready(),
        Observed::Known(_) => Signal::Wait(WaitReason::WorkspaceBlocked),
    }
}

fn prepared(observation: &Observation, role: Role, review_head: Option<&Head>) -> Signal {
    let Some(head) = review_head else {
        return Signal::Start(role, Launch::SendPrepared);
    };
    match (&observation.forge, &observation.workspace) {
        (Observed::Unknown, _) => Signal::Wait(WaitReason::ForgeUnknown),
        (Observed::Known(Forge::Open { pr, .. }), workspace) if pr.head == *head => match workspace
        {
            Observed::Unknown => Signal::Wait(WaitReason::WorkspaceUnknown),
            Observed::Known(Workspace::Clean(observed)) if observed == head => {
                Signal::Start(role, Launch::SendPrepared)
            }
            Observed::Known(_) => Signal::ReservationDiscarded(Phase::Reviewing),
        },
        (Observed::Known(_), _) => Signal::ReservationDiscarded(Phase::Reviewing),
    }
}

fn settled_wave_review(
    observation: &Observation,
    expected: &Head,
    report: Option<&Report>,
    missing: impl FnOnce() -> Signal,
) -> Signal {
    match report {
        Some(Report::Review { head, .. }) if head == expected => {
            local_review_workspace(observation, Some(expected), || {
                Signal::ReportSettled(Phase::Working)
            })
        }
        Some(Report::Question { prompt, options }) => Signal::Question(Question::Work {
            prompt: prompt.clone(),
            options: options.clone(),
        }),
        _ => missing(),
    }
}

fn settled(
    task: &Task,
    observation: &Observation,
    role: Role,
    disposition: Result<&Report, RunState>,
) -> Signal {
    let report = disposition.ok();
    let missing = || {
        disposition.err().map_or(Signal::Failed(role), |state| {
            missing_report(task, role, state)
        })
    };
    if task.report_task().is_some() {
        return match report {
            Some(Report::ReportReady(delivery)) if delivery.artifact.is_none() => {
                Signal::ReportSettled(Phase::Done)
            }
            Some(Report::ReportReady(_)) => Signal::ReportSettled(Phase::ReportReady),
            Some(Report::Blocked(_)) => Signal::ReportSettled(Phase::Blocked),
            Some(Report::Error(_)) => Signal::ReportSettled(Phase::Error),
            None => missing(),
            _ => Signal::Failed(role),
        };
    }
    if let Some(expected) = task.wave_review_head() {
        return settled_wave_review(observation, expected, report, missing);
    }
    if matches!(observation.forge, Observed::Unknown)
        && (role == Role::Reviewer || task.pr.is_some() || matches!(report, Some(Report::Work(_))))
    {
        return Signal::Wait(WaitReason::ForgeUnknown);
    }
    if let Observed::Known(Forge::Merged { pr, .. }) = &observation.forge {
        let pending_review = match report {
            Some(Report::Review { head, decision, .. }) if *head == pr.head => Some(*decision),
            _ => None,
        };
        return merged_signal(task, pr, pending_review);
    }
    if (role == Role::Reviewer || disposition.is_err_and(|state| state != RunState::Ended))
        && observation
            .pr()
            .is_some_and(|pr| Some(pr) != task.pr.as_ref())
    {
        return Signal::Refresh(task.phase);
    }
    if role == Role::Reviewer
        && matches!(disposition, Err(RunState::Ended))
        && !matches!(&observation.forge, Observed::Known(Forge::Open { pr, .. })
            if task.run().and_then(|run| run.launch.review_head.as_ref()) == Some(&pr.head))
    {
        return Signal::Refresh(task.phase);
    }
    match report {
        None => missing(),
        Some(report) => settled_report(task, observation, role, report),
    }
}

fn settled_report(task: &Task, observation: &Observation, role: Role, report: &Report) -> Signal {
    match report {
        Report::WaveComplete(_)
        | Report::ReportReady(_)
        | Report::Blocked(_)
        | Report::Error(_) => Signal::Failed(role),
        Report::Question { prompt, options } => Signal::Question(Question::Work {
            prompt: prompt.clone(),
            options: options.clone(),
        }),
        Report::BaseFailure(failure) => match &observation.forge {
            Observed::Unknown => Signal::Wait(WaitReason::ForgeUnknown),
            Observed::Known(Forge::Open { pr, .. }) if Some(pr) == task.pr.as_ref() => {
                Signal::BaseFailureRecorded(failure.clone())
            }
            Observed::Known(Forge::Open { .. }) => Signal::Refresh(task.phase),
            Observed::Known(_) => {
                Signal::Question(Question::Repair(Repair::PullRequestUnavailable))
            }
        },
        Report::Work(reported) => match &observation.forge {
            Observed::Unknown => Signal::Wait(WaitReason::ForgeUnknown),
            Observed::Known(Forge::Open { pr, checks }) if *pr == reported.pull_request => {
                let unchanged = task
                    .work_continuation
                    .as_ref()
                    .filter(|work| work.require_new_head_from.as_ref() == Some(&pr.head));
                match unchanged {
                    Some(work) if work.checks_may_rerun && *checks == CheckState::Unknown => {
                        Signal::Wait(WaitReason::ForgeUnknown)
                    }
                    Some(work)
                        if !(work.checks_may_rerun
                            && matches!(checks, CheckState::Pending | CheckState::Ready)) =>
                    {
                        Signal::Question(Question::Repair(Repair::RevisionHasSameHead))
                    }
                    // Intake refuses these, but a stored report may predate that.
                    _ if task.lacks_unchanged_declaration(reported) => {
                        Signal::Question(Question::Repair(Repair::RevisionHasSameHead))
                    }
                    _ => Signal::WorkerReported,
                }
            }
            Observed::Known(_) => {
                Signal::Question(Question::Repair(Repair::PullRequestUnavailable))
            }
        },
        Report::Review { head, decision, .. } => match &observation.forge {
            Observed::Unknown => Signal::Wait(WaitReason::ForgeUnknown),
            Observed::Known(Forge::Open { pr, .. }) if *head == pr.head => {
                Signal::ReviewSettled(ReviewSettlement::Open(*decision))
            }
            Observed::Known(_) => {
                Signal::Question(Question::Repair(Repair::PullRequestUnavailable))
            }
        },
    }
}

pub(crate) fn missing_report_cause(role: Role, state: RunState) -> String {
    let role = match role {
        Role::Worker => "worker",
        Role::Reviewer => "reviewer",
    };
    let outcome = match state {
        RunState::Gone => "could no longer be found",
        RunState::Rejected => "was rejected by the host",
        RunState::UsageLimited => "hit the provider usage limit",
        _ => "ended",
    };
    format!("The {role}'s report reminder {outcome} without an authenticated report.")
}

fn missing_report(task: &Task, role: Role, state: RunState) -> Signal {
    if task
        .run()
        .and_then(crate::model::Run::report_reminder_for)
        .is_some()
    {
        if task.report_task().is_some() {
            return Signal::ReportSettled(Phase::Blocked);
        }
        let cause = missing_report_cause(role, state);
        return Signal::Question(Question::Work {
            prompt: format!(
                "{cause} Inspect the retained thread. Answer with instructions to retry, or cancel the task."
            ),
            options: Vec::new(),
        });
    }
    if state == RunState::Ended {
        return Signal::RemindReport;
    }
    Signal::Failed(role)
}

fn unbound(task: &Task, observation: &Observation) -> Signal {
    if matches!(
        task.phase,
        Phase::Queued | Phase::Working | Phase::Reviewing | Phase::Merging | Phase::Closing
    ) && let Observed::Known(Forge::Merged { pr, commit }) = &observation.forge
    {
        if task.phase != Phase::Closing || !task.approves(&pr.head) {
            return merged_signal(task, pr, None);
        }
        return match &observation.workspace {
            Observed::Unknown => Signal::Wait(WaitReason::WorkspaceUnknown),
            Observed::Known(Workspace::Absent) => {
                Signal::ReadyToClose(commit.clone(), CloseWorkspace::AlreadyAbsent)
            }
            Observed::Known(Workspace::Clean(head)) if *head == pr.head => Signal::ReadyToClose(
                commit.clone(),
                CloseWorkspace::RemoveClean { head: head.clone() },
            ),
            Observed::Known(
                Workspace::Dirty | Workspace::ReviewDirty { .. } | Workspace::Clean(_),
            ) => Signal::ReadyToClose(commit.clone(), CloseWorkspace::Retain),
        };
    }
    match task.phase {
        Phase::Queued => Signal::Admitted,
        Phase::Working if task.waiting_on_base_fix().is_some() => {
            match (&task.pr, &observation.forge) {
                (_, Observed::Unknown) => Signal::Wait(WaitReason::ForgeUnknown),
                (old, Observed::Known(Forge::Open { pr, .. })) if old.as_ref() != Some(pr) => {
                    Signal::Refresh(Phase::Working)
                }
                (_, Observed::Known(Forge::Open { .. })) => {
                    Signal::Wait(WaitReason::BaseFixPending)
                }
                (_, Observed::Known(_)) => {
                    Signal::Question(Question::Repair(Repair::PullRequestUnavailable))
                }
            }
        }
        Phase::Working => match (&task.pr, &observation.forge, &observation.workspace) {
            (Some(_), Observed::Unknown, _) => Signal::Wait(WaitReason::ForgeUnknown),
            (old, Observed::Known(Forge::Open { pr, .. }), _) if old.as_ref() != Some(pr) => {
                Signal::Refresh(Phase::Working)
            }
            (_, _, Observed::Unknown) => Signal::Wait(WaitReason::WorkspaceUnknown),
            (_, _, Observed::Known(_)) => launch(task, observation, Role::Worker),
        },
        Phase::Reviewing if let Some(head) = task.wave_review_head() => {
            local_review_workspace(observation, Some(head), || {
                launch(task, observation, Role::Reviewer)
            })
        }
        Phase::Reviewing => match (&observation.forge, &observation.workspace) {
            (Observed::Unknown, _) => Signal::Wait(WaitReason::ForgeUnknown),
            (Observed::Known(Forge::Open { pr, .. }), _) if Some(pr) != task.pr.as_ref() => {
                Signal::Refresh(Phase::Reviewing)
            }
            (
                Observed::Known(Forge::Open { .. }),
                Observed::Unknown | Observed::Known(Workspace::Absent),
            ) => Signal::Wait(WaitReason::WorkspaceUnknown),
            (Observed::Known(Forge::Open { pr, .. }), Observed::Known(Workspace::Clean(head)))
                if *head == pr.head =>
            {
                launch(task, observation, Role::Reviewer)
            }
            (
                Observed::Known(Forge::Open { .. }),
                Observed::Known(
                    Workspace::Clean(_) | Workspace::Dirty | Workspace::ReviewDirty { .. },
                ),
            ) => Signal::Question(Question::Repair(Repair::WorkspaceHeadMismatch)),
            (Observed::Known(_), _) => {
                Signal::Question(Question::Repair(Repair::PullRequestUnavailable))
            }
        },
        Phase::Merging => merge_signal(task, observation),
        Phase::Closing => match &observation.forge {
            Observed::Unknown => Signal::Wait(WaitReason::ForgeUnknown),
            Observed::Known(_) => Signal::Question(Question::Repair(Repair::MergeUnconfirmed)),
        },
        Phase::ReportReady | Phase::Blocked | Phase::Error | Phase::Done | Phase::Cancelled => {
            Signal::Finished
        }
    }
}

fn merge_signal(task: &Task, observation: &Observation) -> Signal {
    if task.verdict.is_none()
        && task.pr.as_ref().is_some_and(|cached| {
            observation
                .pr()
                .is_none_or(|current| current.head == cached.head)
        })
    {
        return Signal::Wait(WaitReason::ForgeUnknown);
    }
    match &observation.forge {
        Observed::Known(Forge::Open { pr, .. }) if !task.approves(&pr.head) => Signal::NeedsReview,
        Observed::Unknown
        | Observed::Known(Forge::Open {
            checks: CheckState::Unknown,
            ..
        }) => Signal::Wait(WaitReason::ForgeUnknown),
        Observed::Known(Forge::Open {
            checks: CheckState::Pending,
            ..
        }) => Signal::Wait(WaitReason::ChecksPending),
        Observed::Known(Forge::Open {
            pr,
            checks: CheckState::PreStartCancelled(cancelled),
        }) if !cancelled.workflow_runs.is_empty() => Signal::RerunChecks {
            head: pr.head.clone(),
            cancelled: cancelled.clone(),
        },
        Observed::Known(Forge::Open {
            checks: CheckState::Ready,
            ..
        }) if task.merge_hold().is_some() => Signal::Wait(WaitReason::MergeHold),
        Observed::Known(Forge::Open {
            pr,
            checks: CheckState::Ready,
        }) => Signal::ReadyToMerge(pr.head.clone()),
        Observed::Known(Forge::Open { .. }) => observation.recoverable_merge(task).map_or(
            Signal::Question(Question::Repair(Repair::MergeBlocked)),
            Signal::RecoverMerge,
        ),
        Observed::Known(_) => Signal::Question(Question::Repair(Repair::PullRequestUnavailable)),
    }
}

pub(crate) struct MergeRecovery {
    head: Head,
    cause: MergeObstruction,
}

enum MergeObstruction {
    Conflict,
    BaseMoved { can_carry: bool },
    FailedRequired(Vec<String>),
}

impl MergeRecovery {
    pub(crate) const fn can_carry_approval(&self) -> bool {
        matches!(self.cause, MergeObstruction::BaseMoved { can_carry: true })
    }

    pub(crate) fn work_continuation(
        self,
        base: &str,
        pre_merge_check: Option<&str>,
    ) -> WorkContinuation {
        let Self { head, cause } = self;
        let instruction = match &cause {
            MergeObstruction::Conflict => format!(
                "GitHub confirms a merge conflict at {head}. Fetch origin/{base}, update the task branch with it (rebase, or merge origin/{base} when the brief says not to rebase), resolve the conflicts, run the relevant checks, and push the same PR branch (with --force-with-lease after a rebase)."
            ),
            MergeObstruction::BaseMoved { .. } => match pre_merge_check {
                Some(command) => format!(
                    "The base moved at reviewed head {head}. Fetch origin/{base}, update the task branch with it (rebase, or merge origin/{base} when the brief says not to rebase), run the project's pre-merge check (`{command}`) and report its result, and push the same PR branch (with --force-with-lease after a rebase)."
                ),
                None => format!(
                    "The base moved at reviewed head {head}. Fetch origin/{base}, update the task branch with it (rebase, or merge origin/{base} when the brief says not to rebase), run the relevant checks, and push the same PR branch (with --force-with-lease after a rebase)."
                ),
            },
            MergeObstruction::FailedRequired(names) => format!(
                "Checks that gate the merge failed at {head}: {names:?}. Inspect those failures. \
                 1) If the diff caused them, fix the task branch, run the relevant checks, and push the new head to the same PR branch. \
                 2) If they are a transient flake the diff did not cause, rerun the failed checks, then report the unchanged head once none is failing, with \"code_changed\": false inside \"work\", and name the rerun in the summary. \
                 3) If they are a deterministic base-branch failure on origin/{base} that your diff did not cause (for example, a broken commit already on {base} whose fix has not landed yet), do not ask the planner: report `base_failure` with `base_head` set to the broken origin/{base} full SHA, a `summary` naming the failing checks and base cause, and optional `fix_url` if a fix PR in this repository is already open; Nucleus will wait for the published fix and resume this task on the repaired base."
            ),
        };
        let is_failed_required = matches!(cause, MergeObstruction::FailedRequired(_));
        let suffix = if is_failed_required {
            "For cases 1 and 2, report the published head for fresh review."
        } else {
            "Report the published head for fresh review."
        };
        WorkContinuation {
            refresh_approval: None,
            held_context: None,
            instruction: format!("{instruction} {suffix}"),
            require_new_head_from: Some(head),
            checks_may_rerun: is_failed_required,
            base_failure_allowed: is_failed_required,
            base_failure: None,
        }
    }
}

impl Observation {
    fn recoverable_merge(&self, task: &Task) -> Option<MergeRecovery> {
        let Observed::Known(Forge::Open { pr, checks }) = &self.forge else {
            return None;
        };
        if task.phase != Phase::Merging
            || task.threads.get(Role::Worker).is_none()
            || !task.approves(&pr.head)
        {
            return None;
        }
        let cause = match checks {
            CheckState::Conflict => MergeObstruction::Conflict,
            CheckState::BaseMoved => MergeObstruction::BaseMoved { can_carry: true },
            CheckState::BaseMovedWithUnreadyChecks => {
                MergeObstruction::BaseMoved { can_carry: false }
            }
            CheckState::FailedRequired(names) => MergeObstruction::FailedRequired(names.clone()),
            CheckState::PreStartCancelled(cancelled) => {
                MergeObstruction::FailedRequired(cancelled.checks.clone())
            }
            _ => return None,
        };
        Some(MergeRecovery {
            head: pr.head.clone(),
            cause,
        })
    }
}

fn merged_signal(task: &Task, pr: &PullRequest, pending_review: Option<Review>) -> Signal {
    if task.approves(&pr.head) || pending_review == Some(Review::Approve) {
        pending_review.map_or(Signal::MergeConfirmed, |review| {
            Signal::ReviewSettled(ReviewSettlement::Merged(review))
        })
    } else {
        Signal::Question(Question::Accept {
            head: pr.head.clone(),
        })
    }
}

fn launch(task: &Task, observation: &Observation, role: Role) -> Signal {
    let Some(retained) = task.threads.get(role) else {
        return Signal::Start(role, Launch::Create);
    };
    match &observation.host {
        Observed::Known(Host::Retained { thread, state }) if thread == retained => match state {
            RetainedThread::Queueable => Signal::Start(
                role,
                Launch::Continue {
                    thread: thread.clone(),
                },
            ),
            RetainedThread::Gone => Signal::Start(role, Launch::Create),
        },
        _ => Signal::Wait(WaitReason::HostUnknown),
    }
}

impl Observation {
    pub(crate) fn supersedes_question(&self, task: &Task) -> bool {
        matches!((&task.question, self.pr()), (Some(question), Some(pr)) if question.outdated_at(&pr.head))
    }

    // Re-evaluate the condition that asked the question. Missing evidence
    // cannot resolve it, and resolving it does not authorize any native effect.
    pub(crate) fn resolves_repair(&self, task: &Task) -> bool {
        let (Some(question), Observed::Known(forge)) = (&task.question, &self.forge) else {
            return false;
        };
        if matches!(question.question, Question::Allowance { .. })
            && matches!(forge, Forge::Merged { .. })
        {
            return true;
        }
        let Question::Repair(repair) = question.question else {
            return false;
        };
        if task.run.is_some() {
            return false;
        }
        match repair {
            Repair::PullRequestUnavailable => {
                matches!(forge, Forge::Open { .. } | Forge::Merged { .. })
            }
            Repair::WorkspaceHeadMismatch => match forge {
                Forge::Open { pr, .. } => match &self.workspace {
                    Observed::Known(Workspace::Clean(head)) => *head == pr.head,
                    Observed::Known(Workspace::Absent) => true,
                    Observed::Known(Workspace::Dirty | Workspace::ReviewDirty { .. })
                    | Observed::Unknown => false,
                },
                _ => true,
            },
            Repair::RevisionHasSameHead => {
                forge.pr().is_some_and(|pr| question.outdated_at(&pr.head))
            }
            Repair::MergeBlocked => {
                self.recoverable_merge(task).is_some()
                    || !matches!(
                        forge,
                        Forge::Open {
                            checks: CheckState::Blocked
                                | CheckState::Conflict
                                | CheckState::BaseMoved
                                | CheckState::BaseMovedWithUnreadyChecks
                                | CheckState::FailedRequired(_)
                                | CheckState::Unknown,
                            ..
                        }
                    )
            }
            Repair::MergeUnconfirmed => matches!(forge, Forge::Merged { .. }),
            // Only the operator releases an open PR at the asked head.
            Repair::MergeUnanswered | Repair::MergeReceiptContradicted => {
                !matches!(forge, Forge::Open { .. })
            }
        }
    }

    pub(crate) fn current(&self, expected: &str) -> Option<RunState> {
        match &self.host {
            Observed::Known(Host::ProviderLimited { instance, .. }) if instance == expected => {
                Some(RunState::UsageLimited)
            }
            Observed::Known(Host::Current { instance, state }) if instance == expected => {
                Some(*state)
            }
            _ => None,
        }
    }

    pub(crate) fn pr(&self) -> Option<&PullRequest> {
        match &self.forge {
            Observed::Known(forge) => forge.pr(),
            Observed::Unknown => None,
        }
    }
}
