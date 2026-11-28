//! Webhooks from Meta's WhatsApp Cloud API: `GET` and `POST /v1/hooks/meta/{node}`.
//!
//! Meta posts one kind of notification for everything about a business account. msgproxy
//! reads the `messages` field of it: what became of the messages it sent (`statuses`) and what
//! arrived on the account's numbers (`messages`). The rest (template reviews, quality changes,
//! account alerts) is acknowledged and ignored: a number's standing is read by the poller.
//!
//! Facts about these webhooks that shape the code (sources in `docs/architecture.md`):
//!
//! - Each request is signed with the app's secret over its raw bytes (`X-Hub-Signature-256`).
//! - Only an answer of exactly `200` counts as received. Anything else is delivered again, for
//!   up to seven days, and deliveries can repeat and arrive out of order. So everything here is
//!   safe to apply twice and in any order, and nothing in a notification's content may make
//!   the answer an error.
//! - One request can carry up to a thousand updates, for several numbers.
//! - A user may be known by an id instead of a phone number (`from_user_id`): `from` can be
//!   missing.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use subtle::ConstantTimeEq;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::config::Provider;
use crate::error::ApiError;
use crate::hooks::{
    InboundContact, InboundMedia, InboundMessage, InboundQuote, dedupe_key, inbound_event_data,
    repair_lone_surrogates, signature_valid, without_nul,
};
use crate::metrics::Counter;
use crate::nodes::Node;
use crate::state::AppState;
use crate::store::{self, ProviderStatus};
use crate::{events, phone};

/// How often an unknown node name in the URL may cause the nodes to be read again.
const NODE_RELOAD: std::time::Duration = std::time::Duration::from_secs(5);
const SIGNATURE_HEADER: &str = "x-hub-signature-256";
/// Longest challenge echoed back in the verification handshake.
const CHALLENGE_MAX: usize = 256;
/// Longest error text kept on a message.
const ERROR_MAX: usize = 300;

/// The node named in the URL, when it is a business account of the Cloud API.
async fn meta_node(state: &AppState, name: &str) -> Result<Arc<Node>, ApiError> {
    let known = match state.nodes.get(name) {
        Some(known) => Some(known),
        // Perhaps a node another instance added a moment ago: look once more, but not on
        // every stray request.
        None => {
            state.nodes.reload_if_older(&state.db, NODE_RELOAD).await?;
            state.nodes.get(name)
        }
    };
    known
        .filter(|node| node.provider == Provider::MetaCloud)
        .ok_or(ApiError::NotFound("unknown node"))
}

