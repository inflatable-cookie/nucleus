//! The test directory receipt lives beside the run's durable scratch claim.

use std::{
    ffi::OsString,
    fs,
    io::ErrorKind,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    time::Duration,
};

use nucleus_store::{StorageDirectory, StoreError, TestTempPlacement};
use serde::{Deserialize, Serialize};

#[cfg(not(test))]
use super::barge_cli::BargeCli;
use super::{
    allocate,
    dir_tree::{
        FailureLog, RemoveOutcome, evict_barge_with_repair, remove_dir_with_marker,
        repair_dir_permissions,
    },
    relative_path, write_owned,
};
use crate::ServiceError;

const RECEIPT: &str = ".nucleus-test-temp.json";
const LEASES: &str = "test-temp-leases";
const TEMP_LEAF: &str = "tmp";
const RAM: &str = "RAM";
// A project's placement skips RAM on purpose, so the log line says so instead
// of reading like a failed RAM allocation.
const SCRATCH_DRIVE: &str = "project keeps test temp on the scratch drive";
// A role binds Unix sockets inside its test temp, and the kernel caps a socket
// path at 104 bytes on Darwin. Barge's RAM layout (mount, its ownership folder
// and the area) can put the canonical RAM root over that on its own, so a RAM
// root longer than this budget is given back and the scratch drive serves the
// run until Barge shortens the layout.
const RAM_PATH_BUDGET: usize = 70;
// Written inside a directory Nucleus recreated after its volume lost it, so
// cleanup can prove the directory is still the one it created.
const RESTORED_MARKER: &str = ".nucleus-test-temp-root";
// Barge can sweep an allocation left unrecorded by a crash. A recorded lease
// is pinned before any role can use it.
const ORPHAN_TTL: Duration = Duration::from_hours(168);

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum TestTemp {
    Local,
    Barge(BargeScratch),
}

