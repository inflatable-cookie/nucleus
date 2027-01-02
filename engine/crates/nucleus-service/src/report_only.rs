//! Admission, lane authority and closeout for report-only tasks.

use nucleus_core::{
    Action, Authority, CommandError, Head, Identity, Phase, ReportArtifact, Role, Task, WaitReason,
    Workspace, milestone_qa_evidence_problems,
};
use nucleus_forge::Branches;
use nucleus_hosts::{HostError, NoticeOutcome, NoticeState, T3};
use nucleus_store::{
    DispatchMode, EventDraft, StoreError, TaskRow,
    planning::{Lane, LaneVersionSummary, WriteAt},
};
use nucleus_work::{Checkout, CommitGraph, WorkError};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    ControllerScope, Service, ServiceError, State, enrollment::PlanningRepository, event, now_ms,
    volume::Limit,
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WatcherSummary {
    pub(crate) count: usize,
    pub(crate) watching: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WatcherStatus {
    pub(crate) reference: String,
    pub(crate) title: String,
    pub(crate) phase: Phase,
    pub(crate) watchers: WatcherSummary,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WatchResponse {
    pub(crate) reference: String,
    pub(crate) title: String,
    pub(crate) phase: Phase,
    pub(crate) watching: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) outcome: Option<String>,
}

#[derive(Clone, Copy)]
pub(super) enum PlannerNotice {
    ReportReady,
    PrerequisiteRelease(i64),
    Completion,
    Profile,
    CheckoutCleanup(i64),
}

struct NoticeOccurrence {
    kind: PlannerNotice,
    effect: &'static str,
    version: i64,
    release_version: Option<i64>,
    intent_event: &'static str,
    not_sent_event: &'static str,
    rejected_event: &'static str,
    propagate_uncertain: bool,
}

enum NoticeClaim {
    ReportReady(Box<TaskRow>),
    PrerequisiteRelease(i64),
    Completion(bool),
    Profile,
    CheckoutCleanup,
}

enum SendOutcome {
    Delivered,
    Reopen {
        rejected: bool,
        error: Option<HostError>,
    },
    RetryRejected,
    Uncertain(HostError),
}

impl PlannerNotice {
    fn occurrence(self, row_version: i64) -> NoticeOccurrence {
        match self {
            Self::ReportReady => NoticeOccurrence {
                kind: self,
                effect: "report-ready",
                version: row_version,
                release_version: None,
                intent_event: "report_ready_planner_notice_intent",
                not_sent_event: "report_ready_planner_notice_not_sent",
                rejected_event: "planner_notice_rejected",
                propagate_uncertain: true,
            },
            Self::PrerequisiteRelease(release) => NoticeOccurrence {
                kind: self,
                effect: "prerequisite-release",
                version: release,
                release_version: Some(release),
                intent_event: "prerequisite_notice_intent",
                not_sent_event: "prerequisite_notice_not_sent",
                rejected_event: "planner_notice_rejected",
                propagate_uncertain: true,
            },
            Self::Completion => NoticeOccurrence {
                kind: self,
                effect: "completion",
                version: 0,
                release_version: None,
                intent_event: "completion_notice_intent",
                not_sent_event: "completion_notice_not_sent",
                rejected_event: "completion_notice_rejected",
                propagate_uncertain: false,
            },
            Self::Profile => NoticeOccurrence {
                kind: self,
                effect: "profile",
                version: row_version,
                release_version: None,
                intent_event: "profile_notice_intent",
                not_sent_event: "profile_notice_not_sent",
                rejected_event: "profile_notice_rejected",
                propagate_uncertain: false,
            },
            Self::CheckoutCleanup(obligation_id) => NoticeOccurrence {
                kind: self,
                effect: "checkout-cleanup",
                version: obligation_id,
                release_version: None,
                intent_event: "checkout_cleanup_notice_intent",
                not_sent_event: "checkout_cleanup_notice_not_sent",
                rejected_event: "checkout_cleanup_notice_rejected",
                propagate_uncertain: false,
            },
        }
    }
}

impl NoticeOccurrence {
    fn retry(
        &self,
        store: &nucleus_store::Store,
        row: &TaskRow,
    ) -> Result<Option<bool>, StoreError> {
        let task_id = &row.task.identity().id;
        match self.kind {
            PlannerNotice::Completion => store.completion_notice(task_id),
            PlannerNotice::ReportReady => row
                .task
                .report_task()
                .filter(|report| report.delivery.is_some() && !report.notice_attempted)
                .map(|_| store.planner_notice_rejected(task_id, None))
                .transpose(),
            PlannerNotice::PrerequisiteRelease(release) => {
                Ok(Some(store.planner_notice_rejected(task_id, Some(release))?))
            }
            PlannerNotice::Profile => Ok(Some(false)),
            PlannerNotice::CheckoutCleanup(obligation_id) => {
                if store.checkout_cleanup_resolution(task_id)?.is_some()
                    || store
                        .checkout_cleanup(task_id)?
                        .is_none_or(|cleanup| cleanup.id != obligation_id)
                {
                    return Ok(None);
                }
                let first_command = format!("task-{task_id}-checkout-cleanup-{obligation_id}");
                let first_detail =
                    checkout_cleanup_notice_detail(&first_command, obligation_id, false);
                let retry_detail = checkout_cleanup_notice_detail(
                    &format!("{first_command}-retry"),
                    obligation_id,
                    true,
                );
                if store.task_effect_recorded_after(
                    task_id,
                    self.intent_event,
                    &retry_detail,
                    self.not_sent_event,
                )? {
                    return Ok(None);
                }
                if store.task_effect_recorded_after(
                    task_id,
                    self.intent_event,
                    &first_detail,
                    self.not_sent_event,
                )? {
                    return Ok(store
                        .task_effect_recorded(task_id, self.rejected_event, &first_detail)?
                        .then_some(true));
                }
                Ok(Some(false))
            }
        }
    }

    async fn claim(
        &self,
        service: &Service,
        row: &TaskRow,
        retry: bool,
        audit: &EventDraft,
    ) -> Result<Option<NoticeClaim>, ServiceError> {
        let id = &row.task.identity().id;
        match self.kind {
            PlannerNotice::ReportReady => {
                let mut updated = row.task.clone();
                updated.mark_report_notice_attempted();
                Ok(Some(NoticeClaim::ReportReady(Box::new(
                    service.save(row, updated, audit).await?,
                ))))
            }
            PlannerNotice::PrerequisiteRelease(release) => {
                if !service
                    .state
                    .lock()
                    .await
                    .store
                    .claim_prerequisite_notice(id, release, audit)?
                {
                    return Ok(None);
                }
                service.publish(id, row.version);
                Ok(Some(NoticeClaim::PrerequisiteRelease(release)))
            }
            PlannerNotice::Completion => {
                let mut state = service.state.lock().await;
                state
                    .store
                    .set_completion_notice(id, None, Some(retry), None, audit)?;
                state.planner_notice_waiters.remove(id);
                Ok(Some(NoticeClaim::Completion(retry)))
            }
            PlannerNotice::Profile => Ok(service
                .state
                .lock()
                .await
                .store
                .claim_task_effect_after(id, audit, false, Some(self.not_sent_event))?
                .map(|_| NoticeClaim::Profile)),
            PlannerNotice::CheckoutCleanup(_) => Ok(service
                .state
                .lock()
                .await
                .store
                .claim_task_effect_after(id, audit, false, Some(self.not_sent_event))?
                .map(|_| NoticeClaim::CheckoutCleanup)),
        }
    }
}

impl NoticeClaim {
    async fn reopen(
        self,
        service: &Service,
        row: &TaskRow,
        audit: &EventDraft,
        outcome: &EventDraft,
        rejected: bool,
    ) -> Result<(), ServiceError> {
        let id = &row.task.identity().id;
        match self {
            Self::ReportReady(recorded) => {
                service.save(&recorded, row.task.clone(), outcome).await?;
            }
            Self::PrerequisiteRelease(release) => {
                let mut state = service.state.lock().await;
                state
                    .store
                    .reopen_prerequisite_notice(id, release, audit, outcome)?;
            }
            Self::Completion(retry) => {
                let mut state = service.state.lock().await;
                state.store.set_completion_notice(
                    id,
                    None,
                    None,
                    Some(retry || rejected),
                    outcome,
                )?;
            }
            Self::Profile | Self::CheckoutCleanup => {
                let mut state = service.state.lock().await;
                state.store.record_task_effect(id, outcome)?;
            }
        }
        Ok(())
    }
}

fn checkout_cleanup_notice_detail(command: &str, obligation_id: i64, retry: bool) -> String {
    serde_json::json!({
        "command": command,
        "obligationId": obligation_id,
        "retry": retry,
    })
    .to_string()
}

impl SendOutcome {
    fn classify(send: Result<NoticeOutcome, HostError>, retry: bool) -> Self {
        match send {
            Ok(NoticeOutcome::Accepted) => Self::Delivered,
            Ok(NoticeOutcome::Rejected) if !retry => Self::Reopen {
                rejected: true,
                error: None,
            },
            Ok(NoticeOutcome::Rejected) => Self::RetryRejected,
            Ok(NoticeOutcome::NotSent(error)) => Self::Reopen {
                rejected: false,
                error: Some(error),
            },
            Err(error) => Self::Uncertain(error),
        }
    }
}

pub(super) enum NoticeProgress {
    NoPlanner,
    Pending,
    Spent,
}

#[derive(Clone, Copy)]
pub(super) enum ReportBasePin<'a> {
    /// Capture the current published integration tip.
    CurrentTip,
    /// Require the current published integration tip to match this commit.
    RequireTip(&'a Head),
}

pub(crate) enum ReportLaneAccess {
    Current,
    Version(u64),
    Write { version: u64, document: String },
}

impl Service {
    pub(super) async fn capture_report_base(
        &self,
        identity: &Identity,
        route: &PlanningRepository,
        pin_mode: ReportBasePin<'_>,
    ) -> Result<Head, ServiceError> {
        let worktrees = self.worktrees();
        let checkout = worktrees.registered(&route.checkout, &identity.repository, &identity.id)?;
        let local = self
            .verify_registered_checkout(identity, &route.checkout, &route.base)
            .await?;
        let branches = report_branches(identity, &checkout)?;
        let tip = self.forge.branch_head(&branches, &identity.base).await?;
        let target = match pin_mode {
            ReportBasePin::CurrentTip => tip.clone(),
            ReportBasePin::RequireTip(expected) => {
                if *expected != tip {
                    return Err(ServiceError::ReportInput(
                        "origin integration head changed from the requested planning commit".into(),
                    ));
                }
                tip.clone()
            }
        };
        let step = "reading the integration checkout";
        let pinned = target.clone();
        let present = self
            .checkout_job(&checkout, step, Limit::Check, move |checkout| {
                checkout.require_commit(&pinned)
            })
            .await;
        match present {
            Ok(()) => {}
            Err(error @ WorkError::Storage(_)) => return Err(error.into()),
            Err(_) => {
                return Err(ServiceError::ReportInput(format!(
                    "fetch origin/{} in the registered repository to make the pinned commit {target} available",
                    identity.base
                )));
            }
        }
        let pinned = target.clone();
        let published = self
            .checkout_job(&checkout, step, Limit::Check, move |checkout| {
                Ok(checkout.integration_clean()? && checkout.contains(&local, &pinned)?)
            })
            .await?;
        if !published {
            return Err(ServiceError::ReportInput(
                "report-only admission requires a clean, published integration checkout".into(),
            ));
        }
        if self.forge.branch_head(&branches, &identity.base).await? != target {
            return Err(ServiceError::ReportInput(
                "origin integration head changed during report-only admission; retry".into(),
            ));
        }
        Ok(target)
    }

    /// Use only the run ticket, never a controller credential. A report-only run
    /// reads and writes its bound report lane, and reads any pinned baseline
    /// lanes admitted with the task. An implementation run reads, and never
    /// writes, a lane its held brief names.
    pub(crate) async fn report_lane(
        &self,
        id: &str,
        instance: &str,
        credential: &[u8; 32],
        project: &str,
        key: &str,
        access: ReportLaneAccess,
    ) -> Result<Lane, ServiceError> {
        let _fence = self.report_fence(id).await;
        self.storage.database().verify()?;
        let mut state = self.state.lock().await;
        let is_write = matches!(access, ReportLaneAccess::Write { .. });
        let (actor, pinned_baseline) =
            self.authorize_run_lane(&state, id, instance, credential, project, key, is_write)?;
        let mut lane = match (&pinned_baseline, &access) {
            (Some(pin), ReportLaneAccess::Version(requested)) if *requested != pin.version => {
                return Err(ServiceError::ReportInput(format!(
                    "baseline lane {} is pinned to version {}",
                    pin.key, pin.version
                )));
            }
            (Some(pin), _) => state
                .store
                .lane_version(project, &pin.key, pin.version)?
                .filter(|lane| lane.artifact() == *pin)
                .ok_or(StoreError::PlanningMissing)?,
            (None, ReportLaneAccess::Version(version)) => {
                state.store.lane_version_checked(project, key, *version)?
            }
            (None, ReportLaneAccess::Current | ReportLaneAccess::Write { .. }) => state
                .store
                .lane(project, key)?
                .ok_or(StoreError::PlanningMissing)?,
        };
        if let ReportLaneAccess::Write { version, document } = access {
            lane.document.document = document;
            lane = state.store.put_lane(
                project,
                key,
                version,
                lane.document,
                WriteAt {
                    actor: &actor,
                    at_ms: now_ms(),
                },
            )?;
            self.planning_changes.send_replace(());
        }
        Ok(lane)
    }

    /// List retained document versions for a lane authorized by the run ticket.
    /// Pinned baseline lanes expose only their pinned version.
    pub(crate) async fn report_lane_versions(
        &self,
        id: &str,
        instance: &str,
        credential: &[u8; 32],
        project: &str,
        key: &str,
    ) -> Result<Vec<LaneVersionSummary>, ServiceError> {
        let _fence = self.report_fence(id).await;
        self.storage.database().verify()?;
        let state = self.state.lock().await;
        let (_, pinned_baseline) =
            self.authorize_run_lane(&state, id, instance, credential, project, key, false)?;
        let versions = state.store.lane_versions(project, key)?;
        Ok(match pinned_baseline {
            Some(pin) => versions
                .into_iter()
                .filter(|entry| entry.version == pin.version)
                .collect(),
            None => versions,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "authenticates the run ticket and resolves lane scope in one lock hold"
    )]
    fn authorize_run_lane(
        &self,
        state: &State,
        id: &str,
        instance: &str,
        credential: &[u8; 32],
        project: &str,
        key: &str,
        write: bool,
    ) -> Result<(String, Option<ReportArtifact>), ServiceError> {
        let row = self.lookup(state, id)?;
        let run = row.task.authenticate_run(instance, credential)?;
        if run.launch().role != Role::Worker
            || run.last_send_at_ms().is_none()
            || run.report().is_some()
        {
            return Err(CommandError::InvalidReportCredential.into());
        }
        let pinned_baseline = if let Some(report) = row.task.report_task() {
            if report.project != project || !state.report_project_matches(&row.task) {
                return Err(CommandError::InvalidReportCredential.into());
            }
            if report.lane.as_deref() == Some(key) {
                None
            } else if let Some(baseline) =
                report.baselines.iter().find(|baseline| baseline.key == key)
            {
                if write {
                    return Err(ServiceError::ReportInput(
                        "writes are bound to the report lane; baseline lanes are read-only".into(),
                    ));
                }
                Some(baseline.clone())
            } else {
                return Err(CommandError::InvalidReportCredential.into());
            }
        } else {
            self.check_brief_lane(state, &row.task, project, key, write)?;
            None
        };
        Ok((run.launch().thread.clone(), pinned_baseline))
    }

    /// Admit an implementation run's lane read only when its held brief names
    /// the lane in this task's project. Writes need a report-only delivery lane.
    fn check_brief_lane(
        &self,
        state: &State,
        task: &Task,
        project: &str,
        key: &str,
        write: bool,
    ) -> Result<(), ServiceError> {
        if write {
            return Err(ServiceError::ReportInput(
                "an implementation run reads its brief's lanes; only a report-only delivery lane accepts edits".into(),
            ));
        }
        if self.resolve_project(state, task.identity())?.project_id != project {
            return Err(ServiceError::ReportInput(format!(
                "lane {key} is not in this task's project"
            )));
        }
        let policy = nucleus_core::profiles::BriefPolicy::parse(&task.brief().text)?;
        if !policy.lanes().iter().any(|lane| lane == key) {
            return Err(ServiceError::ReportInput(format!(
                "lane {key} is not named by this task's brief"
            )));
        }
        Ok(())
    }

    /// The task branch report completion asks GitHub about, on a verified route.
    pub(super) async fn report_completion_branches(
        &self,
        task: &Task,
    ) -> Result<Branches, ServiceError> {
        let identity = task.identity();
        let route = self.project_for(identity).await?;
        let worktrees = self.worktrees();
        let checkout = worktrees.registered(&route.checkout, &identity.repository, &identity.id)?;
        let branches = report_branches(identity, &checkout)?;
        self.verify_route(identity, &route).await?;
        Ok(branches)
    }

    /// Recheck the retained worker in the held shell as report completion commits.
    pub(super) fn require_idle_report_worker(
        &self,
        state: &State,
        task: &Task,
    ) -> Result<(), ServiceError> {
        let identity = task.identity();
        let route = self.resolve_project(state, identity)?;
        let worktrees = self.worktrees();
        let checkout = self.task_checkout_in(
            &worktrees,
            state,
            &route.checkout,
            &identity.repository,
            &identity.id,
        )?;
        let binding = self.checkout_binding_in(state, identity, &route, &checkout)?;
        let thread = task
            .threads()
            .get(Role::Worker)
            .ok_or(ServiceError::ReportWorkerBusy)?;
        if !self.host.report_worker_idle(&binding, thread)? {
            return Err(ServiceError::ReportWorkerBusy);
        }
        Ok(())
    }

    pub(super) async fn notify_report_ready(&self, row: &TaskRow) -> Result<Action, ServiceError> {
        let task = &row.task;
        let Some(report) = task.report_task() else {
            return Ok(Action::Nothing);
        };
        let Some((delivery, artifact)) = report
            .delivery
            .as_ref()
            .filter(|_| !report.notice_attempted)
            .and_then(|delivery| Some((delivery, delivery.artifact.as_ref()?)))
        else {
            return Ok(Action::Nothing);
        };
        let reference = row.reference();
        let headline = report_notice_headline(task, delivery.headline.as_deref());
        let text = format!(
            "Nucleus report ready for {reference}\n{headline}\nArtifact: {} v{} ({})\nRead with `nucleus report.get {reference}`.\nUse done with the exact artifact and an acceptance reason, or move to work with an instruction.",
            artifact.key, artifact.version, artifact.digest
        );
        let pending = self
            .send_planner_notice(row, PlannerNotice::ReportReady, &text)
            .await?;
        Ok(if pending {
            Action::Wait(WaitReason::Question)
        } else {
            Action::Nothing
        })
    }

    pub(crate) async fn watch_for_caller(
        &self,
        caller: &ControllerScope,
        authority: &Authority,
        selector: &str,
        subscribe: bool,
    ) -> Result<WatchResponse, ServiceError> {
        let (actor, default_repo) = self.resolve_watch_caller(caller, authority).await?;
        self.storage.database().verify()?;
        let mut state = self.state.lock().await;
        let id = self.resolve_watch_reference(&state, selector, default_repo.as_deref())?;
        Self::apply_watch(&mut state, &id, &actor, subscribe)
    }

    pub(crate) async fn watchers_for_caller(
        &self,
        caller: &ControllerScope,
        authority: &Authority,
        selector: &str,
    ) -> Result<WatcherStatus, ServiceError> {
        let (actor, default_repo) = self.resolve_watch_caller(caller, authority).await?;
        self.storage.database().verify()?;
        let state = self.state.lock().await;
        let id = self.resolve_watch_reference(&state, selector, default_repo.as_deref())?;
        self.read_watcher_status(&state, &id, &actor)
    }

    pub(crate) async fn watch_with_ticket(
        &self,
        task_id: &str,
        instance: &str,
        credential: &[u8; 32],
        selector: &str,
        subscribe: bool,
    ) -> Result<WatchResponse, ServiceError> {
        self.storage.database().verify()?;
        let mut state = self.state.lock().await;
        let (id, actor) =
            self.resolve_ticket_watch(&state, task_id, instance, credential, selector)?;
        Self::apply_watch(&mut state, &id, &actor, subscribe)
    }

    pub(crate) async fn watchers_with_ticket(
        &self,
        task_id: &str,
        instance: &str,
        credential: &[u8; 32],
        selector: &str,
    ) -> Result<WatcherStatus, ServiceError> {
        self.storage.database().verify()?;
        let state = self.state.lock().await;
        let (id, actor) =
            self.resolve_ticket_watch(&state, task_id, instance, credential, selector)?;
        self.read_watcher_status(&state, &id, &actor)
    }

    async fn resolve_watch_caller(
        &self,
        caller: &ControllerScope,
        authority: &Authority,
    ) -> Result<(String, Option<String>), ServiceError> {
        let Some(actor) = caller.actor() else {
            return match authority {
                Authority::Planner { actor } => Ok((actor.clone(), None)),
                Authority::Operator { .. } => Err(ServiceError::WatchAgentRequired),
            };
        };
        let registered = self
            .state
            .lock()
            .await
            .settings
            .planner_route(actor)
            .is_some();
        if registered {
            self.ensure_enrolled(actor).await?;
            let state = self.state.lock().await;
            Self::require_controller(&state, actor)?;
            let default_repo = state
                .live_planner_project(actor)
                .and_then(|project| state.settings.only_bound_repository(project))
                .map(str::to_owned);
            return Ok((actor.to_owned(), default_repo));
        }
        // Any live, unarchived T3 thread in the synchronized shell snapshot may watch/inspect
        // watch status across projects without making request-time host RPC calls (ruling 11).
        let identity = self
            .host
            .cached_thread_identity(actor)?
            .ok_or(ServiceError::WatchAgentRequired)?;
        let state = self.state.lock().await;
        let default_repo = state.settings.projects.as_ref().and_then(|projects| {
            let mut repos = projects.projects.values().filter_map(|project| {
                project
                    .repositories
                    .iter()
                    .any(|repo| repo.host_project.as_deref() == Some(identity.project_id.as_str()))
                    .then(|| match project.repositories.as_slice() {
                        [only] => Some(only.origin.clone()),
                        _ => None,
                    })
                    .flatten()
            });
            let first = repos.next()?;
            repos.next().is_none().then_some(first)
        });
        Ok((actor.to_owned(), default_repo))
    }

    fn resolve_ticket_watch(
        &self,
        state: &State,
        task_id: &str,
        instance: &str,
        credential: &[u8; 32],
        selector: &str,
    ) -> Result<(String, String), ServiceError> {
        let caller_row = self.lookup(state, task_id)?;
        let run = caller_row.task.authenticate_run(instance, credential)?;
        let actor = run.launch().thread.clone();
        let default_repo = &caller_row.task.identity().repository;
        let id = self.resolve_watch_reference(state, selector, Some(default_repo))?;
        Ok((id, actor))
    }

    fn read_watcher_status(
        &self,
        state: &State,
        id: &str,
        actor: &str,
    ) -> Result<WatcherStatus, ServiceError> {
        let row = self.lookup(state, id)?;
        let (count, watching) = state.store.watcher_summary(id, Some(actor))?;
        Ok(WatcherStatus {
            reference: row.reference().into_owned(),
            title: crate::titles::brief(&row.task),
            phase: row.task.phase(),
            watchers: WatcherSummary { count, watching },
        })
    }

    fn apply_watch(
        state: &mut State,
        id: &str,
        actor: &str,
        subscribe: bool,
    ) -> Result<WatchResponse, ServiceError> {
        let (row, watching) = if subscribe {
            let now = i64::try_from(now_ms()).unwrap_or(i64::MAX);
            state
                .store
                .watch_task(id, actor, now)?
                .ok_or(ServiceError::Missing)?
        } else {
            (
                state
                    .store
                    .unwatch_task(id, actor)?
                    .ok_or(ServiceError::Missing)?,
                false,
            )
        };
        let outcome = row
            .task
            .phase()
            .is_terminal()
            .then(|| batch_completion_text(&state.store, &row))
            .transpose()?;
        Ok(WatchResponse {
            reference: row.reference().into_owned(),
            title: crate::titles::brief(&row.task),
            phase: row.task.phase(),
            watching,
            outcome,
        })
    }

    pub(super) async fn notify_completion(&self, row: &TaskRow) -> Result<(), ServiceError> {
        let id = &row.task.identity().id;
        let pending = self.state.lock().await.store.completion_notices(id)?;
        if pending.is_empty() {
            return Ok(());
        }
        let text = batch_completion_text(&self.state.lock().await.store, row)?;
        let report = row.task.text_report().map(|delivery| {
            let reference = row.reference();
            let headline = report_notice_headline(&row.task, delivery.headline.as_deref());
            format!(
                "Nucleus report ready for {reference}\n{headline}\nRead with `nucleus report.get {reference}`."
            )
        });
        let mut recheck = false;
        for notice in pending {
            let progress = match notice.watcher {
                None => {
                    self.advance_planner_notice(
                        row,
                        PlannerNotice::Completion,
                        report.as_deref().unwrap_or(&text),
                    )
                    .await
                }
                Some(watcher) => {
                    self.advance_watcher_completion_notice(row, &watcher, &text)
                        .await
                }
            };
            match progress {
                Ok(NoticeProgress::Pending) | Err(ServiceError::Host(_)) => recheck = true,
                Ok(NoticeProgress::Spent | NoticeProgress::NoPlanner) => {}
                Err(error) => return Err(error),
            }
        }
        if recheck {
            self.recheck_effect(row, WaitReason::Question).await;
        }
        Ok(())
    }

    async fn advance_watcher_completion_notice(
        &self,
        row: &TaskRow,
        watcher: &str,
        text: &str,
    ) -> Result<NoticeProgress, ServiceError> {
        use NoticeProgress::{Pending, Spent};

        let _fence = self.effect(row).await?;
        let task = &row.task;
        let id = &task.identity().id;
        let Some(retry) = self
            .state
            .lock()
            .await
            .store
            .completion_notice_for(id, Some(watcher))?
        else {
            return Ok(Spent);
        };
        let command = watcher_completion_command(id, watcher, retry);
        let mut attempt = T3::prepare_notice(watcher.to_owned(), command, text)?;
        let observation = self.host.observe_watcher_notice(&attempt).await?;
        match observation.state {
            NoticeState::Gone => {
                let mut audit = event("completion_notice_watcher_dropped");
                audit.detail = serde_json::json!({
                    "recipient": watcher,
                    "reason": "thread_archived_or_gone",
                })
                .to_string();
                self.state.lock().await.store.set_completion_notice(
                    id,
                    Some(watcher),
                    Some(retry),
                    None,
                    &audit,
                )?;
                return Ok(Spent);
            }
            NoticeState::Started | NoticeState::Queued => {
                self.claim_watcher_notice(id, watcher, &attempt.command, retry)
                    .await?;
                return Ok(Spent);
            }
            NoticeState::Absent | NoticeState::Undelivered => {}
        }
        let Some(authorization) = observation.authorization else {
            return Ok(Pending);
        };
        let dispatch = {
            let _projects = self.project_writes.read().await;
            self.host.check_notice_target(&authorization)?;
            self.require_unchanged(task).await?;
            authorization.record(&mut attempt)?
        };
        let audit = self
            .claim_watcher_notice(id, watcher, &attempt.command, retry)
            .await?;
        match SendOutcome::classify(
            self.send_notice_preserving_snooze(Some(id), dispatch).await,
            retry,
        ) {
            SendOutcome::Delivered | SendOutcome::Uncertain(_) => Ok(Spent),
            SendOutcome::RetryRejected => {
                let mut rejected = audit;
                rejected.kind = "planner_notice_retry_rejected".into();
                self.state
                    .lock()
                    .await
                    .store
                    .record_task_effect(id, &rejected)?;
                Ok(Spent)
            }
            SendOutcome::Reopen { rejected, error } => {
                let mut outcome = event(if rejected {
                    "completion_notice_rejected"
                } else {
                    "completion_notice_not_sent"
                });
                outcome.detail = audit.detail;
                self.state.lock().await.store.set_completion_notice(
                    id,
                    Some(watcher),
                    None,
                    Some(retry || rejected),
                    &outcome,
                )?;
                match error {
                    Some(error) => Err(error.into()),
                    None => Ok(Pending),
                }
            }
        }
    }

    async fn claim_watcher_notice(
        &self,
        id: &str,
        watcher: &str,
        command: &str,
        retry: bool,
    ) -> Result<EventDraft, ServiceError> {
        let mut audit = event("completion_notice_intent");
        audit.detail = watcher_notice_detail(command, watcher, retry);
        self.state.lock().await.store.set_completion_notice(
            id,
            Some(watcher),
            Some(retry),
            None,
            &audit,
        )?;
        Ok(audit)
    }

    /// Make one attempt at an informational notice, returning whether it remains pending.
    pub(super) async fn send_planner_notice(
        &self,
        row: &TaskRow,
        notice: PlannerNotice,
        text: &str,
    ) -> Result<bool, ServiceError> {
        Ok(!matches!(
            self.advance_planner_notice(row, notice, text).await?,
            NoticeProgress::Spent
        ))
    }

    pub(super) async fn advance_planner_notice(
        &self,
        row: &TaskRow,
        notice: PlannerNotice,
        text: &str,
    ) -> Result<NoticeProgress, ServiceError> {
        let _fence = self.effect(row).await?;
        self.advance_planner_notice_fenced(row, notice, text).await
    }

    pub(super) async fn advance_planner_notice_fenced(
        &self,
        row: &TaskRow,
        notice: PlannerNotice,
        text: &str,
    ) -> Result<NoticeProgress, ServiceError> {
        use NoticeProgress::{NoPlanner, Pending, Spent};

        let task = &row.task;
        let id = &task.identity().id;
        let occurrence = notice.occurrence(row.version);
        let Some(retry) = occurrence.retry(&self.state.lock().await.store, row)? else {
            return Ok(Spent);
        };
        let Some(thread) = (match notice {
            PlannerNotice::CheckoutCleanup(_) => self.cleanup_notice_target(task).await?,
            _ => self.planner_notice_target(task).await?,
        }) else {
            return Ok(NoPlanner);
        };
        let profile_notice = matches!(notice, PlannerNotice::Profile);
        let suffix = if profile_notice {
            format!("-{}", hex::encode(&Sha256::digest(text.as_bytes())[..8]))
        } else {
            String::from(if retry { "-retry" } else { "" })
        };
        let command = format!(
            "task-{id}-{}-{}{suffix}",
            occurrence.effect, occurrence.version
        );
        let mut attempt = T3::prepare_notice(thread, command, text)?;
        let Some((authorization, _permit)) = self.prepare_planner_notice(row, &attempt).await?
        else {
            return Ok(Pending);
        };
        let dispatch = authorization.record(&mut attempt)?;
        let mut audit = event(occurrence.intent_event);
        audit.detail = match notice {
            PlannerNotice::Profile => {
                // Keep one intent per refusal even if the responsible planner changes.
                serde_json::json!({"command": attempt.command}).to_string()
            }
            PlannerNotice::CheckoutCleanup(obligation_id) => {
                checkout_cleanup_notice_detail(&attempt.command, obligation_id, retry)
            }
            _ => serde_json::json!({
                "command": attempt.command,
                "recipient": attempt.thread,
                "releaseVersion": occurrence.release_version,
                "version": occurrence.version,
                "retry": retry,
            })
            .to_string(),
        };
        let Some(claim) = occurrence.claim(self, row, retry, &audit).await? else {
            return Ok(Spent);
        };
        // The intent is durable before the write. Unknown delivery leaves it closed.
        match SendOutcome::classify(
            self.send_notice_preserving_snooze(Some(id), dispatch).await,
            retry,
        ) {
            SendOutcome::Delivered => Ok(Spent),
            SendOutcome::Uncertain(error) => {
                if occurrence.propagate_uncertain {
                    Err(error.into())
                } else {
                    Ok(Spent)
                }
            }
            SendOutcome::RetryRejected => {
                audit.kind = "planner_notice_retry_rejected".into();
                self.state
                    .lock()
                    .await
                    .store
                    .record_task_effect(id, &audit)?;
                Ok(Spent)
            }
            SendOutcome::Reopen { rejected, error } => {
                let mut outcome = event(if rejected {
                    occurrence.rejected_event
                } else {
                    occurrence.not_sent_event
                });
                outcome.detail.clone_from(&audit.detail);
                claim.reopen(self, row, &audit, &outcome, rejected).await?;
                match error {
                    Some(error) => Err(error.into()),
                    None => Ok(Pending),
                }
            }
        }
    }

    pub(super) async fn report_archive_head(
        &self,
        row: &TaskRow,
        checkout: &Checkout<'_>,
    ) -> Result<Option<Head>, ServiceError> {
        let task = &row.task;
        let report = task
            .report_task()
            .filter(|report| report.acceptance.is_some() || task.text_report().is_some())
            .ok_or(CommandError::ReportOwnerAction)?;
        if task.phase() != Phase::Done
            || task.hold().is_some()
            || self.dispatch_mode().await != DispatchMode::Running
        {
            return Err(crate::pass::retirement_deferred());
        }
        let head = match self.observe_checkout_for_retirement(checkout).await? {
            Workspace::Absent => return Ok(None),
            Workspace::Dirty | Workspace::ReviewDirty { .. } => self
                .deletion_only_head(checkout)
                .await?
                .ok_or(ServiceError::ReportCheckout(
                    "the retained checkout contains local changes",
                ))?,
            Workspace::Clean(head) => head,
        };
        let identity = task.identity();
        let route = self.project_for(identity).await?;
        self.checkout_binding(identity, &route, checkout).await?;
        self.verify_route(identity, &route).await?;
        let bounds: Vec<_> = report
            .planning_base
            .iter()
            .chain(&report.reported_heads)
            .cloned()
            .collect();
        let tip = head.clone();
        let contains = self
            .checkout_job(
                checkout,
                "comparing report heads",
                Limit::Check,
                move |checkout| {
                    for bound in &bounds {
                        if !checkout.contains(bound, &tip)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                },
            )
            .await?;
        if !contains {
            return Err(ServiceError::ReportCheckout(
                "the checkout does not contain its planning and authenticated report heads",
            ));
        }
        if self
            .is_published_checkout(identity, checkout, &head, CommitGraph::Local)
            .await?
        {
            Ok(Some(head))
        } else {
            Err(ServiceError::ReportCheckout(
                "the source is not proved published on origin",
            ))
        }
    }

    pub(super) async fn is_published_checkout(
        &self,
        identity: &Identity,
        checkout: &Checkout<'_>,
        head: &Head,
        graph: CommitGraph,
    ) -> Result<bool, ServiceError> {
        self.check_forge_ready()?;
        let branches = report_branches(identity, checkout)?;
        self.verify_published_head(checkout, head, &branches, &identity.base, graph)
            .await
            .inspect_err(|error| {
                if let ServiceError::Forge(error) = error {
                    crate::pass::record_forge_failure(self, error);
                }
            })
    }

    async fn verify_published_head(
        &self,
        checkout: &Checkout<'_>,
        head: &Head,
        branches: &Branches,
        base: &str,
        graph: CommitGraph,
    ) -> Result<bool, ServiceError> {
        let mut advertised = self.forge.published_branches(branches).await?;
        advertised.sort_by_key(|(branch, _)| {
            if branch == checkout.branch() {
                0
            } else if branch == base {
                1
            } else {
                2
            }
        });
        for (branch, tip) in advertised {
            #[cfg(test)]
            self.volume
                .gates
                .pause(checkout.task(), "before comparing published heads")
                .await;
            let (ancestor, descendant) = (head.clone(), tip.clone());
            let local = self
                .checkout_job(
                    checkout,
                    "comparing published heads",
                    Limit::Check,
                    move |checkout| checkout.contains_in_graph(&ancestor, &descendant, graph),
                )
                .await;
            let contained = match local {
                Ok(contained) => contained,
                Err(error) if crate::volume::busy(&error) => return Err(error.into()),
                Err(_) => self.forge.contains(branches, head, &tip).await?,
            };
            if contained && self.forge.branch_head(branches, &branch).await? == tip {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl State {
    /// The task's registered repository and base still belong to the report's project.
    pub(super) fn report_project_matches(&self, task: &Task) -> bool {
        let Some(report) = task.report_task() else {
            return false;
        };
        self.settings
            .project_for_origin(&task.identity().repository)
            .is_some_and(|(project, _, repo)| {
                project == report.project && repo.base == task.identity().base
            })
    }

    pub(super) fn verify_report_artifact(
        &self,
        task: &Task,
        artifact: &ReportArtifact,
        latest_required: bool,
    ) -> Result<(), ServiceError> {
        let report = task.report_task().ok_or_else(|| {
            ServiceError::ReportInput(
                "report_ready is only allowed when the brief opts into queue.reportOnly: true"
                    .into(),
            )
        })?;
        if !self.report_project_matches(task) || report.lane.as_deref() != Some(&artifact.key) {
            return Err(ServiceError::ReportInput(
                "report_ready artifact must use the task's attached report lane".into(),
            ));
        }
        let exact = self
            .store
            .lane_version(&report.project, &artifact.key, artifact.version)?;
        let latest = self.store.lane(&report.project, &artifact.key)?;
        let matches = |lane: &Lane| lane.artifact() == *artifact;
        if exact.as_ref().is_some_and(matches)
            && (!latest_required || latest.as_ref().is_some_and(matches))
        {
            if let Some(lane) = &exact {
                self.verify_milestone_qa_evidence(task, lane)?;
            }
            return Ok(());
        }
        let stored = exact.map_or_else(
            || format!("version {} is missing", artifact.version),
            |lane| format!("stored v{} digest {}", lane.version, lane.artifact().digest),
        );
        let latest = latest.map_or_else(
            || "the lane holds no document".into(),
            |lane| format!("latest v{} digest {}", lane.version, lane.artifact().digest),
        );
        Err(ServiceError::ReportInput(format!(
            "lane {} report names v{} digest {}; {stored}; {latest}. Re-read the lane and use its exact artifact",
            artifact.key, artifact.version, artifact.digest
        )))
    }
}

impl State {
    /// A Milestone QA record must carry complete per-selector evidence before
    /// it is delivered or accepted.
    fn verify_milestone_qa_evidence(&self, task: &Task, lane: &Lane) -> Result<(), ServiceError> {
        let Some(pin) = task
            .report_task()
            .and_then(|report| report.planning_base.as_ref())
        else {
            return Ok(());
        };
        if !self.store.is_milestone_qa_task(&task.identity().id)? {
            return Ok(());
        }
        let problems = milestone_qa_evidence_problems(&lane.document.document, pin.as_str());
        if problems.is_empty() {
            return Ok(());
        }
        Err(ServiceError::ReportInput(format!(
            "the Milestone QA record in lane {} v{} is incomplete: {}. Each slice needs selector, runKey, exitCode, counts, log and failing; fix the lane document and use the new artifact",
            lane.key,
            lane.version,
            problems.join("; ")
        )))
    }
}

fn report_notice_headline(task: &Task, headline: Option<&str>) -> String {
    headline
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(|| crate::titles::brief_title(task), str::to_owned)
}

fn completion_notice_text(row: &TaskRow) -> String {
    let name = row
        .number
        .map_or_else(|| row.reference().into_owned(), |n| format!("#{n}"));
    let title = crate::titles::brief_title(&row.task);
    if row.task.phase() == Phase::Cancelled {
        format!("{name} {title} was cancelled")
    } else {
        let mut text = format!("{name} {title} is done");
        if let Some(pr) = row.task.pull_request() {
            text.push_str(" · ");
            text.push_str(&pr.url);
        }
        text
    }
}

fn batch_completion_text(
    store: &nucleus_store::Store,
    row: &TaskRow,
) -> Result<String, ServiceError> {
    let mut text = completion_notice_text(row);
    if row.task.phase() == Phase::Done && store.is_batch(&row.task.identity().id)? {
        let exceptions = store.batch_exceptions(&row.task.identity().id, None)?;
        if !exceptions.is_empty() {
            text.push_str("\n\nBatch Exceptions\n");
            crate::batch::append_batch_exceptions(&mut text, &exceptions);
        }
    }
    Ok(text)
}

fn watcher_completion_command(id: &str, watcher: &str, retry: bool) -> String {
    let digest = Sha256::digest(watcher.as_bytes());
    let tag = hex::encode(&digest[..8]);
    let suffix = if retry { "-retry" } else { "" };
    format!("task-{id}-watch-{tag}{suffix}")
}

fn watcher_notice_detail(command: &str, watcher: &str, retry: bool) -> String {
    serde_json::json!({
        "command": command,
        "recipient": watcher,
        "watcher": true,
        "retry": retry,
    })
    .to_string()
}

fn report_branches(identity: &Identity, checkout: &Checkout<'_>) -> Result<Branches, ServiceError> {
    Ok(Branches::new(
        &identity.repository,
        &identity.base,
        checkout.branch(),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{native_fixture, native_fixture_with_ticket_gate};
    use nucleus_core::{
        Entry, Forge, Host, LaunchInputs, Observation, Observed, Report, ReportDelivery, RunState,
    };
    use nucleus_forge::GitHub;
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    async fn seed_report_ready(service: &Service) -> TaskRow {
        let head = service.fixture().start.clone();
        let mut task = Task::new_report_only(
            Identity {
                id: "report-notice".into(),
                reference: "Report notice".into(),
                repository: service.fixture().repository.clone(),
                base: service.fixture().base.clone(),
                entry: Entry::Brief,
                origin_thread: Some("planner-a".into()),
            },
            "Report brief".into(),
            "fixture-product".into(),
            Some(("qa".into(), head.clone())),
        );
        let mut observation = Observation {
            host: Observed::Unknown,
            forge: Observed::Known(Forge::Absent),
            workspace: Observed::Known(Workspace::Clean(head.clone())),
        };
        task.reconcile(&observation);
        let credential = task
            .reserve_grouped_launch(
                &observation,
                LaunchInputs {
                    scratch: None,
                    thread: "worker-thread".into(),
                    started_at: 1,
                    input: "fixture".into(),
                },
                &[4; 32],
                None,
                "fixture-group".into(),
            )
            .unwrap();
        let instance = task.run().unwrap().launch().instance.clone();
        task.record_send(&instance, 2).unwrap();
        task.record_report(
            &instance,
            credential.as_bytes(),
            Report::ReportReady(ReportDelivery {
                artifact: Some(ReportArtifact {
                    key: "qa".into(),
                    version: 1,
                    digest: "0".repeat(64),
                }),
                headline: None,
                summary: "Report ready".into(),
                head: Some(head),
            }),
        )
        .unwrap();
        observation.host = Observed::Known(Host::Current {
            instance,
            state: RunState::Ended,
        });
        assert_eq!(
            task.reconcile(&observation),
            Action::Advance(Phase::ReportReady)
        );
        service
            .state
            .lock()
            .await
            .store
            .create_with_facts(
                &task,
                &event("fixture"),
                nucleus_store::TaskAdmissionFacts::default(),
            )
            .unwrap();
        service.task("report-notice").await.unwrap()
    }

    async fn prime_report_503(checkout: &std::path::Path) -> (T3, tokio::task::JoinHandle<()>) {
        let reject = Arc::new(AtomicBool::new(false));
        let (host, server) =
            native_fixture_with_ticket_gate(Arc::clone(&reject), move |req| {
                assert_eq!(req["tag"], "orchestration.subscribeThread");
                json!({
                    "_tag":"Chunk","requestId":req["id"],"values":[
                        {"kind":"snapshot","snapshotSequence":2,"projection":{
                            "thread":{"id":"planner-a","projectId":"local-fixture","updatedAt":"2026-11-24T10:00:00Z"},
                            "messages":[],"runs":[]
                        }},
                        {"kind":"synchronized"}
                    ]
                })
            })
            .await;
        host.fixture_held_shell(&json!({
            "kind":"snapshot","snapshot":{
                "snapshotSequence":2,
                "projects":[{"id":"local-fixture","workspaceRoot":checkout}],
                "threads":[{
                    "id":"planner-a","projectId":"local-fixture",
                    "updatedAt":"2026-11-24T10:00:00Z","archivedAt":null,"deletedAt":null
                }]
            }
        }));
        let probe = T3::prepare_notice("planner-a".into(), "probe".into(), "probe").unwrap();
        let _ = host.observe_notice(&probe).await.unwrap();
        reject.store(true, Ordering::Relaxed);
        host.fixture_disconnect();
        (host, server)
    }

    #[tokio::test]
    async fn pre_send_notice_failure_reopens_report_notice_while_post_send_stays_uncertain() {
        // Part 1: pre-send 503 reopens the stored report-ready notice and records not_sent.
        let (_home, mut service) = crate::tests::fixture(GitHub::new("unused-test-forge").unwrap());
        let checkout = service.fixture().checkout.clone();
        let (host, server) = prime_report_503(&checkout).await;
        service.host = host;
        let row = seed_report_ready(&service).await;
        let err = service
            .advance_planner_notice(&row, PlannerNotice::ReportReady, "Report ready")
            .await
            .err()
            .unwrap();
        assert!(matches!(err, ServiceError::Host(HostError::Unavailable)));
        let reopened = service.task("report-notice").await.unwrap();
        assert!(!reopened.task.report_task().unwrap().notice_attempted);
        let history = service.history("report-notice", None, 20).await.unwrap();
        assert!(
            history
                .iter()
                .any(|entry| entry.content.kind == "report_ready_planner_notice_not_sent")
        );
        server.abort();

        // Part 2: post-send drop leaves the stored report-ready notice spent.
        let (_home, mut service) = crate::tests::fixture(GitHub::new("unused-test-forge").unwrap());
        let checkout = service.fixture().checkout.clone();
        let (host, server) = native_fixture(move |request| match request["tag"].as_str() {
            Some("orchestration.subscribeShell") => json!({
                "_tag":"Chunk","requestId":request["id"],"values":[
                    {"kind":"snapshot","snapshotSequence":1,"snapshot":{
                        "projects":[{"id":"local-fixture","workspaceRoot":checkout}],
                        "threads":[{"id":"planner-a","projectId":"local-fixture","updatedAt":"2026-11-24T10:00:00Z"}]
                    }},
                    {"kind":"synchronized"}
                ]
            }),
            Some("orchestration.subscribeThread") => json!({
                "_tag":"Chunk","requestId":request["id"],"values":[
                    {"kind":"snapshot","snapshotSequence":2,"projection":{
                        "thread":{"id":"planner-a","projectId":"local-fixture"},
                        "messages":[],"runs":[]
                    }},
                    {"kind":"synchronized"}
                ]
            }),
            Some("orchestration.dispatchCommand") => Value::Null,
            other => panic!("unexpected request: {other:?}"),
        })
        .await;
        service.host = host;
        service.host.fixture_project_shell(&json!({
            "projects":[{"id":"local-fixture", "workspaceRoot":service.fixture().checkout}],
            "threads":[{"id":"planner-a", "projectId":"local-fixture", "updatedAt":"2026-11-24T10:00:00Z"}]
        }), "fixture-acp");
        let row = seed_report_ready(&service).await;
        let err = service
            .advance_planner_notice(&row, PlannerNotice::ReportReady, "Report ready")
            .await
            .err()
            .unwrap();
        assert!(matches!(err, ServiceError::Host(HostError::Unavailable)));
        let spent = service.task("report-notice").await.unwrap();
        assert!(spent.task.report_task().unwrap().notice_attempted);
        server.abort();
    }
}
