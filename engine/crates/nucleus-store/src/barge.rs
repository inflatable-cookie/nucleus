//! Read-only placement from Barge's account layout and registered disk identity.

use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

use barge::{Barge, Os, VolumeSpec};
use serde::Deserialize;
use serde_json::Value;

use crate::StorageError;

#[derive(Deserialize)]
struct Registry {
    schema: String,
    volumes: Vec<Value>,
}

pub(crate) fn class_path(class: &'static str) -> Result<PathBuf, StorageError> {
    project_class(class, "nucleus")
}

pub(crate) fn project_class(class: &'static str, project: &str) -> Result<PathBuf, StorageError> {
    let refusal = |reason| StorageError::BargePlacement { class, reason };
    let account = Barge::open_read_only().map_err(|error| refusal(error.to_string()))?;
    let layout = account
        .layout()
        .map_err(|error| refusal(error.to_string()))?;
    let placement = layout
        .classes
        .get(
            &class
                .parse::<barge::Class>()
                .map_err(|error| refusal(error.to_string()))?,
        )
        .ok_or_else(|| refusal("the class has no configured volume".into()))?;
    let disk = registered_disk(account.state_dir(), &placement.volume).map_err(refusal)?;
    let platform = barge::os::PlatformOs;
    let actual = platform
        .volume_identity(&disk.mount)
        .map_err(|error| refusal(error.to_string()))?;
    if !actual.is_some_and(|uuid| uuid.eq_ignore_ascii_case(&disk.uuid)) {
        return Err(refusal(
            "the configured volume is absent or has a different identity".into(),
        ));
    }
    let path = disk.base().join(&placement.path);
    // A class under a nested mount or a symlink must not be substituted for
    // the path on the verified device.
    let device = |path: &Path| {
        fs::metadata(path)
            .map(|metadata| metadata.dev())
            .map_err(|error| refusal(error.to_string()))
    };
    if !project_path(project)
        || path.canonicalize().as_deref().ok() != Some(path.as_path())
        || device(&disk.mount)? != device(&path)?
    {
        return Err(refusal("invalid Nucleus project path".into()));
    }
    Ok(path.join(project))
}

fn project_path(project: &str) -> bool {
    let mut parts = Path::new(project).components();
    matches!(parts.next(), Some(Component::Normal(name)) if name == project)
        && parts.next().is_none()
}

fn registered_disk(state: &Path, name: &str) -> Result<VolumeSpec, String> {
    let bytes = fs::read(state.join("volumes.json")).map_err(|error| error.to_string())?;
    let registry: Registry = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if registry.schema != barge::volume::VOLUMES_SCHEMA {
        return Err("unknown Barge volume registry schema".into());
    }
    let mut matching = registry
        .volumes
        .into_iter()
        .filter(|volume| volume["name"] == name);
    let mut volume = matching
        .next()
        .ok_or_else(|| format!("the volume {name} is unregistered"))?;
    if matching.next().is_some() || !volume["ram"].is_null() {
        return Err(format!(
            "the volume {name} is not a uniquely registered disk"
        ));
    }
    // Only project this selected disk into the pinned Barge type. Additive
    // registry metadata and unrelated volume kinds remain in Barge's custody.
    let record = volume.as_object_mut().ok_or("invalid volume record")?;
    record.retain(|key, _| {
        matches!(
            key.as_str(),
            "name"
                | "uuid"
                | "mount"
                | "root_dir"
                | "availability"
                | "durability"
                | "reserve_bytes"
                | "floor_bytes"
        )
    });
    let disk: VolumeSpec = serde_json::from_value(volume).map_err(|error| error.to_string())?;
    disk.validate().map_err(|error| error.to_string())?;
    Ok(disk)
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use serde_json::json;

    use super::*;
    use crate::{SettingsFile, StoragePlacement, Store};

    #[test]
    fn both_startup_paths_accept_ram_and_future_volume_fields() {
        const PROFILE: &str = "NUCLEUS_TEST_BARGE_PLACEMENT_PROFILE";
        const UUID: &str = "A74E237F-A070-417C-B83E-AB5F4CFAF15D";
        if let Some(home) = std::env::var_os(PROFILE) {
            let home = PathBuf::from(home);
            let disk = home.join("disk");
            let settings = SettingsFile::open(&home).unwrap();
            settings
                .configure(&settings.read().unwrap(), |settings| {
                    settings.enabled = true;
                    settings.placement = StoragePlacement::Barge;
                })
                .unwrap();
            let client = settings.storage().expect("ACP startup placement");
            let (_, engine, _lock) = settings
                .lock_profile()
                .unwrap()
                .into_storage()
                .expect("engine startup placement");
            for storage in [client, engine] {
                assert_eq!(storage.work().path(), disk.join("worktrees/nucleus"));
                assert_eq!(storage.scratch().path(), disk.join("scratch/nucleus"));
                assert_eq!(storage.builds().path(), disk.join("builds/nucleus"));
                Store::open(&storage).expect("open engine storage");
            }
            return;
        }

        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().canonicalize().unwrap();
        let disk = home.join("disk");
        for class in ["scratch", "worktrees", "builds"] {
            fs::create_dir_all(disk.join(class)).unwrap();
        }
        let account = home.join("barge-state");
        fs::create_dir(&account).unwrap();
        let ram = "barge-ram-9714db27-0762-4463-9903-a6faaee50683";
        let volumes = json!({"schema": "barge.volumes/1", "volumes": [
            {
                "name": "Scratch", "uuid": UUID, "mount": disk, "root_dir": "",
                "availability": "permanent", "durability": "expendable", "reserve_bytes": 0,
                "floor_bytes": 0, "future_performance_hint": {"version": 2},
            },
            {
                "name": "RAM", "uuid": "9714DB27-0762-4463-9903-A6FAAEE50683",
                "mount": home.join(ram), "root_dir": ram,
                "availability": "ephemeral", "durability": "expendable",
                "reserve_bytes": 536_870_912, "floor_bytes": 0,
                "ram": {"size_bytes": 2_147_483_648_u64, "source": "managed"},
            },
        ]});
        let registry = account.join("volumes.json");
        fs::write(&registry, volumes.to_string()).unwrap();
        fs::write(
            account.join("layout.json"),
            json!({"schema":"barge.layout/1", "classes": {
                "scratch": {"volume":"Scratch", "path":"scratch"},
                "worktrees": {"volume":"Scratch", "path":"worktrees"},
                "builds": {"volume":"Scratch", "path":"builds"},
            }})
            .to_string(),
        )
        .unwrap();
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "barge::tests::both_startup_paths_accept_ram_and_future_volume_fields",
            ])
            .env(PROFILE, &home)
            .env("BARGE_STATE_DIR", &account)
            .env("BARGE_TEST_VOLUME_UUID", UUID)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert_eq!(fs::read_to_string(&registry).unwrap(), volumes.to_string());
    }
}
