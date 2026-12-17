//! The operator Console's API, `/console/v1`: everything the CLI does, for operators in a
//! browser, and "view as tenant". Reference: `docs/console-api.md`.
//!
//! Only with `console.enabled`. Operators are App users with the operator flag, which only the
//! CLI grants (`msgproxy user operator grant`), and they need two-factor login on. They log in
//! here with their App account; the Console's login cookie has its own path (`/console`) and is
//! a login of its own, which never opens the App's routes, and the reverse.
//!
//! - Anybody who is not a logged-in operator is answered `404`, so the Console does not reveal
//!   itself (the login itself answers a non-operator as it answers a wrong password).
//! - Every call is audited as the operator (actor type `operator`, with the user's id): a change
//!   in the transaction that makes it (through `src/ops.rs`, the code the CLI runs), a read
//!   before it is answered (`console.read`, or `tenant.view_as` in the tenant's own log).
//! - Message texts stay hidden unless an operator opens one, which is recorded in the tenant's
//!   log (`message.text_viewed`).

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::accounts::{self, User};
use crate::api::{self, EventsQuery, ReplayRequest, SessionResponse, bad_body, bad_query};
use crate::app_api::{self, Door, LoginRequest, TwoFactorLoginRequest, UserView};
use crate::app_core::{self, MessagesQuery};
use crate::audit::{Actor, Record};
use crate::auth::{Caller, RequestContext};
use crate::config::Provider;
use crate::error::ApiError;
use crate::ops::{self, LimitArg, PlanChange, Who};
use crate::quota;
use crate::state::AppState;
use crate::store::{self, AuditFilter, MessageFilter};

/// Minutes of sends the overview shows.
pub const SENDS_MINUTES: i64 = 30;
/// Recent messages and audit records on a tenant's page.
const TENANT_MESSAGES: i64 = 20;
const TENANT_AUDIT: i64 = 50;

const NO_TENANT: &str = "no such tenant";

pub fn router(state: &AppState) -> Router<AppState> {
    let public = Router::new()
        .route("/console/v1/login", post(login))
        .route("/console/v1/login/two-factor", post(login_two_factor))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            accounts::limit_by_address,
        ))
        // The printable invoice's stylesheet and script: no secret in them.
        .route(
            "/console/v1/invoice.css",
            get(crate::app_billing::invoice_css),
        )
        .route(
            "/console/v1/invoice.js",
            get(crate::app_billing::invoice_js),
        );
    let view = "/console/v1/view/{id}";
    let private = Router::new()
        .route("/console/v1/me", get(me))
        .route("/console/v1/logout", post(logout))
        .route("/console/v1/overview", get(overview))
        .route("/console/v1/tenants", get(list_tenants))
        .route(
            "/console/v1/tenants/{id}",
            get(get_tenant).delete(delete_tenant),
        )
        .route("/console/v1/tenants/{id}/plan", post(set_tenant_plan))
        .route("/console/v1/tenants/{id}/suspend", post(suspend_tenant))
        .route("/console/v1/tenants/{id}/reinstate", post(reinstate_tenant))
        .route("/console/v1/tenants/{id}/events", get(tenant_events))
        .route(
            "/console/v1/tenants/{id}/deletion",
            axum::routing::delete(cancel_deletion),
        )
        .route("/console/v1/deletions", get(list_deletions))
        .route(
            "/console/v1/tenants/{id}/events/replay",
            post(replay_tenant_events),
        )
        .route(
            "/console/v1/tenants/{id}/events/{event_id}/replay",
            post(replay_tenant_event),
        )
        .route("/console/v1/plans", get(list_plans))
        .route(
            "/console/v1/plans/{name}",
            put(set_plan).delete(delete_plan),
        )
        .route("/console/v1/nodes", get(list_nodes).post(add_node))
        .route(
            "/console/v1/nodes/{name}",
            axum::routing::delete(remove_node),
        )
        .route("/console/v1/nodes/{name}/enable", post(enable_node))
        .route("/console/v1/nodes/{name}/disable", post(disable_node))
        .route("/console/v1/nodes/{name}/reset", post(reset_node))
        .route("/console/v1/sessions", get(list_sessions))
        .route("/console/v1/sessions/assign", post(assign_session))
        .route("/console/v1/sessions/unassign", post(unassign_session))
        .route("/console/v1/messages", get(list_messages))
        .route("/console/v1/messages/{id}", get(get_message))
        .route("/console/v1/messages/{id}/text", post(open_message_text))
        .route("/console/v1/webhooks", get(troubled_webhooks))
        .route("/console/v1/audit-logs", get(audit_logs))
        .route("/console/v1/operators", get(operators))
        .route("/console/v1/backups", get(backups))
        .route("/console/v1/backups/now", post(backup_now))
        .route("/console/v1/backups/restore/review", post(review_restore))
        // Billing (phase 4).
        .merge(crate::console_billing::routes())
        // View as tenant: the App's pages a viewer reads, read-only.
        .route(view, get(app_api::get_workspace))
        .route(&format!("{view}/members"), get(app_api::list_members))
        .merge(app_core::viewer_routes(view))
        .route_layer(middleware::from_fn_with_state(state.clone(), audit_reads))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            accounts::authenticate_console,
        ));
    public.merge(private).layer(middleware::from_fn_with_state(
        state.clone(),
        accounts::same_origin,
    ))
}

// ---- helpers ------------------------------------------------------------------------------------

fn rfc3339(at: OffsetDateTime) -> String {
    at.format(&Rfc3339).unwrap_or_default()
}

fn query<T>(q: Result<Query<T>, QueryRejection>) -> Result<T, ApiError> {
    q.map(|Query(q)| q).map_err(|e| bad_query(&e))
}

