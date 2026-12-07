use nucleus_core::Authority;
use nucleus_store::planning::{
    Horizon, Lane, LaneDocument, LanePlanFields, LaneRunway, RunwayGate, RunwayItemInput,
    RunwayItemKind, RunwayResumeAuthority, WaitTarget,
};
use serde::Deserialize;

use super::stamp;
use crate::{ControllerScope, Service, ServiceError, State};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LaneWrite {
    pub version: u64,
    #[serde(flatten)]
    pub document: LaneDocument,
    pub runway: Option<Vec<RunwayItemInput>>,
    pub horizon: Option<Horizon>,
    pub done_when: Option<String>,
    pub status_note: Option<String>,
}

pub(crate) enum RunwayAction {
    PhaseDone,
    Pause,
    Resume {
        relayed: Option<String>,
        expected_gate_id: Option<String>,
    },
}

impl Service {
    pub(crate) async fn read_lane_runway(
        &self,
        project: Option<&str>,
        lane: &str,
        scope: &ControllerScope,
    ) -> Result<LaneRunway, ServiceError> {
        let (state, project) = self.planning_read_in_scope(project, scope).await?;
        Ok(state.store.lane_runway(&project, lane)?)
    }

    pub(crate) async fn write_lane(
        &self,
        project: Option<&str>,
        lane: &str,
        mut edit: LaneWrite,
        scope: &ControllerScope,
        caller: &Authority,
    ) -> Result<Lane, ServiceError> {
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        if let Some(upcoming) = &mut edit.runway {
            self.bind_runway_targets(&state, upcoming)?;
        }
        let plan_fields = LanePlanFields {
            horizon: edit.horizon,
            done_when: edit.done_when,
            status_note: edit.status_note,
        };
        let saved = state.store.put_lane_with_options(
            &project,
            lane,
            edit.version,
            edit.document,
            &plan_fields,
            edit.runway.as_deref(),
            stamp(caller),
        )?;
        self.planning_changes.send_replace(());
        Ok(saved)
    }

    pub(crate) async fn set_lane_runway(
        &self,
        project: Option<&str>,
        lane: &str,
        upcoming: &[RunwayItemInput],
        scope: &ControllerScope,
        caller: &Authority,
    ) -> Result<LaneRunway, ServiceError> {
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        let mut upcoming = upcoming.to_vec();
        self.bind_runway_targets(&state, &mut upcoming)?;
        let saved = state
            .store
            .replace_lane_runway(&project, lane, &upcoming, stamp(caller))?;
        self.planning_changes.send_replace(());
        Ok(saved)
    }

    fn bind_runway_targets(
        &self,
        state: &State,
        items: &mut [RunwayItemInput],
    ) -> Result<(), ServiceError> {
        for item in items.iter_mut().filter(|item| item.id.is_none()) {
            if let RunwayItemKind::Gate {
                gate: RunwayGate::Wait { targets },
            } = &mut item.definition.kind
            {
                for target in targets {
                    if let WaitTarget::TaskRef { reference } = target {
                        *target = self.runway_target(state, reference)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn runway_target(
        &self,
        state: &State,
        reference: &str,
    ) -> Result<WaitTarget, ServiceError> {
        let task_id = self.resolve_peer_task_reference(state, reference)?;
        let row = self.lookup(state, &task_id)?;
        let (project_id, _, _) = state
            .settings
            .project_for_origin(&row.task.identity().repository)
            .ok_or(ServiceError::Project)?;
        Ok(WaitTarget::Task {
            project_id: project_id.into(),
            task_id,
        })
    }

    pub(crate) async fn change_lane_runway(
        &self,
        project: Option<&str>,
        lane: &str,
        action: RunwayAction,
        scope: &ControllerScope,
        caller: &Authority,
    ) -> Result<LaneRunway, ServiceError> {
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        let saved = match action {
            RunwayAction::PhaseDone => {
                state
                    .store
                    .mark_current_runway_phase_done(&project, lane, stamp(caller))?
            }
            RunwayAction::Pause => state
                .store
                .pause_lane_runway(&project, lane, stamp(caller))?,
            RunwayAction::Resume {
                relayed,
                expected_gate_id,
            } => {
                if let Authority::Planner { actor } = caller
                    && relayed.is_some()
                    && scope.actor() != Some(actor)
                {
                    return Err(ServiceError::DecisionOperator);
                }
                if expected_gate_id.is_some() && !matches!(caller, Authority::Operator { .. }) {
                    return Err(ServiceError::DecisionOperator);
                }
                let authority = match caller {
                    Authority::Operator { .. } => RunwayResumeAuthority::Operator {
                        relayed: relayed.as_deref(),
                        expected_gate_id: expected_gate_id.as_deref(),
                    },
                    Authority::Planner { .. } => RunwayResumeAuthority::Planner {
                        relayed: relayed.as_deref(),
                    },
                };
                state
                    .store
                    .resume_lane_runway(&project, lane, authority, stamp(caller))?
            }
        };
        self.planning_changes.send_replace(());
        Ok(saved)
    }
}
