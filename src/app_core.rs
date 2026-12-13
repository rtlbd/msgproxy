//! The dashboard's workspace pages, `/app/v1/workspaces/{id}/…`: overview, numbers, messages,
//! test messages, API keys, the webhook endpoint and its events, usage and the audit log.
//! Reference: `docs/app-api.md`.
//!
//! Where `/v1` has the same thing, the logic is the one `/v1` uses (`src/api.rs`,
//! `src/provisioning.rs`), called with a [`Caller`] made from the membership: only
//! authentication differs. The workspace always comes from the membership of the logged-in
//! person, never from a request body, and a workspace the person is not a member of answers
//! `404` whether it exists or not.
//!
//! | Role | Here |
//! |---|---|
//! | viewer | reads the overview, numbers, messages (texts as length and first characters), inbound messages, usage |
//! | developer | + API keys, the webhook endpoint, events and replays, test messages, the audit log |
//! | admin, owner | + adds, links, restarts and deletes numbers; reads message texts |

use std::time::Instant;

use axum::body::Body;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::accounts::{self, Role, User};
use crate::api::{
    self, DeliveryResponse, EventResponse, EventsQuery, MessageResponse, ReplayRequest,
    SendRequest, SessionResponse, WebhookRequest, bad_body, bad_query,
};
use crate::app_api::{NO_WORKSPACE, require};
use crate::audit::Record;
use crate::auth::{self, Caller, RequestContext};
use crate::error::ApiError;
use crate::provisioning::{self, CreateSession, PairingRequest};
use crate::ratelimit::Decision;
use crate::state::AppState;
use crate::store::{
    self, AttemptRow, AuditFilter, EndpointRow, EventFilter, MessageFilter, MessageListRow,
    WorkspaceRow,
};
use crate::{events, phone, quota, stats, webhooks};

/// Characters of a text everybody may see: the length and these first characters.
pub const PREVIEW_CHARS: i32 = 20;
/// Days of the overview's chart, today included.
pub const CHART_DAYS: i64 = 30;
/// Messages read from the database at a time while a CSV export streams.
const EXPORT_PAGE: i64 = 500;

/// The pages a viewer reads, under `w` (a path ending in the workspace id, `{id}`). Only
/// reads: the Console mounts these for an operator's "view as tenant".
pub fn viewer_routes(w: &str) -> Router<AppState> {
    Router::new()
        .route(&format!("{w}/overview"), get(overview))
        .route(&format!("{w}/usage"), get(usage))
        .route(&format!("{w}/sessions"), get(list_sessions))
        .route(&format!("{w}/sessions/{{session_id}}"), get(get_session))
        .route(&format!("{w}/messages"), get(list_messages))
        .route(&format!("{w}/messages/{{message_id}}"), get(get_message))
        .route(&format!("{w}/inbound"), get(list_inbound))
}

pub fn routes() -> Router<AppState> {
    let w = "/app/v1/workspaces/{id}";
    Router::new()
        .route(&format!("{w}/overview"), get(overview))
        .route(&format!("{w}/usage"), get(usage))
        .route(
            &format!("{w}/sessions"),
            get(list_sessions).post(create_session),
        )
        .route(
            &format!("{w}/sessions/{{session_id}}"),
            get(get_session).delete(delete_session),
        )
        .route(
            &format!("{w}/sessions/{{session_id}}/start"),
            post(start_session),
        )
        .route(&format!("{w}/sessions/{{session_id}}/qr"), get(session_qr))
        .route(
            &format!("{w}/sessions/{{session_id}}/pairing-code"),
            post(pairing_code),
        )
        .route(&format!("{w}/messages"), get(list_messages).post(send_test))
        .route(&format!("{w}/messages/export"), get(export_messages))
        .route(&format!("{w}/messages/{{message_id}}"), get(get_message))
        .route(&format!("{w}/inbound"), get(list_inbound))
        .route(&format!("{w}/keys"), get(list_keys).post(create_key))
        .route(&format!("{w}/keys/{{key_id}}"), delete(revoke_key))
        .route(
            &format!("{w}/webhook"),
            get(get_webhook).put(put_webhook).delete(delete_webhook),
        )
        .route(&format!("{w}/webhook/secret"), post(rotate_secret))
        .route(&format!("{w}/webhook/test"), post(test_webhook))
        .route(&format!("{w}/webhook/deliveries"), get(list_deliveries))
        .route(&format!("{w}/events"), get(list_events))
        .route(&format!("{w}/events/replay"), post(replay_events))
        .route(&format!("{w}/events/{{event_id}}"), get(get_event))
        .route(
            &format!("{w}/events/{{event_id}}/replay"),
            post(replay_event),
        )
        .route(&format!("{w}/audit-logs"), get(audit_logs))
}

// ---- membership ---------------------------------------------------------------------------------

/// The person's membership of the workspace in the path, with the role an action needs.
pub(crate) struct Member {
    pub(crate) workspace: WorkspaceRow,
    pub(crate) role: Role,
    /// The workspace as the caller of the logic shared with `/v1`, acting as the person.
    pub(crate) caller: Caller,
}

impl Member {
    /// Whether the person may read message texts: admins and the owner.
    fn reads_texts(&self) -> bool {
        self.role >= Role::Admin
    }
}

/// The membership of `user` in `tenant_id`, if it has at least `min`.
pub(crate) async fn member(
    state: &AppState,
    user: &User,
    tenant_id: Uuid,
    min: Role,
) -> Result<Member, ApiError> {
    let workspace = crate::app_api::workspace_of(state, user, tenant_id)
        .await?
        .ok_or(ApiError::NotFound(NO_WORKSPACE))?;
    let role = require(&workspace.role, min)?;
    let plan = store::tenant_plan(&state.db, workspace.id).await?;
    Ok(Member {
        caller: Caller {
            tenant_id: workspace.id,
            plan,
            actor: user.actor(),
            api_key_id: None,
            // An operator viewing the workspace has no membership to check again (and only
            // reads: the Console mounts only the pages a viewer may read).
            member: (!user.console).then_some((user.id, min)),
        },
        workspace,
        role,
    })
}

/// The workspace id of the path; a malformed one is a workspace that does not exist.
pub(crate) fn workspace_id(path: Result<Path<Uuid>, PathRejection>) -> Result<Uuid, ApiError> {
    path.map(|Path(id)| id)
        .map_err(|_| ApiError::NotFound(NO_WORKSPACE))
}

/// The workspace id and the id of what is in it; a malformed one does not exist.
pub(crate) fn both_ids(
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
    what: &'static str,
) -> Result<(Uuid, Uuid), ApiError> {
    path.map(|Path(ids)| ids)
        .map_err(|_| ApiError::NotFound(what))
}

pub(crate) fn query<T>(q: Result<Query<T>, QueryRejection>) -> Result<T, ApiError> {
    q.map(|Query(q)| q).map_err(|e| bad_query(&e))
}

fn rfc3339(at: OffsetDateTime) -> String {
    at.format(&Rfc3339).unwrap_or_default()
}

// ---- overview -----------------------------------------------------------------------------------

