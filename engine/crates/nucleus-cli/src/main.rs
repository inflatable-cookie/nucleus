#![cfg_attr(
    not(test),
    warn(clippy::unwrap_used, clippy::allow_attributes, clippy::unreachable)
)]

mod ensure;
mod mcp;
mod planning;
mod release;
mod serve_log;
mod shutdown;
mod supervise;
mod sweep_test_trash;
mod t3_setup;

use std::{
    borrow::Cow,
    env,
    error::Error,
    fs::File,
    future::Future,
    io::{self, Read},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::fd::{AsFd, OwnedFd},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use nucleus_core::{
    Answer, Authority, Command, Head, Phase, Report, ReportKind, Review, TICKET_COMMANDS,
};
use nucleus_forge::GitHub;
use nucleus_hosts::T3;
use nucleus_service::{
    BackgroundWork, Controller, MAX_BRIEF_BYTES, ReportTicket, Service, check_brief_size,
    router_with_board_and_t3_callers, router_with_t3_callers,
};
use nucleus_store::{EngineSettings, Hosts, SettingsFile, StoragePlacement};
use reqwest::{Client, Method, RequestBuilder, header};
use rustix::{
    fs::{FileType, Mode, OFlags, fstat, open},
    process::geteuid,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    signal::unix::{Signal, SignalKind, signal},
    sync::oneshot,
    task::JoinSet,
    time::{self, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const MAX_INPUT: u64 = 64 * 1024;
const REPORT_RETRY_DELAY: Duration = Duration::from_millis(500);
const DEFAULT_ENDPOINT: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4319);
const CONTROL_KEY: &str = "NUCLEUS_ENGINE_CONTROL_KEY";
const T3_CALLER_KEY: &str = "NUCLEUS_ENGINE_T3_CALLER_KEY";

#[derive(Parser)]
#[command(
    name = "nucleus",
    about = "Run the Nucleus task engine",
    after_help = "Operator administration commands are hidden here. List them with `nucleus help --all`."
)]
struct Cli {
    /// The local engine API address for task commands [default: 127.0.0.1:4319].
    #[arg(long, global = true, value_parser = parse_endpoint)]
    endpoint: Option<SocketAddr>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    #[command(flatten)]
    Engine(EngineAction),
    #[command(flatten)]
    Planning(planning::Action),
    #[command(flatten)]
    TaskQuery(TaskQueryAction),
    #[command(flatten)]
    TaskControl(TaskControlAction),
    #[command(flatten)]
    TaskUpdate(TaskUpdateAction),
    #[command(flatten)]
    Run(RunAction),
}

#[derive(Subcommand)]
enum EngineAction {
    /// Serve the Nucleus ACP agent on stdio.
    #[command(hide = true)]
    Acp {
        /// The installed provider launcher for this engine endpoint.
        #[arg(long, hide = true)]
        ensure_launcher: Option<PathBuf>,
    },
    /// Serve Nucleus MCP over newline-delimited JSON-RPC 2.0 on stdio.
    #[command(hide = true)]
    Mcp(mcp::Args),
    /// Start the local engine if a verified instance is not running.
    #[command(hide = true)]
    Ensure(ensure::Args),
    /// Enable the engine and optionally set its storage placement and overrides.
    #[command(hide = true)]
    Configure(Box<Configure>),
    /// Serve the engine for the configured projects.
    #[command(hide = true)]
    Serve(Box<ServeArgs>),
    #[command(hide = true)]
    SweepTestTrash(sweep_test_trash::Args),
    /// Set up the Nucleus Rust provider in a local T3 environment.
    #[command(hide = true)]
    T3(t3_setup::Args),
}

#[derive(Args)]
struct ServeArgs {
    #[arg(long)]
    home: Option<PathBuf>,
    /// Use this T3 ACP provider for tasks in the Projects registry.
    #[arg(long)]
    acp_provider: Option<String>,
    /// Override the saved T3 connection for this serve process.
    #[arg(long)]
    t3: Option<String>,
    #[arg(long)]
    actor: String,
    /// Directory containing the built standalone board.
    #[arg(long)]
    board_assets: Option<PathBuf>,
    /// Run the engine in this process, under the parent that records its exit.
    #[arg(long, hide = true)]
    supervised: bool,
}

#[derive(Subcommand)]
enum TaskQueryAction {
    /// List task summaries.
    Tasks,
    /// Read the task detail.
    Task { id: String },
    /// Read the full delivered report and its exact lane document.
    #[command(name = "report.get")]
    ReportGet { id: String },
    /// Read the task's next commands and current wait.
    Next {
        id: String,
        /// Authenticate with this run's report ticket instead of a T3 caller identity.
        #[arg(long)]
        ticket: Option<PathBuf>,
    },
    /// Watch a task to receive one queued notice when it finishes.
    Watch {
        id: String,
        /// Authenticate with this run's report ticket instead of a T3 caller identity.
        #[arg(long)]
        ticket: Option<PathBuf>,
    },
    /// Stop watching a task for completion.
    Unwatch {
        id: String,
        /// Authenticate with this run's report ticket instead of a T3 caller identity.
        #[arg(long)]
        ticket: Option<PathBuf>,
    },
    /// Read the delivered report of an earlier phase or a recorded prerequisite.
    StageReport {
        id: String,
        /// Authenticate with this run's report ticket. Required.
        #[arg(long)]
        ticket: Option<PathBuf>,
    },
    /// Read how long tasks sat between role turns, by what each waited on.
    Idle {
        /// How far back to look, up to 336 hours.
        #[arg(long, default_value_t = 24)]
        hours: u32,
    },
    /// Read the task's recent activity.
    History { id: String },
    /// Attach to a task over ACP with read-only access.
    #[command(hide = true)]
    BindAcp {
        id: String,
        #[arg(long = "read-only", hide = true)]
        _read_only: bool,
    },
    /// Print a one-use link to the local board.
    Ui {
        /// Revoke all paired browsers and pending board links.
        #[arg(long)]
        revoke: bool,
    },
}

#[derive(Subcommand)]
enum TaskControlAction {
    /// Move to a phase subject to the engine's hard gates.
    Move {
        id: String,
        #[arg(long)]
        shard: Option<i64>,
        #[arg(value_parser = parse_phase)]
        phase: Phase,
        #[arg(long)]
        instruction: Option<String>,
    },
    /// Mark ordinary work done, or accept the exact delivered report.
    Done {
        id: String,
        #[arg(long)]
        reason: String,
        #[arg(
            long,
            requires_all = ["lane", "artifact_version", "digest"],
            help = "For accepting a lane-backed report; use with --lane, --artifact-version and --digest. Ordinary work uses only --reason."
        )]
        version: Option<i64>,
        #[arg(
            long,
            requires = "version",
            help = "For accepting a lane-backed report; use with --version, --artifact-version and --digest. Ordinary work uses only --reason."
        )]
        lane: Option<String>,
        #[arg(
            long,
            requires = "version",
            help = "For accepting a lane-backed report; use with --version, --lane and --digest. Ordinary work uses only --reason."
        )]
        artifact_version: Option<u64>,
        #[arg(
            long,
            requires = "version",
            help = "For accepting a lane-backed report; use with --version, --lane and --artifact-version. Ordinary work uses only --reason."
        )]
        digest: Option<String>,
    },
    /// Answer the current question.
    Answer {
        id: String,
        #[arg(long, global = true)]
        shard: Option<i64>,
        #[command(subcommand)]
        answer: AnswerArgs,
    },
    /// Cancel the task and revoke its current run.
    Cancel { id: String },
    /// Release the task hold, or switch the engine to a staged release.
    #[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
    Release {
        #[command(subcommand)]
        engine: Option<release::Action>,
        #[arg(required = true)]
        id: Option<String>,
        #[arg(long, requires_all = ["version", "hold_id", "reason"])]
        relayed: Option<String>,
        #[arg(long, requires = "relayed")]
        version: Option<i64>,
        #[arg(long, requires = "relayed")]
        hold_id: Option<String>,
        #[arg(long, requires = "relayed")]
        reason: Option<String>,
        /// What the planner tells the worker when releasing a task hold.
        #[arg(long, conflicts_with = "relayed")]
        note: Option<String>,
    },
}

