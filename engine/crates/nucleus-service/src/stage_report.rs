use nucleus_core::{Head, Phase, ReportDelivery, Task, WorkReport};
use serde::Serialize;

use crate::{Service, ServiceError, State};

/// The delivered report of an earlier phase or prerequisite of the caller.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageReport {
    reference: String,
    title: String,
    phase: Phase,
    delivery: StageDelivery,
}

/// What a stage delivered. A report-only stage delivers findings. An ordinary
/// work stage delivers its worker's work report: pull request and summary.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StageDelivery {
    Report(ReportDelivery),
    /// `head` is the commit the worker reported. It is null for a report recorded
    /// before reported heads were kept. An observed pull request head is never
    /// presented here.
    Work {
        url: String,
        head: Option<Head>,
        summary: Option<String>,
    },
}

/// The delivered report of a stage, read from its report or its latest work
/// report in history. A pull request is not needed.
fn delivered(state: &State, task: &Task) -> Result<Option<StageDelivery>, ServiceError> {
    if let Some(report) = task.report_task() {
        return Ok(report.delivery.clone().map(StageDelivery::Report));
    }
    let id = &task.identity().id;
    // The latest whole work report wins. A malformed record is treated as
    // undelivered, because this engine wrote it and a refusal is safer than a guess.
    if let Some(text) = state.store.last_work_report(id)? {
        let work = serde_json::from_str::<WorkReport>(&text).ok();
        return Ok(work.map(|work| StageDelivery::Work {
            url: work.pull_request.url,
            head: Some(work.pull_request.head),
            summary: work.summary,
        }));
    }
    // A report recorded before whole work reports were kept has its reported URL and
    // summary in history, but no reported head. Its observed pull request is not
    // evidence of the reported head, so the head stays unknown.
    Ok(state
        .store
        .last_work_outcome(id)?
        .map(|(url, summary)| StageDelivery::Work {
            url,
            head: None,
            summary,
        }))
}

impl Service {
    /// Delivered tasks in the nearest earlier phase and delivered prerequisites.
    /// The role prompt names these for `stage-report`.
    pub(crate) fn predecessor_references(
        &self,
        state: &State,
        task: &Task,
    ) -> Result<Vec<String>, ServiceError> {
        let earlier = state.store.earlier_phase_tasks(&task.identity().id)?;
        let mut references = Vec::new();
        let mut group = None;
        for phase_task in &earlier {
            if group != Some(phase_task.position) {
                // Stop at the first phase with a delivered report.
                if !references.is_empty() {
                    break;
                }
                group = Some(phase_task.position);
            }
            let predecessor = self.lookup(state, &phase_task.task_id)?;
            if delivered(state, &predecessor.task)?.is_some() {
                references.push(predecessor.reference().into_owned());
            }
        }
        for id in state
            .store
            .dependencies(&task.identity().id)?
            .before_dispatch
        {
            let prerequisite = self.lookup(state, &id)?;
            let reference = prerequisite.reference().into_owned();
            if !references.contains(&reference) && delivered(state, &prerequisite.task)?.is_some() {
                references.push(reference);
            }
        }
        Ok(references)
    }

    /// Read a delivered report from an earlier phase or a recorded prerequisite.
    /// The run ticket authenticates the read and grants nothing else.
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
        let earlier = state.store.earlier_phase_tasks(task_id)?;
        let dependencies = state.store.dependencies(task_id)?;
        if !earlier.iter().any(|phase_task| phase_task.task_id == id)
            && !dependencies.before_dispatch.contains(&id)
        {
            return Err(ServiceError::StageReportScope);
        }
        let row = self.lookup(&state, &id)?;
        let delivery = delivered(&state, &row.task)?.ok_or(ServiceError::StageReportUndelivered)?;
        Ok(StageReport {
            reference: row.reference().into_owned(),
            title: crate::titles::brief(&row.task),
            phase: row.task.phase(),
            delivery,
        })
    }
}
