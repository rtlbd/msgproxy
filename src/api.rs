//! HTTP API. Reference: `docs/api.md`.

use std::time::Duration;

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router, middleware};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use uuid::Uuid;

use crate::audit::Record;
use crate::auth::{self, Caller, RequestContext, Tenant};
use crate::config::{self, MAX_MESSAGE_TTL_SECS, MIN_MESSAGE_TTL_SECS};
use crate::dispatcher::assess_session;
use crate::error::ApiError;
use crate::health::secs;
use crate::metrics::Counter;
use crate::state::AppState;
use crate::store::{
    self, AcceptLimits, Acceptance, Accepted, AuditFilter, AuditRow, DeliveryRow, EndpointRow,
    EventFilter, EventRow, MessageView, NewMessage, QuotaPeriod, ReplayFilter,
};
use crate::{events, hooks, meta_hooks, phone, provisioning, quota, webhooks};

/// Largest request body accepted.
pub const BODY_LIMIT: usize = 64 * 1024;
/// Largest webhook body accepted from a node.
pub const HOOK_BODY_LIMIT: usize = 1024 * 1024;
/// Largest webhook body accepted from Meta: its notifications are up to 3 MB.
pub const META_HOOK_BODY_LIMIT: usize = 3 * 1024 * 1024;
/// Longest text, in characters (OpenWA's limit for `send-text`).
pub const TEXT_MAX_CHARS: usize = 4096;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_POOL: &str = "default";

/// Most records or events one page returns, and how many when `limit` is not given.
const PAGE_MAX: i64 = 100;
const PAGE_DEFAULT: i64 = 50;
/// Most events one `POST /v1/events/replay` schedules.
const REPLAY_MAX: i64 = 1000;

pub fn router(state: AppState) -> Router {
    // Every tenant route goes through `authenticate`: the API key, then the plan's rate limit.
    let tenant_routes = Router::new()
        .route("/v1/messages", post(send_message))
        .route("/v1/messages/{id}", get(get_message))
        .route(
            "/v1/sessions",
            get(list_sessions).post(provisioning::create_session),
        )
        .route(
            "/v1/sessions/{id}",
            get(provisioning::get_session).delete(provisioning::delete_session),
        )
        .route("/v1/sessions/{id}/start", post(provisioning::start_session))
        .route("/v1/sessions/{id}/qr", get(provisioning::session_qr))
        .route(
            "/v1/sessions/{id}/pairing-code",
            post(provisioning::pairing_code),
        )
        .route("/v1/usage", get(get_usage))
        .route(
            "/v1/webhook",
            get(get_webhook).put(put_webhook).delete(delete_webhook),
        )
        .route("/v1/webhook/secret", post(rotate_webhook_secret))
        .route("/v1/events", get(list_events))
        .route("/v1/events/replay", post(replay_events))
        .route("/v1/events/{id}", get(get_event))
        .route("/v1/events/{id}/replay", post(replay_event))
        .route("/v1/audit-logs", get(list_audit_logs))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::authenticate,
        ));
    // The dashboard's accounts API, only when it is enabled.
    let app_routes = if state.config.app.enabled {
        crate::app_api::router(&state)
    } else {
        Router::new()
    };
    // The operator Console, only when it is enabled (it needs the App: operators are its users).
    let console_routes = if state.config.console.enabled && state.config.app.enabled {
        crate::console::router(&state)
    } else {
        Router::new()
    };
    // The payment providers' callbacks, only with billing on.
    let billing_routes = if state.config.billing.enabled {
        crate::payments::router()
    } else {
        Router::new()
    };
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .route(
            "/v1/hooks/openwa/{node}",
            // Inbound messages can be larger than anything a client sends.
            post(hooks::openwa_webhook).layer(DefaultBodyLimit::max(HOOK_BODY_LIMIT)),
        )
        .route(
            "/v1/hooks/meta/{node}",
            get(meta_hooks::verify)
                .post(meta_hooks::notify)
                .layer(DefaultBodyLimit::max(META_HOOK_BODY_LIMIT)),
        )
        .merge(tenant_routes)
        .merge(app_routes)
        .merge(console_routes)
        .merge(billing_routes)
        .fallback(|| async { ApiError::NotFound("no such route") })
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::SERVICE_UNAVAILABLE,
            REQUEST_TIMEOUT,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::request_context,
        ))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}

async fn readyz(State(state): State<AppState>) -> impl IntoResponse {
    // Shutting down: tell load balancers to stop sending requests here.
    if state.is_draining() {
        return (StatusCode::SERVICE_UNAVAILABLE, "draining");
    }
    match sqlx::query("SELECT 1").execute(&state.db).await {
        Ok(_) => (StatusCode::OK, "ok"),
        Err(e) => {
            tracing::warn!(error = %e, "readiness check failed");
            (StatusCode::SERVICE_UNAVAILABLE, "database unavailable")
        }
    }
}

/// `GET /metrics` for a Prometheus scraper. Exists only when `metrics.token` is configured, and
/// then only for a request that carries it: the numbers describe the whole service.
async fn metrics(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(expected) = state.config.metrics.token.as_deref() else {
        return ApiError::NotFound("no such route").into_response();
    };
    let given = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.trim());
    // Constant time, so the answer's timing says nothing about the token.
    let authorised =
        given.is_some_and(|token| bool::from(token.as_bytes().ct_eq(expected.as_bytes())));
    if !authorised {
        return ApiError::Unauthorized.into_response();
    }
    let body = crate::metrics::gather(&state).await;
    (
        [(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static(crate::metrics::CONTENT_TYPE),
        )],
        body,
    )
        .into_response()
}

