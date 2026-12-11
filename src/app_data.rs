//! The App's data pages, `/app/v1/workspaces/{id}/…`: the workspace's retention, its exports
//! and its deletion. Reference: `docs/app-api.md#data`; the jobs are in `src/data.rs`,
//! `src/exports.rs` and `src/deletion.rs`.
//!
//! | Role | Here |
//! |---|---|
//! | admin | reads the data page and the exports, downloads an export |
//! | owner | + asks for an export, deletes the workspace, cancels its deletion |
//!
//! The workspace is always the one of the membership; every change is written with its audit
//! record in one transaction. A workspace being deleted can still be read, exported and its
//! deletion cancelled.

use axum::body::Body;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::accounts::{Role, User};
use crate::api::bad_body;
use crate::app_api::{NO_WORKSPACE, require};
use crate::app_core::{both_ids, member, workspace_id};
use crate::audit::Record;
use crate::auth::RequestContext;
use crate::deletion::{self, DeletionView};
use crate::error::ApiError;
use crate::exports;
use crate::ops::Who;
use crate::state::AppState;
use crate::store::{self, ExportRow};

/// Exports the data page lists.
const RECENT_EXPORTS: i64 = 10;

pub fn routes() -> Router<AppState> {
    let w = "/app/v1/workspaces/{id}";
    Router::new()
        .route(&format!("{w}/data"), get(data_page))
        .route(
            &format!("{w}/exports"),
            get(list_exports).post(request_export),
        )
        .route(&format!("{w}/exports/{{export_id}}"), get(get_export))
        .route(
            &format!("{w}/exports/{{export_id}}/download"),
            get(download_export),
        )
        .route(
            &format!("{w}/deletion"),
            post(delete_workspace).delete(cancel_deletion),
        )
}

fn rfc(at: Option<OffsetDateTime>) -> Option<String> {
    at.and_then(|at| at.format(&Rfc3339).ok())
}

pub fn export_json(e: &ExportRow) -> Value {
    json!({
        "id": e.id,
        "status": e.status,
        "requested_by": e.requested_email,
        "created_at": rfc(Some(e.created_at)),
        "started_at": rfc(e.started_at),
        "finished_at": rfc(e.finished_at),
        "expires_at": rfc(e.expires_at),
        "size_bytes": e.size_bytes,
        "counts": e.counts.0,
        "attempts": e.attempts,
        "error": e.error,
        "downloads": e.downloads,
    })
}

/// The person's role, with the membership locked for the transaction, at least `min`. Unlike
/// [`crate::auth::Caller::recheck`] it does not refuse a workspace being deleted.
async fn locked_member(
    tx: &mut sqlx::PgConnection,
    user: &User,
    tenant_id: Uuid,
    min: Role,
) -> Result<Role, ApiError> {
    if user.console {
        // An operator viewing the workspace only reads.
        return Err(ApiError::NotFound(NO_WORKSPACE));
    }
    let role = store::lock_member_role(&mut *tx, tenant_id, user.id)
        .await?
        .ok_or(ApiError::NotFound(NO_WORKSPACE))?;
    require(&role, min)
}

fn who<'a>(
    actor: &'a crate::audit::Actor,
    ip: Option<&'a str>,
    ctx: &'a RequestContext,
) -> Who<'a> {
    Who {
        actor,
        ip,
        request_id: Some(&ctx.request_id),
    }
}

/// `GET …/data`: the plan's retention, the latest exports and the deletion, if any.
async fn data_page(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let m = member(&state, &user, workspace_id(id)?, Role::Admin).await?;
    let tenant_id = m.caller.tenant_id;
    let now = OffsetDateTime::now_utc();
    let retention = store::plan_retention(&state.db, &m.caller.plan.name)
        .await?
        .flatten();
    let exports: Vec<Value> = store::list_exports(&state.db, tenant_id, RECENT_EXPORTS)
        .await?
        .iter()
        .map(export_json)
        .collect();
    let mut tx = state.db.begin().await?;
    let deletion = store::lock_deletion(&mut tx, tenant_id).await?;
    tx.rollback().await?;
    Ok(Json(json!({
        "workspace": { "id": tenant_id, "name": m.workspace.name, "status": m.workspace.status },
        "retention_days": retention,
        "exports": exports,
        "export_link_hours": state.config.data.export_link_hours,
        "deletion": deletion.map(|d| DeletionView::new(&d, now)),
        "deletion_grace_days": state.config.data.deletion_grace_days,
        "role": m.role.as_str(),
    })))
}

async fn list_exports(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let m = member(&state, &user, workspace_id(id)?, Role::Admin).await?;
    let exports: Vec<Value> = store::list_exports(&state.db, m.caller.tenant_id, RECENT_EXPORTS)
        .await?
        .iter()
        .map(export_json)
        .collect();
    Ok(Json(json!({ "exports": exports })))
}

