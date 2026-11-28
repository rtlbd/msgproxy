//! Test harness: a real PostgreSQL (from `#[sqlx::test]`) and a mocked OpenWA node.

#![allow(dead_code)] // each test binary uses a different subset

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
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
use msgproxy::{api, auth, dispatcher, poller, store};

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
    let node = MockServer::start().await;
    let text = format!(
        r#"
        database_url = "postgres://unused"
        {extra_toml}

        [[nodes]]
        name = "{NODE}"
        base_url = "{uri}"
        api_key = "{NODE_KEY}"
        webhook_secret = "{WEBHOOK_SECRET}"
        timeout_secs = 5
        "#,
        uri = node.uri(),
    );
    let config = Config::parse(&text).expect("test config parses");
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
        self.node.reset().await;
        Mock::given(method("GET"))
            .and(path("/api/sessions"))
            .and(header("x-api-key", NODE_KEY))
            .respond_with(ResponseTemplate::new(200).set_body_json(Value::Array(sessions)))
            .mount(&self.node)
            .await;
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
        let wanted = format!("/api/sessions/{remote_id}/messages/send-text");
        self.node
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
        let res = self.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, value)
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
