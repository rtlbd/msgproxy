//! OpenWA webhook receiver: `POST /v1/hooks/openwa/{node}`.

use std::borrow::Cow;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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

/// Reads a field when it has the expected type and leaves it out when it has not. OpenWA
/// retries a webhook a few times and then drops it, and its plugins may rewrite a message's
/// fields: one field of an unexpected type must cost that field, never the message.
fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// A message id: a string, or a number written as one. Anything else is no id.
fn lenient_id<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::String(id) => id,
        Value::Number(id) => id.to_string(),
        _ => String::new(),
    })
}

/// OpenWA's `message.received` payload: the fields msgproxy passes on. Everything but the id is
/// optional here, and read leniently ([`lenient`]), so a field OpenWA leaves out, adds or
/// changes never loses a message.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InboundMessage {
    #[serde(deserialize_with = "lenient_id")]
    pub id: String,
    #[serde(deserialize_with = "lenient")]
    pub from: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub chat_id: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub body: Option<String>,
    #[serde(rename = "type", deserialize_with = "lenient")]
    pub content_type: Option<String>,
    /// Seconds since the Unix epoch.
    #[serde(deserialize_with = "lenient")]
    pub timestamp: Option<f64>,
    #[serde(deserialize_with = "lenient")]
    pub is_group: Option<bool>,
    /// `individual`, `group`, `channel`, `status`, `broadcast` or `unknown`.
    #[serde(deserialize_with = "lenient")]
    pub kind: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub from_me: Option<bool>,
    /// The sender's number when OpenWA resolved it (`RESOLVE_LID_TO_PHONE`).
    #[serde(deserialize_with = "lenient")]
    pub sender_phone: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub is_forwarded: Option<bool>,
    #[serde(deserialize_with = "lenient")]
    pub contact: Option<InboundContact>,
    #[serde(deserialize_with = "lenient")]
    pub media: Option<InboundMedia>,
    #[serde(deserialize_with = "lenient")]
    pub quoted_message: Option<InboundQuote>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InboundContact {
    #[serde(deserialize_with = "lenient")]
    pub name: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub push_name: Option<String>,
}

/// What a media message carried. The content itself (`data`) is never read or passed on.
/// OpenWA sends content only up to its `WEBHOOK_MEDIA_INLINE_MAX_BYTES`, and never a webhook
/// larger than its `WEBHOOK_MAX_PAYLOAD_BYTES` (1 MiB unless changed): larger media arrive as
/// `omitted` with their size.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InboundMedia {
    #[serde(deserialize_with = "lenient")]
    pub mimetype: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub filename: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct InboundQuote {
    #[serde(deserialize_with = "lenient_id")]
    pub id: String,
    #[serde(deserialize_with = "lenient")]
    pub body: Option<String>,
}

/// Longest id or key remembered as it is. PostgreSQL cannot index a value of a few kilobytes.
const KEY_MAX: usize = 512;

/// What a node's id or idempotency key is remembered under: itself, unless PostgreSQL could not
/// store it (a NUL character) or index it (too long). Then its hash, which tells a repeat from
/// a new one just as well.
pub fn dedupe_key(id: &str) -> Cow<'_, str> {
    if id.len() <= KEY_MAX && !id.contains('\0') {
        Cow::Borrowed(id)
    } else {
        Cow::Owned(format!(
            "sha256:{}",
            hex::encode(Sha256::digest(id.as_bytes()))
        ))
    }
}

/// Takes the NUL characters out of every string of a JSON value. Text from WhatsApp may
/// contain them and JSON may carry them (`\u0000`), but PostgreSQL stores them neither in
/// `text` nor in `jsonb`: the insert would fail, and with it every retry of the webhook.
pub fn without_nul(value: Value) -> Value {
    match value {
        Value::String(s) if s.contains('\0') => Value::String(s.replace('\0', "")),
        Value::Array(items) => Value::Array(items.into_iter().map(without_nul).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key.replace('\0', ""), without_nul(value)))
                .collect(),
        ),
        other => other,
    }
}

