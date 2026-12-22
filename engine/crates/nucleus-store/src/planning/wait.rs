//! Evidence for tasks linked to a runway.

use nucleus_core::{Phase, Report};
use rusqlite::Connection;

use crate::{StoreError, TaskRow};

/// The scheduler's observation of a task at its current version.
#[derive(Clone)]
pub enum WaitObservation {
    Unobserved,
    Clear,
    Blocked { state: String, reason: String },
}

pub(super) fn timestamp(value: u64) -> Result<i64, StoreError> {
    i64::try_from(value)
        .map_err(|_| StoreError::PlanningInput(crate::planning::INVALID_PLANNING_INPUT))
}

/// Evidence for one task: its state and a one-line reason, when available.
pub(super) fn task_evidence(
    db: &Connection,
    row: &TaskRow,
    wait: &impl Fn(&TaskRow) -> WaitObservation,
) -> Result<(String, Option<String>), StoreError> {
    let task = &row.task;
    let id = &task.identity().id;
    Ok(match task.phase() {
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
    })
}
