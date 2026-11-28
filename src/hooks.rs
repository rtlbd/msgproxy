//! OpenWA webhook receiver: `POST /v1/hooks/openwa/{node}`.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::error::ApiError;
use crate::metrics::Counter;
use crate::state::AppState;
use crate::{events, phone, store};

/// How often an unknown node name in the URL may cause the nodes to be read again.
const NODE_RELOAD: std::time::Duration = std::time::Duration::from_secs(5);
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

/// OpenWA's `message.received` payload: the fields msgproxy passes on. Everything but the id is
/// optional here, so a field OpenWA leaves out or adds never loses a message.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InboundMessage {
    pub id: String,
    pub from: Option<String>,
    pub chat_id: Option<String>,
    pub body: Option<String>,
    #[serde(rename = "type")]
    pub content_type: Option<String>,
    /// Seconds since the Unix epoch.
    pub timestamp: Option<f64>,
    pub is_group: Option<bool>,
    /// `individual`, `group`, `channel`, `status`, `broadcast` or `unknown`.
    pub kind: Option<String>,
    pub from_me: Option<bool>,
    /// The sender's number when OpenWA resolved it (`RESOLVE_LID_TO_PHONE`).
    pub sender_phone: Option<String>,
    pub is_forwarded: Option<bool>,
    pub contact: Option<InboundContact>,
    pub media: Option<InboundMedia>,
    pub quoted_message: Option<InboundQuote>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InboundContact {
    pub name: Option<String>,
    pub push_name: Option<String>,
}

/// What a media message carried. The content itself (`data`) is never read or passed on.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InboundMedia {
    pub mimetype: Option<String>,
    pub filename: Option<String>,
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct InboundQuote {
    pub id: Option<String>,
    pub body: Option<String>,
}

/// Why an inbound message is not passed on to the tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    /// It has no id to tell it from its repeats.
    NoId,
    /// The account itself sent it (from the phone or another device).
    OwnMessage,
    /// A group, channel, status or broadcast message: msgproxy handles one-to-one chats.
    NotOneToOne,
}

/// Whether an inbound message is one msgproxy passes on: a message from somebody else in a
/// one-to-one chat.
pub fn inbound_skip(m: &InboundMessage) -> Option<Skip> {
    if m.id.trim().is_empty() {
        return Some(Skip::NoId);
    }
    if m.from_me == Some(true) {
        return Some(Skip::OwnMessage);
    }
    let one_to_one = match m.kind.as_deref() {
        Some(kind) => kind == "individual",
        // An older gateway without `kind`: go by the group flag and the chat id.
        None => {
            m.is_group != Some(true)
                && !m
                    .chat_id
                    .as_deref()
                    .or(m.from.as_deref())
                    .is_some_and(|chat| chat.ends_with("@g.us") || chat.ends_with("@broadcast"))
        }
    };
    (!one_to_one).then_some(Skip::NotOneToOne)
}

/// The sender's phone number, when it can be known: the number OpenWA resolved, else the
/// number in a `<digits>@c.us` chat id. A privacy id (`…@lid`) is not a phone number.
pub fn inbound_sender(m: &InboundMessage) -> Option<String> {
    if let Some(number) = m.sender_phone.as_deref().and_then(phone::normalize) {
        return Some(number);
    }
    let chat = m.from.as_deref().or(m.chat_id.as_deref())?;
    let digits = chat.strip_suffix("@c.us")?;
    phone::normalize(digits)
}

/// The `data` of the `message.received` event a tenant gets.
pub fn inbound_event_data(
    m: &InboundMessage,
    session_id: uuid::Uuid,
    session_phone: Option<&str>,
) -> Value {
    let sent_at = m
        .timestamp
        .filter(|t| t.is_finite() && *t >= 0.0)
        // Whole seconds are what WhatsApp reports; the cast saturates on absurd values.
        .and_then(|t| OffsetDateTime::from_unix_timestamp(t as i64).ok())
        .and_then(|t| t.format(&Rfc3339).ok());
    let sender_name = m
        .contact
        .as_ref()
        .and_then(|c| c.push_name.clone().or_else(|| c.name.clone()));
    json!({
        "session": { "id": session_id, "phone": session_phone },
        "message": {
            "id": m.id,
            "from": inbound_sender(m),
            "chat_id": m.chat_id.as_deref().or(m.from.as_deref()),
            "sender_name": sender_name,
            "type": m.content_type,
            "text": m.body,
            "sent_at": sent_at,
            "forwarded": m.is_forwarded.unwrap_or(false),
            "media": m.media.as_ref().map(|media| json!({
                "mimetype": media.mimetype,
                "filename": media.filename,
                "size_bytes": media.size_bytes,
            })),
            "quoted": m.quoted_message.as_ref().map(|q| json!({ "id": q.id, "text": q.body })),
        },
    })
}

/// What a webhook did, for the counters (counted once its transaction has committed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applied {
    Nothing,
    Receipts { status: &'static str, moved: usize },
    Inbound { forwarded: bool },
}