/// Rewrites half surrogate pairs in JSON text (`"\ud83d"` without its other half) as U+FFFD.
/// JavaScript writes them for text that was cut in the middle of an emoji; they are no valid
/// Unicode, and the JSON parser refuses the whole document because of them. `None` when the
/// text has none.
pub fn repair_lone_surrogates(json: &[u8]) -> Option<Vec<u8>> {
    // The code unit of a `\uXXXX` escape starting at `at`.
    let unit = |at: usize| -> Option<u16> {
        let escape = json.get(at..at + 6)?;
        if &escape[..2] != b"\\u" {
            return None;
        }
        let digits = &escape[2..];
        if !digits.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    };
    let mut out = Vec::with_capacity(json.len());
    let mut changed = false;
    let mut i = 0;
    while i < json.len() {
        // A backslash only ever appears inside a string, where it starts an escape.
        if json[i] != b'\\' {
            out.push(json[i]);
            i += 1;
            continue;
        }
        match unit(i) {
            Some(0xD800..=0xDBFF) if matches!(unit(i + 6), Some(0xDC00..=0xDFFF)) => {
                out.extend_from_slice(&json[i..i + 12]);
                i += 12;
            }
            Some(0xD800..=0xDFFF) => {
                out.extend_from_slice(b"\\ufffd");
                changed = true;
                i += 6;
            }
            Some(_) => {
                out.extend_from_slice(&json[i..i + 6]);
                i += 6;
            }
            // Any other escape (`\\`, `\"`, `\n`, …) is two bytes.
            None => {
                let end = (i + 2).min(json.len());
                out.extend_from_slice(&json[i..end]);
                i = end;
            }
        }
    }
    changed.then_some(out)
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
            "quoted": m.quoted_message.as_ref().map(|q| json!({
                "id": (!q.id.is_empty()).then_some(&q.id),
                "text": q.body,
            })),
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
    // A gateway's webhooks, signed with a gateway's secret. A business account of the Cloud
    // API has its own route and its own format (`meta_hooks`).
    let Some(node_config) = known.filter(|node| node.openwa().is_some()) else {
        return Err(ApiError::NotFound("unknown node"));
    };
    let signature = headers
        .get(SIGNATURE_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !signature_valid(node_config.webhook_secret.as_bytes(), &body, signature) {
        return Err(ApiError::Unauthorized);
    }
    let envelope: Envelope = match serde_json::from_slice(&body) {
        Ok(envelope) => envelope,
        // Text cut in the middle of an emoji is the one thing JavaScript writes that this
        // parser refuses: repair it rather than lose the message.
        Err(e) => repair_lone_surrogates(&body)
            .and_then(|repaired| serde_json::from_slice(&repaired).ok())
            .ok_or_else(|| {
                ApiError::invalid("invalid_payload", format!("invalid webhook body: {e}"))
            })?,
    };
    // Nothing msgproxy knows has a NUL in its name, and PostgreSQL would refuse to look.
    if envelope.event.contains('\0')
        || envelope
            .session_id
            .as_deref()
            .is_some_and(|id| id.contains('\0'))
    {
        return Ok(StatusCode::OK);
    }
    let idempotency_key = headers
        .get(IDEMPOTENCY_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|k| !k.is_empty())
        .map(|k| dedupe_key(k).into_owned());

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
            if receipt.message_id.contains('\0') {
                // No message msgproxy sent has such an id.
                return Ok(Applied::Nothing);
            }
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
            if let Ok(data) = serde_json::from_value::<StatusData>(envelope.data.clone())
                && !data.status.contains('\0')
            {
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
    if !store::first_inbound(tx, owner.session_id, &dedupe_key(&message.id), now).await? {
        return Ok(false);
    }
    let data = without_nul(inbound_event_data(
        &message,
        owner.session_id,
        owner.phone.as_deref(),
    ));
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

    #[test]
    fn a_field_of_an_unexpected_type_costs_that_field_not_the_message() {
        let mut odd = text_message();
        odd["timestamp"] = json!("yesterday");
        odd["body"] = json!(null);
        odd["isGroup"] = json!("no");
        odd["contact"] = json!(17);
        odd["media"] = json!({ "mimetype": ["image/png"], "filename": "a.png", "sizeBytes": -1 });
        odd["quotedMessage"] = json!({ "id": 5, "body": { "not": "text" } });
        odd["senderPhone"] = json!({ "n": 1 });
        let m = inbound(odd);
        assert_eq!(inbound_skip(&m), None);
        assert_eq!(m.id, "false_8801712345678@c.us_3EB0A1");
        assert_eq!(inbound_sender(&m).as_deref(), Some("8801712345678"));
        let data = inbound_event_data(&m, uuid::Uuid::nil(), None);
        assert_eq!(
            data["message"],
            json!({
                "id": "false_8801712345678@c.us_3EB0A1", "from": "8801712345678",
                "chat_id": "8801712345678@c.us", "sender_name": null, "type": "chat",
                "text": null, "sent_at": null, "forwarded": false,
                "media": { "mimetype": null, "filename": "a.png", "size_bytes": null },
                "quoted": { "id": "5", "text": null },
            })
        );
        // An id that is no id is the one thing a message cannot do without.
        let mut no_id = text_message();
        no_id["id"] = json!({ "_serialized": "x" });
        assert_eq!(inbound_skip(&inbound(no_id)), Some(Skip::NoId));
        // And a payload that is no object at all is still refused as a whole.
        assert!(serde_json::from_value::<InboundMessage>(json!("text")).is_err());
    }

    #[test]
    fn ids_the_database_cannot_hold_are_remembered_by_their_hash() {
        assert_eq!(dedupe_key("msg_s1_AAA_wh1"), "msg_s1_AAA_wh1");
        let at_the_limit = "k".repeat(KEY_MAX);
        assert_eq!(dedupe_key(&at_the_limit), at_the_limit.as_str());
        let long = "k".repeat(KEY_MAX + 1);
        let hashed = dedupe_key(&long);
        assert!(
            hashed.starts_with("sha256:") && hashed.len() == 7 + 64,
            "{hashed}"
        );
        assert_eq!(hashed, dedupe_key(&long), "the same id, the same key");
        assert_ne!(hashed, dedupe_key(&format!("{long}x")));
        let with_nul = dedupe_key("a\0b");
        assert!(with_nul.starts_with("sha256:"));
        assert_ne!(with_nul, dedupe_key("ab"));
    }

    #[test]
    fn nul_characters_are_taken_out_of_every_string() {
        let cleaned = without_nul(json!({
            "te\0xt": "a\0b\0", "list": ["\0", { "deep": "x\0y" }], "n": 1, "none": null
        }));
        assert_eq!(
            cleaned,
            json!({ "text": "ab", "list": ["", { "deep": "xy" }], "n": 1, "none": null })
        );
        assert!(!cleaned.to_string().contains("\\u0000"));
    }

    #[test]
    fn half_a_surrogate_pair_is_replaced_and_everything_else_is_left_alone() {
        // What JavaScript writes for "Hi" and an emoji, cut after the first half of the emoji.
        let cut = br#"{"body":"Hi \ud83d","n":1}"#;
        assert!(
            serde_json::from_slice::<Value>(cut).is_err(),
            "the parser refuses it as it is"
        );
        let repaired = repair_lone_surrogates(cut).expect("something to repair");
        assert_eq!(
            serde_json::from_slice::<Value>(&repaired).unwrap(),
            json!({ "body": "Hi \u{fffd}", "n": 1 })
        );
        let cases: [(&[u8], Option<&str>); 7] = [
            // A whole pair is a character: untouched.
            (br#""\ud83d\ude00""#, None),
            // The second half alone, a first half before another first half, one at the end.
            (br#""\ude00""#, Some("\u{fffd}")),
            (br#""\ud83d\ud83d\ude00""#, Some("\u{fffd}\u{1f600}")),
            (br#""a\ud83d""#, Some("a\u{fffd}")),
            // An escaped backslash followed by what only looks like an escape.
            (br#""\\ud83d""#, None),
            (br#""\\\ud83d""#, Some("\\\u{fffd}")),
            // Ordinary escapes and text.
            (br#""\u00e9\n\"x\"""#, None),
        ];
        for (text, expected) in cases {
            let shown = String::from_utf8_lossy(text).into_owned();
            let repaired = repair_lone_surrogates(text);
            match expected {
                None => assert_eq!(repaired, None, "{shown}"),
                Some(expected) => {
                    let value: Value = serde_json::from_slice(&repaired.unwrap()).unwrap();
                    assert_eq!(value, json!(expected), "{shown}");
                }
            }
        }
        // Text that is no JSON at all comes back unharmed or not at all, and never panics.
        for junk in [
            &b"\\"[..],
            b"\\u",
            b"\\ud83",
            b"\\ud83d",
            b"\\ud83d\\",
            b"\\uzzzz",
        ] {
            let _ = repair_lone_surrogates(junk);
        }
    }
}
