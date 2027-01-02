use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{
        DefaultBodyLimit, FromRequest, FromRequestParts, Path, Query, Request, State,
        rejection::JsonRejection,
    },
    http::{
        HeaderMap, Method, StatusCode,
        header::{AUTHORIZATION, HOST, ORIGIN},
        request::Parts,
    },
    middleware::{self, Next},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post, put},
};
use futures_util::{Stream, TryStreamExt, stream};
use nucleus_core::{
    Answer, Authority, Brief, Command, Hold, Identity, Observation, Phase, PullRequest, Question,
    QueuePriority, Repair, Report, ReportAcceptance, ReportArtifact, ReportDelivery, ReportTask,
    Task, Verdict, WaitReason,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{
    DependencyCommand, DependencyEdits, DependencyStatus, MAX_BRIEF_BYTES, Preflight, Service,
    ServiceError, State as EngineState,
    acp::{MintedSession, SessionAccess, WriteAccess},
    idle::IdleReport,
    now_ms,
    presentation::{HistoryEvent, RunView},
};

mod board;
mod github_accounts;
mod inbox;
pub(crate) mod mcp_tokens;
mod planner_actions;
pub(crate) mod planning;
pub(crate) mod settings;
pub(crate) mod task_list;
pub(crate) use board::Board;
pub use board::{router_with_board, router_with_board_and_t3_callers};
pub(crate) use settings::{CachedHost, RuntimeSettings};
pub(crate) use settings::{clear_claim, edit_registered_project, move_repository};
use task_list::{ListCard, list};

const DEFAULT_BODY_LIMIT: usize = 64 * 1024;
// A JSON escape can use six bytes for one brief byte. The ordinary limit covers metadata.
pub(crate) const BRIEF_BODY_LIMIT: usize = 6 * MAX_BRIEF_BYTES + DEFAULT_BODY_LIMIT;

fn card_wait(
    task: &Task,
    state: &EngineState,
    wait: Option<WaitReason>,
    has_archive_detail: bool,
) -> Result<Option<WaitReason>, ServiceError> {
    Ok(match wait {
        Some(WaitReason::ParentBindingBlocked) => wait,
        _ if has_archive_detail => Some(WaitReason::Stopping),
        Some(WaitReason::ExternalMergeBlocked) if task.hold().is_none() => wait,
        Some(WaitReason::WorkspaceUnknown | WaitReason::WorkspaceBlocked) => wait,
        Some(WaitReason::HostObservationBlocked | WaitReason::PreparingStalled)
            if !task.phase().is_terminal() =>
        {
            wait
        }
        _ if wait.is_none()
            && !task.phase().is_terminal()
            && state.has_preparing_stalled_shard(task)? =>
        {
            Some(WaitReason::PreparingStalled)
        }
        _ if task.run().is_some_and(nucleus_core::Run::revoked) => Some(WaitReason::Stopping),
        _ if task.phase() == Phase::Done => None,
        _ if task.hold().is_some() => Some(WaitReason::Hold),
        _ if task.operator_decline().is_some() => Some(WaitReason::OperatorDeclined),
        _ if task.question().is_some() => Some(WaitReason::Question),
        _ if wait.is_none() && task.waiting_on_base_fix().is_some() => {
            Some(WaitReason::BaseFixPending)
        }
        _ => wait,
    })
}

fn preparing_stalled_detail(
    state: &EngineState,
    id: &str,
    wait: Option<WaitReason>,
) -> Result<Option<&'static str>, ServiceError> {
    if wait != Some(WaitReason::PreparingStalled) {
        return Ok(None);
    }
    Ok(Some(if state.store.is_batch(id)? {
        "A shard run stayed in T3 preparing past the startup bound and is recovering."
    } else {
        "The run stayed in T3 preparing past the startup bound and is recovering."
    }))
}

fn board_wait_detail(detail: &crate::WaitDetail) -> Option<String> {
    match detail {
        crate::WaitDetail::BeforeSend(message) => *message,
        crate::WaitDetail::ConfirmingDelivery(message)
        | crate::WaitDetail::Observation(message) => Some(*message),
        crate::WaitDetail::Blocked(message)
        | crate::WaitDetail::SlotCap(message)
        | crate::WaitDetail::BaseFix(message)
        | crate::WaitDetail::GitHubRunners(message) => Some(message.as_str()),
        crate::WaitDetail::Profile { detail, .. } => Some(detail.as_str()),
        crate::WaitDetail::ProcessCheck(failure) => {
            return Some(crate::wait::process_check_detail(*failure));
        }
        crate::WaitDetail::Archive(_) | crate::WaitDetail::Prerequisites(_) => None,
    }
    .map(str::to_owned)
}

#[cfg(test)]
pub(crate) mod tests;

#[derive(Clone)]
pub(crate) struct Api {
    list_cards: Arc<tokio::sync::Mutex<HashMap<String, ListCard>>>,
    pub(crate) service: Arc<Service>,
    controllers: Arc<[ControllerEntry]>,
    t3_caller_key: Option<[u8; 32]>,
}

/// A controller key and the identity authenticated by that key.
#[derive(Clone)]
pub struct Controller {
    pub credential: [u8; 32],
    pub authority: Authority,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct ControllerScope {
    actor: Option<String>,
}

impl ControllerScope {
    pub(crate) fn actor(&self) -> Option<&str> {
        self.actor.as_deref()
    }