impl TestTemp {
    pub(crate) fn read(run: &Path) -> Result<Option<Self>, ServiceError> {
        match fs::read(run.join(RECEIPT)) {
            Ok(bytes) => Ok(Some(
                serde_json::from_slice(&bytes).map_err(StoreError::from)?,
            )),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn external_path(self) -> Option<PathBuf> {
        match self {
            Self::Local => None,
            Self::Barge(scratch) => Some(scratch.root.path),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BargeScratch {
    area_key: String,
    root: BargeRoot,
    volume_name: String,
    /// Set when Nucleus recreated the path after its volume lost the root.
    /// Cleanup removes that directory only while the marker still matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restored: Option<RestoredRoot>,
}

/// The identity of a directory Nucleus recreated in place of a lost Barge root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RestoredRoot {
    /// Random token also written inside the directory.
    token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BargeRoot {
    id: String,
    path: PathBuf,
}

#[derive(Clone, Serialize, Deserialize)]
struct Lease {
    instance: String,
    #[serde(flatten)]
    allocation: Allocation,
}

#[derive(Clone, Serialize, Deserialize)]
struct Allocation {
    scratch: BargeScratch,
    #[serde(default)]
    local_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fallback_reason: Option<String>,
    /// Roots this placement allocated and cannot use, journalled until Barge
    /// confirms their release.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    discarded: Vec<BargeScratch>,
}

fn matches_trash_name(entry: &std::ffi::OsStr, folder: &std::ffi::OsStr) -> bool {
    let bytes = entry.as_encoded_bytes();
    let folder = folder.as_encoded_bytes();
    let rest = bytes.strip_prefix(b".barge-claim-").unwrap_or(bytes);
    rest.strip_prefix(folder)
        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(b"."))
}

fn has_trash_entry(root_path: &Path) -> bool {
    let (Some(parent), Some(folder)) = (root_path.parent(), root_path.file_name()) else {
        return false;
    };
    let entries = match fs::read_dir(parent.join(".trash")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    for entry in entries {
        match entry {
            Ok(entry) if matches_trash_name(&entry.file_name(), folder) => return true,
            Ok(_) => {}
            Err(_) => return true,
        }
    }
    false
}

/// Why a placement did not produce a root the run can use.
enum Placement {
    /// The run takes the local run-scratch directory; the log carries the reason.
    Local(String),
    /// The placement could not be journalled, captured or read.
    Failed(ServiceError),
}

pub(crate) enum ReleaseAttempt {
    Released,
    Pending,
    Failed(String),
}

fn remove_restored_dir(path: &Path) -> std::io::Result<()> {
    let mut reclaimed = 0;
    match remove_dir_with_marker(path, RESTORED_MARKER, None, None, &mut reclaimed) {
        Ok(RemoveOutcome::Completed) => Ok(()),
        Ok(RemoveOutcome::BudgetExhausted | RemoveOutcome::WrongDevice) => Err(
            std::io::Error::other("restored test temp removal incomplete"),
        ),
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            if repair_dir_permissions(path, None).is_ok() {
                match remove_dir_with_marker(path, RESTORED_MARKER, None, None, &mut reclaimed)? {
                    RemoveOutcome::Completed => Ok(()),
                    RemoveOutcome::BudgetExhausted | RemoveOutcome::WrongDevice => Err(
                        std::io::Error::other("restored test temp removal incomplete"),
                    ),
                }
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}

impl BargeScratch {
    fn pin(&self, barge: &barge::Barge) -> Result<(), String> {
        barge
            .find_area(&self.area_key)
            .and_then(|area| area.pin(&self.root.id, "Nucleus test temp"))
            .map_err(|error| error.to_string())
    }

    fn release(&self, barge: &barge::Barge, sweep_trash: impl FnOnce() -> bool) -> bool {
        matches!(
            self.release_attempt(barge, sweep_trash),
            ReleaseAttempt::Released
        )
    }

    fn release_attempt(
        &self,
        barge: &barge::Barge,
        sweep_trash: impl FnOnce() -> bool,
    ) -> ReleaseAttempt {
        if !self.area_key.starts_with("scratch-") || !self.area_key.ends_with("/nucleus") {
            return ReleaseAttempt::Pending;
        }
        let area = match barge.find_area(&self.area_key) {
            Ok(area) => area,
            Err(error) if error.kind() == barge::ErrorKind::NotFound => {
                return match &self.restored {
                    // A restored directory is Nucleus's to remove even when the
                    // area record is gone.
                    Some(restored) => self.release_restored(restored, sweep_trash),
                    None if !has_trash_entry(&self.root.path) || sweep_trash() => {
                        ReleaseAttempt::Released
                    }
                    None => ReleaseAttempt::Pending,
                };
            }
            Err(_) => return ReleaseAttempt::Pending,
        };
        let Ok(listing) = area.list_without_bytes() else {
            return ReleaseAttempt::Pending;
        };
        let Some(listed) = listing.get(&self.root.id) else {
            // Only a directory Nucleus itself restored carries a matching
            // marker; anything else at the path is not ours to delete.
            return match &self.restored {
                Some(restored) => self.release_restored(restored, sweep_trash),
                None if !has_trash_entry(&self.root.path) || sweep_trash() => {
                    ReleaseAttempt::Released
                }
                None => ReleaseAttempt::Pending,
            };
        };
        if listed.path != self.root.path {
            return match &self.restored {
                Some(restored) => self.release_restored(restored, sweep_trash),
                None if matches!(
                    self.root.path.symlink_metadata(),
                    Err(error) if error.kind() == ErrorKind::NotFound
                ) && (!has_trash_entry(&self.root.path) || sweep_trash()) =>
                {
                    ReleaseAttempt::Released
                }
                None => ReleaseAttempt::Pending,
            };
        }
        if listed.pinned
            && let Err(error) = area.unpin(&self.root.id)
            && error.kind() != barge::ErrorKind::NotFound
        {
            return ReleaseAttempt::Pending;
        }
        match evict_barge_with_repair(&area, &self.root.id, &self.root.path) {
            Ok(eviction) => {
                if eviction.deleted
                    && eviction.area == self.area_key
                    && eviction.id == self.root.id
                    && eviction.path == self.root.path
                {
                    ReleaseAttempt::Released
                } else {
                    ReleaseAttempt::Pending
                }
            }
            Err(error) if error.kind() == barge::ErrorKind::NotFound => {
                if !has_trash_entry(&self.root.path) || sweep_trash() {
                    ReleaseAttempt::Released
                } else {
                    ReleaseAttempt::Pending
                }
            }
            Err(error) if error.kind() == barge::ErrorKind::Io => {
                ReleaseAttempt::Failed(error.to_string())
            }
            Err(_) => ReleaseAttempt::Pending,
        }
    }

    fn release_restored(
        &self,
        restored: &RestoredRoot,
        sweep_trash: impl FnOnce() -> bool,
    ) -> ReleaseAttempt {
        match self.root.path.symlink_metadata() {
            // Nothing of Nucleus's is left; confirm Barge holds no trash.
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if !has_trash_entry(&self.root.path) || sweep_trash() {
                    ReleaseAttempt::Released
                } else {
                    ReleaseAttempt::Pending
                }
            }
            Ok(metadata) if metadata.is_dir() => {
                let ours = fs::read(self.root.path.join(RESTORED_MARKER))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<RestoredRoot>(&bytes).ok())
                    .is_some_and(|marker| marker.token == restored.token);
                if !ours {
                    return ReleaseAttempt::Pending;
                }
                match remove_restored_dir(&self.root.path) {
                    Ok(()) => ReleaseAttempt::Released,
                    Err(error) => ReleaseAttempt::Failed(error.to_string()),
                }
            }
            // A symlink or a file there was not created by the restoration.
            Ok(_) | Err(_) => ReleaseAttempt::Pending,
        }
    }
}

fn preferred_test_temp(
    barge: &barge::Barge,
    scratch_root: &Path,
    label: &str,
    placement: TestTempPlacement,
    socket_budget: usize,
    journal: &mut dyn FnMut(&Allocation) -> Result<(), ServiceError>,
) -> Result<Allocation, Placement> {
    let volumes = barge
        .volumes()
        .map_err(|error| Placement::Local(error.to_string()))?;
    let disk = || {
        volumes
            .iter()
            .filter(|volume| {
                let spec = volume.spec();
                spec.ram.is_none()
                    && spec.mount != Path::new("/")
                    && scratch_root.starts_with(&spec.mount)
            })
            .max_by_key(|volume| volume.spec().mount.components().count())
    };
    // Why this run is not on the RAM volume; the scratch drive serves it either
    // way, so the reason rides the existing fallback line.
    let reason = match placement {
        // A project on the scratch drive skips RAM entirely.
        TestTempPlacement::Scratch => SCRATCH_DRIVE.to_owned(),
        TestTempPlacement::Ram => {
            let ram = volumes
                .iter()
                .find(|volume| volume.name() == RAM && volume.spec().ram.is_some())
                .ok_or_else(|| Placement::Local("no RAM volume declared".to_owned()))?;
            match barge.scratch_preferred(&[RAM], "nucleus", label, ORPHAN_TTL) {
                Ok((area, root)) => {
                    let placed = place(&area, root, &ram.spec().mount, None);
                    let Some(reason) = ram_path_problem(&placed.scratch.root.path, socket_budget)
                    else {
                        return Ok(placed);
                    };
                    // Barge repeats its ownership folder in the RAM mount, so
                    // the canonical root is over the socket budget here. Journal
                    // it before the second allocation, so a refused or
                    // interrupted scratch-drive placement still has a record to
                    // release.
                    journal(&Allocation {
                        scratch: placed.scratch.clone(),
                        local_only: true,
                        fallback_reason: Some(reason.clone()),
                        discarded: Vec::new(),
                    })
                    .map_err(Placement::Failed)?;
                    let Some(disk) = disk() else {
                        return Err(Placement::Local(format!(
                            "{reason}: no scratch drive volume declared"
                        )));
                    };
                    let (area, root) = barge
                        .scratch_preferred(&[disk.name()], "nucleus", label, ORPHAN_TTL)
                        .map_err(|error| {
                            Placement::Local(format!("{reason}; scratch drive: {error}"))
                        })?;
                    let mut allocation = place(&area, root, &disk.spec().mount, Some(reason));
                    allocation.discarded.push(placed.scratch);
                    return Ok(allocation);
                }
                // Barge's ordered API drops earlier errors on success. Request
                // each candidate once so the log keeps the first reason.
                Err(error)
                    if matches!(
                        error.kind(),
                        barge::ErrorKind::Usage | barge::ErrorKind::UnknownState
                    ) =>
                {
                    return Err(Placement::Local(error.to_string()));
                }
                Err(error) => error.to_string(),
            }
        }
    };
    let Some(disk) = disk() else {
        return Err(Placement::Local(format!(
            "{reason}: no scratch drive volume declared"
        )));
    };
    let (area, root) = barge
        .scratch_preferred(&[disk.name()], "nucleus", label, ORPHAN_TTL)
        .map_err(|error| Placement::Local(format!("{reason}; scratch drive: {error}")))?;
    Ok(place(&area, root, &disk.spec().mount, Some(reason)))
}

/// Why a canonical RAM root cannot serve a role, or nothing when it can. A role
/// binds sockets inside its temp, and Darwin caps a socket path at 104 bytes.
fn ram_path_problem(path: &Path, socket_budget: usize) -> Option<String> {
    let bytes = path.as_os_str().len();
    (bytes > socket_budget).then(|| {
        format!("RAM test temp path is {bytes} bytes, over the {socket_budget}-byte socket budget")
    })
}

/// The allocation a placed Barge root becomes once its path is verified as a
/// real directory a role can use.
fn place(
    area: &barge::Scratch,
    root: barge::Root,
    mount: &Path,
    reason: Option<String>,
) -> Allocation {
    let path = &root.path;
    let failure = (!path.starts_with(mount)
        || !path.is_absolute()
        || !path
            .canonicalize()
            .is_ok_and(|canonical| canonical == *path)
        || !path.is_dir()
        || fs::set_permissions(path, fs::Permissions::from_mode(0o700)).is_err())
    .then(|| "test temp path check failed".to_owned());
    Allocation {
        scratch: BargeScratch {
            area_key: area.area().key().label(),
            volume_name: area.area().volume().name().to_owned(),
            root: BargeRoot {
                id: root.id,
                path: root.path,
            },
            restored: None,
        },
        local_only: failure.is_some(),
        fallback_reason: failure.or(reason),
        discarded: Vec::new(),
    }
}

fn provision(
    root: &StorageDirectory,
    instance: &str,
    run: &Path,
    select: impl FnOnce(
        &Path,
        &str,
        &mut dyn FnMut(&Allocation) -> Result<(), ServiceError>,
    ) -> Result<Allocation, Placement>,
    pin: impl FnOnce(&BargeScratch) -> Result<(), String>,
    release: impl Fn(&BargeScratch) -> bool,
) -> Result<PathBuf, ServiceError> {
    let relative = relative_path(instance);
    allocate(root, instance, run)?;
    root.ensure_child(Path::new(LEASES))?;
    let temp = if let Some(recorded) = TestTemp::read(run)? {
        recorded
    } else {
        let label = relative
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(ServiceError::Ticket)?;
        let leases = root.path().join(LEASES);
        let lease = leases.join(label);
        let mut fallback_reason = None;
        let allocated = match fs::read(&lease) {
            Ok(bytes) => {
                let pending: Lease = serde_json::from_slice(&bytes).map_err(StoreError::from)?;
                if pending.instance != instance {
                    return Err(ServiceError::Ticket);
                }
                Some(pending)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let mut journal = |allocation: &Allocation| -> Result<(), ServiceError> {
                    record(
                        &lease,
                        &Lease {
                            instance: instance.to_owned(),
                            allocation: allocation.clone(),
                        },
                    )
                };
                match select(root.path(), label, &mut journal) {
                    Ok(allocation) => Some(Lease {
                        instance: instance.to_owned(),
                        allocation,
                    }),
                    Err(Placement::Local(reason)) => {
                        fallback_reason = Some(reason);
                        None
                    }
                    Err(Placement::Failed(error)) => return Err(error),
                }
            }
            Err(error) => return Err(error.into()),
        };
        let mut temp = TestTemp::Local;
        if let Some(mut allocated) = allocated {
            // Journal the allocation first, including any root this placement
            // cannot use, then give those back and clear the ones Barge
            // confirms. A crash in between leaves the intent to release.
            record(&lease, &allocated)?;
            nucleus_core::durability::sync_all(&fs::File::open(root.path())?)?;
            if !allocated.allocation.discarded.is_empty() {
                allocated
                    .allocation
                    .discarded
                    .retain(|scratch| !release(scratch));
                record(&lease, &allocated)?;
                nucleus_core::durability::sync_all(&fs::File::open(root.path())?)?;
            }
            if allocated.allocation.local_only {
                fallback_reason = Some(
                    allocated
                        .allocation
                        .fallback_reason
                        .unwrap_or_else(|| "Barge selected local fallback".into()),
                );
            } else {
                match pin(&allocated.allocation.scratch) {
                    Ok(()) => {
                        fallback_reason = allocated.allocation.fallback_reason;
                        temp = TestTemp::Barge(allocated.allocation.scratch);
                    }
                    Err(error) => fallback_reason = Some(format!("Barge pin failed: {error}")),
                }
            }
        }
        record(&run.join(RECEIPT), &temp)?;
        if let Some(reason) = fallback_reason {
            log_fallback(instance, &reason);
        }
        temp
    };
    materialize(root, instance, &relative, run, temp)
}

fn log_fallback(instance: &str, reason: &str) {
    crate::diagnostics::line(format_args!("test temp fallback for {instance}: {reason}"));
}

fn log_restored(instance: &str, path: &Path) {
    crate::diagnostics::line(format_args!(
        "test temp root restored in place for {instance}: {}",
        path.display()
    ));
}

fn record(path: &Path, value: &impl Serialize) -> Result<(), ServiceError> {
    let directory = path.parent().ok_or(ServiceError::Ticket)?;
    let bytes = serde_json::to_vec(value).map_err(StoreError::from)?;
    write_owned(directory, path, &bytes, 0o600)?;
    nucleus_core::durability::sync_all(&fs::File::open(directory)?)?;
    Ok(())
}

/// A local test temp is the run's own leaf, or a child of a run directory the
/// run lease placed outside the scratch root.
fn ensure_local_temp_dir(
    root: &StorageDirectory,
    relative: &Path,
    run: &Path,
    path: &Path,
) -> Result<(), ServiceError> {
    if root.path().join(relative) == run {
        root.ensure_child(&relative.join(TEMP_LEAF))?;
    } else {
        fs::create_dir_all(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn materialize(
    root: &StorageDirectory,
    instance: &str,
    relative: &Path,
    run: &Path,
    temp: TestTemp,
) -> Result<PathBuf, ServiceError> {
    let path = run.join(TEMP_LEAF);
    match temp {
        TestTemp::Local => {
            ensure_local_temp_dir(root, relative, run, &path)?;
            Ok(path)
        }
        TestTemp::Barge(scratch) => {
            let target = scratch.root.path;
            // A recorded root only serves a role when it is still there.
            // Anything else in the receipt becomes the run-scratch directory,
            // so the next launch still gets a real path that works.
            let reason = if path
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.is_dir())
            {
                Some("run scratch already holds a local test temp".to_owned())
            } else if !target.try_exists()? {
                Some("test temp path was lost".to_owned())
            } else {
                None
            };
            if let Some(reason) = reason {
                match fs::read_link(&path) {
                    Ok(current) if current == target => fs::remove_file(&path)?,
                    Ok(_) => return Err(ServiceError::Ticket),
                    Err(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::NotFound | ErrorKind::InvalidInput
                        ) => {}
                    Err(error) => return Err(error.into()),
                }
                ensure_local_temp_dir(root, relative, run, &path)?;
                record(&run.join(RECEIPT), &TestTemp::Local)?;
                log_fallback(instance, &reason);
                return Ok(path);
            }
            // Barge's managed mount can already exceed the Unix socket limit.
            // A short path lets tests bind sockets without moving their data.
            match symlink(&target, &path) {
                Ok(()) => nucleus_core::durability::sync_all(&fs::File::open(run)?)?,
                Err(error)
                    if error.kind() == ErrorKind::AlreadyExists
                        && fs::read_link(&path).is_ok_and(|current| current == target) => {}
                Err(error) => return Err(error.into()),
            }
            // A role reaches its temp through the canonical root, never through
            // the run-scratch symlink the engine keeps for recovery.
            Ok(target)
        }
    }
}

/// The identity written inside a restored directory, if one is there.
/// Record a root the restoration allocated, or clear it once Barge confirms its
/// release, so a failed or uncertain release is retried by housekeeping.
fn journal_lease(
    lease: Option<&Lease>,
    lease_path: &Path,
    scratch: &BargeScratch,
    held: Option<&BargeScratch>,
) -> Result<(), ServiceError> {
    let Some(mut entry) = lease.cloned() else {
        return Ok(());
    };
    if entry.allocation.scratch.root.path != scratch.root.path {
        return Ok(());
    }
    entry.allocation.scratch = scratch.clone();
    if let Some(held) = held
        && !entry
            .allocation
            .discarded
            .iter()
            .any(|other| other.root.id == held.root.id && other.root.path == held.root.path)
    {
        entry.allocation.discarded.push(held.clone());
    }
    record(lease_path, &entry)
}

fn read_marker(path: &Path) -> Option<RestoredRoot> {
    fs::read(path.join(RESTORED_MARKER))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

fn write_marker(path: &Path, restored: &RestoredRoot) -> Result<(), ServiceError> {
    record(&path.join(RESTORED_MARKER), restored)?;
    nucleus_core::durability::sync_all(&fs::File::open(path)?)?;
    Ok(())
}

/// Where a restoration is built before it is published at its path. Naming it
/// from the recorded token makes a retry replace its own unfinished build.
fn staging_path(area: &Path, restored: &RestoredRoot) -> PathBuf {
    area.join(format!("{RESTORED_MARKER}.restore-{}", restored.token))
}

/// Create a Barge root's canonical path after its volume lost it, carrying the
/// identity already recorded for it. The contents are gone with the volume, as
/// expected of RAM, but the path a live run was assigned keeps working.
///
/// The directory is built beside the path with its marker inside and published
/// with one rename, so a directory at the path always carries the marker of the
/// restoration that created it. A directory already there is never claimed.
fn create_restored(
    area: &Path,
    path: &Path,
    restored: &RestoredRoot,
) -> Result<bool, ServiceError> {
    let staging = staging_path(area, restored);
    let parent = area;
    // A stopped pass left its own unfinished build under the same identity.
    if staging
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
        && fs::remove_dir_all(&staging).is_err()
    {
        return Ok(false);
    }
    if fs::create_dir(&staging).is_err()
        || fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).is_err()
    {
        let _ = fs::remove_dir_all(&staging);
        return Ok(false);
    }
    if let Err(error) = write_marker(&staging, restored) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    nucleus_core::durability::sync_all(&fs::File::open(parent)?)?;
    if path.symlink_metadata().is_ok() {
        // Something else is already at the path; it is not ours to replace.
        let _ = fs::remove_dir_all(&staging);
        return Ok(false);
    }
    match fs::rename(&staging, path) {
        Ok(()) => {
            nucleus_core::durability::sync_all(&fs::File::open(parent)?)?;
            Ok(true)
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            if path.symlink_metadata().is_ok() {
                Ok(false)
            } else {
                Err(error.into())
            }
        }
    }
}

/// The directory a recorded Barge root belongs in, so a lost root can be
/// recreated there, and any root allocated to rebuild the area. A volume that
/// came back without its scratch area is asked to rebuild it through one
/// allocation the caller gives back and journals until Barge confirms it.
fn ready_area(
    barge: &barge::Barge,
    scratch: &BargeScratch,
) -> Option<(PathBuf, Option<BargeScratch>)> {
    let area = barge.find_area(&scratch.area_key).ok()?;
    if let Ok(barge::Location::Volume(directory)) = area.location()
        && directory.is_dir()
    {
        return Some((directory, None));
    }
    let (warm, root) = barge
        .scratch_preferred(
            &[scratch.volume_name.as_str()],
            "nucleus",
            "restore",
            ORPHAN_TTL,
        )
        .ok()?;
    let throwaway = BargeScratch {
        area_key: warm.area().key().label(),
        volume_name: scratch.volume_name.clone(),
        root: BargeRoot {
            id: root.id,
            path: root.path,
        },
        restored: None,
    };
    match area.location().ok()? {
        barge::Location::Volume(directory) if directory.is_dir() => {
            Some((directory, Some(throwaway)))
        }
        _ => None,
    }
}

/// Prepare the area a recovery needs, or nothing while the volume, Barge or its
/// state is unavailable. The returned root, when present, must be released and
/// journalled by the caller.
pub(crate) fn ready_test_temp_area(
    scratch: &BargeScratch,
) -> Option<(PathBuf, Option<BargeScratch>)> {
    if cfg!(test) {
        return None;
    }
    let barge = barge::Barge::open().ok()?;
    ready_area(&barge, scratch)
}

pub(crate) fn recover_test_temp(
    root: &StorageDirectory,
    instance: &str,
    directory: &Path,
    custody: &nucleus_work::Custody,
    ready: impl Fn(&BargeScratch) -> Option<(PathBuf, Option<BargeScratch>)>,
    release: impl Fn(&BargeScratch) -> bool,
) -> Result<(), ServiceError> {
    let relative = relative_path(instance);
    let Some(TestTemp::Barge(mut scratch)) = TestTemp::read(directory)? else {
        return Ok(());
    };
    let lease_path = root
        .path()
        .join(LEASES)
        .join(relative.file_name().ok_or(ServiceError::Ticket)?);
    let lease = match fs::read(&lease_path) {
        Ok(bytes) => {
            let entry: Lease = serde_json::from_slice(&bytes).map_err(StoreError::from)?;
            (entry.instance == instance).then_some(entry)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let path = scratch.root.path.clone();
    let recorded = |scratch: &BargeScratch| -> Result<(), ServiceError> {
        record(&directory.join(RECEIPT), &TestTemp::Barge(scratch.clone()))
    };

    // A missing directory is recreated where the role was told to look, with
    // the identity recorded first so an interruption at any point is retried.
    if !directory.join(TEMP_LEAF).try_exists()? {
        // An absent volume, an unopenable Barge, an unreadable state or a scratch
        // area Barge cannot re-establish all read as unavailable: keep the
        // receipt and retry on the next pass.
        let Some((area, throwaway)) = ready(&scratch) else {
            return Ok(());
        };
        if scratch.restored.is_none() {
            let mut token = [0; 16];
            getrandom::fill(&mut token).map_err(|_| ServiceError::Ticket)?;
            scratch.restored = Some(RestoredRoot {
                token: hex::encode(token),
            });
        }
        root.verify().map_err(nucleus_work::WorkError::from)?;
        let _step = custody.mutate().map_err(nucleus_work::WorkError::from)?;
        recorded(&scratch)?;
        // Journalled before the release attempt, so a failure keeps a record.
        journal_lease(lease.as_ref(), &lease_path, &scratch, throwaway.as_ref())?;
        if let Some(throwaway) = &throwaway
            && release(throwaway)
        {
            journal_lease(lease.as_ref(), &lease_path, &scratch, None)?;
        }
        let restored = scratch.restored.clone().ok_or(ServiceError::Ticket)?;
        if create_restored(&area, &path, &restored)? {
            log_restored(instance, &path);
        }
        return Ok(());
    }

    // The directory is there. Only a marker the restoration itself wrote makes
    // it Nucleus's; a recorded intent does not identify what now sits at the
    // path, so it is never used to claim a directory.
    let marker = path
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
        .then(|| read_marker(&path))
        .flatten()
        .filter(|marker| {
            // A marker that disagrees with the recorded identity is foreign.
            scratch
                .restored
                .as_ref()
                .is_none_or(|restored| restored.token == marker.token)
        });
    let adopt = match (&scratch.restored, &marker) {
        // A pass wrote the marker and stopped before recording the identity.
        (None, Some(marker)) => Some(marker.clone()),
        _ => None,
    };
    if let Some(restored) = &adopt {
        scratch.restored = Some(restored.clone());
    }
    let unleased = lease.as_ref().is_some_and(|entry| {
        entry.allocation.scratch.root.path == scratch.root.path
            && entry.allocation.scratch.restored != scratch.restored
    });
    if adopt.is_none() && !unleased {
        return Ok(());
    }
    root.verify().map_err(nucleus_work::WorkError::from)?;
    let _step = custody.mutate().map_err(nucleus_work::WorkError::from)?;
    if adopt.is_some() {
        recorded(&scratch)?;
    }
    journal_lease(lease.as_ref(), &lease_path, &scratch, None)?;
    Ok(())
}

pub(crate) fn prepare_test_temp(
    root: &StorageDirectory,
    instance: &str,
    run: &Path,
    placement: TestTempPlacement,
) -> Result<PathBuf, ServiceError> {
    provision(
        root,
        instance,
        run,
        |scratch_root, label, journal| {
            if cfg!(test) {
                return Err(Placement::Local(
                    "Barge disabled in service fixtures".into(),
                ));
            }
            let barge =
                barge::Barge::open().map_err(|error| Placement::Local(error.to_string()))?;
            preferred_test_temp(
                &barge,
                scratch_root,
                label,
                placement,
                RAM_PATH_BUDGET,
                journal,
            )
        },
        |scratch| {
            let barge = barge::Barge::open().map_err(|error| error.to_string())?;
            scratch.pin(&barge)
        },
        |scratch| {
            if cfg!(test) {
                return false;
            }
            let Ok(barge) = barge::Barge::open() else {
                return false;
            };
            scratch.release(&barge, || false)
        },
    )
}

/// Reconcile test temp leases for inactive runs without waiting for run scratch
/// reclaim. A failed release stays pending so the next sweep retries it.
#[cfg(test)]
pub(crate) fn collect_released_test_temp(
    root: &StorageDirectory,
    custody: &nucleus_work::Custody,
    inactive: impl FnMut(&str) -> bool,
    clear: impl FnMut(&Path) -> bool,
    mut release: impl FnMut(&BargeScratch) -> bool,
) -> Result<(), ServiceError> {
    let mut failure_log = FailureLog::default();
    let _ = collect_released_test_temp_with_failures(
        root,
        custody,
        &mut failure_log,
        inactive,
        clear,
        |scratch| {
            if release(scratch) {
                ReleaseAttempt::Released
            } else {
                ReleaseAttempt::Pending
            }
        },
    )?;
    Ok(())
}

fn report_failure(
    failure_log: &mut FailureLog,
    key: &OsString,
    error: &str,
    failures: &mut Vec<String>,
) {
    if let Some(line) = failure_log.record(key, error) {
        failures.push(line);
    }
}

fn read_lease_or_report(
    path: &Path,
    key: &OsString,
    failure_log: &mut FailureLog,
    failures: &mut Vec<String>,
) -> Option<Lease> {
    let read = fs::read(path)
        .map_err(|error| error.to_string())
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()));
    match read {
        Ok(lease) => Some(lease),
        Err(error) => {
            report_failure(failure_log, key, &error, failures);
            None
        }
    }
}

pub(crate) fn collect_released_test_temp_with_failures(
    root: &StorageDirectory,
    custody: &nucleus_work::Custody,
    failure_log: &mut FailureLog,
    mut inactive: impl FnMut(&str) -> bool,
    mut clear: impl FnMut(&Path) -> bool,
    mut release: impl FnMut(&BargeScratch) -> ReleaseAttempt,
) -> Result<Vec<String>, ServiceError> {
    let leases = root.path().join(LEASES);
    match leases.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(ServiceError::Ticket),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            failure_log.clear_all();
            return Ok(Vec::new());
        }
        Err(error) => return Err(error.into()),
    }
    let entries = match fs::read_dir(&leases) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            failure_log.clear_all();
            return Ok(Vec::new());
        }
        Err(error) => return Err(error.into()),
    };
    let mut seen_keys = Vec::new();
    let mut failures = Vec::new();
    for entry in entries {
        // One bad entry is reported and skipped; the rest of the sweep goes on.
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                let key = OsString::from("leases");
                report_failure(failure_log, &key, &error.to_string(), &mut failures);
                seen_keys.push(key);
                continue;
            }
        };
        let key = entry.file_name();
        if key.len() != 12 || !key.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit) {
            continue;
        }
        seen_keys.push(key.clone());
        match entry.file_type() {
            Ok(kind) if !kind.is_file() => continue,
            Ok(_) => {}
            Err(error) => {
                report_failure(failure_log, &key, &error.to_string(), &mut failures);
                continue;
            }
        }
        let Some(lease) = read_lease_or_report(&entry.path(), &key, failure_log, &mut failures)
        else {
            continue;
        };
        let relative = relative_path(&lease.instance);
        if relative.file_name() != Some(entry.file_name().as_os_str()) || !inactive(&lease.instance)
        {
            continue;
        }
        let scratch = lease.allocation.scratch;
        match scratch.root.path.try_exists() {
            Ok(true) if !clear(&scratch.root.path) => continue,
            Ok(_) => {}
            Err(error) => {
                report_failure(failure_log, &key, &error.to_string(), &mut failures);
                continue;
            }
        }
        root.verify().map_err(nucleus_work::WorkError::from)?;
        let _step = custody.mutate().map_err(nucleus_work::WorkError::from)?;
        if !matches!(root.path().join(&relative).symlink_metadata(), Err(error) if error.kind() == ErrorKind::NotFound)
        {
            continue;
        }
        let mut attempt = release(&scratch);
        if matches!(attempt, ReleaseAttempt::Released) {
            // A placement may have journalled a root it could not give back;
            // the lease stays until Barge confirms each one.
            for discarded in &lease.allocation.discarded {
                attempt = release(discarded);
                if !matches!(attempt, ReleaseAttempt::Released) {
                    break;
                }
            }
        }
        match attempt {
            ReleaseAttempt::Released => {
                let removed = fs::remove_file(entry.path())
                    .and_then(|()| nucleus_core::durability::sync_all(&fs::File::open(&leases)?));
                match removed {
                    Ok(()) => failure_log.clear(&key),
                    Err(error) => {
                        report_failure(failure_log, &key, &error.to_string(), &mut failures);
                    }
                }
            }
            ReleaseAttempt::Pending => {}
            ReleaseAttempt::Failed(reason) => {
                report_failure(failure_log, &key, &reason, &mut failures);
            }
        }
    }
    failure_log.retain_keys(&seen_keys);
    Ok(failures)
}

