//! HTTP API. Reference: `docs/api.md`.

use std::time::Duration;

use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use uuid::Uuid;

use crate::auth::Tenant;
use crate::config::{self, MAX_MESSAGE_TTL_SECS, MIN_MESSAGE_TTL_SECS};
use crate::dispatcher::assess_session;
use crate::error::ApiError;
use crate::health::secs;
use crate::state::AppState;
use crate::store::{self, Inserted, MessageView, NewMessage};
use crate::{hooks, phone};

/// Largest request body accepted.
pub const BODY_LIMIT: usize = 64 * 1024;
/// Longest text, in characters (OpenWA's limit for `send-text`).
pub const TEXT_MAX_CHARS: usize = 4096;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_POOL: &str = "default";

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/v1/messages", post(send_message))
        .route("/v1/messages/{id}", get(get_message))
        .route("/v1/sessions", get(list_sessions))
        .route("/v1/hooks/openwa/{node}", post(hooks::openwa_webhook))
        .fallback(|| async { ApiError::NotFound("no such route") })
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::SERVICE_UNAVAILABLE,
            REQUEST_TIMEOUT,
        ))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}

async fn readyz(State(state): State<AppState>) -> impl IntoResponse {
    match sqlx::query("SELECT 1").execute(&state.db).await {
        Ok(_) => (StatusCode::OK, "ok"),
        Err(e) => {
            tracing::warn!(error = %e, "readiness check failed");
            (StatusCode::SERVICE_UNAVAILABLE, "database unavailable")
        }
    }
}

// ---- messages ---------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendRequest {
    pub to: String,
    pub text: String,
    #[serde(default)]
    pub session: Option<Uuid>,
    #[serde(default)]
    pub pool: Option<String>,
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
}

#[derive(Debug, Serialize)]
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
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub sent_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
}

#[derive(Debug, Serialize)]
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
            created_at: v.created_at,
            updated_at: v.updated_at,
            sent_at: v.sent_at,
            expires_at: v.expires_at,
        }
    }
}

/// An `Idempotency-Key`: 1–255 printable ASCII characters, as OpenWA accepts.
fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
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

async fn send_message(
    State(state): State<AppState>,
    tenant: Tenant,
    headers: HeaderMap,
    body: Result<Json<SendRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<MessageResponse>), ApiError> {
    let Json(req) = body.map_err(|e| ApiError::invalid("invalid_body", e.body_text()))?;
    let key = idempotency_key(&headers)?;

    let recipient = phone::normalize(&req.to).ok_or_else(|| {
        ApiError::invalid(
            "invalid_recipient",
            "`to` must be a phone number in international format, e.g. 8801712345678",
        )
    })?;
    if req.text.trim().is_empty() {
        return Err(ApiError::invalid("invalid_text", "`text` is empty"));
    }
    if req.text.chars().count() > TEXT_MAX_CHARS {
        return Err(ApiError::invalid(
            "invalid_text",
            format!("`text` is longer than {TEXT_MAX_CHARS} characters"),
        ));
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
    if let Some(session) = req.session
        && store::tenant_session(&state.db, now, tenant.tenant_id, session)
            .await?
            .is_none()
    {
        return Err(ApiError::invalid(
            "unknown_session",
            "no such session for this tenant",
        ));
    }

    // What makes two requests "the same" for the Idempotency-Key.
    let canonical = json!({
        "to": recipient,
        "text": req.text,
        "session": req.session,
        "pool": pool,
        "ttl_seconds": ttl,
    });
    let request_hash = Sha256::digest(serde_json::to_vec(&canonical).map_err(anyhow::Error::from)?);

    let inserted = store::insert_message(
        &state.db,
        &NewMessage {
            id: Uuid::new_v4(),
            tenant_id: tenant.tenant_id,
            api_key_id: tenant.api_key_id,
            idempotency_key: key.as_deref(),
            request_hash: &request_hash,
            recipient: &recipient,
            body: &req.text,
            pool,
            requested_session_id: req.session,
            now,
            expires_at: now + secs(ttl),
        },
    )
    .await?;
    let (id, status) = match inserted {
        Inserted::New(id) => (id, StatusCode::ACCEPTED),
        Inserted::Existing {
            id,
            request_hash: h,
        } if h == request_hash.as_slice() => (id, StatusCode::OK),
        Inserted::Existing { .. } => return Err(ApiError::IdempotencyKeyReused),
    };
    let view = store::message_view(&state.db, tenant.tenant_id, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("message {id} vanished after insert"))?;
    Ok((status, Json(view.into())))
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
    pub remote_id: String,
    pub pool: String,
    pub name: Option<String>,
    pub phone: Option<String>,
    pub status: String,
    pub engine_loaded: bool,
    pub eligible: bool,
    pub score: u8,
    pub reasons: Vec<String>,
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

async fn list_sessions(
    State(state): State<AppState>,
    tenant: Tenant,
) -> Result<Json<serde_json::Value>, ApiError> {
    let now = OffsetDateTime::now_utc();
    let rows = store::tenant_sessions(&state.db, now, tenant.tenant_id).await?;
    let sessions: Vec<SessionResponse> = rows
        .into_iter()
        .map(|row| {
            let a = assess_session(&state, &row, now);
            SessionResponse {
                id: row.id,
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
                consecutive_failures: row.consecutive_failures,
                sent_last_minute: row.sent_last_minute,
                sent_last_day: row.sent_last_day,
                cooldown_until: row.cooldown_until.filter(|until| *until > now),
                last_active_at: row.last_active_at,
                last_seen_at: row.last_seen_at,
                last_success_at: row.last_success_at,
            }
        })
        .collect();
    Ok(Json(json!({ "sessions": sessions })))
}
