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

/// Every event type, one per message status a tenant can observe after `queued`.
pub const TYPES: [&str; 5] = [
    "message.sent",
    "message.delivered",
    "message.read",
    "message.failed",
    "message.unknown",
];

/// The event that reports a message reaching `status`, if there is one.
pub fn type_for_status(status: &str) -> Option<&'static str> {
    TYPES
        .iter()
        .copied()
        .find(|kind| kind.strip_prefix("message.") == Some(status))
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
        // Waiting states are not reported.
        assert_eq!(type_for_status("queued"), None);
        assert_eq!(type_for_status("sending"), None);
        assert_eq!(type_for_status(""), None);
    }
}
