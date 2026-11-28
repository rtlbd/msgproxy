//! Session poller: syncs every node's `GET /api/sessions` into `sessions`.

use std::time::Duration;

use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::openwa::NodeClient;
use crate::state::AppState;
use crate::store;

/// How long processed webhook keys are remembered for de-duplication.
const WEBHOOK_DEDUPE_WINDOW: time::Duration = time::Duration::days(7);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PollReport {
    pub nodes_ok: usize,
    pub nodes_failed: usize,
    pub sessions_seen: usize,
    pub sessions_gone: u64,
}

/// Polls every node once.
pub async fn poll_once(state: &AppState, now: OffsetDateTime) -> PollReport {
    let mut report = PollReport::default();
    for (name, client) in state.nodes.iter() {
        match poll_node(state, name, client, now).await {
            Ok((seen, gone)) => {
                report.nodes_ok += 1;
                report.sessions_seen += seen;
                report.sessions_gone += gone;
            }
            Err(e) => {
                report.nodes_failed += 1;
                // Its sessions turn ineligible once `stale_after_secs` passes without a sighting.
                tracing::warn!(node = %name, error = %format!("{e:#}"), "node poll failed");
            }
        }
    }
    report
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

/// Runs until cancelled: polls every `health.poll_interval_secs`, prunes old webhook keys hourly.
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
                let report = poll_once(&state, OffsetDateTime::now_utc()).await;
                tracing::debug!(?report, "poll finished");
            }
            _ = prune.tick() => {
                let before = OffsetDateTime::now_utc() - WEBHOOK_DEDUPE_WINDOW;
                match store::prune_webhook_events(&state.db, before).await {
                    Ok(n) if n > 0 => tracing::info!(removed = n, "pruned webhook keys"),
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "pruning webhook keys failed"),
                }
            }
        }
    }
}
