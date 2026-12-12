use super::CommandError;
use crate::model::{Authority, Hold, HoldBy, Phase, Task};

impl Task {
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
            ..Hold::default()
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
            ..Hold::default()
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

    pub(super) fn check_merge_hold_owner(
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
}
