use std::{fmt, num::NonZeroU64};

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::decision::{
    Action, CloseWorkspace, Decision, Forge, Launch, Observation, Observed, RunState, Transition,
    decide, decision,
};
use crate::model::{
    Acceptance, Authority, Brief, CallbackCredential, CredentialDigest, Head, Hold, HoldBy,
    LaunchInputs, OpenQuestion, Phase, PreparedLaunch, Question, Repair, Report, ReportAcceptance,
    ReportArtifact, ReportReceipt, Role, Run, Task, Verdict, WorkContinuation,
};
use crate::profiles::{BriefPolicy, ProfileLaunch};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    Move(Phase),
    MoveWork {
        instruction: String,
    },
    Complete {
        version: i64,
        artifact: ReportArtifact,
        reason: String,
    },
    Done {
        reason: String,
    },
    Answer(Answer),
    Cancel,
    Amend(String),
    Hold(String),
    Release,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Work(String),
    Retry,
    Extend,
    Accept { head: Head, reason: String },
}

impl Question {
    /// The CLI answer accepted for this question, following the task reference.
    #[must_use]
    pub const fn answer_form(&self) -> Option<&'static str> {
        match self {
            Self::Repair(Repair::MergeUnanswered | Repair::MergeReceiptContradicted)
            | Self::Retry { .. } => Some("retry"),
            Self::DirtyReview { .. } => None,
            Self::Work { .. } | Self::Repair(_) => Some("work TEXT"),
            Self::Allowance { .. } => Some("extend"),
            Self::Accept { .. } => Some("accept HEAD REASON"),
            Self::BatchExceptions { .. } => Some("accept HEAD REASON | work TEXT"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandError {
    HeadUnverified,
    HeadChanged,
    MergeAuthorityRequired,
    MergedHeadRequired,
    AnswerDoesNotMatch,
    DirtyReviewNeedsMove,
    ExpectedAnswer(&'static str),
    AcceptanceReasonRequired,
    WorkAnswerRequired,
    OperatorRequired,
    PlannerRequired,
    CancelTerminal,
    BriefVersionsExhausted,
    LaunchSequenceExhausted,
    LaunchNoLongerApplies,
    InvalidReportCredential,
    ReportDoesNotMatch,
    ReportAlreadyReceived,
    RevisionHeadUnchanged,
    ReportPolicyChanged,
    QueuePriorityChanged,
    MergeHoldOwner,
    MergeHoldChangeTooLate,
    MergeHoldNotOperatorOwned,
    MergeHoldIdentityMismatch,
    MergeHoldTerminal,
    ReportOwnerAction,
    ReportAcceptanceMismatch,
    ReportInstructionRequired,
    DoneUnavailable,
    DoneRoleRunning,
    DoneMergeInProgress,
    DoneReasonRequired,
}

impl fmt::Display for CommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::HeadUnverified => "waiting to check the current PR head",
            Self::HeadChanged => "the current PR head no longer matches the task",
            Self::MergeAuthorityRequired => "the current PR head needs approval or acceptance",
            Self::MergedHeadRequired => "the current PR head needs a confirmed merge",
            Self::AnswerDoesNotMatch => "the answer does not match the current question",
            Self::DirtyReviewNeedsMove => "preserve or clean the checkout, then use nucleus move REF reviewing (with --shard for a batch)",
            Self::ExpectedAnswer(form) => {
                return write!(
                    formatter,
                    "the answer does not match the current question. Use nucleus answer REF {form}"
                );
            }
            Self::AcceptanceReasonRequired => "accept requires a nonblank reason",
            Self::WorkAnswerRequired => "work answer requires nonblank text",
            Self::DoneUnavailable => "done requires unfinished ordinary brief work",
            Self::DoneRoleRunning => "a task role has not settled",
            Self::DoneMergeInProgress => "the task is merging or closing a merge",
            Self::DoneReasonRequired => "done requires a nonblank reason",
            Self::OperatorRequired => "only the operator can give this answer",
            Self::PlannerRequired => "only a planner can extend task allowance",
            Self::CancelTerminal => "cannot cancel a finished or cancelled task",
            Self::BriefVersionsExhausted => "the brief version cannot be incremented",
            Self::LaunchSequenceExhausted => "the launch sequence cannot be incremented",
            Self::LaunchNoLongerApplies => {
                "the launch does not match the current task and observation"
            }
            Self::InvalidReportCredential => {
                "the report does not authenticate against the current run"
            }
            Self::ReportDoesNotMatch => "the report does not match the current role or review head",
            Self::ReportAlreadyReceived => "the run already sent a different report",
            Self::RevisionHeadUnchanged => "a revision work report requires a new head after a change request or check failure. Push the revision and report its full SHA. If no code needed to change, report the same head with \"code_changed\": false inside \"work\"",
            Self::ReportPolicyChanged => {
                "amend cannot change report-only delivery or its attached lanes; resubmit"
            }
            Self::QueuePriorityChanged => {
                "queue.priority is read at admission only; use promote or demote commands"
            }
            Self::MergeHoldOwner => "the task's planner or the operator must release it",
            Self::MergeHoldChangeTooLate => "the brief's merge hold cannot change once merging has started; use nucleus release REF to lift it",
            Self::MergeHoldNotOperatorOwned => "the task has no operator-owned merge hold",
            Self::MergeHoldIdentityMismatch => "the merge hold identity does not match the current hold",
            Self::MergeHoldTerminal => "cannot release a merge hold on a finished or cancelled task",
            Self::ReportOwnerAction => {
                "use complete to accept the delivered report or move to work with an instruction"
            }
            Self::ReportAcceptanceMismatch => {
                "complete requires a reason and the exact artifact delivered by this task"
            }
            Self::ReportInstructionRequired => "move to work requires an instruction",
        })
    }
}

impl std::error::Error for CommandError {}

/// A local decision bound to the task and observation that justified it.
pub struct Reconciliation<'a> {
    task: &'a Task,
    observation: &'a Observation,
    decision: Decision,
}

impl Reconciliation<'_> {
    #[must_use]
    pub fn action(&self) -> Action {
        self.decision.action()
    }

    /// The service must verify publication before committing a pull request review.
    #[must_use]
    pub const fn requires_review_publication(&self) -> bool {
        matches!(
            self.decision,
            Decision::Advance(Transition::SettleReview(_))
        )
    }

    #[must_use]
    pub const fn returns_to_work_after_merge_check(&self) -> bool {
        matches!(
            self.decision,
            Decision::Advance(Transition::RecoverMerge(_))
        )
    }

    /// Apply the decision to its task snapshot after service-owned effects.
    #[must_use]
    pub fn into_updated_task(self, pre_merge_check: Option<&str>) -> Task {
        let mut updated = self.task.clone();
        updated.apply_decision(self.decision, self.observation, pre_merge_check);
        updated
    }
}

impl Task {
    /// Plan a local update using the service's exact observations.
    #[must_use]
    pub fn plan_reconciliation<'a>(&'a self, observation: &'a Observation) -> Reconciliation<'a> {
        Reconciliation {
            task: self,
            observation,
            decision: decision(self, observation),
        }
    }

    /// Apply local decisions against the same observation that justified them.
    /// External effects remain the service's responsibility.
    pub fn reconcile(&mut self, observation: &Observation) -> Action {
        self.reconcile_with_pre_merge_check(observation, None)
    }

    /// Apply local decisions against the same observation, naming the project's
    /// pre-merge check in any base-moved worker recovery instruction.
    pub fn reconcile_with_pre_merge_check(
        &mut self,
        observation: &Observation,
        pre_merge_check: Option<&str>,
    ) -> Action {
        let decision = decision(self, observation);
        let action = decision.action();
        self.apply_decision(decision, observation, pre_merge_check);
        action
    }

