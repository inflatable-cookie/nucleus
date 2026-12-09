//! The parent hold is desired state (Spec 070 ruling 92). While a task wants
//! one and its thread is idle, a pass sends it again. Nothing is stored.

use nucleus_core::WaitReason;
use nucleus_hosts::{Binding, HostError, ParentSendError, ParentTurn, T3, T3_RETRY_DELAY};
use nucleus_store::TaskRow;

use crate::{Service, ServiceError, acp, now_ms};

const SHORT_HOLD_MS: u64 = 1_000;
const BACKOFF_BASE_MS: u64 = 3_000;
const BACKOFF_CAP_MS: u64 = 5 * 60_000;

/// What this process knows about the last hold it sent. Losing it on restart
/// costs at most one repeated command, which T3 delivers once.
pub(super) struct ParentHold {
    pub version: i64,
    pub preparing: bool,
    pub prompt: String,
    /// The thread's last run when the hold was sent.
    after_run: Option<String>,
    sent_ms: u64,
    /// No other send before this, unless the hold's own run ends first.
    due_ms: u64,
    attempt: u32,
    /// T3 answered for the command, so another send needs a new one.
    answered: bool,
    failures: u32,
    short_turns: u8,
}

#[cfg(test)]
impl ParentHold {
    /// Move the last send into the past instead of sleeping through its deadline.
    pub(super) fn age(&mut self, ms: u64) {
        self.sent_ms = self.sent_ms.saturating_sub(ms);
        self.due_ms = self.due_ms.saturating_sub(ms);
    }
}

pub(super) struct HoldPlan {
    attempt: u32,
    short_turns: u8,
}

fn backoff(base: u64, count: u32) -> u64 {
    (base << count.saturating_sub(1).min(7)).min(BACKOFF_CAP_MS)
}

/// Decide from the held shell whether to send a hold now.
pub(super) fn plan_hold(
    turn: &ParentTurn,
    last: Option<&ParentHold>,
    now: u64,
) -> Result<Option<HoldPlan>, ServiceError> {
    if turn.busy {
        return Ok(None);
    }
    let Some(last) = last else {
        return Ok((!turn.queued).then_some(HoldPlan {
            attempt: 0,
            short_turns: 0,
        }));
    };
    let new_run = turn.latest_run != last.after_run;
    if new_run && let Some(end) = turn.finished_ms.filter(|&end| end >= last.sent_ms) {
        // A turn that ends at once would otherwise be re-sent on every pass.
        let short_turns = if turn
            .duration_ms
            .is_none_or(|duration| duration >= SHORT_HOLD_MS)
        {
            0
        } else {
            last.short_turns.saturating_add(1)
        };
        if short_turns > 0 {
            let until = end.saturating_add(backoff(BACKOFF_BASE_MS, short_turns.into()));
            let remaining = until.saturating_sub(now);
            if remaining > 0 {
                return Err(ServiceError::ParentHoldBackoff {
                    until: tokio::time::Instant::now()
                        + std::time::Duration::from_millis(remaining),
                });
            }
        }
        return Ok(Some(HoldPlan {
            attempt: 0,
            short_turns,
        }));
    }
    if now < last.due_ms {
        return Err(acp::parent_delivery_retry(
            HostError::Uncertain,
            acp::ms(last.due_ms),
        ));
    }
    Ok(Some(HoldPlan {
        attempt: match (new_run, last.answered) {
            (true, _) => 0,
            (false, true) => last.attempt.saturating_add(1),
            (false, false) => last.attempt,
        },
        short_turns: last.short_turns,
    }))
}

impl Service {
    /// Send one hold. A failed or unconfirmed send is repeated by a later pass.
    pub(super) async fn send_parent_hold(
        &self,
        row: &TaskRow,
        binding: &Binding,
        turn: ParentTurn,
        prompt: &str,
        preparing: bool,
        plan: HoldPlan,
    ) -> Result<(), ServiceError> {
        let id = &row.task.identity().id;
        let after_run = turn.latest_run.clone();
        let write =
            T3::prepare_parent_hold(binding, self.acp_provider(), prompt, turn, plan.attempt);
        {
            // The ACP client asks for the prompt as soon as T3 starts the turn.
            let mut state = self.state.lock().await;
            let failures = state.parent_holds.get(id).map_or(0, |hold| hold.failures);
            let sent_ms = now_ms();
            state.parent_holds.insert(
                id.clone(),
                ParentHold {
                    version: row.version,
                    preparing,
                    prompt: prompt.into(),
                    after_run,
                    sent_ms,
                    due_ms: sent_ms.saturating_add(acp::PARENT_START_TIMEOUT_MS),
                    attempt: plan.attempt,
                    answered: false,
                    failures,
                    short_turns: plan.short_turns,
                },
            );
            if row.task.run().is_none() {
                state.observe_wait(&row.task, Some(WaitReason::Starting))?;
                self.publish(id, row.version);
            } else {
                self.publish_detail(id, row.version);
            }
        }
        let result = self.write_parent(row, write, preparing).await;
        let mut state = self.state.lock().await;
        let Some(hold) = state.parent_holds.get_mut(id) else {
            return Ok(());
        };
        let Err(error) = result else {
            hold.answered = true;
            hold.failures = 0;
            return Ok(());
        };
        hold.failures = hold.failures.saturating_add(1);
        let delay = u64::try_from(T3_RETRY_DELAY.as_millis()).unwrap_or(BACKOFF_CAP_MS);
        hold.due_ms = now_ms().saturating_add(backoff(delay, hold.failures));
        let cause = match error {
            ParentSendError::NotSent(cause) | ParentSendError::Unknown(cause) => cause,
            ParentSendError::Rejected | ParentSendError::InitialMessageRejected => {
                hold.answered = true;
                HostError::ParentHoldRejected
            }
        };
        Err(acp::parent_delivery_retry(cause, acp::ms(hold.due_ms)))
    }
}
