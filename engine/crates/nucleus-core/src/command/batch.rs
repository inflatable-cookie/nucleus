use crate::decision::{Action, Observation, Observed, RunState};
use crate::model::{Head, OpenQuestion, Phase, Question, Report, Role, Task, Verdict};

impl Task {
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
}
