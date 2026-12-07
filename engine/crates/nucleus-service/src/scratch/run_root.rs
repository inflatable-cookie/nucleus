//! Barge-backed run scratch roots and 7-day post-close housekeeping.

use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use nucleus_store::{StorageDirectory, StoreError};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, openat, statat, unlinkat};
use serde::{Deserialize, Serialize};

use super::{RUN_CLAIM_MARKER, allocate, claim, relative_path, write_owned};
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

#[derive(Debug, Serialize, Deserialize)]
struct RunLease {
    instance: String,
    root: BargeRunRoot,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReclaimReport {
    pub(crate) removed_directories: usize,
    pub(crate) reclaimed_bytes: u64,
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

fn log_fallback(instance: &str, reason: &str) {
    crate::diagnostics::line(format_args!(
        "run scratch fallback for {instance}: {reason}"
    ));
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

pub(crate) fn prepare_run_scratch(
    root: &StorageDirectory,
    instance: &str,
) -> Result<RunScratch, ServiceError> {
    prepare_run_scratch_with(
        root,
        instance,
        |scratch_root, label| {
            if cfg!(test) {
                return Err("Barge disabled in service fixtures".into());
            }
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
    match select(root.path(), label) {
        Ok(barge_root) => {
            root.ensure_child(Path::new(LEASES))?;
            let lease = RunLease {
                instance: instance.to_owned(),
                root: barge_root.clone(),
            };
            record_lease(&lease_path, &lease)?;
            nucleus_core::durability::sync_all(&fs::File::open(root.path())?)?;
            if let Err(reason) = pin(&barge_root) {
                let _ = fs::remove_file(&lease_path);
                log_fallback(instance, &format!("Barge pin failed: {reason}"));
                let legacy = root.path().join(&relative);
                allocate(root, instance, &legacy)?;
                return Ok(RunScratch {
                    path: legacy,
                    barge_root_id: None,
                });
            }
            claim(&barge_root.path, instance)?;
            Ok(RunScratch {
                path: barge_root.path,
                barge_root_id: Some(barge_root.id),
            })
        }
        Err(reason) => {
            log_fallback(instance, &reason);
            let legacy = root.path().join(&relative);
            allocate(root, instance, &legacy)?;
            Ok(RunScratch {
                path: legacy,
                barge_root_id: None,
            })
        }
    }
}

enum EvictionOutcome {
    Pending,
    AlreadyRemoved,
    Evicted(u64),
}

fn evict_barge_run_root(barge: &barge::Barge, root: &BargeRunRoot) -> EvictionOutcome {
    if !root.area_key.starts_with("scratch-") || !root.area_key.ends_with("/nucleus") {
        return EvictionOutcome::Pending;
    }
    let Ok(area) = barge.find_area(&root.area_key) else {
        return EvictionOutcome::Pending;
    };
    let Ok(listing) = area.list_without_bytes() else {
        return EvictionOutcome::Pending;
    };
    let Some(listed) = listing.get(&root.id) else {
        return if matches!(
            root.path.symlink_metadata(),
            Err(error) if error.kind() == ErrorKind::NotFound
        ) {
            EvictionOutcome::AlreadyRemoved
        } else {
            EvictionOutcome::Pending
        };
    };
    if listed.path != root.path {
        return EvictionOutcome::Pending;
    }
    if listed.pinned && area.unpin(&root.id).is_err() {
        return EvictionOutcome::Pending;
    }
    let Ok(eviction) = area.evict(&root.id) else {
        return EvictionOutcome::Pending;
    };
    if eviction.deleted
        && eviction.area == root.area_key
        && eviction.id == root.id
        && eviction.path == root.path
    {
        EvictionOutcome::Evicted(eviction.bytes)
    } else {
        EvictionOutcome::Pending
    }
}

/// Reclaim Barge-managed run roots and legacy `r/<digest>` run directories whose
/// tasks have been Done or Cancelled for at least 7 days with no open cleanup
/// obligation and no active processes.
pub(crate) fn sweep_run_scratch(
    root: &StorageDirectory,
    custody: &nucleus_work::Custody,
    now_ms: u64,
    barge: Option<&barge::Barge>,
    mut reclaimable_since: impl FnMut(&str) -> Option<u64>,
    mut can_remove: impl FnMut(&Path) -> bool,
) -> Result<ReclaimReport, ServiceError> {
    let deadline = Instant::now() + SWEEP_BATCH_TIME;
    let mut report = ReclaimReport::default();
    sweep_barge_leases(
        root,
        custody,
        now_ms,
        deadline,
        barge,
        &mut reclaimable_since,
        &mut can_remove,
        &mut report,
    )?;
    sweep_legacy_directories(
        root,
        custody,
        now_ms,
        deadline,
        &mut reclaimable_since,
        &mut can_remove,
        &mut report,
    )?;
    Ok(report)
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared sweep guards and budget keep Barge and legacy passes aligned"
)]
fn sweep_barge_leases(
    root: &StorageDirectory,
    custody: &nucleus_work::Custody,
    now_ms: u64,
    deadline: Instant,
    barge: Option<&barge::Barge>,
    reclaimable_since: &mut impl FnMut(&str) -> Option<u64>,
    can_remove: &mut impl FnMut(&Path) -> bool,
    report: &mut ReclaimReport,
) -> Result<(), ServiceError> {
    let leases = root.path().join(LEASES);
    match leases.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(ServiceError::Ticket),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let entries = match fs::read_dir(&leases) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut opened_barge: Option<barge::Barge> = None;
    for entry in entries {
        if Instant::now() >= deadline {
            break;
        }
        let entry = entry?;
        let key = entry.file_name();
        if !entry.file_type()?.is_file() || !is_run_key(&key) {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path()) else {
            continue;
        };
        let Ok(lease) = serde_json::from_slice::<RunLease>(&bytes) else {
            continue;
        };
        if relative_path(&lease.instance).file_name() != Some(key.as_os_str()) {
            continue;
        }
        let Some(task_id) = task_id_from_instance(&lease.instance) else {
            continue;
        };
        let Some(closed_at) = reclaimable_since(task_id) else {
            continue;
        };
        if now_ms.saturating_sub(closed_at) < RETENTION_MS {
            continue;
        }
        if lease.root.path.try_exists()? && !can_remove(&lease.root.path) {
            continue;
        }
        let active_barge = if let Some(barge) = barge {
            barge
        } else {
            if cfg!(test) {
                continue;
            }
            if opened_barge.is_none() {
                let Ok(opened) = barge::Barge::open() else {
                    break;
                };
                opened_barge = Some(opened);
            }
            opened_barge.as_ref().expect("barge opened above")
        };
        root.verify().map_err(nucleus_work::WorkError::from)?;
        let _step = custody.mutate().map_err(nucleus_work::WorkError::from)?;
        match evict_barge_run_root(active_barge, &lease.root) {
            EvictionOutcome::Pending => continue,
            EvictionOutcome::AlreadyRemoved => {}
            EvictionOutcome::Evicted(bytes) => {
                report.removed_directories += 1;
                report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
            }
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => nucleus_core::durability::sync_all(&fs::File::open(&leases)?)?,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn sweep_legacy_directories(
    root: &StorageDirectory,
    custody: &nucleus_work::Custody,
    now_ms: u64,
    deadline: Instant,
    reclaimable_since: &mut impl FnMut(&str) -> Option<u64>,
    can_remove: &mut impl FnMut(&Path) -> bool,
    report: &mut ReclaimReport,
) -> Result<(), ServiceError> {
    let legacy_root = root.path().join("r");
    match legacy_root.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(ServiceError::Ticket),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let root_device = legacy_root.symlink_metadata()?.dev();
    let entries = match fs::read_dir(&legacy_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        if Instant::now() >= deadline {
            break;
        }
        let entry = entry?;
        let key = entry.file_name();
        if !entry.file_type()?.is_dir() || !is_run_key(&key) {
            continue;
        }
        let dir_path = entry.path();
        let Ok(claim_bytes) = fs::read(dir_path.join(RUN_CLAIM_MARKER)) else {
            continue;
        };
        let Ok(instance) = std::str::from_utf8(&claim_bytes) else {
            continue;
        };
        if relative_path(instance).file_name() != Some(key.as_os_str()) {
            continue;
        }
        let Some(task_id) = task_id_from_instance(instance) else {
            continue;
        };
        let Some(closed_at) = reclaimable_since(task_id) else {
            continue;
        };
        if now_ms.saturating_sub(closed_at) < RETENTION_MS {
            continue;
        }
        if !can_remove(&dir_path) {
            continue;
        }
        root.verify().map_err(nucleus_work::WorkError::from)?;
        let _step = custody.mutate().map_err(nucleus_work::WorkError::from)?;
        let mut reclaimed = 0;
        let completed = remove_legacy_directory(&dir_path, root_device, deadline, &mut reclaimed)?;
        report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(reclaimed);
        if completed {
            report.removed_directories += 1;
        }
    }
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
) -> std::io::Result<bool> {
    let dir = fs::File::open(path)?;
    if dir.metadata()?.dev() != expected_device {
        return Ok(false);
    }
    // Keep the claim marker until all other contents are removed so a partial
    // sweep can still identify and finish this directory on the next pass.
    if !remove_tree(&dir, expected_device, deadline, reclaimed_bytes, true)? {
        return Ok(false);
    }
    let marker_name =
        std::ffi::CString::new(RUN_CLAIM_MARKER).expect("run claim marker contains no NUL bytes");
    if let Ok(info) = statat(&dir, &marker_name, AtFlags::SYMLINK_NOFOLLOW) {
        unlinkat(&dir, &marker_name, AtFlags::empty())?;
        if FileType::from_raw_mode(info.st_mode) == FileType::RegularFile {
            *reclaimed_bytes =
                reclaimed_bytes.saturating_add(u64::try_from(info.st_size).unwrap_or_default());
        }
    }
    drop(dir);
    fs::remove_dir(path)?;
    Ok(true)
}

fn remove_tree(
    directory: &fs::File,
    device: u64,
    deadline: Instant,
    reclaimed_bytes: &mut u64,
    skip_claim_marker: bool,
) -> std::io::Result<bool> {
    for child in Dir::read_from(directory)? {
        if Instant::now() >= deadline {
            return Ok(false);
        }
        let child = child?;
        let name = child.file_name();
        let bytes = name.to_bytes();
        if bytes == b"."
            || bytes == b".."
            || (skip_claim_marker && bytes == RUN_CLAIM_MARKER.as_bytes())
        {
            continue;
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match openat(directory, name, flags, Mode::empty()) {
            Ok(fd) => {
                let child_dir = fs::File::from(fd);
                if child_dir.metadata()?.dev() != device {
                    return Err(std::io::Error::other(
                        "run scratch contains a mounted directory",
                    ));
                }
                if !remove_tree(&child_dir, device, deadline, reclaimed_bytes, false)? {
                    return Ok(false);
                }
                unlinkat(directory, name, AtFlags::REMOVEDIR)?;
            }
            Err(rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP) => {
                let info = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
                unlinkat(directory, name, AtFlags::empty())?;
                if FileType::from_raw_mode(info.st_mode) == FileType::RegularFile {
                    *reclaimed_bytes = reclaimed_bytes
                        .saturating_add(u64::try_from(info.st_size).unwrap_or_default());
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nucleus_core::{Authority, Entry, Identity, Phase, Task};
    use nucleus_forge::GitHub;
    use nucleus_store::{CheckoutCleanup, CleanupResolution, EventDraft, TaskAdmissionFacts};
    use serde_json::json;

    use super::*;

    fn barge_for_root(scratch_root: &Path, now_ms: u64) -> (tempfile::TempDir, barge::Barge) {
        let state = tempfile::tempdir().unwrap();
        let uuid = "a74e237f-a070-417c-b83e-ab5f4cfaf15d";
        let os = Arc::new(barge::FakeOs::with_volume(scratch_root, uuid, 10_000_000));
        let barge = barge::Barge::open_with(
            state.path().join("barge"),
            os,
            Arc::new(barge::ManualClock::new(now_ms)),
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
        allocate(root, &run1, &allocated1.path).unwrap();
        let test_temp = crate::scratch::prepare_test_temp(root, &run1, &allocated1.path).unwrap();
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

        // While the task is open (not in Done/Cancelled), sweep keeps both roots.
        let report = sweep_run_scratch(
            root,
            &custody,
            closed_at + RETENTION_MS + 1,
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
        allocate(root, &instance, &dir).unwrap();
        fs::write(dir.join("output.log"), payload).unwrap();
        dir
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
        let clear_census = || {
            let runtime = tokio::runtime::Handle::current();
            move |scratch: &StorageDirectory| {
                runtime.block_on(nucleus_hosts::TrashCensus::capture(scratch.path()))
            }
        };

        let report = service
            .sweep_run_scratch_with(
                closed_at + RETENTION_MS - 1,
                Some(barge.clone()),
                clear_census(),
            )
            .await
            .unwrap();
        assert_eq!(report, ReclaimReport::default());
        assert!(done_dir.is_dir() && cancelled_barge.path.is_dir() && open_dir.is_dir());

        let report = service
            .sweep_run_scratch_with(
                closed_at + RETENTION_MS,
                Some(barge.clone()),
                clear_census(),
            )
            .await
            .unwrap();
        assert_eq!(report.removed_directories, 1);
        assert!(report.reclaimed_bytes >= 512);
        assert!(
            done_dir.is_dir(),
            "open cleanup obligation protects legacy dir"
        );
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
            .sweep_run_scratch_with(closed_at + RETENTION_MS, Some(barge.clone()), |_| {
                Err(nucleus_hosts::HostError::Unavailable)
            })
            .await
            .unwrap();
        assert_eq!(blocked, ReclaimReport::default());
        assert!(done_dir.is_dir());

        let report = service
            .sweep_run_scratch_with(closed_at + RETENTION_MS, Some(barge), clear_census())
            .await
            .unwrap();
        assert_eq!(report.removed_directories, 1);
        assert!(report.reclaimed_bytes >= 1024);
        assert!(!done_dir.exists() && open_dir.is_dir());
        let lines = crate::diagnostics::TEST_LINES.lock().unwrap();
        assert!(
            lines.iter().any(|line| {
                line.contains("run scratch housekeeping: removed 1 directories, reclaimed")
            }),
            "{lines:?}"
        );
    }
}
