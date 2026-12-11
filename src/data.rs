//! The data jobs (phase 5 of `docs/dashboard.md`): the retention of message texts, the purge
//! of deleted workspaces ([`crate::deletion`]) and the expiry of exports
//! ([`crate::exports`]). Reference: `docs/operations.md#data`.
//!
//! Retention: a plan keeps the texts of its tenants' messages for `plans.retention_days`
//! (NULL: forever). Past that, a finished message (`sent`, `delivered`, `read`, `failed`,
//! `unknown`) loses its text and its template's parameters (the template's name and language
//! stay), and an inbound message (a `message.received` event already delivered or given up)
//! loses its text and the quoted text. Everything else stays: the message's status, recipient,
//! attempts, events, the daily counts (`message_stats_daily` counts messages, which are not
//! deleted, so a recount after retention gives the same numbers) and billing records.
//!
//! A message that may still be sent (`queued`, `sending`) is never touched: the dispatcher
//! reads the text of a message when it claims it, and only claims those. Such a message is
//! finished by its deadline (at most 12 hours) and cleared on a later run.
//!
//! Each run is bounded (`data.retention_max_batches` statements of `data.retention_batch`
//! rows), reads only the partial indexes `messages_retention` and `tenant_events_retention`
//! (which hold only what is still to clear), and locks rows with `SKIP LOCKED`, so several
//! instances run it side by side without waiting for each other.

use std::time::Duration;

use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::state::AppState;
use crate::{deletion, exports, store};

/// What one retention run cleared.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RetentionReport {
    pub messages: u64,
    pub inbound: u64,
    /// Whether the run stopped because its budget ran out (more is left for the next one).
    pub budget_spent: bool,
}

/// The end of the texts kept at `now` for a retention of `days`.
pub fn retention_cutoff(now: OffsetDateTime, days: i32) -> OffsetDateTime {
    now - time::Duration::days(i64::from(days.max(1)))
}

/// Clears the texts that are past their plan's retention at `now`, tenants taking turns one
/// batch at a time until nothing is left or the run's budget is spent.
pub async fn retention_once(
    state: &AppState,
    now: OffsetDateTime,
) -> anyhow::Result<RetentionReport> {
    let cfg = &state.config.data;
    let mut report = RetentionReport::default();
    let mut budget = cfg.retention_max_batches;
    let mut pending: Vec<(Uuid, i32)> = store::retention_tenants(&state.db).await?;
    while !pending.is_empty() {
        let mut still = Vec::with_capacity(pending.len());
        for (tenant_id, days) in pending {
            if budget == 0 {
                report.budget_spent = true;
                return Ok(report);
            }
            budget -= 1;
            let before = retention_cutoff(now, days);
            let messages =
                store::redact_messages(&state.db, tenant_id, before, cfg.retention_batch, now)
                    .await?;
            let inbound =
                store::redact_inbound(&state.db, tenant_id, before, cfg.retention_batch, now)
                    .await?;
            report.messages += messages;
            report.inbound += inbound;
            let full = u64::try_from(cfg.retention_batch).unwrap_or(u64::MAX);
            if messages >= full || inbound >= full {
                still.push((tenant_id, days));
            }
        }
        pending = still;
    }
    Ok(report)
}

/// One run of every data job at `now`.
pub async fn tick(state: &AppState, now: OffsetDateTime) {
    match retention_once(state, now).await {
        Ok(r) if r.messages + r.inbound > 0 => tracing::info!(
            messages = r.messages,
            inbound = r.inbound,
            more = r.budget_spent,
            "retention: texts cleared"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %format!("{e:#}"), "retention: the run failed"),
    }
    match deletion::purge_due(state, now).await {
        Ok(r) if r.rows > 0 || r.finished > 0 => {
            tracing::info!(
                rows = r.rows,
                workspaces = r.finished,
                "deleted workspaces purged"
            );
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %format!("{e:#}"), "purging deleted workspaces failed"),
    }
    match exports::expire(state, now).await {
        Ok(0) => {}
        Ok(n) => tracing::info!(exports = n, "expired exports deleted"),
        Err(e) => tracing::warn!(error = %format!("{e:#}"), "deleting expired exports failed"),
    }
}

/// Runs the data jobs every `data.interval_secs` until cancelled.
pub async fn run_worker(state: AppState, cancel: CancellationToken) {
    let every = Duration::from_secs(state.config.data.interval_secs);
    loop {
        tick(&state, OffsetDateTime::now_utc()).await;
        tokio::select! {
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(every) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn the_cutoff_is_whole_days_back() {
        let now = datetime!(2026-12-11 10:00 UTC);
        assert_eq!(retention_cutoff(now, 30), datetime!(2026-11-11 10:00 UTC));
        assert_eq!(retention_cutoff(now, 1), datetime!(2026-12-10 10:00 UTC));
        // Never less than a day, whatever is stored.
        assert_eq!(retention_cutoff(now, 0), datetime!(2026-12-10 10:00 UTC));
    }
}
