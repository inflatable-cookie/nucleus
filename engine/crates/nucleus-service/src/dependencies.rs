use std::{
    collections::{HashMap, hash_map},
    sync::Arc,
};

use nucleus_core::{Authority, Entry, Phase, Task};
use nucleus_store::{Dependencies, DependencyEdit, StoreError, TaskRow};
use nucleus_work::Landing;
use serde::{Deserialize, Serialize};

use crate::{
    ControllerScope, Service, ServiceError, State, event, report_only::PlannerNotice,
    schedule::Priority,
};

pub(super) fn checks_prerequisites(task: &Task) -> bool {
    !matches!(
        task.phase(),
        Phase::Done | Phase::Cancelled | Phase::Closing
    ) && task.run().is_none()
        && task.hold().is_none()
        && task.question().is_none()
}

const MAX_PREREQUISITES: usize = 100;
const MAX_REFERENCE_LENGTH: usize = 160;
const MAX_REASON_LENGTH: usize = 4000;

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum DependencyCommand {
    SetDependencies {
        version: i64,
        depends_on: Vec<String>,
    },
    ApplyDependencies {
        version: i64,
        depends_on: Vec<String>,
        reason: Option<String>,
    },
    SetPrerequisiteWait {
        version: i64,
        waits_for: Vec<String>,
        reason: String,
    },
}

