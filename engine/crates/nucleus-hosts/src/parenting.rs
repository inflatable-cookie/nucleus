use std::{path::Path, sync::Arc};

use nucleus_core::acp::session_id;
use nucleus_core::{Role, Task};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    Binding, ControlDispatch, HostError, RowChildren, SendOutcome, T3,
    launch::{Method, Wire},
    message_id,
    projection::Projection,
    rpc::{CallError, Read, Reply, Rpc, ThreadFence, closed_row},
    task_row::{DeliverySnooze, SnoozeUpdate, timestamp_ms},
    thread_snapshots::{
        Leftover, ShellCustody, ThreadRead, ThreadSnapshots, belongs_to, row_activity,
    },
};

/// Evidence for the exact active turn and root node that can parent a child.
#[derive(Clone)]
pub struct ParentRun {
    pub(crate) thread: String,
    pub(crate) run: String,
    pub(crate) node: String,
}

impl ParentRun {
    fn observe(projection: &Projection, thread: String, message: &str) -> Option<Self> {
        let (run, node) = projection.live_parent_run(message)?;
        Some(Self {
            thread,
            run: run.into(),
            node: node.into(),
        })
    }
}

/// Evidence about the exact message of an uncertain parent send.
pub enum ParentDeliveryEvidence {
    Delivered {
        parent: Option<ParentRun>,
        predecessor: Option<usize>,
    },
    Replace(Box<ParentWrite>),
    Absent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PruneOutcome {
    Pruned,
    Refused,
    Busy,
    Deferred,
}

pub struct PruneWrite {
    pub thread: String,
    pub archived_ms: i64,
    archive_seq: u64,
}

/// Parent turn evidence from the synchronized shell.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParentTurn {
    pub latest_run: Option<String>,
    pub finished_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub queued: bool,
    pub busy: bool,
}

impl ParentTurn {
    fn read(row: &Value) -> Self {
        let time = |field: &str| row[field].as_str().and_then(|at| timestamp_ms(at).ok());
        let status = row["status"].as_str();
        let finished_ms = matches!(
            status,
            Some("completed" | "failed" | "interrupted" | "cancelled" | "rolled_back")
        )
        .then(|| time("latestRunCompletedAt"))
        .flatten();
        Self {
            latest_run: row["latestRunId"].as_str().map(str::to_owned),
            finished_ms,
            duration_ms: time("latestRunStartedAt")
                .zip(finished_ms)
                .and_then(|(start, end)| end.checked_sub(start)),
            queued: status == Some("queued"),
            busy: status.is_none() || has_provider_turn(row),
        }
    }
}

fn has_provider_turn(row: &Value) -> bool {
    !row["activeRunId"].is_null()
        || !row["pendingRuntimeRequest"].is_null()
        || matches!(
            row["activityRunStatus"].as_str().or(row["status"].as_str()),
            Some("preparing" | "starting" | "pending" | "running" | "waiting")
        )
}

/// The shell baseline carried by a frozen parent hold.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HoldCheckpoint {
    pub after_run: Option<String>,
    pub recorded_at_ms: u64,
    pub short_turns: u8,
    pub preparing_launch: bool,
}

