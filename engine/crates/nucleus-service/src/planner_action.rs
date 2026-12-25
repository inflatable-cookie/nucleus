//! Operator actions a planner takes on the operator's instruction (Spec 070
//! ruling 78). Each takes a [`Delegation`], records its intent before the
//! effect and its outcome after it.

use nucleus_core::{Authority, Command, Observed, profiles::BriefPolicy};
use nucleus_store::{
    ActionOutcome, DispatchSettings, EngineSettings, Hosts, PlannerAction, PlannerActionIntent,
    Profiles, ProjectSettings, Projects, RemovedRepository, SettingsFile, SettingsSnapshot,
    SettingsValue, StorageError, StoreError, TaskRow,
    planning::{
        Decision, DecisionAnswerInput, DecisionAnswerOrigin, ProjectRemoval,
        ProjectRemovalConfirmation,
    },
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    ControllerScope, Proof, Service, ServiceError, check_amendment, check_brief_size, dependencies,
    diagnostics::StateGuard,
    event, now_ms,
    planning::DecisionAnswerSource,
    project_archive::MAX_REASON_CHARS,
    web::{
        clear_claim, edit_registered_project, move_repository,
        settings::{host_view_with_status, storage_fields, storage_view},
    },
};

const LISTED_ACTIONS: u32 = 100;

/// A planner's proven authority for one action. It holds the state lock, so the
/// proof still holds when the effect publishes.
pub(crate) struct Delegation<'a> {
    state: StateGuard<'a>,
    actor: &'a str,
    reason: &'a str,
}

impl Delegation<'_> {
    pub(crate) fn begin(
        &self,
        action: &str,
        target: &str,
        change: &Value,
    ) -> Result<i64, StoreError> {
        self.state.store.begin_planner_action(&PlannerActionIntent {
            actor: self.actor,
            action,
            target,
            change,
            reason: self.reason,
            at_ms: now_ms(),
        })
    }

    pub(crate) fn finish(&self, record: i64, outcome: ActionOutcome) -> Result<(), ServiceError> {
        self.state
            .store
            .finish_planner_action(record, outcome)
            .map_err(ServiceError::PlannerActionUnrecorded)
    }

    fn finish_settings<S>(
        &self,
        record: i64,
        published: Result<(SettingsSnapshot<S>, bool), StorageError>,
        notify: impl FnOnce(),
    ) -> Result<(SettingsSnapshot<S>, bool), ServiceError> {
        let outcome = match &published {
            Ok(_) => ActionOutcome::Applied,
            Err(error) if error.may_have_published() => ActionOutcome::Uncertain,
            Err(_) => ActionOutcome::Refused,
        };
        let recorded = self.finish(record, outcome);
        // A refusal explains itself even when its outcome stays pending.
        let saved = published?;
        notify();
        recorded?;
        Ok(saved)
    }

    fn finish_task(
        &self,
        record: i64,
        result: Result<TaskRow, ServiceError>,
    ) -> Result<TaskMutation, ServiceError> {
        let outcome = if result.is_ok() {
            ActionOutcome::Applied
        } else {
            ActionOutcome::Refused
        };
        let recorded = self.finish(record, outcome);
        let row = result?;
        recorded?;
        Ok(TaskMutation { row, changed: true })
    }

    /// Check whether this exact action already committed a mutation for `id`.
    /// Returns `Ok(Some(TaskMutation { changed: false }))` only when the
    /// matching `applied` outcome is durably recorded (completing a `pending`
    /// outcome if its linked task event proves the mutation committed). A
    /// pre-mutation interruption without a linked task event returns `Ok(None)`
    /// so an independent change is never falsely attributed to it.
    fn retry_committed_task_action(
        &self,
        action: &str,
        id: &str,
        change: &Value,
        prior: &TaskRow,
    ) -> Result<Option<TaskMutation>, ServiceError> {
        let Some((record_id, outcome)) = self
            .state
            .store
            .find_planner_action_intent(action, id, change)?
        else {
            return Ok(None);
        };
        match outcome {
            ActionOutcome::Applied => Ok(Some(TaskMutation {
                row: prior.clone(),
                changed: false,
            })),
            ActionOutcome::Pending => {
                if !self
                    .state
                    .store
                    .task_has_planner_action_event(id, record_id)?
                {
                    return Ok(None);
                }
                self.state
                    .store
                    .finish_planner_action(record_id, ActionOutcome::Applied)
                    .map_err(ServiceError::PlannerActionUnrecorded)?;
                Ok(Some(TaskMutation {
                    row: prior.clone(),
                    changed: false,
                }))
            }
            _ => Ok(None),
        }
    }
}