pub(crate) fn tenant_path(path: Result<Path<Uuid>, PathRejection>) -> Result<Uuid, ApiError> {
    path.map(|Path(id)| id)
        .map_err(|_| ApiError::NotFound(NO_TENANT))
}

fn name_path(path: Result<Path<String>, PathRejection>) -> Result<String, ApiError> {
    path.map(|Path(name)| name)
        .map_err(|_| ApiError::NotFound("no such route"))
}

/// The operator and the request, for the audit records of a change.
pub(crate) struct Operator {
    actor: Actor,
    ip: Option<String>,
    request_id: String,
}

impl Operator {
    pub(crate) fn new(user: &User, ctx: &RequestContext) -> Self {
        Self {
            actor: user.actor(),
            ip: ctx.ip_text(),
            request_id: ctx.request_id.clone(),
        }
    }

    pub(crate) fn who(&self) -> Who<'_> {
        Who {
            actor: &self.actor,
            ip: self.ip.as_deref(),
            request_id: Some(&self.request_id),
        }
    }
}

/// The tenant's id if it exists.
pub(crate) async fn existing_tenant(
    state: &AppState,
    id: Uuid,
) -> Result<store::TenantSummary, ApiError> {
    let now = OffsetDateTime::now_utc();
    store::tenant_summaries(
        &state.db,
        Some(id),
        quota::day_start(now),
        quota::month_start(now),
    )
    .await?
    .pop()
    .ok_or(ApiError::NotFound(NO_TENANT))
}

/// The tenant as the caller of the logic `/v1` shares, acting as the operator.
async fn caller_for(state: &AppState, user: &User, tenant_id: Uuid) -> Result<Caller, ApiError> {
    existing_tenant(state, tenant_id).await?;
    Ok(Caller {
        tenant_id,
        plan: store::tenant_plan(&state.db, tenant_id).await?,
        actor: user.actor(),
        api_key_id: None,
        member: None,
    })
}

/// Middleware of every Console route with a login: a read is recorded before it is answered.
/// Changes record themselves, in their own transaction. "View as tenant" is recorded in the
/// tenant's own log (`tenant.view_as`), so the tenant sees it.
async fn audit_reads(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    request: Request,
    next: Next,
) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    if method == Method::GET && path != "/console/v1/me" {
        let view_of = path
            .strip_prefix("/console/v1/view/")
            .and_then(|rest| rest.split('/').next())
            .and_then(|id| id.parse::<Uuid>().ok());
        let actor = user.actor();
        let ip = ctx.ip_text();
        let record = Record {
            actor: &actor,
            tenant_id: view_of,
            action: if view_of.is_some() {
                "tenant.view_as"
            } else {
                "console.read"
            },
            target: None,
            detail: json!({ "path": path, "query": request.uri().query() }),
            ip: ip.as_deref(),
            request_id: Some(&ctx.request_id),
            at: OffsetDateTime::now_utc(),
        };
        // A tenant id that is not one would break the record's foreign key: there is nothing
        // to view, and nothing to record but the read.
        let written = match view_of {
            Some(id) if existing_tenant(&state, id).await.is_err() => {
                Record {
                    tenant_id: None,
                    action: "console.read",
                    ..record
                }
                .write(&state.db)
                .await
            }
            _ => record.write(&state.db).await,
        };
        if let Err(e) = written {
            return ApiError::from(e).into_response();
        }
    }
    next.run(request).await
}

// ---- login --------------------------------------------------------------------------------------

async fn login(
    State(state): State<AppState>,
    ctx: RequestContext,
    headers: HeaderMap,
    body: Result<Json<LoginRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    app_api::password_login(&state, &ctx, &headers, req, Door::Console).await
}

async fn login_two_factor(
    State(state): State<AppState>,
    ctx: RequestContext,
    headers: HeaderMap,
    body: Result<Json<TwoFactorLoginRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    app_api::two_factor_login(&state, &ctx, &headers, req, Door::Console).await
}

async fn logout(State(state): State<AppState>, user: User) -> Result<Response, ApiError> {
    store::delete_user_session(&state.db, user.session_id).await?;
    Ok(app_api::logged_out_of(
        &state,
        accounts::CONSOLE_COOKIE_PATH,
    ))
}

/// The operator, the login's CSRF token, and the App's address. Shaped as the App's `GET /me`
/// (with no workspaces), so that the App's pages work inside the Console's "view as tenant".
async fn me(State(state): State<AppState>, user: User) -> Json<Value> {
    Json(json!({
        "user": UserView::from(&user),
        "operator": true,
        "csrf_token": user.csrf_token,
        "recovery_codes_left": null,
        "workspaces": [],
        "app_url": state.config.app.url,
        "api_url": state.config.app.api_url.as_deref().or(state.config.app.url.as_deref()),
    }))
}

// ---- overview -----------------------------------------------------------------------------------

