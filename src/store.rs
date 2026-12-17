//! Every SQL statement msgproxy runs. Timestamps are passed in, never taken from the database
//! clock, so one `now` governs a whole decision.

use sqlx::{FromRow, PgConnection, PgExecutor, PgPool, Postgres, Transaction};
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use crate::openwa::RemoteSession;

// ---- tenants and API keys ---------------------------------------------------------------------

pub async fn create_tenant(db: impl PgExecutor<'_>, name: &str) -> sqlx::Result<Uuid> {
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
    pub plan: String,
    pub status: String,
    pub created_at: OffsetDateTime,
}

pub async fn list_tenants(db: &PgPool) -> sqlx::Result<Vec<TenantRow>> {
    sqlx::query_as("SELECT id, name, plan, status, created_at FROM tenants ORDER BY name")
        .fetch_all(db)
        .await
}

/// A tenant's standing, locked for the transaction: `(name, status)`. `None`: no such tenant.
pub async fn lock_tenant_status(
    conn: &mut PgConnection,
    tenant_id: Uuid,
) -> sqlx::Result<Option<(String, String)>> {
    sqlx::query_as("SELECT name, status FROM tenants WHERE id = $1 FOR UPDATE")
        .bind(tenant_id)
        .fetch_optional(conn)
        .await
}

/// Sets a tenant's standing (`active`, `suspended`) with the operator's reason.
pub async fn set_tenant_status(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    status: &str,
    reason: Option<&str>,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE tenants SET status = $2, status_reason = $3, status_changed_at = $4          WHERE id = $1",
    )
    .bind(tenant_id)
    .bind(status)
    .bind(reason)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// A tenant's sessions: `(id, node, remote id, created by the tenant)`, for deleting it.
pub async fn tenant_session_refs(
    conn: &mut PgConnection,
    tenant_id: Uuid,
) -> sqlx::Result<Vec<(Uuid, String, String, bool)>> {
    sqlx::query_as(
        "SELECT id, node, remote_id, self_service FROM sessions WHERE tenant_id = $1          ORDER BY id FOR UPDATE",
    )
    .bind(tenant_id)
    .fetch_all(conn)
    .await
}

/// Deletes a tenant and, by its foreign keys, everything that belongs to it: keys, messages,
/// events, members, its audit records. Its sessions stay, without a tenant.
pub async fn delete_tenant(db: impl PgExecutor<'_>, tenant_id: Uuid) -> sqlx::Result<bool> {
    Ok(sqlx::query("DELETE FROM tenants WHERE id = $1")
        .bind(tenant_id)
        .execute(db)
        .await?
        .rows_affected()
        == 1)
}

/// Moves a tenant to a plan. `false` when the tenant does not exist; an unknown plan is a
/// foreign-key error.
pub async fn set_tenant_plan(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    plan: &str,
) -> sqlx::Result<bool> {
    Ok(sqlx::query("UPDATE tenants SET plan = $2 WHERE id = $1")
        .bind(tenant_id)
        .bind(plan)
        .execute(db)
        .await?
        .rows_affected()
        == 1)
}

// ---- plans ------------------------------------------------------------------------------------

/// A plan's limits. `None` means no limit.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct PlanRow {
    pub name: String,
    pub requests_per_minute: Option<i32>,
    pub burst: Option<i32>,
    pub messages_per_day: Option<i64>,
    pub messages_per_month: Option<i64>,
    pub max_queued: Option<i64>,
    /// Sessions a tenant may have. 0: it cannot create any itself.
    pub max_sessions: Option<i32>,
}

macro_rules! plan_columns {
    () => {
        "name, requests_per_minute, burst, messages_per_day, messages_per_month, max_queued, \
         max_sessions"
    };
}

pub async fn list_plans(db: &PgPool) -> sqlx::Result<Vec<PlanRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        plan_columns!(),
        " FROM plans ORDER BY name"
    ))
    .fetch_all(db)
    .await
}

pub async fn plan_by_name(db: impl PgExecutor<'_>, name: &str) -> sqlx::Result<Option<PlanRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        plan_columns!(),
        " FROM plans WHERE name = $1"
    ))
    .bind(name)
    .fetch_optional(db)
    .await
}

/// The plan, locked until the transaction ends.
pub async fn plan_by_name_for_update(
    conn: &mut PgConnection,
    name: &str,
) -> sqlx::Result<Option<PlanRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        plan_columns!(),
        " FROM plans WHERE name = $1 FOR UPDATE"
    ))
    .bind(name)
    .fetch_optional(conn)
    .await
}

/// The plan of a tenant.
pub async fn tenant_plan(db: impl PgExecutor<'_>, tenant_id: Uuid) -> sqlx::Result<PlanRow> {
    sqlx::query_as(
        "SELECT p.name, p.requests_per_minute, p.burst, p.messages_per_day, \
                p.messages_per_month, p.max_queued, p.max_sessions \
         FROM tenants t JOIN plans p ON p.name = t.plan WHERE t.id = $1",
    )
    .bind(tenant_id)
    .fetch_one(db)
    .await
}

/// Creates the plan or replaces all of its limits.
pub async fn upsert_plan(
    db: impl PgExecutor<'_>,
    plan: &PlanRow,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO plans (name, requests_per_minute, burst, messages_per_day, \
                            messages_per_month, max_queued, max_sessions, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8) \
         ON CONFLICT (name) DO UPDATE SET \
             requests_per_minute = EXCLUDED.requests_per_minute, burst = EXCLUDED.burst, \
             messages_per_day = EXCLUDED.messages_per_day, \
             messages_per_month = EXCLUDED.messages_per_month, \
             max_queued = EXCLUDED.max_queued, max_sessions = EXCLUDED.max_sessions, \
             updated_at = EXCLUDED.updated_at",
    )
    .bind(&plan.name)
    .bind(plan.requests_per_minute)
    .bind(plan.burst)
    .bind(plan.messages_per_day)
    .bind(plan.messages_per_month)
    .bind(plan.max_queued)
    .bind(plan.max_sessions)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// Tenants on a plan.
pub async fn plan_tenant_count(db: impl PgExecutor<'_>, name: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT count(*) FROM tenants WHERE plan = $1")
        .bind(name)
        .fetch_one(db)
        .await
}

/// Deletes a plan no tenant is on. Returns how many rows went (0: no such plan).
pub async fn delete_plan(db: impl PgExecutor<'_>, name: &str) -> sqlx::Result<u64> {
    Ok(sqlx::query("DELETE FROM plans WHERE name = $1")
        .bind(name)
        .execute(db)
        .await?
        .rows_affected())
}

pub async fn insert_api_key(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    name: &str,
    prefix: &str,
    hash: &[u8],
) -> sqlx::Result<Uuid> {
    create_api_key(
        db,
        &NewApiKey {
            tenant_id,
            name,
            prefix,
            hash,
            created_by: None,
            now: OffsetDateTime::now_utc(),
        },
    )
    .await
}

pub struct NewApiKey<'a> {
    pub tenant_id: Uuid,
    pub name: &'a str,
    pub prefix: &'a str,
    pub hash: &'a [u8],
    /// The dashboard user who created it; `None` at the CLI.
    pub created_by: Option<Uuid>,
    pub now: OffsetDateTime,
}

pub async fn create_api_key(db: impl PgExecutor<'_>, k: &NewApiKey<'_>) -> sqlx::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO api_keys (id, tenant_id, name, prefix, key_hash, created_by, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(k.tenant_id)
    .bind(k.name)
    .bind(k.prefix)
    .bind(k.hash)
    .bind(k.created_by)
    .bind(k.now)
    .execute(db)
    .await?;
    Ok(id)
}

/// Notes that a key was used at `now`, unless that was already noted less than `every` ago
/// (by this instance or another). One row, by its primary key.
pub async fn touch_api_key(
    db: impl PgExecutor<'_>,
    id: Uuid,
    now: OffsetDateTime,
    every: time::Duration,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE api_keys SET last_used_at = $2 \
         WHERE id = $1 AND (last_used_at IS NULL OR last_used_at <= $3)",
    )
    .bind(id)
    .bind(now)
    .bind(now - every)
    .execute(db)
    .await?;
    Ok(())
}

/// A key as the dashboard lists it: never its hash.
#[derive(Debug, Clone, FromRow)]
pub struct ApiKeyRow {
    pub id: Uuid,
    pub name: String,
    pub prefix: String,
    pub created_at: OffsetDateTime,
    pub created_by: Option<Uuid>,
    /// The e-mail address of `created_by`, while that user exists.
    pub created_by_email: Option<String>,
    pub last_used_at: Option<OffsetDateTime>,
    pub revoked_at: Option<OffsetDateTime>,
}

/// The tenant's keys that are not revoked, newest first.
pub async fn tenant_api_keys(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
) -> sqlx::Result<Vec<ApiKeyRow>> {
    sqlx::query_as(
        "SELECT k.id, k.name, k.prefix, k.created_at, k.created_by, u.email AS created_by_email, \
                k.last_used_at, k.revoked_at \
         FROM api_keys k LEFT JOIN users u ON u.id = k.created_by \
         WHERE k.tenant_id = $1 AND k.revoked_at IS NULL \
         ORDER BY k.created_at DESC, k.id",
    )
    .bind(tenant_id)
    .fetch_all(db)
    .await
}

/// Revokes one of the tenant's active keys. Returns its prefix, or `None` when the tenant has
/// no such active key.
pub async fn revoke_tenant_api_key(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "UPDATE api_keys SET revoked_at = $3 \
         WHERE tenant_id = $1 AND id = $2 AND revoked_at IS NULL RETURNING prefix",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(now)
    .fetch_optional(db)
    .await
}

/// An active key with its tenant's plan: everything a request needs to be admitted.
#[derive(Debug, Clone, FromRow)]
pub struct AuthRow {
    pub api_key_id: Uuid,
    pub key_prefix: String,
    pub tenant_id: Uuid,
    pub plan: String,
    pub requests_per_minute: Option<i32>,
    pub burst: Option<i32>,
    pub messages_per_day: Option<i64>,
    pub messages_per_month: Option<i64>,
    pub max_queued: Option<i64>,
    pub max_sessions: Option<i32>,
    pub last_used_at: Option<OffsetDateTime>,
}

pub async fn authenticate(db: &PgPool, hash: &[u8]) -> sqlx::Result<Option<AuthRow>> {
    sqlx::query_as(
        "SELECT k.id AS api_key_id, k.prefix AS key_prefix, k.tenant_id, p.name AS plan, \
                p.requests_per_minute, p.burst, p.messages_per_day, p.messages_per_month, \
                p.max_queued, p.max_sessions, k.last_used_at \
         FROM api_keys k \
         JOIN tenants t ON t.id = k.tenant_id \
         JOIN plans p ON p.name = t.plan \
         WHERE k.key_hash = $1 AND k.revoked_at IS NULL",
    )
    .bind(hash)
    .fetch_optional(db)
    .await
}

/// Revokes the active keys with this display prefix. Returns `(key id, tenant id)` of each.
pub async fn revoke_api_key(
    db: impl PgExecutor<'_>,
    prefix: &str,
    now: OffsetDateTime,
) -> sqlx::Result<Vec<(Uuid, Uuid)>> {
    sqlx::query_as(
        "UPDATE api_keys SET revoked_at = $2 WHERE prefix = $1 AND revoked_at IS NULL \
         RETURNING id, tenant_id",
    )
    .bind(prefix)
    .bind(now)
    .fetch_all(db)
    .await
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
    /// Set while msgproxy is starting the session again after its node came back.
    pub recovery_started_at: Option<OffsetDateTime>,
    /// The tenant created it through the API, and may link, restart and delete it.
    pub self_service: bool,
    /// When msgproxy's webhook was last found in order on the node, and the last error.
    pub hook_checked_at: Option<OffsetDateTime>,
    pub hook_error: Option<String>,
    /// The provider's rating of the number, where it has one (`green`, `yellow`, `red`).
    pub quality: Option<String>,
    pub sent_last_minute: i64,
    pub sent_last_day: i64,
    /// The node's circuit breaker is open: nothing may be sent through it.
    pub node_circuit_open: bool,
}

