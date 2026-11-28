//! Session poller: syncs every node's `GET /api/sessions` into `sessions`.
//!
//! Every node is polled on its own, at the same time as the others, so a node that is slow to
//! answer holds up nobody else's sessions. What follows a good poll on a node (starting
//! sessions again, registering webhooks, clean-up) gets a limited time per poll and continues
//! at the next one: a node that lists its sessions but hangs on everything else cannot delay
//! the next round, and with it everybody's `last_seen_at`, until all sessions look stale.

use std::time::Duration;

use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::breaker::{self, Circuit};
use crate::config::{Config, Provider};
use crate::metrics::Counter;
use crate::nodes::Node;
use crate::openwa::{NodeError, RemoteSession};
use crate::provisioning::{self, CleanupReport};
use crate::recovery::{self, RecoveryReport};
use crate::registration::{self, RegistrationReport};
use crate::state::AppState;
use crate::store::RecoveringSession;
use crate::{audit, store};

/// How long processed webhook keys are remembered for de-duplication.
const WEBHOOK_DEDUPE_WINDOW: time::Duration = time::Duration::days(7);
/// Duplicate-window entries are kept this long: a little over the longest window allowed.
const REQUEST_DEDUPE_KEEP: time::Duration = time::Duration::hours(25);
/// After a failed reading of a business account, the next one is due this soon (or after the
/// usual interval, if that is shorter).
const FAILED_POLL_RETRY_SECS: u64 = 15;
/// Events deleted per statement, and statements per hourly pass.
const PRUNE_SLICE: i64 = 5_000;
const PRUNE_SLICES: usize = 20;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PollReport {
    pub nodes_ok: usize,
    pub nodes_failed: usize,
    /// Nodes left alone because their circuit is open.
    pub nodes_skipped: usize,
    /// Nodes that are read less often than every poll, and were not due.
    pub nodes_not_due: usize,
    pub sessions_seen: usize,
    pub sessions_gone: u64,
    pub recovery: RecoveryReport,
    pub registration: RegistrationReport,
    pub cleanup: CleanupReport,
    /// Nodes whose upkeep after the poll ran out of time and continues at the next poll.
    pub upkeep_cut_short: usize,
}

impl PollReport {
    fn add(&mut self, other: &PollReport) {
        self.nodes_ok += other.nodes_ok;
        self.nodes_failed += other.nodes_failed;
        self.nodes_skipped += other.nodes_skipped;
        self.nodes_not_due += other.nodes_not_due;
        self.sessions_seen += other.sessions_seen;
        self.sessions_gone += other.sessions_gone;
        self.recovery.begun += other.recovery.begun;
        self.recovery.started += other.recovery.started;
        self.recovery.recovered += other.recovery.recovered;
        self.recovery.abandoned += other.recovery.abandoned;
        self.registration.created += other.registration.created;
        self.registration.updated += other.registration.updated;
        self.registration.unchanged += other.registration.unchanged;
        self.registration.removed += other.registration.removed;
        self.registration.failed += other.registration.failed;
        self.cleanup.orphans_removed += other.cleanup.orphans_removed;
        self.cleanup.deleted += other.cleanup.deleted;
        self.cleanup.failed += other.cleanup.failed;
        self.upkeep_cut_short += other.upkeep_cut_short;
    }
}

/// How long a node's upkeep after a good poll may take: no longer than the pause between two
/// polls, and shorter than a registration claim lasts (`registration.retry_secs`, at least
/// 10 s), so a claim never runs out under the instance still working on it.
pub fn upkeep_budget(config: &Config) -> Duration {
    let secs = config
        .health
        .poll_interval_secs
        .min(config.registration.retry_secs.saturating_sub(2));
    Duration::from_secs(secs.max(1))
}

