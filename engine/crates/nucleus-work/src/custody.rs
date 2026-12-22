use std::{
    fs,
    io::{ErrorKind, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use longhorn_git_workspace::{Git, GitFailureCode, GitPolicy};
use longhorn_redact::Redactor;
use nucleus_core::{Head, Workspace};
use nucleus_store::{EngineStorage, StorageDirectory, StorageError};
use rustix::fs::{CWD, Mode, OFlags, RenameFlags, open, renameat_with};
use sha2::{Digest, Sha256};

use crate::{
    Effigy, EffigyOutcome, WorkError,
    git::{CommitGraph, initializing},
    quarantine::QUARANTINE,
    retire::CleanupTarget,
    trash::{TRASH, trash_name},
};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);

const LOCAL_AGENT_ENV: &str = ".agents.local.env";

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

/// An in-memory request to claim one retirement mutation or confirm its result.
pub struct RetirementStep<'a> {
    pub(super) custody: &'a Custody,
    pub(super) mutation: bool,
}

/// Keeps a claimed mutation in custody until the operation settles.
pub struct RetirementPermit<'a> {
    _mutation: Option<Mutation<'a>>,
}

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

type ReportEffigy = dyn Fn(&str, EffigyOutcome) + Send + Sync;

pub struct Worktrees<'a> {
    pub(super) root: StorageDirectory,
    pub(super) scratch: StorageDirectory,
    pub(super) git: Git<'a>,
    pub(super) policy: &'a dyn GitPolicy,
    pub(super) redactor: Redactor,
    pub(super) custody: Arc<Custody>,
    pub(super) git_timeout: Duration,
    pub(super) effigy: Option<(Arc<Effigy>, Arc<ReportEffigy>)>,
}

pub struct Checkout<'a> {
    pub(super) worktrees: &'a Worktrees<'a>,
    pub(super) repository: PathBuf,
    pub(super) path: PathBuf,
    pub(super) branch: String,
    pub(super) cleanup: Option<CleanupTarget>,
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

