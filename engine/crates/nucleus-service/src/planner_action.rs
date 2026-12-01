//! Operator actions a planner takes on the operator's instruction (Spec 070
//! ruling 78). Each takes a [`Delegation`], records its intent before the
//! effect and its outcome after it.

use nucleus_store::{
    ActionOutcome, DispatchMode, DispatchSettings, PlannerAction, PlannerActionIntent,
    SettingsFile, SettingsSnapshot, StorageError, StoreError,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    ControllerScope, Service, ServiceError, diagnostics::StateGuard, now_ms,
    project_archive::MAX_REASON_CHARS,
};

const LISTED_ACTIONS: u32 = 100;
pub(crate) const DISPATCH_ACTION: &str = "dispatch.set";

/// A planner's proven authority for one action. It holds the state lock, so the
/// proof still holds when the effect publishes.
struct Delegation<'a> {
    state: StateGuard<'a>,
    actor: &'a str,
    reason: &'a str,
}

impl Delegation<'_> {
    fn begin(
        &self,
        action: &str,
        target: &str,
        change: &Value,
        result_revision: Option<&str>,
    ) -> Result<i64, StoreError> {
        self.state.store.begin_planner_action(&PlannerActionIntent {
            actor: self.actor,
            action,
            target,
            change,
            reason: self.reason,
            at_ms: now_ms(),
            result_revision,
        })
    }
}

/// The Dispatch fields to replace at a revision the planner has read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DispatchRequest {
    revision: String,
    reason: String,
    change: Map<String, Value>,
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
    async fn delegation<'a>(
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
        request: DispatchRequest,
    ) -> Result<DispatchChanged, ServiceError> {
        let DispatchRequest {
            revision,
            reason,
            change,
        } = request;
        let mut delegation = self.delegation(scope, &reason).await?;
        let current = self.settings.read::<DispatchSettings>()?;
        let next = replaced(&current.value, &change)?;
        if next == current.value {
            delegation
                .state
                .settle_stop()
                .map_err(ServiceError::PlannerActionIncomplete)?;
            return Ok(DispatchChanged {
                saved: current,
                changed: false,
            });
        }
        // A stale request can't be saved, so it produces no revision.
        let result = (revision == current.revision)
            .then(|| SettingsFile::revision_of(&next))
            .transpose()?;
        let record = delegation.begin(
            DISPATCH_ACTION,
            "dispatch",
            &Value::Object(change.clone()),
            result.as_deref(),
        )?;
        let published = self
            .publish_dispatch(&mut delegation.state, revision, move |current| {
                *current = replaced(current, &change)?;
                Ok(())
            })
            .await;
        // A saved change is incomplete while a stored Stop has yet to reach
        // every run. It is recorded first, then the wake is delivered.
        let owed =
            delegation.state.stop_owed && delegation.state.dispatch_mode() == DispatchMode::Stopped;
        let outcome = match &published {
            Err(error) if !error.may_have_published() => ActionOutcome::Refused,
            _ if owed => ActionOutcome::Incomplete,
            Ok(_) => ActionOutcome::Applied,
            Err(_) => ActionOutcome::Uncertain,
        };
        let recorded = delegation
            .state
            .store
            .finish_planner_action(record, outcome);
        let delivered = delegation.state.settle_stop();
        // A refusal explains itself even when its outcome stays pending.
        let published = published?;
        self.settings_changes.send_replace(());
        recorded.map_err(ServiceError::PlannerActionUnrecorded)?;
        if owed {
            delivered.map_err(ServiceError::PlannerActionIncomplete)?;
        }
        Ok(DispatchChanged {
            saved: published.saved,
            changed: published.changed,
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

/// The settings with each requested field replaced whole.
fn replaced(
    current: &DispatchSettings,
    change: &Map<String, Value>,
) -> Result<DispatchSettings, StorageError> {
    let mut fields =
        serde_json::to_value(current).map_err(|_| StorageError::SettingsUnavailable)?;
    for (name, value) in change {
        fields
            .get_mut(name)
            .ok_or_else(|| {
                StorageError::InvalidSettings(format!("{name:?} is not a Dispatch setting"))
            })?
            .clone_from(value);
    }
    serde_json::from_value(fields).map_err(|error| StorageError::InvalidSettings(error.to_string()))
}
