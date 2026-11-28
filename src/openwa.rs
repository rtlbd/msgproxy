//! The OpenWA (wa-gateway) HTTP API: client and send-outcome classification.
//!
//! Classification follows OpenWA's idempotency rules (verified against its source): a send that
//! fails before reaching WhatsApp releases the `Idempotency-Key`; a send whose outcome is uncertain
//! marks it, and every later use of that key on that session answers
//! `409 IDEMPOTENCY_OUTCOME_UNKNOWN` instead of sending. So retrying the **same** session with the
//! **same** key is always safe, and moving to another session is safe only when nothing can have
//! been sent. See `docs/architecture.md#delivery-semantics`.

use std::time::Duration;

use reqwest::{StatusCode, Url, header};
use serde::Deserialize;
use time::OffsetDateTime;

use crate::config::NodeConfig;

/// Retry delay used for `IDEMPOTENCY_KEY_IN_PROGRESS` when the node gives none.
const IN_PROGRESS_RETRY: Duration = Duration::from_secs(5);
/// Longest error text kept from a node answer.
const DETAIL_MAX: usize = 300;

#[derive(Debug, Clone)]
pub struct NodeClient {
    name: String,
    base: Url,
    api_key: String,
    http: reqwest::Client,
}

/// A session as listed by `GET /api/sessions`. Unknown fields are ignored.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSession {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    pub status: String,
    #[serde(default)]
    pub phone: Option<String>,
    #[serde(default)]
    pub engine_loaded: bool,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub last_active: Option<OffsetDateTime>,
    #[serde(default)]
    pub restriction: Option<RemoteRestriction>,
    /// The provider's rating of the number's standing, where it has one. OpenWA has none; the
    /// Cloud API's is `green`, `yellow` or `red`.
    #[serde(skip)]
    pub quality: Option<String>,
}

impl RemoteSession {
    /// The session with every text PostgreSQL can store: it refuses the NUL character, which
    /// JSON allows. A session whose id contains one cannot be addressed and is dropped. Without
    /// this, one odd session name would make every poll of its node fail at the database.
    pub fn storable(&self) -> Option<Self> {
        if self.id.contains('\0') {
            return None;
        }
        let clean = |s: &String| s.replace('\0', "");
        Some(Self {
            id: self.id.clone(),
            name: self.name.as_ref().map(clean),
            status: clean(&self.status),
            phone: self.phone.as_ref().map(clean),
            engine_loaded: self.engine_loaded,
            last_active: self.last_active,
            restriction: self.restriction.as_ref().map(|r| RemoteRestriction {
                kind: clean(&r.kind),
                expires_at: r.expires_at,
            }),
            quality: self.quality.as_ref().map(clean),
        })
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteRestriction {
    pub kind: String,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub expires_at: Option<OffsetDateTime>,
}

/// A webhook registered on a session, as OpenWA lists it. It never returns the secret.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteWebhook {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default = "yes")]
    pub active: bool,
    #[serde(default)]
    pub retry_count: Option<i64>,
}

fn yes() -> bool {
    true
}

/// A session's QR code for linking, as `GET …/qr` returns it.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteQr {
    /// A PNG as a `data:` URL.
    pub qr_code: String,
    #[serde(default)]
    pub status: Option<String>,
}

/// A pairing code for linking by phone number, as `POST …/pairing-code` returns it.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemotePairing {
    pub pairing_code: String,
    #[serde(default)]
    pub status: Option<String>,
}

/// What msgproxy wants registered on a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookSpec {
    pub url: String,
    /// Sorted.
    pub events: Vec<String>,
    pub secret: String,
    pub retry_count: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    #[error("node {node}: request failed: {source}")]
    Transport {
        node: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("node {node}: HTTP {status}: {detail}")]
    Status {
        node: String,
        status: u16,
        detail: String,
    },
    #[error("node {node}: invalid response: {detail}")]
    Invalid { node: String, detail: String },
    /// The node was asked too often and refused to answer for now (a rate limit of the Cloud
    /// API's management calls). It says nothing about the node's health.
    #[error("node {node}: asked too often: {detail}")]
    Throttled { node: String, detail: String },
}

