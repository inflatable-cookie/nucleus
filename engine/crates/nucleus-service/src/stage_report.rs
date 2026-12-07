use nucleus_core::{Phase, ReportDelivery};
use serde::Serialize;

use crate::{Service, ServiceError};

/// The delivered report of an earlier stage in the caller's lane sequence.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageReport {
    reference: String,
    title: String,
    phase: Phase,
    delivery: ReportDelivery,
}

impl Service {
    /// Read an earlier stage's delivered report for a run bound to a later stage
    /// of the same lane sequence. The read is authenticated by the run ticket and
    /// grants nothing else. Tasks outside that sequence, later stages and stages
    /// without a delivered report are refused.
    pub(crate) async fn stage_report_with_ticket(
        &self,
        task_id: &str,
        instance: &str,
        credential: &[u8; 32],
        selector: &str,
    ) -> Result<StageReport, ServiceError> {
        self.storage.database().verify()?;
        let state = self.state.lock().await;
        let caller = self.lookup(&state, task_id)?;
        caller.task.authenticate_run(instance, credential)?;
        let default_repo = &caller.task.identity().repository;
        // An unknown reference and one outside the sequence read the same way.
        let id = self
            .resolve_watch_reference(&state, selector, Some(default_repo))
            .map_err(|_| ServiceError::StageReportScope)?;
        let earlier = state.store.earlier_stage_tasks(task_id)?;
        if !earlier.iter().any(|stage| stage.task_id == id) {
            return Err(ServiceError::StageReportScope);
        }
        let row = self.lookup(&state, &id)?;
        let delivery = row
            .task
            .report_task()
            .and_then(|report| report.delivery.clone())
            .ok_or(ServiceError::StageReportUndelivered)?;
        Ok(StageReport {
            reference: row.reference().into_owned(),
            title: crate::titles::brief(&row.task),
            phase: row.task.phase(),
            delivery,
        })
    }
}
