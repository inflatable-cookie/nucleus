//! Oxide permanent-drive verification for opt-in reused checkout folder names.
//!
//! Oxide keeps `target/` inside the worktree only on its registered permanent
//! drive. Elsewhere it symlinks `target/debug` to a path-keyed output folder,
//! which would leak build artifacts across tasks that share a folder name.

use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::{Duration, Instant},
};

use serde::Deserialize;
use tokio::process::Command;

const EXPECTED_SCHEMA: &str = "oxide.pool.describe/1";
const CACHE_TTL: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
struct PoolDescribe {
    schema: String,
    removable: Option<RemovablePool>,
}

#[derive(Deserialize)]
struct RemovablePool {
    mount_point: Option<PathBuf>,
    mode: Option<String>,
    available: Option<bool>,
}

#[cfg(test)]
pub(crate) type OxideDriveHook = std::sync::Arc<dyn Fn(&Path) -> Result<(), String> + Send + Sync>;

#[derive(Default)]
pub(crate) struct OxideDriveGate {
    cache: Mutex<Option<(Instant, Result<(), String>)>>,
    #[cfg(test)]
    fixture: Mutex<Option<OxideDriveHook>>,
}

impl OxideDriveGate {
    /// Fresh uncached check, used when turning `reuseCheckoutFolders` on in settings.
    pub(crate) async fn check_fresh(&self, work_root: &Path) -> Result<(), String> {
        let result = self.probe(work_root).await;
        *self.cache.lock().expect("oxide drive cache lock poisoned") =
            Some((Instant::now(), result.clone()));
        result
    }

    /// Briefly cached check, used during checkout allocation.
    pub(crate) async fn check_cached(&self, work_root: &Path) -> Result<(), String> {
        if let Some((checked_at, cached)) = self
            .cache
            .lock()
            .expect("oxide drive cache lock poisoned")
            .clone()
            && checked_at.elapsed() < CACHE_TTL
        {
            return cached;
        }
        self.check_fresh(work_root).await
    }

    #[cfg(test)]
    pub(crate) fn set_fixture(&self, hook: Option<OxideDriveHook>) {
        *self
            .fixture
            .lock()
            .expect("oxide drive fixture lock poisoned") = hook;
        *self.cache.lock().expect("oxide drive cache lock poisoned") = None;
    }

    async fn probe(&self, work_root: &Path) -> Result<(), String> {
        #[cfg(test)]
        if let Some(hook) = self
            .fixture
            .lock()
            .expect("oxide drive fixture lock poisoned")
            .clone()
        {
            return hook(work_root);
        }
        probe_oxide_permanent_drive(work_root).await
    }
}

