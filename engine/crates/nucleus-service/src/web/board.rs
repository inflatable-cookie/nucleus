mod sessions;

use std::{
    collections::HashMap,
    convert::Infallible,
    fs, io,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Request, State, rejection::JsonRejection},
    http::{
        HeaderMap, HeaderName, HeaderValue, StatusCode,
        header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, COOKIE, SET_COOKIE},
    },
    middleware::{self, Next},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use futures_util::{Stream, StreamExt, stream};
use nucleus_core::Authority;
use nucleus_store::ActionOutcome;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::{
    sync::watch,
    time::{Instant, sleep_until},
};

use super::{
    Api, ApiError, Controller, ControllerScope, authorize, credential, invalidation_events, routes,
    settings,
};
use crate::{Service, now_ms};
#[cfg(test)]
pub(crate) use sessions::SessionWriteHook;
use sessions::{AuthStep, IDLE, RefreshPlan, Session, SessionStore, publish_pending_async};

const COOKIE_NAME: &str = "nucleus_engine_board";
const COOKIE_SCOPE: &str = "/api/engine";
const LINK_TTL: Duration = Duration::from_mins(2);
const CODE_TTL: Duration = Duration::from_mins(5);
const CODE_ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const MAX_CODE_ATTEMPTS: u8 = 5;
const MAX_GRANTS: usize = 64;
const PAGE_POLICY: HeaderValue = HeaderValue::from_static(
    "default-src 'self'; connect-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self'; base-uri 'none'; frame-ancestors 'none'",
);

/// Serve the local board and its paired browser API beside the controller API.
///
/// # Errors
/// Returns an error if the built HTML or JavaScript cannot be read.
pub fn router_with_board(
    service: Arc<Service>,
    controllers: impl IntoIterator<Item = Controller>,
    assets: &Path,
) -> io::Result<Router> {
    router_with_board_and_t3_callers(service, controllers, assets, None)
}

/// Serve the paired board and authenticate local T3 callers.
///
/// # Errors
/// Returns an error if the built board files cannot be read.
pub fn router_with_board_and_t3_callers(
    service: Arc<Service>,
    controllers: impl IntoIterator<Item = Controller>,
    assets: &Path,
    t3_caller_key: Option<[u8; 32]>,
) -> io::Result<Router> {
    let board = Board {
        html: fs::read(assets.join("index.html"))?.into(),
        app: fs::read(assets.join("app.js"))?.into(),
        epoch: hex::encode(
            random_key().map_err(|_| io::Error::other("board revision unavailable"))?,
        ),
        grants: Arc::new(Mutex::new(Grants {
            revision: 0,
            links: HashMap::new(),
            code: None,
            sessions: SessionStore::open(service.storage.database().clone(), now_ms())?,
            session_limit: MAX_GRANTS,
        })),
        session_disk: Arc::new(tokio::sync::Mutex::new(())),
        revocations: watch::channel(()).0,
    };
    service
        .board
        .set(board.clone())
        .map_err(|_| io::Error::other("the board is already configured"))?;
    Ok(routes(service, controllers, Some(board), t3_caller_key))
}

#[derive(Clone)]
pub(crate) struct Board {
    html: Bytes,
    app: Bytes,
    epoch: String,
    grants: Arc<Mutex<Grants>>,
    session_disk: Arc<tokio::sync::Mutex<()>>,
    revocations: watch::Sender<()>,
}

struct Grants {
    revision: u64,
    links: HashMap<[u8; 32], Grant>,
    code: Option<PairCode>,
    sessions: SessionStore,
    /// Live paired devices before the least recently used one is reclaimed.
    session_limit: usize,
}

struct PairCode {
    digest: [u8; 32],
    authority: Authority,
    scope: ControllerScope,
    expires: Instant,
    attempts: u8,
}

#[derive(Clone)]
struct Grant {
    authority: Authority,
    scope: ControllerScope,
    expires: Instant,
}

#[derive(Clone)]
pub(super) struct BrowserSession {
    id: [u8; 32],
    scope: ControllerScope,
    expires: Instant,
    revoked: watch::Receiver<()>,
}

