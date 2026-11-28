//! Every SQL statement msgproxy runs. Timestamps are passed in, never taken from the database
//! clock, so one `now` governs a whole decision.

use sqlx::{FromRow, PgPool, Postgres, Transaction};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::openwa::RemoteSession;

// ---- tenants and API keys ---------------------------------------------------------------------

pub async fn create_tenant(db: &PgPool, name: &str) -> sqlx::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO tenants (id, name) VALUES ($1, $2)")
        .bind(id)
        .bind(name)
        .execute(db)
        .await?;
    Ok(id)
}

pub async fn tenant_id_by_name(db: &PgPool, name: &str) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar("SELECT id FROM tenants WHERE name = $1")
        .bind(name)
        .fetch_optional(db)
        .await
}

#[derive(Debug, FromRow)]
pub struct TenantRow {
    pub id: Uuid,
    pub name: String,
    pub created_at: OffsetDateTime,
}

pub async fn list_tenants(db: &PgPool) -> sqlx::Result<Vec<TenantRow>> {
    sqlx::query_as("SELECT id, name, created_at FROM tenants ORDER BY name")
        .fetch_all(db)
        .await
}

pub async fn insert_api_key(
    db: &PgPool,
    tenant_id: Uuid,
    name: &str,
    prefix: &str,
    hash: &[u8],
) -> sqlx::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO api_keys (id, tenant_id, name, prefix, key_hash) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(tenant_id)
    .bind(name)
    .bind(prefix)
    .bind(hash)
    .execute(db)
    .await?;
    Ok(id)
}

/// `(api_key_id, tenant_id)` of an active key.
pub async fn api_key_by_hash(db: &PgPool, hash: &[u8]) -> sqlx::Result<Option<(Uuid, Uuid)>> {
    sqlx::query_as("SELECT id, tenant_id FROM api_keys WHERE key_hash = $1 AND revoked_at IS NULL")
        .bind(hash)
        .fetch_optional(db)
        .await
}

/// Revokes the active keys with this display prefix. Returns how many.
pub async fn revoke_api_key(db: &PgPool, prefix: &str, now: OffsetDateTime) -> sqlx::Result<u64> {
    Ok(
        sqlx::query("UPDATE api_keys SET revoked_at = $2 WHERE prefix = $1 AND revoked_at IS NULL")
            .bind(prefix)
            .bind(now)
            .execute(db)
            .await?
            .rows_affected(),
    )
}

// ---- sessions ---------------------------------------------------------------------------------

/// A session with the send counts its health and budget need.
#[derive(Debug, Clone, FromRow)]
pub struct SessionRow {
    pub id: Uuid,
    pub node: String,
    pub remote_id: String,
    pub tenant_id: Option<Uuid>,
    pub pool: String,
    pub name: Option<String>,
    pub phone: Option<String>,
    pub status: String,
    pub engine_loaded: bool,
    pub restriction_kind: Option<String>,
    pub restriction_expires_at: Option<OffsetDateTime>,
    pub last_active_at: Option<OffsetDateTime>,
    pub last_seen_at: Option<OffsetDateTime>,
    pub last_success_at: Option<OffsetDateTime>,
    pub last_used_at: Option<OffsetDateTime>,
    pub consecutive_failures: i32,
    pub cooldown_until: Option<OffsetDateTime>,
    pub sent_last_minute: i64,
    pub sent_last_day: i64,
}

/// Columns of [`SessionRow`]; `$1` is `now` for the send counts. Attempts that may have reached
/// WhatsApp (`sent`, `ambiguous`, `unknown`) count against the budget.
macro_rules! session_select {
    () => {
        "SELECT s.id, s.node, s.remote_id, s.tenant_id, s.pool, s.name, s.phone, s.status, \
                s.engine_loaded, s.restriction_kind, s.restriction_expires_at, s.last_active_at, \
                s.last_seen_at, s.last_success_at, s.last_used_at, s.consecutive_failures, \
                s.cooldown_until, \
                (SELECT count(*) FROM message_attempts a \
                  WHERE a.session_id = s.id AND a.outcome IN ('sent', 'ambiguous', 'unknown') \
                    AND a.started_at > $1 - interval '1 minute') AS sent_last_minute, \
                (SELECT count(*) FROM message_attempts a \
                  WHERE a.session_id = s.id AND a.outcome IN ('sent', 'ambiguous', 'unknown') \
                    AND a.started_at > $1 - interval '1 day') AS sent_last_day \
         FROM sessions s "
    };
}

