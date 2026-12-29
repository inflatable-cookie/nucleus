//! Best-effort Effigy retirement for owned checkouts and dead stacks.

use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::{self, ErrorKind, Read},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use longhorn_redact::{RedactionRules, Redactor};
use rustix::{
    fs::{Access, FlockOperation, Mode, OFlags, access, fcntl_setfl, flock, open, openat},
    io::Errno,
    process::{Pid, Signal, kill_process_group},
};
use serde_json::Value;

use crate::{
    WorkError,
    custody::{Checkout, FileStamp, move_directory, path_stamp, stamp},
};

const PROBE_LIMIT: Duration = Duration::from_secs(5);
const CAPABILITY_TTL: Duration = Duration::from_mins(1);
const SWEEP_LIMIT: Duration = Duration::from_mins(10);
const SWEEP_INTERVAL: Duration = Duration::from_hours(24);
const OUTPUT_LIMIT: usize = 64 * 1024;

/// The result of one retirement attempt, including skipped calls.
#[derive(Debug)]
pub struct EffigyOutcome {
    pub outcome: String,
    pub detail: Option<String>,
    pub failed: bool,
}

impl EffigyOutcome {
    fn new(outcome: impl Into<String>, detail: Option<String>, failed: bool) -> Self {
        // Command output can include local configuration and credentials.
        let redact = |text: &str| {
            Redactor::new([], RedactionRules::common())
                .redact(text)
                .text
        };
        Self {
            outcome: redact(&outcome.into()),
            detail: detail.map(|text| redact(&text)),
            failed,
        }
    }
}

type Capability = (PathBuf, FileStamp, Instant, Result<(), String>);

/// The installed Effigy and its capability cache. The engine owns the
/// maintenance directory, outside every checkout.
pub struct Effigy {
    directory: PathBuf,
    path: OsString,
    capability: Mutex<Option<Capability>>,
    capability_ttl: Duration,
    worktree_limit: Duration,
}

impl Effigy {
    /// Bind the command to the engine's PATH and profile home.
    #[must_use]
    pub fn new(home: &Path) -> Self {
        Self::with_path(
            home,
            env::var_os("PATH").unwrap_or_default(),
            Duration::from_mins(2),
        )
    }

    /// Supply a PATH and deadline for fixture commands without changing the process environment.
    #[must_use]
    pub fn with_path(home: &Path, path: OsString, worktree_limit: Duration) -> Self {
        Self {
            directory: home.join("effigy-maintenance"),
            path,
            capability: Mutex::default(),
            capability_ttl: CAPABILITY_TTL,
            worktree_limit,
        }
    }

    /// Override how long a successful capability probe is reused.
    #[must_use]
    pub fn with_capability_ttl(mut self, ttl: Duration) -> Self {
        self.capability_ttl = ttl;
        self
    }

    fn open_directory(&self) -> io::Result<File> {
        match fs::create_dir(&self.directory) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let directory = File::from(open(&self.directory, flags, Mode::empty())?);
        // Refuse an engine home configured inside a checkout.
        for ancestor in self.directory.canonicalize()?.ancestors() {
            if path_stamp(&ancestor.join(".git"))?.is_some() {
                return Err(io::Error::other(
                    "Effigy maintenance directory is inside a Git checkout",
                ));
            }
        }
        Ok(directory)
    }

