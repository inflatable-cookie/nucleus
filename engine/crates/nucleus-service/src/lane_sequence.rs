use std::time::Duration;

use nucleus_core::{Authority, WaitReason};
use nucleus_store::{
    TaskRow,
    planning::{
        AssessmentOutcome, CheckpointHandoff, CheckpointHandoffInput, ItemSource,
        SequenceAssessment, SequenceAssessmentInput, SequenceTaskWait,
    },
};

use crate::{
    ControllerScope, Service, ServiceError, State, TaskWait, WaitDetail, now_ms, planning::stamp,
    schedule::Schedule,
};

impl Service {
    pub(crate) async fn assess_sequence_lead(
        &self,
        project: Option<&str>,
        lane: &str,
        lead: &str,
        input: SequenceAssessmentInput,
        caller: &Authority,
        scope: &ControllerScope,
    ) -> Result<SequenceAssessment, ServiceError> {
        if let Some(brief) = &input.repaired_brief {
            crate::planning::check_brief(brief)?;
        }
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        let route = self.planning_repository(
            &mut state,
            scope,
            Some(&project),
            input.repository.as_deref(),
            true,
        )?;
        let source = ItemSource {
            project_id: project,
            item_id: lead.into(),
        };
        let assessment = state.store.assess_sequence_lead(
            &source,
            lane,
            &route.repository,
            input,
            stamp(caller),
        )?;
        if assessment.outcome == AssessmentOutcome::MaterialDrift {
            self.checkin_changed();
        } else {
            self.sequence_changed();
        }
        Ok(assessment)
    }

    pub(crate) async fn prepare_checkpoint_handoff(
        &self,
        project: Option<&str>,
        lane: &str,
        input: CheckpointHandoffInput,
        caller: &Authority,
        scope: &ControllerScope,
    ) -> Result<CheckpointHandoff, ServiceError> {
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        let saved = state
            .store
            .prepare_checkpoint_handoff(&project, lane, input, stamp(caller))?;
        self.checkin_changed();
        Ok(saved)
    }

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
        self.sequence_changed();
        Ok(())
    }

    pub(super) fn sequence_changed(&self) {
        self.planning_changes.send_replace(());
        self.tell_wake.notify_one();
    }

    pub(super) fn checkin_changed(&self) {
        self.sequence_changed();
        self.decision_changed();
    }

    /// Re-read committed task and planning evidence on either kind of change,
    /// on startup, and periodically if a notification was lost.
    pub(super) async fn watch_lane_sequences(&self) {
        let mut tasks = self.changes.subscribe();
        let mut planning = self.planning_changes.subscribe();
        loop {
            if let Err(error) = self.reconcile_lane_sequences().await {
                service_log!("lane sequences: {error}");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            tokio::select! {
                _ = tasks.recv() => while tasks.try_recv().is_ok() {},
                _ = planning.changed() => {},
                () = tokio::time::sleep(Duration::from_secs(30)) => {},
            }
        }
    }

    pub(super) async fn reconcile_lane_sequences(&self) -> Result<(), ServiceError> {
        self.storage.database().verify()?;
        let mut state = self.state.lock().await;
        let State {
            store,
            settings,
            waits,
            schedule,
            ..
        } = &mut *state;
        let changed = store.reconcile_sequences(
            now_ms(),
            |project| settings.require_active_project(project).is_ok(),
            |row| sequence_wait(row, waits.get(&row.task.identity().id), schedule),
        )?;
        if changed {
            self.checkin_changed();
        }
        Ok(())
    }
}

impl State {
    pub(super) fn prepare_lane_tell(
        &mut self,
        id: &str,
        recipient: Option<&str>,
        now: i64,
    ) -> Result<Option<String>, ServiceError> {
        Ok(self.store.prepare_lane_tell(id, recipient, now, |row| {
            sequence_wait(row, self.waits.get(&row.task.identity().id), &self.schedule)
        })?)
    }

    pub(super) fn reconcile_lane_for_promotion(
        &mut self,
        project: &str,
        lane: &str,
    ) -> Result<bool, ServiceError> {
        Ok(self
            .store
            .reconcile_lane_sequence(project, lane, now_ms(), |row| {
                sequence_wait(row, self.waits.get(&row.task.identity().id), &self.schedule)
            })?)
    }
}

fn sequence_wait(
    row: &TaskRow,
    observed: Option<&TaskWait>,
    schedule: &Schedule,
) -> SequenceTaskWait {
    if row.task.operator_decline().is_some() {
        return SequenceTaskWait::Blocked {
            state: "operator_declined".into(),
            reason: "The operator declined an action for this task. Read Next for the decision and recovery commands.".into(),
        };
    }
    let Some(observed) = observed else {
        return SequenceTaskWait::Unobserved;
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
        ) => return SequenceTaskWait::Unobserved,
        _ => return SequenceTaskWait::Clear,
    };
    let reason = match &observed.detail {
        Some(WaitDetail::Blocked(cause)) => cause.clone(),
        Some(WaitDetail::Observation(cause)) => (*cause).into(),
        _ => format!(
            "Task needs recovery from {label}. Read Next for its current wait and commands."
        ),
    };
    SequenceTaskWait::Blocked {
        state: label.into(),
        reason,
    }
}