// ---- messages ---------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendRequest {
    pub to: String,
    /// The text of the message. Exactly one of `text` and `template` is given.
    #[serde(default)]
    pub text: Option<String>,
    /// A message template of the official API, with its parameters.
    #[serde(default)]
    pub template: Option<TemplateRequest>,
    #[serde(default)]
    pub session: Option<Uuid>,
    #[serde(default)]
    pub pool: Option<String>,
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
}

/// A message template to send: one approved for the business account of the number it goes
/// through.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateRequest {
    pub name: String,
    /// The template's language, as it was created: `en`, `en_US`, `bn`, …
    pub language: String,
    /// The parameters, in the Cloud API's own form (`[{"type": "body", "parameters": […]}]`).
    /// msgproxy passes them on as they are.
    #[serde(default)]
    pub components: Option<Vec<serde_json::Value>>,
}

/// Most components a template message may carry (header, body, and buttons).
const TEMPLATE_COMPONENTS_MAX: usize = 32;

/// Checks a template request and returns it in the form it is stored and sent in.
pub fn checked_template(template: &TemplateRequest) -> Result<serde_json::Value, ApiError> {
    let bad = |message: &str| ApiError::invalid("invalid_template", message);
    let word = |s: &str, max: usize| {
        !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    if !word(&template.name, 512) {
        return Err(bad(
            "`template.name` must be the template's name: letters, digits and _",
        ));
    }
    if !word(&template.language, 16) {
        return Err(bad(
            "`template.language` must be a language code such as en or en_US",
        ));
    }
    let components = template.components.as_deref().unwrap_or_default();
    if components.len() > TEMPLATE_COMPONENTS_MAX || components.iter().any(|c| !c.is_object()) {
        return Err(bad(
            "`template.components` must be a list of at most 32 objects",
        ));
    }
    let stored = json!({
        "name": template.name,
        "language": template.language,
        "components": components,
    });
    // PostgreSQL cannot store it, and no template parameter needs it.
    if hooks::without_nul(stored.clone()) != stored {
        return Err(bad("`template` must not contain the NUL character"));
    }
    Ok(stored)
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageResponse {
    pub id: Uuid,
    pub status: String,
    pub to: String,
    pub pool: String,
    pub session: Option<SessionRef>,
    pub attempts: i32,
    pub provider_message_id: Option<String>,
    pub error: Option<String>,
    pub idempotency_key: Option<String>,
    /// The name of the message template, for a message that is one; `null` for a text.
    pub template: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub sent_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionRef {
    pub id: Uuid,
    pub phone: Option<String>,
}

impl From<MessageView> for MessageResponse {
    fn from(v: MessageView) -> Self {
        Self {
            id: v.id,
            status: v.status,
            to: v.recipient,
            pool: v.pool,
            session: v.session_id.map(|id| SessionRef {
                id,
                phone: v.session_phone,
            }),
            attempts: v.attempts,
            provider_message_id: v.provider_message_id,
            error: v.last_error,
            idempotency_key: v.idempotency_key,
            template: v.template,
            created_at: v.created_at,
            updated_at: v.updated_at,
            sent_at: v.sent_at,
            expires_at: v.expires_at,
        }
    }
}

/// An `Idempotency-Key`: 1–255 printable ASCII characters, as OpenWA accepts.
pub fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let Some(value) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let key = value
        .to_str()
        .ok()
        .filter(|k| (1..=255).contains(&k.len()) && k.bytes().all(|b| (0x21..=0x7e).contains(&b)))
        .ok_or_else(|| {
            ApiError::invalid(
                "invalid_idempotency_key",
                "Idempotency-Key must be 1-255 printable ASCII characters without spaces",
            )
        })?;
    Ok(Some(key.to_owned()))
}

/// The error for a JSON body that could not be taken: too large is `413`, anything else
/// (not JSON, a missing or unknown field) is `422 invalid_body`.
pub fn bad_body(rejection: JsonRejection) -> ApiError {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        ApiError::TooLarge { limit: BODY_LIMIT }
    } else {
        ApiError::invalid("invalid_body", rejection.body_text())
    }
}

/// Set on a `200` that returns an existing message instead of queueing a new one.
const REPLAYED: HeaderName = HeaderName::from_static("idempotent-replayed");

async fn send_message(
    State(state): State<AppState>,
    tenant: Tenant,
    ctx: RequestContext,
    headers: HeaderMap,
    body: Result<Json<SendRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let key = idempotency_key(&headers)?;
    let (status, view) = accept(&state, &tenant.caller(), &ctx, key, req).await?;
    Ok(message_answer(status, MessageResponse::from(view)))
}

/// The answer to a send: `202` for a new message, `200` with `Idempotent-Replayed: true` for
/// an existing one.
pub fn message_answer<T: Serialize>(status: StatusCode, message: T) -> Response {
    let mut response = (status, Json(message)).into_response();
    if status == StatusCode::OK {
        response
            .headers_mut()
            .insert(REPLAYED, HeaderValue::from_static("true"));
    }
    response
}

/// Checks and queues a message for the caller: the one path of `POST /v1/messages` and of the
/// dashboard's test message. Quotas, the queue cap, idempotency and the audit record are
/// applied here, in one transaction. Answers `202` (new) or `200` (an existing message) with
/// the message.
pub async fn accept(
    state: &AppState,
    caller: &Caller,
    ctx: &RequestContext,
    key: Option<String>,
    req: SendRequest,
) -> Result<(StatusCode, MessageView), ApiError> {
    let recipient = phone::normalize(&req.to).ok_or_else(|| {
        ApiError::invalid(
            "invalid_recipient",
            "`to` must be a phone number in international format, e.g. 8801712345678",
        )
    })?;
    let (text, template) = match (&req.text, &req.template) {
        (Some(text), None) => (text.as_str(), None),
        (None, Some(template)) => ("", Some(checked_template(template)?)),
        _ => {
            return Err(ApiError::invalid(
                "invalid_content",
                "give `text` or `template`, exactly one of them",
            ));
        }
    };
    if template.is_none() {
        if text.trim().is_empty() {
            return Err(ApiError::invalid("invalid_text", "`text` is empty"));
        }
        if text.chars().count() > TEXT_MAX_CHARS {
            return Err(ApiError::invalid(
                "invalid_text",
                format!("`text` is longer than {TEXT_MAX_CHARS} characters"),
            ));
        }
        if text.contains('\0') {
            return Err(ApiError::invalid(
                "invalid_text",
                "`text` must not contain the NUL character",
            ));
        }
    }
    if req.session.is_some() && req.pool.is_some() {
        return Err(ApiError::invalid(
            "invalid_routing",
            "give `session` or `pool`, not both",
        ));
    }
    let pool = req.pool.as_deref().unwrap_or(DEFAULT_POOL);
    if !config::is_slug(pool) {
        return Err(ApiError::invalid(
            "invalid_pool",
            "`pool` must match [a-z0-9][a-z0-9-]{0,62}",
        ));
    }
    let ttl = req
        .ttl_seconds
        .unwrap_or(state.config.limits.message_ttl_secs);
    if !(MIN_MESSAGE_TTL_SECS..=MAX_MESSAGE_TTL_SECS).contains(&ttl) {
        return Err(ApiError::invalid(
            "invalid_ttl",
            format!("`ttl_seconds` must be {MIN_MESSAGE_TTL_SECS}..={MAX_MESSAGE_TTL_SECS}"),
        ));
    }

    let now = OffsetDateTime::now_utc();
    let requested = match req.session {
        Some(session) => Some(
            store::tenant_session(&state.db, now, caller.tenant_id, session)
                .await?
                .ok_or_else(|| {
                    ApiError::invalid("unknown_session", "no such session for this tenant")
                })?,
        ),
        None => None,
    };
    // A template exists only on the official API: say so now, rather than accept a message
    // that nothing the tenant has could send.
    if template.is_some() {
        let rows = match requested {
            Some(row) => vec![row],
            None => store::pool_sessions(&state.db, now, caller.tenant_id, pool).await?,
        };
        let sendable = rows.iter().any(|row| {
            state
                .nodes
                .get(&row.node)
                .is_some_and(|node| node.provider.sends_templates())
        });
        if !sendable {
            return Err(ApiError::invalid(
                "template_not_supported",
                "a template needs a number of the official API (provider meta-cloud): this \
                 pool, or this session, has none",
            ));
        }
    }

    // What makes two requests "the same" for the Idempotency-Key and the duplicate window.
    let mut canonical = json!({
        "to": recipient,
        "text": req.text,
        "session": req.session,
        "pool": pool,
        "ttl_seconds": ttl,
    });
    // Only for a template: a text request must hash as it always did, or a client retrying
    // across an upgrade would find its Idempotency-Key "used for a different request".
    if let Some(template) = &template {
        canonical["template"] = template.clone();
    }
    let request_hash = Sha256::digest(serde_json::to_vec(&canonical).map_err(anyhow::Error::from)?);
    // One build hashed a text request with `"template": null` in it. A message it accepted
    // is the same request when it is retried now.
    let also_same = match &template {
        Some(_) => None,
        None => {
            let mut with_null = canonical.clone();
            with_null["template"] = serde_json::Value::Null;
            Some(Sha256::digest(
                serde_json::to_vec(&with_null).map_err(anyhow::Error::from)?,
            ))
        }
    };

    let id = Uuid::new_v4();
    let message_id = id.to_string();
    let ip = ctx.ip_text();
    let dedupe_window = state.config.limits.dedupe_window_secs;
    let (actor_type, actor_id, actor_name) = caller.actor.columns();
    let accepted = store::accept_message(
        &state.db,
        &Acceptance {
            message: &NewMessage {
                id,
                tenant_id: caller.tenant_id,
                api_key_id: caller.api_key_id,
                idempotency_key: key.as_deref(),
                request_hash: &request_hash,
                recipient: &recipient,
                body: text,
                template: template.as_ref(),
                pool,
                requested_session_id: req.session,
                now,
                expires_at: now + secs(ttl),
            },
            limits: AcceptLimits {
                messages_per_day: caller.plan.messages_per_day,
                messages_per_month: caller.plan.messages_per_month,
                max_queued: caller.plan.max_queued,
            },
            day: quota::day_start(now),
            month: quota::month_start(now),
            dedupe_after: (dedupe_window > 0).then(|| now - secs(dedupe_window)),
            audit: &store::AuditEntry {
                at: now,
                tenant_id: Some(caller.tenant_id),
                actor_type,
                actor_id: actor_id.as_deref(),
                actor_name,
                action: "message.create",
                target_type: Some("message"),
                target_id: Some(&message_id),
                // Who it went to and how it was routed; never the text, nor a template's
                // parameters.
                detail: &json!({
                    "to": recipient,
                    "pool": pool,
                    "session": req.session,
                    "idempotency_key": key,
                    "template": template.as_ref().map(|t| &t["name"]),
                }),
                ip: ip.as_deref(),
                request_id: Some(&ctx.request_id),
            },
        },
    )
    .await?;
    let (id, status) = match accepted {
        Accepted::New(id) => {
            state.metrics.inc(Counter::MessagesAccepted, &[]);
            (id, StatusCode::ACCEPTED)
        }
        Accepted::Replayed {
            id,
            request_hash: h,
        } if h == request_hash.as_slice()
            || also_same.is_some_and(|other| h == other.as_slice()) =>
        {
            (id, StatusCode::OK)
        }
        Accepted::Replayed { .. } => return Err(ApiError::IdempotencyKeyReused),
        Accepted::Duplicate(id) => (id, StatusCode::OK),
        Accepted::QuotaExceeded { period, limit } => {
            let left = quota::resets_at(period, now) - now;
            tracing::info!(tenant_id = %caller.tenant_id, period = period.as_str(), limit,
                "message refused: quota used up");
            state
                .metrics
                .inc(Counter::ApiRefusals, &[("reason", "quota_exceeded")]);
            return Err(ApiError::QuotaExceeded {
                period: period.as_str(),
                limit,
                retry_after: u64::try_from(left.whole_seconds()).unwrap_or(0) + 1,
            });
        }
        Accepted::Suspended => {
            state
                .metrics
                .inc(Counter::ApiRefusals, &[("reason", "suspended")]);
            return Err(ApiError::PaymentRequired(
                "this workspace is suspended: it cannot send messages until it is reinstated \
                 (reading still works)"
                    .into(),
            ));
        }
        Accepted::Deleting => {
            state
                .metrics
                .inc(Counter::ApiRefusals, &[("reason", "deleting")]);
            return Err(ApiError::conflict(
                "workspace_deleting",
                "this workspace is being deleted: it cannot send messages (reading still works)",
            ));
        }
        Accepted::QueueFull { limit } => {
            tracing::info!(tenant_id = %caller.tenant_id, limit, "message refused: queue full");
            state
                .metrics
                .inc(Counter::ApiRefusals, &[("reason", "queue_full")]);
            return Err(ApiError::QueueFull { limit });
        }
    };
    let view = store::message_view(&state.db, caller.tenant_id, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("message {id} vanished after insert"))?;
    Ok((status, view))
}

async fn get_message(
    State(state): State<AppState>,
    tenant: Tenant,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<MessageResponse>, ApiError> {
    let Ok(Path(id)) = id else {
        return Err(ApiError::NotFound("no such message"));
    };
    let view = store::message_view(&state.db, tenant.tenant_id, id)
        .await?
        .ok_or(ApiError::NotFound("no such message"))?;
    Ok(Json(view.into()))
}

// ---- sessions ---------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct SessionResponse {
    pub id: Uuid,
    pub node: String,
    /// `openwa` (a linked device on a gateway) or `meta-cloud` (a number of the official
    /// API); `null` while the session's node is not configured here.
    pub provider: Option<&'static str>,
    pub remote_id: String,
    pub pool: String,
    pub name: Option<String>,
    pub phone: Option<String>,
    pub status: String,
    /// The provider's rating of the number, where it has one: `green`, `yellow` or `red`.
    pub quality: Option<String>,
    pub engine_loaded: bool,
    pub eligible: bool,
    pub score: u8,
    pub reasons: Vec<String>,
    /// msgproxy is starting the session again after its node came back.
    pub recovering: bool,
    /// msgproxy's webhook is registered on the node for this session: receipts and inbound
    /// messages arrive. `false` when msgproxy does not register it itself, or could not yet.
    pub webhook_registered: bool,
    /// The tenant created the session through the API and may link, restart and delete it.
    pub self_service: bool,
    pub consecutive_failures: i32,
    pub sent_last_minute: i64,
    pub sent_last_day: i64,
    #[serde(with = "time::serde::rfc3339::option")]
    pub cooldown_until: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_active_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_seen_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_success_at: Option<OffsetDateTime>,
}

impl SessionResponse {
    /// A session as the tenant sees it, with its health as of `now`.
    pub fn new(state: &AppState, row: store::SessionRow, now: OffsetDateTime) -> Self {
        let a = assess_session(state, &row, now);
        Self {
            id: row.id,
            provider: state.nodes.get(&row.node).map(|n| n.provider.as_str()),
            quality: row.quality,
            node: row.node,
            remote_id: row.remote_id,
            pool: row.pool,
            name: row.name,
            phone: row.phone,
            status: row.status,
            engine_loaded: row.engine_loaded,
            eligible: a.eligible,
            score: a.score,
            reasons: a.reasons,
            recovering: row.recovery_started_at.is_some(),
            webhook_registered: row.hook_checked_at.is_some() && row.hook_error.is_none(),
            self_service: row.self_service,
            consecutive_failures: row.consecutive_failures,
            sent_last_minute: row.sent_last_minute,
            sent_last_day: row.sent_last_day,
            cooldown_until: row.cooldown_until.filter(|until| *until > now),
            last_active_at: row.last_active_at,
            last_seen_at: row.last_seen_at,
            last_success_at: row.last_success_at,
        }
    }
}

async fn list_sessions(
    State(state): State<AppState>,
    tenant: Tenant,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sessions = sessions_of(&state, tenant.tenant_id).await?;
    Ok(Json(json!({ "sessions": sessions })))
}

/// The tenant's sessions with their health as of now.
pub async fn sessions_of(
    state: &AppState,
    tenant_id: Uuid,
) -> Result<Vec<SessionResponse>, ApiError> {
    let now = OffsetDateTime::now_utc();
    let rows = store::tenant_sessions(&state.db, now, tenant_id).await?;
    Ok(rows
        .into_iter()
        .map(|row| SessionResponse::new(state, row, now))
        .collect())
}

// ---- usage and limits --------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct QuotaUsage {
    used: i64,
    /// `null`: the plan has no limit for this period.
    limit: Option<i64>,
    #[serde(with = "time::serde::rfc3339")]
    resets_at: OffsetDateTime,
}

