//! Accounts of the dashboard: passwords, login cookies, CSRF and roles. The routes are in
//! `src/app_api.rs`; the reference is `docs/app-api.md`.
//!
//! A login is a random token in an `HttpOnly` cookie; only its SHA-256 is stored. Every request
//! that changes something must also carry the login's CSRF token in `X-CSRF-Token`, and a
//! browser request from another origin than `app.url` is refused.

use std::net::IpAddr;
use std::sync::LazyLock;
use std::time::Instant;

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::extract::{FromRequestParts, Request, State};
use axum::http::header::{COOKIE, ORIGIN, USER_AGENT};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::audit::Actor;
use crate::auth::RequestContext;
use crate::error::ApiError;
use crate::ratelimit::{Decision, Rate};
use crate::state::AppState;
use crate::store;

/// The login cookie.
pub const COOKIE_NAME: &str = "mp_session";
/// The path the cookie is sent to: the accounts API only.
pub const COOKIE_PATH: &str = "/app";
/// The path of the Console's login cookie: the Console's API only. The same name on another
/// path: a browser sends each login to its own API and never the other.
pub const CONSOLE_COOKIE_PATH: &str = "/console";
pub const CSRF_HEADER: HeaderName = HeaderName::from_static("x-csrf-token");

pub const SESSION_TOKEN_PREFIX: &str = "mps_";
pub const EMAIL_TOKEN_PREFIX: &str = "mpt_";
pub const INVITATION_TOKEN_PREFIX: &str = "mpi_";
/// A login waiting for its second factor.
pub const CHALLENGE_TOKEN_PREFIX: &str = "mpc_";
const TOKEN_BYTES: usize = 32;

pub const MIN_PASSWORD_CHARS: usize = 10;
pub const MAX_PASSWORD_CHARS: usize = 128;
pub const MAX_NAME_CHARS: usize = 100;
const MAX_EMAIL_LEN: usize = 254;

/// How often `last_seen_at` of a login is written, at most.
const TOUCH_EVERY: time::Duration = time::Duration::minutes(1);

// ---- tokens -----------------------------------------------------------------------------------

/// A new random token with its prefix, and its SHA-256 (what is stored).
pub fn new_token(prefix: &str) -> (String, Vec<u8>) {
    let mut bytes = [0u8; TOKEN_BYTES];
    rand::fill(&mut bytes[..]);
    let token = format!("{prefix}{}", hex::encode(bytes));
    let hash = hash_token(&token);
    (token, hash)
}

pub fn hash_token(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// Whether `s` has the shape of a token with this prefix, checked before any lookup.
pub fn well_formed_token(s: &str, prefix: &str) -> bool {
    s.len() == prefix.len() + TOKEN_BYTES * 2
        && s.starts_with(prefix)
        && s[prefix.len()..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// ---- passwords --------------------------------------------------------------------------------

/// Argon2id with the parameters OWASP recommends (19 MiB, 2 passes, 1 lane), in PHC format.
pub async fn hash_password(password: String) -> anyhow::Result<String> {
    tokio::task::spawn_blocking(move || {
        Argon2::default()
            .hash_password(password.as_bytes())
            .map(|h| h.to_string())
            .map_err(|e| anyhow::anyhow!("hashing a password: {e}"))
    })
    .await?
}

/// Whether `password` matches `hash`. A hash that does not parse matches nothing.
pub async fn verify_password(hash: String, password: String) -> bool {
    tokio::task::spawn_blocking(move || {
        PasswordHash::new(&hash).is_ok_and(|parsed| {
            Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
        })
    })
    .await
    .unwrap_or(false)
}

/// A hash no password is checked against successfully in practice. A login for an address
/// without an account is checked against it, so that it takes as long as one with an account.
static DUMMY_HASH: LazyLock<String> = LazyLock::new(|| {
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes[..]);
    Argon2::default()
        .hash_password(hex::encode(bytes).as_bytes())
        .map(|h| h.to_string())
        .unwrap_or_default()
});

/// Spends the time of one password check, for an address without an account.
pub async fn verify_nothing(password: String) {
    let _ = verify_password(DUMMY_HASH.clone(), password).await;
}

// ---- validation -------------------------------------------------------------------------------

/// An e-mail address, trimmed and in lower case, if it looks like one. Deliberately loose:
/// whether it receives mail is proven by the verification e-mail, not by its shape.
pub fn normalize_email(raw: &str) -> Option<String> {
    let email = raw.trim().to_lowercase();
    let (local, domain) = email.rsplit_once('@')?;
    let ok = email.len() <= MAX_EMAIL_LEN
        && !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !email.contains("..")
        && email
            .chars()
            .all(|c| !c.is_whitespace() && !c.is_control() && !matches!(c, '<' | '>' | ',' | ';'))
        && email.parse::<lettre::Address>().is_ok();
    ok.then_some(email)
}

pub fn check_password(password: &str, email: &str) -> Result<(), ApiError> {
    let chars = password.chars().count();
    if !(MIN_PASSWORD_CHARS..=MAX_PASSWORD_CHARS).contains(&chars) {
        return Err(ApiError::invalid(
            "weak_password",
            format!(
                "the password must be {MIN_PASSWORD_CHARS} to {MAX_PASSWORD_CHARS} characters long"
            ),
        ));
    }
    if password.trim().to_lowercase() == email
        || email
            .split_once('@')
            .is_some_and(|(local, _)| password.to_lowercase() == local)
    {
        return Err(ApiError::invalid(
            "weak_password",
            "the password must not be the e-mail address",
        ));
    }
    Ok(())
}

/// A person's or a workspace's display name: trimmed, without control characters.
pub fn clean_name(raw: &str, field: &str) -> Result<String, ApiError> {
    let name = raw.trim();
    if name.chars().count() > MAX_NAME_CHARS || name.chars().any(char::is_control) {
        return Err(ApiError::invalid(
            "invalid_name",
            format!(
                "{field} must be at most {MAX_NAME_CHARS} characters, without control characters"
            ),
        ));
    }
    Ok(name.to_owned())
}

// ---- roles ------------------------------------------------------------------------------------

/// A member's role in a workspace. Each can do what the ones below it can.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Viewer,
    Developer,
    Admin,
    Owner,
}

impl Role {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "owner" => Some(Role::Owner),
            "admin" => Some(Role::Admin),
            "developer" => Some(Role::Developer),
            "viewer" => Some(Role::Viewer),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Owner => "owner",
            Role::Admin => "admin",
            Role::Developer => "developer",
            Role::Viewer => "viewer",
        }
    }
}

