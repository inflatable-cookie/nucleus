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

use crate::{
    Service, ServiceError, State, occupied_slot, slot_limits,
    volume::{Available, Limit},
};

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
    volume: Option<VolumeRetry>,
}

struct VolumeRetry {
    limit: Limit,
    priority: Priority,
    fallback: Instant,
}

impl VolumeRetry {
    fn due(&self, now: Instant, available: Available) -> Instant {
        if available.allows(self.limit) {
            self.fallback.min(now)
        } else {
            self.fallback
        }
    }
}

impl Pending {
    fn wake(&mut self, due: Instant, priority: Priority) {
        let slot = &mut self.deadlines[priority as usize];
        *slot = Some(slot.map_or(due, |prior| prior.min(due)));
    }

    // Check availability at each pick. A release need not rewrite deadlines
    // or make every waiter due after another lane has taken the permit.
    fn ready(&self, now: Instant, available: Available) -> Option<(Priority, Instant)> {
        let regular = Priority::ORDER.into_iter().find_map(|priority| {
            self.deadlines[priority as usize]
                .filter(|due| *due <= now)
                .map(|due| (priority, due))
        });
        let volume = self.volume.as_ref().and_then(|retry| {
            let due = retry.due(now, available);
            (due <= now).then_some((retry.priority, due))
        });
        regular.into_iter().chain(volume).min()
    }

    fn due(&self) -> Option<Instant> {
        self.deadlines
            .iter()
            .flatten()
            .copied()
            .chain(self.volume.as_ref().map(|retry| retry.fallback))
            .min()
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
        Some(WaitReason::HostUnknown | WaitReason::Question | WaitReason::PreparingStalled) => {
            (T3_RETRY_DELAY, Priority::Decision)
        }
        Some(
            WaitReason::ForgeUnknown | WaitReason::ForgeBaseChanged | WaitReason::BaseFixPending,
        ) => (FORGE_RETRY, Priority::Decision),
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
        Some(WaitReason::GitHubRunners) => (Duration::from_mins(1), Priority::Decision),
        _ => (RETRY, Priority::Decision),
    }
}

