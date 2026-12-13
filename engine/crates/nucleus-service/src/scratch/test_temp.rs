//! The test directory receipt lives beside the run's durable scratch claim.

use std::{
    collections::HashMap,
    ffi::OsString,
    fs,
    io::ErrorKind,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, PoisonError},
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
const RESTORED_MARKER: &str = ".nucleus-test-temp-root";
// A project's placement skips RAM on purpose, so the log line says so instead
// of reading like a failed RAM allocation.
const SCRATCH_DRIVE: &str = "project keeps test temp on the scratch drive";
// A role binds Unix sockets inside its test temp, and the kernel caps a socket
// path at 104 bytes on Darwin. Barge's RAM layout (mount, its ownership folder
// and the area) can put the canonical RAM root over that on its own, so a RAM
// root longer than this budget is given back and the scratch drive serves the
// run until Barge shortens the layout.
const RAM_PATH_BUDGET: usize = 70;
// Barge can sweep an allocation left unrecorded by a crash. A recorded lease
// is pinned before any role can use it.
const ORPHAN_TTL: Duration = Duration::from_hours(168);
const TEST_TEMP_PIN_REASON: &str = "Nucleus test temp";
const BARGE_DIR: &str = ".barge";
const PINS_DIR: &str = "pins";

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RestoredRoot {
    /// Random token also written inside the directory by earlier Nucleus versions.
    token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BargeScratch {
    area_key: String,
    root: BargeRoot,
    volume_name: String,
    /// Legacy restored-directory identity from earlier Nucleus versions, preserved
    /// so cleanup verifies the marker before removing that directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restored: Option<RestoredRoot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BargeRoot {
    id: String,
    path: PathBuf,
}

#[derive(Clone, Serialize, Deserialize)]
struct PendingRecovery {
    /// Paths `<run>/tmp` may still point to until recovery commits the new target.
    from_paths: Vec<PathBuf>,
    /// Newly allocated replacement root being committed.
    target: BargeScratch,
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
    /// Prior assigned paths bound by symlink to the current root so an already-
    /// running role continues using its launch path across recovery.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    assigned_paths: Vec<PathBuf>,
    /// Restartable journal of an in-progress recovery across lease, receipt,
    /// and symlinks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_recovery: Option<PendingRecovery>,
}

#[derive(Default)]
struct LeaseDirectoryState {
    generation: u64,
}

fn lease_directory_lock(leases_dir: &Path) -> Arc<Mutex<LeaseDirectoryState>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<LeaseDirectoryState>>>>> =
        OnceLock::new();
    let key = leases_dir
        .parent()
        .and_then(|parent| fs::canonicalize(parent).ok())
        .map_or_else(
            || fs::canonicalize(leases_dir).unwrap_or_else(|_| leases_dir.to_path_buf()),
            |parent| match leases_dir.file_name() {
                Some(name) => parent.join(name),
                None => leases_dir.to_path_buf(),
            },
        );
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(
        guard
            .entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(LeaseDirectoryState::default()))),
    )
}

