//! The test directory receipt lives beside the run's durable scratch claim.

use std::{
    ffi::OsStr,
    fs,
    io::ErrorKind,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    time::Duration,
};

use nucleus_store::{StorageDirectory, StoreError};
use serde::{Deserialize, Serialize};

#[cfg(not(test))]
use super::barge_cli::BargeCli;
use super::{allocate, relative_path, write_owned};
use crate::ServiceError;

const RECEIPT: &str = ".nucleus-test-temp.json";
const LEASES: &str = "test-temp-leases";
const TEMP_LEAF: &str = "tmp";
const RAM: &str = "RAM";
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
            .and_then(|area| area.pin(&self.root.id, "Nucleus test temp"))
            .map_err(|error| error.to_string())
    }

    fn release(&self, barge: &barge::Barge, sweep_trash: impl FnOnce() -> bool) -> bool {
        if !self.area_key.starts_with("scratch-") || !self.area_key.ends_with("/nucleus") {
            return false;
        }
        let area = match barge.find_area(&self.area_key) {
            Ok(area) => area,
            Err(error) if error.kind() == barge::ErrorKind::NotFound => {
                return !has_trash_entry(&self.root.path) || sweep_trash();
            }
            Err(_) => return false,
        };
        let Ok(listing) = area.list_without_bytes() else {
            return false;
        };
        let Some(listed) = listing.get(&self.root.id) else {
            return !has_trash_entry(&self.root.path) || sweep_trash();
        };
        if listed.path != self.root.path {
            return matches!(
                self.root.path.symlink_metadata(),
                Err(error) if error.kind() == ErrorKind::NotFound
            ) && (!has_trash_entry(&self.root.path) || sweep_trash());
        }
        if listed.pinned
            && let Err(error) = area.unpin(&self.root.id)
            && error.kind() != barge::ErrorKind::NotFound
        {
            return false;
        }
        match area.evict(&self.root.id) {
            Ok(eviction) => {
                eviction.deleted
                    && eviction.area == self.area_key
                    && eviction.id == self.root.id
                    && eviction.path == self.root.path
            }
            Err(error) if error.kind() == barge::ErrorKind::NotFound => {
                !has_trash_entry(&self.root.path) || sweep_trash()
            }
            Err(_) => false,
        }
    }
}

fn matches_trash_name(entry: &OsStr, folder: &OsStr) -> bool {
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

fn preferred_test_temp(
    barge: &barge::Barge,
    scratch_root: &Path,
    label: &str,
) -> Result<Allocation, String> {
    let volumes = barge.volumes().map_err(|error| error.to_string())?;
    let ram = volumes
        .iter()
        .find(|volume| volume.name() == RAM && volume.spec().ram.is_some())
        .ok_or_else(|| "no RAM volume declared".to_owned())?;
    let fallback = volumes
        .iter()
        .filter(|volume| {
            let spec = volume.spec();
            spec.ram.is_none()
                && spec.mount != Path::new("/")
                && scratch_root.starts_with(&spec.mount)
        })
        .max_by_key(|volume| volume.spec().mount.components().count());
    // Barge's ordered API drops earlier errors on success. Request each
    // candidate once so the local fallback retains the RAM failure reason.
    let (area, root, ram_error) =
        match barge.scratch_preferred(&[RAM], "nucleus", label, ORPHAN_TTL) {
            Ok((area, root)) => (area, root, None),
            Err(error) => {
                if matches!(
                    error.kind(),
                    barge::ErrorKind::Usage | barge::ErrorKind::UnknownState
                ) {
                    return Err(error.to_string());
                }
                let reason = error.to_string();
                let Some(fallback) = fallback else {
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
    let reason = if let Some(error) = ram_error {
        Some(error)
    } else if !path.starts_with(&ram.spec().mount)
        || !path.is_absolute()
        || !path
            .canonicalize()
            .is_ok_and(|canonical| canonical == *path)
        || !path.is_dir()
        || fs::set_permissions(path, fs::Permissions::from_mode(0o700)).is_err()
    {
        Some("RAM path check failed".to_owned())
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
        local_only: reason.is_some(),
        fallback_reason: reason,
    })
}

fn provision(
    root: &StorageDirectory,
    instance: &str,
    run: &Path,
    select: impl FnOnce(&Path, &str) -> Result<Allocation, String>,
    pin: impl FnOnce(&BargeScratch) -> Result<(), String>,
) -> Result<PathBuf, ServiceError> {
    let relative = relative_path(instance);
    allocate(root, instance, run)?;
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
                    Ok(()) => temp = TestTemp::Barge(allocated.allocation.scratch),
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

fn record(path: &Path, value: &impl Serialize) -> Result<(), ServiceError> {
    let directory = path.parent().ok_or(ServiceError::Ticket)?;
    let bytes = serde_json::to_vec(value).map_err(StoreError::from)?;
    write_owned(directory, path, &bytes, 0o600)?;
    nucleus_core::durability::sync_all(&fs::File::open(directory)?)?;
    Ok(())
}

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
        TestTemp::Local => ensure_local_temp_dir(root, relative, run, &path)?,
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
                ensure_local_temp_dir(root, relative, run, &path)?;
                record(&run.join(RECEIPT), &TestTemp::Local)?;
                log_fallback(instance, "RAM path check failed during recovery");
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
        }
    }
    Ok(path)
}

pub(crate) fn recover_test_temp(
    root: &StorageDirectory,
    instance: &str,
    directory: &Path,
    custody: &nucleus_work::Custody,
) -> Result<(), ServiceError> {
    let relative = relative_path(instance);
    if directory.is_dir()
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
    run_dir: &Path,
) -> Result<PathBuf, ServiceError> {
    provision(
        root,
        instance,
        run_dir,
        |scratch_root, label| {
            if cfg!(test) {
                return Err("Barge disabled in service fixtures".into());
            }
            let barge = barge::Barge::open().map_err(|error| error.to_string())?;
            preferred_test_temp(&barge, scratch_root, label)
        },
        |scratch| {
            let barge = barge::Barge::open().map_err(|error| error.to_string())?;
            scratch.pin(&barge)
        },
    )
}

/// Reconcile test temp leases for inactive runs without waiting for run scratch
/// reclaim. A failed release stays pending so the next sweep retries it.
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
        if release(&scratch) {
            fs::remove_file(entry.path())?;
            nucleus_core::durability::sync_all(&fs::File::open(&leases)?)?;
        }
    }
    Ok(())
}

