use nucleus_core::{Head, Phase, ReportDelivery, Task, WorkReport};
use serde::Serialize;

use crate::{Service, ServiceError, State};

struct ReportScope {
    earlier: Vec<(String, i64)>,
    prerequisites: Vec<String>,
}

impl ReportScope {
    fn read(state: &State, task_id: &str) -> Result<Self, ServiceError> {
        Ok(Self {
            earlier: state
                .store
                .earlier_phase_tasks(task_id)?
                .into_iter()
                .map(|task| (task.task_id, task.position))
                .collect(),
            prerequisites: state.store.dependencies(task_id)?.before_dispatch,
        })
    }

    fn contains(&self, id: &str) -> bool {
        self.earlier.iter().any(|(task, _)| task == id)
            || self.prerequisites.iter().any(|task| task == id)
    }
}

/// The delivered report of an earlier phase or prerequisite of the caller.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageReport {
    reference: String,
    title: String,
    phase: Phase,
    delivery: StageDelivery,
}

/// What a task delivered. A report-only task delivers findings. An ordinary task
/// delivers its worker's work report: pull request and summary.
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

/// The delivered report of a task, read from its report or its latest work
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
    pub(crate) fn readable_predecessors(
        &self,
        state: &State,
        task: &Task,
    ) -> Result<Vec<String>, ServiceError> {
        let scope = ReportScope::read(state, &task.identity().id)?;
        let mut references = Vec::new();
        let mut group = None;
        for (id, position) in &scope.earlier {
            if group != Some(*position) {
                // Stop at the first phase with a delivered report.
                if !references.is_empty() {
                    break;
                }
                group = Some(*position);
            }
            if let Some(reference) = self.readable_reference(state, task, &scope, id)? {
                references.push(reference);
            }
        }
        for id in &scope.prerequisites {
            if let Some(reference) = self.readable_reference(state, task, &scope, id)?
                && !references.contains(&reference)
            {
                references.push(reference);
            }
        }
        Ok(references)
    }

    fn readable_reference(
        &self,
        state: &State,
        caller: &Task,
        scope: &ReportScope,
        id: &str,
    ) -> Result<Option<String>, ServiceError> {
        let row = self.lookup(state, id)?;
        let reference = row.reference().into_owned();
        let resolved =
            self.resolve_watch_reference(state, &reference, Some(&caller.identity().repository));
        if resolved.as_deref().ok() != Some(id)
            || !scope.contains(id)
            || delivered(state, &row.task)?.is_none()
        {
            return Ok(None);
        }
        Ok(Some(reference))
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
        // An unknown reference and one outside the caller's scope read the same way.
        let id = self
            .resolve_watch_reference(&state, selector, Some(default_repo))
            .map_err(|_| ServiceError::StageReportScope)?;
        let scope = ReportScope::read(&state, task_id)?;
        if !scope.contains(&id) {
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
