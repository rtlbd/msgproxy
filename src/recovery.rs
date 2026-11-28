//! Session recovery after a node restart.
//!
//! No engine survives a restart of a wa-gateway node. OpenWA marks the sessions it was running
//! `disconnected` when it starts and, unless its `AUTO_START_SESSIONS` is on, leaves them down
//! until someone calls `POST /api/sessions/{id}/start`. msgproxy makes that call for the
//! sessions it uses, so a node restart heals without an operator:
//!
//! 1. The poller notices the node failing, and later answering again.
//! 2. On that first good poll, every assigned, linked session that was ready before the outage
//!    and is now `disconnected` without an engine goes into recovery
//!    (`recovery.restart_sessions = "after_node_outage"`; `"always"` takes every such session,
//!    whatever the cause; `"never"` leaves it to the node).
//! 3. Each poll starts a few of them (`starts_per_poll`), retrying a session that falls back
//!    to `disconnected` with a growing delay, `max_attempts` times.
//! 4. A session seen `ready` again has recovered: the messages waiting for exactly that
//!    session (pinned after an uncertain attempt, or sent with `session`) are retried at once.
//!    A session that needs a person (`qr_ready`, `action_required`, `failed`) is given up on.
//!
//! Recovery never sends a message and never moves one: a pinned message still only retries
//! its own session, with the same idempotency key.

use std::time::Duration;

use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::audit;
use crate::config::RestartSessions;
use crate::openwa::NodeClient;
use crate::state::AppState;
use crate::store::{self, NodeBefore, RecoveringSession};
use crate::{breaker, health};

const COMPONENT: &str = "recovery";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Sessions that went into recovery on this poll.
    pub begun: usize,
    /// Start requests made.
    pub started: usize,
    /// Sessions that are ready again.
    pub recovered: usize,
    /// Sessions msgproxy gave up on.
    pub abandoned: usize,
}

async fn record(
    state: &AppState,
    session: &RecoveringSession,
    action: &str,
    detail: serde_json::Value,
) {
    audit::system(
        state,
        session.tenant_id,
        COMPONENT,
        action,
        Some(("session", &session.id.to_string())),
        detail,
    )
    .await;
}

/// Runs after a successful poll of `node`. `before` is the node's state just before that poll.
pub async fn after_poll(
    state: &AppState,
    node: &str,
    client: &NodeClient,
    before: NodeBefore,
    now: OffsetDateTime,
) -> anyhow::Result<RecoveryReport> {
    let config = &state.config.recovery;
    let mut report = RecoveryReport::default();

    // Sessions that came back (by msgproxy's start, the node's own, or a person's).
    let recovered = store::finish_recovered(&state.db, node, now).await?;
    if !recovered.is_empty() {
        let ids: Vec<Uuid> = recovered.iter().map(|s| s.id).collect();
        let woken = store::wake_messages_for_sessions(&state.db, &ids, now).await?;
        for session in &recovered {
            tracing::info!(node, session = %session.remote_id, "session recovered");
            record(state, session, "session.recovered", json!({ "node": node })).await;
        }
        if woken > 0 {
            tracing::info!(
                node,
                messages = woken,
                "messages waiting for recovered sessions are due"
            );
        }
        report.recovered = recovered.len();
    }
    store::reset_recovery_attempts(&state.db, node).await?;

    // Which sessions need bringing back.
    let begun = match config.restart_sessions {
        RestartSessions::Never => Vec::new(),
        RestartSessions::Always => store::begin_recovery(&state.db, node, now, None).await?,
        RestartSessions::AfterNodeOutage => match before.failing_since {
            // The node was failing and now answers. A session counts as "up before the outage"
            // when the node listed it ready within the staleness window before the first
            // failure, i.e. on its last good poll.
            Some(since) => {
                let ready_since = since - health::secs(state.config.health.stale_after_secs);
                store::begin_recovery(&state.db, node, now, Some(ready_since)).await?
            }
            None => Vec::new(),
        },
    };
    for session in &begun {
        tracing::info!(node, session = %session.remote_id, "session down after node outage: recovering");
        record(
            state,
            session,
            "session.recovery_started",
            json!({ "node": node }),
        )
        .await;
    }
    report.begun = begun.len();

    // Sessions a start request cannot help, or that used up their attempts.
    let abandoned = store::abandon_recovery(&state.db, node, now, config.max_attempts).await?;
    for session in &abandoned {
        let reason = if session.tenant_id.is_none() {
            "unassigned".to_owned()
        } else if session.status == "disconnected" {
            "max_attempts".to_owned()
        } else {
            format!("status_{}", session.status)
        };
        tracing::warn!(node, session = %session.remote_id, reason, "session recovery abandoned");
        record(
            state,
            session,
            "session.recovery_abandoned",
            json!({ "node": node, "reason": reason, "attempts": session.recovery_attempts }),
        )
        .await;
    }
    report.abandoned = abandoned.len();

    if config.restart_sessions == RestartSessions::Never {
        return Ok(report);
    }
    // A few starts per poll: launching an engine is heavy, and OpenWA paces its own auto-start
    // the same way.
    let base = Duration::from_secs(config.retry_base_secs).as_secs_f64();
    let due = store::claim_recovery_starts(
        &state.db,
        node,
        now,
        config.max_attempts,
        base,
        config.starts_per_poll,
    )
    .await?;
    for session in &due {
        let outcome = client.start_session(&session.remote_id).await;
        report.started += 1;
        let (ok, error) = match &outcome {
            Ok(()) => (true, None),
            Err(e) => (false, Some(e.to_string())),
        };
        tracing::info!(node, session = %session.remote_id, attempt = session.recovery_attempts,
            ok, error, "session start requested");
        record(
            state,
            session,
            "session.recovery_start",
            json!({ "node": node, "attempt": session.recovery_attempts, "ok": ok, "error": error }),
        )
        .await;
        if let Err(e) = &outcome
            && e.is_connect()
        {
            // The node is gone again: count it and leave the rest for when it is back.
            breaker::record_failure(
                state,
                node,
                &e.to_string(),
                false,
                OffsetDateTime::now_utc(),
            )
            .await?;
            break;
        }
    }
    Ok(report)
}
