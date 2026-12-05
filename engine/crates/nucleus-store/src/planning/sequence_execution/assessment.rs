//! Assessment evidence and atomic item admission fences.

use std::collections::BTreeMap;

use nucleus_core::Head;
use rusqlite::{Connection, Transaction, params};
use serde::{Deserialize, Serialize};

use super::{
    Barrier, SequenceEvidence, SequenceTaskWait, current_barrier, halt, reconcile, task_evidence,
    timestamp,
};
use crate::planning::{
    Item, ItemRecord, ItemSource, ItemState, LaneSequence, SequenceAuthorization, SequenceStep,
    WriteAt, item_row, save,
    sequence::{check_revision, read_sequence},
    source_task, validate_item,
};
use crate::{Store, StoreError, read_task_row};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SequenceFence {
    pub revision: i64,
    pub step_id: String,
    pub authorization_id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SequencePromotion {
    pub lane: String,
    pub fence: SequenceFence,
    pub assessment_id: String,
}

#[derive(Debug, Clone, Copy)]
pub struct SequencePromotionProof<'a> {
    pub request: &'a SequencePromotion,
    pub published_heads: &'a BTreeMap<String, Head>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AssessmentOutcome {
    Ready,
    Repaired,
    MaterialDrift,
    Unpromotable,
}

impl AssessmentOutcome {
    pub(super) fn eligible(self) -> bool {
        matches!(self, Self::Ready | Self::Repaired)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SequenceAssessmentInput {
    pub fence: SequenceFence,
    pub item_version: i64,
    pub repository: Option<String>,
    pub head: Head,
    pub outcome: AssessmentOutcome,
    pub reason: String,
    pub repaired_brief: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SequenceAssessment {
    pub id: String,
    pub lead_id: String,
    pub fence: SequenceFence,
    pub repository: String,
    pub head: Head,
    pub outcome: AssessmentOutcome,
    pub item_version: i64,
    pub previous_item_version: Option<i64>,
    pub reason: String,
    pub actor: String,
    pub assessed_at: u64,
}

impl SequenceAssessment {
    pub(super) fn requires_drift_acknowledgement(&self, latest: &SequenceAuthorization) -> bool {
        // Recording a later grant required acknowledging any outstanding drift.
        self.outcome == AssessmentOutcome::MaterialDrift
            && latest.state == "revoked"
            && self.fence.authorization_id == latest.id
    }
}

fn fenced_stage<'a>(
    project: &'a str,
    lane: &'a str,
    sequence: &'a LaneSequence,
    fence: &SequenceFence,
) -> Result<Barrier<'a>, StoreError> {
    check_revision(sequence.revision, fence.revision)?;
    current_barrier(project, lane, sequence)
        .filter(|barrier| {
            barrier.step.id == fence.step_id
                && barrier
                    .stage_authorization()
                    .is_some_and(|auth| auth.id == fence.authorization_id)
        })
        .ok_or(StoreError::SequenceFence(
            "The stage is outside the active authorization. Read the lane sequence.",
        ))
}

pub(in crate::planning) fn assessments(
    db: &Connection,
    project: &str,
    lane: &str,
    revision: i64,
) -> Result<Vec<SequenceAssessment>, StoreError> {
    let mut query = db.prepare_cached(
        "SELECT assessment FROM lane_step_leads WHERE project_id=?1 AND lane_key=?2 AND revision=?3
         AND assessment IS NOT NULL ORDER BY step_id, position",
    )?;
    let rows = query.query_map(params![project, lane, revision], |row| {
        row.get::<_, String>(0)
    })?;
    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
}

pub(super) fn current_assessment<'a>(
    barrier: &Barrier<'a>,
    lead: &str,
    auth: &SequenceAuthorization,
) -> Option<&'a SequenceAssessment> {
    barrier.sequence.assessments.iter().find(|assessment| {
        assessment.lead_id == lead
            && assessment.fence.revision == barrier.sequence.revision
            && assessment.fence.step_id == barrier.step.id
            && assessment.fence.authorization_id == auth.id
    })
}

pub(super) fn current_memberships(
    db: &Connection,
    source: &ItemSource,
) -> Result<Vec<String>, StoreError> {
    let mut query = db.prepare_cached(
        "SELECT l.lane_key FROM lane_step_leads l JOIN lane_steps s ON s.id=l.step_id AND s.revision=l.revision
         WHERE l.project_id=?1 AND l.lead_id=?2 AND s.status<>'done'
         AND l.revision=(SELECT max(revision) FROM lane_sequence_revisions r
                         WHERE r.project_id=l.project_id AND r.lane_key=l.lane_key)",
    )?;
    Ok(query
        .query_map(params![source.project_id, source.item_id], |row| row.get(0))?
        .collect::<Result<_, _>>()?)
}

