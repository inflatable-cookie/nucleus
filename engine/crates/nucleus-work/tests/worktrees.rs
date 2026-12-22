use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use longhorn_git_workspace::{GitCredential, GitFailure, GitPolicy};
use longhorn_redact::{RedactionRules, Redactor};
use nucleus_core::{Head, Workspace};
use nucleus_store::SettingsFile;
use nucleus_work::{Checkout, Custody, GitOperation, Landing, Retirement, WorkError, Worktrees};

trait RetirementFixture {
    fn retire(&self, published: &Head) -> Result<Retirement, WorkError>;
    fn finish_retirement(
        &self,
        initial: Workspace,
        published: &Head,
    ) -> Result<Retirement, WorkError>;
}

impl RetirementFixture for Checkout<'_> {
    fn retire(&self, published: &Head) -> Result<Retirement, WorkError> {
        self.finish_retirement(self.observe_for_retirement()?, published)
    }

    fn finish_retirement(
        &self,
        initial: Workspace,
        published: &Head,
    ) -> Result<Retirement, WorkError> {
        self.finish_retirement_guarded(initial, Some(published), |step| step.claim().map(Some))
    }
}

struct LocalGit;

impl GitPolicy for LocalGit {
    fn isolate(&self, command: &mut Command) {
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "core.fsync")
            .env("GIT_CONFIG_VALUE_0", "none");
    }

    fn credential(&self, _: &str) -> Result<Option<GitCredential>, GitFailure> {
        Ok(None)
    }

    fn refresh_credential(&self, _: &GitCredential) -> Option<GitCredential> {
        None
    }
}

fn worktrees(home: &Path) -> Worktrees<'static> {
    worktrees_with_redactor(home, Redactor::new([], RedactionRules::common()))
}

fn worktrees_with_redactor(home: &Path, redactor: Redactor) -> Worktrees<'static> {
    worktrees_with_policy(home, redactor, &LocalGit)
}

fn worktrees_with_policy<'a>(
    home: &Path,
    redactor: Redactor,
    policy: &'a dyn GitPolicy,
) -> Worktrees<'a> {
    nucleus_core::enable_test_fsync_elision!();
    let settings = SettingsFile::open(home).expect("fixture settings");
    settings
        .configure(&settings.read().expect("fixture settings"), |current| {
            current.enabled = true;
        })
        .expect("save fixture settings");
    let storage = settings.storage().expect("resolve storage");
    storage.work().ensure().expect("work root");
    Worktrees::new(&storage, policy, redactor).with_git_timeout(Duration::from_mins(2))
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "core.fsync")
        .env("GIT_CONFIG_VALUE_0", "none")
        .args(args)
        .output()
        .expect("run Git fixture");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("Git fixture output")
}

fn copy_dir_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create copied fixture dir");
    for entry in fs::read_dir(src).expect("read template fixture dir") {
        let entry = entry.expect("template dir entry");
        let file_type = entry.file_type().expect("template entry type");
        let target = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_tree(&entry.path(), &target);
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target).expect("copy template file");
            let permissions = entry.metadata().expect("template metadata").permissions();
            fs::set_permissions(&target, permissions).expect("preserve template permissions");
        } else if file_type.is_symlink() {
            let link = fs::read_link(entry.path()).expect("read template symlink");
            std::os::unix::fs::symlink(link, &target).expect("copy template symlink");
        }
    }
}

fn template_cache_root() -> PathBuf {
    use sha2::{Digest, Sha256};

    let exe = std::env::current_exe().expect("current test binary");
    let meta = fs::metadata(&exe).expect("test binary metadata");
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let mut hasher = Sha256::new();
    hasher.update(exe.as_os_str().as_encoded_bytes());
    hasher.update(meta.len().to_le_bytes());
    hasher.update(modified.to_le_bytes());
    let build_id = hex::encode(&hasher.finalize()[..6]);
    let scope = std::env::var("NEXTEST_RUN_ID")
        .ok()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| format!("pid-{}", std::process::id()));
    std::env::temp_dir().join(format!("nucleus-fixture-templates-{scope}-{build_id}"))
}

fn repository(path: &Path) -> Head {
    static TEMPLATE: OnceLock<(PathBuf, Head)> = OnceLock::new();
    let (template_repo, head) = TEMPLATE.get_or_init(|| {
        let base = template_cache_root();
        let target = base.join("worktrees-repo");
        if !target.join(".ready").is_file() {
            fs::create_dir_all(&base).expect("create worktrees template root");
            let staging = tempfile::Builder::new()
                .prefix(".worktrees-repo-staging-")
                .tempdir_in(&base)
                .expect("template repo dir");
            let repo = staging.path().join("repo");
            fs::create_dir(&repo).expect("make fixture repository");
            git(&repo, &["init", "-b", "main"]);
            fs::write(repo.join(".gitignore"), "local.settings\n").expect("write ignore fixture");
            fs::write(repo.join("README.md"), "fixture").expect("write tracked file");
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "-m", "Start the fixture"]);
            let mut config = fs::OpenOptions::new()
                .append(true)
                .open(repo.join(".git/config"))
                .expect("open template git config");
            config
                .write_all(b"\n[core]\n\tfsync = none\n")
                .expect("disable fsync in template");
            let head = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
            fs::write(staging.path().join("head.txt"), &head).expect("write template head");
            fs::write(staging.path().join(".ready"), b"ok").expect("mark template ready");
            let staging_path = staging.keep();
            if fs::rename(&staging_path, &target).is_err() {
                let _ = fs::remove_dir_all(&staging_path);
                assert!(target.join(".ready").is_file());
            }
        }
        let head = fs::read_to_string(target.join("head.txt"))
            .expect("read template head")
            .trim()
            .parse()
            .expect("fixture head");
        (target.join("repo"), head)
    });
    copy_dir_tree(template_repo, path);
    head.clone()
}

#[test]
fn dirty_review_lists_tracked_and_untracked_paths_without_changing_them() {
    let home = tempfile::tempdir().expect("scratch");
    let repo = home.path().join("registered");
    let head = repository(&repo);
    let worktrees = worktrees(home.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "review")
        .expect("review checkout");
    checkout.allocate(&head).expect("allocate checkout");
    fs::write(checkout.path().join("README.md"), "formatter changes").expect("modify tracked file");
    fs::write(checkout.path().join("new file.txt"), "new").expect("create untracked file");
    let Workspace::ReviewDirty { paths, .. } =
        checkout.observe_review().expect("observe dirty review")
    else {
        panic!("expected dirty review");
    };
    assert!(paths.contains("README.md"), "status: {paths}");
    assert!(paths.contains("new file.txt"), "status: {paths}");
    assert_eq!(
        fs::read_to_string(checkout.path().join("README.md")).expect("read retained file"),
        "formatter changes"
    );
}

#[test]
fn review_allocation_can_fetch_a_pull_head_missing_from_the_registered_checkout() {
    let home = tempfile::tempdir().expect("scratch");
    let upstream = home.path().join("upstream");
    let checkout = home.path().join("registered");
    repository(&upstream);
    git(
        home.path(),
        &[
            "clone",
            upstream.to_str().expect("path"),
            checkout.to_str().expect("path"),
        ],
    );
    fs::write(upstream.join("README.md"), "existing PR").expect("edit");
    git(&upstream, &["commit", "-am", "Change greeting"]);
    let head = git(&upstream, &["rev-parse", "HEAD"])
        .trim()
        .parse()
        .expect("PR head");
    git(&upstream, &["update-ref", "refs/pull/7/head", "HEAD"]);
    let worktrees = worktrees(home.path());
    let review = worktrees
        .checkout(&checkout, "example/fixture", "review")
        .expect("review checkout");
    assert_eq!(
        review
            .allocate_review(&head, 7)
            .expect("fetch and allocate"),
        Workspace::Clean(head)
    );
}

#[test]
fn integration_admission_detects_a_moved_ignored_submodule() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("registered");
    let child = root.path().join("child");
    repository(&repo);
    repository(&child);
    git(
        &repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "../child",
            "module",
        ],
    );
    git(
        &repo,
        &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.module.ignore",
            "all",
        ],
    );
    git(&repo, &["add", ".gitmodules"]);
    git(&repo, &["commit", "-m", "Pin the ignored submodule"]);
    let work = worktrees(root.path());
    let checkout = work.checkout(&repo, "example/fixture", "report").unwrap();
    assert!(checkout.integration_clean().unwrap());
    git(
        &repo.join("module"),
        &["commit", "--allow-empty", "-m", "Move the checkout"],
    );
    assert!(git(&repo, &["status", "--porcelain"]).is_empty());
    assert!(!checkout.integration_clean().unwrap());
}

#[test]
fn admission_checks_the_index_of_a_nested_submodule() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    for name in ["inner", "outer", "registered"] {
        repository(&root.join(name));
    }
    for (parent, child) in [("outer", "../inner"), ("registered", "../outer")] {
        let repo = root.join(parent);
        git(
            &repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                child,
                "module",
            ],
        );
        git(&repo, &["commit", "-am", "Record submodule"]);
    }
    let repo = root.join("registered");
    git(
        &repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--recursive",
        ],
    );
    let trees = worktrees(root);
    let checkout = trees.checkout(&repo, "example/fixture", "report").unwrap();
    let nested = repo.join("module/module");
    for (hide, show) in [
        ("--assume-unchanged", "--no-assume-unchanged"),
        ("--skip-worktree", "--no-skip-worktree"),
    ] {
        assert!(checkout.integration_clean().unwrap());
        git(&nested, &["update-index", hide, "README.md"]);
        fs::write(nested.join("README.md"), "masked change").unwrap();
        assert!(
            git(
                &repo,
                &["status", "--porcelain", "--ignore-submodules=none"]
            )
            .is_empty()
        );
        assert!(!checkout.integration_clean().unwrap());
        git(&nested, &["update-index", show, "README.md"]);
        git(&nested, &["restore", "README.md"]);
    }
    assert!(checkout.integration_clean().unwrap());
}

