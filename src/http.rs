//! HTTP routes.
//!
//! - `POST /webhook/grafana`            Grafana webhook contact point (bearer `webhook_token`)
//! - `POST /callbacks/{provider}/...`   call keypresses and text replies (provider-authenticated)
//! - `GET  /healthz`                    liveness/readiness
//! - `GET  /legal/...`                  SMS terms, privacy policy, consent form (if `legal` is set)
//! - `/api/...`                         management API, including silences that hold paging
//!   (bearer `api_token`; disabled if unset)
//! - `/ui`, `/ui/api/...`               web dashboard and the same API without the token
//!   (only if `dashboard.enabled`; authentication is left to a proxy in front)

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, Method, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Extension, Json, Router,
};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde_json::json;
use subtle::ConstantTimeEq;
use tracing::{error, info, warn};

use crate::{
    auth::{self, LoginError},
    config::duration,
    db::Silence,
    grafana::WebhookPayload,
    provider::{CallbackEvent, CallbackRequest},
    sms,
    state::AppState,
};

type St = State<Arc<AppState>>;

/// The management API, mounted at `/api` (with the token) and, for the
/// dashboard, at `/ui/api`.
fn api_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/oncall", get(get_oncall))
        .route("/schedule", get(get_schedule))
        .route("/incidents", get(list_incidents).post(create_incident))
        .route("/incidents/{id}", get(get_incident))
        .route("/incidents/{id}/ack", post(ack_incident))
        .route("/incidents/{id}/resolve", post(resolve_incident))
        .route("/silences", get(list_silences).post(create_silence))
        .route("/silences/{id}", delete(remove_silence))
}

pub fn router(state: Arc<AppState>) -> Router {
    let api = api_routes().route_layer(middleware::from_fn_with_state(
        state.clone(),
        require_api_token,
    ));

    let mut router = Router::new()
        .route("/healthz", get(healthz))
        .route("/webhook/grafana", post(grafana_webhook))
        .route("/callbacks/{provider}/{*rest}", post(provider_callback))
        .nest("/api", api);
    if let Some(legal) = &state.config.legal {
        for (path, html) in crate::legal::render(&state.config, legal) {
            let html = Bytes::from(html);
            router = router.route(&path, get(move || static_page(html.clone())));
        }
    }
    if state.config.dashboard.enabled {
        let mut ui_api = api_routes().route("/me", get(get_me));
        if state.google.is_some() {
            ui_api = ui_api.route("/logout", post(logout));
        }
        let ui_api = ui_api.route_layer(middleware::from_fn_with_state(
            state.clone(),
            dashboard_api_guard,
        ));
        let page = || dashboard_asset(DASHBOARD_HTML, "text/html; charset=utf-8");
        let pages = Router::new()
            .route("/ui", get(page))
            .route("/ui/", get(page))
            .route_layer(middleware::from_fn_with_state(
                state.clone(),
                dashboard_page_guard,
            ));
        if state.google.is_some() {
            router = router
                .route(auth::LOGIN_PATH, get(login))
                .route(auth::CALLBACK_PATH, get(login_callback))
                .route(auth::SIGNED_OUT_PATH, get(signed_out));
        }
        router = router
            .merge(pages)
            .route(
                "/ui/app.js",
                get(|| dashboard_asset(DASHBOARD_JS, "text/javascript; charset=utf-8")),
            )
            .route(
                "/ui/app.css",
                get(|| dashboard_asset(DASHBOARD_CSS, "text/css; charset=utf-8")),
            )
            .nest("/ui/api", ui_api);
    }
    router.with_state(state)
}

const DASHBOARD_HTML: &str = include_str!("../templates/dashboard/index.html");
const DASHBOARD_JS: &str = include_str!("../templates/dashboard/app.js");
const DASHBOARD_CSS: &str = include_str!("../templates/dashboard/app.css");

