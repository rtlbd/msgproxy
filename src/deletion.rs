//! Deleting a workspace (phase 5 of `docs/dashboard.md`). Reference: `docs/app-api.md#data`,
//! `docs/operations.md#data`.
//!
//! 1. The owner asks, typing the workspace's name ([`request`]). In one transaction: the
//!    tenant's status becomes `deleting` (new messages are refused, `409 workspace_deleting`),
//!    its numbers are given up ([`ops::release_numbers`]: those it created are deleted on their
//!    nodes by the existing delete path, those an operator assigned are unassigned), so nothing
//!    waiting is sent either, and the deletion is recorded with the end of its grace period
//!    (`data.deletion_grace_days`) and an audit record. The owner gets an e-mail.
//! 2. Until the grace period ends the owner, or an operator in the Console, can cancel it
//!    ([`cancel`]): the tenant gets back the standing it had. Its numbers do not come back:
//!    they are linked again.
//! 3. Then the purge job ([`purge_due`]) removes its data in batches, and finally the tenant
//!    ([`store::purge_tenant`]): its invoices, payments and refunds stay, on a stub of the
//!    tenant (`deleted`, renamed, nothing else), as the law requires them to be kept.
//!
//! Safe with several instances: a purge holds the deletion's row lock (`SKIP LOCKED`), and a
//! cancellation takes the same lock and is refused once the grace period has ended, so a
//! purge that has begun is never cancelled half way.

use serde::Serialize;
use serde_json::json;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::audit::Actor;
use crate::error::ApiError;
use crate::mail;
use crate::ops::{self, Who};
use crate::state::AppState;
use crate::store::{self, DeletionRow};

/// The audit log's actor for what the purge does on its own.
pub const COMPONENT: &str = "data";
/// Deletions one purge run looks at.
const PURGE_TENANTS: i64 = 20;

/// A deletion as the App and the Console show it.
#[derive(Debug, Clone, Serialize)]
pub struct DeletionView {
    pub tenant_id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    pub requested_at: OffsetDateTime,
    /// Who asked: `{ "type": "user", "id": …, "name": e-mail }`.
    pub requested_by: serde_json::Value,
    /// When the data goes; until then the deletion can be cancelled.
    #[serde(with = "time::serde::rfc3339")]
    pub purge_at: OffsetDateTime,
    /// The purge has begun: it can no longer be cancelled.
    pub purging: bool,
    /// The standing the workspace gets back if the deletion is cancelled.
    pub status_before: String,
}

impl DeletionView {
    pub fn new(d: &DeletionRow, now: OffsetDateTime) -> Self {
        Self {
            tenant_id: d.tenant_id,
            requested_at: d.requested_at,
            requested_by: json!({
                "type": d.requested_by_type,
                "id": d.requested_by_id,
                "name": d.requested_by_name,
            }),
            purge_at: d.purge_at,
            purging: d.purge_started_at.is_some() || d.purge_at <= now,
            status_before: d.status_before.clone(),
        }
    }
}

fn date_text(at: OffsetDateTime) -> String {
    at.format(&Rfc3339).unwrap_or_default()
}

/// The App's page of the workspace's data, where a deletion is cancelled.
fn data_link(state: &AppState, tenant_id: Uuid) -> String {
    format!(
        "{}/w/{tenant_id}/data",
        state.config.app.url.as_deref().unwrap_or_default()
    )
}

/// What [`request`] did.
#[derive(Debug, Clone, Serialize)]
pub struct Requested {
    pub deletion: DeletionView,
    pub numbers: ops::ReleasedNumbers,
}