async fn get_usage(
    State(state): State<AppState>,
    tenant: Tenant,
) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(usage(&state, &tenant.caller()).await?))
}

/// The tenant's plan and where it stands against it (`GET /v1/usage`).
pub async fn usage(state: &AppState, caller: &Caller) -> Result<serde_json::Value, ApiError> {
    let now = OffsetDateTime::now_utc();
    let (day, month) = store::usage_counts(
        &state.db,
        caller.tenant_id,
        quota::day_start(now),
        quota::month_start(now),
    )
    .await?;
    let waiting = store::waiting_count(&state.db, caller.tenant_id).await?;
    let sessions = {
        let mut conn = state.db.acquire().await?;
        store::tenant_session_count(&mut conn, caller.tenant_id).await?
    };
    let plan = &caller.plan;
    Ok(json!({
        "plan": plan.name,
        "rate_limit": auth::plan_rate(plan).map(|r| json!({
            "requests_per_minute": r.per_minute,
            "burst": r.burst,
        })),
        "messages": {
            "day": QuotaUsage {
                used: day,
                limit: plan.messages_per_day,
                resets_at: quota::resets_at(QuotaPeriod::Day, now),
            },
            "month": QuotaUsage {
                used: month,
                limit: plan.messages_per_month,
                resets_at: quota::resets_at(QuotaPeriod::Month, now),
            },
        },
        "queue": { "waiting": waiting, "limit": plan.max_queued },
        "sessions": { "used": sessions, "limit": plan.max_sessions },
    }))
}

