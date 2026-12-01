//! Operator actions a planner takes on the operator's instruction (Spec 070
//! ruling 78). Each takes a [`Delegation`], records its intent before the
//! effect and its outcome after it.

use nucleus_store::{
    ActionOutcome, DispatchSettings, EngineSettings, Hosts, PlannerAction, PlannerActionIntent,
    Profiles, ProjectSettings, Projects, SettingsSnapshot, SettingsValue, StorageError, StoreError,
    planning::{Decision, DecisionAnswerInput, DecisionAnswerOrigin},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};

use crate::{
    ControllerScope, Service, ServiceError,
    diagnostics::StateGuard,
    now_ms,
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
}

fn delegation_request<'a>(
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
    ClearFallback,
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

impl Service {
    /// Prove authority under the same lock that will publish the change.
    fn prove_delegation<'a>(
        &self,
        mut state: StateGuard<'a>,
        actor: &'a str,
        reason: &'a str,
    ) -> Result<Delegation<'a>, ServiceError> {
        self.require_controller(&mut state, actor)?;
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
        let (actor, reason) = delegation_request(scope, reason)?;
        scope
            .with_enrollment(|| async {
                self.prove_delegation(self.state.lock().await, actor, reason)
            })
            .await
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
        self.settings_changes.send_replace(());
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
            mut answer,
        }: InboxAnswerRequest,
    ) -> Result<Decision, ServiceError> {
        let mut delegation = self.delegation(scope, &reason).await?;
        let project = delegation
            .state
            .planning_project(scope, Some(&project))?
            .to_owned();
        let prior = delegation
            .state
            .store
            .decision(&project, id)?
            .ok_or(StoreError::PlanningMissing)?;
        if answer.note.is_some() {
            return Err(StoreError::PlanningInput.into());
        }
        prior.validate_answer(&answer, &DecisionAnswerOrigin::Instructed)?;
        answer.note = Some(delegation.reason.to_owned());
        let record = delegation.begin(
            "decision.answer",
            &format!("{project}/{id}"),
            &json!({"optionId": answer.option_id, "task": prior.task}),
        )?;
        let answered = self.record_decision_answer(
            &mut delegation.state,
            &project,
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
        let value =
            replaced("Profiles", &current.value, &change).map_err(|_| ServiceError::Input)?;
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
        if group.is_empty() || i64::try_from(until_ms).is_err() {
            return Err(ServiceError::Input);
        }
        let now = now_ms();
        let command = match action {
            PauseAction::Record => {
                if !delegation.state.can_record_pause(&group, until_ms, now) {
                    return Err(ServiceError::Input);
                }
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
            PauseAction::ClearFallback => "profiles.clear-pause",
        };
        let record = delegation.begin(command, &group, &json!({"untilMs": until_ms}))?;
        let published = match action {
            PauseAction::Record => self
                .publish_subscription_pause(&mut delegation.state, &group, until_ms, now)
                .map(|deadline| json!({"group": group, "untilMs": deadline, "changed": true})),
            PauseAction::ClearFallback => self
                .publish_fallback_clear(&mut delegation.state, &group, until_ms)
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
                        StorageError::InvalidSettings(
                            "the repository is not assigned to a project".into(),
                        )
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
            _ => return Err(ServiceError::Input),
        })
    }

    fn apply(self, current: &mut Projects) -> Result<(), StorageError> {
        match self {
            Self::Update { project, value } => {
                if !current.projects.contains_key(&project)
                    && !value.claimed_planner_threads.is_empty()
                {
                    return Err(StorageError::InvalidSettings(
                        "Nucleus records planner claim history".into(),
                    ));
                }
                edit_registered_project(current, project, value)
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

impl Service {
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
        let (actor, reason) = delegation_request(scope, &reason)?;
        let (_writes, mut delegation) = scope
            .with_enrollment(|| async {
                let writes = self.project_writes.write().await;
                let delegation = self.prove_delegation(self.state.lock().await, actor, reason)?;
                Ok((writes, delegation))
            })
            .await?;
        let current = self.settings.read::<Projects>()?;
        let (action, target, details) = change.intent(&current.value)?;
        let target = target.to_owned();
        let mut proposed = current.value.clone();
        let edit = change.apply(&mut proposed);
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
    serde_json::from_value(fields)
        .map_err(|_| StorageError::InvalidSettings(format!("invalid {domain} settings value")))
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
                "T3 requires a loopback HTTP endpoint without credentials, a path or a query"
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
                "supply a credential environment key".into(),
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
