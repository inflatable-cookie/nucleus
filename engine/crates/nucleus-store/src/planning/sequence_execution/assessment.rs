//! Assessment evidence and atomic item admission fences.

use std::collections::BTreeMap;

use nucleus_core::Head;
use rusqlite::{Connection, Transaction, params};
use serde::{Deserialize, Serialize};

use super::{
    Barrier, SequenceEvidence, SequenceTaskWait, current_barrier, halt, task_evidence, timestamp,
};
use crate::planning::{
    Item, ItemRecord, ItemSource, ItemState, LaneSequence, SequenceAuthorization, SequenceStep,
    WriteAt, item_row, save,
    sequence::{check_revision, read_sequence},
    source_task, validate_item,
};
use crate::{Store, StoreError, read_task_row};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SequenceFence {
    pub revision: i64,
    pub step_id: String,
    pub authorization_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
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
    /// Whether the planner assessed the lead as eligible for admission.
    #[must_use]
    pub fn eligible(self) -> bool {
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

/// Planner evidence for a stage at one repository's published integration head.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StagePromotionInput {
    pub fence: SequenceFence,
    pub repository: Option<String>,
    pub head: Head,
    pub assessments: Vec<StageAssessmentInput>,
}

/// Assessment for a stage member. Only linked leads may omit the item version.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StageAssessmentInput {
    pub lead_id: String,
    pub item_version: Option<i64>,
    pub outcome: AssessmentOutcome,
    pub reason: String,
    pub repaired_brief: Option<String>,
}

