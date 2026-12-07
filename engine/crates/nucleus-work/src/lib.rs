//! Own the default task worktrees beneath the configured work root.

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{ErrorKind, Read, Write},
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use longhorn_git_workspace::{
    Git, GitFailure, GitFailureCode, GitPolicy, WorktreeIdentity, redact_git_detail,
};
use longhorn_redact::Redactor;
use nucleus_core::{Head, InvalidHead, Workspace};
use nucleus_store::{CheckoutObject, EngineStorage, StorageDirectory, StorageError};
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, RenameFlags, fcntl_setfl, open, openat,
    renameat_with, statat, unlinkat,
};
use rustix::process::{Pid, Signal, kill_process_group};
use sha2::{Digest, Sha256};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
// TypeScript gitBulk uses GIT_SLOW_TIMEOUT_MS for linked worktree creation.
const WORKTREE_TIMEOUT: Duration = Duration::from_mins(10);
const QUARANTINE: &str = "quarantine";
const QUARANTINE_MARKER: &str = ".nucleus-quarantine";
const QUARANTINE_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const QUARANTINE_REF: &str = "--format=%(refname)%00%(objectname)%00%(symref)%00%(worktreepath)";
const TRASH: &str = ".trash";
const TRASH_CHECKOUT: &str = "checkout";
const TRASH_MARKER: &str = ".nucleus-trash";
const TRASH_RETENTION_MS: u64 = 60 * 60 * 1000;
const LOCAL_AGENT_ENV: &str = ".agents.local.env";
// Yield between deletion batches so checkout launches can take priority.
const TRASH_BATCH_TIME: Duration = Duration::from_secs(10);
// Git's bounded runner closes stdin. Batch lookup reports absence on stdout
// while a failed Git invocation still carries its own error.
const COMMIT_INFO: &str = r#"alias.nucleus-commit-info=!f() { printf '%s\n' "$1" | git cat-file '--batch-check=%(objecttype)'; }; f"#;
// Keep Git's bounded command runner without collecting one filename per entry.
// `ls-files` quotes embedded newlines. Its records cannot look like the marker
// which confirms that the whole scan completed successfully.
const INDEX_VISIBILITY: &str = concat!(
    r#"alias.nucleus-index-visibility=! { git ls-files -v && "#,
    r#"{ test ! -e .gitmodules || git submodule --quiet foreach --recursive 'git ls-files -v'; } && "#,
    r#"printf '%s\n' 'Nucleus index complete'; } | "#,
    r#"awk '$0 == "Nucleus index complete" { complete = 1; next } "#,
    r#"substr($0, 1, 2) != "H " { hidden = 1 } "#,
    r#"END { if (!complete) exit 1; if (hidden) print "hidden" }'"#,
);

// Reduce potentially thousands of names to one answer. The sentinel requires
// successful Git completion. Porcelain quotes newlines inside file names.
const DELETIONS_ONLY: &str = concat!(
    r#"alias.nucleus-deletions-only=!f() { { git ls-files -v --stage && "#,
    r#"git --no-optional-locks status --porcelain=v1 --untracked-files="$1" "#,
    r#"--ignore-submodules=none && printf '%s\n' 'Nucleus scan complete'; } | "#,
    r#"awk '$0 == "Nucleus scan complete" { complete=1; next } "#,
    r#"/^H (100644|100755|120000) [0-9a-f]+ 0\t/ { next } "#,
    r#"substr($0,1,3) == " D " { deleted=1; next } { other=1 } "#,
    r#"END { if (!complete) exit 1; if (deleted && !other) print "deletions" }'; }; f"#,
);