/// The tenant's sessions in `pool`, ordered by id.
pub async fn pool_sessions(
    db: &PgPool,
    now: OffsetDateTime,
    tenant_id: Uuid,
    pool: &str,
) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(concat!(
        session_select!(),
        "WHERE s.tenant_id = $2 AND s.pool = $3 ORDER BY s.id"
    ))
    .bind(now)
    .bind(tenant_id)
    .bind(pool)
    .fetch_all(db)
    .await
}

/// One of the tenant's sessions.
pub async fn tenant_session(
    db: &PgPool,
    now: OffsetDateTime,
    tenant_id: Uuid,
    session_id: Uuid,
) -> sqlx::Result<Option<SessionRow>> {
    sqlx::query_as(concat!(
        session_select!(),
        "WHERE s.tenant_id = $2 AND s.id = $3"
    ))
    .bind(now)
    .bind(tenant_id)
    .bind(session_id)
    .fetch_optional(db)
    .await
}

/// All of the tenant's sessions, every pool.
pub async fn tenant_sessions(
    db: &PgPool,
    now: OffsetDateTime,
    tenant_id: Uuid,
) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(concat!(
        session_select!(),
        "WHERE s.tenant_id = $2 ORDER BY s.pool, s.name NULLS LAST, s.id"
    ))
    .bind(now)
    .bind(tenant_id)
    .fetch_all(db)
    .await
}

/// Every session, assigned or not (CLI).
pub async fn all_sessions(db: &PgPool, now: OffsetDateTime) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(concat!(
        session_select!(),
        "ORDER BY s.node, s.name NULLS LAST, s.remote_id"
    ))
    .bind(now)
    .fetch_all(db)
    .await
}

/// Inserts or refreshes a session seen in a node's list.
pub async fn upsert_remote_session(
    db: &PgPool,
    node: &str,
    s: &RemoteSession,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    let (restriction_kind, restriction_expires_at) = match &s.restriction {
        Some(r) => (Some(r.kind.as_str()), r.expires_at),
        None => (None, None),
    };
    sqlx::query(
        "INSERT INTO sessions (id, node, remote_id, name, phone, status, engine_loaded, \
                               restriction_kind, restriction_expires_at, last_active_at, \
                               last_seen_at, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11, $11) \
         ON CONFLICT (node, remote_id) DO UPDATE SET \
             name = EXCLUDED.name, phone = EXCLUDED.phone, status = EXCLUDED.status, \
             engine_loaded = EXCLUDED.engine_loaded, \
             restriction_kind = EXCLUDED.restriction_kind, \
             restriction_expires_at = EXCLUDED.restriction_expires_at, \
             last_active_at = EXCLUDED.last_active_at, \
             last_seen_at = EXCLUDED.last_seen_at, updated_at = EXCLUDED.updated_at",
    )
    .bind(Uuid::new_v4())
    .bind(node)
    .bind(&s.id)
    .bind(s.name.as_deref())
    .bind(s.phone.as_deref())
    .bind(&s.status)
    .bind(s.engine_loaded)
    .bind(restriction_kind)
    .bind(restriction_expires_at)
    .bind(s.last_active)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// Marks the node's sessions that were not in its latest list (seen before `now`) as `gone`.
pub async fn mark_missing_sessions_gone(
    db: &PgPool,
    node: &str,
    now: OffsetDateTime,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "UPDATE sessions SET status = 'gone', engine_loaded = false, updated_at = $2 \
         WHERE node = $1 AND status <> 'gone' AND (last_seen_at IS NULL OR last_seen_at < $2)",
    )
    .bind(node)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected())
}

/// Updates a session's status from a webhook (only rows the poller already knows).
pub async fn set_remote_status(
    tx: &mut Transaction<'_, Postgres>,
    node: &str,
    remote_id: &str,
    status: &str,
    now: OffsetDateTime,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "UPDATE sessions SET status = $3, updated_at = $4 WHERE node = $1 AND remote_id = $2",
    )
    .bind(node)
    .bind(remote_id)
    .bind(status)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