// ---- cookies ----------------------------------------------------------------------------------

/// The `Set-Cookie` of a new login.
pub fn session_cookie(token: &str, max_age_secs: i64, secure: bool) -> HeaderValue {
    session_cookie_at(COOKIE_PATH, token, max_age_secs, secure)
}

/// The `Set-Cookie` of a new login for the API under `path`.
pub fn session_cookie_at(path: &str, token: &str, max_age_secs: i64, secure: bool) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{COOKIE_NAME}={token}; Path={path}; Max-Age={max_age_secs}; HttpOnly; \
         SameSite=Lax{secure}"
    ))
    .expect("a cookie of token characters is a valid header value")
}

/// The `Set-Cookie` that removes the login cookie.
pub fn clear_cookie(secure: bool) -> HeaderValue {
    clear_cookie_at(COOKIE_PATH, secure)
}

/// The `Set-Cookie` that removes the login cookie of the API under `path`.
pub fn clear_cookie_at(path: &str, secure: bool) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{COOKIE_NAME}=; Path={path}; Max-Age=0; HttpOnly; SameSite=Lax{secure}"
    ))
    .expect("a constant cookie is a valid header value")
}

/// The login token in the request's cookies, if one has its shape.
fn session_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == COOKIE_NAME)
        .map(|(_, value)| value.trim())
        .filter(|value| well_formed_token(value, SESSION_TOKEN_PREFIX))
}

pub fn user_agent(headers: &HeaderMap) -> Option<String> {
    headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|ua| ua.chars().take(512).collect())
}