#[derive(Debug, thiserror::Error)]
pub enum WorkError {
    #[error("task ID cannot be used for a worktree name")]
    InvalidTaskId,
    #[error("path is occupied by a different checkout")]
    WrongCheckout,
    #[error("Git has not finished initializing the task checkout")]
    Initializing,
    #[error("the task checkout has no published Git index")]
    MissingIndex,
    #[error("the Git worktree is locked")]
    Locked,
    #[error("the task checkout is missing")]
    MissingCheckout,
    #[error("a previous quarantine still needs its checkout or branch checked")]
    QuarantinePending,
    #[error("could not rename the checkout into quarantine: {0}")]
    QuarantineMove(#[source] std::io::Error),
    #[error("the task branch already exists at another head")]
    WrongBranchHead,
    #[error("origin/{base} does not contain the landed commit of prerequisite {prerequisite}")]
    UnlandedPrerequisite { base: String, prerequisite: String },
    #[error("worktree path is not usable with Git")]
    InvalidPath,
    #[error("worktree filesystem operation failed")]
    Filesystem(#[from] std::io::Error),
    #[error("could not prune checkout trash ({0})")]
    TrashPrune(String),
    #[error("the work volume or layout cannot be verified")]
    Storage(#[from] StorageError),
    #[error("{command} failed in {directory:?} for repository {repository:?}: {source}")]
    Git {
        operation: GitOperation,
        command: String,
        directory: PathBuf,
        repository: PathBuf,
        #[source]
        source: GitFailure,
    },
    #[error("worktree head could not be read")]
    Head(#[from] InvalidHead),
    #[error("{0}")]
    NotUpdated(&'static str),
}

#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum GitOperation {
    #[error("git worktree add")]
    Add,
    #[error("git status")]
    Status,
    #[error("git fetch")]
    Fetch,
    #[error("the Git checkout operation")]
    Other,
}

#[derive(Debug, Clone, Copy)]
pub enum CommitGraph {
    /// Honor the repository's replacement refs.
    Local,
    /// Compare the original commit objects.
    Original,
}

/// The commit a satisfied prerequisite recorded when it landed on the base.
#[derive(Debug, Clone)]
pub struct Landing {
    pub prerequisite: String,
    pub commit: Head,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retirement {
    Absent,
    Retained,
    /// The owned checkout is still present at the published head and has a Git lock.
    Locked(CheckoutObject),
    Deferred,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalWorkspace {
    Workspace(Workspace),
    Detached,
    DetachedWithFiles,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckoutEntry {
    Absent,
    Unidentified,
    Identified(CheckoutObject),
}

/// An in-memory request to claim one retirement mutation or confirm its result.
pub struct RetirementStep<'a> {
    custody: &'a Custody,
    mutation: bool,
}

/// Keeps a claimed mutation in custody until the operation settles.
pub struct RetirementPermit<'a> {
    _mutation: Option<Mutation<'a>>,
}

type RetirementAdmission<'custody, 'guard> = dyn FnMut(RetirementStep<'custody>) -> Result<Option<RetirementPermit<'custody>>, WorkError>
    + 'guard;

impl<'a> RetirementStep<'a> {
    /// Claim while the caller holds its Dispatch, route and shell guards.
    ///
    /// # Errors
    /// Refuses if the volume caller has stopped waiting.
    pub fn claim(self) -> Result<RetirementPermit<'a>, WorkError> {
        let mutation = if self.mutation {
            Some(self.custody.mutate()?)
        } else if self.custody.claim().abandoned {
            return Err(StorageError::VolumeUnavailable.into());
        } else {
            None
        };
        Ok(RetirementPermit {
            _mutation: mutation,
        })
    }
}

type FileStamp = (u64, u64, i64, i64);
type RegistrationStamp = [Option<FileStamp>; 5];

#[derive(Clone, Copy)]
struct PublishedCheckout<'a> {
    admin: &'a Path,
    stamp: RegistrationStamp,
    head: &'a Head,
    deletions_only: bool,
}

impl PublishedCheckout<'_> {
    fn registration(&self) -> (&Path, RegistrationStamp) {
        (self.admin, self.stamp)
    }
}

fn stamp(info: &fs::Metadata) -> FileStamp {
    (info.dev(), info.ino(), info.ctime(), info.ctime_nsec())
}

fn path_stamp(path: &Path) -> std::io::Result<Option<FileStamp>> {
    match path.symlink_metadata() {
        Ok(info) => Ok(Some(stamp(&info))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn registration_stamp(admin: &Path) -> Result<RegistrationStamp, WorkError> {
    Ok([
        path_stamp(admin)?,
        path_stamp(&admin.join("gitdir"))?,
        path_stamp(&admin.join("commondir"))?,
        path_stamp(&admin.join("HEAD"))?,
        path_stamp(&admin.join("index"))?,
    ])
}

fn unlocked_registration(expected: Option<(&Path, RegistrationStamp)>) -> Result<bool, WorkError> {
    match expected {
        Some((admin, stamp)) => {
            Ok(registration_stamp(admin)? == stamp && missing(&admin.join("locked"))?)
        }
        None => Ok(true),
    }
}

/// Shared by a blocking call and the caller awaiting it. A caller which stops
/// waiting refuses every later mutation and can tell whether one is running.
#[derive(Debug, Default)]
pub struct Custody(Mutex<Claim>);

#[derive(Debug, Default)]
struct Claim {
    abandoned: bool,
    mutating: u32,
}

/// One admitted mutation, running until this is dropped.
#[derive(Debug)]
pub struct Mutation<'a>(&'a Custody);

impl Custody {
    /// Admit one mutation.
    ///
    /// # Errors
    /// Refuses once the caller has stopped waiting.
    pub fn mutate(&self) -> Result<Mutation<'_>, StorageError> {
        let mut claim = self.claim();
        if claim.abandoned {
            return Err(StorageError::VolumeUnavailable);
        }
        claim.mutating += 1;
        Ok(Mutation(self))
    }

    /// Stop waiting for the call.
    pub fn abandon(&self) {
        self.claim().abandoned = true;
    }

    /// Whether an admitted mutation is still running. Its end is the only proof
    /// that it can no longer take effect.
    #[must_use]
    pub fn mutating(&self) -> bool {
        self.claim().mutating > 0
    }

    fn claim(&self) -> std::sync::MutexGuard<'_, Claim> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Mutation<'_> {
    fn drop(&mut self) {
        self.0.claim().mutating -= 1;
    }
}

pub struct Worktrees<'a> {
    root: StorageDirectory,
    scratch: StorageDirectory,
    git: Git<'a>,
    policy: &'a dyn GitPolicy,
    redactor: Redactor,
    custody: Arc<Custody>,
    git_timeout: Duration,
}

pub struct Checkout<'a> {
    worktrees: &'a Worktrees<'a>,
    repository: PathBuf,
    path: PathBuf,
    branch: String,
    cleanup: Option<CleanupTarget>,
}

#[derive(Clone, Copy)]
struct CleanupTarget {
    obligation: i64,
    object: CheckoutObject,
}

// An unreadable registered checkout is an unverified layout, which can return.
fn require_registered(repository: &Path) -> Result<(), WorkError> {
    let found = repository
        .canonicalize()
        .map_err(|_| StorageError::VolumeUnavailable)?;
    if found == repository {
        Ok(())
    } else {
        Err(WorkError::WrongCheckout)
    }
}

fn quarantine_stamp(name: &str, directory: &fs::Metadata) -> String {
    format!("nucleus checkout quarantine {name} {}\n", directory.ino())
}

fn trash_stamp(name: &str, entry: &fs::Metadata, checkout: &fs::Metadata) -> String {
    format!(
        "nucleus checkout trash {name} {} {}\n",
        entry.ino(),
        checkout.ino()
    )
}

fn read_regular_file(path: &Path, max_len: u64) -> std::io::Result<Option<Vec<u8>>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = fs::File::from(open(path, flags, Mode::empty())?);
    let info = file.metadata()?;
    if !info.is_file() || info.len() > max_len {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(max_len + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 == info.len()).then_some(bytes))
}

fn owns_stamp(marker: &Path, expected: &str) -> bool {
    read_regular_file(marker, expected.len() as u64)
        .is_ok_and(|bytes| bytes.is_some_and(|stamp| stamp == expected.as_bytes()))
}

fn verified_trash_stamp(
    marker: &Path,
    name: &str,
    entry: &fs::Metadata,
    checkout: Option<&fs::Metadata>,
) -> Option<Vec<u8>> {
    read_directory_stamp(
        marker,
        &format!("nucleus checkout trash {name} "),
        &[Some(entry.ino()), checkout.map(MetadataExt::ino)],
    )
}

// The caller checks the live device. Legacy markers carry a mount-local dev
// before each inode, which can change when the same volume comes back.
fn read_directory_stamp(marker: &Path, prefix: &str, inodes: &[Option<u64>]) -> Option<Vec<u8>> {
    // Each legacy field can hold two decimal u64s, a colon and a separator.
    let bytes = read_regular_file(marker, (prefix.len() + 42 * inodes.len()) as u64).ok()??;
    let text = std::str::from_utf8(&bytes).ok()?;
    let mut fields = text.strip_prefix(prefix)?.strip_suffix('\n')?.split(' ');
    for expected in inodes {
        let field = fields.next()?;
        let inode = match field.split_once(':') {
            Some((device, inode)) => {
                device.parse::<u64>().ok()?;
                inode
            }
            None => field,
        };
        let inode = inode.parse::<u64>().ok()?;
        if expected.is_some_and(|expected| inode != expected) {
            return None;
        }
    }
    fields.next().is_none().then_some(bytes)
}

fn trash_name(name: &str) -> Option<(&str, u64)> {
    let (prefix, _) = name.rsplit_once('-')?;
    let (task, at) = prefix.rsplit_once('-')?;
    Some((task, at.parse().ok()?))
}

/// Return the obligation whose resolution must be durable before trash is pruned.
#[must_use]
pub fn trash_cleanup_obligation(entry: &Path) -> Option<i64> {
    let (prefix, _) = trash_name(entry.file_name()?.to_str()?)?;
    prefix.rsplit_once('~')?.1.parse().ok()
}

fn checkout_object(info: &fs::Metadata) -> Option<CheckoutObject> {
    let created = info.created().ok()?;
    (info.is_dir() && created >= UNIX_EPOCH).then(|| CheckoutObject {
        inode: info.ino(),
        created,
    })
}

fn move_directory(from: &Path, to: &Path) -> std::io::Result<()> {
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(Into::into)
}

fn clear_trash_marker(entry: &Path) {
    let _ = fs::remove_file(entry.join(TRASH_MARKER));
    let _ = fs::remove_dir(entry);
}

fn unix_now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

/// Expire owned checkout quarantines after seven days on the configured scratch volume.
///
/// # Errors
/// Returns an error if the root or a verified removal cannot be completed.
pub fn prune_quarantines(scratch: &StorageDirectory, now_ms: u64) -> Result<(), WorkError> {
    let root = scratch.path().join(QUARANTINE);
    if missing(&root)? {
        return Ok(());
    }
    scratch.verify()?;
    let device = scratch.path().metadata()?.dev();
    let root_info = root.symlink_metadata()?;
    if !root_info.is_dir() || root_info.dev() != device {
        return Err(WorkError::WrongCheckout);
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let root_dir = fs::File::from(open(&root, flags, Mode::empty()).map_err(std::io::Error::from)?);
    let opened_root = root_dir.metadata()?;
    if opened_root.dev() != device || opened_root.ino() != root_info.ino() {
        return Err(WorkError::WrongCheckout);
    }
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let name = entry.file_name();
        let entry_path = entry.path();
        if let Some(name_str) = name.to_str()
            && let Some((_, at)) = name_str.rsplit_once('-')
            && let Ok(at) = at.parse::<u64>()
            && now_ms.saturating_sub(at) > QUARANTINE_RETENTION_MS
            && let Ok(info) = entry_path.symlink_metadata()
            && info.is_dir()
            && info.dev() == device
            && read_directory_stamp(
                &entry_path.join(QUARANTINE_MARKER),
                &format!("nucleus checkout quarantine {name_str} "),
                &[Some(info.ino())],
            )
            .is_some()
        {
            let directory = match openat(&root_dir, &name, flags, Mode::empty()) {
                Ok(fd) => fs::File::from(fd),
                Err(
                    rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP,
                ) => continue,
                Err(error) => return Err(std::io::Error::from(error).into()),
            };
            let opened = directory.metadata()?;
            if opened.dev() != info.dev() || opened.ino() != info.ino() {
                continue;
            }
            let mut reclaimed_bytes = 0;
            remove_trash_tree(&directory, device, None, &mut reclaimed_bytes)?;
            unlinkat(&root_dir, &name, AtFlags::REMOVEDIR).map_err(std::io::Error::from)?;
        }
    }
    Ok(())
}

/// Position for continuing a sweep past slow or failing entries.
#[derive(Debug, Default)]
pub struct TrashPruneCursor {
    after: Option<(u64, OsString)>,
}

/// Result of one bounded trash sweep.
#[derive(Debug, Default)]
pub struct TrashPrune {
    /// More entries or an interrupted removal warrant another prompt sweep.
    pub more: bool,
    /// Failures encountered while scanning entries, for logging and later retry.
    pub failures: Vec<String>,
    /// Expired entries skipped because their ownership could not be verified.
    pub verification_skips: usize,
    /// Trash entries removed completely in this sweep.
    pub removed_entries: usize,
    /// Logical bytes of regular checkout files unlinked in this sweep.
    pub reclaimed_bytes: u64,
}

/// Remove owned trash entries at least one hour old when the caller clears their custody.
///
/// # Errors
/// Returns an error if the work root cannot be read or verified, or if entries fail.
pub fn prune_trash(
    work: &StorageDirectory,
    now_ms: u64,
    can_remove: impl FnMut(&Path) -> bool,
) -> Result<(), WorkError> {
    let result = prune_trash_batch(work, now_ms, &mut TrashPruneCursor::default(), can_remove)?;
    if result.failures.is_empty() {
        Ok(())
    } else {
        Err(WorkError::TrashPrune(result.failures.join(", ")))
    }
}

/// Prune one bounded batch, retaining failures and whether progress merits another sweep.
///
/// # Errors
/// Returns an error if the work root cannot be read or verified.
pub fn prune_trash_batch(
    work: &StorageDirectory,
    now_ms: u64,
    cursor: &mut TrashPruneCursor,
    mut can_remove: impl FnMut(&Path) -> bool,
) -> Result<TrashPrune, WorkError> {
    prune_trash_batch_with_budget(work, now_ms, cursor, &mut can_remove, TRASH_BATCH_TIME)
}

fn prune_trash_batch_with_budget(
    work: &StorageDirectory,
    now_ms: u64,
    cursor: &mut TrashPruneCursor,
    can_remove: &mut impl FnMut(&Path) -> bool,
    budget: Duration,
) -> Result<TrashPrune, WorkError> {
    let root = work.path().join(TRASH);
    if missing(&root)? {
        cursor.after = None;
        return Ok(TrashPrune::default());
    }
    work.verify()?;
    let device = work.path().metadata()?.dev();
    let root_info = root.symlink_metadata()?;
    if !root_info.is_dir() || root_info.dev() != device {
        return Err(WorkError::WrongCheckout);
    }
    let mut entries = fs::read_dir(&root)?.collect::<Result<Vec<_>, _>>()?;
    let key = |entry: &fs::DirEntry| {
        let name = entry.file_name();
        let timestamp = name.to_str().and_then(trash_name).map(|(_, at)| at);
        (timestamp.unwrap_or(u64::MAX), name)
    };
    entries.sort_by_key(&key);
    let after = cursor.after.clone();
    let mut result = TrashPrune::default();
    let mut deadline = None;
    for entry in entries {
        let entry_key = key(&entry);
        if after.as_ref().is_some_and(|after| entry_key <= *after) {
            continue;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            result.more = true;
            return Ok(result);
        }
        match prune_trash_entry(
            &entry,
            device,
            now_ms,
            can_remove,
            &mut deadline,
            budget,
            &mut result.reclaimed_bytes,
        ) {
            Ok(TrashEntry::Completed) => {
                result.removed_entries += 1;
                cursor.after = Some(entry_key);
                result.more = true;
                return Ok(result);
            }
            Ok(TrashEntry::Yielded) => {
                result.more = true;
                return Ok(result);
            }
            Ok(TrashEntry::Skipped) => {}
            Ok(TrashEntry::Unverified) => result.verification_skips += 1,
            Err(error) => {
                cursor.after = Some(entry_key);
                result
                    .failures
                    .push(format!("{}: {error}", entry.path().display()));
            }
        }
    }
    cursor.after = None;
    Ok(result)
}

enum TrashEntry {
    Skipped,
    Unverified,
    Completed,
    Yielded,
}

fn prune_trash_entry(
    entry: &fs::DirEntry,
    device: u64,
    now_ms: u64,
    can_remove: &mut impl FnMut(&Path) -> bool,
    deadline: &mut Option<Instant>,
    budget: Duration,
    reclaimed_bytes: &mut u64,
) -> std::io::Result<TrashEntry> {
    let name = entry.file_name();
    let Some(name) = name.to_str() else {
        return Ok(TrashEntry::Skipped);
    };
    let Some((_, at)) = trash_name(name) else {
        return Ok(TrashEntry::Skipped);
    };
    if now_ms.saturating_sub(at) < TRASH_RETENTION_MS {
        return Ok(TrashEntry::Skipped);
    }
    let entry_path = entry.path();
    if path_stamp(&entry_path.with_extension("pending"))?.is_some() {
        return Ok(TrashEntry::Skipped);
    }
    let entry_info = match entry_path.symlink_metadata() {
        Ok(info) => info,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(TrashEntry::Skipped),
        Err(error) => return Err(error),
    };
    // The reservation may be much older than the rename into this directory.
    let settled = entry_info
        .modified()?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    if Duration::from_millis(now_ms).saturating_sub(settled)
        < Duration::from_millis(TRASH_RETENTION_MS)
    {
        return Ok(TrashEntry::Skipped);
    }
    if !entry_info.is_dir() || entry_info.dev() != device {
        return Ok(TrashEntry::Unverified);
    }
    let checkout = entry_path.join(TRASH_CHECKOUT);
    let checkout_info = match checkout.symlink_metadata() {
        Ok(info) if info.is_dir() && info.dev() == device => Some(info),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Ok(_) => return Ok(TrashEntry::Unverified),
        Err(error) => return Err(error),
    };
    let marker = entry_path.join(TRASH_MARKER);
    let Some(proof) = verified_trash_stamp(&marker, name, &entry_info, checkout_info.as_ref())
    else {
        return Ok(TrashEntry::Unverified);
    };
    if !can_remove(&entry_path) {
        return Ok(TrashEntry::Skipped);
    }
    if path_stamp(&entry_path)? != Some(stamp(&entry_info)) {
        return Ok(TrashEntry::Unverified);
    }
    let deadline = *deadline.get_or_insert_with(|| Instant::now() + budget);
    if let Some(expected) = checkout_info.as_ref() {
        let directory = fs::File::from(open(
            &checkout,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let opened = directory.metadata()?;
        if opened.dev() != expected.dev() || opened.ino() != expected.ino() {
            return Ok(TrashEntry::Unverified);
        }
        if !remove_trash_tree(&directory, device, Some(deadline), reclaimed_bytes)? {
            return Ok(TrashEntry::Yielded);
        }
        fs::remove_dir(&checkout)?;
    }
    for child in fs::read_dir(&entry_path)? {
        if child?.file_name() != TRASH_MARKER {
            return Err(ErrorKind::DirectoryNotEmpty.into());
        }
    }
    fs::remove_file(&marker)?;
    if let Err(error) = fs::remove_dir(&entry_path)
        && error.kind() != ErrorKind::NotFound
    {
        // Preserve proof for the next pass if the final rmdir fails.
        if entry_path.symlink_metadata().is_ok_and(|info| {
            info.is_dir() && info.dev() == entry_info.dev() && info.ino() == entry_info.ino()
        }) && let Err(restore) =
            fs::File::create_new(&marker).and_then(|mut file| file.write_all(&proof))
        {
            return Err(std::io::Error::other(format!(
                "{error}. Could not restore the trash marker: {restore}"
            )));
        }
        return Err(error);
    }
    Ok(TrashEntry::Completed)
}

// Stop only between filesystem operations; a stalled kernel call cannot be interrupted.
fn remove_trash_tree(
    directory: &fs::File,
    device: u64,
    deadline: Option<Instant>,
    reclaimed_bytes: &mut u64,
) -> std::io::Result<bool> {
    for child in Dir::read_from(directory)? {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Ok(false);
        }
        let child = child?;
        let name = child.file_name();
        if name.to_bytes() == b"." || name.to_bytes() == b".." {
            continue;
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match openat(directory, name, flags, Mode::empty()) {
            Ok(fd) => {
                let child_dir = fs::File::from(fd);
                if child_dir.metadata()?.dev() != device {
                    return Err(std::io::Error::other("trash contains a mounted directory"));
                }
                if !remove_trash_tree(&child_dir, device, deadline, reclaimed_bytes)? {
                    return Ok(false);
                }
                unlinkat(directory, name, AtFlags::REMOVEDIR)?;
            }
            Err(rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP) => {
                let info = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
                unlinkat(directory, name, AtFlags::empty())?;
                if FileType::from_raw_mode(info.st_mode) == FileType::RegularFile {
                    *reclaimed_bytes = reclaimed_bytes
                        .saturating_add(u64::try_from(info.st_size).unwrap_or_default());
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

/// Derive the path used for a task checkout without opening the filesystem.
#[must_use]
pub fn checkout_path(root: &Path, repository: &str, task: &str) -> PathBuf {
    let bucket = root.join(hex::encode(Sha256::digest(repository.as_bytes())));
    if let Some((parent, shard)) = task.rsplit_once("-s")
        && parent
            .strip_prefix("t-")
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        && shard.parse::<u8>().is_ok_and(|index| index < 32)
    {
        return bucket
            .join(format!("ns-{parent}"))
            .join(format!("s{shard}"));
    }
    bucket.join(format!("ns-{task}"))
}

/// Local custody evidence for an interrupted batch wave.
pub struct WaveObservation {
    pub head: Head,
    pub clean: bool,
    /// One entry per commit in ancestry order. A commit with missing or
    /// ambiguous trailers has no checkpoint.
    pub commits: Vec<(Head, Option<String>)>,
}

impl<'a> Worktrees<'a> {
    /// Bind all checkouts to the configured root and caller's Git policy. This
    /// touches nothing: each operation verifies the root, which only an
    /// allocation recreates.
    #[must_use]
    pub fn new(storage: &EngineStorage, policy: &'a dyn GitPolicy, redactor: Redactor) -> Self {
        Self {
            root: storage.work().clone(),
            scratch: storage.scratch().clone(),
            git: Git::new(policy, redactor.clone()),
            policy,
            redactor,
            custody: Arc::default(),
            git_timeout: GIT_TIMEOUT,
        }
    }

    /// Override the wall-clock timeout used for ordinary Git commands.
    #[must_use]
    pub fn with_git_timeout(mut self, timeout: Duration) -> Self {
        self.git_timeout = timeout;
        self
    }

    /// Resolve a deterministic path and branch for a task without allocating it.
    ///
    /// # Errors
    /// Returns an error if the task ID or repository path cannot be used.
    pub fn checkout(
        &self,
        repository: &Path,
        repository_id: &str,
        task_id: &str,
    ) -> Result<Checkout<'_>, WorkError> {
        self.registered(&repository.canonicalize()?, repository_id, task_id)
    }

    /// [`Worktrees::checkout`] without reading the filesystem. The registered
    /// path must already be canonical, which an owned job checks before it acts.
    ///
    /// # Errors
    /// Returns an error if the task ID cannot be used.
    pub fn registered(
        &self,
        repository: &Path,
        repository_id: &str,
        task_id: &str,
    ) -> Result<Checkout<'_>, WorkError> {
        if task_id.is_empty()
            || !task_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(WorkError::InvalidTaskId);
        }
        let branch = format!("ns-{task_id}");
        Ok(Checkout {
            worktrees: self,
            repository: repository.into(),
            path: checkout_path(self.root.path(), repository_id, task_id),
            branch,
            cleanup: None,
        })
    }
}

impl Checkout<'_> {
    #[must_use]
    pub fn repository(&self) -> &Path {
        &self.repository
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// The task this checkout belongs to.
    #[must_use]
    pub fn task(&self) -> &str {
        &self.branch["ns-".len()..]
    }

    /// Own this checkout for a blocking executor. The caller abandons the
    /// `Custody` when it stops waiting, which refuses every mutation still
    /// ahead. A failure with the work root or registered checkout unavailable
    /// reports the volume, whatever the operation saw.
    pub fn job<P, T, F>(
        &self,
        policy: P,
        redactor: Redactor,
        operation: F,
    ) -> impl FnOnce(Arc<Custody>) -> Result<T, WorkError> + Send + 'static + use<P, T, F>
    where
        P: GitPolicy + Send + 'static,
        F: FnOnce(&Checkout<'_>) -> Result<T, WorkError> + Send + 'static,
    {
        let root = self.worktrees.root.clone();
        let scratch = self.worktrees.scratch.clone();
        let repository = self.repository.clone();
        let path = self.path.clone();
        let branch = self.branch.clone();
        let cleanup = self.cleanup;
        let git_timeout = self.worktrees.git_timeout;
        move |custody| {
            let worktrees = Worktrees {
                root,
                scratch,
                git: Git::new(&policy, redactor.clone()),
                policy: &policy,
                redactor,
                custody,
                git_timeout,
            };
            let checkout = Checkout {
                worktrees: &worktrees,
                repository,
                path,
                branch,
                cleanup,
            };
            let result =
                require_registered(&checkout.repository).and_then(|()| operation(&checkout));
            if result.is_err() {
                worktrees.root.verify()?;
                require_registered(&checkout.repository)?;
            }
            result
        }
    }

    /// Fetch `origin`'s base into the registered object store and choose the
    /// start of a task checkout. Only the remote-tracking ref moves. The local
    /// base branch and the registered working tree are left alone.
    ///
    /// A task branch left by an earlier allocation keeps its own head when that
    /// head is already published and holds every landing. Otherwise the start is
    /// the published tip, which must hold them.
    ///
    /// # Errors
    /// Returns an error if the fetch fails, history cannot be read, or the
    /// start lacks a landed prerequisite.
    pub fn published_start(&self, base: &str, landings: &[Landing]) -> Result<Head, WorkError> {
        let published = self.fetch_base(base)?;
        if let Some(head) = self.branch_head()?
            && self.contains(&head, &published)?
            && self.unlanded(landings, &head)?.is_none()
        {
            return Ok(head);
        }
        match self.unlanded(landings, &published)? {
            None => Ok(published),
            Some(landing) => Err(WorkError::UnlandedPrerequisite {
                base: base.into(),
                prerequisite: landing.prerequisite.clone(),
            }),
        }
    }

    /// Fetch only the configured base into its remote-tracking ref.
    ///
    /// # Errors
    /// Returns an error if Git fetch fails or the remote tracking ref cannot be read.
    pub fn fetch_base(&self, base: &str) -> Result<Head, WorkError> {
        let tracking = format!("refs/remotes/origin/{base}");
        {
            let _step = self.admit()?;
            self.git(
                &self.repository,
                &[
                    "fetch",
                    "--no-tags",
                    "--no-prune",
                    "--no-prune-tags",
                    "--refmap=",
                    "--no-write-fetch-head",
                    "--no-recurse-submodules",
                    "origin",
                    &format!("+refs/heads/{base}:{tracking}"),
                ],
            )?;
        }
        self.commit_at(&tracking)
    }

    /// Fetch the published base and check whether the local base already
    /// contains the landing. Git cannot couple a local ref and worktree update
    /// with branch switching, so local advancement is left to the operator.
    ///
    /// # Errors
    /// Returns why the local base still needs attention, or why the fetch or
    /// history check could not complete.
    pub fn check_landing(&self, base: &str, merged: &Head) -> Result<(), WorkError> {
        let published = self.fetch_base(base)?;
        if !self.contains(merged, &published)? {
            return Err(WorkError::NotUpdated(
                "the published base does not contain the merged commit",
            ));
        }
        let local = self.commit_at(&format!("refs/heads/{base}"))?;
        if !self.contains(merged, &local)? {
            return Err(WorkError::NotUpdated(
                "local advancement is deferred to avoid racing a branch switch. Update the registered checkout's base manually.",
            ));
        }
        Ok(())
    }

    fn commit_at(&self, reference: &str) -> Result<Head, WorkError> {
        let revision = format!("{reference}^{{commit}}");
        Ok(self
            .git(&self.repository, &["rev-parse", "--verify", &revision])?
            .trim_end()
            .parse()?)
    }

    fn unlanded<'l>(
        &self,
        landings: &'l [Landing],
        start: &Head,
    ) -> Result<Option<&'l Landing>, WorkError> {
        for landing in landings {
            if !self.has_commit(&landing.commit)? || !self.contains(&landing.commit, start)? {
                return Ok(Some(landing));
            }
        }
        Ok(None)
    }

    fn has_commit(&self, head: &Head) -> Result<bool, WorkError> {
        let revision = format!("{head}^{{commit}}");
        let command = format!("git cat-file --batch-check for {head}");
        let kind = self.git_named(
            &self.repository,
            &["-c", COMMIT_INFO, "nucleus-commit-info", &revision],
            command.clone(),
        )?;
        match kind.as_str() {
            "commit" => Ok(true),
            missing if missing.ends_with(" missing") => Ok(false),
            _ => Err(self.git_failure(
                &self.repository,
                GitOperation::Other,
                command,
                GitFailure::Unavailable {
                    code: GitFailureCode::CommandUnavailable,
                    detail: "Git returned an unexpected object lookup result".into(),
                },
            )),
        }
    }

    fn branch_head(&self) -> Result<Option<Head>, WorkError> {
        let branch = format!("refs/heads/{}", self.branch);
        let found = self.git(
            &self.repository,
            &["for-each-ref", "--format=%(objectname)", &branch],
        )?;
        let found = found.trim_end_matches('\n');
        Ok((!found.is_empty()).then(|| found.parse()).transpose()?)
    }

    /// Whether the checkout folder is present. A missing folder is `false`; anything
    /// else at the path must be the owned directory, or it belongs elsewhere.
    fn present(&self) -> Result<bool, WorkError> {
        self.worktrees.root.verify()?;
        let metadata = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                self.worktrees.root.verify()?;
                return Ok(false);
            }
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_dir() || self.path.canonicalize()? != self.path {
            return Err(WorkError::WrongCheckout);
        }
        Ok(true)
    }

    /// Observe the owned checkout and any changes that prevent clean removal.
    ///
    /// # Errors
    /// Returns an error if the checkout cannot be inspected or belongs elsewhere.
    pub fn observe(&self) -> Result<Workspace, WorkError> {
        if !self.present()? {
            return Ok(Workspace::Absent);
        }
        let identity = self.owned_identity()?;
        let admin = self.admin_directory(identity.common_dir())?;
        if initializing(&admin)? {
            return Err(WorkError::Initializing);
        }
        if missing(&admin.join("index"))? {
            return Err(WorkError::MissingIndex);
        }
        if self.clean_contents(&self.path, None, "--untracked-files=all")? {
            Ok(Workspace::Clean(identity.head_oid().parse()?))
        } else {
            Ok(Workspace::Dirty)
        }
    }

    /// Observe a review checkout and include its dirty paths for the planner.
    ///
    /// # Errors
    /// Returns an error if the checkout or its status cannot be inspected.
    pub fn observe_review(&self) -> Result<Workspace, WorkError> {
        let observed = self.observe()?;
        if observed != Workspace::Dirty {
            return Ok(observed);
        }
        let status = match self.git_with_worktree(
            &self.path,
            None,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ],
            "git status for dirty review",
        ) {
            Ok(status) if status.trim().is_empty() => {
                "Paths unavailable; inspect the Git index and submodules.".to_owned()
            }
            Ok(status) => status,
            Err(WorkError::Git { source, .. })
                if source.code() == GitFailureCode::OutputTooLarge =>
            {
                "Too many paths to display; inspect `git status --short` in the checkout."
                    .to_owned()
            }
            Err(error) => return Err(error),
        };
        Ok(Workspace::ReviewDirty {
            paths: status,
            recovery: None,
        })
    }

    /// Create the task directory used by the shared read-only ACP parent.
    ///
    /// # Errors
    /// Returns an error if the location is occupied or the work root changes.
    pub fn ensure_batch_parent(&self) -> Result<(), WorkError> {
        let relative = self
            .path
            .strip_prefix(self.worktrees.root.path())
            .map_err(|_| WorkError::WrongCheckout)?;
        let _step = self.admit()?;
        self.worktrees.root.ensure_child(relative)?;
        self.batch_parent_exists().and_then(|exists| {
            if exists {
                Ok(())
            } else {
                Err(WorkError::MissingCheckout)
            }
        })
    }

    /// Check the ACP parent directory without treating it as a Git worktree.
    ///
    /// # Errors
    /// Returns an error if another checkout occupies the parent directory.
    pub fn batch_parent_exists(&self) -> Result<bool, WorkError> {
        if !self.present()? {
            return Ok(false);
        }
        if !missing(&self.path.join(".git"))? {
            return Err(WorkError::WrongCheckout);
        }
        Ok(true)
    }

    /// Retire the read-only ACP parent directory once it is empty.
    ///
    /// # Errors
    /// Returns an error if the path cannot be verified or removal fails.
    pub fn remove_empty_batch_parent(&self) -> Result<(), WorkError> {
        if !self.batch_parent_exists()? {
            return Ok(());
        }
        let _step = self.admit()?;
        match fs::remove_dir(&self.path) {
            Ok(()) => Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::DirectoryNotEmpty | ErrorKind::NotFound
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Read the branch tip, workspace cleanliness and wave trailers from Git.
    ///
    /// # Errors
    /// Returns an error if custody or ancestry cannot be verified.
    pub fn observe_wave(&self, checkpoint: &Head) -> Result<WaveObservation, WorkError> {
        let workspace = self.observe()?;
        let (head, clean) = match workspace {
            Workspace::Clean(head) => (head, true),
            Workspace::Dirty | Workspace::ReviewDirty { .. } => {
                (self.owned_identity()?.head_oid().parse()?, false)
            }
            Workspace::Absent => return Err(WorkError::MissingCheckout),
        };
        if !self.contains_in_graph(checkpoint, &head, CommitGraph::Original)? {
            return Err(WorkError::WrongBranchHead);
        }
        let mut commits = Vec::new();
        if &head != checkpoint {
            let range = format!("{checkpoint}..{head}");
            let log = self.git_named(
                &self.path,
                &[
                    "--no-replace-objects",
                    "log", "--reverse", "--topo-order",
                    "--format=%H%x09%(trailers:key=Nucleus-Wave-Checkpoint,valueonly,separator=%x1f,unfold=true)",
                    &range,
                ],
                "git log wave checkpoint trailers".into(),
            )?;
            for line in log.lines().filter(|line| !line.is_empty()) {
                let (sha, trailer) = line.split_once('\t').unwrap_or((line, ""));
                let trailer = trailer.trim();
                commits.push((
                    sha.parse()?,
                    (!trailer.is_empty() && !trailer.contains('\u{1f}'))
                        .then(|| trailer.to_owned()),
                ));
            }
            if commits.last().is_none_or(|(sha, _)| sha != &head) {
                return Err(WorkError::NotUpdated(
                    "Wave commit inventory is incomplete.",
                ));
            }
        }
        Ok(WaveObservation {
            head,
            clean,
            commits,
        })
    }

    /// Observe the owned checkout for terminal task retirement. A folder at the
    /// task path with no `.git` entry and no listing in `git worktree list` is
    /// already detached. Any contents in it lack Git custody evidence.
    ///
    /// # Errors
    /// Returns an error if the checkout cannot be verified or belongs elsewhere.
    pub fn observe_terminal_retirement(&self) -> Result<TerminalWorkspace, WorkError> {
        if !self.present()? {
            return Ok(TerminalWorkspace::Workspace(Workspace::Absent));
        }
        if missing(&self.path.join(".git"))?
            && !self.listed_in_worktrees(&self.retirement_repository()?)?
        {
            return Ok(if fs::read_dir(&self.path)?.next().transpose()?.is_some() {
                TerminalWorkspace::DetachedWithFiles
            } else {
                TerminalWorkspace::Detached
            });
        }
        self.observe_for_retirement()
            .map(TerminalWorkspace::Workspace)
    }

    /// Observe the owned checkout for retirement, including an interrupted removal
    /// whose `.git` link was unlinked while its prunable Git registration remains.
    ///
    /// # Errors
    /// Returns an error if the checkout cannot be verified or belongs elsewhere.
    pub fn observe_for_retirement(&self) -> Result<Workspace, WorkError> {
        if !self.present()? {
            return Ok(Workspace::Absent);
        }
        if !missing(&self.path.join(".git"))? {
            return self.observe();
        }
        let Some((admin, head, _)) = self.prunable_identity()? else {
            return self.observe();
        };
        if self.clean_contents(&self.path, Some(&admin), "--untracked-files=all")? {
            Ok(Workspace::Clean(head))
        } else {
            Ok(Workspace::Dirty)
        }
    }

    /// Check whether an absent checkout still has pending trash or an owned Git registration.
    ///
    /// # Errors
    /// Returns an error if the repository or registration cannot be verified.
    pub fn has_retirement_cleanup(&self) -> Result<bool, WorkError> {
        self.worktrees.root.verify()?;
        Ok(missing(&self.path)?
            && (self.pending_trash()?.is_some() || self.prunable_identity()?.is_some()))
    }

    /// Read the retained directory identity without adopting a foreign path.
    ///
    /// # Errors
    /// Returns an error if the work root or path cannot be inspected.
    pub fn retained_entry(&self) -> Result<CheckoutEntry, WorkError> {
        self.worktrees.root.verify()?;
        let device = self.worktrees.root.path().metadata()?.dev();
        let entry = match self.path.symlink_metadata() {
            Ok(info) => match checkout_object(&info) {
                Some(object) if info.dev() == device && self.path.canonicalize()? == self.path => {
                    CheckoutEntry::Identified(object)
                }
                _ => CheckoutEntry::Unidentified,
            },
            Err(error) if error.kind() == ErrorKind::NotFound => CheckoutEntry::Absent,
            Err(error) => return Err(error.into()),
        };
        self.worktrees.root.verify()?;
        Ok(entry)
    }

    /// Identify the owned checkout when it still has local changes at the merged PR head.
    ///
    /// # Errors
    /// Returns an error if Git or the work root cannot be verified.
    pub fn dirty_closeout_object(
        &self,
        published: &Head,
    ) -> Result<Option<CheckoutObject>, WorkError> {
        let CheckoutEntry::Identified(object) = self.retained_entry()? else {
            return Ok(None);
        };
        let link = self.path.join(".git");
        let link_stamp = path_stamp(&link)?;
        let Some((admin, head, registration)) = self.prunable_identity()? else {
            return Ok(None);
        };
        Ok((head == *published
            && !self.clean_contents(&self.path, Some(&admin), "--untracked-files=all")?
            && self.admin_head(&admin)? == *published
            && registration_stamp(&admin)? == registration
            && path_stamp(&link)? == link_stamp
            && self.retained_entry()? == CheckoutEntry::Identified(object))
        .then_some(object))
    }

    /// Bind retirement and its retries to one cleanup obligation and directory.
    #[must_use]
    pub fn for_cleanup(mut self, obligation: i64, object: CheckoutObject) -> Self {
        self.cleanup = Some(CleanupTarget { obligation, object });
        self
    }

    /// Verify finalized trash and durably confirm registration cleanup before settlement.
    ///
    /// # Errors
    /// Returns an error if the trash proof cannot be inspected or synced.
    pub fn confirm_cleanup_trash(&self) -> Result<bool, WorkError> {
        if self.cleanup_trash()?.is_none() || !missing(&self.path)? {
            return Ok(false);
        }
        let repository = self.retirement_repository()?;
        let common = repository.common_dir();
        if self.find_worktree_admin(common)?.is_some() {
            return Ok(false);
        }
        let registrations = common.join("worktrees");
        if !missing(&registrations)? {
            nucleus_core::durability::sync_all(&fs::File::open(registrations)?)?;
        }
        nucleus_core::durability::sync_all(&fs::File::open(common)?)?;
        self.worktrees.root.verify()?;
        missing(&self.path)
    }

    fn sync_cleanup_trash(&self, entry: &Path) -> Result<(), WorkError> {
        let bucket = self.path.parent().expect("checkout repository bucket");
        let trash = entry.parent().expect("checkout trash root");
        for directory in [entry, trash, bucket, self.worktrees.root.path()] {
            nucleus_core::durability::sync_all(&fs::File::open(directory)?)?;
        }
        Ok(())
    }

    fn cleanup_trash(&self) -> Result<Option<PathBuf>, WorkError> {
        let Some(target) = self.cleanup else {
            return Ok(None);
        };
        self.worktrees.root.verify()?;
        let Some(root) = self.trash_root()? else {
            return Ok(None);
        };
        let device = root.metadata()?.dev();
        let prefix = self.trash_prefix();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if trash_name(name).is_none_or(|(task, _)| task != prefix) {
                continue;
            }
            let path = entry.path();
            let entry_info = path.symlink_metadata()?;
            if !entry_info.is_dir()
                || entry_info.dev() != device
                || !missing(&path.with_extension("pending"))?
            {
                continue;
            }
            let moved = path.join(TRASH_CHECKOUT);
            if !missing(&moved)? {
                let info = moved.symlink_metadata()?;
                if info.dev() == device
                    && checkout_object(&info) == Some(target.object)
                    && verified_trash_stamp(
                        &path.join(TRASH_MARKER),
                        name,
                        &entry_info,
                        Some(&info),
                    )
                    .is_some()
                {
                    return Ok(Some(path));
                }
            }
        }
        Ok(None)
    }

    fn retire_prunable_registration<'a>(
        &'a self,
        expected: Option<(&Path, RegistrationStamp)>,
        admission: &mut RetirementAdmission<'a, '_>,
    ) -> Result<Retirement, WorkError> {
        self.worktrees.root.verify()?;
        if !missing(&self.path)? {
            return Ok(Retirement::Retained);
        }
        if expected.is_none()
            && let Some(entry) = self.pending_trash()?
        {
            return self.settle_pending(&entry, None, admission);
        }
        if self.cleanup.is_some() {
            let Some(entry) = self.cleanup_trash()? else {
                return Ok(Retirement::Retained);
            };
            // Persist the final rename before removing the Git registration.
            self.sync_cleanup_trash(&entry)?;
        }
        let repository_link = self.repository.join(".git");
        let repository_stamp = path_stamp(&repository_link)?;
        let Some((admin, head, registration)) = self.prunable_identity()? else {
            return if missing(&self.path)? {
                self.confirm_retirement(admission, Retirement::Absent)
            } else {
                Ok(Retirement::Retained)
            };
        };
        if expected.is_some_and(|(path, stamp)| path != admin || stamp != registration) {
            return Ok(Retirement::Retained);
        }
        Self::require_unlocked(&admin)?;
        let common = admin
            .parent()
            .and_then(Path::parent)
            .ok_or(WorkError::WrongCheckout)?;
        let common_identity = || -> Result<_, WorkError> {
            Ok(path_stamp(common)?.map(|(device, inode, _, _)| (device, inode)))
        };
        let common_id = common_identity()?.ok_or(WorkError::WrongCheckout)?;
        let mut command = self.registration_removal(common);
        let verify = || {
            Ok(path_stamp(&repository_link)? == repository_stamp
                && common_identity()? == Some(common_id)
                && unlocked_registration(Some((&admin, registration)))?
                && missing(&self.path)?)
        };
        let outcome = self.retirement_step(admission, verify, || {
            if self.admin_head(&admin)? != head || !verify()? {
                return Ok(Retirement::Retained);
            }
            let child = command.spawn().map_err(|error| {
                self.removal_error(GitFailure::Unavailable {
                    code: GitFailureCode::CommandUnavailable,
                    detail: redact_git_detail(&self.worktrees.redactor, &error.to_string(), None),
                })
            })?;
            self.wait_for_registration_removal(child)?;
            Ok(Retirement::Removed)
        })?;
        if outcome != Retirement::Removed {
            return Ok(outcome);
        }
        self.worktrees.root.verify()?;
        if self.find_worktree_admin(common)?.is_some()
            || common_identity()? != Some(common_id)
            || (common != repository_link && path_stamp(&repository_link)? != repository_stamp)
            || !missing(&self.path)?
        {
            return Ok(Retirement::Retained);
        }
        self.confirm_retirement(admission, Retirement::Removed)
    }

    fn registration_removal(&self, common: &Path) -> Command {
        let mut command = Command::new("git");
        command
            // Pin the verified common directory as cwd at spawn.
            .current_dir(common)
            .args(["--git-dir=.", "worktree", "remove", "--"])
            .arg(&self.path);
        self.worktrees.policy.isolate(&mut command);
        command
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            // For an absent path Git skips status. If a checkout reappears,
            // make Git's unforced cleanliness check refuse even a clean tree.
            .env("GIT_INDEX_FILE", "/dev/null")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0);
        command
    }

    fn wait_for_registration_removal(&self, mut child: Child) -> Result<(), WorkError> {
        let code = GitFailureCode::CommandUnavailable;
        let mut detail = Vec::new();
        let status = wait_for_removal(&mut child, &mut detail, self.worktrees.git_timeout);
        if status.is_err() {
            if let Some(group) = Pid::from_raw(child.id().cast_signed()) {
                let _ = kill_process_group(group, Signal::KILL);
            }
            // The custody outlives the process, even when reaping stalls.
            let _ = child.wait();
        }
        match status {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => {
                let detail = if detail.is_empty() {
                    status.to_string()
                } else {
                    redact_git_detail(
                        &self.worktrees.redactor,
                        &String::from_utf8_lossy(&detail),
                        None,
                    )
                };
                Err(self.removal_error(GitFailure::Refused { code, detail }))
            }
            Err(error) if error.kind() == ErrorKind::TimedOut => {
                Err(self.removal_error(GitFailure::TimedOut {
                    code,
                    after: self.worktrees.git_timeout,
                }))
            }
            Err(error) => Err(self.removal_error(GitFailure::Unavailable {
                code,
                detail: redact_git_detail(&self.worktrees.redactor, &error.to_string(), None),
            })),
        }
    }

    fn removal_error(&self, source: GitFailure) -> WorkError {
        self.git_failure(
            &self.repository,
            GitOperation::Other,
            "git worktree remove".into(),
            source,
        )
    }

    /// Allocate the task branch at a known commit. An existing owned checkout
    /// is adopted on retry, including any work in it.
    ///
    /// # Errors
    /// Returns an error if the path is occupied, the branch points elsewhere,
    /// or Git cannot allocate the checkout.
    pub fn allocate(&self, start: &Head) -> Result<Workspace, WorkError> {
        let existing = self.observe()?;
        if existing != Workspace::Absent {
            self.copy_local_agent_env()?;
            return Ok(existing);
        }
        if self.pending_trash()?.is_some() {
            return Err(WorkError::WrongCheckout);
        }
        if let Some((admin, _, _)) = self.prunable_identity()? {
            Self::require_unlocked(&admin)?;
            let _step = self.admit()?;
            self.remove(&["--force"])?;
        }
        let parent = self.path.parent().ok_or(WorkError::InvalidPath)?;
        let bucket = parent
            .strip_prefix(self.worktrees.root.path())
            .map_err(|_| WorkError::WrongCheckout)?;
        {
            let _step = self.admit()?;
            self.worktrees.root.ensure_child(bucket)?;
        }
        let path = self.path.to_str().ok_or(WorkError::InvalidPath)?;
        let args = match self.branch_head()? {
            None => vec!["worktree", "add", "-b", &self.branch, path, start.as_str()],
            Some(head) if head == *start => vec!["worktree", "add", path, &self.branch],
            Some(_) => return Err(WorkError::WrongBranchHead),
        };
        {
            let _step = self.admit()?;
            self.git(&self.repository, &args)?;
        }
        let workspace = self.observe()?;
        if workspace != Workspace::Absent {
            self.copy_local_agent_env()?;
        }
        Ok(workspace)
    }

    fn copy_local_agent_env(&self) -> Result<(), WorkError> {
        let destination = self.path.join(LOCAL_AGENT_ENV);
        match fs::symlink_metadata(&destination) {
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        let source = self.repository.join(LOCAL_AGENT_ENV);
        let metadata = match fs::metadata(&source) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "registered local agent environment is not a file",
            )
            .into());
        }

        let mut source = fs::File::open(source)?;
        let mut staged = tempfile::NamedTempFile::new_in(&self.path)?;
        std::io::copy(&mut source, &mut staged)?;
        staged.as_file().set_permissions(metadata.permissions())?;
        if let Err(error) = staged.persist_noclobber(&destination)
            && error.error.kind() != ErrorKind::AlreadyExists
        {
            return Err(error.error.into());
        }
        Ok(())
    }