/// `GET /v1/hooks/meta/{node}`: Meta verifies the callback URL when it is entered. It sends
/// the verify token the operator chose and expects its challenge back.
pub async fn verify(
    State(state): State<AppState>,
    Path(node): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let node = meta_node(&state, &node).await?;
    let get = |key: &str| query.get(key).map(String::as_str).unwrap_or_default();
    let token_matches = node.verify_token.as_deref().is_some_and(|expected| {
        bool::from(
            expected
                .as_bytes()
                .ct_eq(get("hub.verify_token").as_bytes()),
        )
    });
    let challenge = get("hub.challenge");
    if get("hub.mode") != "subscribe"
        || !token_matches
        || challenge.is_empty()
        || challenge.len() > CHALLENGE_MAX
    {
        return Err(ApiError::Forbidden {
            code: "verification_failed",
            message: "the verify token does not match".to_owned(),
        });
    }
    // The challenge comes from the caller: it goes back as plain text, never as markup.
    let mut response = (StatusCode::OK, challenge.to_owned()).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

/// What one notification did, for the counters (counted once its transaction has committed).
#[derive(Debug, Default)]
struct Applied {
    /// Messages moved, by the status they reached.
    receipts: HashMap<&'static str, usize>,
    inbound_forwarded: usize,
    inbound_ignored: usize,
}

/// `POST /v1/hooks/meta/{node}`.
pub async fn notify(
    State(state): State<AppState>,
    Path(node): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let node = meta_node(&state, &node).await?;
    let signature = headers
        .get(SIGNATURE_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !signature_valid(node.webhook_secret.as_bytes(), &body, signature) {
        return Err(ApiError::Unauthorized);
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(e) => repair_lone_surrogates(&body)
            .and_then(|repaired| serde_json::from_slice(&repaired).ok())
            .ok_or_else(|| {
                ApiError::invalid("invalid_payload", format!("invalid webhook body: {e}"))
            })?,
    };
    if payload["object"] != "whatsapp_business_account" {
        return Ok(StatusCode::OK);
    }

    let now = OffsetDateTime::now_utc();
    let mut applied = Applied::default();
    let mut tx = state.db.begin().await?;
    for entry in list(&payload["entry"]) {
        // The app's one callback URL may serve several business accounts. An entry for
        // another account of the same app (the same secret signed this request) is applied
        // to that account's node.
        let Some(target) = node_of_account(&state, &node, text(&entry["id"])) else {
            tracing::debug!(node = %node.name, account = ?entry["id"],
                "webhook for a business account that is no node of this app");
            continue;
        };
        for change in list(&entry["changes"]) {
            if change["field"] != "messages" {
                continue;
            }
            let value = &change["value"];
            let Some(number) = text(&value["metadata"]["phone_number_id"]).filter(usable) else {
                continue;
            };
            // Statuses are about messages sent through this number: found once, and every
            // lookup of a message names it (a number msgproxy never saw sent nothing).
            let statuses = list(&value["statuses"]);
            if !statuses.is_empty()
                && let Some(session) = store::session_id(&mut tx, &target.name, number).await?
            {
                for status in statuses {
                    apply_status(&mut tx, session, status, now, &mut applied).await?;
                }
            }
            for message in list(&value["messages"]) {
                let forwarded = receive(
                    &mut tx,
                    &target.name,
                    number,
                    message,
                    &value["contacts"],
                    now,
                )
                .await?;
                if forwarded {
                    applied.inbound_forwarded += 1;
                } else {
                    applied.inbound_ignored += 1;
                }
            }
        }
    }
    tx.commit().await?;

    for (status, moved) in applied.receipts {
        state
            .metrics
            .add(Counter::Receipts, &[("status", status)], moved as u64);
    }
    for (result, count) in [
        ("forwarded", applied.inbound_forwarded),
        ("ignored", applied.inbound_ignored),
    ] {
        if count > 0 {
            state.metrics.add(
                Counter::InboundMessages,
                &[("result", result)],
                count as u64,
            );
        }
    }
    Ok(StatusCode::OK)
}

/// The items of a JSON array; nothing for anything else.
fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn text(value: &Value) -> Option<&str> {
    value.as_str()
}

/// An id that can be looked up: not empty, and without the NUL PostgreSQL refuses.
fn usable(id: &&str) -> bool {
    !id.is_empty() && !id.contains('\0')
}

/// The node an entry is for: this one, or another business account served by the same app.
fn node_of_account(state: &AppState, node: &Arc<Node>, account: Option<&str>) -> Option<Arc<Node>> {
    let account = account?;
    let is_account = |n: &Node| {
        n.meta()
            .is_some_and(|client| client.account_id() == account)
    };
    if is_account(node) {
        return Some(node.clone());
    }
    state
        .nodes
        .snapshot()
        .values()
        .find(|other| {
            is_account(other)
                && bool::from(
                    other
                        .webhook_secret
                        .as_bytes()
                        .ct_eq(node.webhook_secret.as_bytes()),
                )
        })
        .cloned()
}

/// `meta <code>: <title> (<details>)` of a failed status.
fn failure_text(status: &Value) -> String {
    let error = &status["errors"][0];
    let code = error["code"]
        .as_i64()
        .map(|c| format!(" {c}"))
        .unwrap_or_default();
    let title = text(&error["title"])
        .or(text(&error["message"]))
        .unwrap_or("failed");
    let details = text(&error["error_data"]["details"])
        .filter(|d| !d.is_empty() && *d != title)
        .map(|d| format!(" ({d})"))
        .unwrap_or_default();
    let mut full = format!("meta{code}: {title}{details}").replace('\0', "");
    if full.len() > ERROR_MAX {
        let mut end = ERROR_MAX;
        while !full.is_char_boundary(end) {
            end -= 1;
        }
        full.truncate(end);
        full.push('…');
    }
    full
}

/// Applies one entry of `statuses`: what became of a message msgproxy sent.
async fn apply_status(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    session_id: Uuid,
    status: &Value,
    now: OffsetDateTime,
    applied: &mut Applied,
) -> Result<(), ApiError> {
    let Some(id) = text(&status["id"]).filter(usable) else {
        return Ok(());
    };
    let to: &'static str = match text(&status["status"]) {
        Some("sent") => "sent",
        Some("delivered") => "delivered",
        Some("read") => "read",
        Some("failed") => "failed",
        // `played` (a voice message was listened to) and whatever comes later.
        _ => return Ok(()),
    };
    let error = (to == "failed").then(|| failure_text(status));
    let moved = store::apply_provider_status(
        tx,
        &ProviderStatus {
            session_id,
            provider_message_id: id,
            // What msgproxy sent along with the message, to recognise it by.
            message_id: text(&status["biz_opaque_callback_data"])
                .and_then(|data| Uuid::parse_str(data).ok()),
            status: to,
            error: error.as_deref(),
        },
        now,
    )
    .await?;
    // Tell the tenant, in the transaction that moved the message.
    if let Some(kind) = events::type_for_status(to) {
        for (tenant_id, message_id) in &moved {
            events::message_changed(tx, *tenant_id, *message_id, kind, now).await?;
        }
    }
    *applied.receipts.entry(to).or_default() += moved.len();
    Ok(())
}

/// A message of the Cloud API as the one shape msgproxy passes inbound messages on in, or
/// `None` for what is not passed on: a message without an id, a group's message, and a
/// notice of the system (a user changed number).
pub fn inbound_message(message: &Value, contacts: &Value) -> Option<InboundMessage> {
    let id = text(&message["id"]).filter(|id| !id.trim().is_empty())?;
    if !message["group_id"].is_null() {
        return None;
    }
    let kind = text(&message["type"]).unwrap_or("unknown");
    if kind == "system" {
        return None;
    }
    // The sender: a phone number, or (for a user who goes by a user name) only an id.
    let from = text(&message["from"]).filter(|f| !f.is_empty());
    let user_id = text(&message["from_user_id"]).filter(|f| !f.is_empty());
    // The sender's entry among the contacts; when the notification has one contact only, it
    // is the sender's whether or not its ids are given the same way.
    let contact = list(contacts)
        .iter()
        .find(|c| {
            (from.is_some() && text(&c["wa_id"]) == from)
                || (user_id.is_some() && text(&c["user_id"]) == user_id)
        })
        .or_else(|| match list(contacts) {
            [only] => Some(only),
            _ => None,
        });
    let part = &message[kind];
    let media = matches!(kind, "image" | "video" | "audio" | "document" | "sticker");
    let body = match kind {
        "text" => text(&message["text"]["body"]),
        "button" => text(&message["button"]["text"]),
        "interactive" => text(&message["interactive"]["button_reply"]["title"])
            .or(text(&message["interactive"]["list_reply"]["title"])),
        "reaction" => text(&message["reaction"]["emoji"]),
        "location" => text(&message["location"]["name"]).or(text(&message["location"]["address"])),
        _ if media => text(&part["caption"]),
        _ => None,
    };
    let context = &message["context"];
    // What it answers: the message it quotes, or the message it reacts to.
    let quoted = text(&context["id"]).or(text(&message["reaction"]["message_id"]));
    Some(InboundMessage {
        id: id.to_owned(),
        from: from.or(user_id).map(str::to_owned),
        chat_id: from.or(user_id).map(str::to_owned),
        body: body.map(str::to_owned),
        // One name for a text on every provider.
        content_type: Some(if kind == "text" { "chat" } else { kind }.to_owned()),
        timestamp: text(&message["timestamp"])
            .and_then(|t| t.parse::<f64>().ok())
            .or(message["timestamp"].as_f64()),
        is_group: Some(false),
        kind: Some("individual".to_owned()),
        from_me: Some(false),
        sender_phone: from.and_then(phone::normalize),
        is_forwarded: Some(context["forwarded"] == true || context["frequently_forwarded"] == true),
        contact: contact.map(|c| InboundContact {
            name: None,
            push_name: text(&c["profile"]["name"]).map(str::to_owned),
        }),
        media: media.then(|| InboundMedia {
            mimetype: text(&part["mime_type"]).map(str::to_owned),
            filename: text(&part["filename"]).map(str::to_owned),
            size_bytes: None,
        }),
        quoted_message: quoted.map(|id| InboundQuote {
            id: id.to_owned(),
            body: None,
        }),
    })
}

/// Passes a message that arrived on a number on to the tenant that uses the number, once.
/// Returns whether an event for the tenant was written.
async fn receive(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    node: &str,
    number: &str,
    message: &Value,
    contacts: &Value,
    now: OffsetDateTime,
) -> Result<bool, ApiError> {
    let Some(message) = inbound_message(message, contacts) else {
        return Ok(false);
    };
    // Only a number a tenant uses has somebody to pass the message on to.
    let Some(owner) = store::session_owner(tx, node, number).await? else {
        return Ok(false);
    };
    // Meta delivers again whatever it is not sure was received.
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
    use serde_json::json;

    fn contacts() -> Value {
        json!([{ "profile": { "name": "Sheena Nelson" }, "wa_id": "16505551234" }])
    }

    fn event(message: Value, contacts: &Value) -> Option<Value> {
        let message = inbound_message(&message, contacts)?;
        Some(inbound_event_data(&message, Uuid::nil(), Some("15550783881"))["message"].clone())
    }

    #[test]
    fn a_text_is_passed_on_in_the_same_shape_as_from_a_gateway() {
        let text = json!({
            "from": "16505551234", "id": "wamid.HBgLMTY1MDM4Nzk0MzkVAgASGBQz",
            "timestamp": "1749416383", "type": "text",
            "text": { "body": "Does it come in another color?" }
        });
        assert_eq!(
            event(text, &contacts()).unwrap(),
            json!({
                "id": "wamid.HBgLMTY1MDM4Nzk0MzkVAgASGBQz",
                "from": "16505551234", "chat_id": "16505551234",
                "sender_name": "Sheena Nelson",
                "type": "chat", "text": "Does it come in another color?",
                "sent_at": "2025-06-08T20:59:43Z", "forwarded": false,
                "media": null, "quoted": null,
            })
        );
    }

    #[test]
    fn other_kinds_of_message_keep_what_can_be_told_in_text() {
        let base = |kind: &str, part: Value| {
            let mut m =
                json!({ "from": "16505551234", "id": "wamid.X", "timestamp": "1", "type": kind });
            m[kind] = part;
            m
        };
        let image = event(
            base(
                "image",
                json!({ "id": "m1", "mime_type": "image/jpeg", "sha256": "x", "caption": "Look" }),
            ),
            &contacts(),
        )
        .unwrap();
        assert_eq!(image["type"], "image");
        assert_eq!(image["text"], "Look");
        assert_eq!(
            image["media"],
            json!({ "mimetype": "image/jpeg", "filename": null, "size_bytes": null })
        );
        let document = event(
            base(
                "document",
                json!({ "id": "m2", "mime_type": "application/pdf", "filename": "bill.pdf" }),
            ),
            &contacts(),
        )
        .unwrap();
        assert_eq!(document["media"]["filename"], "bill.pdf");
        assert_eq!(document["text"], Value::Null);

        let mut reply = base("button", json!({ "payload": "YES", "text": "Yes, please" }));
        reply["context"] = json!({ "from": "15550783881", "id": "wamid.ASKED" });
        let reply = event(reply, &contacts()).unwrap();
        assert_eq!(reply["text"], "Yes, please");
        assert_eq!(
            reply["quoted"],
            json!({ "id": "wamid.ASKED", "text": null })
        );

        let chosen = base(
            "interactive",
            json!({ "type": "list_reply", "list_reply": { "id": "7", "title": "Tuesday" } }),
        );
        assert_eq!(event(chosen, &contacts()).unwrap()["text"], "Tuesday");

        let reaction = event(
            base(
                "reaction",
                json!({ "message_id": "wamid.LIKED", "emoji": "👍" }),
            ),
            &contacts(),
        )
        .unwrap();
        assert_eq!(
            (reaction["type"].as_str(), reaction["text"].as_str()),
            (Some("reaction"), Some("👍"))
        );
        assert_eq!(reaction["quoted"]["id"], "wamid.LIKED");

        let mut forwarded = base("text", json!({ "body": "fwd" }));
        forwarded["context"] = json!({ "frequently_forwarded": true });
        assert_eq!(event(forwarded, &contacts()).unwrap()["forwarded"], true);

        // A kind Meta could not deliver in full still tells that something arrived.
        let unsupported = json!({
            "from": "16505551234", "id": "wamid.U", "timestamp": "1", "type": "unsupported",
            "errors": [{ "code": 131051, "title": "Message type unknown" }]
        });
        let unsupported = event(unsupported, &contacts()).unwrap();
        assert_eq!(unsupported["type"], "unsupported");
        assert_eq!(unsupported["text"], Value::Null);
    }

    #[test]
    fn a_user_known_only_by_an_id_is_passed_on_without_a_phone_number() {
        let contacts = json!([{
            "profile": { "name": "Sheena Nelson", "username": "realsheenanelson" },
            "user_id": "US.13491208655302741918"
        }]);
        let message = json!({
            "from_user_id": "US.13491208655302741918", "id": "wamid.B", "timestamp": "1749416383",
            "type": "text", "text": { "body": "Hi" }
        });
        let passed = event(message, &contacts).unwrap();
        assert_eq!(passed["from"], Value::Null, "no phone number is known");
        assert_eq!(passed["chat_id"], "US.13491208655302741918");
        assert_eq!(passed["sender_name"], "Sheena Nelson");
    }

    #[test]
    fn a_name_is_only_given_to_the_sender_it_belongs_to() {
        let message = json!({
            "from": "16505551234", "id": "wamid.X", "timestamp": "1", "type": "text",
            "text": { "body": "x" }
        });
        let name =
            |contacts: Value| event(message.clone(), &contacts).unwrap()["sender_name"].clone();
        let other = json!({ "profile": { "name": "Somebody Else" }, "wa_id": "16505550000" });
        let sender = json!({ "profile": { "name": "Sheena Nelson" }, "wa_id": "16505551234" });
        assert_eq!(name(json!([other, sender])), "Sheena Nelson");
        // One contact is the sender's, however its id is written (Meta may rewrite numbers).
        assert_eq!(name(json!([other])), "Somebody Else");
        // Several, none of them the sender's: nobody's name is better than a wrong one.
        assert_eq!(name(json!([other, other])), Value::Null);
        assert_eq!(name(json!([])), Value::Null);
    }

    #[test]
    fn what_is_not_a_message_from_a_person_to_the_number_is_not_passed_on() {
        let text = |extra: Value| {
            let mut m = json!({
                "from": "16505551234", "id": "wamid.X", "timestamp": "1", "type": "text",
                "text": { "body": "x" }
            });
            m.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            m
        };
        assert!(event(text(json!({})), &contacts()).is_some());
        // A group's message, a notice of the system, a message without an id.
        assert!(event(text(json!({ "group_id": "120363" })), &contacts()).is_none());
        assert!(
            event(
                text(json!({ "type": "system", "system": { "body": "changed number" } })),
                &contacts()
            )
            .is_none()
        );
        assert!(event(text(json!({ "id": "" })), &contacts()).is_none());
        assert!(event(text(json!({ "id": null })), &contacts()).is_none());
        // Fields of unexpected types cost the field, not the message.
        let odd =
            text(json!({ "timestamp": 1_749_416_383, "text": "not an object", "context": 7 }));
        let odd = event(odd, &json!("no contacts")).unwrap();
        assert_eq!(odd["text"], Value::Null);
        assert_eq!(odd["sent_at"], "2025-06-08T20:59:43Z");
        assert_eq!(odd["sender_name"], Value::Null);
    }

    #[test]
    fn a_failure_is_told_with_metas_code_and_reason() {
        let failed = json!({ "errors": [{
            "code": 131047, "title": "Re-engagement message", "message": "Re-engagement message",
            "error_data": { "details": "Message failed to send because more than 24 hours have passed since the customer last replied to this number." },
            "href": "https://developers.facebook.com/docs/whatsapp/cloud-api/support/error-codes/"
        }]});
        assert_eq!(
            failure_text(&failed),
            "meta 131047: Re-engagement message (Message failed to send because more than 24 \
             hours have passed since the customer last replied to this number.)"
        );
        assert_eq!(failure_text(&json!({})), "meta: failed");
        assert_eq!(
            failure_text(
                &json!({ "errors": [{ "code": 131026, "message": "Message undeliverable" }] })
            ),
            "meta 131026: Message undeliverable"
        );
        let long = failure_text(&json!({ "errors": [{ "title": "é".repeat(400) }] }));
        assert!(long.len() <= ERROR_MAX + 3 && long.ends_with('…'));
    }
}