#[derive(Subcommand)]
enum TaskUpdateAction {
    /// Record the author models for an unlaunched review entry.
    DeclareAuthorModels {
        id: String,
        /// Concrete provider/model used by the PR author. Repeat for multiple models.
        #[arg(long = "author-model", value_name = "PROVIDER/MODEL")]
        author_models: Vec<String>,
        /// The operator's exact words, when relaying them.
        #[arg(long)]
        relayed: Option<String>,
    },
    /// Replace the brief. Read the text from stdin.
    Amend {
        id: String,
        /// The operator's exact words, for the operator-owned merge-hold path.
        #[arg(long)]
        relayed: Option<String>,
        /// Task version for the operator-owned merge-hold path (from `next`). Not the brief version.
        #[arg(long = "hold-version")]
        hold_version: Option<i64>,
        /// Deprecated alias of --hold-version. Hidden from help.
        #[arg(long = "version", hide = true)]
        version: Option<i64>,
        /// Merge-hold identity for the operator-owned merge-hold path.
        #[arg(long = "hold-id")]
        hold_id: Option<String>,
        /// Reason for the operator-owned merge-hold amendment.
        #[arg(long)]
        reason: Option<String>,
        /// Expected brief version: guards a plain amend against a concurrent edit.
        #[arg(long)]
        brief_version: Option<u64>,
    },
    /// Hold the task for a reason.
    Hold { id: String, reason: String },
    /// Recheck a repaired task at the version shown by Next.
    Recheck {
        id: String,
        #[arg(long)]
        shard: Option<i64>,
        #[arg(long)]
        version: i64,
    },
    /// Promote a queued or capacity-waiting task ahead of normal queue order.
    Promote { id: String },
    /// Return a promoted task to normal queue order.
    Demote { id: String },
    /// Replace the prerequisites of a task before dispatch.
    SetDependencies(DependencyArgs),
}

#[derive(Subcommand)]
enum RunAction {
    /// Queue an informational notice for a project allowed by this worker's brief.
    WorkerNotice {
        project: String,
        /// Notice text, or - to read it from stdin.
        text: String,
        #[arg(long)]
        ticket: Option<PathBuf>,
    },
    /// File a papercut in this task's project. Read the description from stdin.
    Papercut {
        /// Short title for the papercut.
        title: String,
        /// Authenticate with this run's report ticket.
        #[arg(long)]
        ticket: Option<PathBuf>,
    },
    /// Send a run report as JSON from stdin.
    #[command(long_about = report_help())]
    Report {
        #[arg(long)]
        ticket: PathBuf,
    },
}

#[derive(Args)]
struct DependencyArgs {
    id: String,
    #[arg(long)]
    version: i64,
    prerequisites: Vec<String>,
    #[arg(long)]
    reason: Option<String>,
}

impl DependencyArgs {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        command_path(
            &self.id,
            json!({"set_dependencies": {"version": self.version, "depends_on": self.prerequisites, "reason": self.reason}}),
        )
    }
}

#[derive(Subcommand)]
enum AnswerArgs {
    /// Hold the task in place of an answer. The reason is the record; the worker
    /// resumes once, on release.
    Hold {
        reason: String,
    },
    Work {
        text: String,
    },
    Retry,
    Extend,
    Accept {
        head: Head,
        reason: String,
    },
}

impl From<AnswerArgs> for Answer {
    fn from(args: AnswerArgs) -> Self {
        match args {
            AnswerArgs::Work { text } => Self::Work(text),
            AnswerArgs::Hold { reason } => Self::Hold(reason),
            AnswerArgs::Retry => Self::Retry,
            AnswerArgs::Extend => Self::Extend,
            AnswerArgs::Accept { head, reason } => Self::Accept { head, reason },
        }
    }
}

#[derive(Args)]
struct Configure {
    #[arg(long)]
    home: Option<PathBuf>,
    /// Enable the profile, or use --enable=false to disable it.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    enable: Option<bool>,
    /// Select the defaults for worktrees, scratch and builds.
    #[arg(long, value_enum)]
    placement: Option<Placement>,
    /// Clear stored root overrides before applying the options below.
    #[arg(long)]
    reset_roots: bool,
    #[arg(long)]
    work_root: Option<PathBuf>,
    #[arg(long)]
    scratch_root: Option<PathBuf>,
    #[arg(long)]
    builds_root: Option<PathBuf>,
    #[arg(long)]
    log_root: Option<PathBuf>,
}

#[derive(Clone, Copy, ValueEnum)]
enum Placement {
    Internal,
    Barge,
}

/// Engine plumbing hidden from `nucleus --help`.
const HIDDEN_ENGINE_COMMANDS: &[&str] = &[
    "acp",
    "mcp",
    "ensure",
    "configure",
    "serve",
    "t3",
    "bind-acp",
];

/// Operator administration, documented in `skills/nucleus/operator-admin.md`.
/// Hidden from `nucleus --help` and listed by `nucleus help --all`.
const OPERATOR_COMMANDS: &[&str] = &[
    "projects.get",
    "project.update",
    "project.reassign",
    "project.clear-planner",
    "project.remove-preview",
    "project.remove",
    "dispatch.get",
    "dispatch.set",
    "hosts.get",
    "hosts.set",
    "storage.get",
    "storage.set",
    "board.revoke-preview",
    "board.revoke",
    "profiles.get",
    "profiles.set",
    "profiles.pauses",
    "profiles.pause",
    "profiles.clear-pause",
    "mcp.token.create",
    "mcp.token.list",
    "mcp.token.revoke",
];

/// Print every command, including the hidden plumbing and operator administration.
fn print_all_help() -> Result<()> {
    let mut command = Cli::command();
    for name in HIDDEN_ENGINE_COMMANDS.iter().chain(OPERATOR_COMMANDS) {
        command = command.mut_subcommand(name, |sub| sub.hide(false));
    }
    command.print_long_help()?;
    println!();
    Ok(())
}

fn main() -> Result<()> {
    let mut serve_lock = None;
    run(&mut serve_lock)?;
    if serve_lock.is_some() {
        // Tokio has stopped. Keep the profile locked until the process also
        // abandons any detached filesystem work still running on native threads.
        serve_log::finish(true)?;
        std::process::exit(0);
    }
    Ok(())
}

#[tokio::main]
async fn run(serve_lock: &mut Option<Arc<OwnedFd>>) -> Result<()> {
    if std::env::args().skip(1).collect::<Vec<_>>() == ["help", "--all"] {
        return print_all_help();
    }
    let Cli {
        endpoint: named,
        action,
    } = Cli::parse();
    let endpoint = named.unwrap_or(DEFAULT_ENDPOINT);
    match action {
        Action::Engine(engine) => match engine {
            EngineAction::Acp { ensure_launcher } => {
                if let Err(error) = nucleus_acp::run(named, ensure_launcher).await {
                    // Runtime shutdown can wait indefinitely for Tokio's blocking stdin read.
                    eprintln!("Error: {error:?}");
                    std::process::exit(1);
                }
                Ok(())
            }
            EngineAction::Mcp(args) => {
                if let Err(error) = mcp::run(endpoint, args).await {
                    eprintln!("Error: {error}");
                    std::process::exit(1);
                }
                Ok(())
            }
            EngineAction::Ensure(args) => ensure::run(endpoint, args).await,
            EngineAction::Configure(args) => configure(&args),
            EngineAction::Serve(args) if !args.supervised => {
                supervise::run(args.home.as_deref()).await
            }
            EngineAction::Serve(args) => {
                std::panic::set_hook(Box::new(|info| {
                    serve_log::diagnostic_line(format_args!(
                        "{}",
                        info.to_string().replace(['\r', '\n'], " ")
                    ));
                }));
                ensure::keep_startup_lock()?;
                match Box::pin(serve(
                    endpoint,
                    args.home.as_deref(),
                    args.acp_provider,
                    args.t3.as_deref(),
                    args.actor,
                    args.board_assets.as_deref(),
                    #[cfg(test)]
                    None,
                ))
                .await
                {
                    Ok(lock) => *serve_lock = Some(lock),
                    Err(error) => {
                        serve_log::line(format_args!(
                            "{}",
                            error.to_string().replace(['\r', '\n'], " ")
                        ));
                        std::process::exit(1);
                    }
                }
                Ok(())
            }
            EngineAction::SweepTestTrash(args) => sweep_test_trash::run(&args),
            EngineAction::T3(args) => Box::pin(t3_setup::run(endpoint, args)).await,
        },
        Action::Run(RunAction::Report { ticket }) => report(&ticket).await,
        Action::Run(RunAction::WorkerNotice {
            project,
            text,
            ticket,
        }) => {
            let path =
                ticket_path(ticket.as_deref()).ok_or("worker-notice requires a run ticket")?;
            let text = planning::message_text(text, io::stdin().lock())?;
            ticket_post(&path, "notice", json!({"to": project, "text": text})).await
        }
        Action::Run(RunAction::Papercut { title, ticket }) => {
            let path = ticket_path(ticket.as_deref()).ok_or("papercut requires a run ticket")?;
            let body = planning::stdin_text()?;
            ticket_post(&path, "papercut", json!({"title": title, "body": body})).await
        }
        Action::TaskControl(TaskControlAction::Release {
            engine: Some(engine),
            ..
        }) => Box::pin(release::run(named, engine)).await,
        Action::TaskQuery(query) if query.uses_ticket() => ticket_task_query(endpoint, query).await,
        Action::Planning(action) if action.uses_ticket() => action.run_ticket().await,
        other => control(endpoint, other).await,
    }
}