/// A dashboard file. Scripts and styles only load from this server, and
/// the page can't be framed.
async fn dashboard_asset(body: &'static str, content_type: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
                 base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            ),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

/// Header the dashboard sends with every request. Requests that change
/// something must have it: a cross-site form or a simple request can't set
/// it, so another site can't use a signed-in browser's session.
pub const DASHBOARD_HEADER: &str = "x-callmemaybe-dashboard";
/// The longest user name taken from the proxy's user header: room for any
/// email address. A longer one is refused, not cut short, so two people
/// can't be recorded as the same one.
const MAX_USER_CHARS: usize = 254;

/// The signed-in dashboard user: from Google sign-in, or from
/// `dashboard.user_header`.
#[derive(Clone)]
struct Actor(String);

/// Who is using the dashboard. `Err(())` if they aren't signed in: no valid
/// Google session, or no `user_header` from the proxy. `Ok(None)` only with
/// `no_sign_in`.
fn dashboard_user(st: &AppState, headers: &HeaderMap) -> Result<Option<Actor>, ()> {
    if let Some(google) = &st.google {
        return google
            .user(headers, Timestamp::now().as_second())
            .map(|u| Some(Actor(u)))
            .ok_or(());
    }
    match st.config.dashboard.user_header.as_deref() {
        Some(h) => headers
            .get(h)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty() && v.chars().count() <= MAX_USER_CHARS)
            .map(|v| Some(Actor(v.to_owned())))
            .ok_or(()),
        // Config validation allows this only with `no_sign_in`.
        None => Ok(None),
    }
}

/// The answer for someone who isn't signed in. With Google sign-in it says
/// where to sign in, so the dashboard can send them there.
fn not_signed_in(st: &AppState) -> Response {
    if st.google.is_some() {
        (
            StatusCode::UNAUTHORIZED,
            [(SIGN_IN_HEADER, auth::LOGIN_PATH)],
            "not signed in",
        )
            .into_response()
    } else {
        warn!("dashboard request without the sign-in proxy's user header");
        (
            StatusCode::UNAUTHORIZED,
            "not signed in: the request didn't come through the sign-in proxy",
        )
            .into_response()
    }
}

/// Header on a 401 naming where to sign in.
const SIGN_IN_HEADER: &str = "x-callmemaybe-sign-in";

/// The dashboard page. It holds no data, so with Google sign-in it's served
/// to anyone: its script sends people who aren't signed in to sign in, and
/// remembers which page (e.g. `#/incident/...`) to come back to. Behind a
/// proxy, requests that didn't come through it are refused.
async fn dashboard_page_guard(State(st): St, req: Request, next: Next) -> Response {
    if let Err(resp) = check_host(&st, &req) {
        return resp;
    }
    match dashboard_user(&st, req.headers()) {
        Ok(_) => next.run(req).await,
        Err(()) if st.google.is_some() => next.run(req).await,
        Err(()) => not_signed_in(&st),
    }
}

/// The host part of a `Host` header or URL authority: no port, lowercase.
fn host_only(authority: &str) -> String {
    let host = match authority.strip_prefix('[') {
        // [::1]:8080
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    host.to_ascii_lowercase()
}

/// With `no_sign_in`, only answer requests addressed to this machine or the
/// dashboard's own host. Otherwise a website someone visits could point its
/// name at 127.0.0.1 (DNS rebinding) and use a local dashboard as its own.
fn check_host(st: &AppState, req: &Request) -> Result<(), Response> {
    let dash = &st.config.dashboard;
    if !dash.no_sign_in {
        return Ok(());
    }
    // HTTP/1.1 sends the host in `Host`; HTTP/2 in the URI's authority.
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()))
        .map(host_only)
        .unwrap_or_default();
    let own = dash
        .base_url(&st.config.server)
        .split_once("://")
        .map(|(_, rest)| host_only(rest.split('/').next().unwrap_or("")));
    if ["localhost", "127.0.0.1", "::1"].contains(&host.as_str()) || own.as_deref() == Some(&host) {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            "dashboard.no_sign_in only answers requests to localhost or the dashboard's own host",
        )
            .into_response())
    }
}

