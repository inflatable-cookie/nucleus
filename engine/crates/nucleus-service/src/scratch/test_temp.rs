//! The test directory receipt lives beside the run's durable scratch claim.

use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
};

use nucleus_store::{StorageDirectory, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::barge_cli::{BargeCli, decode_reply};
use super::{allocate, relative_path, write_owned};
use crate::ServiceError;

const RECEIPT: &str = ".nucleus-test-temp.json";
const LEASES: &str = "test-temp-leases";
const TEMP_LEAF: &str = "tmp";
const RAM: &str = "RAM";
// Barge can sweep an allocation left unrecorded by a crash. A recorded lease
// is pinned before any role can use it.
const ORPHAN_TTL_SECONDS: &str = "604800";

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
}

impl BargeScratch {
    fn pin(&self, cli: &BargeCli<'_>) -> bool {
        cli.data::<Value>(
            "barge.root-action/1",
            &[
                "root",
                "pin",
                &self.area_key,
                &self.root.id,
                "--reason",
                "Nucleus run scratch",
            ],
        )
        .is_some()
    }

    fn release(
        &self,
        mut call: impl FnMut(&[&str]) -> Option<Vec<u8>>,
        sweep_trash: impl FnOnce() -> bool,
    ) -> bool {
        #[derive(Deserialize)]
        struct Listing {
            roots: Vec<ListedRoot>,
        }
        #[derive(Deserialize)]
        struct ListedRoot {
            #[serde(flatten)]
            root: BargeRoot,
            pinned: bool,
        }
        #[derive(Deserialize)]
        struct EvictionReply {
            eviction: Eviction,
        }
        #[derive(Deserialize)]
        struct Eviction {
            area: String,
            #[serde(flatten)]
            root: BargeRoot,
            deleted: bool,
        }
        if !self.area_key.starts_with("scratch-") || !self.area_key.ends_with("/nucleus") {
            return false;
        }
        let Some(listing) = call(&["root", "list", &self.area_key])
            .and_then(|bytes| decode_reply::<Listing>("barge.roots/1", &bytes))
        else {
            return false;
        };
        let Some(listed) = listing
            .roots
            .iter()
            .find(|entry| entry.root.id == self.root.id)
        else {
            // A failed or interrupted eviction can rename the root before it
            // reports an outcome. The lease stays pending until Barge clears
            // the area's trash, including claims left by interrupted sweeps.
            return matches!(self.root.path.symlink_metadata(), Err(error) if error.kind() == ErrorKind::NotFound)
                && sweep_trash();
        };
        if listed.root.path != self.root.path {
            return false;
        }
        if listed.pinned
            && call(&["root", "unpin", &self.area_key, &self.root.id])
                .and_then(|bytes| decode_reply::<Value>("barge.root-action/1", &bytes))
                .is_none()
        {
            return false;
        }
        call(&["root", "evict", &self.area_key, &self.root.id])
            .and_then(|bytes| decode_reply::<EvictionReply>("barge.root-evicted/1", &bytes))
            .is_some_and(|reply| {
                let eviction = reply.eviction;
                eviction.deleted
                    && eviction.area == self.area_key
                    && eviction.root.id == self.root.id
                    && eviction.root.path == self.root.path
            })
    }
}

#[derive(Deserialize)]
struct VolumeList {
    volumes: Vec<Volume>,
}

#[derive(Deserialize)]
struct Volume {
    name: String,
    mount: PathBuf,
    #[serde(default)]
    ram: Option<serde::de::IgnoredAny>,
}

fn preferred_test_temp(
    volumes: &VolumeList,
    scratch_root: &Path,
    label: &str,
    create: impl FnOnce(&[&str]) -> Option<BargeScratch>,
) -> Option<Allocation> {
    let ram = volumes
        .volumes
        .iter()
        .find(|volume| volume.name == RAM && volume.ram.is_some())?;
    let mut args = vec![
        "scratch",
        "new",
        "--volume",
        RAM,
        "--project",
        "nucleus",
        "--label",
        label,
        "--ttl",
        ORPHAN_TTL_SECONDS,
    ];
    if let Some(fallback) = volumes
        .volumes
        .iter()
        .filter(|volume| {
            volume.ram.is_none()
                && volume.mount != Path::new("/")
                && scratch_root.starts_with(&volume.mount)
        })
        .max_by_key(|volume| volume.mount.components().count())
    {
        args.extend(["--fallback", &fallback.name]);
    }
    let scratch = create(&args)?;
    let path = &scratch.root.path;
    let use_ram = scratch.volume_name == RAM
        && path.starts_with(&ram.mount)
        && path.is_absolute()
        && path
            .canonicalize()
            .is_ok_and(|canonical| canonical == *path)
        && path.is_dir()
        && fs::set_permissions(path, fs::Permissions::from_mode(0o700)).is_ok();
    // Keep unused allocations unpinned and journal them too, so an eviction
    // that leaves trash is recoverable even when the run uses local temp.
    Some(Allocation {
        scratch,
        local_only: !use_ram,
    })
}

