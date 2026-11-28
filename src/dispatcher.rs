//! Dispatcher: claims due messages, routes each to a session, sends it and applies the outcome.
//! The rules are in `docs/architecture.md#delivery-semantics`.

use std::time::Duration;

use time::OffsetDateTime;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config::{Config, Provider};
use crate::health::{self, Assessment, HealthPolicy};
use crate::meta::Content;
use crate::metrics::Counter;
use crate::nodes::{Gateway, Node};
use crate::openwa::SendOutcome;
use crate::router::{self, Candidate};
use crate::state::AppState;
use crate::store::{self, Attempt, Claimed, FinalStatus, SessionRow};
use crate::{breaker, events, phone};

/// The health rules for sessions of a provider. A phone number of the Cloud API is read less
/// often than a gateway's sessions, has no activity time to go idle by, and has its own send
/// budget per minute and none per day (Meta's messaging limits apply).
pub fn policy_for(state: &AppState, provider: Provider) -> HealthPolicy {
    match provider {
        Provider::OpenWa => state.policy,
        Provider::MetaCloud => HealthPolicy {
            stale_after: health::secs(state.config.meta_cloud.stale_after_secs),
            max_idle: None,
            per_minute: state.config.meta_cloud.per_number_per_minute,
            per_day: i64::MAX,
        },
    }
}

/// Health of a session row, including whether its node is configured in this process.
pub fn assess_session(state: &AppState, row: &SessionRow, now: OffsetDateTime) -> Assessment {
    assess_session_on(state, state.nodes.get(&row.node).as_deref(), row, now)
}

/// [`assess_session`] with the session's node as the caller read it. `process` reads the nodes
/// once and decides everything about one message from that one reading.
pub fn assess_session_on(
    state: &AppState,
    node: Option<&Node>,
    row: &SessionRow,
    now: OffsetDateTime,
) -> Assessment {
    let policy = policy_for(state, node.map_or(Provider::OpenWa, |n| n.provider));
    let inputs = health::HealthInputs {
        status: row.status.clone(),
        engine_loaded: row.engine_loaded,
        last_seen_at: row.last_seen_at,
        last_active_at: row.last_active_at,
        restriction_kind: row.restriction_kind.clone(),
        restriction_expires_at: row.restriction_expires_at,
        cooldown_until: row.cooldown_until,
        consecutive_failures: row.consecutive_failures,
        sent_last_minute: row.sent_last_minute,
        sent_last_day: row.sent_last_day,
        quality: row.quality.clone(),
    };
    let mut assessment = health::assess(&inputs, &policy, now);
    match node {
        None => {
            assessment.eligible = false;
            assessment.score = 0;
            assessment.reasons.push("node_not_configured".to_owned());
        }
        // Draining: an operator took the node out of use.
        Some(node) if !node.enabled => {
            assessment.eligible = false;
            assessment.score = 0;
            assessment.reasons.push("node_disabled".to_owned());
        }
        Some(_) => {}
    }
    // The node does not answer: nothing is sent to it until a probe succeeds.
    if row.node_circuit_open {
        assessment.eligible = false;
        assessment.score = 0;
        assessment.reasons.push("node_circuit_open".to_owned());
    }
    assessment
}

/// Delay before the `attempt`-th retry (1-based): `retry_base_ms × 2^(attempt − 1)`, capped.
pub fn retry_delay(config: &Config, attempt: i32) -> Duration {
    let d = &config.dispatcher;
    let exponent = u32::try_from(attempt.saturating_sub(1).clamp(0, 30)).unwrap_or(30);
    let ms = d.retry_base_ms.saturating_mul(1u64 << exponent);
    Duration::from_millis(ms.min(d.retry_max_secs.saturating_mul(1000)))
}

/// How long a message waits when no session can take it: new health information arrives with
/// the next poll.
fn wait_for_session(config: &Config) -> Duration {
    Duration::from_secs(
        config
            .health
            .poll_interval_secs
            .min(config.dispatcher.retry_max_secs),
    )
}

fn after(now: OffsetDateTime, d: Duration) -> OffsetDateTime {
    now + time::Duration::try_from(d).unwrap_or(time::Duration::MAX)
}

/// A message's `error` while no session can take it.
const NO_SESSION: &str = "no_healthy_session";
/// A message's `error` when it is a template and nothing in its pool can send one.
const NO_TEMPLATE_SESSION: &str = "no_template_session: a template needs a number of the official API (provider meta-cloud) \
     in the pool";