/// Settings fields to replace at a revision the planner has read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SettingsChange {
    revision: String,
    reason: String,
    change: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InboxAnswerRequest {
    project: String,
    reason: String,
    answer: DecisionAnswerInput,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PauseChange {
    action: PauseAction,
    group: String,
    until_ms: u64,
    reason: String,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PauseAction {
    Record,
    #[serde(rename = "clear_fallback")]
    Clear,
}

#[derive(Serialize)]
pub(crate) struct DispatchChanged {
    #[serde(flatten)]
    saved: SettingsSnapshot<DispatchSettings>,
    /// False when the settings already held every requested value.
    changed: bool,
}

#[derive(Serialize)]
pub(crate) struct SettingsViewChanged {
    #[serde(flatten)]
    view: Value,
    /// False when the settings already held every requested value.
    changed: bool,
}

/// Release an operator-owned merge hold at the task version and hold identity
/// the planner read from Next.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MergeHoldReleaseRequest {
    version: i64,
    hold_id: String,
    reason: String,
    relayed: String,
}

/// Amend a brief to remove or replace an operator-owned merge hold at the task
/// version and hold identity the planner read from Next.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MergeHoldAmendRequest {
    version: i64,
    hold_id: String,
    reason: String,
    brief: String,
    brief_version: Option<u64>,
    relayed: String,
}

pub(crate) struct TaskMutation {
    pub(crate) row: TaskRow,
    /// False when an identical prior action already applied this change.
    pub(crate) changed: bool,
}

fn validate_delegation_input<'a>(
    scope: &'a ControllerScope,
    reason: &'a str,
) -> Result<(&'a str, &'a str), ServiceError> {
    let actor = scope.actor().ok_or(ServiceError::PlannerActionAuthority)?;
    let reason = reason.trim();
    if reason.is_empty() || reason.chars().count() > MAX_REASON_CHARS {
        return Err(ServiceError::PlannerActionReason);
    }
    Ok((actor, reason))
}

