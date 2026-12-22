use std::fmt::Write as _;

use nucleus_core::{
    AuthorDeclaration, Authority, Entry, Head, Identity, PullRequest, Task, WaitReason,
    profiles::{BriefPolicy, Complexity, UsageLevel},
};
use nucleus_forge::Branches;
use nucleus_store::{
    Projects, StorageError, Store, StoreError, TaskAdmissionFacts, TaskRow, TellSubmission,
    planning::{
        Decision, DecisionAnswerInput, DecisionAnswerOrigin, DecisionInput, DecisionKind, Item,
        ItemAssessment, ItemContent, ItemKind, ItemSource, ItemState, ItemWithTimes,
        PromotionCheck, USAGE_APPROVE, UsagePermission, WriteAt, valid_key,
    },
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::diagnostics::StateGuard;
use crate::enrollment::{PlanningRepository, host_project_title};
use crate::{
    ControllerScope, Service, ServiceError, State, check_brief_size, event, now_ms,
    profiles::usage, schedule::Priority,
};

mod runway;
mod writes;
pub(crate) use runway::{LaneWrite, RunwayAction};
pub(crate) use writes::ItemEditInput;

fn is_mcp_authority(caller: &Authority) -> bool {
    matches!(
        caller,
        Authority::Planner { actor } if crate::web::mcp_tokens::is_mcp_actor(actor)
    )
}

fn admission_wait(blocked: bool, permission: bool) -> Option<WaitReason> {
    if blocked {
        Some(WaitReason::Prerequisite)
    } else {
        permission.then_some(WaitReason::UsagePermission)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskAdmission {
    pub id: Option<String>,
    pub reference: Option<String>,
    pub repository: Option<String>,
    pub lane: Option<String>,
    pub brief: String,
    pub review: Option<PullRequest>,
    #[serde(rename = "authorDeclaration")]
    pub author_declaration: Option<AuthorDeclaration>,
    #[serde(rename = "planningCommit")]
    pub planning_commit: Option<Head>,
    pub manifest: Option<nucleus_core::batch::Manifest>,
}

const REPORT_ONLY_ADMISSION_WARNING: &str = "this brief reads as report-only but queue.reportOnly is unset; it will run as implementation work";

/// Warn when brief prose signals report-only intent without routing it as report-only.
pub(crate) fn report_only_admission_warning(brief: &str) -> Option<&'static str> {
    let policy = BriefPolicy::parse(brief).ok()?;
    if policy.report_only.is_some() || policy.report_lane.is_some() {
        return None;
    }

    let body = brief_body(brief).to_ascii_lowercase();
    ["read-only", "report-only", "no pr"]
        .iter()
        .any(|phrase| body.contains(phrase))
        .then_some(REPORT_ONLY_ADMISSION_WARNING)
}

fn brief_body(brief: &str) -> &str {
    let mut lines = brief.split_inclusive('\n');
    let Some(opening) = lines.next() else {
        return brief;
    };
    if opening.trim_end_matches(['\r', '\n']) != "---" {
        return brief;
    }

    let mut body_start = opening.len();
    for line in lines {
        body_start += line.len();
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return &brief[body_start..];
        }
    }
    brief
}

enum AdmissionSource<'a> {
    Direct {
        lane: Option<&'a str>,
    },
    Item {
        source: &'a ItemSource,
        item: &'a Item,
        /// The item version the caller saw, checked inside the admission transaction.
        version: Option<i64>,
        /// Save the task brief as the item's body with the promotion (a lead's
        /// new level or injected title).
        rewrite: bool,
        /// The lane the promoted task joins at its current phase.
        runway: Option<&'a str>,
    },
}

pub(super) enum DecisionAnswerSource<'a> {
    Operator(&'a Authority),
    Relayed { thread: &'a str, quote: String },
    Instructed { thread: &'a str },
}

impl AdmissionSource<'_> {
    fn admit(
        self,
        store: &mut Store,
        task: &Task,
        caller: &Authority,
        facts: TaskAdmissionFacts<'_>,
    ) -> Result<i64, StoreError> {
        let mut admitted = event("admitted");
        match self {
            Self::Direct { .. } => {
                admitted.detail = stamp(caller).actor.into();
                store.create_with_facts(task, &admitted, facts)
            }
            Self::Item {
                source,
                item,
                version,
                rewrite,
                ..
            } => {
                admitted.detail = serde_json::to_string(source)?;
                let check = PromotionCheck {
                    body: &item.content.body,
                    version,
                    source_body: rewrite.then_some(task.brief().text.as_str()),
                };
                store
                    .promote_planning_item(source, check, task, &admitted, stamp(caller), facts)
                    .map(|(_, number)| number)
            }
        }
    }
}

/// A board or planner promotion: the destination, a complexity, and the version seen.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ItemPromotion<'a> {
    pub repository: Option<&'a str>,
    pub complexity: Option<Complexity>,
    pub version: Option<i64>,
    /// A lane to join at its current runway phase, named by the planner.
    pub lane: Option<&'a str>,
}

struct Admission<'a> {
    project: Option<&'a str>,
    repository: Option<&'a str>,
    route: PlanningRepository,
    binding_revision: Option<String>,
    identity: Identity,
    brief: String,
    review: Option<PullRequest>,
    author_declaration: Option<AuthorDeclaration>,
    planning_commit: Option<Head>,
    policy: BriefPolicy,
    batch: Option<nucleus_store::batch::Admission>,
    lane: Option<String>,
    source: AdmissionSource<'a>,
    caller: &'a Authority,
    scope: &'a ControllerScope,
}

impl State {
    pub(super) fn has_open_usage_decision(&self, task: &Task) -> Result<bool, ServiceError> {
        Ok(usage(self) == UsageLevel::Low
            && self
                .store
                .usage_permission(&task.identity().id)?
                .is_some_and(|decision| !decision.withdrawn && decision.answer.is_none()))
    }
}

