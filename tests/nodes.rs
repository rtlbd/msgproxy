//! Nodes that come and go while msgproxy runs, and sessions tenants create on them:
//! placement, linking by QR or pairing code, deletion. Needs `DATABASE_URL`.

mod common;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::path_regex;
use wiremock::{Mock, MockServer, ResponseTemplate};

use common::{Harness, harness_custom, plan, remote};
use msgproxy::nodes::seal_context;
use msgproxy::secrets::SecretKey;
use msgproxy::state::AppState;
use msgproxy::store::{self, ManagedNode, PlanRow};

const TO: &str = "8801712345678";
const KEY: &str = "abababababababababababababababababababababababababababababababab";
const OTHER_SECRET: &str = "the-other-nodes-webhook-secret";

fn sent(id: &str) -> Value {
    json!({ "messageId": format!("true_{TO}@c.us_{id}"), "timestamp": 1_764_280_000 })
}

/// A harness whose configuration has the key that seals nodes' secrets.
async fn keyed(db: PgPool, extra: &str) -> Harness {
    harness_custom(db, extra, &[], |c| c.secret_key = Some(KEY.to_owned())).await
}

/// Defines a node in the database, as `msgproxy node add` does.
async fn add_node(
    db: &PgPool,
    name: &str,
    base_url: &str,
    max_sessions: Option<i32>,
    timeout: i32,
) {
    let key = SecretKey::from_hex(KEY).unwrap();
    store::put_managed_node(
        db,
        &ManagedNode {
            name,
            base_url,
            api_key_sealed: &key
                .seal(&seal_context(name, "api_key"), common::NODE_KEY)
                .unwrap(),
            webhook_secret_sealed: &key
                .seal(&seal_context(name, "webhook_secret"), OTHER_SECRET)
                .unwrap(),
            timeout_secs: timeout,
            max_sessions,
        },
        OffsetDateTime::now_utc(),
    )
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

// ---- nodes at runtime ------------------------------------------------------------------------

#[sqlx::test]
async fn a_node_added_while_running_is_polled_used_and_heard(db: PgPool) {
    let h = keyed(db, "").await;
    h.node_lists(vec![]).await;
    let second = MockServer::start().await;
    common::lists(&second, vec![remote("far", "ready", true)]).await;
    common::send_answers(&second, "far", 201, sent("F")).await;
    assert_eq!(
        h.poll().await.nodes_ok,
        1,
        "only the configuration's node so far"
    );

    add_node(&h.state.db, "node-2", &second.uri(), None, 5).await;
    // Another instance, which has not polled since, gets a webhook from the new node: its
    // receiver looks the node up again instead of refusing it. (An instance that has just read
    // the nodes does not read them again for every stray request.)
    let other = AppState::new(h.state.db.clone(), (*h.state.config).clone()).unwrap();
    let other_app = msgproxy::api::router(other.clone());
    let event =
        json!({ "event": "session.status", "sessionId": "far", "data": { "status": "ready" } });
    let raw = event.to_string();
    let hook = |secret: &str, node: &str| {
        let request = Request::builder()
            .method("POST")
            .uri(format!("/v1/hooks/openwa/{node}"))
            .header("x-openwa-signature", common::sign(secret, raw.as_bytes()))
            .body(Body::from(raw.clone()))
            .unwrap();
        let app = other_app.clone();
        async move { app.oneshot(request).await.unwrap().status() }
    };
    assert!(
        other.nodes.get("node-2").is_none(),
        "not known to this instance yet"
    );
    assert_eq!(hook(OTHER_SECRET, "node-2").await, StatusCode::OK);
    assert!(other.nodes.get("node-2").is_some());
    // Each node has its own secret: another node's does not open its door.
    assert_eq!(
        hook(common::WEBHOOK_SECRET, "node-2").await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(hook(OTHER_SECRET, "node-9").await, StatusCode::NOT_FOUND);
    // On the instance that read the nodes a moment ago, the node is simply not known until
    // its next poll; the gateway retries its webhooks.
    let early = Request::builder()
        .method("POST")
        .uri("/v1/hooks/openwa/node-2")
        .header(
            "x-openwa-signature",
            common::sign(OTHER_SECRET, raw.as_bytes()),
        )
        .body(Body::from(raw.clone()))
        .unwrap();
    assert_eq!(h.raw(early).await.0, StatusCode::NOT_FOUND);

    // The next poll includes it; its session can be assigned and sent through.
    let report = h.poll().await;
    assert_eq!((report.nodes_ok, report.sessions_seen), (2, 1));
    let far = store::assign_session(
        &h.state.db,
        "node-2",
        "far",
        h.tenant_id,
        "default",
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    assert!(reasons(&h, "far").await.is_empty());
    let (status, body) = h.send(json!({ "to": TO, "text": "hello" })).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    h.dispatch().await;
    let m = h.message(body["id"].as_str().unwrap()).await;
    assert_eq!(m["status"], "sent", "{m}");
    assert_eq!(m["session"]["id"], far.to_string());
    let sends = common::sends(&second, "far").await;
    assert_eq!(sends.len(), 1);

    // It moves to another address: the next poll talks to the new one.
    let moved = MockServer::start().await;
    common::lists(&moved, vec![remote("far", "ready", true)]).await;
    add_node(&h.state.db, "node-2", &moved.uri(), None, 5).await;
    let before = moved.received_requests().await.unwrap().len();
    h.poll().await;
    assert!(moved.received_requests().await.unwrap().len() > before);
}

#[sqlx::test]
async fn a_disabled_node_is_not_sent_through_and_a_removed_one_is_unknown(db: PgPool) {
    let h = keyed(db, "").await;
    h.node_lists(vec![]).await;
    let second = MockServer::start().await;
    common::lists(&second, vec![remote("far", "ready", true)]).await;
    common::send_answers(&second, "far", 201, sent("F")).await;
    add_node(&h.state.db, "node-2", &second.uri(), None, 5).await;
    h.poll().await;
    let now = OffsetDateTime::now_utc();
    store::assign_session(&h.state.db, "node-2", "far", h.tenant_id, "default", now)
        .await
        .unwrap();

    // Draining: still polled (its state stays known), but nothing is sent through it.
    store::set_node_enabled(&h.state.db, "node-2", false, now)
        .await
        .unwrap();
    assert_eq!(h.poll().await.nodes_ok, 2);
    assert_eq!(reasons(&h, "far").await, ["node_disabled"]);
    let (_, body) = h.send(json!({ "to": TO, "text": "hello" })).await;
    let id = body["id"].as_str().unwrap().to_owned();
    h.dispatch().await;
    let m = h.message(&id).await;
    assert_eq!(
        (m["status"].as_str(), m["error"].as_str()),
        (Some("queued"), Some("no_healthy_session"))
    );
    assert!(common::sends(&second, "far").await.is_empty());

    // Back in use: the waiting message goes out.
    store::set_node_enabled(&h.state.db, "node-2", true, now)
        .await
        .unwrap();
    h.poll().await;
    h.fast_forward().await;
    h.dispatch().await;
    assert_eq!(h.message(&id).await["status"], "sent");

    // A node of the configuration file can be drained the same way.
    store::set_node_enabled(&h.state.db, common::NODE, false, now)
        .await
        .unwrap();
    h.poll().await;
    assert!(!h.state.nodes.get(common::NODE).unwrap().enabled);

    // Removed: its sessions belong to a node msgproxy no longer knows.
    assert!(
        store::remove_managed_node(&h.state.db, "node-2")
            .await
            .unwrap()
    );
    assert!(
        !store::remove_managed_node(&h.state.db, common::NODE)
            .await
            .unwrap(),
        "not a database node"
    );
    let polls_before = second.received_requests().await.unwrap().len();
    h.poll().await;
    assert_eq!(
        reasons(&h, "far").await,
        ["stale", "node_not_configured"]
            .map(String::from)
            .into_iter()
            .filter(|r| r != "stale")
            .collect::<Vec<_>>()
    );
    assert_eq!(
        second.received_requests().await.unwrap().len(),
        polls_before,
        "no longer polled"
    );
    assert!(h.state.nodes.get("node-2").is_none());
}

#[sqlx::test]
async fn a_database_node_needs_the_right_key_and_a_usable_definition(db: PgPool) {
    let second = MockServer::start().await;
    common::lists(&second, vec![]).await;
    let h = keyed(db.clone(), "").await;
    h.node_lists(vec![]).await;
    add_node(&h.state.db, "node-2", &second.uri(), None, 5).await;
    // A timeout that the dispatcher's lease cannot cover (60 s by default).
    add_node(&h.state.db, "slow", &second.uri(), None, 58).await;
    // A name the configuration file already has: the file wins.
    add_node(&h.state.db, common::NODE, &second.uri(), None, 5).await;
    assert_eq!(h.poll().await.nodes_ok, 2);
    assert!(h.state.nodes.get("node-2").is_some_and(|n| n.managed));
    assert!(h.state.nodes.get("slow").is_none());
    assert!(h.state.nodes.get(common::NODE).is_some_and(|n| !n.managed));

    // An instance without the key, or with another key, cannot use the database's nodes, and
    // goes on with the configuration's.
    for key in [None, Some("cd".repeat(32))] {
        let mut config = (*h.state.config).clone();
        config.secret_key = key;
        let other = AppState::new(db.clone(), config).unwrap();
        let report = msgproxy::poller::poll_once(&other, OffsetDateTime::now_utc()).await;
        assert_eq!(report.nodes_ok, 1);
        assert!(other.nodes.get("node-2").is_none());
        assert!(other.nodes.get(common::NODE).is_some());
    }
}

// ---- sessions tenants create -----------------------------------------------------------------

/// A node's session API with a memory, behaving as OpenWA's does.
#[derive(Clone, Default)]
struct FakeNode {
    inner: Arc<Mutex<FakeState>>,
}

#[derive(Default)]
struct FakeState {
    sessions: Vec<Value>,
    /// `METHOD path [body]` of every call but the polls, in order.
    calls: Vec<String>,
    /// Answer `POST /api/sessions` with this status.
    refuse_create: Option<u16>,
    /// Answer `DELETE` with this status.
    refuse_delete: Option<u16>,
}

impl wiremock::Respond for FakeNode {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let mut state = self.inner.lock().unwrap();
        let path = request.url.path().to_owned();
        let method = request.method.as_str().to_owned();
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        if !(method == "GET" && path == "/api/sessions") {
            state.calls.push(format!("{method} {path} {body}"));
        }
        if request
            .headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            != Some(common::NODE_KEY)
        {
            return ResponseTemplate::new(401);
        }
        let parts: Vec<&str> = path
            .trim_start_matches("/api/sessions")
            .split('/')
            .filter(|p| !p.is_empty())
            .collect();
        let error = |status: u16, message: &str| {
            ResponseTemplate::new(status)
                .set_body_json(json!({ "statusCode": status, "message": message }))
        };
        match (method.as_str(), parts.as_slice()) {
            ("GET", []) => ResponseTemplate::new(200).set_body_json(state.sessions.clone()),
            ("POST", []) => {
                if let Some(status) = state.refuse_create {
                    return error(status, "the node says no at http://10.9.8.7:2785/internal");
                }
                let name = body["name"].as_str().unwrap_or_default().to_owned();
                let valid = (3..=50).contains(&name.len())
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
                if !valid {
                    return error(400, "name must be 3-50 characters of [a-zA-Z0-9-]");
                }
                if state.sessions.iter().any(|s| s["name"] == name.as_str()) {
                    return error(409, "Session name already exists");
                }
                let session = json!({
                    "id": Uuid::new_v4().to_string(), "name": name, "status": "created",
                    "phone": null, "engineLoaded": false, "lastActive": null, "restriction": null
                });
                state.sessions.push(session.clone());
                ResponseTemplate::new(201).set_body_json(session)
            }
            (_, [id, rest @ ..]) => {
                let Some(index) = state.sessions.iter().position(|s| s["id"] == *id) else {
                    return error(404, "Session not found");
                };
                match (method.as_str(), rest) {
                    ("GET", []) => {
                        ResponseTemplate::new(200).set_body_json(state.sessions[index].clone())
                    }
                    ("DELETE", []) => {
                        if let Some(status) = state.refuse_delete {
                            return error(status, "teardown in flight");
                        }
                        state.sessions.remove(index);
                        ResponseTemplate::new(204)
                    }
                    ("POST", ["start"]) => {
                        if state.sessions[index]["engineLoaded"] == true {
                            return error(400, "Session already started or already starting");
                        }
                        state.sessions[index]["status"] = json!("qr_ready");
                        state.sessions[index]["engineLoaded"] = json!(true);
                        ResponseTemplate::new(200).set_body_json(state.sessions[index].clone())
                    }
                    ("GET", ["qr"]) => {
                        if state.sessions[index]["status"] != "qr_ready" {
                            return error(
                                400,
                                "QR code not ready or session already authenticated.",
                            );
                        }
                        ResponseTemplate::new(200).set_body_json(
                            json!({ "qrCode": "data:image/png;base64,QUJD", "status": "qr_ready" }),
                        )
                    }
                    ("POST", ["pairing-code"]) => {
                        let phone = body["phoneNumber"].as_str().unwrap_or_default();
                        if !(6..=15).contains(&phone.len())
                            || !phone.bytes().all(|b| b.is_ascii_digit())
                        {
                            return error(400, "phoneNumber must match /^[0-9]{6,15}$/");
                        }
                        if state.sessions[index]["status"] != "qr_ready" {
                            return error(400, "Session not started or already authenticated");
                        }
                        if phone == "8801999999999" {
                            return error(409, "This number belongs to another session");
                        }
                        ResponseTemplate::new(201).set_body_json(
                            json!({ "pairingCode": "ABCD1234", "status": "qr_ready" }),
                        )
                    }
                    _ => error(405, "no such route"),
                }
            }
            _ => error(405, "no such route"),
        }
    }
}

impl FakeNode {
    async fn mount(&self, server: &MockServer) {
        server.reset().await;
        Mock::given(path_regex(
            r"^/api/sessions(/[^/]+(/(start|qr|pairing-code))?)?$",
        ))
        .respond_with(self.clone())
        .mount(server)
        .await;
    }

    fn sessions(&self) -> Vec<Value> {
        self.inner.lock().unwrap().sessions.clone()
    }

    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.inner.lock().unwrap().calls)
    }

    /// Puts sessions on the node that somebody else created.
    fn preload(&self, n: usize) {
        let mut state = self.inner.lock().unwrap();
        for i in 0..n {
            state.sessions.push(json!({
                "id": Uuid::new_v4().to_string(), "name": format!("existing-{i}"),
                "status": "ready", "phone": "8801700000000", "engineLoaded": true
            }));
        }
    }

    /// The phone was linked: the session is ready.
    fn link(&self, id: &str, phone: &str) {
        let mut state = self.inner.lock().unwrap();
        let session = state.sessions.iter_mut().find(|s| s["id"] == id).unwrap();
        session["status"] = json!("ready");
        session["phone"] = json!(phone);
    }
}

