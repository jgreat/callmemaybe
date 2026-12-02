//! The escalation loop.
//!
//! Each triggered incident carries a cursor (`cycle`, `step_index`,
//! `attempt`) and a `next_action_at` deadline in the database, so escalation
//! survives restarts. When the deadline passes and the incident is still
//! un-acknowledged, we call the target of the current step, advance the cursor,
//! and set the next deadline `ack_timeout` from now.

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use tracing::{error, info, warn};

use crate::{db::Incident, provider::CallRequest, state::AppState};

const POLL_INTERVAL: Duration = Duration::from_secs(5);

pub async fn run(state: Arc<AppState>) {
    loop {
        if let Err(e) = tick(&state, Utc::now()).await {
            error!(error = format!("{e:#}"), "escalation tick failed");
        }
        tokio::select! {
            _ = state.wake.notified() => {}
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
        }
    }
}

/// Process every incident whose next action is due at `now`.
pub async fn tick(state: &AppState, now: DateTime<Utc>) -> Result<()> {
    for inc in state.db.due(now.timestamp()).await? {
        if let Err(e) = page(state, &inc, now).await {
            error!(incident = %inc.id, error = format!("{e:#}"), "paging failed");
        }
    }
    Ok(())
}

async fn page(state: &AppState, inc: &Incident, now: DateTime<Utc>) -> Result<()> {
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
    match &result {
        Ok(call_id) => {
            state
                .db
                .record_call(
                    &inc.id,
                    &person.name,
                    &person.phone,
                    Some(call_id),
                    None,
                    now.timestamp(),
                )
                .await?
        }
        Err(e) => {
            // Don't stall on a failing call: record it and keep escalating.
            error!(incident = %inc.id, person = %person.name, error = format!("{e:#}"), "call failed");
            state
                .db
                .record_call(
                    &inc.id,
                    &person.name,
                    &person.phone,
                    None,
                    Some(&format!("{e:#}")),
                    now.timestamp(),
                )
                .await?
        }
    }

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
            Some((now + timeout).timestamp()),
        )
        .await
}
