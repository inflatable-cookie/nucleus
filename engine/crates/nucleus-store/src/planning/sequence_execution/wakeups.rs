//! Durable sequence attention and T3 delivery intent.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::{
    Barrier, SequenceTaskWait, current_barrier, has_block, peer_evidence, reconcile,
    stage_evidence, timestamp,
};
use crate::planning::{Lane, LaneDisposition, LaneRecord, read, sequence::read_sequence};
use crate::{
    Store, StoreError, TaskRow, TellSubmission, planning::WriteAt, tells::insert_tell_in_tx,
};

pub const LANE_WAKEUP_PREFIX: &str = "lane-wakeup-";
pub(in crate::planning) const SETTLE_MS: i64 = 60_000;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Transition {
    Ready,
    Halted,
    Reached,
    Drained,
    AuthorizationNeeded,
    Redirected,
}

impl Transition {
    const fn key(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Halted => "halted",
            Self::Reached => "reached",
            Self::Drained => "drained",
            Self::AuthorizationNeeded => "authorization_needed",
            Self::Redirected => "redirected",
        }
    }

    const fn notice_action(self) -> &'static str {
        match self {
            Self::Ready => "Assess and promote the remaining leads.",
            Self::Halted => "Resolve the stage blocker.",
            Self::Reached => "Discuss the checkpoint with the operator.",
            Self::Drained => "Assess lane closeout.",
            Self::AuthorizationNeeded => {
                "Discuss a go-ahead for the next segment with the operator."
            }
            Self::Redirected => "Revise the upcoming sequence.",
        }
    }

    /// The planner's next step, with the fence a relayed go-ahead must pass.
    fn action(self, step: &str) -> String {
        match self {
            Self::Ready => "Use lane.sequence.promote-stage with assessments at the published integration head, or assess the remaining leads with lane.sequence.assess before using item.promote.".into(),
            Self::Halted => format!(
                "Resolve the reported cause using the existing task and planning commands. For material drift, discuss it with the operator in this planner thread. After their go-ahead, call lane.sequence.authorize with --relayed, --start-step-id {step} and --drift-wakeup-id from the sequence's materialDriftWakeupId, or revise the plan with lane.sequence.set first."
            ),
            Self::Reached => format!(
                "Discuss this checkpoint with the operator in this planner thread. After their go-ahead, call lane.sequence.authorize with --relayed and --start-step-id {step} to advance past it, or revise the plan with lane.sequence.set first. Promotion stops here until then."
            ),
            Self::Drained => "Assess whether the lane can close under its normal closeout rules.".into(),
            Self::AuthorizationNeeded => format!("Discuss the next segment with the operator. After their go-ahead, call lane.sequence.authorize with --relayed and --start-step-id {step}."),
            Self::Redirected => "Revise upcoming work with lane.sequence.set. Then call lane.sequence.authorize with --relayed once the operator gives go-ahead.".into(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    pub created_at: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SequenceEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_target: Option<crate::planning::PeerTargetKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_reference: Option<String>,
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
        if super::super::runway_loop::acknowledge(&tx, project, id, stamp.actor, now)? {
            tx.commit()?;
            return Ok(());
        }
        if tx.execute(
            "UPDATE lane_step_wakeups SET settled_at=coalesce(settled_at,?1),
             acknowledged_by=coalesce(acknowledged_by,?2) WHERE project_id=?3 AND id=?4",
            params![now, stamp.actor, project, id],
        )? != 1
        {
            return Err(StoreError::PlanningMissing);
        }
        retire_pending_lane_tell(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    /// Read the current notice at its delivery deadline. Retire obsolete
    /// attention and, once the recipient is known, the planner's own wakeups.
    ///
    /// # Errors
    /// Returns an error if the delivery or its lane evidence cannot be read or saved.
    pub fn prepare_lane_tell(
        &mut self,
        id: &str,
        recipient: Option<&str>,
        now: i64,
        wait: impl Fn(&TaskRow) -> SequenceTaskWait,
    ) -> Result<Option<String>, StoreError> {
        if !id.starts_with(LANE_WAKEUP_PREFIX) {
            return Ok(None);
        }
        let tx = self.write_transaction()?;
        let row: Option<(Option<String>, i64, String)> = tx
            .query_row(
                "SELECT w.payload,d.retry_at,d.sender FROM project_tell_deliveries d
                 LEFT JOIN lane_step_wakeups w ON d.id=w.id
                 WHERE d.id=?1 AND d.state=json_quote('Pending') AND d.retry_at IS NOT NULL",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((payload, due, actor)) = row else {
            return Ok(None);
        };
        let Some(payload) = payload else {
            // Project removal can delete attention while its notice is still queued.
            retire_pending_lane_tell(&tx, id)?;
            tx.commit()?;
            return Ok(None);
        };
        let wake: LaneWakeup = serde_json::from_str(&payload)?;
        let deadline = wake.created_at.saturating_add(SETTLE_MS);
        let text = if now < deadline || now < due {
            // Older pending deliveries were recorded with an immediate due time.
            delay_lane_tell(&tx, id, deadline)?;
            None
        } else if let Some(text) = current_notice(&tx, &wake, now, &wait)?
            && recipient != Some(actor.as_str())
        {
            Some(text)
        } else {
            if retire_pending_lane_tell(&tx, id)? {
                tx.execute(
                    "UPDATE lane_step_wakeups SET settled_at=?1, acknowledged_by='engine'
                     WHERE id=?2 AND settled_at IS NULL",
                    params![now, id],
                )?;
            }
            None
        };
        tx.commit()?;
        Ok(text)
    }
}

fn current_notice(
    tx: &Transaction<'_>,
    wake: &LaneWakeup,
    now: i64,
    wait: &impl Fn(&TaskRow) -> SequenceTaskWait,
) -> Result<Option<String>, StoreError> {
    if !read::<Lane>(tx, LaneRecord, &wake.project, &wake.lane)?
        .is_some_and(|lane| lane.disposition == LaneDisposition::Open)
    {
        return Ok(None);
    }
    let mut sequence = read_sequence(tx, &wake.project, &wake.lane)?;
    if sequence.revision != wake.revision
        || (wake.transition != Transition::Drained
            && sequence.authorization.as_ref().map(|grant| &grant.id)
                != wake.authorization_id.as_ref())
    {
        return Ok(None);
    }
    // Observe stage recovery and new blockers even if the sequence watcher has yet to run.
    if matches!(wake.transition, Transition::Ready | Transition::Halted)
        && let Some(barrier) = current_barrier(&wake.project, &wake.lane, &sequence)
            .filter(|barrier| barrier.step.id == wake.step_id)
        && reconcile(tx, &barrier, now, wait)?
    {
        sequence = read_sequence(tx, &wake.project, &wake.lane)?;
    }
    let current: bool = tx.query_row(
        "SELECT settled_at IS NULL AND NOT EXISTS (
            SELECT 1 FROM lane_step_wakeups newer WHERE newer.project_id=w.project_id
            AND newer.lane_key=w.lane_key AND newer.rowid>w.rowid)
         FROM lane_step_wakeups w WHERE id=?1",
        [&wake.id],
        |row| row.get(0),
    )?;
    if !current {
        return Ok(None);
    }
    let barrier = current_barrier(&wake.project, &wake.lane, &sequence)
        .filter(|barrier| barrier.step.id == wake.step_id);
    let owed = match wake.transition {
        Transition::Ready => barrier.is_some_and(|barrier| {
            barrier.step.status != "halted"
                && barrier.stage_authorization().is_some()
                && barrier.step.leads.iter().any(|lead| lead.task_id.is_none())
        }),
        Transition::Halted => match barrier.filter(|barrier| barrier.step.status == "halted") {
            Some(barrier) if barrier.step.waits_on_peers() => {
                has_block(&peer_evidence(barrier.step))
            }
            Some(barrier) => has_block(&stage_evidence(tx, &barrier, Some(wake), wait)?),
            None => false,
        },
        Transition::Reached => barrier.is_some() && sequence.handoff.is_some(),
        Transition::Drained => sequence.status == "complete",
        Transition::AuthorizationNeeded => barrier.is_some_and(|barrier| {
            barrier.step.status == "pending" && barrier.authorization().is_none()
        }),
        Transition::Redirected => sequence.redirect_pending,
    };
    if !owed {
        return Ok(None);
    }
    let action = if wake.transition == Transition::Halted
        && sequence.material_drift_wakeup_id.is_some()
        && sequence.handoff.is_some()
    {
        "Discuss the material drift with the operator."
    } else if wake
        .evidence
        .iter()
        .any(|entry| entry.peer_target.is_some())
        && wake.transition == Transition::Halted
    {
        "Resolve the peer work blocker."
    } else {
        wake.transition.notice_action()
    };
    Ok(Some(wake.notice(action)))
}

impl LaneWakeup {
    fn notice(&self, action: &str) -> String {
        format!(
            "Lane {} ({}). {action} Read with `nucleus lane.sequence.get {} {}`.",
            self.lane,
            self.transition.key(),
            self.project,
            self.lane,
        )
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
                wake.transition.action(&barrier.step.id),
                wake.cause
            )
        } else {
            wake.transition.action(&barrier.step.id)
        },
        actor: barrier.actor.map(str::to_owned),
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
    tx.execute(
        "UPDATE lane_step_wakeups SET settled_at=?1 WHERE project_id=?2 AND lane_key=?3
         AND id<>?4 AND settled_at IS NULL",
        params![wake.now, barrier.project, barrier.lane, id],
    )?;
    super::super::runway_loop::settle_lane(tx, barrier.project, barrier.lane, wake.now)?;
    retire_lane_tells(tx, barrier.project, barrier.lane)?;
    insert_tell_in_tx(
        tx,
        barrier.project,
        &TellSubmission {
            key: &id,
            sender: barrier.actor.unwrap_or_default(),
            direct: None,
            from_project: barrier.project,
            text: &payload.notice(wake.transition.notice_action()),
            recorded_at: wake.now,
            no_live_planners: &[],
        },
        &id,
    )?;
    delay_lane_tell(tx, &id, wake.now.saturating_add(SETTLE_MS))?;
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
    retire_lane_tells(db, project, lane)
}

pub(in crate::planning) fn retire_pending_lane_tell(
    db: &Connection,
    id: &str,
) -> Result<bool, StoreError> {
    Ok(db.execute(
        "UPDATE project_tell_deliveries SET state=json_quote('Superseded'), retry_at=NULL
         WHERE id=?1 AND state=json_quote('Pending')",
        [id],
    )? != 0)
}

pub(in crate::planning) fn retire_lane_tells(
    db: &Connection,
    project: &str,
    lane: &str,
) -> Result<(), StoreError> {
    db.execute(
        "UPDATE project_tell_deliveries SET state=json_quote('Superseded'), retry_at=NULL
         WHERE state=json_quote('Pending') AND id IN (
             SELECT id FROM lane_wakeup_deliveries WHERE project_id=?1 AND lane_key=?2 AND settled_at IS NOT NULL)",
        params![project, lane],
    )?;
    Ok(())
}

pub(super) fn settle_after_partial_promotion(
    db: &Connection,
    project: &str,
    lane: &str,
    revision: i64,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    let deadline = timestamp(stamp.at_ms)?.saturating_add(SETTLE_MS);
    db.execute(
        "UPDATE project_tell_deliveries SET retry_at=max(retry_at,?1), sender=?5
         WHERE state=json_quote('Pending') AND id IN (
             SELECT id FROM lane_step_wakeups WHERE project_id=?2 AND lane_key=?3 AND revision=?4
             AND transition='ready' AND settled_at IS NULL)",
        params![deadline, project, lane, revision, stamp.actor],
    )?;
    Ok(())
}

pub(in crate::planning) fn delay_lane_tell(
    db: &Connection,
    id: &str,
    deadline: i64,
) -> Result<(), StoreError> {
    db.execute(
        "UPDATE project_tell_deliveries SET retry_at=max(retry_at,?1)
         WHERE id=?2 AND state=json_quote('Pending')",
        params![deadline, id],
    )?;
    Ok(())
}