/// A reason a number cannot send, as a code and in words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Explanation {
    pub code: String,
    pub text: String,
}

/// What a reason of `GET /v1/sessions` means, in words a customer understands.
pub fn explain(code: &str, cooldown_until: Option<OffsetDateTime>, now: OffsetDateTime) -> String {
    match code {
        "engine_not_loaded" => "Not running on its gateway: restart it".to_owned(),
        "stale" => "Not heard from recently: its gateway may be unreachable".to_owned(),
        "cooling_down" => match cooldown_until.map(|until| until - now) {
            Some(left) if left.is_positive() => {
                format!("Resting after a failed send, back in {}", in_words(left))
            }
            _ => "Resting after a failed send, back shortly".to_owned(),
        },
        "minute_budget_exhausted" => "Sent as much as it may this minute".to_owned(),
        "day_budget_exhausted" => "Sent as much as it may today".to_owned(),
        "idle" => "Not active on WhatsApp for a while".to_owned(),
        "node_not_configured" => "Its gateway is not configured any more".to_owned(),
        "node_disabled" => "Its gateway was taken out of use by the operator".to_owned(),
        "node_circuit_open" => "Its gateway is not answering; msgproxy keeps trying".to_owned(),
        "restricted_blocked" => "Blocked from sending by WhatsApp".to_owned(),
        _ => {
            if let Some(kind) = code.strip_prefix("restricted_") {
                return format!("Restricted by WhatsApp ({})", kind.replace('_', " "));
            }
            match code.strip_prefix("status_") {
                Some("qr_ready") => "Waiting to be linked: scan the QR code".to_owned(),
                Some("disconnected") => "Disconnected from WhatsApp".to_owned(),
                Some("initializing" | "starting") => "Starting up".to_owned(),
                Some("authenticating") => "Linking to WhatsApp".to_owned(),
                Some("action_required") => "WhatsApp needs action on the phone".to_owned(),
                Some("failed") => "Failed on its gateway: restart it".to_owned(),
                Some("gone") => "Deleted".to_owned(),
                Some("pending") => "Pending approval at Meta".to_owned(),
                Some("banned") => "Banned by WhatsApp".to_owned(),
                Some("restricted") => "Restricted by WhatsApp".to_owned(),
                Some("not_on_cloud_api") => "Not registered for the Cloud API".to_owned(),
                Some(other) => format!("Not ready (WhatsApp says {})", other.replace('_', " ")),
                None => code.replace('_', " "),
            }
        }
    }
}

/// `2 min`, `45 s`, `3 h`: a short wait in words.
fn in_words(d: time::Duration) -> String {
    let secs = d.whole_seconds().max(1);
    if secs < 60 {
        format!("{secs} s")
    } else if secs < 3600 {
        format!("{} min", (secs + 59) / 60)
    } else {
        format!("{} h", (secs + 3599) / 3600)
    }
}

/// Reasons that pass on their own within minutes: a number with only these does not need
/// anybody's attention.
const PASSING: [&str; 3] = [
    "cooling_down",
    "minute_budget_exhausted",
    "day_budget_exhausted",
];

/// Whether a number needs somebody's attention: it cannot send for a reason that does not
/// pass on its own, or its quality rating is low.
pub fn needs_attention(reasons: &[String], quality: Option<&str>) -> bool {
    reasons.iter().any(|r| !PASSING.contains(&r.as_str()))
        || matches!(quality, Some("yellow" | "red"))
}

/// A number's reasons in words, and a low quality rating among them.
pub fn explanations(s: &SessionResponse, now: OffsetDateTime) -> Vec<Explanation> {
    let mut out: Vec<Explanation> = s
        .reasons
        .iter()
        .map(|code| Explanation {
            code: code.clone(),
            text: explain(code, s.cooldown_until, now),
        })
        .collect();
    if let Some(q @ ("yellow" | "red")) = s.quality.as_deref() {
        out.push(Explanation {
            code: format!("quality_{q}"),
            text: format!("Quality rating {q} at Meta: fewer messages go through it"),
        });
    }
    out
}

/// The state of a webhook endpoint in one word: `none`, `disabled`, `paused`, `failing` or
/// `healthy`.
pub fn endpoint_state(row: Option<&EndpointRow>, now: OffsetDateTime) -> &'static str {
    match row {
        None => "none",
        Some(e) if !e.enabled => "disabled",
        Some(e) if e.paused_until.is_some_and(|until| until > now) => "paused",
        Some(e) if e.consecutive_failures > 0 => "failing",
        Some(_) => "healthy",
    }
}

/// A number as the dashboard shows it: as `GET /v1/sessions`, with its reasons in words.
#[derive(Debug, Serialize)]
struct NumberView {
    #[serde(flatten)]
    session: SessionResponse,
    explanations: Vec<Explanation>,
    needs_attention: bool,
}

fn number_view(session: SessionResponse, now: OffsetDateTime) -> NumberView {
    NumberView {
        explanations: explanations(&session, now),
        needs_attention: needs_attention(&session.reasons, session.quality.as_deref()),
        session,
    }
}

async fn overview(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let m = member(&state, &user, workspace_id(id)?, Role::Viewer).await?;
    let tenant_id = m.caller.tenant_id;
    let now = OffsetDateTime::now_utc();
    let today = now.date();
    let first = today
        .checked_sub(time::Duration::days(CHART_DAYS - 1))
        .unwrap_or(today);
    let month = quota::month_start(now);
    let from = first.min(month);
    let rows = store::daily_stats(&state.db, tenant_id, from, today).await?;
    let all = stats::days(&rows, from, today);
    let chart: Vec<&stats::Day> = all.iter().filter(|d| d.day >= first.to_string()).collect();
    let this_month: Vec<stats::Day> = all
        .iter()
        .filter(|d| d.day >= month.to_string())
        .cloned()
        .collect();
    let today_counts = all.last().cloned();

    let usage = api::usage(&state, &m.caller).await?;
    let sessions = api::sessions_of(&state, tenant_id).await?;
    let total = sessions.len();
    let ready = sessions.iter().filter(|s| s.eligible).count();
    let attention: Vec<NumberView> = sessions
        .into_iter()
        .map(|s| number_view(s, now))
        .filter(|n| n.needs_attention)
        .collect();
    let endpoint = store::endpoint(&state.db, tenant_id).await?;
    let webhook = json!({
        "state": endpoint_state(endpoint.as_ref(), now),
        "url": endpoint.as_ref().map(|e| e.url.clone()),
        "consecutive_failures": endpoint.as_ref().map(|e| e.consecutive_failures),
        "paused_until": endpoint.as_ref()
            .and_then(|e| e.paused_until.filter(|u| *u > now)).map(rfc3339),
        "last_error": endpoint.as_ref().and_then(|e| e.last_error.clone()),
        "last_success_at": endpoint.as_ref().and_then(|e| e.last_success_at).map(rfc3339),
    });
    let updated = store::stats_updated_at(&state.db, tenant_id).await?;
    Ok(Json(json!({
        "today": {
            "accepted": usage["messages"]["day"]["used"],
            "by_status": today_counts.map(|d| d.by_status).unwrap_or_default(),
        },
        "month": {
            "accepted": usage["messages"]["month"]["used"],
            "by_status": stats::totals(&this_month),
        },
        "usage": usage,
        "numbers": { "total": total, "ready": ready, "attention": attention },
        "webhook": webhook,
        "chart": { "from": first.to_string(), "to": today.to_string(), "days": chart },
        "stats_updated_at": updated.map(rfc3339),
        "stats_interval_secs": state.config.stats.interval_secs,
    })))
}

