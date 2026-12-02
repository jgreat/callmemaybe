use std::sync::Arc;

use anyhow::Result;
use tokio::sync::{watch, Notify};

use crate::{config::Config, db::Db, provider::VoiceProvider, schedule::Schedule};

pub struct AppState {
    pub config: Config,
    pub schedule: Schedule,
    pub db: Db,
    pub provider: Arc<dyn VoiceProvider>,
    /// Poked when a new incident is created so escalation runs immediately.
    pub wake: Notify,
    /// Set to `true` to stop the escalation loop from starting new calls.
    pub shutdown: watch::Sender<bool>,
}

impl AppState {
    pub async fn from_config(config: Config) -> Result<Self> {
        let provider = crate::provider::build(&config)?;
        let db = Db::connect(&config.database.path).await?;
        Ok(Self::new(config, db, provider))
    }

    pub fn new(config: Config, db: Db, provider: Arc<dyn VoiceProvider>) -> Self {
        Self {
            schedule: Schedule::new(&config),
            config,
            db,
            provider,
            wake: Notify::new(),
            shutdown: watch::Sender::new(false),
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown.borrow()
    }
}
