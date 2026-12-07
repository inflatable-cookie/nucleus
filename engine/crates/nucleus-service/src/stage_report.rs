use nucleus_core::{Head, Phase, ReportDelivery, Task};
use serde::Serialize;

use crate::{Service, ServiceError};

/// The delivered report of an earlier stage in the caller's lane sequence.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageReport {
    reference: String,
    title: String,
    phase: Phase,
    delivery: StageDelivery,
}

/// What a stage delivered. A report-only stage delivers findings. An ordinary
/// work stage delivers its pull request and the worker's latest summary.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StageDelivery {
    Report(ReportDelivery),
    Work {
        url: String,
        head: Head,
        summary: Option<String>,
    },
}

/// Whether a stage has delivered something that a later stage may read.
pub(crate) fn has_delivery(task: &Task) -> bool {
    match task.report_task() {
        Some(report) => report.delivery.is_some(),
        None => task.pull_request().is_some(),
    }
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
        let delivery = if let Some(report) = row.task.report_task() {
            StageDelivery::Report(
                report
                    .delivery
                    .clone()
                    .ok_or(ServiceError::StageReportUndelivered)?,
            )
        } else {
            let pr = row
                .task
                .pull_request()
                .ok_or(ServiceError::StageReportUndelivered)?;
            StageDelivery::Work {
                url: pr.url.clone(),
                head: pr.head.clone(),
                summary: state.store.last_worker_summary(&id)?,
            }
        };
        Ok(StageReport {
            reference: row.reference().into_owned(),
            title: crate::titles::brief(&row.task),
            phase: row.task.phase(),
            delivery,
        })
    }
}

#[cfg(test)]
mod tests {
    use nucleus_core::{Entry, Identity, PullRequest};

    use super::*;

    fn identity(id: &str) -> Identity {
        Identity {
            id: id.into(),
            reference: id.into(),
            repository: "example/fixture".into(),
            base: "main".into(),
            entry: Entry::Brief,
            origin_thread: None,
        }
    }

    #[test]
    fn ordinary_work_with_a_pull_request_has_a_delivery() {
        let head: Head = "a".repeat(40).parse().unwrap();
        let pr = PullRequest {
            url: "https://github.com/example/fixture/pull/1".into(),
            head,
        };
        let work = Task::new(identity("work"), "# Work".into(), Some(pr));
        let queued = Task::new(identity("queued"), "# Queued".into(), None);
        let report = Task::new_report_only(
            identity("report"),
            "# Report".into(),
            "project".into(),
            None,
        );

        assert!(has_delivery(&work));
        assert!(!has_delivery(&queued));
        assert!(!has_delivery(&report));
    }
}