/// The figures of `/metrics`, for people without Grafana: the queue, sends per minute by
/// outcome, nodes with an open circuit, numbers that cannot send, webhook endpoints in trouble.
async fn overview(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let now = OffsetDateTime::now_utc();
    let queue = store::queue_stats(&state.db, now).await?;
    let events = store::event_stats(&state.db, now).await?;
    let first = minute_of(now) - time::Duration::minutes(SENDS_MINUTES - 1);
    let rows = store::sends_per_minute(&state.db, first).await?;
    let minutes = sends_by_minute(&rows, first, SENDS_MINUTES);
    let mut totals = serde_json::Map::new();
    for (_, outcome, n) in &rows {
        let entry = totals.entry(outcome.clone()).or_insert(json!(0));
        *entry = json!(entry.as_i64().unwrap_or(0) + n);
    }
    let nodes = ops::list_nodes(&state.db, &state.nodes, now).await?;
    let open: Vec<&ops::NodeInfo> = nodes.iter().filter(|n| n.circuit != "closed").collect();
    let disabled: Vec<&ops::NodeInfo> = nodes.iter().filter(|n| n.in_use != "yes").collect();
    let sessions = ops::list_sessions(&state, now).await?;
    let assigned: Vec<&ops::SessionInfo> =
        sessions.iter().filter(|s| s.tenant_id.is_some()).collect();
    let not_ready: Vec<&&ops::SessionInfo> = assigned.iter().filter(|s| !s.eligible).collect();
    let troubled = store::troubled_endpoints(&state.db, now).await?;
    let paused = troubled
        .iter()
        .filter(|e| e.paused_until.is_some_and(|u| u > now))
        .count();
    let tenants = store::list_tenants(&state.db).await?;
    let backups = crate::backups::status(&state.db, now).await?;
    Ok(Json(json!({
        "at": rfc3339(now),
        "queue": {
            "queued": queue.queued,
            "sending": queue.sending,
            "due": queue.due,
            "oldest_due_secs": queue.oldest_due_secs.max(0.0),
        },
        "sends": { "from": rfc3339(first), "minutes": minutes, "totals": totals },
        "nodes": { "total": nodes.len(), "open": open, "disabled": disabled },
        "numbers": {
            "assigned": assigned.len(),
            "ready": assigned.len() - not_ready.len(),
            "not_ready": not_ready,
            "unassigned": sessions.len() - assigned.len(),
        },
        "webhooks": {
            "paused": paused,
            "failing": troubled.len() - paused,
            "events_pending": events.pending,
            "events_delivering": events.delivering,
        },
        "tenants": {
            "total": tenants.len(),
            "suspended": tenants.iter().filter(|t| t.status == "suspended").count(),
        },
        "backups": {
            "state": backups.state,
            "problems": backups.problems,
            "last_backup_at": backups.last_backup.map(|b| rfc3339(b.finished_at)),
            "restore_to_review": backups
                .restored
                .filter(|r| r.reviewed.is_none())
                .map(|r| rfc3339(r.at)),
        },
    })))
}

// ---- backups ------------------------------------------------------------------------------------

/// `GET /console/v1/backups`: the state of the database backups. Read only: backups are taken
/// and restored with the backup service's commands (docs/operations.md).
async fn backups(State(state): State<AppState>) -> Result<Json<crate::backups::Status>, ApiError> {
    Ok(Json(
        crate::backups::status(&state.db, OffsetDateTime::now_utc()).await?,
    ))
}

/// `POST /console/v1/backups/now`: asks the backup service for a backup. It runs on the server,
/// within 30 seconds; the request's `finished_at` and `ok` say how it went.
async fn backup_now(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let op = Operator::new(&user, &ctx);
    let request =
        crate::backups::request_backup(&state.db, op.who(), OffsetDateTime::now_utc()).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "request": request }))))
}

/// `POST /console/v1/backups/restore/review`: an operator went through the checklist after the
/// newest restore.
async fn review_restore(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
) -> Result<Json<Value>, ApiError> {
    let op = Operator::new(&user, &ctx);
    let restored =
        crate::backups::review_restore(&state.db, op.who(), OffsetDateTime::now_utc()).await?;
    Ok(Json(json!({ "restored": restored })))
}

fn minute_of(at: OffsetDateTime) -> OffsetDateTime {
    at.replace_second(0)
        .and_then(|t| t.replace_nanosecond(0))
        .unwrap_or(at)
}

/// Every minute from `first`, `count` of them, with the sends of each by outcome (zeros where
/// there were none).
pub fn sends_by_minute(
    rows: &[(OffsetDateTime, String, i64)],
    first: OffsetDateTime,
    count: i64,
) -> Vec<Value> {
    (0..count)
        .map(|i| {
            let minute = first + time::Duration::minutes(i);
            let mut outcomes = serde_json::Map::new();
            for (at, outcome, n) in rows {
                if *at == minute {
                    outcomes.insert(outcome.clone(), json!(n));
                }
            }
            json!({ "minute": rfc3339(minute), "by_outcome": outcomes })
        })
        .collect()
}

// ---- tenants ------------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct TenantView {
    id: Uuid,
    name: String,
    display_name: String,
    plan: String,
    status: String,
    status_reason: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    status_changed_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    /// The subscription's status (`trialing`, `active`, `past_due`, `suspended`,
    /// `cancelled`); `null` when the tenant is not billed.
    billing_status: Option<String>,
    messages_today: i64,
    messages_month: i64,
    numbers: i64,
    members: i64,
    #[serde(with = "time::serde::rfc3339::option")]
    last_message_at: Option<OffsetDateTime>,
}

impl From<store::TenantSummary> for TenantView {
    fn from(t: store::TenantSummary) -> Self {
        Self {
            display_name: t.display_name.unwrap_or_else(|| t.name.clone()),
            id: t.id,
            name: t.name,
            plan: t.plan,
            status: t.status,
            status_reason: t.status_reason,
            status_changed_at: t.status_changed_at,
            created_at: t.created_at,
            billing_status: t.billing_status,
            messages_today: t.messages_today,
            messages_month: t.messages_month,
            numbers: t.numbers,
            members: t.members,
            last_message_at: t.last_message_at,
        }
    }
}

async fn list_tenants(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let now = OffsetDateTime::now_utc();
    let tenants: Vec<TenantView> = store::tenant_summaries(
        &state.db,
        None,
        quota::day_start(now),
        quota::month_start(now),
    )
    .await?
    .into_iter()
    .map(Into::into)
    .collect();
    Ok(Json(json!({ "tenants": tenants })))
}

