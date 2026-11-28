//! Sessions a tenant creates itself: placement on a node, linking by QR code or pairing code,
//! restart and deletion. Reference: `docs/api.md#sessions`.
//!
//! A tenant only ever manages sessions it created (`self_service`). A session an operator
//! assigned is somebody's existing WhatsApp number: the tenant may send through it, and that is
//! all. How many sessions a tenant may have is the plan's `max_sessions` (0 by default: none).

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::api::{DEFAULT_POOL, SessionResponse, bad_body};
use crate::audit::Record;
use crate::auth::{RequestContext, Tenant};
use crate::breaker::{self, Circuit};
use crate::error::ApiError;
use crate::nodes::Node;
use crate::openwa::NodeError;
use crate::placement::{self, NodeLoad};
use crate::state::AppState;
use crate::store::{self, SessionRow};
use crate::{config, phone};

/// What a node error becomes for the client: never the node's address or its own words, and a
/// refused connection is counted against the node. The full error goes to the log.
async fn node_failed(state: &AppState, node: &Node, error: &NodeError) -> ApiError {
    tracing::warn!(node = %node.name, error = %error, "a provisioning call to the node failed");
    if error.is_connect()
        && let Err(e) = breaker::record_failure(
            state,
            &node.name,
            &error.to_string(),
            false,
            OffsetDateTime::now_utc(),
        )
        .await
    {
        tracing::error!(node = %node.name, error = %e, "recording a node failure failed");
    }
    ApiError::Unavailable {
        code: "node_unavailable",
        message: error.summary(),
    }
}