fn provision(
    root: &StorageDirectory,
    instance: &str,
    select: impl FnOnce(&Path, &str) -> Option<Allocation>,
    pin: impl FnOnce(&BargeScratch) -> bool,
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
        let allocated = match fs::read(&lease) {
            Ok(bytes) => {
                let pending: Lease = serde_json::from_slice(&bytes).map_err(StoreError::from)?;
                if pending.instance != instance {
                    return Err(ServiceError::Ticket);
                }
                Some(pending)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                select(root.path(), label).map(|allocation| Lease {
                    instance: instance.to_owned(),
                    allocation,
                })
            }
            Err(error) => return Err(error.into()),
        };
        let mut temp = TestTemp::Local;
        if let Some(allocated) = allocated {
            root.ensure_child(Path::new(LEASES))?;
            record(&lease, &allocated)?;
            nucleus_core::durability::sync_all(&fs::File::open(root.path())?)?;
            if !allocated.allocation.local_only && pin(&allocated.allocation.scratch) {
                temp = TestTemp::Barge(allocated.allocation.scratch);
            }
        }
        record(&run.join(RECEIPT), &temp)?;
        temp
    };
    materialize(root, &relative, &run, temp)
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
    relative: &Path,
    run: &Path,
    temp: TestTemp,
) -> Result<PathBuf, ServiceError> {
    let path = run.join(TEMP_LEAF);
    match temp {
        TestTemp::Local => root.ensure_child(&relative.join(TEMP_LEAF))?,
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
    if root.path().join(&relative) == directory
        && let Some(TestTemp::Barge(scratch)) = TestTemp::read(directory)?
        && !directory.join(TEMP_LEAF).try_exists()?
    {
        root.verify().map_err(nucleus_work::WorkError::from)?;
        let _step = custody.mutate().map_err(nucleus_work::WorkError::from)?;
        materialize(root, &relative, directory, TestTemp::Barge(scratch))?;
    }
    Ok(())
}

pub(crate) fn prepare_test_temp(
    root: &StorageDirectory,
    instance: &str,
) -> Result<PathBuf, ServiceError> {
    let cli = BargeCli(root.path());
    provision(
        root,
        instance,
        |scratch_root, label| {
            // Service fixtures must never allocate from the operator's Barge registry.
            if cfg!(test) {
                return None;
            }
            let volumes = cli.data("barge.volume-list/1", &["volume", "list"])?;
            preferred_test_temp(&volumes, scratch_root, label, |args| {
                cli.data("barge.scratch/1", args)
            })
        },
        |scratch| scratch.pin(&cli),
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
    let cli = BargeCli(root.path());
    scratch.release(
        |args| cli.call(args),
        || cli.sweep_trash(&scratch.area_key, &scratch.volume_name, &scratch.root.path),
    )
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

    const OWNERSHIP: &str = "barge-ram-9714db27-0762-4463-9903-a6faaee50683";

    fn fixture_volumes(ram_mount: &Path, disk_mount: &Path) -> VolumeList {
        let volumes = json!({
            "schema": "barge.volume-list/1",
            "data": {"volumes": [
                {
                    "name": "RAM", "mount": ram_mount,
                    "uuid": "9714db27-0762-4463-9903-a6faaee50683", "root_dir": OWNERSHIP,
                    "ram": {"size_bytes": 2_147_483_648_u64, "source": "managed"},
                    "availability": "ephemeral", "durability": "expendable",
                    "reserve_bytes": 536_870_912, "floor_bytes": 0,
                    "state": {"state": "absent"}, "free_bytes": null, "areas": [],
                },
                {
                    "name": "Scratch", "mount": disk_mount,
                    "uuid": "a74e237f-a070-417c-b83e-ab5f4cfaf15d", "root_dir": "",
                    "availability": "permanent", "durability": "expendable",
                    "reserve_bytes": 0, "floor_bytes": 0,
                    "state": {"state": "present"}, "free_bytes": 2_147_483_648_u64, "areas": [],
                },
            ]},
        });
        decode_reply("barge.volume-list/1", &volumes.to_string().into_bytes())
            .expect("Barge volume list")
    }

    #[test]
    fn preferred_scratch_reply_binds_ram_or_a_child_of_run_scratch() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let ram = tempfile::tempdir().unwrap();
        let ram_mount = ram.path().canonicalize().unwrap().join(OWNERSHIP);
        let inventory = fixture_volumes(&ram_mount, root.path());
        for (instance, volume, mount, area, relative) in [
            (
                "task-fixture-run-1",
                "RAM",
                ram_mount.as_path(),
                "scratch-9714db27076244639903a6faaee50683/nucleus",
                "scratch/nucleus",
            ),
            (
                "task-fixture-run-2",
                "Scratch",
                root.path(),
                "scratch-a74e237fa070417cb83eab5f4cfaf15d/nucleus",
                "scratch/.preferred/nucleus",
            ),
        ] {
            let run_relative = relative_path(instance);
            let label = run_relative.file_name().unwrap().to_str().unwrap();
            let id = "5316a81b47c37f21";
            let folder = format!("{label}-{id}");
            let base = if volume == "RAM" {
                mount.join(OWNERSHIP)
            } else {
                mount.to_owned()
            };
            let path = base.join(relative).join(&folder);
            fs::create_dir_all(&path).unwrap();
            let reply = json!({
                "schema": "barge.scratch/1",
                "data": {
                    "area_key": area, "volume_name": volume,
                    "root": {"id": id, "label": label, "folder": folder, "path": path,
                        "created_unix_ms": 1_700_000_000_000_u64,
                        "expires_unix_ms": 1_700_604_800_000_u64},
                },
            });
            let lease = root.path().join(LEASES).join(label);
            let mut pinned = false;
            let temporary = provision(
                root,
                instance,
                |root, label| {
                    preferred_test_temp(&inventory, root, label, |args| {
                        assert_eq!(&args[..4], ["scratch", "new", "--volume", "RAM"]);
                        assert!(args.ends_with(&["--fallback", "Scratch"]));
                        decode_reply("barge.scratch/1", &reply.to_string().into_bytes())
                    })
                },
                |_| {
                    assert!(lease.is_file());
                    pinned = true;
                    true
                },
            )
            .unwrap();

            assert_eq!(temporary, root.path().join(run_relative).join("tmp"));
            assert!(lease.is_file());
            if volume == "RAM" {
                assert_eq!(fs::read_link(&temporary).unwrap(), path);
                assert_eq!(temporary.canonicalize().unwrap(), path);
                assert!(pinned);
            } else {
                assert!(!temporary.is_symlink());
                assert!(!pinned);
            }
            assert!(temporary.is_dir());
            assert_eq!(
                provision(
                    root,
                    instance,
                    |_, _| panic!("the recorded directory must be reused"),
                    |_| panic!("the recorded allocation must already be pinned")
                )
                .unwrap(),
                temporary
            );
        }
    }

    #[test]
    fn hung_provider_allocation_falls_back_within_the_run() {
        use std::{process::Command, time::Duration};

        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let inventory = fixture_volumes(Path::new("/fixture/ram"), root.path());
        let instance = "task-fixture-run-1";
        let path = provision(
            root,
            instance,
            |disk, label| {
                preferred_test_temp(&inventory, disk, label, |_| {
                    let mut command = Command::new("/bin/sh");
                    command.args(["-c", "sleep 60 & wait"]);
                    let error = super::super::barge_cli::output(
                        &mut command,
                        disk,
                        Duration::from_millis(25),
                    )
                    .expect_err("the hung provider must terminate");
                    assert_eq!(error.kind(), ErrorKind::TimedOut);
                    None
                })
            },
            |_| panic!("disk fallback requires no pin"),
        )
        .unwrap();
        assert_eq!(
            path,
            root.path().join(relative_path(instance)).join(TEMP_LEAF)
        );
        assert!(path.is_dir() && !path.is_symlink());
    }

    fn root_listing(original: &Path, area: &str, id: &str, label: &str) -> Vec<u8> {
        let roots = if original.is_dir() {
            vec![json!({
                "id": id, "label": label, "path": original,
                "created_unix_ms": 1, "last_used_unix_ms": 1, "expires_unix_ms": 604_800_001,
                "held": false, "pinned": false, "bytes": 0,
                "bytes_approximate": false, "on_volume": true,
            })]
        } else {
            Vec::new()
        };
        json!({
            "schema": "barge.roots/1",
            "data": {"area_key": area, "bytes_included": false, "roots": roots, "stragglers": []},
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn eviction_retained_in_trash_keeps_the_lease_even_without_a_reply() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let custody = nucleus_work::Custody::default();
        let area = "scratch-9714db27076244639903a6faaee50683/nucleus";
        let id = "5316a81b47c37f21";
        for (instance, reply_arrived) in
            [("task-fixture-run-1", true), ("task-fixture-run-2", false)]
        {
            let relative = relative_path(instance);
            let label = relative.file_name().unwrap().to_str().unwrap();
            let provider = tempfile::tempdir().unwrap();
            let folder = format!("{label}-{id}");
            let target = provider.path().join(&folder);
            let trash = provider.path().join(".trash").join(folder);
            fs::create_dir(trash.parent().unwrap()).unwrap();
            fs::create_dir(&target).unwrap();
            fs::write(target.join("payload"), "fixture").unwrap();
            provision(
                root,
                instance,
                |_, _| {
                    Some(Allocation {
                        scratch: BargeScratch {
                            area_key: area.into(),
                            volume_name: RAM.into(),
                            root: BargeRoot {
                                id: id.into(),
                                path: target.clone(),
                            },
                        },
                        local_only: false,
                    })
                },
                |_| true,
            )
            .unwrap();
            fs::remove_dir_all(root.path().join(&relative)).unwrap();
            let lease = root.path().join(LEASES).join(label);
            let collect = |finish_sweep| {
                collect_released_test_temp(
                    root,
                    &custody,
                    |_| true,
                    |_| true,
                    |scratch| {
                        scratch.release(
                            |args| match args {
                                ["root", "list", listed] if *listed == area => {
                                    Some(root_listing(&target, area, id, label))
                                }
                                ["root", "evict", listed, root_id]
                                    if *listed == area && *root_id == id =>
                                {
                                    fs::rename(&target, &trash).unwrap();
                                    reply_arrived.then(|| {
                                        json!({
                                            "schema": "barge.root-evicted/1",
                                            "data": {"action": "evicted", "eviction": {
                                                "area": area, "id": id, "label": label,
                                                "path": target, "trash_path": trash, "bytes": 7,
                                                "bytes_approximate": false, "deleted": false,
                                                "kept_reason": "folder could not be removed",
                                            }},
                                        })
                                        .to_string()
                                        .into_bytes()
                                    })
                                }
                                _ => panic!("unexpected Barge command: {args:?}"),
                            },
                            || {
                                assert!(trash.join("payload").is_file());
                                if finish_sweep {
                                    fs::remove_dir_all(&trash).unwrap();
                                }
                                finish_sweep
                            },
                        )
                    },
                )
                .unwrap();
            };
            collect(false);
            assert!(lease.is_file() && trash.is_dir());
            collect(false);
            assert!(lease.is_file() && trash.is_dir());
            collect(true);
            assert!(!lease.exists() && !trash.exists());
        }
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
                Some(Allocation {
                    scratch: BargeScratch {
                        area_key: "scratch-9714db27076244639903a6faaee50683/nucleus".into(),
                        volume_name: RAM.into(),
                        root: BargeRoot {
                            id: "5316a81b47c37f21".into(),
                            path: target.clone(),
                        },
                    },
                    local_only: false,
                })
            },
            |_| true,
        )
        .unwrap();
        let run = checkout_temp.parent().unwrap();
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
        recover_test_temp(root, instance, run, &custody).unwrap();
        assert!(checkout_temp.is_dir() && !checkout_temp.is_symlink());
        assert!(matches!(
            TestTemp::read(run).unwrap(),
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
