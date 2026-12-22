mod batch;
mod launch;
mod merge_hold;
mod reconcile;
mod report;

use std::{fmt, num::NonZeroU64};

use crate::decision::{Forge, Observation, Observed};
use crate::model::{
    Acceptance, Authority, Brief, Head, Hold, HoldBy, Phase, Question, Repair, Report,
    ReportAcceptance, ReportArtifact, Role, Task, Verdict, WorkContinuation,
};
use crate::profiles::BriefPolicy;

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
    ReleaseNote(String),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Work(String),
    /// Answer an open work question by holding the task. One command, so dispatch never
    /// sees the answer without the hold.
    Hold(String),
    Retry,
    Extend,
    Accept {
        head: Head,
        reason: String,
    },
}

impl Question {
    /// The CLI answer accepted for this question, following the task reference.
    #[must_use]
    pub const fn answer_form(&self) -> Option<&'static str> {
        match self {
            Self::Repair(Repair::MergeUnanswered | Repair::MergeReceiptContradicted)
            | Self::Retry { .. } => Some("retry"),
            Self::DirtyReview { .. } => None,
            Self::Work { .. } => Some("work TEXT or hold REASON"),
            Self::Repair(_) => Some("work TEXT"),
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
    HeldQuestionRefused,
    ImplementationTaskReportRequiresPullRequest,
    ReportAlreadyReceived,
    RevisionHeadUnchanged,
    BaseFailureNotAllowed,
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
    ReleaseNoteNeedsHold,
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
            Self::ReleaseNoteNeedsHold => "a release note needs a task hold to release",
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
            Self::HeldQuestionRefused => {
                "the task is held, so a question is not recorded; report blocked to acknowledge the hold"
            }
            Self::ImplementationTaskReportRequiresPullRequest => {
                "this task is implementation work (no queue.reportOnly); open a PR, or ask the planner to finish it with done"
            }
            Self::ReportAlreadyReceived => "the run already sent a different report",
            Self::RevisionHeadUnchanged => "a revision work report requires a new head after a change request or check failure. Push the revision and report its full SHA. If no code needed to change, report the same head with \"code_changed\": false inside \"work\"",
            Self::BaseFailureNotAllowed => "base_failure is only valid during a CI repair continuation",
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

impl Task {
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
            Command::Hold(reason) => self.hold_task(reason, authority),
            Command::Release => self.release(None, authority, task_planner, observation)?,
            Command::ReleaseNote(note) => {
                self.release(Some(&note), authority, task_planner, observation)?;
            }
        }
        Ok(())
    }

    /// A hold on a working worker closes its open work question. The hold reason is
    /// the record, so the worker gets no turn until release. A reviewer's question
    /// stays open, because the hold does not answer it.
    fn hold_task(&mut self, reason: String, authority: &Authority) {
        if self.phase == Phase::Working
            && self
                .question
                .as_ref()
                .is_some_and(|open| matches!(open.question, Question::Work { .. }))
        {
            self.question = None;
        }
        self.hold = Some(Hold {
            reason,
            by: Some(match authority {
                Authority::Operator { .. } => HoldBy::Operator,
                Authority::Planner { .. } => HoldBy::Planner,
            }),
            actor: None,
            since_ms: None,
            ..Hold::default()
        });
    }

    /// Release a task hold. A held worker resumes once, in a turn that carries the
    /// hold reason and any release note. Without a task hold, a merge hold releases.
    fn release(
        &mut self,
        note: Option<&str>,
        authority: &Authority,
        task_planner: bool,
        observation: &Observation,
    ) -> Result<(), CommandError> {
        let Some(hold) = self.hold.clone() else {
            if note.is_some() {
                return Err(CommandError::ReleaseNoteNeedsHold);
            }
            self.check_merge_hold_owner(authority, task_planner)?;
            self.merge_hold = None;
            return Ok(());
        };
        if self.phase == Phase::Working && self.threads.get(Role::Worker).is_some() {
            // A reserved worker turn that was never sent carries the text frozen before
            // this release. Retire it when the host proves it unsent, so the next
            // reservation is prepared from the queued continuation with both texts.
            // Otherwise revoke it: a revoked unsent run is never sent, and the host's
            // observation clears it once the instance is quiescent.
            if self.unsent_worker_reservation()
                && !self.discard_paused_reservation(observation)
                && let Some(run) = &mut self.run
            {
                run.revoked = true;
            }
            if self.run_awaits_acknowledgement() {
                // The worker is still running and has not acknowledged the hold. Its run
                // keeps its credential. The resume text is queued now, so the run's
                // acknowledgement resumes the worker, and a run that ends without one
                // relaunches with the text too.
                let text = held_resume_text(&hold.reason, note);
                if let Some(hold) = &mut self.hold {
                    hold.released = true;
                    hold.release_note = note.map(str::to_owned);
                }
                self.queue_held_text(&text);
                return Ok(());
            }
            if self.held_worker_resumes() {
                self.resume_held_worker(&held_resume_text(&hold.reason, note));
            }
        }
        self.hold = None;
        Ok(())
    }

