use std::{
    ffi::OsStr,
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use longhorn_git_workspace::{GitFailure, GitFailureCode, WorktreeIdentity};
use nucleus_core::{Head, Workspace};
use nucleus_store::CheckoutObject;

use crate::{
    WorkError,
    custody::{
        Checkout, RetirementPermit, RetirementStep, missing, move_directory, path_stamp, stamp,
    },
    git::{RegistrationStamp, registration_stamp},
    trash::{
        TRASH, TRASH_CHECKOUT, TRASH_MARKER, clear_trash_marker, owns_stamp, trash_name,
        trash_stamp, verified_trash_stamp,
    },
};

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

type RetirementAdmission<'custody, 'guard> = dyn FnMut(RetirementStep<'custody>) -> Result<Option<RetirementPermit<'custody>>, WorkError>
    + 'guard;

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

#[derive(Clone, Copy)]
pub(super) struct CleanupTarget {
    obligation: i64,
    object: CheckoutObject,
}

fn unlocked_registration(expected: Option<(&Path, RegistrationStamp)>) -> Result<bool, WorkError> {
    match expected {
        Some((admin, stamp)) => {
            Ok(registration_stamp(admin)? == stamp && missing(&admin.join("locked"))?)
        }
        None => Ok(true),
    }
}

fn checkout_object(info: &fs::Metadata) -> Option<CheckoutObject> {
    let created = info.created().ok()?;
    (info.is_dir() && created >= UNIX_EPOCH).then(|| CheckoutObject {
        inode: info.ino(),
        created,
    })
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

impl Checkout<'_> {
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
        let command = self.registration_removal(common);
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
            self.run_registration_removal(command)?;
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
            let still_owned = || {
                Ok(path_stamp(&self.path)?.is_some_and(|(dev, ino, ..)| {
                    (dev, ino) == (checkout_info.dev(), checkout_info.ino())
                }) && self.path.canonicalize()? == self.path
                    && recheck()?
                    && unlocked_registration(expected)?
                    && entry_is_ours()?
                    && owns_stamp(&marker_path, &proof))
            };
            self.retirement_step(
                admission,
                || Ok(path_stamp(&self.path)? == Some(stamp(checkout_info)) && still_owned()?),
                || self.move_into_trash(target, &entry, published, still_owned),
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
            let checked = self.matches_publication(&pending, proof);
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

    fn move_into_trash(
        &self,
        target: &Path,
        entry: &Path,
        published: Option<PublishedCheckout<'_>>,
        verify: impl Fn() -> Result<bool, WorkError>,
    ) -> Result<Retirement, WorkError> {
        // Check the publication at the original path before deleting its volumes.
        let verify_contents = || match published {
            Some(proof) => self.matches_publication(&self.path, proof),
            None => Ok(false),
        };
        if !self.move_to_disposal(target, verify, verify_contents, WorkError::from)? {
            return Ok(Retirement::Retained);
        }
        if self.cleanup.is_some() {
            self.sync_cleanup_trash(entry)?;
        }
        Ok(Retirement::Removed)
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

    pub(super) fn pending_trash(&self) -> Result<Option<PathBuf>, WorkError> {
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
                if !self.matches_publication(&pending, proof)? || !verify()? {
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

    fn matches_publication(
        &self,
        checkout: &Path,
        proof: PublishedCheckout<'_>,
    ) -> Result<bool, WorkError> {
        let admin = Some(proof.admin);
        let clean = if proof.deletions_only {
            self.deletion_only_contents(checkout, admin)?
        } else {
            self.clean_contents(checkout, admin, "--untracked-files=all")?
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

    pub(super) fn listed_in_worktrees(
        &self,
        repository: &WorktreeIdentity,
    ) -> Result<bool, WorkError> {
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
}