#[test]
fn successful_status_overflow_is_dirty_and_retained() {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("repository");
    let head = repository(&repo);
    let worktrees = worktrees(home.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "large")
        .unwrap();
    checkout.allocate(&head).unwrap();
    for file in 0..2_000 {
        fs::write(
            checkout
                .path()
                .join(format!("untracked-long-dirty-entry-{file:04}.txt")),
            "",
        )
        .unwrap();
    }
    assert!(git(checkout.path(), &["status", "--porcelain=v1"]).len() > 65_536);
    assert_eq!(checkout.observe().unwrap(), Workspace::Dirty);
    assert_eq!(checkout.retire(&head).unwrap(), Retirement::Retained);
    assert_eq!(fs::read_dir(checkout.path()).unwrap().count(), 2_003);
}

#[test]
fn allocation_is_idempotent_and_closeout_only_removes_the_published_clean_checkout() {
    let root = tempfile::tempdir().expect("scratch");
    let repo = root.path().join("repository with spaces");
    let head = repository(&repo);
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "task-1")
        .expect("checkout");
    assert_eq!(checkout.branch(), "ns-task-1");
    assert_eq!(checkout.observe().expect("no checkout"), Workspace::Absent);
    assert_eq!(
        checkout.allocate(&head).expect("allocate"),
        Workspace::Clean(head.clone())
    );
    assert_eq!(
        checkout.allocate(&head).expect("verify retry"),
        Workspace::Clean(head.clone())
    );
    assert!(!checkout.path().join(".agents.local.env").exists());
    let local = checkout.path().join("untracked.md");
    fs::write(&local, "keep this local work").expect("create local work");
    assert_eq!(
        checkout.observe().expect("inspect local work"),
        Workspace::Dirty
    );
    assert_eq!(
        checkout.retire(&head).expect("preserve workspace"),
        Retirement::Retained
    );
    assert_eq!(
        fs::read_to_string(&local).expect("file remains"),
        "keep this local work"
    );
    fs::remove_file(local).expect("remove fixture file");

    let ignored = checkout.path().join("local.settings");
    fs::write(&ignored, "discardable output").expect("create ignored output");
    assert_eq!(
        checkout.observe().expect("inspect ignored output"),
        Workspace::Clean(head.clone())
    );
    let different: Head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        .parse()
        .expect("other head");
    assert_eq!(
        checkout
            .retire(&different)
            .expect("preserve an unpublished head"),
        Retirement::Retained
    );
    assert_eq!(
        checkout.retire(&head).expect("remove the clean worktree"),
        Retirement::Removed
    );
    assert!(!ignored.exists());
    assert_eq!(
        checkout.retire(&head).expect("replay closeout"),
        Retirement::Absent
    );
    assert_eq!(
        checkout
            .allocate(&head)
            .expect("reattach existing branch at the same head"),
        Workspace::Clean(head)
    );
}

#[test]
fn allocation_copies_registered_local_agent_env_as_removable_untracked_state() {
    let root = tempfile::tempdir().expect("scratch");
    let repo = root.path().join("repository");
    let head = repository(&repo);
    let local_env = repo.join(".agents.local.env");
    fs::write(&local_env, "local input path").expect("write registered local env");
    let exclude = repo.join(".git/info/exclude");
    fs::OpenOptions::new()
        .append(true)
        .open(exclude)
        .expect("open shared Git excludes")
        .write_all(b"\n.agents.local.env\n")
        .expect("ignore local env in fixture");

    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "local-env")
        .expect("checkout");
    assert_eq!(
        checkout.allocate(&head).expect("allocate with local env"),
        Workspace::Clean(head.clone())
    );

    let copy = checkout.path().join(".agents.local.env");
    assert_eq!(
        fs::read_to_string(&copy).expect("read copied local env"),
        "local input path"
    );
    assert!(
        !fs::symlink_metadata(&copy)
            .expect("copied local env metadata")
            .file_type()
            .is_symlink()
    );

    fs::write(&copy, "role-local edit").expect("edit copied local env");
    fs::write(&local_env, "updated registered env").expect("update registered local env");
    checkout.allocate(&head).expect("adopt existing checkout");
    assert_eq!(
        fs::read_to_string(&copy).expect("role edit remains"),
        "role-local edit"
    );
    assert_eq!(
        fs::read_to_string(&local_env).expect("registered file remains"),
        "updated registered env"
    );

    assert_eq!(
        checkout.retire(&head).expect("retire checkout"),
        Retirement::Removed
    );
    assert!(!copy.exists());
}

#[test]
fn a_large_index_is_observed_without_truncating_hidden_flags() {
    let root = tempfile::tempdir().expect("scratch");
    let repo = root.path().join("repository");
    repository(&repo);
    let path = |index| format!("tracked-{index:04}-{}.txt", "x".repeat(80));
    for index in 0..800 {
        fs::write(repo.join(path(index)), "fixture").expect("write fixture");
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "Create a large index"]);
    let head: Head = git(&repo, &["rev-parse", "HEAD"])
        .trim()
        .parse()
        .expect("head");
    assert!(git(&repo, &["ls-files", "-v"]).len() > 64 * 1024);

    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "task")
        .expect("checkout");
    for _ in 0..2 {
        assert_eq!(
            checkout.allocate(&head).expect("allocate or adopt"),
            Workspace::Clean(head.clone())
        );
    }
    let last = path(799);
    for (flag, clear) in [
        ("--skip-worktree", "--no-skip-worktree"),
        ("--assume-unchanged", "--no-assume-unchanged"),
    ] {
        git(checkout.path(), &["update-index", flag, "--", &last]);
        assert_eq!(
            checkout.observe().expect("read flagged index"),
            Workspace::Dirty
        );
        git(checkout.path(), &["update-index", clear, "--", &last]);
    }
    assert_eq!(
        checkout.observe().expect("read clean index"),
        Workspace::Clean(head)
    );
    let missing = "f".repeat(40).parse().expect("absent head");
    let error = checkout
        .require_commit(&missing)
        .expect_err("absent commit");
    let WorkError::Git {
        command,
        directory,
        repository,
        source,
        ..
    } = error
    else {
        panic!("expected a Git diagnostic");
    };
    assert!(command.contains("cat-file"));
    assert_eq!(directory, repo);
    assert_eq!(repository, repo);
    assert!(!source.detail().is_empty());
}

#[test]
fn a_different_checkout_is_never_adopted_or_removed() {
    let root = tempfile::tempdir().expect("scratch");
    let repo = root.path().join("repository");
    let head = repository(&repo);
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "task-1")
        .expect("checkout");
    fs::create_dir_all(checkout.path().parent().expect("bucket")).expect("worktree bucket");
    repository(checkout.path());
    assert!(matches!(
        checkout.allocate(&head),
        Err(WorkError::WrongCheckout)
    ));
    assert!(matches!(
        checkout.retire(&head),
        Err(WorkError::WrongCheckout)
    ));
    assert_eq!(
        fs::read_to_string(checkout.path().join("README.md")).expect("foreign checkout remains"),
        "fixture"
    );
}

#[test]
fn a_partial_quarantine_retry_cannot_adopt_a_changed_branch_tip() {
    let root = tempfile::tempdir().expect("private fixture");
    let repo = root.path().join("repository");
    let old = repository(&repo);
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "partial")
        .unwrap();
    checkout.allocate(&old).unwrap();
    let admin = std::path::PathBuf::from(
        git(checkout.path(), &["rev-parse", "--absolute-git-dir"]).trim_end_matches('\n'),
    );
    fs::remove_file(admin.join("index")).unwrap();
    fs::write(admin.join("locked"), "initializing").unwrap();
    fs::write(checkout.path().join("draft"), "keep the draft").unwrap();
    git(&repo, &["commit", "--allow-empty", "-m", "New base"]);
    let new: Head = git(&repo, &["rev-parse", "HEAD"]).trim().parse().unwrap();

    let reference = "refs/heads/ns-partial";
    let lock = repo.join(".git").join(format!("{reference}.lock"));
    fs::write(&lock, "").unwrap();
    assert!(matches!(
        checkout.quarantine_initialization(1000),
        Err(WorkError::Git { .. })
    ));
    assert_eq!(checkout.observe().unwrap(), Workspace::Absent);
    assert!(!checkout.path().exists());
    assert!(!admin.exists());

    fs::remove_file(lock).unwrap();
    fs::create_dir(checkout.path()).unwrap();
    fs::write(checkout.path().join("foreign"), "do not remove").unwrap();
    assert!(matches!(
        checkout.quarantine_initialization(1500),
        Err(WorkError::QuarantinePending)
    ));
    assert!(checkout.path().join("foreign").is_file());
    fs::rename(checkout.path(), root.path().join("foreign")).unwrap();
    git(
        &repo,
        &["update-ref", reference, new.as_str(), old.as_str()],
    );
    assert!(matches!(
        checkout.allocate(&old),
        Err(WorkError::WrongBranchHead)
    ));
    assert_eq!(git(&repo, &["rev-parse", reference]).trim(), new.as_str());

    git(
        &repo,
        &["update-ref", reference, old.as_str(), new.as_str()],
    );
    assert_eq!(checkout.allocate(&old).unwrap(), Workspace::Clean(old));
}

struct RecreateAtRemoval {
    repository: PathBuf,
    path: PathBuf,
}

impl GitPolicy for RecreateAtRemoval {
    fn isolate(&self, command: &mut Command) {
        LocalGit.isolate(command);
        if command.get_args().any(|arg| arg == "remove") {
            assert!(!self.path.exists(), "initializing checkout was moved");
            git(
                &self.repository,
                &["worktree", "add", "--detach", self.path.to_str().unwrap()],
            );
        }
    }

