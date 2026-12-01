use nucleus_store::{ProjectAudit, Projects, SettingsSnapshot, StorageError, StoreError};
use serde::Serialize;

use crate::{ControllerScope, Service, ServiceError, State, now_ms};

pub(crate) const MAX_REASON_CHARS: usize = 4000;

/// The result of a planner's archive or restore command.
#[derive(Serialize)]
pub(crate) struct ProjectArchived {
    project: String,
    name: String,
    archived: bool,
    /// False when the project was already in the requested state.
    changed: bool,
}

impl Service {
    /// Publish a Projects registry edit and its archive audit. The caller holds
    /// the project write fence and the state lock.
    pub(crate) fn publish_projects(
        &self,
        state: &mut State,
        revision: &str,
        actor: &str,
        reason: &str,
        patch: impl FnOnce(&mut Projects) -> Result<(), StorageError>,
    ) -> Result<(SettingsSnapshot<Projects>, bool), ServiceError> {
        self.recover_claim_notices(state)?;
        let audit = ProjectAudit {
            actor,
            reason,
            at_ms: now_ms(),
        };
        match state
            .store
            .edit_projects(&self.settings, revision, &audit, patch)
        {
            Ok((saved, changed)) => {
                if changed {
                    state.settings.projects = Some(saved.value.clone());
                    self.project_settings_changed(state);
                }
                Ok((saved, changed))
            }
            Err(error) => {
                // A failed commit can follow a published file, so read it again.
                if matches!(&error, StoreError::Sqlite(_))
                    || matches!(&error, StoreError::Storage(error) if error.may_have_published())
                {
                    let saved = self.settings.read::<Projects>();
                    state.settings.projects =
                        Some(saved.map_or_else(|_| Projects::default(), |saved| saved.value));
                    self.project_settings_changed(state);
                }
                Err(match error {
                    StoreError::Storage(error) => error.into(),
                    error => error.into(),
                })
            }
        }
    }

    /// Set a project's archived flag for a verified planner thread. A project
    /// already in that state counts as done and records no event.
    pub(crate) async fn set_project_archived(
        &self,
        scope: &ControllerScope,
        selector: Option<&str>,
        archived: bool,
        reason: &str,
    ) -> Result<ProjectArchived, ServiceError> {
        let actor = scope.actor().ok_or(ServiceError::ProjectArchivePlanner)?;
        let selector = selector.ok_or(ServiceError::ProjectRequired)?;
        let reason = reason.trim();
        if reason.is_empty() || reason.chars().count() > MAX_REASON_CHARS {
            return Err(ServiceError::ProjectArchiveReason);
        }
        let (_writes, mut state) = scope
            .with_enrollment(|| async {
                let writes = self.project_writes.write().await;
                let mut state = self.state.lock().await;
                self.require_controller(&mut state, actor)?;
                Ok((writes, state))
            })
            .await?;
        self.storage.database().verify()?;
        let id = state
            .settings
            .resolve_planning_project(selector)?
            .to_owned();
        let revision = self.settings.read::<Projects>()?.revision;
        let (saved, changed) =
            self.publish_projects(&mut state, &revision, actor, reason, |registry| {
                registry
                    .projects
                    .get_mut(&id)
                    .ok_or(StorageError::SettingsConflict)?
                    .archived = archived;
                Ok(())
            })?;
        let name = saved
            .value
            .projects
            .get(&id)
            .ok_or(ServiceError::Project)?
            .name
            .clone();
        Ok(ProjectArchived {
            project: id,
            name,
            archived,
            changed,
        })
    }
}
