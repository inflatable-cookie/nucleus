//! The test directory receipt lives beside the run's durable scratch claim.

use std::{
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
use super::{allocate, relative_path, write_owned};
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

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct BargeScratch {
    area_key: String,
    root: BargeRoot,
    volume_name: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct BargeRoot {
    id: String,
    path: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Lease {
    instance: String,
    #[serde(flatten)]
    allocation: Allocation,
}

#[derive(Serialize, Deserialize)]
struct Allocation {
    scratch: BargeScratch,
    #[serde(default)]
    local_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fallback_reason: Option<String>,
}

impl BargeScratch {
    fn pin(&self, barge: &barge::Barge) -> Result<(), String> {
        barge
            .find_area(&self.area_key)
            .and_then(|area| area.pin(&self.root.id, "Nucleus run scratch"))
            .map_err(|error| error.to_string())
    }

    fn release(&self, barge: &barge::Barge, sweep_trash: impl FnOnce() -> bool) -> bool {
        if !self.area_key.starts_with("scratch-") || !self.area_key.ends_with("/nucleus") {
            return false;
        }
        let Ok(area) = barge.find_area(&self.area_key) else {
            return false;
        };
        let Ok(listing) = area.list_without_bytes() else {
            return false;
        };
        let Some(listed) = listing.get(&self.root.id) else {
            return match self.root.path.symlink_metadata() {
                // A root restored after its volume lost it is a directory
                // Nucleus owns, not one Barge evicted, so remove it here.
                Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(&self.root.path).is_ok(),
                Err(error) if error.kind() == ErrorKind::NotFound => sweep_trash(),
                Ok(_) | Err(_) => false,
            };
        };
        if listed.path != self.root.path {
            return false;
        }
        if listed.pinned && area.unpin(&self.root.id).is_err() {
            return false;
        }
        area.evict(&self.root.id).is_ok_and(|eviction| {
            eviction.deleted
                && eviction.area == self.area_key
                && eviction.id == self.root.id
                && eviction.path == self.root.path
        })
    }
}

fn preferred_test_temp(
    barge: &barge::Barge,
    scratch_root: &Path,
    label: &str,
    placement: TestTempPlacement,
) -> Result<Allocation, String> {
    let volumes = barge.volumes().map_err(|error| error.to_string())?;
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
                .ok_or_else(|| "no RAM volume declared".to_owned())?;
            match barge.scratch_preferred(&[RAM], "nucleus", label, ORPHAN_TTL) {
                Ok((area, root)) => {
                    let placed = placed(&area, root, &ram.spec().mount, None);
                    let length = placed.scratch.root.path.as_os_str().len();
                    if length <= RAM_PATH_BUDGET {
                        return Ok(placed);
                    }
                    // Barge repeats its ownership folder in the RAM mount, so
                    // the canonical root is over the socket budget here. Give
                    // it back and let the scratch drive serve the run.
                    let _ = placed.scratch.release(barge, || false);
                    format!(
                        "RAM test temp path is {length} bytes, over the {RAM_PATH_BUDGET}-byte socket budget"
                    )
                }
                // Barge's ordered API drops earlier errors on success. Request
                // each candidate once so the log keeps the first reason.
                Err(error)
                    if matches!(
                        error.kind(),
                        barge::ErrorKind::Usage | barge::ErrorKind::UnknownState
                    ) =>
                {
                    return Err(error.to_string());
                }
                Err(error) => error.to_string(),
            }
        }
    };
    let Some(disk) = disk() else {
        return Err(format!("{reason}: no scratch drive volume declared"));
    };
    let (area, root) = barge
        .scratch_preferred(&[disk.name()], "nucleus", label, ORPHAN_TTL)
        .map_err(|error| format!("{reason}; scratch drive: {error}"))?;
    Ok(placed(&area, root, &disk.spec().mount, Some(reason)))
}

/// The allocation a placed Barge root becomes once its path is verified as a
/// real directory a role can use.
fn placed(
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
        },
        local_only: failure.is_some(),
        fallback_reason: failure.or(reason),
    }
}

