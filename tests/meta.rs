//! The `meta-cloud` provider: a WhatsApp Business Account on Meta's Cloud API as a node, its
//! phone numbers as sessions. Sending, the rules that keep a message from being sent twice
//! where there is no idempotency key, templates, Meta's webhooks, polling. The Graph API is a
//! stand-in that answers as Meta's documentation says the real one does. Needs `DATABASE_URL`.

mod common;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;
use wiremock::matchers::path_regex;
use wiremock::{Mock, MockServer, ResponseTemplate};

use common::{Harness, deliveries, harness_custom, hook_url, receiver, remote};
use msgproxy::config::{Config, NodeConfig, Provider};
use msgproxy::store;

const META: &str = "meta-1";
const ACCOUNT: &str = "102290129340398";
const TOKEN: &str = "EAAG-a-system-user-token";
const APP_SECRET: &str = "0123456789abcdef0123456789abcdef";
const VERIFY: &str = "verify-token-0123456789";
const N1: &str = "106540352242922";
const N2: &str = "106540352242923";
const TO: &str = "8801712345678";

/// How the stand-in answers one send.
#[derive(Clone)]
struct Answer {
    status: u16,
    body: Value,
    delay: Option<Duration>,
}

fn refusal(status: u16, code: i64, message: &str) -> Answer {
    Answer {
        status,
        body: json!({ "error": {
            "message": message, "type": "OAuthException", "code": code,
            "error_data": { "messaging_product": "whatsapp", "details": "details from Meta" },
            "fbtrace_id": "AXsgnV2Cm3ZMGF3dF_cfYIn"
        }}),
        delay: None,
    }
}

/// A stand-in for the Graph API of one business account.
#[derive(Clone, Default)]
struct Graph {
    inner: Arc<Mutex<GraphState>>,
    /// Another server, which the listing's `next` link points to. It must never be asked.
    elsewhere: Arc<Mutex<Option<Arc<MockServer>>>>,
}

#[derive(Default)]
struct GraphState {
    numbers: Vec<Value>,
    /// Numbers per page of the listing; 0: all at once.
    page_size: usize,
    /// Where the listing's `next` link points: never to be followed.
    elsewhere: String,
    /// Answer the listing with this instead.
    list_answer: Option<Answer>,
    lists: usize,
    /// `(phone number id, request body)` of every send, in order.
    sends: Vec<(String, Value)>,
    /// Answers for the next sends through a number; none left: the send is accepted.
    answers: HashMap<String, VecDeque<Answer>>,
    wamids: u32,
    /// Requests that did not carry the token.
    unauthenticated: usize,
}

impl wiremock::Respond for Graph {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let mut state = self.inner.lock().unwrap();
        let bearer = request
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok());
        if bearer != Some(&format!("Bearer {TOKEN}")) {
            state.unauthenticated += 1;
            return ResponseTemplate::new(401).set_body_json(json!({ "error": {
                "message": "Invalid OAuth access token", "type": "OAuthException", "code": 190
            }}));
        }
        let path = request.url.path().to_owned();
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        match (request.method.as_str(), parts.as_slice()) {
            ("GET", ["v25.0", account, "phone_numbers"]) if *account == ACCOUNT => {
                state.lists += 1;
                if let Some(answer) = &state.list_answer {
                    return ResponseTemplate::new(answer.status).set_body_json(&answer.body);
                }
                let query: HashMap<String, String> =
                    request.url.query_pairs().into_owned().collect();
                assert!(
                    query
                        .get("fields")
                        .is_some_and(|f| f.contains("health_status")),
                    "the fields are asked for by name: {query:?}"
                );
                let from: usize = query.get("after").and_then(|a| a.parse().ok()).unwrap_or(0);
                let size = if state.page_size == 0 {
                    usize::MAX
                } else {
                    state.page_size
                };
                let page: Vec<Value> = state
                    .numbers
                    .iter()
                    .skip(from)
                    .take(size)
                    .cloned()
                    .collect();
                let end = from + page.len();
                let mut body = json!({ "data": page, "paging": { "cursors": {
                    "before": from.to_string(), "after": end.to_string()
                }}});
                if end < state.numbers.len() {
                    body["paging"]["next"] = json!(format!("{}/next-page", state.elsewhere));
                }
                ResponseTemplate::new(200).set_body_json(body)
            }
            ("POST", ["v25.0", number, "messages"]) => {
                let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
                state.sends.push(((*number).to_owned(), body.clone()));
                let planned = state.answers.get_mut(*number).and_then(VecDeque::pop_front);
                if let Some(answer) = planned {
                    let response = ResponseTemplate::new(answer.status).set_body_json(&answer.body);
                    return match answer.delay {
                        Some(delay) => response.set_delay(delay),
                        None => response,
                    };
                }
                state.wamids += 1;
                ResponseTemplate::new(200).set_body_json(json!({
                    "messaging_product": "whatsapp",
                    "contacts": [{ "input": body["to"], "wa_id": TO }],
                    "messages": [{ "id": format!("wamid.{}", state.wamids) }]
                }))
            }
            _ => ResponseTemplate::new(400).set_body_json(json!({ "error": {
                "message": "Unsupported request", "type": "GraphMethodException", "code": 100
            }})),
        }
    }
}

impl Graph {
    fn set_numbers(&self, numbers: Vec<Value>) {
        self.inner.lock().unwrap().numbers = numbers;
    }

    /// The next sends through `number` get these answers, in order.
    fn answers(&self, number: &str, answers: Vec<Answer>) {
        self.inner
            .lock()
            .unwrap()
            .answers
            .entry(number.to_owned())
            .or_default()
            .extend(answers);
    }

    /// The bodies of the sends through `number` so far.
    fn sends(&self, number: &str) -> Vec<Value> {
        self.inner
            .lock()
            .unwrap()
            .sends
            .iter()
            .filter(|(n, _)| n == number)
            .map(|(_, body)| body.clone())
            .collect()
    }

    fn lists(&self) -> usize {
        self.inner.lock().unwrap().lists
    }

    /// Requests that went to where a listing's `next` link pointed.
    async fn followed_links(&self) -> usize {
        let server = self.elsewhere.lock().unwrap().clone().unwrap();
        server.received_requests().await.unwrap().len()
    }
}

/// A phone number as the account lists it: connected, registered, in good standing.
fn number(id: &str, shown: &str) -> Value {
    json!({
        "id": id, "display_phone_number": shown, "verified_name": "Acme Ltd",
        "quality_rating": "GREEN", "status": "CONNECTED",
        "code_verification_status": "VERIFIED", "platform_type": "CLOUD_API",
        "throughput": { "level": "STANDARD" },
        "health_status": { "can_send_message": "AVAILABLE", "entities": [
            { "entity_type": "PHONE_NUMBER", "id": id, "can_send_message": "AVAILABLE" },
            { "entity_type": "WABA", "id": ACCOUNT, "can_send_message": "AVAILABLE" }
        ]}
    })
}

fn meta_node(name: &str, account: &str, base_url: &str) -> NodeConfig {
    NodeConfig {
        name: name.to_owned(),
        provider: Provider::MetaCloud,
        base_url: base_url.to_owned(),
        api_key: TOKEN.to_owned(),
        webhook_secret: APP_SECRET.to_owned(),
        account_id: Some(account.to_owned()),
        verify_token: Some(VERIFY.to_owned()),
        api_version: None,
        timeout_secs: 2,
        max_sessions: None,
    }
}

/// A harness with a gateway (`node-1`, from the common harness) and a business account
/// (`meta-1`) whose Graph API is `graph`.
async fn harness_with(db: PgPool, tweak: impl FnOnce(&mut Config)) -> (Harness, Graph, MockServer) {
    let server = MockServer::start().await;
    let elsewhere = MockServer::start().await;
    let graph = Graph::default();
    graph.inner.lock().unwrap().elsewhere = elsewhere.uri();
    Mock::given(path_regex(r"^/v[0-9.]+/.*$"))
        .respond_with(graph.clone())
        .mount(&server)
        .await;
    let uri = server.uri();
    let h = harness_custom(db, "", &[], |c| {
        c.nodes.push(meta_node(META, ACCOUNT, &uri));
        tweak(c);
    })
    .await;
    h.node_lists(vec![]).await;
    *graph.elsewhere.lock().unwrap() = Some(Arc::new(elsewhere));
    (h, graph, server)
}

