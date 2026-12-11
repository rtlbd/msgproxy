//! Client API keys: `mpk_` + 64 hex characters (32 random bytes). Only the SHA-256 is stored.

use std::net::{IpAddr, SocketAddr};
use std::time::Instant;

use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::accounts::Role;
use crate::audit::Actor;
use crate::error::ApiError;
use crate::metrics::Counter;
use crate::ratelimit::{Decision, Rate};
use crate::state::AppState;
use crate::store::{self, PlanRow};

pub const KEY_PREFIX: &str = "mpk_";
const RANDOM_BYTES: usize = 32;
/// Characters of the key kept as its display prefix (`mpk_` + 8 hex).
const DISPLAY_PREFIX_LEN: usize = KEY_PREFIX.len() + 8;

/// A newly generated key. `secret` is shown once and never stored.
pub struct NewKey {
    pub secret: String,
    pub prefix: String,
    pub hash: Vec<u8>,
}

pub fn generate() -> NewKey {
    let mut bytes = [0u8; RANDOM_BYTES];
    rand::fill(&mut bytes[..]);
    let secret = format!("{KEY_PREFIX}{}", hex::encode(bytes));
    NewKey {
        prefix: secret[..DISPLAY_PREFIX_LEN].to_owned(),
        hash: hash(&secret),
        secret,
    }
}

pub fn hash(secret: &str) -> Vec<u8> {
    Sha256::digest(secret.as_bytes()).to_vec()
}

