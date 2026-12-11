use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::observation::{ParentRun, ParentTurn, parent_row_matches, parent_thread};
use crate::{
    Binding, HostError, Projection, RowChildren, T3,
    launch::Method,
    message_id, row_activity,
    rpc::{Read, Reply, ThreadFence, closed_row},
    task_row::{DeliverySnooze, SnoozeUpdate},
    thread_snapshots::{ThreadRead, ThreadSnapshots},
};

/// Evidence about an uncertain first message.
pub enum ParentDeliveryEvidence {
    /// The task thread it creates exists.
    Delivered(Option<ParentRun>),
    Replace(Box<ParentWrite>),
    Absent,
}

/// Whether T3 could have delivered the write.
#[derive(Debug)]
pub enum ParentSendError {
    NotSent(HostError),
    Unknown(HostError),
    Rejected,
    InitialMessageRejected,
}

impl From<ParentSendError> for HostError {
    fn from(error: ParentSendError) -> Self {
        match error {
            ParentSendError::NotSent(cause) | ParentSendError::Unknown(cause) => cause,
            ParentSendError::Rejected | ParentSendError::InitialMessageRejected => Self::Uncertain,
        }
    }
}

/// Native mutation bound to the same project and checkout as the evidence.
pub struct ParentWrite {
    wire: FrozenParentWrite,
    fence: Option<ThreadFence>,
    turn: Option<ParentTurn>,
}

/// Immutable inputs to a parent mutation. Live authorization is prepared separately.
#[derive(Clone, Serialize, Deserialize)]
pub struct FrozenParentWrite {
    binding: Binding,
    method: Method,
    payload: Value,
    provider: String,
}

impl FrozenParentWrite {
    /// The command ID pinned in the native payload.
    #[must_use]
    pub fn command_id(&self) -> Option<&str> {
        self.payload["commandId"].as_str()
    }

    #[must_use]
    pub fn matches(&self, binding: &Binding, provider: &str) -> bool {
        self.binding == *binding && self.provider == provider
    }

    fn matches_checkout(&self, binding: &Binding, provider: &str) -> bool {
        self.binding.worktree_path == binding.worktree_path
            && self.binding.branch == binding.branch
            && self.provider == provider
    }

    /// The ID the message has on its thread.
    #[must_use]
    pub fn message_id(&self) -> Option<&str> {
        self.payload["messageId"]
            .as_str()
            .or_else(|| self.payload["initialMessage"]["messageId"].as_str())
    }

    #[must_use]
    pub fn prompt(&self) -> Option<&str> {
        if self.method == Method::Create {
            self.payload["initialMessage"]["text"].as_str()
        } else {
            self.payload["text"].as_str()
        }
    }

    /// Whether this write creates the task's thread, rather than writing to it.
    #[must_use]
    pub fn creates_thread(&self) -> bool {
        self.method == Method::Create
    }

    /// Advance a first message to fresh IDs. `thread_created` says T3 made the
    /// thread without the message, which then goes to it as its own command.
    pub fn replace_command(&mut self, thread_created: bool) -> Option<String> {
        let previous = self.command_id()?.to_owned();
        if thread_created && self.creates_thread() {
            let thread = self.payload["threadId"].as_str()?;
            let base = format!("{thread}-hold-acp-0:{}", self.provider);
            let command = successor_command(&base, &previous);
            let payload = dispatch_payload(thread, &self.provider, &command, self.prompt()?);
            self.payload = payload;
            self.method = Method::Continue;
            return Some(command);
        }
        let base = previous
            .split_once('~')
            .map_or(previous.as_str(), |(base, _)| base);
        let command = successor_command(base, &previous);
        self.payload["commandId"] = json!(command);
        let message = if self.creates_thread() {
            self.payload.get_mut("initialMessage")?
        } else {
            &mut self.payload
        };
        message["messageId"] = json!(message_id(&command));
        Some(command)
    }

    /// Send a recorded message to its existing thread again, under the same ID.
    #[must_use]
    pub fn resend(&self, turn: ParentTurn) -> ParentWrite {
        ParentWrite {
            wire: self.clone(),
            fence: None,
            turn: Some(turn),
        }
    }
}

impl ParentWrite {
    fn new(binding: &Binding, provider: &str, method: Method, payload: Value) -> Self {
        Self {
            wire: FrozenParentWrite {
                binding: binding.clone(),
                method,
                payload,
                provider: provider.into(),
            },
            fence: None,
            turn: None,
        }
    }

