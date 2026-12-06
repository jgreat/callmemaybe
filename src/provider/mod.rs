//! Pluggable paging providers.
//!
//! A provider does three things:
//! 1. Places an outbound call that reads out a message and asks the callee to
//!    press 1 to acknowledge.
//! 2. Sends a text message that the recipient can reply to.
//! 3. Handles the provider's HTTP callbacks (mounted at
//!    `/callbacks/{provider name}/...`) and reports a keypress on a call or a
//!    text reply.
//!
//! To add a provider, implement [`Provider`], add a variant to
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

pub struct SmsRequest<'a> {
    pub incident_id: &'a str,
    /// E.164 number to text.
    pub to: &'a str,
    /// Message body, including the reply instructions.
    pub body: &'a str,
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

/// An inbound text message. The provider only authenticates and parses it;
/// [`crate::sms`] decides what it means and what to answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmsReply {
    /// E.164 number the text came from.
    pub from: String,
    pub text: String,
}

/// What an authenticated callback reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackEvent {
    /// Someone acknowledged an incident during a call.
    Ack(Ack),
    /// A text arrived. The HTTP handler replaces the response body with
    /// [`Provider::sms_response`] for the answer.
    Sms(SmsReply),
}

#[derive(Debug)]
pub struct CallbackResponse {
    pub status: StatusCode,
    pub content_type: &'static str,
    pub body: String,
    pub event: Option<CallbackEvent>,
}

impl CallbackResponse {
    pub fn error(status: StatusCode, msg: &str) -> Self {
        Self {
            status,
            content_type: "text/plain",
            body: msg.to_string(),
            event: None,
        }
    }
}

#[async_trait]
pub trait Provider: Send + Sync {
    /// Short identifier used in callback URLs.
    fn name(&self) -> &'static str;

    /// Start an outbound call. Returns the provider's call id.
    async fn place_call(&self, req: CallRequest<'_>) -> Result<String>;

    /// Send a text message. Returns the provider's message id.
    async fn send_sms(&self, req: SmsRequest<'_>) -> Result<String>;

    /// Handle an inbound callback. Implementations must authenticate the
    /// request (e.g. verify a signature) before returning an event.
    async fn handle_callback(&self, req: CallbackRequest<'_>) -> CallbackResponse;

    /// The HTTP response that answers an inbound text with `text`, or with
    /// nothing if `text` is `None`.
    fn sms_response(&self, text: Option<&str>) -> CallbackResponse;
}

pub fn build(cfg: &Config) -> Result<Arc<dyn Provider>> {
    Ok(match &cfg.provider {
        ProviderConfig::Twilio {
            account_sid,
            auth_token,
            from_number,
            voice,
            api_base,
            // Checked in escalation and the callback handler.
            sms: _,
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
        ProviderConfig::Log { .. } => Arc::new(log::LogProvider),
    })
}