/// A tenant's page: its standing and usage, members, numbers, key prefixes, recent messages
/// (no texts), webhook endpoint and recent audit records.
async fn get_tenant(
    State(state): State<AppState>,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let id = tenant_path(path)?;
    let tenant = existing_tenant(&state, id).await?;
    let now = OffsetDateTime::now_utc();
    let caller = Caller {
        tenant_id: id,
        plan: store::tenant_plan(&state.db, id).await?,
        actor: Actor::System {
            component: "console",
        },
        api_key_id: None,
        member: None,
    };
    let usage = api::usage(&state, &caller).await?;
    let members: Vec<Value> = store::workspace_members(&state.db, id)
        .await?
        .into_iter()
        .map(|m| {
            json!({
                "user_id": m.user_id, "email": m.email, "name": m.name, "role": m.role,
                "joined_at": rfc3339(m.created_at),
            })
        })
        .collect();
    let numbers: Vec<SessionResponse> = api::sessions_of(&state, id).await?;
    let keys: Vec<Value> = store::tenant_api_keys(&state.db, id)
        .await?
        .into_iter()
        .map(|k| {
            json!({
                "id": k.id, "name": k.name, "prefix": k.prefix,
                "created_at": rfc3339(k.created_at),
                "created_by": k.created_by_email,
                "last_used_at": k.last_used_at.map(rfc3339),
            })
        })
        .collect();
    let messages = message_list(&state, id, &MessageFilter::default(), TENANT_MESSAGES).await?;
    let endpoint = store::endpoint(&state.db, id).await?;
    let webhook = endpoint.as_ref().map(|e| {
        json!({
            "url": e.url,
            "state": app_core::endpoint_state(Some(e), now),
            "consecutive_failures": e.consecutive_failures,
            "paused_until": e.paused_until.filter(|u| *u > now).map(rfc3339),
            "last_error": e.last_error,
            "last_success_at": e.last_success_at.map(rfc3339),
        })
    });
    let audit = api::audit_page(
        &state,
        AuditFilter {
            tenant_id: Some(id),
            ..AuditFilter::default()
        },
        Some(TENANT_AUDIT),
    )
    .await?;
    let (trial, billing) = crate::console_billing::tenant_billing(&state, id).await?;
    let mut tx = state.db.begin().await?;
    let deletion = store::lock_deletion(&mut tx, id)
        .await?
        .map(|d| crate::deletion::DeletionView::new(&d, now));
    tx.rollback().await?;
    Ok(Json(json!({
        "deletion": deletion,
        "tenant": TenantView::from(tenant),
        "usage": usage,
        "members": members,
        "numbers": numbers,
        "keys": keys,
        "messages": messages,
        "webhook": webhook,
        "audit": audit["records"],
        "trial": trial,
        "billing": billing,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanRequest {
    plan: String,
}

async fn set_tenant_plan(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<PlanRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let id = tenant_path(path)?;
    let op = Operator::new(&user, &ctx);
    ops::set_tenant_plan(&state.db, op.who(), id, &req.plan).await?;
    Ok(Json(
        json!({ "tenant": TenantView::from(existing_tenant(&state, id).await?) }),
    ))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SuspendRequest {
    #[serde(default)]
    reason: Option<String>,
}

async fn suspend_tenant(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<SuspendRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let req = body.map(|Json(r)| r).or_else(|e| match e {
        // No body at all is no reason.
        JsonRejection::MissingJsonContentType(_) => Ok(SuspendRequest::default()),
        other => Err(bad_body(other)),
    })?;
    let id = tenant_path(path)?;
    let op = Operator::new(&user, &ctx);
    let changed =
        ops::set_tenant_suspended(&state.db, op.who(), id, true, req.reason.as_deref()).await?;
    Ok(Json(json!({
        "changed": changed,
        "tenant": TenantView::from(existing_tenant(&state, id).await?),
    })))
}

async fn reinstate_tenant(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let id = tenant_path(path)?;
    let op = Operator::new(&user, &ctx);
    let changed = ops::set_tenant_suspended(&state.db, op.who(), id, false, None).await?;
    Ok(Json(json!({
        "changed": changed,
        "tenant": TenantView::from(existing_tenant(&state, id).await?),
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteTenantRequest {
    /// The tenant's name, typed again.
    confirm: String,
}

async fn delete_tenant(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<DeleteTenantRequest>, JsonRejection>,
) -> Result<Json<ops::DeletedTenant>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let id = tenant_path(path)?;
    let op = Operator::new(&user, &ctx);
    Ok(Json(
        ops::delete_tenant(
            &state.db,
            op.who(),
            id,
            &req.confirm,
            state.config.data.export_dir.as_deref(),
        )
        .await?,
    ))
}

/// `GET /console/v1/deletions`: workspaces being deleted, the soonest purge first.
async fn list_deletions(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let now = OffsetDateTime::now_utc();
    let deletions: Vec<Value> = store::list_deletions(&state.db)
        .await?
        .into_iter()
        .map(|row| {
            let mut v = json!(crate::deletion::DeletionView::new(&row.deletion, now));
            v["name"] = json!(row.name);
            v["display_name"] = json!(row.display_name.unwrap_or_else(|| row.name.clone()));
            v
        })
        .collect();
    Ok(Json(json!({
        "deletions": deletions,
        "grace_days": state.config.data.deletion_grace_days,
    })))
}

/// `DELETE /console/v1/tenants/{id}/deletion`: an operator cancels a workspace's deletion
/// during its grace period, as its owner can.
async fn cancel_deletion(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let id = tenant_path(path)?;
    let op = Operator::new(&user, &ctx);
    let mut tx = state.db.begin().await?;
    crate::deletion::cancel(&mut tx, &state, op.who(), id, OffsetDateTime::now_utc()).await?;
    tx.commit().await?;
    let status = store::tenant_status(&state.db, id).await?;
    Ok(Json(json!({ "status": status })))
}

async fn tenant_events(
    State(state): State<AppState>,
    path: Result<Path<Uuid>, PathRejection>,
    q: Result<Query<EventsQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let q = query(q)?;
    let id = tenant_path(path)?;
    existing_tenant(&state, id).await?;
    Ok(Json(api::events_page(&state, id, q).await?))
}

/// Replays a tenant's events on its behalf, as `POST /v1/events/replay` does for the tenant.
async fn replay_tenant_events(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<ReplayRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let caller = caller_for(&state, &user, tenant_path(path)?).await?;
    Ok(Json(api::replay_many(&state, &caller, &ctx, req).await?))
}

async fn replay_tenant_event(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<Json<api::EventResponse>, ApiError> {
    let Ok(Path((tenant_id, event_id))) = path else {
        return Err(ApiError::NotFound("no such event"));
    };
    let caller = caller_for(&state, &user, tenant_id).await?;
    Ok(Json(
        api::replay_one(&state, &caller, &ctx, event_id).await?,
    ))
}

// ---- plans --------------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct PlanView {
    name: String,
    requests_per_minute: Option<i32>,
    burst: Option<i32>,
    messages_per_day: Option<i64>,
    messages_per_month: Option<i64>,
    max_queued: Option<i64>,
    max_sessions: Option<i32>,
    /// Days message texts are kept; `null`: forever.
    retention_days: Option<i32>,
    tenants: i64,
    public: bool,
    prices: Vec<store::PriceRow>,
}

fn plan_view(
    p: store::PlanRow,
    tenants: i64,
    public: bool,
    prices: &[store::PriceRow],
    retention_days: Option<i32>,
) -> PlanView {
    PlanView {
        public,
        retention_days,
        prices: prices
            .iter()
            .filter(|x| x.plan == p.name)
            .cloned()
            .collect(),
        name: p.name,
        requests_per_minute: p.requests_per_minute,
        burst: p.burst,
        messages_per_day: p.messages_per_day,
        messages_per_month: p.messages_per_month,
        max_queued: p.max_queued,
        max_sessions: p.max_sessions,
        tenants,
    }
}

async fn list_plans(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let mut plans = Vec::new();
    let public = store::public_plan_names(&state.db).await?;
    let prices = store::plan_prices(&state.db, None).await?;
    let retentions = store::plan_retentions(&state.db).await?;
    for p in store::list_plans(&state.db).await? {
        let tenants = store::plan_tenant_count(&state.db, &p.name).await?;
        let is_public = public.contains(&p.name);
        let retention = retentions.get(&p.name).copied().flatten();
        plans.push(plan_view(p, tenants, is_public, &prices, retention));
    }
    Ok(Json(json!({ "plans": plans })))
}

/// A limit in a JSON body: absent keeps it, `null` removes it, a number sets it.
fn limit_field<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<i64>>, D::Error> {
    Option::<i64>::deserialize(d).map(Some)
}

/// `PUT /console/v1/plans/{name}`: as `plan set`. Each limit absent keeps its value (no limit
/// for a new plan), `null` removes it, a number (not negative) sets it.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanBody {
    #[serde(default, deserialize_with = "limit_field")]
    pub requests_per_minute: Option<Option<i64>>,
    #[serde(default, deserialize_with = "limit_field")]
    pub burst: Option<Option<i64>>,
    #[serde(default, deserialize_with = "limit_field")]
    pub messages_per_day: Option<Option<i64>>,
    #[serde(default, deserialize_with = "limit_field")]
    pub messages_per_month: Option<Option<i64>>,
    #[serde(default, deserialize_with = "limit_field")]
    pub max_queued: Option<Option<i64>>,
    #[serde(default, deserialize_with = "limit_field")]
    pub max_sessions: Option<Option<i64>>,
    /// Days message texts are kept; `null`: forever. Absent keeps it (90 for a new plan).
    #[serde(default, deserialize_with = "limit_field")]
    pub retention_days: Option<Option<i64>>,
    /// Offered on the pricing page; absent keeps it.
    #[serde(default)]
    pub public: Option<bool>,
    /// Prices to set (`amount` in the currency's minor unit) or remove (`amount` null); the
    /// others stay.
    #[serde(default)]
    pub prices: Vec<PriceBody>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceBody {
    pub currency: String,
    pub interval: String,
    pub amount: Option<i64>,
}

impl PlanBody {
    /// The change `plan set` would make with these flags.
    pub fn change(&self) -> Result<PlanChange, ApiError> {
        let arg = |what: &str, given: Option<Option<i64>>| match given {
            Some(Some(n)) if n < 0 => Err(ApiError::invalid(
                "invalid_plan",
                format!("`{what}` must not be negative (null: no limit)"),
            )),
            other => Ok(other.map(LimitArg)),
        };
        Ok(PlanChange {
            requests_per_minute: arg("requests_per_minute", self.requests_per_minute)?,
            burst: arg("burst", self.burst)?,
            messages_per_day: arg("messages_per_day", self.messages_per_day)?,
            messages_per_month: arg("messages_per_month", self.messages_per_month)?,
            max_queued: arg("max_queued", self.max_queued)?,
            max_sessions: arg("max_sessions", self.max_sessions)?,
            retention_days: arg("retention_days", self.retention_days)?,
            public: self.public,
            prices: self
                .prices
                .iter()
                .map(|p| ops::PriceChange {
                    currency: p.currency.clone(),
                    cycle: p.interval.clone(),
                    amount: p.amount,
                })
                .collect(),
        })
    }
}

async fn set_plan(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<PlanBody>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(body) = body.map_err(bad_body)?;
    let name = name_path(path)?;
    let change = body.change()?;
    let op = Operator::new(&user, &ctx);
    let (plan, created) = ops::set_plan(&state.db, op.who(), &name, &change).await?;
    let tenants = store::plan_tenant_count(&state.db, &name).await?;
    let public = store::plan_public(&state.db, &name).await?.unwrap_or(false);
    let prices = store::plan_prices(&state.db, Some(&name)).await?;
    let retention = store::plan_retention(&state.db, &name).await?.flatten();
    let plan = plan_view(plan, tenants, public, &prices, retention);
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(plan)).into_response())
}

async fn delete_plan(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<String>, PathRejection>,
) -> Result<StatusCode, ApiError> {
    let name = name_path(path)?;
    let op = Operator::new(&user, &ctx);
    ops::delete_plan(&state.db, op.who(), &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- nodes --------------------------------------------------------------------------------------

async fn list_nodes(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let nodes = ops::list_nodes(&state.db, &state.nodes, OffsetDateTime::now_utc()).await?;
    Ok(Json(json!({
        "nodes": nodes,
        // Whether nodes can be added here: their secrets are sealed with the secret key.
        "can_add": state.nodes.key().is_some(),
    })))
}

/// `POST /console/v1/nodes`: as `node add`. The key, webhook secret and verify token are
/// sealed under the secret key and never answered or recorded, except a verify token made up
/// here, which is answered this once (Meta must be told it).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeBody {
    name: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    api_key: String,
    #[serde(default)]
    webhook_secret: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    verify_token: Option<String>,
    #[serde(default)]
    api_version: Option<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    max_sessions: Option<i64>,
    #[serde(default)]
    replace: bool,
    /// Call the node before adding it (default).
    #[serde(default)]
    check: Option<bool>,
}

/// After a change of the nodes, this instance uses it at once (the others within one poll).
async fn reload_nodes(state: &AppState) {
    if let Err(e) = state.nodes.reload(&state.db).await {
        tracing::warn!(error = %e, "reading the nodes after a change failed");
    }
}

async fn add_node(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    body: Result<Json<NodeBody>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(b) = body.map_err(bad_body)?;
    let provider = match b.provider.as_deref() {
        None | Some("") => Provider::OpenWa,
        Some(p) => Provider::parse(p).ok_or_else(|| {
            ApiError::invalid("invalid_node", "`provider` must be openwa or meta-cloud")
        })?,
    };
    let op = Operator::new(&user, &ctx);
    let added = ops::add_node(
        &state.db,
        &state.config,
        &state.nodes,
        op.who(),
        ops::NodeAdd {
            name: b.name.trim().to_owned(),
            provider,
            base_url: b.base_url,
            api_key: b.api_key,
            webhook_secret: b.webhook_secret,
            account_id: b.account_id,
            verify_token: b.verify_token,
            api_version: b.api_version,
            timeout_secs: b.timeout_secs.unwrap_or(30),
            max_sessions: b.max_sessions,
            replace: b.replace,
            check: b.check.unwrap_or(true),
        },
    )
    .await?;
    reload_nodes(&state).await;
    let status = if added.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(added)).into_response())
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveNodeQuery {
    #[serde(default)]
    force: bool,
}

async fn remove_node(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<String>, PathRejection>,
    q: Result<Query<RemoveNodeQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let q = query(q)?;
    let name = name_path(path)?;
    let op = Operator::new(&user, &ctx);
    let assigned = ops::remove_node(&state.db, &state.nodes, op.who(), &name, q.force).await?;
    reload_nodes(&state).await;
    Ok(Json(
        json!({ "removed": name, "assigned_sessions": assigned }),
    ))
}

async fn node_action(
    state: &AppState,
    user: &User,
    ctx: &RequestContext,
    path: Result<Path<String>, PathRejection>,
    action: &str,
) -> Result<Json<Value>, ApiError> {
    let name = name_path(path)?;
    let op = Operator::new(user, ctx);
    match action {
        "enable" => ops::set_node_enabled(&state.db, &state.nodes, op.who(), &name, true).await?,
        "disable" => ops::set_node_enabled(&state.db, &state.nodes, op.who(), &name, false).await?,
        _ => ops::reset_node(&state.db, &state.nodes, op.who(), &name).await?,
    }
    reload_nodes(state).await;
    let node = ops::list_nodes(&state.db, &state.nodes, OffsetDateTime::now_utc())
        .await?
        .into_iter()
        .find(|n| n.name == name);
    Ok(Json(json!({ "node": node })))
}

async fn enable_node(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    node_action(&state, &user, &ctx, path, "enable").await
}

async fn disable_node(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    node_action(&state, &user, &ctx, path, "disable").await
}

async fn reset_node(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    node_action(&state, &user, &ctx, path, "reset").await
}

// ---- numbers ------------------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionsQuery {
    /// Only sessions of no tenant (`true`) or of a tenant (`false`).
    #[serde(default)]
    unassigned: Option<bool>,
    #[serde(default)]
    tenant: Option<Uuid>,
    #[serde(default)]
    node: Option<String>,
}

/// Every session on every node, with its health and its tenant.
async fn list_sessions(
    State(state): State<AppState>,
    q: Result<Query<SessionsQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let q = query(q)?;
    let now = OffsetDateTime::now_utc();
    let sessions: Vec<Value> = ops::list_sessions(&state, now)
        .await?
        .into_iter()
        .filter(|s| q.unassigned.is_none_or(|u| u == s.tenant_id.is_none()))
        .filter(|s| q.tenant.is_none_or(|t| s.tenant_id == Some(t)))
        .filter(|s| q.node.as_deref().is_none_or(|n| s.node == n))
        .map(|s| {
            let mut v = serde_json::to_value(&s).unwrap_or_default();
            let words: Vec<Value> = s
                .reasons
                .iter()
                .map(|r| json!({ "code": r, "text": app_core::explain(r, None, now) }))
                .collect();
            v["explanations"] = json!(words);
            v
        })
        .collect();
    let tenants: Vec<Value> = store::list_tenants(&state.db)
        .await?
        .into_iter()
        .map(|t| json!({ "id": t.id, "name": t.name }))
        .collect();
    Ok(Json(json!({ "sessions": sessions, "tenants": tenants })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AssignRequest {
    node: String,
    /// The session's id on the node.
    session: String,
    tenant_id: Uuid,
    #[serde(default)]
    pool: Option<String>,
}

async fn assign_session(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    body: Result<Json<AssignRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let op = Operator::new(&user, &ctx);
    let pool = req.pool.as_deref().unwrap_or(api::DEFAULT_POOL);
    let id = ops::assign_session(
        &state.db,
        &state.nodes,
        op.who(),
        &req.node,
        &req.session,
        req.tenant_id,
        pool,
    )
    .await?;
    Ok(Json(
        json!({ "id": id, "tenant_id": req.tenant_id, "pool": pool }),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnassignRequest {
    node: String,
    session: String,
}

async fn unassign_session(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    body: Result<Json<UnassignRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let op = Operator::new(&user, &ctx);
    let id = ops::unassign_session(&state.db, op.who(), &req.node, &req.session).await?;
    Ok(Json(json!({ "id": id })))
}

// ---- messages -----------------------------------------------------------------------------------

/// The message log of one tenant, as the App's, with a tenant to choose. Without `tenant`,
/// only `id` finds a message (of any tenant).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConsoleMessagesQuery {
    #[serde(default)]
    tenant: Option<Uuid>,
    #[serde(default)]
    recipient: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    session: Option<Uuid>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    since: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    until: Option<OffsetDateTime>,
    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default)]
    id: Option<Uuid>,
    #[serde(default)]
    before: Option<Uuid>,
    #[serde(default)]
    limit: Option<i64>,
}

/// A page of a tenant's messages, newest first, with each text's length only.
async fn message_list(
    state: &AppState,
    tenant_id: Uuid,
    filter: &MessageFilter,
    limit: i64,
) -> Result<Vec<Value>, ApiError> {
    Ok(store::list_messages(&state.db, tenant_id, filter, 0, limit)
        .await?
        .into_iter()
        .map(|row| {
            let mut v =
                serde_json::to_value(api::MessageResponse::from(row.view)).unwrap_or_default();
            v["tenant_id"] = json!(tenant_id);
            v["text_length"] = json!(row.body_length);
            v
        })
        .collect())
}

async fn list_messages(
    State(state): State<AppState>,
    q: Result<Query<ConsoleMessagesQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let q = query(q)?;
    let tenant_id = match (q.tenant, q.id) {
        (Some(t), _) => t,
        (None, Some(id)) => match store::message_tenant(&state.db, id).await? {
            Some(t) => t,
            None => return Ok(Json(json!({ "messages": [], "next_before": null }))),
        },
        (None, None) => {
            return Err(ApiError::invalid(
                "invalid_query",
                "choose a tenant (`tenant`), or look a message up by its `id`",
            ));
        }
    };
    existing_tenant(&state, tenant_id).await?;
    let limit = api::page_limit(q.limit)?;
    let before = match q.before {
        None => None,
        Some(id) => {
            let view = store::message_view(&state.db, tenant_id, id)
                .await?
                .ok_or_else(|| ApiError::invalid("invalid_query", "`before` is not a message"))?;
            Some((view.created_at, view.id))
        }
    };
    let filter = app_core::checked_filter(
        &MessagesQuery {
            recipient: q.recipient,
            status: q.status,
            session: q.session,
            since: q.since,
            until: q.until,
            idempotency_key: q.idempotency_key,
            id: q.id,
            before: q.before,
            limit: q.limit,
        },
        before,
    )?;
    let messages = message_list(&state, tenant_id, &filter, limit).await?;
    let next_before = (i64::try_from(messages.len()).ok() == Some(limit))
        .then(|| messages.last().map(|m| m["id"].clone()))
        .flatten();
    Ok(Json(
        json!({ "messages": messages, "next_before": next_before }),
    ))
}

fn message_path(path: Result<Path<Uuid>, PathRejection>) -> Result<Uuid, ApiError> {
    path.map(|Path(id)| id)
        .map_err(|_| ApiError::NotFound("no such message"))
}

/// A message's page, as the App's, without its text.
async fn get_message(
    State(state): State<AppState>,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let id = message_path(path)?;
    let tenant_id = store::message_tenant(&state.db, id)
        .await?
        .ok_or(ApiError::NotFound("no such message"))?;
    let tenant = existing_tenant(&state, tenant_id).await?;
    let mut page = app_core::message_page(&state, tenant_id, id, false).await?;
    page["tenant"] = json!({ "id": tenant.id, "name": tenant.name });
    Ok(Json(page))
}

/// `POST …/messages/{id}/text`: an operator opens a message's text (or a template's
/// parameters). Recorded first, in the tenant's own log: no record, no text.
async fn open_message_text(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let id = message_path(path)?;
    let tenant_id = store::message_tenant(&state.db, id)
        .await?
        .ok_or(ApiError::NotFound("no such message"))?;
    let op = Operator::new(&user, &ctx);
    let target = id.to_string();
    op.who()
        .record(
            Some(tenant_id),
            "message.text_viewed",
            Some(("message", &target)),
            json!({}),
            OffsetDateTime::now_utc(),
        )
        .write(&state.db)
        .await?;
    let request = store::message_request(&state.db, tenant_id, id)
        .await?
        .ok_or(ApiError::NotFound("no such message"))?;
    let template = request.template.map(|t| t.0);
    Ok(Json(json!({
        "text": if template.is_none() { Some(request.body) } else { None },
        "template": template,
    })))
}

// ---- webhooks -----------------------------------------------------------------------------------

/// Tenants' webhook endpoints whose last request failed, or that are paused.
async fn troubled_webhooks(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let now = OffsetDateTime::now_utc();
    let endpoints: Vec<Value> = store::troubled_endpoints(&state.db, now)
        .await?
        .into_iter()
        .map(|e| {
            let paused = e.paused_until.filter(|u| *u > now);
            json!({
                "tenant_id": e.tenant_id,
                "tenant_name": e.tenant_name,
                "url": e.url,
                "state": if paused.is_some() { "paused" } else { "failing" },
                "consecutive_failures": e.consecutive_failures,
                "paused_until": paused.map(rfc3339),
                "last_success_at": e.last_success_at.map(rfc3339),
                "last_failure_at": e.last_failure_at.map(rfc3339),
                "last_error": e.last_error,
                "failed_events": e.failed_events,
            })
        })
        .collect();
    Ok(Json(json!({ "endpoints": endpoints })))
}

// ---- audit log ----------------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditQuery {
    #[serde(default)]
    tenant: Option<Uuid>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    actor_type: Option<String>,
    #[serde(default)]
    actor_id: Option<String>,
    #[serde(default)]
    before: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
    /// Include the records of what operators read (`console.read`). Default: left out.
    #[serde(default)]
    reads: bool,
}

/// The whole audit log, every actor kind, newest first.
async fn audit_logs(
    State(state): State<AppState>,
    q: Result<Query<AuditQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let q = query(q)?;
    if let Some(kind) = q.actor_type.as_deref().filter(|k| !k.is_empty())
        && !["api_key", "operator", "system", "user"].contains(&kind)
    {
        return Err(ApiError::invalid(
            "invalid_query",
            "`actor_type` must be api_key, operator, system or user",
        ));
    }
    let filter = AuditFilter {
        tenant_id: q.tenant,
        action: q.action.filter(|a| !a.is_empty()),
        before: q.before,
        actor_type: q.actor_type.filter(|a| !a.is_empty()),
        actor_id: q.actor_id.filter(|a| !a.is_empty()),
        hide_reads: !q.reads,
    };
    let limit = api::page_limit(q.limit)?;
    let rows = store::list_audit(&state.db, &filter, limit).await?;
    let next_before = (i64::try_from(rows.len()).ok() == Some(limit))
        .then(|| rows.last().map(|r| r.id))
        .flatten();
    // Records name tenants by id; the Console shows their names.
    let names: std::collections::HashMap<Uuid, String> = store::list_tenants(&state.db)
        .await?
        .into_iter()
        .map(|t| (t.id, t.name))
        .collect();
    let records: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let tenant_id = row.tenant_id;
            let mut v = serde_json::to_value(api::AuditResponse::from(row)).unwrap_or_default();
            v["tenant_id"] = json!(tenant_id);
            v["tenant_name"] = json!(tenant_id.and_then(|id| names.get(&id).cloned()));
            v
        })
        .collect();
    Ok(Json(
        json!({ "records": records, "next_before": next_before }),
    ))
}

// ---- operators ----------------------------------------------------------------------------------

/// Who may log in to the Console. Read-only: operators are made with the CLI.
async fn operators(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let operators: Vec<Value> = store::list_users(&state.db, true)
        .await?
        .into_iter()
        .map(|u| {
            json!({
                "id": u.id,
                "email": u.email,
                "name": u.name,
                "operator_since": u.operator_since.map(rfc3339),
                "two_factor_enabled": u.totp_enabled_at.is_some(),
                "disabled": u.disabled_at.is_some(),
                "last_seen_at": u.last_seen_at.map(rfc3339),
            })
        })
        .collect();
    Ok(Json(json!({ "operators": operators })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_minute_is_listed_with_its_sends() {
        let first = time::macros::datetime!(2026-12-11 10:00 UTC);
        let rows = vec![
            (first, "sent".to_owned(), 3),
            (first, "ambiguous".to_owned(), 1),
            (first + time::Duration::minutes(2), "sent".to_owned(), 5),
        ];
        let minutes = sends_by_minute(&rows, first, 3);
        assert_eq!(minutes.len(), 3);
        assert_eq!(minutes[0]["minute"], "2026-12-11T10:00:00Z");
        assert_eq!(
            minutes[0]["by_outcome"],
            json!({ "sent": 3, "ambiguous": 1 })
        );
        assert_eq!(minutes[1]["by_outcome"], json!({}));
        assert_eq!(minutes[2]["by_outcome"], json!({ "sent": 5 }));
        assert_eq!(
            minute_of(time::macros::datetime!(2026-12-11 10:07:42.5 UTC)),
            time::macros::datetime!(2026-12-11 10:07 UTC)
        );
    }

    #[test]
    fn a_plan_body_says_what_to_keep_remove_and_set() {
        let body: PlanBody = serde_json::from_value(json!({
            "requests_per_minute": 600,
            "messages_per_day": null,
        }))
        .unwrap();
        let change = body.change().unwrap();
        assert_eq!(change.requests_per_minute, Some(LimitArg(Some(600))));
        assert_eq!(
            change.messages_per_day,
            Some(LimitArg(None)),
            "null removes"
        );
        assert_eq!(change.burst, None, "absent keeps");
        let negative: PlanBody = serde_json::from_value(json!({ "max_queued": -1 })).unwrap();
        assert!(negative.change().is_err());
        assert!(serde_json::from_value::<PlanBody>(json!({ "price": 1 })).is_err());
    }
}
