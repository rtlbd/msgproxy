//! Tenant isolation at the front door: rate limits, quotas, the queue cap, duplicate
//! suppression and fair dispatch. Needs `DATABASE_URL`.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use tower::ServiceExt;
use uuid::Uuid;

use common::{Harness, harness, harness_with, plan};
use msgproxy::store::{self, PlanRow};

const TO: &str = "8801712345678";

fn sent(id: &str) -> Value {
    json!({ "messageId": format!("true_{TO}@c.us_{id}"), "timestamp": 1_764_280_000 })
}

async fn post(h: &Harness, key: &str, body: Value) -> (StatusCode, Value) {
    h.call("POST", "/v1/messages", Some(key), &[], Some(body))
        .await
}

fn msg(text: &str) -> Value {
    json!({ "to": TO, "text": text })
}

// ---- rate limiting ---------------------------------------------------------------------------

#[sqlx::test]
async fn a_tenant_over_its_rate_is_refused_and_others_are_not(db: PgPool) {
    let h = harness(db).await;
    h.set_plan(
        h.tenant_id,
        PlanRow {
            requests_per_minute: Some(60),
            burst: Some(3),
            ..plan("tiny")
        },
    )
    .await;
    let (_, quiet_key) = h.tenant("quiet").await;

    // The burst goes through, with the limit visible in the headers.
    for left in ["2", "1", "0"] {
        let (status, headers, body) = h
            .call_full("POST", "/v1/messages", Some(&h.key), &[], Some(msg("hi")))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(headers["x-ratelimit-limit"], "60");
        assert_eq!(headers["x-ratelimit-remaining"], left);
        assert!(headers.contains_key("x-ratelimit-reset"));
    }

    // The next request is refused before it costs anything.
    let (status, headers, body) = h
        .call_full("POST", "/v1/messages", Some(&h.key), &[], Some(msg("hi")))
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "rate_limited");
    assert_eq!(headers["x-ratelimit-remaining"], "0");
    let retry: u64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert_eq!(retry, 1, "one token a second");
    // Reads count too: the limit is per tenant, not per route.
    let (status, _) = h.call("GET", "/v1/sessions", Some(&h.key), &[], None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(h.count("SELECT count(*) FROM messages").await, 3);

    // Another tenant is not touched by this one's flood.
    for _ in 0..20 {
        let (status, body) = post(&h, &quiet_key, msg("hello")).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    }

    // An unknown key is refused as such, never rate limited as somebody else.
    let wrong = format!("mpk_{}", "0".repeat(64));
    let (status, headers, _) = h
        .call_full("GET", "/v1/sessions", Some(&wrong), &[], None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!headers.contains_key("x-ratelimit-limit"));
}

#[sqlx::test]
async fn a_plan_without_a_rate_limit_is_not_limited(db: PgPool) {
    let h = harness(db).await;
    h.set_plan(h.tenant_id, plan("open")).await;
    for _ in 0..50 {
        let (status, headers, _) = h
            .call_full("GET", "/v1/sessions", Some(&h.key), &[], None)
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!headers.contains_key("x-ratelimit-limit"));
    }
}

#[sqlx::test]
async fn new_tenants_start_on_the_default_plan(db: PgPool) {
    let h = harness(db).await;
    let usage = h.get("/v1/usage").await;
    assert_eq!(usage["plan"], "default");
    assert_eq!(usage["rate_limit"]["requests_per_minute"], 3000);
    assert_eq!(usage["rate_limit"]["burst"], 300);
    assert_eq!(usage["messages"]["day"]["limit"], Value::Null);
    assert_eq!(usage["messages"]["month"]["limit"], Value::Null);
    assert_eq!(usage["queue"]["limit"], 10_000);
    assert_eq!(usage["queue"]["waiting"], 0);
}

// ---- quotas ----------------------------------------------------------------------------------

