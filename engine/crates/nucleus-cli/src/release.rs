//! `release activate` and `release rollback` (Spec 070 ruling 92). A release is
//! a staged `<builds-root>/releases/<sha>/` directory. Switching to one writes
//! both launchers and both links for it, restarts the engine and checks it.

use std::{
    collections::BTreeMap,
    fs,
    fs::File,
    io::{self, Write},
    net::{Ipv4Addr, SocketAddr},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use clap::Subcommand;
use nix::{errno::Errno, sys::signal, unistd::Pid};
use nucleus_hosts::NUCLEUS_RUST_PROVIDER;
use nucleus_store::{
    DispatchMode, DispatchSettings, EngineStorage, Hosts, SCHEMA_VERSION, SettingsFile,
    database_schema_version,
};
use reqwest::Method;
use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    process::Command,
    time::{Instant, sleep, timeout},
};

use crate::{
    Result,
    ensure::{self, Health},
    open_settings, private_file, read, request, require_private_file,
    t3_setup::{
        LAUNCHER, MARKER, canonical_file, engine_health, launcher_script, lock_setup,
        open_setup_directory, private_launcher, quote, quoted_argument, read_key_file,
    },
};

const SERVICE_MARKER: &str = "#!/bin/sh\n# nucleus-engine-service-launcher-v1\n";
const RUNTIME_LINK: &str = "nucleus-engine-runtime";
const RECORD: &str = "release-activations.json";
const STOP_LIMIT: Duration = Duration::from_secs(15);

#[derive(Subcommand)]
pub(super) enum Action {
    /// Switch the engine to a staged release.
    Activate {
        sha: String,
        /// The engine profile whose release to switch.
        #[arg(long)]
        home: Option<PathBuf>,
    },
    /// Return to a kept release, by default the one active before this one.
    Rollback {
        sha: Option<String>,
        /// The engine profile whose release to switch.
        #[arg(long)]
        home: Option<PathBuf>,
    },
    /// Print the newest database schema this build reads.
    #[command(hide = true)]
    Schema,
}

pub(super) async fn run(endpoint: Option<SocketAddr>, action: Action) -> Result<()> {
    let (verb, sha, home) = match action {
        Action::Schema => {
            println!("{SCHEMA_VERSION}");
            return Ok(());
        }
        Action::Activate { sha, home } => ("activate", Some(sha), home),
        Action::Rollback { sha, home } => ("rollback", sha, home),
    };
    let settings = open_settings(home.as_deref())?;
    let storage = settings.storage()?;
    let _lock = lock_activation(&storage)?;
    let record = Record::read(&storage)?;
    let sha = match sha {
        Some(sha) => sha,
        None => record
            .previous
            .clone()
            .ok_or("release rollback: no earlier release is recorded; name one")?,
    };
    let engine = Engine::open(&settings, &storage, endpoint)
        .map_err(|error| stopped(verb, "reading the installation", &error))?;
    let outcome = Box::pin(engine.switch(verb, &sha, record)).await?;
    println!("{}", serde_json::to_string_pretty(&outcome)?);
    Ok(())
}

fn stopped(verb: &str, step: &str, error: &dyn std::fmt::Display) -> String {
    format!("release {verb} stopped at {step}: {error}")
}

fn lock_activation(storage: &EngineStorage) -> Result<File> {
    let lock = File::from(open(
        storage.home().join("release.lock"),
        OFlags::RDONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    require_private_file(&lock)?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)
        .map_err(|_| "another release activation or rollback is running")?;
    Ok(lock)
}

/// What activation remembers for rollback.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Record {
    /// The release that was serving before the current one.
    previous: Option<String>,
    /// The database schema each release that has served here reads.
    schemas: BTreeMap<String, i32>,
}