    fn apply_decision(
        &mut self,
        decision: Decision,
        observation: &Observation,
        pre_merge_check: Option<&str>,
    ) {
        let action = match decision {
            Decision::Advance(transition) => {
                self.advance(transition, observation, pre_merge_check);
                return;
            }
            Decision::Action(action) => action,
        };
        match action {
            Action::Revoke => {
                if let Some(run) = &mut self.run {
                    run.revoked = true;
                }
            }
            Action::Relaunch(_) => {
                self.settle_run(observation);
                self.attempts += 1;
            }
            Action::Ask(question) => {
                self.settle_run(observation);
                if let Some(pr) = observation.pr() {
                    self.observe_pr(pr);
                }
                if matches!(question, Question::Retry { .. }) {
                    self.attempts = 3;
                }
                self.question = Some(OpenQuestion {
                    head: self.pr.as_ref().map(|pr| pr.head.clone()),
                    question,
                    delivery: None,
                    operator_decline: None,
                    operator_decline_planner: None,
                });
            }
            Action::Advance(_)
            | Action::Launch { .. }
            | Action::RemindReport
            | Action::Wait(_)
            | Action::Merge { .. }
            | Action::RerunChecks { .. }
            | Action::Close { .. }
            | Action::Nothing => {}
        }
    }

    /// Observe an external merge whose pending report has no published approval.
    /// Retain any previously applied authority, or ask for explicit acceptance.
    #[must_use]
    pub fn reconcile_external_merge_without_pending_review(
        &mut self,
        observation: &Observation,
    ) -> Action {
        if matches!(observation.forge, Observed::Known(Forge::Merged { .. }))
            && self.run().is_some_and(|run| {
                !run.revoked() && matches!(run.report(), Some(Report::Review { .. }))
            })
        {
            self.settle_run(observation);
        }
        self.reconcile(observation)
    }

    fn advance(
        &mut self,
        transition: Transition,
        observation: &Observation,
        pre_merge_check: Option<&str>,
    ) {
        let phase = transition.phase();
        if observation.resolves_repair(self) {
            self.question = None;
        }
        let exhausted = matches!(transition, Transition::Exhausted);
        let run = self.settle_run(observation);
        // Stopping a revoked run leaves the task in place, unless it spent the last attempt.
        if !exhausted && run.as_ref().is_some_and(|run| run.revoked) {
            return;
        }
        if self.phase != phase {
            self.threads.missing_report_from = None;
        }
        let reminder_cause = run
            .as_ref()
            .filter(|run| run.report_reminder_for().is_some() && run.report.is_none())
            .and_then(|run| {
                let state = observation.current(&run.launch.instance)?;
                Some(crate::decision::missing_report_cause(
                    run.launch.role,
                    state,
                ))
            });
        let report = run.filter(|run| !run.revoked).and_then(|run| run.report);
        if let Some(state) = &mut self.report_state {
            if let Some(report) = report {
                match report {
                    Report::ReportReady(delivery) => state.delivery = Some(delivery),
                    Report::Blocked(failure) | Report::Error(failure) => {
                        state.failure = Some(failure.summary);
                    }
                    _ => {}
                }
            } else if phase == Phase::Blocked {
                state.failure = Some(self.threads.last_provider_limit.clone().or(reminder_cause).map_or_else(
                    || "The worker did not deliver an authenticated report.".into(),
                    |cause| {
                        format!(
                            "{cause} Inspect the retained thread and use Move to work to retry."
                        )
                    },
                ));
            }
            self.phase = phase;
            self.attempts = if exhausted { 3 } else { 0 };
            return;
        }
        if let Some(pr) = observation.pr() {
            self.observe_pr(pr);
        }
        if phase != Phase::Reviewing {
            self.threads.same_head_revision_summary = None;
        } else if let Some(Report::Work(work)) = &report
            && self.revisits_head(&work.pull_request.head)
        {
            self.threads
                .same_head_revision_summary
                .clone_from(&work.summary);
        }
        if phase == Phase::Reviewing
            && let (Some(author), Some(Report::Work(work))) =
                (&mut self.threads.review_author, &report)
            && self.pr.as_ref() == Some(&work.pull_request)
        {
            author.worker_head = Some(work.pull_request.head.clone());
        }
        if let Transition::RecoverMerge(recovery) = transition {
            self.request_work(recovery.work_continuation(&self.identity.base, pre_merge_check));
            return;
        }
        if phase != Phase::Working {
            self.work_continuation = None;
        }
        if let Transition::SettleReview(settlement) = transition
            && let Some(decision) = settlement.applied_verdict()
            && let Some(Report::Review {
                head,
                summary,
                no_code_defect,
                ..
            }) = report
        {
            self.threads.batch_approval_instance = None;
            self.threads.applied_review_sequence = Some(self.threads.launch_sequence);
            self.verdict = Some(Verdict::Reviewed {
                head,
                decision,
                summary,
                no_code_defect,
            });
        }
        if self.phase != phase {
            self.attempts = 0;
            self.phase = phase;
        }
    }

    fn settle_run(&mut self, observation: &Observation) -> Option<Run> {
        let run = self.run.take()?;
        self.threads.last_provider_limit = match &observation.host {
            Observed::Known(crate::Host::ProviderLimited { instance, cause })
                if instance == &run.launch.instance && run.report.is_none() && !run.revoked =>
            {
                Some(cause.clone())
            }
            _ => None,
        };
        // An older writer kept the preceding settled path while the next role ran.
        // Its one report reminder, if any, also consumed a launch sequence.
        if let Some(previous) = self.threads.settled_scratch.take()
            && let Some(sequence) = self
                .threads
                .launch_sequence
                .checked_sub(1 + u64::from(run.report_reminder_for.is_some()))
            && sequence > 0
        {
            self.threads
                .earlier_scratch
                .entry(sequence)
                .or_insert(previous);
        }
        self.threads.settled_scratch.clone_from(&run.launch.scratch);
        if let Some(state) = &mut self.report_state
            && let Some(head) = run.report.as_ref().and_then(Report::source_head)
            && !state.reported_heads.contains(head)
        {
            state.reported_heads.push(head.clone());
        }
        if (!run.revoked && run.report.is_some())
            || observation
                .current(&run.launch.instance)
                .is_some_and(RunState::ended)
        {
            self.threads.bind(&run.launch);
        }
        if self.wave_review_head().is_some()
            && matches!(
                observation.current(&run.launch.instance),
                Some(RunState::ContextPressure | RunState::AssignmentRejected)
            )
        {
            self.rotate_wave_reviewer();
        }
        Some(run)
    }

    /// Finish closeout with fresh evidence after any requested workspace removal.
    /// Returns whether the task closed.
    pub fn finish_close(&mut self, observation: &Observation) -> bool {
        if matches!(
            decide(self, observation),
            Action::Close {
                workspace: CloseWorkspace::AlreadyAbsent | CloseWorkspace::Retain,
                ..
            }
        ) {
            self.advance(Transition::Phase(Phase::Done), observation, None);
            true
        } else {
            false
        }
    }

    /// Close with an obligation after the removal adapter proves a Git lock on
    /// the owned checkout at the exact merged pull request head.
    pub fn finish_close_with_locked_checkout(
        &mut self,
        observation: &Observation,
    ) -> Option<Action> {
        let Observed::Known(Forge::Merged { pr, .. }) = &observation.forge else {
            return None;
        };
        if self.pull_request() != Some(pr) {
            return None;
        }
        let Action::Close {
            commit,
            workspace: CloseWorkspace::RemoveClean { .. },
        } = decide(self, observation)
        else {
            return None;
        };
        self.advance(Transition::Phase(Phase::Done), observation, None);
        Some(Action::Close {
            commit,
            workspace: CloseWorkspace::Retain,
        })
    }

