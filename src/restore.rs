//! After the database was restored from a backup (`msgproxy after-restore`).
//!
//! A backup is older than the moment it replaces. Every message that was `queued` or `sending`
//! in the backup may have been sent after the backup was taken, and its sending (and its
//! receipts) is lost with the rest of that time. Sending it again could deliver it twice, and
//! OpenWA's idempotency key does not cover another session, or the Cloud API at all. So each of
//! them ends `unknown`, with an event for the tenant's endpoint, and is never sent again.
//!
//! What was undone in that time is done again as well: a login that was ended would work
//! again, so every login ends, and so does every unused password-reset link.
//!
//! Run it with every msgproxy stopped, after the restore and before `serve`
//! (docs/operations.md, "Backups and restore").

use time::OffsetDateTime;
use uuid::Uuid;

use crate::audit::{Actor, Record};
use crate::{events, store};

/// What a restored message's `error` says.
pub const RESTORED: &str =
    "restored from a backup: it may have been sent after the backup was taken";

/// What the restored database holds, and what `settle` changes or changed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    /// Messages `queued` or `sending`: they end `unknown`.
    pub messages: u64,
    /// Workspaces those messages belong to.
    pub tenants: u64,
    /// Logins (App and Console): they end.
    pub logins: u64,
    /// The newest message, audit record and payment in the database: roughly where the backup
    /// ends. What happened after these is not in it.
    pub last_message: Option<OffsetDateTime>,
    pub last_audit: Option<OffsetDateTime>,
    pub last_payment: Option<OffsetDateTime>,
}

/// What `settle` would do, changing nothing.
pub async fn preview(db: &sqlx::PgPool) -> sqlx::Result<Report> {
    let (messages, tenants): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT tenant_id) FROM messages \
         WHERE status IN ('queued', 'sending')",
    )
    .fetch_one(db)
    .await?;
    let logins: i64 = sqlx::query_scalar("SELECT count(*) FROM user_sessions")
        .fetch_one(db)
        .await?;
    let mut report = Report {
        messages: u64::try_from(messages).unwrap_or_default(),
        tenants: u64::try_from(tenants).unwrap_or_default(),
        logins: u64::try_from(logins).unwrap_or_default(),
        ..Report::default()
    };
    (report.last_message, report.last_audit, report.last_payment) = sqlx::query_as(
        "SELECT (SELECT max(created_at) FROM messages), (SELECT max(at) FROM audit_log), \
                (SELECT max(created_at) FROM payments)",
    )
    .fetch_one(db)
    .await?;
    Ok(report)
}

/// Ends every `queued` or `sending` message as `unknown` (with its event), ends every login and
/// every unused password-reset link, and records it in the audit log: one transaction. Then
/// recounts the dashboard's daily counts of the days those messages were made.
pub async fn settle(
    db: &sqlx::PgPool,
    operator: &Actor,
    now: OffsetDateTime,
) -> sqlx::Result<Report> {
    let mut report = preview(db).await?;
    let mut tx = db.begin().await?;
    let settled: Vec<(Uuid, Uuid, OffsetDateTime)> = sqlx::query_as(
        "UPDATE messages SET status = 'unknown', last_error = $1, locked_until = NULL, \
                             lease_id = NULL, updated_at = $2 \
         WHERE status IN ('queued', 'sending') \
         RETURNING tenant_id, id, created_at",
    )
    .bind(RESTORED)
    .bind(now)
    .fetch_all(&mut *tx)
    .await?;
    for (tenant_id, id, _) in &settled {
        events::message_changed(&mut tx, *tenant_id, *id, "message.unknown", now).await?;
    }
    let logins = sqlx::query("DELETE FROM user_sessions")
        .execute(&mut *tx)
        .await?
        .rows_affected();
    sqlx::query("DELETE FROM login_challenges")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM email_tokens WHERE kind = 'reset_password' AND used_at IS NULL")
        .execute(&mut *tx)
        .await?;
    let mut per_tenant: std::collections::BTreeMap<Uuid, u64> = Default::default();
    for (tenant_id, _, _) in &settled {
        *per_tenant.entry(*tenant_id).or_default() += 1;
    }
    report.messages = settled.len() as u64;
    report.tenants = per_tenant.len() as u64;
    report.logins = logins;
    // Roughly where the backup ends: what happened after it is not in the database.
    let data_until = [report.last_message, report.last_audit, report.last_payment]
        .into_iter()
        .flatten()
        .max()
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        });
    Record {
        actor: operator,
        tenant_id: None,
        action: "database.after_restore",
        target: None,
        detail: serde_json::json!({
            "messages_unknown": report.messages,
            "tenants": report.tenants,
            "logins_ended": report.logins,
            "data_until": data_until,
            "per_tenant": per_tenant,
        }),
        ip: None,
        request_id: None,
        at: now,
    }
    .write(&mut *tx)
    .await?;
    tx.commit().await?;

    // The daily counts are recounted every minute for the last few days only; these messages
    // can be older (a backup restored days later). Best effort: `serve` recounts the recent
    // days anyway, and `msgproxy stats recount` can be run by hand.
    if let Some(oldest) = settled.iter().map(|(_, _, created)| *created).min() {
        let _ = store::recount_message_stats(db, oldest.date(), now).await?;
    }
    Ok(report)
}