async fn usage(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let m = member(&state, &user, workspace_id(id)?, Role::Viewer).await?;
    Ok(Json(api::usage(&state, &m.caller).await?))
}

// ---- numbers ------------------------------------------------------------------------------------

async fn list_sessions(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let m = member(&state, &user, workspace_id(id)?, Role::Viewer).await?;
    let now = OffsetDateTime::now_utc();
    let sessions: Vec<NumberView> = api::sessions_of(&state, m.caller.tenant_id)
        .await?
        .into_iter()
        .map(|s| number_view(s, now))
        .collect();
    let mut pools: Vec<&str> = sessions.iter().map(|s| s.session.pool.as_str()).collect();
    pools.sort_unstable();
    pools.dedup();
    let used = {
        let mut conn = state.db.acquire().await?;
        store::tenant_session_count(&mut conn, m.caller.tenant_id).await?
    };
    Ok(Json(json!({
        "sessions": sessions,
        "pools": pools,
        "limit": { "used": used, "limit": m.caller.plan.max_sessions },
        "can_manage": m.role >= Role::Admin,
    })))
}

async fn create_session(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<CreateSession>, JsonRejection>,
) -> Result<(StatusCode, Json<NumberView>), ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let m = member(&state, &user, workspace_id(id)?, Role::Admin).await?;
    let session = provisioning::create_for(state, m.caller, ctx, req).await?;
    Ok((
        StatusCode::CREATED,
        Json(number_view(session, OffsetDateTime::now_utc())),
    ))
}

async fn get_session(
    State(state): State<AppState>,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<Json<NumberView>, ApiError> {
    let (tenant_id, session_id) = both_ids(path, "no such session")?;
    let m = member(&state, &user, tenant_id, Role::Viewer).await?;
    let session = provisioning::get_for(&state, m.caller.tenant_id, session_id).await?;
    Ok(Json(number_view(session, OffsetDateTime::now_utc())))
}

async fn start_session(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<Json<NumberView>, ApiError> {
    let (tenant_id, session_id) = both_ids(path, "no such session")?;
    let m = member(&state, &user, tenant_id, Role::Admin).await?;
    let session = provisioning::start_for(&state, &m.caller, &ctx, session_id).await?;
    Ok(Json(number_view(session, OffsetDateTime::now_utc())))
}

/// The QR code links a phone to the workspace's number: as much a change as the pairing code.
async fn session_qr(
    State(state): State<AppState>,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let (tenant_id, session_id) = both_ids(path, "no such session")?;
    let m = member(&state, &user, tenant_id, Role::Admin).await?;
    Ok(Json(
        provisioning::qr_for(&state, m.caller.tenant_id, session_id).await?,
    ))
}

async fn pairing_code(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
    body: Result<Json<PairingRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let (tenant_id, session_id) = both_ids(path, "no such session")?;
    let m = member(&state, &user, tenant_id, Role::Admin).await?;
    Ok(Json(
        provisioning::pairing_for(&state, &m.caller, &ctx, session_id, req).await?,
    ))
}

async fn delete_session(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<StatusCode, ApiError> {
    let (tenant_id, session_id) = both_ids(path, "no such session")?;
    let m = member(&state, &user, tenant_id, Role::Admin).await?;
    provisioning::delete_for(&state, &m.caller, &ctx, session_id).await
}

// ---- messages -----------------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessagesQuery {
    #[serde(default)]
    pub recipient: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    /// A session id: the number of the latest attempt.
    #[serde(default)]
    pub session: Option<Uuid>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub since: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub until: Option<OffsetDateTime>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub id: Option<Uuid>,
    /// The `id` of the last message of the previous page.
    #[serde(default)]
    pub before: Option<Uuid>,
    #[serde(default)]
    pub limit: Option<i64>,
}

/// Checks the filters of the message log. `before` is the position of the request's
/// `before` message, looked up by the caller.
pub fn checked_filter(
    q: &MessagesQuery,
    before: Option<(OffsetDateTime, Uuid)>,
) -> Result<MessageFilter, ApiError> {
    let bad = |m: &str| ApiError::invalid("invalid_query", m);
    let recipient = match q.recipient.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(raw) => Some(
            phone::normalize(raw)
                .ok_or_else(|| bad("`recipient` must be a phone number in international format"))?,
        ),
    };
    let status = match q.status.as_deref() {
        None | Some("") => None,
        Some(s) if stats::STATUSES.contains(&s) => Some(s.to_owned()),
        Some(_) => {
            return Err(bad(&format!(
                "`status` must be one of {}",
                stats::STATUSES.join(", ")
            )));
        }
    };
    if let (Some(since), Some(until)) = (q.since, q.until)
        && since > until
    {
        return Err(bad("`since` is later than `until`"));
    }
    let idempotency_key = q
        .idempotency_key
        .as_deref()
        .filter(|k| !k.is_empty())
        .map(str::to_owned);
    if idempotency_key.as_ref().is_some_and(|k| k.len() > 255) {
        return Err(bad("`idempotency_key` is at most 255 characters"));
    }
    Ok(MessageFilter {
        recipient,
        status,
        session_id: q.session,
        since: q.since,
        until: q.until,
        idempotency_key,
        id: q.id,
        before,
    })
}

/// A message in the log: as `GET /v1/messages/{id}`, with the length and first characters of
/// its text.
#[derive(Debug, Serialize)]
struct MessageListView {
    #[serde(flatten)]
    message: MessageResponse,
    text_length: i32,
    text_preview: String,
}

impl From<MessageListRow> for MessageListView {
    fn from(row: MessageListRow) -> Self {
        Self {
            message: row.view.into(),
            text_length: row.body_length,
            text_preview: row.body_prefix,
        }
    }
}

async fn before_message(
    state: &AppState,
    tenant_id: Uuid,
    before: Option<Uuid>,
) -> Result<Option<(OffsetDateTime, Uuid)>, ApiError> {
    let Some(id) = before else { return Ok(None) };
    let view = store::message_view(&state.db, tenant_id, id)
        .await?
        .ok_or_else(|| ApiError::invalid("invalid_query", "`before` is not a message"))?;
    Ok(Some((view.created_at, view.id)))
}

async fn list_messages(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    q: Result<Query<MessagesQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let q = query(q)?;
    let m = member(&state, &user, workspace_id(id)?, Role::Viewer).await?;
    let tenant_id = m.caller.tenant_id;
    let limit = api::page_limit(q.limit)?;
    let before = before_message(&state, tenant_id, q.before).await?;
    let filter = checked_filter(&q, before)?;
    let rows = store::list_messages(&state.db, tenant_id, &filter, PREVIEW_CHARS, limit).await?;
    let next_before = (i64::try_from(rows.len()).ok() == Some(limit))
        .then(|| rows.last().map(|r| r.view.id))
        .flatten();
    let messages: Vec<MessageListView> = rows.into_iter().map(Into::into).collect();
    Ok(Json(
        json!({ "messages": messages, "next_before": next_before }),
    ))
}

/// One field of a CSV line: quoted when it holds a separator, a quote or a line break, and
/// with a leading `'` when a spreadsheet would read it as a formula.
pub fn csv_field(value: &str) -> String {
    let guarded = if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{value}")
    } else {
        value.to_owned()
    };
    if guarded.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

const CSV_HEADER: [&str; 13] = [
    "id",
    "created_at",
    "status",
    "to",
    "number",
    "pool",
    "attempts",
    "idempotency_key",
    "template",
    "error",
    "sent_at",
    "text_length",
    "text",
];

fn csv_line(row: &MessageListRow, text: Option<&str>) -> String {
    let v = &row.view;
    let fields = [
        v.id.to_string(),
        rfc3339(v.created_at),
        v.status.clone(),
        v.recipient.clone(),
        v.session_phone.clone().unwrap_or_default(),
        v.pool.clone(),
        v.attempts.to_string(),
        v.idempotency_key.clone().unwrap_or_default(),
        v.template.clone().unwrap_or_default(),
        v.last_error.clone().unwrap_or_default(),
        v.sent_at.map(rfc3339).unwrap_or_default(),
        row.body_length.to_string(),
        text.unwrap_or_default().to_owned(),
    ];
    let mut line = fields
        .iter()
        .map(|f| csv_field(f))
        .collect::<Vec<_>>()
        .join(",");
    line.push_str("\r\n");
    line
}

/// `GET …/messages/export`: the filtered log as CSV, newest first, at most
/// `app.export_max_rows` messages. Streamed: read and sent a page at a time. The `text`
/// column is filled for admins and the owner only.
async fn export_messages(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    q: Result<Query<MessagesQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let q = query(q)?;
    let m = member(&state, &user, workspace_id(id)?, Role::Viewer).await?;
    let tenant_id = m.caller.tenant_id;
    let before = before_message(&state, tenant_id, q.before).await?;
    let filter = checked_filter(&q, before)?;
    let with_text = m.reads_texts();
    let max = state.config.app.export_max_rows;
    // Who took the messages away, and with which filter; never what they hold.
    Record {
        actor: &m.caller.actor,
        tenant_id: Some(tenant_id),
        action: "messages.export",
        target: None,
        detail: json!({
            "status": filter.status,
            "recipient": filter.recipient,
            "session": filter.session_id,
            "since": filter.since.map(rfc3339),
            "until": filter.until.map(rfc3339),
            "with_text": with_text,
        }),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: OffsetDateTime::now_utc(),
    }
    .write(&state.db)
    .await?;

    struct Cursor {
        state: AppState,
        filter: MessageFilter,
        sent: i64,
        header: bool,
        done: bool,
    }
    let start = Cursor {
        state,
        filter,
        sent: 0,
        header: true,
        done: false,
    };
    let stream = futures_util::stream::unfold(start, move |mut c| async move {
        if c.header {
            c.header = false;
            let mut head = CSV_HEADER.join(",");
            head.push_str("\r\n");
            return Some((Ok::<_, std::io::Error>(head), c));
        }
        if c.done || c.sent >= max {
            return None;
        }
        let page = EXPORT_PAGE.min(max - c.sent);
        let length = if with_text { i32::MAX } else { 0 };
        let rows = match store::list_messages(&c.state.db, tenant_id, &c.filter, length, page).await
        {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!(error = %e, "a message export failed");
                return Some((Err(std::io::Error::other("export failed")), c));
            }
        };
        if i64::try_from(rows.len()).unwrap_or(0) < page {
            c.done = true;
        }
        let last = rows.last()?;
        c.filter.before = Some((last.view.created_at, last.view.id));
        c.sent += i64::try_from(rows.len()).unwrap_or(0);
        let chunk: String = rows
            .iter()
            .map(|r| csv_line(r, with_text.then_some(r.body_prefix.as_str())))
            .collect();
        Some((Ok(chunk), c))
    });
    let name = format!(
        "messages-{}-{}.csv",
        m.workspace.name,
        OffsetDateTime::now_utc().date()
    );
    let mut response = Response::new(Body::from_stream(stream));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("x-export-limit", HeaderValue::from(max));
    Ok(response)
}