/// `POST …/exports`: the owner asks for an export of the workspace's messages, events and
/// audit log. It is built in the background and its link e-mailed to them. One at a time.
async fn request_export(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Response, ApiError> {
    let tenant_id = workspace_id(id)?;
    let m = member(&state, &user, tenant_id, Role::Owner).await?;
    let tenant_id = m.caller.tenant_id;
    let now = OffsetDateTime::now_utc();
    let export_id = Uuid::new_v4();
    let mut tx = state.db.begin().await?;
    locked_member(&mut tx, &user, tenant_id, Role::Owner).await?;
    match store::insert_export(
        &mut *tx,
        export_id,
        tenant_id,
        Some(user.id),
        Some(&user.email),
        now,
    )
    .await
    {
        Ok(()) => {}
        Err(e) if store::is_unique_violation(&e, "exports_one_waiting") => {
            return Err(ApiError::conflict(
                "export_running",
                "an export of this workspace is already being built",
            ));
        }
        Err(e) => return Err(e.into()),
    }
    let actor = user.actor();
    let ip = ctx.ip_text();
    let target = export_id.to_string();
    who(&actor, ip.as_deref(), &ctx)
        .record(
            Some(tenant_id),
            "export.request",
            Some(("export", &target)),
            json!({}),
            now,
        )
        .write(&mut *tx)
        .await?;
    tx.commit().await?;
    let row = store::export(&state.db, tenant_id, export_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the export just queued is gone"))?;
    Ok((StatusCode::ACCEPTED, Json(export_json(&row))).into_response())
}

async fn get_export(
    State(state): State<AppState>,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let (tenant_id, export_id) = both_ids(path, "no such export")?;
    let m = member(&state, &user, tenant_id, Role::Admin).await?;
    let row = store::export(&state.db, m.caller.tenant_id, export_id)
        .await?
        .ok_or(ApiError::NotFound("no such export"))?;
    Ok(Json(export_json(&row)))
}

/// `GET …/exports/{id}/download`: the file (`application/gzip`), for the workspace's owner
/// and admins, while it has not expired. Every download is in the audit log.
async fn download_export(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<Response, ApiError> {
    let (tenant_id, export_id) = both_ids(path, "no such export")?;
    let m = member(&state, &user, tenant_id, Role::Admin).await?;
    if user.console {
        return Err(ApiError::NotFound("no such export"));
    }
    let tenant_id = m.caller.tenant_id;
    let now = OffsetDateTime::now_utc();
    let Some((data, file)) = store::take_export_file(&state.db, tenant_id, export_id, now).await?
    else {
        return match store::export(&state.db, tenant_id, export_id).await? {
            None => Err(ApiError::NotFound("no such export")),
            Some(e) if e.status == "queued" || e.status == "running" => Err(ApiError::conflict(
                "export_not_ready",
                "the export is still being built",
            )),
            Some(_) => Err(ApiError::conflict(
                "export_expired",
                "the export is no longer available: ask for a new one",
            )),
        };
    };
    let bytes = exports::read_file(state.config.data.export_dir.as_deref(), data, file).await?;
    Record {
        actor: &m.caller.actor,
        tenant_id: Some(tenant_id),
        action: "export.download",
        target: Some(("export", &export_id.to_string())),
        detail: json!({ "size_bytes": bytes.len() }),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: now,
    }
    .write(&state.db)
    .await?;
    let name = format!(
        "{}-{}.jsonl.gz",
        m.workspace.name,
        exports::file_name(export_id)
            .trim_start_matches("export-")
            .trim_end_matches(".jsonl.gz")
    );
    let mut response = Response::new(Body::from(bytes));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/gzip"),
    );
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteRequest {
    /// The workspace's name (its slug), typed again.
    confirm: String,
}

/// `POST …/deletion`: the owner deletes the workspace ([`deletion::request`]): it stops
/// sending at once, its numbers are given up, and its data goes after the grace period.
async fn delete_workspace(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<DeleteRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let m = member(&state, &user, workspace_id(id)?, Role::Owner).await?;
    let tenant_id = m.caller.tenant_id;
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    locked_member(&mut tx, &user, tenant_id, Role::Owner).await?;
    let actor = user.actor();
    let ip = ctx.ip_text();
    let done = deletion::request(
        &mut tx,
        &state,
        who(&actor, ip.as_deref(), &ctx),
        tenant_id,
        &req.confirm,
        now,
    )
    .await?;
    tx.commit().await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "deletion": done.deletion,
            "numbers_deleted": done.numbers.deleted.len(),
            "numbers_unassigned": done.numbers.unassigned.len(),
        })),
    )
        .into_response())
}

/// `DELETE …/deletion`: the owner cancels the deletion during its grace period.
async fn cancel_deletion(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let m = member(&state, &user, workspace_id(id)?, Role::Owner).await?;
    let tenant_id = m.caller.tenant_id;
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    locked_member(&mut tx, &user, tenant_id, Role::Owner).await?;
    let actor = user.actor();
    let ip = ctx.ip_text();
    deletion::cancel(
        &mut tx,
        &state,
        who(&actor, ip.as_deref(), &ctx),
        tenant_id,
        now,
    )
    .await?;
    tx.commit().await?;
    let status = store::tenant_status(&state.db, tenant_id).await?;
    Ok(Json(json!({ "status": status })))
}