    /// Retire the authority for the exact head GitHub refused as mismatched.
    /// Keep the binding in Merging while the forge still shows the old head.
    #[must_use]
    pub fn merge_head_mismatched(&mut self, attempted: &Head) -> bool {
        if self.phase != Phase::Merging
            || self.run.is_some()
            || !self.approves(attempted)
            || !self.pr.as_ref().is_some_and(|pr| &pr.head == attempted)
        {
            return false;
        }
        self.verdict = None;
        self.attempts = 0;
        true
    }

    /// Reserve a new run before sending it to T3, freezing the selected profile
    /// and the subscription it charges with the adapter's prepared wire. The
    /// task assigns a new instance and derives its bearer from the supplied
    /// random seed. Keep the bearer in the owner-only ticket. The same durable
    /// reservation owns both the first send and a verified replay.
    ///
    /// # Errors
    /// Returns an error if the launch no longer applies or IDs are exhausted.
    pub fn reserve_grouped_launch(
        &mut self,
        observation: &Observation,
        inputs: LaunchInputs,
        seed: &[u8; 32],
        intent: Option<ProfileLaunch>,
        group: String,
    ) -> Result<CallbackCredential, CommandError> {
        let Action::Launch { role, via } = decide(self, observation) else {
            return Err(CommandError::LaunchNoLongerApplies);
        };
        let (via, profile) = if let Some(intent) = intent {
            if intent.role != role
                || intent.previous != via
                || intent.instance != self.next_launch_instance()?
                || intent.brief != self.brief
                || intent.pr != self.pr
                || intent.findings.as_deref() != crate::profiles::applied_changes(self, observation)
            {
                return Err(CommandError::LaunchNoLongerApplies);
            }
            (intent.via, Some(intent.profile))
        } else {
            (via, None)
        };
        let valid_thread = match via {
            Launch::Create => self.threads.get(role) != Some(inputs.thread.as_str()),
            Launch::Continue { thread } => inputs.thread == thread,
            Launch::SendPrepared => false,
        };
        if !valid_thread || self.threads.get(role.other()) == Some(inputs.thread.as_str()) {
            return Err(CommandError::LaunchNoLongerApplies);
        }
        let sequence = self.next_launch_sequence()?;
        let id = &self.identity.id;
        let instance = self.launch_instance(sequence);
        let (phase, review_head) = match role {
            Role::Worker => ("working", None),
            Role::Reviewer => (
                "reviewing",
                self.wave_review_head()
                    .cloned()
                    .or_else(|| observation.pr().map(|pr| pr.head.clone())),
            ),
        };
        let head = observation.pr().map_or("none", |pr| pr.head.as_str());
        let label = format!("task-{id}-{phase}-{head}-{}", self.attempts);
        let bearer = launch_credential(seed, &instance);
        if let Some(path) = self.threads.settled_scratch.take() {
            self.threads
                .earlier_scratch
                .insert(self.threads.launch_sequence, path);
        }
        self.threads.launch_sequence = sequence;
        self.run = Some(Run {
            launch: PreparedLaunch {
                instance,
                thread: inputs.thread,
                role,
                label,
                started_at: inputs.started_at,
                credential: CredentialDigest(Sha256::digest(bearer.as_bytes()).into()),
                input: inputs.input,
                review_head,
                scratch: inputs.scratch,
                scratch_root_id: None,
                profile,
                subscription_group: Some(group),
            },
            report: None,
            revoked: false,
            preparing_stalled: false,
            last_send_at_ms: None,
            rejected_awaiting_archive: false,
            report_reminder_for: None,
        });
        Ok(bearer)
    }

    /// Settle the exact quiescent wave worker without passing a wave report
    /// through the ordinary pull request decision.
    #[must_use]
    pub fn settle_wave_worker(&mut self, observation: &Observation, rotate: bool) -> bool {
        let Some(run) = &self.run else {
            return false;
        };
        if run.launch.role != Role::Worker
            || !observation
                .current(&run.launch.instance)
                .is_some_and(RunState::quiescent)
        {
            return false;
        }
        self.settle_run(observation);
        self.attempts = 0;
        if rotate {
            self.rotate_wave_worker();
        }
        true
    }

    /// Settle a quiescent wave worker that stalled while preparing, counting
    /// the recovery against `attempts` and asking for retry once the bound
    /// (3 attempts) is exhausted.
    #[must_use]
    pub fn settle_stalled_wave_worker(&mut self, observation: &Observation) -> Action {
        let Some(run) = &self.run else {
            return Action::Nothing;
        };
        if run.launch.role != Role::Worker
            || !run.preparing_stalled
            || !observation
                .current(&run.launch.instance)
                .is_some_and(RunState::quiescent)
        {
            return Action::Nothing;
        }
        self.settle_run(observation);
        self.rotate_wave_worker();
        if self.attempts < 2 {
            self.attempts += 1;
            Action::Relaunch(Role::Worker)
        } else {
            let question = Question::Retry { role: Role::Worker };
            self.attempts = 3;
            self.question = Some(OpenQuestion {
                head: self.pr.as_ref().map(|pr| pr.head.clone()),
                question: question.clone(),
                delivery: None,
                operator_decline: None,
                operator_decline_planner: None,
            });
            Action::Ask(question)
        }
    }

    /// Start the next wave in a fresh native child while retaining model history.
    pub fn rotate_wave_worker(&mut self) {
        if self.run.is_none()
            && let Some(thread) = self.threads.worker.take()
        {
            self.threads.rotated_workers.insert(thread);
        }
    }

    /// Bind a local review to the exact settled wave head.
    #[must_use]
    pub fn begin_wave_review(&mut self, head: Head) -> bool {
        if self.run.is_some() || self.phase != Phase::Working {
            return false;
        }
        self.phase = Phase::Reviewing;
        self.verdict = None;
        self.threads.batch_approval_instance = None;
        self.threads.applied_review_sequence = None;
        self.threads.wave_review_head = Some(head);
        self.threads.missing_report_from = None;
        self.attempts = 0;
        true
    }

    #[must_use]
    pub fn wave_review_head(&self) -> Option<&Head> {
        self.threads
            .wave_review_head
            .as_ref()
            .filter(|_| self.phase == Phase::Reviewing)
    }

    /// Bind a local verdict after the reviewer is quiescent and HEAD is unchanged.
    #[must_use]
    pub fn finish_wave_review(&mut self, observation: &Observation, rotate: bool) -> bool {
        let Some(expected) = self.wave_review_head() else {
            return false;
        };
        let Some(run) = self.run().filter(|run| !run.revoked) else {
            return false;
        };
        let Some(Report::Review { head, .. }) = run.report() else {
            return false;
        };
        if head != expected
            || observation.workspace != Observed::Known(crate::Workspace::Clean(head.clone()))
            || !observation
                .current(&run.launch.instance)
                .is_some_and(|state| state.quiescent() && state != RunState::ReadyToSend)
        {
            return false;
        }
        let Some(Report::Review {
            head,
            decision,
            mut summary,
            no_code_defect,
            finding_titles,
        }) = self.settle_run(observation).and_then(|run| run.report)
        else {
            return false;
        };
        self.threads.wave_review_head = (decision == crate::Review::Changes).then(|| head.clone());
        self.threads.missing_report_from = None;
        self.phase = Phase::Working;
        self.attempts = 0;
        if decision == crate::Review::Changes {
            use std::fmt::Write as _;
            for title in finding_titles {
                let _ = write!(summary, "\n- {title}");
            }
            self.threads.applied_review_sequence = Some(self.threads.launch_sequence);
            self.verdict = Some(Verdict::Reviewed {
                head,
                decision,
                summary,
                no_code_defect,
            });
        } else if rotate {
            self.rotate_wave_reviewer();
        }
        true
    }

