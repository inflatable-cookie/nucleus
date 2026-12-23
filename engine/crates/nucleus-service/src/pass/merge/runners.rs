use std::ops::ControlFlow;

use nucleus_core::{Action, Head, RunnerShortage, WaitReason, WorkflowRunRef};
use nucleus_forge::{ForgeError, PullTarget, RerunWrite};
use nucleus_store::{CheckRerunBinding, DispatchMode, RunnerReruns, TaskRow, TellSubmission};

use crate::{
    Service, ServiceError, event,
    pass::{capture_forge, record_forge_failure},
};

fn runner_wait(record: &RunnerReruns, next_retry_ms: Option<u64>, now: u64) -> Action {
    Action::WaitForGitHubRunners {
        attempts: record.attempts,
        next_retry_ms: next_retry_ms.filter(|next| *next < record.expires_ms()),
        exhausted: now >= record.expires_ms(),
        failures: record.failures.clone(),
    }
}

impl Service {
    /// Keep a recorded shortage's deadline running while the checks are pending
    /// or can't be settled.
    pub(in crate::pass) async fn pending_runner_retry(
        &self,
        row: &TaskRow,
        reason: WaitReason,
    ) -> Result<Action, ServiceError> {
        let task = &row.task;
        let pending = Action::Wait(reason);
        let Some(pr) = task.pull_request() else {
            return Ok(pending);
        };
        let binding = CheckRerunBinding {
            pull_url: pr.url.clone(),
            head: pr.head.clone(),
        };
        let record = self
            .state
            .lock()
            .await
            .store
            .runner_reruns(&task.identity().id, &binding)?;
        let Some(record) = record.filter(|record| record.confirmed) else {
            return Ok(pending);
        };
        let now = self.merge_now();
        if now >= record.expires_ms() {
            let _fence = self.effect(row).await?;
            self.notice_runner_exhaustion(row, &pr.head).await?;
        } else if reason == WaitReason::ForgeUnknown {
            return Ok(pending);
        }
        let next = Some(record.next_retry_ms()).filter(|next| *next > now);
        Ok(runner_wait(&record, next, now))
    }

    /// The head's shortage, once GitHub has confirmed one. A record that only
    /// waits for evidence changes nothing for other cancellations.
    pub(super) async fn confirmed_shortage(
        &self,
        row: &TaskRow,
        head: &Head,
    ) -> Result<Option<RunnerReruns>, ServiceError> {
        let task = &row.task;
        let binding = CheckRerunBinding {
            pull_url: task.pull_request().ok_or(ServiceError::Input)?.url.clone(),
            head: head.clone(),
        };
        let state = self.state.lock().await;
        let record = state.store.runner_reruns(&task.identity().id, &binding)?;
        Ok(record.filter(|record| record.confirmed))
    }

    /// Whether a rerun recorded for this head still has no known outcome. Every
    /// recorded send counts, even when its check no longer gates the merge. Only
    /// a later attempt settles it: one in `observed`, or in GitHub's list of runs.
    /// Sending `resend` again adds no other run to those in flight.
    pub(super) async fn rerun_unsettled(
        &self,
        row: &TaskRow,
        target: &PullTarget,
        head: &Head,
        observed: &[WorkflowRunRef],
        resend: Option<WorkflowRunRef>,
    ) -> Result<bool, ServiceError> {
        let task = &row.task;
        let id = &task.identity().id;
        let url = &task.pull_request().ok_or(ServiceError::Input)?.url;
        let shortage = self.confirmed_shortage(row, head).await?;
        let pre_start = self.state.lock().await.store.check_reruns(id, url, head)?;
        let mut sent = shortage
            .map(|record| record.sent().to_vec())
            .unwrap_or_default();
        if let Some(record) = pre_start
            && !resend.is_some_and(|run| record.is_unsettled(run))
        {
            sent.extend(record.unsettled());
        }
        sent.retain(|sent| {
            !observed
                .iter()
                .any(|run| run.run_id == sent.run_id && run.run_attempt > sent.run_attempt)
        });
        if sent.is_empty() {
            return Ok(false);
        }
        if sent.iter().any(|sent| observed.contains(sent)) {
            return Ok(true);
        }
        let settled = capture_forge(self, self.forge.reruns_settled(target, head, &sent).await);
        Ok(!settled.unwrap_or(false))
    }