pub(crate) fn release_test_temp_with(
    root: &StorageDirectory,
    scratch: &BargeScratch,
    barge: Option<&barge::Barge>,
) -> bool {
    matches!(
        release_test_temp_attempt(root, scratch, barge),
        ReleaseAttempt::Released
    )
}

pub(crate) fn release_test_temp_attempt(
    root: &StorageDirectory,
    scratch: &BargeScratch,
    barge: Option<&barge::Barge>,
) -> ReleaseAttempt {
    let opened;
    let barge = match barge {
        Some(barge) => barge,
        None if cfg!(test) => return ReleaseAttempt::Pending,
        None => {
            let Ok(barge) = barge::Barge::open() else {
                return ReleaseAttempt::Pending;
            };
            opened = barge;
            &opened
        }
    };
    #[cfg(not(test))]
    let sweep_trash = || {
        let cli = BargeCli(root.path());
        cli.sweep_trash(&scratch.area_key, &scratch.volume_name, &scratch.root.path)
    };
    #[cfg(test)]
    let sweep_trash = || {
        let _ = root;
        barge
            .find_area(&scratch.area_key)
            .and_then(|area| area.sweep_trash())
            .is_ok_and(|report| report.kept.is_empty())
    };
    scratch.release_attempt(barge, sweep_trash)
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, os::unix::net::UnixListener, sync::Arc};

    use nucleus_forge::GitHub;
    use serde_json::json;

    use super::*;

    #[test]
    fn nextest_passes_managed_test_temp_to_test_processes() {
        let Some(assigned) =
            std::env::var_os("NUCLEUS_TEST_TMPDIR").filter(|path| !path.is_empty())
        else {
            return;
        };
        // The setup script and Oxide's test runner both publish a physical
        // path, so compare resolved paths: the same directory reached through
        // a symlink is the same temp, and a different directory never is.
        let assigned = std::fs::canonicalize(&assigned).expect("resolve the assigned test temp");
        for variable in ["TMPDIR", "TMP", "TEMP"] {
            let found = std::env::var_os(variable)
                .unwrap_or_else(|| panic!("{variable} is not set for the test process"));
            assert_eq!(
                std::fs::canonicalize(&found)
                    .unwrap_or_else(|error| panic!("resolve {variable}: {error}")),
                assigned,
                "{variable} does not name the assigned test temp"
            );
        }
        let directory = tempfile::Builder::new()
            .prefix("s")
            .rand_bytes(4)
            .tempdir()
            .unwrap();
        let directory = directory
            .path()
            .canonicalize()
            .expect("resolve the test temp directory");
        assert!(
            directory.starts_with(&assigned),
            "a test temp directory escaped the assigned test temp"
        );
        let socket = directory.join("engine.sock");
        UnixListener::bind(&socket).expect("bind a Unix socket through assigned test temp");
    }

    #[derive(Debug)]
    struct TestOs {
        fake: barge::FakeOs,
        ram: PathBuf,
    }

    impl barge::Os for TestOs {
        fn volume_identity(&self, path: &Path) -> barge::Result<Option<String>> {
            self.fake.volume_identity(path)
        }
        fn free_bytes(&self, path: &Path) -> barge::Result<u64> {
            self.fake.free_bytes(path)
        }
        fn is_ram_mount(&self, path: &Path) -> barge::Result<bool> {
            Ok(path == self.ram)
        }
    }

    struct TestBargeFixture {
        _temp: tempfile::TempDir,
        ram: PathBuf,
        ram_uuid: &'static str,
        barge: barge::Barge,
    }

    fn open_test_barge(scratch_root: &Path, ram_free: u64) -> TestBargeFixture {
        use std::sync::Arc;
        let temp = tempfile::tempdir().unwrap();
        let ram = temp.path().canonicalize().unwrap().join("ram");
        fs::create_dir(&ram).unwrap();
        let ram_uuid = "9714DB27-0762-4463-9903-A6FAAEE50683";
        let disk_uuid = "a74e237f-a070-417c-b83e-ab5f4cfaf15d";
        let os = Arc::new(TestOs {
            fake: barge::FakeOs::new(),
            ram: ram.clone(),
        });
        os.fake.add_volume(&ram, Some(ram_uuid), ram_free);
        os.fake
            .add_volume(scratch_root, Some(disk_uuid), 10_000_000);
        let barge = barge::Barge::open_with(
            temp.path().join("state"),
            Arc::clone(&os) as Arc<dyn barge::Os>,
            Arc::new(barge::ManualClock::new(1_000)),
        )
        .unwrap();
        fs::write(
            barge.state_dir().join("volumes.json"),
            json!({
                "schema": "barge.volumes/1",
                "volumes": [
                    {
                        "name": "RAM",
                        "uuid": ram_uuid,
                        "mount": ram,
                        "root_dir": format!("barge-ram-{}", ram_uuid.to_ascii_lowercase()),
                        "availability": "ephemeral",
                        "durability": "expendable",
                        "reserve_bytes": 100,
                        "floor_bytes": 0,
                        "ram": {"size_bytes": 20_000_000, "source": "tmpfs"}
                    },
                    {
                        "name": "Scratch",
                        "uuid": disk_uuid,
                        "mount": scratch_root,
                        "root_dir": "",
                        "availability": "permanent",
                        "durability": "expendable",
                        "reserve_bytes": 0,
                        "floor_bytes": 0
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        TestBargeFixture {
            _temp: temp,
            ram,
            ram_uuid,
            barge,
        }
    }

    fn done_reservation(id: &str, head: &nucleus_core::Head) -> (nucleus_core::Task, String) {
        let (mut task, credential, mut obs) =
            crate::tests::reservation(id, nucleus_core::Entry::Brief, head);
        let instance = task.run().unwrap().launch().instance.clone();
        let pr = nucleus_core::PullRequest {
            url: "https://github.com/owner/repo/pull/1".into(),
            head: head.clone(),
        };
        task.record_report(
            &instance,
            credential.as_bytes(),
            nucleus_core::Report::Work(pr.clone().into()),
        )
        .unwrap();
        obs.forge = nucleus_core::Observed::Known(nucleus_core::Forge::Open {
            pr,
            checks: nucleus_core::CheckState::Ready,
        });
        obs.host = nucleus_core::Observed::Known(nucleus_core::Host::Current {
            instance: instance.clone(),
            state: nucleus_core::RunState::Ended,
        });
        let _ = task.reconcile(&obs);
        task.command(
            nucleus_core::Command::Done {
                reason: "fixture".into(),
            },
            &nucleus_core::Authority::Operator {
                actor: "fixture".into(),
            },
            &obs,
        )
        .unwrap();
        (task, instance)
    }

    fn provision_barge_run(
        root: &StorageDirectory,
        barge: &barge::Barge,
        instance: &str,
    ) -> (
        super::super::RunScratch,
        PathBuf,
        std::ffi::OsString,
        BargeScratch,
    ) {
        let run_scratch =
            super::super::run_root::prepare_run_scratch_with_barge(root, instance, barge).unwrap();
        let temp = provision(
            root,
            instance,
            &run_scratch.path,
            |disk, label, journal| {
                preferred_test_temp(
                    barge,
                    disk,
                    label,
                    TestTempPlacement::Ram,
                    RAM_PATH_BUDGET,
                    journal,
                )
            },
            |scratch| scratch.pin(barge),
            |scratch| scratch.release(barge, || false),
        )
        .unwrap();
        let key = relative_path(instance).file_name().unwrap().to_owned();
        let lease: Lease =
            serde_json::from_slice(&fs::read(root.path().join(LEASES).join(&key)).unwrap())
                .unwrap();
        (run_scratch, temp, key, lease.allocation.scratch)
    }

    #[test]
    fn missing_root_waits_for_pending_trash_before_dropping_lease() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let fixture = open_test_barge(root.path(), 10_000_000);
        let run_instance = "task-t-trash-source-run-1";
        let (_, _, _, source_barge) = provision_barge_run(root, &fixture.barge, run_instance);
        let area_dir = fixture
            .ram
            .join(format!(
                "barge-ram-{}",
                fixture.ram_uuid.to_ascii_lowercase()
            ))
            .join("nucleus");
        let trash_folder = "001122334455-aabbccddeeff0011";
        let trash_entry = area_dir.join(".trash").join(trash_folder);
        fs::create_dir_all(&trash_entry).unwrap();
        fs::write(trash_entry.join("payload"), b"kept").unwrap();
        let trash_scratch = BargeScratch {
            area_key: source_barge.area_key,
            volume_name: RAM.into(),
            root: BargeRoot {
                id: "aabbccddeeff0011".into(),
                path: area_dir.join(trash_folder),
            },
            restored: None,
        };
        assert!(!trash_scratch.release(&fixture.barge, || false));
        assert!(trash_scratch.release(&fixture.barge, || {
            fs::remove_dir_all(&trash_entry).unwrap();
            true
        }));
    }

    #[tokio::test]
    async fn housekeeping_releases_unlisted_and_absent_area_roots_with_present_dirs() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let fixture = open_test_barge(root.path(), 10_000_000);
        let head: nucleus_core::Head = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
        let (unlisted_task, unlisted_instance) = done_reservation("t-unlisted-present", &head);
        record_tasks(&service, &[&unlisted_task]).await;

        let (unlisted_run, _, unlisted_key, unlisted_barge) =
            provision_barge_run(root, &fixture.barge, &unlisted_instance);
        let ram_area = fixture.barge.find_area(&unlisted_barge.area_key).unwrap();
        // Drop Barge's root marker so the root is unlisted while its directory remains on disk.
        fs::remove_file(unlisted_barge.root.path.join(".barge-root.json")).unwrap();
        assert!(
            ram_area
                .list_without_bytes()
                .unwrap()
                .get(&unlisted_barge.root.id)
                .is_none()
        );
        assert!(unlisted_barge.root.path.is_dir());

        let absent_present_dir = fixture.ram.join("gone-area/present-root");
        fs::create_dir_all(&absent_present_dir).unwrap();
        fs::set_permissions(&absent_present_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let absent_key = relative_path("task-t-absent-area-present-run-1")
            .file_name()
            .unwrap()
            .to_owned();
        let absent_lease = Lease {
            instance: "task-t-absent-area-present-run-1".into(),
            allocation: Allocation {
                scratch: BargeScratch {
                    area_key: "scratch-00000000000000000000000000000000/nucleus".into(),
                    volume_name: RAM.into(),
                    root: BargeRoot {
                        id: "2233445566778899".into(),
                        path: absent_present_dir.clone(),
                    },
                    restored: None,
                },
                local_only: false,
                fallback_reason: None,
                discarded: Vec::new(),
            },
        };
        record(&root.path().join(LEASES).join(&absent_key), &absent_lease).unwrap();
        assert!(absent_present_dir.is_dir());

        let runtime = tokio::runtime::Handle::current();
        service
            .sweep_released_test_temp_with(Some(fixture.barge.clone()), move |scratch_root| {
                runtime.block_on(nucleus_hosts::TrashCensus::capture(scratch_root.path()))
            })
            .await;

        assert!(!root.path().join(LEASES).join(&unlisted_key).exists());
        assert!(!root.path().join(LEASES).join(&absent_key).exists());
        assert!(unlisted_run.path.is_dir());
        assert!(
            root.path()
                .join(super::super::run_root::LEASES)
                .join(&unlisted_key)
                .is_file()
        );
    }

    async fn record_tasks(service: &crate::Service, tasks: &[&nucleus_core::Task]) {
        let mut state = service.state.lock().await;
        for task in tasks {
            let id = &task.identity().id;
            state
                .store
                .create_with_facts(
                    task,
                    &nucleus_store::EventDraft {
                        at: 1_000,
                        kind: "task_created".into(),
                        detail: String::new(),
                    },
                    nucleus_store::TaskAdmissionFacts::default(),
                )
                .unwrap();
            state.store.record_board_entry(id, 1_000).unwrap();
        }
    }

    #[tokio::test]
    async fn housekeeping_releases_inactive_missing_and_unpinned_test_temp_while_keeping_run_scratch()
     {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let fixture = open_test_barge(root.path(), 10_000_000);
        let head: nucleus_core::Head = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
        let (active_task, _, _) =
            crate::tests::reservation("t-active-run", nucleus_core::Entry::Brief, &head);
        let (done_task, done_instance) = done_reservation("t-done-run", &head);
        let (unpinned_task, unpinned_instance) = done_reservation("t-unpinned-run", &head);
        let (missing_task, missing_instance) = done_reservation("t-missing-run", &head);
        let active_instance = active_task.run().unwrap().launch().instance.clone();
        record_tasks(
            &service,
            &[&active_task, &done_task, &unpinned_task, &missing_task],
        )
        .await;

        let (active_run, active_temp, active_key, active_barge) =
            provision_barge_run(root, &fixture.barge, &active_instance);
        let (done_run, done_temp, done_key, done_barge) =
            provision_barge_run(root, &fixture.barge, &done_instance);
        let (unpinned_run, _, unpinned_key, unpinned_barge) =
            provision_barge_run(root, &fixture.barge, &unpinned_instance);
        let (missing_run, _, missing_key, missing_barge) =
            provision_barge_run(root, &fixture.barge, &missing_instance);

        let ram_area = fixture.barge.find_area(&done_barge.area_key).unwrap();
        assert!(
            ram_area
                .list_without_bytes()
                .unwrap()
                .get(&done_barge.root.id)
                .unwrap()
                .pinned
        );
        ram_area.unpin(&unpinned_barge.root.id).unwrap();
        ram_area.unpin(&missing_barge.root.id).unwrap();
        ram_area.evict(&missing_barge.root.id).unwrap();

        let orphan_area_key = relative_path("task-t-orphan-area-run-1")
            .file_name()
            .unwrap()
            .to_owned();
        let orphan_lease = Lease {
            instance: "task-t-orphan-area-run-1".into(),
            allocation: Allocation {
                scratch: BargeScratch {
                    area_key: "scratch-00000000000000000000000000000000/nucleus".into(),
                    volume_name: RAM.into(),
                    root: BargeRoot {
                        id: "1122334455667788".into(),
                        path: fixture.ram.join("gone-area/missing-root"),
                    },
                    restored: None,
                },
                local_only: false,
                fallback_reason: None,
                discarded: Vec::new(),
            },
        };
        record(
            &root.path().join(LEASES).join(&orphan_area_key),
            &orphan_lease,
        )
        .unwrap();

        let runtime = tokio::runtime::Handle::current();
        service
            .sweep_released_test_temp_with(Some(fixture.barge.clone()), move |scratch_root| {
                runtime.block_on(nucleus_hosts::TrashCensus::capture(scratch_root.path()))
            })
            .await;

        let listing = ram_area.list_without_bytes().unwrap();
        assert!(listing.get(&done_barge.root.id).is_none());
        assert!(!done_barge.root.path.exists());
        assert!(!done_temp.try_exists().unwrap());
        assert!(!root.path().join(LEASES).join(&done_key).exists());
        assert!(listing.get(&unpinned_barge.root.id).is_none());
        assert!(!unpinned_barge.root.path.exists());
        assert!(!root.path().join(LEASES).join(&unpinned_key).exists());
        assert!(!root.path().join(LEASES).join(&missing_key).exists());
        assert!(!root.path().join(LEASES).join(&orphan_area_key).exists());

        for (run_scratch, run_key) in [
            (&done_run, &done_key),
            (&unpinned_run, &unpinned_key),
            (&missing_run, &missing_key),
        ] {
            assert!(run_scratch.path.is_dir());
            assert!(
                root.path()
                    .join(super::super::run_root::LEASES)
                    .join(run_key)
                    .is_file()
            );
        }

        let active_listed = listing.get(&active_barge.root.id).unwrap();
        assert!(active_listed.pinned);
        assert!(active_barge.root.path.is_dir() && active_temp.is_dir());
        assert!(root.path().join(LEASES).join(&active_key).is_file());
        assert!(active_run.path.is_dir());
    }
    #[test]
    fn the_ram_budget_leaves_room_for_a_socket_name() {
        let budget = PathBuf::from(format!("/{}", "a".repeat(RAM_PATH_BUDGET - 1)));
        assert_eq!(budget.as_os_str().len(), RAM_PATH_BUDGET);
        assert_eq!(ram_path_problem(&budget, RAM_PATH_BUDGET), None);
        let over = PathBuf::from(format!("/{}", "a".repeat(RAM_PATH_BUDGET)));
        assert_eq!(
            ram_path_problem(&over, RAM_PATH_BUDGET).as_deref(),
            Some("RAM test temp path is 71 bytes, over the 70-byte socket budget")
        );
        // Darwin caps a Unix socket path at 104 bytes, so the budget still
        // leaves room for a test's socket name.
        assert!(RAM_PATH_BUDGET + "/session-broker.sock".len() < 104);
    }

    const RAM_UUID: &str = "9714DB27-0762-4463-9903-A6FAAEE50683";
    const RAM_AREA: &str = "scratch-9714db27076244639903a6faaee50683/nucleus";

    /// How the configured scratch root is registered as a Barge disk.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum DiskVolume {
        Registered,
        Absent,
        /// Registered with an identity the mounted volume does not have.
        Mismatched,
    }

    const DISK_UUID: &str = "a74e237f-a070-417c-b83e-ab5f4cfaf15d";

    /// A real Barge state beside the fixture: the configured scratch root is
    /// the `Scratch` disk, and the RAM volume is mounted and named the way
    /// Barge declares its own, so the RAM root has the real layout's length.
    fn real_barge(scratch_root: &Path) -> (tempfile::TempDir, Arc<TestOs>, barge::Barge, PathBuf) {
        barge_with(scratch_root, DiskVolume::Registered)
    }

    fn barge_with(
        scratch_root: &Path,
        disk: DiskVolume,
    ) -> (tempfile::TempDir, Arc<TestOs>, barge::Barge, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        // The engine refuses a root whose canonical path differs from the one
        // Barge returns, and the default temp dir can be reached by a symlink.
        let base = home.path().canonicalize().unwrap();
        let ram = base.join(format!("barge-ram-{}", RAM_UUID.to_ascii_lowercase()));
        fs::create_dir(&ram).unwrap();
        let os = Arc::new(TestOs {
            fake: barge::FakeOs::new(),
            ram: ram.clone(),
        });
        os.fake.add_volume(&ram, Some(RAM_UUID), 1_000_000);
        if disk != DiskVolume::Absent {
            os.fake.add_volume(scratch_root, Some(DISK_UUID), 1_000_000);
        }
        let barge = barge::Barge::open_with(
            base.join("state"),
            os.clone(),
            Arc::new(barge::ManualClock::new(1_000)),
        )
        .unwrap();
        let mut volumes = vec![json!({
            "name":"RAM", "uuid":RAM_UUID, "mount":ram,
            "root_dir":format!("barge-ram-{}", RAM_UUID.to_ascii_lowercase()),
            "availability":"ephemeral", "durability":"expendable", "reserve_bytes":100,
            "floor_bytes":0, "ram":{"size_bytes":2_000_000,"source":"tmpfs"}
        })];
        if disk != DiskVolume::Absent {
            volumes.push(json!({
                "name":"Scratch",
                "uuid": if disk == DiskVolume::Mismatched { "ffffffff-ffff-ffff-ffff-ffffffffffff" } else { DISK_UUID },
                "mount":scratch_root, "root_dir":"", "availability":"permanent",
                "durability":"expendable", "reserve_bytes":0, "floor_bytes":0
            }));
        }
        fs::write(
            barge.state_dir().join("volumes.json"),
            json!({"schema": "barge.volumes/1", "volumes": volumes}).to_string(),
        )
        .unwrap();
        (home, os, barge, ram)
    }

    /// The area directory a Barge root belongs in, as Barge reports it.
    fn area_of(scratch: &BargeScratch) -> Option<(PathBuf, Option<BargeScratch>)> {
        scratch
            .root
            .path
            .parent()
            .map(|area| (area.to_path_buf(), None))
    }

    fn release_of<'a>(
        root: &'a StorageDirectory,
        barge: &'a barge::Barge,
    ) -> impl Fn(&BargeScratch) -> bool + 'a {
        move |scratch| release_test_temp_with(root, scratch, Some(barge))
    }

    fn lease_of(root: &StorageDirectory, instance: &str) -> Lease {
        let label = relative_path(instance).file_name().unwrap().to_owned();
        serde_json::from_slice(&fs::read(root.path().join(LEASES).join(label)).unwrap()).unwrap()
    }

    fn logged(instance: &str, needle: &str) -> bool {
        crate::diagnostics::TEST_LINES
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains(instance) && line.contains(needle))
    }

    fn ram_roots(barge: &barge::Barge) -> usize {
        barge
            .find_area(RAM_AREA)
            .unwrap()
            .list_without_bytes()
            .unwrap()
            .roots
            .len()
    }

    /// A recorded RAM root, as a run reserved before the budget rule has. The
    /// area exists on the volume and the root is a directory on the assigned
    /// test temp.
    fn recorded_ram_root(
        root: &StorageDirectory,
        barge: &barge::Barge,
        instance: &str,
    ) -> (PathBuf, PathBuf) {
        let (warm, warm_root) = barge
            .scratch_preferred(&[RAM], "nucleus", "warm", ORPHAN_TTL)
            .unwrap();
        assert_eq!(warm.area().key().label(), RAM_AREA);
        assert!(
            BargeScratch {
                area_key: RAM_AREA.into(),
                volume_name: RAM.into(),
                root: BargeRoot {
                    id: warm_root.id,
                    path: warm_root.path,
                },
                restored: None,
            }
            .release(barge, || false)
        );
        // A canonical directory on the assigned test temp, as a Barge root is.
        let target = root.path().join("recorded").join(relative_path(instance));
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::create_dir(&target).unwrap();
        let role = provision(
            root,
            instance,
            &root.path().join(relative_path(instance)),
            |_, _, _| {
                Ok(Allocation {
                    scratch: BargeScratch {
                        area_key: RAM_AREA.into(),
                        volume_name: RAM.into(),
                        root: BargeRoot {
                            id: "5316a81b47c37f21".into(),
                            path: target.clone(),
                        },
                        restored: None,
                    },
                    local_only: false,
                    fallback_reason: None,
                    discarded: Vec::new(),
                })
            },
            |_| Ok(()),
            |_| true,
        )
        .unwrap();
        assert_eq!(role, target);
        (role, root.path().join(relative_path(instance)))
    }

    #[test]
    fn an_over_budget_ram_root_is_released_and_the_scratch_drive_serves_the_run() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, ram) = real_barge(root.path());
        let instance = "task-role-path-budget";
        let path = provision(
            root,
            instance,
            &root.path().join(relative_path(instance)),
            |disk, label, journal| {
                preferred_test_temp(
                    &barge,
                    disk,
                    label,
                    TestTempPlacement::Ram,
                    RAM_PATH_BUDGET,
                    journal,
                )
            },
            |scratch| scratch.pin(&barge),
            |scratch| scratch.release(&barge, || false),
        )
        .unwrap();
        let run = root.path().join(relative_path(instance));
        // The role gets the canonical scratch-drive root, never the RAM root
        // and never the run-scratch link.
        assert_ne!(path, run.join(TEMP_LEAF), "{}", path.display());
        assert!(!path.starts_with(&ram), "{}", path.display());
        assert!(!path.is_symlink());
        assert_eq!(path.canonicalize().unwrap(), path);
        assert_eq!(fs::read_link(run.join(TEMP_LEAF)).unwrap(), path);
        assert!(matches!(
            TestTemp::read(&run).unwrap(),
            Some(TestTemp::Barge(_))
        ));
        let lease = lease_of(root, instance);
        assert_eq!(lease.allocation.scratch.volume_name, "Scratch");
        assert!(!lease.allocation.local_only);
        assert!(
            lease.allocation.discarded.is_empty(),
            "a confirmed release clears the journal"
        );
        assert_eq!(ram_roots(&barge), 0, "the RAM root was given back");
        assert!(logged(instance, "over the 70-byte socket budget"));
    }

    #[test]
    fn a_ram_placement_inside_the_socket_budget_hands_the_role_its_pinned_root() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, ram) = real_barge(root.path());
        let instance = "task-role-path-ram";
        // The fixture lives deeper than the operator's short RAM mount, so this
        // test measures against a budget that admits that path. The allocation,
        // pin, receipt and role path are the production ones; the policy's 70
        // bytes are covered by `the_ram_budget_leaves_room_for_a_socket_name`
        // and the over-budget tests.
        let path = provision(
            root,
            instance,
            &root.path().join(relative_path(instance)),
            |disk, label, journal| {
                preferred_test_temp(&barge, disk, label, TestTempPlacement::Ram, 4096, journal)
            },
            |scratch| scratch.pin(&barge),
            |scratch| scratch.release(&barge, || false),
        )
        .unwrap();
        let run = root.path().join(relative_path(instance));
        // The role gets the canonical RAM root itself, not the run-scratch leaf.
        assert!(path.starts_with(&ram), "{}", path.display());
        assert_ne!(path, run.join(TEMP_LEAF));
        assert!(!path.is_symlink());
        assert_eq!(path.canonicalize().unwrap(), path);
        assert_eq!(fs::read_link(run.join(TEMP_LEAF)).unwrap(), path);
        assert!(matches!(
            TestTemp::read(&run).unwrap(),
            Some(TestTemp::Barge(_))
        ));
        let lease = lease_of(root, instance);
        assert_eq!(lease.allocation.scratch.volume_name, "RAM");
        assert!(!lease.allocation.local_only);
        assert!(lease.allocation.discarded.is_empty());
        // The assigned root is pinned, so Barge cannot sweep it under the run.
        let listed = barge
            .find_area(RAM_AREA)
            .unwrap()
            .list_without_bytes()
            .unwrap();
        assert_eq!(listed.roots.len(), 1);
        assert!(listed.roots[0].pinned);
        assert_eq!(listed.roots[0].path, path);
        assert!(lease.allocation.scratch.release(&barge, || false));
    }

    #[test]
    fn an_unconfirmed_ram_release_stays_journalled_until_barge_confirms_it() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-journal";
        // Barge cannot list or evict the over-budget root right now.
        let path = provision(
            root,
            instance,
            &root.path().join(relative_path(instance)),
            |disk, label, journal| {
                preferred_test_temp(
                    &barge,
                    disk,
                    label,
                    TestTempPlacement::Ram,
                    RAM_PATH_BUDGET,
                    journal,
                )
            },
            |scratch| scratch.pin(&barge),
            |_| false,
        )
        .unwrap();
        let run = root.path().join(relative_path(instance));
        assert_ne!(path, run.join(TEMP_LEAF));
        let lease = lease_of(root, instance);
        assert_eq!(lease.allocation.discarded.len(), 1);
        assert_eq!(lease.allocation.discarded[0].volume_name, "RAM");
        assert_eq!(ram_roots(&barge), 1, "the RAM root is still allocated");

        // Cleanup retries the journalled root and keeps the lease while the
        // release stays unconfirmed.
        let custody = nucleus_work::Custody::default();
        fs::remove_dir_all(&run).unwrap();
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| true,
            |scratch| scratch.volume_name != "RAM",
        )
        .unwrap();
        let label = relative_path(instance).file_name().unwrap().to_owned();
        assert!(root.path().join(LEASES).join(&label).exists());
        assert_eq!(ram_roots(&barge), 1);
        let kept = lease_of(root, instance);
        assert_eq!(kept.allocation.discarded.len(), 1);

        // Once Barge confirms it, the lease goes.
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| true,
            |scratch| {
                if scratch.volume_name == "RAM" {
                    scratch.release(&barge, || false)
                } else {
                    true
                }
            },
        )
        .unwrap();
        assert_eq!(ram_roots(&barge), 0);
        assert!(!root.path().join(LEASES).join(label).exists());
    }

    #[test]
    fn an_over_budget_ram_root_is_journalled_when_no_scratch_drive_is_registered() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, ram) = barge_with(root.path(), DiskVolume::Absent);
        let instance = "task-role-path-no-disk";
        let path = provision(
            root,
            instance,
            &root.path().join(relative_path(instance)),
            |disk, label, journal| {
                preferred_test_temp(
                    &barge,
                    disk,
                    label,
                    TestTempPlacement::Ram,
                    RAM_PATH_BUDGET,
                    journal,
                )
            },
            |scratch| scratch.pin(&barge),
            |scratch| scratch.release(&barge, || false),
        )
        .unwrap();
        let run = root.path().join(relative_path(instance));
        // The run still gets a working local directory, and the RAM root the
        // placement had to give up is journalled rather than leaked.
        assert_eq!(path, run.join(TEMP_LEAF));
        assert!(path.is_dir() && !path.is_symlink());
        assert!(!path.starts_with(&ram));
        let lease = lease_of(root, instance);
        assert!(lease.allocation.local_only);
        assert_eq!(lease.allocation.scratch.volume_name, "RAM");
        assert_eq!(ram_roots(&barge), 1);
        assert!(logged(instance, "over the 70-byte socket budget"));

        // Cleanup releases the journalled root and clears the lease.
        fs::remove_dir_all(&run).unwrap();
        let custody = nucleus_work::Custody::default();
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| true,
            |scratch| scratch.release(&barge, || false),
        )
        .unwrap();
        assert_eq!(ram_roots(&barge), 0);
        let label = relative_path(instance).file_name().unwrap().to_owned();
        assert!(!root.path().join(LEASES).join(label).exists());
    }

    #[test]
    fn an_over_budget_ram_root_is_journalled_when_the_scratch_drive_refuses() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = barge_with(root.path(), DiskVolume::Mismatched);
        let instance = "task-role-path-disk-refused";
        let path = provision(
            root,
            instance,
            &root.path().join(relative_path(instance)),
            |disk, label, journal| {
                preferred_test_temp(
                    &barge,
                    disk,
                    label,
                    TestTempPlacement::Ram,
                    RAM_PATH_BUDGET,
                    journal,
                )
            },
            |scratch| scratch.pin(&barge),
            |scratch| scratch.release(&barge, || false),
        )
        .unwrap();
        assert_eq!(
            path,
            root.path().join(relative_path(instance)).join(TEMP_LEAF)
        );
        let lease = lease_of(root, instance);
        assert!(lease.allocation.local_only);
        assert_eq!(lease.allocation.scratch.volume_name, "RAM");
        assert_eq!(ram_roots(&barge), 1);

        // A retry reads the journalled record instead of allocating again, and
        // keeps the RAM root for cleanup.
        let retried = provision(
            root,
            instance,
            &root.path().join(relative_path(instance)),
            |_, _, _| panic!("the journalled placement is reused"),
            |scratch| scratch.pin(&barge),
            |_| panic!("nothing to release on the retry"),
        )
        .unwrap();
        assert_eq!(retried, path);
        assert_eq!(ram_roots(&barge), 1);
        assert_eq!(
            lease_of(root, instance).allocation.scratch.volume_name,
            "RAM"
        );
    }

    #[test]
    fn an_interrupted_restore_repeats_the_recorded_identity() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-identity-first";
        let (role, run) = recorded_ram_root(root, &barge, instance);
        // A pass recorded the identity, then stopped before creating anything.
        let token = "a".repeat(32);
        let Some(TestTemp::Barge(mut scratch)) = TestTemp::read(&run).unwrap() else {
            panic!("a recorded Barge root")
        };
        scratch.restored = Some(RestoredRoot {
            token: token.clone(),
        });
        record(&run.join(RECEIPT), &TestTemp::Barge(scratch)).unwrap();
        fs::remove_dir_all(&role).unwrap();

        let custody = nucleus_work::Custody::default();
        recover_test_temp(
            root,
            instance,
            &run,
            &custody,
            area_of,
            release_of(root, &barge),
        )
        .unwrap();
        assert!(role.is_dir() && !role.is_symlink());
        assert_eq!(read_marker(&role).unwrap().token, token);
        assert_eq!(
            lease_of(root, instance)
                .allocation
                .scratch
                .restored
                .unwrap()
                .token,
            token
        );
    }

    #[test]
    fn a_replacement_after_recorded_intent_is_never_claimed() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-intent";
        let (role, run) = recorded_ram_root(root, &barge, instance);
        // A pass recorded the identity, then stopped before creating anything,
        // and another party made a directory at the path.
        let token = "c".repeat(32);
        let Some(TestTemp::Barge(mut scratch)) = TestTemp::read(&run).unwrap() else {
            panic!("a recorded Barge root")
        };
        scratch.restored = Some(RestoredRoot {
            token: token.clone(),
        });
        record(&run.join(RECEIPT), &TestTemp::Barge(scratch.clone())).unwrap();
        let mut lease = lease_of(root, instance);
        lease.allocation.scratch = scratch;
        let label = relative_path(instance).file_name().unwrap().to_owned();
        record(&root.path().join(LEASES).join(label), &lease).unwrap();
        fs::remove_dir_all(&role).unwrap();
        fs::create_dir(&role).unwrap();
        fs::write(role.join("someone-elses"), "kept").unwrap();

        let custody = nucleus_work::Custody::default();
        recover_test_temp(
            root,
            instance,
            &run,
            &custody,
            area_of,
            release_of(root, &barge),
        )
        .unwrap();
        assert!(
            read_marker(&role).is_none(),
            "recorded intent does not identify the directory at the path"
        );
        fs::remove_dir_all(&run).unwrap();
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| true,
            |scratch| scratch.release(&barge, || false),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(role.join("someone-elses")).unwrap(),
            "kept"
        );
        // Barge holds no trash for the path, so the lease can go; the foreign
        // directory and its data are what must survive.
        assert!(role.join("someone-elses").is_file());
    }

    #[test]
    fn a_foreign_directory_is_never_claimed() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-foreign";
        let (role, run) = recorded_ram_root(root, &barge, instance);
        // An empty directory nobody recorded is not evidence that Nucleus
        // created it.
        fs::remove_dir_all(&role).unwrap();
        fs::create_dir(&role).unwrap();
        let custody = nucleus_work::Custody::default();
        recover_test_temp(
            root,
            instance,
            &run,
            &custody,
            area_of,
            release_of(root, &barge),
        )
        .unwrap();
        assert!(read_marker(&role).is_none());
        assert!(matches!(
            TestTemp::read(&run).unwrap(),
            Some(TestTemp::Barge(scratch)) if scratch.restored.is_none()
        ));

        // It may receive data; cleanup keeps it and the lease.
        fs::write(role.join("someone-elses"), "kept").unwrap();
        fs::remove_dir_all(&run).unwrap();
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| true,
            |scratch| scratch.release(&barge, || false),
        )
        .unwrap();
        // The data stays; Barge holds no trash for the path, so the lease can go.
        assert_eq!(
            fs::read_to_string(role.join("someone-elses")).unwrap(),
            "kept"
        );
    }

    #[test]
    fn a_marked_directory_is_adopted_from_an_earlier_interruption() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-marked";
        let (role, run) = recorded_ram_root(root, &barge, instance);
        // A pass wrote the marker first and stopped before recording it.
        fs::remove_dir_all(&role).unwrap();
        let restored = RestoredRoot {
            token: "d".repeat(32),
        };
        assert!(create_restored(role.parent().unwrap(), &role, &restored).unwrap());

        let custody = nucleus_work::Custody::default();
        recover_test_temp(
            root,
            instance,
            &run,
            &custody,
            area_of,
            release_of(root, &barge),
        )
        .unwrap();
        assert_eq!(read_marker(&role).unwrap().token, restored.token);
        let Some(TestTemp::Barge(scratch)) = TestTemp::read(&run).unwrap() else {
            panic!("a recorded Barge root")
        };
        assert_eq!(scratch.restored.unwrap().token, restored.token);
        assert_eq!(
            lease_of(root, instance)
                .allocation
                .scratch
                .restored
                .unwrap()
                .token,
            restored.token
        );
    }

    #[test]
    fn an_interrupted_restore_repairs_the_lease_identity() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-lease-stale";
        let (role, run) = recorded_ram_root(root, &barge, instance);
        fs::remove_dir_all(&role).unwrap();
        let restored = RestoredRoot {
            token: "b".repeat(32),
        };
        assert!(create_restored(role.parent().unwrap(), &role, &restored).unwrap());
        let Some(TestTemp::Barge(mut scratch)) = TestTemp::read(&run).unwrap() else {
            panic!("a recorded Barge root")
        };
        scratch.restored = Some(restored.clone());
        record(&run.join(RECEIPT), &TestTemp::Barge(scratch)).unwrap();
        assert!(
            lease_of(root, instance)
                .allocation
                .scratch
                .restored
                .is_none(),
            "the lease write was interrupted"
        );

        let custody = nucleus_work::Custody::default();
        recover_test_temp(
            root,
            instance,
            &run,
            &custody,
            area_of,
            release_of(root, &barge),
        )
        .unwrap();
        assert_eq!(
            lease_of(root, instance)
                .allocation
                .scratch
                .restored
                .unwrap()
                .token,
            restored.token
        );
    }

    #[test]
    fn a_full_ram_volume_falls_back_to_the_scratch_drive_root() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, os, barge, ram) = real_barge(root.path());
        os.fake.set_free(&ram, 1);
        let instance = "task-role-path-full-ram";
        let path = provision(
            root,
            instance,
            &root.path().join(relative_path(instance)),
            |disk, label, journal| {
                preferred_test_temp(
                    &barge,
                    disk,
                    label,
                    TestTempPlacement::Ram,
                    RAM_PATH_BUDGET,
                    journal,
                )
            },
            |scratch| scratch.pin(&barge),
            |scratch| scratch.release(&barge, || false),
        )
        .unwrap();
        let run = root.path().join(relative_path(instance));
        assert_ne!(path, run.join(TEMP_LEAF));
        assert!(!path.starts_with(&ram));
        assert_eq!(path.canonicalize().unwrap(), path);
        assert!(logged(instance, "reserve"));
        assert_eq!(
            lease_of(root, instance).allocation.scratch.volume_name,
            "Scratch"
        );
    }

    #[test]
    fn a_scratch_drive_project_never_allocates_on_ram() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, os, barge, ram) = real_barge(root.path());
        // RAM has no room at all, so any attempt to allocate there would fail
        // and log its reserve refusal.
        os.fake.set_free(&ram, 1);
        let instance = "task-real-barge-scratch";
        let path = provision(
            root,
            instance,
            &root.path().join(relative_path(instance)),
            |disk, label, journal| {
                preferred_test_temp(
                    &barge,
                    disk,
                    label,
                    TestTempPlacement::Scratch,
                    RAM_PATH_BUDGET,
                    journal,
                )
            },
            |scratch| scratch.pin(&barge),
            |scratch| scratch.release(&barge, || false),
        )
        .unwrap();
        let run = root.path().join(relative_path(instance));
        assert!(!path.is_symlink());
        assert_eq!(path.canonicalize().unwrap(), path);
        assert!(!path.starts_with(&ram));
        assert_ne!(path, run.join(TEMP_LEAF), "the role path is the Barge root");
        assert_eq!(fs::read_link(run.join(TEMP_LEAF)).unwrap(), path);
        assert!(logged(instance, SCRATCH_DRIVE));
        assert!(!logged(instance, "reserve"), "RAM was never attempted");
        let lease = lease_of(root, instance);
        assert_eq!(lease.allocation.scratch.volume_name, "Scratch");
        assert!(matches!(
            TestTemp::read(&run).unwrap(),
            Some(TestTemp::Barge(_))
        ));
        assert!(lease.allocation.scratch.release(&barge, || false));
    }

    #[test]
    fn a_resumed_run_keeps_its_recorded_test_temp_placement() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, ram) = real_barge(root.path());
        let instance = "task-real-barge-resumed";
        let recorded = provision(
            root,
            instance,
            &root.path().join(relative_path(instance)),
            |disk, label, journal| {
                preferred_test_temp(
                    &barge,
                    disk,
                    label,
                    TestTempPlacement::Ram,
                    RAM_PATH_BUDGET,
                    journal,
                )
            },
            |scratch| scratch.pin(&barge),
            |scratch| scratch.release(&barge, || false),
        )
        .unwrap();
        assert!(!recorded.starts_with(&ram));
        let resumed = provision(
            root,
            instance,
            &root.path().join(relative_path(instance)),
            |_, _, _| panic!("a recorded test temp is never allocated again"),
            |scratch| scratch.pin(&barge),
            |_| panic!("a recorded test temp is never released again"),
        )
        .unwrap();
        assert_eq!(resumed, recorded);
        assert!(matches!(
            TestTemp::read(&root.path().join(relative_path(instance))).unwrap(),
            Some(TestTemp::Barge(scratch)) if scratch.volume_name == "Scratch"
        ));
    }

    #[test]
    fn a_lost_root_is_restored_with_its_marker_and_released_only_by_it() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-restored";
        let (role, run) = recorded_ram_root(root, &barge, instance);
        let link = run.join(TEMP_LEAF);
        assert_eq!(fs::read_link(&link).unwrap(), role);
        let custody = nucleus_work::Custody::default();

        fs::remove_dir_all(&role).unwrap();
        assert!(!link.try_exists().unwrap());
        recover_test_temp(
            root,
            instance,
            &run,
            &custody,
            area_of,
            release_of(root, &barge),
        )
        .unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), role);
        assert!(role.is_dir() && !role.is_symlink());
        assert!(role.join(RESTORED_MARKER).is_file());
        let Some(TestTemp::Barge(restored)) = TestTemp::read(&run).unwrap() else {
            panic!("the restoration keeps the recorded binding");
        };
        let token = restored.restored.as_ref().unwrap().token.clone();
        assert_eq!(
            lease_of(root, instance)
                .allocation
                .scratch
                .restored
                .unwrap()
                .token,
            token
        );
        assert!(logged(instance, "restored in place"));

        // Release removes only the directory carrying the recorded marker.
        fs::remove_dir_all(&run).unwrap();
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| true,
            |scratch| scratch.release(&barge, || false),
        )
        .unwrap();
        assert!(!role.exists());
        let label = relative_path(instance).file_name().unwrap().to_owned();
        assert!(!root.path().join(LEASES).join(label).exists());
    }

    #[test]
    fn a_lost_root_and_its_area_are_recreated_under_barges_custody() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-area-lost";
        // A real RAM root, recorded the way an earlier reservation recorded it.
        let (_scratch, recorded_root) = barge
            .scratch_preferred(&[RAM], "nucleus", "recorded", ORPHAN_TTL)
            .unwrap();
        let path = recorded_root.path.clone();
        let area = path.parent().unwrap().to_path_buf();
        let run = root.path().join(relative_path(instance));
        provision(
            root,
            instance,
            &run,
            |_, _, _| {
                Ok(Allocation {
                    scratch: BargeScratch {
                        area_key: RAM_AREA.into(),
                        volume_name: RAM.into(),
                        root: BargeRoot {
                            id: recorded_root.id.clone(),
                            path: path.clone(),
                        },
                        restored: None,
                    },
                    local_only: false,
                    fallback_reason: None,
                    discarded: Vec::new(),
                })
            },
            |_| Ok(()),
            |_| true,
        )
        .unwrap();

        // The RAM volume came back empty: the root and its Barge scratch area
        // are both gone, so staging has no parent to build in.
        fs::remove_dir_all(&area).unwrap();
        assert!(!area.exists());
        let custody = nucleus_work::Custody::default();
        recover_test_temp(
            root,
            instance,
            &run,
            &custody,
            |scratch| ready_area(&barge, scratch),
            release_of(root, &barge),
        )
        .unwrap();
        assert!(area.is_dir(), "Barge re-established the scratch area");
        assert!(path.is_dir() && !path.is_symlink());
        assert!(read_marker(&path).is_some());
        assert_eq!(fs::read_link(run.join(TEMP_LEAF)).unwrap(), path);
        assert!(logged(instance, "restored in place"));
        // The allocation that rebuilt the area was handed straight back.
        assert_eq!(ram_roots(&barge), 0);
    }

    #[test]
    fn a_rebuilt_area_root_stays_journalled_until_its_release_is_confirmed() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-area-release";
        let (_scratch, recorded_root) = barge
            .scratch_preferred(&[RAM], "nucleus", "recorded", ORPHAN_TTL)
            .unwrap();
        let path = recorded_root.path.clone();
        let area = path.parent().unwrap().to_path_buf();
        let run = root.path().join(relative_path(instance));
        provision(
            root,
            instance,
            &run,
            |_, _, _| {
                Ok(Allocation {
                    scratch: BargeScratch {
                        area_key: RAM_AREA.into(),
                        volume_name: RAM.into(),
                        root: BargeRoot {
                            id: recorded_root.id.clone(),
                            path: path.clone(),
                        },
                        restored: None,
                    },
                    local_only: false,
                    fallback_reason: None,
                    discarded: Vec::new(),
                })
            },
            |_| Ok(()),
            |_| true,
        )
        .unwrap();
        fs::remove_dir_all(&area).unwrap();

        // The rebuild's allocation cannot be given back right now, so it must
        // stay journalled rather than vanish from every later pass.
        let custody = nucleus_work::Custody::default();
        recover_test_temp(
            root,
            instance,
            &run,
            &custody,
            |scratch| ready_area(&barge, scratch),
            |_| false,
        )
        .unwrap();
        assert!(path.is_dir(), "the role's path is restored regardless");
        let lease = lease_of(root, instance);
        assert_eq!(lease.allocation.discarded.len(), 1);
        assert_eq!(lease.allocation.discarded[0].volume_name, "RAM");
        assert_eq!(ram_roots(&barge), 1, "the rebuild root is still allocated");

        // Housekeeping retries both roots and clears the lease.
        fs::remove_dir_all(&run).unwrap();
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| true,
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
        )
        .unwrap();
        assert_eq!(ram_roots(&barge), 0);
        let label = relative_path(instance).file_name().unwrap().to_owned();
        assert!(!root.path().join(LEASES).join(label).exists());
    }

    #[test]
    fn an_unavailable_volume_keeps_the_recorded_binding_until_it_returns() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-waits";
        let (role, run) = recorded_ram_root(root, &barge, instance);
        let link = run.join(TEMP_LEAF);
        fs::remove_dir_all(&role).unwrap();
        let custody = nucleus_work::Custody::default();

        // An absent volume, an unopenable Barge or an unreadable state all read
        // as unavailable: keep the receipt, retry, never downgrade the run.
        for _ in 0..2 {
            recover_test_temp(root, instance, &run, &custody, |_| None, |_| false).unwrap();
            assert!(matches!(
                TestTemp::read(&run).unwrap(),
                Some(TestTemp::Barge(_))
            ));
            assert!(!role.exists());
            assert_eq!(fs::read_link(&link).unwrap(), role);
            assert!(!run.join(TEMP_LEAF).is_dir());
        }
        assert!(!logged(instance, "test temp fallback"));

        // The volume is back: the same path is recreated.
        recover_test_temp(
            root,
            instance,
            &run,
            &custody,
            area_of,
            release_of(root, &barge),
        )
        .unwrap();
        assert!(role.is_dir() && !role.is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), role);
        assert!(logged(instance, "restored in place"));
    }

    #[test]
    fn cleanup_retains_the_lease_when_a_replacement_stands_at_the_restored_path() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-replaced";
        let (role, run) = recorded_ram_root(root, &barge, instance);
        let custody = nucleus_work::Custody::default();
        fs::remove_dir_all(&role).unwrap();
        recover_test_temp(
            root,
            instance,
            &run,
            &custody,
            area_of,
            release_of(root, &barge),
        )
        .unwrap();

        // Something else now lives at the recorded path: its contents are not
        // Nucleus's to delete.
        fs::remove_dir_all(&role).unwrap();
        fs::create_dir(&role).unwrap();
        fs::write(role.join("someone-elses"), "kept").unwrap();
        fs::remove_dir_all(&run).unwrap();
        let released = Cell::new(0);
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| true,
            |scratch| {
                released.set(released.get() + 1);
                scratch.release(&barge, || false)
            },
        )
        .unwrap();
        assert_eq!(released.get(), 1);
        assert!(
            role.join("someone-elses").is_file(),
            "unverified data stays"
        );
        let label = relative_path(instance).file_name().unwrap().to_owned();
        assert!(
            root.path().join(LEASES).join(label).exists(),
            "the lease stays while the directory is unverified"
        );
    }

    #[test]
    fn released_test_temp_retries_cleanup_until_barge_confirms() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let instance = "task-fixture-run-1";
        let holder = tempfile::tempdir().unwrap();
        let target = holder.path().join("ram-fixture");
        fs::create_dir(&target).unwrap();
        provision(
            root,
            instance,
            &root.path().join(relative_path(instance)),
            |_, _, _| {
                Ok(Allocation {
                    scratch: BargeScratch {
                        area_key: RAM_AREA.into(),
                        volume_name: RAM.into(),
                        root: BargeRoot {
                            id: "5316a81b47c37f21".into(),
                            path: target.clone(),
                        },
                        restored: None,
                    },
                    local_only: false,
                    fallback_reason: None,
                    discarded: Vec::new(),
                })
            },
            |_| Ok(()),
            |_| true,
        )
        .unwrap();
        let run = root.path().join(relative_path(instance));
        let custody = nucleus_work::Custody::default();
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| true,
            |_| panic!("run scratch is retained"),
        )
        .unwrap();

        let lease = root.path().join(LEASES).join(run.file_name().unwrap());
        fs::remove_dir_all(&run).unwrap();
        collect_released_test_temp(
            root,
            &custody,
            |_| false,
            |_| true,
            |_| panic!("the run still owns the directory"),
        )
        .unwrap();
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| false,
            |_| panic!("the directory has a writer"),
        )
        .unwrap();
        collect_released_test_temp(root, &custody, |_| true, |_| true, |_| false).unwrap();
        assert!(lease.is_file(), "failed eviction must remain pending");
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| true,
            |scratch| {
                assert_eq!(scratch.root.path, target);
                fs::remove_dir(&target).unwrap();
                true
            },
        )
        .unwrap();
        assert!(!lease.exists());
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

    #[tokio::test]
    async fn released_restored_test_temp_with_readonly_nested_dirs_and_external_symlink_removes_in_one_pass()
     {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let fixture = open_test_barge(root.path(), 10_000_000);
        let head: nucleus_core::Head = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
        let (done_task, done_instance) = done_reservation("t-restored-readonly", &head);
        record_tasks(&service, &[&done_task]).await;

        let external = tempfile::tempdir().unwrap();
        let outside_dir = external.path().join("outside-dir");
        fs::create_dir(&outside_dir).unwrap();
        fs::set_permissions(&outside_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let _outside_guard = RestoreModeGuard {
            path: outside_dir.clone(),
            mode: 0o700,
        };

        let area_dir = fixture.ram.join("gone-area");
        fs::create_dir_all(&area_dir).unwrap();
        let restored_path = area_dir.join("restored-root");
        fs::create_dir_all(&restored_path).unwrap();
        fs::set_permissions(&restored_path, fs::Permissions::from_mode(0o700)).unwrap();
        let token = "restored-readonly-token".to_owned();
        write_marker(
            &restored_path,
            &RestoredRoot {
                token: token.clone(),
            },
        )
        .unwrap();
        let nested_pkg = restored_path.join("node_modules/pkg");
        fs::create_dir_all(&nested_pkg).unwrap();
        fs::write(nested_pkg.join("index.js"), b"module.exports = {};").unwrap();
        symlink(&outside_dir, restored_path.join("ext-dir")).unwrap();
        fs::set_permissions(&nested_pkg, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(
            restored_path.join("node_modules"),
            fs::Permissions::from_mode(0o555),
        )
        .unwrap();

        let key = relative_path(&done_instance)
            .file_name()
            .unwrap()
            .to_owned();
        let lease = Lease {
            instance: done_instance,
            allocation: Allocation {
                scratch: BargeScratch {
                    area_key: "scratch-00000000000000000000000000000000/nucleus".into(),
                    volume_name: RAM.into(),
                    root: BargeRoot {
                        id: "33445566778899aa".into(),
                        path: restored_path.clone(),
                    },
                    restored: Some(RestoredRoot { token }),
                },
                local_only: false,
                fallback_reason: None,
                discarded: Vec::new(),
            },
        };
        root.ensure_child(Path::new(LEASES)).unwrap();
        record(&root.path().join(LEASES).join(&key), &lease).unwrap();

        let runtime = tokio::runtime::Handle::current();
        service
            .sweep_released_test_temp_with(Some(fixture.barge.clone()), move |scratch_root| {
                runtime.block_on(nucleus_hosts::TrashCensus::capture(scratch_root.path()))
            })
            .await;

        assert!(!restored_path.exists());
        assert!(!root.path().join(LEASES).join(&key).exists());
        assert_eq!(
            fs::symlink_metadata(&outside_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o500
        );
    }

    #[tokio::test]
    async fn released_test_temp_persistent_failure_stays_in_place_and_logs_once() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let fixture = open_test_barge(root.path(), 10_000_000);
        let head: nucleus_core::Head = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
        let (done_task, done_instance) = done_reservation("t-restored-persist", &head);
        record_tasks(&service, &[&done_task]).await;

        let area_dir = fixture.ram.join("locked-area");
        fs::create_dir_all(&area_dir).unwrap();
        let restored_path = area_dir.join("restored-stuck");
        fs::create_dir_all(&restored_path).unwrap();
        fs::set_permissions(&restored_path, fs::Permissions::from_mode(0o700)).unwrap();
        let token = "restored-stuck-token".to_owned();
        write_marker(
            &restored_path,
            &RestoredRoot {
                token: token.clone(),
            },
        )
        .unwrap();
        let nested = restored_path.join("readonly");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("item"), b"stuck").unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&area_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let area_guard = RestoreModeGuard {
            path: area_dir.clone(),
            mode: 0o700,
        };

        let key = relative_path(&done_instance)
            .file_name()
            .unwrap()
            .to_owned();
        let key_text = key.to_string_lossy().into_owned();
        let lease = Lease {
            instance: done_instance,
            allocation: Allocation {
                scratch: BargeScratch {
                    area_key: "scratch-00000000000000000000000000000000/nucleus".into(),
                    volume_name: RAM.into(),
                    root: BargeRoot {
                        id: "445566778899aabb".into(),
                        path: restored_path.clone(),
                    },
                    restored: Some(RestoredRoot { token }),
                },
                local_only: false,
                fallback_reason: None,
                discarded: Vec::new(),
            },
        };
        root.ensure_child(Path::new(LEASES)).unwrap();
        let lease_path = root.path().join(LEASES).join(&key);
        record(&lease_path, &lease).unwrap();

        for _ in 0..2 {
            let barge = fixture.barge.clone();
            let runtime = tokio::runtime::Handle::current();
            service
                .sweep_released_test_temp_with(Some(barge), move |scratch_root| {
                    runtime.block_on(nucleus_hosts::TrashCensus::capture(scratch_root.path()))
                })
                .await;
            assert!(restored_path.is_dir());
            assert!(restored_path.join(RESTORED_MARKER).is_file());
            assert!(lease_path.is_file());
        }

        let matching_logs = crate::diagnostics::TEST_LINES
            .lock()
            .unwrap()
            .iter()
            .filter(|line| {
                line.contains("run test scratch housekeeping:") && line.contains(&key_text)
            })
            .count();
        assert_eq!(matching_logs, 1, "failure must be logged exactly once");

        drop(area_guard);
        let runtime = tokio::runtime::Handle::current();
        service
            .sweep_released_test_temp_with(Some(fixture.barge.clone()), move |scratch_root| {
                runtime.block_on(nucleus_hosts::TrashCensus::capture(scratch_root.path()))
            })
            .await;
        assert!(!restored_path.exists());
        assert!(!lease_path.exists());
    }

    fn stale_lease(instance: &str, path: &Path) -> Lease {
        Lease {
            instance: instance.to_owned(),
            allocation: Allocation {
                scratch: BargeScratch {
                    area_key: "scratch-00000000000000000000000000000000/nucleus".into(),
                    volume_name: RAM.into(),
                    root: BargeRoot {
                        id: "445566778899aabb".into(),
                        path: path.to_owned(),
                    },
                    restored: None,
                },
                local_only: false,
                fallback_reason: None,
                discarded: Vec::new(),
            },
        }
    }

    #[tokio::test]
    async fn one_lease_that_cannot_be_removed_does_not_stop_the_sweep() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        root.ensure_child(Path::new(LEASES)).unwrap();
        let leases = root.path().join(LEASES);
        let mut keys = Vec::new();
        for instance in ["task-t-first-run-1", "task-t-second-run-1"] {
            let key = relative_path(instance).file_name().unwrap().to_owned();
            record(
                &leases.join(&key),
                &stale_lease(instance, &root.path().join("gone").join(&key)),
            )
            .unwrap();
            keys.push(key);
        }
        // Releasing succeeds but the lease file cannot be removed.
        fs::set_permissions(&leases, fs::Permissions::from_mode(0o500)).unwrap();
        let custody = nucleus_work::Custody::default();
        let mut failure_log = FailureLog::default();
        let mut released = 0;
        let failures = collect_released_test_temp_with_failures(
            root,
            &custody,
            &mut failure_log,
            |_| true,
            |_| true,
            |_| {
                released += 1;
                ReleaseAttempt::Released
            },
        );
        fs::set_permissions(&leases, fs::Permissions::from_mode(0o700)).unwrap();
        let failures = failures.unwrap();
        assert_eq!(released, 2, "the sweep reached both leases");
        assert_eq!(failures.len(), 2, "{failures:?}");
        for key in &keys {
            assert!(leases.join(key).is_file());
        }

        // The same failure is not reported again; the next sweep finishes both.
        let again = collect_released_test_temp_with_failures(
            root,
            &custody,
            &mut failure_log,
            |_| true,
            |_| true,
            |_| ReleaseAttempt::Released,
        )
        .unwrap();
        assert!(again.is_empty(), "{again:?}");
        for key in &keys {
            assert!(!leases.join(key).exists());
        }
    }
}
