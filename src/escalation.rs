//! The escalation loop.
//!
//! Each triggered incident carries a cursor (`cycle`, `step_index`,
//! `attempt`) and a `next_action_at` deadline in the database, so escalation
//! survives restarts. When the deadline passes and the incident is still
//! un-acknowledged, we page the target of the current step by call or text,
//! advance the cursor, and set the next deadline the step's `ack_timeout`
//! after the page was sent.
//!
//! While a silence is active nothing is paged: due incidents keep their
//! cursor and deadline, so they page from where they left off once the
//! silence ends (or is removed).
//!
//! Due incidents are paged concurrently, up to [`MAX_CONCURRENT_CALLS`] at a
//! time, so a slow or timing-out provider can't hold up every other page.
//!
//! Shutdown: once [`AppState::shutdown`] is set, no new call is started, but
//! calls already in flight are finished and persisted before the loop exits, so
//! a restart doesn't re-dial someone who was just called.

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use futures_util::{stream, StreamExt};
use jiff::{SignedDuration, Timestamp};
use tracing::{error, info, warn};

use serde::Serialize;

use crate::{
    config::{Channel, EscalationConfig},
    db::{status, Cursor, Incident, NewCall},
    provider::{CallRequest, SmsRequest},
    sms,
    state::AppState,
};

const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// How many due incidents are paged at once. Calls to the same on-call person
/// for different incidents can overlap; they did before too, since the
/// provider returns as soon as the call is queued, not when it's answered.
pub const MAX_CONCURRENT_CALLS: usize = 4;
const PERSIST_RETRIES: u32 = 3;
const PERSIST_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Source of the current time; injectable so tests can control it.
pub trait Clock: Fn() -> Timestamp + Sync {}
impl<F: Fn() -> Timestamp + Sync> Clock for F {}

/// Run until shutdown is requested. Returns only after any in-flight pages
/// have been persisted.
pub async fn run(state: Arc<AppState>) {
    let mut shutdown = state.shutdown.subscribe();
    loop {
        if *shutdown.borrow() {
            break;
        }
        if let Err(e) = tick(&state, &Timestamp::now).await {
            error!(error = format!("{e:#}"), "escalation tick failed");
        }
        tokio::select! {
            _ = state.wake.notified() => {}
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
            _ = shutdown.changed() => {}
        }
    }
    retry_pending_saves(&state).await;
    let unsaved = state.pending_saves.lock().unwrap().len();
    if unsaved > 0 {
        warn!(
            unsaved,
            "stopping with unsaved call records; those people may be called again after restart"
        );
    }
    info!("escalation loop stopped");
}

/// Process every incident that is due, up to [`MAX_CONCURRENT_CALLS`] at a
/// time. Returns once all of them are done.
pub async fn tick(state: &AppState, clock: &impl Clock) -> Result<()> {
    retry_pending_saves(state).await;
    let now = clock().as_second();
    if silenced(state, now).await? {
        return Ok(());
    }
    let due = state.db.due(now).await?;
    stream::iter(due)
        .for_each_concurrent(MAX_CONCURRENT_CALLS, |inc| async move {
            if let Err(e) = page_if_still_due(state, &inc.id, clock).await {
                error!(incident = %inc.id, error = format!("{e:#}"), "paging failed");
            }
        })
        .await;
    Ok(())
}

async fn page_if_still_due(state: &AppState, id: &str, clock: &impl Clock) -> Result<()> {
    if state.is_shutting_down() {
        info!(incident = %id, "shutdown requested; not starting page");
        return Ok(());
    }
    // A call was already placed for this incident but isn't saved yet.
    if state.has_pending_save(id) {
        return Ok(());
    }
    // Re-read: it may have been acked/resolved while waiting for a free slot.
    let now = clock();
    let Some(inc) = state.db.get(id).await? else {
        return Ok(());
    };
    let still_due =
        inc.status == status::TRIGGERED && inc.next_action_at.is_some_and(|t| t <= now.as_second());
    if !still_due {
        return Ok(());
    }
    // A silence may have started while this incident waited for a slot, or
    // during the reload: read the clock again so it isn't missed.
    if state
        .db
        .active_silence(clock().as_second())
        .await?
        .is_some()
    {
        return Ok(());
    }
    page(state, &inc, now, clock).await
}

