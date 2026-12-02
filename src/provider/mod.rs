//! Pluggable voice providers.
//!
//! A provider does two things:
//! 1. Places an outbound call that reads out a message and asks the callee to
//!    press 1 to acknowledge.
//! 2. Handles the provider's HTTP callbacks (mounted at
//!    `/callbacks/{provider name}/...`) and reports when someone acknowledged.
//!
//! To add a provider, implement [`VoiceProvider`], add a variant to
//! [`crate::config::ProviderConfig`], and wire it up in [`build`].

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};

use crate::config::{Config, ProviderConfig};

pub mod log;
pub mod twilio;

pub struct CallRequest<'a> {
    pub incident_id: &'a str,
    /// E.164 number to dial.
    pub to: &'a str,
    /// Text to read out.
    pub message: &'a str,
}

pub struct CallbackRequest<'a> {
    /// Path and query exactly as received, e.g. `/callbacks/twilio/gather/<id>`.
    pub path_and_query: &'a str,
    pub headers: &'a HeaderMap,
    pub body: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ack {
    pub incident_id: String,
    /// Who acknowledged (e.g. the phone number that pressed 1).
    pub by: String,
}

#[derive(Debug)]
pub struct CallbackResponse {
    pub status: StatusCode,
    pub content_type: &'static str,
    pub body: String,
    pub ack: Option<Ack>,
}

impl CallbackResponse {
    pub fn error(status: StatusCode, msg: &str) -> Self {
        Self {
            status,
            content_type: "text/plain",
            body: msg.to_string(),
            ack: None,
        }
    }
}

#[async_trait]
pub trait VoiceProvider: Send + Sync {
    /// Short identifier used in callback URLs.
    fn name(&self) -> &'static str;

    /// Start an outbound call. Returns the provider's call id.
    async fn place_call(&self, req: CallRequest<'_>) -> Result<String>;

    /// Handle an inbound callback. Implementations must authenticate the
    /// request (e.g. verify a signature) before returning an [`Ack`].
    async fn handle_callback(&self, req: CallbackRequest<'_>) -> CallbackResponse;
}

pub fn build(cfg: &Config) -> Result<Arc<dyn VoiceProvider>> {
    Ok(match &cfg.provider {
        ProviderConfig::Twilio {
            account_sid,
            auth_token,
            from_number,
            voice,
            api_base,
        } => Arc::new(twilio::Twilio::new(twilio::TwilioSettings {
            account_sid: account_sid.clone(),
            auth_token: auth_token.clone(),
            from_number: from_number.clone(),
            voice: voice.clone(),
            api_base: api_base
                .clone()
                .unwrap_or_else(|| twilio::DEFAULT_API_BASE.into()),
            public_url: cfg.server.public_url.clone(),
        })?),
        ProviderConfig::Log => Arc::new(log::LogProvider),
    })
}
