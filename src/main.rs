use std::sync::Arc;

use anyhow::{Context, Result};
use callmemaybe::{config::Config, escalation, http, state::AppState};
use chrono::Utc;
use tracing::info;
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
    let oncall = state.schedule.oncall_at(Utc::now());
    info!(
        provider = state.provider.name(),
        oncall = %oncall.person.name,
        until = %oncall.until,
        "callmemaybe starting"
    );

    tokio::spawn(escalation::run(state.clone()));

    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("binding {listen}"))?;
    info!(%listen, "listening");
    axum::serve(listener, http::router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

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