fn configure(args: &Configure) -> Result<()> {
    let settings = open_settings(args.home.as_deref())?;
    let snapshot = settings.read::<EngineSettings>()?;
    settings.configure(&snapshot, |config| {
        if let Some(enabled) = args.enable {
            config.enabled = enabled;
        }
        if let Some(placement) = &args.placement {
            config.placement = match placement {
                Placement::Internal => StoragePlacement::Internal,
                Placement::Barge => StoragePlacement::Barge,
            };
        }
        for (current, requested) in [
            (&mut config.work_root, &args.work_root),
            (&mut config.scratch_root, &args.scratch_root),
            (&mut config.builds_root, &args.builds_root),
            (&mut config.log_root, &args.log_root),
        ] {
            if args.reset_roots || requested.is_some() {
                current.clone_from(requested);
            }
        }
    })?;
    Ok(())
}

fn open_settings(home: Option<&Path>) -> Result<SettingsFile> {
    Ok(home.map_or_else(SettingsFile::open_default, SettingsFile::open)?)
}

fn configured_host(settings: &SettingsFile, host: Option<&str>) -> Result<T3> {
    let saved_host = if host.is_none() {
        settings.read::<Hosts>()?.value.t3
    } else {
        None
    };
    let (host_endpoint, credential_ref) = match (host, saved_host.as_ref()) {
        (Some(endpoint), _) => (endpoint, "NUCLEUS_ENGINE_T3_BEARER"),
        (None, Some(saved)) => (saved.endpoint.as_str(), saved.credential_ref.as_str()),
        (None, None) => return Err("set --t3 or configure a T3 endpoint for this profile".into()),
    };
    let mut host = T3::new(host_endpoint, &secret(credential_ref)?)?;
    if let Some(path) = env::var_os("NUCLEUS_ENGINE_T3_RUNTIME_DESCRIPTOR") {
        host = host.with_runtime_descriptor(path.into());
    }
    Ok(host)
}

async fn serve(
    endpoint: SocketAddr,
    home: Option<&Path>,
    provider: Option<String>,
    host: Option<&str>,
    actor: String,
    board_assets: Option<&Path>,
    #[cfg(test)] fixture: Option<tests::ServeFixture>,
) -> Result<Arc<OwnedFd>> {
    let started = Instant::now();
    let work = BackgroundWork::default();
    let signals = shutdown::listen(work.clone())?;
    let initializing = work.start("engine initialization");
    loopback(endpoint)?;
    let settings = open_settings(home)?;
    let profile = settings.lock_profile()?;
    // Initialization can drop the service before there is an exit to record.
    let profile_lock = profile.retain_lock();
    serve_log::start(settings.home())?;
    let result = async {
        let provider = provider.ok_or("supply the T3 ACP provider")?;
        if actor.trim().is_empty() {
            return Err("supply the controller identity".into());
        }
        let host = configured_host(&settings, host)?;
        let forge = GitHub::new(&secret("NUCLEUS_ENGINE_GITHUB_TOKEN")?)?;
        let credential = control_key(CONTROL_KEY)?;
        let t3_caller_key = control_key(T3_CALLER_KEY)?;
        if t3_caller_key == credential {
            return Err("supply a distinct T3 caller credential".into());
        }
        let controllers = vec![Controller {
            credential,
            authority: Authority::Operator { actor },
        }];
        let command = env::current_exe()?.canonicalize()?;
        let service = Arc::new(
            Service::open_projects(profile, provider, host, forge, endpoint, command)?
                .with_background_work(work.clone())
                .with_inbox_from_env()?,
        );
        let api = match board_assets {
            Some(path) => router_with_board_and_t3_callers(
                Arc::clone(&service),
                controllers,
                path,
                Some(t3_caller_key),
            )?,
            None => router_with_t3_callers(Arc::clone(&service), controllers, Some(t3_caller_key)),
        };
        #[cfg(not(test))]
        let tcp = TcpListener::bind(endpoint).await?;
        #[cfg(test)]
        let (tcp, probe) = match fixture {
            Some(fixture) => (fixture.listener, Some(fixture.probe)),
            None => (TcpListener::bind(endpoint).await?, None),
        };
        let install = settings.clone();
        let background = work.clone();
        #[cfg(test)]
        let launcher_probe = probe.clone();
        // Off the startup path, so it cannot delay readiness.
        tokio::task::spawn_blocking(move || {
            let _operation = background.start("refreshing installed launchers");
            #[cfg(test)]
            tests::hold_launcher(launcher_probe.as_deref());
            match install.configured_storage() {
                Ok(storage) => t3_setup::refresh_launcher(&storage, endpoint),
                Err(error) => serve_log::line(format_args!(
                    "Could not check the installed launchers: {error}"
                )),
            }
        });
        let watch = Arc::clone(&service);
        let scheduler = schedule(service);
        let watcher = async move { watch.watch_host().await };
        #[cfg(test)]
        let scheduler = tests::controlled_task(Box::pin(scheduler), probe.clone(), "scheduler");
        #[cfg(test)]
        let watcher = tests::controlled_task(Box::pin(watcher), probe, "watcher");
        drop(initializing);
        serve_http(tcp, api, scheduler, watcher, signals, &work, started).await
    }
    .await;
    if let Err(error) = result {
        serve_log::line(format_args!(
            "Nucleus engine exited with an error after {:.3}s: {}",
            started.elapsed().as_secs_f64(),
            error.to_string().replace(['\r', '\n'], " ")
        ));
        serve_log::finish(false)?;
        std::process::exit(1);
    }
    Ok(profile_lock)
}

struct ShutdownSignals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
}

impl ShutdownSignals {
    fn new() -> io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn next(&mut self) -> &'static str {
        tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.hangup.recv() => "SIGHUP",
        }
    }
}

async fn serve_http(
    tcp: TcpListener,
    api: axum::Router,
    scheduler: impl Future<Output = ()> + Send + 'static,
    watcher: impl Future<Output = ()> + Send + 'static,
    signal: oneshot::Receiver<&'static str>,
    work: &BackgroundWork,
    started: Instant,
) -> Result<()> {
    let address = tcp.local_addr()?;
    let mut tasks = JoinSet::new();
    let watching = work.start("host watcher");
    let watcher_id = tasks
        .spawn(async move {
            let _watching = watching;
            watcher.await;
        })
        .id();
    let scheduling = work.start("scheduler");
    tasks.spawn(async move {
        let _scheduling = scheduling;
        scheduler.await;
    });
    serve_log::listening(address);
    let result = tokio::select! {
        biased;
        Some(stopped) = tasks.join_next_with_id() => {
            let id = match &stopped {
                Ok((id, ())) => *id,
                Err(error) => error.id(),
            };
            let name = if id == watcher_id { "host watcher" } else { "scheduler" };
            Err(match stopped {
                Ok(_) => format!("{name} stopped unexpectedly"),
                Err(error) => format!("{name} stopped: {error}"),
            }.into())
        },
        result = axum::serve(tcp, api) => result.map_err(Into::into),
        signal = signal => signal.map_err(Into::into).map(|signal| {
            serve_log::line(format_args!(
                "Nucleus engine shutting down on {signal} after {:.3}s",
                started.elapsed().as_secs_f64()
            ));
        }),
    };
    tasks.shutdown().await;
    result
}