/// A step of a message's way, for its page: the status it reached and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    pub status: String,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    pub note: Option<String>,
}

/// The way a message went, put together from what is stored: its acceptance, every attempt,
/// when it was sent, and the events it caused (receipts, the end). The time of a status
/// reported by no event (`delivered` for a tenant without an endpoint, say) is the message's
/// last change.
pub fn timeline(
    view: &store::MessageView,
    attempts: &[AttemptRow],
    events: &[(String, OffsetDateTime)],
) -> Vec<Step> {
    let mut steps = vec![Step {
        status: "queued".to_owned(),
        at: view.created_at,
        note: None,
    }];
    for (i, a) in attempts.iter().enumerate() {
        steps.push(Step {
            status: "sending".to_owned(),
            at: a.started_at,
            note: Some(format!(
                "attempt {} through {}: {}",
                i + 1,
                a.session_phone.as_deref().unwrap_or("a number"),
                a.outcome.replace('_', " ")
            )),
        });
    }
    if let Some(at) = view.sent_at {
        steps.push(Step {
            status: "sent".to_owned(),
            at,
            note: None,
        });
    }
    for (kind, at) in events {
        let Some(status) = kind.strip_prefix("message.") else {
            continue;
        };
        // `sent` is known exactly from the message itself.
        if status == "sent" && view.sent_at.is_some() {
            continue;
        }
        if !steps.iter().any(|s| s.status == status) {
            steps.push(Step {
                status: status.to_owned(),
                at: *at,
                note: None,
            });
        }
    }
    let order = |s: &str| stats::STATUSES.iter().position(|x| *x == s).unwrap_or(0);
    // What it is now, if no step says so: reached at its last change.
    if !steps.iter().any(|s| s.status == view.status) {
        steps.push(Step {
            status: view.status.clone(),
            at: view.updated_at,
            note: view.last_error.clone(),
        });
    } else if let Some(last) = steps.iter_mut().rev().find(|s| s.status == view.status)
        && last.note.is_none()
        && matches!(view.status.as_str(), "failed" | "unknown")
    {
        last.note.clone_from(&view.last_error);
    }
    // Receipts that skipped a step (`read` without `delivered`) imply it.
    if view.status == "read" && !steps.iter().any(|s| s.status == "delivered") {
        let at = steps
            .iter()
            .find(|s| s.status == "read")
            .map_or(view.updated_at, |s| s.at);
        steps.push(Step {
            status: "delivered".to_owned(),
            at,
            note: Some("implied by the read receipt".to_owned()),
        });
    }
    steps.sort_by(|a, b| {
        a.at.cmp(&b.at)
            .then_with(|| order(&a.status).cmp(&order(&b.status)))
    });
    steps
}