/// Columns of [`SessionRow`]; `$1` is `now` for the send counts. Attempts that may have reached
/// WhatsApp (`sent`, `ambiguous`, `unknown`) count against the budget. The day's count is not
/// taken for a Cloud API number: msgproxy sets no daily budget of its own there (Meta's
/// messaging limits apply), and counting a day of a high-volume number for every message it
/// routes would cost more than the sending.
macro_rules! session_select {
    () => {
        "SELECT s.id, s.node, s.remote_id, s.tenant_id, s.pool, s.name, s.phone, s.status, \
                s.engine_loaded, s.restriction_kind, s.restriction_expires_at, s.last_active_at, \
                s.last_seen_at, s.last_success_at, s.last_used_at, s.consecutive_failures, \
                s.cooldown_until, s.recovery_started_at, s.self_service, s.hook_checked_at, \
                s.hook_error, s.quality, \
                (SELECT count(*) FROM message_attempts a \
                  WHERE a.session_id = s.id AND a.outcome IN ('sent', 'ambiguous', 'unknown') \
                    AND a.started_at > $1 - interval '1 minute') AS sent_last_minute, \
                (SELECT count(*) FROM message_attempts a \
                  WHERE a.session_id = s.id AND a.outcome IN ('sent', 'ambiguous', 'unknown') \
                    AND a.started_at > $1 - interval '1 day' \
                    AND n.provider IS DISTINCT FROM 'meta-cloud') \
                    AS sent_last_day, \
                (n.circuit_opened_at IS NOT NULL) AS node_circuit_open \
         FROM sessions s LEFT JOIN nodes n ON n.name = s.node "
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

/// Every session a tenant uses, on every node (metrics).
pub async fn assigned_sessions(db: &PgPool, now: OffsetDateTime) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(concat!(
        session_select!(),
        "WHERE s.tenant_id IS NOT NULL ORDER BY s.node, s.id"
    ))
    .bind(now)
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

/// Inserts or refreshes a session a poll saw in its node's list. `now` is the poll's instant: a
/// session listed as ready carries it in `last_ready_at`, which is what "ready at the node's
/// last good poll" is read from (`begin_recovery`). The stamp never goes back, so two instances
/// polling the same node cannot undo each other's.
pub async fn upsert_remote_session(
    db: &PgPool,
    node: &str,
    s: &RemoteSession,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    put_remote_session(db, node, s, now, true).await
}

/// Stores what a node said about one session outside a poll (after a start, after a refused
/// send). The session's state is updated; `last_ready_at` is not, because it belongs to the
/// polls: a stamp from the wall clock between two polls could make a session that the next
/// poll sees down look as if that poll had seen it ready.
pub async fn refresh_remote_session(
    db: &PgPool,
    node: &str,
    s: &RemoteSession,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    put_remote_session(db, node, s, now, false).await
}

async fn put_remote_session(
    db: &PgPool,
    node: &str,
    s: &RemoteSession,
    now: OffsetDateTime,
    from_poll: bool,
) -> sqlx::Result<()> {
    let (restriction_kind, restriction_expires_at) = match &s.restriction {
        Some(r) => (Some(r.kind.as_str()), r.expires_at),
        None => (None, None),
    };
    sqlx::query(
        "INSERT INTO sessions (id, node, remote_id, name, phone, status, engine_loaded, \
                               restriction_kind, restriction_expires_at, last_active_at, \
                               last_seen_at, created_at, updated_at, last_ready_at, quality) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11, $11, \
                 CASE WHEN $12 AND $6 = 'ready' AND $7 THEN $11 END, $13) \
         ON CONFLICT (node, remote_id) DO UPDATE SET \
             quality = EXCLUDED.quality, \
             name = EXCLUDED.name, phone = EXCLUDED.phone, status = EXCLUDED.status, \
             engine_loaded = EXCLUDED.engine_loaded, \
             restriction_kind = EXCLUDED.restriction_kind, \
             restriction_expires_at = EXCLUDED.restriction_expires_at, \
             last_active_at = EXCLUDED.last_active_at, \
             last_seen_at = EXCLUDED.last_seen_at, updated_at = EXCLUDED.updated_at, \
             last_ready_at = GREATEST(sessions.last_ready_at, EXCLUDED.last_ready_at)",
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
    .bind(from_poll)
    .bind(s.quality.as_deref())
    .execute(db)
    .await?;
    Ok(())
}

/// The node could not be asked right now for a reason that is not its fault: its sessions
/// count as seen, with what was last known of them.
pub async fn touch_node_sessions(
    db: &PgPool,
    node: &str,
    now: OffsetDateTime,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "UPDATE sessions SET last_seen_at = GREATEST(last_seen_at, $2) \
          WHERE node = $1 AND status <> 'gone' AND last_seen_at IS NOT NULL",
    )
    .bind(node)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected())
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
/// A session the tenant created itself stays its own to manage only while it stays with that
/// tenant: given to another tenant, it is an operator-assigned session like any other.
pub async fn assign_session(
    db: impl PgExecutor<'_>,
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
             self_service = sessions.self_service \
                            AND sessions.tenant_id IS NOT DISTINCT FROM EXCLUDED.tenant_id, \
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

/// Detaches a session from its tenant. Its sticky contacts go with it, any recovery of it
/// stops, and it is no longer a session its tenant created (`self_service`): whoever gets it
/// next did not create it. Returns the session's id and the tenant it belonged to, when the session exists.
pub async fn unassign_session(
    tx: &mut PgConnection,
    node: &str,
    remote_id: &str,
    now: OffsetDateTime,
) -> sqlx::Result<Option<(Uuid, Option<Uuid>)>> {
    let found: Option<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "UPDATE sessions s SET tenant_id = NULL, updated_at = $3, recovery_started_at = NULL, \
                               recovery_next_at = NULL, self_service = false \
           FROM (SELECT id, tenant_id FROM sessions \
                  WHERE node = $1 AND remote_id = $2 FOR UPDATE) old \
          WHERE s.id = old.id RETURNING s.id, old.tenant_id",
    )
    .bind(node)
    .bind(remote_id)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((id, _)) = found {
        sqlx::query("DELETE FROM contacts WHERE session_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    Ok(found)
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
    /// The key that queued it; `None` for a test message sent from the dashboard.
    pub api_key_id: Option<Uuid>,
    pub idempotency_key: Option<&'a str>,
    pub request_hash: &'a [u8],
    pub recipient: &'a str,
    /// The text; empty for a template.
    pub body: &'a str,
    /// The message template (`name`, `language`, `components`), when the message is one.
    pub template: Option<&'a serde_json::Value>,
    pub pool: &'a str,
    pub requested_session_id: Option<Uuid>,
    pub now: OffsetDateTime,
    pub expires_at: OffsetDateTime,
}

/// Limits checked when a message is accepted. `None` means no limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AcceptLimits {
    pub messages_per_day: Option<i64>,
    pub messages_per_month: Option<i64>,
    pub max_queued: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaPeriod {
    Day,
    Month,
}

impl QuotaPeriod {
    pub fn as_str(self) -> &'static str {
        match self {
            QuotaPeriod::Day => "day",
            QuotaPeriod::Month => "month",
        }
    }
}

/// Everything decided in the one transaction that accepts a message.
pub struct Acceptance<'a> {
    pub message: &'a NewMessage<'a>,
    pub limits: AcceptLimits,
    /// The UTC day and the first day of the UTC month of `message.now`.
    pub day: Date,
    pub month: Date,
    /// When set (and the request has no idempotency key): an identical request accepted after
    /// this instant makes this one a duplicate.
    pub dedupe_after: Option<OffsetDateTime>,
    pub audit: &'a AuditEntry<'a>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Accepted {
    New(Uuid),
    /// The idempotency key exists: its message id and request hash.
    Replayed {
        id: Uuid,
        request_hash: Vec<u8>,
    },
    /// An identical request was accepted inside the duplicate window: its message.
    Duplicate(Uuid),
    QuotaExceeded {
        period: QuotaPeriod,
        limit: i64,
    },
    QueueFull {
        limit: i64,
    },
    /// The tenant is suspended: it sends nothing.
    Suspended,
    /// The tenant is being deleted: it sends nothing.
    Deleting,
}

/// Counts a tenant's waiting messages, at most `$2` per status: `$1` is the tenant. Public so
/// that a test can check its plan.
pub const WAITING_BOUNDED_SQL: &str = "SELECT (SELECT count(*) FROM (SELECT 1 FROM messages \
                                            WHERE tenant_id = $1 AND status = 'queued' \
                                            LIMIT $2) q) \
                  + (SELECT count(*) FROM (SELECT 1 FROM messages \
                                            WHERE tenant_id = $1 AND status = 'sending' \
                                            LIMIT $2) s)";

/// Accepts a message: inserts it, counts it against the tenant's quotas and queue cap, and
/// records it in the audit log, all or nothing. A replay or duplicate changes nothing and
/// counts against nothing.
pub async fn accept_message(db: &PgPool, a: &Acceptance<'_>) -> sqlx::Result<Accepted> {
    let m = a.message;
    let mut tx = db.begin().await?;

    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO messages (id, tenant_id, api_key_id, idempotency_key, request_hash, \
                               recipient, body, pool, requested_session_id, status, \
                               next_attempt_at, created_at, updated_at, expires_at, template) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'queued', $10, $10, $10, $11, $12) \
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
    .bind(m.template.map(sqlx::types::Json))
    .fetch_optional(&mut *tx)
    .await?;
    if inserted.is_none() {
        tx.rollback().await?;
        // Only a conflicting idempotency key skips the insert, so the key is set here.
        let (id, request_hash): (Uuid, Vec<u8>) = sqlx::query_as(
            "SELECT id, request_hash FROM messages WHERE tenant_id = $1 AND idempotency_key = $2",
        )
        .bind(m.tenant_id)
        .bind(m.idempotency_key)
        .fetch_one(db)
        .await?;
        return Ok(Accepted::Replayed { id, request_hash });
    }

    if let (None, Some(after)) = (m.idempotency_key, a.dedupe_after) {
        // Takes the (tenant, request) slot unless a fresh message holds it. The unique index
        // makes two identical concurrent requests wait for each other here. A message that
        // ended `failed` was not delivered, so sending it again is not a duplicate.
        let claimed: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO recent_requests (tenant_id, request_hash, message_id, created_at) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (tenant_id, request_hash) DO UPDATE SET \
                 message_id = EXCLUDED.message_id, created_at = EXCLUDED.created_at \
             WHERE recent_requests.created_at <= $5 \
                OR (SELECT status FROM messages WHERE id = recent_requests.message_id) = 'failed' \
             RETURNING message_id",
        )
        .bind(m.tenant_id)
        .bind(m.request_hash)
        .bind(m.id)
        .bind(m.now)
        .bind(after)
        .fetch_optional(&mut *tx)
        .await?;
        if claimed.is_none() {
            tx.rollback().await?;
            let existing: Uuid = sqlx::query_scalar(
                "SELECT message_id FROM recent_requests \
                 WHERE tenant_id = $1 AND request_hash = $2",
            )
            .bind(m.tenant_id)
            .bind(m.request_hash)
            .fetch_one(db)
            .await?;
            return Ok(Accepted::Duplicate(existing));
        }
    }

    // A suspended tenant sends nothing new. Checked only now: a retry of a message accepted
    // before the suspension (its Idempotency-Key, or a duplicate) is answered as it was, since
    // that message is still sent; a `402` would tell the client it was refused. The insert
    // above holds a key-share lock on the tenant, which `lock_tenant_status` waits for, so no
    // message is accepted after a suspension commits.
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM tenants WHERE id = $1")
        .bind(m.tenant_id)
        .fetch_optional(&mut *tx)
        .await?;
    match status.as_deref() {
        Some("suspended") => {
            tx.rollback().await?;
            return Ok(Accepted::Suspended);
        }
        Some("deleting" | "deleted") => {
            tx.rollback().await?;
            return Ok(Accepted::Deleting);
        }
        _ => {}
    }

    // Both counters in one statement, always in the same order: this row lock also makes the
    // tenant's concurrent requests take turns, so the queue cap below is exact.
    let usage: Vec<(String, i64)> = sqlx::query_as(
        "INSERT INTO tenant_usage (tenant_id, period, period_start, messages, updated_at) \
         VALUES ($1, 'day', $2, 1, $4), ($1, 'month', $3, 1, $4) \
         ON CONFLICT (tenant_id, period, period_start) DO UPDATE SET \
             messages = tenant_usage.messages + 1, updated_at = EXCLUDED.updated_at \
         RETURNING period, messages",
    )
    .bind(m.tenant_id)
    .bind(a.day)
    .bind(a.month)
    .bind(m.now)
    .fetch_all(&mut *tx)
    .await?;
    for (period, limit) in [
        (QuotaPeriod::Day, a.limits.messages_per_day),
        (QuotaPeriod::Month, a.limits.messages_per_month),
    ] {
        let Some(limit) = limit else { continue };
        let used = usage
            .iter()
            .find(|(p, _)| p == period.as_str())
            .map(|(_, n)| *n)
            .ok_or(sqlx::Error::RowNotFound)?;
        if used > limit {
            tx.rollback().await?;
            return Ok(Accepted::QuotaExceeded { period, limit });
        }
    }

    if let Some(limit) = a.limits.max_queued {
        // Counts this message too. One bounded count per status, so that each reads its own
        // partial index (`messages_tenant_due`, `messages_tenant_leased`) and nothing else: the
        // cost depends on what is waiting, never on how many messages the tenant has sent.
        let waiting: i64 = sqlx::query_scalar(WAITING_BOUNDED_SQL)
            .bind(m.tenant_id)
            .bind(limit.saturating_add(1))
            .fetch_one(&mut *tx)
            .await?;
        if waiting > limit {
            tx.rollback().await?;
            return Ok(Accepted::QueueFull { limit });
        }
    }

    insert_audit(&mut *tx, a.audit).await?;
    tx.commit().await?;
    Ok(Accepted::New(m.id))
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
    /// The name of the message template, when the message is one.
    pub template: Option<String>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub sent_at: Option<OffsetDateTime>,
    pub expires_at: OffsetDateTime,
}

pub async fn message_view(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    id: Uuid,
) -> sqlx::Result<Option<MessageView>> {
    sqlx::query_as(
        "SELECT m.id, m.status, m.recipient, m.pool, m.session_id, s.phone AS session_phone, \
                m.attempts, m.provider_message_id, m.last_error, m.idempotency_key, \
                m.template ->> 'name' AS template, \
                m.created_at, m.updated_at, m.sent_at, m.expires_at \
         FROM messages m LEFT JOIN sessions s ON s.id = m.session_id \
         WHERE m.tenant_id = $1 AND m.id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_optional(db)
    .await
}

// ---- messages: the dashboard's log ------------------------------------------------------------

/// Which of a tenant's messages to list. Every condition is optional.
#[derive(Debug, Clone, Default)]
pub struct MessageFilter {
    pub recipient: Option<String>,
    pub status: Option<String>,
    /// The session of the latest attempt.
    pub session_id: Option<Uuid>,
    /// Accepted at or after.
    pub since: Option<OffsetDateTime>,
    /// Accepted before.
    pub until: Option<OffsetDateTime>,
    pub idempotency_key: Option<String>,
    pub id: Option<Uuid>,
    /// Only messages older than this one (`created_at`, `id`), for paging.
    pub before: Option<(OffsetDateTime, Uuid)>,
}

/// A message in the log: as [`MessageView`], with the length and the first characters of its
/// text instead of the text.
#[derive(Debug, Clone, FromRow)]
pub struct MessageListRow {
    #[sqlx(flatten)]
    pub view: MessageView,
    /// Characters of the text (0 for a template).
    pub body_length: i32,
    pub body_prefix: String,
}

/// The statement of [`list_messages`]: `$1` the tenant, `$2`–`$8` the filters (`NULL`: any),
/// `$9` and `$11` the position of the previous page's last message, `$10` characters of the
/// text, `$12` the limit. Public so that a test can check its plan.
pub const LIST_MESSAGES_SQL: &str = "SELECT m.id, m.status, m.recipient, m.pool, m.session_id, \
            s.phone AS session_phone, m.attempts, m.provider_message_id, m.last_error, \
            m.idempotency_key, m.template ->> 'name' AS template, \
            m.created_at, m.updated_at, m.sent_at, m.expires_at, \
            char_length(m.body) AS body_length, left(m.body, $10) AS body_prefix \
     FROM messages m LEFT JOIN sessions s ON s.id = m.session_id \
     WHERE m.tenant_id = $1 \
       AND ($2::text IS NULL OR m.recipient = $2) \
       AND ($3::text IS NULL OR m.status = $3) \
       AND ($4::uuid IS NULL OR m.session_id = $4) \
       AND ($5::timestamptz IS NULL OR m.created_at >= $5) \
       AND ($6::timestamptz IS NULL OR m.created_at < $6) \
       AND ($7::text IS NULL OR m.idempotency_key = $7) \
       AND ($8::uuid IS NULL OR m.id = $8) \
       AND ($9::timestamptz IS NULL OR (m.created_at, m.id) < ($9, $11)) \
     ORDER BY m.created_at DESC, m.id DESC LIMIT $12";

/// The tenant's messages, newest first, in the order of `messages_tenant_created` (or, for one
/// recipient, `messages_tenant_recipient`), so that a page stops after `limit` rows.
pub async fn list_messages(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    filter: &MessageFilter,
    prefix_chars: i32,
    limit: i64,
) -> sqlx::Result<Vec<MessageListRow>> {
    let (before_at, before_id) = filter.before.unzip();
    sqlx::query_as(LIST_MESSAGES_SQL)
        .bind(tenant_id)
        .bind(filter.recipient.as_deref())
        .bind(filter.status.as_deref())
        .bind(filter.session_id)
        .bind(filter.since)
        .bind(filter.until)
        .bind(filter.idempotency_key.as_deref())
        .bind(filter.id)
        .bind(before_at)
        .bind(prefix_chars)
        .bind(before_id)
        .bind(limit)
        .fetch_all(db)
        .await
}

/// What a message's page shows beyond [`MessageView`]: what was asked for.
#[derive(Debug, Clone, FromRow)]
pub struct MessageRequestRow {
    pub body: String,
    pub template: Option<sqlx::types::Json<serde_json::Value>>,
    pub requested_session_id: Option<Uuid>,
    pub pinned: bool,
    pub next_attempt_at: OffsetDateTime,
    /// The prefix of the key that queued it; `None` for a test message from the dashboard.
    pub api_key_prefix: Option<String>,
    /// When the retention job cleared its text (`body` is then empty).
    pub redacted_at: Option<OffsetDateTime>,
}

pub async fn message_request(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    id: Uuid,
) -> sqlx::Result<Option<MessageRequestRow>> {
    sqlx::query_as(
        "SELECT m.body, m.template, m.requested_session_id, m.pinned, m.next_attempt_at, \
                k.prefix AS api_key_prefix, m.redacted_at \
         FROM messages m LEFT JOIN api_keys k ON k.id = m.api_key_id \
         WHERE m.tenant_id = $1 AND m.id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_optional(db)
    .await
}

/// One send of a message to a node, with the number it went through.
#[derive(Debug, Clone, FromRow)]
pub struct AttemptRow {
    pub session_id: Uuid,
    pub session_phone: Option<String>,
    pub started_at: OffsetDateTime,
    pub finished_at: OffsetDateTime,
    pub outcome: String,
    pub http_status: Option<i32>,
    pub detail: Option<String>,
}

/// The attempts of one of the tenant's messages, oldest first.
pub async fn message_attempts(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    message_id: Uuid,
) -> sqlx::Result<Vec<AttemptRow>> {
    sqlx::query_as(
        "SELECT a.session_id, s.phone AS session_phone, a.started_at, a.finished_at, a.outcome, \
                a.http_status, a.detail \
         FROM message_attempts a \
         JOIN messages m ON m.id = a.message_id AND m.tenant_id = $1 \
         LEFT JOIN sessions s ON s.id = a.session_id \
         WHERE a.message_id = $2 ORDER BY a.id",
    )
    .bind(tenant_id)
    .bind(message_id)
    .fetch_all(db)
    .await
}

// ---- messages: daily counts --------------------------------------------------------------------

/// The advisory lock of a recount, so that two instances do not recount at once.
pub const STATS_LOCK: i64 = 0x6d70_7374_6174_7331; // "mpstats1"

/// Recounts `message_stats_daily` for every UTC day from `from` on: the messages accepted on
/// each day, by their status now. Reads each tenant's messages through
/// `messages_tenant_created`, from `from` only. `None` when another instance is recounting.
pub async fn recount_message_stats(
    db: &PgPool,
    from: Date,
    now: OffsetDateTime,
) -> sqlx::Result<Option<u64>> {
    let mut tx = db.begin().await?;
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(STATS_LOCK)
        .fetch_one(&mut *tx)
        .await?;
    if !locked {
        return Ok(None);
    }
    let start = from.midnight().assume_utc();
    sqlx::query("DELETE FROM message_stats_daily WHERE day >= $1")
        .bind(from)
        .execute(&mut *tx)
        .await?;
    let written = sqlx::query(
        "INSERT INTO message_stats_daily (tenant_id, day, status, messages, updated_at) \
         SELECT t.id, c.day, c.status, c.n, $2 \
           FROM tenants t \
          CROSS JOIN LATERAL ( \
                SELECT (m.created_at AT TIME ZONE 'UTC')::date AS day, m.status, \
                       count(*) AS n \
                  FROM messages m \
                 WHERE m.tenant_id = t.id AND m.created_at >= $1 \
                 GROUP BY 1, 2) c",
    )
    .bind(start)
    .bind(now)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(Some(written))
}

/// The tenant's daily counts from `from` to `to` (both included): `(day, status, messages)`.
pub async fn daily_stats(
    db: &PgPool,
    tenant_id: Uuid,
    from: Date,
    to: Date,
) -> sqlx::Result<Vec<(Date, String, i64)>> {
    sqlx::query_as(
        "SELECT day, status, messages FROM message_stats_daily \
         WHERE tenant_id = $1 AND day BETWEEN $2 AND $3 ORDER BY day, status",
    )
    .bind(tenant_id)
    .bind(from)
    .bind(to)
    .fetch_all(db)
    .await
}

/// When the tenant's counts were last recounted, if they ever were.
pub async fn stats_updated_at(
    db: &PgPool,
    tenant_id: Uuid,
) -> sqlx::Result<Option<OffsetDateTime>> {
    sqlx::query_scalar("SELECT max(updated_at) FROM message_stats_daily WHERE tenant_id = $1")
        .bind(tenant_id)
        .fetch_one(db)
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
    /// The message template, when the message is one and not a text.
    pub template: Option<sqlx::types::Json<serde_json::Value>>,
    pub pool: String,
    pub requested_session_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub pinned: bool,
    pub attempts: i32,
    pub expires_at: OffsetDateTime,
    /// `sending` when the message was taken over from a worker whose lease expired.
    pub prev_status: String,
}

/// The statement of [`claim_messages`]: `$1` now, `$2` the lease's end, `$3` the batch size.
/// Public so that a test can check its plan.
pub const CLAIM_MESSAGES_SQL: &str = "WITH candidates AS ( \
             SELECT c.id, c.prev_status, c.next_attempt_at, \
                    row_number() OVER (PARTITION BY c.tenant_id \
                                       ORDER BY c.next_attempt_at, c.id) AS turn \
               FROM ( \
                    SELECT t.id AS tenant_id, q.id, q.prev_status, q.next_attempt_at \
                      FROM tenants t \
                     CROSS JOIN LATERAL ( \
                           SELECT m.id, m.status AS prev_status, m.next_attempt_at \
                             FROM messages m \
                            WHERE m.tenant_id = t.id AND m.status = 'queued' \
                              AND m.next_attempt_at <= $1 \
                            ORDER BY m.next_attempt_at, m.id \
                            LIMIT $3 \
                              FOR UPDATE OF m SKIP LOCKED) q \
                    UNION ALL \
                    SELECT t.id AS tenant_id, l.id, l.prev_status, l.next_attempt_at \
                      FROM tenants t \
                     CROSS JOIN LATERAL ( \
                           SELECT m.id, m.status AS prev_status, m.next_attempt_at \
                             FROM messages m \
                            WHERE m.tenant_id = t.id AND m.status = 'sending' \
                              AND m.locked_until < $1 \
                            ORDER BY m.locked_until, m.id \
                            LIMIT $3 \
                              FOR UPDATE OF m SKIP LOCKED) l) c), \
         due AS ( \
             SELECT id, prev_status FROM candidates \
              ORDER BY turn, next_attempt_at, id \
              LIMIT $3) \
         UPDATE messages m \
            SET status = 'sending', locked_until = $2, lease_id = gen_random_uuid(), \
                updated_at = $1 \
           FROM due WHERE m.id = due.id \
         RETURNING m.id, m.lease_id, m.tenant_id, m.recipient, m.body, m.template, m.pool, \
                   m.requested_session_id, m.session_id, m.pinned, m.attempts, m.expires_at, \
                   due.prev_status";

/// Claims up to `limit` due messages: queued and due, or held by an expired lease.
///
/// Tenants take turns: first every tenant's oldest due message, then every tenant's second
/// oldest, and so on until the batch is full. One tenant's backlog therefore never keeps
/// another tenant's messages out of a batch, and a single busy tenant still fills it.
///
/// Due messages and expired leases are read separately, each in the order of its own partial
/// index (`messages_tenant_due`, `messages_tenant_leased`), so a tenant's lookup stops after
/// `limit` rows however deep its backlog is.
pub async fn claim_messages(
    db: &PgPool,
    now: OffsetDateTime,
    lease_until: OffsetDateTime,
    limit: i64,
) -> sqlx::Result<Vec<Claimed>> {
    sqlx::query_as(CLAIM_MESSAGES_SQL)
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
    db: impl PgExecutor<'_>,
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

/// Gives a claimed message back unsent (shutdown): due at once, the pin kept, nothing else
/// changed.
pub async fn release(
    db: &PgPool,
    m: &Claimed,
    pinned: bool,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE messages SET status = 'queued', next_attempt_at = $4, pinned = $3, \
                             locked_until = NULL, lease_id = NULL, updated_at = $4 \
         WHERE id = $1 AND lease_id = $2",
    )
    .bind(m.id)
    .bind(m.lease_id)
    .bind(pinned)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// Ends the message as `failed` or `unknown`.
pub async fn finish(
    db: impl PgExecutor<'_>,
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
/// message's status is one of `from`. Returns `(tenant id, message id)` of each message moved.
pub async fn apply_receipt(
    tx: &mut Transaction<'_, Postgres>,
    node: &str,
    remote_session_id: &str,
    provider_message_id: &str,
    to: &str,
    from: &[&str],
    now: OffsetDateTime,
) -> sqlx::Result<Vec<(Uuid, Uuid)>> {
    let from: Vec<String> = from.iter().map(|s| (*s).to_owned()).collect();
    sqlx::query_as(
        "UPDATE messages m SET status = $4, updated_at = $6 \
           FROM sessions s \
          WHERE s.node = $1 AND s.remote_id = $2 AND m.session_id = s.id \
            AND m.provider_message_id = $3 AND m.status = ANY($5) \
         RETURNING m.tenant_id, m.id",
    )
    .bind(node)
    .bind(remote_session_id)
    .bind(provider_message_id)
    .bind(to)
    .bind(from)
    .bind(now)
    .fetch_all(&mut **tx)
    .await
}

// ---- sessions: msgproxy's webhook on the node --------------------------------------------------

/// A session whose webhook registration is to be looked at.
#[derive(Debug, Clone, FromRow)]
pub struct HookSession {
    pub id: Uuid,
    pub remote_id: String,
    pub tenant_id: Option<Uuid>,
    pub hook_id: Option<String>,
    pub hook_fingerprint: Option<String>,
}

/// Takes up to `limit` of the node's assigned sessions whose registration is due: never done,
/// done for another configuration (`fingerprint`), or last checked before `recheck_before`.
/// A claimed session is not due again before `retry_at`, which keeps a second instance from
/// registering the same session at the same time (the node would keep both webhooks).
pub async fn claim_hook_syncs(
    db: &PgPool,
    node: &str,
    now: OffsetDateTime,
    fingerprint: &str,
    recheck_before: OffsetDateTime,
    retry_at: OffsetDateTime,
    limit: i64,
) -> sqlx::Result<Vec<HookSession>> {
    sqlx::query_as(
        "WITH due AS ( \
             SELECT id FROM sessions \
              WHERE node = $1 AND tenant_id IS NOT NULL AND status <> 'gone' \
                AND (hook_next_at IS NULL OR hook_next_at <= $2) \
                AND (hook_fingerprint IS DISTINCT FROM $3 OR hook_checked_at IS NULL \
                     OR hook_checked_at <= $4) \
              ORDER BY hook_next_at NULLS FIRST, id \
              LIMIT $6 \
                FOR UPDATE SKIP LOCKED) \
         UPDATE sessions s SET hook_next_at = $5 \
           FROM due WHERE s.id = due.id \
         RETURNING s.id, s.remote_id, s.tenant_id, s.hook_id, s.hook_fingerprint",
    )
    .bind(node)
    .bind(now)
    .bind(fingerprint)
    .bind(recheck_before)
    .bind(retry_at)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// The registration is in order on the node.
pub async fn hook_synced(
    db: &PgPool,
    session_id: Uuid,
    hook_id: &str,
    fingerprint: &str,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE sessions SET hook_id = $2, hook_fingerprint = $3, hook_checked_at = $4, \
                             hook_next_at = NULL, hook_error = NULL WHERE id = $1",
    )
    .bind(session_id)
    .bind(hook_id)
    .bind(fingerprint)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// The registration could not be put in order; it is tried again after the claim's delay.
pub async fn hook_failed(db: &PgPool, session_id: Uuid, error: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE sessions SET hook_error = $2 WHERE id = $1")
        .bind(session_id)
        .bind(error)
        .execute(db)
        .await?;
    Ok(())
}

/// Takes up to `limit` of the node's sessions that are no longer assigned but still have
/// msgproxy's webhook on the node.
pub async fn claim_hook_removals(
    db: &PgPool,
    node: &str,
    now: OffsetDateTime,
    retry_at: OffsetDateTime,
    limit: i64,
) -> sqlx::Result<Vec<HookSession>> {
    sqlx::query_as(
        "WITH due AS ( \
             SELECT id FROM sessions \
              WHERE node = $1 AND tenant_id IS NULL AND hook_id IS NOT NULL \
                AND status <> 'gone' AND (hook_next_at IS NULL OR hook_next_at <= $2) \
              ORDER BY id LIMIT $4 FOR UPDATE SKIP LOCKED) \
         UPDATE sessions s SET hook_next_at = $3 \
           FROM due WHERE s.id = due.id \
         RETURNING s.id, s.remote_id, s.tenant_id, s.hook_id, s.hook_fingerprint",
    )
    .bind(node)
    .bind(now)
    .bind(retry_at)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// msgproxy's webhook is gone from the node (only while the session is still unassigned: it
/// may have been assigned again meanwhile, and then it is registered afresh).
pub async fn hook_removed(db: &PgPool, session_id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE sessions SET hook_id = NULL, hook_fingerprint = NULL, hook_checked_at = NULL, \
                             hook_next_at = NULL, hook_error = NULL WHERE id = $1",
    )
    .bind(session_id)
    .execute(db)
    .await?;
    Ok(())
}

// ---- inbound messages --------------------------------------------------------------------------

/// A session and the tenant that uses it.
#[derive(Debug, Clone, FromRow)]
pub struct SessionOwner {
    pub session_id: Uuid,
    pub tenant_id: Uuid,
    pub phone: Option<String>,
}

/// The tenant a node's session is assigned to, if it is assigned.
pub async fn session_owner(
    tx: &mut Transaction<'_, Postgres>,
    node: &str,
    remote_id: &str,
) -> sqlx::Result<Option<SessionOwner>> {
    sqlx::query_as(
        "SELECT id AS session_id, tenant_id, phone FROM sessions \
          WHERE node = $1 AND remote_id = $2 AND tenant_id IS NOT NULL",
    )
    .bind(node)
    .bind(remote_id)
    .fetch_optional(&mut **tx)
    .await
}

/// `true` the first time a message is seen on a session.
pub async fn first_inbound(
    tx: &mut Transaction<'_, Postgres>,
    session_id: Uuid,
    provider_message_id: &str,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "INSERT INTO inbound_seen (session_id, provider_message_id, received_at) \
         VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
    )
    .bind(session_id)
    .bind(provider_message_id)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        == 1)
}

pub async fn prune_inbound_seen(db: &PgPool, before: OffsetDateTime) -> sqlx::Result<u64> {
    Ok(
        sqlx::query("DELETE FROM inbound_seen WHERE received_at < $1")
            .bind(before)
            .execute(db)
            .await?
            .rows_affected(),
    )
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

/// Old duplicate-suppression rows. The window is at most a day.
pub async fn prune_recent_requests(db: &PgPool, before: OffsetDateTime) -> sqlx::Result<u64> {
    Ok(
        sqlx::query("DELETE FROM recent_requests WHERE created_at < $1")
            .bind(before)
            .execute(db)
            .await?
            .rows_affected(),
    )
}

// ---- usage ------------------------------------------------------------------------------------

/// Messages accepted in the UTC day and month given: `(day, month)`.
pub async fn usage_counts(
    db: &PgPool,
    tenant_id: Uuid,
    day: Date,
    month: Date,
) -> sqlx::Result<(i64, i64)> {
    sqlx::query_as(
        "SELECT COALESCE((SELECT messages FROM tenant_usage \
                           WHERE tenant_id = $1 AND period = 'day' AND period_start = $2), 0), \
                COALESCE((SELECT messages FROM tenant_usage \
                           WHERE tenant_id = $1 AND period = 'month' AND period_start = $3), 0)",
    )
    .bind(tenant_id)
    .bind(day)
    .bind(month)
    .fetch_one(db)
    .await
}

/// Messages of the tenant that are queued or being sent. One count per status, each on its
/// own partial index.
pub async fn waiting_count(db: &PgPool, tenant_id: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM messages WHERE tenant_id = $1 AND status = 'queued') \
              + (SELECT count(*) FROM messages WHERE tenant_id = $1 AND status = 'sending')",
    )
    .bind(tenant_id)
    .fetch_one(db)
    .await
}

// ---- nodes: circuit breaker -------------------------------------------------------------------

#[derive(Debug, Clone, FromRow)]
pub struct NodeRow {
    pub name: String,
    pub consecutive_failures: i32,
    pub failing_since: Option<OffsetDateTime>,
    pub circuit_opened_at: Option<OffsetDateTime>,
    pub circuit_open_until: Option<OffsetDateTime>,
    pub circuit_trips: i32,
    pub circuit_closed_at: Option<OffsetDateTime>,
    pub last_success_at: Option<OffsetDateTime>,
    pub last_failure_at: Option<OffsetDateTime>,
    pub last_error: Option<String>,
    pub enabled: bool,
    /// Defined in the database (`msgproxy node add`).
    pub managed: bool,
    pub max_sessions: Option<i32>,
    /// `openwa` or `meta-cloud`.
    pub provider: String,
}

macro_rules! node_columns {
    () => {
        "name, consecutive_failures, failing_since, circuit_opened_at, \
                            circuit_open_until, circuit_trips, circuit_closed_at, \
                            last_success_at, last_failure_at, last_error, enabled, managed, \
                            max_sessions, provider"
    };
}

/// Makes sure the node has a row, and that the row names the node's provider. (A node of the
/// configuration file is defined there; its row is its health record, and the provider is
/// kept on it for the queries that need it.)
pub async fn ensure_node(
    db: &PgPool,
    name: &str,
    provider: &str,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO nodes (name, provider, updated_at) VALUES ($1, $2, $3) \
         ON CONFLICT (name) DO UPDATE SET provider = EXCLUDED.provider \
          WHERE nodes.provider <> EXCLUDED.provider AND NOT nodes.managed",
    )
    .bind(name)
    .bind(provider)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// Takes the turn to read a node's sessions, for a node that may only be asked every so
/// often: `true` when nobody set out to read it since `not_since`. All instances share the
/// one reading.
pub async fn claim_node_poll(
    db: &PgPool,
    name: &str,
    now: OffsetDateTime,
    not_since: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE nodes SET poll_claimed_at = $2 \
          WHERE name = $1 AND (poll_claimed_at IS NULL OR poll_claimed_at <= $3)",
    )
    .bind(name)
    .bind(now)
    .bind(not_since)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

pub async fn node_row(db: &PgPool, name: &str) -> sqlx::Result<Option<NodeRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        node_columns!(),
        " FROM nodes WHERE name = $1"
    ))
    .bind(name)
    .fetch_optional(db)
    .await
}

pub async fn all_nodes(db: &PgPool) -> sqlx::Result<Vec<NodeRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        node_columns!(),
        " FROM nodes ORDER BY name"
    ))
    .fetch_all(db)
    .await
}

/// Counts a failure against the node (creating its row) and returns the row after it.
pub async fn count_node_failure(
    db: &PgPool,
    name: &str,
    error: &str,
    now: OffsetDateTime,
) -> sqlx::Result<NodeRow> {
    sqlx::query_as(concat!(
        "INSERT INTO nodes (name, consecutive_failures, failing_since, last_failure_at, \
                            last_error, updated_at) \
         VALUES ($1, 1, $2, $2, $3, $2) \
         ON CONFLICT (name) DO UPDATE SET \
             consecutive_failures = nodes.consecutive_failures + 1, \
             failing_since = COALESCE(nodes.failing_since, EXCLUDED.failing_since), \
             last_failure_at = EXCLUDED.last_failure_at, last_error = EXCLUDED.last_error, \
             updated_at = EXCLUDED.updated_at \
         RETURNING ",
        node_columns!()
    ))
    .bind(name)
    .bind(now)
    .bind(error)
    .fetch_one(db)
    .await
}