fn is_safe(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

// ---- middleware -------------------------------------------------------------------------------

/// The person behind a valid login cookie. Put into the request by [`authenticate`].
#[derive(Debug, Clone)]
pub struct User {
    pub id: Uuid,
    pub email: String,
    pub name: String,
    pub email_verified: bool,
    pub two_factor_enabled: bool,
    pub session_id: Uuid,
    pub csrf_token: String,
    /// A Console login: an operator, who sees a workspace only read-only ("view as tenant")
    /// and acts as an operator in the audit log.
    pub console: bool,
}

impl User {
    pub fn actor(&self) -> Actor {
        if self.console {
            Actor::Console {
                id: self.id,
                email: self.email.clone(),
            }
        } else {
            Actor::User {
                id: self.id,
                email: self.email.clone(),
            }
        }
    }

    /// Refuses what needs a verified address: owning a workspace, joining one.
    pub fn require_verified(&self) -> Result<(), ApiError> {
        if self.email_verified {
            Ok(())
        } else {
            Err(ApiError::Forbidden {
                code: "email_not_verified",
                message: "verify your e-mail address first: follow the link we sent you".into(),
            })
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for User {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, ApiError> {
        parts
            .extensions
            .get::<User>()
            .cloned()
            .ok_or(ApiError::NotLoggedIn)
    }
}

/// The origin a browser request to `path` must come from: the Console's for `/console`,
/// else the App's.
pub fn expected_origin<'a>(state: &'a AppState, path: &str) -> Option<&'a str> {
    if path.starts_with("/console/") {
        state.config.console.origin(&state.config.app)
    } else {
        state.config.app.url.as_deref()
    }
}

/// Middleware of every `/app` and `/console` route: a request that changes something and
/// comes from a browser on another origin than `app.url` (`console.url` for the Console) is
/// refused. (A browser always sends `Origin` with such a request; a client that is not a
/// browser sends none and is not subject to CSRF.)
pub async fn same_origin(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if !is_safe(request.method())
        && let Some(origin) = request.headers().get(ORIGIN)
        && expected_origin(&state, request.uri().path()).map(str::as_bytes)
            != Some(origin.as_bytes())
    {
        return ApiError::Forbidden {
            code: "cross_origin",
            message: "this request must come from the dashboard".into(),
        }
        .into_response();
    }
    next.run(request).await
}

/// Middleware of the `/app` routes that need a login: finds the login of the cookie, checks
/// `X-CSRF-Token` on requests that change something, and notes when the login was last used.
pub async fn authenticate(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let Some(token) = session_token(request.headers()) else {
        return ApiError::NotLoggedIn.into_response();
    };
    let now = OffsetDateTime::now_utc();
    let row =
        match store::authenticate_user_session(&state.db, &hash_token(token), now, false).await {
            Ok(Some(row)) => row,
            Ok(None) => return ApiError::NotLoggedIn.into_response(),
            Err(e) => return ApiError::from(e).into_response(),
        };
    admit(&state, request, next, row, false, now).await
}

/// What the Console answers anyone who is not a logged-in operator: nothing is there.
pub fn console_hidden() -> Response {
    ApiError::NotFound("no such route").into_response()
}

/// Middleware of the `/console` routes that need a login: a Console login of a user who is
/// still an operator, with two-factor login still on. Anybody else is told there is nothing
/// here (`404`), so the Console does not reveal itself; an operator whose two-factor login was
/// turned off is told to turn it on.
pub async fn authenticate_console(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let Some(token) = session_token(request.headers()) else {
        return console_hidden();
    };
    let now = OffsetDateTime::now_utc();
    let row = match store::authenticate_user_session(&state.db, &hash_token(token), now, true).await
    {
        Ok(Some(row)) => row,
        Ok(None) => return console_hidden(),
        Err(e) => return ApiError::from(e).into_response(),
    };
    if row.operator_since.is_none() {
        return console_hidden();
    }
    if row.totp_enabled_at.is_none() {
        return two_factor_required().into_response();
    }
    admit(&state, request, next, row, true, now).await
}

/// The refusal of an operator without two-factor login.
pub fn two_factor_required() -> ApiError {
    ApiError::Forbidden {
        code: "two_factor_required",
        message: "operators must have two-factor login on to use the Console: turn it on in \
                  the App (Account, Two-factor login), then log in to the Console again"
            .into(),
    }
}

/// The rest of [`authenticate`] and [`authenticate_console`] for a login that was found.
async fn admit(
    state: &AppState,
    mut request: Request,
    next: Next,
    row: store::SessionAuthRow,
    console: bool,
    now: OffsetDateTime,
) -> Response {
    if !is_safe(request.method()) {
        let given = request
            .headers()
            .get(CSRF_HEADER)
            .map(HeaderValue::as_bytes)
            .unwrap_or_default();
        if !bool::from(given.ct_eq(row.csrf_token.as_bytes())) {
            return ApiError::Forbidden {
                code: "csrf",
                message: format!(
                    "missing or wrong X-CSRF-Token: send the csrf_token of GET /{}/v1/me",
                    if console { "console" } else { "app" }
                ),
            }
            .into_response();
        }
    }
    if now - row.last_seen_at >= TOUCH_EVERY
        && let Err(e) = store::touch_user_session(&state.db, row.session_id, now).await
    {
        tracing::warn!(error = %e, "noting a login's last use failed");
    }
    request.extensions_mut().insert(User {
        id: row.user_id,
        email: row.email,
        name: row.name,
        email_verified: row.email_verified_at.is_some(),
        two_factor_enabled: row.totp_enabled_at.is_some(),
        session_id: row.session_id,
        csrf_token: row.csrf_token,
        console,
    });
    next.run(request).await
}

/// Middleware of the routes that take a password or send an e-mail: `app.attempts_per_minute`
/// per client address, in this process. They are what a guesser or a spammer would call.
pub async fn limit_by_address(
    State(state): State<AppState>,
    context: RequestContext,
    request: Request,
    next: Next,
) -> Response {
    let key = address_key(context.ip);
    let per_minute = state.config.app.attempts_per_minute;
    let rate = Rate {
        per_minute,
        burst: (per_minute / 2).max(1),
    };
    match state.address_limiter.check(key, rate, Instant::now()) {
        Decision::Allowed { .. } => next.run(request).await,
        Decision::Limited { retry_after } => ApiError::TooManyAttempts {
            retry_after: retry_after.as_secs().max(1),
        }
        .into_response(),
    }
}

/// A client address as a key of the rate limiter. Clients without a known address share one.
fn address_key(ip: Option<IpAddr>) -> Uuid {
    let text = ip.map(|ip| ip.to_string()).unwrap_or_default();
    let digest = Sha256::digest(text.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    Uuid::from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_well_formed_unique_and_hashed() {
        let (a, ha) = new_token(SESSION_TOKEN_PREFIX);
        let (b, _) = new_token(SESSION_TOKEN_PREFIX);
        assert_ne!(a, b);
        assert!(well_formed_token(&a, SESSION_TOKEN_PREFIX));
        assert!(!well_formed_token(&a, EMAIL_TOKEN_PREFIX));
        assert!(!well_formed_token(&a[..a.len() - 1], SESSION_TOKEN_PREFIX));
        assert!(!well_formed_token(&a.to_uppercase(), SESSION_TOKEN_PREFIX));
        assert_eq!(ha, hash_token(&a));
    }

    #[test]
    fn emails_are_normalized_and_rubbish_refused() {
        assert_eq!(
            normalize_email("  Ana@Example.COM "),
            Some("ana@example.com".to_owned())
        );
        for bad in [
            "",
            "ana",
            "ana@",
            "@example.com",
            "ana@example",
            "ana@.example.com",
            "ana@example.com.",
            "a b@example.com",
            "ana..b@example.com",
            "<ana@example.com>",
            "ana@example.com, eve@example.com",
        ] {
            assert_eq!(normalize_email(bad), None, "{bad:?}");
        }
        let long = format!("{}@example.com", "a".repeat(250));
        assert_eq!(normalize_email(&long), None);
    }

    #[test]
    fn passwords_need_a_length_and_must_not_be_the_address() {
        let email = "ana@example.com";
        assert!(check_password("correct horse battery", email).is_ok());
        assert!(check_password("short", email).is_err());
        assert!(check_password(&"x".repeat(129), email).is_err());
        assert!(check_password("ana@example.com", email).is_err());
        assert!(check_password("ANA@EXAMPLE.COM", "ana@example.com").is_err());
        // The local part alone, when it is long enough to pass the length rule.
        assert!(check_password("anastasia1", "anastasia1@example.com").is_err());
    }

    #[test]
    fn roles_are_ordered() {
        assert!(Role::Owner > Role::Admin);
        assert!(Role::Admin > Role::Developer);
        assert!(Role::Developer > Role::Viewer);
        for role in [Role::Owner, Role::Admin, Role::Developer, Role::Viewer] {
            assert_eq!(Role::parse(role.as_str()), Some(role));
        }
        assert_eq!(Role::parse("root"), None);
    }

    #[test]
    fn the_cookie_is_read_among_others() {
        let (token, _) = new_token(SESSION_TOKEN_PREFIX);
        let mut headers = HeaderMap::new();
        headers.insert(
            COOKIE,
            HeaderValue::from_str(&format!("theme=dark; {COOKIE_NAME}={token}; x=1")).unwrap(),
        );
        assert_eq!(session_token(&headers), Some(token.as_str()));
        headers.insert(COOKIE, HeaderValue::from_static("mp_session=nope"));
        assert_eq!(session_token(&headers), None);
    }

    #[test]
    fn cookies_are_http_only_and_secure_when_asked() {
        let set = session_cookie("mps_x", 60, true);
        let set = set.to_str().unwrap();
        assert!(set.contains("HttpOnly") && set.contains("Secure") && set.contains("Path=/app"));
        assert!(set.contains("SameSite=Lax"));
        assert!(!clear_cookie(false).to_str().unwrap().contains("Secure"));
    }

    #[tokio::test]
    async fn a_password_matches_only_its_hash() {
        let hash = hash_password("correct horse battery".into()).await.unwrap();
        assert!(hash.starts_with("$argon2id$"));
        assert!(verify_password(hash.clone(), "correct horse battery".into()).await);
        assert!(!verify_password(hash, "wrong horse battery".into()).await);
        assert!(!verify_password("not a hash".into(), "x".into()).await);
    }
}