/// A message's `error` while an attempt that cannot be repeated waits to be confirmed.
const AWAITING_CONFIRMATION: &str =
    "the last attempt may have been sent: waiting for the provider to confirm it";
/// A message's `error` when that confirmation never came.
const UNCONFIRMED: &str = "the last attempt may have been sent: the provider confirmed nothing, and it cannot be \
     sent again without the risk of sending it twice";

/// Claims one batch and processes it concurrently. Returns how many messages were claimed.
pub async fn dispatch_once(state: &AppState) -> anyhow::Result<usize> {
    let now = OffsetDateTime::now_utc();
    let lease_until = after(now, Duration::from_secs(state.config.dispatcher.lease_secs));
    let batch = store::claim_messages(
        &state.db,
        now,
        lease_until,
        state.config.dispatcher.batch_size,
    )
    .await?;
    let claimed = batch.len();
    let mut tasks = JoinSet::new();
    for message in batch {
        let state = state.clone();
        tasks.spawn(async move {
            let id = message.id;
            if let Err(e) = process(&state, message).await {
                // The lease runs out and the message is retried; the pin rules keep it safe.
                tracing::error!(message_id = %id, error = %format!("{e:#}"), "processing failed");
            }
        });
    }
    while let Some(joined) = tasks.join_next().await {
        if let Err(e) = joined {
            tracing::error!(error = %e, "dispatcher task panicked");
        }
    }
    Ok(claimed)
}

/// Runs one dispatcher worker until cancelled. A batch in progress is finished first: every
/// send that has started gets its answer recorded, and messages whose send has not started
/// are handed back to the queue (`process`).
pub async fn run_worker(state: AppState, cancel: CancellationToken, worker: usize) {
    let idle = Duration::from_millis(state.config.dispatcher.idle_poll_ms);
    tracing::debug!(worker, "dispatcher worker started");
    while !cancel.is_cancelled() {
        let pause = match dispatch_once(&state).await {
            Ok(0) => Some(idle),
            Ok(_) => None,
            Err(e) => {
                tracing::error!(worker, error = %format!("{e:#}"), "claiming messages failed");
                Some(idle)
            }
        };
        if let Some(pause) = pause {
            tokio::select! {
                () = cancel.cancelled() => break,
                () = tokio::time::sleep(pause) => {}
            }
        }
    }
    tracing::debug!(worker, "dispatcher worker stopped");
}

