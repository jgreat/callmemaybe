//! HTTP routes.
//!
//! - `POST /webhook/grafana`            Grafana webhook contact point (bearer `webhook_token`)
//! - `POST /callbacks/{provider}/...`   call keypresses and text replies (provider-authenticated)
//! - `GET  /healthz`                    liveness/readiness
//! - `GET  /legal/...`                  SMS terms, privacy policy, consent form (if `legal` is set)
//! - `/api/...`                         management API (bearer `api_token`; disabled if unset)

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::json;
use subtle::ConstantTimeEq;
use tracing::{error, info};

use crate::{
    grafana::WebhookPayload,
    provider::{CallbackEvent, CallbackRequest},
    sms,
    state::AppState,
};

type St = State<Arc<AppState>>;

pub fn router(state: Arc<AppState>) -> Router {
    let api = Router::new()
        .route("/oncall", get(get_oncall))
        .route("/incidents", get(list_incidents).post(create_incident))
        .route("/incidents/{id}", get(get_incident))
        .route("/incidents/{id}/ack", post(ack_incident))
        .route("/incidents/{id}/resolve", post(resolve_incident))
        .route_layer(middleware::from_fn_with_state(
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
    router.with_state(state)
}

/// A static HTML page. The pages have no scripts and only inline styles.
async fn static_page(html: Bytes) -> Response {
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

async fn get_oncall(State(st): St) -> Response {
    let now = Timestamp::now();
    let oncall = st.schedule.oncall_at(now);
    let next = st.schedule.next_at(now);
    Json(json!({ "oncall": oncall, "next": next })).into_response()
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
    Ok(Json(json!({ "incident": inc, "calls": calls })).into_response())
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
    body: Option<Json<AckBody>>,
) -> HttpResult {
    let by = body
        .and_then(|Json(b)| b.by)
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