// ---- webhook endpoint --------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct WebhookResponse {
    pub url: String,
    /// Event types sent; empty means all.
    pub events: Vec<String>,
    pub enabled: bool,
    pub consecutive_failures: i32,
    #[serde(with = "time::serde::rfc3339::option")]
    pub paused_until: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_success_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_failure_at: Option<OffsetDateTime>,
    pub last_error: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// Only in the answer that creates the endpoint or rotates its secret.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

impl WebhookResponse {
    pub fn new(row: EndpointRow, now: OffsetDateTime, secret: Option<String>) -> Self {
        Self {
            url: row.url,
            events: row.events,
            enabled: row.enabled,
            consecutive_failures: row.consecutive_failures,
            paused_until: row.paused_until.filter(|until| *until > now),
            last_success_at: row.last_success_at,
            last_failure_at: row.last_failure_at,
            last_error: row.last_error,
            created_at: row.created_at,
            updated_at: row.updated_at,
            secret,
        }
    }
}

async fn get_webhook(
    State(state): State<AppState>,
    tenant: Tenant,
) -> Result<Json<WebhookResponse>, ApiError> {
    Ok(Json(webhook_of(&state, tenant.tenant_id).await?))
}

/// The tenant's endpoint, without its secret. `404` when there is none.
pub async fn webhook_of(state: &AppState, tenant_id: Uuid) -> Result<WebhookResponse, ApiError> {
    let row = store::endpoint(&state.db, tenant_id)
        .await?
        .ok_or(ApiError::NotFound("no webhook endpoint is configured"))?;
    Ok(WebhookResponse::new(row, OffsetDateTime::now_utc(), None))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookRequest {
    pub url: String,
    #[serde(default)]
    pub events: Option<Vec<String>>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// The event types of a request, checked, sorted and without repeats. None given: all.
pub fn checked_event_types(given: Option<Vec<String>>) -> Result<Vec<String>, ApiError> {
    let mut types = given.unwrap_or_default();
    if let Some(unknown) = types.iter().find(|t| !events::TYPES.contains(&t.as_str())) {
        return Err(ApiError::invalid(
            "invalid_events",
            format!(
                "unknown event type {unknown:?}; the types are {}",
                events::TYPES.join(", ")
            ),
        ));
    }
    types.sort();
    types.dedup();
    Ok(types)
}

async fn put_webhook(
    State(state): State<AppState>,
    tenant: Tenant,
    ctx: RequestContext,
    body: Result<Json<WebhookRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<WebhookResponse>), ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let (status, endpoint) = set_webhook(&state, &tenant.caller(), &ctx, req).await?;
    Ok((status, Json(endpoint)))
}

/// Creates (`201`, with the new secret) or changes (`200`) the caller's endpoint.
pub async fn set_webhook(
    state: &AppState,
    caller: &Caller,
    ctx: &RequestContext,
    req: WebhookRequest,
) -> Result<(StatusCode, WebhookResponse), ApiError> {
    let url = webhooks::validate_url(&req.url, &state.config.webhooks)
        .map_err(|reason| ApiError::invalid("invalid_url", reason))?;
    let types = checked_event_types(req.events)?;
    let enabled = req.enabled.unwrap_or(true);

    let now = OffsetDateTime::now_utc();
    let secret = webhooks::generate_secret();
    let mut tx = state.db.begin().await?;
    caller.recheck(&mut tx).await?;
    let (row, created) = store::put_endpoint(
        &mut tx,
        caller.tenant_id,
        url.as_str(),
        &types,
        enabled,
        &secret,
        now,
    )
    .await?;
    Record {
        actor: &caller.actor,
        tenant_id: Some(caller.tenant_id),
        action: "webhook.set",
        // The origin only: a path or query may carry a token, and the record is kept.
        target: Some(("webhook", &webhooks::origin_of(url.as_str()))),
        detail: json!({ "events": types, "enabled": enabled, "created": created }),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: now,
    }
    .write(&mut *tx)
    .await?;
    tx.commit().await?;

    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        WebhookResponse::new(row, now, created.then_some(secret)),
    ))
}