impl Service {
    /// The state for changing an active project's planning records.
    pub(crate) async fn planning_state_in_scope(
        &self,
        selector: Option<&str>,
        scope: &ControllerScope,
    ) -> Result<(StateGuard<'_>, String), ServiceError> {
        let (state, project) = self.planning_read_in_scope(selector, scope).await?;
        state.settings.require_active_project(&project)?;
        Ok((state, project))
    }

    /// File an open papercut in the task's own active project using an
    /// authenticated worker or reviewer run ticket. Retries with the same run,
    /// title and body return the existing item.
    pub(crate) async fn add_run_papercut(
        &self,
        task: &str,
        instance: &str,
        credential: &[u8; 32],
        title: String,
        body: String,
    ) -> Result<(Item, String, bool), ServiceError> {
        self.storage.database().verify()?;
        let mut state = self.state.lock().await;
        let row = self.lookup(&state, task)?;
        let run = row.task.authenticate_run(instance, credential)?;
        let role = run.launch().role;
        let reference = row.reference().into_owned();
        let actor = if run.launch().thread.trim().is_empty() {
            format!("{reference} {}", crate::web::planning::role_label(role))
        } else {
            run.launch().thread.clone()
        };
        let identity = row.task.identity();
        let (project, _, _) = state
            .settings
            .project_for_task(identity)
            .ok_or(ServiceError::Project)?;
        let project = project.to_owned();
        let digest = Sha256::digest(
            serde_json::to_vec(&(instance, &title, &body))
                .map_err(nucleus_store::StoreError::from)?,
        );
        let request_key = hex::encode(digest);
        let content = ItemContent {
            title,
            body,
            lanes: Vec::new(),
        };
        let (item, replayed) =
            if let Some(existing) = state.store.run_papercut_replay(&request_key)? {
                (existing, true)
            } else {
                state.settings.require_active_project(&project)?;
                let (item, replayed) = state.store.add_run_papercut(
                    &project,
                    new_id("i")?,
                    content,
                    &reference,
                    role,
                    &request_key,
                    WriteAt {
                        actor: &actor,
                        at_ms: now_ms(),
                    },
                )?;
                if !replayed {
                    self.lane_changed();
                }
                (item, replayed)
            };
        let author_label = crate::web::planning::item_author_label_for(
            self,
            state.settings.projects.as_ref(),
            &project,
            &item,
        );
        Ok((item, author_label, replayed))
    }

    /// The state for reading a project's planning records, archived or not.
    pub(crate) async fn planning_read_in_scope(
        &self,
        selector: Option<&str>,
        scope: &ControllerScope,
    ) -> Result<(StateGuard<'_>, String), ServiceError> {
        self.storage.database().verify()?;
        let state = self.state.lock().await;
        if scope
            .actor()
            .is_some_and(|actor| !state.verified_controller(actor))
        {
            return Err(ServiceError::PlannerAuthorityRefused);
        }
        let project = state.selected_project(scope, selector)?.to_owned();
        Ok((state, project))
    }

    async fn admission_route(
        &self,
        scope: &ControllerScope,
        project: Option<&str>,
        repository: Option<&str>,
        caller: &Authority,
    ) -> Result<(StateGuard<'_>, PlanningRepository, Option<String>), ServiceError> {
        let _projects = self.project_writes.read().await;
        let state = self.state.lock().await;
        let route =
            self.planning_repository(&state, scope, project, repository, is_mcp_authority(caller))?;
        let registered = state
            .settings
            .repository(&route.project_id, &route.repository)?;
        let binding_revision = if registered.host_project.is_none() && route.host_project.is_some()
        {
            let before = self.settings.read::<Projects>()?;
            if state.settings.projects.as_ref() != Some(&before.value) {
                return Err(StorageError::SettingsConflict.into());
            }
            Some(before.revision)
        } else {
            None
        };
        Ok((state, route, binding_revision))
    }

    pub(crate) async fn add_planned_task(
        &self,
        project: Option<&str>,
        input: TaskAdmission,
        caller: &Authority,
        scope: &ControllerScope,
    ) -> Result<TaskRow, ServiceError> {
        let policy = check_brief(&input.brief)?;
        if input.manifest.is_none() && policy.batch.is_some() {
            return Err(ServiceError::ReportInput(
                "queue.batch requires a manifest".into(),
            ));
        }
        if input.manifest.is_some()
            && (policy.report_only == Some(true)
                || input.review.is_some()
                || input.planning_commit.is_some())
        {
            return Err(ServiceError::ReportInput(
                "a manifest cannot be combined with report-only or review entry".into(),
            ));
        }
        let batch = input
            .manifest
            .map(|manifest| {
                let config = policy.batch.clone().unwrap_or_default();
                let assignment = manifest
                    .partition(config.shards)
                    .map_err(|error| ServiceError::ReportInput(error.to_string()))?;
                Ok::<_, ServiceError>(nucleus_store::batch::Admission {
                    policy: config,
                    manifest,
                    assignment,
                })
            })
            .transpose()?;
        self.storage.database().verify()?;
        let (state, route, binding_revision) = self
            .admission_route(scope, project, input.repository.as_deref(), caller)
            .await?;
        let id = match input.id {
            Some(id) => id,
            None => new_id("t")?,
        };
        let reference = input.reference.unwrap_or_else(|| id.clone());
        let mut identity =
            admission_identity(id, reference, input.review.as_ref(), caller, &route)?;
        let lane = delivery_lane(&policy, &[])?;
        if policy.report_only == Some(true) && input.review.is_some() {
            return Err(ServiceError::ReportInput(
                "a report-only task cannot enter through a pull request".into(),
            ));
        }
        if policy.report_only == Some(true) && (lane.is_some() || !policy.baselines().is_empty()) {
            require_report_lanes(&state, &route, &policy, &[], lane.as_deref())?;
        }
        if lane.is_none() && input.planning_commit.is_some() {
            return Err(ServiceError::ReportInput(
                "planningCommit requires a lane-backed report-only task".into(),
            ));
        }
        drop(state);
        if let Some(pr) = &input.review {
            identity.base = self
                .review_entry_base(&identity.repository, &pr.url)
                .await?;
        }
        let (_, row) = self
            .publish_admission(Admission {
                project,
                repository: input.repository.as_deref(),
                route,
                binding_revision,
                identity,
                brief: input.brief,
                review: input.review,
                author_declaration: input.author_declaration.map(|mut declaration| {
                    if let Authority::Planner { actor } = caller {
                        declaration.attested_by = format!("planner {actor}");
                    }
                    declaration
                }),
                planning_commit: input.planning_commit,
                policy,
                batch,
                lane,
                source: AdmissionSource::Direct {
                    lane: input.lane.as_deref(),
                },
                caller,
                scope,
            })
            .await?;
        Ok(row)
    }