/// Scheduler waits, counted in the test build only. `parked` counts each wait
/// as it begins and `woke` counts each as it ends, so a test can tell that
/// every pass is waiting again.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct WaitCounts {
    pub(crate) parked: std::sync::atomic::AtomicU64,
    pub(crate) woke: std::sync::atomic::AtomicU64,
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

    pub(super) fn defer_volume(
        &mut self,
        id: &str,
        priority: Priority,
        limit: Limit,
        now: Instant,
    ) {
        self.tasks.entry(id.into()).or_default().volume = Some(VolumeRetry {
            limit,
            priority,
            fallback: now + RETRY,
        });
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

    pub(super) fn at_failure_backoff_limit(&self, id: &str) -> bool {
        self.failures
            .get(id)
            .is_some_and(|misses| doubled(*misses, LONG_RETRY) == LONG_RETRY)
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
        available: Available,
    ) -> (Ready<'a>, Ready<'a>) {
        let mut closeout = None;
        let mut ordinary = None;
        let running = self.running.held();
        for (id, pending) in &self.tasks {
            if running.contains(id) {
                continue;
            }
            let Some((priority, due)) = pending.ready(now, available) else {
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

    fn capacity_ready(&self, id: &str, now: Instant, available: Available) -> Option<Priority> {
        if self.running.held().contains(id) {
            return None;
        }
        let (priority, _) = self.tasks.get(id)?.ready(now, available)?;
        (priority != Priority::Closeout).then_some(priority)
    }

    fn take(
        &mut self,
        priority: Priority,
        id: String,
        now: Instant,
        available: Available,
    ) -> DueTask {
        self.served_closeout = priority == Priority::Closeout;
        let depth = self.tasks.len();
        let pending = self.tasks.remove(&id).expect("selected due task");
        let timing = crate::diagnostics::enabled().then(|| {
            let selected_due = pending
                .ready(now, available)
                .expect("selected task is due")
                .1;
            DueTiming {
                due: selected_due.min(pending.due().expect("selected task has a deadline")),
                selected_due,
                depth,
            }
        });
        let claim = self.running.claim(&id).0;
        DueTask {
            id,
            priority,
            timing,
            claim,
        }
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

    #[cfg(test)]
    pub(crate) fn volume_fallback(&self, id: &str) -> Option<Instant> {
        Some(self.tasks.get(id)?.volume.as_ref()?.fallback)
    }

    #[cfg(test)]
    pub(crate) fn volume_priority(&self, id: &str) -> Option<Priority> {
        Some(self.tasks.get(id)?.volume.as_ref()?.priority)
    }

    /// Defer both paged scans until `at`, so that a test window contains no
    /// scan that could retry a task in place of the wake under test.
    #[cfg(test)]
    pub(crate) fn hold_scans_until(&mut self, at: Instant) {
        self.active_scan.at = at;
        self.archive_scan.at = at;
    }

    fn can_wake_capacity(&self, id: &str, now: Instant, available: Available) -> bool {
        if !self.capacity_due(now)
            || self.running.held().contains(id)
            || self.tasks.get(id).is_some_and(|pending| {
                pending
                    .volume
                    .as_ref()
                    .is_some_and(|retry| retry.due(now, available) > now)
                    || pending
                        .ready(now, available)
                        .is_some_and(|(priority, _)| priority == Priority::Closeout)
            })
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
        let available = self.volume.available();
        let (closeout, ordinary) = schedule.ready(now, &waiters, failure.is_some(), available);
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
            let ready = |id: &str| schedule.capacity_ready(id, now, available);
            let candidate = self.capacity_candidate(state, |id| {
                if schedule.can_wake_capacity(id, now, available) {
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
                    let (_, independent) = schedule.ready(now, &waiters, true, available);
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
            let task = state.schedule.take(priority, id, now, available);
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
        let occupancy = state.slot_occupancy_with_reservations()?;
        if occupancy.slots.total >= limits.total {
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
                if weight.0 && occupancy.slots.heavy >= limits.heavy {
                    return None;
                }
                let (project_id, project, repository) =
                    state.settings.project_for_origin(origins.get(id)?)?;
                if project.archived || repository.host_project.is_none() {
                    return None;
                }
                let (running, active_in_flight, last_dispatched) =
                    *projects.entry(project_id).or_insert_with(|| {
                        let mut running = 0_u32;
                        let mut active_in_flight = 0_u32;
                        let mut last_dispatched = (0_u64, 0_u64);
                        for repo in &project.repositories {
                            let origin = repo.origin.to_ascii_lowercase();
                            if let Some(entry) = occupancy.repositories.get(&origin) {
                                running = running.saturating_add(entry.running);
                                active_in_flight =
                                    active_in_flight.saturating_add(entry.active_in_flight);
                                last_dispatched =
                                    last_dispatched.max((entry.last_dispatched_at_ms, 0));
                            }
                            if let Some(&recorded) = state.last_dispatched.get(&origin) {
                                last_dispatched = last_dispatched.max(recorded);
                            }
                        }
                        (running, active_in_flight, last_dispatched)
                    });
                (running < state.settings.project_slots(project_id)).then_some((
                    (
                        priority,
                        running,
                        active_in_flight,
                        last_dispatched,
                        weight,
                        admission,
                        id,
                    ),
                    ready,
                ))
            })
            .collect();
        ranked.sort_unstable_by_key(|(rank, _)| *rank);
        let dispatch_mode = state.dispatch_mode();
        // Read full task state and its gates only as far as the first eligible rank.
        for ((_, _, _, _, _, _, id), ready) in ranked {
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
                || limits.blocks(occupancy.slots, task.weight()).is_some()
                || !dispatch_mode.allows_launch(state.first_launch(&task)?)
                || task.hold().is_some()
                || task.question().is_some()
                || self.task_scope(task.identity()).is_err()
                || state.settings.project_for_task(task.identity()).is_none()
            {
                continue;
            }
            #[cfg(test)]
            state.schedule.ranking_reads.update(|reads| reads + 1);
            if !state.store.is_batch(id)?
                && state.batch_launch_wait(&task)?.is_none()
                && !state.store.dependency_blocked(id)?
                && !state.has_open_usage_decision(&task)?
            {
                return Ok(Some((ready, id)));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use nucleus_core::{
        Action, Authority, Command, Entry, Forge, Head, Identity, Observation, Observed, Task,
        Workspace, profiles::TaskWeight,
    };
    use nucleus_forge::GitHub;
    use nucleus_store::{DispatchMode, DispatchSettings, TaskAdmissionFacts};
    use rusqlite::Connection;

    use super::*;
    use crate::tests::{REPOSITORY, code_task_at_merge, registry_fixture, reservation};

    fn fixture() -> (tempfile::TempDir, Service) {
        registry_fixture(GitHub::new("fixture").unwrap())
    }

    fn task(id: &str, brief: &str) -> Task {
        Task::new(
            Identity {
                id: id.into(),
                reference: id.into(),
                repository: REPOSITORY.into(),
                base: "main".into(),
                entry: Entry::Brief,
                origin_thread: None,
            },
            brief.into(),
            None,
        )
    }

    fn persist(store: &mut Store, task: &Task, prerequisites: &[String]) {
        store
            .create_with_facts(
                task,
                &crate::event("fixture"),
                TaskAdmissionFacts {
                    prerequisites,
                    ..TaskAdmissionFacts::default()
                },
            )
            .expect("persist scheduler task");
    }

    fn cancelled(id: &str) -> Task {
        let mut task = task(
            id,
            "---\nqueue: {notifyOriginOnCloseout: false}\n---\nFixture",
        );
        task.command(
            Command::Cancel,
            &Authority::Operator {
                actor: "fixture".into(),
            },
            &Observation {
                host: Observed::Unknown,
                forge: Observed::Unknown,
                workspace: Observed::Unknown,
            },
        )
        .unwrap();
        task
    }

    fn closing(id: &str, head: &Head) -> (Task, Observation) {
        let (mut task, mut observation) = code_task_at_merge(id, head);
        observation.forge = Observed::Known(Forge::Merged {
            pr: task.pull_request().unwrap().clone(),
            commit: head.clone(),
        });
        observation.workspace = Observed::Known(Workspace::Absent);
        assert_eq!(
            task.reconcile(&observation),
            Action::Advance(Phase::Closing)
        );
        (task, observation)
    }

    fn seed(
        State {
            store,
            schedule,
            capacity_waiters,
            ..
        }: &mut State,
        now: Instant,
    ) {
        schedule.seed(store, now, capacity_waiters);
    }

    fn damage_brief(database: &Connection, id: &str) {
        assert_eq!(
            database
                .execute(
                    "UPDATE tasks SET brief = json_set(brief, '$.text', 42) WHERE id = ?1",
                    [id],
                )
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn unreadable_and_blocked_waiters_preserve_startup_ranking_and_paged_progress() {
        let (_home, service) = fixture();
        let database =
            Connection::open(service.storage.database().path().join("engine.sqlite")).unwrap();
        let mut state = service.state.lock().await;
        let store = &mut state.store;
        for number in 0..SCAN_PAGE {
            persist(
                store,
                &task(
                    &format!("early-{number:02}"),
                    "---\nqueue: {weight: light}\n---\nFixture",
                ),
                &[],
            );
        }
        persist(store, &task("unreadable", "Fixture"), &[]);
        let original = store.row("unreadable").unwrap().unwrap();
        damage_brief(&database, "unreadable");
        persist(
            store,
            &task("late-heavy", "---\nqueue: {weight: heavy}\n---\nFixture"),
            &[],
        );

        let now = state.schedule.next();
        let mut failure = None;
        seed(&mut state, now);
        assert_eq!(
            state.schedule.active_scan.after.as_deref(),
            Some(format!("early-{:02}", SCAN_PAGE - 1).as_str())
        );
        assert!(
            state
                .capacity_waiters
                .iter()
                .all(|key| key.3 != "unreadable")
        );
        assert_eq!(state.schedule.due("unreadable"), Some(now));
        let ready = service
            .take_ready(&mut state, now, &BTreeSet::new(), &mut failure)
            .expect("heavy waiter behind the unreadable row");
        assert_eq!(
            (ready.id.as_str(), ready.priority),
            ("late-heavy", Priority::Decision)
        );
        let visited = BTreeSet::from([ready.id]);
        drop(ready.claim);

        // Only the second page can add these waiters. Both heavy rows rank ahead
        // of the healthy promoted row even after one of their briefs is damaged.
        let heavy = "---\nqueue: {weight: heavy, priority: promoted}\n---\nFixture";
        let normal = "---\nqueue: {priority: promoted}\n---\nFixture";
        persist(&mut state.store, &task("paged-unreadable", heavy), &[]);
        persist(
            &mut state.store,
            &task("paged-blocked", heavy),
            &["early-00".into()],
        );
        persist(&mut state.store, &task("paged-normal", normal), &[]);
        assert_eq!(state.schedule.due("paged-normal"), None);
        let next_page = state.schedule.active_scan.at;
        seed(&mut state, next_page);
        for (id, heavy) in [
            ("paged-unreadable", true),
            ("paged-blocked", true),
            ("paged-normal", false),
        ] {
            assert_eq!(state.schedule.due(id), Some(next_page));
            assert!(state.capacity_waiters.iter().any(|key| {
                key.3 == id && key.0 == Reverse(heavy) && key.1 == QueuePriority::Promoted
            }));
        }
        damage_brief(&database, "paged-unreadable");
        assert!(matches!(
            state.store.row("paged-unreadable"),
            Err(StoreError::UnreadableTask(_))
        ));
        assert!(state.store.dependency_blocked("paged-blocked").unwrap());
        let paged = service
            .take_ready(&mut state, next_page, &visited, &mut failure)
            .expect("eligible task after two unusable candidates");
        assert_eq!(
            (paged.id.as_str(), paged.priority),
            ("paged-normal", Priority::Decision)
        );
        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(
            state.store.row(&paged.id).unwrap().unwrap().task.weight(),
            TaskWeight::Normal
        );

        let unreadable = state
            .store
            .list()
            .unwrap()
            .unreadable
            .into_iter()
            .find(|row| row.identity.id == "unreadable")
            .expect("unreadable row retains its identity");
        assert_eq!(&unreadable.identity, original.task.identity());
        assert_eq!(unreadable.reference, original.reference());
        assert_eq!(unreadable.version, original.version);
    }

    #[tokio::test]
    async fn failed_archive_page_retries_its_cursor_while_active_work_advances() {
        let (_home, service) = fixture();
        let database =
            Connection::open(service.storage.database().path().join("engine.sqlite")).unwrap();
        let mut state = service.state.lock().await;
        for number in 0..=SCAN_PAGE {
            persist(
                &mut state.store,
                &cancelled(&format!("archive-{number:02}")),
                &[],
            );
            persist(
                &mut state.store,
                &task(&format!("active-{number:02}"), "Fixture"),
                &[],
            );
        }
        let now = state.schedule.next();
        seed(&mut state, now);
        assert_eq!(state.capacity_waiters.len(), SCAN_PAGE as usize + 1);
        let schedule = &state.schedule;
        let archive_cursor = schedule.archive_scan.after.clone().unwrap();
        assert_eq!(schedule.archive_scan.at, schedule.active_scan.at);

        let bad_id = format!("archive-{SCAN_PAGE:02}");
        database.pragma_update(None, "foreign_keys", false).unwrap();
        let changed = database
            .execute(
                "UPDATE tasks SET id = CAST(X'80' AS TEXT) WHERE id = ?1",
                [&bad_id],
            )
            .unwrap();
        assert_eq!(changed, 1);
        let next = schedule.active_scan.at;
        seed(&mut state, next);
        let schedule = &state.schedule;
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

        assert_eq!(schedule.active_scan.after, None);
        assert_eq!(schedule.active_scan.at, next + SCAN_INTERVAL);
        let mut visited = BTreeSet::new();
        let mut failure = None;
        for (id, priority) in [
            ("archive-00", Priority::Closeout),
            ("active-00", Priority::Decision),
        ] {
            let ready = service
                .take_ready(&mut state, next, &visited, &mut failure)
                .unwrap();
            assert_eq!((ready.id.as_str(), ready.priority), (id, priority));
            visited.insert(ready.id);
        }
        assert!(failure.is_none(), "{failure:?}");

        database
            .execute(
                "UPDATE tasks SET id = ?1 WHERE id = CAST(X'80' AS TEXT)",
                [&bad_id],
            )
            .unwrap();
        seed(&mut state, next + RETRY - Duration::from_millis(1));
        assert_eq!(state.schedule.due(&bad_id), None);
        seed(&mut state, next + RETRY);
        let schedule = &state.schedule;
        assert_eq!(schedule.due(&bad_id), Some(next + RETRY));
        assert_eq!(schedule.archive_scan.after, None);
        assert_eq!(schedule.archive_scan.misses, 0);
        assert_eq!(schedule.scan_error(), None);
        assert_eq!(schedule.active_scan.at, next + SCAN_INTERVAL);
    }

    #[tokio::test]
    async fn resume_alternates_closeouts_with_independent_work_and_capacity() {
        let (_home, service) = fixture();
        let head = service.fixture().start;
        let (mut running, _, _) = reservation("running", Entry::Brief, &head);
        let instance = running.run().unwrap().launch().instance.clone();
        running.record_send(&instance, 2).unwrap();
        let (closing_task, _) = closing("closing", &head);
        let (mut terminal, observation) = closing("terminal", &head);
        assert!(terminal.finish_close(&observation));

        let mut state = service.state.lock().await;
        state.settings.dispatch = Some(DispatchSettings {
            mode: DispatchMode::Paused,
            total_slots: 1,
            heavy_slots: 1,
            ..DispatchSettings::default()
        });
        persist(&mut state.store, &running, &[]);
        persist(&mut state.store, &closing_task, &[]);
        persist(&mut state.store, &terminal, &[]);
        let waiting: Vec<_> = (0..140)
            .rev()
            .map(|index| format!("queued-{index:03}"))
            .collect();
        for id in &waiting {
            persist(&mut state.store, &task(id, "Fixture"), &[]);
        }
        let now = state.schedule.next();
        seed(&mut state, now);
        assert_eq!(state.capacity_waiters.len(), waiting.len());
        for id in &waiting {
            state.schedule.park(id);
        }
        let resume = now + Duration::from_millis(1);
        state.settings.dispatch.as_mut().unwrap().mode = DispatchMode::Running;
        state.schedule.dispatch_changed(true);
        state.wake_capacity(resume);
        state.schedule.wake("running", resume, Priority::Effect);

        let mut visited = BTreeSet::new();
        let mut failure = None;
        for (id, priority) in [
            ("closing", Priority::Closeout),
            ("running", Priority::Effect),
            ("terminal", Priority::Closeout),
        ] {
            let task = service
                .take_ready(&mut state, resume, &visited, &mut failure)
                .expect("due task");
            assert_eq!((task.id.as_str(), task.priority), (id, priority));
            visited.insert(task.id);
            assert!(state.schedule.capacity_due(resume));
        }
        assert!(
            service
                .take_ready(&mut state, resume, &visited, &mut failure)
                .is_none()
        );
        assert!(!state.schedule.capacity_due(resume));

        state.settings.dispatch.as_mut().unwrap().total_slots = 2;
        state.wake_capacity(resume);
        let ready = service
            .take_ready(&mut state, resume, &visited, &mut failure)
            .expect("the backlog can use the new slot");
        assert_eq!(
            (ready.id.as_str(), ready.priority),
            ("queued-139", Priority::Effect)
        );
        assert!(failure.is_none(), "{failure:?}");
    }

    #[tokio::test]
    async fn earlier_due_tasks_win_over_more_recent_wakes() {
        let (_home, service) = fixture();
        let mut state = service.state.lock().await;
        let now = Instant::now();
        state.schedule.wake("later-id", now, Priority::Decision);
        let later = now + Duration::from_secs(1);
        for number in 0..PASS_BATCH {
            state
                .schedule
                .wake(&format!("first-{number}"), later, Priority::Decision);
        }
        assert_eq!(
            service
                .take_ready(&mut state, later, &BTreeSet::new(), &mut None)
                .map(|task| task.id),
            Some("later-id".into())
        );
    }

    #[tokio::test]
    async fn command_wakes_overtake_backstops_between_task_reads() {
        let (_home, service) = fixture();
        let mut state = service.state.lock().await;
        let now = Instant::now();
        for id in ["refresh-a", "refresh-b", "refresh-c"] {
            state.schedule.wake(id, now, Priority::Refresh);
        }
        let mut visited = BTreeSet::new();
        let first = service
            .take_ready(&mut state, now, &visited, &mut None)
            .expect("first refresh")
            .id;
        assert_eq!(first, "refresh-a");
        visited.insert(first);
        let later = now + Duration::from_secs(1);
        state.schedule.wake("refresh-b", later, Priority::Wake);
        state.schedule.wake("refresh-c", later, Priority::Refresh);
        state.schedule.wake("write", later, Priority::Effect);
        state.schedule.wake("decision", now, Priority::Decision);
        for expected in ["write", "refresh-b", "decision", "refresh-c"] {
            assert_eq!(
                service
                    .take_ready(&mut state, later, &visited, &mut None)
                    .expect("ready task")
                    .id,
                expected
            );
        }
        assert!(
            service
                .take_ready(&mut state, later, &visited, &mut None)
                .is_none()
        );
    }
}