/// Every node with its load, for placement.
async fn node_loads(state: &AppState, now: OffsetDateTime) -> sqlx::Result<Vec<NodeLoad>> {
    let rows = store::all_nodes(&state.db).await?;
    let counts = store::node_session_counts(&state.db).await?;
    Ok(state
        .nodes
        .snapshot()
        .values()
        .map(|node| NodeLoad {
            name: node.name.clone(),
            sessions: counts
                .iter()
                .find(|(name, ..)| name == &node.name)
                .map_or(0, |(_, all, _)| *all),
            max_sessions: node.max_sessions,
            usable: node.enabled
                && rows
                    .iter()
                    .find(|r| r.name == node.name)
                    .is_none_or(|r| Circuit::of(r, now) == Circuit::Closed),
        })
        .collect())
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSession {
    #[serde(default)]
    pub pool: Option<String>,
}

/// `POST /v1/sessions`: creates a session on the least-loaded node and starts it, ready to be
/// linked to a phone.
pub async fn create_session(
    State(state): State<AppState>,
    tenant: Tenant,
    ctx: RequestContext,
    body: Result<Json<CreateSession>, JsonRejection>,
) -> Result<(StatusCode, Json<SessionResponse>), ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let pool = req.pool.as_deref().unwrap_or(DEFAULT_POOL);
    if !config::is_slug(pool) {
        return Err(ApiError::invalid(
            "invalid_pool",
            "`pool` must match [a-z0-9][a-z0-9-]{0,62}",
        ));
    }
    let limit = tenant.plan.max_sessions;
    if limit == Some(0) {
        return Err(ApiError::SessionLimit { limit: 0 });
    }

    let now = OffsetDateTime::now_utc();
    let loads = node_loads(&state, now).await?;
    let Some(target) = placement::place(&loads) else {
        return Err(ApiError::Unavailable {
            code: "no_node_available",
            message: "no node can take another session right now".to_owned(),
        });
    };
    let Some(node) = state.nodes.get(&target.name) else {
        return Err(ApiError::Unavailable {
            code: "no_node_available",
            message: "no node can take another session right now".to_owned(),
        });
    };

    // The tenant's creations take turns from here, so the plan's limit holds exactly.
    let mut tx = state.db.begin().await?;
    store::lock_tenant(&mut tx, tenant.tenant_id).await?;
    if let Some(limit) = limit {
        let used = store::tenant_session_count(&mut tx, tenant.tenant_id).await?;
        if used >= i64::from(limit) {
            return Err(ApiError::SessionLimit { limit });
        }
    }

    // OpenWA wants a name that is unique on the node; the session's own id makes one.
    let id = Uuid::new_v4();
    let name = format!("mp-{}", id.simple());
    let remote = match node.client.create_session(&name).await {
        Ok(remote) => remote,
        Err(e) => return Err(node_failed(&state, &node, &e).await),
    };
    let Some(remote) = remote.storable() else {
        return Err(anyhow::anyhow!("the node returned a session id that cannot be stored").into());
    };

    let recorded: Result<(), ApiError> = async {
        store::insert_self_service_session(
            &mut tx,
            id,
            &node.name,
            &remote,
            tenant.tenant_id,
            pool,
            now,
        )
        .await?;
        Record {
            actor: &tenant.actor(),
            tenant_id: Some(tenant.tenant_id),
            action: "session.create",
            target: Some(("session", &id.to_string())),
            detail: json!({ "node": node.name, "pool": pool }),
            ip: ctx.ip_text().as_deref(),
            request_id: Some(&ctx.request_id),
            at: now,
        }
        .write(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
    .await;
    if let Err(e) = recorded {
        // The session exists on the node but msgproxy has no record of it: take it away again
        // rather than leave an engine nobody owns.
        if let Err(cleanup) = node.client.delete_session(&remote.id).await {
            tracing::error!(node = %node.name, session = %remote.id, error = %cleanup,
                "a session created on the node could not be recorded, nor deleted again");
        }
        return Err(e);
    }

    // Start it, so that a QR or pairing code can be asked for. If that fails the session
    // exists all the same, and `POST …/start` tries again.
    match node.client.start_session(&remote.id).await {
        Ok(()) => refresh(&state, &node, &remote.id).await,
        Err(e) => {
            tracing::warn!(node = %node.name, session = %remote.id, error = %e,
                "a new session could not be started");
        }
    }
    let row = store::tenant_session(&state.db, OffsetDateTime::now_utc(), tenant.tenant_id, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("session {id} vanished after insert"))?;
    Ok((
        StatusCode::CREATED,
        Json(SessionResponse::new(&state, row, OffsetDateTime::now_utc())),
    ))
}

/// Stores what the node says about one session now, instead of waiting for the next poll.
async fn refresh(state: &AppState, node: &Node, remote_id: &str) {
    let Ok(remote) = node.client.get_session(remote_id).await else {
        return;
    };
    let Some(remote) = remote.storable() else {
        return;
    };
    if let Err(e) =
        store::upsert_remote_session(&state.db, &node.name, &remote, OffsetDateTime::now_utc())
            .await
    {
        tracing::warn!(node = %node.name, error = %e, "storing a session's state failed");
    }
}

/// The tenant's session with this id.
async fn find(
    state: &AppState,
    tenant: &Tenant,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<SessionRow, ApiError> {
    let Ok(Path(id)) = id else {
        return Err(ApiError::NotFound("no such session"));
    };
    store::tenant_session(&state.db, OffsetDateTime::now_utc(), tenant.tenant_id, id)
        .await?
        .ok_or(ApiError::NotFound("no such session"))
}

/// The tenant's session with this id, if the tenant may manage it, and its node.
async fn manageable(
    state: &AppState,
    tenant: &Tenant,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<(SessionRow, std::sync::Arc<Node>), ApiError> {
    let row = find(state, tenant, id).await?;
    if !row.self_service {
        return Err(ApiError::Forbidden {
            code: "not_self_service",
            message: "this session was assigned by the operator and is managed by them".to_owned(),
        });
    }
    let Some(node) = state.nodes.get(&row.node) else {
        return Err(ApiError::Unavailable {
            code: "node_unavailable",
            message: "the session's node is not available".to_owned(),
        });
    };
    Ok((row, node))
}

/// `GET /v1/sessions/{id}`.
pub async fn get_session(
    State(state): State<AppState>,
    tenant: Tenant,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<SessionResponse>, ApiError> {
    let row = find(&state, &tenant, id).await?;
    Ok(Json(SessionResponse::new(
        &state,
        row,
        OffsetDateTime::now_utc(),
    )))
}

/// `POST /v1/sessions/{id}/start`: starts the session's engine (again), for a new QR code or
/// after it stopped.
pub async fn start_session(
    State(state): State<AppState>,
    tenant: Tenant,
    ctx: RequestContext,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<SessionResponse>, ApiError> {
    let (row, node) = manageable(&state, &tenant, id).await?;
    match node.client.start_session(&row.remote_id).await {
        Ok(()) => {}
        Err(e) if e.status() == Some(400) => {
            return Err(ApiError::conflict(
                "session_not_startable",
                "the session is already started or starting, or its node is at capacity",
            ));
        }
        Err(e) => return Err(node_failed(&state, &node, &e).await),
    }
    Record {
        actor: &tenant.actor(),
        tenant_id: Some(tenant.tenant_id),
        action: "session.start",
        target: Some(("session", &row.id.to_string())),
        detail: json!({ "node": node.name }),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: OffsetDateTime::now_utc(),
    }
    .write(&state.db)
    .await?;
    refresh(&state, &node, &row.remote_id).await;
    let now = OffsetDateTime::now_utc();
    let row = store::tenant_session(&state.db, now, tenant.tenant_id, row.id)
        .await?
        .ok_or(ApiError::NotFound("no such session"))?;
    Ok(Json(SessionResponse::new(&state, row, now)))
}

/// `GET /v1/sessions/{id}/qr`: the QR code to scan with the phone, as the node shows it now.
pub async fn session_qr(
    State(state): State<AppState>,
    tenant: Tenant,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (row, node) = manageable(&state, &tenant, id).await?;
    match node.client.qr_code(&row.remote_id).await {
        Ok(qr) => Ok(Json(json!({ "qr_code": qr.qr_code, "status": qr.status }))),
        Err(e) if e.status() == Some(400) => Err(ApiError::conflict(
            "qr_not_available",
            "there is no QR code right now: the session is not started, not ready for one yet, \
             or already linked",
        )),
        Err(e) => Err(node_failed(&state, &node, &e).await),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingRequest {
    /// The phone number to link, in international format.
    pub phone: String,
}

/// `POST /v1/sessions/{id}/pairing-code`: a code to type into WhatsApp on the phone, instead
/// of scanning a QR code.
pub async fn pairing_code(
    State(state): State<AppState>,
    tenant: Tenant,
    ctx: RequestContext,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<PairingRequest>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let Some(number) = phone::normalize(&req.phone) else {
        return Err(ApiError::invalid(
            "invalid_phone",
            "`phone` must be a phone number in international format, e.g. 8801712345678",
        ));
    };
    let (row, node) = manageable(&state, &tenant, id).await?;
    match node.client.pairing_code(&row.remote_id, &number).await {
        Ok(pairing) => {
            // Who asked to link which number is worth keeping; the code itself is not.
            Record {
                actor: &tenant.actor(),
                tenant_id: Some(tenant.tenant_id),
                action: "session.pairing_code",
                target: Some(("session", &row.id.to_string())),
                detail: json!({ "phone": number }),
                ip: ctx.ip_text().as_deref(),
                request_id: Some(&ctx.request_id),
                at: OffsetDateTime::now_utc(),
            }
            .write(&state.db)
            .await?;
            Ok(Json(json!({
                "pairing_code": pairing.pairing_code,
                "status": pairing.status,
            })))
        }
        Err(e) if matches!(e.status(), Some(400 | 409)) => Err(ApiError::conflict(
            "pairing_not_available",
            "no pairing code right now: the session is not started or already linked, or the \
             number belongs to another session",
        )),
        Err(e) => Err(node_failed(&state, &node, &e).await),
    }
}

/// `DELETE /v1/sessions/{id}`: deletes the session on its node (the phone is unlinked) and
/// gives it up.
pub async fn delete_session(
    State(state): State<AppState>,
    tenant: Tenant,
    ctx: RequestContext,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<StatusCode, ApiError> {
    let row = find(&state, &tenant, id).await?;
    if !row.self_service {
        return Err(ApiError::Forbidden {
            code: "not_self_service",
            message: "this session was assigned by the operator and is managed by them".to_owned(),
        });
    }
    // On the node first: only a session that is really gone there is given up here. A node that
    // is no longer configured has nothing left to delete.
    if let Some(node) = state.nodes.get(&row.node) {
        match node.client.delete_session(&row.remote_id).await {
            Ok(()) => {}
            Err(e) if e.status() == Some(409) => {
                return Err(ApiError::conflict(
                    "session_busy",
                    "the session is being started or stopped right now; try again in a moment",
                ));
            }
            Err(e) => return Err(node_failed(&state, &node, &e).await),
        }
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    if !store::retire_session(&mut tx, tenant.tenant_id, row.id, now).await? {
        return Err(ApiError::NotFound("no such session"));
    }
    Record {
        actor: &tenant.actor(),
        tenant_id: Some(tenant.tenant_id),
        action: "session.delete",
        target: Some(("session", &row.id.to_string())),
        detail: json!({ "node": row.node, "phone": row.phone }),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: now,
    }
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
