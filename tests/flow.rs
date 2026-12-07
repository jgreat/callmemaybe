//! End-to-end: Grafana webhook -> escalation calls -> phone ack -> resolve.

use std::sync::{
    atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex, OnceLock, Weak,
};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use callmemaybe::{
    config::Config,
    db::{status, Db},
    escalation,
    http::router,
    provider::{
        Ack, CallRequest, CallbackEvent, CallbackRequest, CallbackResponse, Provider, SmsReply,
        SmsRequest,
    },
    state::AppState,
};
use http_body_util::BodyExt;
use jiff::{SignedDuration, Timestamp};
use tower::ServiceExt;

#[derive(Default)]
struct MockProvider {
    calls: Mutex<Vec<(String, String)>>, // (to, message)
    texts: Mutex<Vec<(String, String)>>, // (to, body)
    state: OnceLock<Weak<AppState>>,
    /// During the n-th call (counting from 1), acknowledge every other open
    /// incident. 0 means never.
    ack_others_on_call: AtomicUsize,
    /// During the n-th call (counting from 1), start a one-hour silence at
    /// `silence_at` (unix seconds). 0 means never.
    silence_on_call: AtomicUsize,
    silence_at: AtomicI64,
    /// During the n-th call (counting from 1), request shutdown. 0 means never.
    shutdown_on_call: AtomicUsize,
    /// While a call is "in flight", make call_attempts unwritable.
    break_db_during_call: AtomicBool,
    /// How long each call takes, in milliseconds.
    call_delay_ms: AtomicU64,
    /// Calls in progress right now, and the most there have been at once.
    in_flight: AtomicUsize,
    peak_in_flight: AtomicUsize,
}

#[async_trait]
impl Provider for MockProvider {
    fn name(&self) -> &'static str {
        "mock"
    }

    async fn place_call(&self, req: CallRequest<'_>) -> anyhow::Result<String> {
        let nth = {
            let mut calls = self.calls.lock().unwrap();
            calls.push((req.to.to_string(), req.message.to_string()));
            calls.len()
        };
        let now_in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak_in_flight
            .fetch_max(now_in_flight, Ordering::SeqCst);
        let st = self.state.get().and_then(Weak::upgrade).unwrap();
        if self.ack_others_on_call.load(Ordering::SeqCst) == nth {
            for inc in st.db.list(true, 100).await.unwrap() {
                if inc.id != req.incident_id {
                    st.db.acknowledge(&inc.id, "someone", 0).await.unwrap();
                }
            }
        }
        if self.silence_on_call.load(Ordering::SeqCst) == nth {
            let t = self.silence_at.load(Ordering::SeqCst);
            st.db
                .create_silence(t + 3600, None, "test", t)
                .await
                .unwrap();
        }
        if self.shutdown_on_call.load(Ordering::SeqCst) == nth {
            st.shutdown.send_replace(true);
        }
        if self.break_db_during_call.load(Ordering::SeqCst) {
            set_call_table_broken(&st, true).await;
        }
        let delay = self.call_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        Ok("call-1".into())
    }

    async fn send_sms(&self, req: SmsRequest<'_>) -> anyhow::Result<String> {
        self.texts
            .lock()
            .unwrap()
            .push((req.to.to_string(), req.body.to_string()));
        Ok("sms-1".into())
    }

    async fn handle_callback(&self, req: CallbackRequest<'_>) -> CallbackResponse {
        if req.path_and_query == "/callbacks/mock/sms" {
            let form: Vec<(String, String)> = serde_urlencoded::from_bytes(req.body).unwrap();
            let get = |k: &str| form.iter().find(|(f, _)| f == k).unwrap().1.clone();
            return CallbackResponse {
                event: Some(CallbackEvent::Sms(SmsReply {
                    from: get("From"),
                    text: get("Body"),
                })),
                ..self.sms_response(None)
            };
        }
        let id = req
            .path_and_query
            .trim_start_matches("/callbacks/mock/ack/");
        CallbackResponse {
            status: StatusCode::OK,
            content_type: "text/plain",
            body: "acked".into(),
            event: Some(CallbackEvent::Ack(Ack {
                incident_id: id.into(),
                by: "+15550000002".into(),
            })),
        }
    }

    fn sms_response(&self, text: Option<&str>) -> CallbackResponse {
        CallbackResponse {
            status: StatusCode::OK,
            content_type: "text/plain",
            body: text.unwrap_or_default().into(),
            event: None,
        }
    }
}

const CONFIG: &str = r#"
server:
  public_url: https://pager.example.com
  webhook_token: hook-secret
  api_token: api-secret
database: { path: ":memory:" }
provider: { type: log, sms: true }
people:
  - { name: alice, phone: "+15550000001" }
  - { name: bob, phone: "+15550000002" }
  - { name: carol, phone: "+15550000003" }
rotation:
  start: 2020-01-06T00:00:00Z
  shift_length: 7d
  members: [alice, bob, carol]
overrides:
  # Pin the rotation so the test doesn't depend on today's date.
  - { person: alice, start: 2000-01-01T00:00:00Z, end: 2100-01-01T00:00:00Z }
escalation:
  ack_timeout: 5m
  steps:
    - { target: oncall, attempts: 2 }
    - { target: carol }
legal: { organization: Example Corp, support_email: oncall@example.com }
"#;

fn alert(status: &str, name: &str) -> String {
    format!(
        r#"{{
          "status": "{status}",
          "groupKey": "{{}}:{{alertname=\"{name}\"}}",
          "title": "[FIRING:1] {name}",
          "commonLabels": {{ "alertname": "{name}" }},
          "commonAnnotations": {{ "summary": "db-1 disk is 99% full" }},
          "alerts": [{{ "status": "{status}", "labels": {{ "alertname": "{name}" }}, "fingerprint": "f-{name}" }}]
        }}"#
    )
}

fn firing(status: &str) -> String {
    alert(status, "DiskFull")
}

/// A clock frozen at `t`.
fn at(t: Timestamp) -> impl Fn() -> Timestamp + Sync {
    move || t
}

async fn setup() -> (Arc<AppState>, Arc<MockProvider>) {
    setup_with(CONFIG).await
}

async fn setup_with(config: &str) -> (Arc<AppState>, Arc<MockProvider>) {
    let cfg = Config::parse(config).unwrap();
    let db = Db::connect(":memory:").await.unwrap();
    let provider = Arc::new(MockProvider::default());
    let state = Arc::new(AppState::new(cfg, db, provider.clone()));
    provider.state.set(Arc::downgrade(&state)).unwrap();
    (state, provider)
}

