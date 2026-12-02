use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use nucleus_core::{Phase, QueuePriority, WaitReason};
use nucleus_hosts::T3_RETRY_DELAY;
use nucleus_store::{Store, StoreError};
use tokio::time::Instant;

use crate::{Service, ServiceError, State, occupied_slot, slot_limits};

/// Stable waiter keys. Live project usage is added when selecting a run.
pub(crate) type CapacityWaiters = BTreeSet<(Reverse<bool>, QueuePriority, i64, String)>;

type Ready<'a> = Option<(Priority, &'a str)>;

const SCAN_PAGE: u32 = 32;
pub(crate) const PASS_BATCH: usize = 8;
/// Passes which run at once. Each advances one task at a time, so slow work
/// holds only its own pass.
pub(crate) const CONCURRENT_PASSES: usize = 4;
const SCAN_INTERVAL: Duration = Duration::from_mins(1);
pub(crate) const LIVE_CHECK: Duration = Duration::from_secs(45);
pub(crate) const RETRY: Duration = Duration::from_secs(3);
pub(crate) const FORGE_RETRY: Duration = Duration::from_secs(30);
pub(crate) const VOLUME_RETRY: Duration = Duration::from_mins(1);
/// The longest delay between retries of a failure which keeps repeating.
pub(crate) const LONG_RETRY: Duration = Duration::from_mins(10);

/// [`RETRY`] doubled for each earlier miss, up to `cap`.
fn doubled(misses: u32, cap: Duration) -> Duration {
    RETRY.saturating_mul(1 << misses.min(8)).min(cap)
}

struct Scan {
    at: Instant,
    after: Option<String>,
    misses: u32,
}

impl Scan {
    const fn new(at: Instant) -> Self {
        Self {
            at,
            after: None,
            misses: 0,
        }
    }