async fn rotate_webhook_secret(
    State(state): State<AppState>,
    tenant: Tenant,
    ctx: RequestContext,
) -> Result<Json<WebhookResponse>, ApiError> {
    Ok(Json(rotate_secret(&state, &tenant.caller(), &ctx).await?))
}

/// Replaces the caller's signing secret; the answer carries the new one.
pub async fn rotate_secret(
    state: &AppState,
    caller: &Caller,
    ctx: &RequestContext,
) -> Result<WebhookResponse, ApiError> {
    let now = OffsetDateTime::now_utc();
    let secret = webhooks::generate_secret();
    let mut tx = state.db.begin().await?;
    caller.recheck(&mut tx).await?;
    if !store::rotate_endpoint_secret(&mut *tx, caller.tenant_id, &secret, now).await? {
        return Err(ApiError::NotFound("no webhook endpoint is configured"));
    }
    let row = store::endpoint(&mut *tx, caller.tenant_id)
        .await?
        .ok_or(ApiError::NotFound("no webhook endpoint is configured"))?;
    Record {
        actor: &caller.actor,
        tenant_id: Some(caller.tenant_id),
        action: "webhook.rotate_secret",
        target: Some(("webhook", &webhooks::origin_of(&row.url))),
        detail: json!({}),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: now,
    }
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(WebhookResponse::new(row, now, Some(secret)))
}

