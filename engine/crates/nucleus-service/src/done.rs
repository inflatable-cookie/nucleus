//! Close ordinary work only after checking that there is no code to merge.

use std::time::Duration;

use nucleus_core::{Authority, Command, CommandError, Forge, Task};
use nucleus_forge::Branches;
use nucleus_hosts::HostError;
use nucleus_store::{StoreError, TaskRow};

use crate::{
    Service, ServiceError, acp::WriteAccess, event, pass::capture_forge, web::ControllerScope,
};

impl Service {
    pub(super) async fn done(
        &self,
        id: &str,
        reason: &str,
        authority: &Authority,
        session: Option<&WriteAccess>,
        scope: &ControllerScope,
    ) -> Result<TaskRow, ServiceError> {
        let _fence = self.command_fence(id, true).await?;
        self.storage.database().verify()?;
        let state = self.state.lock().await;
        let row = self.command_row(&state, id, scope, session)?;
        state.command_authority(authority)?;
        let mut task = row.task.clone();
        task.command(
            Command::Done {
                reason: reason.into(),
            },
            authority,
            &state.command_observation(&row),
        )?;
        drop(state);

        self.verify_done_owner(&row.task, authority).await?;
        let _projects = self.project_writes.read().await;
        self.verify_done(&row.task).await?;

        let mut state = self.state.lock().await;
        if self.command_row(&state, id, scope, session)? != row {
            return Err(StoreError::StaleTask.into());
        }
        state.command_authority(authority)?;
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
        if row.task.check_done().is_err()
            || self.verify_done_owner(&row.task, authority).await.is_err()
            || self.verify_done(&row.task).await.is_err()
        {
            return false;
        }
        let Ok(_fence) = self.command_fence(id, true).await else {
            return false;
        };
        self.task(id).await.is_ok_and(|current| current == *row)
            && self.state.lock().await.command_authority(authority).is_ok()
    }

    async fn verify_done_owner(
        &self,
        task: &Task,
        authority: &Authority,
    ) -> Result<(), ServiceError> {
        if let Authority::Planner { actor } = authority
            && task.identity().origin_thread.as_ref() != Some(actor)
        {
            let state = self.state.lock().await;
            let project_planner = state
                .settings
                .project_for_task(task.identity())
                .is_some_and(|(project, _, _)| state.live_planner_project(actor) == Some(project));
            drop(state);
            if !project_planner
                || self.responsible_planner(task, false).await?.as_ref() != Some(actor)
            {
                return Err(ServiceError::DoneAuthority);
            }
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
        let route = self.project_for(identity).await?;
        let path = nucleus_work::checkout_path(
            self.storage.work().path(),
            &identity.repository,
            &identity.id,
        );
        let binding = route.thread_binding(&path, &branch)?;
        self.host
            .require_idle_roles(&binding, task)
            .map_err(|error| match error {
                HostError::RowChildBusy => CommandError::DoneRoleRunning.into(),
                _ => error.into(),
            })
    }
}
