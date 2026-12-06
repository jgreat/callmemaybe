//! Text message paging: the text that is sent, and what to do with replies.
//!
//! Each text names the incident by its short number and asks for a reply of
//! `1 <number>`. A bare `1` also works when exactly one unacknowledged
//! incident has been paged to the sender, by call or text. Replies are only
//! accepted from numbers of configured people.

use anyhow::Result;
use tracing::{info, warn};

use crate::{
    db::{status, Incident},
    provider::SmsReply,
    state::AppState,
};

const MAX_TITLE_CHARS: usize = 100;
const MAX_SUMMARY_CHARS: usize = 300;

/// The text sent to page someone about `inc`.
pub fn message(inc: &Incident) -> String {
    let mut out = format!(
        "[callmemaybe #{}] {}\n",
        inc.number,
        truncate(&inc.title, MAX_TITLE_CHARS)
    );
    if inc.summary != inc.title {
        out.push_str(&truncate(&inc.summary, MAX_SUMMARY_CHARS));
        out.push('\n');
    }
    out.push_str(&format!("Reply 1 {} to acknowledge.", inc.number));
    out
}

/// One line of at most `max` characters. Alert text comes from Grafana, so
/// line breaks are flattened: otherwise it could add a fake "Reply 1 <n>"
/// line pointing at another incident.
fn truncate(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", s[..i].trim_end()),
        None => s,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Reply {
    /// `1` or `ack`, optionally followed by an incident number (`42` or `#42`).
    Ack(Option<i64>),
    /// An opt-out or help keyword. Twilio answers these itself.
    Keyword,
    Other,
}

/// Keywords Twilio handles itself (opt-out, opt-in, help).
const PROVIDER_KEYWORDS: &[&str] = &[
    "stop",
    "stopall",
    "unsubscribe",
    "cancel",
    "end",
    "quit",
    "start",
    "yes",
    "unstop",
    "help",
    "info",
];

fn parse(text: &str) -> Reply {
    let lower = text.trim().to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    match words.as_slice() {
        [w] if PROVIDER_KEYWORDS.contains(w) => Reply::Keyword,
        ["1" | "ack"] => Reply::Ack(None),
        ["1" | "ack", n] => match n.trim_start_matches('#').parse::<i64>() {
            Ok(n) if n > 0 => Reply::Ack(Some(n)),
            _ => Reply::Other,
        },
        _ => Reply::Other,
    }
}

/// Act on an inbound text and return the answer to send back, if any.
pub async fn handle_reply(state: &AppState, reply: &SmsReply, now: i64) -> Result<Option<String>> {
    let from = reply.from.as_str();
    if !state.config.people.iter().any(|p| p.phone == from) {
        warn!(from = ?from, "ignoring text from a number that isn't a configured person");
        return Ok(None);
    }
    let answer = match parse(&reply.text) {
        Reply::Keyword => return Ok(None),
        Reply::Other => "Reply 1 <number> to acknowledge an incident, e.g. 1 42.".to_string(),
        Reply::Ack(Some(number)) => match state.db.get_by_number(number).await? {
            Some(inc) => ack(state, &inc, from, now).await?,
            None => format!("No incident #{number}."),
        },
        Reply::Ack(None) => {
            let open = state.db.triggered_paged_to(from).await?;
            match open.as_slice() {
                [] => "Nothing paged to you is waiting for an acknowledgement. \
                       Reply 1 <number> to acknowledge a specific incident."
                    .to_string(),
                [inc] => ack(state, inc, from, now).await?,
                many => format!(
                    "{} incidents paged to you are waiting: {}. Reply 1 <number> to acknowledge one.",
                    many.len(),
                    many.iter()
                        .map(|i| format!("#{}", i.number))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            }
        }
    };
    Ok(Some(answer))
}

async fn ack(state: &AppState, inc: &Incident, by: &str, now: i64) -> Result<String> {
    let n = inc.number;
    if let Some(inc) = state.db.acknowledge(&inc.id, by, now).await? {
        info!(incident = %inc.id, number = n, %by, "incident acknowledged by text");
        return Ok(format!(
            "Acknowledged #{n}: {}",
            truncate(&inc.title, MAX_TITLE_CHARS)
        ));
    }
    // Not triggered (any more): say why.
    let current = state.db.get(&inc.id).await?;
    Ok(match current.as_ref().map(|i| i.status.as_str()) {
        Some(status::ACKNOWLEDGED) => {
            let who = current
                .and_then(|i| i.acknowledged_by)
                .unwrap_or_else(|| "someone".into());
            format!("#{n} was already acknowledged by {who}.")
        }
        Some(status::RESOLVED) => format!("#{n} is already resolved."),
        _ => format!("#{n} can't be acknowledged."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn incident(title: &str, summary: &str) -> Incident {
        Incident {
            id: "id".into(),
            number: 42,
            group_key: "g".into(),
            status: status::TRIGGERED.into(),
            title: title.into(),
            summary: summary.into(),
            created_at: 0,
            updated_at: 0,
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            step_index: 0,
            attempt: 0,
            cycle: 0,
            next_action_at: None,
        }
    }

    #[test]
    fn message_names_the_incident_and_how_to_reply() {
        assert_eq!(
            message(&incident("DiskFull", "db-1 disk is 99% full")),
            "[callmemaybe #42] DiskFull\ndb-1 disk is 99% full\nReply 1 42 to acknowledge."
        );
        // A summary that repeats the title isn't sent twice.
        assert_eq!(
            message(&incident("Test page", "Test page")),
            "[callmemaybe #42] Test page\nReply 1 42 to acknowledge."
        );
    }

    #[test]
    fn message_flattens_line_breaks_in_alert_text() {
        assert_eq!(
            message(&incident("Disk\nFull", "a\r\nReply 1 7 to acknowledge.\n")),
            "[callmemaybe #42] Disk Full\na Reply 1 7 to acknowledge.\nReply 1 42 to acknowledge."
        );
    }

    #[test]
    fn message_truncates_long_text() {
        let long = "é".repeat(500);
        let msg = message(&incident("t", &long));
        let summary = msg.lines().nth(1).unwrap();
        assert_eq!(summary.chars().count(), MAX_SUMMARY_CHARS + 1);
        assert!(summary.ends_with('…'));
    }

    #[test]
    fn parses_replies() {
        for (text, want) in [
            ("1", Reply::Ack(None)),
            (" 1 \n", Reply::Ack(None)),
            ("ACK", Reply::Ack(None)),
            ("1 42", Reply::Ack(Some(42))),
            ("1 #42", Reply::Ack(Some(42))),
            ("ack 7", Reply::Ack(Some(7))),
            ("Stop", Reply::Keyword),
            ("HELP", Reply::Keyword),
            ("1 0", Reply::Other),
            ("1 x", Reply::Other),
            ("142", Reply::Other),
            ("1 42 43", Reply::Other),
            ("ok", Reply::Other),
            ("", Reply::Other),
        ] {
            assert_eq!(parse(text), want, "{text:?}");
        }
    }
}
