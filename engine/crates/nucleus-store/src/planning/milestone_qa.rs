//! Milestone QA admission and verdicts, derived from members and the linked task.

use nucleus_core::{MilestoneQaVerdict, Phase, Task, evaluate_milestone_qa_record};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;

use super::{
    Milestone, MilestoneMember, MilestoneMemberState, MilestoneOutcome, MilestoneStatus,
    MilestoneTargetKind, WriteAt, lane_version,
    milestone::{
        notice, read_members, read_milestone, read_milestone_row, record_change, set_active_status,
        settle,
    },
};
use crate::{EventDraft, Store, StoreError, TaskAdmissionFacts, admit, read_task_row};

/// A committed QA transition waiting for task admission.
#[derive(Debug)]
pub struct PendingMilestoneQaAdmission {
    pub project_id: String,
    pub milestone_id: String,
    pub revision: i64,
    pub title: String,
    pub scope: String,
    pub report_lane_key: String,
    pub members: Vec<String>,
}

/// The task to admit against a specific milestone revision.
pub struct QaTaskAdmission<'a> {
    pub pending: &'a PendingMilestoneQaAdmission,
    pub task: &'a Task,
    pub event: &'a EventDraft,
    pub facts: TaskAdmissionFacts<'a>,
    pub at_ms: u64,
}

fn active_members(members: &[MilestoneMember]) -> impl Iterator<Item = &MilestoneMember> {
    members
        .iter()
        .filter(|member| member.state == MilestoneMemberState::Active)
}

fn member_milestone(
    db: &Connection,
    project: &str,
    lane: &str,
) -> Result<Option<String>, StoreError> {
    Ok(db
        .query_row(
            "SELECT milestone_id FROM milestone_lanes
         WHERE project_id = ?1 AND lane_key = ?2 AND state = 'active'",
            params![project, lane],
            |row| row.get(0),
        )
        .optional()?)
}

pub(super) fn drained_member_line(
    db: &Connection,
    project: &str,
    lane: &str,
) -> Result<Option<String>, StoreError> {
    let Some(id) = member_milestone(db, project, lane)? else {
        return Ok(None);
    };
    let milestone = read_milestone(db, project, &id)?.ok_or(StoreError::PlanningMissing)?;
    let title = super::runway::one_line(&milestone.title);
    let last_open = milestone.status == MilestoneStatus::Open
        && active_members(&milestone.members)
            .all(|member| member.lane_key == lane || member.complete);
    Ok(Some(if last_open {
        format!("Last open lane in milestone {title}. `lane.status done` starts Milestone QA.")
    } else {
        format!("Member lane in milestone {title}.")
    }))
}

pub(super) fn on_member_changed(
    tx: &Transaction<'_>,
    project: &str,
    lane: &str,
    stamp: WriteAt<'_>,
) -> Result<(), StoreError> {
    if let Some(id) = member_milestone(tx, project, lane)? {
        let milestone = read_milestone(tx, project, &id)?.ok_or(StoreError::PlanningMissing)?;
        evaluate_members(tx, &milestone, stamp)?;
    }
    Ok(())
}

pub(super) fn evaluate_members(
    tx: &Transaction<'_>,
    milestone: &Milestone,
    stamp: WriteAt<'_>,
) -> Result<Option<Milestone>, StoreError> {
    let mut members = active_members(&milestone.members).peekable();
    let complete = members.peek().is_some() && members.all(|member| member.complete);
    let (status, action) = match milestone.status {
        MilestoneStatus::Open if complete => (MilestoneStatus::Qa, "qa_ready"),
        MilestoneStatus::Qa | MilestoneStatus::Ready if !complete => {
            (MilestoneStatus::Open, "member_reopened")
        }
        _ => return Ok(None),
    };
    set_active_status(tx, milestone, status, None, stamp)?;
    if status == MilestoneStatus::Qa {
        notice(
            tx,
            milestone,
            "reached Milestone QA readiness. All member lanes were complete.",
            stamp,
        )?;
    }
    Ok(Some(record_change(
        tx,
        &milestone.project_id,
        &milestone.id,
        action,
        json!({}),
        stamp,
    )?))
}