/// Polls every node once, all of them at the same time. A node whose circuit is open is not
/// asked; once its open period is over, this poll is the probe that closes the circuit or
/// keeps it open.
pub async fn poll_once(state: &AppState, now: OffsetDateTime) -> PollReport {
    // Nodes added, changed or removed since the last poll (here or on another instance).
    if let Err(e) = state.nodes.reload(&state.db).await {
        tracing::error!(error = %e, "reading the nodes failed; polling the ones already known");
    }
    // Dropping the set (a shutdown gives up waiting for a poll) stops every node's poll.
    let mut polls = tokio::task::JoinSet::new();
    for (name, node) in state.nodes.snapshot().iter() {
        let (state, name, node) = (state.clone(), name.clone(), node.clone());
        polls.spawn(async move {
            let mut report = PollReport::default();
            if let Err(e) = poll_and_record(&state, &name, &node, now, &mut report).await {
                // The database, not the node: nothing can be recorded. The next poll tries
                // again.
                tracing::error!(node = %name, error = %format!("{e:#}"), "recording a poll failed");
            }
            report
        });
    }
    let mut report = PollReport::default();
    while let Some(polled) = polls.join_next().await {
        match polled {
            Ok(node) => report.add(&node),
            Err(e) => tracing::error!(error = %e, "a node's poll did not finish"),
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
    store::ensure_node(&state.db, name, node.provider.as_str(), now).await?;
    let circuit = store::node_row(&state.db, name)
        .await?
        .map_or(Circuit::Closed, |row| Circuit::of(&row, now));
    if let Circuit::Open(until) = circuit {
        tracing::debug!(node = %name, %until, "node circuit open: not polled");
        report.nodes_skipped += 1;
        state
            .metrics
            .inc(Counter::NodePolls, &[("node", name), ("result", "skipped")]);
        return Ok(());
    }
    // A business account's phone numbers are read at their own, slower pace, once for all
    // instances: Meta limits how often an account may be asked. The probe of an open circuit
    // is not held back by that: it is the breaker that paces it, and until it succeeds none
    // of the account's numbers is used.
    let every = crate::health::secs(state.config.meta_cloud.poll_interval_secs);
    if node.provider == Provider::MetaCloud
        && circuit == Circuit::Closed
        && !store::claim_node_poll(&state.db, name, now, now - every).await?
    {
        report.nodes_not_due += 1;
        return Ok(());
    }
    // Only the node's own answer says anything about the node.
    let sessions = match node.list_sessions().await {
        Ok(sessions) => sessions,
        // Asked too often: no evidence against the node, and no news about its sessions. They
        // stay as they were last seen, and are not let go stale for it.
        Err(e @ NodeError::Throttled { .. }) => {
            tracing::warn!(node = %name, error = %e, "node poll put off: asked too often");
            store::touch_node_sessions(&state.db, name, now).await?;
            // It answered, and knew the token: whatever opened its circuit is over.
            if circuit != Circuit::Closed {
                let finished = OffsetDateTime::now_utc().max(now);
                store::node_poll_succeeded(&state.db, name, now, finished).await?;
                tracing::info!(node = %name, "node answers again: circuit closed");
            }
            report.nodes_not_due += 1;
            return Ok(());
        }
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
            if node.provider == Provider::MetaCloud {
                // Not a whole interval until the next try: a failing account should be
                // noticed (its circuit opens after a few failures) and found well again
                // about as fast as a gateway.
                let again = finished + crate::health::secs(FAILED_POLL_RETRY_SECS);
                store::retry_node_poll(&state.db, name, again, every).await?;
            }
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
    // Starting a session again is something a gateway's sessions need: a phone number of the
    // Cloud API has no engine that could be down.
    let begun = match node.provider {
        Provider::OpenWa => recovery::begin(&mut tx, state, name, &before, finished).await?,
        Provider::MetaCloud => Vec::new(),
    };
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

    // Everything above is the poll itself. What follows are requests to the node that can wait
    // for the next poll, and may not hold this one up for long. Each step records what it did
    // as it goes and takes up its work again where it stopped, so cutting it short loses
    // nothing: a start request counts as an attempt before it is made, a webhook that was
    // created but not recorded is found in the node's list, a deletion is asked for again.
    let budget = upkeep_budget(&state.config);
    let upkeep = upkeep(state, node, &sessions, begun, finished, report);
    match tokio::time::timeout(budget, upkeep).await {
        Ok(result) => result,
        Err(_) => {
            report.upkeep_cut_short += 1;
            tracing::warn!(node = %name, budget_secs = budget.as_secs(),
                "the node is slow: starting sessions, registering webhooks and clean-up on it \
                 continue at the next poll");
            Ok(())
        }
    }
}

/// What follows a good poll of a node.
async fn upkeep(
    state: &AppState,
    node: &Node,
    sessions: &[RemoteSession],
    begun: Vec<RecoveringSession>,
    now: OffsetDateTime,
    report: &mut PollReport,
) -> anyhow::Result<()> {
    let name = node.name.as_str();
    // Counted as they finish, so a step that is cut short keeps what the others reported.
    // All of it is about a gateway's sessions; a business account's phone numbers are not
    // started, created or given webhooks by msgproxy.
    let Some(client) = node.openwa() else {
        return Ok(());
    };
    report.recovery = recovery::after_poll(state, name, client, begun, now).await?;
    report.cleanup = provisioning::after_poll(state, node, client, sessions, now).await?;
    report.registration = registration::after_poll(state, node, client, now).await?;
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