async fn page(state: &AppState, inc: &Incident, now: Timestamp, clock: &impl Clock) -> Result<()> {
    let esc = &state.config.escalation;
    let mut step = inc.step_index as usize;
    let mut attempt = inc.attempt as u32;
    let mut cycle = inc.cycle as u32;

    if step >= esc.steps.len() {
        if cycle < esc.repeat {
            cycle += 1;
            step = 0;
            attempt = 0;
        } else {
            warn!(
                incident = %inc.id,
                title = %inc.title,
                "escalation exhausted with no acknowledgement; giving up"
            );
            let done = Cursor {
                step_index: step as i64,
                attempt: attempt as i64,
                cycle: cycle as i64,
                next_action_at: None,
            };
            return state.db.advance(&inc.id, &done).await;
        }
    }

    // Shutdown may have been requested while we were reloading the incident.
    if state.is_shutting_down() {
        info!(incident = %inc.id, "shutdown requested; not starting page");
        return Ok(());
    }

    let this_step = &esc.steps[step];
    let person = state.schedule.resolve(&this_step.target, now);
    // Call instead of texting when texting is off, or for people who
    // haven't agreed to texts.
    let channel = match this_step.via {
        Channel::Sms if !state.config.provider.sms_enabled() => {
            info!(
                incident = %inc.id,
                person = %person.name,
                "texting is off (provider.sms: false); calling instead"
            );
            Channel::Call
        }
        Channel::Sms if !person.sms => {
            info!(
                incident = %inc.id,
                person = %person.name,
                "person doesn't take texts (sms: false); calling instead"
            );
            Channel::Call
        }
        via => via,
    };
    info!(
        incident = %inc.id,
        person = %person.name,
        via = channel.as_str(),
        step,
        attempt = attempt + 1,
        cycle,
        "paging"
    );
    let result = match channel {
        Channel::Call => {
            state
                .provider
                .place_call(CallRequest {
                    incident_id: &inc.id,
                    to: &person.phone,
                    message: &inc.summary,
                })
                .await
        }
        Channel::Sms => {
            state
                .provider
                .send_sms(SmsRequest {
                    incident_id: &inc.id,
                    to: &person.phone,
                    body: &sms::message(inc),
                })
                .await
        }
    };

    // The provider request can be slow; time everything after it from now.
    let called_at = clock();
    let (call_id, err) = match result {
        Ok(id) => (Some(id), None),
        Err(e) => {
            // Don't stall on a failing call: record it and keep escalating.
            let msg = format!("{e:#}");
            error!(incident = %inc.id, person = %person.name, via = channel.as_str(), error = %msg, "page failed");
            (None, Some(msg))
        }
    };

    // Wait as long as the step that was just paged asks for.
    let timeout = SignedDuration::try_from(this_step.ack_timeout(esc))?;
    attempt += 1;
    if attempt >= this_step.attempts {
        step += 1;
        attempt = 0;
    }
    let call = NewCall {
        incident_id: inc.id.clone(),
        channel,
        person: person.name.clone(),
        phone: person.phone.clone(),
        provider_call_id: call_id,
        error: err,
        at: called_at.as_second(),
    };
    let cursor = Cursor {
        step_index: step as i64,
        attempt: attempt as i64,
        cycle: cycle as i64,
        next_action_at: Some(called_at.checked_add(timeout)?.as_second()),
    };

    // The call has already been placed, so retry saving it rather than
    // letting the incident stay due (which would dial the person again).
    let mut tries = 0;
    loop {
        match state.db.record_call_and_advance(&call, &cursor).await {
            Ok(()) => return Ok(()),
            Err(e) if tries < PERSIST_RETRIES => {
                tries += 1;
                warn!(incident = %inc.id, error = format!("{e:#}"), tries, "saving call failed; retrying");
                tokio::time::sleep(PERSIST_RETRY_DELAY * tries).await;
            }
            Err(e) => {
                // Keep it in memory: tick() retries the save first and won't
                // dial this incident again until it succeeds.
                state
                    .pending_saves
                    .lock()
                    .unwrap()
                    .insert(inc.id.clone(), (call, cursor));
                return Err(e.context(
                    "saving call record failed; holding it and pausing this incident until saved",
                ));
            }
        }
    }
}

/// Whether a silence is holding pages at `now`. Logs when paging is held and
/// when it resumes.
async fn silenced(state: &AppState, now: i64) -> Result<bool> {
    let active = state.db.active_silence(now).await?;
    let mut seen = state.silenced_by.lock().unwrap();
    match (&active, seen.as_deref()) {
        (Some(s), prev) if prev != Some(s.id.as_str()) => info!(
            silence = %s.id,
            until = %Timestamp::from_second(s.ends_at).unwrap_or_default(),
            reason = s.reason.as_deref().unwrap_or(""),
            "paging silenced; holding pages"
        ),
        (None, Some(prev)) => info!(silence = %prev, "silence over; paging resumes"),
        _ => {}
    }
    *seen = active.map(|s| s.id);
    Ok(seen.is_some())
}