/// Assigns a session to a tenant and pool, creating the row if the poller has not seen it yet.
pub async fn assign_session(
    db: &PgPool,
    node: &str,
    remote_id: &str,
    tenant_id: Uuid,
    pool: &str,
    now: OffsetDateTime,
) -> sqlx::Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO sessions (id, node, remote_id, tenant_id, pool, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $6) \
         ON CONFLICT (node, remote_id) DO UPDATE SET \
             tenant_id = EXCLUDED.tenant_id, pool = EXCLUDED.pool, updated_at = EXCLUDED.updated_at \
         RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(node)
    .bind(remote_id)
    .bind(tenant_id)
    .bind(pool)
    .bind(now)
    .fetch_one(db)
    .await
}

/// Detaches a session from its tenant. Its sticky contacts go with it.
pub async fn unassign_session(
    db: &PgPool,
    node: &str,
    remote_id: &str,
    now: OffsetDateTime,
) -> sqlx::Result<u64> {
    let mut tx = db.begin().await?;
    let id: Option<Uuid> = sqlx::query_scalar(
        "UPDATE sessions SET tenant_id = NULL, updated_at = $3 \
         WHERE node = $1 AND remote_id = $2 RETURNING id",
    )
    .bind(node)
    .bind(remote_id)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(id) = id {
        sqlx::query("DELETE FROM contacts WHERE session_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(u64::from(id.is_some()))
}

pub async fn record_session_success(
    db: &PgPool,
    session_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE sessions SET consecutive_failures = 0, cooldown_until = NULL, \
                             last_success_at = $2, updated_at = $2 WHERE id = $1",
    )
    .bind(session_id)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// Counts a failure; returns the new consecutive-failure count.
pub async fn record_session_failure(
    db: &PgPool,
    session_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<i32> {
    sqlx::query_scalar(
        "UPDATE sessions SET consecutive_failures = consecutive_failures + 1, \
                             last_failure_at = $2, updated_at = $2 \
         WHERE id = $1 RETURNING consecutive_failures",
    )
    .bind(session_id)
    .bind(now)
    .fetch_one(db)
    .await
}

/// Extends a session's cooldown to `until` (never shortens it).
pub async fn extend_cooldown(
    db: &PgPool,
    session_id: Uuid,
    until: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE sessions SET cooldown_until = GREATEST(COALESCE(cooldown_until, $2), $2) \
         WHERE id = $1",
    )
    .bind(session_id)
    .bind(until)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn touch_session_used(
    db: &PgPool,
    session_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE sessions SET last_used_at = $2 WHERE id = $1")
        .bind(session_id)
        .bind(now)
        .execute(db)
        .await?;
    Ok(())
}

// ---- sticky contacts --------------------------------------------------------------------------

pub async fn sticky_session(
    db: &PgPool,
    tenant_id: Uuid,
    recipient: &str,
) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar("SELECT session_id FROM contacts WHERE tenant_id = $1 AND recipient = $2")
        .bind(tenant_id)
        .bind(recipient)
        .fetch_optional(db)
        .await
}

pub async fn bind_contact(
    db: &PgPool,
    tenant_id: Uuid,
    recipient: &str,
    session_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO contacts (tenant_id, recipient, session_id, updated_at) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (tenant_id, recipient) DO UPDATE SET \
             session_id = EXCLUDED.session_id, updated_at = EXCLUDED.updated_at",
    )
    .bind(tenant_id)
    .bind(recipient)
    .bind(session_id)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

// ---- messages ---------------------------------------------------------------------------------

pub struct NewMessage<'a> {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub api_key_id: Uuid,
    pub idempotency_key: Option<&'a str>,
    pub request_hash: &'a [u8],
    pub recipient: &'a str,
    pub body: &'a str,
    pub pool: &'a str,
    pub requested_session_id: Option<Uuid>,
    pub now: OffsetDateTime,
    pub expires_at: OffsetDateTime,
}

pub enum Inserted {
    New(Uuid),
    /// The idempotency key exists: its message id and request hash.
    Existing {
        id: Uuid,
        request_hash: Vec<u8>,
    },
}

pub async fn insert_message(db: &PgPool, m: &NewMessage<'_>) -> sqlx::Result<Inserted> {
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO messages (id, tenant_id, api_key_id, idempotency_key, request_hash, \
                               recipient, body, pool, requested_session_id, status, \
                               next_attempt_at, created_at, updated_at, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'queued', $10, $10, $10, $11) \
         ON CONFLICT (tenant_id, idempotency_key) DO NOTHING RETURNING id",
    )
    .bind(m.id)
    .bind(m.tenant_id)
    .bind(m.api_key_id)
    .bind(m.idempotency_key)
    .bind(m.request_hash)
    .bind(m.recipient)
    .bind(m.body)
    .bind(m.pool)
    .bind(m.requested_session_id)
    .bind(m.now)
    .bind(m.expires_at)
    .fetch_optional(db)
    .await?;
    if let Some(id) = inserted {
        return Ok(Inserted::New(id));
    }
    // Only a conflicting idempotency key skips the insert, so the key is set here.
    let (id, request_hash): (Uuid, Vec<u8>) = sqlx::query_as(
        "SELECT id, request_hash FROM messages WHERE tenant_id = $1 AND idempotency_key = $2",
    )
    .bind(m.tenant_id)
    .bind(m.idempotency_key)
    .fetch_one(db)
    .await?;
    Ok(Inserted::Existing { id, request_hash })
}

