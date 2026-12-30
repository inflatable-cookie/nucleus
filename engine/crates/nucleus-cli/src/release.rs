//! `release activate` and `release rollback` (Spec 070 rulings 92 and 99).
//! The builds root supplies staged releases. Engines run from copies installed
//! under the profile home.

use std::{
    collections::BTreeMap,
    fs,
    fs::File,
    io::{self, BufRead, BufReader, Write},
    net::{Ipv4Addr, SocketAddr},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use clap::Subcommand;
use nix::{errno::Errno, sys::signal, unistd::Pid};
use nucleus_hosts::NUCLEUS_RUST_PROVIDER;
use nucleus_service::RELEASE_RUNTIME_LINK;
use nucleus_store::{
    DispatchMode, DispatchSettings, EngineStorage, Hosts, SCHEMA_VERSION, SettingsFile,
    database_schema_version,
};
use reqwest::Method;
use rustix::fs::{CWD, FlockOperation, Mode, OFlags, RenameFlags, flock, open, renameat_with};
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
const RECORD: &str = "release-activations.json";
const STOP_LIMIT: Duration = Duration::from_secs(15);
const INSTALL_PREFIX: &str = ".install-";
const KEEP_RELEASES: usize = 3;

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

/// A staged or installed release.
struct Release {
    sha: String,
    directory: PathBuf,
    /// It answers `release schema`, so its health names its commit too.
    reports_commit: bool,
}

impl Release {
    fn new(directory: PathBuf, sha: &str) -> Self {
        Self {
            sha: sha.into(),
            directory,
            reports_commit: false,
        }
    }

    fn check(&self) -> Result<()> {
        for path in [
            self.directory.clone(),
            self.directory.join("skills"),
            self.skill(),
            self.assets(),
        ] {
            require_directory(&path)?;
        }
        let binary = self.binary();
        for path in [
            binary.clone(),
            self.directory.join("nucleus.sha256"),
            self.skill().join("SKILL.md"),
            self.assets().join("index.html"),
            self.assets().join("app.js"),
        ] {
            if !fs::symlink_metadata(&path)
                .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
            {
                return Err(format!("the release is missing {}", path.display()).into());
            }
        }
        if fs::metadata(&binary)?.mode() & 0o100 == 0 {
            return Err(format!("{} is not executable", binary.display()).into());
        }
        let mut digest = Sha256::new();
        let mut reader = BufReader::new(File::open(&binary)?);
        loop {
            let bytes = reader.fill_buf()?;
            if bytes.is_empty() {
                break;
            }
            digest.update(bytes);
            let count = bytes.len();
            reader.consume(count);
        }
        let expected = format!("{}  nucleus\n", hex::encode(digest.finalize()));
        if fs::read_to_string(self.directory.join("nucleus.sha256"))? != expected {
            return Err(format!("{} does not match nucleus.sha256", binary.display()).into());
        }
        Ok(())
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

fn is_commit(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn require_directory(path: &Path) -> Result<fs::Metadata> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(metadata),
        _ => Err(format!("{} must be an existing directory", path.display()).into()),
    }
}

fn require_private_directory(path: &Path, device: u64) -> Result<()> {
    let metadata = require_directory(path)?;
    if metadata.dev() != device
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o777 != 0o700
    {
        return Err(format!(
            "{} must be owner-only on the engine home's volume",
            path.display()
        )
        .into());
    }
    Ok(())
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}

fn installed_releases(storage: &EngineStorage) -> Result<PathBuf> {
    let home = storage.home();
    let releases = home.join("releases");
    if storage.builds_root() == home || storage.builds_root().starts_with(&releases) {
        return Err("the builds root overlaps the installed releases directory".into());
    }
    match create_private_directory(&releases) {
        Ok(()) => sync_directory(home)?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    require_private_directory(&releases, fs::metadata(home)?.dev())?;
    Ok(releases)
}

fn install_release(
    storage: &EngineStorage,
    releases: &Path,
    sha: &str,
    repair: bool,
) -> Result<Release> {
    if !is_commit(sha) {
        return Err("name a release by its 40-digit commit".into());
    }
    let target = Release::new(releases.join(sha), sha);
    let replacing = match fs::symlink_metadata(&target.directory) {
        Ok(_) => {
            require_private_directory(&target.directory, fs::metadata(releases)?.dev())?;
            match target.check() {
                Ok(()) => return Ok(target),
                Err(error) if !repair => return Err(error),
                Err(_) => true,
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };

    let builds = storage.staged_builds().map_err(|error| {
        format!(
            "cannot use staged releases at {}: {error}",
            storage.builds_root().display()
        )
    })?;
    let staged = builds.path().join("releases");
    require_directory(&staged)?;
    let source = Release::new(staged.join(sha), sha);
    source.check()?;
    let temporary = tempfile::Builder::new()
        .prefix(INSTALL_PREFIX)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(releases)?;
    let copy = Release::new(temporary.path().to_path_buf(), sha);
    create_private_directory(&copy.directory.join("skills"))?;
    for entry in [
        "nucleus",
        "nucleus.sha256",
        "board-assets",
        "skills/nucleus",
    ] {
        copy_release_entry(&source.directory.join(entry), &copy.directory.join(entry))?;
    }
    // Health reads the source commit from this file. Older releases can lack it.
    let metadata = source.directory.join("release.json");
    match fs::symlink_metadata(&metadata) {
        Ok(entry) if entry.is_file() => {
            copy_release_entry(&metadata, &copy.directory.join("release.json"))?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        _ => return Err(format!("invalid release metadata at {}", metadata.display()).into()),
    }
    copy.check()?;
    sync_directory(&copy.directory.join("skills"))?;
    sync_directory(&copy.directory)?;
    if replacing {
        // Exchange with the verified copy so the installed path is never missing.
        renameat_with(
            CWD,
            &copy.directory,
            CWD,
            &target.directory,
            RenameFlags::EXCHANGE,
        )?;
        temporary.close()?;
    } else {
        fs::rename(&copy.directory, &target.directory)?;
        let _ = temporary.keep();
    }
    sync_directory(releases)?;
    Ok(target)
}

fn copy_release_entry(source: &Path, target: &Path) -> Result<()> {
    let kind = fs::symlink_metadata(source)?.file_type();
    if kind.is_dir() {
        create_private_directory(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_release_entry(&entry.path(), &target.join(entry.file_name()))?;
        }
        sync_directory(target)
    } else if kind.is_file() {
        fs::copy(source, target)?;
        nucleus_core::durability::sync_all(&File::open(target)?)?;
        Ok(())
    } else {
        Err(format!("cannot copy special release entry {}", source.display()).into())
    }
}

fn prune_releases(releases: &Path, active: &str, previous: Option<&str>) -> Result<()> {
    let mut older = Vec::new();
    let mut kept = 0;
    for entry in fs::read_dir(releases)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(INSTALL_PREFIX) {
            fs::remove_dir_all(entry.path())?;
        } else if is_commit(name) {
            if name == active || Some(name) == previous {
                kept += 1;
            } else {
                older.push((entry.metadata()?.modified()?, entry.path()));
            }
        }
    }
    older.sort_unstable_by(|left, right| right.cmp(left));
    for (_, path) in older.into_iter().skip(KEEP_RELEASES.saturating_sub(kept)) {
        fs::remove_dir_all(path)?;
    }
    sync_directory(releases)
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

struct SwitchFiles {
    links: [Link; 2],
    record_path: PathBuf,
    prior_record: Option<Vec<u8>>,
}

impl SwitchFiles {
    fn read(storage: &EngineStorage) -> Result<Self> {
        let record_path = storage.home().join(RECORD);
        Ok(Self {
            links: [
                Link::read(storage.bin().path().join(RELEASE_RUNTIME_LINK))?,
                Link::read(storage.home().join("skills/nucleus"))?,
            ],
            prior_record: private_file(&record_path)?.map(read).transpose()?,
            record_path,
        })
    }
}

struct SwitchTarget {
    release: Release,
    schema: Option<i32>,
    prior_schema: Option<i32>,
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

    /// The installed target and the database schema it reads, if the database
    /// allows starting it. Releases move forward only.
    async fn check(
        &self,
        releases: &Path,
        sha: &str,
        record: &Record,
        repair: bool,
    ) -> Result<SwitchTarget> {
        let database = database_schema_version(self.storage)?;
        let mut target = install_release(self.storage, releases, sha, repair)?;
        let asked = target.schema().await;
        target.reports_commit = asked.is_some();
        let schema = asked.or_else(|| record.schemas.get(sha).copied());
        if let Some(database) = database {
            let schema = schema.ok_or("cannot tell which database schema this release reads")?;
            if schema < database {
                return Err(format!(
                    "this release reads schema {schema}, older than the database's {database}"
                )
                .into());
            }
        }
        Ok(SwitchTarget {
            release: target,
            schema,
            prior_schema: database,
        })
    }

    async fn switch(&self, verb: &str, sha: &str, mut record: Record) -> Result<Outcome> {
        let release_check =
            |error: Box<dyn std::error::Error>| stopped(verb, "the release check", &error);
        let releases = installed_releases(self.storage).map_err(release_check)?;
        let target = self
            .check(&releases, sha, &record, verb == "activate")
            .await
            .map_err(release_check)?;
        let files = SwitchFiles::read(self.storage)?;
        let legacy = self.storage.builds_root().join("releases");
        let prior_binary = files.links[0].prior.clone().or_else(|| {
            let words = serve_words(std::str::from_utf8(&self.service.prior).ok()?);
            words.get(1).map(PathBuf::from)
        });
        let current = self
            .current_release(&releases, &legacy, prior_binary.as_deref())
            .await;
        if let Some(current) = current {
            if let Some(database) = target.prior_schema {
                record.schemas.insert(current.to_owned(), database);
            }
            if current != sha {
                record.previous = Some(current.to_owned());
            }
        }
        if let Some(schema) = target.schema {
            record.schemas.insert(sha.to_owned(), schema);
        }
        let prior = prior_binary.as_deref().filter(|_| current.is_some());
        let prior_mode = self
            .apply_switch(verb, &target, &files, &record, prior)
            .await?;

        if let Some(previous) = current.filter(|current| *current != sha)
            && let Err(error) = install_release(self.storage, &releases, previous, false)
        {
            eprintln!("could not keep the earlier release {previous} in the engine home: {error}");
        }
        if let Err(error) = prune_releases(&releases, sha, record.previous.as_deref()) {
            eprintln!("release {verb} succeeded, but pruning installed releases failed: {error}");
        }
        Ok(Outcome {
            release: target.release.sha,
            previous: record.previous,
            dispatch: prior_mode,
        })
    }

    async fn apply_switch(
        &self,
        verb: &str,
        target: &SwitchTarget,
        files: &SwitchFiles,
        record: &Record,
        prior_binary: Option<&Path>,
    ) -> Result<DispatchMode> {
        let (acp, service) = self
            .launchers(&target.release)
            .map_err(|error| stopped(verb, "launcher generation", &error))?;
        // Keep T3 setup and launcher refresh out through any restore.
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
            files.links[0].point(&target.release.binary())?;
            files.links[1].point(&target.release.skill())?;
            replace_file(
                &files.record_path,
                &serde_json::to_vec_pretty(record)?,
                0o600,
            )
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
                let mut message = self.undo_swap(files, &stopped(verb, step, &error));
                if let Err(error) = self.resume(prior_mode).await {
                    message = format!("{message}; Dispatch is still paused: {error}");
                }
                return Err(message.into());
            }
        };

        if let Err(error) = stop(&running).await {
            let message = self.undo_swap(files, &stopped(verb, "stopping the engine", &error));
            return Err(format!(
                "{message}. Dispatch is left {}.",
                mode_name(paused(prior_mode))
            )
            .into());
        }
        if let Err((step, error)) = self.start_and_verify(&target.release, target.schema).await {
            let mut message = stopped(verb, step, &error);
            if let Some(prior) = prior_binary {
                match self.restore_engine(target, files, prior, prior_mode).await {
                    Ok(()) => {
                        return Err(format!(
                            "{message}. Restored the earlier engine and Dispatch mode"
                        )
                        .into());
                    }
                    Err(error) => {
                        message =
                            format!("{message}. Restoring the earlier engine failed: {error}");
                    }
                }
            }
            return Err(format!(
                "{message}. Dispatch is left {} (it was {}).",
                mode_name(paused(prior_mode)),
                mode_name(prior_mode)
            )
            .into());
        }
        drop(setup);
        self.resume(prior_mode)
            .await
            .map_err(|error| stopped(verb, "restoring Dispatch", &error))?;
        Ok(prior_mode)
    }

    /// Identify a release seen serving, including a pre-installation release
    /// still running directly from the builds root.
    async fn current_release<'binary>(
        &self,
        releases: &Path,
        legacy: &Path,
        binary: Option<&'binary Path>,
    ) -> Option<&'binary str> {
        let binary = binary?;
        let release = binary.parent()?;
        let current = release.file_name()?.to_str()?;
        if binary.file_name()? == "nucleus"
            && (release.parent() == Some(releases) || release.parent() == Some(legacy))
            && is_commit(current)
            && self.serves(binary).await
        {
            return Some(current);
        }
        None
    }

    /// Put back everything the swap writes. One failure does not stop the rest.
    fn undo(&self, files: &SwitchFiles) -> Result<()> {
        let record = match files.prior_record.as_deref() {
            Some(bytes) => replace_file(&files.record_path, bytes, 0o600),
            None => match fs::remove_file(&files.record_path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
                _ => Ok(()),
            },
        };
        let mut restored = vec![
            replace_file(&self.service.path, &self.service.prior, 0o700),
            replace_file(&self.acp.path, &self.acp.prior, 0o700),
            record,
        ];
        restored.extend(files.links.iter().map(Link::restore));
        restored.into_iter().collect()
    }

    fn undo_swap(&self, files: &SwitchFiles, message: &str) -> String {
        match self.undo(files) {
            Ok(()) => format!("{message}. The earlier launchers and links are back"),
            Err(error) => {
                format!("{message}. Restoring the launchers and links also failed: {error}")
            }
        }
    }

    async fn restore_engine(
        &self,
        target: &SwitchTarget,
        files: &SwitchFiles,
        prior: &Path,
        prior_mode: DispatchMode,
    ) -> Result<()> {
        self.stop_failed_release(&target.release, target.prior_schema)
            .await?;
        self.undo(files)?;
        self.start().await?;
        if !self.serves(prior).await {
            return Err("the listener is not running the earlier release".into());
        }
        self.resume(prior_mode).await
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

    async fn stop_failed_release(&self, target: &Release, database: Option<i32>) -> Result<()> {
        let check_schema = || -> Result<()> {
            if database_schema_version(self.storage)? != database {
                return Err("the database schema changed during startup".into());
            }
            Ok(())
        };
        check_schema()?;
        let binary = target.binary();
        let found = listeners(self.endpoint.port())?;
        if !found.iter().all(|process| runs(*process, &binary)) {
            return Err("the listener is not running the attempted release".into());
        }
        stop(&found).await?;
        check_schema()
    }

    async fn start(&self) -> Result<()> {
        let start = ensure::Args {
            home: Some(self.storage.home().to_path_buf()),
            control_key_file: self.key_file.clone(),
            serve_launcher: self.service.path.clone(),
            detached: false,
        };
        Box::pin(ensure::start_if_absent(self.endpoint, start, false)).await
    }

    async fn start_and_verify(
        &self,
        target: &Release,
        schema: Option<i32>,
    ) -> std::result::Result<(), (&'static str, Box<dyn std::error::Error>)> {
        self.start()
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