async fn schedule(service: Arc<Service>) {
    let errors = Arc::new(std::sync::Mutex::new(
        nucleus_service::PassErrorLog::default(),
    ));
    service
        .run_scheduler(move |pass| {
            let lines = errors.lock().expect("pass error log").record(&pass);
            for line in lines {
                serve_log::line(format_args!("{line}"));
            }
        })
        .await;
}

async fn report(path: &Path) -> Result<()> {
    let report: Report = from_reader(io::stdin().lock())?;
    let (client, request) = run_ticket_request(
        path,
        Method::POST,
        "report",
        Some(serde_json::to_value(report)?),
    )?
    .build_split();
    let request = request?;
    let deadline = Instant::now() + Duration::from_mins(1);
    let response = time::timeout_at(deadline, async {
        loop {
            // The service accepts exact replay for the same authenticated report.
            let attempt = request.try_clone().ok_or("report body is not replayable")?;
            match client.execute(attempt).await {
                Err(error) if error.is_request() => time::sleep(REPORT_RETRY_DELAY).await,
                result => return result.map_err(Box::<dyn Error>::from),
            }
        }
    })
    .await
    .map_err(
        |_| "run report endpoint did not answer within 60 seconds; retry the same report JSON",
    )??;

    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    if let Ok(Ok(failure)) = time::timeout_at(deadline, response.json::<Value>()).await
        && let Some(detail) = failure["error"].as_str()
    {
        let bearer = request
            .headers()
            .get(header::AUTHORIZATION)
            .ok_or("missing report authorization")?
            .to_str()?;
        return Err(detail
            .replace(bearer.trim_start_matches("Bearer "), "[redacted]")
            .into());
    }
    Err(format!("run report was refused ({status})").into())
}

/// Task reads that a run ticket can authenticate. Without a ticket, Next, Watch and
/// Unwatch use the T3 caller's control API.
async fn ticket_task_query(endpoint: SocketAddr, query: TaskQueryAction) -> Result<()> {
    match query {
        TaskQueryAction::Next { id, ticket } => match ticket_path(ticket.as_deref()) {
            Some(path) => ticket_post(&path, "watchers", json!({"task": id})).await,
            None => next_control(endpoint, &id).await,
        },
        TaskQueryAction::Watch { id, ticket } => match ticket_path(ticket.as_deref()) {
            Some(path) => ticket_post(&path, "watch", json!({"task": id})).await,
            None => {
                control(
                    endpoint,
                    Action::TaskQuery(TaskQueryAction::Watch { id, ticket }),
                )
                .await
            }
        },
        TaskQueryAction::Unwatch { id, ticket } => match ticket_path(ticket.as_deref()) {
            Some(path) => ticket_post(&path, "unwatch", json!({"task": id})).await,
            None => {
                control(
                    endpoint,
                    Action::TaskQuery(TaskQueryAction::Unwatch { id, ticket }),
                )
                .await
            }
        },
        TaskQueryAction::StageReport { id, ticket } => {
            let path =
                ticket_path(ticket.as_deref()).ok_or("stage-report requires a run ticket")?;
            ticket_post(&path, "stage-report", json!({"task": id})).await
        }
        _ => control(endpoint, Action::TaskQuery(query)).await,
    }
}

fn ticket_path(explicit: Option<&Path>) -> Option<PathBuf> {
    explicit
        .map(Path::to_path_buf)
        .or_else(|| {
            env::var_os("NUCLEUS_TICKET")
                .map(PathBuf::from)
                .filter(|path| path.exists())
        })
        .or_else(|| {
            env::var_os("NUCLEUS_CONTINUATION_TICKET")
                .map(PathBuf::from)
                .filter(|path| path.exists())
        })
}

async fn ticket_post(ticket: &Path, suffix: &str, body: Value) -> Result<()> {
    send_control_response(
        run_ticket_request(ticket, Method::POST, suffix, Some(body))?,
        false,
        false,
    )
    .await
}

async fn next_control(endpoint: SocketAddr, id: &str) -> Result<()> {
    loopback(endpoint)?;
    let (key, actor) = control_caller()?;
    let segment = task_segment(id)?;
    let response = request(
        endpoint,
        Method::GET,
        &format!("/v1/tasks/{segment}/next"),
        &key,
        None,
        actor.as_deref(),
    )?
    .send()
    .await?;
    // Cross-project and non-planner T3 callers fall back to scoped watcher status
    // without exposing project-scoped commands or task state.
    if actor.is_some()
        && matches!(
            response.status(),
            reqwest::StatusCode::BAD_REQUEST
                | reqwest::StatusCode::UNAUTHORIZED
                | reqwest::StatusCode::FORBIDDEN
                | reqwest::StatusCode::NOT_FOUND
        )
    {
        let fallback = request(
            endpoint,
            Method::GET,
            &format!("/v1/tasks/{segment}/watchers"),
            &key,
            None,
            actor.as_deref(),
        )?
        .send()
        .await?;
        return print_control_response(fallback, false, false, &hex::encode(key)).await;
    }
    print_control_response(response, false, false, &hex::encode(key)).await
}

fn run_ticket_request(
    path: &Path,
    method: Method,
    suffix: &str,
    body: Option<Value>,
) -> Result<RequestBuilder> {
    let file = private_file(path)?.ok_or("report ticket is missing")?;
    let ticket: ReportTicket = from_reader(file).map_err(|_| "invalid report ticket")?;
    let endpoint = ticket
        .endpoint
        .strip_prefix("http://")
        .and_then(|address| address.parse().ok())
        .ok_or("invalid report ticket")?;
    loopback(endpoint).map_err(|_| "invalid report ticket")?;
    let task = segment(&ticket.task).map_err(|_| "invalid report ticket")?;
    let instance = segment(&ticket.instance).map_err(|_| "invalid report ticket")?;
    let path = format!("/v1/runs/{task}/{instance}/{suffix}");
    request(endpoint, method, &path, &ticket.credential, body, None)
}

fn private_file(path: &Path) -> Result<Option<File>> {
    let fd = match open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        result => result?,
    };
    require_private_file(&fd)?;
    Ok(Some(File::from(fd)))
}

fn require_private_file(file: impl AsFd) -> Result<()> {
    let metadata = fstat(file)?;
    if FileType::from_raw_mode(metadata.st_mode) != FileType::RegularFile
        || metadata.st_uid != geteuid().as_raw()
        || Mode::from_raw_mode(metadata.st_mode).intersects(Mode::RWXG | Mode::RWXO)
    {
        return Err("expected an owner-only regular file".into());
    }
    Ok(())
}

async fn resolve_mcp_token_action(
    endpoint: SocketAddr,
    action: Action,
    key: &[u8; 32],
    actor: Option<&str>,
) -> Result<Action> {
    // Resolve names to IDs before forming the URL, including names such as ".".
    let action = if let Action::Planning(planning::Action::PlannerMessage(
        planning::PlannerMessageAction::McpTokenRevoke { id_or_name },
    )) = action
    {
        let response = request(
            endpoint,
            Method::GET,
            "/v1/settings/mcp-tokens",
            key,
            None,
            actor,
        )?
        .send()
        .await?;
        let status = response.status();
        let tokens: Value = response.json().await?;
        if !status.is_success() {
            return Err(tokens["error"]
                .as_str()
                .unwrap_or("could not list MCP tokens")
                .to_owned()
                .into());
        }
        let tokens = tokens.as_array().ok_or("invalid MCP token list")?;
        let token = tokens
            .iter()
            .find(|token| token["revokedAtMs"].is_null() && token["id"] == id_or_name)
            .or_else(|| {
                tokens
                    .iter()
                    .find(|token| token["revokedAtMs"].is_null() && token["name"] == id_or_name)
            })
            .ok_or("active MCP token not found")?;
        Action::Planning(planning::Action::PlannerMessage(
            planning::PlannerMessageAction::McpTokenRevoke {
                id_or_name: token["id"]
                    .as_str()
                    .ok_or("invalid MCP token ID")?
                    .to_owned(),
            },
        ))
    } else {
        action
    };
    Ok(action)
}