#[derive(Debug, Clone, FromRow)]
pub struct MessageView {
    pub id: Uuid,
    pub status: String,
    pub recipient: String,
    pub pool: String,
    pub session_id: Option<Uuid>,
    pub session_phone: Option<String>,
    pub attempts: i32,
    pub provider_message_id: Option<String>,
    pub last_error: Option<String>,
    pub idempotency_key: Option<String>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub sent_at: Option<OffsetDateTime>,
    pub expires_at: OffsetDateTime,
}

pub async fn message_view(
    db: &PgPool,
    tenant_id: Uuid,
    id: Uuid,
) -> sqlx::Result<Option<MessageView>> {
    sqlx::query_as(
        "SELECT m.id, m.status, m.recipient, m.pool, m.session_id, s.phone AS session_phone, \
                m.attempts, m.provider_message_id, m.last_error, m.idempotency_key, \
                m.created_at, m.updated_at, m.sent_at, m.expires_at \
         FROM messages m LEFT JOIN sessions s ON s.id = m.session_id \
         WHERE m.tenant_id = $1 AND m.id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_optional(db)
    .await
}

/// A message held by one dispatcher worker. Every write about it goes through `lease_id`.
#[derive(Debug, Clone, FromRow)]
pub struct Claimed {
    pub id: Uuid,
    pub lease_id: Uuid,
    pub tenant_id: Uuid,
    pub recipient: String,
    pub body: String,
    pub pool: String,
    pub requested_session_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub pinned: bool,
    pub attempts: i32,
    pub expires_at: OffsetDateTime,
    /// `sending` when the message was taken over from a worker whose lease expired.
    pub prev_status: String,
}

/// Claims up to `limit` due messages: queued and due, or held by an expired lease.
pub async fn claim_messages(
    db: &PgPool,
    now: OffsetDateTime,
    lease_until: OffsetDateTime,
    limit: i64,
) -> sqlx::Result<Vec<Claimed>> {
    sqlx::query_as(
        "WITH due AS ( \
             SELECT id, status AS prev_status FROM messages \
             WHERE (status = 'queued' AND next_attempt_at <= $1) \
                OR (status = 'sending' AND locked_until < $1) \
             ORDER BY next_attempt_at, id \
             LIMIT $3 \
             FOR UPDATE SKIP LOCKED) \
         UPDATE messages m \
            SET status = 'sending', locked_until = $2, lease_id = gen_random_uuid(), \
                updated_at = $1 \
           FROM due WHERE m.id = due.id \
         RETURNING m.id, m.lease_id, m.tenant_id, m.recipient, m.body, m.pool, \
                   m.requested_session_id, m.session_id, m.pinned, m.attempts, m.expires_at, \
                   due.prev_status",
    )
    .bind(now)
    .bind(lease_until)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Records the session about to be called (and the pin), before the call. `false` if the lease
/// was lost: the caller must not send.
pub async fn begin_attempt(
    db: &PgPool,
    m: &Claimed,
    session_id: Uuid,
    pinned: bool,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE messages SET session_id = $3, pinned = $4, attempts = attempts + 1, \
                             updated_at = $5 \
         WHERE id = $1 AND lease_id = $2 AND status = 'sending'",
    )
    .bind(m.id)
    .bind(m.lease_id)
    .bind(session_id)
    .bind(pinned)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

pub async fn mark_sent(
    db: &PgPool,
    m: &Claimed,
    provider_message_id: Option<&str>,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE messages SET status = 'sent', provider_message_id = $3, sent_at = $4, \
                             last_error = NULL, locked_until = NULL, lease_id = NULL, \
                             updated_at = $4 \
         WHERE id = $1 AND lease_id = $2",
    )
    .bind(m.id)
    .bind(m.lease_id)
    .bind(provider_message_id)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// Puts the message back in the queue for `next_attempt_at`.
pub async fn requeue(
    db: &PgPool,
    m: &Claimed,
    next_attempt_at: OffsetDateTime,
    pinned: bool,
    last_error: &str,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE messages SET status = 'queued', next_attempt_at = $3, pinned = $4, \
                             last_error = $5, locked_until = NULL, lease_id = NULL, \
                             updated_at = $6 \
         WHERE id = $1 AND lease_id = $2",
    )
    .bind(m.id)
    .bind(m.lease_id)
    .bind(next_attempt_at)
    .bind(pinned)
    .bind(last_error)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// Ends the message as `failed` or `unknown`.
pub async fn finish(
    db: &PgPool,
    m: &Claimed,
    status: FinalStatus,
    last_error: &str,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE messages SET status = $3, last_error = $4, locked_until = NULL, lease_id = NULL, \
                             updated_at = $5 \
         WHERE id = $1 AND lease_id = $2",
    )
    .bind(m.id)
    .bind(m.lease_id)
    .bind(status.as_str())
    .bind(last_error)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalStatus {
    Failed,
    Unknown,
}

impl FinalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            FinalStatus::Failed => "failed",
            FinalStatus::Unknown => "unknown",
        }
    }
}