pub(in crate::planning) fn check_promotion<'a>(
    db: &Connection,
    source: &ItemSource,
    item: &Item,
    proof: Option<SequencePromotionProof<'a>>,
    repository: &str,
) -> Result<Option<&'a SequencePromotion>, StoreError> {
    let lanes = current_memberships(db, source)?;
    let Some(proof) = proof else {
        return if lanes.is_empty() {
            Ok(None)
        } else {
            Err(StoreError::SequenceFence(
                "This lead belongs to a lane sequence. Use its assessed promotion.",
            ))
        };
    };
    let request = proof.request;
    if lanes.as_slice() != [request.lane.as_str()] {
        return Err(StoreError::SequenceFence(
            "The lead must belong to exactly one unfinished lane sequence.",
        ));
    }
    let sequence = read_sequence(db, &source.project_id, &request.lane)?;
    let stage = fenced_stage(&source.project_id, &request.lane, &sequence, &request.fence)?;
    if stage.step.status == "halted" || !matches!(item.state, ItemState::Open) {
        return Err(StoreError::SequenceFence(
            "Resolve the stage halt or reopen the lead before promotion.",
        ));
    }
    for lead in &stage.step.leads {
        if let Some(id) = &lead.task_id {
            let row = read_task_row(db, id)?
                .ok_or(StoreError::SequenceFence("A linked stage task is missing."))?;
            let (_, failure, _) = task_evidence(db, &row, None, &|_| SequenceTaskWait::Unobserved)?;
            if failure.is_some() {
                return Err(StoreError::SequenceFence(
                    "A linked stage task needs recovery before promotion.",
                ));
            }
        }
    }
    let auth = stage
        .stage_authorization()
        .ok_or(StoreError::PlanningConflict)?;
    // Fence all unpromoted leads before the first admission. A later item edit
    // also invalidates the assessment until the planner records it again.
    for lead in stage
        .step
        .leads
        .iter()
        .filter(|lead| lead.task_id.is_none())
    {
        let assessment = current_assessment(&stage, &lead.lead_id, auth)
            .filter(|assessment| assessment.outcome.eligible())
            .ok_or(StoreError::SequenceFence(
                "Assess all remaining leads under this authorization before promotion.",
            ))?;
        let saved = item_row(db, &source.project_id, &lead.lead_id)?;
        if saved.version != assessment.item_version || !matches!(saved.item.state, ItemState::Open)
        {
            return Err(StoreError::SequenceFence(
                "A stage lead changed after assessment. Read and reassess it.",
            ));
        }
        if proof.published_heads.get(&assessment.repository) != Some(&assessment.head)
            || (lead.lead_id == source.item_id
                && (assessment.id != request.assessment_id || assessment.repository != repository))
        {
            return Err(StoreError::SequenceFence(
                "The assessment, repository or published integration head changed. Reassess before promotion.",
            ));
        }
    }
    if !stage
        .step
        .leads
        .iter()
        .any(|lead| lead.lead_id == source.item_id && lead.task_id.is_none())
    {
        return Err(StoreError::SequenceFence(
            "The lead is outside the active stage.",
        ));
    }
    Ok(Some(request))
}

pub(in crate::planning) fn link_promotion(
    db: &Connection,
    stage: &SequencePromotion,
    project: &str,
    lead: &str,
    task: &str,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    let now = timestamp(stamp.at_ms)?;
    let SequenceFence {
        step_id, revision, ..
    } = &stage.fence;
    if db.execute(
        "UPDATE lane_step_leads SET task_id=?1,updated_at=?2 WHERE step_id=?3 AND revision=?4 AND lead_id=?5 AND task_id IS NULL",
        params![task,now,step_id,revision,lead],
    )? != 1 {
        return Err(StoreError::PlanningConflict);
    }
    db.execute(
        "UPDATE lane_steps SET status='active',updated_at=?1 WHERE id=?2 AND revision=?3 AND status='pending'",
        params![now,step_id,revision],
    )?;
    db.execute(
        "UPDATE lane_step_wakeups SET settled_at=?1, acknowledged_by='engine'
         WHERE project_id=?2 AND lane_key=?3 AND revision=?4 AND step_id=?5
         AND transition='ready' AND settled_at IS NULL
         AND NOT EXISTS (SELECT 1 FROM lane_step_leads WHERE project_id=?2 AND lane_key=?3
                         AND revision=?4 AND step_id=?5 AND task_id IS NULL)",
        params![now, project, stage.lane, revision, step_id],
    )?;
    Ok(())
}

