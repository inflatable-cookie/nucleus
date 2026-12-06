//! The test directory receipt lives beside the run's durable scratch claim.

use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use nucleus_store::{StorageDirectory, StoreError};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{allocate, relative_path, write_owned};
use crate::ServiceError;

const RECEIPT: &str = ".nucleus-test-temp.json";
const TEMP_LEAF: &str = "tmp";
const RAM: &str = "RAM";
// Released explicitly when the run settles. Expiry lets Barge reclaim an
// allocation left unrecorded by a crash.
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

    pub(crate) fn release(self) {
        if let Self::Barge(scratch) = self {
            scratch.evict();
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

impl BargeScratch {
    fn evict(&self) {
        if !self.area_key.starts_with("scratch-") || !self.area_key.ends_with("/nucleus") {
            return;
        }
        // Barge revalidates the area and root ID under its own locks.
        let released = Command::new("barge")
            .args(["root", "evict", &self.area_key, &self.root.id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !released.is_ok_and(|status| status.success()) {
            service_log!("Barge could not release test scratch root {}", self.root.id);
        }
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

fn barge_data<T: DeserializeOwned>(schema: &str, args: &[&str]) -> Option<T> {
    let output = Command::new("barge")
        .arg("--json")
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    decode_reply(schema, &output.stdout)
}

fn decode_reply<T: DeserializeOwned>(schema: &str, bytes: &[u8]) -> Option<T> {
    #[derive(Deserialize)]
    struct Reply<T> {
        schema: String,
        data: T,
    }
    let reply: Reply<T> = serde_json::from_slice(bytes).ok()?;
    (reply.schema == schema).then_some(reply.data)
}

fn preferred_test_temp(
    volumes: &VolumeList,
    scratch_root: &Path,
    label: &str,
    create: impl FnOnce(&[&str]) -> Option<BargeScratch>,
    evict: impl FnOnce(&BargeScratch),
) -> TestTemp {
    let Some(ram) = volumes
        .volumes
        .iter()
        .find(|volume| volume.name == RAM && volume.ram.is_some())
    else {
        return TestTemp::Local;
    };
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
    let Some(scratch) = create(&args) else {
        return TestTemp::Local;
    };
    let path = &scratch.root.path;
    if scratch.volume_name == RAM
        && path.starts_with(&ram.mount)
        && path.is_absolute()
        && path
            .canonicalize()
            .is_ok_and(|canonical| canonical == *path)
        && path.is_dir()
        && fs::set_permissions(path, fs::Permissions::from_mode(0o700)).is_ok()
    {
        TestTemp::Barge(scratch)
    } else {
        // Preferred disk scratch is a separate area. Keep the fallback with
        // the run's evidence so its removal follows the run scratch directory.
        evict(&scratch);
        TestTemp::Local
    }
}

fn provision(
    root: &StorageDirectory,
    instance: &str,
    select: impl FnOnce(&Path, &str) -> TestTemp,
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
        let temp = select(root.path(), label);
        let bytes = serde_json::to_vec(&temp).map_err(StoreError::from)?;
        write_owned(&run, &run.join(RECEIPT), &bytes, 0o600)?;
        nucleus_core::durability::sync_all(&fs::File::open(&run)?)?;
        temp
    };
    let path = run.join(TEMP_LEAF);
    match temp {
        TestTemp::Local => root.ensure_child(&relative.join(TEMP_LEAF))?,
        TestTemp::Barge(scratch) => {
            // Barge's managed mount can already exceed the Unix socket limit.
            // A short path lets tests bind sockets without moving their data.
            let target = scratch.root.path;
            match symlink(&target, &path) {
                Ok(()) => nucleus_core::durability::sync_all(&fs::File::open(&run)?)?,
                Err(error)
                    if error.kind() == ErrorKind::AlreadyExists
                        && fs::read_link(&path).is_ok_and(|current| current == target) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(path)
}

pub(crate) fn prepare_test_temp(
    root: &StorageDirectory,
    instance: &str,
) -> Result<PathBuf, ServiceError> {
    provision(root, instance, |scratch_root, label| {
        // Service fixtures must never allocate from the operator's Barge registry.
        if cfg!(test) {
            return TestTemp::Local;
        }
        let Some(volumes) = barge_data("barge.volume-list/1", &["volume", "list"]) else {
            return TestTemp::Local;
        };
        preferred_test_temp(
            &volumes,
            scratch_root,
            label,
            |args| barge_data("barge.scratch/1", args),
            BargeScratch::evict,
        )
    })
}

#[cfg(test)]
mod tests {
    use nucleus_forge::GitHub;
    use serde_json::json;

    use super::*;

    #[test]
    fn nextest_passes_managed_test_temp_to_test_processes() {
        if let Some(assigned) =
            std::env::var_os("NUCLEUS_TEST_TMPDIR").filter(|path| !path.is_empty())
        {
            let canonical = PathBuf::from(assigned).canonicalize().unwrap();
            for variable in ["TMPDIR", "TMP", "TEMP"] {
                assert_eq!(
                    std::env::var_os(variable).as_deref(),
                    Some(canonical.as_os_str())
                );
            }
        }
    }

    #[test]
    fn preferred_scratch_reply_binds_ram_or_a_child_of_run_scratch() {
        let (_home, service) = crate::tests::fixture(GitHub::new("fixture").unwrap());
        let root = service.storage.scratch();
        let ram = tempfile::tempdir().unwrap();
        let ownership = "barge-ram-9714db27-0762-4463-9903-a6faaee50683";
        let ram_mount = ram.path().canonicalize().unwrap().join(ownership);
        let volumes = json!({
            "schema": "barge.volume-list/1",
            "data": {"volumes": [
                {
                    "name": "RAM", "mount": ram_mount,
                    "uuid": "9714db27-0762-4463-9903-a6faaee50683", "root_dir": ownership,
                    "ram": {"size_bytes": 2_147_483_648_u64, "source": "managed"},
                    "availability": "ephemeral", "durability": "expendable",
                    "reserve_bytes": 536_870_912, "floor_bytes": 0,
                    "state": {"state": "absent"}, "free_bytes": null, "areas": [],
                },
                {
                    "name": "Scratch", "mount": root.path(),
                    "uuid": "a74e237f-a070-417c-b83e-ab5f4cfaf15d", "root_dir": "",
                    "availability": "permanent", "durability": "expendable",
                    "reserve_bytes": 0, "floor_bytes": 0,
                    "state": {"state": "present"}, "free_bytes": 2_147_483_648_u64, "areas": [],
                },
            ]},
        });
        let inventory = decode_reply("barge.volume-list/1", &volumes.to_string().into_bytes())
            .expect("Barge volume list");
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
                mount.join(ownership)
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
            let mut evicted = None;
            let temporary = provision(root, instance, |root, label| {
                preferred_test_temp(
                    &inventory,
                    root,
                    label,
                    |args| {
                        assert_eq!(&args[..4], ["scratch", "new", "--volume", "RAM"]);
                        assert!(args.ends_with(&["--fallback", "Scratch"]));
                        decode_reply("barge.scratch/1", &reply.to_string().into_bytes())
                    },
                    |unused| evicted = Some((unused.area_key.clone(), unused.root.id.clone())),
                )
            })
            .unwrap();

            assert_eq!(temporary, root.path().join(run_relative).join("tmp"));
            if volume == "RAM" {
                assert_eq!(fs::read_link(&temporary).unwrap(), path);
                assert_eq!(temporary.canonicalize().unwrap(), path);
                assert_eq!(evicted, None);
            } else {
                assert!(!temporary.is_symlink());
                assert_eq!(evicted, Some((area.into(), id.into())));
            }
            assert!(temporary.is_dir());
            assert_eq!(
                provision(root, instance, |_, _| panic!(
                    "the recorded directory must be reused"
                ))
                .unwrap(),
                temporary
            );
        }
    }
}