/// Whether `s` has the shape of a key, checked before any database lookup.
fn well_formed(s: &str) -> bool {
    s.len() == KEY_PREFIX.len() + RANDOM_BYTES * 2
        && s.starts_with(KEY_PREFIX)
        && s[KEY_PREFIX.len()..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The tenant behind a valid `Authorization: Bearer mpk_…` header, with its plan. Put into the
/// request by [`authenticate`]; handlers take it as an argument.
#[derive(Debug, Clone)]
pub struct Tenant {
    pub tenant_id: Uuid,
    pub api_key_id: Uuid,
    pub key_prefix: String,
    pub plan: PlanRow,
}

impl Tenant {
    /// The key as the actor of an audit record.
    pub fn actor(&self) -> Actor {
        Actor::ApiKey {
            id: self.api_key_id,
            prefix: self.key_prefix.clone(),
        }
    }

    /// The plan's rate limit, when it has one.
    pub fn rate(&self) -> Option<Rate> {
        plan_rate(&self.plan)
    }

    /// The key as the caller of the logic `/v1` shares with the dashboard.
    pub fn caller(&self) -> Caller {
        Caller {
            tenant_id: self.tenant_id,
            plan: self.plan.clone(),
            actor: self.actor(),
            api_key_id: Some(self.api_key_id),
            member: None,
        }
    }
}

/// A plan's rate limit, when it has one.
pub fn plan_rate(plan: &PlanRow) -> Option<Rate> {
    match (plan.requests_per_minute, plan.burst) {
        (Some(per_minute), Some(burst)) => Some(Rate {
            per_minute: u32::try_from(per_minute).unwrap_or(1),
            burst: u32::try_from(burst).unwrap_or(1),
        }),
        _ => None,
    }
}

/// Who acts on a tenant, whether through an API key (`/v1`) or as a person in the dashboard
/// (`/app/v1`). The logic both share takes this, so that a rule holds whichever door a request
/// came in by; only authentication differs.
#[derive(Debug, Clone)]
pub struct Caller {
    /// Always the tenant of the key, or of the membership that was checked: never one named
    /// in a request.
    pub tenant_id: Uuid,
    pub plan: PlanRow,
    /// Who the audit log names.
    pub actor: Actor,
    /// The key, for a client: messages record which key queued them.
    pub api_key_id: Option<Uuid>,
    /// For a person: their user id and the role the action needs. Checked again, with the
    /// membership locked, inside the transaction that makes a change ([`Caller::recheck`]).
    pub member: Option<(Uuid, Role)>,
}

impl Caller {
    /// For a person: their membership, locked for the transaction, still has the role the
    /// action needs. A change by somebody whose role is taken away at the same moment waits for
    /// that, and is then refused. For an API key there is no role to check. Either way a
    /// workspace being deleted changes nothing ([`refuse_deleting`]).
    pub async fn recheck(&self, conn: &mut sqlx::PgConnection) -> Result<(), ApiError> {
        let Some((user_id, min)) = self.member else {
            return refuse_deleting(&mut *conn, self.tenant_id).await;
        };
        let role = store::lock_member_role(&mut *conn, self.tenant_id, user_id)
            .await?
            .and_then(|r| Role::parse(&r))
            .ok_or(ApiError::NotFound("no such workspace"))?;
        if role < min {
            return Err(ApiError::Forbidden {
                code: "role",
                message: format!("this needs the role {} or higher", min.as_str()),
            });
        }
        refuse_deleting(&mut *conn, self.tenant_id).await
    }
}

/// A workspace being deleted changes nothing in the App until the deletion is cancelled
/// (reading, exporting and cancelling still work).
pub async fn refuse_deleting(
    conn: &mut sqlx::PgConnection,
    tenant_id: Uuid,
) -> Result<(), ApiError> {
    if store::tenant_status(&mut *conn, tenant_id).await? == "deleting" {
        return Err(ApiError::conflict(
            "workspace_deleting",
            "the workspace is being deleted: cancel the deletion to change it",
        ));
    }
    Ok(())
}

impl<S: Send + Sync> FromRequestParts<S> for Tenant {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, ApiError> {
        // Absent only on a route mounted outside `authenticate`: refuse rather than serve it.
        parts
            .extensions
            .get::<Tenant>()
            .cloned()
            .ok_or(ApiError::Unauthorized)
    }
}

/// The key in an `Authorization: Bearer …` header, if it has the shape of one.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let header = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = header.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && well_formed(token)).then_some(token)
}

const RATE_LIMIT: HeaderName = HeaderName::from_static("x-ratelimit-limit");
const RATE_REMAINING: HeaderName = HeaderName::from_static("x-ratelimit-remaining");
const RATE_RESET: HeaderName = HeaderName::from_static("x-ratelimit-reset");

/// Middleware of every tenant route: finds the tenant of the API key, then applies its plan's
/// rate limit. A request over the limit is refused here, before it costs anything else.
pub async fn authenticate(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(token) = bearer(request.headers()) else {
        return ApiError::Unauthorized.into_response();
    };
    let row = match store::authenticate(&state.db, &hash(token)).await {
        Ok(Some(row)) => row,
        Ok(None) => return ApiError::Unauthorized.into_response(),
        Err(e) => return ApiError::from(e).into_response(),
    };
    note_key_used(&state, row.api_key_id, row.last_used_at);
    let tenant = Tenant {
        tenant_id: row.tenant_id,
        api_key_id: row.api_key_id,
        key_prefix: row.key_prefix,
        plan: PlanRow {
            name: row.plan,
            requests_per_minute: row.requests_per_minute,
            burst: row.burst,
            messages_per_day: row.messages_per_day,
            messages_per_month: row.messages_per_month,
            max_queued: row.max_queued,
            max_sessions: row.max_sessions,
        },
    };

    let Some(rate) = tenant.rate() else {
        request.extensions_mut().insert(tenant);
        return next.run(request).await;
    };
    let (remaining, reset, refused) =
        match state.limiter.check(tenant.tenant_id, rate, Instant::now()) {
            Decision::Allowed { remaining, full_in } => (remaining, ceil_secs(full_in), None),
            Decision::Limited { retry_after } => {
                let seconds = ceil_secs(retry_after).max(1);
                (0, seconds, Some(seconds))
            }
        };
    let mut response = match refused {
        Some(retry_after) => {
            tracing::debug!(tenant_id = %tenant.tenant_id, "rate limited");
            state
                .metrics
                .inc(Counter::ApiRefusals, &[("reason", "rate_limited")]);
            ApiError::RateLimited {
                per_minute: rate.per_minute,
                retry_after,
            }
            .into_response()
        }
        None => {
            request.extensions_mut().insert(tenant);
            next.run(request).await
        }
    };
    let headers = response.headers_mut();
    headers.insert(RATE_LIMIT, HeaderValue::from(rate.per_minute));
    headers.insert(RATE_REMAINING, HeaderValue::from(remaining));
    headers.insert(RATE_RESET, HeaderValue::from(reset));
    response
}

/// How often a key's `last_used_at` is written, at most.
pub const KEY_USE_EVERY: time::Duration = time::Duration::minutes(1);

/// Notes that a key was used, at most once a minute per key, in a task of its own: the request
/// never waits for it, and a failure only leaves the time a little older.
fn note_key_used(state: &AppState, id: Uuid, last: Option<time::OffsetDateTime>) {
    let now = time::OffsetDateTime::now_utc();
    if last.is_some_and(|at| now - at < KEY_USE_EVERY) {
        return;
    }
    let db = state.db.clone();
    tokio::spawn(async move {
        if let Err(e) = store::touch_api_key(&db, id, now, KEY_USE_EVERY).await {
            tracing::debug!(error = %e, "noting an API key's last use failed");
        }
    });
}

fn ceil_secs(d: std::time::Duration) -> u64 {
    d.as_secs() + u64::from(d.subsec_nanos() > 0)
}

// ---- request context ----------------------------------------------------------------------------

/// What every request carries for the audit log and for tracing.
#[derive(Debug, Clone)]
pub struct RequestContext {
    /// The client's `X-Request-Id` when it sent a usable one, else generated. Echoed back.
    pub request_id: String,
    /// The client's address ([`client_ip`]).
    pub ip: Option<IpAddr>,
}

impl RequestContext {
    pub fn ip_text(&self) -> Option<String> {
        self.ip.map(|ip| ip.to_string())
    }
}

impl<S: Send + Sync> FromRequestParts<S> for RequestContext {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(parts
            .extensions
            .get::<RequestContext>()
            .cloned()
            .unwrap_or_else(|| RequestContext {
                request_id: Uuid::new_v4().to_string(),
                ip: None,
            }))
    }
}

const REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");
const FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");

/// A request id a client may choose: 1–64 characters of `[A-Za-z0-9._-]`.
fn usable_request_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The client's address. With `hops` trusted reverse proxies in front, each appending the
/// address it received the request from to `X-Forwarded-For`, the client is the `hops`-th
/// entry from the right; anything further left was written by the client itself and is not
/// believed. Falls back to the connection's address.
pub fn client_ip(headers: &HeaderMap, peer: Option<IpAddr>, hops: usize) -> Option<IpAddr> {
    if hops == 0 {
        return peer;
    }
    let entries: Vec<&str> = headers
        .get_all(FORWARDED_FOR)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .collect();
    entries
        .len()
        .checked_sub(hops)
        .and_then(|i| entries[i].parse::<IpAddr>().ok())
        .or(peer)
}

/// Outermost middleware: gives every request an id and its client address, and returns the id
/// in `X-Request-Id`.
pub async fn request_context(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let request_id = request
        .headers()
        .get(REQUEST_ID)
        .and_then(|v| v.to_str().ok())
        .filter(|v| usable_request_id(v))
        .map_or_else(|| Uuid::new_v4().to_string(), str::to_owned);
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    let ip = client_ip(request.headers(), peer, state.config.trusted_proxy_hops);
    request.extensions_mut().insert(RequestContext {
        request_id: request_id.clone(),
        ip,
    });
    let mut response = next.run(request).await;
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response.headers_mut().insert(REQUEST_ID, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_keys_are_well_formed_and_unique() {
        let a = generate();
        let b = generate();
        assert!(well_formed(&a.secret), "{}", a.secret);
        assert_ne!(a.secret, b.secret);
        assert_eq!(a.prefix.len(), 12);
        assert!(a.secret.starts_with(&a.prefix));
        assert_eq!(a.hash, hash(&a.secret));
        assert_eq!(a.hash.len(), 32);
    }

    #[test]
    fn malformed_keys_are_refused_before_lookup() {
        let good = generate().secret;
        assert!(!well_formed(""));
        assert!(!well_formed(&good[..good.len() - 1]));
        assert!(!well_formed(&good.replace("mpk_", "xyz_")));
        assert!(!well_formed(&good.to_uppercase()));
        assert!(!well_formed(&format!("{good}0")));
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn bearer_accepts_only_a_well_formed_key() {
        let key = generate().secret;
        let h = |v: &str| headers(&[("authorization", v)]);
        assert_eq!(bearer(&h(&format!("Bearer {key}"))), Some(key.as_str()));
        assert_eq!(bearer(&h(&format!("bearer  {key} "))), Some(key.as_str()));
        assert_eq!(bearer(&h(&format!("Basic {key}"))), None);
        assert_eq!(bearer(&h(&key)), None);
        assert_eq!(bearer(&h("Bearer nope")), None);
        assert_eq!(bearer(&HeaderMap::new()), None);
    }

    #[test]
    fn client_ip_counts_trusted_hops_from_the_right() {
        let peer: Option<IpAddr> = Some("10.0.0.2".parse().unwrap());
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        let forged = headers(&[("x-forwarded-for", "6.6.6.6, 203.0.113.9")]);

        // No trusted proxy: the header is ignored entirely.
        assert_eq!(client_ip(&forged, peer, 0), peer);
        // One proxy: the last entry is what the proxy saw; the client's own entry is ignored.
        assert_eq!(client_ip(&forged, peer, 1), ip("203.0.113.9"));
        assert_eq!(client_ip(&forged, peer, 2), ip("6.6.6.6"));
        // Fewer entries than hops, no header, or rubbish: the connection's address.
        assert_eq!(client_ip(&forged, peer, 3), peer);
        assert_eq!(client_ip(&HeaderMap::new(), peer, 1), peer);
        assert_eq!(
            client_ip(&headers(&[("x-forwarded-for", "unknown")]), peer, 1),
            peer
        );
        // Several header lines are one list, in order.
        let split = headers(&[
            ("x-forwarded-for", "6.6.6.6"),
            ("x-forwarded-for", "2001:db8::7"),
        ]);
        assert_eq!(client_ip(&split, peer, 1), ip("2001:db8::7"));
        assert_eq!(client_ip(&split, None, 3), None);
    }

    #[test]
    fn request_ids_from_clients_are_restricted() {
        assert!(usable_request_id("req-42_a.b"));
        assert!(usable_request_id(&"a".repeat(64)));
        assert!(!usable_request_id(""));
        assert!(!usable_request_id(&"a".repeat(65)));
        assert!(!usable_request_id("has space"));
        assert!(!usable_request_id("new\nline"));
        assert!(!usable_request_id("ünï"));
    }

    #[test]
    fn whole_seconds_are_rounded_up() {
        use std::time::Duration;
        assert_eq!(ceil_secs(Duration::ZERO), 0);
        assert_eq!(ceil_secs(Duration::from_millis(1)), 1);
        assert_eq!(ceil_secs(Duration::from_secs(2)), 2);
        assert_eq!(ceil_secs(Duration::from_millis(2001)), 3);
    }
}
