//! A provider that only logs. Useful for local development and dry runs.

use anyhow::Result;
use async_trait::async_trait;
use axum::http::StatusCode;

use super::{CallRequest, CallbackRequest, CallbackResponse, Provider, SmsRequest};

pub struct LogProvider;

#[async_trait]
impl Provider for LogProvider {
    fn name(&self) -> &'static str {
        "log"
    }

    async fn place_call(&self, req: CallRequest<'_>) -> Result<String> {
        tracing::warn!(
            incident = req.incident_id,
            to = req.to,
            message = req.message,
            "log provider: would place call (no call made)"
        );
        Ok(format!("log-{}", uuid::Uuid::new_v4()))
    }

    async fn send_sms(&self, req: SmsRequest<'_>) -> Result<String> {
        tracing::warn!(
            incident = req.incident_id,
            to = req.to,
            body = req.body,
            "log provider: would send text (no text sent)"
        );
        Ok(format!("log-{}", uuid::Uuid::new_v4()))
    }

    async fn handle_callback(&self, _req: CallbackRequest<'_>) -> CallbackResponse {
        CallbackResponse::error(StatusCode::NOT_FOUND, "log provider has no callbacks")
    }

    fn sms_response(&self, text: Option<&str>) -> CallbackResponse {
        CallbackResponse {
            status: StatusCode::OK,
            content_type: "text/plain",
            body: text.unwrap_or_default().to_string(),
            event: None,
        }
    }
}