    fn credential(&self, _: &str) -> Result<Option<GitCredential>, GitFailure> {
        Ok(None)
    }

    fn refresh_credential(&self, _: &GitCredential) -> Option<GitCredential> {
        None
    }
}

#[test]
fn quarantine_registration_removal_preserves_a_recreated_checkout() {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("repository");
    let head = repository(&repo);
    let replacement_repo = home.path().join("replacement");
    repository(&replacement_repo);
    let worktrees = worktrees(home.path());
    let storage = SettingsFile::open(home.path()).unwrap().storage().unwrap();
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "recreated")
        .unwrap();
    checkout.allocate(&head).unwrap();
    let admin = git(checkout.path(), &["rev-parse", "--absolute-git-dir"]);
    let admin = Path::new(admin.trim_end());
    fs::remove_file(admin.join("index")).unwrap();
    fs::write(admin.join("locked"), "initializing").unwrap();
    fs::write(checkout.path().join("draft"), "initializing work").unwrap();
    let policy = RecreateAtRemoval {
        repository: replacement_repo.clone(),
        path: checkout.path().to_owned(),
    };
    let job = checkout.job(
        policy,
        Redactor::new([], RedactionRules::common()),
        |checkout| checkout.quarantine_initialization(1),
    );

    let result = job(Arc::default());
    assert_eq!(
        fs::read_to_string(checkout.path().join("README.md")).unwrap(),
        "fixture"
    );
    assert!(matches!(
        result,
        Err(WorkError::Git {
            source: GitFailure::Refused { .. },
            ..
        })
    ));
    let replacement_common = git(checkout.path(), &["rev-parse", "--git-common-dir"]);
    assert_eq!(
        Path::new(replacement_common.trim_end()),
        replacement_repo.canonicalize().unwrap().join(".git")
    );
    assert!(admin.is_dir());
    assert!(!admin.join("locked").exists());
    assert_eq!(
        git(&repo, &["rev-parse", "ns-recreated"]).trim_end(),
        head.as_str()
    );
    assert_eq!(
        fs::read_to_string(
            storage
                .scratch()
                .path()
                .join("quarantine/recreated-1/draft")
        )
        .unwrap(),
        "initializing work"
    );
}

#[test]
fn a_partial_quarantine_prune_keeps_the_marker_for_retry() {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("repository");
    let head = repository(&repo);
    let worktrees = worktrees(home.path());
    let storage = SettingsFile::open(home.path()).unwrap().storage().unwrap();
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "partial-prune")
        .unwrap();
    checkout.allocate(&head).unwrap();
    let admin = git(checkout.path(), &["rev-parse", "--absolute-git-dir"]);
    let admin = Path::new(admin.trim_end());
    fs::remove_file(admin.join("index")).unwrap();
    fs::write(admin.join("locked"), "initializing").unwrap();
    checkout.quarantine_initialization(1).unwrap();

    let root = storage.scratch().path().join("quarantine");
    let entry = root.join("partial-prune-1");
    let marker = entry.join(".nucleus-quarantine");
    let proof = fs::read(&marker).unwrap();
    let permissions = fs::metadata(&root).unwrap().permissions();
    // Allow payload deletion inside the entry but block the final rmdir.
    fs::set_permissions(&root, fs::Permissions::from_mode(0o500)).unwrap();
    let result = nucleus_work::prune_quarantines(storage.scratch(), u64::MAX);
    fs::set_permissions(&root, permissions).unwrap();

    let failures = result.expect("one stuck entry does not fail the sweep");
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(failures[0].entry, "partial-prune-1");
    assert!(!entry.join("README.md").exists());
    assert_eq!(fs::read(marker).unwrap(), proof);
    assert!(
        nucleus_work::prune_quarantines(storage.scratch(), u64::MAX)
            .unwrap()
            .is_empty()
    );
    assert!(!entry.exists());
}

#[test]
fn local_agent_env_copy_waits_on_custody_like_every_other_mutation() {
    let root = tempfile::tempdir().expect("scratch");
    let repo = root.path().join("repository");
    let head = repository(&repo);
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "env-custody")
        .expect("checkout");
    checkout.allocate(&head).expect("allocate without env");
    fs::write(repo.join(".agents.local.env"), "local input path").expect("write registered env");

    // The caller stopped waiting, so adopting the checkout must not copy.
    let published = head.clone();
    let job = checkout.job(
        LocalGit,
        Redactor::new([], RedactionRules::common()),
        move |checkout| checkout.allocate(&published),
    );
    let custody = Arc::new(Custody::default());
    custody.abandon();
    assert!(matches!(job(custody), Err(WorkError::Storage(_))));
    assert!(!checkout.path().join(".agents.local.env").exists());

    checkout.allocate(&head).expect("adopt with custody");
    assert_eq!(
        fs::read_to_string(checkout.path().join(".agents.local.env")).expect("copied env"),
        "local input path"
    );
}

#[test]
fn one_stuck_quarantine_entry_does_not_stop_the_prune() {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("repository");
    let head = repository(&repo);
    let worktrees = worktrees(home.path());
    let storage = SettingsFile::open(home.path()).unwrap().storage().unwrap();
    for task in ["aaa-stuck", "zzz-clear"] {
        let checkout = worktrees.checkout(&repo, "example/fixture", task).unwrap();
        checkout.allocate(&head).unwrap();
        let admin = git(checkout.path(), &["rev-parse", "--absolute-git-dir"]);
        let admin = Path::new(admin.trim_end());
        fs::remove_file(admin.join("index")).unwrap();
        fs::write(admin.join("locked"), "initializing").unwrap();
        checkout.quarantine_initialization(1).unwrap();
    }
    let root = storage.scratch().path().join("quarantine");
    // A read-only directory keeps its file from being deleted.
    let locked = root.join("aaa-stuck-1/locked");
    fs::create_dir(&locked).unwrap();
    fs::write(locked.join("item"), "kept").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();

    let result = nucleus_work::prune_quarantines(storage.scratch(), u64::MAX);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();

    let failures = result.expect("a stuck entry is reported, not fatal");
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(failures[0].entry, "aaa-stuck-1");
    assert!(root.join("aaa-stuck-1").is_dir());
    assert!(!root.join("zzz-clear-1").exists());
}

#[test]
fn quarantine_retention_expires_only_old_owned_directories() {
    const DAY: u64 = 24 * 60 * 60 * 1000;
    let home = tempfile::tempdir().expect("private fixture");
    let repo = home.path().join("repository");
    let head = repository(&repo);
    let worktrees = worktrees(home.path());
    let storage = SettingsFile::open(home.path()).unwrap().storage().unwrap();
    let root = storage.scratch().path().join("quarantine");
    for (task, time) in [
        ("expired", 1),
        ("young", 2 * DAY),
        ("replaced", 1),
        ("linked", 1),
        ("pending", 1),
    ] {
        let checkout = worktrees.checkout(&repo, "example/fixture", task).unwrap();
        checkout.allocate(&head).unwrap();
        let admin = git(checkout.path(), &["rev-parse", "--absolute-git-dir"]);
        let admin = Path::new(admin.trim_end_matches('\n'));
        fs::remove_file(admin.join("index")).unwrap();
        fs::write(admin.join("locked"), "initializing").unwrap();
        fs::write(checkout.path().join("draft"), "preserved draft").unwrap();
        if task == "pending" {
            fs::write(repo.join(".git/refs/heads/ns-pending.lock"), "").unwrap();
            assert!(checkout.quarantine_initialization(time).is_err());
        } else {
            checkout.quarantine_initialization(time).unwrap();
        }
    }
    // Recent payload timestamps cannot extend quarantine retention.
    let expired = root.join("expired-1");
    fs::write(expired.join("recent"), "new filesystem timestamp").unwrap();
    use_legacy_marker(&expired.join(".nucleus-quarantine"), &[&expired]);
    fs::create_dir(root.join("foreign-1")).unwrap();
    fs::write(root.join("foreign-1/.nucleus-quarantine"), "unknown").unwrap();
    let replaced = root.join("replaced-1");
    fs::rename(&replaced, home.path().join("moved-aside")).unwrap();
    fs::create_dir(&replaced).unwrap();
    fs::write(replaced.join("foreign"), "keep").unwrap();
    let linked = root.join("linked-1");
    let target = home.path().join("link-target");
    fs::rename(&linked, &target).unwrap();
    std::os::unix::fs::symlink(&target, &linked).unwrap();

    nucleus_work::prune_quarantines(storage.scratch(), 8 * DAY).unwrap();

    assert!(!expired.exists());
    assert!(root.join(format!("young-{}/draft", 2 * DAY)).is_file());
    assert!(!root.join("pending-1").exists());
    assert!(root.join("foreign-1").is_dir());
    assert!(replaced.join("foreign").is_file());
    assert!(linked.is_symlink());
    assert!(target.join("draft").is_file());
}