/// Shell choice for the task parent. Only the quiet case can start a turn.
#[derive(Debug)]
pub enum ParentShell {
    Missing,
    Archived,
    Deleted,
    Listed(ParentTurn),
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

/// Next housekeeping action for the known threads of a Done task.
pub enum DoneArchive {
    Finished,
    Write(ArchiveWrite),
    Wait(String),
}

/// A listed, idle thread at the revision that authorized its archival.
pub struct ArchiveWrite {
    thread: String,
    command: String,
    marker: Arc<Value>,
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

fn parent_row_matches(row: &Value, binding: &Binding, provider: &str) -> bool {
    binding.matches_shell_row(row)
        && row["parentThreadId"].is_null()
        && row["lineage"]["parentThreadId"].is_null()
        && row["providerInstanceId"] == provider
        && row["modelSelection"]["instanceId"] == provider
        && row["modelSelection"]["model"] == "nucleus"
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

/// The deterministic native identity of the task's one visible thread.
#[must_use]
pub fn parent_thread(checkout: &Path) -> String {
    format!("thread:{}", session_id(checkout))
}

/// A recorded Nucleus stop of a role thread, keyed to the run it followed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleStop {
    pub thread: String,
    pub run: String,
}

impl RoleStop {
    fn of(row: &Value) -> Self {
        Self {
            thread: row["id"].as_str().unwrap_or_default().into(),
            run: ShellCustody(row).run().into(),
        }
    }
}

/// A role thread that ended its run but still shows a leftover, with the one stop to send.
pub struct RoleLeftover {
    pub stop: RoleStop,
    pub dispatch: ControlDispatch,
}

/// Closeout evidence that can be checked while a blocking checkout call mutates the disk.
pub struct QuietCheckout {
    rpc: Arc<Rpc>,
    binding: Binding,
    legacy_role_binding: Option<Binding>,
    parent: String,
    threads: Vec<String>,
    missing: Vec<String>,
    epoch: u64,
    archive_seq: u64,
    requirement: CheckoutThreads,
}

enum CheckoutThreads {
    Quiet(Vec<RoleStop>),
    Absent,
}

impl CheckoutThreads {
    fn check(
        &self,
        binding: &Binding,
        legacy_role_binding: Option<&Binding>,
        is_parent: bool,
        row: &Value,
    ) -> Result<(), HostError> {
        match self {
            Self::Absent if !row["deletedAt"].is_string() => Err(HostError::RowChildBusy),
            Self::Absent => check_quiet_thread(binding, legacy_role_binding, is_parent, row, &[]),
            Self::Quiet(stopped) => {
                check_quiet_thread(binding, legacy_role_binding, is_parent, row, stopped)
            }
        }
    }
}

impl QuietCheckout {
    /// Run a mutation while the held shell still proves all task threads quiet.
    ///
    /// # Errors
    /// Returns an error if the shell or its evidence changed or a task thread is active.
    pub fn with_quiet_shell<T>(&self, mutate: impl FnOnce() -> T) -> Result<T, HostError> {
        self.rpc.with_shell(|shell| {
            let shell = shell.ok_or(HostError::Uncertain)?;
            check_live_threads(
                shell,
                &self.binding,
                self.legacy_role_binding.as_ref(),
                &self.parent,
                &self.threads,
                &self.requirement,
            )?;
            if self.rpc.shell_revision(Some(shell)).0 != self.epoch
                || shell.removed_since(&self.parent, &self.threads, self.archive_seq)
                || self
                    .threads
                    .iter()
                    .any(|id| shell.marker(id).is_none() && !self.missing.contains(id))
            {
                return Err(HostError::Uncertain);
            }
            Ok(mutate())
        })
    }
}

// A recorded stop leaves an open request, which a stop cannot answer, no longer blocking.
fn request_cleared(row: &Value, stopped: &[RoleStop]) -> bool {
    let custody = ShellCustody(row);
    custody.background() == Some(false)
        && custody.leftover().is_some_and(|left| left.request)
        && stopped.contains(&RoleStop::of(row))
}

fn check_quiet_thread(
    binding: &Binding,
    legacy_role_binding: Option<&Binding>,
    is_parent: bool,
    row: &Value,
    stopped: &[RoleStop],
) -> Result<(), HostError> {
    if !row["deletedAt"].is_string()
        && row_activity(row) != RowChildren::Quiet
        && !request_cleared(row, stopped)
    {
        return Err(HostError::RowChildBusy);
    }
    let matches = binding.matches_shell_row(row)
        || (!is_parent
            && legacy_role_binding
                .is_some_and(|legacy| legacy.matches_legacy_shard_row(row, binding)));
    if !matches {
        return Err(HostError::binding());
    }
    Ok(())
}

fn check_live_threads(
    shell: &ThreadSnapshots,
    binding: &Binding,
    legacy_role_binding: Option<&Binding>,
    parent: &str,
    threads: &[impl AsRef<str>],
    requirement: &CheckoutThreads,
) -> Result<(), HostError> {
    for id in threads
        .iter()
        .map(AsRef::as_ref)
        .chain(shell.children(parent))
    {
        if let Some(row) = shell.marker(id) {
            requirement.check(binding, legacy_role_binding, id == parent, &row)?;
        }
    }
    Ok(())
}

impl T3 {
    /// Check that retained roles are quiet in the synchronized shell.
    ///
    /// # Errors
    /// Returns an error if a role is active, its binding differs, or its state is unknown.
    pub fn require_idle_roles(&self, binding: &Binding, task: &Task) -> Result<(), HostError> {
        self.rpc.with_shell(|shell| {
            for thread in [Role::Worker, Role::Reviewer]
                .into_iter()
                .filter_map(|role| task.threads().get(role))
            {
                let row = shell
                    .and_then(|shell| shell.marker(thread))
                    .ok_or(HostError::Uncertain)?;
                check_quiet_thread(binding, None, false, &row, &[])?;
            }
            Ok(())
        })
    }