    pub(crate) async fn assess_planning_item(
        &self,
        project: Option<&str>,
        id: &str,
        version: Option<i64>,
        caller: &Authority,
        scope: &ControllerScope,
    ) -> Result<ItemWithTimes, ServiceError> {
        let project = {
            let (state, project) = self.planning_state_in_scope(project, scope).await?;
            let item = state
                .store
                .item(&project, id)?
                .ok_or(StoreError::PlanningMissing)?;
            if !matches!(item.state, ItemState::Open | ItemState::Parked { .. }) {
                return Err(StoreError::PlanningConflict.into());
            }
            project
        };
        let recipient = self.resolve_assess_recipient(&project).await?;
        let mut state = self.state.lock().await;
        let item = state
            .store
            .item(&project, id)?
            .ok_or(StoreError::PlanningMissing)?;
        if !matches!(item.state, ItemState::Open | ItemState::Parked { .. }) {
            return Err(StoreError::PlanningConflict.into());
        }
        let project_name = state
            .settings
            .projects
            .as_ref()
            .and_then(|all| all.projects.get(&project))
            .map_or(project.as_str(), |p| p.name.as_str());
        let text = assess_item_text(&project, project_name, &item);
        let stamp = stamp(caller);
        let key = new_id("assess")?;
        let tell_id = new_id("tell")?;
        let recorded_at = i64::try_from(stamp.at_ms).unwrap_or(i64::MAX);
        let submission = TellSubmission {
            key: &key,
            sender: "Nucleus",
            direct: None,
            reply_to: None,
            from_project: &project,
            text: &text,
            recorded_at,
            no_live_planners: &[],
        };
        let saved = state.store.assess_item(
            &project,
            id,
            ItemAssessment {
                version,
                recipient: &recipient,
                stamp,
                tell: &submission,
                tell_id: &tell_id,
            },
        )?;
        self.planning_changes.send_replace(());
        self.tell_wake.notify_one();
        Ok(saved)
    }

    pub(crate) async fn promote_planning_item(
        &self,
        project: Option<&str>,
        id: &str,
        request: ItemPromotion<'_>,
        caller: &Authority,
        scope: &ControllerScope,
    ) -> Result<(bool, TaskRow), ServiceError> {
        self.storage.database().verify()?;
        if let Some(actor) = scope.actor() {
            self.ensure_enrolled(actor).await?;
        }
        self.try_promote_planning_item(project, id, request, caller, scope)
            .await
    }

