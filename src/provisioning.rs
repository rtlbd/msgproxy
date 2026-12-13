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

use std::sync::Arc;

use crate::api::{DEFAULT_POOL, SessionResponse, bad_body};
use crate::audit::{self, Record};
use crate::auth::{Caller, RequestContext, Tenant};
use crate::breaker::{self, Circuit};
use crate::config::Provider;
use crate::error::ApiError;
use crate::nodes::Node;
use crate::openwa::{NodeClient, NodeError, RemoteSession};
use crate::placement::{self, NodeLoad};
use crate::state::AppState;
use crate::store::{self, Provision, SessionRow};
use crate::{config, phone};

/// A creation that was given up and is not on its node is remembered this long, in case the
/// node finishes late what it was asked for.
const UNFINISHED_KEEP: time::Duration = time::Duration::HOUR;
/// Sessions deleted on a node per poll on behalf of instances that could not reach it.
const DELETES_PER_POLL: i64 = 10;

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

/// Every node with its load, for placement: the sessions it holds and those being created on
/// it right now.
async fn node_loads(state: &AppState, now: OffsetDateTime) -> sqlx::Result<Vec<NodeLoad>> {
    let rows = store::all_nodes(&state.db).await?;
    let counts = store::node_session_counts(&state.db).await?;
    let creating = store::node_provision_counts(&state.db).await?;
    Ok(state
        .nodes
        .snapshot()
        .values()
        // Sessions are created on gateways. A business account's phone numbers are added at
        // Meta, not by msgproxy.
        .filter(|node| node.provider == Provider::OpenWa)
        .map(|node| NodeLoad {
            name: node.name.clone(),
            sessions: counts
                .iter()
                .find(|(name, ..)| name == &node.name)
                .map_or(0, |(_, all, _)| *all)
                + creating
                    .iter()
                    .find(|(name, _)| name == &node.name)
                    .map_or(0, |(_, n)| *n),
            max_sessions: node.max_sessions,
            usable: node.enabled
                && rows
                    .iter()
                    .find(|r| r.name == node.name)
                    .is_none_or(|r| Circuit::of(r, now) == Circuit::Closed),
        })
        .collect())
}

