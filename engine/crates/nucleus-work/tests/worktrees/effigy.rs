use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::SystemTime,
};

use nucleus_work::Effigy;

use super::*;

const HELP: &str = "printf '%s\n' '  --worktree  Retire this linked checkout'";

struct Fixture {
    home: tempfile::TempDir,
    bin: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().expect("scratch");
        let bin = home.path().join("bin");
        fs::create_dir(&bin).unwrap();
        Self { home, bin }
    }

    fn install(&self, help: &str, retire: &str) {
        let script = self.bin.join("effigy.next");
        fs::write(
            &script,
            format!(
                r#"#!/bin/sh
printf '%s|%s\n' "$PWD" "$*" >> "${{0%/*}}/calls"
case "$*" in
    'container retire --help') {help} ;;
    'container retire --worktree --yes --json'|'container retire --dead --yes --json') {retire} ;;
    *) exit 99 ;;
esac
"#,
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        fs::rename(script, self.bin.join("effigy")).unwrap();
    }

    fn effigy(&self) -> Effigy {
        Effigy::with_path(
            self.home.path(),
            self.bin.clone().into_os_string(),
            Duration::from_millis(500),
        )
    }

    fn effigy_with_probe_ttl(&self, ttl: Duration) -> Effigy {
        self.effigy().with_capability_ttl(ttl)
    }

    fn install_wrapper(&self, help: &str) {
        let target = self.home.path().join("installed-effigy");
        fs::write(
            self.bin.join("effigy"),
            format!("#!/bin/sh\nexec '{}' \"$@\"\n", target.display()),
        )
        .unwrap();
        fs::set_permissions(self.bin.join("effigy"), fs::Permissions::from_mode(0o755)).unwrap();
        self.write_wrapper_target(help);
    }

    fn write_wrapper_target(&self, help: &str) {
        let target = self.home.path().join("installed-effigy");
        let script = self.home.path().join("installed-effigy.next");
        fs::write(
            &script,
            format!(
                r#"#!/bin/sh
printf '%s|%s\n' "$PWD" "$*" >> "{}"
case "$*" in
    'container retire --help') {help} ;;
    'container retire --dead --yes --json') printf '%s\n' '{{"outcome":"retired"}}' ;;
    *) exit 99 ;;
esac
"#,
                self.bin.join("calls").display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        fs::rename(script, target).unwrap();
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.bin.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn remove_checkout(
        &self,
        effigy: Arc<Effigy>,
        with_config: bool,
    ) -> (PathBuf, Vec<nucleus_work::EffigyOutcome>) {
        let repo = self.home.path().join("registered");
        let mut head = repository(&repo);
        if with_config {
            fs::write(repo.join("effigy.toml"), "# bundle fixture\n").unwrap();
            git(&repo, &["add", "effigy.toml"]);
            git(&repo, &["commit", "-m", "Configure Effigy"]);
            head = git(&repo, &["rev-parse", "HEAD"]).trim().parse().unwrap();
        }
        let (report, outcomes) = mpsc::channel();
        let worktrees = worktrees(self.home.path()).with_effigy(effigy, move |task, outcome| {
            assert_eq!(task, "effigy");
            report.send(outcome).unwrap();
        });
        let checkout = worktrees
            .checkout(&repo, "example/fixture", "effigy")
            .unwrap();
        checkout.allocate(&head).unwrap();
        let path = checkout.path().to_owned();
        assert_eq!(checkout.retire(&head).unwrap(), Retirement::Removed);
        assert!(!path.exists());
        assert!(!git(&repo, &["worktree", "list", "--porcelain"]).contains(path.to_str().unwrap()));
        assert!(repo.join(".git").is_dir());
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]).trim(), head.as_str());
        (path, outcomes.try_iter().collect())
    }
}