pub struct Attempt<'a> {
    pub message_id: Uuid,
    pub session_id: Uuid,
    pub started_at: OffsetDateTime,
    pub finished_at: OffsetDateTime,
    pub outcome: &'static str,
    pub http_status: Option<u16>,
    pub detail: Option<&'a str>,
}

pub async fn insert_attempt(db: &PgPool, a: &Attempt<'_>) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO message_attempts (message_id, session_id, started_at, finished_at, outcome, \
                                       http_status, detail) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(a.message_id)
    .bind(a.session_id)
    .bind(a.started_at)
    .bind(a.finished_at)
    .bind(a.outcome)
    .bind(a.http_status.map(i32::from))
    .bind(a.detail)
    .execute(db)
    .await?;
    Ok(())
}

/// Advances a message from a delivery receipt. Only moves forward: `to` is applied when the
/// message's status is one of `from`.
pub async fn apply_receipt(
    tx: &mut Transaction<'_, Postgres>,
    node: &str,
    remote_session_id: &str,
    provider_message_id: &str,
    to: &str,
    from: &[&str],
    now: OffsetDateTime,
) -> sqlx::Result<u64> {
    let from: Vec<String> = from.iter().map(|s| (*s).to_owned()).collect();
    Ok(sqlx::query(
        "UPDATE messages m SET status = $4, updated_at = $6 \
           FROM sessions s \
          WHERE s.node = $1 AND s.remote_id = $2 AND m.session_id = s.id \
            AND m.provider_message_id = $3 AND m.status = ANY($5)",
    )
    .bind(node)
    .bind(remote_session_id)
    .bind(provider_message_id)
    .bind(to)
    .bind(from)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

// ---- webhook de-duplication -------------------------------------------------------------------

/// `true` the first time a `(node, key)` pair is seen.
pub async fn first_delivery(
    tx: &mut Transaction<'_, Postgres>,
    node: &str,
    idempotency_key: &str,
    event: &str,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "INSERT INTO webhook_events (node, idempotency_key, event, received_at) \
         VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
    )
    .bind(node)
    .bind(idempotency_key)
    .bind(event)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        == 1)
}

pub async fn prune_webhook_events(db: &PgPool, before: OffsetDateTime) -> sqlx::Result<u64> {
    Ok(
        sqlx::query("DELETE FROM webhook_events WHERE received_at < $1")
            .bind(before)
            .execute(db)
            .await?
            .rows_affected(),
    )
}
