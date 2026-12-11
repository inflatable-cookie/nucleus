use std::path::Path;

use nucleus_core::{Authority, Task};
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
    fallback: bool,
}

impl CleanupAuthority {
    fn recheck(
        &self,
        state: &State,
        task: &Task,
        scope: &ControllerScope,
    ) -> Result<(), ServiceError> {
        if self.settings.has_changed().unwrap_or(true)
            || self.projects.has_changed().unwrap_or(true)
        {
            return Err(StoreError::StaleTask.into());
        }
        let Some((project_id, project, _)) = state.settings.project_for_task(task.identity())
        else {
            return Err(StoreError::StaleTask.into());
        };
        if state.retired_with_project(task)? {
            return Err(StoreError::StaleTask.into());
        }
        if self.fallback {
            let allowed = scope.actor().is_none_or(|actor| {
                state.verified_controller(actor) && state.live_planner_project(actor).is_some()
            });
            let planner_appeared = state.verified_cleanup_origin(task, project.archived)
                || state.has_enrolled_project_cleanup_planner(project_id, project.archived);
            if allowed && !planner_appeared {
                return Ok(());
            }
            return Err(StoreError::StaleTask.into());
        }
        // An unregistered origin can gain controller proof without a Projects edit.
        if let Some(actor) = scope.actor()
            && state.cleanup_project(task, actor)?.is_some()
            && state.verified_cleanup_origin(task, project.archived) == self.origin_verified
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
            state.open_cleanups.insert(id.clone());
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
        state.open_cleanups.remove(id);
        state.cleanup_operator_fallbacks.remove(id);
        self.publish(id, row.version);
        Ok(())
    }

    pub(super) async fn handle_open_cleanup_obligation(
        &self,
        row: &TaskRow,
        cleanup: &CleanupRecord,
        error: &ServiceError,
    ) -> Result<(), ServiceError> {
        let id = &row.task.identity().id;
        {
            let mut state = self.state.lock().await;
            state.open_cleanups.insert(id.clone());
            let mut audit = crate::event("checkout_cleanup_logged");
            audit.detail = serde_json::json!({"obligationId": cleanup.id}).to_string();
            if state.store.claim_task_effect(id, &audit, false)?.is_some() {
                service_log!("{id}: {error}");
            }
        }
        let reference = row.reference();
        let title = crate::titles::brief_title(&row.task);
        let cause = error.to_string();
        let reason = if cause == cleanup.finding.reason {
            cause
        } else {
            format!("{} ({cause})", cleanup.finding.reason)
        };
        let text = format!(
            "Checkout cleanup needed for {reference}: {title}\nCheckout: {}\nReason: {reason}\nInspect the checkout and run `nucleus checkout.cleanup {reference}` or `nucleus checkout.dispose {reference} --reason TEXT --removed|--retained-at LOCATION`.",
            cleanup.finding.checkout,
        );
        match self
            .advance_planner_notice_fenced(
                row,
                crate::report_only::PlannerNotice::CheckoutCleanup(cleanup.id),
                &text,
            )
            .await
        {
            Ok(crate::report_only::NoticeProgress::NoPlanner) => {
                let mut state = self.state.lock().await;
                let mut audit = crate::event("checkout_cleanup_operator_fallback");
                audit.detail = serde_json::json!({"obligationId": cleanup.id}).to_string();
                let recorded = state.store.claim_task_effect(id, &audit, false)?.is_some();
                let changed = state
                    .cleanup_operator_fallbacks
                    .insert(id.clone(), cleanup.id)
                    != Some(cleanup.id);
                if recorded || changed {
                    self.title_wake.notify_one();
                    self.publish(id, row.version);
                }
            }
            Ok(
                crate::report_only::NoticeProgress::Pending
                | crate::report_only::NoticeProgress::Spent,
            ) => {
                let mut state = self.state.lock().await;
                if state.cleanup_operator_fallbacks.remove(id).is_some() {
                    self.title_wake.notify_one();
                    self.publish(id, row.version);
                }
            }
            Err(_) => {}
        }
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
        let Some(actor) = scope.actor() else {
            return Ok(());
        };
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
        self.ensure_enrolled(actor).await
    }

