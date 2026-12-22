//! Reconcile native visibility independently of dispatch and API reads.

use std::{future::Future, sync::Arc, time::Duration};

use nucleus_core::{Role, Task, WaitReason};
use nucleus_hosts::{
    DeliverySnooze, HostError, NoticeDispatch, NoticeOutcome, ParentSendError, RowChange,
    RowChildren, RowVisibility, SendOutcome, SnoozeRestoration, SnoozeUpdate,
};
use nucleus_store::{RowSnooze, SnoozeOutcome, TaskRow};

use crate::{
    Service, ServiceError, State, diagnostics::OwnedStateGuard, now_ms, pass::DispatchTarget,
};

const HORIZON_MS: u64 = 48 * 60 * 60 * 1_000;
const RENEW_BEFORE_MS: u64 = HORIZON_MS / 2;
const RECHECK_MS: u64 = 15_000;

#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Idle(Option<u64>),
    Forget,
    Record(RowSnooze),
    Write(RowChange, RowSnooze),
}

fn plan_row(
    visible: bool,
    visibility: RowVisibility,
    receipt: Option<RowSnooze>,
    now: u64,
    message_at: Option<u64>,
) -> Plan {
    if visibility.settled {
        return Plan::Idle(None);
    }
    let shown = visibility.snoozed_until_ms;
    let cleared = receipt.as_ref().is_some_and(|prior| {
        // A later message clears the snooze even when the shell missed its horizon.
        clear_observed(prior, shown)
            || shown.is_none()
                && message_at
                    .is_some_and(|at| at > prior.until_ms.saturating_sub(HORIZON_MS) && at <= now)
    });
    if cleared && visible {
        return Plan::Forget;
    }
    let mut receipt = receipt.filter(|_| !cleared);
    if let Some(receipt) = receipt.as_mut()
        && confirm_snooze(receipt, shown)
        && !visible
    {
        return Plan::Record(receipt.clone());
    }
    if visible {
        let Some(mut receipt) = receipt else {
            return Plan::Idle(None);
        };
        if receipt.owns(shown)
            && let Some(until) = shown
        {
            if receipt.ended && receipt.clear_attempted_for == Some(until) {
                return Plan::Idle(None);
            }
            receipt.ended = false;
            receipt.clear_attempted_for = Some(until);
            return Plan::Write(RowChange::Unsnooze, receipt);
        }
        if receipt.outcome == SnoozeOutcome::Unknown && receipt.until_ms > now {
            if receipt.ended {
                return Plan::Idle(Some(receipt.until_ms));
            }
            receipt.ended = true;
            return Plan::Record(receipt);
        }
        return Plan::Forget;
    }
    let snoozed = shown.filter(|&until| until > now);
    let owned = receipt.as_ref().filter(|receipt| receipt.owns(shown));
    if let Some(until) = snoozed
        && owned.is_none()
    {
        return Plan::Idle(Some(until));
    }
    if let Some(prior) = &receipt {
        if prior.outcome == SnoozeOutcome::Refused && !prior.ended {
            return Plan::Idle(None);
        }
        if prior.outcome == SnoozeOutcome::Unknown && !prior.ended {
            return Plan::Idle(None);
        }
        if let Some(until) = snoozed
            && prior.clear_attempted_for == Some(until)
        {
            return Plan::Idle(Some(until));
        }
        if let Some(until) = snoozed
            && until.saturating_sub(now) >= RENEW_BEFORE_MS
        {
            return Plan::Idle(Some(until - RENEW_BEFORE_MS + 1));
        }
    }
    let until = now + HORIZON_MS;
    let episode = receipt
        .as_ref()
        .filter(|prior| !prior.ended)
        .map_or(now, |prior| prior.episode);
    Plan::Write(
        RowChange::SnoozeUntil(until),
        RowSnooze {
            episode,
            until_ms: until,
            previous_until_ms: owned.and(snoozed),
            outcome: SnoozeOutcome::Unknown,
            clear_attempted_for: None,
            ended: false,
        },
    )
}

fn clear_observed(receipt: &RowSnooze, shown: Option<u64>) -> bool {
    receipt.clear_attempted_for.is_some()
        && receipt.clear_attempted_for != shown
        && receipt.outcome != SnoozeOutcome::Unknown
}

