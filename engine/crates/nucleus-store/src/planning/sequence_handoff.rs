use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::{
    Decision, DecisionAnswer, DecisionAnswerInput, DecisionAnswerOrigin, DecisionRecord,
    LaneSequence, LaneWakeup, SequenceStep, WriteAt,
    decisions::trimmed_note,
    required, save,
    sequence::{check_revision, grant_segment, read_sequence},
    sequence_execution::{reconcile_barrier, record_checkin_wakeup, settle_wakeups},
};
use crate::{Store, StoreError};

/// Shown to any caller that still publishes a handoff. The planner talks to the
/// operator in its own thread, then authorizes or revises the sequence.
const HANDOFF_RETIRED: &str = "Checkpoint handoffs are retired. Discuss the checkpoint or drift with the operator in the planner thread, then call lane.sequence.authorize with the relayed go-ahead, or revise the plan with lane.sequence.set first.";

/// Shown when a check-in has no Inbox decision, which is every check-in raised now.
const NO_INBOX_DECISION: &str = "This check-in has no Inbox decision. Discuss it in the planner thread, then call lane.sequence.authorize with the relayed go-ahead.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckinChoice {
    Continue,
    Redirect,
    Pause,
}

impl CheckinChoice {
    const ALL: [Self; 3] = [Self::Continue, Self::Redirect, Self::Pause];

    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::Redirect => "redirect",
            Self::Pause => "pause",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Continue => "Continue",
            Self::Redirect => "Redirect",
            Self::Pause => "Pause",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckinKind {
    Checkpoint,
    MaterialDrift,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckinDecision {
    pub id: String,
    pub lane: String,
    pub revision: i64,
    pub kind: CheckinKind,
    pub summary: Option<String>,
    pub recommendation: Option<CheckinChoice>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckpointHandoffInput {
    pub revision: i64,
    pub wakeup_id: String,
    pub previous_summary: Option<String>,
    pub summary: String,
    pub recommendation: Option<CheckinChoice>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointHandoff {
    pub id: String,
    pub wakeup_id: String,
    pub step_id: String,
    pub revision: i64,
    pub decision_id: Option<String>,
    pub summary: Option<String>,
    pub recommendation: Option<CheckinChoice>,
    pub author: Option<String>,
}

impl Store {
    /// Retired. Checkpoints and material drift are discussed in the planner
    /// thread, so this always refuses and leaves the check-in untouched.
    ///
    /// # Errors
    /// Always returns [`StoreError::SequenceFence`] with the retirement guidance.
    pub fn prepare_checkpoint_handoff(
        &mut self,
        _project: &str,
        _lane: &str,
        _input: CheckpointHandoffInput,
        _stamp: WriteAt<'_>,
    ) -> Result<CheckpointHandoff, StoreError> {
        Err(StoreError::SequenceFence(HANDOFF_RETIRED))
    }

    /// Resolve the Inbox decision owned by this check-in.
    ///
    /// Only legacy check-ins raised before the planner-thread route carry a decision.
    ///
    /// # Errors
    /// Returns an error if the check-in is missing or has no Inbox decision.
    pub fn checkin_decision_id(&self, project: &str, id: &str) -> Result<String, StoreError> {
        let decision: Option<Option<String>> = self
            .connection
            .query_row(
                "SELECT decision_id FROM checkpoint_checkins WHERE project_id=?1 AND id=?2",
                params![project, id],
                |row| row.get(0),
            )
            .optional()?;
        decision
            .ok_or(StoreError::PlanningMissing)?
            .ok_or(StoreError::SequenceFence(NO_INBOX_DECISION))
    }
}

fn time(stamp: WriteAt<'_>) -> Result<i64, StoreError> {
    i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)
}

fn reach_cause(step: &str) -> String {
    format!("reached:{step}")
}

fn drift_cause(wakeup: &str) -> String {
    format!("material_drift:{wakeup}")
}

pub(super) fn current_handoff(
    db: &Connection,
    project: &str,
    lane: &str,
    revision: i64,
    step: &SequenceStep,
    drift: Option<&str>,
) -> Result<Option<CheckpointHandoff>, StoreError> {
    if step.status != "reached" && drift.is_none() {
        return Ok(None);
    }
    let cause = drift.map_or_else(|| reach_cause(&step.id), drift_cause);
    let handoff: Option<CheckpointHandoff> = db
        .query_row(
            "SELECT id,handoff_summary,handoff_actor,decision_id FROM checkpoint_checkins
             WHERE project_id=?1 AND lane_key=?2 AND revision=?3 AND cause_key=?4 AND responded_at IS NULL",
            params![project, lane, revision, cause],
            |row| {
                let id: String = row.get(0)?;
                Ok(CheckpointHandoff {
                    wakeup_id: drift.unwrap_or(&id).into(),
                    id,
                    step_id: step.id.clone(),
                    revision,
                    summary: row.get(1)?,
                    author: row.get(2)?,
                    decision_id: row.get(3)?,
                    recommendation: None,
                })
            },
        )
        .optional()?;
    let Some(mut handoff) = handoff else {
        return Ok(None);
    };
    if let Some(id) = &handoff.decision_id {
        let decision: Decision = required(db, DecisionRecord, project, id)?;
        handoff.recommendation = decision.checkin.and_then(|checkin| checkin.recommendation);
    }
    Ok(Some(handoff))
}

pub(super) fn ensure_checkin(
    tx: &Transaction<'_>,
    wake: &LaneWakeup,
    revision: i64,
    kind: CheckinKind,
    now: i64,
) -> Result<bool, StoreError> {
    // The planner's thread owns the conversation, so a check-in is only a durable
    // barrier record here. It never creates an Inbox decision.
    let (step, cause) = match kind {
        CheckinKind::Checkpoint => {
            let cause = reach_cause(&wake.step_id);
            // Cut 2 drafts used one cause per revision. Preserve the draft while
            // giving consecutive checkpoints distinct causes in that revision.
            tx.execute(
                "UPDATE checkpoint_checkins SET cause_key=?1 WHERE project_id=?2 AND lane_key=?3
                 AND revision=?4 AND step_id=?5 AND cause_key='reached'",
                params![cause, wake.project, wake.lane, revision, wake.step_id],
            )?;
            (Some(wake.step_id.as_str()), cause)
        }
        CheckinKind::MaterialDrift => (None, drift_cause(&wake.id)),
    };
    let candidate = if revision == wake.revision {
        wake.id.clone()
    } else {
        format!("checkin-{}", uuid::Uuid::new_v4())
    };
    let inserted = tx.execute(
        "INSERT INTO checkpoint_checkins (id,project_id,lane_key,revision,step_id,cause_key,created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?7)
         ON CONFLICT (project_id,lane_key,revision,cause_key) DO NOTHING",
        params![candidate,wake.project,wake.lane,revision,step,cause,now],
    )?;
    Ok(inserted == 1)
}

pub(super) fn withdraw_checkins(
    tx: &Transaction<'_>,
    project: &str,
    lane: &str,
    revision: i64,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    let mut query = tx.prepare_cached(
        "SELECT decision_id FROM checkpoint_checkins WHERE project_id=?1 AND lane_key=?2
         AND revision=?3 AND responded_at IS NULL AND decision_id IS NOT NULL",
    )?;
    for id in query.query_map(params![project, lane, revision], |row| {
        row.get::<_, String>(0)
    })? {
        let id = id?;
        let mut decision: Decision = required(tx, DecisionRecord, project, &id)?;
        decision.withdrawn = true;
        save(
            tx,
            DecisionRecord,
            project,
            &id,
            "withdraw",
            &decision,
            stamp,
        )?;
    }
    Ok(())
}

pub(super) fn drift_checkin_paused(
    db: &Connection,
    project: &str,
    lane: &str,
    revision: i64,
    wakeup: &str,
) -> Result<bool, StoreError> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM checkpoint_checkins WHERE project_id=?1 AND lane_key=?2
         AND revision=?3 AND cause_key=?4 AND response='pause')",
        params![project, lane, revision, drift_cause(wakeup)],
        |row| row.get(0),
    )?)
}

