use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::{WriteAt, sequence::read_sequence};
use crate::{Store, StoreError};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckpointHandoffInput {
    pub revision: i64,
    pub wakeup_id: String,
    pub previous_summary: Option<String>,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointHandoff {
    pub wakeup_id: String,
    pub step_id: String,
    pub revision: i64,
    pub summary: Option<String>,
    pub author: Option<String>,
}

impl Store {
    /// Save a checkpoint handoff draft for the current reached checkpoint.
    ///
    /// # Errors
    /// Returns an error if the checkpoint, wakeup or draft changed.
    pub fn prepare_checkpoint_handoff(
        &mut self,
        project: &str,
        lane: &str,
        input: CheckpointHandoffInput,
        stamp: WriteAt<'_>,
    ) -> Result<CheckpointHandoff, StoreError> {
        if input.summary.trim().is_empty() || input.summary.len() > super::MAX_TEXT_BYTES {
            return Err(StoreError::PlanningInput);
        }
        let tx = self.write_transaction()?;
        let sequence = read_sequence(&tx, project, lane)?;
        super::sequence::check_revision(sequence.revision, input.revision)?;
        let mut handoff = sequence
            .handoff
            .filter(|handoff| handoff.wakeup_id == input.wakeup_id)
            .ok_or(StoreError::SequenceFence(
                "The checkpoint or reach wakeup changed. Read the sequence.",
            ))?;
        if handoff.summary.as_deref() != Some(input.summary.as_str()) {
            if handoff.summary != input.previous_summary {
                return Err(StoreError::PlanningConflict);
            }
            let now = i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
            if tx.execute(
                "UPDATE checkpoint_checkins SET handoff_summary=?1,updated_at=?2,handoff_actor=?3
                 WHERE id=?4 AND responded_at IS NULL AND decision_id IS NULL",
                params![input.summary, now, stamp.actor, handoff.wakeup_id],
            )? != 1
            {
                return Err(StoreError::PlanningConflict);
            }
            handoff.summary = Some(input.summary);
            handoff.author = Some(stamp.actor.into());
        }
        tx.commit()?;
        Ok(handoff)
    }
}

pub(super) fn checkpoint_handoff(
    db: &Connection,
    project: &str,
    lane: &str,
    revision: i64,
    step: &str,
) -> Result<Option<CheckpointHandoff>, StoreError> {
    Ok(db
        .query_row(
            "SELECT id,handoff_summary,handoff_actor FROM checkpoint_checkins WHERE project_id=?1 AND lane_key=?2
         AND revision=?3 AND step_id=?4 AND cause_key='reached'",
            params![project, lane, revision, step],
            |row| {
                Ok(CheckpointHandoff {
                    wakeup_id: row.get(0)?,
                    step_id: step.into(),
                    revision,
                    summary: row.get(1)?, author: row.get(2)?,
                })
            },
        )
        .optional()?)
}