async fn dashboard_api_guard(State(st): St, mut req: Request, next: Next) -> Response {
    if let Err(resp) = check_host(&st, &req) {
        return resp;
    }
    let safe = matches!(*req.method(), Method::GET | Method::HEAD);
    if !safe && !req.headers().contains_key(DASHBOARD_HEADER) {
        return (
            StatusCode::FORBIDDEN,
            "missing X-Callmemaybe-Dashboard header",
        )
            .into_response();
    }
    match dashboard_user(&st, req.headers()) {
        Ok(actor) => {
            if let Some(actor) = actor {
                req.extensions_mut().insert(actor);
            }
            next.run(req).await
        }
        Err(()) => not_signed_in(&st),
    }
}

/// Who the dashboard is signed in as, if known, and whether it can sign out.
async fn get_me(State(st): St, actor: Option<Extension<Actor>>) -> Response {
    Json(json!({
        "user": actor.map(|Extension(Actor(u))| u),
        "sign_out": st.google.is_some(),
    }))
    .into_response()
}

/// A 302 to `to`, setting `cookies`.
fn redirect(to: &str, cookies: &[String]) -> Response {
    let mut resp = (
        StatusCode::FOUND,
        [(header::LOCATION, to), (header::CACHE_CONTROL, "no-store")],
    )
        .into_response();
    for c in cookies {
        if let Ok(v) = header::HeaderValue::from_str(c) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

/// A small page explaining why signing in didn't work.
fn sign_in_problem(status: StatusCode, msg: &str, cookies: &[String]) -> Response {
    let html = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <title>Sign in - callmemaybe</title></head><body style=\"font-family:system-ui,sans-serif;\
         max-width:36rem;margin:3rem auto;padding:0 1rem\"><h1>callmemaybe</h1><p>{}</p>\
         <p><a href=\"{}\">Sign in again</a></p></body></html>",
        crate::legal::escape(msg),
        auth::LOGIN_PATH
    );
    let mut resp = static_html(Bytes::from(html));
    *resp.status_mut() = status;
    for c in cookies {
        if let Ok(v) = header::HeaderValue::from_str(c) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

/// Start Google sign-in.
async fn login(State(st): St) -> HttpResult {
    let Some(google) = &st.google else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let (url, cookie) = google.start(Timestamp::now().as_second())?;
    Ok(redirect(&url, &[cookie]))
}

/// Where Google sends the browser back to.
async fn login_callback(
    State(st): St,
    headers: HeaderMap,
    Query(q): Query<auth::CallbackQuery>,
) -> Response {
    let Some(google) = &st.google else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let now = Timestamp::now().as_second();
    let clear = google.clear_login_cookie();
    match google.finish(&headers, &q, now).await {
        Ok(email) => {
            info!(user = %email, "signed in to the dashboard");
            redirect("/ui/", &[clear, google.session_cookie(&email, now)])
        }
        Err(LoginError::BadState) => sign_in_problem(
            StatusCode::BAD_REQUEST,
            "This sign-in has expired or doesn't match. Start again.",
            &[clear],
        ),
        Err(LoginError::Denied(e)) => sign_in_problem(
            StatusCode::FORBIDDEN,
            &format!("Google sign-in didn't complete ({e})."),
            &[clear],
        ),
        Err(LoginError::NotAllowed(email)) => {
            warn!(user = ?email, "dashboard sign-in refused: not an allowed Google Workspace account");
            let who = email.as_deref().unwrap_or("That account");
            sign_in_problem(
                StatusCode::FORBIDDEN,
                &format!(
                    "{who} can't use this dashboard. Sign in with a Google Workspace account at {}.",
                    google.domains().join(" or ")
                ),
                &[clear],
            )
        }
        Err(LoginError::Failed(e)) => {
            error!(error = format!("{e:#}"), "dashboard sign-in failed");
            sign_in_problem(
                StatusCode::BAD_GATEWAY,
                "Signing in with Google failed. Try again.",
                &[clear],
            )
        }
    }
}

/// Where signing out leaves you: not straight back at Google's account
/// chooser, where one click would sign the same person in again.
async fn signed_out() -> Response {
    sign_in_problem(
        StatusCode::OK,
        "You've signed out of the callmemaybe dashboard.",
        &[],
    )
}

/// Sign out of the dashboard.
async fn logout(State(st): St, actor: Option<Extension<Actor>>) -> Response {
    let Some(google) = &st.google else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(Extension(Actor(u))) = actor {
        info!(user = %u, "signed out of the dashboard");
    }
    let mut resp = StatusCode::NO_CONTENT.into_response();
    if let Ok(v) = header::HeaderValue::from_str(&google.clear_session_cookie()) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

#[derive(Deserialize)]
struct ScheduleQuery {
    #[serde(default = "default_days")]
    days: i64,
}

fn default_days() -> i64 {
    28
}

/// Who is on call from now for the next `days` days (at most 90).
async fn get_schedule(State(st): St, Query(q): Query<ScheduleQuery>) -> HttpResult {
    let from = Timestamp::from_second(Timestamp::now().as_second())?;
    let to = from.checked_add(SignedDuration::from_hours(24 * q.days.clamp(1, 90)))?;
    let shifts = st.schedule.shifts(from, to);
    // `shifts` stops early for a very busy schedule: say how far it got.
    let end = shifts.last().map_or(from, |s| s.end);
    Ok(Json(json!({
        "from": from,
        "to": end,
        "truncated": end < to,
        "shifts": shifts,
    }))
    .into_response())
}

/// A static HTML page. The pages have no scripts and only inline styles.
async fn static_page(html: Bytes) -> Response {
    static_html(html)
}

fn static_html(html: Bytes) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        html,
    )
        .into_response()
}

pub struct AppError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        error!(error = format!("{:#}", self.0), "request failed");
        (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
    }
}

type HttpResult = Result<Response, AppError>;

fn bearer_matches(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| t.trim().as_bytes().ct_eq(expected.as_bytes()).into())
}