fn no_node() -> ApiError {
    ApiError::Unavailable {
        code: "no_node_available",
        message: "no node can take another session right now".to_owned(),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSession {
    #[serde(default)]
    pub pool: Option<String>,
}

/// `POST /v1/sessions`: creates a session on the least-loaded node and starts it, ready to be
/// linked to a phone.
///
/// A creation is recorded before the node is asked (`session_provisions`) and runs to its end
/// whatever happens to the request, so no session is left on a node without an owner:
///
/// - the client going away, or the request timing out, does not stop it: the session is
///   created and belongs to the tenant (`GET /v1/sessions` lists it);
/// - when the node's answer is lost, the record stays and the poller deletes the session on
///   the node once it sees it there ([`after_poll`]).
pub async fn create_session(
    State(state): State<AppState>,
    tenant: Tenant,
    ctx: RequestContext,
    body: Result<Json<CreateSession>, JsonRejection>,
) -> Result<(StatusCode, Json<SessionResponse>), ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let session = create_for(state, tenant.caller(), ctx, req).await?;
    Ok((StatusCode::CREATED, Json(session)))
}

/// Creates a session for the caller (`POST /v1/sessions`, and the dashboard's "Add a number").
pub async fn create_for(
    state: AppState,
    caller: Caller,
    ctx: RequestContext,
    req: CreateSession,
) -> Result<SessionResponse, ApiError> {
    let pool = req.pool.unwrap_or_else(|| DEFAULT_POOL.to_owned());
    if !config::is_slug(&pool) {
        return Err(ApiError::invalid(
            "invalid_pool",
            "`pool` must match [a-z0-9][a-z0-9-]{0,62}",
        ));
    }
    if caller.plan.max_sessions == Some(0) {
        return Err(ApiError::SessionLimit { limit: 0 });
    }
    // In a task of its own: dropping this handler (the client hung up, the request timed out)
    // must not stop a creation between the node's answer and its record.
    let work = tokio::spawn(async move { create(&state, &caller, &ctx, &pool).await });
    match work.await {
        Ok(result) => result,
        Err(e) => Err(anyhow::anyhow!("creating a session did not finish: {e}").into()),
    }
}

/// The gateway API of a session's node, for what only a gateway's sessions have: being
/// created, linked, started and deleted.
fn gateway(node: &Node) -> Result<&NodeClient, ApiError> {
    node.openwa().ok_or(ApiError::Forbidden {
        code: "not_self_service",
        message: "this session is a phone number of the official API, managed at the provider"
            .to_owned(),
    })
}

/// A tenant being deleted (or gone) gets no new session, whichever door it asks by: its
/// numbers were given up so that it sends nothing more.
fn refuse_deleting(status: Option<String>) -> Result<(), ApiError> {
    match status.as_deref() {
        None | Some("deleted") => Err(ApiError::NotFound("no such workspace")),
        Some("deleting") => Err(ApiError::conflict(
            "workspace_deleting",
            "this workspace is being deleted: it cannot add numbers",
        )),
        Some(_) => Ok(()),
    }
}

/// Chooses a node and records the creation, with the tenant's limit and the node's capacity
/// checked under locks. Nothing is held once this returns: the node is asked afterwards.
async fn reserve(
    state: &AppState,
    tenant: &Caller,
    pool: &str,
) -> Result<(Arc<Node>, Provision), ApiError> {
    let now = OffsetDateTime::now_utc();
    let mut loads = node_loads(state, now).await?;
    loop {
        let Some(name) = placement::place(&loads).map(|load| load.name.clone()) else {
            return Err(no_node());
        };
        let Some(node) = state.nodes.get(&name).filter(|n| n.openwa().is_some()) else {
            return Err(no_node());
        };
        let mut tx = state.db.begin().await?;
        // A person's role is checked again, with the membership locked.
        tenant.recheck(&mut tx).await?;
        // The tenant's creations take turns from here, so the plan's limit holds exactly.
        refuse_deleting(store::lock_tenant(&mut tx, tenant.tenant_id).await?)?;
        if let Some(limit) = tenant.plan.max_sessions {
            let used = store::tenant_session_count(&mut tx, tenant.tenant_id).await?;
            if used >= i64::from(limit) {
                return Err(ApiError::SessionLimit { limit });
            }
        }
        // And so do placements on this node, so its last place is given away once.
        store::lock_node_placement(&mut tx, &name).await?;
        if let Some(max) = node.max_sessions
            && store::node_load(&mut tx, &name).await? >= max
        {
            tx.rollback().await?;
            // Somebody took its last place since it was chosen: choose again without it.
            for load in &mut loads {
                if load.name == name {
                    load.usable = false;
                }
            }
            continue;
        }
        // OpenWA wants a name that is unique on the node; the session's own id makes one.
        let id = Uuid::new_v4();
        let provision = Provision {
            id,
            tenant_id: tenant.tenant_id,
            node: name,
            pool: pool.to_owned(),
            remote_name: format!("mp-{}", id.simple()),
            created_at: now,
            abandoned_at: None,
        };
        store::insert_provision(&mut tx, &provision).await?;
        tx.commit().await?;
        return Ok((node, provision));
    }
}

/// The node did not create the session, or what it created is to be thrown away: makes sure of
/// it and forgets the creation. When the node cannot be made to delete it now, the creation
/// is left as given up, and the poller deletes the session.
async fn discard(
    state: &AppState,
    node: &Node,
    client: &NodeClient,
    provision: &Provision,
    remote_id: Option<&str>,
) {
    let deleted = match remote_id {
        Some(remote_id) => match client.delete_session(remote_id).await {
            Ok(()) => true,
            Err(e) => {
                tracing::error!(node = %node.name, session = %remote_id, error = %e,
                    "a session that could not be recorded could not be deleted on the node \
                     either; the poller will delete it");
                false
            }
        },
        None => true,
    };
    let forgotten = if deleted {
        store::drop_provision(&state.db, provision.id).await
    } else {
        store::abandon_provision(&state.db, provision.id, OffsetDateTime::now_utc()).await
    };
    if let Err(e) = forgotten {
        // The record stays: the poller gives it up after a while and looks on the node.
        tracing::error!(node = %node.name, error = %e, "a creation's record could not be updated");
    }
}

/// Records the session the node created: the creation's record goes, the session's row comes,
/// in one transaction. `None` when the creation was given up meanwhile.
async fn record(
    state: &AppState,
    tenant: &Caller,
    ctx: &RequestContext,
    provision: &Provision,
    remote: &RemoteSession,
) -> Result<Option<Uuid>, ApiError> {
    // After the node's answer: a poll that listed the node before the session existed must
    // not find the new row older than itself and mark it gone.
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    // The workspace may have been deleted while the node was creating the session: its
    // numbers were given up then, and this one must not become a way to send again. The
    // caller deletes it on the node.
    refuse_deleting(store::lock_tenant(&mut tx, tenant.tenant_id).await?)?;
    if !store::take_provision(&mut tx, provision.id).await? {
        return Ok(None);
    }
    let id = store::insert_self_service_session(
        &mut tx,
        provision.id,
        &provision.node,
        remote,
        tenant.tenant_id,
        &provision.pool,
        now,
    )
    .await?
    .ok_or_else(|| anyhow::anyhow!("the node's new session already belongs to a tenant"))?;
    Record {
        actor: &tenant.actor,
        tenant_id: Some(tenant.tenant_id),
        action: "session.create",
        target: Some(("session", &id.to_string())),
        detail: json!({ "node": provision.node, "pool": provision.pool }),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: now,
    }
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(id))
}