    pub(crate) async fn planner_checkout_cleanups(
        &self,
        authority: &Authority,
        scope: &ControllerScope,
    ) -> Result<Vec<CleanupView>, ServiceError> {
        let ids = {
            let state = self.state.lock().await;
            state.store.pending_checkout_cleanup()?
        };
        let mut pending = Vec::new();
        for id in ids {
            if let Some(view) = self.read_checkout_cleanup(&id, authority, scope).await?
                && view.resolution.is_none()
            {
                pending.push(view);
            }
        }
        Ok(pending)
    }

    pub(crate) async fn planner_checkout_cleanup(
        &self,
        authority: &Authority,
        scope: &ControllerScope,
        id: &str,
    ) -> Result<CleanupView, ServiceError> {
        self.read_checkout_cleanup(id, authority, scope)
            .await?
            .ok_or(ServiceError::Missing)
    }

    async fn read_checkout_cleanup(
        &self,
        id: &str,
        authority: &Authority,
        scope: &ControllerScope,
    ) -> Result<Option<CleanupView>, ServiceError> {
        let row = self.task(id).await?;
        let Some(guard) = self.checkout_authority(&row.task, authority, scope).await? else {
            return Ok(None);
        };
        let state = self.state.lock().await;
        guard.recheck(&state, &row.task, scope)?;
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
        authority: &Authority,
        scope: &ControllerScope,
        id: &str,
        request: DispositionRequest,
    ) -> Result<CleanupView, ServiceError> {
        let reason = disposition_text(&request.reason)?;
        let disposition = match request.disposition {
            CleanupDisposition::Retained { location } => CleanupDisposition::Retained {
                location: disposition_text(&location)?,
            },
            CleanupDisposition::Removed => CleanupDisposition::Removed,
        };
        let row = self.task(id).await?;
        let Some(guard) = self.checkout_authority(&row.task, authority, scope).await? else {
            return Err(ServiceError::PlannerAuthorityRefused);
        };
        let _fence = self.effect(&row).await?;
        let mut state = self.state.lock().await;
        guard.recheck(&state, &row.task, scope)?;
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
        let resolution = match authority {
            Authority::Operator { actor } => CleanupResolution::Operator {
                actor: actor.clone(),
                reason,
                disposition,
            },
            Authority::Planner { actor } => CleanupResolution::Planner {
                actor: actor.clone(),
                reason,
                disposition,
            },
        };
        if state
            .store
            .resolve_checkout_cleanup(id, cleanup.id, &resolution, now_ms())?
        {
            state.open_cleanups.remove(id);
            state.cleanup_operator_fallbacks.remove(id);
            self.wake_task(&mut state, id, row.version, Priority::Closeout);
        } else if state.store.checkout_cleanup_resolution(id)?.as_ref() != Some(&resolution) {
            return Err(ServiceError::CheckoutCleanupSettled);
        }
        Ok(cleanup_view(&row, cleanup, Some(resolution)))
    }

    pub(super) async fn cleanup_notice_target(
        &self,
        task: &Task,
    ) -> Result<Option<String>, ServiceError> {
        self.state
            .lock()
            .await
            .planner_notice_waiters
            .insert(task.identity().id.clone());
        self.responsible_cleanup_planner(task).await
    }

    async fn responsible_cleanup_planner(
        &self,
        task: &Task,
    ) -> Result<Option<String>, ServiceError> {
        let (project, archived, origin, origin_verified) = {
            let state = self.state.lock().await;
            let Some((id, project, _)) = state.settings.project_for_task(task.identity()) else {
                return Ok(None);
            };
            if state.retired_with_project(task)? {
                return Ok(None);
            }
            let archived = project.archived;
            let origin_verified = state.verified_cleanup_origin(task, archived);
            let origin = task
                .identity()
                .origin_thread
                .as_deref()
                .filter(|origin| !crate::web::mcp_tokens::is_mcp_actor(origin))
                .filter(|origin| {
                    origin_verified
                        || if archived {
                            state.settings.registered_planner_route(origin).is_some()
                        } else {
                            state.settings.planner_route(origin).is_some()
                        }
                })
                .map(str::to_owned);
            (id.to_owned(), archived, origin, origin_verified)
        };
        if let Some(origin) = origin
            && self.host.planner_routable(&origin).await?
            && (origin_verified || self.check_cleanup_planner(&origin).await?)
        {
            return Ok(Some(origin));
        }
        self.project_planner_for(&project, archived).await
    }

