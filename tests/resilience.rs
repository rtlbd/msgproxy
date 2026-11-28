//! Staying safe when things stop: the node circuit breaker, session recovery after a node
//! restart, and graceful shutdown. Needs `DATABASE_URL`.

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

use common::{FixedNode, Harness, harness, harness_custom, harness_with, remote};
use msgproxy::config::RestartSessions;
use msgproxy::server::{self, Stopped};
use msgproxy::state::AppState;
use msgproxy::{dispatcher, store, webhooks};

const TO: &str = "8801712345678";

fn sent(id: &str) -> Value {
    json!({ "messageId": format!("true_{TO}@c.us_{id}"), "timestamp": 1_764_280_000 })
}

async fn queue(h: &Harness, to: &str) -> String {
    let (status, body) = h.send(json!({ "to": to, "text": "hello" })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body["id"].as_str().unwrap().to_owned()
}

/// `(consecutive_failures, circuit open?, trips, seconds until the open period ends)`.
async fn circuit(h: &Harness, node: &str) -> (i32, bool, i32, Option<i64>) {
    let row = store::node_row(&h.state.db, node)
        .await
        .unwrap()
        .expect("the node has a row");
    let left = row
        .circuit_open_until
        .map(|until| (until - OffsetDateTime::now_utc()).whole_seconds());
    (
        row.consecutive_failures,
        row.circuit_opened_at.is_some(),
        row.circuit_trips,
        left,
    )
}

/// Ends the node's open period, so the next poll is the probe.
async fn end_open_period(h: &Harness, node: &str) {
    sqlx::query(
        "UPDATE nodes SET circuit_open_until = now() - interval '1 second' WHERE name = $1",
    )
    .bind(node)
    .execute(&h.state.db)
    .await
    .unwrap();
}

async fn reasons(h: &Harness, remote_id: &str) -> Vec<String> {
    let body = h.get("/v1/sessions").await;
    body["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["remote_id"] == remote_id)
        .map(|s| serde_json::from_value(s["reasons"].clone()).unwrap())
        .unwrap_or_else(|| panic!("no session {remote_id}: {body}"))
}

// ---- circuit breaker -------------------------------------------------------------------------

#[sqlx::test]
async fn failed_polls_open_the_circuit_and_a_good_probe_closes_it(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1"]).await;
    assert_eq!(circuit(&h, common::NODE).await, (0, false, 0, None));

    // The node starts failing. Two failures are not enough (the threshold is three).
    h.node_list_fails(500).await;
    for failures in 1..=2 {
        let report = h.poll().await;
        assert_eq!(report.nodes_failed, 1);
        assert_eq!(circuit(&h, common::NODE).await.0, failures);
        assert!(!circuit(&h, common::NODE).await.1);
    }
    assert!(reasons(&h, "s1").await.is_empty(), "still eligible");

    // The third opens it, for 30 s.
    h.poll().await;
    let (failures, open, trips, left) = circuit(&h, common::NODE).await;
    assert_eq!((failures, open, trips), (3, true, 1));
    assert!((25..=30).contains(&left.unwrap()), "{left:?}");
    assert_eq!(reasons(&h, "s1").await, ["node_circuit_open"]);

    // While it is open nothing is asked of the node: no poll, no send.
    let before = h.node.received_requests().await.unwrap().len();
    let report = h.poll().await;
    assert_eq!((report.nodes_skipped, report.nodes_failed), (1, 0));
    let id = queue(&h, TO).await;
    h.dispatch().await;
    let m = h.message(&id).await;
    assert_eq!(m["status"], "queued");
    assert_eq!(m["error"], "no_healthy_session");
    assert_eq!(m["attempts"], 0);
    assert_eq!(h.node.received_requests().await.unwrap().len(), before);
    assert_eq!(
        circuit(&h, common::NODE).await.0,
        3,
        "a skipped poll counts nothing"
    );

    // The open period ends; the probe fails: open again, for twice as long.
    end_open_period(&h, common::NODE).await;
    let report = h.poll().await;
    assert_eq!((report.nodes_skipped, report.nodes_failed), (0, 1));
    let (_, open, trips, left) = circuit(&h, common::NODE).await;
    assert!(open);
    assert_eq!(trips, 2);
    assert!((55..=60).contains(&left.unwrap()), "{left:?}");

    // The node comes back; the next probe closes the circuit and the message goes out.
    h.node_lists(vec![remote("s1", "ready", true)]).await;
    h.node_send_answers("s1", 201, sent("A"), None).await;
    let report = h.poll().await;
    assert_eq!(report.nodes_skipped, 1, "still inside the open period");
    end_open_period(&h, common::NODE).await;
    let report = h.poll().await;
    assert_eq!(report.nodes_ok, 1);
    assert_eq!(circuit(&h, common::NODE).await, (0, false, 2, None));
    assert!(reasons(&h, "s1").await.is_empty());
    h.fast_forward().await;
    h.dispatch().await;
    let m = h.message(&id).await;
    assert_eq!(m["status"], "sent", "{m}");
    assert_eq!(m["session"]["id"], s[0].1.to_string());

    // Both transitions are in the audit log, as the system's doing.
    let log: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT action, actor_type, target_id FROM audit_log \
         WHERE action LIKE 'node.%' ORDER BY id",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert_eq!(
        log,
        [
            (
                "node.circuit_opened".to_owned(),
                "system".to_owned(),
                Some(common::NODE.to_owned())
            ),
            (
                "node.circuit_closed".to_owned(),
                "system".to_owned(),
                Some(common::NODE.to_owned())
            ),
        ]
    );
}

#[sqlx::test]
async fn one_good_poll_forgets_earlier_failures(db: PgPool) {
    let h = harness(db).await;
    h.ready_sessions(&["s1"]).await;
    for _ in 0..3 {
        h.node_list_fails(503).await;
        h.poll().await;
        h.poll().await;
        assert_eq!(circuit(&h, common::NODE).await.0, 2);
        h.node_lists(vec![remote("s1", "ready", true)]).await;
        h.poll().await;
        assert_eq!(circuit(&h, common::NODE).await, (0, false, 0, None));
    }
}

#[sqlx::test]
async fn refused_connections_open_the_circuit_and_messages_use_another_node(db: PgPool) {
    let mut down = FixedNode::start().await;
    let h = harness_custom(
        db,
        "[circuit_breaker]\nfailure_threshold = 2",
        &[("node-2", down.uri())],
        |_| {},
    )
    .await;
    // Two sessions on the node that is about to die, one on the node that stays.
    common::lists(
        down.server(),
        vec![remote("d1", "ready", true), remote("d2", "ready", true)],
    )
    .await;
    h.node_lists(vec![remote("up", "ready", true)]).await;
    assert_eq!(h.poll().await.nodes_ok, 2);
    let now = OffsetDateTime::now_utc();
    let mut ids = std::collections::HashMap::new();
    for (node, remote_id) in [("node-2", "d1"), ("node-2", "d2"), (common::NODE, "up")] {
        let id = store::assign_session(&h.state.db, node, remote_id, h.tenant_id, "default", now)
            .await
            .unwrap();
        ids.insert(remote_id, id);
    }
    // Make the healthy node's session the last choice, so the dying node is tried first.
    sqlx::query("UPDATE sessions SET consecutive_failures = 1 WHERE id = $1")
        .bind(ids["up"])
        .execute(&h.state.db)
        .await
        .unwrap();
    h.node_send_answers("up", 201, sent("U"), None).await;
    down.stop().await;

    // First message: refused on d1, refused on d2 (the circuit opens), sent through the other
    // node. A refused connection proves nothing was sent, so moving on is safe.
    let first = queue(&h, TO).await;
    h.dispatch().await;
    let m = h.message(&first).await;
    assert_eq!(m["status"], "sent", "{m}");
    assert_eq!(m["session"]["id"], ids["up"].to_string());
    assert_eq!(m["attempts"], 3);
    let (failures, open, trips, _) = circuit(&h, "node-2").await;
    assert_eq!((failures, open, trips), (2, true, 1));
    assert!(!circuit(&h, common::NODE).await.1);
    // What is kept about the refused attempts (and shown to the tenant as the message's
    // `error` while it waits) does not name the node's address.
    let details: Vec<String> =
        sqlx::query_scalar("SELECT detail FROM message_attempts WHERE outcome = 'not_sent'")
            .fetch_all(&h.state.db)
            .await
            .unwrap();
    assert_eq!(details.len(), 2);
    for detail in &details {
        assert!(detail.starts_with("transport:"), "{detail}");
        assert!(
            !detail.contains("http") && !detail.contains("127.0.0.1"),
            "{detail}"
        );
    }

    // From now on the dead node is not even tried.
    let second = queue(&h, "8801812345678").await;
    h.fast_forward().await; // ends the sessions' own cooldowns: only the circuit holds them back
    h.dispatch().await;
    let m = h.message(&second).await;
    assert_eq!(m["status"], "sent", "{m}");
    assert_eq!(m["attempts"], 1, "straight to the healthy node");
    assert!(
        reasons(&h, "d1")
            .await
            .contains(&"node_circuit_open".to_owned())
    );
    assert!(reasons(&h, "up").await.is_empty());
    assert_eq!(circuit(&h, "node-2").await.0, 2, "no further failures");

    // The poller leaves the dead node alone but keeps polling the healthy one.
    let report = h.poll().await;
    assert_eq!((report.nodes_ok, report.nodes_skipped), (1, 1));

    // The node comes back: the probe closes its circuit and its sessions are used again.
    down.restart().await;
    common::lists(
        down.server(),
        vec![remote("d1", "ready", true), remote("d2", "ready", true)],
    )
    .await;
    common::send_answers(down.server(), "d1", 201, sent("D1")).await;
    common::send_answers(down.server(), "d2", 201, sent("D2")).await;
    end_open_period(&h, "node-2").await;
    assert_eq!(h.poll().await.nodes_ok, 2);
    assert!(!circuit(&h, "node-2").await.1);
    h.fast_forward().await;
    assert!(reasons(&h, "d1").await.is_empty());
    assert!(reasons(&h, "d2").await.is_empty());
    // A message for one of its sessions goes through it.
    let (status, body) = h
        .send(json!({ "to": "8801912345678", "text": "hello", "session": ids["d1"] }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    h.dispatch().await;
    let m = h.message(body["id"].as_str().unwrap()).await;
    assert_eq!(m["status"], "sent", "{m}");
    assert_eq!(m["session"]["id"], ids["d1"].to_string());
    assert_eq!(common::sends(down.server(), "d1").await.len(), 1);
}

#[sqlx::test]
async fn a_failing_session_never_opens_the_circuit_for_the_whole_node(db: PgPool) {
    let h = harness_with(db, "[circuit_breaker]\nfailure_threshold = 2").await;
    // Two tenants share the node. One tenant's session answers every send with an error.
    let (other, other_key) = h.tenant("other").await;
    h.node_lists(vec![
        remote("bad", "ready", true),
        remote("good", "ready", true),
    ])
    .await;
    h.poll().await;
    h.assign("bad", "default").await;
    store::assign_session(
        &h.state.db,
        common::NODE,
        "good",
        other,
        "default",
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    h.node_send_answers("good", 201, sent("G"), None).await;

    for status in [500, 502, 503, 504, 408, 429, 401] {
        h.node
            .register(
                Mock::given(method("POST"))
                    .and(path("/api/sessions/bad/messages/send-text"))
                    .respond_with(
                        ResponseTemplate::new(status).set_body_json(json!({ "message": "broken" })),
                    )
                    .up_to_n_times(3),
            )
            .await;
        for i in 0..3 {
            queue(&h, &format!("88017000000{i}{}", status % 10)).await;
        }
        h.fast_forward().await;
        h.dispatch().await;
    }
    assert!(!h.sends_to("bad").await.is_empty());
    // Whatever one session answers, the node's circuit stays closed...
    assert_eq!(circuit(&h, common::NODE).await, (0, false, 0, None));
    // ...and the other tenant's session on the same node keeps working.
    let (status, body) = h
        .call(
            "POST",
            "/v1/messages",
            Some(&other_key),
            &[],
            Some(json!({ "to": TO, "text": "hi" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    h.dispatch().await;
    let (_, m) = h
        .call(
            "GET",
            &format!("/v1/messages/{}", body["id"].as_str().unwrap()),
            Some(&other_key),
            &[],
            None,
        )
        .await;
    assert_eq!(m["status"], "sent", "{m}");
}

#[sqlx::test]
async fn a_pinned_message_waits_out_an_open_circuit_and_never_moves(db: PgPool) {
    let other = FixedNode::start().await;
    let h = harness_custom(db, "", &[("node-2", other.uri())], |_| {}).await;
    h.node_lists(vec![remote("s1", "ready", true)]).await;
    common::lists(other.server(), vec![remote("s2", "ready", true)]).await;
    h.poll().await;
    let s1 = h.assign("s1", "default").await;
    let now = OffsetDateTime::now_utc();
    let s2 = store::assign_session(&h.state.db, "node-2", "s2", h.tenant_id, "default", now)
        .await
        .unwrap();
    // s1 is preferred, and its first answer is uncertain.
    sqlx::query("UPDATE sessions SET consecutive_failures = 1 WHERE id = $1")
        .bind(s2)
        .execute(&h.state.db)
        .await
        .unwrap();
    h.node_send_answers("s1", 500, json!({ "message": "boom" }), Some(1))
        .await;
    h.node_send_answers("s1", 201, sent("A"), None).await;
    common::send_answers(other.server(), "s2", 201, sent("B")).await;

    let id = queue(&h, TO).await;
    h.dispatch().await;
    assert_eq!(h.message(&id).await["status"], "queued");

    // s1's node stops answering: its circuit opens. s2, on the other node, is perfectly fine.
    sqlx::query(
        "UPDATE nodes SET circuit_opened_at = now(), circuit_open_until = now() + interval '1 hour' \
         WHERE name = $1",
    )
    .bind(common::NODE)
    .execute(&h.state.db)
    .await
    .unwrap();
    h.fast_forward().await;
    h.dispatch().await;
    let m = h.message(&id).await;
    assert_eq!(m["status"], "queued", "{m}");
    assert_eq!(
        m["error"],
        "waiting for the session of an uncertain attempt"
    );
    assert_eq!(m["session"]["id"], s1.to_string());
    assert!(
        common::sends(other.server(), "s2").await.is_empty(),
        "an uncertain message must never be sent through another number"
    );
    assert_eq!(
        h.sends_to("s1").await.len(),
        1,
        "and nothing more went to the open node"
    );

    // An unpinned message, meanwhile, simply uses the healthy node.
    let free = queue(&h, "8801812345678").await;
    h.dispatch().await;
    assert_eq!(h.message(&free).await["session"]["id"], s2.to_string());

    // The circuit closes: the pinned message retries its own session with its own key.
    sqlx::query("UPDATE nodes SET circuit_opened_at = NULL, circuit_open_until = NULL")
        .execute(&h.state.db)
        .await
        .unwrap();
    h.fast_forward().await;
    h.dispatch().await;
    let m = h.message(&id).await;
    assert_eq!(m["status"], "sent", "{m}");
    assert_eq!(m["session"]["id"], s1.to_string());
    let tries = h.sends_to("s1").await;
    assert_eq!(tries.len(), 2);
    assert!(tries.iter().all(|(key, _)| *key == format!("mp-{id}")));
    assert_eq!(
        common::sends(other.server(), "s2").await.len(),
        1,
        "only the unpinned one"
    );
}

#[sqlx::test]
async fn concurrent_failures_open_the_circuit_once(db: PgPool) {
    let h = harness(db).await;
    h.ready_sessions(&["s1"]).await;
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..12 {
        let state = h.state.clone();
        tasks.spawn(async move {
            msgproxy::breaker::record_failure(
                &state,
                common::NODE,
                "connection refused",
                false,
                OffsetDateTime::now_utc(),
            )
            .await
            .unwrap()
        });
    }
    let mut opened = 0;
    while let Some(t) = tasks.join_next().await {
        if matches!(t.unwrap(), msgproxy::breaker::Transition::Opened { .. }) {
            opened += 1;
        }
    }
    assert_eq!(opened, 1);
    let (failures, open, trips, left) = circuit(&h, common::NODE).await;
    assert_eq!((failures, open, trips), (12, true, 1));
    assert!(
        left.unwrap() <= 30,
        "a burst of failures does not lengthen the open period"
    );
    assert_eq!(
        h.count("SELECT count(*) FROM audit_log WHERE action = 'node.circuit_opened'")
            .await,
        1
    );
    // Failures of requests that were already on their way do not act as the probe either.
    end_open_period(&h, common::NODE).await;
    let t = msgproxy::breaker::record_failure(
        &h.state,
        common::NODE,
        "late",
        false,
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    assert_eq!(t, msgproxy::breaker::Transition::None);
    assert_eq!(circuit(&h, common::NODE).await.2, 1);
}

// ---- recovery after a node restart -----------------------------------------------------------

fn down(id: &str) -> Value {
    remote(id, "disconnected", false)
}

/// Makes every recovering session's next start request due now.
async fn recovery_due(h: &Harness) {
    sqlx::query(
        "UPDATE sessions SET recovery_next_at = now() WHERE recovery_started_at IS NOT NULL",
    )
    .execute(&h.state.db)
    .await
    .unwrap();
}

async fn recovering(h: &Harness, id: Uuid) -> (bool, i32) {
    sqlx::query_as(
        "SELECT recovery_started_at IS NOT NULL, recovery_attempts FROM sessions WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&h.state.db)
    .await
    .unwrap()
}

#[sqlx::test]
async fn sessions_are_started_again_after_their_node_restarted(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1"]).await;
    let s1 = s[0].1;

    // A message is pinned to s1 (an uncertain attempt) and would wait a long time.
    h.node_send_answers("s1", 500, json!({ "message": "boom" }), Some(1))
        .await;
    let id = queue(&h, TO).await;
    h.dispatch().await;
    sqlx::query("UPDATE messages SET next_attempt_at = now() + interval '1 hour'")
        .execute(&h.state.db)
        .await
        .unwrap();

    // The node goes away (one failed poll is enough to know it was gone)...
    h.node_list_fails(502).await;
    assert_eq!(h.poll().await.nodes_failed, 1);
    // ...and comes back with the session down and no engine, as OpenWA leaves it after a restart.
    h.node_lists(vec![down("s1")]).await;
    h.node_start_answers("s1", 200).await;
    let report = h.poll().await;
    assert_eq!((report.recovery.begun, report.recovery.started), (1, 1));
    assert_eq!(h.starts_of("s1").await, 1);
    assert_eq!(recovering(&h, s1).await, (true, 1));
    let listed = h.get("/v1/sessions").await;
    assert_eq!(listed["sessions"][0]["recovering"], true);
    assert_eq!(listed["sessions"][0]["eligible"], false);

    // Still down on the next polls: msgproxy waits for the retry delay instead of hammering.
    for _ in 0..3 {
        let report = h.poll().await;
        assert_eq!(report.recovery.started, 0);
    }
    assert_eq!(h.starts_of("s1").await, 1);
    // While the engine is coming up nothing is asked either.
    h.node_lists(vec![remote("s1", "initializing", true)]).await;
    recovery_due(&h).await;
    assert_eq!(h.poll().await.recovery.started, 0);
    assert_eq!(h.message(&id).await["status"], "queued");

    // Ready again: recovery is over and the waiting message is due at once.
    h.node_lists(vec![remote("s1", "ready", true)]).await;
    h.node_send_answers("s1", 201, sent("A"), None).await;
    let report = h.poll().await;
    assert_eq!(report.recovery.recovered, 1);
    assert_eq!(recovering(&h, s1).await, (false, 0));
    sqlx::query("UPDATE sessions SET cooldown_until = NULL")
        .execute(&h.state.db)
        .await
        .unwrap();
    h.dispatch().await; // no fast-forward of the message: recovery itself made it due
    let m = h.message(&id).await;
    assert_eq!(m["status"], "sent", "{m}");
    assert_eq!(m["session"]["id"], s1.to_string());
    assert!(
        h.sends_to("s1")
            .await
            .iter()
            .all(|(key, _)| *key == format!("mp-{id}")),
        "the same idempotency key on every attempt"
    );

    let log: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_log WHERE action LIKE 'session.%' AND tenant_id = $1 ORDER BY id",
    )
    .bind(h.tenant_id)
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert_eq!(
        log,
        [
            "session.recovery_started",
            "session.recovery_start",
            "session.recovered"
        ]
    );
}

#[sqlx::test]
async fn only_sessions_that_were_up_before_the_outage_are_started(db: PgPool) {
    let h = harness(db).await;
    // was-up: ready and assigned. never-up: assigned but already disconnected before.
    // unassigned: ready, but msgproxy does not use it. unlinked: ready, then comes back with no
    // phone (logged out).
    h.node_lists(vec![
        remote("was-up", "ready", true),
        down("never-up"),
        remote("unassigned", "ready", true),
        remote("unlinked", "ready", true),
    ])
    .await;
    h.poll().await;
    for id in ["was-up", "never-up", "unlinked"] {
        h.assign(id, "default").await;
    }

    h.node_list_fails(500).await;
    h.poll().await;
    let mut unlinked = down("unlinked");
    unlinked["phone"] = Value::Null;
    h.node_lists(vec![
        down("was-up"),
        down("never-up"),
        down("unassigned"),
        unlinked,
    ])
    .await;
    for id in ["was-up", "never-up", "unassigned", "unlinked"] {
        h.node_start_answers(id, 200).await;
    }
    let report = h.poll().await;
    assert_eq!((report.recovery.begun, report.recovery.started), (1, 1));
    assert_eq!(h.starts_of("was-up").await, 1);
    for id in ["never-up", "unassigned", "unlinked"] {
        assert_eq!(h.starts_of(id).await, 0, "{id} must be left alone");
    }
}

#[sqlx::test]
async fn a_session_that_went_down_before_the_outage_is_not_restarted(db: PgPool) {
    let h = harness(db).await;
    h.ready_sessions(&["stopped", "up"]).await;
    // Somebody stops one session. The node keeps answering, and says so on its next poll.
    h.node_lists(vec![down("stopped"), remote("up", "ready", true)])
        .await;
    assert_eq!(h.poll().await.nodes_ok, 1);
    // Seconds later the node has an outage, and comes back with everything down.
    h.node_list_fails(500).await;
    h.poll().await;
    h.node_lists(vec![down("stopped"), down("up")]).await;
    h.node_start_answers("stopped", 200).await;
    h.node_start_answers("up", 200).await;
    let report = h.poll().await;
    // Only the session the last good poll listed as ready is msgproxy's to bring back. The
    // other was down before the outage, however recently: that was somebody's decision.
    assert_eq!((report.recovery.begun, report.recovery.started), (1, 1));
    assert_eq!(h.starts_of("up").await, 1);
    assert_eq!(h.starts_of("stopped").await, 0);
}

async fn stamps(h: &Harness, remote_id: &str) -> (Option<OffsetDateTime>, Option<OffsetDateTime>) {
    sqlx::query_as(
        "SELECT s.last_ready_at, n.last_polled_at FROM sessions s JOIN nodes n ON n.name = s.node \
          WHERE s.remote_id = $1",
    )
    .bind(remote_id)
    .fetch_one(&h.state.db)
    .await
    .unwrap()
}

fn listed(value: Value) -> msgproxy::openwa::RemoteSession {
    serde_json::from_value(value).unwrap()
}

/// The node has an outage and comes back with `id` down; returns what the poll after it did.
async fn outage_and_return(h: &Harness, id: &str) -> msgproxy::poller::PollReport {
    h.node_list_fails(500).await;
    h.poll().await;
    h.node_lists(vec![down(id)]).await;
    h.node_start_answers(id, 200).await;
    h.poll().await
}

#[sqlx::test]
async fn an_outage_that_spans_the_upgrade_still_brings_its_sessions_back(db: PgPool) {
    let h = harness(db).await;
    h.ready_sessions(&["up"]).await;
    // The node's last good poll was made by the version before this one, which did not record
    // its instant yet. Then the node fails, and this version is deployed while it is down.
    sqlx::query("UPDATE nodes SET last_polled_at = NULL")
        .execute(&h.state.db)
        .await
        .unwrap();
    let report = outage_and_return(&h, "up").await;
    assert_eq!((report.recovery.begun, report.recovery.started), (1, 1));
    assert_eq!(h.starts_of("up").await, 1);
    assert!(stamps(&h, "up").await.1.is_some(), "recorded from now on");
}

#[sqlx::test]
async fn a_poll_that_writes_late_does_not_set_the_stamps_back(db: PgPool) {
    let h = harness(db).await;
    h.ready_sessions(&["up"]).await;
    let (ready_at, polled_at) = stamps(&h, "up").await;
    assert!(ready_at.is_some() && ready_at == polled_at);

    // A second instance began its poll a little earlier and writes its result only now.
    let earlier = ready_at.unwrap() - time::Duration::seconds(3);
    store::upsert_remote_session(
        &h.state.db,
        common::NODE,
        &listed(remote("up", "ready", true)),
        earlier,
    )
    .await
    .unwrap();
    assert_eq!(
        stamps(&h, "up").await,
        (ready_at, polled_at),
        "the session's stamp does not go back behind its node's"
    );
    store::node_poll_succeeded(
        &h.state.db,
        common::NODE,
        earlier,
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    assert_eq!(stamps(&h, "up").await, (ready_at, polled_at));

    // So the session still counts as up at the node's last good poll, and is brought back.
    let report = outage_and_return(&h, "up").await;
    assert_eq!((report.recovery.begun, report.recovery.started), (1, 1));
}

#[sqlx::test]
async fn a_look_at_one_session_between_polls_is_not_a_poll(db: PgPool) {
    let h = harness(db).await;
    h.ready_sessions(&["stopped"]).await;
    let (ready_at, _) = stamps(&h, "stopped").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A poll begins. While it waits for the node, the dispatcher asks the node about this one
    // session (after a refused send) and finds it ready; then somebody stops the session, and
    // the poll's list, which arrives last, says so.
    let poll_began = OffsetDateTime::now_utc();
    tokio::time::sleep(Duration::from_millis(20)).await;
    store::refresh_remote_session(
        &h.state.db,
        common::NODE,
        &listed(remote("stopped", "ready", true)),
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    assert_eq!(
        stamps(&h, "stopped").await.0,
        ready_at,
        "only a poll says what a poll saw"
    );
    h.node_lists(vec![down("stopped")]).await;
    assert_eq!(
        msgproxy::poller::poll_once(&h.state, poll_began)
            .await
            .nodes_ok,
        1
    );

    // The outage that follows is not what stopped it: it is left alone.
    let report = outage_and_return(&h, "stopped").await;
    assert_eq!((report.recovery.begun, report.recovery.started), (0, 0));
    assert_eq!(h.starts_of("stopped").await, 0);
}

/// Makes every write (`on`: `INSERT OR UPDATE`, or `UPDATE`) to the sessions table that
/// matches `condition` fail, as a database in trouble would. Returns the statement that
/// removes the fault again.
async fn fail_session_writes(h: &Harness, on: &str, condition: &str) -> &'static str {
    sqlx::query(
        "CREATE OR REPLACE FUNCTION test_fault() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'injected database fault'; END $$",
    )
    .execute(&h.state.db)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TRIGGER test_fault BEFORE {on} ON sessions \
         FOR EACH ROW WHEN ({condition}) EXECUTE FUNCTION test_fault()"
    )))
    .execute(&h.state.db)
    .await
    .unwrap();
    "DROP TRIGGER test_fault ON sessions"
}

#[sqlx::test]
async fn a_database_error_during_a_poll_is_not_held_against_the_node(db: PgPool) {
    let h = harness_with(db, "[circuit_breaker]\nfailure_threshold = 2").await;
    h.ready_sessions(&["s1"]).await;
    // The node answers every poll; storing its answer is what fails.
    let undo = fail_session_writes(&h, "INSERT OR UPDATE", "NEW.remote_id = 's1'").await;
    for _ in 0..4 {
        let report = h.poll().await;
        assert_eq!(
            (report.nodes_ok, report.nodes_failed),
            (0, 0),
            "neither a good poll nor a failure of the node"
        );
    }
    assert_eq!(circuit(&h, common::NODE).await, (0, false, 0, None));
    assert!(
        reasons(&h, "s1").await.is_empty(),
        "the session stays usable"
    );
    sqlx::query(undo).execute(&h.state.db).await.unwrap();
    assert_eq!(h.poll().await.nodes_ok, 1);
}

#[sqlx::test]
async fn an_outage_is_not_forgotten_when_recovery_could_not_begin(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1"]).await;
    h.node_list_fails(500).await;
    h.poll().await;
    h.node_lists(vec![down("s1")]).await;
    h.node_start_answers("s1", 200).await;

    // The first good poll after the outage hits a database error at the very moment it would
    // put the session into recovery.
    let undo = fail_session_writes(
        &h,
        "UPDATE",
        "NEW.recovery_started_at IS NOT NULL AND OLD.recovery_started_at IS NULL",
    )
    .await;
    let report = h.poll().await;
    assert_eq!((report.nodes_ok, report.recovery.begun), (0, 0));
    assert_eq!(recovering(&h, s[0].1).await, (false, 0));
    let still_failing: bool =
        sqlx::query_scalar("SELECT failing_since IS NOT NULL FROM nodes WHERE name = $1")
            .bind(common::NODE)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert!(
        still_failing,
        "the poll's result was rolled back with what should follow from it"
    );

    // The next poll begins it: the outage was not lost.
    sqlx::query(undo).execute(&h.state.db).await.unwrap();
    let report = h.poll().await;
    assert_eq!(
        (
            report.nodes_ok,
            report.recovery.begun,
            report.recovery.started
        ),
        (1, 1, 1)
    );
    assert_eq!(h.starts_of("s1").await, 1);
}

#[sqlx::test]
async fn an_attempt_is_only_spent_on_a_start_request_that_was_made(db: PgPool) {
    let mut gone = FixedNode::start().await;
    let h = harness_custom(
        db,
        "[recovery]\nstarts_per_poll = 3",
        &[("node-2", gone.uri())],
        |_| {},
    )
    .await;
    common::lists(gone.server(), vec![down("a"), down("b"), down("c")]).await;
    h.poll().await;
    let now = OffsetDateTime::now_utc();
    for id in ["a", "b", "c"] {
        store::assign_session(&h.state.db, "node-2", id, h.tenant_id, "default", now)
            .await
            .unwrap();
    }
    sqlx::query(
        "UPDATE sessions SET recovery_started_at = now(), \
                             recovery_next_at = now() - interval '1 second', \
                             recovery_attempts = 0 WHERE node = 'node-2'",
    )
    .execute(&h.state.db)
    .await
    .unwrap();

    // The node disappears between the poll and the first start request.
    gone.stop().await;
    let node = h.state.nodes.get("node-2").unwrap();
    let client = node.openwa().expect("a gateway node");
    let now = OffsetDateTime::now_utc();
    let report = msgproxy::recovery::after_poll(&h.state, "node-2", client, Vec::new(), now)
        .await
        .unwrap();
    assert_eq!(
        report.started, 1,
        "it stops at the first refused connection"
    );
    let attempts: Vec<i32> = sqlx::query_scalar(
        "SELECT recovery_attempts FROM sessions WHERE node = 'node-2' ORDER BY recovery_attempts",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert_eq!(
        attempts,
        [0, 0, 1],
        "the two that were never tried lost nothing"
    );
    let waiting: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sessions WHERE node = 'node-2' AND recovery_next_at <= now()",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(waiting, 2, "and are due as soon as the node is back");
    assert_eq!(
        circuit(&h, "node-2").await.0,
        1,
        "the refused connection counts for the node"
    );

    // What the tenant can read about it names no address.
    let detail: String = sqlx::query_scalar(
        "SELECT detail::text FROM audit_log WHERE action = 'session.recovery_start'",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert!(detail.contains("could not connect to the node"), "{detail}");
    assert!(
        !detail.contains("http") && !detail.contains("127.0.0.1"),
        "{detail}"
    );
}

#[sqlx::test]
async fn a_database_migrated_by_a_newer_version_is_accepted(db: PgPool) {
    // A newer msgproxy has applied a migration this version does not know. Migrations only
    // add, so this version must still start: an old instance restarting during a rolling
    // upgrade, or a rollback.
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (99990101, 'from a newer version', true, '\\x00', 0)",
    )
    .execute(&db)
    .await
    .unwrap();
    msgproxy::MIGRATOR.run(&db).await.unwrap();
    // A migration this version knows but the database has changed is still refused.
    sqlx::query("UPDATE _sqlx_migrations SET checksum = '\\x00' WHERE version = 2")
        .execute(&db)
        .await
        .unwrap();
    assert!(msgproxy::MIGRATOR.run(&db).await.is_err());
}

#[sqlx::test(migrations = false)]
async fn an_upgrade_stops_before_it_drops_an_index_whose_replacement_is_invalid(db: PgPool) {
    let applied = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM _sqlx_migrations")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let has_index = |name: &'static str| {
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NOT NULL")
                .bind(name)
                .fetch_one(&db)
                .await
                .unwrap()
        }
    };
    let set_valid = |valid: bool| {
        let db = db.clone();
        async move {
            sqlx::query(
                "UPDATE pg_index SET indisvalid = $1 \
                  WHERE indexrelid = 'messages_tenant_due'::regclass",
            )
            .bind(valid)
            .execute(&db)
            .await
            .unwrap();
        }
    };

    // The schema of the release before the old queue indexes are dropped (migrations 1 to 8),
    // where building the index that replaces one of them was interrupted: the index exists,
    // its migration counts as applied, and the planner does not use it.
    let released: Vec<_> = msgproxy::MIGRATOR
        .iter()
        .filter(|m| m.version <= 8)
        .cloned()
        .collect();
    sqlx::migrate::Migrator::with_migrations(released)
        .run(&db)
        .await
        .unwrap();
    assert_eq!(applied().await, 8);
    set_valid(false).await;

    // Migrating on would drop `messages_due`, the only index the queue still has.
    let refused = msgproxy::migrate(&db).await.unwrap_err().to_string();
    assert!(refused.contains("messages_tenant_due"), "{refused}");
    assert!(refused.contains("REINDEX INDEX CONCURRENTLY"), "{refused}");
    assert_eq!(applied().await, 8, "nothing was applied");
    assert!(has_index("messages_due").await, "and nothing was dropped");

    // The operator repairs the index; the upgrade goes through.
    sqlx::query("REINDEX INDEX CONCURRENTLY messages_tenant_due")
        .execute(&db)
        .await
        .unwrap();
    assert!(store::invalid_indexes(&db).await.unwrap().is_empty());
    msgproxy::migrate(&db).await.unwrap();
    assert_eq!(applied().await, msgproxy::MIGRATOR.iter().count() as i64);
    assert!(!has_index("messages_due").await);

    // With nothing left to apply, an invalid index does not stop a start: `serve` warns about
    // it and runs, as before.
    set_valid(false).await;
    msgproxy::migrate(&db).await.unwrap();
    set_valid(true).await;
}

#[sqlx::test]
async fn a_session_that_goes_down_while_its_node_is_fine_is_not_restarted(db: PgPool) {
    let h = harness(db).await;
    h.ready_sessions(&["s1"]).await;
    // No outage: somebody stopped the session, or WhatsApp dropped it. Not msgproxy's call.
    h.node_lists(vec![down("s1")]).await;
    h.node_start_answers("s1", 200).await;
    for _ in 0..3 {
        let report = h.poll().await;
        assert_eq!((report.recovery.begun, report.recovery.started), (0, 0));
    }
    assert_eq!(h.starts_of("s1").await, 0);
}

#[sqlx::test]
async fn recovery_gives_up_after_its_attempts_and_when_a_person_is_needed(db: PgPool) {
    let h = harness_with(db, "[recovery]\nmax_attempts = 2\nstarts_per_poll = 5").await;
    let s = h.ready_sessions(&["stuck", "needs-qr"]).await;
    let id_of = |remote_id: &str| s.iter().find(|(r, _)| r == remote_id).unwrap().1;

    h.node_list_fails(500).await;
    h.poll().await;
    h.node_lists(vec![down("stuck"), down("needs-qr")]).await;
    // The node refuses every start ("already starting", or it is at its session cap).
    h.node_start_answers("stuck", 400).await;
    h.node_start_answers("needs-qr", 400).await;
    let report = h.poll().await;
    assert_eq!((report.recovery.begun, report.recovery.started), (2, 2));

    // One session turns out to need a QR scan: no start request can help.
    h.node_lists(vec![down("stuck"), remote("needs-qr", "qr_ready", true)])
        .await;
    h.node_start_answers("stuck", 400).await;
    h.node_start_answers("needs-qr", 400).await;
    recovery_due(&h).await;
    let report = h.poll().await;
    assert_eq!((report.recovery.abandoned, report.recovery.started), (1, 1));
    assert!(!recovering(&h, id_of("needs-qr")).await.0);

    // The other used its two attempts and is still down: given up, and not picked up again.
    recovery_due(&h).await;
    let report = h.poll().await;
    assert_eq!((report.recovery.abandoned, report.recovery.started), (1, 0));
    assert_eq!(recovering(&h, id_of("stuck")).await, (false, 2));
    for _ in 0..3 {
        assert_eq!(h.poll().await.recovery.started, 0);
    }
    // Three start requests in all: two for the stuck session, one for the other before it
    // turned out to need a person. (The node mock forgets its requests when it is reset, so
    // the audit log is the count.)
    let starts: Vec<(String, i64)> = sqlx::query_as(
        "SELECT target_id, count(*) FROM audit_log WHERE action = 'session.recovery_start' \
         GROUP BY target_id ORDER BY count(*) DESC",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert_eq!(
        starts,
        [
            (id_of("stuck").to_string(), 2),
            (id_of("needs-qr").to_string(), 1)
        ]
    );

    let reasons: Vec<(String, String)> = sqlx::query_as(
        "SELECT target_id, detail->>'reason' FROM audit_log \
         WHERE action = 'session.recovery_abandoned' ORDER BY id",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert_eq!(
        reasons,
        [
            (id_of("needs-qr").to_string(), "status_qr_ready".to_owned()),
            (id_of("stuck").to_string(), "max_attempts".to_owned()),
        ]
    );

    // A later outage is a new chance: the session was seen ready again in between.
    h.node_lists(vec![remote("stuck", "ready", true)]).await;
    h.poll().await;
    h.node_list_fails(500).await;
    h.poll().await;
    h.node_lists(vec![down("stuck")]).await;
    h.node_start_answers("stuck", 200).await;
    let report = h.poll().await;
    assert_eq!((report.recovery.begun, report.recovery.started), (1, 1));
}

#[sqlx::test]
async fn a_session_out_of_attempts_is_never_claimed_for_another_start(db: PgPool) {
    // The claim has its own guard, whatever ran before it: two instances may race, and one of
    // them must not start a session the other has just given up on.
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1"]).await;
    sqlx::query(
        "UPDATE sessions SET status = 'disconnected', engine_loaded = false, \
                             recovery_started_at = now(), recovery_next_at = now(), \
                             recovery_attempts = 5 WHERE id = $1",
    )
    .bind(s[0].1)
    .execute(&h.state.db)
    .await
    .unwrap();
    let claim = |max: i32| {
        let db = h.state.db.clone();
        async move {
            store::claim_recovery_starts(
                &db,
                common::NODE,
                OffsetDateTime::now_utc(),
                max,
                30.0,
                10,
            )
            .await
            .unwrap()
        }
    };
    assert!(claim(5).await.is_empty(), "five of five attempts used");
    // With attempts left it is claimed once; the claim itself schedules the next try, so a
    // second claimer (another instance) gets nothing.
    let first = claim(6).await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].recovery_attempts, 6);
    assert!(
        claim(10).await.is_empty(),
        "not due again until its delay has passed"
    );
    let wait: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM recovery_next_at - now())::float8 FROM sessions WHERE id = $1",
    )
    .bind(s[0].1)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert!(
        (900.0..=960.0).contains(&wait),
        "30 s x 2^5 = 960 s: {wait}"
    );
}

#[sqlx::test]
async fn starts_are_paced_per_poll(db: PgPool) {
    let h = harness(db).await; // starts_per_poll = 2
    let ids = ["a", "b", "c", "d", "e"];
    h.ready_sessions(&ids).await;
    h.node_list_fails(500).await;
    h.poll().await;
    h.node_lists(ids.iter().map(|id| down(id)).collect()).await;
    for id in ids {
        h.node_start_answers(id, 200).await;
    }
    let mut started = Vec::new();
    for _ in 0..3 {
        let report = h.poll().await;
        started.push(report.recovery.started);
    }
    assert_eq!(started, [2, 2, 1], "five sessions, two per poll");
    for id in ids {
        assert_eq!(h.starts_of(id).await, 1, "{id}: started exactly once");
    }
}

#[sqlx::test]
async fn restart_policy_always_and_never(db: PgPool) {
    // "always": a session that is down is started whatever the cause.
    let h = harness_custom(db.clone(), "", &[], |c| {
        c.recovery.restart_sessions = RestartSessions::Always;
    })
    .await;
    h.ready_sessions(&["s1"]).await;
    h.node_lists(vec![down("s1")]).await;
    h.node_start_answers("s1", 200).await;
    let report = h.poll().await;
    assert_eq!((report.recovery.begun, report.recovery.started), (1, 1));
    // After giving up it is not picked up again on every poll.
    sqlx::query("UPDATE sessions SET recovery_attempts = 5, recovery_next_at = now()")
        .execute(&h.state.db)
        .await
        .unwrap();
    assert_eq!(h.poll().await.recovery.abandoned, 1);
    for _ in 0..3 {
        let report = h.poll().await;
        assert_eq!((report.recovery.begun, report.recovery.started), (0, 0));
    }
    assert_eq!(h.starts_of("s1").await, 1);

    // "never": even after an outage, nothing is started.
    let config = {
        let mut c = (*h.state.config).clone();
        c.recovery.restart_sessions = RestartSessions::Never;
        c
    };
    let never = AppState::new(db, config).unwrap();
    h.node_lists(vec![remote("s1", "ready", true)]).await;
    msgproxy::poller::poll_once(&never, OffsetDateTime::now_utc()).await;
    h.node_list_fails(500).await;
    msgproxy::poller::poll_once(&never, OffsetDateTime::now_utc()).await;
    h.node_lists(vec![down("s1")]).await;
    h.node_start_answers("s1", 200).await;
    let report = msgproxy::poller::poll_once(&never, OffsetDateTime::now_utc()).await;
    assert_eq!((report.recovery.begun, report.recovery.started), (0, 0));
    assert_eq!(h.starts_of("s1").await, 0);
}

// ---- graceful shutdown -----------------------------------------------------------------------

/// A running `msgproxy serve`, as `main` runs it.
struct Running {
    base: String,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<anyhow::Result<Stopped>>,
    http: reqwest::Client,
}

async fn serve(state: &AppState) -> Running {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let state = state.clone();
    let task = tokio::spawn(async move {
        server::run(state, listener, async {
            let _ = stopped.await;
        })
        .await
    });
    Running {
        base,
        stop: Some(stop),
        task,
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
    }
}

impl Running {
    async fn status(&self, path: &str) -> u16 {
        self.http
            .get(format!("{}{path}", self.base))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn post_message(&self, key: &str, to: &str) -> (u16, Value) {
        let res = self
            .http
            .post(format!("{}/v1/messages", self.base))
            .bearer_auth(key)
            .header("x-forwarded-for", "203.0.113.50")
            .json(&json!({ "to": to, "text": "hello" }))
            .send()
            .await
            .unwrap();
        let status = res.status().as_u16();
        (status, res.json().await.unwrap_or(Value::Null))
    }
}

/// Waits until `check` holds (it must, soon).
async fn eventually<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..500 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting until {what}");
}

/// The node answers `send-text` for `remote_id` after `delay`.
async fn node_sends_slowly(h: &Harness, remote_id: &str, delay: Duration) {
    Mock::given(method("POST"))
        .and(path(format!(
            "/api/sessions/{remote_id}/messages/send-text"
        )))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(sent("SLOW"))
                .set_delay(delay),
        )
        .mount(&h.node)
        .await;
}

#[sqlx::test]
async fn shutdown_drains_then_finishes_what_is_in_flight(db: PgPool) {
    let h = harness_with(
        db,
        "[shutdown]\ndrain_delay_secs = 1\ngrace_secs = 20\n\
         [dispatcher]\nidle_poll_ms = 20\n[health]\npoll_interval_secs = 1\nstale_after_secs = 30",
    )
    .await;
    h.ready_sessions(&["s1"]).await;
    node_sends_slowly(&h, "s1", Duration::from_millis(2500)).await;
    let mut running = serve(&h.state).await;
    assert_eq!(running.status("/readyz").await, 200);

    // A send is on the wire when the shutdown signal arrives.
    let (status, body) = running.post_message(&h.key, TO).await;
    assert_eq!(status, 202);
    let id = body["id"].as_str().unwrap().to_owned();
    eventually("the node has the send request", || async {
        !h.sends_to("s1").await.is_empty()
    })
    .await;
    running.stop.take().unwrap().send(()).unwrap();

    // Draining: not ready any more, but alive, and still serving what arrives.
    eventually("readiness says draining", || async {
        running.status("/readyz").await == 503
    })
    .await;
    assert_eq!(running.status("/healthz").await, 200);
    let (status, late) = running.post_message(&h.key, "8801812345678").await;
    assert_eq!(
        status, 202,
        "a request during the drain delay is not dropped"
    );

    // The server waits for the send's answer and records it before it stops.
    let stopped = running.task.await.unwrap().unwrap();
    assert_eq!(stopped, Stopped::Clean);
    let m = h.message(&id).await;
    assert_eq!(m["status"], "sent", "{m}");
    assert_eq!(m["provider_message_id"], format!("true_{TO}@c.us_SLOW"));
    let key = format!("mp-{id}");
    let sends = h.sends_to("s1").await;
    assert_eq!(
        sends.iter().filter(|(k, _)| *k == key).count(),
        1,
        "sent once"
    );
    assert_eq!(
        h.count("SELECT count(*) FROM messages WHERE status = 'sending'")
            .await,
        0,
        "nothing is left holding a lease"
    );
    // The late message was accepted durably. Workers keep working through the drain delay, so
    // it was either sent too, or it is queued for the next instance; never half-done.
    let late = h.message(late["id"].as_str().unwrap()).await;
    assert!(
        ["queued", "sent"].contains(&late["status"].as_str().unwrap()),
        "{late}"
    );
    assert!(h.state.shutdown.is_cancelled());
    // The listener is closed.
    assert!(
        running
            .http
            .get(format!("{}/healthz", running.base))
            .send()
            .await
            .is_err()
    );
}

#[sqlx::test]
async fn shutdown_gives_up_after_the_grace_period_and_the_message_stays_safe(db: PgPool) {
    let h = harness_with(
        db.clone(),
        "[shutdown]\ngrace_secs = 1\n[dispatcher]\nidle_poll_ms = 20\nworkers = 1\n\
         [health]\npoll_interval_secs = 1\nstale_after_secs = 30",
    )
    .await;
    let s = h.ready_sessions(&["s1", "s2"]).await;
    // Whichever session takes the message answers far too slowly; the other would be instant.
    for (remote_id, _) in &s {
        node_sends_slowly(&h, remote_id, Duration::from_secs(4)).await;
    }
    let mut running = serve(&h.state).await;
    let (_, body) = running.post_message(&h.key, TO).await;
    let id = body["id"].as_str().unwrap().to_owned();
    eventually("the node has the send request", || async {
        h.node
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.method.as_str() == "POST")
    })
    .await;

    let started = std::time::Instant::now();
    running.stop.take().unwrap().send(()).unwrap();
    let stopped = running.task.await.unwrap().unwrap();
    assert_eq!(stopped, Stopped::Forced);
    assert!(
        started.elapsed() < Duration::from_millis(3500),
        "stopped at the grace period, not at the node's pace: {:?}",
        started.elapsed()
    );

    // The abandoned message still holds its lease and remembers the session it went to.
    let (status, session, pinned): (String, Option<Uuid>, bool) =
        sqlx::query_as("SELECT status, session_id, pinned FROM messages WHERE id = $1")
            .bind(Uuid::parse_str(&id).unwrap())
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(status, "sending");
    let session = session.expect("the session was recorded before the request");
    assert!(!pinned);
    let (tried, other) = if s[0].1 == session {
        (&s[0].0, &s[1].0)
    } else {
        (&s[1].0, &s[0].0)
    };

    // The next instance takes it over when the lease expires, and retries only that session
    // with the same key: the first request may have been delivered.
    h.node.reset().await;
    h.node_lists(vec![
        remote("s1", "ready", true),
        remote("s2", "ready", true),
    ])
    .await;
    h.node_send_answers(tried, 201, sent("AGAIN"), None).await;
    h.node_send_answers(other, 201, sent("WRONG"), None).await;
    sqlx::query("UPDATE messages SET locked_until = now() - interval '1 second'")
        .execute(&h.state.db)
        .await
        .unwrap();
    let next = AppState::new(db, (*h.state.config).clone()).unwrap();
    assert_eq!(dispatcher::dispatch_once(&next).await.unwrap(), 1);
    let m = h.message(&id).await;
    assert_eq!(m["status"], "sent", "{m}");
    assert_eq!(m["session"]["id"], session.to_string());
    let retries = h.sends_to(tried).await;
    assert_eq!(retries.len(), 1);
    assert_eq!(retries[0].0, format!("mp-{id}"));
    assert!(
        h.sends_to(other).await.is_empty(),
        "never through the other number"
    );
}

#[sqlx::test]
async fn a_claimed_message_whose_send_has_not_started_is_released_on_shutdown(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1", "s2"]).await;
    h.node_send_answers("s1", 201, sent("A"), None).await;
    h.node_send_answers("s2", 201, sent("B"), None).await;
    let fresh = queue(&h, TO).await;
    // A second message was taken over from a crashed worker that had chosen the second session.
    let taken_over = queue(&h, "8801812345678").await;
    sqlx::query(
        "UPDATE messages SET status = 'sending', session_id = $2, attempts = 1, \
                             locked_until = now() - interval '1 second', \
                             lease_id = gen_random_uuid() WHERE id = $1",
    )
    .bind(Uuid::parse_str(&taken_over).unwrap())
    .bind(s[1].1)
    .execute(&h.state.db)
    .await
    .unwrap();

    // Shutdown begins between the claim and the send.
    h.state.shutdown.cancel();
    assert_eq!(dispatcher::dispatch_once(&h.state).await.unwrap(), 2);

    // Nothing was sent, and both are back in the queue, due now, with no attempt counted.
    assert!(
        h.node
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method.as_str() == "GET")
    );
    let row = |id: &str| {
        let id = Uuid::parse_str(id).unwrap();
        let db = h.state.db.clone();
        async move {
            sqlx::query_as::<_, (String, i32, bool, Option<Uuid>, bool, bool)>(
                "SELECT status, attempts, pinned, session_id, lease_id IS NULL, \
                        next_attempt_at <= now() FROM messages WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };
    assert_eq!(
        row(&fresh).await,
        ("queued".to_owned(), 0, false, None, true, true)
    );
    // The taken-over message keeps its session and is now pinned to it for good: the crashed
    // worker may have reached the node.
    assert_eq!(
        row(&taken_over).await,
        ("queued".to_owned(), 1, true, Some(s[1].1), true, true)
    );

    // The next instance sends both; the taken-over one only through its own session.
    let next = AppState::new(h.state.db.clone(), (*h.state.config).clone()).unwrap();
    while dispatcher::dispatch_once(&next).await.unwrap() > 0 {}
    assert_eq!(h.message(&fresh).await["status"], "sent");
    let m = h.message(&taken_over).await;
    assert_eq!(m["status"], "sent", "{m}");
    assert_eq!(m["session"]["id"], s[1].1.to_string());
}

#[sqlx::test]
async fn a_claimed_event_whose_delivery_has_not_started_is_released_on_shutdown(db: PgPool) {
    let h = harness(db).await;
    let receiver = common::receiver(200).await;
    h.set_webhook(&h.key, &common::hook_url(&receiver)).await;
    h.ready_sessions(&["s1"]).await;
    h.node_send_answers("s1", 201, sent("A"), None).await;
    queue(&h, TO).await;
    h.dispatch().await;

    h.state.shutdown.cancel();
    assert_eq!(webhooks::deliver_once(&h.state).await.unwrap(), 1);
    assert!(common::deliveries(&receiver).await.is_empty());
    let (status, attempts, unlocked): (String, i32, bool) =
        sqlx::query_as("SELECT status, attempts, lease_id IS NULL FROM tenant_events")
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!((status.as_str(), attempts, unlocked), ("pending", 0, true));

    let next = AppState::new(h.state.db.clone(), (*h.state.config).clone()).unwrap();
    assert_eq!(webhooks::deliver_once(&next).await.unwrap(), 1);
    assert_eq!(common::deliveries(&receiver).await.len(), 1);
}

#[sqlx::test]
async fn the_running_server_records_who_called_from_where(db: PgPool) {
    // One reverse proxy in front: the last X-Forwarded-For entry is the client.
    let h = harness_custom(db, "trusted_proxy_hops = 1", &[], |_| {}).await;
    let mut running = serve(&h.state).await;
    let (status, body) = running.post_message(&h.key, TO).await;
    assert_eq!(status, 202);
    let (ip, target, request_id): (Option<String>, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT ip, target_id, request_id FROM audit_log WHERE action = 'message.create'",
        )
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(ip.as_deref(), Some("203.0.113.50"));
    assert_eq!(target.as_deref(), body["id"].as_str());
    assert!(request_id.is_some_and(|id| Uuid::parse_str(&id).is_ok()));
    running.stop.take().unwrap().send(()).unwrap();
    assert_eq!(running.task.await.unwrap().unwrap(), Stopped::Clean);
}