    fn page<T>(
        &mut self,
        now: Instant,
        name: &str,
        read: impl FnOnce(Option<&str>) -> Result<(T, Option<String>), StoreError>,
    ) -> Option<T> {
        if now < self.at {
            return None;
        }
        match read(self.after.as_deref()) {
            Ok((page, after)) => {
                self.at = now
                    + if after.is_some() {
                        Duration::from_secs(1)
                    } else {
                        SCAN_INTERVAL
                    };
                self.after = after;
                self.misses = 0;
                Some(page)
            }
            Err(error) => {
                let delay = doubled(self.misses, LONG_RETRY);
                self.at = now + delay;
                self.misses = self.misses.saturating_add(1);
                service_log!(
                    "{name} task scan after {:?} failed: {error}. Retrying in {}s.",
                    self.after,
                    delay.as_secs()
                );
                None
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Priority {
    Closeout,
    Effect,
    Wake,
    Decision,
    Refresh,
}

pub(crate) struct DueTask {
    pub(crate) id: String,
    pub(crate) priority: Priority,
    pub(crate) timing: Option<DueTiming>,
    /// Held until the advance ends or is dropped.
    pub(crate) claim: Option<Claim>,
}

/// Task IDs held by work in progress. Dropping a claim releases its ID.
#[derive(Clone, Default)]
pub(crate) struct Claims(Arc<Mutex<BTreeSet<String>>>);

pub(crate) struct Claim {
    claims: Claims,
    id: String,
}

impl Claims {
    pub(crate) fn held(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Claim an ID, unless it is already held, and name every earlier holder.
    pub(crate) fn claim(&self, id: &str) -> (Option<Claim>, BTreeSet<String>) {
        let mut held = self.held();
        let earlier = held.clone();
        let claim = held.insert(id.into()).then(|| Claim {
            claims: self.clone(),
            id: id.into(),
        });
        (claim, earlier)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.claims.held().remove(&self.id);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DueTiming {
    due: Instant,
    selected_due: Instant,
    depth: usize,
}

struct Resume {
    at: Instant,
    at_ms: u64,
    served: BTreeSet<String>,
}

pub(crate) struct FirstService {
    resume_at: Instant,
    resume_at_ms: u64,
    timing: DueTiming,
}

impl FirstService {
    pub(crate) fn record(&self, id: &str, phase: Phase, priority: Priority, started: Instant) {
        let timestamp = |at: Instant| {
            let millis = |delay: Duration| u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
            if at < self.resume_at {
                self.resume_at_ms
                    .saturating_sub(millis(self.resume_at - at))
            } else {
                self.resume_at_ms
                    .saturating_add(millis(at - self.resume_at))
            }
        };
        let eligible = self.timing.due.max(self.resume_at);
        crate::diagnostics::record(&serde_json::json!({
            "kind": "scheduler_first_service",
            "task_id": id,
            "phase": phase,
            "priority": format!("{priority:?}"),
            "resume_at_ms": self.resume_at_ms,
            "due_at_ms": timestamp(self.timing.due),
            "selected_due_at_ms": timestamp(self.timing.selected_due),
            "first_service_at_ms": timestamp(started),
            "eligible_delay_ms": started.saturating_duration_since(eligible).as_millis(),
            "depth": self.timing.depth,
        }));
    }
}

impl Priority {
    const ORDER: [Self; 5] = [
        Self::Closeout,
        Self::Effect,
        Self::Wake,
        Self::Decision,
        Self::Refresh,
    ];

    pub(crate) const fn for_phase(self, phase: Phase) -> Self {
        if matches!(phase, Phase::Closing | Phase::Done | Phase::Cancelled) {
            Self::Closeout
        } else {
            self
        }
    }
}

#[derive(Default)]
struct Pending {
    deadlines: [Option<Instant>; Priority::ORDER.len()],
}

impl Pending {
    fn wake(&mut self, due: Instant, priority: Priority) {
        let slot = &mut self.deadlines[priority as usize];
        *slot = Some(slot.map_or(due, |prior| prior.min(due)));
    }

    fn ready(&self, now: Instant) -> Option<(Priority, Instant)> {
        Priority::ORDER.into_iter().find_map(|priority| {
            self.deadlines[priority as usize]
                .filter(|due| *due <= now)
                .map(|due| (priority, due))
        })
    }

    fn due(&self) -> Option<Instant> {
        self.deadlines.iter().flatten().copied().min()
    }
}

pub(crate) const fn retry(wait: Option<WaitReason>) -> (Duration, Priority) {
    match wait {
        Some(
            WaitReason::Running
            | WaitReason::Starting
            | WaitReason::Input
            | WaitReason::Permission
            | WaitReason::UsagePermission
            | WaitReason::IdleWithoutTerminalRun
            | WaitReason::Hold
            | WaitReason::MergeHold,
        ) => (LIVE_CHECK, Priority::Refresh),
        Some(WaitReason::HostUnknown | WaitReason::Question) => {
            (T3_RETRY_DELAY, Priority::Decision)
        }
        Some(WaitReason::ForgeUnknown | WaitReason::ForgeBaseChanged) => {
            (FORGE_RETRY, Priority::Decision)
        }
        Some(
            WaitReason::Capacity
            | WaitReason::Prerequisite
            | WaitReason::AssignmentTooLarge
            | WaitReason::DispatchPaused
            | WaitReason::ProjectArchived
            | WaitReason::WorkspaceCapacity
            | WaitReason::RequiredProfileUnavailable
            | WaitReason::NoEligibleProfile
            | WaitReason::ProfilePaused,
        ) => (Duration::from_mins(1), Priority::Refresh),
        Some(WaitReason::ChecksPending) => (Duration::from_secs(15), Priority::Decision),
        _ => (RETRY, Priority::Decision),
    }
}

pub(crate) struct Schedule {
    tasks: BTreeMap<String, Pending>,
    /// Tasks a pass is advancing. Their wakes wait until it ends.
    running: Claims,
    workspace: BTreeMap<String, Recovery>,
    /// Earlier failures in a row for each task which is backing off.
    failures: BTreeMap<String, u32>,
    active_scan: Scan,
    archive_scan: Scan,
    resume: Option<Resume>,
    served_closeout: bool,
    capacity_wake: Option<Instant>,
    #[cfg(test)]
    pub(crate) ranking_reads: std::cell::Cell<usize>,
    /// Whether this process has ranked every stored capacity waiter.
    restored: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Recovery {
    CheckAt(Instant),
    Blocked,
    /// The work volume could not be verified `misses` times in a row.
    Volume {
        after: Instant,
        misses: u32,
    },
}

impl Schedule {
    pub(crate) fn new() -> Self {
        let now = Instant::now();
        Self {
            tasks: BTreeMap::new(),
            running: Claims::default(),
            workspace: BTreeMap::new(),
            failures: BTreeMap::new(),
            active_scan: Scan::new(now),
            archive_scan: Scan::new(now),
            resume: None,
            served_closeout: false,
            capacity_wake: None,
            #[cfg(test)]
            ranking_reads: std::cell::Cell::new(0),
            restored: false,
        }
    }

    pub(crate) fn dispatch_changed(&mut self, running: bool) {
        if running {
            self.retry_failures(Instant::now());
        }
        self.resume = (running && crate::diagnostics::enabled()).then(|| Resume {
            at: Instant::now(),
            at_ms: crate::now_ms(),
            served: BTreeSet::new(),
        });
    }

    pub(crate) fn wake(&mut self, id: &str, due: Instant, priority: Priority) {
        let due = match self.workspace.get(id) {
            Some(Recovery::CheckAt(after) | Recovery::Volume { after, .. }) => due.max(*after),
            Some(Recovery::Blocked) => return,
            None => due,
        };
        self.tasks.entry(id.into()).or_default().wake(due, priority);
    }

    pub(crate) fn park(&mut self, id: &str) {
        self.tasks.insert(id.into(), Pending::default());
    }

    pub(super) fn wake_capacity(&mut self, now: Instant) {
        self.capacity_wake.get_or_insert(now);
    }

    pub(super) fn capacity_due(&self, now: Instant) -> bool {
        self.capacity_wake.is_some_and(|due| due <= now)
    }

    pub(crate) fn recover_workspace(&mut self, id: &str, now: Instant, phase: Phase) -> bool {
        let next = match self.workspace.get(id).copied() {
            Some(Recovery::CheckAt(due)) if due <= now => Recovery::Blocked,
            Some(prior @ (Recovery::CheckAt(_) | Recovery::Blocked)) => prior,
            Some(Recovery::Volume { .. }) | None => Recovery::CheckAt(now + T3_RETRY_DELAY),
        };
        self.workspace.insert(id.into(), next);
        self.park(id);
        if let Recovery::CheckAt(due) = next {
            self.wake(id, due, Priority::Effect.for_phase(phase));
        }
        next == Recovery::Blocked
    }

    /// Retry a task whose work volume could not be verified, doubling the delay
    /// from [`RETRY`] up to [`VOLUME_RETRY`].
    pub(crate) fn await_volume(&mut self, id: &str, now: Instant, phase: Phase) {
        let misses = match self.workspace.get(id) {
            Some(Recovery::Volume { misses, .. }) => misses.saturating_add(1),
            _ => 0,
        };
        let after = now + doubled(misses, VOLUME_RETRY);
        self.workspace
            .insert(id.into(), Recovery::Volume { after, misses });
        self.park(id);
        self.wake(id, after, Priority::Effect.for_phase(phase));
    }

    /// The delay before retrying a task which failed again, up to [`LONG_RETRY`].
    /// Any other wake can still bring the task forward.
    pub(crate) fn back_off(&mut self, id: &str) -> Duration {
        let misses = self
            .failures
            .entry(id.into())
            .and_modify(|misses| *misses = misses.saturating_add(1))
            .or_insert(0);
        doubled(*misses, LONG_RETRY)
    }

    /// The next failure of this task starts again from [`RETRY`].
    pub(crate) fn reset_failures(&mut self, id: &str) {
        self.failures.remove(id);
    }

    /// Something outside the tasks changed, so retry every failing task now.
    pub(crate) fn retry_failures(&mut self, now: Instant) {
        for id in std::mem::take(&mut self.failures).into_keys() {
            self.wake(&id, now, Priority::Wake);
        }
    }

    pub(crate) fn recheck(&mut self, id: &str, now: Instant) {
        self.reset_failures(id);
        if let Some(recovery) = self.workspace.get_mut(id) {
            *recovery = Recovery::CheckAt(now);
        }
        self.wake(id, now, Priority::Effect);
    }

    pub(crate) fn reset_workspace(&mut self, id: &str) {
        self.workspace.remove(id);
    }

    pub(crate) fn seed(
        &mut self,
        store: &Store,
        now: Instant,
        capacity_waiters: &mut CapacityWaiters,
    ) {
        self.seed_active(store, now, capacity_waiters);
        self.seed_archives(store, now);
    }

    fn seed_active(&mut self, store: &Store, now: Instant, capacity_waiters: &mut CapacityWaiters) {
        // A restart loses the capacity waiters, and the paged scan reaches only
        // first launches, a page at a time. Rank every waiting run before any
        // pass can give one a slot.
        let Some((waiting, ids)) = self.active_scan.page(now, "active", |after| {
            let waiting = if self.restored {
                Vec::new()
            } else {
                store.slot_candidates()?
            };
            let ids = store.active_ids(after, SCAN_PAGE)?;
            let next = ids
                .last()
                .filter(|_| ids.len() == SCAN_PAGE as usize)
                .map(|seed| seed.id.clone());
            Ok(((waiting, ids), next))
        }) else {
            return;
        };
        self.restored = true;
        // A task in progress sets its own next due time.
        let running = self.running.held().clone();
        for seed in waiting {
            self.wake(&seed.id, now, Priority::Decision);
            if let Some(admitted) = seed.admission_order {
                capacity_waiters.insert((
                    Reverse(seed.weight.is_heavy()),
                    seed.queue_priority,
                    admitted,
                    seed.id,
                ));
            }
        }
        for seed in ids.into_iter().filter(|seed| !running.contains(&seed.id)) {
            self.tasks.entry(seed.id.clone()).or_insert_with(|| {
                if let Some(admitted) = seed.admission_order {
                    capacity_waiters.insert((
                        Reverse(seed.weight.is_heavy()),
                        seed.queue_priority,
                        admitted,
                        seed.id,
                    ));
                }
                let mut pending = Pending::default();
                let priority = if seed.closeout {
                    Priority::Closeout
                } else {
                    Priority::Decision
                };
                pending.wake(now, priority);
                pending
            });
        }
    }

    fn seed_archives(&mut self, store: &Store, now: Instant) {
        let Some(ids) = self.archive_scan.page(now, "terminal archive", |after| {
            let ids = store.archive_due_ids(after, SCAN_PAGE)?;
            let next = ids
                .last()
                .filter(|_| ids.len() == SCAN_PAGE as usize)
                .cloned();
            Ok((ids, next))
        }) else {
            return;
        };
        let running = self.running.held().clone();
        for id in ids.into_iter().filter(|id| !running.contains(id)) {
            self.tasks.entry(id).or_insert_with(|| {
                let mut pending = Pending::default();
                pending.wake(now, Priority::Closeout);
                pending
            });
        }
    }

    fn ready<'a>(
        &'a self,
        now: Instant,
        waiters: &BTreeSet<&str>,
        independent_only: bool,
    ) -> (Ready<'a>, Ready<'a>) {
        let mut closeout = None;
        let mut ordinary = None;
        let running = self.running.held();
        for (id, pending) in &self.tasks {
            if running.contains(id) {
                continue;
            }
            let Some((priority, due)) = pending.ready(now) else {
                continue;
            };
            let waiter = waiters.contains(id.as_str());
            let best = if priority == Priority::Closeout {
                &mut closeout
            } else if independent_only && waiter {
                continue;
            } else {
                &mut ordinary
            };
            // An effect that can run without competing for a slot goes first.
            let candidate = (
                priority,
                priority == Priority::Effect && waiter,
                due,
                id.as_str(),
            );
            if best.is_none_or(|prior| candidate < prior) {
                *best = Some(candidate);
            }
        }
        let ready = |(priority, _, _, id)| (priority, id);
        (closeout.map(ready), ordinary.map(ready))
    }

    fn capacity_ready(&self, id: &str, now: Instant) -> Option<Priority> {
        if self.running.held().contains(id) {
            return None;
        }
        let (priority, _) = self.tasks.get(id)?.ready(now)?;
        (priority != Priority::Closeout).then_some(priority)
    }

    pub(crate) fn take(&mut self, priority: Priority, id: String) -> DueTask {
        self.served_closeout = priority == Priority::Closeout;
        let depth = self.tasks.len();
        let pending = self.tasks.remove(&id).expect("selected due task");
        let timing = crate::diagnostics::enabled().then(|| DueTiming {
            due: pending.due().expect("selected task has a deadline"),
            selected_due: pending.deadlines[priority as usize].expect("selected priority is due"),
            depth,
        });
        let claim = self.running.claim(&id).0;
        DueTask {
            id,
            priority,
            timing,
            claim,
        }
    }

    #[cfg(test)]
    pub(crate) fn take_ready<'a>(
        &mut self,
        now: Instant,
        visited: &BTreeSet<String>,
        waiting: impl IntoIterator<Item = &'a str>,
    ) -> Option<DueTask> {
        let (closeout, ordinary) = self.ready(now, &BTreeSet::new(), false);
        let (priority, id) = if self.served_closeout {
            ordinary.or(closeout)?
        } else {
            closeout.or(ordinary)?
        };
        let (priority, id) = if priority == Priority::Closeout {
            (priority, id)
        } else {
            waiting
                .into_iter()
                .find_map(|id| {
                    let candidate = self.capacity_ready(id, now)?;
                    (priority != Priority::Effect || candidate == Priority::Effect)
                        .then_some((candidate, id))
                })
                .unwrap_or((priority, id))
        };
        if visited.contains(id) {
            return None;
        }
        Some(self.take(priority, id.to_owned()))
    }

    pub(crate) fn first_service(&mut self, task: &DueTask) -> Option<FirstService> {
        let timing = task.timing?;
        let resume = self.resume.as_mut()?;
        resume
            .served
            .insert(task.id.clone())
            .then_some(FirstService {
                resume_at: resume.at,
                resume_at_ms: resume.at_ms,
                timing,
            })
    }

    pub(crate) fn next(&self) -> Instant {
        let running = self.running.held();
        self.tasks
            .iter()
            .filter(|(id, _)| !running.contains(*id))
            .filter_map(|(_, pending)| pending.due())
            .chain(self.capacity_wake)
            .fold(self.active_scan.at.min(self.archive_scan.at), Instant::min)
    }

    pub(crate) const fn scan_error(&self) -> Option<&'static str> {
        match (self.active_scan.misses, self.archive_scan.misses) {
            (0, 0) => None,
            (0, _) => Some("could not read terminal archive obligations"),
            (_, 0) => Some("could not read active scheduler tasks"),
            (_, _) => Some("could not read active tasks or terminal archive obligations"),
        }
    }

    pub(crate) fn depth(&self) -> usize {
        self.tasks.len()
    }

    pub(crate) fn due(&self, id: &str) -> Option<Instant> {
        self.tasks.get(id).and_then(Pending::due)
    }

    fn can_wake_capacity(&self, id: &str, now: Instant) -> bool {
        if !self.capacity_due(now)
            || self.running.held().contains(id)
            || self
                .tasks
                .get(id)
                .and_then(|pending| pending.ready(now))
                .is_some_and(|(priority, _)| priority == Priority::Closeout)
        {
            return false;
        }
        match self.workspace.get(id) {
            Some(Recovery::CheckAt(after) | Recovery::Volume { after, .. }) => *after <= now,
            Some(Recovery::Blocked) => false,
            None => true,
        }
    }
}

impl Service {
    pub(super) fn take_ready(
        &self,
        state: &mut State,
        now: Instant,
        visited: &BTreeSet<String>,
        failure: &mut Option<ServiceError>,
    ) -> Option<DueTask> {
        let waiters = state
            .capacity_waiters
            .iter()
            .map(|key| key.3.as_str())
            .collect();
        let schedule = &state.schedule;
        let (closeout, ordinary) = schedule.ready(now, &waiters, failure.is_some());
        let mut wake_checked = false;
        let mut wake_candidate = false;
        let chosen = if closeout.is_some() && !schedule.served_closeout {
            closeout
        } else if failure.is_some()
            || ordinary
                .is_some_and(|(priority, id)| priority == Priority::Effect && !waiters.contains(id))
        {
            ordinary.or(closeout)
        } else {
            let ready = |id: &str| schedule.capacity_ready(id, now);
            let candidate = self.capacity_candidate(state, |id| {
                if schedule.can_wake_capacity(id, now) {
                    Some(Priority::Effect)
                } else {
                    ready(id)
                }
            });
            match candidate {
                Ok(candidate) => {
                    wake_checked = schedule.capacity_due(now);
                    wake_candidate = wake_checked && candidate.is_some();
                    candidate
                        .or_else(|| {
                            // Recheck the wait even when no candidate fits this pick.
                            let effect =
                                ordinary.is_some_and(|(priority, _)| priority == Priority::Effect);
                            state.capacity_waiters.iter().find_map(|(_, _, _, id)| {
                                ready(id)
                                    .filter(|priority| !effect || *priority == Priority::Effect)
                                    .map(|priority| (priority, id.as_str()))
                            })
                        })
                        .or(ordinary)
                        .or(closeout)
                }
                Err(error) => {
                    *failure = Some(error);
                    // Stop ranking for this pass. Closeout and independent work can
                    // still proceed while the failed decision waits for a retry.
                    let (_, independent) = schedule.ready(now, &waiters, true);
                    independent.or(closeout)
                }
            }
        };
        let chosen = chosen.map(|(priority, id)| (priority, id.to_owned()));
        if wake_checked {
            state.schedule.capacity_wake = None;
        }
        if wake_candidate && let Some((Priority::Effect, id)) = &chosen {
            state.schedule.wake(id, now, Priority::Effect);
        }
        let (priority, id) = chosen?;
        // Start a fresh pass before observing the same task again.
        (!visited.contains(&id)).then(|| {
            let task = state.schedule.take(priority, id);
            // One wake reaches one idle pass. Hand it on for any other due task.
            self.wake.notify_one();
            task
        })
    }

    pub(super) fn capacity_candidate<'a, T>(
        &self,
        state: &'a State,
        eligible: impl Fn(&str) -> Option<T>,
    ) -> Result<Option<(T, &'a str)>, ServiceError> {
        let candidates: Vec<_> = state
            .capacity_waiters
            .iter()
            .filter_map(|waiter| eligible(&waiter.3).map(|ready| (waiter, ready)))
            .collect();
        if candidates.is_empty() {
            return Ok(None);
        }
        let limits = slot_limits(state);
        #[cfg(test)]
        state.schedule.ranking_reads.update(|reads| reads + 1);
        let (occupied, repositories) = state.store.slot_occupancy()?;
        if occupied.total >= limits.total {
            return Ok(None);
        }
        let ids: Vec<_> = candidates.iter().map(|(key, _)| key.3.as_str()).collect();
        #[cfg(test)]
        state.schedule.ranking_reads.update(|reads| reads + 1);
        let origins = state.store.slot_origins(&ids)?;
        let mut projects = BTreeMap::new();
        let mut ranked: Vec<_> = candidates
            .into_iter()
            .filter_map(|(key, ready)| {
                let (weight, priority, admission, id) = key;
                if weight.0 && occupied.heavy >= limits.heavy {
                    return None;
                }
                let (project_id, project, repository) =
                    state.settings.project_for_origin(origins.get(id)?)?;
                if project.archived || repository.host_project.is_none() {
                    return None;
                }
                let running = *projects.entry(project_id).or_insert_with(|| {
                    project
                        .repositories
                        .iter()
                        .filter_map(|repo| repositories.get(&repo.origin.to_ascii_lowercase()))
                        .copied()
                        .fold(0_u32, u32::saturating_add)
                });
                (running < state.settings.project_slots(project_id))
                    .then_some(((priority, running, weight, admission, id), ready))
            })
            .collect();
        ranked.sort_unstable_by_key(|(rank, _)| *rank);
        // Read full task state and its gates only as far as the first eligible rank.
        for ((_, _, _, _, id), ready) in ranked {
            #[cfg(test)]
            state.schedule.ranking_reads.update(|reads| reads + 1);
            let task = match state.store.row(id) {
                Ok(Some(row)) => row.task,
                Ok(None) | Err(StoreError::UnreadableTask(_)) => continue,
                Err(error) => return Err(error.into()),
            };
            if !matches!(
                task.phase(),
                Phase::Queued | Phase::Working | Phase::Reviewing
            ) || occupied_slot(&task)
                || limits.blocks(occupied, task.weight()).is_some()
                || !state.dispatch_mode().allows_launch(task.first_launch())
                || task.hold().is_some()
                || task.question().is_some()
                || self.task_scope(task.identity()).is_err()
                || state.settings.project_for_task(task.identity()).is_none()
            {
                continue;
            }
            #[cfg(test)]
            state.schedule.ranking_reads.update(|reads| reads + 1);
            if !state.store.dependency_blocked(id)? && !state.has_open_usage_decision(&task)? {
                return Ok(Some((ready, id)));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use nucleus_core::{Entry, Identity, Task, profiles::TaskWeight};
    use nucleus_store::{SettingsFile, TaskAdmissionFacts};
    use rusqlite::Connection;

    use super::*;

    fn fixture() -> (tempfile::TempDir, Store, Connection) {
        let home = tempfile::tempdir().expect("isolated database home");
        let storage = SettingsFile::open(&home.path().canonicalize().unwrap())
            .unwrap()
            .configured_storage()
            .unwrap();
        let store = Store::open(&storage).unwrap();
        let database = Connection::open(storage.database().path().join("engine.sqlite")).unwrap();
        (home, store, database)
    }

    fn queue(store: &mut Store, id: &str, brief: &str) {
        let task = Task::new(
            Identity {
                id: id.into(),
                reference: id.into(),
                repository: "example/fixture".into(),
                base: "main".into(),
                entry: Entry::Brief,
                origin_thread: None,
            },
            brief.into(),
            None,
        );
        store
            .create_with_facts(
                &task,
                &crate::event("fixture"),
                TaskAdmissionFacts::default(),
            )
            .expect("persist queued task");
    }

    #[test]
    fn unreadable_brief_preserves_startup_ranking_and_paged_progress() {
        let (_home, mut store, database) = fixture();
        for number in 0..SCAN_PAGE {
            queue(
                &mut store,
                &format!("early-{number:02}"),
                "---\nqueue: {complexity: medium, weight: light}\n---\nFixture",
            );
        }
        queue(&mut store, "unreadable", "Fixture");
        let original = store.row("unreadable").unwrap().unwrap();
        assert_eq!(
            database
                .execute(
                    "UPDATE tasks SET brief = json_set(brief, '$.text', 42) WHERE id = 'unreadable'",
                    [],
                )
                .unwrap(),
            1
        );
        queue(
            &mut store,
            "late-heavy",
            "---\nqueue: {complexity: medium, weight: heavy}\n---\nFixture",
        );

        let mut schedule = Schedule::new();
        let now = schedule.next();
        let mut waiters = CapacityWaiters::new();
        schedule.seed(&store, now, &mut waiters);
        assert!(waiters.iter().all(|waiter| waiter.3 != "unreadable"));
        assert!(schedule.due("unreadable").is_some());
        let ready = schedule
            .take_ready(
                now,
                &BTreeSet::new(),
                waiters.iter().map(|key| key.3.as_str()),
            )
            .expect("heavy waiter behind the unreadable row");
        assert_eq!(ready.id, "late-heavy");

        // This task was absent during restoration. Only the second page can wake it.
        queue(&mut store, "paged-normal", "Fixture");
        let next_page = schedule.active_scan.at;
        schedule.seed(&store, next_page, &mut waiters);
        let ready = schedule
            .take_ready(next_page, &BTreeSet::new(), ["paged-normal"])
            .expect("healthy task from the second page");
        assert_eq!(ready.id, "paged-normal");
        assert!(
            waiters
                .iter()
                .any(|(heavy, _, _, id)| { id == "paged-normal" && *heavy == Reverse(false) })
        );
        assert!(waiters.iter().all(|key| key.3 != "unreadable"));
        assert_eq!(
            store.row("paged-normal").unwrap().unwrap().task.weight(),
            TaskWeight::Normal
        );

        let listed = store.list().unwrap();
        let [unreadable] = listed.unreadable.as_slice() else {
            panic!("expected one unreadable task: {:?}", listed.unreadable);
        };
        assert_eq!(&unreadable.identity, original.task.identity());
        assert_eq!(unreadable.reference, original.reference());
        assert_eq!(unreadable.version, original.version);
    }

    #[test]
    fn failed_archive_page_retries_its_cursor_while_active_work_advances() {
        let (_home, mut store, database) = fixture();
        let no_notice = "---\nqueue: { notifyOriginOnCloseout: false }\n---\nFixture";
        for number in 0..=SCAN_PAGE {
            let id = format!("archive-{number:02}");
            queue(&mut store, &id, no_notice);
            let row = store.row(&id).unwrap().unwrap();
            let mut snapshot = serde_json::to_value(&row.task).unwrap();
            snapshot["phase"] = serde_json::json!("cancelled");
            let cancelled = serde_json::from_value(snapshot).unwrap();
            crate::tests::save_row(&mut store, &row, &cancelled, &crate::event("cancelled"))
                .unwrap();
            queue(&mut store, &format!("active-{number:02}"), "Fixture");
        }
        let mut schedule = Schedule::new();
        let now = schedule.next();
        let mut waiters = CapacityWaiters::new();
        schedule.seed(&store, now, &mut waiters);
        let archive_cursor = schedule.archive_scan.after.clone().unwrap();
        assert_eq!(waiters.len(), SCAN_PAGE as usize + 1);
        assert_eq!(schedule.archive_scan.at, schedule.active_scan.at);

        let bad_id = format!("archive-{SCAN_PAGE:02}");
        database.pragma_update(None, "foreign_keys", false).unwrap();
        database
            .execute(
                "UPDATE tasks SET id = CAST(X'80' AS TEXT) WHERE id = ?1",
                [&bad_id],
            )
            .unwrap();
        let next = schedule.active_scan.at;
        schedule.seed_archives(&store, next);
        assert_eq!(
            schedule.archive_scan.after.as_deref(),
            Some(archive_cursor.as_str())
        );
        assert_eq!(schedule.archive_scan.at, next + RETRY);
        assert_eq!(schedule.archive_scan.misses, 1);
        assert_eq!(
            schedule.scan_error(),
            Some("could not read terminal archive obligations")
        );
        assert_eq!(schedule.due(&bad_id), None);

        schedule.seed_active(&store, next, &mut waiters);
        assert_eq!(schedule.active_scan.after, None);
        assert_eq!(schedule.active_scan.at, next + SCAN_INTERVAL);
        let ready = schedule.take_ready(next, &BTreeSet::new(), None).unwrap();
        assert_eq!(ready.priority, Priority::Closeout);
        let active = schedule
            .take_ready(next, &BTreeSet::new(), ["active-00"])
            .unwrap();
        assert_eq!(
            (active.id.as_str(), active.priority),
            ("active-00", Priority::Decision)
        );

        database
            .execute(
                "UPDATE tasks SET id = reference WHERE reference = ?1",
                [&bad_id],
            )
            .unwrap();
        schedule.seed_archives(&store, next + RETRY - Duration::from_millis(1));
        assert_eq!(schedule.due(&bad_id), None);
        schedule.seed_archives(&store, next + RETRY);
        assert_eq!(schedule.due(&bad_id), Some(next + RETRY));
        assert_eq!(schedule.archive_scan.after, None);
        assert_eq!(schedule.archive_scan.misses, 0);
        assert_eq!(schedule.scan_error(), None);
        assert_eq!(schedule.active_scan.at, next + SCAN_INTERVAL);
    }

    #[test]
    fn due_closeouts_get_turns_during_a_capacity_backlog() {
        let now = Instant::now();
        let resume = now + Duration::from_millis(1);
        let mut schedule = Schedule::new();
        let waiting: Vec<_> = (0..140)
            .rev()
            .map(|index| format!("queued-{index:03}"))
            .collect();
        for id in &waiting {
            schedule.wake(id, resume, Priority::Effect);
        }
        schedule.wake("closing", now, Priority::Decision.for_phase(Phase::Closing));
        schedule.wake("terminal", now, Priority::Effect.for_phase(Phase::Done));

        let mut visited = BTreeSet::new();
        for (id, priority) in [
            ("closing", Priority::Closeout),
            ("queued-139", Priority::Effect),
            ("terminal", Priority::Closeout),
            ("queued-138", Priority::Effect),
        ] {
            let task = schedule
                .take_ready(resume, &visited, waiting.iter().map(String::as_str))
                .expect("due task");
            assert_eq!((task.id.as_str(), task.priority), (id, priority));
            visited.insert(task.id);
        }
    }

    #[test]
    fn earlier_due_tasks_win_over_more_recent_wakes() {
        let now = Instant::now();
        let mut pending = Schedule::new();
        pending.wake("later-id", now, Priority::Decision);
        let later = now + Duration::from_secs(1);
        for number in 0..PASS_BATCH {
            pending.wake(&format!("first-{number}"), later, Priority::Decision);
        }
        assert_eq!(
            pending
                .take_ready(later, &BTreeSet::new(), None)
                .map(|task| task.id),
            Some("later-id".into())
        );
    }

    #[test]
    fn command_wakes_overtake_backstops_between_task_reads() {
        let now = Instant::now();
        let mut pending = Schedule::new();
        for id in ["refresh-a", "refresh-b", "refresh-c"] {
            pending.wake(id, now, Priority::Refresh);
        }
        let mut visited = BTreeSet::new();
        let first = pending
            .take_ready(now, &visited, None)
            .expect("first refresh")
            .id;
        assert_eq!(first, "refresh-a");
        visited.insert(first);
        let later = now + Duration::from_secs(1);
        pending.wake("refresh-b", later, Priority::Wake);
        pending.wake("refresh-c", later, Priority::Refresh);
        pending.wake("write", later, Priority::Effect);
        pending.wake("decision", now, Priority::Decision);
        for expected in ["write", "refresh-b", "decision", "refresh-c"] {
            assert_eq!(
                pending
                    .take_ready(later, &visited, None)
                    .expect("ready task")
                    .id,
                expected
            );
        }
        assert!(pending.take_ready(later, &visited, None).is_none());
    }
}