impl TaskQueryAction {
    /// Whether a run ticket can authenticate this read.
    fn uses_ticket(&self) -> bool {
        matches!(
            self,
            Self::Next { .. }
                | Self::Watch { .. }
                | Self::Unwatch { .. }
                | Self::StageReport { .. }
        )
    }

    fn request(self) -> Result<(Method, String, Option<Value>)> {
        match self {
            Self::Tasks => Ok((Method::GET, "/v1/tasks".into(), None)),
            Self::Idle { hours } => Ok((Method::GET, format!("/v1/idle?hours={hours}"), None)),
            Self::Task { id } => Ok((
                Method::GET,
                format!("/v1/tasks/{}", task_segment(&id)?),
                None,
            )),
            Self::ReportGet { id } => Ok((
                Method::GET,
                format!("/v1/tasks/{}/report", task_segment(&id)?),
                None,
            )),
            Self::Watch { id, .. } => Ok((
                Method::POST,
                format!("/v1/tasks/{}/watch", task_segment(&id)?),
                None,
            )),
            Self::Unwatch { id, .. } => Ok((
                Method::POST,
                format!("/v1/tasks/{}/unwatch", task_segment(&id)?),
                None,
            )),
            Self::History { id } => Ok((
                Method::GET,
                format!("/v1/tasks/{}/history", task_segment(&id)?),
                None,
            )),
            Self::BindAcp { id, .. } => Ok((
                Method::POST,
                // Older services still grant a writer unless the client asks for a reader.
                format!("/v1/tasks/{}/acp?readOnly=true", task_segment(&id)?),
                None,
            )),
            Self::Ui { revoke: false } => Ok((Method::POST, "/v1/board/link".into(), None)),
            Self::Ui { revoke: true } => Ok((Method::POST, "/v1/board/revoke".into(), None)),
            Self::Next { .. } | Self::StageReport { .. } => {
                Err("this command does not use the control API".into())
            }
        }
    }
}

impl TaskControlAction {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        match self {
            Self::Move {
                id,
                phase: Phase::Working,
                instruction: Some(instruction),
                shard,
            } => shard_command_path(&id, shard, Command::MoveWork { instruction }),
            Self::Move {
                id,
                phase,
                instruction: None,
                shard,
            } => shard_command_path(&id, shard, Command::Move(phase)),
            Self::Move { .. } => Err("--instruction requires move to work".into()),
            Self::Done {
                id,
                reason,
                version,
                lane,
                artifact_version,
                digest,
            } => {
                let report = match (version, lane, artifact_version, digest) {
                    (Some(version), Some(key), Some(artifact_version), Some(digest)) =>
                        json!({"version": version, "artifact": {"key": key, "version": artifact_version, "digest": digest}, "reason": reason}),
                    (None, None, None, None) => json!({"reason": reason}),
                    _ => return Err("report acceptance requires --version, --lane, --artifact-version and --digest".into()),
                };
                command_path(&id, json!({"done": report}))
            }
            Self::Answer { id, shard, answer } => {
                shard_command_path(&id, shard, Command::Answer(answer.into()))
            }
            Self::Cancel { id } => command_path(&id, Command::Cancel),
            Self::Release {
                engine: _,
                id,
                relayed,
                version,
                hold_id,
                reason,
                note,
            } => {
                let id = id.ok_or("name the task to release")?;
                match (relayed, version, hold_id, reason) {
                    (None, None, None, None) => match note {
                        Some(note) => command_path(&id, Command::ReleaseNote(note)),
                        None => command_path(&id, Command::Release),
                    },
                    (Some(relayed), Some(version), Some(hold_id), Some(reason)) => command_path(
                        &id,
                        json!({"release": {"version":version,"holdId":hold_id,"reason":reason,"relayed":relayed}}),
                    ),
                    _ => Err(
                        "operator merge holds require --relayed, --version, --hold-id and --reason"
                            .into(),
                    ),
                }
            }
        }
    }
}

/// Build the amend control request from an already-read brief.
///
/// `--hold-version` (deprecated alias `--version`) carries the task version for
/// the operator-owned merge-hold path, while `--brief-version` is the separate
/// brief concurrency guard for a plain amend. The hold path needs all four of
/// `--relayed`, `--hold-version`, `--hold-id` and `--reason` together.
#[expect(
    clippy::too_many_arguments,
    reason = "amend carries the relayed hold tuple plus the brief guard together"
)]
fn amend_command(
    id: &str,
    brief: String,
    relayed: Option<String>,
    hold_version: Option<i64>,
    deprecated_version: Option<i64>,
    hold_id: Option<String>,
    reason: Option<String>,
    brief_version: Option<u64>,
) -> Result<(Method, String, Option<Value>)> {
    if deprecated_version.is_some() {
        eprintln!(
            "warning: --version is deprecated for `nucleus amend`; use --hold-version for the merge-hold task version (--brief-version stays the brief guard)"
        );
    }
    if hold_version.is_some() && deprecated_version.is_some() {
        return Err("pass only --hold-version; --version is its deprecated alias".into());
    }
    let hold_version = hold_version.or(deprecated_version);
    match (relayed, hold_version, hold_id, reason) {
        (None, None, None, None) => {
            if let Some(version) = brief_version {
                command_path(id, json!({"amend": brief, "briefVersion": version}))
            } else {
                command_path(id, Command::Amend(brief))
            }
        }
        (Some(relayed), Some(version), Some(hold_id), Some(reason)) => command_path(
            id,
            json!({"amend": {"version":version,"holdId":hold_id,"reason":reason,"relayed":relayed,"brief":brief,"briefVersion":brief_version}}),
        ),
        _ => Err(
            "operator merge-hold amend needs --relayed, --hold-version, --hold-id and --reason together (brief on stdin); --hold-version is the task version from `next`, while --brief-version is the separate brief guard (--version is the deprecated alias of --hold-version)"
                .into(),
        ),
    }
}

impl TaskUpdateAction {
    fn request(self) -> Result<(Method, String, Option<Value>)> {
        match self {
            Self::DeclareAuthorModels {
                id,
                author_models,
                relayed,
            } => {
                if author_models.is_empty() {
                    return Err("Pass at least one --author-model provider/model flag.".into());
                }
                command_path(
                    &id,
                    json!({ "declareAuthorModels": author_models, "relayed": relayed }),
                )
            }
            Self::Amend {
                id,
                relayed,
                hold_version,
                version,
                hold_id,
                reason,
                brief_version,
            } => {
                let brief = stdin_brief()?;
                amend_command(
                    &id,
                    brief,
                    relayed,
                    hold_version,
                    version,
                    hold_id,
                    reason,
                    brief_version,
                )
            }
            Self::Hold { id, reason } => command_path(&id, Command::Hold(reason)),
            Self::Recheck { id, shard, version } => {
                shard_command_path(&id, shard, json!({ "recheck": version }))
            }
            Self::Promote { id } => command_path(&id, json!({ "promote": null })),
            Self::Demote { id } => command_path(&id, json!({ "demote": null })),
            Self::SetDependencies(args) => args.request(),
        }
    }
}

async fn control(endpoint: SocketAddr, action: Action) -> Result<()> {
    use Action as A;
    loopback(endpoint)?;
    let (key, actor) = control_caller()?;
    let action = resolve_mcp_token_action(endpoint, action, &key, actor.as_deref()).await?;
    let board_link = matches!(action, A::TaskQuery(TaskQueryAction::Ui { revoke: false }));
    let report = matches!(action, A::TaskQuery(TaskQueryAction::ReportGet { .. }));
    let (method, path, body) = match action {
        A::Planning(action) => action.request()?,
        A::TaskQuery(query) => query.request()?,
        A::TaskControl(task) => task.request()?,
        A::TaskUpdate(update) => update.request()?,
        _ => return Err("this command does not use the control API".into()),
    };
    send_control_response(
        request(endpoint, method, &path, &key, body, actor.as_deref())?,
        board_link,
        report,
    )
    .await
}

async fn send_control_response(
    builder: RequestBuilder,
    board_link: bool,
    report: bool,
) -> Result<()> {
    let (client, request) = builder.build_split();
    let request = request?;
    let bearer = request
        .headers()
        .get(header::AUTHORIZATION)
        .ok_or("missing authorization")?
        .to_str()?;
    let secret = bearer.trim_start_matches("Bearer ").to_owned();
    let response = client.execute(request).await?;
    print_control_response(response, board_link, report, &secret).await
}