    /// Role threads whose run ended but whose shell row still carries background work or an
    /// open request, and that have no recorded stop. Reads only the held shell.
    #[must_use]
    pub fn role_leftovers(
        &self,
        binding: &Binding,
        task: &Task,
        stopped: &[RoleStop],
    ) -> Vec<RoleLeftover> {
        self.role_rows(binding, task, |row, _, fence| {
            let stop = RoleStop::of(row);
            (!stopped.contains(&stop)).then(|| RoleLeftover {
                dispatch: ControlDispatch {
                    binding: binding.clone(),
                    fence: Some(fence),
                    payload: json!({
                        "type":"thread.stop", "threadId":stop.thread,
                        "commandId":format!("{}-leftover-stop-{}", stop.thread, stop.run),
                        "reason":"Closeout after merge",
                    }),
                },
                stop,
            })
        })
    }

    /// Whether the thread's shell row is still the one this stop was planned from.
    #[must_use]
    pub fn stop_is_current(&self, dispatch: &ControlDispatch) -> bool {
        let thread = dispatch.payload["threadId"].as_str().unwrap_or_default();
        dispatch
            .fence
            .as_ref()
            .is_some_and(|fence| self.rpc.same_thread(thread, fence))
    }

    /// Send a fenced stop. `NotSent` means nothing reached T3, for example because the
    /// thread row changed first, so the same stop may be planned and sent again.
    ///
    /// # Errors
    /// Returns an error when T3 may have received the stop and the outcome is unknown.
    pub async fn write_stop(&self, dispatch: ControlDispatch) -> Result<SendOutcome, HostError> {
        let thread = dispatch.payload["threadId"]
            .as_str()
            .ok_or(HostError::binding())?
            .to_owned();
        let fence = dispatch.fence;
        let check = || {
            let unchanged = fence
                .as_ref()
                .is_some_and(|fence| self.rpc.same_thread(&thread, fence));
            if unchanged {
                Ok(true)
            } else {
                Err(HostError::Uncertain)
            }
        };
        match self
            .rpc
            .call_write(
                "orchestration.dispatchCommand",
                dispatch.payload,
                Read::One,
                check,
            )
            .await
        {
            Ok(Reply::Value(_)) => Ok(SendOutcome::Sent),
            Ok(Reply::Failure(_)) => Err(HostError::Uncertain),
            Err(CallError::NotSent(error)) => Ok(SendOutcome::NotSent(error)),
            Err(CallError::Unknown(error)) => Err(error),
        }
    }

    /// A role thread that still shows background work after its recorded stop.
    #[must_use]
    pub fn surviving_background(
        &self,
        binding: &Binding,
        task: &Task,
        stopped: &[RoleStop],
    ) -> Option<String> {
        self.role_rows(binding, task, |row, left, _| {
            (left.background && stopped.contains(&RoleStop::of(row)))
                .then(|| RoleStop::of(row).thread)
        })
        .into_iter()
        .next()
    }