/// Starts deleting a workspace, as described in the module docs. `confirm` must be its name.
/// The caller has checked that `who` may (the owner, in `tx` with the membership locked).
pub async fn request(
    tx: &mut sqlx::PgConnection,
    state: &AppState,
    who: Who<'_>,
    tenant_id: Uuid,
    confirm: &str,
    now: OffsetDateTime,
) -> Result<Requested, ApiError> {
    let (name, status) = store::lock_tenant_status(&mut *tx, tenant_id)
        .await?
        .ok_or(ApiError::NotFound(crate::app_api::NO_WORKSPACE))?;
    if confirm.trim() != name {
        return Err(ApiError::invalid(
            "confirmation",
            format!("type the workspace's name, {name:?}, to confirm"),
        ));
    }
    match status.as_str() {
        "deleting" => {
            return Err(ApiError::conflict(
                "workspace_deleting",
                "the workspace is already being deleted",
            ));
        }
        "deleted" => return Err(ApiError::NotFound(crate::app_api::NO_WORKSPACE)),
        _ => {}
    }
    let (_, reason_before) = store::tenant_standing(&mut *tx, tenant_id).await?;
    let purge_at = now + time::Duration::days(state.config.data.deletion_grace_days);
    let (actor_type, actor_id, actor_name) = who.actor.columns();
    store::insert_deletion(
        &mut *tx,
        &store::NewDeletion {
            tenant_id,
            requested_by_type: actor_type,
            requested_by_id: actor_id.as_deref(),
            requested_by_name: actor_name,
            status_before: &status,
            status_reason_before: reason_before.as_deref(),
            purge_at,
            now,
        },
    )
    .await?;
    store::set_tenant_status(
        &mut *tx,
        tenant_id,
        "deleting",
        Some("the workspace is being deleted"),
        now,
    )
    .await?;
    let numbers = ops::release_numbers(&mut *tx, tenant_id, now).await?;
    let target = tenant_id.to_string();
    who.record(
        Some(tenant_id),
        "workspace.delete",
        Some(("workspace", &target)),
        json!({
            "name": name,
            "purge_at": date_text(purge_at),
            "status_before": status,
            "numbers_deleted": numbers.deleted,
            "numbers_unassigned": numbers.unassigned,
        }),
        now,
    )
    .write(&mut *tx)
    .await?;
    if let Some(owner) = store::owner_email(&mut *tx, tenant_id).await? {
        let label = store::tenant_label(&mut *tx, tenant_id).await?;
        let email =
            mail::workspace_deleting(&label, &date_text(purge_at), &data_link(state, tenant_id));
        store::enqueue_email(&mut *tx, &owner, &email.subject, &email.body, now).await?;
    }
    let deletion = store::lock_deletion(&mut *tx, tenant_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the deletion just recorded is gone"))?;
    Ok(Requested {
        deletion: DeletionView::new(&deletion, now),
        numbers,
    })
}

/// Cancels a workspace's deletion during its grace period: it gets back the standing it had
/// (`active`, or `suspended` with the reason it had). Its numbers stay given up.
pub async fn cancel(
    tx: &mut sqlx::PgConnection,
    state: &AppState,
    who: Who<'_>,
    tenant_id: Uuid,
    now: OffsetDateTime,
) -> Result<(), ApiError> {
    let Some(d) = store::lock_deletion(&mut *tx, tenant_id).await? else {
        return Err(ApiError::conflict(
            "not_deleting",
            "the workspace is not being deleted",
        ));
    };
    if d.purge_started_at.is_some() || d.purge_at <= now {
        return Err(ApiError::conflict(
            "purge_started",
            "the grace period has ended: the workspace's data is being removed",
        ));
    }
    store::set_tenant_status(
        &mut *tx,
        tenant_id,
        &d.status_before,
        d.status_reason_before.as_deref(),
        now,
    )
    .await?;
    store::delete_deletion(&mut *tx, tenant_id).await?;
    let target = tenant_id.to_string();
    who.record(
        Some(tenant_id),
        "workspace.delete_cancel",
        Some(("workspace", &target)),
        json!({ "status": d.status_before, "purge_at": date_text(d.purge_at) }),
        now,
    )
    .write(&mut *tx)
    .await?;
    if let Some(owner) = store::owner_email(&mut *tx, tenant_id).await? {
        let label = store::tenant_label(&mut *tx, tenant_id).await?;
        let email = mail::workspace_deletion_cancelled(&label, &data_link(state, tenant_id));
        store::enqueue_email(&mut *tx, &owner, &email.subject, &email.body, now).await?;
    }
    Ok(())
}

/// What one purge run did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PurgeReport {
    /// Rows removed in batches.
    pub rows: u64,
    /// Tenants gone (or left as a stub with their billing records).
    pub finished: usize,
}

/// Removes the data of workspaces whose grace period has ended, at most
/// `data.purge_max_batches` statements of `data.purge_batch` rows, then the tenants
/// themselves. Safe with several instances.
pub async fn purge_due(state: &AppState, now: OffsetDateTime) -> anyhow::Result<PurgeReport> {
    let cfg = &state.config.data;
    let mut report = PurgeReport::default();
    let mut budget = cfg.purge_max_batches;
    for tenant_id in store::due_purges(&state.db, now, PURGE_TENANTS).await? {
        while budget > 0 {
            budget -= 1;
            let mut tx = state.db.begin().await?;
            let Some(d) = store::try_lock_deletion(&mut tx, tenant_id).await? else {
                break; // another instance holds it, or it is done
            };
            if d.purge_at > now {
                break; // cancelled and asked again since
            }
            store::mark_purge_started(&mut tx, tenant_id, now).await?;
            let rows = store::purge_batch(&mut tx, tenant_id, cfg.purge_batch).await?;
            if rows > 0 {
                tx.commit().await?;
                report.rows += rows;
                continue;
            }
            // Nothing big is left: the rest, and the tenant, in one go.
            ops::release_numbers(&mut tx, tenant_id, now).await?;
            let files = store::tenant_export_paths(&mut *tx, tenant_id).await?;
            let (name, _) = store::lock_tenant_status(&mut tx, tenant_id)
                .await?
                .unwrap_or_default();
            let purged = store::purge_tenant(&mut tx, tenant_id, now).await?;
            let actor = Actor::System {
                component: COMPONENT,
            };
            let target = tenant_id.to_string();
            Who::cli(&actor)
                .record(
                    None,
                    "workspace.purge",
                    Some(("workspace", &target)),
                    json!({
                        "name": name,
                        "requested_at": date_text(d.requested_at),
                        "billing_kept": purged == store::Purged::Stub,
                    }),
                    now,
                )
                .write(&mut *tx)
                .await?;
            tx.commit().await?;
            crate::exports::remove_files(cfg.export_dir.as_deref(), &files).await;
            report.finished += 1;
            break;
        }
        if budget == 0 {
            break;
        }
    }
    Ok(report)
}
