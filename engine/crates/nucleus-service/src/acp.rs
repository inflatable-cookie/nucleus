use std::{
    fs::{File, symlink_metadata},
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use crate::{ControllerScope, Service, ServiceError, State};
use nucleus_core::{
    Phase, Task, WaitReason,
    acp::{Binding, InboxBinding, session_id},
};
use nucleus_hosts::{
    FrozenParentWrite, HostError, ParentDeliveryEvidence, ParentRun, ParentSendError, ParentWrite,
    T3_RETRY_DELAY,
};
use nucleus_store::{AcpSession, DispatchMode, ParentDelivery, ParentResult, StoreError, TaskRow};
use rustix::fs::{Mode, OFlags, open};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

const BINDINGS: &str = "acp-bindings";
const SESSION_SCRATCH: &str = "acp-scratch";
const GROUP_OR_OTHER_PERMISSIONS: u32 = 0o077;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct MintedSession {
    pub session_id: String,
    pub binding_path: PathBuf,
}

#[derive(Clone)]
pub(super) struct WriteAccess {
    pub credential: [u8; 32],
    pub controller: [u8; 32],
}

pub(super) fn run_hold_deadline(row: &TaskRow) -> Option<u64> {
    let run = row
        .task
        .run()
        .filter(|run| run.report_reminder_for().is_none())?;
    Some(
        run.last_send_at_ms()
            .unwrap_or(run.launch().started_at)
            .saturating_add(nucleus_hosts::LATE_REPLY_MS),
    )
}

pub(super) fn parent_due(record: &ParentDelivery) -> Result<(), ServiceError> {
    if record.result == ParentResult::Pending && record.due_ms > ms(crate::now_ms()) {
        return Err(parent_delivery_retry(HostError::Uncertain, record.due_ms));
    }
    Ok(())
}

pub(super) fn parent_delivery_retry(source: HostError, due_ms: i64) -> ServiceError {
    let remaining = due_ms.saturating_sub(ms(crate::now_ms())).max(0);
    let until =
        tokio::time::Instant::now() + std::time::Duration::from_millis(remaining.unsigned_abs());
    let until = match source {
        HostError::Deferred { until: deferred } => until.max(deferred),
        _ => until,
    };
    ServiceError::ParentRetry { source, until }
}

pub(super) fn ms(timestamp: u64) -> i64 {
    i64::try_from(timestamp).unwrap_or(i64::MAX)
}

fn retry_ms() -> i64 {
    ms(crate::now_ms()
        .saturating_add(u64::try_from(T3_RETRY_DELAY.as_millis()).unwrap_or(u64::MAX)))
}

const PARENT_START_TIMEOUT_MS: u64 = 30_000;
const PARENT_OBSERVATION_MS: u64 = 3 * 60_000;

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ParentStage {
    #[default]
    Legacy,
    Ready,
    Observing,
    Blocked,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ParentBlock {
    Binding(String),
    Observation(String),
}

// The store keeps the recovery state with the frozen wire on the same task row.
#[derive(Deserialize, Serialize)]
pub(super) struct StoredParent {
    #[serde(flatten)]
    write: FrozenParentWrite,
    #[serde(default)]
    stage: ParentStage,
    #[serde(default)]
    replaced: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    predecessors: Vec<FrozenParentWrite>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    block: Option<ParentBlock>,
}

impl StoredParent {
    pub(super) fn read(record: &ParentDelivery) -> Result<Self, StoreError> {
        Ok(serde_json::from_str(&record.wire)?)
    }

    pub(super) const fn write(&self) -> &FrozenParentWrite {
        &self.write
    }

    pub(super) fn unresolved(&self) -> bool {
        self.stage != ParentStage::Ready
    }

    pub(super) fn obsolete_ready_hold(
        &self,
        current_version: bool,
        label: &str,
        preparing: bool,
    ) -> bool {
        self.stage == ParentStage::Ready
            && (!current_version
                || self.write.hold_label() != Some(label)
                || preparing
                    && !self
                        .write
                        .checkpoint()
                        .is_some_and(|checkpoint| checkpoint.preparing_launch))
    }

    fn blocked_error(&self) -> ServiceError {
        match &self.block {
            Some(ParentBlock::Binding(reason)) => {
                ServiceError::ParentBindingBlocked(reason.clone())
            }
            Some(ParentBlock::Observation(reason)) => {
                ServiceError::ParentDeliveryBlocked(reason.clone())
            }
            None => ServiceError::ParentDeliveryBlocked("T3 did not confirm the task turn".into()),
        }
    }

    fn deadline(&self, record: &ParentDelivery) -> i64 {
        if self.stage == ParentStage::Legacy {
            return record.due_ms.saturating_add(ms(PARENT_OBSERVATION_MS));
        }
        record.due_ms
    }

    fn delivery(
        &self,
        version: i64,
        command: String,
        due_ms: i64,
    ) -> Result<ParentDelivery, StoreError> {
        Ok(ParentDelivery {
            version,
            command,
            wire: serde_json::to_string(self)?,
            due_ms,
            result: ParentResult::Pending,
        })
    }
}

pub(super) enum ParentRecovery {
    Settled(Option<ParentRun>),
    Replace(Box<ParentWrite>),
}

pub(super) fn recheck_parent_delivery(state: &mut State, row: &TaskRow) -> Result<(), StoreError> {
    let id = &row.task.identity().id;
    if let Some(record) = state.store.current_parent_hold(id)?
        && record.result == ParentResult::Pending
    {
        let mut stored = StoredParent::read(&record)?;
        if stored.stage == ParentStage::Blocked {
            stored.stage = ParentStage::Observing;
            stored.replaced = false;
            stored.block = None;
            let next = stored.delivery(record.version, record.command.clone(), 0)?;
            state
                .store
                .update_parent_delivery(id, row.version, &record, &next, None)?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn frozen_parent(record: &ParentDelivery) -> Result<FrozenParentWrite, StoreError> {
    Ok(StoredParent::read(record)?.write)
}

pub(super) fn wants_parent_hold(
    row: &TaskRow,
    dispatch: DispatchMode,
    preparing_launch: bool,
    active_role: bool,
    now: u64,
) -> bool {
    let task = &row.task;
    task.phase() != Phase::Closing
        && !task.phase().is_terminal()
        && task.hold().is_none()
        && task.operator_decline().is_none()
        && dispatch != DispatchMode::Stopped
        && (active_role
            || preparing_launch
            || task.run().is_some_and(|run| {
                !run.revoked()
                    && run.report().is_none()
                    && run.report_reminder_for().is_none()
                    && (run.last_send_at_ms().is_none()
                        || run_hold_deadline(row).is_some_and(|deadline| now < deadline))
            }))
}

impl Service {
    pub(super) fn active_parent_role(&self, task: &Task, checkout: &Path) -> bool {
        crate::task_rows::visibility_roles(task)
            .into_iter()
            .any(|thread| self.host.parent_role_active(thread, checkout))
    }

    pub(super) fn acp_turn_view(
        &self,
        state: &State,
        row: &TaskRow,
    ) -> Result<(Option<String>, bool), ServiceError> {
        let task = &row.task;
        let id = &task.identity().id;
        let checkout = nucleus_work::checkout_path(
            self.storage.work().path(),
            &task.identity().repository,
            id,
        );
        let delivery = state.store.current_parent_hold(id)?;
        let stored = delivery.as_ref().map(StoredParent::read).transpose()?;
        let frozen = stored.as_ref().map(|stored| &stored.write);
        let blocked = stored
            .as_ref()
            .is_some_and(|stored| stored.stage == ParentStage::Blocked);
        // Delegation needs a live run and node before its role reservation can be frozen.
        let launch_allowed = state
            .dispatch_mode()
            .allows_launch(state.first_launch(task)?);
        let preparing = delivery.as_ref().is_some_and(|record| {
            record.version == row.version
                && task.run().is_none()
                && matches!(task.phase(), Phase::Working | Phase::Reviewing)
                && frozen.and_then(FrozenParentWrite::checkpoint).map_or_else(
                    || state.wait_reason(id) == Some(WaitReason::Starting),
                    |checkpoint| checkpoint.preparing_launch,
                )
                && launch_allowed
        });
        let active_role = self.active_parent_role(task, &checkout)
            || self.batch_has_active_children(state, task)?;
        // Keep an attached turn through shell startup. New writes still require
        // the synchronized shell, and a stored prompt keeps its exact identity.
        let restoring = delivery.is_some()
            && !self.host.projects_synchronized()
            && !crate::task_rows::visibility_roles(task).is_empty();
        let wanted = !blocked
            && wants_parent_hold(
                row,
                state.dispatch_mode(),
                preparing,
                active_role || restoring,
                crate::now_ms(),
            );
        let active_child = wanted && delivery.is_none() && active_role;
        let prompt = frozen
            .filter(|_| wanted)
            .and_then(FrozenParentWrite::prompt)
            .map(str::to_owned);
        Ok((prompt, active_child))
    }

    pub(super) async fn reconcile_parent_delivery(
        &self,
        row: &TaskRow,
        record: &ParentDelivery,
        stored: StoredParent,
        binding: &nucleus_hosts::Binding,
        live: bool,
        preparing_launch: bool,
    ) -> Result<ParentRecovery, ServiceError> {
        if stored.stage == ParentStage::Blocked {
            return Err(stored.blocked_error());
        }
        let now = crate::now_ms();
        let deadline = stored.deadline(record);
        let expired = ms(now) >= deadline;
        let waiting = || parent_delivery_retry(HostError::Uncertain, deadline);
        if !live && !expired {
            return Err(waiting());
        }
        let evidence = if self.host.projects_synchronized() {
            self.host
                .observe_parent_delivery(
                    &stored.write,
                    &stored.predecessors,
                    binding,
                    self.acp_provider(),
                    (expired && !stored.replaced).then_some(now),
                    preparing_launch,
                )
                .await
        } else {
            Err(HostError::ParentObservation(
                "the held T3 shell is not synchronized",
            ))
        };
        let cause = match evidence {
            Ok(ParentDeliveryEvidence::Delivered {
                parent,
                predecessor,
            }) => {
                self.accept_parent_delivery(row, record, stored, predecessor)
                    .await?;
                return Ok(ParentRecovery::Settled(parent));
            }
            Ok(ParentDeliveryEvidence::Replace(write)) => {
                return Ok(ParentRecovery::Replace(write));
            }
            Err(error) if !expired && !matches!(error, HostError::ParentBinding(_)) => {
                return Err(parent_delivery_retry(error, deadline));
            }
            Ok(ParentDeliveryEvidence::Absent) if !expired => return Err(waiting()),
            Ok(ParentDeliveryEvidence::Absent) => HostError::ParentObservation(
                "the replacement message is absent and its recovery window expired",
            ),
            Err(error) => error,
        };
        Err(self
            .block_parent_delivery(row, record, record, stored, cause)
            .await?)
    }

    pub(super) async fn deliver_parent(
        &self,
        row: &TaskRow,
        mut write: ParentWrite,
        prior: Option<&ParentDelivery>,
    ) -> Result<bool, ServiceError> {
        let existing = prior.filter(|record| Some(record.command.as_str()) == write.command_id());
        if let Some(record) = existing {
            if record.result == ParentResult::Accepted {
                return Ok(false);
            }
            let stored = StoredParent::read(record)?;
            if stored.unresolved() {
                return Err(parent_delivery_retry(
                    HostError::Uncertain,
                    stored.deadline(record),
                ));
            }
            parent_due(record)?;
            write.use_frozen(stored.write)?;
            if write.command_id() != Some(&record.command) {
                return Err(HostError::Binding.into());
            }
        }
        let prior = prior.filter(|record| record.result == ParentResult::Pending);
        self.send_parent_attempt(row, write, prior, false).await
    }

    pub(super) async fn send_parent_attempt(
        &self,
        row: &TaskRow,
        write: ParentWrite,
        prior: Option<&ParentDelivery>,
        replaced: bool,
    ) -> Result<bool, ServiceError> {
        let frozen = write.freeze();
        let preparing = frozen
            .checkpoint()
            .is_some_and(|value| value.preparing_launch);
        if !write.starts_turn() {
            return self
                .write_parent(row, write, preparing)
                .await
                .map(|()| true)
                .map_err(|error| match error {
                    ParentSendError::NotSent(error) => self.parent_not_sent(error),
                    other => HostError::from(other).into(),
                });
        }
        let (record, mut stored) = self
            .begin_parent_delivery(row, &write, prior, replaced)
            .await?;
        match self.write_parent(row, write, preparing).await {
            Ok(()) => {
                self.accept_parent_delivery(row, &record, stored, None)
                    .await?;
                Ok(true)
            }
            Err(ParentSendError::Unknown(error)) => {
                Err(parent_delivery_retry(error, record.due_ms))
            }
            Err(ParentSendError::NotSent(error)) if replaced => {
                // The ordered guard refused the replacement before sending. Keep
                // the original identity available for another observation.
                let original = prior.ok_or(ServiceError::Input)?;
                Err(self
                    .block_parent_delivery(
                        row,
                        &record,
                        original,
                        StoredParent::read(original)?,
                        error,
                    )
                    .await?)
            }
            Err(ParentSendError::NotSent(error @ HostError::ParentNotAuthorized)) => Err(self
                .block_parent_delivery(row, &record, &record, stored, error)
                .await?),
            Err(error @ (ParentSendError::Rejected | ParentSendError::InitialMessageRejected))
                if !replaced =>
            {
                let command = stored
                    .write
                    .replace_command(matches!(error, ParentSendError::InitialMessageRejected))
                    .ok_or(ServiceError::Input)?;
                self.retry_parent_delivery(
                    row,
                    &record,
                    stored,
                    command,
                    HostError::ParentHoldRejected,
                )
                .await
            }
            Err(ParentSendError::NotSent(error)) => {
                self.retry_parent_delivery(row, &record, stored, record.command.clone(), error)
                    .await
            }
            Err(ParentSendError::Rejected | ParentSendError::InitialMessageRejected) => Err(self
                .block_parent_delivery(row, &record, &record, stored, HostError::ParentHoldRejected)
                .await?),
        }
    }

    async fn retry_parent_delivery(
        &self,
        row: &TaskRow,
        record: &ParentDelivery,
        mut stored: StoredParent,
        command: String,
        error: HostError,
    ) -> Result<bool, ServiceError> {
        stored.stage = ParentStage::Ready;
        let next = stored.delivery(record.version, command, retry_ms())?;
        self.state.lock().await.store.update_parent_delivery(
            &row.task.identity().id,
            row.version,
            record,
            &next,
            None,
        )?;
        Err(parent_delivery_retry(error, next.due_ms))
    }

    async fn block_parent_delivery(
        &self,
        row: &TaskRow,
        record: &ParentDelivery,
        observed: &ParentDelivery,
        mut stored: StoredParent,
        cause: HostError,
    ) -> Result<ServiceError, StoreError> {
        stored.stage = ParentStage::Blocked;
        let reason = cause.to_string();
        stored.block = Some(
            if matches!(cause, HostError::Binding | HostError::ParentBinding(_)) {
                ParentBlock::Binding(reason.clone())
            } else {
                ParentBlock::Observation(reason.clone())
            },
        );
        let blocked = stored.delivery(row.version, observed.command.clone(), observed.due_ms)?;
        let mut audit = crate::event("parent_delivery_blocked");
        audit.detail = serde_json::json!({
            "command": observed.command, "replacement": stored.replaced, "reason": reason,
        })
        .to_string();
        self.state.lock().await.store.update_parent_delivery(
            &row.task.identity().id,
            row.version,
            record,
            &blocked,
            Some(&audit),
        )?;
        Ok(stored.blocked_error())
    }

    async fn write_parent(
        &self,
        row: &TaskRow,
        write: ParentWrite,
        preparing: bool,
    ) -> Result<(), ParentSendError> {
        let id = &row.task.identity().id;
        let starts_turn = write.starts_turn();
        let checkout = PathBuf::from(&write.binding().worktree_path);
        let mut journal = self.delivery_snooze_journal(Some(id));
        let result = self
            .host
            .write_parent(write, |update| {
                journal
                    .authorize(update, |state| {
                        let dispatch = state.dispatch_mode();
                        let fresh = self.lookup(state, id).map_err(|error| match error {
                            ServiceError::Missing => HostError::ParentNotAuthorized,
                            _ => HostError::Uncertain,
                        })?;
                        if fresh != *row
                            || dispatch == DispatchMode::Stopped
                            || starts_turn
                                && !wants_parent_hold(
                                    row,
                                    dispatch,
                                    preparing
                                        && dispatch.allows_launch(
                                            state
                                                .first_launch(&row.task)
                                                .map_err(|_| HostError::Uncertain)?,
                                        ),
                                    self.active_parent_role(&row.task, &checkout)
                                        || self
                                            .batch_has_active_children(state, &row.task)
                                            .map_err(|_| HostError::Uncertain)?,
                                    crate::now_ms(),
                                )
                        {
                            return Err(HostError::ParentNotAuthorized);
                        }
                        Ok(())
                    })
                    .map_err(|error| match error {
                        HostError::Uncertain => HostError::ParentObservation(
                            "the task state or snooze journal was unavailable before the send",
                        ),
                        other => other,
                    })
            })
            .await;
        journal.settle().await;
        result
    }

    pub(super) async fn begin_parent_delivery(
        &self,
        row: &TaskRow,
        write: &ParentWrite,
        prior: Option<&ParentDelivery>,
        replaced: bool,
    ) -> Result<(ParentDelivery, StoredParent), ServiceError> {
        let mut predecessors = Vec::new();
        if replaced {
            let original = StoredParent::read(prior.ok_or(ServiceError::Input)?)?;
            predecessors = original.predecessors;
            predecessors.push(original.write);
        }
        let stored = StoredParent {
            write: write.freeze().clone(),
            stage: ParentStage::Observing,
            replaced,
            predecessors,
            block: None,
        };
        let record = stored.delivery(
            row.version,
            write.command_id().ok_or(ServiceError::Input)?.to_owned(),
            ms(crate::now_ms().saturating_add(PARENT_OBSERVATION_MS)),
        )?;
        let id = &row.task.identity().id;
        let mut state = self.state.lock().await;
        // Recovery still needs the original if the process stops before the send guard.
        if let Some(prior) = prior {
            let superseded = if replaced {
                stored
                    .predecessors
                    .last()
                    .and_then(FrozenParentWrite::hold_label)
                    != stored.write.hold_label()
            } else if prior.command != record.command {
                if StoredParent::read(prior)?.unresolved() {
                    return Err(StoreError::StaleTask.into());
                }
                true
            } else {
                false
            };
            let audit = superseded.then(|| {
                let mut audit = crate::event("parent_delivery_superseded");
                audit.detail = serde_json::json!({
                    "command": prior.command, "replacement": record.command,
                    "version": prior.version, "currentVersion": row.version,
                })
                .to_string();
                audit
            });
            state
                .store
                .update_parent_delivery(id, row.version, prior, &record, audit.as_ref())?;
        } else if !state.store.freeze_parent_delivery(id, &record)? {
            return Err(StoreError::StaleTask.into());
        }
        if row.task.run().is_none() {
            state.observe_wait(&row.task, Some(WaitReason::Starting))?;
            self.publish(id, row.version);
        } else {
            self.publish_detail(id, row.version);
        }
        Ok((record, stored))
    }

    async fn accept_parent_delivery(
        &self,
        row: &TaskRow,
        record: &ParentDelivery,
        mut stored: StoredParent,
        predecessor: Option<usize>,
    ) -> Result<(), ServiceError> {
        let predecessors = std::mem::take(&mut stored.predecessors);
        if let Some(index) = predecessor {
            stored.write = predecessors
                .into_iter()
                .nth(index)
                .ok_or(ServiceError::Input)?;
        }
        let deadline = crate::now_ms().saturating_add(PARENT_START_TIMEOUT_MS);
        let command = stored
            .write
            .command_id()
            .ok_or(ServiceError::Input)?
            .to_owned();
        let mut accepted = stored.delivery(row.version, command, ms(deadline))?;
        accepted.result = ParentResult::Accepted;
        self.state.lock().await.store.update_parent_delivery(
            &row.task.identity().id,
            row.version,
            record,
            &accepted,
            None,
        )?;
        Ok(())
    }

    pub(super) fn parent_not_sent(&self, reason: impl std::fmt::Display) -> ServiceError {
        ServiceError::ParentNotSent {
            reason: reason.to_string(),
            retry_at: self.host.request_retry_at(),
        }
    }

    pub(super) async fn bind_acp(
        &self,
        task: &str,
        controller: [u8; 32],
        scope: &ControllerScope,
    ) -> Result<MintedSession, ServiceError> {
        let state = self.state.lock().await;
        let row = self.lookup(&state, task)?;
        scope.task(&state, row.task.identity())?;
        self.resolve_project(&state, row.task.identity())?;
        let checkout = nucleus_work::checkout_path(
            self.storage.work().path(),
            &row.task.identity().repository,
            task,
        );
        let (session_id, binding_path, scratch_dir) = self.acp_paths(&checkout)?;
        let binding = Binding {
            session_id: session_id.clone(),
            task_id: task.into(),
            endpoint: self.callback,
            credential: random_key()?,
            command_credential: None,
            scratch_dir: Some(scratch_dir),
        };
        write_reader(&state, &binding_path, &binding, controller, scope.actor())?;
        self.publish(task, row.version);
        Ok(MintedSession {
            session_id,
            binding_path,
        })
    }

    pub(super) async fn ensure_parent_reader(
        &self,
        task: &str,
        checkout: &Path,
    ) -> Result<(), ServiceError> {
        let state = self.state.lock().await;
        let _ = self.lookup(&state, task)?;
        let (session_id, binding_path, scratch_dir) = self.acp_paths(checkout)?;
        if let Some(verifier) = state.store.acp_session(task)?
            && let Some(mut binding) = existing_binding::<Binding>(&binding_path)?
        {
            if binding.task_id != task
                || binding.session_id != session_id
                || !bool::from(verifier.reader.ct_eq(&digest(&binding.credential)))
            {
                return Err(ServiceError::AcpBinding);
            }
            if binding.scratch_dir.as_ref() != Some(&scratch_dir)
                || binding.endpoint != self.callback
            {
                binding.scratch_dir = Some(scratch_dir);
                binding.endpoint = self.callback;
                let (file, directory) = prepare_binding(&binding_path, &binding)?;
                publish_binding(file, &binding_path, directory)?;
            }
            return Ok(());
        }
        write_reader(
            &state,
            &binding_path,
            &Binding {
                session_id,
                task_id: task.into(),
                endpoint: self.callback,
                credential: random_key()?,
                command_credential: None,
                scratch_dir: Some(scratch_dir),
            },
            [0; 32],
            None,
        )
    }

    fn acp_paths(&self, checkout: &Path) -> Result<(String, PathBuf, PathBuf), ServiceError> {
        let session_id = session_id(checkout);
        let root = self.storage.database();
        let relative_scratch = Path::new(SESSION_SCRATCH).join(&session_id);
        let scratch = root.path().join(&relative_scratch);
        if scratch.starts_with(checkout) || scratch.starts_with(self.storage.scratch().path()) {
            return Err(ServiceError::AcpBinding);
        }
        root.ensure_child(&relative_scratch)?;
        let binding_path = self.acp_binding_path(&session_id)?;
        Ok((session_id, binding_path, scratch))
    }

    fn acp_binding_path(&self, session_id: &str) -> Result<PathBuf, ServiceError> {
        let root = self.storage.database();
        root.ensure_child(Path::new(BINDINGS))?;
        let directory = root.path().join(BINDINGS);
        if !symlink_metadata(&directory).is_ok_and(|metadata| {
            metadata.is_dir() && metadata.permissions().mode() & GROUP_OR_OTHER_PERMISSIONS == 0
        }) {
            return Err(ServiceError::AcpBinding);
        }
        Ok(directory.join(format!("{session_id}.json")))
    }

    pub(super) fn ensure_inbox_binding(&self, directory: &Path) -> Result<[u8; 32], ServiceError> {
        let session_id = session_id(directory);
        let path = self.acp_binding_path(&session_id)?;
        let key = match existing_binding::<InboxBinding>(&path)? {
            Some(binding) if binding.session_id == session_id => {
                if binding.endpoint == self.callback {
                    return Ok(binding.inbox_credential);
                }
                binding.inbox_credential
            }
            Some(_) => return Err(ServiceError::AcpBinding),
            None => random_key()?,
        };
        let binding = InboxBinding {
            session_id,
            endpoint: self.callback,
            inbox_credential: key,
        };
        let (file, directory) = prepare_binding(&path, &binding)?;
        publish_binding(file, &path, directory)?;
        Ok(key)
    }

    pub(super) async fn acp_reader(&self, task: &str, key: &[u8; 32]) -> Option<[u8; 32]> {
        self.storage.database().verify().ok()?;
        let state = self.state.lock().await;
        SessionAccess::Read
            .authenticate(&state, task, key)
            .map(|session| session.controller)
    }

    pub(super) async fn acp_credential(
        &self,
        selector: &str,
        key: &[u8; 32],
        access: SessionAccess,
    ) -> Option<(String, AcpSession)> {
        self.storage.database().verify().ok()?;
        let state = self.state.lock().await;
        if !selector.contains('#') {
            return access
                .authenticate(&state, selector, key)
                .map(|session| (selector.into(), session));
        }
        crate::numbers::TaskReference::parse(selector)
            .ok()?
            .candidates(&state)
            .ok()?
            .into_iter()
            .find_map(|id| {
                access
                    .authenticate(&state, &id, key)
                    .map(|session| (id, session))
            })
    }
}

#[derive(Clone, Copy)]
pub(super) enum SessionAccess {
    Read,
    Write,
}

impl SessionAccess {
    fn authenticate(self, state: &State, task: &str, key: &[u8; 32]) -> Option<AcpSession> {
        let session = state.store.acp_session(task).ok()??;
        let expected = match self {
            Self::Read => session.reader,
            Self::Write => session.writer?,
        };
        bool::from(expected.ct_eq(&digest(key))).then_some(session)
    }
}

fn existing_binding<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, ServiceError> {
    let file = match open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(file) => File::from(file),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(_) => return Err(ServiceError::AcpBinding),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.permissions().mode() & GROUP_OR_OTHER_PERMISSIONS != 0
        || metadata.len() > 4096
    {
        return Err(ServiceError::AcpBinding);
    }
    serde_json::from_reader(file.take(4096))
        .map(Some)
        .map_err(|_| ServiceError::AcpBinding)
}

fn write_reader(
    state: &State,
    path: &Path,
    binding: &Binding,
    controller: [u8; 32],
    controller_thread: Option<&str>,
) -> Result<(), ServiceError> {
    let (temporary, directory) = prepare_binding(path, binding)?;
    // Rebinding revokes old credentials even if writing the pointer is interrupted.
    state.store.bind_acp_reader(
        &binding.task_id,
        digest(&binding.credential),
        controller,
        controller_thread,
    )?;
    publish_binding(temporary, path, directory)
}

fn prepare_binding<'a>(
    path: &'a Path,
    binding: &impl Serialize,
) -> Result<(tempfile::NamedTempFile, &'a Path), ServiceError> {
    let directory = path.parent().ok_or(ServiceError::AcpBinding)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(temporary.as_file_mut(), binding)
        .map_err(|_| ServiceError::AcpBinding)?;
    nucleus_core::durability::sync_all(temporary.as_file())?;
    Ok((temporary, directory))
}

fn publish_binding(
    temporary: tempfile::NamedTempFile,
    path: &Path,
    directory: &Path,
) -> Result<(), ServiceError> {
    temporary
        .persist(path)
        .map_err(|_| ServiceError::AcpBinding)?;
    nucleus_core::durability::sync_all(&File::open(directory)?)?;
    Ok(())
}

pub(super) fn writer_controller(state: &State, task: &str, key: &[u8; 32]) -> Option<[u8; 32]> {
    SessionAccess::Write
        .authenticate(state, task, key)
        .map(|session| session.controller)
}

fn random_key() -> Result<[u8; 32], ServiceError> {
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|_| ServiceError::AcpBinding)?;
    Ok(key)
}

fn digest(key: &[u8; 32]) -> [u8; 32] {
    Sha256::digest(key).into()
}
