//! Barge-backed run scratch roots and 7-day post-close housekeeping.

use std::{
    ffi::OsString,
    fs,
    io::{self, ErrorKind},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use nucleus_store::{StorageDirectory, StoreError};
use serde::{Deserialize, Serialize};

use super::{
    RUN_CLAIM_MARKER, TestTemp, claim,
    dir_tree::{
        FailureLog, RemoveOutcome, evict_barge_with_repair, remove_dir_with_marker,
        repair_dir_permissions,
    },
    relative_path, write_owned,
};
use crate::ServiceError;

pub(super) const LEASES: &str = "run-scratch-leases";
// Barge can sweep an allocation left unrecorded by a crash. A recorded run
// root is pinned before any role can use it.
const ORPHAN_TTL: Duration = Duration::from_hours(168);
pub(crate) const RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
const SWEEP_BATCH_TIME: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunScratch {
    pub(crate) path: PathBuf,
    pub(crate) barge_root_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct BargeRunRoot {
    pub(super) area_key: String,
    pub(super) id: String,
    pub(super) path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RunLease {
    instance: String,
    root: BargeRunRoot,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    evicting: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReclaimReport {
    pub(crate) removed_directories: usize,
    pub(crate) reclaimed_bytes: u64,
    pub(crate) failures: Vec<String>,
}

#[derive(Debug, Default)]
pub(crate) struct RunScratchCursor {
    barge_after: Option<OsString>,
    legacy_after: Option<OsString>,
    barge_failures: FailureLog,
    legacy_failures: FailureLog,
}

fn record_failure(
    failures: &mut FailureLog,
    key: &std::ffi::OsStr,
    error: &str,
    report: &mut ReclaimReport,
) {
    if let Some(line) = failures.record(key, error) {
        report.failures.push(line);
    }
}

pub(crate) fn task_id_from_instance(instance: &str) -> Option<&str> {
    instance
        .strip_prefix("task-")
        .and_then(|rest| rest.rsplit_once("-run-"))
        .map(|(task, _)| task)
}

fn scratch_volume<'a>(
    volumes: &'a [barge::Volume],
    scratch_root: &Path,
) -> Option<&'a barge::Volume> {
    volumes
        .iter()
        .filter(|volume| {
            let spec = volume.spec();
            spec.ram.is_none()
                && spec.mount != Path::new("/")
                && scratch_root.starts_with(&spec.mount)
        })
        .max_by_key(|volume| volume.spec().mount.components().count())
}

fn allocate_barge_root(
    barge: &barge::Barge,
    scratch_root: &Path,
    label: &str,
) -> Result<BargeRunRoot, String> {
    let volumes = barge.volumes().map_err(|error| error.to_string())?;
    let volume = scratch_volume(&volumes, scratch_root)
        .ok_or_else(|| "no Barge volume registered for configured scratch".to_owned())?;
    let (area, created) = barge
        .scratch_preferred(&[volume.name()], "nucleus", label, ORPHAN_TTL)
        .map_err(|error| error.to_string())?;
    let path = &created.path;
    if !path.starts_with(&volume.spec().mount)
        || !path.is_absolute()
        || !path
            .canonicalize()
            .is_ok_and(|canonical| canonical == *path)
        || !path.is_dir()
    {
        return Err("Barge run scratch path check failed".to_owned());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("setting run scratch permissions failed: {error}"))?;
    let area_key = area.area().key().label();
    Ok(BargeRunRoot {
        area_key,
        id: created.id,
        path: created.path,
    })
}

fn pin_barge_root(barge: &barge::Barge, root: &BargeRunRoot) -> Result<(), String> {
    barge
        .find_area(&root.area_key)
        .and_then(|area| area.pin(&root.id, "Nucleus run scratch"))
        .map_err(|error| error.to_string())
}

fn record_lease(path: &Path, lease: &RunLease) -> Result<(), ServiceError> {
    let directory = path.parent().ok_or(ServiceError::Ticket)?;
    let bytes = serde_json::to_vec(lease).map_err(StoreError::from)?;
    write_owned(directory, path, &bytes, 0o600)?;
    nucleus_core::durability::sync_all(&fs::File::open(directory)?)?;
    Ok(())
}

pub(super) fn read_lease(
    root: &StorageDirectory,
    instance: &str,
) -> Result<Option<BargeRunRoot>, ServiceError> {
    let relative = relative_path(instance);
    let label = relative
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(ServiceError::Ticket)?;
    let lease_path = root.path().join(LEASES).join(label);
    match fs::read(&lease_path) {
        Ok(bytes) => {
            let lease: RunLease = serde_json::from_slice(&bytes).map_err(StoreError::from)?;
            if lease.instance != instance {
                return Err(ServiceError::RunScratchConflict);
            }
            Ok(Some(lease.root))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(test))]
pub(crate) fn prepare_run_scratch(
    root: &StorageDirectory,
    instance: &str,
) -> Result<RunScratch, ServiceError> {
    prepare_run_scratch_with(
        root,
        instance,
        |scratch_root, label| {
            let barge = barge::Barge::open().map_err(|error| error.to_string())?;
            allocate_barge_root(&barge, scratch_root, label)
        },
        |barge_root| {
            let barge = barge::Barge::open().map_err(|error| error.to_string())?;
            pin_barge_root(&barge, barge_root)
        },
    )
}

#[cfg(test)]
pub(crate) fn prepare_run_scratch(
    root: &StorageDirectory,
    instance: &str,
) -> Result<RunScratch, ServiceError> {
    let legacy = root.path().join(relative_path(instance));
    super::allocate(root, instance, &legacy)?;
    Ok(RunScratch {
        path: legacy,
        barge_root_id: None,
    })
}

#[cfg(test)]
pub(crate) fn prepare_run_scratch_with_barge(
    root: &StorageDirectory,
    instance: &str,
    barge: &barge::Barge,
) -> Result<RunScratch, ServiceError> {
    prepare_run_scratch_with(
        root,
        instance,
        |scratch_root, label| allocate_barge_root(barge, scratch_root, label),
        |barge_root| pin_barge_root(barge, barge_root),
    )
}

fn prepare_run_scratch_with(
    root: &StorageDirectory,
    instance: &str,
    select: impl FnOnce(&Path, &str) -> Result<BargeRunRoot, String>,
    pin: impl FnOnce(&BargeRunRoot) -> Result<(), String>,
) -> Result<RunScratch, ServiceError> {
    let relative = relative_path(instance);
    let label = relative
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(ServiceError::Ticket)?;
    let lease_path = root.path().join(LEASES).join(label);
    if let Some(existing) = read_lease(root, instance)? {
        if existing.path.is_dir() {
            // A prior attempt may have crashed after writing the lease and
            // before pinning completed; re-pin idempotently before reuse.
            pin(&existing).map_err(|reason| {
                io::Error::other(format!("Barge run scratch pin failed: {reason}"))
            })?;
            claim(&existing.path, instance)?;
            return Ok(RunScratch {
                path: existing.path,
                barge_root_id: Some(existing.id),
            });
        }
        // Recorded Barge root disappeared before reservation completed; drop the
        // stale lease so this run can allocate cleanly.
        let _ = fs::remove_file(&lease_path);
    }
    let barge_root = select(root.path(), label).map_err(|reason| {
        io::Error::other(format!("Barge run scratch allocation failed: {reason}"))
    })?;
    root.ensure_child(Path::new(LEASES))?;
    let lease = RunLease {
        instance: instance.to_owned(),
        root: barge_root.clone(),
        evicting: false,
    };
    record_lease(&lease_path, &lease)?;
    nucleus_core::durability::sync_all(&fs::File::open(root.path())?)?;
    // Keep the recorded lease on pin failure so retry re-pins the same root
    // instead of leaking a second Barge allocation.
    pin(&barge_root)
        .map_err(|reason| io::Error::other(format!("Barge run scratch pin failed: {reason}")))?;
    claim(&barge_root.path, instance)?;
    Ok(RunScratch {
        path: barge_root.path,
        barge_root_id: Some(barge_root.id),
    })
}

enum EvictionOutcome {
    Pending {
        pin_restored: bool,
        failure: Option<String>,
    },
    AlreadyRemoved,
    Evicted(u64),
}

enum RestoreOutcome {
    Restored,
    AlreadyRemoved,
    Failed(String),
}

fn restore_barge_pin(
    barge: &barge::Barge,
    root: &BargeRunRoot,
    pin: &mut impl FnMut(&barge::Area, &str) -> Result<(), String>,
) -> RestoreOutcome {
    if !root.area_key.starts_with("scratch-") || !root.area_key.ends_with("/nucleus") {
        return RestoreOutcome::Failed("invalid Barge area key".into());
    }
    let area = match barge.find_area(&root.area_key) {
        Ok(area) => area,
        Err(error) => return RestoreOutcome::Failed(error.to_string()),
    };
    match pin(&area, &root.id) {
        Ok(()) => RestoreOutcome::Restored,
        Err(error) => {
            let missing_in_barge = area
                .list_without_bytes()
                .is_ok_and(|listing| listing.get(&root.id).is_none());
            let missing_on_disk = matches!(
                root.path.symlink_metadata(),
                Err(io_error) if io_error.kind() == ErrorKind::NotFound
            );
            if missing_in_barge && missing_on_disk {
                RestoreOutcome::AlreadyRemoved
            } else {
                RestoreOutcome::Failed(error)
            }
        }
    }
}

fn ensure_pinned_pending(
    area: &barge::Area,
    root_id: &str,
    already_pinned: bool,
    pin: &mut impl FnMut(&barge::Area, &str) -> Result<(), String>,
) -> EvictionOutcome {
    if already_pinned {
        return EvictionOutcome::Pending {
            pin_restored: true,
            failure: None,
        };
    }
    match pin(area, root_id) {
        Ok(()) => EvictionOutcome::Pending {
            pin_restored: true,
            failure: None,
        },
        Err(error) => EvictionOutcome::Pending {
            pin_restored: false,
            failure: Some(format!("failed to restore pin: {error}")),
        },
    }
}

fn pending_after_failed_evict(
    area: &barge::Area,
    root_id: &str,
    failure: Option<String>,
    pin: &mut impl FnMut(&barge::Area, &str) -> Result<(), String>,
) -> EvictionOutcome {
    match pin(area, root_id) {
        Ok(()) => EvictionOutcome::Pending {
            pin_restored: true,
            failure,
        },
        Err(pin_error) => EvictionOutcome::Pending {
            pin_restored: false,
            failure: Some(match failure {
                Some(failure) => format!("{failure}; failed to restore pin: {pin_error}"),
                None => format!("failed to restore pin: {pin_error}"),
            }),
        },
    }
}

fn evict_barge_run_root(
    barge: &barge::Barge,
    root: &BargeRunRoot,
    pin: &mut impl FnMut(&barge::Area, &str) -> Result<(), String>,
) -> EvictionOutcome {
    if !root.area_key.starts_with("scratch-") || !root.area_key.ends_with("/nucleus") {
        return EvictionOutcome::Pending {
            pin_restored: false,
            failure: None,
        };
    }
    let Ok(area) = barge.find_area(&root.area_key) else {
        return EvictionOutcome::Pending {
            pin_restored: false,
            failure: None,
        };
    };
    let Ok(listing) = area.list_without_bytes() else {
        return EvictionOutcome::Pending {
            pin_restored: false,
            failure: None,
        };
    };
    let Some(listed) = listing.get(&root.id) else {
        return if matches!(
            root.path.symlink_metadata(),
            Err(error) if error.kind() == ErrorKind::NotFound
        ) {
            EvictionOutcome::AlreadyRemoved
        } else {
            EvictionOutcome::Pending {
                pin_restored: false,
                failure: None,
            }
        };
    };
    if listed.path != root.path {
        return EvictionOutcome::Pending {
            pin_restored: false,
            failure: None,
        };
    }
    if listed.held {
        return ensure_pinned_pending(&area, &root.id, listed.pinned, pin);
    }
    // Acquire an exclusive Barge hold before unpinning so a held root is never
    // unpinned and no concurrent Barge expiry sweep can race with unpin.
    let Ok(Some(probe)) = area.try_hold_once(&root.id, barge::Mode::Exclusive) else {
        return ensure_pinned_pending(&area, &root.id, listed.pinned, pin);
    };
    if listed.pinned && area.unpin(&root.id).is_err() {
        drop(probe);
        return EvictionOutcome::Pending {
            pin_restored: true,
            failure: None,
        };
    }
    drop(probe);
    match evict_barge_with_repair(&area, &root.id, &root.path) {
        Ok(eviction)
            if eviction.deleted
                && eviction.area == root.area_key
                && eviction.id == root.id
                && eviction.path == root.path =>
        {
            EvictionOutcome::Evicted(eviction.bytes)
        }
        Ok(eviction) => {
            let reason = eviction
                .kept_reason
                .unwrap_or_else(|| "eviction left root in place".into());
            pending_after_failed_evict(&area, &root.id, Some(reason), pin)
        }
        Err(error) => {
            let failure = (error.kind() == barge::ErrorKind::Io).then(|| error.to_string());
            pending_after_failed_evict(&area, &root.id, failure, pin)
        }
    }
}

fn run_dir_clear(
    dir_path: &Path,
    can_remove: &mut impl FnMut(&Path) -> bool,
) -> Result<bool, ServiceError> {
    if !can_remove(dir_path) {
        return Ok(false);
    }
    let external = TestTemp::read(dir_path)?.and_then(TestTemp::external_path);
    if let Some(target) = external.as_deref()
        && !matches!(target.try_exists(), Ok(false))
        && !can_remove(target)
    {
        return Ok(false);
    }
    if let Ok(link_target) = fs::read_link(dir_path.join("tmp")) {
        let resolved = if link_target.is_absolute() {
            link_target
        } else {
            dir_path.join(link_target)
        };
        if !matches!(resolved.try_exists(), Ok(false)) {
            let Ok(canonical) = fs::canonicalize(&resolved) else {
                return Ok(false);
            };
            if external.as_deref() != Some(canonical.as_path()) && !can_remove(&canonical) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn sorted_run_keys(directory: &Path, want_dir: bool) -> Result<Vec<OsString>, ServiceError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut keys = Vec::new();
    for entry in entries {
        let entry = entry?;
        let key = entry.file_name();
        let file_type = entry.file_type()?;
        let kind_ok = if want_dir {
            file_type.is_dir()
        } else {
            file_type.is_file()
        };
        if kind_ok && is_run_key(&key) {
            keys.push(key);
        }
    }
    keys.sort();
    Ok(keys)
}

/// Reclaim Barge-managed run roots and legacy `r/<digest>` run directories whose
/// tasks have been Done or Cancelled for at least 7 days with no open cleanup
/// obligation and no active processes.
pub(crate) fn sweep_run_scratch(
    root: &StorageDirectory,
    custody: &nucleus_work::Custody,
    now_ms: u64,
    cursor: &mut RunScratchCursor,
    barge: Option<&barge::Barge>,
    reclaimable_since: impl FnMut(&str) -> Option<u64>,
    can_remove: impl FnMut(&Path) -> bool,
) -> Result<ReclaimReport, ServiceError> {
    sweep_run_scratch_with_budget(
        root,
        custody,
        now_ms,
        cursor,
        SWEEP_BATCH_TIME,
        barge,
        reclaimable_since,
        can_remove,
    )
}

fn default_restore_pin(area: &barge::Area, id: &str) -> Result<(), String> {
    area.pin(id, "Nucleus run scratch")
        .map_err(|error| error.to_string())
}

#[expect(
    clippy::too_many_arguments,
    reason = "budget and cursor seams let tests exercise bounded backlog rotation deterministically"
)]
fn sweep_run_scratch_with_budget(
    root: &StorageDirectory,
    custody: &nucleus_work::Custody,
    now_ms: u64,
    cursor: &mut RunScratchCursor,
    budget: Duration,
    barge: Option<&barge::Barge>,
    reclaimable_since: impl FnMut(&str) -> Option<u64>,
    can_remove: impl FnMut(&Path) -> bool,
) -> Result<ReclaimReport, ServiceError> {
    sweep_run_scratch_with_hooks(
        root,
        custody,
        now_ms,
        cursor,
        budget,
        None,
        barge,
        reclaimable_since,
        can_remove,
        default_restore_pin,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "hooks let tests inject restore-pin failures and entry caps without wall-clock races"
)]
fn sweep_run_scratch_with_hooks(
    root: &StorageDirectory,
    custody: &nucleus_work::Custody,
    now_ms: u64,
    cursor: &mut RunScratchCursor,
    budget: Duration,
    max_entries_per_phase: Option<usize>,
    barge: Option<&barge::Barge>,
    mut reclaimable_since: impl FnMut(&str) -> Option<u64>,
    mut can_remove: impl FnMut(&Path) -> bool,
    mut restore_pin: impl FnMut(&barge::Area, &str) -> Result<(), String>,
) -> Result<ReclaimReport, ServiceError> {
    let mut report = ReclaimReport::default();
    sweep_barge_leases(
        root,
        custody,
        now_ms,
        &mut cursor.barge_after,
        &mut cursor.barge_failures,
        budget,
        max_entries_per_phase,
        barge,
        &mut reclaimable_since,
        &mut can_remove,
        &mut restore_pin,
        &mut report,
    )?;
    sweep_legacy_directories(
        root,
        custody,
        now_ms,
        &mut cursor.legacy_after,
        &mut cursor.legacy_failures,
        budget,
        max_entries_per_phase,
        &mut reclaimable_since,
        &mut can_remove,
        &mut report,
    )?;
    Ok(report)
}

fn open_barge_for_sweep<'a>(
    barge: Option<&'a barge::Barge>,
    opened: &'a mut Option<barge::Barge>,
) -> Option<&'a barge::Barge> {
    if let Some(barge) = barge {
        return Some(barge);
    }
    if cfg!(test) {
        return None;
    }
    if opened.is_none() {
        *opened = barge::Barge::open().ok();
    }
    opened.as_ref()
}

fn remove_lease_file(leases: &Path, entry_path: &Path) -> Result<(), ServiceError> {
    match fs::remove_file(entry_path) {
        Ok(()) => nucleus_core::durability::sync_all(&fs::File::open(leases)?)?,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "re-pinning an interrupted eviction shares the sweep's lease and custody state"
)]
fn recover_evicting_lease(
    root: &StorageDirectory,
    custody: &nucleus_work::Custody,
    leases: &Path,
    entry_path: &Path,
    key: &std::ffi::OsStr,
    lease: &mut RunLease,
    active_barge: &barge::Barge,
    restore_pin: &mut impl FnMut(&barge::Area, &str) -> Result<(), String>,
    failures: &mut FailureLog,
    report: &mut ReclaimReport,
) -> Result<(), ServiceError> {
    root.verify().map_err(nucleus_work::WorkError::from)?;
    let _step = custody.mutate().map_err(nucleus_work::WorkError::from)?;
    match restore_barge_pin(active_barge, &lease.root, restore_pin) {
        RestoreOutcome::Restored => {
            lease.evicting = false;
            record_lease(entry_path, lease)?;
            failures.clear(key);
        }
        RestoreOutcome::AlreadyRemoved => {
            remove_lease_file(leases, entry_path)?;
            failures.clear(key);
        }
        RestoreOutcome::Failed(error) => {
            record_failure(
                failures,
                key,
                &format!("failed to restore pin: {error}"),
                report,
            );
        }
    }
    Ok(())
}

fn lease_clear_for_eviction(
    lease: &RunLease,
    key: &std::ffi::OsStr,
    now_ms: u64,
    reclaimable_since: &mut impl FnMut(&str) -> Option<u64>,
    can_remove: &mut impl FnMut(&Path) -> bool,
    failures: &mut FailureLog,
    report: &mut ReclaimReport,
) -> bool {
    let eligible = task_id_from_instance(&lease.instance)
        .and_then(reclaimable_since)
        .is_some_and(|closed_at| now_ms.saturating_sub(closed_at) >= RETENTION_MS);
    if !eligible {
        return false;
    }
    match lease.root.path.try_exists() {
        Ok(true) => match run_dir_clear(&lease.root.path, can_remove) {
            Ok(clear) => clear,
            Err(error) => {
                record_failure(failures, key, &error.to_string(), report);
                false
            }
        },
        Ok(false) => true,
        Err(error) => {
            record_failure(failures, key, &error.to_string(), report);
            false
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared sweep guards and budget keep Barge and legacy passes aligned"
)]
fn sweep_barge_leases(
    root: &StorageDirectory,
    custody: &nucleus_work::Custody,
    now_ms: u64,
    after: &mut Option<OsString>,
    failures: &mut FailureLog,
    budget: Duration,
    max_entries: Option<usize>,
    barge: Option<&barge::Barge>,
    reclaimable_since: &mut impl FnMut(&str) -> Option<u64>,
    can_remove: &mut impl FnMut(&Path) -> bool,
    restore_pin: &mut impl FnMut(&barge::Area, &str) -> Result<(), String>,
    report: &mut ReclaimReport,
) -> Result<(), ServiceError> {
    let leases = root.path().join(LEASES);
    match leases.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(ServiceError::Ticket),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            *after = None;
            failures.clear_all();
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    }
    let keys = sorted_run_keys(&leases, false)?;
    let start = after
        .as_ref()
        .map_or(0, |last| keys.partition_point(|key| key <= last));
    let deadline = Instant::now() + budget;
    let mut opened_barge: Option<barge::Barge> = None;
    for (inspected, key) in keys[start..].iter().enumerate() {
        if max_entries.is_some_and(|limit| inspected >= limit)
            || (inspected > 0 && Instant::now() >= deadline)
        {
            return Ok(());
        }
        *after = Some(key.clone());
        let entry_path = leases.join(key);
        // A lease the sweep cannot use is reported once per state, not skipped silently.
        let bytes = match fs::read(&entry_path) {
            Ok(bytes) => bytes,
            // Removed since the listing; nothing to report.
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                record_failure(failures, key, &error.to_string(), report);
                continue;
            }
        };
        let mut lease = match serde_json::from_slice::<RunLease>(&bytes) {
            Ok(lease) => lease,
            Err(error) => {
                record_failure(failures, key, &format!("unreadable lease: {error}"), report);
                continue;
            }
        };
        if relative_path(&lease.instance).file_name() != Some(key.as_os_str()) {
            record_failure(failures, key, "lease names a different run", report);
            continue;
        }
        if !lease_clear_for_eviction(
            &lease,
            key,
            now_ms,
            reclaimable_since,
            can_remove,
            failures,
            report,
        ) {
            if lease.evicting
                && let Some(active_barge) = open_barge_for_sweep(barge, &mut opened_barge)
            {
                recover_evicting_lease(
                    root,
                    custody,
                    &leases,
                    &entry_path,
                    key,
                    &mut lease,
                    active_barge,
                    restore_pin,
                    failures,
                    report,
                )?;
            }
            continue;
        }
        let Some(active_barge) = open_barge_for_sweep(barge, &mut opened_barge) else {
            if barge.is_none() && !cfg!(test) {
                return Ok(());
            }
            continue;
        };
        evict_ready_barge_lease(
            root,
            custody,
            &leases,
            &entry_path,
            key,
            &mut lease,
            active_barge,
            restore_pin,
            failures,
            report,
        )?;
    }
    *after = None;
    failures.retain_keys(&keys);
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "lease eviction shares custody, recovery, and deduplicated reporting state"
)]
fn evict_ready_barge_lease(
    root: &StorageDirectory,
    custody: &nucleus_work::Custody,
    leases: &Path,
    entry_path: &Path,
    key: &std::ffi::OsStr,
    lease: &mut RunLease,
    active_barge: &barge::Barge,
    restore_pin: &mut impl FnMut(&barge::Area, &str) -> Result<(), String>,
    failures: &mut FailureLog,
    report: &mut ReclaimReport,
) -> Result<(), ServiceError> {
    root.verify().map_err(nucleus_work::WorkError::from)?;
    let _step = custody.mutate().map_err(nucleus_work::WorkError::from)?;
    if !lease.evicting {
        lease.evicting = true;
        record_lease(entry_path, lease)?;
    }
    match evict_barge_run_root(active_barge, &lease.root, restore_pin) {
        EvictionOutcome::Pending {
            pin_restored,
            failure,
        } => {
            if pin_restored {
                lease.evicting = false;
                record_lease(entry_path, lease)?;
            }
            if let Some(error) = failure {
                record_failure(failures, key, &error, report);
            }
            return Ok(());
        }
        EvictionOutcome::AlreadyRemoved => {
            failures.clear(key);
        }
        EvictionOutcome::Evicted(bytes) => {
            failures.clear(key);
            report.removed_directories += 1;
            report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
        }
    }
    remove_lease_file(leases, entry_path)
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared sweep guards and budget keep Barge and legacy passes aligned"
)]
fn sweep_legacy_directories(
    root: &StorageDirectory,
    custody: &nucleus_work::Custody,
    now_ms: u64,
    after: &mut Option<OsString>,
    failures: &mut FailureLog,
    budget: Duration,
    max_entries: Option<usize>,
    reclaimable_since: &mut impl FnMut(&str) -> Option<u64>,
    can_remove: &mut impl FnMut(&Path) -> bool,
    report: &mut ReclaimReport,
) -> Result<(), ServiceError> {
    let legacy_root = root.path().join("r");
    match legacy_root.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(ServiceError::Ticket),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            *after = None;
            failures.clear_all();
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    }
    let root_device = legacy_root.symlink_metadata()?.dev();
    let keys = sorted_run_keys(&legacy_root, true)?;
    let start = after
        .as_ref()
        .map_or(0, |last| keys.partition_point(|key| key <= last));
    let deadline = Instant::now() + budget;
    for (inspected, key) in keys[start..].iter().enumerate() {
        if max_entries.is_some_and(|limit| inspected >= limit)
            || (inspected > 0 && Instant::now() >= deadline)
        {
            return Ok(());
        }
        let dir_path = legacy_root.join(key);
        let Ok(claim_bytes) = fs::read(dir_path.join(RUN_CLAIM_MARKER)) else {
            *after = Some(key.clone());
            continue;
        };
        let Ok(instance) = std::str::from_utf8(&claim_bytes) else {
            *after = Some(key.clone());
            continue;
        };
        if relative_path(instance).file_name() != Some(key.as_os_str()) {
            *after = Some(key.clone());
            continue;
        }
        let Some(task_id) = task_id_from_instance(instance) else {
            *after = Some(key.clone());
            continue;
        };
        let Some(closed_at) = reclaimable_since(task_id) else {
            *after = Some(key.clone());
            continue;
        };
        if now_ms.saturating_sub(closed_at) < RETENTION_MS {
            *after = Some(key.clone());
            continue;
        }
        match run_dir_clear(&dir_path, can_remove) {
            Ok(true) => {}
            Ok(false) => {
                *after = Some(key.clone());
                continue;
            }
            Err(error) => {
                record_failure(failures, key, &error.to_string(), report);
                *after = Some(key.clone());
                continue;
            }
        }
        root.verify().map_err(nucleus_work::WorkError::from)?;
        let _step = custody.mutate().map_err(nucleus_work::WorkError::from)?;
        // A slow census capture must not prevent removal of the selected entry.
        let remove_deadline = deadline.max(Instant::now() + Duration::from_millis(50));
        let mut reclaimed = 0;
        let mut outcome =
            remove_legacy_directory(&dir_path, root_device, remove_deadline, &mut reclaimed);
        if let Err(ref error) = outcome
            && error.kind() == ErrorKind::PermissionDenied
            && repair_dir_permissions(&dir_path, Some(root_device)).is_ok()
        {
            let retry_deadline = deadline.max(Instant::now() + Duration::from_millis(50));
            outcome =
                remove_legacy_directory(&dir_path, root_device, retry_deadline, &mut reclaimed);
        }
        match outcome {
            Ok(RemoveOutcome::Completed) => {
                failures.clear(key);
                report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(reclaimed);
                report.removed_directories += 1;
                *after = Some(key.clone());
            }
            Ok(RemoveOutcome::BudgetExhausted) => {
                report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(reclaimed);
                // Stop with cursor before this entry so the next pass finishes it.
                return Ok(());
            }
            Ok(RemoveOutcome::WrongDevice) => {
                record_failure(failures, key, "different device", report);
                *after = Some(key.clone());
            }
            Err(error) => {
                report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(reclaimed);
                record_failure(failures, key, &error.to_string(), report);
                *after = Some(key.clone());
            }
        }
    }
    *after = None;
    failures.retain_keys(&keys);
    Ok(())
}