    fn role_rows<T>(
        &self,
        binding: &Binding,
        task: &Task,
        mut pick: impl FnMut(&Value, Leftover, ThreadFence) -> Option<T>,
    ) -> Vec<T> {
        self.rpc.with_shell(|shell| {
            [Role::Worker, Role::Reviewer]
                .into_iter()
                .filter_map(|role| task.threads().get(role))
                .chain(task.threads().rotated_workers())
                .filter_map(|thread| shell?.marker(thread))
                .filter(|row| !closed_row(row) && binding.matches_shell_row(row))
                .filter_map(|row| {
                    let left = ShellCustody(&row).leftover()?;
                    let id = row["id"].as_str()?;
                    pick(&row, left, self.rpc.fence_at(id, shell))
                })
                .collect()
        })
    }

    /// Check both shell inventories and resolve omitted bound threads before checkout closeout.
    ///
    /// # Errors
    /// Returns an error if any task thread is active, its binding differs, or the evidence is incomplete.
    pub async fn prepare_quiet_checkout(
        &self,
        binding: &Binding,
        task: &Task,
        stopped: &[RoleStop],
    ) -> Result<QuietCheckout, HostError> {
        self.prepare_quiet_checkout_with_legacy(binding, None, task, stopped)
            .await
    }

    /// Check both shell inventories before checkout closeout, accepting legacy shared
    /// batch-parent bindings for stored shard role threads.
    ///
    /// # Errors
    /// Returns an error if any task thread is active, its binding differs, or the evidence is incomplete.
    pub async fn prepare_quiet_checkout_with_legacy(
        &self,
        binding: &Binding,
        legacy_role_binding: Option<&Binding>,
        task: &Task,
        stopped: &[RoleStop],
    ) -> Result<QuietCheckout, HostError> {
        self.prepare_checkout_threads(
            binding,
            legacy_role_binding,
            task,
            CheckoutThreads::Quiet(stopped.to_vec()),
        )
        .await
    }

    /// Prove that a sent, revoked run and all of its checkout's T3 participants
    /// have been deleted or are absent. The caller verifies the merge and checkout.
    ///
    /// # Errors
    /// Returns an error if the frozen binding disagrees or any thread survives
    /// or cannot be accounted for.
    pub async fn prepare_absent_run(
        &self,
        binding: &Binding,
        task: &Task,
    ) -> Result<QuietCheckout, HostError> {
        let run = task
            .run()
            .filter(|run| run.revoked() && run.last_send_at_ms().is_some())
            .ok_or(HostError::binding())?;
        let wire = Wire::read(run)?;
        if wire.binding != *binding
            || wire.parent_binding() != binding
            || task.threads().get(run.launch().role) != Some(run.launch().thread.as_str())
        {
            return Err(HostError::binding());
        }
        self.prepare_checkout_threads(binding, None, task, CheckoutThreads::Absent)
            .await
    }

    async fn prepare_checkout_threads(
        &self,
        binding: &Binding,
        legacy_role_binding: Option<&Binding>,
        task: &Task,
        requirement: CheckoutThreads,
    ) -> Result<QuietCheckout, HostError> {
        let parent = parent_thread(Path::new(&binding.worktree_path));
        let threads: Vec<_> = [Role::Reviewer, Role::Worker]
            .into_iter()
            .filter_map(|role| task.threads().get(role))
            .chain(task.threads().rotated_workers())
            .chain(std::iter::once(parent.as_str()))
            .map(str::to_owned)
            .collect();
        let (revision, missing) = self.rpc.with_shell(|shell| {
            let shell = shell.ok_or(HostError::Uncertain)?;
            check_live_threads(
                shell,
                binding,
                legacy_role_binding,
                &parent,
                &threads,
                &requirement,
            )?;
            let missing = threads
                .iter()
                .filter(|id| shell.marker(id).is_none())
                .cloned()
                .collect::<Vec<_>>();
            Ok::<_, HostError>((self.rpc.shell_revision(Some(shell)), missing))
        })?;
        // The live subscription omits archived descendants even when every bound role is visible.
        let archive = self.archived_shell().await?;
        let seq = archive["snapshotSequence"]
            .as_u64()
            .ok_or(HostError::Protocol)?;
        let rows = archive["threads"].as_array().ok_or(HostError::Protocol)?;
        if revision.1.is_none_or(|live| seq < live) {
            return Err(HostError::Uncertain);
        }
        for row in rows.iter().filter(|row| {
            belongs_to(row, &parent) || threads.iter().any(|id| row["id"] == id.as_str())
        }) {
            if row["archivedAt"].is_null() && row["deletedAt"].is_null() {
                return Err(HostError::Protocol);
            }
            requirement.check(
                binding,
                legacy_role_binding,
                row["id"] == parent.as_str(),
                row,
            )?;
        }
        for id in &missing {
            if !rows.iter().any(|row| row["id"] == id.as_str()) {
                let legacy = (id != &parent).then_some(legacy_role_binding).flatten();
                let (thread, _) = self
                    .observe_thread_with_legacy(binding, legacy, id, ThreadRead::Exact)
                    .await?;
                if thread.is_some_and(|thread| !thread.deleted()) {
                    return Err(HostError::Uncertain);
                }
            }
        }
        let guard = QuietCheckout {
            rpc: self.rpc.clone(),
            binding: binding.clone(),
            legacy_role_binding: legacy_role_binding.cloned(),
            parent,
            threads,
            missing,
            epoch: revision.0,
            archive_seq: seq,
            requirement,
        };
        guard.with_quiet_shell(|| ())?;
        Ok(guard)
    }

