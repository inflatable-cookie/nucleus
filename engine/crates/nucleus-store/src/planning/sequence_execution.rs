//! Reconcile the current stage or checkpoint from committed evidence.

mod assessment;
pub(super) mod wakeups;

use nucleus_core::{Phase, Report};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use self::{
    assessment::current_memberships,
    wakeups::{Transition, Wakeup, record_wakeup},
};
pub use self::{
    assessment::{
        AssessedStageLead, AssessmentOutcome, SequenceAssessment, SequenceAssessmentInput,
        SequenceFence, SequencePromotion, SequencePromotionProof, StagePromotionInput,
    },
    wakeups::{LANE_WAKEUP_PREFIX, LaneWakeup, SequenceEvidence},
};
pub(super) use self::{
    assessment::{assessments, check_promotion, link_promotion, material_drift_wakeup},
    wakeups::settle_wakeups,
};

use super::{
    ItemSource, ItemState, LaneSequence, PeerTargetKey, PeerTargetProgress, SequenceAuthorization,
    SequenceStep, item_row, source_task,
};
use super::{
    sequence::read_sequence,
    sequence_handoff::{CheckinKind, ensure_checkin},
};
use crate::{Store, StoreError, TaskRow, read_task_row};

/// An observation of a linked task at its current version.
#[derive(Clone)]
pub enum SequenceTaskWait {
    Unobserved,
    Clear,
    Blocked { state: String, reason: String },
}

struct Barrier<'a> {
    project: &'a str,
    lane: &'a str,
    sequence: &'a LaneSequence,
    step: &'a SequenceStep,
    actor: Option<&'a str>,
}

impl Barrier<'_> {
    fn authorization(&self) -> Option<&SequenceAuthorization> {
        self.sequence
            .authorization
            .as_ref()
            .filter(|auth| auth.state == "active")
    }

    fn segment_authorization(&self) -> Option<&SequenceAuthorization> {
        self.authorization()
            .filter(|_| self.sequence.authorized_steps.contains(&self.step.id))
    }

    fn stage_authorization(&self) -> Option<&SequenceAuthorization> {
        self.segment_authorization()
            .filter(|_| self.step.step_type == "stage")
    }

    fn set_status(&self, db: &Connection, status: &str, now: i64) -> Result<bool, StoreError> {
        Ok(db.execute(
            "UPDATE lane_steps SET status=?1,updated_at=?2 WHERE id=?3 AND revision=?4 AND status<>?1",
            params![status, now, self.step.id, self.sequence.revision],
        )? != 0)
    }
}

fn current_barrier<'a>(
    project: &'a str,
    lane: &'a str,
    sequence: &'a LaneSequence,
) -> Option<Barrier<'a>> {
    let step = sequence.steps.iter().find(|step| step.status != "done")?;
    Some(Barrier {
        project,
        lane,
        sequence,
        step,
        actor: None,
    })
}

pub(super) fn timestamp(value: u64) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::PlanningInput)
}