#[sqlx::test]
async fn the_daily_quota_stops_new_messages_until_the_next_day(db: PgPool) {
    let h = harness(db).await;
    h.set_plan(
        h.tenant_id,
        PlanRow {
            messages_per_day: Some(2),
            ..plan("two-a-day")
        },
    )
    .await;
    let key = [("idempotency-key", "first")];
    let (status, first) = h
        .call("POST", "/v1/messages", Some(&h.key), &key, Some(msg("one")))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(post(&h, &h.key, msg("two")).await.0, StatusCode::ACCEPTED);

    let (status, headers, body) = h
        .call_full(
            "POST",
            "/v1/messages",
            Some(&h.key),
            &[],
            Some(msg("three")),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "quota_exceeded");
    assert!(
        body["error"]["message"].as_str().unwrap().contains("day"),
        "{body}"
    );
    let retry: u64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=86_400).contains(&retry), "until midnight UTC: {retry}");

    // The refused message left nothing behind: no row, no count, no audit record.
    assert_eq!(h.count("SELECT count(*) FROM messages").await, 2);
    let usage = h.get("/v1/usage").await;
    assert_eq!(usage["messages"]["day"]["used"], 2);
    assert_eq!(usage["messages"]["day"]["limit"], 2);
    assert_eq!(usage["messages"]["month"]["used"], 2);
    assert_eq!(
        h.audit_actions(Some(h.tenant_id)).await,
        ["message.create", "message.create"]
    );

    // Retrying an accepted request is still answered, quota or not.
    let (status, replay) = h
        .call("POST", "/v1/messages", Some(&h.key), &key, Some(msg("one")))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay["id"], first["id"]);
    assert_eq!(h.get("/v1/usage").await["messages"]["day"]["used"], 2);

    // Reads are not messages.
    h.get("/v1/sessions").await;

    // A new UTC day starts from zero (yesterday's counter stays where it was).
    sqlx::query("UPDATE tenant_usage SET period_start = period_start - 1 WHERE period = 'day'")
        .execute(&h.state.db)
        .await
        .unwrap();
    assert_eq!(post(&h, &h.key, msg("three")).await.0, StatusCode::ACCEPTED);
    let usage = h.get("/v1/usage").await;
    assert_eq!(usage["messages"]["day"]["used"], 1);
    assert_eq!(usage["messages"]["month"]["used"], 3);
}

#[sqlx::test]
async fn the_monthly_quota_is_per_tenant(db: PgPool) {
    let h = harness(db).await;
    h.set_plan(
        h.tenant_id,
        PlanRow {
            messages_per_month: Some(1),
            ..plan("one-a-month")
        },
    )
    .await;
    let (other, other_key) = h.tenant("other").await;

    assert_eq!(post(&h, &h.key, msg("a")).await.0, StatusCode::ACCEPTED);
    let (status, body) = post(&h, &h.key, msg("b")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["code"], "quota_exceeded");
    assert!(body["error"]["message"].as_str().unwrap().contains("month"));

    // The other tenant has its own counters (and the default plan: no quota).
    for _ in 0..3 {
        assert_eq!(post(&h, &other_key, msg("c")).await.0, StatusCode::ACCEPTED);
    }
    let rows: Vec<(Uuid, String, i64)> = sqlx::query_as(
        "SELECT tenant_id, period, messages FROM tenant_usage ORDER BY tenant_id, period",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    let of = |tenant: Uuid, period: &str| {
        rows.iter()
            .find(|(t, p, _)| *t == tenant && p == period)
            .map(|(_, _, n)| *n)
    };
    assert_eq!(of(h.tenant_id, "month"), Some(1));
    assert_eq!(of(h.tenant_id, "day"), Some(1));
    assert_eq!(of(other, "month"), Some(3));

    // A quota of zero suspends sending; raising the plan lifts it at once.
    h.set_plan(
        other,
        PlanRow {
            messages_per_day: Some(0),
            ..plan("suspended")
        },
    )
    .await;
    assert_eq!(
        post(&h, &other_key, msg("d")).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    h.set_plan(other, plan("open")).await;
    assert_eq!(post(&h, &other_key, msg("d")).await.0, StatusCode::ACCEPTED);
}

#[sqlx::test]
async fn concurrent_requests_cannot_overshoot_the_quota(db: PgPool) {
    let h = harness(db).await;
    h.set_plan(
        h.tenant_id,
        PlanRow {
            messages_per_day: Some(5),
            ..plan("five")
        },
    )
    .await;

    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..30 {
        let (app, key) = (h.app.clone(), h.key.clone());
        tasks.spawn(async move {
            let req = Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(msg(&format!("m{i}")).to_string()))
                .unwrap();
            app.oneshot(req).await.unwrap().status()
        });
    }
    let mut accepted = 0;
    let mut refused = 0;
    while let Some(status) = tasks.join_next().await {
        match status.unwrap() {
            StatusCode::ACCEPTED => accepted += 1,
            StatusCode::TOO_MANY_REQUESTS => refused += 1,
            other => panic!("unexpected {other}"),
        }
    }
    assert_eq!((accepted, refused), (5, 25));
    assert_eq!(h.count("SELECT count(*) FROM messages").await, 5);
    assert_eq!(h.get("/v1/usage").await["messages"]["day"]["used"], 5);
    assert_eq!(h.count("SELECT count(*) FROM audit_log").await, 5);
}

// ---- queue cap -------------------------------------------------------------------------------

#[sqlx::test]
async fn the_queue_cap_bounds_what_a_tenant_can_leave_waiting(db: PgPool) {
    let h = harness(db).await;
    h.set_plan(
        h.tenant_id,
        PlanRow {
            max_queued: Some(2),
            ..plan("small-queue")
        },
    )
    .await;
    let (_, other_key) = h.tenant("other").await;

    assert_eq!(post(&h, &h.key, msg("a")).await.0, StatusCode::ACCEPTED);
    assert_eq!(post(&h, &h.key, msg("b")).await.0, StatusCode::ACCEPTED);
    let (status, headers, body) = h
        .call_full("POST", "/v1/messages", Some(&h.key), &[], Some(msg("c")))
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "queue_full");
    assert!(headers.contains_key("retry-after"));
    // Refused: not stored, and not counted against a quota either.
    let usage = h.get("/v1/usage").await;
    assert_eq!(usage["queue"]["waiting"], 2);
    assert_eq!(usage["queue"]["limit"], 2);
    assert_eq!(usage["messages"]["day"]["used"], 2);

    // The cap is per tenant.
    assert_eq!(post(&h, &other_key, msg("x")).await.0, StatusCode::ACCEPTED);

    // Once messages leave the queue there is room again.
    let s = h.ready_sessions(&["s1"]).await;
    h.node_send_answers(&s[0].0, 201, sent("A"), None).await;
    h.dispatch().await;
    assert_eq!(h.get("/v1/usage").await["queue"]["waiting"], 0);
    assert_eq!(post(&h, &h.key, msg("c")).await.0, StatusCode::ACCEPTED);
}