pub(super) fn redirected(
    db: &Connection,
    project: &str,
    lane: &str,
    revision: i64,
) -> Result<bool, StoreError> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM checkpoint_checkins WHERE project_id=?1 AND lane_key=?2
         AND revision=?3 AND response='redirect')",
        params![project, lane, revision],
        |row| row.get(0),
    )?)
}

pub(super) fn checkin_answer(
    tx: &Transaction<'_>,
    mut decision: Decision,
    checkin: &CheckinDecision,
    mut input: DecisionAnswerInput,
    stamp: WriteAt<'_>,
    origin: DecisionAnswerOrigin,
) -> Result<(Decision, bool), StoreError> {
    let choice = CheckinChoice::ALL
        .into_iter()
        .find(|choice| choice.id() == input.option_id)
        .ok_or(StoreError::PlanningInput)?;
    input.note = trimmed_note(input.note.as_deref()).map(str::to_owned);
    if input.answer.is_some()
        || input.based_on_option_id.is_some()
        || input
            .note
            .as_ref()
            .is_some_and(|note| note.encode_utf16().count() > 48_000)
        || (choice == CheckinChoice::Redirect && input.note.is_none())
        || matches!(&origin, DecisionAnswerOrigin::Relayed(quote) if quote.trim().is_empty() || quote.encode_utf16().count() > 48_000)
    {
        return Err(StoreError::PlanningInput);
    }
    if let Some(recorded) = &decision.answer {
        return if recorded.input == input {
            Ok((decision, false))
        } else {
            Err(StoreError::PlanningConflict)
        };
    }
    decision.validate_answer(&input, &origin)?;
    let project = &decision.project_id;
    let lane = &checkin.lane;
    let current = read_sequence(tx, project, lane)?;
    check_revision(current.revision, checkin.revision)?;
    let handoff = current
        .handoff
        .as_ref()
        .filter(|handoff| {
            handoff.id == checkin.id && handoff.decision_id.as_deref() == Some(&decision.id)
        })
        .ok_or(StoreError::PlanningConflict)?;
    if handoff.summary.is_none() || handoff.recommendation.is_none() {
        return Err(StoreError::SequenceFence(
            "The planner is still preparing this handoff.",
        ));
    }
    let now = time(stamp)?;
    let instructed = matches!(origin, DecisionAnswerOrigin::Instructed);
    let relayed = match origin {
        DecisionAnswerOrigin::Relayed(quote) => Some(quote),
        _ => None,
    };
    let source = if relayed.is_some() {
        "operator via planner relay"
    } else if instructed {
        "operator via planner instruction"
    } else {
        "operator"
    };
    let reason = input
        .note
        .as_deref()
        .or(relayed.as_deref())
        .unwrap_or(choice.label());
    apply_answer(
        tx,
        project,
        lane,
        &current,
        handoff,
        checkin.kind,
        choice,
        &format!("la-{}", uuid::Uuid::new_v4()),
        source,
        reason,
        stamp,
        now,
    )?;
    decision.answer = Some(DecisionAnswer {
        input,
        author: stamp.actor.into(),
        answered_at_ms: stamp.at_ms,
        relayed,
        on_operator_instruction: instructed,
    });
    save(
        tx,
        DecisionRecord,
        project,
        &decision.id,
        "answer",
        &decision,
        stamp,
    )?;
    Ok((decision, false))
}