impl Store {
    /// Read QA transitions waiting for task admission in active projects.
    ///
    /// # Errors
    /// Returns an error if a milestone or its members cannot be read.
    pub fn pending_milestone_qa_admissions(
        &self,
        active_project: impl Fn(&str) -> bool,
    ) -> Result<Vec<PendingMilestoneQaAdmission>, StoreError> {
        let mut query = self.connection.prepare_cached(
            "SELECT project_id, id, revision, title, scope, report_lane_key FROM milestones
             WHERE status = 'qa' AND qa_task_id IS NULL ORDER BY updated_at, id",
        )?;
        let rows = query.query_map([], |row| {
            Ok(PendingMilestoneQaAdmission {
                project_id: row.get(0)?,
                milestone_id: row.get(1)?,
                revision: row.get(2)?,
                title: row.get(3)?,
                scope: row.get(4)?,
                report_lane_key: row.get(5)?,
                members: Vec::new(),
            })
        })?;
        let mut pending = Vec::new();
        for row in rows {
            let mut row = row?;
            if active_project(&row.project_id) {
                row.members = active_members(&read_members(
                    &self.connection,
                    &row.project_id,
                    &row.milestone_id,
                )?)
                .map(|member| member.lane_key.clone())
                .collect();
                pending.push(row);
            }
        }
        Ok(pending)
    }

    /// Whether the task is the Milestone QA task linked to a milestone.
    ///
    /// # Errors
    /// Returns an error if the milestones cannot be read.
    pub fn is_milestone_qa_task(&self, task_id: &str) -> Result<bool, StoreError> {
        Ok(self
            .connection
            .prepare_cached("SELECT 1 FROM milestones WHERE qa_task_id = ?1 LIMIT 1")?
            .exists([task_id])?)
    }

    /// Admit QA and link it to the milestone in the same transaction. A duplicate
    /// or a stale reconciliation candidate returns `None`.
    ///
    /// # Errors
    /// Returns an error if the task or its admission cannot be persisted.
    pub fn admit_milestone_qa_task(
        &mut self,
        admission: QaTaskAdmission<'_>,
    ) -> Result<Option<i64>, StoreError> {
        let QaTaskAdmission {
            pending,
            task,
            event,
            facts,
            at_ms,
        } = admission;
        let tx = self.write_transaction()?;
        let Some(row) = read_milestone_row(&tx, &pending.project_id, &pending.milestone_id)? else {
            return Ok(None);
        };
        if row.status != MilestoneStatus::Qa
            || row.revision != pending.revision
            || row.qa_task_id.is_some()
        {
            return Ok(None);
        }
        if !task.report_task().is_some_and(|report| {
            report.project == row.project_id
                && report.lane.as_deref() == Some(row.report_lane_key.as_str())
                && report.planning_base.is_some()
        }) {
            return Err(StoreError::MilestoneRule(
                "QA requires a pinned report-only task in the milestone's report lane",
            ));
        }
        let number = admit(&tx, task, event, facts)?;
        let stamp = WriteAt {
            actor: "Nucleus",
            at_ms,
        };
        set_active_status(
            &tx,
            &row,
            MilestoneStatus::Qa,
            Some(&task.identity().id),
            stamp,
        )?;
        record_change(
            &tx,
            &row.project_id,
            &row.id,
            "qa_admitted",
            json!({}),
            stamp,
        )?;
        tx.commit()?;
        Ok(Some(number))
    }

