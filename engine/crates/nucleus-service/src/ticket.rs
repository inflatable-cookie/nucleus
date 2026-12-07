use std::{
    fs::{self, File},
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use nucleus_core::{CallbackCredential, Run, Task};
use nucleus_store::StorageDirectory;
use serde::{Deserialize, Serialize};

use crate::ServiceError;

const DIRECTORY: &str = "report-tickets";

/// Owner-only callback envelope. Its credential must stay out of prompts and logs.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReportTicket {
    pub task: String,
    pub instance: String,
    pub endpoint: String,
    pub credential: [u8; 32],
}

pub(crate) fn path(scratch: &StorageDirectory, instance: &str) -> PathBuf {
    scratch
        .path()
        .join(DIRECTORY)
        .join(instance)
        .join("ticket.json")
}

pub(crate) fn prepare(
    scratch: &StorageDirectory,
    task: &Task,
    run: &Run,
    credential: &CallbackCredential,
    endpoint: &str,
) -> Result<(), ServiceError> {
    let instance = &run.launch().instance;
    let path = path(scratch, instance);
    let parent = path.parent().ok_or(ServiceError::Ticket)?;
    scratch.ensure_child(&Path::new(DIRECTORY).join(instance))?;
    if parent.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err(ServiceError::Ticket);
    }
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(
        file.as_file_mut(),
        &ReportTicket {
            task: task.identity().id.clone(),
            instance: instance.clone(),
            endpoint: endpoint.into(),
            credential: *credential.as_bytes(),
        },
    )
    .map_err(|_| ServiceError::Ticket)?;
    file.write_all(b"\n")?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o400))?;
    nucleus_core::durability::sync_all(file.as_file())?;
    file.persist(&path).map_err(|_| ServiceError::Ticket)?;
    nucleus_core::durability::sync_all(&File::open(parent)?)?;
    Ok(())
}

pub(crate) fn clear(scratch: &StorageDirectory, run: &Run) {
    if scratch.verify().is_ok() {
        let instance = &run.launch().instance;
        let ticket = path(scratch, instance);
        let _ = fs::remove_file(&ticket);
        if let Some(parent) = ticket.parent() {
            let _ = fs::remove_dir(parent);
        }
        // Runs issued by an older release retain their original binding.
        let _ = fs::remove_file(
            scratch
                .path()
                .join(DIRECTORY)
                .join(format!("{instance}.json")),
        );
    }
}
