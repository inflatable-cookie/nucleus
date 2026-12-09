//! Close ordinary work only after checking that there is no code to merge.

use std::time::Duration;

use nucleus_core::{Authority, Command, CommandError, Forge, Observed, Task};
use nucleus_forge::Branches;
use nucleus_hosts::HostError;
use nucleus_store::{PlannerClaim, StoreError, TaskRow};

use crate::{
    Service, ServiceError, State, acp::WriteAccess, event, pass::capture_forge,
    project::ProjectRoute, web::ControllerScope,
};

#[derive(PartialEq, Eq)]
struct DoneGate {
    route: ProjectRoute,
    forge: Observed<Forge>,
    planner: Option<PlannerStanding>,
}

#[derive(PartialEq, Eq)]
struct PlannerStanding {
    epoch: u64,
    claim: Option<PlannerClaim>,
}

impl Service {
    pub(super) async fn done(
        &self,
        id: &str,
        reason: &str,
        authority: &Authority,
        session: Option<&WriteAccess>,
        scope: &ControllerScope,
    ) -> Result<TaskRow, ServiceError> {
        let (row, task, gate) = {
            let state = self.state.lock().await;
            let row = self.command_row(&state, id, scope, session)?;
            state.command_authority(authority)?;
            if state.store.is_batch(id)? {
                return Err(ServiceError::ReportInput(
                    "batch tasks close through their shards".into(),
                ));
            }
            let mut task = row.task.clone();
            task.command(
                Command::Done {
                    reason: reason.into(),
                },
                authority,
                &state.command_observation(&row),
            )?;
            let gate = self.done_gate(&state, &row, authority)?;
            (row, task, gate)
        };

        self.verify_done_owner(&row.task, authority).await?;
        self.verify_done(&row.task).await?;

        let _fence = self.command_fence(id, true).await?;
        let _projects = self.project_writes.read().await;
        self.storage.database().verify()?;
        let mut state = self.state.lock().await;
        if self.command_row(&state, id, scope, session)? != row {
            return Err(StoreError::StaleTask.into());
        }
        state.command_authority(authority)?;
        self.require_current_done_gate(&state, &row, authority, &gate)?;
        let mut audit = event("done_without_pr");
        audit.detail = serde_json::json!({
            "reason": reason.trim(),
            "authority": authority,
            "workerSummary": state.store.last_worker_summary(id)?,
        })
        .to_string();
        let version = self.commit(&mut state, &row, &task, &audit, None)?;
        Ok(TaskRow {
            task,
            version,
            number: row.number,
        })
    }

    pub(super) async fn done_available(&self, row: &TaskRow, authority: &Authority) -> bool {
        let id = &row.task.identity().id;
        let gate = {
            let state = self.state.lock().await;
            if state.store.is_batch(id).unwrap_or(true) || row.task.check_done().is_err() {
                return false;
            }
            let Ok(gate) = self.done_gate(&state, row, authority) else {
                return false;
            };
            gate
        };
        if self.verify_done_owner(&row.task, authority).await.is_err()
            || self.verify_done(&row.task).await.is_err()
        {
            return false;
        }
        let Ok(_fence) = self.command_fence(id, true).await else {
            return false;
        };
        let _projects = self.project_writes.read().await;
        let state = self.state.lock().await;
        self.lookup(&state, id).is_ok_and(|current| current == *row)
            && state.command_authority(authority).is_ok()
            && self
                .require_current_done_gate(&state, row, authority, &gate)
                .is_ok()
    }

    fn done_gate(
        &self,
        state: &State,
        row: &TaskRow,
        authority: &Authority,
    ) -> Result<DoneGate, ServiceError> {
        let identity = row.task.identity();
        let route = self.resolve_project(state, identity)?;
        let planner = match authority {
            Authority::Planner { actor } if identity.origin_thread.as_ref() != Some(actor) => {
                if state.live_planner_project(actor) != Some(route.project_id.as_str()) {
                    return Err(ServiceError::DoneAuthority);
                }
                let claim = state
                    .settings
                    .project_for_task(identity)
                    .and_then(|(_, project, _)| project.planner_claim.clone());
                Some(PlannerStanding {
                    epoch: state.planner_authority_epoch,
                    claim,
                })
            }
            _ => None,
        };
        Ok(DoneGate {
            route,
            forge: state.command_observation(row).forge,
            planner,
        })
    }

    fn require_current_done_gate(
        &self,
        state: &State,
        row: &TaskRow,
        authority: &Authority,
        gate: &DoneGate,
    ) -> Result<(), ServiceError> {
        if self.done_gate(state, row, authority)? != *gate {
            return Err(StoreError::StaleTask.into());
        }
        self.require_idle_done_roles(&row.task, &gate.route)
    }

    async fn verify_done_owner(
        &self,
        task: &Task,
        authority: &Authority,
    ) -> Result<(), ServiceError> {
        if let Authority::Planner { actor } = authority
            && !self.is_task_planner(task, actor).await?
        {
            return Err(ServiceError::DoneAuthority);
        }
        Ok(())
    }

    async fn verify_done(&self, task: &Task) -> Result<(), ServiceError> {
        tokio::time::timeout(Duration::from_secs(10), self.verify_done_evidence(task))
            .await
            .map_err(|_| ServiceError::DoneEvidenceTimeout)?
    }

    async fn verify_done_evidence(&self, task: &Task) -> Result<(), ServiceError> {
        let identity = task.identity();
        self.check_forge_ready()?;
        let branch = format!("ns-{}", identity.id);
        let branches = Branches::new(&identity.repository, &identity.base, &branch)?;
        if capture_forge(self, self.forge.has_open_branch_pr(&branches).await)? {
            return Err(ServiceError::DoneOpenPullRequest);
        }
        if let Some(pr) = task.pull_request() {
            match capture_forge(self, self.forge.observe(&branches.target(&pr.url)?).await)? {
                Forge::Open { .. } => return Err(ServiceError::DoneOpenPullRequest),
                Forge::Merged { .. } => return Err(ServiceError::DoneMergedPullRequest),
                Forge::Absent | Forge::Closed(_) => {}
            }
        }
        let published = capture_forge(self, self.forge.published_branches(&branches).await)?;
        if let Some((_, head)) = published.iter().find(|(name, _)| name == &branch) {
            let base = capture_forge(
                self,
                self.forge.branch_head(&branches, &identity.base).await,
            )?;
            if *head != base
                && !capture_forge(self, self.forge.contains(&branches, head, &base).await)?
            {
                return Err(ServiceError::DoneBranchAhead);
            }
        }
        Ok(())
    }

    fn require_idle_done_roles(
        &self,
        task: &Task,
        route: &ProjectRoute,
    ) -> Result<(), ServiceError> {
        let identity = task.identity();
        let path = nucleus_work::checkout_path(
            self.storage.work().path(),
            &identity.repository,
            &identity.id,
        );
        let binding = route.thread_binding(&path, &format!("ns-{}", identity.id))?;
        self.host
            .require_idle_roles(&binding, task)
            .map_err(|error| match error {
                HostError::RowChildBusy => CommandError::DoneRoleRunning.into(),
                _ => error.into(),
            })
    }
}