#[test]
fn quarantine_and_admin_reads_reject_planted_symlinks() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let home = tempfile::tempdir().unwrap();
    let head = repository(&repo);
    let worktrees = worktrees(home.path());

    // Plant a symlink at checkout/.git pointing to a regular file with the gitdir content.
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "sym-dotgit")
        .unwrap();
    checkout.allocate(&head).unwrap();
    let dotgit = checkout.path().join(".git");
    let relocated_dotgit = temp.path().join("relocated-dotgit");
    fs::rename(&dotgit, &relocated_dotgit).unwrap();
    std::os::unix::fs::symlink(&relocated_dotgit, &dotgit).unwrap();
    assert!(
        checkout.observe().is_err(),
        "admin_directory must not follow a symlinked .git file"
    );

    // Plant a symlink at admin/gitdir pointing to a regular file with the backlink content.
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "sym-gitdir")
        .unwrap();
    checkout.allocate(&head).unwrap();
    let admin = git(checkout.path(), &["rev-parse", "--absolute-git-dir"]);
    let admin = Path::new(admin.trim_end_matches('\n'));
    fs::remove_file(admin.join("index")).unwrap();
    fs::write(admin.join("locked"), "initializing").unwrap();
    let gitdir = admin.join("gitdir");
    let relocated_gitdir = temp.path().join("relocated-gitdir");
    fs::rename(&gitdir, &relocated_gitdir).unwrap();
    std::os::unix::fs::symlink(&relocated_gitdir, &gitdir).unwrap();
    assert!(
        checkout.quarantine_initialization(1).is_err(),
        "quarantine_initialization must not follow a symlinked admin/gitdir"
    );
    assert!(checkout.path().is_dir());

    // Restore admin/gitdir and plant a symlink at admin/locked pointing to "initializing".
    fs::remove_file(&gitdir).unwrap();
    fs::rename(&relocated_gitdir, &gitdir).unwrap();
    let locked = admin.join("locked");
    let relocated_locked = temp.path().join("relocated-locked");
    fs::rename(&locked, &relocated_locked).unwrap();
    std::os::unix::fs::symlink(&relocated_locked, &locked).unwrap();
    assert!(
        checkout.quarantine_initialization(1).is_err(),
        "initializing must not follow a symlinked locked file"
    );
    assert!(checkout.path().is_dir());
}

#[test]
fn retirement_preserves_a_head_changed_during_preparation() {
    struct AdvanceHead(std::sync::atomic::AtomicBool);
    impl GitPolicy for AdvanceHead {
        fn isolate(&self, command: &mut Command) {
            LocalGit.isolate(command);
            if command
                .get_args()
                .any(|arg| arg == "nucleus-index-visibility")
                && self.0.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                let directory = command.get_args().nth(1).unwrap();
                git(
                    Path::new(directory),
                    &["commit", "--allow-empty", "-m", "new work"],
                );
            }
        }

        fn credential(&self, remote: &str) -> Result<Option<GitCredential>, GitFailure> {
            LocalGit.credential(remote)
        }

        fn refresh_credential(&self, rejected: &GitCredential) -> Option<GitCredential> {
            LocalGit.refresh_credential(rejected)
        }
    }
    let root = tempfile::tempdir().expect("scratch");
    let repo = root.path().join("repository");
    let head = repository(&repo);
    let policy = AdvanceHead(false.into());
    let work = worktrees_with_policy(
        root.path(),
        Redactor::new([], RedactionRules::common()),
        &policy,
    );
    let checkout = work.checkout(&repo, "example/fixture", "task-1").unwrap();
    checkout.allocate(&head).unwrap();
    policy.0.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(checkout.retire(&head).unwrap(), Retirement::Retained);
    assert!(checkout.path().is_dir());
}

#[test]
fn retirement_keeps_edits_hidden_by_index_flags() {
    let root = tempfile::tempdir().expect("scratch");
    let repo = root.path().join("repository");
    let head = repository(&repo);
    let worktrees = worktrees(root.path());
    for (id, flag) in [
        ("task-1", "--assume-unchanged"),
        ("task-2", "--skip-worktree"),
    ] {
        let checkout = worktrees
            .checkout(&repo, "example/fixture", id)
            .expect("checkout");
        checkout.allocate(&head).expect("allocate");
        git(checkout.path(), &["update-index", flag, "README.md"]);
        let file = checkout.path().join("README.md");
        fs::write(&file, "uncommitted edit").expect("edit tracked file");
        assert_eq!(git(checkout.path(), &["status", "--porcelain"]), "");
        assert_eq!(
            checkout.retire(&head).expect("keep checkout"),
            Retirement::Retained
        );
        assert_eq!(
            fs::read_to_string(file).expect("edit remained"),
            "uncommitted edit"
        );
    }
}

#[test]
fn allocation_never_creates_a_bucket_through_a_replaced_root() {
    let root = tempfile::tempdir().expect("scratch");
    let repo = root.path().join("repository");
    let head = repository(&repo);
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "task-1")
        .expect("checkout");
    let work_root = root.path().join("work");
    let wrong_root = root.path().join("unrelated");
    fs::create_dir(&wrong_root).expect("create unrelated root");
    fs::rename(&work_root, root.path().join("work-before-replacement")).expect("move fixture root");
    std::os::unix::fs::symlink(&wrong_root, &work_root)
        .expect("replace root with fixture redirect");
    assert!(checkout.allocate(&head).is_err());
    assert_eq!(
        fs::read_dir(wrong_root)
            .expect("unrelated root untouched")
            .count(),
        0
    );
}

#[test]
fn repositories_with_identical_redacted_output_still_have_distinct_identity() {
    let root = tempfile::tempdir().expect("scratch");
    let own = root.path().join("owned-repository");
    let other = root.path().join("foreign-repository");
    let own_head = repository(&own);
    let other_head = repository(&other);
    let secrets = [&own, &other].map(|repo| repo.join(".git").to_string_lossy().into_owned());
    let worktrees = worktrees_with_redactor(
        root.path(),
        Redactor::new(secrets, RedactionRules::exact_only()),
    );
    let checkout = worktrees
        .checkout(&own, "example/fixture", "task-1")
        .expect("checkout");
    fs::create_dir(checkout.path().parent().expect("bucket")).expect("fixture bucket");
    git(
        &other,
        &[
            "worktree",
            "add",
            "-b",
            checkout.branch(),
            checkout.path().to_str().expect("path"),
            other_head.as_str(),
        ],
    );
    assert!(matches!(
        checkout.allocate(&own_head),
        Err(WorkError::WrongCheckout)
    ));
    assert!(matches!(
        checkout.retire(&other_head),
        Err(WorkError::WrongCheckout)
    ));
    assert!(checkout.path().join("README.md").is_file());
}

#[test]
fn a_repository_name_ending_in_space_does_not_adopt_its_siblings_checkout() {
    let root = tempfile::tempdir().expect("scratch");
    let selected = root.path().join("repository ");
    let sibling = root.path().join("repository");
    let selected_head = repository(&selected);
    let sibling_head = repository(&sibling);
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&selected, "example/fixture", "task-1")
        .expect("checkout");
    fs::create_dir(checkout.path().parent().expect("bucket")).expect("fixture bucket");
    git(
        &sibling,
        &[
            "worktree",
            "add",
            "-b",
            checkout.branch(),
            checkout.path().to_str().expect("path"),
            sibling_head.as_str(),
        ],
    );
    assert!(matches!(
        checkout.allocate(&selected_head),
        Err(WorkError::WrongCheckout)
    ));
    assert!(matches!(
        checkout.retire(&sibling_head),
        Err(WorkError::WrongCheckout)
    ));
    assert!(checkout.path().join("README.md").is_file());
}

#[test]
fn retire_only_tracked_deletions_at_the_published_head() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    repository(&repo);
    fs::create_dir(repo.join("tracked")).unwrap();
    for i in 0..1401 {
        fs::write(repo.join(format!("tracked/{i}")), "published").unwrap();
    }
    fs::write(repo.join(".gitignore"), "node_modules/\n").unwrap();
    git(&repo, &["add", "tracked", ".gitignore"]);
    git(&repo, &["commit", "-qm", "Publish tracked inputs"]);
    let published: Head = git(&repo, &["rev-parse", "HEAD"]).trim().parse().unwrap();
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "task-retired")
        .unwrap();
    checkout.allocate(&published).unwrap();
    fs::remove_dir_all(checkout.path().join("tracked")).unwrap();
    fs::create_dir(checkout.path().join("node_modules")).unwrap();
    fs::write(checkout.path().join("node_modules/dependency"), "generated").unwrap();
    let draft = checkout.path().join("draft");
    fs::write(&draft, "keep").unwrap();
    assert_eq!(checkout.retire(&published).unwrap(), Retirement::Retained);
    git(checkout.path(), &["add", "draft"]);
    assert_eq!(checkout.retire(&published).unwrap(), Retirement::Retained);
    assert_eq!(fs::read_to_string(&draft).unwrap(), "keep");
    git(checkout.path(), &["rm", "-f", "--", "draft"]);
    assert_eq!(checkout.retire(&published).unwrap(), Retirement::Removed);
    assert!(!checkout.path().exists());
}

#[test]
fn a_clean_head_moved_after_preparation_remains_in_custody() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let published = repository(&repo);
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "task-moved")
        .unwrap();
    checkout.allocate(&published).unwrap();
    let observed = checkout.observe_for_retirement().unwrap();
    git(
        checkout.path(),
        &["commit", "--allow-empty", "-m", "Unpublished"],
    );
    assert_eq!(
        checkout.finish_retirement(observed, &published).unwrap(),
        Retirement::Retained
    );
    assert!(checkout.path().is_dir());
}