    /// Rerun or keep waiting. A due rerun waits while another one on this head
    /// has no known outcome. `observed` holds every cancelled run this pass saw.
    /// Breaks with the failed checks the worker must see.
    pub(super) async fn retry_runner_shortage(
        &self,
        row: &TaskRow,
        target: &PullTarget,
        head: &Head,
        shortage: &RunnerShortage,
        runs: &[WorkflowRunRef],
        observed: &[WorkflowRunRef],
    ) -> Result<ControlFlow<Vec<String>, Action>, ServiceError> {
        let task = &row.task;
        let id = &task.identity().id;
        let url = &task.pull_request().ok_or(ServiceError::Input)?.url;
        let binding = CheckRerunBinding {
            pull_url: url.clone(),
            head: head.clone(),
        };
        let now = self.merge_now();
        let mut record = self
            .state
            .lock()
            .await
            .store
            .observe_runner_reruns(id, &binding, shortage, now)?;
        if !record.worker_checks.is_empty() {
            return Ok(ControlFlow::Break(record.worker_checks));
        }
        if !record.confirmed {
            // No shortage is established, so there is only evidence to read again.
            return Ok(ControlFlow::Continue(Action::Wait(
                WaitReason::ForgeUnknown,
            )));
        }
        let wait = |record: &RunnerReruns, next, now| {
            Ok(ControlFlow::Continue(runner_wait(record, next, now)))
        };
        if now >= record.expires_ms() {
            self.notice_runner_exhaustion(row, head).await?;
            return wait(&record, None, now);
        }
        // A run already rerun at this attempt has no outcome yet, so the others
        // wait for it. Then the one rerun least goes first.
        let run = runs
            .iter()
            .copied()
            .min_by_key(|run| (run.run_attempt, run.run_id))
            .filter(|_| runs.iter().all(|run| record.can_target(*run)));
        let next = run.map(|_| record.next_retry_ms());
        let Some(run) = run.filter(|_| !shortage.checks_pending && record.next_retry_ms() <= now)
        else {
            return wait(&record, next.filter(|next| *next > now), now);
        };
        if self
            .rerun_unsettled(row, target, head, observed, None)
            .await?
        {
            return wait(&record, None, now);
        }
        if self.dispatch_mode().await == DispatchMode::Stopped {
            return wait(&record, None, now);
        }
        let _operation = self
            .volume
            .background
            .start("rerunning GitHub jobs waiting for a runner");
        let mut claim = Ok(None);
        let slot = &mut claim;
        let write = self
            .forge
            .rerun_runner_shortage(target, head, run.run_id, &[run], || async {
                *slot = async {
                    let mut state = self.state.lock().await;
                    if state.dispatch_mode() == DispatchMode::Stopped {
                        return Ok(None);
                    }
                    self.storage.database().verify()?;
                    state
                        .store
                        .claim_runner_rerun(id, &binding, run, self.merge_now())
                        .map_err(ServiceError::from)
                }
                .await;
                matches!(slot, Ok(Some(_)))
            })
            .await;
        let now = self.merge_now();
        if let Some(claimed) = claim? {
            if matches!(
                write,
                RerunWrite::Refused { .. } | RerunWrite::Deferred { .. }
            ) {
                self.state
                    .lock()
                    .await
                    .store
                    .refuse_runner_rerun(id, &claimed, now)?;
            }
            record = claimed;
        }
        if let RerunWrite::Deferred { until } = write {
            record_forge_failure(self, &ForgeError::Deferred { until });
        }
        let next = Some(record.next_retry_ms()).filter(|next| *next > now);
        wait(&record, next, now)
    }

    async fn notice_runner_exhaustion(
        &self,
        row: &TaskRow,
        head: &Head,
    ) -> Result<(), ServiceError> {
        let mut state = self.state.lock().await;
        let identity = row.task.identity();
        let (project, _, _) = state
            .settings
            .project_for_task(identity)
            .ok_or(ServiceError::Project)?;
        let project = project.to_owned();
        let key = format!("runner-shortage-{}-{head}", identity.id);
        let notice = format!(
            "{} is still Merging. Its GitHub checks never got a runner within the 24-hour retry window for head {head}.",
            row.reference(),
        );
        let direct = identity
            .origin_thread
            .as_deref()
            .filter(|origin| !crate::web::mcp_tokens::is_mcp_actor(origin));
        if state.store.queue_internal_tell(
            &project,
            &TellSubmission {
                key: &key,
                sender: "",
                direct,
                reply_to: None,
                from_project: &project,
                text: &notice,
                recorded_at: event("runner_reruns_exhausted").at,
                no_live_planners: &[],
            },
        )? {
            self.tell_wake.notify_one();
        }
        Ok(())
    }
}
