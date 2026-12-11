//! Tenant webhooks: validating endpoint URLs, signing and delivering events, and the delivery
//! worker. Reference for clients: `docs/api.md#webhooks`.
//!
//! Delivery is **at least once**: an event is sent until the endpoint answers `2xx` or its
//! attempts run out (`failed`), and it can be sent again on request (replay). Every delivery of
//! one event carries the same `X-Msgproxy-Event-Id`, so a receiver can drop repeats.
//!
//! A tenant chooses the URL, so the URL is hostile input: msgproxy must not be usable to reach
//! addresses inside the operator's network. Unless `webhooks.allow_private_addresses` is set,
//! only public addresses are connected to, checked on the address actually used for the
//! connection (after DNS resolution, so a name that later resolves elsewhere does not help),
//! redirects are never followed, and no proxy is used.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use reqwest::Url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use sha2::Sha256;
use time::OffsetDateTime;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::config::WebhooksConfig;
use crate::health::secs;
use crate::metrics::Counter;
use crate::state::AppState;
use crate::store::{self, AfterDelivery, ClaimedEvent, DeliveryOutcome};

/// Longest endpoint URL accepted.
pub const URL_MAX_LEN: usize = 2048;
/// Events of one tenant in one claim, so a slow endpoint cannot hold every delivery slot.
const PER_TENANT_PER_CLAIM: i64 = 4;
/// How long a claimed event stays with its worker beyond the request timeout.
const LEASE_MARGIN: Duration = Duration::from_secs(30);
/// A failing endpoint is left alone for `PAUSE_BASE × 2^failures`, at most `PAUSE_MAX`.
const PAUSE_BASE: Duration = Duration::from_secs(10);
const PAUSE_MAX: Duration = Duration::from_secs(300);
/// Longest error text kept from a delivery.
const ERROR_MAX: usize = 300;

pub const SECRET_PREFIX: &str = "whsec_";

/// A new signing secret: `whsec_` + 64 hex characters (32 random bytes).
pub fn generate_secret() -> String {
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes[..]);
    format!("{SECRET_PREFIX}{}", hex::encode(bytes))
}

/// `X-Msgproxy-Signature` for a body sent at `timestamp` (Unix seconds):
/// `sha256=` + hex(HMAC-SHA256(secret, "<timestamp>.<body>")). The timestamp is signed so a
/// captured request cannot be presented again later as a fresh one.
pub fn sign(secret: &str, timestamp: i64, body: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes())
        .expect("HMAC accepts a key of any length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

/// Whether msgproxy may connect to this address when private targets are not allowed: only
/// globally routable unicast addresses.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0                                  // 0.0.0.0/8 "this network"
        || (a == 100 && (64..=127).contains(&b))   // 100.64.0.0/10 carrier-grade NAT
        || (a == 192 && b == 0 && c == 0)          // 192.0.0.0/24 protocol assignments
        || (a == 192 && b == 88 && c == 99)        // 192.88.99.0/24 6to4 relay
        || (a == 198 && (18..=19).contains(&b))    // 198.18.0.0/15 benchmarking
        || a >= 240) // 240.0.0.0/4 reserved
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    // An IPv4 address carried inside an IPv6 one is judged as that IPv4 address.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let s = ip.segments();
    let embedded_v4 = |hi: u16, lo: u16| Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo));
    if s[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
        return is_public_v4(embedded_v4(s[6], s[7])); // 64:ff9b::/96 NAT64
    }
    if s[0] == 0x2002 {
        return is_public_v4(embedded_v4(s[1], s[2])); // 2002::/16 6to4
    }
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || ip.is_unique_local()                        // fc00::/7
        || ip.is_unicast_link_local()                  // fe80::/10
        || s[..6] == [0, 0, 0, 0, 0, 0]                // ::/96 IPv4-compatible (deprecated)
        || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 1) // 64:ff9b:1::/48 local NAT64
        || (s[0] == 0x0100 && s[1..4] == [0, 0, 0])    // 100::/64 discard
        || (s[0] == 0x2001 && s[1] == 0x0db8)          // 2001:db8::/32 documentation
        || (s[0] == 0x2001 && s[1] < 0x0200)           // 2001::/23 protocol assignments (Teredo…)
        || (s[0] & 0xffc0) == 0xfec0) // fec0::/10 site-local (deprecated)
}