/// Durable evidence for each stage member, in stage order.
#[derive(Debug)]
pub enum AssessedStageLead {
    Linked { lead_id: String, task_id: String },
    Assessed(SequenceAssessment),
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

fn command_arg(value: &str) -> String {
    if crate::planning::valid_key(value) {
        value.into()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn assess_next(project: &str, lane: &str, lead: &str, reason: &str) -> StoreError {
    let (project, lane, lead) = (command_arg(project), command_arg(lane), command_arg(lead));
    StoreError::SequenceNext(format!(
        "{reason} Run nucleus lane.sequence.assess {project} {lane} {lead} with the current fence, item version and published head."
    ))
}

fn authorize_next(stage: &Barrier<'_>) -> StoreError {
    let (project, lane, step) = (
        command_arg(stage.project),
        command_arg(stage.lane),
        command_arg(&stage.step.id),
    );
    let revision = stage.sequence.revision;
    let drift = stage
        .sequence
        .material_drift_wakeup_id
        .as_deref()
        .map(|id| format!(" --drift-wakeup-id {}", command_arg(id)))
        .unwrap_or_default();
    StoreError::SequenceNext(format!(
        "Step {step} has no active stage authorization. After operator go-ahead, run nucleus lane.sequence.authorize {project} {lane} {revision} --relayed 'EXACT OPERATOR WORDS' --start-step-id {step}{drift}."
    ))
}

fn eligible_assessment<'a>(
    db: &Connection,
    stage: &Barrier<'a>,
    lead: &str,
    auth: &SequenceAuthorization,
) -> Result<&'a SequenceAssessment, StoreError> {
    let next = |reason| assess_next(stage.project, stage.lane, lead, reason);
    let assessment = current_assessment(stage, lead, auth)
        .filter(|assessment| assessment.outcome.eligible())
        .ok_or_else(|| next("Every unlinked lead needs a current ready or repaired assessment."))?;
    let saved = item_row(db, stage.project, lead)?;
    if saved.version != assessment.item_version || !matches!(saved.item.state, ItemState::Open) {
        return Err(next("A stage lead changed after assessment."));
    }
    Ok(assessment)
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
        let assessment = eligible_assessment(db, &stage, &lead.lead_id, auth)?;
        if proof.published_heads.get(&assessment.repository) != Some(&assessment.head)
            || (lead.lead_id == source.item_id
                && (assessment.id != request.assessment_id || assessment.repository != repository))
        {
            return Err(assess_next(
                &source.project_id,
                &request.lane,
                &lead.lead_id,
                "The assessment, repository or published integration head changed.",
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
    let unlinked: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM lane_step_leads WHERE step_id=?1 AND revision=?2 AND task_id IS NULL)",
        params![step_id, revision],
        |row| row.get(0),
    )?;
    if unlinked {
        super::wakeups::settle_after_partial_promotion(db, project, &stage.lane, *revision, stamp)
    } else {
        super::settle_wakeups(db, project, &stage.lane, *revision, Some("ready"), now)
    }
}

impl Store {
    /// Resolve an item's promotion fence and destination from its current lane.
    ///
    /// # Errors
    /// Returns an error for conflicting membership, authorization or assessment evidence.
    pub fn resolve_sequence_promotion(
        &self,
        source: &ItemSource,
        explicit: Option<&SequencePromotion>,
    ) -> Result<Option<(SequencePromotion, String)>, StoreError> {
        let db = &self.connection;
        let project = &source.project_id;
        let lead = &source.item_id;
        if let Some(task_id) = source_task(db, source)? {
            let Some(request) = explicit else {
                return Ok(None);
            };
            let sequence = read_sequence(db, project, &request.lane)?;
            check_revision(sequence.revision, request.fence.revision)?;
            let receipt = sequence.assessments.iter().find(|assessment| {
                assessment.lead_id == *lead
                    && assessment.fence == request.fence
                    && assessment.id == request.assessment_id
                    && sequence.steps.iter().any(|step| {
                        step.id == request.fence.step_id
                            && step.leads.iter().any(|link| {
                                link.lead_id == *lead && link.task_id.as_ref() == Some(&task_id)
                            })
                    })
            });
            return receipt
                .map(|receipt| Some((request.clone(), receipt.repository.clone())))
                .ok_or(StoreError::SequenceFence("The supplied sequence fence or assessment differs from the recorded promotion."));
        }
        let lanes = current_memberships(db, source)?;
        let [lane] = lanes.as_slice() else {
            return if lanes.is_empty() && explicit.is_none() {
                Ok(None)
            } else {
                Err(StoreError::SequenceFence(
                    "The lead must belong to exactly one unfinished lane sequence.",
                ))
            };
        };
        let sequence = read_sequence(db, project, lane)?;
        let stage =
            current_barrier(project, lane, &sequence).ok_or(StoreError::PlanningConflict)?;
        let auth = stage
            .stage_authorization()
            .ok_or_else(|| authorize_next(&stage))?;
        if !stage
            .step
            .leads
            .iter()
            .any(|link| link.lead_id == *lead && link.task_id.is_none())
        {
            return Err(assess_next(
                project,
                lane,
                lead,
                "This lead is outside the active stage. Wait for its stage to become active.",
            ));
        }
        let assessment = eligible_assessment(db, &stage, lead, auth)?;
        let inferred = SequencePromotion {
            lane: lane.clone(),
            fence: assessment.fence.clone(),
            assessment_id: assessment.id.clone(),
        };
        if explicit.is_some_and(|request| *request != inferred) {
            return Err(assess_next(
                project,
                lane,
                lead,
                "The supplied sequence fence or assessment differs from current state.",
            ));
        }
        Ok(Some((inferred, assessment.repository.clone())))
    }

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
        let auth = stage
            .stage_authorization()
            .ok_or(StoreError::PlanningConflict)?;
        let assessments = stage
            .step
            .leads
            .iter()
            .filter(|lead| lead.task_id.is_none())
            .map(|lead| eligible_assessment(&self.connection, &stage, &lead.lead_id, auth).cloned())
            .collect::<Result<Vec<_>, _>>()?;
        if stage.step.status == "halted" {
            return Err(StoreError::SequenceFence(
                "Resolve the stage halt before promotion.",
            ));
        }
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
        let assessment = record_assessment(&tx, source, repository, input, stamp, None)?;
        apply_assessment_halt(&tx, &stage, [&assessment], stamp)?;
        tx.commit()?;
        Ok(assessment)
    }

    /// Record the complete assessment set before allowing any lead to be promoted.
    ///
    /// # Errors
    /// Returns an error if stage membership, the fence or any assessment is invalid.
    pub fn assess_sequence_stage(
        &mut self,
        project: &str,
        lane: &str,
        repository: &str,
        input: StagePromotionInput,
        stamp: WriteAt<'_>,
    ) -> Result<Vec<AssessedStageLead>, StoreError> {
        let count = input.assessments.len();
        let mut inputs: BTreeMap<_, _> = input
            .assessments
            .into_iter()
            .map(|assessment| (assessment.lead_id.clone(), assessment))
            .collect();
        let tx = self.write_transaction()?;
        let sequence = read_sequence(&tx, project, lane)?;
        let (stage, active) = stage_for_assessment(&sequence, project, lane, &input.fence)?;
        if count != stage.step.leads.len() || inputs.len() != count {
            return Err(stage_coverage_error());
        }
        let mut leads = Vec::with_capacity(count);
        for lead in &stage.step.leads {
            let evidence = inputs
                .remove(&lead.lead_id)
                .ok_or_else(stage_coverage_error)?;
            if let Some(task_id) = &lead.task_id {
                leads.push(AssessedStageLead::Linked {
                    lead_id: evidence.lead_id,
                    task_id: task_id.clone(),
                });
                continue;
            }
            let source = ItemSource {
                project_id: project.into(),
                item_id: evidence.lead_id,
            };
            let assessment = SequenceAssessmentInput {
                fence: input.fence.clone(),
                item_version: evidence.item_version.ok_or(StoreError::PlanningInput)?,
                head: input.head.clone(),
                repository: None,
                outcome: evidence.outcome,
                reason: evidence.reason,
                repaired_brief: evidence.repaired_brief,
            };
            let prior = sequence
                .assessments
                .iter()
                .find(|saved| saved.lead_id == source.item_id);
            let assessment = if active {
                record_assessment(&tx, &source, repository, assessment, stamp, prior)?
            } else {
                let saved = item_row(&tx, project, &source.item_id)?;
                assessment_replay(prior, &saved, repository, &assessment)
                    .ok_or_else(|| authorize_next(&stage))?
                    .clone()
            };
            leads.push(AssessedStageLead::Assessed(assessment));
        }
        if active && stage.step.leads.iter().any(|lead| lead.task_id.is_none()) {
            apply_assessment_halt(
                &tx,
                &stage,
                leads.iter().filter_map(|lead| match lead {
                    AssessedStageLead::Linked { .. } => None,
                    AssessedStageLead::Assessed(assessment) => Some(assessment),
                }),
                stamp,
            )?;
        }
        tx.commit()?;
        Ok(leads)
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
        stamp: WriteAt<'_>,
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
        let now = timestamp(stamp.at_ms)?;
        save_assessment(&tx, &assessment, now)?;
        apply_assessment_halt(&tx, &stage, [&assessment], stamp)?;
        tx.commit()?;
        Ok(())
    }
}

fn stage_coverage_error() -> StoreError {
    StoreError::SequenceFence("Supply one assessment for each lead in the fenced stage.")
}

fn stage_for_assessment<'a>(
    sequence: &'a LaneSequence,
    project: &'a str,
    lane: &'a str,
    fence: &SequenceFence,
) -> Result<(Barrier<'a>, bool), StoreError> {
    if let Ok(stage) = fenced_stage(project, lane, sequence, fence) {
        return Ok((stage, true));
    }
    check_revision(sequence.revision, fence.revision)?;
    let step = sequence
        .steps
        .iter()
        .find(|step| step.id == fence.step_id && step.step_type == "stage")
        .ok_or(StoreError::SequenceFence(
            "The supplied step is not a stage in this revision.",
        ))?;
    // An inactive fence can only replay a fully linked stage or its open drift halt.
    let fully_linked = step.leads.iter().all(|lead| lead.task_id.is_some())
        && sequence
            .assessments
            .iter()
            .any(|assessment| assessment.fence == *fence);
    let drift_replay = sequence.barrier.as_deref() == Some(step.id.as_str())
        && sequence.material_drift_wakeup_id.is_some()
        && sequence
            .authorization
            .as_ref()
            .is_some_and(|grant| grant.id == fence.authorization_id);
    if fully_linked || drift_replay {
        Ok((
            Barrier {
                project,
                lane,
                sequence,
                step,
                actor: None,
            },
            false,
        ))
    } else {
        Err(current_barrier(project, lane, sequence)
            .filter(|barrier| barrier.stage_authorization().is_none())
            .map_or(
                StoreError::SequenceFence("The supplied fence is outside the active stage."),
                |barrier| authorize_next(&barrier),
            ))
    }
}