impl Board {
    #[cfg(test)]
    pub(crate) fn expire_pair_code_for_test(&self) {
        if let Some(code) = self.grants.lock().expect("board grants").code.as_mut() {
            code.expires = Instant::now();
        }
    }

    #[cfg(test)]
    pub(crate) fn expire_pair_links_for_test(&self) {
        for link in self.grants.lock().expect("board grants").links.values_mut() {
            link.expires = Instant::now();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_session_limit_for_test(&self, limit: usize) {
        self.grants.lock().expect("board grants").session_limit = limit;
    }

    #[cfg(test)]
    pub(crate) fn fail_directory_sync_for_test(&self, fail: bool) {
        self.grants
            .lock()
            .expect("board grants")
            .sessions
            .fail_directory_sync = fail;
    }

    #[cfg(test)]
    pub(crate) fn install_session_write_hook_for_test(&self) -> SessionWriteHook {
        let hook = SessionWriteHook::default();
        self.grants
            .lock()
            .expect("board grants")
            .sessions
            .write_hook = Some(hook.clone());
        hook
    }

    #[cfg(test)]
    pub(crate) async fn age_session_for_test(&self, cookie: &str, expires_at: u64) {
        let key = session_key_from_cookie(cookie).ok().expect("valid cookie");
        let disk = self.session_disk.lock().await;
        let pending = {
            let grants = self.grants.lock().expect("board grants");
            grants
                .sessions
                .prepare_age_session_for_test(&key, expires_at)
        };
        let base_generation = pending.base_generation;
        let (entries, synced) = publish_pending_async(pending, true)
            .await
            .expect("age session");
        synced.expect("age session sync");
        let mut grants = self.grants.lock().expect("board grants");
        grants.sessions.commit_entries(entries, base_generation);
        drop(disk);
    }

    #[cfg(test)]
    pub(crate) async fn flush_sessions_for_test(&self) {
        let _disk = self.session_disk.lock().await;
        loop {
            let pending = {
                let grants = self.grants.lock().expect("board grants");
                grants.sessions.prepare_flush()
            };
            let Some(pending) = pending else {
                break;
            };
            let target = pending.base_generation;
            let (_, synced) = publish_pending_async(pending, false)
                .await
                .expect("flush pending sessions");
            synced.expect("flush session sync");
            self.grants
                .lock()
                .expect("board grants")
                .sessions
                .mark_flushed(target);
        }
    }

    pub(crate) fn inbox_link(&self, endpoint: SocketAddr) -> Option<String> {
        self.link(
            endpoint,
            Authority::Operator {
                actor: "operator via T3 Inbox (attested)".into(),
            },
            ControllerScope::default(),
        )
        .ok()
    }

    fn link(
        &self,
        endpoint: SocketAddr,
        authority: Authority,
        scope: ControllerScope,
    ) -> Result<String, ApiError> {
        let key = random_key()?;
        let now = Instant::now();
        let mut grants = self.grants.lock().map_err(|_| ApiError::BoardUnavailable)?;
        grants.links.retain(|_, grant| grant.expires > now);
        if grants.links.len() >= MAX_GRANTS {
            return Err(ApiError::BoardUnavailable);
        }
        grants.links.insert(
            key,
            Grant {
                authority,
                scope,
                expires: now + LINK_TTL,
            },
        );
        grants.revision += 1;
        Ok(format!("http://{endpoint}/#token={}", hex::encode(key)))
    }

    fn revision(&self, grants: &Grants) -> String {
        format!("{}-{}", self.epoch, grants.revision)
    }

    pub(super) fn revocation_revision(&self) -> Result<String, ApiError> {
        let grants = self.grants.lock().map_err(|_| ApiError::BoardUnavailable)?;
        Ok(self.revision(&grants))
    }

    pub(super) async fn revoke_for_planner(
        &self,
        service: &Service,
        scope: &ControllerScope,
        revision: &str,
        reason: &str,
    ) -> Result<usize, ApiError> {
        let delegation = service.delegation(scope, reason).await?;
        let _disk = self.session_disk.lock().await;
        let (pending, record) = {
            let grants = self.grants.lock().map_err(|_| ApiError::BoardUnavailable)?;
            if revision != self.revision(&grants) {
                return Err(ApiError::Conflict(
                    "Board pairings changed. Read board.revoke-preview and check planner.actions before retrying.",
                ));
            }
            let record =
                delegation.begin("board.revoke", "board", &json!({"revision": revision}))?;
            (grants.sessions.prepare_revoke(), record)
        };
        let published = publish_pending_async(pending, true).await;
        let revoked = {
            let mut grants = self.grants.lock().map_err(|_| ApiError::BoardUnavailable)?;
            self.finish_revoke_locked(&mut grants, published)
        };
        let outcome = match &revoked {
            Ok(_) => ActionOutcome::Applied,
            Err(ApiError::BoardRevocationUncertain) => ActionOutcome::Uncertain,
            Err(_) => ActionOutcome::Refused,
        };
        let recorded = delegation.finish(record, outcome);
        let revoked = revoked?;
        recorded?;
        Ok(revoked)
    }

    async fn revoke_all(&self) -> Result<usize, ApiError> {
        let _disk = self.session_disk.lock().await;
        let pending = {
            let grants = self.grants.lock().map_err(|_| ApiError::BoardUnavailable)?;
            grants.sessions.prepare_revoke()
        };
        let published = publish_pending_async(pending, true).await;
        let mut grants = self.grants.lock().map_err(|_| ApiError::BoardUnavailable)?;
        self.finish_revoke_locked(&mut grants, published)
    }

    fn finish_revoke_locked(
        &self,
        grants: &mut Grants,
        published: io::Result<(std::collections::BTreeMap<String, Session>, io::Result<()>)>,
    ) -> Result<usize, ApiError> {
        let (_, synced) = published.map_err(|_| ApiError::BoardUnavailable)?;
        let revoked = grants.sessions.commit_revoke(now_ms());
        let pending = grants.links.len() + usize::from(grants.code.take().is_some());
        grants.links.clear();
        grants.revision += 1;
        self.revocations.send_replace(());
        synced.map_err(|_| ApiError::BoardRevocationUncertain)?;
        Ok(revoked + pending)
    }

    fn spawn_session_flush(&self) {
        struct FlushGuard {
            grants: Arc<Mutex<Grants>>,
            armed: bool,
        }

        impl Drop for FlushGuard {
            fn drop(&mut self) {
                if self.armed
                    && let Ok(mut grants) = self.grants.lock()
                {
                    grants.sessions.clear_flush_active();
                }
            }
        }

        let board = self.clone();
        tokio::spawn(async move {
            let mut guard = FlushGuard {
                grants: Arc::clone(&board.grants),
                armed: true,
            };
            loop {
                // Acquire `session_disk` per pass so waiting pairings, renewals,
                // and revocations are not starved by steady read traffic.
                let disk = board.session_disk.lock().await;
                let pending = {
                    let Ok(mut grants) = board.grants.lock() else {
                        return;
                    };
                    let Some(pending) = grants.sessions.prepare_flush() else {
                        grants.sessions.clear_flush_active();
                        guard.armed = false;
                        return;
                    };
                    pending
                };
                let target = pending.base_generation;
                let ok = matches!(publish_pending_async(pending, false).await, Ok((_, Ok(()))));
                let should_continue = {
                    let Ok(mut grants) = board.grants.lock() else {
                        return;
                    };
                    if ok {
                        grants.sessions.mark_flushed(target);
                        if grants.sessions.needs_flush() {
                            true
                        } else {
                            grants.sessions.clear_flush_active();
                            guard.armed = false;
                            false
                        }
                    } else {
                        grants.sessions.clear_flush_active();
                        guard.armed = false;
                        false
                    }
                };
                drop(disk);
                if !should_continue {
                    return;
                }
                tokio::task::yield_now().await;
            }
        });
    }

    async fn authenticate_cookie(
        &self,
        key: &[u8; 32],
        now: u64,
    ) -> Result<(Session, bool, watch::Receiver<()>), ApiError> {
        let (step, revoked) = {
            let mut grants = self.grants.lock().map_err(|_| ApiError::BoardUnavailable)?;
            (
                grants.sessions.authenticate_in_memory(key, now),
                self.revocations.subscribe(),
            )
        };
        match step {
            None => Err(ApiError::Unauthorized),
            Some(AuthStep::Hit {
                session,
                schedule_flush,
            }) => {
                if schedule_flush {
                    self.spawn_session_flush();
                }
                Ok((session, false, revoked))
            }
            Some(AuthStep::RefreshNeeded) => self.refresh_session(key, now).await,
        }
    }

    async fn refresh_session(
        &self,
        key: &[u8; 32],
        now: u64,
    ) -> Result<(Session, bool, watch::Receiver<()>), ApiError> {
        let disk = self.session_disk.lock().await;
        let (plan, revoked) = {
            let mut grants = self.grants.lock().map_err(|_| ApiError::BoardUnavailable)?;
            (
                grants.sessions.prepare_refresh(key, now),
                self.revocations.subscribe(),
            )
        };
        let (session, pending) = match plan {
            None => return Err(ApiError::Unauthorized),
            Some(RefreshPlan::Hit {
                session,
                schedule_flush,
            }) => {
                drop(disk);
                if schedule_flush {
                    self.spawn_session_flush();
                }
                return Ok((session, false, revoked));
            }
            Some(RefreshPlan::Write { session, pending }) => (session, pending),
        };
        let base_generation = pending.base_generation;
        let (entries, synced) = publish_pending_async(pending, true)
            .await
            .map_err(|_| ApiError::BoardUnavailable)?;
        let (schedule_flush, revoked) = {
            let mut grants = self.grants.lock().map_err(|_| ApiError::BoardUnavailable)?;
            let schedule_flush = grants.sessions.commit_entries(entries, base_generation);
            (schedule_flush, self.revocations.subscribe())
        };
        drop(disk);
        if schedule_flush {
            self.spawn_session_flush();
        }
        synced.map_err(|_| ApiError::BoardUnavailable)?;
        Ok((session, true, revoked))
    }

    async fn issue_session(
        &self,
        disk: tokio::sync::MutexGuard<'_, ()>,
        authority: Authority,
        scope: ControllerScope,
    ) -> Result<(StatusCode, [(HeaderName, HeaderValue); 1]), ApiError> {
        let session = random_key()?;
        let (evicted, pending) = {
            let grants = self.grants.lock().map_err(|_| ApiError::BoardUnavailable)?;
            grants.sessions.prepare_insert(
                &session,
                authority,
                scope,
                now_ms(),
                grants.session_limit,
            )
        };
        let base_generation = pending.base_generation;
        let (entries, synced) = publish_pending_async(pending, true)
            .await
            .map_err(|_| ApiError::BoardUnavailable)?;
        let schedule_flush = {
            let mut grants = self.grants.lock().map_err(|_| ApiError::BoardUnavailable)?;
            let schedule_flush = grants.sessions.commit_entries(entries, base_generation);
            if evicted > 0 {
                // An evicted session must not keep its open event stream. Streams that
                // are still paired reconnect with their cookies.
                self.revocations.send_replace(());
            }
            schedule_flush
        };
        drop(disk);
        if schedule_flush {
            self.spawn_session_flush();
        }
        synced.map_err(|_| ApiError::BoardUnavailable)?;
        Ok((
            StatusCode::NO_CONTENT,
            [(SET_COOKIE, session_cookie(&session)?)],
        ))
    }

    pub(super) fn routes(self, api: &Api) -> Router<Api> {
        let board =
            Router::new()
                .route("/api/engine/session", get(session))
                .route("/api/engine/pair/code", post(create_pair_code))
                .route("/api/engine/theme", get(theme))
                .route("/api/engine/profiles/catalog", get(profile_catalog))
                .route("/api/engine/profiles/usage", get(profile_usage))
                .route(
                    "/api/engine/profiles/pauses/{group}/clear",
                    post(settings::clear_fallback_pause),
                )
                .route(
                    "/api/engine/tasks",
                    get(super::list).post(super::admit).layer(
                        axum::extract::DefaultBodyLimit::max(super::planning::PLANNING_BODY_LIMIT),
                    ),
                )
                .route("/api/engine/tasks/{id}", get(super::detail))
                .route("/api/engine/tasks/{id}/next", get(super::next))
                .route("/api/engine/tasks/{id}/history", get(super::history))
                .route("/api/engine/tasks/{id}/commands", post(super::command))
                .route("/api/engine/events", get(events))
                .merge(super::github_accounts::routes(
                    "/api/engine/settings/github-accounts",
                ))
                .merge(super::mcp_tokens::routes("/api/engine/settings/mcp-tokens"))
                .nest(
                    "/api/engine/planning/{project}",
                    super::planning::project_routes(),
                )
                .route(
                    "/api/engine/settings/projects/{project}/clear-planner",
                    post(settings::clear_planner),
                )
                .route(
                    "/api/engine/settings/projects/reassign",
                    post(settings::reassign),
                )
                .route(
                    "/api/engine/settings/projects/{project}/removal",
                    get(settings::preview_project_removal).post(settings::remove_project),
                )
                .route(
                    "/api/engine/settings/{domain}",
                    get(settings::get).put(settings::put),
                )
                .route_layer(middleware::from_fn_with_state(
                    (api.clone(), self.clone()),
                    authorize_browser,
                ));
        board
            .route("/api/engine/pair", post(pair))
            .route("/api/engine/pair/redeem", post(redeem_pair_code))
            .route(
                "/v1/board/link",
                post(issue).route_layer(middleware::from_fn_with_state(api.clone(), authorize)),
            )
            .route(
                "/v1/board/revoke",
                post(revoke).route_layer(middleware::from_fn_with_state(api.clone(), authorize)),
            )
            .route("/", get(page))
            .route("/settings", get(page))
            .route("/app.js", get(javascript))
            .layer(middleware::from_fn(headers))
            .layer(Extension(self))
    }
}

async fn page(Extension(board): Extension<Board>) -> impl IntoResponse {
    (
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (CONTENT_SECURITY_POLICY, PAGE_POLICY),
        ],
        board.html,
    )
}

async fn javascript(Extension(board): Extension<Board>) -> impl IntoResponse {
    (
        [(CONTENT_TYPE, "text/javascript; charset=utf-8")],
        board.app,
    )
}

async fn session(
    Extension(authority): Extension<Authority>,
    Extension(session): Extension<BrowserSession>,
) -> Json<Value> {
    Json(json!({
        "id": hex::encode(session.id),
        "canEditSettings": matches!(authority, Authority::Operator { .. }),
        "planningProjects": Value::Null,
    }))
}

/// The cached theme inputs. A board read never calls the host.
async fn theme(State(api): State<Api>) -> Json<Value> {
    let theme = api.service.theme.borrow().clone();
    Json(json!({"theme": theme}))
}

async fn profile_catalog(State(api): State<Api>) -> Json<Value> {
    Json(api.service.host.board_catalog())
}

pub(super) async fn profile_usage(State(api): State<Api>) -> Result<Json<Value>, ApiError> {
    let state = api.service.state.lock().await;
    let usage = state
        .store
        .profile_usage()
        .map_err(crate::ServiceError::from)?;
    let now = now_ms();
    let limited_groups = state
        .store
        .active_provider_pauses(now)
        .map_err(crate::ServiceError::from)?;
    let mut view = json!(usage);
    view["limitedGroups"] = json!(limited_groups);
    let fallback = state
        .store
        .fallback_pause_groups(now)
        .map_err(crate::ServiceError::from)?;
    if !fallback.is_empty() {
        view["fallbackGroups"] = json!(fallback);
    }
    Ok(Json(view))
}

async fn headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().extend([
        (CACHE_CONTROL, HeaderValue::from_static("no-store")),
        (
            axum::http::header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ),
        (
            axum::http::header::X_FRAME_OPTIONS,
            HeaderValue::from_static("DENY"),
        ),
        (
            axum::http::header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ),
    ]);
    response
}

