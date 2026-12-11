//! Test harness: a real PostgreSQL (from `#[sqlx::test]`) and a mocked OpenWA node.

#![allow(dead_code)] // each test binary uses a different subset

pub mod browser;
pub mod fake_node;

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::PgPool;
use time::OffsetDateTime;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use msgproxy::config::Config;
use msgproxy::state::AppState;
use msgproxy::store::PlanRow;
use msgproxy::{api, auth, dispatcher, poller, store, webhooks};

pub const NODE: &str = "node-1";
pub const NODE_KEY: &str = "node-api-key";
pub const WEBHOOK_SECRET: &str = "whsec-0123456789abcdef";

pub struct Harness {
    pub state: AppState,
    pub app: Router,
    pub node: MockServer,
    pub tenant_id: Uuid,
    pub key: String,
}

/// Overrides appended to the base configuration.
pub async fn harness(db: PgPool) -> Harness {
    harness_with(db, "").await
}

pub async fn harness_with(db: PgPool, extra_toml: &str) -> Harness {
    harness_custom(db, extra_toml, &[], |_| {}).await
}

/// A `[[nodes]]` block for a node at `uri`.
fn node_block(name: &str, uri: &str) -> String {
    format!(
        r#"
        [[nodes]]
        name = "{name}"
        base_url = "{uri}"
        api_key = "{NODE_KEY}"
        webhook_secret = "{WEBHOOK_SECRET}"
        timeout_secs = 5
        "#
    )
}

/// `extra_nodes` are `(name, base URL)` of further nodes; the test owns their servers.
/// `tweak` changes the parsed configuration. Tenant webhooks may target the local receivers
/// tests use unless `tweak` says otherwise.
pub async fn harness_custom(
    db: PgPool,
    extra_toml: &str,
    extra_nodes: &[(&str, String)],
    tweak: impl FnOnce(&mut Config),
) -> Harness {
    let node = MockServer::start().await;
    let mut text = format!(
        "database_url = \"postgres://unused\"\n{extra_toml}\n{}",
        node_block(NODE, &node.uri())
    );
    for (name, uri) in extra_nodes {
        text.push_str(&node_block(name, uri));
    }
    let mut config = Config::parse(&text).expect("test config parses");
    config.webhooks.allow_http = true;
    config.webhooks.allow_private_addresses = true;
    tweak(&mut config);
    config.validate().expect("test config is valid");
    let state = AppState::new(db, config).expect("state");
    let tenant_id = store::create_tenant(&state.db, "acme").await.unwrap();
    let new = auth::generate();
    store::insert_api_key(&state.db, tenant_id, "test", &new.prefix, &new.hash)
        .await
        .unwrap();
    Harness {
        app: api::router(state.clone()),
        state,
        node,
        tenant_id,
        key: new.secret,
    }
}

/// An OpenWA session as `GET /api/sessions` returns it.
pub fn remote(id: &str, status: &str, engine_loaded: bool) -> Value {
    json!({
        "id": id,
        "name": format!("name-{id}"),
        "status": status,
        "phone": format!("88017000{:05}", id.len()),
        "engineLoaded": engine_loaded,
        "lastActive": "2026-11-28T10:00:00.000Z",
        "restriction": null,
        "createdAt": "2026-11-01T00:00:00.000Z",
        "updatedAt": "2026-11-28T10:00:00.000Z"
    })
}

impl Harness {
    /// Serves `sessions` as the node's session list (replacing earlier lists).
    pub async fn node_lists(&self, sessions: Vec<Value>) {
        lists(&self.node, sessions).await;
    }

    /// The node answers its session list with `status` (replacing earlier mocks): a failing node.
    pub async fn node_list_fails(&self, status: u16) {
        self.node.reset().await;
        Mock::given(method("GET"))
            .and(path("/api/sessions"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({ "message": "down" })))
            .mount(&self.node)
            .await;
    }

