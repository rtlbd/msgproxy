//! Tenant events: what msgproxy tells a tenant's webhook endpoint. An event is written to the
//! outbox (`tenant_events`) in the same transaction as the change it reports, so a change is
//! never reported without having happened and never happens without being recorded.

use serde_json::json;
use sqlx::PgConnection;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::api::MessageResponse;
use crate::store::{self, NewEvent};

/// A message arrived on one of the tenant's sessions.
pub const MESSAGE_RECEIVED: &str = "message.received";

/// Every event type: one per message status a tenant can observe after `queued`, and inbound
/// messages.
pub const TYPES: [&str; 6] = [
    "message.sent",
    "message.delivered",
    "message.read",
    "message.failed",
    "message.unknown",
    MESSAGE_RECEIVED,
];

/// The event that reports a message of the tenant reaching `status`, if there is one.
pub fn type_for_status(status: &str) -> Option<&'static str> {
    match status {
        "sent" => Some("message.sent"),
        "delivered" => Some("message.delivered"),
        "read" => Some("message.read"),
        "failed" => Some("message.failed"),
        "unknown" => Some("message.unknown"),
        _ => None,
    }
}

/// Records that a message changed, if the tenant's endpoint takes this event type. The payload
/// carries the message exactly as `GET /v1/messages/{id}` shows it at this moment. Call inside
/// the transaction that changed the message.
pub async fn message_changed(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    message_id: Uuid,
    kind: &str,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    if !store::event_wanted(&mut *conn, tenant_id, kind).await? {
        return Ok(());
    }
    let Some(view) = store::message_view(&mut *conn, tenant_id, message_id).await? else {
        return Ok(());
    };
    let id = Uuid::new_v4();
    let payload = json!({
        "id": id,
        "type": kind,
        "created_at": now.format(&Rfc3339).map_err(|e| sqlx::Error::Encode(Box::new(e)))?,
        "data": { "message": MessageResponse::from(view) },
    });
    store::insert_event(
        conn,
        &NewEvent {
            id,
            tenant_id,
            kind,
            message_id: Some(message_id),
            payload: &payload,
            now,
        },
    )
    .await?;
    Ok(())
}

/// Records a message that arrived on one of the tenant's sessions. `data` is the event's
/// `data` object. Returns whether an event was written (the endpoint may not take the type).
pub async fn message_received(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    data: serde_json::Value,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    if !store::event_wanted(&mut *conn, tenant_id, MESSAGE_RECEIVED).await? {
        return Ok(false);
    }
    let id = Uuid::new_v4();
    let payload = json!({
        "id": id,
        "type": MESSAGE_RECEIVED,
        "created_at": now.format(&Rfc3339).map_err(|e| sqlx::Error::Encode(Box::new(e)))?,
        "data": data,
    });
    store::insert_event(
        conn,
        &NewEvent {
            id,
            tenant_id,
            kind: MESSAGE_RECEIVED,
            message_id: None,
            payload: &payload,
            now,
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reported_status_has_its_event() {
        assert_eq!(type_for_status("sent"), Some("message.sent"));
        assert_eq!(type_for_status("delivered"), Some("message.delivered"));
        assert_eq!(type_for_status("read"), Some("message.read"));
        assert_eq!(type_for_status("failed"), Some("message.failed"));
        assert_eq!(type_for_status("unknown"), Some("message.unknown"));
        // Waiting states are not reported, and an inbound message is not a status.
        assert_eq!(type_for_status("received"), None);
        assert!(TYPES.contains(&MESSAGE_RECEIVED));
        for status in ["sent", "delivered", "read", "failed", "unknown"] {
            assert!(TYPES.contains(&type_for_status(status).unwrap()));
        }
        assert_eq!(type_for_status("queued"), None);
        assert_eq!(type_for_status("sending"), None);
        assert_eq!(type_for_status(""), None);
    }
}
