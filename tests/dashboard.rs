//! The dashboard's workspace pages (`/app/v1/workspaces/{id}/…`): overview, numbers,
//! messages, test sends, API keys, the webhook endpoint, usage and the audit log, against a
//! real PostgreSQL. Who may do what, and that nothing of one workspace shows in another.

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use common::browser::*;
use common::fake_node::FakeNode;
use common::{
    Harness, deliveries, harness_custom, hook_url, plan, receiver, receiver_answers, remote,
};
use msgproxy::store::{self, PlanRow};
use msgproxy::{events, stats};

const TO: &str = "8801712345678";
const TEXT: &str = "Your one-time code is 482913. It expires in five minutes.";

/// A harness with the dashboard on.
async fn dashboard(db: PgPool) -> Harness {
    harness_custom(db, &app_toml(""), &[], |_| {}).await
}

/// Ana's workspace on a plan with room for `max_sessions` numbers: `(ana, id, base path)`.
async fn workspace(
    h: &Harness,
    email: &str,
    name: &str,
    plan_row: PlanRow,
) -> (Browser, Uuid, String) {
    let owner = member(h, email).await;
    let (status, ws) = create_workspace(h, &owner, name).await;
    assert_eq!(status, StatusCode::CREATED, "{ws}");
    let id = Uuid::parse_str(ws["id"].as_str().unwrap()).unwrap();
    h.set_plan(id, plan_row).await;
    (owner, id, format!("/app/v1/workspaces/{id}"))
}