async fn delete_webhook(
    State(state): State<AppState>,
    tenant: Tenant,
    ctx: RequestContext,
) -> Result<StatusCode, ApiError> {
    remove_webhook(&state, &tenant.caller(), &ctx).await
}

/// Removes the caller's endpoint (`204`); its waiting events become `skipped`.
pub async fn remove_webhook(
    state: &AppState,
    caller: &Caller,
    ctx: &RequestContext,
) -> Result<StatusCode, ApiError> {
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    caller.recheck(&mut tx).await?;
    if !store::delete_endpoint(&mut tx, caller.tenant_id, now).await? {
        return Err(ApiError::NotFound("no webhook endpoint is configured"));
    }
    Record {
        actor: &caller.actor,
        tenant_id: Some(caller.tenant_id),
        action: "webhook.delete",
        target: None,
        detail: json!({}),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: now,
    }
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- events and replay -------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct EventResponse {
    pub id: Uuid,
    #[serde(rename = "type")]
    pub kind: String,
    pub status: String,
    pub message_id: Option<Uuid>,
    /// Deliveries tried since the event was created or last replayed.
    pub attempts: i32,
    pub replays: i32,
    /// When the next delivery is due; only while `pending`.
    #[serde(with = "time::serde::rfc3339::option")]
    pub next_attempt_at: Option<OffsetDateTime>,
    pub last_http_status: Option<i32>,
    pub last_error: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub delivered_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// The body sent to the endpoint. Not in lists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
    /// The delivery log, oldest first. Not in lists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deliveries: Option<Vec<DeliveryResponse>>,
}

#[derive(Debug, Serialize)]
pub struct DeliveryResponse {
    pub attempt: i32,
    /// 0 for the original delivery, n for the n-th replay.
    pub replay: i32,
    pub success: bool,
    pub http_status: Option<i32>,
    pub error: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub finished_at: OffsetDateTime,
}

impl From<DeliveryRow> for DeliveryResponse {
    fn from(d: DeliveryRow) -> Self {
        Self {
            attempt: d.attempt,
            replay: d.replay,
            success: d.success,
            http_status: d.http_status,
            error: d.error,
            started_at: d.started_at,
            finished_at: d.finished_at,
        }
    }
}

impl EventResponse {
    pub fn new(row: EventRow, full: Option<Vec<DeliveryRow>>) -> Self {
        let pending = row.status == "pending";
        let (payload, deliveries) = match full {
            Some(log) => (
                Some(row.payload.0),
                Some(log.into_iter().map(Into::into).collect()),
            ),
            None => (None, None),
        };
        Self {
            id: row.id,
            kind: row.kind,
            status: row.status,
            message_id: row.message_id,
            attempts: row.attempts,
            replays: row.replays,
            next_attempt_at: pending.then_some(row.next_attempt_at),
            last_http_status: row.last_http_status,
            last_error: row.last_error,
            delivered_at: row.delivered_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
            payload,
            deliveries,
        }
    }
}

const EVENT_STATUSES: [&str; 5] = ["pending", "delivering", "delivered", "failed", "skipped"];

pub fn page_limit(limit: Option<i64>) -> Result<i64, ApiError> {
    match limit {
        None => Ok(PAGE_DEFAULT),
        Some(n) if (1..=PAGE_MAX).contains(&n) => Ok(n),
        Some(_) => Err(ApiError::invalid(
            "invalid_query",
            format!("`limit` must be 1..={PAGE_MAX}"),
        )),
    }
}

pub fn bad_query(e: &QueryRejection) -> ApiError {
    ApiError::invalid("invalid_query", e.body_text())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsQuery {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub message_id: Option<Uuid>,
    /// The `id` of the last event of the previous page.
    #[serde(default)]
    pub before: Option<Uuid>,
    #[serde(default)]
    pub limit: Option<i64>,
}

async fn list_events(
    State(state): State<AppState>,
    tenant: Tenant,
    query: Result<Query<EventsQuery>, QueryRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Query(q) = query.map_err(|e| bad_query(&e))?;
    Ok(Json(events_page(&state, tenant.tenant_id, q).await?))
}

/// A page of the tenant's events, newest first (`GET /v1/events`).
pub async fn events_page(
    state: &AppState,
    tenant_id: Uuid,
    q: EventsQuery,
) -> Result<serde_json::Value, ApiError> {
    let limit = page_limit(q.limit)?;
    if let Some(status) = &q.status
        && !EVENT_STATUSES.contains(&status.as_str())
    {
        return Err(ApiError::invalid(
            "invalid_query",
            format!("`status` must be one of {}", EVENT_STATUSES.join(", ")),
        ));
    }
    if let Some(kind) = &q.kind
        && !events::TYPES.contains(&kind.as_str())
    {
        return Err(ApiError::invalid(
            "invalid_query",
            format!("`type` must be one of {}", events::TYPES.join(", ")),
        ));
    }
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
            status: q.status,
            kind: q.kind,
            message_id: q.message_id,
            before,
        },
        limit,
    )
    .await?;
    // A full page may have a successor: its last id is the next `before`.
    let next_before = (i64::try_from(rows.len()).ok() == Some(limit))
        .then(|| rows.last().map(|r| r.id))
        .flatten();
    let events: Vec<EventResponse> = rows
        .into_iter()
        .map(|row| EventResponse::new(row, None))
        .collect();
    Ok(json!({ "events": events, "next_before": next_before }))
}

