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
            return matches!(self.root.path.symlink_metadata(), Err(error) if error.kind() == ErrorKind::NotFound)
                && sweep_trash();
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
    // A project on the scratch drive skips RAM entirely, so a placed root is
    // not a RAM failure and the log carries the placement reason instead.
    let (volume, mount, placement_reason) = if placement == TestTempPlacement::Scratch {
        let disk = disk().ok_or_else(|| "no scratch drive volume declared".to_owned())?;
        (
            disk.name().to_owned(),
            disk.spec().mount.clone(),
            Some(SCRATCH_DRIVE.to_owned()),
        )
    } else {
        let ram = volumes
            .iter()
            .find(|volume| volume.name() == RAM && volume.spec().ram.is_some())
            .ok_or_else(|| "no RAM volume declared".to_owned())?;
        (RAM.to_owned(), ram.spec().mount.clone(), None)
    };
    // Barge's ordered API drops earlier errors on success. Request each
    // candidate once so the local fallback retains the RAM failure reason.
    let (area, root, ram_error) =
        match barge.scratch_preferred(&[&volume], "nucleus", label, ORPHAN_TTL) {
            Ok((area, root)) => (area, root, None),
            Err(error) if placement == TestTempPlacement::Scratch => {
                return Err(format!("{SCRATCH_DRIVE}: {error}"));
            }
            Err(error) => {
                if matches!(
                    error.kind(),
                    barge::ErrorKind::Usage | barge::ErrorKind::UnknownState
                ) {
                    return Err(error.to_string());
                }
                let reason = error.to_string();
                let Some(fallback) = disk() else {
                    return Err(reason);
                };
                let (area, root) = barge
                    .scratch_preferred(&[fallback.name()], "nucleus", label, ORPHAN_TTL)
                    .map_err(|error| format!("{reason}; fallback: {error}"))?;
                (area, root, Some(reason))
            }
        };
    let volume_name = area.area().volume().name().to_owned();
    let path = &root.path;
    let failure = if let Some(error) = ram_error {
        Some(error)
    } else if !path.starts_with(&mount)
        || !path.is_absolute()
        || !path
            .canonicalize()
            .is_ok_and(|canonical| canonical == *path)
        || !path.is_dir()
        || fs::set_permissions(path, fs::Permissions::from_mode(0o700)).is_err()
    {
        Some("test temp path check failed".to_owned())
    } else {
        None
    };
    Ok(Allocation {
        scratch: BargeScratch {
            area_key: area.area().key().label(),
            volume_name,
            root: BargeRoot {
                id: root.id,
                path: root.path,
            },
        },
        local_only: failure.is_some(),
        fallback_reason: failure.or(placement_reason),
    })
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
            if !target.try_exists()?
                || path
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_dir())
            {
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
                log_fallback(instance, "test temp path check failed during recovery");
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

pub(crate) fn recover_test_temp(
    root: &StorageDirectory,
    instance: &str,
    directory: &Path,
    custody: &nucleus_work::Custody,
) -> Result<(), ServiceError> {
    let relative = relative_path(instance);
    if root.path().join(&relative) == directory
        && let Some(TestTemp::Barge(scratch)) = TestTemp::read(directory)?
        && !directory.join(TEMP_LEAF).try_exists()?
    {
        root.verify().map_err(nucleus_work::WorkError::from)?;
        let _step = custody.mutate().map_err(nucleus_work::WorkError::from)?;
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
    use std::os::unix::net::UnixListener;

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

    /// A real Barge state with the fixture scratch root registered as the
    /// `Scratch` disk and a separate RAM mount.
    fn real_barge(
        scratch_root: &Path,
    ) -> (
        tempfile::TempDir,
        std::sync::Arc<TestOs>,
        barge::Barge,
        PathBuf,
    ) {
        use std::sync::Arc;
        let fixture = tempfile::tempdir().unwrap();
        let ram = fixture.path().canonicalize().unwrap().join("ram");
        fs::create_dir(&ram).unwrap();
        let uuid = "9714DB27-0762-4463-9903-A6FAAEE50683";
        let disk_uuid = "a74e237f-a070-417c-b83e-ab5f4cfaf15d";
        let os = Arc::new(TestOs {
            fake: barge::FakeOs::new(),
            ram: ram.clone(),
        });
        os.fake.add_volume(&ram, Some(uuid), 1_000_000);
        os.fake.add_volume(scratch_root, Some(disk_uuid), 1_000_000);
        let barge = barge::Barge::open_with(
            fixture.path().join("state"),
            os.clone(),
            Arc::new(barge::ManualClock::new(1_000)),
        )
        .unwrap();
        fs::write(barge.state_dir().join("volumes.json"), json!({
            "schema": "barge.volumes/1", "volumes": [
                {"name":"RAM", "uuid":uuid, "mount":ram, "root_dir":format!("barge-ram-{}", uuid.to_ascii_lowercase()), "availability":"ephemeral", "durability":"expendable", "reserve_bytes":100, "floor_bytes":0, "ram":{"size_bytes":2_000_000,"source":"tmpfs"}},
                {"name":"Scratch", "uuid":disk_uuid, "mount":scratch_root, "root_dir":"", "availability":"permanent", "durability":"expendable", "reserve_bytes":0, "floor_bytes":0}
            ]
        }).to_string()).unwrap();
        (fixture, os, barge, ram)
    }

    #[test]
    fn real_barge_registry_selects_ram_and_logs_disk_fallback() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let (_fixture, os, barge, ram) = real_barge(root.path());
        let first = "task-real-barge-ram";
        let path = provision(
            root,
            first,
            |disk, label| preferred_test_temp(&barge, disk, label, TestTempPlacement::Ram),
            |scratch| scratch.pin(&barge),
        )
        .unwrap();
        // The role reaches the real RAM root, and the run-scratch symlink stays
        // for the engine's recovery only.
        assert!(!path.is_symlink());
        assert_eq!(path.canonicalize().unwrap(), path);
        assert!(path.starts_with(&ram));
        assert_eq!(
            fs::read_link(root.path().join(relative_path(first)).join(TEMP_LEAF)).unwrap(),
            path
        );
        os.fake.set_free(&ram, 1);
        let second = "task-real-barge-fallback";
        let path = provision(
            root,
            second,
            |disk, label| preferred_test_temp(&barge, disk, label, TestTempPlacement::Ram),
            |scratch| scratch.pin(&barge),
        )
        .unwrap();
        assert!(path.is_dir() && !path.is_symlink());
        assert_eq!(
            path,
            root.path().join(relative_path(second)).join(TEMP_LEAF)
        );
        let lines = crate::diagnostics::TEST_LINES.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains(second) && line.contains("reserve")),
            "{lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains(first) && line.contains("test temp fallback"))
        );
        drop(lines);
        let label = relative_path(second).file_name().unwrap().to_owned();
        let lease: Lease =
            serde_json::from_slice(&fs::read(root.path().join(LEASES).join(label)).unwrap())
                .unwrap();
        assert_eq!(lease.allocation.scratch.volume_name, "Scratch");
        assert!(lease.allocation.scratch.release(&barge, || false));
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
            |disk, label| preferred_test_temp(&barge, disk, label, TestTempPlacement::Scratch),
            |scratch| scratch.pin(&barge),
        )
        .unwrap();
        assert!(!path.is_symlink());
        assert_eq!(path.canonicalize().unwrap(), path);
        assert!(!path.starts_with(&ram));
        assert!(path.starts_with(root.path()));
        assert_eq!(
            fs::read_link(root.path().join(relative_path(instance)).join(TEMP_LEAF)).unwrap(),
            path
        );
        let lines = crate::diagnostics::TEST_LINES.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains(instance) && line.contains(SCRATCH_DRIVE)),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("reserve")),
            "{lines:?}"
        );
        drop(lines);
        let label = relative_path(instance).file_name().unwrap().to_owned();
        let lease: Lease =
            serde_json::from_slice(&fs::read(root.path().join(LEASES).join(label)).unwrap())
                .unwrap();
        assert_eq!(lease.allocation.scratch.volume_name, "Scratch");
        assert!(matches!(
            TestTemp::read(&root.path().join(relative_path(instance))).unwrap(),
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
            |disk, label| preferred_test_temp(&barge, disk, label, TestTempPlacement::Ram),
            |scratch| scratch.pin(&barge),
        )
        .unwrap();
        assert!(recorded.starts_with(&ram));
        let resumed = provision(
            root,
            instance,
            |_, _| panic!("a recorded test temp is never allocated again"),
            |scratch| scratch.pin(&barge),
        )
        .unwrap();
        assert_eq!(resumed, recorded);
    }

    #[test]
    fn a_lost_ram_root_recovers_the_same_path_and_released_scratch_retries_cleanup() {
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
                        area_key: "scratch-9714db27076244639903a6faaee50683/nucleus".into(),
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

        fs::remove_dir(&target).unwrap();
        recover_test_temp(root, instance, &run, &custody).unwrap();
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
