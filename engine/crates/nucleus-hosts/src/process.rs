pub(crate) mod orphans;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "macos")]
mod macos;

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    io,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use futures_util::future::try_join3;
use rustix::{
    fs::{FileType, Mode, stat},
    io::Errno,
    process::{Pid, geteuid, test_kill_process},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time,
};

use crate::{
    HostError,
    runtime::{
        RuntimeProcess, RuntimeShape, ServerRuntime, read_candidates, standing_runtime_pids,
    },
};

const DEADLINE: Duration = Duration::from_secs(5);
const MAX_PROBE_OUTPUT: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ProcessEvidenceFailure {
    #[error("the census timed out")]
    Timeout,
    #[error("the census exceeded its output limit")]
    Truncated,
    #[error("the checkout or scratch directory could not be verified")]
    Scope,
    #[error("the process listing was incomplete")]
    Incomplete,
    #[error("PID {pid} has no verified working directory after the cwd follow-up")]
    Cwd { pid: u32 },
}

pub(crate) const fn coverage_error(error: HostError) -> HostError {
    HostError::ProcessCoverage(match error {
        HostError::ProcessCoverage(reason) => reason,
        HostError::Timeout => ProcessEvidenceFailure::Timeout,
        HostError::Binding(_) => ProcessEvidenceFailure::Scope,
        _ => ProcessEvidenceFailure::Incomplete,
    })
}

/// Snapshot of the local host user's processes. A missing cwd stays unknown to
/// the writer check until the follow-up supplies evidence about the cwd or process.
pub(crate) struct Inventory {
    processes: HashMap<u32, ProcessPaths>,
    runtime: Option<(u32, HashMap<u32, RuntimeProcess>)>,
}

#[derive(Default)]
struct ProcessPaths {
    parent: u32,
    cwd: Option<PathBuf>,
    ambiguous_path: bool,
    #[cfg(target_os = "macos")]
    detached_cwd: bool,
}