/// The class of a node's answer to a send. Decides what the dispatcher may do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    /// Accepted by the gateway.
    Sent { provider_message_id: Option<String> },
    /// Nothing can have been sent: safe to try another session.
    NotSent {
        detail: String,
        retry_after: Option<Duration>,
    },
    /// `400`: the session's engine decides. No engine: nothing was sent ([`SendOutcome::NotSent`]);
    /// otherwise the request was refused ([`SendOutcome::Rejected`]).
    CheckEngine { detail: String },
    /// Refused for good. Not retried anywhere.
    Rejected { detail: String },
    /// May have been sent: retry only this session, with the same key.
    Ambiguous {
        detail: String,
        retry_after: Option<Duration>,
        /// `false` when the session itself is not at fault (a previous attempt is still running).
        blame_session: bool,
    },
    /// The gateway cannot tell whether it was sent (`IDEMPOTENCY_OUTCOME_UNKNOWN`). Final.
    Unknown { detail: String },
}

/// A send's outcome with the HTTP status, when there was one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendResult {
    pub outcome: SendOutcome,
    pub http_status: Option<u16>,
    /// No connection to the node could be opened: evidence about the node, not the session
    /// (the circuit breaker counts it).
    pub connect_failed: bool,
}

impl NodeError {
    /// No connection to the node could be opened.
    pub fn is_connect(&self) -> bool {
        matches!(self, NodeError::Transport { source, .. } if source.is_connect())
    }