/// Checks an endpoint URL a tenant gave. Returns the normalised URL or the reason it is refused.
/// The address behind a host name is checked again at every connection.
pub fn validate_url(raw: &str, config: &WebhooksConfig) -> Result<Url, String> {
    if raw.len() > URL_MAX_LEN {
        return Err(format!("the URL is longer than {URL_MAX_LEN} characters"));
    }
    let url = Url::parse(raw).map_err(|e| format!("not a valid URL: {e}"))?;
    match url.scheme() {
        "https" => {}
        "http" if config.allow_http => {}
        "http" => return Err("the URL must use https".into()),
        _ => return Err("the URL must use https".into()),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("the URL must not contain credentials".into());
    }
    if url.fragment().is_some() {
        return Err("the URL must not contain a fragment".into());
    }
    let host = url.host().ok_or("the URL has no host")?;
    if !config.allow_private_addresses {
        let refused = match host {
            url::Host::Ipv4(ip) => !is_public(IpAddr::V4(ip)),
            url::Host::Ipv6(ip) => !is_public(IpAddr::V6(ip)),
            url::Host::Domain(name) => {
                let name = name.trim_end_matches('.').to_ascii_lowercase();
                name == "localhost" || name.ends_with(".localhost") || !name.contains('.')
            }
        };
        if refused {
            return Err("the URL must point to a public address".into());
        }
    }
    Ok(url)
}

/// The address of a URL whose host is an IP literal: reqwest connects to it without resolving.
fn literal_address(url: &Url) -> Option<IpAddr> {
    match url.host()? {
        url::Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
        url::Host::Ipv6(ip) => Some(IpAddr::V6(ip)),
        url::Host::Domain(_) => None,
    }
}

/// The one thing a tenant is told when its endpoint's name leads nowhere msgproxy may connect.
const NOT_PUBLIC: &str = "the endpoint's host name does not resolve to a public address";

/// Where an endpoint lives, without its path or query (which may carry a token): for audit
/// records and logs.
pub fn origin_of(url: &str) -> String {
    Url::parse(url).map_or_else(
        |_| "invalid URL".to_owned(),
        |u| u.origin().ascii_serialization(),
    )
}

/// Resolves names with the system resolver and keeps only public addresses, so the address
/// filter applies to the very addresses the connection will use.
struct PublicOnlyResolver;

impl Resolve for PublicOnlyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let host = name.as_str().to_owned();
            // One answer for "no such name" and "an internal name": the error is shown to the
            // tenant, and must not tell which names exist inside the operator's network.
            let public: Vec<SocketAddr> = match tokio::net::lookup_host((host.as_str(), 0)).await {
                Ok(resolved) => resolved.filter(|a| is_public(a.ip())).collect(),
                Err(_) => Vec::new(),
            };
            if public.is_empty() {
                return Err(NOT_PUBLIC.into());
            }
            Ok(Box::new(public.into_iter()) as Addrs)
        })
    }
}

/// The HTTP client for deliveries.
pub fn build_client(config: &WebhooksConfig) -> Result<reqwest::Client, String> {
    let timeout = Duration::from_secs(config.timeout_secs);
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(timeout.min(Duration::from_secs(10)))
        // A redirect could lead anywhere, and a webhook endpoint has no reason to send one.
        .redirect(reqwest::redirect::Policy::none())
        // A proxy would resolve the name itself and bypass the address filter.
        .no_proxy()
        .user_agent(concat!("msgproxy/", env!("CARGO_PKG_VERSION")));
    if !config.allow_private_addresses {
        builder = builder.dns_resolver(Arc::new(PublicOnlyResolver));
    }
    builder
        .build()
        .map_err(|e| format!("webhook HTTP client: {e}"))
}

/// Delay before the delivery after the `attempt`-th failed one (1-based):
/// `retry_base_secs × 2^(attempt − 1)`, at most `retry_max_secs`.
pub fn retry_delay(config: &WebhooksConfig, attempt: i32) -> time::Duration {
    let exponent = u32::try_from(attempt.saturating_sub(1).clamp(0, 30)).unwrap_or(30);
    let seconds = config.retry_base_secs.saturating_mul(1u64 << exponent);
    secs(seconds.min(config.retry_max_secs))
}