#[test]
fn effigy_outcomes_do_not_prevent_worktree_removal() {
    for (script, config, expected, detail, failed) in [
        (
            Some(r#"printf '%s\n' '{"outcome":"retired","extra":true}'"#),
            true,
            "retired",
            None,
            false,
        ),
        (
            Some(r#"printf '%s\n' '{"outcome":"nothing_to_retire"}'"#),
            true,
            "nothing_to_retire",
            None,
            false,
        ),
        (
            Some(r#"printf '%s\n' '{"outcome":"not_applicable"}'"#),
            true,
            "not_applicable",
            None,
            false,
        ),
        (
            Some(r#"printf '%s\n' '{"outcome":"incomplete","cause":"volume busy"}'; exit 1"#),
            true,
            "incomplete",
            Some("volume busy"),
            true,
        ),
        (
            Some("printf '%s\n' 'unknown option' >&2; exit 2"),
            true,
            "unsupported_worktree_retire",
            Some("unknown option"),
            true,
        ),
        (
            Some("/bin/sleep 60 & wait"),
            true,
            "timed_out",
            Some("limit"),
            true,
        ),
        (None, true, "skipped", Some("not on PATH"), true),
        (Some("exit 99"), false, "no_effigy_config", None, false),
    ] {
        let fixture = Fixture::new();
        if let Some(script) = script {
            fixture.install(HELP, script);
        }
        let (path, outcomes) = fixture.remove_checkout(Arc::new(fixture.effigy()), config);
        assert_eq!(outcomes.len(), 1);
        let result = &outcomes[0];
        assert_eq!(result.outcome, expected);
        assert_eq!(result.failed, failed);
        assert_eq!(
            result
                .detail
                .as_deref()
                .map(|actual| actual.contains(detail.unwrap_or_default())),
            detail.map(|_| true),
        );
        if script.is_some() && config {
            let maintenance = fixture
                .home
                .path()
                .canonicalize()
                .unwrap()
                .join("effigy-maintenance");
            // The help probe runs outside the checkout. This exact call is the
            // only invocation whose cwd is the checkout.
            assert_eq!(
                fixture.calls(),
                [
                    format!("{}|container retire --help", maintenance.display()),
                    format!(
                        "{}|container retire --worktree --yes --json",
                        path.display()
                    ),
                ],
            );
        } else {
            assert!(fixture.calls().is_empty());
        }
    }
}

#[test]
fn effigy_failing_probe_blocks_worktree_and_dead_stack_retirement() {
    for help in ["printf '%s\n' --worktree; exit 1", "printf '%s\n' --dead"] {
        let fixture = Fixture::new();
        fixture.install(help, "exit 99");
        let effigy = Arc::new(fixture.effigy());
        let (_, outcomes) = fixture.remove_checkout(Arc::clone(&effigy), true);
        assert_eq!(outcomes[0].outcome, "skipped");
        assert!(outcomes[0].failed);
        let outcome = effigy
            .sweep_due(SystemTime::now(), &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert!(outcome.failed);
        assert_eq!(outcome.outcome, "skipped");
        let calls = fixture.calls();
        assert_eq!(calls.len(), if help.ends_with("--dead") { 1 } else { 2 });
        assert!(
            calls
                .iter()
                .all(|call| call.ends_with("|container retire --help"))
        );
    }
}

#[test]
fn effigy_capability_cache_expires_for_wrapper_upgrades_and_downgrades() {
    let fixture = Fixture::new();
    fixture.install_wrapper("printf '%s\\n' --dead");
    let wrapper = fixture.bin.join("effigy");
    let wrapper_stamp = fs::metadata(&wrapper).unwrap();
    let ttl = Duration::from_millis(500);
    let effigy = fixture.effigy_with_probe_ttl(ttl);
    let now = SystemTime::now();
    let interval = Duration::from_hours(24);
    let help_calls = |calls: &[String]| {
        calls
            .iter()
            .filter(|call| call.ends_with("|container retire --help"))
            .count()
    };

    let first = effigy
        .sweep_due(now, &AtomicBool::new(false))
        .unwrap()
        .unwrap();
    assert_eq!(first.outcome, "skipped");
    assert!(first.failed);
    assert_eq!(fixture.calls().len(), 1);
    assert_eq!(help_calls(&fixture.calls()), 1);

    fixture.write_wrapper_target(HELP);
    let second = effigy
        .sweep_due(now + interval, &AtomicBool::new(false))
        .unwrap()
        .unwrap();
    assert_eq!(second.outcome, "skipped");
    assert!(second.failed);
    assert_eq!(fixture.calls().len(), 1);

    thread::sleep(ttl + Duration::from_millis(100));
    let third = effigy
        .sweep_due(now + interval * 2, &AtomicBool::new(false))
        .unwrap()
        .unwrap();
    assert_eq!(third.outcome, "retired");
    assert!(!third.failed);
    let calls = fixture.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(help_calls(&calls), 2);
    assert!(calls[2].ends_with("|container retire --dead --yes --json"));

    fixture.write_wrapper_target("printf '%s\\n' --dead");
    let fourth = effigy
        .sweep_due(now + interval * 3, &AtomicBool::new(false))
        .unwrap()
        .unwrap();
    assert_eq!(fourth.outcome, "retired");
    assert!(!fourth.failed);
    let calls = fixture.calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(help_calls(&calls), 2);
    assert!(calls[3].ends_with("|container retire --dead --yes --json"));

    thread::sleep(ttl + Duration::from_millis(100));
    let fifth = effigy
        .sweep_due(now + interval * 4, &AtomicBool::new(false))
        .unwrap()
        .unwrap();
    assert_eq!(fifth.outcome, "skipped");
    assert!(fifth.failed);
    let calls = fixture.calls();
    assert_eq!(calls.len(), 5);
    assert_eq!(help_calls(&calls), 3);
    assert!(calls[4].ends_with("|container retire --help"));

    let after_stamp = fs::metadata(&wrapper).unwrap();
    assert_eq!(after_stamp.dev(), wrapper_stamp.dev());
    assert_eq!(after_stamp.ino(), wrapper_stamp.ino());
    assert_eq!(after_stamp.mtime(), wrapper_stamp.mtime());
    assert_eq!(after_stamp.mtime_nsec(), wrapper_stamp.mtime_nsec());
}

#[test]
fn effigy_daily_sweep_is_persistent_and_excludes_concurrent_sweeps() {
    let fixture = Fixture::new();
    fixture.install(
        HELP,
        r#"
            while [ ! -f release ]; do /bin/sleep 0.01; done
            printf '%s\n' '{"outcome":"retired"}'
        "#,
    );
    let now = SystemTime::now();
    let sweep_interval = Duration::from_hours(24);
    let maintenance = fixture
        .home
        .path()
        .canonicalize()
        .unwrap()
        .join("effigy-maintenance");
    thread::scope(|scope| {
        struct ReleaseOnDrop(PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = fs::write(&self.0, "");
            }
        }
        let effigy = fixture.effigy();
        let running = scope.spawn(move || {
            effigy
                .sweep_due(now, &AtomicBool::new(false))
                .unwrap()
                .unwrap()
        });
        let release = ReleaseOnDrop(maintenance.join("release"));
        let observed_by = std::time::Instant::now() + Duration::from_secs(10);
        while fixture.calls().len() < 2 {
            assert!(
                std::time::Instant::now() < observed_by,
                "sweep did not start"
            );
            thread::sleep(Duration::from_millis(10));
        }
        // Even a caller for the next day cannot overlap the first sweep.
        assert!(
            fixture
                .effigy()
                .sweep_due(now + sweep_interval, &AtomicBool::new(false))
                .unwrap()
                .is_none()
        );
        drop(release);
        assert_eq!(running.join().unwrap().outcome, "retired");
    });
    let next = fixture.effigy();
    assert!(
        next.sweep_due(now + Duration::from_hours(23), &AtomicBool::new(false))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        next.sweep_due(now + sweep_interval, &AtomicBool::new(false))
            .unwrap()
            .unwrap()
            .outcome,
        "retired",
    );
    assert_eq!(
        fixture.calls(),
        [
            format!("{}|container retire --help", maintenance.display()),
            format!(
                "{}|container retire --dead --yes --json",
                maintenance.display()
            ),
            format!("{}|container retire --help", maintenance.display()),
            format!(
                "{}|container retire --dead --yes --json",
                maintenance.display()
            ),
        ],
    );
    fixture.install("printf '%s\n' --dead", "exit 99");
    let result = next
        .sweep_due(now + sweep_interval * 2, &AtomicBool::new(false))
        .unwrap()
        .unwrap();
    assert_eq!(result.outcome, "skipped");
    assert!(result.failed);
    assert_eq!(fixture.calls().len(), 5);
    assert!(fixture.calls()[4].ends_with("|container retire --help"));
}

#[test]
fn effigy_cancelled_sweep_kills_its_process_group() {
    // Hang in the capability probe and in the sweep itself.
    let hang = "/bin/sleep 300 & echo $! > sleeper.next; /bin/mv sleeper.next sleeper; wait";
    for (help, outcome) in [(HELP, "cancelled"), (hang, "skipped")] {
        let fixture = Fixture::new();
        fixture.install(help, hang);
        let effigy = fixture.effigy();
        let cancelled = AtomicBool::new(false);
        let sleeper = fixture.home.path().join("effigy-maintenance/sleeper");
        let result = thread::scope(|scope| {
            let running = scope.spawn(|| effigy.sweep_due(SystemTime::now(), &cancelled));
            let deadline = std::time::Instant::now() + Duration::from_secs(4);
            while !sleeper.exists() && std::time::Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            cancelled.store(true, Ordering::Release);
            running.join().unwrap().unwrap().unwrap()
        });
        assert_eq!(result.outcome, outcome);
        assert!(result.failed);
        let pid: i32 = fs::read_to_string(&sleeper)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let pid = rustix::process::Pid::from_raw(pid).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while rustix::process::test_kill_process(pid).is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "the sweep's child outlived it"
            );
            thread::sleep(Duration::from_millis(10));
        }
        // A sweep that starts already cancelled does nothing.
        let calls = fixture.calls().len();
        let later = SystemTime::now() + Duration::from_hours(48);
        assert!(effigy.sweep_due(later, &cancelled).unwrap().is_none());
        assert_eq!(fixture.calls().len(), calls);
    }
}
