use std::{collections::HashMap, path::Path};

use rustix::process::geteuid;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use tokio::{sync::Semaphore, task, time};

use super::{DEADLINE, HostError, Inventory, ProcessPaths, live_processes};

// A blocking kernel lookup can outlive its deadline. Keep the permit until
// the lookup returns so later passes cannot accumulate more blocked workers.
static CWD_PROBE: Semaphore = Semaphore::const_new(1);

pub(super) fn detached_cwd(name: &[u8]) -> bool {
    // XNU's PROC_PIDVNODEPATHINFO can return ENOENT for a revoked vnode.
    // sysinfo discards the errno. lsof puts it in the cwd NAME field in the
    // C locale, so only the exact diagnostic counts as evidence of detachment.
    name == b"cwd|rtd info error: No such file or directory"
}

pub(super) async fn inventory(scratch: &Path) -> Result<Inventory, HostError> {
    let user = geteuid().as_raw();
    let refresh = async {
        let permit = CWD_PROBE
            .acquire()
            .await
            .map_err(|_| HostError::Uncertain)?;
        task::spawn_blocking(move || {
            let _permit = permit;
            read_cwds(user)
        })
        .await
        .map_err(|_| HostError::Uncertain)?
    };
    let cwds = time::timeout(DEADLINE, refresh)
        .await
        .map_err(|_| HostError::Timeout)??;
    // Keep ps as the source of live PIDs, including those that started during
    // the cwd read and those whose cwd is unreadable.
    let (processes, probe_pid) = live_processes(scratch).await?;
    let inventory = Inventory::from_processes(cwds, &processes, user, probe_pid)?;
    if inventory
        .processes
        .values()
        .all(|process| process.cwd.is_none())
    {
        return Err(HostError::Uncertain);
    }
    Ok(inventory)
}

fn read_cwds(user: u32) -> Result<HashMap<u32, ProcessPaths>, HostError> {
    let mut system = System::new().map_err(|_| HostError::Unavailable)?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        false,
        ProcessRefreshKind::nothing().with_cwd(UpdateKind::Always),
    );
    let paths = system
        .processes()
        .iter()
        .filter_map(|(pid, process)| {
            if process.effective_user_id().is_none_or(|uid| **uid != user) {
                return None;
            }
            let cwd = process.cwd().filter(|cwd| cwd.is_absolute())?;
            Some((
                pid.as_u32(),
                ProcessPaths {
                    cwd: Some(cwd.to_owned()),
                    ..ProcessPaths::default()
                },
            ))
        })
        .collect();
    Ok(paths)
}
