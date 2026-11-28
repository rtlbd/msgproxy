//! Session poller: syncs every node's `GET /api/sessions` into `sessions`.

use std::time::Duration;

use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::breaker::{self, Circuit};
use crate::openwa::NodeClient;
use crate::recovery::{self, RecoveryReport};
use crate::state::AppState;
use crate::{audit, store};

/// How long processed webhook keys are remembered for de-duplication.
const WEBHOOK_DEDUPE_WINDOW: time::Duration = time::Duration::days(7);
/// Duplicate-window entries are kept this long: a little over the longest window allowed.
const REQUEST_DEDUPE_KEEP: time::Duration = time::Duration::hours(25);
/// Events deleted per statement, and statements per hourly pass.
const PRUNE_SLICE: i64 = 5_000;
const PRUNE_SLICES: usize = 20;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PollReport {
    pub nodes_ok: usize,
    pub nodes_failed: usize,
    /// Nodes left alone because their circuit is open.
    pub nodes_skipped: usize,
    pub sessions_seen: usize,
    pub sessions_gone: u64,
    pub recovery: RecoveryReport,
}

/// Polls every node once. A node whose circuit is open is not asked; once its open period is
/// over, this poll is the probe that closes the circuit or keeps it open.
pub async fn poll_once(state: &AppState, now: OffsetDateTime) -> PollReport {
    let mut report = PollReport::default();
    for (name, client) in state.nodes.iter() {
        if let Err(e) = poll_and_record(state, name, client, now, &mut report).await {
            // The database, not the node: nothing can be recorded. The next poll tries again.
            tracing::error!(node = %name, error = %format!("{e:#}"), "recording a poll failed");
        }
    }
    report
}

async fn poll_and_record(
    state: &AppState,
    name: &str,
    client: &NodeClient,
    now: OffsetDateTime,
    report: &mut PollReport,
) -> anyhow::Result<()> {
    store::ensure_node(&state.db, name, now).await?;
    if let Some(row) = store::node_row(&state.db, name).await?
        && let Circuit::Open(until) = Circuit::of(&row, now)
    {
        tracing::debug!(node = %name, %until, "node circuit open: not polled");
        report.nodes_skipped += 1;
        return Ok(());
    }
    match poll_node(state, name, client, now).await {
        Ok((seen, gone)) => {
            report.nodes_ok += 1;
            report.sessions_seen += seen;
            report.sessions_gone += gone;
            let finished = OffsetDateTime::now_utc().max(now);
            let Some(before) = store::node_poll_succeeded(&state.db, name, finished).await? else {
                return Ok(());
            };
            if before.circuit_opened_at.is_some() {
                tracing::info!(node = %name, "node answers again: circuit closed");
                audit::system(
                    state,
                    None,
                    "circuit-breaker",
                    "node.circuit_closed",
                    Some(("node", name)),
                    serde_json::json!({
                        "opened_at": before.circuit_opened_at.map(OffsetDateTime::unix_timestamp),
                    }),
                )
                .await;
            }
            let recovery = recovery::after_poll(state, name, client, before, finished).await?;
            report.recovery.begun += recovery.begun;
            report.recovery.started += recovery.started;
            report.recovery.recovered += recovery.recovered;
            report.recovery.abandoned += recovery.abandoned;
        }
        Err(e) => {
            report.nodes_failed += 1;
            // Its sessions turn ineligible once `stale_after_secs` passes without a sighting,
            // or at once when enough failures open the node's circuit.
            let error = format!("{e:#}");
            tracing::warn!(node = %name, error, "node poll failed");
            let finished = OffsetDateTime::now_utc().max(now);
            breaker::record_failure(state, name, &error, true, finished).await?;
        }
    }
    Ok(())
}

async fn poll_node(
    state: &AppState,
    name: &str,
    client: &NodeClient,
    now: OffsetDateTime,
) -> anyhow::Result<(usize, u64)> {
    let sessions = client.list_sessions().await?;
    for s in &sessions {
        store::upsert_remote_session(&state.db, name, s, now).await?;
    }
    let gone = store::mark_missing_sessions_gone(&state.db, name, now).await?;
    Ok((sessions.len(), gone))
}

/// Hourly housekeeping: forgets what is past its retention.
pub async fn prune_once(state: &AppState, now: OffsetDateTime) {
    let config = &state.config;
    let days = |n: u64| time::Duration::days(i64::try_from(n).unwrap_or(i64::MAX / 86_400));
    let log = |what: &str, result: sqlx::Result<u64>| match result {
        Ok(0) => {}
        Ok(n) => tracing::info!(removed = n, "pruned {what}"),
        Err(e) => tracing::warn!(error = %e, "pruning {what} failed"),
    };
    log(
        "webhook keys",
        store::prune_webhook_events(&state.db, now - WEBHOOK_DEDUPE_WINDOW).await,
    );
    log(
        "duplicate-window entries",
        store::prune_recent_requests(&state.db, now - REQUEST_DEDUPE_KEEP).await,
    );
    if config.webhooks.retention_days > 0 {
        let before = now - days(config.webhooks.retention_days);
        // In slices, so one pass never holds a long lock; the next hour continues.
        for _ in 0..PRUNE_SLICES {
            match store::prune_events(&state.db, before, PRUNE_SLICE).await {
                Ok(n) if n == PRUNE_SLICE.unsigned_abs() => {}
                other => {
                    log("events", other);
                    break;
                }
            }
        }
    }
    if config.audit.retention_days > 0 {
        log(
            "audit records",
            store::prune_audit(&state.db, now - days(config.audit.retention_days)).await,
        );
    }
    state.limiter.prune(std::time::Instant::now());
}

/// Runs until cancelled: polls every `health.poll_interval_secs`, prunes hourly.
pub async fn run(state: AppState, cancel: CancellationToken) {
    let mut interval =
        tokio::time::interval(Duration::from_secs(state.config.health.poll_interval_secs));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut prune = tokio::time::interval(Duration::from_secs(3600));
    prune.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            _ = interval.tick() => {
                // A poll waits for nodes, possibly for their whole timeout: do not make a
                // shutdown wait for it. Everything a poll writes is written again by the next.
                tokio::select! {
                    () = cancel.cancelled() => break,
                    report = poll_once(&state, OffsetDateTime::now_utc()) => {
                        tracing::debug!(?report, "poll finished");
                    }
                }
            }
            _ = prune.tick() => prune_once(&state, OffsetDateTime::now_utc()).await,
        }
    }
}
