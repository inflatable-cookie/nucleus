use std::{
    error::Error,
    io::{self, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    net::TcpStream,
    process::Command,
    sync::Notify,
    task::JoinHandle,
    time::{Instant, sleep},
};

// Allow a brief listener gap during an ordinary engine roll.
const REFUSAL_GRACE: Duration = Duration::from_secs(2);
// Probe the local listener while a running ACP client sits idle between turns.
const WATCH_INTERVAL: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Whether an HTTP request failed to connect because the socket refused it.
#[must_use]
pub fn connection_refused(error: &reqwest::Error) -> bool {
    error.is_connect() && caused_by(error, io::ErrorKind::ConnectionRefused)
}

/// Whether a request found no engine to connect to. A timeout or a reset does
/// not show that the listener is gone.
pub(crate) fn connect_failed(error: &reqwest::Error) -> bool {
    error.is_connect() && !error.is_timeout() && !caused_by(error, io::ErrorKind::ConnectionReset)
}

fn caused_by(error: &reqwest::Error, kind: io::ErrorKind) -> bool {
    std::iter::successors(error.source(), |&cause| cause.source()).any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == kind)
    })
}

/// Run the installed provider launcher's existing engine startup path.
///
/// # Errors
/// Returns an error if the launcher fails or does not finish within 30 seconds.
pub async fn ensure_launcher(launcher: &Path) -> io::Result<()> {
    let running = Command::new(launcher)
        .arg("--ensure-only")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .status();
    if tokio::time::timeout(Duration::from_secs(30), running)
        .await??
        .success()
    {
        Ok(())
    } else {
        Err(io::Error::other(
            "the local engine did not report healthy; check the serve launcher and log",
        ))
    }
}

pub(crate) struct Recovery {
    /// The endpoint named on the command line. Without one, the launcher's
    /// engine is whichever one this process's bindings name.
    endpoint: Option<SocketAddr>,
    launcher: PathBuf,
    endpoint_ready: Notify,
    outage: Mutex<Outage>,
}

#[derive(Default)]
struct Outage {
    observed_endpoint: Option<SocketAddr>,
    last_observed: Option<Instant>,
    next_attempt: Option<Instant>,
    attempts: u32,
    running: Option<JoinHandle<()>>,
}

/// Keeps the idle engine watchdog running for the lifetime of an ACP agent.
pub(crate) struct Watchdog {
    task: JoinHandle<()>,
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.task.abort();
    }
}

enum WatchAction {
    WaitForEndpoint,
    Sleep(Duration),
    Probe(SocketAddr),
}

impl Recovery {
    pub(crate) fn new(endpoint: Option<SocketAddr>, launcher: PathBuf) -> Self {
        Self {
            endpoint,
            launcher,
            endpoint_ready: Notify::new(),
            outage: Mutex::default(),
        }
    }

    pub(crate) fn spawn_watchdog(self: &Arc<Self>) -> Watchdog {
        let recovery = Arc::clone(self);
        Watchdog {
            task: tokio::spawn(watch_loop(recovery)),
        }
    }

    pub(crate) fn watch(&self, endpoint: SocketAddr) {
        if self.endpoint.is_some() {
            return;
        }
        let mut outage = self.outage.lock().expect("engine recovery lock");
        if outage.observed_endpoint != Some(endpoint) {
            outage.observed_endpoint = Some(endpoint);
            self.endpoint_ready.notify_waiters();
        }
    }

    pub(crate) fn observe(&self, endpoint: SocketAddr, refused: bool) {
        if self.endpoint.is_some_and(|named| named != endpoint) {
            return;
        }
        let now = Instant::now();
        let mut outage = self.outage.lock().expect("engine recovery lock");
        if self.endpoint.is_none() && outage.observed_endpoint != Some(endpoint) {
            outage.observed_endpoint = Some(endpoint);
            self.endpoint_ready.notify_waiters();
        }
        outage.last_observed = Some(now);
        if !refused {
            outage.next_attempt = None;
            outage.attempts = 0;
            return;
        }
        if now < *outage.next_attempt.get_or_insert(now + REFUSAL_GRACE)
            || outage
                .running
                .as_ref()
                .is_some_and(|job| !job.is_finished())
        {
            return;
        }
        outage.attempts = outage.attempts.saturating_add(1);
        let attempt = outage.attempts;
        let delay = Duration::from_secs((1_u64 << attempt.min(5)).min(30));
        outage.next_attempt = Some(now + delay);
        let launcher = self.launcher.clone();
        outage.running = Some(tokio::spawn(async move {
            log_attempt(attempt, "started");
            match ensure_launcher(&launcher).await {
                Ok(()) => log_attempt(attempt, "healthy"),
                Err(error) => log_attempt(attempt, &error.to_string()),
            }
        }));
    }

    fn next_watch(&self) -> WatchAction {
        let now = Instant::now();
        let mut outage = self.outage.lock().expect("engine recovery lock");
        let Some(endpoint) = self.endpoint.or(outage.observed_endpoint) else {
            return WatchAction::WaitForEndpoint;
        };
        if outage
            .running
            .as_ref()
            .is_some_and(|job| !job.is_finished())
        {
            return WatchAction::Sleep(REFUSAL_GRACE);
        }
        if let Some(next) = outage.next_attempt {
            if now < next {
                return WatchAction::Sleep(next - now);
            }
            return WatchAction::Probe(endpoint);
        }
        let Some(last) = outage.last_observed else {
            outage.last_observed = Some(now);
            return WatchAction::Sleep(WATCH_INTERVAL);
        };
        let due = last + WATCH_INTERVAL;
        if now < due {
            WatchAction::Sleep(due - now)
        } else {
            WatchAction::Probe(endpoint)
        }
    }
}

async fn watch_loop(recovery: Arc<Recovery>) {
    loop {
        let notified = recovery.endpoint_ready.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        match recovery.next_watch() {
            WatchAction::WaitForEndpoint => notified.await,
            WatchAction::Sleep(delay) => sleep(delay).await,
            WatchAction::Probe(endpoint) => {
                let refused = probe_endpoint(endpoint).await;
                recovery.observe(endpoint, refused);
            }
        }
    }
}

/// Return `true` only when connecting to `endpoint` was actively refused.
async fn probe_endpoint(endpoint: SocketAddr) -> bool {
    match tokio::time::timeout(PROBE_TIMEOUT, TcpStream::connect(endpoint)).await {
        Ok(Err(error)) => error.kind() == io::ErrorKind::ConnectionRefused,
        Ok(Ok(_)) | Err(_) => false,
    }
}

fn log_attempt(attempt: u32, outcome: &str) {
    let event = serde_json::json!({
        "time": time::OffsetDateTime::now_utc().to_string(),
        "event": "engine_recovery",
        "attempt": attempt,
        "outcome": outcome,
    });
    let _ = io::stderr().write_all(format!("{event}\n").as_bytes());
}

#[cfg(test)]
mod tests;
