use std::path::Path;

use nucleus_core::Task;
use nucleus_store::{
    CheckoutCleanup, CheckoutObject, CleanupDisposition, CleanupRecord, CleanupResolution,
    StoreError, TaskRow,
};
use nucleus_work::{Checkout, CheckoutEntry, WorkError};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{
    ControllerScope, Service, ServiceError, State, now_ms,
    pass::{RetirementEvidence, checkout_retained, checkout_retirement_wait, retirement_deferred},
    project_archive::MAX_REASON_CHARS,
    schedule::Priority,
    volume::Limit,
};

pub(super) const LOCKED_CHECKOUT: &str = "The Git worktree is locked.";
pub(super) const DIRTY_CHECKOUT: &str = "The checkout contains local changes.";

pub(super) fn closeout_checkout_cleanup(
    state: &State,
    checkout: &Checkout<'_>,
    object: CheckoutObject,
    reason: &str,
) -> Result<(CheckoutCleanup, CheckoutObject), ServiceError> {
    let path = checkout.path().to_str().ok_or(WorkError::InvalidPath)?;
    if let Some(existing) = state.store.checkout_cleanup(checkout.task())?
        && (existing.object != Some(object) || existing.finding.checkout != path)
    {
        return Err(WorkError::WrongCheckout.into());
    }
    Ok((
        CheckoutCleanup {
            checkout: path.into(),
            reason: reason.into(),
        },
        object,
    ))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CleanupView {
    task: String,
    obligation_id: i64,
    #[serde(flatten)]
    cleanup: CheckoutCleanup,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolution: Option<CleanupResolution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_action: Option<&'static str>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DispositionRequest {
    obligation_id: Option<i64>,
    reason: String,
    disposition: CleanupDisposition,
}

struct CleanupAuthority {
    settings: watch::Receiver<()>,
    projects: watch::Receiver<()>,
    origin_verified: bool,
}

impl CleanupAuthority {
    fn recheck(&self, state: &State, task: &Task, actor: &str) -> Result<(), ServiceError> {
        if self.settings.has_changed().unwrap_or(true)
            || self.projects.has_changed().unwrap_or(true)
        {
            return Err(StoreError::StaleTask.into());
        }
        // An unregistered origin can gain controller proof without a Projects edit.
        if let Some((_, archived)) = state.cleanup_project(task, actor)?
            && state.verified_cleanup_origin(task, archived) == self.origin_verified
        {
            return Ok(());
        }
        Err(StoreError::StaleTask.into())
    }
}

impl Service {
    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path is not general over the checkout's lifetime"
    )]
    pub(super) async fn retained_checkout_entry(
        &self,
        checkout: &Checkout<'_>,
    ) -> Result<CheckoutEntry, ServiceError> {
        Ok(self
            .checkout_job(
                checkout,
                "identifying the retained checkout",
                Limit::Check,
                |checkout| checkout.retained_entry(),
            )
            .await?)
    }

    pub(super) async fn record_checkout_retention(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        observed: CheckoutEntry,
        error: ServiceError,
    ) -> Result<ServiceError, ServiceError> {
        let reason = match error {
            ServiceError::CheckoutUnproved(reason) | ServiceError::ReportCheckout(reason) => reason,
            ServiceError::Workspace(WorkError::Locked) => LOCKED_CHECKOUT,
            error => return Ok(error),
        };
        if observed == CheckoutEntry::Absent
            || observed != self.retained_checkout_entry(checkout).await?
        {
            return Ok(ServiceError::CheckoutRetained(
                "The checkout changed during retirement. Checking again.".into(),
            ));
        }
        let object = match observed {
            CheckoutEntry::Identified(object) => Some(object),
            _ => None,
        };
        let id = &row.task.identity().id;
        let mut state = self.state.lock().await;
        let cleanup = CheckoutCleanup {
            checkout: checkout.path().display().to_string(),
            reason: reason.into(),
        };
        if state
            .store
            .open_checkout_cleanup(id, cleanup, object, now_ms())?
        {
            self.publish(id, row.version);
        }
        Ok(match error {
            ServiceError::CheckoutUnproved(_) | ServiceError::Workspace(WorkError::Locked) => {
                checkout_retained()
            }
            error => error,
        })
    }

    pub(super) async fn confirm_checkout_cleanup(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
        obligation: i64,
        evidence: Option<&RetirementEvidence>,
    ) -> Result<(), ServiceError> {
        let evidence = evidence.ok_or_else(retirement_deferred)?;
        #[cfg(test)]
        let checkpoint = self.git.0.clone();
        let trashed = self
            .checkout_job(
                checkout,
                "verifying recoverable checkout trash",
                Limit::Check,
                move |checkout| {
                    let proved = checkout.confirm_cleanup_trash()?;
                    #[cfg(test)]
                    crate::project::git_gate::retirement_checkpoint(&checkpoint, "cleanup-proof");
                    Ok(proved)
                },
            )
            .await?;
        if !trashed {
            return Err(cleanup_unverified());
        }
        let mut state = self.state.lock().await;
        evidence
            .recheck(&state, &row.task)
            .map_err(checkout_retirement_wait)?;
        let id = &row.task.identity().id;
        if !state.store.resolve_checkout_cleanup(
            id,
            obligation,
            &CleanupResolution::Automatic,
            now_ms(),
        )? {
            return Err(StoreError::StaleTask.into());
        }
        self.publish(id, row.version);
        Ok(())
    }

    pub(super) fn checkout_trash_prune_guard(&self) -> impl Fn(&Path) -> bool + use<> {
        let state = self.state.clone();
        let runtime = tokio::runtime::Handle::current();
        move |entry| {
            nucleus_work::trash_cleanup_obligation(entry).is_none_or(|opened| {
                runtime.block_on(async {
                    match state.lock().await.store.checkout_cleanup_pending(opened) {
                        Ok(pending) => !pending,
                        Err(error) => {
                            service_log!("reading checkout cleanup obligation {opened}: {error}");
                            false
                        }
                    }
                })
            })
        }
    }

    pub(crate) async fn authorize_checkout_cleanup(
        &self,
        scope: &ControllerScope,
    ) -> Result<(), ServiceError> {
        let actor = scope.actor().ok_or(ServiceError::PlannerAuthorityRefused)?;
        let archived = {
            let state = self.state.lock().await;
            state.settings.registered_planner_route(actor).is_some()
                && state.settings.planner_route(actor).is_none()
        };
        if archived {
            if !self.host.planner_routable(actor).await?
                || !self.check_cleanup_planner(actor).await?
            {
                return Err(ServiceError::PlannerAuthorityRefused);
            }
            return Ok(());
        }
        scope
            .with_enrollment(|| async {
                let mut state = self.state.lock().await;
                self.require_controller(&mut state, actor)
            })
            .await
    }

    pub(crate) async fn planner_checkout_cleanups(
        &self,
        scope: &ControllerScope,
    ) -> Result<Vec<CleanupView>, ServiceError> {
        let actor = scope.actor().ok_or(ServiceError::PlannerAuthorityRefused)?;
        let ids = {
            let state = self.state.lock().await;
            state.store.pending_checkout_cleanup()?
        };
        let mut pending = Vec::new();
        for id in ids {
            if let Some(view) = self.read_checkout_cleanup(&id, actor).await?
                && view.resolution.is_none()
            {
                pending.push(view);
            }
        }
        Ok(pending)
    }

    pub(crate) async fn planner_checkout_cleanup(
        &self,
        scope: &ControllerScope,
        id: &str,
    ) -> Result<CleanupView, ServiceError> {
        let actor = scope.actor().ok_or(ServiceError::PlannerAuthorityRefused)?;
        self.read_checkout_cleanup(id, actor)
            .await?
            .ok_or(ServiceError::Missing)
    }

    async fn read_checkout_cleanup(
        &self,
        id: &str,
        actor: &str,
    ) -> Result<Option<CleanupView>, ServiceError> {
        let row = self.task(id).await?;
        let Some(authority) = self.checkout_authority(&row.task, actor).await? else {
            return Ok(None);
        };
        let state = self.state.lock().await;
        authority.recheck(&state, &row.task, actor)?;
        let Some(cleanup) = state.store.checkout_cleanup(id)? else {
            return Ok(None);
        };
        Ok(Some(cleanup_view(
            &row,
            cleanup,
            state.store.checkout_cleanup_resolution(id)?,
        )))
    }

    pub(crate) async fn dispose_checkout(
        &self,
        scope: &ControllerScope,
        id: &str,
        request: DispositionRequest,
    ) -> Result<CleanupView, ServiceError> {
        let actor = scope.actor().ok_or(ServiceError::PlannerAuthorityRefused)?;
        if request.obligation_id.is_none() {
            let reference = self.task(id).await?.reference().into_owned();
            let open = self.planner_checkout_cleanups(scope).await?;
            let mine = open
                .iter()
                .filter(|item| item.task == reference)
                .map(|item| format!("{} ({})", item.obligation_id, item.task))
                .collect::<Vec<_>>();
            if mine.len() > 1 {
                return Err(ServiceError::CheckoutDispositionAmbiguous(mine.join(", ")));
            }
        }
        let reason = disposition_text(&request.reason)?;
        let disposition = match request.disposition {
            CleanupDisposition::Retained { location } => CleanupDisposition::Retained {
                location: disposition_text(&location)?,
            },
            CleanupDisposition::Removed => CleanupDisposition::Removed,
        };
        let row = self.task(id).await?;
        let Some(authority) = self.checkout_authority(&row.task, actor).await? else {
            return Err(ServiceError::PlannerAuthorityRefused);
        };
        let _fence = self.effect(&row).await?;
        let mut state = self.state.lock().await;
        authority.recheck(&state, &row.task, actor)?;
        if !row.task.phase().is_terminal() {
            return Err(StoreError::StaleTask.into());
        }
        // A claimed retirement step can outlast the task fence after a deadline.
        if let Some(error @ nucleus_store::StorageError::CallHeld { .. }) = self.volume.refusal(id)
        {
            return Err(nucleus_work::WorkError::from(error).into());
        }
        let cleanup = state
            .store
            .checkout_cleanup(id)?
            .ok_or(ServiceError::Missing)?;
        if request.obligation_id.is_some_and(|id| cleanup.id != id) {
            return Err(StoreError::StaleTask.into());
        }
        let resolution = CleanupResolution::Planner {
            actor: actor.into(),
            reason,
            disposition,
        };
        if state
            .store
            .resolve_checkout_cleanup(id, cleanup.id, &resolution, now_ms())?
        {
            self.wake_task(&mut state, id, row.version, Priority::Closeout);
        } else if state.store.checkout_cleanup_resolution(id)?.as_ref() != Some(&resolution) {
            return Err(ServiceError::CheckoutCleanupSettled);
        }
        Ok(cleanup_view(&row, cleanup, Some(resolution)))
    }

    async fn checkout_authority(
        &self,
        task: &Task,
        actor: &str,
    ) -> Result<Option<CleanupAuthority>, ServiceError> {
        let state = self.state.lock().await;
        let Some((project, archived)) = state.cleanup_project(task, actor)? else {
            return Ok(None);
        };
        let project = project.to_owned();
        let authority = CleanupAuthority {
            settings: self.settings_changes.subscribe(),
            projects: self.project_changes.subscribe(),
            origin_verified: state.verified_cleanup_origin(task, archived),
        };
        let origin = task.identity().origin_thread.as_deref().filter(|origin| {
            authority.origin_verified
                || if archived {
                    state.settings.registered_planner_route(origin).is_some()
                } else {
                    state.settings.planner_route(origin).is_some()
                }
        });
        drop(state);
        if let Some(origin) = origin
            && self.host.planner_routable(origin).await?
            && (authority.origin_verified || self.check_cleanup_planner(origin).await?)
        {
            return Ok((origin == actor).then_some(authority));
        }
        let planner = self.project_planner_for(&project, archived).await?;
        Ok((planner.as_deref() == Some(actor)).then_some(authority))
    }
}