    async fn try_promote_planning_item(
        &self,
        project: Option<&str>,
        id: &str,
        request: ItemPromotion<'_>,
        caller: &Authority,
        scope: &ControllerScope,
    ) -> Result<(bool, TaskRow), ServiceError> {
        let ItemPromotion {
            repository,
            complexity,
            version,
            lane: runway,
        } = request;
        let (state, route, binding_revision) = self
            .admission_route(scope, project, repository, caller)
            .await?;
        let item = state
            .store
            .item(&route.project_id, id)?
            .ok_or(StoreError::PlanningMissing)?;
        let source = ItemSource {
            project_id: route.project_id.clone(),
            item_id: id.into(),
        };
        if let Some(row) = self.promotion_state(&state, &source, &item)? {
            return Ok((false, row));
        }
        // Only a lead's chosen complexity updates its body upon admission.
        let declared = (item.kind == ItemKind::Lead)
            .then(|| BriefPolicy::parse(&item.content.body))
            .and_then(Result::ok)
            .and_then(|policy| policy.complexity);
        let rewrite = item.kind == ItemKind::Lead
            && complexity.is_some_and(|complexity| declared != Some(complexity));
        let (brief, title_injected) = promotion_brief(&item, complexity, rewrite)?;
        let save_source = rewrite || title_injected;
        let policy = check_brief(&brief)?;
        if policy.batch.is_some() {
            return Err(ServiceError::ReportInput(
                "queue.batch requires a manifest".into(),
            ));
        }
        let task_id = new_id("t")?;
        let identity = admission_identity(task_id.clone(), task_id, None, caller, &route)?;
        let attached = &item.content.lanes;
        let lane = delivery_lane(&policy, attached)?;
        if policy.report_only == Some(true) && (lane.is_some() || !policy.baselines().is_empty()) {
            require_report_lanes(&state, &route, &policy, attached, lane.as_deref())?;
        }
        drop(state);
        self.publish_admission(Admission {
            project,
            repository,
            route,
            binding_revision,
            identity,
            brief,
            review: None,
            author_declaration: None,
            planning_commit: None,
            policy,
            batch: None,
            lane,
            source: AdmissionSource::Item {
                source: &source,
                item: &item,
                version,
                rewrite: save_source,
                runway,
            },
            caller,
            scope,
        })
        .await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "keep admission checks and transaction together"
    )]
    async fn publish_admission(
        &self,
        admission: Admission<'_>,
    ) -> Result<(bool, TaskRow), ServiceError> {
        let Admission {
            project,
            repository,
            route,
            binding_revision,
            identity,
            brief,
            review,
            author_declaration,
            planning_commit,
            policy,
            batch,
            lane,
            source,
            caller,
            scope,
        } = admission;
        let task = if policy.report_only == Some(true) {
            let destination = if let Some(lane) = &lane {
                let pin_mode = planning_commit.as_ref().map_or(
                    crate::report_only::ReportBasePin::CurrentTip,
                    crate::report_only::ReportBasePin::RequireTip,
                );
                let head = self
                    .capture_report_base(&identity, &route, pin_mode)
                    .await?;
                Some((lane.clone(), head))
            } else {
                None
            };
            Task::new_report_only(identity, brief, route.project_id.clone(), destination)
        } else {
            admitted_code_task(identity, brief, review, &policy, caller)?
        };
        let mut task = self.attest_review_entry(task, author_declaration).await?;
        let affected_tests = self.affected_tests(&task, route.checkout.clone()).await;
        if scope.actor().is_some() {
            self.verify_registered_checkout(task.identity(), &route.checkout, &route.base)
                .await
                .map_err(|error| match error {
                    ServiceError::Project => ServiceError::AdmissionGitCheckout {
                        repository: route.repository.clone(),
                        base: route.base.clone(),
                    },
                    other => other,
                })?;
        }
        // Re-resolve after external proof, including the exact T3 project ID.
        // A concurrent promotion can return its task before attempting to save the binding.
        let _projects = self.project_writes.write().await;
        let mut state = self.state.lock().await;
        let mcp = is_mcp_authority(caller);
        if self.planning_repository(&state, scope, project, repository, mcp)? != route {
            return Err(StorageError::SettingsConflict.into());
        }
        let (attached, runway_lane) = match &source {
            AdmissionSource::Direct { lane } => {
                (&[][..], lane.map(|key| (route.project_id.as_str(), key)))
            }
            AdmissionSource::Item {
                source,
                item,
                runway,
                ..
            } => {
                if let Some(key) = runway
                    && (!valid_key(key) || state.store.lane(&route.project_id, key)?.is_none())
                {
                    return Err(ServiceError::ReportInput(format!(
                        "lane {key} is not in the task's project"
                    )));
                }
                let current = state.store.item(&source.project_id, &source.item_id)?;
                if current.as_ref() != Some(item) {
                    let current = current.ok_or(StoreError::PlanningConflict)?;
                    return Ok((
                        false,
                        self.promotion_state(&state, source, &current)?
                            .ok_or(StoreError::PlanningConflict)?,
                    ));
                }
                (
                    item.content.lanes.as_slice(),
                    runway.map(|key| (route.project_id.as_str(), key)),
                )
            }
        };
        let delivery = lane.as_deref();
        check_brief_routes(&state, &mut task, &route, &policy, attached, delivery)?;
        let permission = usage_permission(&state, &route.project_id, &policy);
        let requested_permission = permission.is_some();
        let (prerequisites, blocked) =
            self.resolve_dependencies(&state, task.identity(), &policy.depends_on, scope)?;
        let facts = TaskAdmissionFacts {
            prerequisites: &prerequisites,
            usage_permission: permission,
            affected_tests,
            batch: batch.as_ref(),
            runway_lane,
        };
        if let Some(revision) = binding_revision {
            self.bind_admission_checkout(&mut state, &route, &revision, caller)?;
            if self.planning_repository(&state, scope, project, repository, mcp)? != route {
                return Err(StorageError::SettingsConflict.into());
            }
        }
        let admitted = source.admit(&mut state.store, &task, caller, facts);
        if matches!(&admitted, Err(StoreError::RunwayGate { .. })) {
            self.planning_changes.send_replace(());
        }
        let number = admitted?;
        let wait = admission_wait(blocked, requested_permission);
        state.apply_task_wait(&task, wait, true);
        let executions = state.store.batch_execution_ids(&task.identity().id)?;
        if !executions.is_empty() {
            self.wake_batch_executions(&mut state, &executions)?;
        } else if wait.is_none()
            && task.first_launch()
            && !state.store.is_batch(&task.identity().id)?
        {
            state.enqueue_capacity(&task)?;
        }
        if requested_permission {
            self.decision_changed();
        }
        self.wake_task(&mut state, &task.identity().id, 1, Priority::Wake);
        Ok((
            true,
            TaskRow {
                task,
                version: 1,
                number: Some(number),
            },
        ))
    }

    fn bind_admission_checkout(
        &self,
        state: &mut State,
        route: &PlanningRepository,
        revision: &str,
        caller: &Authority,
    ) -> Result<(), ServiceError> {
        let Some(host_project) = route.host_project.as_deref() else {
            return Ok(());
        };
        let native = self.host.cached_project(host_project)?;
        self.publish_projects(
            state,
            revision,
            stamp(caller).actor,
            "Verified T3 checkout at admission",
            |registry| {
                let repo = registry
                    .projects
                    .get_mut(&route.project_id)
                    .filter(|project| !project.archived)
                    .and_then(|project| {
                        project.repositories.iter_mut().find(|repo| {
                            repo.origin == route.repository && repo.host_project.is_none()
                        })
                    })
                    .ok_or(StorageError::SettingsConflict)?;
                repo.host_project = Some(host_project.to_owned());
                repo.host_project_title = host_project_title(native.title);
                Ok(())
            },
        )?;
        Ok(())
    }

    async fn review_entry_base(&self, repository: &str, url: &str) -> Result<String, ServiceError> {
        self.check_forge_ready().map_err(ServiceError::ReviewBase)?;
        crate::pass::capture_forge(self, self.forge.review_entry_base(repository, url).await)
            .map_err(ServiceError::ReviewBase)
    }

    async fn attest_review_entry(
        &self,
        task: Task,
        declaration: Option<AuthorDeclaration>,
    ) -> Result<Task, ServiceError> {
        let Some(declaration) = declaration else {
            return Ok(task);
        };
        let task = task.with_author_declaration(declaration).ok_or(
            ServiceError::AuthorDeclaration("authorDeclaration requires a review entry, concrete models, and attestation provenance"),
        )?;
        let pr = task.pull_request().ok_or(ServiceError::Input)?;
        let author = task.review_author().ok_or(ServiceError::Input)?;
        let identity = task.identity();
        let target =
            Branches::for_review_entry(&identity.repository, &identity.base)?.target(&pr.url)?;
        self.check_forge_ready()?;
        if !self
            .forge
            .review_entry_author(&target, &pr.head)
            .await?
            .is_some_and(|login| login.eq_ignore_ascii_case(author.github_author.trim()))
        {
            return Err(ServiceError::AuthorDeclaration(
                "the declared author and head must match the open GitHub pull request",
            ));
        }
        Ok(task)
    }

    pub(super) async fn declare_author_models(
        &self,
        id: &str,
        models: Vec<String>,
        relayed: Option<String>,
        authority: &Authority,
        session: Option<&crate::acp::WriteAccess>,
        scope: &ControllerScope,
    ) -> Result<TaskRow, ServiceError> {
        if !AuthorDeclaration::models_valid(&models) {
            return Err(ServiceError::AuthorDeclaration(
                "declare-author-models requires 1 to 16 concrete provider/model entries",
            ));
        }
        let (attested_by, relay) = match (authority, relayed) {
            (Authority::Operator { actor }, None) => {
                let attested = if actor.trim().is_empty() {
                    "operator".into()
                } else {
                    actor.clone()
                };
                (attested, None)
            }
            (Authority::Planner { actor }, None) if scope.actor() == Some(actor) => {
                (format!("planner {actor}"), None)
            }
            (Authority::Planner { actor }, Some(quote)) if scope.actor() == Some(actor) => {
                if quote.trim().is_empty() || quote.encode_utf16().count() > 48_000 {
                    return Err(ServiceError::Input);
                }
                let author = format!("operator, relayed by planner {actor} from chat");
                (author.clone(), Some((author, quote)))
            }
            _ => return Err(ServiceError::PlannerAuthorityRefused),
        };
        let _fence = self.command_fence(id, session.is_some()).await?;
        self.storage.database().verify()?;
        let row = {
            let state = self.state.lock().await;
            state.command_authority(authority)?;
            self.command_row(&state, id, scope, session)?
        };
        if !row.task.can_declare_author_models() {
            return Err(ServiceError::AuthorDeclaration(
                "authorDeclaration requires an unlaunched review entry without a declaration",
            ));
        }
        let pr = row.task.pull_request().ok_or(ServiceError::Input)?;
        let identity = row.task.identity();
        let target =
            Branches::for_review_entry(&identity.repository, &identity.base)?.target(&pr.url)?;
        self.check_forge_ready()?;
        let github_author = self
            .forge
            .review_entry_author(&target, &pr.head)
            .await?
            .ok_or(ServiceError::AuthorDeclaration(
                "the declared head must match an open GitHub pull request with an author",
            ))?;
        let declaration = AuthorDeclaration {
            models,
            github_author,
            authoring_system: "declared".into(),
            attested_by,
            provenance: format!("Declared for {} at {}", pr.url, pr.head),
        };
        let mut updated = row
            .task
            .clone()
            .with_author_declaration(declaration)
            .ok_or(ServiceError::AuthorDeclaration(
                "authorDeclaration requires a review entry, concrete models, and attestation provenance",
            ))?;
        let mut audit = event("author_models_declared");
        if let Some((author, quote)) = relay {
            audit.detail = serde_json::json!({"author": author, "relayed": quote}).to_string();
            updated.record_author_relay(author, quote);
        }
        let mut state = self.state.lock().await;
        let version = self.commit(&mut state, &row, &updated, &audit, None)?;
        Ok(TaskRow {
            task: updated,
            version,
            number: row.number,
        })
    }

    fn promotion_state(
        &self,
        state: &State,
        source: &ItemSource,
        item: &Item,
    ) -> Result<Option<TaskRow>, ServiceError> {
        match (&item.state, state.store.source_task(source)?) {
            (ItemState::Promoted { task_id }, Some(link)) if *task_id == link => {
                Ok(Some(self.lookup(state, task_id)?))
            }
            (ItemState::Open | ItemState::Parked { .. }, None) => Ok(None),
            _ => Err(StoreError::PlanningConflict.into()),
        }
    }

    /// Read the same project decisions used by the operator Inbox.
    ///
    /// # Errors
    /// Returns an error if the project is unknown or its records cannot be read.
    pub async fn decisions(
        &self,
        project: &str,
        pending: bool,
    ) -> Result<Vec<Decision>, ServiceError> {
        let (state, project) = self
            .planning_state_in_scope(Some(project), &ControllerScope::default())
            .await?;
        Ok(state.store.decisions(&project, pending)?)
    }

    /// Record an operator question attributed to the caller's binding.
    ///
    /// # Errors
    /// Returns an error for invalid input, unknown project, or database failure.
    pub async fn add_decision(
        &self,
        project: &str,
        input: DecisionInput,
        caller: &Authority,
    ) -> Result<Decision, ServiceError> {
        self.add_decision_in_scope(Some(project), input, caller, &ControllerScope::default())
            .await
    }

    pub(crate) async fn add_decision_in_scope(
        &self,
        project: Option<&str>,
        input: DecisionInput,
        caller: &Authority,
        scope: &ControllerScope,
    ) -> Result<Decision, ServiceError> {
        let (mut state, project) = self.planning_state_in_scope(project, scope).await?;
        let decision = state
            .store
            .add_decision(&project, new_id("d")?, input, stamp(caller))?;
        self.decision_changed();
        Ok(decision)
    }

    /// Record an operator's answer for consumption on the ordinary answer path.
    ///
    /// # Errors
    /// Returns an error if the caller is not the operator, the decision is obsolete,
    /// the option is unknown, or the write fails.
    pub async fn answer_decision(
        &self,
        project: &str,
        id: &str,
        input: DecisionAnswerInput,
        caller: &Authority,
    ) -> Result<Decision, ServiceError> {
        let (mut state, project) = self
            .planning_state_in_scope(Some(project), &ControllerScope::default())
            .await?;
        if !matches!(caller, Authority::Operator { .. }) {
            return Err(ServiceError::DecisionOperator);
        }
        self.record_decision_answer(
            &mut state,
            &project,
            id,
            input,
            DecisionAnswerSource::Operator(caller),
        )
    }

    pub(crate) async fn relay_decision_answer(
        &self,
        project: &str,
        id: &str,
        input: DecisionAnswerInput,
        quote: String,
        scope: &ControllerScope,
    ) -> Result<Decision, ServiceError> {
        let thread = scope.actor().ok_or(ServiceError::DecisionOperator)?;
        let (mut state, project) = self.planning_state_in_scope(Some(project), scope).await?;
        self.record_decision_answer(
            &mut state,
            &project,
            id,
            input,
            DecisionAnswerSource::Relayed { thread, quote },
        )
    }

    pub(super) fn record_decision_answer(
        &self,
        state: &mut State,
        project: &str,
        id: &str,
        input: DecisionAnswerInput,
        source: DecisionAnswerSource<'_>,
    ) -> Result<Decision, ServiceError> {
        let prior = state.store.decision(project, id)?;
        let asking_thread = prior
            .as_ref()
            .map(|decision| self.decision_asking_thread(state, decision))
            .transpose()?
            .flatten();
        let relay_author;
        let (stamp, origin, recording_thread) = match source {
            DecisionAnswerSource::Operator(caller) => {
                (stamp(caller), DecisionAnswerOrigin::Direct, None)
            }
            DecisionAnswerSource::Relayed { thread, quote }
                if asking_thread.as_deref() == Some(thread) =>
            {
                relay_author = format!("operator, relayed by planner {thread} from chat");
                (
                    WriteAt {
                        actor: &relay_author,
                        at_ms: now_ms(),
                    },
                    DecisionAnswerOrigin::Relayed(quote),
                    Some(thread),
                )
            }
            DecisionAnswerSource::Relayed { .. } => return Err(ServiceError::DecisionOperator),
            DecisionAnswerSource::Instructed { thread } => (
                WriteAt {
                    actor: thread,
                    at_ms: now_ms(),
                },
                DecisionAnswerOrigin::Instructed,
                Some(thread),
            ),
        };
        if let Some(decision) = &prior {
            self.require_current_usage_permission(state, decision)?;
        }
        let notice = if let Some(decision) = &prior
            && let Some(thread) =
                asking_thread.filter(|thread| Some(thread.as_str()) != recording_thread)
        {
            let mut text = decision_answer_text(decision, &input, stamp.at_ms);
            if matches!(origin, DecisionAnswerOrigin::Instructed) {
                let _ = write!(
                    text,
                    "\nRecorded by planner {} on the operator's instruction.",
                    stamp.actor
                );
            }
            let key = new_id("decision")?;
            let tell_id = new_id("tell")?;
            let recorded_at = i64::try_from(stamp.at_ms).unwrap_or(i64::MAX);
            Some((thread, text, key, tell_id, recorded_at))
        } else {
            None
        };
        let (decision, queued) = {
            let from_project = prior
                .as_ref()
                .map_or(project, |decision| decision.project_id.as_str());
            let submission =
                notice
                    .as_ref()
                    .map(|(thread, text, key, _, recorded_at)| TellSubmission {
                        key,
                        sender: "Nucleus",
                        direct: Some(thread),
                        reply_to: None,
                        from_project,
                        text,
                        recorded_at: *recorded_at,
                        no_live_planners: &[],
                    });
            state.store.answer_decision_with_notice(
                project,
                id,
                input,
                stamp,
                origin,
                submission.as_ref().zip(
                    notice
                        .as_ref()
                        .map(|(_, _, _, tell_id, _)| tell_id.as_str()),
                ),
            )?
        };
        if let Some(target) = &decision.task {
            state.schedule.wake(
                &target.task_id,
                tokio::time::Instant::now(),
                Priority::Decision,
            );
            self.wake.notify_one();
        }
        if queued {
            self.tell_wake.notify_one();
        }
        self.decision_changed();
        Ok(decision)
    }

    fn require_current_usage_permission(
        &self,
        state: &mut State,
        decision: &Decision,
    ) -> Result<(), ServiceError> {
        if let Some(target) = decision.task.as_ref()
            && target.kind == DecisionKind::UsagePermission
        {
            let row = self.lookup(state, &target.task_id)?;
            if self
                .reconcile_usage_permission(state, &row.task, decision.clone())?
                .is_none()
            {
                return Err(StoreError::PlanningConflict.into());
            }
        }
        Ok(())
    }

    fn decision_asking_thread(
        &self,
        state: &State,
        decision: &Decision,
    ) -> Result<Option<String>, ServiceError> {
        if let Some(target) = &decision.task {
            return Ok(self
                .lookup(state, &target.task_id)?
                .task
                .identity()
                .origin_thread
                .clone()
                .filter(|origin| !crate::web::mcp_tokens::is_mcp_actor(origin)));
        }
        if decision.author == "Nucleus"
            || decision.author == "operator"
            || decision.author == "fixture-operator"
            || decision.author.starts_with("operator via ")
            || crate::web::mcp_tokens::is_mcp_actor(&decision.author)
        {
            return Ok(None);
        }
        Ok(Some(decision.author.clone()))
    }

    pub(super) fn usage_permission_wait(
        &self,
        state: &mut State,
        row: &TaskRow,
    ) -> Result<Option<WaitReason>, ServiceError> {
        let id = &row.task.identity().id;
        let Some(decision) = state
            .store
            .usage_permission(id)?
            .filter(|decision| !decision.withdrawn)
        else {
            return Ok(None);
        };
        if self.lookup(state, id)?.version != row.version {
            return Err(StoreError::StaleTask.into());
        }
        self.reconcile_usage_permission(state, &row.task, decision)
    }

    fn reconcile_usage_permission(
        &self,
        state: &mut State,
        task: &Task,
        decision: Decision,
    ) -> Result<Option<WaitReason>, ServiceError> {
        let Some(target) = decision.task.filter(|_| !decision.withdrawn) else {
            return Ok(None);
        };
        let level = usage(state);
        let needed = !task.phase().is_terminal()
            && level == UsageLevel::Low
            && gated_complexity(BriefPolicy::parse(&task.brief().text)?.complexity).is_some();
        if !needed {
            state.store.withdraw_task_decision(
                &decision.project_id,
                &target,
                WriteAt {
                    actor: "Nucleus",
                    at_ms: now_ms(),
                },
            )?;
            self.decision_changed();
            return Ok(None);
        }
        Ok(decision
            .answer
            .as_ref()
            .is_none_or(|answer| answer.input.option_id != USAGE_APPROVE)
            .then_some(WaitReason::UsagePermission))
    }
}