    #[must_use]
    pub const fn binding(&self) -> &Binding {
        &self.wire.binding
    }

    #[must_use]
    pub fn command_id(&self) -> Option<&str> {
        self.wire.command_id()
    }

    #[must_use]
    pub fn thread_id(&self) -> Option<&str> {
        self.wire.payload["threadId"].as_str()
    }

    #[must_use]
    pub const fn freeze(&self) -> &FrozenParentWrite {
        &self.wire
    }

    /// Whether this write creates the task's visible T3 thread.
    #[must_use]
    pub fn creates_thread(&self) -> bool {
        self.wire.creates_thread()
    }

    #[must_use]
    pub fn starts_turn(&self) -> bool {
        self.creates_thread() || self.wire.payload["type"] == "message.dispatch"
    }
}

/// A message to the existing task thread.
fn dispatch_payload(thread: &str, provider: &str, command: &str, prompt: &str) -> Value {
    json!({
        "type":"message.dispatch", "commandId":command, "threadId":thread,
        "messageId":message_id(command), "text":prompt, "attachments":[],
        "createdBy":"user", "creationSource":"server",
        "modelSelection":{"instanceId":provider,"model":"nucleus"},
        "dispatchMode":{"type":"queue_after_active"},
    })
}

fn successor_command(base: &str, previous: &str) -> String {
    format!("{base}~{}", fingerprint(previous))
}

fn fingerprint(value: &str) -> String {
    hex::encode(Sha256::digest(value))[..16].into()
}

fn unarchive_parent(
    binding: &Binding,
    provider: &str,
    thread: &str,
    sequence: u64,
    fence: ThreadFence,
) -> ParentWrite {
    let payload = json!({"type":"thread.unarchive", "threadId":thread, "commandId":format!("{thread}-unarchive-{sequence}")});
    let mut write = ParentWrite::new(binding, provider, Method::Continue, payload);
    write.fence = Some(fence);
    write
}

impl T3 {
    /// The task's first message, which also creates its thread. `previous` is the
    /// recorded command and whether it needs a successor.
    #[must_use]
    pub fn prepare_parent_launch(
        binding: &Binding,
        provider: &str,
        title: &str,
        prompt: &str,
        previous: Option<(&str, bool)>,
    ) -> ParentWrite {
        let thread = parent_thread(Path::new(&binding.worktree_path));
        let launch = format!("{thread}-launch");
        let command = match previous {
            Some((prior, false)) => prior.into(),
            Some((prior, true)) => successor_command(&launch, prior),
            None => launch,
        };
        ParentWrite::new(
            binding,
            provider,
            Method::Create,
            json!({
                "commandId":command, "threadId":thread, "projectId":binding.project_id,
                "title":title, "modelSelection":{"instanceId":provider,"model":"nucleus"},
                "runtimeMode":"full-access", "interactionMode":"default",
                "workspaceStrategy":{
                    "type":"existing_worktree", "worktreePath":binding.worktree_path,"branch":binding.branch,
                },
                "initialMessage":{"messageId":message_id(&command),"text":prompt,"attachments":[]}
            }),
        )
    }

    /// A re-sendable hold on a listed, idle thread. The same last run, prompt and
    /// attempt name the same command, so T3 delivers a repeated send once.
    #[must_use]
    pub fn prepare_parent_hold(
        binding: &Binding,
        provider: &str,
        prompt: &str,
        turn: ParentTurn,
        attempt: u32,
    ) -> ParentWrite {
        let thread = parent_thread(Path::new(&binding.worktree_path));
        let state = format!(
            "{}\0{prompt}\0{attempt}",
            turn.latest_run.as_deref().unwrap_or_default()
        );
        let command = format!("{thread}-hold-acp-0:{provider}~{}", fingerprint(&state));
        let mut write = ParentWrite::new(
            binding,
            provider,
            Method::Continue,
            dispatch_payload(&thread, provider, &command, prompt),
        );
        write.turn = Some(turn);
        write
    }