    pub(crate) fn task(
        &self,
        state: &EngineState,
        identity: &Identity,
    ) -> Result<(), ServiceError> {
        if let Some(actor) = self.actor() {
            if !state.verified_controller(actor) {
                return Err(ServiceError::PlannerAuthorityRefused);
            }
            let (id, _, _) = state
                .settings
                .project_for_task(identity)
                .ok_or(ServiceError::Project)?;
            state.settings.require_active_project(id)?;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct ControllerEntry {
    controller: Controller,
    scope: ControllerScope,
}

impl ControllerEntry {
    fn t3(actor: &str, credential: [u8; 32]) -> Self {
        Self {
            controller: Controller {
                credential,
                authority: Authority::Planner {
                    actor: actor.into(),
                },
            },
            scope: ControllerScope {
                actor: Some(actor.into()),
            },
        }
    }

    fn digest(&self) -> [u8; 32] {
        self.controller.digest()
    }

    fn extend(&self, request: &mut Request) {
        request
            .extensions_mut()
            .insert(self.controller.authority.clone());
        request.extensions_mut().insert(self.scope.clone());
        request
            .extensions_mut()
            .insert(ControllerDigest(self.digest()));
    }
}

impl Controller {
    fn digest(&self) -> [u8; 32] {
        let (role, actor): (&[u8], &str) = match &self.authority {
            Authority::Operator { actor } => (b"operator", actor),
            Authority::Planner { actor } => (b"planner", actor),
        };
        Sha256::new()
            .chain_update(self.credential)
            .chain_update(role)
            .chain_update(actor.as_bytes())
            .finalize()
            .into()
    }
}

#[derive(Clone)]
struct ControllerDigest([u8; 32]);

/// Bind the engine's JSON API and its revision stream. Task commands and
/// callbacks use separate credentials. Serve on the configured loopback address.
pub fn router(service: Arc<Service>, controllers: impl IntoIterator<Item = Controller>) -> Router {
    router_with_t3_callers(service, controllers, None)
}

/// Bind the API with the machine-local T3 CLI credential alongside the operator key.
pub fn router_with_t3_callers(
    service: Arc<Service>,
    controllers: impl IntoIterator<Item = Controller>,
    t3_caller_key: Option<[u8; 32]>,
) -> Router {
    routes(service, controllers, None, t3_caller_key)
}

fn routes(
    service: Arc<Service>,
    controllers: impl IntoIterator<Item = Controller>,
    board: Option<board::Board>,
    t3_caller_key: Option<[u8; 32]>,
) -> Router {
    let carriers = controllers
        .into_iter()
        .filter(|controller| matches!(controller.authority, Authority::Operator { .. }))
        .map(|controller| ControllerEntry {
            controller,
            scope: ControllerScope::default(),
        })
        .collect();
    let api = Api {
        list_cards: Arc::default(),
        service,
        controllers: carriers,
        t3_caller_key,
    };
    let controller = Router::new()
        .route("/v1/tasks", get(list))
        .route("/v1/idle", get(idle))
        .route("/v1/tasks/{id}/acp", post(bind_acp))
        .route("/v1/tasks/{id}/next", get(next))
        .route("/v1/health", get(settings::health))
        .merge(github_accounts::routes("/v1/settings/github-accounts"))
        .merge(mcp_tokens::routes("/v1/settings/mcp-tokens"))
        .route(
            "/v1/settings/{domain}",
            get(settings::get).put(settings::put),
        )
        .route(
            "/v1/settings/projects/{project}/clear-planner",
            post(settings::clear_planner),
        )
        .route("/v1/settings/projects/reassign", post(settings::reassign))
        .route(
            "/v1/settings/projects/{project}/removal",
            get(settings::preview_project_removal).post(settings::remove_project),
        )
        .route(
            "/v1/settings/profiles/pauses/{group}",
            put(settings::pause_group),
        )
        .route("/v1/settings/profiles/pauses", get(board::profile_usage))
        .route("/v1/events", get(events))
        .merge(planning::routes())
        .merge(planner_actions::routes())
        .route_layer(middleware::from_fn_with_state(api.clone(), authorize));
    let tasks = Router::new()
        .route("/v1/tasks/{id}", get(detail))
        .route("/v1/tasks/{id}/report", get(delivered_report))
        .route("/v1/tasks/{id}/history", get(history))
        .route("/v1/tasks/{id}/commands", post(command))
        .route("/v1/tasks/{id}/events", get(task_events))
        .route_layer(middleware::from_fn_with_state(api.clone(), authorize_task))
        .layer(middleware::from_fn(log_acp_error));
    let mut routes = controller
        .merge(tasks)
        .route("/v1/planning/claim", post(claim_planner))
        .route("/v1/planning/tell", post(tell))
        .route("/v1/tasks/{id}/watch", post(watch_task))
        .route("/v1/tasks/{id}/unwatch", post(unwatch_task))
        .merge(
            planner_actions::cleanup_routes().route_layer(middleware::from_fn_with_state(
                api.clone(),
                authorize_checkout_cleanup,
            )),
        )
        .route("/v1/tasks/{id}/watchers", get(watchers_task))
        .route(
            "/v1/runs/{task}/{instance}/watch",
            post(watch_task_by_ticket),
        )
        .route(
            "/v1/runs/{task}/{instance}/unwatch",
            post(unwatch_task_by_ticket),
        )
        .route(
            "/v1/runs/{task}/{instance}/watchers",
            post(watchers_task_by_ticket),
        )
        .route(
            "/v1/runs/{task}/{instance}/stage-report",
            post(stage_report_by_ticket),
        )
        .merge(inbox::routes().layer(middleware::from_fn(log_acp_error)))
        .merge(planning::report_lane_routes())
        .merge(crate::mcp::http::routes())
        .route("/v1/runs/{task}/{instance}/notice", post(worker_notice))
        .route(
            "/v1/runs/{task}/{instance}/papercut",
            post(papercut_by_ticket).layer(DefaultBodyLimit::max(planning::PLANNING_BODY_LIMIT)),
        )
        .route("/v1/runs/{task}/{instance}/report", post(report));
    if let Some(board) = board {
        routes = routes.merge(board.routes(&api));
    }
    routes
        .layer(DefaultBodyLimit::max(DEFAULT_BODY_LIMIT))
        .layer(middleware::from_fn_with_state(
            api.clone(),
            authorize_address,
        ))
        .with_state(api)
}

async fn log_acp_error(request: Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map_or("unknown", axum::extract::MatchedPath::as_str)
        .to_owned();
    let response = next.run(request).await;
    if !response.status().is_server_error() {
        return response;
    }
    let (parts, body) = response.into_parts();
    if let Ok(bytes) = axum::body::to_bytes(body, 1024 * 1024).await {
        let message = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "unreadable error response".into());
        service_log!(
            "acp route={route} status={} error={}",
            parts.status.as_u16(),
            message
        );
        Response::from_parts(parts, Body::from(bytes))
    } else {
        service_log!(
            "acp route={route} status={} error=unreadable error response",
            parts.status.as_u16()
        );
        Response::from_parts(parts, Body::empty())
    }
}

async fn claim_planner(
    State(api): State<Api>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let supplied = credential(&headers)?;
    let caller = request_controller(&api, &supplied, &headers).ok_or(ApiError::Unauthorized)?;
    tokio::spawn(async move { api.service.claim_planner(&caller.scope).await }).await??;
    Ok(Json(json!({"claimed": true})))
}

async fn tell(
    State(api): State<Api>,
    headers: HeaderMap,
    input: Result<Json<crate::tell::TellRequest>, JsonRejection>,
) -> Result<Json<crate::tell::TellResponse>, ApiError> {
    let supplied = credential(&headers)?;
    let caller = request_controller(&api, &supplied, &headers).ok_or(ApiError::Unauthorized)?;
    let input = body(input)?;
    Ok(Json(api.service.tell(&caller.scope, &input).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TicketTaskRequest {
    task: String,
}

async fn watch_task(
    State(api): State<Api>,
    Path(selector): Path<String>,
    headers: HeaderMap,
) -> Result<Json<crate::report_only::WatchResponse>, ApiError> {
    let caller = controller_caller(&api, &headers)?;
    Ok(Json(
        api.service
            .watch_for_caller(&caller.scope, &caller.controller.authority, &selector, true)
            .await?,
    ))
}

async fn unwatch_task(
    State(api): State<Api>,
    Path(selector): Path<String>,
    headers: HeaderMap,
) -> Result<Json<crate::report_only::WatchResponse>, ApiError> {
    let caller = controller_caller(&api, &headers)?;
    Ok(Json(
        api.service
            .watch_for_caller(
                &caller.scope,
                &caller.controller.authority,
                &selector,
                false,
            )
            .await?,
    ))
}

async fn watchers_task(
    State(api): State<Api>,
    Path(selector): Path<String>,
    headers: HeaderMap,
) -> Result<Json<crate::report_only::WatcherStatus>, ApiError> {
    let caller = controller_caller(&api, &headers)?;
    Ok(Json(
        api.service
            .watchers_for_caller(&caller.scope, &caller.controller.authority, &selector)
            .await?,
    ))
}

fn controller_caller(api: &Api, headers: &HeaderMap) -> Result<ControllerEntry, ApiError> {
    let supplied = credential(headers)?;
    request_controller(api, &supplied, headers).ok_or(ApiError::Unauthorized)
}

async fn watch_task_by_ticket(
    State(api): State<Api>,
    Path((task, instance)): Path<(String, String)>,
    headers: HeaderMap,
    input: Result<Json<TicketTaskRequest>, JsonRejection>,
) -> Result<Json<crate::report_only::WatchResponse>, ApiError> {
    let credential = credential(&headers)?;
    let input = body(input)?;
    Ok(Json(
        api.service
            .watch_with_ticket(&task, &instance, &credential, &input.task, true)
            .await
            .map_err(ticket_error)?,
    ))
}

async fn unwatch_task_by_ticket(
    State(api): State<Api>,
    Path((task, instance)): Path<(String, String)>,
    headers: HeaderMap,
    input: Result<Json<TicketTaskRequest>, JsonRejection>,
) -> Result<Json<crate::report_only::WatchResponse>, ApiError> {
    let credential = credential(&headers)?;
    let input = body(input)?;
    Ok(Json(
        api.service
            .watch_with_ticket(&task, &instance, &credential, &input.task, false)
            .await
            .map_err(ticket_error)?,
    ))
}

async fn watchers_task_by_ticket(
    State(api): State<Api>,
    Path((task, instance)): Path<(String, String)>,
    headers: HeaderMap,
    input: Result<Json<TicketTaskRequest>, JsonRejection>,
) -> Result<Json<crate::report_only::WatcherStatus>, ApiError> {
    let credential = credential(&headers)?;
    let input = body(input)?;
    Ok(Json(
        api.service
            .watchers_with_ticket(&task, &instance, &credential, &input.task)
            .await
            .map_err(ticket_error)?,
    ))
}

async fn stage_report_by_ticket(
    State(api): State<Api>,
    Path((task, instance)): Path<(String, String)>,
    headers: HeaderMap,
    input: Result<Json<TicketTaskRequest>, JsonRejection>,
) -> Result<Json<crate::stage_report::StageReport>, ApiError> {
    let credential = credential(&headers)?;
    let input = body(input)?;
    Ok(Json(
        api.service
            .stage_report_with_ticket(&task, &instance, &credential, &input.task)
            .await
            .map_err(ticket_error)?,
    ))
}

fn ticket_error(error: ServiceError) -> ApiError {
    match error {
        ServiceError::Core(nucleus_core::CommandError::InvalidReportCredential) => {
            ApiError::Unauthorized
        }
        other => other.into(),
    }
}

async fn authorize_address(
    State(api): State<Api>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let mut hosts = request.headers().get_all(HOST).iter();
    let host = hosts
        .next()
        .and_then(|host| host.to_str().ok())
        .ok_or(ApiError::Address)?;
    let address = api.service.callback;
    if hosts.next().is_some()
        || (host != address.to_string() && host != format!("localhost:{}", address.port()))
    {
        return Err(ApiError::Address);
    }
    let mut origins = request.headers().get_all(ORIGIN).iter();
    if let Some(origin) = origins.next()
        && (origins.next().is_some() || origin != &format!("http://{host}"))
    {
        return Err(ApiError::Address);
    }
    Ok(next.run(request).await)
}

async fn authorize(
    State(api): State<Api>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let supplied = credential(request.headers())?;
    let caller =
        request_controller(&api, &supplied, request.headers()).ok_or(ApiError::Unauthorized)?;
    reauthorize_controller(&api, &caller.scope).await?;
    caller.extend(&mut request);
    Ok(next.run(request).await)
}

async fn authorize_checkout_cleanup(
    State(api): State<Api>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let caller = controller_caller(&api, request.headers())?;
    api.service
        .authorize_checkout_cleanup(&caller.scope)
        .await?;
    caller.extend(&mut request);
    Ok(next.run(request).await)
}

fn controller<'a>(api: &'a Api, supplied: &[u8; 32]) -> Option<&'a ControllerEntry> {
    let mut matches = api
        .controllers
        .iter()
        .filter(|caller| bool::from(caller.controller.credential.ct_eq(supplied)));
    let caller = matches.next()?;
    matches.next().is_none().then_some(caller)
}

fn request_controller(
    api: &Api,
    supplied: &[u8; 32],
    headers: &HeaderMap,
) -> Option<ControllerEntry> {
    let mut callers = headers.get_all("x-nucleus-t3-caller").iter();
    let Some(actor) = callers.next() else {
        return controller(api, supplied).cloned();
    };
    let actor = actor.to_str().ok()?;
    let key = api.t3_caller_key?;
    if callers.next().is_some()
        || actor.is_empty()
        || actor.len() > 240
        || actor.trim() != actor
        || mcp_tokens::is_mcp_actor(actor)
        || !bool::from(key.ct_eq(supplied))
    {
        return None;
    }
    Some(ControllerEntry::t3(actor, key))
}

async fn reauthorize_controller(api: &Api, scope: &ControllerScope) -> Result<(), ServiceError> {
    let Some(actor) = scope.actor() else {
        return Ok(());
    };
    api.service.ensure_enrolled(actor).await
}

async fn session_controller(
    api: &Api,
    session: &nucleus_store::AcpSession,
) -> Option<ControllerEntry> {
    let digest = &session.controller;
    if let Some(thread) = &session.controller_thread {
        let caller = ControllerEntry::t3(thread, api.t3_caller_key?);
        return bool::from(caller.digest().ct_eq(digest)).then_some(caller);
    }
    // Sessions issued before the thread was stored can use the saved planner routes.
    if let Some(caller) = api
        .controllers
        .iter()
        .find(|caller| bool::from(caller.digest().ct_eq(digest)))
    {
        return controller(api, &caller.controller.credential).cloned();
    }
    let key = api.t3_caller_key?;
    let state = api.service.state.lock().await;
    state
        .enrolled_planners
        .keys()
        .map(String::as_str)
        .chain(
            state
                .settings
                .projects
                .iter()
                .flat_map(|registry| registry.projects.values())
                .flat_map(|project| &project.repositories)
                .flat_map(|repo| repo.planner_threads.iter().map(String::as_str)),
        )
        .map(|actor| ControllerEntry::t3(actor, key))
        .find(|caller| bool::from(caller.digest().ct_eq(digest)))
}

#[derive(Clone)]
struct SessionCredential {
    key: [u8; 32],
    controller: [u8; 32],
}

#[derive(Clone)]
struct TaskPath(String);

impl FromRequestParts<Api> for TaskPath {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, api: &Api) -> Result<Self, ApiError> {
        if let Some(task) = parts.extensions.get::<Self>() {
            return Ok(task.clone());
        }
        let Path(selector) = Path::<String>::from_request_parts(parts, api)
            .await
            .map_err(|_| ApiError::Invalid)?;
        if !selector.contains('#') {
            return Ok(Self(selector));
        }
        let scope = parts
            .extensions
            .get::<ControllerScope>()
            .ok_or(ApiError::Unauthorized)?;
        Ok(Self(
            api.service.resolve_task_reference(&selector, scope).await?,
        ))
    }
}

async fn authorize_task(
    State(api): State<Api>,
    Path(selector): Path<String>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let supplied = credential(request.headers())?;
    if let Some(caller) = request_controller(&api, &supplied, request.headers()) {
        reauthorize_controller(&api, &caller.scope).await?;
        caller.extend(&mut request);
        return Ok(next.run(request).await);
    }
    let access = if request.method() == Method::POST {
        SessionAccess::Write
    } else {
        SessionAccess::Read
    };
    let (id, session) = api
        .service
        .acp_credential(&selector, &supplied, access)
        .await
        .ok_or(ApiError::Unauthorized)?;
    let digest = session.controller;
    let scope = if matches!(access, SessionAccess::Write) {
        let caller = session_controller(&api, &session)
            .await
            .ok_or(ApiError::Unauthorized)?;
        caller.extend(&mut request);
        request.extensions_mut().insert(WriteAccess {
            credential: supplied,
            controller: digest,
        });
        caller.scope
    } else {
        // The task parent's reader has no issuing controller. Every other
        // reader also proves the controller which issued it.
        let scope = if digest == [0; 32] {
            ControllerScope::default()
        } else {
            session_controller(&api, &session)
                .await
                .ok_or(ApiError::Unauthorized)?
                .scope
        };
        request.extensions_mut().insert(scope.clone());
        request.extensions_mut().insert(SessionCredential {
            key: supplied,
            controller: digest,
        });
        scope
    };
    reauthorize_controller(&api, &scope).await?;
    if selector.contains('#') {
        // A task session proves its bound ID. Resolve the selector in its
        // controller's scope before handing that ID to the route.
        let resolved = api
            .service
            .resolve_task_reference(&selector, &scope)
            .await
            .map_err(|_| ApiError::Unauthorized)?;
        if resolved != id {
            return Err(ApiError::Unauthorized);
        }
    }
    request.extensions_mut().insert(TaskPath(id));
    Ok(next.run(request).await)
}

async fn bind_acp(
    State(api): State<Api>,
    TaskPath(id): TaskPath,
    Extension(ControllerDigest(controller)): Extension<ControllerDigest>,
    Extension(scope): Extension<ControllerScope>,
) -> Result<Json<MintedSession>, ApiError> {
    Ok(Json(api.service.bind_acp(&id, controller, &scope).await?))
}

fn run_api_error(error: ServiceError) -> ApiError {
    match error {
        ServiceError::Missing
        | ServiceError::Project
        | ServiceError::Core(nucleus_core::CommandError::InvalidReportCredential) => {
            ApiError::Unauthorized
        }
        error => error.into(),
    }
}

async fn report(
    State(api): State<Api>,
    Path((task, instance)): Path<(String, String)>,
    headers: HeaderMap,
    report: Result<Json<Report>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let credential = credential(&headers)?;
    let report = body(report)?;
    api.service
        .report(&task, &instance, &credential, report)
        .await
        .map_err(run_api_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn worker_notice(
    State(api): State<Api>,
    Path((task, instance)): Path<(String, String)>,
    headers: HeaderMap,
    input: Result<Json<crate::tell::TellRequest>, JsonRejection>,
) -> Result<Json<crate::tell::TellResponse>, ApiError> {
    let credential = credential(&headers)?;
    let input = body(input)?;
    Ok(Json(
        api.service
            .worker_notice(&task, &instance, &credential, &input)
            .await
            .map_err(run_api_error)?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PapercutRequest {
    title: String,
    body: String,
}

async fn papercut_by_ticket(
    State(api): State<Api>,
    Path((task, instance)): Path<(String, String)>,
    headers: HeaderMap,
    input: Result<Json<PapercutRequest>, JsonRejection>,
) -> Result<
    (
        StatusCode,
        Json<planning::LabeledItem<nucleus_store::planning::Item>>,
    ),
    ApiError,
> {
    let credential = credential(&headers)?;
    let input = body(input)?;
    let (item, author_label, replayed) = api
        .service
        .add_run_papercut(&task, &instance, &credential, input.title, input.body)
        .await
        .map_err(run_api_error)?;
    let status = if replayed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(planning::LabeledItem { item, author_label })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Admission {
    repository: Option<String>,
    id: String,
    reference: String,
    brief: String,
    manifest: Option<nucleus_core::batch::Manifest>,
}

async fn admit(
    State(api): State<Api>,
    Extension(authority): Extension<Authority>,
    Extension(scope): Extension<ControllerScope>,
    request: Request,
) -> Result<(StatusCode, Json<Summary>), ApiError> {
    let input: Admission = planning_json(request, &api).await?;
    let warning = crate::planning::report_only_admission_warning(&input.brief);
    let task = api
        .service
        .add_planned_task(
            None,
            crate::planning::TaskAdmission {
                repository: input.repository,
                lane: None,
                id: Some(input.id),
                reference: Some(input.reference),
                brief: input.brief,
                review: None,
                author_declaration: None,
                planning_commit: None,
                manifest: input.manifest,
            },
            &authority,
            &scope,
        )
        .await?;
    let mut summary = summary_after(&api.service, &task, &scope, &authority).await?;
    summary.warning = warning.map(str::to_owned);
    Ok((StatusCode::CREATED, Json(summary)))
}

async fn detail(
    State(api): State<Api>,
    TaskPath(id): TaskPath,
    Extension(scope): Extension<ControllerScope>,
    authority: Option<Extension<Authority>>,
    credential: Option<Extension<SessionCredential>>,
) -> Result<Json<Detail>, ApiError> {
    let state = if credential.is_some() {
        api.service.state.lock_for_detail().await
    } else {
        api.service.state.lock().await
    };
    let row = api.service.lookup(&state, &id)?;
    scope.task(&state, row.task.identity())?;
    let task = &row.task;
    let activity = state.activity.get(&id);
    let transcript = Some(crate::presentation::TranscriptRequest {
        activity: crate::presentation::run_activity(&row, activity)
            .map(|activity| activity.label.as_str()),
    });
    let batch = crate::batch::projection(&state, &id)?;
    let summary = Summary::read(
        &row,
        &state,
        &scope,
        authority.as_deref(),
        &batch,
        transcript,
    )?;
    let run = RunView::read(&row, activity, summary.card.lifecycle.review_round);
    let parent_hold = if credential.is_some() {
        api.service.acp_turn_view(&state, &row)?
    } else {
        None
    };
    // Clients that predate the exact-prompt match read this hint instead.
    let active_child = parent_hold.is_some() && api.service.shows_active_role(&state, &row.task);
    // The native host supports a plan that is updated across role turns.
    let plan_scope_id = credential.is_some().then_some("task-lifecycle");
    Ok(Json(Detail {
        created_at_ms: summary.card.created_at_ms,
        summary,
        brief: task.brief().clone(),
        operator_inbox: api.service.uses_operator_inbox(),
        plan_scope_id,
        parent_hold,
        active_child,
        source: state.store.task_source(&id)?,
        verdict: task.verdict().cloned(),
        report: task.report_task().map(ReportView::from),
        critical_review_fallbacks: state.store.critical_review_fallbacks(&id)?,
        shared_model: state.store.last_shared_model(&id)?,
        allowance: state.allowance_view(task)?,
        run,
        shards: batch.shards,
    }))
}

async fn delivered_report(
    State(api): State<Api>,
    TaskPath(id): TaskPath,
    Extension(scope): Extension<ControllerScope>,
) -> Result<Json<Value>, ApiError> {
    let state = api.service.state.lock().await;
    let row = api.service.lookup(&state, &id)?;
    scope.task(&state, row.task.identity())?;
    let report = row
        .task
        .report_task()
        .ok_or_else(|| ServiceError::ReportInput("Task has no delivered report.".into()))?;
    let delivery = report
        .delivery
        .as_ref()
        .ok_or_else(|| ServiceError::ReportInput("Task has no delivered report.".into()))?;
    let lane = if let Some(artifact) = &delivery.artifact {
        let lane = state
            .store
            .lane_version(&report.project, &artifact.key, artifact.version)?
            .filter(|lane| lane.artifact() == *artifact)
            .ok_or_else(|| {
                ServiceError::ReportInput(
                    "Delivered lane version is unavailable or its digest does not match.".into(),
                )
            })?;
        Some(lane)
    } else {
        None
    };
    Ok(Json(json!({"delivery": delivery, "lane": lane})))
}

pub(crate) async fn task_detail_for(
    service: &Service,
    id: &str,
    scope: &ControllerScope,
    authority: Option<&Authority>,
) -> Result<Detail, ServiceError> {
    let state = service.state.lock().await;
    let row = service.lookup(&state, id)?;
    scope.task(&state, row.task.identity())?;
    let task = &row.task;
    let activity = state.activity.get(id);
    let transcript = Some(crate::presentation::TranscriptRequest {
        activity: crate::presentation::run_activity(&row, activity)
            .map(|activity| activity.label.as_str()),
    });
    let batch = crate::batch::projection(&state, id)?;
    let summary = Summary::read(&row, &state, scope, authority, &batch, transcript)?;
    let run = RunView::read(&row, activity, summary.card.lifecycle.review_round);
    Ok(Detail {
        created_at_ms: summary.card.created_at_ms,
        summary,
        brief: task.brief().clone(),
        operator_inbox: service.uses_operator_inbox(),
        plan_scope_id: None,
        parent_hold: None,
        active_child: false,
        source: state.store.task_source(id)?,
        verdict: task.verdict().cloned(),
        report: task.report_task().map(ReportView::from),
        critical_review_fallbacks: state.store.critical_review_fallbacks(id)?,
        shared_model: state.store.last_shared_model(id)?,
        allowance: state.allowance_view(task)?,
        run,
        shards: batch.shards,
    })
}

pub(crate) async fn task_next_for(
    service: &Service,
    id: &str,
    scope: &ControllerScope,
    authority: &Authority,
) -> Result<NextView, ServiceError> {
    let state = service.state.lock().await;
    let row = service.lookup(&state, id)?;
    scope.task(&state, row.task.identity())?;
    let mut view = next_view(
        &row,
        &state,
        scope,
        authority,
        service.uses_operator_inbox(),
    )?;
    let may_command = state.command_authority(authority).is_ok();
    if may_command && service.done_needs_proof(&state, &row, authority) {
        view.commands.push(CommandView {
            name: "done",
            preflight: CommandReadiness::Pending,
            phase: None,
        });
    }
    drop(state);
    if may_command
        && let Ok(Some(standing)) = service
            .merge_hold_standing(&row.task, &Command::Release, authority)
            .await
        && standing.is_current(&*service.state.lock().await, &row.task, authority)
    {
        for command in &mut view.commands {
            if command.name == "release" {
                command.preflight = CommandReadiness::Ready;
            }
        }
    }
    if may_command && row.task.can_declare_author_models() {
        view.commands.push(CommandView {
            name: "declare_author_models",
            preflight: CommandReadiness::Ready,
            phase: None,
        });
    }
    Ok(view)
}

async fn next(
    State(api): State<Api>,
    Extension(authority): Extension<Authority>,
    Extension(scope): Extension<ControllerScope>,
    TaskPath(id): TaskPath,
) -> Result<Json<NextView>, ApiError> {
    Ok(Json(
        task_next_for(&api.service, &id, &scope, &authority).await?,
    ))
}

fn next_view(
    row: &nucleus_store::TaskRow,
    state: &EngineState,
    scope: &ControllerScope,
    authority: &Authority,
    inbox_enabled: bool,
) -> Result<NextView, ServiceError> {
    let task = &row.task;
    let id = &task.identity().id;
    let batch = crate::batch::projection(state, &row.task.identity().id)?;
    let summary = Summary::read(row, state, scope, Some(authority), &batch, None)?;
    let dependency_edits = summary.dependency_edits;
    let mut commands = command_options(
        task,
        authority,
        &state.command_observation(row),
        state,
        inbox_enabled,
    );
    if state.recheckable(task) && state.command_authority(authority).is_ok() {
        commands.push(CommandView {
            name: "recheck",
            preflight: CommandReadiness::Ready,
            phase: None,
        });
    }
    if state.can_change_queue_priority(task) && state.command_authority(authority).is_ok() {
        commands.push(CommandView {
            name: if task.queue_priority().is_promoted() {
                "demote"
            } else {
                "promote"
            },
            preflight: CommandReadiness::Ready,
            phase: None,
        });
    }
    commands.push(CommandView {
        name: "set_dependencies",
        preflight: if dependency_edits.set_dependencies || dependency_edits.set_prerequisite_wait {
            CommandReadiness::Ready
        } else {
            CommandReadiness::Unavailable
        },
        phase: None,
    });
    if summary.dependency_status.blocking {
        for command in &mut commands {
            if command.name == "done"
                || matches!(
                    command.phase,
                    Some(Phase::Merging | Phase::Closing | Phase::Done)
                )
            {
                command.preflight = CommandReadiness::Unavailable;
            }
        }
    }
    let caller_thread = scope.actor().or(match authority {
        Authority::Planner { actor } => Some(actor.as_str()),
        Authority::Operator { .. } => None,
    });
    let store = &state.store;
    let (count, watching) = store.watcher_summary(id, caller_thread)?;
    let checkout_cleanup =
        if task.phase().is_terminal() && store.checkout_cleanup_resolution(id)?.is_none() {
            store
                .checkout_cleanup(id)?
                .map(|cleanup| crate::checkout_cleanup::cleanup_view(row, cleanup, None))
        } else {
            None
        };
    Ok(NextView {
        last_provider_limit: task.threads().last_provider_limit.clone(),
        shared_model: store.last_shared_model(id)?,
        profile_reselections: crate::profiles::profile_reselections(task, state),
        version: row.version,
        phase: summary.card.phase,
        queue_priority: summary.card.queue_priority,
        state_label: summary.card.state_label,
        state_since_ms: summary.card.state_since_ms,
        hold: task.hold().or(task.merge_hold()).cloned(),
        merge_hold: task.merge_hold().map(MergeHoldView::from),
        wait: summary.card.wait,
        wait_detail: summary.card.wait_detail,
        attention: summary.card.attention,
        next_check_at: summary.next_check_at,
        answer_form: task
            .question()
            .filter(|_| commands.iter().any(|command| command.name == "answer"))
            .and_then(Question::answer_form),
        question: summary.card.question,
        checkout_cleanup,
        critical_review_fallbacks: store.critical_review_fallbacks(id)?,
        allowance: state.allowance_view(task)?,
        dependency_status: summary.dependency_status,
        dependency_edits,
        batch: batch.summary,
        shards: batch.shards,
        watchers: crate::report_only::WatcherSummary { count, watching },
        commands,
    })
}

fn command_options(
    task: &Task,
    authority: &Authority,
    observation: &Observation,
    state: &EngineState,
    inbox_enabled: bool,
) -> Vec<CommandView> {
    let mut commands = vec![
        ("cancel", Command::Cancel),
        ("amend", Command::Amend(task.brief().text.clone())),
        if task.hold().is_some() || task.merge_hold().is_some() {
            ("release", Command::Release)
        } else {
            ("hold", Command::Hold(String::new()))
        },
    ];
    // A dirty review is answered by its own command, so it has no answer here.
    let answer_for = |question: &Question| match question {
        Question::Retry { .. }
        | Question::Repair(Repair::MergeUnanswered | Repair::MergeReceiptContradicted) => {
            Some(Answer::Retry)
        }
        Question::Work { .. } | Question::Repair(_) => Some(Answer::Work("Continue work".into())),
        Question::DirtyReview { .. } => None,
        Question::Allowance { .. } => Some(Answer::Extend),
        Question::Accept { head } | Question::BatchExceptions { head, .. } => {
            Some(Answer::Accept {
                head: head.clone(),
                reason: "Accept verified source".into(),
            })
        }
    };
    if let Some(question) = task.question()
        && let Some(answer) = answer_for(question)
        && task.operator_decline().is_none()
        && !(inbox_enabled && task.operator_question().is_some())
    {
        commands.push(("answer", Command::Answer(answer)));
    }
    let check = |command| match state.preflight(
        &mut task.clone(),
        (authority, false),
        observation,
        command,
    ) {
        Ok(Preflight::Ready) => CommandReadiness::Ready,
        Ok(Preflight::NeedsHead) => CommandReadiness::Pending,
        Err(_) => CommandReadiness::Unavailable,
    };
    if matches!(
        task.phase(),
        Phase::ReportReady | Phase::Blocked | Phase::Error
    ) {
        commands.push((
            "move_work",
            Command::MoveWork {
                instruction: "Return report to work".into(),
            },
        ));
    }
    if task.phase() == Phase::ReportReady
        && let Some(artifact) = task
            .report_task()
            .and_then(|report| report.delivery.as_ref())
            .and_then(|delivery| delivery.artifact.as_ref())
    {
        // The real command rechecks the caller's version, forge and participant custody.
        commands.push((
            "done",
            Command::Complete {
                version: 0,
                artifact: artifact.clone(),
                reason: "Accept report".into(),
            },
        ));
    }
    let moves = [
        Phase::Queued,
        Phase::Working,
        Phase::Reviewing,
        Phase::Merging,
        Phase::Closing,
        Phase::Done,
        Phase::Cancelled,
    ];
    moves
        .into_iter()
        .map(|phase| CommandView {
            name: "move",
            preflight: check(if phase == Phase::Working && task.report_task().is_none() {
                Command::MoveWork {
                    instruction: "Continue work".into(),
                }
            } else {
                Command::Move(phase)
            }),
            phase: Some(phase),
        })
        .chain(commands.into_iter().map(|(name, command)| CommandView {
            name,
            preflight: match check(command) {
                CommandReadiness::Ready if name == "done" => CommandReadiness::Pending,
                availability => availability,
            },
            phase: None,
        }))
        .collect()
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum TaskCommand {
    Recheck(Recheck),
    DelegatedRelease {
        release: crate::planner_action::MergeHoldReleaseRequest,
    },
    DelegatedAmend {
        amend_hold: crate::planner_action::MergeHoldAmendRequest,
    },
    QueuePriority(QueuePriorityCommand),
    VersionedAmend(VersionedAmend),
    DeclareAuthorModels {
        #[serde(rename = "declareAuthorModels")]
        models: Vec<String>,
        relayed: Option<String>,
    },
    Lifecycle(Command),
    Dependency(DependencyCommand),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum QueuePriorityCommand {
    Promote(()),
    Demote(()),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recheck {
    recheck: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VersionedAmend {
    amend: String,
    brief_version: u64,
}

#[expect(
    clippy::too_many_lines,
    reason = "dispatch the authenticated task command variants together"
)]
async fn command(
    State(api): State<Api>,
    Extension(authority): Extension<Authority>,
    Extension(scope): Extension<ControllerScope>,
    TaskPath(id): TaskPath,
    session: Option<Extension<WriteAccess>>,
    Query(shard_query): Query<ShardQuery>,
    mut request: Request,
) -> Result<Response, ApiError> {
    // Measure the raw body, including JSON escapes and whitespace, during the same extraction.
    let size = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&size);
    let incoming = std::mem::take(request.body_mut());
    *request.body_mut() = Body::from_stream(incoming.into_data_stream().inspect_ok(move |chunk| {
        counted.fetch_add(chunk.len(), Ordering::Relaxed);
    }));
    let mut input: serde_json::Value = brief_json(request, &api).await?;
    let (input, shard) = parse_shard_command(&mut input, shard_query.shard)?;
    if size.load(Ordering::Relaxed) > DEFAULT_BODY_LIMIT
        && !matches!(
            &input,
            TaskCommand::Lifecycle(Command::Amend(_))
                | TaskCommand::VersionedAmend(_)
                | TaskCommand::DelegatedAmend { .. }
        )
    {
        return Err(ApiError::Invalid);
    }
    if shard.is_some()
        && !matches!(
            &input,
            TaskCommand::Recheck(_)
                | TaskCommand::Lifecycle(
                    Command::Answer(_) | Command::Move(_) | Command::MoveWork { .. }
                )
        )
    {
        return Err(ApiError::Invalid);
    }
    let mut changed = None;
    let dependency_effect = matches!(
        &input,
        TaskCommand::Dependency(DependencyCommand::ApplyDependencies { .. })
    );
    let row = match input {
        TaskCommand::DelegatedRelease { release } => {
            if session.is_some() {
                return Err(ApiError::Unauthorized);
            }
            let service = api.service.clone();
            let scope = scope.clone();
            let id = id.clone();
            let result = tokio::spawn(async move {
                service
                    .release_operator_merge_hold_for_planner(&id, &scope, release)
                    .await
            })
            .await??;
            changed = Some(result.changed);
            result.row
        }
        TaskCommand::DelegatedAmend { amend_hold } => {
            if session.is_some() {
                return Err(ApiError::Unauthorized);
            }
            let service = api.service.clone();
            let scope = scope.clone();
            let id = id.clone();
            let result = tokio::spawn(async move {
                service
                    .amend_operator_merge_hold_for_planner(&id, &scope, amend_hold)
                    .await
            })
            .await??;
            changed = Some(result.changed);
            result.row
        }
        TaskCommand::Recheck(input) => {
            api.service
                .batch_recheck(
                    &id,
                    shard,
                    input.recheck,
                    &authority,
                    session.as_deref(),
                    &scope,
                )
                .await?
        }
        TaskCommand::QueuePriority(input) => {
            let priority = match input {
                QueuePriorityCommand::Promote(()) => QueuePriority::Promoted,
                QueuePriorityCommand::Demote(()) => QueuePriority::Normal,
            };
            api.service
                .set_queue_priority(&id, priority, &authority, session.as_deref(), &scope)
                .await?
        }
        TaskCommand::Lifecycle(command) => {
            if matches!(
                command,
                Command::Answer(_) | Command::Move(_) | Command::MoveWork { .. }
            ) {
                api.service
                    .batch_command(&id, shard, &authority, command, session.as_deref(), &scope)
                    .await?
            } else {
                if shard.is_some() {
                    return Err(ApiError::Invalid);
                }
                api.service
                    .command_with_session(
                        &id,
                        &authority,
                        command,
                        None,
                        session.as_deref(),
                        &scope,
                    )
                    .await?
            }
        }
        TaskCommand::VersionedAmend(input) => {
            api.service
                .command_with_session(
                    &id,
                    &authority,
                    Command::Amend(input.amend),
                    Some(input.brief_version),
                    session.as_deref(),
                    &scope,
                )
                .await?
        }
        TaskCommand::DeclareAuthorModels { models, relayed } => {
            api.service
                .declare_author_models(&id, models, relayed, &authority, session.as_deref(), &scope)
                .await?
        }
        TaskCommand::Dependency(command) => {
            api.service
                .command_dependencies_in_scope(&id, &authority, command, session.as_deref(), &scope)
                .await?
        }
    };
    let mut summary =
        serde_json::to_value(summary_after(&api.service, &row, &scope, &authority).await?)
            .map_err(|_| ApiError::Invalid)?;
    if let Some(changed) = changed {
        summary["changed"] = json!(changed);
    }
    if dependency_effect {
        summary["effect"] = json!(if row.task.dispatch_started() {
            "post-dispatch wait"
        } else {
            "dependencies replaced before dispatch"
        });
    }
    Ok(Json(summary).into_response())
}

fn parse_shard_command(
    input: &mut serde_json::Value,
    query_shard: Option<i64>,
) -> Result<(TaskCommand, Option<i64>), ApiError> {
    let shard = input
        .as_object_mut()
        .and_then(|object| object.remove("shard"))
        .map(serde_json::from_value::<i64>)
        .transpose()
        .map_err(|_| ApiError::Invalid)?;
    if shard.is_some() && query_shard.is_some() && shard != query_shard {
        return Err(ApiError::Invalid);
    }
    if let Some(object) = input.as_object_mut() {
        // `complete` is the engine's internal name for done, and
        // `set_prerequisite_wait` is still a live dependency variant. Refuse
        // both body keys so a retired caller cannot reach those commands.
        if object.contains_key("complete") {
            return Err(ApiError::Retired("Use done."));
        }
        if object.contains_key("set_prerequisite_wait") {
            return Err(ApiError::Retired("Use set_dependencies."));
        }
        if object
            .get("declareAuthorModels")
            .is_some_and(|value| value.is_object() || value.is_string())
        {
            return Err(ApiError::Retired(
                "Send declareAuthorModels as a list of provider/model strings.",
            ));
        }
        if let Some(done) = object.get("done")
            && done.get("version").is_some()
        {
            let report = object.remove("done").ok_or(ApiError::Invalid)?;
            object.insert("complete".into(), report);
        }
        if object
            .get("amend")
            .is_some_and(serde_json::Value::is_object)
        {
            let amend = object.remove("amend").ok_or(ApiError::Invalid)?;
            object.insert("amend_hold".into(), amend);
        }
        if let Some(deps) = object.remove("set_dependencies") {
            object.insert("apply_dependencies".into(), deps);
        }
    }
    let command = serde_json::from_value(std::mem::take(input)).map_err(|_| ApiError::Invalid)?;
    Ok((command, shard.or(query_shard)))
}

#[derive(Deserialize)]
struct ShardQuery {
    shard: Option<i64>,
}

#[derive(Deserialize)]
struct Page {
    before: Option<i64>,
    limit: Option<u32>,
}

async fn history(
    State(api): State<Api>,
    TaskPath(id): TaskPath,
    Extension(scope): Extension<ControllerScope>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<HistoryEvent>>, ApiError> {
    Ok(Json(
        api.service
            .history_in_scope(&id, page.before, page.limit.unwrap_or(30), &scope)
            .await?
            .into_iter()
            .map(HistoryEvent::from)
            .collect(),
    ))
}

#[derive(Deserialize)]
struct Window {
    hours: Option<u32>,
}

async fn idle(
    State(api): State<Api>,
    Extension(scope): Extension<ControllerScope>,
    Query(window): Query<Window>,
) -> Result<Json<IdleReport>, ApiError> {
    Ok(Json(
        api.service
            .idle_report(window.hours.unwrap_or(24), &scope)
            .await?,
    ))
}

async fn events(
    State(api): State<Api>,
    Extension(project): Extension<ControllerScope>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    invalidations(api.service, None, project)
}

async fn task_events(
    State(api): State<Api>,
    TaskPath(id): TaskPath,
    Extension(project): Extension<ControllerScope>,
    credential: Option<Extension<SessionCredential>>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    {
        let state = api.service.state.lock().await;
        let row = api.service.lookup(&state, &id)?;
        project.task(&state, row.task.identity())?;
    }
    Ok(invalidations(
        api.service,
        Some((id, credential.map(|Extension(key)| key))),
        project,
    ))
}

async fn task_visible(service: &Service, project: &ControllerScope, task: &str) -> bool {
    if project.actor().is_none() {
        return true;
    }
    let state = service.state.lock().await;
    service
        .lookup(&state, task)
        .is_ok_and(|row| project.task(&state, row.task.identity()).is_ok())
}

fn invalidations(
    service: Arc<Service>,
    scope: Option<(String, Option<SessionCredential>)>,
    project: ControllerScope,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    Sse::new(invalidation_events(service, scope, project)).keep_alive(KeepAlive::default())
}

async fn acp_hold_expiry(service: &Service, scope: Option<&(String, Option<SessionCredential>)>) {
    if let Some((id, Some(_))) = scope {
        let state = service.state.lock().await;
        let deadline = service.lookup(&state, id).ok().and_then(|row| {
            (state.role_observation(&row.task) != Some(nucleus_core::RunState::Running))
                .then(|| crate::acp::run_hold_deadline(&row))
                .flatten()
        });
        drop(state);
        if let Some(delay) = deadline
            .and_then(|until| until.checked_sub(now_ms()))
            .filter(|&delay| delay > 0)
        {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            return;
        }
    }
    std::future::pending::<()>().await;
}

fn invalidation_events(
    service: Arc<Service>,
    scope: Option<(String, Option<SessionCredential>)>,
    project: ControllerScope,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let projects = service.project_changes.subscribe();
    let settings = service.settings_changes.subscribe();
    stream::unfold(
        (
            service.changes(),
            projects,
            settings,
            service,
            scope,
            project,
            true,
        ),
        |(mut receiver, mut projects, mut settings, service, scope, project, first)| async move {
            let event = if first {
                Event::default().event("refresh").data("{}")
            } else {
                loop {
                    let change = tokio::select! {
                        result = receiver.recv() => result,
                        () = acp_hold_expiry(&service, scope.as_ref()) => break Event::default().event("refresh").data("{}"),
                        Ok(()) = projects.changed() => break Event::default().event("refresh").data("{}"),
                        Ok(()) = settings.changed(), if scope.is_some() => {
                            break Event::default().event("refresh").data("{}");
                        }
                    };
                    match change {
                        Ok(change)
                            if scope
                                .as_ref()
                                .is_none_or(|(task, _)| *task == change.task_id)
                                && task_visible(&service, &project, &change.task_id).await =>
                        {
                            break Event::default()
                                .event("invalidate")
                                .json_data(change)
                                .ok()?;
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            break Event::default().event("refresh").data("{}");
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                    }
                }
            };
            if let Some((id, credential)) = &scope {
                if !task_visible(&service, &project, id).await {
                    return None;
                }
                if let Some(credential) = credential
                    && service.acp_reader(id, &credential.key).await != Some(credential.controller)
                {
                    return None;
                }
            }
            Some((
                Ok(event),
                (receiver, projects, settings, service, scope, project, false),
            ))
        },
    )
}

pub(crate) async fn summary_after(
    service: &Service,
    row: &nucleus_store::TaskRow,
    scope: &ControllerScope,
    authority: &Authority,
) -> Result<Summary, ServiceError> {
    let state = service.state.lock().await;
    let row = service.lookup(&state, &row.task.identity().id)?;
    scope.task(&state, row.task.identity())?;
    let batch = crate::batch::projection(&state, &row.task.identity().id)?;
    Summary::read(&row, &state, scope, Some(authority), &batch, None)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Summary<C = Card> {
    #[serde(flatten)]
    pub(crate) card: C,
    pub(crate) next_check_at: Option<u64>,
    pub(crate) dependency_status: DependencyStatus,
    pub(crate) dependency_edits: DependencyEdits,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) warning: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Card {
    pub(crate) identity: Identity,
    pub(crate) title: String,
    pub(crate) number: Option<i64>,
    pub(crate) reference: String,
    pub(crate) version: i64,
    pub(crate) phase: Phase,
    pub(crate) queue_priority: QueuePriority,
    pub(crate) state_label: String,
    pub(crate) state_since_ms: Option<u64>,
    pub(crate) latest_event_at_ms: Option<u64>,
    #[serde(skip)]
    created_at_ms: Option<u64>,
    pub(crate) wait: Option<WaitReason>,
    pub(crate) wait_detail: Option<String>,
    pub(crate) attention: crate::attention::TaskAttention,
    pub(crate) lifecycle: nucleus_core::acp::lifecycle::Lifecycle,
    pub(crate) question: Option<Question>,
    pub(crate) hold: Option<Hold>,
    pub(crate) pull_request: Option<PullRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    batch: Option<crate::batch::BatchSummary>,
}

impl Summary {
    fn read(
        row: &nucleus_store::TaskRow,
        state: &EngineState,
        scope: &ControllerScope,
        authority: Option<&Authority>,
        batch: &crate::batch::BatchProjection,
        transcript: Option<crate::presentation::TranscriptRequest<'_>>,
    ) -> Result<Self, ServiceError> {
        let dependency_status = DependencyStatus::read(state, row, scope)?;
        let dependency_edits =
            DependencyEdits::read(state, &row.task, authority, &dependency_status);
        let inputs = CardInputs::read(row, state, dependency_status.blocking)?;
        let card = Card::read(row, state, &inputs, batch, transcript)?;
        Ok(Self {
            next_check_at: card.next_check_at(row, state),
            card,
            dependency_status,
            dependency_edits,
            warning: None,
        })
    }
}

#[derive(PartialEq, Eq)]
struct CardInputs {
    observed_wait: Option<crate::TaskWait>,
    dependencies_block: bool,
    state_label: String,
    attention: crate::attention::TaskAttention,
}

impl CardInputs {
    fn read(
        row: &nucleus_store::TaskRow,
        state: &EngineState,
        dependencies_block: bool,
    ) -> Result<Self, ServiceError> {
        let task = &row.task;
        let observed_wait = state.waits.get(&task.identity().id).cloned();
        let wait = state.effective_wait(task)?;
        let detail = observed_wait.as_ref().and_then(|wait| wait.detail.as_ref());
        Ok(Self {
            state_label: state.display_state_label(task, wait, detail)?,
            observed_wait,
            dependencies_block,
            attention: state.task_attention_with_dependencies(row, || Ok(dependencies_block))?,
        })
    }
}

impl Card {
    fn unreadable(row: &nucleus_store::UnreadableTask) -> Self {
        Self {
            identity: row.identity.clone(),
            number: row.number,
            reference: row.reference.clone(),
            version: row.version,
            phase: Phase::Error,
            queue_priority: QueuePriority::Normal,
            title: "Unreadable task".into(),
            state_label: "Error".into(),
            attention: crate::attention::TaskAttention::Attention,
            wait_detail: Some(
                "Stored task failed validation. Restore it from a verified backup.".into(),
            ),
            wait: None,
            state_since_ms: None,
            latest_event_at_ms: None,
            created_at_ms: None,
            lifecycle: nucleus_core::acp::lifecycle::Lifecycle {
                steps: Vec::new(),
                admitted_at_ms: None,
                finished_at_ms: None,
                review_round: None,
                worker: None,
                reviewer: None,
                transcript: None,
            },
            question: None,
            hold: None,
            pull_request: None,
            batch: None,
        }
    }

    fn read(
        row: &nucleus_store::TaskRow,
        state: &EngineState,
        inputs: &CardInputs,
        batch: &crate::batch::BatchProjection,
        transcript: Option<crate::presentation::TranscriptRequest<'_>>,
    ) -> Result<Self, ServiceError> {
        let task = &row.task;
        let id = &task.identity().id;
        let observed = inputs.observed_wait.as_ref();
        let reason = observed.and_then(|wait| wait.reason);
        let detail = observed.and_then(|wait| wait.detail.as_ref());
        let wait = state.effective_wait(task)?;
        let times = state.store.board_times(id)?;
        let created_at_ms = times.admitted;
        let fixed = crate::titles::task_label_from_facts(task);
        let state_since_ms = times
            .since
            .filter(|_| fixed.is_some() || observed.is_some_and(|wait| wait.timed));
        let state_label = inputs.state_label.clone();
        let archive_detail = match detail {
            Some(crate::WaitDetail::Archive(message)) if task.phase().is_terminal() => {
                Some(message.as_str())
            }
            _ => None,
        };
        let fallback_cleanup_detail = if archive_detail.is_none() {
            fallback_cleanup_detail(task, state)?
        } else {
            None
        };
        let archive_detail = archive_detail.or(fallback_cleanup_detail.as_deref());
        let wait = card_wait(task, state, wait, archive_detail.is_some())?;
        let merge_hold = task
            .merge_hold()
            .filter(|_| wait == Some(WaitReason::MergeHold));
        let prerequisite_detail = if wait == Some(WaitReason::Prerequisite) {
            state.prerequisite_detail(task)?
        } else {
            None
        };
        let base_fix_detail = (wait == Some(WaitReason::BaseFixPending))
            .then(|| crate::wait::base_fix_wait_detail(task))
            .flatten();
        let batch_exception_detail =
            if inputs.attention == crate::attention::TaskAttention::Attention {
                state.store.batch_exception_question(id)?
            } else {
                None
            };
        let quiet_detail = state
            .role_is_quiet(task)
            .then_some("No role progress for 1 hour. Inspect the role before taking action.");
        let preparing_stalled_detail = preparing_stalled_detail(state, id, wait)?;
        let wait_detail = archive_detail
            .or(quiet_detail)
            .or(preparing_stalled_detail)
            .or(task.hold().map(|hold| hold.reason.as_str()))
            .or(merge_hold.map(|hold| hold.reason.as_str()))
            .or(prerequisite_detail.as_deref())
            .or(base_fix_detail.as_deref())
            .or(batch_exception_detail.as_deref())
            .map(str::to_owned)
            .or_else(|| {
                let stopping_for_process_check = wait == Some(WaitReason::Stopping)
                    && matches!(detail, Some(crate::WaitDetail::ProcessCheck(_)));
                if (wait != reason && !stopping_for_process_check)
                    || task.hold().is_some()
                    || (task.question().is_some() && wait != Some(WaitReason::ExternalMergeBlocked))
                {
                    return None;
                }
                board_wait_detail(detail?)
            });
        Ok(Self {
            identity: task.identity().clone(),
            title: crate::titles::brief(task),
            number: row.number,
            reference: row.reference().into_owned(),
            version: row.version,
            phase: task.phase(),
            queue_priority: task.queue_priority(),
            attention: inputs.attention,
            lifecycle: crate::presentation::task_lifecycle(
                task,
                &state.store,
                wait_detail.as_deref().unwrap_or(&state_label),
                wait,
                created_at_ms,
                transcript,
            )?,
            state_label,
            state_since_ms,
            latest_event_at_ms: times.latest_event,
            created_at_ms,
            wait,
            wait_detail,
            question: task.question().cloned(),
            hold: task.hold().or(merge_hold).cloned(),
            pull_request: task.pull_request().cloned(),
            batch: batch.summary.clone(),
        })
    }

    fn next_check_at(&self, row: &nucleus_store::TaskRow, state: &EngineState) -> Option<u64> {
        state
            .schedule
            .due(&self.identity.id)
            .filter(|_| self.wait.is_some() && row.task.operator_decline().is_none())
            .map(|due| {
                let delay = due.saturating_duration_since(tokio::time::Instant::now());
                now_ms().saturating_add(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX))
            })
    }
}

fn fallback_cleanup_detail(
    task: &nucleus_core::Task,
    state: &EngineState,
) -> Result<Option<String>, ServiceError> {
    let id = &task.identity().id;
    if !task.phase().is_terminal() || !state.open_cleanups.contains(id) {
        return Ok(None);
    }
    Ok(state.store.checkout_cleanup(id)?.map(|cleanup| {
        format!(
            "{} Checkout: {}. Use nucleus checkout.cleanup or nucleus checkout.dispose.",
            cleanup.finding.reason, cleanup.finding.checkout
        )
    }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Detail {
    #[serde(skip_serializing_if = "Option::is_none")]
    shared_model: Option<String>,
    #[serde(flatten)]
    summary: Summary,
    created_at_ms: Option<u64>,
    brief: Brief,
    operator_inbox: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan_scope_id: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_hold: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    active_child: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<nucleus_store::planning::ItemSource>,
    verdict: Option<Verdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<ReportView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    critical_review_fallbacks: Vec<nucleus_store::CriticalReviewFallback>,
    allowance: nucleus_store::AllowanceView,
    run: Option<RunView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    shards: Vec<crate::batch::ShardView>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReportView {
    project: String,
    lane: Option<String>,
    planning_base: Option<nucleus_core::Head>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    baselines: Vec<ReportArtifact>,
    delivery: Option<ReportDelivery>,
    failure: Option<String>,
    acceptance: Option<ReportAcceptance>,
}

impl From<&ReportTask> for ReportView {
    fn from(report: &ReportTask) -> Self {
        Self {
            project: report.project.clone(),
            lane: report.lane.clone(),
            planning_base: report.planning_base.clone(),
            baselines: report.baselines.clone(),
            delivery: report.delivery.clone(),
            failure: report.failure.clone(),
            acceptance: report.acceptance.clone(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MergeHoldView {
    id: String,
    #[serde(flatten)]
    hold: Hold,
}

impl From<&Hold> for MergeHoldView {
    fn from(hold: &Hold) -> Self {
        Self {
            id: hold.identity(),
            hold: hold.clone(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NextView {
    #[serde(skip_serializing_if = "Option::is_none")]
    shared_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_provider_limit: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    profile_reselections: Vec<String>,
    version: i64,
    phase: Phase,
    queue_priority: QueuePriority,
    state_label: String,
    state_since_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hold: Option<Hold>,
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_hold: Option<MergeHoldView>,
    wait: Option<WaitReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wait_detail: Option<String>,
    attention: crate::attention::TaskAttention,
    next_check_at: Option<u64>,
    question: Option<Question>,
    #[serde(skip_serializing_if = "Option::is_none")]
    answer_form: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checkout_cleanup: Option<crate::checkout_cleanup::CleanupView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    critical_review_fallbacks: Vec<nucleus_store::CriticalReviewFallback>,
    dependency_status: DependencyStatus,
    dependency_edits: DependencyEdits,
    allowance: nucleus_store::AllowanceView,
    #[serde(skip_serializing_if = "Option::is_none")]
    batch: Option<crate::batch::BatchSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    shards: Vec<crate::batch::ShardView>,
    watchers: crate::report_only::WatcherSummary,
    commands: Vec<CommandView>,
}

#[derive(Serialize)]
struct CommandView {
    name: &'static str,
    preflight: CommandReadiness,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<Phase>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum CommandReadiness {
    Ready,
    Pending,
    Unavailable,
}

enum ApiError {
    Unauthorized,
    Address,
    Invalid,
    Retired(&'static str),
    BriefBodyTooLarge,
    PlanningBodyTooLarge,
    SettingsOperator,
    GitHubAccountsOperator,
    McpTokensOperator,
    HandlerFailed,
    Conflict(&'static str),
    ProjectOpenTasks,
    BoardUnavailable,
    BoardOperator,
    BoardRevocationUncertain,
    Service(ServiceError),
}

impl From<tokio::task::JoinError> for ApiError {
    fn from(_error: tokio::task::JoinError) -> Self {
        Self::HandlerFailed
    }
}

impl From<ServiceError> for ApiError {
    fn from(error: ServiceError) -> Self {
        Self::Service(error)
    }
}

impl From<nucleus_store::StorageError> for ApiError {
    fn from(error: nucleus_store::StorageError) -> Self {
        ServiceError::from(error).into()
    }
}

impl From<nucleus_store::StoreError> for ApiError {
    fn from(error: nucleus_store::StoreError) -> Self {
        ServiceError::from(error).into()
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "authentication failed".into()),
            Self::Address => (
                StatusCode::FORBIDDEN,
                "request must use the engine's loopback address and origin".into(),
            ),
            Self::Invalid => (StatusCode::BAD_REQUEST, "invalid request".into()),
            Self::Retired(pointer) => (StatusCode::BAD_REQUEST, pointer.into()),
            Self::BriefBodyTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("request exceeds the {BRIEF_BODY_LIMIT}-byte brief JSON body limit"),
            ),
            Self::PlanningBodyTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "request exceeds the {}-byte planning JSON body limit",
                    planning::PLANNING_BODY_LIMIT
                ),
            ),
            Self::SettingsOperator => (
                StatusCode::FORBIDDEN,
                "settings writes require an operator".into(),
            ),
            Self::GitHubAccountsOperator => (
                StatusCode::FORBIDDEN,
                "GitHub account settings require an operator".into(),
            ),
            Self::McpTokensOperator => (
                StatusCode::FORBIDDEN,
                "MCP token management requires an operator".into(),
            ),
            Self::HandlerFailed => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "request handler failed".into(),
            ),
            Self::Conflict(cause) => (StatusCode::CONFLICT, cause.into()),
            Self::ProjectOpenTasks => (
                StatusCode::CONFLICT,
                "Finish or cancel the project's open tasks before removing it.".into(),
            ),
            Self::BoardUnavailable => (StatusCode::SERVICE_UNAVAILABLE, "board unavailable".into()),
            Self::BoardOperator => (
                StatusCode::FORBIDDEN,
                "revoking board sessions requires an operator".into(),
            ),
            Self::BoardRevocationUncertain => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Board pairings were cleared, but session storage could not confirm durability."
                    .into(),
            ),
            Self::Service(error) => {
                let status = service_error_status(&error);
                let payload = match &error {
                    ServiceError::Store(
                        nucleus_store::StoreError::MilestoneConflict { current }
                        | nucleus_store::StoreError::MilestoneStateConflict { current, .. },
                    ) => json!({ "error": error.to_string(), "currentRevision": current }),
                    ServiceError::Store(
                        nucleus_store::StoreError::MilestoneMembershipConflict { lane, milestone },
                    ) => json!({
                        "error": error.to_string(),
                        "code": "membership_conflict",
                        "laneKey": lane,
                        "milestoneId": milestone,
                    }),
                    _ => json!({ "error": error.to_string() }),
                };
                return (status, Json(payload)).into_response();
            }
        };
        (status, Json(json!({"error": message}))).into_response()
    }
}

fn service_error_status(error: &ServiceError) -> StatusCode {
    match error {
        ServiceError::Missing
        | ServiceError::TellUnknownProject(_)
        | ServiceError::RepositoryOwner { .. }
        | ServiceError::TaskReferenceMissing
        | ServiceError::StageReportUndelivered
        | ServiceError::Store(nucleus_store::StoreError::PlanningMissing) => StatusCode::NOT_FOUND,
        ServiceError::Store(nucleus_store::StoreError::LaneVersionNotRetained { .. }) => {
            StatusCode::GONE
        }
        ServiceError::Input
        | ServiceError::ReviewBase(nucleus_forge::ForgeError::Identity)
        | ServiceError::AuthorDeclaration(_)
        | ServiceError::TellReply
        | ServiceError::TellInput
        | ServiceError::TellAmbiguousProject(_)
        | ServiceError::TellArchivedProject(_)
        | ServiceError::ProjectArchiveReason
        | ServiceError::PlannerActionReason
        | ServiceError::CheckoutDispositionInput
        | ServiceError::ReportInput(_)
        | ServiceError::ComplexityRequired
        | ServiceError::BriefTooLarge { .. }
        | ServiceError::BriefPolicy(_)
        | ServiceError::DependencyInput(_)
        | ServiceError::TaskReferenceAmbiguous
        | ServiceError::TaskReferenceNeedsRepository
        | ServiceError::Store(
            nucleus_store::StoreError::PlanningInput(_)
            | nucleus_store::StoreError::MilestoneInput(_)
            | nucleus_store::StoreError::DuplicateDecisionOptionLabel,
        )
        | ServiceError::Project
        | ServiceError::ProjectRequired
        | ServiceError::AdmissionNoRepository(_)
        | ServiceError::AdmissionRepositoryRequired(_)
        | ServiceError::AdmissionGitCheckout { .. }
        | ServiceError::UnboundCheckout { planner: false, .. }
        | ServiceError::Settings(
            nucleus_store::StorageError::InvalidSettings(_)
            | nucleus_store::StorageError::BargePlacement { .. }
            | nucleus_store::StorageError::OutsideRoot
            | nucleus_store::StorageError::Layout
            | nucleus_store::StorageError::ConfinedDirectory(_),
        ) => StatusCode::BAD_REQUEST,
        ServiceError::WatchAgentRequired
        | ServiceError::StageReportScope
        | ServiceError::WorkerNoticeDenied
        | ServiceError::UnboundCheckout { planner: true, .. }
        | ServiceError::PlannerEnrollmentRefused(_)
        | ServiceError::PlannerAuthorityRefused
        | ServiceError::ProjectArchivePlanner
        | ServiceError::PlannerActionAuthority
        | ServiceError::DoneAuthority
        | ServiceError::AnswerInInbox
        | ServiceError::DecisionOperator => StatusCode::FORBIDDEN,
        ServiceError::AcpUnauthorized => StatusCode::UNAUTHORIZED,
        ServiceError::Store(
            nucleus_store::StoreError::TellReplyLoop(_)
            | nucleus_store::StoreError::WorkerNoticeRateLimit,
        ) => StatusCode::TOO_MANY_REQUESTS,
        ServiceError::Settings(nucleus_store::StorageError::SettingsConflict)
        | ServiceError::FallbackPauseChanged
        | ServiceError::Core(_)
        | ServiceError::QuestionUnassigned
        | ServiceError::RecheckUnavailable
        | ServiceError::QueuePriorityUnavailable
        | ServiceError::EffectInProgress
        | ServiceError::BriefConflict
        | ServiceError::MergeHoldUnchanged
        | ServiceError::CheckoutCleanupSettled
        | ServiceError::ReportOpenPullRequest
        | ServiceError::ReportWorkerBusy
        | ServiceError::DoneOpenPullRequest
        | ServiceError::DoneMergedPullRequest
        | ServiceError::DoneBranchAhead
        | ServiceError::DependencyEdit(_)
        | ServiceError::Store(
            nucleus_store::StoreError::StaleTask
            | nucleus_store::StoreError::DependencyCycle { .. }
            | nucleus_store::StoreError::AllowanceNotExhausted
            | nucleus_store::StoreError::NumbersNeedSeed
            | nucleus_store::StoreError::RunwayRule(_)
            | nucleus_store::StoreError::RunwayGate { .. }
            | nucleus_store::StoreError::MilestoneConflict { .. }
            | nucleus_store::StoreError::MilestoneStateConflict { .. }
            | nucleus_store::StoreError::MilestoneMembershipConflict { .. }
            | nucleus_store::StoreError::MilestoneRule(_)
            | nucleus_store::StoreError::PlanningConflict
            | nucleus_store::StoreError::BaselineUnavailable { .. }
            | nucleus_store::StoreError::ProjectCleanupPending,
        ) => StatusCode::CONFLICT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

fn credential(headers: &HeaderMap) -> Result<[u8; 32], ApiError> {
    let value = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or(ApiError::Unauthorized)?;
    let mut decoded = [0; 32];
    hex::decode_to_slice(value, &mut decoded).map_err(|_| ApiError::Unauthorized)?;
    Ok(decoded)
}

fn body<T>(input: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    input
        .map(|Json(value)| value)
        .map_err(|_| ApiError::Invalid)
}

async fn bounded_json<T: serde::de::DeserializeOwned>(
    mut request: Request,
    api: &Api,
    limit: usize,
    too_large: ApiError,
) -> Result<T, ApiError> {
    DefaultBodyLimit::max(limit).apply(&mut request);
    let input = Json::<T>::from_request(request, api).await;
    if input
        .as_ref()
        .is_err_and(|error| error.status() == StatusCode::PAYLOAD_TOO_LARGE)
    {
        return Err(too_large);
    }
    body(input)
}

async fn brief_json<T: serde::de::DeserializeOwned>(
    request: Request,
    api: &Api,
) -> Result<T, ApiError> {
    bounded_json(request, api, BRIEF_BODY_LIMIT, ApiError::BriefBodyTooLarge).await
}

async fn planning_json<T: serde::de::DeserializeOwned>(
    request: Request,
    api: &Api,
) -> Result<T, ApiError> {
    bounded_json(
        request,
        api,
        planning::PLANNING_BODY_LIMIT,
        ApiError::PlanningBodyTooLarge,
    )
    .await
}