async fn probe_oxide_permanent_drive(work_root: &Path) -> Result<(), String> {
    let mut command = Command::new("oxide");
    command
        .args(["pool", "describe", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(PROBE_TIMEOUT, command.output())
        .await
        .map_err(|_| {
            "Timed out running `oxide pool describe --json`; reused checkout folders require Oxide's permanent drive.".to_owned()
        })?
        .map_err(|_| {
            "Oxide is unavailable (`oxide pool describe --json` failed to run); reused checkout folders require Oxide's permanent drive.".to_owned()
        })?;
    if !output.status.success() {
        return Err(
            "Oxide is unavailable (`oxide pool describe --json` returned an error); reused checkout folders require Oxide's permanent drive.".to_owned(),
        );
    }
    parse_and_check_drive(
        &output.stdout,
        work_root,
        work_root_device,
        mount_point_device,
    )
}

fn work_root_device(path: &Path) -> io::Result<u64> {
    let mut current = Some(path);
    while let Some(candidate) = current {
        match fs::metadata(candidate) {
            Ok(meta) => return Ok(meta.dev()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                current = candidate.parent();
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no existing ancestor for path",
    ))
}

fn mount_point_device(path: &Path) -> io::Result<u64> {
    fs::metadata(path).map(|meta| meta.dev())
}

pub(crate) fn parse_and_check_drive(
    json_bytes: &[u8],
    work_root: &Path,
    work_dev_of: impl Fn(&Path) -> io::Result<u64>,
    mount_dev_of: impl Fn(&Path) -> io::Result<u64>,
) -> Result<(), String> {
    let described: PoolDescribe = serde_json::from_slice(json_bytes).map_err(|_| {
        "Oxide returned unreadable JSON from `oxide pool describe --json`; reused checkout folders require Oxide's permanent drive.".to_owned()
    })?;
    if described.schema != EXPECTED_SCHEMA {
        return Err(format!(
            "Oxide returned unsupported pool schema `{}`; reused checkout folders require `{EXPECTED_SCHEMA}`.",
            described.schema
        ));
    }
    let Some(removable) = described.removable else {
        return Err(
            "Oxide has no removable permanent drive configured; reused checkout folders require Oxide's permanent drive.".to_owned(),
        );
    };
    if removable.mode.as_deref() != Some("permanent") {
        return Err(
            "Oxide's removable pool is not in permanent mode; reused checkout folders require Oxide's permanent drive.".to_owned(),
        );
    }
    if removable.available != Some(true) {
        return Err(
            "Oxide's permanent drive is currently unavailable; reused checkout folders require an available permanent drive.".to_owned(),
        );
    }
    let Some(mount_point) = removable
        .mount_point
        .filter(|path| !path.as_os_str().is_empty())
    else {
        return Err(
            "Oxide did not report a permanent drive mount point; reused checkout folders require Oxide's permanent drive.".to_owned(),
        );
    };
    let work_dev = work_dev_of(work_root).map_err(|_| {
        "Could not verify the filesystem device of the worktrees root; reused checkout folders require Oxide's permanent drive.".to_owned()
    })?;
    let mount_dev = mount_dev_of(&mount_point).map_err(|_| {
        "Could not verify the filesystem device of Oxide's permanent drive; reused checkout folders require an available permanent drive.".to_owned()
    })?;
    if work_dev != mount_dev {
        return Err(
            "The worktrees root is not on Oxide's permanent drive; reused checkout folders are only allowed when worktrees live on Oxide's permanent drive.".to_owned(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_permanent_available_drive_with_matching_device() {
        let payload = serde_json::to_vec(&json!({
            "schema": "oxide.pool.describe/1",
            "removable": {
                "mount_point": "/fixture/permanent-drive",
                "mode": "permanent",
                "available": true
            }
        }))
        .unwrap();
        let result = parse_and_check_drive(
            &payload,
            Path::new("/fixture/permanent-drive/worktrees"),
            |_| Ok(42),
            |_| Ok(42),
        );
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn refuses_different_device_even_with_matching_prefix() {
        let payload = serde_json::to_vec(&json!({
            "schema": "oxide.pool.describe/1",
            "removable": {
                "mount_point": "/fixture/permanent-drive",
                "mode": "permanent",
                "available": true
            }
        }))
        .unwrap();
        let result = parse_and_check_drive(
            &payload,
            Path::new("/fixture/permanent-drive/worktrees"),
            |_| Ok(20),
            |_| Ok(10),
        );
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .contains("not on Oxide's permanent drive")
        );
    }

    #[test]
    fn refuses_missing_mount_point_without_walking_to_parent() {
        let dir = tempfile::tempdir().unwrap();
        let missing_mount = dir.path().join("unmounted-drive");
        let work_root = dir.path().join("worktrees");
        std::fs::create_dir(&work_root).unwrap();
        let payload = serde_json::to_vec(&json!({
            "schema": "oxide.pool.describe/1",
            "removable": {
                "mount_point": missing_mount,
                "mode": "permanent",
                "available": true
            }
        }))
        .unwrap();
        let result =
            parse_and_check_drive(&payload, &work_root, work_root_device, mount_point_device);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Oxide's permanent drive"));
    }

    #[test]
    fn refuses_wrong_schema_non_permanent_or_unavailable() {
        for payload in [
            json!({"schema": "oxide.pool.describe/2", "removable": {"mount_point": "/fixture/permanent-drive", "mode": "permanent", "available": true}}),
            json!({"schema": "oxide.pool.describe/1", "removable": {"mount_point": "/fixture/permanent-drive", "mode": "ephemeral", "available": true}}),
            json!({"schema": "oxide.pool.describe/1", "removable": {"mount_point": "/fixture/permanent-drive", "mode": "permanent", "available": false}}),
            json!({"schema": "oxide.pool.describe/1", "removable": null}),
        ] {
            let bytes = serde_json::to_vec(&payload).unwrap();
            assert!(
                parse_and_check_drive(
                    &bytes,
                    Path::new("/fixture/permanent-drive/worktrees"),
                    |_| Ok(42),
                    |_| Ok(42),
                )
                .is_err(),
                "expected refusal for {payload}"
            );
        }
    }
}