/// An event as the dashboard shows it: with its delivery log, and each request's first
/// bytes of the answer.
#[derive(Debug, Serialize)]
struct EventView {
    #[serde(flatten)]
    event: EventResponse,
    log: Vec<DeliveryView>,
}

#[derive(Debug, Serialize)]
struct DeliveryView {
    #[serde(flatten)]
    delivery: DeliveryResponse,
    duration_ms: i64,
    response_excerpt: Option<String>,
}

impl From<store::DeliveryRow> for DeliveryView {
    fn from(d: store::DeliveryRow) -> Self {
        let duration_ms =
            i64::try_from((d.finished_at - d.started_at).whole_milliseconds()).unwrap_or(0);
        let response_excerpt = d.response_excerpt.clone();
        Self {
            delivery: d.into(),
            duration_ms,
            response_excerpt,
        }
    }
}

async fn event_view(state: &AppState, row: store::EventRow) -> Result<EventView, ApiError> {
    let log = store::event_deliveries(&state.db, row.id).await?;
    Ok(EventView {
        event: EventResponse::new(row, None),
        log: log.into_iter().map(Into::into).collect(),
    })
}

/// The first characters of a text that everybody may see.
pub fn preview(text: &str) -> String {
    text.chars()
        .take(usize::try_from(PREVIEW_CHARS).unwrap_or(20))
        .collect()
}

async fn get_message(
    State(state): State<AppState>,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let (tenant_id, message_id) = both_ids(path, "no such message")?;
    let m = member(&state, &user, tenant_id, Role::Viewer).await?;
    Ok(Json(
        message_page(&state, m.caller.tenant_id, message_id, m.reads_texts()).await?,
    ))
}

/// A message's page: the message, what was asked, every attempt, its timeline and its events.
/// The text, and a template's parameters, only `with_text`.
pub async fn message_page(
    state: &AppState,
    tenant_id: Uuid,
    message_id: Uuid,
    with_text: bool,
) -> Result<Value, ApiError> {
    let view = store::message_view(&state.db, tenant_id, message_id)
        .await?
        .ok_or(ApiError::NotFound("no such message"))?;
    let request = store::message_request(&state.db, tenant_id, message_id)
        .await?
        .ok_or(ApiError::NotFound("no such message"))?;
    let attempts = store::message_attempts(&state.db, tenant_id, message_id).await?;
    let event_rows = store::list_events(
        &state.db,
        tenant_id,
        &EventFilter {
            message_id: Some(message_id),
            ..EventFilter::default()
        },
        100,
    )
    .await?;
    let reported: Vec<(String, OffsetDateTime)> = event_rows
        .iter()
        .map(|e| (e.kind.clone(), e.created_at))
        .collect();
    let steps = timeline(&view, &attempts, &reported);
    let mut events = Vec::new();
    // Oldest first, as the timeline.
    for row in event_rows.into_iter().rev() {
        events.push(event_view(state, row).await?);
    }
    let reads = with_text;
    let template = request.template.map(|t| {
        let t = t.0;
        json!({
            "name": t["name"],
            "language": t["language"],
            // A template's parameters are its text.
            "components": if reads { t["components"].clone() } else { Value::Null },
        })
    });
    let attempts: Vec<Value> = attempts
        .into_iter()
        .map(|a| {
            json!({
                "session": { "id": a.session_id, "phone": a.session_phone },
                "started_at": rfc3339(a.started_at),
                "finished_at": rfc3339(a.finished_at),
                "duration_ms": (a.finished_at - a.started_at).whole_milliseconds(),
                "outcome": a.outcome,
                "http_status": a.http_status,
                "detail": a.detail,
            })
        })
        .collect();
    let body = request.body;
    Ok(json!({
        "message": MessageResponse::from(view),
        "text": if reads && template.is_none() { Some(body.clone()) } else { None },
        "text_visible": reads,
        "text_length": body.chars().count(),
        "text_preview": preview(&body),
        // The plan's retention ran out: the text (and a template's parameters) is gone.
        "text_removed_at": request.redacted_at.map(rfc3339),
        "template": template,
        "requested_session": request.requested_session_id,
        "pinned": request.pinned,
        "next_attempt_at": rfc3339(request.next_attempt_at),
        "queued_by": match request.api_key_prefix {
            Some(prefix) => json!({ "type": "api_key", "prefix": prefix }),
            None => json!({ "type": "dashboard" }),
        },
        "attempts": attempts,
        "timeline": steps,
        "events": events,
    }))
}

/// `POST …/messages`: a test message, by the same path as `POST /v1/messages` (checks, plan
/// rate limit, quotas, queue cap, `Idempotency-Key`, audit record), with the person as its
/// actor.
async fn send_test(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    headers: HeaderMap,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<SendRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let key = api::idempotency_key(&headers)?;
    let m = member(&state, &user, workspace_id(id)?, Role::Developer).await?;
    // The workspace's rate limit counts this request as it counts an API request.
    if let Some(rate) = auth::plan_rate(&m.caller.plan)
        && let Decision::Limited { retry_after } =
            state
                .limiter
                .check(m.caller.tenant_id, rate, Instant::now())
    {
        return Err(ApiError::RateLimited {
            per_minute: rate.per_minute,
            retry_after: retry_after.as_secs().max(1),
        });
    }
    let (status, view) = api::accept(&state, &m.caller, &ctx, key, req).await?;
    Ok(api::message_answer(status, MessageResponse::from(view)))
}

// ---- inbound messages ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageQuery {
    #[serde(default)]
    pub before: Option<Uuid>,
    #[serde(default)]
    pub limit: Option<i64>,
}

/// An inbound message from its event's payload, with its text only for those who may read it.
pub fn inbound_view(event: &store::EventRow, reads: bool) -> Value {
    let data = &event.payload.0["data"];
    let message = &data["message"];
    let text = message["text"].as_str().unwrap_or_default();
    json!({
        "event_id": event.id,
        "received_at": rfc3339(event.created_at),
        "delivery": event.status,
        "session": data["session"],
        "id": message["id"],
        "from": message["from"],
        "chat_id": message["chat_id"],
        "sender_name": message["sender_name"],
        "type": message["type"],
        "sent_at": message["sent_at"],
        "media": message["media"],
        "text": if reads { message["text"].clone() } else { Value::Null },
        "text_length": text.chars().count(),
        "text_preview": preview(text),
    })
}