/// Processes one claimed message.
pub async fn process(state: &AppState, m: Claimed) -> anyhow::Result<()> {
    let db = &state.db;
    let config = &state.config;
    let now = OffsetDateTime::now_utc();

    // Taken over from a worker whose lease expired after it chose a session: that worker may
    // have called the node, so only that session may be retried.
    let pinned = m.pinned || (m.prev_status == "sending" && m.session_id.is_some());

    if now >= m.expires_at {
        let (status, error) = if pinned {
            (
                FinalStatus::Unknown,
                "expired: the last attempt may have been sent",
            )
        } else {
            (FinalStatus::Failed, "expired")
        };
        finish(state, &m, status, error, now).await?;
        return Ok(());
    }
    if !pinned && m.attempts >= config.dispatcher.max_attempts {
        finish(state, &m, FinalStatus::Failed, "too_many_attempts", now).await?;
        return Ok(());
    }

    // A pinned message without its session cannot be retried where it may have gone, and must
    // not go anywhere else. (Rows of `sessions` are never deleted by msgproxy, but the schema
    // lets one be deleted by hand, which empties this column.)
    if pinned && m.session_id.is_none() {
        finish(
            state,
            &m,
            FinalStatus::Unknown,
            "the session of an uncertain attempt no longer exists",
            now,
        )
        .await?;
        return Ok(());
    }

    // Candidates, in the order of docs/architecture.md#routing.
    let fixed = if pinned {
        m.session_id
    } else {
        m.requested_session_id
    };
    let mut rows: Vec<SessionRow> = match fixed {
        Some(id) => store::tenant_session(db, now, m.tenant_id, id)
            .await?
            .into_iter()
            .collect(),
        None => store::pool_sessions(db, now, m.tenant_id, &m.pool).await?,
    };
    // The nodes as they are now, read once: which provider a session has, whether it may be
    // used and through which gateway it is sent are all decided from this one reading. (Nodes
    // change at runtime. Were the provider looked up again further down, a node that appears
    // in between could have its number treated as retryable here and used there.)
    let nodes = state.nodes.snapshot();
    let provider_of = |row: &SessionRow| nodes.get(&row.node).map(|node| node.provider);

    // An attempt through a provider without an idempotency key is never repeated: sending
    // again could send twice. What became of it is learned from the provider's webhook, which
    // moves the message on by itself (`store::apply_provider_status`). Until then it waits;
    // after `confirm_secs` it ends `unknown`.
    if pinned
        && let Some(row) = rows.first()
        && provider_of(row).is_some_and(|provider| !provider.retry_is_idempotent())
    {
        if m.prev_status == "sending" {
            // Taken over from a worker that stopped in the middle: when it made its attempt,
            // if it made one, is not known. The wait starts now.
            let confirm = Duration::from_secs(config.meta_cloud.confirm_secs);
            store::requeue(
                db,
                &m,
                after(now, confirm),
                true,
                AWAITING_CONFIRMATION,
                now,
            )
            .await?;
        } else {
            finish(state, &m, FinalStatus::Unknown, UNCONFIRMED, now).await?;
        }
        return Ok(());
    }

    // A template can only go through a session whose provider has templates.
    if m.template.is_some() {
        rows.retain(|row| provider_of(row).is_none_or(Provider::sends_templates));
        if rows.is_empty() && !pinned {
            finish(state, &m, FinalStatus::Failed, NO_TEMPLATE_SESSION, now).await?;
            return Ok(());
        }
    }
    let candidates: Vec<Candidate> = rows
        .iter()
        .map(|row| Candidate {
            id: row.id,
            assessment: assess_session_on(state, nodes.get(&row.node).map(|n| &**n), row, now),
            sent_last_minute: row.sent_last_minute,
            last_used_at: row.last_used_at,
        })
        .collect();
    let sticky = match fixed {
        Some(_) => None,
        None => store::sticky_session(db, m.tenant_id, &m.recipient).await?,
    };
    let Some(choice) = router::choose(&candidates, sticky) else {
        let error = if pinned {
            "waiting for the session of an uncertain attempt"
        } else {
            NO_SESSION
        };
        let next = after(now, wait_for_session(config));
        store::requeue(db, &m, next, pinned, error, now).await?;
        return Ok(());
    };
    let session = rows
        .into_iter()
        .find(|r| r.id == choice.session_id())
        .expect("router chose one of the candidates");
    // The node may have been removed between the assessment and here (nodes change at
    // runtime): then the session is simply not usable right now.
    let Some(node) = nodes
        .get(&session.node)
        .filter(|node| node.enabled)
        .cloned()
    else {
        let next = after(now, wait_for_session(config));
        store::requeue(db, &m, next, pinned, NO_SESSION, now).await?;
        return Ok(());
    };

    if state.shutdown.is_cancelled() {
        // Shutting down and nothing has been sent for this claim: hand the message back
        // rather than start a request that may not finish. The pin is kept, so a message
        // taken over from a crashed worker still only ever retries its own session.
        store::release(db, &m, pinned, now).await?;
        return Ok(());
    }
    if !store::begin_attempt(db, &m, session.id, pinned, now).await? {
        tracing::warn!(message_id = %m.id, "lease lost before sending; another worker owns it");
        return Ok(());
    }
    store::touch_session_used(db, session.id, now).await?;
    let attempt = m.attempts + 1;

    let started_at = OffsetDateTime::now_utc();
    let content = match &m.template {
        Some(template) => Content::Template(&template.0),
        None => Content::Text(&m.body),
    };
    let mut result = match (&node.gateway, content) {
        (Gateway::OpenWa(client), Content::Text(text)) => {
            let idempotency_key = format!("mp-{}", m.id);
            let chat_id = phone::chat_id(&m.recipient);
            let mut result = client
                .send_text(&session.remote_id, &chat_id, text, &idempotency_key)
                .await;
            if let SendOutcome::CheckEngine { detail } = &result.outcome {
                // A 400 with no engine on the node cannot have reached WhatsApp. With an
                // engine, it was refused. If the node cannot say, stay on this session.
                let checked = client.get_session(&session.remote_id).await;
                if let Err(e) = &checked
                    && e.is_connect()
                    && let Err(db) =
                        breaker::record_failure(state, &session.node, &e.to_string(), false, now)
                            .await
                {
                    tracing::error!(node = %session.node, error = %db,
                        "recording a node failure failed");
                }
                if let Ok(remote) = &checked
                    && let Some(remote) = remote.storable()
                {
                    // Fresh state from the node: record it now rather than at the next poll.
                    store::refresh_remote_session(
                        db,
                        &session.node,
                        &remote,
                        OffsetDateTime::now_utc(),
                    )
                    .await?;
                }
                result.outcome = match checked {
                    Ok(remote) if !remote.engine_loaded => SendOutcome::NotSent {
                        detail: format!("{detail} (session has no engine)"),
                        retry_after: None,
                    },
                    Ok(_) => SendOutcome::Rejected {
                        detail: detail.clone(),
                    },
                    Err(e) => SendOutcome::Ambiguous {
                        detail: format!("{detail} (engine state unknown: {})", e.summary()),
                        retry_after: None,
                        blame_session: true,
                    },
                };
            }
            result
        }
        // Cannot happen: templates are only routed to sessions whose provider has them. If it
        // did, nothing was sent, and no other session of this kind could send it either.
        (Gateway::OpenWa(_), Content::Template(_)) => crate::openwa::SendResult {
            outcome: SendOutcome::Rejected {
                detail: NO_TEMPLATE_SESSION.to_owned(),
            },
            http_status: None,
            connect_failed: false,
        },
        // The message's id travels with it and comes back in the status webhooks: that is
        // what settles an attempt whose answer never arrived.
        (Gateway::MetaCloud(client), content) => {
            client
                .send(&session.remote_id, &m.recipient, content, &m.id.to_string())
                .await
        }
    };
    if matches!(result.outcome, SendOutcome::CheckEngine { .. }) {
        // Only OpenWA answers that way, and it is resolved above.
        result.outcome = SendOutcome::Ambiguous {
            detail: "the node's answer could not be classified".to_owned(),
            retry_after: None,
            blame_session: true,
        };
    }
    let finished_at = OffsetDateTime::now_utc();

    if result.connect_failed {
        // No connection could be opened: that is about the node, whatever the session.
        let error = match &result.outcome {
            SendOutcome::NotSent { detail, .. } | SendOutcome::Ambiguous { detail, .. } => {
                detail.as_str()
            }
            _ => "connection failed",
        };
        // Bookkeeping about the node must never stop this message's outcome from being
        // recorded below, so a failure here is logged and nothing more.
        if let Err(e) =
            breaker::record_failure(state, &session.node, error, false, finished_at).await
        {
            tracing::error!(node = %session.node, error = %e, "recording a node failure failed");
        }
    }

    let (label, detail) = match &result.outcome {
        SendOutcome::Sent { .. } => ("sent", None),
        SendOutcome::NotSent { detail, .. } => ("not_sent", Some(detail.as_str())),
        SendOutcome::Rejected { detail } => ("rejected", Some(detail.as_str())),
        SendOutcome::Ambiguous { detail, .. } => ("ambiguous", Some(detail.as_str())),
        SendOutcome::Unknown { detail } => ("unknown", Some(detail.as_str())),
        SendOutcome::CheckEngine { .. } => unreachable!("resolved above"),
    };
    state.metrics.inc(
        Counter::SendAttempts,
        &[("node", &session.node), ("outcome", label)],
    );
    state
        .metrics
        .observe_send(&session.node, (finished_at - started_at).as_seconds_f64());
    store::insert_attempt(
        db,
        &Attempt {
            message_id: m.id,
            session_id: session.id,
            started_at,
            finished_at,
            outcome: label,
            http_status: result.http_status,
            detail,
        },
    )
    .await?;

    let now = finished_at;
    let applied = match result.outcome {
        SendOutcome::Sent {
            provider_message_id,
        } => {
            let mut tx = db.begin().await?;
            let applied =
                store::mark_sent(&mut *tx, &m, provider_message_id.as_deref(), now).await?;
            if applied {
                events::message_changed(&mut tx, m.tenant_id, m.id, "message.sent", now).await?;
            }
            tx.commit().await?;
            if applied {
                state
                    .metrics
                    .inc(Counter::MessagesEnded, &[("status", "sent")]);
            }
            store::record_session_success(db, session.id, now).await?;
            store::bind_contact(db, m.tenant_id, &m.recipient, session.id, now).await?;
            applied
        }
        SendOutcome::NotSent {
            detail,
            retry_after,
        } => {
            let cooldown = blame(state, session.id, retry_after, now).await?;
            let (next, keep_pin) = if pinned {
                // An earlier attempt is still uncertain: never leave this session.
                (after(now, cooldown.max(retry_delay(config, attempt))), true)
            } else if m.requested_session_id.is_some() {
                (after(now, cooldown), false)
            } else {
                // Nothing was sent: route again now; the cooldown keeps this session out.
                (now, false)
            };
            store::requeue(db, &m, next, keep_pin, &detail, now).await?
        }
        SendOutcome::Rejected { detail } => {
            finish(state, &m, FinalStatus::Failed, &detail, now).await?
        }
        SendOutcome::Ambiguous {
            detail,
            retry_after,
            blame_session,
        } => {
            if blame_session {
                blame(state, session.id, retry_after, now).await?;
            }
            let (delay, error) = if node.provider.retry_is_idempotent() {
                // Retried on this session, with the same key.
                let delay = retry_delay(config, attempt).max(retry_after.unwrap_or_default());
                (delay, detail)
            } else {
                // Not retried at all: this is how long the provider's webhook has to settle
                // it (see the top of this function).
                (
                    Duration::from_secs(config.meta_cloud.confirm_secs),
                    format!("{AWAITING_CONFIRMATION} ({detail})"),
                )
            };
            store::requeue(db, &m, after(now, delay), true, &error, now).await?
        }
        SendOutcome::Unknown { detail } => {
            finish(state, &m, FinalStatus::Unknown, &detail, now).await?
        }
        SendOutcome::CheckEngine { .. } => unreachable!("resolved above"),
    };
    if !applied {
        tracing::warn!(message_id = %m.id, "lease lost while sending; the new holder retries the same session");
    }
    tracing::debug!(message_id = %m.id, session = %session.id, outcome = label, "attempt finished");
    Ok(())
}

