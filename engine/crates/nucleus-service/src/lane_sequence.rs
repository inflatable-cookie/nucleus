use std::{collections::BTreeMap, time::Duration};

use nucleus_core::{Authority, WaitReason};
use nucleus_store::{
    TaskRow,
    planning::{
        AssessedStageLead, AssessmentOutcome, CheckpointHandoff, CheckpointHandoffInput,
        ItemSource, PeerTargetKey, RUNWAY_WAKEUP_PREFIX, SequenceAssessment,
        SequenceAssessmentInput, SequenceFence, SequencePromotion, SequenceStep, SequenceStepEdit,
        SequenceTaskWait, StagePromotionInput, WaitTarget,
    },
};
use serde::Serialize;

use crate::{
    ControllerScope, Service, ServiceError, State, TaskWait, WaitDetail, now_ms,
    planning::{ItemPromotion, check_brief, stamp},
    schedule::Schedule,
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StagePromotion {
    fence: SequenceFence,
    leads: Vec<StageLeadResult>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StageLeadResult {
    lead_id: String,
    #[serde(flatten)]
    outcome: StageLeadOutcome,
}

#[derive(Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum StageLeadOutcome {
    Promoted { task_reference: String },
    AlreadyPromoted { task_reference: String },
    MaterialDrift { reason: String },
    Unpromotable { reason: String },
    Held { reason: String },
}

impl Service {
    pub(crate) fn resolve_peer_targets(
        &self,
        state: &State,
        steps: &mut [SequenceStep],
    ) -> Result<(), ServiceError> {
        for target in steps.iter_mut().flat_map(|step| &mut step.targets) {
            if let PeerTargetKey::TaskRef { reference } = &target.key {
                let task_id = self.resolve_peer_task_reference(state, reference)?;
                let row = self.lookup(state, &task_id)?;
                let (project_id, _, _) = state
                    .settings
                    .project_for_origin(&row.task.identity().repository)
                    .ok_or(ServiceError::Project)?;
                target.key = PeerTargetKey::Task {
                    project_id: project_id.into(),
                    task_id,
                };
            }
        }
        Ok(())
    }

    pub(crate) fn resolve_peer_step_edit(
        &self,
        state: &State,
        edit: &mut SequenceStepEdit,
    ) -> Result<(), ServiceError> {
        match edit {
            SequenceStepEdit::Append { step } | SequenceStepEdit::Insert { step, .. } => {
                self.resolve_peer_targets(state, std::slice::from_mut(step))
            }
            SequenceStepEdit::Remove { .. } => Ok(()),
        }
    }

    pub(crate) async fn promote_sequence_stage(
        &self,
        project: Option<&str>,
        lane: &str,
        input: StagePromotionInput,
        caller: &Authority,
        scope: &ControllerScope,
    ) -> Result<StagePromotion, ServiceError> {
        let fence = input.fence.clone();
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        let route = self.planning_repository(
            &mut state,
            scope,
            Some(&project),
            input.repository.as_deref(),
            true,
        )?;
        for assessment in &input.assessments {
            if let Some(brief) = &assessment.repaired_brief {
                check_brief(brief)?;
            }
        }
        let assessed = state.store.assess_sequence_stage(
            &project,
            lane,
            &route.repository,
            input,
            stamp(caller),
        )?;
        drop(state);
        self.checkin_changed();

        let mut held = assessed
            .iter()
            .any(|lead| {
                matches!(lead,
                    AssessedStageLead::Assessed(assessment) if !assessment.outcome.eligible()
                )
            })
            .then(|| "Resolve the stage halt before promoting its remaining leads.".to_owned());
        let mut leads = Vec::with_capacity(assessed.len());
        for lead in assessed {
            let assessment = match lead {
                AssessedStageLead::Linked { lead_id, task_id } => {
                    let state = self.state.lock().await;
                    let task_reference = self.lookup(&state, &task_id)?.reference().into_owned();
                    leads.push(StageLeadResult {
                        lead_id,
                        outcome: StageLeadOutcome::AlreadyPromoted { task_reference },
                    });
                    continue;
                }
                AssessedStageLead::Assessed(assessment) => assessment,
            };
            let outcome = match assessment.outcome {
                AssessmentOutcome::MaterialDrift => StageLeadOutcome::MaterialDrift {
                    reason: assessment.reason,
                },
                AssessmentOutcome::Unpromotable => StageLeadOutcome::Unpromotable {
                    reason: assessment.reason,
                },
                AssessmentOutcome::Ready | AssessmentOutcome::Repaired => {
                    if let Some(reason) = &held {
                        StageLeadOutcome::Held {
                            reason: reason.clone(),
                        }
                    } else {
                        match self
                            .promote_assessed_lead(&project, lane, &assessment, caller, scope)
                            .await
                        {
                            Ok(outcome) => outcome,
                            Err(error) => {
                                let reason = error.to_string();
                                held = Some(reason.clone());
                                StageLeadOutcome::Held { reason }
                            }
                        }
                    }
                }
            };
            leads.push(StageLeadResult {
                lead_id: assessment.lead_id,
                outcome,
            });
        }
        Ok(StagePromotion { fence, leads })
    }

    async fn promote_assessed_lead(
        &self,
        project: &str,
        lane: &str,
        assessment: &SequenceAssessment,
        caller: &Authority,
        scope: &ControllerScope,
    ) -> Result<StageLeadOutcome, ServiceError> {
        let sequence = SequencePromotion {
            lane: lane.into(),
            fence: assessment.fence.clone(),
            assessment_id: assessment.id.clone(),
        };
        let request = ItemPromotion {
            repository: Some(&assessment.repository),
            version: Some(assessment.item_version),
            sequence: Some(&sequence),
            ..ItemPromotion::default()
        };
        let (created, row) = self
            .promote_planning_item(Some(project), &assessment.lead_id, request, caller, scope)
            .await?;
        let task_reference = row.reference().into_owned();
        Ok(if created {
            self.sequence_changed();
            StageLeadOutcome::Promoted { task_reference }
        } else {
            StageLeadOutcome::AlreadyPromoted { task_reference }
        })
    }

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
            check_brief(brief)?;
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
        let targets = self.resolve_runway_references(&state)?;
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
        let runway_changed = store.reconcile_runways(
            now_ms(),
            |project| settings.require_active_project(project).is_ok(),
            |row| sequence_wait(row, waits.get(&row.task.identity().id), schedule),
            |reference| targets.get(reference).cloned(),
        )?;
        if changed {
            self.checkin_changed();
        } else if runway_changed {
            self.sequence_changed();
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
        let wait = |row: &TaskRow| {
            sequence_wait(
                row,
                state.waits.get(&row.task.identity().id),
                &state.schedule,
            )
        };
        if id.starts_with(RUNWAY_WAKEUP_PREFIX) {
            let targets = self.resolve_runway_references(state)?;
            Ok(state
                .store
                .prepare_runway_tell(id, recipient, now, wait, |reference| {
                    targets.get(reference).cloned()
                })?)
        } else {
            Ok(state.store.prepare_lane_tell(id, recipient, now, wait)?)
        }
    }
}

impl State {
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