/// Opens a closed circuit once the node has `threshold` failures in a row. `false` when it was
/// already open (another failure got there first) or the node answered meanwhile.
pub async fn open_node_circuit(
    db: &PgPool,
    name: &str,
    now: OffsetDateTime,
    until: OffsetDateTime,
    trips: i32,
    threshold: i32,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE nodes SET circuit_opened_at = $2, circuit_open_until = $3, circuit_trips = $4, \
                          updated_at = $2 \
         WHERE name = $1 AND circuit_opened_at IS NULL AND consecutive_failures >= $5",
    )
    .bind(name)
    .bind(now)
    .bind(until)
    .bind(trips)
    .bind(threshold)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// Keeps an open circuit open after its probe failed. `false` when the open period had not
/// ended (this failure was not the probe) or another probe already extended it.
pub async fn reopen_node_circuit(
    db: &PgPool,
    name: &str,
    now: OffsetDateTime,
    until: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE nodes SET circuit_open_until = $3, circuit_trips = circuit_trips + 1, \
                          updated_at = $2 \
         WHERE name = $1 AND circuit_opened_at IS NOT NULL AND circuit_open_until <= $2",
    )
    .bind(name)
    .bind(now)
    .bind(until)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// A reading of the node that did not succeed may be tried again at `again_at`, before the
/// interval is over.
pub async fn retry_node_poll(
    db: &PgPool,
    name: &str,
    again_at: OffsetDateTime,
    interval: time::Duration,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE nodes SET poll_claimed_at = LEAST(poll_claimed_at, $2) WHERE name = $1")
        .bind(name)
        .bind(again_at - interval)
        .execute(db)
        .await?;
    Ok(())
}

/// What a node's row said just before a successful poll reset it.
#[derive(Debug, Clone, Copy, FromRow)]
pub struct NodeBefore {
    pub failing_since: Option<OffsetDateTime>,
    pub circuit_opened_at: Option<OffsetDateTime>,
    /// The instant of the good poll before this one.
    pub last_polled_at: Option<OffsetDateTime>,
}

/// The node answered a poll: clears its failures and closes its circuit. `polled_at` is the
/// instant the poll stamped on the sessions it listed (`last_seen_at`, `last_ready_at`). The
/// row must exist ([`ensure_node`]).
pub async fn node_poll_succeeded(
    db: impl PgExecutor<'_>,
    name: &str,
    polled_at: OffsetDateTime,
    now: OffsetDateTime,
) -> sqlx::Result<Option<NodeBefore>> {
    sqlx::query_as(
        "UPDATE nodes n SET consecutive_failures = 0, failing_since = NULL, \
                            circuit_closed_at = CASE WHEN old.circuit_opened_at IS NOT NULL \
                                                     THEN $3 ELSE n.circuit_closed_at END, \
                            circuit_opened_at = NULL, circuit_open_until = NULL, \
                            last_polled_at = GREATEST(n.last_polled_at, $2), \
                            last_success_at = $3, updated_at = $3 \
           FROM (SELECT name, failing_since, circuit_opened_at, last_polled_at FROM nodes \
                  WHERE name = $1 FOR UPDATE) old \
          WHERE n.name = old.name \
         RETURNING old.failing_since, old.circuit_opened_at, old.last_polled_at",
    )
    .bind(name)
    .bind(polled_at)
    .bind(now)
    .fetch_optional(db)
    .await
}

/// Operator reset: closes the circuit and forgets the failures. `false`: no such node.
pub async fn reset_node(
    db: impl PgExecutor<'_>,
    name: &str,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE nodes SET consecutive_failures = 0, failing_since = NULL, circuit_trips = 0, \
                          circuit_closed_at = CASE WHEN circuit_opened_at IS NOT NULL \
                                                   THEN $2 ELSE circuit_closed_at END, \
                          circuit_opened_at = NULL, circuit_open_until = NULL, updated_at = $2 \
         WHERE name = $1",
    )
    .bind(name)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

// ---- nodes: definitions -----------------------------------------------------------------------

/// What the registry needs of every node's row.
#[derive(Debug, Clone, FromRow)]
pub struct NodeDefinition {
    pub name: String,
    pub managed: bool,
    pub provider: String,
    pub base_url: Option<String>,
    pub api_key_sealed: Option<Vec<u8>>,
    pub webhook_secret_sealed: Option<Vec<u8>>,
    pub account_id: Option<String>,
    pub api_version: Option<String>,
    pub verify_token_sealed: Option<Vec<u8>>,
    pub timeout_secs: Option<i32>,
    pub max_sessions: Option<i32>,
    pub enabled: bool,
}

pub async fn node_definitions(db: &PgPool) -> sqlx::Result<Vec<NodeDefinition>> {
    sqlx::query_as(
        "SELECT name, managed, provider, base_url, api_key_sealed, webhook_secret_sealed, \
                account_id, api_version, verify_token_sealed, timeout_secs, max_sessions, enabled \
           FROM nodes ORDER BY name",
    )
    .fetch_all(db)
    .await
}

/// A node to define in the database. The secrets are already sealed.
pub struct ManagedNode<'a> {
    pub name: &'a str,
    /// `openwa` or `meta-cloud` ([`crate::config::Provider::as_str`]).
    pub provider: &'a str,
    pub base_url: &'a str,
    pub api_key_sealed: &'a [u8],
    pub webhook_secret_sealed: &'a [u8],
    /// meta-cloud only.
    pub account_id: Option<&'a str>,
    pub api_version: Option<&'a str>,
    pub verify_token_sealed: Option<&'a [u8]>,
    pub timeout_secs: i32,
    pub max_sessions: Option<i32>,
}

/// Defines a node in the database, or replaces its definition. Its health record (failures,
/// circuit) and its `enabled` flag are kept. Returns whether the node is new.
pub async fn put_managed_node(
    db: impl PgExecutor<'_>,
    node: &ManagedNode<'_>,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    // `xmax = 0` holds for a row this statement inserted, not for one it updated.
    sqlx::query_scalar(
        "INSERT INTO nodes (name, managed, base_url, api_key_sealed, webhook_secret_sealed, \
                            timeout_secs, max_sessions, updated_at, provider, account_id, \
                            api_version, verify_token_sealed) \
         VALUES ($1, true, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
         ON CONFLICT (name) DO UPDATE SET \
             managed = true, base_url = EXCLUDED.base_url, \
             api_key_sealed = EXCLUDED.api_key_sealed, \
             webhook_secret_sealed = EXCLUDED.webhook_secret_sealed, \
             timeout_secs = EXCLUDED.timeout_secs, max_sessions = EXCLUDED.max_sessions, \
             updated_at = EXCLUDED.updated_at, provider = EXCLUDED.provider, \
             account_id = EXCLUDED.account_id, api_version = EXCLUDED.api_version, \
             verify_token_sealed = EXCLUDED.verify_token_sealed \
         RETURNING (xmax = 0) AND true",
    )
    .bind(node.name)
    .bind(node.base_url)
    .bind(node.api_key_sealed)
    .bind(node.webhook_secret_sealed)
    .bind(node.timeout_secs)
    .bind(node.max_sessions)
    .bind(now)
    .bind(node.provider)
    .bind(node.account_id)
    .bind(node.api_version)
    .bind(node.verify_token_sealed)
    .fetch_one(db)
    .await
}

/// Removes a node defined in the database, with its health record. `false`: no such node (a
/// node of the configuration file is not one).
pub async fn remove_managed_node(db: impl PgExecutor<'_>, name: &str) -> sqlx::Result<bool> {
    Ok(sqlx::query("DELETE FROM nodes WHERE name = $1 AND managed")
        .bind(name)
        .execute(db)
        .await?
        .rows_affected()
        == 1)
}

/// Takes a node out of use, or back into it. Works for a node of the configuration file too
/// (its row is created if it was never polled).
pub async fn set_node_enabled(
    db: impl PgExecutor<'_>,
    name: &str,
    enabled: bool,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO nodes (name, enabled, updated_at) VALUES ($1, $2, $3) \
         ON CONFLICT (name) DO UPDATE SET enabled = EXCLUDED.enabled, \
                                          updated_at = EXCLUDED.updated_at",
    )
    .bind(name)
    .bind(enabled)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// Sessions per node that still exist on it: `(node, all, assigned to a tenant)`.
pub async fn node_session_counts(db: impl PgExecutor<'_>) -> sqlx::Result<Vec<(String, i64, i64)>> {
    sqlx::query_as(
        "SELECT node, count(*), count(tenant_id) FROM sessions \
          WHERE status <> 'gone' GROUP BY node ORDER BY node",
    )
    .fetch_all(db)
    .await
}

// ---- sessions: created by tenants -------------------------------------------------------------

/// Makes the tenant's session changes take turns for the rest of the transaction, so that two
/// requests cannot both pass the plan's limit. (`NO KEY`: inserts that reference the tenant,
/// such as messages, are not held up.) Returns the tenant's status (`None`: no such tenant):
/// a deletion (`deletion::request`) locks the tenant too, so a session recorded under this
/// lock is either seen by the deletion's release of the numbers or sees `deleting`.
pub async fn lock_tenant(conn: &mut PgConnection, tenant_id: Uuid) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT status FROM tenants WHERE id = $1 FOR NO KEY UPDATE")
        .bind(tenant_id)
        .fetch_optional(conn)
        .await
}

/// Makes placements on one node take turns for the rest of the transaction, so that two
/// tenants cannot both take its last free place. An advisory lock: nothing else waits for it.
pub async fn lock_node_placement(conn: &mut PgConnection, node: &str) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('msgproxy:place:' || $1, 0))")
        .bind(node)
        .execute(conn)
        .await?;
    Ok(())
}

/// Sessions the tenant holds: those assigned to it that still exist on their node, and those
/// being created for it right now.
pub async fn tenant_session_count(conn: &mut PgConnection, tenant_id: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM sessions WHERE tenant_id = $1 AND status <> 'gone') \
              + (SELECT count(*) FROM session_provisions \
                  WHERE tenant_id = $1 AND abandoned_at IS NULL)",
    )
    .bind(tenant_id)
    .fetch_one(conn)
    .await
}

/// Places taken on a node: the sessions it holds and those being created on it right now.
pub async fn node_load(conn: &mut PgConnection, node: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM sessions WHERE node = $1 AND status <> 'gone') \
              + (SELECT count(*) FROM session_provisions \
                  WHERE node = $1 AND abandoned_at IS NULL)",
    )
    .bind(node)
    .fetch_one(conn)
    .await
}

/// Creations in flight per node: `(node, count)`.
pub async fn node_provision_counts(db: impl PgExecutor<'_>) -> sqlx::Result<Vec<(String, i64)>> {
    sqlx::query_as(
        "SELECT node, count(*) FROM session_provisions \
          WHERE abandoned_at IS NULL GROUP BY node ORDER BY node",
    )
    .fetch_all(db)
    .await
}

/// A session being created on a node for a tenant.
#[derive(Debug, Clone, FromRow)]
pub struct Provision {
    /// The id the session was planned with; its name on the node is made from it.
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub node: String,
    pub pool: String,
    pub remote_name: String,
    pub created_at: OffsetDateTime,
    pub abandoned_at: Option<OffsetDateTime>,
}

/// Records that a session is about to be created on a node. Committed before the node is
/// asked: whatever happens to the request, the session can be found again by its name.
pub async fn insert_provision(conn: &mut PgConnection, p: &Provision) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO session_provisions (id, tenant_id, node, pool, remote_name, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(p.id)
    .bind(p.tenant_id)
    .bind(&p.node)
    .bind(&p.pool)
    .bind(&p.remote_name)
    .bind(p.created_at)
    .execute(conn)
    .await?;
    Ok(())
}

/// The creation is being finished: takes its record away. `false` when it was given up
/// meanwhile (`abandoned_at`): then the session must not be recorded, because the poller is
/// about to delete it on the node, or already has.
pub async fn take_provision(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<bool> {
    Ok(
        sqlx::query("DELETE FROM session_provisions WHERE id = $1 AND abandoned_at IS NULL")
            .bind(id)
            .execute(conn)
            .await?
            .rows_affected()
            == 1,
    )
}

/// Nothing was created on the node, or what was created is deleted again: forgets the record.
pub async fn drop_provision(db: impl PgExecutor<'_>, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM session_provisions WHERE id = $1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Nobody will finish this creation, and whether the node has the session is not known: the
/// poller looks for it there and deletes it.
pub async fn abandon_provision(
    db: impl PgExecutor<'_>,
    id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE session_provisions SET abandoned_at = COALESCE(abandoned_at, $2) WHERE id = $1",
    )
    .bind(id)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// Gives up the node's creations begun before `before` that nobody finished (their request was
/// cut off, or the instance stopped). Returns how many.
pub async fn abandon_stale_provisions(
    db: &PgPool,
    node: &str,
    before: OffsetDateTime,
    now: OffsetDateTime,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "UPDATE session_provisions SET abandoned_at = $3 \
          WHERE node = $1 AND abandoned_at IS NULL AND created_at < $2",
    )
    .bind(node)
    .bind(before)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected())
}

/// The node's creations that were given up, oldest first.
pub async fn abandoned_provisions(db: &PgPool, node: &str) -> sqlx::Result<Vec<Provision>> {
    sqlx::query_as(
        "SELECT id, tenant_id, node, pool, remote_name, created_at, abandoned_at \
           FROM session_provisions \
          WHERE node = $1 AND abandoned_at IS NOT NULL ORDER BY abandoned_at, id",
    )
    .bind(node)
    .fetch_all(db)
    .await
}

/// Records a session the tenant just created on a node and returns its id. A poll may have
/// listed the new session a moment earlier and made a row for it: that row is taken over
/// (nobody else can own a session that did not exist a moment ago), and its id is the one
/// returned. `None`: the row belongs to a tenant already, which cannot be.
pub async fn insert_self_service_session(
    conn: &mut PgConnection,
    id: Uuid,
    node: &str,
    remote: &RemoteSession,
    tenant_id: Uuid,
    pool: &str,
    now: OffsetDateTime,
) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar(
        "INSERT INTO sessions (id, node, remote_id, tenant_id, pool, name, phone, status, \
                               engine_loaded, self_service, last_seen_at, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, true, $10, $10, $10) \
         ON CONFLICT (node, remote_id) DO UPDATE SET \
             tenant_id = EXCLUDED.tenant_id, pool = EXCLUDED.pool, self_service = true, \
             last_seen_at = GREATEST(sessions.last_seen_at, EXCLUDED.last_seen_at), \
             updated_at = EXCLUDED.updated_at \
          WHERE sessions.tenant_id IS NULL \
         RETURNING id",
    )
    .bind(id)
    .bind(node)
    .bind(&remote.id)
    .bind(tenant_id)
    .bind(pool)
    .bind(remote.name.as_deref())
    .bind(remote.phone.as_deref())
    .bind(&remote.status)
    .bind(remote.engine_loaded)
    .bind(now)
    .fetch_optional(conn)
    .await
}

/// Takes a session the tenant created out of its hands. The row stays (messages refer to it,
/// and a message pinned to it must find it gone, not find nothing); it is marked `gone` and
/// belongs to nobody. With `delete_on_node`, the session still exists on its node and the
/// poller is asked to delete it there (`sessions_to_delete`). `false`: not such a session.
pub async fn retire_session(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    session_id: Uuid,
    now: OffsetDateTime,
    delete_on_node: bool,
) -> sqlx::Result<bool> {
    let retired = sqlx::query(
        "UPDATE sessions SET tenant_id = NULL, status = 'gone', engine_loaded = false, \
                             self_service = false, \
                             recovery_started_at = NULL, recovery_next_at = NULL, \
                             hook_id = NULL, hook_fingerprint = NULL, hook_checked_at = NULL, \
                             hook_next_at = NULL, hook_error = NULL, updated_at = $3, \
                             delete_requested_at = CASE WHEN $4 THEN $3 END \
         WHERE id = $2 AND tenant_id = $1 AND self_service",
    )
    .bind(tenant_id)
    .bind(session_id)
    .bind(now)
    .bind(delete_on_node)
    .execute(&mut *conn)
    .await?
    .rows_affected()
        == 1;
    if retired {
        sqlx::query("DELETE FROM contacts WHERE session_id = $1")
            .bind(session_id)
            .execute(conn)
            .await?;
    }
    Ok(retired)
}

/// Up to `limit` of the node's sessions that were given up here and still have to be deleted
/// on the node: `(id, remote id)`, the longest waiting first.
pub async fn sessions_to_delete(
    db: &PgPool,
    node: &str,
    limit: i64,
) -> sqlx::Result<Vec<(Uuid, String)>> {
    sqlx::query_as(
        "SELECT id, remote_id FROM sessions \
          WHERE node = $1 AND delete_requested_at IS NOT NULL \
          ORDER BY delete_requested_at, id LIMIT $2",
    )
    .bind(node)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// The session is deleted on its node (or was no longer there).
pub async fn session_deleted_on_node(
    db: &PgPool,
    session_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE sessions SET delete_requested_at = NULL, status = 'gone', engine_loaded = false, \
                             updated_at = $2 \
          WHERE id = $1 AND delete_requested_at IS NOT NULL",
    )
    .bind(session_id)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

// ---- sessions: recovery after a node outage ---------------------------------------------------

/// A session in recovery, or one whose recovery just ended.
#[derive(Debug, Clone, FromRow)]
pub struct RecoveringSession {
    pub id: Uuid,
    pub remote_id: String,
    pub tenant_id: Option<Uuid>,
    pub status: String,
    pub recovery_attempts: i32,
}

macro_rules! recovering_columns {
    () => {
        "id, remote_id, tenant_id, status, recovery_attempts"
    };
}

/// Starts recovery for the node's assigned, linked sessions that are down without an engine.
/// With `ready_since` (the instant of the node's last good poll before an outage), only those
/// that poll listed as ready: they were up when the outage began. Without it, every such
/// session that has attempts left.
pub async fn begin_recovery(
    db: impl PgExecutor<'_>,
    node: &str,
    now: OffsetDateTime,
    ready_since: Option<OffsetDateTime>,
) -> sqlx::Result<Vec<RecoveringSession>> {
    sqlx::query_as(concat!(
        "UPDATE sessions SET recovery_started_at = $2, recovery_attempts = 0, \
                             recovery_next_at = $2, updated_at = $2 \
         WHERE node = $1 AND tenant_id IS NOT NULL AND phone IS NOT NULL \
           AND status = 'disconnected' AND NOT engine_loaded \
           AND recovery_started_at IS NULL \
           AND (($3::timestamptz IS NOT NULL AND last_ready_at >= $3) \
             OR ($3::timestamptz IS NULL AND recovery_attempts = 0)) \
         RETURNING ",
        recovering_columns!()
    ))
    .bind(node)
    .bind(now)
    .bind(ready_since)
    .fetch_all(db)
    .await
}

/// Ends recovery for the node's sessions that are ready again.
pub async fn finish_recovered(
    db: &PgPool,
    node: &str,
    now: OffsetDateTime,
) -> sqlx::Result<Vec<RecoveringSession>> {
    sqlx::query_as(concat!(
        "UPDATE sessions SET recovery_started_at = NULL, recovery_next_at = NULL, \
                             recovery_attempts = 0, updated_at = $2 \
         WHERE node = $1 AND recovery_started_at IS NOT NULL \
           AND status = 'ready' AND engine_loaded \
         RETURNING ",
        recovering_columns!()
    ))
    .bind(node)
    .bind(now)
    .fetch_all(db)
    .await
}

/// Gives up on the node's sessions that a start request cannot help (they need a person: a QR
/// scan, an action on the phone), that were unassigned, or that used all their attempts and
/// are still down. The attempts are kept, so they are not picked up again until seen ready.
pub async fn abandon_recovery(
    db: &PgPool,
    node: &str,
    now: OffsetDateTime,
    max_attempts: i32,
) -> sqlx::Result<Vec<RecoveringSession>> {
    sqlx::query_as(concat!(
        "UPDATE sessions SET recovery_started_at = NULL, recovery_next_at = NULL, \
                             recovery_attempts = GREATEST(recovery_attempts, 1), updated_at = $2 \
         WHERE node = $1 AND recovery_started_at IS NOT NULL \
           AND (tenant_id IS NULL \
             OR status NOT IN ('disconnected', 'initializing', 'authenticating', 'ready') \
             OR (status = 'disconnected' AND NOT engine_loaded \
                 AND recovery_attempts >= $3 AND recovery_next_at <= $2)) \
         RETURNING ",
        recovering_columns!()
    ))
    .bind(node)
    .bind(now)
    .bind(max_attempts)
    .fetch_all(db)
    .await
}

/// Forgets used-up attempts of sessions that are ready again without msgproxy's help.
pub async fn reset_recovery_attempts(db: &PgPool, node: &str) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "UPDATE sessions SET recovery_attempts = 0 \
         WHERE node = $1 AND recovery_started_at IS NULL AND recovery_attempts > 0 \
           AND status = 'ready' AND engine_loaded",
    )
    .bind(node)
    .execute(db)
    .await?
    .rows_affected())
}

/// Takes up to `limit` of the node's sessions whose next start request is due, counting the
/// attempt and scheduling the following one (`base × 2^attempts`, at most an hour) before the
/// request is made, so two instances never start the same session twice.
pub async fn claim_recovery_starts(
    db: &PgPool,
    node: &str,
    now: OffsetDateTime,
    max_attempts: i32,
    retry_base_secs: f64,
    limit: i64,
) -> sqlx::Result<Vec<RecoveringSession>> {
    sqlx::query_as(
        "WITH due AS ( \
             SELECT id FROM sessions \
              WHERE node = $1 AND recovery_started_at IS NOT NULL \
                AND status = 'disconnected' AND NOT engine_loaded \
                AND recovery_attempts < $3 AND recovery_next_at <= $2 \
              ORDER BY recovery_next_at, id \
              LIMIT $5 \
                FOR UPDATE SKIP LOCKED) \
         UPDATE sessions s \
            SET recovery_next_at = $2 + make_interval(secs => LEAST( \
                    $4::float8 * power(2::float8, s.recovery_attempts), 3600::float8)), \
                recovery_attempts = s.recovery_attempts + 1, updated_at = $2 \
           FROM due WHERE s.id = due.id \
         RETURNING s.id, s.remote_id, s.tenant_id, s.status, s.recovery_attempts",
    )
    .bind(node)
    .bind(now)
    .bind(max_attempts)
    .bind(retry_base_secs)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Makes the messages waiting for these sessions (pinned to one, or asked to use one) due now.
pub async fn wake_messages_for_sessions(
    db: &PgPool,
    sessions: &[Uuid],
    now: OffsetDateTime,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "UPDATE messages SET next_attempt_at = $2, updated_at = $2 \
         WHERE status = 'queued' AND next_attempt_at > $2 \
           AND ((pinned AND session_id = ANY($1)) \
             OR (NOT pinned AND requested_session_id = ANY($1)))",
    )
    .bind(sessions)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected())
}

// ---- tenant webhooks: endpoint ----------------------------------------------------------------

#[derive(Debug, Clone, FromRow)]
pub struct EndpointRow {
    pub tenant_id: Uuid,
    pub url: String,
    pub events: Vec<String>,
    pub enabled: bool,
    pub consecutive_failures: i32,
    pub paused_until: Option<OffsetDateTime>,
    pub last_success_at: Option<OffsetDateTime>,
    pub last_failure_at: Option<OffsetDateTime>,
    pub last_error: Option<String>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

macro_rules! endpoint_columns {
    () => {
        "tenant_id, url, events, enabled, consecutive_failures, \
                                paused_until, last_success_at, last_failure_at, last_error, \
                                created_at, updated_at"
    };
}

pub async fn endpoint(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
) -> sqlx::Result<Option<EndpointRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        endpoint_columns!(),
        " FROM webhook_endpoints WHERE tenant_id = $1"
    ))
    .bind(tenant_id)
    .fetch_optional(db)
    .await
}

/// The tenant's endpoint, locked until the transaction ends. Take it before touching the
/// tenant's events, so that every writer locks in the order endpoint, then events.
pub async fn endpoint_for_update(
    conn: &mut PgConnection,
    tenant_id: Uuid,
) -> sqlx::Result<Option<EndpointRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        endpoint_columns!(),
        " FROM webhook_endpoints WHERE tenant_id = $1 FOR UPDATE"
    ))
    .bind(tenant_id)
    .fetch_optional(conn)
    .await
}

