use std::{
    collections::{BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
};

use super::{DEADLINE, HostError, Inventory, ProcessPaths, geteuid, time};

pub(super) async fn inventory() -> Result<Inventory, HostError> {
    Ok(Inventory {
        processes: processes().await?,
        runtime: None,
    })
}

pub(super) async fn processes() -> Result<HashMap<u32, ProcessPaths>, HostError> {
    time::timeout(DEADLINE, tokio::task::spawn_blocking(processes_from_procfs))
        .await
        .map_err(|_| HostError::Timeout)?
        .map_err(|_| HostError::Uncertain)?
}

pub(super) async fn cwd_within(
    pids: &[u32],
    roots: &[PathBuf],
) -> Result<BTreeSet<u32>, HostError> {
    if pids.is_empty() {
        return Ok(BTreeSet::new());
    }

    let pids = pids.to_vec();
    let roots = roots.to_vec();
    time::timeout(
        DEADLINE,
        tokio::task::spawn_blocking(move || {
            pids.into_iter()
                .filter(|pid| {
                    fs::read_link(Path::new("/proc").join(pid.to_string()).join("cwd")).is_ok_and(
                        |cwd| {
                            cwd.is_absolute()
                                && roots.iter().any(|root| super::path_under(&cwd, root))
                        },
                    )
                })
                .collect()
        }),
    )
    .await
    .map_err(|_| HostError::Timeout)?
    .map_err(|_| HostError::Uncertain)
}

fn processes_from_procfs() -> Result<HashMap<u32, ProcessPaths>, HostError> {
    let entries = fs::read_dir("/proc").map_err(|_| HostError::Unavailable)?;
    let user = geteuid().as_raw();
    let mut processes = HashMap::new();

    for entry in entries {
        let entry = entry.map_err(|_| HostError::Uncertain)?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let directory = entry.path();
        let status = match fs::read(directory.join("status")) {
            Ok(status) => status,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(HostError::Uncertain),
        };
        if process_uid(&status)? != user {
            continue;
        }

        let stat = match fs::read(directory.join("stat")) {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(HostError::Uncertain),
        };
        let (parent, state) = process_stat(&stat)?;
        if state == b'Z' {
            continue;
        }

        let (cwd, ambiguous_path) = match fs::read_link(directory.join("cwd")) {
            Ok(cwd) if cwd.is_absolute() => (Some(cwd), false),
            Ok(_) => (None, true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && super::gone(pid) => {
                continue;
            }
            Err(_) => (None, false),
        };
        processes.insert(
            pid,
            ProcessPaths {
                parent,
                cwd,
                ambiguous_path,
            },
        );
    }

    Ok(processes)
}

/// Whether `pid` no longer runs: its proc entry vanished or it is a zombie.
pub(super) fn exited(pid: u32) -> bool {
    let path = Path::new("/proc").join(pid.to_string()).join("stat");
    match fs::read(&path) {
        Ok(stat) => process_stat(&stat).is_ok_and(|(_, state)| state == b'Z'),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

fn process_uid(status: &[u8]) -> Result<u32, HostError> {
    let uid = status
        .split(|&byte| byte == b'\n')
        .find_map(|line| line.strip_prefix(b"Uid:"))
        .ok_or(HostError::Protocol)?;
    std::str::from_utf8(uid)
        .map_err(|_| HostError::Protocol)?
        .split_whitespace()
        .next()
        .ok_or(HostError::Protocol)?
        .parse()
        .map_err(|_| HostError::Protocol)
}

fn process_stat(stat: &[u8]) -> Result<(u32, u8), HostError> {
    let command_end = stat
        .iter()
        .rposition(|&byte| byte == b')')
        .ok_or(HostError::Protocol)?;
    let fields = std::str::from_utf8(&stat[command_end + 1..]).map_err(|_| HostError::Protocol)?;
    let mut fields = fields.split_whitespace();
    let state = fields
        .next()
        .filter(|state| state.len() == 1)
        .and_then(|state| state.as_bytes().first())
        .copied()
        .ok_or(HostError::Protocol)?;
    let parent = fields
        .next()
        .ok_or(HostError::Protocol)?
        .parse()
        .map_err(|_| HostError::Protocol)?;
    Ok((parent, state))
}