    /// Whether the current run is a worker turn reserved but not yet sent.
    fn unsent_worker_reservation(&self) -> bool {
        self.run.as_ref().is_some_and(|run| {
            !run.revoked
                && run.report.is_none()
                && run.last_send_at_ms.is_none()
                && run.launch.role == Role::Worker
        })
    }

    /// Whether the worker's run is live and has not reported, so it has not yet
    /// acknowledged a hold.
    fn run_awaits_acknowledgement(&self) -> bool {
        self.run
            .as_ref()
            .is_some_and(|run| !run.revoked && run.report.is_none())
    }

    /// A settled worker resumes on release if it parked on a blocked acknowledgement
    /// or a question. A finished report settles without a turn, and so does a run
    /// that is already gone, which has nothing to resume.
    fn held_worker_resumes(&self) -> bool {
        match self.run.as_ref() {
            Some(run) if !run.revoked => matches!(
                run.report,
                Some(Report::Blocked(_) | Report::Question { .. })
            ),
            _ => true,
        }
    }

    /// Issue the one resume turn of a held worker: revoke the parked run and queue the
    /// text. The continuation's gates (a base-failure wait, a required new head, a
    /// check rerun) and any open question stay in force.
    fn resume_held_worker(&mut self, text: &str) {
        self.queue_held_text(text);
        self.revoke_run_for_resume();
    }

    /// Append the hold text to the outstanding instruction without changing its gates.
    /// The text is the one the next turn carries.
    fn queue_held_text(&mut self, text: &str) {
        if let Some(report) = &mut self.report_state {
            report.instruction = Some(appended(report.instruction.take(), text));
            return;
        }
        let previous = self.work_continuation.take();
        let held_context = appended(
            previous.as_ref().and_then(|work| work.held_context.clone()),
            text,
        );
        self.work_continuation = Some(WorkContinuation {
            refresh_approval: None,
            held_context: Some(held_context),
            instruction: appended(previous.as_ref().map(|work| work.instruction.clone()), text),
            require_new_head_from: previous
                .as_ref()
                .and_then(|work| work.require_new_head_from.clone()),
            checks_may_rerun: previous.as_ref().is_some_and(|work| work.checks_may_rerun),
            base_failure_allowed: previous
                .as_ref()
                .is_some_and(|work| work.base_failure_allowed),
            base_failure: previous.and_then(|work| work.base_failure),
        });
    }

    /// Revoke the worker's settled run so the queued text starts a new turn.
    fn revoke_run_for_resume(&mut self) {
        if let Some(run) = &mut self.run {
            run.revoked = true;
        }
        if let Some(report) = &mut self.report_state {
            report.delivery = None;
            report.failure = None;
            return;
        }
        if self.pr.as_ref().is_some_and(|pr| self.approves(&pr.head)) {
            self.verdict = None;
        }
    }

    /// Settle a held worker's run after it reported while the release was pending.
    /// A blocked acknowledgement starts the queued turn. Any other report finishes
    /// the turn, so the release settles without a new turn.
    pub(super) fn settle_released_hold(&mut self, acknowledged: bool) {
        if self.hold.take().is_none() {
            return;
        }
        if acknowledged {
            self.revoke_run_for_resume();
        }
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
                refresh_approval: None,
                held_context: None,
                instruction: instruction.to_owned(),
                require_new_head_from: None,
                checks_may_rerun: false,
                base_failure_allowed: false,
                base_failure: None,
            });
        }
        Ok(())
    }

    pub(super) fn request_work(&mut self, work: WorkContinuation) {
        if self.pr.as_ref().is_some_and(|pr| self.approves(&pr.head)) {
            self.verdict = None;
        }
        self.threads.review_patch = None;
        self.move_to(Phase::Working);
        self.work_continuation = Some(work);
    }

    pub(super) fn move_to(&mut self, phase: Phase) {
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
                .map(|policy| {
                    (
                        policy.report_only,
                        policy.report_lane.clone(),
                        policy.baselines().to_vec(),
                    )
                })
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
            (Question::Work { .. }, Answer::Hold(reason)) => {
                self.hold_task(reason, authority);
                return Ok(());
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

/// Append text to an outstanding instruction, keeping the instruction the worker
/// already has.
fn appended(previous: Option<String>, text: &str) -> String {
    match previous {
        Some(previous) if !previous.trim().is_empty() => {
            format!("{}\n\n{text}", previous.trim_end())
        }
        _ => text.to_owned(),
    }
}

/// The text of the turn that resumes a held worker. The hold reason is the record,
/// and the release note adds what the planner says on release.
fn held_resume_text(reason: &str, note: Option<&str>) -> String {
    let note = note
        .map(str::trim)
        .filter(|note| !note.is_empty())
        .map(|note| format!("\n\nRelease note: {note}"))
        .unwrap_or_default();
    format!(
        "The planner held this task, and the hold is now released.\n\nHold reason: {}{note}\n\nContinue from the brief and the planner guidance it records.",
        reason.trim()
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