async fn require_api_token(State(st): St, req: Request, next: Next) -> Response {
    match &st.config.server.api_token {
        None => StatusCode::NOT_FOUND.into_response(),
        Some(token) if bearer_matches(req.headers(), token) => next.run(req).await,
        Some(_) => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn healthz(State(st): St) -> Response {
    match st.db.ping().await {
        Ok(()) => "ok".into_response(),
        Err(e) => {
            error!(error = %e, "health check failed");
            (StatusCode::SERVICE_UNAVAILABLE, "db unavailable").into_response()
        }
    }
}

async fn grafana_webhook(State(st): St, headers: HeaderMap, body: Bytes) -> HttpResult {
    if !bearer_matches(&headers, &st.config.server.webhook_token) {
        return Ok(StatusCode::UNAUTHORIZED.into_response());
    }
    let payload: WebhookPayload = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            return Ok((StatusCode::BAD_REQUEST, format!("invalid payload: {e}")).into_response())
        }
    };
    let now = Timestamp::now().as_second();

    if !payload.is_firing() && !payload.is_resolved() {
        return Ok((
            StatusCode::BAD_REQUEST,
            format!(
                "unsupported status {:?}; expected firing or resolved",
                payload.status
            ),
        )
            .into_response());
    }
    let Some(key) = payload.dedup_key() else {
        return Ok((
            StatusCode::BAD_REQUEST,
            "missing groupKey; expected a Grafana alerting webhook payload",
        )
            .into_response());
    };

    if payload.is_firing() {
        let (inc, created) = st
            .db
            .upsert_firing(key, &payload.short_title(), &payload.spoken_summary(), now)
            .await?;
        if created {
            info!(incident = %inc.id, title = %inc.title, "incident triggered");
            st.wake.notify_one();
        }
        Ok(
            Json(json!({ "incident": inc.id, "status": inc.status, "created": created }))
                .into_response(),
        )
    } else {
        let resolved = st.db.resolve_group(key, now).await?;
        if let Some(inc) = &resolved {
            info!(incident = %inc.id, title = %inc.title, "incident resolved by Grafana");
        }
        Ok(
            Json(json!({ "incident": resolved.map(|i| i.id), "status": "resolved" }))
                .into_response(),
        )
    }
}