    /// Attempt a dead-stack sweep once per 24 hours. The start timestamp and
    /// lock survive independent watchers and the timestamp survives restarts.
    /// Setting `cancelled` kills the running command's process group. A sweep
    /// cancelled after it starts still counts as that day's attempt.
    ///
    /// # Errors
    /// Returns an error if the engine cannot verify the directory or record the attempt.
    pub fn sweep_due(
        &self,
        now: SystemTime,
        cancelled: &AtomicBool,
    ) -> io::Result<Option<EffigyOutcome>> {
        if cancelled.load(Ordering::Acquire) {
            return Ok(None);
        }
        let directory = self.open_directory()?;
        match flock(&directory, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(Errno::WOULDBLOCK) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let flags = OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let marker = "last-sweep";
        match openat(&directory, marker, flags, Mode::empty()) {
            Ok(fd) => {
                let file = File::from(fd);
                let metadata = file.metadata()?;
                if !metadata.is_file() {
                    return Err(io::Error::other(
                        "Effigy sweep marker is not a regular file",
                    ));
                }
                if now.duration_since(metadata.modified()?).unwrap_or_default() < SWEEP_INTERVAL {
                    return Ok(None);
                }
                file.set_modified(now)?;
                nucleus_core::durability::sync_all(&file)?;
            }
            Err(Errno::NOENT) => {
                let fd = openat(
                    &directory,
                    marker,
                    flags | OFlags::CREATE | OFlags::EXCL,
                    Mode::RUSR | Mode::WUSR,
                )?;
                let file = File::from(fd);
                file.set_modified(now)?;
                nucleus_core::durability::sync_all(&file)?;
                nucleus_core::durability::sync_all(&directory)?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(Some(self.retire(
            &self.directory,
            RetireMode::Dead,
            SWEEP_LIMIT,
            cancelled,
        )))
    }

    fn capable_binary(&self, cancelled: &AtomicBool) -> Result<(PathBuf, FileStamp), String> {
        // Resolve absolute PATH entries before changing cwd. A task checkout
        // must never supply the binary, even when PATH has a relative entry.
        let (binary, identity) = env::split_paths(&self.path)
            .filter(|dir| dir.is_absolute())
            .filter_map(|dir| dir.join("effigy").canonicalize().ok())
            .find_map(|path| {
                let metadata = path.metadata().ok()?;
                (metadata.is_file() && access(&path, Access::EXEC_OK).is_ok())
                    .then(|| (path, stamp(&metadata)))
            })
            .ok_or("effigy not on PATH")?;
        let mut cached = self
            .capability
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((path, stamp, probed_at, capability)) = &*cached
            && path == &binary
            && *stamp == identity
            && probed_at.elapsed() < self.capability_ttl
        {
            capability.clone()?;
        } else {
            let output = run(
                &binary,
                &self.path,
                &self.directory,
                &["--help"],
                PROBE_LIMIT,
                cancelled,
            )
            .map_err(|error| format!("capability probe: {error}"))?;
            if !output.status.success() {
                return Err(format!(
                    "capability probe exited with {}: {}",
                    output.status,
                    output_detail(&output)
                ));
            }
            let capability = if String::from_utf8_lossy(&output.stdout)
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .any(|token| token == "--worktree")
            {
                Ok(())
            } else {
                Err("capability probe did not advertise --worktree".into())
            };
            *cached = Some((binary.clone(), identity, Instant::now(), capability.clone()));
            capability?;
        }
        Ok((binary, identity))
    }

    fn retire(
        &self,
        cwd: &Path,
        mode: RetireMode,
        limit: Duration,
        cancelled: &AtomicBool,
    ) -> EffigyOutcome {
        let result = (|| {
            self.open_directory().map_err(|error| error.to_string())?;
            let (binary, identity) = self.capable_binary(cancelled)?;
            if path_stamp(&binary).ok().flatten() != Some(identity) {
                return Err("effigy changed after the capability probe".into());
            }
            Ok(run(
                &binary,
                &self.path,
                cwd,
                &[mode.flag(), "--yes", "--json"],
                limit,
                cancelled,
            ))
        })();
        match result {
            Err(reason) => EffigyOutcome::new("skipped", Some(reason), true),
            Ok(Ok(output)) => retirement_outcome(&output, mode),
            Ok(Err(error)) => {
                let outcome = match error.kind() {
                    ErrorKind::TimedOut => "timed_out",
                    ErrorKind::Interrupted => "cancelled",
                    _ => "unavailable",
                };
                EffigyOutcome::new(outcome, Some(error.to_string()), true)
            }
        }
    }

    fn retire_worktree(
        &self,
        cwd: &Path,
        check: impl FnOnce() -> Result<bool, WorkError>,
    ) -> EffigyOutcome {
        match cwd.join("effigy.toml").try_exists() {
            Ok(true) => match check() {
                Ok(true) => self.retire(
                    cwd,
                    RetireMode::Worktree,
                    self.worktree_limit,
                    &AtomicBool::new(false),
                ),
                Ok(false) => EffigyOutcome::new("checkout_changed", None, false),
                Err(error) => EffigyOutcome::new("skipped", Some(error.to_string()), true),
            },
            Ok(false) => EffigyOutcome::new("no_effigy_config", None, false),
            Err(error) => EffigyOutcome::new(
                "skipped",
                Some(format!("checking effigy.toml: {error}")),
                true,
            ),
        }
    }
}

#[derive(Clone, Copy)]
enum RetireMode {
    Worktree,
    Dead,
}

impl RetireMode {
    fn flag(self) -> &'static str {
        match self {
            Self::Worktree => "--worktree",
            Self::Dead => "--dead",
        }
    }
}

fn retirement_outcome(output: &Output, mode: RetireMode) -> EffigyOutcome {
    let json = serde_json::from_slice::<Value>(&output.stdout).ok();
    let outcome = json
        .as_ref()
        .and_then(|value| value.get("outcome"))
        .and_then(Value::as_str);
    let ok = output.status.success();
    if matches!(mode, RetireMode::Worktree) && output.status.code() == Some(2) && outcome.is_none()
    {
        return EffigyOutcome::new(
            "unsupported_worktree_retire",
            Some(output_detail(output)),
            true,
        );
    }
    EffigyOutcome::new(
        outcome.unwrap_or(if ok { "completed" } else { "failed" }),
        (!ok).then(|| format!("{}: {}", output.status, output_detail(output))),
        !ok,
    )
}

fn output_detail(output: &Output) -> String {
    format!(
        "{} {}",
        String::from_utf8_lossy(&output.stdout).trim(),
        String::from_utf8_lossy(&output.stderr).trim()
    )
    .trim()
    .to_owned()
}

fn run(
    binary: &Path,
    path: &OsString,
    cwd: &Path,
    args: &[&str],
    limit: Duration,
    cancelled: &AtomicBool,
) -> io::Result<Output> {
    let deadline = Instant::now() + limit;
    let mut child = Command::new(binary)
        .args(["container", "retire"])
        .args(args)
        .env("PATH", path)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;

    let result = (|| {
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing Effigy stdout"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("missing Effigy stderr"))?;
        fcntl_setfl(&stdout, OFlags::NONBLOCK)?;
        fcntl_setfl(&stderr, OFlags::NONBLOCK)?;
        let mut out = Vec::new();
        let mut err = Vec::new();
        loop {
            let status = child.try_wait()?;
            let read_stdout = drain(&mut stdout, &mut out)?;
            let read_stderr = drain(&mut stderr, &mut err)?;
            if let Some(status) = status {
                return Ok(Output {
                    status,
                    stdout: out,
                    stderr: err,
                });
            }
            if cancelled.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    ErrorKind::Interrupted,
                    "Effigy was cancelled",
                ));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    format!("Effigy exceeded its {limit:?} limit"),
                ));
            }
            if !read_stdout && !read_stderr {
                std::thread::sleep(
                    Duration::from_millis(10)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
        }
    })();
    if result.is_err() {
        if let Some(group) = Pid::from_raw(child.id().cast_signed()) {
            let _ = kill_process_group(group, Signal::KILL);
        }
        let _ = child.wait();
    }
    result
}

