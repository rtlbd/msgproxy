//! OpenWA webhook receiver: `POST /v1/hooks/openwa/{node}`.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use sha2::Sha256;
use time::OffsetDateTime;

use crate::error::ApiError;
use crate::state::AppState;
use crate::{events, store};

const SIGNATURE_HEADER: &str = "x-openwa-signature";
const IDEMPOTENCY_HEADER: &str = "x-openwa-idempotency-key";

/// `true` when `header` is `sha256=` + hex(HMAC-SHA256(secret, body)). Constant-time.
pub fn signature_valid(secret: &[u8], body: &[u8], header: &str) -> bool {
    let Some(hex_sig) = header.trim().strip_prefix("sha256=") else {
        return false;
    };
    let Ok(expected) = hex::decode(hex_sig) else {
        return false;
    };
    let Ok(mut mac) = <Hmac<Sha256> as KeyInit>::new_from_slice(secret) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Envelope {
    event: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    data: serde_json::Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    message_id: String,
    status: String,
}

#[derive(Debug, Deserialize)]
struct StatusData {
    status: String,
}

pub async fn openwa_webhook(
    State(state): State<AppState>,
    Path(node): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let Some(node_config) = state.config.node(&node) else {
        return Err(ApiError::NotFound("unknown node"));
    };
    let signature = headers
        .get(SIGNATURE_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !signature_valid(node_config.webhook_secret.as_bytes(), &body, signature) {
        return Err(ApiError::Unauthorized);
    }
    let envelope: Envelope = serde_json::from_slice(&body)
        .map_err(|e| ApiError::invalid("invalid_payload", format!("invalid webhook body: {e}")))?;
    let idempotency_key = headers
        .get(IDEMPOTENCY_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|k| !k.is_empty())
        .map(str::to_owned);

    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    if let Some(key) = &idempotency_key
        && !store::first_delivery(&mut tx, &node, key, &envelope.event, now).await?
    {
        tx.rollback().await?;
        return Ok(StatusCode::OK);
    }
    apply(&mut tx, &node, &envelope, now).await?;
    tx.commit().await?;
    Ok(StatusCode::OK)
}

async fn apply(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    node: &str,
    envelope: &Envelope,
    now: OffsetDateTime,
) -> Result<(), ApiError> {
    let Some(session) = envelope.session_id.as_deref() else {
        return Ok(());
    };
    match envelope.event.as_str() {
        "message.ack" | "message.failed" => {
            let Ok(receipt) = serde_json::from_value::<Receipt>(envelope.data.clone()) else {
                tracing::warn!(node, event = %envelope.event, "receipt without messageId/status");
                return Ok(());
            };
            // Forward only: sent → delivered → read; failed only from sent.
            let (to, from): (&str, &[&str]) = match receipt.status.as_str() {
                "delivered" => ("delivered", &["sent"]),
                "read" => ("read", &["sent", "delivered"]),
                "failed" => ("failed", &["sent"]),
                _ => return Ok(()),
            };
            let moved =
                store::apply_receipt(tx, node, session, &receipt.message_id, to, from, now).await?;
            // Tell the tenant, in the transaction that moved the message. A receipt that was
            // ignored (out of order, or already applied) moves nothing and reports nothing.
            if let Some(kind) = events::type_for_status(to) {
                for (tenant_id, message_id) in moved {
                    events::message_changed(tx, tenant_id, message_id, kind, now).await?;
                }
            }
        }
        "session.status" => {
            if let Ok(data) = serde_json::from_value::<StatusData>(envelope.data.clone()) {
                store::set_remote_status(tx, node, session, &data.status, now).await?;
            }
        }
        "session.disconnected" => {
            store::set_remote_status(tx, node, session, "disconnected", now).await?;
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sign(secret: &[u8], body: &[u8]) -> String {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret).unwrap();
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    #[test]
    fn valid_signature_is_accepted() {
        let body = br#"{"event":"message.ack"}"#;
        assert!(signature_valid(
            b"secret-0123456789",
            body,
            &sign(b"secret-0123456789", body)
        ));
    }

    #[test]
    fn known_vector() {
        // RFC 4231 test case 2: key "Jefe", data "what do ya want for nothing?".
        assert!(signature_valid(
            b"Jefe",
            b"what do ya want for nothing?",
            "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
        ));
    }

    #[test]
    fn everything_else_is_refused() {
        let body = b"{}";
        let good = sign(b"secret-0123456789", body);
        assert!(!signature_valid(b"other-secret-0000", body, &good));
        assert!(!signature_valid(b"secret-0123456789", b"{ }", &good));
        assert!(!signature_valid(b"secret-0123456789", body, ""));
        assert!(!signature_valid(
            b"secret-0123456789",
            body,
            &good.replace("sha256=", "")
        ));
        assert!(!signature_valid(b"secret-0123456789", body, "sha256=zz"));
        assert!(!signature_valid(
            b"secret-0123456789",
            body,
            &good[..good.len() - 2]
        ));
    }
}