    /// Check a frozen first message against its thread and require a fresh read
    /// before replacing it. `earlier` names replaced sends that can still land.
    ///
    /// # Errors
    /// Returns an error when the observation or the frozen binding cannot be verified.
    pub async fn observe_parent_delivery(
        &self,
        frozen: &FrozenParentWrite,
        earlier: &[String],
        binding: &Binding,
        provider: &str,
        replace: bool,
    ) -> Result<ParentDeliveryEvidence, HostError> {
        use ParentDeliveryEvidence::{Absent, Delivered, Replace};
        let thread = parent_thread(Path::new(&binding.worktree_path));
        if !frozen.matches_checkout(binding, provider) || frozen.payload["threadId"] != thread {
            return Err(HostError::ParentBinding(
                "the recorded message names another thread, checkout, branch or provider",
            ));
        }
        let rebinding = frozen.binding.project_id != binding.project_id;
        let read = if replace {
            ThreadRead::Exact
        } else {
            ThreadRead::Observation
        };
        let (projection, fence) = self.observe_thread(binding, &thread, read).await.map_err(
            |error| match error {
                HostError::Binding(_) => HostError::ParentBinding(
                    "the thread snapshot disagrees with the registered project, checkout or branch",
                ),
                HostError::Uncertain => HostError::ParentObservation(
                    "no stable thread snapshot agrees with the held shell",
                ),
                HostError::Protocol => {
                    HostError::ParentObservation("T3 returned an invalid task thread snapshot")
                }
                other => other,
            },
        )?;
        let row = fence.row.as_deref();
        if row.is_some_and(|row| !closed_row(row) && !parent_row_matches(row, binding, provider)) {
            return Err(HostError::ParentBinding(
                "the held shell disagrees with the registered project, checkout, branch or provider",
            ));
        }
        if rebinding && row.is_none() {
            return Err(HostError::ParentBinding(
                "the held shell has no thread row to verify the new project",
            ));
        }
        match projection {
            Some(projection) => {
                projection.require_parent_provider(provider).map_err(|_| {
                    HostError::ParentBinding(
                        "the thread snapshot has a different parent or provider",
                    )
                })?;
                // Creating the thread delivers a launch. A message sent to an
                // existing thread has to show there.
                let mut messages = frozen
                    .message_id()
                    .into_iter()
                    .chain(earlier.iter().map(String::as_str));
                if frozen.creates_thread()
                    || messages.any(|message| projection.has_delivery(message))
                {
                    return Ok(Delivered(ParentRun::observe(&projection, thread)));
                }
                require_parent_absence(&projection, &fence)?;
            }
            None if frozen.creates_thread() && !rebinding => {}
            None => {
                return Err(HostError::ParentObservation(
                    "T3 did not find the existing task thread",
                ));
            }
        }
        if !replace {
            return Ok(Absent);
        }
        let mut wire = frozen.clone();
        wire.binding.project_id.clone_from(&binding.project_id);
        wire.replace_command(false).ok_or(HostError::Protocol)?;
        Ok(Replace(Box::new(ParentWrite {
            wire,
            fence: Some(fence),
            turn: None,
        })))
    }

    /// Recover an archived task parent from the held or archived shell.
    ///
    /// # Errors
    /// Returns an error when the archived inventory cannot be read.
    pub async fn prepare_parent_unarchive(
        &self,
        binding: &Binding,
        provider: &str,
    ) -> Result<Option<ParentWrite>, HostError> {
        let thread = parent_thread(Path::new(&binding.worktree_path));
        let revision = self
            .rpc
            .with_shell(|shell| shell.and_then(ThreadSnapshots::revision));
        let Some(sequence) = revision else {
            return Ok(None);
        };
        Ok(self
            .quiet_archive_at(&thread, sequence, |row| {
                parent_row_matches(row, binding, provider)
            })
            .await?
            .map(|fence| unarchive_parent(binding, provider, &thread, sequence, fence)))
    }