    /// Quarantine an interrupted initialization and retire its observed branch tip.
    /// The caller holds the task fence and verifies that no role has been sent.
    ///
    /// # Errors
    /// Returns an error if the registration, initialization marker, index or
    /// branch has changed, or if the original directory cannot be renamed.
    pub fn quarantine_initialization(&self, time_ms: u64) -> Result<(), WorkError> {
        {
            let _step = self.admit()?;
            self.worktrees.scratch.ensure_child(Path::new(QUARANTINE))?;
        }
        let root = self.worktrees.scratch.path().join(QUARANTINE);
        let pending = root.join(format!(".{}.pending", self.branch));
        if !missing(&pending)? {
            return Err(WorkError::QuarantinePending);
        }
        let metadata = self.path.symlink_metadata()?;
        if !metadata.is_dir() || self.path.canonicalize()? != self.path {
            return Err(WorkError::WrongCheckout);
        }
        let identity = self.owned_identity()?;
        let admin = self.admin_directory(identity.common_dir())?;
        let backlink = read_small_regular_file(&admin.join("gitdir"))?;
        if !initializing(&admin)?
            || !missing(&admin.join("index"))?
            || admin.join(backlink.trim_end_matches('\n')).canonicalize()? != self.path.join(".git")
        {
            return Err(WorkError::WrongCheckout);
        }

        let name = format!("{}-{time_ms}", &self.branch["ns-".len()..]);
        let destination = root.join(&name);
        {
            let _step = self.admit()?;
            let mut marker = fs::File::create_new(&pending)?;
            marker.write_all(quarantine_stamp(&name, &metadata).as_bytes())?;
            nucleus_core::durability::sync_all(&marker)?;
        }
        let moved = self.admit().and_then(|_step| {
            move_directory(&self.path, &destination).map_err(WorkError::QuarantineMove)
        });
        if let Err(error) = moved {
            // Nothing moved, so only this attempt's unused marker is removed.
            let _ = fs::remove_file(&pending);
            return Err(error);
        }
        // Past the move, a refused step leaves the marker for the owner to check.
        {
            let _step = self.admit()?;
            fs::hard_link(&pending, destination.join(QUARANTINE_MARKER))?;
        }
        if !missing(&self.path)? {
            return Err(WorkError::WrongCheckout);
        }
        {
            // The task fence excludes allocation. Git validates the named registration.
            let _step = self.admit()?;
            self.remove(&["--force", "--force"])?;
        }
        let branch = format!("refs/heads/{}", self.branch);
        let head = identity.head_oid();
        let found = self.git(&self.repository, &["for-each-ref", QUARANTINE_REF, &branch])?;
        if !found.is_empty() {
            if found != format!("{branch}\0{head}\0\0") {
                return Err(WorkError::WrongBranchHead);
            }
            let delete = ["update-ref", "--no-deref", "-d", &branch, head];
            let _step = self.admit()?;
            self.git(&self.repository, &delete)?;
        }
        let _step = self.admit()?;
        fs::remove_file(pending)?;
        Ok(())
    }

