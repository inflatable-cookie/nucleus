//! What a runway's wait gates and phase tasks observe, read from committed evidence.

use nucleus_core::{Phase, Report};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::{ItemSource, ItemState, WaitTarget, item_row, source_task};
use crate::{StoreError, TaskRow, read_task_row};

/// The scheduler's observation of a task at its current version.
#[derive(Clone)]
pub enum WaitObservation {
    Unobserved,
    Clear,
    Blocked { state: String, reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerTargetProgress {
    pub state: String,
    pub task_id: Option<String>,
    pub task_reference: Option<String>,
    pub reason: Option<String>,
}

pub(super) fn timestamp(value: u64) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::PlanningInput)
}

pub(super) fn peer_progress(
    db: &Connection,
    target: &WaitTarget,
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
        WaitTarget::Lead {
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
        WaitTarget::Task { task_id, .. } => task_id.clone(),
        WaitTarget::TaskRef { .. } => return Err(StoreError::PlanningInput),
    };
    match read_task_row(db, &task_id) {
        Ok(Some(row)) => {
            let (state, reason) = match row.task.phase() {
                Phase::Cancelled | Phase::Error => {
                    let (state, reason, _) =
                        task_evidence(db, &row, &|_| WaitObservation::Unobserved)?;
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

/// Evidence for one task: its state, a one-line reason and its version.
pub(super) fn task_evidence(
    db: &Connection,
    row: &TaskRow,
    wait: &impl Fn(&TaskRow) -> WaitObservation,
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
            WaitObservation::Blocked { state, reason } => (state, Some(reason)),
            _ => (serde_json::to_value(phase)?.as_str().unwrap_or("waiting").into(), None),
        },
    };
    Ok((state, reason, Some(row.version)))
}