    /// Retire the local reviewer's thread while preserving checkout custody.
    pub fn rotate_wave_reviewer(&mut self) {
        if let Some(thread) = self.threads.reviewer.take() {
            self.threads.rotated_workers.insert(thread);
        }
    }

    /// Keep custody of a replaced shard role through checkout retirement.
    pub fn retain_replaced_batch_role(&mut self) {
        if let Some(run) = &self.run
            && let Some(thread) = self.threads.get(run.launch.role)
            && thread != run.launch.thread
        {
            self.threads.rotated_workers.insert(thread.to_owned());
        }
    }

    /// Apply the formal approval whose publication was verified by the service.
    #[must_use]
    pub fn apply_batch_approval(
        &mut self,
        pr: &crate::PullRequest,
        instance: String,
        summary: String,
    ) -> bool {
        if self.phase != Phase::Reviewing
            || self.pr.as_ref() != Some(pr)
            || self.run.is_some()
            || self.question.is_some()
            || self.hold.is_some()
            || self.wave_review_head().is_some()
        {
            return false;
        }
        self.verdict = Some(Verdict::Reviewed {
            head: pr.head.clone(),
            decision: crate::Review::Approve,
            summary,
            no_code_defect: false,
        });
        self.threads.applied_review_sequence = None;
        self.threads.batch_approval_instance = Some(instance);
        self.phase = Phase::Merging;
        self.attempts = 0;
        true
    }

    #[must_use]
    pub const fn has_batch_approval(&self) -> bool {
        self.threads.batch_approval_instance.is_some()
    }

    #[must_use]
    pub const fn batch_exceptions_accepted(&self) -> bool {
        self.threads.batch_exceptions_accepted
    }

    /// Clear local work instructions before creating or updating the shard PR.
    pub fn finish_batch_waves(&mut self) {
        self.work_continuation = None;
        self.threads.wave_review_head = None;
    }

    /// Ask the planner to accept the remaining exceptions or guide a finite retry.
    #[must_use]
    pub fn ask_batch_exceptions(&mut self, head: Head, prompt: String) -> Option<Question> {
        if self.run.is_some() || self.question.is_some() {
            return None;
        }
        let question = Question::BatchExceptions { head, prompt };
        self.question = Some(OpenQuestion {
            head: self.pr.as_ref().map(|pr| pr.head.clone()),
            question: question.clone(),
            delivery: None,
            operator_decline: None,
            operator_decline_planner: None,
        });
        Some(question)
    }

    /// Apply manifest-wide controls to a shard. Cancelling keeps the old
    /// run bound and revoked until the host proves quiescence.
    pub fn inherit_batch_controls(&mut self, parent: &Self) {
        self.brief.clone_from(&parent.brief);
        self.queue_priority = parent.queue_priority;
        self.merge_hold.clone_from(&parent.merge_hold);
        self.hold.clone_from(&parent.hold);
        if parent.phase == Phase::Cancelled && !self.phase.is_terminal() {
            self.move_to(Phase::Cancelled);
        }
    }

    /// Set the aggregate phase of a manifest task, or finish a shard without a
    /// pull request after the service has verified workspace custody.
    #[must_use]
    pub fn set_batch_phase(&mut self, phase: Phase) -> bool {
        if self.run.is_some() || self.pr.is_some() {
            return false;
        }
        self.phase = phase;
        true
    }

    /// Reserve a report-only continuation on the exact role thread. The prior
    /// callback remains authoritative until this reservation is committed.
    ///
    /// # Errors
    /// Returns an error unless the exact terminal run still needs its reminder.
    pub fn reserve_report_reminder(
        &mut self,
        observation: &Observation,
        inputs: LaunchInputs,
        seed: &[u8; 32],
    ) -> Result<CallbackCredential, CommandError> {
        if decide(self, observation) != Action::RemindReport {
            return Err(CommandError::LaunchNoLongerApplies);
        }
        let prior = self
            .run
            .as_ref()
            .ok_or(CommandError::LaunchNoLongerApplies)?;
        if prior.launch.thread != inputs.thread {
            return Err(CommandError::LaunchNoLongerApplies);
        }
        let sequence = self.next_launch_sequence()?;
        let instance = self.launch_instance(sequence);
        let bearer = launch_credential(seed, &instance);
        let mut launch = prior.launch.clone();
        let original = std::mem::replace(&mut launch.instance, instance);
        launch.started_at = inputs.started_at;
        launch.credential = CredentialDigest(Sha256::digest(bearer.as_bytes()).into());
        launch.input = inputs.input;
        launch.scratch = inputs.scratch;
        launch.scratch_root_id = None;
        self.threads.bind(&launch);
        if let Some(path) = &prior.launch.scratch {
            self.threads
                .earlier_scratch
                .insert(self.threads.launch_sequence, path.clone());
        }
        self.threads.launch_sequence = sequence;
        self.run = Some(Run {
            launch,
            report: None,
            revoked: false,
            preparing_stalled: false,
            last_send_at_ms: None,
            rejected_awaiting_archive: false,
            report_reminder_for: Some(original),
        });
        Ok(bearer)
    }

    /// Retire a proven unsent reservation so another subscription can be selected.
    pub fn discard_paused_reservation(&mut self, observation: &Observation) -> bool {
        let Some(run) = self.run.as_ref().filter(|run| {
            !run.revoked
                && run.last_send_at_ms.is_none()
                && run.report.is_none()
                && observation.current(&run.launch.instance) == Some(RunState::ReadyToSend)
        }) else {
            return false;
        };
        if let Some(original) = &run.report_reminder_for {
            self.threads.missing_report_from = Some(original.clone());
        }
        self.run = None;
        true
    }

    /// Obtain the ID the next reservation will use so the caller can freeze its wire.
    ///
    /// # Errors
    /// Returns an error when the launch sequence is exhausted.
    pub fn next_launch_instance(&self) -> Result<String, CommandError> {
        Ok(self.launch_instance(self.next_launch_sequence()?))
    }

    /// Earlier run instances and their durable scratch bindings, newest first.
    pub fn earlier_run_scratch(&self) -> impl Iterator<Item = (String, Option<&std::path::Path>)> {
        (1..self.threads.launch_sequence).rev().map(|sequence| {
            (
                self.launch_instance(sequence),
                self.threads
                    .earlier_scratch
                    .get(&sequence)
                    .map(std::path::PathBuf::as_path),
            )
        })
    }

    /// Last run and its recorded scratch directory for checkout retirement.
    #[must_use]
    pub fn settled_scratch(&self) -> Option<(String, Option<&std::path::Path>)> {
        (self.threads.launch_sequence > 0).then(|| {
            (
                self.launch_instance(self.threads.launch_sequence),
                self.threads.settled_scratch.as_deref(),
            )
        })
    }

    /// Record the Barge root identifier bound to the reserved run's scratch directory.
    pub fn set_run_scratch_root_id(&mut self, root_id: String) {
        if let Some(run) = &mut self.run {
            run.launch.scratch_root_id = Some(root_id);
        }
    }

    /// The immutable run instance whose review was applied to the task.
    #[must_use]
    pub fn applied_review_instance(&self) -> Option<String> {
        self.threads.batch_approval_instance.clone().or_else(|| {
            self.threads
                .applied_review_sequence
                .map(|sequence| self.launch_instance(sequence))
        })
    }

    fn launch_instance(&self, sequence: u64) -> String {
        format!("task-{}-run-{sequence}", self.identity.id)
    }

    fn next_launch_sequence(&self) -> Result<u64, CommandError> {
        self.threads
            .launch_sequence
            .checked_add(1)
            .ok_or(CommandError::LaunchSequenceExhausted)
    }