impl State {
    fn cleanup_project(
        &self,
        task: &Task,
        actor: &str,
    ) -> Result<Option<(&str, bool)>, StoreError> {
        let Some((id, project, _)) = self.settings.project_for_task(task.identity()) else {
            return Ok(None);
        };
        if !self.cleanup_controller(actor, project.archived)
            || (task.identity().origin_thread.as_deref() != Some(actor)
                && self.registered_planner_project(actor) != Some(id))
            || self.retired_with_project(task)?
        {
            return Ok(None);
        }
        Ok(Some((id, project.archived)))
    }

    fn verified_cleanup_origin(&self, task: &Task, archived: bool) -> bool {
        task.identity()
            .origin_thread
            .as_deref()
            .is_some_and(|origin| self.cleanup_controller(origin, archived))
    }

    fn cleanup_controller(&self, actor: &str, archived: bool) -> bool {
        if archived {
            self.verified_cleanup_controller(actor)
        } else {
            self.verified_controller(actor)
        }
    }
}

pub(super) fn cleanup_unverified() -> ServiceError {
    ServiceError::CheckoutRetained(
        "Cleanup of the original checkout could not be verified. The responsible planner can use checkout.cleanup."
            .into(),
    )
}

fn disposition_text(text: &str) -> Result<String, ServiceError> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > MAX_REASON_CHARS {
        return Err(ServiceError::CheckoutDispositionInput);
    }
    Ok(text.into())
}

fn cleanup_view(
    row: &TaskRow,
    cleanup: CleanupRecord,
    resolution: Option<CleanupResolution>,
) -> CleanupView {
    let next_action = resolution.is_none().then_some(if cleanup.object.is_some() {
        "Inspect the checkout. Restore proof for automatic cleanup or record what happened using nucleus checkout.dispose."
    } else {
        "Inspect the retained files and record what happened using nucleus checkout.dispose."
    });
    CleanupView {
        task: row.reference().into_owned(),
        obligation_id: cleanup.id,
        cleanup: cleanup.finding,
        resolution,
        next_action,
    }
}