    /// Check that the registered integration checkout has no tracked changes.
    ///
    /// # Errors
    /// Returns an error if Git cannot inspect the checkout.
    pub fn integration_clean(&self) -> Result<bool, WorkError> {
        self.clean_contents(&self.repository, None, "--untracked-files=no")
    }

    fn clean_contents(
        &self,
        root: &Path,
        admin: Option<&Path>,
        untracked: &str,
    ) -> Result<bool, WorkError> {
        match self.git_with_worktree(
            root,
            admin,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                untracked,
                "--ignore-submodules=none",
            ],
            "git status",
        ) {
            Ok(status) if status.is_empty() => {}
            Ok(_) => return Ok(false),
            // Longhorn reports overflow only after Git succeeds.
            Err(WorkError::Git { source, .. })
                if source.code() == GitFailureCode::OutputTooLarge =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
        Ok(self
            .git_with_worktree(
                root,
                admin,
                &["-c", INDEX_VISIBILITY, "nucleus-index-visibility"],
                "git ls-files -v",
            )?
            .is_empty())
    }

    /// Prove ancestry using the registered Git object store.
    ///
    /// # Errors
    /// Returns an error if either commit or its history is unreadable.
    pub fn contains(&self, ancestor: &Head, tip: &Head) -> Result<bool, WorkError> {
        self.contains_in_graph(ancestor, tip, CommitGraph::Local)
    }