/// `GET …/inbound`: messages people wrote to the workspace's numbers. They are kept as the
/// `message.received` events of the webhook endpoint (`webhooks.retention_days`), so there are
/// some only while the workspace has an endpoint that takes that type.
async fn list_inbound(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    q: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let q = query(q)?;
    let m = member(&state, &user, workspace_id(id)?, Role::Viewer).await?;
    let tenant_id = m.caller.tenant_id;
    let limit = api::page_limit(q.limit)?;
    let before = match q.before {
        None => None,
        Some(id) => {
            let cursor = store::event(&state.db, tenant_id, id)
                .await?
                .ok_or_else(|| ApiError::invalid("invalid_query", "`before` is not an event"))?;
            Some((cursor.created_at, cursor.id))
        }
    };
    let rows = store::list_events(
        &state.db,
        tenant_id,
        &EventFilter {
            kind: Some(events::MESSAGE_RECEIVED.to_owned()),
            before,
            ..EventFilter::default()
        },
        limit,
    )
    .await?;
    let next_before = (i64::try_from(rows.len()).ok() == Some(limit))
        .then(|| rows.last().map(|r| r.id))
        .flatten();
    let reads = m.reads_texts();
    let messages: Vec<Value> = rows.iter().map(|row| inbound_view(row, reads)).collect();
    let endpoint = store::endpoint(&state.db, m.caller.tenant_id).await?;
    let receiving = endpoint.as_ref().is_some_and(|e| {
        e.events.is_empty() || e.events.iter().any(|t| t == events::MESSAGE_RECEIVED)
    });
    Ok(Json(json!({
        "messages": messages,
        "next_before": next_before,
        "receiving": receiving,
    })))
}

// ---- API keys -----------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct KeyView {
    id: Uuid,
    name: String,
    prefix: String,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    created_by: Option<Value>,
    #[serde(with = "time::serde::rfc3339::option")]
    last_used_at: Option<OffsetDateTime>,
    /// Only in the answer that creates it.
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,
}

impl From<store::ApiKeyRow> for KeyView {
    fn from(k: store::ApiKeyRow) -> Self {
        Self {
            id: k.id,
            name: k.name,
            prefix: k.prefix,
            created_at: k.created_at,
            created_by: k
                .created_by
                .map(|id| json!({ "id": id, "email": k.created_by_email })),
            last_used_at: k.last_used_at,
            key: None,
        }
    }
}

async fn list_keys(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let m = member(&state, &user, workspace_id(id)?, Role::Developer).await?;
    let keys: Vec<KeyView> = store::tenant_api_keys(&state.db, m.caller.tenant_id)
        .await?
        .into_iter()
        .map(Into::into)
        .collect();
    Ok(Json(json!({ "keys": keys })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateKeyRequest {
    name: String,
}

async fn create_key(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<CreateKeyRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<KeyView>), ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let m = member(&state, &user, workspace_id(id)?, Role::Developer).await?;
    let name = accounts::clean_name(&req.name, "name")?;
    if name.is_empty() {
        return Err(ApiError::invalid(
            "invalid_name",
            "name must not be empty: say what uses the key",
        ));
    }
    let new = auth::generate();
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    m.caller.recheck(&mut tx).await?;
    let key_id = store::create_api_key(
        &mut *tx,
        &store::NewApiKey {
            tenant_id: m.caller.tenant_id,
            name: &name,
            prefix: &new.prefix,
            hash: &new.hash,
            created_by: Some(user.id),
            now,
        },
    )
    .await?;
    Record {
        actor: &m.caller.actor,
        tenant_id: Some(m.caller.tenant_id),
        action: "key.create",
        target: Some(("api_key", &key_id.to_string())),
        detail: json!({ "name": name, "prefix": new.prefix }),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: now,
    }
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(KeyView {
            id: key_id,
            name,
            prefix: new.prefix,
            created_at: now,
            created_by: Some(json!({ "id": user.id, "email": user.email })),
            last_used_at: None,
            key: Some(new.secret),
        }),
    ))
}