fn is_run_key(name: &std::ffi::OsStr) -> bool {
    name.len() == 12 && name.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
}

fn remove_legacy_directory(
    path: &Path,
    expected_device: u64,
    deadline: Instant,
    reclaimed_bytes: &mut u64,
) -> std::io::Result<RemoveOutcome> {
    remove_dir_with_marker(
        path,
        RUN_CLAIM_MARKER,
        Some(expected_device),
        Some(deadline),
        reclaimed_bytes,
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nucleus_core::{Authority, Entry, Identity, Phase, Task};
    use nucleus_forge::GitHub;
    use nucleus_store::{CheckoutCleanup, CleanupResolution, EventDraft, TaskAdmissionFacts};
    use serde_json::json;

    use super::*;

    fn barge_with_clock(
        scratch_root: &Path,
        now_ms: u64,
    ) -> (tempfile::TempDir, Arc<barge::ManualClock>, barge::Barge) {
        let state = tempfile::tempdir().unwrap();
        let uuid = "a74e237f-a070-417c-b83e-ab5f4cfaf15d";
        let clock = Arc::new(barge::ManualClock::new(now_ms));
        let os = Arc::new(barge::FakeOs::with_volume(scratch_root, uuid, 10_000_000));
        let barge = barge::Barge::open_with(
            state.path().join("barge"),
            os,
            Arc::clone(&clock) as Arc<dyn barge::Clock>,
        )
        .unwrap();
        fs::write(
            barge.state_dir().join("volumes.json"),
            json!({
                "schema": "barge.volumes/1",
                "volumes": [{
                    "name": "Scratch",
                    "uuid": uuid,
                    "mount": scratch_root,
                    "root_dir": "",
                    "availability": "permanent",
                    "durability": "expendable",
                    "reserve_bytes": 0,
                    "floor_bytes": 0
                }]
            })
            .to_string(),
        )
        .unwrap();
        (state, clock, barge)
    }

    fn barge_for_root(scratch_root: &Path, now_ms: u64) -> (tempfile::TempDir, barge::Barge) {
        let (state, _clock, barge) = barge_with_clock(scratch_root, now_ms);
        (state, barge)
    }

    fn insert_closed_task(
        store: &mut nucleus_store::Store,
        id: &str,
        phase: Phase,
        closed_at_ms: u64,
    ) {
        let mut task = Task::new(
            Identity {
                id: id.into(),
                reference: format!("repo#{id}"),
                repository: "owner/repo".into(),
                base: "main".into(),
                entry: Entry::Brief,
                origin_thread: None,
            },
            "brief".into(),
            None,
        );
        let observation = nucleus_core::Observation {
            host: nucleus_core::Observed::Unknown,
            forge: nucleus_core::Observed::Unknown,
            workspace: nucleus_core::Observed::Unknown,
        };
        let operator = Authority::Operator {
            actor: "fixture".into(),
        };
        match phase {
            Phase::Done => {
                task.command(
                    nucleus_core::Command::Done {
                        reason: "fixture".into(),
                    },
                    &operator,
                    &observation,
                )
                .unwrap();
            }
            Phase::Cancelled => {
                task.command(nucleus_core::Command::Cancel, &operator, &observation)
                    .unwrap();
            }
            Phase::Working => {
                let _ = task.reconcile(&observation);
            }
            _ => unreachable!(),
        }
        let at = i64::try_from(closed_at_ms).unwrap();
        store
            .create_with_facts(
                &task,
                &EventDraft {
                    at,
                    kind: "task_created".into(),
                    detail: String::new(),
                },
                TaskAdmissionFacts::default(),
            )
            .unwrap();
        store.record_board_entry(id, at).unwrap();
    }

    #[test]
    fn barge_run_root_is_pinned_recorded_reused_on_resume_and_reclaimed_after_seven_days() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let closed_at = 1_000_000_u64;
        let (_state, barge) = barge_for_root(root.path(), closed_at);

        let task_id = "t-barge-closed";
        let run1 = format!("task-{task_id}-run-1");
        let run2 = format!("task-{task_id}-run-2");

        let allocated1 = prepare_run_scratch_with_barge(root, &run1, &barge).unwrap();
        let root1_id = allocated1
            .barge_root_id
            .clone()
            .expect("Barge root id recorded");
        assert!(allocated1.path.is_dir());

        // Resume / retry must reuse the recorded Barge root without allocating again.
        let reused1 = prepare_run_scratch_with_barge(root, &run1, &barge).unwrap();
        assert_eq!(reused1, allocated1);
        super::super::allocate(root, &run1, &allocated1.path).unwrap();
        let test_temp = crate::scratch::prepare_test_temp(
            root,
            &run1,
            &allocated1.path,
            nucleus_store::TestTempPlacement::Ram,
        )
        .unwrap();
        assert_eq!(test_temp, allocated1.path.join("tmp"));
        assert!(test_temp.is_dir());

        let allocated2 = prepare_run_scratch_with_barge(root, &run2, &barge).unwrap();
        let root2_id = allocated2
            .barge_root_id
            .clone()
            .expect("second run Barge root id recorded");
        assert_ne!(root1_id, root2_id);

        // Verify both roots are pinned with a backstop expiry in the real Barge area.
        let lease1 = read_lease(root, &run1).unwrap().unwrap();
        let area = barge.find_area(&lease1.area_key).unwrap();
        let listing = area.list_without_bytes().unwrap();
        assert_eq!(listing.roots.len(), 2);
        for id in [&root1_id, &root2_id] {
            let info = listing.get(id).expect("root in Barge area");
            assert!(info.pinned, "run root must stay pinned while task is open");
            assert!(info.expires_unix_ms.is_some(), "creation TTL backstop set");
        }

        // Write evidence into both run roots so reclaimed bytes are observable.
        fs::write(allocated1.path.join("evidence-1.log"), vec![b'a'; 2048]).unwrap();
        fs::write(allocated2.path.join("evidence-2.log"), vec![b'b'; 4096]).unwrap();

        let custody = nucleus_work::Custody::default();
        let mut cursor = RunScratchCursor::default();

        // While the task is open (not in Done/Cancelled), sweep keeps both roots.
        let report = sweep_run_scratch(
            root,
            &custody,
            closed_at + RETENTION_MS + 1,
            &mut cursor,
            Some(&barge),
            |_| None,
            |_| true,
        )
        .unwrap();
        assert_eq!(report, ReclaimReport::default());
        assert_eq!(area.list_without_bytes().unwrap().roots.len(), 2);

        // Before 7 days after close, sweep keeps both roots.
        let report = sweep_run_scratch(
            root,
            &custody,
            closed_at + RETENTION_MS - 1,
            &mut cursor,
            Some(&barge),
            |id| (id == task_id).then_some(closed_at),
            |_| true,
        )
        .unwrap();
        assert_eq!(report, ReclaimReport::default());
        assert_eq!(area.list_without_bytes().unwrap().roots.len(), 2);

        // Active process census guard keeps both roots.
        let report = sweep_run_scratch(
            root,
            &custody,
            closed_at + RETENTION_MS,
            &mut cursor,
            Some(&barge),
            |id| (id == task_id).then_some(closed_at),
            |_| false,
        )
        .unwrap();
        assert_eq!(report, ReclaimReport::default());
        assert_eq!(area.list_without_bytes().unwrap().roots.len(), 2);

        // After 7 days with clear census, sweep unpins and evicts both runs.
        let report = sweep_run_scratch(
            root,
            &custody,
            closed_at + RETENTION_MS,
            &mut cursor,
            Some(&barge),
            |id| (id == task_id).then_some(closed_at),
            |_| true,
        )
        .unwrap();
        assert_eq!(report.removed_directories, 2);
        assert!(report.reclaimed_bytes >= 6144, "{report:?}");
        assert!(area.list_without_bytes().unwrap().roots.is_empty());
        assert!(!allocated1.path.exists());
        assert!(!allocated2.path.exists());
        assert!(read_lease(root, &run1).unwrap().is_none());
        assert!(read_lease(root, &run2).unwrap().is_none());
    }

    fn seed_legacy_run(root: &StorageDirectory, task_id: &str, payload: &[u8]) -> PathBuf {
        let instance = format!("task-{task_id}-run-1");
        let dir = root.path().join(relative_path(&instance));
        super::super::allocate(root, &instance, &dir).unwrap();
        fs::write(dir.join("output.log"), payload).unwrap();
        dir
    }

    fn real_census()
    -> impl FnOnce(&StorageDirectory) -> Result<nucleus_hosts::TrashCensus, nucleus_hosts::HostError>
    + Send
    + 'static {
        let runtime = tokio::runtime::Handle::current();
        move |scratch: &StorageDirectory| {
            runtime.block_on(nucleus_hosts::TrashCensus::capture(scratch.path()))
        }
    }

    #[tokio::test]
    async fn legacy_and_barge_sweep_honors_seven_day_age_obligations_and_process_census() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch().clone();
        let closed_at = 2_000_000_u64;
        let (_state, barge) = barge_for_root(root.path(), closed_at);
        let (done_id, cancelled_id, open_id) =
            ("t-done-legacy", "t-cancelled-barge", "t-still-open");
        {
            let mut state = service.state.lock().await;
            insert_closed_task(&mut state.store, done_id, Phase::Done, closed_at);
            insert_closed_task(&mut state.store, cancelled_id, Phase::Cancelled, closed_at);
            insert_closed_task(&mut state.store, open_id, Phase::Working, closed_at);
            state
                .store
                .open_checkout_cleanup(
                    done_id,
                    CheckoutCleanup {
                        checkout: "/fixture/checkout".into(),
                        reason: "dirty".into(),
                    },
                    None,
                    closed_at + 100,
                )
                .unwrap();
        }
        let done_dir = seed_legacy_run(&root, done_id, &[b'x'; 1024]);
        let open_dir = seed_legacy_run(&root, open_id, &[b'y'; 1024]);
        let cancelled_barge =
            prepare_run_scratch_with_barge(&root, &format!("task-{cancelled_id}-run-1"), &barge)
                .unwrap();
        fs::write(cancelled_barge.path.join("trace.log"), vec![b'z'; 512]).unwrap();
        let cursor = Arc::new(std::sync::Mutex::new(RunScratchCursor::default()));

        let report = service
            .sweep_run_scratch_with(
                closed_at + RETENTION_MS - 1,
                Arc::clone(&cursor),
                Some(barge.clone()),
                real_census(),
            )
            .await
            .unwrap();
        assert_eq!(report, ReclaimReport::default());
        assert!(done_dir.is_dir() && cancelled_barge.path.is_dir() && open_dir.is_dir());

        let report = service
            .sweep_run_scratch_with(
                closed_at + RETENTION_MS,
                Arc::clone(&cursor),
                Some(barge.clone()),
                real_census(),
            )
            .await
            .unwrap();
        assert_eq!(report.removed_directories, 1);
        assert!(report.reclaimed_bytes >= 512 && done_dir.is_dir());
        assert!(!cancelled_barge.path.exists() && open_dir.is_dir());

        {
            let mut state = service.state.lock().await;
            let obligation = state.store.checkout_cleanup(done_id).unwrap().unwrap().id;
            state
                .store
                .resolve_checkout_cleanup(
                    done_id,
                    obligation,
                    &CleanupResolution::Automatic,
                    closed_at + RETENTION_MS,
                )
                .unwrap();
        }
        let blocked = service
            .sweep_run_scratch_with(
                closed_at + RETENTION_MS,
                Arc::clone(&cursor),
                Some(barge.clone()),
                |_| Err(nucleus_hosts::HostError::Unavailable),
            )
            .await
            .unwrap();
        assert_eq!(blocked, ReclaimReport::default());
        assert!(done_dir.is_dir());

        let report = service
            .sweep_run_scratch_with(closed_at + RETENTION_MS, cursor, Some(barge), real_census())
            .await
            .unwrap();
        assert_eq!(report.removed_directories, 1);
        assert!(report.reclaimed_bytes >= 1024 && !done_dir.exists() && open_dir.is_dir());
        let lines = crate::diagnostics::TEST_LINES.lock().unwrap();
        assert!(
            lines.iter().any(|line| {
                line.contains("run scratch housekeeping: removed 1 directories, reclaimed")
            }),
            "{lines:?}"
        );
    }

    #[test]
    fn allocation_and_pin_failures_fail_closed_and_retry_repins_recovered_lease() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_state, barge) = barge_for_root(root.path(), 1_000_000);

        // Allocation failure must fail closed without creating a legacy directory.
        let alloc_fail_instance = "task-t-alloc-fail-run-1";
        let empty_state = tempfile::tempdir().unwrap();
        let empty_barge = barge::Barge::open_with(
            empty_state.path().join("barge"),
            Arc::new(barge::FakeOs::new()),
            Arc::new(barge::ManualClock::new(1_000_000)),
        )
        .unwrap();
        fs::write(
            empty_barge.state_dir().join("volumes.json"),
            json!({"schema": "barge.volumes/1", "volumes": []}).to_string(),
        )
        .unwrap();
        assert!(prepare_run_scratch_with_barge(root, alloc_fail_instance, &empty_barge).is_err());
        assert!(
            !root
                .path()
                .join(relative_path(alloc_fail_instance))
                .exists()
        );
        assert!(read_lease(root, alloc_fail_instance).unwrap().is_none());

        // Pin failure after durable lease recording must fail closed, keep the
        // lease, and leave no legacy directory.
        let instance = "task-t-pin-interrupted-run-1";
        let failed = prepare_run_scratch_with(
            root,
            instance,
            |scratch_root, label| allocate_barge_root(&barge, scratch_root, label),
            |_| Err("simulated crash before pin".into()),
        );
        assert!(failed.is_err());
        assert!(!root.path().join(relative_path(instance)).exists());
        let lease = read_lease(root, instance)
            .unwrap()
            .expect("lease preserved for retry");
        let area = barge.find_area(&lease.area_key).unwrap();
        assert!(
            !area
                .list_without_bytes()
                .unwrap()
                .get(&lease.id)
                .unwrap()
                .pinned
        );

        // Retrying recovers the recorded lease, restores the pin, and does not
        // allocate a second Barge root.
        let recovered = prepare_run_scratch_with_barge(root, instance, &barge).unwrap();
        assert_eq!(recovered.path, lease.path);
        assert_eq!(recovered.barge_root_id.as_deref(), Some(lease.id.as_str()));
        let listing = area.list_without_bytes().unwrap();
        assert_eq!(listing.roots.len(), 1);
        assert!(listing.get(&lease.id).unwrap().pinned);
    }

    struct ChildGuard(std::process::Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[tokio::test]
    async fn real_process_in_symlinked_test_temp_protects_barge_and_legacy_run_roots() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch().clone();
        let closed_at = 3_000_000_u64;
        let (_state, barge) = barge_for_root(root.path(), closed_at);
        let (barge_id, legacy_id) = ("t-symlink-barge", "t-symlink-legacy");
        {
            let mut state = service.state.lock().await;
            insert_closed_task(&mut state.store, barge_id, Phase::Done, closed_at);
            insert_closed_task(&mut state.store, legacy_id, Phase::Done, closed_at);
        }

        let barge_run =
            prepare_run_scratch_with_barge(&root, &format!("task-{barge_id}-run-1"), &barge)
                .unwrap();
        let legacy_dir = seed_legacy_run(&root, legacy_id, b"legacy-evidence");
        let private_temp = || {
            tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()
                .unwrap()
        };
        let ext_barge_tmp = private_temp();
        let ext_legacy_tmp = private_temp();
        let ext_barge_path = ext_barge_tmp.path().canonicalize().unwrap();
        let ext_legacy_path = ext_legacy_tmp.path().canonicalize().unwrap();
        symlink(&ext_barge_path, barge_run.path.join("tmp")).unwrap();
        symlink(&ext_legacy_path, legacy_dir.join("tmp")).unwrap();

        let barge_proc = ChildGuard(
            std::process::Command::new("/bin/sleep")
                .arg("60")
                .current_dir(&ext_barge_path)
                .spawn()
                .unwrap(),
        );
        let legacy_proc = ChildGuard(
            std::process::Command::new("/bin/sleep")
                .arg("60")
                .current_dir(&ext_legacy_path)
                .spawn()
                .unwrap(),
        );
        let census = nucleus_hosts::TrashCensus::capture(root.path())
            .await
            .unwrap();
        assert!(!census.can_remove(&ext_barge_path).await);
        assert!(!census.can_remove(&ext_legacy_path).await);
        let cursor = Arc::new(std::sync::Mutex::new(RunScratchCursor::default()));

        let held = service
            .sweep_run_scratch_with(
                closed_at + RETENTION_MS,
                Arc::clone(&cursor),
                Some(barge.clone()),
                real_census(),
            )
            .await
            .unwrap();
        assert_eq!(held, ReclaimReport::default());
        assert!(barge_run.path.is_dir());
        assert!(legacy_dir.is_dir());

        drop(barge_proc);
        drop(legacy_proc);
        let census = nucleus_hosts::TrashCensus::capture(root.path())
            .await
            .unwrap();
        assert!(census.can_remove(&ext_barge_path).await);
        assert!(census.can_remove(&ext_legacy_path).await);

        let reclaimed = service
            .sweep_run_scratch_with(closed_at + RETENTION_MS, cursor, Some(barge), real_census())
            .await
            .unwrap();
        assert_eq!(reclaimed.removed_directories, 2);
        assert!(!barge_run.path.exists());
        assert!(!legacy_dir.exists());
    }

    #[test]
    fn bounded_sweep_rotates_past_retained_backlog_for_both_barge_and_legacy() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let closed_at = 4_000_000_u64;
        let (_state, barge) = barge_for_root(root.path(), closed_at);

        let mut barge_runs = Vec::new();
        let mut legacy_runs = Vec::new();
        for index in 0..3 {
            let b_task = format!("t-barge-backlog-{index}");
            let b_inst = format!("task-{b_task}-run-1");
            let allocated = prepare_run_scratch_with_barge(root, &b_inst, &barge).unwrap();
            let key = relative_path(&b_inst).file_name().unwrap().to_owned();
            barge_runs.push((key, b_task, allocated.path));

            let l_task = format!("t-legacy-backlog-{index}");
            let l_inst = format!("task-{l_task}-run-1");
            let dir = seed_legacy_run(root, &l_task, b"payload");
            let key = relative_path(&l_inst).file_name().unwrap().to_owned();
            legacy_runs.push((key, l_task, dir));
        }
        // Mark only the lexicographically LAST entry in each backlog eligible,
        // so the first two retained entries sit ahead of it.
        barge_runs.sort_by(|left, right| left.0.cmp(&right.0));
        legacy_runs.sort_by(|left, right| left.0.cmp(&right.0));
        let eligible_barge = barge_runs[2].1.clone();
        let eligible_legacy = legacy_runs[2].1.clone();

        let custody = nucleus_work::Custody::default();
        let mut cursor = RunScratchCursor::default();
        let mut total_removed = 0;

        // With max_entries_per_phase = Some(1) and a full removal budget, each
        // pass inspects 1 Barge entry and 1 legacy entry independently without
        // wall-clock sensitivity. Passes 1 and 2 advance past the retained
        // heads; subsequent passes reclaim both eligible tails without starvation.
        for pass in 0..8 {
            let report = sweep_run_scratch_with_hooks(
                root,
                &custody,
                closed_at + RETENTION_MS,
                &mut cursor,
                SWEEP_BATCH_TIME,
                Some(1),
                Some(&barge),
                |id| (id == eligible_barge || id == eligible_legacy).then_some(closed_at),
                |_| true,
                default_restore_pin,
            )
            .unwrap();
            total_removed += report.removed_directories;
            if pass < 2 {
                assert_eq!(
                    report.removed_directories, 0,
                    "pass {pass} hits retained head"
                );
            }
            if total_removed == 2 {
                break;
            }
        }
        assert_eq!(total_removed, 2);
        assert!(barge_runs[0].2.is_dir() && barge_runs[1].2.is_dir());
        assert!(!barge_runs[2].2.exists());
        assert!(legacy_runs[0].2.is_dir() && legacy_runs[1].2.is_dir());
        assert!(!legacy_runs[2].2.exists());
    }

    #[test]
    fn failed_barge_eviction_restores_pin_against_barge_sweep_until_protected_retry() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let closed_at = 5_000_000_u64;
        let state = tempfile::tempdir().unwrap();
        let uuid = "a74e237f-a070-417c-b83e-ab5f4cfaf15d";
        let clock = Arc::new(barge::ManualClock::new(closed_at));
        let os = Arc::new(barge::FakeOs::with_volume(root.path(), uuid, 10_000_000));
        let barge = barge::Barge::open_with(
            state.path().join("barge"),
            os,
            Arc::clone(&clock) as Arc<dyn barge::Clock>,
        )
        .unwrap();
        fs::write(
            barge.state_dir().join("volumes.json"),
            json!({
                "schema": "barge.volumes/1",
                "volumes": [{
                    "name": "Scratch",
                    "uuid": uuid,
                    "mount": root.path(),
                    "root_dir": "",
                    "availability": "permanent",
                    "durability": "expendable",
                    "reserve_bytes": 0,
                    "floor_bytes": 0
                }]
            })
            .to_string(),
        )
        .unwrap();

        let task_id = "t-evict-refused";
        let instance = format!("task-{task_id}-run-1");
        let allocated = prepare_run_scratch_with_barge(root, &instance, &barge).unwrap();
        let root_id = allocated.barge_root_id.clone().unwrap();
        let lease = read_lease(root, &instance).unwrap().unwrap();
        let area = barge.find_area(&lease.area_key).unwrap();

        // Advance past the 7-day creation TTL and hold the root so Barge refuses eviction.
        let now_ms = closed_at + RETENTION_MS + 1_000;
        clock.set(now_ms);
        let hold = area.hold(&root_id, barge::Mode::Shared).unwrap();

        let custody = nucleus_work::Custody::default();
        let mut cursor = RunScratchCursor::default();
        let report = sweep_run_scratch(
            root,
            &custody,
            now_ms,
            &mut cursor,
            Some(&barge),
            |id| (id == task_id).then_some(closed_at),
            |_| true,
        )
        .unwrap();
        assert_eq!(report.removed_directories, 0);
        assert!(allocated.path.is_dir());
        assert!(read_lease(root, &instance).unwrap().is_some());
        assert!(
            area.list_without_bytes()
                .unwrap()
                .get(&root_id)
                .unwrap()
                .pinned,
            "failed eviction must restore the Barge pin"
        );

        // Even after the hold drops, Barge's own expired-root sweep cannot evict
        // the root because Nucleus restored its pin.
        drop(hold);
        let barge_swept = area.sweep_expired().unwrap();
        assert!(barge_swept.deleted.is_empty());
        assert!(allocated.path.is_dir());

        // Nucleus's own guard still protects the root on retry.
        let blocked = sweep_run_scratch(
            root,
            &custody,
            now_ms,
            &mut cursor,
            Some(&barge),
            |id| (id == task_id).then_some(closed_at),
            |_| false,
        )
        .unwrap();
        assert_eq!(blocked.removed_directories, 0);
        assert!(allocated.path.is_dir());

        // Once guards pass without the hold, Nucleus unpins and evicts it.
        let reclaimed = sweep_run_scratch(
            root,
            &custody,
            now_ms,
            &mut cursor,
            Some(&barge),
            |id| (id == task_id).then_some(closed_at),
            |_| true,
        )
        .unwrap();
        assert_eq!(reclaimed.removed_directories, 1);
        assert!(!allocated.path.exists());
        assert!(read_lease(root, &instance).unwrap().is_none());
    }

    #[tokio::test]
    async fn persistent_legacy_failure_logs_preserves_and_rotates_to_eligible_directory() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch().clone();
        let closed_at = 6_000_000_u64;

        let mut entries = Vec::new();
        for index in 0..2 {
            let task_id = format!("t-legacy-err-{index}");
            {
                let mut state = service.state.lock().await;
                insert_closed_task(&mut state.store, &task_id, Phase::Done, closed_at);
            }
            let dir = seed_legacy_run(&root, &task_id, b"payload");
            let key = dir.file_name().unwrap().to_owned();
            entries.push((key, dir));
        }
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        let (bad_key, bad_dir) = &entries[0];
        let (_, good_dir) = &entries[1];

        // Corrupt the first entry's test-temp receipt so inspecting it fails persistently.
        fs::write(bad_dir.join(".nucleus-test-temp.json"), b"{not valid json").unwrap();

        let cursor = Arc::new(std::sync::Mutex::new(RunScratchCursor::default()));
        let report = service
            .sweep_run_scratch_with(closed_at + RETENTION_MS, cursor, None, real_census())
            .await
            .unwrap();
        assert_eq!(report.removed_directories, 1);
        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].starts_with(&bad_key.to_string_lossy().into_owned()));
        assert!(bad_dir.is_dir(), "failing legacy entry must be preserved");
        assert!(
            !good_dir.exists(),
            "eligible directory after failing entry must be removed"
        );
        let lines = crate::diagnostics::TEST_LINES.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains(&bad_key.to_string_lossy().into_owned())),
            "{lines:?}"
        );
    }

    #[test]
    fn held_unpinned_root_retains_recovery_marker_until_repinned() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let closed_at = 7_000_000_u64;
        let (_state, clock, barge) = barge_with_clock(root.path(), closed_at);
        let task_id = "t-repin-recover";
        let instance = format!("task-{task_id}-run-1");
        let allocated = prepare_run_scratch_with_barge(root, &instance, &barge).unwrap();
        let root_id = allocated.barge_root_id.clone().unwrap();
        let lease_info = read_lease(root, &instance).unwrap().unwrap();
        let area = barge.find_area(&lease_info.area_key).unwrap();
        let lease_path = root
            .path()
            .join(LEASES)
            .join(relative_path(&instance).file_name().unwrap());
        let now_ms = closed_at + RETENTION_MS + 1_000;
        clock.set(now_ms);
        let custody = nucleus_work::Custody::default();
        let is_pinned = || {
            area.list_without_bytes()
                .unwrap()
                .get(&root_id)
                .unwrap()
                .pinned
        };
        let is_evicting = || {
            serde_json::from_slice::<RunLease>(&fs::read(&lease_path).unwrap())
                .unwrap()
                .evicting
        };

        // While a Barge hold is active on a pinned root, the exclusive hold probe
        // stops before unpinning so dropping the hold + Barge expiry keeps it.
        let hold = area.hold(&root_id, barge::Mode::Shared).unwrap();
        let mut cursor = RunScratchCursor::default();
        let held_pass = sweep_run_scratch_with_hooks(
            root,
            &custody,
            now_ms,
            &mut cursor,
            SWEEP_BATCH_TIME,
            None,
            Some(&barge),
            |id| (id == task_id).then_some(closed_at),
            |_| true,
            |_, _| Err("restore_pin must not be needed for held pinned root".into()),
        )
        .unwrap();
        assert_eq!(held_pass.removed_directories, 0);
        assert!(held_pass.failures.is_empty() && is_pinned() && !is_evicting());
        drop(hold);
        assert!(area.sweep_expired().unwrap().deleted.is_empty() && allocated.path.is_dir());

        // Simulate an unpinned, held root with evicting=true (after a prior crash
        // or failed re-pin): a failing re-pin while held must keep evicting=true,
        // and a subsequent guarded pass after the hold drops restores the pin.
        let mut interrupted: RunLease =
            serde_json::from_slice(&fs::read(&lease_path).unwrap()).unwrap();
        interrupted.evicting = true;
        record_lease(&lease_path, &interrupted).unwrap();
        area.unpin(&root_id).unwrap();
        let held_again = area.hold(&root_id, barge::Mode::Shared).unwrap();
        let failed_held = sweep_run_scratch_with_hooks(
            root,
            &custody,
            now_ms,
            &mut cursor,
            SWEEP_BATCH_TIME,
            None,
            Some(&barge),
            |id| (id == task_id).then_some(closed_at),
            |_| true,
            |_, _| Err("simulated pin error while held".into()),
        )
        .unwrap();
        assert_eq!(failed_held.removed_directories, 0);
        assert_eq!(failed_held.failures.len(), 1);
        assert!(!is_pinned() && is_evicting());

        drop(held_again);
        let mut restarted_cursor = RunScratchCursor::default();
        let guarded = sweep_run_scratch(
            root,
            &custody,
            now_ms,
            &mut restarted_cursor,
            Some(&barge),
            |id| (id == task_id).then_some(closed_at),
            |_| false,
        )
        .unwrap();
        assert_eq!(guarded.removed_directories, 0);
        assert!(guarded.failures.is_empty() && is_pinned() && !is_evicting());
        assert!(area.sweep_expired().unwrap().deleted.is_empty() && allocated.path.is_dir());
    }

    #[test]
    fn recovery_treats_already_expired_missing_root_as_evicted() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let closed_at = 8_000_000_u64;
        let (_state, clock, barge) = barge_with_clock(root.path(), closed_at);
        let task_id = "t-expired-missing";
        let instance = format!("task-{task_id}-run-1");
        let allocated = prepare_run_scratch_with_barge(root, &instance, &barge).unwrap();
        let root_id = allocated.barge_root_id.clone().unwrap();
        let lease_info = read_lease(root, &instance).unwrap().unwrap();
        let area = barge.find_area(&lease_info.area_key).unwrap();
        let lease_path = root
            .path()
            .join(LEASES)
            .join(relative_path(&instance).file_name().unwrap());
        let now_ms = closed_at + RETENTION_MS + 1_000;
        clock.set(now_ms);

        // Simulate crash between unpin and evict where Barge expiry finishes
        // evicting the already-eligible root; recovery treats it as already
        // done and cleans up the stale lease without error.
        let mut interrupted: RunLease =
            serde_json::from_slice(&fs::read(&lease_path).unwrap()).unwrap();
        interrupted.evicting = true;
        record_lease(&lease_path, &interrupted).unwrap();
        area.unpin(&root_id).unwrap();
        assert_eq!(area.sweep_expired().unwrap().deleted.len(), 1);
        assert!(!allocated.path.exists());

        let custody = nucleus_work::Custody::default();
        let mut cursor = RunScratchCursor::default();
        let recovered = sweep_run_scratch(
            root,
            &custody,
            now_ms,
            &mut cursor,
            Some(&barge),
            |_| None,
            |_| true,
        )
        .unwrap();
        assert_eq!(recovered.removed_directories, 0);
        assert!(recovered.failures.is_empty());
        assert!(read_lease(root, &instance).unwrap().is_none());
    }

    struct RestoreModeGuard {
        path: PathBuf,
        mode: u32,
    }

    impl Drop for RestoreModeGuard {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
        }
    }

    #[test]
    fn expired_run_root_with_readonly_nested_directories_is_removed_in_one_pass() {
        use std::os::unix::fs::PermissionsExt;

        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let closed_at = 9_000_000_u64;
        let (_state, barge) = barge_for_root(root.path(), closed_at);

        let legacy_task = "t-readonly-legacy";
        let legacy_dir = seed_legacy_run(root, legacy_task, b"evidence");
        let legacy_pkg = legacy_dir.join("example-viewer/sha/node_modules/pkg");
        let legacy_src = legacy_dir.join("example-viewer/sha/src");
        let legacy_locked = legacy_dir.join("example-viewer/sha/locked");
        fs::create_dir_all(&legacy_pkg).unwrap();
        fs::create_dir_all(&legacy_src).unwrap();
        fs::create_dir_all(&legacy_locked).unwrap();
        fs::write(legacy_pkg.join("index.js"), vec![b'a'; 1024]).unwrap();
        fs::write(legacy_src.join("main.ts"), vec![b'b'; 512]).unwrap();
        fs::write(legacy_locked.join("secret.txt"), vec![b'c'; 256]).unwrap();
        fs::set_permissions(&legacy_pkg, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(
            legacy_dir.join("example-viewer/sha/node_modules"),
            fs::Permissions::from_mode(0o555),
        )
        .unwrap();
        fs::set_permissions(&legacy_src, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&legacy_locked, fs::Permissions::from_mode(0o000)).unwrap();

        let barge_task = "t-readonly-barge";
        let barge_instance = format!("task-{barge_task}-run-1");
        let allocated = prepare_run_scratch_with_barge(root, &barge_instance, &barge).unwrap();
        let barge_nested = allocated.path.join("example-viewer/sha/node_modules");
        fs::create_dir_all(&barge_nested).unwrap();
        fs::write(barge_nested.join("bundle.js"), vec![b'd'; 512]).unwrap();
        fs::set_permissions(&barge_nested, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&allocated.path, fs::Permissions::from_mode(0o555)).unwrap();

        let custody = nucleus_work::Custody::default();
        let mut cursor = RunScratchCursor::default();
        let report = sweep_run_scratch(
            root,
            &custody,
            closed_at + RETENTION_MS,
            &mut cursor,
            Some(&barge),
            |id| (id == legacy_task || id == barge_task).then_some(closed_at),
            |_| true,
        )
        .unwrap();
        assert_eq!(report.removed_directories, 2, "{report:?}");
        assert!(report.failures.is_empty(), "{report:?}");
        assert!(report.reclaimed_bytes >= 1792, "{report:?}");
        assert!(!legacy_dir.exists());
        assert!(!allocated.path.exists());
        assert!(read_lease(root, &barge_instance).unwrap().is_none());
    }

    #[test]
    fn expired_run_root_permission_repair_leaves_external_symlink_target_permissions_unchanged() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let closed_at = 9_500_000_u64;
        let (_state, barge) = barge_for_root(root.path(), closed_at);

        let external = tempfile::tempdir().unwrap();
        let outside_dir = external.path().join("outside-dir");
        let outside_file = external.path().join("outside-file");
        fs::create_dir(&outside_dir).unwrap();
        fs::write(&outside_file, b"untouched").unwrap();
        fs::set_permissions(&outside_dir, fs::Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(&outside_file, fs::Permissions::from_mode(0o400)).unwrap();
        let _guard = RestoreModeGuard {
            path: outside_dir.clone(),
            mode: 0o700,
        };

        let legacy_task = "t-symlink-ext-legacy";
        let legacy_dir = seed_legacy_run(root, legacy_task, b"legacy");
        let readonly_dir = legacy_dir.join("readonly");
        fs::create_dir(&readonly_dir).unwrap();
        fs::write(readonly_dir.join("inner.txt"), b"data").unwrap();
        symlink(&outside_dir, legacy_dir.join("ext-dir")).unwrap();
        symlink(&outside_file, readonly_dir.join("ext-file")).unwrap();
        fs::set_permissions(&readonly_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let barge_task = "t-symlink-ext-barge";
        let barge_instance = format!("task-{barge_task}-run-1");
        let allocated = prepare_run_scratch_with_barge(root, &barge_instance, &barge).unwrap();
        let barge_readonly = allocated.path.join("readonly");
        fs::create_dir(&barge_readonly).unwrap();
        fs::write(barge_readonly.join("inner.txt"), b"data").unwrap();
        symlink(&outside_dir, allocated.path.join("ext-dir")).unwrap();
        fs::set_permissions(&barge_readonly, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&allocated.path, fs::Permissions::from_mode(0o555)).unwrap();

        let custody = nucleus_work::Custody::default();
        let mut cursor = RunScratchCursor::default();
        let report = sweep_run_scratch(
            root,
            &custody,
            closed_at + RETENTION_MS,
            &mut cursor,
            Some(&barge),
            |id| (id == legacy_task || id == barge_task).then_some(closed_at),
            |_| true,
        )
        .unwrap();
        assert_eq!(report.removed_directories, 2, "{report:?}");
        assert!(report.failures.is_empty(), "{report:?}");
        assert!(!legacy_dir.exists());
        assert!(!allocated.path.exists());
        assert_eq!(
            fs::symlink_metadata(&outside_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o500
        );
        assert_eq!(
            fs::symlink_metadata(&outside_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o400
        );
    }

    #[tokio::test]
    async fn persistent_permission_failure_leaves_root_in_place_and_reports_once() {
        use std::os::unix::fs::PermissionsExt;

        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch().clone();
        let closed_at = 10_000_000_u64;
        let task_id = "t-perm-persist";
        {
            let mut state = service.state.lock().await;
            insert_closed_task(&mut state.store, task_id, Phase::Done, closed_at);
        }
        let dir = seed_legacy_run(&root, task_id, b"payload");
        let key = dir.file_name().unwrap().to_string_lossy().into_owned();
        let legacy_parent = root.path().join("r");
        let nested = dir.join("readonly");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("item"), b"stuck").unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&legacy_parent, fs::Permissions::from_mode(0o555)).unwrap();
        let parent_guard = RestoreModeGuard {
            path: legacy_parent.clone(),
            mode: 0o700,
        };

        let cursor = Arc::new(std::sync::Mutex::new(RunScratchCursor::default()));
        let first = service
            .sweep_run_scratch_with(
                closed_at + RETENTION_MS,
                Arc::clone(&cursor),
                None,
                real_census(),
            )
            .await
            .unwrap();
        assert_eq!(first.removed_directories, 0);
        assert_eq!(first.failures.len(), 1, "{first:?}");
        assert!(first.failures[0].starts_with(&key), "{first:?}");
        assert!(dir.is_dir(), "failing root must stay in place");
        assert!(
            dir.join(RUN_CLAIM_MARKER).is_file(),
            "claim marker preserved"
        );

        let second = service
            .sweep_run_scratch_with(
                closed_at + RETENTION_MS,
                Arc::clone(&cursor),
                None,
                real_census(),
            )
            .await
            .unwrap();
        assert_eq!(second.removed_directories, 0);
        assert!(second.failures.is_empty(), "{second:?}");
        assert!(dir.is_dir());

        let third = service
            .sweep_run_scratch_with(
                closed_at + RETENTION_MS,
                Arc::clone(&cursor),
                None,
                real_census(),
            )
            .await
            .unwrap();
        assert!(third.failures.is_empty(), "{third:?}");
        assert!(dir.is_dir());

        let matching_logs = crate::diagnostics::TEST_LINES
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains(&key))
            .count();
        assert_eq!(matching_logs, 1, "failure must be logged exactly once");

        drop(parent_guard);
        let recovered = service
            .sweep_run_scratch_with(closed_at + RETENTION_MS, cursor, None, real_census())
            .await
            .unwrap();
        assert_eq!(recovered.removed_directories, 1);
        assert!(recovered.failures.is_empty());
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn unusable_run_root_leases_are_reported_once_per_state() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch().clone();
        root.ensure_child(Path::new(LEASES)).unwrap();
        let leases = root.path().join(LEASES);
        let unreadable = "aaaaaaaaaaaa";
        let misnamed = "bbbbbbbbbbbb";
        fs::write(leases.join(unreadable), b"{ not a lease").unwrap();
        // A lease whose recorded run belongs under another key.
        let other = "task-t-misnamed-run-1".to_owned();
        assert_ne!(
            relative_path(&other).file_name(),
            Some(std::ffi::OsStr::new(misnamed))
        );
        record_lease(
            &leases.join(misnamed),
            &RunLease {
                instance: other,
                root: BargeRunRoot {
                    area_key: "scratch-00000000000000000000000000000000/nucleus".into(),
                    id: "445566778899aabb".into(),
                    path: root.path().join("elsewhere"),
                },
                evicting: false,
            },
        )
        .unwrap();

        let cursor = Arc::new(std::sync::Mutex::new(RunScratchCursor::default()));
        let sweep = || {
            service.sweep_run_scratch_with(RETENTION_MS, Arc::clone(&cursor), None, real_census())
        };
        let first = sweep().await.unwrap();
        assert_eq!(first.failures.len(), 2, "{first:?}");
        assert!(first.failures[0].starts_with(unreadable), "{first:?}");
        assert!(first.failures[1].starts_with(misnamed), "{first:?}");
        // The unchanged state is not reported again, and both leases stay.
        let second = sweep().await.unwrap();
        assert!(second.failures.is_empty(), "{second:?}");
        assert!(leases.join(unreadable).is_file());
        assert!(leases.join(misnamed).is_file());

        // Once the bad lease is gone and a new one appears, it reports again.
        fs::remove_file(leases.join(unreadable)).unwrap();
        let third = sweep().await.unwrap();
        assert!(third.failures.is_empty(), "{third:?}");
        fs::write(leases.join(unreadable), b"{ broken again").unwrap();
        let fourth = sweep().await.unwrap();
        assert_eq!(fourth.failures.len(), 1, "{fourth:?}");
    }
}