    /// Record a possible native write. Persist this update before the write, even
    /// on a replay used to settle a revoked run. Times are Unix milliseconds.
    ///
    /// # Errors
    /// Returns an error if the task was cancelled, the run was replaced or the
    /// timestamp went backwards.
    pub fn record_send(&mut self, instance: &str, now_ms: u64) -> Result<(), CommandError> {
        if self.phase == Phase::Cancelled {
            return Err(CommandError::LaunchNoLongerApplies);
        }
        let run = self
            .run
            .as_mut()
            .filter(|run| run.launch.instance == instance)
            .ok_or(CommandError::LaunchNoLongerApplies)?;
        if run.rejected_awaiting_archive || run.last_send_at_ms.is_some_and(|prior| prior >= now_ms)
        {
            return Err(CommandError::LaunchNoLongerApplies);
        }
        run.last_send_at_ms = Some(now_ms);
        self.threads.bind(&run.launch);
        self.threads.missing_report_from = None;
        Ok(())
    }

    /// Keep a confirmed rejection while the revoked review's archive is read back.
    /// # Errors
    /// Returns an error if this was not a possibly sent, revoked review.
    pub fn record_rejected_stop(&mut self, instance: &str) -> Result<(), CommandError> {
        let run = self
            .run
            .as_mut()
            .filter(|run| {
                run.launch.instance == instance
                    && run.revoked
                    && run.launch.role == Role::Reviewer
                    && run.last_send_at_ms.is_some()
            })
            .ok_or(CommandError::LaunchNoLongerApplies)?;
        run.rejected_awaiting_archive = true;
        Ok(())
    }

    /// Keep one authenticated report until the service observes the turn settle.
    /// An identical retry is harmless while the same run is current.
    ///
    /// # Errors
    /// Returns an error for an obsolete credential, a report for a different
    /// role or head, a head under a change request or check rerun without a
    /// `code_changed: false` declaration, or a conflicting second report.
    pub fn record_report(
        &mut self,
        instance: &str,
        credential: &[u8; 32],
        report: Report,
    ) -> Result<(), CommandError> {
        self.record_role_report(instance, credential, report, false)
    }

    /// Authenticate and record a wave callback after the adapter verifies its
    /// exact lease and checkout evidence.
    ///
    /// # Errors
    /// Returns an error when the callback does not match a sent worker run.
    pub fn record_wave_report(
        &mut self,
        instance: &str,
        credential: &[u8; 32],
        report: crate::batch::WaveComplete,
    ) -> Result<(), CommandError> {
        self.record_role_report(instance, credential, Report::WaveComplete(report), true)
    }

    fn record_role_report(
        &mut self,
        instance: &str,
        credential: &[u8; 32],
        report: Report,
        wave: bool,
    ) -> Result<(), CommandError> {
        if self.replay_report(instance, credential, &report)? {
            return Ok(());
        }
        let active = self.authenticate_run(instance, credential)?;
        let role = active.launch.role;
        if (self.report_state.is_some() || wave) && active.last_send_at_ms.is_none() {
            return Err(CommandError::InvalidReportCredential);
        }
        match (&report, role, self.report_state.as_ref()) {
            (Report::Work(work), Role::Worker, None)
                if active.report().is_none() && self.lacks_unchanged_declaration(work) =>
            {
                return Err(CommandError::RevisionHeadUnchanged);
            }
            (Report::WaveComplete(_), Role::Worker, None) if wave => {}
            (Report::Question { .. }, _, None)
            | (Report::Work(_), Role::Worker, None)
            | (Report::Blocked(_) | Report::Error(_), Role::Worker, Some(_)) => {}
            (Report::ReportReady(delivery), Role::Worker, Some(state))
                if delivery
                    .artifact
                    .as_ref()
                    .map(|artifact| artifact.key.as_str())
                    == state.lane.as_deref() => {}
            (Report::Review { head, .. }, Role::Reviewer, None)
                if self
                    .run
                    .as_ref()
                    .and_then(|run| run.launch.review_head.as_ref())
                    == Some(head) => {}
            _ => return Err(CommandError::ReportDoesNotMatch),
        }
        let run = self
            .run
            .as_mut()
            .ok_or(CommandError::InvalidReportCredential)?;
        match &run.report {
            Some(prior) if prior != &report => Err(CommandError::ReportAlreadyReceived),
            Some(_) => Ok(()),
            None => {
                let finishes_task = self.hold.is_none()
                    && matches!(
                        &report, Report::ReportReady(delivery) if delivery.artifact.is_none()
                    );
                if let Some(state) = &mut self.report_state {
                    state.receipts.push(ReportReceipt {
                        instance: instance.into(),
                        credential: run.launch.credential.clone(),
                        report: report.clone(),
                    });
                }
                run.report = Some(report);
                if finishes_task {
                    self.advance(
                        Transition::Phase(Phase::Done),
                        &Observation {
                            host: Observed::Unknown,
                            forge: Observed::Unknown,
                            workspace: Observed::Unknown,
                        },
                        None,
                    );
                    self.question = None;
                }
                Ok(())
            }
        }
    }

    /// Check an already accepted callback without regranting lane or run authority.
    ///
    /// # Errors
    /// Returns an error when an authenticated attempt conflicts with its receipt.
    pub fn replay_report(
        &self,
        instance: &str,
        credential: &[u8; 32],
        report: &Report,
    ) -> Result<bool, CommandError> {
        let Some(receipt) = self.report_state.as_ref().and_then(|state| {
            state
                .receipts
                .iter()
                .find(|receipt| receipt.instance == instance)
        }) else {
            return Ok(false);
        };
        let digest: [u8; 32] = Sha256::digest(credential).into();
        if !bool::from(receipt.credential.0.ct_eq(&digest)) {
            return Err(CommandError::InvalidReportCredential);
        }
        if receipt.report != *report {
            return Err(CommandError::ReportAlreadyReceived);
        }
        Ok(true)
    }

    /// Authenticate a bearer against the current unrevoked run, without granting owner authority.
    ///
    /// # Errors
    /// Returns an error when the instance or bearer no longer matches.
    pub fn authenticate_run(
        &self,
        instance: &str,
        credential: &[u8; 32],
    ) -> Result<&Run, CommandError> {
        self.run
            .as_ref()
            .filter(|run| run.authenticates(instance, credential))
            .ok_or(CommandError::InvalidReportCredential)
    }

    /// Apply an authorized command. A revoked run stays bound until a later pass
    /// observes it quiescent, even when the new phase is terminal.
    ///
    /// # Errors
    /// Returns an error if the command's head evidence is missing or no longer
    /// matches, a move fails the merge gate, or an answer is invalid.
    pub fn command(
        &mut self,
        command: Command,
        authority: &Authority,
        observation: &Observation,
    ) -> Result<(), CommandError> {
        self.command_as(command, authority, false, observation)
    }

