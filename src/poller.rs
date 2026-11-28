//! Session poller: syncs every node's `GET /api/sessions` into `sessions`.

use std::time::Duration;

use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::breaker::{self, Circuit};
use crate::metrics::Counter;
use crate::nodes::Node;
use crate::recovery::{self, RecoveryReport};
use crate::registration::{self, RegistrationReport};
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
    pub registration: RegistrationReport,
}

/// Polls every node once. A node whose circuit is open is not asked; once its open period is
/// over, this poll is the probe that closes the circuit or keeps it open.
pub async fn poll_once(state: &AppState, now: OffsetDateTime) -> PollReport {
    let mut report = PollReport::default();
    // Nodes added, changed or removed since the last poll (here or on another instance).
    if let Err(e) = state.nodes.reload(&state.db).await {
        tracing::error!(error = %e, "reading the nodes failed; polling the ones already known");
    }
    for (name, node) in state.nodes.snapshot().iter() {
        if let Err(e) = poll_and_record(state, name, node, now, &mut report).await {
            // The database, not the node: nothing can be recorded. The next poll tries again.
            tracing::error!(node = %name, error = %format!("{e:#}"), "recording a poll failed");
        }
    }
    report
}

async fn poll_and_record(
    state: &AppState,
    name: &str,
    node: &Node,
    now: OffsetDateTime,
    report: &mut PollReport,
) -> anyhow::Result<()> {
    let client = &node.client;
    store::ensure_node(&state.db, name, now).await?;
    if let Some(row) = store::node_row(&state.db, name).await?
        && let Circuit::Open(until) = Circuit::of(&row, now)
    {
        tracing::debug!(node = %name, %until, "node circuit open: not polled");
        report.nodes_skipped += 1;
        state
            .metrics
            .inc(Counter::NodePolls, &[("node", name), ("result", "skipped")]);
        return Ok(());
    }
    // Only the node's own answer says anything about the node.
    let sessions = match client.list_sessions().await {
        Ok(sessions) => sessions,
        Err(e) => {
            state
                .metrics
                .inc(Counter::NodePolls, &[("node", name), ("result", "failed")]);
            report.nodes_failed += 1;
            // Its sessions turn ineligible once `stale_after_secs` passes without a sighting,
            // or at once when enough failures open the node's circuit.
            let error = e.to_string();
            tracing::warn!(node = %name, error, "node poll failed");
            let finished = OffsetDateTime::now_utc().max(now);
            breaker::record_failure(state, name, &error, true, finished).await?;
            return Ok(());
        }
    };
    // From here on an error is the database's. It is reported to the caller and logged, and
    // never counted against the node: the node answered.
    let mut listed = 0;
    for s in &sessions {
        let Some(s) = s.storable() else {
            tracing::warn!(node = %name, "a session with an unusable id was left out");
            continue;
        };
        store::upsert_remote_session(&state.db, name, &s, now).await?;
        listed += 1;
    }
    let gone = store::mark_missing_sessions_gone(&state.db, name, now).await?;

    // The poll's result and what follows from it are one transaction: if recovery could not be
    // begun (an error, a shutdown), the node still counts as failing and the next good poll
    // begins it. Otherwise the outage would be forgotten with its sessions still down.
    let finished = OffsetDateTime::now_utc().max(now);
    let mut tx = state.db.begin().await?;
    let Some(before) = store::node_poll_succeeded(&mut *tx, name, now, finished).await? else {
        return Ok(());
    };
    let begun = recovery::begin(&mut tx, state, name, &before, finished).await?;
    tx.commit().await?;

    state
        .metrics
        .inc(Counter::NodePolls, &[("node", name), ("result", "ok")]);
    report.nodes_ok += 1;
    report.sessions_seen += listed;
    report.sessions_gone += gone;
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
    let recovery = recovery::after_poll(state, name, client, begun, finished).await?;
    report.recovery.begun += recovery.begun;
    report.recovery.started += recovery.started;
    report.recovery.recovered += recovery.recovered;
    report.recovery.abandoned += recovery.abandoned;

    let registration = registration::after_poll(state, node, finished).await?;
    report.registration.created += registration.created;
    report.registration.updated += registration.updated;
    report.registration.unchanged += registration.unchanged;
    report.registration.removed += registration.removed;
    report.registration.failed += registration.failed;
    Ok(())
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
        "inbound message ids",
        store::prune_inbound_seen(&state.db, now - WEBHOOK_DEDUPE_WINDOW).await,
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