pub(crate) fn release_test_temp_with(
    root: &StorageDirectory,
    scratch: &BargeScratch,
    barge: Option<&barge::Barge>,
) -> bool {
    let opened;
    let barge = match barge {
        Some(barge) => barge,
        None if cfg!(test) => return false,
        None => {
            let Ok(barge) = barge::Barge::open() else {
                return false;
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
    scratch.release(barge, sweep_trash)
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

    struct TestBargeFixture {
        _temp: tempfile::TempDir,
        ram: PathBuf,
        ram_uuid: &'static str,
        os: std::sync::Arc<TestOs>,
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
            os,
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
            |disk, label| preferred_test_temp(barge, disk, label),
            |scratch| scratch.pin(barge),
        )
        .unwrap();
        let key = relative_path(instance).file_name().unwrap().to_owned();
        let lease: Lease =
            serde_json::from_slice(&fs::read(root.path().join(LEASES).join(&key)).unwrap())
                .unwrap();
        (run_scratch, temp, key, lease.allocation.scratch)
    }

    #[test]
    fn real_barge_registry_selects_ram_and_logs_disk_fallback() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let fixture = open_test_barge(root.path(), 1_000_000);
        let first = "task-real-barge-ram";
        let first_run = root.path().join(relative_path(first));
        let path = provision(
            root,
            first,
            &first_run,
            |disk, label| preferred_test_temp(&fixture.barge, disk, label),
            |scratch| scratch.pin(&fixture.barge),
        )
        .unwrap();
        assert!(path.is_symlink());
        assert!(path.canonicalize().unwrap().starts_with(&fixture.ram));
        let first_label = relative_path(first).file_name().unwrap().to_owned();
        let first_lease: Lease =
            serde_json::from_slice(&fs::read(root.path().join(LEASES).join(&first_label)).unwrap())
                .unwrap();
        let pin_file = first_lease
            .allocation
            .scratch
            .root
            .path
            .parent()
            .unwrap()
            .join(".barge/pins")
            .join(format!("{}.json", first_lease.allocation.scratch.root.id));
        let pin_json: serde_json::Value =
            serde_json::from_slice(&fs::read(pin_file).unwrap()).unwrap();
        assert_eq!(pin_json["reason"], "Nucleus test temp");
        fixture.os.fake.set_free(&fixture.ram, 1);
        let second = "task-real-barge-fallback";
        let second_run = root.path().join(relative_path(second));
        let path = provision(
            root,
            second,
            &second_run,
            |disk, label| preferred_test_temp(&fixture.barge, disk, label),
            |scratch| scratch.pin(&fixture.barge),
        )
        .unwrap();
        assert!(path.is_dir() && !path.is_symlink());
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
        assert!(lease.allocation.scratch.release(&fixture.barge, || false));
    }

    #[test]
    fn a_lost_ram_root_recovers_the_same_path_and_released_scratch_retries_cleanup() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let instance = "task-fixture-run-1";
        let ram = tempfile::tempdir().unwrap();
        let target = ram.path().join("ram-fixture");
        fs::create_dir(&target).unwrap();
        let run_dir = root.path().join(relative_path(instance));
        let checkout_temp = provision(
            root,
            instance,
            &run_dir,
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
        let run = checkout_temp.parent().unwrap();
        let custody = nucleus_work::Custody::default();
        collect_released_test_temp(
            root,
            &custody,
            |_| false,
            |_| true,
            |_| panic!("active run test temp must stay untouched"),
        )
        .unwrap();

        fs::remove_dir(&target).unwrap();
        recover_test_temp(root, instance, run, &custody).unwrap();
        assert!(checkout_temp.is_dir() && !checkout_temp.is_symlink());
        assert!(matches!(
            TestTemp::read(run).unwrap(),
            Some(TestTemp::Local)
        ));

        let lease = root.path().join(LEASES).join(run.file_name().unwrap());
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
        assert!(
            run.is_dir(),
            "run scratch remains retained after test temp release"
        );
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
                },
                local_only: false,
                fallback_reason: None,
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
                },
                local_only: false,
                fallback_reason: None,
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
}
