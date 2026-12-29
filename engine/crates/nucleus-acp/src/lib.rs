//! The model-free Nucleus ACP agent. Stdio is reserved for ACP frames.

#![cfg_attr(
    not(test),
    warn(clippy::unwrap_used, clippy::allow_attributes, clippy::unreachable)
)]

mod client;
mod inbox;
mod presentation;
mod recovery;

use std::{
    collections::{BTreeMap, VecDeque},
    env, io,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use client::{Failure, ServiceClient};
use nucleus_core::acp::SessionBinding;
use presentation::Presentation;
use recovery::Recovery;
pub use recovery::{connection_refused, ensure_launcher};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter},
    sync::{Mutex, mpsc},
    task::{JoinHandle, JoinSet},
};

const MODELS: [&str; 2] = ["nucleus", "nucleus-quiet"];
const MAX_ATTACHMENTS: usize = 8;
const MAX_DEFERRED_FRAMES: usize = 16;
const SESSION_NONCE_BYTES: usize = 16;
type Output = mpsc::UnboundedSender<Value>;
type SessionRequest = (Value, SessionAction);

struct Agent {
    output: Output,
    launch_cwd: Option<PathBuf>,
    sessions: BTreeMap<String, Session>,
    pending: BTreeMap<String, VecDeque<SessionRequest>>,
    attachments: JoinSet<Attachment>,
    structured: bool,
    recovery: Option<Arc<Recovery>>,
}

enum SessionAction {
    Open(Open),
    Prompt(String),
    SetModel(Option<&'static str>),
    Cancel,
}

struct Open {
    binding: Option<SessionBinding>,
    cwd: PathBuf,
    structured: bool,
}

struct Attachment {
    session_id: String,
    id: Value,
    outcome: Result<(Session, Vec<Value>), Failure>,
}

struct Session {
    client: Option<ServiceClient>,
    cwd: PathBuf,
    view: Arc<Mutex<Presentation>>,
    model: &'static str,
    structured: bool,
    turn: Option<Turn>,
}

struct Turn {
    id: Value,
    job: JoinHandle<()>,
    replies: Option<Arc<inbox::Replies>>,
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.job.abort();
    }
}

/// Serve the Nucleus ACP protocol on standard input and output.
/// A configured launcher can recover the engine at the named endpoint, or the
/// one its bindings use when no endpoint is named.
///
/// # Errors
/// Returns an error when startup, binding validation or stdio fails.
pub async fn run(endpoint: Option<SocketAddr>, ensure_launcher: Option<PathBuf>) -> io::Result<()> {
    let launch_cwd = env::current_dir().ok();
    if let Some(workspace) = &launch_cwd
        && let Ok(SessionBinding::Task(binding)) = client::binding(workspace)
        && let Some(scratch) = binding.scratch_dir
    {
        client::enter_scratch(workspace, &scratch).map_err(io::Error::other)?;
    }
    let (output, mut frames) = mpsc::unbounded_channel();
    let writer = async move {
        let mut stdout = BufWriter::new(tokio::io::stdout());
        while let Some(frame) = frames.recv().await {
            let mut bytes = serde_json::to_vec(&frame).map_err(io::Error::other)?;
            bytes.push(b'\n');
            stdout.write_all(&bytes).await?;
            stdout.flush().await?;
        }
        Ok::<_, io::Error>(())
    };
    tokio::pin!(writer);
    let recovery = ensure_launcher.map(|path| Arc::new(Recovery::new(endpoint, path)));
    let _watchdog = recovery.as_ref().map(Recovery::spawn_watchdog);
    let mut agent = Agent {
        output,
        launch_cwd,
        sessions: BTreeMap::new(),
        pending: BTreeMap::new(),
        attachments: JoinSet::new(),
        structured: env::var("NUCLEUS_ACP_TEXT_FALLBACK").as_deref() != Ok("1"),
        recovery,
    };
    let input = async {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Some(line) = line? else { break };
                    if !line.trim().is_empty() {
                        agent.receive(&line).await;
                    }
                }
                Some(attachment) = agent.attachments.join_next() => {
                    agent.attached(attachment.map_err(io::Error::other)?).await;
                }
            }
        }
        Ok::<_, io::Error>(())
    };
    tokio::select! {
        biased;
        written = &mut writer => return written,
        read = input => read?,
    }
    drop(agent);
    writer.await
}

