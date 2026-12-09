//! Socket-sized scratch directories bound to the immutable run reservation.

use std::{
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use nucleus_store::StorageDirectory;
use sha2::{Digest, Sha256};

use crate::{
    ServiceError,
    prompt::{PromptSize, lane_document_path},
};
use nucleus_store::planning::Lane;

mod barge_cli;
mod dir_tree;
mod run_root;
mod test_temp;
pub(super) use dir_tree::FailureLog;
pub(super) use run_root::task_id_from_instance;
pub(super) use run_root::{
    ReclaimReport, RunScratch, RunScratchCursor, prepare_run_scratch, sweep_run_scratch,
};
pub(super) use test_temp::{
    TestTemp, collect_released_test_temp_with_failures, prepare_test_temp, ready_test_temp_area,
    recover_test_temp, release_test_temp_attempt, release_test_temp_with,
};

pub(super) const RUN_CLAIM_MARKER: &str = ".nucleus-run";

pub(super) fn relative_path(instance: &str) -> PathBuf {
    let digest = Sha256::digest(instance.as_bytes());
    Path::new("r").join(hex::encode(&digest[..6]))
}

pub(super) fn bound_path(
    root: &Path,
    task: &str,
    instance: &str,
    recorded: Option<&Path>,
) -> PathBuf {
    if let Some(path) = recorded {
        return path.to_owned();
    }
    let path = root.join(task).join(instance);
    let legacy = root.join("run-scratch").join(instance);
    if path.exists() || !legacy.exists() {
        path
    } else {
        legacy
    }
}

pub(super) fn allocate(
    root: &StorageDirectory,
    instance: &str,
    directory: &Path,
) -> Result<(), ServiceError> {
    let relative = relative_path(instance);
    if root.path().join(&relative) == directory {
        root.ensure_child(&relative)?;
        return claim(directory, instance);
    }
    if run_root::read_lease(root, instance)?.is_some_and(|leased| leased.path == directory)
        && directory.is_dir()
    {
        return claim(directory, instance);
    }
    Err(ServiceError::Ticket)
}

pub(super) fn write_prompt_size(
    directory: &Path,
    run: &str,
    role: &str,
    size: &PromptSize,
) -> Result<(), ServiceError> {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Record<'a> {
        run_id: &'a str,
        role: &'a str,
        #[serde(flatten)]
        size: &'a PromptSize,
    }
    let body = serde_json::to_vec(&Record {
        run_id: run,
        role,
        size,
    })
    .map_err(nucleus_store::StoreError::from)?;
    write_owned(
        directory,
        &directory.join("nucleus-prompt-size.json"),
        &body,
        0o600,
    )
}

pub(super) fn materialize_lane_documents(
    directory: &Path,
    pins: &[Lane],
) -> Result<(), ServiceError> {
    if pins.is_empty() {
        return Ok(());
    }
    let lane_dir = directory.join("lane-documents");
    fs::create_dir_all(&lane_dir)?;
    fs::set_permissions(&lane_dir, fs::Permissions::from_mode(0o700))?;
    for pin in pins {
        let path = directory.join(lane_document_path(&pin.key));
        write_owned(&lane_dir, &path, pin.document.document.as_bytes(), 0o444)?;
    }
    Ok(())
}

pub(super) fn write_owned(
    parent: &Path,
    path: &Path,
    bytes: &[u8],
    mode: u32,
) -> Result<(), ServiceError> {
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    nucleus_core::durability::sync_all(file.as_file())?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

// A short digest can collide. A no-clobber claim permits a retry of this
// reservation without ever handing the same directory to a different run.
pub(super) fn claim(directory: &Path, instance: &str) -> Result<(), ServiceError> {
    let marker = directory.join(RUN_CLAIM_MARKER);
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(instance.as_bytes())?;
    nucleus_core::durability::sync_all(file.as_file())?;
    match file.persist_noclobber(&marker) {
        Ok(_) => {
            nucleus_core::durability::sync_all(&fs::File::open(directory)?)?;
            Ok(())
        }
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
            if fs::read(marker)? == instance.as_bytes() {
                Ok(())
            } else {
                Err(ServiceError::RunScratchConflict)
            }
        }
        Err(error) => Err(error.error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assigned_path_leaves_room_for_a_broker_socket() {
        // The fixture root has the same 30-byte length as the mounted Stash root.
        let root = Path::new("/fixture/store/scratch/nucleus");
        let instance = "task-t-0123456789abcdef0123456789abcdef-run-1";
        let relative = relative_path(instance);
        assert_eq!(relative.file_name().unwrap().len(), 12);
        assert_ne!(
            relative,
            relative_path("task-t-0123456789abcdef0123456789abcdef-run-2")
        );
        let socket = root.join(relative).join("tmp/oxide-broker-012345.sock");
        assert!(socket.as_os_str().as_encoded_bytes().len() <= 103);
    }

    #[test]
    fn a_recorded_directory_survives_a_root_change_and_legacy_runs_keep_their_layout() {
        let current = tempfile::tempdir().unwrap();
        let root = current.path();
        let instance = "task-example-run-1";
        let nested = root.join("example").join(instance);
        let legacy = root.join("run-scratch").join(instance);
        assert_eq!(bound_path(root, "example", instance, None), nested);
        fs::create_dir_all(&legacy).unwrap();
        assert_eq!(bound_path(root, "example", instance, None), legacy);
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(bound_path(root, "example", instance, None), nested);
        let recorded = Path::new("/previous/scratch/r/abcdef001122");
        assert_eq!(
            bound_path(root, "example", instance, Some(recorded)),
            recorded
        );
    }

    #[test]
    fn a_colliding_run_cannot_take_over_claimed_scratch() {
        let scratch = tempfile::tempdir().unwrap();
        claim(scratch.path(), "task-example-run-1").unwrap();
        claim(scratch.path(), "task-example-run-1").unwrap();
        assert!(matches!(
            claim(scratch.path(), "task-other-run-1"),
            Err(ServiceError::RunScratchConflict)
        ));
    }
}