async fn issue(
    State(api): State<Api>,
    Extension(board): Extension<Board>,
    Extension(authority): Extension<Authority>,
    Extension(scope): Extension<ControllerScope>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({
        "url": board.link(api.service.callback, authority, scope)?
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairCodeInput {
    code: String,
}

async fn create_pair_code(
    Extension(board): Extension<Board>,
    Extension(authority): Extension<Authority>,
    Extension(scope): Extension<ControllerScope>,
    Extension(session): Extension<BrowserSession>,
) -> Result<Json<Value>, ApiError> {
    let mut raw = [0; 8];
    getrandom::fill(&mut raw).map_err(|_| ApiError::BoardUnavailable)?;
    let chars = raw.map(|byte| CODE_ALPHABET[usize::from(byte & 31)]);
    let code = format!(
        "{}-{}",
        std::str::from_utf8(&chars[..4]).expect("ASCII alphabet"),
        std::str::from_utf8(&chars[4..]).expect("ASCII alphabet"),
    );
    let expires_at_ms = now_ms() + u64::try_from(CODE_TTL.as_millis()).unwrap_or(u64::MAX);
    let mut grants = board
        .grants
        .lock()
        .map_err(|_| ApiError::BoardUnavailable)?;
    // Authentication and issuance take the lock separately. A session revoked
    // in between must not leave a new code behind.
    if session.revoked.has_changed().unwrap_or(true) || session.expires <= Instant::now() {
        return Err(ApiError::Unauthorized);
    }
    grants.code = Some(PairCode {
        digest: code_digest(&chars),
        authority,
        scope,
        expires: Instant::now() + CODE_TTL,
        attempts: 0,
    });
    grants.revision += 1;
    Ok(Json(json!({ "code": code, "expiresAtMs": expires_at_ms })))
}

async fn redeem_pair_code(
    Extension(board): Extension<Board>,
    headers: HeaderMap,
    input: Result<Json<PairCodeInput>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    browser_request(&headers)?;
    let input = super::body(input)?;
    let normalized: Vec<u8> = input
        .code
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace() && *byte != b'-')
        .map(|byte| byte.to_ascii_uppercase())
        .collect();
    let supplied = code_digest(&normalized);
    // Hold `session_disk` before consuming the code so a concurrent revocation
    // either clears this code before exchange or clears the issued session after.
    let disk = board.session_disk.lock().await;
    let (authority, scope) = {
        let mut grants = board
            .grants
            .lock()
            .map_err(|_| ApiError::BoardUnavailable)?;
        let Some(entry) = grants.code.as_mut() else {
            return Err(ApiError::Unauthorized);
        };
        if entry.expires <= Instant::now() {
            grants.code = None;
            return Err(ApiError::Unauthorized);
        }
        if !bool::from(entry.digest.ct_eq(&supplied)) {
            entry.attempts += 1;
            if entry.attempts >= MAX_CODE_ATTEMPTS {
                grants.code = None;
            }
            return Err(ApiError::Unauthorized);
        }
        let entry = grants.code.take().expect("checked open pair code");
        grants.revision += 1;
        (entry.authority, entry.scope)
    };
    board.issue_session(disk, authority, scope).await
}

async fn pair(
    Extension(board): Extension<Board>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    browser_request(&headers)?;
    let link = credential(&headers)?;
    // Hold `session_disk` before consuming the link so a concurrent revocation
    // either clears this link before exchange or clears the issued session after.
    let disk = board.session_disk.lock().await;
    let (authority, scope) = {
        let mut grants = board
            .grants
            .lock()
            .map_err(|_| ApiError::BoardUnavailable)?;
        let grant = grants
            .links
            .remove(&link)
            .filter(|grant| grant.expires > Instant::now())
            .ok_or(ApiError::Unauthorized)?;
        grants.revision += 1;
        (grant.authority, grant.scope)
    };
    board.issue_session(disk, authority, scope).await
}

fn code_digest(normalized: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"board pair code")
        .chain_update(normalized)
        .finalize()
        .into()
}

fn session_cookie(session: &[u8; 32]) -> Result<HeaderValue, ApiError> {
    let mut cookie = HeaderValue::from_str(&format!(
        "{COOKIE_NAME}={}; Path={COOKIE_SCOPE}; Max-Age={}; HttpOnly; SameSite=Strict",
        hex::encode(session),
        IDLE.as_secs()
    ))
    .map_err(|_| ApiError::BoardUnavailable)?;
    cookie.set_sensitive(true);
    Ok(cookie)
}

async fn revoke(
    Extension(board): Extension<Board>,
    Extension(authority): Extension<Authority>,
) -> Result<Json<Value>, ApiError> {
    if !matches!(authority, Authority::Operator { .. }) {
        return Err(ApiError::BoardOperator);
    }
    let revoked = tokio::spawn(async move { board.revoke_all().await }).await??;
    Ok(Json(json!({"revoked": revoked})))
}

#[cfg(test)]
fn session_key_from_cookie(cookie: &str) -> Result<[u8; 32], ApiError> {
    let value = cookie
        .split(';')
        .next()
        .and_then(|part| part.trim().split_once('='))
        .filter(|(name, _)| *name == COOKIE_NAME)
        .map_or(cookie, |(_, value)| value);
    let mut key = [0; 32];
    hex::decode_to_slice(value, &mut key).map_err(|_| ApiError::Unauthorized)?;
    Ok(key)
}

async fn authorize_browser(
    State((api, board)): State<(Api, Board)>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    browser_request(request.headers())?;
    let cookie = request
        .headers()
        .get(COOKIE)
        .and_then(|header| header.to_str().ok())
        .and_then(|header| {
            header
                .split(';')
                .filter_map(|part| part.trim().split_once('='))
                .find_map(|(name, value)| (name == COOKIE_NAME).then_some(value))
        })
        .ok_or(ApiError::Unauthorized)?;
    let mut key = [0; 32];
    hex::decode_to_slice(cookie, &mut key).map_err(|_| ApiError::Unauthorized)?;
    let now = now_ms();
    let (session, refresh, revoked) = board.authenticate_cookie(&key, now).await?;
    request.extensions_mut().insert(session.authority);
    let scope = session.scope;
    super::reauthorize_controller(&api, &scope).await?;
    request.extensions_mut().insert(scope.clone());
    request.extensions_mut().insert(BrowserSession {
        // A public cache key, distinct from the cookie and its stored digest.
        id: Sha256::new()
            .chain_update(b"board session")
            .chain_update(key)
            .finalize()
            .into(),
        scope,
        expires: Instant::now()
            + IDLE.min(Duration::from_millis(
                session.expires_at.saturating_sub(now),
            )),
        revoked,
    });
    let mut response = next.run(request).await;
    if refresh {
        response
            .headers_mut()
            .insert(SET_COOKIE, session_cookie(&key)?);
    }
    Ok(response)
}

fn browser_request(headers: &HeaderMap) -> Result<(), ApiError> {
    // Browsers cannot send this header cross-origin without a successful preflight.
    if headers
        .get("x-nucleus-board")
        .is_some_and(|value| value == "1")
    {
        Ok(())
    } else {
        Err(ApiError::Unauthorized)
    }
}

fn random_key() -> Result<[u8; 32], ApiError> {
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|_| ApiError::BoardUnavailable)?;
    Ok(key)
}