async fn print_control_response(
    response: reqwest::Response,
    board_link: bool,
    report: bool,
    secret: &str,
) -> Result<()> {
    let status = response.status();
    if board_link && status == reqwest::StatusCode::NOT_FOUND {
        return Err("the engine is running without board assets".into());
    }
    let body = response.text().await?;
    let result: std::result::Result<Value, _> = serde_json::from_str(&body);
    if !status.is_success() {
        let detail = match &result {
            Ok(value) => value["error"]
                .as_str()
                .unwrap_or("engine command failed")
                .to_owned(),
            Err(_) if !body.trim().is_empty() => body.trim().to_owned(),
            Err(_) => format!("engine command failed ({status})"),
        }
        .replace(secret, "[redacted]");
        if let Ok(value) = &result
            && let Some(current) = value["currentRevision"].as_i64()
            && !detail.contains(&current.to_string())
        {
            return Err(format!("{detail} (current revision: {current})").into());
        }
        return Err(detail.into());
    }
    let result = result?;
    if board_link {
        println!("{}", result["url"].as_str().ok_or("invalid board link")?);
    } else if report {
        println!(
            "{}",
            result["delivery"]["summary"]
                .as_str()
                .ok_or("invalid report summary")?
        );
        if !result["lane"].is_null() {
            println!(
                "\nLane {} v{}\n\n{}",
                result["lane"]["key"].as_str().ok_or("invalid lane key")?,
                result["lane"]["version"]
                    .as_u64()
                    .ok_or("invalid lane version")?,
                result["lane"]["document"]
                    .as_str()
                    .ok_or("invalid lane document")?
            );
        }
    } else {
        println!("{}", serde_json::to_string_pretty(&result)?);
    }
    Ok(())
}

fn command_path(
    id: &str,
    command: impl serde::Serialize,
) -> Result<(Method, String, Option<Value>)> {
    Ok((
        Method::POST,
        format!("/v1/tasks/{}/commands", task_segment(id)?),
        Some(serde_json::to_value(command)?),
    ))
}

fn shard_command_path(
    id: &str,
    shard: Option<i64>,
    command: impl serde::Serialize,
) -> Result<(Method, String, Option<Value>)> {
    let (method, mut path, body) = command_path(id, command)?;
    if let Some(shard) = shard {
        use std::fmt::Write as _;
        write!(path, "?shard={shard}")?;
    }
    Ok((method, path, body))
}

/// The `report` help. Each body comes from the shape `nucleus-core` accepts, so the
/// help cannot drift from what the engine parses.
fn report_help() -> String {
    use std::fmt::Write as _;

    let rows = [
        (
            "work",
            ReportKind::Work {
                url: None,
                head: None,
            },
        ),
        ("base_failure", ReportKind::BaseFailure { base_head: None }),
        (
            "review",
            ReportKind::Review {
                decision: Review::Approve,
                head: None,
            },
        ),
        (
            "review",
            ReportKind::Review {
                decision: Review::Changes,
                head: None,
            },
        ),
        (
            "report_ready",
            ReportKind::ReportReady {
                lane: None,
                head: None,
            },
        ),
        ("question", ReportKind::Question),
        ("blocked", ReportKind::Blocked),
        ("error", ReportKind::Error),
    ];
    let mut text = String::from(
        "Send a run report as JSON from stdin. Use the shape your assignment names.\n\nBodies, one object per report:\n",
    );
    for (label, kind) in rows {
        let _ = writeln!(text, "  {label:<13} {}", kind.example());
    }
    text.push_str(
        "\nSend code_changed:false only for an unchanged head that needed no code change; never after changing code.\nReport-only lanes add artifact {key, version, digest} to report_ready.\nExit status zero means accepted. Retry the identical JSON after a transport failure.",
    );
    text
}

/// What a run ticket can do instead of a control command. A role shell carries its ticket as a
/// `--ticket` path, not an environment variable, so a missing control key names this route too.
fn run_ticket_route() -> String {
    format!(
        "a run ticket cannot make this control command, so use {} with the ticket",
        TICKET_COMMANDS.join(", ")
    )
}

fn control_key_for_caller() -> Result<[u8; 32]> {
    control_key(CONTROL_KEY).map_err(|error| format!("{error}; {}", run_ticket_route()).into())
}

fn run_ticket_present() -> bool {
    env::var_os("NUCLEUS_CONTINUATION_TICKET").is_some()
        || env::var_os("NUCLEUS_TICKET").is_some_and(|path| Path::new(&path).exists())
}

fn control_caller() -> Result<([u8; 32], Option<String>)> {
    let actor = env::var("T3CODE_THREAD_ID").unwrap_or_default();
    let host = env::var("T3CODE_DESKTOP_HOST_SCOPE").unwrap_or_default();
    // Without the machine-local T3 caller credential, the control key identifies the caller.
    if env::var_os(T3_CALLER_KEY).is_none() || (actor.trim().is_empty() && host.trim().is_empty()) {
        if env::var_os(CONTROL_KEY).is_none() && run_ticket_present() {
            return Err(run_ticket_route().into());
        }
        return Ok((control_key_for_caller()?, None));
    }
    if actor.trim().is_empty() || host.trim().is_empty() {
        return Err("T3 caller identity requires the host's thread ID and desktop scope".into());
    }
    if run_ticket_present() {
        return Err(run_ticket_route().into());
    }
    Ok((control_key(T3_CALLER_KEY)?, Some(actor.trim().into())))
}

fn request(
    endpoint: SocketAddr,
    method: Method,
    path: &str,
    key: &[u8; 32],
    body: Option<Value>,
    t3_actor: Option<&str>,
) -> Result<RequestBuilder> {
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_mins(1))
        .build()?;
    let mut credential = header::HeaderValue::from_str(&format!("Bearer {}", hex::encode(key)))?;
    credential.set_sensitive(true);
    let request = client
        .request(method, format!("http://{endpoint}{path}"))
        .header(header::AUTHORIZATION, credential);
    let request = if let Some(actor) = t3_actor {
        request.header("x-nucleus-t3-caller", actor)
    } else {
        request
    };
    let request = match body {
        Some(body) => request.json(&body),
        None => request,
    };
    Ok(request)
}

fn parse_phase(value: &str) -> std::result::Result<Phase, String> {
    if value == "work" {
        return Ok(Phase::Working);
    }
    serde_json::from_value(Value::String(value.into())).map_err(|_| "expected a task phase".into())
}

fn secret(name: &str) -> Result<String> {
    env::var(name).map_err(|_| format!("set {name}").into())
}

fn control_key(name: &str) -> Result<[u8; 32]> {
    let mut key = [0; 32];
    hex::decode_to_slice(secret(name)?, &mut key)
        .map_err(|_| format!("{name} must contain 64 hex digits"))?;
    Ok(key)
}

fn parse_endpoint(raw: &str) -> std::result::Result<SocketAddr, String> {
    if let Ok(address) = raw.parse::<SocketAddr>() {
        return Ok(address);
    }
    let candidate = raw.strip_prefix("http://").map_or(raw, |rest| {
        rest.strip_suffix("/mcp")
            .or_else(|| rest.strip_suffix('/'))
            .unwrap_or(rest)
    });
    if let Ok(address) = candidate.parse::<SocketAddr>() {
        return Ok(address);
    }
    if let Some(port) = candidate.strip_prefix("localhost:")
        && let Ok(port) = port.parse::<u16>()
    {
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    Err(format!(
        "invalid local endpoint '{raw}'; expected HOST:PORT or http://127.0.0.1:PORT/mcp"
    ))
}

fn loopback(address: SocketAddr) -> Result<()> {
    if address.ip().is_loopback() && address.port() != 0 {
        Ok(())
    } else {
        Err("use an explicit local loopback address and port".into())
    }
}

fn segment(value: &str) -> Result<&str> {
    if !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        Ok(value)
    } else {
        Err("invalid task or run ID".into())
    }
}

fn task_segment(value: &str) -> Result<Cow<'_, str>> {
    if !value.contains('#') {
        if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Ok(Cow::Owned(format!("%23{value}")));
        }
        return segment(value).map(Cow::Borrowed);
    }
    if !value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/' | b'#')
    }) {
        return Err("invalid task reference. Use repo#N.".into());
    }
    Ok(Cow::Owned(value.replace('/', "%2F").replace('#', "%23")))
}

