//! The escalation loop.
//!
//! Each triggered incident carries a cursor (`cycle`, `step_index`,
//! `attempt`) and a `next_action_at` deadline in the database, so escalation
//! survives restarts. When the deadline passes and the incident is still
//! un-acknowledged, we call the target of the current step, advance the cursor,
//! and set the next deadline `ack_timeout` after the call was placed.
//!
//! Shutdown: once [`AppState::shutdown`] is set, no new call is started, but a
//! call already in flight is finished and persisted before the loop exits, so a
//! restart doesn't re-dial someone who was just called.

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use tracing::{error, info, warn};

use crate::{
    db::{status, Incident},
    provider::CallRequest,
    state::AppState,
};

const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Source of the current time; injectable so tests can control it.
pub trait Clock: Fn() -> DateTime<Utc> + Sync {}
impl<F: Fn() -> DateTime<Utc> + Sync> Clock for F {}

/// Run until shutdown is requested. Returns only after any in-flight page
/// has been persisted.
pub async fn run(state: Arc<AppState>) {
    let mut shutdown = state.shutdown.subscribe();
    loop {
        if *shutdown.borrow() {
            break;
        }
        if let Err(e) = tick(&state, &Utc::now).await {
            error!(error = format!("{e:#}"), "escalation tick failed");
        }
        tokio::select! {
            _ = state.wake.notified() => {}
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
            _ = shutdown.changed() => {}
        }
    }
    info!("escalation loop stopped");
}

/// Process every incident that is due.
pub async fn tick(state: &AppState, clock: &impl Clock) -> Result<()> {
    for due in state.db.due(clock().timestamp()).await? {
        if state.is_shutting_down() {
            info!("shutdown requested; not starting new calls");
            break;
        }
        // Re-read: it may have been acked/resolved while an earlier call in
        // this batch was being placed.
        let now = clock();
        let Some(inc) = state.db.get(&due.id).await? else {
            continue;
        };
        let still_due = inc.status == status::TRIGGERED
            && inc.next_action_at.is_some_and(|t| t <= now.timestamp());
        if !still_due {
            continue;
        }
        if let Err(e) = page(state, &inc, now, clock).await {
            error!(incident = %inc.id, error = format!("{e:#}"), "paging failed");
        }
    }
    Ok(())
}

async fn page(
    state: &AppState,
    inc: &Incident,
    now: DateTime<Utc>,
    clock: &impl Clock,
) -> Result<()> {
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
            state
                .db
                .advance(&inc.id, step as i64, attempt as i64, cycle as i64, None)
                .await?;
            return Ok(());
        }
    }

    let person = state.schedule.resolve(&esc.steps[step].target, now);
    info!(
        incident = %inc.id,
        person = %person.name,
        step,
        attempt = attempt + 1,
        cycle,
        "calling"
    );
    let result = state
        .provider
        .place_call(CallRequest {
            incident_id: &inc.id,
            to: &person.phone,
            message: &inc.summary,
        })
        .await;

    // The provider request can be slow; time everything after it from now.
    let called_at = clock();
    let (call_id, err) = match result {
        Ok(id) => (Some(id), None),
        Err(e) => {
            // Don't stall on a failing call: record it and keep escalating.
            let msg = format!("{e:#}");
            error!(incident = %inc.id, person = %person.name, error = %msg, "call failed");
            (None, Some(msg))
        }
    };
    state
        .db
        .record_call(
            &inc.id,
            &person.name,
            &person.phone,
            call_id.as_deref(),
            err.as_deref(),
            called_at.timestamp(),
        )
        .await?;

    attempt += 1;
    if attempt >= esc.steps[step].attempts {
        step += 1;
        attempt = 0;
    }
    let timeout = TimeDelta::from_std(esc.ack_timeout)?;
    state
        .db
        .advance(
            &inc.id,
            step as i64,
            attempt as i64,
            cycle as i64,
            Some((called_at + timeout).timestamp()),
        )
        .await
}