fn assessment_replay<'a>(
    prior: Option<&'a SequenceAssessment>,
    saved: &crate::planning::ItemWithTimes,
    repository: &str,
    input: &SequenceAssessmentInput,
) -> Option<&'a SequenceAssessment> {
    prior.filter(|prior| {
        prior.fence == input.fence
            && prior.head == input.head
            && prior.repository == repository
            && prior.outcome == input.outcome
            && prior.reason == input.reason
            && prior.item_version == saved.version
            && prior.previous_item_version.unwrap_or(prior.item_version) == input.item_version
            && input
                .repaired_brief
                .as_ref()
                .is_none_or(|brief| brief == &saved.item.content.body)
    })
}

fn record_assessment(
    tx: &Transaction<'_>,
    source: &ItemSource,
    repository: &str,
    input: SequenceAssessmentInput,
    stamp: WriteAt<'_>,
    prior: Option<&SequenceAssessment>,
) -> Result<SequenceAssessment, StoreError> {
    if input.reason.trim().is_empty()
        || input.reason.len() > 4000
        || (input.outcome == AssessmentOutcome::Repaired) != input.repaired_brief.is_some()
    {
        return Err(StoreError::PlanningInput);
    }
    let mut saved = item_row(tx, &source.project_id, &source.item_id)?;
    if let Some(prior) = assessment_replay(prior, &saved, repository, &input) {
        return Ok(prior.clone());
    }
    if saved.version != input.item_version {
        return Err(StoreError::PlanningConflict);
    }
    if input.outcome.eligible()
        && (!matches!(saved.item.state, ItemState::Open) || source_task(tx, source)?.is_some())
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
            tx,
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
    save_assessment(tx, &assessment, timestamp(stamp.at_ms)?)?;
    Ok(assessment)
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

fn apply_assessment_halt<'a>(
    tx: &Transaction<'_>,
    stage: &Barrier<'_>,
    assessments: impl IntoIterator<Item = &'a SequenceAssessment>,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    let now = timestamp(stamp.at_ms)?;
    let mut drift = None;
    let evidence: Vec<_> = assessments
        .into_iter()
        .filter(|assessment| !assessment.outcome.eligible())
        .map(|assessment| {
            let cause = if assessment.outcome == AssessmentOutcome::MaterialDrift {
                drift.get_or_insert(assessment);
                "material_drift"
            } else {
                "unpromotable"
            };
            SequenceEvidence {
                lead_id: Some(assessment.lead_id.clone()),
                task_id: None,
                peer_target: None,
                task_reference: None,
                task_version: None,
                state: cause.into(),
                reason: Some(assessment.reason.clone()),
            }
        })
        .collect();
    if evidence.is_empty() {
        if stage.step.status == "halted" {
            super::reconcile_barrier(tx, stage.project, stage.lane, stamp)?;
        }
        return Ok(());
    }
    halt(
        tx,
        &Barrier {
            actor: Some(stamp.actor),
            ..*stage
        },
        evidence,
        now,
    )?;
    if let Some(assessment) = drift {
        tx.execute("UPDATE lane_authorizations SET state='revoked',ended_at=?1,ended_by=?2,end_reason=?3 WHERE id=?4",
            params![now, assessment.actor, format!("Material drift: {}", assessment.reason), assessment.fence.authorization_id])?;
        super::reconcile_barrier(tx, stage.project, stage.lane, stamp)?;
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
