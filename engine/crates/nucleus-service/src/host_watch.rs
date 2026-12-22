//! Native thread hints and the cached host state.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use nucleus_hosts::{RowChildren, T3_RETRY_DELAY, ThreadHint};
use nucleus_store::StoreError;
use nucleus_work::checkout_path;
use tokio::{sync::mpsc, time::Instant};

use crate::{Service, State, schedule::Priority, web};

impl Service {
    /// Keep the board theme current from the host's config stream. Board reads
    /// use the cached value only; a dropped stream reconnects after the host delay.
    pub(super) async fn watch_theme(&self) {
        loop {
            self.host.wait_for_requests().await;
            let _ = self.host.watch_theme(&self.theme).await;
            tokio::time::sleep(T3_RETRY_DELAY).await;
        }
    }

    pub(super) async fn watch_thread_hints(&self) {
        loop {
            self.host.wait_for_requests().await;
            let (sender, mut hints) = mpsc::channel(128);
            let inbox = self.native_inbox.as_ref();
            let watch = self.host.watch_threads(
                &sender,
                Some(self.acp_provider()),
                inbox.map(|_| nucleus_hosts::INBOX_THREAD),
            );
            tokio::pin!(watch);
            let outcome = loop {
                tokio::select! {
                    result = &mut watch => break result,
                    Some(hint) = hints.recv() => self.wake_from_host(hint).await,
                }
            };
            if let Some(inbox) = inbox {
                inbox.host_stream_ended(outcome);
            }
            {
                let mut state = self.state.lock().await;
                self.set_cached_host(&mut state, web::CachedHost::Unavailable);
                state.invalidate_planner_authority();
                if !state.enrolled_planners.is_empty() {
                    state.enrolled_planners.clear();
                    self.planner_routes_changed(&mut state);
                }
                for seen in state
                    .thread_tasks
                    .values_mut()
                    .flat_map(|threads| threads.values_mut())
                {
                    seen.seen = None;
                }
            }
            tokio::time::sleep(T3_RETRY_DELAY).await;
        }
    }

    pub(super) async fn wake_from_host(&self, hint: ThreadHint) {
        if let Some(inbox) = &self.native_inbox
            && hint.thread == nucleus_hosts::INBOX_THREAD
        {
            if hint.synchronized()
                && let Some(identity) = self.host.runtime_identity()
            {
                inbox.host_synchronized(identity);
            }
            inbox.wake();
        }
        let reopened = (!hint.closed())
            .then(|| {
                self.host.open_archive_threads(
                    self.storage.work().path(),
                    (!hint.synchronized()).then_some(hint.thread.as_str()),
                )
            })
            .flatten();
        let mut state = self.state.lock().await;
        self.set_cached_host(&mut state, web::CachedHost::Reachable);
        if let Some(threads) = reopened {
            self.reopen_terminal_archives(&mut state, threads);
        }
        match state.store.wake_delivery_snooze(&hint.thread) {
            Ok(true) => self.title_wake.notify_one(),
            Ok(false) => {}
            Err(error) => service_log!("operator snooze shell update: {error}"),
        }
        if state.invalidate_enrolled_planner(&hint) {
            self.planner_routes_changed(&mut state);
        }
        let State {
            thread_tasks,
            schedule,
            ..
        } = &mut *state;
        let now = Instant::now();
        let mut reported = BTreeSet::new();
        for (id, threads) in thread_tasks {
            if hint
                .parent_thread()
                .is_some_and(|parent| threads.contains_key(parent))
            {
                self.title_wake.notify_one();
            }
            if let Some(tracked) = threads.get_mut(&hint.thread) {
                let prior = tracked.seen.as_ref();
                if tracked.role && prior != Some(&hint) {
                    self.title_wake.notify_one();
                }
                if (tracked.due || tracked.role) && prior != Some(&hint) {
                    if tracked.reported {
                        reported.insert(id.clone());
                    } else {
                        schedule.wake(id, now, Priority::Decision);
                        self.wake.notify_one();
                    }
                }
                tracked.seen = Some(hint.clone());
            } else if hint.synchronized() && threads.values().any(|tracked| tracked.reported) {
                reported.insert(id.clone());
            }
        }
        self.wake_reported_roles(&mut state, &hint, reported, now);
    }