fn trimmed_note(note: Option<&str>) -> Option<&str> {
    note.map(str::trim).filter(|note| !note.is_empty())
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn format_utc_minute(at_ms: u64) -> String {
    let total_minutes = i64::try_from(at_ms / 60_000).unwrap_or(i64::MAX);
    let days = total_minutes.div_euclid(1_440);
    let minute_of_day = total_minutes.rem_euclid(1_440);
    let (hour, minute) = (minute_of_day / 60, minute_of_day % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

fn assess_item_text(project_id: &str, project_name: &str, item: &Item) -> String {
    let kind = match item.kind {
        ItemKind::Lead => "Lead",
        ItemKind::Papercut => "Papercut",
    };
    let id = &item.id;
    let title = item.content.title.trim();
    let body = item.content.body.trim();
    let drop_hint = format!(
        "`nucleus item.drop {project_id} {id} --disposition completed|deprecated --reason \"…\"`"
    );
    let promote_hint = format!(
        "`nucleus item.edit {project_id} {id} \"<title>\"` (brief on stdin) then `nucleus item.promote {project_id} {id} [--lane <lane>] --complexity <level>`"
    );
    format!(
        "Assess {kind} {id} in {project_name} ({project_id}): {title}\n\n\
         {body}\n\n\
         Assess this item:\n\
         - If it is stale, already done or no longer wanted, drop it with the right disposition and a reason: {drop_hint}\n\
         - If it is still worth doing, write or update the brief and dispatch it, choosing repository and complexity: {promote_hint}"
    )
}

fn decision_answer_text(
    decision: &Decision,
    input: &DecisionAnswerInput,
    answered_at_ms: u64,
) -> String {
    const MAX_QUESTION_CHARS: usize = 160;
    const MAX_NOTE_CHARS: usize = 2000;
    let option_id = &input.option_id;
    let label = decision
        .input
        .options
        .iter()
        .find(|option| option.id == *option_id)
        .map_or(option_id.as_str(), |option| option.label.trim());
    let collapsed: String = decision
        .input
        .question
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let question = truncate_chars(&collapsed, MAX_QUESTION_CHARS);
    let answered_at = format_utc_minute(answered_at_ms);
    let answer = input.answer.as_deref().map_or_else(
        || format!("{label} ({option_id})"),
        |answer| {
            let mut text = answer.trim().to_owned();
            if let Some(origin) = &input.based_on_option_id {
                let _ = write!(text, " (based on {origin})");
            }
            text
        },
    );
    let mut text = format!(
        "Decision {} answered at {answered_at}\n\nQuestion: {question}\nAnswer: {answer}",
        decision.id
    );
    if let Some(note) = trimmed_note(input.note.as_deref()) {
        let note = truncate_chars(note, MAX_NOTE_CHARS);
        let _ = write!(text, "\nNote: {note}");
    }
    text
}

pub(crate) fn stamp(caller: &Authority) -> WriteAt<'_> {
    let (Authority::Operator { actor } | Authority::Planner { actor }) = caller;
    WriteAt {
        actor,
        at_ms: now_ms(),
    }
}

pub(crate) fn new_id(prefix: &str) -> Result<String, ServiceError> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| std::io::Error::other("could not allocate a planning ID"))?;
    Ok(format!("{prefix}-{}", hex::encode(bytes)))
}