fn confirm_snooze(receipt: &mut RowSnooze, shown: Option<u64>) -> bool {
    if receipt.outcome != SnoozeOutcome::Unknown || shown != Some(receipt.until_ms) {
        return false;
    }
    receipt.outcome = SnoozeOutcome::Observed;
    receipt.previous_until_ms = None;
    true
}

type HeldState = Arc<std::sync::Mutex<Option<OwnedStateGuard>>>;

/// The longest a send waits for the state. It holds the host's one in-flight
/// call meanwhile, so a stuck state holder must not keep that call forever.
const SEND_STATE_WAIT: Duration = Duration::from_secs(10);

/// The state held for one send check. Dropping it releases the state, whether
/// or not the check recorded anything.
pub(super) struct StateLease(HeldState);

impl Drop for StateLease {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

pub(super) struct DeliverySnoozeJournal<'a> {
    service: &'a Service,
    held: HeldState,
    task: Option<&'a str>,
    settlement: Option<SnoozeUpdate>,
    woke_owned: bool,
}

impl DeliverySnoozeJournal<'_> {
    /// Wait for the state the send check needs. The check can't wait itself, and
    /// refusing a send while another caller held the state stalled the handoff.
    #[track_caller]
    pub(super) fn ready(&self) -> impl Future<Output = StateLease> + Send + use<> {
        let (state, held) = (self.service.state.lock_owned(), Arc::clone(&self.held));
        async move {
            // Past the wait, a check that needs the state finds none and the send
            // is not made. A check with nothing to record never asks for it.
            let state = tokio::time::timeout(SEND_STATE_WAIT, state).await.ok();
            *held
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = state;
            StateLease(held)
        }
    }

    pub(super) fn record(&mut self, update: SnoozeUpdate) -> Result<(), HostError> {
        self.authorize(Some(update), |_| Ok(()))
    }

    pub(super) fn authorize(
        &mut self,
        update: Option<SnoozeUpdate>,
        check: impl FnOnce(&State) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if matches!(
            update,
            Some(SnoozeUpdate::Accepted(..) | SnoozeUpdate::Discard(..))
        ) {
            self.settlement = update;
            return Ok(());
        }
        let state = self
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or(HostError::Uncertain)?;
        check(&state)?;
        let Some(SnoozeUpdate::Record(command, intent)) = update else {
            return Ok(());
        };
        let save = || -> Result<bool, nucleus_store::StoreError> {
            let store = &state.store;
            let owner = store.task_with_title_thread(&intent.thread)?;
            if let Some(task) = owner.as_deref().or(self.task)
                && let Some(mut receipt) = store.row_snooze(task, &intent.thread)?
                && receipt.owns(Some(intent.until_ms))
            {
                if confirm_snooze(&mut receipt, Some(intent.until_ms)) {
                    store.save_row_snooze(task, &intent.thread, &receipt)?;
                }
                return Ok(true);
            }
            store.record_delivery_snooze(
                &command,
                &intent.thread,
                &intent,
                intent.until_ms,
                now_ms(),
            )?;
            Ok(false)
        };
        let woke_owned = save().map_err(|error| {
            service_log!("operator snooze: {error}");
            HostError::Uncertain
        })?;
        self.woke_owned |= woke_owned;
        Ok(())
    }

    pub(super) async fn settle(self) {
        let Some(settlement) = self.settlement else {
            // An uncertain send can still be reconciled from the normal thread reads.
            self.service.title_wake.notify_one();
            return;
        };
        let state = self.service.state.lock().await;
        let result = match settlement {
            SnoozeUpdate::Accepted(command, sequence) => state
                .store
                .accept_delivery_snooze(&command, sequence)
                .map(|changed| changed || self.woke_owned),
            SnoozeUpdate::Discard(command) => state
                .store
                .finish_delivery_snooze(&command, None)
                .map(|()| true),
            SnoozeUpdate::Record(..) => return,
        };
        match result {
            Ok(true) => self.service.title_wake.notify_one(),
            Ok(false) => {}
            Err(error) => service_log!("operator snooze receipt: {error}"),
        }
    }
}

