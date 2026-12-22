use crate::decision::{
    Action, CloseWorkspace, Decision, Forge, MergeRecovery, Observation, Observed, RunState,
    Transition, decide, decision,
};
use crate::model::{
    BaseFailureWait, Entry, Head, OpenQuestion, Phase, Question, RefreshApproval, Report, Review,
    ReviewPatch, Role, Run, Task, Verdict, WorkContinuation,
};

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

    #[must_use]
    pub const fn records_base_failure(&self) -> bool {
        matches!(
            self.decision,
            Decision::Advance(Transition::RecordBaseFailure(_))
        )
    }

    /// The previous patch is eligible only while settling a new, authenticated
    /// head from the dedicated base refresh continuation.
    #[must_use]
    pub fn approval_refresh(&self) -> Option<(&Head, &Head, &Head)> {
        if !matches!(
            self.decision,
            Decision::Advance(Transition::Phase(Phase::Reviewing))
        ) || self.task.identity.entry != Entry::Brief
            || self.task.phase != Phase::Working
        {
            return None;
        }
        let run = self.task.run()?;
        let Report::Work(work) = run.report()? else {
            return None;
        };
        let Observed::Known(Forge::Open { pr, .. }) = &self.observation.forge else {
            return None;
        };
        let patch = &self
            .task
            .work_continuation
            .as_ref()?
            .refresh_approval
            .as_ref()?
            .patch;
        if run.launch().role != Role::Worker
            || run.revoked()
            || pr != &work.pull_request
            || self
                .task
                .pr
                .as_ref()
                .is_none_or(|prior| prior.url != pr.url || prior.head != patch.head)
            || patch.head == pr.head
        {
            return None;
        }
        Some((&patch.head, &patch.base, &pr.head))
    }

    /// Settle the worker report after the service proved the two patches equal.
    #[must_use]
    pub fn carry_approval(self, current_base: Head) -> Option<Task> {
        let (_, _, head) = self.approval_refresh()?;
        let approval = self
            .task
            .work_continuation
            .as_ref()?
            .refresh_approval
            .as_ref()?;
        let mut updated = self.task.clone();
        updated.advance(Transition::Phase(Phase::Merging), self.observation, None);
        let Verdict::Reviewed {
            decision: Review::Approve,
            summary,
            no_code_defect,
            ..
        } = &approval.verdict
        else {
            return None;
        };
        updated.verdict = Some(Verdict::Reviewed {
            head: head.clone(),
            decision: Review::Approve,
            summary: summary.clone(),
            no_code_defect: *no_code_defect,
        });
        updated.threads.review_patch = Some(Box::new(ReviewPatch {
            head: head.clone(),
            base: current_base,
            reviewed_head: approval.patch.reviewed_head.clone(),
        }));
        Some(updated)
    }

    /// Bind a newly settled approval to the base observed with its PR head.
    #[must_use]
    pub fn into_updated_task_with_review_base(self, base: &Head) -> Task {
        let published_review = self.requires_review_publication();
        let mut updated = self.into_updated_task(None);
        if published_review
            && updated.identity.entry == Entry::Brief
            && let Some(Verdict::Reviewed {
                head,
                decision: Review::Approve,
                ..
            }) = &updated.verdict
            && updated.phase == Phase::Merging
        {
            updated.threads.review_patch = Some(Box::new(ReviewPatch {
                head: head.clone(),
                base: base.clone(),
                reviewed_head: head.clone(),
            }));
        }
        updated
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
    /// The published review stays bound to the originally reviewed commit.
    #[must_use]
    pub fn approval_publication_head<'a>(&'a self, approved_head: &'a Head) -> &'a Head {
        self.threads
            .review_patch
            .as_ref()
            .filter(|patch| patch.head == *approved_head)
            .map_or(approved_head, |patch| &patch.reviewed_head)
    }

    /// A refused merge with a head mismatch cannot carry its approval forward.
    pub fn discard_refresh_approval(&mut self) {
        if let Some(work) = &mut self.work_continuation {
            work.refresh_approval = None;
        }
    }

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
                if let Some(work) = &mut self.work_continuation {
                    work.refresh_approval = None;
                }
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
            | Action::WaitForGitHubRunners { .. }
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

    pub(super) fn advance(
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
            self.recover_merge(recovery, pre_merge_check);
            return;
        }
        if let Transition::RecordBaseFailure(failure) = transition {
            self.record_base_failure(failure);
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
            self.threads.review_patch = None;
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

    fn recover_merge(&mut self, recovery: MergeRecovery, pre_merge_check: Option<&str>) {
        let keep_candidate = recovery.can_carry_approval();
        let mut work = recovery.work_continuation(&self.identity.base, pre_merge_check);
        if keep_candidate {
            work.refresh_approval = self.approved_patch_for_refresh().map(Box::new);
        }
        self.request_work(work);
    }

    fn approved_patch_for_refresh(&self) -> Option<RefreshApproval> {
        let patch = self.threads.review_patch.as_deref()?;
        let verdict = self.verdict.as_ref()?;
        (self.approves(&patch.head) && self.pr.as_ref().is_some_and(|pr| pr.head == patch.head))
            .then(|| RefreshApproval {
                patch: patch.clone(),
                verdict: verdict.clone(),
            })
    }

    fn record_base_failure(&mut self, failure: crate::model::BaseFailureReport) {
        let require_new_head_from = self
            .work_continuation
            .as_ref()
            .and_then(|work| work.require_new_head_from.clone())
            .or_else(|| self.pr.as_ref().map(|pr| pr.head.clone()));
        let instruction = self
            .work_continuation
            .as_ref()
            .map(|work| work.instruction.clone())
            .unwrap_or_default();
        self.work_continuation = Some(WorkContinuation {
            refresh_approval: None,
            held_context: None,
            instruction,
            require_new_head_from,
            checks_may_rerun: false,
            base_failure_allowed: true,
            base_failure: Some(BaseFailureWait {
                base_head: failure.base_head,
                summary: failure.summary,
                fix_url: failure.fix_url,
            }),
        });
        self.attempts = 0;
        self.phase = Phase::Working;
    }

    pub(super) fn settle_run(&mut self, observation: &Observation) -> Option<Run> {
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

    /// Resume a task parked on a deterministic base failure once the published
    /// base branch has moved past the recorded broken commit.
    #[must_use]
    pub fn resume_after_base_fix(
        &mut self,
        repaired_base: &Head,
        pre_merge_check: Option<&str>,
    ) -> bool {
        if self.phase != Phase::Working
            || self.run.is_some()
            || self.hold.is_some()
            || self.question.is_some()
        {
            return false;
        }
        let Some(wait) = self.waiting_on_base_fix().cloned() else {
            return false;
        };
        if repaired_base == &wait.base_head {
            return false;
        }
        let base = &self.identity.base;
        let fix_clause = wait
            .fix_url
            .as_deref()
            .map_or(String::new(), |url| format!(" (fix PR {url})"));
        let checks_clause = match pre_merge_check {
            Some(command) => {
                format!("run the project's pre-merge check (`{command}`) and report its result")
            }
            None => "run the relevant checks".into(),
        };
        let instruction = format!(
            "The published base origin/{base} moved from {} to {repaired_base}{fix_clause} after the recorded deterministic base failure ({}). Fetch origin/{base}, update the task branch with it (rebase, or merge origin/{base} when the brief says not to rebase), {checks_clause}, and push the same PR branch (with --force-with-lease after a rebase). Report the published head for fresh review. If {repaired_base} still reproduces a deterministic base-branch failure that your diff did not cause, report `base_failure` again with `base_head` set to {repaired_base}.",
            wait.base_head, wait.summary
        );
        let require_new_head_from = self.pr.as_ref().map(|pr| pr.head.clone()).or_else(|| {
            self.work_continuation
                .as_ref()
                .and_then(|work| work.require_new_head_from.clone())
        });
        // A held release that queued its context keeps that context for this turn.
        let held_context = self
            .work_continuation
            .as_ref()
            .and_then(|work| work.held_context.clone());
        let instruction = match &held_context {
            Some(held) => format!("{instruction}\n\n{held}"),
            None => instruction,
        };
        self.work_continuation = Some(WorkContinuation {
            refresh_approval: None,
            held_context,
            instruction,
            require_new_head_from,
            checks_may_rerun: false,
            base_failure_allowed: true,
            base_failure: None,
        });
        self.attempts = 0;
        true
    }

    /// Apply the same capacity decision to legacy tasks and new admissions.
    pub fn reconcile_capacity(&mut self) -> Action {
        let action = crate::decision::capacity_blocked(self);
        if let Action::Advance(phase) = action {
            self.phase = phase;
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CheckState, Entry, Identity, LaunchInputs, PullRequest, Review, Role, Workspace};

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
