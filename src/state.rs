use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use anyhow::Result;
use tokio::sync::{watch, Notify};

use crate::{
    config::Config,
    db::{Cursor, Db, NewCall},
    provider::VoiceProvider,
    schedule::Schedule,
};

pub struct AppState {
    pub config: Config,
    pub schedule: Schedule,
    pub db: Db,
    pub provider: Arc<dyn VoiceProvider>,
    /// Poked when a new incident is created so escalation runs immediately.
    pub wake: Notify,
    /// Set to `true` to stop the escalation loop from starting new calls.
    pub shutdown: watch::Sender<bool>,
    /// Calls that were placed but couldn't be saved, keyed by incident id.
    /// Retried every tick; those incidents aren't dialed again until saved.
    pub pending_saves: Mutex<HashMap<String, (NewCall, Cursor)>>,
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
            pending_saves: Mutex::new(HashMap::new()),
        }
    }

    pub fn has_pending_save(&self, incident_id: &str) -> bool {
        self.pending_saves.lock().unwrap().contains_key(incident_id)
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown.borrow()
    }
}