    /// Prove ancestry in the chosen graph using the registered Git object store.
    ///
    /// # Errors
    /// Returns an error if either commit or its history is unreadable.
    pub fn contains_in_graph(
        &self,
        ancestor: &Head,
        tip: &Head,
        graph: CommitGraph,
    ) -> Result<bool, WorkError> {
        let args = [
            "--no-replace-objects",
            "merge-base",
            ancestor.as_str(),
            tip.as_str(),
        ];
        let args = match graph {
            CommitGraph::Local => &args[1..],
            CommitGraph::Original => &args,
        };
        let common = self.git(&self.repository, args)?;
        Ok(common.trim() == ancestor.as_str())
    }

    /// Verify that the pinned commit can be checked out locally.
    ///
    /// # Errors
    /// Returns an error if the commit is missing or cannot be read.
    pub fn require_commit(&self, head: &Head) -> Result<(), WorkError> {
        self.git(
            &self.repository,
            &["cat-file", "-e", &format!("{head}^{{commit}}")],
        )?;
        Ok(())
    }

    /// Recover an absent review checkout at an observed PR head. Fetch the
    /// pull ref if its object is not already present locally.
    /// # Errors
    /// Returns an error if the pull ref or exact head is unavailable.
    pub fn allocate_review(&self, head: &Head, pull: i32) -> Result<Workspace, WorkError> {
        self.worktrees.root.verify()?;
        let commit = format!("{}^{{commit}}", head.as_str());
        if self
            .git(&self.repository, &["cat-file", "-e", &commit])
            .is_err()
        {
            let reference = format!("refs/pull/{pull}/head");
            let _step = self.admit()?;
            self.git(
                &self.repository,
                &[
                    "fetch",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "origin",
                    &reference,
                ],
            )?;
        }
        self.allocate(head)
    }

