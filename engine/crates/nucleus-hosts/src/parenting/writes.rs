use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::observation::{ParentRun, ParentShell, ParentTurn, parent_row_matches, parent_thread};
use crate::{
    Binding, HostError, RowChildren, T3,
    launch::Method,
    message_id,
    projection::Projection,
    rpc::{Read, Reply, ThreadFence, closed_row},
    task_row::{DeliverySnooze, SnoozeUpdate},
    thread_snapshots::{ThreadRead, ThreadSnapshots, row_activity},
};

/// Evidence about the exact message of an uncertain parent send.
pub enum ParentDeliveryEvidence {
    Delivered {
        parent: Option<ParentRun>,
        predecessor: Option<usize>,
    },
    Replace(Box<ParentWrite>),
    Absent,
}

/// The shell baseline carried by a frozen parent hold.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HoldCheckpoint {
    pub after_run: Option<String>,
    pub recorded_at_ms: u64,
    pub short_turns: u8,
    pub preparing_launch: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkpoint: Option<HoldCheckpoint>,
}

impl FrozenParentWrite {
    /// The command ID pinned in the native payload.
    #[must_use]
    pub fn command_id(&self) -> Option<&str> {
        self.payload["commandId"].as_str()
    }

    fn message_id(&self) -> Option<&str> {
        self.payload["messageId"]
            .as_str()
            .or_else(|| self.payload["initialMessage"]["messageId"].as_str())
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

    #[must_use]
    pub fn prompt(&self) -> Option<&str> {
        if self.method == Method::Create {
            self.payload["initialMessage"]["text"].as_str()
        } else {
            self.payload["text"].as_str()
        }
    }

    /// The role label before the command-specific ACP prompt marker.
    #[must_use]
    pub fn hold_label(&self) -> Option<&str> {
        let prompt = self.prompt()?;
        let marker = hold_marker(self.command_id()?);
        Some(prompt.strip_suffix(&marker).unwrap_or(prompt))
    }

    /// Advance to a fresh ID once the prior message is known absent.
    pub fn replace_command(&mut self, parent_created: bool) -> Option<String> {
        let previous = self.command_id()?;
        let base = previous.split_once('~').map_or(previous, |(base, _)| base);
        let command = successor_command(base, previous);
        let prompt = self.prompt()?;
        let old_marker = hold_marker(previous);
        let prompt = prompt.strip_suffix(&old_marker).unwrap_or(prompt);
        if parent_created {
            let thread = self.payload["threadId"].as_str()?;
            let base = format!("{thread}-hold-acp-0:{}", self.provider);
            let command = successor_command(&base, previous);
            let mut replacement =
                parent_hold(&self.binding, thread, &self.provider, &command, prompt);
            replacement.wire.checkpoint = self.checkpoint.take();
            *self = replacement.wire;
            return Some(command);
        }
        let prompt = if self.checkpoint.is_some() || previous.contains("-hold-") {
            format!("{prompt}{}", hold_marker(&command))
        } else {
            prompt.to_owned()
        };
        self.payload["commandId"] = json!(command);
        let message = if self.method == Method::Create {
            &mut self.payload["initialMessage"]
        } else {
            &mut self.payload
        };
        message["messageId"] = json!(message_id(&command));
        message["text"] = json!(prompt);
        Some(command)
    }

    #[must_use]
    pub const fn checkpoint(&self) -> Option<&HoldCheckpoint> {
        self.checkpoint.as_ref()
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
                checkpoint: None,
            },
            fence: None,
            turn: None,
        }
    }

    #[must_use]
    pub const fn binding(&self) -> &Binding {
        &self.wire.binding
    }

    /// Set the current role label on a newly planned hold.
    pub fn set_hold_label(&mut self, label: &str) {
        let Some(command) = self.wire.command_id() else {
            return;
        };
        let text = json!(format!("{label}{}", hold_marker(command)));
        if self.creates_thread() {
            self.wire.payload["initialMessage"]["text"] = text;
        } else {
            self.wire.payload["text"] = text;
        }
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

    /// Substitute the frozen wire while keeping the current preparation's guards.
    ///
    /// # Errors
    /// Returns a binding error when the prepared write has another destination or method.
    pub fn use_frozen(&mut self, frozen: FrozenParentWrite) -> Result<(), HostError> {
        if !frozen.matches(&self.wire.binding, &self.wire.provider)
            || self.wire.method != frozen.method
            || self.wire.payload["threadId"] != frozen.payload["threadId"]
            || self.wire.payload["type"] != frozen.payload["type"]
            || self.wire.payload["modelSelection"] != frozen.payload["modelSelection"]
        {
            return Err(HostError::binding());
        }
        self.wire = frozen;
        Ok(())
    }

    /// Whether this write creates the task's visible T3 thread.
    #[must_use]
    pub fn creates_thread(&self) -> bool {
        self.wire.method == Method::Create
    }

    #[must_use]
    pub fn starts_turn(&self) -> bool {
        self.creates_thread() || self.wire.payload["type"] == "message.dispatch"
    }
}

fn successor_command(base: &str, previous: &str) -> String {
    let fingerprint = hex::encode(Sha256::digest(previous));
    format!("{base}~{}", &fingerprint[..16])
}

fn hold_marker(command: &str) -> String {
    let fingerprint = hex::encode(Sha256::digest(command));
    format!(" [{}]", &fingerprint[..16])
}