    /// Choose an idle, unarchived thread from the synchronized shell.
    ///
    /// # Errors
    /// Returns an error if a listed destination belongs to another checkout.
    pub fn prepare_archive(
        &self,
        binding: &Binding,
        reviewer: Option<&str>,
        worker: Option<&str>,
    ) -> Result<DoneArchive, HostError> {
        self.prepare_archive_with_rotations(binding, None, reviewer, worker, std::iter::empty())
    }

    /// Archive retired batch workers with the same held identity check, accepting
    /// legacy shared batch-parent bindings for stored shard role threads.
    ///
    /// # Errors
    /// Returns an error if a listed role belongs to another checkout.
    pub fn prepare_archive_with_rotations<'a>(
        &self,
        binding: &Binding,
        legacy_role_binding: Option<&Binding>,
        reviewer: Option<&'a str>,
        worker: Option<&'a str>,
        rotated: impl IntoIterator<Item = &'a str>,
    ) -> Result<DoneArchive, HostError> {
        let parent = parent_thread(Path::new(&binding.worktree_path));
        self.rpc.with_shell(|shell| {
            let Some(shell) = shell else {
                return Ok(DoneArchive::Wait("Waiting for T3 to synchronize.".into()));
            };
            let mut wait = None;
            let roles = [("reviewer", reviewer), ("worker", worker)]
                .into_iter()
                .filter_map(|(role, thread)| thread.map(|thread| (role, thread)))
                .chain(rotated.into_iter().map(|thread| ("worker", thread)))
                .chain(std::iter::once(("task", parent.as_str())));
            for (role, thread) in roles {
                let Some(marker) = shell.marker(thread).filter(|row| !closed_row(row)) else {
                    continue;
                };
                let matches = binding.matches_shell_row(&marker)
                    || (role != "task"
                        && legacy_role_binding.is_some_and(|legacy| {
                            legacy.matches_legacy_shard_row(&marker, binding)
                        }));
                if !matches {
                    return Err(HostError::binding());
                }
                let reason = match row_activity(&marker) {
                    RowChildren::Active => format!("The {role} thread is still active in T3."),
                    RowChildren::Quiet => {
                        let updated = marker["updatedAt"].as_str().ok_or(HostError::Uncertain)?;
                        return Ok(DoneArchive::Write(ArchiveWrite {
                            thread: thread.into(),
                            command: format!("{thread}-archive-{updated}"),
                            marker,
                        }));
                    }
                    RowChildren::Unknown => {
                        format!("Waiting for T3 to show the {role} thread is idle.")
                    }
                };
                wait.get_or_insert(reason);
            }
            Ok(wait.map_or(DoneArchive::Finished, DoneArchive::Wait))
        })
    }

    /// Whether background retention can request the archive listing now.
    #[must_use]
    pub fn can_prune(&self) -> bool {
        self.request_retry_at().is_none() && self.rpc.with_shell(|shell| shell.is_some())
    }

