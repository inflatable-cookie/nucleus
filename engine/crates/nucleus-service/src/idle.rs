//! Measure the stretches between role turns, by what each waited on.

use std::collections::{BTreeMap, BTreeSet};

use nucleus_core::{RunState, Task, WaitReason};
use nucleus_hosts::RowChildren;
use nucleus_store::{IdleSegment, StoreError};
use serde::Serialize;

use crate::{ControllerScope, Service, ServiceError, State, now_ms, occupied_slot};

/// What a task waits on while no role works, or nothing while one does.
fn idle_cause(
    task: &Task,
    wait: Option<WaitReason>,
    parent_delivery: bool,
    turn: RowChildren,
) -> Option<String> {
    if task.phase().is_terminal() {
        return None;
    }
    let run = task.run().filter(|run| !run.revoked());
    let label = |reason: WaitReason| match serde_json::to_value(reason) {
        Ok(serde_json::Value::String(label)) => Some(label),
        _ => None,
    };
    if run.is_some_and(|run| run.report().is_none() && run.last_send_at_ms().is_some()) {
        // The turn is still the role's, unless T3 shows it stopped for someone.
        return match wait? {
            reason @ (WaitReason::IdleWithoutTerminalRun
            | WaitReason::Permission
            | WaitReason::UsagePermission
            | WaitReason::Input) => label(reason),
            _ => None,
        };
    }
    if parent_delivery {
        return Some("parent_delivery".into());
    }
    match wait {
        wait if settling_wait(wait) && run.is_some_and(|run| run.report().is_some()) => Some(
            match turn {
                RowChildren::Active => "turn_settling_running",
                RowChildren::Quiet => "turn_settling_ended",
                RowChildren::Unknown => "turn_settling_unknown",
            }
            .into(),
        ),
        None | Some(WaitReason::Running) => Some("engine_step".into()),
        Some(reason) => label(reason),
    }
}

pub(super) const fn settling_wait(wait: Option<WaitReason>) -> bool {
    matches!(
        wait,
        None | Some(WaitReason::Running | WaitReason::Starting | WaitReason::HostUnknown)
    )
}

impl Service {
    pub(super) fn observe_committed_idle(
        &self,
        state: &State,
        prior: &Task,
        task: &Task,
    ) -> RowChildren {
        let id = &task.identity().id;
        let newly_reported = prior.run().and_then(nucleus_core::Run::report).is_none()
            && task.run().and_then(nucleus_core::Run::report).is_some();
        // A wait from the previous pass describes the role before its report.
        let wait = if newly_reported {
            None
        } else {
            state.wait_reason(id)
        };
        let turn = self.reported_turn(state, task);
        if let Err(error) = state.observe_idle(task, wait, false, turn) {
            service_log!("{id}: idle time: {error}");
        }
        turn
    }

    pub(super) fn reported_turn(&self, state: &State, task: &Task) -> RowChildren {
        let Some(run) = task.run().filter(|run| {
            !run.revoked() && run.report().is_some() && run.last_send_at_ms().is_some()
        }) else {
            return RowChildren::Unknown;
        };
        match self.host.reported_turn(run) {
            RowChildren::Unknown => match state.role_observation(task) {
                // A cached terminal observation still proves this run ended.
                // Running evidence from before the report may already be stale.
                Some(RunState::Ended | RunState::ContextPressure | RunState::UsageLimited) => {
                    RowChildren::Quiet
                }
                _ => RowChildren::Unknown,
            },
            turn => turn,
        }
    }
}