async fn create(
    state: &AppState,
    tenant: &Caller,
    ctx: &RequestContext,
    pool: &str,
) -> Result<SessionResponse, ApiError> {
    let (node, provision) = reserve(state, tenant, pool).await?;
    // `reserve` only chooses gateways.
    let client = gateway(&node)?;

    let remote = match client.create_session(&provision.remote_name).await {
        Ok(remote) => remote,
        Err(e) => {
            // Only a connection that was never made, or the node saying no, proves that
            // nothing was created. After anything else (no answer in time, a failure on the
            // node's side, an answer that cannot be read) the session may exist there.
            let nothing_created =
                e.is_connect() || e.status().is_some_and(|s| (400..500).contains(&s));
            let noted = if nothing_created {
                store::drop_provision(&state.db, provision.id).await
            } else {
                store::abandon_provision(&state.db, provision.id, OffsetDateTime::now_utc()).await
            };
            if let Err(db) = noted {
                tracing::error!(node = %node.name, error = %db,
                    "a creation's record could not be updated");
            }
            return Err(node_failed(state, &node, &e).await);
        }
    };
    let Some(remote) = remote.storable() else {
        discard(state, &node, client, &provision, Some(&remote.id)).await;
        return Err(anyhow::anyhow!("the node returned a session id that cannot be stored").into());
    };

    let id = match record(state, tenant, ctx, &provision, &remote).await {
        Ok(Some(id)) => id,
        Ok(None) => {
            // The node took so long that the creation was given up. The session is deleted
            // here if the poller has not done so yet.
            discard(state, &node, client, &provision, Some(&remote.id)).await;
            return Err(ApiError::Unavailable {
                code: "node_unavailable",
                message: "the node did not answer in time".to_owned(),
            });
        }
        Err(e) => {
            // The session exists on the node but msgproxy has no record of it: take it away
            // again rather than leave an engine nobody owns.
            discard(state, &node, client, &provision, Some(&remote.id)).await;
            return Err(e);
        }
    };

    // Start it, so that a QR or pairing code can be asked for. If that fails the session
    // exists all the same, and `POST …/start` tries again.
    match client.start_session(&remote.id).await {
        Ok(()) => refresh(state, &node, client, &remote.id).await,
        Err(e) => {
            tracing::warn!(node = %node.name, session = %remote.id, error = %e,
                "a new session could not be started");
        }
    }
    let row = store::tenant_session(&state.db, OffsetDateTime::now_utc(), tenant.tenant_id, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("session {id} vanished after insert"))?;
    Ok(SessionResponse::new(state, row, OffsetDateTime::now_utc()))
}