impl Record {
    fn read(storage: &EngineStorage) -> Result<Self> {
        match private_file(&storage.home().join(RECORD))? {
            Some(file) => Ok(serde_json::from_slice(&read(file)?)?),
            None => Ok(Self::default()),
        }
    }
}

/// A staged release that passed its checks.
struct Release {
    sha: String,
    directory: PathBuf,
    /// It answers `release schema`, so its health names its commit too.
    reports_commit: bool,
}

impl Release {
    fn check(releases: &Path, sha: &str) -> Result<Self> {
        if sha.len() != 40
            || !sha
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err("name a release by its 40-digit commit".into());
        }
        let directory = releases.join(sha);
        if !fs::symlink_metadata(&directory).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(format!("no staged release at {}", directory.display()).into());
        }
        let release = Self {
            sha: sha.into(),
            directory,
            reports_commit: false,
        };
        let binary = release.binary();
        for path in [
            binary.clone(),
            release.directory.join("nucleus.sha256"),
            release.skill().join("SKILL.md"),
            release.assets().join("index.html"),
            release.assets().join("app.js"),
        ] {
            if !fs::symlink_metadata(&path)
                .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
            {
                return Err(format!("the staged release is missing {}", path.display()).into());
            }
        }
        if fs::metadata(&binary)?.mode() & 0o100 == 0 {
            return Err(format!("{} is not executable", binary.display()).into());
        }
        let expected = format!(
            "{}  nucleus\n",
            hex::encode(Sha256::digest(fs::read(&binary)?))
        );
        if fs::read_to_string(release.directory.join("nucleus.sha256"))? != expected {
            return Err(format!("{} does not match nucleus.sha256", binary.display()).into());
        }
        Ok(release)
    }

    fn binary(&self) -> PathBuf {
        self.directory.join("nucleus")
    }

    fn skill(&self) -> PathBuf {
        self.directory.join("skills/nucleus")
    }

    fn assets(&self) -> PathBuf {
        self.directory.join("board-assets")
    }

    /// Ask the binary. Releases from before activation have no answer.
    async fn schema(&self) -> Option<i32> {
        let output = timeout(
            Duration::from_secs(30),
            Command::new(self.binary())
                .args(["release", "schema"])
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .ok()?
        .ok()?;
        if !output.status.success() {
            return None;
        }
        std::str::from_utf8(&output.stdout)
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

/// A link that activation swaps, with the target it had before.
struct Link {
    path: PathBuf,
    prior: Option<PathBuf>,
}

impl Link {
    fn read(path: PathBuf) -> Result<Self> {
        let prior = match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
            Ok(metadata) if metadata.is_symlink() => Some(fs::read_link(&path)?),
            Ok(_) => return Err(format!("{} is not a link", path.display()).into()),
        };
        Ok(Self { path, prior })
    }

    /// Create the new link beside this one, then rename it into place.
    fn point(&self, target: &Path) -> Result<()> {
        let parent = self.path.parent().ok_or("invalid link path")?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let mut name = self.path.clone().into_os_string();
        name.push(".new");
        let staged = PathBuf::from(name);
        if fs::symlink_metadata(&staged).is_ok_and(|metadata| metadata.is_symlink()) {
            fs::remove_file(&staged)?;
        }
        symlink(target, &staged)?;
        fs::rename(&staged, &self.path)?;
        sync_directory(parent)
    }

    fn restore(&self) -> Result<()> {
        // A link the swap never moved needs nothing, whatever stopped the swap.
        if fs::read_link(&self.path).ok() == self.prior {
            return Ok(());
        }
        match &self.prior {
            Some(target) => self.point(target),
            None => match fs::remove_file(&self.path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
                _ => Ok(()),
            },
        }
    }
}

fn sync_directory(directory: &Path) -> Result<()> {
    nucleus_core::durability::sync_all(&File::open(directory)?)?;
    Ok(())
}

/// Write an owner-only file to a temporary name, then rename it into place.
fn replace_file(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    let parent = path.parent().ok_or("invalid file path")?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.write_all(contents)?;
    staged
        .as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    nucleus_core::durability::sync_all(staged.as_file())?;
    staged.persist(path).map_err(|error| error.error)?;
    sync_directory(parent)
}

/// A launcher activation rewrites, with its bytes from before.
struct Launcher {
    path: PathBuf,
    prior: Vec<u8>,
}

/// The installation as the current launchers describe it.
struct Engine<'a> {
    settings: &'a SettingsFile,
    storage: &'a EngineStorage,
    endpoint: SocketAddr,
    key_file: PathBuf,
    key: [u8; 32],
    acp: Launcher,
    service: Launcher,
}