    /// [`Self::command`] for a caller the service may have resolved as the
    /// task's responsible planner, who can release another planner's merge hold.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::command`].
    pub fn command_as(
        &mut self,
        command: Command,
        authority: &Authority,
        task_planner: bool,
        observation: &Observation,
    ) -> Result<(), CommandError> {
        match command {
            Command::Move(phase) => {
                self.check_move(phase, observation)?;
                self.move_to(phase);
            }
            Command::MoveWork { instruction } => self.move_work(&instruction)?,
            Command::Complete {
                version,
                artifact,
                reason,
            } => {
                let report = self
                    .report_state
                    .as_mut()
                    .ok_or(CommandError::ReportOwnerAction)?;
                let acceptance = ReportAcceptance {
                    version,
                    artifact,
                    owner: Acceptance {
                        authority: authority.clone(),
                        reason: reason.trim().to_owned(),
                    },
                };
                if self.phase == Phase::Done && report.acceptance.as_ref() == Some(&acceptance) {
                    return Ok(());
                }
                if self.phase != Phase::ReportReady || self.run.is_some() || self.hold.is_some() {
                    return Err(CommandError::ReportOwnerAction);
                }
                if acceptance.owner.reason.is_empty()
                    || report
                        .delivery
                        .as_ref()
                        .and_then(|delivery| delivery.artifact.as_ref())
                        != Some(&acceptance.artifact)
                {
                    return Err(CommandError::ReportAcceptanceMismatch);
                }
                if !report.receipts.iter().any(|receipt| {
                    matches!(&receipt.report, Report::ReportReady(delivery)
                        if report.delivery.as_ref() == Some(delivery))
                }) {
                    return Err(CommandError::ReportAcceptanceMismatch);
                }
                report.acceptance = Some(acceptance);
                self.move_to(Phase::Done);
            }
            Command::Done { reason } => {
                self.check_done()?;
                if reason.trim().is_empty() {
                    return Err(CommandError::DoneReasonRequired);
                }
                self.move_to(Phase::Done);
            }
            Command::Cancel => {
                if self.phase.is_terminal() {
                    return Err(CommandError::CancelTerminal);
                }
                self.move_to(Phase::Cancelled);
            }
            Command::Answer(answer) => self.answer(answer, authority, observation)?,
            Command::Amend(text) => {
                if let Some(pr) = &self.pr {
                    forge_at_head(observation, Some(&pr.head))?;
                }
                self.amend(text)?;
            }
            Command::Hold(reason) => {
                self.hold = Some(Hold {
                    reason,
                    by: Some(match authority {
                        Authority::Operator { .. } => HoldBy::Operator,
                        Authority::Planner { .. } => HoldBy::Planner,
                    }),
                    actor: None,
                    since_ms: None,
                });
            }
            Command::Release => {
                if self.hold.is_some() {
                    self.hold = None;
                } else {
                    self.check_merge_hold_owner(authority, task_planner)?;
                    self.merge_hold = None;
                }
            }
        }
        Ok(())
    }

    /// Check the local phase and run gates for closing ordinary work without a merge.
    ///
    /// # Errors
    /// Returns an error for a terminal task, a different entry, a merge or a bound run.
    pub fn check_done(&self) -> Result<(), CommandError> {
        if self.report_state.is_some()
            || self.identity.entry != crate::model::Entry::Brief
            || self.phase.is_terminal()
        {
            return Err(CommandError::DoneUnavailable);
        }
        if matches!(self.phase, Phase::Merging | Phase::Closing) {
            return Err(CommandError::DoneMergeInProgress);
        }
        if self.run.is_some() {
            return Err(CommandError::DoneRoleRunning);
        }
        Ok(())
    }

    /// Apply the validated merge hold declaration at admission or when it changes.
    ///
    /// # Errors
    /// Returns an error if a change would override another owner's hold or
    /// if the task has already reached merging.
    pub fn set_brief_merge_hold(
        &mut self,
        reason: Option<&str>,
        authority: &Authority,
        task_planner: bool,
        since_ms: u64,
    ) -> Result<(), CommandError> {
        if matches!(self.phase, Phase::Merging | Phase::Closing) || self.phase.is_terminal() {
            return Err(CommandError::MergeHoldChangeTooLate);
        }
        self.check_merge_hold_owner(authority, task_planner)?;
        let (by, actor) = match authority {
            Authority::Operator { actor } => (HoldBy::Operator, actor),
            Authority::Planner { actor } => (HoldBy::Planner, actor),
        };
        self.merge_hold = reason.map(|reason| Hold {
            reason: reason.into(),
            by: Some(by),
            actor: Some(actor.clone()),
            since_ms: Some(since_ms),
        });
        Ok(())
    }

    /// Release an operator-owned merge hold by its exact hold identity.
    /// Leaves any standard task hold untouched.
    ///
    /// # Errors
    /// Returns an error if the task is terminal, has no operator-owned merge
    /// hold, or the hold identity does not match.
    pub fn release_operator_merge_hold(&mut self, hold_id: &str) -> Result<(), CommandError> {
        if self.phase.is_terminal() {
            return Err(CommandError::MergeHoldTerminal);
        }
        self.check_operator_merge_hold(hold_id)?;
        self.merge_hold = None;
        Ok(())
    }

    /// Replace or remove an operator-owned brief merge hold through a delegated
    /// planner amendment matching the exact hold identity. A replacement hold
    /// keeps operator ownership so subsequent releases or amendments still
    /// require the operator or another delegated action.
    ///
    /// # Errors
    /// Returns an error if the task has reached merging, has no operator-owned
    /// merge hold, or the hold identity does not match.
    pub fn set_delegated_brief_merge_hold(
        &mut self,
        hold_id: &str,
        reason: Option<&str>,
        since_ms: u64,
    ) -> Result<(), CommandError> {
        if matches!(self.phase, Phase::Merging | Phase::Closing) || self.phase.is_terminal() {
            return Err(CommandError::MergeHoldChangeTooLate);
        }
        self.check_operator_merge_hold(hold_id)?;
        let operator_actor = self.merge_hold.as_ref().and_then(|hold| hold.actor.clone());
        self.merge_hold = reason.map(|reason| Hold {
            reason: reason.into(),
            by: Some(HoldBy::Operator),
            actor: operator_actor,
            since_ms: Some(since_ms),
        });
        Ok(())
    }

    fn check_operator_merge_hold(&self, hold_id: &str) -> Result<(), CommandError> {
        let Some(hold) = &self.merge_hold else {
            return Err(CommandError::MergeHoldNotOperatorOwned);
        };
        if !hold.is_operator_owned() {
            return Err(CommandError::MergeHoldNotOperatorOwned);
        }
        if hold.identity() != hold_id {
            return Err(CommandError::MergeHoldIdentityMismatch);
        }
        Ok(())
    }

    /// Whether this caller can pass the merge hold only as the task's
    /// responsible planner: another planner placed it.
    #[must_use]
    pub fn merge_hold_needs_task_planner(&self, authority: &Authority) -> bool {
        matches!(
            (authority, &self.merge_hold),
            (Authority::Planner { actor }, Some(hold))
                if hold.by == Some(HoldBy::Planner) && hold.actor.as_ref() != Some(actor)
        )
    }

    fn check_merge_hold_owner(
        &self,
        authority: &Authority,
        task_planner: bool,
    ) -> Result<(), CommandError> {
        if let Authority::Planner { actor } = authority
            && let Some(hold) = &self.merge_hold
            && (hold.by != Some(HoldBy::Planner)
                || !task_planner && hold.actor.as_ref() != Some(actor))
        {
            return Err(CommandError::MergeHoldOwner);
        }
        Ok(())
    }

    /// Revoke the current run for the operator's global stop. The task keeps
    /// its phase, attempts and question, and the scheduler settles the run
    /// through the same stop custody as a move.
    pub fn revoke_run(&mut self) {
        if let Some(run) = &mut self.run {
            run.revoked = true;
        }
    }

    /// Revoke a run that stayed in `preparing` past the startup bound so
    /// settlement counts the recovery attempt and asks once the bound is hit.
    pub fn revoke_stalled_run(&mut self) {
        if let Some(run) = &mut self.run {
            run.revoked = true;
            run.preparing_stalled = true;
        }
    }

    /// Whether the next launch would be this task's first.
    #[must_use]
    pub fn first_launch(&self) -> bool {
        matches!(self.phase, Phase::Queued | Phase::Working)
            && self.run.is_none()
            && self.identity.entry == crate::Entry::Brief
            && self.threads.get(Role::Worker).is_none()
            && self.threads.get(Role::Reviewer).is_none()
            && self.threads.rotated_workers.is_empty()
    }