#[test]
fn retire_stages_same_volume_trash_removes_git_registration_and_prunes_only_owned_trash() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    repository(&repo);
    fs::write(repo.join(".gitignore"), "local.settings\nnode_modules/\n").unwrap();
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-m", "Ignore node_modules"]);
    let head: Head = git(&repo, &["rev-parse", "HEAD"]).trim().parse().unwrap();
    let worktrees = worktrees(root.path());
    let storage = SettingsFile::open(root.path()).unwrap().storage().unwrap();
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "task-trash")
        .unwrap();
    let sibling = worktrees
        .checkout(&repo, "example/fixture", "task-sibling")
        .unwrap();
    checkout.allocate(&head).unwrap();
    sibling.allocate(&head).unwrap();
    let deps = checkout.path().join("node_modules/pkg");
    fs::create_dir_all(&deps).unwrap();
    fs::write(deps.join("index.js"), "module.exports = 1;").unwrap();
    fs::write(checkout.path().join("local.settings"), "ignored").unwrap();

    assert_eq!(checkout.retire(&head).unwrap(), Retirement::Removed);
    assert!(!checkout.path().exists());
    assert_eq!(checkout.observe().unwrap(), Workspace::Absent);
    assert!(!checkout.has_retirement_cleanup().unwrap());

    let listed = git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(!listed.contains("ns-task-trash"));
    assert!(listed.contains("ns-task-sibling"));

    let trash_root = storage.work().path().join(".trash");
    assert!(trash_root.is_dir());
    let entries: Vec<_> = fs::read_dir(&trash_root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1);
    assert!(
        entries[0]
            .join("checkout/node_modules/pkg/index.js")
            .is_file()
    );

    // Foreign, symlinked, and replaced entries in .trash must stay untouched.
    let foreign = trash_root.join("foreign-1-1");
    fs::create_dir(&foreign).unwrap();
    fs::write(foreign.join(".nucleus-trash"), "unknown").unwrap();
    fs::write(foreign.join("keep"), "foreign").unwrap();

    let symlink_target = root.path().join("outside");
    fs::create_dir(&symlink_target).unwrap();
    fs::write(symlink_target.join("keep"), "target").unwrap();
    let linked = trash_root.join("linked-1-1");
    std::os::unix::fs::symlink(&symlink_target, &linked).unwrap();

    let entry = &entries[0];
    let name = entry.file_name().unwrap().to_str().unwrap();
    let (_, suffix) = name.split_once("task-trash-").unwrap();
    let (timestamp, _) = suffix.rsplit_once('-').unwrap();
    let reserved_ms: u64 = timestamp.parse().unwrap();
    let expiry = || {
        let settled_ms = fs::metadata(entry)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            .div_ceil(1_000_000);
        u64::try_from(settled_ms).unwrap().max(reserved_ms) + 60 * 60 * 1000
    };
    let expires = expiry();
    nucleus_work::prune_trash(storage.work(), expires - 1, |_| {
        panic!("entry is too young")
    })
    .unwrap();
    assert!(entries[0].exists());
    nucleus_work::prune_trash(storage.work(), expires, |entry| {
        assert_eq!(entry, entries[0]);
        false
    })
    .unwrap();
    assert!(entries[0].exists());

    let moved = entry.join("checkout");
    use_legacy_marker(&entry.join(".nucleus-trash"), &[entry, &moved]);
    let original = root.path().join("original");
    fs::rename(&moved, &original).unwrap();
    fs::create_dir(&moved).unwrap();
    let batch = nucleus_work::prune_trash_batch(
        storage.work(),
        u64::MAX,
        &mut nucleus_work::TrashPruneCursor::default(),
        |_| panic!("unverified trash cannot reach the custody check"),
    )
    .unwrap();
    assert_eq!(batch.verification_skips, 3);
    assert!(moved.is_dir(), "a replacement checkout must survive");
    fs::remove_dir(&moved).unwrap();
    fs::rename(original, &moved).unwrap();

    nucleus_work::prune_trash(storage.work(), expiry(), |_| true).unwrap();
    assert!(!entries[0].exists());
    assert!(foreign.join("keep").is_file());
    assert!(linked.is_symlink());
    assert!(symlink_target.join("keep").is_file());
}

// Convert a marker written by the real retirement path to the previous format,
// with a mount-local device number different from the one on disk now.
fn use_legacy_marker(marker: &Path, directories: &[&Path]) {
    use std::fmt::Write as _;

    let stamp = fs::read_to_string(marker).unwrap();
    let mut legacy = stamp
        .rsplitn(directories.len() + 1, ' ')
        .last()
        .unwrap()
        .to_owned();
    for directory in directories {
        let info = fs::metadata(directory).unwrap();
        write!(legacy, " {}:{}", info.dev() + 1, info.ino()).unwrap();
    }
    legacy.push('\n');
    fs::write(marker, legacy).unwrap();
}

#[test]
fn trash_pruning_keeps_proof_when_an_entry_cannot_be_removed() {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("repository");
    let head = repository(&repo);
    let worktrees = worktrees(home.path());
    let storage = SettingsFile::open(home.path()).unwrap().storage().unwrap();
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "failed")
        .unwrap();
    checkout.allocate(&head).unwrap();
    assert_eq!(checkout.retire(&head).unwrap(), Retirement::Removed);
    let trash = storage.work().path().join(".trash");
    let entry = fs::read_dir(&trash)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(entry.join("unexpected"), "keep").unwrap();
    let sweep = || {
        nucleus_work::prune_trash_batch(
            storage.work(),
            u64::MAX,
            &mut nucleus_work::TrashPruneCursor::default(),
            |_| true,
        )
        .unwrap()
    };
    let batch = sweep();
    assert_eq!(batch.failures.len(), 1);
    assert_eq!(batch.removed_entries, 0);
    assert!(batch.reclaimed_bytes > 0);
    assert!(entry.join(".nucleus-trash").is_file());
    fs::remove_file(entry.join("unexpected")).unwrap();
    let batch = sweep();
    assert!(batch.failures.is_empty());
    assert_eq!((batch.removed_entries, batch.reclaimed_bytes), (1, 0));
    assert!(!entry.exists());
}

#[test]
fn retire_recovers_interrupted_cleanup_without_dot_git_file_and_preserves_unpublished_work() {
    for delete_gitignore in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        repository(&repo);
        fs::create_dir(repo.join("tracked")).unwrap();
        for i in 0..1401 {
            fs::write(repo.join(format!("tracked/{i}")), "published").unwrap();
        }
        fs::write(repo.join(".gitignore"), "node_modules/\n").unwrap();
        git(&repo, &["add", "tracked", ".gitignore"]);
        git(&repo, &["commit", "-qm", "Publish large tracked tree"]);
        let published: Head = git(&repo, &["rev-parse", "HEAD"]).trim().parse().unwrap();

        let worktrees = worktrees(root.path());
        let storage = SettingsFile::open(root.path()).unwrap().storage().unwrap();
        let checkout = worktrees
            .checkout(&repo, "example/fixture", "task-1155")
            .unwrap();
        let sibling = worktrees
            .checkout(&repo, "example/fixture", "task-sibling")
            .unwrap();
        checkout.allocate(&published).unwrap();
        sibling.allocate(&published).unwrap();

        // Leave sibling prunable to confirm recovery never runs repository-wide prune.
        let sibling_admin = PathBuf::from(
            git(sibling.path(), &["rev-parse", "--absolute-git-dir"]).trim_end_matches('\n'),
        );
        fs::rename(sibling.path(), root.path().join("sibling-moved")).unwrap();

        fs::create_dir_all(checkout.path().join("node_modules/pkg")).unwrap();
        fs::write(checkout.path().join("node_modules/pkg/index.js"), "dep").unwrap();
        fs::remove_dir_all(checkout.path().join("tracked")).unwrap();
        fs::remove_file(checkout.path().join(".git")).unwrap();
        if delete_gitignore {
            fs::remove_file(checkout.path().join(".gitignore")).unwrap();
        }

        // Active observation still refuses a checkout missing .git.
        assert!(checkout.observe().is_err());
        assert!(checkout.allocate(&published).is_err());

        // Unpublished work must still block retirement even with .git missing.
        let draft = checkout.path().join("draft.md");
        fs::write(&draft, "unpublished draft").unwrap();
        assert_eq!(checkout.deletion_only_head().unwrap(), None);
        assert_eq!(checkout.retire(&published).unwrap(), Retirement::Retained);
        assert_eq!(fs::read_to_string(&draft).unwrap(), "unpublished draft");
        fs::remove_file(&draft).unwrap();

        let readme = checkout.path().join("README.md");
        fs::write(&readme, "modified tracked file").unwrap();
        assert_eq!(checkout.deletion_only_head().unwrap(), None);
        assert_eq!(checkout.retire(&published).unwrap(), Retirement::Retained);
        assert_eq!(
            fs::read_to_string(&readme).unwrap(),
            "modified tracked file"
        );
        fs::remove_file(&readme).unwrap();

        let other: Head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".parse().unwrap();
        assert_eq!(
            checkout.deletion_only_head().unwrap(),
            Some(published.clone())
        );
        assert_eq!(checkout.retire(&other).unwrap(), Retirement::Retained);
        assert!(checkout.path().is_dir());

        assert_eq!(checkout.retire(&published).unwrap(), Retirement::Removed);
        assert!(!checkout.path().exists());
        assert!(sibling_admin.is_dir());
        let listed = git(&repo, &["worktree", "list", "--porcelain"]);
        assert!(!listed.contains("ns-task-1155"));
        assert!(listed.contains("ns-task-sibling"));

        nucleus_work::prune_trash(storage.work(), u64::MAX, |_| true).unwrap();
    }
}

#[test]
fn retire_missing_dot_git_keeps_hidden_index_edits_and_foreign_directories() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let published = repository(&repo);
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "task-hidden")
        .unwrap();
    checkout.allocate(&published).unwrap();
    git(
        checkout.path(),
        &["update-index", "--skip-worktree", "README.md"],
    );
    let readme = checkout.path().join("README.md");
    fs::write(&readme, "hidden edit").unwrap();
    fs::remove_file(checkout.path().join(".git")).unwrap();

    assert_eq!(checkout.observe_for_retirement().unwrap(), Workspace::Dirty);
    assert_eq!(checkout.deletion_only_head().unwrap(), None);
    assert_eq!(checkout.retire(&published).unwrap(), Retirement::Retained);
    assert_eq!(fs::read_to_string(&readme).unwrap(), "hidden edit");

    let foreign = worktrees
        .checkout(&repo, "example/fixture", "task-foreign")
        .unwrap();
    fs::create_dir_all(foreign.path()).unwrap();
    fs::write(foreign.path().join("keep"), "foreign").unwrap();
    assert!(foreign.observe_for_retirement().is_err());
    assert!(foreign.retire(&published).is_err());
    assert_eq!(
        fs::read_to_string(foreign.path().join("keep")).unwrap(),
        "foreign"
    );
}