fn stdin_brief() -> Result<String> {
    read_brief(io::stdin().lock())
}

fn read_brief(mut source: impl Read) -> Result<String> {
    let mut bytes = Vec::new();
    source
        .by_ref()
        .take(u64::try_from(MAX_BRIEF_BYTES)?)
        .read_to_end(&mut bytes)?;
    // Count remaining input without retaining it, so the refusal gives the actual size.
    let tail = usize::try_from(io::copy(&mut source, &mut io::sink())?)?;
    check_brief_size(bytes.len() + tail)?;
    Ok(String::from_utf8(bytes)?)
}

fn from_reader<T: DeserializeOwned>(source: impl Read) -> Result<T> {
    Ok(serde_json::from_slice(&read(source)?)?)
}

fn read(source: impl Read) -> Result<Vec<u8>> {
    read_with_limit(source, MAX_INPUT)
}

fn read_with_limit(source: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    source.take(limit + 1).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len())? > limit {
        return Err("input exceeds the size limit".into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        future::{Future, pending},
        os::{fd::OwnedFd, unix::process::ExitStatusExt},
        path::{Path, PathBuf},
        sync::Arc,
        time::Duration,
    };

    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    use nucleus_store::{EngineSettings, Hosts, SettingsFile, T3Settings};
    use tokio::{
        process::Command,
        sync::{Barrier, Notify},
        time::timeout,
    };

    use super::{CONTROL_KEY, MAX_BRIEF_BYTES, T3_CALLER_KEY, TcpListener, read_brief, serve};

    const KEY: [u8; 32] = [0xab; 32];
    const T3_BEARER: &str = "NUCLEUS_ENGINE_T3_BEARER";
    const T3_ENDPOINT: &str = "http://127.0.0.1:9/";

    pub(super) struct ServeFixture {
        pub(super) listener: TcpListener,
        pub(super) probe: Arc<ServeProbe>,
    }

    pub(super) struct ServeProbe {
        ready: Barrier,
        stop: Notify,
        stopping_task: Option<&'static str>,
        panic_message: Option<&'static str>,
        hang_watcher: bool,
        hang_launcher: bool,
        stall_entered: Notify,
        running: PathBuf,
    }

    pub(super) fn hold_launcher(probe: Option<&ServeProbe>) {
        if let Some(probe) = probe.filter(|probe| probe.hang_launcher) {
            probe.stall_entered.notify_one();
            hang();
        }
    }

    fn hang() -> ! {
        loop {
            std::thread::park();
        }
    }

    pub(super) async fn controlled_task(
        production: impl Future<Output = ()> + Send,
        probe: Option<Arc<ServeProbe>>,
        role: &'static str,
    ) {
        let Some(probe) = probe else {
            return production.await;
        };
        // Keep the production future owned until this task drops. The directory
        // also checks cleanup after a process exit that skips destructors.
        let _task = (
            production,
            tempfile::Builder::new()
                .prefix(role)
                .tempdir_in(&probe.running)
                .unwrap(),
        );
        probe.ready.wait().await;
        if role == "watcher" && probe.hang_watcher {
            probe.stall_entered.notify_one();
            hang();
        }
        if probe.stopping_task != Some(role) {
            pending::<()>().await;
        }
        probe.stop.notified().await;
        if let Some(message) = probe.panic_message {
            panic!("{message}");
        }
    }

    #[test]
    fn serve_exits_and_reaps_background_tasks() {
        const CHILD_HOME: &str = "NUCLEUS_TEST_SERVE_HOME";
        const CASE: &str = "NUCLEUS_TEST_SERVE_CASE";
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        if let Some(home) = env::var_os(CHILD_HOME) {
            let _profile_lock =
                runtime.block_on(serve_fixture(Path::new(&home), &env::var(CASE).unwrap()));
            drop(runtime);
            super::serve_log::finish(true).unwrap();
            return;
        }

        runtime.block_on(async {
            for (case, code, disposition, diagnostic) in [
                (
                    "watcher-return",
                    Some(1),
                    b'F',
                    "host watcher stopped unexpectedly",
                ),
                ("watcher-panic", Some(1), b'F', "host watcher stopped"),
                ("scheduler-panic", Some(1), b'F', "scheduler stopped"),
                ("signal", Some(0), b'C', "shutting down on SIGTERM"),
                ("stalled-watcher", None, b'R', "Active work: host watcher"),
                (
                    "stalled-launcher",
                    None,
                    b'R',
                    "Active work: refreshing installed launchers",
                ),
            ] {
                let home = tempfile::tempdir().unwrap();
                // This covers fixture startup on a busy host as well as the shutdown deadline.
                let output = timeout(
                    Duration::from_secs(30),
                    Command::new(env::current_exe().unwrap())
                        .args(["--exact", "tests::serve_exits_and_reaps_background_tasks"])
                        .env(CHILD_HOME, home.path().canonicalize().unwrap())
                        .env(CASE, case)
                        .env(CONTROL_KEY, hex::encode(KEY))
                        .env(T3_CALLER_KEY, hex::encode([0x12; 32]))
                        .env(T3_BEARER, "fixture-bearer")
                        .env("NUCLEUS_ENGINE_GITHUB_TOKEN", "fixture-token")
                        .env_remove("NUCLEUS_ENGINE_T3_RUNTIME_DESCRIPTOR")
                        .env_remove("NUCLEUS_RUST_NATIVE_INBOX")
                        .kill_on_drop(true)
                        .output(),
                )
                .await
                .unwrap_or_else(|_| panic!("serve did not exit for {case}"))
                .unwrap();
                let log = String::from_utf8_lossy(&output.stderr);
                assert_eq!(output.status.code(), code, "{case}: {log}");
                if code.is_none() {
                    assert_eq!(
                        output.status.signal(),
                        Some(Signal::SIGKILL as i32),
                        "{case}: {log}"
                    );
                    assert!(
                        log.contains("still shutting down on SIGTERM after 1s, limit 5s"),
                        "{case}: {log}"
                    );
                }
                let ending = log.lines().find(|line| line.contains(diagnostic));
                let ending = ending.unwrap_or_else(|| panic!("{case}: {log}"));
                if case.ends_with("-panic") {
                    assert!(ending.contains(&format!("fixture {case}")), "{log}");
                }
                assert_eq!(
                    fs::read(home.path().join("serve.last-run")).unwrap()[0],
                    disposition,
                    "{case}: {log}"
                );
                assert_eq!(
                    fs::read_dir(home.path().join("running-tasks"))
                        .unwrap()
                        .next()
                        .is_none(),
                    case != "stalled-watcher",
                    "{case}: background task cleanup"
                );
            }
        });
    }

    async fn serve_fixture(home: &Path, case: &str) -> Arc<OwnedFd> {
        let settings = SettingsFile::open(home).unwrap();
        let engine = settings.read::<EngineSettings>().unwrap();
        settings
            .configure(&engine, |engine| engine.enabled = true)
            .unwrap();
        let hosts = settings.read::<Hosts>().unwrap();
        settings
            .edit(&hosts.revision, |hosts: &mut Hosts| {
                hosts.t3 = Some(T3Settings {
                    endpoint: T3_ENDPOINT.parse().unwrap(),
                    credential_ref: T3_BEARER.into(),
                });
                Ok(())
            })
            .unwrap();
        let storage = settings.configured_storage().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let (stopping_task, panic_message) = match case {
            "watcher-return" => (Some("watcher"), None),
            "watcher-panic" => (Some("watcher"), Some("fixture watcher-panic")),
            "scheduler-panic" => (Some("scheduler"), Some("fixture scheduler-panic")),
            "signal" | "stalled-watcher" | "stalled-launcher" => (None, None),
            _ => panic!("unknown serve fixture {case}"),
        };
        let running = home.join("running-tasks");
        fs::create_dir(&running).unwrap();
        let probe = Arc::new(ServeProbe {
            ready: Barrier::new(3),
            stop: Notify::new(),
            stopping_task,
            panic_message,
            hang_watcher: case == "stalled-watcher",
            hang_launcher: case == "stalled-launcher",
            stall_entered: Notify::new(),
            running,
        });
        let drive = async {
            let health = super::t3_setup::engine_health(endpoint, &KEY)
                .await
                .unwrap();
            assert_eq!(health["engine"]["t3Endpoint"], T3_ENDPOINT);
            assert_eq!(
                health["engine"]["databaseRoot"],
                storage.database().path().to_str().unwrap()
            );
            assert_eq!(health["lanes"]["t3"]["depth"], 0);
            probe.ready.wait().await;
            if probe.hang_launcher || probe.hang_watcher {
                probe.stall_entered.notified().await;
            }
            if stopping_task.is_some() {
                probe.stop.notify_one();
            } else {
                kill(Pid::this(), Signal::SIGTERM).unwrap();
            }
        };
        let (result, ()) = tokio::join!(
            Box::pin(serve(
                endpoint,
                Some(home),
                Some("fixture-provider".into()),
                None,
                "fixture-operator".into(),
                None,
                Some(ServeFixture {
                    listener,
                    probe: Arc::clone(&probe)
                }),
            )),
            drive,
        );
        result.unwrap()
    }

    #[test]
    fn brief_stdin_preserves_the_limit_and_counts_the_entire_oversized_input() {
        let exact = "é".repeat(MAX_BRIEF_BYTES / 2);
        assert_eq!(read_brief(exact.as_bytes()).unwrap(), exact);
        let oversized = format!("{exact} 🦀\n");
        assert_eq!(
            read_brief(oversized.as_bytes()).unwrap_err().to_string(),
            "brief is 65542 UTF-8 bytes and exceeds the 65536-byte limit"
        );
    }

    #[test]
    fn cancel_and_answer_use_the_same_task_references() {
        use super::{Action, Cli};
        use clap::Parser;

        for (reference, segment) in [
            ("t-fixture", "t-fixture"),
            ("334", "%23334"),
            ("#334", "%23334"),
            ("fixture#334", "fixture%23334"),
            ("owner/fixture#334", "owner%2Ffixture%23334"),
        ] {
            for args in [
                vec!["nucleus", "cancel", reference],
                vec!["nucleus", "answer", reference, "retry"],
                // The task hold release shares its name with the engine release verbs.
                vec!["nucleus", "release", reference],
            ] {
                let Action::TaskControl(command) = Cli::try_parse_from(args).unwrap().action else {
                    panic!("expected a task command");
                };
                let (_, path, _) = command.request().unwrap();
                assert_eq!(path, format!("/v1/tasks/{segment}/commands"));
            }
        }
    }

    #[test]
    fn shard_flags_parse_and_are_transmitted_for_all_three_commands() {
        use super::{Action, Cli, TaskControlAction, TaskUpdateAction, shard_command_path};
        use clap::Parser;
        let cases = [
            vec!["nucleus", "answer", "repo#1", "--shard", "2", "retry"],
            vec!["nucleus", "move", "repo#1", "working", "--shard", "2"],
            vec![
                "nucleus",
                "recheck",
                "repo#1",
                "--version",
                "7",
                "--shard",
                "2",
            ],
        ];
        for args in cases {
            let cli = Cli::try_parse_from(args).unwrap();
            let (shard, command) = match cli.action {
                Action::TaskControl(TaskControlAction::Answer { shard, answer, .. }) => (
                    shard,
                    serde_json::to_value(nucleus_core::Command::Answer(answer.into())).unwrap(),
                ),
                Action::TaskControl(TaskControlAction::Move { shard, phase, .. }) => (
                    shard,
                    serde_json::to_value(nucleus_core::Command::Move(phase)).unwrap(),
                ),
                Action::TaskUpdate(TaskUpdateAction::Recheck { shard, version, .. }) => {
                    (shard, serde_json::json!({"recheck":version}))
                }
                _ => panic!("expected a shard command"),
            };
            let (_, path, body) = shard_command_path("repo#1", shard, &command).unwrap();
            assert!(path.ends_with("?shard=2"));
            assert_eq!(body.unwrap(), command);
        }
        assert!(
            Cli::try_parse_from(["nucleus", "answer", "repo#1", "retry", "--shard", "2"]).is_ok()
        );
    }

    #[test]
    fn amend_plain_and_brief_version_build_plain_requests() {
        use super::amend_command;
        let (_, _, plain) =
            amend_command("repo#1", "brief".into(), None, None, None, None, None, None).unwrap();
        assert_eq!(plain.unwrap(), serde_json::json!({"amend": "brief"}));
        let (_, _, guarded) = amend_command(
            "repo#1",
            "brief".into(),
            None,
            None,
            None,
            None,
            None,
            Some(3),
        )
        .unwrap();
        assert_eq!(
            guarded.unwrap(),
            serde_json::json!({"amend": "brief", "briefVersion": 3})
        );
    }

    #[test]
    fn amend_hold_version_and_deprecated_version_build_hold_requests() {
        use super::amend_command;
        for hold_version in [Some(7), None] {
            let (version, deprecated) = if hold_version.is_some() {
                (hold_version, None)
            } else {
                (None, Some(7))
            };
            let (_, _, body) = amend_command(
                "repo#1",
                "brief".into(),
                Some("exact words".into()),
                version,
                deprecated,
                Some("hold-1".into()),
                Some("reason".into()),
                None,
            )
            .unwrap();
            assert_eq!(
                body.unwrap(),
                serde_json::json!({"amend": {"version": 7, "holdId": "hold-1", "reason": "reason", "relayed": "exact words", "brief": "brief", "briefVersion": null}})
            );
        }
    }

    #[test]
    fn amend_partial_hold_flags_name_the_merge_hold_path() {
        use super::amend_command;
        for (relayed, hold_version, hold_id, reason) in [
            (Some("exact words".into()), None, None, None),
            (None, Some(7), Some("hold-1".into()), Some("reason".into())),
            (
                Some("exact words".into()),
                Some(7),
                None,
                Some("reason".into()),
            ),
            (
                Some("exact words".into()),
                Some(7),
                Some("hold-1".into()),
                None,
            ),
        ] {
            let error = amend_command(
                "repo#1",
                "brief".into(),
                relayed,
                hold_version,
                None,
                hold_id,
                reason,
                None,
            )
            .unwrap_err()
            .to_string();
            assert!(
                error.contains("--relayed")
                    && error.contains("--hold-version")
                    && error.contains("--hold-id")
                    && error.contains("--reason")
                    && error.contains("--brief-version"),
                "unexpected error: {error}"
            );
        }
    }

    #[test]
    fn amend_version_alone_names_the_hold_path_and_the_brief_guard() {
        use super::amend_command;
        // The exact mistake from the report: the planner means the brief version
        // but reaches for `--version`, which selects the merge-hold path.
        let error = amend_command(
            "repo#1",
            "brief".into(),
            None,
            None,
            Some(3),
            None,
            None,
            None,
        )
        .unwrap_err()
        .to_string();
        for flag in [
            "--relayed",
            "--hold-version",
            "--hold-id",
            "--reason",
            "--brief-version",
        ] {
            assert!(error.contains(flag), "error names {flag}: {error}");
        }
    }

    #[test]
    fn amend_conflicting_hold_versions_are_refused() {
        use super::amend_command;
        let error = amend_command(
            "repo#1",
            "brief".into(),
            Some("exact words".into()),
            Some(7),
            Some(7),
            Some("hold-1".into()),
            Some("reason".into()),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("--hold-version"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn amend_hold_flags_parse_with_the_new_and_deprecated_spelling() {
        use super::{Action, Cli, TaskUpdateAction};
        use clap::Parser;
        let cli = Cli::try_parse_from([
            "nucleus",
            "amend",
            "repo#1",
            "--relayed",
            "exact words",
            "--hold-version",
            "7",
            "--hold-id",
            "hold-1",
            "--reason",
            "reason",
        ])
        .unwrap();
        let Action::TaskUpdate(TaskUpdateAction::Amend { hold_version, .. }) = cli.action else {
            panic!("expected an amend command");
        };
        assert_eq!(hold_version, Some(7));
        // The deprecated `--version` spelling still parses so existing callers keep working.
        let cli = Cli::try_parse_from([
            "nucleus",
            "amend",
            "repo#1",
            "--relayed",
            "exact words",
            "--version",
            "7",
            "--hold-id",
            "hold-1",
            "--reason",
            "reason",
        ])
        .unwrap();
        let Action::TaskUpdate(TaskUpdateAction::Amend { version, .. }) = cli.action else {
            panic!("expected an amend command");
        };
        assert_eq!(version, Some(7));
    }
}