// ---- idempotency and duplicates --------------------------------------------------------------

#[sqlx::test]
async fn concurrent_retries_with_one_idempotency_key_queue_one_message(db: PgPool) {
    let h = harness(db).await;
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..12 {
        let (app, key) = (h.app.clone(), h.key.clone());
        tasks.spawn(async move {
            let req = Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .header("idempotency-key", "order-7")
                .body(Body::from(msg("your order shipped").to_string()))
                .unwrap();
            let res = app.oneshot(req).await.unwrap();
            let status = res.status();
            let replayed = res.headers().contains_key("idempotent-replayed");
            let bytes = http_body_util::BodyExt::collect(res.into_body())
                .await
                .unwrap()
                .to_bytes();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            (status, replayed, body["id"].as_str().unwrap().to_owned())
        });
    }
    let mut created = 0;
    let mut ids = std::collections::HashSet::new();
    while let Some(joined) = tasks.join_next().await {
        let (status, replayed, id) = joined.unwrap();
        match status {
            StatusCode::ACCEPTED => {
                created += 1;
                assert!(!replayed);
            }
            StatusCode::OK => assert!(replayed, "a replay says so"),
            other => panic!("unexpected {other}"),
        }
        ids.insert(id);
    }
    assert_eq!(created, 1, "exactly one request queued the message");
    assert_eq!(ids.len(), 1, "every retry got the same message");
    assert_eq!(h.count("SELECT count(*) FROM messages").await, 1);
    // Only the one that queued it counts against the quota and the audit log.
    assert_eq!(h.get("/v1/usage").await["messages"]["day"]["used"], 1);
    assert_eq!(h.count("SELECT count(*) FROM audit_log").await, 1);
}

#[sqlx::test]
async fn identical_requests_without_a_key_are_separate_messages_by_default(db: PgPool) {
    let h = harness(db).await;
    let (_, a) = post(&h, &h.key, msg("OK")).await;
    let (status, b) = post(&h, &h.key, msg("OK")).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_ne!(a["id"], b["id"]);
    assert_eq!(h.count("SELECT count(*) FROM recent_requests").await, 0);
}