/// Pass an open planner-thread check-in on the operator's relayed go-ahead.
///
/// Any legacy Inbox decision for the check-in is withdrawn first, because
/// the authorization now answers it.
///
/// # Errors
/// Returns an error if the check-in, revision or fence changed.
#[expect(
    clippy::too_many_arguments,
    reason = "resolve one check-in with its lane fence and provenance"
)]
pub(super) fn resolve_checkin(
    tx: &Transaction<'_>,
    project: &str,
    lane: &str,
    sequence: &LaneSequence,
    handoff: &CheckpointHandoff,
    kind: CheckinKind,
    grant_id: &str,
    source: &str,
    reason: &str,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    let now = time(stamp)?;
    withdraw_checkins(tx, project, lane, sequence.revision, stamp)?;
    apply_answer(
        tx,
        project,
        lane,
        sequence,
        handoff,
        kind,
        CheckinChoice::Continue,
        grant_id,
        source,
        reason,
        stamp,
        now,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "apply one answer with its full fence and provenance"
)]
fn apply_answer(
    tx: &Transaction<'_>,
    project: &str,
    lane: &str,
    sequence: &LaneSequence,
    handoff: &CheckpointHandoff,
    kind: CheckinKind,
    choice: CheckinChoice,
    grant_id: &str,
    source: &str,
    reason: &str,
    stamp: WriteAt<'_>,
    now: i64,
) -> Result<(), StoreError> {
    if tx.execute(
        "UPDATE checkpoint_checkins SET response=?1,response_actor=?2,responded_at=?3,updated_at=?3
         WHERE id=?4 AND revision=?5 AND responded_at IS NULL",
        params![choice.id(), stamp.actor, now, handoff.id, sequence.revision],
    )? != 1
    {
        return Err(StoreError::PlanningConflict);
    }
    settle_wakeups(tx, project, lane, sequence.revision, None, now)?;
    tx.execute(
        "UPDATE lane_authorizations SET state='revoked',ended_at=?1,ended_by=?2,end_reason=?3
         WHERE project_id=?4 AND lane_key=?5 AND revision=?6 AND state='active'",
        params![now, stamp.actor, reason, project, lane, sequence.revision],
    )?;
    if kind == CheckinKind::Checkpoint {
        tx.execute(
            "UPDATE lane_steps SET status='done',updated_at=?1 WHERE id=?2 AND revision=?3 AND status='reached'",
            params![now, handoff.step_id, sequence.revision],
        )?;
    }
    match choice {
        CheckinChoice::Pause => Ok(()),
        CheckinChoice::Redirect => record_checkin_wakeup(
            tx,
            sequence,
            project,
            lane,
            &handoff.step_id,
            Some(reason),
            stamp,
        ),
        CheckinChoice::Continue => {
            let next = read_sequence(tx, project, lane)?;
            if let Some(start) = next.steps.iter().position(|step| step.status != "done") {
                grant_segment(
                    tx, project, lane, &next, start, grant_id, source, reason, stamp, now,
                )?;
                reconcile_barrier(tx, project, lane, stamp)
            } else {
                // No segment follows, so nothing else would record the operator's
                // go-ahead. Keep it on an ended grant so its words and relay survive.
                tx.execute(
                    "INSERT INTO lane_authorizations (id,project_id,lane_key,revision,start_step_id,end_step_id,actor,source,authorized_at,state,reason,ended_at,ended_by,end_reason)
                     VALUES (?1,?2,?3,?4,?5,NULL,?6,?7,?8,'superseded',?9,?8,'engine','Lane sequence drained')",
                    params![grant_id, project, lane, sequence.revision, handoff.step_id, stamp.actor, source, now, reason],
                )?;
                record_checkin_wakeup(tx, sequence, project, lane, &handoff.step_id, None, stamp)
            }
        }
    }
}