/// The brief a promotion admits: the chosen complexity plus, for a lead, the
/// stored title when the brief declares none. The flag reports title injection
/// so the caller can save the admitted brief as the item's body.
fn promotion_brief(
    item: &Item,
    complexity: Option<Complexity>,
    rewrite: bool,
) -> Result<(String, bool), ServiceError> {
    let without_title = match complexity {
        Some(complexity) if item.kind == ItemKind::Papercut || rewrite => {
            BriefPolicy::with_complexity(&item.content.body, complexity)?
        }
        _ => item.content.body.clone(),
    };
    if item.kind != ItemKind::Lead {
        return Ok((without_title, false));
    }
    let brief = BriefPolicy::with_title_if_missing(&without_title, &item.content.title)?;
    let injected = brief != without_title;
    Ok((brief, injected))
}

pub(super) fn check_brief(brief: &str) -> Result<BriefPolicy, ServiceError> {
    check_brief_size(brief.len())?;
    if brief.trim().is_empty() {
        return Err(ServiceError::Input);
    }
    let policy = BriefPolicy::submitted(brief)?;
    if policy.complexity.is_none() {
        return Err(ServiceError::ComplexityRequired);
    }
    if policy.report_only == Some(true)
        && !brief
            .lines()
            .skip(1)
            .skip_while(|line| *line != "---")
            .skip(1)
            .any(|line| !line.trim().is_empty())
    {
        return Err(ServiceError::ReportInput(
            "report-only brief body is empty".into(),
        ));
    }
    Ok(policy)
}