/// Ends a message as `failed` or `unknown` and, in the same transaction, records the event
/// that tells the tenant. `false` when the lease was lost: nothing was written.
async fn finish(
    state: &AppState,
    m: &Claimed,
    status: FinalStatus,
    error: &str,
    now: OffsetDateTime,
) -> anyhow::Result<bool> {
    let kind = match status {
        FinalStatus::Failed => "message.failed",
        FinalStatus::Unknown => "message.unknown",
    };
    let mut tx = state.db.begin().await?;
    let applied = store::finish(&mut *tx, m, status, error, now).await?;
    if applied {
        events::message_changed(&mut tx, m.tenant_id, m.id, kind, now).await?;
    }
    tx.commit().await?;
    if applied {
        state
            .metrics
            .inc(Counter::MessagesEnded, &[("status", status.as_str())]);
    }
    Ok(applied)
}

/// Counts a failure against the session and starts its cooldown. Returns the cooldown.
async fn blame(
    state: &AppState,
    session_id: Uuid,
    retry_after: Option<Duration>,
    now: OffsetDateTime,
) -> anyhow::Result<Duration> {
    let failures = store::record_session_failure(&state.db, session_id, now).await?;
    let at_least = retry_after.and_then(|d| time::Duration::try_from(d).ok());
    let cooldown = health::cooldown(&state.config.health, failures, at_least);
    store::extend_cooldown(&state.db, session_id, now + cooldown).await?;
    Ok(Duration::try_from(cooldown).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delay_doubles_and_caps() {
        let mut config = Config::parse("database_url = \"postgres://x\"").unwrap();
        config.dispatcher.retry_base_ms = 1_000;
        config.dispatcher.retry_max_secs = 60;
        assert_eq!(retry_delay(&config, 1), Duration::from_secs(1));
        assert_eq!(retry_delay(&config, 2), Duration::from_secs(2));
        assert_eq!(retry_delay(&config, 6), Duration::from_secs(32));
        assert_eq!(retry_delay(&config, 7), Duration::from_secs(60));
        assert_eq!(retry_delay(&config, 1_000), Duration::from_secs(60));
        assert_eq!(retry_delay(&config, 0), Duration::from_secs(1));
    }
}