/// Stores what the node says about one session now, instead of waiting for the next poll.
async fn refresh(state: &AppState, node: &Node, client: &NodeClient, remote_id: &str) {
    let Ok(remote) = client.get_session(remote_id).await else {
        return;
    };
    let Some(remote) = remote.storable() else {
        return;
    };
    if let Err(e) =
        store::refresh_remote_session(&state.db, &node.name, &remote, OffsetDateTime::now_utc())
            .await
    {
        tracing::warn!(node = %node.name, error = %e, "storing a session's state failed");
    }
}

/// The session id of a path; a malformed one is a session that does not exist.
fn session_path(id: Result<Path<Uuid>, PathRejection>) -> Result<Uuid, ApiError> {
    id.map(|Path(id)| id)
        .map_err(|_| ApiError::NotFound("no such session"))
}

/// The tenant's session with this id.
async fn find(state: &AppState, tenant_id: Uuid, id: Uuid) -> Result<SessionRow, ApiError> {
    store::tenant_session(&state.db, OffsetDateTime::now_utc(), tenant_id, id)
        .await?
        .ok_or(ApiError::NotFound("no such session"))
}

/// The tenant's session with this id, if the tenant may manage it, and its node.
async fn manageable(
    state: &AppState,
    tenant_id: Uuid,
    id: Uuid,
) -> Result<(SessionRow, Arc<Node>), ApiError> {
    let row = find(state, tenant_id, id).await?;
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
    Ok(Json(
        get_for(&state, tenant.tenant_id, session_path(id)?).await?,
    ))
}

/// One of the tenant's sessions, with its health as of now.
pub async fn get_for(
    state: &AppState,
    tenant_id: Uuid,
    id: Uuid,
) -> Result<SessionResponse, ApiError> {
    let row = find(state, tenant_id, id).await?;
    Ok(SessionResponse::new(state, row, OffsetDateTime::now_utc()))
}

/// `POST /v1/sessions/{id}/start`: starts the session's engine (again), for a new QR code or
/// after it stopped.
pub async fn start_session(
    State(state): State<AppState>,
    tenant: Tenant,
    ctx: RequestContext,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<SessionResponse>, ApiError> {
    Ok(Json(
        start_for(&state, &tenant.caller(), &ctx, session_path(id)?).await?,
    ))
}

/// Starts one of the caller's sessions (again).
pub async fn start_for(
    state: &AppState,
    caller: &Caller,
    ctx: &RequestContext,
    id: Uuid,
) -> Result<SessionResponse, ApiError> {
    let (row, node) = manageable(state, caller.tenant_id, id).await?;
    let client = gateway(&node)?;
    match client.start_session(&row.remote_id).await {
        Ok(()) => {}
        Err(e) if e.status() == Some(400) => {
            return Err(ApiError::conflict(
                "session_not_startable",
                "the session is already started or starting, or its node is at capacity",
            ));
        }
        Err(e) => return Err(node_failed(state, &node, &e).await),
    }
    Record {
        actor: &caller.actor,
        tenant_id: Some(caller.tenant_id),
        action: "session.start",
        target: Some(("session", &row.id.to_string())),
        detail: json!({ "node": node.name }),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: OffsetDateTime::now_utc(),
    }
    .write(&state.db)
    .await?;
    refresh(state, &node, client, &row.remote_id).await;
    let now = OffsetDateTime::now_utc();
    let row = store::tenant_session(&state.db, now, caller.tenant_id, row.id)
        .await?
        .ok_or(ApiError::NotFound("no such session"))?;
    Ok(SessionResponse::new(state, row, now))
}

/// `GET /v1/sessions/{id}/qr`: the QR code to scan with the phone, as the node shows it now.
pub async fn session_qr(
    State(state): State<AppState>,
    tenant: Tenant,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(
        qr_for(&state, tenant.tenant_id, session_path(id)?).await?,
    ))
}

