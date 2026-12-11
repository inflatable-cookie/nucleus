use std::{
    future::Future,
    io::Write as _,
    ops::{Deref, DerefMut},
    panic::Location,
    sync::{Arc, LazyLock},
    time::Instant,
};

use serde_json::{Value, json};
use tokio::sync::{Mutex, MutexGuard, OwnedMutexGuard, TryLockError};

use crate::State;

static ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("NUCLEUS_TRACE_SCHEDULER").as_deref() == Ok("1"));

tokio::task_local! {
    static SCHEDULER: ();
}

pub(super) fn enabled() -> bool {
    *ENABLED
}

pub(super) async fn scheduler<F: Future>(work: F) -> F::Output {
    if enabled() {
        SCHEDULER.scope((), work).await
    } else {
        work.await
    }
}

#[cfg(test)]
pub(super) static TEST_LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub(super) fn line(message: std::fmt::Arguments<'_>) {
    let message = message.to_string().replace(['\r', '\n'], " ");
    if log::log_enabled!(target: "nucleus::serve", log::Level::Warn) {
        log::warn!(target: "nucleus::serve", "{message}");
        return;
    }
    let formatted = format!("{} {message}", time::OffsetDateTime::now_utc());
    #[cfg(test)]
    TEST_LINES.lock().unwrap().push(formatted.clone());
    let _ = writeln!(std::io::stderr().lock(), "{formatted}");
}

pub(super) fn record(event: &Value) {
    line(format_args!("nucleus_diagnostic {event}"));
}

pub(super) struct StateMutex(Arc<Mutex<State>>);

impl StateMutex {
    pub(super) fn new(state: State) -> Self {
        Self(Arc::new(Mutex::new(state)))
    }

    /// A guard with no borrow, for a lock that travels into a host call.
    #[track_caller]
    pub(super) fn lock_owned(&self) -> impl Future<Output = OwnedStateGuard> + Send + use<> {
        let operation = enabled().then_some("send_check");
        let site = Location::caller();
        let state = Arc::clone(&self.0);
        async move {
            let started = operation.map(|operation| (operation, site, Instant::now()));
            let guard = state.lock_owned().await;
            OwnedStateGuard {
                guard: Some(guard),
                timing: started.map(LockTiming::acquired),
            }
        }
    }

    #[track_caller]
    pub(super) fn lock(&self) -> impl Future<Output = StateGuard<'_>> {
        self.acquire(
            SCHEDULER.try_with(|()| "scheduler").ok(),
            Location::caller(),
        )
    }

    #[track_caller]
    pub(super) fn lock_for_detail(&self) -> impl Future<Output = StateGuard<'_>> {
        self.acquire(Some("acp_detail"), Location::caller())
    }

    #[track_caller]
    pub(super) fn lock_for_list(&self) -> impl Future<Output = StateGuard<'_>> {
        self.acquire(enabled().then_some("task_list"), Location::caller())
    }

    async fn acquire(
        &self,
        operation: Option<&'static str>,
        site: &'static Location<'static>,
    ) -> StateGuard<'_> {
        let started = operation.map(|operation| (operation, site, Instant::now()));
        let guard = self.0.lock().await;
        StateGuard::new(guard, started)
    }

    #[track_caller]
    pub(super) fn try_lock(&self) -> Result<StateGuard<'_>, TryLockError> {
        let started = SCHEDULER
            .try_with(|()| ("scheduler", Location::caller(), Instant::now()))
            .ok();
        self.0
            .try_lock()
            .map(|guard| StateGuard::new(guard, started))
    }
}

pub(super) struct StateGuard<'a> {
    guard: Option<MutexGuard<'a, State>>,
    timing: Option<LockTiming>,
}

struct LockTiming {
    operation: &'static str,
    site: &'static Location<'static>,
    wait_us: u128,
    acquired: Instant,
}

impl LockTiming {
    fn acquired(
        (operation, site, started): (&'static str, &'static Location<'static>, Instant),
    ) -> Self {
        let acquired = Instant::now();
        Self {
            operation,
            site,
            wait_us: acquired.duration_since(started).as_micros(),
            acquired,
        }
    }

    /// Release the guard, then report how long the lock was waited for and held.
    fn release<T>(timing: Option<&Self>, guard: Option<T>) {
        let hold_us = timing.map(|timing| timing.acquired.elapsed().as_micros());
        drop(guard);
        if let Some((timing, hold_us)) = timing.zip(hold_us)
            && (timing.operation != "acp_detail" || timing.wait_us + hold_us > 2_000_000)
        {
            record(&json!({
                "kind": "state_lock",
                "operation": timing.operation,
                "file": timing.site.file(),
                "line": timing.site.line(),
                "wait_us": timing.wait_us,
                "hold_us": hold_us,
            }));
        }
    }
}

impl<'a> StateGuard<'a> {
    fn new(
        guard: MutexGuard<'a, State>,
        started: Option<(&'static str, &'static Location<'static>, Instant)>,
    ) -> Self {
        Self {
            guard: Some(guard),
            timing: started.map(LockTiming::acquired),
        }
    }
}

impl Deref for StateGuard<'_> {
    type Target = State;

    fn deref(&self) -> &State {
        self.guard.as_deref().expect("state held until guard drop")
    }
}

impl DerefMut for StateGuard<'_> {
    fn deref_mut(&mut self) -> &mut State {
        self.guard
            .as_deref_mut()
            .expect("state held until guard drop")
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        LockTiming::release(self.timing.as_ref(), self.guard.take());
    }
}

/// An owned guard, timed like [`StateGuard`].
pub(super) struct OwnedStateGuard {
    guard: Option<OwnedMutexGuard<State>>,
    timing: Option<LockTiming>,
}

impl Deref for OwnedStateGuard {
    type Target = State;

    fn deref(&self) -> &State {
        self.guard.as_deref().expect("state held until guard drop")
    }
}

impl Drop for OwnedStateGuard {
    fn drop(&mut self) {
        LockTiming::release(self.timing.as_ref(), self.guard.take());
    }
}