#[derive(Serialize)]
struct Outcome {
    release: String,
    previous: Option<String>,
    dispatch: DispatchMode,
}

impl<'a> Engine<'a> {
    fn open(
        settings: &'a SettingsFile,
        storage: &'a EngineStorage,
        named: Option<SocketAddr>,
    ) -> Result<Self> {
        let acp = storage.bin().path().join(LAUNCHER);
        let prior = private_launcher(&acp)?
            .filter(|bytes| bytes.starts_with(MARKER.as_bytes()))
            .ok_or("the ACP launcher is missing; run `nucleus t3 install` first")?;
        let script = std::str::from_utf8(&prior)?;
        let endpoint: SocketAddr = script
            .split_once(" --endpoint ")
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .and_then(|endpoint| endpoint.parse().ok())
            .ok_or("the ACP launcher names no engine address")?;
        if endpoint.ip() != Ipv4Addr::LOCALHOST || named.is_some_and(|named| named != endpoint) {
            return Err(format!("the installed engine address is {endpoint}").into());
        }
        let argument = |flag| {
            quoted_argument(script, flag)
                .ok_or_else(|| format!("the ACP launcher has no {flag} path"))
        };
        let key_file = canonical_file(&argument("--control-key-file")?)?;
        let serve = canonical_file(&argument("--serve-launcher")?)?;
        let service = private_file(&serve)?.ok_or("the service launcher is missing")?;
        Ok(Self {
            settings,
            storage,
            endpoint,
            key: read_key_file(&key_file)?,
            key_file,
            acp: Launcher { path: acp, prior },
            service: Launcher {
                path: serve,
                prior: read(service)?,
            },
        })
    }

    /// The staged target and the database schema it reads, if the database
    /// allows starting it. Releases move forward only.
    async fn check(
        &self,
        releases: &Path,
        sha: &str,
        record: &Record,
    ) -> Result<(Release, Option<i32>)> {
        let mut target = Release::check(releases, sha)?;
        let asked = target.schema().await;
        target.reports_commit = asked.is_some();
        let schema = asked.or_else(|| record.schemas.get(sha).copied());
        if let Some(database) = database_schema_version(self.storage)? {
            let schema = schema.ok_or("cannot tell which database schema this release reads")?;
            if schema < database {
                return Err(format!(
                    "this release reads schema {schema}, older than the database's {database}"
                )
                .into());
            }
        }
        Ok((target, schema))
    }

