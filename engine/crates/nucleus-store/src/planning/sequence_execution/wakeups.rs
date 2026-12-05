//! Durable sequence attention and T3 delivery intent.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Barrier, current_barrier, timestamp};
use crate::planning::sequence::read_sequence;
use crate::{Store, StoreError, TellSubmission, planning::WriteAt, tells::insert_tell_in_tx};

pub const LANE_WAKEUP_PREFIX: &str = "lane-wakeup-";

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Transition {
    Ready,
    Halted,
    Reached,
    Drained,
    Redirected,
}

impl Transition {
    const fn key(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Halted => "halted",
            Self::Reached => "reached",
            Self::Drained => "drained",
            Self::Redirected => "redirected",
        }
    }

    /// The planner's next step. Halts and checkpoints name the step and wakeup the
    /// relayed go-ahead must pass, so a retry or a later checkpoint cannot reuse it.
    fn action(self, step: &str, wakeup: &str) -> String {
        match self {
            Self::Ready => "Use lane.sequence.assess for every remaining lead at the published integration head, then item.promote --sequence with the saved assessment.".into(),
            Self::Halted => format!(
                "Resolve the reported cause using the existing task and planning commands. For material drift, discuss it with the operator in this planner thread. After their go-ahead, call lane.sequence.authorize with --relayed, --start-step-id {step} and --drift-wakeup-id {wakeup}, or revise the plan with lane.sequence.set first."
            ),
            Self::Reached => format!(
                "Discuss this checkpoint with the operator in this planner thread. After their go-ahead, call lane.sequence.authorize with --relayed and --start-step-id {step} to advance past it, or revise the plan with lane.sequence.set first. Promotion stops here until then."
            ),
            Self::Drained => "Assess whether the lane can close under its normal closeout rules.".into(),
            Self::Redirected => "Revise upcoming work with lane.sequence.set. Then call lane.sequence.authorize with --relayed once the operator gives go-ahead.".into(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneWakeup {
    pub id: String,
    pub project: String,
    pub lane: String,
    pub revision: i64,
    pub step_id: String,
    pub title: String,
    pub instructions: String,
    kind: String,
    transition: Transition,
    pub predecessor: Option<String>,
    pub successor: Option<String>,
    pub authorization_id: Option<String>,
    pub boundary: Option<String>,
    pub evidence: Vec<SequenceEvidence>,
    pub action: String,
    pub created_at: i64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SequenceEvidence {
    pub lead_id: String,
    pub task_id: Option<String>,
    pub state: String,
    pub reason: Option<String>,
    pub(super) task_version: Option<i64>,
}

impl Store {
    /// List unresolved sequence attention independently of T3 delivery.
    ///
    /// # Errors
    /// Returns an error if pending wakeups cannot be read.
    pub fn pending_lane_wakeups(&self, project: &str) -> Result<Vec<LaneWakeup>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT payload FROM lane_step_wakeups
             WHERE project_id=?1 AND settled_at IS NULL ORDER BY created_at,rowid",
        )?;
        let rows = query.query_map([project], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    /// Acknowledge handling of a wakeup without granting execution authority.
    ///
    /// # Errors
    /// Returns an error if the wakeup is unknown in the caller's project.
    pub fn acknowledge_lane_wakeup(
        &mut self,
        project: &str,
        id: &str,
        stamp: WriteAt<'_>,
    ) -> Result<(), StoreError> {
        let tx = self.write_transaction()?;
        let now = timestamp(stamp.at_ms)?;
        if tx.execute(
            "UPDATE lane_step_wakeups SET settled_at=coalesce(settled_at,?1),
             acknowledged_by=coalesce(acknowledged_by,?2) WHERE project_id=?3 AND id=?4",
            params![now, stamp.actor, project, id],
        )? != 1
        {
            return Err(StoreError::PlanningMissing);
        }
        tx.commit()?;
        Ok(())
    }

    /// Recheck current attention before sending a pending T3 notice.
    ///
    /// # Errors
    /// Returns an error if the delivery's attention record cannot be read.
    pub fn lane_wakeup_owed(&mut self, id: &str, at_ms: i64) -> Result<bool, StoreError> {
        let tx = self.write_transaction()?;
        let wake: Option<String> = tx
            .query_row(
                "SELECT payload FROM lane_step_wakeups WHERE id=?1 AND settled_at IS NULL",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(wake) = wake else { return Ok(false) };
        let wake: LaneWakeup = serde_json::from_str(&wake)?;
        let owed = if wake.transition == Transition::Ready {
            let sequence = read_sequence(&tx, &wake.project, &wake.lane)?;
            current_barrier(&wake.project, &wake.lane, &sequence).is_some_and(|barrier| {
                sequence.revision == wake.revision
                    && barrier.step.id == wake.step_id
                    && barrier
                        .stage_authorization()
                        .is_some_and(|auth| Some(&auth.id) == wake.authorization_id.as_ref())
                    && barrier.step.leads.iter().any(|lead| lead.task_id.is_none())
            })
        } else {
            true
        };
        if !owed {
            tx.execute("UPDATE lane_step_wakeups SET settled_at=?1, acknowledged_by='engine' WHERE id=?2 AND settled_at IS NULL", params![at_ms, id])?;
        }
        tx.commit()?;
        Ok(owed)
    }
}

pub(super) struct Wakeup<'a> {
    pub(super) transition: Transition,
    pub(super) cause: &'a str,
    pub(super) predecessor: Option<&'a str>,
    pub(super) successor: Option<&'a str>,
    pub(super) evidence: Vec<SequenceEvidence>,
    pub(super) now: i64,
}

pub(super) fn record_wakeup(
    tx: &Transaction<'_>,
    barrier: &Barrier<'_>,
    wake: Wakeup<'_>,
) -> Result<bool, StoreError> {
    let id = format!("{LANE_WAKEUP_PREFIX}{}", uuid::Uuid::new_v4());
    let auth = barrier.sequence.authorization.as_ref();
    let payload = LaneWakeup {
        id: id.clone(),
        project: barrier.project.into(),
        lane: barrier.lane.into(),
        revision: barrier.sequence.revision,
        step_id: barrier.step.id.clone(),
        title: barrier.step.title.clone(),
        instructions: barrier.step.instructions.clone(),
        kind: "lane_step_ready".into(),
        transition: wake.transition,
        predecessor: wake.predecessor.map(str::to_owned),
        successor: wake.successor.map(str::to_owned),
        authorization_id: auth.map(|a| a.id.clone()),
        boundary: if wake.transition == Transition::Reached {
            Some(barrier.step.id.clone())
        } else {
            auth.and_then(|a| a.end_step_id.clone())
        },
        evidence: wake.evidence,
        action: if wake.transition == Transition::Redirected {
            format!(
                "{}\n\nOperator direction: {}",
                wake.transition.action(&barrier.step.id, &id),
                wake.cause
            )
        } else {
            wake.transition.action(&barrier.step.id, &id)
        },
        created_at: wake.now,
    };
    let changed = tx.execute(
        "INSERT INTO lane_step_wakeups (id,project_id,lane_key,revision,step_id,transition,cause,payload,created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
         ON CONFLICT (project_id,lane_key,revision,step_id,transition,cause) DO NOTHING",
        params![id,barrier.project,barrier.lane,barrier.sequence.revision,barrier.step.id,
            wake.transition.key(),wake.cause,serde_json::to_string(&payload)?,wake.now],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    let evidence = json!(payload);
    let text = format!(
        "Lane sequence {} in project {}: {}.\n{}\n\nRead with `nucleus lane.sequence.get {} {}`.\nWakeup evidence: {}",
        barrier.lane,
        barrier.project,
        wake.transition.key(),
        payload.action,
        barrier.project,
        barrier.lane,
        evidence,
    );
    insert_tell_in_tx(
        tx,
        barrier.project,
        &TellSubmission {
            key: &id,
            sender: "",
            direct: None,
            from_project: barrier.project,
            text: &text,
            recorded_at: wake.now,
            no_live_planners: &[],
        },
        &id,
    )?;
    Ok(true)
}

pub(in crate::planning) fn settle_wakeups(
    db: &Connection,
    project: &str,
    lane: &str,
    revision: i64,
    transition: Option<&str>,
    now: i64,
) -> Result<(), StoreError> {
    db.execute(
        "UPDATE lane_step_wakeups SET settled_at=?1 WHERE project_id=?2 AND lane_key=?3 AND revision=?4
         AND settled_at IS NULL AND (?5 IS NULL OR transition=?5)",
        params![now,project,lane,revision,transition],
    )?;
    Ok(())
}
