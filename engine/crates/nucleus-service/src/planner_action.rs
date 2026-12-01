//! Operator actions a planner takes on the operator's instruction (Spec 070
//! ruling 78). Each takes a [`Delegation`], records its intent before the
//! effect and its outcome after it.

use nucleus_store::{
    ActionOutcome, DispatchSettings, PlannerAction, PlannerActionIntent, Profiles,
    SettingsSnapshot, SettingsValue, StorageError, StoreError,
    planning::{Decision, DecisionAnswerInput, DecisionAnswerOrigin},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    ControllerScope, Service, ServiceError, diagnostics::StateGuard, now_ms,
    planning::DecisionAnswerSource, project_archive::MAX_REASON_CHARS,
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

impl Service {
    /// Prove that the caller is a verified planner thread of an active project
    /// and that it gave a reason.
    pub(crate) async fn delegation<'a>(
        &'a self,
        scope: &'a ControllerScope,
        reason: &'a str,
    ) -> Result<Delegation<'a>, ServiceError> {
        let actor = scope.actor().ok_or(ServiceError::PlannerActionAuthority)?;
        let reason = reason.trim();
        if reason.is_empty() || reason.chars().count() > MAX_REASON_CHARS {
            return Err(ServiceError::PlannerActionReason);
        }
        let state = scope
            .with_enrollment(|| async {
                let mut state = self.state.lock().await;
                self.require_controller(&mut state, actor)?;
                if state.live_planner_project(actor).is_none() {
                    return Err(ServiceError::PlannerActionAuthority);
                }
                Ok(state)
            })
            .await?;
        self.storage.database().verify()?;
        Ok(Delegation {
            state,
            actor,
            reason,
        })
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

    pub(crate) async fn recent_planner_actions(&self) -> Result<Vec<PlannerAction>, ServiceError> {
        Ok(self
            .state
            .lock()
            .await
            .store
            .planner_actions(LISTED_ACTIONS)?)
    }
}

/// The settings with each requested field replaced whole.
fn replaced<S: SettingsValue>(
    domain: &str,
    current: &S,
    change: &Map<String, Value>,
) -> Result<S, StorageError> {
    let mut fields =
        serde_json::to_value(current).map_err(|_| StorageError::SettingsUnavailable)?;
    for (name, value) in change {
        fields
            .get_mut(name)
            .ok_or_else(|| {
                StorageError::InvalidSettings(format!("{name:?} is not a {domain} setting"))
            })?
            .clone_from(value);
    }
    serde_json::from_value(fields).map_err(|error| StorageError::InvalidSettings(error.to_string()))
}
