//! Scheduled backups, trash and scratch sweeps, and archived-thread pruning.

#[cfg(not(test))]
use std::sync::atomic::AtomicBool;
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nucleus_hosts::HostError;
use nucleus_store::{
    DispatchMode, EngineStorage, StorageDirectory, StorageError, Store, StoreError,
};
use nucleus_work::WorkError;
use tokio::time::Instant;

use crate::{Service, ServiceError, now_ms, schedule, scratch, volume};

impl Service {
    #[cfg(not(test))]
    pub(super) fn with_effigy_retirement<'a>(
        &self,
        worktrees: nucleus_work::Worktrees<'a>,
    ) -> nucleus_work::Worktrees<'a> {
        let runtime = tokio::runtime::Handle::current();
        let state = self.state.clone();
        worktrees.with_effigy(Arc::clone(&self.effigy), move |task, result| {
            let mut event = crate::event("effigy_worktree_retire");
            event.detail = serde_json::json!({
                "outcome": result.outcome,
                "detail": result.detail,
            })
            .to_string();
            if result.failed {
                service_log!("{task}: Effigy worktree retirement: {}", event.detail);
            }
            let state = state.clone();
            let task = task.to_owned();
            runtime.spawn(async move {
                if let Err(error) = state.lock().await.store.record_task_effect(&task, &event) {
                    service_log!("{task}: recording Effigy worktree retirement: {error}");
                }
            });
        })
    }

    #[cfg(not(test))]
    pub(super) async fn watch_effigy(&self) {
        // Shutdown drops this future but cannot stop a blocking call, so the drop
        // tells a running sweep to end.
        struct CancelOnDrop(Arc<AtomicBool>);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let cancel = CancelOnDrop(Arc::default());
        let mut ticks = tokio::time::interval(Duration::from_mins(1));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            let effigy = Arc::clone(&self.effigy);
            let cancelled = Arc::clone(&cancel.0);
            let background = self.volume.background.clone();
            let result = tokio::task::spawn_blocking(move || {
                let _operation = background.start("Effigy dead-stack sweep");
                effigy.sweep_due(std::time::SystemTime::now(), &cancelled)
            })
            .await;
            match result {
                Ok(Ok(Some(result))) => service_log!(
                    "Effigy dead-stack sweep: {} {}",
                    result.outcome,
                    result.detail.as_deref().unwrap_or_default()
                ),
                Ok(Ok(None)) => {}
                Ok(Err(error)) => service_log!("Effigy dead-stack sweep scheduling: {error}"),
                Err(error) => service_log!("Effigy dead-stack sweep worker: {error}"),
            }
        }
    }

    pub(super) async fn watch_housekeeping(&self) {
        let mut backup_due = Instant::now();
        let mut ticks = tokio::time::interval(Duration::from_mins(1));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            {
                let mut state = self.state.lock().await;
                if state.archive_shell_retry
                    && let Some(threads) = self
                        .host
                        .open_archive_threads(self.storage.work().path(), None)
                {
                    state.archive_shell_retry = false;
                    self.reopen_terminal_archives(&mut state, threads);
                }
            }
            let backup = async {
                if Instant::now() < backup_due {
                    return;
                }
                let home = self.storage.home().to_owned();
                let database = self.storage.database().clone();
                let isolated = self.storage.backup().clone();
                let background = self.volume.background.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let _operation = background.start("scheduled database backup");
                    let root = EngineStorage::scheduled_directory(&home, &isolated)?;
                    let now = now_ms();
                    if let Some(sequence) = Store::scheduled_backup(&database, &root, now)? {
                        Store::compact_planning_history(&database, sequence, now)?;
                        return Store::needs_incremental_vacuum(&database);
                    }
                    Ok::<_, StoreError>(false)
                })
                .await;
                let result = match result {
                    Ok(Ok(true)) => {
                        let database = self.storage.database().clone();
                        let background = self.volume.background.clone();
                        let _state = self.state.lock().await;
                        tokio::task::spawn_blocking(move || {
                            let _operation = background.start("incremental vacuum conversion");
                            Store::enable_incremental_vacuum(&database).map(|_| ())
                        })
                        .await
                    }
                    Ok(Ok(false)) => Ok(Ok(())),
                    Ok(Err(error)) => Ok(Err(error)),
                    Err(error) => Err(error),
                };
                let failed = match result {
                    Ok(Ok(())) => false,
                    Ok(Err(error)) => {
                        service_log!("scheduled database backup: {error}");
                        true
                    }
                    Err(error) => {
                        service_log!("scheduled database backup worker: {error}");
                        true
                    }
                };
                self.backup_failed.store(failed, Ordering::Release);
                self.storage_changes.send_replace(());
                backup_due = Instant::now() + Duration::from_hours(1);
            };
            let (pruned, ()) = tokio::join!(self.prune_archived_threads(), backup);
            if let Err(error) = pruned {
                service_log!("archived thread housekeeping: {error}");
            }
        }
    }

    pub(super) async fn watch_trash(&self) {
        let mut ticks = tokio::time::interval_at(
            Instant::now() + Duration::from_mins(1),
            Duration::from_mins(1),
        );
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut quarantine_due = Instant::now();
        let cursor = Arc::new(std::sync::Mutex::new(
            nucleus_work::TrashPruneCursor::default(),
        ));
        let scratch_cursor = Arc::new(std::sync::Mutex::new(scratch::RunScratchCursor::default()));
        let mut quarantine_failures = scratch::FailureLog::default();
        loop {
            let retry = self.trash_sweep(Arc::clone(&cursor)).await;
            #[cfg(test)]
            self.trash_swept.notify_one();
            if Instant::now() >= quarantine_due {
                if let Some(failures) = self
                    .prune(
                        "checkout quarantine",
                        self.storage.scratch(),
                        nucleus_work::prune_quarantines,
                    )
                    .await
                {
                    let present: Vec<_> = failures.iter().map(|f| f.entry.clone()).collect();
                    for failure in &failures {
                        if let Some(line) =
                            quarantine_failures.record(&failure.entry, &failure.error)
                        {
                            service_log!("checkout quarantine housekeeping: {line}");
                        }
                    }
                    quarantine_failures.retain_keys(&present);
                }
                self.sweep_run_scratch(Arc::clone(&scratch_cursor)).await;
                #[cfg(not(test))]
                self.sweep_released_test_temp().await;
                quarantine_due = Instant::now() + Duration::from_mins(1);
            }
            tokio::select! {
                _ = ticks.tick() => {}
                () = self.trash_wake.notified() => {}
                () = async {
                    if let Some(delay) = retry {
                        tokio::time::sleep(delay).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    // Only a sweep's own retry wakes here; the tick and the trash
                    // signal are counted separately by the tests that need them.
                    #[cfg(test)]
                    self.trash_retry_wakes.fetch_add(1, Ordering::Release);
                }
            }
        }
    }

    async fn sweep_run_scratch(&self, cursor: Arc<std::sync::Mutex<scratch::RunScratchCursor>>) {
        let runtime = tokio::runtime::Handle::current();
        #[cfg(test)]
        let fixture_census = self.host.fixture_trash_census();
        let _ = self
            .sweep_run_scratch_with(now_ms(), cursor, None, move |root| {
                root.verify().map_err(|_| HostError::Unavailable)?;
                #[cfg(test)]
                if let Some(census) = fixture_census {
                    return Ok(census);
                }
                runtime.block_on(nucleus_hosts::TrashCensus::capture(root.path()))
            })
            .await;
    }

    pub(super) async fn sweep_run_scratch_with(
        &self,
        now_ms: u64,
        cursor: Arc<std::sync::Mutex<scratch::RunScratchCursor>>,
        barge: Option<barge::Barge>,
        capture: impl FnOnce(&StorageDirectory) -> Result<nucleus_hosts::TrashCensus, HostError>
        + Send
        + 'static,
    ) -> Option<scratch::ReclaimReport> {
        let runtime = tokio::runtime::Handle::current();
        let root = self.storage.scratch().clone();
        let state = Arc::clone(&self.state);
        let result = self
            .volume
            .run(
                "run scratch",
                "reclaiming expired run scratch",
                volume::Limit::Change,
                move |custody| {
                    root.verify().map_err(WorkError::from)?;
                    let mut census = None;
                    let mut capture = Some(capture);
                    let mut cursor = cursor.lock().expect("run scratch cursor lock poisoned");
                    scratch::sweep_run_scratch(
                        &root,
                        &custody,
                        now_ms,
                        &mut cursor,
                        barge.as_ref(),
                        |task_id| {
                            runtime.block_on(async {
                                match state
                                    .lock()
                                    .await
                                    .store
                                    .run_scratch_reclaimable_since(task_id)
                                {
                                    Ok(since) => since,
                                    Err(error) => {
                                        service_log!(
                                            "reading run scratch retention for {task_id}: {error}"
                                        );
                                        None
                                    }
                                }
                            })
                        },
                        |path| {
                            if let Some(capture) = capture.take() {
                                census = Some(capture(&root));
                            }
                            matches!(
                                &census,
                                Some(Ok(evidence)) if runtime.block_on(evidence.can_remove(path))
                            )
                        },
                    )
                },
            )
            .await;
        match result {
            Ok(Ok(report)) => {
                if report.removed_directories > 0 || report.reclaimed_bytes > 0 {
                    service_log!(
                        "run scratch housekeeping: removed {} directories, reclaimed {} bytes",
                        report.removed_directories,
                        report.reclaimed_bytes
                    );
                }
                if !report.failures.is_empty() {
                    service_log!("run scratch housekeeping: {}", report.failures.join(", "));
                }
                Some(report)
            }
            Ok(Err(error)) => {
                service_log!("run scratch housekeeping: {error}");
                None
            }
            Err(_) => None,
        }
    }

    #[cfg(not(test))]
    async fn sweep_released_test_temp(&self) {
        let runtime = tokio::runtime::Handle::current();
        self.sweep_released_test_temp_with(None, move |root| {
            runtime.block_on(nucleus_hosts::TrashCensus::capture(root.path()))
        })
        .await;
    }

    pub(super) async fn sweep_released_test_temp_with(
        &self,
        barge: Option<barge::Barge>,
        capture: impl FnOnce(&StorageDirectory) -> Result<nucleus_hosts::TrashCensus, HostError>
        + Send
        + 'static,
    ) {
        let runtime = tokio::runtime::Handle::current();
        let root = self.storage.scratch().clone();
        let state = Arc::clone(&self.state);
        let failure_log = Arc::clone(&self.test_temp_failures);
        let pin_failure_log = Arc::clone(&self.test_temp_pin_failures);
        let result = self
            .volume
            .run(
                "test temp",
                "releasing test scratch",
                volume::Limit::Change,
                move |custody| {
                    root.verify().map_err(WorkError::from)?;
                    let mut census = None;
                    let mut capture = Some(capture);
                    let mut failure_log = failure_log
                        .lock()
                        .expect("test temp failure log lock poisoned");
                    let mut pin_failure_log = pin_failure_log
                        .lock()
                        .expect("test temp pin failure log lock poisoned");
                    let instance_inactive = |instance: &str| {
                        let Some(task) = scratch::task_id_from_instance(instance) else {
                            return false;
                        };
                        runtime.block_on(async {
                            state.lock().await.store.row(task).is_ok_and(|row| {
                                row.is_none_or(|row| {
                                    if row.task.phase().is_terminal() {
                                        return true;
                                    }
                                    let active = row
                                        .task
                                        .run()
                                        .is_some_and(|run| run.launch().instance == instance);
                                    let launching = row.task.next_launch_instance().ok().as_deref()
                                        == Some(instance);
                                    !active && !launching
                                })
                            })
                        })
                    };
                    let mut held = Vec::new();
                    let mut failures = scratch::collect_released_test_temp_with_failures(
                        &root,
                        &custody,
                        &mut failure_log,
                        &instance_inactive,
                        |path| {
                            if let Some(capture) = capture.take() {
                                census = Some(capture(&root));
                            }
                            matches!(
                                &census,
                                Some(Ok(evidence)) if runtime.block_on(evidence.can_release(path))
                            )
                        },
                        |lease| scratch::release_test_temp_attempt(&root, lease, barge.as_ref()),
                        &mut held,
                    )?;
                    // A root the census held stays pinned until a pass releases it.
                    failures.extend(scratch::sweep_stale_test_temp_pins(
                        &root,
                        barge.as_ref(),
                        &mut pin_failure_log,
                        |instance| {
                            !held.iter().any(|held| held == instance) && instance_inactive(instance)
                        },
                    )?);
                    Ok::<_, ServiceError>(failures)
                },
            )
            .await;
        match result {
            Ok(Ok(failures)) => {
                if !failures.is_empty() {
                    service_log!("run test scratch housekeeping: {}", failures.join(", "));
                }
            }
            Ok(Err(error)) => {
                service_log!("run test scratch housekeeping: {error}");
            }
            Err(_) => {}
        }
    }

    /// Yield to allocation, and retry promptly only while trash is making progress.
    async fn trash_sweep(
        &self,
        cursor: Arc<std::sync::Mutex<nucleus_work::TrashPruneCursor>>,
    ) -> Option<Duration> {
        let runtime = tokio::runtime::Handle::current();
        #[cfg(test)]
        let fixture_census = self.host.fixture_trash_census();
        self.trash_sweep_with_census(cursor, move |root| {
            root.verify().map_err(|_| HostError::Unavailable)?;
            #[cfg(test)]
            if let Some(census) = fixture_census {
                return Ok(census);
            }
            runtime.block_on(nucleus_hosts::TrashCensus::capture(root.path()))
        })
        .await
    }

    pub(super) async fn trash_sweep_with_census(
        &self,
        cursor: Arc<std::sync::Mutex<nucleus_work::TrashPruneCursor>>,
        capture: impl FnOnce(&StorageDirectory) -> Result<nucleus_hosts::TrashCensus, HostError>
        + Send
        + 'static,
    ) -> Option<Duration> {
        #[cfg(test)]
        self.trash_sweeps.fetch_add(1, Ordering::Release);
        if !self.checkout_io.pruning_available() {
            #[cfg(test)]
            self.trash_skips.fetch_add(1, Ordering::Release);
            return Some(schedule::RETRY);
        }
        let runtime = tokio::runtime::Handle::current();
        let census_root = self.storage.scratch().clone();
        let cleanup_released = self.checkout_trash_prune_guard();
        let checkout_io = Arc::clone(&self.checkout_io);
        #[cfg(test)]
        let test_now = self.trash_now.load(Ordering::Acquire);
        let result = self
            .prune("checkout trash", self.storage.work(), move |work, now| {
                #[cfg(test)]
                let now = if test_now == 0 { now } else { test_now };
                let mut permit = None;
                let mut busy = false;
                let mut census = None;
                let mut capture = Some(capture);
                let mut cursor = cursor.lock().expect("trash cursor lock poisoned");
                let result = nucleus_work::prune_trash_batch(work, now, &mut cursor, |entry| {
                    if permit.is_none() && !checkout_io.pruning_available() {
                        busy = true;
                        return false;
                    }
                    if !cleanup_released(entry) {
                        return false;
                    }
                    if let Some(capture) = capture.take() {
                        census = Some(capture(&census_root));
                    }
                    let clear = matches!(&census, Some(Ok(census))
                        if runtime.block_on(census.can_remove(entry)));
                    if clear && permit.is_none() {
                        permit = checkout_io.pruning();
                        busy |= permit.is_none();
                    }
                    clear && permit.is_some()
                })?;
                let retry = busy || matches!(census, Some(Err(HostError::Timeout)));
                Ok((result, retry))
            })
            .await?;
        let (result, retry) = result;
        if result.removed_entries > 0 || result.reclaimed_bytes > 0 {
            service_log!(
                "checkout trash housekeeping: removed {} entries, reclaimed {} bytes of checkout files",
                result.removed_entries,
                result.reclaimed_bytes
            );
        }
        if result.verification_skips > 0 {
            service_log!(
                "checkout trash housekeeping: left {} expired entries in place (ownership unverified)",
                result.verification_skips
            );
        }
        if !result.failures.is_empty() {
            service_log!(
                "checkout trash housekeeping: {}",
                result.failures.join(", ")
            );
        }
        if retry {
            Some(schedule::RETRY)
        } else if result.more {
            Some(Duration::from_secs(1))
        } else {
            None
        }
    }

    async fn prune<T: Send + 'static>(
        &self,
        kind: &'static str,
        root: &StorageDirectory,
        job: impl FnOnce(&StorageDirectory, u64) -> Result<T, WorkError> + Send + 'static,
    ) -> Option<T> {
        let root = root.clone();
        let result = self
            .volume
            .run(kind, "pruning", volume::Limit::Change, move |custody| {
                root.verify()?;
                let _step = custody.mutate()?;
                job(&root, now_ms())
            })
            .await;
        match result.map_err(WorkError::from).and_then(|done| done) {
            Ok(value) => Some(value),
            Err(WorkError::Storage(StorageError::CallHeld { .. })) => None,
            Err(error) => {
                service_log!("{kind} housekeeping: {error}");
                None
            }
        }
    }

    pub(super) async fn prune_archived_threads(&self) -> Result<(), ServiceError> {
        if !self.host.can_prune() {
            return Ok(());
        }
        let now = now_ms();
        let (days, owners, refusals) = {
            let state = self.state.lock().await;
            let settings = state.settings.dispatch.clone().unwrap_or_default();
            if settings.mode != DispatchMode::Running
                || !state.store.start_housekeeping(
                    "archived_threads",
                    i64::try_from(now).unwrap_or(i64::MAX),
                    i64::from(settings.thread_retention_interval_hours) * 3_600_000,
                )?
            {
                return Ok(());
            }
            (
                settings.thread_retention_days,
                state.store.prune_owners()?,
                state.store.prune_refusals()?,
            )
        };
        if owners.is_empty() {
            self.state
                .lock()
                .await
                .store
                .finish_housekeeping("archived_threads")?;
            return Ok(());
        }
        let eligible = |id: &str, stamp: i64| {
            refusals.get(&(id.to_owned(), stamp)).copied().unwrap_or(0) < 3
                && owners.get(id).is_some_and(|(_, prior)| {
                    !prior.is_some_and(|(when, attempts)| when == stamp && attempts >= 4)
                })
        };
        let (candidates, mut more) = self
            .host
            .prune_candidates(eligible, now.saturating_sub(u64::from(days) * 86_400_000))
            .await?;
        for write in candidates {
            let task = &owners[&write.thread].0;
            let _fence = self.task_fence(task).await.lock_owned().await;
            #[cfg(test)]
            self.wait_prune_test_gate().await;
            let outcome = self
                .host
                .prune_thread(&write, || {
                    self.claim_archived_prune(task, &write.thread, write.archived_ms)
                })
                .await?;
            if outcome == nucleus_hosts::PruneOutcome::Deferred {
                return Ok(());
            }
            let previous = refusals
                .get(&(write.thread.clone(), write.archived_ms))
                .copied()
                .unwrap_or(0);
            more |= self
                .record_prune_outcome(&write.thread, write.archived_ms, outcome, previous)
                .await?;
        }
        if !more {
            self.state
                .lock()
                .await
                .store
                .finish_housekeeping("archived_threads")?;
        }
        Ok(())
    }

    fn claim_archived_prune(
        &self,
        task: &str,
        thread: &str,
        archived_ms: i64,
    ) -> Result<nucleus_hosts::PruneOutcome, HostError> {
        let Ok(state) = self.state.try_lock() else {
            #[cfg(test)]
            self.prune_busy.notify_one();
            return Ok(nucleus_hosts::PruneOutcome::Busy);
        };
        if state
            .settings
            .dispatch
            .as_ref()
            .is_some_and(|s| s.mode != DispatchMode::Running)
        {
            return Ok(nucleus_hosts::PruneOutcome::Deferred);
        }
        if state.settings.dispatch.as_ref().is_some_and(|s| {
            u64::try_from(archived_ms).unwrap_or(u64::MAX)
                >= now_ms().saturating_sub(u64::from(s.thread_retention_days) * 86_400_000)
        }) {
            return Ok(nucleus_hosts::PruneOutcome::Refused);
        }
        let row = self
            .lookup(&state, task)
            .map_err(|_| HostError::Uncertain)?;
        if !row.task.phase().is_terminal() || row.task.run().is_some() {
            return Ok(nucleus_hosts::PruneOutcome::Refused);
        }
        state
            .store
            .claim_thread_prune(thread, archived_ms)
            .map(|claimed| {
                if claimed {
                    nucleus_hosts::PruneOutcome::Pruned
                } else {
                    nucleus_hosts::PruneOutcome::Refused
                }
            })
            .map_err(|_| HostError::Uncertain)
    }

    #[cfg(test)]
    async fn wait_prune_test_gate(&self) {
        if self.prune_test_gate.load(Ordering::Relaxed) {
            self.prune_ready.notify_one();
            self.prune_continue.notified().await;
        }
    }

    async fn record_prune_outcome(
        &self,
        thread: &str,
        stamp: i64,
        outcome: nucleus_hosts::PruneOutcome,
        previous: i64,
    ) -> Result<bool, ServiceError> {
        let state = self.state.lock().await;
        match outcome {
            nucleus_hosts::PruneOutcome::Pruned => {
                state.store.confirm_thread_prune(thread, stamp)?;
                Ok(false)
            }
            nucleus_hosts::PruneOutcome::Busy => {
                state.store.record_prune_refusal(thread, stamp, true)?;
                Ok(previous + 1 < 3)
            }
            nucleus_hosts::PruneOutcome::Refused => {
                state.store.record_prune_refusal(thread, stamp, false)?;
                Ok(false)
            }
            nucleus_hosts::PruneOutcome::Deferred => Ok(true),
        }
    }
}