async fn events(
    State(api): State<Api>,
    Extension(session): Extension<BrowserSession>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let changes = [
        ("settings", &api.service.settings_changes),
        ("storage", &api.service.storage_changes),
        ("planning", &api.service.planning_changes),
        ("decisions", &api.service.decision_changes),
        ("profile-usage", &api.service.profile_usage_changes),
    ];
    let changes = stream::select_all(changes.map(|(name, sender)| {
        Box::pin(stream::unfold(
            sender.subscribe(),
            move |mut changes| async move {
                changes.changed().await.ok()?;
                Some((Ok(Event::default().event(name).data("{}")), changes))
            },
        ))
    }));
    let mut theme = api.service.theme.subscribe();
    theme.mark_unchanged();
    let theme = stream::unfold(theme, |mut changes| async {
        changes.changed().await.ok()?;
        Some((Ok(Event::default().event("theme").data("{}")), changes))
    });
    let catalog = stream::unfold(api.service.host.catalog_changes(), |mut changes| async {
        changes.changed().await.ok()?;
        Some((Ok(Event::default().event("catalog").data("{}")), changes))
    });
    let changes = stream::select(
        invalidation_events(api.service, None, session.scope),
        stream::select(changes, stream::select(theme, catalog)),
    )
    .take_until(async move {
        let mut revoked = session.revoked;
        tokio::select! {
            _ = revoked.changed() => {},
            () = sleep_until(session.expires) => {},
        }
    });
    Sse::new(changes).keep_alive(KeepAlive::default())
}