/// The result of one HTTP request to an endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Sent {
    Ok(u16),
    /// Worth trying again: no answer, or an answer that is not `2xx`.
    Failed {
        status: Option<u16>,
        error: String,
    },
    /// Will never work as configured (the URL is not allowed): do not retry.
    Refused(String),
}

fn truncate(s: &str) -> String {
    if s.len() <= ERROR_MAX {
        return s.to_owned();
    }
    let mut end = ERROR_MAX;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// Most bytes of an endpoint's answer kept in the delivery log.
pub const EXCERPT_MAX: usize = 256;

/// The first bytes of an answer's body as text, for the delivery log: at most
/// [`EXCERPT_MAX`] bytes, invalid UTF-8 replaced, NUL removed (PostgreSQL cannot store it).
pub fn excerpt(bytes: &[u8]) -> Option<String> {
    let cut = &bytes[..bytes.len().min(EXCERPT_MAX)];
    let text: String = String::from_utf8_lossy(cut).replace('\0', "");
    (!text.is_empty()).then_some(text)
}

/// Reads at most [`EXCERPT_MAX`] bytes of an answer's body.
async fn read_excerpt(mut response: reqwest::Response) -> Option<String> {
    let mut bytes = Vec::new();
    while bytes.len() < EXCERPT_MAX {
        match response.chunk().await {
            Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
            _ => break,
        }
    }
    excerpt(&bytes)
}

/// One signed request to an endpoint.
struct Post<'a> {
    url: &'a str,
    secret: &'a str,
    event_id: uuid::Uuid,
    kind: &'a str,
    attempt: i32,
    replays: i32,
    payload: &'a serde_json::Value,
}

async fn send(
    state: &AppState,
    event: &ClaimedEvent,
    now: OffsetDateTime,
) -> (Sent, Option<String>) {
    post(
        state,
        &Post {
            url: &event.url,
            secret: &event.secret,
            event_id: event.id,
            kind: &event.kind,
            attempt: event.attempts,
            replays: event.replays,
            payload: &event.payload.0,
        },
        now,
    )
    .await
}

/// Sends one request as every delivery is sent: the same address checks, headers and
/// signature. Returns the result and the first bytes of the answer.
async fn post(state: &AppState, p: &Post<'_>, now: OffsetDateTime) -> (Sent, Option<String>) {
    let config = &state.config.webhooks;
    // The URL was validated when it was stored; the configuration may have become stricter.
    let url = match validate_url(p.url, config) {
        Ok(url) => url,
        Err(reason) => {
            return (
                Sent::Refused(format!("endpoint URL refused: {reason}")),
                None,
            );
        }
    };
    if !config.allow_private_addresses
        && let Some(ip) = literal_address(&url)
        && !is_public(ip)
    {
        return (
            Sent::Refused("endpoint URL refused: not a public address".into()),
            None,
        );
    }
    let body = match serde_json::to_vec(p.payload) {
        Ok(body) => body,
        Err(e) => {
            return (
                Sent::Refused(format!("event cannot be serialised: {e}")),
                None,
            );
        }
    };
    let timestamp = now.unix_timestamp();
    let mut request = state
        .webhook_http
        .post(url)
        .header("Content-Type", "application/json")
        .header("X-Msgproxy-Event-Id", p.event_id.to_string())
        .header("X-Msgproxy-Event-Type", p.kind)
        .header("X-Msgproxy-Delivery-Attempt", p.attempt.to_string())
        .header("X-Msgproxy-Timestamp", timestamp.to_string())
        .header("X-Msgproxy-Signature", sign(p.secret, timestamp, &body));
    if p.replays > 0 {
        request = request.header("X-Msgproxy-Replay", p.replays.to_string());
    }
    match request.body(body).send().await {
        Ok(response) => {
            let status = response.status();
            let excerpt = read_excerpt(response).await;
            let sent = if status.is_success() {
                Sent::Ok(status.as_u16())
            } else {
                Sent::Failed {
                    status: Some(status.as_u16()),
                    error: format!("HTTP {}", status.as_u16()),
                }
            };
            (sent, excerpt)
        }
        Err(e) => {
            // The URL may carry a token in its query string: keep it out of stored errors.
            let e = e.without_url();
            let mut text = e.to_string();
            let mut source = std::error::Error::source(&e);
            while let Some(cause) = source {
                text.push_str(": ");
                text.push_str(&cause.to_string());
                source = cause.source();
            }
            (
                Sent::Failed {
                    status: None,
                    error: truncate(&text),
                },
                None,
            )
        }
    }
}