async fn revoke_key(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<StatusCode, ApiError> {
    let (tenant_id, key_id) = both_ids(path, "no such key")?;
    let m = member(&state, &user, tenant_id, Role::Developer).await?;
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    m.caller.recheck(&mut tx).await?;
    let prefix = store::revoke_tenant_api_key(&mut *tx, m.caller.tenant_id, key_id, now)
        .await?
        .ok_or(ApiError::NotFound("no such key"))?;
    Record {
        actor: &m.caller.actor,
        tenant_id: Some(m.caller.tenant_id),
        action: "key.revoke",
        target: Some(("api_key", &key_id.to_string())),
        detail: json!({ "prefix": prefix }),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: now,
    }
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- webhook endpoint and events ----------------------------------------------------------------

async fn get_webhook(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let m = member(&state, &user, workspace_id(id)?, Role::Developer).await?;
    let row = store::endpoint(&state.db, m.caller.tenant_id).await?;
    let now = OffsetDateTime::now_utc();
    let state_word = endpoint_state(row.as_ref(), now);
    let endpoint = row.map(|r| api::WebhookResponse::new(r, now, None));
    Ok(Json(json!({
        "endpoint": endpoint,
        "state": state_word,
        "event_types": events::TYPES,
    })))
}

async fn put_webhook(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<WebhookRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let m = member(&state, &user, workspace_id(id)?, Role::Developer).await?;
    let (status, endpoint) = api::set_webhook(&state, &m.caller, &ctx, req).await?;
    Ok((status, Json(endpoint)).into_response())
}

async fn rotate_secret(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<api::WebhookResponse>, ApiError> {
    let m = member(&state, &user, workspace_id(id)?, Role::Developer).await?;
    Ok(Json(api::rotate_secret(&state, &m.caller, &ctx).await?))
}

async fn delete_webhook(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<StatusCode, ApiError> {
    let m = member(&state, &user, workspace_id(id)?, Role::Developer).await?;
    api::remove_webhook(&state, &m.caller, &ctx).await
}

/// `POST …/webhook/test`: a signed `webhook.test` request to the endpoint now, whether it is
/// enabled or paused, and what it answered. Nothing is stored but the audit record.
async fn test_webhook(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<webhooks::TestResult>, ApiError> {
    let m = member(&state, &user, workspace_id(id)?, Role::Developer).await?;
    let (url, secret) = store::endpoint_target(&state.db, m.caller.tenant_id)
        .await?
        .ok_or(ApiError::NotFound("no webhook endpoint is configured"))?;
    let result = webhooks::send_test(&state, &url, &secret).await;
    Record {
        actor: &m.caller.actor,
        tenant_id: Some(m.caller.tenant_id),
        action: "webhook.test",
        target: Some(("webhook", &webhooks::origin_of(&url))),
        detail: json!({ "success": result.success, "http_status": result.http_status }),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: OffsetDateTime::now_utc(),
    }
    .write(&state.db)
    .await?;
    Ok(Json(result))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeliveriesQuery {
    /// `true`: only successful requests; `false`: only failed ones.
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    before: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
}

/// `GET …/webhook/deliveries`: every request made to the endpoint, newest first.
async fn list_deliveries(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    q: Result<Query<DeliveriesQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let q = query(q)?;
    let m = member(&state, &user, workspace_id(id)?, Role::Developer).await?;
    let limit = api::page_limit(q.limit)?;
    let rows =
        store::tenant_deliveries(&state.db, m.caller.tenant_id, q.success, q.before, limit).await?;
    let next_before = (i64::try_from(rows.len()).ok() == Some(limit))
        .then(|| rows.last().map(|r| r.id))
        .flatten();
    let deliveries: Vec<Value> = rows
        .into_iter()
        .map(|d| {
            json!({
                "id": d.id,
                "event_id": d.event_id,
                "type": d.kind,
                "message_id": d.message_id,
                "attempt": d.attempt,
                "replay": d.replay,
                "success": d.success,
                "http_status": d.http_status,
                "error": d.error,
                "response_excerpt": d.response_excerpt,
                "started_at": rfc3339(d.started_at),
                "duration_ms": (d.finished_at - d.started_at).whole_milliseconds(),
            })
        })
        .collect();
    Ok(Json(
        json!({ "deliveries": deliveries, "next_before": next_before }),
    ))
}

async fn list_events(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    q: Result<Query<EventsQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let q = query(q)?;
    let m = member(&state, &user, workspace_id(id)?, Role::Developer).await?;
    Ok(Json(api::events_page(&state, m.caller.tenant_id, q).await?))
}

async fn get_event(
    State(state): State<AppState>,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let (tenant_id, event_id) = both_ids(path, "no such event")?;
    let m = member(&state, &user, tenant_id, Role::Developer).await?;
    let row = store::event(&state.db, m.caller.tenant_id, event_id)
        .await?
        .ok_or(ApiError::NotFound("no such event"))?;
    let payload = row.payload.0.clone();
    let mut view =
        serde_json::to_value(event_view(&state, row).await?).map_err(anyhow::Error::from)?;
    // An inbound message's text, and a template's parameters, are for admins only.
    view["payload"] = if m.reads_texts() {
        payload
    } else {
        without_texts(payload)
    };
    Ok(Json(view))
}

/// An event's payload with the texts it carries removed: the message's own, and that of the
/// message it quotes.
pub fn without_texts(mut payload: Value) -> Value {
    fn blank(object: Option<&mut serde_json::Map<String, Value>>) {
        if let Some(object) = object
            && object.contains_key("text")
        {
            object.insert("text".to_owned(), Value::Null);
        }
    }
    if let Some(message) = payload
        .get_mut("data")
        .and_then(|d| d.get_mut("message"))
        .and_then(Value::as_object_mut)
    {
        blank(message.get_mut("quoted").and_then(Value::as_object_mut));
        blank(Some(message));
    }
    payload
}

async fn replay_event(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<Json<EventResponse>, ApiError> {
    let (tenant_id, event_id) = both_ids(path, "no such event")?;
    let m = member(&state, &user, tenant_id, Role::Developer).await?;
    Ok(Json(
        api::replay_one(&state, &m.caller, &ctx, event_id).await?,
    ))
}

async fn replay_events(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<ReplayRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let m = member(&state, &user, workspace_id(id)?, Role::Developer).await?;
    Ok(Json(api::replay_many(&state, &m.caller, &ctx, req).await?))
}

// ---- audit log ----------------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditQuery {
    #[serde(default)]
    action: Option<String>,
    /// `api_key`, `user`, `operator` or `system`.
    #[serde(default)]
    actor_type: Option<String>,
    /// A key's or a user's id.
    #[serde(default)]
    actor_id: Option<String>,
    #[serde(default)]
    before: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
}

const ACTOR_TYPES: [&str; 4] = ["api_key", "user", "operator", "system"];

/// `GET …/audit-logs`: the workspace's records, as `GET /v1/audit-logs` shows them, people's
/// actions included, filterable by actor.
async fn audit_logs(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    q: Result<Query<AuditQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let q = query(q)?;
    let m = member(&state, &user, workspace_id(id)?, Role::Developer).await?;
    if let Some(kind) = &q.actor_type
        && !ACTOR_TYPES.contains(&kind.as_str())
    {
        return Err(ApiError::invalid(
            "invalid_query",
            format!("`actor_type` must be one of {}", ACTOR_TYPES.join(", ")),
        ));
    }
    let filter = AuditFilter {
        tenant_id: Some(m.caller.tenant_id),
        action: q.action.filter(|a| !a.is_empty()),
        before: q.before,
        actor_type: q.actor_type,
        actor_id: q.actor_id.filter(|a| !a.is_empty()),
        ..AuditFilter::default()
    };
    Ok(Json(api::audit_page(&state, filter, q.limit).await?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    fn session(reasons: &[&str], quality: Option<&str>) -> (Vec<String>, Option<String>) {
        (
            reasons.iter().map(|s| (*s).to_owned()).collect(),
            quality.map(str::to_owned),
        )
    }

    #[test]
    fn reasons_are_explained_in_words() {
        let now = datetime!(2026-12-11 10:00 UTC);
        assert_eq!(
            explain("cooling_down", Some(now + time::Duration::seconds(90)), now),
            "Resting after a failed send, back in 2 min"
        );
        assert_eq!(
            explain("cooling_down", Some(now + time::Duration::seconds(5)), now),
            "Resting after a failed send, back in 5 s"
        );
        assert_eq!(
            explain("cooling_down", None, now),
            "Resting after a failed send, back shortly"
        );
        assert_eq!(
            explain("status_qr_ready", None, now),
            "Waiting to be linked: scan the QR code"
        );
        assert_eq!(
            explain("status_disconnected", None, now),
            "Disconnected from WhatsApp"
        );
        assert_eq!(
            explain("status_weird_state", None, now),
            "Not ready (WhatsApp says weird state)"
        );
        assert_eq!(
            explain("restricted_temporary_ban", None, now),
            "Restricted by WhatsApp (temporary ban)"
        );
        assert_eq!(
            explain("restricted_blocked", None, now),
            "Blocked from sending by WhatsApp"
        );
        assert!(explain("node_circuit_open", None, now).contains("not answering"));
        // Every reason GET /v1/sessions documents has words of its own.
        for code in [
            "engine_not_loaded",
            "stale",
            "minute_budget_exhausted",
            "day_budget_exhausted",
            "idle",
            "node_not_configured",
            "node_disabled",
        ] {
            let text = explain(code, None, now);
            assert!(!text.contains('_'), "{code}: {text}");
            assert!(
                text.chars().next().unwrap().is_uppercase(),
                "{code}: {text}"
            );
        }
    }

    #[test]
    fn only_lasting_problems_need_attention() {
        let (r, q) = session(&[], None);
        assert!(!needs_attention(&r, q.as_deref()));
        let (r, q) = session(&["cooling_down", "minute_budget_exhausted"], None);
        assert!(!needs_attention(&r, q.as_deref()));
        let (r, q) = session(&["status_disconnected"], None);
        assert!(needs_attention(&r, q.as_deref()));
        let (r, q) = session(&["cooling_down", "stale"], None);
        assert!(needs_attention(&r, q.as_deref()));
        let (r, q) = session(&[], Some("red"));
        assert!(needs_attention(&r, q.as_deref()));
        let (r, q) = session(&[], Some("green"));
        assert!(!needs_attention(&r, q.as_deref()));
    }

    fn endpoint(enabled: bool, failures: i32, paused: Option<OffsetDateTime>) -> EndpointRow {
        let at = datetime!(2026-12-01 00:00 UTC);
        EndpointRow {
            tenant_id: Uuid::nil(),
            url: "https://example.com/h".into(),
            events: vec![],
            enabled,
            consecutive_failures: failures,
            paused_until: paused,
            last_success_at: None,
            last_failure_at: None,
            last_error: None,
            created_at: at,
            updated_at: at,
        }
    }

    #[test]
    fn an_endpoint_is_described_in_one_word() {
        let now = datetime!(2026-12-11 10:00 UTC);
        assert_eq!(endpoint_state(None, now), "none");
        assert_eq!(
            endpoint_state(Some(&endpoint(false, 3, None)), now),
            "disabled"
        );
        let later = Some(now + time::Duration::minutes(1));
        assert_eq!(
            endpoint_state(Some(&endpoint(true, 3, later)), now),
            "paused"
        );
        let earlier = Some(now - time::Duration::minutes(1));
        assert_eq!(
            endpoint_state(Some(&endpoint(true, 3, earlier)), now),
            "failing"
        );
        assert_eq!(
            endpoint_state(Some(&endpoint(true, 0, None)), now),
            "healthy"
        );
    }

    #[test]
    fn csv_fields_are_quoted_and_formulas_defused() {
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("two\nlines"), "\"two\nlines\"");
        assert_eq!(csv_field("=SUM(A1)"), "'=SUM(A1)");
        assert_eq!(csv_field("+8801712345678"), "'+8801712345678");
        assert_eq!(csv_field("-1,2"), "\"'-1,2\"");
        assert_eq!(csv_field(""), "");
    }

    fn view(status: &str, sent: bool) -> store::MessageView {
        let at = datetime!(2026-12-11 10:00 UTC);
        store::MessageView {
            id: Uuid::nil(),
            status: status.to_owned(),
            recipient: "8801712345678".into(),
            pool: "default".into(),
            session_id: None,
            session_phone: None,
            attempts: 1,
            provider_message_id: None,
            last_error: (status == "failed").then(|| "refused".to_owned()),
            idempotency_key: None,
            template: None,
            created_at: at,
            updated_at: at + time::Duration::minutes(5),
            sent_at: sent.then_some(at + time::Duration::seconds(2)),
            expires_at: at + time::Duration::hours(1),
        }
    }

    fn attempt(outcome: &str, secs: i64) -> AttemptRow {
        let at = datetime!(2026-12-11 10:00 UTC) + time::Duration::seconds(secs);
        AttemptRow {
            session_id: Uuid::nil(),
            session_phone: Some("8801700000001".into()),
            started_at: at,
            finished_at: at,
            outcome: outcome.to_owned(),
            http_status: Some(201),
            detail: None,
        }
    }

    fn statuses(steps: &[Step]) -> Vec<&str> {
        steps.iter().map(|s| s.status.as_str()).collect()
    }

    #[test]
    fn a_timeline_follows_the_message_and_its_events() {
        let at = datetime!(2026-12-11 10:00 UTC);
        let steps = timeline(
            &view("read", true),
            &[attempt("sent", 1)],
            &[
                ("message.sent".into(), at + time::Duration::seconds(2)),
                ("message.delivered".into(), at + time::Duration::seconds(3)),
                ("message.read".into(), at + time::Duration::seconds(60)),
            ],
        );
        assert_eq!(
            statuses(&steps),
            ["queued", "sending", "sent", "delivered", "read"]
        );
        assert!(steps[1].note.as_deref().unwrap().contains("8801700000001"));
        assert_eq!(steps[4].at, at + time::Duration::seconds(60));
    }

    #[test]
    fn a_timeline_without_events_ends_at_the_last_change() {
        let at = datetime!(2026-12-11 10:00 UTC);
        let steps = timeline(&view("delivered", true), &[attempt("sent", 1)], &[]);
        assert_eq!(statuses(&steps), ["queued", "sending", "sent", "delivered"]);
        assert_eq!(steps[3].at, at + time::Duration::minutes(5));

        let steps = timeline(&view("read", true), &[attempt("sent", 1)], &[]);
        assert_eq!(
            statuses(&steps),
            ["queued", "sending", "sent", "delivered", "read"]
        );

        let steps = timeline(
            &view("failed", false),
            &[attempt("not_sent", 1), attempt("rejected", 30)],
            &[],
        );
        assert_eq!(statuses(&steps), ["queued", "sending", "sending", "failed"]);
        assert_eq!(steps[3].note.as_deref(), Some("refused"));

        let steps = timeline(&view("queued", false), &[], &[]);
        assert_eq!(statuses(&steps), ["queued"]);
    }

    #[test]
    fn previews_count_characters_not_bytes() {
        assert_eq!(preview("short"), "short");
        let bangla = "আপনার অর্ডার নিশ্চিত হয়েছে, ধন্যবাদ";
        assert_eq!(preview(bangla).chars().count(), 20);
    }

    #[test]
    fn texts_are_taken_out_of_payloads() {
        let p = json!({"data": {"message": {"text": "secret", "from": "880"}}});
        let out = without_texts(p);
        assert_eq!(out["data"]["message"]["text"], Value::Null);
        assert_eq!(out["data"]["message"]["from"], "880");
        let quoting = json!({"data": {"message": {
            "text": "yes", "quoted": {"id": "q1", "text": "your code is 4821"}
        }}});
        let out = without_texts(quoting);
        assert_eq!(out["data"]["message"]["text"], Value::Null);
        assert_eq!(out["data"]["message"]["quoted"]["text"], Value::Null);
        assert_eq!(out["data"]["message"]["quoted"]["id"], "q1");
        let other = json!({"data": {"message": {"status": "sent"}}});
        assert_eq!(without_texts(other.clone()), other);
    }

    #[test]
    fn message_filters_are_checked() {
        let q = MessagesQuery {
            recipient: Some("+880 1712-345678".into()),
            status: Some("failed".into()),
            ..MessagesQuery::default()
        };
        let f = checked_filter(&q, None).unwrap();
        assert_eq!(f.recipient.as_deref(), Some("8801712345678"));
        assert_eq!(f.status.as_deref(), Some("failed"));
        let empty = MessagesQuery {
            recipient: Some(" ".into()),
            status: Some(String::new()),
            idempotency_key: Some(String::new()),
            ..MessagesQuery::default()
        };
        let f = checked_filter(&empty, None).unwrap();
        assert!(f.recipient.is_none() && f.status.is_none() && f.idempotency_key.is_none());
        for bad in [
            MessagesQuery {
                recipient: Some("abc".into()),
                ..MessagesQuery::default()
            },
            MessagesQuery {
                status: Some("lost".into()),
                ..MessagesQuery::default()
            },
            MessagesQuery {
                since: Some(datetime!(2026-12-02 00:00 UTC)),
                until: Some(datetime!(2026-12-01 00:00 UTC)),
                ..MessagesQuery::default()
            },
        ] {
            assert!(checked_filter(&bad, None).is_err());
        }
    }
}