    /// Read one native archive listing for the batch.
    ///
    /// # Errors
    /// Returns an error if the archive listing is unavailable or invalid.
    pub async fn prune_candidates(
        &self,
        owns: impl Fn(&str, i64) -> bool + Send + Sync,
        cutoff: u64,
    ) -> Result<(Vec<PruneWrite>, bool), HostError> {
        let value = self.archived_shell().await?;
        let archive_seq = value["snapshotSequence"]
            .as_u64()
            .ok_or(HostError::Protocol)?;
        let rows = value["threads"].as_array().ok_or(HostError::Protocol)?;
        let mut candidates = Vec::new();
        for row in rows {
            let id = row["id"].as_str().ok_or(HostError::Protocol)?;
            let Some(at) = row["archivedAt"].as_str() else {
                continue;
            };
            let ms = crate::task_row::timestamp_ms(at)?;
            let stamp = i64::try_from(ms).map_err(|_| HostError::Protocol)?;
            if ms < cutoff && row.get("deletedAt").is_some_and(Value::is_null) && owns(id, stamp) {
                candidates.push(PruneWrite {
                    thread: id.into(),
                    archived_ms: stamp,
                    archive_seq,
                });
            }
        }
        candidates.sort_by(|a, b| (a.archived_ms, &a.thread).cmp(&(b.archived_ms, &b.thread)));
        let more = candidates.len() > 32;
        candidates.truncate(32);
        Ok((candidates, more))
    }

    /// Check the archive at the socket before sending its occurrence-specific command.
    ///
    /// # Errors
    /// Returns an error when the native write or its receipt is uncertain.
    pub async fn prune_thread(
        &self,
        write: &PruneWrite,
        claim: impl FnOnce() -> Result<PruneOutcome, HostError> + Send,
    ) -> Result<PruneOutcome, HostError> {
        if !self.rpc.with_shell(|shell| shell.is_some()) {
            return Ok(PruneOutcome::Deferred);
        }
        let id = &write.thread;
        let payload = json!({"type":"thread.delete","threadId":id,"commandId":format!("{id}-delete-{}",write.archived_ms)});
        let mut outcome = PruneOutcome::Refused;
        let reply = self
            .rpc
            .call_guarded(
                "orchestration.dispatchCommand",
                payload,
                Read::Background,
                || {
                    // The batch listing supplies archive evidence. A held shell
                    // must remain present so any change to this target is visible.
                    let same = self.rpc.with_shell(|shell| {
                        shell.map(|shell| match shell.marker(id) {
                            Some(row) => {
                                row.get("deletedAt").is_some_and(Value::is_null)
                                    && row["archivedAt"]
                                        .as_str()
                                        .and_then(|at| timestamp_ms(at).ok())
                                        == u64::try_from(write.archived_ms).ok()
                            }
                            None => !shell.thread_removed_since(id, write.archive_seq),
                        })
                    });
                    match same {
                        None => outcome = PruneOutcome::Deferred,
                        Some(true) => outcome = claim()?,
                        Some(false) => {}
                    }
                    Ok(outcome == PruneOutcome::Pruned)
                },
            )
            .await;
        match reply {
            Ok(Reply::Value(_)) | Err(HostError::Withheld) => Ok(outcome),
            Ok(Reply::Failure(_)) => Err(HostError::Uncertain),
            Err(error) => Err(error),
        }
    }

    /// Archive the prepared thread if its held row still matches at the wire.
    ///
    /// # Errors
    /// Returns an error if T3 refuses the command or delivery is uncertain.
    pub async fn write_archive(
        &self,
        write: ArchiveWrite,
        dispatch_running: impl FnOnce() -> bool + Send,
    ) -> Result<bool, HostError> {
        let same_row = || {
            self.rpc
                .thread_row(&write.thread)
                .is_some_and(|current| Arc::ptr_eq(&current, &write.marker))
        };
        if !same_row() {
            return Ok(false);
        }
        let reply = self
            .rpc
            .call_guarded(
                "orchestration.dispatchCommand",
                json!({
                    "type": "thread.archive",
                    "threadId": write.thread,
                    "commandId": write.command,
                }),
                Read::Background,
                || Ok(same_row() && dispatch_running()),
            )
            .await;
        match reply {
            Ok(Reply::Value(_)) => Ok(true),
            Err(HostError::Withheld) => Ok(false),
            Ok(Reply::Failure(_)) => Err(HostError::Uncertain),
            Err(error) => Err(error),
        }
    }

