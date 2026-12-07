use std::{
    io, thread,
    time::{Duration, Instant},
};

use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use nucleus_service::BackgroundWork;
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGTERM},
    iterator::Signals,
};
use tokio::sync::oneshot;

use crate::serve_log;

const LOG_AFTER: Duration = Duration::from_secs(1);
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(5);

/// Listen in the engine process on a thread that survives Tokio teardown.
pub(super) fn listen(work: BackgroundWork) -> io::Result<oneshot::Receiver<&'static str>> {
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])?;
    let (notify, received) = oneshot::channel();
    thread::Builder::new()
        .name("nucleus-shutdown".into())
        .spawn(move || {
            let Some(signal) = signals
                .forever()
                .next()
                .and_then(|n| Signal::try_from(n).ok())
            else {
                return;
            };
            let deadline = Instant::now() + SHUTDOWN_LIMIT;
            let _ = notify.send(signal.as_str());
            thread::sleep(LOG_AFTER);
            // Logging can itself block on a filesystem write. Keep the deadline independent.
            let _ = thread::Builder::new()
                .name("nucleus-shutdown-log".into())
                .spawn(move || log_pending(&work, signal));
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
            // The supervisor records the child's signal and exit. Leave the run
            // marked interrupted so startup reconciles from durable evidence.
            if kill(Pid::this(), Signal::SIGKILL).is_err() {
                std::process::exit(1);
            }
            // A successful kill can return before the signal is delivered.
            loop {
                thread::park();
            }
        })?;
    Ok(received)
}

fn log_pending(work: &BackgroundWork, signal: Signal) {
    let active = work.active();
    let pending = if active.is_empty() {
        "runtime teardown or other untracked work".to_owned()
    } else {
        active.join(", ")
    };
    serve_log::diagnostic_line(format_args!(
        "Nucleus engine still shutting down on {signal} after {}s, limit {}s. Active work: {pending}",
        LOG_AFTER.as_secs(),
        SHUTDOWN_LIMIT.as_secs()
    ));
}