    async fn switch(&self, verb: &str, sha: &str, mut record: Record) -> Result<Outcome> {
        let releases = self.storage.builds().path().join("releases").canonicalize();
        let releases = releases.map_err(|error| stopped(verb, "the release check", &error))?;
        let (target, schema) = self
            .check(&releases, sha, &record)
            .await
            .map_err(|error| stopped(verb, "the release check", &error))?;
        let links = [
            Link::read(self.storage.bin().path().join(RUNTIME_LINK))?,
            Link::read(self.storage.home().join("skills/nucleus"))?,
        ];
        let (acp, service) = self
            .launchers(&target)
            .map_err(|error| stopped(verb, "launcher generation", &error))?;
        self.remember(&mut record, &releases, &links[0], &target, schema)
            .await?;

        let record_path = self.storage.home().join(RECORD);
        let prior_record = private_file(&record_path)?.map(read).transpose()?;
        // Keep T3 setup and launcher refresh out from before the first write
        // until any restore is done.
        let setup = open_setup_directory(&self.acp.path)?.ok_or("bin directory is missing")?;
        lock_setup(&setup).map_err(|error| stopped(verb, "locking the launchers", &error))?;
        let prior_mode = self
            .pause()
            .await
            .map_err(|error| stopped(verb, "pausing Dispatch", &error))?;
        let swap = || -> Result<()> {
            self.storage.log().ensure()?;
            replace_file(&self.service.path, service.as_bytes(), 0o700)?;
            replace_file(&self.acp.path, acp.as_bytes(), 0o700)?;
            links[0].point(&target.binary())?;
            links[1].point(&target.skill())?;
            replace_file(&record_path, &serde_json::to_vec_pretty(&record)?, 0o600)
        };
        let ready = match swap() {
            Ok(()) => self
                .running()
                .await
                .map_err(|error| ("stopping the engine", error)),
            Err(error) => Err(("writing launchers and links", error)),
        };
        let running = match ready {
            Ok(running) => running,
            Err((step, error)) => {
                let mut message = stopped(verb, step, &error);
                match self.undo(&links, &record_path, prior_record.as_deref()) {
                    Ok(()) => message.push_str("; the earlier launchers and links are back"),
                    Err(error) => {
                        message = format!("{message}; restoring them also failed: {error}");
                    }
                }
                if let Err(error) = self.resume(prior_mode).await {
                    message = format!("{message}; Dispatch is still paused: {error}");
                }
                return Err(message.into());
            }
        };

        // The new engine refreshes its own launcher when it starts.
        drop(setup);
        // The engine is about to stop. From here a failure leaves Dispatch paused.
        if let Err((step, error)) = self.restart(&running, &target, schema).await {
            let listening = match listeners(self.endpoint.port()) {
                Ok(found) if found.is_empty() => "nothing is listening",
                _ => "something is listening",
            };
            return Err(format!(
                "{}. Launchers and links point to {}, {listening} on {}, and Dispatch is left {} (it was {}).",
                stopped(verb, step, &error),
                target.sha,
                self.endpoint,
                mode_name(paused(prior_mode)),
                mode_name(prior_mode),
            )
            .into());
        }
        self.resume(prior_mode)
            .await
            .map_err(|error| stopped(verb, "restoring Dispatch", &error))?;
        Ok(Outcome {
            release: target.sha,
            previous: record.previous,
            dispatch: prior_mode,
        })
    }

    /// Record what rollback needs. Only a release seen serving is worth
    /// returning to, and the database is at the schema it reads.
    async fn remember(
        &self,
        record: &mut Record,
        releases: &Path,
        runtime: &Link,
        target: &Release,
        schema: Option<i32>,
    ) -> Result<()> {
        let current = runtime
            .prior
            .as_deref()
            .and_then(Path::parent)
            .filter(|release| release.parent() == Some(releases))
            .and_then(|release| release.file_name()?.to_str());
        if let Some(current) = current
            && self.serves(&releases.join(current).join("nucleus")).await
        {
            if let Some(database) = database_schema_version(self.storage)? {
                record.schemas.insert(current.to_owned(), database);
            }
            if current != target.sha {
                record.previous = Some(current.to_owned());
            }
        }
        if let Some(schema) = schema {
            record.schemas.insert(target.sha.clone(), schema);
        }
        Ok(())
    }