impl Service {
    /// Prove authority under the same lock that will publish the change.
    fn prove_delegation<'a>(
        &self,
        state: StateGuard<'a>,
        actor: &'a str,
        reason: &'a str,
    ) -> Result<Delegation<'a>, ServiceError> {
        Self::require_controller(&state, actor)?;
        if state.live_planner_project(actor).is_none() {
            return Err(ServiceError::PlannerActionAuthority);
        }
        self.storage.database().verify()?;
        Ok(Delegation {
            state,
            actor,
            reason,
        })
    }

    /// Prove that the caller is a verified planner thread of an active project
    /// and that it gave a reason.
    pub(crate) async fn delegation<'a>(
        &'a self,
        scope: &'a ControllerScope,
        reason: &'a str,
    ) -> Result<Delegation<'a>, ServiceError> {
        let (actor, reason) = validate_delegation_input(scope, reason)?;
        self.ensure_enrolled(actor).await?;
        self.prove_delegation(self.state.lock().await, actor, reason)
    }

    /// Change Dispatch settings for a planner. A request the settings already
    /// hold records nothing, and is done once no Stop is still owed to the runs.
    pub(crate) async fn set_dispatch_for_planner(
        &self,
        scope: &ControllerScope,
        request: SettingsChange,
    ) -> Result<DispatchChanged, ServiceError> {
        let SettingsChange {
            revision,
            reason,
            change,
        } = request;
        let mut delegation = self.delegation(scope, &reason).await?;
        let current = self.settings.read::<DispatchSettings>()?;
        if replaced("Dispatch", &current.value, &change)? == current.value {
            delegation
                .state
                .deliver_stop()
                .map_err(ServiceError::PlannerActionIncomplete)?;
            return Ok(DispatchChanged {
                saved: current,
                changed: false,
            });
        }
        let record =
            delegation.begin("dispatch.set", "dispatch", &Value::Object(change.clone()))?;
        let published = self
            .publish_dispatch(&mut delegation.state, revision, move |current| {
                *current = replaced("Dispatch", current, &change)?;
                Ok(())
            })
            .await;
        let delivered = delegation.state.deliver_stop();
        // The outcome is written once, from what this action itself did. A new
        // Stop fails with its wake, and no wake confirms an uncertain save.
        let outcome = match &published {
            Ok(published) if published.stopped && delivered.is_err() => ActionOutcome::Incomplete,
            Ok(_) => ActionOutcome::Applied,
            Err(error) if error.may_have_published() => ActionOutcome::Uncertain,
            Err(_) => ActionOutcome::Refused,
        };
        let recorded = delegation.finish(record, outcome);
        // A refusal explains itself even when its outcome stays pending.
        let published = published?;
        recorded?;
        if published.stopped {
            delivered.map_err(ServiceError::PlannerActionIncomplete)?;
        }
        Ok(DispatchChanged {
            saved: published.saved,
            changed: published.changed,
        })
    }

    /// Record an answer against the same decision the Inbox shows. The audit
    /// covers recording the answer. The scheduler owns any bound task effect.
    pub(crate) async fn answer_inbox_for_planner(
        &self,
        scope: &ControllerScope,
        id: &str,
        InboxAnswerRequest {
            project,
            reason,
            answer,
        }: InboxAnswerRequest,
    ) -> Result<Decision, ServiceError> {
        let delegation = self.delegation(scope, &reason).await?;
        let project = delegation
            .state
            .planning_project(scope, Some(&project))?
            .to_owned();
        self.record_instructed_inbox_answer(delegation, &project, id, answer)
    }

    fn record_instructed_inbox_answer(
        &self,
        mut delegation: Delegation<'_>,
        project: &str,
        id: &str,
        mut answer: DecisionAnswerInput,
    ) -> Result<Decision, ServiceError> {
        let prior = delegation
            .state
            .store
            .decision(project, id)?
            .ok_or(StoreError::PlanningMissing)?;
        if answer.note.is_some() {
            return Err(StoreError::PlanningInput("planning input is invalid").into());
        }
        answer.note = Some(delegation.reason.to_owned());
        prior.validate_answer(&answer, &DecisionAnswerOrigin::Instructed)?;
        let record = delegation.begin(
            "decision.answer",
            &format!("{project}/{id}"),
            &json!({"optionId": answer.option_id, "task": prior.task}),
        )?;
        let answered = self.record_decision_answer(
            &mut delegation.state,
            project,
            id,
            answer,
            DecisionAnswerSource::Instructed {
                thread: delegation.actor,
            },
        );
        let recorded = delegation.finish(
            record,
            if answered.is_ok() {
                ActionOutcome::Applied
            } else {
                ActionOutcome::Refused
            },
        );
        let answered = answered?;
        recorded?;
        Ok(answered)
    }

    pub(crate) async fn set_profiles_for_planner(
        &self,
        scope: &ControllerScope,
        request: SettingsChange,
    ) -> Result<Value, ServiceError> {
        let SettingsChange {
            revision,
            reason,
            change,
        } = request;
        let mut delegation = self.delegation(scope, &reason).await?;
        let current = self.settings.read::<Profiles>()?;
        // Profile notes and native feature values can contain private data.
        let value = replaced("Profiles", &current.value, &change)?;
        if revision == current.revision && value == current.value {
            return Ok(json!({"revision": current.revision, "changed": false}));
        }
        let record = delegation.begin(
            "profiles.set",
            "profiles",
            &json!({"fields": change.keys().collect::<Vec<_>>()}),
        )?;
        let published = self
            .publish_profiles(&mut delegation.state, revision, value)
            .await;
        let outcome = match &published {
            Ok(_) => ActionOutcome::Applied,
            Err(error) if error.may_have_published() => ActionOutcome::Uncertain,
            Err(_) => ActionOutcome::Refused,
        };
        let recorded = delegation.finish(record, outcome);
        if matches!(outcome, ActionOutcome::Applied | ActionOutcome::Uncertain) {
            self.settings_changes.send_replace(());
        }
        let (saved, changed) = published?;
        recorded?;
        Ok(json!({"revision": saved.revision, "changed": changed}))
    }

    pub(crate) async fn change_pause_for_planner(
        &self,
        scope: &ControllerScope,
        request: PauseChange,
    ) -> Result<Value, ServiceError> {
        let PauseChange {
            action,
            group,
            until_ms,
            reason,
        } = request;
        let mut delegation = self.delegation(scope, &reason).await?;
        if group.is_empty() {
            return Err(StorageError::InvalidSettings("group must not be empty".into()).into());
        }
        let now = now_ms();
        let command = match action {
            PauseAction::Record => {
                delegation
                    .state
                    .validate_record_pause(&group, until_ms, now)?;
                // The pause store keeps authoritative evidence at a later deadline.
                if let Some(pause) = delegation.state.store.subscription_pause(&group, now)?
                    && !pause.fallback
                    && pause.until_ms >= until_ms
                {
                    return Ok(
                        json!({"group": group, "untilMs": pause.until_ms, "changed": false}),
                    );
                }
                "profiles.pause"
            }
            PauseAction::Clear => {
                if i64::try_from(until_ms).is_err() {
                    return Err(StorageError::InvalidSettings(
                        "untilMs exceeds the maximum supported timestamp".into(),
                    )
                    .into());
                }
                "profiles.clear-pause"
            }
        };
        let record = delegation.begin(command, &group, &json!({"untilMs": until_ms}))?;
        let published = match action {
            PauseAction::Record => self
                .publish_subscription_pause(&mut delegation.state, &group, until_ms, now)
                .map(|deadline| json!({"group": group, "untilMs": deadline, "changed": true})),
            PauseAction::Clear => self
                .publish_subscription_clear(&mut delegation.state, &group, until_ms)
                .map(|()| json!({"group": group, "changed": true})),
        };
        let outcome = match &published {
            Ok(_) => ActionOutcome::Applied,
            Err(ServiceError::FallbackPauseChanged) => ActionOutcome::Refused,
            Err(_) => ActionOutcome::Uncertain,
        };
        let recorded = delegation.finish(record, outcome);
        let changed = published?;
        recorded?;
        Ok(changed)
    }

    /// Change Hosts settings for a planner. A request the settings already hold
    /// records nothing. Changes are staged for the next start; active host info
    /// stays unchanged.
    pub(crate) async fn set_hosts_for_planner(
        &self,
        scope: &ControllerScope,
        request: SettingsChange,
    ) -> Result<SettingsViewChanged, ServiceError> {
        let SettingsChange {
            revision,
            reason,
            change,
        } = request;
        let delegation = self.delegation(scope, &reason).await?;
        let current = self.settings.read::<Hosts>()?;
        if replaced_hosts(&current.value, &change)? == current.value {
            let status = delegation.state.settings.host;
            return Ok(SettingsViewChanged {
                view: host_view_with_status(self, &current, status),
                changed: false,
            });
        }
        let record = delegation.begin("hosts.set", "hosts", &Value::Object(change.clone()))?;
        let published = self
            .edit_settings::<Hosts>(revision, move |current| {
                *current = replaced_hosts(current, &change)?;
                Ok(())
            })
            .await;
        let (saved, changed) = delegation.finish_settings(record, published, || {
            self.settings_changes.send_replace(());
        })?;
        let status = delegation.state.settings.host;
        Ok(SettingsViewChanged {
            view: host_view_with_status(self, &saved, status),
            changed,
        })
    }

    /// Change Storage settings for a planner. A request the settings already
    /// hold records nothing. Changes are staged for the next start; active
    /// placement and pinned roots stay unchanged.
    pub(crate) async fn set_storage_for_planner(
        &self,
        scope: &ControllerScope,
        request: SettingsChange,
    ) -> Result<SettingsViewChanged, ServiceError> {
        let SettingsChange {
            revision,
            reason,
            change,
        } = request;
        let delegation = self.delegation(scope, &reason).await?;
        let current = self.settings.read::<EngineSettings>()?;
        if replaced_storage(&current.value, &change)? == current.value {
            return Ok(SettingsViewChanged {
                view: storage_view(self, &current),
                changed: false,
            });
        }
        let record = delegation.begin("storage.set", "storage", &Value::Object(change.clone()))?;
        let published = self
            .edit_settings::<EngineSettings>(revision, move |current| {
                *current = replaced_storage(current, &change)?;
                Ok(())
            })
            .await;
        let (saved, changed) = delegation.finish_settings(record, published, || {
            self.storage_changes.send_replace(());
        })?;
        Ok(SettingsViewChanged {
            view: storage_view(self, &saved),
            changed,
        })
    }

    /// Release an operator-owned merge hold for a planner acting on an explicit
    /// operator instruction. Leaves any standard task hold untouched.
    pub(crate) async fn release_operator_merge_hold_for_planner(
        &self,
        id: &str,
        scope: &ControllerScope,
        request: MergeHoldReleaseRequest,
    ) -> Result<TaskMutation, ServiceError> {
        let MergeHoldReleaseRequest {
            version,
            hold_id,
            reason,
            relayed,
        } = request;
        if relayed.trim().is_empty() {
            return Err(ServiceError::Input);
        }
        let (_, reason) = validate_delegation_input(scope, &reason)?;
        let hold_id = hold_id.trim();
        if hold_id.is_empty() {
            return Err(ServiceError::Input);
        }
        let _fence = self.command_fence(id, false).await?;
        let mut delegation = self.delegation(scope, reason).await?;
        let prior = self.command_row(&delegation.state, id, scope, None)?;
        let change = serde_json::json!({
            "version": version,
            "holdId": hold_id,
            "relayed": relayed,
        });
        if prior.version > version
            && let Some(retried) =
                delegation.retry_committed_task_action("merge_hold.release", id, &change, &prior)?
        {
            return Ok(retried);
        }
        let record = delegation.begin("merge_hold.release", id, &change)?;
        let result = (|| -> Result<TaskRow, ServiceError> {
            if prior.version != version {
                return Err(StoreError::StaleTask.into());
            }
            let mut task = prior.task.clone();
            task.release_operator_merge_hold(hold_id)?;
            let mut audit = event("command");
            audit.detail = serde_json::json!({
                "action": "merge_hold.release",
                "actor": delegation.actor,
                "holdId": hold_id,
                "plannerActionId": record,
                "reason": delegation.reason,
                "relayed": relayed,
            })
            .to_string();
            let saved_version = self.commit(&mut delegation.state, &prior, &task, &audit, None)?;
            Ok(TaskRow {
                task,
                version: saved_version,
                number: prior.number,
            })
        })();
        delegation.finish_task(record, result)
    }

    /// Amend a brief to remove or replace an operator-owned merge hold for a
    /// planner acting on an explicit operator instruction.
    pub(crate) async fn amend_operator_merge_hold_for_planner(
        &self,
        id: &str,
        scope: &ControllerScope,
        request: MergeHoldAmendRequest,
    ) -> Result<TaskMutation, ServiceError> {
        let MergeHoldAmendRequest {
            version,
            hold_id,
            reason,
            brief,
            brief_version,
            relayed,
        } = request;
        if relayed.trim().is_empty() {
            return Err(ServiceError::Input);
        }
        let (_, reason) = validate_delegation_input(scope, &reason)?;
        let hold_id = hold_id.trim();
        if hold_id.is_empty() {
            return Err(ServiceError::Input);
        }
        check_brief_size(brief.len())?;
        let input = DelegatedAmend {
            version,
            hold_id,
            brief: &brief,
            brief_version,
            relayed: &relayed,
        };
        let mut change = amend_change_payload(version, hold_id, &brief, brief_version);
        change["relayed"] = serde_json::json!(relayed);

        let mut proved: Option<(TaskRow, Proof)> = None;
        loop {
            let fence = self.command_fence(id, false).await?;
            let mut delegation = self.delegation(scope, reason).await?;
            let prior = self.command_row(&delegation.state, id, scope, None)?;
            if prior.version > version
                && let Some(retried) = delegation.retry_committed_task_action(
                    "merge_hold.amend",
                    id,
                    &change,
                    &prior,
                )?
            {
                return Ok(retried);
            }
            let authority = Authority::Planner {
                actor: delegation.actor.to_owned(),
            };
            let mut observation = delegation.state.command_observation(&prior);
            if let Some((proved_row, Proof::Head(merges, read))) = &proved {
                if *proved_row != prior
                    || crate::pull_merge_attempts(&delegation.state.store, &prior.task)? != *merges
                    || observation.forge != Observed::Unknown && observation.forge != *read
                {
                    let record = delegation.begin("merge_hold.amend", id, &change)?;
                    let _ = delegation
                        .state
                        .store
                        .finish_planner_action(record, ActionOutcome::Refused);
                    return Err(StoreError::StaleTask.into());
                }
                observation.forge = read.clone();
            } else if prior.version == version
                && prior.task.pull_request().is_some()
                && matches!(
                    self.prepare_command(
                        &mut delegation.state,
                        &prior.task,
                        (&authority, false),
                        &observation,
                        Command::Amend(brief.clone()),
                    ),
                    Ok(None)
                )
            {
                let mut proof = Proof::Head(
                    crate::pull_merge_attempts(&delegation.state.store, &prior.task)?,
                    Observed::Unknown,
                );
                drop(delegation);
                drop(fence);
                self.prove_command(&prior.task, &mut proof).await?;
                proved = Some((prior, proof));
                continue;
            }

            let record = delegation.begin("merge_hold.amend", id, &change)?;
            let result = self.apply_delegated_merge_hold_amendment(
                &mut delegation,
                scope,
                &prior,
                &authority,
                &observation,
                input,
                record,
            );
            return delegation.finish_task(record, result);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "passes the verified delegation, task row, observation and audit record into the commit step"
    )]
    fn apply_delegated_merge_hold_amendment(
        &self,
        delegation: &mut Delegation<'_>,
        scope: &ControllerScope,
        prior: &TaskRow,
        authority: &Authority,
        observation: &nucleus_core::Observation,
        input: DelegatedAmend<'_>,
        record: i64,
    ) -> Result<TaskRow, ServiceError> {
        if prior.version != input.version {
            return Err(StoreError::StaleTask.into());
        }
        let command = Command::Amend(input.brief.to_owned());
        check_amendment(&prior.task, &command, input.brief_version)?;
        let Some(mut task) = self.prepare_command(
            &mut delegation.state,
            &prior.task,
            (authority, false),
            observation,
            command,
        )?
        else {
            return Err(ServiceError::CommandHeadUnconfirmed);
        };
        let before = BriefPolicy::parse(&prior.task.brief().text).unwrap_or_default();
        let after = before.amended(&task.brief().text)?;
        let next_reason = after.merge_hold_reason();
        if before.merge_hold_reason() == next_reason {
            return Err(ServiceError::MergeHoldUnchanged);
        }
        task.set_delegated_brief_merge_hold(input.hold_id, next_reason, now_ms())?;
        let mut audit = event("brief_merge_hold_changed");
        audit.detail = serde_json::json!({
            "action": "merge_hold.amend",
            "actor": delegation.actor,
            "holdId": input.hold_id,
            "plannerActionId": record,
            "reason": delegation.reason,
            "relayed": input.relayed,
        })
        .to_string();
        let saved_version = if let Some(ids) = self.amended_dependencies(
            &delegation.state,
            scope,
            &prior.task,
            &before.depends_on,
            &after.depends_on,
        )? {
            audit.detail = serde_json::json!({
                "action": "merge_hold.amend",
                "actor": delegation.actor,
                "holdId": input.hold_id,
                "plannerActionId": record,
                "reason": delegation.reason,
                "relayed": input.relayed,
                "prerequisites": ids,
            })
            .to_string();
            let saved_version = delegation
                .state
                .edit_board_dependency(&task, |store, clock| {
                    store.save_brief_with_dependencies(prior, &task, &audit, &ids, Some(clock))
                })
                .map_err(|error| {
                    dependencies::describe_dependency_error(&delegation.state, scope, error)
                })?;
            self.task_committed(&mut delegation.state, prior, &task, &audit, saved_version);
            saved_version
        } else {
            self.commit(&mut delegation.state, prior, &task, &audit, None)?
        };
        Ok(TaskRow {
            task,
            version: saved_version,
            number: prior.number,
        })
    }

    pub(crate) async fn recent_planner_actions(&self) -> Result<Vec<PlannerAction>, ServiceError> {
        Ok(self
            .state
            .lock()
            .await
            .store
            .planner_actions(LISTED_ACTIONS)?)
    }
}