impl DependencyCommand {
    fn parts(&self) -> Result<(i64, &[String], Option<&str>), ServiceError> {
        let (version, references, reason) = match self {
            Self::SetDependencies {
                version,
                depends_on,
            } => (*version, depends_on, None),
            Self::ApplyDependencies {
                version,
                depends_on,
                reason,
            } => (*version, depends_on, reason.as_deref()),
            Self::SetPrerequisiteWait {
                version,
                waits_for,
                reason,
            } => {
                let reason = reason.trim();
                if reason.is_empty() || reason.chars().count() > MAX_REASON_LENGTH {
                    return Err(ServiceError::DependencyInput(
                        "prerequisite waits require a reason of 1 to 4000 characters".into(),
                    ));
                }
                (*version, waits_for, Some(reason))
            }
        };
        Ok((version, references, reason))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyState {
    Satisfied,
    Pending,
    Cancelled,
    Missing,
}

impl DependencyState {
    fn for_phase(phase: Phase) -> Self {
        match phase {
            Phase::Done => Self::Satisfied,
            Phase::Cancelled => Self::Cancelled,
            _ => Self::Pending,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DependencyFact {
    pub task_id: String,
    pub reference: String,
    pub title: Option<String>,
    pub phase: Option<Phase>,
    pub status: DependencyState,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrerequisiteWaitView {
    pub reason: String,
    pub released_at_ms: Option<i64>,
    pub prerequisites: Vec<DependencyFact>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DependencyStatus {
    pub dependencies: Vec<DependencyFact>,
    pub prerequisite_wait: Option<PrerequisiteWaitView>,
    pub blocking: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DependencyEdits {
    pub set_dependencies: bool,
    pub set_prerequisite_wait: bool,
}

impl DependencyEdits {
    fn for_task(task: &Task, open_wait: bool) -> Self {
        let dispatched = task.dispatch_started();
        Self {
            set_dependencies: !dispatched
                && (task.phase() == Phase::Queued
                    || (task.identity().entry == Entry::ReviewEntry
                        && task.phase() == Phase::Reviewing
                        && task.question().is_none()
                        && task.verdict().is_none())),
            set_prerequisite_wait: dispatched
                && match task.phase() {
                    // The review can settle while an open wait still fences merge.
                    Phase::Merging => open_wait,
                    Phase::Queued | Phase::Closing | Phase::Done | Phase::Cancelled => false,
                    _ => true,
                },
        }
    }

    pub(super) fn read(
        state: &State,
        task: &Task,
        authority: Option<&Authority>,
        status: &DependencyStatus,
    ) -> Self {
        if authority.is_none_or(|actor| state.command_authority(actor).is_err()) {
            return Self::unavailable();
        }
        let mut edits = Self::for_task(
            task,
            status
                .prerequisite_wait
                .as_ref()
                .is_some_and(|wait| wait.released_at_ms.is_none()),
        );
        edits.set_dependencies &= status
            .dependencies
            .iter()
            .all(|fact| !fact.task_id.is_empty());
        if let Some(wait) = &status.prerequisite_wait {
            edits.set_prerequisite_wait &= wait
                .prerequisites
                .iter()
                .all(|fact| !fact.task_id.is_empty());
        }
        edits
    }

    pub(super) const fn unavailable() -> Self {
        Self {
            set_dependencies: false,
            set_prerequisite_wait: false,
        }
    }
}

impl DependencyStatus {
    pub(super) fn read(
        state: &State,
        row: &TaskRow,
        scope: &ControllerScope,
    ) -> Result<Self, ServiceError> {
        let id = &row.task.identity().id;
        let dependencies = state.store.dependencies(id)?;
        let blocking = !matches!(
            row.task.phase(),
            Phase::Done | Phase::Cancelled | Phase::Closing
        ) && state.store.dependency_blocked(id)?;
        Self::from_facts(&dependencies, blocking, |id| match state.store.row(id) {
            Ok(row) => Ok(fact(state, id, scope, row.as_ref())),
            Err(StoreError::UnreadableTask(row)) => Ok(unreadable_fact(state, scope, &row)),
            Err(error) => Err(error.into()),
        })
    }

    pub(super) fn listed(
        dependencies: &Dependencies,
        blocking: bool,
        prerequisites: &mut Prerequisites<'_>,
    ) -> Result<Self, ServiceError> {
        Self::from_facts(dependencies, blocking, |id| prerequisites.fact(id))
    }

    fn from_facts(
        dependencies: &Dependencies,
        blocking: bool,
        mut resolve: impl FnMut(&str) -> Result<DependencyFact, ServiceError>,
    ) -> Result<Self, ServiceError> {
        let mut facts = |ids: &[String]| -> Result<Vec<_>, ServiceError> {
            ids.iter().map(|id| resolve(id.as_str())).collect()
        };
        let prerequisite_wait = dependencies
            .wait
            .as_ref()
            .map(|wait| -> Result<_, ServiceError> {
                Ok(PrerequisiteWaitView {
                    reason: wait.reason.clone(),
                    released_at_ms: wait.released_at_ms,
                    prerequisites: facts(&wait.ids)?,
                })
            })
            .transpose()?;
        Ok(Self {
            dependencies: facts(&dependencies.before_dispatch)?,
            prerequisite_wait,
            blocking,
        })
    }
}

/// Prerequisite facts for one task listing.
///
/// Rows the listing already presents are held, so their facts need no second
/// read; every other prerequisite is read once from the store. That covers a
/// prerequisite outside the listing's scope, which the facts describe without
/// its details.
pub(super) struct Prerequisites<'a> {
    state: &'a State,
    scope: &'a ControllerScope,
    rows: HashMap<String, Result<Option<Arc<TaskRow>>, nucleus_store::UnreadableTask>>,
}

impl<'a> Prerequisites<'a> {
    pub(super) fn new(state: &'a State, scope: &'a ControllerScope) -> Self {
        Self {
            state,
            scope,
            rows: HashMap::new(),
        }
    }

    /// Hold a row this listing presents, so its facts cost no store read.
    pub(super) fn hold(&mut self, row: Arc<TaskRow>) {
        self.rows
            .insert(row.task.identity().id.clone(), Ok(Some(row)));
    }

    fn fact(&mut self, id: &str) -> Result<DependencyFact, ServiceError> {
        let row = match self.rows.entry(id.to_owned()) {
            hash_map::Entry::Occupied(entry) => entry.into_mut(),
            hash_map::Entry::Vacant(entry) => entry.insert(match self.state.store.row(id) {
                Ok(row) => Ok(row.map(Arc::new)),
                Err(StoreError::UnreadableTask(row)) => Err(*row),
                Err(error) => return Err(error.into()),
            }),
        };
        Ok(match row {
            Ok(row) => fact(self.state, id, self.scope, row.as_ref().map(Arc::as_ref)),
            Err(damaged) => unreadable_fact(self.state, self.scope, damaged),
        })
    }
}

fn unreadable_fact(
    state: &State,
    scope: &ControllerScope,
    row: &nucleus_store::UnreadableTask,
) -> DependencyFact {
    let visible = scope.task(state, &row.identity).is_ok();
    DependencyFact {
        task_id: if visible {
            row.identity.id.clone()
        } else {
            String::new()
        },
        reference: if visible {
            row.reference.clone()
        } else {
            String::new()
        },
        phase: visible.then_some(Phase::Error),
        title: None,
        status: DependencyState::Pending,
    }
}

fn fact(state: &State, id: &str, scope: &ControllerScope, row: Option<&TaskRow>) -> DependencyFact {
    match row {
        Some(row) => {
            let visible = scope.task(state, row.task.identity()).is_ok();
            let phase = row.task.phase();
            DependencyFact {
                reference: if visible {
                    row.reference().into_owned()
                } else {
                    String::new()
                },
                title: visible.then(|| crate::titles::brief(&row.task)),
                task_id: if visible {
                    id.to_owned()
                } else {
                    String::new()
                },
                phase: visible.then_some(phase),
                status: DependencyState::for_phase(phase),
            }
        }
        None => DependencyFact {
            reference: id.into(),
            task_id: id.into(),
            title: None,
            phase: None,
            status: DependencyState::Missing,
        },
    }
}

fn require_visible_dependencies(
    state: &State,
    scope: &ControllerScope,
    ids: &[String],
) -> Result<(), ServiceError> {
    for id in ids {
        if let Some(row) = state.store.row(id)? {
            scope.task(state, row.task.identity())?;
        }
    }
    Ok(())
}

pub(super) fn describe_dependency_error(
    state: &State,
    scope: &ControllerScope,
    error: StoreError,
) -> ServiceError {
    let StoreError::DependencyCycle { path } = error else {
        return error.into();
    };
    let path = path
        .into_iter()
        .map(|id| match state.store.row(&id) {
            Ok(Some(row)) if scope.task(state, row.task.identity()).is_ok() => {
                row.reference().into_owned()
            }
            _ => "[unavailable task]".into(),
        })
        .collect();
    StoreError::DependencyCycle { path }.into()
}

impl Service {
    pub(super) fn resolve_dependencies(
        &self,
        state: &State,
        identity: &nucleus_core::Identity,
        inputs: &[String],
        scope: &ControllerScope,
    ) -> Result<(Vec<String>, bool), ServiceError> {
        if inputs.len() > MAX_PREREQUISITES {
            return Err(ServiceError::DependencyInput(
                "at most 100 prerequisites are allowed".into(),
            ));
        }
        let mut blocked = false;
        let mut ids = Vec::with_capacity(inputs.len());
        for named in inputs {
            if named.is_empty() || named.chars().count() > MAX_REFERENCE_LENGTH {
                return Err(ServiceError::DependencyInput(
                    "prerequisites must have 1 to 160 characters".into(),
                ));
            }
            let missing = || {
                ServiceError::DependencyInput(format!(
                    "prerequisite task does not exist: {named}. Submit prerequisites first."
                ))
            };
            let id = if named.contains('#') {
                self.resolve_reference_in_state(state, named, scope, Some(&identity.repository))
                    .map_err(|error| match error {
                        ServiceError::TaskReferenceMissing => missing(),
                        error => error,
                    })?
            } else {
                named.clone()
            };
            if id == identity.id {
                return Err(ServiceError::DependencyInput(
                    "a task cannot depend on itself".into(),
                ));
            }
            let prerequisite = state.store.row(&id)?.ok_or_else(missing)?;
            self.task_scope(prerequisite.task.identity())?;
            scope.task(state, prerequisite.task.identity())?;
            blocked |= prerequisite.task.phase() != Phase::Done;
            ids.push(id);
        }
        ids.sort_unstable();
        if ids.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(ServiceError::DependencyInput(
                "duplicate prerequisite task IDs".into(),
            ));
        }
        Ok((ids, blocked))
    }

    pub(super) fn amended_dependencies(
        &self,
        state: &State,
        scope: &ControllerScope,
        prior: &Task,
        before: &[String],
        after: &[String],
    ) -> Result<Option<Vec<String>>, ServiceError> {
        if before == after {
            return Ok(None);
        }
        if !DependencyEdits::for_task(prior, false).set_dependencies {
            return Err(ServiceError::DependencyEdit(
                "dependencies can only change before dispatch begins",
            ));
        }
        require_visible_dependencies(
            state,
            scope,
            &state
                .store
                .dependencies(&prior.identity().id)?
                .before_dispatch,
        )?;
        let (ids, _) = self.resolve_dependencies(state, prior.identity(), after, scope)?;
        Ok(Some(ids))
    }

    /// Apply an owner dependency edit against the observed task version.
    ///
    /// # Errors
    /// Returns an error for invalid references, stale state or lost owner authority.
    pub async fn command_dependencies(
        &self,
        id: &str,
        authority: &Authority,
        command: DependencyCommand,
    ) -> Result<TaskRow, ServiceError> {
        self.command_dependencies_in_scope(
            id,
            authority,
            command,
            None,
            &ControllerScope::default(),
        )
        .await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "validate and commit the phase-specific dependency edit under one fence"
    )]
    pub(super) async fn command_dependencies_in_scope(
        &self,
        id: &str,
        authority: &Authority,
        command: DependencyCommand,
        session: Option<&crate::acp::WriteAccess>,
        scope: &ControllerScope,
    ) -> Result<TaskRow, ServiceError> {
        let fence = self.task_fence(id).await;
        let _fence = if session.is_some() {
            fence
                .try_lock_owned()
                .map_err(|_| ServiceError::EffectInProgress)?
        } else {
            fence.lock_owned().await
        };
        self.storage.database().verify()?;
        let mut state = self.state.lock().await;
        let mut row = self.lookup(&state, id)?;
        let task = &row.task;
        scope.task(&state, task.identity())?;
        if let Some(session) = session
            && crate::acp::writer_controller(&state, id, &session.credential)
                != Some(session.controller)
        {
            return Err(ServiceError::AcpUnauthorized);
        }
        state.command_authority(authority)?;
        let (version, named, mut reason) = command.parts()?;
        if matches!(command, DependencyCommand::ApplyDependencies { .. }) {
            reason = if task.dispatch_started() {
                Some(
                    reason
                        .map(str::trim)
                        .filter(|reason| {
                            !reason.is_empty() && reason.chars().count() <= MAX_REASON_LENGTH
                        })
                        .ok_or_else(|| {
                            ServiceError::DependencyInput(
                                "post-dispatch waits require a reason of 1 to 4000 characters"
                                    .into(),
                            )
                        })?,
                )
            } else {
                None
            };
        }
        if row.version != version {
            return Err(StoreError::StaleTask.into());
        }
        let prior = state.store.dependencies(id)?;
        let edits = DependencyEdits::for_task(
            task,
            prior
                .wait
                .as_ref()
                .is_some_and(|wait| wait.released_at_ms.is_none()),
        );
        match reason {
            None if !edits.set_dependencies => {
                return Err(ServiceError::DependencyEdit(
                    "dependencies can only change before dispatch begins",
                ));
            }
            Some(_) if !edits.set_prerequisite_wait => {
                return Err(ServiceError::DependencyEdit(
                    "prerequisite waits require a dispatched, unmerged task before merge intent",
                ));
            }
            _ => {}
        }
        let current_ids = if reason.is_some() {
            prior
                .wait
                .as_ref()
                .map_or(&[][..], |wait| wait.ids.as_slice())
        } else {
            &prior.before_dispatch
        };
        require_visible_dependencies(&state, scope, current_ids)?;
        let (ids, _) = self.resolve_dependencies(&state, task.identity(), named, scope)?;
        let (kind, edit) = match reason {
            None if ids == prior.before_dispatch => return Ok(row),
            None => ("dependencies_changed", DependencyEdit::BeforeDispatch(&ids)),
            Some(reason) => {
                let unchanged = prior.wait.as_ref().map_or(ids.is_empty(), |wait| {
                    wait.released_at_ms.is_none() && wait.ids == ids && wait.reason == reason
                });
                if unchanged {
                    return Ok(row);
                }
                let kind = if ids.is_empty() {
                    "prerequisite_wait_cleared"
                } else {
                    "prerequisite_wait_set"
                };
                (kind, DependencyEdit::Wait { ids: &ids, reason })
            }
        };
        let mut audit = event(kind);
        audit.detail = serde_json::json!({
            "actor": crate::planning::stamp(authority).actor,
            "previous": if reason.is_some() { prior.wait.as_ref().map(|wait| &wait.ids) } else { Some(&prior.before_dispatch) },
            "prerequisites": ids,
            "reason": reason,
        }).to_string();
        row.version = state
            .edit_board_dependency(task, |store, clock| {
                store.edit_dependencies(id, version, edit, &audit, clock)
            })
            .map_err(|error| describe_dependency_error(&state, scope, error))?;
        self.desire_title(&mut state, task, row.number);
        self.wake_task(&mut state, id, row.version, Priority::Wake);
        Ok(row)
    }

    /// Release at most once. A release wakes normal handling and changes no run,
    /// question, approval or hold.
    pub(super) async fn reconcile_prerequisites(
        &self,
        row: &TaskRow,
    ) -> Result<bool, ServiceError> {
        if row.task.phase().is_terminal() {
            return Ok(false);
        }
        let id = &row.task.identity().id;
        let state = self.state.lock().await;
        let Some(wait) = state
            .store
            .dependencies(id)?
            .wait
            .filter(|wait| wait.released_at_ms.is_none())
        else {
            return Ok(false);
        };
        for id in &wait.ids {
            if state
                .store
                .row(id)?
                .is_none_or(|row| row.task.phase() != Phase::Done)
            {
                return Ok(false);
            }
        }
        let mut audit = event("prerequisite_wait_released");
        audit.detail =
            serde_json::json!({ "prerequisites": wait.ids, "reason": wait.reason }).to_string();
        drop(state);
        let _fence = self.effect(row).await?;
        let mut state = self.state.lock().await;
        let version = state.edit_board_dependency(&row.task, |store, clock| {
            store.edit_dependencies(id, row.version, DependencyEdit::ReleaseWait, &audit, clock)
        })?;
        self.desire_title(&mut state, &row.task, row.number);
        self.wake_task(&mut state, id, version, Priority::Wake);
        Ok(true)
    }

    /// Deliver the informational notice, returning whether it remains pending.
    pub(super) async fn notify_prerequisite_release(
        &self,
        row: &TaskRow,
    ) -> Result<bool, ServiceError> {
        let task = &row.task;
        let id = &task.identity().id;
        let pending = self
            .state
            .lock()
            .await
            .store
            .pending_prerequisite_notice(id)?;
        let Some((version, release)) = pending else {
            return Ok(false);
        };
        let text = format!(
            "Nucleus prerequisite wait cleared for {}\nReason: {}\nCompleted prerequisites: {}",
            row.reference(),
            release.reason,
            release.prerequisites.len(),
        );
        if self
            .send_planner_notice(row, PlannerNotice::PrerequisiteRelease(version), &text)
            .await?
        {
            return Ok(true);
        }
        Ok(self
            .state
            .lock()
            .await
            .store
            .pending_prerequisite_notice(id)?
            .is_some())
    }

    /// The recorded merge of each prerequisite that landed on this task's base.
    /// A report or a prerequisite on another base landed nothing here. The
    /// dependency gate has already required these prerequisites to be done.
    pub(super) async fn prerequisite_landings(
        &self,
        identity: &nucleus_core::Identity,
    ) -> Result<Vec<Landing>, ServiceError> {
        let state = self.state.lock().await;
        let mut landings = Vec::new();
        let execution = state.store.batch_execution(&identity.id)?;
        let task = execution.as_ref().map_or(&identity.id, |shard| &shard.task);
        for id in state.store.dependencies(task)?.before_dispatch {
            let (prerequisite, reference) = match state.store.row(&id) {
                Ok(Some(row)) => (row.task.identity().clone(), row.reference().into_owned()),
                Err(StoreError::UnreadableTask(row)) => (row.identity, row.reference),
                Ok(None) => continue,
                Err(error) => return Err(error.into()),
            };
            if prerequisite
                .repository
                .eq_ignore_ascii_case(&identity.repository)
                && prerequisite.base == identity.base
            {
                let batch_heads = state.store.batch_landings(&id)?;
                for commit in state
                    .store
                    .merge_commit(&id)?
                    .into_iter()
                    .chain(batch_heads)
                {
                    landings.push(Landing {
                        prerequisite: reference.clone(),
                        commit,
                    });
                }
            }
        }
        Ok(landings)
    }

    pub(super) async fn dependencies_blocked(&self, row: &TaskRow) -> Result<bool, ServiceError> {
        let state = self.state.lock().await;
        Ok(state.store.dependency_blocked(&row.task.identity().id)?)
    }

    pub(super) fn wake_dependents(&self, state: &mut State, id: &str) {
        let Ok(dependents) = state.store.dependents(id) else {
            // A parked dependency gets a periodic recheck if the wake query fails.
            return;
        };
        for (dependent, version) in dependents {
            if let Ok(Some(row)) = state.store.row(&dependent)
                && row.task.run().is_none()
                && row.task.hold().is_none()
                && row.task.question().is_none()
                && !row.task.phase().is_terminal()
                && !state.store.dependency_blocked(&dependent).unwrap_or(true)
                && !state.has_open_usage_decision(&row.task).unwrap_or(true)
            {
                let _ = state.enqueue_capacity(&row.task);
            }
            self.wake_task(state, &dependent, version, Priority::Wake);
        }
    }
}
