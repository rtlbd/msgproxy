//! API errors: one JSON shape, `{"error": {"code": "...", "message": "..."}}`.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

/// `Retry-After` of `queue_full`: the queue drains at the pace of the tenant's sessions.
const QUEUE_FULL_RETRY_SECS: u64 = 10;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("missing or invalid API key")]
    Unauthorized,
    /// The dashboard's accounts API without a valid login.
    #[error("not logged in, or the login has expired")]
    NotLoggedIn,
    #[error("wrong e-mail address or password")]
    InvalidCredentials,
    /// Too many attempts at something that is guessed or abused (logins, e-mails sent).
    #[error("too many attempts: try again in {retry_after} s")]
    TooManyAttempts { retry_after: u64 },
    #[error("{0}")]
    NotFound(&'static str),
    /// [`ApiError::NotFound`] with a message that names what is missing (the Console, the CLI).
    #[error("{0}")]
    Missing(String),
    /// The tenant is suspended: it may read, not send.
    #[error("{0}")]
    PaymentRequired(String),
    #[error("{message}")]
    Invalid { code: &'static str, message: String },
    #[error("this Idempotency-Key was already used for a different request")]
    IdempotencyKeyReused,
    #[error("{message}")]
    Conflict { code: &'static str, message: String },
    #[error("the request body is larger than {limit} bytes")]
    TooLarge { limit: usize },
    #[error("{message}")]
    Forbidden { code: &'static str, message: String },
    #[error("the plan allows {limit} session(s)")]
    SessionLimit { limit: i32 },
    /// Nothing can do what was asked right now (no node has room, a node did not answer).
    #[error("{message}")]
    Unavailable { code: &'static str, message: String },
    #[error("too many requests: the plan allows {per_minute} a minute")]
    RateLimited {
        per_minute: u32,
        /// Seconds until the next request is allowed.
        retry_after: u64,
    },
    #[error("the plan's message quota for this {period} ({limit}) is used up")]
    QuotaExceeded {
        period: &'static str,
        limit: i64,
        /// Seconds until the period ends.
        retry_after: u64,
    },
    #[error("too many messages are waiting: the plan allows {limit} queued at once")]
    QueueFull { limit: i64 },
    #[error("internal error")]
    Internal(#[from] anyhow::Error),
}

impl ApiError {
    pub fn invalid(code: &'static str, message: impl Into<String>) -> Self {
        ApiError::Invalid {
            code,
            message: message.into(),
        }
    }

    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        ApiError::Conflict {
            code,
            message: message.into(),
        }
    }

    /// Seconds a client should wait before trying again, for the errors that pass.
    fn retry_after(&self) -> Option<u64> {
        match self {
            ApiError::RateLimited { retry_after, .. }
            | ApiError::QuotaExceeded { retry_after, .. }
            | ApiError::TooManyAttempts { retry_after } => Some((*retry_after).max(1)),
            ApiError::QueueFull { .. } => Some(QUEUE_FULL_RETRY_SECS),
            _ => None,
        }
    }

    fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            ApiError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            ApiError::NotLoggedIn => (StatusCode::UNAUTHORIZED, "not_logged_in"),
            ApiError::InvalidCredentials => (StatusCode::UNAUTHORIZED, "invalid_credentials"),
            ApiError::TooManyAttempts { .. } => {
                (StatusCode::TOO_MANY_REQUESTS, "too_many_attempts")
            }
            ApiError::NotFound(_) | ApiError::Missing(_) => (StatusCode::NOT_FOUND, "not_found"),
            ApiError::PaymentRequired(_) => (StatusCode::PAYMENT_REQUIRED, "payment_required"),
            ApiError::Invalid { code, .. } => (StatusCode::UNPROCESSABLE_ENTITY, code),
            ApiError::IdempotencyKeyReused => {
                (StatusCode::UNPROCESSABLE_ENTITY, "idempotency_key_reused")
            }
            ApiError::Conflict { code, .. } => (StatusCode::CONFLICT, code),
            ApiError::TooLarge { .. } => (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
            ApiError::Forbidden { code, .. } => (StatusCode::FORBIDDEN, code),
            ApiError::SessionLimit { .. } => (StatusCode::TOO_MANY_REQUESTS, "session_limit"),
            ApiError::Unavailable { code, .. } => (StatusCode::SERVICE_UNAVAILABLE, code),
            ApiError::RateLimited { .. } => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            ApiError::QuotaExceeded { .. } => (StatusCode::TOO_MANY_REQUESTS, "quota_exceeded"),
            ApiError::QueueFull { .. } => (StatusCode::TOO_MANY_REQUESTS, "queue_full"),
            ApiError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        }
    }
}

impl ApiError {
    /// The error for a person at the CLI: the message, or the cause of an internal error.
    pub fn into_cli(self) -> anyhow::Error {
        match self {
            ApiError::Internal(e) => e,
            other => anyhow::anyhow!("{other}"),
        }
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        ApiError::Internal(e.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code) = self.status_and_code();
        if let ApiError::Internal(e) = &self {
            tracing::error!(error = %format!("{e:#}"), "request failed");
        }
        let body = Json(json!({ "error": { "code": code, "message": self.to_string() } }));
        let retry_after = self.retry_after();
        let mut response = (status, body).into_response();
        if let Some(seconds) = retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        if matches!(self, ApiError::Unauthorized) {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}