fn with_lease_lock<T>(
    leases_dir: &Path,
    operation: impl FnOnce(&mut LeaseDirectoryState) -> Result<T, ServiceError>,
) -> Result<T, ServiceError> {
    let lock = lease_directory_lock(leases_dir);
    let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    operation(&mut guard)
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
            .and_then(|area| area.pin(&self.root.id, TEST_TEMP_PIN_REASON))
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
                    // Legacy restored directories belong to Nucleus to remove even
                    // after their original area disappears.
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
        if let Err(error) = area.unpin(&self.root.id)
            && error.kind() != barge::ErrorKind::NotFound
        {
            return ReleaseAttempt::Pending;
        }
        let Some(listed) = listing.get(&self.root.id) else {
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
                        assigned_paths: Vec::new(),
                        pending_recovery: None,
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
        assigned_paths: Vec::new(),
        pending_recovery: None,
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
                    with_lease_lock(&leases, |state| {
                        record(
                            &lease,
                            &Lease {
                                instance: instance.to_owned(),
                                allocation: allocation.clone(),
                            },
                        )?;
                        nucleus_core::durability::sync_all(&fs::File::open(root.path())?)?;
                        state.generation = state.generation.saturating_add(1);
                        Ok(())
                    })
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
            // Journal the allocation and pin under the lease lock so a
            // concurrent pin sweep never treats the live pin as unleased.
            let pin_result = with_lease_lock(&leases, |state| {
                record(&lease, &allocated)?;
                nucleus_core::durability::sync_all(&fs::File::open(root.path())?)?;
                state.generation = state.generation.saturating_add(1);
                if allocated.allocation.local_only {
                    Ok(None)
                } else {
                    Ok(Some(pin(&allocated.allocation.scratch)))
                }
            })?;
            if allocated.allocation.local_only {
                fallback_reason = Some(
                    allocated
                        .allocation
                        .fallback_reason
                        .clone()
                        .unwrap_or_else(|| "Barge selected local fallback".into()),
                );
            } else if let Some(result) = pin_result {
                match result {
                    Ok(()) => {
                        fallback_reason.clone_from(&allocated.allocation.fallback_reason);
                        temp = TestTemp::Barge(allocated.allocation.scratch.clone());
                    }
                    Err(error) => fallback_reason = Some(format!("Barge pin failed: {error}")),
                }
            }
            if !allocated.allocation.discarded.is_empty() {
                allocated
                    .allocation
                    .discarded
                    .retain(|scratch| !release(scratch));
                with_lease_lock(&leases, |state| {
                    record(&lease, &allocated)?;
                    nucleus_core::durability::sync_all(&fs::File::open(root.path())?)?;
                    state.generation = state.generation.saturating_add(1);
                    Ok(())
                })?;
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
        "test temp root restored for {instance}: {}",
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

fn push_unique_scratch(list: &mut Vec<BargeScratch>, candidate: &BargeScratch) {
    if !list
        .iter()
        .any(|other| other.root.id == candidate.root.id && other.root.path == candidate.root.path)
    {
        list.push(candidate.clone());
    }
}

fn push_unique_path(list: &mut Vec<PathBuf>, candidate: &Path) {
    if !list.iter().any(|other| other == candidate) {
        list.push(candidate.to_path_buf());
    }
}

fn verify_temp_symlink(link: &Path, allowed_targets: &[PathBuf]) -> Result<(), ServiceError> {
    match fs::read_link(link) {
        Ok(current) if allowed_targets.iter().any(|allowed| allowed == &current) => Ok(()),
        Ok(_) => Err(ServiceError::Ticket),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::InvalidInput) => {
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn update_temp_symlink(
    directory: &Path,
    link: &Path,
    allowed_targets: &[PathBuf],
    new_target: &Path,
) -> Result<(), ServiceError> {
    match fs::read_link(link) {
        Ok(current) if current == new_target => return Ok(()),
        Ok(current) if allowed_targets.iter().any(|allowed| allowed == &current) => {}
        Ok(_) => return Err(ServiceError::Ticket),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            symlink(new_target, link)?;
            nucleus_core::durability::sync_all(&fs::File::open(directory)?)?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    }
    let staging = directory.join(".nucleus-test-temp-link.tmp");
    match staging.symlink_metadata() {
        Ok(_) => fs::remove_file(&staging)?,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    symlink(new_target, &staging)?;
    fs::rename(&staging, link)?;
    nucleus_core::durability::sync_all(&fs::File::open(directory)?)?;
    Ok(())
}

fn can_create_alias_parent(alias: &Path, barge: Option<&barge::Barge>) -> bool {
    if alias.parent().is_some_and(Path::is_dir) {
        return true;
    }
    let Some(barge) = barge else {
        return false;
    };
    let Ok(volumes) = barge.volumes() else {
        return false;
    };
    volumes.iter().any(|volume| {
        let mount = &volume.spec().mount;
        mount != Path::new("/") && alias.starts_with(mount) && alias != mount && mount.is_dir()
    })
}

fn bind_alias_symlink(
    alias: &Path,
    new_target: &Path,
    owned_targets: &[PathBuf],
    barge: Option<&barge::Barge>,
) -> Result<(), ServiceError> {
    let parent = alias.parent().ok_or(ServiceError::Ticket)?;
    let file_name = alias.file_name().ok_or(ServiceError::Ticket)?;
    match fs::symlink_metadata(alias) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let current = fs::read_link(alias)?;
            if current == new_target {
                return Ok(());
            }
            if !owned_targets.iter().any(|owned| owned == &current) {
                return Err(std::io::Error::new(
                    ErrorKind::AlreadyExists,
                    format!(
                        "assigned test temp path {} points to unexpected target {}",
                        alias.display(),
                        current.display()
                    ),
                )
                .into());
            }
        }
        Ok(_) => {
            return Err(std::io::Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "assigned test temp path {} is occupied by a non-symlink entry",
                    alias.display()
                ),
            )
            .into());
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if !parent.is_dir() {
                if !can_create_alias_parent(alias, barge) {
                    return Err(std::io::Error::new(
                        ErrorKind::NotFound,
                        format!(
                            "parent directory {} for assigned test temp path is unavailable",
                            parent.display()
                        ),
                    )
                    .into());
                }
                fs::create_dir_all(parent)?;
            }
        }
        Err(error) => return Err(error.into()),
    }
    let staging = parent.join(format!(
        ".nucleus-alias-{}.tmp",
        file_name.to_string_lossy()
    ));
    match staging.symlink_metadata() {
        Ok(_) => fs::remove_file(&staging)?,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    symlink(new_target, &staging)?;
    fs::rename(&staging, alias)?;
    nucleus_core::durability::sync_all(&fs::File::open(parent)?)?;
    Ok(())
}

fn bind_alias_symlinks(
    aliases: &[PathBuf],
    new_target: &Path,
    owned_targets: &[PathBuf],
    barge: Option<&barge::Barge>,
) -> Result<(), ServiceError> {
    for alias in aliases {
        if alias == new_target {
            continue;
        }
        bind_alias_symlink(alias, new_target, owned_targets, barge)?;
    }
    Ok(())
}

pub(crate) fn recover_test_temp(
    root: &StorageDirectory,
    instance: &str,
    directory: &Path,
    custody: &nucleus_work::Custody,
    barge: Option<&barge::Barge>,
) -> Result<(), ServiceError> {
    let opened;
    let barge = match barge {
        Some(barge) => barge,
        None if cfg!(test) => return Ok(()),
        None => match barge::Barge::open() {
            Ok(barge) => {
                opened = barge;
                &opened
            }
            Err(_) => return Ok(()),
        },
    };
    recover_test_temp_with(
        root,
        instance,
        directory,
        custody,
        Some(barge),
        RAM_PATH_BUDGET,
        |scratch_root, label, placement, socket_budget, journal| {
            preferred_test_temp(
                barge,
                scratch_root,
                label,
                placement,
                socket_budget,
                journal,
            )
        },
        |scratch| scratch.pin(barge),
        |scratch| release_test_temp_with(root, scratch, Some(barge)),
    )
}

fn read_prior_lease(lease_path: &Path, instance: &str) -> Result<Option<Lease>, ServiceError> {
    match fs::read(lease_path) {
        Ok(bytes) => {
            let entry: Lease = serde_json::from_slice(&bytes).map_err(StoreError::from)?;
            if entry.instance != instance {
                return Err(ServiceError::Ticket);
            }
            Ok(Some(entry))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn recovery_discarded_roots(
    prior_lease: Option<&Lease>,
    old_scratch: &BargeScratch,
) -> Vec<BargeScratch> {
    let mut discarded = Vec::new();
    if let Some(entry) = prior_lease {
        for item in &entry.allocation.discarded {
            push_unique_scratch(&mut discarded, item);
        }
        if !entry.allocation.local_only {
            push_unique_scratch(&mut discarded, &entry.allocation.scratch);
        }
        if let Some(pending) = &entry.allocation.pending_recovery {
            push_unique_scratch(&mut discarded, &pending.target);
        }
    }
    push_unique_scratch(&mut discarded, old_scratch);
    discarded
}

fn recovery_assigned_paths(
    prior_lease: Option<&Lease>,
    old_scratch: &BargeScratch,
    active_target: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(entry) = prior_lease {
        for path in &entry.allocation.assigned_paths {
            push_unique_path(&mut paths, path);
        }
        if !entry.allocation.local_only {
            push_unique_path(&mut paths, &entry.allocation.scratch.root.path);
        }
        if let Some(pending) = &entry.allocation.pending_recovery {
            for path in &pending.from_paths {
                push_unique_path(&mut paths, path);
            }
            push_unique_path(&mut paths, &pending.target.root.path);
        }
    }
    push_unique_path(&mut paths, &old_scratch.root.path);
    if let Some(active) = active_target {
        paths.retain(|path| path != active);
    }
    paths
}

fn allowed_recovery_link_targets(
    prior_lease: Option<&Lease>,
    receipt_scratch: &BargeScratch,
    pending: Option<&PendingRecovery>,
) -> Vec<PathBuf> {
    let mut targets = vec![receipt_scratch.root.path.clone()];
    if let Some(entry) = prior_lease {
        push_unique_path(&mut targets, &entry.allocation.scratch.root.path);
        for path in &entry.allocation.assigned_paths {
            push_unique_path(&mut targets, path);
        }
        if let Some(prev) = &entry.allocation.pending_recovery {
            for path in &prev.from_paths {
                push_unique_path(&mut targets, path);
            }
            push_unique_path(&mut targets, &prev.target.root.path);
        }
    }
    if let Some(pending) = pending {
        for path in &pending.from_paths {
            push_unique_path(&mut targets, path);
        }
        push_unique_path(&mut targets, &pending.target.root.path);
    }
    targets
}

fn merge_discarded(
    base: &[BargeScratch],
    extra: &[BargeScratch],
    active: Option<&BargeScratch>,
) -> Vec<BargeScratch> {
    let mut merged = base.to_vec();
    for item in extra {
        push_unique_scratch(&mut merged, item);
    }
    if let Some(active) = active {
        merged.retain(|item| item.root.id != active.root.id || item.root.path != active.root.path);
    }
    merged
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveryBoundary {
    LeaseJournal,
    Pin,
    Receipt,
    Symlink,
    AliasBindings,
}

#[cfg(not(test))]
#[derive(Clone, Copy)]
enum RecoveryBoundary {}

struct RecoveryTarget<'a> {
    root: &'a StorageDirectory,
    leases_dir: &'a Path,
    instance: &'a str,
    directory: &'a Path,
    link: &'a Path,
    lease_path: &'a Path,
    barge: Option<&'a barge::Barge>,
    prior_lease: Option<&'a Lease>,
    old_scratch: &'a BargeScratch,
    base_discarded: &'a [BargeScratch],
    base_assigned: &'a [PathBuf],
}

fn commit_recovery_transition(
    target: &RecoveryTarget<'_>,
    mut lease: Lease,
    pending: &PendingRecovery,
    pin: impl FnOnce(&BargeScratch) -> Result<(), String>,
    release: impl Fn(&BargeScratch) -> bool,
    mut on_boundary: impl FnMut(RecoveryBoundary) -> Result<(), ServiceError>,
) -> Result<(), ServiceError> {
    let allowed_targets =
        allowed_recovery_link_targets(Some(&lease), target.old_scratch, Some(pending));
    let mut owned_alias_targets = allowed_targets.clone();
    for item in &lease.allocation.discarded {
        push_unique_path(&mut owned_alias_targets, &item.root.path);
    }

    with_lease_lock(target.leases_dir, |state| {
        record(target.lease_path, &lease)?;
        nucleus_core::durability::sync_all(&fs::File::open(target.root.path())?)?;
        state.generation = state.generation.saturating_add(1);
        Ok(())
    })?;
    #[cfg(test)]
    on_boundary(RecoveryBoundary::LeaseJournal)?;
    #[cfg(not(test))]
    let _ = &mut on_boundary;

    let pinned = with_lease_lock(target.leases_dir, |_state| Ok(pin(&pending.target)))?;
    if let Err(error) = pinned {
        log_fallback(target.instance, &format!("Barge pin failed: {error}"));
        return Ok(());
    }
    #[cfg(test)]
    on_boundary(RecoveryBoundary::Pin)?;

    record(
        &target.directory.join(RECEIPT),
        &TestTemp::Barge(pending.target.clone()),
    )?;
    #[cfg(test)]
    on_boundary(RecoveryBoundary::Receipt)?;

    update_temp_symlink(
        target.directory,
        target.link,
        &allowed_targets,
        &pending.target.root.path,
    )?;
    #[cfg(test)]
    on_boundary(RecoveryBoundary::Symlink)?;

    if !lease.allocation.discarded.is_empty() {
        let before = lease.allocation.discarded.len();
        lease
            .allocation
            .discarded
            .retain(|scratch| !release(scratch));
        // Persist confirmed discarded releases before binding aliases, so a
        // later retry or closeout never tries to re-clean an already-aliased
        // legacy restored path.
        if lease.allocation.discarded.len() != before {
            with_lease_lock(target.leases_dir, |state| {
                record(target.lease_path, &lease)?;
                nucleus_core::durability::sync_all(&fs::File::open(target.root.path())?)?;
                state.generation = state.generation.saturating_add(1);
                Ok(())
            })?;
        }
    }
    bind_alias_symlinks(
        &lease.allocation.assigned_paths,
        &pending.target.root.path,
        &owned_alias_targets,
        target.barge,
    )?;
    #[cfg(test)]
    on_boundary(RecoveryBoundary::AliasBindings)?;

    lease.allocation.pending_recovery = None;
    with_lease_lock(target.leases_dir, |state| {
        record(target.lease_path, &lease)?;
        nucleus_core::durability::sync_all(&fs::File::open(target.root.path())?)?;
        state.generation = state.generation.saturating_add(1);
        Ok(())
    })?;
    log_restored(target.instance, &pending.target.root.path);
    Ok(())
}

fn apply_recovery_allocation(
    target: &RecoveryTarget<'_>,
    allocation: Allocation,
    pin: impl FnOnce(&BargeScratch) -> Result<(), String>,
    release: impl Fn(&BargeScratch) -> bool,
    on_boundary: impl FnMut(RecoveryBoundary) -> Result<(), ServiceError>,
) -> Result<(), ServiceError> {
    if allocation.local_only {
        let mut discarded = merge_discarded(target.base_discarded, &allocation.discarded, None);
        push_unique_scratch(&mut discarded, &allocation.scratch);
        discarded.retain(|scratch| !release(scratch));
        if !discarded.is_empty() || target.prior_lease.is_some() {
            with_lease_lock(target.leases_dir, |state| {
                record(
                    target.lease_path,
                    &Lease {
                        instance: target.instance.to_owned(),
                        allocation: Allocation {
                            scratch: target.old_scratch.clone(),
                            local_only: false,
                            fallback_reason: allocation.fallback_reason,
                            discarded,
                            assigned_paths: target.base_assigned.to_vec(),
                            pending_recovery: None,
                        },
                    },
                )?;
                nucleus_core::durability::sync_all(&fs::File::open(target.root.path())?)?;
                state.generation = state.generation.saturating_add(1);
                Ok(())
            })?;
        }
        return Ok(());
    }
    let new_scratch = allocation.scratch;
    let discarded = merge_discarded(
        target.base_discarded,
        &allocation.discarded,
        Some(&new_scratch),
    );
    let mut assigned_paths = target.base_assigned.to_vec();
    assigned_paths.retain(|path| path != &new_scratch.root.path);
    let from_paths = allowed_recovery_link_targets(target.prior_lease, target.old_scratch, None);
    let pending = PendingRecovery {
        from_paths,
        target: new_scratch.clone(),
    };
    let lease = Lease {
        instance: target.instance.to_owned(),
        allocation: Allocation {
            scratch: new_scratch,
            local_only: false,
            fallback_reason: allocation.fallback_reason,
            discarded,
            assigned_paths,
            pending_recovery: Some(pending.clone()),
        },
    };
    commit_recovery_transition(target, lease, &pending, pin, release, on_boundary)
}

#[expect(
    clippy::too_many_arguments,
    reason = "hooks let tests exercise unavailable volumes, compatibility bindings and unconfirmed releases"
)]
fn recover_test_temp_with(
    root: &StorageDirectory,
    instance: &str,
    directory: &Path,
    custody: &nucleus_work::Custody,
    barge: Option<&barge::Barge>,
    socket_budget: usize,
    select: impl FnOnce(
        &Path,
        &str,
        TestTempPlacement,
        usize,
        &mut dyn FnMut(&Allocation) -> Result<(), ServiceError>,
    ) -> Result<Allocation, Placement>,
    pin: impl FnOnce(&BargeScratch) -> Result<(), String>,
    release: impl Fn(&BargeScratch) -> bool,
) -> Result<(), ServiceError> {
    recover_test_temp_inner(
        root,
        instance,
        directory,
        custody,
        barge,
        socket_budget,
        select,
        pin,
        release,
        |_| Ok(()),
    )
}

fn record_recovery_journal(
    target: &RecoveryTarget<'_>,
    allocation: &Allocation,
) -> Result<(), ServiceError> {
    let mut all_discarded = merge_discarded(
        target.base_discarded,
        &allocation.discarded,
        Some(&allocation.scratch),
    );
    push_unique_scratch(&mut all_discarded, &allocation.scratch);
    all_discarded.retain(|item| {
        item.root.id != target.old_scratch.root.id || item.root.path != target.old_scratch.root.path
    });
    with_lease_lock(target.leases_dir, |state| {
        record(
            target.lease_path,
            &Lease {
                instance: target.instance.to_owned(),
                allocation: Allocation {
                    scratch: target.old_scratch.clone(),
                    local_only: false,
                    fallback_reason: allocation.fallback_reason.clone(),
                    discarded: all_discarded,
                    assigned_paths: target.base_assigned.to_vec(),
                    pending_recovery: None,
                },
            },
        )?;
        nucleus_core::durability::sync_all(&fs::File::open(target.root.path())?)?;
        state.generation = state.generation.saturating_add(1);
        Ok(())
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "boundary hook lets tests interrupt recovery between each durable write"
)]
fn recover_test_temp_inner(
    root: &StorageDirectory,
    instance: &str,
    directory: &Path,
    custody: &nucleus_work::Custody,
    barge: Option<&barge::Barge>,
    socket_budget: usize,
    select: impl FnOnce(
        &Path,
        &str,
        TestTempPlacement,
        usize,
        &mut dyn FnMut(&Allocation) -> Result<(), ServiceError>,
    ) -> Result<Allocation, Placement>,
    pin: impl FnOnce(&BargeScratch) -> Result<(), String>,
    release: impl Fn(&BargeScratch) -> bool,
    on_boundary: impl FnMut(RecoveryBoundary) -> Result<(), ServiceError>,
) -> Result<(), ServiceError> {
    let Some(TestTemp::Barge(old_scratch)) = TestTemp::read(directory)? else {
        return Ok(());
    };
    let link = directory.join(TEMP_LEAF);
    let label = relative_path(instance)
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(ServiceError::Ticket)?
        .to_owned();
    let leases_dir = root.path().join(LEASES);
    let lease_path = leases_dir.join(&label);
    let prior_lease = read_prior_lease(&lease_path, instance)?;
    let pending = prior_lease
        .as_ref()
        .and_then(|lease| lease.allocation.pending_recovery.clone());
    let allowed_targets =
        allowed_recovery_link_targets(prior_lease.as_ref(), &old_scratch, pending.as_ref());
    verify_temp_symlink(&link, &allowed_targets)?;

    if let Some(lease) = prior_lease.clone()
        && let Some(pending) = pending
        && pending.target.root.path.try_exists()?
    {
        root.verify().map_err(nucleus_work::WorkError::from)?;
        let _step = custody.mutate().map_err(nucleus_work::WorkError::from)?;
        root.ensure_child(Path::new(LEASES))?;
        let target = RecoveryTarget {
            root,
            leases_dir: &leases_dir,
            instance,
            directory,
            link: &link,
            lease_path: &lease_path,
            barge,
            prior_lease: prior_lease.as_ref(),
            old_scratch: &old_scratch,
            base_discarded: &[],
            base_assigned: &[],
        };
        return commit_recovery_transition(&target, lease, &pending, pin, release, on_boundary);
    }

    if link.try_exists()? {
        return Ok(());
    }
    root.verify().map_err(nucleus_work::WorkError::from)?;
    let _step = custody.mutate().map_err(nucleus_work::WorkError::from)?;
    root.ensure_child(Path::new(LEASES))?;
    let base_discarded = recovery_discarded_roots(prior_lease.as_ref(), &old_scratch);
    let base_assigned = recovery_assigned_paths(prior_lease.as_ref(), &old_scratch, None);
    let placement = if old_scratch.volume_name == RAM {
        TestTempPlacement::Ram
    } else {
        TestTempPlacement::Scratch
    };
    let target = RecoveryTarget {
        root,
        leases_dir: &leases_dir,
        instance,
        directory,
        link: &link,
        lease_path: &lease_path,
        barge,
        prior_lease: prior_lease.as_ref(),
        old_scratch: &old_scratch,
        base_discarded: &base_discarded,
        base_assigned: &base_assigned,
    };
    let mut journal = |allocation: &Allocation| record_recovery_journal(&target, allocation);
    let allocation = match select(root.path(), &label, placement, socket_budget, &mut journal) {
        Ok(allocation) => allocation,
        Err(Placement::Local(_)) => return Ok(()),
        Err(Placement::Failed(error)) => return Err(error),
    };
    apply_recovery_allocation(&target, allocation, pin, release, on_boundary)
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
        &mut Vec::new(),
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

fn release_lease_roots(
    lease: &Lease,
    release: &mut impl FnMut(&BargeScratch) -> ReleaseAttempt,
) -> ReleaseAttempt {
    let scratch = &lease.allocation.scratch;
    let mut attempt = release(scratch);
    if matches!(attempt, ReleaseAttempt::Released)
        && let Some(pending) = &lease.allocation.pending_recovery
        && (pending.target.root.id != scratch.root.id
            || pending.target.root.path != scratch.root.path)
    {
        attempt = release(&pending.target);
    }
    if matches!(attempt, ReleaseAttempt::Released) {
        // Once the active root is released, remove compatibility symlinks
        // before releasing discarded entries so a symlink at a legacy path
        // does not mask a missing restored directory.
        if let Err(reason) = release_alias_symlinks(lease) {
            return ReleaseAttempt::Failed(reason);
        }
        // A placement may have journalled a root it could not give back;
        // the lease stays until Barge confirms each one.
        for discarded in &lease.allocation.discarded {
            attempt = release(discarded);
            if !matches!(attempt, ReleaseAttempt::Released) {
                break;
            }
        }
    }
    attempt
}

pub(crate) fn collect_released_test_temp_with_failures(
    root: &StorageDirectory,
    custody: &nucleus_work::Custody,
    failure_log: &mut FailureLog,
    mut inactive: impl FnMut(&str) -> bool,
    mut clear: impl FnMut(&Path) -> bool,
    mut release: impl FnMut(&BargeScratch) -> ReleaseAttempt,
    held: &mut Vec<String>,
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
        // A root the census holds keeps its pin as well as its lease, so the
        // stale pin sweep in the same pass must not unpin it.
        match lease.allocation.scratch.root.path.try_exists() {
            Ok(true) if !clear(&lease.allocation.scratch.root.path) => {
                held.push(lease.instance.clone());
                continue;
            }
            Ok(_) => {}
            Err(error) => {
                held.push(lease.instance.clone());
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
        match release_lease_roots(&lease, &mut release) {
            ReleaseAttempt::Released => {
                let removed = with_lease_lock(&leases, |state| {
                    fs::remove_file(entry.path())?;
                    nucleus_core::durability::sync_all(&fs::File::open(&leases)?)?;
                    state.generation = state.generation.saturating_add(1);
                    Ok(())
                });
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

fn release_alias_symlinks(lease: &Lease) -> Result<(), String> {
    let mut owned_targets: Vec<&PathBuf> = vec![&lease.allocation.scratch.root.path];
    for alias in &lease.allocation.assigned_paths {
        owned_targets.push(alias);
    }
    for discarded in &lease.allocation.discarded {
        owned_targets.push(&discarded.root.path);
    }
    if let Some(pending) = &lease.allocation.pending_recovery {
        owned_targets.extend(&pending.from_paths);
        owned_targets.push(&pending.target.root.path);
    }
    for alias in &lease.allocation.assigned_paths {
        match fs::symlink_metadata(alias) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let Ok(target) = fs::read_link(alias) else {
                    continue;
                };
                if owned_targets.iter().any(|owned| owned.as_path() == target) {
                    match fs::remove_file(alias) {
                        Ok(()) => {}
                        Err(error) if error.kind() == ErrorKind::NotFound => {}
                        Err(error) => return Err(error.to_string()),
                    }
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Ok(_) | Err(_) => {}
        }
    }
    Ok(())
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

#[derive(Deserialize)]
struct BargePin {
    schema: String,
    root_id: String,
    reason: String,
}

struct ActiveTestTempLeases {
    by_root: HashMap<(String, String), Vec<String>>,
    complete: bool,
}

fn collect_active_test_temp_leases(leases: &Path) -> Result<ActiveTestTempLeases, ServiceError> {
    let mut by_root: HashMap<(String, String), Vec<String>> = HashMap::new();
    match leases.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(ServiceError::Ticket),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(ActiveTestTempLeases {
                by_root,
                complete: true,
            });
        }
        Err(error) => return Err(error.into()),
    }
    let entries = match fs::read_dir(leases) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(ActiveTestTempLeases {
                by_root,
                complete: true,
            });
        }
        Err(error) => return Err(error.into()),
    };
    let mut complete = true;
    for entry in entries {
        let Ok(entry) = entry else {
            complete = false;
            continue;
        };
        let key = entry.file_name();
        if key.len() != 12 || !key.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            complete = false;
            continue;
        };
        if !kind.is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path()) else {
            complete = false;
            continue;
        };
        let Ok(lease) = serde_json::from_slice::<Lease>(&bytes) else {
            complete = false;
            continue;
        };
        if !lease.allocation.local_only {
            by_root
                .entry((
                    lease.allocation.scratch.area_key.clone(),
                    lease.allocation.scratch.root.id.clone(),
                ))
                .or_default()
                .push(lease.instance.clone());
            if let Some(pending) = &lease.allocation.pending_recovery
                && (pending.target.area_key != lease.allocation.scratch.area_key
                    || pending.target.root.id != lease.allocation.scratch.root.id)
            {
                by_root
                    .entry((
                        pending.target.area_key.clone(),
                        pending.target.root.id.clone(),
                    ))
                    .or_default()
                    .push(lease.instance);
            }
        }
    }
    Ok(ActiveTestTempLeases { by_root, complete })
}

struct PinCandidate {
    area: barge::Area,
    area_key: String,
    root_id: String,
    snapshot_instances: Option<Vec<String>>,
}

struct PinScanState<'a> {
    failure_log: &'a mut FailureLog,
    seen_keys: &'a mut Vec<OsString>,
    failures: &'a mut Vec<String>,
    candidates: Vec<PinCandidate>,
}

fn collect_area_pin_candidates(
    area: &barge::Area,
    area_key: &str,
    leases: &ActiveTestTempLeases,
    scan: &mut PinScanState<'_>,
    should_unpin: &mut impl FnMut(&str) -> bool,
) {
    let Ok(location) = area.location() else {
        return;
    };
    let Some(area_dir) = location.path() else {
        return;
    };
    let pins_dir = area_dir.join(BARGE_DIR).join(PINS_DIR);
    let entries = match fs::read_dir(&pins_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return,
        Err(error) => {
            let key = OsString::from(format!("pins:{area_key}"));
            scan.seen_keys.push(key.clone());
            report_failure(scan.failure_log, &key, &error.to_string(), scan.failures);
            return;
        }
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        if entry.path().extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path()) else {
            continue;
        };
        let Ok(pin) = serde_json::from_slice::<BargePin>(&bytes) else {
            continue;
        };
        if pin.schema != barge::pin::PIN_SCHEMA
            || pin.reason != TEST_TEMP_PIN_REASON
            || entry.file_name().to_str() != Some(format!("{}.json", pin.root_id).as_str())
        {
            continue;
        }
        let snapshot_instances = leases
            .by_root
            .get(&(area_key.to_owned(), pin.root_id.clone()))
            .cloned();
        let unpin = match &snapshot_instances {
            None => leases.complete,
            Some(instances) => instances.iter().all(|instance| should_unpin(instance)),
        };
        if !unpin {
            continue;
        }
        scan.candidates.push(PinCandidate {
            area: area.clone(),
            area_key: area_key.to_owned(),
            root_id: pin.root_id,
            snapshot_instances,
        });
    }
}

fn pin_still_unpinned(candidate: &PinCandidate, current: &ActiveTestTempLeases) -> bool {
    match current
        .by_root
        .get(&(candidate.area_key.clone(), candidate.root_id.clone()))
    {
        None => current.complete,
        Some(now_instances) => {
            candidate.snapshot_instances.as_deref() == Some(now_instances.as_slice())
        }
    }
}

/// Unpin any `Nucleus test temp` pin whose task is terminal, missing or has no
/// active lease.
pub(crate) fn sweep_stale_test_temp_pins(
    root: &StorageDirectory,
    barge: Option<&barge::Barge>,
    failure_log: &mut FailureLog,
    should_unpin: impl FnMut(&str) -> bool,
) -> Result<Vec<String>, ServiceError> {
    sweep_stale_test_temp_pins_with(root, barge, failure_log, should_unpin, || {})
}

fn sweep_stale_test_temp_pins_with(
    root: &StorageDirectory,
    barge: Option<&barge::Barge>,
    failure_log: &mut FailureLog,
    mut should_unpin: impl FnMut(&str) -> bool,
    on_after_snapshot: impl FnOnce(),
) -> Result<Vec<String>, ServiceError> {
    let opened;
    let barge = match barge {
        Some(barge) => barge,
        None if cfg!(test) => {
            failure_log.clear_all();
            return Ok(Vec::new());
        }
        None => match barge::Barge::open() {
            Ok(barge) => {
                opened = barge;
                &opened
            }
            Err(_) => return Ok(Vec::new()),
        },
    };
    let leases_dir = root.path().join(LEASES);
    let (snapshot_gen, leases) = with_lease_lock(&leases_dir, |state| {
        Ok((
            state.generation,
            collect_active_test_temp_leases(&leases_dir)?,
        ))
    })?;
    on_after_snapshot();

    let mut seen_keys = Vec::new();
    let mut failures = Vec::new();
    let areas = match barge.areas() {
        Ok(areas) => areas,
        Err(error) => {
            let key = OsString::from("barge-areas");
            seen_keys.push(key.clone());
            report_failure(failure_log, &key, &error.to_string(), &mut failures);
            failure_log.retain_keys(&seen_keys);
            return Ok(failures);
        }
    };
    let mut scan = PinScanState {
        failure_log,
        seen_keys: &mut seen_keys,
        failures: &mut failures,
        candidates: Vec::new(),
    };
    for area in areas {
        let area_key = area.key().label();
        if !area_key.starts_with("scratch-") || !area_key.ends_with("/nucleus") {
            continue;
        }
        collect_area_pin_candidates(&area, &area_key, &leases, &mut scan, &mut should_unpin);
    }
    let candidates = scan.candidates;
    if !candidates.is_empty() {
        with_lease_lock(&leases_dir, |state| {
            let mut revalidated: Option<(u64, ActiveTestTempLeases)> = None;
            for candidate in &candidates {
                let still_stale = if state.generation == snapshot_gen {
                    true
                } else {
                    let current = match &revalidated {
                        Some((generation, cached)) if *generation == state.generation => cached,
                        _ => {
                            let fresh = collect_active_test_temp_leases(&leases_dir)?;
                            revalidated = Some((state.generation, fresh));
                            &revalidated.as_ref().expect("revalidated snapshot").1
                        }
                    };
                    pin_still_unpinned(candidate, current)
                };
                if !still_stale {
                    continue;
                }
                let pin_key =
                    OsString::from(format!("pin:{}:{}", candidate.area_key, candidate.root_id));
                seen_keys.push(pin_key.clone());
                match candidate.area.unpin(&candidate.root_id) {
                    Ok(()) => failure_log.clear(&pin_key),
                    Err(error) if error.kind() == barge::ErrorKind::NotFound => {
                        failure_log.clear(&pin_key);
                    }
                    Err(error) => {
                        report_failure(failure_log, &pin_key, &error.to_string(), &mut failures);
                    }
                }
            }
            Ok(())
        })?;
    }
    failure_log.retain_keys(&seen_keys);
    Ok(failures)
}

#[cfg(test)]
mod tests {
    use std::{os::unix::net::UnixListener, sync::Arc};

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
        let area = fixture.barge.find_area(&unlisted_barge.area_key).unwrap();
        let area_dir = area.location().unwrap().path().unwrap().to_path_buf();
        let pins_before = pin_count(&area_dir);
        assert!(pin_exists(&area_dir, &unlisted_barge.root.id));
        // Drop Barge's root marker so the root is unlisted while its directory remains on disk.
        fs::remove_file(unlisted_barge.root.path.join(".barge-root.json")).unwrap();
        assert!(
            area.list_without_bytes()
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
                assigned_paths: Vec::new(),
                pending_recovery: None,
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

        assert!(!pin_exists(&area_dir, &unlisted_barge.root.id));
        assert_eq!(pin_count(&area_dir), pins_before - 1);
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
                assigned_paths: Vec::new(),
                pending_recovery: None,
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

    fn pin_exists(area_dir: &Path, root_id: &str) -> bool {
        area_dir
            .join(BARGE_DIR)
            .join(PINS_DIR)
            .join(format!("{root_id}.json"))
            .exists()
    }

    fn pin_count(area_dir: &Path) -> usize {
        let pins_dir = area_dir.join(BARGE_DIR).join(PINS_DIR);
        let Ok(entries) = fs::read_dir(pins_dir) else {
            return 0;
        };
        entries
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("json"))
            .count()
    }

    fn provision_ram_run(
        root: &StorageDirectory,
        barge: &barge::Barge,
        instance: &str,
        socket_budget: usize,
    ) -> (PathBuf, PathBuf, BargeScratch) {
        let run = root.path().join(relative_path(instance));
        let role = provision(
            root,
            instance,
            &run,
            |disk, label, journal| {
                preferred_test_temp(
                    barge,
                    disk,
                    label,
                    TestTempPlacement::Ram,
                    socket_budget,
                    journal,
                )
            },
            |scratch| scratch.pin(barge),
            |scratch| scratch.release(barge, || false),
        )
        .unwrap();
        let lease = lease_of(root, instance);
        (role, run, lease.allocation.scratch)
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

    #[test]
    fn a_released_lease_whose_marker_was_removed_or_path_changed_leaves_no_pin() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let (_, run_unmarked, unmarked) =
            provision_ram_run(root, &barge, "task-t-unmarked-run-1", 4096);
        let (_, run_relocated, relocated) =
            provision_ram_run(root, &barge, "task-t-relocated-run-1", 4096);
        let area = barge.find_area(&unmarked.area_key).unwrap();
        let area_dir = area.location().unwrap().path().unwrap().to_path_buf();

        // Removing the Barge marker drops the root from `list_without_bytes()`,
        // yet releasing the lease still unpins it by root id.
        fs::remove_file(unmarked.root.path.join(".barge-root.json")).unwrap();
        assert!(
            area.list_without_bytes()
                .unwrap()
                .get(&unmarked.root.id)
                .is_none()
        );
        assert!(pin_exists(&area_dir, &unmarked.root.id));
        assert!(unmarked.release(&barge, || false));
        assert!(!pin_exists(&area_dir, &unmarked.root.id));

        // When `listed.path != self.root.path` and the leased path is gone,
        // releasing still unpins by root id.
        let mut stale_path = relocated.clone();
        stale_path.root.path = relocated.root.path.with_file_name("moved-elsewhere");
        assert!(pin_exists(&area_dir, &stale_path.root.id));
        assert!(stale_path.release(&barge, || false));
        assert!(!pin_exists(&area_dir, &stale_path.root.id));

        let _ = (run_unmarked, run_relocated);
    }

    fn pin_and_lease_ram_root(
        root: &StorageDirectory,
        barge: &barge::Barge,
        area: &barge::Area,
        area_key: &str,
        instance: &str,
        label: &str,
    ) -> barge::Root {
        let (_, created) = barge
            .scratch_preferred(&[RAM], "nucleus", label, ORPHAN_TTL)
            .unwrap();
        // A census verifies a test temp root as a private directory, as Barge makes it.
        fs::set_permissions(&created.path, fs::Permissions::from_mode(0o700)).unwrap();
        area.pin(&created.id, TEST_TEMP_PIN_REASON).unwrap();
        fs::create_dir_all(root.path().join(relative_path(instance))).unwrap();
        let key = relative_path(instance).file_name().unwrap().to_owned();
        record(
            &root.path().join(LEASES).join(key),
            &Lease {
                instance: instance.to_owned(),
                allocation: Allocation {
                    scratch: BargeScratch {
                        area_key: area_key.to_owned(),
                        volume_name: RAM.into(),
                        root: BargeRoot {
                            id: created.id.clone(),
                            path: created.path.clone(),
                        },
                        restored: None,
                    },
                    local_only: false,
                    fallback_reason: None,
                    discarded: Vec::new(),
                    assigned_paths: Vec::new(),
                    pending_recovery: None,
                },
            },
        )
        .unwrap();
        created
    }

    #[tokio::test]
    async fn sweep_unpins_stale_test_temp_pins_while_keeping_active_run_and_run_scratch_pins() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let fixture = open_test_barge(root.path(), 10_000_000);
        let head: nucleus_core::Head = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
        let (active_task, _, _) =
            crate::tests::reservation("t-pin-active", nucleus_core::Entry::Brief, &head);
        let (done_task, done_instance) = done_reservation("t-pin-done", &head);
        let active_instance = active_task.run().unwrap().launch().instance.clone();
        record_tasks(&service, &[&active_task, &done_task]).await;

        let (_, _, active_barge) = provision_ram_run(root, &fixture.barge, &active_instance, 4096);
        let ram_area = fixture.barge.find_area(&active_barge.area_key).unwrap();
        let ram_area_dir = ram_area.location().unwrap().path().unwrap().to_path_buf();

        // Stale pin with no lease (e.g. marker removed and lease already dropped).
        let (_, orphan_root) = fixture
            .barge
            .scratch_preferred(&[RAM], "nucleus", "orphanpin", ORPHAN_TTL)
            .unwrap();
        ram_area.pin(&orphan_root.id, TEST_TEMP_PIN_REASON).unwrap();
        fs::remove_file(orphan_root.path.join(".barge-root.json")).unwrap();

        // Stale pins whose task is terminal or missing while a legacy run
        // directory still retains its test-temp lease.
        let done_root = pin_and_lease_ram_root(
            root,
            &fixture.barge,
            &ram_area,
            &active_barge.area_key,
            &done_instance,
            "donepin",
        );
        let missing_root = pin_and_lease_ram_root(
            root,
            &fixture.barge,
            &ram_area,
            &active_barge.area_key,
            "task-t-pin-missing-run-1",
            "missingpin",
        );

        // A `Nucleus run scratch` pin in the same area format must not be touched.
        let (_, run_scratch_root) = fixture
            .barge
            .scratch_preferred(&[RAM], "nucleus", "runpin", ORPHAN_TTL)
            .unwrap();
        ram_area
            .pin(&run_scratch_root.id, "Nucleus run scratch")
            .unwrap();

        // This test asserts pin handling, so its census is quiet. A held root
        // keeps its pin by design; the held-pin tests cover that.
        service
            .sweep_released_test_temp_with(Some(fixture.barge.clone()), |_| {
                Ok(nucleus_hosts::TrashCensus::fixture_quiet())
            })
            .await;

        assert!(!pin_exists(&ram_area_dir, &orphan_root.id));
        assert!(!pin_exists(&ram_area_dir, &done_root.id));
        assert!(!pin_exists(&ram_area_dir, &missing_root.id));
        assert!(pin_exists(&ram_area_dir, &active_barge.root.id));
        assert!(pin_exists(&ram_area_dir, &run_scratch_root.id));
        assert_eq!(pin_count(&ram_area_dir), 2);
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
    fn a_lost_root_is_recreated_through_a_fresh_barge_allocation_and_leaves_no_pin_on_release() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-restored";
        let (old_role, run, old_scratch) = provision_ram_run(root, &barge, instance, 4096);
        let link = run.join(TEMP_LEAF);
        assert_eq!(fs::read_link(&link).unwrap(), old_role);
        let area = barge.find_area(RAM_AREA).unwrap();
        let area_dir = area.location().unwrap().path().unwrap().to_path_buf();
        assert!(pin_exists(&area_dir, &old_scratch.root.id));
        let custody = nucleus_work::Custody::default();

        // The volume lost the root directory while the old pin remained on disk.
        fs::remove_dir_all(&old_role).unwrap();
        assert!(!link.try_exists().unwrap());
        assert!(pin_exists(&area_dir, &old_scratch.root.id));

        recover_test_temp_with(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |disk, label, placement, socket_budget, journal| {
                preferred_test_temp(&barge, disk, label, placement, socket_budget, journal)
            },
            |scratch| scratch.pin(&barge),
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
        )
        .unwrap();

        let Some(TestTemp::Barge(new_scratch)) = TestTemp::read(&run).unwrap() else {
            panic!("the recovery records a fresh Barge root");
        };
        assert_ne!(new_scratch.root.id, old_scratch.root.id);
        assert_ne!(new_scratch.root.path, old_scratch.root.path);
        assert!(new_scratch.root.path.is_dir() && !new_scratch.root.path.is_symlink());
        assert!(new_scratch.root.path.join(".barge-root.json").is_file());
        assert_eq!(fs::read_link(&link).unwrap(), new_scratch.root.path);
        assert_eq!(fs::read_link(&old_role).unwrap(), new_scratch.root.path);

        // An already-running worker continues reading and writing through its
        // original assigned path, landing directly inside the new Barge root.
        fs::write(old_role.join("worker-temp.txt"), b"live").unwrap();
        assert_eq!(
            fs::read(new_scratch.root.path.join("worker-temp.txt")).unwrap(),
            b"live"
        );

        let listed = area.list_without_bytes().unwrap();
        assert_eq!(listed.roots.len(), 1);
        assert!(listed.stragglers.is_empty());
        assert_eq!(listed.roots[0].id, new_scratch.root.id);
        assert!(listed.roots[0].pinned);
        assert!(!pin_exists(&area_dir, &old_scratch.root.id));
        assert!(pin_exists(&area_dir, &new_scratch.root.id));
        assert_eq!(pin_count(&area_dir), 1);

        let lease = lease_of(root, instance);
        assert_eq!(lease.allocation.scratch.root.id, new_scratch.root.id);
        assert!(lease.allocation.discarded.is_empty());
        assert_eq!(lease.allocation.assigned_paths, vec![old_role.clone()]);
        assert!(lease.allocation.pending_recovery.is_none());
        assert!(logged(instance, "test temp root restored"));

        // A second root loss rebinds both the original path and the second path.
        fs::remove_dir_all(&new_scratch.root.path).unwrap();
        recover_test_temp_with(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |disk, label, placement, socket_budget, journal| {
                preferred_test_temp(&barge, disk, label, placement, socket_budget, journal)
            },
            |scratch| scratch.pin(&barge),
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
        )
        .unwrap();
        let Some(TestTemp::Barge(third_scratch)) = TestTemp::read(&run).unwrap() else {
            panic!("the second recovery records a third Barge root");
        };
        assert_eq!(fs::read_link(&old_role).unwrap(), third_scratch.root.path);
        assert_eq!(
            fs::read_link(&new_scratch.root.path).unwrap(),
            third_scratch.root.path
        );
        fs::write(old_role.join("after-second-loss.txt"), b"ok").unwrap();
        assert_eq!(
            fs::read(third_scratch.root.path.join("after-second-loss.txt")).unwrap(),
            b"ok"
        );

        // Releasing the run removes the new root, its pin, compatibility symlinks and its lease.
        fs::remove_dir_all(&run).unwrap();
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| true,
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
        )
        .unwrap();
        assert!(!third_scratch.root.path.exists());
        assert!(old_role.symlink_metadata().is_err());
        assert!(new_scratch.root.path.symlink_metadata().is_err());
        assert_eq!(ram_roots(&barge), 0);
        assert_eq!(pin_count(&area_dir), 0);
        let label = relative_path(instance).file_name().unwrap().to_owned();
        assert!(!root.path().join(LEASES).join(label).exists());
    }

    #[test]
    fn a_lost_root_and_its_area_are_recreated_under_barges_custody() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-area-lost";
        let (old_path, run, old_scratch) = provision_ram_run(root, &barge, instance, 4096);
        let area = old_path.parent().unwrap().to_path_buf();

        // The RAM volume came back empty: both the root and its Barge scratch area are gone.
        fs::remove_dir_all(&area).unwrap();
        assert!(!area.exists());
        let custody = nucleus_work::Custody::default();
        recover_test_temp_with(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |disk, label, placement, socket_budget, journal| {
                preferred_test_temp(&barge, disk, label, placement, socket_budget, journal)
            },
            |scratch| scratch.pin(&barge),
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
        )
        .unwrap();

        assert!(area.is_dir(), "Barge re-established the scratch area");
        let Some(TestTemp::Barge(new_scratch)) = TestTemp::read(&run).unwrap() else {
            panic!("the recovery records a fresh Barge root");
        };
        assert_ne!(new_scratch.root.id, old_scratch.root.id);
        assert!(new_scratch.root.path.is_dir() && !new_scratch.root.path.is_symlink());
        assert!(new_scratch.root.path.join(".barge-root.json").is_file());
        assert_eq!(
            fs::read_link(run.join(TEMP_LEAF)).unwrap(),
            new_scratch.root.path
        );
        assert_eq!(fs::read_link(&old_path).unwrap(), new_scratch.root.path);
        fs::write(old_path.join("via-old-path.txt"), b"works").unwrap();
        assert_eq!(
            fs::read(new_scratch.root.path.join("via-old-path.txt")).unwrap(),
            b"works"
        );
        let listing = barge
            .find_area(RAM_AREA)
            .unwrap()
            .list_without_bytes()
            .unwrap();
        assert_eq!(listing.roots.len(), 1);
        assert!(listing.roots[0].pinned);
        assert!(listing.stragglers.is_empty());
        assert!(pin_exists(&area, &new_scratch.root.id));
        assert!(logged(instance, "test temp root restored"));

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
        assert_eq!(pin_count(&area), 0);
        assert!(old_path.symlink_metadata().is_err());
    }

    #[test]
    fn recovery_is_restartable_across_every_write_boundary() {
        let boundaries = [
            RecoveryBoundary::LeaseJournal,
            RecoveryBoundary::Pin,
            RecoveryBoundary::Receipt,
            RecoveryBoundary::Symlink,
            RecoveryBoundary::AliasBindings,
        ];
        let custody = nucleus_work::Custody::default();

        for (index, stop_at) in boundaries.into_iter().enumerate() {
            let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
            let root = service.storage.scratch();
            let (_fixture, _os, barge, _ram) = real_barge(root.path());
            let instance = format!("task-boundary-{index}-run-1");
            let (old_role, run, old_scratch) = provision_ram_run(root, &barge, &instance, 4096);
            let area_dir = old_role.parent().unwrap().to_path_buf();
            fs::remove_dir_all(&old_role).unwrap();

            let mut tripped = false;
            let interrupted = recover_test_temp_inner(
                root,
                &instance,
                &run,
                &custody,
                Some(&barge),
                4096,
                |disk, label, placement, socket_budget, journal| {
                    preferred_test_temp(&barge, disk, label, placement, socket_budget, journal)
                },
                |scratch| scratch.pin(&barge),
                |scratch| release_test_temp_with(root, scratch, Some(&barge)),
                |boundary| {
                    if boundary == stop_at && !tripped {
                        tripped = true;
                        return Err(ServiceError::Ticket);
                    }
                    Ok(())
                },
            );
            assert!(interrupted.is_err());
            assert!(
                lease_of(root, &instance)
                    .allocation
                    .pending_recovery
                    .is_some()
            );

            // Retry must resume the journalled transition without allocating another root.
            recover_test_temp_with(
                root,
                &instance,
                &run,
                &custody,
                Some(&barge),
                4096,
                |_, _, _, _, _| panic!("retry must finish pending transition without allocating"),
                |scratch| scratch.pin(&barge),
                |scratch| release_test_temp_with(root, scratch, Some(&barge)),
            )
            .unwrap();

            let Some(TestTemp::Barge(new_scratch)) = TestTemp::read(&run).unwrap() else {
                panic!("resumed recovery recorded Barge receipt");
            };
            assert_ne!(new_scratch.root.id, old_scratch.root.id);
            assert_eq!(
                fs::read_link(run.join(TEMP_LEAF)).unwrap(),
                new_scratch.root.path
            );
            assert_eq!(fs::read_link(&old_role).unwrap(), new_scratch.root.path);
            assert!(
                lease_of(root, &instance)
                    .allocation
                    .pending_recovery
                    .is_none()
            );
            fs::write(old_role.join("ok"), b"resumed").unwrap();
            assert_eq!(
                fs::read(new_scratch.root.path.join("ok")).unwrap(),
                b"resumed"
            );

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
            assert_eq!(pin_count(&area_dir), 0);
            assert!(old_role.symlink_metadata().is_err());
        }
    }

    #[test]
    fn recovery_reallocates_when_target_vanishes_after_receipt_write() {
        // If the replacement root also vanishes after `Receipt` (while
        // `<run>/tmp` still names the old root), retry allocates cleanly
        // instead of rejecting with `Ticket`.
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let custody = nucleus_work::Custody::default();
        let instance = "task-boundary-lost-target-run-1";
        let (old_role, run, _) = provision_ram_run(root, &barge, instance, 4096);
        let area_dir = old_role.parent().unwrap().to_path_buf();
        fs::remove_dir_all(&old_role).unwrap();
        let err = recover_test_temp_inner(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |disk, label, placement, socket_budget, journal| {
                preferred_test_temp(&barge, disk, label, placement, socket_budget, journal)
            },
            |scratch| scratch.pin(&barge),
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
            |boundary| {
                if boundary == RecoveryBoundary::Receipt {
                    return Err(ServiceError::Ticket);
                }
                Ok(())
            },
        );
        assert!(err.is_err());
        let Some(TestTemp::Barge(lost_second)) = TestTemp::read(&run).unwrap() else {
            panic!("receipt updated to second root");
        };
        assert_eq!(fs::read_link(run.join(TEMP_LEAF)).unwrap(), old_role);
        fs::remove_dir_all(&lost_second.root.path).unwrap();

        recover_test_temp_with(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |disk, label, placement, socket_budget, journal| {
                preferred_test_temp(&barge, disk, label, placement, socket_budget, journal)
            },
            |scratch| scratch.pin(&barge),
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
        )
        .unwrap();
        let Some(TestTemp::Barge(third)) = TestTemp::read(&run).unwrap() else {
            panic!("third root allocated");
        };
        assert_ne!(third.root.id, lost_second.root.id);
        assert_eq!(fs::read_link(run.join(TEMP_LEAF)).unwrap(), third.root.path);
        assert_eq!(fs::read_link(&old_role).unwrap(), third.root.path);
        assert_eq!(
            fs::read_link(&lost_second.root.path).unwrap(),
            third.root.path
        );
        assert!(!pin_exists(&area_dir, &lost_second.root.id));
        assert!(pin_exists(&area_dir, &third.root.id));
    }

    #[test]
    fn recovery_keeps_pending_until_alias_binding_succeeds() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let custody = nucleus_work::Custody::default();
        let instance = "task-alias-fail-retry-run-1";
        let (old_role, run, old_scratch) = provision_ram_run(root, &barge, instance, 4096);
        let area_dir = old_role.parent().unwrap().to_path_buf();
        fs::remove_dir_all(&old_role).unwrap();

        // Fail alias creation right after updating `<run>/tmp` by making the
        // old parent read-only.
        let blocked = recover_test_temp_inner(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |disk, label, placement, socket_budget, journal| {
                preferred_test_temp(&barge, disk, label, placement, socket_budget, journal)
            },
            |scratch| scratch.pin(&barge),
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
            |boundary| {
                if boundary == RecoveryBoundary::Symlink {
                    fs::set_permissions(&area_dir, fs::Permissions::from_mode(0o500)).unwrap();
                }
                Ok(())
            },
        );
        fs::set_permissions(&area_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(blocked.is_err());

        let Some(TestTemp::Barge(new_scratch)) = TestTemp::read(&run).unwrap() else {
            panic!("receipt recorded replacement root");
        };
        assert_ne!(new_scratch.root.id, old_scratch.root.id);
        assert_eq!(
            fs::read_link(run.join(TEMP_LEAF)).unwrap(),
            new_scratch.root.path
        );
        assert!(old_role.symlink_metadata().is_err());
        assert!(
            lease_of(root, instance)
                .allocation
                .pending_recovery
                .is_some(),
            "pending_recovery must remain until old_role is bound"
        );

        // An unverified blocking entry at `old_role` also fails recovery cleanly
        // without clearing `pending_recovery` or allocating again.
        fs::write(&old_role, b"foreign").unwrap();
        let occupied = recover_test_temp_with(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |_, _, _, _, _| panic!("retry must not allocate a duplicate root"),
            |scratch| scratch.pin(&barge),
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
        );
        assert!(occupied.is_err());
        assert!(
            lease_of(root, instance)
                .allocation
                .pending_recovery
                .is_some()
        );
        fs::remove_file(&old_role).unwrap();

        // Once the blocker clears, retrying commits the alias and clears pending state.
        recover_test_temp_with(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |_, _, _, _, _| panic!("retry must not allocate a duplicate root"),
            |scratch| scratch.pin(&barge),
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
        )
        .unwrap();
        assert_eq!(fs::read_link(&old_role).unwrap(), new_scratch.root.path);
        assert!(
            lease_of(root, instance)
                .allocation
                .pending_recovery
                .is_none()
        );
        fs::write(old_role.join("recovered.txt"), b"alias-ready").unwrap();
        assert_eq!(
            fs::read(new_scratch.root.path.join("recovered.txt")).unwrap(),
            b"alias-ready"
        );
    }

    #[test]
    fn recovery_keeps_pending_while_alias_parent_volume_is_unavailable() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, os, barge, ram) = real_barge(root.path());
        let custody = nucleus_work::Custody::default();
        let instance = "task-alias-parent-absent-run-1";
        let (old_role, run, _) = provision_ram_run(root, &barge, instance, 4096);
        let area_dir = old_role.parent().unwrap().to_path_buf();

        // RAM fills up so recovery falls back to Scratch disk, and the RAM
        // volume unmounts before the alias symlink can be bound.
        os.fake.set_free(&ram, 1);
        fs::remove_dir_all(&area_dir).unwrap();
        let err = recover_test_temp_inner(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |disk, label, placement, socket_budget, journal| {
                preferred_test_temp(&barge, disk, label, placement, socket_budget, journal)
            },
            |scratch| scratch.pin(&barge),
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
            |boundary| {
                if boundary == RecoveryBoundary::Symlink {
                    fs::remove_dir_all(&ram).unwrap();
                }
                Ok(())
            },
        );
        assert!(err.is_err());
        let Some(TestTemp::Barge(disk_target)) = TestTemp::read(&run).unwrap() else {
            panic!("disk fallback target recorded");
        };
        assert_eq!(disk_target.volume_name, "Scratch");
        assert!(
            lease_of(root, instance)
                .allocation
                .pending_recovery
                .is_some()
        );

        // Once the RAM mount returns, retry binds `old_role -> disk_target`
        // without reallocating and clears `pending_recovery`.
        fs::create_dir_all(&ram).unwrap();
        recover_test_temp_with(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |_, _, _, _, _| panic!("retry must finish pending alias without reallocating"),
            |scratch| scratch.pin(&barge),
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
        )
        .unwrap();
        assert_eq!(fs::read_link(&old_role).unwrap(), disk_target.root.path);
        assert!(
            lease_of(root, instance)
                .allocation
                .pending_recovery
                .is_none()
        );
        fs::write(old_role.join("after-ram-back.txt"), b"ok").unwrap();
        assert_eq!(
            fs::read(disk_target.root.path.join("after-ram-back.txt")).unwrap(),
            b"ok"
        );
    }

    #[test]
    fn legacy_restored_unconfirmed_discarded_with_alias_finishes_on_closeout() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let (_, bootstrap) = barge
            .scratch_preferred(&[RAM], "nucleus", "legacyunconf", ORPHAN_TTL)
            .unwrap();
        let area = barge.find_area(RAM_AREA).unwrap();
        area.evict(&bootstrap.id).unwrap();
        let area_dir = area.location().unwrap().path().unwrap().to_path_buf();
        root.ensure_child(Path::new(LEASES)).unwrap();

        let custody = nucleus_work::Custody::default();
        let instance = "task-t-legacy-unconfirmed-run-1";
        let run = root.path().join(relative_path(instance));
        let old_dir = area_dir.join("legacy-unconfirmed-folder");
        let (lease_key, legacy_scratch) = seed_legacy_restored_lease(
            root,
            instance,
            &old_dir,
            "4142434445464748",
            "tok-unconf",
            b"data",
        );
        allocate(root, instance, &run).unwrap();
        record(&run.join(RECEIPT), &TestTemp::Barge(legacy_scratch)).unwrap();
        symlink(&old_dir, run.join(TEMP_LEAF)).unwrap();

        fs::remove_dir_all(&old_dir).unwrap();
        // Force `release` to leave the legacy record in `discarded` while the
        // alias symlink is created at `old_dir`.
        recover_test_temp_with(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |disk, label, placement, socket_budget, journal| {
                preferred_test_temp(&barge, disk, label, placement, socket_budget, journal)
            },
            |scratch| scratch.pin(&barge),
            |_| false,
        )
        .unwrap();
        assert_eq!(lease_of(root, instance).allocation.discarded.len(), 1);
        assert!(old_dir.symlink_metadata().unwrap().file_type().is_symlink());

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
        assert_eq!(pin_count(&area_dir), 0);
        assert!(old_dir.symlink_metadata().is_err());
        assert!(!root.path().join(LEASES).join(&lease_key).exists());
    }

    #[test]
    fn legacy_restored_recovery_interrupted_at_alias_binding_finishes_cleanup() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let (_, bootstrap) = barge
            .scratch_preferred(&[RAM], "nucleus", "legacyboot", ORPHAN_TTL)
            .unwrap();
        let area = barge.find_area(RAM_AREA).unwrap();
        area.evict(&bootstrap.id).unwrap();
        let area_dir = area.location().unwrap().path().unwrap().to_path_buf();
        root.ensure_child(Path::new(LEASES)).unwrap();

        let custody = nucleus_work::Custody::default();
        let instance = "task-t-legacy-recover-interrupt-run-1";
        let run = root.path().join(relative_path(instance));
        let old_dir = area_dir.join("legacy-lost-folder");
        let (lease_key, legacy_scratch) = seed_legacy_restored_lease(
            root,
            instance,
            &old_dir,
            "3132333435363738",
            "legacy-tok",
            b"lost-soon",
        );
        allocate(root, instance, &run).unwrap();
        record(&run.join(RECEIPT), &TestTemp::Barge(legacy_scratch)).unwrap();
        symlink(&old_dir, run.join(TEMP_LEAF)).unwrap();

        // Simulate the legacy restored directory disappearing before recovery,
        // and interrupt right after `AliasBindings` creates the new symlink.
        fs::remove_dir_all(&old_dir).unwrap();
        let interrupted = recover_test_temp_inner(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |disk, label, placement, socket_budget, journal| {
                preferred_test_temp(&barge, disk, label, placement, socket_budget, journal)
            },
            |scratch| scratch.pin(&barge),
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
            |boundary| {
                if boundary == RecoveryBoundary::AliasBindings {
                    return Err(ServiceError::Ticket);
                }
                Ok(())
            },
        );
        assert!(interrupted.is_err());

        let mid_lease = lease_of(root, instance);
        assert!(
            mid_lease.allocation.discarded.is_empty(),
            "confirmed discarded legacy release must be journalled before binding alias"
        );
        assert!(mid_lease.allocation.pending_recovery.is_some());
        assert_eq!(
            fs::read_link(&old_dir).unwrap(),
            mid_lease.allocation.scratch.root.path
        );

        // Retry completes cleanly and final release leaves no root, pin, alias, or lease.
        recover_test_temp_with(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |_, _, _, _, _| panic!("resumed legacy recovery must not reallocate"),
            |scratch| scratch.pin(&barge),
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
        )
        .unwrap();
        assert!(
            lease_of(root, instance)
                .allocation
                .pending_recovery
                .is_none()
        );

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
        assert_eq!(pin_count(&area_dir), 0);
        assert!(old_dir.symlink_metadata().is_err());
        assert!(!root.path().join(LEASES).join(&lease_key).exists());
    }

    #[test]
    fn pin_sweep_revalidates_and_keeps_concurrently_allocated_live_pin() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());

        // Seed one genuinely stale pin with no lease, and one live run whose
        // lost root will be recovered concurrently during the sweep.
        let (_, stale_root) = barge
            .scratch_preferred(&[RAM], "nucleus", "stalepin", ORPHAN_TTL)
            .unwrap();
        let area = barge.find_area(RAM_AREA).unwrap();
        let area_dir = area.location().unwrap().path().unwrap().to_path_buf();
        area.pin(&stale_root.id, TEST_TEMP_PIN_REASON).unwrap();
        assert!(pin_exists(&area_dir, &stale_root.id));

        let recover_instance = "task-t-concurrent-recover-run-1";
        let (lost_role, recover_run, _) = provision_ram_run(root, &barge, recover_instance, 4096);
        fs::remove_dir_all(&lost_role).unwrap();
        let custody = nucleus_work::Custody::default();

        // Interleave a concurrent active preparation and recovery between the
        // sweep's lease snapshot and its Barge area scan/unpin.
        let live_instance = "task-t-concurrent-live-run-1";
        let live_run = root.path().join(relative_path(live_instance));
        let mut live_scratch_id = None;
        let mut recovered_id = None;
        let mut failure_log = FailureLog::default();
        let failures = sweep_stale_test_temp_pins_with(
            root,
            Some(&barge),
            &mut failure_log,
            |_| true,
            || {
                let (_, allocated_run, live_scratch) =
                    provision_ram_run(root, &barge, live_instance, 4096);
                assert_eq!(allocated_run, live_run);
                live_scratch_id = Some(live_scratch.root.id);
                recover_test_temp_with(
                    root,
                    recover_instance,
                    &recover_run,
                    &custody,
                    Some(&barge),
                    4096,
                    |disk, label, placement, socket_budget, journal| {
                        preferred_test_temp(&barge, disk, label, placement, socket_budget, journal)
                    },
                    |scratch| scratch.pin(&barge),
                    |scratch| release_test_temp_with(root, scratch, Some(&barge)),
                )
                .unwrap();
                let Some(TestTemp::Barge(new_scratch)) = TestTemp::read(&recover_run).unwrap()
                else {
                    panic!("concurrent recovery recorded Barge receipt");
                };
                recovered_id = Some(new_scratch.root.id);
            },
        )
        .unwrap();
        assert!(failures.is_empty(), "{failures:?}");

        let live_id = live_scratch_id.unwrap();
        let recovered_id = recovered_id.unwrap();
        assert!(!pin_exists(&area_dir, &stale_root.id));
        for kept_id in [&live_id, &recovered_id] {
            assert!(pin_exists(&area_dir, kept_id));
            assert!(
                area.list_without_bytes()
                    .unwrap()
                    .get(kept_id)
                    .unwrap()
                    .pinned
            );
        }
    }

    fn seed_legacy_restored_lease(
        root: &StorageDirectory,
        instance: &str,
        dir: &Path,
        root_id: &str,
        token: &str,
        payload: &[u8],
    ) -> (std::ffi::OsString, BargeScratch) {
        fs::create_dir_all(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(dir.join("data.txt"), payload).unwrap();
        record(
            &dir.join(RESTORED_MARKER),
            &RestoredRoot {
                token: token.into(),
            },
        )
        .unwrap();
        let scratch = BargeScratch {
            area_key: RAM_AREA.into(),
            volume_name: RAM.into(),
            root: BargeRoot {
                id: root_id.into(),
                path: dir.to_path_buf(),
            },
            restored: Some(RestoredRoot {
                token: token.into(),
            }),
        };
        let key = relative_path(instance).file_name().unwrap().to_owned();
        record(
            &root.path().join(LEASES).join(&key),
            &Lease {
                instance: instance.into(),
                allocation: Allocation {
                    scratch: scratch.clone(),
                    local_only: false,
                    fallback_reason: None,
                    discarded: Vec::new(),
                    assigned_paths: Vec::new(),
                    pending_recovery: None,
                },
            },
        )
        .unwrap();
        (key, scratch)
    }

    #[tokio::test]
    async fn upgrade_preserves_identity_checked_cleanup_and_live_legacy_restored_roots() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let (_, legacy_done) = barge
            .scratch_preferred(&[RAM], "nucleus", "legacydone", ORPHAN_TTL)
            .unwrap();
        let area = barge.find_area(RAM_AREA).unwrap();
        let area_dir = area.location().unwrap().path().unwrap().to_path_buf();
        area.pin(&legacy_done.id, TEST_TEMP_PIN_REASON).unwrap();
        fs::remove_file(legacy_done.path.join(".barge-root.json")).unwrap();
        root.ensure_child(Path::new(LEASES)).unwrap();

        let stale_pin_id = legacy_done.id.as_str();
        let legacy_done_dir = legacy_done.path.clone();
        let (done_key, _) = seed_legacy_restored_lease(
            root,
            "task-t-legacy-done-run-1",
            &legacy_done_dir,
            stale_pin_id,
            "tok-match",
            b"legacy-temp",
        );

        let legacy_mismatch = BargeScratch {
            area_key: RAM_AREA.into(),
            volume_name: RAM.into(),
            root: BargeRoot {
                id: "1112131415161718".into(),
                path: area_dir.join("legacy-mismatch-folder"),
            },
            restored: Some(RestoredRoot {
                token: "expected-token".into(),
            }),
        };
        fs::create_dir_all(&legacy_mismatch.root.path).unwrap();
        record(
            &legacy_mismatch.root.path.join(RESTORED_MARKER),
            &RestoredRoot {
                token: "different-token".into(),
            },
        )
        .unwrap();
        assert!(!legacy_mismatch.release(&barge, || false));
        assert!(legacy_mismatch.root.path.is_dir());

        let head: nucleus_core::Head = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
        let (live_task, _, _) =
            crate::tests::reservation("t-legacy-live", nucleus_core::Entry::Brief, &head);
        let live_instance = live_task.run().unwrap().launch().instance.clone();
        record_tasks(&service, &[&live_task]).await;
        let live_run = root.path().join(relative_path(&live_instance));
        let live_dir = area_dir.join("legacy-live-folder");
        let (live_key, live_scratch) = seed_legacy_restored_lease(
            root,
            &live_instance,
            &live_dir,
            "2122232425262728",
            "live-token",
            b"still-used",
        );
        allocate(root, &live_instance, &live_run).unwrap();
        record(&live_run.join(RECEIPT), &TestTemp::Barge(live_scratch)).unwrap();
        symlink(&live_dir, live_run.join(TEMP_LEAF)).unwrap();

        let custody = nucleus_work::Custody::default();
        recover_test_temp_with(
            root,
            &live_instance,
            &live_run,
            &custody,
            Some(&barge),
            4096,
            |_, _, _, _, _| panic!("live legacy restored root stays usable without reallocating"),
            |_| panic!("nothing new pinned"),
            |_| false,
        )
        .unwrap();
        assert_eq!(fs::read(live_dir.join("data.txt")).unwrap(), b"still-used");

        let runtime = tokio::runtime::Handle::current();
        service
            .sweep_released_test_temp_with(Some(barge.clone()), move |scratch_root| {
                runtime.block_on(nucleus_hosts::TrashCensus::capture(scratch_root.path()))
            })
            .await;
        assert!(!legacy_done_dir.exists());
        assert!(!pin_exists(&area_dir, stale_pin_id));
        assert!(!root.path().join(LEASES).join(&done_key).exists());
        assert!(live_dir.is_dir());
        assert!(root.path().join(LEASES).join(&live_key).is_file());

        fs::remove_dir_all(&live_run).unwrap();
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| true,
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
        )
        .unwrap();
        assert!(!live_dir.exists());
        assert!(!root.path().join(LEASES).join(&live_key).exists());
    }

    #[test]
    fn an_unconfirmed_old_root_release_during_recovery_stays_journalled() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-area-release";
        let (old_path, run, old_scratch) = provision_ram_run(root, &barge, instance, 4096);
        let area_dir = old_path.parent().unwrap().to_path_buf();
        fs::remove_dir_all(&old_path).unwrap();

        // The old root's release cannot be confirmed right now, so it must stay
        // journalled in `discarded` until housekeeping confirms it.
        let custody = nucleus_work::Custody::default();
        recover_test_temp_with(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |disk, label, placement, socket_budget, journal| {
                preferred_test_temp(&barge, disk, label, placement, socket_budget, journal)
            },
            |scratch| scratch.pin(&barge),
            |_| false,
        )
        .unwrap();
        let lease = lease_of(root, instance);
        assert_ne!(lease.allocation.scratch.root.id, old_scratch.root.id);
        assert!(lease.allocation.scratch.root.path.is_dir());
        assert_eq!(lease.allocation.discarded.len(), 1);
        assert_eq!(lease.allocation.discarded[0].root.id, old_scratch.root.id);
        assert!(pin_exists(&area_dir, &old_scratch.root.id));

        // Housekeeping releases both the active root and the discarded old root.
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
        assert_eq!(pin_count(&area_dir), 0);
        assert!(old_path.symlink_metadata().is_err());
        let label = relative_path(instance).file_name().unwrap().to_owned();
        assert!(!root.path().join(LEASES).join(label).exists());
    }

    #[test]
    fn an_unavailable_volume_keeps_the_recorded_binding_until_it_returns() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        let instance = "task-role-path-waits";
        let (old_role, run, old_scratch) = provision_ram_run(root, &barge, instance, 4096);
        let link = run.join(TEMP_LEAF);
        fs::remove_dir_all(&old_role).unwrap();
        let custody = nucleus_work::Custody::default();

        // An absent volume, an unopenable Barge or an unreadable state all read
        // as unavailable: keep the receipt, retry, never downgrade the run.
        for _ in 0..2 {
            recover_test_temp_with(
                root,
                instance,
                &run,
                &custody,
                None,
                4096,
                |_, _, _, _, _| Err(Placement::Local("volume unavailable".into())),
                |_| unreachable!(),
                |_| false,
            )
            .unwrap();
            assert!(matches!(
                TestTemp::read(&run).unwrap(),
                Some(TestTemp::Barge(ref s)) if s.root.id == old_scratch.root.id
            ));
            assert!(!old_role.exists());
            assert_eq!(fs::read_link(&link).unwrap(), old_role);
            assert!(!run.join(TEMP_LEAF).is_dir());
        }
        assert!(!logged(instance, "test temp fallback"));

        // The volume is back: a fresh Barge root is allocated, pinned and linked.
        recover_test_temp_with(
            root,
            instance,
            &run,
            &custody,
            Some(&barge),
            4096,
            |disk, label, placement, socket_budget, journal| {
                preferred_test_temp(&barge, disk, label, placement, socket_budget, journal)
            },
            |scratch| scratch.pin(&barge),
            |scratch| release_test_temp_with(root, scratch, Some(&barge)),
        )
        .unwrap();
        let Some(TestTemp::Barge(new_scratch)) = TestTemp::read(&run).unwrap() else {
            panic!("fresh Barge allocation recorded");
        };
        assert_ne!(new_scratch.root.id, old_scratch.root.id);
        assert!(new_scratch.root.path.is_dir() && !new_scratch.root.path.is_symlink());
        assert!(new_scratch.root.path.join(".barge-root.json").is_file());
        assert_eq!(fs::read_link(&link).unwrap(), new_scratch.root.path);
        assert!(logged(instance, "test temp root restored"));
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
                    assigned_paths: Vec::new(),
                    pending_recovery: None,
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
    async fn released_test_temp_with_readonly_nested_dirs_and_external_symlink_removes_in_one_pass()
    {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let fixture = open_test_barge(root.path(), 10_000_000);
        let head: nucleus_core::Head = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
        let (done_task, done_instance) = done_reservation("t-barge-readonly", &head);
        record_tasks(&service, &[&done_task]).await;

        let external = tempfile::tempdir().unwrap();
        let outside_dir = external.path().join("outside-dir");
        fs::create_dir(&outside_dir).unwrap();
        fs::set_permissions(&outside_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let _outside_guard = RestoreModeGuard {
            path: outside_dir.clone(),
            mode: 0o700,
        };

        let (_, _, key, barge_scratch) = provision_barge_run(root, &fixture.barge, &done_instance);
        let nested_pkg = barge_scratch.root.path.join("node_modules/pkg");
        fs::create_dir_all(&nested_pkg).unwrap();
        fs::write(nested_pkg.join("index.js"), b"module.exports = {};").unwrap();
        symlink(&outside_dir, barge_scratch.root.path.join("ext-dir")).unwrap();
        fs::set_permissions(&nested_pkg, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(
            barge_scratch.root.path.join("node_modules"),
            fs::Permissions::from_mode(0o555),
        )
        .unwrap();

        let runtime = tokio::runtime::Handle::current();
        service
            .sweep_released_test_temp_with(Some(fixture.barge.clone()), move |scratch_root| {
                runtime.block_on(nucleus_hosts::TrashCensus::capture(scratch_root.path()))
            })
            .await;

        assert!(!barge_scratch.root.path.exists());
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
        let (done_task, done_instance) = done_reservation("t-barge-persist", &head);
        record_tasks(&service, &[&done_task]).await;

        let (_, _, key, barge_scratch) = provision_barge_run(root, &fixture.barge, &done_instance);
        let area_dir = barge_scratch.root.path.parent().unwrap().to_path_buf();
        let nested = barge_scratch.root.path.join("readonly");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("item"), b"stuck").unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&area_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let area_guard = RestoreModeGuard {
            path: area_dir.clone(),
            mode: 0o700,
        };

        let key_text = key.to_string_lossy().into_owned();
        let lease_path = root.path().join(LEASES).join(&key);

        for _ in 0..2 {
            let barge = fixture.barge.clone();
            let runtime = tokio::runtime::Handle::current();
            service
                .sweep_released_test_temp_with(Some(barge), move |scratch_root| {
                    runtime.block_on(nucleus_hosts::TrashCensus::capture(scratch_root.path()))
                })
                .await;
            assert!(barge_scratch.root.path.is_dir());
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
        assert!(!barge_scratch.root.path.exists());
        assert!(!lease_path.exists());
    }

    #[tokio::test]
    async fn a_released_run_with_a_live_child_in_its_test_temp_keeps_root_and_lease() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let fixture = open_test_barge(root.path(), 10_000_000);
        let head: nucleus_core::Head = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
        let (done_task, done_instance) = done_reservation("t-live-child-run", &head);
        record_tasks(&service, &[&done_task]).await;
        let (_run, _temp, key, barge) = provision_barge_run(root, &fixture.barge, &done_instance);
        let lease_path = root.path().join(LEASES).join(&key);
        let area_dir = fixture
            .barge
            .find_area(&barge.area_key)
            .unwrap()
            .location()
            .unwrap()
            .path()
            .unwrap()
            .to_path_buf();

        // A child of the interrupted run is still working inside its test temp.
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .current_dir(&barge.root.path)
            .spawn()
            .unwrap();
        let runtime = tokio::runtime::Handle::current();
        service
            .sweep_released_test_temp_with(Some(fixture.barge.clone()), move |scratch_root| {
                runtime.block_on(nucleus_hosts::TrashCensus::capture(scratch_root.path()))
            })
            .await;
        assert!(barge.root.path.is_dir(), "the live child keeps its root");
        assert!(lease_path.is_file(), "the live child keeps its lease");
        assert!(
            pin_exists(&area_dir, &barge.root.id),
            "the live child keeps its pin"
        );

        child.kill().unwrap();
        child.wait().unwrap();
        service
            .sweep_released_test_temp_with(Some(fixture.barge.clone()), |_| {
                Ok(nucleus_hosts::TrashCensus::fixture_quiet())
            })
            .await;
        assert!(
            !barge.root.path.exists(),
            "a pass with no live child releases the root"
        );
        assert!(
            !lease_path.exists(),
            "a pass with no live child releases the lease"
        );
        assert!(
            !pin_exists(&area_dir, &barge.root.id),
            "a pass with no live child releases the pin"
        );
    }

    #[tokio::test]
    async fn a_released_run_whose_census_lists_an_unreadable_child_keeps_root_and_lease() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let fixture = open_test_barge(root.path(), 10_000_000);
        let head: nucleus_core::Head = "0123456789abcdef0123456789abcdef01234567".parse().unwrap();
        let (done_task, done_instance) = done_reservation("t-unreadable-child-run", &head);
        record_tasks(&service, &[&done_task]).await;
        let (_run, _temp, key, barge) = provision_barge_run(root, &fixture.barge, &done_instance);
        let lease_path = root.path().join(LEASES).join(&key);
        let area_dir = fixture
            .barge
            .find_area(&barge.area_key)
            .unwrap()
            .location()
            .unwrap()
            .path()
            .unwrap()
            .to_path_buf();

        // The census cannot read a surviving process's working directory, so
        // it may still be the run's: the root and lease stay.
        service
            .sweep_released_test_temp_with(Some(fixture.barge.clone()), |_| {
                Ok(nucleus_hosts::TrashCensus::fixture_unreadable_child())
            })
            .await;
        assert!(
            barge.root.path.is_dir(),
            "an unreadable child keeps its root"
        );
        assert!(lease_path.is_file(), "an unreadable child keeps its lease");
        assert!(
            pin_exists(&area_dir, &barge.root.id),
            "an unreadable child keeps its pin"
        );

        service
            .sweep_released_test_temp_with(Some(fixture.barge.clone()), |_| {
                Ok(nucleus_hosts::TrashCensus::fixture_quiet())
            })
            .await;
        assert!(
            !barge.root.path.exists(),
            "a later pass with no child releases the root"
        );
        assert!(
            !lease_path.exists(),
            "a later pass with no child releases the lease"
        );
        assert!(
            !pin_exists(&area_dir, &barge.root.id),
            "a later pass with no child releases the pin"
        );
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
                assigned_paths: Vec::new(),
                pending_recovery: None,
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
            &mut Vec::new(),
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
            &mut Vec::new(),
        )
        .unwrap();
        assert!(again.is_empty(), "{again:?}");
        for key in &keys {
            assert!(!leases.join(key).exists());
        }
    }
}