impl Agent {
    async fn receive(&mut self, line: &str) {
        let Ok(frame) = serde_json::from_str::<Value>(line) else {
            error(&self.output, &Value::Null, -32700, "Invalid JSON.");
            return;
        };
        let method = frame["method"].as_str();
        if frame["jsonrpc"] == "2.0"
            && method.is_none()
            && let Some(session_id) = inbox::response_session(&frame)
        {
            if let Some(replies) = self
                .sessions
                .get(session_id)
                .and_then(|session| session.turn.as_ref())
                .and_then(|turn| turn.replies.as_ref())
            {
                replies.receive(&frame).await;
            }
            return;
        }
        if frame["jsonrpc"] != "2.0"
            || method.is_none()
            || frame
                .get("id")
                .is_some_and(|id| !id.is_string() && !id.is_number() && !id.is_null())
        {
            error(&self.output, &Value::Null, -32600, "Invalid ACP request.");
            return;
        }
        let method = method.expect("checked method");
        let params = &frame["params"];
        let session_id = params["sessionId"].as_str().unwrap_or_default();
        let Some(id) = frame
            .get("id")
            .or((method == "session/cancel").then_some(&Value::Null))
        else {
            return;
        };
        let action = match method {
            "session/new" | "session/load" => {
                match self.prepare_open(params, method == "session/load") {
                    Ok((session_id, open)) => {
                        self.route(&session_id, (id.clone(), SessionAction::Open(open)))
                            .await;
                        return;
                    }
                    Err(failure) => return error(&self.output, id, -32000, &failure.to_string()),
                }
            }
            "session/cancel" => SessionAction::Cancel,
            "session/prompt" => SessionAction::Prompt(prompt_text(&params["prompt"])),
            "session/set_model" => SessionAction::SetModel(
                MODELS.into_iter().find(|model| params["modelId"] == *model),
            ),
            "initialize" => return self.initialize(id, params),
            "authenticate" => return result(&self.output, id, json!({})),
            _ => return error(&self.output, id, -32601, "ACP method is unavailable."),
        };
        self.route(session_id, (id.clone(), action)).await;
    }

    async fn route(&mut self, session_id: &str, request: SessionRequest) {
        let Some(queue) = self.pending.get_mut(session_id) else {
            self.dispatch(session_id, request).await;
            return;
        };
        // The attachment started with no active turn. Only earlier deferred
        // work can make a cancel meaningful, and consecutive cancels coalesce.
        // Keep room for a final cancel even when the queue is full.
        if matches!(request.1, SessionAction::Cancel) {
            if queue
                .back()
                .is_some_and(|(_, action)| !matches!(action, SessionAction::Cancel))
            {
                queue.push_back(request);
            }
        } else if queue.len() < MAX_DEFERRED_FRAMES {
            queue.push_back(request);
        } else {
            error(
                &self.output,
                &request.0,
                -32000,
                "Too many requests are waiting for this session to attach.",
            );
        }
    }