    /// Reconcile committed QA and release readiness from the member lanes and linked task.
    ///
    /// # Errors
    /// Returns an error if milestone state cannot be read or updated.
    pub fn reconcile_milestones_store(
        &mut self,
        at_ms: u64,
        active_project: impl Fn(&str) -> bool,
    ) -> Result<bool, StoreError> {
        let candidates = {
            let mut query = self.connection.prepare_cached(
                "SELECT project_id, id FROM milestones WHERE status IN ('qa', 'ready')
                 ORDER BY updated_at, id",
            )?;
            query
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        let stamp = WriteAt {
            actor: "Nucleus",
            at_ms,
        };
        let mut changed = false;
        for (project, id) in candidates
            .into_iter()
            .filter(|(project, _)| active_project(project))
        {
            let tx = self.write_transaction()?;
            let Some(milestone) = read_milestone(&tx, &project, &id)? else {
                continue;
            };
            if !matches!(
                milestone.status,
                MilestoneStatus::Qa | MilestoneStatus::Ready
            ) {
                continue;
            }
            let updated = evaluate_members(&tx, &milestone, stamp)?.is_some()
                || reconcile_verdict(&tx, &milestone, stamp)?;
            tx.commit()?;
            changed |= updated;
        }
        Ok(changed)
    }
}

fn reconcile_verdict(
    tx: &Transaction<'_>,
    milestone: &Milestone,
    stamp: WriteAt<'_>,
) -> Result<bool, StoreError> {
    let Some(task_id) = milestone
        .qa_task_id
        .as_deref()
        .filter(|_| milestone.status == MilestoneStatus::Qa)
    else {
        return Ok(false);
    };
    let row = match read_task_row(tx, task_id) {
        Ok(Some(row)) => row,
        Ok(None) => return Ok(false),
        Err(StoreError::UnreadableTask(damaged)) => {
            log::warn!(target: "nucleus::serve", "milestone {}/{}: skipped unreadable QA task {}: {}",
                milestone.project_id, milestone.id, damaged.reference, damaged.cause);
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    let (verdict, label) = match row.task.phase() {
        Phase::Done => match accepted_verdict(tx, &row.task, &milestone.project_id)? {
            MilestoneQaVerdict::Pass => (MilestoneQaVerdict::Pass, "passed"),
            MilestoneQaVerdict::Fail => (MilestoneQaVerdict::Fail, "failed"),
            MilestoneQaVerdict::Incomplete => (MilestoneQaVerdict::Incomplete, "was incomplete"),
        },
        Phase::Cancelled => (MilestoneQaVerdict::Incomplete, "was cancelled"),
        _ => return Ok(false),
    };
    let reason = format!(
        "Milestone QA {label}. See {} for the QA record.",
        row.reference()
    );
    if verdict == MilestoneQaVerdict::Pass
        && milestone.target_kind == MilestoneTargetKind::MilestoneQa
    {
        settle(
            tx,
            milestone,
            MilestoneOutcome::Passed,
            &reason,
            None,
            stamp,
        )?;
    } else {
        let (status, guidance) = if verdict == MilestoneQaVerdict::Pass {
            (
                MilestoneStatus::Ready,
                "The release is ready for the operator’s decision via `milestone.close`.",
            )
        } else {
            (
                MilestoneStatus::Open,
                "The milestone is open for follow-up.",
            )
        };
        set_active_status(tx, milestone, status, Some(task_id), stamp)?;
        notice(
            tx,
            milestone,
            &format!("has a QA verdict. {reason} {guidance}"),
            stamp,
        )?;
        record_change(
            tx,
            &milestone.project_id,
            &milestone.id,
            "qa_verdict",
            json!({"verdict": verdict}),
            stamp,
        )?;
    }
    Ok(true)
}

fn accepted_verdict(
    db: &Connection,
    task: &Task,
    project: &str,
) -> Result<MilestoneQaVerdict, StoreError> {
    let Some(report) = task.report_task() else {
        return Ok(MilestoneQaVerdict::Incomplete);
    };
    let (Some(acceptance), Some(head)) = (&report.acceptance, &report.planning_base) else {
        return Ok(MilestoneQaVerdict::Incomplete);
    };
    let artifact = &acceptance.artifact;
    let lane = lane_version(db, project, &artifact.key, artifact.version)?;
    let document = lane
        .as_ref()
        .filter(|lane| lane.artifact() == *artifact)
        .map_or("", |lane| lane.document.document.as_str());
    Ok(evaluate_milestone_qa_record(
        document,
        head.as_str(),
        Some(head),
        report
            .delivery
            .as_ref()
            .and_then(|delivery| delivery.head.as_ref()),
    )
    .verdict)
}