    /// Apply the same capacity decision to legacy tasks and new admissions.
    pub fn reconcile_capacity(&mut self) -> Action {
        let action = crate::decision::capacity_blocked(self);
        if let Action::Advance(phase) = action {
            self.phase = phase;
        }
        action
    }

    /// A native reservation is durable even if its first send was never attempted.
    #[must_use]
    pub const fn dispatch_started(&self) -> bool {
        self.threads.launch_sequence != 0 || self.run.is_some()
    }

    fn move_work(&mut self, instruction: &str) -> Result<(), CommandError> {
        let instruction = instruction.trim();
        if instruction.is_empty() {
            return Err(CommandError::ReportInstructionRequired);
        }
        if let Some(report) = &mut self.report_state {
            if !matches!(
                self.phase,
                Phase::Working | Phase::ReportReady | Phase::Blocked | Phase::Error
            ) {
                return Err(CommandError::ReportOwnerAction);
            }
            report.delivery = None;
            report.failure = None;
            report.instruction = Some(instruction.to_owned());
            self.move_to(Phase::Working);
        } else {
            self.request_work(WorkContinuation {
                instruction: instruction.to_owned(),
                require_new_head_from: None,
                checks_may_rerun: false,
            });
        }
        Ok(())
    }

    fn request_work(&mut self, work: WorkContinuation) {
        if self.pr.as_ref().is_some_and(|pr| self.approves(&pr.head)) {
            self.verdict = None;
        }
        self.move_to(Phase::Working);
        self.work_continuation = Some(work);
    }

    fn move_to(&mut self, phase: Phase) {
        if let Some(run) = &mut self.run {
            run.revoked = true;
        }
        self.phase = phase;
        if phase != Phase::Reviewing {
            self.threads.same_head_revision_summary = None;
        }
        self.attempts = 0;
        self.question = None;
        self.work_continuation = None;
        self.threads.missing_report_from = None;
    }

    fn check_move(&self, phase: Phase, observation: &Observation) -> Result<(), CommandError> {
        if matches!(phase, Phase::ReportReady | Phase::Blocked | Phase::Error)
            || (self.report_state.is_some()
                && !(phase == Phase::Cancelled
                    || (self.phase == Phase::Queued && phase == Phase::Working)))
        {
            return Err(CommandError::ReportOwnerAction);
        }
        if !matches!(phase, Phase::Merging | Phase::Closing | Phase::Done) {
            return Ok(());
        }
        let forge = forge_at_head(observation, self.pr.as_ref().map(|pr| &pr.head))?;
        if phase != Phase::Merging && !matches!(forge, Forge::Merged { .. }) {
            return Err(CommandError::MergedHeadRequired);
        }
        if !forge.pr().is_some_and(|pr| self.approves(&pr.head)) {
            return Err(CommandError::MergeAuthorityRequired);
        }
        Ok(())
    }

    fn amend(&mut self, text: String) -> Result<(), CommandError> {
        let previous = BriefPolicy::parse(&self.brief.text).ok();
        let next = BriefPolicy::parse(&text).ok();
        let delivery = |policy: Option<&BriefPolicy>| {
            policy
                .map(|policy| (policy.report_only, policy.report_lane.clone()))
                .unwrap_or_default()
        };
        if delivery(previous.as_ref()) != delivery(next.as_ref())
            || (self.report_state.is_some()
                && (next.is_none()
                    || previous.as_ref().map(BriefPolicy::lanes)
                        != next.as_ref().map(BriefPolicy::lanes)))
        {
            return Err(CommandError::ReportPolicyChanged);
        }
        let priority = |policy: Option<&BriefPolicy>| policy.and_then(|policy| policy.priority);
        if priority(previous.as_ref()) != priority(next.as_ref()) {
            return Err(CommandError::QueuePriorityChanged);
        }
        let version = self
            .brief
            .version
            .checked_add(1)
            .ok_or(CommandError::BriefVersionsExhausted)?;
        let complexity = |policy: Option<&BriefPolicy>| {
            policy
                .and_then(|policy| policy.complexity)
                .unwrap_or_default()
        };
        let before = complexity(previous.as_ref());
        let after = complexity(next.as_ref());
        if before != after {
            self.threads.complexity_raised_at = NonZeroU64::new(version).filter(|_| after > before);
            // Older rows lack the complexity under which the worker was selected.
            // Seed that baseline before changing the brief.
            if let Some(bound) = &mut self.threads.worker_profile {
                bound.complexity.get_or_insert(before);
            }
            if let Some(run) = &mut self.run
                && run.launch.role == Role::Worker
                && let Some(bound) = &mut run.launch.profile
            {
                bound.complexity.get_or_insert(before);
            }
        }
        let projects = std::mem::take(&mut self.brief.worker_notice_projects);
        self.brief = Brief::new(text, version);
        self.set_worker_notice_projects(projects);
        Ok(())
    }

    fn answer(
        &mut self,
        answer: Answer,
        authority: &Authority,
        observation: &Observation,
    ) -> Result<(), CommandError> {
        if self.phase.is_terminal() || observation.supersedes_question(self) {
            return Err(CommandError::AnswerDoesNotMatch);
        }
        let question = self
            .question
            .as_ref()
            .ok_or(CommandError::AnswerDoesNotMatch)?;
        if question.operator_decline.is_some() {
            return Err(CommandError::AnswerDoesNotMatch);
        }
        let check_question_head = || -> Result<(), CommandError> {
            if let Some(head) = &question.head {
                forge_at_head(observation, Some(head))?;
            }
            Ok(())
        };
        match (&question.question, answer) {
            (
                Question::Repair(Repair::MergeUnanswered | Repair::MergeReceiptContradicted),
                answer,
            ) => {
                if !matches!(authority, Authority::Operator { .. }) {
                    return Err(CommandError::OperatorRequired);
                }
                if answer != Answer::Retry {
                    return Err(CommandError::ExpectedAnswer("retry"));
                }
                check_question_head()?;
            }
            (
                Question::BatchExceptions { head, .. },
                Answer::Accept {
                    head: accepted,
                    reason,
                },
            ) if accepted == *head => {
                check_question_head()?;
                if reason.trim().is_empty() {
                    return Err(CommandError::AcceptanceReasonRequired);
                }
                self.threads.batch_exceptions_accepted = true;
            }
            (Question::BatchExceptions { .. }, Answer::Work(instruction)) => {
                if let Some(head) = &question.head
                    && !matches!(forge_at_head(observation, Some(head))?, Forge::Open { .. })
                {
                    return Err(CommandError::AnswerDoesNotMatch);
                }
                self.move_work(&instruction)?;
                self.verdict = None;
            }
            (Question::Repair(Repair::MergeBlocked), Answer::Work(instruction)) => {
                check_question_head()?;
                self.move_work(&instruction)?;
            }
            (Question::Work { .. } | Question::Repair(_), Answer::Work(answer)) => {
                if answer.trim().is_empty() {
                    return Err(CommandError::WorkAnswerRequired);
                }
                check_question_head()?;
                self.amend(format!(
                    "{}\n\nPlanner guidance\n\n{answer}",
                    self.brief.text
                ))?;
            }
            (Question::Allowance { .. }, Answer::Extend) => {
                if !matches!(authority, Authority::Planner { .. }) {
                    return Err(CommandError::PlannerRequired);
                }
            }
            (Question::Retry { .. }, Answer::Retry) => {
                check_question_head()?;
                self.attempts = 0;
            }
            (Question::Accept { head: asked }, Answer::Accept { head, reason })
                if head == *asked =>
            {
                self.accept_external_merge(head, reason, authority, observation)?;
            }
            _ => {
                return Err(question.question.answer_form().map_or(
                    CommandError::DirtyReviewNeedsMove,
                    CommandError::ExpectedAnswer,
                ));
            }
        }
        self.question = None;
        Ok(())
    }