#[test]
fn prunable_registration_after_directory_move_cleans_up_on_retire_and_allocate() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let head = repository(&repo);
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "task-prunable")
        .unwrap();
    checkout.allocate(&head).unwrap();

    // Simulate interruption after renaming the directory away before removing Git registration.
    fs::rename(checkout.path(), root.path().join("moved-away")).unwrap();
    assert!(checkout.has_retirement_cleanup().unwrap());
    assert_eq!(checkout.retire(&head).unwrap(), Retirement::Removed);
    assert!(!checkout.has_retirement_cleanup().unwrap());
    assert_eq!(checkout.retire(&head).unwrap(), Retirement::Absent);

    checkout.allocate(&head).unwrap();
    fs::rename(checkout.path(), root.path().join("moved-again")).unwrap();
    assert!(checkout.has_retirement_cleanup().unwrap());
    assert_eq!(checkout.allocate(&head).unwrap(), Workspace::Clean(head));
}

#[test]
fn retire_refuses_locked_worktree_without_moving_directory() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let head = repository(&repo);
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "task-locked")
        .unwrap();
    checkout.allocate(&head).unwrap();
    let admin = PathBuf::from(
        git(checkout.path(), &["rev-parse", "--absolute-git-dir"]).trim_end_matches('\n'),
    );
    fs::write(admin.join("locked"), "manual lock").unwrap();

    assert!(checkout.retire(&head).is_err());
    assert!(checkout.path().is_dir());
    assert!(checkout.path().join("README.md").is_file());
}

#[test]
fn an_abandoned_job_removes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let head = repository(&repo);
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "task-abandoned")
        .unwrap();
    checkout.allocate(&head).unwrap();
    let observed = checkout.observe_for_retirement().unwrap();
    let redactor = Redactor::new([], RedactionRules::common());
    let published = head.clone();
    let job = checkout.job(LocalGit, redactor, move |checkout| {
        checkout.finish_retirement(observed, &published)
    });

    // The caller stopped waiting before the call reached its rename.
    let custody = Arc::new(Custody::default());
    custody.abandon();
    assert!(matches!(job(custody), Err(WorkError::Storage(_))));
    assert!(checkout.path().join(".git").is_file());
    assert_eq!(checkout.retire(&head).unwrap(), Retirement::Removed);
}

/// Stops the caller's wait as one named Git command starts.
struct AbandonAt(Arc<Custody>, &'static str);

impl GitPolicy for AbandonAt {
    fn isolate(&self, command: &mut Command) {
        if command.get_args().any(|argument| argument == self.1) {
            self.0.abandon();
        }
        LocalGit.isolate(command);
    }

    fn credential(&self, _: &str) -> Result<Option<GitCredential>, GitFailure> {
        Ok(None)
    }

    fn refresh_credential(&self, _: &GitCredential) -> Option<GitCredential> {
        None
    }
}

#[test]
#[expect(
    clippy::redundant_closure_for_method_calls,
    reason = "the method path is not general over the checkout's lifetime"
)]
fn abandonment_during_cat_file_does_not_create_proof_scratch() {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("repository");
    let head = repository(&repo);
    let worktrees = worktrees(home.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "proof")
        .unwrap();
    checkout.allocate(&head).unwrap();
    for file in [".git", ".gitignore"] {
        fs::remove_file(checkout.path().join(file)).unwrap();
    }
    fs::write(checkout.path().join("local.settings"), "ignored").unwrap();
    let storage = SettingsFile::open(home.path()).unwrap().storage().unwrap();
    let scratch = storage.scratch().path();
    assert!(!scratch.exists());

    let custody = Arc::new(Custody::default());
    let job = checkout.job(
        AbandonAt(Arc::clone(&custody), "cat-file"),
        Redactor::new([], RedactionRules::common()),
        |checkout| checkout.deletion_only_head(),
    );
    let result = job(custody);
    assert!(
        !scratch.exists(),
        "late proof created its scratch directory"
    );
    assert!(matches!(result, Err(WorkError::Storage(_))), "{result:?}");
}

/// Records whether each fetch started as an admitted mutation.
struct Fetches(Arc<Custody>, Arc<Mutex<Vec<bool>>>);

impl GitPolicy for Fetches {
    fn isolate(&self, command: &mut Command) {
        if command.get_args().any(|argument| argument == "fetch") {
            self.1.lock().unwrap().push(self.0.mutating());
        }
        LocalGit.isolate(command);
    }

    fn credential(&self, _: &str) -> Result<Option<GitCredential>, GitFailure> {
        Ok(None)
    }

    fn refresh_credential(&self, _: &GitCredential) -> Option<GitCredential> {
        None
    }
}

struct UnavailableCommitLookup;

impl GitPolicy for UnavailableCommitLookup {
    fn isolate(&self, command: &mut Command) {
        LocalGit.isolate(command);
        if command
            .get_args()
            .any(|argument| argument == "nucleus-commit-info")
        {
            command.current_dir("/dev/null");
        }
    }

    fn credential(&self, _: &str) -> Result<Option<GitCredential>, GitFailure> {
        Ok(None)
    }

    fn refresh_credential(&self, _: &GitCredential) -> Option<GitCredential> {
        None
    }
}

#[test]
fn published_start_distinguishes_absent_prerequisites_from_git_failures() {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("repository");
    let head = repository(&repo);
    git(&repo, &["remote", "add", "origin", "."]);
    let worktrees = worktrees(home.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "start")
        .unwrap();
    let landings = [Landing {
        prerequisite: "fixture#1".into(),
        commit: head,
    }];
    assert_eq!(
        checkout.published_start("main", &landings).unwrap(),
        landings[0].commit
    );

    let missing = "b".repeat(40);
    let landings = [Landing {
        prerequisite: "fixture#1".into(),
        commit: missing.parse().unwrap(),
    }];
    assert!(matches!(
        checkout.published_start("main", &landings),
        Err(WorkError::UnlandedPrerequisite { prerequisite, .. }) if prerequisite == "fixture#1"
    ));
    let unreadable = landings.clone();
    let job = checkout.job(
        UnavailableCommitLookup,
        Redactor::new([], RedactionRules::common()),
        move |checkout| checkout.published_start("main", &unreadable),
    );
    assert!(matches!(
        job(Arc::default()),
        Err(WorkError::Git {
            source: GitFailure::Unavailable { .. },
            ..
        })
    ));

    let loose_objects = repo.join(".git/objects/bb");
    fs::create_dir_all(&loose_objects).unwrap();
    fs::write(loose_objects.join(&missing[2..]), "damaged object").unwrap();
    let error = checkout
        .published_start("main", &landings)
        .expect_err("Git must report the corrupt object");
    assert!(
        matches!(&error, WorkError::Git { source: GitFailure::Refused { detail, .. }, .. }
            if detail.contains("is corrupt")),
        "{error}"
    );
}

#[test]
fn a_fetch_is_an_admitted_mutation_which_an_abandoned_call_never_starts() {
    let home = tempfile::tempdir().expect("scratch");
    let upstream = home.path().join("upstream");
    let registered = home.path().join("registered");
    repository(&upstream);
    git(
        home.path(),
        &[
            "clone",
            upstream.to_str().expect("path"),
            registered.to_str().expect("path"),
        ],
    );
    git(&upstream, &["commit", "--allow-empty", "-m", "Published"]);
    let head: Head = git(&upstream, &["rev-parse", "HEAD"])
        .trim()
        .parse()
        .expect("published head");
    git(&upstream, &["update-ref", "refs/pull/7/head", "HEAD"]);
    let worktrees = worktrees(home.path());
    let checkout = worktrees
        .checkout(&registered, "example/fixture", "fetching")
        .expect("checkout");
    let tracked = || git(&registered, &["rev-parse", "refs/remotes/origin/main"]);
    let before = tracked();
    let redactor = || Redactor::new([], RedactionRules::common());

    // A call whose caller gave up during an earlier read starts neither fetch.
    let fetches = Arc::new(Mutex::new(Vec::new()));
    let custody = Arc::new(Custody::default());
    custody.abandon();
    let policy = Fetches(Arc::clone(&custody), Arc::clone(&fetches));
    let job = checkout.job(policy, redactor(), |checkout| {
        checkout.published_start("main", &[])
    });
    assert!(matches!(job(custody), Err(WorkError::Storage(_))));
    let custody = Arc::new(Custody::default());
    // The read before the review fetch outlasts the caller.
    let policy = AbandonAt(Arc::clone(&custody), "cat-file");
    let review = head.clone();
    let job = checkout.job(policy, redactor(), move |checkout| {
        checkout.allocate_review(&review, 7)
    });
    assert!(matches!(job(custody), Err(WorkError::Storage(_))));
    assert_eq!(tracked(), before);
    assert!(!checkout.path().exists());
    assert!(fetches.lock().unwrap().is_empty());

    // A fetch which runs is held as a mutation for as long as it runs.
    for review in [true, false] {
        let custody = Arc::new(Custody::default());
        let policy = Fetches(Arc::clone(&custody), Arc::clone(&fetches));
        let head = head.clone();
        let job = checkout.job(policy, redactor(), move |checkout| {
            if review {
                checkout.allocate_review(&head, 7).map(drop)
            } else {
                checkout.published_start("main", &[]).map(drop)
            }
        });
        job(Arc::clone(&custody)).expect("fetch");
        assert!(!custody.mutating());
    }
    assert_eq!(*fetches.lock().unwrap(), [true, true]);
    assert_eq!(tracked().trim(), head.as_str());
}