async fn send(
    state: &Arc<AppState>,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: String,
) -> (StatusCode, serde_json::Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let resp = router(state.clone())
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

/// Fire `n` distinct alerts, creating `n` due incidents.
async fn fire_alerts(state: &Arc<AppState>, n: usize) {
    for i in 0..n {
        send(
            state,
            "POST",
            "/webhook/grafana",
            Some("hook-secret"),
            alert("firing", &format!("Alert{i}")),
        )
        .await;
    }
}

/// Text `body` to the app from `from`; returns the app's answer.
async fn text_in(state: &Arc<AppState>, from: &str, body: &str) -> String {
    let form = serde_urlencoded::to_string([("From", from), ("Body", body)]).unwrap();
    let resp = router(state.clone())
        .oneshot(
            Request::post("/callbacks/mock/sms")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn texts(p: &MockProvider) -> Vec<(String, String)> {
    p.texts.lock().unwrap().clone()
}

fn calls(p: &MockProvider) -> Vec<String> {
    p.calls
        .lock()
        .unwrap()
        .iter()
        .map(|(to, _)| to.clone())
        .collect()
}

#[tokio::test]
async fn webhook_requires_token() {
    let (state, _) = setup().await;
    let (status, _) = send(&state, "POST", "/webhook/grafana", None, firing("firing")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("wrong"),
        firing("firing"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn escalates_until_acknowledged() {
    let (state, provider) = setup().await;
    let (status, body) = send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        firing("firing"),
    )
    .await;
    // Capture after the webhook so the incident is already due at t0.
    let t0: Timestamp = Timestamp::now();
    let mins = |m| t0 + SignedDuration::from_mins(m);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["created"], true);
    let id = body["incident"].as_str().unwrap().to_string();

    // Repeat notification from Grafana is deduplicated.
    let (_, body) = send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        firing("firing"),
    )
    .await;
    assert_eq!(body["created"], false);
    assert_eq!(body["incident"], id.as_str());

    // First call goes to the on-call (alice) immediately.
    escalation::tick(&state, &at(t0)).await.unwrap();
    assert_eq!(calls(&provider), ["+15550000001"]);
    assert_eq!(
        provider.calls.lock().unwrap()[0].1,
        "Grafana alert: DiskFull. 1 alert firing. db-1 disk is 99% full"
    );

    // Nothing more happens before the ack timeout.
    escalation::tick(&state, &at(mins(4))).await.unwrap();
    assert_eq!(calls(&provider).len(), 1);

    // Second attempt to alice, then escalate to carol.
    escalation::tick(&state, &at(mins(5))).await.unwrap();
    escalation::tick(&state, &at(mins(10))).await.unwrap();
    assert_eq!(
        calls(&provider),
        ["+15550000001", "+15550000001", "+15550000003"]
    );

    // Carol presses 1 (via the provider callback).
    let (status, _) = send(
        &state,
        "POST",
        &format!("/callbacks/mock/ack/{id}"),
        None,
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let inc = state.db.get(&id).await.unwrap().unwrap();
    assert_eq!(inc.status, status::ACKNOWLEDGED);

    // No more calls after ack.
    escalation::tick(&state, &at(mins(60))).await.unwrap();
    assert_eq!(calls(&provider).len(), 3);

    // Grafana resolves.
    let (_, body) = send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        firing("resolved"),
    )
    .await;
    assert_eq!(body["incident"], id.as_str());
    let inc = state.db.get(&id).await.unwrap().unwrap();
    assert_eq!(inc.status, status::RESOLVED);

    // API shows the call history.
    let (status, body) = send(
        &state,
        "GET",
        &format!("/api/incidents/{id}"),
        Some("api-secret"),
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["calls"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn gives_up_after_last_step() {
    let (state, provider) = setup().await;
    send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        firing("firing"),
    )
    .await;
    // Capture after the webhook so the incident is already due at t0.
    let t0 = Timestamp::now();
    for m in [0, 5, 10, 15, 20, 25] {
        escalation::tick(&state, &at(t0 + SignedDuration::from_mins(m)))
            .await
            .unwrap();
    }
    // 2 x alice + 1 x carol, then exhausted (repeat = 0).
    assert_eq!(calls(&provider).len(), 3);
    assert!(state.db.due(i64::MAX).await.unwrap().is_empty());
    let id = state.db.list(true, 1).await.unwrap()[0].id.clone();
    let (_, body) = send(
        &state,
        "GET",
        &format!("/api/incidents/{id}"),
        Some("api-secret"),
        String::new(),
    )
    .await;
    assert!(body["next_page"].is_null(), "{body}");
}

#[tokio::test]
async fn resolve_stops_paging() {
    let (state, provider) = setup().await;
    send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        firing("firing"),
    )
    .await;
    // Capture after the webhook so the incident is already due at t0.
    let t0 = Timestamp::now();
    escalation::tick(&state, &at(t0)).await.unwrap();
    send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        firing("resolved"),
    )
    .await;
    escalation::tick(&state, &at(t0 + SignedDuration::from_mins(30)))
        .await
        .unwrap();
    assert_eq!(calls(&provider).len(), 1);
}

#[tokio::test]
async fn api_oncall_and_auth() {
    let (state, _) = setup().await;
    let (status, _) = send(&state, "GET", "/api/oncall", None, String::new()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send(
        &state,
        "GET",
        "/api/oncall",
        Some("api-secret"),
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["oncall"]["person"]["name"], "alice");
}

// --- Review fixes -----------------------------------------------------------

#[tokio::test]
async fn rejects_unknown_status_without_resolving() {
    let (state, _) = setup().await;
    let (_, body) = send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        firing("firing"),
    )
    .await;
    let id = body["incident"].as_str().unwrap().to_string();

    let (status, _) = send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        firing("firnig"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let inc = state.db.get(&id).await.unwrap().unwrap();
    assert_eq!(
        inc.status,
        status::TRIGGERED,
        "typo'd status must not resolve the incident"
    );
}

#[tokio::test]
async fn does_not_call_incident_acked_during_batch() {
    let (state, provider) = setup().await;
    let max = escalation::MAX_CONCURRENT_CALLS;
    // One more than can be paged at once, so the last waits for a slot.
    fire_alerts(&state, max + 1).await;
    // Once every slot is busy, ack the rest; calls last long enough that none
    // finishes first.
    provider.ack_others_on_call.store(max, Ordering::SeqCst);
    provider.call_delay_ms.store(100, Ordering::SeqCst);
    escalation::tick(&state, &at(Timestamp::now()))
        .await
        .unwrap();

    assert_eq!(calls(&provider).len(), max);
    // Every placed call was recorded; the waiting incident was acked before
    // its turn and never called.
    let mut never_called = Vec::new();
    let mut recorded = 0;
    for inc in state.db.list(true, 10).await.unwrap() {
        match state.db.calls_for(&inc.id).await.unwrap().len() {
            0 => never_called.push(inc),
            n => recorded += n,
        }
    }
    assert_eq!(recorded, max);
    assert_eq!(never_called.len(), 1, "the waiting incident was not called");
    assert_eq!(never_called[0].status, status::ACKNOWLEDGED);
}

#[tokio::test]
async fn silence_started_during_batch_holds_waiting_incident() {
    let (state, provider) = setup().await;
    let max = escalation::MAX_CONCURRENT_CALLS;
    // One more than can be paged at once, so the last waits for a slot.
    fire_alerts(&state, max + 1).await;
    let t0 = Timestamp::now();
    // Once every slot is busy, start a silence; calls last long enough that
    // none finishes first.
    provider.silence_on_call.store(max, Ordering::SeqCst);
    provider.silence_at.store(t0.as_second(), Ordering::SeqCst);
    provider.call_delay_ms.store(100, Ordering::SeqCst);
    escalation::tick(&state, &at(t0)).await.unwrap();

    // The calls in flight finished and were recorded; the waiting incident
    // kept its cursor and deadline.
    assert_eq!(calls(&provider).len(), max);
    let open = state.db.list(true, 10).await.unwrap();
    let waiting: Vec<_> = open.iter().filter(|i| i.attempt == 0).collect();
    assert_eq!(waiting.len(), 1, "the waiting incident was not paged");
    let held = waiting[0].clone();
    assert!(held.next_action_at.is_some_and(|t| t <= t0.as_second()));
    assert!(state.db.calls_for(&held.id).await.unwrap().is_empty());

    // Still held on later ticks, then paged once the silence is removed.
    escalation::tick(&state, &at(t0)).await.unwrap();
    assert_eq!(calls(&provider).len(), max);
    let id = state
        .db
        .active_silence(t0.as_second())
        .await
        .unwrap()
        .unwrap()
        .id;
    state
        .db
        .remove_silence(&id, "test", t0.as_second())
        .await
        .unwrap();
    escalation::tick(&state, &at(t0)).await.unwrap();
    assert_eq!(calls(&provider).len(), max + 1);
    assert_eq!(state.db.get(&held.id).await.unwrap().unwrap().attempt, 1);
}

#[tokio::test]
async fn slow_provider_does_not_serialize_pages() {
    let (state, provider) = setup().await;
    let max = escalation::MAX_CONCURRENT_CALLS;
    // More incidents than slots, with calls slow enough to overlap.
    fire_alerts(&state, max + 2).await;
    provider.call_delay_ms.store(100, Ordering::SeqCst);
    escalation::tick(&state, &at(Timestamp::now()))
        .await
        .unwrap();

    assert_eq!(calls(&provider).len(), max + 2);
    assert_eq!(
        provider.peak_in_flight.load(Ordering::SeqCst),
        max,
        "calls run in parallel, but no more than the limit at once"
    );
    for inc in state.db.list(true, 10).await.unwrap() {
        assert_eq!(inc.attempt, 1, "every call was recorded");
    }
}

#[tokio::test]
async fn ack_deadline_is_measured_from_after_the_call() {
    let (state, _) = setup().await;
    let (_, body) = send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        firing("firing"),
    )
    .await;
    let id = body["incident"].as_str().unwrap().to_string();

    // Each clock read moves time forward a minute, like a slow provider.
    let t0 = Timestamp::now();
    let reads = AtomicI64::new(0);
    let clock = || t0 + SignedDuration::from_mins(reads.fetch_add(1, Ordering::SeqCst));
    escalation::tick(&state, &clock).await.unwrap();

    let inc = state.db.get(&id).await.unwrap().unwrap();
    let calls = state.db.calls_for(&id).await.unwrap();
    assert!(calls[0].created_at > t0.as_second());
    assert_eq!(inc.next_action_at, Some(calls[0].created_at + 5 * 60));
}

#[tokio::test]
async fn shutdown_finishes_in_flight_call_but_starts_no_more() {
    let (state, provider) = setup().await;
    let max = escalation::MAX_CONCURRENT_CALLS;
    // One more than can be paged at once, so the last waits for a slot.
    fire_alerts(&state, max + 1).await;
    // Request shutdown once every slot is busy; calls last long enough that
    // none finishes first.
    provider.shutdown_on_call.store(max, Ordering::SeqCst);
    provider.call_delay_ms.store(100, Ordering::SeqCst);

    // run() must return on its own after the in-flight pages are persisted.
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        escalation::run(state.clone()),
    )
    .await
    .expect("escalation loop should stop after shutdown");

    assert_eq!(calls(&provider).len(), max, "no new call after shutdown");
    let open = state.db.list(true, 10).await.unwrap();
    for inc in &open {
        let recorded = state.db.calls_for(&inc.id).await.unwrap().len();
        match inc.attempt {
            // In flight at shutdown: finished, recorded and advanced.
            1 => assert_eq!(recorded, 1),
            // Waiting for a slot at shutdown: never called.
            0 => assert_eq!(recorded, 0),
            n => panic!("unexpected attempt {n}"),
        }
    }
    assert_eq!(open.iter().filter(|i| i.attempt == 1).count(), max);
}

#[tokio::test]
async fn shutdown_during_reload_prevents_call() {
    let (state, provider) = setup().await;
    send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        firing("firing"),
    )
    .await;

    // tick reads the clock once for the due query, then again per incident
    // (after the early shutdown check). Request shutdown on that second read,
    // i.e. while the incident is being reloaded.
    let t0 = Timestamp::now();
    let reads = AtomicI64::new(0);
    let st = state.clone();
    let clock = move || {
        if reads.fetch_add(1, Ordering::SeqCst) == 1 {
            st.shutdown.send_replace(true);
        }
        t0
    };
    escalation::tick(&state, &clock).await.unwrap();
    assert!(
        calls(&provider).is_empty(),
        "no call may start once shutdown is requested"
    );
}

#[tokio::test]
async fn webhook_without_group_key_is_rejected() {
    let (state, _) = setup().await;
    let body = r#"{"status":"firing","title":"[FIRING:1] X","alerts":[{"status":"firing","fingerprint":"f"}]}"#;
    let (status, _) = send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        body.into(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(state.db.list(true, 10).await.unwrap().is_empty());
}

async fn set_call_table_broken(state: &AppState, broken: bool) {
    let sql = if broken {
        "ALTER TABLE call_attempts RENAME TO call_attempts_hidden"
    } else {
        "ALTER TABLE call_attempts_hidden RENAME TO call_attempts"
    };
    sqlx::query(sql).execute(state.db.pool()).await.unwrap();
}

#[tokio::test]
async fn unsaved_call_is_not_redialed_and_is_saved_later() {
    let (state, provider) = setup().await;
    let (_, body) = send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        firing("firing"),
    )
    .await;
    let id = body["incident"].as_str().unwrap().to_string();
    let t0 = Timestamp::now();

    // The call goes out, then every save attempt fails.
    provider.break_db_during_call.store(true, Ordering::SeqCst);
    escalation::tick(&state, &at(t0)).await.unwrap();
    provider.break_db_during_call.store(false, Ordering::SeqCst);
    assert_eq!(calls(&provider).len(), 1);
    assert!(state.has_pending_save(&id));

    // Still due in the DB, but must not be dialed again while unsaved.
    escalation::tick(&state, &at(t0 + SignedDuration::from_secs(30)))
        .await
        .unwrap();
    assert_eq!(
        calls(&provider).len(),
        1,
        "no re-dial while the save is pending"
    );

    // Database recovers: the held record is saved, with the original deadline.
    set_call_table_broken(&state, false).await;
    escalation::tick(&state, &at(t0 + SignedDuration::from_secs(60)))
        .await
        .unwrap();
    assert!(!state.has_pending_save(&id));
    assert_eq!(calls(&provider).len(), 1);
    let inc = state.db.get(&id).await.unwrap().unwrap();
    let saved = state.db.calls_for(&id).await.unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(inc.next_action_at, Some(saved[0].created_at + 5 * 60));
}

#[tokio::test]
async fn serves_legal_pages_only_when_configured() {
    let (state, _) = setup().await;
    for page in ["sms-terms", "sms-privacy", "sms-consent"] {
        let resp = router(state.clone())
            .oneshot(
                Request::get(format!("/legal/{page}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{page}");
        assert_eq!(resp.headers()["content-type"], "text/html; charset=utf-8");
        assert!(resp.headers().contains_key("content-security-policy"));
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(
            String::from_utf8_lossy(&body).contains("Example Corp"),
            "{page}"
        );
    }

    let cfg = Config::parse(&CONFIG.replace(
        "legal: { organization: Example Corp, support_email: oncall@example.com }\n",
        "",
    ))
    .unwrap();
    let db = Db::connect(":memory:").await.unwrap();
    let state = Arc::new(AppState::new(cfg, db, Arc::new(MockProvider::default())));
    let resp = router(state)
        .oneshot(
            Request::get("/legal/sms-terms")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

const ALICE: &str = "+15550000001";
const BOB: &str = "+15550000002";

#[tokio::test]
async fn text_step_then_call_with_per_step_timeout() {
    let cfg = CONFIG.replace(
        "    - { target: oncall, attempts: 2 }\n    - { target: carol }",
        "    - { target: oncall, via: sms, ack_timeout: 2m }\n    - { target: oncall }",
    );
    let (state, provider) = setup_with(&cfg).await;
    fire_alerts(&state, 1).await;
    let t0 = Timestamp::now();
    let mins = |m| t0 + SignedDuration::from_mins(m);

    escalation::tick(&state, &at(t0)).await.unwrap();
    assert!(calls(&provider).is_empty());
    let sent = texts(&provider);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, ALICE);
    assert!(
        sent[0].1.starts_with("[callmemaybe #1] ")
            && sent[0].1.ends_with("Reply ACK to acknowledge."),
        "{}",
        sent[0].1
    );

    // The text step waits its own 2m, not the global 5m.
    escalation::tick(&state, &at(mins(1))).await.unwrap();
    assert!(calls(&provider).is_empty());
    escalation::tick(&state, &at(mins(2))).await.unwrap();
    assert_eq!(calls(&provider), [ALICE]);

    let id = state.db.list(true, 10).await.unwrap()[0].id.clone();
    let channels: Vec<String> = state
        .db
        .calls_for(&id)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.channel)
        .collect();
    assert_eq!(channels, ["sms", "call"]);
}

#[tokio::test]
async fn text_reply_with_number_acks() {
    let (state, _) = setup().await;
    fire_alerts(&state, 1).await;
    let inc = &state.db.list(true, 10).await.unwrap()[0];
    assert_eq!(inc.number, 1);

    assert_eq!(
        text_in(&state, BOB, "ACK 1").await,
        "Acknowledged #1: Alert0"
    );
    let inc = state.db.get(&inc.id).await.unwrap().unwrap();
    assert_eq!(inc.status, status::ACKNOWLEDGED);
    assert_eq!(inc.acknowledged_by.as_deref(), Some(BOB));

    assert_eq!(
        text_in(&state, ALICE, "ack #1").await,
        format!("#1 was already acknowledged by {BOB}.")
    );
    assert_eq!(text_in(&state, ALICE, "ack 9").await, "No incident #9.");

    // An API ack can name anyone at any length; the answer stays short.
    let (_, body) = send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        alert("firing", "Other"),
    )
    .await;
    let id = body["incident"].as_str().unwrap();
    let long = format!("ops\n{}", "x".repeat(2000));
    send(
        &state,
        "POST",
        &format!("/api/incidents/{id}/ack"),
        Some("api-secret"),
        serde_json::json!({ "by": long }).to_string(),
    )
    .await;
    let answer = text_in(&state, ALICE, "ack 2").await;
    assert!(
        answer.starts_with("#2 was already acknowledged by ops xxx"),
        "{answer}"
    );
    assert!(answer.chars().count() < 100, "{answer}");
}

#[tokio::test]
async fn bare_text_reply_acks_everything_paged_to_sender() {
    let (state, _) = setup().await;
    fire_alerts(&state, 3).await;
    // All three incidents call alice.
    escalation::tick(&state, &at(Timestamp::now()))
        .await
        .unwrap();

    // Bob wasn't paged about any of them.
    assert!(text_in(&state, BOB, "Ack")
        .await
        .starts_with("Nothing paged to you"));

    // alice acks #1 on its own, then the rest (paged by call) with ACK.
    text_in(&state, ALICE, "ack 1").await;
    assert_eq!(
        text_in(&state, ALICE, "ACK").await,
        "Acknowledged 2 incidents: #2, #3."
    );
    assert!(state.db.due(i64::MAX).await.unwrap().is_empty());
    assert!(text_in(&state, ALICE, "ACK")
        .await
        .starts_with("Nothing paged to you"));

    // With one waiting, the answer names it.
    send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        alert("firing", "Another"),
    )
    .await;
    escalation::tick(&state, &at(Timestamp::now()))
        .await
        .unwrap();
    assert_eq!(
        text_in(&state, ALICE, "ACK").await,
        "Acknowledged #4: Another"
    );
}

#[tokio::test]
async fn text_replies_from_strangers_and_keywords_get_no_answer() {
    let (state, _) = setup().await;
    fire_alerts(&state, 1).await;
    // Not a configured person: ignored, nothing acked.
    assert_eq!(text_in(&state, "+15559999999", "ack 1").await, "");
    assert_eq!(
        state.db.list(true, 10).await.unwrap()[0].status,
        status::TRIGGERED
    );
    // Twilio answers opt-out and help keywords itself.
    assert_eq!(text_in(&state, ALICE, "STOP").await, "");
    assert!(text_in(&state, ALICE, "on it")
        .await
        .starts_with("Reply ACK to acknowledge"));
}

#[tokio::test]
async fn sms_step_calls_people_who_dont_take_texts() {
    let cfg = CONFIG
        .replace(
            r#"{ name: carol, phone: "+15550000003" }"#,
            r#"{ name: carol, phone: "+15550000003", sms: false }"#,
        )
        .replace(
            "    - { target: oncall, attempts: 2 }\n    - { target: carol }",
            "    - { target: oncall, via: sms }\n    - { target: carol, via: sms }",
        );
    let (state, provider) = setup_with(&cfg).await;
    fire_alerts(&state, 1).await;
    let t0 = Timestamp::now();

    // alice takes texts; carol doesn't, so carol's sms step becomes a call.
    escalation::tick(&state, &at(t0)).await.unwrap();
    escalation::tick(&state, &at(t0 + SignedDuration::from_mins(5)))
        .await
        .unwrap();
    assert_eq!(texts(&provider).len(), 1);
    assert_eq!(texts(&provider)[0].0, ALICE);
    assert_eq!(calls(&provider), ["+15550000003"]);
}

#[tokio::test]
async fn texting_off_calls_instead_and_ignores_replies() {
    let cfg = CONFIG
        .replace(
            "provider: { type: log, sms: true }",
            "provider: { type: log }",
        )
        .replace(
            "    - { target: oncall, attempts: 2 }\n    - { target: carol }",
            "    - { target: oncall, via: sms }\n    - { target: carol }",
        );
    let (state, provider) = setup_with(&cfg).await;
    fire_alerts(&state, 1).await;

    escalation::tick(&state, &at(Timestamp::now()))
        .await
        .unwrap();
    assert!(texts(&provider).is_empty());
    assert_eq!(calls(&provider), [ALICE]);

    // A reply that reaches the webhook anyway is rejected and acks nothing.
    let form = serde_urlencoded::to_string([("From", ALICE), ("Body", "ACK")]).unwrap();
    let resp = router(state.clone())
        .oneshot(
            Request::post("/callbacks/mock/sms")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        state.db.list(true, 10).await.unwrap()[0].status,
        status::TRIGGERED
    );
}

// --- Silences -------------------------------------------------------------

/// Start a silence through the API; returns its JSON.
async fn silence(state: &Arc<AppState>, body: serde_json::Value) -> serde_json::Value {
    let (status, json) = send(
        state,
        "POST",
        "/api/silences",
        Some("api-secret"),
        body.to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{json}");
    json
}

async fn api_get(state: &Arc<AppState>, uri: &str) -> serde_json::Value {
    let (status, json) = send(state, "GET", uri, Some("api-secret"), String::new()).await;
    assert_eq!(status, StatusCode::OK);
    json
}

#[tokio::test]
async fn silence_holds_pages_until_it_expires() {
    let (state, provider) = setup().await;
    let s = silence(
        &state,
        serde_json::json!({ "for": "1h", "reason": "db maintenance", "by": "ops" }),
    )
    .await;
    assert_eq!(s["active"], true);
    assert_eq!(s["reason"], "db maintenance");
    assert_eq!(s["created_by"], "ops");
    assert_eq!(
        api_get(&state, "/api/oncall").await["silenced"]["id"],
        s["id"]
    );

    // Incidents are still opened, acknowledged and resolved as usual.
    fire_alerts(&state, 3).await;
    let t0 = Timestamp::now();
    escalation::tick(&state, &at(t0)).await.unwrap();
    escalation::tick(&state, &at(t0 + SignedDuration::from_mins(30)))
        .await
        .unwrap();
    assert!(calls(&provider).is_empty());
    let open = state.db.list(true, 10).await.unwrap();
    assert_eq!(open.len(), 3);
    // The cursor doesn't move while held.
    assert!(open.iter().all(|i| i.step_index == 0 && i.attempt == 0));
    // Acked or resolved during the silence: never paged.
    let by_title = |t: &str| open.iter().find(|i| i.title == t).unwrap().id.clone();
    let acked = by_title("Alert0");
    send(
        &state,
        "POST",
        &format!("/api/incidents/{acked}/ack"),
        Some("api-secret"),
        "{}".into(),
    )
    .await;
    send(
        &state,
        "POST",
        "/webhook/grafana",
        Some("hook-secret"),
        alert("resolved", "Alert1"),
    )
    .await;

    // Once it expires, what is still triggered pages from where it left off.
    escalation::tick(&state, &at(t0 + SignedDuration::from_mins(61)))
        .await
        .unwrap();
    assert_eq!(calls(&provider), ["+15550000001"]);
    let paged = state.db.get(&by_title("Alert2")).await.unwrap().unwrap();
    assert_eq!(paged.attempt, 1);
}

#[tokio::test]
async fn removing_a_silence_resumes_paging() {
    let (state, provider) = setup().await;
    let s = silence(&state, serde_json::json!({ "for": "2h", "by": "  " })).await;
    let id = s["id"].as_str().unwrap();
    assert_eq!(s["created_by"], "api");
    fire_alerts(&state, 1).await;
    let t0 = Timestamp::now();
    escalation::tick(&state, &at(t0)).await.unwrap();
    assert!(calls(&provider).is_empty());
    assert_eq!(
        api_get(&state, "/api/silences")
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // A typo in a field name is rejected, and the silence stays.
    let (status, _) = send(
        &state,
        "DELETE",
        &format!("/api/silences/{id}"),
        Some("api-secret"),
        serde_json::json!({ "byy": "alice" }).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, removed) = send(
        &state,
        "DELETE",
        &format!("/api/silences/{id}"),
        Some("api-secret"),
        serde_json::json!({ "by": "alice" }).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(removed["active"], false);
    assert_eq!(removed["removed_by"], "alice");
    escalation::tick(&state, &at(t0)).await.unwrap();
    assert_eq!(calls(&provider), ["+15550000001"]);

    // Gone from the active list, still in the history.
    assert!(api_get(&state, "/api/silences")
        .await
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(api_get(&state, "/api/silences?all=true").await[0]["id"], id);
    assert!(api_get(&state, "/api/oncall").await["silenced"].is_null());

    let delete = |uri: String| {
        let state = state.clone();
        async move {
            send(&state, "DELETE", &uri, Some("api-secret"), "{}".into())
                .await
                .0
        }
    };
    assert_eq!(
        delete(format!("/api/silences/{id}")).await,
        StatusCode::CONFLICT
    );
    assert_eq!(
        delete("/api/silences/nope".into()).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn overlapping_silences_hold_until_the_last_ends() {
    let (state, provider) = setup().await;
    silence(&state, serde_json::json!({ "for": "1h" })).await;
    silence(&state, serde_json::json!({ "for": "3h" })).await;
    fire_alerts(&state, 1).await;
    let t0 = Timestamp::now();
    escalation::tick(&state, &at(t0 + SignedDuration::from_mins(90)))
        .await
        .unwrap();
    assert!(calls(&provider).is_empty());
    escalation::tick(&state, &at(t0 + SignedDuration::from_mins(181)))
        .await
        .unwrap();
    assert_eq!(calls(&provider).len(), 1);
}

#[tokio::test]
async fn rejects_bad_silences() {
    let (state, _) = setup().await;
    let post = |body: String| {
        let state = state.clone();
        async move {
            send(&state, "POST", "/api/silences", Some("api-secret"), body)
                .await
                .0
        }
    };
    let past = (Timestamp::now() - SignedDuration::from_mins(1)).to_string();
    // Stored in whole seconds, so this would end before it started.
    let next_second = Timestamp::from_second(Timestamp::now().as_second())
        .unwrap()
        .checked_add(SignedDuration::from_millis(999))
        .unwrap()
        .to_string();
    let too_far = (Timestamp::now() + SignedDuration::from_hours(8 * 24)).to_string();
    for body in [
        serde_json::json!({}),
        serde_json::json!({ "for": "1h", "until": too_far }),
        serde_json::json!({ "for": "8d" }),
        serde_json::json!({ "for": "99999999999d" }),
        serde_json::json!({ "for": "2 hours" }),
        serde_json::json!({ "for": "0s" }),
        serde_json::json!({ "until": past }),
        serde_json::json!({ "until": next_second }),
        serde_json::json!({ "until": too_far }),
        serde_json::json!({ "until": "tomorrow" }),
        serde_json::json!({ "for": "1h", "reason": "x".repeat(501) }),
        serde_json::json!({ "for": "1h", "by": "x".repeat(101) }),
    ] {
        assert_eq!(
            post(body.to_string()).await,
            StatusCode::BAD_REQUEST,
            "{body}"
        );
    }
    // A typo in a field name isn't silently ignored.
    assert_eq!(
        post(serde_json::json!({ "for": "1h", "reson": "x" }).to_string()).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (status, _) = send(&state, "POST", "/api/silences", None, "{}".into()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(state
        .db
        .active_silence(Timestamp::now().as_second())
        .await
        .unwrap()
        .is_none());
    // An RFC 3339 end time works too.
    let until = (Timestamp::now() + SignedDuration::from_hours(2)).to_string();
    silence(&state, serde_json::json!({ "until": until })).await;
}

// --- Dashboard --------------------------------------------------------------

const DASHBOARD: &str = "dashboard: { enabled: true, user_header: X-Forwarded-User }\n";

/// A request with arbitrary headers; returns status, headers and body.
async fn raw(
    state: &Arc<AppState>,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = router(state.clone())
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
}

const JSON: (&str, &str) = ("content-type", "application/json");
const UI: (&str, &str) = ("x-callmemaybe-dashboard", "1");

#[tokio::test]
async fn dashboard_is_off_by_default() {
    let (state, _) = setup().await;
    for uri in ["/ui", "/ui/app.js", "/ui/api/oncall"] {
        let (status, _, _) = raw(&state, "GET", uri, &[], "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
}

#[tokio::test]
async fn dashboard_serves_locked_down_pages() {
    let (state, _) = setup_with(&format!(
        "{CONFIG}dashboard: {{ enabled: true, no_sign_in: true }}\n"
    ))
    .await;
    // With no_sign_in, a request must say which host it's for.
    let (status, _, _) = raw(&state, "GET", "/ui/", &[], "").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = raw(&state, "GET", "http://localhost:8080/ui/", &[], "").await;
    assert_eq!(status, StatusCode::OK, "HTTP/2-style authority in the URI");
    for (uri, kind) in [
        ("/ui", "text/html"),
        ("/ui/", "text/html"),
        ("/ui/app.js", "text/javascript"),
        ("/ui/app.css", "text/css"),
    ] {
        let (status, headers, body) = raw(&state, "GET", uri, &[("host", "localhost")], "").await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert!(!body.is_empty());
        assert!(headers["content-type"].to_str().unwrap().starts_with(kind));
        let csp = headers["content-security-policy"].to_str().unwrap();
        assert!(csp.contains("script-src 'self'"), "{csp}");
        assert!(!csp.contains("unsafe"), "{csp}");
        assert_eq!(headers["x-frame-options"], "DENY");
    }
}

#[tokio::test]
async fn dashboard_api_needs_no_token_but_writes_need_its_header() {
    let (state, provider) = setup_with(&format!("{CONFIG}{DASHBOARD}")).await;
    let user = ("x-forwarded-user", "carol");
    // Without the proxy's user header (e.g. straight to the pod), refused.
    for uri in ["/ui/", "/ui/api/oncall"] {
        let (status, _, _) = raw(&state, "GET", uri, &[], "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        let (status, _, _) = raw(&state, "GET", uri, &[("x-forwarded-user", " ")], "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
    }
    let (status, _, body) = raw(&state, "GET", "/ui/api/oncall", &[user], "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("alice"));

    // Without the dashboard header, a write is refused (another site could
    // send this from a signed-in browser).
    let page = r#"{"title": "Test page"}"#;
    let (status, _, _) = raw(&state, "POST", "/ui/api/incidents", &[JSON, user], page).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(state.db.list(true, 10).await.unwrap().is_empty());
    let (status, _, body) = raw(&state, "POST", "/ui/api/incidents", &[JSON, UI, user], page).await;
    assert_eq!(status, StatusCode::CREATED);
    let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    escalation::tick(&state, &at(Timestamp::now()))
        .await
        .unwrap();
    assert_eq!(calls(&provider).len(), 1);

    // The proxy's user header names who acknowledged, over any `by`.
    let (_, _, body) = raw(&state, "GET", "/ui/api/me", &[user], "").await;
    assert_eq!(body, r#"{"sign_out":false,"user":"carol"}"#);
    let (status, _, _) = raw(
        &state,
        "POST",
        &format!("/ui/api/incidents/{id}/ack"),
        &[JSON, UI, user],
        r#"{"by": "mallory"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let inc = state.db.get(&id).await.unwrap().unwrap();
    assert_eq!(inc.acknowledged_by.as_deref(), Some("carol"));

    let (status, _, body) = raw(
        &state,
        "POST",
        "/ui/api/silences",
        &[JSON, UI, user],
        r#"{"for": "1h"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(body.contains(r#""created_by":"carol""#), "{body}");

    // A long user name is kept whole; one too long to be an email is refused.
    let long = format!("{}@example.com", "a".repeat(254 - "@example.com".len()));
    let (status, _, body) = raw(
        &state,
        "GET",
        "/ui/api/me",
        &[("x-forwarded-user", &long)],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(&long), "{body}");
    let longer = format!("a{long}");
    let (status, _, _) = raw(
        &state,
        "GET",
        "/ui/api/me",
        &[("x-forwarded-user", &longer)],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn token_api_ignores_the_dashboard_user_header() {
    let (state, _) = setup_with(&format!("{CONFIG}{DASHBOARD}")).await;
    let (_, inc) = send(
        &state,
        "POST",
        "/api/incidents",
        Some("api-secret"),
        r#"{"title": "t"}"#.into(),
    )
    .await;
    let id = inc["id"].as_str().unwrap();
    let (status, _, _) = raw(
        &state,
        "POST",
        &format!("/api/incidents/{id}/ack"),
        &[
            JSON,
            ("authorization", "Bearer api-secret"),
            ("x-forwarded-user", "carol"),
        ],
        r#"{"by": "ops"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let inc = state.db.get(id).await.unwrap().unwrap();
    assert_eq!(inc.acknowledged_by.as_deref(), Some("ops"));
    // And the dashboard's API isn't reachable with the token alone when the
    // dashboard is off.
    let (state, _) = setup().await;
    let (status, _, _) = raw(
        &state,
        "GET",
        "/ui/api/oncall",
        &[("authorization", "Bearer api-secret")],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn api_lists_upcoming_shifts() {
    let (state, _) = setup().await;
    let (status, body) = send(
        &state,
        "GET",
        "/api/schedule?days=7",
        Some("api-secret"),
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Alice is pinned on call by an override for the whole test config.
    let shifts = body["shifts"].as_array().unwrap();
    assert_eq!(shifts.len(), 1);
    assert_eq!(shifts[0]["person"], "alice");
    assert_eq!(shifts[0]["is_override"], true);
    assert_eq!(shifts[0]["start"], body["from"]);
    assert_eq!(shifts[0]["end"], body["to"]);
}

// --- Google sign-in ----------------------------------------------------------

/// Forms the fake token endpoint was sent.
type Forms = Arc<Mutex<Vec<Vec<(String, String)>>>>;

/// A stand-in for Google's token endpoint. Answers every code with an ID
/// token holding `claims` (unsigned; the app trusts the TLS connection) and
/// records each form it was sent.
async fn fake_google(claims: Arc<Mutex<serde_json::Value>>, forms: Forms) -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
    let app = axum::Router::new()
        // Sends the exchange elsewhere; the app mustn't follow.
        .route(
            "/moved",
            axum::routing::post(|| async {
                (StatusCode::TEMPORARY_REDIRECT, [("location", "/token")])
            }),
        )
        .route(
            "/token",
            axum::routing::post(move |body: axum::body::Bytes| {
                let claims = claims.clone();
                let forms = forms.clone();
                async move {
                    forms
                        .lock()
                        .unwrap()
                        .push(serde_urlencoded::from_bytes(&body).unwrap());
                    let payload = B64.encode(claims.lock().unwrap().to_string());
                    axum::Json(serde_json::json!({ "id_token": format!("e30.{payload}.sig") }))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn set_cookies(headers: &axum::http::HeaderMap) -> Vec<String> {
    headers
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect()
}

/// `name=value` of the cookie `name` among `set`.
fn cookie_pair(set: &[String], name: &str) -> String {
    set.iter()
        .find(|c| c.starts_with(&format!("{name}=")))
        .unwrap_or_else(|| panic!("no {name} cookie in {set:?}"))
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn google_token_exchange_does_not_follow_redirects() {
    let claims = Arc::new(Mutex::new(serde_json::json!({})));
    let forms: Forms = Default::default();
    let google = fake_google(claims, forms.clone()).await;
    let config = format!(
        "{CONFIG}dashboard:\n  enabled: true\n  google:\n    client_id: cid\n    client_secret: csecret\n    domains: [example.com]\n    token_url: {google}/moved\n"
    );
    let (state, _) = setup_with(&config).await;
    let (_, headers, _) = raw(&state, "GET", "/ui/auth/login", &[], "").await;
    let location = headers["location"].to_str().unwrap().to_string();
    let query: Vec<(String, String)> =
        serde_urlencoded::from_str(location.split_once('?').unwrap().1).unwrap();
    let st = &query.iter().find(|(k, _)| k == "state").unwrap().1;
    let login_cookie = cookie_pair(&set_cookies(&headers), "cmm_login");

    let callback = format!("/ui/auth/callback?code=c1&state={st}");
    let (status, headers, _) =
        raw(&state, "GET", &callback, &[("cookie", &login_cookie)], "").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(!set_cookies(&headers)
        .iter()
        .any(|c| c.starts_with("cmm_session=") && !c.starts_with("cmm_session=;")));
    // The secret went only to the configured URL, not where it pointed.
    assert!(forms.lock().unwrap().is_empty());
}

#[tokio::test]
async fn google_sign_in_guards_the_dashboard() {
    use sha2::{Digest, Sha256};
    let claims = Arc::new(Mutex::new(serde_json::Value::Null));
    let forms = Arc::new(Mutex::new(Vec::new()));
    let google = fake_google(claims.clone(), forms.clone()).await;
    let config = format!(
        "{CONFIG}dashboard:\n  enabled: true\n  google:\n    client_id: cid\n    client_secret: csecret\n    domains: [example.com]\n    token_url: {google}/token\n"
    );
    let (state, _) = setup_with(&config).await;

    // Not signed in: the page (no data in it) loads, and its script is sent
    // to sign in by the API's answer.
    let (status, _, _) = raw(&state, "GET", "/ui/", &[], "").await;
    assert_eq!(status, StatusCode::OK);
    let (status, headers, _) = raw(&state, "GET", "/ui/api/oncall", &[], "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(headers["x-callmemaybe-sign-in"], "/ui/auth/login");
    // The script and styles aren't secret.
    let (status, _, _) = raw(&state, "GET", "/ui/app.js", &[], "").await;
    assert_eq!(status, StatusCode::OK);

    // Sign in: off to Google, with state, nonce and a PKCE challenge.
    let sign_in = |claim_overrides: serde_json::Value| {
        let state = state.clone();
        let claims = claims.clone();
        async move {
            let (status, headers, _) = raw(&state, "GET", "/ui/auth/login", &[], "").await;
            assert_eq!(status, StatusCode::FOUND);
            let location = headers["location"].to_str().unwrap().to_string();
            let query: Vec<(String, String)> =
                serde_urlencoded::from_str(location.split_once('?').unwrap().1).unwrap();
            let get = |k: &str| query.iter().find(|(f, _)| f == k).unwrap().1.clone();
            let login_cookie = cookie_pair(&set_cookies(&headers), "cmm_login");
            let mut c = serde_json::json!({
                "iss": "https://accounts.google.com",
                "aud": "cid",
                "exp": Timestamp::now().as_second() + 3600,
                "nonce": get("nonce"),
                "email": "alice@example.com",
                "email_verified": true,
                "hd": "example.com",
            });
            for (k, v) in claim_overrides.as_object().unwrap() {
                c[k] = v.clone();
            }
            *claims.lock().unwrap() = c;
            (get("state"), get("code_challenge"), login_cookie)
        }
    };

    let (st, challenge, login_cookie) = sign_in(serde_json::json!({})).await;
    let callback = format!("/ui/auth/callback?code=c1&state={st}");
    let (status, headers, _) =
        raw(&state, "GET", &callback, &[("cookie", &login_cookie)], "").await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(headers["location"], "/ui/");
    let set = set_cookies(&headers);
    let session = cookie_pair(&set, "cmm_session");
    assert!(set
        .iter()
        .any(|c| c.starts_with("cmm_login=;") && c.contains("Max-Age=0")));
    // The app sent the code, its secret and the PKCE verifier to Google.
    let form = forms.lock().unwrap()[0].clone();
    let field = |k: &str| form.iter().find(|(f, _)| f == k).unwrap().1.clone();
    assert_eq!(field("code"), "c1");
    assert_eq!(field("client_secret"), "csecret");
    assert_eq!(
        field("redirect_uri"),
        "https://pager.example.com/ui/auth/callback"
    );
    let verifier = field("code_verifier");
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
    assert_eq!(B64.encode(Sha256::digest(verifier.as_bytes())), challenge);

    // Signed in: the dashboard works and records who acted.
    let cookie = ("cookie", session.as_str());
    let (status, _, body) = raw(&state, "GET", "/ui/api/me", &[cookie], "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"sign_out":true,"user":"alice@example.com"}"#);
    let (status, _, _) = raw(&state, "GET", "/ui/", &[cookie], "").await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, body) = raw(
        &state,
        "POST",
        "/ui/api/incidents",
        &[JSON, UI, cookie],
        r#"{"title": "t"}"#,
    )
    .await;
    let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    raw(
        &state,
        "POST",
        &format!("/ui/api/incidents/{id}/ack"),
        &[JSON, UI, cookie],
        r#"{"by": "mallory"}"#,
    )
    .await;
    let inc = state.db.get(&id).await.unwrap().unwrap();
    assert_eq!(inc.acknowledged_by.as_deref(), Some("alice@example.com"));

    // Sign out clears the cookie, and leaves you on a page of our own.
    let (status, _, body) = raw(&state, "GET", "/ui/auth/signed-out", &[], "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("signed out"), "{body}");
    let (status, headers, _) = raw(&state, "POST", "/ui/api/logout", &[UI, cookie], "").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(set_cookies(&headers)[0].starts_with("cmm_session=;"));

    // A sign-in attempt cookie (anyone can get one) isn't a session.
    let (_, headers, _) = raw(&state, "GET", "/ui/auth/login", &[], "").await;
    let attempt = cookie_pair(&set_cookies(&headers), "cmm_login");
    let as_session = attempt.replacen("cmm_login=", "cmm_session=", 1);
    let (status, _, _) = raw(
        &state,
        "GET",
        "/ui/api/oncall",
        &[("cookie", &as_session)],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A forged session, a mismatched state, or no sign-in cookie: refused.
    let (status, _, _) = raw(
        &state,
        "GET",
        "/ui/api/oncall",
        &[("cookie", "cmm_session=eyJ9.bad")],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (st, _, login_cookie) = sign_in(serde_json::json!({})).await;
    let (status, _, _) = raw(
        &state,
        "GET",
        &format!("/ui/auth/callback?code=c1&state=not-{st}"),
        &[("cookie", &login_cookie)],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = raw(
        &state,
        "GET",
        &format!("/ui/auth/callback?code=c1&state={st}"),
        &[],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // An account from another domain, or a personal one: no session.
    for overrides in [
        serde_json::json!({ "email": "bob@other.com", "hd": "other.com" }),
        serde_json::json!({ "email": "bob@gmail.com", "hd": null }),
    ] {
        let (st, _, login_cookie) = sign_in(overrides).await;
        let (status, headers, body) = raw(
            &state,
            "GET",
            &format!("/ui/auth/callback?code=c2&state={st}"),
            &[("cookie", &login_cookie)],
            "",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(
            body.contains("can&#39;t use this dashboard") || body.contains("can't use"),
            "{body}"
        );
        assert!(!set_cookies(&headers)
            .iter()
            .any(|c| c.starts_with("cmm_session=")));
    }

    // The user header is ignored when Google sign-in is on (and the config
    // refuses both at once).
    assert!(Config::parse(&format!(
        "{CONFIG}dashboard:\n  enabled: true\n  user_header: X-Forwarded-User\n  google: {{ client_id: c, client_secret: s, domains: [example.com] }}\n"
    ))
    .is_err());
    let (status, _, _) = raw(
        &state,
        "GET",
        "/ui/api/oncall",
        &[("x-forwarded-user", "alice@example.com")],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn no_sign_in_only_answers_local_requests() {
    let (state, _) = setup_with(&format!(
        "{CONFIG}dashboard: {{ enabled: true, no_sign_in: true }}\n"
    ))
    .await;
    for (host, want) in [
        ("localhost:8080", StatusCode::OK),
        ("127.0.0.1", StatusCode::OK),
        ("[::1]:8080", StatusCode::OK),
        ("pager.example.com", StatusCode::OK),
        // DNS rebinding: someone else's name pointed at this machine.
        ("evil.example.net", StatusCode::FORBIDDEN),
        ("localhost.evil.example.net", StatusCode::FORBIDDEN),
    ] {
        for uri in ["/ui/", "/ui/api/oncall"] {
            let (status, _, _) = raw(&state, "GET", uri, &[("host", host)], "").await;
            assert_eq!(status, want, "{host} {uri}");
        }
    }
}

#[tokio::test]
async fn schedule_says_when_it_was_cut_short() {
    let config = CONFIG
        .replace("shift_length: 7d", "shift_length: 5m")
        .replace(
            "overrides:\n  # Pin the rotation so the test doesn't depend on today's date.\n  - { person: alice, start: 2000-01-01T00:00:00Z, end: 2100-01-01T00:00:00Z }\n",
            "overrides: []\n",
        );
    assert!(config.contains("shift_length: 5m") && config.contains("overrides: []"));
    let (state, _) = setup_with(&config).await;
    let (_, body) = send(
        &state,
        "GET",
        "/api/schedule?days=90",
        Some("api-secret"),
        String::new(),
    )
    .await;
    assert_eq!(body["truncated"], true);
    let shifts = body["shifts"].as_array().unwrap();
    assert_eq!(body["to"], shifts.last().unwrap()["end"]);
    let (_, body) = send(
        &state,
        "GET",
        "/api/schedule?days=1",
        Some("api-secret"),
        String::new(),
    )
    .await;
    assert_eq!(body["truncated"], false);
}
