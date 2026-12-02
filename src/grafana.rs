//! Grafana unified alerting webhook payload.
//!
//! <https://grafana.com/docs/grafana/latest/alerting/configure-notifications/manage-contact-points/integrations/webhook-notifier/>

use std::collections::HashMap;

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookPayload {
    /// `firing` or `resolved` for the group as a whole.
    pub status: String,
    #[serde(default)]
    pub group_key: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub alerts: Vec<Alert>,
    #[serde(default)]
    pub common_labels: HashMap<String, String>,
    #[serde(default)]
    pub common_annotations: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Alert {
    pub status: String,
    #[serde(default)]
    pub labels: HashMap<String, String>,
    #[serde(default)]
    pub annotations: HashMap<String, String>,
    #[serde(default)]
    pub fingerprint: String,
}

const MAX_SPOKEN_LEN: usize = 400;

impl WebhookPayload {
    pub fn is_firing(&self) -> bool {
        self.status == "firing"
    }

    pub fn is_resolved(&self) -> bool {
        self.status == "resolved"
    }

    /// Key that identifies "the same problem" across repeated notifications.
    /// Key that identifies "the same problem" across repeated notifications:
    /// Grafana's `groupKey`, which stays the same from firing to resolved and
    /// as alerts join or leave the group. There is deliberately no fallback
    /// (title or fingerprint set), since those change over an alert's life
    /// and would leave incidents that never resolve.
    pub fn dedup_key(&self) -> Option<&str> {
        Some(self.group_key.trim()).filter(|k| !k.is_empty())
    }

    fn firing(&self) -> impl Iterator<Item = &Alert> {
        self.alerts.iter().filter(|a| a.status == "firing")
    }

    /// Short human title, preferring the alert name over Grafana's
    /// `[FIRING:1] ...` title.
    pub fn short_title(&self) -> String {
        self.common_labels
            .get("alertname")
            .or_else(|| self.firing().find_map(|a| a.labels.get("alertname")))
            .cloned()
            .filter(|s| !s.is_empty())
            .or_else(|| Some(self.title.clone()).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| "Grafana alert".into())
    }

    /// Text to read out over the phone.
    pub fn spoken_summary(&self) -> String {
        let count = self.firing().count().max(1);
        let mut text = format!(
            "Grafana alert: {}. {} alert{} firing.",
            self.short_title(),
            count,
            if count == 1 { "" } else { "s" }
        );
        let detail = self
            .common_annotations
            .get("summary")
            .or_else(|| self.firing().find_map(|a| a.annotations.get("summary")))
            .or_else(|| self.common_annotations.get("description"));
        if let Some(d) = detail.filter(|d| !d.trim().is_empty()) {
            text.push(' ');
            text.push_str(d.trim());
        }
        speakable(&text)
    }
}

/// Collapse whitespace, replace characters that TTS reads badly, and cap length.
fn speakable(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if c == '_' || c.is_control() { ' ' } else { c })
        .collect();
    let mut out = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if out.len() > MAX_SPOKEN_LEN {
        let mut cut = MAX_SPOKEN_LEN;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRING: &str = r#"{
      "receiver": "callmemaybe",
      "status": "firing",
      "orgId": 1,
      "alerts": [{
        "status": "firing",
        "labels": { "alertname": "High_CPU", "instance": "web-1" },
        "annotations": { "summary": "CPU above 95% on web-1" },
        "startsAt": "2026-12-01T20:00:00Z",
        "endsAt": "0001-01-01T00:00:00Z",
        "generatorURL": "https://grafana/alerting/1",
        "fingerprint": "abc123"
      }],
      "groupLabels": { "alertname": "High_CPU" },
      "commonLabels": { "alertname": "High_CPU", "instance": "web-1" },
      "commonAnnotations": { "summary": "CPU above 95% on web-1" },
      "externalURL": "https://grafana/",
      "version": "1",
      "groupKey": "{}:{alertname=\"High_CPU\"}",
      "truncatedAlerts": 0,
      "title": "[FIRING:1] High_CPU (web-1)",
      "state": "alerting",
      "message": "..."
    }"#;

    #[test]
    fn parses_grafana_payload() {
        let p: WebhookPayload = serde_json::from_str(FIRING).unwrap();
        assert!(p.is_firing());
        assert_eq!(p.dedup_key(), Some("{}:{alertname=\"High_CPU\"}"));
        assert_eq!(p.short_title(), "High_CPU");
        assert_eq!(
            p.spoken_summary(),
            "Grafana alert: High CPU. 1 alert firing. CPU above 95% on web-1"
        );
    }

    #[test]
    fn no_group_key_means_no_dedup_key() {
        let mut p: WebhookPayload = serde_json::from_str(FIRING).unwrap();
        p.group_key = "  ".into();
        assert_eq!(p.dedup_key(), None);
    }

    #[test]
    fn truncates_long_summaries() {
        let s = speakable(&"word ".repeat(500));
        assert!(s.len() <= MAX_SPOKEN_LEN + 3);
        assert!(s.ends_with("..."));
    }
}