impl Store {
    /// Reconcile current sequence barriers and record planner delivery intents.
    ///
    /// # Errors
    /// Returns an error if the sequence or task evidence cannot be read or saved.
    pub fn reconcile_sequences(
        &mut self,
        at_ms: u64,
        active_project: impl Fn(&str) -> bool,
        task_wait: impl Fn(&TaskRow) -> SequenceTaskWait,
    ) -> Result<bool, StoreError> {
        let lanes = {
            let mut query = self.connection.prepare_cached(
                "SELECT r.project_id,r.lane_key FROM lane_sequence_revisions r
                 WHERE r.revision=(SELECT max(revision) FROM lane_sequence_revisions latest
                                   WHERE latest.project_id=r.project_id AND latest.lane_key=r.lane_key)
                 AND (EXISTS (SELECT 1 FROM lane_authorizations a WHERE a.project_id=r.project_id
                      AND a.lane_key=r.lane_key AND a.state='active')
                      OR EXISTS (SELECT 1 FROM lane_steps s WHERE s.project_id=r.project_id
                          AND s.lane_key=r.lane_key AND s.revision=r.revision AND s.status IN ('active','halted','reached')))",
            )?;
            query
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut changed = false;
        for (project, lane) in lanes
            .into_iter()
            .filter(|(project, _)| active_project(project))
        {
            changed |= self.reconcile_lane_sequence(&project, &lane, at_ms, &task_wait)?;
        }
        Ok(changed)
    }

    /// Reconcile the current barrier of one lane using known task waits.
    ///
    /// # Errors
    /// Returns an error if current evidence cannot be read or persisted.
    pub fn reconcile_lane_sequence(
        &mut self,
        project: &str,
        lane: &str,
        at_ms: u64,
        task_wait: impl Fn(&TaskRow) -> SequenceTaskWait,
    ) -> Result<bool, StoreError> {
        let now = timestamp(at_ms)?;
        let tx = self.write_transaction()?;
        let sequence = read_sequence(&tx, project, lane)?;
        let changed = current_barrier(project, lane, &sequence)
            .map(|barrier| reconcile(&tx, &barrier, now, &task_wait))
            .transpose()?
            .unwrap_or_default();
        tx.commit()?;
        Ok(changed)
    }
}

pub(super) fn reconcile_barrier(
    tx: &Transaction<'_>,
    project: &str,
    lane: &str,
    stamp: super::WriteAt<'_>,
) -> Result<(), StoreError> {
    let sequence = read_sequence(tx, project, lane)?;
    if let Some(mut barrier) = current_barrier(project, lane, &sequence) {
        barrier.actor = Some(stamp.actor);
        reconcile(tx, &barrier, timestamp(stamp.at_ms)?, &|_| {
            SequenceTaskWait::Unobserved
        })?;
    }
    Ok(())
}

pub(super) fn reconcile_item_edit(
    tx: &Transaction<'_>,
    source: &ItemSource,
    stamp: super::WriteAt<'_>,
) -> Result<(), StoreError> {
    for lane in current_memberships(tx, source)? {
        let sequence = read_sequence(tx, &source.project_id, &lane)?;
        if let Some(mut barrier) = current_barrier(&source.project_id, &lane, &sequence)
            && barrier.step.status == "halted"
            && barrier
                .step
                .leads
                .iter()
                .any(|lead| lead.lead_id == source.item_id && lead.task_id.is_none())
        {
            barrier.actor = Some(stamp.actor);
            reconcile(tx, &barrier, timestamp(stamp.at_ms)?, &|_| {
                SequenceTaskWait::Unobserved
            })?;
        }
    }
    Ok(())
}

fn reconcile(
    tx: &Transaction<'_>,
    barrier: &Barrier<'_>,
    now: i64,
    wait: &impl Fn(&TaskRow) -> SequenceTaskWait,
) -> Result<bool, StoreError> {
    if barrier.step.waits_on_peers() {
        return reconcile_peers(
            tx,
            &Barrier {
                actor: None,
                ..*barrier
            },
            now,
        );
    }
    if barrier.step.step_type == "checkpoint" {
        let predecessor = predecessor(barrier);
        let evidence = barrier
            .sequence
            .steps
            .iter()
            .find(|step| Some(step.id.as_str()) == predecessor)
            .map(|step| stage_evidence(tx, &Barrier { step, ..*barrier }, None, wait))
            .transpose()?
            .unwrap_or_default();
        return open_barrier(tx, barrier, predecessor, evidence, now);
    }
    let checkin_created = if let Some(id) = &barrier.sequence.material_drift_wakeup_id {
        let wake = wakeup_payload(tx, id)?;
        ensure_checkin(
            tx,
            &wake,
            barrier.sequence.revision,
            CheckinKind::MaterialDrift,
            now,
        )?
    } else {
        false
    };
    if barrier.authorization().is_none() && barrier.step.status == "pending" {
        return Ok(false);
    }
    let previous = if barrier.step.status == "halted" {
        latest_halt(tx, barrier)?
    } else {
        None
    };
    let evidence = stage_evidence(tx, barrier, previous.as_ref(), wait)?;
    if has_block(&evidence) {
        return Ok(halt(tx, barrier, evidence, now)? || checkin_created);
    }
    if !evidence.is_empty() && evidence.iter().all(|lead| lead.state == "done") {
        // Completing a stage comes from linked task outcomes.
        return finish_step(
            tx,
            &Barrier {
                actor: None,
                ..*barrier
            },
            evidence,
            now,
        );
    }
    if barrier.step.status == "halted" && barrier.authorization().is_none() {
        return Ok(checkin_created);
    }
    let recovered = barrier.step.status == "halted";
    if recovered {
        let status = if barrier.step.leads.iter().any(|lead| lead.task_id.is_some()) {
            "active"
        } else {
            "pending"
        };
        barrier.set_status(tx, status, now)?;
        settle_wakeups(
            tx,
            barrier.project,
            barrier.lane,
            barrier.sequence.revision,
            Some("halted"),
            now,
        )?;
    }
    if recovered
        || (barrier.stage_authorization().is_some()
            && evidence.iter().any(|lead| lead.task_id.is_none()))
    {
        let last_halt = if previous.is_some() {
            previous
        } else {
            latest_halt(tx, barrier)?
        };
        let wrote = ready(
            tx,
            barrier,
            predecessor(barrier),
            evidence,
            last_halt.as_ref(),
            now,
        )?;
        return Ok(wrote || recovered);
    }
    Ok(false)
}

fn reconcile_peers(
    tx: &Transaction<'_>,
    barrier: &Barrier<'_>,
    now: i64,
) -> Result<bool, StoreError> {
    let authorized = barrier.segment_authorization().is_some();
    if !authorized && barrier.step.status != "halted" {
        return Ok(false);
    }
    let evidence = peer_evidence(barrier.step);
    if has_block(&evidence) {
        return halt(tx, barrier, evidence, now);
    }
    if authorized && evidence.iter().all(|target| target.state == "done") {
        return finish_step(tx, barrier, evidence, now);
    }
    if barrier.step.status == "halted" {
        barrier.set_status(tx, "pending", now)?;
        settle_wakeups(
            tx,
            barrier.project,
            barrier.lane,
            barrier.sequence.revision,
            Some("halted"),
            now,
        )?;
        return Ok(true);
    }
    Ok(false)
}

fn peer_evidence(step: &SequenceStep) -> Vec<SequenceEvidence> {
    step.targets
        .iter()
        .filter_map(|target| {
            let progress = target.progress.as_ref()?;
            Some(SequenceEvidence {
                lead_id: match &target.key {
                    PeerTargetKey::Lead { lead_id, .. } => Some(lead_id.clone()),
                    _ => None,
                },
                task_id: progress.task_id.clone(),
                state: progress.state.clone(),
                reason: progress.reason.clone(),
                task_version: None,
                peer_target: Some(target.key.clone()),
                task_reference: progress.task_reference.clone(),
            })
        })
        .collect()
}

pub(super) fn peer_progress(
    db: &Connection,
    target: &PeerTargetKey,
) -> Result<PeerTargetProgress, StoreError> {
    let lead_wait = |state: &str, reason| {
        Ok(PeerTargetProgress {
            state: state.into(),
            reason,
            task_id: None,
            task_reference: None,
        })
    };
    let task_id = match target {
        PeerTargetKey::Lead {
            project_id,
            lead_id,
        } => {
            let saved = match item_row(db, project_id, lead_id) {
                Ok(saved) => saved,
                Err(StoreError::PlanningMissing) => {
                    return lead_wait("missing", Some("The target lead is missing.".into()));
                }
                Err(error) => return Err(error),
            };
            match saved.item.state {
                ItemState::Parked { reason, .. } => return lead_wait("parked", Some(reason)),
                ItemState::Dropped { reason, .. } => {
                    return lead_wait(
                        "dropped",
                        Some(reason.unwrap_or_else(|| "The target lead was dropped.".into())),
                    );
                }
                ItemState::Open => {
                    let source = ItemSource {
                        project_id: project_id.clone(),
                        item_id: lead_id.clone(),
                    };
                    let Some(task_id) = source_task(db, &source)? else {
                        return lead_wait("awaiting_promotion", None);
                    };
                    task_id
                }
                ItemState::Promoted { task_id } => task_id,
            }
        }
        PeerTargetKey::Task { task_id, .. } => task_id.clone(),
        PeerTargetKey::TaskRef { .. } => return Err(StoreError::PlanningInput),
    };
    match read_task_row(db, &task_id) {
        Ok(Some(row)) => {
            let (state, reason) = match row.task.phase() {
                Phase::Cancelled | Phase::Error => {
                    let (state, reason, _) =
                        task_evidence(db, &row, None, &|_| SequenceTaskWait::Unobserved)?;
                    (state, reason)
                }
                phase => (
                    serde_json::to_value(phase)?
                        .as_str()
                        .unwrap_or("waiting")
                        .into(),
                    None,
                ),
            };
            Ok(PeerTargetProgress {
                state,
                reason,
                task_id: Some(task_id),
                task_reference: Some(row.reference().into_owned()),
            })
        }
        Ok(None) | Err(StoreError::UnreadableTask(_)) => Ok(PeerTargetProgress {
            state: "missing".into(),
            reason: Some(
                "The target task is missing or unreadable. Inspect the task record.".into(),
            ),
            task_id: Some(task_id),
            task_reference: None,
        }),
        Err(error) => Err(error),
    }
}

fn latest_halt(db: &Connection, barrier: &Barrier<'_>) -> Result<Option<LaneWakeup>, StoreError> {
    let payload: Option<String> = db.query_row(
        "SELECT payload FROM lane_step_wakeups WHERE project_id=?1 AND lane_key=?2 AND revision<=?3
         AND step_id=?4 AND transition='halted' ORDER BY rowid DESC LIMIT 1",
        params![barrier.project,barrier.lane,barrier.sequence.revision,barrier.step.id],
        |row| row.get(0),
    ).optional()?;
    Ok(payload.as_deref().map(serde_json::from_str).transpose()?)
}

fn stage_evidence(
    db: &Connection,
    barrier: &Barrier<'_>,
    previous: Option<&LaneWakeup>,
    wait: &impl Fn(&TaskRow) -> SequenceTaskWait,
) -> Result<Vec<SequenceEvidence>, StoreError> {
    barrier
        .step
        .leads
        .iter()
        .map(|lead| {
            let (state, reason, task_version) = if let Some(id) = &lead.task_id {
                match read_task_row(db, id) {
                    Ok(Some(row)) => task_evidence(db, &row, previous, wait)?,
                    Ok(None) | Err(StoreError::UnreadableTask(_)) => (
                        "blocked".into(),
                        Some(
                            "The linked task is missing or unreadable. Inspect the task record."
                                .into(),
                        ),
                        None,
                    ),
                    Err(error) => return Err(error),
                }
            } else {
                let (state, reason) = lead_evidence(db, barrier, &lead.lead_id)?;
                (state.to_owned(), reason, None)
            };
            Ok(SequenceEvidence {
                lead_id: Some(lead.lead_id.clone()),
                task_id: lead.task_id.clone(),
                state,
                reason,
                task_version,
                peer_target: None,
                task_reference: None,
            })
        })
        .collect()
}

fn lead_evidence(
    db: &Connection,
    barrier: &Barrier<'_>,
    lead: &str,
) -> Result<(&'static str, Option<String>), StoreError> {
    let saved = match item_row(db, barrier.project, lead) {
        Ok(saved) => saved,
        Err(StoreError::PlanningMissing) => {
            return Ok(("unpromotable", Some("The lead is missing.".into())));
        }
        Err(error) => return Err(error),
    };
    if let Some(assessment) = barrier.sequence.assessments.iter().find(|assessment| {
        assessment.lead_id == lead && assessment.fence.step_id == barrier.step.id
    }) {
        let under_current_grant = barrier
            .authorization()
            .is_some_and(|grant| assessment.fence.authorization_id == grant.id);
        if barrier
            .sequence
            .authorization
            .as_ref()
            .is_some_and(|latest| assessment.requires_drift_acknowledgement(latest))
        {
            return Ok(("material_drift", Some(assessment.reason.clone())));
        }
        if assessment.outcome == AssessmentOutcome::Unpromotable
            && under_current_grant
            && assessment.item_version == saved.version
        {
            return Ok(("unpromotable", Some(assessment.reason.clone())));
        }
    }
    let source = ItemSource {
        project_id: barrier.project.into(),
        item_id: lead.into(),
    };
    if let Some(task) = source_task(db, &source)? {
        return Ok((
            "unpromotable",
            Some(format!(
                "The lead already has task {task} outside this stage's promotion. Review its disposition."
            )),
        ));
    }
    if current_memberships(db, &source)?.len() > 1 {
        return Ok(("unpromotable", Some("The lead is assigned to multiple unfinished lane sequences. Resolve its membership.".into())));
    }
    match &saved.item.state {
        ItemState::Open => Ok(("awaiting_promotion", None)),
        ItemState::Parked { reason, .. } => Ok((
            "unpromotable",
            Some(format!(
                "The lead is parked. Reopen it after resolving: {reason}"
            )),
        )),
        ItemState::Dropped { reason, .. } => Ok((
            "unpromotable",
            Some(format!(
                "The lead was dropped. Review its disposition. {}",
                reason.as_deref().unwrap_or_default()
            )),
        )),
        ItemState::Promoted { .. } => Ok((
            "unpromotable",
            Some("The lead is already promoted. Check its source task.".into()),
        )),
    }
}

pub(super) fn task_evidence(
    db: &Connection,
    row: &TaskRow,
    previous: Option<&LaneWakeup>,
    wait: &impl Fn(&TaskRow) -> SequenceTaskWait,
) -> Result<(String, Option<String>, Option<i64>), StoreError> {
    let task = &row.task;
    let id = &task.identity().id;
    let (state, reason) = match task.phase() {
        Phase::Done => ("done".into(), None),
        Phase::Cancelled => ("cancelled".into(), Some("The linked task was cancelled. Review its disposition in Next.".into())),
        phase @ (Phase::Blocked | Phase::Error) => {
            let state = if phase == Phase::Error { "failed" } else { "blocked" };
            let reason = task.report_task().and_then(|report| report.failure.as_deref()).or_else(|| {
                match task.run().and_then(nucleus_core::Run::report) {
                    Some(Report::Blocked(report) | Report::Error(report)) => Some(report.summary.as_str()),
                    _ => None,
                }
            }).unwrap_or("The linked task needs planner action. Read Next for its current wait.").to_owned();
            (state.into(), Some(reason))
        }
        _ if crate::dependencies::dependency_gate(db, id, true)? => (
            "prerequisite_blocked".into(),
            Some("A prerequisite cannot finish. Repair the prerequisite or edit the dependency in Next.".into())
        ),
        phase => match wait(row) {
            SequenceTaskWait::Blocked { state, reason } => (state, Some(reason)),
            observed => {
                // In-memory waits start empty after restart. Retain a known
                // failure until this task advances or the scheduler observes it again.
                if matches!(observed, SequenceTaskWait::Unobserved)
                    && let Some(prior) = previous.and_then(|halt| halt.evidence.iter().find(|evidence|
                        evidence.task_id.as_ref() == Some(id) && evidence.task_version == Some(row.version)
                            && is_block(evidence)))
                {
                    (prior.state.clone(), prior.reason.clone())
                } else {
                    (serde_json::to_value(phase)?.as_str().unwrap_or("waiting").into(), None)
                }
            }
        }
    };
    Ok((state, reason, Some(row.version)))
}

fn is_block(evidence: &SequenceEvidence) -> bool {
    evidence.reason.is_some()
}

fn has_block(evidence: &[SequenceEvidence]) -> bool {
    evidence.iter().any(is_block)
}

fn halt(
    tx: &Transaction<'_>,
    barrier: &Barrier<'_>,
    evidence: Vec<SequenceEvidence>,
    now: i64,
) -> Result<bool, StoreError> {
    let changed = barrier.set_status(tx, "halted", now)?;
    settle_wakeups(
        tx,
        barrier.project,
        barrier.lane,
        barrier.sequence.revision,
        Some("ready"),
        now,
    )?;
    // Context can change while a halt is open; deduplicate the cause, not any
    // changing wait text, task versions or unrelated progress in the stage.
    let causes: Vec<_> = evidence
        .iter()
        .filter(|entry| is_block(entry))
        .map(|entry| {
            (
                &entry.lead_id,
                &entry.task_id,
                &entry.state,
                &entry.peer_target,
            )
        })
        .collect();
    let authorization = barrier.sequence.authorization.as_ref().map(|auth| &auth.id);
    let preceding_ready: Option<String> = tx
        .query_row(
            "SELECT id FROM lane_step_wakeups WHERE project_id=?1 AND lane_key=?2 AND revision=?3
         AND step_id=?4 AND transition='ready' ORDER BY rowid DESC LIMIT 1",
            params![
                barrier.project,
                barrier.lane,
                barrier.sequence.revision,
                barrier.step.id
            ],
            |row| row.get(0),
        )
        .optional()?;
    let cause = if barrier.step.waits_on_peers() {
        serde_json::to_string(&(authorization, preceding_ready, causes))?
    } else {
        let causes: Vec<_> = causes
            .into_iter()
            .map(|(lead, task, state, _)| (lead, task, state))
            .collect();
        serde_json::to_string(&(authorization, preceding_ready, causes))?
    };
    let previous: Option<(String, String)> = tx
        .query_row(
            "SELECT id,cause FROM lane_step_wakeups WHERE project_id=?1 AND lane_key=?2 AND revision=?3
             AND step_id=?4 AND transition='halted' ORDER BY rowid DESC LIMIT 1",
            params![barrier.project, barrier.lane, barrier.sequence.revision, barrier.step.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let cause = match previous {
        Some((_, prior))
            if prior.lines().next() == Some(cause.as_str())
                && !(barrier.step.waits_on_peers() && changed) =>
        {
            return Ok(changed);
        }
        // The same set of blockers can recur after a different halt at this step.
        Some((id, _)) => format!("{cause}\n{id}"),
        None => cause,
    };
    Ok(record_wakeup(
        tx,
        barrier,
        Wakeup {
            transition: Transition::Halted,
            cause: &cause,
            predecessor: predecessor(barrier),
            successor: None,
            evidence,
            now,
        },
    )? || changed)
}

fn predecessor<'a>(barrier: &Barrier<'a>) -> Option<&'a str> {
    barrier
        .sequence
        .steps
        .iter()
        .take_while(|step| step.id != barrier.step.id)
        .last()
        .map(|step| step.id.as_str())
}

fn finish_step(
    tx: &Transaction<'_>,
    barrier: &Barrier<'_>,
    evidence: Vec<SequenceEvidence>,
    now: i64,
) -> Result<bool, StoreError> {
    barrier.set_status(tx, "done", now)?;
    settle_wakeups(
        tx,
        barrier.project,
        barrier.lane,
        barrier.sequence.revision,
        None,
        now,
    )?;
    let successor = barrier
        .sequence
        .steps
        .iter()
        .skip_while(|step| step.id != barrier.step.id)
        .nth(1);
    let grant_drained = barrier.authorization().is_some_and(|auth| {
        auth.end_step_id.is_none()
            && successor.is_some_and(|step| !barrier.sequence.authorized_steps.contains(&step.id))
    });
    if let Some(step) = successor {
        let next = Barrier { step, ..*barrier };
        if grant_drained {
            record_wakeup(
                tx,
                &next,
                Wakeup {
                    transition: Transition::AuthorizationNeeded,
                    cause: "",
                    predecessor: Some(&barrier.step.id),
                    successor: Some(&step.id),
                    evidence,
                    now,
                },
            )?;
            end_authorization(
                tx,
                barrier,
                "Authorized segment complete; next step needs a go-ahead",
                now,
            )?;
        } else {
            open_barrier(tx, &next, Some(&barrier.step.id), evidence, now)?;
        }
    } else {
        record_wakeup(
            tx,
            barrier,
            Wakeup {
                transition: Transition::Drained,
                cause: "",
                predecessor: Some(&barrier.step.id),
                successor: None,
                evidence,
                now,
            },
        )?;
        end_authorization(tx, barrier, "Lane sequence drained", now)?;
    }
    Ok(true)
}

fn open_barrier(
    tx: &Transaction<'_>,
    barrier: &Barrier<'_>,
    predecessor: Option<&str>,
    evidence: Vec<SequenceEvidence>,
    now: i64,
) -> Result<bool, StoreError> {
    if barrier.step.step_type == "stage" {
        if barrier.stage_authorization().is_none() {
            return Ok(false);
        }
        let leads = stage_evidence(tx, barrier, None, &|_| SequenceTaskWait::Unobserved)?;
        if has_block(&leads) {
            return halt(tx, barrier, leads, now);
        }
        return ready(tx, barrier, predecessor, evidence, None, now);
    }
    if barrier.step.waits_on_peers() {
        // The watcher reconciles this barrier from its own targets.
        return Ok(false);
    }
    if barrier.step.status != "reached"
        && barrier
            .authorization()
            .is_none_or(|auth| auth.end_step_id.as_deref() != Some(&barrier.step.id))
    {
        return Ok(false);
    }
    let changed = barrier.set_status(tx, "reached", now)?;
    // A grant that starts at this checkpoint caused the reach. A stage's
    // completion reaches its next checkpoint under the engine's own actor.
    let actor = barrier.actor.or_else(|| {
        barrier
            .authorization()
            .filter(|grant| grant.start_step_id == barrier.step.id)
            .map(|grant| grant.actor.as_str())
    });
    let recorded = record_wakeup(
        tx,
        &Barrier { actor, ..*barrier },
        Wakeup {
            transition: Transition::Reached,
            cause: "",
            predecessor,
            successor: Some(&barrier.step.id),
            evidence,
            now,
        },
    )?;
    let payload: String = tx.query_row(
        "SELECT payload FROM lane_step_wakeups WHERE project_id=?1 AND lane_key=?2 AND revision=?3
         AND step_id=?4 AND transition='reached'",
        params![
            barrier.project,
            barrier.lane,
            barrier.sequence.revision,
            barrier.step.id
        ],
        |row| row.get(0),
    )?;
    let checkin = ensure_checkin(
        tx,
        &serde_json::from_str(&payload)?,
        barrier.sequence.revision,
        CheckinKind::Checkpoint,
        now,
    )?;
    end_authorization(tx, barrier, "Checkpoint reached", now)?;
    Ok(changed || recorded || checkin)
}

fn end_authorization(
    tx: &Connection,
    barrier: &Barrier<'_>,
    reason: &str,
    now: i64,
) -> Result<(), StoreError> {
    if let Some(auth) = barrier.authorization() {
        tx.execute(
            "UPDATE lane_authorizations SET state='superseded',ended_at=?1,ended_by='engine',end_reason=?2 WHERE id=?3",
            params![now,reason,auth.id],
        )?;
    }
    Ok(())
}

fn ready(
    tx: &Transaction<'_>,
    barrier: &Barrier<'_>,
    predecessor: Option<&str>,
    evidence: Vec<SequenceEvidence>,
    previous: Option<&LaneWakeup>,
    now: i64,
) -> Result<bool, StoreError> {
    let Some(auth) = barrier.stage_authorization() else {
        return Ok(false);
    };
    let cause = serde_json::to_string(&(&auth.id, previous.map(|halt| &halt.id)))?;
    record_wakeup(
        tx,
        barrier,
        Wakeup {
            transition: Transition::Ready,
            cause: &cause,
            predecessor,
            successor: Some(&barrier.step.id),
            evidence,
            now,
        },
    )
}

fn wakeup_payload(db: &Connection, id: &str) -> Result<LaneWakeup, StoreError> {
    let payload: String = db.query_row(
        "SELECT payload FROM lane_step_wakeups WHERE id=?1",
        [id],
        |row| row.get(0),
    )?;
    Ok(serde_json::from_str(&payload)?)
}

pub(super) fn record_checkin_wakeup(
    tx: &Transaction<'_>,
    sequence: &LaneSequence,
    project: &str,
    lane: &str,
    step_id: &str,
    direction: Option<&str>,
    stamp: super::WriteAt<'_>,
) -> Result<(), StoreError> {
    let step = sequence
        .steps
        .iter()
        .find(|step| step.id == step_id)
        .ok_or(StoreError::PlanningConflict)?;
    let transition = if direction.is_some() {
        Transition::Redirected
    } else {
        Transition::Drained
    };
    record_wakeup(
        tx,
        &Barrier {
            project,
            lane,
            sequence,
            step,
            actor: Some(stamp.actor),
        },
        Wakeup {
            transition,
            cause: direction.unwrap_or_default(),
            predecessor: Some(step_id),
            successor: None,
            evidence: Vec::new(),
            now: timestamp(stamp.at_ms)?,
        },
    )?;
    Ok(())
}