    fn accept_external_merge(
        &mut self,
        head: Head,
        reason: String,
        authority: &Authority,
        observation: &Observation,
    ) -> Result<(), CommandError> {
        if !authority.can_accept(self.identity.entry) {
            return Err(CommandError::OperatorRequired);
        }
        if !matches!(
            forge_at_head(observation, Some(&head))?,
            Forge::Merged { .. }
        ) {
            return Err(CommandError::MergedHeadRequired);
        }
        if reason.trim().is_empty() {
            return Err(CommandError::AcceptanceReasonRequired);
        }
        self.verdict = Some(Verdict::Accepted {
            head,
            acceptance: Acceptance {
                authority: authority.clone(),
                reason,
            },
        });
        Ok(())
    }
}

fn launch_credential(seed: &[u8; 32], instance: &str) -> CallbackCredential {
    CallbackCredential(
        Sha256::new()
            .chain_update(seed)
            .chain_update(instance.as_bytes())
            .finalize()
            .into(),
    )
}

fn forge_at_head<'a>(
    observation: &'a Observation,
    head: Option<&Head>,
) -> Result<&'a Forge, CommandError> {
    let Observed::Known(forge) = &observation.forge else {
        return Err(CommandError::HeadUnverified);
    };
    if let Some(head) = head
        && !forge.pr().is_some_and(|pr| pr.head == *head)
    {
        return Err(CommandError::HeadChanged);
    }
    Ok(forge)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CheckState, Entry, Identity, PullRequest, Review, Workspace};

    fn reviewing(decision: Review) -> (Task, Observation, PullRequest) {
        let pr = PullRequest {
            url: "https://github.com/example/fixture/pull/1".into(),
            head: "a".repeat(40).parse().unwrap(),
        };
        let mut task = Task::new(
            Identity {
                id: "task-1".into(),
                reference: "fixture#1".into(),
                repository: "example/fixture".into(),
                base: "main".into(),
                entry: Entry::ReviewEntry,
                origin_thread: None,
            },
            "Review this change.".into(),
            Some(pr.clone()),
        );
        let mut observation = Observation {
            host: Observed::Unknown,
            forge: Observed::Known(Forge::Open {
                pr: pr.clone(),
                checks: CheckState::Ready,
            }),
            workspace: Observed::Known(Workspace::Clean(pr.head.clone())),
        };
        let bearer = task
            .reserve_grouped_launch(
                &observation,
                LaunchInputs {
                    thread: "reviewer".into(),
                    started_at: 1,
                    input: "Review the exact head.".into(),
                    scratch: None,
                },
                &[7; 32],
                None,
                "fixture-group".into(),
            )
            .unwrap();
        let instance = task.run().unwrap().launch().instance.clone();
        task.record_send(&instance, 1).unwrap();
        task.record_report(
            &instance,
            bearer.as_bytes(),
            Report::Review {
                head: pr.head.clone(),
                decision,
                summary: "Exact-head review.".into(),
                finding_titles: Vec::new(),
                no_code_defect: decision == Review::Changes,
            },
        )
        .unwrap();
        observation.host = Observed::Known(crate::Host::Current {
            instance,
            state: RunState::Ended,
        });
        (task, observation, pr)
    }

    #[test]
    fn exact_head_review_commits_the_selected_verdict() {
        for (decision, phase) in [
            (Review::Approve, Phase::Merging),
            (Review::Changes, Phase::Working),
        ] {
            let (task, observation, pr) = reviewing(decision);
            let plan = task.plan_reconciliation(&observation);
            assert!(plan.requires_review_publication());
            assert_eq!(plan.action(), Action::Advance(phase));
            let updated = plan.into_updated_task(None);
            assert_eq!(updated.phase(), phase);
            assert_eq!(
                updated.verdict(),
                Some(&Verdict::Reviewed {
                    head: pr.head,
                    decision,
                    summary: "Exact-head review.".into(),
                    no_code_defect: decision == Review::Changes,
                })
            );
            assert!(updated.run().is_none());
        }
    }

    #[test]
    fn a_superseded_question_refresh_does_not_commit_a_pending_review() {
        let (mut task, observation, _) = reviewing(Review::Approve);
        task.question = Some(OpenQuestion {
            head: Some("b".repeat(40).parse().unwrap()),
            question: Question::Retry {
                role: Role::Reviewer,
            },
            delivery: None,
            operator_decline: None,
            operator_decline_planner: None,
        });
        let plan = task.plan_reconciliation(&observation);
        assert_eq!(plan.action(), Action::Advance(Phase::Reviewing));
        assert!(!plan.requires_review_publication());
        let updated = plan.into_updated_task(None);
        assert!(updated.question().is_none());
        assert!(updated.run().is_none());
        assert!(updated.verdict().is_none());
    }

    #[test]
    fn a_merged_head_with_a_pending_review_still_owes_publication() {
        let (mut task, mut observation, pr) = reviewing(Review::Approve);
        observation.forge = Observed::Known(Forge::Merged {
            pr: pr.clone(),
            commit: "b".repeat(40).parse().unwrap(),
        });
        let plan = task.plan_reconciliation(&observation);
        assert_eq!(plan.action(), Action::Advance(Phase::Closing));
        assert!(plan.requires_review_publication());
        let published = plan.into_updated_task(None);
        assert!(published.approves(&pr.head));
        assert_eq!(published.phase(), Phase::Closing);

        assert_eq!(
            task.reconcile_external_merge_without_pending_review(&observation),
            Action::Ask(Question::Accept { head: pr.head })
        );
        assert!(task.verdict().is_none());
    }

    #[test]
    fn pending_changes_cannot_replace_authority_for_a_merged_head() {
        let (mut task, mut observation, pr) = reviewing(Review::Changes);
        observation.forge = Observed::Known(Forge::Merged {
            pr: pr.clone(),
            commit: "b".repeat(40).parse().unwrap(),
        });
        assert_eq!(
            task.plan_reconciliation(&observation).action(),
            Action::Ask(Question::Accept {
                head: pr.head.clone(),
            })
        );
        task.verdict = Some(Verdict::Reviewed {
            head: pr.head.clone(),
            decision: Review::Approve,
            summary: "Published approval.".into(),
            no_code_defect: false,
        });
        let plan = task.plan_reconciliation(&observation);
        assert_eq!(plan.action(), Action::Advance(Phase::Closing));
        let updated = plan.into_updated_task(None);
        assert_eq!(updated.verdict(), task.verdict());
        assert!(updated.run().is_none());
    }

    #[test]
    fn a_merge_obstruction_commits_the_matching_worker_continuation() {
        let (task, mut observation, pr) = reviewing(Review::Approve);
        let mut task = task
            .plan_reconciliation(&observation)
            .into_updated_task(None);
        task.threads.worker = Some("worker".into());
        for (checks, expected, checks_may_rerun) in [
            (CheckState::Conflict, "merge conflict", false),
            (CheckState::BaseMoved, "fixture-pre-merge", false),
            (
                CheckState::FailedRequired(vec!["test".into()]),
                "test",
                true,
            ),
        ] {
            observation.forge = Observed::Known(Forge::Open {
                pr: pr.clone(),
                checks,
            });
            let plan = task.plan_reconciliation(&observation);
            assert_eq!(plan.action(), Action::Advance(Phase::Working));
            assert!(plan.returns_to_work_after_merge_check());
            let updated = plan.into_updated_task(Some("fixture-pre-merge"));
            let continuation = updated.work_continuation.unwrap();
            assert!(continuation.instruction.contains(expected));
            assert_eq!(continuation.require_new_head_from, Some(pr.head.clone()));
            assert_eq!(continuation.checks_may_rerun, checks_may_rerun);
            assert!(updated.verdict.is_none());
        }
    }
}