/// The event type of a test request: never stored, never in [`crate::events::TYPES`].
pub const TEST_EVENT: &str = "webhook.test";

/// What a test request to an endpoint found.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TestResult {
    pub success: bool,
    pub http_status: Option<u16>,
    pub error: Option<String>,
    pub response_excerpt: Option<String>,
    pub duration_ms: u64,
    /// The `X-Msgproxy-Event-Id` it carried.
    pub event_id: uuid::Uuid,
}

/// Sends a `webhook.test` event to an endpoint now, signed with its secret, and waits for the
/// answer. Nothing is stored: it is not an event and is never retried.
pub async fn send_test(state: &AppState, url: &str, secret: &str) -> TestResult {
    let id = uuid::Uuid::new_v4();
    let now = OffsetDateTime::now_utc();
    let payload = serde_json::json!({
        "id": id,
        "type": TEST_EVENT,
        "created_at": now.format(&time::format_description::well_known::Rfc3339).ok(),
        "data": { "test": true },
    });
    let started = std::time::Instant::now();
    let (sent, response_excerpt) = post(
        state,
        &Post {
            url,
            secret,
            event_id: id,
            kind: TEST_EVENT,
            attempt: 1,
            replays: 0,
            payload: &payload,
        },
        now,
    )
    .await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (success, http_status, error) = match sent {
        Sent::Ok(status) => (true, Some(status), None),
        Sent::Failed { status, error } => (false, status, Some(error)),
        Sent::Refused(reason) => (false, None, Some(reason)),
    };
    TestResult {
        success,
        http_status,
        error,
        response_excerpt,
        duration_ms,
        event_id: id,
    }
}

/// Delivers one claimed event and records the result.
async fn deliver(state: &AppState, event: ClaimedEvent) -> anyhow::Result<()> {
    if state.shutdown.is_cancelled() {
        // Not started: hand it back rather than begin a request during shutdown.
        store::release_event(&state.db, &event, OffsetDateTime::now_utc()).await?;
        return Ok(());
    }
    let config = &state.config.webhooks;
    let started_at = OffsetDateTime::now_utc();
    let (sent, response_excerpt) = send(state, &event, started_at).await;
    let finished_at = OffsetDateTime::now_utc();

    let result = match &sent {
        Sent::Ok(_) => "delivered",
        Sent::Failed { .. } => "failed",
        Sent::Refused(_) => "refused",
    };
    state
        .metrics
        .inc(Counter::WebhookDeliveries, &[("result", result)]);
    let (http_status, error, after) = match &sent {
        Sent::Ok(status) => (Some(*status), None, AfterDelivery::Delivered),
        Sent::Failed { status, error } => {
            let after = if event.attempts >= config.max_attempts {
                AfterDelivery::Failed
            } else {
                AfterDelivery::RetryAt(finished_at + retry_delay(config, event.attempts))
            };
            (*status, Some(error.as_str()), after)
        }
        Sent::Refused(reason) => (None, Some(reason.as_str()), AfterDelivery::Failed),
    };
    let applied = store::complete_delivery(
        &state.db,
        &event,
        &DeliveryOutcome {
            started_at,
            finished_at,
            http_status: http_status.map(i32::from),
            error,
            response_excerpt: response_excerpt.as_deref(),
            after,
            pause_base_secs: PAUSE_BASE.as_secs_f64(),
            pause_max_secs: PAUSE_MAX.as_secs_f64(),
        },
    )
    .await?;
    if !applied {
        tracing::debug!(event_id = %event.id, "event changed while it was being delivered");
    }
    tracing::debug!(event_id = %event.id, tenant_id = %event.tenant_id, kind = %event.kind,
        attempt = event.attempts, ?http_status, error, "webhook delivery finished");
    Ok(())
}