    /// Put back everything the swap writes. One failure does not stop the rest.
    fn undo(&self, links: &[Link], record: &Path, prior_record: Option<&[u8]>) -> Result<()> {
        let record = match prior_record {
            Some(bytes) => replace_file(record, bytes, 0o600),
            None => match fs::remove_file(record) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
                _ => Ok(()),
            },
        };
        let mut restored = vec![
            replace_file(&self.service.path, &self.service.prior, 0o700),
            replace_file(&self.acp.path, &self.acp.prior, 0o700),
            record,
        ];
        restored.extend(links.iter().map(Link::restore));
        restored.into_iter().collect()
    }

    /// Both launchers for `target`, from the generators and never by editing the
    /// installed files. The installation's address, actor and T3 origin carry over.
    fn launchers(&self, target: &Release) -> Result<(String, String)> {
        let acp = launcher_script(
            self.storage,
            self.endpoint.port(),
            self.storage.bin().path(),
            &self.key_file,
            &self.service.path,
            &canonical_file(&target.binary())?,
        )?;
        let words = serve_words(std::str::from_utf8(&self.service.prior)?);
        let carried = |flag: &str| -> Result<Option<String>> {
            let value = words
                .iter()
                .position(|word| word == flag)
                .and_then(|at| words.get(at + 1));
            match value {
                Some(value) if value.contains('$') => Err(format!(
                    "the service launcher sets {flag} from a variable; write its value there"
                )
                .into()),
                value => Ok(value.cloned()),
            }
        };
        let t3 = match carried("--t3")? {
            Some(t3) => t3,
            None => self
                .settings
                .read::<Hosts>()?
                .value
                .t3
                .ok_or("set a T3 endpoint in Hosts or the service launcher")?
                .endpoint
                .to_string(),
        };
        let uses_gh = std::str::from_utf8(&self.service.prior)?.contains("gh auth token");
        let service = service_script(&ServiceCommand {
            uses_gh,
            storage: self.storage,
            release: target,
            endpoint: self.endpoint,
            key_file: &self.key_file,
            t3: &t3,
            actor: carried("--actor")?.as_deref().unwrap_or("operator"),
            provider: carried("--acp-provider")?
                .as_deref()
                .unwrap_or(NUCLEUS_RUST_PROVIDER),
        })?;
        Ok((acp, service))
    }

    /// Whether this engine answers and its listener runs `binary`.
    async fn serves(&self, binary: &Path) -> bool {
        matches!(
            ensure::probe(self.endpoint, &self.key, self.storage).await,
            Ok(Health::Ready)
        ) && listeners(self.endpoint.port()).is_ok_and(|found| {
            !found.is_empty() && found.into_iter().all(|process| runs(process, binary))
        })
    }

    /// Read Dispatch from the engine, or from its settings file while it is down.
    async fn dispatch(&self) -> Result<(String, DispatchSettings, bool)> {
        match ensure::probe(self.endpoint, &self.key, self.storage).await? {
            Health::Ready => {
                #[derive(Deserialize)]
                struct View {
                    revision: String,
                    value: DispatchSettings,
                }
                let view: View = serde_json::from_value(self.call(Method::GET, None).await?)?;
                Ok((view.revision, view.value, true))
            }
            Health::Absent => {
                let snapshot = self.settings.read::<DispatchSettings>()?;
                Ok((snapshot.revision, snapshot.value, false))
            }
            Health::Waiting => Err("the engine did not answer its health check".into()),
        }
    }

    async fn call(&self, method: Method, body: Option<Value>) -> Result<Value> {
        let response = request(
            self.endpoint,
            method,
            "/v1/settings/dispatch",
            &self.key,
            body,
            None,
        )?
        .send()
        .await?;
        let status = response.status();
        let value: Value = response.json().await?;
        if !status.is_success() {
            return Err(value["error"]
                .as_str()
                .unwrap_or("the engine refused the Dispatch edit")
                .to_owned()
                .into());
        }
        Ok(value)
    }

    /// Change the mode at the revision just read.
    async fn set_mode(&self, only_from: &[DispatchMode], mode: DispatchMode) -> Result<()> {
        let (revision, mut value, served) = self.dispatch().await?;
        if !only_from.contains(&value.mode) {
            return Ok(());
        }
        value.mode = mode;
        if served {
            self.call(
                Method::PUT,
                Some(json!({"revision": revision, "value": value})),
            )
            .await?;
        } else {
            self.settings
                .edit(&revision, |current: &mut DispatchSettings| {
                    current.mode = mode;
                    Ok(())
                })?;
        }
        Ok(())
    }

    /// Stop new runs and return the mode to restore.
    async fn pause(&self) -> Result<DispatchMode> {
        let (_, value, _) = self.dispatch().await?;
        self.set_mode(
            &[DispatchMode::Running, DispatchMode::Held],
            DispatchMode::Paused,
        )
        .await?;
        Ok(value.mode)
    }

    /// Restore the mode, unless someone changed it from the pause meanwhile.
    async fn resume(&self, prior: DispatchMode) -> Result<()> {
        if paused(prior) == prior {
            return Ok(());
        }
        self.set_mode(&[DispatchMode::Paused], prior).await
    }

    /// The listening processes of this engine, empty when it is down.
    async fn running(&self) -> Result<Vec<Pid>> {
        match ensure::probe(self.endpoint, &self.key, self.storage).await? {
            Health::Ready => {
                let found = listeners(self.endpoint.port())?;
                if found.is_empty() {
                    return Err("could not identify the engine's listening process".into());
                }
                Ok(found)
            }
            Health::Absent => Ok(Vec::new()),
            Health::Waiting => Err("the engine did not answer its health check".into()),
        }
    }

    async fn restart(
        &self,
        running: &[Pid],
        target: &Release,
        schema: Option<i32>,
    ) -> std::result::Result<(), (&'static str, Box<dyn std::error::Error>)> {
        stop(running)
            .await
            .map_err(|error| ("stopping the engine", error))?;
        let start = ensure::Args {
            home: Some(self.storage.home().to_path_buf()),
            control_key_file: self.key_file.clone(),
            serve_launcher: self.service.path.clone(),
            detached: false,
        };
        Box::pin(ensure::start_if_absent(self.endpoint, start, false))
            .await
            .map_err(|error| ("starting the new engine", error))?;
        self.verify(target, schema)
            .await
            .map_err(|error| ("checking the new engine", error))
    }

    async fn verify(&self, target: &Release, schema: Option<i32>) -> Result<()> {
        if !self.serves(&target.binary()).await {
            return Err("the listener is not running the new release".into());
        }
        if let Some(schema) = schema
            && database_schema_version(self.storage)? != Some(schema)
        {
            return Err(format!("the database did not open at schema {schema}").into());
        }
        let health = engine_health(self.endpoint, &self.key).await?;
        let reported = health["engine"]["release"].as_str();
        if reported != Some(target.sha.as_str()) && (target.reports_commit || reported.is_some()) {
            return Err("the engine does not report this release's commit".into());
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()?;
        for (route, file) in [("/", "index.html"), ("/app.js", "app.js")] {
            let served = client
                .get(format!("http://{}{route}", self.endpoint))
                .send()
                .await?
                .error_for_status()?
                .bytes()
                .await?;
            if served != fs::read(target.assets().join(file))? {
                return Err(format!("{route} does not serve the release's {file}").into());
            }
        }
        Ok(())
    }
}