#[test]
fn a_quarantine_abandoned_midway_deletes_no_further_custody() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let head = repository(&repo);
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "task-midway")
        .unwrap();
    checkout.allocate(&head).unwrap();
    let admin = git(checkout.path(), &["rev-parse", "--absolute-git-dir"]);
    let admin = Path::new(admin.trim_end_matches('\n'));
    fs::remove_file(admin.join("index")).unwrap();
    fs::write(admin.join("locked"), "initializing").unwrap();
    let custody = Arc::new(Custody::default());
    // The read before the branch delete outlasts the caller.
    let policy = AbandonAt(Arc::clone(&custody), "for-each-ref");
    let redactor = Redactor::new([], RedactionRules::common());
    let job = checkout.job(policy, redactor, |checkout| {
        checkout.quarantine_initialization(1000)
    });

    assert!(matches!(job(custody), Err(WorkError::Storage(_))));
    assert_eq!(
        git(&repo, &["rev-parse", "ns-task-midway"]).trim_end(),
        head.as_str()
    );
    // The marker keeps the next attempt from starting over.
    assert!(matches!(
        checkout.quarantine_initialization(2000),
        Err(WorkError::QuarantinePending)
    ));
}

#[test]
fn a_missing_work_root_is_unavailable_rather_than_an_absent_checkout() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let head = repository(&repo);
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "task-outage")
        .unwrap();
    checkout.allocate(&head).unwrap();
    let work = checkout.path().ancestors().nth(2).unwrap().to_owned();
    let away = root.path().join("work-away");
    fs::rename(&work, &away).unwrap();

    assert!(matches!(checkout.observe(), Err(WorkError::Storage(_))));
    assert!(matches!(
        checkout.allocate(&head),
        Err(WorkError::Storage(_))
    ));
    assert!(matches!(checkout.retire(&head), Err(WorkError::Storage(_))));
    assert!(!work.exists());

    fs::rename(&away, &work).unwrap();
    assert_eq!(checkout.observe().unwrap(), Workspace::Clean(head));
}

