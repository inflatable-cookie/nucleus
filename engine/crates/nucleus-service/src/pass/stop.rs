//! Stop active or stalled runs and apply settled host state.

use nucleus_core::{Action, Host, Observation, Observed, Phase, RunState, WaitReason, decide};
use nucleus_hosts::{ControlDispatch, SendOutcome, StopMode, StopProgress, TaskHost};
use nucleus_store::TaskRow;
use nucleus_work::Checkout;

use super::{DispatchTarget, SendAttempt, current, replay_policy, seen_workspace, superseded};
use crate::{Service, ServiceError, event, now_ms};

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopCause {
    Ordinary,
    PreparingStalled,
}

impl Service {
    pub(crate) async fn stop_stalled_run(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        observation: Observation,
        host: &impl TaskHost,
    ) -> Result<Action, ServiceError> {
        self.stop_run_with_cause(
            row,
            checkout,
            observation,
            host,
            StopCause::PreparingStalled,
        )
        .await
    }

    pub(super) async fn stop_run(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        observation: Observation,
        host: &impl TaskHost,
    ) -> Result<Action, ServiceError> {
        let task = &row.task;
        Box::pin(self.keep_unprepared_child(task)).await?;
        if task.phase().is_terminal()
            && let Some(run) = task.run().filter(|run| run.revoked())
            && self.batch_execution(&task.identity().id).await?.is_some()
        {
            let _fence = self.effect(row).await?;
            if self.host.terminal_shard_run_gone(run, now_ms()).await? {
                return self
                    .apply_stopped_run(row, checkout, observation, current(task, RunState::Gone)?)
                    .await;
            }
        }
        self.stop_run_with_cause(row, checkout, observation, host, StopCause::Ordinary)
            .await
    }

    async fn stop_run_with_cause(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        mut observation: Observation,
        host: &impl TaskHost,
        cause: StopCause,
    ) -> Result<Action, ServiceError> {
        let stopped = if row.task.run().is_some_and(|run| !run.revoked()) {
            let mut task = row.task.clone();
            let audit = match cause {
                StopCause::Ordinary => {
                    task.revoke_run();
                    "run_stopped"
                }
                StopCause::PreparingStalled => {
                    task.revoke_stalled_run();
                    "run_preparing_stalled"
                }
            };
            Some(self.save(row, task, &event(audit)).await?)
        } else {
            None
        };
        let row = stopped.as_ref().unwrap_or(row);
        let task = &row.task;
        let run = task.run().ok_or(ServiceError::Input)?;
        let head = run.launch().review_head.as_ref();
        let mode = match task.phase() {
            Phase::Cancelled => StopMode::Cancel,
            _ => StopMode::Reconcile {
                archive: superseded(head, &observation.forge),
            },
        };
        let stopping = Action::Wait(WaitReason::Stopping);
        let binding = self.project_for(task.identity()).await?.binding(checkout)?;
        let binding = Box::pin(self.accept_unprepared_child(task, binding)).await?;
        let progress = host.stop(run, &binding, now_ms(), mode).await?;
        match progress {
            StopProgress::Waiting => Ok(stopping),
            StopProgress::Write(dispatch) => self.write_stop(row, checkout, host, dispatch).await,
            StopProgress::PreparingStalled(dispatch) => {
                self.write_stalled_stop(row, checkout, host, dispatch).await
            }
            StopProgress::Settled(host) => {
                if mode != StopMode::Cancel
                    && head.is_some()
                    && run.last_send_at_ms().is_some()
                    && !run.rejected_awaiting_archive()
                    && observation.forge == Observed::Unknown
                {
                    return Ok(stopping);
                }
                self.apply_stopped_run(row, checkout, observation, host)
                    .await
            }
            StopProgress::ReplayDue if mode == StopMode::Cancel => Ok(stopping),
            StopProgress::ReplayDue => {
                if head.is_some() {
                    observation.forge = Observed::Known(self.read_forge(task, checkout).await?.0);
                    observation.workspace = seen_workspace(self.observe_checkout(checkout).await)?;
                }
                if replay_policy(head, &observation).is_none() {
                    return Ok(stopping);
                }
                if let Some(wait) = self.launch_wait(task, true).await? {
                    return Ok(Action::Wait(wait));
                }
                let SendAttempt::Sent(sent) = self.send(row, checkout, host).await? else {
                    return Ok(stopping);
                };
                let (sent, outcome, archive) = *sent;
                let run = sent.task.run().ok_or(ServiceError::Input)?;
                let observed = if outcome == SendOutcome::Rejected && !archive {
                    StopProgress::Settled(current(&sent.task, RunState::Rejected)?)
                } else {
                    host.stop(run, &binding, now_ms(), StopMode::Reconcile { archive })
                        .await?
                };
                match observed {
                    StopProgress::Write(dispatch) => {
                        self.write_stop(&sent, checkout, host, dispatch).await
                    }
                    StopProgress::PreparingStalled(dispatch) => {
                        self.write_stalled_stop(&sent, checkout, host, dispatch)
                            .await
                    }
                    StopProgress::Settled(host) => {
                        self.apply_stopped_run(&sent, checkout, observation, host)
                            .await
                    }
                    _ => Ok(stopping),
                }
            }
        }
    }