/// The mode activation holds while it switches from `prior`.
const fn paused(prior: DispatchMode) -> DispatchMode {
    match prior {
        DispatchMode::Running | DispatchMode::Held => DispatchMode::Paused,
        other => other,
    }
}

fn mode_name(mode: DispatchMode) -> &'static str {
    match mode {
        DispatchMode::Running => "running",
        DispatchMode::Held => "held",
        DispatchMode::Paused => "paused",
        DispatchMode::Stopped => "stopped",
    }
}

struct ServiceCommand<'a> {
    storage: &'a EngineStorage,
    release: &'a Release,
    endpoint: SocketAddr,
    key_file: &'a Path,
    t3: &'a str,
    actor: &'a str,
    provider: &'a str,
    /// The installed launcher takes its GitHub token from `gh`.
    uses_gh: bool,
}

/// The owner-only launcher that starts the engine. Its credentials sit beside
/// the control key; each one is read when the engine starts and never written
/// into the launcher.
fn service_script(command: &ServiceCommand<'_>) -> Result<String> {
    let keys = command
        .key_file
        .parent()
        .ok_or("invalid control key path")?;
    let private = |names: &[&str]| -> Result<Option<PathBuf>> {
        for name in names {
            let path = keys.join(name);
            if private_file(&path)?.is_some() {
                return Ok(Some(path));
            }
        }
        Ok(None)
    };
    let missing = |name: &str| format!("{} is missing", keys.join(name).display());
    let caller = private(&["t3-caller.key"])?.ok_or_else(|| missing("t3-caller.key"))?;
    if read_key_file(&caller)? == read_key_file(command.key_file)? {
        return Err("the T3 caller key must differ from the control key".into());
    }
    let bearer = match (
        private(&["t3-runtime.key"])?,
        private(&["t3-runtime-bearer"])?,
    ) {
        (Some(_), Some(_)) => {
            return Err(format!(
                "both t3-runtime.key and t3-runtime-bearer are in {}; keep the one in use",
                keys.display()
            )
            .into());
        }
        (key, bearer) => key.or(bearer).ok_or_else(|| missing("t3-runtime.key"))?,
    };
    let github = match private(&["github-token"])? {
        Some(path) if command.uses_gh => {
            return Err(format!(
                "the service launcher uses `gh auth token` but {} exists; remove the one not in use",
                path.display()
            )
            .into());
        }
        Some(path) => format!("credential {}", quote(&path)?),
        None => "gh auth token --hostname github.com".into(),
    };
    let word = |value: &str| quote(Path::new(value));
    let home = quote(command.storage.home())?;
    let scratch = quote(command.storage.scratch().path())?;
    let log = quote(&command.storage.log().path().join("service.log"))?;
    let control = quote(command.key_file)?;
    let caller = quote(&caller)?;
    let bearer = quote(&bearer)?;
    let binary = quote(&command.release.binary())?;
    let assets = quote(&command.release.assets())?;
    let actor = word(command.actor)?;
    let t3 = word(command.t3)?;
    let provider = word(command.provider)?;
    let endpoint = command.endpoint;
    Ok(format!(
        r#"{SERVICE_MARKER}set -eu
umask 077
export TMPDIR={scratch} TMP={scratch} TEMP={scratch}
exec >>{log} 2>&1
cd {home}
export PATH={home}/bin:"$HOME/.local/bin":/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin
if [ -f "$HOME/.t3/userdata/server-runtime.json" ]; then
  export NUCLEUS_ENGINE_T3_RUNTIME_DESCRIPTOR="$HOME/.t3/userdata/server-runtime.json"
fi
credential() {{
  case $(ls -ld "$1") in
    -r?-------*) if [ -O "$1" ]; then cat "$1"; return; fi ;;
  esac
  printf 'Invalid credential file: %s\n' "$1" >&2
  return 1
}}
NUCLEUS_ENGINE_CONTROL_KEY=$(credential {control})
NUCLEUS_ENGINE_T3_CALLER_KEY=$(credential {caller})
NUCLEUS_ENGINE_T3_BEARER=$(credential {bearer})
NUCLEUS_ENGINE_GITHUB_TOKEN=$({github})
export NUCLEUS_ENGINE_CONTROL_KEY NUCLEUS_ENGINE_T3_CALLER_KEY
export NUCLEUS_ENGINE_T3_BEARER NUCLEUS_ENGINE_GITHUB_TOKEN
export NUCLEUS_RUST_NATIVE_INBOX=1
exec {binary} --endpoint {endpoint} serve --home {home} --actor {actor} --t3 {t3} --acp-provider {provider} --board-assets {assets}
"#
    ))
}