    fn wake_reported_roles(
        &self,
        state: &mut State,
        hint: &ThreadHint,
        mut reported: BTreeSet<String>,
        now: Instant,
    ) {
        if hint.synchronized() {
            // The shell can synchronize before the first scheduler pass and its
            // paged scan. Recover reports committed by the previous process.
            match state.store.reported_run_ids() {
                Ok(ids) => reported.extend(ids),
                Err(error) => service_log!("reported runs at shell synchronization: {error}"),
            }
        }
        for id in reported {
            let Ok(row) = self.lookup(state, &id) else {
                continue;
            };
            let wait = state.wait_reason(&id);
            if let Some(run) = row.task.run().filter(|run| run.revoked()) {
                if self.host.reported_turn(run) == RowChildren::Quiet {
                    state.schedule.wake(&id, now, Priority::Effect);
                    self.wake.notify_one();
                }
                continue;
            }
            let settling = crate::idle::settling_wait(wait);
            let turn = self.reported_turn(state, &row.task);
            if settling && let Err(error) = state.observe_idle(&row.task, wait, false, turn) {
                service_log!("{id}: idle time: {error}");
            }
            if !hint.synchronized() || settling && turn != RowChildren::Active {
                let priority = if settling && turn == RowChildren::Quiet {
                    Priority::Effect.for_phase(row.task.phase())
                } else {
                    Priority::Decision
                };
                state.schedule.wake(&id, now, priority);
                self.wake.notify_one();
            }
        }
    }

    pub(super) fn reopen_terminal_archives(
        &self,
        state: &mut State,
        threads: Vec<(String, PathBuf)>,
    ) {
        let root = self.storage.work().path();
        for (thread, checkout) in threads {
            let recorded = match state.store.settled_archive_tasks_for_checkout(&checkout) {
                Ok(rows) => rows,
                Err(error) => {
                    state.archive_shell_retry = true;
                    service_log!("terminal archive shell recovery: {error}");
                    continue;
                }
            };
            if !recorded.is_empty() {
                for (id, _repository, version) in recorded {
                    let result = (|| -> Result<bool, StoreError> {
                        let parent =
                            nucleus_hosts::parent_thread_for_task(&checkout, &id) == thread;
                        let Some((_, current_version)) =
                            state.store.settled_archive_binding(&id, &thread, parent)?
                        else {
                            return Ok(false);
                        };
                        Ok(current_version == version
                            && state.store.set_archive_settled(&id, version, false)?)
                    })();
                    match result {
                        Ok(true) => {
                            state.schedule.wake(&id, Instant::now(), Priority::Closeout);
                            self.wake.notify_one();
                        }
                        Ok(false) => {}
                        Err(error) => {
                            state.archive_shell_retry = true;
                            service_log!("terminal archive shell recovery: {error}");
                        }
                    }
                }
                continue;
            }
            // Fallback for legacy tasks that have no recorded checkout_path.
            let Some(name) = checkout.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let nested;
            let id = if let Some(id) = name.strip_prefix("ns-") {
                id
            } else if let Some(parent) = checkout
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix("ns-"))
            {
                nested = format!("{parent}-{name}");
                &nested
            } else {
                continue;
            };
            let result = (|| -> Result<bool, StoreError> {
                let parent = nucleus_hosts::parent_thread_for_task(&checkout, id) == thread;
                let Some((repository, version)) =
                    state.store.settled_archive_binding(id, &thread, parent)?
                else {
                    return Ok(false);
                };
                Ok(checkout == checkout_path(root, &repository, id)
                    && state.store.set_archive_settled(id, version, false)?)
            })();
            match result {
                Ok(true) => {
                    state.schedule.wake(id, Instant::now(), Priority::Closeout);
                    self.wake.notify_one();
                }
                Ok(false) => {}
                Err(error) => {
                    state.archive_shell_retry = true;
                    service_log!("terminal archive shell recovery: {error}");
                }
            }
        }
    }

    fn set_cached_host(&self, state: &mut State, status: web::CachedHost) {
        if state.settings.host != status {
            state.settings.host = status;
            state.refresh_allowance_clock();
            self.settings_changes.send_replace(());
        }
    }
}
