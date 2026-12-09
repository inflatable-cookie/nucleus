use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
    time::Duration,
};

use nucleus_core::{CommandError, QuestionDelivery, Role};
use nucleus_hosts::{NoticeAuthorization, NoticeOutcome, NoticeState, T3};
use nucleus_store::{
    StoredTell, TellDelivery, TellDispatch, TellProject, TellRows, TellState, TellSubmission,
    WORKER_NOTICE_PREFIX, planning::RUNWAY_WAKEUP_PREFIX,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    ControllerScope, Service, ServiceError, State, enrollment::EnrolledPlanner, now_ms,
    planning::new_id,
};

const MAX_TEXT_CHARS: usize = 4000;
const NO_PROJECT: &str = "no project";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TellRequest {
    pub(crate) to: TellTarget,
    pub(crate) text: String,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum TellTarget {
    One(String),
    Projects(Vec<String>),
    Reply { reply: String },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TellReceipt {
    message_id: String,
    from_project: String,
    to: String,
    recorded_at_ms: i64,
    #[serde(flatten)]
    outcome: TellOutcome,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TellResponse {
    deliveries: Vec<TellReceipt>,
    no_live_planners: Vec<TellProject>,
}

impl From<StoredTell> for TellResponse {
    fn from(stored: StoredTell) -> Self {
        Self {
            deliveries: stored
                .deliveries
                .into_iter()
                .map(TellReceipt::from)
                .collect(),
            no_live_planners: stored.no_live_planners,
        }
    }
}

struct PlannedTell {
    thread: String,
    ids: Vec<String>,
    text: String,
    handle: String,
    prior: Option<TellState>,
}

#[derive(Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum TellOutcome {
    Queued,
    Refused,
    Uncertain { detail: &'static str },
    Delivered { delivered_at_ms: i64 },
}

impl From<TellDelivery> for TellReceipt {
    fn from(row: TellDelivery) -> Self {
        Self {
            message_id: row.id,
            from_project: row.from_project,
            to: row.to_project,
            recorded_at_ms: row.recorded_at,
            outcome: match row.state {
                TellState::Refused | TellState::Superseded => TellOutcome::Refused,
                TellState::Pending | TellState::Accepted(_) => TellOutcome::Queued,
                TellState::InFlight(_) => TellOutcome::Uncertain {
                    detail: "Delivery is unconfirmed. Nucleus will check the recorded attempt without resending it.",
                },
                TellState::Delivered { at_ms, .. } => TellOutcome::Delivered {
                    delivered_at_ms: at_ms,
                },
            },
        }
    }
}

impl Service {
    pub(crate) async fn worker_notice(
        &self,
        task: &str,
        instance: &str,
        credential: &[u8; 32],
        input: &TellRequest,
    ) -> Result<TellResponse, ServiceError> {
        let mut verified = BTreeSet::new();
        let mut epoch = None;
        loop {
            self.storage.database().verify()?;
            let mut state = self.state.lock().await;
            let row = self.lookup(&state, task)?;
            let run = row.task.authenticate_run(instance, credential)?;
            if run.launch().role != Role::Worker {
                return Err(CommandError::InvalidReportCredential.into());
            }
            let text = tell_text(&input.text)?;
            let TellTarget::One(selector) = &input.to else {
                return Err(ServiceError::WorkerNoticeDenied);
            };
            let selector = selector.trim();
            if selector.is_empty() || selector.eq_ignore_ascii_case("all") {
                return Err(ServiceError::WorkerNoticeDenied);
            }
            let allowed = &row.task.brief().worker_notice_projects;
            let project = if allowed.iter().any(|id| id == selector) {
                selector
            } else {
                state
                    .settings
                    .resolve_planning_project(selector)
                    .map_err(|_| ServiceError::WorkerNoticeDenied)?
            };
            if !allowed.iter().any(|id| id == project) {
                return Err(ServiceError::WorkerNoticeDenied);
            }
            let digest = Sha256::digest(
                serde_json::to_vec(&(project, text)).map_err(nucleus_store::StoreError::from)?,
            );
            let key = format!("{WORKER_NOTICE_PREFIX}{instance}:{}", hex::encode(digest));
            let now = tell_clock();
            if let Some(replay) = state.store.tell_replay(&key, now)? {
                return Ok(replay.into());
            }
            let unavailable = || {
                ServiceError::PlannerEnrollmentUnavailable(
                    "Destination planner is unavailable. Nothing was queued.",
                )
            };
            if state
                .settings
                .projects
                .as_ref()
                .and_then(|registry| registry.projects.get(project))
                .is_none_or(|project| project.archived)
            {
                return Err(unavailable());
            }
            let projects = vec![project.to_owned()];
            let (routed, unrouted) = project_recipients(&state, projects, "");
            let pending = missing_tell_planners(&state, &unrouted, "", &mut verified, &mut epoch);
            if !pending.is_empty() {
                drop(state);
                self.verify_tell_recipients(pending, &mut verified).await?;
                continue;
            }
            if routed.is_empty() {
                return Err(unavailable());
            }
            let identity = row.task.identity();
            let (from, _, _) = state
                .settings
                .project_for_task(identity)
                .ok_or(ServiceError::Project)?;
            let from = from.to_owned();
            let text = format!(
                "Worker notice for {} (task {}, run {instance})\n\n{text}",
                row.reference(),
                identity.id
            );
            return self.queue_tell(
                &mut state,
                &TellSubmission {
                    key: &key,
                    sender: identity.origin_thread.as_deref().unwrap_or(""),
                    direct: None,
                    from_project: &from,
                    text: &text,
                    recorded_at: now,
                    no_live_planners: &[],
                },
                routed,
            );
        }
    }

    /// Queue information for project planners and return the durable receipts.
    /// Both admission and receipt lookup require a verified calling thread.
    pub(crate) async fn tell(
        &self,
        caller: &ControllerScope,
        input: &TellRequest,
    ) -> Result<TellResponse, ServiceError> {
        let actor = caller
            .actor()
            .ok_or(ServiceError::PlannerEnrollmentRefused(
                "Sending messages requires a verified T3 thread.",
            ))?;
        let text = tell_text(&input.text)?;
        let selectors = tell_selectors(&input.to)?;
        let mut verified = BTreeSet::new();
        let mut epoch = None;
        loop {
            self.ensure_enrolled(actor).await?;
            self.storage.database().verify()?;
            let mut state = self.state.lock().await;
            Self::require_controller(&state, actor)?;
            let from = state
                .live_planner_project(actor)
                .unwrap_or(NO_PROJECT)
                .to_owned();
            let now = tell_clock();
            let direct_route = if let TellTarget::Reply { reply } = &input.to {
                let (project, thread) = state
                    .store
                    .tell_reply_route(reply, actor, now)?
                    .ok_or(ServiceError::TellReply)?;
                Some((project, thread))
            } else {
                None
            };
            let key = hex::encode(Sha256::digest(
                match &input.to {
                    TellTarget::Reply { reply } => serde_json::to_vec(&(actor, reply, text)),
                    _ => serde_json::to_vec(&(actor, &from, &selectors, text)),
                }
                .map_err(nucleus_store::StoreError::from)?,
            ));

            if let Some(replay) = state.store.tell_replay(&key, now)? {
                return Ok(replay.into());
            }
            let (routed, unrouted, direct) = match direct_route {
                Some((project, thread)) if !thread.is_empty() => {
                    (vec![project], Vec::new(), Some(thread))
                }
                project_route => {
                    let projects = if let Some((id, _)) = project_route {
                        vec![id]
                    } else {
                        tell_projects(&state, selectors.as_ref())?
                            .into_iter()
                            .map(str::to_owned)
                            .collect()
                    };
                    let (routed, unrouted) = project_recipients(&state, projects, actor);
                    let pending =
                        missing_tell_planners(&state, &unrouted, actor, &mut verified, &mut epoch);
                    if !pending.is_empty() {
                        drop(state);
                        self.verify_tell_recipients(pending, &mut verified).await?;
                        continue;
                    }
                    (routed, unrouted, None)
                }
            };
            let no_live_planners: Vec<_> = unrouted
                .into_iter()
                .map(|id| TellProject {
                    name: project_name(&state, &id).into(),
                    id,
                })
                .collect();
            return self.queue_tell(
                &mut state,
                &TellSubmission {
                    key: &key,
                    sender: actor,
                    direct: direct.as_deref(),
                    from_project: &from,
                    text,
                    recorded_at: now,
                    no_live_planners: &no_live_planners,
                },
                routed,
            );
        }
    }

    fn queue_tell(
        &self,
        state: &mut State,
        submission: &TellSubmission<'_>,
        projects: Vec<String>,
    ) -> Result<TellResponse, ServiceError> {
        let recipients = projects
            .into_iter()
            .map(|project| Ok((project, new_id("tell")?)))
            .collect::<Result<Vec<_>, ServiceError>>()?;
        let deliveries = state.store.record_tell(submission, &recipients)?;
        if !deliveries.is_empty() {
            self.tell_wake.notify_one();
        }
        Ok(StoredTell {
            deliveries,
            no_live_planners: submission.no_live_planners.to_vec(),
        }
        .into())
    }

    async fn verify_tell_recipients(
        &self,
        pending: BTreeSet<String>,
        verified: &mut BTreeSet<String>,
    ) -> Result<(), ServiceError> {
        futures_util::future::try_join_all(
            pending
                .iter()
                .map(|actor| self.verify_broadcast_recipient(actor)),
        )
        .await?;
        verified.extend(pending);
        Ok(())
    }

    pub(crate) async fn claim_planner(&self, scope: &ControllerScope) -> Result<(), ServiceError> {
        let no_project = || {
            ServiceError::PlannerEnrollmentRefused(
                "Claiming project mail requires a verified planner in that project.",
            )
        };
        let actor = scope.actor().ok_or_else(no_project)?;
        self.ensure_enrolled(actor).await?;
        let _write = self.project_writes.write().await;
        let mut state = self.state.lock().await;
        Self::require_controller(&state, actor)?;
        let project = state
            .live_planner_project(actor)
            .ok_or_else(no_project)?
            .to_owned();
        self.record_claim_notice(&mut state, &project)?;
        let file = self.settings.clone();
        let claimed = actor.to_owned();
        let id = project.clone();
        let occurrence = new_id("claim")?;
        let saved = tokio::task::spawn_blocking(move || {
            let before = file.read::<nucleus_store::Projects>()?;
            file.edit(
                &before.revision,
                |projects: &mut nucleus_store::Projects| {
                    let entry = projects
                        .projects
                        .get_mut(&id)
                        .filter(|p| {
                            !p.archived
                                && p.repositories
                                    .iter()
                                    .any(|repo| repo.planner_threads.contains(&claimed))
                        })
                        .ok_or(nucleus_store::StorageError::SettingsConflict)?;
                    entry.set_planner_claim(claimed, occurrence);
                    Ok(())
                },
            )
        })
        .await
        .map_err(|_| ServiceError::Input)??;
        state.settings.projects = Some(saved.0.value);
        if saved.1 {
            self.settings_changes.send_replace(());
            self.project_settings_changed(&mut state);
            self.tell_wake.notify_one();
        }
        self.record_claim_notice(&mut state, &project)
    }

    fn record_claim_notice(&self, state: &mut State, project: &str) -> Result<(), ServiceError> {
        let Some(claim) = state
            .settings
            .projects
            .as_ref()
            .and_then(|s| s.projects.get(project))
            .and_then(|p| p.planner_claim.as_ref())
        else {
            return Ok(());
        };
        let Some(previous) = &claim.replaced else {
            return Ok(());
        };
        if !state.store.has_tell_request(&claim.occurrence)? {
            let submission = TellSubmission {
                key: &claim.occurrence,
                sender: &claim.thread,
                direct: Some(previous),
                from_project: project,
                text: "Another thread claimed this project. New project messages go to that planner.",
                recorded_at: tell_clock(),
                no_live_planners: &[],
            };
            state
                .store
                .record_tell(&submission, &[(project.to_owned(), new_id("tell")?)])?;
            self.tell_wake.notify_one();
        }
        Ok(())
    }

    pub(crate) fn recover_claim_notices(&self, state: &mut State) -> Result<(), ServiceError> {
        let projects: Vec<_> = state
            .settings
            .projects
            .iter()
            .flat_map(|all| all.projects.iter())
            .filter(|(_, p)| {
                p.planner_claim
                    .as_ref()
                    .is_some_and(|claim| claim.replaced.is_some())
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in projects {
            self.record_claim_notice(state, &id)?;
        }
        Ok(())
    }

    pub(super) async fn watch_tells(&self) {
        let mut errors = TellErrorLog::default();
        loop {
            match self.wait_tell().await {
                Ok(row) => match self.advance_tell(&row).await {
                    Ok(()) => errors.clear(&row.id),
                    Err(error) => {
                        // The Defer below records the retry. Log the delivery
                        // error once per tell state so a retry loop stays readable.
                        if errors.record(&row.id, &row.state, &error.to_string()) {
                            service_log!("project tell {}: {error}", row.id);
                        }
                        if let Err(error) =
                            self.save_tell(tell_rows(&row), TellDispatch::Defer).await
                        {
                            service_log!("project tell {}: {error}", row.id);
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                    }
                },
                Err(error) => {
                    service_log!("project tell queue: {error}");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    }

    async fn wait_tell(&self) -> Result<TellDelivery, ServiceError> {
        loop {
            self.host.wait_for_requests().await;
            self.storage.database().verify()?;
            let next = {
                let mut state = self.state.lock().await;
                self.recover_claim_notices(&mut state)?;
                state.store.next_tell()?
            };
            if let Some(row) = next {
                let delay = row
                    .retry_at
                    .unwrap_or_default()
                    .saturating_sub(tell_clock());
                let delay = u64::try_from(delay).unwrap_or_default();
                if delay == 0 {
                    return Ok(row);
                }
                tokio::select! {
                    () = self.tell_wake.notified() => {},
                    () = tokio::time::sleep(Duration::from_millis(delay)) => {},
                }
            } else {
                self.tell_wake.notified().await;
            }
        }
    }

    pub(super) async fn advance_tell(&self, row: &TellDelivery) -> Result<(), ServiceError> {
        self.advance_tell_with_clock(row, tell_clock).await
    }

    pub(super) async fn advance_tell_with_clock(
        &self,
        row: &TellDelivery,
        clock: impl Fn() -> i64 + Send,
    ) -> Result<(), ServiceError> {
        match &row.state {
            TellState::Pending => self.send_tell(row, clock).await,
            TellState::InFlight(attempt) | TellState::Accepted(attempt) => {
                let transition = self.reconcile_tell(row, attempt).await?;
                self.save_tell(tell_rows(row), transition).await
            }
            TellState::Refused | TellState::Superseded | TellState::Delivered { .. } => {
                Err(ServiceError::Input)
            }
        }
    }

    async fn resolve_tell(&self, row: &TellDelivery) -> Result<Option<PlannedTell>, ServiceError> {
        if let Some(thread) = &row.direct {
            let state = self.state.lock().await;
            return Self::plan_tell(&state, row, thread).map(Some);
        }
        let candidates = {
            let state = self.state.lock().await;
            let mut choices = state.planner_candidates_for(&row.to_project);
            choices.sort_by_key(|thread| {
                Some(thread.as_str()) != claimed_thread(&state, &row.to_project)
            });
            choices
        };
        for actor in candidates.into_iter().filter(|actor| {
            actor != tell_sender_excluded(row) && Some(actor) != row.gone_sender.as_ref()
        }) {
            if self.check_registered_planner(&actor).await? {
                break;
            }
        }
        let state = self.state.lock().await;
        target_planner(&state, row)
            .map(|proof| Self::plan_tell(&state, row, &proof.identity.id))
            .transpose()
    }

    async fn send_tell(
        &self,
        row: &TellDelivery,
        clock: impl Fn() -> i64,
    ) -> Result<(), ServiceError> {
        let lane_notice = if row.request_key.starts_with(RUNWAY_WAKEUP_PREFIX) {
            self.storage.database().verify()?;
            let mut state = self.state.lock().await;
            let Some(notice) = Self::prepare_lane_tell(&mut state, &row.id, None, clock())? else {
                return Ok(());
            };
            Some(notice)
        } else {
            None
        };
        if row
            .request_key
            .starts_with(nucleus_store::planning::MILESTONE_WAKEUP_PREFIX)
            && !self
                .state
                .lock()
                .await
                .store
                .milestone_wakeup_owed(&row.id, tell_clock())?
        {
            return self
                .save_tell(tell_rows(row), TellDispatch::Advance(TellState::Refused))
                .await;
        }
        let Some(PlannedTell {
            thread,
            ids,
            text,
            handle,
            prior,
        }) = self.resolve_tell(row).await?
        else {
            return self.unavailable_tell(row).await;
        };
        let ids: Vec<_> = ids.iter().map(String::as_str).collect();
        let rows = TellRows::Receipts(&ids);
        if let Some(prior) = prior {
            return self.save_tell(rows, TellDispatch::Advance(prior)).await;
        }

        let text = lane_notice.as_deref().unwrap_or(&text);
        let rendered = self.render_tell(row, text).await;
        let mut attempt = T3::prepare_notice(thread, new_id("tell-notice")?, &rendered)?;
        let observed = self.host.observe_notice(&attempt).await?;
        if observed.state == NoticeState::Gone {
            return self.unavailable_tell(row).await;
        }
        let Some(authorization) = observed.authorization else {
            return self.save_tell(rows, TellDispatch::Defer).await;
        };
        let _projects = self.project_writes.read().await;
        if !self.tell_notice_allowed(row, &authorization).await? {
            return self.save_tell(rows, TellDispatch::Defer).await;
        }
        let dispatch = authorization.record(&mut attempt)?;
        self.storage.database().verify()?;
        let saved = {
            let mut state = self.state.lock().await;
            let now = clock();
            if lane_notice.is_some()
                && Self::prepare_lane_tell(&mut state, &row.id, Some(&attempt.thread), now)?
                    .as_deref()
                    != Some(text)
            {
                return Ok(());
            }
            state
                .store
                .settle_tells(
                    rows,
                    TellDispatch::Send {
                        notice: attempt.clone(),
                        handle,
                    },
                    now,
                )
                .map_err(ServiceError::from)
        };
        if matches!(
            saved,
            Err(ServiceError::Store(
                nucleus_store::StoreError::TellRateLimit(_)
            ))
        ) {
            return Ok(());
        }
        saved?;
        let transition = match self.send_notice_preserving_snooze(None, dispatch).await? {
            NoticeOutcome::Accepted => {
                self.record_assess_outcome(row, None).await?;
                TellDispatch::Advance(TellState::Accepted(attempt))
            }
            NoticeOutcome::Rejected | NoticeOutcome::NotSent(_) => TellDispatch::Retry,
        };
        self.save_tell(rows, transition).await
    }

    async fn render_tell<'a>(&self, row: &TellDelivery, text: &'a str) -> Cow<'a, str> {
        if !row.id.starts_with(RUNWAY_WAKEUP_PREFIX) {
            return Cow::Borrowed(text);
        }
        let head = self.runway_heads(&row.to_project).await;
        let (digest, commands) = text.rsplit_once('\n').unwrap_or((text, ""));
        Cow::Owned(format!("{digest}\n{head}\n{commands}"))
    }

    async fn runway_heads(&self, project: &str) -> String {
        use nucleus_forge::Branches;

        let repositories = {
            let state = self.state.lock().await;
            state
                .settings
                .projects
                .as_ref()
                .and_then(|projects| projects.projects.get(project))
                .map(|project| {
                    project
                        .repositories
                        .iter()
                        .map(|repo| (repo.origin.clone(), repo.base.clone()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        let mut heads = Vec::new();
        for (origin, base) in repositories {
            let head = match Branches::for_review_entry(&origin, &base) {
                Ok(branches) => self.forge.branch_head(&branches, &base).await.ok(),
                Err(_) => None,
            };
            heads.push(format!(
                "{origin} {base} {}",
                head.map_or_else(|| "unavailable".into(), |head| head.to_string())
            ));
        }
        if heads.is_empty() {
            heads.push("unavailable".into());
        }
        format!("Integration head · {}", heads.join(" · "))
    }

    async fn unavailable_tell(&self, row: &TellDelivery) -> Result<(), ServiceError> {
        if row.direct.is_some()
            && row.to_project != NO_PROJECT
            && !row.request_key.starts_with("claim-")
        {
            self.storage.database().verify()?;
            self.state.lock().await.store.fallback_reply(&row.id)?;
            return Ok(());
        }
        if row.direct.is_none() && row.request_key.starts_with("assess-") {
            return self.launch_assess_planner(row).await;
        }
        let outcome = if row.direct.is_some() {
            TellDispatch::Advance(TellState::Refused)
        } else {
            TellDispatch::Defer
        };
        self.save_tell(tell_rows(row), outcome).await
    }

    fn plan_tell(
        state: &State,
        row: &TellDelivery,
        thread: &str,
    ) -> Result<PlannedTell, ServiceError> {
        let batch = state.store.tell_batch(&row.request_key)?;
        let (groups, _) = group_by_thread(
            batch
                .iter()
                .filter(|target| {
                    matches!(target.state, TellState::Pending)
                        && target.request_key == row.request_key
                })
                .map(|target| {
                    (
                        target,
                        target.direct.as_deref().or_else(|| {
                            target_planner(state, target).map(|proof| proof.identity.id.as_str())
                        }),
                    )
                }),
        );
        let members = groups.get(thread).ok_or(ServiceError::Input)?;
        let names = members
            .iter()
            .map(|target| project_name(state, &target.to_project))
            .collect::<Vec<_>>();
        let ids = members.iter().map(|target| target.id.clone()).collect();
        let prior = batch
            .iter()
            .find(|target| target.state.thread() == Some(thread))
            .map(|target| target.state.clone());
        let handle = new_reply_handle(state)?;
        let unclaimed: Vec<&str> = members
            .iter()
            .filter(|member| {
                member.direct.is_none() && claimed_thread(state, &member.to_project) != Some(thread)
            })
            .map(|member| project_name(state, &member.to_project))
            .collect();
        let gone = row
            .gone_sender
            .as_ref()
            .map(|_| project_name(state, &row.to_project));
        let text = if row.request_key.starts_with("decision-") {
            decision_notice_text(&row.text, gone)
        } else if row.request_key.starts_with("assess-")
            || row
                .request_key
                .starts_with(crate::batch::BATCH_EXCEPTION_NOTICE_PREFIX)
            || row
                .request_key
                .starts_with(nucleus_store::planning::RUNWAY_WAKEUP_PREFIX)
            || row
                .request_key
                .starts_with(nucleus_store::planning::MILESTONE_WAKEUP_PREFIX)
        {
            row.text.clone()
        } else {
            let project = project_name(state, &row.from_project);
            let from = if row.sender.is_empty() {
                project.to_owned()
            } else {
                format!("{project} ({})", row.sender)
            };
            notice_text(&from, &names, &row.text, &handle, &unclaimed, gone)
        };
        Ok(PlannedTell {
            handle,
            thread: thread.into(),
            ids,
            text,
            prior,
        })
    }

    async fn reconcile_tell(
        &self,
        row: &TellDelivery,
        attempt: &QuestionDelivery,
    ) -> Result<TellDispatch, ServiceError> {
        let observed = self.host.observe_notice(attempt).await?;
        if attempt.command.starts_with("assess-launch-")
            && matches!(observed.state, NoticeState::Queued | NoticeState::Started)
            && let Ok(payload) = serde_json::from_str::<serde_json::Value>(&attempt.payload)
            && let Some(host_project) = payload["projectId"].as_str()
        {
            let provider = payload["modelSelection"]["instanceId"]
                .as_str()
                .map(str::to_owned);
            self.claim_launched_planner(&row.to_project, host_project, &attempt.thread, provider)
                .await?;
        }
        if matches!(observed.state, NoticeState::Queued | NoticeState::Started) {
            self.record_assess_outcome(row, None).await?;
        }
        let next = match observed.state {
            NoticeState::Started => TellState::Delivered {
                at_ms: tell_clock(),
                thread: attempt.thread.clone(),
            },
            NoticeState::Undelivered => return Ok(TellDispatch::Retry),
            NoticeState::Queued => {
                if matches!(row.state, TellState::Accepted(_)) {
                    return Ok(TellDispatch::Defer);
                }
                TellState::Accepted(attempt.clone())
            }
            NoticeState::Gone if matches!(row.state, TellState::Accepted(_)) => {
                TellState::InFlight(attempt.clone())
            }
            NoticeState::Absent | NoticeState::Gone => {
                // Absence, including after restart, cannot disprove a recorded send.
                return Ok(TellDispatch::Defer);
            }
        };
        Ok(TellDispatch::Advance(next))
    }

    async fn tell_notice_allowed(
        &self,
        row: &TellDelivery,
        authorization: &NoticeAuthorization,
    ) -> Result<bool, ServiceError> {
        let target = authorization.target();
        if let Some(thread) = &row.direct {
            return Ok(target.thread == *thread);
        }
        let root = {
            let state = self.state.lock().await;
            let Some((_, repo)) = state.live_planner_route(&target.thread) else {
                return Ok(false);
            };
            if target_planner(&state, row)
                .is_none_or(|proof| !authorization.matches_planner(&proof.identity))
                || repo.host_project.as_deref() != Some(target.project_id.as_str())
                || !self
                    .host
                    .cached_project(&target.project_id)
                    .is_ok_and(|native| Path::new(&native.root) == repo.path)
            {
                return Ok(false);
            }
            repo.path.clone()
        };
        if let Some(path) = &target.worktree_path {
            return self
                .verify_linked_checkout(&row.id, root, path.into())
                .await;
        }
        Ok(true)
    }

    pub(super) async fn resolve_assess_recipient(
        &self,
        project: &str,
    ) -> Result<String, ServiceError> {
        let candidates = {
            let state = self.state.lock().await;
            let mut choices = state.planner_candidates_for(project);
            choices.sort_by_key(|thread| Some(thread.as_str()) != claimed_thread(&state, project));
            choices
        };
        for actor in candidates {
            if self.check_registered_planner(&actor).await? {
                break;
            }
        }
        let state = self.state.lock().await;
        Ok(tell_planner(&state, project, "", None).map_or_else(
            || "new planner thread".to_owned(),
            |planner| planner.identity.id.clone(),
        ))
    }

    pub(super) async fn save_tell(
        &self,
        rows: TellRows<'_>,
        transition: TellDispatch,
    ) -> Result<(), ServiceError> {
        self.storage.database().verify()?;
        self.state
            .lock()
            .await
            .store
            .settle_tells(rows, transition, tell_clock())?;
        Ok(())
    }
}

fn tell_selectors(target: &TellTarget) -> Result<Option<BTreeSet<&str>>, ServiceError> {
    let selectors = match target {
        TellTarget::Reply { .. } => None,
        TellTarget::One(project) if project.trim() == "all" => None,
        TellTarget::One(project) => Some(BTreeSet::from([project.trim()])),
        TellTarget::Projects(projects) => Some(projects.iter().map(|name| name.trim()).collect()),
    };
    if selectors
        .as_ref()
        .is_some_and(|names| names.is_empty() || names.contains(""))
    {
        return Err(ServiceError::TellInput);
    }
    Ok(selectors)
}

fn project_recipients(
    state: &State,
    projects: Vec<String>,
    actor: &str,
) -> (Vec<String>, Vec<String>) {
    projects
        .into_iter()
        .partition(|project| tell_planner(state, project, actor, None).is_some())
}

fn missing_tell_planners(
    state: &State,
    unrouted: &[String],
    sender: &str,
    checked: &mut BTreeSet<String>,
    epoch: &mut Option<u64>,
) -> BTreeSet<String> {
    if *epoch != Some(state.planner_authority_epoch) {
        checked.clear();
        *epoch = Some(state.planner_authority_epoch);
    }
    unrouted
        .iter()
        .flat_map(|id| state.planner_candidates_for(id))
        .filter(|candidate| candidate != sender && !checked.contains(candidate))
        .collect()
}

/// Delivery errors already logged by the watch loop, keyed by tell and state.
#[derive(Default)]
struct TellErrorLog {
    seen: HashMap<(String, &'static str), String>,
}

impl TellErrorLog {
    /// Record an error and report whether it is new for this tell state.
    fn record(&mut self, id: &str, state: &TellState, error: &str) -> bool {
        let key = (id.to_owned(), tell_state_name(state));
        if self.seen.get(&key).is_some_and(|seen| seen == error) {
            return false;
        }
        self.seen.insert(key, error.to_owned());
        true
    }

    fn clear(&mut self, id: &str) {
        self.seen.retain(|(seen, _), _| seen != id);
    }
}

const fn tell_state_name(state: &TellState) -> &'static str {
    match state {
        TellState::Pending => "pending",
        TellState::Refused => "refused",
        TellState::Superseded => "superseded",
        TellState::InFlight(_) => "in_flight",
        TellState::Accepted(_) => "accepted",
        TellState::Delivered { .. } => "delivered",
    }
}

pub(super) fn tell_rows(row: &TellDelivery) -> TellRows<'_> {
    row.state
        .attempt()
        .map_or(TellRows::Receipt(&row.id), |attempt| {
            TellRows::Attempt(&attempt.command)
        })
}

fn target_planner<'a>(state: &'a State, row: &TellDelivery) -> Option<&'a EnrolledPlanner> {
    tell_planner(
        state,
        &row.to_project,
        tell_sender_excluded(row),
        row.gone_sender.as_deref(),
    )
}

fn tell_sender_excluded(row: &TellDelivery) -> &str {
    // A lane notice's sender is the latest actor. Compare it with the normal
    // recipient at delivery instead of routing the notice to a fallback planner.
    if row.request_key.starts_with(WORKER_NOTICE_PREFIX)
        || row
            .request_key
            .starts_with(nucleus_store::planning::RUNWAY_WAKEUP_PREFIX)
    {
        ""
    } else {
        &row.sender
    }
}

fn claimed_thread<'a>(state: &'a State, project: &str) -> Option<&'a str> {
    state
        .settings
        .projects
        .as_ref()?
        .projects
        .get(project)?
        .planner_claim
        .as_ref()
        .map(|claim| claim.thread.as_str())
}

fn tell_planner<'a>(
    state: &'a State,
    project: &str,
    sender: &str,
    gone: Option<&str>,
) -> Option<&'a EnrolledPlanner> {
    state
        .enrolled_planners
        .values()
        .filter(|proof| {
            proof.identity.id != sender
                && Some(proof.identity.id.as_str()) != gone
                && state.live_planner_project(&proof.identity.id) == Some(project)
        })
        .max_by_key(|proof| {
            (
                claimed_thread(state, project) == Some(&proof.identity.id),
                proof.verified_at,
                proof.identity.id.as_str(),
            )
        })
}

fn group_by_thread<'a, Project>(
    routes: impl IntoIterator<Item = (Project, Option<&'a str>)>,
) -> (BTreeMap<&'a str, Vec<Project>>, Vec<Project>) {
    let mut grouped = BTreeMap::<_, Vec<_>>::new();
    let mut unrouted = Vec::new();
    for (project, thread) in routes {
        if let Some(thread) = thread {
            grouped.entry(thread).or_default().push(project);
        } else {
            unrouted.push(project);
        }
    }
    (grouped, unrouted)
}

fn project_name<'a>(state: &'a State, id: &'a str) -> &'a str {
    state
        .settings
        .projects
        .as_ref()
        .and_then(|projects| projects.projects.get(id))
        .map_or(id, |project| project.name.as_str())
}

/// A short reply handle, unique among every handle already issued.
fn new_reply_handle(state: &State) -> Result<String, ServiceError> {
    loop {
        let mut bytes = [0; 4];
        getrandom::fill(&mut bytes)
            .map_err(|_| std::io::Error::other("could not allocate a reply handle"))?;
        let handle = format!("r{}", hex::encode(bytes));
        if !state.store.tell_reply_handle_issued(&handle)? {
            return Ok(handle);
        }
    }
}

fn notice_text(
    from: &str,
    project_names: &[&str],
    text: &str,
    handle: &str,
    unclaimed: &[&str],
    gone: Option<&str>,
) -> String {
    let recipients = if project_names.len() > 1 {
        format!(" for {}", project_names.join(", "))
    } else {
        String::new()
    };
    let mut fallbacks = Vec::new();
    if let Some(project) = gone {
        fallbacks.push(format!("Fallback: the sender from {project} is gone."));
    }
    if !unclaimed.is_empty() {
        let verb = if unclaimed.len() == 1 { "has" } else { "have" };
        fallbacks.push(format!(
            "Fallback: {} {verb} no claimed planner; nucleus planner.claim to receive these, or pass it on.",
            unclaimed.join(", ")
        ));
    }
    let fallback_block = if fallbacks.is_empty() {
        String::new()
    } else {
        format!("{}\n\n", fallbacks.join("\n"))
    };
    format!(
        "From {from}{recipients}\n\n{text}\n\n{fallback_block}Reply: nucleus reply {handle} 'your message'"
    )
}

fn decision_notice_text(text: &str, gone: Option<&str>) -> String {
    match gone {
        Some(project) => {
            format!("{text}\n\nFallback delivery. The asking planner of project {project} is gone.")
        }
        None => text.to_owned(),
    }
}

fn tell_projects<'a>(
    state: &'a State,
    selectors: Option<&BTreeSet<&str>>,
) -> Result<BTreeSet<&'a str>, ServiceError> {
    let Some(selectors) = selectors else {
        return Ok(state
            .settings
            .projects
            .iter()
            .flat_map(|registry| &registry.projects)
            .filter(|(_, project)| !project.archived)
            .map(|(id, _)| id.as_str())
            .collect());
    };
    named_projects(state, selectors.iter().copied())
}

pub(super) fn named_projects<'a, 'b>(
    state: &'a State,
    selectors: impl IntoIterator<Item = &'b str>,
) -> Result<BTreeSet<&'a str>, ServiceError> {
    selectors
        .into_iter()
        .map(|name| {
            let project = state.settings.resolve_planning_project(name.trim())?;
            state.settings.require_active_project(project)?;
            Ok(project)
        })
        .collect()
}

fn tell_text(input: &str) -> Result<&str, ServiceError> {
    let text = input.trim();
    if text.is_empty() || text.encode_utf16().count() > MAX_TEXT_CHARS {
        return Err(ServiceError::TellInput);
    }
    Ok(text)
}

fn tell_clock() -> i64 {
    i64::try_from(now_ms()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use nucleus_store::TellState;

    use super::{TellErrorLog, group_by_thread, notice_text};

    #[test]
    fn a_delivery_error_logs_once_per_tell_state() {
        let mut log = TellErrorLog::default();
        assert!(log.record("tell-1", &TellState::Pending, "host down"));
        assert!(!log.record("tell-1", &TellState::Pending, "host down"));
        assert!(log.record("tell-1", &TellState::Pending, "host changed"));
        assert!(log.record("tell-2", &TellState::Pending, "host down"));
        assert!(log.record(
            "tell-1",
            &TellState::Delivered {
                at_ms: 1,
                thread: "thread".into(),
            },
            "host down"
        ));
        log.clear("tell-1");
        assert!(log.record("tell-1", &TellState::Pending, "host down"));
        assert!(!log.record("tell-2", &TellState::Pending, "host down"));
    }

    #[test]
    fn one_project_notice_names_the_sender_and_gives_the_short_reply_command() {
        assert_eq!(
            notice_text(
                "Sample Sender",
                &["Sample Alpha"],
                "Ready for review.",
                "r0123abcd",
                &[],
                None,
            ),
            "From Sample Sender\n\nReady for review.\n\nReply: nucleus reply r0123abcd 'your message'"
        );
    }

    #[test]
    fn several_project_notice_keeps_the_recipient_list_in_the_header() {
        let text = notice_text(
            "Sample Sender",
            &["Sample Alpha", "Sample Beta"],
            "Shared update.",
            "r0123abcd",
            &[],
            None,
        );
        assert!(text.starts_with("From Sample Sender for Sample Alpha, Sample Beta\n\n"));
        assert!(!text.contains("Fallback"));
    }

    #[test]
    fn unclaimed_fallback_is_one_line_for_each_state() {
        let one = notice_text(
            "Sample Sender",
            &["Sample Alpha"],
            "Hi",
            "r0123abcd",
            &["Sample Alpha"],
            None,
        );
        assert!(one.contains(
            "\n\nFallback: Sample Alpha has no claimed planner; nucleus planner.claim to receive these, or pass it on.\n\nReply: "
        ));
        let several = notice_text(
            "Sample Sender",
            &["Sample Alpha", "Sample Beta"],
            "Hi",
            "r0123abcd",
            &["Sample Alpha", "Sample Beta"],
            None,
        );
        assert!(several.contains("Fallback: Sample Alpha, Sample Beta have no claimed planner;"));
    }

    #[test]
    fn gone_sender_fallback_names_the_senders_project() {
        let text = notice_text(
            "Sample Sender",
            &["Sample Alpha"],
            "Hi",
            "r0123abcd",
            &[],
            Some("Sample Beta"),
        );
        assert!(text.contains(
            "\n\nFallback: the sender from Sample Beta is gone.\n\nReply: nucleus reply r0123abcd 'your message'"
        ));
    }

    #[test]
    fn both_fallbacks_stack_before_the_reply_line_and_no_notice_says_information_only() {
        let text = notice_text(
            "Sample Sender",
            &["Sample Alpha"],
            "Hi",
            "r0123abcd",
            &["Sample Alpha"],
            Some("Sample Beta"),
        );
        assert!(text.contains(
            "Fallback: the sender from Sample Beta is gone.\nFallback: Sample Alpha has no claimed planner;"
        ));
        assert!(text.ends_with("pass it on.\n\nReply: nucleus reply r0123abcd 'your message'"));
        assert!(!text.contains("Information only"));
        assert!(!text.contains("Nucleus message from project"));
    }

    #[test]
    fn project_tell_groups_several_projects_by_exact_recipient_thread() {
        let (groups, unrouted) = group_by_thread([
            ("Sample Alpha", Some("same-thread")),
            ("Sample Beta", Some("same-thread")),
            ("Sample Gamma", Some("same-thread")),
            ("Other", Some("other-thread")),
            ("Unbound", None),
        ]);
        assert_eq!(unrouted, ["Unbound"]);
        assert_eq!(groups.len(), 2);
        let notices: Vec<_> = groups
            .into_iter()
            .map(|(thread, names)| {
                (
                    thread,
                    notice_text("sender", &names, "One update", "r0123abcd", &[], None),
                )
            })
            .collect();
        assert_eq!(notices[1].0, "same-thread");
        assert!(
            notices[1]
                .1
                .contains("for Sample Alpha, Sample Beta, Sample Gamma")
        );
        assert_eq!(notices[1].1.matches("One update").count(), 1);
    }
}
