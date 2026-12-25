use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{Path, State, rejection::JsonRejection},
};
use nucleus_core::{Authority, Entry, Identity, Role, Task};
use nucleus_store::{
    DispatchMode, DispatchSettings, EngineSettings, Hosts, Profiles, ProjectAction,
    ProjectSettings, Projects, RemovedProject, RepositorySettings, SettingsFile, SettingsSnapshot,
    SettingsValue, StorageError, StoreError,
    planning::{ProjectRemoval, ProjectRemovalConfirmation},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{task, time::Instant};

use super::{Api, ApiError};
use crate::{Service, ServiceError};

pub(super) fn settings_body<T: DeserializeOwned>(
    input: Result<Json<Value>, JsonRejection>,
) -> Result<T, ApiError> {
    let Json(value) = input.map_err(|rejection| {
        let message = match rejection {
            JsonRejection::JsonSyntaxError(_) => "request body is not valid JSON",
            JsonRejection::MissingJsonContentType(_) => {
                "request must have Content-Type: application/json"
            }
            _ => "request body could not be read",
        };
        ApiError::from(StorageError::InvalidSettings(message.into()))
    })?;
    Ok(nucleus_store::decode_settings(value)?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ProviderPause {
    until_ms: u64,
}

pub(super) async fn pause_group(
    State(api): State<Api>,
    Extension(authority): Extension<Authority>,
    Path(group): Path<String>,
    input: Result<Json<Value>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&authority)?;
    let now = crate::now_ms();
    let pause: ProviderPause = settings_body(input)?;
    let mut state = api.service.state.lock().await;
    state.validate_record_pause(&group, pause.until_ms, now)?;
    let until_ms =
        api.service
            .publish_subscription_pause(&mut state, &group, pause.until_ms, now)?;
    Ok(Json(json!({"group":group, "untilMs":until_ms})))
}

pub(super) async fn clear_provider_pause(
    State(api): State<Api>,
    Extension(authority): Extension<Authority>,
    Path(group): Path<String>,
    input: Result<Json<Value>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&authority)?;
    let pause: ProviderPause = settings_body(input)?;
    let mut state = api.service.state.lock().await;
    api.service
        .publish_subscription_clear(&mut state, &group, pause.until_ms)?;
    Ok(Json(json!({"ok":true})))
}

impl crate::State {
    pub(crate) fn validate_record_pause(
        &self,
        group: &str,
        until_ms: u64,
        now: u64,
    ) -> Result<(), StorageError> {
        if i64::try_from(until_ms).is_err() {
            return Err(StorageError::InvalidSettings(
                "untilMs exceeds the maximum supported timestamp".into(),
            ));
        }
        if until_ms <= now {
            return Err(StorageError::InvalidSettings(
                "untilMs must be in the future".into(),
            ));
        }
        let known = self.settings.profiles.as_ref().is_some_and(|profiles| {
            profiles
                .profiles
                .iter()
                .any(|profile| profile.group.as_deref() == Some(group))
        });
        if !known {
            return Err(StorageError::InvalidSettings(format!(
                "group {group:?} is not a configured subscription group"
            )));
        }
        Ok(())
    }
}

pub(crate) struct RuntimeSettings {
    pub dispatch: Option<DispatchSettings>,
    pub profiles: Option<Arc<Profiles>>,
    pub(crate) projects: Option<Projects>,
    pub host: CachedHost,
}

pub(crate) enum ProjectMatchError {
    Unknown,
    Ambiguous,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CachedHost {
    Unknown,
    Reachable,
    Unavailable,
}

fn repository_matches(origin: &str, selector: &str) -> bool {
    origin.eq_ignore_ascii_case(selector)
        || origin
            .rsplit_once('/')
            .is_some_and(|(_, name)| name.eq_ignore_ascii_case(selector))
}

impl RuntimeSettings {
    pub(crate) fn planner_route(&self, actor: &str) -> Option<(&str, &RepositorySettings)> {
        let route = self.registered_planner_route(actor)?;
        self.require_active_project(route.0).ok()?;
        Some(route)
    }

    pub(crate) fn registered_planner_route(
        &self,
        actor: &str,
    ) -> Option<(&str, &RepositorySettings)> {
        self.projects
            .as_ref()?
            .projects
            .iter()
            .find_map(|(id, project)| {
                project
                    .repositories
                    .iter()
                    .find(|repo| repo.planner_threads.iter().any(|thread| thread == actor))
                    .map(|repo| (id.as_str(), repo))
            })
    }

    pub(crate) fn open(file: &SettingsFile) -> Result<Self, StorageError> {
        let dispatch = file.read::<DispatchSettings>()?;
        let profiles = file.read::<Profiles>()?;
        let projects = file.read::<Projects>()?;
        Ok(Self {
            dispatch: dispatch.configured.then_some(dispatch.value),
            profiles: profiles.configured.then(|| Arc::new(profiles.value)),
            projects: projects.configured.then_some(projects.value),
            host: CachedHost::Unknown,
        })
    }

    pub(crate) fn project_for_origin(
        &self,
        origin: &str,
    ) -> Option<(&str, &ProjectSettings, &RepositorySettings)> {
        self.projects
            .as_ref()?
            .projects
            .iter()
            .find_map(|(id, project)| {
                project
                    .repositories
                    .iter()
                    .find(|repo| repo.origin.eq_ignore_ascii_case(origin))
                    .map(|repo| (id.as_str(), project, repo))
            })
    }

    pub(crate) fn project_for_task(
        &self,
        identity: &Identity,
    ) -> Option<(&str, &ProjectSettings, &RepositorySettings)> {
        self.project_for_origin(&identity.repository)
            .filter(|(_, _, repo)| {
                identity.entry == Entry::ReviewEntry || repo.base == identity.base
            })
    }

    pub(crate) fn require_active_project(&self, id: &str) -> Result<(), ServiceError> {
        if self
            .projects
            .as_ref()
            .and_then(|registry| registry.projects.get(id))
            .is_some_and(|project| project.archived)
        {
            return Err(ServiceError::TellArchivedProject(id.into()));
        }
        Ok(())
    }

    pub(crate) fn repository(
        &self,
        project_id: &str,
        origin: &str,
    ) -> Result<&RepositorySettings, ServiceError> {
        let (id, _, repo) = self
            .project_for_origin(origin)
            .ok_or_else(|| ServiceError::TellUnknownProject(origin.into()))?;
        self.require_active_project(id)?;
        (id == project_id)
            .then_some(repo)
            .ok_or(ServiceError::Project)
    }

    pub(crate) fn resolve_planning_project(&self, selector: &str) -> Result<&str, ServiceError> {
        self.match_planning_project(selector)
            .map_err(|error| match error {
                ProjectMatchError::Unknown => ServiceError::TellUnknownProject(selector.into()),
                ProjectMatchError::Ambiguous => ServiceError::TellAmbiguousProject(selector.into()),
            })
    }

    pub(crate) fn match_planning_project(&self, selector: &str) -> Result<&str, ProjectMatchError> {
        let registry = self.projects.as_ref().ok_or(ProjectMatchError::Unknown)?;
        if let Some((id, _)) = registry.projects.get_key_value(selector) {
            return Ok(id);
        }
        let name = selector.to_lowercase();
        let mut names = registry
            .projects
            .iter()
            .filter(|(_, project)| project.name.to_lowercase() == name);
        if let Some((id, _)) = names.next() {
            return if names.next().is_none() {
                Ok(id)
            } else {
                Err(ProjectMatchError::Ambiguous)
            };
        }
        let mut owners = registry.projects.iter().filter(|(_, project)| {
            project
                .repositories
                .iter()
                .any(|repo| repository_matches(&repo.origin, selector))
        });
        let (owner, _) = owners.next().ok_or(ProjectMatchError::Unknown)?;
        if owners.next().is_some() {
            return Err(ProjectMatchError::Ambiguous);
        }
        Ok(owner)
    }

    pub(crate) fn only_bound_repository(&self, project: &str) -> Option<&str> {
        let mut bound = self
            .projects
            .as_ref()?
            .projects
            .get(project)?
            .repositories
            .iter()
            .filter(|repo| repo.host_project.is_some());
        let origin = &bound.next()?.origin;
        bound.next().is_none().then_some(origin.as_str())
    }

    pub(crate) fn planning_projects(&self) -> impl Iterator<Item = &str> {
        // The registry belongs to this engine profile, which is connected to one host.
        self.projects
            .iter()
            .flat_map(|registry| registry.projects.keys().map(String::as_str))
    }

    pub(crate) fn project_slots(&self, id: &str) -> u32 {
        self.dispatch.as_ref().map_or_else(
            || DispatchSettings::default().project_default_slots,
            |dispatch| dispatch.project_slots(id),
        )
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Domain {
    Profiles,
    Dispatch,
    Projects,
    Hosts,
    Storage,
}

pub(super) async fn health(State(api): State<Api>) -> Json<Value> {
    let state = api.service.state.lock().await;
    let now = Instant::now();
    let mut waits: Vec<_> = state
        .waits
        .iter()
        .filter(|(_, wait)| wait.reason.is_some())
        .collect();
    waits.sort_unstable_by_key(|(id, wait)| (wait.since, *id));
    let oldest: Vec<_> = waits.into_iter().take(5).map(|(id, wait)| {
        json!({"taskId": id, "reason": wait.reason, "seconds": now.saturating_duration_since(wait.since).as_secs()})
    }).collect();
    Json(json!({
        "engine": {
            "databaseRoot": api.service.storage.database().path(),
            "t3Endpoint": api.service.host.endpoint(),
            "release": api.service.release,
            "version": env!("CARGO_PKG_VERSION"),
        },
        "lanes": {"t3": {
            "depth": state.schedule.depth(),
            "status": state.settings.host,
            "hostCalls": {
                "lastPass": state.last_pass_calls,
                "total": api.service.host.host_calls(),
            },
            "threadReadReasons": api.service.host.thread_read_reasons(),
        }},
        "inbox": api.service.inbox_health(),
        "oldestWaits": oldest,
        "schedulerError": state.scheduler_error.or(state.schedule.scan_error()),
    }))
}

pub(super) async fn get(
    State(api): State<Api>,
    Path(domain): Path<Domain>,
) -> Result<Json<Value>, ApiError> {
    let service = api.service;
    let file = &service.settings;
    let view = match domain {
        Domain::Profiles => profiles_view(&service, &read(file).await?),
        Domain::Dispatch => json!(read::<DispatchSettings>(file).await?),
        Domain::Projects => {
            let _projects = service.project_writes.read().await;
            project_view(&service, read(file).await?).await?
        }
        Domain::Hosts => host_view(&service, read(file).await?).await,
        Domain::Storage => {
            let settings = read(file).await?;
            let engine = Arc::clone(&service);
            let (scheduled, config) = task::spawn_blocking(move || {
                let scheduled = engine.storage.scheduled_list().map(|mut copies| {
                    copies.issues += usize::from(
                        engine
                            .backup_failed
                            .load(std::sync::atomic::Ordering::Acquire),
                    );
                    copies
                });
                (scheduled, engine.storage.backups())
            })
            .await?;
            let mut view = storage_view(&service, &settings);
            view["active"]["backupRoot"] = scheduled.as_ref().map_or_else(
                |_| json!("Scheduled archives unavailable"),
                |copies| json!(copies.root),
            );
            for (field, inventory) in [("backups", scheduled), ("configBackups", config)] {
                view[field] = inventory.map_or_else(
                    |_| json!({"complete":false,"verified":[],"issues":1}),
                    |copies| json!(copies),
                );
            }
            view
        }
    };
    Ok(Json(view))
}

async fn read<S: SettingsValue + Send + 'static>(
    file: &SettingsFile,
) -> Result<SettingsSnapshot<S>, ApiError> {
    let file = file.clone();
    Ok(task::spawn_blocking(move || file.read()).await??)
}

fn profiles_view(service: &Service, settings: &SettingsSnapshot<Profiles>) -> Value {
    let mut view = json!(settings);
    view["effectiveGroups"] = json!(service.effective_profile_groups(&settings.value));
    view
}

async fn project_view(
    service: &Service,
    settings: SettingsSnapshot<Projects>,
) -> Result<Value, ApiError> {
    let state = service.state.lock().await;
    let mut resolved = serde_json::Map::new();
    let mut verified = serde_json::Map::new();
    let mut archives = serde_json::Map::new();
    for (id, project) in &settings.value.projects {
        if project.archived
            && let Some(sequence) = project.archive_event
            && let Some(event) = state
                .store
                .project_event(id, sequence)?
                .filter(|event| event.action == ProjectAction::Archive)
        {
            let mut view = json!(event);
            view["actorLabel"] = json!(super::planning::actor_label(
                service,
                Some(&settings.value),
                id,
                &event.actor,
            ));
            archives.insert(id.clone(), view);
        }
        let mut planners = Vec::new();
        if !project.archived && state.settings.projects.as_ref() == Some(&settings.value) {
            planners.extend(
                state
                    .enrolled_planners
                    .values()
                    .filter(|proof| state.live_planner_project(&proof.identity.id) == Some(id))
                    .map(|proof| (proof.verified_at, proof.identity.id.as_str())),
            );
        }
        planners.sort_unstable_by(|left, right| right.cmp(left));
        let mut seen = std::collections::BTreeSet::new();
        let planners: Vec<_> = planners
            .into_iter()
            .map(|(_, thread)| thread)
            .filter(|thread| seen.insert(*thread))
            .collect();
        resolved.insert(id.clone(), json!(planners.first()));
        verified.insert(id.clone(), json!(planners));
    }
    let mut settings = settings;
    settings.value.removed.clear();
    Ok(json!({
        "settings": settings,
        "resolvedPlanners": resolved,
        "verifiedPlanners": verified,
        "archives": archives,
    }))
}

async fn host_view(service: &Service, settings: SettingsSnapshot<Hosts>) -> Value {
    let status = service.state.lock().await.settings.host;
    host_view_with_status(service, &settings, status)
}

pub(crate) fn host_view_with_status(
    service: &Service,
    settings: &SettingsSnapshot<Hosts>,
    status: CachedHost,
) -> Value {
    json!({"settings": settings, "active": {"endpoint": service.host.endpoint(), "status": status}})
}

pub(crate) fn storage_fields(settings: &EngineSettings) -> Value {
    let EngineSettings {
        enabled,
        placement,
        work_root,
        scratch_root,
        builds_root,
        log_root,
        retention,
    } = settings;
    json!({
        "enabled": enabled,
        "placement": placement,
        "workRoot": work_root,
        "scratchRoot": scratch_root,
        "buildsRoot": builds_root,
        "logRoot": log_root,
        "retention": retention,
    })
}

pub(crate) fn storage_view(
    service: &Service,
    settings: &SettingsSnapshot<EngineSettings>,
) -> Value {
    json!({
        "settings": {
            "revision": settings.revision,
            "configured": settings.configured,
            "value": storage_fields(&settings.value),
        },
        "active": {
            "home": service.storage.home(),
            "placement": service.storage.placement(),
            "bargePaths": service.storage.barge_paths(),
            "databaseRoot": service.storage.database().path(),
            "workRoot": service.storage.work().path(),
            "scratchRoot": service.storage.scratch().path(),
            "buildsRoot": service.storage.builds().path(),
            "backupRoot": service.storage.backup().path(),
            "logRoot": service.storage.log().path(),
        },
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Save {
    revision: String,
    value: Value,
}

pub(super) async fn put(
    State(api): State<Api>,
    Path(domain): Path<Domain>,
    Extension(authority): Extension<Authority>,
    input: Result<Json<Value>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let actor = require_operator(&authority)?.to_owned();
    let Save { revision, value } = settings_body(input)?;
    let service = api.service;
    // Finish publishing the local read model even if the HTTP client disconnects.
    let saved = task::spawn(async move {
        let result = match domain {
            Domain::Profiles => {
                let value = decode::<Profiles>(value)?;
                save_profiles(&service, revision, value).await
            }
            Domain::Dispatch => {
                let value = decode::<DispatchSettings>(value)?;
                save_dispatch(&service, revision, value).await
            }
            Domain::Projects => {
                let value = decode::<Projects>(value)?;
                let drive_check = if value
                    .projects
                    .values()
                    .any(|project| project.reuse_checkout_folders)
                {
                    service
                        .oxide_drive
                        .check_fresh(service.storage.work().path())
                        .await
                } else {
                    Ok(())
                };
                save_projects(&service, &actor, revision, move |current| {
                    edit_project_details(current, value, &drive_check)
                })
                .await
            }
            Domain::Hosts => {
                let (saved, _) = replace::<Hosts>(&service.settings, revision, value).await?;
                Ok(host_view(&service, saved).await)
            }
            Domain::Storage => {
                let (saved, _) =
                    replace::<EngineSettings>(&service.settings, revision, value).await?;
                Ok(storage_view(&service, &saved))
            }
        };
        if result.is_ok() {
            match domain {
                Domain::Dispatch | Domain::Projects => {} // Publication already signals resync.
                Domain::Storage => service.storage_changes.send_replace(()),
                _ => service.settings_changes.send_replace(()),
            }
        }
        result
    })
    .await??;
    Ok(Json(saved))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Reassign {
    revision: String,
    origin: String,
    to_project: String,
}

#[derive(Deserialize)]
pub(super) struct ClearClaim {
    revision: String,
}

pub(super) async fn clear_planner(
    State(api): State<Api>,
    Path(project): Path<String>,
    Extension(authority): Extension<Authority>,
    input: Result<Json<Value>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let actor = require_operator(&authority)?.to_owned();
    let ClearClaim { revision } = settings_body(input)?;
    let service = api.service;
    let saved = task::spawn(async move {
        save_projects(&service, &actor, revision, move |projects| {
            clear_claim(projects, &project)
        })
        .await
    })
    .await??;
    Ok(Json(saved))
}

pub(super) async fn reassign(
    State(api): State<Api>,
    Extension(authority): Extension<Authority>,
    input: Result<Json<Value>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let actor = require_operator(&authority)?.to_owned();
    let Reassign {
        revision,
        origin,
        to_project,
    } = settings_body(input)?;
    let service = api.service;
    Ok(Json(
        task::spawn(async move {
            save_projects(&service, &actor, revision, move |projects| {
                move_repository(projects, &origin, &to_project)
            })
            .await
        })
        .await??,
    ))
}

pub(super) async fn preview_project_removal(
    State(api): State<Api>,
    Path(project): Path<String>,
    Extension(authority): Extension<Authority>,
) -> Result<Json<ProjectRemoval>, ApiError> {
    require_operator(&authority)?;
    let service = &api.service;
    service
        .storage
        .database()
        .verify()
        .map_err(ServiceError::from)?;
    let state = service.state.lock().await;
    let preview = state
        .store
        .project_removal_preview(&service.settings, &project, |task, checkout| {
            service.removal_task_live(task, checkout)
        })
        .map_err(removal_error)?;
    Ok(Json(preview))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConfirmRemoval {
    digest: String,
    reason: String,
}

pub(super) async fn remove_project(
    State(api): State<Api>,
    Path(project): Path<String>,
    Extension(authority): Extension<Authority>,
    input: Result<Json<Value>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&authority)?;
    let ConfirmRemoval { digest, reason } = settings_body(input)?;
    let reason = reason.trim().to_owned();
    let service = api.service;
    if reason.is_empty() || reason.chars().count() > 4000 {
        return Err(StorageError::InvalidSettings(
            "reason must be between 1 and 4000 characters".into(),
        )
        .into());
    }
    task::spawn(async move {
        let _projects = service.project_writes.write().await;
        service
            .storage
            .database()
            .verify()
            .map_err(ServiceError::from)?;
        let mut state = service.state.lock().await;
        let removed = service
            .execute_project_removal(
                &mut state,
                &project,
                ProjectRemovalConfirmation {
                    digest,
                    reason,
                    confirmed_by: None,
                    removed_at_ms: crate::now_ms(),
                },
            )
            .map_err(|failure| removal_error(failure.into_error()))?;
        Ok(Json(json!({
            "repositories": removed.repositories,
            "removedAtMs": removed.removed_at_ms,
        })))
    })
    .await?
}

fn removal_error(error: StoreError) -> ApiError {
    match error {
        StoreError::PlanningConflict => ApiError::ProjectOpenTasks,
        StoreError::Storage(error) => error.into(),
        error => ServiceError::from(error).into(),
    }
}

fn edit_project_details(
    current: &mut Projects,
    value: Projects,
    oxide_drive: &Result<(), String>,
) -> Result<(), StorageError> {
    if let Some(missing) = current
        .projects
        .keys()
        .find(|id| !value.projects.contains_key(*id))
    {
        return Err(route_error(
            &format!("projects[{missing:?}]"),
            "projects cannot be removed through Settings",
        ));
    }
    for (id, edits) in value.projects {
        edit_registered_project(current, id, edits, oxide_drive)?;
    }
    Ok(())
}

fn route_error(field: &str, detail: &str) -> StorageError {
    StorageError::InvalidSettings(format!("{field}: {detail}"))
}

pub(crate) fn edit_registered_project(
    current: &mut Projects,
    id: String,
    mut edits: ProjectSettings,
    oxide_drive: &Result<(), String>,
) -> Result<(), StorageError> {
    let known = current.projects.get(&id);
    let turning_on_reused_folders = edits.reuse_checkout_folders
        && !known.is_some_and(|project| project.reuse_checkout_folders);
    if turning_on_reused_folders && let Err(reason) = oxide_drive {
        return Err(route_error(
            &format!("projects[{id:?}].reuseCheckoutFolders"),
            reason,
        ));
    }
    let existing = known.map_or(0, |project| project.repositories.len());
    if edits.repositories.len() < existing {
        return Err(route_error(
            &format!("projects[{id:?}].repositories"),
            "existing repositories cannot be removed through Settings",
        ));
    }
    if known.is_none() && edits.repositories.is_empty() {
        return Err(route_error(
            &format!("projects[{id:?}].repositories"),
            "at least one repository is required",
        ));
    }
    for (offset, repo) in edits.repositories[existing..].iter().enumerate() {
        check_restored_repository(current, &id, existing + offset, repo)?;
        current.restore_origin(&repo.origin)?;
    }
    if let Some(project) = current.projects.get_mut(&id) {
        check_existing_project_edits(&id, project, &edits)?;
        project.name = edits.name;
        project.archived = edits.archived;
        project.require_up_to_date_base = edits.require_up_to_date_base;
        project.pre_merge_check = edits.pre_merge_check;
        project.test_temp = edits.test_temp;
        project.reuse_checkout_folders = edits.reuse_checkout_folders;
        for (index, (repo, edit)) in project
            .repositories
            .iter()
            .zip(edits.repositories.drain(..existing))
            .enumerate()
        {
            check_existing_repository_route(&id, index, repo, &edit)?;
        }
        project.repositories.extend(edits.repositories);
    } else {
        if edits.planner_claim.is_some() {
            return Err(route_error(
                &format!("projects[{id:?}].plannerClaim"),
                "Nucleus manages planner claims",
            ));
        }
        if edits.archive_event.is_some() {
            return Err(route_error(
                &format!("projects[{id:?}].archiveEvent"),
                "Nucleus records project archive events",
            ));
        }
        current.projects.insert(id, edits);
    }
    Ok(())
}

fn check_restored_repository(
    current: &Projects,
    id: &str,
    index: usize,
    repo: &RepositorySettings,
) -> Result<(), StorageError> {
    if !current.removed_origin(&repo.origin) {
        return Err(route_error(
            &format!("projects[{id:?}].repositories[{index}].origin"),
            "Nucleus discovers project routes from T3",
        ));
    }
    if repo.host_project.is_some() {
        return Err(route_error(
            &format!("projects[{id:?}].repositories[{index}].hostProject"),
            "T3 sets the native project binding",
        ));
    }
    if repo.host_project_title.is_some() {
        return Err(route_error(
            &format!("projects[{id:?}].repositories[{index}].hostProjectTitle"),
            "T3 sets the native project title",
        ));
    }
    if !repo.planner_threads.is_empty() {
        return Err(route_error(
            &format!("projects[{id:?}].repositories[{index}].plannerThreads"),
            "T3 sets planner bindings",
        ));
    }
    Ok(())
}

fn check_existing_project_edits(
    id: &str,
    project: &ProjectSettings,
    edits: &ProjectSettings,
) -> Result<(), StorageError> {
    if edits.planner_claim.is_some() && edits.planner_claim != project.planner_claim {
        return Err(route_error(
            &format!("projects[{id:?}].plannerClaim"),
            "Nucleus manages planner claims",
        ));
    }
    if !edits.claimed_planner_threads.is_empty()
        && edits.claimed_planner_threads != project.claimed_planner_threads
    {
        return Err(route_error(
            &format!("projects[{id:?}].claimedPlannerThreads"),
            "Nucleus records planner claim history",
        ));
    }
    if edits.archive_event.is_some() && edits.archive_event != project.archive_event {
        return Err(route_error(
            &format!("projects[{id:?}].archiveEvent"),
            "Nucleus records project archive events",
        ));
    }
    Ok(())
}

fn check_existing_repository_route(
    id: &str,
    index: usize,
    repo: &RepositorySettings,
    edit: &RepositorySettings,
) -> Result<(), StorageError> {
    if repo.origin != edit.origin {
        return Err(route_error(
            &format!("projects[{id:?}].repositories[{index}].origin"),
            "Nucleus discovers project routes from T3",
        ));
    }
    if repo.path != edit.path {
        return Err(route_error(
            &format!("projects[{id:?}].repositories[{index}].path"),
            "Nucleus discovers project routes from T3",
        ));
    }
    if repo.base != edit.base {
        return Err(route_error(
            &format!("projects[{id:?}].repositories[{index}].base"),
            "Nucleus discovers project routes from T3",
        ));
    }
    if edit
        .host_project
        .as_ref()
        .is_some_and(|host| Some(host) != repo.host_project.as_ref())
    {
        return Err(route_error(
            &format!("projects[{id:?}].repositories[{index}].hostProject"),
            "Nucleus discovers project routes from T3",
        ));
    }
    if !edit.planner_threads.is_empty() && edit.planner_threads != repo.planner_threads {
        return Err(route_error(
            &format!("projects[{id:?}].repositories[{index}].plannerThreads"),
            "Nucleus discovers project routes from T3",
        ));
    }
    Ok(())
}

pub(crate) fn move_repository(
    projects: &mut Projects,
    origin: &str,
    destination: &str,
) -> Result<(), StorageError> {
    if projects
        .projects
        .get(destination)
        .is_none_or(|project| project.archived)
    {
        return Err(StorageError::InvalidSettings(format!(
            "toProject: {destination:?} must name an active (non-archived) project"
        )));
    }
    for (id, project) in &mut projects.projects {
        let Some(index) = project
            .repositories
            .iter()
            .position(|repo| repo.origin.eq_ignore_ascii_case(origin))
        else {
            continue;
        };
        if id == destination {
            return Ok(());
        }
        let repo = project.repositories.remove(index);
        projects
            .projects
            .get_mut(destination)
            .ok_or(StorageError::SettingsConflict)?
            .repositories
            .push(repo);
        return Ok(());
    }
    Err(StorageError::InvalidSettings(format!(
        "origin: {origin:?} is not assigned to any project"
    )))
}

pub(crate) fn clear_claim(projects: &mut Projects, project: &str) -> Result<(), StorageError> {
    let entry = projects.projects.get_mut(project).ok_or_else(|| {
        StorageError::InvalidSettings(format!("project: {project:?} is not a registered project"))
    })?;
    if let Some(claim) = entry.planner_claim.take() {
        for thread in [Some(claim.thread), claim.replaced].into_iter().flatten() {
            if !entry.claimed_planner_threads.contains(&thread) {
                entry.claimed_planner_threads.push(thread);
            }
        }
    }
    Ok(())
}

fn require_operator(authority: &Authority) -> Result<&str, ApiError> {
    match authority {
        Authority::Operator { actor } => Ok(actor),
        Authority::Planner { .. } => Err(ApiError::SettingsOperator),
    }
}

fn decode<S: DeserializeOwned>(value: Value) -> Result<S, ApiError> {
    Ok(nucleus_store::decode_settings(value)?)
}

async fn replace<S: SettingsValue + Send + 'static>(
    file: &SettingsFile,
    revision: String,
    value: Value,
) -> Result<(SettingsSnapshot<S>, bool), ApiError> {
    let value = decode(value)?;
    Ok(edit(file, revision, move |current| {
        *current = value;
        Ok(())
    })
    .await?)
}

async fn edit<S: SettingsValue + Send + 'static>(
    file: &SettingsFile,
    revision: String,
    patch: impl FnOnce(&mut S) -> Result<(), StorageError> + Send + 'static,
) -> Result<(SettingsSnapshot<S>, bool), StorageError> {
    let file = file.clone();
    task::spawn_blocking(move || file.edit(&revision, patch))
        .await
        .map_err(|_| StorageError::SettingsUnavailable)?
}

async fn save_dispatch(
    service: &Service,
    revision: String,
    value: DispatchSettings,
) -> Result<Value, ApiError> {
    let mut state = service.state.lock().await;
    let published = service
        .publish_dispatch(&mut state, revision, move |current| {
            *current = value;
            Ok(())
        })
        .await;
    // A Stop is delivered even when storage couldn't confirm its save.
    let delivered = state.deliver_stop();
    let published = published?;
    // Only the change which stops Dispatch fails with its wake.
    if published.stopped {
        delivered?;
    }
    Ok(json!(published.saved))
}

/// A saved Dispatch edit.
pub(crate) struct DispatchPublication {
    pub(crate) saved: SettingsSnapshot<DispatchSettings>,
    pub(crate) changed: bool,
    /// This edit stopped Dispatch.
    pub(crate) stopped: bool,
}

impl Service {
    /// Publish a validated settings domain edit at a revision.
    pub(crate) async fn edit_settings<S: SettingsValue + Send + 'static>(
        &self,
        revision: String,
        patch: impl FnOnce(&mut S) -> Result<(), StorageError> + Send + 'static,
    ) -> Result<(SettingsSnapshot<S>, bool), StorageError> {
        let edited = edit(&self.settings, revision, patch).await;
        #[cfg(test)]
        let edited = self.fixture_unconfirmed_save(S::FILE, edited);
        edited
    }

    /// Publish a Dispatch edit at a revision and apply it. A new Stop is left
    /// owed: the caller holds the state lock and delivers it with
    /// `deliver_stop`, whether or not the save was confirmed.
    pub(crate) async fn publish_dispatch(
        &self,
        state: &mut crate::State,
        revision: String,
        patch: impl FnOnce(&mut DispatchSettings) -> Result<(), StorageError> + Send + 'static,
    ) -> Result<DispatchPublication, StorageError> {
        let prior = state
            .settings
            .dispatch
            .as_ref()
            .map(|dispatch| dispatch.mode);
        let edited = self.edit_settings(revision, patch).await;
        match edited {
            Ok((saved, changed)) => {
                let stopped = changed
                    && self.apply_dispatch_settings(state, prior, Some(saved.value.clone()));
                Ok(DispatchPublication {
                    saved,
                    changed,
                    stopped,
                })
            }
            Err(error) => {
                if error.may_have_published() {
                    // Fall back to a read of the atomically replaced file before admitting more work.
                    let saved = read::<DispatchSettings>(&self.settings).await;
                    self.apply_dispatch_settings(state, prior, saved.ok().map(|s| s.value));
                }
                Err(error)
            }
        }
    }

    fn apply_dispatch_settings(
        &self,
        state: &mut crate::State,
        prior: Option<DispatchMode>,
        dispatch: Option<DispatchSettings>,
    ) -> bool {
        let mode = dispatch.as_ref().map(|dispatch| dispatch.mode);
        let stopped = mode == Some(DispatchMode::Stopped) && prior != Some(DispatchMode::Stopped);
        state.settings.dispatch = dispatch;
        if prior != mode {
            state
                .schedule
                .dispatch_changed(mode == Some(DispatchMode::Running));
        }
        state.refresh_allowance_clock();
        self.title_wake.notify_one();
        state.stop_owed |= stopped;
        wake_settings_capacity(state, &self.wake);
        self.settings_changes.send_replace(());
        stopped
    }
}

async fn save_profiles(
    service: &Service,
    revision: String,
    value: Profiles,
) -> Result<Value, ApiError> {
    let mut state = service.state.lock().await;
    let (saved, _) = service
        .publish_profiles(&mut state, revision, value)
        .await?;
    Ok(profiles_view(service, &saved))
}

impl Service {
    pub(crate) async fn publish_profiles(
        &self,
        state: &mut crate::State,
        revision: String,
        value: Profiles,
    ) -> Result<(SettingsSnapshot<Profiles>, bool), StorageError> {
        let edited = edit(&self.settings, revision, move |current| {
            *current = value;
            // A resumed group keeps no stale detail that could resurface later.
            let paused = current.paused_groups.clone();
            current
                .pause_details
                .retain(|group, _| paused.contains(group));
            Ok(())
        })
        .await;
        match &edited {
            Ok((saved, true)) => {
                state.settings.profiles = Some(Arc::new(saved.value.clone()));
                wake_settings_capacity(state, &self.wake);
            }
            Err(error) if error.may_have_published() => {
                let profiles = read::<Profiles>(&self.settings)
                    .await
                    .map_or_else(|_| Profiles::default(), |saved| saved.value);
                state.settings.profiles = Some(Arc::new(profiles));
                wake_settings_capacity(state, &self.wake);
            }
            _ => {}
        }
        edited
    }

    pub(crate) fn publish_subscription_pause(
        &self,
        state: &mut crate::State,
        group: &str,
        until_ms: u64,
        now: u64,
    ) -> Result<Option<u64>, ServiceError> {
        let deadline = self.record_subscription_pause(state, group, until_ms, now)?;
        wake_settings_capacity(state, &self.wake);
        Ok(deadline)
    }

    pub(crate) fn publish_subscription_clear(
        &self,
        state: &mut crate::State,
        group: &str,
        expected_until_ms: u64,
    ) -> Result<(), ServiceError> {
        if !state
            .store
            .clear_subscription_pause(group, expected_until_ms)?
        {
            return Err(ServiceError::FallbackPauseChanged);
        }
        self.profile_usage_changes.send_replace(());
        wake_settings_capacity(state, &self.wake);
        Ok(())
    }
}

async fn save_projects(
    service: &Service,
    actor: &str,
    revision: String,
    patch: impl FnOnce(&mut Projects) -> Result<(), StorageError>,
) -> Result<Value, ApiError> {
    let _writes = service.project_writes.write().await;
    // This is the same lock direct and ACP planner commands use to apply a decision.
    // An in-flight scheduler refresh carries the previous epoch and cannot publish.
    let mut state = service.state.lock().await;
    // The settings write carries no reason of its own.
    let (saved, _) = service.publish_projects(
        &mut state,
        &revision,
        actor,
        "Changed in project settings",
        patch,
    )?;
    drop(state);
    project_view(service, saved).await
}

#[derive(Debug)]
pub(crate) struct ProjectRemovalFailure {
    pub(crate) error: StoreError,
    pub(crate) recovery_error: Option<StoreError>,
}

impl ProjectRemovalFailure {
    /// Recovery failure takes precedence over the original store error.
    pub(crate) fn into_error(self) -> StoreError {
        self.recovery_error.unwrap_or(self.error)
    }
}

impl Service {
    /// Execute a confirmed project removal and recover routing on storage or
    /// `SQLite` failures. The caller holds the project write fence and state lock.
    pub(crate) fn execute_project_removal(
        &self,
        state: &mut crate::State,
        project: &str,
        confirmation: ProjectRemovalConfirmation,
    ) -> Result<RemovedProject, Box<ProjectRemovalFailure>> {
        let result =
            state
                .store
                .remove_project(&self.settings, project, confirmation, |task, checkout| {
                    self.removal_task_live(task, checkout)
                });
        match result {
            Ok((saved, removed)) => {
                self.refresh_project_settings(state, saved.value);
                Ok(removed)
            }
            Err(error) => {
                // A publication error or failed SQLite commit can leave a durable tombstone.
                // Refresh routing under the same fence before allowing another admission.
                let recovery_error =
                    if matches!(error, StoreError::Storage(_) | StoreError::Sqlite(_)) {
                        let recovered = state.store.clean_removed_projects(&self.settings);
                        let value = recovered.as_ref().map_or_else(
                            |_| {
                                self.settings
                                    .read::<Projects>()
                                    .map_or_else(|_| Projects::default(), |saved| saved.value)
                            },
                            |saved| saved.value.clone(),
                        );
                        self.refresh_project_settings(state, value);
                        recovered.err()
                    } else {
                        None
                    };
                Err(Box::new(ProjectRemovalFailure {
                    error,
                    recovery_error,
                }))
            }
        }
    }

    fn refresh_project_settings(&self, state: &mut crate::State, value: Projects) {
        if state.settings.projects.as_ref() != Some(&value) {
            state.settings.projects = Some(value);
            self.project_settings_changed(state);
        }
    }

    pub(crate) fn removal_task_live(
        &self,
        task: &Task,
        recorded_checkout: Option<&std::path::Path>,
    ) -> bool {
        let identity = task.identity();
        let fallback;
        let checkout = if let Some(path) = recorded_checkout {
            path
        } else {
            fallback = nucleus_work::checkout_path(
                self.storage.work().path(),
                &identity.repository,
                &identity.id,
            );
            &fallback
        };
        [Role::Worker, Role::Reviewer]
            .into_iter()
            .filter_map(|role| task.threads().get(role))
            .chain(task.run().map(|run| run.launch().thread.as_str()))
            .any(|thread| self.host.bound_child_active(thread, checkout))
    }

    pub(crate) fn project_settings_changed(&self, state: &mut crate::State) {
        state.invalidate_planner_authority();
        self.project_wakes().settings_changed(state);
    }
}

impl crate::enrollment::ProjectWakes {
    pub(crate) fn settings_changed(&self, state: &mut crate::State) {
        state.observed_forge.clear();
        self.title.notify_one();
        self.routes_changed(state);
        if let Some(inbox) = &self.inbox {
            inbox.project_settings_changed();
        }
        wake_settings_capacity(state, &self.scheduler);
    }
}

fn wake_settings_capacity(state: &mut crate::State, wake: &tokio::sync::Notify) {
    let now = Instant::now();
    for id in
        state
            .capacity_waiters
            .iter()
            .map(|(_, _, _, id)| id)
            .chain(state.waits.iter().filter_map(|(id, wait)| {
                wait.reason
                    .is_some_and(|reason| {
                        reason.is_profile_wait()
                            || matches!(
                                reason,
                                nucleus_core::WaitReason::UsagePermission
                                    | nucleus_core::WaitReason::DispatchPaused
                                    | nucleus_core::WaitReason::ProjectArchived
                                    | nucleus_core::WaitReason::WorkspaceCapacity
                            )
                    })
                    .then_some(id)
            }))
    {
        state
            .schedule
            .wake(id, now, crate::schedule::Priority::Wake);
    }
    wake.notify_one();
}

impl crate::State {
    /// Deliver a Stop which is still owed to the runs. It stays owed until every
    /// run is woken, so the scheduler and a planner's repeat can try again.
    pub(crate) fn deliver_stop(&mut self) -> Result<(), StoreError> {
        if !self.stop_owed {
            return Ok(());
        }
        // An unreadable mode proves nothing, so the Stop stays owed.
        let Some(mode) = self
            .settings
            .dispatch
            .as_ref()
            .map(|dispatch| dispatch.mode)
        else {
            return Ok(());
        };
        // A later change which left Stopped owes no wake.
        if mode == DispatchMode::Stopped {
            // A global stop reaches every task that holds a run on its next pass.
            let now = Instant::now();
            for id in self.store.run_ids()? {
                self.schedule
                    .wake(&id, now, crate::schedule::Priority::Wake);
            }
        }
        self.stop_owed = false;
        Ok(())
    }
}

#[cfg(test)]
impl Service {
    /// Fail a saved edit the way Longhorn does when it replaced the file but
    /// couldn't sync its directory.
    fn fixture_unconfirmed_save<T>(
        &self,
        file: &str,
        edited: Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        use longhorn_config::{MutationError, PublicationFailure, PublicationStage};
        let unconfirmed = self
            .unconfirmed_settings_saves
            .load(std::sync::atomic::Ordering::Relaxed);
        if edited.is_err() || !unconfirmed {
            return edited;
        }
        Err(MutationError::Publication(PublicationFailure {
            stage: PublicationStage::SyncDirectory,
            path: file.into(),
            published: true,
            detail: "synthetic sync failure".into(),
        })
        .into())
    }
}

#[cfg(test)]
mod project_detail_tests {
    use super::*;

    fn projects(extra: &Value) -> Projects {
        let mut project = json!({
            "name": "Example",
            "repositories": [{"origin": "example/app", "path": "/fixture/app", "base": "main"}]
        });
        if let (Some(project), Some(extra)) = (project.as_object_mut(), extra.as_object()) {
            project.extend(extra.clone());
        }
        serde_json::from_value(json!({"projects": {"example": project}})).unwrap()
    }

    #[test]
    fn a_project_edit_saves_the_up_to_date_base_and_pre_merge_check() {
        let mut current = projects(&json!({}));
        let edit = projects(&json!({
            "requireUpToDateBase": true,
            "preMergeCheck": "effigy check:pre-merge"
        }));
        edit_project_details(&mut current, edit, &Ok(())).unwrap();
        let saved = &current.projects["example"];
        assert!(saved.require_up_to_date_base);
        assert_eq!(
            saved.pre_merge_check.as_deref(),
            Some("effigy check:pre-merge")
        );

        // Clearing both in a later edit turns them off again.
        edit_project_details(&mut current, projects(&json!({})), &Ok(())).unwrap();
        let saved = &current.projects["example"];
        assert!(!saved.require_up_to_date_base);
        assert_eq!(saved.pre_merge_check, None);
    }

    #[test]
    fn a_project_edit_saves_the_test_temp_placement() {
        let mut current = projects(&json!({}));
        assert_eq!(
            current.projects["example"].test_temp,
            nucleus_store::TestTempPlacement::Ram
        );
        edit_project_details(
            &mut current,
            projects(&json!({"testTemp": "scratch"})),
            &Ok(()),
        )
        .unwrap();
        assert_eq!(
            current.projects["example"].test_temp,
            nucleus_store::TestTempPlacement::Scratch
        );

        edit_project_details(&mut current, projects(&json!({})), &Ok(())).unwrap();
        assert_eq!(
            current.projects["example"].test_temp,
            nucleus_store::TestTempPlacement::Ram
        );
    }

    #[test]
    fn enabling_reused_checkout_folders_requires_oxide_permanent_drive() {
        let mut current = projects(&json!({}));
        let err = edit_project_details(
            &mut current,
            projects(&json!({"reuseCheckoutFolders": true})),
            &Err("The worktrees root is not on Oxide's permanent drive.".into()),
        )
        .unwrap_err();
        assert!(
            matches!(err, StorageError::InvalidSettings(ref message)
                if message.contains("reuseCheckoutFolders")
                    && message.contains("not on Oxide's permanent drive")),
            "{err:?}"
        );
        assert!(!current.projects["example"].reuse_checkout_folders);

        // Allowed when Oxide's permanent drive matches.
        edit_project_details(
            &mut current,
            projects(&json!({"reuseCheckoutFolders": true})),
            &Ok(()),
        )
        .unwrap();
        assert!(current.projects["example"].reuse_checkout_folders);

        // Turning it off is always allowed even if Oxide is unavailable.
        edit_project_details(
            &mut current,
            projects(&json!({"reuseCheckoutFolders": false})),
            &Err("Oxide is unavailable.".into()),
        )
        .unwrap();
        assert!(!current.projects["example"].reuse_checkout_folders);
    }
}
