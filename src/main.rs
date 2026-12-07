use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result};
use callmemaybe::{
    config::{Channel, Config},
    escalation, http,
    state::AppState,
};
use jiff::Timestamp;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if std::env::var("LOG_FORMAT").as_deref() == Ok("json") {
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    let path = std::env::args()
        .nth(1)
        .or_else(|| std::env::var("CALLMEMAYBE_CONFIG").ok())
        .unwrap_or_else(|| "config.yaml".into());
    let config = Config::load(&path)?;
    let listen = config.server.listen.clone();

    let state = Arc::new(AppState::from_config(config).await?);
    let oncall = state.schedule.oncall_at(Timestamp::now());
    info!(
        provider = state.provider.name(),
        oncall = %oncall.person.name,
        until = %oncall.until,
        "callmemaybe starting"
    );
    let sms_steps = state
        .config
        .escalation
        .steps
        .iter()
        .any(|s| s.via == Channel::Sms);
    if sms_steps && !state.config.provider.sms_enabled() {
        warn!(
            "escalation has via: sms steps but texting is off, so they will call instead; \
             set provider.sms: true to text"
        );
    }

    let dash = &state.config.dashboard;
    if dash.enabled && dash.no_sign_in {
        warn!("dashboard.no_sign_in is set: anyone who can reach /ui can use it");
    }

    let escalation = tokio::spawn(escalation::run(state.clone()));

    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("binding {listen}"))?;
    info!(%listen, "listening");
    let signal_state = state.clone();
    axum::serve(listener, http::router(state))
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            // Stop new pages right away, while HTTP drains.
            signal_state.shutdown.send_replace(true);
        })
        .await?;

    // Let in-flight calls finish and be recorded, so a restart doesn't dial
    // the same people again. Fits within Kubernetes' default 30s grace.
    match tokio::time::timeout(ESCALATION_DRAIN_TIMEOUT, escalation).await {
        Ok(_) => info!("shutdown complete"),
        Err(_) => warn!("timed out waiting for in-flight pages to finish"),
    }
    Ok(())
}

/// Longer than the Twilio request timeout (15s) plus DB writes. In-flight
/// calls (up to `escalation::MAX_CONCURRENT_CALLS`) run in parallel, so this
/// doesn't grow with their number.
const ESCALATION_DRAIN_TIMEOUT: Duration = Duration::from_secs(20);

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
    info!("shutting down");
}
