//! `release activate` and `rollback` against staged releases and a real
//! engine. The legacy installation runs from the builds root.

use std::{
    fs::{self, File},
    net::{Ipv4Addr, SocketAddr, TcpListener},
    os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Output,
    time::Duration,
};

use rustix::{
    fs::{FlockOperation, flock},
    process::{Pid, Signal, kill_process},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{process::Command, time::timeout};

const KEY: &str = "abababababababababababababababababababababababababababababababab";
const CLI: &str = env!("CARGO_BIN_EXE_nucleus");
const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const OLD: &str = "cccccccccccccccccccccccccccccccccccccccc";
const D: &str = "dddddddddddddddddddddddddddddddddddddddd";
const E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
// Real engines start and stop on a scratch volume shared with builds.
const TIMEOUT: Duration = Duration::from_mins(2);

fn write(path: &Path, contents: &str, mode: u32) {
    fs::write(path, contents).expect("write fixture file");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("fixture mode");
}

fn directory(path: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .expect("fixture directory");
}

struct Install {
    _root: tempfile::TempDir,
    user: PathBuf,
    home: PathBuf,
    releases: PathBuf,
    endpoint: SocketAddr,
}

impl Install {
    /// Two staged releases, with the engine serving release `A`.
    async fn new() -> Self {
        let directory_guard = tempfile::tempdir().expect("installation");
        let root = directory_guard
            .path()
            .canonicalize()
            .expect("absolute root");
        let user = root.join("user");
        let home = root.join("home");
        let releases = root.join("builds/releases");
        for path in [&user, &home, &releases] {
            directory(path);
        }
        let endpoint = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .and_then(|listener| listener.local_addr())
            .expect("free port");
        let install = Self {
            _root: directory_guard,
            user,
            home,
            releases,
            endpoint,
        };
        let configured = install
            .run(
                Path::new(CLI),
                &[
                    "configure",
                    "--enable",
                    "--builds-root",
                    root.join("builds").to_str().unwrap(),
                ],
            )
            .await;
        assert!(configured.status.success(), "{}", stderr(&configured));
        install.stage(A, None);
        install.stage(B, None);

        install.write_hand_installed_host();

        let started = install
            .run(
                &install.releases.join(A).join("nucleus"),
                &[
                    "ensure",
                    "--control-key-file",
                    install.home.join("keys/operator.key").to_str().unwrap(),
                    "--serve-launcher",
                    install.service().to_str().unwrap(),
                ],
            )
            .await;
        assert!(started.status.success(), "{}", install.explain(&started));
        assert!(Self::read(&install.acp()).contains("acp --ensure-launcher"));
        install
    }

    /// Keys, a written service launcher, a stale ACP launcher and both links,
    /// all on release `A`.
    fn write_hand_installed_host(&self) {
        directory(&self.home.join("keys"));
        for (name, value) in [
            ("operator.key", KEY.to_owned()),
            ("t3-caller.key", "12".repeat(32)),
            ("t3-runtime.key", "synthetic".to_owned()),
            ("github-token", "synthetic".to_owned()),
        ] {
            write(&self.home.join("keys").join(name), &value, 0o600);
        }
        directory(&self.home.join("bin"));
        let release = self.releases.join(A);
        let (release, home) = (release.display(), self.home.display());
        let endpoint = self.endpoint;
        write(
            &self.service(),
            &format!(
                r#"#!/bin/bash
set -euo pipefail
root='{home}'
export NUCLEUS_ENGINE_CONTROL_KEY="$(cat "$root/keys/operator.key")"
export NUCLEUS_ENGINE_T3_CALLER_KEY="$(cat "$root/keys/t3-caller.key")"
export NUCLEUS_ENGINE_T3_BEARER="$(cat "$root/keys/t3-runtime.key")"
export NUCLEUS_ENGINE_GITHUB_TOKEN="$(cat "$root/keys/github-token")"
exec >>"$root/serve.log" 2>&1
exec "{release}/nucleus" --endpoint {endpoint} serve --home "$root" --board-assets "{release}/board-assets" --acp-provider fixture --t3 http://127.0.0.1:9 --actor 'operator (local)'
"#
            ),
            0o700,
        );
        // `ensure` regenerates a marked launcher that differs from its generator.
        write(
            &self.acp(),
            &format!(
                "#!/bin/sh\n# nucleus-rust-acp-launcher-v1\nexec '{release}/nucleus' --endpoint {endpoint} ensure --home '{home}' --control-key-file '{home}/keys/operator.key' --serve-launcher '{home}/bin/nucleus-engine-service'\n"
            ),
            0o700,
        );
        symlink(self.releases.join(A).join("nucleus"), self.runtime_link()).expect("runtime link");
        directory(&self.home.join("skills"));
        symlink(
            self.releases.join(A).join("skills/nucleus"),
            self.skill_link(),
        )
        .expect("skill link");
    }

    /// A staged release. `script` stands in for a binary of another vintage.
    fn stage(&self, sha: &str, script: Option<&str>) {
        let release = self.releases.join(sha);
        directory(&release.join("skills/nucleus"));
        directory(&release.join("board-assets"));
        let binary = release.join("nucleus");
        if let Some(script) = script {
            write(&binary, script, 0o700);
        } else {
            // Copy A from the fixture after its initial cross-volume copy.
            let source = if sha == A {
                PathBuf::from(CLI)
            } else {
                self.releases.join(A).join("nucleus")
            };
            fs::copy(source, &binary).expect("stage the engine binary");
        }
        let digest = hex::encode(Sha256::digest(fs::read(&binary).expect("staged binary")));
        write(
            &release.join("nucleus.sha256"),
            &format!("{digest}  nucleus\n"),
            0o600,
        );
        write(&release.join("skills/nucleus/SKILL.md"), sha, 0o600);
        write(&release.join("skills/nucleus/batch.md"), "reference", 0o600);
        write(
            &release.join("board-assets/index.html"),
            &format!("<title>{sha}</title>"),
            0o600,
        );
        write(
            &release.join("board-assets/app.js"),
            &format!("// {sha}"),
            0o600,
        );
        write(
            &release.join("release.json"),
            &format!(
                "{{\"version\":\"{}\",\"sourceCommit\":\"{sha}\",\"platform\":\"aarch64-apple-darwin\"}}\n",
                env!("CARGO_PKG_VERSION")
            ),
            0o600,
        );
    }

    fn service(&self) -> PathBuf {
        self.home.join("bin/nucleus-engine-service")
    }

    fn local_release(&self, sha: &str) -> PathBuf {
        self.home.join("releases").join(sha)
    }

    fn acp(&self) -> PathBuf {
        self.home.join("bin/nucleus-rust-acp")
    }

    fn runtime_link(&self) -> PathBuf {
        self.home.join("bin/nucleus-engine-runtime")
    }

    fn skill_link(&self) -> PathBuf {
        self.home.join("skills/nucleus")
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }

    /// Everything activation swaps.
    fn installed(&self) -> (String, String, PathBuf, PathBuf) {
        (
            Self::read(&self.service()),
            Self::read(&self.acp()),
            fs::read_link(self.runtime_link()).expect("runtime link"),
            fs::read_link(self.skill_link()).expect("skill link"),
        )
    }

    async fn run(&self, binary: &Path, arguments: &[&str]) -> Output {
        let mut command = Command::new(binary);
        command
            .args(["--endpoint", &self.endpoint.to_string()])
            .args(arguments);
        if arguments != ["release", "schema"] {
            command.arg("--home").arg(&self.home);
        }
        command
            .env_clear()
            .env("HOME", &self.user)
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("TMPDIR", std::env::temp_dir())
            .env("NUCLEUS_ENGINE_CONTROL_KEY", KEY)
            .kill_on_drop(true);
        timeout(TIMEOUT, command.output())
            .await
            .expect("the command finishes")
            .expect("run the command")
    }

    async fn release(&self, arguments: &[&str]) -> Output {
        let mut all = vec!["release"];
        all.extend(arguments);
        self.run(Path::new(CLI), &all).await
    }

    async fn get(&self, path: &str) -> String {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("client")
            .get(format!("http://{}{path}", self.endpoint))
            .bearer_auth(KEY)
            .send()
            .await
            .expect("engine answers")
            .text()
            .await
            .expect("engine body")
    }

    async fn json(&self, path: &str) -> Value {
        serde_json::from_str(&self.get(path).await).expect("engine JSON")
    }

    /// The engine process, which the latest run record names.
    fn engine(&self) -> Option<Pid> {
        let record = fs::read(self.home.join("serve.last-run")).ok()?;
        Pid::from_raw(i32::from_le_bytes(record.get(17..21)?.try_into().ok()?))
    }

    fn explain(&self, output: &Output) -> String {
        format!(
            "{}\nbefore: {}\nafter: {}",
            stderr(output),
            Self::read(&self.home.join("serve.log")),
            Self::read(&self.home.join("logs/service.log")),
        )
    }

    /// The links, both launchers and the running engine all belong to `sha`.
    async fn assert_serving(&self, sha: &str) {
        let release = self.local_release(sha);
        let (service, acp, runtime, skill) = self.installed();
        assert_eq!(runtime, release.join("nucleus"));
        assert_eq!(skill, release.join("skills/nucleus"));
        for launcher in [&service, &acp] {
            assert!(
                launcher.contains(release.to_str().unwrap()),
                "{launcher} does not name {sha}"
            );
        }
        for path in [self.service(), self.acp()] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        assert!(service.starts_with("#!/bin/sh\n# nucleus-engine-service-launcher-v1\n"));
        for carried in [
            "--actor 'operator (local)'",
            "--t3 'http://127.0.0.1:9'",
            "--acp-provider 'fixture'",
        ] {
            assert!(service.contains(carried), "{service}");
        }
        assert!(!service.contains(KEY) && !service.contains("synthetic"));
        let health = self.json("/v1/health").await;
        assert_eq!(health["engine"]["release"], sha);
        assert_eq!(health["engine"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(self.get("/").await, format!("<title>{sha}</title>"));
        assert_eq!(self.get("/app.js").await, format!("// {sha}"));
    }

    async fn dispatch_mode(&self) -> Value {
        self.json("/v1/settings/dispatch").await["value"]["mode"].clone()
    }

    async fn schema(&self) -> i32 {
        let output = self
            .run(Path::new(CLI), &["release", "schema"])
            .await
            .stdout;
        String::from_utf8(output)
            .unwrap()
            .trim()
            .parse()
            .expect("schema number")
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        if let Some(engine) = self.engine() {
            let _ = kill_process(engine, Signal::KILL);
        }
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn outcome(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("outcome JSON")
}

#[tokio::test]
async fn activate_switches_the_release_and_rollback_returns() {
    let install = Install::new().await;
    assert_eq!(install.dispatch_mode().await, "running");

    let activated = install.release(&["activate", B]).await;
    assert!(
        activated.status.success(),
        "{}",
        install.explain(&activated)
    );
    assert_eq!(
        outcome(&activated),
        serde_json::json!({"release": B, "previous": A, "dispatch": "running"})
    );
    install.assert_serving(B).await;
    assert_eq!(install.dispatch_mode().await, "running");
    let installed = install.local_release(B);
    for path in [installed.parent().unwrap(), installed.as_path()] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    let staged = install.releases.join(B);
    for entry in [
        "nucleus",
        "nucleus.sha256",
        "release.json",
        "board-assets/index.html",
        "board-assets/app.js",
        "skills/nucleus/SKILL.md",
        "skills/nucleus/batch.md",
    ] {
        assert_eq!(
            fs::read(installed.join(entry)).unwrap(),
            fs::read(staged.join(entry)).unwrap()
        );
    }
    assert_eq!(
        fs::metadata(installed.join("nucleus"))
            .unwrap()
            .permissions(),
        fs::metadata(staged.join("nucleus")).unwrap().permissions()
    );

    let status = install
        .run(
            Path::new(CLI),
            &[
                "t3",
                "status",
                "--t3",
                "http://127.0.0.1:9",
                "--control-key-file",
                install.home.join("keys/operator.key").to_str().unwrap(),
            ],
        )
        .await;
    assert!(status.status.success(), "{}", stderr(&status));
    assert_eq!(outcome(&status)["release"], B);
    assert_eq!(outcome(&status)["version"], env!("CARGO_PKG_VERSION"));

    // Take the whole builds root offline after the initial legacy migration.
    let builds = install.releases.parent().unwrap();
    fs::rename(builds, builds.with_file_name("offline-builds")).unwrap();
    let rolled = install.release(&["rollback"]).await;
    assert!(rolled.status.success(), "{}", install.explain(&rolled));
    assert_eq!(
        outcome(&rolled),
        serde_json::json!({"release": A, "previous": B, "dispatch": "running"})
    );
    install.assert_serving(A).await;
    assert_eq!(install.dispatch_mode().await, "running");
    assert!(!builds.exists());
}

#[tokio::test]
async fn a_failed_check_leaves_the_installation_unchanged() {
    let install = Install::new().await;
    let before = (install.installed(), install.engine());
    write(
        &install.releases.join(B).join("nucleus.sha256"),
        &format!("{}  nucleus\n", "0".repeat(64)),
        0o600,
    );

    let refused = install.release(&["activate", B]).await;
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("release activate stopped at the release check")
            && stderr(&refused).contains("does not match nucleus.sha256"),
        "{}",
        stderr(&refused)
    );
    assert_eq!((install.installed(), install.engine()), before);
    assert!(!install.local_release(B).exists());
    assert_eq!(install.dispatch_mode().await, "running");
}

#[tokio::test]
async fn an_engine_that_fails_to_listen_restores_the_legacy_engine() {
    let install = Install::new().await;
    let before = install.installed();
    let schema = install.schema().await;
    install.stage(
        OLD,
        Some(&format!(
            "#!/bin/sh\nif [ \"$1 $2\" = 'release schema' ]; then echo {schema}; exit 0; fi\nexit 1\n"
        )),
    );

    let failed = install.release(&["activate", OLD]).await;
    assert!(!failed.status.success());
    let message = stderr(&failed);
    assert!(
        message.contains("release activate stopped at starting the new engine")
            && message.contains("Restored the earlier engine and Dispatch mode"),
        "{}",
        install.explain(&failed)
    );
    assert_eq!(install.installed(), before);
    assert_eq!(install.json("/v1/health").await["engine"]["release"], A);
    assert_eq!(install.dispatch_mode().await, "running");
    assert!(!install.home.join("release-activations.json").exists());

    // Explicit rollback can install a legacy release if its local copy is absent.
    let rolled = install.release(&["rollback", A]).await;
    assert!(rolled.status.success(), "{}", install.explain(&rolled));
    assert_eq!(outcome(&rolled)["release"], A);
    install.assert_serving(A).await;
    assert_eq!(install.dispatch_mode().await, "running");
}

#[tokio::test]
async fn rollback_refuses_a_release_older_than_the_database() {
    let install = Install::new().await;
    let schema = install.schema().await;
    install.stage(
        OLD,
        Some(&format!("#!/bin/sh\necho {}\n", schema.saturating_sub(1))),
    );
    let before = (install.installed(), install.engine());

    let refused = install.release(&["rollback", OLD]).await;
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains(&format!(
            "this release reads schema {}, older than the database's {schema}",
            schema - 1
        )),
        "{}",
        stderr(&refused)
    );
    assert_eq!((install.installed(), install.engine()), before);
    assert_eq!(install.dispatch_mode().await, "running");
}

/// Releases from before activation have no `release schema`. What was recorded
/// while one served is what lets it be rolled back to.
#[tokio::test]
async fn rollback_trusts_the_recorded_schema_of_a_release_that_cannot_answer() {
    const MUTE: &str = "#!/bin/sh\nexit 2\n";
    let install = Install::new().await;
    install.stage(OLD, Some(MUTE));
    let unknown = install.release(&["rollback", OLD]).await;
    assert!(
        stderr(&unknown).contains("cannot tell which database schema this release reads"),
        "{}",
        stderr(&unknown)
    );

    let activated = install.release(&["activate", B]).await;
    assert!(
        activated.status.success(),
        "{}",
        install.explain(&activated)
    );
    install.stage(A, Some(MUTE));
    fs::remove_dir_all(install.local_release(A)).expect("simulate a legacy-only release");
    // Past the release check, so the stand-in binary is started and fails.
    let started = install.release(&["rollback"]).await;
    assert!(
        stderr(&started).contains("release rollback stopped at starting the new engine"),
        "{}",
        install.explain(&started)
    );
}

/// A step that fails before the restart puts everything back.
#[tokio::test]
async fn a_swap_that_fails_restores_the_launchers_and_links() {
    let install = Install::new().await;
    let before = (install.installed(), install.engine());
    let record = install.home.join("release-activations.json");

    // A directory where a staged link goes fails that swap. The first blocks
    // the runtime link after both launchers are written; the second blocks the
    // skill link after the runtime link has moved.
    for blocker in ["bin/nucleus-engine-runtime.new", "skills/nucleus.new"] {
        let blocker = install.home.join(blocker);
        directory(&blocker);
        let failed = install.release(&["activate", B]).await;
        assert!(!failed.status.success());
        assert!(
            stderr(&failed).contains("release activate stopped at writing launchers and links")
                && stderr(&failed).contains("The earlier launchers and links are back"),
            "{}",
            stderr(&failed)
        );
        assert_eq!((install.installed(), install.engine()), before);
        assert!(!record.exists());
        assert_eq!(install.dispatch_mode().await, "running");
        fs::remove_dir(blocker).expect("clear the blocker");
    }
}

#[tokio::test]
async fn a_held_lock_or_two_credential_sources_change_nothing() {
    let install = Install::new().await;
    let refuses = async |step: &str, reason: &str| {
        let before = (install.installed(), install.engine());
        let refused = install.release(&["activate", B]).await;
        assert!(!refused.status.success());
        assert!(
            stderr(&refused).contains(&format!("release activate stopped at {step}"))
                && stderr(&refused).contains(reason),
            "{}",
            stderr(&refused)
        );
        assert_eq!((install.installed(), install.engine()), before);
        assert!(!install.home.join("release-activations.json").exists());
        assert_eq!(install.dispatch_mode().await, "running");
    };

    // Another setup command holds the provider directory.
    let held = File::open(install.home.join("bin")).expect("bin directory");
    flock(&held, FlockOperation::NonBlockingLockExclusive).expect("hold the setup lock");
    refuses("locking the launchers", "holds the provider directory lock").await;
    drop(held);

    let second = install.home.join("keys/t3-runtime-bearer");
    write(&second, "another", 0o600);
    refuses("launcher generation", "keep the one in use").await;
    fs::remove_file(second).expect("one bearer");

    // The running engine already read its token, so only the next launcher cares.
    let from_gh = Install::read(&install.service()).replace(
        "$(cat \"$root/keys/github-token\")",
        "$(gh auth token --hostname github.com)",
    );
    write(&install.service(), &from_gh, 0o700);
    refuses("launcher generation", "remove the one not in use").await;
}

#[tokio::test]
async fn failed_health_verification_restores_legacy_launchers_and_links() {
    let install = Install::new().await;
    let before = install.installed();
    write(
        &install.releases.join(B).join("release.json"),
        "{}\n",
        0o600,
    );

    let failed = install.release(&["activate", B]).await;
    assert!(!failed.status.success());
    let message = stderr(&failed);
    assert!(
        message.contains("release activate stopped at checking the new engine")
            && message.contains("does not report this release's commit")
            && message.contains("Restored the earlier engine and Dispatch mode"),
        "{}",
        install.explain(&failed)
    );
    assert_eq!(install.installed(), before);
    assert_eq!(install.json("/v1/health").await["engine"]["release"], A);
    assert_eq!(install.dispatch_mode().await, "running");
    assert!(!install.home.join("release-activations.json").exists());
}

#[tokio::test]
async fn a_healthy_activation_prunes_only_old_installed_releases() {
    let install = Install::new().await;
    for sha in [OLD, D, E] {
        install.stage(sha, Some("#!/bin/sh\nexit 1\n"));
        directory(&install.local_release(sha));
    }
    let temporary = install.local_release(".install-interrupted");
    directory(&temporary);
    let unrelated = install.local_release("notes");
    directory(&unrelated);
    let activated = install.release(&["activate", B]).await;
    assert!(
        activated.status.success(),
        "{}",
        install.explain(&activated)
    );
    assert_eq!(outcome(&activated)["previous"], A);
    assert!(install.local_release(A).is_dir());
    assert!(install.local_release(B).is_dir());
    assert_eq!(
        [OLD, D, E]
            .into_iter()
            .filter(|sha| install.local_release(sha).is_dir())
            .count(),
        1,
    );
    assert!(unrelated.is_dir());
    assert!(!temporary.exists());
    for sha in [A, B, OLD, D, E] {
        assert!(install.releases.join(sha).join("nucleus").is_file());
    }
}

#[tokio::test]
async fn rollback_refuses_a_corrupt_local_copy_and_activation_can_repair_it() {
    let install = Install::new().await;
    let local = install.local_release(B);
    directory(&local);
    write(&local.join("nucleus"), "an incomplete copy", 0o700);

    let refused = install.release(&["rollback", B]).await;
    assert!(!refused.status.success(), "{}", install.explain(&refused));
    assert_eq!(Install::read(&local.join("nucleus")), "an incomplete copy");
    assert_eq!(install.dispatch_mode().await, "running");

    let activated = install.release(&["activate", B]).await;
    assert!(
        activated.status.success(),
        "{}",
        install.explain(&activated)
    );
    install.assert_serving(B).await;
}
