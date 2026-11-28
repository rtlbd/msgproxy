//! End-to-end flows against PostgreSQL and a mocked OpenWA node.
//! Needs `DATABASE_URL` (a PostgreSQL server where tests may create databases).

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

use common::{Harness, harness, harness_with, remote};

const TO: &str = "8801712345678";

fn sent(id: &str) -> Value {
    json!({ "messageId": format!("true_{TO}@c.us_{id}"), "timestamp": 1_764_280_000 })
}

fn err(status: u16, code: Option<&str>) -> Value {
    let mut v = json!({ "statusCode": status, "message": "from the node", "error": "x" });
    if let Some(code) = code {
        v["code"] = json!(code);
    }
    v
}

async fn queue(h: &Harness, to: &str) -> String {
    let (status, body) = h.send(json!({ "to": to, "text": "hello" })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "queued");
    body["id"].as_str().unwrap().to_owned()
}

// ---- the happy path --------------------------------------------------------------------------

#[sqlx::test]
async fn sends_through_a_healthy_session(db: PgPool) {
    let h = harness(db).await;
    let sessions = h.ready_sessions(&["s1"]).await;
    h.node_send_answers("s1", 201, sent("A"), None).await;

    let id = queue(&h, "+880 1712-345678").await;
    assert_eq!(h.dispatch().await, 1);

    let m = h.message(&id).await;
    assert_eq!(m["status"], "sent");
    assert_eq!(m["to"], TO);
    assert_eq!(m["attempts"], 1);
    assert_eq!(m["provider_message_id"], format!("true_{TO}@c.us_A"));
    assert_eq!(m["session"]["id"], sessions[0].1.to_string());
    assert!(m["sent_at"].is_string());
    assert!(m["error"].is_null());

    let sends = h.sends_to("s1").await;
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].0, format!("mp-{id}"));
    assert_eq!(
        sends[0].1,
        json!({ "chatId": format!("{TO}@c.us"), "text": "hello" })
    );

    let (failures, cooldown) = h.session_row(sessions[0].1).await;
    assert_eq!((failures, cooldown), (0, None));
}

// ---- API surface -----------------------------------------------------------------------------