fn provision(
    root: &StorageDirectory,
    instance: &str,
    select: impl FnOnce(&Path, &str) -> Result<Allocation, String>,
    pin: impl FnOnce(&BargeScratch) -> Result<(), String>,
) -> Result<PathBuf, ServiceError> {
    let relative = relative_path(instance);
    let run = root.path().join(&relative);
    allocate(root, instance, &run)?;
    let temp = if let Some(recorded) = TestTemp::read(&run)? {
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
            Err(error) if error.kind() == ErrorKind::NotFound => match select(root.path(), label) {
                Ok(allocation) => Some(Lease {
                    instance: instance.to_owned(),
                    allocation,
                }),
                Err(reason) => {
                    fallback_reason = Some(reason);
                    None
                }
            },
            Err(error) => return Err(error.into()),
        };
        let mut temp = TestTemp::Local;
        if let Some(allocated) = allocated {
            root.ensure_child(Path::new(LEASES))?;
            record(&lease, &allocated)?;
            nucleus_core::durability::sync_all(&fs::File::open(root.path())?)?;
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
    materialize(root, instance, &relative, &run, temp)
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
            root.ensure_child(&relative.join(TEMP_LEAF))?;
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
                root.ensure_child(&relative.join(TEMP_LEAF))?;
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

/// Recreate a Barge root's canonical path after its volume lost it. The
/// contents are gone with the volume, as expected of RAM, but the path a live
/// run was assigned keeps working.
fn restore(path: &Path) -> Result<bool, ServiceError> {
    if fs::create_dir_all(path).is_err()
        || fs::set_permissions(path, fs::Permissions::from_mode(0o700)).is_err()
    {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        nucleus_core::durability::sync_all(&fs::File::open(parent)?)?;
    }
    nucleus_core::durability::sync_all(&fs::File::open(path)?)?;
    Ok(true)
}

/// Whether the volume behind a recorded Barge root is present, so a lost root
/// can be recreated in place instead of replaced.
pub(crate) fn volume_present(scratch: &BargeScratch) -> bool {
    if cfg!(test) {
        return false;
    }
    let Ok(barge) = barge::Barge::open() else {
        return false;
    };
    barge
        .volume(&scratch.volume_name)
        .is_ok_and(|volume| matches!(volume.state(), Ok(barge::VolumeState::Present)))
}

pub(crate) fn recover_test_temp(
    root: &StorageDirectory,
    instance: &str,
    directory: &Path,
    custody: &nucleus_work::Custody,
    present: impl Fn(&BargeScratch) -> bool,
) -> Result<(), ServiceError> {
    let relative = relative_path(instance);
    if root.path().join(&relative) == directory
        && let Some(TestTemp::Barge(scratch)) = TestTemp::read(directory)?
        && !directory.join(TEMP_LEAF).try_exists()?
    {
        root.verify().map_err(nucleus_work::WorkError::from)?;
        let _step = custody.mutate().map_err(nucleus_work::WorkError::from)?;
        // A live run keeps the path its assignment named: restore it in place
        // while the volume is there. Otherwise the run-scratch directory takes
        // over for the next launch.
        if present(&scratch) && restore(&scratch.root.path)? {
            log_restored(instance, &scratch.root.path);
            return Ok(());
        }
        materialize(
            root,
            instance,
            &relative,
            directory,
            TestTemp::Barge(scratch),
        )?;
    }
    Ok(())
}

pub(crate) fn prepare_test_temp(
    root: &StorageDirectory,
    instance: &str,
    placement: TestTempPlacement,
) -> Result<PathBuf, ServiceError> {
    provision(
        root,
        instance,
        |scratch_root, label| {
            if cfg!(test) {
                return Err("Barge disabled in service fixtures".into());
            }
            let barge = barge::Barge::open().map_err(|error| error.to_string())?;
            preferred_test_temp(&barge, scratch_root, label, placement)
        },
        |scratch| {
            let barge = barge::Barge::open().map_err(|error| error.to_string())?;
            scratch.pin(&barge)
        },
    )
}

/// Reconcile leases whose durable run directory has been removed. The receipt
/// outlives run scratch, so a failed release can be observed and retried.
pub(crate) fn collect_released_test_temp(
    root: &StorageDirectory,
    custody: &nucleus_work::Custody,
    mut inactive: impl FnMut(&str) -> bool,
    mut clear: impl FnMut(&Path) -> bool,
    mut release: impl FnMut(&BargeScratch) -> bool,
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
    for entry in entries {
        let entry = entry?;
        let key = entry.file_name();
        if !entry.file_type()?.is_file()
            || key.len() != 12
            || !key.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
            || !matches!(root.path().join("r").join(key).symlink_metadata(),
                Err(error) if error.kind() == ErrorKind::NotFound)
        {
            continue;
        }
        let bytes = fs::read(entry.path())?;
        let lease: Lease = serde_json::from_slice(&bytes).map_err(StoreError::from)?;
        let relative = relative_path(&lease.instance);
        if relative.file_name() != Some(entry.file_name().as_os_str()) || !inactive(&lease.instance)
        {
            continue;
        }
        let scratch = lease.allocation.scratch;
        if scratch.root.path.try_exists()? && !clear(&scratch.root.path) {
            continue;
        }
        root.verify().map_err(nucleus_work::WorkError::from)?;
        let _step = custody.mutate().map_err(nucleus_work::WorkError::from)?;
        if matches!(root.path().join(relative).symlink_metadata(), Err(error) if error.kind() == ErrorKind::NotFound)
            && release(&scratch)
        {
            fs::remove_file(entry.path())?;
            nucleus_core::durability::sync_all(&fs::File::open(&leases)?)?;
        }
    }
    Ok(())
}

#[cfg(not(test))]
pub(crate) fn release_test_temp(root: &StorageDirectory, scratch: &BargeScratch) -> bool {
    let Ok(barge) = barge::Barge::open() else {
        return false;
    };
    let cli = BargeCli(root.path());
    scratch.release(&barge, || {
        cli.sweep_trash(&scratch.area_key, &scratch.volume_name, &scratch.root.path)
    })
}

#[cfg(test)]
mod tests {
    use std::{os::unix::net::UnixListener, sync::Arc};

    use nucleus_forge::GitHub;
    use serde_json::json;

    use super::*;

    #[test]
    fn nextest_passes_managed_test_temp_to_test_processes() {
        if let Some(assigned) =
            std::env::var_os("NUCLEUS_TEST_TMPDIR").filter(|path| !path.is_empty())
        {
            for variable in ["TMPDIR", "TMP", "TEMP"] {
                assert_eq!(
                    std::env::var_os(variable).as_deref(),
                    Some(assigned.as_os_str())
                );
            }
            let directory = tempfile::Builder::new()
                .prefix("s")
                .rand_bytes(4)
                .tempdir()
                .unwrap();
            let socket = directory.path().join("engine.sock");
            UnixListener::bind(&socket).expect("bind a Unix socket through assigned test temp");
        }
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

    const RAM_UUID: &str = "9714DB27-0762-4463-9903-A6FAAEE50683";
    const RAM_AREA: &str = "scratch-9714db27076244639903a6faaee50683/nucleus";

    /// A real Barge state with the fixture scratch root as the `Scratch` disk
    /// and the RAM volume Barge declares for itself, both under a short temp
    /// base so the role path can hold a Unix socket.
    fn real_barge(scratch_root: &Path) -> (tempfile::TempDir, Arc<TestOs>, barge::Barge, PathBuf) {
        let home = tempfile::Builder::new()
            .prefix("n")
            .rand_bytes(2)
            .tempdir_in(crate::tests::short_scratch_root())
            .unwrap();
        let ram = home.path().join("ram");
        fs::create_dir(&ram).unwrap();
        let disk_uuid = "a74e237f-a070-417c-b83e-ab5f4cfaf15d";
        let os = Arc::new(TestOs {
            fake: barge::FakeOs::new(),
            ram: ram.clone(),
        });
        os.fake.add_volume(&ram, Some(RAM_UUID), 1_000_000);
        os.fake.add_volume(scratch_root, Some(disk_uuid), 1_000_000);
        let barge = barge::Barge::open_with(
            home.path().join("state"),
            os.clone(),
            Arc::new(barge::ManualClock::new(1_000)),
        )
        .unwrap();
        // Barge requires a RAM volume's ownership folder, and that folder is
        // what takes the canonical RAM root past the socket budget.
        fs::write(barge.state_dir().join("volumes.json"), json!({
            "schema": "barge.volumes/1", "volumes": [
                {"name":"RAM", "uuid":RAM_UUID, "mount":ram, "root_dir":format!("barge-ram-{}", RAM_UUID.to_ascii_lowercase()), "availability":"ephemeral", "durability":"expendable", "reserve_bytes":100, "floor_bytes":0, "ram":{"size_bytes":2_000_000,"source":"tmpfs"}},
                {"name":"Scratch", "uuid":disk_uuid, "mount":scratch_root, "root_dir":"", "availability":"permanent", "durability":"expendable", "reserve_bytes":0, "floor_bytes":0}
            ]
        }).to_string()).unwrap();
        (home, os, barge, ram)
    }

    /// Bind a socket where a role's tests do: directly inside its test temp.
    fn bind_under(path: &Path) {
        let socket = path.join("engine.sock");
        UnixListener::bind(&socket)
            .unwrap_or_else(|error| panic!("bind {}: {error}", socket.display()));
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

    #[test]
    fn an_over_budget_ram_root_is_released_and_the_scratch_drive_serves_the_run() {
        let (_home, service) = crate::tests::short_fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, ram) = real_barge(root.path());
        let instance = "task-role-path-budget";
        let path = provision(
            root,
            instance,
            |disk, label| preferred_test_temp(&barge, disk, label, TestTempPlacement::Ram),
            |scratch| scratch.pin(&barge),
        )
        .unwrap();
        let run = root.path().join(relative_path(instance));
        // The role gets the canonical scratch-drive root: a real directory that
        // holds a socket, never the RAM root and never the run-scratch link.
        assert_ne!(path, run.join(TEMP_LEAF), "{}", path.display());
        assert!(!path.starts_with(&ram), "{}", path.display());
        assert!(!path.is_symlink());
        assert_eq!(path.canonicalize().unwrap(), path);
        bind_under(&path);
        assert_eq!(fs::read_link(run.join(TEMP_LEAF)).unwrap(), path);
        assert!(matches!(
            TestTemp::read(&run).unwrap(),
            Some(TestTemp::Barge(_))
        ));
        let lease = lease_of(root, instance);
        assert_eq!(lease.allocation.scratch.volume_name, "Scratch");
        assert!(!lease.allocation.local_only);
        // The over-budget RAM root was given back, not left to expire.
        assert!(
            barge
                .find_area(RAM_AREA)
                .unwrap()
                .list_without_bytes()
                .unwrap()
                .roots
                .is_empty()
        );
        assert!(logged(instance, "over the 70-byte socket budget"));
    }

    #[test]
    fn a_full_ram_volume_falls_back_to_the_scratch_drive_root() {
        let (_home, service) = crate::tests::short_fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, os, barge, ram) = real_barge(root.path());
        os.fake.set_free(&ram, 1);
        let instance = "task-role-path-full-ram";
        let path = provision(
            root,
            instance,
            |disk, label| preferred_test_temp(&barge, disk, label, TestTempPlacement::Ram),
            |scratch| scratch.pin(&barge),
        )
        .unwrap();
        let run = root.path().join(relative_path(instance));
        assert_ne!(path, run.join(TEMP_LEAF));
        assert!(!path.starts_with(&ram));
        assert_eq!(path.canonicalize().unwrap(), path);
        bind_under(&path);
        assert!(logged(instance, "reserve"));
        assert_eq!(
            lease_of(root, instance).allocation.scratch.volume_name,
            "Scratch"
        );
    }

    #[test]
    fn a_scratch_drive_project_never_allocates_on_ram() {
        let (_home, service) = crate::tests::short_fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, os, barge, ram) = real_barge(root.path());
        // RAM has no room at all, so any attempt to allocate there would fail
        // and log its reserve refusal.
        os.fake.set_free(&ram, 1);
        let instance = "task-real-barge-scratch";
        let path = provision(
            root,
            instance,
            |disk, label| preferred_test_temp(&barge, disk, label, TestTempPlacement::Scratch),
            |scratch| scratch.pin(&barge),
        )
        .unwrap();
        let run = root.path().join(relative_path(instance));
        assert!(!path.is_symlink());
        assert_eq!(path.canonicalize().unwrap(), path);
        assert!(!path.starts_with(&ram));
        assert_ne!(path, run.join(TEMP_LEAF), "the role path is the Barge root");
        bind_under(&path);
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
        let (_home, service) = crate::tests::short_fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, ram) = real_barge(root.path());
        let instance = "task-real-barge-resumed";
        let recorded = provision(
            root,
            instance,
            |disk, label| preferred_test_temp(&barge, disk, label, TestTempPlacement::Ram),
            |scratch| scratch.pin(&barge),
        )
        .unwrap();
        assert!(!recorded.starts_with(&ram));
        let resumed = provision(
            root,
            instance,
            |_, _| panic!("a recorded test temp is never allocated again"),
            |scratch| scratch.pin(&barge),
        )
        .unwrap();
        assert_eq!(resumed, recorded);
        assert!(matches!(
            TestTemp::read(&root.path().join(relative_path(instance))).unwrap(),
            Some(TestTemp::Barge(scratch)) if scratch.volume_name == "Scratch"
        ));
    }

    #[test]
    fn a_lost_ram_root_is_restored_in_place_for_the_running_role() {
        // A run recorded before the budget rule: its receipt names a RAM root.
        let (_home, service) = crate::tests::short_fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, _os, barge, _ram) = real_barge(root.path());
        // The RAM area exists on this volume, as it would for any earlier run.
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
            }
            .release(&barge, || false)
        );
        let space = tempfile::Builder::new()
            .prefix("n")
            .rand_bytes(2)
            .tempdir_in(crate::tests::short_scratch_root())
            .unwrap();
        let target = space.path().join("root");
        fs::create_dir(&target).unwrap();
        let instance = "task-role-path-restored";
        let role = provision(
            root,
            instance,
            |_, _| {
                Ok(Allocation {
                    scratch: BargeScratch {
                        area_key: RAM_AREA.into(),
                        volume_name: RAM.into(),
                        root: BargeRoot {
                            id: "5316a81b47c37f21".into(),
                            path: target.clone(),
                        },
                    },
                    local_only: false,
                    fallback_reason: None,
                })
            },
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(role, target);
        let run = root.path().join(relative_path(instance));
        let link = run.join(TEMP_LEAF);
        assert_eq!(fs::read_link(&link).unwrap(), role);
        let custody = nucleus_work::Custody::default();

        // The RAM volume came back empty: the root is gone and the live run's
        // recorded path is recreated where it was.
        fs::remove_dir_all(&role).unwrap();
        assert!(!link.try_exists().unwrap());
        recover_test_temp(root, instance, &run, &custody, |_| true).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), role);
        assert!(role.is_dir() && !role.is_symlink());
        assert_eq!(role.canonicalize().unwrap(), role);
        bind_under(&role);
        assert!(matches!(
            TestTemp::read(&run).unwrap(),
            Some(TestTemp::Barge(_))
        ));
        assert!(logged(instance, "restored in place"));

        // The restored directory is Nucleus's, not a Barge root, so releasing
        // it removes the directory and clears the lease.
        let lease = root.path().join(LEASES).join(run.file_name().unwrap());
        fs::remove_dir_all(&run).unwrap();
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| true,
            |scratch| {
                assert_eq!(scratch.root.path, role);
                scratch.release(&barge, || false)
            },
        )
        .unwrap();
        assert!(!lease.exists());
        assert!(!role.exists());
    }

    #[test]
    fn a_lost_ram_root_without_its_volume_becomes_run_scratch() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let instance = "task-fixture-run-1";
        let ram = tempfile::tempdir().unwrap();
        let target = ram.path().join("ram-fixture");
        fs::create_dir(&target).unwrap();
        let checkout_temp = provision(
            root,
            instance,
            |_, _| {
                Ok(Allocation {
                    scratch: BargeScratch {
                        area_key: RAM_AREA.into(),
                        volume_name: RAM.into(),
                        root: BargeRoot {
                            id: "5316a81b47c37f21".into(),
                            path: target.clone(),
                        },
                    },
                    local_only: false,
                    fallback_reason: None,
                })
            },
            |_| Ok(()),
        )
        .unwrap();
        // The role path is the RAM root; the run directory keeps the symlink.
        let run = root.path().join(relative_path(instance));
        let link = run.join(TEMP_LEAF);
        assert_eq!(checkout_temp, target);
        assert_eq!(fs::read_link(&link).unwrap(), target);
        let custody = nucleus_work::Custody::default();
        collect_released_test_temp(
            root,
            &custody,
            |_| true,
            |_| true,
            |_| panic!("run scratch is retained"),
        )
        .unwrap();

        // Without its volume the recorded path cannot be recreated, so the run
        // scratch directory serves the next launch.
        fs::remove_dir(&target).unwrap();
        recover_test_temp(root, instance, &run, &custody, |_| false).unwrap();
        assert!(link.is_dir() && !link.is_symlink());
        assert!(matches!(
            TestTemp::read(&run).unwrap(),
            Some(TestTemp::Local)
        ));

        let lease = root.path().join(LEASES).join(run.file_name().unwrap());
        fs::remove_dir_all(run).unwrap();
        fs::create_dir(&target).unwrap();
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
}