fn team(max_sessions: Option<i32>) -> PlanRow {
    PlanRow {
        max_sessions,
        ..plan("team")
    }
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

/// A ready number `remote_id` on the test node, given to the workspace.
async fn ready_number(h: &Harness, remote_id: &str, workspace: Uuid) -> Uuid {
    h.node_lists(vec![remote(remote_id, "ready", true)]).await;
    h.poll().await;
    store::assign_session(
        &h.state.db,
        common::NODE,
        remote_id,
        workspace,
        "default",
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap()
}

fn sent(id: &str) -> Value {
    json!({ "messageId": format!("true_{TO}@c.us_{id}"), "timestamp": 1_764_280_000 })
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_else(|| panic!("no {key} in {v}"))
}

fn now_text() -> String {
    OffsetDateTime::now_utc().format(&Rfc3339).unwrap()
}

// ---- who may do what ---------------------------------------------------------------------------

#[sqlx::test]
async fn every_page_is_for_members_and_changes_need_the_right_role(db: PgPool) {
    let h = dashboard(db).await;
    let (ana, _, base) = workspace(&h, "ana@example.com", "acme-ltd", team(Some(2))).await;
    let viewer = invite(&h, &ana, &base, "vic@example.com", "viewer").await;
    let developer = invite(&h, &ana, &base, "dev@example.com", "developer").await;
    let outsider = member(&h, "eve@example.com").await;
    let x = Uuid::new_v4();

    let viewer_reads: Vec<(&str, String, Option<Value>)> = vec![
        ("GET", format!("{base}/overview"), None),
        ("GET", format!("{base}/usage"), None),
        ("GET", format!("{base}/sessions"), None),
        ("GET", format!("{base}/messages"), None),
        ("GET", format!("{base}/messages/export"), None),
        ("GET", format!("{base}/inbound"), None),
    ];
    let developer_only: Vec<(&str, String, Option<Value>)> = vec![
        (
            "POST",
            format!("{base}/messages"),
            Some(json!({ "to": TO, "text": "hi" })),
        ),
        ("GET", format!("{base}/keys"), None),
        (
            "POST",
            format!("{base}/keys"),
            Some(json!({ "name": "shop" })),
        ),
        ("DELETE", format!("{base}/keys/{x}"), None),
        ("GET", format!("{base}/webhook"), None),
        (
            "PUT",
            format!("{base}/webhook"),
            Some(json!({ "url": "https://example.com/hook" })),
        ),
        ("DELETE", format!("{base}/webhook"), None),
        ("POST", format!("{base}/webhook/secret"), None),
        ("POST", format!("{base}/webhook/test"), None),
        ("GET", format!("{base}/webhook/deliveries"), None),
        ("GET", format!("{base}/events"), None),
        ("POST", format!("{base}/events/replay"), Some(json!({}))),
        ("GET", format!("{base}/events/{x}"), None),
        ("POST", format!("{base}/events/{x}/replay"), None),
        ("GET", format!("{base}/audit-logs"), None),
    ];
    let admin_only: Vec<(&str, String, Option<Value>)> = vec![
        ("POST", format!("{base}/sessions"), Some(json!({}))),
        ("POST", format!("{base}/sessions/{x}/start"), None),
        ("GET", format!("{base}/sessions/{x}/qr"), None),
        (
            "POST",
            format!("{base}/sessions/{x}/pairing-code"),
            Some(json!({ "phone": TO })),
        ),
        ("DELETE", format!("{base}/sessions/{x}"), None),
    ];

    // Somebody who is not a member finds no workspace, whatever they ask.
    for (method, uri, body) in viewer_reads
        .iter()
        .chain(&developer_only)
        .chain(&admin_only)
        .chain(&[
            ("GET", format!("{base}/messages/{x}"), None),
            ("GET", format!("{base}/sessions/{x}"), None),
        ])
    {
        let (status, answer) = outsider.send(&h, method, uri, body.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {answer}");
    }
    // Nor does anybody without a login.
    let (status, _) = Browser::default()
        .get(&h, &format!("{base}/overview"))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A viewer reads; a developer works with keys, the webhook and test sends; only admins
    // change numbers.
    for (method, uri, body) in &viewer_reads {
        let (status, answer) = viewer.send(&h, method, uri, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{method} {uri}: {answer}");
    }
    for (method, uri, body) in &developer_only {
        let (status, answer) = viewer.send(&h, method, uri, body.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {answer}");
        assert_eq!(answer["error"]["code"], "role");
    }
    for (method, uri, body) in &admin_only {
        for who in [&viewer, &developer] {
            let (status, answer) = who.send(&h, method, uri, body.clone()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {answer}");
            assert_eq!(answer["error"]["code"], "role");
        }
    }
    let (_, sessions) = developer.get(&h, &format!("{base}/sessions")).await;
    assert_eq!(sessions["can_manage"], false);
    let (_, sessions) = ana.get(&h, &format!("{base}/sessions")).await;
    assert_eq!(sessions["can_manage"], true);

    // A malformed workspace id is a workspace that does not exist.
    let (status, _) = ana.get(&h, "/app/v1/workspaces/nope/overview").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Nothing above was let through: no message, no key, no endpoint.
    assert_eq!(h.count("SELECT count(*) FROM messages").await, 0);
    assert_eq!(h.count("SELECT count(*) FROM webhook_endpoints").await, 0);
    assert_eq!(
        h.count("SELECT count(*) FROM api_keys WHERE created_by IS NOT NULL")
            .await,
        0
    );
}

// ---- test sends and the message log -----------------------------------------------------------

#[sqlx::test]
async fn a_test_send_takes_the_api_path_and_shows_in_the_log(db: PgPool) {
    let h = dashboard(db).await;
    let (ana, ws, base) = workspace(
        &h,
        "ana@example.com",
        "acme-ltd",
        PlanRow {
            messages_per_day: Some(3),
            ..team(Some(2))
        },
    )
    .await;
    let dev = invite(&h, &ana, &base, "dev@example.com", "developer").await;
    let viewer = invite(&h, &ana, &base, "vic@example.com", "viewer").await;
    let number = ready_number(&h, "s1", ws).await;
    h.node_send_answers("s1", 200, sent("A1"), None).await;

    // Checked as the API checks it.
    let (status, body) = dev
        .post(
            &h,
            &format!("{base}/messages"),
            json!({ "to": "12", "text": "hi" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Queued as `POST /v1/messages` queues it, with an idempotency key.
    let (status, headers, first) = dev
        .call_with(
            &h,
            "POST",
            &format!("{base}/messages"),
            &[("idempotency-key", "order-1")],
            Some(json!({ "to": format!("+{TO}"), "text": TEXT })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    assert_eq!(first["status"], "queued");
    assert_eq!(first["to"], TO);
    assert!(headers.get("idempotent-replayed").is_none());
    let id = str_of(&first, "id").to_owned();
    let (status, headers, again) = dev
        .call_with(
            &h,
            "POST",
            &format!("{base}/messages"),
            &[("idempotency-key", "order-1")],
            Some(json!({ "to": format!("+{TO}"), "text": TEXT })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["id"], id.as_str());
    assert_eq!(headers.get("idempotent-replayed").unwrap(), "true");

    // Sent as any other message.
    assert_eq!(h.dispatch().await, 1);
    assert_eq!(h.sends_to("s1").await.len(), 1);

    // Recorded as the person's, with no key.
    let (actor_type, actor_id, key): (String, Option<String>, Option<Uuid>) = sqlx::query_as(
        "SELECT a.actor_type, a.actor_id, m.api_key_id FROM audit_log a \
         JOIN messages m ON m.id::text = a.target_id WHERE a.action = 'message.create'",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(actor_type, "user");
    assert_eq!(
        actor_id,
        Some(user_id(&h, "dev@example.com").await.to_string())
    );
    assert_eq!(key, None);

    // In the log: everyone sees its length and first characters.
    let (status, log) = viewer.get(&h, &format!("{base}/messages")).await;
    assert_eq!(status, StatusCode::OK, "{log}");
    let listed = &log["messages"][0];
    assert_eq!(listed["id"], id.as_str());
    assert_eq!(listed["status"], "sent");
    assert_eq!(listed["text_length"], TEXT.chars().count());
    assert_eq!(listed["text_preview"], "Your one-time code i");
    assert!(!log.to_string().contains("482913"));

    // Its page: the whole text only for admins and the owner.
    let (status, page) = viewer.get(&h, &format!("{base}/messages/{id}")).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["text"], Value::Null);
    assert_eq!(page["text_visible"], false);
    assert!(!page.to_string().contains("482913"));
    assert_eq!(page["queued_by"], json!({ "type": "dashboard" }));
    assert_eq!(page["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(page["attempts"][0]["outcome"], "sent");
    assert_eq!(page["attempts"][0]["session"]["id"], number.to_string());
    let steps: Vec<&str> = page["timeline"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["status"].as_str().unwrap())
        .collect();
    assert_eq!(steps, ["queued", "sending", "sent"]);
    let (_, page) = ana.get(&h, &format!("{base}/messages/{id}")).await;
    assert_eq!(page["text"], TEXT);
    assert_eq!(page["text_visible"], true);

    // The day's quota counts test sends: three a day.
    for n in 0..2 {
        let (status, body) = dev
            .post(
                &h,
                &format!("{base}/messages"),
                json!({ "to": TO, "text": format!("test {n}") }),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    }
    let (status, body) = dev
        .post(
            &h,
            &format!("{base}/messages"),
            json!({ "to": TO, "text": "one more" }),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "quota_exceeded");
    let (_, usage) = viewer.get(&h, &format!("{base}/usage")).await;
    assert_eq!(usage["messages"]["day"]["used"], 3);
    assert_eq!(usage["messages"]["day"]["limit"], 3);
}

#[sqlx::test]
async fn the_message_log_is_filtered_paged_and_exported(db: PgPool) {
    let h = harness_custom(db, &app_toml("export_max_rows = 4"), &[], |_| {}).await;
    let (ana, ws, base) = workspace(&h, "ana@example.com", "acme-ltd", team(Some(2))).await;
    let viewer = invite(&h, &ana, &base, "vic@example.com", "viewer").await;
    ready_number(&h, "s1", ws).await;
    let mut ids = Vec::new();
    for n in 0..5 {
        let to = if n % 2 == 0 { TO } else { "8801812345678" };
        let (status, _, body) = ana
            .call_with(
                &h,
                "POST",
                &format!("{base}/messages"),
                &[("idempotency-key", &format!("k-{n}"))],
                Some(json!({ "to": to, "text": format!("=SUM(A{n}), \"quoted\"") })),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        ids.push(str_of(&body, "id").to_owned());
    }

    let list = |q: &str| {
        let uri = format!("{base}/messages{q}");
        let viewer = viewer.clone();
        let h = &h;
        async move {
            let (status, body) = viewer.get(h, &uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        }
    };
    let newest_first: Vec<String> = ids.iter().rev().cloned().collect();
    assert_eq!(list("").await, newest_first);
    assert_eq!(
        list(&format!("?recipient=%2B{TO}")).await,
        [ids[4].clone(), ids[2].clone(), ids[0].clone()]
    );
    assert_eq!(list("?idempotency_key=k-3").await, [ids[3].clone()]);
    assert_eq!(list(&format!("?id={}", ids[1])).await, [ids[1].clone()]);
    assert_eq!(list("?status=queued").await.len(), 5);
    assert!(list("?status=sent").await.is_empty());
    assert!(
        list(&format!("?session={}", Uuid::new_v4()))
            .await
            .is_empty()
    );
    let later = (OffsetDateTime::now_utc() + time::Duration::hours(1))
        .format(&Rfc3339)
        .unwrap()
        .replace('+', "%2B");
    assert!(list(&format!("?since={later}")).await.is_empty());
    assert_eq!(list(&format!("?until={later}")).await.len(), 5);

    // A page at a time.
    let (_, page) = viewer.get(&h, &format!("{base}/messages?limit=2")).await;
    assert_eq!(page["messages"].as_array().unwrap().len(), 2);
    let next = str_of(&page, "next_before").to_owned();
    assert_eq!(next, ids[3]);
    assert_eq!(
        list(&format!("?limit=2&before={next}")).await,
        [ids[2].clone(), ids[1].clone()]
    );

    // Filters are checked.
    for bad in ["?status=lost", "?recipient=abc", "?limit=0", "?colour=red"] {
        let (status, body) = viewer.get(&h, &format!("{base}/messages{bad}")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
    }
    let (status, _) = viewer
        .get(&h, &format!("{base}/messages?before={}", Uuid::new_v4()))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Exported as CSV: texts only for admins, formulas defused.
    let (status, headers, csv) = viewer
        .call(
            &h,
            "GET",
            &format!("{base}/messages/export?recipient={TO}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/csv; charset=utf-8");
    assert!(
        headers["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("attachment; filename=\"messages-acme-ltd-")
    );
    let csv = csv.as_str().unwrap().to_owned();
    let lines: Vec<&str> = csv.split("\r\n").filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 4, "{csv}");
    assert!(lines[0].starts_with("id,created_at,status,to,"));
    assert!(lines[1].starts_with(ids[4].as_str()));
    assert!(
        lines[1].ends_with(",k-4,,,,18,"),
        "no text for a viewer: {}",
        lines[1]
    );
    let (_, _, csv) = ana
        .call(
            &h,
            "GET",
            &format!("{base}/messages/export?id={}", ids[0]),
            None,
        )
        .await;
    let csv = csv.as_str().unwrap();
    assert!(
        csv.contains(r#","'=SUM(A0), ""quoted"""#),
        "the text, quoted and defused: {csv}"
    );

    // Bounded by `app.export_max_rows`, and recorded.
    let (_, headers, csv) = ana
        .call(&h, "GET", &format!("{base}/messages/export"), None)
        .await;
    assert_eq!(headers["x-export-limit"], "4");
    assert_eq!(
        csv.as_str()
            .unwrap()
            .split("\r\n")
            .filter(|l| !l.is_empty())
            .count(),
        5,
        "the header and four of five"
    );
    let exports: Vec<(String, Value)> = sqlx::query_as(
        "SELECT actor_type, detail FROM audit_log WHERE action = 'messages.export' ORDER BY id",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert_eq!(exports.len(), 3);
    assert_eq!(exports[0].0, "user");
    assert_eq!(exports[0].1["recipient"], TO);
    assert_eq!(exports[0].1["with_text"], false);
    assert_eq!(exports[1].1["with_text"], true);
}

// ---- overview and the daily rollup ---------------------------------------------------------------

#[sqlx::test]
async fn the_overview_counts_from_the_rollup_and_names_what_needs_attention(db: PgPool) {
    let h = dashboard(db).await;
    let (ana, ws, base) = workspace(
        &h,
        "ana@example.com",
        "acme-ltd",
        PlanRow {
            messages_per_month: Some(1000),
            ..team(Some(3))
        },
    )
    .await;
    ready_number(&h, "s1", ws).await;
    h.node_send_answers("s1", 200, sent("A1"), Some(2)).await;
    for n in 0..3 {
        let (status, body) = ana
            .post(
                &h,
                &format!("{base}/messages"),
                json!({ "to": TO, "text": format!("m{n}") }),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        if n < 2 {
            h.dispatch().await;
        }
    }

    // Before the rollup ran, the chart is all zeros, but what was accepted is counted.
    let (status, o) = ana.get(&h, &format!("{base}/overview")).await;
    assert_eq!(status, StatusCode::OK, "{o}");
    assert_eq!(o["today"]["accepted"], 3);
    assert_eq!(o["chart"]["days"].as_array().unwrap().len(), 30);
    assert_eq!(o["stats_updated_at"], Value::Null);

    assert!(stats::recount_recent(&h.state).await.unwrap().is_some());
    let (_, o) = ana.get(&h, &format!("{base}/overview")).await;
    assert_eq!(
        o["today"]["by_status"],
        json!({ "queued": 1, "sending": 0, "sent": 2, "delivered": 0, "read": 0,
                "failed": 0, "unknown": 0 })
    );
    assert_eq!(o["month"]["by_status"]["sent"], 2);
    let today = o["chart"]["days"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(today["day"], OffsetDateTime::now_utc().date().to_string());
    assert_eq!(today["total"], 3);
    assert_eq!(o["usage"]["messages"]["month"]["limit"], 1000);
    assert!(o["stats_updated_at"].is_string());
    assert_eq!(o["numbers"]["total"], 1);
    assert_eq!(o["numbers"]["ready"], 1);
    assert_eq!(o["numbers"]["attention"], json!([]));
    assert_eq!(o["webhook"]["state"], "none");

    // Counting again changes nothing; another workspace's messages are not counted.
    let (_, other_ws, other_base) =
        workspace(&h, "bob@example.com", "bobs-shop", team(Some(1))).await;
    let bob = login(&h, "bob@example.com", PASSWORD).await.1;
    ready_number(&h, "s2", other_ws).await;
    let (status, _) = bob
        .post(
            &h,
            &format!("{other_base}/messages"),
            json!({ "to": TO, "text": "x" }),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    stats::recount_recent(&h.state).await.unwrap();
    let (_, again) = ana.get(&h, &format!("{base}/overview")).await;
    assert_eq!(again["today"]["by_status"], o["today"]["by_status"]);
    let rows = h
        .count("SELECT COALESCE(sum(messages), 0)::bigint FROM message_stats_daily")
        .await;
    assert_eq!(rows, 4);

    // A number that is disconnected needs attention, said in words.
    h.node_lists(vec![
        remote("s1", "disconnected", false),
        remote("s2", "ready", true),
    ])
    .await;
    h.poll().await;
    let (_, o) = ana.get(&h, &format!("{base}/overview")).await;
    let attention = o["numbers"]["attention"].as_array().unwrap();
    assert_eq!(attention.len(), 1, "{o}");
    let words: Vec<&str> = attention[0]["explanations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["text"].as_str().unwrap())
        .collect();
    assert!(words.contains(&"Disconnected from WhatsApp"), "{words:?}");
    assert_eq!(o["numbers"]["ready"], 0);
}

// ---- numbers ------------------------------------------------------------------------------------

#[sqlx::test]
async fn an_admin_adds_links_and_deletes_a_number_and_pools_stay_read_only(db: PgPool) {
    let h = dashboard(db).await;
    let fake = FakeNode::default();
    fake.mount(&h.node).await;
    let (ana, ws, base) = workspace(&h, "ana@example.com", "acme-ltd", team(Some(2))).await;
    let viewer = invite(&h, &ana, &base, "vic@example.com", "viewer").await;

    let (status, number) = ana
        .post(
            &h,
            &format!("{base}/sessions"),
            json!({ "pool": "support" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{number}");
    assert_eq!(number["self_service"], true);
    assert_eq!(number["status"], "qr_ready");
    assert_eq!(number["needs_attention"], true);
    assert_eq!(
        number["explanations"][0]["text"],
        "Waiting to be linked: scan the QR code"
    );
    let id = str_of(&number, "id").to_owned();
    let remote_id = str_of(&number, "remote_id").to_owned();

    let (status, qr) = ana.get(&h, &format!("{base}/sessions/{id}/qr")).await;
    assert_eq!(status, StatusCode::OK, "{qr}");
    assert_eq!(qr["qr_code"], "data:image/png;base64,QUJD");
    let (status, pairing) = ana
        .post(
            &h,
            &format!("{base}/sessions/{id}/pairing-code"),
            json!({ "phone": "+880 1712-345678" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{pairing}");
    assert_eq!(pairing["pairing_code"], "ABCD1234");

    fake.link(&remote_id, TO);
    h.poll().await;
    let (_, linked) = viewer.get(&h, &format!("{base}/sessions/{id}")).await;
    assert_eq!(linked["status"], "ready");
    assert_eq!(linked["needs_attention"], false);
    let (_, list) = viewer.get(&h, &format!("{base}/sessions")).await;
    assert_eq!(list["pools"], json!(["support"]));
    assert_eq!(list["limit"], json!({ "used": 1, "limit": 2 }));
    let (status, body) = ana
        .send(&h, "POST", &format!("{base}/sessions/{id}/start"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "session_not_startable");

    // The plan decides how many: two here.
    let (status, _) = ana.post(&h, &format!("{base}/sessions"), json!({})).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = ana.post(&h, &format!("{base}/sessions"), json!({})).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "session_limit");

    // The operator's numbers are there to send through, not to manage.
    fake.preload(1);
    h.poll().await;
    let preloaded = fake
        .sessions()
        .into_iter()
        .find(|s| s["name"].as_str().is_some_and(|n| !n.starts_with("mp-")))
        .unwrap();
    let operators = store::assign_session(
        &h.state.db,
        common::NODE,
        preloaded["id"].as_str().unwrap(),
        ws,
        "default",
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    let (status, body) = ana
        .send(&h, "DELETE", &format!("{base}/sessions/{operators}"), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "not_self_service");

    let (status, _) = ana
        .send(&h, "DELETE", &format!("{base}/sessions/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = viewer.get(&h, &format!("{base}/sessions/{id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Each change is the person's in the audit log.
    let log: Vec<(String, String)> = sqlx::query_as(
        "SELECT action, actor_type FROM audit_log WHERE action LIKE 'session.%' ORDER BY id",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    let actions: Vec<&str> = log.iter().map(|(a, _)| a.as_str()).collect();
    assert_eq!(
        actions,
        [
            "session.create",
            "session.pairing_code",
            "session.create",
            "session.delete"
        ]
    );
    assert!(log.iter().all(|(_, actor)| actor == "user"));
}

// ---- API keys -----------------------------------------------------------------------------------

#[sqlx::test]
async fn keys_are_shown_once_listed_with_their_last_use_and_revoked(db: PgPool) {
    let h = dashboard(db).await;
    let (ana, _, base) = workspace(&h, "ana@example.com", "acme-ltd", team(Some(1))).await;
    let dev = invite(&h, &ana, &base, "dev@example.com", "developer").await;

    let (status, body) = dev
        .post(&h, &format!("{base}/keys"), json!({ "name": "  " }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, created) = dev
        .post(
            &h,
            &format!("{base}/keys"),
            json!({ "name": "Shop backend" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let secret = str_of(&created, "key").to_owned();
    assert!(secret.starts_with(str_of(&created, "prefix")));
    assert_eq!(created["created_by"]["email"], "dev@example.com");
    let key_id = str_of(&created, "id").to_owned();

    let (_, list) = dev.get(&h, &format!("{base}/keys")).await;
    let listed = &list["keys"][0];
    assert_eq!(listed["name"], "Shop backend");
    assert_eq!(listed["key"], Value::Null, "the secret is shown once");
    assert!(!list.to_string().contains(&secret));
    assert_eq!(listed["last_used_at"], Value::Null);
    assert_eq!(listed["created_by"]["email"], "dev@example.com");

    // Using it records when, at most once a minute, without holding up the request.
    let usage = h.call("GET", "/v1/usage", Some(&secret), &[], None).await;
    assert_eq!(usage.0, StatusCode::OK);
    let mut used = Value::Null;
    for _ in 0..50 {
        let (_, list) = dev.get(&h, &format!("{base}/keys")).await;
        used = list["keys"][0]["last_used_at"].clone();
        if !used.is_null() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(used.is_string(), "the use was recorded");
    h.call("GET", "/v1/usage", Some(&secret), &[], None).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let (_, list) = dev.get(&h, &format!("{base}/keys")).await;
    assert_eq!(
        list["keys"][0]["last_used_at"], used,
        "not again within the minute"
    );

    // Revoked: it stops working at once and leaves the list.
    let (status, _) = dev
        .send(&h, "DELETE", &format!("{base}/keys/{key_id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = h.call("GET", "/v1/usage", Some(&secret), &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (_, list) = dev.get(&h, &format!("{base}/keys")).await;
    assert_eq!(list["keys"], json!([]));
    let (status, _) = dev
        .send(&h, "DELETE", &format!("{base}/keys/{key_id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, audit) = dev
        .get(&h, &format!("{base}/audit-logs?action=key.create"))
        .await;
    let record = &audit["records"][0];
    assert_eq!(record["actor"]["type"], "user", "{audit}");
    assert!(!audit.to_string().contains(&secret));
}

// ---- webhook endpoint ---------------------------------------------------------------------------

#[sqlx::test]
async fn the_webhook_endpoint_is_set_tested_logged_and_replayed(db: PgPool) {
    let h = dashboard(db).await;
    let (ana, ws, base) = workspace(&h, "ana@example.com", "acme-ltd", team(Some(1))).await;
    let dev = invite(&h, &ana, &base, "dev@example.com", "developer").await;
    ready_number(&h, "s1", ws).await;
    h.node_send_answers("s1", 200, sent("A1"), None).await;
    let hook = receiver(500).await;

    let (_, none) = dev.get(&h, &format!("{base}/webhook")).await;
    assert_eq!(none["endpoint"], Value::Null);
    assert_eq!(none["state"], "none");
    assert_eq!(
        none["event_types"].as_array().unwrap().len(),
        events::TYPES.len()
    );
    let (status, body) = dev
        .post(&h, &format!("{base}/webhook/test"), json!({}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, endpoint) = dev
        .send(
            &h,
            "PUT",
            &format!("{base}/webhook"),
            Some(json!({ "url": hook_url(&hook), "events": ["message.sent", "message.failed"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{endpoint}");
    let secret = str_of(&endpoint, "secret").to_owned();
    let (status, body) = dev
        .send(
            &h,
            "PUT",
            &format!("{base}/webhook"),
            Some(json!({ "url": hook_url(&hook), "events": ["message.lost"] })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (_, got) = dev.get(&h, &format!("{base}/webhook")).await;
    assert_eq!(got["endpoint"]["secret"], Value::Null);
    assert_eq!(got["state"], "healthy");

    // A message is sent; the endpoint fails to take its event.
    let since = now_text();
    let (_, message) = dev
        .post(
            &h,
            &format!("{base}/messages"),
            json!({ "to": TO, "text": "hi" }),
        )
        .await;
    h.dispatch().await;
    h.deliver().await;
    let (_, failed) = dev
        .get(&h, &format!("{base}/webhook/deliveries?success=false"))
        .await;
    let failed = failed["deliveries"].as_array().unwrap().clone();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["type"], "message.sent");
    assert_eq!(failed[0]["http_status"], 500);
    assert_eq!(failed[0]["message_id"], message["id"]);
    let event_id = str_of(&failed[0], "event_id").to_owned();
    let (_, health) = ana.get(&h, &format!("{base}/overview")).await;
    assert!(
        ["failing", "paused"].contains(&health["webhook"]["state"].as_str().unwrap()),
        "{health}"
    );

    // The event's page has its delivery log, with the first bytes of each answer.
    receiver_answers(&hook, 200).await;
    let (status, test) = dev
        .post(&h, &format!("{base}/webhook/test"), json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{test}");
    assert_eq!(test["success"], true);
    assert_eq!(test["http_status"], 200);
    let got = deliveries(&hook).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].header("x-msgproxy-event-type"), "webhook.test");
    assert_eq!(got[0].body["type"], "webhook.test");
    let signature = got[0].header("x-msgproxy-signature").to_owned();
    assert!(!signature.is_empty());
    assert!(!secret.is_empty());

    // Replayed one at a time…
    let (status, replayed) = dev
        .post(&h, &format!("{base}/events/{event_id}/replay"), json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    h.fast_forward_events().await;
    h.deliver().await;
    let (_, event) = dev.get(&h, &format!("{base}/events/{event_id}")).await;
    assert_eq!(event["status"], "delivered", "{event}");
    let log = event["log"].as_array().unwrap();
    assert_eq!(log.len(), 2);
    assert!(log.iter().all(|d| d["duration_ms"].is_number()));

    // …or all that failed since a time.
    receiver_answers(&hook, 503).await;
    for n in 0..2 {
        dev.post(
            &h,
            &format!("{base}/messages"),
            json!({ "to": TO, "text": format!("n{n}") }),
        )
        .await;
    }
    h.dispatch().await;
    h.deliver().await;
    sqlx::query("UPDATE tenant_events SET status = 'failed' WHERE status = 'pending'")
        .execute(&h.state.db)
        .await
        .unwrap();
    receiver_answers(&hook, 200).await;
    let (status, bulk) = dev
        .post(
            &h,
            &format!("{base}/events/replay"),
            json!({ "since": since }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bulk}");
    assert_eq!(bulk["replayed"], 2);
    h.fast_forward_events().await;
    h.deliver().await;
    let (_, ok) = dev
        .get(
            &h,
            &format!("{base}/webhook/deliveries?success=true&limit=2"),
        )
        .await;
    assert_eq!(ok["deliveries"].as_array().unwrap().len(), 2);
    assert!(ok["next_before"].is_number());

    // A new secret is shown once.
    let (status, rotated) = dev
        .post(&h, &format!("{base}/webhook/secret"), json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    assert_ne!(str_of(&rotated, "secret"), secret);

    let (status, _) = dev
        .send(&h, "DELETE", &format!("{base}/webhook"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, none) = dev.get(&h, &format!("{base}/webhook")).await;
    assert_eq!(none["state"], "none");

    let actions = h.audit_actions(Some(ws)).await;
    for action in [
        "webhook.set",
        "webhook.test",
        "event.replay",
        "webhook.rotate_secret",
        "webhook.delete",
    ] {
        assert!(actions.iter().any(|a| a == action), "{action}: {actions:?}");
    }
}

// ---- inbound messages ---------------------------------------------------------------------------

#[sqlx::test]
async fn inbound_messages_are_listed_with_texts_for_admins_only(db: PgPool) {
    let h = dashboard(db).await;
    let (ana, ws, base) = workspace(&h, "ana@example.com", "acme-ltd", team(Some(1))).await;
    let viewer = invite(&h, &ana, &base, "vic@example.com", "viewer").await;
    let dev = invite(&h, &ana, &base, "dev@example.com", "developer").await;
    let number = ready_number(&h, "s1", ws).await;
    let data = json!({
        "session": { "id": number, "phone": "8801700000001" },
        "message": {
            "id": "false_8801712345678@c.us_AAA", "from": TO, "chat_id": format!("{TO}@c.us"),
            "sender_name": "Karim", "type": "text", "text": "Where is my parcel?",
            "sent_at": "2026-11-28T10:00:00Z", "media": null,
            "quoted": { "id": "true_8801712345678@c.us_BBB", "text": "Your code is 482913" }
        }
    });
    let receive = || async {
        let mut conn = h.state.db.acquire().await.unwrap();
        events::message_received(&mut conn, ws, data.clone(), OffsetDateTime::now_utc())
            .await
            .unwrap()
    };

    // Without an endpoint that takes them, nothing is kept.
    assert!(!receive().await);
    let (_, inbound) = viewer.get(&h, &format!("{base}/inbound")).await;
    assert_eq!(
        inbound,
        json!({ "messages": [], "next_before": null, "receiving": false })
    );

    let (status, _) = dev
        .send(
            &h,
            "PUT",
            &format!("{base}/webhook"),
            Some(json!({ "url": "https://example.com/hook" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(receive().await);
    let (_, inbound) = viewer.get(&h, &format!("{base}/inbound")).await;
    assert_eq!(inbound["receiving"], true);
    let shown = &inbound["messages"][0];
    assert_eq!(shown["from"], TO);
    assert_eq!(shown["sender_name"], "Karim");
    assert_eq!(shown["text"], Value::Null);
    assert_eq!(shown["text_length"], 19);
    assert_eq!(shown["text_preview"], "Where is my parcel?");
    let (_, inbound) = ana.get(&h, &format!("{base}/inbound")).await;
    assert_eq!(inbound["messages"][0]["text"], "Where is my parcel?");

    // The event's payload: the text for admins only.
    let event_id = str_of(&inbound["messages"][0], "event_id").to_owned();
    let (_, event) = dev.get(&h, &format!("{base}/events/{event_id}")).await;
    assert_eq!(event["payload"]["data"]["message"]["text"], Value::Null);
    // Nor the text of the message it answers.
    assert_eq!(
        event["payload"]["data"]["message"]["quoted"]["text"],
        Value::Null
    );
    assert!(!event.to_string().contains("482913"), "{event}");
    assert_eq!(event["payload"]["data"]["message"]["from"], TO);
    let (_, event) = ana.get(&h, &format!("{base}/events/{event_id}")).await;
    assert_eq!(
        event["payload"]["data"]["message"]["text"],
        "Where is my parcel?"
    );

    let (status, _) = viewer
        .get(&h, &format!("{base}/inbound?before={}", Uuid::new_v4()))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

// ---- audit log ----------------------------------------------------------------------------------

#[sqlx::test]
async fn the_audit_log_shows_people_and_keys_and_is_filtered(db: PgPool) {
    let h = dashboard(db).await;
    let (ana, _, base) = workspace(&h, "ana@example.com", "acme-ltd", team(Some(1))).await;
    let (_, key) = ana
        .post(&h, &format!("{base}/keys"), json!({ "name": "ci" }))
        .await;
    let secret = str_of(&key, "key").to_owned();
    let (status, _) = h
        .call(
            "PUT",
            "/v1/webhook",
            Some(&secret),
            &[],
            Some(json!({ "url": "https://example.com/hook" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, all) = ana.get(&h, &format!("{base}/audit-logs")).await;
    assert_eq!(status, StatusCode::OK, "{all}");
    let actions: Vec<&str> = all["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["action"].as_str().unwrap())
        .collect();
    assert!(actions.contains(&"workspace.create"), "{actions:?}");
    assert!(actions.contains(&"key.create"));
    assert!(actions.contains(&"webhook.set"));

    let (_, by_keys) = ana
        .get(&h, &format!("{base}/audit-logs?actor_type=api_key"))
        .await;
    let records = by_keys["records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{by_keys}");
    assert_eq!(records[0]["action"], "webhook.set");
    let ana_id = user_id(&h, "ana@example.com").await;
    let (_, by_ana) = ana
        .get(
            &h,
            &format!("{base}/audit-logs?actor_type=user&actor_id={ana_id}"),
        )
        .await;
    assert!(
        by_ana["records"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["actor"]["type"] == "user")
    );
    let (status, _) = ana
        .get(&h, &format!("{base}/audit-logs?actor_type=robot"))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

// ---- isolation ----------------------------------------------------------------------------------

#[sqlx::test]
async fn nothing_of_one_workspace_is_reached_through_another(db: PgPool) {
    let h = dashboard(db).await;
    let fake = FakeNode::default();
    fake.mount(&h.node).await;
    let (ana, _, a) = workspace(&h, "ana@example.com", "acme-ltd", team(Some(2))).await;
    let (bob, b_id, b) = workspace(&h, "bob@example.com", "bobs-shop", team(Some(2))).await;

    // Ana has an endpoint too, so that a replay gets as far as looking for the event.
    let (status, _) = ana
        .send(
            &h,
            "PUT",
            &format!("{a}/webhook"),
            Some(json!({ "url": "https://example.com/ana" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    // Bob's things: a number, a message, a key, an endpoint and an event.
    let (_, number) = bob.post(&h, &format!("{b}/sessions"), json!({})).await;
    let number = str_of(&number, "id").to_owned();
    let (_, message) = bob
        .post(
            &h,
            &format!("{b}/messages"),
            json!({ "to": TO, "text": "secret plans" }),
        )
        .await;
    let message = str_of(&message, "id").to_owned();
    let (_, key) = bob
        .post(&h, &format!("{b}/keys"), json!({ "name": "k" }))
        .await;
    let key = str_of(&key, "id").to_owned();
    bob.send(
        &h,
        "PUT",
        &format!("{b}/webhook"),
        Some(json!({ "url": "https://example.com/hook" })),
    )
    .await;
    let mut conn = h.state.db.acquire().await.unwrap();
    events::message_received(
        &mut conn,
        b_id,
        json!({ "session": null, "message": { "from": TO, "text": "hi" } }),
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    drop(conn);
    let (_, inbound) = bob.get(&h, &format!("{b}/inbound")).await;
    let event = str_of(&inbound["messages"][0], "event_id").to_owned();

    // Through Ana's own workspace, none of it exists.
    for (method, uri) in [
        ("GET", format!("{a}/sessions/{number}")),
        ("GET", format!("{a}/sessions/{number}/qr")),
        ("POST", format!("{a}/sessions/{number}/start")),
        ("DELETE", format!("{a}/sessions/{number}")),
        ("GET", format!("{a}/messages/{message}")),
        ("DELETE", format!("{a}/keys/{key}")),
        ("GET", format!("{a}/events/{event}")),
        ("POST", format!("{a}/events/{event}/replay")),
    ] {
        let (status, body) = ana.send(&h, method, &uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {body}");
    }
    // Nor in her lists.
    for (uri, list) in [
        (format!("{a}/sessions"), "sessions"),
        (format!("{a}/messages"), "messages"),
        (format!("{a}/keys"), "keys"),
        (format!("{a}/inbound"), "messages"),
        (format!("{a}/events"), "events"),
        (format!("{a}/webhook/deliveries"), "deliveries"),
    ] {
        let (status, body) = ana.get(&h, &uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(body[list], json!([]), "{uri}");
    }
    let (_, filtered) = ana.get(&h, &format!("{a}/messages?id={message}")).await;
    assert_eq!(filtered["messages"], json!([]));
    let (status, _) = ana.get(&h, &format!("{a}/messages?before={message}")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, _, csv) = ana
        .call(&h, "GET", &format!("{a}/messages/export"), None)
        .await;
    assert!(!csv.as_str().unwrap().contains(&message));
    let (_, audit) = ana.get(&h, &format!("{a}/audit-logs")).await;
    assert!(!audit.to_string().contains(&message));
    assert!(!audit.to_string().contains("bobs"));
    let (_, webhook) = ana.get(&h, &format!("{a}/webhook")).await;
    assert_eq!(webhook["endpoint"]["url"], "https://example.com/ana");
    let (_, usage) = ana.get(&h, &format!("{a}/usage")).await;
    assert_eq!(usage["messages"]["day"]["used"], 0);
    assert_eq!(usage["sessions"]["used"], 0);

    // Bob's key is still his, and the rest stayed as it was.
    let (_, keys) = bob.get(&h, &format!("{b}/keys")).await;
    assert_eq!(keys["keys"].as_array().unwrap().len(), 1);
    let (status, _) = bob.get(&h, &format!("{b}/sessions/{number}")).await;
    assert_eq!(status, StatusCode::OK);
}

// ---- the rollup itself --------------------------------------------------------------------------

#[sqlx::test]
async fn the_rollup_recounts_recent_days_and_one_run_at_a_time(db: PgPool) {
    let h = dashboard(db).await;
    let (ana, ws, base) = workspace(&h, "ana@example.com", "acme-ltd", team(Some(1))).await;
    for n in 0..2 {
        ana.post(
            &h,
            &format!("{base}/messages"),
            json!({ "to": TO, "text": format!("{n}") }),
        )
        .await;
    }
    // A message from long ago is outside the days counted again.
    sqlx::query(
        "UPDATE messages SET created_at = now() - interval '40 days' \
         WHERE id = (SELECT id FROM messages ORDER BY created_at LIMIT 1)",
    )
    .execute(&h.state.db)
    .await
    .unwrap();
    let today = OffsetDateTime::now_utc().date();
    stats::recount(&h.state, today - time::Duration::days(60))
        .await
        .unwrap();
    let counted = |h: &Harness| {
        let db = h.state.db.clone();
        async move {
            sqlx::query_as::<_, (String, i64)>(
                "SELECT day::text, messages FROM message_stats_daily WHERE tenant_id = $1 ORDER BY day",
            )
            .bind(ws)
            .fetch_all(&db)
            .await
            .unwrap()
        }
    };
    assert_eq!(counted(&h).await.len(), 2);

    // Recounting recent days leaves older ones as they were.
    sqlx::query("DELETE FROM messages WHERE created_at < now() - interval '30 days'")
        .execute(&h.state.db)
        .await
        .unwrap();
    stats::recount_recent(&h.state).await.unwrap();
    assert_eq!(counted(&h).await.len(), 2, "older days are kept");
    assert_eq!(counted(&h).await[1], (today.to_string(), 1));

    // Two at once: one waits for nothing and does nothing.
    let mut tx = h.state.db.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(store::STATS_LOCK)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(stats::recount_recent(&h.state).await.unwrap(), None);
    tx.rollback().await.unwrap();
    assert!(stats::recount_recent(&h.state).await.unwrap().is_some());
}
