use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::CommandError;
use crate::decision::{Observation, Observed, Transition};
use crate::model::{Phase, Report, ReportReceipt, Role, Run, Task};

impl Task {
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
            (Report::BaseFailure(_), Role::Worker, None) if !self.allows_base_failure() => {
                return Err(CommandError::BaseFailureNotAllowed);
            }
            (Report::ReportReady(delivery), Role::Worker, None) if delivery.artifact.is_none() => {
                return Err(CommandError::ImplementationTaskReportRequiresPullRequest);
            }
            (Report::WaveComplete(_), Role::Worker, None) if wave => {}
            // A held task cannot open a question. Its worker acknowledges the hold
            // with a blocked report, which parks the run until release.
            (Report::Question { .. }, Role::Worker, None) if self.hold.is_some() => {
                return Err(CommandError::HeldQuestionRefused);
            }
            (Report::Question { .. }, _, None)
            | (Report::Work(_) | Report::BaseFailure(_), Role::Worker, None)
            | (Report::Blocked(_) | Report::Error(_), Role::Worker, Some(_)) => {}
            (Report::Blocked(_), Role::Worker, None) if self.hold.is_some() => {}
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
                let acknowledged = matches!(report, Report::Blocked(_)) && role == Role::Worker;
                let released =
                    role == Role::Worker && self.hold.as_ref().is_some_and(|hold| hold.released);
                let finishes_task = self.hold.is_none()
                    && matches!(
                        &report, Report::ReportReady(delivery) if delivery.artifact.is_none()
                    );
                let receipt = ReportReceipt {
                    instance: instance.into(),
                    credential: run.launch.credential.clone(),
                    report: report.clone(),
                };
                if acknowledged {
                    self.threads
                        .acknowledgements
                        .get_or_insert_with(Default::default)
                        .push(receipt.clone());
                }
                if let Some(state) = &mut self.report_state {
                    state.receipts.push(receipt);
                }
                run.report = Some(report);
                if released {
                    self.settle_released_hold(acknowledged);
                }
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
        let stored = self.report_state.as_ref().and_then(|state| {
            state
                .receipts
                .iter()
                .find(|receipt| receipt.instance == instance)
        });
        let acknowledgement = self
            .threads
            .acknowledgements
            .as_deref()
            .and_then(|log| log.find(instance));
        let Some(receipt) = stored.or(acknowledgement) else {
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
}