/// Creates the tenant's endpoint with `new_secret`, or updates it and keeps its secret.
/// A changed URL starts with a clean record. Disabling skips the events still waiting.
/// Returns the row and whether it was created.
pub async fn put_endpoint(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    url: &str,
    events: &[String],
    enabled: bool,
    new_secret: &str,
    now: OffsetDateTime,
) -> sqlx::Result<(EndpointRow, bool)> {
    let created: Option<EndpointRow> = sqlx::query_as(concat!(
        "INSERT INTO webhook_endpoints (tenant_id, url, secret, events, enabled, created_at, \
                                        updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $6) \
         ON CONFLICT (tenant_id) DO NOTHING RETURNING ",
        endpoint_columns!()
    ))
    .bind(tenant_id)
    .bind(url)
    .bind(new_secret)
    .bind(events)
    .bind(enabled)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(row) = created {
        return Ok((row, true));
    }
    let row: EndpointRow = sqlx::query_as(concat!(
        "UPDATE webhook_endpoints SET \
             consecutive_failures = CASE WHEN url = $2 THEN consecutive_failures ELSE 0 END, \
             paused_until = CASE WHEN url = $2 THEN paused_until END, \
             last_error = CASE WHEN url = $2 THEN last_error END, \
             url = $2, events = $3, enabled = $4, updated_at = $5 \
         WHERE tenant_id = $1 RETURNING ",
        endpoint_columns!()
    ))
    .bind(tenant_id)
    .bind(url)
    .bind(events)
    .bind(enabled)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    if !row.enabled {
        skip_waiting_events(&mut **tx, tenant_id, now).await?;
    }
    Ok((row, false))
}

/// Replaces the endpoint's signing secret. `false`: the tenant has no endpoint.
pub async fn rotate_endpoint_secret(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    secret: &str,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE webhook_endpoints SET secret = $2, updated_at = $3 WHERE tenant_id = $1",
    )
    .bind(tenant_id)
    .bind(secret)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// The endpoint's URL and signing secret, for a test request.
pub async fn endpoint_target(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
) -> sqlx::Result<Option<(String, String)>> {
    sqlx::query_as("SELECT url, secret FROM webhook_endpoints WHERE tenant_id = $1")
        .bind(tenant_id)
        .fetch_optional(db)
        .await
}

/// Removes the endpoint; the events still waiting are skipped (and kept). `false`: none.
pub async fn delete_endpoint(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    let deleted = sqlx::query("DELETE FROM webhook_endpoints WHERE tenant_id = $1")
        .bind(tenant_id)
        .execute(&mut **tx)
        .await?
        .rows_affected()
        == 1;
    if deleted {
        skip_waiting_events(&mut **tx, tenant_id, now).await?;
    }
    Ok(deleted)
}

/// Marks the tenant's undelivered events `skipped`. An event a worker is delivering right now
/// is included: the worker's result no longer applies (its lease is cleared).
async fn skip_waiting_events(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "UPDATE tenant_events SET status = 'skipped', locked_until = NULL, lease_id = NULL, \
                                  updated_at = $2 \
         WHERE tenant_id = $1 AND status IN ('pending', 'delivering')",
    )
    .bind(tenant_id)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected())
}

/// Ends the pause a failing endpoint is in (the tenant says it is fixed).
pub async fn unpause_endpoint(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE webhook_endpoints SET paused_until = NULL, updated_at = $2 \
         WHERE tenant_id = $1 AND paused_until IS NOT NULL",
    )
    .bind(tenant_id)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

// ---- tenant webhooks: events ------------------------------------------------------------------

/// Whether the tenant's endpoint takes events of this type (enabled or not).
pub async fn event_wanted(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    kind: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM webhook_endpoints \
                         WHERE tenant_id = $1 AND (cardinality(events) = 0 OR $2 = ANY (events)))",
    )
    .bind(tenant_id)
    .bind(kind)
    .fetch_one(conn)
    .await
}

pub struct NewEvent<'a> {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub kind: &'a str,
    pub message_id: Option<Uuid>,
    pub payload: &'a serde_json::Value,
    pub now: OffsetDateTime,
}

/// Writes an event to the outbox if the tenant's endpoint takes its type: `pending` when the
/// endpoint is enabled, `skipped` (kept for replay) when it is disabled.
pub async fn insert_event(conn: &mut PgConnection, e: &NewEvent<'_>) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "INSERT INTO tenant_events (id, tenant_id, type, message_id, payload, status, \
                                    next_attempt_at, created_at, updated_at) \
         SELECT $1, w.tenant_id, $3, $4, $5, \
                CASE WHEN w.enabled THEN 'pending' ELSE 'skipped' END, $6, $6, $6 \
           FROM webhook_endpoints w \
          WHERE w.tenant_id = $2 AND (cardinality(w.events) = 0 OR $3 = ANY (w.events))",
    )
    .bind(e.id)
    .bind(e.tenant_id)
    .bind(e.kind)
    .bind(e.message_id)
    .bind(sqlx::types::Json(e.payload))
    .bind(e.now)
    .execute(conn)
    .await?
    .rows_affected()
        == 1)
}

#[derive(Debug, Clone, FromRow)]
pub struct EventRow {
    pub id: Uuid,
    #[sqlx(rename = "type")]
    pub kind: String,
    pub status: String,
    pub message_id: Option<Uuid>,
    pub attempts: i32,
    pub replays: i32,
    pub next_attempt_at: OffsetDateTime,
    pub last_http_status: Option<i32>,
    pub last_error: Option<String>,
    pub delivered_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub payload: sqlx::types::Json<serde_json::Value>,
}

macro_rules! event_columns {
    () => {
        "id, type, status, message_id, attempts, replays, next_attempt_at, \
                             last_http_status, last_error, delivered_at, created_at, \
                             updated_at, payload"
    };
}

pub async fn event(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    id: Uuid,
) -> sqlx::Result<Option<EventRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        event_columns!(),
        " FROM tenant_events WHERE tenant_id = $1 AND id = $2"
    ))
    .bind(tenant_id)
    .bind(id)
    .fetch_optional(db)
    .await
}

#[derive(Debug, Clone, Default)]
pub struct EventFilter {
    pub status: Option<String>,
    pub kind: Option<String>,
    pub message_id: Option<Uuid>,
    /// Only events older than this one (`created_at`, `id`), for paging.
    pub before: Option<(OffsetDateTime, Uuid)>,
}

/// The tenant's events, newest first.
pub async fn list_events(
    db: &PgPool,
    tenant_id: Uuid,
    filter: &EventFilter,
    limit: i64,
) -> sqlx::Result<Vec<EventRow>> {
    let (before_at, before_id) = filter.before.unzip();
    sqlx::query_as(concat!(
        "SELECT ",
        event_columns!(),
        " FROM tenant_events \
         WHERE tenant_id = $1 \
           AND ($2::text IS NULL OR status = $2) \
           AND ($3::text IS NULL OR type = $3) \
           AND ($4::uuid IS NULL OR message_id = $4) \
           AND ($5::timestamptz IS NULL OR (created_at, id) < ($5, $6)) \
         ORDER BY created_at DESC, id DESC LIMIT $7"
    ))
    .bind(tenant_id)
    .bind(filter.status.as_deref())
    .bind(filter.kind.as_deref())
    .bind(filter.message_id)
    .bind(before_at)
    .bind(before_id)
    .bind(limit)
    .fetch_all(db)
    .await
}

#[derive(Debug, Clone, FromRow)]
pub struct DeliveryRow {
    pub attempt: i32,
    pub replay: i32,
    pub started_at: OffsetDateTime,
    pub finished_at: OffsetDateTime,
    pub success: bool,
    pub http_status: Option<i32>,
    pub error: Option<String>,
    pub response_excerpt: Option<String>,
}

/// The delivery log of an event, oldest first (the newest 100).
pub async fn event_deliveries(db: &PgPool, event_id: Uuid) -> sqlx::Result<Vec<DeliveryRow>> {
    sqlx::query_as(
        "SELECT attempt, replay, started_at, finished_at, success, http_status, error, \
                response_excerpt FROM ( \
             SELECT * FROM tenant_event_deliveries WHERE event_id = $1 \
              ORDER BY id DESC LIMIT 100) d \
         ORDER BY id",
    )
    .bind(event_id)
    .fetch_all(db)
    .await
}

/// One request to a tenant's endpoint, in the endpoint's delivery log.
#[derive(Debug, Clone, FromRow)]
pub struct LoggedDelivery {
    pub id: i64,
    pub event_id: Uuid,
    #[sqlx(rename = "type")]
    pub kind: String,
    pub message_id: Option<Uuid>,
    pub attempt: i32,
    pub replay: i32,
    pub started_at: OffsetDateTime,
    pub finished_at: OffsetDateTime,
    pub success: bool,
    pub http_status: Option<i32>,
    pub error: Option<String>,
    pub response_excerpt: Option<String>,
}

/// The requests made to the tenant's endpoint, newest first, before the delivery `before`.
pub async fn tenant_deliveries(
    db: &PgPool,
    tenant_id: Uuid,
    success: Option<bool>,
    before: Option<i64>,
    limit: i64,
) -> sqlx::Result<Vec<LoggedDelivery>> {
    sqlx::query_as(
        "SELECT d.id, d.event_id, e.type, e.message_id, d.attempt, d.replay, d.started_at, \
                d.finished_at, d.success, d.http_status, d.error, d.response_excerpt \
         FROM tenant_event_deliveries d JOIN tenant_events e ON e.id = d.event_id \
         WHERE d.tenant_id = $1 AND e.tenant_id = $1 \
           AND ($2::boolean IS NULL OR d.success = $2) \
           AND ($3::bigint IS NULL OR d.id < $3) \
         ORDER BY d.id DESC LIMIT $4",
    )
    .bind(tenant_id)
    .bind(success)
    .bind(before)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// What a provider's webhook says became of a message sent through one of its numbers.
#[derive(Debug, Clone, Copy)]
pub struct ProviderStatus<'a> {
    /// The session (number) the webhook is about ([`session_id`]).
    pub session_id: Uuid,
    /// The provider's id of the message.
    pub provider_message_id: &'a str,
    /// msgproxy's own id of the message, when the webhook carries it back (it was sent along
    /// as `biz_opaque_callback_data`).
    pub message_id: Option<Uuid>,
    /// `sent`, `delivered`, `read` or `failed`.
    pub status: &'a str,
    /// Why, for `failed`.
    pub error: Option<&'a str>,
}

/// msgproxy's id of a node's session, assigned or not.
pub async fn session_id(
    tx: &mut Transaction<'_, Postgres>,
    node: &str,
    remote_id: &str,
) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar("SELECT id FROM sessions WHERE node = $1 AND remote_id = $2")
        .bind(node)
        .bind(remote_id)
        .fetch_optional(&mut **tx)
        .await
}

/// [`apply_provider_status`]. `$1` the session, `$2` the provider's message id, `$3`
/// msgproxy's message id, `$4` the status, `$5` the error, `$6` now, `$7` the statuses the
/// message may come from. Each arm names the session, so each reads an index: the provider's
/// id through `messages_provider (session_id, provider_message_id)`, msgproxy's through the
/// primary key. (A plan test keeps it that way: `tests/limits.rs`.)
pub const APPLY_PROVIDER_STATUS_SQL: &str = "UPDATE messages m \
            SET status = $4, \
                provider_message_id = COALESCE(m.provider_message_id, $2), \
                sent_at = CASE WHEN $4 = 'failed' THEN m.sent_at ELSE COALESCE(m.sent_at, $6) END, \
                last_error = CASE WHEN $4 = 'failed' THEN $5 END, \
                locked_until = NULL, lease_id = NULL, updated_at = $6 \
          WHERE (m.session_id = $1 AND m.provider_message_id = $2 AND m.status = ANY($7)) \
             OR (m.id = $3 AND m.session_id = $1 AND m.provider_message_id IS NULL \
                 AND (m.status IN ('sending', 'unknown') \
                      OR (m.status = 'queued' AND m.pinned))) \
         RETURNING m.tenant_id, m.id";

/// Applies a status from a provider's webhook. Returns `(tenant, message)` of what moved.
///
/// A message is found in two ways:
///
/// - by the provider's id, once msgproxy has it. Then the status only moves the message
///   forward: `sent → delivered → read`, `failed` only from `sent`.
/// - by msgproxy's own id, while the provider's id is not known: the answer to the send never
///   arrived (the message is pinned, or ended `unknown`), or has not been recorded yet (it is
///   still `sending`). The webhook is then the answer: the message takes the status and the
///   provider's id. A worker that still holds the message loses its lease, so it records
///   nothing over this.
///
/// Either way the message must have gone through this very session.
pub async fn apply_provider_status(
    tx: &mut Transaction<'_, Postgres>,
    s: &ProviderStatus<'_>,
    now: OffsetDateTime,
) -> sqlx::Result<Vec<(Uuid, Uuid)>> {
    let from: &[&str] = match s.status {
        "delivered" | "failed" => &["sent"],
        "read" => &["sent", "delivered"],
        // `sent` is news only for a message whose send was never confirmed.
        _ => &[],
    };
    let from: Vec<String> = from.iter().map(|s| (*s).to_owned()).collect();
    sqlx::query_as(APPLY_PROVIDER_STATUS_SQL)
        .bind(s.session_id)
        .bind(s.provider_message_id)
        .bind(s.message_id)
        .bind(s.status)
        .bind(s.error)
        .bind(now)
        .bind(from)
        .fetch_all(&mut **tx)
        .await
}

/// An event held by one delivery worker, with where and how to send it.
#[derive(Debug, Clone, FromRow)]
pub struct ClaimedEvent {
    pub id: Uuid,
    pub lease_id: Uuid,
    pub tenant_id: Uuid,
    #[sqlx(rename = "type")]
    pub kind: String,
    pub payload: sqlx::types::Json<serde_json::Value>,
    /// This delivery's number since the event was created or last replayed (1-based).
    pub attempts: i32,
    pub replays: i32,
    pub url: String,
    pub secret: String,
}

/// The statement of [`claim_events`]: `$1` now, `$2` the lease's end, `$3` the batch size,
/// `$4` the most for one tenant. Public so that a test can check its plan.
pub const CLAIM_EVENTS_SQL: &str = "WITH open AS ( \
             SELECT tenant_id FROM webhook_endpoints \
              WHERE enabled AND (paused_until IS NULL OR paused_until <= $1)), \
         candidates AS ( \
             SELECT c.id, c.next_attempt_at, \
                    row_number() OVER (PARTITION BY c.tenant_id \
                                       ORDER BY c.next_attempt_at, c.id) AS turn \
               FROM ( \
                    SELECT w.tenant_id, p.id, p.next_attempt_at \
                      FROM open w \
                     CROSS JOIN LATERAL ( \
                           SELECT e.id, e.next_attempt_at \
                             FROM tenant_events e \
                            WHERE e.tenant_id = w.tenant_id AND e.status = 'pending' \
                              AND e.next_attempt_at <= $1 \
                            ORDER BY e.next_attempt_at, e.id \
                            LIMIT $4 \
                              FOR UPDATE OF e SKIP LOCKED) p \
                    UNION ALL \
                    SELECT w.tenant_id, d.id, d.next_attempt_at \
                      FROM open w \
                     CROSS JOIN LATERAL ( \
                           SELECT e.id, e.next_attempt_at \
                             FROM tenant_events e \
                            WHERE e.tenant_id = w.tenant_id AND e.status = 'delivering' \
                              AND e.locked_until < $1 \
                            ORDER BY e.locked_until, e.id \
                            LIMIT $4 \
                              FOR UPDATE OF e SKIP LOCKED) d) c), \
         due AS ( \
             SELECT id FROM candidates \
              WHERE turn <= $4 \
              ORDER BY turn, next_attempt_at, id LIMIT $3) \
         UPDATE tenant_events e \
            SET status = 'delivering', locked_until = $2, lease_id = gen_random_uuid(), \
                attempts = e.attempts + 1, updated_at = $1 \
           FROM due, webhook_endpoints w \
          WHERE e.id = due.id AND w.tenant_id = e.tenant_id \
         RETURNING e.id, e.lease_id, e.tenant_id, e.type, e.payload, e.attempts, e.replays, \
                   w.url, w.secret";

/// Claims up to `limit` due events of enabled endpoints that are not paused, at most
/// `per_tenant` for one tenant, tenants taking turns as in [`claim_messages`] (and, as there,
/// due events and expired leases each read in the order of their own partial index).
pub async fn claim_events(
    db: &PgPool,
    now: OffsetDateTime,
    lease_until: OffsetDateTime,
    limit: i64,
    per_tenant: i64,
) -> sqlx::Result<Vec<ClaimedEvent>> {
    sqlx::query_as(CLAIM_EVENTS_SQL)
        .bind(now)
        .bind(lease_until)
        .bind(limit)
        .bind(per_tenant)
        .fetch_all(db)
        .await
}

/// What becomes of an event after a delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterDelivery {
    Delivered,
    RetryAt(OffsetDateTime),
    Failed,
}

pub struct DeliveryOutcome<'a> {
    pub started_at: OffsetDateTime,
    pub finished_at: OffsetDateTime,
    pub http_status: Option<i32>,
    pub error: Option<&'a str>,
    /// The first bytes of the endpoint's answer.
    pub response_excerpt: Option<&'a str>,
    pub after: AfterDelivery,
    /// How long a failure pauses the endpoint: `base × 2^failures`, at most `max`, in seconds.
    pub pause_base_secs: f64,
    pub pause_max_secs: f64,
}

/// Records a delivery: the log row, the event's new state (only while this worker still holds
/// it) and the endpoint's health. `false` when the lease was lost.
pub async fn complete_delivery(
    db: &PgPool,
    e: &ClaimedEvent,
    o: &DeliveryOutcome<'_>,
) -> sqlx::Result<bool> {
    let success = o.after == AfterDelivery::Delivered;
    let (status, next) = match o.after {
        AfterDelivery::Delivered => ("delivered", None),
        AfterDelivery::RetryAt(at) => ("pending", Some(at)),
        AfterDelivery::Failed => ("failed", None),
    };
    let mut tx = db.begin().await?;
    // Locks are taken endpoint first, then event: the same order as disabling or removing an
    // endpoint (which then skips its events) and as a replay, so they cannot deadlock.
    if success {
        sqlx::query(
            "UPDATE webhook_endpoints SET consecutive_failures = 0, paused_until = NULL, \
                                          last_success_at = $2, last_error = NULL \
             WHERE tenant_id = $1 AND url = $3",
        )
        .bind(e.tenant_id)
        .bind(o.finished_at)
        .bind(&e.url)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "UPDATE webhook_endpoints SET \
                 paused_until = $2 + make_interval(secs => LEAST( \
                     $4::float8 * power(2::float8, LEAST(consecutive_failures, 20)), \
                     $5::float8)), \
                 consecutive_failures = consecutive_failures + 1, \
                 last_failure_at = $2, last_error = $3 \
             WHERE tenant_id = $1 AND url = $6",
        )
        .bind(e.tenant_id)
        .bind(o.finished_at)
        .bind(o.error)
        .bind(o.pause_base_secs)
        .bind(o.pause_max_secs)
        .bind(&e.url)
        .execute(&mut *tx)
        .await?;
    }
    let applied = sqlx::query(
        "UPDATE tenant_events SET status = $3, next_attempt_at = COALESCE($4, next_attempt_at), \
                                  last_http_status = $5, last_error = $6, \
                                  delivered_at = CASE WHEN $3 = 'delivered' THEN $7 \
                                                      ELSE delivered_at END, \
                                  locked_until = NULL, lease_id = NULL, updated_at = $7 \
         WHERE id = $1 AND lease_id = $2",
    )
    .bind(e.id)
    .bind(e.lease_id)
    .bind(status)
    .bind(next)
    .bind(o.http_status)
    .bind(o.error)
    .bind(o.finished_at)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    sqlx::query(
        "INSERT INTO tenant_event_deliveries (event_id, attempt, replay, started_at, \
                                              finished_at, success, http_status, error, \
                                              tenant_id, response_excerpt) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(e.id)
    .bind(e.attempts)
    .bind(e.replays)
    .bind(o.started_at)
    .bind(o.finished_at)
    .bind(success)
    .bind(o.http_status)
    .bind(o.error)
    .bind(e.tenant_id)
    .bind(o.response_excerpt)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(applied)
}

/// Gives a claimed event back undelivered (shutdown): due at once, the attempt not counted.
pub async fn release_event(
    db: &PgPool,
    e: &ClaimedEvent,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE tenant_events SET status = 'pending', attempts = GREATEST(attempts - 1, 0), \
                                  next_attempt_at = $3, locked_until = NULL, lease_id = NULL, \
                                  updated_at = $3 \
         WHERE id = $1 AND lease_id = $2",
    )
    .bind(e.id)
    .bind(e.lease_id)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// Schedules one event for delivery again, with a fresh set of attempts. Works on any event no
/// worker is delivering at this moment; `None` when there is no such event.
pub async fn replay_event(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<Option<EventRow>> {
    sqlx::query_as(concat!(
        "UPDATE tenant_events SET status = 'pending', attempts = 0, replays = replays + 1, \
                                  next_attempt_at = $3, locked_until = NULL, lease_id = NULL, \
                                  updated_at = $3 \
         WHERE tenant_id = $1 AND id = $2 \
           AND (status <> 'delivering' OR locked_until < $3) \
         RETURNING ",
        event_columns!()
    ))
    .bind(tenant_id)
    .bind(id)
    .bind(now)
    .fetch_optional(conn)
    .await
}

#[derive(Debug, Clone)]
pub struct ReplayFilter {
    /// Statuses to replay, from `failed`, `skipped`, `delivered`, `pending`.
    pub statuses: Vec<String>,
    pub kind: Option<String>,
    pub message_id: Option<Uuid>,
    pub since: Option<OffsetDateTime>,
    pub until: Option<OffsetDateTime>,
    /// Only events after this one (`created_at`, `id`): where an earlier call stopped.
    pub after: Option<(OffsetDateTime, Uuid)>,
}

/// What a bulk replay did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Replayed {
    pub count: u64,
    /// The last event scheduled, when more events match after it: the next call's `after`.
    pub next_after: Option<Uuid>,
}

/// Schedules the matching events for delivery again, oldest first, at most `limit`.
///
/// Paging goes by position (`after`), never by status: a replayed event may be delivered and
/// match the same statuses again before the next call, and must not be picked a second time.
pub async fn replay_events(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    filter: &ReplayFilter,
    limit: i64,
    now: OffsetDateTime,
) -> sqlx::Result<Replayed> {
    macro_rules! replay_match {
        () => {
            "tenant_id = $1 AND status = ANY($2) \
             AND ($3::text IS NULL OR type = $3) \
             AND ($4::uuid IS NULL OR message_id = $4) \
             AND ($5::timestamptz IS NULL OR created_at >= $5) \
             AND ($6::timestamptz IS NULL OR created_at <= $6) \
             AND ($7::timestamptz IS NULL OR (created_at, id) > ($7, $8))"
        };
    }
    let (after_at, after_id) = filter.after.unzip();
    let scheduled: Vec<(OffsetDateTime, Uuid)> = sqlx::query_as(concat!(
        "WITH picked AS ( \
             SELECT id FROM tenant_events WHERE ",
        replay_match!(),
        " \
              ORDER BY created_at, id LIMIT $10 FOR UPDATE SKIP LOCKED) \
         UPDATE tenant_events e \
            SET status = 'pending', attempts = 0, replays = e.replays + 1, \
                next_attempt_at = $9, locked_until = NULL, lease_id = NULL, updated_at = $9 \
           FROM picked WHERE e.id = picked.id \
         RETURNING e.created_at, e.id"
    ))
    .bind(tenant_id)
    .bind(&filter.statuses)
    .bind(filter.kind.as_deref())
    .bind(filter.message_id)
    .bind(filter.since)
    .bind(filter.until)
    .bind(after_at)
    .bind(after_id)
    .bind(now)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    let count = scheduled.len() as u64;
    let Some((last_at, last_id)) = scheduled.into_iter().max() else {
        return Ok(Replayed {
            count: 0,
            next_after: None,
        });
    };
    let more: bool = sqlx::query_scalar(concat!(
        "SELECT EXISTS (SELECT 1 FROM tenant_events WHERE ",
        replay_match!(),
        ")"
    ))
    .bind(tenant_id)
    .bind(&filter.statuses)
    .bind(filter.kind.as_deref())
    .bind(filter.message_id)
    .bind(filter.since)
    .bind(filter.until)
    .bind(last_at)
    .bind(last_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Replayed {
        count,
        next_after: more.then_some(last_id),
    })
}

/// Deletes finished events (and, by cascade, their delivery log) created before `before`,
/// `limit` at a time.
pub async fn prune_events(db: &PgPool, before: OffsetDateTime, limit: i64) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "DELETE FROM tenant_events WHERE id IN ( \
             SELECT id FROM tenant_events \
              WHERE created_at < $1 AND status IN ('delivered', 'failed', 'skipped') \
              LIMIT $2)",
    )
    .bind(before)
    .bind(limit)
    .execute(db)
    .await?
    .rows_affected())
}

// ---- accounts: users and logins ---------------------------------------------------------------

/// Whether an error is a unique violation (SQLSTATE 23505) of the named constraint or index.
pub fn is_unique_violation(e: &sqlx::Error, constraint: &str) -> bool {
    matches!(e, sqlx::Error::Database(d)
        if d.code().as_deref() == Some("23505") && d.constraint() == Some(constraint))
}