/// A harness with the tenant on a plan that allows `max` sessions, and a stateful node.
async fn provisioning(db: PgPool, max: Option<i32>) -> (Harness, FakeNode) {
    let h = keyed(db, "").await;
    h.set_plan(
        h.tenant_id,
        PlanRow {
            max_sessions: max,
            ..plan("team")
        },
    )
    .await;
    let fake = FakeNode::default();
    fake.mount(&h.node).await;
    (h, fake)
}

async fn create(h: &Harness, key: &str, body: Value) -> (StatusCode, Value) {
    h.call("POST", "/v1/sessions", Some(key), &[], Some(body))
        .await
}

#[sqlx::test]
async fn a_tenant_creates_links_and_deletes_a_session(db: PgPool) {
    let (h, fake) = provisioning(db, Some(2)).await;

    let (status, session) = create(&h, &h.key, json!({ "pool": "support" })).await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let id = session["id"].as_str().unwrap().to_owned();
    assert_eq!(session["self_service"], true);
    assert_eq!(session["pool"], "support");
    assert_eq!(session["node"], common::NODE);
    assert_eq!(
        session["status"], "qr_ready",
        "created and started, waiting to be linked"
    );
    assert_eq!(session["eligible"], false);
    assert_eq!(session["phone"], Value::Null);

    // On the node: one session, named after msgproxy's id for it, started.
    let on_node = fake.sessions();
    assert_eq!(on_node.len(), 1);
    let remote_id = on_node[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(session["remote_id"], remote_id.as_str());
    assert_eq!(on_node[0]["name"], format!("mp-{}", id.replace('-', "")));
    let calls = fake.calls();
    assert!(calls[0].starts_with("POST /api/sessions {"), "{calls:?}");
    assert_eq!(
        calls[1],
        format!("POST /api/sessions/{remote_id}/start null")
    );

    // Linking by QR code, or by a code typed into the phone.
    let qr = h.get(&format!("/v1/sessions/{id}/qr")).await;
    assert_eq!(
        qr,
        json!({ "qr_code": "data:image/png;base64,QUJD", "status": "qr_ready" })
    );
    let (status, pairing) = h
        .call(
            "POST",
            &format!("/v1/sessions/{id}/pairing-code"),
            Some(&h.key),
            &[],
            Some(json!({ "phone": "+880 1712-345678" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{pairing}");
    assert_eq!(
        pairing,
        json!({ "pairing_code": "ABCD1234", "status": "qr_ready" })
    );
    assert!(
        fake.calls()
            .iter()
            .any(|c| c.ends_with(r#"/pairing-code {"phoneNumber":"8801712345678"}"#)),
        "the node gets the number in digits"
    );

    // The phone is linked: after the next poll the session can send.
    fake.link(&remote_id, "8801712345678");
    h.poll().await;
    let linked = h.get(&format!("/v1/sessions/{id}")).await;
    assert_eq!(
        (linked["status"].as_str(), linked["eligible"].as_bool()),
        (Some("ready"), Some(true))
    );
    assert_eq!(linked["phone"], "8801712345678");
    // Once linked there is no QR code any more.
    let (status, body) = h
        .call(
            "GET",
            &format!("/v1/sessions/{id}/qr"),
            Some(&h.key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "qr_not_available");
    // Starting what is running is refused, not repeated.
    let (status, body) = h
        .call(
            "POST",
            &format!("/v1/sessions/{id}/start"),
            Some(&h.key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "session_not_startable");

    // The plan and the usage know about it.
    assert_eq!(
        h.get("/v1/usage").await["sessions"],
        json!({ "used": 1, "limit": 2 })
    );

    // Deleting it removes it from the node and gives it up; the row stays for the record.
    let (status, _) = h
        .call(
            "DELETE",
            &format!("/v1/sessions/{id}"),
            Some(&h.key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(fake.sessions().is_empty());
    assert_eq!(h.get("/v1/sessions").await["sessions"], json!([]));
    let (status, _) = h
        .call(
            "GET",
            &format!("/v1/sessions/{id}"),
            Some(&h.key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (owner, session_status): (Option<Uuid>, String) =
        sqlx::query_as("SELECT tenant_id, status FROM sessions WHERE id = $1")
            .bind(Uuid::parse_str(&id).unwrap())
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!((owner, session_status.as_str()), (None, "gone"));
    assert_eq!(h.get("/v1/usage").await["sessions"]["used"], 0);

    // Who did what, without the pairing code.
    let log: Vec<(String, String)> = sqlx::query_as(
        "SELECT action, detail::text FROM audit_log WHERE action LIKE 'session.%' ORDER BY id",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    let actions: Vec<&str> = log.iter().map(|(a, _)| a.as_str()).collect();
    assert_eq!(
        actions,
        ["session.create", "session.pairing_code", "session.delete"]
    );
    assert!(log[1].1.contains("8801712345678"));
    assert!(log.iter().all(|(_, detail)| !detail.contains("ABCD1234")));
}

#[sqlx::test]
async fn the_plan_decides_how_many_sessions_a_tenant_may_have(db: PgPool) {
    let (h, fake) = provisioning(db, Some(2)).await;
    // New tenants are on the default plan: no sessions of their own.
    let (_, default_key) = h.tenant("newcomer").await;
    let (status, body) = create(&h, &default_key, json!({})).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "session_limit");
    assert!(fake.calls().is_empty(), "the node was not asked");

    // A session the operator assigned counts towards the limit too.
    fake.preload(1);
    h.poll().await;
    let existing = fake.sessions()[0]["id"].as_str().unwrap().to_owned();
    h.assign(&existing, "default").await;
    assert_eq!(create(&h, &h.key, json!({})).await.0, StatusCode::CREATED);
    let (status, body) = create(&h, &h.key, json!({})).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(
        fake.sessions().len(),
        2,
        "nothing was created over the limit"
    );

    // No limit, when the plan says so.
    h.set_plan(
        h.tenant_id,
        PlanRow {
            max_sessions: None,
            ..plan("unlimited")
        },
    )
    .await;
    for _ in 0..3 {
        assert_eq!(create(&h, &h.key, json!({})).await.0, StatusCode::CREATED);
    }

    for (bad, code) in [
        (json!({ "pool": "Not A Pool" }), "invalid_pool"),
        (json!({ "name": "mine" }), "invalid_body"),
    ] {
        let (status, body) = create(&h, &h.key, bad).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], code);
    }
    assert_eq!(
        create(&h, "nope", json!({})).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test]
async fn concurrent_requests_cannot_create_more_sessions_than_the_plan_allows(db: PgPool) {
    let (h, fake) = provisioning(db, Some(2)).await;
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let (app, key) = (h.app.clone(), h.key.clone());
        tasks.spawn(async move {
            let request = Request::builder()
                .method("POST")
                .uri("/v1/sessions")
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap();
            app.oneshot(request).await.unwrap().status()
        });
    }
    let (mut created, mut refused) = (0, 0);
    while let Some(status) = tasks.join_next().await {
        match status.unwrap() {
            StatusCode::CREATED => created += 1,
            StatusCode::TOO_MANY_REQUESTS => refused += 1,
            other => panic!("unexpected {other}"),
        }
    }
    assert_eq!((created, refused), (2, 6));
    assert_eq!(fake.sessions().len(), 2, "and the node has exactly those");
    assert_eq!(
        h.count("SELECT count(*) FROM sessions WHERE self_service")
            .await,
        2
    );
}

#[sqlx::test]
async fn a_creation_waits_for_the_tenants_other_session_changes(db: PgPool) {
    // What makes the plan's limit exact: a creation takes the tenant's row first, and so waits
    // for any other change to the tenant's sessions to finish before it counts them.
    let (h, fake) = provisioning(db, Some(1)).await;
    let mut holder = h.state.db.begin().await.unwrap();
    store::lock_tenant(&mut holder, h.tenant_id).await.unwrap();

    let (app, key) = (h.app.clone(), h.key.clone());
    let creating = tokio::spawn(async move {
        let request = Request::builder()
            .method("POST")
            .uri("/v1/sessions")
            .header("authorization", format!("Bearer {key}"))
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        app.oneshot(request).await.unwrap().status()
    });
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(!creating.is_finished(), "it waits for the tenant's row");
    assert!(
        fake.calls().is_empty(),
        "and has not asked the node for anything yet"
    );

    // The other change turns out to be a session that uses up the limit.
    sqlx::query(
        "INSERT INTO sessions (id, node, remote_id, tenant_id, status) \
         VALUES (gen_random_uuid(), $1, 'taken-meanwhile', $2, 'ready')",
    )
    .bind(common::NODE)
    .bind(h.tenant_id)
    .execute(&mut *holder)
    .await
    .unwrap();
    holder.commit().await.unwrap();
    assert_eq!(creating.await.unwrap(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        fake.sessions().is_empty(),
        "nothing was created over the limit"
    );
    // Sending is not held up by that lock: a message only references the tenant.
    let mut holder = h.state.db.begin().await.unwrap();
    store::lock_tenant(&mut holder, h.tenant_id).await.unwrap();
    let (status, _) = h.send(json!({ "to": TO, "text": "not blocked" })).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    holder.rollback().await.unwrap();
}

#[sqlx::test]
async fn a_new_session_goes_to_the_least_loaded_node_that_can_take_it(db: PgPool) {
    let (h, busy) = provisioning(db, None).await;
    busy.preload(3);
    let node = |fake: &FakeNode| {
        let fake = fake.clone();
        async move {
            let server = MockServer::start().await;
            fake.mount(&server).await;
            server
        }
    };
    let (light, full, drained, failing) = (
        FakeNode::default(),
        FakeNode::default(),
        FakeNode::default(),
        FakeNode::default(),
    );
    light.preload(1);
    full.preload(2);
    let (light_s, full_s, drained_s, failing_s) = (
        node(&light).await,
        node(&full).await,
        node(&drained).await,
        node(&failing).await,
    );
    add_node(&h.state.db, "light", &light_s.uri(), None, 5).await;
    add_node(&h.state.db, "full", &full_s.uri(), Some(2), 5).await; // 2 of 2
    add_node(&h.state.db, "drained", &drained_s.uri(), None, 5).await;
    add_node(&h.state.db, "failing", &failing_s.uri(), None, 5).await;
    assert_eq!(h.poll().await.nodes_ok, 5);
    let now = OffsetDateTime::now_utc();
    store::set_node_enabled(&h.state.db, "drained", false, now)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE nodes SET circuit_opened_at = now(), circuit_open_until = now() + interval '1 hour' \
         WHERE name = 'failing'",
    )
    .execute(&h.state.db)
    .await
    .unwrap();
    h.poll().await;

    // The empty ones are drained or failing; of the rest, `light` has the fewest sessions.
    let placed_on = |body: &Value| body["node"].as_str().unwrap().to_owned();
    let (status, a) = create(&h, &h.key, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{a}");
    assert_eq!(placed_on(&a), "light");
    // Now `light` has 2, the configuration's node 3, `full` is full: `light` again, then a tie
    // at 3 goes to the name that sorts first.
    assert_eq!(placed_on(&create(&h, &h.key, json!({})).await.1), "light");
    assert_eq!(placed_on(&create(&h, &h.key, json!({})).await.1), "light");
    assert_eq!(
        placed_on(&create(&h, &h.key, json!({})).await.1),
        common::NODE
    );
    assert!(drained.sessions().is_empty() && failing.sessions().is_empty());
    assert_eq!(full.sessions().len(), 2, "a full node takes nothing");

    // Nobody can take one: say so, and create nothing.
    for name in ["light", common::NODE] {
        store::set_node_enabled(&h.state.db, name, false, now)
            .await
            .unwrap();
    }
    h.poll().await;
    let (status, body) = create(&h, &h.key, json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "no_node_available");
}

#[sqlx::test]
async fn a_tenant_manages_only_the_sessions_it_created(db: PgPool) {
    let (h, fake) = provisioning(db, Some(5)).await;
    let (other, other_key) = h.tenant("other").await;
    h.set_plan(
        other,
        PlanRow {
            max_sessions: Some(5),
            ..plan("team")
        },
    )
    .await;

    // The operator's number, assigned to the tenant: to send through, not to manage.
    fake.preload(1);
    h.poll().await;
    let operators = h
        .assign(fake.sessions()[0]["id"].as_str().unwrap(), "default")
        .await;
    // The tenant's own, and another tenant's own.
    let (_, mine) = create(&h, &h.key, json!({})).await;
    let (_, theirs) = create(&h, &other_key, json!({})).await;
    let (mine, theirs) = (
        mine["id"].as_str().unwrap().to_owned(),
        theirs["id"].as_str().unwrap().to_owned(),
    );
    fake.calls();

    let calls = |id: &str| {
        vec![
            ("POST", format!("/v1/sessions/{id}/start"), None),
            ("GET", format!("/v1/sessions/{id}/qr"), None),
            (
                "POST",
                format!("/v1/sessions/{id}/pairing-code"),
                Some(json!({ "phone": TO })),
            ),
            ("DELETE", format!("/v1/sessions/{id}"), None),
        ]
    };
    for (method, uri, body) in calls(&operators.to_string()) {
        let (status, answer) = h.call(method, &uri, Some(&h.key), &[], body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {answer}");
        assert_eq!(answer["error"]["code"], "not_self_service");
    }
    for (method, uri, body) in calls(&theirs) {
        let (status, answer) = h.call(method, &uri, Some(&h.key), &[], body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {answer}");
    }
    let (status, _) = h
        .call(
            "GET",
            &format!("/v1/sessions/{theirs}"),
            Some(&h.key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = h
        .call("GET", "/v1/sessions/not-a-uuid/qr", Some(&h.key), &[], None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(fake.calls().is_empty(), "the node was never asked");
    assert_eq!(fake.sessions().len(), 3);
    // The store refuses on its own account too, whoever calls it: an operator's session is
    // never given up through the tenant's deletion, nor one of another tenant.
    let mut conn = h.state.db.acquire().await.unwrap();
    let now = OffsetDateTime::now_utc();
    assert!(
        !store::retire_session(&mut conn, h.tenant_id, operators, now)
            .await
            .unwrap()
    );
    assert!(
        !store::retire_session(
            &mut conn,
            h.tenant_id,
            Uuid::parse_str(&theirs).unwrap(),
            now
        )
        .await
        .unwrap()
    );
    drop(conn);
    assert_eq!(
        h.get("/v1/sessions").await["sessions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Its own it may see, with the others it merely uses.
    assert_eq!(
        h.get(&format!("/v1/sessions/{}", operators)).await["self_service"],
        false
    );
    assert_eq!(
        h.get(&format!("/v1/sessions/{mine}")).await["self_service"],
        true
    );
    let (status, body) = h
        .call(
            "POST",
            &format!("/v1/sessions/{mine}/pairing-code"),
            Some(&h.key),
            &[],
            Some(json!({ "phone": "not a number" })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_phone");
}

#[sqlx::test]
async fn what_a_node_refuses_or_fails_is_reported_without_its_address(db: PgPool) {
    let (h, fake) = provisioning(db, Some(5)).await;
    // The node answers an error to the creation: nothing is recorded.
    fake.inner.lock().unwrap().refuse_create = Some(500);
    let (status, body) = create(&h, &h.key, json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "node_unavailable");
    assert_eq!(body["error"]["message"], "the node answered HTTP 500");
    assert!(
        !body.to_string().contains("10.9.8.7"),
        "the node's words stay in the log"
    );
    assert_eq!(h.count("SELECT count(*) FROM sessions").await, 0);
    assert_eq!(h.count("SELECT count(*) FROM audit_log").await, 0);
    fake.inner.lock().unwrap().refuse_create = None;

    let (_, session) = create(&h, &h.key, json!({})).await;
    let id = session["id"].as_str().unwrap().to_owned();
    // A number that belongs to another session; a deletion while the node is busy with it.
    let (status, body) = h
        .call(
            "POST",
            &format!("/v1/sessions/{id}/pairing-code"),
            Some(&h.key),
            &[],
            Some(json!({ "phone": "8801999999999" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "pairing_not_available");
    fake.inner.lock().unwrap().refuse_delete = Some(409);
    let (status, body) = h
        .call(
            "DELETE",
            &format!("/v1/sessions/{id}"),
            Some(&h.key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "session_busy");
    assert_eq!(
        h.get("/v1/sessions").await["sessions"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "still the tenant's"
    );
    fake.inner.lock().unwrap().refuse_delete = Some(503);
    let (status, _) = h
        .call(
            "DELETE",
            &format!("/v1/sessions/{id}"),
            Some(&h.key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        h.get("/v1/sessions").await["sessions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // Deleted on the node by other means: deleting it here simply completes.
    fake.inner.lock().unwrap().refuse_delete = None;
    fake.inner.lock().unwrap().sessions.clear();
    let (status, _) = h
        .call(
            "DELETE",
            &format!("/v1/sessions/{id}"),
            Some(&h.key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[sqlx::test]
async fn a_node_that_cannot_be_reached_counts_as_failing_and_nothing_is_left_behind(db: PgPool) {
    let mut gone = common::FixedNode::start().await;
    let h = harness_custom(db, "", &[("node-2", gone.uri())], |c| {
        c.secret_key = Some(KEY.to_owned());
    })
    .await;
    h.set_plan(
        h.tenant_id,
        PlanRow {
            max_sessions: Some(3),
            ..plan("team")
        },
    )
    .await;
    // The configuration's first node is drained, so placement can only choose the second.
    h.node_lists(vec![]).await;
    common::lists(gone.server(), vec![]).await;
    store::set_node_enabled(&h.state.db, common::NODE, false, OffsetDateTime::now_utc())
        .await
        .unwrap();
    h.poll().await;
    gone.stop().await;

    let (status, body) = create(&h, &h.key, json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["message"], "could not connect to the node");
    assert!(!body.to_string().contains("127.0.0.1"));
    assert_eq!(h.count("SELECT count(*) FROM sessions").await, 0);
    let failures: i32 =
        sqlx::query_scalar("SELECT consecutive_failures FROM nodes WHERE name = 'node-2'")
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(
        failures, 1,
        "a refused connection is evidence about the node"
    );
}

#[sqlx::test]
async fn a_session_that_could_not_be_recorded_is_taken_off_the_node_again(db: PgPool) {
    let (h, fake) = provisioning(db, Some(5)).await;
    // The database fails at the moment the new session would be recorded.
    sqlx::query(
        "CREATE FUNCTION test_fault() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'injected database fault'; END $$",
    )
    .execute(&h.state.db)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER test_fault BEFORE INSERT ON sessions \
         FOR EACH ROW WHEN (NEW.self_service) EXECUTE FUNCTION test_fault()",
    )
    .execute(&h.state.db)
    .await
    .unwrap();
    let (status, body) = create(&h, &h.key, json!({})).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let calls = fake.calls();
    assert!(calls[0].starts_with("POST /api/sessions {"), "{calls:?}");
    assert!(
        calls[1].starts_with("DELETE /api/sessions/"),
        "created, then removed again: {calls:?}"
    );
    assert!(fake.sessions().is_empty(), "no engine nobody owns");
    assert_eq!(h.count("SELECT count(*) FROM sessions").await, 0);
}

// ---- deleting a session never frees a message to go elsewhere --------------------------------

#[sqlx::test]
async fn a_message_pinned_to_a_deleted_session_never_goes_through_another(db: PgPool) {
    let (h, fake) = provisioning(db, Some(5)).await;
    let (_, a) = create(&h, &h.key, json!({})).await;
    let (_, b) = create(&h, &h.key, json!({})).await;
    let ids: Vec<(String, String)> = [&a, &b]
        .iter()
        .map(|s| {
            (
                s["id"].as_str().unwrap().to_owned(),
                s["remote_id"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    for (_, remote_id) in &ids {
        fake.link(remote_id, "8801700000000");
    }
    h.poll().await;
    // Whichever session takes the message first answers uncertainly; the other would succeed.
    Mock::given(path_regex(r"^/api/sessions/[^/]+/messages/send-text$"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({ "message": "boom" })))
        .up_to_n_times(1)
        .mount(&h.node)
        .await;
    Mock::given(path_regex(r"^/api/sessions/[^/]+/messages/send-text$"))
        .respond_with(ResponseTemplate::new(201).set_body_json(sent("WRONG")))
        .mount(&h.node)
        .await;
    let (_, body) = h.send(json!({ "to": TO, "text": "once only" })).await;
    let message = body["id"].as_str().unwrap().to_owned();
    h.dispatch().await;
    let m = h.message(&message).await;
    assert_eq!(m["status"], "queued", "{m}");
    let pinned_to = m["session"]["id"].as_str().unwrap().to_owned();
    let sends_before = sends_total(&h).await;
    assert_eq!(sends_before, 1);

    // The tenant deletes the very session the message is pinned to.
    let (status, _) = h
        .call(
            "DELETE",
            &format!("/v1/sessions/{pinned_to}"),
            Some(&h.key),
            &[],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    h.poll().await;
    h.fast_forward().await;
    h.dispatch().await;
    let m = h.message(&message).await;
    assert_eq!(m["status"], "queued", "it waits; it does not move: {m}");
    assert_eq!(
        sends_total(&h).await,
        sends_before,
        "nothing was sent through the other session"
    );
    // At its deadline it ends as what it is: possibly sent.
    sqlx::query(
        "UPDATE messages SET expires_at = now() - interval '1 second', next_attempt_at = now()",
    )
    .execute(&h.state.db)
    .await
    .unwrap();
    h.dispatch().await;
    assert_eq!(h.message(&message).await["status"], "unknown");
    assert_eq!(sends_total(&h).await, sends_before);
}

/// How many send requests the harness's node has received.
async fn sends_total(h: &Harness) -> usize {
    h.node
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().ends_with("/messages/send-text"))
        .count()
}

#[sqlx::test]
async fn a_pinned_message_whose_session_row_is_gone_ends_unknown_at_once(db: PgPool) {
    // msgproxy never deletes a session's row, but the schema lets one be deleted by hand, and
    // that empties the message's session. A pinned message must then not be routed afresh.
    let h = keyed(db, "").await;
    let s = h.ready_sessions(&["s1", "s2"]).await;
    h.node_send_answers(&s[0].0, 500, json!({ "message": "boom" }), None)
        .await;
    h.node_send_answers(&s[1].0, 201, sent("WRONG"), None).await;
    sqlx::query("UPDATE sessions SET consecutive_failures = 1 WHERE id = $1")
        .bind(s[1].1)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (_, body) = h.send(json!({ "to": TO, "text": "once only" })).await;
    let message = body["id"].as_str().unwrap().to_owned();
    h.dispatch().await;
    assert_eq!(
        h.message(&message).await["session"]["id"],
        s[0].1.to_string()
    );

    sqlx::query("DELETE FROM sessions WHERE id = $1")
        .bind(s[0].1)
        .execute(&h.state.db)
        .await
        .unwrap();
    h.fast_forward().await;
    h.dispatch().await;
    let m = h.message(&message).await;
    assert_eq!(m["status"], "unknown", "{m}");
    assert_eq!(
        m["error"],
        "the session of an uncertain attempt no longer exists"
    );
    assert!(
        h.sends_to(&s[1].0).await.is_empty(),
        "never through the other number"
    );
}