    async fn dispatch(&mut self, session_id: &str, (id, action): SessionRequest) {
        match action {
            SessionAction::Open(open) => {
                if let Err(failure) = self.open(session_id, &id, open) {
                    error(&self.output, &id, -32000, &failure.to_string());
                }
            }
            SessionAction::Prompt(prompt) => self.prompt(&id, session_id, prompt),
            SessionAction::SetModel(model) => {
                let Some(session) = self.sessions.get_mut(session_id) else {
                    error(&self.output, &id, -32602, "The Nucleus session is unknown.");
                    return;
                };
                if let Some(model) = model {
                    session.model = model;
                    result(&self.output, &id, json!({}));
                } else {
                    error(&self.output, &id, -32602, "Unknown Nucleus model label.");
                }
            }
            SessionAction::Cancel => {
                if let Some(session) = self.sessions.get_mut(session_id)
                    && let Some(mut turn) = session.turn.take()
                {
                    turn.job.abort();
                    if (&mut turn.job)
                        .await
                        .is_err_and(|error| error.is_cancelled())
                    {
                        stop(&self.output, &turn.id, "cancelled");
                    }
                }
            }
        }
    }

    fn initialize(&mut self, id: &Value, params: &Value) {
        self.structured &= structured(&params["clientCapabilities"]) && structured(params);
        result(
            &self.output,
            id,
            json!({
                "protocolVersion":1,
                "agentCapabilities":{"loadSession":true},
                "agentInfo":{"name":"nucleus","title":"Nucleus","version":env!("CARGO_PKG_VERSION")},
                "authMethods":[]
            }),
        );
    }

    fn prepare_open(&self, params: &Value, loading: bool) -> Result<(String, Open), Failure> {
        let cwd = params["cwd"]
            .as_str()
            .map(PathBuf::from)
            .or_else(|| self.launch_cwd.clone())
            .ok_or(Failure::Binding)?;
        let (session_id, binding) = match client::binding(&cwd) {
            Ok(binding) => {
                let session_id =
                    bound_session_id(binding.id(), loading.then(|| &params["sessionId"]))?;
                (session_id, Some(binding))
            }
            Err(Failure::Missing) if !loading => (format!("unbound-{}", session_nonce()?), None),
            Err(error) => return Err(error),
        };
        let structured = self.structured && structured(params);
        Ok((
            session_id,
            Open {
                binding,
                cwd,
                structured,
            },
        ))
    }

    fn open(&mut self, session_id: &str, id: &Value, open: Open) -> Result<(), Failure> {
        if self
            .sessions
            .get(session_id)
            .is_some_and(Session::in_flight)
        {
            return Err(Failure::Refused(
                "This session already has a prompt in progress.".into(),
            ));
        }
        if open.binding.is_some() && self.pending.len() >= MAX_ATTACHMENTS {
            return Err(Failure::Refused(
                "Too many Nucleus sessions are attaching.".into(),
            ));
        }
        let client = open
            .binding
            .as_ref()
            .map(|binding| ServiceClient::new(binding, self.recovery.clone()))
            .transpose()?;
        let model = self
            .sessions
            .get(session_id)
            .map_or(MODELS[0], |session| session.model);
        let session = Session {
            client,
            cwd: open.cwd,
            view: Arc::new(Mutex::new(Presentation::default())),
            model,
            structured: open.structured,
            turn: None,
        };
        if session.client.is_none() {
            self.opened(session_id, id, session, Vec::new());
            return Ok(());
        }
        self.pending.insert(session_id.to_owned(), VecDeque::new());
        let session_id = session_id.to_owned();
        let id = id.clone();
        self.attachments.spawn(async move {
            let outcome = session
                .initial_updates()
                .await
                .map(|updates| (session, updates));
            Attachment {
                session_id,
                id,
                outcome,
            }
        });
        Ok(())
    }

    async fn attached(&mut self, attachment: Attachment) {
        let Attachment {
            session_id,
            id,
            outcome,
        } = attachment;
        let mut queue = self
            .pending
            .remove(&session_id)
            .expect("attachment has a pending queue");
        match outcome {
            Ok((session, updates)) => self.opened(&session_id, &id, session, updates),
            Err(failure) => error(&self.output, &id, -32000, &failure.to_string()),
        }
        while let Some(request) = queue.pop_front() {
            self.dispatch(&session_id, request).await;
            if let Some(next) = self.pending.get_mut(&session_id) {
                *next = queue;
                break;
            }
        }
    }