#[derive(Debug, Clone, FromRow)]
pub struct UserRow {
    pub id: Uuid,
    pub email: String,
    pub email_verified_at: Option<OffsetDateTime>,
    pub password_hash: String,
    pub name: String,
    pub failed_logins: i32,
    pub locked_until: Option<OffsetDateTime>,
    pub disabled_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub totp_secret_sealed: Option<Vec<u8>>,
    pub totp_enabled_at: Option<OffsetDateTime>,
    pub totp_pending_sealed: Option<Vec<u8>>,
    pub totp_last_step: Option<i64>,
    /// Set: the user is an operator and may log in to the Console (with two-factor login on).
    pub operator_since: Option<OffsetDateTime>,
}

macro_rules! user_columns {
    () => {
        "id, email, email_verified_at, password_hash, name, failed_logins, locked_until, \
         disabled_at, created_at, totp_secret_sealed, totp_enabled_at, totp_pending_sealed, \
         totp_last_step, operator_since"
    };
}

/// Creates a user. `None` when the address already has an account.
pub async fn insert_user(
    db: impl PgExecutor<'_>,
    email: &str,
    password_hash: &str,
    name: &str,
    now: OffsetDateTime,
) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar(
        "INSERT INTO users (id, email, password_hash, name, created_at, password_changed_at) \
         VALUES ($1, $2, $3, $4, $5, $5) ON CONFLICT (email) DO NOTHING RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(email)
    .bind(password_hash)
    .bind(name)
    .bind(now)
    .fetch_optional(db)
    .await
}

pub async fn user_by_email(db: impl PgExecutor<'_>, email: &str) -> sqlx::Result<Option<UserRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        user_columns!(),
        " FROM users WHERE email = $1"
    ))
    .bind(email)
    .fetch_optional(db)
    .await
}

pub async fn user_by_id(db: impl PgExecutor<'_>, id: Uuid) -> sqlx::Result<Option<UserRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        user_columns!(),
        " FROM users WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(db)
    .await
}

/// Records a failed login. From the `lock_after`-th failure in a row on, every further one
/// refuses logins for `lock_for`. Returns the failures in a row.
pub async fn record_failed_login(
    db: impl PgExecutor<'_>,
    user_id: Uuid,
    lock_after: i32,
    locked_until: OffsetDateTime,
) -> sqlx::Result<i32> {
    sqlx::query_scalar(
        "UPDATE users SET failed_logins = failed_logins + 1, \
             locked_until = CASE WHEN failed_logins + 1 >= $2 THEN $3 ELSE locked_until END \
         WHERE id = $1 RETURNING failed_logins",
    )
    .bind(user_id)
    .bind(lock_after)
    .bind(locked_until)
    .fetch_one(db)
    .await
}

pub async fn reset_failed_logins(db: impl PgExecutor<'_>, user_id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE users SET failed_logins = 0, locked_until = NULL \
         WHERE id = $1 AND (failed_logins <> 0 OR locked_until IS NOT NULL)",
    )
    .bind(user_id)
    .execute(db)
    .await?;
    Ok(())
}

/// Sets a new password. A successful reset also clears the lock of failed logins.
pub async fn set_password(
    db: impl PgExecutor<'_>,
    user_id: Uuid,
    password_hash: &str,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE users SET password_hash = $2, password_changed_at = $3, failed_logins = 0, \
             locked_until = NULL \
         WHERE id = $1",
    )
    .bind(user_id)
    .bind(password_hash)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// Marks the address verified, if it is still `email`. `false` when it is not (it changed).
pub async fn verify_user_email(
    db: impl PgExecutor<'_>,
    user_id: Uuid,
    email: &str,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE users SET email_verified_at = COALESCE(email_verified_at, $3) \
         WHERE id = $1 AND email = $2",
    )
    .bind(user_id)
    .bind(email)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

pub async fn set_user_name(db: impl PgExecutor<'_>, user_id: Uuid, name: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE users SET name = $2 WHERE id = $1")
        .bind(user_id)
        .bind(name)
        .execute(db)
        .await?;
    Ok(())
}

pub struct NewUserSession<'a> {
    /// A login to the Console rather than the App.
    pub console: bool,
    pub user_id: Uuid,
    pub token_hash: &'a [u8],
    pub csrf_token: &'a str,
    pub expires_at: OffsetDateTime,
    pub ip: Option<&'a str>,
    pub user_agent: Option<&'a str>,
}

pub async fn insert_user_session(
    db: impl PgExecutor<'_>,
    s: &NewUserSession<'_>,
    now: OffsetDateTime,
) -> sqlx::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO user_sessions \
             (id, user_id, token_hash, csrf_token, created_at, last_seen_at, expires_at, ip, \
              user_agent, console) \
         VALUES ($1, $2, $3, $4, $5, $5, $6, $7, $8, $9)",
    )
    .bind(id)
    .bind(s.user_id)
    .bind(s.token_hash)
    .bind(s.csrf_token)
    .bind(now)
    .bind(s.expires_at)
    .bind(s.ip)
    .bind(s.user_agent)
    .bind(s.console)
    .execute(db)
    .await?;
    Ok(id)
}

/// A login that is still good, with its person.
#[derive(Debug, Clone, FromRow)]
pub struct SessionAuthRow {
    pub session_id: Uuid,
    pub csrf_token: String,
    pub last_seen_at: OffsetDateTime,
    pub user_id: Uuid,
    pub email: String,
    pub name: String,
    pub email_verified_at: Option<OffsetDateTime>,
    pub totp_enabled_at: Option<OffsetDateTime>,
    pub operator_since: Option<OffsetDateTime>,
}

/// The login of a cookie: not expired, its person not disabled, and of the kind asked for (a
/// Console login, or an App login).
pub async fn authenticate_user_session(
    db: &PgPool,
    token_hash: &[u8],
    now: OffsetDateTime,
    console: bool,
) -> sqlx::Result<Option<SessionAuthRow>> {
    sqlx::query_as(
        "SELECT s.id AS session_id, s.csrf_token, s.last_seen_at, u.id AS user_id, u.email, \
                u.name, u.email_verified_at, u.totp_enabled_at, u.operator_since \
         FROM user_sessions s JOIN users u ON u.id = s.user_id \
         WHERE s.token_hash = $1 AND s.expires_at > $2 AND u.disabled_at IS NULL \
           AND s.console = $3",
    )
    .bind(token_hash)
    .bind(now)
    .bind(console)
    .fetch_optional(db)
    .await
}

/// Makes a user an operator (`since`), or not (`None`). `false`: no such user.
pub async fn set_operator(
    db: impl PgExecutor<'_>,
    user_id: Uuid,
    since: Option<OffsetDateTime>,
) -> sqlx::Result<bool> {
    Ok(
        sqlx::query("UPDATE users SET operator_since = $2 WHERE id = $1")
            .bind(user_id)
            .bind(since)
            .execute(db)
            .await?
            .rows_affected()
            == 1,
    )
}

/// Disables a user (`at`) or enables them again (`None`). `false`: no such user.
pub async fn set_user_disabled(
    db: impl PgExecutor<'_>,
    user_id: Uuid,
    at: Option<OffsetDateTime>,
) -> sqlx::Result<bool> {
    Ok(
        sqlx::query("UPDATE users SET disabled_at = $2 WHERE id = $1")
            .bind(user_id)
            .bind(at)
            .execute(db)
            .await?
            .rows_affected()
            == 1,
    )
}

/// A user as the CLI and the Console list them.
#[derive(Debug, Clone, FromRow)]
pub struct UserListRow {
    pub id: Uuid,
    pub email: String,
    pub name: String,
    pub email_verified_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub disabled_at: Option<OffsetDateTime>,
    pub operator_since: Option<OffsetDateTime>,
    pub totp_enabled_at: Option<OffsetDateTime>,
    pub workspaces: i64,
    /// The last use of any of their logins.
    pub last_seen_at: Option<OffsetDateTime>,
}

/// Every user, or only the operators, by e-mail address.
pub async fn list_users(db: &PgPool, operators_only: bool) -> sqlx::Result<Vec<UserListRow>> {
    sqlx::query_as(
        "SELECT u.id, u.email, u.name, u.email_verified_at, u.created_at, u.disabled_at, \
                u.operator_since, u.totp_enabled_at, \
                (SELECT count(*) FROM memberships m WHERE m.user_id = u.id) AS workspaces, \
                (SELECT max(s.last_seen_at) FROM user_sessions s WHERE s.user_id = u.id) \
                    AS last_seen_at \
         FROM users u WHERE NOT $1 OR u.operator_since IS NOT NULL ORDER BY u.email",
    )
    .bind(operators_only)
    .fetch_all(db)
    .await
}

pub async fn touch_user_session(
    db: impl PgExecutor<'_>,
    session_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE user_sessions SET last_seen_at = $2 WHERE id = $1")
        .bind(session_id)
        .bind(now)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn delete_user_session(db: impl PgExecutor<'_>, session_id: Uuid) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM user_sessions WHERE id = $1")
        .bind(session_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Ends every Console login of a user. Returns how many ended.
pub async fn delete_console_sessions(db: impl PgExecutor<'_>, user_id: Uuid) -> sqlx::Result<u64> {
    Ok(
        sqlx::query("DELETE FROM user_sessions WHERE user_id = $1 AND console")
            .bind(user_id)
            .execute(db)
            .await?
            .rows_affected(),
    )
}

/// Ends every login of a user except `keep`. Returns how many ended.
pub async fn delete_user_sessions(
    db: impl PgExecutor<'_>,
    user_id: Uuid,
    keep: Option<Uuid>,
) -> sqlx::Result<u64> {
    Ok(
        sqlx::query("DELETE FROM user_sessions WHERE user_id = $1 AND id IS DISTINCT FROM $2")
            .bind(user_id)
            .bind(keep)
            .execute(db)
            .await?
            .rows_affected(),
    )
}

// ---- accounts: two-factor login ---------------------------------------------------------------

/// Keeps a secret being set up, replacing one that was not confirmed.
pub async fn set_totp_pending(
    db: impl PgExecutor<'_>,
    user_id: Uuid,
    sealed: &[u8],
) -> sqlx::Result<()> {
    sqlx::query("UPDATE users SET totp_pending_sealed = $2 WHERE id = $1")
        .bind(user_id)
        .bind(sealed)
        .execute(db)
        .await?;
    Ok(())
}

/// Turns the pending secret on, with `step` as the last step used. `false` when there was
/// none pending any more (another request confirmed or replaced it).
pub async fn enable_totp(
    db: impl PgExecutor<'_>,
    user_id: Uuid,
    pending: &[u8],
    step: i64,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE users SET totp_secret_sealed = totp_pending_sealed, totp_pending_sealed = NULL, \
             totp_enabled_at = $4, totp_last_step = $3 \
         WHERE id = $1 AND totp_pending_sealed = $2 AND totp_enabled_at IS NULL",
    )
    .bind(user_id)
    .bind(pending)
    .bind(step)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// Turns the second factor off and forgets its secret and recovery codes.
pub async fn disable_totp(db: &mut PgConnection, user_id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE users SET totp_secret_sealed = NULL, totp_enabled_at = NULL, \
             totp_pending_sealed = NULL, totp_last_step = NULL \
         WHERE id = $1",
    )
    .bind(user_id)
    .execute(&mut *db)
    .await?;
    sqlx::query("DELETE FROM recovery_codes WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *db)
        .await?;
    Ok(())
}

/// Takes `step` as used, if no later or equal step was. `false`: the code was already used
/// (by this request's twin, perhaps, on another instance).
pub async fn claim_totp_step(
    db: impl PgExecutor<'_>,
    user_id: Uuid,
    step: i64,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE users SET totp_last_step = $2 \
         WHERE id = $1 AND totp_enabled_at IS NOT NULL \
           AND (totp_last_step IS NULL OR totp_last_step < $2)",
    )
    .bind(user_id)
    .bind(step)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// Replaces the user's recovery codes with these.
pub async fn replace_recovery_codes(
    db: &mut PgConnection,
    user_id: Uuid,
    hashes: &[Vec<u8>],
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM recovery_codes WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *db)
        .await?;
    for hash in hashes {
        sqlx::query(
            "INSERT INTO recovery_codes (user_id, code_hash, created_at) VALUES ($1, $2, $3)",
        )
        .bind(user_id)
        .bind(hash)
        .bind(now)
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

/// Uses a recovery code. `false` when it is not one of the user's unused codes.
pub async fn use_recovery_code(
    db: impl PgExecutor<'_>,
    user_id: Uuid,
    hash: &[u8],
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE recovery_codes SET used_at = $3 \
         WHERE user_id = $1 AND code_hash = $2 AND used_at IS NULL",
    )
    .bind(user_id)
    .bind(hash)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

pub async fn unused_recovery_codes(db: impl PgExecutor<'_>, user_id: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT count(*) FROM recovery_codes WHERE user_id = $1 AND used_at IS NULL")
        .bind(user_id)
        .fetch_one(db)
        .await
}

pub async fn insert_login_challenge(
    db: impl PgExecutor<'_>,
    token_hash: &[u8],
    user_id: Uuid,
    now: OffsetDateTime,
    expires_at: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO login_challenges (token_hash, user_id, created_at, expires_at) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(token_hash)
    .bind(user_id)
    .bind(now)
    .bind(expires_at)
    .execute(db)
    .await?;
    Ok(())
}

/// The user of a login challenge that is unexpired and has attempts left; locked.
pub async fn lock_login_challenge(
    db: impl PgExecutor<'_>,
    token_hash: &[u8],
    max_attempts: i32,
    now: OffsetDateTime,
) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar(
        "SELECT user_id FROM login_challenges \
         WHERE token_hash = $1 AND expires_at > $2 AND attempts < $3 FOR UPDATE",
    )
    .bind(token_hash)
    .bind(now)
    .bind(max_attempts)
    .fetch_optional(db)
    .await
}

pub async fn fail_login_challenge(db: impl PgExecutor<'_>, token_hash: &[u8]) -> sqlx::Result<()> {
    sqlx::query("UPDATE login_challenges SET attempts = attempts + 1 WHERE token_hash = $1")
        .bind(token_hash)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn delete_login_challenge(
    db: impl PgExecutor<'_>,
    token_hash: &[u8],
) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM login_challenges WHERE token_hash = $1")
        .bind(token_hash)
        .execute(db)
        .await?;
    Ok(())
}

// ---- accounts: tokens sent by e-mail -----------------------------------------------------------

pub async fn insert_email_token(
    db: impl PgExecutor<'_>,
    token_hash: &[u8],
    user_id: Uuid,
    kind: &str,
    email: &str,
    now: OffsetDateTime,
    expires_at: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO email_tokens (token_hash, user_id, kind, email, created_at, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(token_hash)
    .bind(user_id)
    .bind(kind)
    .bind(email)
    .bind(now)
    .bind(expires_at)
    .execute(db)
    .await?;
    Ok(())
}

/// When the latest token of this kind was made for the user.
pub async fn latest_email_token_at(
    db: impl PgExecutor<'_>,
    user_id: Uuid,
    kind: &str,
) -> sqlx::Result<Option<OffsetDateTime>> {
    sqlx::query_scalar(
        "SELECT created_at FROM email_tokens WHERE user_id = $1 AND kind = $2 \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(user_id)
    .bind(kind)
    .fetch_optional(db)
    .await
}

/// Uses a token: marks it used and returns `(user id, address it was sent to)`, if it was
/// unused, unexpired and of this kind. Every other unused token of the kind for that user is
/// used up with it, so an older link cannot be used afterwards.
pub async fn consume_email_token(
    db: &mut PgConnection,
    token_hash: &[u8],
    kind: &str,
    now: OffsetDateTime,
) -> sqlx::Result<Option<(Uuid, String)>> {
    let found: Option<(Uuid, String)> = sqlx::query_as(
        "UPDATE email_tokens SET used_at = $3 \
         WHERE token_hash = $1 AND kind = $2 AND used_at IS NULL AND expires_at > $3 \
         RETURNING user_id, email",
    )
    .bind(token_hash)
    .bind(kind)
    .bind(now)
    .fetch_optional(&mut *db)
    .await?;
    if let Some((user_id, _)) = &found {
        sqlx::query(
            "UPDATE email_tokens SET used_at = $3 \
             WHERE user_id = $1 AND kind = $2 AND used_at IS NULL",
        )
        .bind(user_id)
        .bind(kind)
        .bind(now)
        .execute(&mut *db)
        .await?;
    }
    Ok(found)
}

// ---- accounts: workspaces and members ----------------------------------------------------------

/// Creates a workspace: a tenant on `plan`, with `owner` as its owner.
pub async fn create_workspace(
    db: &mut PgConnection,
    name: &str,
    display_name: &str,
    plan: &str,
    owner: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO tenants (id, name, display_name, plan, created_at) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(name)
    .bind(display_name)
    .bind(plan)
    .bind(now)
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "INSERT INTO memberships (tenant_id, user_id, role, created_at) \
         VALUES ($1, $2, 'owner', $3)",
    )
    .bind(id)
    .bind(owner)
    .bind(now)
    .execute(&mut *db)
    .await?;
    Ok(id)
}

pub async fn plan_exists(db: impl PgExecutor<'_>, name: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM plans WHERE name = $1)")
        .bind(name)
        .fetch_one(db)
        .await
}

/// Workspaces the user owns. Takes the user's row lock, so that concurrent creations by one
/// person count each other.
pub async fn lock_and_count_owned_workspaces(
    db: &mut PgConnection,
    user_id: Uuid,
) -> sqlx::Result<i64> {
    sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR UPDATE")
        .bind(user_id)
        .execute(&mut *db)
        .await?;
    sqlx::query_scalar("SELECT count(*) FROM memberships WHERE user_id = $1 AND role = 'owner'")
        .bind(user_id)
        .fetch_one(&mut *db)
        .await
}

/// A workspace as one of its members sees it.
#[derive(Debug, Clone, FromRow)]
pub struct WorkspaceRow {
    pub id: Uuid,
    pub name: String,
    pub display_name: Option<String>,
    pub plan: String,
    pub created_at: OffsetDateTime,
    pub role: String,
    /// Its subscription's status, trial end and paid period's end; `None` when not billed.
    pub billing_status: Option<String>,
    pub trial_ends_at: Option<OffsetDateTime>,
    pub paid_until: Option<OffsetDateTime>,
    /// The tenant's standing: `active`, `suspended`, `deleting` (`deleted` stubs have no
    /// members).
    pub status: String,
    /// While it is being deleted: when its data goes.
    pub purge_at: Option<OffsetDateTime>,
}

pub async fn user_workspaces(db: &PgPool, user_id: Uuid) -> sqlx::Result<Vec<WorkspaceRow>> {
    sqlx::query_as(
        "SELECT t.id, t.name, t.display_name, t.plan, t.created_at, m.role, \
                b.status AS billing_status, b.trial_ends_at, b.current_period_end AS paid_until, \
                t.status, d.purge_at \
         FROM memberships m JOIN tenants t ON t.id = m.tenant_id \
              LEFT JOIN subscriptions b ON b.tenant_id = t.id \
              LEFT JOIN workspace_deletions d ON d.tenant_id = t.id \
         WHERE m.user_id = $1 ORDER BY t.name",
    )
    .bind(user_id)
    .fetch_all(db)
    .await
}

/// The workspace, if the user is a member of it.
pub async fn user_workspace(
    db: impl PgExecutor<'_>,
    user_id: Uuid,
    tenant_id: Uuid,
) -> sqlx::Result<Option<WorkspaceRow>> {
    sqlx::query_as(
        "SELECT t.id, t.name, t.display_name, t.plan, t.created_at, m.role, \
                b.status AS billing_status, b.trial_ends_at, b.current_period_end AS paid_until, \
                t.status, d.purge_at \
         FROM memberships m JOIN tenants t ON t.id = m.tenant_id \
              LEFT JOIN subscriptions b ON b.tenant_id = t.id \
              LEFT JOIN workspace_deletions d ON d.tenant_id = t.id \
         WHERE m.user_id = $1 AND m.tenant_id = $2",
    )
    .bind(user_id)
    .bind(tenant_id)
    .fetch_optional(db)
    .await
}

pub async fn set_workspace_display_name(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    display_name: &str,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE tenants SET display_name = $2 WHERE id = $1")
        .bind(tenant_id)
        .bind(display_name)
        .execute(db)
        .await?;
    Ok(())
}

#[derive(Debug, Clone, FromRow)]
pub struct MemberRow {
    pub user_id: Uuid,
    pub email: String,
    pub name: String,
    pub role: String,
    pub created_at: OffsetDateTime,
}

pub async fn workspace_members(db: &PgPool, tenant_id: Uuid) -> sqlx::Result<Vec<MemberRow>> {
    sqlx::query_as(
        "SELECT u.id AS user_id, u.email, u.name, m.role, m.created_at \
         FROM memberships m JOIN users u ON u.id = m.user_id \
         WHERE m.tenant_id = $1 ORDER BY m.created_at, u.email",
    )
    .bind(tenant_id)
    .fetch_all(db)
    .await
}

/// A member's role, with the membership row locked.
pub async fn lock_member_role(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    user_id: Uuid,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT role FROM memberships WHERE tenant_id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind(tenant_id)
    .bind(user_id)
    .fetch_optional(db)
    .await
}

pub async fn set_member_role(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    user_id: Uuid,
    role: &str,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE memberships SET role = $3 WHERE tenant_id = $1 AND user_id = $2")
        .bind(tenant_id)
        .bind(user_id)
        .bind(role)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn delete_member(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    user_id: Uuid,
) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM memberships WHERE tenant_id = $1 AND user_id = $2")
        .bind(tenant_id)
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Adds a member. `false` when the user already is one (nothing changes then).
pub async fn insert_member(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    user_id: Uuid,
    role: &str,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "INSERT INTO memberships (tenant_id, user_id, role, created_at) VALUES ($1, $2, $3, $4) \
         ON CONFLICT (tenant_id, user_id) DO NOTHING",
    )
    .bind(tenant_id)
    .bind(user_id)
    .bind(role)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

pub async fn is_member_by_email(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    email: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM memberships m JOIN users u ON u.id = m.user_id \
                        WHERE m.tenant_id = $1 AND u.email = $2)",
    )
    .bind(tenant_id)
    .bind(email)
    .fetch_one(db)
    .await
}

// ---- accounts: invitations ---------------------------------------------------------------------

#[derive(Debug, Clone, FromRow)]
pub struct InvitationRow {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub email: String,
    pub role: String,
    pub invited_by: Option<Uuid>,
    pub created_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
    pub accepted_at: Option<OffsetDateTime>,
    pub revoked_at: Option<OffsetDateTime>,
}

macro_rules! invitation_columns {
    () => {
        "id, tenant_id, email, role, invited_by, created_at, expires_at, accepted_at, revoked_at"
    };
}

pub struct NewInvitation<'a> {
    pub tenant_id: Uuid,
    pub email: &'a str,
    pub role: &'a str,
    pub token_hash: &'a [u8],
    pub invited_by: Uuid,
    pub expires_at: OffsetDateTime,
}

/// Sends a new invitation; an open one to the same address is revoked first.
pub async fn replace_invitation(
    db: &mut PgConnection,
    i: &NewInvitation<'_>,
    now: OffsetDateTime,
) -> sqlx::Result<InvitationRow> {
    sqlx::query(
        "UPDATE invitations SET revoked_at = $3 \
         WHERE tenant_id = $1 AND email = $2 AND accepted_at IS NULL AND revoked_at IS NULL",
    )
    .bind(i.tenant_id)
    .bind(i.email)
    .bind(now)
    .execute(&mut *db)
    .await?;
    sqlx::query_as(concat!(
        "INSERT INTO invitations (id, tenant_id, email, role, token_hash, invited_by, \
                                  created_at, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING ",
        invitation_columns!()
    ))
    .bind(Uuid::new_v4())
    .bind(i.tenant_id)
    .bind(i.email)
    .bind(i.role)
    .bind(i.token_hash)
    .bind(i.invited_by)
    .bind(now)
    .bind(i.expires_at)
    .fetch_one(&mut *db)
    .await
}

/// Invitations not accepted, revoked or expired.
pub async fn open_invitations(
    db: &PgPool,
    tenant_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<Vec<InvitationRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        invitation_columns!(),
        " FROM invitations \
          WHERE tenant_id = $1 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at > $2 \
          ORDER BY created_at DESC"
    ))
    .bind(tenant_id)
    .bind(now)
    .fetch_all(db)
    .await
}

/// Revokes an open invitation of the workspace. `false` when there is none with this id.
pub async fn revoke_invitation(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE invitations SET revoked_at = $3 \
         WHERE tenant_id = $1 AND id = $2 AND accepted_at IS NULL AND revoked_at IS NULL",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// The invitation of a token, locked; whatever its state.
pub async fn lock_invitation_by_token(
    db: impl PgExecutor<'_>,
    token_hash: &[u8],
) -> sqlx::Result<Option<InvitationRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        invitation_columns!(),
        " FROM invitations WHERE token_hash = $1 FOR UPDATE"
    ))
    .bind(token_hash)
    .fetch_optional(db)
    .await
}

