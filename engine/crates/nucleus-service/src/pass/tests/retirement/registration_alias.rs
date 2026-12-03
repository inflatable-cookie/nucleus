use super::*;

struct AliasFixture {
    removal: RemovalFixture,
    alias: PathBuf,
    backlink: PathBuf,
}

impl AliasFixture {
    async fn new() -> Self {
        let removal = RemovalFixture::new().await;
        let alias = removal.home.path().join("checkout-bucket-alias");
        let backlink = alias.join(removal.path.file_name().unwrap()).join(".git");
        symlink(removal.path.parent().unwrap(), &alias).unwrap();
        Self {
            removal,
            alias,
            backlink,
        }
    }

    fn register_alias(&self) {
        fs::write(
            self.removal.admin.join("gitdir"),
            format!("{}\n", self.backlink.display()),
        )
        .unwrap();
        assert!(self.has_cleanup(), "the resolvable alias matches the task");
    }

    fn has_cleanup(&self) -> bool {
        let fixture = &self.removal;
        let registered = fixture.service.fixture().checkout;
        fixture
            .service
            .worktrees()
            .registered(&registered, REPOSITORY, &fixture.row.task.identity().id)
            .unwrap()
            .has_retirement_cleanup()
            .unwrap()
    }

    fn loop_alias(&self) {
        fs::remove_file(&self.alias).unwrap();
        symlink(&self.alias, &self.alias).unwrap();
    }

    fn repair_alias(&self) {
        fs::remove_file(&self.alias).unwrap();
        symlink(self.removal.path.parent().unwrap(), &self.alias).unwrap();
    }

    async fn assert_pending(&self, outcome: Result<Action, ServiceError>, starts: usize) {
        let fixture = &self.removal;
        assert!(
            fixture.pending().await,
            "retirement settled with {outcome:?}"
        );
        assert!(
            matches!(
                outcome,
                Err(ServiceError::Workspace(WorkError::Filesystem(ref error)))
                    if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
            ),
            "{outcome:?}"
        );
        assert_eq!(
            fixture
                .service
                .state
                .lock()
                .await
                .store
                .pending_checkout_cleanup()
                .unwrap(),
            Vec::<String>::new(),
            "an unresolved alias stays on automatic retry"
        );
        assert_eq!(fixture.starts(), starts);
        assert!(!fixture.path.exists());
        assert_eq!(
            fs::read_to_string(fixture.admin.join("gitdir")).unwrap(),
            format!("{}\n", self.backlink.display())
        );
    }

    async fn recover(&self, starts: usize) {
        let fixture = &self.removal;
        self.repair_alias();
        assert!(self.has_cleanup());
        fixture.wake().await;
        assert_eq!(fixture.pass().await.unwrap(), Action::Nothing);
        assert_eq!(fixture.starts(), starts + 1);
        assert!(!fixture.pending().await);
        assert!(!fixture.admin.exists());
        assert!(!self.has_cleanup());
    }
}

#[tokio::test]
async fn unresolved_alias_prevents_registration_removal_and_settlement() {
    let alias = AliasFixture::new().await;
    let fixture = &alias.removal;
    alias.register_alias();
    alias.loop_alias();
    fixture.release();
    fixture.wake().await;
    alias.assert_pending(fixture.pass().await, 0).await;
    alias.recover(0).await;
}

#[tokio::test]
async fn unresolved_replacement_alias_after_git_removal_prevents_settlement() {
    let alias = AliasFixture::new().await;
    let fixture = &alias.removal;
    fs::write(fixture.gate.join("after-remove"), []).unwrap();
    fixture.wake().await;
    let replace = async {
        fixture.started().await;
        assert!(!fixture.admin.exists(), "Git removed the old registration");
        assert!(
            !alias.has_cleanup(),
            "the checkout registration is genuinely absent"
        );
        let registered = fixture.service.fixture().checkout;
        git(
            &registered,
            &[
                "worktree",
                "add",
                fixture.path.to_str().unwrap(),
                "ns-settled-custody",
            ],
        );
        fs::rename(
            &fixture.path,
            fixture.home.path().join("replacement-checkout"),
        )
        .unwrap();
        alias.register_alias();
        alias.loop_alias();
        fixture.release();
    };
    let (outcome, ()) = tokio::join!(fixture.pass(), replace);
    alias.assert_pending(outcome, 1).await;
    alias.recover(1).await;
}

#[tokio::test]
async fn absent_task_settles_with_a_resolvable_unrelated_same_basename() {
    let fixture = RemovalFixture::new().await;
    let registered = fixture.service.fixture().checkout;
    git(
        &registered,
        &["worktree", "remove", "--", fixture.path.to_str().unwrap()],
    );
    let unrelated = fixture.home.path().join(fixture.path.file_name().unwrap());
    git(
        &registered,
        &["worktree", "add", "--detach", unrelated.to_str().unwrap()],
    );
    let admin = PathBuf::from(git(&unrelated, &["rev-parse", "--absolute-git-dir"]).trim());
    let alias = fixture.home.path().join("unrelated-bucket-alias");
    symlink(unrelated.parent().unwrap(), &alias).unwrap();
    let backlink = alias.join(unrelated.file_name().unwrap()).join(".git");
    let gitdir = format!("{}\n", backlink.display());
    fs::write(admin.join("gitdir"), &gitdir).unwrap();
    fixture.release();
    fixture.wake().await;
    assert_eq!(fixture.pass().await.unwrap(), Action::Nothing);
    assert!(!fixture.pending().await);
    assert_eq!(fixture.starts(), 0);
    assert_eq!(fs::read_to_string(admin.join("gitdir")).unwrap(), gitdir);
    assert!(unrelated.join(".git").is_file());
}