/// The words of the launcher's `serve` command, as a shell splits quotes. This
/// only reads the values to carry over; the launcher is generated afresh.
fn serve_words(script: &str) -> Vec<String> {
    let joined = script.replace("\\\n", " ");
    joined
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("exec "))
        .map(shell_words)
        .find(|words| words.iter().any(|word| word == "serve"))
        .unwrap_or_default()
}

fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quoted = None;
    let mut characters = line.chars();
    while let Some(character) = characters.next() {
        match (quoted, character) {
            (Some(open), close) if open == close => quoted = None,
            (None, '\'' | '"') => {
                quoted = Some(character);
                word.get_or_insert_default();
            }
            (None, '\\') => word.get_or_insert_default().extend(characters.next()),
            (None, space) if space.is_whitespace() => words.extend(word.take()),
            (_, other) => word.get_or_insert_default().push(other),
        }
    }
    words.extend(word);
    words
}

fn lsof(arguments: &[&str]) -> Result<String> {
    let program = ["/usr/sbin/lsof", "/usr/bin/lsof"]
        .into_iter()
        .find(|path| Path::new(path).exists())
        .unwrap_or("lsof");
    let output = std::process::Command::new(program)
        .args(arguments)
        .env_remove("LSOF_SHOW")
        .stdin(Stdio::null())
        .output()?;
    // lsof exits 1 when nothing matches.
    if !output.status.success() && output.status.code() != Some(1) {
        return Err("lsof could not read the engine process".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn listeners(port: u16) -> Result<Vec<Pid>> {
    let address = format!("-iTCP@127.0.0.1:{port}");
    lsof(&["-nP", "-a", &address, "-sTCP:LISTEN", "-t"])?
        .lines()
        .map(|line| Ok(Pid::from_raw(line.trim().parse()?)))
        .collect()
}

/// Whether the process's executable image is `binary`.
fn runs(process: Pid, binary: &Path) -> bool {
    lsof(&["-a", "-p", &process.to_string(), "-d", "txt", "-Fn"]).is_ok_and(|files| {
        files
            .lines()
            .filter_map(|line| line.strip_prefix('n'))
            .any(|file| Path::new(file) == binary)
    })
}

/// Send SIGTERM and wait. The engine bounds its own shutdown, and startup
/// reconciles whatever it interrupted.
async fn stop(processes: &[Pid]) -> Result<()> {
    for process in processes {
        match signal::kill(*process, signal::Signal::SIGTERM) {
            Ok(()) | Err(Errno::ESRCH) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let deadline = Instant::now() + STOP_LIMIT;
    while processes
        .iter()
        .any(|process| signal::kill(*process, None) != Err(Errno::ESRCH))
    {
        if Instant::now() > deadline {
            return Err("the running engine did not exit".into());
        }
        sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_words_read_both_documented_launcher_shapes() {
        let quoted = r#"exec "/releases/a/nucleus" --endpoint 127.0.0.1:4319 serve --home "$root" --t3 http://127.0.0.1:3773 --actor 'operator (local)'"#;
        let continued = "release=/releases/a\nexec \"$release/nucleus\" serve --actor operator \\\n  --t3 http://127.0.0.1:3773\n";
        for (script, actor) in [(quoted, "operator (local)"), (continued, "operator")] {
            let words = serve_words(script);
            let after = |flag| &words[words.iter().position(|word| word == flag).unwrap() + 1];
            assert_eq!(after("--actor"), actor);
            assert_eq!(after("--t3"), "http://127.0.0.1:3773");
        }
        assert_eq!(
            shell_words(r"a 'b'\''c' ''"),
            ["a", "b'c", ""].map(str::to_owned)
        );
    }
}