pub async fn mark_invitation_accepted(
    db: impl PgExecutor<'_>,
    id: Uuid,
    user_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE invitations SET accepted_at = $3, accepted_by = $2 WHERE id = $1")
        .bind(id)
        .bind(user_id)
        .bind(now)
        .execute(db)
        .await?;
    Ok(())
}

// ---- accounts: e-mail outbox -------------------------------------------------------------------

pub async fn enqueue_email(
    db: impl PgExecutor<'_>,
    to: &str,
    subject: &str,
    body: &str,
    now: OffsetDateTime,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "INSERT INTO outbound_emails (to_address, subject, body, next_attempt_at, created_at) \
         VALUES ($1, $2, $3, $4, $4) RETURNING id",
    )
    .bind(to)
    .bind(subject)
    .bind(body)
    .bind(now)
    .fetch_one(db)
    .await
}

#[derive(Debug, Clone, FromRow)]
pub struct OutboundEmail {
    pub id: i64,
    pub to_address: String,
    pub subject: String,
    pub body: String,
    pub attempts: i32,
}

/// Claims e-mails that are due, each for this worker until `leased_until`.
pub async fn claim_emails(
    db: &PgPool,
    now: OffsetDateTime,
    leased_until: OffsetDateTime,
    limit: i64,
) -> sqlx::Result<Vec<OutboundEmail>> {
    sqlx::query_as(
        "UPDATE outbound_emails SET leased_until = $2 \
         WHERE id IN (SELECT id FROM outbound_emails \
                      WHERE status = 'pending' AND next_attempt_at <= $1 \
                        AND (leased_until IS NULL OR leased_until <= $1) \
                      ORDER BY next_attempt_at LIMIT $3 FOR UPDATE SKIP LOCKED) \
         RETURNING id, to_address, subject, COALESCE(body, '') AS body, attempts",
    )
    .bind(now)
    .bind(leased_until)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Sent: the body, with its links, is forgotten.
pub async fn email_sent(db: &PgPool, id: i64, now: OffsetDateTime) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE outbound_emails SET status = 'sent', sent_at = $2, body = NULL, \
             attempts = attempts + 1, leased_until = NULL, last_error = NULL \
         WHERE id = $1",
    )
    .bind(id)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// Not sent: tried again at `next` or, with `None`, given up (and the body forgotten).
pub async fn email_failed(
    db: &PgPool,
    id: i64,
    error: &str,
    next: Option<OffsetDateTime>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE outbound_emails SET attempts = attempts + 1, last_error = $2, leased_until = NULL, \
             status = CASE WHEN $3::timestamptz IS NULL THEN 'failed' ELSE 'pending' END, \
             next_attempt_at = COALESCE($3, next_attempt_at), \
             body = CASE WHEN $3::timestamptz IS NULL THEN NULL ELSE body END \
         WHERE id = $1",
    )
    .bind(id)
    .bind(error)
    .bind(next)
    .execute(db)
    .await?;
    Ok(())
}

/// Deletes expired logins and tokens, and e-mails finished before `emails_before`. Returns how
/// many rows went.
pub async fn purge_accounts(
    db: &PgPool,
    now: OffsetDateTime,
    tokens_before: OffsetDateTime,
    emails_before: OffsetDateTime,
) -> sqlx::Result<u64> {
    let sessions = sqlx::query("DELETE FROM user_sessions WHERE expires_at <= $1")
        .bind(now)
        .execute(db)
        .await?
        .rows_affected();
    let challenges = sqlx::query("DELETE FROM login_challenges WHERE expires_at <= $1")
        .bind(now)
        .execute(db)
        .await?
        .rows_affected();
    let tokens = sqlx::query("DELETE FROM email_tokens WHERE expires_at <= $1")
        .bind(tokens_before)
        .execute(db)
        .await?
        .rows_affected();
    let emails =
        sqlx::query("DELETE FROM outbound_emails WHERE status <> 'pending' AND created_at <= $1")
            .bind(emails_before)
            .execute(db)
            .await?
            .rows_affected();
    Ok(sessions + challenges + tokens + emails)
}

// ---- the Console ------------------------------------------------------------------------------

/// A tenant as the Console lists it: its plan and standing, what it used, what it has.
#[derive(Debug, Clone, FromRow)]
pub struct TenantSummary {
    pub id: Uuid,
    pub name: String,
    pub display_name: Option<String>,
    pub plan: String,
    pub status: String,
    pub status_reason: Option<String>,
    pub status_changed_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    /// Its subscription's status; `None` when it is not billed.
    pub billing_status: Option<String>,
    /// Messages accepted in the UTC day and month given.
    pub messages_today: i64,
    pub messages_month: i64,
    /// Sessions assigned to it.
    pub numbers: i64,
    pub members: i64,
    /// When it last had a message accepted.
    pub last_message_at: Option<OffsetDateTime>,
}

/// The tenants (one, with `only`), by name. Each figure is one indexed lookup per tenant.
pub async fn tenant_summaries(
    db: &PgPool,
    only: Option<Uuid>,
    day: Date,
    month: Date,
) -> sqlx::Result<Vec<TenantSummary>> {
    sqlx::query_as(
        "SELECT t.id, t.name, t.display_name, t.plan, t.status, t.status_reason, \
                t.status_changed_at, t.created_at, \
                (SELECT b.status FROM subscriptions b WHERE b.tenant_id = t.id) AS billing_status, \
                COALESCE((SELECT messages FROM tenant_usage u WHERE u.tenant_id = t.id \
                           AND u.period = 'day' AND u.period_start = $2), 0) AS messages_today, \
                COALESCE((SELECT messages FROM tenant_usage u WHERE u.tenant_id = t.id \
                           AND u.period = 'month' AND u.period_start = $3), 0) AS messages_month, \
                (SELECT count(*) FROM sessions s WHERE s.tenant_id = t.id) AS numbers, \
                (SELECT count(*) FROM memberships m WHERE m.tenant_id = t.id) AS members, \
                (SELECT m.created_at FROM messages m WHERE m.tenant_id = t.id \
                  ORDER BY m.created_at DESC, m.id DESC LIMIT 1) AS last_message_at \
         FROM tenants t WHERE $1::uuid IS NULL OR t.id = $1 ORDER BY t.name",
    )
    .bind(only)
    .bind(day)
    .bind(month)
    .fetch_all(db)
    .await
}

/// A tenant as a workspace, seen by an operator ("view as tenant"): a viewer's view.
pub async fn tenant_workspace(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
) -> sqlx::Result<Option<WorkspaceRow>> {
    sqlx::query_as(
        "SELECT t.id, t.name, t.display_name, t.plan, t.created_at, 'viewer' AS role, \
                b.status AS billing_status, b.trial_ends_at, b.current_period_end AS paid_until, \
                t.status, d.purge_at \
         FROM tenants t LEFT JOIN subscriptions b ON b.tenant_id = t.id \
              LEFT JOIN workspace_deletions d ON d.tenant_id = t.id WHERE t.id = $1",
    )
    .bind(tenant_id)
    .fetch_optional(db)
    .await
}

/// The tenant a message belongs to.
pub async fn message_tenant(db: impl PgExecutor<'_>, id: Uuid) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar("SELECT tenant_id FROM messages WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await
}

/// The statement of [`sends_per_minute`]: `$1` the first minute. Public so that a test can
/// check its plan (it reads `message_attempts_started`).
pub const SENDS_PER_MINUTE_SQL: &str = "SELECT date_trunc('minute', started_at) AS minute, \
            outcome, count(*) AS sends \
     FROM message_attempts WHERE started_at >= $1 GROUP BY 1, 2 ORDER BY 1, 2";

/// Calls to nodes' send endpoints since `since`, per minute and outcome, every tenant.
pub async fn sends_per_minute(
    db: &PgPool,
    since: OffsetDateTime,
) -> sqlx::Result<Vec<(OffsetDateTime, String, i64)>> {
    sqlx::query_as(SENDS_PER_MINUTE_SQL)
        .bind(since)
        .fetch_all(db)
        .await
}

/// A tenant's webhook endpoint that fails or is paused.
#[derive(Debug, Clone, FromRow)]
pub struct TroubledEndpoint {
    pub tenant_id: Uuid,
    pub tenant_name: String,
    pub url: String,
    pub consecutive_failures: i32,
    pub paused_until: Option<OffsetDateTime>,
    pub last_success_at: Option<OffsetDateTime>,
    pub last_failure_at: Option<OffsetDateTime>,
    pub last_error: Option<String>,
    /// Its events that failed for good and can be replayed.
    pub failed_events: i64,
}

/// Enabled endpoints whose last request failed or that are paused, the longest failing first.
pub async fn troubled_endpoints(
    db: &PgPool,
    now: OffsetDateTime,
) -> sqlx::Result<Vec<TroubledEndpoint>> {
    sqlx::query_as(
        "SELECT e.tenant_id, t.name AS tenant_name, e.url, e.consecutive_failures, \
                e.paused_until, e.last_success_at, e.last_failure_at, e.last_error, \
                (SELECT count(*) FROM tenant_events v WHERE v.tenant_id = e.tenant_id \
                  AND v.status = 'failed') AS failed_events \
         FROM webhook_endpoints e JOIN tenants t ON t.id = e.tenant_id \
         WHERE e.enabled AND (e.consecutive_failures > 0 OR e.paused_until > $1) \
         ORDER BY e.consecutive_failures DESC, t.name",
    )
    .bind(now)
    .fetch_all(db)
    .await
}

// ---- audit log --------------------------------------------------------------------------------

pub struct AuditEntry<'a> {
    pub at: OffsetDateTime,
    pub tenant_id: Option<Uuid>,
    /// `api_key`, `operator` or `system`.
    pub actor_type: &'a str,
    pub actor_id: Option<&'a str>,
    pub actor_name: Option<&'a str>,
    pub action: &'a str,
    pub target_type: Option<&'a str>,
    pub target_id: Option<&'a str>,
    pub detail: &'a serde_json::Value,
    pub ip: Option<&'a str>,
    pub request_id: Option<&'a str>,
}

pub async fn insert_audit(db: impl PgExecutor<'_>, a: &AuditEntry<'_>) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO audit_log (at, tenant_id, actor_type, actor_id, actor_name, action, \
                                target_type, target_id, detail, ip, request_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(a.at)
    .bind(a.tenant_id)
    .bind(a.actor_type)
    .bind(a.actor_id)
    .bind(a.actor_name)
    .bind(a.action)
    .bind(a.target_type)
    .bind(a.target_id)
    .bind(sqlx::types::Json(a.detail))
    .bind(a.ip)
    .bind(a.request_id)
    .execute(db)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, FromRow)]
pub struct AuditRow {
    pub id: i64,
    pub at: OffsetDateTime,
    pub tenant_id: Option<Uuid>,
    pub actor_type: String,
    pub actor_id: Option<String>,
    pub actor_name: Option<String>,
    pub action: String,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub detail: sqlx::types::Json<serde_json::Value>,
    pub ip: Option<String>,
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AuditFilter {
    /// `Some`: only this tenant's records. `None`: every record (operators).
    pub tenant_id: Option<Uuid>,
    pub action: Option<String>,
    /// Only records with a smaller id, for paging.
    pub before: Option<i64>,
    /// Only this kind of actor (`api_key`, `operator`, `system`, `user`).
    pub actor_type: Option<String>,
    /// Only this actor: a key's or a user's id.
    pub actor_id: Option<String>,
    /// Leave out the Console's records of what operators read (`console.read`).
    pub hide_reads: bool,
}

/// Audit records, newest first.
pub async fn list_audit(
    db: &PgPool,
    filter: &AuditFilter,
    limit: i64,
) -> sqlx::Result<Vec<AuditRow>> {
    sqlx::query_as(
        "SELECT id, at, tenant_id, actor_type, actor_id, actor_name, action, target_type, \
                target_id, detail, ip, request_id \
         FROM audit_log \
         WHERE ($1::uuid IS NULL OR tenant_id = $1) \
           AND ($2::text IS NULL OR action = $2) \
           AND ($3::bigint IS NULL OR id < $3) \
           AND ($5::text IS NULL OR actor_type = $5) \
           AND ($6::text IS NULL OR actor_id = $6) \
           AND (NOT $7 OR action <> 'console.read') \
         ORDER BY id DESC LIMIT $4",
    )
    .bind(filter.tenant_id)
    .bind(filter.action.as_deref())
    .bind(filter.before)
    .bind(limit)
    .bind(filter.actor_type.as_deref())
    .bind(filter.actor_id.as_deref())
    .bind(filter.hide_reads)
    .fetch_all(db)
    .await
}

pub async fn prune_audit(db: &PgPool, before: OffsetDateTime) -> sqlx::Result<u64> {
    Ok(sqlx::query("DELETE FROM audit_log WHERE at < $1")
        .bind(before)
        .execute(db)
        .await?
        .rows_affected())
}

// ---- metrics ----------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, FromRow)]
pub struct QueueStats {
    pub queued: i64,
    pub sending: i64,
    /// Queued messages whose next attempt is due.
    pub due: i64,
    /// How long the longest-waiting due message has been due, in seconds; 0 when none is.
    pub oldest_due_secs: f64,
}

pub async fn queue_stats(db: &PgPool, now: OffsetDateTime) -> sqlx::Result<QueueStats> {
    // One pass per status, each over its partial index and never the whole table.
    sqlx::query_as(
        "SELECT q.queued, q.due, \
                (SELECT count(*) FROM messages WHERE status = 'sending') AS sending, \
                COALESCE(extract(epoch FROM $1 - q.oldest_due), 0)::float8 AS oldest_due_secs \
           FROM (SELECT count(*) AS queued, \
                        count(*) FILTER (WHERE next_attempt_at <= $1) AS due, \
                        min(next_attempt_at) FILTER (WHERE next_attempt_at <= $1) AS oldest_due \
                   FROM messages WHERE status = 'queued') q",
    )
    .bind(now)
    .fetch_one(db)
    .await
}

#[derive(Debug, Clone, Copy, FromRow)]
pub struct EventStats {
    pub pending: i64,
    pub delivering: i64,
    pub endpoints_paused: i64,
}

pub async fn event_stats(db: &PgPool, now: OffsetDateTime) -> sqlx::Result<EventStats> {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM tenant_events WHERE status = 'pending') AS pending, \
                (SELECT count(*) FROM tenant_events WHERE status = 'delivering') AS delivering, \
                (SELECT count(*) FROM webhook_endpoints \
                  WHERE enabled AND paused_until > $1) AS endpoints_paused",
    )
    .bind(now)
    .fetch_one(db)
    .await
}

/// Indexes a failed `CREATE INDEX CONCURRENTLY` left behind: they exist but are never used.
pub async fn invalid_indexes(db: &PgPool) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
          WHERE NOT i.indisvalid AND c.relnamespace = current_schema()::regnamespace \
          ORDER BY 1",
    )
    .fetch_all(db)
    .await
}

/// The versions of the migrations already applied; empty for a database never migrated.
pub async fn applied_migrations(db: &PgPool) -> sqlx::Result<Vec<i64>> {
    let exists: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(db)
        .await?;
    if !exists {
        return Ok(Vec::new());
    }
    sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success ORDER BY version")
        .fetch_all(db)
        .await
}

// ---- billing: prices -----------------------------------------------------------------------------

/// One price of a plan: `amount` in the currency's minor unit for one `cycle`.
#[derive(Debug, Clone, PartialEq, Eq, FromRow, serde::Serialize)]
pub struct PriceRow {
    pub plan: String,
    pub currency: String,
    #[serde(rename = "interval")]
    pub cycle: String,
    pub amount: i64,
}

/// Every price of every plan (of one plan, with `only`), by plan, currency and cycle.
pub async fn plan_prices(
    db: impl PgExecutor<'_>,
    only: Option<&str>,
) -> sqlx::Result<Vec<PriceRow>> {
    sqlx::query_as(
        "SELECT plan, currency, cycle, amount FROM plan_prices \
         WHERE $1::text IS NULL OR plan = $1 ORDER BY plan, currency, cycle",
    )
    .bind(only)
    .fetch_all(db)
    .await
}

/// The price of `plan` in `currency` for one `cycle`, if it has one.
pub async fn plan_price(
    db: impl PgExecutor<'_>,
    plan: &str,
    currency: &str,
    cycle: &str,
) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar(
        "SELECT amount FROM plan_prices WHERE plan = $1 AND currency = $2 AND cycle = $3",
    )
    .bind(plan)
    .bind(currency)
    .bind(cycle)
    .fetch_optional(db)
    .await
}

/// Sets a price (`Some`) or removes it (`None`).
pub async fn set_plan_price(
    db: impl PgExecutor<'_>,
    plan: &str,
    currency: &str,
    cycle: &str,
    amount: Option<i64>,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    match amount {
        Some(amount) => sqlx::query(
            "INSERT INTO plan_prices (plan, currency, cycle, amount, updated_at) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (plan, currency, cycle) DO UPDATE \
             SET amount = EXCLUDED.amount, updated_at = EXCLUDED.updated_at",
        )
        .bind(plan)
        .bind(currency)
        .bind(cycle)
        .bind(amount)
        .bind(now)
        .execute(db)
        .await
        .map(|_| ()),
        None => {
            sqlx::query("DELETE FROM plan_prices WHERE plan = $1 AND currency = $2 AND cycle = $3")
                .bind(plan)
                .bind(currency)
                .bind(cycle)
                .execute(db)
                .await
                .map(|_| ())
        }
    }
}

/// Whether the plan is offered on the pricing page.
pub async fn plan_public(db: impl PgExecutor<'_>, plan: &str) -> sqlx::Result<Option<bool>> {
    sqlx::query_scalar("SELECT public FROM plans WHERE name = $1")
        .bind(plan)
        .fetch_optional(db)
        .await
}

pub async fn set_plan_public(
    db: impl PgExecutor<'_>,
    plan: &str,
    public: bool,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE plans SET public = $2 WHERE name = $1")
        .bind(plan)
        .bind(public)
        .execute(db)
        .await?;
    Ok(())
}

/// The names of the public plans.
pub async fn public_plan_names(db: impl PgExecutor<'_>) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("SELECT name FROM plans WHERE public ORDER BY name")
        .fetch_all(db)
        .await
}

// ---- billing: subscriptions ----------------------------------------------------------------------

/// A workspace's subscription; its plan is the tenant's (`plan`, read with it).
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct SubscriptionRow {
    pub tenant_id: Uuid,
    pub plan: String,
    pub status: String,
    pub currency: String,
    pub cycle: String,
    pub trial_ends_at: Option<OffsetDateTime>,
    pub current_period_start: Option<OffsetDateTime>,
    pub current_period_end: Option<OffsetDateTime>,
    pub cancel_at_period_end: bool,
    pub next_plan: Option<String>,
    /// When `next_plan`, paid for in advance, takes over (`None`: at the period's end).
    pub next_plan_at: Option<OffsetDateTime>,
    pub past_due_since: Option<OffsetDateTime>,
    pub suspended_tenant: bool,
    pub reminded_for: Option<OffsetDateTime>,
    pub billing_name: Option<String>,
    pub billing_address: Option<String>,
    pub billing_tax_id: Option<String>,
    pub billing_email: Option<String>,
    pub status_changed_at: OffsetDateTime,
    pub created_at: OffsetDateTime,
}

macro_rules! subscription_columns {
    () => {
        "s.tenant_id, t.plan, s.status, s.currency, s.cycle, s.trial_ends_at, \
         s.current_period_start, s.current_period_end, s.cancel_at_period_end, s.next_plan, \
         s.next_plan_at, s.past_due_since, s.suspended_tenant, s.reminded_for, s.billing_name, \
         s.billing_address, s.billing_tax_id, s.billing_email, s.status_changed_at, \
         s.created_at"
    };
}

/// Starts a workspace's subscription: on a trial until `trial_ends_at`, or, without a trial,
/// with its first payment due at once.
pub async fn insert_subscription(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    currency: &str,
    trial_ends_at: OffsetDateTime,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO subscriptions (tenant_id, status, currency, cycle, trial_ends_at, \
                                    status_changed_at, created_at, updated_at) \
         VALUES ($1, 'trialing', $2, 'month', $3, $4, $4, $4)",
    )
    .bind(tenant_id)
    .bind(currency)
    .bind(trial_ends_at)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn subscription(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
) -> sqlx::Result<Option<SubscriptionRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        subscription_columns!(),
        " FROM subscriptions s JOIN tenants t ON t.id = s.tenant_id WHERE s.tenant_id = $1"
    ))
    .bind(tenant_id)
    .fetch_optional(db)
    .await
}

/// The subscription, locked for the transaction (with its tenant's row: the plan and the
/// standing change with it).
pub async fn lock_subscription(
    conn: &mut PgConnection,
    tenant_id: Uuid,
) -> sqlx::Result<Option<SubscriptionRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        subscription_columns!(),
        " FROM subscriptions s JOIN tenants t ON t.id = s.tenant_id WHERE s.tenant_id = $1 \
          FOR UPDATE"
    ))
    .bind(tenant_id)
    .fetch_optional(conn)
    .await
}

/// [`lock_subscription`], skipping it when another transaction holds it (the periodic check,
/// run by every instance).
pub async fn try_lock_subscription(
    conn: &mut PgConnection,
    tenant_id: Uuid,
) -> sqlx::Result<Option<SubscriptionRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        subscription_columns!(),
        " FROM subscriptions s JOIN tenants t ON t.id = s.tenant_id WHERE s.tenant_id = $1 \
          FOR UPDATE SKIP LOCKED"
    ))
    .bind(tenant_id)
    .fetch_optional(conn)
    .await
}

/// Subscriptions that may have something to do at `now`: a trial or period ending within
/// `remind_from - now` (and not reminded yet) or ended, a plan paid for in advance taking over,
/// or a payment late since before `late_before`. In `tenant_id` order, after `after`: the
/// periodic check pages through them, so that subscriptions it leaves as they are (a free plan
/// near its period's end, say) never hide the others.
pub async fn due_subscriptions(
    db: &PgPool,
    now: OffsetDateTime,
    remind_until: OffsetDateTime,
    late_before: OffsetDateTime,
    after: Option<Uuid>,
    limit: i64,
) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT tenant_id FROM subscriptions WHERE \
            ($5::uuid IS NULL OR tenant_id > $5) AND ( \
            (status = 'trialing' AND (trial_ends_at <= $1 OR (trial_ends_at <= $2 \
                AND reminded_for IS DISTINCT FROM trial_ends_at))) \
         OR (status = 'active' AND (current_period_end <= $1 OR next_plan_at <= $1 \
                OR (current_period_end <= $2 \
                AND reminded_for IS DISTINCT FROM current_period_end))) \
         OR (status = 'past_due' AND past_due_since <= $3)) \
         ORDER BY tenant_id LIMIT $4",
    )
    .bind(now)
    .bind(remind_until)
    .bind(late_before)
    .bind(limit)
    .bind(after)
    .fetch_all(db)
    .await
}

/// What a subscription changes to. Every column given is written; the tenant's plan is
/// changed separately ([`set_tenant_plan`]).
#[derive(Debug, Clone)]
pub struct SubscriptionUpdate<'a> {
    pub status: &'a str,
    pub cycle: &'a str,
    pub trial_ends_at: Option<OffsetDateTime>,
    pub current_period_start: Option<OffsetDateTime>,
    pub current_period_end: Option<OffsetDateTime>,
    pub cancel_at_period_end: bool,
    pub next_plan: Option<&'a str>,
    pub next_plan_at: Option<OffsetDateTime>,
    pub past_due_since: Option<OffsetDateTime>,
    pub suspended_tenant: bool,
    pub reminded_for: Option<OffsetDateTime>,
}

impl SubscriptionRow {
    /// The subscription as it is, to change a few fields of.
    pub fn update(&self) -> SubscriptionUpdate<'_> {
        SubscriptionUpdate {
            status: &self.status,
            cycle: &self.cycle,
            trial_ends_at: self.trial_ends_at,
            current_period_start: self.current_period_start,
            current_period_end: self.current_period_end,
            cancel_at_period_end: self.cancel_at_period_end,
            next_plan: self.next_plan.as_deref(),
            next_plan_at: self.next_plan_at,
            past_due_since: self.past_due_since,
            suspended_tenant: self.suspended_tenant,
            reminded_for: self.reminded_for,
        }
    }
}

pub async fn update_subscription(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    u: &SubscriptionUpdate<'_>,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE subscriptions SET \
            status_changed_at = CASE WHEN status = $2 THEN status_changed_at ELSE $12 END, \
            status = $2, cycle = $3, trial_ends_at = $4, current_period_start = $5, \
            current_period_end = $6, cancel_at_period_end = $7, next_plan = $8, \
            past_due_since = $9, suspended_tenant = $10, reminded_for = $11, updated_at = $12, \
            next_plan_at = $13 \
         WHERE tenant_id = $1",
    )
    .bind(tenant_id)
    .bind(u.status)
    .bind(u.cycle)
    .bind(u.trial_ends_at)
    .bind(u.current_period_start)
    .bind(u.current_period_end)
    .bind(u.cancel_at_period_end)
    .bind(u.next_plan)
    .bind(u.past_due_since)
    .bind(u.suspended_tenant)
    .bind(u.reminded_for)
    .bind(now)
    .bind(u.next_plan_at)
    .execute(db)
    .await?;
    Ok(())
}