#[test]
fn terminal_retirement_keeps_unproved_files_and_trashes_an_empty_detached_directory() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let head = repository(&repo);
    let worktrees = worktrees(root.path());
    let storage = SettingsFile::open(root.path()).unwrap().storage().unwrap();
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "task-detached")
        .unwrap();
    checkout.allocate(&head).unwrap();

    fs::write(checkout.path().join("CLAUDE.md"), "notes").unwrap();
    fs::create_dir_all(checkout.path().join("apps/web")).unwrap();
    fs::write(checkout.path().join("apps/web/index.ts"), "export {};").unwrap();
    fs::remove_file(checkout.path().join(".git")).unwrap();

    // While git worktree list still names the path, terminal retirement keeps today's path.
    assert_eq!(
        checkout.observe_terminal_retirement().unwrap(),
        nucleus_work::TerminalWorkspace::Workspace(Workspace::Dirty)
    );
    assert_eq!(
        checkout
            .retire_detached_guarded(|step| step.claim().map(Some))
            .unwrap(),
        Retirement::Retained
    );
    assert!(checkout.path().is_dir());

    // Once the registration is gone too, git metadata is absent and the folder is detached.
    git(&repo, &["worktree", "prune"]);
    assert!(checkout.observe().is_err());
    assert!(checkout.observe_for_retirement().is_err());
    assert_eq!(
        checkout.observe_terminal_retirement().unwrap(),
        nucleus_work::TerminalWorkspace::DetachedWithFiles
    );
    assert_eq!(
        checkout
            .retire_detached_guarded(|step| step.claim().map(Some))
            .unwrap(),
        Retirement::Retained
    );
    assert_eq!(
        fs::read(checkout.path().join("CLAUDE.md")).unwrap(),
        b"notes"
    );
    assert_eq!(
        fs::read(checkout.path().join("apps/web/index.ts")).unwrap(),
        b"export {};"
    );
    for name in [".gitignore", "README.md", "CLAUDE.md"] {
        fs::remove_file(checkout.path().join(name)).unwrap();
    }
    fs::remove_dir_all(checkout.path().join("apps")).unwrap();
    assert_eq!(
        checkout.observe_terminal_retirement().unwrap(),
        nucleus_work::TerminalWorkspace::Detached
    );
    assert_eq!(
        checkout
            .retire_detached_guarded(|step| step.claim().map(Some))
            .unwrap(),
        Retirement::Removed
    );
    assert!(!checkout.path().exists());
    assert_eq!(
        checkout.observe_terminal_retirement().unwrap(),
        nucleus_work::TerminalWorkspace::Workspace(Workspace::Absent)
    );
    let entries: Vec<_> = fs::read_dir(storage.work().path().join(".trash"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].join("checkout").is_dir());
    nucleus_work::prune_trash(storage.work(), u64::MAX, |_| true).unwrap();
    assert_eq!(
        fs::read_dir(storage.work().path().join(".trash"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn guarded_retirement_preserves_late_edits_and_ref_changes_at_both_moves() {
    for (claim, move_ref) in [(1, false), (1, true), (2, false), (2, true)] {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let published = repository(&repo);
        let worktrees = worktrees(root.path());
        let checkout = worktrees
            .checkout(&repo, "example/fixture", "late")
            .unwrap();
        let initial = checkout.allocate(&published).unwrap();
        let admin =
            PathBuf::from(git(checkout.path(), &["rev-parse", "--absolute-git-dir"]).trim());
        let symbolic = fs::read(admin.join("HEAD")).unwrap();
        let changed = git(
            &repo,
            &["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "Late tip"],
        );
        let changed = changed.trim();
        let branch = format!("refs/heads/{}", checkout.branch());
        let tracked = checkout.path().join("README.md");
        let mut claims = 0;
        let outcome = checkout.finish_retirement_guarded(initial, Some(&published), |step| {
            let permit = step.claim()?;
            claims += 1;
            if claims == claim {
                if move_ref {
                    git(&repo, &["update-ref", &branch, changed, published.as_str()]);
                } else if claims == 2 {
                    let storage = SettingsFile::open(root.path()).unwrap().storage().unwrap();
                    let pending = fs::read_dir(storage.work().path().join(".trash"))
                        .unwrap()
                        .map(|entry| entry.unwrap().path())
                        .find(|path| path.extension().is_some_and(|ext| ext == "pending"))
                        .unwrap();
                    fs::write(pending.join("README.md"), b"late edit").unwrap();
                } else {
                    fs::write(&tracked, b"late edit").unwrap();
                }
            }
            Ok(Some(permit))
        });
        assert_eq!(outcome.unwrap(), Retirement::Retained);
        if claim == 2 {
            assert!(!checkout.path().exists());
            assert!(checkout.has_retirement_cleanup().unwrap());
            assert_eq!(checkout.retire(&published).unwrap(), Retirement::Retained);
        }
        assert_eq!(fs::read(admin.join("HEAD")).unwrap(), symbolic);
        let (tip, bytes) = if move_ref {
            (changed, "fixture")
        } else {
            (published.as_str(), "late edit")
        };
        assert_eq!(git(&repo, &["rev-parse", &branch]).trim(), tip);
        assert_eq!(fs::read_to_string(tracked).unwrap(), bytes);
        assert!(git(&repo, &["worktree", "list", "--porcelain"]).contains(&branch));
    }
}

#[test]
fn refused_staging_cleanup_preserves_substitutes_and_provisional_checkout() {
    #[derive(Clone, Copy, Debug)]
    enum Change {
        Directory,
        Marker,
        OccupiedTarget,
        RecoverableSibling,
    }

    for change in [
        Change::Directory,
        Change::Marker,
        Change::OccupiedTarget,
        Change::RecoverableSibling,
    ] {
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("repository");
        let head = repository(&repo);
        let worktrees = worktrees(home.path());
        let storage = SettingsFile::open(home.path()).unwrap().storage().unwrap();
        let trash = storage.work().path().join(".trash");
        let checkout = worktrees
            .checkout(&repo, "example/fixture", "staging")
            .unwrap();
        let initial = checkout.allocate(&head).unwrap();
        let saved = home.path().join("saved-staging");
        let mut staged = None;
        let result = checkout.finish_retirement_guarded(initial, Some(&head), |step| {
            let permit = step.claim()?;
            let entry = fs::read_dir(&trash)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let marker = entry.join(".nucleus-trash");
            let pending = entry.with_extension("pending");
            let proof = fs::read(&marker).unwrap();
            match change {
                Change::Directory => {
                    fs::rename(&entry, &saved).unwrap();
                    fs::create_dir(&entry).unwrap();
                    fs::write(&marker, &proof).unwrap();
                }
                Change::Marker => fs::write(&marker, "foreign marker").unwrap(),
                Change::OccupiedTarget => {
                    fs::create_dir(&pending).unwrap();
                    fs::write(pending.join("keep"), "occupied").unwrap();
                }
                Change::RecoverableSibling => fs::rename(checkout.path(), &pending).unwrap(),
            }
            assert!(staged.replace((entry, proof)).is_none());
            Ok(Some(permit))
        });
        let (entry, proof) = staged.unwrap();
        let marker = entry.join(".nucleus-trash");
        let pending = entry.with_extension("pending");
        let wanted = if matches!(change, Change::Marker) {
            b"foreign marker".as_slice()
        } else {
            proof.as_slice()
        };
        assert_eq!(fs::read(&marker).unwrap(), wanted, "{change:?}");
        match change {
            Change::Directory => {
                assert_eq!(result.unwrap(), Retirement::Retained);
                assert_eq!(fs::read(saved.join(".nucleus-trash")).unwrap(), proof);
            }
            Change::Marker => assert_eq!(result.unwrap(), Retirement::Retained),
            Change::OccupiedTarget => {
                assert!(matches!(result, Err(WorkError::Filesystem(error))
                    if error.kind() == std::io::ErrorKind::AlreadyExists));
                assert_eq!(
                    fs::read_to_string(pending.join("keep")).unwrap(),
                    "occupied"
                );
            }
            Change::RecoverableSibling => {
                assert_eq!(result.unwrap(), Retirement::Retained);
                assert!(checkout.has_retirement_cleanup().unwrap());
                nucleus_work::prune_trash(storage.work(), u64::MAX, |_| true).unwrap();
                assert!(pending.join(".git").is_file());
                use_legacy_marker(&marker, &[&entry, &pending]);
                assert_eq!(
                    checkout
                        .finish_retirement(Workspace::Absent, &head)
                        .unwrap(),
                    Retirement::Retained
                );
                assert!(!pending.exists());
                assert!(!entry.exists());
            }
        }
        assert_eq!(checkout.observe().unwrap(), Workspace::Clean(head));
    }
}

#[test]
fn retirement_retains_a_directory_recreated_during_registration_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    let head = repository(&repo);
    let worktrees = worktrees(root.path());
    let checkout = worktrees
        .checkout(&repo, "example/fixture", "recreated")
        .unwrap();
    let initial = checkout.allocate(&head).unwrap();
    let mut admissions = 0;

    let outcome = checkout
        .finish_retirement_guarded(initial, Some(&head), |step| {
            admissions += 1;
            if admissions == 3 {
                assert!(!checkout.path().exists());
                fs::create_dir(checkout.path()).unwrap();
                fs::write(checkout.path().join("new-notes.md"), "keep").unwrap();
            }
            step.claim().map(Some)
        })
        .unwrap();

    assert_eq!(outcome, Retirement::Retained);
    assert_eq!(admissions, 3);
    assert_eq!(
        fs::read_to_string(checkout.path().join("new-notes.md")).unwrap(),
        "keep"
    );
    assert!(git(&repo, &["worktree", "list", "--porcelain"]).contains("ns-recreated"));
}

#[test]
fn detached_retirement_retains_when_metadata_registration_or_folder_changes_before_guarded_step() {
    #[derive(Clone, Copy)]
    enum Race {
        DotGitCreated,
        RegistrationRestored,
        FolderReplaced,
    }

    for (index, race) in [
        Race::DotGitCreated,
        Race::RegistrationRestored,
        Race::FolderReplaced,
    ]
    .into_iter()
    .enumerate()
    {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let head = repository(&repo);
        let worktrees = worktrees(root.path());
        let storage = SettingsFile::open(root.path()).unwrap().storage().unwrap();
        let checkout = worktrees
            .checkout(&repo, "example/fixture", &format!("task-race-{index}"))
            .unwrap();
        checkout.allocate(&head).unwrap();

        let admin = PathBuf::from(
            git(checkout.path(), &["rev-parse", "--absolute-git-dir"]).trim_end_matches('\n'),
        );
        let saved_admin = root.path().join("saved-admin");
        if matches!(race, Race::RegistrationRestored) {
            fs::rename(&admin, &saved_admin).unwrap();
        }
        fs::remove_file(checkout.path().join(".git")).unwrap();
        git(&repo, &["worktree", "prune"]);
        fs::remove_file(checkout.path().join(".gitignore")).unwrap();
        fs::remove_file(checkout.path().join("README.md")).unwrap();
        assert_eq!(
            checkout.observe_terminal_retirement().unwrap(),
            nucleus_work::TerminalWorkspace::Detached
        );

        let path = checkout.path().to_owned();
        let replaced = root.path().join("replaced-folder");
        let outcome = checkout
            .retire_detached_guarded(|step| {
                match race {
                    Race::DotGitCreated => {
                        fs::write(path.join(".git"), "gitdir: /nonexistent\n").unwrap();
                    }
                    Race::RegistrationRestored => {
                        fs::create_dir_all(admin.parent().unwrap()).unwrap();
                        fs::rename(&saved_admin, &admin).unwrap();
                    }
                    Race::FolderReplaced => {
                        fs::rename(&path, &replaced).unwrap();
                        fs::create_dir(&path).unwrap();
                        fs::write(path.join("CLAUDE.md"), "fresh").unwrap();
                    }
                }
                step.claim().map(Some)
            })
            .unwrap();

        assert_eq!(outcome, Retirement::Retained);
        assert!(path.is_dir());
        assert_eq!(
            fs::read_dir(storage.work().path().join(".trash"))
                .unwrap()
                .count(),
            0
        );
        match race {
            Race::DotGitCreated => assert!(path.join(".git").is_file()),
            Race::RegistrationRestored => assert!(admin.is_dir()),
            Race::FolderReplaced => {
                assert_eq!(fs::read_to_string(path.join("CLAUDE.md")).unwrap(), "fresh");
            }
        }
    }
}

#[test]
fn git_timeout_aborts_slow_command_and_reports_elapsed_budget() {
    let home = tempfile::tempdir().expect("scratch");
    let root = home.path().canonicalize().expect("canonical scratch");
    let repo = root.join("registered");
    repository(&repo);
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "git@example.invalid:fixture/repo.git",
        ],
    );
    let slow_ssh = root.join("slow-ssh");
    fs::write(&slow_ssh, "#!/bin/sh\nexec sleep 5\n").expect("write slow ssh");
    fs::set_permissions(&slow_ssh, fs::Permissions::from_mode(0o700)).expect("chmod slow ssh");
    git(
        &repo,
        &["config", "core.sshCommand", slow_ssh.to_str().unwrap()],
    );
    git(&repo, &["config", "ssh.variant", "simple"]);

    let budget = Duration::from_millis(150);
    let worktrees = worktrees(&root).with_git_timeout(budget);
    let checkout = worktrees
        .checkout(&repo, "fixture/repo", "timeout-case")
        .unwrap();
    let error = checkout
        .published_start("main", &[])
        .expect_err("slow fetch must time out");
    assert!(
        matches!(
            error,
            WorkError::Git {
                operation: GitOperation::Fetch,
                source: GitFailure::TimedOut { after, .. },
                ..
            } if after == budget
        ),
        "expected fetch timeout at {budget:?}, got {error:?}"
    );
}

#[derive(Clone)]
struct ToggleRemovalGit {
    bin: PathBuf,
    block_remove: Arc<std::sync::atomic::AtomicBool>,
}

impl GitPolicy for ToggleRemovalGit {
    fn isolate(&self, command: &mut Command) {
        LocalGit.isolate(command);
        if self.block_remove.load(std::sync::atomic::Ordering::Relaxed)
            && command.get_args().any(|arg| arg == "remove")
        {
            let path = std::env::join_paths([
                self.bin.clone(),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ])
            .expect("join PATH");
            command.env("PATH", path);
        }
    }

    fn credential(&self, _: &str) -> Result<Option<GitCredential>, GitFailure> {
        Ok(None)
    }

    fn refresh_credential(&self, _: &GitCredential) -> Option<GitCredential> {
        None
    }
}

#[test]
fn git_removal_timeout_kills_process_group_and_reports_elapsed_budget() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let home = tempfile::tempdir().expect("scratch");
    let root = home.path().canonicalize().expect("canonical scratch");
    let repo = root.join("registered");
    let head = repository(&repo);

    let bin = root.join("bin");
    fs::create_dir(&bin).expect("create fake git bin dir");
    let pid_file = root.join("descendant.pid");
    let fake_git = bin.join("git");
    fs::write(
        &fake_git,
        format!(
            "#!/bin/sh\nsleep 30 &\necho $! > '{p}.tmp' && mv '{p}.tmp' '{p}'\nwait\n",
            p = pid_file.display()
        ),
    )
    .expect("write fake git wrapper");
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o700)).expect("chmod fake git");

    let budget = Duration::from_millis(400);
    let block_remove = Arc::new(AtomicBool::new(true));
    let policy = ToggleRemovalGit {
        bin,
        block_remove: Arc::clone(&block_remove),
    };
    let redactor = Redactor::new([], RedactionRules::common());
    let worktrees =
        worktrees_with_policy(&root, redactor.clone(), &policy).with_git_timeout(budget);
    let checkout = worktrees
        .checkout(&repo, "fixture/repo", "removal-timeout-case")
        .unwrap();
    checkout.allocate(&head).unwrap();

    // Run retirement through an explicit shared Custody so we can assert on
    // the exact timed-out operation's custody and retry through it.
    let custody = Arc::new(Custody::default());
    let head_for_job = head.clone();
    let timed_out_job = checkout.job(policy.clone(), redactor.clone(), move |c| {
        c.retire(&head_for_job)
    });
    let error =
        timed_out_job(Arc::clone(&custody)).expect_err("slow git worktree remove must time out");
    assert!(
        matches!(
            error,
            WorkError::Git {
                operation: GitOperation::Other,
                ref command,
                source: GitFailure::TimedOut { after, .. },
                ..
            } if command == "git worktree remove" && after == budget
        ),
        "expected git worktree remove timeout at {budget:?}, got {error:?}"
    );
    assert!(
        !custody.mutating(),
        "timed-out removal must release its own custody"
    );

    // The descendant process in the killed process group must be dead.
    let descendant_pid: i32 = fs::read_to_string(&pid_file)
        .expect("read descendant pid")
        .trim()
        .parse()
        .expect("parse descendant pid");
    let pid = rustix::process::Pid::from_raw(descendant_pid).expect("nonzero pid");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while rustix::process::test_kill_process(pid).is_ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "descendant pid {descendant_pid} survived process-group kill"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Stop blocking removal and retry through the exact same custody.
    block_remove.store(false, Ordering::Relaxed);
    let retry_worktrees = worktrees_with_policy(&root, redactor.clone(), &policy);
    let retry_checkout = retry_worktrees
        .checkout(&repo, "fixture/repo", "removal-timeout-case")
        .unwrap();
    let head_for_retry = head.clone();
    let retry_job =
        retry_checkout.job(policy.clone(), redactor, move |c| c.retire(&head_for_retry));
    assert_eq!(
        retry_job(Arc::clone(&custody)).unwrap(),
        Retirement::Removed
    );
    assert!(!custody.mutating());
}

#[path = "worktrees/effigy.rs"]
mod effigy;