#[sqlx::test]
async fn the_duplicate_window_returns_the_earlier_message(db: PgPool) {
    let h = harness_with(db, "[limits]\ndedupe_window_secs = 60").await;
    let (_, other_key) = h.tenant("other").await;

    let (status, first) = post(&h, &h.key, msg("your code is 4711")).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    // The same request again (the number written differently): the same message, nothing new.
    let again = json!({ "to": "+880 1712-345678", "text": "your code is 4711" });
    let (status, headers, second) = h
        .call_full("POST", "/v1/messages", Some(&h.key), &[], Some(again))
        .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["id"], first["id"]);
    assert_eq!(headers["idempotent-replayed"], "true");
    assert_eq!(h.count("SELECT count(*) FROM messages").await, 1);
    assert_eq!(h.get("/v1/usage").await["messages"]["day"]["used"], 1);

    // Anything that differs is a different message.
    assert_eq!(
        post(&h, &h.key, msg("your code is 4712")).await.0,
        StatusCode::ACCEPTED
    );
    let elsewhere = json!({ "to": "8801812345678", "text": "your code is 4711" });
    assert_eq!(post(&h, &h.key, elsewhere).await.0, StatusCode::ACCEPTED);
    // Another tenant's identical request is its own.
    let (status, theirs) = post(&h, &other_key, msg("your code is 4711")).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_ne!(theirs["id"], first["id"]);

    // A client that sends an Idempotency-Key has said what "the same" means: keys decide.
    for key in ["k1", "k2"] {
        let (status, _) = h
            .call(
                "POST",
                "/v1/messages",
                Some(&h.key),
                &[("idempotency-key", key)],
                Some(msg("your code is 4711")),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    // After the window the same text is a new message.
    sqlx::query("UPDATE recent_requests SET created_at = created_at - interval '61 seconds'")
        .execute(&h.state.db)
        .await
        .unwrap();
    let (status, later) = post(&h, &h.key, msg("your code is 4711")).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_ne!(later["id"], first["id"]);

    // A message that failed was not delivered: sending it again is not a duplicate.
    sqlx::query("UPDATE messages SET status = 'failed' WHERE id = $1")
        .bind(Uuid::parse_str(later["id"].as_str().unwrap()).unwrap())
        .execute(&h.state.db)
        .await
        .unwrap();
    let (status, retry) = post(&h, &h.key, msg("your code is 4711")).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_ne!(retry["id"], later["id"]);
    // ...and that retry now holds the window.
    let (status, dup) = post(&h, &h.key, msg("your code is 4711")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(dup["id"], retry["id"]);
}

#[sqlx::test]
async fn concurrent_identical_requests_inside_the_window_queue_one_message(db: PgPool) {
    let h = harness_with(db, "[limits]\ndedupe_window_secs = 60").await;
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..12 {
        let (app, key) = (h.app.clone(), h.key.clone());
        tasks.spawn(async move {
            let req = Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(msg("double click").to_string()))
                .unwrap();
            app.oneshot(req).await.unwrap().status()
        });
    }
    let mut created = 0;
    while let Some(status) = tasks.join_next().await {
        match status.unwrap() {
            StatusCode::ACCEPTED => created += 1,
            StatusCode::OK => {}
            other => panic!("unexpected {other}"),
        }
    }
    assert_eq!(created, 1);
    assert_eq!(h.count("SELECT count(*) FROM messages").await, 1);
    assert_eq!(h.get("/v1/usage").await["messages"]["day"]["used"], 1);
}

// ---- fair dispatch ---------------------------------------------------------------------------

/// Queues `n` messages for a tenant, directly, each a little newer than the one before.
async fn backlog(h: &Harness, tenant: Uuid, n: i32, age_secs: i32) {
    sqlx::query(
        "INSERT INTO messages (id, tenant_id, request_hash, recipient, body, status, \
                               next_attempt_at, created_at, updated_at, expires_at) \
         SELECT gen_random_uuid(), $1, '\\x00', '8801712345678', 'x', 'queued', \
                now() - make_interval(secs => $3 - g * 0.001), now(), now(), \
                now() + interval '1 hour' \
           FROM generate_series(1, $2) g",
    )
    .bind(tenant)
    .bind(n)
    .bind(f64::from(age_secs))
    .execute(&h.state.db)
    .await
    .unwrap();
}

async fn claim(h: &Harness, limit: i64) -> Vec<store::Claimed> {
    let now = OffsetDateTime::now_utc();
    store::claim_messages(&h.state.db, now, now + time::Duration::minutes(1), limit)
        .await
        .unwrap()
}

#[sqlx::test]
async fn a_backlog_does_not_keep_other_tenants_out_of_a_batch(db: PgPool) {
    let h = harness(db).await;
    let (quiet, _) = h.tenant("quiet").await;
    let (third, _) = h.tenant("third").await;
    // The noisy tenant's 100 messages are all older than everything else.
    backlog(&h, h.tenant_id, 100, 3600).await;
    backlog(&h, quiet, 2, 10).await;
    backlog(&h, third, 1, 5).await;

    let batch = claim(&h, 16).await;
    assert_eq!(batch.len(), 16);
    let of = |tenant: Uuid| batch.iter().filter(|m| m.tenant_id == tenant).count();
    assert_eq!(of(quiet), 2, "both of the quiet tenant's messages made it");
    assert_eq!(of(third), 1);
    assert_eq!(of(h.tenant_id), 13, "the rest of the batch is not wasted");

    // Within a tenant the order is still oldest first.
    let oldest: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM messages WHERE tenant_id = $1 ORDER BY next_attempt_at, id LIMIT 13",
    )
    .bind(h.tenant_id)
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    let mut claimed: Vec<Uuid> = batch
        .iter()
        .filter(|m| m.tenant_id == h.tenant_id)
        .map(|m| m.id)
        .collect();
    let mut expected = oldest.clone();
    claimed.sort();
    expected.sort();
    assert_eq!(claimed, expected);

    // A tenant alone still fills whole batches.
    let batch = claim(&h, 16).await;
    assert_eq!(batch.len(), 16);
    assert!(batch.iter().all(|m| m.tenant_id == h.tenant_id));
}