pub async fn openwa_webhook(
    State(state): State<AppState>,
    Path(node): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let known = match state.nodes.get(&node) {
        Some(known) => Some(known),
        // Perhaps a node another instance added a moment ago: look once more, but not on
        // every stray request.
        None => {
            state.nodes.reload_if_older(&state.db, NODE_RELOAD).await?;
            state.nodes.get(&node)
        }
    };
    let Some(node_config) = known else {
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
    let applied = apply(&mut tx, &node, &envelope, now).await?;
    tx.commit().await?;
    match applied {
        Applied::Nothing => {}
        Applied::Receipts { status, moved } => {
            state
                .metrics
                .add(Counter::Receipts, &[("status", status)], moved as u64);
        }
        Applied::Inbound { forwarded } => {
            let result = if forwarded { "forwarded" } else { "ignored" };
            state
                .metrics
                .inc(Counter::InboundMessages, &[("result", result)]);
        }
    }
    Ok(StatusCode::OK)
}

async fn apply(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    node: &str,
    envelope: &Envelope,
    now: OffsetDateTime,
) -> Result<Applied, ApiError> {
    let Some(session) = envelope.session_id.as_deref() else {
        // Nothing to apply it to. An inbound message without a session is counted as ignored.
        return Ok(if envelope.event == "message.received" {
            Applied::Inbound { forwarded: false }
        } else {
            Applied::Nothing
        });
    };
    match envelope.event.as_str() {
        "message.ack" | "message.failed" => {
            let Ok(receipt) = serde_json::from_value::<Receipt>(envelope.data.clone()) else {
                tracing::warn!(node, event = %envelope.event, "receipt without messageId/status");
                return Ok(Applied::Nothing);
            };
            // Forward only: sent → delivered → read; failed only from sent.
            let (to, from): (&'static str, &[&str]) = match receipt.status.as_str() {
                "delivered" => ("delivered", &["sent"]),
                "read" => ("read", &["sent", "delivered"]),
                "failed" => ("failed", &["sent"]),
                _ => return Ok(Applied::Nothing),
            };
            let moved =
                store::apply_receipt(tx, node, session, &receipt.message_id, to, from, now).await?;
            // Tell the tenant, in the transaction that moved the message. A receipt that was
            // ignored (out of order, or already applied) moves nothing and reports nothing.
            if let Some(kind) = events::type_for_status(to) {
                for (tenant_id, message_id) in &moved {
                    events::message_changed(tx, *tenant_id, *message_id, kind, now).await?;
                }
            }
            Ok(Applied::Receipts {
                status: to,
                moved: moved.len(),
            })
        }
        "message.received" => {
            let forwarded = receive(tx, node, session, &envelope.data, now).await?;
            Ok(Applied::Inbound { forwarded })
        }
        "session.status" => {
            if let Ok(data) = serde_json::from_value::<StatusData>(envelope.data.clone()) {
                store::set_remote_status(tx, node, session, &data.status, now).await?;
            }
            Ok(Applied::Nothing)
        }
        "session.disconnected" => {
            store::set_remote_status(tx, node, session, "disconnected", now).await?;
            Ok(Applied::Nothing)
        }
        _ => Ok(Applied::Nothing),
    }
}

/// Passes a message that arrived on a session on to the tenant that owns the session, once.
/// Returns whether an event for the tenant was written.
async fn receive(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    node: &str,
    remote_session_id: &str,
    data: &Value,
    now: OffsetDateTime,
) -> Result<bool, ApiError> {
    let Ok(message) = serde_json::from_value::<InboundMessage>(data.clone()) else {
        tracing::warn!(node, "message.received with a payload msgproxy cannot read");
        return Ok(false);
    };
    if let Some(reason) = inbound_skip(&message) {
        tracing::debug!(node, ?reason, "inbound message not passed on");
        return Ok(false);
    }
    // Only a session a tenant uses has somebody to pass the message on to.
    let Some(owner) = store::session_owner(tx, node, remote_session_id).await? else {
        return Ok(false);
    };
    // One message, one event: the node may deliver it again (a retry, or a second webhook
    // registered on the session, each with its own idempotency key).
    if !store::first_inbound(tx, owner.session_id, &message.id, now).await? {
        return Ok(false);
    }
    let data = inbound_event_data(&message, owner.session_id, owner.phone.as_deref());
    Ok(events::message_received(tx, owner.tenant_id, data, now).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inbound(value: Value) -> InboundMessage {
        serde_json::from_value(value).unwrap()
    }

    /// A `message.received` payload as OpenWA documents it.
    fn text_message() -> Value {
        json!({
            "id": "false_8801712345678@c.us_3EB0A1", "from": "8801712345678@c.us",
            "to": "8801700000001@c.us", "chatId": "8801712345678@c.us", "body": "hello",
            "type": "chat", "timestamp": 1_764_324_000, "isGroup": false, "kind": "individual",
            "fromMe": false, "contact": { "name": "Karim", "pushName": "K" },
            "somethingNew": { "ignored": true }
        })
    }

    #[test]
    fn a_one_to_one_message_from_somebody_else_is_passed_on() {
        let m = inbound(text_message());
        assert_eq!(inbound_skip(&m), None);
        assert_eq!(inbound_sender(&m).as_deref(), Some("8801712345678"));
        let session = uuid::Uuid::from_u128(7);
        let data = inbound_event_data(&m, session, Some("8801700000001"));
        assert_eq!(
            data,
            json!({
                "session": { "id": session, "phone": "8801700000001" },
                "message": {
                    "id": "false_8801712345678@c.us_3EB0A1",
                    "from": "8801712345678",
                    "chat_id": "8801712345678@c.us",
                    "sender_name": "K",
                    "type": "chat",
                    "text": "hello",
                    "sent_at": "2025-11-28T10:00:00Z",
                    "forwarded": false,
                    "media": null,
                    "quoted": null,
                }
            })
        );
    }

    #[test]
    fn own_group_and_broadcast_messages_are_not_passed_on() {
        let with = |key: &str, value: Value| {
            let mut v = text_message();
            v[key] = value;
            inbound(v)
        };
        assert_eq!(
            inbound_skip(&with("fromMe", json!(true))),
            Some(Skip::OwnMessage)
        );
        for kind in ["group", "channel", "status", "broadcast", "unknown"] {
            assert_eq!(
                inbound_skip(&with("kind", json!(kind))),
                Some(Skip::NotOneToOne),
                "{kind}"
            );
        }
        assert_eq!(inbound_skip(&with("id", json!(""))), Some(Skip::NoId));
        assert_eq!(inbound_skip(&inbound(json!({}))), Some(Skip::NoId));

        // Without `kind` (an older gateway) the group flag and the chat id decide.
        let old = |chat: &str, group: Value| {
            let mut v = json!({ "id": "x", "from": chat, "body": "hi" });
            v["isGroup"] = group;
            inbound(v)
        };
        assert_eq!(inbound_skip(&old("8801712345678@c.us", json!(false))), None);
        assert_eq!(inbound_skip(&old("8801712345678@c.us", Value::Null)), None);
        assert_eq!(
            inbound_skip(&old("120363000000000000@g.us", Value::Null)),
            Some(Skip::NotOneToOne)
        );
        assert_eq!(
            inbound_skip(&old("8801712345678@c.us", json!(true))),
            Some(Skip::NotOneToOne)
        );
        assert_eq!(
            inbound_skip(&old("status@broadcast", Value::Null)),
            Some(Skip::NotOneToOne)
        );
    }

    #[test]
    fn the_sender_is_a_phone_number_or_nothing() {
        let from = |v: Value| inbound_sender(&inbound(v));
        assert_eq!(
            from(json!({ "id": "x", "from": "8801712345678@c.us" })).as_deref(),
            Some("8801712345678")
        );
        // A privacy id is not a number; the resolved number is used when the gateway gives it.
        assert_eq!(
            from(json!({ "id": "x", "from": "123456789012345@lid" })),
            None
        );
        assert_eq!(
            from(json!({ "id": "x", "from": "123456789012345@lid", "senderPhone": "+880 1712-345678" }))
                .as_deref(),
            Some("8801712345678")
        );
        assert_eq!(
            from(json!({ "id": "x", "chatId": "8801712345678@c.us" })).as_deref(),
            Some("8801712345678")
        );
        assert_eq!(
            from(json!({ "id": "x", "from": "not-a-number@c.us" })),
            None
        );
        assert_eq!(from(json!({ "id": "x" })), None);
    }

    #[test]
    fn media_is_described_but_its_content_is_never_passed_on() {
        let m = inbound(json!({
            "id": "x", "from": "8801712345678@c.us", "kind": "individual", "type": "image",
            "body": "", "timestamp": 1_764_324_000.5, "isForwarded": true,
            "media": { "mimetype": "image/jpeg", "filename": "a.jpg", "sizeBytes": 2048,
                       "data": "QUJDREVGRw==" },
            "quotedMessage": { "id": "q1", "body": "earlier" }
        }));
        let data = inbound_event_data(&m, uuid::Uuid::nil(), None);
        assert_eq!(
            data["message"]["media"],
            json!({ "mimetype": "image/jpeg", "filename": "a.jpg", "size_bytes": 2048 })
        );
        assert_eq!(
            data["message"]["quoted"],
            json!({ "id": "q1", "text": "earlier" })
        );
        assert_eq!(data["message"]["forwarded"], true);
        assert_eq!(data["message"]["sent_at"], "2025-11-28T10:00:00Z");
        assert_eq!(data["session"]["phone"], Value::Null);
        assert!(!data.to_string().contains("QUJDREVGRw"), "no media content");
        // A timestamp that is not one is left out rather than guessed.
        for bad in [json!(-5), json!(1e300), json!("soon")] {
            let mut v = json!({ "id": "x" });
            v["timestamp"] = bad.clone();
            let parsed: Result<InboundMessage, _> = serde_json::from_value(v);
            if let Ok(m) = parsed {
                assert_eq!(
                    inbound_event_data(&m, uuid::Uuid::nil(), None)["message"]["sent_at"],
                    Value::Null,
                    "{bad}"
                );
            }
        }
    }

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