/// Billing details printed on invoices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BillingDetails {
    pub name: Option<String>,
    pub address: Option<String>,
    pub tax_id: Option<String>,
    pub email: Option<String>,
}

pub async fn set_billing_details(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    d: &BillingDetails,
    currency: &str,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE subscriptions SET billing_name = $2, billing_address = $3, billing_tax_id = $4, \
                billing_email = $5, currency = $6, updated_at = $7 WHERE tenant_id = $1",
    )
    .bind(tenant_id)
    .bind(&d.name)
    .bind(&d.address)
    .bind(&d.tax_id)
    .bind(&d.email)
    .bind(currency)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// Where a workspace's billing e-mail goes: its owner, and the billing address if another.
pub async fn billing_recipients(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT u.email FROM memberships m JOIN users u ON u.id = m.user_id \
          WHERE m.tenant_id = $1 AND m.role = 'owner' AND u.disabled_at IS NULL \
         UNION \
         SELECT billing_email FROM subscriptions \
          WHERE tenant_id = $1 AND billing_email IS NOT NULL",
    )
    .bind(tenant_id)
    .fetch_all(db)
    .await
}

/// The tenant's standing and its reason, without locking (the subscription's lock covers
/// changes).
pub async fn tenant_standing(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
) -> sqlx::Result<(String, Option<String>)> {
    sqlx::query_as("SELECT status, status_reason FROM tenants WHERE id = $1")
        .bind(tenant_id)
        .fetch_one(db)
        .await
}

/// The tenant's standing, without locking (the subscription's lock covers changes).
pub async fn tenant_status(db: impl PgExecutor<'_>, tenant_id: Uuid) -> sqlx::Result<String> {
    sqlx::query_scalar("SELECT status FROM tenants WHERE id = $1")
        .bind(tenant_id)
        .fetch_one(db)
        .await
}

// ---- billing: invoices ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct InvoiceRow {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub number: i64,
    pub kind: String,
    pub plan: String,
    pub currency: String,
    pub cycle: String,
    pub period_start: OffsetDateTime,
    pub period_end: OffsetDateTime,
    pub subtotal: i64,
    pub vat_rate_bp: i32,
    pub vat: i64,
    pub total: i64,
    pub status: String,
    pub seller_name: Option<String>,
    pub seller_address: Option<String>,
    pub seller_tax_id: Option<String>,
    pub buyer_name: Option<String>,
    pub buyer_address: Option<String>,
    pub buyer_tax_id: Option<String>,
    pub buyer_email: Option<String>,
    pub issued_at: OffsetDateTime,
    pub due_at: OffsetDateTime,
    pub paid_at: Option<OffsetDateTime>,
    pub voided_at: Option<OffsetDateTime>,
}

macro_rules! invoice_columns {
    () => {
        "id, tenant_id, number, kind, plan, currency, cycle, period_start, period_end, \
         subtotal, vat_rate_bp, vat, total, status, seller_name, seller_address, seller_tax_id, \
         buyer_name, buyer_address, buyer_tax_id, buyer_email, issued_at, due_at, paid_at, \
         voided_at"
    };
}

/// An invoice to issue. Its number is the next one, taken in the same transaction.
#[derive(Debug, Clone)]
pub struct NewInvoice<'a> {
    pub tenant_id: Uuid,
    pub kind: &'a str,
    pub plan: &'a str,
    pub currency: &'a str,
    pub cycle: &'a str,
    pub period_start: OffsetDateTime,
    pub period_end: OffsetDateTime,
    pub subtotal: i64,
    pub vat_rate_bp: i32,
    pub vat: i64,
    pub seller_name: Option<&'a str>,
    pub seller_address: Option<&'a str>,
    pub seller_tax_id: Option<&'a str>,
    pub buyer_name: Option<&'a str>,
    pub buyer_address: Option<&'a str>,
    pub buyer_tax_id: Option<&'a str>,
    pub buyer_email: Option<&'a str>,
    pub due_at: OffsetDateTime,
    pub now: OffsetDateTime,
}

/// Issues an invoice with the next number. The counter's row stays locked until the
/// transaction ends, so numbers have no gaps and no two invoices share one.
pub async fn insert_invoice(
    conn: &mut PgConnection,
    i: &NewInvoice<'_>,
) -> sqlx::Result<InvoiceRow> {
    let number: i64 = sqlx::query_scalar(
        "UPDATE invoice_numbers SET last = last + 1 WHERE only_row RETURNING last",
    )
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query_as(concat!(
        "INSERT INTO invoices (id, tenant_id, number, kind, plan, currency, cycle, period_start, \
                               period_end, subtotal, vat_rate_bp, vat, total, status, \
                               seller_name, seller_address, seller_tax_id, buyer_name, \
                               buyer_address, buyer_tax_id, buyer_email, issued_at, due_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $10 + $12, 'open', $13, $14, \
                 $15, $16, $17, $18, $19, $20, $21) RETURNING ",
        invoice_columns!()
    ))
    .bind(Uuid::new_v4())
    .bind(i.tenant_id)
    .bind(number)
    .bind(i.kind)
    .bind(i.plan)
    .bind(i.currency)
    .bind(i.cycle)
    .bind(i.period_start)
    .bind(i.period_end)
    .bind(i.subtotal)
    .bind(i.vat_rate_bp)
    .bind(i.vat)
    .bind(i.seller_name)
    .bind(i.seller_address)
    .bind(i.seller_tax_id)
    .bind(i.buyer_name)
    .bind(i.buyer_address)
    .bind(i.buyer_tax_id)
    .bind(i.buyer_email)
    .bind(i.now)
    .bind(i.due_at)
    .fetch_one(&mut *conn)
    .await
}

/// The tenant's invoice (`tenant`: `None` for an operator, any tenant's).
pub async fn invoice(
    db: impl PgExecutor<'_>,
    tenant: Option<Uuid>,
    id: Uuid,
) -> sqlx::Result<Option<InvoiceRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        invoice_columns!(),
        " FROM invoices WHERE id = $1 AND ($2::uuid IS NULL OR tenant_id = $2)"
    ))
    .bind(id)
    .bind(tenant)
    .fetch_optional(db)
    .await
}

pub async fn lock_invoice(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<Option<InvoiceRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        invoice_columns!(),
        " FROM invoices WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(conn)
    .await
}

/// The tenant's open invoice of `kind`, locked.
pub async fn lock_open_invoice(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    kind: &str,
) -> sqlx::Result<Option<InvoiceRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        invoice_columns!(),
        " FROM invoices WHERE tenant_id = $1 AND kind = $2 AND status = 'open' FOR UPDATE"
    ))
    .bind(tenant_id)
    .bind(kind)
    .fetch_optional(conn)
    .await
}

/// Invoices, newest first: a tenant's, or (`tenant` `None`) everybody's; `status` filters.
pub async fn list_invoices(
    db: impl PgExecutor<'_>,
    tenant: Option<Uuid>,
    status: Option<&str>,
    limit: i64,
) -> sqlx::Result<Vec<InvoiceRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        invoice_columns!(),
        " FROM invoices WHERE ($1::uuid IS NULL OR tenant_id = $1) \
            AND ($2::text IS NULL OR status = $2) \
          ORDER BY issued_at DESC, number DESC LIMIT $3"
    ))
    .bind(tenant)
    .bind(status)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Marks an invoice paid, with the period it pays for.
pub async fn mark_invoice_paid(
    db: impl PgExecutor<'_>,
    id: Uuid,
    period_start: OffsetDateTime,
    period_end: OffsetDateTime,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE invoices SET status = 'paid', paid_at = $4, period_start = $2, period_end = $3 \
         WHERE id = $1",
    )
    .bind(id)
    .bind(period_start)
    .bind(period_end)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// Voids the tenant's open invoices (of `kind`, or every kind): what they asked for changed.
pub async fn void_open_invoices(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    kind: Option<&str>,
    now: OffsetDateTime,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "UPDATE invoices SET status = 'void', voided_at = $3 \
         WHERE tenant_id = $1 AND status = 'open' AND ($2::text IS NULL OR kind = $2)",
    )
    .bind(tenant_id)
    .bind(kind)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected())
}

// ---- billing: payments ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct PaymentRow {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub invoice_id: Uuid,
    pub provider: String,
    pub status: String,
    pub amount: i64,
    pub currency: String,
    pub provider_session: Option<String>,
    pub provider_payment: Option<String>,
    pub detail: Option<String>,
    pub refunded: i64,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub paid_at: Option<OffsetDateTime>,
}

macro_rules! payment_columns {
    () => {
        "id, tenant_id, invoice_id, provider, status, amount, currency, provider_session, \
         provider_payment, detail, refunded, created_at, updated_at, paid_at"
    };
}

pub async fn insert_payment(
    db: impl PgExecutor<'_>,
    id: Uuid,
    invoice: &InvoiceRow,
    provider: &str,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO payments (id, tenant_id, invoice_id, provider, status, amount, currency, \
                               created_at, updated_at) \
         VALUES ($1, $2, $3, $4, 'pending', $5, $6, $7, $7)",
    )
    .bind(id)
    .bind(invoice.tenant_id)
    .bind(invoice.id)
    .bind(provider)
    .bind(invoice.total)
    .bind(&invoice.currency)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// The payment (`tenant`: `None` for an operator or a provider's callback, any tenant's).
pub async fn payment(
    db: impl PgExecutor<'_>,
    tenant: Option<Uuid>,
    id: Uuid,
) -> sqlx::Result<Option<PaymentRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        payment_columns!(),
        " FROM payments WHERE id = $1 AND ($2::uuid IS NULL OR tenant_id = $2)"
    ))
    .bind(id)
    .bind(tenant)
    .fetch_optional(db)
    .await
}

pub async fn lock_payment(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<Option<PaymentRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        payment_columns!(),
        " FROM payments WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(conn)
    .await
}

/// Records the provider's checkout of a payment.
pub async fn set_payment_session(
    db: impl PgExecutor<'_>,
    id: Uuid,
    session: &str,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE payments SET provider_session = $2, updated_at = $3 WHERE id = $1")
        .bind(id)
        .bind(session)
        .bind(now)
        .execute(db)
        .await?;
    Ok(())
}

/// Sets a payment's status. `only_from`: only when it is in one of these (a late "failed" does
/// not undo a payment). Returns whether it changed.
pub async fn set_payment_status(
    db: impl PgExecutor<'_>,
    id: Uuid,
    status: &str,
    only_from: &[&str],
    provider_payment: Option<&str>,
    detail: Option<&str>,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    let from: Vec<String> = only_from.iter().map(|s| (*s).to_owned()).collect();
    Ok(sqlx::query(
        "UPDATE payments SET status = $2, provider_payment = COALESCE($4, provider_payment), \
                detail = $5, updated_at = $6, \
                paid_at = CASE WHEN $2 = 'paid' THEN $6 ELSE paid_at END \
         WHERE id = $1 AND status = ANY($3)",
    )
    .bind(id)
    .bind(status)
    .bind(&from)
    .bind(provider_payment)
    .bind(detail)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// A payment with what an operator needs beside it: the tenant's name and the invoice's number.
#[derive(Debug, Clone, FromRow)]
pub struct PaymentListRow {
    #[sqlx(flatten)]
    pub payment: PaymentRow,
    pub tenant_name: String,
    pub invoice_number: i64,
}

#[derive(Debug, Clone, Default)]
pub struct PaymentFilter {
    pub tenant_id: Option<Uuid>,
    pub status: Option<String>,
    pub provider: Option<String>,
    /// Older than this payment (the `next_before` of the previous page).
    pub before: Option<(OffsetDateTime, Uuid)>,
}

pub async fn list_payments(
    db: impl PgExecutor<'_>,
    f: &PaymentFilter,
    limit: i64,
) -> sqlx::Result<Vec<PaymentListRow>> {
    sqlx::query_as(
        "SELECT p.id, p.tenant_id, p.invoice_id, p.provider, p.status, p.amount, p.currency, \
                p.provider_session, p.provider_payment, p.detail, p.refunded, p.created_at, \
                p.updated_at, p.paid_at, t.name AS tenant_name, i.number AS invoice_number \
         FROM payments p JOIN tenants t ON t.id = p.tenant_id \
              JOIN invoices i ON i.id = p.invoice_id \
         WHERE ($1::uuid IS NULL OR p.tenant_id = $1) AND ($2::text IS NULL OR p.status = $2) \
           AND ($3::text IS NULL OR p.provider = $3) \
           AND ($4::timestamptz IS NULL OR (p.created_at, p.id) < ($4, $5)) \
         ORDER BY p.created_at DESC, p.id DESC LIMIT $6",
    )
    .bind(f.tenant_id)
    .bind(&f.status)
    .bind(&f.provider)
    .bind(f.before.map(|b| b.0))
    .bind(f.before.map(|b| b.1))
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Records a refund made at the provider, and adds it to the payment's refunded amount.
/// `false` when it would refund more than was paid.
pub async fn insert_refund(
    conn: &mut PgConnection,
    payment: &PaymentRow,
    amount: i64,
    reason: Option<&str>,
    now: OffsetDateTime,
) -> sqlx::Result<Option<Uuid>> {
    let updated = sqlx::query(
        "UPDATE payments SET refunded = refunded + $2, updated_at = $3 \
         WHERE id = $1 AND refunded + $2 <= amount",
    )
    .bind(payment.id)
    .bind(amount)
    .bind(now)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if updated != 1 {
        return Ok(None);
    }
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO refunds (id, payment_id, tenant_id, amount, currency, reason, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(payment.id)
    .bind(payment.tenant_id)
    .bind(amount)
    .bind(&payment.currency)
    .bind(reason)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(Some(id))
}

/// Money in one UTC month and currency: payments by when they were paid, refunds by when they
/// were recorded.
#[derive(Debug, Clone, PartialEq, Eq, FromRow, serde::Serialize)]
pub struct RevenueRow {
    pub month: String,
    pub currency: String,
    pub payments: i64,
    pub gross: i64,
    pub refunds: i64,
}

/// Revenue per UTC month since `from` (the first of a month), newest first.
pub async fn revenue_by_month(
    db: impl PgExecutor<'_>,
    from: OffsetDateTime,
) -> sqlx::Result<Vec<RevenueRow>> {
    sqlx::query_as(
        "WITH paid AS ( \
             SELECT to_char(paid_at AT TIME ZONE 'UTC', 'YYYY-MM') AS month, currency, \
                    count(*) AS payments, sum(amount)::bigint AS gross, 0::bigint AS refunds \
             FROM payments WHERE status = 'paid' AND paid_at >= $1 GROUP BY 1, 2 \
           UNION ALL \
             SELECT to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM'), currency, 0, 0, \
                    sum(amount)::bigint \
             FROM refunds WHERE created_at >= $1 GROUP BY 1, 2) \
         SELECT month, currency, sum(payments)::bigint AS payments, sum(gross)::bigint AS gross, \
                sum(refunds)::bigint AS refunds \
         FROM paid GROUP BY month, currency ORDER BY month DESC, currency",
    )
    .bind(from)
    .fetch_all(db)
    .await
}

/// Records a provider's callback. `false`: it was already recorded (a duplicate).
pub async fn record_payment_event(
    db: impl PgExecutor<'_>,
    provider: &str,
    event_id: &str,
    payment_id: Option<Uuid>,
    kind: &str,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "INSERT INTO payment_events (provider, event_id, payment_id, kind, received_at) \
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
    )
    .bind(provider)
    .bind(event_id)
    .bind(payment_id)
    .bind(kind)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

pub async fn payment_event_seen(
    db: impl PgExecutor<'_>,
    provider: &str,
    event_id: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM payment_events WHERE provider = $1 AND event_id = $2)",
    )
    .bind(provider)
    .bind(event_id)
    .fetch_one(db)
    .await
}

/// A tenant as people read its name: its display name, else its slug.
/// The short names of tenants, by id (for lists that show which tenant each row is).
pub async fn tenant_names(
    db: impl PgExecutor<'_>,
    ids: &[Uuid],
) -> sqlx::Result<std::collections::HashMap<Uuid, String>> {
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id, name FROM tenants WHERE id = ANY($1)")
            .bind(ids)
            .fetch_all(db)
            .await?;
    Ok(rows.into_iter().collect())
}

pub async fn tenant_label(db: impl PgExecutor<'_>, tenant_id: Uuid) -> sqlx::Result<String> {
    sqlx::query_scalar("SELECT COALESCE(display_name, name) FROM tenants WHERE id = $1")
        .bind(tenant_id)
        .fetch_one(db)
        .await
}

// ---- data: retention ----------------------------------------------------------------------------

/// How long the plan keeps message texts, in days: `Some(None)` forever, `None` no such plan.
pub async fn plan_retention(
    db: impl PgExecutor<'_>,
    plan: &str,
) -> sqlx::Result<Option<Option<i32>>> {
    sqlx::query_scalar("SELECT retention_days FROM plans WHERE name = $1")
        .bind(plan)
        .fetch_optional(db)
        .await
}

/// Every plan's retention, by name.
pub async fn plan_retentions(
    db: impl PgExecutor<'_>,
) -> sqlx::Result<std::collections::HashMap<String, Option<i32>>> {
    let rows: Vec<(String, Option<i32>)> = sqlx::query_as("SELECT name, retention_days FROM plans")
        .fetch_all(db)
        .await?;
    Ok(rows.into_iter().collect())
}

/// Sets how long the plan keeps message texts (`None`: forever).
pub async fn set_plan_retention(
    db: impl PgExecutor<'_>,
    plan: &str,
    days: Option<i32>,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE plans SET retention_days = $2 WHERE name = $1")
        .bind(plan)
        .bind(days)
        .execute(db)
        .await?;
    Ok(())
}

/// The tenants whose plan has a retention: `(tenant, days)`, by id.
pub async fn retention_tenants(db: &PgPool) -> sqlx::Result<Vec<(Uuid, i32)>> {
    sqlx::query_as(
        "SELECT t.id, p.retention_days FROM tenants t JOIN plans p ON p.name = t.plan \
         WHERE p.retention_days IS NOT NULL AND t.status <> 'deleted' ORDER BY t.id",
    )
    .fetch_all(db)
    .await
}

/// The messages a retention batch clears: `$1` the tenant, `$2` accepted before, `$3` how
/// many. Only finished messages: a message that may still be sent keeps its text. Public so
/// that a test can check its plan (it reads `messages_retention`).
macro_rules! retention_messages_sql {
    () => {
        "SELECT id FROM messages \
         WHERE tenant_id = $1 AND redacted_at IS NULL \
           AND status IN ('sent', 'delivered', 'read', 'failed', 'unknown') \
           AND created_at < $2 \
         ORDER BY created_at LIMIT $3 FOR UPDATE SKIP LOCKED"
    };
}
pub const RETENTION_MESSAGES_SQL: &str = retention_messages_sql!();

/// Clears the text (and a template's parameters, keeping its name and language) of up to
/// `limit` of the tenant's finished messages accepted before `before`. Rows another instance
/// holds are skipped. Returns how many were cleared.
pub async fn redact_messages(
    db: &PgPool,
    tenant_id: Uuid,
    before: OffsetDateTime,
    limit: i64,
    now: OffsetDateTime,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(concat!(
        "UPDATE messages SET body = '', redacted_at = $4, \
                template = CASE WHEN template IS NULL THEN NULL \
                    ELSE jsonb_build_object('name', template -> 'name', \
                                            'language', template -> 'language') END \
         WHERE id IN (",
        retention_messages_sql!(),
        ")"
    ))
    .bind(tenant_id)
    .bind(before)
    .bind(limit)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected())
}

/// The inbound messages a retention batch clears: `$1` the tenant, `$2` received before, `$3`
/// how many. An event still waiting for its delivery keeps its text. Public so that a test can
/// check its plan (it reads `tenant_events_retention`).
macro_rules! retention_inbound_sql {
    () => {
        "SELECT id FROM tenant_events \
         WHERE tenant_id = $1 AND type = 'message.received' AND redacted_at IS NULL \
           AND created_at < $2 AND status NOT IN ('pending', 'delivering') \
         ORDER BY created_at LIMIT $3 FOR UPDATE SKIP LOCKED"
    };
}
pub const RETENTION_INBOUND_SQL: &str = retention_inbound_sql!();

/// Clears the texts of up to `limit` of the tenant's inbound messages (`message.received`
/// events) received before `before`: the message's own and the one it quotes. Returns how
/// many were cleared.
pub async fn redact_inbound(
    db: &PgPool,
    tenant_id: Uuid,
    before: OffsetDateTime,
    limit: i64,
    now: OffsetDateTime,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(concat!(
        "UPDATE tenant_events SET redacted_at = $4, \
                payload = CASE \
                    WHEN jsonb_typeof(payload #> '{data,message,quoted}') = 'object' \
                    THEN jsonb_set(jsonb_set(payload, '{data,message,text}', 'null'), \
                                   '{data,message,quoted,text}', 'null') \
                    WHEN jsonb_typeof(payload #> '{data,message}') = 'object' \
                    THEN jsonb_set(payload, '{data,message,text}', 'null') \
                    ELSE payload END \
         WHERE id IN (",
        retention_inbound_sql!(),
        ")"
    ))
    .bind(tenant_id)
    .bind(before)
    .bind(limit)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected())
}

// ---- data: exports ------------------------------------------------------------------------------

/// A workspace's export, without its file.
#[derive(Debug, Clone, FromRow)]
pub struct ExportRow {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub requested_by: Option<Uuid>,
    pub requested_email: Option<String>,
    pub status: String,
    pub attempts: i32,
    pub size_bytes: Option<i64>,
    pub counts: sqlx::types::Json<serde_json::Value>,
    pub error: Option<String>,
    pub created_at: OffsetDateTime,
    pub started_at: Option<OffsetDateTime>,
    pub finished_at: Option<OffsetDateTime>,
    pub expires_at: Option<OffsetDateTime>,
    pub downloads: i32,
}

macro_rules! export_columns {
    () => {
        "id, tenant_id, requested_by, requested_email, status, attempts, size_bytes, counts, \
         error, created_at, started_at, finished_at, expires_at, downloads"
    };
}

/// Queues an export. Fails with a unique violation of `exports_one_waiting` while the tenant
/// has one queued or running.
pub async fn insert_export(
    db: impl PgExecutor<'_>,
    id: Uuid,
    tenant_id: Uuid,
    requested_by: Option<Uuid>,
    requested_email: Option<&str>,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO exports (id, tenant_id, requested_by, requested_email, status, created_at) \
         VALUES ($1, $2, $3, $4, 'queued', $5)",
    )
    .bind(id)
    .bind(tenant_id)
    .bind(requested_by)
    .bind(requested_email)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// The tenant's exports, newest first.
pub async fn list_exports(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    limit: i64,
) -> sqlx::Result<Vec<ExportRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        export_columns!(),
        " FROM exports WHERE tenant_id = $1 ORDER BY created_at DESC, id DESC LIMIT $2"
    ))
    .bind(tenant_id)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// One of the tenant's exports.
pub async fn export(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    id: Uuid,
) -> sqlx::Result<Option<ExportRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        export_columns!(),
        " FROM exports WHERE tenant_id = $1 AND id = $2"
    ))
    .bind(tenant_id)
    .bind(id)
    .fetch_optional(db)
    .await
}

/// An export a worker holds. Every write about it goes through `lease_id`.
#[derive(Debug, Clone, FromRow)]
pub struct ClaimedExport {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub lease_id: Uuid,
    pub attempts: i32,
    pub requested_email: Option<String>,
}

/// Takes the oldest export waiting to be built (or whose worker's lease ran out) until
/// `lease_until`.
pub async fn claim_export(
    db: &PgPool,
    now: OffsetDateTime,
    lease_until: OffsetDateTime,
) -> sqlx::Result<Option<ClaimedExport>> {
    sqlx::query_as(
        "UPDATE exports SET status = 'running', locked_until = $2, lease_id = gen_random_uuid(), \
                            attempts = attempts + 1, started_at = $1 \
         WHERE id = (SELECT id FROM exports \
                      WHERE status = 'queued' OR (status = 'running' AND locked_until < $1) \
                      ORDER BY created_at LIMIT 1 FOR UPDATE SKIP LOCKED) \
         RETURNING id, tenant_id, lease_id, attempts, requested_email",
    )
    .bind(now)
    .bind(lease_until)
    .fetch_optional(db)
    .await
}