async fn harness(db: PgPool) -> (Harness, Graph, MockServer) {
    harness_with(db, |_| {}).await
}

/// Lets the business account be read again now (it is read once per interval).
async fn poll_due(h: &Harness) {
    sqlx::query("UPDATE nodes SET poll_claimed_at = NULL")
        .execute(&h.state.db)
        .await
        .unwrap();
}

async fn poll(h: &Harness) -> msgproxy::poller::PollReport {
    poll_due(h).await;
    h.poll().await
}

async fn assign(h: &Harness, node: &str, remote_id: &str, pool: &str) -> Uuid {
    store::assign_session(
        &h.state.db,
        node,
        remote_id,
        h.tenant_id,
        pool,
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap()
}

/// The account has these numbers, all ready and assigned to the tenant's default pool.
async fn ready(h: &Harness, graph: &Graph, numbers: &[&str]) -> Vec<Uuid> {
    graph.set_numbers(
        numbers
            .iter()
            .enumerate()
            .map(|(i, id)| number(id, &format!("+880 1700-00000{}", i + 1)))
            .collect(),
    );
    assert_eq!(poll(h).await.nodes_ok, 2);
    let mut ids = Vec::new();
    for id in numbers {
        ids.push(assign(h, META, id, "default").await);
    }
    ids
}

async fn accepted(h: &Harness, body: Value) -> String {
    let (status, answer) = h.send(body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    answer["id"].as_str().unwrap().to_owned()
}

async fn status_of(h: &Harness, id: &str) -> String {
    h.message(id).await["status"].as_str().unwrap().to_owned()
}

/// Posts a notification to msgproxy as Meta would, signed with `secret`.
async fn notify(h: &Harness, node: &str, secret: &str, body: &Value) -> StatusCode {
    let raw = body.to_string();
    let request = Request::builder()
        .method("POST")
        .uri(format!("/v1/hooks/meta/{node}"))
        .header("content-type", "application/json")
        .header("x-hub-signature-256", common::sign(secret, raw.as_bytes()))
        .body(Body::from(raw))
        .unwrap();
    h.raw(request).await.0
}

async fn hook(h: &Harness, body: &Value) -> StatusCode {
    notify(h, META, APP_SECRET, body).await
}

/// A notification of the `messages` field for one number of an account.
fn envelope(account: &str, number: &str, value: Value) -> Value {
    let mut value = value;
    value["messaging_product"] = json!("whatsapp");
    value["metadata"] =
        json!({ "display_phone_number": "8801700000001", "phone_number_id": number });
    json!({ "object": "whatsapp_business_account", "entry": [{
        "id": account, "changes": [{ "value": value, "field": "messages" }]
    }]})
}

fn statuses(number: &str, items: Vec<Value>) -> Value {
    envelope(ACCOUNT, number, json!({ "statuses": items }))
}

fn status(wamid: &str, status: &str) -> Value {
    json!({ "id": wamid, "status": status, "timestamp": "1750030073", "recipient_id": TO })
}

fn inbound(number: &str, id: &str, from: &str, text: &str) -> Value {
    envelope(
        ACCOUNT,
        number,
        json!({
            "contacts": [{ "profile": { "name": "Karim" }, "wa_id": from }],
            "messages": [{
                "from": from, "id": id, "timestamp": "1764324000", "type": "text",
                "text": { "body": text }
            }]
        }),
    )
}

async fn session(h: &Harness, remote_id: &str) -> Value {
    h.get("/v1/sessions").await["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["remote_id"] == remote_id)
        .cloned()
        .unwrap_or_else(|| panic!("no session {remote_id}"))
}

// ---- numbers as sessions, sending ------------------------------------------------------------

#[sqlx::test]
async fn a_business_accounts_numbers_are_sessions_and_a_text_goes_through_one(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    // Three numbers, listed two per page.
    graph.inner.lock().unwrap().page_size = 2;
    graph.set_numbers(vec![
        number(N1, "+880 1700-000001"),
        number(N2, "+880 1700-000002"),
        number("106540352242924", "+880 1700-000003"),
    ]);
    let report = poll(&h).await;
    assert_eq!((report.nodes_ok, report.sessions_seen), (2, 3));
    assert_eq!(graph.lists(), 2, "two pages");
    // The next page is asked for at the configured address, by its cursor. The link Meta's
    // answer carries is never followed: it would take the token wherever it points.
    assert_eq!(graph.followed_links().await, 0);
    assert_eq!(graph.inner.lock().unwrap().unauthenticated, 0);

    let id = assign(&h, META, N1, "default").await;
    let listed = session(&h, N1).await;
    assert_eq!(listed["id"], id.to_string());
    assert_eq!(
        (
            listed["provider"].as_str(),
            listed["node"].as_str(),
            listed["phone"].as_str(),
            listed["name"].as_str(),
            listed["status"].as_str(),
            listed["quality"].as_str(),
            listed["eligible"].as_bool(),
            listed["self_service"].as_bool(),
        ),
        (
            Some("meta-cloud"),
            Some(META),
            Some("8801700000001"),
            Some("Acme Ltd"),
            Some("ready"),
            Some("green"),
            Some(true),
            Some(false),
        ),
        "{listed}"
    );

    let message = accepted(&h, json!({ "to": TO, "text": "Your order has shipped" })).await;
    assert_eq!(h.dispatch().await, 1);
    let sent = graph.sends(N1);
    assert_eq!(
        sent,
        [json!({
            "messaging_product": "whatsapp", "recipient_type": "individual",
            "to": format!("+{TO}"), "type": "text", "text": { "body": "Your order has shipped" },
            // msgproxy's id of the message, which Meta returns in the status webhooks.
            "biz_opaque_callback_data": message,
        })]
    );
    let view = h.message(&message).await;
    assert_eq!(view["status"], "sent");
    assert_eq!(view["provider_message_id"], "wamid.1");
    assert_eq!(view["session"]["id"], id.to_string());
    assert_eq!(view["template"], Value::Null);
    // The provider is recorded with the node, also for a node of the configuration file.
    let provider: String = sqlx::query_scalar("SELECT provider FROM nodes WHERE name = $1")
        .bind(META)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(provider, "meta-cloud");
}

#[sqlx::test]
async fn a_numbers_standing_at_meta_decides_whether_it_is_used(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    let with = |id: &str, change: Value| {
        let mut n = number(id, "+880 1700-000009");
        n.as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        n
    };
    graph.set_numbers(vec![
        with("1", json!({ "status": "PENDING" })),
        with("2", json!({ "status": "BANNED" })),
        with("3", json!({ "platform_type": "NOT_APPLICABLE" })),
        with("4", json!({ "health_status": { "can_send_message": "BLOCKED" } })),
        with("5", json!({ "status": "FLAGGED", "quality_rating": "RED" })),
        with("6", json!({ "health_status": { "can_send_message": "LIMITED" }, "quality_rating": "YELLOW" })),
        with("7", json!({})),
    ]);
    poll(&h).await;
    for id in ["1", "2", "3", "4", "5", "6", "7"] {
        assign(&h, META, id, "default").await;
    }
    let seen = |id: &'static str| {
        let h = &h;
        async move {
            let s = session(h, id).await;
            (
                s["eligible"].as_bool().unwrap(),
                s["reasons"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r.as_str().unwrap().to_owned())
                    .collect::<Vec<_>>(),
                s["score"].as_u64().unwrap(),
            )
        }
    };
    assert_eq!(
        seen("1").await,
        (false, vec!["status_pending".to_owned()], 0)
    );
    assert_eq!(
        seen("2").await,
        (false, vec!["status_banned".to_owned()], 0)
    );
    assert_eq!(
        seen("3").await,
        (false, vec!["status_not_on_cloud_api".to_owned()], 0)
    );
    assert_eq!(
        seen("4").await,
        (false, vec!["restricted_blocked".to_owned()], 0)
    );
    // Flagged, or limited, still sends; a lowered rating puts a number behind the others.
    assert_eq!(seen("5").await, (true, vec![], 60));
    assert_eq!(seen("6").await, (true, vec![], 85));
    assert_eq!(seen("7").await, (true, vec![], 100));

    // The best-rated number is chosen.
    accepted(&h, json!({ "to": TO, "text": "hello" })).await;
    h.dispatch().await;
    assert_eq!(graph.sends("7").len(), 1);

    // A number that is gone from the account is gone here.
    graph.set_numbers(vec![number("7", "+880 1700-000009")]);
    assert_eq!(poll(&h).await.sessions_gone, 6);
    assert_eq!(session(&h, "5").await["status"], "gone");
}

#[sqlx::test]
async fn a_cloud_api_number_has_its_own_budget_and_its_own_staleness(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    h.node_lists(vec![remote("linked", "ready", true)]).await;
    ready(&h, &graph, &[N1]).await;
    assign(&h, common::NODE, "linked", "devices").await;

    // 25 messages in a minute are more than a linked device's budget (20), and nothing to a
    // number of the official API.
    for i in 0..25 {
        accepted(
            &h,
            json!({ "to": format!("88017123456{i:02}"), "text": "hi" }),
        )
        .await;
    }
    h.dispatch().await;
    assert_eq!(graph.sends(N1).len(), 25);
    let s = session(&h, N1).await;
    assert_eq!(s["eligible"], true, "{s}");
    assert_eq!(s["sent_last_minute"], 25);
    // msgproxy keeps no daily count for it: Meta's messaging limits are the daily limit.
    assert_eq!(s["sent_last_day"], 0);

    // Not seen for two minutes: a gateway's session is stale by then (60 s), a business
    // account's number is not (it is read once a minute; 300 s).
    let aged = |secs: i32| {
        let db = h.state.db.clone();
        async move {
            sqlx::query("UPDATE sessions SET last_seen_at = now() - make_interval(secs => $1)")
                .bind(f64::from(secs))
                .execute(&db)
                .await
                .unwrap();
        }
    };
    aged(120).await;
    assert_eq!(session(&h, "linked").await["reasons"], json!(["stale"]));
    assert_eq!(session(&h, N1).await["eligible"], true);
    aged(400).await;
    assert_eq!(session(&h, N1).await["reasons"], json!(["stale"]));
}

// ---- never twice ------------------------------------------------------------------------------

#[sqlx::test]
async fn a_refusal_about_the_sender_moves_the_message_to_another_number(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    let ids = ready(&h, &graph, &[N1, N2]).await;
    // The first number (lowest id is tried first) is over its rate limit; Meta says so with
    // an error, which proves nothing was sent.
    let first = if ids[0] < ids[1] { N1 } else { N2 };
    let second = if first == N1 { N2 } else { N1 };
    graph.answers(
        first,
        vec![refusal(429, 130429, "(#130429) Rate limit hit")],
    );
    let id = accepted(&h, json!({ "to": TO, "text": "hello" })).await;
    h.dispatch().await;
    assert_eq!(graph.sends(first).len(), 1);
    assert_eq!(
        graph.sends(second).len(),
        1,
        "sent through the other number"
    );
    assert_eq!(status_of(&h, &id).await, "sent");
    let cooled = session(&h, first).await;
    assert_eq!(cooled["reasons"], json!(["cooling_down"]), "{cooled}");
    assert_eq!(cooled["consecutive_failures"], 1);
}

#[sqlx::test]
async fn a_number_that_is_gone_at_meta_does_not_fail_the_message(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    let ids = ready(&h, &graph, &[N1, N2]).await;
    let first = if ids[0] < ids[1] { N1 } else { N2 };
    let second = if first == N1 { N2 } else { N1 };
    // The number was removed at Meta a moment ago; msgproxy has not read the account since.
    // The Graph API answers "invalid parameter" (100), with the subcode for an object that
    // does not exist. That is about the number, not about the message.
    let mut gone = refusal(
        400,
        100,
        "Unsupported post request. Object with ID does not exist",
    );
    gone.body["error"]["error_subcode"] = json!(33);
    graph.answers(first, vec![gone]);
    let id = accepted(&h, json!({ "to": TO, "text": "hello" })).await;
    h.dispatch().await;
    assert_eq!(status_of(&h, &id).await, "sent");
    assert_eq!(
        graph.sends(second).len(),
        1,
        "sent through the number that is there"
    );
}

#[sqlx::test]
async fn a_refusal_about_the_message_is_final(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    ready(&h, &graph, &[N1, N2]).await;
    let refused = refusal(400, 131026, "(#131026) Message undeliverable");
    graph.answers(N1, vec![refused.clone()]);
    graph.answers(N2, vec![refused]);
    let id = accepted(&h, json!({ "to": TO, "text": "hello" })).await;
    h.dispatch().await;
    h.fast_forward().await;
    h.dispatch().await;
    let view = h.message(&id).await;
    assert_eq!(view["status"], "failed");
    assert_eq!(
        view["error"],
        "HTTP 400 131026: (#131026) Message undeliverable (details from Meta)"
    );
    assert_eq!(
        graph.sends(N1).len() + graph.sends(N2).len(),
        1,
        "not tried through the other number: it would be refused there too"
    );
    assert_eq!(view["attempts"], 1);
}

/// The answers after which nobody can say whether Meta sent the message.
fn uncertain_answers() -> Vec<(&'static str, Answer)> {
    let html = Answer {
        status: 502,
        body: json!("<html>Bad Gateway</html>"),
        delay: None,
    };
    let slow = Answer {
        status: 200,
        body: json!({ "messages": [{ "id": "wamid.LATE" }] }),
        // Longer than the node's timeout (2 s): the answer never arrives.
        delay: Some(Duration::from_secs(4)),
    };
    vec![
        (
            "an error of Meta's own",
            refusal(500, 131000, "Something went wrong"),
        ),
        ("a proxy's error page", html),
        ("no answer in time", slow),
        // Whatever its HTTP status: a code that says nothing yet proves nothing.
        (
            "an error code this version does not know",
            refusal(400, 987_654, "(#987654) Something new"),
        ),
    ]
}

#[sqlx::test]
async fn an_attempt_whose_outcome_is_not_known_is_never_repeated(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    ready(&h, &graph, &[N1, N2]).await;
    let confirm = h.state.config.meta_cloud.confirm_secs;
    for (what, answer) in uncertain_answers() {
        let before = (graph.sends(N1).len(), graph.sends(N2).len());
        // Whichever number is tried, it answers this way once.
        graph.inner.lock().unwrap().answers.clear();
        graph.answers(N1, vec![answer.clone()]);
        graph.answers(N2, vec![answer]);
        let id = accepted(&h, json!({ "to": TO, "text": what })).await;
        h.dispatch().await;
        let sent_once = || {
            let now = (graph.sends(N1).len(), graph.sends(N2).len());
            (now.0 - before.0) + (now.1 - before.1)
        };
        assert_eq!(sent_once(), 1, "{what}");
        let view = h.message(&id).await;
        assert_eq!(view["status"], "queued", "{what}: {view}");
        assert!(
            view["error"]
                .as_str()
                .unwrap()
                .starts_with("the last attempt may have been sent: waiting for the provider"),
            "{what}: {view}"
        );

        // It waits for Meta's webhook, for `confirm_secs`, and is not sent again meanwhile.
        let (pinned, wait): (bool, f64) = sqlx::query_as(
            "SELECT pinned, extract(epoch FROM next_attempt_at - now())::float8 FROM messages \
              WHERE id = $1",
        )
        .bind(Uuid::parse_str(&id).unwrap())
        .fetch_one(&h.state.db)
        .await
        .unwrap();
        assert!(pinned, "{what}");
        assert!(
            wait > confirm as f64 - 10.0 && wait <= confirm as f64,
            "{what}: {wait}"
        );
        assert_eq!(h.dispatch().await, 0, "{what}: not due before that");

        // No webhook came. The message ends `unknown`: it was sent once at most, and the
        // tenant decides what to do. Neither number got a second request.
        h.fast_forward().await;
        h.dispatch().await;
        let view = h.message(&id).await;
        assert_eq!(view["status"], "unknown", "{what}: {view}");
        assert!(
            view["error"]
                .as_str()
                .unwrap()
                .contains("cannot be sent again"),
            "{what}: {view}"
        );
        assert_eq!(sent_once(), 1, "{what}: never a second request");
        assert_eq!(view["attempts"], 1);
        h.fast_forward().await;
    }
}

#[sqlx::test]
async fn metas_webhook_settles_an_attempt_whose_answer_was_lost(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    ready(&h, &graph, &[N1]).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    let lost = || refusal(500, 131016, "Service unavailable");
    let with_id = |wamid: &str, state: &str, id: &str| {
        let mut s = status(wamid, state);
        s["biz_opaque_callback_data"] = json!(id);
        statuses(N1, vec![s])
    };

    // The answer was lost, but Meta did send the message: its `sent` webhook carries the id
    // msgproxy gave the message, and that settles it.
    graph.answers(N1, vec![lost()]);
    let first = accepted(&h, json!({ "to": TO, "text": "one" })).await;
    h.dispatch().await;
    assert_eq!(status_of(&h, &first).await, "queued");
    assert_eq!(
        hook(&h, &with_id("wamid.SETTLED", "sent", &first)).await,
        StatusCode::OK
    );
    let view = h.message(&first).await;
    assert_eq!(view["status"], "sent", "{view}");
    assert_eq!(view["provider_message_id"], "wamid.SETTLED");
    assert_eq!(view["error"], Value::Null);
    assert!(view["sent_at"].is_string());
    // From here on it is a sent message like any other, found by Meta's id.
    assert_eq!(
        hook(
            &h,
            &statuses(N1, vec![status("wamid.SETTLED", "delivered")])
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(status_of(&h, &first).await, "delivered");
    // It is not sent again when its turn in the queue would have come.
    h.fast_forward().await;
    assert_eq!(h.dispatch().await, 0);
    assert_eq!(graph.sends(N1).len(), 1);

    // The webhook can also come after msgproxy gave up waiting: `unknown` becomes what it was.
    graph.answers(N1, vec![lost()]);
    let second = accepted(&h, json!({ "to": TO, "text": "two" })).await;
    h.dispatch().await;
    h.fast_forward().await;
    h.dispatch().await;
    assert_eq!(status_of(&h, &second).await, "unknown");
    assert_eq!(
        hook(&h, &with_id("wamid.LATE", "delivered", &second)).await,
        StatusCode::OK
    );
    let view = h.message(&second).await;
    assert_eq!(view["status"], "delivered", "{view}");
    assert_eq!(view["provider_message_id"], "wamid.LATE");

    // And when Meta reports that it failed after all, the message is failed, not unknown.
    graph.answers(N1, vec![lost()]);
    let third = accepted(&h, json!({ "to": TO, "text": "three" })).await;
    h.dispatch().await;
    let mut failed = status("wamid.FAILED", "failed");
    failed["biz_opaque_callback_data"] = json!(third);
    failed["errors"] = json!([{ "code": 131026, "title": "Message undeliverable" }]);
    assert_eq!(hook(&h, &statuses(N1, vec![failed])).await, StatusCode::OK);
    let view = h.message(&third).await;
    assert_eq!(view["status"], "failed");
    assert_eq!(view["error"], "meta 131026: Message undeliverable");
    assert_eq!(view["sent_at"], Value::Null);

    // The id only settles a message that is waiting to be settled, on the number it went
    // through. A message that was plainly not sent is not turned into a sent one.
    graph.answers(N1, vec![refusal(400, 131030, "not in allowed list")]);
    let refused = accepted(&h, json!({ "to": TO, "text": "four" })).await;
    h.fast_forward().await;
    h.dispatch().await;
    assert_eq!(status_of(&h, &refused).await, "failed");
    assert_eq!(
        hook(&h, &with_id("wamid.NOPE", "sent", &refused)).await,
        StatusCode::OK
    );
    assert_eq!(status_of(&h, &refused).await, "failed");
    // Nor is one that Meta refused for now and that waits to be tried again: it was not
    // sent, whatever a webhook with its id may claim, and it is still to be sent once.
    graph.answers(N1, vec![refusal(429, 130429, "rate limit")]);
    let waiting = accepted(&h, json!({ "to": TO, "text": "five" })).await;
    h.fast_forward().await;
    h.dispatch().await;
    assert_eq!(status_of(&h, &waiting).await, "queued");
    assert_eq!(
        hook(&h, &with_id("wamid.EARLY", "sent", &waiting)).await,
        StatusCode::OK
    );
    assert_eq!(status_of(&h, &waiting).await, "queued");
    h.fast_forward().await;
    h.dispatch().await;
    let view = h.message(&waiting).await;
    assert_eq!(view["status"], "sent");
    assert_ne!(view["provider_message_id"], "wamid.EARLY");

    // The tenant heard of each change once.
    h.deliver().await;
    let mut told: Vec<(String, String)> = deliveries(&rx)
        .await
        .iter()
        .map(|d| {
            (
                d.body["data"]["message"]["id"].as_str().unwrap().to_owned(),
                d.body["type"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    told.sort();
    let mut expected = vec![
        (first.clone(), "message.sent".to_owned()),
        (first, "message.delivered".to_owned()),
        (second.clone(), "message.unknown".to_owned()),
        (second, "message.delivered".to_owned()),
        (third, "message.failed".to_owned()),
        (refused, "message.failed".to_owned()),
        (waiting, "message.sent".to_owned()),
    ];
    expected.sort();
    assert_eq!(told, expected);
}

#[sqlx::test]
async fn an_attempt_is_only_settled_by_a_status_for_the_number_it_went_through(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    ready(&h, &graph, &[N1, N2]).await;
    // The second number is another tenant's, which has an unsettled attempt of its own.
    let (other, other_key) = h.tenant("other").await;
    store::assign_session(
        &h.state.db,
        META,
        N2,
        other,
        "default",
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    let lost = || refusal(500, 131016, "Service unavailable");
    graph.answers(N1, vec![lost()]);
    graph.answers(N2, vec![lost()]);
    let mine = accepted(&h, json!({ "to": TO, "text": "mine" })).await;
    let (accepted_as, theirs) = h
        .call(
            "POST",
            "/v1/messages",
            Some(&other_key),
            &[],
            Some(json!({ "to": TO, "text": "theirs" })),
        )
        .await;
    assert_eq!(accepted_as, StatusCode::ACCEPTED, "{theirs}");
    let theirs = theirs["id"].as_str().unwrap().to_owned();
    h.dispatch().await;
    let status_in_db = |id: &str| {
        let (db, id) = (h.state.db.clone(), Uuid::parse_str(id).unwrap());
        async move {
            sqlx::query_scalar::<_, String>("SELECT status FROM messages WHERE id = $1")
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap()
        }
    };
    let claim = |number: &str, id: &str, wamid: &str| {
        let mut s = status(wamid, "sent");
        s["biz_opaque_callback_data"] = json!(id);
        statuses(number, vec![s])
    };
    // A status that names this tenant's message but arrives for the other number (the other
    // tenant's) settles nothing, and neither does the reverse.
    assert_eq!(hook(&h, &claim(N2, &mine, "wamid.X")).await, StatusCode::OK);
    assert_eq!(
        hook(&h, &claim(N1, &theirs, "wamid.Y")).await,
        StatusCode::OK
    );
    assert_eq!(status_in_db(&mine).await, "queued");
    assert_eq!(status_in_db(&theirs).await, "queued");
    // An id that is no message's, and one that is no id at all, are nothing either.
    assert_eq!(
        hook(&h, &claim(N1, &Uuid::new_v4().to_string(), "wamid.Z")).await,
        StatusCode::OK
    );
    assert_eq!(
        hook(&h, &claim(N1, "not-a-uuid", "wamid.Z")).await,
        StatusCode::OK
    );
    assert_eq!(status_in_db(&mine).await, "queued");
    // For the number each went through, it does.
    assert_eq!(
        hook(&h, &claim(N1, &mine, "wamid.MINE")).await,
        StatusCode::OK
    );
    assert_eq!(status_in_db(&mine).await, "sent");
    assert_eq!(status_in_db(&theirs).await, "queued");
    assert_eq!(
        hook(&h, &claim(N2, &theirs, "wamid.THEIRS")).await,
        StatusCode::OK
    );
    assert_eq!(status_in_db(&theirs).await, "sent");
}

#[sqlx::test]
async fn a_message_taken_over_from_a_stopped_worker_is_not_sent_again(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    let sessions = ready(&h, &graph, &[N1]).await;
    let id = accepted(&h, json!({ "to": TO, "text": "hello" })).await;
    let message = Uuid::parse_str(&id).unwrap();
    // A worker claimed the message, chose the number, and stopped: nobody knows whether its
    // request reached Meta. Its lease has run out.
    sqlx::query(
        "UPDATE messages SET status = 'sending', session_id = $2, attempts = 1, \
                             lease_id = gen_random_uuid(), locked_until = now() - interval '1 second' \
          WHERE id = $1",
    )
    .bind(message)
    .bind(sessions[0])
    .execute(&h.state.db)
    .await
    .unwrap();

    assert_eq!(h.dispatch().await, 1, "taken over");
    assert!(
        graph.sends(N1).is_empty(),
        "and not sent: it may have been already"
    );
    let view = h.message(&id).await;
    assert_eq!(view["status"], "queued");
    assert!(
        view["error"]
            .as_str()
            .unwrap()
            .contains("waiting for the provider"),
        "{view}"
    );
    // The webhook has the time it would have had after an attempt of this worker's own.
    h.fast_forward().await;
    h.dispatch().await;
    assert_eq!(status_of(&h, &id).await, "unknown");
    assert!(graph.sends(N1).is_empty());
}

#[sqlx::test]
async fn a_status_that_arrives_before_the_send_is_recorded_is_not_lost(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    ready(&h, &graph, &[N1]).await;
    // Meta accepts, and its webhooks overtake its own answer to the send.
    graph.answers(
        N1,
        vec![Answer {
            status: 200,
            body: json!({ "messages": [{ "id": "wamid.FAST" }] }),
            delay: Some(Duration::from_millis(700)),
        }],
    );
    let id = accepted(&h, json!({ "to": TO, "text": "hello" })).await;
    let dispatching = {
        let state = h.state.clone();
        tokio::spawn(async move { msgproxy::dispatcher::dispatch_once(&state).await.unwrap() })
    };
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(status_of(&h, &id).await, "sending");
    let mut sent = status("wamid.FAST", "sent");
    sent["biz_opaque_callback_data"] = json!(id);
    let mut delivered = status("wamid.FAST", "delivered");
    delivered["biz_opaque_callback_data"] = json!(id);
    assert_eq!(
        hook(&h, &statuses(N1, vec![sent, delivered])).await,
        StatusCode::OK
    );
    assert_eq!(status_of(&h, &id).await, "delivered");
    // The answer to the send arrives last and changes nothing back.
    assert_eq!(dispatching.await.unwrap(), 1);
    let view = h.message(&id).await;
    assert_eq!(view["status"], "delivered", "{view}");
    assert_eq!(view["provider_message_id"], "wamid.FAST");
    assert_eq!(graph.sends(N1).len(), 1);
}

// ---- templates --------------------------------------------------------------------------------

fn order_update() -> Value {
    json!({
        "name": "order_update", "language": "en_US",
        "components": [{ "type": "body", "parameters": [{ "type": "text", "text": "A-17" }] }]
    })
}

#[sqlx::test]
async fn a_template_goes_through_the_official_api_and_nowhere_else(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    // A pool with a linked device only: nothing in it can send a template.
    h.node_lists(vec![remote("linked", "ready", true)]).await;
    ready(&h, &graph, &[]).await;
    assign(&h, common::NODE, "linked", "default").await;
    let (status, body) = h
        .send(json!({ "to": TO, "template": order_update() }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "template_not_supported");
    let (status, body) = h
        .send(json!({ "to": TO, "template": order_update(), "session": session(&h, "linked").await["id"] }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // With a number of the official API in the pool, the template goes through it, although
    // the linked device is the better session for a text (the number's rating is lower).
    let mut rated_lower = number(N1, "+880 1700-000001");
    rated_lower["quality_rating"] = json!("YELLOW");
    graph.set_numbers(vec![rated_lower]);
    poll(&h).await;
    assign(&h, META, N1, "default").await;
    let id = accepted(&h, json!({ "to": TO, "template": order_update() })).await;
    let view = h.message(&id).await;
    assert_eq!(view["template"], "order_update");
    h.dispatch().await;
    assert_eq!(
        graph.sends(N1),
        [json!({
            "messaging_product": "whatsapp", "recipient_type": "individual",
            "to": format!("+{TO}"), "type": "template",
            "template": {
                "name": "order_update", "language": { "code": "en_US" },
                "components": [
                    { "type": "body", "parameters": [{ "type": "text", "text": "A-17" }] }
                ]
            },
            "biz_opaque_callback_data": id,
        })]
    );
    assert_eq!(status_of(&h, &id).await, "sent");
    assert!(
        h.sends_to("linked").await.is_empty(),
        "never as a text through a linked device"
    );

    // The number cannot send right now: the template waits for it. It is never handed to
    // the linked device, however healthy that is.
    graph.answers(N1, vec![refusal(429, 130429, "rate limit")]);
    let waiting = accepted(&h, json!({ "to": TO, "template": order_update() })).await;
    h.dispatch().await;
    assert_eq!(status_of(&h, &waiting).await, "queued");
    assert!(h.sends_to("linked").await.is_empty());
    h.fast_forward().await;
    h.dispatch().await;
    assert_eq!(status_of(&h, &waiting).await, "sent");

    // The number is taken from the tenant while a template waits: nothing is left that
    // could send it, and it says so instead of waiting for its deadline.
    graph.answers(N1, vec![refusal(429, 130429, "rate limit")]);
    let stranded = accepted(&h, json!({ "to": TO, "template": order_update() })).await;
    h.dispatch().await;
    let mut tx = h.state.db.begin().await.unwrap();
    store::unassign_session(&mut tx, META, N1, OffsetDateTime::now_utc())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    h.fast_forward().await;
    h.dispatch().await;
    let view = h.message(&stranded).await;
    assert_eq!(view["status"], "failed");
    assert!(
        view["error"]
            .as_str()
            .unwrap()
            .starts_with("no_template_session"),
        "{view}"
    );
    assert!(h.sends_to("linked").await.is_empty());
}

#[sqlx::test]
async fn a_message_is_a_text_or_a_template_and_a_template_is_checked(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    ready(&h, &graph, &[N1]).await;
    let refused = |body: Value, code: &'static str| {
        let h = &h;
        async move {
            let (status, answer) = h.send(body.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {answer}");
            assert_eq!(answer["error"]["code"], code, "{body}: {answer}");
        }
    };
    refused(json!({ "to": TO }), "invalid_content").await;
    refused(
        json!({ "to": TO, "text": "x", "template": order_update() }),
        "invalid_content",
    )
    .await;
    for (bad, why) in [
        (json!({ "name": "", "language": "en" }), "an empty name"),
        (
            json!({ "name": "order update", "language": "en" }),
            "a name with a space",
        ),
        (json!({ "name": "x", "language": "" }), "no language"),
        (
            json!({ "name": "x", "language": "en-US;drop" }),
            "a language that is none",
        ),
        (
            json!({ "name": "x", "language": "en", "components": ["text"] }),
            "a component that is no object",
        ),
        (
            json!({ "name": "x", "language": "en", "components": [{ "type": "body", "parameters": [{ "type": "text", "text": "a\u{0}b" }] }] }),
            "a NUL",
        ),
    ] {
        let (status, answer) = h.send(json!({ "to": TO, "template": bad })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{why}: {answer}");
        assert_eq!(
            answer["error"]["code"], "invalid_template",
            "{why}: {answer}"
        );
    }
    // A field the API does not know is a mistake, not something to drop.
    let (status, _) = h
        .send(json!({ "to": TO, "template": { "name": "x", "language": "en", "parameters": [] } }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    refused(json!({ "to": TO, "text": "a\u{0}b" }), "invalid_text").await;
    assert_eq!(h.count("SELECT count(*) FROM messages").await, 0);

    // The idempotency key covers the template and its parameters.
    let send = |template: Value| {
        let h = &h;
        async move {
            h.call(
                "POST",
                "/v1/messages",
                Some(&h.key),
                &[("idempotency-key", "order-17")],
                Some(json!({ "to": TO, "template": template })),
            )
            .await
        }
    };
    let (status, first) = send(order_update()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let (status, again) = send(order_update()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again["id"], first["id"]);
    let mut other = order_update();
    other["components"][0]["parameters"][0]["text"] = json!("B-18");
    let (status, body) = send(other).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "idempotency_key_reused");
    // A template without parameters is sent without components.
    let bare = accepted(
        &h,
        json!({ "to": TO, "template": { "name": "hello_world", "language": "en_US" } }),
    )
    .await;
    h.dispatch().await;
    let sent = graph.sends(N1);
    let body = sent
        .iter()
        .find(|b| b["biz_opaque_callback_data"] == bare.as_str())
        .unwrap();
    assert_eq!(
        body["template"],
        json!({ "name": "hello_world", "language": { "code": "en_US" }, "components": [] })
    );
    // The audit record names the template, not what was put into it.
    let detail: String = sqlx::query_scalar(
        "SELECT detail::text FROM audit_log WHERE action = 'message.create' ORDER BY id LIMIT 1",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert!(
        detail.contains("order_update") && !detail.contains("A-17"),
        "{detail}"
    );
}

// ---- Meta's webhooks -------------------------------------------------------------------------

#[sqlx::test]
async fn meta_verifies_the_callback_url_with_the_operators_token(db: PgPool) {
    let (h, _graph, _server) = harness(db).await;
    let get = |node: &'static str, query: String| {
        let h = &h;
        async move {
            let request = Request::builder()
                .method("GET")
                .uri(format!("/v1/hooks/meta/{node}?{query}"))
                .body(Body::empty())
                .unwrap();
            let response = tower::ServiceExt::oneshot(h.app.clone(), request)
                .await
                .unwrap();
            let status = response.status();
            let kind = response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let body = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap()
                .to_bytes();
            (status, kind, String::from_utf8_lossy(&body).into_owned())
        }
    };
    let asked = |token: &str| {
        format!("hub.mode=subscribe&hub.challenge=1158201444&hub.verify_token={token}")
    };
    // The challenge comes back as it is, as plain text.
    assert_eq!(
        get(META, asked(VERIFY)).await,
        (
            StatusCode::OK,
            "text/plain; charset=utf-8".to_owned(),
            "1158201444".to_owned()
        )
    );
    for (query, why) in [
        (asked("another-token-0123456789"), "another token"),
        (asked(""), "no token"),
        (
            format!("hub.mode=unsubscribe&hub.challenge=1&hub.verify_token={VERIFY}"),
            "another mode",
        ),
        (
            format!("hub.mode=subscribe&hub.verify_token={VERIFY}"),
            "no challenge",
        ),
        (String::new(), "nothing"),
    ] {
        let (status, _, body) = get(META, query).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{why}");
        assert!(!body.contains(VERIFY), "{why}: the token is never told");
    }
    // A gateway is not verified this way, and neither is a node that does not exist.
    assert_eq!(
        get(common::NODE, asked(VERIFY)).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(get("nowhere", asked(VERIFY)).await.0, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn statuses_from_meta_move_a_message_forward_once_and_only_its_own(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    ready(&h, &graph, &[N1, N2]).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    let send = |text: &'static str| {
        let h = &h;
        async move {
            let id = accepted(h, json!({ "to": TO, "text": text })).await;
            h.dispatch().await;
            let view = h.message(&id).await;
            assert_eq!(view["status"], "sent");
            (id, view["provider_message_id"].as_str().unwrap().to_owned())
        }
    };
    let (a, wamid_a) = send("a").await;
    let through = if graph.sends(N1).len() == 1 { N1 } else { N2 };
    let other = if through == N1 { N2 } else { N1 };

    // Only a request signed with the app's secret is listened to.
    let delivered = statuses(through, vec![status(&wamid_a, "delivered")]);
    assert_eq!(
        notify(&h, META, "another-secret-0123456789", &delivered).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        notify(&h, common::NODE, common::WEBHOOK_SECRET, &delivered).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(status_of(&h, &a).await, "sent");
    // Nor does the account's secret open the route of the gateways' webhooks.
    let as_a_gateway = json!({ "event": "message.ack", "sessionId": through,
        "data": { "messageId": wamid_a, "status": "delivered" } });
    let raw = as_a_gateway.to_string();
    let request = Request::builder()
        .method("POST")
        .uri(format!("/v1/hooks/openwa/{META}"))
        .header(
            "x-openwa-signature",
            common::sign(APP_SECRET, raw.as_bytes()),
        )
        .body(Body::from(raw))
        .unwrap();
    assert_eq!(h.raw(request).await.0, StatusCode::NOT_FOUND);
    assert_eq!(status_of(&h, &a).await, "sent");
    // The same message id reported for another number is not this message.
    assert_eq!(
        hook(&h, &statuses(other, vec![status(&wamid_a, "delivered")])).await,
        StatusCode::OK
    );
    assert_eq!(status_of(&h, &a).await, "sent");

    // Delivered, read; each repeated, as Meta does when it is not sure it was heard.
    for state in [
        "delivered",
        "delivered",
        "read",
        "read",
        "delivered",
        "sent",
    ] {
        assert_eq!(
            hook(&h, &statuses(through, vec![status(&wamid_a, state)])).await,
            StatusCode::OK
        );
    }
    assert_eq!(status_of(&h, &a).await, "read", "forward only");

    // Read without delivered, in one notification with another message's failure.
    let (b, wamid_b) = send("b").await;
    let (c, wamid_c) = send("c").await;
    let mut failed = status(&wamid_c, "failed");
    failed["errors"] = json!([{
        "code": 131047, "title": "Re-engagement message", "message": "Re-engagement message",
        "error_data": { "details": "More than 24 hours have passed since the customer last replied." }
    }]);
    let both = json!({ "object": "whatsapp_business_account", "entry": [{ "id": ACCOUNT, "changes": [
        { "field": "messages", "value": { "messaging_product": "whatsapp",
            "metadata": { "phone_number_id": N1 },
            "statuses": [status(&wamid_b, "read"), failed.clone(), status(&wamid_b, "played")] } },
        { "field": "messages", "value": { "messaging_product": "whatsapp",
            "metadata": { "phone_number_id": N2 },
            "statuses": [status(&wamid_b, "read"), failed] } },
        { "field": "account_update", "value": { "event": "ACCOUNT_VIOLATION" } }
    ]}]});
    assert_eq!(hook(&h, &both).await, StatusCode::OK);
    assert_eq!(status_of(&h, &b).await, "read");
    let view = h.message(&c).await;
    assert_eq!(view["status"], "failed");
    assert_eq!(
        view["error"],
        "meta 131047: Re-engagement message (More than 24 hours have passed since the customer \
         last replied.)"
    );
    // A failure reported after a delivery does not undo the delivery.
    let mut late = status(&wamid_a, "failed");
    late["errors"] = json!([{ "code": 131000, "title": "Something went wrong" }]);
    hook(&h, &statuses(through, vec![late])).await;
    assert_eq!(status_of(&h, &a).await, "read");

    // What is no notification about messages is taken and ignored, never refused.
    for body in [
        json!({ "object": "page", "entry": [] }),
        json!({ "object": "whatsapp_business_account" }),
        json!({ "object": "whatsapp_business_account", "entry": "none" }),
        json!({ "object": "whatsapp_business_account", "entry": [{ "id": ACCOUNT, "changes": [
            { "field": "messages", "value": { "statuses": [{ "id": 7 }, "x", { "id": "a\u{0}b", "status": "read" }] } },
            { "field": "messages", "value": { "metadata": { "phone_number_id": "9\u{0}" }, "statuses": [status("w", "read")] } }
        ]}]}),
        statuses(through, vec![status("wamid.nobody-sent-this", "delivered")]),
        envelope(
            "999999",
            through,
            json!({ "statuses": [status(&wamid_b, "delivered")] }),
        ),
    ] {
        assert_eq!(hook(&h, &body).await, StatusCode::OK, "{body}");
    }
    // A body that is not JSON is refused (it could only be a mistake, and Meta sends none).
    let request = Request::builder()
        .method("POST")
        .uri(format!("/v1/hooks/meta/{META}"))
        .header("x-hub-signature-256", common::sign(APP_SECRET, b"{"))
        .body(Body::from("{"))
        .unwrap();
    assert_eq!(h.raw(request).await.0, StatusCode::UNPROCESSABLE_ENTITY);

    // The tenant heard of each change once.
    h.deliver().await;
    let mut told: Vec<(String, String)> = deliveries(&rx)
        .await
        .iter()
        .map(|d| {
            (
                d.body["data"]["message"]["id"].as_str().unwrap().to_owned(),
                d.body["type"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    told.sort();
    let mut expected: Vec<(String, String)> = [
        (&a, "message.sent"),
        (&a, "message.delivered"),
        (&a, "message.read"),
        (&b, "message.sent"),
        (&b, "message.read"),
        (&c, "message.sent"),
        (&c, "message.failed"),
    ]
    .into_iter()
    .map(|(id, kind)| (id.clone(), kind.to_owned()))
    .collect();
    expected.sort();
    assert_eq!(told, expected);
}

#[sqlx::test]
async fn a_message_to_a_number_reaches_the_tenant_that_uses_it_once(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    let sessions = ready(&h, &graph, &[N1, N2]).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    // The second number is another tenant's.
    let (other, other_key) = h.tenant("other").await;
    store::assign_session(
        &h.state.db,
        META,
        N2,
        other,
        "default",
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    let other_rx = receiver(200).await;
    h.set_webhook(&other_key, &hook_url(&other_rx)).await;

    let first = inbound(N1, "wamid.IN1", TO, "Is my order ready?");
    assert_eq!(hook(&h, &first).await, StatusCode::OK);
    // Meta delivers again whatever it is not sure was received.
    assert_eq!(hook(&h, &first).await, StatusCode::OK);
    assert_eq!(
        hook(&h, &inbound(N2, "wamid.IN2", TO, "for the other tenant")).await,
        StatusCode::OK
    );
    // A group's message, a notice of the system, a number nobody uses, an account that is
    // no node: none is anybody's to receive.
    let mut group = inbound(N1, "wamid.GROUP", TO, "to a group");
    group["entry"][0]["changes"][0]["value"]["messages"][0]["group_id"] = json!("120363");
    let mut system = inbound(N1, "wamid.SYS", TO, "x");
    system["entry"][0]["changes"][0]["value"]["messages"][0]["type"] = json!("system");
    for ignored in [
        group,
        system,
        inbound("555", "wamid.NOBODY", TO, "to an unknown number"),
        envelope(
            "999999",
            N1,
            json!({ "messages": [{ "from": TO, "id": "wamid.ELSE", "type": "text", "text": { "body": "x" } }] }),
        ),
    ] {
        assert_eq!(hook(&h, &ignored).await, StatusCode::OK);
    }
    // A user known by an id only, with text that is hard to store.
    let nameless = envelope(
        ACCOUNT,
        N1,
        json!({
            "contacts": [{ "profile": { "name": "Sheena" }, "user_id": "US.13491208655302741918" }],
            "messages": [{ "from_user_id": "US.13491208655302741918", "id": "wamid.IN3",
                "timestamp": "1764324000", "type": "image",
                "image": { "id": "media-1", "mime_type": "image/jpeg", "sha256": "x", "caption": "see\u{0} this" } }]
        }),
    );
    assert_eq!(hook(&h, &nameless).await, StatusCode::OK);

    assert_eq!(h.deliver().await, 3);
    let got = deliveries(&rx).await;
    assert_eq!(
        got.len(),
        2,
        "one event per message, for this tenant's number only"
    );
    let by_id = |id: &str| {
        got.iter()
            .find(|d| d.body["data"]["message"]["id"] == id)
            .unwrap_or_else(|| panic!("no event for {id}"))
            .body["data"]
            .clone()
    };
    assert_eq!(
        by_id("wamid.IN1"),
        json!({
            "session": { "id": sessions[0], "phone": "8801700000001" },
            "message": {
                "id": "wamid.IN1", "from": TO, "chat_id": TO, "sender_name": "Karim",
                "type": "chat", "text": "Is my order ready?", "sent_at": "2025-11-28T10:00:00Z",
                "forwarded": false, "media": null, "quoted": null,
            }
        })
    );
    let image = by_id("wamid.IN3")["message"].clone();
    assert_eq!(image["from"], Value::Null);
    assert_eq!(image["chat_id"], "US.13491208655302741918");
    assert_eq!(image["text"], "see this");
    assert_eq!(image["media"]["mimetype"], "image/jpeg");
    assert!(
        !image.to_string().contains("media-1"),
        "media is described, not passed on"
    );
    let theirs = deliveries(&other_rx).await;
    assert_eq!(theirs.len(), 1);
    assert_eq!(
        theirs[0].body["data"]["message"]["text"],
        "for the other tenant"
    );
}

#[sqlx::test]
async fn one_callback_url_serves_every_account_of_the_app_and_no_other(db: PgPool) {
    // Two business accounts under one Meta app (one secret), and a third under another app.
    let second = MockServer::start().await;
    let foreign = MockServer::start().await;
    let (second_uri, foreign_uri) = (second.uri(), foreign.uri());
    let (h, graph, _server) = harness_with(db, |c| {
        c.nodes.push(meta_node("meta-2", "222222", &second_uri));
        let mut other_app = meta_node("meta-3", "333333", &foreign_uri);
        other_app.webhook_secret = "the-secret-of-another-app".to_owned();
        c.nodes.push(other_app);
    })
    .await;
    ready(&h, &graph, &[N1]).await;
    let rx = receiver(200).await;
    h.set_webhook(&h.key, &hook_url(&rx)).await;
    // A number of each of the other accounts, known and assigned.
    let now = OffsetDateTime::now_utc();
    for (node, number) in [("meta-2", "2001"), ("meta-3", "3001")] {
        sqlx::query(
            "INSERT INTO sessions (id, node, remote_id, tenant_id, status, engine_loaded, last_seen_at) \
             VALUES (gen_random_uuid(), $1, $2, $3, 'ready', true, $4)",
        )
        .bind(node)
        .bind(number)
        .bind(h.tenant_id)
        .bind(now)
        .execute(&h.state.db)
        .await
        .unwrap();
    }
    let message = |account: &str, number: &str, id: &str| {
        envelope(
            account,
            number,
            json!({ "messages": [{
                "from": TO, "id": id, "timestamp": "1764324000", "type": "text", "text": { "body": id }
            }]}),
        )
    };
    // Meta posts everything of the app to the one URL the app has: the first node's.
    assert_eq!(
        hook(&h, &message("222222", "2001", "for-the-second-account")).await,
        StatusCode::OK
    );
    // An entry for the account of another app, signed with this app's secret, is nobody's.
    assert_eq!(
        hook(&h, &message("333333", "3001", "forged-for-the-third")).await,
        StatusCode::OK
    );
    // And a number is only ever looked up within its own account.
    assert_eq!(
        hook(&h, &message(ACCOUNT, "2001", "wrong-account")).await,
        StatusCode::OK
    );
    h.deliver().await;
    let got: Vec<String> = deliveries(&rx)
        .await
        .iter()
        .map(|d| d.body["data"]["message"]["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(got, ["for-the-second-account"]);
}

// ---- polling ----------------------------------------------------------------------------------

#[sqlx::test]
async fn an_account_is_read_once_per_interval_by_all_instances_together(db: PgPool) {
    let (h, graph, _server) = harness(db.clone()).await;
    graph.set_numbers(vec![number(N1, "+880 1700-000001")]);
    let first = h.poll().await;
    assert_eq!((first.nodes_ok, first.nodes_not_due), (2, 0));
    assert_eq!(graph.lists(), 1);
    // The gateway is polled every time; the account is not due again for a minute, on this
    // instance or any other.
    let second = msgproxy::state::AppState::new(db, (*h.state.config).clone()).unwrap();
    for state in [&h.state, &second, &h.state] {
        let report = msgproxy::poller::poll_once(state, OffsetDateTime::now_utc()).await;
        assert_eq!((report.nodes_ok, report.nodes_not_due), (1, 1));
    }
    assert_eq!(graph.lists(), 1);
    // A minute later, one of them reads it.
    let later = OffsetDateTime::now_utc() + time::Duration::seconds(61);
    let (a, b) = tokio::join!(
        msgproxy::poller::poll_once(&h.state, later),
        msgproxy::poller::poll_once(&second, later)
    );
    assert_eq!(a.nodes_not_due + b.nodes_not_due, 1);
    assert_eq!(graph.lists(), 2);
}

#[sqlx::test]
async fn being_asked_too_often_is_not_held_against_the_account_but_a_dead_token_is(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    ready(&h, &graph, &[N1]).await;
    let failures = || async {
        sqlx::query_scalar::<_, i32>("SELECT consecutive_failures FROM nodes WHERE name = $1")
            .bind(META)
            .fetch_one(&h.state.db)
            .await
            .unwrap()
    };
    // Meta's limit on management calls: the account is there, and so are its numbers.
    for code in [4, 80007, 80008] {
        graph.inner.lock().unwrap().list_answer = Some(refusal(400, code, "too many calls"));
        sqlx::query("UPDATE sessions SET last_seen_at = now() - interval '6 minutes'")
            .execute(&h.state.db)
            .await
            .unwrap();
        let report = poll(&h).await;
        assert_eq!(
            (report.nodes_failed, report.nodes_not_due),
            (0, 1),
            "{code}"
        );
        assert_eq!(failures().await, 0, "{code}");
        let s = session(&h, N1).await;
        assert_eq!(
            s["eligible"], true,
            "{code}: its numbers are not let go stale: {s}"
        );
    }
    // A token that no longer works is the account failing: nothing can be sent with it.
    graph.inner.lock().unwrap().list_answer = Some(refusal(401, 190, "Invalid OAuth access token"));
    for expected in 1..=3 {
        assert_eq!(poll(&h).await.nodes_failed, 1);
        assert_eq!(failures().await, expected);
    }
    assert_eq!(
        session(&h, N1).await["reasons"],
        json!(["node_circuit_open"])
    );
    let error: String = sqlx::query_scalar("SELECT last_error FROM nodes WHERE name = $1")
        .bind(META)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert!(error.contains("190") && !error.contains(TOKEN), "{error}");
}

/// The account's circuit has been open for its whole open period; its numbers were read (or
/// tried) just now, so by the interval alone they would not be due.
async fn end_open_period(h: &Harness) {
    sqlx::query(
        "UPDATE nodes SET circuit_open_until = now() - interval '1 second', \
                          poll_claimed_at = now() WHERE name = $1",
    )
    .bind(META)
    .execute(&h.state.db)
    .await
    .unwrap();
}

#[sqlx::test]
async fn a_failing_account_is_asked_again_soon_and_its_circuit_is_probed_on_time(db: PgPool) {
    let (h, graph, _server) = harness(db).await;
    ready(&h, &graph, &[N1]).await;
    let row = || async {
        sqlx::query_as::<_, (i32, bool)>(
            "SELECT consecutive_failures, circuit_opened_at IS NOT NULL FROM nodes WHERE name = $1",
        )
        .bind(META)
        .fetch_one(&h.state.db)
        .await
        .unwrap()
    };
    let at = |secs: i64| OffsetDateTime::now_utc() + time::Duration::seconds(secs);
    let poll_at = |secs: i64| {
        let state = h.state.clone();
        async move { msgproxy::poller::poll_once(&state, at(secs)).await }
    };
    // The account was read a moment ago (by `ready`), so it is not due for a minute. Then
    // its token stops working.
    graph.inner.lock().unwrap().list_answer = Some(refusal(401, 190, "Invalid OAuth access token"));
    assert_eq!(poll_at(5).await.nodes_not_due, 1);
    assert_eq!(poll_at(61).await.nodes_failed, 1);
    assert_eq!(row().await, (1, false));
    // A failed reading is tried again after a quarter of a minute, not after a whole one...
    assert_eq!(poll_at(66).await.nodes_not_due, 1);
    assert_eq!(poll_at(77).await.nodes_failed, 1);
    assert_eq!(poll_at(93).await.nodes_failed, 1);
    // ...so the circuit opens (three failures) within the minute after the first.
    assert_eq!(row().await, (3, true));
    let lists = graph.lists();
    assert_eq!(poll_at(95).await.nodes_skipped, 1, "open: not asked");
    assert_eq!(graph.lists(), lists);

    // The open period ends. The probe is the breaker's to pace: it is made at once, although
    // the account's interval is not over.
    end_open_period(&h).await;
    assert_eq!(h.poll().await.nodes_failed, 1, "probed, and still failing");
    assert_eq!(graph.lists(), lists + 1);
    // A new token is in place. The next probe finds the account well and closes the circuit.
    end_open_period(&h).await;
    graph.inner.lock().unwrap().list_answer = None;
    assert_eq!(h.poll().await.nodes_ok, 2);
    assert_eq!(row().await, (0, false));
    assert_eq!(session(&h, N1).await["eligible"], true);

    // A probe that is told "asked too often" was answered by an account that is there: the
    // circuit closes on that, too.
    sqlx::query(
        "UPDATE nodes SET circuit_opened_at = now(), circuit_open_until = now() - interval '1 second', \
                          consecutive_failures = 3 WHERE name = $1",
    )
    .bind(META)
    .execute(&h.state.db)
    .await
    .unwrap();
    graph.inner.lock().unwrap().list_answer = Some(refusal(400, 80007, "too many calls"));
    assert_eq!(h.poll().await.nodes_failed, 0);
    assert_eq!(row().await, (0, false));
    assert_eq!(session(&h, N1).await["eligible"], true);
}

#[sqlx::test]
async fn what_only_a_gateway_has_is_not_tried_on_a_business_account(db: PgPool) {
    // With a public URL msgproxy registers its webhook on gateways' sessions; with a plan
    // that allows it, tenants create sessions; after an outage sessions are started again.
    let (h, graph, server) = harness_with(db, |c| {
        c.public_url = Some("http://msgproxy.test:8080".to_owned());
    })
    .await;
    h.set_plan(
        h.tenant_id,
        store::PlanRow {
            max_sessions: Some(5),
            ..common::plan("team")
        },
    )
    .await;
    let ids = ready(&h, &graph, &[N1]).await;
    // An outage of the account, and its return with the number not connected.
    graph.inner.lock().unwrap().list_answer = Some(refusal(500, 2, "temporarily unavailable"));
    poll(&h).await;
    graph.inner.lock().unwrap().list_answer = None;
    let mut down = number(N1, "+880 1700-000001");
    down["status"] = json!("DISCONNECTED");
    graph.set_numbers(vec![down]);
    let report = poll(&h).await;
    assert_eq!(report.recovery, Default::default(), "nothing to start");
    assert_eq!(
        report.registration,
        Default::default(),
        "no webhook to register"
    );

    // Everything the account was asked is the listing of its numbers.
    let asked: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| format!("{} {}", r.method, r.url.path()))
        .collect();
    assert!(
        asked
            .iter()
            .all(|r| r == &format!("GET /v25.0/{ACCOUNT}/phone_numbers")),
        "{asked:?}"
    );

    // A session is never placed on an account (the gateway is drained: there is no place).
    store::set_node_enabled(&h.state.db, common::NODE, false, OffsetDateTime::now_utc())
        .await
        .unwrap();
    h.poll().await;
    let (status, body) = h
        .call("POST", "/v1/sessions", Some(&h.key), &[], Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "no_node_available");
    // And a number is the operator's to manage, at Meta.
    for (method, path) in [
        ("DELETE", format!("/v1/sessions/{}", ids[0])),
        ("POST", format!("/v1/sessions/{}/start", ids[0])),
        ("GET", format!("/v1/sessions/{}/qr", ids[0])),
    ] {
        let (status, body) = h.call(method, &path, Some(&h.key), &[], None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
        assert_eq!(body["error"]["code"], "not_self_service");
    }
}