#[sqlx::test]
async fn every_route_needs_a_valid_key(db: PgPool) {
    let h = harness(db).await;
    let body = Some(json!({ "to": TO, "text": "x" }));
    let wrong = format!("mpk_{}", "0".repeat(64));
    for key in [None, Some("nope"), Some(wrong.as_str())] {
        let (status, b) = h.call("POST", "/v1/messages", key, &[], body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{key:?}");
        assert_eq!(b["error"]["code"], "unauthorized");
        let (status, _) = h.call("GET", "/v1/sessions", key, &[], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // A revoked key stops working.
    let prefix = &h.key[..12];
    let revoked =
        msgproxy::store::revoke_api_key(&h.state.db, prefix, time::OffsetDateTime::now_utc())
            .await
            .unwrap();
    assert_eq!(revoked.len(), 1);
    assert_eq!(revoked[0].1, h.tenant_id);
    let (status, _) = h.call("GET", "/v1/sessions", Some(&h.key), &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn invalid_requests_are_refused_with_a_code(db: PgPool) {
    let h = harness(db).await;
    let cases = [
        (
            json!({ "to": "01712345678", "text": "x" }),
            "invalid_recipient",
        ),
        (json!({ "to": TO, "text": "   " }), "invalid_text"),
        (
            json!({ "to": TO, "text": "x".repeat(4097) }),
            "invalid_text",
        ),
        (
            json!({ "to": TO, "text": "x", "pool": "Bad Pool" }),
            "invalid_pool",
        ),
        (
            json!({ "to": TO, "text": "x", "ttl_seconds": 5 }),
            "invalid_ttl",
        ),
        (
            json!({ "to": TO, "text": "x", "ttl_seconds": 43_201 }),
            "invalid_ttl",
        ),
        (
            json!({ "to": TO, "text": "x", "session": uuid::Uuid::nil(), "pool": "a" }),
            "invalid_routing",
        ),
        (
            json!({ "to": TO, "text": "x", "session": uuid::Uuid::nil() }),
            "unknown_session",
        ),
        (json!({ "to": TO, "text": "x", "extra": 1 }), "invalid_body"),
        (json!({ "text": "x" }), "invalid_body"),
    ];
    for (body, code) in cases {
        let (status, b) = h.send(body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {b}");
        assert_eq!(b["error"]["code"], code, "{body}");
    }
    let (status, b) = h
        .call(
            "POST",
            "/v1/messages",
            Some(&h.key),
            &[("idempotency-key", "has space")],
            Some(json!({ "to": TO, "text": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(b["error"]["code"], "invalid_idempotency_key");

    let (status, _) = h
        .call("GET", "/v1/messages/not-a-uuid", Some(&h.key), &[], None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = h
        .call(
            "GET",
            &format!("/v1/messages/{}", uuid::Uuid::new_v4()),
            Some(&h.key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, b) = h.call("GET", "/nope", None, &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(b["error"]["code"], "not_found");

    // Nothing was queued.
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[sqlx::test]
async fn idempotency_key_replays_and_refuses_reuse(db: PgPool) {
    let h = harness(db).await;
    let key = [("idempotency-key", "order-1042")];
    let body = json!({ "to": TO, "text": "order confirmed" });

    let (s1, first) = h
        .call(
            "POST",
            "/v1/messages",
            Some(&h.key),
            &key,
            Some(body.clone()),
        )
        .await;
    assert_eq!(s1, StatusCode::ACCEPTED);
    assert_eq!(first["idempotency_key"], "order-1042");

    // Same key, same request (the number written differently): the same message, 200.
    let same = json!({ "to": "+880 1712 345678", "text": "order confirmed" });
    let (s2, second) = h
        .call("POST", "/v1/messages", Some(&h.key), &key, Some(same))
        .await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(second["id"], first["id"]);

    // Same key, different request: refused.
    let other = json!({ "to": TO, "text": "something else" });
    let (s3, third) = h
        .call("POST", "/v1/messages", Some(&h.key), &key, Some(other))
        .await;
    assert_eq!(s3, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(third["error"]["code"], "idempotency_key_reused");

    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(n, 1);
}

// ---- routing ---------------------------------------------------------------------------------

#[sqlx::test]
async fn proven_not_sent_fails_over_to_another_session(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1", "s2"]).await;
    let (first, second) = (&s[0], &s[1]);
    h.node_send_answers(
        &first.0,
        409,
        json!({ "statusCode": 409, "message": "reloading", "code": "ENGINE_PAGE_RELOADING",
                "retryAfterSeconds": 120 }),
        None,
    )
    .await;
    h.node_send_answers(&second.0, 201, sent("B"), None).await;

    let id = queue(&h, TO).await;
    h.dispatch().await;

    let m = h.message(&id).await;
    assert_eq!(m["status"], "sent", "{m}");
    assert_eq!(m["session"]["id"], second.1.to_string());
    assert_eq!(m["attempts"], 2);
    assert_eq!(h.sends_to(&first.0).await.len(), 1);
    assert_eq!(h.sends_to(&second.0).await.len(), 1);

    // The refusing session cools down for at least the node's retryAfterSeconds.
    let (failures, cooldown) = h.session_row(first.1).await;
    assert_eq!(failures, 1);
    let left = cooldown.unwrap() - time::OffsetDateTime::now_utc();
    assert!(left > time::Duration::seconds(110), "{left}");
}

#[sqlx::test]
async fn ambiguous_outcome_never_moves_to_another_session(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1", "s2"]).await;
    let (first, second) = (&s[0], &s[1]);
    h.node_send_answers(&first.0, 500, err(500, None), Some(1))
        .await;
    h.node_send_answers(
        &first.0,
        409,
        err(409, Some("IDEMPOTENCY_OUTCOME_UNKNOWN")),
        None,
    )
    .await;
    h.node_send_answers(&second.0, 201, sent("B"), None).await;

    let id = queue(&h, TO).await;
    h.dispatch().await;
    let m = h.message(&id).await;
    assert_eq!(m["status"], "queued", "{m}");
    assert!(m["error"].as_str().unwrap().contains("HTTP 500"));

    // Retry: only the pinned session, same key; it answers outcome-unknown.
    h.fast_forward().await;
    h.dispatch().await;
    let m = h.message(&id).await;
    assert_eq!(m["status"], "unknown", "{m}");
    assert_eq!(m["session"]["id"], first.1.to_string());

    let tries = h.sends_to(&first.0).await;
    assert_eq!(tries.len(), 2);
    assert!(tries.iter().all(|(key, _)| *key == format!("mp-{id}")));
    assert!(h.sends_to(&second.0).await.is_empty(), "never failed over");
}

#[sqlx::test]
async fn ambiguous_retry_on_the_same_session_can_succeed(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1", "s2"]).await;
    let first = &s[0];
    h.node_send_answers(&first.0, 409, err(409, None), Some(1))
        .await;
    h.node_send_answers(&first.0, 201, sent("A"), None).await;

    let id = queue(&h, TO).await;
    h.dispatch().await;
    assert_eq!(h.message(&id).await["status"], "queued");

    // While pinned and cooling down, nothing is sent anywhere.
    sqlx::query("UPDATE messages SET next_attempt_at = now()")
        .execute(&h.state.db)
        .await
        .unwrap();
    h.dispatch().await;
    let m = h.message(&id).await;
    assert_eq!(m["status"], "queued");
    assert_eq!(
        m["error"],
        "waiting for the session of an uncertain attempt"
    );
    assert_eq!(h.sends_to(&first.0).await.len(), 1);
    assert!(h.sends_to(&s[1].0).await.is_empty());

    h.fast_forward().await;
    h.dispatch().await;
    let m = h.message(&id).await;
    assert_eq!(m["status"], "sent", "{m}");
    assert_eq!(m["session"]["id"], first.1.to_string());
    let (failures, cooldown) = h.session_row(first.1).await;
    assert_eq!(
        (failures, cooldown),
        (0, None),
        "success resets the session"
    );
}

#[sqlx::test]
async fn a_recipient_sticks_to_its_session(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1", "s2"]).await;
    h.node_send_answers(&s[0].0, 201, sent("A"), None).await;
    h.node_send_answers(&s[1].0, 201, sent("B"), None).await;

    // First message to the recipient goes to the best (lowest id on a tie).
    let a = queue(&h, TO).await;
    h.dispatch().await;
    assert_eq!(h.message(&a).await["session"]["id"], s[0].1.to_string());

    // Another recipient now prefers the less-used second session...
    let b = queue(&h, "8801812345678").await;
    h.dispatch().await;
    assert_eq!(h.message(&b).await["session"]["id"], s[1].1.to_string());

    // ...but the first recipient stays on its own session even though the load is now equal.
    sqlx::query("UPDATE sessions SET last_used_at = now() - interval '1 hour' WHERE id = $1")
        .bind(s[1].1)
        .execute(&h.state.db)
        .await
        .unwrap();
    let c = queue(&h, TO).await;
    h.dispatch().await;
    assert_eq!(h.message(&c).await["session"]["id"], s[0].1.to_string());
}

#[sqlx::test]
async fn the_minute_budget_spreads_load(db: PgPool) {
    let h = harness_with(
        db,
        "[limits]\nper_session_per_minute = 1\nper_session_per_day = 100",
    )
    .await;
    let s = h.ready_sessions(&["s1", "s2"]).await;
    h.node_send_answers(&s[0].0, 201, sent("A"), None).await;
    h.node_send_answers(&s[1].0, 201, sent("B"), None).await;

    let a = queue(&h, TO).await;
    h.dispatch().await;
    // Same recipient: its sticky session is out of budget, so the other one takes it.
    let b = queue(&h, TO).await;
    h.dispatch().await;
    assert_ne!(
        h.message(&a).await["session"]["id"],
        h.message(&b).await["session"]["id"]
    );

    // Both exhausted: the third waits.
    let c = queue(&h, TO).await;
    h.dispatch().await;
    let m = h.message(&c).await;
    assert_eq!(m["status"], "queued");
    assert_eq!(m["error"], "no_healthy_session");
}

#[sqlx::test]
async fn unhealthy_sessions_are_never_used(db: PgPool) {
    let h = harness(db).await;
    h.node_lists(vec![
        remote("qr", "qr_ready", true),
        remote("noengine", "ready", false),
        remote("unassigned", "ready", true),
    ])
    .await;
    h.poll().await;
    h.assign("qr", "default").await;
    h.assign("noengine", "default").await;
    // A ready session in another pool is not a candidate for the default pool.
    h.node_lists(vec![
        remote("qr", "qr_ready", true),
        remote("noengine", "ready", false),
        remote("unassigned", "ready", true),
        remote("vip", "ready", true),
    ])
    .await;
    h.poll().await;
    h.assign("vip", "vip").await;

    let id = queue(&h, TO).await;
    h.dispatch().await;
    let m = h.message(&id).await;
    assert_eq!(m["status"], "queued");
    assert_eq!(m["error"], "no_healthy_session");
    assert!(
        h.node
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method.as_str() == "GET")
    );

    // The sessions view explains why.
    let (status, body) = h.call("GET", "/v1/sessions", Some(&h.key), &[], None).await;
    assert_eq!(status, StatusCode::OK);
    let reasons = |remote_id: &str| -> Vec<String> {
        body["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["remote_id"] == remote_id)
            .map(|s| serde_json::from_value(s["reasons"].clone()).unwrap())
            .unwrap()
    };
    assert_eq!(reasons("qr"), ["status_qr_ready"]);
    assert_eq!(reasons("noengine"), ["engine_not_loaded"]);
    assert!(reasons("vip").is_empty());
    assert_eq!(
        body["sessions"].as_array().unwrap().len(),
        3,
        "unassigned is not listed"
    );
}

#[sqlx::test]
async fn a_session_missing_from_the_node_is_gone(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1"]).await;
    h.node_lists(vec![]).await;
    let report = h.poll().await;
    assert_eq!(report.sessions_gone, 1);
    let (_, body) = h.call("GET", "/v1/sessions", Some(&h.key), &[], None).await;
    assert_eq!(body["sessions"][0]["id"], s[0].1.to_string());
    assert_eq!(body["sessions"][0]["status"], "gone");
    assert_eq!(body["sessions"][0]["eligible"], false);
}

// ---- 400 needs the engine state ---------------------------------------------------------------

#[sqlx::test]
async fn bad_request_without_an_engine_fails_over(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1", "s2"]).await;
    h.node_send_answers(&s[0].0, 400, err(400, None), None)
        .await;
    h.node_session_answers(&s[0].0, remote(&s[0].0, "disconnected", false))
        .await;
    h.node_send_answers(&s[1].0, 201, sent("B"), None).await;

    let id = queue(&h, TO).await;
    h.dispatch().await;
    let m = h.message(&id).await;
    assert_eq!(m["status"], "sent", "{m}");
    assert_eq!(m["session"]["id"], s[1].1.to_string());

    // The engine check recorded the node's answer at once, without waiting for a poll.
    let (status, engine): (String, bool) =
        sqlx::query_as("SELECT status, engine_loaded FROM sessions WHERE id = $1")
            .bind(s[0].1)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!((status.as_str(), engine), ("disconnected", false));
}

#[sqlx::test]
async fn bad_request_with_an_engine_is_rejected(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1", "s2"]).await;
    h.node_send_answers(&s[0].0, 400, err(400, None), None)
        .await;
    h.node_session_answers(&s[0].0, remote(&s[0].0, "ready", true))
        .await;
    h.node_send_answers(&s[1].0, 201, sent("B"), None).await;

    let id = queue(&h, TO).await;
    h.dispatch().await;
    let m = h.message(&id).await;
    assert_eq!(m["status"], "failed", "{m}");
    assert!(m["error"].as_str().unwrap().contains("HTTP 400"));
    assert!(h.sends_to(&s[1].0).await.is_empty());
}

// ---- deadlines and crashed workers ------------------------------------------------------------

#[sqlx::test]
async fn deadlines_end_waiting_messages(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1"]).await;
    h.node_send_answers(&s[0].0, 503, err(503, None), None)
        .await;

    let waiting = queue(&h, TO).await; // no session will take it once s1 is pinned and cooling
    h.dispatch().await;
    assert_eq!(h.message(&waiting).await["status"], "queued");

    // A second message has no session at all (s1 cools down after the 503).
    let never = queue(&h, "8801812345678").await;
    h.dispatch().await;
    assert_eq!(h.message(&never).await["error"], "no_healthy_session");

    sqlx::query(
        "UPDATE messages SET expires_at = now() - interval '1 second', next_attempt_at = now()",
    )
    .execute(&h.state.db)
    .await
    .unwrap();
    h.dispatch().await;
    let pinned = h.message(&waiting).await;
    assert_eq!(pinned["status"], "unknown", "{pinned}");
    let unpinned = h.message(&never).await;
    assert_eq!(unpinned["status"], "failed");
    assert_eq!(unpinned["error"], "expired");
}

#[sqlx::test]
async fn a_taken_over_message_stays_on_its_session(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1", "s2"]).await;
    let (first, second) = (&s[0], &s[1]);
    h.node_send_answers(&first.0, 201, sent("A"), None).await;
    h.node_send_answers(&second.0, 201, sent("B"), None).await;

    // A worker claimed the message, chose the *second* session and crashed (lease expired).
    let id = queue(&h, TO).await;
    sqlx::query(
        "UPDATE messages SET status = 'sending', session_id = $1, attempts = 1, \
                             locked_until = now() - interval '1 second', lease_id = gen_random_uuid()",
    )
    .bind(second.1)
    .execute(&h.state.db)
    .await
    .unwrap();

    h.dispatch().await;
    let m = h.message(&id).await;
    assert_eq!(m["status"], "sent", "{m}");
    assert_eq!(
        m["session"]["id"],
        second.1.to_string(),
        "retried where it may have gone"
    );
    assert!(h.sends_to(&first.0).await.is_empty());
}

#[sqlx::test]
async fn a_lost_lease_cannot_send(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1"]).await;
    h.node_send_answers(&s[0].0, 201, sent("A"), None).await;
    queue(&h, TO).await;

    let now = time::OffsetDateTime::now_utc();
    let mut claimed =
        msgproxy::store::claim_messages(&h.state.db, now, now + time::Duration::minutes(1), 10)
            .await
            .unwrap();
    assert_eq!(claimed.len(), 1);
    // Someone else took it over meanwhile.
    sqlx::query("UPDATE messages SET lease_id = gen_random_uuid()")
        .execute(&h.state.db)
        .await
        .unwrap();
    let m = claimed.pop().unwrap();
    msgproxy::dispatcher::process(&h.state, m).await.unwrap();
    assert!(h.sends_to(&s[0].0).await.is_empty());
}

// ---- webhooks --------------------------------------------------------------------------------

#[sqlx::test]
async fn receipts_advance_status_forward_only(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1"]).await;
    h.node_send_answers(&s[0].0, 201, sent("A"), None).await;
    let id = queue(&h, TO).await;
    h.dispatch().await;
    let provider_id = format!("true_{TO}@c.us_A");

    let ack = |status: &str| {
        json!({
            "event": "message.ack",
            "timestamp": "2026-11-28T10:00:00.000Z",
            "sessionId": "s1",
            "data": { "id": provider_id, "messageId": provider_id, "status": status, "ack": 2 }
        })
    };
    assert_eq!(h.webhook(&ack("delivered"), "k1").await, StatusCode::OK);
    assert_eq!(h.message(&id).await["status"], "delivered");
    assert_eq!(h.webhook(&ack("read"), "k2").await, StatusCode::OK);
    assert_eq!(h.message(&id).await["status"], "read");
    // A late "delivered" does not move it back.
    assert_eq!(h.webhook(&ack("delivered"), "k3").await, StatusCode::OK);
    assert_eq!(h.message(&id).await["status"], "read");
    // A failure after read is ignored too.
    assert_eq!(h.webhook(&ack("failed"), "k4").await, StatusCode::OK);
    assert_eq!(h.message(&id).await["status"], "read");
}

#[sqlx::test]
async fn webhooks_are_verified_and_deduplicated(db: PgPool) {
    let h = harness(db).await;
    h.ready_sessions(&["s1"]).await;
    let event = json!({ "event": "session.status", "sessionId": "s1",
                        "data": { "sessionId": "s1", "status": "disconnected" } });

    // Wrong signature, wrong node.
    let raw = event.to_string();
    let forged = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/v1/hooks/openwa/{}", common::NODE))
        .header(
            "x-openwa-signature",
            common::sign("another-secret-0000", raw.as_bytes()),
        )
        .body(axum::body::Body::from(raw.clone()))
        .unwrap();
    assert_eq!(h.raw(forged).await.0, StatusCode::UNAUTHORIZED);
    let unknown_node = axum::http::Request::builder()
        .method("POST")
        .uri("/v1/hooks/openwa/elsewhere")
        .header(
            "x-openwa-signature",
            common::sign(common::WEBHOOK_SECRET, raw.as_bytes()),
        )
        .body(axum::body::Body::from(raw))
        .unwrap();
    assert_eq!(h.raw(unknown_node).await.0, StatusCode::NOT_FOUND);

    let status = || async {
        let (_, body) = h.call("GET", "/v1/sessions", Some(&h.key), &[], None).await;
        body["sessions"][0]["status"].as_str().unwrap().to_owned()
    };
    assert_eq!(status().await, "ready");
    assert_eq!(h.webhook(&event, "evt-1").await, StatusCode::OK);
    assert_eq!(status().await, "disconnected");

    // A redelivery of the same event is acknowledged and not applied again.
    sqlx::query("UPDATE sessions SET status = 'ready'")
        .execute(&h.state.db)
        .await
        .unwrap();
    assert_eq!(h.webhook(&event, "evt-1").await, StatusCode::OK);
    assert_eq!(status().await, "ready");

    // session.disconnected and unknown events.
    let gone =
        json!({ "event": "session.disconnected", "sessionId": "s1", "data": { "reason": "x" } });
    assert_eq!(h.webhook(&gone, "evt-2").await, StatusCode::OK);
    assert_eq!(status().await, "disconnected");
    let other = json!({ "event": "message.received", "sessionId": "s1", "data": {} });
    assert_eq!(h.webhook(&other, "evt-3").await, StatusCode::OK);
}