fn admission_identity(
    id: String,
    reference: String,
    review: Option<&PullRequest>,
    caller: &Authority,
    route: &PlanningRepository,
) -> Result<Identity, ServiceError> {
    crate::project::check_task_id(&id)?;
    if reference.trim().is_empty() {
        return Err(ServiceError::Input);
    }
    Ok(Identity {
        id,
        reference,
        repository: route.repository.clone(),
        base: route.base.clone(),
        entry: if review.is_some() {
            Entry::ReviewEntry
        } else {
            Entry::Brief
        },
        origin_thread: match caller {
            Authority::Planner { actor } => Some(actor.clone()),
            Authority::Operator { .. } => None,
        },
    })
}

fn admitted_code_task(
    identity: Identity,
    brief: String,
    review: Option<PullRequest>,
    policy: &BriefPolicy,
    caller: &Authority,
) -> Result<Task, ServiceError> {
    let mut task = Task::new(identity, brief, review);
    if let Some(reason) = policy.merge_hold_reason() {
        task.set_brief_merge_hold(Some(reason), caller, false, now_ms())?;
    }
    Ok(task)
}

fn delivery_lane(
    policy: &BriefPolicy,
    attached: &[String],
) -> Result<Option<String>, ServiceError> {
    if policy.report_only != Some(true) {
        return Ok(None);
    }
    if let Some(lane) = &policy.report_lane {
        return Ok(Some(lane.clone()));
    }
    let lanes: std::collections::BTreeSet<_> = policy.lanes().iter().chain(attached).collect();
    if lanes.len() > 1 {
        return Err(ServiceError::ReportInput("multiple lanes are attached; choose one with queue.reportLane and include it in queue.lanes".into()));
    }
    Ok(lanes.first().map(|lane| (*lane).clone()))
}

