//! Data (phase 5): the retention of message texts, workspace exports, deleting a workspace
//! with its grace period, and deleting an account, against a real PostgreSQL.

mod common;

use std::io::Read;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use tower::ServiceExt;
use uuid::Uuid;

use common::browser::*;
use common::{Harness, harness, harness_custom, remote};
use msgproxy::ops::{self, LimitArg, PlanChange, Who};
use msgproxy::{data, deletion, exports, stats, store};

const TO: &str = "8801712345678";
const TEXT: &str = "Your one-time code is 482913. It expires in five minutes.";

// ---- helpers ------------------------------------------------------------------------------------

/// A message of `tenant` accepted `age_days` ago with `status`.
async fn message(
    h: &Harness,
    tenant: Uuid,
    status: &str,
    age_days: i64,
    body: &str,
    template: Option<Value>,
) -> Uuid {
    let id = Uuid::new_v4();
    let at = OffsetDateTime::now_utc() - time::Duration::days(age_days);
    sqlx::query(
        "INSERT INTO messages (id, tenant_id, request_hash, recipient, body, template, status, \
                               next_attempt_at, created_at, updated_at, expires_at) \
         VALUES ($1, $2, '\\x00', $3, $4, $5, $6, $7, $7, $7, $7 + interval '1 hour')",
    )
    .bind(id)
    .bind(tenant)
    .bind(TO)
    .bind(body)
    .bind(template)
    .bind(status)
    .bind(at)
    .execute(&h.state.db)
    .await
    .unwrap();
    id
}

/// An inbound message (`message.received` event) of `tenant`, `age_days` old.
async fn inbound(h: &Harness, tenant: Uuid, status: &str, age_days: i64) -> Uuid {
    let id = Uuid::new_v4();
    let at = OffsetDateTime::now_utc() - time::Duration::days(age_days);
    let payload = json!({
        "id": id, "type": "message.received",
        "data": { "session": { "id": null }, "message": {
            "id": "false_1@c.us_A", "from": TO, "text": "Where is my parcel?",
            "quoted": { "id": "true_1@c.us_B", "text": "Your code is 482913" } } }
    });
    sqlx::query(
        "INSERT INTO tenant_events (id, tenant_id, type, payload, status, next_attempt_at, \
                                    created_at, updated_at) \
         VALUES ($1, $2, 'message.received', $3, $4, $5, $5, $5)",
    )
    .bind(id)
    .bind(tenant)
    .bind(&payload)
    .bind(status)
    .bind(at)
    .execute(&h.state.db)
    .await
    .unwrap();
    id
}

async fn body_of(h: &Harness, id: Uuid) -> (String, Option<Value>, Option<OffsetDateTime>) {
    sqlx::query_as("SELECT body, template, redacted_at FROM messages WHERE id = $1")
        .bind(id)
        .fetch_one(&h.state.db)
        .await
        .unwrap()
}

async fn payload_of(h: &Harness, id: Uuid) -> Value {
    sqlx::query_scalar("SELECT payload FROM tenant_events WHERE id = $1")
        .bind(id)
        .fetch_one(&h.state.db)
        .await
        .unwrap()
}

/// Creates (or changes) a plan with a retention, the way `plan set` does, and puts the tenant
/// on it.
async fn retention_plan(h: &Harness, tenant: Uuid, name: &str, days: Option<i64>) {
    let actor = msgproxy::audit::Actor::Operator {
        user: "root".into(),
    };
    ops::set_plan(
        &h.state.db,
        Who::cli(&actor),
        name,
        &PlanChange {
            retention_days: Some(LimitArg(days)),
            ..PlanChange::default()
        },
    )
    .await
    .unwrap();
    assert!(
        store::set_tenant_plan(&h.state.db, tenant, name)
            .await
            .unwrap()
    );
}

/// The daily counts of `tenant` over the last 60 days, recounted from the messages.
async fn recounted(h: &Harness, tenant: Uuid) -> Vec<(time::Date, String, i64)> {
    let now = OffsetDateTime::now_utc();
    let from = stats::recount_from(now, 60);
    store::recount_message_stats(&h.state.db, from, now)
        .await
        .unwrap()
        .expect("no other recount runs");
    store::daily_stats(&h.state.db, tenant, from, now.date())
        .await
        .unwrap()
}

/// Ana's workspace, made in the App: `(ana, id, base path)`.
async fn workspace(h: &Harness, email: &str, name: &str) -> (Browser, Uuid, String) {
    let owner = member(h, email).await;
    let (status, ws) = create_workspace(h, &owner, name).await;
    assert_eq!(status, StatusCode::CREATED, "{ws}");
    let id = Uuid::parse_str(ws["id"].as_str().unwrap()).unwrap();
    (owner, id, format!("/app/v1/workspaces/{id}"))
}

