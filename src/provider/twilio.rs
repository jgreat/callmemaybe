//! Twilio Programmable Voice.
//!
//! Calls are created with inline TwiML that reads the alert and gathers one
//! digit. Twilio POSTs the digit to `/callbacks/twilio/gather/<incident id>`.
//!
//! Texts are sent with the Messages API. Replies arrive at
//! `/callbacks/twilio/sms`, which must be set as the number's messaging
//! webhook in the Twilio console; Twilio has no per-message reply URL.
//!
//! Every callback is authenticated with Twilio's `X-Twilio-Signature`.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use axum::http::StatusCode;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use subtle::ConstantTimeEq;

use super::{
    Ack, CallRequest, CallbackEvent, CallbackRequest, CallbackResponse, Provider, SmsReply,
    SmsRequest,
};

pub const DEFAULT_API_BASE: &str = "https://api.twilio.com";
const GATHER_PREFIX: &str = "/callbacks/twilio/gather/";
/// Set as the number's "A message comes in" webhook in the Twilio console.
pub const SMS_PATH: &str = "/callbacks/twilio/sms";
const TWIML: &str = "text/xml";

pub struct TwilioSettings {
    pub account_sid: String,
    pub auth_token: String,
    pub from_number: String,
    pub voice: Option<String>,
    pub api_base: String,
    pub public_url: String,
}

pub struct Twilio {
    s: TwilioSettings,
    client: reqwest::Client,
}

impl Twilio {
    pub fn new(s: TwilioSettings) -> Result<Self> {
        if s.auth_token.trim().is_empty() {
            bail!("Twilio auth token must not be empty (callback signatures would be forgeable)");
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self { s, client })
    }

    fn say(&self, text: &str) -> String {
        match &self.s.voice {
            Some(v) => format!(
                r#"<Say voice="{}">{}</Say>"#,
                xml_escape(v),
                xml_escape(text)
            ),
            None => format!("<Say>{}</Say>", xml_escape(text)),
        }
    }

    fn gather(&self, action: &str, text: &str) -> String {
        let prompt = format!("{text} Press 1 to acknowledge.");
        format!(
            r#"<Gather numDigits="1" timeout="8" method="POST" action="{}">{}<Pause length="1"/>{}</Gather>"#,
            xml_escape(action),
            self.say(&prompt),
            self.say(&prompt),
        )
    }

    /// POST to a Twilio REST resource (`Calls`, `Messages`) and return the
    /// new resource's sid.
    async fn create(&self, resource: &str, form: &[(&str, &str)]) -> Result<String> {
        let url = format!(
            "{}/2010-04-01/Accounts/{}/{resource}.json",
            self.s.api_base, self.s.account_sid
        );
        let resp = self
            .client
            .post(url)
            .basic_auth(&self.s.account_sid, Some(&self.s.auth_token))
            .form(form)
            .send()
            .await
            .context("calling Twilio API")?;
        let status = resp.status();
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        if !status.is_success() {
            bail!(
                "Twilio API returned {status}: {}",
                body.get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("(no message)")
            );
        }
        Ok(body
            .get("sid")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string())
    }

    pub fn call_twiml(&self, incident_id: &str, message: &str) -> String {
        let action = format!("{}{GATHER_PREFIX}{incident_id}", self.s.public_url);
        format!(
            "<Response>{}{}</Response>",
            self.gather(&action, message),
            self.say("No acknowledgement received. Goodbye.")
        )
    }
}