fn check_brief_routes(
    state: &State,
    task: &mut Task,
    route: &PlanningRepository,
    policy: &BriefPolicy,
    attached: &[String],
    lane: Option<&str>,
) -> Result<(), ServiceError> {
    if policy.report_only == Some(true) && (lane.is_some() || !policy.baselines().is_empty()) {
        let baselines = require_report_lanes(state, route, policy, attached, lane)?;
        task.set_report_baselines(baselines);
    }
    let selectors = policy.worker_notice_projects.iter().map(String::as_str);
    let recipients = crate::tell::named_projects(state, selectors)?;
    task.set_worker_notice_projects(recipients.into_iter().map(str::to_owned).collect());
    Ok(())
}

fn require_report_lanes(
    state: &State,
    route: &PlanningRepository,
    policy: &BriefPolicy,
    attached: &[String],
    delivery: Option<&str>,
) -> Result<Vec<nucleus_core::ReportArtifact>, ServiceError> {
    for lane in policy
        .lanes()
        .iter()
        .chain(attached)
        .map(String::as_str)
        .chain(delivery)
    {
        if !valid_key(lane) || state.store.lane(&route.project_id, lane)?.is_none() {
            return Err(ServiceError::ReportInput(format!(
                "report lane {lane} is not in the task's project"
            )));
        }
    }
    resolve_report_baselines(state, route, policy, delivery)
}

fn resolve_report_baselines(
    state: &State,
    route: &PlanningRepository,
    policy: &BriefPolicy,
    delivery: Option<&str>,
) -> Result<Vec<nucleus_core::ReportArtifact>, ServiceError> {
    use nucleus_core::profiles::BaselineSpec;

    let mut baselines = Vec::with_capacity(policy.baselines().len());
    for spec in policy.baselines() {
        let key = spec.key();
        if Some(key) == delivery {
            return Err(ServiceError::ReportInput(
                "queue.baselineLane cannot match the delivery reportLane".into(),
            ));
        }
        if !valid_key(key) {
            return Err(ServiceError::ReportInput(format!(
                "baseline lane {key} is not in the task's project"
            )));
        }
        let artifact = match spec {
            BaselineSpec::Key(key) => state
                .store
                .lane(&route.project_id, key)?
                .ok_or_else(|| {
                    ServiceError::ReportInput(format!(
                        "baseline lane {key} is not in the task's project"
                    ))
                })?
                .artifact(),
            BaselineSpec::Pinned(pinned) => {
                let lane = state
                    .store
                    .lane_version(&route.project_id, &pinned.key, pinned.version)?
                    .ok_or_else(|| {
                        ServiceError::ReportInput(format!(
                            "baseline lane {} version {} is not in the task's project",
                            pinned.key, pinned.version
                        ))
                    })?;
                let artifact = lane.artifact();
                if let Some(expected) = &pinned.digest
                    && !artifact.digest.eq_ignore_ascii_case(expected)
                {
                    return Err(ServiceError::ReportInput(format!(
                        "baseline lane {} version {} digest does not match pin",
                        pinned.key, pinned.version
                    )));
                }
                artifact
            }
        };
        baselines.push(artifact);
    }
    Ok(baselines)
}

fn usage_permission<'a>(
    state: &State,
    project: &'a str,
    policy: &BriefPolicy,
) -> Option<UsagePermission<'a>> {
    if usage(state) != UsageLevel::Low {
        return None;
    }
    gated_complexity(policy.complexity).map(|complexity| UsagePermission {
        project,
        complexity,
        at_ms: now_ms(),
    })
}

fn gated_complexity(complexity: Option<Complexity>) -> Option<&'static str> {
    match complexity {
        Some(Complexity::High) => Some("high"),
        Some(Complexity::VeryHigh) => Some("very-high"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn utc_minute_formatter_matches_calendar_timestamps() {
        assert_eq!(super::format_utc_minute(0), "1970-01-01 00:00 UTC");
        assert_eq!(
            super::format_utc_minute(1_795_693_620_000),
            "2026-11-26 11:47 UTC"
        );
    }
}