/// Invites `email` with `role` and has them accept: their browser.
async fn invite(h: &Harness, owner: &Browser, base: &str, email: &str, role: &str) -> Browser {
    let (status, body) = owner
        .post(
            h,
            &format!("{base}/invitations"),
            json!({ "email": email, "role": role }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = token_sent_to(h, email).await;
    let browser = member(h, email).await;
    let (status, body) = browser
        .post(h, "/app/v1/invitations/accept", json!({ "token": token }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    browser
}

/// `GET uri` as `browser`: the status and the raw body.
async fn download(h: &Harness, browser: &Browser, uri: &str) -> (StatusCode, Vec<u8>) {
    let mut req = Request::builder().method("GET").uri(uri);
    if let Some(cookie) = &browser.cookie {
        req = req.header("cookie", format!("mp_session={cookie}"));
    }
    let res = h
        .app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    (
        status,
        res.into_body().collect().await.unwrap().to_bytes().to_vec(),
    )
}

/// The JSON lines of a gzip file.
fn lines(gz: &[u8]) -> Vec<Value> {
    let mut text = String::new();
    flate2::read::GzDecoder::new(gz)
        .read_to_string(&mut text)
        .expect("gzip");
    text.lines()
        .map(|l| serde_json::from_str(l).expect("a JSON line"))
        .collect()
}

fn app_with(extra_data: &str) -> String {
    format!("{}\n[data]\n{extra_data}\n", app_toml(""))
}

// ---- retention ----------------------------------------------------------------------------------

#[sqlx::test]
async fn texts_past_the_plans_retention_are_cleared_only_for_finished_messages(db: PgPool) {
    let h = harness(db).await;
    let t = h.tenant_id;
    retention_plan(&h, t, "small", Some(30)).await;
    let template = json!({ "name": "otp", "language": "en",
                           "components": [{ "type": "body", "parameters": [{ "text": "482913" }] }] });

    let old_sent = message(&h, t, "sent", 40, TEXT, None).await;
    let old_failed = message(&h, t, "failed", 40, TEXT, None).await;
    let old_unknown = message(&h, t, "unknown", 40, TEXT, None).await;
    let old_read = message(&h, t, "read", 40, "", Some(template.clone())).await;
    // Still to be sent: the dispatcher needs their text, however old they are.
    let old_queued = message(&h, t, "queued", 40, TEXT, None).await;
    let old_sending = message(&h, t, "sending", 40, TEXT, None).await;
    let recent = message(&h, t, "delivered", 10, TEXT, None).await;
    sqlx::query(
        "INSERT INTO sessions (id, node, remote_id, tenant_id) VALUES ($1, 'node-1', 'r1', $2)",
    )
    .bind(Uuid::new_v4())
    .bind(t)
    .execute(&h.state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO message_attempts (message_id, session_id, started_at, finished_at, outcome) \
         SELECT $1, id, now(), now(), 'sent' FROM sessions LIMIT 1",
    )
    .bind(old_sent)
    .execute(&h.state.db)
    .await
    .unwrap();
    let old_in = inbound(&h, t, "delivered", 40).await;
    let old_pending_in = inbound(&h, t, "pending", 40).await;
    let recent_in = inbound(&h, t, "delivered", 5).await;

    // Another tenant on a plan that keeps texts forever (`default`: existing plans keep them).
    let (other, _) = h.tenant("other").await;
    let others = message(&h, other, "sent", 400, TEXT, None).await;
    let counts_before = recounted(&h, t).await;

    let report = data::retention_once(&h.state, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert_eq!((report.messages, report.inbound), (4, 1), "{report:?}");
    assert!(!report.budget_spent);

    for id in [old_sent, old_failed, old_unknown] {
        let (body, _, at) = body_of(&h, id).await;
        assert_eq!(body, "", "past retention, finished");
        assert!(at.is_some());
    }
    // A template keeps its name and language, not its parameters.
    let (_, kept, _) = body_of(&h, old_read).await;
    assert_eq!(kept, Some(json!({ "name": "otp", "language": "en" })));
    for id in [old_queued, old_sending, recent, others] {
        let (body, _, at) = body_of(&h, id).await;
        assert_eq!(body, TEXT, "kept");
        assert!(at.is_none());
    }
    let cleared = payload_of(&h, old_in).await;
    assert_eq!(cleared["data"]["message"]["text"], Value::Null);
    assert_eq!(cleared["data"]["message"]["quoted"]["text"], Value::Null);
    assert_eq!(cleared["data"]["message"]["from"], TO, "only the texts go");
    for id in [old_pending_in, recent_in] {
        assert_eq!(
            payload_of(&h, id).await["data"]["message"]["text"],
            "Where is my parcel?"
        );
    }

    // The rest of the message stays: its status, its attempts, its counts.
    let v = h.message(&old_sent.to_string()).await;
    assert_eq!(v["status"], "sent");
    assert_eq!(
        h.count("SELECT count(*) FROM message_attempts").await,
        1,
        "attempts stay"
    );
    assert_eq!(recounted(&h, t).await, counts_before);
    assert!(!counts_before.is_empty());

    // Nothing is left to do: a second run reads nothing.
    let again = data::retention_once(&h.state, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert_eq!((again.messages, again.inbound), (0, 0));
}

#[sqlx::test]
async fn retention_runs_in_bounded_batches_and_instances_share_the_work(db: PgPool) {
    let h = harness_custom(
        db,
        "[data]\nretention_batch = 2\nretention_max_batches = 2\n",
        &[],
        |_| {},
    )
    .await;
    let t = h.tenant_id;
    retention_plan(&h, t, "small", Some(1)).await;
    for _ in 0..10 {
        message(&h, t, "sent", 3, TEXT, None).await;
    }
    let r = data::retention_once(&h.state, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert_eq!(r.messages, 4, "two statements of two");
    assert!(r.budget_spent);

    // Two instances at once: each row is cleared by exactly one of them.
    let now = OffsetDateTime::now_utc();
    let mut total = 0;
    for _ in 0..5 {
        let (a, b) = tokio::join!(
            data::retention_once(&h.state, now),
            data::retention_once(&h.state, now)
        );
        total += a.unwrap().messages + b.unwrap().messages;
    }
    assert_eq!(total, 6);
    assert_eq!(
        h.count("SELECT count(*) FROM messages WHERE body <> ''")
            .await,
        0
    );
}

#[sqlx::test]
async fn retention_reads_only_its_partial_indexes(db: PgPool) {
    let h = harness(db).await;
    // History already cleared, and plenty of it.
    sqlx::query(
        "INSERT INTO messages (id, tenant_id, request_hash, recipient, body, status, \
                               next_attempt_at, created_at, updated_at, expires_at, redacted_at) \
         SELECT gen_random_uuid(), $1, '\\x00', '8801712345678', '', 'sent', now(), now(), \
                now(), now(), now() FROM generate_series(1, 3000)",
    )
    .bind(h.tenant_id)
    .execute(&h.state.db)
    .await
    .unwrap();
    sqlx::query("ANALYZE messages")
        .execute(&h.state.db)
        .await
        .unwrap();
    for (sql, index) in [
        (store::RETENTION_MESSAGES_SQL, "messages_retention"),
        (store::RETENTION_INBOUND_SQL, "tenant_events_retention"),
    ] {
        let mut tx = h.state.db.begin().await.unwrap();
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await
            .unwrap();
        let plan: Vec<String> =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("EXPLAIN (COSTS OFF) {sql}")))
                .bind(h.tenant_id)
                .bind(OffsetDateTime::now_utc())
                .bind(100_i64)
                .fetch_all(&mut *tx)
                .await
                .unwrap();
        let plan = plan.join("\n");
        assert!(
            plan.contains(&format!("Index Scan using {index}")),
            "{plan}"
        );
        assert!(!plan.contains("Bitmap"), "{plan}");
    }
}

#[sqlx::test]
async fn a_plans_retention_is_set_as_its_other_limits_are(db: PgPool) {
    let h = harness(db).await;
    let actor = msgproxy::audit::Actor::Operator {
        user: "root".into(),
    };
    let set = |days: Option<LimitArg>| {
        let h = &h;
        let actor = &actor;
        async move {
            ops::set_plan(
                &h.state.db,
                Who::cli(actor),
                "team",
                &PlanChange {
                    retention_days: days,
                    ..PlanChange::default()
                },
            )
            .await
        }
    };
    let retention = || async {
        store::plan_retention(&h.state.db, "team")
            .await
            .unwrap()
            .unwrap()
    };
    // A new plan keeps texts 90 days; the plans there before keep them forever.
    set(None).await.unwrap();
    assert_eq!(retention().await, Some(90));
    assert_eq!(
        store::plan_retention(&h.state.db, "default").await.unwrap(),
        Some(None)
    );
    set(Some(LimitArg(Some(30)))).await.unwrap();
    assert_eq!(retention().await, Some(30));
    // Not given: kept.
    set(None).await.unwrap();
    assert_eq!(retention().await, Some(30));
    set(Some(LimitArg(None))).await.unwrap();
    assert_eq!(retention().await, None);
    for bad in [0, 3_651] {
        let e = set(Some(LimitArg(Some(bad)))).await.unwrap_err();
        assert!(e.to_string().contains("retention"), "{e}");
    }
    let (_, _, detail): (String, String, Value) = sqlx::query_as(
        "SELECT action, target_id, detail FROM audit_log WHERE action = 'plan.set' \
         ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(detail["retention_days"], Value::Null);
}

// ---- exports ------------------------------------------------------------------------------------

#[sqlx::test]
async fn an_export_holds_the_workspaces_data_and_only_its_owner_and_admins_get_it(db: PgPool) {
    let h = harness_with_app(db, "").await;
    let (ana, ws, base) = workspace(&h, "ana@example.com", "acme-ltd").await;
    let admin = invite(&h, &ana, &base, "adi@example.com", "admin").await;
    let dev = invite(&h, &ana, &base, "dev@example.com", "developer").await;
    let (bob, other, _) = workspace(&h, "bob@example.com", "bobs").await;
    let mine = message(&h, ws, "delivered", 2, TEXT, None).await;
    message(&h, other, "sent", 2, "SECRET OF BOB", None).await;

    // Only the owner asks for one.
    for (who, code) in [
        (&admin, StatusCode::FORBIDDEN),
        (&dev, StatusCode::FORBIDDEN),
    ] {
        let (status, body) = who.post(&h, &format!("{base}/exports"), json!({})).await;
        assert_eq!(status, code, "{body}");
    }
    let (status, body) = bob.post(&h, &format!("{base}/exports"), json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, export) = ana.post(&h, &format!("{base}/exports"), json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{export}");
    assert_eq!(export["status"], "queued");
    let id = export["id"].as_str().unwrap().to_owned();
    let (status, body) = ana.post(&h, &format!("{base}/exports"), json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "export_running");

    // Admins read the data page; developers do not.
    let (status, page) = admin.get(&h, &format!("{base}/data")).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["exports"][0]["id"], id.as_str());
    assert_eq!(page["retention_days"], Value::Null);
    assert_eq!(page["deletion"], Value::Null);
    let (status, _) = dev.get(&h, &format!("{base}/data")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let file = format!("{base}/exports/{id}/download");
    let (status, _) = download(&h, &ana, &file).await;
    assert_eq!(status, StatusCode::CONFLICT, "not built yet");

    assert!(exports::build_once(&h.state).await.unwrap());
    assert!(!exports::build_once(&h.state).await.unwrap(), "one only");
    let (_, export) = ana.get(&h, &format!("{base}/exports/{id}")).await;
    assert_eq!(export["status"], "ready", "{export}");
    assert_eq!(export["counts"]["messages"], 1);
    assert_eq!(export["counts"]["truncated"], false);

    // The link goes to the owner who asked, and carries no secret.
    let (subject, body) = emails_to(&h, "ana@example.com").await.pop().unwrap();
    assert_eq!(subject, "The export of Acme Ltd is ready");
    assert!(
        body.contains(&format!("{APP_URL}/w/{ws}/data?export={id}")),
        "{body}"
    );

    let (status, gz) = download(&h, &admin, &file).await;
    assert_eq!(status, StatusCode::OK);
    let rows = lines(&gz);
    assert_eq!(rows[0]["type"], "export");
    assert_eq!(rows[0]["workspace"]["name"], "acme-ltd");
    let messages: Vec<&Value> = rows.iter().filter(|r| r["type"] == "message").collect();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["id"], mine.to_string());
    assert_eq!(messages[0]["text"], TEXT);
    assert_eq!(messages[0]["status"], "delivered");
    let actions: Vec<&str> = rows
        .iter()
        .filter(|r| r["type"] == "audit")
        .map(|r| r["action"].as_str().unwrap())
        .collect();
    assert!(actions.contains(&"workspace.create"), "{actions:?}");
    assert!(actions.contains(&"export.request"), "{actions:?}");
    let text = String::from_utf8_lossy(&serde_json::to_vec(&rows).unwrap()).into_owned();
    assert!(!text.contains("SECRET OF BOB"), "another workspace's data");

    // Developers and other workspaces get nothing.
    assert_eq!(download(&h, &dev, &file).await.0, StatusCode::FORBIDDEN);
    assert_eq!(download(&h, &bob, &file).await.0, StatusCode::NOT_FOUND);
    let foreign = format!("/app/v1/workspaces/{other}/exports/{id}/download");
    assert_eq!(download(&h, &bob, &foreign).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        h.count("SELECT count(*) FROM audit_log WHERE action = 'export.download'")
            .await,
        1
    );

    // After its time it is gone.
    sqlx::query("UPDATE exports SET expires_at = now() - interval '1 second'")
        .execute(&h.state.db)
        .await
        .unwrap();
    let (status, _) = download(&h, &ana, &file).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        exports::expire(&h.state, OffsetDateTime::now_utc())
            .await
            .unwrap(),
        1
    );
    let (_, export) = ana.get(&h, &format!("{base}/exports/{id}")).await;
    assert_eq!(export["status"], "expired");
    assert_eq!(
        h.count("SELECT count(*) FROM exports WHERE data IS NOT NULL")
            .await,
        0
    );
    // A new one can be asked for.
    let (status, _) = ana.post(&h, &format!("{base}/exports"), json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

async fn harness_with_app(db: PgPool, extra_data: &str) -> Harness {
    harness_custom(db, &app_with(extra_data), &[], |_| {}).await
}

#[sqlx::test]
async fn exports_in_a_directory_are_files_deleted_when_they_expire(db: PgPool) {
    let dir = std::env::temp_dir().join(format!("msgproxy-exports-{}", Uuid::new_v4()));
    let h = harness_with_app(db, &format!("export_dir = {:?}", dir.to_str().unwrap())).await;
    let (ana, ws, base) = workspace(&h, "ana@example.com", "acme-ltd").await;
    message(&h, ws, "sent", 1, TEXT, None).await;
    let (_, export) = ana.post(&h, &format!("{base}/exports"), json!({})).await;
    let id = Uuid::parse_str(export["id"].as_str().unwrap()).unwrap();
    assert!(exports::build_once(&h.state).await.unwrap());
    let path = dir.join(exports::file_name(id));
    assert!(path.exists());
    assert_eq!(
        h.count("SELECT count(*) FROM exports WHERE data IS NULL AND path IS NOT NULL")
            .await,
        1
    );
    let (status, gz) = download(&h, &ana, &format!("{base}/exports/{id}/download")).await;
    assert_eq!(status, StatusCode::OK);
    // The header, the message, and the audit records workspace.create and export.request.
    assert_eq!(lines(&gz).len(), 4);
    sqlx::query("UPDATE exports SET expires_at = now() - interval '1 second'")
        .execute(&h.state.db)
        .await
        .unwrap();
    exports::expire(&h.state, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert!(!path.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- deleting a workspace -----------------------------------------------------------------------

/// Puts `ids` on the test node, ready.
async fn ready_on_node(h: &Harness, ids: &[&str]) {
    h.node_lists(ids.iter().map(|id| remote(id, "ready", true)).collect())
        .await;
    h.poll().await;
}

/// A ready number of the test node given to the workspace; `self_service`: as if the
/// workspace had created it.
async fn number(h: &Harness, remote_id: &str, workspace: Uuid, self_service: bool) -> Uuid {
    store::assign_session(
        &h.state.db,
        common::NODE,
        remote_id,
        workspace,
        "default",
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    let id: Uuid = sqlx::query_scalar("SELECT id FROM sessions WHERE remote_id = $1")
        .bind(remote_id)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET self_service = $2 WHERE id = $1")
        .bind(id)
        .bind(self_service)
        .execute(&h.state.db)
        .await
        .unwrap();
    id
}

async fn status_of(h: &Harness, tenant: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT status FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_optional(&h.state.db)
        .await
        .unwrap()
}

#[sqlx::test]
async fn the_owner_deletes_a_workspace_it_stops_at_once_and_can_be_cancelled(db: PgPool) {
    let h = harness_with_app(db, "").await;
    let (ana, ws, base) = workspace(&h, "ana@example.com", "acme-ltd").await;
    let admin = invite(&h, &ana, &base, "adi@example.com", "admin").await;
    ready_on_node(&h, &["s1", "s2"]).await;
    let created = number(&h, "s1", ws, true).await;
    let assigned = number(&h, "s2", ws, false).await;
    let (status, key) = admin
        .post(&h, &format!("{base}/keys"), json!({ "name": "shop" }))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{key}");
    let key = key["key"].as_str().unwrap().to_owned();
    let send = || async {
        h.call(
            "POST",
            "/v1/messages",
            Some(&key),
            &[],
            Some(json!({ "to": TO, "text": TEXT })),
        )
        .await
    };
    assert_eq!(send().await.0, StatusCode::ACCEPTED);

    // The owner only, with the workspace's name typed again.
    let uri = format!("{base}/deletion");
    let (status, _) = admin.post(&h, &uri, json!({ "confirm": "acme-ltd" })).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = ana.post(&h, &uri, json!({ "confirm": "acme" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "confirmation");
    let before = OffsetDateTime::now_utc();
    let (status, body) = ana.post(&h, &uri, json!({ "confirm": "acme-ltd" })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["numbers_deleted"], 1);
    assert_eq!(body["numbers_unassigned"], 1);
    let purge_at = OffsetDateTime::parse(
        body["deletion"]["purge_at"].as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    let grace = purge_at - before;
    assert!(
        grace > time::Duration::days(7) - time::Duration::minutes(1),
        "{grace}"
    );
    assert!(
        grace <= time::Duration::days(7) + time::Duration::minutes(1),
        "{grace}"
    );
    assert_eq!(status_of(&h, ws).await.as_deref(), Some("deleting"));
    let (status, again) = ana.post(&h, &uri, json!({ "confirm": "acme-ltd" })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");

    // Nothing is sent any more: new messages are refused, the numbers are given up (the one
    // the workspace created is deleted on its node by the poller).
    let (status, body) = send().await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "workspace_deleting");
    let rows: Vec<(Uuid, Option<Uuid>, bool)> = sqlx::query_as(
        "SELECT id, tenant_id, delete_requested_at IS NOT NULL FROM sessions ORDER BY remote_id",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert_eq!(rows, vec![(created, None, true), (assigned, None, false)]);
    // Nothing changes either, through the API as in the App, but reading and exporting work.
    let (status, body) = h
        .call(
            "PUT",
            "/v1/webhook",
            Some(&key),
            &[],
            Some(json!({ "url": "https://hooks.example.com/in" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "workspace_deleting");
    let (status, _) = h.call("GET", "/v1/webhook", Some(&key), &[], None).await;
    assert_ne!(status, StatusCode::CONFLICT, "reading works");
    let (status, body) = admin
        .post(&h, &format!("{base}/keys"), json!({ "name": "more" }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "workspace_deleting");
    let (status, _) = admin.get(&h, &format!("{base}/messages")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = ana.post(&h, &format!("{base}/exports"), json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (_, page) = admin.get(&h, &base).await;
    assert_eq!(page["status"], "deleting");
    assert!(page["purge_at"].is_string());
    let (subject, mail) = emails_to(&h, "ana@example.com").await.pop().unwrap();
    assert_eq!(subject, "Acme Ltd is being deleted");
    assert!(mail.contains(&format!("{APP_URL}/w/{ws}/data")));
    assert!(
        h.audit_actions(Some(ws))
            .await
            .contains(&"workspace.delete".to_owned())
    );

    // Before the grace period ends the purge leaves it alone.
    let r = deletion::purge_due(&h.state, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert_eq!(r, deletion::PurgeReport::default());

    // The owner cancels: it is as it was, but for its numbers.
    let (status, body) = admin.send(&h, "DELETE", &uri, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = ana.send(&h, "DELETE", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "active");
    assert_eq!(send().await.0, StatusCode::ACCEPTED);
    let (status, _) = admin
        .post(&h, &format!("{base}/keys"), json!({ "name": "more" }))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = ana.send(&h, "DELETE", &uri, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "not_deleting");
    let (subject, _) = emails_to(&h, "ana@example.com").await.pop().unwrap();
    assert_eq!(subject, "Acme Ltd will not be deleted");
    assert!(
        h.audit_actions(Some(ws))
            .await
            .contains(&"workspace.delete_cancel".to_owned())
    );
}

#[sqlx::test]
async fn a_suspended_workspace_deleted_and_cancelled_is_suspended_again(db: PgPool) {
    let h = harness_with_app(db, "").await;
    let (ana, ws, base) = workspace(&h, "ana@example.com", "acme-ltd").await;
    let actor = msgproxy::audit::Actor::Operator {
        user: "root".into(),
    };
    ops::set_tenant_suspended(&h.state.db, Who::cli(&actor), ws, true, Some("abuse"))
        .await
        .unwrap();
    let uri = format!("{base}/deletion");
    let (status, _) = ana.post(&h, &uri, json!({ "confirm": "acme-ltd" })).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    // An operator cannot reinstate it behind the deletion's back.
    let e = ops::set_tenant_suspended(&h.state.db, Who::cli(&actor), ws, false, None)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("deleted"), "{e}");
    let (status, _) = ana.send(&h, "DELETE", &uri, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, reason): (String, Option<String>) =
        sqlx::query_as("SELECT status, status_reason FROM tenants WHERE id = $1")
            .bind(ws)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(
        (status.as_str(), reason.as_deref()),
        ("suspended", Some("abuse"))
    );
}

/// Gives the tenant an invoice, a payment and a refund, as billing would.
async fn billing_records(h: &Harness, tenant: Uuid) {
    let invoice = Uuid::new_v4();
    let payment = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO invoices (id, tenant_id, number, kind, plan, currency, cycle, period_start, \
                               period_end, subtotal, vat, total, status, buyer_name, issued_at, \
                               due_at, paid_at) \
         VALUES ($1, $2, 1, 'renewal', 'default', 'BDT', 'month', now(), \
                 now() + interval '30 days', 150000, 0, 150000, 'paid', 'Acme Ltd', now(), \
                 now(), now())",
    )
    .bind(invoice)
    .bind(tenant)
    .execute(&h.state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO payments (id, tenant_id, invoice_id, provider, status, amount, currency, \
                               created_at, updated_at, paid_at) \
         VALUES ($1, $2, $3, 'bank', 'paid', 150000, 'BDT', now(), now(), now())",
    )
    .bind(payment)
    .bind(tenant)
    .bind(invoice)
    .execute(&h.state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO refunds (id, payment_id, tenant_id, amount, currency, created_at) \
         VALUES ($1, $2, $3, 100, 'BDT', now())",
    )
    .bind(Uuid::new_v4())
    .bind(payment)
    .bind(tenant)
    .execute(&h.state.db)
    .await
    .unwrap();
}

/// Rows that name `tenant`, per table, for every table with a `tenant_id` column.
async fn rows_naming(h: &Harness, tenant: Uuid) -> Vec<(String, i64)> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.columns \
         WHERE table_schema = current_schema() AND column_name = 'tenant_id' ORDER BY 1",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    let mut out = Vec::new();
    for table in tables {
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {table} WHERE tenant_id = $1"
        )))
        .bind(tenant)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
        if n > 0 {
            out.push((table, n));
        }
    }
    out
}

#[sqlx::test]
async fn after_the_grace_period_the_data_goes_in_batches_but_invoices_stay(db: PgPool) {
    let h = harness_with_app(db, "purge_batch = 1\npurge_max_batches = 2").await;
    let (ana, ws, base) = workspace(&h, "ana@example.com", "acme-ltd").await;
    invite(&h, &ana, &base, "adi@example.com", "admin").await;
    for _ in 0..3 {
        message(&h, ws, "sent", 1, TEXT, None).await;
    }
    inbound(&h, ws, "delivered", 1).await;
    let (_, _) = ana.post(&h, &format!("{base}/exports"), json!({})).await;
    exports::build_once(&h.state).await.unwrap();
    billing_records(&h, ws).await;
    let (bob, plain, plain_base) = workspace(&h, "bob@example.com", "bobs").await;
    message(&h, plain, "sent", 1, TEXT, None).await;
    for (who, b, name) in [(&ana, &base, "acme-ltd"), (&bob, &plain_base, "bobs")] {
        let (status, body) = who
            .post(&h, &format!("{b}/deletion"), json!({ "confirm": name }))
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    }

    // The grace period ends: too late to cancel.
    sqlx::query("UPDATE workspace_deletions SET purge_at = now() - interval '1 second'")
        .execute(&h.state.db)
        .await
        .unwrap();
    let (status, body) = ana
        .send(&h, "DELETE", &format!("{base}/deletion"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "purge_started");

    // Each run does at most two statements of one row.
    let first = deletion::purge_due(&h.state, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert_eq!(first.rows, 2, "{first:?}");
    assert_eq!(first.finished, 0);
    let mut finished = 0;
    for _ in 0..30 {
        let r = deletion::purge_due(&h.state, OffsetDateTime::now_utc())
            .await
            .unwrap();
        finished += r.finished;
        if finished == 2 {
            break;
        }
    }
    assert_eq!(finished, 2);

    // Without invoices nothing is left of it; with them, a stub that holds only them.
    assert_eq!(status_of(&h, plain).await, None);
    assert!(rows_naming(&h, plain).await.is_empty());
    let (name, status, display): (String, String, Option<String>) =
        sqlx::query_as("SELECT name, status, display_name FROM tenants WHERE id = $1")
            .bind(ws)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(status, "deleted");
    assert!(name.starts_with("deleted-"), "{name}");
    assert_eq!(display, None);
    assert_eq!(
        rows_naming(&h, ws).await,
        vec![
            ("invoices".to_owned(), 1),
            ("payments".to_owned(), 1),
            ("refunds".to_owned(), 1)
        ]
    );
    let buyer: String = sqlx::query_scalar("SELECT buyer_name FROM invoices")
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(buyer, "Acme Ltd");
    // Its people are no longer in it; the name is free again.
    let (_, me) = ana.get(&h, "/app/v1/me").await;
    assert_eq!(me["workspaces"], json!([]));
    let (status, _) = create_workspace(&h, &ana, "acme-ltd").await;
    assert_eq!(status, StatusCode::CREATED);
    let purged: Vec<(Option<Uuid>, String)> = sqlx::query_as(
        "SELECT tenant_id, actor_type FROM audit_log WHERE action = 'workspace.purge'",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert_eq!(purged, vec![(None, "system".to_owned()); 2]);
    assert_eq!(h.count("SELECT count(*) FROM exports").await, 0);
}

#[sqlx::test]
async fn an_operators_immediate_delete_keeps_the_invoices_too(db: PgPool) {
    let h = harness(db).await;
    let t = h.tenant_id;
    message(&h, t, "sent", 1, TEXT, None).await;
    billing_records(&h, t).await;
    let actor = msgproxy::audit::Actor::Operator {
        user: "root".into(),
    };
    ops::set_tenant_suspended(&h.state.db, Who::cli(&actor), t, true, None)
        .await
        .unwrap();
    let done = ops::delete_tenant(&h.state.db, Who::cli(&actor), t, "acme", None)
        .await
        .unwrap();
    assert!(done.billing_kept);
    assert_eq!(rows_naming(&h, t).await.len(), 3);
    assert_eq!(status_of(&h, t).await.as_deref(), Some("deleted"));
    // A stub is not a tenant to act on.
    let e = ops::delete_tenant(&h.state.db, Who::cli(&actor), t, "acme", None)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("no such tenant"), "{e}");
}

// ---- deleting an account ------------------------------------------------------------------------

#[sqlx::test]
async fn a_person_deletes_their_account_once_they_own_no_workspace(db: PgPool) {
    let h = harness_with_app(db, "").await;
    let (ana, ws, base) = workspace(&h, "ana@example.com", "acme-ltd").await;
    let bob = invite(&h, &ana, &base, "bob@example.com", "admin").await;
    let bob_id = user_id(&h, "bob@example.com").await;
    let uri = "/app/v1/me/delete";
    let ok = json!({ "confirm": "bob@example.com", "password": PASSWORD });

    let (status, body) = bob
        .post(
            &h,
            uri,
            json!({ "confirm": "ana@example.com", "password": PASSWORD }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = bob
        .post(
            &h,
            uri,
            json!({ "confirm": "bob@example.com", "password": "wrong horse" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = ana
        .post(
            &h,
            uri,
            json!({ "confirm": "ana@example.com", "password": PASSWORD }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "owns_workspaces");
    // Without the CSRF token, nothing.
    let no_csrf = Browser {
        csrf: None,
        ..bob.clone()
    };
    assert_eq!(
        no_csrf.post(&h, uri, ok.clone()).await.0,
        StatusCode::FORBIDDEN
    );

    let (status, headers, _) = bob.call(&h, "POST", uri, Some(ok)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let cleared = headers.get("set-cookie").unwrap().to_str().unwrap();
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    assert_eq!(bob.get(&h, "/app/v1/me").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        login(&h, "bob@example.com", PASSWORD).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.count("SELECT count(*) FROM memberships").await,
        1,
        "ana's own"
    );
    let left: Value = sqlx::query_scalar(
        "SELECT detail FROM audit_log WHERE tenant_id = $1 AND action = 'member.leave'",
    )
    .bind(ws)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(left["account_deleted"], true);
    let (actor, target): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT actor_id, target_id FROM audit_log WHERE action = 'user.delete'")
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(actor, Some(bob_id.to_string()));
    assert_eq!(target, Some(bob_id.to_string()));
    let (subject, _) = emails_to(&h, "bob@example.com").await.pop().unwrap();
    assert_eq!(subject, "Your msgproxy account is deleted");
}

#[sqlx::test]
async fn an_export_whose_workers_keep_stopping_is_given_up(db: PgPool) {
    let h = harness_with_app(db, "").await;
    let (ana, _, base) = workspace(&h, "ana@example.com", "acme-ltd").await;
    let (_, export) = ana.post(&h, &format!("{base}/exports"), json!({})).await;
    let id = Uuid::parse_str(export["id"].as_str().unwrap()).unwrap();
    // Every worker that took it stopped (a crash, out of memory) and its lease ran out: as
    // many times as an export is tried.
    sqlx::query(
        "UPDATE exports SET status = 'running', attempts = $2, lease_id = gen_random_uuid(), \
                            locked_until = now() - interval '1 second' WHERE id = $1",
    )
    .bind(id)
    .bind(exports::MAX_ATTEMPTS)
    .execute(&h.state.db)
    .await
    .unwrap();
    // The next worker gives it up instead of building it again (and stopping again).
    assert!(exports::build_once(&h.state).await.unwrap());
    let (status, attempts, built): (String, i32, bool) =
        sqlx::query_as("SELECT status, attempts, data IS NOT NULL FROM exports WHERE id = $1")
            .bind(id)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!((status.as_str(), built), ("failed", false));
    assert_eq!(attempts, exports::MAX_ATTEMPTS + 1);
    assert!(
        !exports::build_once(&h.state).await.unwrap(),
        "nothing left"
    );
    // The owner can ask for another.
    let (status, _) = ana.post(&h, &format!("{base}/exports"), json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

#[sqlx::test]
async fn an_operator_cannot_give_a_number_to_a_workspace_being_deleted(db: PgPool) {
    let h = harness_with_app(db, "").await;
    let (ana, ws, base) = workspace(&h, "ana@example.com", "acme-ltd").await;
    ready_on_node(&h, &["s1"]).await;
    let (status, _) = ana
        .post(
            &h,
            &format!("{base}/deletion"),
            json!({ "confirm": "acme-ltd" }),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let actor = msgproxy::audit::Actor::Operator {
        user: "root".into(),
    };
    let e = ops::assign_session(
        &h.state.db,
        &h.state.nodes,
        Who::cli(&actor),
        common::NODE,
        "s1",
        ws,
        "default",
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("being deleted"), "{e}");
    assert_eq!(
        h.count("SELECT count(*) FROM sessions WHERE tenant_id IS NOT NULL")
            .await,
        0
    );
}