impl State {
    pub(super) fn observe_idle(
        &self,
        task: &Task,
        wait: Option<WaitReason>,
        parent_delivery: bool,
        turn: RowChildren,
    ) -> Result<(), StoreError> {
        let cause = idle_cause(task, wait, parent_delivery, turn);
        self.store.record_idle(
            &task.identity().id,
            cause.as_deref().map(|cause| (cause, occupied_slot(task))),
            i64::try_from(now_ms()).unwrap_or(i64::MAX),
        )
    }
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Spread {
    count: usize,
    tasks: usize,
    total_seconds: u64,
    p50_seconds: u64,
    p90_seconds: u64,
    max_seconds: u64,
    /// Still waiting now.
    open: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IdleCause {
    cause: String,
    holds_slot: bool,
    #[serde(flatten)]
    spread: Spread,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IdleReport {
    hours: u32,
    /// Whole stretches from a turn ending to the next role's turn, while
    /// holding a slot.
    stretches: Spread,
    /// The same time by cause, largest first.
    causes: Vec<IdleCause>,
}

/// One duration: its task, length in milliseconds and whether it is still open.
type Sample<'a> = (&'a str, u64, bool);

fn spread(samples: &[Sample<'_>]) -> Spread {
    let mut lengths: Vec<u64> = samples.iter().map(|(_, length, _)| *length).collect();
    lengths.sort_unstable();
    // Nearest rank.
    let at = |percent: usize| {
        let rank = (lengths.len() * percent).div_ceil(100).saturating_sub(1);
        lengths.get(rank).copied().unwrap_or_default() / 1_000
    };
    Spread {
        count: samples.len(),
        tasks: samples
            .iter()
            .map(|(task, ..)| *task)
            .collect::<BTreeSet<_>>()
            .len(),
        total_seconds: lengths.iter().sum::<u64>() / 1_000,
        p50_seconds: at(50),
        p90_seconds: at(90),
        max_seconds: at(100),
        open: samples.iter().filter(|(.., open)| *open).count(),
    }
}

/// Summarise segments, ordered by task and time, over the window.
fn summarise(segments: &[IdleSegment], hours: u32, from_ms: i64, now: i64) -> IdleReport {
    let mut causes = BTreeMap::<(&str, bool), Vec<Sample<'_>>>::new();
    let mut stretches = Vec::<Sample<'_>>::new();
    let mut last_end = None;
    for segment in segments {
        let task = segment.task_id.as_str();
        let end = segment.until_ms.unwrap_or(now);
        let length =
            u64::try_from(end.saturating_sub(segment.since_ms.max(from_ms))).unwrap_or_default();
        let open = segment.until_ms.is_none();
        causes
            .entry((segment.cause.as_str(), segment.holds_slot))
            .or_default()
            .push((task, length, open));
        if !segment.holds_slot {
            continue;
        }
        // A change of cause continues the stretch it started.
        match stretches.last_mut() {
            Some(stretch) if stretch.0 == task && last_end == Some(segment.since_ms) => {
                stretch.1 = stretch.1.saturating_add(length);
                stretch.2 = open;
            }
            _ => stretches.push((task, length, open)),
        }
        last_end = segment.until_ms;
    }
    let mut causes: Vec<IdleCause> = causes
        .into_iter()
        .map(|((cause, holds_slot), samples)| IdleCause {
            cause: cause.into(),
            holds_slot,
            spread: spread(&samples),
        })
        .collect();
    causes.sort_by_key(|cause| std::cmp::Reverse(cause.spread.total_seconds));
    IdleReport {
        hours,
        stretches: spread(&stretches),
        causes,
    }
}

impl Service {
    /// Report the in-between time of the caller's tasks over the last `hours`.
    pub(crate) async fn idle_report(
        &self,
        hours: u32,
        scope: &ControllerScope,
    ) -> Result<IdleReport, ServiceError> {
        let hours = hours.clamp(1, 14 * 24);
        let now = i64::try_from(now_ms()).unwrap_or(i64::MAX);
        let from = now.saturating_sub(i64::from(hours) * 60 * 60 * 1_000);
        let state = self.state.lock().await;
        let mut visible = BTreeMap::<String, bool>::new();
        let mut segments = state.store.idle_segments(from)?;
        segments.retain(|segment| {
            *visible.entry(segment.task_id.clone()).or_insert_with(|| {
                self.lookup(&state, &segment.task_id)
                    .is_ok_and(|row| scope.task(&state, row.task.identity()).is_ok())
            })
        });
        Ok(summarise(&segments, hours, from, now))
    }
}

#[cfg(test)]
mod tests;
