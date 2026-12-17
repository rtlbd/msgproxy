//! After restoring the database from a backup (`msgproxy after-restore`): nothing the backup
//! shows as queued or sending is ever sent again. Needs `DATABASE_URL`.

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use common::{Harness, deliveries, harness, hook_url, receiver};
use msgproxy::audit::Actor;
use msgproxy::restore;

const TO: &str = "8801712345678";

fn sent(id: &str) -> Value {
    json!({ "messageId": format!("true_{TO}@c.us_{id}"), "timestamp": 1_764_280_000 })
}

async fn queue(h: &Harness, text: &str) -> String {
    let (status, body) = h.send(json!({ "to": TO, "text": text })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body["id"].as_str().unwrap().to_owned()
}

async fn sends(h: &Harness) -> usize {
    h.sends_to("s1").await.len() + h.sends_to("s2").await.len()
}

async fn login(db: &PgPool) {
    let user = Uuid::new_v4();
    let now = OffsetDateTime::now_utc();
    sqlx::query(
        "INSERT INTO users (id, email, password_hash, name, created_at, password_changed_at) \
         VALUES ($1, 'rahim@example.com', 'x', 'Rahim', $2, $2)",
    )
    .bind(user)
    .bind(now)
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO user_sessions (id, user_id, token_hash, csrf_token, created_at, \
                                    last_seen_at, expires_at) \
         VALUES ($1, $2, $3, 'csrf', $4, $4, $4 + interval '1 day')",
    )
    .bind(Uuid::new_v4())
    .bind(user)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .bind(now)
    .execute(db)
    .await
    .unwrap();
    for (kind, used) in [
        ("reset_password", false),
        ("reset_password", true),
        ("verify_email", false),
    ] {
        sqlx::query(
            "INSERT INTO email_tokens (token_hash, user_id, kind, email, created_at, expires_at, \
                                       used_at) \
             VALUES ($1, $2, $3, 'rahim@example.com', $4, $4 + interval '1 hour', \
                     CASE WHEN $5 THEN $4 END)",
        )
        .bind(Uuid::new_v4().as_bytes().to_vec())
        .bind(user)
        .bind(kind)
        .bind(now)
        .bind(used)
        .execute(db)
        .await
        .unwrap();
    }
}

#[sqlx::test]
async fn after_a_restore_nothing_that_may_have_gone_is_sent_again(db: PgPool) {
    let h = harness(db).await;
    let s = h.ready_sessions(&["s1", "s2"]).await;
    h.node_send_answers("s1", 201, sent("A"), None).await;
    h.node_send_answers("s2", 201, sent("B"), None).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;

    // What the backup holds: a message that was sent, ...
    let done = queue(&h, "sent before the backup").await;
    h.dispatch().await;
    assert_eq!(h.message(&done).await["status"], "sent");
    assert_eq!(h.deliver().await, 1);
    // ... one that was waiting, one waiting for a retry on its session after an uncertain
    // attempt, and one a worker was sending, its lease still running.
    let waiting = queue(&h, "queued").await;
    let pinned = queue(&h, "pinned").await;
    let sending = queue(&h, "sending").await;
    let s1 = s.iter().find(|(id, _)| id == "s1").unwrap().1;
    sqlx::query(
        "UPDATE messages SET pinned = true, session_id = $2, attempts = 1 WHERE id = $1::uuid",
    )
    .bind(&pinned)
    .bind(s1)
    .execute(&h.state.db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE messages SET status = 'sending', session_id = $2, attempts = 1, \
                             lease_id = gen_random_uuid(), \
                             locked_until = now() + interval '1 minute' \
         WHERE id = $1::uuid",
    )
    .bind(&sending)
    .bind(s1)
    .execute(&h.state.db)
    .await
    .unwrap();
    login(&h.state.db).await;
    let before = sends(&h).await;

    let preview = restore::preview(&h.state.db).await.unwrap();
    assert_eq!(
        (preview.messages, preview.tenants, preview.logins),
        (3, 1, 1)
    );
    assert!(preview.last_message.is_some());
    assert_eq!(preview.last_payment, None);
    assert_eq!(
        h.count("SELECT count(*) FROM messages WHERE status = 'unknown'")
            .await,
        0,
        "a preview changes nothing"
    );

    let operator = Actor::Operator {
        user: "restorer".into(),
    };
    let report = restore::settle(&h.state.db, &operator, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert_eq!((report.messages, report.tenants, report.logins), (3, 1, 1));

    for id in [&waiting, &pinned, &sending] {
        let m = h.message(id).await;
        assert_eq!(m["status"], "unknown", "{m}");
        assert_eq!(m["error"], restore::RESTORED, "{m}");
    }
    assert_eq!(h.message(&done).await["status"], "sent", "a sent one stays");

    // The dispatcher, the expiry and time change nothing: none of them is sent again.
    h.fast_forward().await;
    assert_eq!(h.dispatch().await, 0);
    sqlx::query("UPDATE messages SET expires_at = now() - interval '1 second'")
        .execute(&h.state.db)
        .await
        .unwrap();
    assert_eq!(h.dispatch().await, 0);
    assert_eq!(sends(&h).await, before, "no node got another request");

    // The tenant hears of each.
    assert_eq!(h.deliver().await, 3);
    let got = deliveries(&rx).await;
    let unknown: Vec<&str> = got
        .iter()
        .filter(|d| d.header("x-msgproxy-event-type") == "message.unknown")
        .map(|d| d.body["data"]["message"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(unknown.len(), 3);
    for id in [&waiting, &pinned, &sending] {
        assert!(unknown.contains(&id.as_str()), "{id} reported");
    }

    // Every login ends, and every reset link not yet used; a verification link stays.
    assert_eq!(h.count("SELECT count(*) FROM user_sessions").await, 0);
    assert_eq!(
        h.count(
            "SELECT count(*) FROM email_tokens WHERE kind = 'reset_password' AND used_at IS NULL"
        )
        .await,
        0
    );
    assert_eq!(h.count("SELECT count(*) FROM email_tokens").await, 2);

    // The daily counts follow, and the operator's act is in the audit log.
    assert_eq!(
        h.count(
            "SELECT coalesce(sum(messages), 0)::bigint FROM message_stats_daily \
             WHERE status = 'unknown'"
        )
        .await,
        3
    );
    assert!(
        h.audit_actions(None)
            .await
            .contains(&"database.after_restore".to_owned())
    );

    // A second run finds nothing left to do.
    let again = restore::settle(&h.state.db, &operator, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert_eq!((again.messages, again.logins), (0, 0));
}