    async fn checkout_authority(
        &self,
        task: &Task,
        _authority: &Authority,
        scope: &ControllerScope,
    ) -> Result<Option<CleanupAuthority>, ServiceError> {
        let settings = self.settings_changes.subscribe();
        let projects = self.project_changes.subscribe();
        {
            let state = self.state.lock().await;
            let Some((_, _, _)) = state.settings.project_for_task(task.identity()) else {
                return Ok(None);
            };
            if state.retired_with_project(task)? {
                return Ok(None);
            }
            if let Some(actor) = scope.actor() {
                let project_member = state.cleanup_project(task, actor)?.is_some();
                let active_planner =
                    state.verified_controller(actor) && state.live_planner_project(actor).is_some();
                if !project_member && !active_planner {
                    return Ok(None);
                }
            }
        }
        if let Some(responsible) = self.responsible_cleanup_planner(task).await? {
            if scope.actor() != Some(responsible.as_str()) {
                return Ok(None);
            }
            let state = self.state.lock().await;
            let Some((_, archived)) = state.cleanup_project(task, &responsible)? else {
                return Ok(None);
            };
            return Ok(Some(CleanupAuthority {
                settings,
                projects,
                origin_verified: state.verified_cleanup_origin(task, archived),
                fallback: false,
            }));
        }
        let state = self.state.lock().await;
        if let Some(actor) = scope.actor()
            && (!state.verified_controller(actor) || state.live_planner_project(actor).is_none())
        {
            return Ok(None);
        }
        let Some((project_id, project, _)) = state.settings.project_for_task(task.identity())
        else {
            return Ok(None);
        };
        if state.retired_with_project(task)?
            || state.verified_cleanup_origin(task, project.archived)
            || state.has_enrolled_project_cleanup_planner(project_id, project.archived)
        {
            return Err(StoreError::StaleTask.into());
        }
        // Subscribe under the state lock after verifying absence, so a dead
        // planner evicted during `responsible_cleanup_planner` does not trip `recheck`.
        let settings = self.settings_changes.subscribe();
        let projects = self.project_changes.subscribe();
        Ok(Some(CleanupAuthority {
            settings,
            projects,
            origin_verified: false,
            fallback: true,
        }))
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
            .is_some_and(|origin| {
                !crate::web::mcp_tokens::is_mcp_actor(origin)
                    && self.cleanup_controller(origin, archived)
            })
    }

    fn has_enrolled_project_cleanup_planner(&self, project: &str, archived: bool) -> bool {
        self.registered_planner_candidates(project)
            .into_iter()
            .any(|actor| {
                self.cleanup_controller(&actor, archived)
                    && if archived {
                        self.registered_planner_project(&actor) == Some(project)
                    } else {
                        self.live_planner_project(&actor) == Some(project)
                    }
            })
    }

    fn has_configured_cleanup_planner(&self, task: &Task, project: &str, archived: bool) -> bool {
        task.identity()
            .origin_thread
            .as_deref()
            .is_some_and(|origin| {
                !crate::web::mcp_tokens::is_mcp_actor(origin)
                    && (self.cleanup_controller(origin, archived)
                        || if archived {
                            self.settings.registered_planner_route(origin).is_some()
                        } else {
                            self.settings.planner_route(origin).is_some()
                        })
            })
            || !self.registered_planner_candidates(project).is_empty()
    }

    pub(super) fn cleanup_needs_operator_attention(&self, task: &Task) -> Result<bool, StoreError> {
        let id = &task.identity().id;
        if !self.open_cleanups.contains(id) || self.retired_with_project(task)? {
            return Ok(false);
        }
        if self.cleanup_operator_fallbacks.contains_key(id) {
            return Ok(true);
        }
        let Some((project_id, project, _)) = self.settings.project_for_task(task.identity()) else {
            return Ok(true);
        };
        if self.verified_cleanup_origin(task, project.archived)
            || self.has_enrolled_project_cleanup_planner(project_id, project.archived)
        {
            return Ok(false);
        }
        Ok(!self.has_configured_cleanup_planner(task, project_id, project.archived))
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

pub(crate) fn cleanup_view(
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
