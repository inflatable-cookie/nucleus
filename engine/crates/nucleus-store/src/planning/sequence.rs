use std::collections::{BTreeMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::{
    CheckpointHandoff, Lane, LaneRecord, SequenceAssessment, WriteAt, read, sequence_execution,
    sequence_handoff::{
        CheckinKind, current_handoff, drift_checkin_paused, redirected, resolve_checkin,
        withdraw_checkins,
    },
};
use crate::{Store, StoreError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SequenceStep {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type")]
    pub step_type: String,
    pub kind: Option<String>,
    pub title: String,
    #[serde(default)]
    pub instructions: String,
    #[serde(default = "pending")]
    pub status: String,
    #[serde(default)]
    pub leads: Vec<SequenceLead>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<PeerTarget>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerTarget {
    #[serde(flatten)]
    pub key: PeerTargetKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<PeerTargetProgress>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum PeerTargetKey {
    TaskRef { reference: String },
    Task { project_id: String, task_id: String },
    Lead { project_id: String, lead_id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerTargetProgress {
    pub state: String,
    pub task_id: Option<String>,
    pub task_reference: Option<String>,
    pub reason: Option<String>,
}

impl PartialEq for PeerTarget {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}
impl Eq for PeerTarget {}

impl SequenceStep {
    pub(super) fn waits_on_peers(&self) -> bool {
        self.kind.as_deref() == Some("peer_work")
    }
}

pub(crate) fn upgrade_sequence_steps_v25(tx: &rusqlite::Transaction<'_>) -> Result<(), StoreError> {
    // Keep dependent constraints and the membership trigger pointing at lane_steps.
    tx.pragma_update(None, "legacy_alter_table", true)?;
    tx.execute("ALTER TABLE lane_steps RENAME TO lane_steps_v24", [])?;
    tx.execute_batch(super::SEQUENCE_STEPS_SCHEMA)?;
    tx.execute_batch(
        "INSERT INTO lane_steps (id,project_id,lane_key,revision,position,type,kind,title,instructions,status,created_at,updated_at)
         SELECT id,project_id,lane_key,revision,position,type,kind,title,instructions,status,created_at,updated_at
         FROM lane_steps_v24;
         DROP TABLE lane_steps_v24;",
    )?;
    tx.pragma_update(None, "legacy_alter_table", false)?;
    Ok(())
}

/// An atomic change to one pending sequence step.
#[derive(Debug, Clone, Deserialize)]
#[serde(
    tag = "operation",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SequenceStepEdit {
    Append {
        step: SequenceStep,
    },
    Insert {
        before_step_id: String,
        step: SequenceStep,
    },
    Remove {
        step_id: String,
    },
}

fn pending() -> String {
    "pending".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SequenceLead {
    pub lead_id: String,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<SequenceTask>,
}

// Task details are a read-time projection, not part of a sequence revision.
impl PartialEq for SequenceLead {
    fn eq(&self, other: &Self) -> bool {
        self.lead_id == other.lead_id && self.task_id == other.task_id
    }
}
impl Eq for SequenceLead {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SequenceTask {
    pub reference: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SequenceAuthorization {
    pub id: String,
    pub revision: i64,
    pub start_step_id: String,
    pub end_step_id: Option<String>,
    pub actor: String,
    pub source: String,
    pub authorized_at: i64,
    pub state: String,
    pub ended_at: Option<i64>,
    pub reason: String,
    pub ended_by: Option<String>,
    pub end_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneSequence {
    pub revision: i64,
    pub steps: Vec<SequenceStep>,
    pub status: String,
    pub barrier: Option<String>,
    pub authorization: Option<SequenceAuthorization>,
    #[serde(skip)]
    pub(super) authorized_steps: Vec<String>,
    pub assessments: Vec<SequenceAssessment>,
    pub lead_versions: BTreeMap<String, i64>,
    pub handoff: Option<CheckpointHandoff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wakeup: Option<super::LaneWakeup>,
    pub material_drift_wakeup_id: Option<String>,
    pub redirect_pending: bool,
    pub drift_paused: bool,
}

#[derive(Clone, Copy)]
pub struct SequenceGrantFence<'a> {
    pub revision: i64,
    pub start_step_id: Option<&'a str>,
    pub material_drift_wakeup_id: Option<&'a str>,
}

fn revision(db: &Connection, project: &str, lane: &str) -> Result<i64, StoreError> {
    Ok(db.query_row("SELECT coalesce(max(revision),0) FROM lane_sequence_revisions WHERE project_id=?1 AND lane_key=?2", params![project,lane], |r| r.get(0))?)
}

pub(super) fn check_revision(current: i64, expected: i64) -> Result<(), StoreError> {
    if current != expected {
        return Err(StoreError::SequenceConflict { current });
    }
    Ok(())
}

fn read_steps(
    db: &Connection,
    project: &str,
    lane: &str,
    revision: i64,
) -> Result<Vec<SequenceStep>, StoreError> {
    let mut query = db.prepare("SELECT id,type,kind,title,instructions,status,targets FROM lane_steps WHERE project_id=?1 AND lane_key=?2 AND revision=?3 ORDER BY position")?;
    let mut steps = query
        .query_map(params![project, lane, revision], |r| {
            let keys: Vec<PeerTargetKey> = super::decode(r, 6)?;
            Ok(SequenceStep {
                id: r.get(0)?,
                step_type: r.get(1)?,
                kind: r.get(2)?,
                title: r.get(3)?,
                instructions: r.get(4)?,
                status: r.get(5)?,
                leads: Vec::new(),
                targets: keys
                    .into_iter()
                    .map(|key| PeerTarget {
                        key,
                        progress: None,
                    })
                    .collect(),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for step in &mut steps {
        for target in &mut step.targets {
            target.progress = Some(sequence_execution::peer_progress(db, &target.key)?);
        }
        if step.step_type != "stage" {
            continue;
        }
        let mut query = db.prepare("SELECT l.lead_id,l.task_id,t.reference,t.repository,t.phase,n.number,json_extract(t.pr,'$.url')
            FROM lane_step_leads l LEFT JOIN tasks t ON t.id=l.task_id
            LEFT JOIN task_numbers n ON n.task_id=t.id
            WHERE l.step_id=?1 AND l.revision=?2 ORDER BY l.position")?;
        step.leads =
            query
                .query_map(params![step.id, revision], |r| {
                    let reference: Option<String> = r.get(2)?;
                    let repository: Option<String> = r.get(3)?;
                    let state: Option<String> = r.get(4)?;
                    let number: Option<i64> = r.get(5)?;
                    let pr_url: Option<String> = r.get(6)?;
                    let task = reference.zip(repository).zip(state).map(
                        |((reference, repository), state)| {
                            let reference = number.map_or(reference, |number| {
                                crate::numbers::reference(&repository, number)
                            });
                            let pr_number = pr_url
                                .as_deref()
                                .and_then(|url| url.rsplit('/').next())
                                .and_then(|number| number.parse().ok());
                            SequenceTask {
                                reference,
                                state,
                                pr_number,
                                pr_url,
                            }
                        },
                    );
                    Ok(SequenceLead {
                        lead_id: r.get(0)?,
                        task_id: r.get(1)?,
                        task,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
    }
    Ok(steps)
}

pub(super) fn read_sequence(
    db: &Connection,
    project: &str,
    lane: &str,
) -> Result<LaneSequence, StoreError> {
    if read::<Lane>(db, LaneRecord, project, lane)?.is_none() {
        return Err(StoreError::PlanningMissing);
    }
    let revision = revision(db, project, lane)?;
    let steps = read_steps(db, project, lane, revision)?;
    let authorization = db.query_row("SELECT id,revision,start_step_id,end_step_id,actor,source,authorized_at,state,ended_at,reason,ended_by,end_reason FROM lane_authorizations WHERE project_id=?1 AND lane_key=?2 ORDER BY rowid DESC LIMIT 1", params![project,lane], |r| Ok(SequenceAuthorization { id:r.get(0)?,revision:r.get(1)?,start_step_id:r.get(2)?,end_step_id:r.get(3)?,actor:r.get(4)?,source:r.get(5)?,authorized_at:r.get(6)?,state:r.get(7)?,ended_at:r.get(8)?,reason:r.get(9)?,ended_by:r.get(10)?,end_reason:r.get(11)? })).optional()?;
    let authorized_steps = if let Some(auth) =
        authorization.as_ref().filter(|a| a.state == "active")
    {
        let mut query = db.prepare_cached(
                "SELECT id FROM lane_steps WHERE project_id=?1 AND lane_key=?2 AND revision=?3 ORDER BY position",
            )?;
        let ids = query
            .query_map(params![project, lane, auth.revision], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        ids.into_iter()
            .skip_while(|id| *id != auth.start_step_id)
            .take_while(|id| Some(id.as_str()) != auth.end_step_id.as_deref())
            .collect()
    } else {
        Vec::new()
    };
    let status = if revision == 0 {
        "unconfigured"
    } else if steps.is_empty() {
        "empty"
    } else {
        steps
            .iter()
            .find(|step| step.status != "done")
            .map_or("complete", |step| step.status.as_str())
    }
    .to_owned();
    let current = steps.iter().find(|step| step.status != "done");
    let lead_versions = match current.filter(|step| step.step_type == "stage") {
        Some(step) => {
            let mut query = db.prepare_cached(
                "SELECT l.lead_id,c.version FROM lane_step_leads l JOIN planning_record_clocks c
                 ON c.project=l.project_id AND c.kind='item' AND c.id=l.lead_id
                 WHERE l.step_id=?1 AND l.revision=?2 AND l.task_id IS NULL",
            )?;
            query
                .query_map(params![step.id, revision], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<Result<_, _>>()?
        }
        None => BTreeMap::new(),
    };
    let assessments = sequence_execution::assessments(db, project, lane, revision)?;
    let material_drift_wakeup_id = current
        .map(|step| {
            sequence_execution::material_drift_wakeup(
                db,
                project,
                lane,
                step,
                &assessments,
                authorization.as_ref(),
            )
        })
        .transpose()?
        .flatten();
    let handoff = current
        .map(|step| {
            current_handoff(
                db,
                project,
                lane,
                revision,
                step,
                material_drift_wakeup_id.as_deref(),
            )
        })
        .transpose()?
        .flatten();
    let drift_paused = material_drift_wakeup_id
        .as_deref()
        .map(|id| drift_checkin_paused(db, project, lane, revision, id))
        .transpose()?
        .unwrap_or_default();
    let barrier = current.map(|step| step.id.clone());
    Ok(LaneSequence {
        revision,
        steps,
        status,
        barrier,
        authorization,
        authorized_steps,
        assessments,
        lead_versions,
        handoff,
        wakeup: None,
        material_drift_wakeup_id,
        redirect_pending: redirected(db, project, lane, revision)?,
        drift_paused,
    })
}

fn validate_step(
    tx: &Connection,
    project: &str,
    step: &SequenceStep,
    protected: bool,
) -> Result<(), StoreError> {
    match (step.step_type.as_str(), step.kind.as_deref()) {
        ("stage", None) if !step.leads.is_empty() && step.targets.is_empty() => Ok(()),
        ("checkpoint", Some("operator_review" | "ui_check" | "decision" | "replan"))
            if step.leads.is_empty() && step.targets.is_empty() =>
        {
            Ok(())
        }
        ("checkpoint", Some("peer_work")) if step.leads.is_empty() && !step.targets.is_empty() => {
            let mut seen = HashSet::new();
            for target in &step.targets {
                let valid = protected
                    || match &target.key {
                        PeerTargetKey::Task {
                            project_id,
                            task_id,
                        } => {
                            !project_id.trim().is_empty()
                                && crate::read_task_row(tx, task_id)?.is_some()
                        }
                        PeerTargetKey::Lead {
                            project_id,
                            lead_id,
                        } => {
                            project_id != project
                                && read::<super::Item>(tx, super::ItemRecord, project_id, lead_id)?
                                    .is_some_and(|item| item.kind == super::ItemKind::Lead)
                        }
                        PeerTargetKey::TaskRef { .. } => false,
                    };
                if !valid || !seen.insert(&target.key) {
                    return Err(StoreError::PlanningInput);
                }
            }
            Ok(())
        }
        _ => Err(StoreError::PlanningInput),
    }
}

/// A linked stage task that comes before another task in its lane sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlierStageTask {
    pub task_id: String,
    /// The stage's position in its revision, so callers can group a stage's tasks.
    pub position: i64,
}

impl Store {
    /// Read a lane's current sequence and most recent authorization.
    ///
    /// # Errors
    /// Returns an error if the lane or database cannot be read.
    pub fn lane_sequence(&self, project: &str, lane: &str) -> Result<LaneSequence, StoreError> {
        let tx = self.connection.unchecked_transaction()?;
        let mut sequence = read_sequence(&tx, project, lane)?;
        let wakeup: Option<String> = tx
            .query_row(
                "SELECT payload FROM lane_step_wakeups WHERE project_id=?1 AND lane_key=?2
                 AND revision=?3 AND settled_at IS NULL ORDER BY rowid DESC LIMIT 1",
                params![project, lane, sequence.revision],
                |row| row.get(0),
            )
            .optional()?;
        sequence.wakeup = wakeup.as_deref().map(serde_json::from_str).transpose()?;
        tx.commit()?;
        Ok(sequence)
    }

    /// Read the configured sequences for a project's plan.
    ///
    /// # Errors
    /// Returns an error if a sequence or database record cannot be read.
    pub fn lane_sequences(
        &self,
        project: &str,
    ) -> Result<BTreeMap<String, LaneSequence>, StoreError> {
        let tx = self.connection.unchecked_transaction()?;
        let sequences = {
            let mut query = tx.prepare_cached(
                "SELECT DISTINCT lane_key FROM lane_sequence_revisions WHERE project_id=?1",
            )?;
            query
                .query_map([project], |row| row.get::<_, String>(0))?
                .map(|key| {
                    let key = key?;
                    let sequence = read_sequence(&tx, project, &key)?;
                    Ok((key, sequence))
                })
                .collect::<Result<_, StoreError>>()?
        };
        tx.commit()?;
        Ok(sequences)
    }

    /// Read the stage tasks linked earlier in the lane sequence that promoted
    /// `task_id`, nearest stage first. A task that is not a linked stage lead
    /// has none.
    ///
    /// # Errors
    /// Returns an error if the database cannot be read.
    pub fn earlier_stage_tasks(&self, task_id: &str) -> Result<Vec<EarlierStageTask>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT m.task_id,s.position FROM lane_step_leads c
             JOIN lane_steps cs ON cs.id=c.step_id AND cs.revision=c.revision
                 AND cs.project_id=c.project_id AND cs.lane_key=c.lane_key
             JOIN lane_step_leads m ON m.project_id=c.project_id AND m.lane_key=c.lane_key
                 AND m.revision=c.revision AND m.task_id IS NOT NULL
             JOIN lane_steps s ON s.id=m.step_id AND s.revision=m.revision
                 AND s.project_id=m.project_id AND s.lane_key=m.lane_key
             WHERE c.task_id=?1 AND s.type='stage' AND s.position<cs.position
               AND c.revision=(SELECT max(r.revision) FROM lane_sequence_revisions r
                               WHERE r.project_id=c.project_id AND r.lane_key=c.lane_key)
             ORDER BY s.position DESC, m.task_id",
        )?;
        Ok(query
            .query_map([task_id], |row| {
                Ok(EarlierStageTask {
                    task_id: row.get(0)?,
                    position: row.get(1)?,
                })
            })?
            .collect::<Result<_, _>>()?)
    }

    /// Replace pending steps under an exact revision fence.
    ///
    /// # Errors
    /// Returns an error for stale or invalid input or a database failure.
    pub fn set_lane_sequence(
        &mut self,
        project: &str,
        lane: &str,
        expected: i64,
        steps: Vec<SequenceStep>,
        reason: &str,
        stamp: WriteAt<'_>,
    ) -> Result<LaneSequence, StoreError> {
        self.write_lane_sequence(project, lane, expected, Some(steps), None, reason, stamp)
    }

    /// Apply one step edit under an exact revision fence.
    ///
    /// # Errors
    /// Returns an error for stale or invalid input or a database failure.
    pub fn edit_lane_sequence_step(
        &mut self,
        project: &str,
        lane: &str,
        expected: i64,
        edit: SequenceStepEdit,
        reason: &str,
        stamp: WriteAt<'_>,
    ) -> Result<LaneSequence, StoreError> {
        self.write_lane_sequence(project, lane, expected, None, Some(edit), reason, stamp)
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "one transactional revision path"
    )]
    fn write_lane_sequence(
        &mut self,
        project: &str,
        lane: &str,
        expected: i64,
        replacement: Option<Vec<SequenceStep>>,
        edit: Option<SequenceStepEdit>,
        reason: &str,
        stamp: WriteAt<'_>,
    ) -> Result<LaneSequence, StoreError> {
        let at_ms = i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
        let tx = self.write_transaction()?;
        let old = read_sequence(&tx, project, lane)?;
        check_revision(old.revision, expected)?;
        let replacing = replacement.is_some();
        let mut removed = None;
        let mut steps = replacement.unwrap_or_else(|| old.steps.clone());
        let mut edit_position = None;
        if let Some(edit) = edit {
            match edit {
                SequenceStepEdit::Append { step } => {
                    edit_position = Some(steps.len());
                    steps.push(step);
                }
                SequenceStepEdit::Insert {
                    before_step_id,
                    step,
                } => {
                    let index = steps
                        .iter()
                        .position(|s| s.id == before_step_id)
                        .ok_or(StoreError::PlanningInput)?;
                    edit_position = Some(index);
                    steps.insert(index, step);
                }
                SequenceStepEdit::Remove { step_id } => {
                    let index = steps
                        .iter()
                        .position(|s| {
                            s.id == step_id
                                && (s.status == "pending"
                                    || (s.waits_on_peers() && s.status == "halted"))
                        })
                        .ok_or(StoreError::PlanningInput)?;
                    edit_position = Some(index);
                    removed = Some(steps.remove(index).id);
                }
            }
        }
        // A drift-halted stage with no task yet is revisable, like a redirected one.
        let revisable_halt = old.redirect_pending || old.material_drift_wakeup_id.is_some();
        if reason.trim().is_empty() {
            return Err(StoreError::PlanningInput);
        }
        let revisable = |step: &SequenceStep| {
            step.status == "halted"
                && ((step.waits_on_peers() && (replacing || removed.as_ref() == Some(&step.id)))
                    || (revisable_halt && step.leads.iter().all(|lead| lead.task_id.is_none())))
        };
        let protected = old
            .steps
            .iter()
            .take_while(|step| step.status != "pending" && !revisable(step))
            .count();
        if steps.len() < protected
            || steps[..protected] != old.steps[..protected]
            || old.steps[protected..]
                .iter()
                .any(|step| step.status != "pending" && !revisable(step))
        {
            return Err(StoreError::PlanningInput);
        }
        for step in &mut steps[protected..] {
            if step.id.is_empty() {
                step.id = format!("ls-{}", uuid::Uuid::new_v4());
            }
        }
        let mut ids = HashSet::new();
        let mut leads = HashSet::new();
        for (index, step) in steps.iter().enumerate() {
            if step.id.trim().is_empty()
                || step.title.trim().is_empty()
                || !ids.insert(&step.id)
                || (index >= protected
                    && (step.status != "pending" || step.leads.iter().any(|l| l.task_id.is_some())))
            {
                return Err(StoreError::PlanningInput);
            }
            let other_lane: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM lane_steps WHERE id=?1 AND (project_id!=?2 OR lane_key!=?3))", params![step.id,project,lane], |r| r.get(0))?;
            if other_lane {
                return Err(StoreError::PlanningInput);
            }
            validate_step(&tx, project, step, index < protected)?;
            for lead in &step.leads {
                if !leads.insert(&lead.lead_id)
                    || !read::<super::Item>(&tx, super::ItemRecord, project, &lead.lead_id)?
                        .is_some_and(|item| item.kind == super::ItemKind::Lead)
                {
                    return Err(StoreError::PlanningInput);
                }
            }
        }
        let next = expected
            .checked_add(1)
            .ok_or(StoreError::PlanningConflict)?;
        withdraw_checkins(&tx, project, lane, expected, stamp)?;
        sequence_execution::settle_wakeups(&tx, project, lane, expected, None, at_ms)?;
        let keep_auth = if let (Some(position), Some(auth)) = (
            edit_position,
            old.authorization
                .as_ref()
                .filter(|auth| auth.state == "active"),
        ) {
            let original = read_steps(&tx, project, lane, auth.revision)?;
            let boundary = auth
                .end_step_id
                .as_ref()
                .or_else(|| original.last().map(|step| &step.id));
            boundary
                .and_then(|id| old.steps.iter().position(|step| &step.id == id))
                .is_some_and(|end| position > end)
        } else {
            false
        };
        if !keep_auth {
            tx.execute("UPDATE lane_authorizations SET state='revoked',ended_at=?1,ended_by=?2,end_reason=?3 WHERE project_id=?4 AND lane_key=?5 AND state='active'", params![at_ms,stamp.actor,reason,project,lane])?;
        }
        let history_reason = if edit_position.is_some() {
            format!(
                "{reason} [authorization: {}]",
                if keep_auth {
                    "kept"
                } else if old
                    .authorization
                    .as_ref()
                    .is_some_and(|auth| auth.state == "active")
                {
                    "ended"
                } else {
                    "absent"
                }
            )
        } else {
            reason.to_owned()
        };
        tx.execute(
            "INSERT INTO lane_sequence_revisions VALUES (?1,?2,?3,?4,?5,?6)",
            params![project, lane, next, stamp.actor, history_reason, at_ms],
        )?;
        for (position, step) in steps.iter().enumerate() {
            let position = i64::try_from(position).map_err(|_| StoreError::PlanningInput)?;
            tx.execute(
                "INSERT INTO lane_steps VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?11,?12)",
                params![
                    step.id,
                    project,
                    lane,
                    next,
                    position,
                    step.step_type,
                    step.kind,
                    step.title,
                    step.instructions,
                    step.status,
                    at_ms,
                    serde_json::to_string(
                        &step
                            .targets
                            .iter()
                            .map(|target| &target.key)
                            .collect::<Vec<_>>()
                    )?
                ],
            )?;
            for (position, lead) in step.leads.iter().enumerate() {
                let position = i64::try_from(position).map_err(|_| StoreError::PlanningInput)?;
                tx.execute(
                    "INSERT INTO lane_step_leads VALUES (?1,?2,?3,?4,?5,?6,?7,NULL,?8,?8)",
                    params![
                        step.id,
                        next,
                        project,
                        lane,
                        position,
                        lead.lead_id,
                        lead.task_id,
                        at_ms
                    ],
                )?;
            }
        }
        for step in &steps[..protected] {
            tx.execute("UPDATE lane_steps SET created_at=(SELECT created_at FROM lane_steps WHERE id=?1 AND revision=?2), updated_at=(SELECT updated_at FROM lane_steps WHERE id=?1 AND revision=?2) WHERE id=?1 AND revision=?3", params![step.id,expected,next])?;
            tx.execute("UPDATE lane_step_leads SET assessment=(SELECT old.assessment FROM lane_step_leads old WHERE old.step_id=?1 AND old.revision=?2 AND old.lead_id=lane_step_leads.lead_id), created_at=(SELECT old.created_at FROM lane_step_leads old WHERE old.step_id=?1 AND old.revision=?2 AND old.lead_id=lane_step_leads.lead_id), updated_at=(SELECT old.updated_at FROM lane_step_leads old WHERE old.step_id=?1 AND old.revision=?2 AND old.lead_id=lane_step_leads.lead_id) WHERE step_id=?1 AND revision=?3", params![step.id,expected,next])?;
        }
        if revisable_halt {
            tx.execute(
                "UPDATE lane_step_leads SET assessment=NULL WHERE project_id=?1 AND lane_key=?2
                 AND revision=?3 AND json_extract(assessment,'$.outcome')='material_drift'",
                params![project, lane, next],
            )?;
        }
        if steps
            .iter()
            .any(|step| matches!(step.status.as_str(), "reached" | "halted"))
        {
            sequence_execution::reconcile_barrier(&tx, project, lane, stamp)?;
        }
        let result = read_sequence(&tx, project, lane)?;
        tx.commit()?;
        Ok(result)
    }

    /// Authorize the current segment up to its first checkpoint.
    ///
    /// # Errors
    /// Returns an error if stale, empty, already authorized, or the write fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "authorization includes the lane fence and audit provenance"
    )]
    pub fn authorize_lane_sequence(
        &mut self,
        project: &str,
        lane: &str,
        expected: i64,
        id: &str,
        source: &str,
        reason: &str,
        stamp: WriteAt<'_>,
    ) -> Result<LaneSequence, StoreError> {
        self.authorize_lane_sequence_with_drift(
            project, lane, expected, id, source, reason, None, stamp,
        )
    }

    /// Authorize the next segment with explicit operator acknowledgement of any material drift.
    ///
    /// # Errors
    /// Returns an error for invalid authorization or stale drift evidence.
    #[expect(
        clippy::too_many_arguments,
        reason = "includes audit provenance and operator drift acknowledgement"
    )]
    pub fn authorize_lane_sequence_with_drift(
        &mut self,
        project: &str,
        lane: &str,
        expected: i64,
        id: &str,
        source: &str,
        reason: &str,
        drift_wakeup_id: Option<&str>,
        stamp: WriteAt<'_>,
    ) -> Result<LaneSequence, StoreError> {
        self.authorize_lane_sequence_fenced(
            project,
            lane,
            SequenceGrantFence {
                revision: expected,
                start_step_id: None,
                material_drift_wakeup_id: drift_wakeup_id,
            },
            id,
            source,
            reason,
            stamp,
        )
    }

    /// Grant authorization for the segment starting at the barrier the operator saw.
    ///
    /// # Errors
    /// Returns an error if the requested revision, start or drift acknowledgement is stale.
    #[expect(
        clippy::too_many_arguments,
        reason = "includes the lane address, fence and provenance"
    )]
    pub fn authorize_lane_sequence_fenced(
        &mut self,
        project: &str,
        lane: &str,
        fence: SequenceGrantFence<'_>,
        id: &str,
        source: &str,
        reason: &str,
        stamp: WriteAt<'_>,
    ) -> Result<LaneSequence, StoreError> {
        let at_ms = i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
        let tx = self.write_transaction()?;
        let current = read_sequence(&tx, project, lane)?;
        check_revision(current.revision, fence.revision)?;
        if fence.start_step_id.is_some() && fence.start_step_id != current.barrier.as_deref() {
            return Err(StoreError::SequenceFence(
                "The lane moved to another step. Read the sequence before granting authorization.",
            ));
        }
        if source.trim().is_empty()
            || reason.trim().is_empty()
            || current
                .authorization
                .as_ref()
                .is_some_and(|a| a.state == "active")
        {
            return Err(StoreError::PlanningInput);
        }
        let start = current
            .steps
            .iter()
            .position(|s| s.status != "done")
            .ok_or(StoreError::PlanningInput)?;
        if current.redirect_pending {
            return Err(StoreError::SequenceFence(
                "The operator requested a redirect. Revise the sequence before granting authorization.",
            ));
        }
        let drift = current.material_drift_wakeup_id.as_deref();
        if drift != fence.material_drift_wakeup_id {
            return Err(StoreError::SequenceFence(
                "The material drift acknowledgement does not match the current sequence.",
            ));
        }
        let drift_reason = drift.map(|id| format!("{reason} (acknowledged material drift {id})"));
        let reason = drift_reason.as_deref().unwrap_or(reason);
        if let Some(handoff) = current.handoff.as_ref() {
            // A check-in is passed only by a go-ahead that names its step. Without
            // this, a lost response or the next checkpoint would reuse an approval
            // the operator gave for a different checkpoint.
            if fence.start_step_id != Some(handoff.step_id.as_str()) {
                return Err(StoreError::SequenceFence(
                    "This go-ahead does not name the open check-in's step. Read the sequence, then authorize with --start-step-id for the step it reports.",
                ));
            }
            // The relayed go-ahead answers the open check-in and advances past its barrier.
            let kind = if drift.is_some() {
                CheckinKind::MaterialDrift
            } else {
                CheckinKind::Checkpoint
            };
            resolve_checkin(
                &tx, project, lane, &current, handoff, kind, id, source, reason, stamp,
            )?;
            let result = read_sequence(&tx, project, lane)?;
            tx.commit()?;
            return Ok(result);
        }
        if current.steps[start].status == "reached" || (drift.is_some() && !current.drift_paused) {
            return Err(StoreError::SequenceFence(
                "The current barrier is still waiting for its check-in. Read the sequence.",
            ));
        }
        grant_segment(
            &tx, project, lane, &current, start, id, source, reason, stamp, at_ms,
        )?;
        if drift.is_some() {
            // Reconciliation records any blockers that still apply under this grant.
            sequence_execution::settle_wakeups(
                &tx,
                project,
                lane,
                fence.revision,
                Some("halted"),
                at_ms,
            )?;
        }
        // The assessment wakeup belongs to the grant itself. A reached
        // checkpoint is reconciled by the same barrier loop as later checkpoints.
        if current.steps[start].step_type == "stage" || current.steps[start].waits_on_peers() {
            sequence_execution::reconcile_barrier(&tx, project, lane, stamp)?;
        }
        let result = read_sequence(&tx, project, lane)?;
        tx.commit()?;
        Ok(result)
    }

    /// Revoke the active authorization under the current sequence revision and grant identity fences.
    ///
    /// # Errors
    /// Returns an error for a stale revision, absent authorization, invalid reason, or database failure.
    pub fn revoke_lane_sequence(
        &mut self,
        project: &str,
        lane: &str,
        expected: i64,
        id: &str,
        reason: &str,
        stamp: WriteAt<'_>,
    ) -> Result<LaneSequence, StoreError> {
        let at_ms = i64::try_from(stamp.at_ms).map_err(|_| StoreError::PlanningInput)?;
        let tx = self.write_transaction()?;
        let current = read_sequence(&tx, project, lane)?;
        check_revision(current.revision, expected)?;
        if reason.trim().is_empty() {
            return Err(StoreError::PlanningInput);
        }
        if tx.execute("UPDATE lane_authorizations SET state='revoked',ended_at=?1,ended_by=?2,end_reason=?3 WHERE id=?4 AND project_id=?5 AND lane_key=?6 AND state='active'", params![at_ms,stamp.actor,reason,id,project,lane])? != 1 { return Err(StoreError::PlanningConflict); }
        sequence_execution::settle_wakeups(&tx, project, lane, expected, Some("ready"), at_ms)?;
        let result = read_sequence(&tx, project, lane)?;
        tx.commit()?;
        Ok(result)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "write one authorization with its lane and provenance"
)]
pub(super) fn grant_segment(
    db: &Connection,
    project: &str,
    lane: &str,
    sequence: &LaneSequence,
    start: usize,
    id: &str,
    source: &str,
    reason: &str,
    stamp: WriteAt<'_>,
    now: i64,
) -> Result<(), StoreError> {
    let end = sequence.steps[start..]
        .iter()
        .find(|step| step.step_type == "checkpoint" && !step.waits_on_peers())
        .map(|step| step.id.as_str());
    db.execute(
        "INSERT INTO lane_authorizations (id,project_id,lane_key,revision,start_step_id,end_step_id,actor,source,authorized_at,state,reason)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'active',?10)",
        params![id,project,lane,sequence.revision,sequence.steps[start].id,end,stamp.actor,source,now,reason],
    )?;
    Ok(())
}