impl Inventory {
    #[cfg(any(test, feature = "loopback-fixture"))]
    pub(crate) fn quiet_fixture() -> Self {
        Self {
            processes: HashMap::from([(
                1,
                ProcessPaths {
                    parent: 0,
                    cwd: Some(PathBuf::from("/")),
                    ..ProcessPaths::default()
                },
            )]),
            runtime: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn cwd_fixture(path: &Path) -> Self {
        Self::process_fixture(2, path)
    }

    /// A listed process whose working directory cannot be read.
    #[cfg(any(test, feature = "loopback-fixture"))]
    pub(crate) fn unreadable_child_fixture() -> Self {
        let mut inventory = Self::quiet_fixture();
        inventory.processes.insert(
            2,
            ProcessPaths {
                parent: 1,
                ..ProcessPaths::default()
            },
        );
        inventory
    }

    #[cfg(any(test, feature = "loopback-fixture"))]
    pub(crate) fn process_fixture(pid: u32, path: &Path) -> Self {
        let mut inventory = Self::quiet_fixture();
        inventory.processes.insert(
            pid,
            ProcessPaths {
                parent: 1,
                cwd: Some(path.into()),
                ..ProcessPaths::default()
            },
        );
        inventory
    }

    #[cfg(test)]
    pub(crate) fn bound_helper_fixture(checkout: &Path, thread: &str, unrelated: bool) -> Self {
        let mut inventory = Self::quiet_fixture();
        inventory.processes.insert(
            4,
            ProcessPaths {
                parent: 3,
                cwd: Some(checkout.to_path_buf()),
                ..ProcessPaths::default()
            },
        );
        if unrelated {
            inventory.processes.insert(
                5,
                ProcessPaths {
                    parent: 4,
                    cwd: Some(checkout.to_path_buf()),
                    ..ProcessPaths::default()
                },
            );
        }
        let provider = RuntimeProcess::from_command(1, "codex app-server").expect("provider");
        let helper = RuntimeProcess::from_command(
            3,
            &format!("/fixture/node_repl T3CODE_THREAD_ID={thread}"),
        )
        .expect("bound helper");
        inventory.runtime = Some((1, HashMap::from([(3, provider), (4, helper)])));
        inventory
    }

    pub(crate) async fn capture(
        server: Option<ServerRuntime>,
        scratch: &Path,
    ) -> Result<Self, HostError> {
        #[cfg(target_os = "macos")]
        let mut inventory = macos::inventory(scratch).await?;
        #[cfg(target_os = "linux")]
        let mut inventory = linux::inventory().await?;
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let mut inventory = Self::lsof_inventory(scratch).await?;
        inventory.complete_missing(scratch).await;
        if let Some(server) = server
            && inventory.processes.contains_key(&server.pid)
            && server.still_current(Some(scratch)).await
        {
            let candidates = inventory
                .processes
                .iter()
                .filter_map(|(&pid, process)| {
                    let direct = process.parent == server.pid;
                    let second = inventory
                        .processes
                        .get(&process.parent)
                        .is_some_and(|parent| parent.parent == server.pid);
                    ((direct || second) && process.cwd.is_some() && !process.ambiguous_path)
                        .then_some((pid, process.parent))
                })
                .collect();
            inventory.runtime = Some((server.pid, read_candidates(candidates, scratch).await));
        }
        Ok(inventory)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    async fn lsof_inventory(scratch: &Path) -> Result<Self, HostError> {
        let user = geteuid().as_raw();
        let (listing, _) = read_listing(
            "/usr/sbin/lsof",
            &[
                "-a",
                "-u",
                &user.to_string(),
                "-d",
                "cwd",
                "-n",
                "-P",
                "-F0pfn",
            ],
            Some(scratch),
            u64::MAX,
        )
        .await?
        .successful()?;
        // The later inventory includes any new PID lsof did not see. A zombie
        // has already released its cwd and cannot access the checkout.
        let (processes, probe_pid) = live_processes(scratch).await?;
        Self::from_listings(&listing, &processes, user, probe_pid)
    }

    #[cfg(target_os = "linux")]
    async fn complete_missing(&mut self, _scratch: &Path) {
        // Refresh after the first pass so a process that started during the
        // scan, or whose cwd was briefly unreadable, gets bounded retries. A
        // process that departs mid-scan has no readable cwd; drop it once it
        // is gone or a zombie instead of blocking custody on it.
        for _ in 0..3 {
            match linux::processes().await {
                Ok(processes) => self.processes = processes,
                Err(_) => break,
            }
            let departed: HashSet<u32> = self
                .processes
                .iter()
                .filter(|(_, paths)| paths.unverified())
                .map(|(pid, _)| *pid)
                .filter(|pid| gone(*pid) || linux::exited(*pid))
                .collect();
            self.processes
                .retain(|pid, paths| !(paths.unverified() && departed.contains(pid)));
            if !self.processes.values().any(ProcessPaths::unverified) {
                break;
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    async fn complete_missing(&mut self, scratch: &Path) {
        // Read PIDs that started during the listing or whose cwd the first probe
        // could not decode. Bounded follow-ups cover the entire pass. A process
        // that exits mid-scan has no readable cwd and may linger as a zombie,
        // which `gone` still sees as present; drop still-unverified departed
        // PIDs instead of blocking custody on an unrelated exiting process.
        for _ in 0..3 {
            let missing: Vec<u32> = self
                .processes
                .iter()
                .filter(|&(&pid, paths)| paths.unverified() && !gone(pid))
                .map(|(pid, _)| *pid)
                .collect();
            if missing.is_empty() {
                break;
            }
            let joined = missing
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            if let Ok(listing) = read_listing(
                "/usr/sbin/lsof",
                &["-a", "-p", &joined, "-d", "cwd", "-n", "-P", "-F0pfn"],
                Some(scratch),
                MAX_PROBE_OUTPUT,
            )
            .await
                && let Some(paths) = listing.cwd_followup()
            {
                self.apply_cwd_followup(paths);
            }
            let departed = exited_pids(
                &missing
                    .iter()
                    .copied()
                    .filter(|pid| {
                        self.processes
                            .get(pid)
                            .is_some_and(ProcessPaths::unverified)
                    })
                    .collect::<Vec<_>>(),
                scratch,
            )
            .await;
            self.processes.retain(|pid, paths| {
                !(paths.unverified() && (gone(*pid) || departed.contains(pid)))
            });
        }
        self.processes.retain(|&pid, _| !gone(pid));
    }

    #[cfg(not(target_os = "linux"))]
    fn apply_cwd_followup(&mut self, paths: HashMap<u32, ProcessPaths>) {
        for (pid, paths) in paths {
            if let Some(existing) = self
                .processes
                .get_mut(&pid)
                .filter(|paths| paths.unverified())
            {
                *existing = ProcessPaths {
                    parent: existing.parent,
                    ..paths
                };
            }
        }
    }

    #[cfg(any(not(any(target_os = "macos", target_os = "linux")), test))]
    pub(crate) fn from_listings(
        listing: &[u8],
        processes: &[u8],
        user: u32,
        probe_pid: u32,
    ) -> Result<Self, HostError> {
        Self::from_processes(process_paths(listing)?, processes, user, probe_pid)
    }

    #[cfg(any(not(target_os = "linux"), test))]
    fn from_processes(
        mut by_pid: HashMap<u32, ProcessPaths>,
        processes: &[u8],
        user: u32,
        probe_pid: u32,
    ) -> Result<Self, HostError> {
        let processes = std::str::from_utf8(processes).map_err(|_| HostError::Protocol)?;
        let mut live = HashMap::new();
        for line in processes.lines() {
            let mut columns = line.split_whitespace();
            let pid = columns
                .next()
                .and_then(|pid| pid.parse::<u32>().ok())
                .ok_or(HostError::Protocol)?;
            let parent = columns
                .next()
                .and_then(|parent| parent.parse::<u32>().ok())
                .ok_or(HostError::Protocol)?;
            let uid = parse_uid(columns.next().ok_or(HostError::Protocol)?)?;
            let status = columns.next().ok_or(HostError::Protocol)?;
            if pid != probe_pid && uid == user && !status.starts_with('Z') {
                let mut process = by_pid.remove(&pid).unwrap_or_default();
                process.parent = parent;
                live.insert(pid, process);
            }
        }
        Ok(Self {
            processes: live,
            runtime: None,
        })
    }

    /// A trash entry stays while a listed process works inside it. A process
    /// whose cwd cannot be read does not keep it.
    pub(crate) async fn trash_clear(&self, root: &Path) -> bool {
        verify_roots(&[Some(root)]).await.is_ok()
            && !self.processes.is_empty()
            && !self.processes.values().any(|process| process.under(root))
    }

    /// The lowest writer PID under any of the given roots, outside `runtime`.
    pub(crate) fn writer(
        &self,
        roots: &[Option<&Path>],
        runtime: &HashSet<u32>,
    ) -> Result<Option<u32>, HostError> {
        let mut writer: Option<u32> = None;
        let mut missing: Option<u32> = None;
        for (&pid, process) in &self.processes {
            if runtime.contains(&pid) {
                continue;
            }
            if roots.iter().flatten().any(|root| process.under(root)) {
                writer = Some(writer.map_or(pid, |prior| prior.min(pid)));
            } else if process.unverified() {
                missing = Some(missing.map_or(pid, |prior| prior.min(pid)));
            }
        }
        if writer.is_some() || (missing.is_none() && !self.processes.is_empty()) {
            return Ok(writer);
        }
        Err(HostError::ProcessCoverage(
            missing.map_or(ProcessEvidenceFailure::Incomplete, |pid| {
                ProcessEvidenceFailure::Cwd { pid }
            }),
        ))
    }

    pub(crate) fn standing_pids(&self, thread: &str) -> HashSet<u32> {
        self.runtime
            .as_ref()
            .map_or_else(HashSet::new, |(server, processes)| {
                standing_runtime_pids(*server, processes, thread)
            })
    }

    // A recorded role may still have a standing helper in this checkout after
    // its turn ends. The caller must establish native idleness for that role.
    pub(crate) fn bound_helpers(&self, checkout: &Path, thread: &str) -> Vec<u32> {
        let Some((_, processes)) = &self.runtime else {
            return Vec::new();
        };
        self.standing_pids(thread)
            .into_iter()
            .filter(|pid| {
                processes.get(pid).is_some_and(|process| {
                    process.shape == RuntimeShape::Helper
                        && process.thread.as_deref() == Some(thread)
                }) && self
                    .processes
                    .get(pid)
                    .is_some_and(|paths| !paths.ambiguous_path && paths.under(checkout))
            })
            .collect()
    }
}

#[cfg(not(target_os = "linux"))]
async fn live_processes(scratch: &Path) -> Result<(Vec<u8>, u32), HostError> {
    read_listing(
        "/bin/ps",
        &["-axo", "pid=,ppid=,uid=,stat="],
        Some(scratch),
        u64::MAX,
    )
    .await?
    .successful()
}

impl ProcessPaths {
    fn unverified(&self) -> bool {
        #[cfg(target_os = "macos")]
        if self.detached_cwd {
            return false;
        }
        self.cwd.is_none() || self.ambiguous_path
    }

    fn under(&self, root: &Path) -> bool {
        self.cwd.as_ref().is_some_and(|cwd| path_under(cwd, root))
    }
}

pub(super) fn path_under(cwd: &Path, root: &Path) -> bool {
    cwd.starts_with(root)
        || strip_deleted_suffix(cwd).is_some_and(|stripped| stripped.starts_with(root))
}

fn strip_deleted_suffix(path: &Path) -> Option<PathBuf> {
    let stripped = path.as_os_str().as_bytes().strip_suffix(b" (deleted)")?;
    Some(PathBuf::from(OsStr::from_bytes(stripped)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootPresence {
    RequirePresent,
    AllowAbsent,
}

/// Verify that census roots are private directories of this user. They can sit on
/// the work volume, so the read runs off the async worker under the probe deadline.
pub(crate) async fn verify_roots(roots: &[Option<&Path>]) -> Result<(), HostError> {
    verify_roots_with(roots, RootPresence::RequirePresent).await
}

/// Verify custody roots for a revoked run. A recorded checkout or scratch folder
/// that is already absent still allows the census to run against its recorded path,
/// provided the nearest existing ancestor is a canonical directory owned by this user.
pub(crate) async fn verify_custody_roots(roots: &[Option<&Path>]) -> Result<(), HostError> {
    verify_roots_with(roots, RootPresence::AllowAbsent).await
}

async fn verify_roots_with(
    roots: &[Option<&Path>],
    presence: RootPresence,
) -> Result<(), HostError> {
    let roots: Vec<PathBuf> = roots.iter().flatten().map(|&root| root.into()).collect();
    let check = tokio::task::spawn_blocking(move || {
        roots
            .iter()
            .try_for_each(|root| verify_root(root, presence))
    });
    time::timeout(DEADLINE, check)
        .await
        .map_err(|_| HostError::Timeout)?
        .map_err(|_| HostError::Uncertain)?
}

fn is_private_dir(path: &Path, user: u32) -> bool {
    stat(path).is_ok_and(|metadata| {
        FileType::from_raw_mode(metadata.st_mode) == FileType::Directory
            && metadata.st_uid == user
            && !Mode::from_raw_mode(metadata.st_mode).intersects(Mode::RWXG | Mode::RWXO)
    })
}

fn verify_root(path: &Path, presence: RootPresence) -> Result<(), HostError> {
    let user = geteuid().as_raw();
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(HostError::binding());
    }
    match std::fs::symlink_metadata(path) {
        Ok(_) => {
            if path.canonicalize().ok().as_deref() != Some(path)
                || !path
                    .ancestors()
                    .take(2)
                    .any(|directory| is_private_dir(directory, user))
            {
                return Err(HostError::binding());
            }
            Ok(())
        }
        Err(error)
            if error.kind() == io::ErrorKind::NotFound && presence == RootPresence::AllowAbsent =>
        {
            verify_absent_root(path, user)
        }
        Err(_) => Err(HostError::binding()),
    }
}

fn verify_absent_root(path: &Path, user: u32) -> Result<(), HostError> {
    for ancestor in path.ancestors().skip(1) {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => {
                if ancestor.parent().is_none()
                    || ancestor.canonicalize().ok().as_deref() != Some(ancestor)
                    || !stat(ancestor).is_ok_and(|metadata| {
                        FileType::from_raw_mode(metadata.st_mode) == FileType::Directory
                            && metadata.st_uid == user
                    })
                {
                    return Err(HostError::binding());
                }
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(HostError::binding()),
        }
    }
    Err(HostError::binding())
}

fn gone(pid: u32) -> bool {
    i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .is_some_and(|pid| test_kill_process(pid) == Err(Errno::SRCH))
}

/// PIDs among `pids` that no longer run: absent from a targeted `ps` listing
/// or listed as a zombie. A listing that cannot be read strictly leaves every
/// PID live, so an unverified cwd stays blocking rather than silently gone.
#[cfg(not(target_os = "linux"))]
async fn exited_pids(pids: &[u32], scratch: &Path) -> HashSet<u32> {
    if pids.is_empty() {
        return HashSet::new();
    }
    let joined = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let Ok(listing) = read_listing(
        "/bin/ps",
        &["-o", "pid=,stat=", "-p", &joined],
        Some(scratch),
        MAX_PROBE_OUTPUT,
    )
    .await
    else {
        return HashSet::new();
    };
    if !matches!(listing.exit, Some(0 | 1)) {
        return HashSet::new();
    }
    let mut zombie: HashMap<u32, bool> = HashMap::new();
    let Ok(text) = std::str::from_utf8(&listing.output) else {
        return HashSet::new();
    };
    for line in text.lines() {
        let mut columns = line.split_whitespace();
        let parsed = columns
            .next()
            .and_then(|pid| pid.parse::<u32>().ok())
            .zip(columns.next());
        let Some((pid, stat)) = parsed else {
            return HashSet::new();
        };
        zombie.insert(pid, stat.starts_with('Z'));
    }
    if zombie.is_empty() && listing.exit == Some(0) {
        return HashSet::new();
    }
    pids.iter()
        .copied()
        .filter(|pid| zombie.get(pid).copied() != Some(false))
        .collect()
}

/// The uid `ps` prints, as the unsigned value the kernel stores. `ps` prints a uid above
/// `i32::MAX` in signed form, so `-2` is uid 4294967294 (the `nobody` account on macOS).
/// Anything that is neither a whole number in range nor that signed form is malformed.
fn parse_uid(text: &str) -> Result<u32, HostError> {
    let value: i64 = text.parse().map_err(|_| HostError::Protocol)?;
    let unsigned = match value {
        -2_147_483_648..=-1 => value + (1 << 32),
        0..=4_294_967_295 => value,
        _ => return Err(HostError::Protocol),
    };
    u32::try_from(unsigned).map_err(|_| HostError::Protocol)
}

#[cfg(any(not(target_os = "linux"), test))]
fn process_paths(stdout: &[u8]) -> Result<HashMap<u32, ProcessPaths>, HostError> {
    let mut pid = None;
    let mut is_cwd = false;
    let mut rows: HashMap<u32, ProcessPaths> = HashMap::new();
    for field in stdout.split(|&byte| byte == 0) {
        let field = field.strip_prefix(b"\n").unwrap_or(field);
        match field {
            [b'p', value @ ..] => {
                pid = std::str::from_utf8(value)
                    .ok()
                    .and_then(|value| value.parse().ok());
                if pid.is_none() {
                    return Err(HostError::Protocol);
                }
                is_cwd = false;
            }
            [b'f', file @ ..] => is_cwd = file == b"cwd",
            [b'n', name @ ..] if is_cwd => {
                let mut paths = ProcessPaths::default();
                if name.starts_with(b"/") {
                    paths.cwd = decode_lsof_path(name);
                    paths.ambiguous_path = paths.cwd.is_none();
                }
                #[cfg(target_os = "macos")]
                {
                    paths.detached_cwd = macos::detached_cwd(name);
                }
                if rows
                    .insert(pid.ok_or(HostError::Protocol)?, paths)
                    .is_some()
                {
                    return Err(HostError::Protocol);
                }
            }
            _ => {}
        }
    }
    rows.retain(|_, paths| !paths.unverified() || paths.ambiguous_path);
    Ok(rows)
}

#[cfg(any(not(target_os = "linux"), test))]
fn decode_lsof_path(path: &[u8]) -> Option<PathBuf> {
    if !path.iter().any(|&byte| matches!(byte, b'\\' | b'^')) {
        return Some(PathBuf::from(OsStr::from_bytes(path)));
    }
    let mut decoded = Vec::with_capacity(path.len());
    let mut input = path.iter().copied().peekable();
    while let Some(byte) = input.next() {
        let byte = match byte {
            // lsof also prints control bytes in caret notation, but leaves
            // printable carets alone. This form cannot be inverted safely.
            b'^' if matches!(input.peek(), Some(b'?'..=b'_')) => return None,
            b'\\' => match input.next()? {
                b'x' => hex_digit(input.next()?)? * 16 + hex_digit(input.next()?)?,
                b'\\' => b'\\',
                b'b' => 8,
                b'f' => 12,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                _ => return None,
            },
            other => other,
        };
        if byte == 0 {
            return None;
        }
        decoded.push(byte);
    }
    Some(PathBuf::from(OsStr::from_bytes(&decoded)))
}

#[cfg(any(not(target_os = "linux"), test))]
fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

struct Listing {
    exit: Option<i32>,
    output: Vec<u8>,
    pid: u32,
}

impl Listing {
    #[cfg(any(not(target_os = "linux"), test))]
    fn cwd_followup(&self) -> Option<HashMap<u32, ProcessPaths>> {
        // Darwin returns 1 if a selected PID exited, even when it reports
        // the other PIDs. Only complete cwd rows count as evidence.
        if !matches!(self.exit, Some(0 | 1)) || !self.output.ends_with(b"\0\n") {
            return None;
        }
        process_paths(&self.output).ok()
    }
}

pub(crate) async fn capture(
    command: &str,
    args: &[&str],
    scratch: Option<&Path>,
) -> Result<(Vec<u8>, u32), HostError> {
    read_listing(command, args, scratch, MAX_PROBE_OUTPUT)
        .await?
        .successful()
}

impl Listing {
    fn successful(self) -> Result<(Vec<u8>, u32), HostError> {
        if self.exit == Some(0) && !self.output.is_empty() {
            Ok((self.output, self.pid))
        } else {
            Err(HostError::Uncertain)
        }
    }
}

async fn read_listing(
    command: &str,
    args: &[impl AsRef<OsStr>],
    scratch: Option<&Path>,
    stdout_limit: u64,
) -> Result<Listing, HostError> {
    let mut process = Command::new(command);
    if let Some(scratch) = scratch {
        process.envs(["TMPDIR", "TMP", "TEMP"].map(|name| (name, scratch)));
    }
    let mut child = process
        .args(args)
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| HostError::Unavailable)?;
    let pid = child.id().ok_or(HostError::Protocol)?;
    let stdout = child.stdout.take().ok_or(HostError::Protocol)?;
    let stderr = child.stderr.take().ok_or(HostError::Protocol)?;
    let (status, stdout, stderr) = time::timeout(
        DEADLINE,
        try_join3(
            child.wait(),
            bounded(stdout, stdout_limit),
            bounded(stderr, MAX_PROBE_OUTPUT),
        ),
    )
    .await
    .map_err(|_| HostError::Timeout)?
    .map_err(|error| match error.kind() {
        io::ErrorKind::FileTooLarge => {
            HostError::ProcessCoverage(ProcessEvidenceFailure::Truncated)
        }
        _ => HostError::Uncertain,
    })?;
    if stderr.is_empty() {
        Ok(Listing {
            exit: status.code(),
            output: stdout,
            pid,
        })
    } else {
        Err(HostError::Uncertain)
    }
}

async fn bounded(reader: impl AsyncRead + Unpin, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let count = reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .await?;
    if u64::try_from(count).unwrap_or(u64::MAX) > limit {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "process listing exceeded the output limit",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::{fs::Permissions, os::unix::fs::PermissionsExt};

    use super::*;

    #[test]
    fn a_writer_in_external_test_temp_is_in_the_run_census() {
        let checkout = Path::new("/fixture/checkout");
        let scratch = Path::new("/fixture/scratch");
        let test_temp = Path::new("/fixture/test-temp");
        let inventory = Inventory::cwd_fixture(&test_temp.join("fixture"));
        assert!(matches!(
            inventory.writer(
                &[Some(checkout), Some(scratch), Some(test_temp)],
                &HashSet::new(),
            ),
            Ok(Some(2))
        ));
    }

    #[test]
    fn the_census_reports_the_lowest_non_runtime_writer_pid() {
        use std::fmt::Write as _;

        let checkout = Path::new("/fixture/checkout");
        let mut listing = String::new();
        let mut processes = String::from("1 0 501 S\n");
        for pid in 2..=33 {
            write!(listing, "p{pid}\0\nfcwd\0n/fixture/checkout\0\n").unwrap();
            writeln!(processes, "{pid} 1 501 S").unwrap();
        }
        // Exercise independently seeded inventories. PID 1 has no cwd and 2
        // is allowed runtime, so the first eligible writer is PID 3.
        for _ in 0..8 {
            let inventory =
                Inventory::from_listings(listing.as_bytes(), processes.as_bytes(), 501, 0).unwrap();
            assert!(matches!(
                inventory.writer(&[Some(checkout)], &HashSet::from([2])),
                Ok(Some(3))
            ));
        }
    }

    #[test]
    fn missing_cwd_is_unknown_even_when_other_processes_have_paths() {
        let path = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("checkout");
        let path = path.path().canonicalize().expect("canonical checkout");
        let inventory = Inventory::from_listings(
            b"p1\0\nfcwd\0n/elsewhere\0\n",
            b"1 0 501 S\n2 1 501 R\n3 1 501 Z\n4 1 501 R\n",
            501,
            4,
        )
        .expect("parse inventory");
        assert!(matches!(
            inventory.writer(&[Some(&path)], &HashSet::new()),
            Err(HostError::ProcessCoverage(ProcessEvidenceFailure::Cwd {
                pid: 2
            }))
        ));
    }

    #[tokio::test]
    async fn one_bounded_cwd_followup_drops_an_exited_missing_pid() {
        let scratch = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("private scratch");
        let checkout = scratch.path().canonicalize().expect("canonical");
        let exited = u32::try_from(i32::MAX).unwrap();
        assert!(gone(exited), "fixture PID must not exist");
        let mut inventory = Inventory::quiet_fixture();
        inventory.processes.insert(exited, ProcessPaths::default());
        assert!(matches!(
            inventory.writer(&[Some(&checkout)], &HashSet::new()),
            Err(HostError::ProcessCoverage(ProcessEvidenceFailure::Cwd { pid })) if pid == exited
        ));
        inventory.complete_missing(&checkout).await;
        assert!(matches!(
            inventory.writer(&[Some(&checkout)], &HashSet::new()),
            Ok(None)
        ));
    }

    #[tokio::test]
    async fn a_zombie_missing_pid_does_not_block_the_census() {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("checkout");
        let checkout = directory.path().canonicalize().expect("canonical checkout");
        // `std` kill signals without reaping, unlike the tokio child above
        // whose kill waits. Deliberately unwaited, the exited child stays a
        // zombie: `gone` (`kill(pid, 0)`) still sees it as present and no
        // cwd probe can read it, so only the departed check releases it.
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .current_dir(&checkout)
            .spawn()
            .expect("fixture child");
        let pid = child.id();
        child.kill().expect("stop fixture child");
        let mut zombie = false;
        for _ in 0..500 {
            let output = std::process::Command::new("/bin/ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .expect("ps fixture");
            let stat = String::from_utf8_lossy(&output.stdout);
            if stat.trim_start().starts_with('Z') {
                zombie = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(zombie, "fixture child {pid} never became a zombie");
        assert!(!gone(pid), "fixture zombie must still look present to gone");
        let mut inventory = Inventory::quiet_fixture();
        inventory.processes.insert(pid, ProcessPaths::default());
        inventory.complete_missing(&checkout).await;
        assert!(
            matches!(
                inventory.writer(&[Some(&checkout)], &HashSet::new()),
                Ok(None)
            ),
            "zombie PID {pid} blocked the census"
        );
        let _ = child.wait();
    }

    #[tokio::test]
    async fn the_cwd_followup_names_a_live_writer_the_walk_missed() {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("checkout");
        let checkout = directory.path().canonicalize().expect("canonical checkout");
        let mut child = Command::new("/bin/sleep")
            .arg("60")
            .current_dir(&checkout)
            .kill_on_drop(true)
            .spawn()
            .expect("fixture child");
        let pid = child.id().expect("fixture PID");
        let mut inventory = Inventory::quiet_fixture();
        inventory.processes.insert(pid, ProcessPaths::default());
        inventory.complete_missing(&checkout).await;
        assert!(matches!(
            inventory.writer(&[Some(&checkout)], &HashSet::new()),
            Ok(Some(writer)) if writer == pid
        ));
        assert!(!inventory.trash_clear(&checkout).await);
        child.kill().await.expect("stop fixture child");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn revoked_cwd_evidence_clears_only_the_process_that_reported_it() {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("checkout");
        let checkout = directory.path().canonicalize().expect("canonical checkout");
        let roots = [Some(checkout.as_path())];
        verify_roots(&roots).await.expect("live checkout verifies");
        let mut inventory = Inventory::unreadable_child_fixture();
        let runtime = HashSet::new();

        for (exit, output) in [
            (
                Some(0),
                b"p2\0\nfcwd\0ncwd|rtd info error: Permission denied\0\n".as_slice(),
            ),
            (Some(0), b"p2\0\n"),
            (
                Some(0),
                b"p2\0\nfcwd\0ncwd|rtd info error: No such file or directory",
            ),
            (
                None,
                b"p2\0\nfcwd\0ncwd|rtd info error: No such file or directory\0\n",
            ),
        ] {
            let listing = Listing {
                exit,
                output: output.to_vec(),
                pid: 0,
            };
            if let Some(paths) = listing.cwd_followup() {
                inventory.apply_cwd_followup(paths);
            }
            assert!(matches!(
                inventory.writer(&roots, &runtime),
                Err(HostError::ProcessCoverage(ProcessEvidenceFailure::Cwd {
                    pid: 2
                }))
            ));
        }

        let revoked = Listing {
            exit: Some(0),
            output: b"p2\0\nfcwd\0ncwd|rtd info error: No such file or directory\0\n".to_vec(),
            pid: 0,
        };
        inventory.apply_cwd_followup(revoked.cwd_followup().expect("revoked vnode row"));
        assert!(matches!(inventory.writer(&roots, &runtime), Ok(None)));
        assert_eq!(inventory.processes[&2].parent, 1);

        inventory.processes.insert(3, ProcessPaths::default());
        assert!(matches!(
            inventory.writer(&roots, &runtime),
            Err(HostError::ProcessCoverage(ProcessEvidenceFailure::Cwd {
                pid: 3
            }))
        ));
        inventory.processes.get_mut(&3).unwrap().cwd = Some(checkout.clone());
        assert!(matches!(inventory.writer(&roots, &runtime), Ok(Some(3))));
    }

    #[tokio::test]
    async fn only_a_listed_working_directory_keeps_a_trash_entry() {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("trash entry");
        let entry = directory.path().canonicalize().expect("canonical entry");
        let rows = b"1 0 501 S\n2 1 501 S\n3 1 501 S\n";
        // PID 2 has no cwd row. PID 3's caret path cannot be decoded.
        let unreadable = b"p1\0\nfcwd\0n/elsewhere\0\np3\0\nfcwd\0n/elsewhere/^A\0\n";
        let inventory = Inventory::from_listings(unreadable, rows, 501, 0).expect("inventory");
        assert!(inventory.trash_clear(&entry).await);

        let mut held = unreadable.to_vec();
        held.extend(format!("p2\0\nfcwd\0n{}/nested\0\n", entry.display()).bytes());
        let inventory = Inventory::from_listings(&held, rows, 501, 0).expect("inventory");
        assert!(!inventory.trash_clear(&entry).await);

        let empty = Inventory::from_listings(b"", b"", 501, 0).expect("inventory");
        assert!(!empty.trash_clear(&entry).await);
    }

    #[tokio::test]
    async fn exit_one_with_no_output_is_incomplete() {
        assert!(matches!(
            capture("/usr/bin/false", &[], None).await,
            Err(HostError::Uncertain)
        ));
    }

    #[tokio::test]
    async fn an_engine_child_gets_all_three_temp_variables() {
        let scratch = tempfile::tempdir().expect("scratch");
        let (output, _) = capture(
            "/bin/sh",
            &["-c", r#"printf '%s\n' "$TMPDIR" "$TMP" "$TEMP""#],
            Some(scratch.path()),
        )
        .await
        .expect("probe");
        let paths = std::str::from_utf8(&output).expect("printed environment");
        assert_eq!(
            paths.lines().collect::<Vec<_>>(),
            vec![scratch.path().to_str().expect("scratch path"); 3]
        );
    }

    #[test]
    fn an_exited_pid_does_not_discard_other_positive_cwd_rows() {
        let reply = Listing {
            exit: Some(1),
            output: b"p12\0\nfcwd\0n/checkout\0\n".to_vec(),
            pid: 0,
        };
        let covered = reply.cwd_followup().expect("positive rows");
        assert_eq!(covered[&12].cwd.as_deref(), Some(Path::new("/checkout")));
        assert!(!covered.contains_key(&13));
    }

    #[tokio::test]
    async fn escaped_unicode_checkout_cwd_is_busy() {
        let directory = tempfile::Builder::new()
            .prefix("unicode-é-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("checkout");
        let checkout = directory.path().canonicalize().expect("canonical checkout");
        let mut child = Command::new("/bin/sleep")
            .arg("60")
            .current_dir(&checkout)
            .kill_on_drop(true)
            .spawn()
            .expect("fixture child");
        let pid = child.id().expect("fixture PID");
        let inventory = Inventory::capture(None, &checkout)
            .await
            .expect("live inventory");
        assert_eq!(
            inventory.processes[&pid].cwd.as_deref(),
            Some(checkout.as_path())
        );
        assert!(matches!(
            inventory.writer(&[Some(&checkout)], &HashSet::new()),
            Ok(Some(writer)) if writer == pid
        ));
        child.kill().await.expect("stop fixture child");
    }

    #[test]
    fn a_signed_daemon_uid_is_another_users_row_beside_a_live_row() {
        // The row shapes `ps -axo pid=,ppid=,uid=,stat=` prints for a uid -2 system daemon.
        let processes = b"1 0 501 S\n74465 1 -2 Ss\n4294967294 1 4294967294 S\n";
        let inventory = Inventory::from_listings(b"", processes, 501, 0).expect("inventory");
        assert!(inventory.processes.contains_key(&1));
        assert!(!inventory.processes.contains_key(&74465));
        assert!(!inventory.processes.contains_key(&4_294_967_294));
    }

    #[test]
    fn a_malformed_or_unrepresentable_uid_fails_the_census() {
        let rows: [&[u8]; 4] = [
            b"74466 1 bad S\n",
            b"74467 1 -2147483649 S\n",
            b"74468 1 4294967296 S\n",
            b"74469 1 - S\n",
        ];
        for row in rows {
            let mut processes = b"1 0 501 S\n".to_vec();
            processes.extend(row);
            assert!(
                matches!(
                    Inventory::from_listings(b"", &processes, 501, 0),
                    Err(HostError::Protocol)
                ),
                "{}",
                String::from_utf8_lossy(row)
            );
        }
    }

    #[test]
    fn the_current_uid_matches_in_signed_and_unsigned_form() {
        // A user whose uid `ps` prints in signed form names the same user as its unsigned value.
        let processes = b"1 0 -2 S\n2 0 4294967294 S\n3 0 4294967293 S\n";
        let inventory =
            Inventory::from_listings(b"", processes, 4_294_967_294, 0).expect("inventory");
        assert!(inventory.processes.contains_key(&1));
        assert!(inventory.processes.contains_key(&2));
        assert!(!inventory.processes.contains_key(&3));
    }

    #[test]
    fn lsof_fields_preserve_non_utf8_paths_and_leave_ambiguity_unknown() {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("checkout");
        let checkout = directory.path().canonicalize().expect("canonical checkout");
        let listing = format!(
            "p1\0\nfcwd\0n{}/nested\\xfe\\n\\\\name\0\n",
            checkout.display()
        );
        let inventory = Inventory::from_listings(listing.as_bytes(), b"1 0 501 S\n", 501, 0)
            .expect("inventory");
        let expected = checkout.join(OsStr::from_bytes(b"nested\xfe\n\\name"));
        assert_eq!(
            inventory.processes[&1].cwd.as_deref(),
            Some(expected.as_path())
        );
        assert!(matches!(
            inventory.writer(&[Some(&checkout)], &HashSet::new()),
            Ok(Some(1))
        ));

        for field in [
            br"/elsewhere/^A".as_slice(),
            br"/elsewhere/\x0",
            br"/elsewhere/\q",
        ] {
            let mut listing = b"p1\0\nfcwd\0n".to_vec();
            listing.extend(field);
            listing.extend(b"\0\n");
            let inventory =
                Inventory::from_listings(&listing, b"1 0 501 S\n", 501, 0).expect("inventory");
            assert!(matches!(
                inventory.writer(&[Some(&checkout)], &HashSet::new()),
                Err(HostError::ProcessCoverage(ProcessEvidenceFailure::Cwd {
                    pid: 1
                }))
            ));
        }
    }

    #[tokio::test]
    async fn missing_custody_roots_verify_canonical_user_ancestors_and_reject_unsafe_paths() {
        let base = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("base");
        let root = base.path().canonicalize().expect("canonical base");
        let absent_checkout = root.join("repo-bucket").join("ns-t-absent");
        let absent_scratch = root.join("scratch").join("r").join("abcdef123456");

        verify_custody_roots(&[Some(&absent_checkout), Some(&absent_scratch)])
            .await
            .expect("absent paths under canonical user-owned ancestor verify");
        assert!(
            verify_roots(&[Some(&absent_checkout)]).await.is_err(),
            "present-only root verification still rejects absent directories"
        );

        let symlink = root.join("alias");
        std::os::unix::fs::symlink(&root, &symlink).expect("symlink");
        for bad in [
            PathBuf::from("relative/checkout"),
            root.join("..").join("escaped"),
            symlink.join("ns-t-absent"),
            PathBuf::from("/nonexistent-volume-custody-fixture/ns-t-absent"),
        ] {
            assert!(
                verify_custody_roots(&[Some(&bad)]).await.is_err(),
                "must reject unsafe absent root {}",
                bad.display()
            );
        }
    }

    #[tokio::test]
    async fn deleted_cwd_matches_live_process_and_linux_deleted_suffix() {
        let base = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .expect("base");
        let scratch = base.path().canonicalize().expect("canonical base");
        let checkout = scratch.join("deleted-checkout");
        std::fs::create_dir(&checkout).expect("create checkout");
        let mut child = Command::new("/bin/sleep")
            .arg("60")
            .current_dir(&checkout)
            .kill_on_drop(true)
            .spawn()
            .expect("fixture child");
        let pid = child.id().expect("fixture PID");
        std::fs::remove_dir(&checkout).expect("remove checkout while child holds cwd");
        assert!(!checkout.exists());

        verify_custody_roots(&[Some(&checkout)])
            .await
            .expect("absent checkout verifies");
        let inventory = Inventory::capture(None, &scratch)
            .await
            .expect("live inventory");
        assert!(matches!(
            inventory.writer(&[Some(&checkout)], &HashSet::new()),
            Ok(Some(writer)) if writer == pid
        ));
        child.kill().await.expect("stop fixture child");
        let _ = child.wait().await;

        let inventory = Inventory::capture(None, &scratch)
            .await
            .expect("quiet inventory after child exit");
        assert!(matches!(
            inventory.writer(&[Some(&checkout)], &HashSet::new()),
            Ok(None)
        ));

        // Linux `/proc/<pid>/cwd` appends " (deleted)" when the directory is unlinked.
        let synthetic = Inventory::cwd_fixture(Path::new("/fixture/checkout (deleted)"));
        assert!(matches!(
            synthetic.writer(&[Some(Path::new("/fixture/checkout"))], &HashSet::new()),
            Ok(Some(2))
        ));
        assert!(matches!(
            synthetic.writer(&[Some(Path::new("/fixture/checkout2"))], &HashSet::new()),
            Ok(None)
        ));
    }
}