    /// Return the exact head only for a checkout containing solely unstaged
    /// tracked deletions. The caller still needs independent publication evidence.
    ///
    /// # Errors
    /// Returns a Git or custody error if the state cannot be verified.
    pub fn deletion_only_head(&self) -> Result<Option<Head>, WorkError> {
        if !missing(&self.path.join(".git"))? {
            if !self.deletion_only_contents(&self.path, None)? {
                return Ok(None);
            }
            return Ok(Some(self.owned_identity()?.head_oid().parse()?));
        }
        let Some((admin, head, _)) = self.prunable_identity()? else {
            return Err(WorkError::WrongCheckout);
        };
        Ok(self
            .deletion_only_contents(&self.path, Some(&admin))?
            .then_some(head))
    }

    fn deletion_only_contents(&self, root: &Path, admin: Option<&Path>) -> Result<bool, WorkError> {
        let scan = |untracked| {
            self.git_with_worktree(
                root,
                admin,
                &["-c", DELETIONS_ONLY, "nucleus-deletions-only", untracked],
                "git status for tracked deletions",
            )
            .map(|output| output == "deletions")
        };
        if scan("all")? {
            return Ok(true);
        }
        Ok(if let Some(admin) = admin {
            missing(&root.join(".git"))?
                && missing(&root.join(".gitignore"))?
                && scan("no")?
                && !self.untracked_with_head_gitignore(root, admin)?
        } else {
            false
        })
    }

    fn untracked_with_head_gitignore(&self, root: &Path, admin: &Path) -> Result<bool, WorkError> {
        let admin_str = admin.to_str().ok_or(WorkError::InvalidPath)?;
        let ignore = match self.git(
            &self.repository,
            &["--git-dir", admin_str, "cat-file", "-p", "HEAD:.gitignore"],
        ) {
            Ok(ignore) => ignore,
            Err(WorkError::Git {
                source: GitFailure::Refused { .. } | GitFailure::Unavailable { .. },
                ..
            }) => return Ok(true),
            Err(error) => return Err(error),
        };
        // Declare custody first so it also covers the tempfile's destructor.
        let _custody = self.admit()?;
        self.worktrees.scratch.ensure()?;
        let mut temp = tempfile::NamedTempFile::new_in(self.worktrees.scratch.path())?;
        temp.write_all(ignore.as_bytes())?;
        temp.flush()?;
        let exclude = temp.path().to_str().ok_or(WorkError::InvalidPath)?;
        match self.git_with_worktree(
            root,
            Some(admin),
            &[
                "ls-files",
                "--others",
                "--exclude-standard",
                "--exclude-from",
                exclude,
            ],
            "git ls-files --others",
        ) {
            Ok(output) => Ok(!output.is_empty()),
            Err(WorkError::Git { source, .. })
                if source.code() == GitFailureCode::OutputTooLarge =>
            {
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    /// Recheck Git custody and admit the rename and registration removal separately.
    /// An already absent checkout only needs its owned registration removed.
    ///
    /// # Errors
    /// Returns an error if the recheck, guarded mutation or Git removal fails.
    pub fn finish_retirement_guarded<'a>(
        &'a self,
        initial: Workspace,
        published: Option<&Head>,
        admission: impl FnMut(RetirementStep<'a>) -> Result<Option<RetirementPermit<'a>>, WorkError>,
    ) -> Result<Retirement, WorkError> {
        self.finish_retirement(initial, published, false, admission)
    }

    /// Finish guarded closeout retirement with evidence for a locked checkout.
    /// Pass the observed clean checkout's published head, or `None` for absence.
    ///
    /// # Errors
    /// Returns an error if retirement fails or a lock cannot be bound to the owned checkout.
    pub fn finish_closeout_retirement_guarded<'a>(
        &'a self,
        published: Option<&Head>,
        admission: impl FnMut(RetirementStep<'a>) -> Result<Option<RetirementPermit<'a>>, WorkError>,
    ) -> Result<Retirement, WorkError> {
        let initial = published.map_or(Workspace::Absent, |head| Workspace::Clean(head.clone()));
        self.finish_retirement(initial, published, true, admission)
    }

    fn finish_retirement<'a>(
        &'a self,
        initial: Workspace,
        published: Option<&Head>,
        observe_lock: bool,
        mut admission: impl FnMut(RetirementStep<'a>) -> Result<Option<RetirementPermit<'a>>, WorkError>,
    ) -> Result<Retirement, WorkError> {
        if initial == Workspace::Absent || missing(&self.path)? {
            return self.retire_prunable_registration(None, &mut admission);
        }
        let Some(published) = published else {
            return Ok(Retirement::Retained);
        };
        let deletions_only = initial == Workspace::Dirty;
        if matches!(initial, Workspace::Clean(head) if head != *published) {
            return Ok(Retirement::Retained);
        }
        self.retire_to_trash(published, deletions_only, observe_lock, &mut admission)
    }

    /// Move an empty detached terminal task folder (no `.git` and not listed
    /// in `git worktree list`) into same-volume trash under the caller's
    /// admission guard, then admit cleanup of any stale registration separately.
    ///
    /// # Errors
    /// Returns an error if verification, guarded trash move, or cleanup fails.
    pub fn retire_detached_guarded<'a>(
        &'a self,
        mut admission: impl FnMut(RetirementStep<'a>) -> Result<Option<RetirementPermit<'a>>, WorkError>,
    ) -> Result<Retirement, WorkError> {
        if self.cleanup.is_some() {
            return Ok(Retirement::Retained);
        }
        self.worktrees.root.verify()?;
        if missing(&self.path)? {
            return self.retire_prunable_registration(None, &mut admission);
        }
        let metadata = self.path.symlink_metadata()?;
        if !metadata.is_dir() || self.path.canonicalize()? != self.path {
            return Err(WorkError::WrongCheckout);
        }
        let link = self.path.join(".git");
        let empty = || Ok::<_, WorkError>(fs::read_dir(&self.path)?.next().transpose()?.is_none());
        if !missing(&link)? || !empty()? {
            return Ok(Retirement::Retained);
        }
        let repository_link = self.repository.join(".git");
        let repository_stamp = path_stamp(&repository_link)?;
        let repository = self.retirement_repository()?;
        let registrations = repository.common_dir().join("worktrees");
        let registrations_stamp = path_stamp(&registrations)?;
        if self.listed_in_worktrees(&repository)? {
            return Ok(Retirement::Retained);
        }
        // A Git worktree add creates an admin entry and a repair of an existing
        // registration needs the checkout's .git link. Check these at the move.
        self.retire_via_trash(&metadata, None, &mut admission, || {
            Ok(missing(&link)?
                && path_stamp(&repository_link)? == repository_stamp
                && path_stamp(&registrations)? == registrations_stamp
                && empty()?)
        })
    }

    fn retire_to_trash<'a>(
        &'a self,
        published: &Head,
        deletions_only: bool,
        observe_lock: bool,
        admission: &mut RetirementAdmission<'a, '_>,
    ) -> Result<Retirement, WorkError> {
        let metadata = self.path.symlink_metadata()?;
        if self
            .cleanup
            .is_some_and(|target| checkout_object(&metadata) != Some(target.object))
        {
            return Ok(Retirement::Retained);
        }
        let link = self.path.join(".git");
        let link_stamp = path_stamp(&link)?;
        let (admin, head, registration) =
            self.prunable_identity()?.ok_or(WorkError::WrongCheckout)?;
        if head != *published {
            return Ok(Retirement::Retained);
        }
        if let Err(error) = Self::require_unlocked(&admin) {
            if observe_lock
                && matches!(error, WorkError::Locked)
                && let Some(object) = checkout_object(&metadata)
                && self.admin_head(&admin)? == *published
                && self.retained_entry()? == CheckoutEntry::Identified(object)
                && path_stamp(&link)? == link_stamp
                && registration_stamp(&admin)? == registration
                && admin.join("locked").symlink_metadata()?.is_file()
            {
                return Ok(Retirement::Locked(object));
            }
            return Err(error);
        }
        self.retire_via_trash(
            &metadata,
            Some(PublishedCheckout {
                admin: &admin,
                stamp: registration,
                head: published,
                deletions_only,
            }),
            admission,
            || Ok(path_stamp(&link)? == link_stamp),
        )
    }

    fn retire_via_trash<'a>(
        &'a self,
        checkout_info: &fs::Metadata,
        published: Option<PublishedCheckout<'_>>,
        admission: &mut RetirementAdmission<'a, '_>,
        recheck: impl Fn() -> Result<bool, WorkError>,
    ) -> Result<Retirement, WorkError> {
        {
            let _step = self.admit()?;
            self.worktrees.root.ensure_child(Path::new(TRASH))?;
        }
        let device = self.worktrees.root.path().metadata()?.dev();
        let trash_root = self.worktrees.root.path().join(TRASH);
        let trash_info = trash_root.symlink_metadata()?;
        if !trash_info.is_dir()
            || trash_info.dev() != device
            || !checkout_info.is_dir()
            || checkout_info.dev() != device
        {
            return Err(WorkError::WrongCheckout);
        }

        let staging = self.admit()?;
        let prefix = format!("{}-{}-", self.trash_prefix(), unix_now_ms());
        let entry = tempfile::Builder::new()
            .prefix(&prefix)
            .tempdir_in(trash_root)?
            .keep();
        let moved = entry.join(TRASH_CHECKOUT);
        // Keep relative Git links at the original depth until proof completes.
        // The sibling also prevents pruning the entry while its proof is owed.
        let pending = entry.with_extension("pending");
        let target = if published.is_some() {
            &pending
        } else {
            &moved
        };
        let expected = published.as_ref().map(PublishedCheckout::registration);
        let entry_info = entry.symlink_metadata()?;
        let entry_is_ours = || -> Result<bool, WorkError> {
            Ok(path_stamp(&entry)?.is_some_and(|(device, inode, ..)| {
                (device, inode) == (entry_info.dev(), entry_info.ino())
            }) && entry.canonicalize()? == entry)
        };
        let marker_path = entry.join(TRASH_MARKER);
        let name = entry
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or(WorkError::WrongCheckout)?;
        let proof = trash_stamp(name, &entry_info, checkout_info);
        let result = (|| {
            let mut marker = fs::File::create_new(&marker_path)?;
            marker.write_all(proof.as_bytes())?;
            nucleus_core::durability::sync_all(&marker)?;
            if self.cleanup.is_some() {
                // The reservation must survive a crash after the first rename.
                self.sync_cleanup_trash(&entry)?;
            }
            drop(staging);
            self.retirement_step(
                admission,
                || {
                    Ok(path_stamp(&self.path)? == Some(stamp(checkout_info))
                        && self.path.canonicalize()? == self.path
                        && recheck()?
                        && unlocked_registration(expected)?
                        && entry_is_ours()?
                        && owns_stamp(&marker_path, &proof))
                },
                || {
                    move_directory(&self.path, target)?;
                    if self.cleanup.is_some() {
                        self.sync_cleanup_trash(&entry)?;
                    }
                    Ok(Retirement::Removed)
                },
            )
        })();
        if !matches!(result, Ok(Retirement::Removed)) {
            if let Ok(_cleanup) = self.admit()
                && matches!(entry_is_ours(), Ok(true))
                && owns_stamp(&marker_path, &proof)
                && matches!(missing(target), Ok(true))
            {
                clear_trash_marker(&entry);
            }
            return result;
        }
        let registration = if let Some(proof) = published {
            self.verify_pending(&entry)?;
            let checked = self.pending_matches(&pending, proof);
            let approval = matches!(checked, Ok(true)).then_some(proof);
            let outcome = self.settle_pending(&entry, approval, admission)?;
            checked?;
            if outcome != Retirement::Removed {
                return Ok(outcome);
            }
            expected
        } else {
            None
        };
        match self.retire_prunable_registration(registration, admission)? {
            Retirement::Absent => Ok(Retirement::Removed),
            outcome => Ok(outcome),
        }
    }

    fn trash_prefix(&self) -> String {
        let bucket = self
            .path
            .parent()
            .and_then(Path::file_name)
            .expect("checkout repository bucket");
        let prefix = format!("{}-{}", bucket.to_string_lossy(), self.task());
        match self.cleanup {
            Some(target) => format!("{prefix}~{}", target.obligation),
            None => prefix,
        }
    }

    fn trash_root(&self) -> Result<Option<PathBuf>, WorkError> {
        let root = self.worktrees.root.path().join(TRASH);
        if missing(&root)? {
            return Ok(None);
        }
        if root.canonicalize()? != root
            || root.metadata()?.dev() != self.worktrees.root.path().metadata()?.dev()
        {
            return Err(WorkError::WrongCheckout);
        }
        Ok(Some(root))
    }

    fn pending_trash(&self) -> Result<Option<PathBuf>, WorkError> {
        let Some(root) = self.trash_root()? else {
            return Ok(None);
        };
        let prefix = self.trash_prefix();
        let mut pending = None;
        for entry in fs::read_dir(&root)? {
            let name = entry?.file_name();
            let Some(name) = name.to_str().and_then(|name| name.strip_suffix(".pending")) else {
                continue;
            };
            if trash_name(name).is_some_and(|(task, _)| task == prefix)
                && pending.replace(root.join(name)).is_some()
            {
                return Err(WorkError::WrongCheckout);
            }
        }
        Ok(pending)
    }

    fn verify_pending(&self, entry: &Path) -> Result<(), WorkError> {
        let device = self.worktrees.root.path().metadata()?.dev();
        let pending = entry.with_extension("pending").symlink_metadata()?;
        let info = entry.symlink_metadata()?;
        let name = entry
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or(WorkError::WrongCheckout)?;
        if !pending.is_dir()
            || !info.is_dir()
            || pending.dev() != device
            || info.dev() != device
            || self
                .cleanup
                .is_some_and(|target| checkout_object(&pending) != Some(target.object))
            || entry.canonicalize()? != entry
            || verified_trash_stamp(&entry.join(TRASH_MARKER), name, &info, Some(&pending))
                .is_none()
        {
            return Err(WorkError::WrongCheckout);
        }
        Ok(())
    }

    fn settle_pending<'a>(
        &'a self,
        entry: &Path,
        approval: Option<PublishedCheckout<'_>>,
        admission: &mut RetirementAdmission<'a, '_>,
    ) -> Result<Retirement, WorkError> {
        let registration = approval.as_ref().map(PublishedCheckout::registration);
        let verify = || {
            if !missing(&self.path)? || !unlocked_registration(registration)? {
                return Ok(false);
            }
            self.verify_pending(entry)?;
            let bucket = self.path.parent().expect("checkout repository bucket");
            Ok(approval.is_some() || bucket.canonicalize()? == bucket)
        };
        self.retirement_step(admission, verify, || {
            let pending = entry.with_extension("pending");
            if let Some(proof) = approval {
                if !self.pending_matches(&pending, proof)? || !verify()? {
                    return Ok(Retirement::Retained);
                }
                move_directory(&pending, &entry.join(TRASH_CHECKOUT))?;
                return Ok(Retirement::Removed);
            }
            move_directory(&pending, &self.path)?;
            if self.cleanup.is_some() {
                self.sync_cleanup_trash(entry)?;
            }
            clear_trash_marker(entry);
            Ok(Retirement::Retained)
        })
    }