/// Where an incident's next page is, counting from 1, for people to read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NextPage {
    pub step: usize,
    pub steps: usize,
    pub attempt: u32,
    pub attempts: u32,
    pub cycle: u32,
    pub cycles: u32,
    #[serde(serialize_with = "crate::db::serialize_ts")]
    pub at: i64,
}

/// The incident's next page, the way [`page`] will work it out: `None` if
/// it isn't triggered or nobody more will be paged.
pub fn next_page(esc: &EscalationConfig, inc: &Incident) -> Option<NextPage> {
    if inc.status != status::TRIGGERED {
        return None;
    }
    let at = inc.next_action_at?;
    let (mut step, mut attempt, mut cycle) = (
        inc.step_index as usize,
        inc.attempt as u32,
        inc.cycle as u32,
    );
    // Past the last step: the chain starts again, or escalation ends.
    if step >= esc.steps.len() {
        if cycle >= esc.repeat {
            return None;
        }
        (step, attempt, cycle) = (0, 0, cycle + 1);
    }
    Some(NextPage {
        step: step + 1,
        steps: esc.steps.len(),
        attempt: attempt + 1,
        attempts: esc.steps[step].attempts,
        cycle: cycle + 1,
        // `repeat` has no upper limit in the config.
        cycles: esc.repeat.saturating_add(1),
        at,
    })
}

/// Retry saving calls whose earlier save failed.
async fn retry_pending_saves(state: &AppState) {
    let pending: Vec<(NewCall, Cursor)> = state
        .pending_saves
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect();
    for (call, cursor) in pending {
        match state.db.record_call_and_advance(&call, &cursor).await {
            Ok(()) => {
                state
                    .pending_saves
                    .lock()
                    .unwrap()
                    .remove(&call.incident_id);
                info!(incident = %call.incident_id, "saved previously failed call record");
            }
            Err(e) => warn!(
                incident = %call.incident_id,
                error = format!("{e:#}"),
                "call record still not saved; incident stays paused"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn esc() -> EscalationConfig {
        Config::parse(&crate::config::tests::SAMPLE.replace(
            "    - { target: oncall, attempts: 2 }\n    - { target: next }\n    - { target: alice }\n",
            "    - { target: oncall, attempts: 2 }\n    - { target: next }\n  repeat: 1\n",
        ))
        .unwrap()
        .escalation
    }

    fn inc(status: &str, step: i64, attempt: i64, cycle: i64, at: Option<i64>) -> Incident {
        Incident {
            id: "i".into(),
            number: 1,
            group_key: "g".into(),
            status: status.into(),
            title: "t".into(),
            summary: "s".into(),
            created_at: 0,
            updated_at: 0,
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            step_index: step,
            attempt,
            cycle,
            next_action_at: at,
        }
    }

    #[test]
    fn next_page_is_where_paging_will_go() {
        let esc = esc();
        assert_eq!(esc.repeat, 1, "test config");
        let next = |i: &Incident| {
            next_page(&esc, i).map(|n| (n.step, n.steps, n.attempt, n.attempts, n.cycle, n.cycles))
        };
        let t = status::TRIGGERED;
        assert_eq!(next(&inc(t, 0, 0, 0, Some(5))), Some((1, 2, 1, 2, 1, 2)));
        assert_eq!(next(&inc(t, 0, 1, 0, Some(5))), Some((1, 2, 2, 2, 1, 2)));
        assert_eq!(next(&inc(t, 1, 0, 0, Some(5))), Some((2, 2, 1, 1, 1, 2)));
        // Past the last step: the chain starts again...
        assert_eq!(next(&inc(t, 2, 0, 0, Some(5))), Some((1, 2, 1, 2, 2, 2)));
        // ...or, on the last round, nobody more is paged.
        assert_eq!(next(&inc(t, 2, 0, 1, Some(5))), None);
        assert_eq!(next(&inc(t, 2, 0, 1, None)), None);
        assert_eq!(next(&inc(status::ACKNOWLEDGED, 0, 0, 0, None)), None);
        assert_eq!(next(&inc(status::RESOLVED, 0, 0, 0, Some(5))), None);
        // An absurd `repeat` doesn't overflow.
        let esc = EscalationConfig {
            repeat: u32::MAX,
            ..esc.clone()
        };
        let np = next_page(&esc, &inc(t, 2, 0, 7, Some(5))).unwrap();
        assert_eq!((np.cycle, np.cycles), (9, u32::MAX));
    }
}