/// Keeps holding the export until `lease_until`. `false`: the lease was lost.
pub async fn extend_export_lease(
    db: &PgPool,
    e: &ClaimedExport,
    lease_until: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE exports SET locked_until = $3 WHERE id = $1 AND lease_id = $2 \
         AND status = 'running'",
    )
    .bind(e.id)
    .bind(e.lease_id)
    .bind(lease_until)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// Where a finished export's file is.
pub struct ExportFile<'a> {
    /// The file itself, stored in the database.
    pub data: Option<&'a [u8]>,
    /// Its name in `data.export_dir`.
    pub path: Option<&'a str>,
    pub size_bytes: i64,
    pub counts: &'a serde_json::Value,
}

/// The export is built: ready to download until `expires_at`. `false`: the lease was lost.
pub async fn export_ready(
    conn: &mut PgConnection,
    e: &ClaimedExport,
    file: &ExportFile<'_>,
    now: OffsetDateTime,
    expires_at: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE exports SET status = 'ready', data = $3, path = $4, size_bytes = $5, \
                            counts = $6, finished_at = $7, expires_at = $8, error = NULL, \
                            locked_until = NULL, lease_id = NULL \
         WHERE id = $1 AND lease_id = $2 AND status = 'running'",
    )
    .bind(e.id)
    .bind(e.lease_id)
    .bind(file.data)
    .bind(file.path)
    .bind(file.size_bytes)
    .bind(sqlx::types::Json(file.counts))
    .bind(now)
    .bind(expires_at)
    .execute(conn)
    .await?
    .rows_affected()
        == 1)
}

/// Building the export failed: it waits for another try, or (`give_up`) is `failed`.
pub async fn export_failed(
    db: &PgPool,
    e: &ClaimedExport,
    error: &str,
    give_up: bool,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE exports SET status = CASE WHEN $4 THEN 'failed' ELSE 'queued' END, error = $3, \
                            finished_at = CASE WHEN $4 THEN $5 END, \
                            locked_until = NULL, lease_id = NULL \
         WHERE id = $1 AND lease_id = $2 AND status = 'running'",
    )
    .bind(e.id)
    .bind(e.lease_id)
    .bind(error)
    .bind(give_up)
    .bind(now)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// A ready export's file, while it has not expired, counted as one download: `(data, path)`.
/// `None`: no such export, or it is not ready, or it expired.
pub async fn take_export_file(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<Option<(Option<Vec<u8>>, Option<String>)>> {
    sqlx::query_as(
        "UPDATE exports SET downloads = downloads + 1 \
         WHERE tenant_id = $1 AND id = $2 AND status = 'ready' AND expires_at > $3 \
         RETURNING data, path",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(now)
    .fetch_optional(db)
    .await
}

/// Up to `limit` ready exports past their end, now `expired` with their data gone: `(id,
/// file name in data.export_dir)` so that the caller deletes the files.
pub async fn expire_exports(
    db: &PgPool,
    now: OffsetDateTime,
    limit: i64,
) -> sqlx::Result<Vec<(Uuid, Option<String>)>> {
    sqlx::query_as(
        "UPDATE exports SET status = 'expired', data = NULL \
         WHERE id IN (SELECT id FROM exports WHERE status = 'ready' AND expires_at <= $1 \
                      ORDER BY expires_at LIMIT $2 FOR UPDATE SKIP LOCKED) \
         RETURNING id, path",
    )
    .bind(now)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// The files of the tenant's exports in `data.export_dir`, to delete with the tenant.
pub async fn tenant_export_paths(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT path FROM exports WHERE tenant_id = $1 AND path IS NOT NULL ORDER BY id",
    )
    .bind(tenant_id)
    .fetch_all(db)
    .await
}

/// A row of an export file and where the next page starts.
pub type ExportLine = (OffsetDateTime, Uuid, serde_json::Value);

/// Up to `limit` of the tenant's messages after `after` (`created_at`, `id`), oldest first,
/// each as one JSON object with its sends.
pub async fn export_messages_page(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    after: Option<(OffsetDateTime, Uuid)>,
    limit: i64,
) -> sqlx::Result<Vec<ExportLine>> {
    let (at, id) = after.unzip();
    sqlx::query_as(
        "SELECT m.created_at, m.id, jsonb_build_object( \
             'type', 'message', 'id', m.id, 'status', m.status, 'to', m.recipient, \
             'text', CASE WHEN m.template IS NULL THEN m.body END, 'template', m.template, \
             'text_removed_at', m.redacted_at, 'pool', m.pool, 'session_id', m.session_id, \
             'requested_session_id', m.requested_session_id, 'attempts', m.attempts, \
             'provider_message_id', m.provider_message_id, 'error', m.last_error, \
             'idempotency_key', m.idempotency_key, 'created_at', m.created_at, \
             'updated_at', m.updated_at, 'sent_at', m.sent_at, 'expires_at', m.expires_at, \
             'sends', (SELECT COALESCE(jsonb_agg(jsonb_build_object( \
                           'session_id', a.session_id, 'started_at', a.started_at, \
                           'finished_at', a.finished_at, 'outcome', a.outcome, \
                           'http_status', a.http_status, 'detail', a.detail) ORDER BY a.id), \
                           '[]'::jsonb) \
                       FROM message_attempts a WHERE a.message_id = m.id)) \
         FROM messages m \
         WHERE m.tenant_id = $1 \
           AND ($2::timestamptz IS NULL OR (m.created_at, m.id) > ($2, $3)) \
         ORDER BY m.created_at, m.id LIMIT $4",
    )
    .bind(tenant_id)
    .bind(at)
    .bind(id)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Up to `limit` of the tenant's webhook events after `after`, oldest first, as JSON.
pub async fn export_events_page(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    after: Option<(OffsetDateTime, Uuid)>,
    limit: i64,
) -> sqlx::Result<Vec<ExportLine>> {
    let (at, id) = after.unzip();
    sqlx::query_as(
        "SELECT e.created_at, e.id, jsonb_build_object( \
             'type', 'event', 'id', e.id, 'event', e.type, 'message_id', e.message_id, \
             'payload', e.payload, 'status', e.status, 'attempts', e.attempts, \
             'replays', e.replays, 'created_at', e.created_at, 'delivered_at', e.delivered_at, \
             'text_removed_at', e.redacted_at) \
         FROM tenant_events e \
         WHERE e.tenant_id = $1 \
           AND ($2::timestamptz IS NULL OR (e.created_at, e.id) > ($2, $3)) \
         ORDER BY e.created_at, e.id LIMIT $4",
    )
    .bind(tenant_id)
    .bind(at)
    .bind(id)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Up to `limit` of the tenant's audit records after the id `after`, oldest first, as JSON.
pub async fn export_audit_page(
    db: impl PgExecutor<'_>,
    tenant_id: Uuid,
    after: i64,
    limit: i64,
) -> sqlx::Result<Vec<(i64, serde_json::Value)>> {
    sqlx::query_as(
        "SELECT a.id, jsonb_build_object( \
             'type', 'audit', 'id', a.id, 'at', a.at, 'actor_type', a.actor_type, \
             'actor_id', a.actor_id, 'actor_name', a.actor_name, 'action', a.action, \
             'target_type', a.target_type, 'target_id', a.target_id, 'detail', a.detail, \
             'ip', a.ip, 'request_id', a.request_id) \
         FROM audit_log a WHERE a.tenant_id = $1 AND a.id > $2 ORDER BY a.id LIMIT $3",
    )
    .bind(tenant_id)
    .bind(after)
    .bind(limit)
    .fetch_all(db)
    .await
}

// ---- data: deleting a workspace -----------------------------------------------------------------

/// A workspace waiting to be deleted.
#[derive(Debug, Clone, FromRow)]
pub struct DeletionRow {
    pub tenant_id: Uuid,
    pub requested_at: OffsetDateTime,
    pub requested_by_type: String,
    pub requested_by_id: Option<String>,
    pub requested_by_name: Option<String>,
    pub status_before: String,
    pub status_reason_before: Option<String>,
    pub purge_at: OffsetDateTime,
    pub purge_started_at: Option<OffsetDateTime>,
}

macro_rules! deletion_columns {
    () => {
        "d.tenant_id, d.requested_at, d.requested_by_type, d.requested_by_id, \
         d.requested_by_name, d.status_before, d.status_reason_before, d.purge_at, \
         d.purge_started_at"
    };
}

/// What [`insert_deletion`] records.
pub struct NewDeletion<'a> {
    pub tenant_id: Uuid,
    pub requested_by_type: &'a str,
    pub requested_by_id: Option<&'a str>,
    pub requested_by_name: Option<&'a str>,
    pub status_before: &'a str,
    pub status_reason_before: Option<&'a str>,
    pub purge_at: OffsetDateTime,
    pub now: OffsetDateTime,
}

pub async fn insert_deletion(conn: &mut PgConnection, d: &NewDeletion<'_>) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO workspace_deletions (tenant_id, requested_at, requested_by_type, \
                requested_by_id, requested_by_name, status_before, status_reason_before, \
                purge_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(d.tenant_id)
    .bind(d.now)
    .bind(d.requested_by_type)
    .bind(d.requested_by_id)
    .bind(d.requested_by_name)
    .bind(d.status_before)
    .bind(d.status_reason_before)
    .bind(d.purge_at)
    .execute(conn)
    .await?;
    Ok(())
}

/// The tenant's deletion, locked for the transaction.
pub async fn lock_deletion(
    conn: &mut PgConnection,
    tenant_id: Uuid,
) -> sqlx::Result<Option<DeletionRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        deletion_columns!(),
        " FROM workspace_deletions d WHERE d.tenant_id = $1 FOR UPDATE"
    ))
    .bind(tenant_id)
    .fetch_optional(conn)
    .await
}

/// The tenant's deletion, locked for the transaction unless another one holds it (`None`
/// then, as when there is none).
pub async fn try_lock_deletion(
    conn: &mut PgConnection,
    tenant_id: Uuid,
) -> sqlx::Result<Option<DeletionRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        deletion_columns!(),
        " FROM workspace_deletions d WHERE d.tenant_id = $1 FOR UPDATE SKIP LOCKED"
    ))
    .bind(tenant_id)
    .fetch_optional(conn)
    .await
}

pub async fn delete_deletion(conn: &mut PgConnection, tenant_id: Uuid) -> sqlx::Result<bool> {
    Ok(
        sqlx::query("DELETE FROM workspace_deletions WHERE tenant_id = $1")
            .bind(tenant_id)
            .execute(conn)
            .await?
            .rows_affected()
            == 1,
    )
}

pub async fn mark_purge_started(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE workspace_deletions SET purge_started_at = $2 \
         WHERE tenant_id = $1 AND purge_started_at IS NULL",
    )
    .bind(tenant_id)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

/// A deletion as the Console lists it.
#[derive(Debug, Clone, FromRow)]
pub struct DeletionListRow {
    #[sqlx(flatten)]
    pub deletion: DeletionRow,
    pub name: String,
    pub display_name: Option<String>,
}

/// Every pending deletion, the soonest first.
pub async fn list_deletions(db: impl PgExecutor<'_>) -> sqlx::Result<Vec<DeletionListRow>> {
    sqlx::query_as(concat!(
        "SELECT ",
        deletion_columns!(),
        ", t.name, t.display_name FROM workspace_deletions d \
           JOIN tenants t ON t.id = d.tenant_id ORDER BY d.purge_at, d.tenant_id"
    ))
    .fetch_all(db)
    .await
}

/// Tenants whose grace period ended by `now`, the longest waiting first.
pub async fn due_purges(db: &PgPool, now: OffsetDateTime, limit: i64) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT tenant_id FROM workspace_deletions WHERE purge_at <= $1 \
         ORDER BY purge_at, tenant_id LIMIT $2",
    )
    .bind(now)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Deletes up to `limit` rows of the tenant's biggest tables: messages (with their attempts
/// and events), then events, then audit records, one kind per call. Returns how many went: 0
/// when none of them is left.
pub async fn purge_batch(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    limit: i64,
) -> sqlx::Result<u64> {
    // Before the messages, whose deletion would otherwise look for these one by one.
    sqlx::query("DELETE FROM recent_requests WHERE tenant_id = $1")
        .bind(tenant_id)
        .execute(&mut *conn)
        .await?;
    for sql in [
        "DELETE FROM messages WHERE id IN (SELECT id FROM messages WHERE tenant_id = $1 \
         ORDER BY created_at DESC, id DESC LIMIT $2)",
        "DELETE FROM tenant_events WHERE id IN (SELECT id FROM tenant_events \
         WHERE tenant_id = $1 ORDER BY created_at DESC, id DESC LIMIT $2)",
        "DELETE FROM audit_log WHERE id IN (SELECT id FROM audit_log WHERE tenant_id = $1 \
         ORDER BY id DESC LIMIT $2)",
    ] {
        let n = sqlx::query(sql)
            .bind(tenant_id)
            .bind(limit)
            .execute(&mut *conn)
            .await?
            .rows_affected();
        if n > 0 {
            return Ok(n);
        }
    }
    Ok(0)
}

/// What [`purge_tenant`] left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purged {
    /// The tenant had no invoice or payment: it is gone, row and all.
    Deleted,
    /// Its invoices, payments and refunds stay for the law, on a stub of the tenant (status
    /// `deleted`, renamed, no members, nothing else).
    Stub,
    NoSuchTenant,
}

/// Deletes everything of the tenant except its invoices, payments and refunds, and the
/// tenant itself unless those exist (then it becomes a stub that holds only them). Its
/// sessions must have been given up already. Unbounded: the purge job empties the big tables
/// in batches ([`purge_batch`]) first.
pub async fn purge_tenant(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<Purged> {
    let billed: Option<bool> = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM invoices WHERE tenant_id = $1) \
             OR EXISTS (SELECT 1 FROM payments WHERE tenant_id = $1) \
         FROM tenants WHERE id = $1 FOR UPDATE",
    )
    .bind(tenant_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(billed) = billed else {
        return Ok(Purged::NoSuchTenant);
    };
    sqlx::query("DELETE FROM recent_requests WHERE tenant_id = $1")
        .bind(tenant_id)
        .execute(&mut *conn)
        .await?;
    if !billed {
        sqlx::query("DELETE FROM tenants WHERE id = $1")
            .bind(tenant_id)
            .execute(&mut *conn)
            .await?;
        return Ok(Purged::Deleted);
    }
    // Every table that belongs to a tenant but the billing records. A test checks that this
    // list leaves nothing else behind.
    for sql in [
        "DELETE FROM messages WHERE tenant_id = $1",
        "DELETE FROM tenant_events WHERE tenant_id = $1",
        "DELETE FROM audit_log WHERE tenant_id = $1",
        "DELETE FROM api_keys WHERE tenant_id = $1",
        "DELETE FROM contacts WHERE tenant_id = $1",
        "DELETE FROM tenant_usage WHERE tenant_id = $1",
        "DELETE FROM webhook_endpoints WHERE tenant_id = $1",
        "DELETE FROM session_provisions WHERE tenant_id = $1",
        "DELETE FROM memberships WHERE tenant_id = $1",
        "DELETE FROM invitations WHERE tenant_id = $1",
        "DELETE FROM message_stats_daily WHERE tenant_id = $1",
        "DELETE FROM subscriptions WHERE tenant_id = $1",
        "DELETE FROM exports WHERE tenant_id = $1",
        "DELETE FROM workspace_deletions WHERE tenant_id = $1",
        "DELETE FROM tenant_event_deliveries WHERE tenant_id = $1",
    ] {
        sqlx::query(sql).bind(tenant_id).execute(&mut *conn).await?;
    }
    sqlx::query(
        "UPDATE tenants SET name = 'deleted-' || replace(id::text, '-', ''), \
                            display_name = NULL, plan = 'default', status = 'deleted', \
                            status_reason = NULL, status_changed_at = $2 \
         WHERE id = $1",
    )
    .bind(tenant_id)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(Purged::Stub)
}

// ---- data: deleting an account ------------------------------------------------------------------

/// Deletes a user and, by their foreign keys, their logins, tokens, recovery codes and
/// memberships. Invitations they sent stay, without them.
pub async fn delete_user(conn: &mut PgConnection, user_id: Uuid) -> sqlx::Result<bool> {
    Ok(sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user_id)
        .execute(conn)
        .await?
        .rows_affected()
        == 1)
}

/// The e-mail address of the workspace's owner.
pub async fn owner_email(db: impl PgExecutor<'_>, tenant_id: Uuid) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT u.email FROM memberships m JOIN users u ON u.id = m.user_id \
         WHERE m.tenant_id = $1 AND m.role = 'owner'",
    )
    .bind(tenant_id)
    .fetch_optional(db)
    .await
}

/// The workspaces a user is a member of, with the role: `(tenant, role)`.
pub async fn user_memberships(
    db: impl PgExecutor<'_>,
    user_id: Uuid,
) -> sqlx::Result<Vec<(Uuid, String)>> {
    sqlx::query_as("SELECT tenant_id, role FROM memberships WHERE user_id = $1 ORDER BY tenant_id")
        .bind(user_id)
        .fetch_all(db)
        .await
}

// ---- backups ----------------------------------------------------------------------------------
// Written by the backup service (ops/backup/msgproxy-backup); msgproxy only reads them.

/// A job of the backup service: the daily backup, or a test restore.
#[derive(Debug, Clone, PartialEq, Eq, FromRow, serde::Serialize)]
pub struct BackupRun {
    pub id: i64,
    /// `backup` (a base backup, a dump and the retention) or `verify` (a test restore).
    pub kind: String,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub finished_at: OffsetDateTime,
    pub ok: bool,
    pub cluster: Option<String>,
    pub base_name: Option<String>,
    pub dump_name: Option<String>,
    pub dump_bytes: Option<i64>,
    pub detail: Option<String>,
}

macro_rules! backup_runs {
    ($rest:literal) => {
        concat!(
            "SELECT id, kind, started_at, finished_at, ok, cluster, base_name, dump_name, \
                    dump_bytes, detail FROM backup_runs ",
            $rest
        )
    };
}

/// The newest jobs, newest first.
pub async fn backup_runs(db: &PgPool, limit: i64) -> sqlx::Result<Vec<BackupRun>> {
    sqlx::query_as(backup_runs!("ORDER BY finished_at DESC, id DESC LIMIT $1"))
        .bind(limit)
        .fetch_all(db)
        .await
}

/// The newest job of a kind; with `ok`, the newest that went that way.
pub async fn newest_backup_run(
    db: &PgPool,
    kind: &str,
    ok: Option<bool>,
) -> sqlx::Result<Option<BackupRun>> {
    sqlx::query_as(backup_runs!(
        "WHERE kind = $1 AND ($2::boolean IS NULL OR ok = $2) \
         ORDER BY finished_at DESC, id DESC LIMIT 1"
    ))
    .bind(kind)
    .bind(ok)
    .fetch_optional(db)
    .await
}

/// The oldest successful backup of a cluster that finished at or after `since`.
pub async fn oldest_backup_since(
    db: &PgPool,
    cluster: &str,
    since: OffsetDateTime,
) -> sqlx::Result<Option<BackupRun>> {
    sqlx::query_as(backup_runs!(
        "WHERE kind = 'backup' AND ok AND cluster = $1 AND finished_at >= $2 \
         ORDER BY finished_at, id LIMIT 1"
    ))
    .bind(cluster)
    .bind(since)
    .fetch_optional(db)
    .await
}

/// The backup service as it last described itself.
#[derive(Debug, Clone, PartialEq, Eq, FromRow, serde::Serialize)]
pub struct BackupService {
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    pub bucket: String,
    pub keep_days: i32,
    pub backup_at: String,
    pub verify_day: i32,
    pub verify_possible: bool,
    pub heartbeat: bool,
    pub check_ok: Option<bool>,
    pub check_detail: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub check_at: Option<OffsetDateTime>,
}

pub async fn backup_service(db: &PgPool) -> sqlx::Result<Option<BackupService>> {
    sqlx::query_as(
        "SELECT started_at, bucket, keep_days, backup_at, verify_day, verify_possible, heartbeat, \
                check_ok, check_detail, check_at \
         FROM backup_service",
    )
    .fetch_optional(db)
    .await
}

/// PostgreSQL's WAL archiver (`pg_stat_archiver`), and the size of msgproxy's database.
#[derive(Debug, Clone, PartialEq, Eq, FromRow, serde::Serialize)]
pub struct Archiver {
    /// `archive_mode`: `on` when PostgreSQL hands each WAL segment to the backups.
    pub mode: String,
    pub archived_count: i64,
    pub last_archived_wal: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_archived_at: Option<OffsetDateTime>,
    pub failed_count: i64,
    pub last_failed_wal: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_failed_at: Option<OffsetDateTime>,
    #[serde(skip)]
    pub database_bytes: i64,
}

pub async fn archiver(db: &PgPool) -> sqlx::Result<Archiver> {
    sqlx::query_as(
        "SELECT current_setting('archive_mode') AS mode, archived_count, last_archived_wal, \
                last_archived_time AS last_archived_at, failed_count, last_failed_wal, \
                last_failed_time AS last_failed_at, \
                pg_database_size(current_database()) AS database_bytes \
         FROM pg_stat_archiver",
    )
    .fetch_one(db)
    .await
}

/// A backup asked for in the Console.
#[derive(Debug, Clone, PartialEq, Eq, FromRow, serde::Serialize)]
pub struct BackupRequest {
    pub id: i64,
    #[serde(with = "time::serde::rfc3339")]
    pub requested_at: OffsetDateTime,
    pub requested_by_name: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub started_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub finished_at: Option<OffsetDateTime>,
    pub ok: Option<bool>,
    pub run_id: Option<i64>,
    pub detail: Option<String>,
}

macro_rules! backup_requests {
    ($rest:literal) => {
        concat!(
            "SELECT id, requested_at, requested_by_name, started_at, finished_at, ok, run_id, \
                    detail FROM backup_requests ",
            $rest
        )
    };
}

/// The newest backup asked for in the Console.
pub async fn newest_backup_request(db: &PgPool) -> sqlx::Result<Option<BackupRequest>> {
    sqlx::query_as(backup_requests!("ORDER BY id DESC LIMIT 1"))
        .fetch_optional(db)
        .await
}

/// Ends requests the backup service never took (`waited` after they were made) or never
/// finished (`ran` after it took them): it was not running, or it restarted.
pub async fn abandon_backup_requests(
    conn: &mut PgConnection,
    now: OffsetDateTime,
    waited: time::Duration,
    ran: time::Duration,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "UPDATE backup_requests SET finished_at = $1, ok = false, \
                detail = CASE WHEN started_at IS NULL \
                              THEN 'the backup service did not take it' \
                              ELSE 'the backup service did not finish it' END \
         WHERE finished_at IS NULL \
           AND ((started_at IS NULL AND requested_at < $1 - $2::interval) \
                OR started_at < $1 - $3::interval)",
    )
    .bind(now)
    .bind(waited)
    .bind(ran)
    .execute(conn)
    .await?
    .rows_affected())
}

/// Asks the backup service for a backup. `None`: one is already asked for and not finished
/// (`backup_requests_one_open`).
pub async fn request_backup(
    conn: &mut PgConnection,
    now: OffsetDateTime,
    by_id: Option<&str>,
    by_name: Option<&str>,
) -> sqlx::Result<Option<BackupRequest>> {
    sqlx::query_as(
        "INSERT INTO backup_requests (requested_at, requested_by_id, requested_by_name) \
         VALUES ($1, $2, $3) ON CONFLICT DO NOTHING \
         RETURNING id, requested_at, requested_by_name, started_at, finished_at, ok, run_id, \
                   detail",
    )
    .bind(now)
    .bind(by_id)
    .bind(by_name)
    .fetch_optional(conn)
    .await
}

/// An ok backup that finished after `at`.
pub async fn backed_up_since(db: &PgPool, at: OffsetDateTime) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM backup_runs WHERE kind = 'backup' AND ok AND finished_at > $1)",
    )
    .bind(at)
    .fetch_one(db)
    .await
}

/// The newest restore (`msgproxy after-restore`) in the audit log (index `audit_log_restores`).
pub const LAST_RESTORE_SQL: &str = "SELECT id, at, tenant_id, actor_type, actor_id, actor_name, \
        action, target_type, target_id, detail, ip, request_id FROM audit_log \
        WHERE action = 'database.after_restore' ORDER BY id DESC LIMIT 1";
/// The newest review of a restore, in the Console.
pub const LAST_RESTORE_REVIEW_SQL: &str = "SELECT id, at, tenant_id, actor_type, actor_id, \
        actor_name, action, target_type, target_id, detail, ip, request_id FROM audit_log \
        WHERE action = 'database.restore_reviewed' ORDER BY id DESC LIMIT 1";

pub async fn last_restore(db: &PgPool) -> sqlx::Result<Option<AuditRow>> {
    sqlx::query_as(LAST_RESTORE_SQL).fetch_optional(db).await
}

pub async fn last_restore_review(db: &PgPool) -> sqlx::Result<Option<AuditRow>> {
    sqlx::query_as(LAST_RESTORE_REVIEW_SQL)
        .fetch_optional(db)
        .await
}