#[sqlx::test]
async fn many_tenants_share_a_batch_one_message_each_first(db: PgPool) {
    let h = harness(db).await;
    let mut tenants = vec![h.tenant_id];
    for i in 0..5 {
        tenants.push(h.tenant(&format!("t{i}")).await.0);
    }
    for (i, tenant) in tenants.iter().enumerate() {
        backlog(&h, *tenant, 10, 100 * (i as i32 + 1)).await;
    }
    // Six tenants, a batch of four: the four whose oldest message has waited longest get one
    // slot each; nobody gets two before everybody has had one.
    let batch = claim(&h, 4).await;
    let mut got: Vec<Uuid> = batch.iter().map(|m| m.tenant_id).collect();
    got.sort();
    got.dedup();
    assert_eq!(got.len(), 4, "four different tenants");
    assert!(
        !got.contains(&tenants[0]),
        "the newest backlog waits its turn"
    );
    assert!(
        got.contains(&tenants[5]),
        "the longest-waiting tenant is served"
    );

    // A batch of twelve: two each.
    let batch = claim(&h, 12).await;
    for tenant in &tenants {
        let n = batch.iter().filter(|m| m.tenant_id == *tenant).count();
        assert!((1..=3).contains(&n), "{n} for one tenant in a batch of 12");
    }
}

#[sqlx::test]
async fn concurrent_claims_never_take_the_same_message(db: PgPool) {
    let h = harness(db).await;
    let (other, _) = h.tenant("other").await;
    backlog(&h, h.tenant_id, 60, 100).await;
    backlog(&h, other, 20, 50).await;

    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let db = h.state.db.clone();
        tasks.spawn(async move {
            let now = OffsetDateTime::now_utc();
            store::claim_messages(&db, now, now + time::Duration::minutes(1), 16)
                .await
                .unwrap()
        });
    }
    let mut ids = Vec::new();
    let mut leases = Vec::new();
    while let Some(batch) = tasks.join_next().await {
        for m in batch.unwrap() {
            ids.push(m.id);
            leases.push(m.lease_id);
        }
    }
    let claimed = ids.len();
    ids.sort();
    ids.dedup();
    leases.sort();
    leases.dedup();
    assert_eq!(ids.len(), claimed, "no message was claimed twice");
    assert_eq!(leases.len(), claimed, "every claim has its own lease");
    // Everything claimed is marked as such, and nothing else is.
    assert_eq!(
        h.count("SELECT count(*) FROM messages WHERE status = 'sending'")
            .await,
        claimed as i64
    );
    // Eight claims of sixteen cover the eighty messages unless claims skipped each other's rows;
    // whatever is left is still queued and claimable.
    let rest = claim(&h, 100).await;
    assert_eq!(claimed + rest.len(), 80);
}