    /// Send a verified parent effect and require the native sequence for any turn.
    ///
    /// # Errors
    /// Returns an error when the write is vetoed or native acceptance is uncertain.
    pub async fn write_parent<L: Send>(
        &self,
        write: ParentWrite,
        ready: impl Future<Output = L> + Send,
        mut authorize: impl FnMut(Option<SnoozeUpdate>) -> Result<(), HostError> + Send,
    ) -> Result<(), ParentSendError> {
        let expects_receipt = write.starts_turn();
        let thread_id = write.thread_id().map(str::to_owned);
        let launch_provider =
            (write.wire.method == Method::Create).then_some(write.wire.provider.as_str());
        let command = expects_receipt
            .then(|| {
                write.command_id().map(|id| {
                    let kind = if write.wire.method == Method::Create {
                        "thread.create"
                    } else {
                        "message.dispatch"
                    };
                    (id.to_owned(), kind)
                })
            })
            .flatten();
        let delivered_message = write.wire.message_id().map(str::to_owned);
        let reply = self
            .rpc
            .write_guarded(
                write.wire.method.rpc(),
                write.wire.payload,
                Read::One,
                ready,
                || {
                    if let Some(fence) = &write.fence
                        && thread_id
                            .as_deref()
                            .is_none_or(|thread| !self.rpc.same_thread(thread, fence))
                    {
                        return Err(if expects_receipt {
                            HostError::ParentObservation(
                                "the held thread row changed before the send",
                            )
                        } else {
                            HostError::Uncertain
                        });
                    }
                    if let Some(provider) = &launch_provider
                        && let Some(row) = thread_id
                            .as_deref()
                            .and_then(|thread| self.rpc.thread_row(thread))
                        && (closed_row(&row)
                            || !parent_row_matches(&row, &write.wire.binding, provider))
                    {
                        return Err(HostError::binding());
                    }
                    if let Some(before) = &write.turn {
                        let thread = thread_id.as_deref().ok_or(HostError::binding())?;
                        let row = self.rpc.thread_row(thread).ok_or(HostError::Uncertain)?;
                        if !row["archivedAt"].is_null()
                            || !row["deletedAt"].is_null()
                            || !parent_row_matches(&row, &write.wire.binding, &write.wire.provider)
                        {
                            return Err(HostError::binding());
                        }
                        if ParentTurn::read(&row) != *before {
                            return Err(HostError::Uncertain);
                        }
                    }
                    let snooze =
                        match (thread_id.as_deref(), delivered_message.as_deref(), &command) {
                            (Some(thread), Some(message), Some((command, _))) => {
                                self.capture_snooze(thread, command, message)?
                            }
                            _ => None,
                        };
                    authorize(snooze)
                },
            )
            .await?;
        let sequence = DeliverySnooze::sequence(&reply);
        let result = parent_send_result(
            reply,
            expects_receipt,
            thread_id.as_deref(),
            command.as_ref().map(|(id, kind)| (id.as_str(), *kind)),
            &write.wire.binding.project_id,
        );
        if delivered_message.is_some() {
            DeliverySnooze::after_send(
                command.map(|(id, _)| id),
                if result.is_ok() { sequence } else { None },
                matches!(
                    result,
                    Err(ParentSendError::Rejected | ParentSendError::InitialMessageRejected)
                ),
                |update| authorize(Some(update)),
            );
        }
        result
    }
}

fn require_parent_absence(projection: &Projection, fence: &ThreadFence) -> Result<(), HostError> {
    let row = fence.row.as_deref().ok_or(HostError::ParentObservation(
        "the held shell has no row for the task thread",
    ))?;
    if closed_row(row) {
        return Err(HostError::ParentObservation(
            "the task thread is archived or deleted",
        ));
    }
    if row_activity(row) != RowChildren::Quiet {
        return Err(HostError::ParentThreadBusy);
    }
    if !fence.at_or_after(projection.sequence()) && !projection.matches_update(row) {
        return Err(HostError::ParentShellBehind);
    }
    if !projection.covers_parent_absence() {
        return Err(HostError::ParentObservation(
            "the thread snapshot does not cover the full message history",
        ));
    }
    Ok(())
}

fn parent_send_result(
    reply: Reply,
    expects_receipt: bool,
    thread: Option<&str>,
    command: Option<(&str, &str)>,
    project: &str,
) -> Result<(), ParentSendError> {
    match reply {
        Reply::Value(value) => {
            if expects_receipt
                && (value["sequence"].as_u64().is_none()
                    || value["threadId"]
                        .as_str()
                        .is_some_and(|actual| Some(actual) != thread))
            {
                return Err(ParentSendError::Unknown(HostError::Uncertain));
            }
            Ok(())
        }
        Reply::Failure(cause) => Err(command
            .and_then(|(id, kind)| parent_rejection(&cause, id, kind, project))
            .unwrap_or(ParentSendError::Unknown(HostError::Uncertain))),
    }
}

fn parent_rejection(cause: &Value, id: &str, kind: &str, project: &str) -> Option<ParentSendError> {
    if kind != "thread.create" {
        return crate::command_rejected(cause, id, kind).then_some(ParentSendError::Rejected);
    }
    crate::launch_rejection(cause, id, project).map(|rejected| match rejected {
        crate::LaunchRejection::Create => ParentSendError::Rejected,
        crate::LaunchRejection::InitialMessage => ParentSendError::InitialMessageRejected,
    })
}