#[async_trait]
impl Provider for Twilio {
    fn name(&self) -> &'static str {
        "twilio"
    }

    async fn place_call(&self, req: CallRequest<'_>) -> Result<String> {
        let twiml = self.call_twiml(req.incident_id, req.message);
        self.create(
            "Calls",
            &[
                ("To", req.to),
                ("From", self.s.from_number.as_str()),
                ("Twiml", twiml.as_str()),
                ("Timeout", "30"),
            ],
        )
        .await
    }

    async fn send_sms(&self, req: SmsRequest<'_>) -> Result<String> {
        self.create(
            "Messages",
            &[
                ("To", req.to),
                ("From", self.s.from_number.as_str()),
                ("Body", req.body),
            ],
        )
        .await
    }

    async fn handle_callback(&self, req: CallbackRequest<'_>) -> CallbackResponse {
        let path = req.path_and_query.split('?').next().unwrap_or_default();
        let route = if path == SMS_PATH {
            Route::Sms
        } else if let Some(id) = path.strip_prefix(GATHER_PREFIX) {
            if uuid::Uuid::parse_str(id).is_err() {
                return CallbackResponse::error(StatusCode::NOT_FOUND, "not found");
            }
            Route::Gather(id)
        } else {
            return CallbackResponse::error(StatusCode::NOT_FOUND, "not found");
        };

        let params: Vec<(String, String)> = match serde_urlencoded::from_bytes(req.body) {
            Ok(p) => p,
            Err(_) => return CallbackResponse::error(StatusCode::BAD_REQUEST, "bad form body"),
        };
        let signature = req
            .headers
            .get("x-twilio-signature")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        let url = format!("{}{}", self.s.public_url, req.path_and_query);
        if !verify_signature(&self.s.auth_token, &url, &params, signature) {
            tracing::warn!(%url, "rejected Twilio callback with invalid signature");
            return CallbackResponse::error(StatusCode::FORBIDDEN, "invalid signature");
        }

        let param = |k: &str| {
            params
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
                .unwrap_or_default()
        };
        match route {
            Route::Sms => CallbackResponse {
                // Replaced with the answer by the HTTP handler.
                event: Some(CallbackEvent::Sms(SmsReply {
                    from: param("From").to_string(),
                    text: param("Body").to_string(),
                })),
                ..self.sms_response(None)
            },
            Route::Gather(incident_id) if param("Digits") == "1" => CallbackResponse {
                status: StatusCode::OK,
                content_type: TWIML,
                body: format!(
                    "<Response>{}<Hangup/></Response>",
                    self.say("Acknowledged. Thank you. Goodbye.")
                ),
                event: Some(CallbackEvent::Ack(Ack {
                    incident_id: incident_id.to_string(),
                    by: param("To").to_string(),
                })),
            },
            Route::Gather(incident_id) => {
                let action = format!("{}{GATHER_PREFIX}{incident_id}", self.s.public_url);
                CallbackResponse {
                    status: StatusCode::OK,
                    content_type: TWIML,
                    body: format!(
                        "<Response>{}{}</Response>",
                        self.gather(&action, "Sorry, that was not 1."),
                        self.say("Goodbye.")
                    ),
                    event: None,
                }
            }
        }
    }

    fn sms_response(&self, text: Option<&str>) -> CallbackResponse {
        let body = match text {
            Some(t) => format!("<Response><Message>{}</Message></Response>", xml_escape(t)),
            None => "<Response/>".to_string(),
        };
        CallbackResponse {
            status: StatusCode::OK,
            content_type: TWIML,
            body,
            event: None,
        }
    }
}

enum Route<'a> {
    Gather(&'a str),
    Sms,
}

/// Twilio request signature: base64(HMAC-SHA1(auth_token, url + sorted(key+value)...)).
/// <https://www.twilio.com/docs/usage/webhooks/webhooks-security>
pub fn compute_signature(auth_token: &str, url: &str, params: &[(String, String)]) -> String {
    // Sorted by key then value; identical key/value pairs are counted once
    // (matches Twilio's reference validator).
    let mut sorted: Vec<&(String, String)> = params.iter().collect();
    sorted.sort();
    sorted.dedup();
    let mut mac =
        Hmac::<Sha1>::new_from_slice(auth_token.as_bytes()).expect("hmac accepts any key");
    mac.update(url.as_bytes());
    for (k, v) in sorted {
        mac.update(k.as_bytes());
        mac.update(v.as_bytes());
    }
    B64.encode(mac.finalize().into_bytes())
}

fn verify_signature(auth_token: &str, url: &str, params: &[(String, String)], sig: &str) -> bool {
    !sig.is_empty()
        && !auth_token.is_empty()
        && compute_signature(auth_token, url, params)
            .as_bytes()
            .ct_eq(sig.as_bytes())
            .into()
}