async fn get_event(
    State(state): State<AppState>,
    tenant: Tenant,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<EventResponse>, ApiError> {
    let Ok(Path(id)) = id else {
        return Err(ApiError::NotFound("no such event"));
    };
    Ok(Json(event_of(&state, tenant.tenant_id, id).await?))
}

/// One of the tenant's events, with its payload and delivery log.
pub async fn event_of(
    state: &AppState,
    tenant_id: Uuid,
    id: Uuid,
) -> Result<EventResponse, ApiError> {
    let row = store::event(&state.db, tenant_id, id)
        .await?
        .ok_or(ApiError::NotFound("no such event"))?;
    let log = store::event_deliveries(&state.db, row.id).await?;
    Ok(EventResponse::new(row, Some(log)))
}

/// A replay needs somewhere to send to. The endpoint row stays locked for the transaction:
/// every writer of a tenant's events locks the endpoint first (`store::endpoint_for_update`).
async fn endpoint_for_replay(
    conn: &mut sqlx::PgConnection,
    tenant_id: Uuid,
) -> Result<EndpointRow, ApiError> {
    let endpoint = store::endpoint_for_update(&mut *conn, tenant_id)
        .await?
        .ok_or_else(|| {
            ApiError::conflict(
                "webhook_not_configured",
                "no webhook endpoint is configured: set one with PUT /v1/webhook",
            )
        })?;
    if !endpoint.enabled {
        return Err(ApiError::conflict(
            "webhook_disabled",
            "the webhook endpoint is disabled: enable it with PUT /v1/webhook",
        ));
    }
    Ok(endpoint)
}

async fn replay_event(
    State(state): State<AppState>,
    tenant: Tenant,
    ctx: RequestContext,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<EventResponse>, ApiError> {
    let Ok(Path(id)) = id else {
        return Err(ApiError::NotFound("no such event"));
    };
    Ok(Json(replay_one(&state, &tenant.caller(), &ctx, id).await?))
}

/// Sends one of the caller's events again (`POST /v1/events/{id}/replay`).
pub async fn replay_one(
    state: &AppState,
    caller: &Caller,
    ctx: &RequestContext,
    id: Uuid,
) -> Result<EventResponse, ApiError> {
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    caller.recheck(&mut tx).await?;
    endpoint_for_replay(&mut tx, caller.tenant_id).await?;
    let Some(row) = store::replay_event(&mut tx, caller.tenant_id, id, now).await? else {
        return Err(match store::event(&mut *tx, caller.tenant_id, id).await? {
            None => ApiError::NotFound("no such event"),
            Some(_) => ApiError::conflict(
                "event_in_delivery",
                "the event is being delivered right now; try again in a moment",
            ),
        });
    };
    // The tenant asks for a delivery now: do not make it wait out an earlier failure's pause.
    store::unpause_endpoint(&mut *tx, caller.tenant_id, now).await?;
    Record {
        actor: &caller.actor,
        tenant_id: Some(caller.tenant_id),
        action: "event.replay",
        target: Some(("event", &id.to_string())),
        detail: json!({ "type": row.kind, "replays": row.replays }),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: now,
    }
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(EventResponse::new(row, None))
}

/// Statuses a bulk replay may select. `delivering` events are with a worker and are left alone.
const REPLAYABLE: [&str; 4] = ["failed", "skipped", "delivered", "pending"];

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayRequest {
    /// Default: `["failed", "skipped"]`, the events the endpoint never got.
    #[serde(default)]
    pub statuses: Option<Vec<String>>,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub message_id: Option<Uuid>,
    /// Only events created at or after this instant.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub since: Option<OffsetDateTime>,
    /// Only events created at or before this instant.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub until: Option<OffsetDateTime>,
    /// Continue after this event: the `next_after` of the previous call.
    #[serde(default)]
    pub after: Option<Uuid>,
    #[serde(default)]
    pub limit: Option<i64>,
}

/// Checks a bulk replay request and turns it into a filter and a limit. `after` is the
/// position (`created_at`, `id`) of the request's `after` event, looked up by the caller.
pub fn checked_replay(
    req: ReplayRequest,
    after: Option<(OffsetDateTime, Uuid)>,
) -> Result<(ReplayFilter, i64), ApiError> {
    let mut statuses = req
        .statuses
        .unwrap_or_else(|| vec!["failed".to_owned(), "skipped".to_owned()]);
    statuses.sort();
    statuses.dedup();
    if statuses.is_empty() || statuses.iter().any(|s| !REPLAYABLE.contains(&s.as_str())) {
        return Err(ApiError::invalid(
            "invalid_statuses",
            format!(
                "`statuses` must be one or more of {}",
                REPLAYABLE.join(", ")
            ),
        ));
    }
    if let Some(kind) = &req.kind
        && !events::TYPES.contains(&kind.as_str())
    {
        return Err(ApiError::invalid(
            "invalid_events",
            format!("`type` must be one of {}", events::TYPES.join(", ")),
        ));
    }
    if let (Some(since), Some(until)) = (req.since, req.until)
        && since > until
    {
        return Err(ApiError::invalid(
            "invalid_range",
            "`since` is later than `until`",
        ));
    }
    let limit = match req.limit {
        None => REPLAY_MAX,
        Some(n) if (1..=REPLAY_MAX).contains(&n) => n,
        Some(_) => {
            return Err(ApiError::invalid(
                "invalid_limit",
                format!("`limit` must be 1..={REPLAY_MAX}"),
            ));
        }
    };
    Ok((
        ReplayFilter {
            statuses,
            kind: req.kind,
            message_id: req.message_id,
            since: req.since,
            until: req.until,
            after,
        },
        limit,
    ))
}

/// The position of a bulk replay's `after` event, which must be one of the tenant's.
pub async fn replay_position(
    conn: &mut sqlx::PgConnection,
    tenant_id: Uuid,
    after: Option<Uuid>,
) -> Result<Option<(OffsetDateTime, Uuid)>, ApiError> {
    let Some(id) = after else { return Ok(None) };
    let event = store::event(conn, tenant_id, id)
        .await?
        .ok_or_else(|| ApiError::invalid("invalid_after", "`after` is not an event"))?;
    Ok(Some((event.created_at, event.id)))
}

async fn replay_events(
    State(state): State<AppState>,
    tenant: Tenant,
    ctx: RequestContext,
    body: Result<Json<ReplayRequest>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    Ok(Json(
        replay_many(&state, &tenant.caller(), &ctx, req).await?,
    ))
}

/// Sends many of the caller's events again (`POST /v1/events/replay`).
pub async fn replay_many(
    state: &AppState,
    caller: &Caller,
    ctx: &RequestContext,
    req: ReplayRequest,
) -> Result<serde_json::Value, ApiError> {
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    caller.recheck(&mut tx).await?;
    let after = replay_position(&mut tx, caller.tenant_id, req.after).await?;
    let (filter, limit) = checked_replay(req, after)?;
    endpoint_for_replay(&mut tx, caller.tenant_id).await?;
    let done = store::replay_events(&mut tx, caller.tenant_id, &filter, limit, now).await?;
    let replayed = done.count;
    if replayed > 0 {
        store::unpause_endpoint(&mut *tx, caller.tenant_id, now).await?;
    }
    Record {
        actor: &caller.actor,
        tenant_id: Some(caller.tenant_id),
        action: "events.replay",
        target: None,
        detail: json!({
            "statuses": filter.statuses,
            "type": filter.kind,
            "message_id": filter.message_id,
            "since": filter.since.map(OffsetDateTime::unix_timestamp),
            "until": filter.until.map(OffsetDateTime::unix_timestamp),
            "limit": limit,
            "replayed": replayed,
        }),
        ip: ctx.ip_text().as_deref(),
        request_id: Some(&ctx.request_id),
        at: now,
    }
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(json!({
        "replayed": replayed,
        "more": done.next_after.is_some(),
        "next_after": done.next_after,
    }))
}

// ---- audit log ---------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct AuditResponse {
    pub id: i64,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    pub actor: AuditActor,
    pub action: String,
    pub target: Option<AuditTarget>,
    pub detail: serde_json::Value,
    pub ip: Option<String>,
    pub request_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AuditActor {
    /// `api_key`, `operator` or `system`.
    #[serde(rename = "type")]
    pub kind: String,
    pub id: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AuditTarget {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: Option<String>,
}

impl From<AuditRow> for AuditResponse {
    fn from(r: AuditRow) -> Self {
        Self {
            id: r.id,
            at: r.at,
            actor: AuditActor {
                kind: r.actor_type,
                id: r.actor_id,
                name: r.actor_name,
            },
            action: r.action,
            target: r.target_type.map(|kind| AuditTarget {
                kind,
                id: r.target_id,
            }),
            detail: r.detail.0,
            ip: r.ip,
            request_id: r.request_id,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditQuery {
    #[serde(default)]
    pub action: Option<String>,
    /// The `id` of the last record of the previous page.
    #[serde(default)]
    pub before: Option<i64>,
    #[serde(default)]
    pub limit: Option<i64>,
}

async fn list_audit_logs(
    State(state): State<AppState>,
    tenant: Tenant,
    query: Result<Query<AuditQuery>, QueryRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Query(q) = query.map_err(|e| bad_query(&e))?;
    let filter = AuditFilter {
        // Always the caller's tenant: a client never sees another tenant's records, nor
        // those that belong to no tenant.
        tenant_id: Some(tenant.tenant_id),
        action: q.action,
        before: q.before,
        ..AuditFilter::default()
    };
    Ok(Json(audit_page(&state, filter, q.limit).await?))
}

/// A page of audit records, newest first. `filter.tenant_id` must be the caller's tenant.
pub async fn audit_page(
    state: &AppState,
    filter: AuditFilter,
    limit: Option<i64>,
) -> Result<serde_json::Value, ApiError> {
    let limit = page_limit(limit)?;
    let rows = store::list_audit(&state.db, &filter, limit).await?;
    let next_before = (i64::try_from(rows.len()).ok() == Some(limit))
        .then(|| rows.last().map(|r| r.id))
        .flatten();
    let records: Vec<AuditResponse> = rows.into_iter().map(Into::into).collect();
    Ok(json!({ "records": records, "next_before": next_before }))
}