/// Derive the candidate reused checkout path `<bucket>/<repository name>-<slot:02>`
/// for a 1-based slot index. Returns `None` if `slot == 0` or the repository name
/// cannot form a safe folder name.
#[must_use]
pub fn reused_checkout_path(root: &Path, repository: &str, slot: u32) -> Option<PathBuf> {
    if slot == 0 {
        return None;
    }
    let name = repository.rsplit('/').next()?;
    if name.is_empty()
        || name.starts_with('.')
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return None;
    }
    let bucket = root.join(hex::encode(Sha256::digest(repository.as_bytes())));
    Some(bucket.join(format!("{name}-{slot:02}")))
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
            effigy: None,
        }
    }

    /// Enable best-effort container retirement on verified checkout disposal.
    #[must_use]
    pub fn with_effigy(
        mut self,
        effigy: Arc<Effigy>,
        report: impl Fn(&str, EffigyOutcome) + Send + Sync + 'static,
    ) -> Self {
        self.effigy = Some((effigy, Arc::new(report)));
        self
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
    /// Always derives the default `ns-<task id>` path rather than looking up a
    /// durably recorded reused checkout path. Callers resolving an ordinary
    /// task's checkout path should use `registered_at` (via `Service::task_checkout`)
    /// instead; this helper is for repository/branch operations and batch or
    /// report-only tasks that always use default names.
    ///
    /// # Errors
    /// Returns an error if the task ID cannot be used.
    pub fn registered(
        &self,
        repository: &Path,
        repository_id: &str,
        task_id: &str,
    ) -> Result<Checkout<'_>, WorkError> {
        self.registered_at(
            repository,
            checkout_path(self.root.path(), repository_id, task_id),
            task_id,
        )
    }

    /// Bind a task to a specific checkout path beneath the work root (for example,
    /// a recorded reused-name checkout).
    ///
    /// # Errors
    /// Returns an error if the task ID is invalid or `path` is outside the work root.
    pub fn registered_at(
        &self,
        repository: &Path,
        path: PathBuf,
        task_id: &str,
    ) -> Result<Checkout<'_>, WorkError> {
        if task_id.is_empty()
            || !task_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(WorkError::InvalidTaskId);
        }
        if !path.starts_with(self.root.path()) || path == self.root.path() {
            return Err(WorkError::WrongCheckout);
        }
        let branch = format!("ns-{task_id}");
        Ok(Checkout {
            worktrees: self,
            repository: repository.into(),
            path,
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
        let effigy = self.worktrees.effigy.clone();
        move |custody| {
            let worktrees = Worktrees {
                root,
                scratch,
                git: Git::new(&policy, redactor.clone()),
                policy: &policy,
                redactor,
                custody,
                git_timeout,
                effigy,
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

    /// Whether the checkout folder is present. A missing folder is `false`; anything
    /// else at the path must be the owned directory, or it belongs elsewhere.
    pub(super) fn present(&self) -> Result<bool, WorkError> {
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

    /// Prove a candidate reused checkout path is free on disk and in Git.
    /// Prunes stale unlocked Git worktree metadata for this path only.
    /// Returns `Ok(false)` when anything occupies the path (folder, worktree
    /// registration, trash entry, quarantined checkout) or cannot be proven free.
    ///
    /// # Errors
    /// Returns an error only if the storage volume itself cannot be verified.
    pub fn prove_reused_slot_free(&self, prior_tasks: &[String]) -> Result<bool, WorkError> {
        self.worktrees.root.verify()?;
        if !missing(&self.path).unwrap_or(false) {
            return Ok(false);
        }
        if !self.trash_free_for_slot(prior_tasks) {
            return Ok(false);
        }
        if !self.quarantine_free_for_slot(prior_tasks) {
            return Ok(false);
        }
        let Ok(repository) = self.retirement_repository() else {
            return Ok(false);
        };
        let common = repository.common_dir();
        match self.find_worktree_admin(common) {
            Ok(Some((admin, _))) => {
                if !missing(&admin.join("locked")).unwrap_or(false)
                    || initializing(&admin).unwrap_or(true)
                {
                    return Ok(false);
                }
                let Ok(_step) = self.admit() else {
                    return Ok(false);
                };
                let command = self.registration_removal(common);
                if self.run_registration_removal(command).is_err() {
                    return Ok(false);
                }
                if !matches!(self.find_worktree_admin(common), Ok(None)) {
                    return Ok(false);
                }
            }
            Ok(None) => {}
            Err(_) => return Ok(false),
        }
        if !matches!(self.listed_in_worktrees(&repository), Ok(false)) {
            return Ok(false);
        }
        Ok(missing(&self.path).unwrap_or(false))
    }

    fn trash_free_for_slot(&self, prior_tasks: &[String]) -> bool {
        let trash_root = self.worktrees.root.path().join(TRASH);
        match missing(&trash_root) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(_) => return false,
        }
        let Some(bucket) = self
            .path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
        else {
            return false;
        };
        let Some(folder) = self.path.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        let Ok(entries) = fs::read_dir(&trash_root) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                return false;
            };
            let base = name.strip_suffix(".pending").unwrap_or(name);
            let prefix = trash_name(base).map_or(base, |(prefix, _)| prefix);
            let Some(rest) = prefix
                .strip_prefix(bucket)
                .and_then(|rest| rest.strip_prefix('-'))
            else {
                continue;
            };
            let owner = rest.split_once('~').map_or(rest, |(owner, _)| owner);
            if owner == folder || prior_tasks.iter().any(|task| task == owner) {
                return false;
            }
        }
        true
    }

    fn quarantine_free_for_slot(&self, prior_tasks: &[String]) -> bool {
        let quarantine_root = self.worktrees.scratch.path().join(QUARANTINE);
        match missing(&quarantine_root) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(_) => return false,
        }
        let Some(folder) = self.path.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        let Ok(entries) = fs::read_dir(&quarantine_root) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                return false;
            };
            if let Some(pending) = name
                .strip_prefix('.')
                .and_then(|rest| rest.strip_suffix(".pending"))
            {
                let task_or_folder = pending.strip_prefix("ns-").unwrap_or(pending);
                if task_or_folder == folder || prior_tasks.iter().any(|task| task == task_or_folder)
                {
                    return false;
                }
                continue;
            }
            if let Some((owner, at)) = name.rsplit_once('-')
                && at.parse::<u64>().is_ok()
                && (owner == folder || prior_tasks.iter().any(|task| task == owner))
            {
                return false;
            }
        }
        true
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

        // The copy writes into the checkout, so it waits on the same custody
        // check as every other workspace mutation.
        let _step = self.admit()?;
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

    // Asked before each mutation: the work root still verifies and the caller
    // still waits. The guard lasts as long as that one step.
    pub(super) fn admit(&self) -> Result<Mutation<'_>, WorkError> {
        self.worktrees.root.verify()?;
        Ok(self.worktrees.custody.mutate()?)
    }
}

pub(super) type FileStamp = (u64, u64, i64, i64);

pub(super) fn stamp(info: &fs::Metadata) -> FileStamp {
    (info.dev(), info.ino(), info.ctime(), info.ctime_nsec())
}

pub(super) fn path_stamp(path: &Path) -> std::io::Result<Option<FileStamp>> {
    match path.symlink_metadata() {
        Ok(info) => Ok(Some(stamp(&info))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn missing(path: &Path) -> Result<bool, WorkError> {
    Ok(path_stamp(path)?.is_none())
}

pub(super) fn read_regular_file(path: &Path, max_len: u64) -> std::io::Result<Option<Vec<u8>>> {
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

pub(super) fn move_directory(from: &Path, to: &Path) -> std::io::Result<()> {
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(Into::into)
}
