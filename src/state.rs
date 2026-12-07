use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use anyhow::Result;
use tokio::sync::{watch, Notify};

use crate::{
    auth::GoogleLogin,
    config::Config,
    db::{Cursor, Db, NewCall},
    provider::Provider,
    schedule::Schedule,
};

pub struct AppState {
    pub config: Config,
    pub schedule: Schedule,
    pub db: Db,
    pub provider: Arc<dyn Provider>,
    /// Poked when a new incident is created, or a silence is removed, so
    /// escalation runs immediately.
    pub wake: Notify,
    /// Set to `true` to stop the escalation loop from starting new calls.
    pub shutdown: watch::Sender<bool>,
    /// Calls that were placed but couldn't be saved, keyed by incident id.
    /// Retried every tick; those incidents aren't dialed again until saved.
    pub pending_saves: Mutex<HashMap<String, (NewCall, Cursor)>>,
    /// The silence the escalation loop last saw holding pages, so it logs
    /// once when paging is held and once when it resumes.
    pub silenced_by: Mutex<Option<String>>,
    /// Google sign-in for the dashboard, if `dashboard.google` is set.
    pub google: Option<GoogleLogin>,
}

impl AppState {
    pub async fn from_config(config: Config) -> Result<Self> {
        let provider = crate::provider::build(&config)?;
        let db = Db::connect(&config.database.path).await?;
        Ok(Self::new(config, db, provider))
    }

    /// Panics if Google sign-in can't be set up (no random numbers or TLS),
    /// which only happens at startup.
    pub fn new(config: Config, db: Db, provider: Arc<dyn Provider>) -> Self {
        let google = GoogleLogin::new(&config).expect("setting up Google sign-in");
        Self {
            google,
            schedule: Schedule::new(&config),
            config,
            db,
            provider,
            wake: Notify::new(),
            shutdown: watch::Sender::new(false),
            pending_saves: Mutex::new(HashMap::new()),
            silenced_by: Mutex::new(None),
        }
    }

    pub fn has_pending_save(&self, incident_id: &str) -> bool {
        self.pending_saves.lock().unwrap().contains_key(incident_id)
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown.borrow()
    }
}
