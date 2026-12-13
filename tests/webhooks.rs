//! Tenant webhooks (delivery, retries, replay) and the audit log. Needs `DATABASE_URL`.

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use common::{Harness, deliveries, harness, harness_custom, hook_url, receiver, receiver_answers};
use msgproxy::webhooks;

const TO: &str = "8801712345678";

fn sent(id: &str) -> Value {
    json!({ "messageId": format!("true_{TO}@c.us_{id}"), "timestamp": 1_764_280_000 })
}

/// Queues and sends one message through session `s1`; returns its id.
async fn send_one(h: &Harness, key: &str, tag: &str) -> String {
    let (status, body) = h
        .call(
            "POST",
            "/v1/messages",
            Some(key),
            &[],
            Some(json!({ "to": TO, "text": format!("hello {tag}") })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    h.dispatch().await;
    body["id"].as_str().unwrap().to_owned()
}

/// A harness with one ready session whose sends succeed.
async fn sending(db: PgPool) -> Harness {
    let h = harness(db).await;
    h.ready_sessions(&["s1"]).await;
    h.node_send_answers("s1", 201, sent("A"), None).await;
    h
}

async fn events(h: &Harness, query: &str) -> Vec<Value> {
    h.get(&format!("/v1/events{query}")).await["events"]
        .as_array()
        .unwrap()
        .clone()
}

async fn ack(h: &Harness, status: &str, key: &str) {
    let provider_id = format!("true_{TO}@c.us_A");
    let body = json!({
        "event": "message.ack", "sessionId": "s1",
        "data": { "messageId": provider_id, "status": status }
    });
    assert_eq!(h.webhook(&body, key).await, StatusCode::OK);
}

// ---- delivery --------------------------------------------------------------------------------

#[sqlx::test]
async fn status_changes_are_delivered_signed(db: PgPool) {
    let h = sending(db).await;
    let rx = receiver(200).await;
    let secret = h.set_webhook(&h.key, &hook_url(&rx)).await;
    assert!(secret.starts_with("whsec_"));

    let id = send_one(&h, &h.key, "1").await;
    assert_eq!(h.deliver().await, 1);

    let got = deliveries(&rx).await;
    assert_eq!(got.len(), 1);
    let d = &got[0];
    assert_eq!(d.header("content-type"), "application/json");
    assert_eq!(d.header("x-msgproxy-event-type"), "message.sent");
    assert_eq!(d.header("x-msgproxy-delivery-attempt"), "1");
    assert_eq!(d.header("x-msgproxy-replay"), "", "not a replay");
    assert!(d.header("user-agent").starts_with("msgproxy/"));
    // The signature covers the timestamp and the exact bytes received.
    let timestamp: i64 = d.header("x-msgproxy-timestamp").parse().unwrap();
    assert!((time::OffsetDateTime::now_utc().unix_timestamp() - timestamp).abs() < 60);
    assert_eq!(
        d.header("x-msgproxy-signature"),
        webhooks::sign(&secret, timestamp, &d.raw)
    );
    assert_ne!(
        d.header("x-msgproxy-signature"),
        webhooks::sign("whsec_wrong", timestamp, &d.raw)
    );

    // The body is the event, carrying the message as the API shows it.
    assert_eq!(d.body["type"], "message.sent");
    assert_eq!(d.body["id"], d.header("x-msgproxy-event-id"));
    assert!(d.body["created_at"].is_string());
    let message = &d.body["data"]["message"];
    assert_eq!(message["id"], id);
    assert_eq!(message["status"], "sent");
    assert_eq!(message["to"], TO);
    assert_eq!(message["provider_message_id"], format!("true_{TO}@c.us_A"));
    let now = h.message(&id).await;
    assert_eq!(message["session"], now["session"]);
    assert_eq!(message["sent_at"], now["sent_at"]);

    // Receipts from the gateway become events too, each once.
    ack(&h, "delivered", "k1").await;
    ack(&h, "read", "k2").await;
    ack(&h, "delivered", "k3").await; // late and ignored: no event
    ack(&h, "read", "k2").await; // a redelivery of the same gateway webhook: no event
    assert_eq!(h.deliver().await, 2);
    let got = deliveries(&rx).await;
    let mut types: Vec<&str> = got
        .iter()
        .map(|d| d.header("x-msgproxy-event-type"))
        .collect();
    types.sort_unstable();
    assert_eq!(types, ["message.delivered", "message.read", "message.sent"]);
    let read = got
        .iter()
        .find(|d| d.header("x-msgproxy-event-type") == "message.read")
        .unwrap();
    assert_eq!(read.body["data"]["message"]["status"], "read");
    // Every event has its own id.
    let mut ids: Vec<&str> = got
        .iter()
        .map(|d| d.header("x-msgproxy-event-id"))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 3);

    // The API lists them, newest first, all delivered.
    let listed = events(&h, "").await;
    assert_eq!(listed.len(), 3);
    assert!(listed.iter().all(|e| e["status"] == "delivered"));
    assert!(listed.iter().all(|e| e["message_id"] == id));
    assert!(
        listed.iter().all(|e| e.get("payload").is_none()),
        "no payload in lists"
    );
    assert_eq!(listed[2]["type"], "message.sent");
    assert_eq!(events(&h, "?type=message.read").await.len(), 1);
    assert_eq!(events(&h, &format!("?message_id={id}")).await.len(), 3);
    assert_eq!(
        events(&h, &format!("?message_id={}", Uuid::new_v4()))
            .await
            .len(),
        0
    );

    // One event in full: the payload that was sent and the delivery log.
    let one = h
        .get(&format!("/v1/events/{}", listed[2]["id"].as_str().unwrap()))
        .await;
    assert_eq!(one["payload"], got[0].body);
    assert_eq!(one["attempts"], 1);
    assert_eq!(one["deliveries"].as_array().unwrap().len(), 1);
    assert_eq!(one["deliveries"][0]["success"], true);
    assert_eq!(one["deliveries"][0]["http_status"], 200);
    assert!(one["delivered_at"].is_string());
    assert_eq!(one["next_attempt_at"], Value::Null);
}

#[sqlx::test]
async fn failed_and_unknown_messages_are_reported(db: PgPool) {
    let h = harness(db).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    h.ready_sessions(&["s1"]).await;

    // Refused by the gateway: failed.
    h.node_send_answers("s1", 422, json!({ "message": "no such number" }), Some(1))
        .await;
    let failed = send_one(&h, &h.key, "refused").await;
    // The gateway cannot tell: unknown.
    h.node_send_answers(
        "s1",
        409,
        json!({ "message": "?", "code": "IDEMPOTENCY_OUTCOME_UNKNOWN" }),
        Some(1),
    )
    .await;
    let unknown = send_one(&h, &h.key, "uncertain").await;
    // Never sent, and expired.
    let (_, body) = h.send(json!({ "to": TO, "text": "late" })).await;
    let expired = body["id"].as_str().unwrap().to_owned();
    sqlx::query("UPDATE sessions SET status = 'disconnected'")
        .execute(&h.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE messages SET expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(Uuid::parse_str(&expired).unwrap())
        .execute(&h.state.db)
        .await
        .unwrap();
    h.dispatch().await;

    assert_eq!(h.deliver().await, 3);
    let got = deliveries(&rx).await;
    let of = |id: &str| {
        got.iter()
            .find(|d| d.body["data"]["message"]["id"] == id)
            .unwrap_or_else(|| panic!("no event for {id}"))
    };
    assert_eq!(of(&failed).body["type"], "message.failed");
    assert!(
        of(&failed).body["data"]["message"]["error"]
            .as_str()
            .unwrap()
            .contains("HTTP 422")
    );
    assert_eq!(of(&unknown).body["type"], "message.unknown");
    assert_eq!(of(&expired).body["type"], "message.failed");
    assert_eq!(of(&expired).body["data"]["message"]["error"], "expired");
}

#[sqlx::test]
async fn without_an_endpoint_nothing_is_recorded_and_subscriptions_filter(db: PgPool) {
    let h = sending(db).await;
    send_one(&h, &h.key, "1").await;
    assert_eq!(h.count("SELECT count(*) FROM tenant_events").await, 0);
    assert_eq!(h.deliver().await, 0);
    let (status, body) = h.call("GET", "/v1/webhook", Some(&h.key), &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Subscribed to failures only: a successful send is not an event for this tenant.
    let rx = receiver(200).await;
    let (status, body) = h
        .call(
            "PUT",
            "/v1/webhook",
            Some(&h.key),
            &[],
            Some(json!({ "url": hook_url(&rx), "events": ["message.failed", "message.failed"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["events"], json!(["message.failed"]));
    send_one(&h, &h.key, "2").await;
    assert_eq!(h.count("SELECT count(*) FROM tenant_events").await, 0);

    h.node.reset().await;
    h.node_lists(vec![common::remote("s1", "ready", true)])
        .await;
    h.node_send_answers("s1", 422, json!({ "message": "refused" }), None)
        .await;
    send_one(&h, &h.key, "3").await;
    assert_eq!(h.deliver().await, 1);
    assert_eq!(deliveries(&rx).await[0].body["type"], "message.failed");
}

#[sqlx::test]
async fn a_lost_lease_reports_nothing(db: PgPool) {
    let h = sending(db).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    h.send(json!({ "to": TO, "text": "x" })).await;
    let now = time::OffsetDateTime::now_utc();
    let mut claimed =
        msgproxy::store::claim_messages(&h.state.db, now, now + time::Duration::minutes(1), 10)
            .await
            .unwrap();
    // Somebody else took the message over; this worker's outcome must not be written, and so
    // must not be announced.
    sqlx::query("UPDATE messages SET lease_id = gen_random_uuid()")
        .execute(&h.state.db)
        .await
        .unwrap();
    msgproxy::dispatcher::process(&h.state, claimed.pop().unwrap())
        .await
        .unwrap();
    assert_eq!(h.count("SELECT count(*) FROM tenant_events").await, 0);
}

/// The node answers `send-text` for `s1` with `status`, after a pause long enough for the test
/// to change the message meanwhile.
async fn node_answers_late(h: &Harness, status: u16, body: Value) {
    use wiremock::matchers::{method, path};
    wiremock::Mock::given(method("POST"))
        .and(path("/api/sessions/s1/messages/send-text"))
        .respond_with(
            wiremock::ResponseTemplate::new(status)
                .set_body_json(body)
                .set_delay(std::time::Duration::from_millis(400)),
        )
        .mount(&h.node)
        .await;
}

/// The worker's send is on the wire when another worker takes the message over. Whatever the
/// node then answers, this worker may not write the outcome, and so may not announce it: an
/// event must never say something the message's row does not.
async fn lease_lost_while_sending(db: PgPool, status: u16, body: Value) {
    let h = harness(db).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    h.ready_sessions(&["s1"]).await;
    node_answers_late(&h, status, body).await;
    h.send(json!({ "to": TO, "text": "x" })).await;

    let now = time::OffsetDateTime::now_utc();
    let mut claimed =
        msgproxy::store::claim_messages(&h.state.db, now, now + time::Duration::minutes(1), 10)
            .await
            .unwrap();
    let state = h.state.clone();
    let message = claimed.pop().unwrap();
    let worker = tokio::spawn(async move { msgproxy::dispatcher::process(&state, message).await });
    // Wait until the request is on the wire, then take the message over.
    for _ in 0..200 {
        if !h.sends_to("s1").await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(h.sends_to("s1").await.len(), 1);
    sqlx::query("UPDATE messages SET lease_id = gen_random_uuid()")
        .execute(&h.state.db)
        .await
        .unwrap();
    worker.await.unwrap().unwrap();

    let message_status: String = sqlx::query_scalar("SELECT status FROM messages")
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(message_status, "sending", "the new holder decides");
    assert_eq!(
        h.count("SELECT count(*) FROM tenant_events").await,
        0,
        "nothing may be announced"
    );
    // The attempt itself happened and is on record.
    assert_eq!(h.count("SELECT count(*) FROM message_attempts").await, 1);
}

#[sqlx::test]
async fn a_lease_lost_while_sending_announces_no_sent(db: PgPool) {
    lease_lost_while_sending(db, 201, sent("A")).await;
}

#[sqlx::test]
async fn a_lease_lost_while_sending_announces_no_failure(db: PgPool) {
    lease_lost_while_sending(db, 422, json!({ "message": "refused" })).await;
}

#[sqlx::test]
async fn a_lease_lost_while_sending_announces_no_unknown(db: PgPool) {
    let body = json!({ "code": "IDEMPOTENCY_OUTCOME_UNKNOWN", "message": "?" });
    lease_lost_while_sending(db, 409, body).await;
}

// ---- retries and replay ----------------------------------------------------------------------

async fn retrying(db: PgPool) -> Harness {
    let h = harness_custom(db, "", &[], |c| c.webhooks.max_attempts = 2).await;
    h.ready_sessions(&["s1"]).await;
    h.node_send_answers("s1", 201, sent("A"), None).await;
    h
}

#[sqlx::test]
async fn a_failing_endpoint_is_retried_then_the_event_fails_and_can_be_replayed(db: PgPool) {
    let h = retrying(db).await;
    let rx = receiver(500).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    send_one(&h, &h.key, "1").await;

    // First delivery fails: the event waits for its retry and the endpoint is left alone a while.
    assert_eq!(h.deliver().await, 1);
    let e = &events(&h, "").await[0];
    let event_id = e["id"].as_str().unwrap().to_owned();
    assert_eq!(e["status"], "pending");
    assert_eq!(e["attempts"], 1);
    assert_eq!(e["last_http_status"], 500);
    assert_eq!(e["last_error"], "HTTP 500");
    assert!(e["next_attempt_at"].is_string());
    let hook = h.get("/v1/webhook").await;
    assert_eq!(hook["consecutive_failures"], 1);
    assert!(hook["paused_until"].is_string());
    assert_eq!(hook["last_error"], "HTTP 500");
    assert!(
        hook.get("secret").is_none(),
        "the secret is shown only once"
    );
    assert_eq!(h.deliver().await, 0, "not due yet");
    assert_eq!(deliveries(&rx).await.len(), 1);

    // The retry fails too, and that was the last attempt.
    h.fast_forward_events().await;
    assert_eq!(h.deliver().await, 1);
    let e = &events(&h, "?status=failed").await[0];
    assert_eq!(e["id"], event_id.as_str());
    assert_eq!(e["attempts"], 2);
    h.fast_forward_events().await;
    assert_eq!(
        h.deliver().await,
        0,
        "a failed event is not retried on its own"
    );

    // The endpoint is fixed. Replay sends the same event again, at once, marked as a replay.
    receiver_answers(&rx, 200).await;
    let (status, body) = h
        .call(
            "POST",
            &format!("/v1/events/{event_id}/replay"),
            Some(&h.key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "pending");
    assert_eq!(
        (&body["attempts"], &body["replays"]),
        (&json!(0), &json!(1))
    );
    assert_eq!(h.get("/v1/webhook").await["paused_until"], Value::Null);
    assert_eq!(h.deliver().await, 1);

    let got = deliveries(&rx).await; // the receiver's log starts again when it was fixed
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].header("x-msgproxy-event-id"), event_id);
    assert_eq!(got[0].header("x-msgproxy-replay"), "1");
    assert_eq!(got[0].header("x-msgproxy-delivery-attempt"), "1");
    assert_eq!(got[0].body["id"], event_id.as_str());

    let one = h.get(&format!("/v1/events/{event_id}")).await;
    assert_eq!(one["status"], "delivered");
    let log = one["deliveries"].as_array().unwrap();
    let summary: Vec<(i64, i64, bool)> = log
        .iter()
        .map(|d| {
            (
                d["replay"].as_i64().unwrap(),
                d["attempt"].as_i64().unwrap(),
                d["success"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(summary, [(0, 1, false), (0, 2, false), (1, 1, true)]);
    let hook = h.get("/v1/webhook").await;
    assert_eq!(hook["consecutive_failures"], 0);
    assert_eq!(hook["last_error"], Value::Null);

    // A delivered event can be replayed as well (the receiver lost it).
    let (status, body) = h
        .call(
            "POST",
            &format!("/v1/events/{event_id}/replay"),
            Some(&h.key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["replays"], 2);
    h.deliver().await;
    assert_eq!(deliveries(&rx).await.len(), 2);
}

#[sqlx::test]
async fn an_unreachable_endpoint_is_a_failed_delivery(db: PgPool) {
    let h = retrying(db).await;
    // Nothing listens there.
    let mut gone = common::FixedNode::start().await;
    let url = format!("{}/hook?token=s3cret", gone.uri());
    gone.stop().await;
    h.set_webhook(&h.key, &url).await;
    send_one(&h, &h.key, "1").await;
    assert_eq!(h.deliver().await, 1);
    let e = &events(&h, "").await[0];
    assert_eq!(e["status"], "pending");
    assert_eq!(e["last_http_status"], Value::Null);
    let error = e["last_error"].as_str().unwrap();
    assert!(!error.is_empty());
    assert!(
        !error.contains("s3cret"),
        "the URL's query must not leak into errors: {error}"
    );
}

#[sqlx::test]
async fn bulk_replay_resends_what_the_endpoint_never_got(db: PgPool) {
    let h = retrying(db).await;
    let rx = receiver(500).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    let replay = |body: Value| h.call("POST", "/v1/events/replay", Some(&h.key), &[], Some(body));

    // Two events fail for good.
    for tag in ["1", "2"] {
        send_one(&h, &h.key, tag).await;
    }
    for _ in 0..2 {
        h.deliver().await;
        h.fast_forward_events().await;
    }
    assert_eq!(events(&h, "?status=failed").await.len(), 2);

    // The endpoint is disabled for a while: what happens meanwhile is kept, not sent.
    let (status, body) = h
        .call(
            "PUT",
            "/v1/webhook",
            Some(&h.key),
            &[],
            Some(json!({ "url": hook_url(&rx), "enabled": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.get("secret").is_none(),
        "an update does not show the secret"
    );
    send_one(&h, &h.key, "3").await;
    assert_eq!(h.deliver().await, 0);
    assert_eq!(events(&h, "?status=skipped").await.len(), 1);

    // Replaying needs an enabled endpoint.
    let (status, body) = replay(json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "webhook_disabled");

    receiver_answers(&rx, 200).await;
    h.call(
        "PUT",
        "/v1/webhook",
        Some(&h.key),
        &[],
        Some(json!({ "url": hook_url(&rx) })),
    )
    .await;

    // One at a time shows there is more; the default takes the rest (failed and skipped).
    let (status, body) = replay(json!({ "limit": 1 })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (&body["replayed"], &body["more"]),
        (&json!(1), &json!(true))
    );
    assert!(body["next_after"].is_string(), "{body}");
    let (_, body) = replay(json!({})).await;
    assert_eq!(
        body,
        json!({ "replayed": 2, "more": false, "next_after": null })
    );
    let (_, body) = replay(json!({})).await;
    assert_eq!(
        body,
        json!({ "replayed": 0, "more": false, "next_after": null }),
        "nothing is replayed twice"
    );
    assert_eq!(h.deliver().await, 3);
    assert_eq!(deliveries(&rx).await.len(), 3);
    assert_eq!(events(&h, "?status=delivered").await.len(), 3);

    // Delivered events are replayed only when asked for, and filters narrow the choice.
    let (_, body) = replay(json!({ "statuses": ["delivered"], "type": "message.failed" })).await;
    assert_eq!(body["replayed"], 0);
    let (_, body) =
        replay(json!({ "statuses": ["delivered"], "until": "2020-01-01T00:00:00Z" })).await;
    assert_eq!(body["replayed"], 0);
    let one = events(&h, "").await[0]["message_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, body) = replay(json!({ "statuses": ["delivered"], "message_id": one })).await;
    assert_eq!(body["replayed"], 1);
    let (_, body) =
        replay(json!({ "statuses": ["delivered"], "since": "2020-01-01T00:00:00Z" })).await;
    assert_eq!(
        body["replayed"], 2,
        "the one just replayed is pending, not delivered"
    );
    assert_eq!(h.deliver().await, 3);

    for (bad, code) in [
        (json!({ "statuses": [] }), "invalid_statuses"),
        (json!({ "statuses": ["delivering"] }), "invalid_statuses"),
        (json!({ "statuses": ["nope"] }), "invalid_statuses"),
        (json!({ "type": "message.exploded" }), "invalid_events"),
        (json!({ "limit": 0 }), "invalid_limit"),
        (json!({ "limit": 1001 }), "invalid_limit"),
        (
            json!({ "since": "2026-02-01T00:00:00Z", "until": "2026-01-01T00:00:00Z" }),
            "invalid_range",
        ),
        (json!({ "since": "yesterday" }), "invalid_body"),
        (json!({ "after": Uuid::new_v4() }), "invalid_after"),
        (json!({ "everything": true }), "invalid_body"),
    ] {
        let (status, body) = replay(bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        assert_eq!(body["error"]["code"], code, "{bad}");
    }

    // Without an endpoint there is nowhere to replay to; the events themselves stay.
    let (status, _) = h
        .call("DELETE", "/v1/webhook", Some(&h.key), &[], None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = replay(json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "webhook_not_configured");
    assert_eq!(events(&h, "").await.len(), 3);
    let (status, _) = h
        .call("DELETE", "/v1/webhook", Some(&h.key), &[], None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn a_bulk_replay_in_pages_reaches_every_event_exactly_once(db: PgPool) {
    let h = sending(db).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    for i in 0..5 {
        send_one(&h, &h.key, &i.to_string()).await;
    }
    assert_eq!(h.deliver().await, 5);

    // The receiver lost everything: replay what was delivered, two at a time. Between the
    // calls the replayed events are delivered again, so they match "delivered" once more; the
    // next call must still continue after them instead of starting over.
    let mut after = Value::Null;
    let mut pages = Vec::new();
    for _ in 0..10 {
        let mut body = json!({ "statuses": ["delivered"], "limit": 2 });
        if !after.is_null() {
            body["after"] = after.clone();
        }
        let (status, page) = h
            .call("POST", "/v1/events/replay", Some(&h.key), &[], Some(body))
            .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        pages.push(page["replayed"].as_u64().unwrap());
        h.deliver().await;
        if page["more"] == false {
            assert_eq!(page["next_after"], Value::Null);
            break;
        }
        after = page["next_after"].clone();
    }
    assert_eq!(pages, [2, 2, 1]);
    let replays: Vec<i64> = events(&h, "")
        .await
        .iter()
        .map(|e| e["replays"].as_i64().unwrap())
        .collect();
    assert_eq!(replays, [1, 1, 1, 1, 1], "each event exactly once");
    assert_eq!(deliveries(&rx).await.len(), 10);

    // Another tenant's event is not a position in this tenant's events.
    let (_, other_key) = h.tenant("other").await;
    let other_rx = receiver(200).await;
    h.set_webhook(&other_key, &hook_url(&other_rx)).await;
    let (status, body) = h
        .call(
            "POST",
            "/v1/events/replay",
            Some(&other_key),
            &[],
            Some(json!({ "after": after })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "invalid_after");
}

#[sqlx::test]
async fn removing_or_disabling_the_endpoint_skips_what_was_waiting(db: PgPool) {
    let h = sending(db).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    send_one(&h, &h.key, "1").await;
    assert_eq!(events(&h, "?status=pending").await.len(), 1);
    h.call("DELETE", "/v1/webhook", Some(&h.key), &[], None)
        .await;
    assert_eq!(events(&h, "?status=skipped").await.len(), 1);
    assert_eq!(h.deliver().await, 0);
    assert!(deliveries(&rx).await.is_empty());

    // A new endpoint gets a new secret, and the skipped event can be replayed to it.
    let secret = h.set_webhook(&h.key, &hook_url(&rx)).await;
    let (_, body) = h
        .call(
            "POST",
            "/v1/events/replay",
            Some(&h.key),
            &[],
            Some(json!({})),
        )
        .await;
    assert_eq!(body["replayed"], 1);
    h.deliver().await;
    let got = deliveries(&rx).await;
    let ts: i64 = got[0].header("x-msgproxy-timestamp").parse().unwrap();
    assert_eq!(
        got[0].header("x-msgproxy-signature"),
        webhooks::sign(&secret, ts, &got[0].raw)
    );

    // Rotating the secret: later deliveries are signed with the new one.
    let (status, body) = h
        .call("POST", "/v1/webhook/secret", Some(&h.key), &[], None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rotated = body["secret"].as_str().unwrap().to_owned();
    assert_ne!(rotated, secret);
    send_one(&h, &h.key, "2").await;
    h.deliver().await;
    let got = deliveries(&rx).await;
    let last = got.last().unwrap();
    let ts: i64 = last.header("x-msgproxy-timestamp").parse().unwrap();
    assert_eq!(
        last.header("x-msgproxy-signature"),
        webhooks::sign(&rotated, ts, &last.raw)
    );
    assert_ne!(
        last.header("x-msgproxy-signature"),
        webhooks::sign(&secret, ts, &last.raw)
    );
}

#[sqlx::test]
async fn an_event_held_by_a_crashed_worker_is_delivered_by_the_next(db: PgPool) {
    let h = sending(db).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    send_one(&h, &h.key, "1").await;
    // A worker claimed it and died.
    sqlx::query(
        "UPDATE tenant_events SET status = 'delivering', attempts = 1, \
                                  lease_id = gen_random_uuid(), \
                                  locked_until = now() + interval '30 seconds'",
    )
    .execute(&h.state.db)
    .await
    .unwrap();
    assert_eq!(h.deliver().await, 0, "the lease still holds");
    // While it is held it cannot be replayed either.
    let id = events(&h, "").await[0]["id"].as_str().unwrap().to_owned();
    let (status, body) = h
        .call(
            "POST",
            &format!("/v1/events/{id}/replay"),
            Some(&h.key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "event_in_delivery");

    sqlx::query("UPDATE tenant_events SET locked_until = now() - interval '1 second'")
        .execute(&h.state.db)
        .await
        .unwrap();
    assert_eq!(h.deliver().await, 1);
    let got = deliveries(&rx).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].header("x-msgproxy-delivery-attempt"), "2");
    assert_eq!(events(&h, "").await[0]["status"], "delivered");
}

#[sqlx::test]
async fn one_tenants_dead_endpoint_does_not_hold_up_another_tenant(db: PgPool) {
    // Budgets wide enough for one session to send everything in this test.
    let h = common::harness_with(
        db,
        "[limits]\nper_session_per_minute = 1000\nper_session_per_day = 10000",
    )
    .await;
    h.ready_sessions(&["s1"]).await;
    h.node_send_answers("s1", 201, sent("A"), None).await;
    let (quiet, quiet_key) = h.tenant("quiet").await;
    let dead = receiver(500).await;
    let alive = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&dead)).await;
    h.set_webhook(&quiet_key, &hook_url(&alive)).await;

    // The noisy tenant has forty events waiting, all older than the quiet tenant's one.
    for i in 0..40 {
        send_one(&h, &h.key, &i.to_string()).await;
    }
    assert_eq!(h.count("SELECT count(*) FROM tenant_events").await, 40);
    sqlx::query("UPDATE tenant_events SET next_attempt_at = now() - interval '1 hour'")
        .execute(&h.state.db)
        .await
        .unwrap();
    msgproxy::store::assign_session(
        &h.state.db,
        common::NODE,
        "s1",
        quiet,
        "default",
        time::OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    send_one(&h, &quiet_key, "q").await;
    assert_eq!(h.count("SELECT count(*) FROM tenant_events").await, 41);

    // One round: the quiet tenant's event is in it, and the dead endpoint got only a few tries.
    let claimed = webhooks::deliver_once(&h.state).await.unwrap();
    assert_eq!(deliveries(&alive).await.len(), 1);
    let tried = deliveries(&dead).await.len();
    assert_eq!(tried, 4, "a tenant gets at most four slots of a round");
    assert_eq!(claimed, 5);

    // After failing, the dead endpoint is left alone: its backlog costs nothing more for now.
    for _ in 0..3 {
        assert_eq!(webhooks::deliver_once(&h.state).await.unwrap(), 0);
    }
    assert_eq!(deliveries(&dead).await.len(), tried);
    // The pause grows with each failure in a row: the four concurrent failures count four.
    let (failures, paused): (i32, bool) = sqlx::query_as(
        "SELECT consecutive_failures, paused_until > now() FROM webhook_endpoints \
         WHERE tenant_id = $1",
    )
    .bind(h.tenant_id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!((failures, paused), (4, true));
}

#[sqlx::test]
async fn a_delivery_and_a_change_of_the_endpoint_lock_in_the_same_order(db: PgPool) {
    // Disabling or removing an endpoint locks the endpoint, then its events. Recording a
    // delivery must take them in that order too, or the two can wait for each other forever
    // (PostgreSQL then aborts one of them).
    let h = sending(db).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    send_one(&h, &h.key, "1").await;
    let now = time::OffsetDateTime::now_utc();
    let mut claimed =
        msgproxy::store::claim_events(&h.state.db, now, now + time::Duration::minutes(1), 10, 4)
            .await
            .unwrap();
    let event = claimed.pop().unwrap();

    // Somebody is changing the endpoint: its row is locked.
    let mut holder = h.state.db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM webhook_endpoints WHERE tenant_id = $1 FOR UPDATE")
        .bind(h.tenant_id)
        .execute(&mut *holder)
        .await
        .unwrap();

    let (db, id) = (h.state.db.clone(), event.id);
    let recording = tokio::spawn(async move {
        msgproxy::store::complete_delivery(
            &db,
            &event,
            &msgproxy::store::DeliveryOutcome {
                started_at: now,
                finished_at: now,
                http_status: Some(200),
                error: None,
                response_excerpt: None,
                after: msgproxy::store::AfterDelivery::Delivered,
                pause_base_secs: 10.0,
                pause_max_secs: 300.0,
            },
        )
        .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!recording.is_finished(), "it waits for the endpoint");
    // While it waits it holds nothing the endpoint's changer needs: the event is free.
    let mut probe = h.state.db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM tenant_events WHERE id = $1 FOR UPDATE NOWAIT")
        .bind(id)
        .execute(&mut *probe)
        .await
        .expect("the event row must not be locked before the endpoint row");
    probe.rollback().await.unwrap();
    holder.rollback().await.unwrap();
    assert!(recording.await.unwrap().unwrap());
    assert_eq!(events(&h, "").await[0]["status"], "delivered");
}

#[sqlx::test]
async fn a_replay_waits_for_the_endpoint_before_it_touches_an_event(db: PgPool) {
    // The same lock order for a replay: endpoint first. Otherwise a replay holding an event
    // and waiting for the endpoint meets an endpoint change holding the endpoint and waiting
    // for that event.
    let h = sending(db).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    send_one(&h, &h.key, "1").await;
    h.deliver().await;
    let id = events(&h, "").await[0]["id"].as_str().unwrap().to_owned();

    let mut holder = h.state.db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM webhook_endpoints WHERE tenant_id = $1 FOR UPDATE")
        .bind(h.tenant_id)
        .execute(&mut *holder)
        .await
        .unwrap();
    let (app, key, uri) = (
        h.app.clone(),
        h.key.clone(),
        format!("/v1/events/{id}/replay"),
    );
    let replay = tokio::spawn(async move {
        let request = axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("authorization", format!("Bearer {key}"))
            .body(axum::body::Body::empty())
            .unwrap();
        tower::ServiceExt::oneshot(app, request)
            .await
            .unwrap()
            .status()
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!replay.is_finished(), "it waits for the endpoint");
    let mut probe = h.state.db.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM tenant_events WHERE id = $1 FOR UPDATE NOWAIT")
        .bind(Uuid::parse_str(&id).unwrap())
        .execute(&mut *probe)
        .await
        .expect("the event row must not be locked before the endpoint row");
    probe.rollback().await.unwrap();
    holder.rollback().await.unwrap();
    assert_eq!(replay.await.unwrap(), StatusCode::OK);
    assert_eq!(events(&h, "").await[0]["replays"], 1);
}

#[sqlx::test]
async fn a_token_in_the_endpoint_url_is_kept_out_of_the_audit_log(db: PgPool) {
    let h = sending(db).await;
    let rx = receiver(200).await;
    let url = format!("{}/hook?token=s3cret-in-the-url", rx.uri());
    h.set_webhook(&h.key, &url).await;
    h.call("POST", "/v1/webhook/secret", Some(&h.key), &[], None)
        .await;
    // The endpoint itself is stored and used with its full URL...
    assert_eq!(h.get("/v1/webhook").await["url"], url.as_str());
    send_one(&h, &h.key, "1").await;
    assert_eq!(h.deliver().await, 1);
    assert_eq!(deliveries(&rx).await.len(), 1);
    // ...but what is kept about who set it names only where it lives.
    let targets: Vec<String> = sqlx::query_scalar(
        "SELECT target_id FROM audit_log WHERE action LIKE 'webhook.%' ORDER BY id",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert_eq!(targets, [rx.uri(), rx.uri()]);
    let everything: Vec<String> = sqlx::query_scalar("SELECT a::text FROM audit_log a")
        .fetch_all(&h.state.db)
        .await
        .unwrap();
    assert!(
        everything.iter().all(|row| !row.contains("s3cret")),
        "{everything:?}"
    );
}

// ---- endpoint URLs ---------------------------------------------------------------------------

#[sqlx::test]
async fn endpoint_urls_are_restricted_unless_the_operator_allows_more(db: PgPool) {
    // Production defaults: https only, public addresses only.
    let h = harness_custom(db, "", &[], |c| {
        c.webhooks.allow_http = false;
        c.webhooks.allow_private_addresses = false;
        c.webhooks.max_attempts = 5;
    })
    .await;
    let put = |body: Value| h.call("PUT", "/v1/webhook", Some(&h.key), &[], Some(body));
    for url in [
        "http://hooks.example.com/x",
        "https://127.0.0.1/x",
        "https://localhost/x",
        "https://10.0.0.8/x",
        "https://169.254.169.254/latest/meta-data/",
        "https://[::1]/x",
        "https://user:pw@hooks.example.com/x",
        "ftp://hooks.example.com/x",
        "nonsense",
    ] {
        let (status, body) = put(json!({ "url": url })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{url}: {body}");
        assert_eq!(body["error"]["code"], "invalid_url", "{url}");
    }
    let (status, body) =
        put(json!({ "url": "https://hooks.example.com/x", "events": ["nope"] })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_events");
    let (status, body) = put(json!({ "url": "https://hooks.example.com/x", "extra": 1 })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_body");
    assert_eq!(h.count("SELECT count(*) FROM webhook_endpoints").await, 0);

    let (status, body) = put(json!({ "url": "https://hooks.example.com/x" })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["url"], "https://hooks.example.com/x");
    assert_eq!(body["events"], json!([]));
    assert_eq!(body["enabled"], true);

    // Even an endpoint stored under looser rules is not called once the rules are strict: the
    // delivery is refused without a request, and not retried.
    let rx = receiver(200).await;
    sqlx::query("UPDATE webhook_endpoints SET url = $1")
        .bind(hook_url(&rx))
        .execute(&h.state.db)
        .await
        .unwrap();
    h.ready_sessions(&["s1"]).await;
    h.node_send_answers("s1", 201, sent("A"), None).await;
    send_one(&h, &h.key, "1").await;
    assert_eq!(h.deliver().await, 1);
    assert!(
        deliveries(&rx).await.is_empty(),
        "no request reached the private address"
    );
    let e = &events(&h, "").await[0];
    assert_eq!(e["status"], "failed");
    assert_eq!(e["attempts"], 1);
    assert!(e["last_error"].as_str().unwrap().contains("refused"), "{e}");

    // Each rule holds on its own at delivery time too. Private addresses allowed but http not:
    // the stored http URL is still refused, though its address would now be acceptable.
    let https_only = {
        let mut c = (*h.state.config).clone();
        c.webhooks.allow_private_addresses = true;
        msgproxy::state::AppState::new(h.state.db.clone(), c).unwrap()
    };
    send_one(&h, &h.key, "2").await;
    h.fast_forward_events().await; // a refusal pauses the endpoint like any failure
    assert_eq!(webhooks::deliver_once(&https_only).await.unwrap(), 1);
    assert!(
        deliveries(&rx).await.is_empty(),
        "no plain-http request was made"
    );
    // http allowed but private addresses not: refused for its address.
    let public_only = {
        let mut c = (*h.state.config).clone();
        c.webhooks.allow_http = true;
        msgproxy::state::AppState::new(h.state.db.clone(), c).unwrap()
    };
    send_one(&h, &h.key, "3").await;
    h.fast_forward_events().await; // a refusal pauses the endpoint like any failure
    assert_eq!(webhooks::deliver_once(&public_only).await.unwrap(), 1);
    assert!(
        deliveries(&rx).await.is_empty(),
        "no request reached the private address"
    );
    assert_eq!(events(&h, "?status=failed").await.len(), 3);
    // With both allowed (as the operator of a private network would set), it is delivered.
    let open = {
        let mut c = (*h.state.config).clone();
        c.webhooks.allow_http = true;
        c.webhooks.allow_private_addresses = true;
        msgproxy::state::AppState::new(h.state.db.clone(), c).unwrap()
    };
    send_one(&h, &h.key, "4").await;
    h.fast_forward_events().await; // a refusal pauses the endpoint like any failure
    assert_eq!(webhooks::deliver_once(&open).await.unwrap(), 1);
    assert_eq!(deliveries(&rx).await.len(), 1);
}

// ---- isolation and paging --------------------------------------------------------------------

#[sqlx::test]
async fn tenants_see_and_replay_only_their_own_events(db: PgPool) {
    let h = sending(db).await;
    let (_, other_key) = h.tenant("other").await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    let other_rx = receiver(200).await;
    h.set_webhook(&other_key, &hook_url(&other_rx)).await;
    send_one(&h, &h.key, "1").await;
    h.deliver().await;
    let mine = events(&h, "").await[0]["id"].as_str().unwrap().to_owned();

    for (method, uri) in [
        ("GET", format!("/v1/events/{mine}")),
        ("POST", format!("/v1/events/{mine}/replay")),
    ] {
        let (status, body) = h.call(method, &uri, Some(&other_key), &[], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {body}");
    }
    let (_, body) = h
        .call("GET", "/v1/events", Some(&other_key), &[], None)
        .await;
    assert_eq!(body["events"], json!([]));
    let (_, body) = h
        .call(
            "POST",
            "/v1/events/replay",
            Some(&other_key),
            &[],
            Some(json!({ "statuses": ["delivered"] })),
        )
        .await;
    assert_eq!(body["replayed"], 0);
    assert!(deliveries(&other_rx).await.is_empty());
    // A cursor from another tenant is not a cursor.
    let (status, _) = h
        .call(
            "GET",
            &format!("/v1/events?before={mine}"),
            Some(&other_key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // No key, no events.
    let (status, _) = h.call("GET", "/v1/events", None, &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = h
        .call("PUT", "/v1/webhook", None, &[], Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn events_are_paged_newest_first(db: PgPool) {
    let h = sending(db).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    for i in 0..5 {
        send_one(&h, &h.key, &i.to_string()).await;
    }
    let all: Vec<String> = events(&h, "")
        .await
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(all.len(), 5);

    let mut paged = Vec::new();
    let mut before = String::new();
    for expected in [2, 2, 1] {
        let page = h.get(&format!("/v1/events?limit=2{before}")).await;
        let rows = page["events"].as_array().unwrap();
        assert_eq!(rows.len(), expected);
        paged.extend(rows.iter().map(|e| e["id"].as_str().unwrap().to_owned()));
        match page["next_before"].as_str() {
            Some(next) => before = format!("&before={next}"),
            None => break,
        }
    }
    assert_eq!(paged, all, "pages cover everything once, in order");

    for bad in [
        "?limit=0",
        "?limit=101",
        "?status=nope",
        "?type=nope",
        "?before=x",
        "?x=1",
    ] {
        let (status, body) = h
            .call("GET", &format!("/v1/events{bad}"), Some(&h.key), &[], None)
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        assert_eq!(body["error"]["code"], "invalid_query");
    }
    let (status, _) = h
        .call("GET", "/v1/events/not-a-uuid", Some(&h.key), &[], None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- audit log -------------------------------------------------------------------------------

#[sqlx::test]
async fn the_audit_log_records_who_did_what(db: PgPool) {
    let h = sending(db).await;
    let (other, other_key) = h.tenant("other").await;
    let rx = receiver(200).await;

    // A client-chosen request id is kept and echoed.
    let (status, headers, body) = h
        .call_full(
            "POST",
            "/v1/messages",
            Some(&h.key),
            &[("x-request-id", "req-42"), ("idempotency-key", "k-1")],
            Some(json!({ "to": TO, "text": "secret text" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(headers["x-request-id"], "req-42");
    let message_id = body["id"].as_str().unwrap().to_owned();
    h.dispatch().await;

    h.set_webhook(&h.key, &hook_url(&rx)).await;
    h.call("POST", "/v1/webhook/secret", Some(&h.key), &[], None)
        .await;
    send_one(&h, &h.key, "2").await;
    h.deliver().await;
    let event_id = events(&h, "").await[0]["id"].as_str().unwrap().to_owned();
    h.call(
        "POST",
        &format!("/v1/events/{event_id}/replay"),
        Some(&h.key),
        &[],
        None,
    )
    .await;
    h.call(
        "POST",
        "/v1/events/replay",
        Some(&h.key),
        &[],
        Some(json!({})),
    )
    .await;
    h.call("DELETE", "/v1/webhook", Some(&h.key), &[], None)
        .await;
    // The other tenant does something too.
    h.call(
        "POST",
        "/v1/messages",
        Some(&other_key),
        &[],
        Some(json!({ "to": TO, "text": "theirs" })),
    )
    .await;

    // Requests that change nothing leave no record: reads, refusals, replays of a request.
    h.get("/v1/sessions").await;
    h.get("/v1/audit-logs").await;
    h.send(json!({ "to": "bad", "text": "x" })).await;
    h.call(
        "POST",
        "/v1/messages",
        Some(&h.key),
        &[("idempotency-key", "k-1")],
        Some(json!({ "to": TO, "text": "secret text" })),
    )
    .await;
    h.call(
        "POST",
        &format!("/v1/events/{}/replay", Uuid::new_v4()),
        Some(&h.key),
        &[],
        None,
    )
    .await;

    let page = h.get("/v1/audit-logs").await;
    let records = page["records"].as_array().unwrap();
    let actions: Vec<&str> = records
        .iter()
        .map(|r| r["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        actions,
        [
            "webhook.delete",
            "events.replay",
            "event.replay",
            "message.create",
            "webhook.rotate_secret",
            "webhook.set",
            "message.create",
        ],
        "newest first, only this tenant's"
    );
    assert_eq!(page["next_before"], Value::Null);

    // Who, what, on what, with which request.
    let first = records.last().unwrap();
    assert_eq!(first["actor"]["type"], "api_key");
    assert_eq!(
        first["actor"]["name"],
        &h.key[..12],
        "the key's prefix, never the key"
    );
    assert!(Uuid::parse_str(first["actor"]["id"].as_str().unwrap()).is_ok());
    assert_eq!(
        first["target"],
        json!({ "type": "message", "id": message_id })
    );
    assert_eq!(first["request_id"], "req-42");
    assert_eq!(first["detail"]["to"], TO);
    assert_eq!(first["detail"]["idempotency_key"], "k-1");
    let whole = serde_json::to_string(&page).unwrap();
    assert!(
        !whole.contains("secret text"),
        "message text is not audited"
    );
    assert!(!whole.contains("whsec_"), "secrets are not audited");
    assert!(!whole.contains(&h.key), "keys are not audited");
    let replay = records
        .iter()
        .find(|r| r["action"] == "event.replay")
        .unwrap();
    assert_eq!(replay["target"], json!({ "type": "event", "id": event_id }));
    let bulk = records
        .iter()
        .find(|r| r["action"] == "events.replay")
        .unwrap();
    assert_eq!(bulk["detail"]["replayed"], 0);
    assert_eq!(bulk["target"], Value::Null);

    // Filtering and paging.
    let only = h.get("/v1/audit-logs?action=message.create").await;
    assert_eq!(only["records"].as_array().unwrap().len(), 2);
    let mut seen = Vec::new();
    let mut before = String::new();
    loop {
        let page = h.get(&format!("/v1/audit-logs?limit=3{before}")).await;
        let rows = page["records"].as_array().unwrap();
        seen.extend(rows.iter().map(|r| r["id"].as_i64().unwrap()));
        match page["next_before"].as_i64() {
            Some(next) => before = format!("&before={next}"),
            None => break,
        }
    }
    let ids: Vec<i64> = records.iter().map(|r| r["id"].as_i64().unwrap()).collect();
    assert_eq!(seen, ids);
    for bad in ["?limit=0", "?limit=1000", "?before=x", "?tenant=other"] {
        let (status, _) = h
            .call(
                "GET",
                &format!("/v1/audit-logs{bad}"),
                Some(&h.key),
                &[],
                None,
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }

    // The other tenant sees its own single record and nothing of this tenant's.
    let (_, theirs) = h
        .call("GET", "/v1/audit-logs", Some(&other_key), &[], None)
        .await;
    let theirs = theirs["records"].as_array().unwrap();
    assert_eq!(theirs.len(), 1);
    assert_eq!(theirs[0]["action"], "message.create");
    assert_eq!(h.audit_actions(Some(other)).await, ["message.create"]);
    // Records that belong to no tenant (the system's, the operator's) are not shown to tenants.
    msgproxy::audit::system(
        &h.state,
        None,
        "test",
        "node.circuit_opened",
        None,
        json!({}),
    )
    .await;
    assert_eq!(
        h.get("/v1/audit-logs").await["records"]
            .as_array()
            .unwrap()
            .len(),
        7
    );
    let (status, _) = h.call("GET", "/v1/audit-logs", None, &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn a_bad_request_id_is_replaced_and_every_response_has_one(db: PgPool) {
    let h = harness(db).await;
    for (sent_id, kept) in [
        (Some("abc.DEF_1-2"), true),
        (Some("has space"), false),
        (Some("x\ty"), false),
        (None, false),
    ] {
        let headers: Vec<(&str, &str)> = sent_id.map(|v| ("x-request-id", v)).into_iter().collect();
        let (_, got, _) = h.call_full("GET", "/healthz", None, &headers, None).await;
        let id = got["x-request-id"].to_str().unwrap();
        if kept {
            assert_eq!(Some(id), sent_id);
        } else {
            assert!(Uuid::parse_str(id).is_ok(), "{id}");
        }
    }
    // Errors carry it too.
    let (status, got, _) = h.call_full("GET", "/v1/sessions", None, &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(got.contains_key("x-request-id"));
}

// ---- housekeeping ----------------------------------------------------------------------------

#[sqlx::test]
async fn old_events_and_audit_records_are_pruned_by_retention(db: PgPool) {
    let h = harness_custom(db, "", &[], |c| {
        c.webhooks.retention_days = 7;
        c.audit.retention_days = 30;
    })
    .await;
    h.ready_sessions(&["s1"]).await;
    h.node_send_answers("s1", 201, sent("A"), None).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    for i in 0..3 {
        send_one(&h, &h.key, &i.to_string()).await;
    }
    h.deliver().await;
    // Two delivered events are old; so is one still pending (never dropped while undelivered).
    send_one(&h, &h.key, "pending").await;
    sqlx::query(
        "UPDATE tenant_events SET created_at = now() - interval '8 days' WHERE id IN ( \
             (SELECT id FROM tenant_events WHERE status = 'delivered' ORDER BY id LIMIT 2) \
             UNION ALL (SELECT id FROM tenant_events WHERE status = 'pending'))",
    )
    .execute(&h.state.db)
    .await
    .unwrap();
    let audit_before = h.count("SELECT count(*) FROM audit_log").await;
    sqlx::query("UPDATE audit_log SET at = now() - interval '31 days' WHERE id IN (SELECT id FROM audit_log ORDER BY id LIMIT 2)")
        .execute(&h.state.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO recent_requests (tenant_id, request_hash, message_id, created_at) SELECT tenant_id, '\\x01', id, now() - interval '2 days' FROM messages LIMIT 1")
        .execute(&h.state.db)
        .await
        .unwrap();

    msgproxy::poller::prune_once(&h.state, time::OffsetDateTime::now_utc()).await;

    assert_eq!(h.count("SELECT count(*) FROM tenant_events").await, 2);
    assert_eq!(
        h.count("SELECT count(*) FROM tenant_events WHERE status = 'pending'")
            .await,
        1
    );
    // The delivery log goes with its event.
    assert_eq!(
        h.count("SELECT count(*) FROM tenant_event_deliveries")
            .await,
        1
    );
    assert_eq!(
        h.count("SELECT count(*) FROM audit_log").await,
        audit_before - 2
    );
    assert_eq!(h.count("SELECT count(*) FROM recent_requests").await, 0);
    // Messages themselves are untouched.
    assert_eq!(h.count("SELECT count(*) FROM messages").await, 4);
}