    /// The node answers `POST /api/sessions/{id}/start` with `status`.
    pub async fn node_start_answers(&self, remote_id: &str, status: u16) {
        Mock::given(method("POST"))
            .and(path(format!("/api/sessions/{remote_id}/start")))
            .and(header("x-api-key", NODE_KEY))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({ "id": remote_id })))
            .mount(&self.node)
            .await;
    }

    /// How many start requests the node received for `remote_id`.
    pub async fn starts_of(&self, remote_id: &str) -> usize {
        let wanted = format!("/api/sessions/{remote_id}/start");
        self.node
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == wanted)
            .count()
    }

    pub async fn poll(&self) -> poller::PollReport {
        poller::poll_once(&self.state, OffsetDateTime::now_utc()).await
    }

    /// Assigns the node's session `remote_id` to the test tenant; returns msgproxy's session id.
    pub async fn assign(&self, remote_id: &str, pool: &str) -> Uuid {
        store::assign_session(
            &self.state.db,
            NODE,
            remote_id,
            self.tenant_id,
            pool,
            OffsetDateTime::now_utc(),
        )
        .await
        .unwrap()
    }

    /// Lists `ids` as ready sessions, polls, and assigns them all to the default pool.
    /// Returns msgproxy's session ids, in the order the router breaks ties (lowest id first).
    pub async fn ready_sessions(&self, ids: &[&str]) -> Vec<(String, Uuid)> {
        self.node_lists(ids.iter().map(|id| remote(id, "ready", true)).collect())
            .await;
        let report = self.poll().await;
        assert_eq!(report.nodes_failed, 0, "{report:?}");
        let mut out = Vec::new();
        for id in ids {
            out.push(((*id).to_owned(), self.assign(id, "default").await));
        }
        out.sort_by_key(|(_, uuid)| *uuid);
        out
    }

    /// The node answers `send-text` for `remote_id` with `status` + `body`, `times` times
    /// (or forever when `None`).
    pub async fn node_send_answers(
        &self,
        remote_id: &str,
        status: u16,
        body: Value,
        times: Option<u64>,
    ) {
        let mut mock = Mock::given(method("POST"))
            .and(path(format!(
                "/api/sessions/{remote_id}/messages/send-text"
            )))
            .and(header("x-api-key", NODE_KEY))
            .respond_with(ResponseTemplate::new(status).set_body_json(body));
        if let Some(n) = times {
            mock = mock.up_to_n_times(n);
        }
        mock.mount(&self.node).await;
    }

    /// The node answers `GET /api/sessions/{id}`.
    pub async fn node_session_answers(&self, remote_id: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(format!("/api/sessions/{remote_id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&self.node)
            .await;
    }

    /// Send requests the node received for `remote_id`, as `(idempotency key, json body)`.
    pub async fn sends_to(&self, remote_id: &str) -> Vec<(String, Value)> {
        sends(&self.node, remote_id).await
    }

    pub async fn call(
        &self,
        method: &str,
        uri: &str,
        key: Option<&str>,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(key) = key {
            req = req.header("authorization", format!("Bearer {key}"));
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let req = match body {
            Some(b) => req
                .header("content-type", "application/json")
                .body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        self.raw(req).await
    }

    pub async fn raw(&self, req: Request<Body>) -> (StatusCode, Value) {
        let (status, _, value) = self.raw_full(req).await;
        (status, value)
    }

    pub async fn raw_full(&self, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
        let res = self.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, headers, value)
    }

    /// Like [`Harness::call`], with the response headers.
    pub async fn call_full(
        &self,
        method: &str,
        uri: &str,
        key: Option<&str>,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(key) = key {
            req = req.header("authorization", format!("Bearer {key}"));
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let req = match body {
            Some(b) => req
                .header("content-type", "application/json")
                .body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        self.raw_full(req).await
    }

    /// `GET uri` with the tenant's key; must answer 200.
    pub async fn get(&self, uri: &str) -> Value {
        let (status, body) = self.call("GET", uri, Some(&self.key), &[], None).await;
        assert_eq!(status, StatusCode::OK, "GET {uri}: {body}");
        body
    }

    /// Another tenant with its own API key: `(tenant id, key)`.
    pub async fn tenant(&self, name: &str) -> (Uuid, String) {
        let tenant_id = store::create_tenant(&self.state.db, name).await.unwrap();
        let new = auth::generate();
        store::insert_api_key(&self.state.db, tenant_id, "test", &new.prefix, &new.hash)
            .await
            .unwrap();
        (tenant_id, new.secret)
    }

    /// Creates (or replaces) a plan and puts the tenant on it.
    pub async fn set_plan(&self, tenant_id: Uuid, plan: PlanRow) {
        store::upsert_plan(&self.state.db, &plan, OffsetDateTime::now_utc())
            .await
            .unwrap();
        assert!(
            store::set_tenant_plan(&self.state.db, tenant_id, &plan.name)
                .await
                .unwrap()
        );
    }

    /// One number from the database.
    pub async fn count(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&self.state.db)
            .await
            .unwrap()
    }

    /// Actions in the audit log, oldest first; of one tenant, or of all.
    pub async fn audit_actions(&self, tenant_id: Option<Uuid>) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT action FROM audit_log WHERE ($1::uuid IS NULL OR tenant_id = $1) ORDER BY id",
        )
        .bind(tenant_id)
        .fetch_all(&self.state.db)
        .await
        .unwrap()
    }

    /// Sets the tenant's webhook endpoint through the API; returns the signing secret.
    pub async fn set_webhook(&self, key: &str, url: &str) -> String {
        let (status, body) = self
            .call(
                "PUT",
                "/v1/webhook",
                Some(key),
                &[],
                Some(json!({ "url": url })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["secret"]
            .as_str()
            .expect("secret on creation")
            .to_owned()
    }

    /// Runs webhook delivery until no event is due.
    pub async fn deliver(&self) -> usize {
        let mut total = 0;
        for _ in 0..50 {
            let n = webhooks::deliver_once(&self.state).await.unwrap();
            if n == 0 {
                return total;
            }
            total += n;
        }
        panic!("webhook delivery did not settle");
    }

    /// Makes every waiting event due now and ends every endpoint pause.
    pub async fn fast_forward_events(&self) {
        sqlx::query("UPDATE tenant_events SET next_attempt_at = now() WHERE status = 'pending'")
            .execute(&self.state.db)
            .await
            .unwrap();
        sqlx::query("UPDATE webhook_endpoints SET paused_until = NULL")
            .execute(&self.state.db)
            .await
            .unwrap();
    }

    /// `POST /v1/messages` with the tenant's key.
    pub async fn send(&self, body: Value) -> (StatusCode, Value) {
        self.call("POST", "/v1/messages", Some(&self.key), &[], Some(body))
            .await
    }

    pub async fn message(&self, id: &str) -> Value {
        let (status, body) = self
            .call(
                "GET",
                &format!("/v1/messages/{id}"),
                Some(&self.key),
                &[],
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// Runs the dispatcher until no message is due.
    pub async fn dispatch(&self) -> usize {
        let mut total = 0;
        for _ in 0..20 {
            let n = dispatcher::dispatch_once(&self.state).await.unwrap();
            if n == 0 {
                return total;
            }
            total += n;
        }
        panic!("dispatcher did not settle");
    }

    /// Makes every queued message due now and ends every cooldown.
    pub async fn fast_forward(&self) {
        sqlx::query("UPDATE messages SET next_attempt_at = now() WHERE status = 'queued'")
            .execute(&self.state.db)
            .await
            .unwrap();
        sqlx::query("UPDATE sessions SET cooldown_until = NULL")
            .execute(&self.state.db)
            .await
            .unwrap();
    }

    pub async fn session_row(&self, id: Uuid) -> (i32, Option<OffsetDateTime>) {
        sqlx::query_as("SELECT consecutive_failures, cooldown_until FROM sessions WHERE id = $1")
            .bind(id)
            .fetch_one(&self.state.db)
            .await
            .unwrap()
    }

    /// Posts a signed OpenWA webhook.
    pub async fn webhook(&self, body: &Value, idempotency_key: &str) -> StatusCode {
        let raw = body.to_string();
        let req = Request::builder()
            .method("POST")
            .uri(format!("/v1/hooks/openwa/{NODE}"))
            .header("content-type", "application/json")
            .header("x-openwa-signature", sign(WEBHOOK_SECRET, raw.as_bytes()))
            .header("x-openwa-idempotency-key", idempotency_key)
            .body(Body::from(raw))
            .unwrap();
        self.raw(req).await.0
    }
}

pub fn sign(secret: &str, body: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

/// Serves `sessions` as `server`'s session list (replacing its earlier mocks).
pub async fn lists(server: &MockServer, sessions: Vec<Value>) {
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/api/sessions"))
        .and(header("x-api-key", NODE_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(Value::Array(sessions)))
        .mount(server)
        .await;
}

/// `server` answers `send-text` for `remote_id` with `status` + `body`.
pub async fn send_answers(server: &MockServer, remote_id: &str, status: u16, body: Value) {
    Mock::given(method("POST"))
        .and(path(format!(
            "/api/sessions/{remote_id}/messages/send-text"
        )))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

/// Send requests `server` received for `remote_id`, as `(idempotency key, json body)`.
pub async fn sends(server: &MockServer, remote_id: &str) -> Vec<(String, Value)> {
    let wanted = format!("/api/sessions/{remote_id}/messages/send-text");
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path() == wanted)
        .map(|r| {
            let key = r
                .headers
                .get("idempotency-key")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            (key, r.body_json().unwrap())
        })
        .collect()
}

/// A tenant's webhook receiver: answers `POST /hook` with `status`.
pub async fn receiver(status: u16) -> MockServer {
    let server = MockServer::start().await;
    receiver_answers(&server, status).await;
    server
}

/// Makes a receiver answer `status` from now on.
pub async fn receiver_answers(server: &MockServer, status: u16) {
    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(status))
        .mount(server)
        .await;
}

pub fn hook_url(server: &MockServer) -> String {
    format!("{}/hook", server.uri())
}

/// A delivery a receiver got.
pub struct Delivery {
    pub headers: HeaderMap,
    pub raw: Vec<u8>,
    pub body: Value,
}

impl Delivery {
    pub fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    }
}

/// The deliveries a receiver got, in order.
pub async fn deliveries(server: &MockServer) -> Vec<Delivery> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| Delivery {
            body: serde_json::from_slice(&r.body).unwrap(),
            raw: r.body.clone(),
            headers: r.headers.clone(),
        })
        .collect()
}

/// A wiremock server on a port of our choosing, so a test can stop it and later start a server
/// on the same address again. Outside the ephemeral range, so nothing else is handed the port
/// while it is closed.
pub struct FixedNode {
    pub addr: std::net::SocketAddr,
    pub server: Option<MockServer>,
}

impl FixedNode {
    pub async fn start() -> Self {
        for _ in 0..200 {
            let port = 20_000 + (Uuid::new_v4().as_u128() % 10_000) as u16;
            if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", port)) {
                let addr = listener.local_addr().unwrap();
                let server = MockServer::builder().listener(listener).start().await;
                return Self {
                    addr,
                    server: Some(server),
                };
            }
        }
        panic!("no free port for a test node");
    }

    pub fn uri(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn server(&self) -> &MockServer {
        self.server.as_ref().expect("the node is up")
    }

    /// Stops the node: connections to it are refused from now on.
    pub async fn stop(&mut self) {
        self.server = None;
        for _ in 0..200 {
            if tokio::net::TcpStream::connect(self.addr).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the test node did not stop");
    }

    /// Starts a fresh node on the same address.
    pub async fn restart(&mut self) {
        for _ in 0..200 {
            if let Ok(listener) = std::net::TcpListener::bind(self.addr) {
                self.server = Some(MockServer::builder().listener(listener).start().await);
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the test node's port was taken");
    }
}

/// A plan with no limits, to change field by field.
pub fn plan(name: &str) -> PlanRow {
    PlanRow {
        name: name.to_owned(),
        requests_per_minute: None,
        burst: None,
        messages_per_day: None,
        messages_per_month: None,
        max_queued: None,
        max_sessions: Some(0),
    }
}
