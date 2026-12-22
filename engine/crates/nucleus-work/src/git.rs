use std::{
    ffi::OsStr,
    fs,
    io::{ErrorKind, Read},
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use longhorn_git_workspace::{GitFailure, GitFailureCode, WorktreeIdentity, redact_git_detail};
use nucleus_core::Head;
use rustix::fs::{OFlags, fcntl_setfl};
use rustix::process::{Pid, Signal, kill_process_group};

use crate::{
    WorkError,
    custody::{Checkout, FileStamp, missing, path_stamp, read_regular_file},
};

// TypeScript gitBulk uses GIT_SLOW_TIMEOUT_MS for linked worktree creation.
const WORKTREE_TIMEOUT: Duration = Duration::from_mins(10);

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

pub(super) type RegistrationStamp = [Option<FileStamp>; 5];

pub(super) fn registration_stamp(admin: &Path) -> Result<RegistrationStamp, WorkError> {
    Ok([
        path_stamp(admin)?,
        path_stamp(&admin.join("gitdir"))?,
        path_stamp(&admin.join("commondir"))?,
        path_stamp(&admin.join("HEAD"))?,
        path_stamp(&admin.join("index"))?,
    ])
}

impl Checkout<'_> {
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

    pub(super) fn branch_head(&self) -> Result<Option<Head>, WorkError> {
        let branch = format!("refs/heads/{}", self.branch);
        let found = self.git(
            &self.repository,
            &["for-each-ref", "--format=%(objectname)", &branch],
        )?;
        let found = found.trim_end_matches('\n');
        Ok((!found.is_empty()).then(|| found.parse()).transpose()?)
    }

    /// Check that the registered integration checkout has no tracked changes.
    ///
    /// # Errors
    /// Returns an error if Git cannot inspect the checkout.
    pub fn integration_clean(&self) -> Result<bool, WorkError> {
        self.clean_contents(&self.repository, None, "--untracked-files=no")
    }

    pub(super) fn clean_contents(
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

    /// Read a normalized PR patch against the unique merge base of the two pins.
    ///
    /// # Errors
    /// Returns an error when the checkout or patch cannot be verified.
    pub fn review_patch(&self, head: &Head, base: &Head) -> Result<Vec<u8>, WorkError> {
        self.owned_identity()?;
        let common: Head = self
            .git(
                &self.path,
                &[
                    "--no-replace-objects",
                    "merge-base",
                    "--all",
                    head.as_str(),
                    base.as_str(),
                ],
            )?
            .parse()?;
        // Git's normal stdout reader trims, decodes and redacts the output.
        // A private scratch file preserves the exact diff bytes, including binary patches.
        let _custody = self.admit()?;
        self.worktrees.scratch.ensure()?;
        let patch = tempfile::NamedTempFile::new_in(self.worktrees.scratch.path())?;
        let output = patch.path().to_str().ok_or(WorkError::InvalidPath)?;
        self.git(
            &self.path,
            &[
                "--no-replace-objects",
                "-c",
                "diff.suppressBlankEmpty=false",
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--full-index",
                "--binary",
                "-M",
                "-l0",
                "-U3",
                "--inter-hunk-context=0",
                "--diff-algorithm=myers",
                "--no-indent-heuristic",
                "--no-relative",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--ignore-submodules=none",
                "--submodule=short",
                &format!("--output={output}"),
                common.as_str(),
                head.as_str(),
                "--",
            ],
        )?;
        let bytes = read_regular_file(patch.path(), 16 * 1024 * 1024)?.ok_or(
            WorkError::NotUpdated("The review patch could not be read within the size limit."),
        )?;
        Ok(normalize_review_patch(&bytes))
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

    pub(super) fn retirement_repository(&self) -> Result<WorktreeIdentity, WorkError> {
        let repository = self.git_identity(&self.repository)?;
        if repository.root() != self.repository {
            return Err(WorkError::WrongCheckout);
        }
        Ok(repository)
    }

    pub(super) fn require_unlocked(admin: &Path) -> Result<(), WorkError> {
        if initializing(admin)? {
            return Err(WorkError::Initializing);
        }
        if !missing(&admin.join("locked"))? {
            return Err(WorkError::Locked);
        }
        Ok(())
    }

    pub(super) fn remove(&self, flags: &[&str]) -> Result<(), WorkError> {
        let mut args = vec!["worktree", "remove"];
        args.extend_from_slice(flags);
        args.extend(["--", self.path.to_str().ok_or(WorkError::InvalidPath)?]);
        self.git(&self.repository, &args)?;
        Ok(())
    }

    pub(super) fn owned_identity(&self) -> Result<WorktreeIdentity, WorkError> {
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

    pub(super) fn prunable_identity(
        &self,
    ) -> Result<Option<(PathBuf, Head, RegistrationStamp)>, WorkError> {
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

    pub(super) fn admin_head(&self, admin: &Path) -> Result<Head, WorkError> {
        let admin = admin.to_str().ok_or(WorkError::InvalidPath)?;
        Ok(self
            .git(
                &self.repository,
                &["--git-dir", admin, "rev-parse", "--verify", "HEAD"],
            )?
            .trim_end_matches('\n')
            .parse()?)
    }

    pub(super) fn find_worktree_admin(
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

    pub(super) fn admin_directory(&self, common: &Path) -> Result<PathBuf, WorkError> {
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

    pub(super) fn git_with_worktree(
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

    pub(super) fn git(&self, directory: &Path, args: &[&str]) -> Result<String, WorkError> {
        self.git_named(directory, args, format!("git {args:?}"))
    }

    pub(super) fn git_named(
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

    pub(super) fn registration_removal(&self, common: &Path) -> Command {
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

    pub(super) fn run_registration_removal(&self, mut command: Command) -> Result<(), WorkError> {
        let code = GitFailureCode::CommandUnavailable;
        let mut child = command.spawn().map_err(|error| {
            self.removal_error(GitFailure::Unavailable {
                code,
                detail: redact_git_detail(&self.worktrees.redactor, &error.to_string(), None),
            })
        })?;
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
}

fn normalize_review_patch(patch: &[u8]) -> Vec<u8> {
    let mut normalized = Vec::with_capacity(patch.len());
    for line in patch.split_inclusive(|&byte| byte == b'\n') {
        if line.starts_with(b"index ") {
            continue;
        }
        if let Some(range) = line.strip_prefix(b"@@ -")
            && let Some(end) = range.windows(3).position(|part| part == b" @@")
        {
            normalized.extend_from_slice(b"@@");
            normalized.extend_from_slice(&range[end..]);
        } else {
            normalized.extend_from_slice(line);
        }
    }
    normalized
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

pub(super) fn read_small_regular_file(path: &Path) -> Result<String, WorkError> {
    let bytes = read_regular_file(path, 8192)?.ok_or(WorkError::WrongCheckout)?;
    String::from_utf8(bytes).map_err(|_| WorkError::WrongCheckout)
}

pub(super) fn initializing(admin: &Path) -> Result<bool, WorkError> {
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
mod tests {
    use super::*;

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