    /// Read the task parent's turn from the held shell.
    ///
    /// # Errors
    /// Returns an error if the shell is unavailable or the parent belongs to another binding.
    pub fn parent_shell(
        &self,
        binding: &Binding,
        provider: &str,
    ) -> Result<ParentShell, HostError> {
        let thread = parent_thread(Path::new(&binding.worktree_path));
        self.rpc.with_shell(|shell| {
            let Some(row) = shell.ok_or(HostError::Uncertain)?.marker(&thread) else {
                return Ok(ParentShell::Missing);
            };
            if !parent_row_matches(&row, binding, provider) {
                return Err(HostError::binding());
            }
            Ok(if !row["deletedAt"].is_null() {
                ParentShell::Deleted
            } else if !row["archivedAt"].is_null() {
                ParentShell::Archived
            } else {
                ParentShell::Listed(ParentTurn::read(&row))
            })
        })
    }

    /// A fresh parent needs the installed Nucleus ACP model.
    ///
    /// # Errors
    /// Returns an error if the provider is unavailable or cannot run that model.
    pub async fn check_parent_provider(&self, provider: &str) -> Result<(), HostError> {
        if !self.rpc.profile_catalog().await?.supports_parent(provider) {
            return Err(HostError::Configuration);
        }
        Ok(())
    }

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

    /// Find the exact live parent run and node needed by a delegated launch.
    ///
    /// # Errors
    /// Returns an error if a listed parent cannot be read with the configured binding.
    pub async fn live_parent(
        &self,
        binding: &Binding,
        provider: &str,
        command: &str,
    ) -> Result<Option<ParentRun>, HostError> {
        let thread = parent_thread(Path::new(&binding.worktree_path));
        let Some(projection) = self
            .read_thread(binding, &thread, ThreadRead::Observation)
            .await?
        else {
            return Ok(None);
        };
        projection.require_parent_provider(provider)?;
        Ok(ParentRun::observe(
            &projection,
            thread,
            &message_id(command),
        ))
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

    /// A role with positive activity can still own its checkout during project removal.
    #[must_use]
    pub fn bound_child_active(&self, thread: &str, checkout: &Path) -> bool {
        self.rpc.thread_row(thread).is_some_and(|row| {
            !closed_row(&row)
                && row["worktreePath"].as_str().map(Path::new) == Some(checkout)
                && (ShellCustody(&row).background() == Some(true)
                    || (row["activeRunId"].is_string()
                        && matches!(row["status"].as_str(), Some("running" | "waiting"))))
        })
    }

    /// Whether a bound role in this task's checkout has a live turn or background work.
    #[must_use]
    pub fn parent_role_active(&self, thread: &str, checkout: &Path) -> bool {
        self.rpc.with_shell(|shell| {
            let Some(shell) = shell else { return false };
            let Some(child) = shell.marker(thread) else {
                return false;
            };
            !closed_row(&child)
                && child["worktreePath"].as_str().map(Path::new) == Some(checkout)
                && shell.marker(&parent_thread(checkout)).is_none_or(|parent| {
                    child["projectId"] == parent["projectId"] && child["branch"] == parent["branch"]
                })
                && (has_provider_turn(&child) || ShellCustody(&child).background() == Some(true))
        })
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
    let reason = if closed_row(row) {
        "the task thread is archived or deleted"
    } else if row_activity(row) != RowChildren::Quiet {
        "the held shell does not show an idle task thread"
    } else if !fence.at_or_after(projection.sequence()) && !projection.matches_update(row) {
        "the held shell is behind the thread snapshot"
    } else if !projection.covers_parent_absence() {
        "the thread snapshot does not cover the full message history"
    } else {
        return Ok(());
    };
    Err(HostError::ParentObservation(reason))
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