/// Escape text for TwiML. Characters XML 1.0 doesn't allow at all (most
/// control characters, U+FFFE, U+FFFF) are dropped, since alert text comes
/// from Grafana and the API and one of them would make Twilio reject the
/// whole response.
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if c.is_control() || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;

    fn twilio() -> Twilio {
        Twilio::new(TwilioSettings {
            account_sid: "AC123".into(),
            auth_token: "12345".into(),
            from_number: "+15550000000".into(),
            voice: None,
            api_base: DEFAULT_API_BASE.into(),
            public_url: "https://pager.example.com".into(),
        })
        .unwrap()
    }

    fn p(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn signature_matches_twilio_sdk_vectors() {
        // Vectors from twilio-python tests/unit/test_request_validator.py.
        let url = "https://mycompany.com/myapp.php?foo=1&bar=2";
        let params = p(&[
            ("CallSid", "CA1234567890ABCDE"),
            ("Digits", "1234"),
            ("From", "+14158675309"),
            ("To", "+18005551212"),
            ("Caller", "+14158675309"),
        ]);
        assert_eq!(
            compute_signature("12345", url, &params),
            "RSOYDt4T1cUTdK1PDd93/VVr8B8="
        );

        let dupes = p(&[
            ("Sid", "CA123"),
            ("SidAccount", "AC123"),
            ("Digits", "5678"),
            ("Digits", "1234"),
            ("Digits", "1234"),
        ]);
        assert_eq!(
            compute_signature("12345", url, &dupes),
            "IK+Dwps556ElfBT0I3Rgjkr1wJU="
        );
    }

    #[test]
    fn twiml_escapes_message() {
        let xml = twilio().call_twiml("abc", "disk <90% & falling");
        assert!(xml.contains("disk &lt;90% &amp; falling Press 1"));
        assert!(xml.contains(r#"action="https://pager.example.com/callbacks/twilio/gather/abc""#));
    }

    async fn post(t: &Twilio, path: &str, params: &[(&str, &str)], sign: bool) -> CallbackResponse {
        let params = p(params);
        let mut headers = HeaderMap::new();
        if sign {
            let sig = compute_signature(
                "12345",
                &format!("https://pager.example.com{path}"),
                &params,
            );
            headers.insert("x-twilio-signature", sig.parse().unwrap());
        }
        let body = serde_urlencoded::to_string(&params).unwrap();
        t.handle_callback(CallbackRequest {
            path_and_query: path,
            headers: &headers,
            body: body.as_bytes(),
        })
        .await
    }

    const ID: &str = "6f9619ff-8b86-4d01-b42d-00cf4fc964ff";

    async fn callback(t: &Twilio, digits: &str, sign: bool) -> CallbackResponse {
        let path = format!("{GATHER_PREFIX}{ID}");
        let params = [
            ("Digits", digits),
            ("To", "+15550000001"),
            ("CallSid", "CA1"),
        ];
        post(t, &path, &params, sign).await
    }

    #[tokio::test]
    async fn signed_digit_one_acks() {
        let r = callback(&twilio(), "1", true).await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(
            r.event,
            Some(CallbackEvent::Ack(Ack {
                incident_id: ID.into(),
                by: "+15550000001".into()
            }))
        );
    }

    #[tokio::test]
    async fn other_digit_reprompts() {
        let r = callback(&twilio(), "2", true).await;
        assert_eq!(r.status, StatusCode::OK);
        assert!(r.event.is_none());
        assert!(r.body.contains("<Gather"));
    }

    #[tokio::test]
    async fn unsigned_is_rejected() {
        let r = callback(&twilio(), "1", false).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        assert!(r.event.is_none());
    }

    #[tokio::test]
    async fn signed_sms_reports_reply() {
        let params = [
            ("From", "+15550000001"),
            ("Body", "ACK 42"),
            ("MessageSid", "SM1"),
        ];
        let r = post(&twilio(), SMS_PATH, &params, true).await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(
            r.event,
            Some(CallbackEvent::Sms(SmsReply {
                from: "+15550000001".into(),
                text: "ACK 42".into()
            }))
        );

        let r = post(&twilio(), SMS_PATH, &params, false).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        assert!(r.event.is_none());
    }

    #[test]
    fn xml_escape_drops_characters_xml_forbids() {
        assert_eq!(xml_escape("a\0b\u{1}c\u{FFFE}d\te\nf é"), "abcd\te\nf é");
    }

    #[test]
    fn sms_response_escapes_text() {
        let t = twilio();
        assert_eq!(
            t.sms_response(Some("a <b> & c")).body,
            "<Response><Message>a &lt;b&gt; &amp; c</Message></Response>"
        );
        assert_eq!(t.sms_response(None).body, "<Response/>");
    }
}
