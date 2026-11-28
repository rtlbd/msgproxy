//! What flows between msgproxy and its nodes beyond sending: inbound messages passed on to
//! tenants, msgproxy's webhook kept registered on node sessions, and metrics.
//! Needs `DATABASE_URL`.

mod common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;
use wiremock::matchers::path_regex;
use wiremock::{Mock, MockServer, ResponseTemplate};

use common::{Harness, deliveries, harness, harness_custom, hook_url, receiver, remote};
use msgproxy::registration;
use msgproxy::state::AppState;
use msgproxy::store;

const TO: &str = "8801712345678";
const PUBLIC_URL: &str = "http://msgproxy.test:8080";

fn sent(id: &str) -> Value {
    json!({ "messageId": format!("true_{TO}@c.us_{id}"), "timestamp": 1_764_280_000 })
}

// ---- inbound messages ------------------------------------------------------------------------

/// A `message.received` webhook as OpenWA sends it for a text from `from` on session `session`.
fn inbound(session: &str, id: &str, from: &str, text: &str) -> Value {
    json!({
        "event": "message.received",
        "timestamp": "2026-11-28T10:00:00.000Z",
        "sessionId": session,
        "idempotencyKey": format!("msg_{session}_{id}_wh1"),
        "deliveryId": "dlv_1",
        "data": {
            "id": id, "from": format!("{from}@c.us"), "to": "8801700000001@c.us",
            "chatId": format!("{from}@c.us"), "body": text, "type": "chat",
            "timestamp": 1_764_324_000, "isGroup": false, "kind": "individual", "fromMe": false,
            "contact": { "pushName": "Karim" }
        }
    })
}

