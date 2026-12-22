use std::{sync::mpsc, thread, time::SystemTime};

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
        let outcome = effigy.sweep_due(SystemTime::now()).unwrap().unwrap();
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
        let running = scope.spawn(move || effigy.sweep_due(now).unwrap().unwrap());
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
                .sweep_due(now + sweep_interval)
                .unwrap()
                .is_none()
        );
        drop(release);
        assert_eq!(running.join().unwrap().outcome, "retired");
    });
    let next = fixture.effigy();
    assert!(
        next.sweep_due(now + Duration::from_hours(23))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        next.sweep_due(now + sweep_interval)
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
    let result = next.sweep_due(now + sweep_interval * 2).unwrap().unwrap();
    assert_eq!(result.outcome, "skipped");
    assert!(result.failed);
    assert_eq!(fixture.calls().len(), 5);
    assert!(fixture.calls()[4].ends_with("|container retire --help"));
}
