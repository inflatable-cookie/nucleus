use std::{
    env,
    fs::File,
    net::{Ipv4Addr, SocketAddr},
    os::{
        fd::IntoRawFd,
        unix::{fs::MetadataExt, process::CommandExt},
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};

use rustix::{
    fs::{FlockOperation, Mode, OFlags, flock, open},
    io::{Errno, fcntl_dupfd_cloexec},
    process::setsid,
    stdio::dup2_stdin,
};
use tokio::time::{Instant, sleep};

use crate::{
    Result, open_settings, private_file, require_private_file,
    t3_setup::{canonical_file, engine_health, read_key_file, refresh_launcher, same_engine},
};

#[derive(clap::Args)]
pub(super) struct Args {
    /// The engine profile to start.
    #[arg(long)]
    pub(super) home: Option<PathBuf>,
    /// Owner-only file with the local engine's controller credential.
    #[arg(long)]
    pub(super) control_key_file: PathBuf,
    /// Owner-only executable that starts the engine for this profile.
    #[arg(long)]
    pub(super) serve_launcher: PathBuf,
    /// Enter a new process session before executing the verified launcher.
    #[arg(long, hide = true)]
    pub(super) detached: bool,
}

#[derive(PartialEq, Eq)]
pub(super) enum Health {
    Ready,
    Absent,
    Waiting,
}

pub(super) async fn run(endpoint: SocketAddr, args: Args) -> Result<()> {
    start_if_absent(endpoint, args, true).await
}

/// Start the engine if absent. Release activation passes `refresh: false`,
/// because it has just written the target release's launchers itself.
pub(super) async fn start_if_absent(endpoint: SocketAddr, args: Args, refresh: bool) -> Result<()> {
    if endpoint.ip() != Ipv4Addr::LOCALHOST || endpoint.port() == 0 {
        return Err("use an explicit engine address on 127.0.0.1".into());
    }
    let launcher = canonical_file(&args.serve_launcher)?;
    let file = private_file(&launcher)?.ok_or("the serve launcher is missing")?;
    if file.metadata()?.mode() & 0o100 == 0 {
        return Err("the serve launcher must be owner-executable".into());
    }
    if args.detached {
        let preserved = open_settings(args.home.as_deref())?
            .read::<nucleus_store::Hosts>()?
            .value
            .t3
            .map(|host| host.credential_ref);
        setsid()?;
        let mut command = Command::new(launcher);
        command.current_dir("/");
        for (key, _) in env::vars_os() {
            if preserved.as_deref() != key.to_str() && is_caller_session_env(&key) {
                command.env_remove(key);
            }
        }
        return Err(command.exec().into());
    }
    let storage = open_settings(args.home.as_deref())?.storage()?;
    let key = read_key_file(&args.control_key_file)?;
    if refresh {
        refresh_launcher(&storage, endpoint);
    }
    if probe(endpoint, &key, &storage).await? == Health::Ready {
        return Ok(());
    }
    let lock = File::from(open(
        storage.home().join("serve.lock"),
        OFlags::RDONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    require_private_file(&lock)?;
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut child: Option<Child> = None;
    while Instant::now() < deadline {
        match probe(endpoint, &key, &storage).await? {
            Health::Ready => return Ok(()),
            Health::Absent if child.is_none() && take_lock(&lock)? => {
                match probe(endpoint, &key, &storage).await? {
                    Health::Ready => return Ok(()),
                    Health::Absent => child = Some(start(endpoint, &args, &lock)?),
                    Health::Waiting => {}
                }
            }
            Health::Absent | Health::Waiting => {}
        }
        if let Some(child) = child.as_mut()
            && child.try_wait()?.is_some()
        {
            return Err("the local engine exited during startup; check its service log".into());
        }
        sleep(Duration::from_millis(250)).await;
    }
    Err("the local engine did not report healthy before the startup deadline".into())
}

fn take_lock(lock: &File) -> Result<bool> {
    match flock(lock, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(true),
        Err(Errno::WOULDBLOCK) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn start(endpoint: SocketAddr, args: &Args, lock: &File) -> Result<Child> {
    // Hand the startup lock to the launcher as its stdin, so the lock survives
    // this coordinator exiting. The launcher and the serve parent pass stdin on
    // to the engine, which takes it with `keep_startup_lock`.
    let inherited = lock.try_clone()?;
    let mut command = Command::new(env::current_exe()?);
    command.args(["--endpoint", &endpoint.to_string(), "ensure", "--detached"]);
    if let Some(home) = &args.home {
        command.arg("--home").arg(home);
    }
    command
        .arg("--control-key-file")
        .arg(&args.control_key_file)
        .arg("--serve-launcher")
        .arg(&args.serve_launcher)
        .stdin(inherited)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(command.spawn()?)
}

/// Move the startup lock off the engine's stdin before it starts any child.
/// The engine then holds the lock until it exits, and no child inherits it.
pub(super) fn keep_startup_lock() -> Result<()> {
    let lock = fcntl_dupfd_cloexec(std::io::stdin(), 3)?;
    dup2_stdin(File::open("/dev/null")?)?;
    // Leave the descriptor open for the life of the process.
    let _ = lock.into_raw_fd();
    Ok(())
}

fn is_caller_session_env(key: &std::ffi::OsStr) -> bool {
    const PREFIXES: [&str; 8] = [
        "T3CODE_",
        "T3_ACP_MCP_",
        "CLAUDE",
        "ANTHROPIC_",
        "CODEX_",
        "AGY_",
        "ANTIGRAVITY_",
        "GEMINI_",
    ];
    const EXACT: [&str; 5] = [
        "ELECTRON_RUN_AS_NODE",
        "NUCLEUS_TICKET",
        "NUCLEUS_CONTINUATION_TICKET",
        "NUCLEUS_ACP_SESSION",
        "NUCLEUS_ACP_BINDINGS",
    ];
    let Some(name) = key.to_str() else {
        return false;
    };
    PREFIXES.iter().any(|prefix| name.starts_with(prefix)) || EXACT.contains(&name)
}

pub(super) async fn probe(
    endpoint: SocketAddr,
    key: &[u8; 32],
    storage: &nucleus_store::EngineStorage,
) -> Result<Health> {
    match engine_health(endpoint, key).await {
        Ok(view) if same_engine(&view, storage) => Ok(Health::Ready),
        Err(error) if error.is::<tokio::time::error::Elapsed>() => Ok(Health::Waiting),
        Err(error)
            if error
                .downcast_ref::<reqwest::Error>()
                .is_some_and(nucleus_acp::connection_refused) =>
        {
            Ok(Health::Absent)
        }
        _ => Err("the loopback port did not confirm this engine's identity".into()),
    }
}