async fn received_events(h: &Harness, key: &str) -> Vec<Value> {
    let (status, body) = h
        .call(
            "GET",
            "/v1/events?type=message.received",
            Some(key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["events"].as_array().unwrap().clone()
}

#[sqlx::test]
async fn an_inbound_message_reaches_the_tenant_that_owns_the_session_once(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1"]).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;

    let message = inbound(
        "s1",
        "false_8801712345678@c.us_AAA",
        TO,
        "Is my order ready?",
    );
    assert_eq!(h.webhook(&message, "msg_s1_AAA_wh1").await, StatusCode::OK);
    assert_eq!(h.deliver().await, 1);

    let got = deliveries(&rx).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].header("x-msgproxy-event-type"), "message.received");
    assert_eq!(
        got[0].body["data"],
        json!({
            "session": { "id": s[0].1, "phone": "8801700000002" },
            "message": {
                "id": "false_8801712345678@c.us_AAA",
                "from": TO,
                "chat_id": format!("{TO}@c.us"),
                "sender_name": "Karim",
                "type": "chat",
                "text": "Is my order ready?",
                "sent_at": "2025-11-28T10:00:00Z",
                "forwarded": false,
                "media": null,
                "quoted": null,
            }
        })
    );

    // The node delivers it again (a retry: the same idempotency key): nothing new.
    assert_eq!(h.webhook(&message, "msg_s1_AAA_wh1").await, StatusCode::OK);
    // A second webhook on the session delivers the same message under its own key: still one.
    assert_eq!(h.webhook(&message, "msg_s1_AAA_wh2").await, StatusCode::OK);
    assert_eq!(h.deliver().await, 0);
    assert_eq!(received_events(&h, &h.key).await.len(), 1);

    // The next message is a new event; it can be listed and replayed like any other.
    let next = inbound("s1", "false_8801712345678@c.us_BBB", TO, "Hello?");
    assert_eq!(h.webhook(&next, "msg_s1_BBB_wh1").await, StatusCode::OK);
    assert_eq!(h.deliver().await, 1);
    let listed = received_events(&h, &h.key).await;
    assert_eq!(listed.len(), 2);
    assert_eq!(
        listed[0]["message_id"],
        Value::Null,
        "not one of the tenant's own messages"
    );
    let (status, _) = h
        .call(
            "POST",
            &format!("/v1/events/{}/replay", listed[0]["id"].as_str().unwrap()),
            Some(&h.key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h.deliver().await, 1);
    assert_eq!(deliveries(&rx).await.len(), 3);

    let forwarded = h.state.metrics.get(
        msgproxy::metrics::Counter::InboundMessages,
        &[("result", "forwarded")],
    );
    assert_eq!(forwarded, 2);
}

/// Posts a signed webhook with exactly this body.
async fn raw_hook(h: &Harness, raw: &str, idempotency_key: &str) -> StatusCode {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/v1/hooks/openwa/{}", common::NODE))
        .header("content-type", "application/json")
        .header(
            "x-openwa-signature",
            common::sign(common::WEBHOOK_SECRET, raw.as_bytes()),
        )
        .header("x-openwa-idempotency-key", idempotency_key)
        .body(Body::from(raw.to_owned()))
        .unwrap();
    h.raw(request).await.0
}

#[sqlx::test]
async fn text_that_the_database_or_the_parser_cannot_take_never_loses_a_message(db: PgPool) {
    // The node tries a webhook three times and then drops it for good: an inbound message
    // msgproxy answers with an error every time is a lost message.
    let h = harness(db).await;
    h.ready_sessions(&["s1"]).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    let text_of = |events: &[Value], id: &str| {
        events
            .iter()
            .find(|message| message["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("no event for {id}"))
    };

    // A NUL character, which PostgreSQL stores neither as text nor in JSON.
    let mut nul = inbound("s1", "NUL", TO, "before\u{0}after");
    nul["data"]["contact"]["pushName"] = json!("Ka\u{0}rim");
    assert_eq!(h.webhook(&nul, "k-nul").await, StatusCode::OK);

    // Text cut in the middle of an emoji, as JavaScript writes it: half a surrogate pair.
    let cut = inbound("s1", "CUT", TO, "PLACEHOLDER")
        .to_string()
        .replace("PLACEHOLDER", r"Hi \ud83d");
    assert_eq!(raw_hook(&h, &cut, "k-cut").await, StatusCode::OK);

    // Fields of types msgproxy does not expect (a plugin on the node may rewrite them).
    let mut odd = inbound("s1", "ODD", TO, "still text");
    odd["data"]["timestamp"] = json!("soon");
    odd["data"]["contact"] = json!("Karim");
    odd["data"]["media"] = json!(false);
    assert_eq!(h.webhook(&odd, "k-odd").await, StatusCode::OK);

    // An id and an idempotency key far longer than an index entry may be (and not so regular
    // that PostgreSQL could squeeze them into one).
    let noise = |n: usize| -> String {
        (0..n)
            .map(|_| Uuid::new_v4().simple().to_string())
            .collect()
    };
    let long_id = noise(400);
    let long = inbound("s1", &long_id, TO, "long id");
    let long_key = noise(400);
    assert_eq!(h.webhook(&long, &long_key).await, StatusCode::OK);
    // Its repeats are still recognised: by the key, and by the id under another key.
    assert_eq!(h.webhook(&long, &long_key).await, StatusCode::OK);
    assert_eq!(h.webhook(&long, "another-key").await, StatusCode::OK);
    // A different long id that only differs at its end is a different message.
    let other_id = format!("{long_id}M");
    let other = inbound("s1", &other_id, TO, "another long id");
    assert_eq!(h.webhook(&other, "k-other").await, StatusCode::OK);

    assert_eq!(
        received_events(&h, &h.key).await.len(),
        5,
        "every message once"
    );
    assert_eq!(h.deliver().await, 5);
    let events: Vec<Value> = deliveries(&rx)
        .await
        .iter()
        .map(|d| d.body["data"]["message"].clone())
        .collect();
    let nul = text_of(&events, "NUL");
    assert_eq!(nul["text"], "beforeafter");
    assert_eq!(nul["sender_name"], "Karim");
    assert_eq!(text_of(&events, "CUT")["text"], "Hi \u{fffd}");
    let odd = text_of(&events, "ODD");
    assert_eq!(odd["text"], "still text");
    assert_eq!(odd["sent_at"], Value::Null);
    assert_eq!(odd["sender_name"], Value::Null);
    assert_eq!(odd["media"], Value::Null);
    assert_eq!(text_of(&events, &long_id)["text"], "long id");
    assert_eq!(text_of(&events, &other_id)["text"], "another long id");

    // Names with a NUL match nothing msgproxy knows; such a webhook is taken and ignored
    // rather than refused again and again.
    let status =
        json!({ "event": "session.status", "sessionId": "s1", "data": { "status": "re\u{0}ady" } });
    assert_eq!(h.webhook(&status, "k-status").await, StatusCode::OK);
    let receipt = json!({ "event": "message.ack", "sessionId": "s1", "data": { "messageId": "x\u{0}", "status": "read" } });
    assert_eq!(h.webhook(&receipt, "k-receipt").await, StatusCode::OK);
    let stray = json!({ "event": "message.received", "sessionId": "s\u{0}1", "data": {} });
    assert_eq!(h.webhook(&stray, "k-stray").await, StatusCode::OK);
    assert_eq!(received_events(&h, &h.key).await.len(), 5);

    // A body that is not JSON is still refused.
    assert_eq!(
        raw_hook(&h, r#"{"event": "message.received", "#, "k-broken").await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[sqlx::test]
async fn messages_that_are_not_the_tenants_to_receive_are_not_passed_on(db: PgPool) {
    let h = harness(db).await;
    h.node_lists(vec![
        remote("s1", "ready", true),
        remote("free", "ready", true),
    ])
    .await;
    h.poll().await;
    h.assign("s1", "default").await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;

    let with = |key: &str, value: Value| {
        let mut m = inbound("s1", &format!("id-{key}"), TO, "x");
        m["data"][key] = value;
        m
    };
    let not_passed_on = [
        with("fromMe", json!(true)),   // sent by the account itself
        with("kind", json!("group")),  // a group
        with("kind", json!("status")), // a status post
        with("kind", json!("broadcast")),
        with("id", json!("")), // nothing to tell it from its repeats
        inbound("free", "id-free", TO, "x"), // a session no tenant uses
        inbound("nowhere", "id-none", TO, "x"), // a session msgproxy does not know
        json!({ "event": "message.received", "sessionId": "s1", "data": "not an object" }),
        json!({ "event": "message.received", "data": {} }),
    ];
    for (i, message) in not_passed_on.iter().enumerate() {
        assert_eq!(
            h.webhook(message, &format!("k{i}")).await,
            StatusCode::OK,
            "acknowledged all the same: {message}"
        );
    }
    assert_eq!(h.count("SELECT count(*) FROM tenant_events").await, 0);
    assert_eq!(h.count("SELECT count(*) FROM inbound_seen").await, 0);

    // A forged delivery is refused before anything is read.
    let raw = inbound("s1", "forged", TO, "x").to_string();
    let forged = Request::builder()
        .method("POST")
        .uri(format!("/v1/hooks/openwa/{}", common::NODE))
        .header(
            "x-openwa-signature",
            common::sign("not-the-node-secret", raw.as_bytes()),
        )
        .body(Body::from(raw))
        .unwrap();
    assert_eq!(h.raw(forged).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(h.count("SELECT count(*) FROM tenant_events").await, 0);

    // A tenant that only wants failures does not get inbound messages either...
    h.call(
        "PUT",
        "/v1/webhook",
        Some(&h.key),
        &[],
        Some(json!({ "url": hook_url(&rx), "events": ["message.failed"] })),
    )
    .await;
    h.webhook(&inbound("s1", "unwanted", TO, "x"), "u1").await;
    assert_eq!(h.count("SELECT count(*) FROM tenant_events").await, 0);
    // ...and one that asks for them does.
    h.call(
        "PUT",
        "/v1/webhook",
        Some(&h.key),
        &[],
        Some(json!({ "url": hook_url(&rx), "events": ["message.received"] })),
    )
    .await;
    h.webhook(&inbound("s1", "wanted", TO, "x"), "w1").await;
    assert_eq!(h.count("SELECT count(*) FROM tenant_events").await, 1);
    assert_eq!(
        h.state.metrics.get(
            msgproxy::metrics::Counter::InboundMessages,
            &[("result", "ignored")]
        ),
        10,
        "everything acknowledged but not passed on"
    );
}

#[sqlx::test]
async fn an_inbound_message_goes_only_to_the_tenant_whose_number_received_it(db: PgPool) {
    let h = harness(db).await;
    let (other, other_key) = h.tenant("other").await;
    h.node_lists(vec![
        remote("mine", "ready", true),
        remote("theirs", "ready", true),
    ])
    .await;
    h.poll().await;
    h.assign("mine", "default").await;
    store::assign_session(
        &h.state.db,
        common::NODE,
        "theirs",
        other,
        "default",
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    let (rx, other_rx) = (receiver(200).await, receiver(200).await);
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    h.set_webhook(&other_key, &hook_url(&other_rx)).await;

    // The same sender writes to both numbers, with the same message id on each.
    h.webhook(&inbound("mine", "SAME-ID", TO, "for the first"), "a")
        .await;
    h.webhook(&inbound("theirs", "SAME-ID", TO, "for the second"), "b")
        .await;
    assert_eq!(h.deliver().await, 2);
    let mine = deliveries(&rx).await;
    let theirs = deliveries(&other_rx).await;
    assert_eq!((mine.len(), theirs.len()), (1, 1));
    assert_eq!(mine[0].body["data"]["message"]["text"], "for the first");
    assert_eq!(theirs[0].body["data"]["message"]["text"], "for the second");
    assert_eq!(received_events(&h, &h.key).await.len(), 1);
    assert_eq!(received_events(&h, &other_key).await.len(), 1);

    // After a session is unassigned its messages are nobody's.
    let mut tx = h.state.db.begin().await.unwrap();
    store::unassign_session(&mut tx, common::NODE, "mine", OffsetDateTime::now_utc())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    h.webhook(&inbound("mine", "LATER", TO, "too late"), "c")
        .await;
    assert_eq!(received_events(&h, &h.key).await.len(), 1);
}

#[sqlx::test]
async fn a_node_may_send_more_than_a_client_may(db: PgPool) {
    let h = harness(db).await;
    h.ready_sessions(&["s1"]).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;

    // A long inbound text (200 KiB) is far over the 64 KiB a client request may have...
    let long = "x".repeat(200 * 1024);
    assert_eq!(
        h.webhook(&inbound("s1", "LONG", TO, &long), "long").await,
        StatusCode::OK
    );
    assert_eq!(h.deliver().await, 1);
    assert_eq!(
        deliveries(&rx).await[0].body["data"]["message"]["text"]
            .as_str()
            .unwrap()
            .len(),
        long.len()
    );
    // ...and a client still may not send that much.
    let (status, _) = h.send(json!({ "to": TO, "text": long })).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    // The node's limit is a megabyte.
    let huge = "y".repeat(1100 * 1024);
    assert_eq!(
        h.webhook(&inbound("s1", "HUGE", TO, &huge), "huge").await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(h.count("SELECT count(*) FROM tenant_events").await, 1);
}

// ---- msgproxy's webhook on node sessions -----------------------------------------------------

/// A node's webhook API with a memory, behaving as OpenWA's does: every POST adds a webhook
/// (no de-duplication), and the secret is taken but never shown.
#[derive(Clone, Default)]
struct FakeHooks {
    inner: Arc<Mutex<FakeState>>,
}

#[derive(Default)]
struct FakeState {
    /// Session → its webhooks, as stored (with the secret).
    hooks: BTreeMap<String, Vec<Value>>,
    next_id: u32,
    /// `METHOD path` of every call, in order.
    calls: Vec<String>,
    /// Answer every write with this status instead.
    refuse_writes: Option<u16>,
}

impl wiremock::Respond for FakeHooks {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let mut state = self.inner.lock().unwrap();
        let path = request.url.path().to_owned();
        let method = request.method.as_str().to_owned();
        state.calls.push(format!("{method} {path}"));
        if request
            .headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            != Some(common::NODE_KEY)
        {
            return ResponseTemplate::new(401);
        }
        let parts: Vec<&str> = path
            .trim_start_matches("/api/sessions/")
            .split('/')
            .collect();
        let session = parts[0].to_owned();
        let webhook = parts.get(2).map(|id| (*id).to_owned());
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        if method != "GET"
            && let Some(status) = state.refuse_writes
        {
            return ResponseTemplate::new(status)
                .set_body_json(json!({ "message": "Destination address is not allowed" }));
        }
        let shown = |hook: &Value| {
            let mut hook = hook.clone();
            hook.as_object_mut().unwrap().remove("secret");
            hook
        };
        match (method.as_str(), webhook) {
            ("GET", None) => {
                let list: Vec<Value> = state
                    .hooks
                    .get(&session)
                    .map(|hooks| hooks.iter().rev().map(shown).collect())
                    .unwrap_or_default();
                ResponseTemplate::new(200).set_body_json(list)
            }
            ("POST", None) => {
                state.next_id += 1;
                let mut hook = body;
                hook["id"] = json!(format!("wh-{}", state.next_id));
                hook["sessionId"] = json!(session);
                hook["active"] = json!(true);
                let answer = shown(&hook);
                state.hooks.entry(session).or_default().push(hook);
                ResponseTemplate::new(201).set_body_json(answer)
            }
            ("PUT", Some(id)) => {
                let Some(hook) = state
                    .hooks
                    .get_mut(&session)
                    .and_then(|hooks| hooks.iter_mut().find(|h| h["id"] == id.as_str()))
                else {
                    return ResponseTemplate::new(404);
                };
                for (key, value) in body.as_object().unwrap() {
                    hook[key] = value.clone();
                }
                ResponseTemplate::new(200).set_body_json(shown(hook))
            }
            ("DELETE", Some(id)) => {
                let hooks = state.hooks.entry(session).or_default();
                let before = hooks.len();
                hooks.retain(|h| h["id"] != id.as_str());
                ResponseTemplate::new(if hooks.len() < before { 204 } else { 404 })
            }
            _ => ResponseTemplate::new(405),
        }
    }
}

impl FakeHooks {
    async fn mount(&self, server: &MockServer) {
        Mock::given(path_regex(r"^/api/sessions/[^/]+/webhooks(/[^/]+)?$"))
            .respond_with(self.clone())
            .mount(server)
            .await;
    }

    /// The webhooks of a session, as the node stores them.
    fn of(&self, session: &str) -> Vec<Value> {
        self.inner
            .lock()
            .unwrap()
            .hooks
            .get(session)
            .cloned()
            .unwrap_or_default()
    }

    /// The calls made since the last time this was asked, without the GETs when `writes_only`.
    fn take_calls(&self, writes_only: bool) -> Vec<String> {
        let calls = std::mem::take(&mut self.inner.lock().unwrap().calls);
        calls
            .into_iter()
            .filter(|c| !writes_only || !c.starts_with("GET"))
            .collect()
    }

    fn add(&self, session: &str, hook: Value) {
        let mut state = self.inner.lock().unwrap();
        state.next_id += 1;
        let mut hook = hook;
        hook["id"] = json!(format!("wh-{}", state.next_id));
        state
            .hooks
            .entry(session.to_owned())
            .or_default()
            .push(hook);
    }

    fn refuse_writes(&self, status: Option<u16>) {
        self.inner.lock().unwrap().refuse_writes = status;
    }
}

fn hook_target() -> String {
    format!("{PUBLIC_URL}/v1/hooks/openwa/{}", common::NODE)
}

/// A harness that registers its webhook on node sessions, with a node that remembers them.
async fn registering(db: PgPool, sessions: &[&str]) -> (Harness, FakeHooks) {
    let h = harness_custom(db, "", &[], |c| {
        c.public_url = Some(PUBLIC_URL.to_owned());
    })
    .await;
    let fake = FakeHooks::default();
    // Listing sessions resets the mock node, so the fake API is mounted after it.
    h.node_lists(
        sessions
            .iter()
            .map(|id| remote(id, "ready", true))
            .collect(),
    )
    .await;
    fake.mount(&h.node).await;
    (h, fake)
}

/// Makes every registration due for its periodic check.
async fn recheck_due(h: &Harness) {
    sqlx::query(
        "UPDATE sessions SET hook_checked_at = hook_checked_at - interval '2 hours', \
                             hook_next_at = NULL",
    )
    .execute(&h.state.db)
    .await
    .unwrap();
}

#[sqlx::test]
async fn msgproxys_webhook_is_registered_on_the_sessions_tenants_use(db: PgPool) {
    let (h, fake) = registering(db, &["s1", "s2", "unused"]).await;
    // The first poll learns the sessions; they are assigned; the next poll registers.
    assert_eq!(h.poll().await.registration.created, 0);
    let s1 = h.assign("s1", "default").await;
    h.assign("s2", "vip").await;
    let report = h.poll().await;
    assert_eq!(
        (report.registration.created, report.registration.failed),
        (2, 0)
    );

    for session in ["s1", "s2"] {
        let hooks = fake.of(session);
        assert_eq!(hooks.len(), 1, "{session}");
        assert_eq!(hooks[0]["url"], hook_target());
        assert_eq!(
            hooks[0]["secret"],
            common::WEBHOOK_SECRET,
            "the node's own secret"
        );
        assert_eq!(hooks[0]["retryCount"], 3);
        assert_eq!(
            hooks[0]["events"],
            json!([
                "message.ack",
                "message.failed",
                "message.received",
                "session.disconnected",
                "session.status"
            ])
        );
    }
    assert!(
        fake.of("unused").is_empty(),
        "a session nobody uses gets no webhook"
    );

    // It is visible to the tenant, and on record.
    let listed = h.get("/v1/sessions").await;
    assert!(
        listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["webhook_registered"] == true),
        "{listed}"
    );
    let log: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT action, detail->>'result' FROM audit_log WHERE action LIKE 'session.webhook%' \
         ORDER BY id",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert_eq!(log.len(), 2);
    assert!(
        log.iter()
            .all(|(action, result)| action == "session.webhook_registered"
                && result.as_deref() == Some("created"))
    );

    // Nothing is asked of the node again until the periodic check is due.
    fake.take_calls(false);
    for _ in 0..3 {
        let r = h.poll().await.registration;
        assert_eq!((r.created, r.updated, r.unchanged, r.failed), (0, 0, 0, 0));
    }
    assert!(fake.take_calls(false).is_empty());

    // The periodic check finds everything in order: it reads, and writes nothing.
    recheck_due(&h).await;
    let r = h.poll().await.registration;
    assert_eq!((r.unchanged, r.created, r.updated), (2, 0, 0));
    assert!(
        fake.take_calls(true).is_empty(),
        "no write when nothing changed"
    );
    assert_eq!(fake.of("s1").len(), 1);

    // The registered webhook works end to end: what the node sends to that URL, signed with
    // that secret, is what msgproxy's receiver accepts.
    let hook = &fake.of("s1")[0];
    assert!(
        hook["url"]
            .as_str()
            .unwrap()
            .ends_with("/v1/hooks/openwa/node-1")
    );
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    assert_eq!(
        h.webhook(&inbound("s1", "X1", TO, "hi"), "x1").await,
        StatusCode::OK
    );
    assert_eq!(h.deliver().await, 1);
    assert_eq!(
        deliveries(&rx).await[0].body["data"]["session"]["id"],
        s1.to_string()
    );
}

#[sqlx::test]
async fn a_registration_that_went_wrong_on_the_node_is_put_right(db: PgPool) {
    let (h, fake) = registering(db, &["s1"]).await;
    h.poll().await;
    h.assign("s1", "default").await;
    h.poll().await;
    let id = fake.of("s1")[0]["id"].clone();

    // Somebody narrowed its events and switched it off.
    {
        let mut state = fake.inner.lock().unwrap();
        let hook = &mut state.hooks.get_mut("s1").unwrap()[0];
        hook["events"] = json!(["message.ack"]);
        hook["active"] = json!(false);
        hook["secret"] = json!("somebody-elses-secret");
    }
    recheck_due(&h).await;
    assert_eq!(h.poll().await.registration.updated, 1);
    let hook = &fake.of("s1")[0];
    assert_eq!(hook["id"], id, "the same webhook, repaired");
    assert_eq!(hook["active"], true);
    assert_eq!(hook["events"].as_array().unwrap().len(), 5);
    assert_eq!(hook["secret"], common::WEBHOOK_SECRET);

    // Somebody registered msgproxy's URL a second and third time: the duplicates would deliver
    // every event again, so they go. Other people's webhooks on the session stay.
    fake.add(
        "s1",
        json!({ "url": hook_target(), "events": ["*"], "active": true }),
    );
    fake.add(
        "s1",
        json!({ "url": hook_target(), "events": ["message.ack"], "active": true }),
    );
    fake.add("s1", json!({ "url": "https://crm.example.com/hook", "events": ["message.received"], "active": true }));
    recheck_due(&h).await;
    h.poll().await;
    let hooks = fake.of("s1");
    let ours: Vec<&Value> = hooks.iter().filter(|w| w["url"] == hook_target()).collect();
    assert_eq!(ours.len(), 1);
    assert_eq!(
        ours[0]["id"], id,
        "the one msgproxy registered is the one kept"
    );
    assert!(
        hooks
            .iter()
            .any(|w| w["url"] == "https://crm.example.com/hook")
    );

    // Somebody deleted it: it is registered again.
    fake.inner
        .lock()
        .unwrap()
        .hooks
        .get_mut("s1")
        .unwrap()
        .retain(|w| w["url"] != hook_target());
    recheck_due(&h).await;
    assert_eq!(h.poll().await.registration.created, 1);
    assert_eq!(
        fake.of("s1")
            .iter()
            .filter(|w| w["url"] == hook_target())
            .count(),
        1
    );
}

#[sqlx::test]
async fn a_webhook_registered_by_hand_is_adopted_not_doubled(db: PgPool) {
    let (h, fake) = registering(db, &["s1"]).await;
    // As the documentation used to tell operators to do, before msgproxy did it itself.
    fake.add(
        "s1",
        json!({ "url": hook_target(), "secret": "typed-by-hand-and-maybe-wrong",
                "events": ["message.ack", "message.failed", "session.status", "session.disconnected"],
                "active": true }),
    );
    h.poll().await;
    h.assign("s1", "default").await;
    let r = h.poll().await.registration;
    assert_eq!((r.created, r.updated), (0, 1));
    let hooks = fake.of("s1");
    assert_eq!(hooks.len(), 1, "adopted, not doubled");
    // msgproxy cannot read the secret the node has, so it sets its own; and it adds the events
    // the hand-made one lacked.
    assert_eq!(hooks[0]["secret"], common::WEBHOOK_SECRET);
    assert!(
        hooks[0]["events"]
            .as_array()
            .unwrap()
            .contains(&json!("message.received"))
    );
}

#[sqlx::test]
async fn a_changed_configuration_moves_the_webhook_instead_of_adding_one(db: PgPool) {
    let (h, fake) = registering(db.clone(), &["s1"]).await;
    h.poll().await;
    h.assign("s1", "default").await;
    h.poll().await;
    let id = fake.of("s1")[0]["id"].clone();

    // msgproxy gets a new address and a new secret for this node.
    let mut config = (*h.state.config).clone();
    config.public_url = Some("https://new.msgproxy.example".to_owned());
    config.nodes[0].webhook_secret = "a-new-secret-0123456789".to_owned();
    let moved = AppState::new(db, config).unwrap();
    let report = msgproxy::poller::poll_once(&moved, OffsetDateTime::now_utc()).await;
    assert_eq!(
        (report.registration.updated, report.registration.created),
        (1, 0)
    );
    let hooks = fake.of("s1");
    assert_eq!(hooks.len(), 1, "no webhook left behind at the old address");
    assert_eq!(hooks[0]["id"], id);
    assert_eq!(
        hooks[0]["url"],
        "https://new.msgproxy.example/v1/hooks/openwa/node-1"
    );
    assert_eq!(hooks[0]["secret"], "a-new-secret-0123456789");
}

#[sqlx::test]
async fn a_refused_registration_is_reported_and_tried_again_later(db: PgPool) {
    let (h, fake) = registering(db, &["s1"]).await;
    h.poll().await;
    let s1 = h.assign("s1", "default").await;
    // The node refuses msgproxy's address (OpenWA's own SSRF guard does that for private ones).
    fake.refuse_writes(Some(400));
    let r = h.poll().await.registration;
    assert_eq!((r.created, r.failed), (0, 1));
    assert!(fake.of("s1").is_empty());
    let (error, registered): (Option<String>, bool) = sqlx::query_as(
        "SELECT hook_error, hook_checked_at IS NOT NULL FROM sessions WHERE id = $1",
    )
    .bind(s1)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert!(
        error.unwrap().contains("HTTP 400"),
        "the operator can see why"
    );
    assert!(!registered);
    assert_eq!(
        h.get("/v1/sessions").await["sessions"][0]["webhook_registered"],
        false
    );

    // Not on every poll: after the retry delay.
    fake.take_calls(false);
    for _ in 0..3 {
        assert_eq!(h.poll().await.registration.failed, 0);
    }
    assert!(fake.take_calls(false).is_empty());

    // The operator allows the address; the retry succeeds and clears the error.
    fake.refuse_writes(None);
    sqlx::query("UPDATE sessions SET hook_next_at = now() - interval '1 second'")
        .execute(&h.state.db)
        .await
        .unwrap();
    assert_eq!(h.poll().await.registration.created, 1);
    assert_eq!(
        h.get("/v1/sessions").await["sessions"][0]["webhook_registered"],
        true
    );
    assert_eq!(
        h.count("SELECT count(*) FROM sessions WHERE hook_error IS NOT NULL")
            .await,
        0
    );
}

#[sqlx::test]
async fn an_unassigned_session_loses_msgproxys_webhook_and_only_that(db: PgPool) {
    let (h, fake) = registering(db, &["s1"]).await;
    h.poll().await;
    h.assign("s1", "default").await;
    h.poll().await;
    fake.add(
        "s1",
        json!({ "url": "https://crm.example.com/hook", "events": ["*"], "active": true }),
    );
    assert_eq!(fake.of("s1").len(), 2);

    let mut tx = h.state.db.begin().await.unwrap();
    store::unassign_session(&mut tx, common::NODE, "s1", OffsetDateTime::now_utc())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(h.poll().await.registration.removed, 1);
    let left = fake.of("s1");
    assert_eq!(left.len(), 1);
    assert_eq!(left[0]["url"], "https://crm.example.com/hook");
    assert_eq!(
        h.count("SELECT count(*) FROM sessions WHERE hook_id IS NOT NULL OR hook_fingerprint IS NOT NULL").await,
        0
    );
    // Nothing more to do on later polls.
    fake.take_calls(false);
    assert_eq!(h.poll().await.registration.removed, 0);
    assert!(fake.take_calls(false).is_empty());

    // Assigned again, it is registered again.
    h.assign("s1", "default").await;
    assert_eq!(h.poll().await.registration.created, 1);
    assert_eq!(fake.of("s1").len(), 2);
}

#[sqlx::test]
async fn registration_is_paced_and_two_instances_do_not_double_it(db: PgPool) {
    let ids = ["a", "b", "c", "d", "e", "f", "g"];
    let (h, fake) = registering(db.clone(), &ids).await;
    h.poll().await;
    for id in ids {
        h.assign(id, "default").await;
    }
    // Five sessions per node per poll by default.
    assert_eq!(h.poll().await.registration.created, 5);

    // A second msgproxy instance polls at the same moment as the first.
    let second = AppState::new(db, (*h.state.config).clone()).unwrap();
    let now = OffsetDateTime::now_utc();
    let (a, b) = tokio::join!(
        msgproxy::poller::poll_once(&h.state, now),
        msgproxy::poller::poll_once(&second, now)
    );
    assert_eq!(a.registration.created + b.registration.created, 2);
    for id in ids {
        assert_eq!(fake.of(id).len(), 1, "{id}: exactly one webhook");
    }
}

#[sqlx::test]
async fn a_session_being_registered_is_not_taken_by_a_second_instance(db: PgPool) {
    // OpenWA keeps every webhook it is asked to create, so two instances registering one
    // session at the same moment would leave two. The claim is what prevents it: whoever takes
    // a session holds it for the retry delay, whether or not the node has answered yet.
    let (h, _fake) = registering(db, &["s1", "s2"]).await;
    h.poll().await;
    for id in ["s1", "s2"] {
        h.assign(id, "default").await;
    }
    let now = OffsetDateTime::now_utc();
    let claim = |at: OffsetDateTime| {
        let db = h.state.db.clone();
        async move {
            store::claim_hook_syncs(
                &db,
                common::NODE,
                at,
                "fingerprint",
                at - time::Duration::hours(1),
                at + time::Duration::minutes(5),
                10,
            )
            .await
            .unwrap()
            .len()
        }
    };
    assert_eq!(claim(now).await, 2, "the first instance takes both");
    assert_eq!(claim(now).await, 0, "the second finds nothing to do");
    assert_eq!(claim(now + time::Duration::minutes(4)).await, 0);
    // Had the first instance died, they are due again after the delay.
    assert_eq!(claim(now + time::Duration::minutes(6)).await, 2);
}

/// `server` lists `sessions`, answering after `delay`.
async fn lists_slowly(server: &MockServer, sessions: Vec<Value>, delay: std::time::Duration) {
    server.reset().await;
    Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/api/sessions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(Value::Array(sessions))
                .set_delay(delay),
        )
        .mount(server)
        .await;
}

#[sqlx::test]
async fn nodes_are_polled_side_by_side_and_a_hanging_node_holds_up_nobody(db: PgPool) {
    let second = MockServer::start().await;
    // A poll every second: what follows a poll on a node gets one second of each.
    let h = harness_custom(
        db,
        "[health]\npoll_interval_secs = 1\nstale_after_secs = 30\n",
        &[("node-2", second.uri())],
        |c| c.public_url = Some(PUBLIC_URL.to_owned()),
    )
    .await;
    let secs = std::time::Duration::from_secs;

    // Both nodes take two seconds to list their sessions. One after the other that is four.
    lists_slowly(&h.node, vec![remote("near", "ready", true)], secs(2)).await;
    lists_slowly(&second, vec![remote("far", "ready", true)], secs(2)).await;
    let started = std::time::Instant::now();
    assert_eq!(h.poll().await.nodes_ok, 2);
    let took = started.elapsed();
    assert!(
        took < secs(3) + secs(1) / 2,
        "polled side by side: {took:?}"
    );

    // Now both answer at once, and each has a session a tenant uses. The first node lists its
    // sessions but hangs on everything else (its webhook API takes four seconds).
    let now = OffsetDateTime::now_utc();
    h.assign("near", "default").await;
    store::assign_session(&h.state.db, "node-2", "far", h.tenant_id, "default", now)
        .await
        .unwrap();
    h.node_lists(vec![remote("near", "ready", true)]).await;
    Mock::given(path_regex(r"^/api/sessions/[^/]+/webhooks(/[^/]+)?$"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([]))
                .set_delay(secs(4)),
        )
        .mount(&h.node)
        .await;
    common::lists(&second, vec![remote("far", "ready", true)]).await;
    let far = FakeHooks::default();
    far.mount(&second).await;

    let started = std::time::Instant::now();
    let report = h.poll().await;
    let took = started.elapsed();
    assert!(
        took < secs(3),
        "the hanging node was not waited for: {took:?}"
    );
    assert_eq!(report.nodes_ok, 2, "both were polled: {report:?}");
    assert_eq!(report.upkeep_cut_short, 1, "{report:?}");
    assert_eq!(far.of("far").len(), 1, "the other node was served in full");
    let seen: Vec<(String, bool)> =
        sqlx::query_as("SELECT remote_id, last_seen_at >= $1 FROM sessions ORDER BY remote_id")
            .bind(now)
            .fetch_all(&h.state.db)
            .await
            .unwrap();
    assert_eq!(
        seen,
        [("far".to_owned(), true), ("near".to_owned(), true)],
        "and both nodes' sessions were seen"
    );

    // Nothing is lost on the node that hung: once it answers, its session is registered.
    let near = FakeHooks::default();
    h.node_lists(vec![remote("near", "ready", true)]).await;
    near.mount(&h.node).await;
    recheck_due(&h).await;
    let report = h.poll().await;
    assert_eq!(report.registration.created, 1, "{report:?}");
    assert_eq!(report.upkeep_cut_short, 0);
    assert_eq!(near.of("near").len(), 1);
}

#[sqlx::test]
async fn without_a_public_url_msgproxy_registers_nothing(db: PgPool) {
    let h = harness(db).await;
    let fake = FakeHooks::default();
    h.node_lists(vec![remote("s1", "ready", true)]).await;
    fake.mount(&h.node).await;
    h.poll().await;
    h.assign("s1", "default").await;
    for _ in 0..3 {
        let r = h.poll().await.registration;
        assert_eq!(r, registration::RegistrationReport::default());
    }
    assert!(fake.take_calls(false).is_empty());
    assert_eq!(
        h.get("/v1/sessions").await["sessions"][0]["webhook_registered"],
        false
    );
}

// ---- metrics ---------------------------------------------------------------------------------

const SCRAPE_TOKEN: &str = "scrape-token-0123456789";

async fn scrape(h: &Harness, token: Option<&str>) -> (StatusCode, String, String) {
    let mut req = Request::builder().method("GET").uri("/metrics");
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let (status, headers, body) = h.raw_full(req.body(Body::empty()).unwrap()).await;
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let text = match body {
        Value::String(text) => text,
        other => other.to_string(),
    };
    (status, content_type, text)
}

/// The value of one series in an exposition.
fn series(text: &str, name_and_labels: &str) -> Option<f64> {
    text.lines()
        .find_map(|line| line.strip_prefix(name_and_labels)?.strip_prefix(' '))
        .map(|value| value.parse().unwrap())
}

#[sqlx::test]
async fn metrics_exist_only_with_a_token_and_only_for_its_bearer(db: PgPool) {
    // Not configured: the route is not there at all.
    let off = harness(db.clone()).await;
    let (status, _, body) = scrape(&off, Some(SCRAPE_TOKEN)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let mut config = (*off.state.config).clone();
    config.metrics.token = Some(SCRAPE_TOKEN.to_owned());
    let state = AppState::new(db, config).unwrap();
    let on = Harness {
        app: msgproxy::api::router(state.clone()),
        state,
        node: MockServer::start().await,
        tenant_id: off.tenant_id,
        key: off.key.clone(),
    };
    for wrong in [
        None,
        Some("wrong-token-0123456789"),
        Some(""),
        Some(on.key.as_str()),
    ] {
        let (status, _, body) = scrape(&on, wrong).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{wrong:?}");
        assert!(
            !body.contains("msgproxy_"),
            "nothing leaks without the token"
        );
    }
    let (status, content_type, body) = scrape(&on, Some(SCRAPE_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "text/plain; version=0.0.4; charset=utf-8");
    assert_eq!(series(&body, "msgproxy_database_up"), Some(1.0));
    assert!(body.contains(&format!(
        "msgproxy_build_info{{version=\"{}\"}} 1",
        env!("CARGO_PKG_VERSION")
    )));
    // Scraping is not a tenant request: it is neither rate limited nor counted as one.
    assert_eq!(
        series(
            &body,
            "msgproxy_api_refusals_total{reason=\"rate_limited\"}"
        ),
        None
    );
}

#[sqlx::test]
async fn metrics_follow_what_the_service_does(db: PgPool) {
    let h = harness_custom(db, "", &[], |c| {
        c.metrics.token = Some(SCRAPE_TOKEN.to_owned());
    })
    .await;
    h.set_plan(
        h.tenant_id,
        msgproxy::store::PlanRow {
            messages_per_day: Some(3),
            ..common::plan("three")
        },
    )
    .await;
    h.node_lists(vec![
        remote("good", "ready", true),
        remote("down", "disconnected", false),
        remote("unused", "ready", true),
    ])
    .await;
    h.poll().await;
    h.assign("good", "default").await;
    h.assign("down", "default").await;
    h.node_send_answers("good", 201, sent("A"), Some(1)).await;
    h.node_send_answers("good", 422, json!({ "message": "refused" }), None)
        .await;
    h.node_session_answers("good", remote("good", "ready", true))
        .await;

    // One sent, one refused by the gateway, one left waiting, one over quota.
    for text in ["one", "two"] {
        let (status, _) = h.send(json!({ "to": TO, "text": text })).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        h.dispatch().await;
    }
    let (status, _) = h
        .send(json!({ "to": TO, "text": "three", "pool": "nowhere" }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    h.dispatch().await;
    let (status, _) = h.send(json!({ "to": TO, "text": "four" })).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

    let (status, _, text) = scrape(&h, Some(SCRAPE_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    let value = |name: &str| series(&text, name).unwrap_or_else(|| panic!("no {name} in\n{text}"));

    assert_eq!(value("msgproxy_messages_accepted_total"), 3.0);
    assert_eq!(
        value("msgproxy_api_refusals_total{reason=\"quota_exceeded\"}"),
        1.0
    );
    assert_eq!(
        value("msgproxy_send_attempts_total{node=\"node-1\",outcome=\"sent\"}"),
        1.0
    );
    assert_eq!(
        value("msgproxy_send_attempts_total{node=\"node-1\",outcome=\"rejected\"}"),
        1.0
    );
    assert_eq!(value("msgproxy_messages_ended_total{status=\"sent\"}"), 1.0);
    assert_eq!(
        value("msgproxy_messages_ended_total{status=\"failed\"}"),
        1.0
    );
    assert_eq!(
        value("msgproxy_send_duration_seconds_count{node=\"node-1\"}"),
        2.0
    );
    assert_eq!(
        value("msgproxy_send_duration_seconds_bucket{node=\"node-1\",le=\"+Inf\"}"),
        2.0
    );
    assert!(value("msgproxy_node_polls_total{node=\"node-1\",result=\"ok\"}") >= 1.0);

    // The shared state, read from the database.
    assert_eq!(value("msgproxy_queue_messages{status=\"queued\"}"), 1.0);
    assert_eq!(value("msgproxy_queue_messages{status=\"sending\"}"), 0.0);
    assert_eq!(
        value("msgproxy_sessions{node=\"node-1\",status=\"ready\"}"),
        1.0
    );
    assert_eq!(
        value("msgproxy_sessions{node=\"node-1\",status=\"disconnected\"}"),
        1.0,
        "only sessions a tenant uses are counted"
    );
    assert_eq!(value("msgproxy_sessions_eligible{node=\"node-1\"}"), 1.0);
    assert_eq!(value("msgproxy_sessions_recovering{node=\"node-1\"}"), 0.0);
    assert_eq!(value("msgproxy_node_circuit_open{node=\"node-1\"}"), 0.0);
    assert_eq!(
        value("msgproxy_node_consecutive_failures{node=\"node-1\"}"),
        0.0
    );
    assert_eq!(value("msgproxy_node_enabled{node=\"node-1\"}"), 1.0);
    assert_eq!(
        value("msgproxy_node_sessions{node=\"node-1\"}"),
        3.0,
        "every session on the node, used or not"
    );
    assert_eq!(
        series(&text, "msgproxy_node_max_sessions{node=\"node-1\"}"),
        None,
        "no limit, no series"
    );
    assert_eq!(value("msgproxy_tenant_events{status=\"pending\"}"), 0.0);
    assert_eq!(value("msgproxy_draining"), 0.0);
    assert_eq!(value("msgproxy_database_up"), 1.0);

    // The node goes down: its circuit and the queue's age show it.
    h.node_list_fails(500).await;
    for _ in 0..3 {
        h.poll().await;
    }
    sqlx::query("UPDATE messages SET next_attempt_at = now() - interval '90 seconds' WHERE status = 'queued'")
        .execute(&h.state.db)
        .await
        .unwrap();
    let (_, _, text) = scrape(&h, Some(SCRAPE_TOKEN)).await;
    let value = |name: &str| series(&text, name).unwrap_or_else(|| panic!("no {name} in\n{text}"));
    assert_eq!(value("msgproxy_node_circuit_open{node=\"node-1\"}"), 1.0);
    assert_eq!(
        value("msgproxy_node_consecutive_failures{node=\"node-1\"}"),
        3.0
    );
    assert_eq!(
        value("msgproxy_node_circuit_opens_total{node=\"node-1\"}"),
        1.0
    );
    assert_eq!(value("msgproxy_sessions_eligible{node=\"node-1\"}"), 0.0);
    assert_eq!(value("msgproxy_queue_due_messages"), 1.0);
    let age = value("msgproxy_queue_oldest_due_seconds");
    assert!((90.0..100.0).contains(&age), "{age}");

    // The text is well-formed: every family is declared once, before its samples; no series
    // appears twice; every value is a number; nothing names a tenant, a key or a recipient.
    let mut declared = std::collections::HashSet::new();
    let mut seen = std::collections::HashSet::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# TYPE ") {
            let name = rest.split(' ').next().unwrap();
            assert!(declared.insert(name.to_owned()), "declared twice: {name}");
        } else if !line.starts_with('#') {
            let (series_name, value) = line.rsplit_once(' ').unwrap();
            assert!(value.parse::<f64>().is_ok(), "{line}");
            assert!(
                seen.insert(series_name.to_owned()),
                "series twice: {series_name}"
            );
            let family = series_name.split('{').next().unwrap();
            let base = family
                .strip_suffix("_bucket")
                .or_else(|| family.strip_suffix("_sum"))
                .or_else(|| family.strip_suffix("_count"))
                .unwrap_or(family);
            assert!(
                declared.contains(family) || declared.contains(base),
                "sample before its TYPE: {line}"
            );
        }
    }
    assert!(!text.contains(TO) && !text.contains("acme") && !text.contains(&h.key[..12]));
    assert!(!text.contains(&h.tenant_id.to_string()));
    let _ = Uuid::nil();
}