/// Claims one batch of due events and delivers it concurrently. Returns how many were claimed.
pub async fn deliver_once(state: &AppState) -> anyhow::Result<usize> {
    let config = &state.config.webhooks;
    let now = OffsetDateTime::now_utc();
    let lease = Duration::from_secs(config.timeout_secs) + LEASE_MARGIN;
    let lease_until = now + time::Duration::try_from(lease).unwrap_or(time::Duration::MAX);
    let batch = store::claim_events(
        &state.db,
        now,
        lease_until,
        config.batch_size,
        PER_TENANT_PER_CLAIM.min(config.batch_size),
    )
    .await?;
    let claimed = batch.len();
    let mut tasks = JoinSet::new();
    for event in batch {
        let state = state.clone();
        tasks.spawn(async move {
            let id = event.id;
            if let Err(e) = deliver(&state, event).await {
                // The lease runs out and the event is delivered again.
                tracing::error!(event_id = %id, error = %format!("{e:#}"), "delivery failed");
            }
        });
    }
    while let Some(joined) = tasks.join_next().await {
        if let Err(e) = joined {
            tracing::error!(error = %e, "webhook delivery task panicked");
        }
    }
    Ok(claimed)
}

/// Runs one delivery worker until cancelled. A batch in progress is finished first.
pub async fn run_worker(state: AppState, cancel: CancellationToken, worker: usize) {
    let idle = Duration::from_millis(state.config.dispatcher.idle_poll_ms);
    tracing::debug!(worker, "webhook worker started");
    while !cancel.is_cancelled() {
        let pause = match deliver_once(&state).await {
            Ok(0) => Some(idle),
            Ok(_) => None,
            Err(e) => {
                tracing::error!(worker, error = %format!("{e:#}"), "claiming events failed");
                Some(idle)
            }
        };
        if let Some(pause) = pause {
            tokio::select! {
                () = cancel.cancelled() => break,
                () = tokio::time::sleep(pause) => {}
            }
        }
    }
    tracing::debug!(worker, "webhook worker stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strict() -> WebhooksConfig {
        WebhooksConfig::default()
    }

    fn open() -> WebhooksConfig {
        WebhooksConfig {
            allow_http: true,
            allow_private_addresses: true,
            ..WebhooksConfig::default()
        }
    }

    #[test]
    fn signature_matches_a_known_vector_and_covers_the_timestamp() {
        // printf '1700000000.{}' | openssl dgst -sha256 -hmac secret
        assert_eq!(
            sign("secret", 1_700_000_000, b"{}"),
            "sha256=b8569b78799ff9e3cbff0fc2d63a33a2b57f3282abd07c37ae5e8e7d79a5f163"
        );
        assert_ne!(
            sign("secret", 1_700_000_000, b"{}"),
            sign("secret", 1_700_000_001, b"{}")
        );
        assert_ne!(
            sign("secret", 1_700_000_000, b"{}"),
            sign("other", 1_700_000_000, b"{}")
        );
        assert_ne!(
            sign("secret", 1_700_000_000, b"{}"),
            sign("secret", 1_700_000_000, b"{ }")
        );
    }

    #[test]
    fn secrets_are_random_and_well_formed() {
        let (a, b) = (generate_secret(), generate_secret());
        assert_ne!(a, b);
        assert!(a.starts_with(SECRET_PREFIX));
        assert_eq!(a.len(), SECRET_PREFIX.len() + 64);
    }

    #[test]
    fn private_and_special_addresses_are_not_public() {
        for ip in [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "127.255.255.254",
            "169.254.169.254", // cloud metadata
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.255.255",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
            "64:ff9b::7f00:1",    // NAT64 of 127.0.0.1
            "64:ff9b::a9fe:a9fe", // NAT64 of 169.254.169.254
            "64:ff9b:1::1",
            "100::1",
            "2001::1",
            "2001:db8::1",
            "2002:7f00:1::1",  // 6to4 of 127.0.0.1
            "2002:c0a8:101::", // 6to4 of 192.168.1.1
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip} must not be public");
        }
    }

    #[test]
    fn ordinary_addresses_are_public() {
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "192.0.1.1",
            "198.17.255.255",
            "198.20.0.1",
            "223.255.255.254",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:808:808::1",
            "2606:4700:4700::1111",
            "2a00:1450:4001::200e",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip} must be public");
        }
    }

    #[test]
    fn urls_are_checked_before_they_are_stored() {
        let ok = validate_url("https://hooks.example.com/msgproxy?x=1", &strict()).unwrap();
        assert_eq!(ok.as_str(), "https://hooks.example.com/msgproxy?x=1");
        assert!(validate_url("https://8.8.8.8:8443/hook", &strict()).is_ok());
        assert!(validate_url("https://[2606:4700:4700::1111]/hook", &strict()).is_ok());

        for bad in [
            "",
            "not a url",
            "/relative",
            "ftp://example.com/x",
            "file:///etc/passwd",
            "http://hooks.example.com/x",    // not https
            "https://user:pw@example.com/x", // credentials
            "https://user@example.com/x",
            "https://example.com/x#frag",
            "https://localhost/x",
            "https://LOCALHOST./x",
            "https://app.localhost/x",
            "https://intranet/x", // single-label name
            "https://127.0.0.1/x",
            "https://2130706433/x", // 127.0.0.1 as one number
            "https://0x7f.0.0.1/x", // 127.0.0.1 in hex
            "https://0177.0.0.1/x", // 127.0.0.1 in octal
            "https://10.1.2.3/x",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/x",
            "https://[::ffff:10.0.0.1]/x",
            "https://[fd00::1]/x",
        ] {
            assert!(
                validate_url(bad, &strict()).is_err(),
                "{bad:?} must be refused"
            );
        }
        let long = format!("https://example.com/{}", "a".repeat(URL_MAX_LEN));
        assert!(validate_url(&long, &strict()).is_err());
    }

    #[test]
    fn private_targets_and_http_need_their_switches() {
        for url in ["http://127.0.0.1:8080/hook", "http://intranet/hook"] {
            assert!(validate_url(url, &open()).is_ok(), "{url}");
        }
        // Each switch does only its own job.
        let http_only = WebhooksConfig {
            allow_http: true,
            ..WebhooksConfig::default()
        };
        assert!(validate_url("http://hooks.example.com/x", &http_only).is_ok());
        assert!(validate_url("http://127.0.0.1/x", &http_only).is_err());
        let private_only = WebhooksConfig {
            allow_private_addresses: true,
            ..WebhooksConfig::default()
        };
        assert!(validate_url("https://10.0.0.5/x", &private_only).is_ok());
        assert!(validate_url("http://10.0.0.5/x", &private_only).is_err());
        // Credentials and other schemes are never accepted.
        assert!(validate_url("http://u:p@127.0.0.1/x", &open()).is_err());
        assert!(validate_url("gopher://127.0.0.1/x", &open()).is_err());
    }

    #[tokio::test]
    async fn the_resolver_drops_names_that_resolve_to_private_addresses() {
        use std::str::FromStr;
        let resolver = PublicOnlyResolver;
        let refused = |name: &'static str| {
            let resolving = resolver.resolve(Name::from_str(name).unwrap());
            async move {
                match resolving.await {
                    Ok(_) => panic!("{name} must not resolve to anything usable"),
                    Err(e) => e.to_string(),
                }
            }
        };
        let internal = refused("localhost").await;
        assert_eq!(internal, NOT_PUBLIC);
        // A name that does not exist gets the very same answer, so the error cannot be used to
        // find out which names exist inside the network.
        let missing = refused("no-such-host.invalid").await;
        assert_eq!(missing, internal);
    }

    #[test]
    fn an_endpoints_origin_leaves_out_path_and_query() {
        assert_eq!(
            origin_of("https://hooks.example.com:8443/t/SECRET?token=abc"),
            "https://hooks.example.com:8443"
        );
        assert_eq!(
            origin_of("https://hooks.example.com/x"),
            "https://hooks.example.com"
        );
        assert_eq!(origin_of("not a url"), "invalid URL");
    }

    #[test]
    fn retry_delay_doubles_and_caps() {
        let c = WebhooksConfig::default(); // 30 s, at most 3600 s
        assert_eq!(retry_delay(&c, 1), time::Duration::seconds(30));
        assert_eq!(retry_delay(&c, 2), time::Duration::seconds(60));
        assert_eq!(retry_delay(&c, 7), time::Duration::seconds(1920));
        assert_eq!(retry_delay(&c, 8), time::Duration::seconds(3600));
        assert_eq!(retry_delay(&c, 1_000), time::Duration::seconds(3600));
        assert_eq!(retry_delay(&c, 0), time::Duration::seconds(30));
    }

    #[test]
    fn long_errors_are_cut_on_a_character_boundary() {
        let cut = truncate(&"é".repeat(400));
        assert!(cut.len() <= ERROR_MAX + '…'.len_utf8());
        assert!(cut.ends_with('…'));
        assert_eq!(truncate("short"), "short");
    }
}