    fn opened(&mut self, session_id: &str, id: &Value, session: Session, updates: Vec<Value>) {
        let model = session.model;
        self.sessions.insert(session_id.to_owned(), session);
        result(
            &self.output,
            id,
            json!({
                "sessionId":session_id,
                "models":{"currentModelId":model,"availableModels":[
                    {"modelId":"nucleus","name":"Nucleus"},{"modelId":"nucleus-quiet","name":"Nucleus Quiet"}
                ]}
            }),
        );
        for update in updates {
            notify(&self.output, session_id, update);
        }
    }

    fn prompt(&mut self, id: &Value, session_id: &str, prompt: String) {
        let Some(session) = self.sessions.get_mut(session_id) else {
            error(&self.output, id, -32602, "The Nucleus session is unknown.");
            return;
        };
        let Some(mut client) = session.client.clone() else {
            error(
                &self.output,
                id,
                -32000,
                "Open a task with a binding minted by Nucleus.",
            );
            return;
        };
        if session.in_flight() {
            error(
                &self.output,
                id,
                -32602,
                "This session already has a prompt in progress.",
            );
            return;
        }
        if client.is_inbox() {
            session.turn = Some(inbox::prompt(
                client,
                &self.output,
                session_id,
                id,
                prompt == "ui",
            ));
            return;
        }
        let view = Arc::clone(&session.view);
        let structured = session.structured;
        let cwd = session.cwd.clone();
        let output = self.output.clone();
        let session_id = session_id.to_owned();
        let request = id.clone();
        let job = tokio::spawn(async move {
            if let Err(failure) = task_prompt(
                &mut client,
                &view,
                &output,
                &session_id,
                structured,
                operator_text(&prompt),
                &cwd,
            )
            .await
            {
                error(&output, &request, -32000, &failure.to_string());
                return;
            }
            stop(&output, &request, "end_turn");
        });
        session.turn = Some(Turn {
            id: id.clone(),
            job,
            replies: None,
        });
    }
}