fn parent_hold(
    binding: &Binding,
    thread: &str,
    provider: &str,
    command: &str,
    prompt: &str,
) -> ParentWrite {
    // ACP receives only text, so give holds with the same role label distinct prompts.
    let prompt = format!("{prompt}{}", hold_marker(command));
    ParentWrite::new(
        binding,
        provider,
        Method::Continue,
        json!({
            "type":"message.dispatch", "commandId":command, "threadId":thread,
            "messageId":message_id(command), "text":prompt, "attachments":[],
            "createdBy":"user", "creationSource":"server",
            "modelSelection":{"instanceId":provider,"model":"nucleus"},
            "dispatchMode":{"type":"queue_after_active"},
        }),
    )
}

fn parent_launch(
    binding: &Binding,
    provider: &str,
    thread: &str,
    command: &str,
    title: &str,
    start_line: &str,
) -> ParentWrite {
    let prompt = format!("{start_line}{}", hold_marker(command));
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
            "initialMessage":{"messageId":message_id(command),"text":prompt,"attachments":[]}
        }),
    )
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
    /// Construct the immutable parent message. The caller decides whether an ID may advance.
    #[must_use]
    pub fn prepare_parent_hold(
        binding: &Binding,
        provider: &str,
        title: &str,
        prompt: &str,
        shell: ParentShell,
        previous: Option<(&str, bool)>,
        checkpoint: HoldCheckpoint,
    ) -> Option<ParentWrite> {
        let thread = parent_thread(Path::new(&binding.worktree_path));
        let launch = format!("{thread}-launch");
        let replay_launch = previous.is_some_and(|(prior, replace)| {
            !replace && prior.split_once('~').map_or(prior, |(base, _)| base) == launch
        });
        let mut write = match shell {
            ParentShell::Missing => {
                let base = launch;
                let command = hold_command(base, previous);
                parent_launch(binding, provider, &thread, &command, title, prompt)
            }
            ParentShell::Listed(turn) if !turn.busy => {
                let base = format!("{thread}-hold-acp-0:{provider}");
                let command = hold_command(base, previous);
                let mut write = if replay_launch {
                    parent_launch(binding, provider, &thread, &command, title, prompt)
                } else {
                    parent_hold(binding, &thread, provider, &command, prompt)
                };
                write.turn = Some(turn);
                write
            }
            _ => return None,
        };
        write.wire.checkpoint = Some(checkpoint);
        Some(write)
    }

    /// Resolve a frozen parent message and require a fresh read before replacing it.
    ///
    /// # Errors
    /// Returns an error when the observation or the frozen binding cannot be verified.
    pub async fn observe_parent_delivery(
        &self,
        frozen: &FrozenParentWrite,
        predecessors: &[FrozenParentWrite],
        binding: &Binding,
        provider: &str,
        replace_at_ms: Option<u64>,
        preparing_launch: bool,
    ) -> Result<ParentDeliveryEvidence, HostError> {
        use ParentDeliveryEvidence::{Absent, Delivered, Replace};
        let thread = parent_thread(Path::new(&binding.worktree_path));
        let writes = std::iter::once((None, frozen)).chain(
            predecessors
                .iter()
                .enumerate()
                .rev()
                .map(|(index, write)| (Some(index), write)),
        );
        if writes.clone().any(|(_, write)| {
            !write.matches_checkout(binding, provider) || write.payload["threadId"] != thread
        }) {
            return Err(HostError::ParentBinding(
                "the recorded message names another thread, checkout, branch or provider",
            ));
        }
        let rebinding = writes
            .clone()
            .any(|(_, write)| write.binding.project_id != binding.project_id);
        let read = if replace_at_ms.is_some() {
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
        let parent_created = match projection {
            Some(projection) => {
                projection.require_parent_provider(provider).map_err(|_| {
                    HostError::ParentBinding(
                        "the thread snapshot has a different parent or provider",
                    )
                })?;
                for (predecessor, write) in writes {
                    let message = write.message_id().ok_or(HostError::Protocol)?;
                    if projection.has_delivery(message) {
                        return Ok(Delivered {
                            parent: ParentRun::observe(&projection, thread, message),
                            predecessor,
                        });
                    }
                }
                require_parent_absence(&projection, &fence)?;
                true
            }
            None if frozen.method == Method::Create && !rebinding => false,
            None => {
                return Err(HostError::ParentObservation(
                    "T3 did not find the existing task thread",
                ));
            }
        };
        let Some(now) = replace_at_ms else {
            return Ok(Absent);
        };
        let mut frozen = frozen.clone();
        frozen.binding.project_id.clone_from(&binding.project_id);
        frozen.checkpoint = Some(HoldCheckpoint {
            recorded_at_ms: now,
            after_run: row.and_then(|row| row["latestRunId"].as_str().map(str::to_owned)),
            short_turns: 0,
            preparing_launch,
        });
        frozen
            .replace_command(parent_created && frozen.method == Method::Create)
            .ok_or(HostError::Protocol)?;
        Ok(Replace(Box::new(ParentWrite {
            wire: frozen,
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
    pub async fn write_parent(
        &self,
        write: ParentWrite,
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

fn hold_command(base: String, previous: Option<(&str, bool)>) -> String {
    match previous {
        Some((prior, false)) => prior.into(),
        Some((prior, true)) => successor_command(&base, prior),
        None => base,
    }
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
