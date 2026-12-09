use sha2::{Digest, Sha256};

use super::CommandError;
use crate::decision::{Action, Launch, Observation, RunState, decide};
use crate::model::{
    CallbackCredential, CredentialDigest, LaunchInputs, Phase, PreparedLaunch, Role, Run, Task,
};
use crate::profiles::ProfileLaunch;

impl Task {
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

    /// A native reservation is durable even if its first send was never attempted.
    #[must_use]
    pub const fn dispatch_started(&self) -> bool {
        self.threads.launch_sequence != 0 || self.run.is_some()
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