#[sqlx::test]
async fn a_tenant_with_no_usable_session_does_not_delay_another_tenants_send(db: PgPool) {
    let h = harness(db).await;
    let (quiet, quiet_key) = h.tenant("quiet").await;
    // The noisy tenant has a deep, old backlog and no session at all.
    backlog(&h, h.tenant_id, 200, 3600).await;

    // The quiet tenant has one healthy session and one new message.
    h.node_lists(vec![common::remote("q1", "ready", true)])
        .await;
    h.poll().await;
    store::assign_session(
        &h.state.db,
        common::NODE,
        "q1",
        quiet,
        "default",
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    h.node_send_answers("q1", 201, sent("Q"), None).await;
    let (status, body) = post(&h, &quiet_key, msg("hello")).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    // One dispatcher round is enough: its message is in the very first batch.
    let claimed = msgproxy::dispatcher::dispatch_once(&h.state).await.unwrap();
    assert_eq!(claimed, 16);
    let (status, m) = h
        .call(
            "GET",
            &format!("/v1/messages/{}", body["id"].as_str().unwrap()),
            Some(&quiet_key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(m["status"], "sent", "{m}");
}

// ---- the queue's queries stay cheap however much history a tenant has ------------------------

/// The plan of `sql` with sequential scans switched off, as one text. With them off the
/// planner has to say which index it would use, which is what these tests are about.
async fn plan_of(h: &Harness, sql: &'static str, binds: PlanBinds) -> String {
    let mut tx = h.state.db.begin().await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    let explain = sqlx::AssertSqlSafe(format!("EXPLAIN (COSTS OFF) {sql}"));
    let now = OffsetDateTime::now_utc();
    let query = sqlx::query_scalar::<_, String>(explain);
    let rows = match binds {
        PlanBinds::Waiting(tenant) => query.bind(tenant).bind(10_001_i64),
        PlanBinds::Since(since) => query.bind(since),
        PlanBinds::None => query,
        PlanBinds::ClaimMessages => query
            .bind(now)
            .bind(now + time::Duration::minutes(1))
            .bind(16_i64),
        PlanBinds::ClaimEvents => query
            .bind(now)
            .bind(now + time::Duration::minutes(1))
            .bind(16_i64)
            .bind(4_i64),
        PlanBinds::ListMessages(tenant, recipient) => query
            .bind(tenant)
            .bind(recipient)
            .bind(None::<String>)
            .bind(None::<Uuid>)
            .bind(None::<OffsetDateTime>)
            .bind(None::<OffsetDateTime>)
            .bind(None::<String>)
            .bind(None::<Uuid>)
            .bind(Some(now))
            .bind(20_i32)
            .bind(Some(Uuid::max()))
            .bind(50_i64),
    }
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    rows.join("\n")
}

enum PlanBinds {
    Waiting(Uuid),
    /// The tenant, and the recipient filter.
    ListMessages(Uuid, Option<&'static str>),
    ClaimMessages,
    ClaimEvents,
    /// A time only.
    Since(OffsetDateTime),
    None,
}

#[sqlx::test]
async fn the_queue_cap_and_the_claims_read_only_their_partial_indexes(db: PgPool) {
    let h = harness(db).await;
    // A tenant with history: finished messages far outnumber what is waiting.
    sqlx::query(
        "INSERT INTO messages (id, tenant_id, request_hash, recipient, body, status, \
                               next_attempt_at, created_at, updated_at, expires_at) \
         SELECT gen_random_uuid(), $1, '\\x00', '8801712345678', 'x', 'sent', now(), now(), \
                now(), now() FROM generate_series(1, 3000)",
    )
    .bind(h.tenant_id)
    .execute(&h.state.db)
    .await
    .unwrap();
    backlog(&h, h.tenant_id, 50, 60).await;
    sqlx::query("ANALYZE messages")
        .execute(&h.state.db)
        .await
        .unwrap();

    // The queue cap: one lookup in each partial index, and nothing that grows with history.
    let plan = plan_of(
        &h,
        store::WAITING_BOUNDED_SQL,
        PlanBinds::Waiting(h.tenant_id),
    )
    .await;
    assert!(plan.contains("messages_tenant_due"), "{plan}");
    assert!(plan.contains("messages_tenant_leased"), "{plan}");
    assert!(
        !plan.contains("idempotency"),
        "must not walk the tenant's history:\n{plan}"
    );
    assert!(!plan.contains("messages_pkey"), "{plan}");

    // The fair claim: each tenant's due messages in index order (it can stop after a batch),
    // not a bitmap of the whole backlog that then has to be sorted.
    let plan = plan_of(&h, store::CLAIM_MESSAGES_SQL, PlanBinds::ClaimMessages).await;
    assert!(
        plan.contains("Index Scan using messages_tenant_due"),
        "{plan}"
    );
    assert!(
        plan.contains("Index Scan using messages_tenant_leased"),
        "{plan}"
    );
    assert!(!plan.contains("Bitmap Heap Scan on messages"), "{plan}");

    let plan = plan_of(&h, store::CLAIM_EVENTS_SQL, PlanBinds::ClaimEvents).await;
    assert!(
        plan.contains("Index Scan using tenant_events_due"),
        "{plan}"
    );
    assert!(
        plan.contains("Index Scan using tenant_events_leased"),
        "{plan}"
    );
    assert!(
        !plan.contains("Bitmap Heap Scan on tenant_events"),
        "{plan}"
    );

    // The indexes the tenant-wise ones replaced are gone: left in place, the planner could
    // choose them and walk every tenant's queue to find one tenant's rows.
    let old: Vec<String> = sqlx::query_scalar(
        "SELECT indexname::text FROM pg_indexes \
          WHERE tablename = 'messages' AND indexname IN ('messages_due', 'messages_leased')",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert!(old.is_empty(), "{old:?}");
    assert!(
        store::invalid_indexes(&h.state.db)
            .await
            .unwrap()
            .is_empty()
    );
}

#[sqlx::test]
async fn the_consoles_sends_per_minute_read_only_the_last_minutes(db: PgPool) {
    let h = harness(db).await;
    let since = OffsetDateTime::now_utc() - time::Duration::minutes(60);
    let plan = plan_of(&h, store::SENDS_PER_MINUTE_SQL, PlanBinds::Since(since)).await;
    assert!(plan.contains("message_attempts_started"), "{plan}");
}

#[sqlx::test]
async fn the_newest_restore_is_found_without_reading_the_audit_log(db: PgPool) {
    // Read on every Overview and /metrics: the audit log holds every Console read.
    let h = harness(db).await;
    for sql in [store::LAST_RESTORE_SQL, store::LAST_RESTORE_REVIEW_SQL] {
        let plan = plan_of(&h, sql, PlanBinds::None).await;
        assert!(plan.contains("audit_log_restores"), "{plan}");
    }
}

#[sqlx::test]
async fn a_status_from_a_provider_finds_its_message_through_an_index(db: PgPool) {
    // Meta reports every message several times (sent, delivered, read), up to a thousand
    // statuses in one request. Each must find its message without reading the table.
    let h = harness(db).await;
    let session: Uuid = sqlx::query_scalar(
        "INSERT INTO sessions (id, node, remote_id, tenant_id, status) \
         VALUES (gen_random_uuid(), 'meta-1', '106540352242922', $1, 'ready') RETURNING id",
    )
    .bind(h.tenant_id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO messages (id, tenant_id, request_hash, recipient, body, status, session_id, \
                               provider_message_id, next_attempt_at, created_at, updated_at, \
                               expires_at) \
         SELECT gen_random_uuid(), $1, '\\x00', '8801712345678', 'x', \
                CASE WHEN n % 50 = 0 THEN 'unknown' ELSE 'sent' END, $2, \
                CASE WHEN n % 50 = 0 THEN NULL ELSE 'wamid.' || n END, \
                now(), now(), now(), now() FROM generate_series(1, 20000) n",
    )
    .bind(h.tenant_id)
    .bind(session)
    .execute(&h.state.db)
    .await
    .unwrap();
    sqlx::query("ANALYZE messages")
        .execute(&h.state.db)
        .await
        .unwrap();

    // With the planner left to itself: no setting pushes it towards an index here.
    for own_id in [Some(Uuid::new_v4()), None] {
        let explain = sqlx::AssertSqlSafe(format!(
            "EXPLAIN (COSTS OFF) {}",
            store::APPLY_PROVIDER_STATUS_SQL
        ));
        let plan: Vec<String> = sqlx::query_scalar(explain)
            .bind(session)
            .bind("wamid.777")
            .bind(own_id)
            .bind("delivered")
            .bind(None::<&str>)
            .bind(OffsetDateTime::now_utc())
            .bind(vec!["sent".to_owned()])
            .fetch_all(&h.state.db)
            .await
            .unwrap();
        let plan = plan.join("\n");
        assert!(plan.contains("messages_provider"), "{plan}");
        assert!(!plan.contains("Seq Scan"), "{plan}");
        if own_id.is_some() {
            assert!(plan.contains("messages_pkey"), "{plan}");
        }
    }

    // And it does what it says: by the provider's id, forward only; by msgproxy's own id,
    // only a message whose send was never confirmed, on this session.
    let apply = |provider_id: &'static str, own: Option<Uuid>, status: &'static str| {
        let db = h.state.db.clone();
        async move {
            let mut tx = db.begin().await.unwrap();
            let moved = store::apply_provider_status(
                &mut tx,
                &store::ProviderStatus {
                    session_id: session,
                    provider_message_id: provider_id,
                    message_id: own,
                    status,
                    error: None,
                },
                OffsetDateTime::now_utc(),
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
            moved.len()
        }
    };
    assert_eq!(apply("wamid.777", None, "delivered").await, 1);
    assert_eq!(apply("wamid.777", None, "delivered").await, 0, "once");
    assert_eq!(apply("wamid.777", None, "sent").await, 0, "never backwards");
    assert_eq!(apply("wamid.777", None, "read").await, 1);
    let unconfirmed: Uuid =
        sqlx::query_scalar("SELECT id FROM messages WHERE status = 'unknown' LIMIT 1")
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(apply("wamid.NEW", Some(unconfirmed), "sent").await, 1);
    assert_eq!(
        apply("wamid.OTHER", Some(unconfirmed), "sent").await,
        0,
        "settled once"
    );
    assert_eq!(
        apply("wamid.NEW", None, "delivered").await,
        1,
        "now by the provider's id"
    );
}

#[sqlx::test]
async fn a_text_request_keeps_its_idempotency_across_the_upgrade(db: PgPool) {
    // A message accepted by the release before templates: its request hash was made from
    // `to`, `text`, `session`, `pool` and `ttl_seconds`, and nothing else.
    use sha2::{Digest, Sha256};
    let h = harness(db).await;
    let before = json!({
        "to": "8801712345678", "text": "Your order has shipped", "session": null,
        "pool": "default", "ttl_seconds": 3600,
    });
    let hash = Sha256::digest(serde_json::to_vec(&before).unwrap());
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO messages (id, tenant_id, idempotency_key, request_hash, recipient, body, \
                               status, next_attempt_at, created_at, updated_at, expires_at) \
         VALUES ($1, $2, 'order-1042', $3, '8801712345678', 'Your order has shipped', 'sent', \
                 now(), now(), now(), now() + interval '1 hour')",
    )
    .bind(id)
    .bind(h.tenant_id)
    .bind(hash.as_slice())
    .execute(&h.state.db)
    .await
    .unwrap();
    // The client retries the same request after the upgrade: it gets its message, not a
    // refusal for "a different request", and nothing is sent again.
    let (status, body) = h
        .call(
            "POST",
            "/v1/messages",
            Some(&h.key),
            &[("idempotency-key", "order-1042")],
            Some(json!({ "to": "+880 1712-345678", "text": "Your order has shipped" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], id.to_string());
    assert_eq!(h.count("SELECT count(*) FROM messages").await, 1);

    // One build in between hashed a text request with `"template": null` in it. What it
    // accepted is recognised too; a request that really differs still is not.
    let mut between = before.clone();
    between["template"] = Value::Null;
    between["text"] = json!("Your invoice is ready");
    let hash = Sha256::digest(serde_json::to_vec(&between).unwrap());
    let second = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO messages (id, tenant_id, idempotency_key, request_hash, recipient, body, \
                               status, next_attempt_at, created_at, updated_at, expires_at) \
         VALUES ($1, $2, 'invoice-7', $3, '8801712345678', 'Your invoice is ready', 'sent', \
                 now(), now(), now(), now() + interval '1 hour')",
    )
    .bind(second)
    .bind(h.tenant_id)
    .bind(hash.as_slice())
    .execute(&h.state.db)
    .await
    .unwrap();
    let retry = |text: &'static str| {
        let h = &h;
        async move {
            h.call(
                "POST",
                "/v1/messages",
                Some(&h.key),
                &[("idempotency-key", "invoice-7")],
                Some(json!({ "to": "8801712345678", "text": text })),
            )
            .await
        }
    };
    let (status, body) = retry("Your invoice is ready").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], second.to_string());
    let (status, body) = retry("Something else").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "idempotency_key_reused");
    assert_eq!(h.count("SELECT count(*) FROM messages").await, 2);
}

#[sqlx::test]
async fn an_expired_lease_is_claimed_in_its_tenants_turn(db: PgPool) {
    // The claim reads due messages and expired leases separately; together they still take
    // turns per tenant, oldest first.
    let h = harness(db).await;
    let (other, _) = h.tenant("other").await;
    backlog(&h, h.tenant_id, 30, 600).await;
    backlog(&h, other, 1, 5).await;
    // Two of the other tenant's messages were held by a worker that died.
    sqlx::query(
        "INSERT INTO messages (id, tenant_id, request_hash, recipient, body, status, \
                               next_attempt_at, locked_until, lease_id, created_at, updated_at, \
                               expires_at) \
         SELECT gen_random_uuid(), $1, '\\x00', '8801712345678', 'x', 'sending', \
                now() - interval '1 hour', now() - interval '1 minute', gen_random_uuid(), \
                now(), now(), now() + interval '1 hour' FROM generate_series(1, 2)",
    )
    .bind(other)
    .execute(&h.state.db)
    .await
    .unwrap();
    // And one lease of the noisy tenant is still valid: not claimable.
    sqlx::query(
        "INSERT INTO messages (id, tenant_id, request_hash, recipient, body, status, \
                               next_attempt_at, locked_until, lease_id, created_at, updated_at, \
                               expires_at) \
         VALUES (gen_random_uuid(), $1, '\\x00', '8801712345678', 'x', 'sending', \
                 now() - interval '2 hours', now() + interval '1 minute', gen_random_uuid(), \
                 now(), now(), now() + interval '1 hour')",
    )
    .bind(h.tenant_id)
    .execute(&h.state.db)
    .await
    .unwrap();

    let batch = claim(&h, 8).await;
    assert_eq!(batch.len(), 8);
    let theirs: Vec<&store::Claimed> = batch.iter().filter(|m| m.tenant_id == other).collect();
    assert_eq!(
        theirs.len(),
        3,
        "its queued message and both expired leases"
    );
    assert_eq!(
        theirs.iter().filter(|m| m.prev_status == "sending").count(),
        2,
        "taken over, and known as such"
    );
    assert_eq!(
        batch.iter().filter(|m| m.prev_status == "sending").count(),
        2
    );
    // The live lease was left alone.
    assert_eq!(
        h.count("SELECT count(*) FROM messages WHERE status = 'sending'")
            .await,
        9
    );
}

#[sqlx::test]
async fn the_message_log_reads_a_page_in_index_order(db: PgPool) {
    let h = harness(db).await;
    let (other, _) = h.tenant("other").await;
    // Two tenants with history; the log reads one of them, newest first.
    for tenant in [h.tenant_id, other] {
        sqlx::query(
            "INSERT INTO messages (id, tenant_id, request_hash, recipient, body, status, \
                                   next_attempt_at, created_at, updated_at, expires_at) \
             SELECT gen_random_uuid(), $1, '\\x00', '88017' || lpad((n % 50)::text, 8, '0'), \
                    'x', 'sent', now(), now() - n * interval '1 second', now(), now() \
             FROM generate_series(1, 3000) n",
        )
        .bind(tenant)
        .execute(&h.state.db)
        .await
        .unwrap();
    }
    sqlx::query("ANALYZE messages")
        .execute(&h.state.db)
        .await
        .unwrap();

    // A page of everything: the tenant's index, in its order, with no sort of the history.
    let plan = plan_of(
        &h,
        store::LIST_MESSAGES_SQL,
        PlanBinds::ListMessages(h.tenant_id, None),
    )
    .await;
    assert!(plan.contains("messages_tenant_created"), "{plan}");
    assert!(!plan.contains("Sort"), "{plan}");

    // One recipient: the recipient's index, which reads only that recipient's messages
    // (few enough that the planner may sort them).
    let plan = plan_of(
        &h,
        store::LIST_MESSAGES_SQL,
        PlanBinds::ListMessages(h.tenant_id, Some("8801700000007")),
    )
    .await;
    assert!(plan.contains("messages_tenant_recipient"), "{plan}");
}