/// One targeted edit at a Projects revision the planner has read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectsRequest {
    revision: String,
    reason: String,
    change: ProjectEdit,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case", deny_unknown_fields)]
enum ProjectEdit {
    Update {
        project: String,
        value: ProjectSettings,
    },
    Reassign {
        origin: String,
        #[serde(rename = "toProject")]
        to_project: String,
    },
    ClearPlanner {
        project: String,
    },
}

impl ProjectEdit {
    fn intent<'a>(
        &'a self,
        current: &'a Projects,
    ) -> Result<(&'static str, &'a str, Value), ServiceError> {
        Ok(match self {
            Self::Update { project, value } if Projects::valid_id(project) => {
                let prior = current.projects.get(project);
                let mut fields = Vec::new();
                if prior.is_none_or(|old| old.name != value.name) {
                    fields.push("name");
                }
                if prior.is_none_or(|old| old.archived != value.archived) {
                    fields.push("archived");
                }
                if prior
                    .is_none_or(|old| old.require_up_to_date_base != value.require_up_to_date_base)
                {
                    fields.push("requireUpToDateBase");
                }
                if prior.is_none_or(|old| old.pre_merge_check != value.pre_merge_check) {
                    fields.push("preMergeCheck");
                }
                if prior.is_none_or(|old| old.test_temp != value.test_temp) {
                    fields.push("testTemp");
                }
                let origins: Vec<_> = value
                    .repositories
                    .iter()
                    .filter(|repo| current.removed_origin(&repo.origin))
                    .map(|repo| &repo.origin)
                    .collect();
                // Settings can carry local paths and command arguments. Audit only field names and registered origins.
                (
                    "project.update",
                    project,
                    json!({"fields": fields, "registerOrigins": origins}),
                )
            }
            Self::Reassign { origin, to_project } if Projects::valid_id(to_project) => {
                let origin = current
                    .projects
                    .values()
                    .flat_map(|project| &project.repositories)
                    .find(|repo| repo.origin.eq_ignore_ascii_case(origin))
                    .ok_or_else(|| {
                        StorageError::InvalidSettings(format!(
                            "origin: {origin:?} is not assigned to any project"
                        ))
                    })?;
                (
                    "project.reassign",
                    &origin.origin,
                    json!({"toProject": to_project}),
                )
            }
            Self::ClearPlanner { project } if Projects::valid_id(project) => {
                ("project.clear-planner", project, json!({}))
            }
            Self::Update { project, .. } | Self::ClearPlanner { project } => {
                return Err(StorageError::InvalidSettings(format!(
                    "project: {project:?} must be a valid project ID"
                ))
                .into());
            }
            Self::Reassign { to_project, .. } => {
                return Err(StorageError::InvalidSettings(format!(
                    "toProject: {to_project:?} must be a valid project ID"
                ))
                .into());
            }
        })
    }

    fn enables_reuse_checkout_folders(&self) -> bool {
        matches!(self, Self::Update { value, .. } if value.reuse_checkout_folders)
    }

    fn apply(
        self,
        current: &mut Projects,
        oxide_drive: &Result<(), String>,
    ) -> Result<(), StorageError> {
        match self {
            Self::Update { project, value } => {
                if !current.projects.contains_key(&project)
                    && !value.claimed_planner_threads.is_empty()
                {
                    return Err(StorageError::InvalidSettings(format!(
                        "projects[{project:?}].claimedPlannerThreads: Nucleus records planner claim history"
                    )));
                }
                edit_registered_project(current, project, value, oxide_drive)
            }
            Self::Reassign { origin, to_project } => move_repository(current, &origin, &to_project),
            Self::ClearPlanner { project } => clear_claim(current, &project),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct ProjectsChanged {
    revision: String,
    changed: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectRemovalRequest {
    digest: String,
    reason: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectRemoved {
    repositories: Vec<RemovedRepository>,
    removed_at_ms: u64,
    confirmed_by: String,
    changed: bool,
}

impl Service {
    pub(crate) async fn preview_project_removal_for_planner(
        &self,
        scope: &ControllerScope,
        project: &str,
    ) -> Result<ProjectRemoval, ServiceError> {
        let actor = scope.actor().ok_or(ServiceError::PlannerActionAuthority)?;
        if !Projects::valid_id(project) {
            return Err(ServiceError::Input);
        }
        self.ensure_enrolled(actor).await?;
        let state = self.state.lock().await;
        Self::require_controller(&state, actor)?;
        if state.live_planner_project(actor).is_none() {
            return Err(ServiceError::PlannerActionAuthority);
        }
        self.storage.database().verify()?;
        Ok(state
            .store
            .project_removal_preview(&self.settings, project, |task, checkout| {
                self.removal_task_live(task, checkout)
            })?)
    }

    pub(crate) async fn remove_project_for_planner(
        &self,
        scope: &ControllerScope,
        project: &str,
        request: ProjectRemovalRequest,
    ) -> Result<ProjectRemoved, ServiceError> {
        let ProjectRemovalRequest { digest, reason } = request;
        let (actor, reason) = validate_delegation_input(scope, &reason)?;
        let digest = digest.trim();
        if !Projects::valid_id(project) || digest.is_empty() {
            return Err(ServiceError::Input);
        }
        self.ensure_enrolled(actor).await?;
        let _writes = self.project_writes.write().await;
        let mut delegation = self.prove_delegation(self.state.lock().await, actor, reason)?;

        let before = self.settings.read::<Projects>()?;
        if let Some(removed) = before
            .value
            .removed
            .get(project)
            .filter(|removed| removed.digest == digest)
            && removed.reason == reason
            && removed.confirmed_by.as_deref() == Some(actor)
            && !removed.cleanup_pending
        {
            return Ok(ProjectRemoved {
                repositories: removed.repositories.clone(),
                removed_at_ms: removed.removed_at_ms,
                confirmed_by: actor.to_owned(),
                changed: false,
            });
        }

        let record = delegation.begin("project.remove", project, &json!({"digest": digest}))?;
        match self.execute_project_removal(
            &mut delegation.state,
            project,
            ProjectRemovalConfirmation {
                digest: digest.to_owned(),
                reason: reason.to_owned(),
                confirmed_by: Some(actor.to_owned()),
                removed_at_ms: now_ms(),
            },
        ) {
            Ok(removed) => {
                delegation.finish(record, ActionOutcome::Applied)?;
                Ok(ProjectRemoved {
                    repositories: removed.repositories,
                    removed_at_ms: removed.removed_at_ms,
                    confirmed_by: removed.confirmed_by.unwrap_or_else(|| actor.to_owned()),
                    changed: true,
                })
            }
            Err(failure) => {
                let outcome = removal_failure_outcome(
                    &self.settings,
                    &before.revision,
                    project,
                    &failure.error,
                    failure.recovery_error.is_none(),
                );
                let _ = delegation.finish(record, outcome);
                Err(failure.into_error().into())
            }
        }
    }

    pub(crate) async fn edit_projects_for_planner(
        &self,
        scope: &ControllerScope,
        request: ProjectsRequest,
    ) -> Result<ProjectsChanged, ServiceError> {
        let ProjectsRequest {
            revision,
            reason,
            change,
        } = request;
        let (actor, reason) = validate_delegation_input(scope, &reason)?;
        self.ensure_enrolled(actor).await?;
        let oxide_drive = if change.enables_reuse_checkout_folders() {
            self.oxide_drive
                .check_fresh(self.storage.work().path())
                .await
        } else {
            Ok(())
        };
        let _writes = self.project_writes.write().await;
        let mut delegation = self.prove_delegation(self.state.lock().await, actor, reason)?;
        let current = self.settings.read::<Projects>()?;
        let (action, target, details) = change.intent(&current.value)?;
        let target = target.to_owned();
        let mut proposed = current.value.clone();
        let edit = change.apply(&mut proposed, &oxide_drive);
        if edit.is_ok() && proposed == current.value {
            return Ok(ProjectsChanged {
                revision: current.revision,
                changed: false,
            });
        }

        let record = delegation.begin(action, &target, &details)?;
        let published = if revision == current.revision {
            self.publish_projects(
                &mut delegation.state,
                &revision,
                actor,
                reason,
                |projects| {
                    edit?;
                    *projects = proposed;
                    Ok(())
                },
            )
        } else {
            Err(StorageError::SettingsConflict.into())
        };
        let outcome = match &published {
            Ok(_) => ActionOutcome::Applied,
            Err(ServiceError::Settings(error)) if error.may_have_published() => {
                ActionOutcome::Uncertain
            }
            // The registry file and the archive-event transaction publish separately.
            Err(ServiceError::Store(StoreError::Sqlite(_)))
                if !self
                    .settings
                    .read::<Projects>()
                    .is_ok_and(|saved| saved.revision == current.revision) =>
            {
                ActionOutcome::Uncertain
            }
            Err(_) => ActionOutcome::Refused,
        };
        let recorded = delegation.finish(record, outcome);
        let (saved, changed) = published?;
        recorded?;
        Ok(ProjectsChanged {
            revision: saved.revision,
            changed,
        })
    }
}

#[derive(Clone, Copy)]
struct DelegatedAmend<'a> {
    relayed: &'a str,
    version: i64,
    hold_id: &'a str,
    brief: &'a str,
    brief_version: Option<u64>,
}

fn amend_change_payload(
    version: i64,
    hold_id: &str,
    brief: &str,
    brief_version: Option<u64>,
) -> Value {
    let brief_digest = hex::encode(Sha256::digest(brief.as_bytes()));
    let mut change_map = Map::new();
    change_map.insert("version".into(), Value::from(version));
    change_map.insert("holdId".into(), Value::from(hold_id));
    change_map.insert("briefDigest".into(), Value::from(brief_digest));
    if let Some(bv) = brief_version {
        change_map.insert("briefVersion".into(), Value::from(bv));
    }
    Value::Object(change_map)
}

/// The settings with each requested field replaced whole.
fn replaced<S: SettingsValue>(
    domain: &str,
    current: &S,
    change: &Map<String, Value>,
) -> Result<S, StorageError> {
    let fields = serde_json::to_value(current).map_err(|_| StorageError::SettingsUnavailable)?;
    replaced_fields(fields, change, domain)
}

fn replaced_fields<S: DeserializeOwned>(
    mut fields: Value,
    change: &Map<String, Value>,
    domain: &str,
) -> Result<S, StorageError> {
    for (name, value) in change {
        fields
            .get_mut(name)
            .ok_or_else(|| {
                StorageError::InvalidSettings(format!("{name:?} is not a {domain} setting"))
            })?
            .clone_from(value);
    }
    nucleus_store::decode_settings(fields)
}

fn replaced_hosts(current: &Hosts, change: &Map<String, Value>) -> Result<Hosts, StorageError> {
    let proposed: Hosts = replaced("Hosts", current, change)?;
    reject_host_secrets(&proposed)?;
    Ok(proposed)
}

/// Reject embedded URL credentials, queries, fragments or non-key credential
/// references before recording an audit intent readable by every controller.
fn reject_host_secrets(hosts: &Hosts) -> Result<(), StorageError> {
    if let Some(t3) = &hosts.t3 {
        let endpoint = &t3.endpoint;
        if !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(StorageError::InvalidSettings(
                "t3.endpoint must be a loopback HTTP endpoint without credentials, a path or a query"
                    .into(),
            ));
        }
        let reference = t3.credential_ref.as_bytes();
        let valid_key = reference.len() <= 128
            && reference.first().is_some_and(u8::is_ascii_uppercase)
            && reference
                .iter()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_');
        if !valid_key {
            return Err(StorageError::InvalidSettings(
                "t3.credentialRef must be an uppercase ASCII environment variable name (up to 128 characters)"
                    .into(),
            ));
        }
    }
    Ok(())
}

fn replaced_storage(
    current: &EngineSettings,
    change: &Map<String, Value>,
) -> Result<EngineSettings, StorageError> {
    replaced_fields(storage_fields(current), change, "Storage")
}

fn removal_failure_outcome(
    settings: &SettingsFile,
    before_revision: &str,
    project: &str,
    error: &StoreError,
    recovered_cleanup: bool,
) -> ActionOutcome {
    match error {
        StoreError::Storage(storage) if storage.may_have_published() => {
            if !recovered_cleanup
                && settings.read::<Projects>().is_ok_and(|saved| {
                    saved
                        .value
                        .removed
                        .get(project)
                        .is_some_and(|removed| removed.cleanup_pending)
                })
            {
                ActionOutcome::Incomplete
            } else {
                ActionOutcome::Uncertain
            }
        }
        StoreError::Storage(_) | StoreError::Sqlite(_) => match settings.read::<Projects>() {
            Ok(saved) if saved.revision == before_revision => ActionOutcome::Refused,
            Ok(saved)
                if saved
                    .value
                    .removed
                    .get(project)
                    .is_some_and(|removed| removed.cleanup_pending) =>
            {
                ActionOutcome::Incomplete
            }
            Ok(_) if !recovered_cleanup => ActionOutcome::Incomplete,
            Ok(_) | Err(_) => ActionOutcome::Uncertain,
        },
        _ => ActionOutcome::Refused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::settings::ProjectRemovalFailure;

    #[test]
    fn project_removal_failure_prefers_recovery_error() {
        let with_recovery = ProjectRemovalFailure {
            error: StoreError::Storage(StorageError::SettingsConflict),
            recovery_error: Some(StoreError::Storage(StorageError::SettingsUnavailable)),
        };
        assert!(matches!(
            with_recovery.into_error(),
            StoreError::Storage(StorageError::SettingsUnavailable)
        ));

        let without_recovery = ProjectRemovalFailure {
            error: StoreError::PlanningConflict,
            recovery_error: None,
        };
        assert!(matches!(
            without_recovery.into_error(),
            StoreError::PlanningConflict
        ));
    }

    fn seed_pending_tombstone(settings: &SettingsFile, revision: &str) -> String {
        let (pending, _) = settings
            .edit::<Projects>(revision, |projects| {
                projects.removed.insert(
                    "p-alpha".into(),
                    serde_json::from_value(json!({
                        "repositories": [{"origin": "example/alpha", "path": "/fixture/alpha"}],
                        "blockedOrigins": ["example/alpha"],
                        "cleanupPending": true,
                        "digest": "d1",
                        "reason": "Retire",
                        "removedAtMs": 100,
                        "confirmedBy": "planner-1",
                    }))
                    .unwrap(),
                );
                Ok(())
            })
            .unwrap();
        pending.revision
    }

    #[test]
    fn removal_failure_outcome_classifies_refused_incomplete_and_uncertain() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let settings = SettingsFile::open(&home).unwrap();
        let before = settings.read::<Projects>().unwrap().revision;
        let conflict = StoreError::Storage(StorageError::SettingsConflict);
        let check = |err: &StoreError, recovered: bool| {
            removal_failure_outcome(&settings, &before, "p-alpha", err, recovered)
        };

        assert_eq!(
            check(&StoreError::PlanningConflict, true),
            ActionOutcome::Refused
        );
        assert_eq!(check(&conflict, true), ActionOutcome::Refused);

        let pending_rev = seed_pending_tombstone(&settings, &before);
        let uncertain_storage = StoreError::Storage(
            longhorn_config::MutationError::Publication(longhorn_config::PublicationFailure {
                stage: longhorn_config::PublicationStage::SyncDirectory,
                path: "projects.json".into(),
                published: true,
                detail: "synthetic sync failure".into(),
            })
            .into(),
        );
        assert_eq!(check(&uncertain_storage, false), ActionOutcome::Incomplete);
        assert_eq!(check(&uncertain_storage, true), ActionOutcome::Uncertain);
        assert_eq!(check(&conflict, true), ActionOutcome::Incomplete);

        settings
            .edit::<Projects>(&pending_rev, |projects| {
                projects.removed.get_mut("p-alpha").unwrap().cleanup_pending = false;
                Ok(())
            })
            .unwrap();
        assert_eq!(check(&conflict, false), ActionOutcome::Incomplete);
        assert_eq!(check(&conflict, true), ActionOutcome::Uncertain);

        std::fs::write(home.join("state/projects.json"), "{corrupt").unwrap();
        assert_eq!(check(&conflict, false), ActionOutcome::Uncertain);
    }
}