// Drain both streams fairly and return to the deadline even with continuous output.
fn drain(pipe: &mut impl Read, captured: &mut Vec<u8>) -> io::Result<bool> {
    let mut buffer = [0; 4096];
    for _ in 0..(OUTPUT_LIMIT / buffer.len()) {
        match pipe.read(&mut buffer) {
            Ok(0) => return Ok(false),
            Ok(read) => {
                captured.extend_from_slice(&buffer[..read.min(OUTPUT_LIMIT - captured.len())]);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(false),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

impl Checkout<'_> {
    /// Called only at an admitted move of a verified task checkout, while
    /// its original path still identifies the Effigy stack.
    pub(super) fn move_to_disposal(
        &self,
        target: &Path,
        verify: impl Fn() -> Result<bool, WorkError>,
        verify_contents: impl FnOnce() -> Result<bool, WorkError>,
        move_error: fn(io::Error) -> WorkError,
    ) -> Result<bool, WorkError> {
        if self.path.canonicalize()? != self.path || !verify()? {
            return Ok(false);
        }
        if let Some((effigy, report)) = &self.worktrees.effigy
            && self.path != self.repository
        {
            report(
                self.task(),
                effigy.retire_worktree(&self.path, verify_contents),
            );
            // The external command may have run long enough for disk evidence to change.
            self.worktrees.root.verify()?;
            if self.path.canonicalize()? != self.path || !verify()? {
                return Ok(false);
            }
        }
        move_directory(&self.path, target).map_err(move_error)?;
        Ok(true)
    }
}
