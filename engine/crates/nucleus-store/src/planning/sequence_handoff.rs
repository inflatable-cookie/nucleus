use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::{
    Decision, DecisionAnswer, DecisionAnswerInput, DecisionAnswerOrigin, DecisionInput,
    DecisionOption, DecisionRecord, LaneSequence, LaneWakeup, SequenceStep, WriteAt,
    decisions::{new_decision, trimmed_note},
    insert, required, save,
    sequence::{check_revision, grant_segment, read_sequence},
    sequence_execution::{reconcile_barrier, record_checkin_wakeup, settle_wakeups},
};
use crate::{Store, StoreError};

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
    /// Publish a handoff for the current checkpoint or material drift.
    ///
    /// # Errors
    /// Returns an error if the revision, cause, draft or linked decision changed.
    pub fn prepare_checkpoint_handoff(
        &mut self,
        project: &str,
        lane: &str,
        input: CheckpointHandoffInput,
        stamp: WriteAt<'_>,
    ) -> Result<CheckpointHandoff, StoreError> {
        if input.summary.trim().is_empty() || input.summary.encode_utf16().count() > 48_000 {
            return Err(StoreError::PlanningInput);
        }
        let tx = self.write_transaction()?;
        let sequence = read_sequence(&tx, project, lane)?;
        check_revision(sequence.revision, input.revision)?;
        let now = time(stamp)?;
        reconcile_barrier(&tx, project, lane, now)?;
        let mut handoff = read_sequence(&tx, project, lane)?
            .handoff
            .filter(|handoff| handoff.wakeup_id == input.wakeup_id)
            .ok_or(StoreError::SequenceFence(
                "The current check-in or its wakeup changed. Read the sequence.",
            ))?;
        let decision_id = handoff
            .decision_id
            .as_deref()
            .ok_or(StoreError::PlanningMissing)?;
        let mut decision: Decision = required(&tx, DecisionRecord, project, decision_id)?;
        let checkin = decision
            .checkin
            .as_mut()
            .ok_or(StoreError::PlanningConflict)?;
        let recommendation = input.recommendation.or(checkin.recommendation);
        if handoff.summary.as_deref() != Some(input.summary.as_str())
            || checkin.recommendation != recommendation
        {
            if decision.answer.is_some()
                || decision.withdrawn
                || checkin.recommendation.is_some()
                || handoff.summary != input.previous_summary
            {
                return Err(StoreError::PlanningConflict);
            }
            tx.execute(
                "UPDATE checkpoint_checkins SET handoff_summary=?1,updated_at=?2,handoff_actor=?3
                 WHERE id=?4",
                params![input.summary, now, stamp.actor, handoff.id],
            )?;
            checkin.summary = Some(input.summary.clone());
            checkin.recommendation = recommendation;
            decision.author = stamp.actor.into();
            save(
                &tx,
                DecisionRecord,
                project,
                decision_id,
                "handoff",
                &decision,
                stamp,
            )?;
            handoff.summary = Some(input.summary);
            handoff.recommendation = recommendation;
            handoff.author = Some(stamp.actor.into());
        }
        tx.commit()?;
        Ok(handoff)
    }

    /// Resolve the Inbox decision owned by this check-in.
    ///
    /// # Errors
    /// Returns an error if the check-in or its decision is missing.
    pub fn checkin_decision_id(&self, project: &str, id: &str) -> Result<String, StoreError> {
        self.connection.query_row(
            "SELECT decision_id FROM checkpoint_checkins WHERE project_id=?1 AND id=?2 AND decision_id IS NOT NULL",
            params![project, id],
            |row| row.get(0),
        ).optional()?.ok_or(StoreError::PlanningMissing)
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
    let (step, cause, question) = match kind {
        CheckinKind::Checkpoint => {
            let cause = reach_cause(&wake.step_id);
            // Cut 2 drafts used one cause per revision. Preserve the draft while
            // giving consecutive checkpoints distinct causes in that revision.
            tx.execute(
                "UPDATE checkpoint_checkins SET cause_key=?1 WHERE project_id=?2 AND lane_key=?3
                 AND revision=?4 AND step_id=?5 AND cause_key='reached'",
                params![cause, wake.project, wake.lane, revision, wake.step_id],
            )?;
            (Some(wake.step_id.as_str()), cause, "Checkpoint")
        }
        CheckinKind::MaterialDrift => (None, drift_cause(&wake.id), "Material drift"),
    };
    let candidate = if revision == wake.revision {
        wake.id.clone()
    } else {
        format!("checkin-{}", uuid::Uuid::new_v4())
    };
    tx.execute(
        "INSERT INTO checkpoint_checkins (id,project_id,lane_key,revision,step_id,cause_key,created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?7)
         ON CONFLICT (project_id,lane_key,revision,cause_key) DO NOTHING",
        params![candidate,wake.project,wake.lane,revision,step,cause,now],
    )?;
    let (id, summary, author): (String, Option<String>, Option<String>) = match tx.query_row(
        "SELECT id,handoff_summary,handoff_actor FROM checkpoint_checkins
         WHERE project_id=?1 AND lane_key=?2 AND revision=?3 AND cause_key=?4 AND decision_id IS NULL",
        params![wake.project,wake.lane,revision,cause],
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    ).optional()? {
        Some(row) => row,
        None => return Ok(false),
    };
    let stamp = WriteAt {
        actor: author.as_deref().unwrap_or("Nucleus"),
        at_ms: u64::try_from(now).map_err(|_| StoreError::PlanningInput)?,
    };
    let mut decision = new_decision(
        &wake.project,
        format!("decision-{id}"),
        DecisionInput {
            question: format!("{question} · {} · {}", wake.lane, wake.title),
            options: CheckinChoice::ALL
                .into_iter()
                .map(|choice| DecisionOption {
                    id: choice.id().into(),
                    label: choice.label().into(),
                })
                .collect(),
        },
        stamp,
        None,
    )?;
    decision.checkin = Some(CheckinDecision {
        id: id.clone(),
        lane: wake.lane.clone(),
        revision,
        kind,
        summary,
        recommendation: None,
    });
    insert(
        tx,
        DecisionRecord,
        &wake.project,
        &decision.id,
        "add",
        &decision,
        stamp,
    )?;
    tx.execute(
        "UPDATE checkpoint_checkins SET decision_id=?1,options_json=?2 WHERE id=?3",
        params![
            decision.id,
            serde_json::to_string(&decision.input.options)?,
            id
        ],
    )?;
    Ok(true)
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
            now,
        ),
        CheckinChoice::Continue => {
            let next = read_sequence(tx, project, lane)?;
            if let Some(start) = next.steps.iter().position(|step| step.status != "done") {
                let id = format!("la-{}", uuid::Uuid::new_v4());
                grant_segment(
                    tx, project, lane, &next, start, &id, source, reason, stamp, now,
                )?;
                reconcile_barrier(tx, project, lane, now)
            } else {
                record_checkin_wakeup(tx, sequence, project, lane, &handoff.step_id, None, now)
            }
        }
    }
}