    fn pending_matches(
        &self,
        pending: &Path,
        proof: PublishedCheckout<'_>,
    ) -> Result<bool, WorkError> {
        let admin = Some(proof.admin);
        let clean = if proof.deletions_only {
            self.deletion_only_contents(pending, admin)?
        } else {
            self.clean_contents(pending, admin, "--untracked-files=all")?
        };
        Ok(clean && self.admin_head(proof.admin)? == *proof.head)
    }

    fn retirement_step<'a>(
        &'a self,
        admission: &mut RetirementAdmission<'a, '_>,
        verify: impl Fn() -> Result<bool, WorkError>,
        mutate: impl FnOnce() -> Result<Retirement, WorkError>,
    ) -> Result<Retirement, WorkError> {
        self.worktrees.root.verify()?;
        if !verify()? {
            return Ok(Retirement::Retained);
        }
        let Some(_permit) = admission(RetirementStep {
            custody: &self.worktrees.custody,
            mutation: true,
        })?
        else {
            return Ok(Retirement::Deferred);
        };
        // Admission proves policy and custody. Recheck disk identity again
        // outside the shared locks before using any of the prepared paths.
        self.worktrees.root.verify()?;
        if !verify()? {
            return Ok(Retirement::Retained);
        }
        mutate()
    }

    fn confirm_retirement<'a>(
        &'a self,
        admission: &mut RetirementAdmission<'a, '_>,
        outcome: Retirement,
    ) -> Result<Retirement, WorkError> {
        let permit = admission(RetirementStep {
            custody: &self.worktrees.custody,
            mutation: false,
        })?;
        Ok(permit.map_or(Retirement::Deferred, |_| outcome))
    }

    fn retirement_repository(&self) -> Result<WorktreeIdentity, WorkError> {
        let repository = self.git_identity(&self.repository)?;
        if repository.root() != self.repository {
            return Err(WorkError::WrongCheckout);
        }
        Ok(repository)
    }

    fn listed_in_worktrees(&self, repository: &WorktreeIdentity) -> Result<bool, WorkError> {
        let listed = match self.git(&self.repository, &["worktree", "list", "--porcelain", "-z"]) {
            Ok(output) => output
                .split('\0')
                .filter_map(|line| line.strip_prefix("worktree "))
                .any(|entry| {
                    let candidate = Path::new(entry);
                    candidate == self.path
                        || candidate.canonicalize().ok().as_deref() == Some(self.path.as_path())
                }),
            Err(WorkError::Git { source, .. })
                if source.code() == GitFailureCode::OutputTooLarge =>
            {
                return Ok(self.find_worktree_admin(repository.common_dir())?.is_some());
            }
            Err(error) => return Err(error),
        };
        Ok(listed || self.find_worktree_admin(repository.common_dir())?.is_some())
    }

    // Asked before each mutation: the work root still verifies and the caller
    // still waits. The guard lasts as long as that one step.
    fn admit(&self) -> Result<Mutation<'_>, WorkError> {
        self.worktrees.root.verify()?;
        Ok(self.worktrees.custody.mutate()?)
    }

    fn require_unlocked(admin: &Path) -> Result<(), WorkError> {
        if initializing(admin)? {
            return Err(WorkError::Initializing);
        }
        if !missing(&admin.join("locked"))? {
            return Err(WorkError::Locked);
        }
        Ok(())
    }

    fn remove(&self, flags: &[&str]) -> Result<(), WorkError> {
        let mut args = vec!["worktree", "remove"];
        args.extend_from_slice(flags);
        args.extend(["--", self.path.to_str().ok_or(WorkError::InvalidPath)?]);
        self.git(&self.repository, &args)?;
        Ok(())
    }

    fn owned_identity(&self) -> Result<WorktreeIdentity, WorkError> {
        let checkout = self.git_identity(&self.path)?;
        let repository = self.git_identity(&self.repository)?;
        if checkout.root() != self.path
            || repository.root() != self.repository
            || !checkout.same_repository(&repository)
            || checkout.branch() != Some(self.branch.as_str())
        {
            return Err(WorkError::WrongCheckout);
        }
        Ok(checkout)
    }

    fn prunable_identity(&self) -> Result<Option<(PathBuf, Head, RegistrationStamp)>, WorkError> {
        let repository = self.retirement_repository()?;
        let Some((admin, registration)) = self.find_worktree_admin(repository.common_dir())? else {
            return Ok(None);
        };
        if !missing(&self.path.join(".git"))?
            && self.admin_directory(repository.common_dir())? != admin
        {
            return Err(WorkError::WrongCheckout);
        }
        if initializing(&admin)? {
            return Err(WorkError::Initializing);
        }
        if missing(&admin.join("index"))? {
            return Err(WorkError::MissingIndex);
        }
        let commondir = read_small_regular_file(&admin.join("commondir"))?;
        let resolved_common = admin
            .join(commondir.trim_end_matches('\n'))
            .canonicalize()?;
        if resolved_common != repository.common_dir() {
            return Err(WorkError::WrongCheckout);
        }
        if let Some(expected_fs) = repository.common_dir_filesystem_id() {
            let meta = resolved_common.metadata()?;
            if (meta.dev(), meta.ino()) != (expected_fs.device, expected_fs.inode) {
                return Err(WorkError::WrongCheckout);
            }
        }
        let admin_str = admin.to_str().ok_or(WorkError::InvalidPath)?;
        let branch = match self.git(
            &self.repository,
            &[
                "--git-dir",
                admin_str,
                "symbolic-ref",
                "--quiet",
                "--short",
                "HEAD",
            ],
        ) {
            Ok(branch) => branch,
            Err(WorkError::Git {
                source: GitFailure::Refused { .. },
                ..
            }) => return Err(WorkError::WrongCheckout),
            Err(error) => return Err(error),
        };
        if branch.trim_end_matches('\n') != self.branch {
            return Err(WorkError::WrongCheckout);
        }
        let head = self.admin_head(&admin)?;
        if registration_stamp(&admin)? != registration {
            return Err(WorkError::WrongCheckout);
        }
        Ok(Some((admin, head, registration)))
    }

    fn admin_head(&self, admin: &Path) -> Result<Head, WorkError> {
        let admin = admin.to_str().ok_or(WorkError::InvalidPath)?;
        Ok(self
            .git(
                &self.repository,
                &["--git-dir", admin, "rev-parse", "--verify", "HEAD"],
            )?
            .trim_end_matches('\n')
            .parse()?)
    }

    fn find_worktree_admin(
        &self,
        common: &Path,
    ) -> Result<Option<(PathBuf, RegistrationStamp)>, WorkError> {
        let worktrees_dir = common.join("worktrees");
        if missing(&worktrees_dir)? {
            return Ok(None);
        }
        let worktrees_meta = worktrees_dir.symlink_metadata()?;
        if !worktrees_meta.is_dir() || worktrees_dir.canonicalize()? != worktrees_dir {
            return Err(WorkError::WrongCheckout);
        }
        let path_absent = missing(&self.path)?;
        let mut found = None;
        for entry in fs::read_dir(&worktrees_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let candidate = entry.path();
            let gitdir_path = candidate.join("gitdir");
            if missing(&gitdir_path)? {
                continue;
            }
            let backlink = read_small_regular_file(&gitdir_path)?;
            let target = candidate.join(backlink.trim_end_matches('\n'));
            if target.file_name() != Some(OsStr::new(".git")) {
                continue;
            }
            let Some(parent) = target.parent() else {
                continue;
            };
            let matches = if path_absent {
                parent == self.path
                    || (parent.file_name() == self.path.file_name()
                        && parent
                            .parent()
                            .map(Path::canonicalize)
                            .transpose()?
                            .as_deref()
                            == self.path.parent())
            } else {
                parent.canonicalize().ok().as_deref() == Some(self.path.as_path())
            };
            if matches {
                let registration = registration_stamp(&candidate)?;
                if read_small_regular_file(&gitdir_path)? != backlink
                    || found.replace((candidate, registration)).is_some()
                {
                    return Err(WorkError::WrongCheckout);
                }
            }
        }
        Ok(found)
    }

    fn admin_directory(&self, common: &Path) -> Result<PathBuf, WorkError> {
        let link = read_small_regular_file(&self.path.join(".git"))?;
        let directory = link
            .trim_end_matches('\n')
            .strip_prefix("gitdir: ")
            .ok_or(WorkError::WrongCheckout)?;
        let directory = self.path.join(directory).canonicalize()?;
        if directory.parent() != Some(common.join("worktrees").as_path()) {
            return Err(WorkError::WrongCheckout);
        }
        Ok(directory)
    }

    fn git_with_worktree(
        &self,
        root: &Path,
        admin: Option<&Path>,
        args: &[&str],
        label: &str,
    ) -> Result<String, WorkError> {
        let mut command = Vec::new();
        if let Some(admin) = admin {
            command.extend([
                "--git-dir",
                admin.to_str().ok_or(WorkError::InvalidPath)?,
                "--work-tree",
                root.to_str().ok_or(WorkError::InvalidPath)?,
            ]);
        }
        command.extend_from_slice(args);
        self.git_named(root, &command, label.into())
    }

    fn git_identity(&self, directory: &Path) -> Result<WorktreeIdentity, WorkError> {
        self.worktrees
            .git
            .worktree_identity(directory)
            .map_err(|error| {
                self.git_failure(
                    directory,
                    GitOperation::Other,
                    "git rev-parse / symbolic-ref".into(),
                    error,
                )
            })
    }

    fn git(&self, directory: &Path, args: &[&str]) -> Result<String, WorkError> {
        self.git_named(directory, args, format!("git {args:?}"))
    }

    fn git_named(
        &self,
        directory: &Path,
        args: &[&str],
        command: String,
    ) -> Result<String, WorkError> {
        let (operation, timeout) = match args {
            ["fetch", ..] => (GitOperation::Fetch, self.worktrees.git_timeout),
            ["worktree", "add", ..] => (GitOperation::Add, WORKTREE_TIMEOUT),
            ["--no-optional-locks", "status", ..]
            | [
                "--git-dir",
                _,
                "--work-tree",
                _,
                "--no-optional-locks",
                "status",
                ..,
            ] => (GitOperation::Status, self.worktrees.git_timeout),
            _ => (GitOperation::Other, self.worktrees.git_timeout),
        };
        self.worktrees
            .git
            .run(directory, args, GitFailureCode::CommandUnavailable, timeout)
            .map_err(|error| self.git_failure(directory, operation, command, error))
    }

    fn git_failure(
        &self,
        directory: &Path,
        operation: GitOperation,
        command: String,
        source: GitFailure,
    ) -> WorkError {
        WorkError::Git {
            operation,
            command,
            directory: directory.into(),
            repository: self.repository.clone(),
            source,
        }
    }
}

