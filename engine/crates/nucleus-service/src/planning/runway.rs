use nucleus_core::Authority;
use nucleus_store::planning::{Lane, LaneDocument, LaneRunway, RunwayItemInput};
use serde::Deserialize;

use super::stamp;
use crate::{ControllerScope, Service, ServiceError};

#[derive(Deserialize)]
pub(crate) struct LaneWrite {
    pub version: u64,
    #[serde(flatten)]
    pub document: LaneDocument,
    pub runway: Option<Vec<RunwayItemInput>>,
}

pub(crate) enum RunwayAction {
    PhaseDone,
    Pause,
    Resume { relayed: Option<String> },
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
        edit: LaneWrite,
        scope: &ControllerScope,
        caller: &Authority,
    ) -> Result<Lane, ServiceError> {
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        let saved = state.store.put_lane_with_runway(
            &project,
            lane,
            edit.version,
            edit.document,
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
        let saved = state
            .store
            .replace_lane_runway(&project, lane, upcoming, stamp(caller))?;
        self.planning_changes.send_replace(());
        Ok(saved)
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
                state.store.mark_current_runway_phase_done(&project, lane)?
            }
            RunwayAction::Pause => state.store.pause_lane_runway(&project, lane)?,
            RunwayAction::Resume { relayed } => {
                if let Authority::Planner { actor } = caller
                    && relayed.is_some()
                    && scope.actor() != Some(actor)
                {
                    return Err(ServiceError::DecisionOperator);
                }
                state
                    .store
                    .resume_lane_runway(&project, lane, relayed.as_deref(), stamp(caller))?
            }
        };
        self.planning_changes.send_replace(());
        Ok(saved)
    }
}