async fn provider_callback(
    State(st): St,
    Path((provider, _rest)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> HttpResult {
    if provider != st.provider.name() {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let path_and_query = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or_else(|| uri.path());
    let mut resp = st
        .provider
        .handle_callback(CallbackRequest {
            path_and_query,
            headers: &headers,
            body: &body,
        })
        .await;
    match resp.event.take() {
        Some(CallbackEvent::Ack(ack)) => match st
            .db
            .acknowledge(&ack.incident_id, &ack.by, Timestamp::now().as_second())
            .await?
        {
            Some(inc) => info!(incident = %inc.id, by = %ack.by, "incident acknowledged by phone"),
            None => {
                info!(incident = %ack.incident_id, "ack received for incident that is not triggered")
            }
        },
        // Texting is off: don't act on replies, so a stray messaging webhook
        // can't acknowledge anything.
        Some(CallbackEvent::Sms(_)) if !st.config.provider.sms_enabled() => {
            return Ok(StatusCode::NOT_FOUND.into_response());
        }
        Some(CallbackEvent::Sms(reply)) => {
            let answer = sms::handle_reply(&st, &reply, Timestamp::now().as_second()).await?;
            resp = st.provider.sms_response(answer.as_deref());
        }
        None => {}
    }
    Ok((
        resp.status,
        [(header::CONTENT_TYPE, resp.content_type)],
        resp.body,
    )
        .into_response())
}

async fn get_oncall(State(st): St) -> HttpResult {
    let now = Timestamp::now();
    let oncall = st.schedule.oncall_at(now);
    let next = st.schedule.next_at(now);
    let silenced = st
        .db
        .active_silence(now.as_second())
        .await?
        .map(|s| silence_view(s, now.as_second()));
    Ok(Json(json!({ "oncall": oncall, "next": next, "silenced": silenced })).into_response())
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    all: bool,
    #[serde(default = "default_limit")]
    limit: i64,
}

fn default_limit() -> i64 {
    50
}

async fn list_incidents(State(st): St, Query(q): Query<ListQuery>) -> HttpResult {
    let incidents = st.db.list(!q.all, q.limit.clamp(1, 500)).await?;
    Ok(Json(incidents).into_response())
}

async fn get_incident(State(st): St, Path(id): Path<String>) -> HttpResult {
    let Some(inc) = st.db.get(&id).await? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let calls = st.db.calls_for(&id).await?;
    let next_page = crate::escalation::next_page(&st.config.escalation, &inc);
    Ok(Json(json!({ "incident": inc, "calls": calls, "next_page": next_page })).into_response())
}

#[derive(Deserialize)]
struct CreateIncident {
    title: String,
    #[serde(default)]
    summary: Option<String>,
}

/// Manually page whoever is on call (also handy for testing the phone setup).
async fn create_incident(State(st): St, Json(body): Json<CreateIncident>) -> HttpResult {
    let summary = body.summary.unwrap_or_else(|| body.title.clone());
    let key = format!("manual:{}", uuid::Uuid::new_v4());
    let (inc, _) = st
        .db
        .upsert_firing(&key, &body.title, &summary, Timestamp::now().as_second())
        .await?;
    info!(incident = %inc.id, title = %inc.title, "manual incident triggered");
    st.wake.notify_one();
    Ok((StatusCode::CREATED, Json(inc)).into_response())
}

#[derive(Deserialize, Default)]
struct AckBody {
    #[serde(default)]
    by: Option<String>,
}

async fn ack_incident(
    State(st): St,
    Path(id): Path<String>,
    actor: Option<Extension<Actor>>,
    body: Option<Json<AckBody>>,
) -> HttpResult {
    let by = actor
        .map(|Extension(Actor(u))| u)
        .or_else(|| body.and_then(|Json(b)| b.by))
        .unwrap_or_else(|| "api".into());
    match st
        .db
        .acknowledge(&id, &by, Timestamp::now().as_second())
        .await?
    {
        Some(inc) => {
            info!(incident = %inc.id, by = ?by, "incident acknowledged by API");
            Ok(Json(inc).into_response())
        }
        None => {
            info!(incident = ?id, by = ?by, "API ack received for incident that is not triggered");
            Ok((StatusCode::CONFLICT, "incident not found or not triggered").into_response())
        }
    }
}

async fn resolve_incident(State(st): St, Path(id): Path<String>) -> HttpResult {
    match st.db.resolve(&id, Timestamp::now().as_second()).await? {
        Some(inc) => {
            info!(incident = %inc.id, title = ?inc.title, "incident resolved by API");
            Ok(Json(inc).into_response())
        }
        None => {
            info!(incident = ?id, "API resolve received for incident that is not open");
            Ok((
                StatusCode::CONFLICT,
                "incident not found or already resolved",
            )
                .into_response())
        }
    }
}

/// The longest silence the API will create, so a typo can't hold paging for
/// a year.
const MAX_SILENCE: SignedDuration = SignedDuration::from_hours(7 * 24);
const MAX_REASON_CHARS: usize = 500;
const MAX_BY_CHARS: usize = 100;

/// Who started or ended a silence: the signed-in dashboard user if there is
/// one, else the request's `by` (trimmed, `api` if not given). `None` if the
/// request's `by` is too long; the signed-in user's name is never refused.
fn silence_by(actor: Option<Extension<Actor>>, by: Option<String>) -> Option<String> {
    if let Some(Extension(Actor(user))) = actor {
        return Some(user);
    }
    let by = by.as_deref().map(str::trim).filter(|b| !b.is_empty());
    match by {
        Some(b) if b.chars().count() > MAX_BY_CHARS => None,
        Some(b) => Some(b.to_string()),
        None => Some("api".into()),
    }
}

/// A silence plus whether it is holding pages right now.
fn silence_view(s: Silence, now: i64) -> serde_json::Value {
    let active = s.is_active(now);
    let mut v = serde_json::to_value(s).unwrap_or_default();
    v["active"] = active.into();
    v
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSilence {
    /// RFC 3339 end time.
    #[serde(default)]
    until: Option<String>,
    /// Or a duration from now, e.g. `2h`.
    #[serde(default, rename = "for")]
    for_: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    by: Option<String>,
}

fn bad_request(msg: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, msg.into()).into_response()
}

/// Hold all paging until the silence ends or is removed.
async fn create_silence(
    State(st): St,
    actor: Option<Extension<Actor>>,
    Json(body): Json<CreateSilence>,
) -> HttpResult {
    let now = Timestamp::now();
    let ends = match (&body.until, &body.for_) {
        (Some(until), None) => match until.parse::<Timestamp>() {
            Ok(t) => t,
            Err(_) => {
                return Ok(bad_request(format!(
                "invalid until {until:?}: expected an RFC 3339 time such as 2026-12-06T02:00:00Z"
            )))
            }
        },
        (None, Some(dur)) => {
            let Some(d) = duration::parse(dur) else {
                return Ok(bad_request(format!(
                    "invalid for {dur:?}: expected a whole number followed by s, m, h or d (e.g. 2h)"
                )));
            };
            // Too long to add to the current time: certainly over the cap.
            match SignedDuration::try_from(d)
                .ok()
                .and_then(|d| now.checked_add(d).ok())
            {
                Some(t) => t,
                None => return Ok(bad_request("silence can't be longer than 7d")),
            }
        }
        _ => return Ok(bad_request("give exactly one of until or for")),
    };
    // Stored in whole seconds: an end less than a second away would be
    // stored as already over.
    if ends.as_second() <= now.as_second() {
        return Ok(bad_request("a silence must end in the future"));
    }
    if now.duration_until(ends) > MAX_SILENCE {
        return Ok(bad_request("silence can't be longer than 7d"));
    }
    let reason = body
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty());
    if reason.is_some_and(|r| r.chars().count() > MAX_REASON_CHARS) {
        return Ok(bad_request(format!(
            "reason can't be longer than {MAX_REASON_CHARS} characters"
        )));
    }
    let Some(by) = silence_by(actor, body.by) else {
        return Ok(bad_request(format!(
            "by can't be longer than {MAX_BY_CHARS} characters"
        )));
    };
    let silence = st
        .db
        .create_silence(ends.as_second(), reason, &by, now.as_second())
        .await?;
    info!(
        silence = %silence.id,
        until = %ends,
        by = ?by,
        reason = ?reason.unwrap_or(""),
        "silence created; paging held until it ends"
    );
    Ok((
        StatusCode::CREATED,
        Json(silence_view(silence, now.as_second())),
    )
        .into_response())
}

async fn list_silences(State(st): St, Query(q): Query<ListQuery>) -> HttpResult {
    let now = Timestamp::now().as_second();
    let silences = st
        .db
        .list_silences(q.all, now, q.limit.clamp(1, 500))
        .await?;
    Ok(Json(
        silences
            .into_iter()
            .map(|s| silence_view(s, now))
            .collect::<Vec<_>>(),
    )
    .into_response())
}

/// End a silence now. Paging resumes straight away, unless another silence
/// is still active.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveSilence {
    #[serde(default)]
    by: Option<String>,
}

async fn remove_silence(
    State(st): St,
    Path(id): Path<String>,
    actor: Option<Extension<Actor>>,
    body: Option<Json<RemoveSilence>>,
) -> HttpResult {
    let Some(by) = silence_by(actor, body.and_then(|Json(b)| b.by)) else {
        return Ok(bad_request(format!(
            "by can't be longer than {MAX_BY_CHARS} characters"
        )));
    };
    let now = Timestamp::now().as_second();
    match st.db.remove_silence(&id, &by, now).await? {
        Some(silence) => {
            match st.db.active_silence(now).await? {
                Some(other) => info!(
                    silence = %silence.id,
                    by = ?by,
                    held_by = %other.id,
                    until = %Timestamp::from_second(other.ends_at).unwrap_or_default(),
                    "silence removed; another silence still holds paging"
                ),
                // The escalation loop logs that paging resumes.
                None => info!(silence = %silence.id, by = ?by, "silence removed"),
            }
            st.wake.notify_one();
            Ok(Json(silence_view(silence, now)).into_response())
        }
        None if st.db.get_silence(&id).await?.is_some() => {
            Ok((StatusCode::CONFLICT, "silence already ended").into_response())
        }
        None => Ok(StatusCode::NOT_FOUND.into_response()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_in_name_is_never_too_long_for_a_silence() {
        let long = format!("{}@example.com", "a".repeat(150));
        assert_eq!(
            silence_by(Some(Extension(Actor(long.clone()))), Some("x".into())),
            Some(long)
        );
        assert_eq!(
            silence_by(None, Some(" ops ".into())).as_deref(),
            Some("ops")
        );
        assert_eq!(silence_by(None, None).as_deref(), Some("api"));
        assert!(silence_by(None, Some("x".repeat(101))).is_none());
    }
}