fn wait_for_removal(
    child: &mut Child,
    detail: &mut Vec<u8>,
    timeout: Duration,
) -> std::io::Result<ExitStatus> {
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("missing Git stderr"))?;
    fcntl_setfl(&stderr, OFlags::NONBLOCK)?;
    let deadline = Instant::now() + timeout;
    loop {
        drain_stderr(&mut stderr, detail)?;
        if let Some(status) = child.try_wait()? {
            drain_stderr(&mut stderr, detail)?;
            return Ok(status);
        }
        if Instant::now() >= deadline {
            return Err(ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn drain_stderr(
    stderr: &mut std::process::ChildStderr,
    detail: &mut Vec<u8>,
) -> std::io::Result<()> {
    let mut buf = [0; 4096];
    loop {
        match stderr.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(len) => {
                detail.extend_from_slice(&buf[..len.min(8192usize.saturating_sub(detail.len()))]);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}

fn read_small_regular_file(path: &Path) -> Result<String, WorkError> {
    let bytes = read_regular_file(path, 8192)?.ok_or(WorkError::WrongCheckout)?;
    String::from_utf8(bytes).map_err(|_| WorkError::WrongCheckout)
}

fn missing(path: &Path) -> Result<bool, WorkError> {
    Ok(path_stamp(path)?.is_none())
}

fn initializing(admin: &Path) -> Result<bool, WorkError> {
    let lock = admin.join("locked");
    match read_regular_file(&lock, 13) {
        Ok(Some(bytes)) => Ok(matches!(
            bytes.as_slice(),
            b"initializing" | b"initializing\n"
        )),
        Ok(None) => Ok(false),
        Err(error)
            if error.kind() == ErrorKind::NotFound
                || error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) =>
        {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod trash_batch_tests {
    use super::*;

    #[test]
    fn interrupted_batch_keeps_directory_for_a_later_pass() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("file"), b"data").unwrap();
        let directory = fs::File::open(root.path()).unwrap();
        let device = directory.metadata().unwrap().dev();
        let mut reclaimed_bytes = 0;
        assert!(
            !remove_trash_tree(
                &directory,
                device,
                Some(Instant::now()),
                &mut reclaimed_bytes,
            )
            .unwrap()
        );
        assert!(nested.join("file").exists());
        assert_eq!(reclaimed_bytes, 0);
        assert!(
            remove_trash_tree(
                &directory,
                device,
                Some(Instant::now() + Duration::from_secs(10)),
                &mut reclaimed_bytes,
            )
            .unwrap()
        );
        assert!(!nested.exists());
        assert_eq!(reclaimed_bytes, 4);
    }
    fn owned_entry(root: &Path, name: &str) -> PathBuf {
        let entry = root.join(name);
        let checkout = entry.join(TRASH_CHECKOUT);
        fs::create_dir_all(&checkout).unwrap();
        fs::write(checkout.join("file"), b"data").unwrap();
        let proof = trash_stamp(
            name,
            &fs::metadata(&entry).unwrap(),
            &fs::metadata(&checkout).unwrap(),
        );
        fs::write(entry.join(TRASH_MARKER), proof).unwrap();
        entry
    }

    #[test]
    fn cursor_revisits_partial_deletions_and_advances_past_slow_failures() {
        let home = tempfile::tempdir().unwrap();
        let settings = nucleus_store::SettingsFile::open(home.path()).unwrap();
        settings
            .configure(&settings.read().unwrap(), |current| current.enabled = true)
            .unwrap();
        let storage = settings.storage().unwrap();
        storage.work().ensure().unwrap();
        let trash = storage.work().path().join(TRASH);
        fs::create_dir(&trash).unwrap();
        let first = owned_entry(&trash, "first-1-a");
        let second = owned_entry(&trash, "second-2-b");
        fs::create_dir(first.join("checkout/nested")).unwrap();
        fs::write(first.join("checkout/nested/file"), b"more data").unwrap();
        std::os::unix::fs::symlink(second.join("checkout/file"), first.join("checkout/link"))
            .unwrap();
        let mut cursor = TrashPruneCursor::default();
        let batch = prune_trash_batch_with_budget(
            storage.work(),
            u64::MAX,
            &mut cursor,
            &mut |_| true,
            Duration::ZERO,
        )
        .unwrap();
        assert!(batch.more && batch.failures.is_empty());
        assert_eq!((batch.removed_entries, batch.reclaimed_bytes), (0, 0));
        assert!(first.join("checkout/file").exists());
        let batch = prune_trash_batch(storage.work(), u64::MAX, &mut cursor, |_| true).unwrap();
        assert!(batch.more && !first.exists());
        assert_eq!((batch.removed_entries, batch.reclaimed_bytes), (1, 13));
        assert!(second.join("checkout/file").is_file());

        // Turn the older entry into an unremovable entry whose failure consumes the budget.
        let first = owned_entry(&trash, "first-1-a");
        fs::remove_dir_all(first.join(TRASH_CHECKOUT)).unwrap();
        fs::write(first.join("unexpected"), b"keep").unwrap();
        cursor = TrashPruneCursor::default();
        let batch = prune_trash_batch_with_budget(
            storage.work(),
            u64::MAX,
            &mut cursor,
            &mut |_| true,
            Duration::ZERO,
        )
        .unwrap();
        assert!(batch.more);
        assert_eq!(batch.failures.len(), 1);
        let batch = prune_trash_batch(storage.work(), u64::MAX, &mut cursor, |_| true).unwrap();
        assert!(batch.more && !second.exists());
        assert!(first.join(TRASH_MARKER).exists());
        let wrap = prune_trash_batch(storage.work(), u64::MAX, &mut cursor, |_| true).unwrap();
        assert!(!wrap.more);
        let retry = prune_trash_batch(storage.work(), u64::MAX, &mut cursor, |_| true).unwrap();
        assert_eq!(retry.failures.len(), 1);
        assert!(
            !retry.more,
            "a persistent error must back off after scanning the queue"
        );
    }

    #[test]
    fn pruning_removes_one_oldest_entry_per_pass_and_keeps_the_rest() {
        let home = tempfile::tempdir().unwrap();
        let settings = nucleus_store::SettingsFile::open(home.path()).unwrap();
        settings
            .configure(&settings.read().unwrap(), |current| current.enabled = true)
            .unwrap();
        let storage = settings.storage().unwrap();
        storage.work().ensure().unwrap();
        let trash = storage.work().path().join(TRASH);
        fs::create_dir(&trash).unwrap();
        // Names sort oldest-first by their embedded timestamp.
        let entries = [
            owned_entry(&trash, "one-1-a"),
            owned_entry(&trash, "two-2-b"),
            owned_entry(&trash, "three-3-c"),
        ];
        for (removed, entry) in entries.iter().enumerate() {
            prune_trash(storage.work(), u64::MAX, |_| true).unwrap();
            assert!(!entry.exists(), "the oldest entry must be removed first");
            for survivor in &entries[removed + 1..] {
                assert!(survivor.is_dir(), "{survivor:?} must survive this pass");
            }
            assert_eq!(
                fs::read_dir(&trash).unwrap().count(),
                entries.len() - removed - 1
            );
        }
    }

    #[test]
    fn wait_for_removal_drains_remaining_stderr_after_exit() {
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "head -c 5000 /dev/zero | tr '\\0' 'x' >&2; printf 'END_MARKER' >&2; exit 1",
            ])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Give the child a moment to write and exit before wait_for_removal polls.
        std::thread::sleep(Duration::from_millis(50));
        let mut detail = Vec::new();
        let status = wait_for_removal(&mut child, &mut detail, Duration::from_secs(5)).unwrap();
        assert!(!status.success());
        assert_eq!(detail.len(), 5010);
        assert!(detail.ends_with(b"END_MARKER"));
    }
}