impl Store {
    /// Read the unpromoted leads' assessments for integration-head verification.
    ///
    /// # Errors
    /// Returns an error if the request is outside the current stage or lacks assessment.
    pub fn sequence_promotion_assessments(
        &self,
        source: &ItemSource,
        request: &SequencePromotion,
    ) -> Result<Vec<SequenceAssessment>, StoreError> {
        let sequence = read_sequence(&self.connection, &source.project_id, &request.lane)?;
        let stage = fenced_stage(&source.project_id, &request.lane, &sequence, &request.fence)?;
        if stage.step.status == "halted" {
            return Err(StoreError::SequenceFence(
                "Resolve the stage halt before promotion.",
            ));
        }
        let auth = stage
            .stage_authorization()
            .ok_or(StoreError::PlanningConflict)?;
        let assessments = stage
            .step
            .leads
            .iter()
            .filter(|lead| lead.task_id.is_none())
            .map(|lead| {
                current_assessment(&stage, &lead.lead_id, auth)
                    .filter(|assessment| assessment.outcome.eligible())
                    .cloned()
                    .ok_or(StoreError::SequenceFence(
                        "Assess all remaining leads under this authorization before promotion.",
                    ))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if !assessments.iter().any(|assessment| {
            assessment.lead_id == source.item_id && assessment.id == request.assessment_id
        }) {
            return Err(StoreError::SequenceFence(
                "The lead or assessment changed. Read the lane sequence.",
            ));
        }
        Ok(assessments)
    }

    /// Record assessment and any mundane brief repair under the current stage fence.
    ///
    /// # Errors
    /// Returns an error for stale or invalid evidence or a database failure.
    pub fn assess_sequence_lead(
        &mut self,
        source: &ItemSource,
        lane: &str,
        repository: &str,
        input: SequenceAssessmentInput,
        stamp: WriteAt<'_>,
    ) -> Result<SequenceAssessment, StoreError> {
        if input.reason.trim().is_empty()
            || input.reason.len() > 4000
            || (input.outcome == AssessmentOutcome::Repaired) != input.repaired_brief.is_some()
        {
            return Err(StoreError::PlanningInput);
        }
        let now = timestamp(stamp.at_ms)?;
        let tx = self.write_transaction()?;
        let sequence = read_sequence(&tx, &source.project_id, lane)?;
        let stage = fenced_stage(&source.project_id, lane, &sequence, &input.fence)?;
        if !stage
            .step
            .leads
            .iter()
            .any(|lead| lead.lead_id == source.item_id && lead.task_id.is_none())
        {
            return Err(StoreError::SequenceFence(
                "The lead is outside the active stage or already linked.",
            ));
        }
        let mut saved = item_row(&tx, &source.project_id, &source.item_id)?;
        if saved.version != input.item_version {
            return Err(StoreError::PlanningConflict);
        }
        if input.outcome.eligible()
            && (!matches!(saved.item.state, ItemState::Open) || source_task(&tx, source)?.is_some())
        {
            return Err(StoreError::SequenceFence(
                "Only an open, unlinked lead can be assessed as eligible.",
            ));
        }
        let mut previous_item_version = None;
        if let Some(brief) = input.repaired_brief {
            previous_item_version = Some(saved.version);
            saved.item.content.body = brief;
            validate_item(&saved.item.content)?;
            save(
                &tx,
                ItemRecord,
                &source.project_id,
                &source.item_id,
                "sequence_repair",
                &saved.item,
                stamp,
            )?;
            saved.version = tx.last_insert_rowid();
        }
        let assessment = SequenceAssessment {
            id: format!("lsa-{}", uuid::Uuid::new_v4()),
            lead_id: source.item_id.clone(),
            fence: input.fence,
            repository: repository.into(),
            head: input.head,
            outcome: input.outcome,
            item_version: saved.version,
            previous_item_version,
            reason: input.reason,
            actor: stamp.actor.into(),
            assessed_at: stamp.at_ms,
        };
        save_assessment(&tx, &assessment, now)?;
        if !assessment.outcome.eligible() {
            halt_for_assessment(&tx, &stage, &assessment, now)?;
        } else if stage.step.status == "halted" {
            let sequence = read_sequence(&tx, &source.project_id, lane)?;
            if let Some(stage) = current_barrier(&source.project_id, lane, &sequence) {
                reconcile(&tx, &stage, now, &|_| SequenceTaskWait::Unobserved)?;
            }
        }
        tx.commit()?;
        Ok(assessment)
    }

    /// Record a deterministic admission failure if it still applies to the same assessment.
    ///
    /// # Errors
    /// Returns an error for a stale fence or a database failure.
    pub fn halt_sequence_promotion(
        &mut self,
        source: &ItemSource,
        request: &SequencePromotion,
        reason: &str,
        at_ms: u64,
    ) -> Result<(), StoreError> {
        let tx = self.write_transaction()?;
        let sequence = read_sequence(&tx, &source.project_id, &request.lane)?;
        let stage = fenced_stage(&source.project_id, &request.lane, &sequence, &request.fence)?;
        let auth = stage
            .stage_authorization()
            .ok_or(StoreError::PlanningConflict)?;
        let saved = item_row(&tx, &source.project_id, &source.item_id)?;
        let mut assessment = current_assessment(&stage, &source.item_id, auth)
            .filter(|a| a.id == request.assessment_id && a.item_version == saved.version)
            .filter(|_| matches!(saved.item.state, ItemState::Open))
            .ok_or(StoreError::PlanningConflict)?
            .clone();
        assessment.outcome = AssessmentOutcome::Unpromotable;
        assessment.reason = reason.chars().take(1000).collect();
        let now = timestamp(at_ms)?;
        save_assessment(&tx, &assessment, now)?;
        halt_for_assessment(&tx, &stage, &assessment, now)?;
        tx.commit()?;
        Ok(())
    }
}

fn save_assessment(
    db: &Connection,
    assessment: &SequenceAssessment,
    now: i64,
) -> Result<(), StoreError> {
    db.execute("UPDATE lane_step_leads SET assessment=?1,updated_at=?2 WHERE step_id=?3 AND revision=?4 AND lead_id=?5 AND task_id IS NULL",
        params![serde_json::to_string(assessment)?,now,assessment.fence.step_id,assessment.fence.revision,assessment.lead_id])?;
    Ok(())
}

fn halt_for_assessment(
    tx: &Transaction<'_>,
    stage: &Barrier<'_>,
    assessment: &SequenceAssessment,
    now: i64,
) -> Result<(), StoreError> {
    let material = assessment.outcome == AssessmentOutcome::MaterialDrift;
    let evidence = SequenceEvidence {
        lead_id: assessment.lead_id.clone(),
        task_id: None,
        task_version: None,
        state: if material {
            "material_drift"
        } else {
            "unpromotable"
        }
        .into(),
        reason: Some(assessment.reason.clone()),
    };
    halt(tx, stage, vec![evidence], now)?;
    if material {
        tx.execute("UPDATE lane_authorizations SET state='revoked',ended_at=?1,ended_by=?2,end_reason=?3 WHERE id=?4",
            params![now, assessment.actor, format!("Material drift: {}", assessment.reason), assessment.fence.authorization_id])?;
        super::reconcile_barrier(tx, stage.project, stage.lane, now)?;
    }
    Ok(())
}

pub(in crate::planning) fn material_drift_wakeup(
    db: &Connection,
    project: &str,
    lane: &str,
    step: &SequenceStep,
    assessments: &[SequenceAssessment],
    authorization: Option<&SequenceAuthorization>,
) -> Result<Option<String>, StoreError> {
    let Some(latest) = authorization.filter(|latest| {
        step.status == "halted"
            && assessments.iter().any(|assessment| {
                assessment.fence.step_id == step.id
                    && assessment.requires_drift_acknowledgement(latest)
            })
    }) else {
        return Ok(None);
    };
    // Subsequent halts may include other blockers. Keep the original receipt for this drift.
    let wakeup = db.query_row(
        "SELECT id FROM lane_step_wakeups WHERE project_id=?1 AND lane_key=?2 AND step_id=?3
         AND transition='halted' AND json_extract(payload,'$.authorizationId')=?4
         AND EXISTS (SELECT 1 FROM json_each(payload,'$.evidence') WHERE json_extract(value,'$.state')='material_drift')
         ORDER BY rowid LIMIT 1",
        params![project,lane,step.id,latest.id],
        |row| row.get(0),
    )?;
    Ok(Some(wakeup))
}