    async fn apply_stopped_run(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        mut observation: Observation,
        host: Host,
    ) -> Result<Action, ServiceError> {
        let task = &row.task;
        if !task.phase().is_terminal()
            && let Host::Current { instance, state } = &host
            && task
                .run()
                .is_some_and(|run| *instance == run.launch().instance)
            && state.quiescent()
            && let Some(shard) = self.batch_execution(&task.identity().id).await?
            && shard.phase.wave_worker()
        {
            let state = *state;
            observation.host = Observed::Known(host);
            return Box::pin(self.settle_batch_wave(row, &shard, checkout, observation, state))
                .await;
        }
        observation.host = Observed::Known(host);
        let action = decide(task, &observation);
        self.apply(row, &observation, action).await
    }

    async fn write_stalled_stop(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        host: &impl TaskHost,
        dispatch: ControlDispatch,
    ) -> Result<Action, ServiceError> {
        self.write_stop(row, checkout, host, dispatch).await?;
        let id = &row.task.identity().id;
        let mut state = self.state.lock().await;
        if self.lookup(&state, id)?.version == row.version
            && state.observe_wait(&row.task, Some(WaitReason::PreparingStalled))?
        {
            self.title_wake.notify_one();
            self.publish(id, row.version);
            self.publish_batch_progress(&mut state, id)?;
        }
        Ok(Action::Wait(WaitReason::PreparingStalled))
    }

    async fn write_stop(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        host: &impl TaskHost,
        dispatch: ControlDispatch,
    ) -> Result<Action, ServiceError> {
        let id = &row.task.identity().id;
        let declined = |error: &ServiceError| service_log!("{id}: run stop withheld: {error}");
        let _fence = self.effect(row).await.inspect_err(declined)?;
        let target = DispatchTarget::Run {
            frozen: dispatch.binding(),
            checkout,
            launch: false,
        };
        if let Some(_permit) = self
            .dispatch_gate(&row.task, target)
            .await
            .inspect_err(declined)?
        {
            if let Some(payload) = dispatch.request_stop_payload() {
                self.write_request_stop(id, payload.to_string(), dispatch)
                    .await?;
            } else {
                host.write_control(dispatch)
                    .await
                    .inspect_err(|error| service_log!("{id}: run stop failed: {error}"))?;
            }
        }
        Ok(Action::Wait(WaitReason::Stopping))
    }

    async fn write_request_stop(
        &self,
        id: &str,
        detail: String,
        dispatch: ControlDispatch,
    ) -> Result<(), ServiceError> {
        const REFUSED: &str = "run_request_stop_refused";
        let mut intent = event("run_request_stop");
        intent.detail = detail;
        if self
            .state
            .lock()
            .await
            .store
            .claim_task_effect_after(id, &intent, false, Some(REFUSED))?
            .is_none()
        {
            service_log!(
                "{id}: request stop withheld: stop already recorded, awaiting T3 readback"
            );
            return Ok(());
        }
        // Only a proven pre-wire refusal reopens the claim. A subsequent
        // observation of the pending request alone is not proof of non-delivery.
        let outcome = self.host.write_stop(dispatch).await.inspect_err(|error| {
            service_log!("{id}: request stop delivery unconfirmed: {error}");
        })?;
        if let SendOutcome::NotSent(error) = outcome {
            let mut refused = event(REFUSED);
            refused.detail = intent.detail;
            self.state
                .lock()
                .await
                .store
                .record_task_effect(id, &refused)?;
            service_log!("{id}: request stop not sent: {error}");
        }
        Ok(())
    }
}
