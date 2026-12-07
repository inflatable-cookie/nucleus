//! Runway wake delivery: reconcile lane runways against committed task
//! evidence, prepare the planner's notices and record their acknowledgement.

use std::{collections::BTreeMap, time::Duration};

use nucleus_core::{Authority, WaitReason};
use nucleus_store::{
    TaskRow,
    planning::{RUNWAY_WAKEUP_PREFIX, WaitObservation, WaitTarget},
};

use crate::{
    ControllerScope, Service, ServiceError, State, TaskWait, WaitDetail, now_ms, planning::stamp,
    schedule::Schedule,
};

impl Service {
    pub(crate) async fn acknowledge_lane_wakeup(
        &self,
        project: Option<&str>,
        id: &str,
        caller: &Authority,
        scope: &ControllerScope,
    ) -> Result<(), ServiceError> {
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        state
            .store
            .acknowledge_lane_wakeup(&project, id, stamp(caller))?;
        self.lane_changed();
        Ok(())
    }

    pub(super) fn lane_changed(&self) {
        self.planning_changes.send_replace(());
        self.tell_wake.notify_one();
    }

    /// Re-read committed task and planning evidence on either kind of change,
    /// on startup, and periodically if a notification was lost.
    pub(super) async fn watch_lane_runways(&self) {
        let mut tasks = self.changes.subscribe();
        let mut planning = self.planning_changes.subscribe();
        loop {
            if let Err(error) = self.reconcile_lane_runways().await {
                service_log!("lane runways: {error}");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            tokio::select! {
                _ = tasks.recv() => while tasks.try_recv().is_ok() {},
                _ = planning.changed() => {},
                () = tokio::time::sleep(Duration::from_secs(30)) => {},
            }
        }
    }

    pub(super) async fn reconcile_lane_runways(&self) -> Result<(), ServiceError> {
        self.storage.database().verify()?;
        let mut state = self.state.lock().await;
        let targets = self.resolve_runway_references(&state)?;
        let State {
            store,
            settings,
            waits,
            schedule,
            ..
        } = &mut *state;
        let changed = store.reconcile_runways(
            now_ms(),
            |project| settings.require_active_project(project).is_ok(),
            |row| task_wait(row, waits.get(&row.task.identity().id), schedule),
            |reference| targets.get(reference).cloned(),
        )?;
        if changed {
            self.lane_changed();
        }
        Ok(())
    }

    fn resolve_runway_references(
        &self,
        state: &State,
    ) -> Result<BTreeMap<String, WaitTarget>, ServiceError> {
        let mut targets = BTreeMap::new();
        for reference in state.store.runway_task_references()? {
            let target = match self.runway_target(state, &reference) {
                Ok(target) => target,
                Err(
                    ServiceError::TaskReferenceMissing
                    | ServiceError::TaskReferenceAmbiguous
                    | ServiceError::TaskReferenceNeedsRepository
                    | ServiceError::Project
                    | ServiceError::TellUnknownProject(_)
                    | ServiceError::TellAmbiguousProject(_),
                ) => continue,
                Err(error) => return Err(error),
            };
            targets.insert(reference, target);
        }
        Ok(targets)
    }

    pub(super) fn prepare_lane_tell(
        &self,
        state: &mut State,
        id: &str,
        recipient: Option<&str>,
        now: i64,
    ) -> Result<Option<String>, ServiceError> {
        if !id.starts_with(RUNWAY_WAKEUP_PREFIX) {
            return Ok(None);
        }
        let targets = self.resolve_runway_references(state)?;
        let wait = |row: &TaskRow| {
            task_wait(
                row,
                state.waits.get(&row.task.identity().id),
                &state.schedule,
            )
        };
        Ok(state
            .store
            .prepare_runway_tell(id, recipient, now, wait, |reference| {
                targets.get(reference).cloned()
            })?)
    }
}

fn task_wait(row: &TaskRow, observed: Option<&TaskWait>, schedule: &Schedule) -> WaitObservation {
    if row.task.operator_decline().is_some() {
        return WaitObservation::Blocked {
            state: "operator_declined".into(),
            reason: "The operator declined an action for this task. Read Next for the decision and recovery commands.".into(),
        };
    }
    let Some(observed) = observed else {
        return WaitObservation::Unobserved;
    };
    let label = match observed.reason {
        Some(WaitReason::WorkspaceBlocked) => "workspace_blocked",
        Some(WaitReason::ExternalMergeBlocked) => "external_merge_blocked",
        Some(WaitReason::ReviewPublicationBlocked) => "review_publication_blocked",
        Some(WaitReason::ParentBindingBlocked) => "parent_binding_blocked",
        Some(WaitReason::HostObservationBlocked) => "host_observation_blocked",
        Some(WaitReason::EngineBlocked)
            if schedule.at_failure_backoff_limit(&row.task.identity().id) =>
        {
            "engine_blocked"
        }
        Some(
            WaitReason::EngineBlocked | WaitReason::HostUnknown | WaitReason::WorkspaceUnknown,
        ) => return WaitObservation::Unobserved,
        _ => return WaitObservation::Clear,
    };
    let reason = match &observed.detail {
        Some(WaitDetail::Blocked(cause)) => cause.clone(),
        Some(WaitDetail::Observation(cause)) => (*cause).into(),
        _ => format!(
            "Task needs recovery from {label}. Read Next for its current wait and commands."
        ),
    };
    WaitObservation::Blocked {
        state: label.into(),
        reason,
    }
}