impl Service {
    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "tests advance the clock per service")
    )]
    pub(super) fn visibility_now(&self) -> u64 {
        #[cfg(test)]
        {
            let time = self
                .visibility_time
                .load(std::sync::atomic::Ordering::Relaxed);
            if time != 0 {
                return time;
            }
        }
        now_ms()
    }

    pub(super) fn role_children(&self, parent: &str, task: &Task) -> (RowChildren, u64) {
        self.host.row_children(parent, &visibility_roles(task))
    }

    pub(super) fn working_row_count(&self, state: &State) -> Result<usize, ServiceError> {
        let now = self.visibility_now();
        let rows = state.store.active_title_threads()?;
        Ok(rows
            .into_iter()
            .filter(|(parent, roles)| {
                let Some(visibility) = self.host.row_visibility_hint(parent) else {
                    return false;
                };
                if visibility.settled
                    || visibility.snoozed_until_ms.is_some_and(|until| until > now)
                {
                    return false;
                }
                let roles = roles.iter().map(String::as_str).collect::<Vec<_>>();
                self.host.row_children(parent, &roles).0 == RowChildren::Active
            })
            .count())
    }

    pub(super) fn delivery_snooze_journal<'a>(
        &'a self,
        task: Option<&'a str>,
    ) -> DeliverySnoozeJournal<'a> {
        DeliverySnoozeJournal {
            service: self,
            held: HeldState::default(),
            task,
            settlement: None,
            woke_owned: false,
        }
    }

    pub(super) async fn send_notice_preserving_snooze(
        &self,
        task: Option<&str>,
        dispatch: NoticeDispatch,
    ) -> Result<NoticeOutcome, HostError> {
        let mut journal = self.delivery_snooze_journal(task);
        let result = self
            .host
            .send_notice(dispatch, journal.ready(), |update| journal.record(update))
            .await;
        journal.settle().await;
        result
    }

    pub(super) async fn reconcile_task_rows(
        &self,
        provider: &str,
        threads: &[String],
    ) -> Result<Option<Duration>, ServiceError> {
        let mut next = Box::pin(self.reconcile_delivery_snoozes()).await?;
        for thread in threads {
            let id = self
                .state
                .lock()
                .await
                .store
                .task_with_title_thread(thread)?;
            let Some(id) = id else { continue };
            let due = match Box::pin(self.reconcile_task_row(&id, provider, thread)).await {
                Ok(due) => due,
                Err(error) => {
                    service_log!("{thread}: {error}");
                    Some(self.visibility_now() + RECHECK_MS)
                }
            };
            next = earliest(next, due);
        }
        Ok(next
            .map(|deadline| Duration::from_millis(deadline.saturating_sub(self.visibility_now()))))
    }

    async fn reconcile_delivery_snoozes(&self) -> Result<Option<u64>, ServiceError> {
        let now = self.visibility_now();
        let due = self.state.lock().await.store.due_delivery_snoozes(now)?;
        for record in due {
            let result = if record.until_ms <= now {
                Ok(SnoozeRestoration::Complete)
            } else {
                let intent: DeliverySnooze = serde_json::from_str(&record.intent)
                    .map_err(nucleus_store::StoreError::from)?;
                self.host
                    .restore_delivery_snooze(&intent, record.attempt, || {
                        self.state.try_lock().is_ok_and(|state| {
                            state
                                .store
                                .delivery_snooze_is_due(&record, now)
                                .unwrap_or_else(|error| {
                                    service_log!("operator snooze restoration: {error}");
                                    false
                                })
                        })
                    })
                    .await
            };
            let state = self.state.lock().await;
            if !state.store.delivery_snooze_is_due(&record, now)? {
                continue;
            }
            let due = (self.visibility_now() + RECHECK_MS).min(record.until_ms);
            let retry = match result {
                Ok(SnoozeRestoration::Complete) => None,
                Ok(SnoozeRestoration::Pending) => Some(record.attempt),
                Ok(SnoozeRestoration::Rejected) => Some(record.attempt.saturating_add(1)),
                Ok(SnoozeRestoration::Written(sequence)) => {
                    state
                        .store
                        .note_snooze_restoration(&record.command, sequence, due)?;
                    continue;
                }
                Err(error) => {
                    service_log!("operator snooze restoration: {error}");
                    Some(record.attempt)
                }
            };
            state
                .store
                .finish_delivery_snooze(&record.command, retry.map(|attempt| (attempt, due)))?;
        }
        let next = self.state.lock().await.store.next_delivery_snooze()?;
        Ok(next.map(|due| due.max(self.visibility_now())))
    }

    fn row_plan(
        &self,
        state: &mut State,
        row: &TaskRow,
        thread: &str,
        visibility: RowVisibility,
        prior: Option<RowSnooze>,
    ) -> Result<(Plan, u64), ServiceError> {
        let (activity, ended) = self.role_children(thread, &row.task);
        let question = row_question(state, &row.task)?;
        if self.desire_title(state, &row.task, row.number) {
            self.publish_detail(&row.task.identity().id, row.version);
        }
        if activity == RowChildren::Unknown && !question {
            return Ok((Plan::Idle(None), ended));
        }
        let visible = question || activity == RowChildren::Active;
        Ok((
            plan_row(
                visible,
                visibility,
                prior,
                self.visibility_now(),
                self.host.row_message_at(thread),
            ),
            ended,
        ))
    }

    async fn reconcile_task_row(
        &self,
        id: &str,
        provider: &str,
        thread: &str,
    ) -> Result<Option<u64>, ServiceError> {
        let now = self.visibility_now();
        let retry = Some(now + RECHECK_MS);
        let Ok(_fence) = self.task_fence(id).await.try_lock_owned() else {
            return Ok(retry);
        };
        let Some(visibility) = self.host.row_visibility_hint(thread) else {
            return Ok(None);
        };
        let (row, prior, plan, ended) = {
            let mut state = self.state.lock().await;
            let row = self.lookup(&state, id)?;
            if row.task.phase().is_terminal() {
                drop(state);
                return self.reconcile_terminal_row(&row, retry).await;
            }
            if state.store.delivery_snooze_pending(thread)? {
                return Ok(None);
            }
            let prior = state.store.row_snooze(id, thread)?;
            let (plan, ended) =
                self.row_plan(&mut state, &row, thread, visibility, prior.clone())?;
            (row, prior, plan, ended)
        };
        if let Plan::Idle(next) = plan {
            return Ok(next);
        }
        let task = &row.task;
        let identity = task.identity();
        let route = self.project_for(identity).await?;
        let work = self.worktrees();
        let checkout = self
            .task_checkout(&work, &route.checkout, &identity.repository, id)
            .await?;
        let binding = route.binding(&checkout)?;
        let Some(target) = route
            .checkout
            .to_str()
            .and_then(|root| self.host.title_target(&binding, provider, root))
            .filter(|target| target.thread() == thread)
        else {
            return Ok(retry);
        };
        if target.visibility()? != visibility {
            return Ok(retry);
        }
        let destination = DispatchTarget::Presentation {
            frozen: &binding,
            checkout: &checkout,
        };
        let Some(_permit) = self.dispatch_gate(task, destination).await? else {
            return Ok(retry);
        };
        let (change, receipt) = match plan {
            Plan::Write(change, receipt) => (change, receipt),
            Plan::Record(receipt) => {
                self.restore_row_snooze(id, thread, Some(&receipt)).await?;
                return Ok(retry);
            }
            Plan::Forget => {
                self.restore_row_snooze(id, thread, None).await?;
                return Ok(None);
            }
            Plan::Idle(next) => return Ok(next),
        };
        {
            let state = self.state.lock().await;
            if matches!(change, RowChange::SnoozeUntil(_)) && row_question(&state, task)? {
                return Ok(retry);
            }
            state.store.save_row_snooze(id, thread, &receipt)?;
        }
        let command = snooze_command(id, thread, change, &receipt);
        let result = self
            .host
            .write_row_visibility(
                &binding,
                &command,
                change,
                &target,
                (&visibility_roles(task), ended),
            )
            .await;
        let outcome = match result {
            Err(ParentSendError::NotSent(error)) => {
                self.restore_row_snooze(id, thread, prior.as_ref()).await?;
                return if matches!(error, nucleus_hosts::HostError::RowChildBusy) {
                    Ok(retry)
                } else {
                    Err(error.into())
                };
            }
            result => result.map_err(nucleus_hosts::HostError::from)?,
        };
        self.finish_visibility_write(id, thread, change, outcome, receipt)
            .await?;
        Ok(retry.filter(|_| change != RowChange::Unsnooze))
    }

    async fn reconcile_terminal_row(
        &self,
        row: &TaskRow,
        retry: Option<u64>,
    ) -> Result<Option<u64>, ServiceError> {
        let task = &row.task;
        if task.run().is_some() || task.hold().is_some() {
            return Ok(None);
        }
        {
            let state = self.state.lock().await;
            if state.retired_with_project(task)?
                || state.dispatch_mode() != nucleus_store::DispatchMode::Running
            {
                return Ok(None);
            }
        }
        let _projects = self.project_writes.read().await;
        let route = self.project_for(task.identity()).await?;
        let legacy_parent = self
            .legacy_batch_parent_binding(task, &route.host_project)
            .await?;
        match self
            .prepare_terminal_archive(task, &route, legacy_parent.as_ref())
            .await
        {
            Ok(nucleus_hosts::DoneArchive::Finished)
            | Err(ServiceError::Host(HostError::Binding(_))) => Ok(None),
            Ok(nucleus_hosts::DoneArchive::Wait(_)) => Ok(retry),
            Ok(nucleus_hosts::DoneArchive::Write(write)) => {
                let running = || {
                    self.state.try_lock().is_ok_and(|state| {
                        state.dispatch_mode() == nucleus_store::DispatchMode::Running
                    })
                };
                self.host.write_archive(write, running).await?;
                Ok(retry)
            }
            Err(error) => Err(error),
        }
    }

    async fn finish_visibility_write(
        &self,
        id: &str,
        thread: &str,
        change: RowChange,
        outcome: SendOutcome,
        mut receipt: RowSnooze,
    ) -> Result<(), ServiceError> {
        if change == RowChange::Unsnooze {
            // The command has settled. Its old horizon is still ours until shell readback changes.
            receipt.ended = true;
            self.restore_row_snooze(id, thread, Some(&receipt)).await?;
        } else if outcome == SendOutcome::Rejected {
            receipt.outcome = SnoozeOutcome::Refused;
            self.restore_row_snooze(id, thread, Some(&receipt)).await?;
        }
        Ok(())
    }

    async fn restore_row_snooze(
        &self,
        id: &str,
        thread: &str,
        prior: Option<&RowSnooze>,
    ) -> Result<(), ServiceError> {
        let state = self.state.lock().await;
        match prior {
            Some(prior) => state.store.save_row_snooze(id, thread, prior)?,
            None => state.store.forget_row_snooze(id)?,
        }
        Ok(())
    }
}

pub(super) fn visibility_roles(task: &Task) -> Vec<&str> {
    [Role::Worker, Role::Reviewer]
        .into_iter()
        .filter_map(|role| task.threads().get(role))
        .chain(
            task.run()
                .filter(|run| run.last_send_at_ms().is_some())
                .map(|run| run.launch().thread.as_str()),
        )
        .collect()
}

fn row_question(state: &State, task: &Task) -> Result<bool, ServiceError> {
    Ok(
        (task.operator_decline().is_none() && task.operator_question().is_some())
            || matches!(
                state.wait_reason(&task.identity().id),
                Some(WaitReason::Permission | WaitReason::Input)
            )
            || state.has_open_usage_decision(task)?,
    )
}

fn earliest(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    left.into_iter().chain(right).min()
}

fn snooze_command(id: &str, thread: &str, change: RowChange, receipt: &RowSnooze) -> String {
    let (action, until) = if matches!(change, RowChange::Unsnooze) {
        (
            "unsnooze",
            receipt.clear_attempted_for.unwrap_or(receipt.until_ms),
        )
    } else {
        ("snooze", receipt.until_ms)
    };
    format!("task-{id}-{thread}-{action}-{}-{until}", receipt.episode)
}

#[cfg(test)]
mod tests;