fn bound_session_id(binding_id: &str, requested: Option<&Value>) -> Result<String, Failure> {
    let Some(requested) = requested else {
        return Ok(format!("{binding_id}~{}", session_nonce()?));
    };
    let id = requested.as_str().ok_or(Failure::Binding)?;
    if id == binding_id
        || id
            .strip_prefix(binding_id)
            .and_then(|suffix| suffix.strip_prefix('~'))
            .is_some_and(|nonce| {
                nonce.len() == SESSION_NONCE_BYTES * 2
                    && nonce
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
    {
        Ok(id.to_owned())
    } else {
        Err(Failure::Binding)
    }
}

fn session_nonce() -> Result<String, Failure> {
    let mut random = [0; SESSION_NONCE_BYTES];
    getrandom::fill(&mut random).map_err(|_| Failure::Binding)?;
    Ok(hex::encode(random))
}

impl Session {
    async fn initial_updates(&self) -> Result<Vec<Value>, Failure> {
        let client = self.client.as_ref().expect("bound session attachment");
        if client.is_inbox() {
            client.inbox().await?;
            return Ok(Vec::new());
        }
        let detail = attach(client).await?;
        Ok(self
            .view
            .lock()
            .await
            .update(&detail, self.structured, false))
    }

    fn in_flight(&self) -> bool {
        self.turn
            .as_ref()
            .is_some_and(|turn| !turn.job.is_finished())
    }
}

async fn attach(client: &ServiceClient) -> Result<client::Detail, Failure> {
    let mut last = Failure::Unavailable;
    for delay in [0, 1, 2, 4, 8, 15] {
        if delay > 0 {
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
        match client.detail().await {
            Err(error @ (Failure::Unavailable | Failure::Engine(_))) => last = error,
            result => return result,
        }
    }
    Err(last)
}

async fn task_prompt(
    client: &mut ServiceClient,
    view: &Mutex<Presentation>,
    output: &Output,
    session: &str,
    structured: bool,
    prompt: &str,
    cwd: &std::path::Path,
) -> Result<(), Failure> {
    // T3 ACP supplies text without authenticated author metadata. Its only
    // special text is a read-only hold bound to a recorded preparation.
    if matches!(client.renew_task_reader(cwd), Ok(false)) {
        return Ok(());
    }
    // A first-read outage must not release the parent before the hold is read.
    let detail = attach(client).await?;
    let updates = {
        let mut view = view.lock().await;
        let replay = !std::mem::replace(&mut view.prompt_seen, true);
        view.update(&detail, structured, replay)
    };
    for update in updates {
        notify(output, session, update);
    }
    if !detail.holds(prompt) {
        return Ok(());
    }
    let mut delay = 1;
    loop {
        let result = async {
            let mut stream = client.stream().await?;
            loop {
                stream.next().await?;
                let detail = client.detail().await?;
                for update in view.lock().await.update(&detail, structured, false) {
                    notify(output, session, update);
                }
                if !detail.holds(prompt) {
                    return Ok(());
                }
                delay = 1;
            }
        }
        .await;
        match result {
            Err(
                error @ (Failure::Unavailable
                | Failure::Engine(_)
                | Failure::Unauthorized
                | Failure::Refused(_)),
            ) => {
                if matches!(error, Failure::Unauthorized)
                    && matches!(client.renew_task_reader(cwd), Ok(false))
                {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_secs(delay)).await;
                delay = (delay * 2).min(30);
            }
            result => return result,
        }
    }
}

fn prompt_text(prompt: &Value) -> String {
    if let Some(text) = prompt.as_str() {
        return text.to_owned();
    }
    prompt
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn operator_text(text: &str) -> &str {
    text.rsplit_once("</user_request>")
        .and_then(|(before, _)| before.rsplit_once("<user_request>"))
        .map_or(text, |(_, request)| request)
        .trim()
}

fn structured(params: &Value) -> bool {
    ["structuredUpdates", "plan", "toolCalls"]
        .iter()
        .all(|key| params[*key] != false)
        && params["_meta"]["structuredUpdates"] != false
}

fn notify(output: &Output, session: &str, update: Value) {
    let mut frame =
        json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":session}});
    frame["params"]["update"] = update;
    let _ = output.send(frame);
}

fn result(output: &Output, id: &Value, value: Value) {
    let mut frame = json!({"jsonrpc":"2.0","id":id});
    frame["result"] = value;
    let _ = output.send(frame);
}

fn error(output: &Output, id: &Value, code: i32, message: &str) {
    let _ = output.send(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}));
}

fn stop(output: &Output, id: &Value, reason: &str) {
    result(output, id, json!({"stopReason":reason}));
}

/// Run the task prompt handler against an authenticated loopback service.
///
/// # Errors
/// Returns an error if the fixture client cannot attach or follow its task.
#[cfg(feature = "loopback-fixture")]
#[doc(hidden)]
pub async fn fixture_task_prompt(
    binding: nucleus_core::acp::Binding,
    cwd: &std::path::Path,
    prompt: &str,
    output: &mpsc::UnboundedSender<Value>,
) -> io::Result<()> {
    let session = binding.session_id.clone();
    let mut client = ServiceClient::new(&nucleus_core::acp::SessionBinding::Task(binding), None)
        .map_err(io::Error::other)?;
    task_prompt(
        &mut client,
        &Mutex::new(Presentation::default()),
        output,
        &session,
        true,
        prompt,
        cwd,
    )
    .await
    .map_err(io::Error::other)
}

#[cfg(test)]
mod reconnect_tests;

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn bound_sessions_get_fresh_ids_that_load_alongside_the_legacy_id() {
        let binding_id = "nucleus-fixture";
        let first = bound_session_id(binding_id, None).unwrap();
        let second = bound_session_id(binding_id, None).unwrap();
        assert_ne!(first, second);
        assert_ne!(first, binding_id);
        assert_ne!(second, binding_id);
        for id in [first.as_str(), second.as_str(), binding_id] {
            assert_eq!(bound_session_id(binding_id, Some(&json!(id))).unwrap(), id);
        }
    }

    #[test]
    fn bound_session_load_requires_the_exact_binding_and_a_valid_suffix() {
        let binding_id = "nucleus-fixture";
        let other = bound_session_id("nucleus-fixture-other", None).unwrap();
        for id in [
            json!(other),
            json!("nucleus-other"),
            json!(format!("{binding_id}~")),
            json!(format!("{binding_id}~{}", "a".repeat(31))),
            json!(format!("{binding_id}~{}", "a".repeat(33))),
            json!(format!("{binding_id}~{}", "A".repeat(32))),
            json!(format!("{binding_id}~{}", "g".repeat(32))),
            Value::Null,
        ] {
            assert!(
                matches!(
                    bound_session_id(binding_id, Some(&id)),
                    Err(Failure::Binding)
                ),
                "unexpectedly accepted {id}"
            );
        }
    }

    #[tokio::test]
    async fn set_model_requires_an_existing_session_and_does_not_leak_across_sessions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (output, mut frames) = mpsc::unbounded_channel();
        let mut agent = Agent {
            output,
            launch_cwd: Some(dir.path().to_path_buf()),
            sessions: BTreeMap::new(),
            pending: BTreeMap::new(),
            attachments: JoinSet::new(),
            structured: true,
            recovery: None,
        };

        agent
            .receive(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "session/set_model",
                    "params": {"sessionId": "missing", "modelId": "nucleus-quiet"}
                })
                .to_string(),
            )
            .await;
        let unknown = frames.recv().await.expect("unknown session response");
        assert_eq!(unknown["id"], 1);
        assert_eq!(unknown["error"]["code"], -32602);
        assert_eq!(
            unknown["error"]["message"],
            "The Nucleus session is unknown."
        );

        agent
            .receive(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "session/new",
                    "params": {"cwd": dir.path()}
                })
                .to_string(),
            )
            .await;
        let first = frames.recv().await.expect("first session response");
        assert_eq!(first["result"]["models"]["currentModelId"], "nucleus");
        let first_id = first["result"]["sessionId"]
            .as_str()
            .expect("first session id")
            .to_owned();

        agent
            .receive(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "session/set_model",
                    "params": {"sessionId": &first_id, "modelId": "nucleus-quiet"}
                })
                .to_string(),
            )
            .await;
        let updated = frames.recv().await.expect("set_model response");
        assert_eq!(updated["id"], 3);
        assert_eq!(updated["result"], json!({}));
        assert_eq!(agent.sessions[&first_id].model, "nucleus-quiet");

        agent
            .receive(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "session/new",
                    "params": {"cwd": dir.path()}
                })
                .to_string(),
            )
            .await;
        let second = frames.recv().await.expect("second session response");
        assert_eq!(second["result"]["models"]["currentModelId"], "nucleus");
        let second_id = second["result"]["sessionId"]
            .as_str()
            .expect("second session id")
            .to_owned();
        assert_eq!(agent.sessions[&first_id].model, "nucleus-quiet");
        assert_eq!(agent.sessions[&second_id].model, "nucleus");

        agent
            .receive(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "session/set_model",
                    "params": {"sessionId": &first_id, "modelId": "unknown-model"}
                })
                .to_string(),
            )
            .await;
        let bad_model = frames.recv().await.expect("bad model response");
        assert_eq!(bad_model["id"], 5);
        assert_eq!(bad_model["error"]["code"], -32602);
        assert_eq!(
            bad_model["error"]["message"],
            "Unknown Nucleus model label."
        );
        assert_eq!(agent.sessions[&first_id].model, "nucleus-quiet");
    }
}