/// The QR code of one of the tenant's sessions, as its node shows it now.
pub async fn qr_for(
    state: &AppState,
    tenant_id: Uuid,
    id: Uuid,
) -> Result<serde_json::Value, ApiError> {
    let (row, node) = manageable(state, tenant_id, id).await?;
    match gateway(&node)?.qr_code(&row.remote_id).await {
        Ok(qr) => Ok(json!({ "qr_code": qr.qr_code, "status": qr.status })),
        Err(e) if e.status() == Some(400) => Err(ApiError::conflict(
            "qr_not_available",
            "there is no QR code right now: the session is not started, not ready for one yet, \
             or already linked",
        )),
        Err(e) => Err(node_failed(state, &node, &e).await),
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
    let id = session_path(id)?;
    Ok(Json(
        pairing_for(&state, &tenant.caller(), &ctx, id, req).await?,
    ))
}

/// A pairing code for one of the caller's sessions.
pub async fn pairing_for(
    state: &AppState,
    caller: &Caller,
    ctx: &RequestContext,
    id: Uuid,
    req: PairingRequest,
) -> Result<serde_json::Value, ApiError> {
    let Some(number) = phone::normalize(&req.phone) else {
        return Err(ApiError::invalid(
            "invalid_phone",
            "`phone` must be a phone number in international format, e.g. 8801712345678",
        ));
    };
    let (row, node) = manageable(state, caller.tenant_id, id).await?;
    match gateway(&node)?.pairing_code(&row.remote_id, &number).await {
        Ok(pairing) => {
            // Who asked to link which number is worth keeping; the code itself is not.
            Record {
                actor: &caller.actor,
                tenant_id: Some(caller.tenant_id),
                action: "session.pairing_code",
                target: Some(("session", &row.id.to_string())),
                detail: json!({ "phone": number }),
                ip: ctx.ip_text().as_deref(),
                request_id: Some(&ctx.request_id),
                at: OffsetDateTime::now_utc(),
            }
            .write(&state.db)
            .await?;
            Ok(json!({
                "pairing_code": pairing.pairing_code,
                "status": pairing.status,
            }))
        }
        Err(e) if matches!(e.status(), Some(400 | 409)) => Err(ApiError::conflict(
            "pairing_not_available",
            "no pairing code right now: the session is not started or already linked, or the \
             number belongs to another session",
        )),
        Err(e) => Err(node_failed(state, &node, &e).await),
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
    delete_for(&state, &tenant.caller(), &ctx, session_path(id)?).await
}

/// Deletes one of the caller's sessions on its node and gives it up (`204`).
pub async fn delete_for(
    state: &AppState,
    caller: &Caller,
    ctx: &RequestContext,
    id: Uuid,
) -> Result<StatusCode, ApiError> {
    let row = find(state, caller.tenant_id, id).await?;
    if !row.self_service {
        return Err(ApiError::Forbidden {
            code: "not_self_service",
            message: "this session was assigned by the operator and is managed by them".to_owned(),
        });
    }
    // On the node first: only a session that is really gone there is given up here.
    let deleted_on_node = match state.nodes.get(&row.node) {
        Some(node) => {
            match gateway(&node)?.delete_session(&row.remote_id).await {
                Ok(()) => {}
                Err(e) if e.status() == Some(409) => {
                    return Err(ApiError::conflict(
                        "session_busy",
                        "the session is being started or stopped right now; try again in a moment",
                    ));
                }
                Err(e) => return Err(node_failed(state, &node, &e).await),
            }
            true
        }
        // This instance cannot reach the session's node (it has no key for it, or the node was
        // removed). That says nothing about the session: it is given up here, and the poller
        // of an instance that can reach the node deletes it there.
        None => false,
    };
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    if !store::retire_session(&mut tx, caller.tenant_id, row.id, now, !deleted_on_node).await? {
        return Err(ApiError::NotFound("no such session"));
    }
    Record {
        actor: &caller.actor,
        tenant_id: Some(caller.tenant_id),
        action: "session.delete",
        target: Some(("session", &row.id.to_string())),
        detail: json!({
            "node": row.node,
            "phone": row.phone,
            "deleted_on_node": deleted_on_node,
        }),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: now,
    }
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// What [`after_poll`] did on one node.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CleanupReport {
    /// Sessions of creations nobody finished, deleted on the node.
    pub orphans_removed: usize,
    /// Sessions given up on an instance that could not reach the node, deleted on it now.
    pub deleted: usize,
    pub failed: usize,
}

/// A creation nobody finished is given up after this long: twice what its one request to the
/// node may take, and time for the database.
fn creation_grace(node: &Node) -> time::Duration {
    time::Duration::try_from(node.timeout * 2).unwrap_or(time::Duration::MINUTE)
        + time::Duration::seconds(30)
}

/// Runs after a successful poll of `node`, with the sessions the node listed: finishes what
/// requests could not.
///
/// - A creation whose request was cut off before the node's answer was recorded: if the node
///   has a session of that name, it is deleted there. Its row never had an owner.
/// - A session its tenant deleted on an instance that could not reach this node: deleted on
///   the node now.
pub async fn after_poll(
    state: &AppState,
    node: &Node,
    client: &NodeClient,
    listed: &[RemoteSession],
    now: OffsetDateTime,
) -> anyhow::Result<CleanupReport> {
    let mut report = CleanupReport::default();
    let name = node.name.as_str();
    let gone_again = |e: &NodeError| e.is_connect();

    store::abandon_stale_provisions(&state.db, name, now - creation_grace(node), now).await?;
    for provision in store::abandoned_provisions(&state.db, name).await? {
        let on_node = listed
            .iter()
            .find(|s| s.name.as_deref() == Some(provision.remote_name.as_str()));
        match on_node {
            Some(session) => match client.delete_session(&session.id).await {
                Ok(()) => {
                    store::drop_provision(&state.db, provision.id).await?;
                    report.orphans_removed += 1;
                    tracing::warn!(node = name, session = %session.id,
                        "a session whose creation was never finished was deleted on the node");
                    audit::system(
                        state,
                        Some(provision.tenant_id),
                        "provisioning",
                        "session.unfinished_removed",
                        Some(("session", &provision.id.to_string())),
                        json!({ "node": name }),
                    )
                    .await;
                }
                Err(e) => {
                    report.failed += 1;
                    tracing::warn!(node = name, session = %session.id, error = %e,
                        "deleting a session whose creation was never finished failed");
                    if gone_again(&e) {
                        breaker::record_failure(state, name, &e.to_string(), false, now).await?;
                        return Ok(report);
                    }
                }
            },
            // Not on the node. It is kept a while in case the node finishes a creation it
            // was slow with; then there is nothing to wait for.
            None if provision
                .abandoned_at
                .is_some_and(|at| at < now - UNFINISHED_KEEP) =>
            {
                store::drop_provision(&state.db, provision.id).await?;
            }
            None => {}
        }
    }

    for (id, remote_id) in store::sessions_to_delete(&state.db, name, DELETES_PER_POLL).await? {
        match client.delete_session(&remote_id).await {
            Ok(()) => {
                store::session_deleted_on_node(&state.db, id, now).await?;
                report.deleted += 1;
                tracing::info!(node = name, session = %remote_id,
                    "a session its tenant had deleted was deleted on the node");
            }
            Err(e) => {
                report.failed += 1;
                tracing::warn!(node = name, session = %remote_id, error = %e,
                    "deleting a session its tenant had deleted failed; trying again");
                if gone_again(&e) {
                    breaker::record_failure(state, name, &e.to_string(), false, now).await?;
                    return Ok(report);
                }
            }
        }
    }
    Ok(report)
}