    /// The HTTP status the node answered with, if it answered.
    pub fn status(&self) -> Option<u16> {
        match self {
            NodeError::Status { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// What went wrong, without the node's address or its answer's text: for anything a tenant
    /// can read. The `Display` form names the URL and belongs in the operator's log only.
    pub fn summary(&self) -> String {
        match self {
            NodeError::Transport { source, .. } if source.is_connect() => {
                "could not connect to the node".to_owned()
            }
            NodeError::Transport { source, .. } if source.is_timeout() => {
                "the node did not answer in time".to_owned()
            }
            NodeError::Transport { .. } => "the request to the node failed".to_owned(),
            NodeError::Status { status, .. } => format!("the node answered HTTP {status}"),
            NodeError::Invalid { .. } => "the node's answer could not be read".to_owned(),
            NodeError::Throttled { .. } => "the node is being asked too often".to_owned(),
        }
    }
}

impl NodeClient {
    pub fn new(cfg: &NodeConfig) -> Result<Self, String> {
        let base = Url::parse(cfg.base_url.trim_end_matches('/'))
            .map_err(|e| format!("node {}: base_url: {e}", cfg.name))?;
        if base.cannot_be_a_base() {
            return Err(format!("node {}: base_url cannot be a base URL", cfg.name));
        }
        let timeout = Duration::from_secs(cfg.timeout_secs);
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout.min(Duration::from_secs(10)))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("msgproxy/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("node {}: HTTP client: {e}", cfg.name))?;
        Ok(Self {
            name: cfg.name.clone(),
            base,
            api_key: cfg.api_key.clone(),
            http,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// `base` + `/api/…segments`, each segment percent-encoded.
    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        {
            // `cannot_be_a_base` was rejected in `new`, so this cannot fail.
            let mut path = url
                .path_segments_mut()
                .expect("base URL validated in NodeClient::new");
            path.pop_if_empty().push("api");
            for segment in segments {
                path.push(segment);
            }
        }
        url
    }

    pub async fn list_sessions(&self) -> Result<Vec<RemoteSession>, NodeError> {
        self.get_json(self.url(&["sessions"])).await
    }

    pub async fn get_session(&self, remote_id: &str) -> Result<RemoteSession, NodeError> {
        self.get_json(self.url(&["sessions", remote_id])).await
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, url: Url) -> Result<T, NodeError> {
        let response = self
            .http
            .get(url)
            .header("X-API-Key", &self.api_key)
            .send()
            .await
            .map_err(|source| NodeError::Transport {
                node: self.name.clone(),
                source,
            })?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .map_err(|source| NodeError::Transport {
                node: self.name.clone(),
                source,
            })?;
        if !status.is_success() {
            return Err(NodeError::Status {
                node: self.name.clone(),
                status: status.as_u16(),
                detail: error_detail(status, &body),
            });
        }
        serde_json::from_slice(&body).map_err(|e| NodeError::Invalid {
            node: self.name.clone(),
            detail: e.to_string(),
        })
    }

    /// `POST /api/sessions/{id}/messages/send-text`.
    pub async fn send_text(
        &self,
        remote_id: &str,
        chat_id: &str,
        text: &str,
        idempotency_key: &str,
    ) -> SendResult {
        let url = self.url(&["sessions", remote_id, "messages", "send-text"]);
        let response = self
            .http
            .post(url)
            .header("X-API-Key", &self.api_key)
            .header("Idempotency-Key", idempotency_key)
            .json(&serde_json::json!({ "chatId": chat_id, "text": text }))
            .send()
            .await;
        let response = match response {
            Ok(r) => r,
            Err(e) => {
                let connect_failed = e.is_connect();
                // The outcome's text ends up in the message's `error`, which the tenant reads:
                // keep the node's address out of it. The class does not depend on the URL.
                let e = e.without_url();
                return SendResult {
                    outcome: classify_transport(&e),
                    http_status: None,
                    connect_failed,
                };
            }
        };
        let status = response.status();
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        // A 2xx whose body cannot be read was still accepted; for errors, the status decides.
        let body = response.bytes().await.unwrap_or_default();
        SendResult {
            outcome: classify(status, &body, retry_after.as_deref()),
            http_status: Some(status.as_u16()),
            connect_failed: false,
        }
    }

    /// `POST /api/sessions`: creates a session. The name must be unique on the node (3–50
    /// characters of `[a-zA-Z0-9-]`); a duplicate answers `409`. The session is `created`, not
    /// started. Needs a key that is not restricted to certain sessions.
    pub async fn create_session(&self, name: &str) -> Result<RemoteSession, NodeError> {
        let body = serde_json::json!({ "name": name });
        let response = self
            .send(reqwest::Method::POST, self.url(&["sessions"]), Some(&body))
            .await?;
        serde_json::from_slice(&response).map_err(|e| NodeError::Invalid {
            node: self.name.clone(),
            detail: e.to_string(),
        })
    }

    /// `DELETE /api/sessions/{id}`. Already gone counts as done.
    pub async fn delete_session(&self, remote_id: &str) -> Result<(), NodeError> {
        match self
            .send(
                reqwest::Method::DELETE,
                self.url(&["sessions", remote_id]),
                None,
            )
            .await
        {
            Ok(_) | Err(NodeError::Status { status: 404, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `GET /api/sessions/{id}/qr`. Answers `400` while there is no QR code to show: the
    /// session is not started, not ready for one yet, or already linked.
    pub async fn qr_code(&self, remote_id: &str) -> Result<RemoteQr, NodeError> {
        self.get_json(self.url(&["sessions", remote_id, "qr"]))
            .await
    }

    /// `POST /api/sessions/{id}/pairing-code`. `phone` is digits in international format.
    pub async fn pairing_code(
        &self,
        remote_id: &str,
        phone: &str,
    ) -> Result<RemotePairing, NodeError> {
        let body = serde_json::json!({ "phoneNumber": phone });
        let response = self
            .send(
                reqwest::Method::POST,
                self.url(&["sessions", remote_id, "pairing-code"]),
                Some(&body),
            )
            .await?;
        serde_json::from_slice(&response).map_err(|e| NodeError::Invalid {
            node: self.name.clone(),
            detail: e.to_string(),
        })
    }

    /// `GET /api/sessions/{id}/webhooks`.
    pub async fn list_webhooks(&self, remote_id: &str) -> Result<Vec<RemoteWebhook>, NodeError> {
        self.get_json(self.url(&["sessions", remote_id, "webhooks"]))
            .await
    }

    /// `POST /api/sessions/{id}/webhooks`. OpenWA does not look for an existing webhook with
    /// the same URL: every call adds one, so the caller lists first.
    pub async fn create_webhook(
        &self,
        remote_id: &str,
        spec: &WebhookSpec,
    ) -> Result<RemoteWebhook, NodeError> {
        let body = serde_json::json!({
            "url": spec.url,
            "events": spec.events,
            "secret": spec.secret,
            "retryCount": spec.retry_count,
        });
        let response = self
            .send(
                reqwest::Method::POST,
                self.url(&["sessions", remote_id, "webhooks"]),
                Some(&body),
            )
            .await?;
        serde_json::from_slice(&response).map_err(|e| NodeError::Invalid {
            node: self.name.clone(),
            detail: e.to_string(),
        })
    }

    /// `PUT /api/sessions/{id}/webhooks/{webhook}`: sets events, secret and retries, and makes
    /// it active. The secret is always sent, because the node never says what it has.
    pub async fn update_webhook(
        &self,
        remote_id: &str,
        webhook_id: &str,
        spec: &WebhookSpec,
    ) -> Result<(), NodeError> {
        let body = serde_json::json!({
            "url": spec.url,
            "events": spec.events,
            "secret": spec.secret,
            "retryCount": spec.retry_count,
            "active": true,
        });
        self.send(
            reqwest::Method::PUT,
            self.url(&["sessions", remote_id, "webhooks", webhook_id]),
            Some(&body),
        )
        .await
        .map(drop)
    }

    /// `DELETE /api/sessions/{id}/webhooks/{webhook}`. Already gone counts as done.
    pub async fn delete_webhook(&self, remote_id: &str, webhook_id: &str) -> Result<(), NodeError> {
        match self
            .send(
                reqwest::Method::DELETE,
                self.url(&["sessions", remote_id, "webhooks", webhook_id]),
                None,
            )
            .await
        {
            Ok(_) | Err(NodeError::Status { status: 404, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// One request with the node's key; the body of a `2xx` answer, else the error.
    async fn send(
        &self,
        method: reqwest::Method,
        url: Url,
        body: Option<&serde_json::Value>,
    ) -> Result<Vec<u8>, NodeError> {
        let transport = |source| NodeError::Transport {
            node: self.name.clone(),
            source,
        };
        let mut request = self
            .http
            .request(method, url)
            .header("X-API-Key", &self.api_key);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(transport)?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(transport)?;
        if !status.is_success() {
            return Err(NodeError::Status {
                node: self.name.clone(),
                status: status.as_u16(),
                detail: error_detail(status, &bytes),
            });
        }
        Ok(bytes.to_vec())
    }

    /// `POST /api/sessions/{id}/start`: launches the session's engine. OpenWA marks every
    /// session `disconnected` when its process starts and, unless its `AUTO_START_SESSIONS` is
    /// on, waits for this call. It answers `400` when the session is already started or
    /// starting, or the node is at its concurrent-session cap.
    pub async fn start_session(&self, remote_id: &str) -> Result<(), NodeError> {
        let response = self
            .http
            .post(self.url(&["sessions", remote_id, "start"]))
            .header("X-API-Key", &self.api_key)
            .send()
            .await
            .map_err(|source| NodeError::Transport {
                node: self.name.clone(),
                source,
            })?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let body = response.bytes().await.unwrap_or_default();
        Err(NodeError::Status {
            node: self.name.clone(),
            status: status.as_u16(),
            detail: error_detail(status, &body),
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ErrorBody {
    #[serde(default)]
    message: Option<serde_json::Value>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    retry_after_seconds: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SentBody {
    #[serde(default)]
    message_id: Option<String>,
}

/// Classifies a node's HTTP answer to `send-text`. Pure; the table is in the module docs and in
/// `docs/architecture.md#delivery-semantics`.
pub fn classify(status: StatusCode, body: &[u8], retry_after_header: Option<&str>) -> SendOutcome {
    if status.is_success() {
        let provider_message_id = serde_json::from_slice::<SentBody>(body)
            .ok()
            .and_then(|b| b.message_id)
            .filter(|id| !id.is_empty());
        return SendOutcome::Sent {
            provider_message_id,
        };
    }

    let parsed: ErrorBody = serde_json::from_slice(body).unwrap_or_default();
    let detail = error_detail(status, body);
    let retry_after = retry_after_header
        .and_then(parse_retry_after)
        .or_else(|| parsed.retry_after_seconds.and_then(seconds));

    match status.as_u16() {
        // OpenWA's API never redirects: a proxy in front answered, the app saw nothing.
        300..=399 => SendOutcome::NotSent {
            detail,
            retry_after,
        },
        400 => SendOutcome::CheckEngine { detail },
        // 401 and 403 come from guards before the send is claimed; an engine 403 means WhatsApp
        // refused the send. 404 on send-text (no quoted message) means the session is unknown.
        401 | 403 | 404 => SendOutcome::NotSent {
            detail,
            retry_after,
        },
        408 => SendOutcome::Ambiguous {
            detail,
            retry_after,
            blame_session: true,
        },
        409 => match parsed.code.as_deref() {
            Some("ENGINE_PAGE_RELOADING") => SendOutcome::NotSent {
                detail,
                retry_after,
            },
            Some("IDEMPOTENCY_KEY_IN_PROGRESS") => SendOutcome::Ambiguous {
                detail,
                retry_after: retry_after.or(Some(IN_PROGRESS_RETRY)),
                blame_session: false,
            },
            Some("IDEMPOTENCY_OUTCOME_UNKNOWN") => SendOutcome::Unknown { detail },
            // Without a code: not connected, or connection lost mid-send. Cannot tell apart.
            _ => SendOutcome::Ambiguous {
                detail,
                retry_after,
                blame_session: true,
            },
        },
        429 => SendOutcome::NotSent {
            detail,
            retry_after,
        },
        501 => SendOutcome::Rejected { detail },
        500..=599 => SendOutcome::Ambiguous {
            detail,
            retry_after,
            blame_session: true,
        },
        // 413, 422 and any other client error: the request itself was refused.
        _ => SendOutcome::Rejected { detail },
    }
}

/// A transport failure: only a failed connection proves the request never left.
pub fn classify_transport(error: &reqwest::Error) -> SendOutcome {
    let detail = truncate(&format!("transport: {error}"));
    if error.is_connect() {
        SendOutcome::NotSent {
            detail,
            retry_after: None,
        }
    } else {
        SendOutcome::Ambiguous {
            detail,
            retry_after: None,
            blame_session: true,
        }
    }
}

/// `Retry-After` as delay-seconds. (HTTP-dates are not used by OpenWA or nginx here.)
fn parse_retry_after(value: &str) -> Option<Duration> {
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

fn seconds(s: f64) -> Option<Duration> {
    (s.is_finite() && (0.0..=86_400.0).contains(&s)).then(|| Duration::from_secs_f64(s))
}

fn error_detail(status: StatusCode, body: &[u8]) -> String {
    let parsed: ErrorBody = serde_json::from_slice(body).unwrap_or_default();
    let message = match parsed.message {
        Some(serde_json::Value::String(s)) => s,
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
            .collect::<Vec<_>>()
            .join("; "),
        Some(other) => other.to_string(),
        None => String::from_utf8_lossy(body).into_owned(),
    };
    let code = parsed.code.map(|c| format!(" {c}")).unwrap_or_default();
    truncate(&format!(
        "HTTP {}{code}: {}",
        status.as_u16(),
        message.trim()
    ))
}

fn truncate(s: &str) -> String {
    if s.len() <= DETAIL_MAX {
        return s.to_owned();
    }
    let mut end = DETAIL_MAX;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(status: u16, body: &str) -> SendOutcome {
        classify(StatusCode::from_u16(status).unwrap(), body.as_bytes(), None)
    }

    fn err(status: u16, code: Option<&str>) -> String {
        let code = code
            .map(|c| format!(r#","code":"{c}""#))
            .unwrap_or_default();
        format!(r#"{{"statusCode":{status},"message":"m"{code}}}"#)
    }

    #[test]
    fn success_carries_the_message_id() {
        assert_eq!(
            c(201, r#"{"messageId":"true_8801@c.us_3EB0","timestamp":1}"#),
            SendOutcome::Sent {
                provider_message_id: Some("true_8801@c.us_3EB0".into())
            }
        );
        assert_eq!(
            c(200, "not json"),
            SendOutcome::Sent {
                provider_message_id: None
            }
        );
    }

    #[test]
    fn not_sent_classes() {
        for (status, code) in [
            (401, None),
            (403, None),
            (404, None),
            (409, Some("ENGINE_PAGE_RELOADING")),
            (429, Some("SEND_PACING_LIMITED")),
            (302, None),
        ] {
            assert!(
                matches!(c(status, &err(status, code)), SendOutcome::NotSent { .. }),
                "{status} {code:?}"
            );
        }
    }

    #[test]
    fn bad_request_needs_the_engine_state() {
        assert!(matches!(
            c(400, &err(400, None)),
            SendOutcome::CheckEngine { .. }
        ));
    }

    #[test]
    fn ambiguous_classes_never_fail_over() {
        for (status, code) in [
            (409, None),
            (409, Some("SOMETHING_NEW")),
            (500, None),
            (502, None),
            (503, None),
            (504, None),
            (408, None),
        ] {
            match c(status, &err(status, code)) {
                SendOutcome::Ambiguous { blame_session, .. } => assert!(blame_session),
                other => panic!("{status} {code:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn in_progress_retries_soon_without_blame() {
        assert_eq!(
            c(409, &err(409, Some("IDEMPOTENCY_KEY_IN_PROGRESS"))),
            SendOutcome::Ambiguous {
                detail: "HTTP 409 IDEMPOTENCY_KEY_IN_PROGRESS: m".into(),
                retry_after: Some(IN_PROGRESS_RETRY),
                blame_session: false,
            }
        );
    }

    #[test]
    fn outcome_unknown_is_final() {
        assert!(matches!(
            c(409, &err(409, Some("IDEMPOTENCY_OUTCOME_UNKNOWN"))),
            SendOutcome::Unknown { .. }
        ));
    }

    #[test]
    fn rejected_classes() {
        for status in [413, 422, 501, 415] {
            assert!(
                matches!(c(status, &err(status, None)), SendOutcome::Rejected { .. }),
                "{status}"
            );
        }
    }

    #[test]
    fn retry_after_from_header_or_body() {
        let body = r#"{"statusCode":429,"message":"slow","retryAfterSeconds":7}"#;
        let from_body = classify(StatusCode::TOO_MANY_REQUESTS, body.as_bytes(), None);
        let from_header = classify(StatusCode::TOO_MANY_REQUESTS, body.as_bytes(), Some("3"));
        let retry = |o: SendOutcome| match o {
            SendOutcome::NotSent { retry_after, .. } => retry_after,
            other => panic!("{other:?}"),
        };
        assert_eq!(retry(from_body), Some(Duration::from_secs(7)));
        assert_eq!(retry(from_header), Some(Duration::from_secs(3)));
        let bogus = classify(
            StatusCode::TOO_MANY_REQUESTS,
            br#"{"retryAfterSeconds":-1}"#,
            Some("soon"),
        );
        assert_eq!(retry(bogus), None);
    }

    #[test]
    fn detail_joins_validation_messages_and_truncates() {
        let body = r#"{"statusCode":400,"message":["chatId must be a string","text too long"]}"#;
        match c(400, body) {
            SendOutcome::CheckEngine { detail } => {
                assert_eq!(detail, "HTTP 400: chatId must be a string; text too long");
            }
            other => panic!("{other:?}"),
        }
        let long = format!(r#"{{"message":"{}"}}"#, "é".repeat(400));
        match c(400, &long) {
            SendOutcome::CheckEngine { detail } => {
                assert!(detail.len() <= DETAIL_MAX + '…'.len_utf8());
                assert!(detail.ends_with('…'));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn remote_session_parses_openwa_json() {
        let json = r#"[{
            "id": "0a941dac-a965-45e7-b318-74ae8be134f0",
            "name": "sales-01",
            "status": "ready",
            "phone": "8801712345678",
            "pushName": "Shop",
            "connectedAt": "2026-11-28T10:00:00.000Z",
            "lastActive": "2026-11-28T10:30:00.123Z",
            "createdAt": "2026-11-01T09:00:00Z",
            "updatedAt": "2026-11-28T10:00:00Z",
            "engineLoaded": true,
            "restriction": {"kind": "reachout_timelock", "code": "BIZ_QUALITY",
                            "expiresAt": "2026-12-01T00:00:00Z"}
        }, {
            "id": "b", "name": "x", "status": "qr_ready", "phone": null,
            "lastActive": null, "restriction": null,
            "createdAt": "2026-11-01T09:00:00Z", "updatedAt": "2026-11-01T09:00:00Z",
            "engineLoaded": false
        }]"#;
        let sessions: Vec<RemoteSession> = serde_json::from_str(json).unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions[0].engine_loaded);
        assert_eq!(sessions[0].phone.as_deref(), Some("8801712345678"));
        assert_eq!(
            sessions[0].last_active,
            Some(time::macros::datetime!(2026-11-28 10:30:00.123 UTC))
        );
        let r = sessions[0].restriction.as_ref().unwrap();
        assert_eq!(r.kind, "reachout_timelock");
        assert!(r.expires_at.is_some());
        assert_eq!(sessions[1].phone, None);
        assert_eq!(sessions[1].restriction, None);
    }

    #[test]
    fn text_postgres_cannot_store_is_cleaned_before_it_gets_there() {
        let json = r#"{"id": "a", "name": "bad\u0000name", "status": "rea\u0000dy",
                       "phone": "8801\u0000", "engineLoaded": true,
                       "restriction": {"kind": "x\u0000y"}}"#;
        let s: RemoteSession = serde_json::from_str(json).unwrap();
        let clean = s.storable().unwrap();
        assert_eq!(clean.name.as_deref(), Some("badname"));
        assert_eq!(clean.status, "ready");
        assert_eq!(clean.phone.as_deref(), Some("8801"));
        assert_eq!(clean.restriction.unwrap().kind, "xy");
        assert!(clean.engine_loaded);
        // An ordinary session is unchanged.
        let fine: RemoteSession =
            serde_json::from_str(r#"{"id": "b", "status": "ready"}"#).unwrap();
        assert_eq!(fine.storable().as_ref(), Some(&fine));
        // An id that cannot be stored cannot be used to call the node either.
        let odd: RemoteSession =
            serde_json::from_str(r#"{"id": "c\u0000", "status": "ready"}"#).unwrap();
        assert_eq!(odd.storable(), None);
    }

    #[test]
    fn node_errors_have_a_summary_without_addresses() {
        let status = NodeError::Status {
            node: "node-1".into(),
            status: 400,
            detail: "HTTP 400: Maximum concurrent sessions reached (20)".into(),
        };
        assert_eq!(status.summary(), "the node answered HTTP 400");
        let invalid = NodeError::Invalid {
            node: "node-1".into(),
            detail: "expected value at line 1".into(),
        };
        assert_eq!(invalid.summary(), "the node's answer could not be read");
        assert!(!status.is_connect());
    }

    #[test]
    fn urls_are_built_under_base_path_and_encoded() {
        let cfg = NodeConfig {
            name: "n".into(),
            provider: crate::config::Provider::OpenWa,
            base_url: "https://wa.example.com/gw/".into(),
            api_key: "k".into(),
            webhook_secret: "0123456789abcdef".into(),
            account_id: None,
            verify_token: None,
            api_version: None,
            timeout_secs: 5,
            max_sessions: None,
        };
        let client = NodeClient::new(&cfg).unwrap();
        assert_eq!(
            client
                .url(&["sessions", "a/b", "messages", "send-text"])
                .as_str(),
            "https://wa.example.com/gw/api/sessions/a%2Fb/messages/send-text"
        );
        let root = NodeClient::new(&NodeConfig {
            base_url: "http://10.0.0.5:2785".into(),
            ..cfg
        })
        .unwrap();
        assert_eq!(
            root.url(&["sessions"]).as_str(),
            "http://10.0.0.5:2785/api/sessions"
        );
    }
}
