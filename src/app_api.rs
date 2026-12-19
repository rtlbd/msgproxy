//! The dashboard's accounts API, `/app/v1`: sign-up, login, workspaces, members and
//! invitations. Reference: `docs/app-api.md`. The building blocks are in `src/accounts.rs`.
//!
//! These routes exist only with `app.enabled`. Customers' programs keep using `/v1` with API
//! keys; `/app/v1` is for people in a browser, authenticated by a login cookie.

use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router, middleware};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgConnection;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::accounts::{
    self, CHALLENGE_TOKEN_PREFIX, EMAIL_TOKEN_PREFIX, INVITATION_TOKEN_PREFIX, Role,
    SESSION_TOKEN_PREFIX, User,
};
use crate::api::bad_body;
use crate::audit::{Actor, Record};
use crate::auth::RequestContext;
use crate::config::is_slug;
use crate::error::ApiError;
use crate::mail;
use crate::secrets::SecretKey;
use crate::state::AppState;
use crate::store::{self, InvitationRow, MemberRow, UserRow, WorkspaceRow};
use crate::totp;

const VERIFY_TTL: time::Duration = time::Duration::hours(48);
const RESET_TTL: time::Duration = time::Duration::hours(1);
const INVITATION_TTL: time::Duration = time::Duration::days(7);
/// Shortest time between two e-mails of one kind to one person.
const EMAIL_INTERVAL: time::Duration = time::Duration::minutes(1);
/// Failed logins in a row after which every further one locks the account for a while.
const LOCK_AFTER: i32 = 10;
const LOCK_FOR: time::Duration = time::Duration::minutes(15);

/// How long a login waits for its second factor, and how many codes it may try.
const CHALLENGE_TTL: time::Duration = time::Duration::minutes(5);
const CHALLENGE_ATTEMPTS: i32 = 5;

const KIND_VERIFY: &str = "verify_email";
const KIND_RESET: &str = "reset_password";
pub(crate) const NO_WORKSPACE: &str = "no such workspace";

pub fn router(state: &AppState) -> Router<AppState> {
    // No login; each takes a password or sends an e-mail, so each is limited per address.
    let public = Router::new()
        .route("/app/v1/signup", post(signup))
        .route("/app/v1/login", post(login))
        .route("/app/v1/login/two-factor", post(login_two_factor))
        .route("/app/v1/email/verify", post(verify_email))
        .route("/app/v1/password/forgot", post(forgot_password))
        .route("/app/v1/password/reset", post(reset_password))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            accounts::limit_by_address,
        ));
    // A login, and limited per address as well.
    let guarded = Router::new()
        .route("/app/v1/password/change", post(change_password))
        .route("/app/v1/me/delete", post(delete_account))
        .route("/app/v1/email/resend", post(resend_verification))
        .route("/app/v1/two-factor/setup", post(two_factor_setup))
        .route("/app/v1/two-factor/enable", post(two_factor_enable))
        .route("/app/v1/two-factor/disable", post(two_factor_disable))
        .route(
            "/app/v1/two-factor/recovery-codes",
            post(two_factor_recovery_codes),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            accounts::limit_by_address,
        ))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            accounts::authenticate,
        ));
    let private = Router::new()
        .route("/app/v1/me", get(me).patch(update_me))
        .route("/app/v1/logout", post(logout))
        .route("/app/v1/logout/everywhere", post(logout_everywhere))
        .route(
            "/app/v1/workspaces",
            get(list_workspaces).post(create_workspace),
        )
        .route(
            "/app/v1/workspaces/{id}",
            get(get_workspace).patch(update_workspace),
        )
        .route("/app/v1/workspaces/{id}/members", get(list_members))
        .route(
            "/app/v1/workspaces/{id}/members/{user_id}",
            patch(update_member).delete(remove_member),
        )
        .route("/app/v1/workspaces/{id}/owner", post(transfer_ownership))
        .route(
            "/app/v1/workspaces/{id}/invitations",
            get(list_invitations).post(invite),
        )
        .route(
            "/app/v1/workspaces/{id}/invitations/{invitation_id}",
            delete(revoke_invitation),
        )
        .route("/app/v1/invitations/accept", post(accept_invitation))
        // Phase 2: a workspace's numbers, messages, keys, webhook, usage and audit log.
        .merge(crate::app_core::routes())
        // Phase 4: billing, the owner's.
        .merge(crate::app_billing::routes())
        // Phase 5: exports and deleting the workspace.
        .merge(crate::app_data::routes())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            accounts::authenticate,
        ));
    public
        .merge(guarded)
        .merge(private)
        // The public pricing, and the printable invoice's stylesheet and script.
        .merge(crate::app_billing::public_routes())
        // The facts the privacy policy and the terms state.
        .merge(crate::app_legal::public_routes())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            accounts::same_origin,
        ))
}

// ---- views --------------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub(crate) struct UserView {
    id: Uuid,
    email: String,
    name: String,
    email_verified: bool,
    two_factor_enabled: bool,
}

impl From<&User> for UserView {
    fn from(u: &User) -> Self {
        Self {
            id: u.id,
            email: u.email.clone(),
            name: u.name.clone(),
            email_verified: u.email_verified,
            two_factor_enabled: u.two_factor_enabled,
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct WorkspaceView {
    id: Uuid,
    /// The slug: also the tenant's name in the CLI and the audit log.
    name: String,
    display_name: String,
    plan: String,
    /// The caller's role in it.
    role: String,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    /// Its subscription (`null`: it is not billed): status, trial end, paid period's end.
    billing: Option<serde_json::Value>,
    /// `active`, `suspended` or `deleting`.
    status: String,
    /// While it is being deleted: when its data goes (`null` otherwise).
    #[serde(with = "time::serde::rfc3339::option")]
    purge_at: Option<OffsetDateTime>,
}

impl From<WorkspaceRow> for WorkspaceView {
    fn from(w: WorkspaceRow) -> Self {
        let rfc = |at: Option<OffsetDateTime>| {
            at.and_then(|at| {
                at.format(&time::format_description::well_known::Rfc3339)
                    .ok()
            })
        };
        Self {
            billing: w.billing_status.as_ref().map(|status| {
                json!({
                    "status": status,
                    "trial_ends_at": rfc(w.trial_ends_at),
                    "paid_until": rfc(w.paid_until),
                })
            }),
            display_name: w.display_name.unwrap_or_else(|| w.name.clone()),
            id: w.id,
            name: w.name,
            plan: w.plan,
            role: w.role,
            created_at: w.created_at,
            status: w.status,
            purge_at: w.purge_at,
        }
    }
}

#[derive(Debug, Serialize)]
struct MemberView {
    user_id: Uuid,
    email: String,
    name: String,
    role: String,
    #[serde(with = "time::serde::rfc3339")]
    joined_at: OffsetDateTime,
}

impl From<MemberRow> for MemberView {
    fn from(m: MemberRow) -> Self {
        Self {
            user_id: m.user_id,
            email: m.email,
            name: m.name,
            role: m.role,
            joined_at: m.created_at,
        }
    }
}

#[derive(Debug, Serialize)]
struct InvitationView {
    id: Uuid,
    email: String,
    role: String,
    invited_by: Option<Uuid>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
}

impl From<InvitationRow> for InvitationView {
    fn from(i: InvitationRow) -> Self {
        Self {
            id: i.id,
            email: i.email,
            role: i.role,
            invited_by: i.invited_by,
            created_at: i.created_at,
            expires_at: i.expires_at,
        }
    }
}

// ---- helpers ------------------------------------------------------------------------------------

fn app_url(state: &AppState) -> &str {
    state.config.app.url.as_deref().unwrap_or_default()
}

fn email_of(raw: &str) -> Result<String, ApiError> {
    accounts::normalize_email(raw)
        .ok_or_else(|| ApiError::invalid("invalid_email", "that is not an e-mail address"))
}

fn invalid_token() -> ApiError {
    ApiError::invalid(
        "invalid_token",
        "the link is not valid: it has expired, was already used, or a newer one was sent",
    )
}

/// Who is acting in a request, for its audit records.
struct Audit<'a> {
    actor: &'a Actor,
    ctx: &'a RequestContext,
    at: OffsetDateTime,
}

impl Audit<'_> {
    async fn write(
        &self,
        db: &mut PgConnection,
        tenant_id: Option<Uuid>,
        action: &str,
        target: Option<(&str, &str)>,
        detail: serde_json::Value,
    ) -> sqlx::Result<()> {
        let ip = self.ctx.ip_text();
        Record {
            actor: self.actor,
            tenant_id,
            action,
            target,
            detail,
            ip: ip.as_deref(),
            request_id: Some(&self.ctx.request_id),
            at: self.at,
        }
        .write(db)
        .await
    }
}

/// The workspace in the path, if the user is a member with at least `min`. Somebody who is
/// not a member is told there is no such workspace, whether it exists or not.
async fn workspace_for(
    state: &AppState,
    user: &User,
    id: Result<Path<Uuid>, PathRejection>,
    min: Role,
) -> Result<WorkspaceRow, ApiError> {
    let Ok(Path(id)) = id else {
        return Err(ApiError::NotFound(NO_WORKSPACE));
    };
    let row = workspace_of(state, user, id)
        .await?
        .ok_or(ApiError::NotFound(NO_WORKSPACE))?;
    require(&row.role, min)?;
    Ok(row)
}

/// The workspace as `user` sees it: through their membership, or, for an operator in the
/// Console ("view as tenant"), as a viewer whatever the workspace.
pub(crate) async fn workspace_of(
    state: &AppState,
    user: &User,
    tenant_id: Uuid,
) -> sqlx::Result<Option<WorkspaceRow>> {
    if user.console {
        store::tenant_workspace(&state.db, tenant_id).await
    } else {
        store::user_workspace(&state.db, user.id, tenant_id).await
    }
}

/// The caller's role, with their membership locked for the transaction: a change by somebody
/// whose role is being taken away at the same moment waits for that, then is checked again.
async fn locked_role(
    tx: &mut PgConnection,
    user: &User,
    tenant_id: Uuid,
    min: Role,
) -> Result<Role, ApiError> {
    let role = store::lock_member_role(&mut *tx, tenant_id, user.id)
        .await?
        .ok_or(ApiError::NotFound(NO_WORKSPACE))?;
    let role = require(&role, min)?;
    crate::auth::refuse_deleting(&mut *tx, tenant_id).await?;
    Ok(role)
}

pub(crate) fn require(role: &str, min: Role) -> Result<Role, ApiError> {
    let role = Role::parse(role).ok_or_else(|| anyhow::anyhow!("unknown role {role:?}"))?;
    if role < min {
        return Err(ApiError::Forbidden {
            code: "role",
            message: format!("this needs the role {} or higher", min.as_str()),
        });
    }
    Ok(role)
}

/// A role that can be given to a member or an invitation: not the owner's.
fn assignable_role(raw: &str) -> Result<Role, ApiError> {
    match Role::parse(raw) {
        Some(Role::Owner) => Err(ApiError::invalid(
            "invalid_role",
            "there is one owner: transfer ownership instead",
        )),
        Some(role) => Ok(role),
        None => Err(ApiError::invalid(
            "invalid_role",
            "role must be admin, developer or viewer",
        )),
    }
}

/// Writes a verification e-mail for the user's current address.
async fn queue_verification(
    tx: &mut PgConnection,
    state: &AppState,
    user_id: Uuid,
    email: &str,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    let (token, hash) = accounts::new_token(EMAIL_TOKEN_PREFIX);
    store::insert_email_token(
        &mut *tx,
        &hash,
        user_id,
        KIND_VERIFY,
        email,
        now,
        now + VERIFY_TTL,
    )
    .await?;
    let mail = mail::verify_email(app_url(state), &token);
    store::enqueue_email(&mut *tx, email, &mail.subject, &mail.body, now).await?;
    Ok(())
}

/// Whether the latest e-mail of this kind went out too recently to send another.
async fn too_soon(
    tx: &mut PgConnection,
    user_id: Uuid,
    kind: &str,
    now: OffsetDateTime,
) -> sqlx::Result<Option<u64>> {
    let latest = store::latest_email_token_at(&mut *tx, user_id, kind).await?;
    Ok(latest
        .map(|at| at + EMAIL_INTERVAL - now)
        .filter(|left| left.is_positive())
        .map(|left| u64::try_from(left.whole_seconds()).unwrap_or(1).max(1)))
}

// ---- sign-up and e-mail verification ------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignupRequest {
    email: String,
    password: String,
    #[serde(default)]
    name: String,
}

/// Always the same answer, whether the address already has an account or not: whoever signs
/// up cannot learn that from it. The owner of the address learns it by e-mail.
async fn signup(
    State(state): State<AppState>,
    ctx: RequestContext,
    body: Result<Json<SignupRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    if !state.config.app.signup {
        return Err(ApiError::Forbidden {
            code: "signup_closed",
            message: "sign-up is closed".into(),
        });
    }
    let email = email_of(&req.email)?;
    accounts::check_password(&req.password, &email)?;
    let name = accounts::clean_name(&req.name, "name")?;
    let hash = accounts::hash_password(req.password).await?;

    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    match store::insert_user(&mut *tx, &email, &hash, &name, now).await? {
        Some(user_id) => {
            queue_verification(&mut tx, &state, user_id, &email, now).await?;
            let actor = Actor::User {
                id: user_id,
                email: email.clone(),
            };
            let id = user_id.to_string();
            Audit {
                actor: &actor,
                ctx: &ctx,
                at: now,
            }
            .write(&mut tx, None, "user.signup", Some(("user", &id)), json!({}))
            .await?;
        }
        None => {
            let mail = mail::account_exists(app_url(&state));
            store::enqueue_email(&mut *tx, &email, &mail.subject, &mail.body, now).await?;
        }
    }
    tx.commit().await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "status": "verification_sent",
            "message": "check your e-mail to confirm your address, then log in"
        })),
    )
        .into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenRequest {
    token: String,
}

async fn verify_email(
    State(state): State<AppState>,
    ctx: RequestContext,
    body: Result<Json<TokenRequest>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    if !accounts::well_formed_token(&req.token, EMAIL_TOKEN_PREFIX) {
        return Err(invalid_token());
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    let (user_id, email) =
        store::consume_email_token(&mut tx, &accounts::hash_token(&req.token), KIND_VERIFY, now)
            .await?
            .ok_or_else(invalid_token)?;
    // The token proves the address it was sent to, which must still be the account's.
    if !store::verify_user_email(&mut *tx, user_id, &email, now).await? {
        return Err(invalid_token());
    }
    let actor = Actor::User {
        id: user_id,
        email: email.clone(),
    };
    let id = user_id.to_string();
    Audit {
        actor: &actor,
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        None,
        "user.email_verified",
        Some(("user", &id)),
        json!({}),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "email": email, "email_verified": true })))
}

async fn resend_verification(
    State(state): State<AppState>,
    user: User,
) -> Result<Response, ApiError> {
    if user.email_verified {
        return Err(ApiError::conflict(
            "already_verified",
            "this e-mail address is already verified",
        ));
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    if let Some(retry_after) = too_soon(&mut tx, user.id, KIND_VERIFY, now).await? {
        return Err(ApiError::TooManyAttempts { retry_after });
    }
    queue_verification(&mut tx, &state, user.id, &user.email, now).await?;
    tx.commit().await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "status": "verification_sent" })),
    )
        .into_response())
}

// ---- login --------------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LoginRequest {
    email: String,
    password: String,
}

async fn login(
    State(state): State<AppState>,
    ctx: RequestContext,
    headers: HeaderMap,
    body: Result<Json<LoginRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    password_login(&state, &ctx, &headers, req, Door::App).await
}

/// Which login is being made: to the App, or to the Console (an operator's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Door {
    App,
    Console,
}

/// Whether `row` may have a login of this kind once every factor is checked. Somebody who is
/// not an operator is told at the Console's door what a wrong password is told: the Console
/// does not reveal who may use it. An operator without two-factor login is told to turn it on.
fn may_enter(row: &UserRow, door: Door) -> Result<(), ApiError> {
    match door {
        Door::App => Ok(()),
        Door::Console if row.operator_since.is_none() => Err(ApiError::InvalidCredentials),
        Door::Console if row.totp_enabled_at.is_none() => Err(accounts::two_factor_required()),
        Door::Console => Ok(()),
    }
}

/// The first step of a login: the password. Logs in, or asks for the second factor.
pub(crate) async fn password_login(
    state: &AppState,
    ctx: &RequestContext,
    headers: &HeaderMap,
    req: LoginRequest,
    door: Door,
) -> Result<Response, ApiError> {
    let now = OffsetDateTime::now_utc();
    let found = match accounts::normalize_email(&req.email) {
        Some(email) => store::user_by_email(&state.db, &email).await?,
        None => None,
    };
    let Some(row) = found else {
        // As long as a wrong password, so the answer's timing tells nothing either.
        accounts::verify_nothing(req.password).await;
        return Err(ApiError::InvalidCredentials);
    };
    if let Some(until) = row.locked_until
        && until > now
    {
        let left = u64::try_from((until - now).whole_seconds()).unwrap_or(1);
        return Err(ApiError::TooManyAttempts {
            retry_after: left.max(1),
        });
    }
    if !accounts::verify_password(row.password_hash.clone(), req.password).await {
        let failures =
            store::record_failed_login(&state.db, row.id, LOCK_AFTER, now + LOCK_FOR).await?;
        tracing::info!(user_id = %row.id, failures, "a login failed");
        return Err(ApiError::InvalidCredentials);
    }
    if row.disabled_at.is_some() {
        return Err(ApiError::Forbidden {
            code: "account_disabled",
            message: "this account is disabled".into(),
        });
    }
    may_enter(&row, door)?;
    if row.totp_enabled_at.is_some() {
        // The password was right; the login waits for the second factor. Failed logins are
        // counted on until that is right too.
        let (challenge, hash) = accounts::new_token(CHALLENGE_TOKEN_PREFIX);
        store::insert_login_challenge(&state.db, &hash, row.id, now, now + CHALLENGE_TTL).await?;
        return Ok(Json(json!({
            "two_factor_required": true,
            "challenge": challenge,
            "expires_in": CHALLENGE_TTL.whole_seconds(),
        }))
        .into_response());
    }
    store::reset_failed_logins(&state.db, row.id).await?;
    start_login(state, ctx, headers, &row, "password", now, door).await
}

/// Creates the login of a person whose every factor was checked: the cookie, the CSRF token.
async fn start_login(
    state: &AppState,
    ctx: &RequestContext,
    headers: &HeaderMap,
    row: &UserRow,
    method: &str,
    now: OffsetDateTime,
    door: Door,
) -> Result<Response, ApiError> {
    let (token, hash) = accounts::new_token(SESSION_TOKEN_PREFIX);
    let (csrf_token, _) = accounts::new_token("");
    let (lifetime, path, action) = match door {
        Door::App => (
            time::Duration::days(i64::from(state.config.app.session_days)),
            accounts::COOKIE_PATH,
            "user.login",
        ),
        Door::Console => (
            time::Duration::hours(i64::from(state.config.console.session_hours)),
            accounts::CONSOLE_COOKIE_PATH,
            "operator.login",
        ),
    };
    let ip = ctx.ip_text();
    let agent = accounts::user_agent(headers);
    let mut tx = state.db.begin().await?;
    let session_id = store::insert_user_session(
        &mut *tx,
        &store::NewUserSession {
            console: door == Door::Console,
            user_id: row.id,
            token_hash: &hash,
            csrf_token: &csrf_token,
            expires_at: now + lifetime,
            ip: ip.as_deref(),
            user_agent: agent.as_deref(),
        },
        now,
    )
    .await?;
    let actor = match door {
        Door::App => Actor::User {
            id: row.id,
            email: row.email.clone(),
        },
        Door::Console => Actor::Console {
            id: row.id,
            email: row.email.clone(),
        },
    };
    let target = session_id.to_string();
    Audit {
        actor: &actor,
        ctx,
        at: now,
    }
    .write(
        &mut tx,
        None,
        action,
        Some(("login", &target)),
        json!({ "with": method }),
    )
    .await?;
    tx.commit().await?;

    let user = UserView {
        id: row.id,
        email: row.email.clone(),
        name: row.name.clone(),
        email_verified: row.email_verified_at.is_some(),
        two_factor_enabled: row.totp_enabled_at.is_some(),
    };
    let mut response = Json(json!({ "user": user, "csrf_token": csrf_token })).into_response();
    response.headers_mut().insert(
        SET_COOKIE,
        accounts::session_cookie_at(
            path,
            &token,
            lifetime.whole_seconds(),
            state.config.app.cookie_secure,
        ),
    );
    Ok(response)
}

// ---- two-factor login ---------------------------------------------------------------------------

fn secret_key(state: &AppState) -> Result<&SecretKey, ApiError> {
    state.nodes.key().ok_or_else(|| ApiError::Unavailable {
        code: "two_factor_unavailable",
        message: "two-factor login is not available on this server (it has no secret key)".into(),
    })
}

/// What a TOTP secret is sealed for: one user's, in one column.
fn totp_context(user_id: Uuid) -> String {
    format!("user:{user_id}:totp")
}

fn invalid_code() -> ApiError {
    ApiError::invalid("invalid_code", "the code is wrong, or was already used")
}

/// Checks a second factor: the authenticator's next code, or an unused recovery code (used up
/// by this). `None` when it is neither.
async fn second_factor(
    tx: &mut PgConnection,
    state: &AppState,
    row: &UserRow,
    code: &str,
    now: OffsetDateTime,
) -> Result<Option<&'static str>, ApiError> {
    if row.totp_enabled_at.is_none() {
        return Ok(None);
    }
    if totp::looks_like_code(code) {
        let Some(sealed) = row.totp_secret_sealed.as_deref() else {
            return Ok(None);
        };
        let secret = secret_key(state)?
            .open(&totp_context(row.id), sealed)
            .map_err(|e| anyhow::anyhow!("opening the TOTP secret of user {}: {e}", row.id))?;
        let Some(step) = totp::matching_step(&secret, code, now, row.totp_last_step) else {
            return Ok(None);
        };
        // Taken in the database, so that two requests with one code cannot both pass.
        Ok(store::claim_totp_step(&mut *tx, row.id, step)
            .await?
            .then_some("totp"))
    } else {
        let hash = totp::hash_recovery_code(code);
        Ok(store::use_recovery_code(&mut *tx, row.id, &hash, now)
            .await?
            .then_some("recovery_code"))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TwoFactorLoginRequest {
    challenge: String,
    code: String,
}

/// The second step of a login with two-factor login on: the challenge of `POST /login` and a
/// code from the authenticator (or a recovery code).
async fn login_two_factor(
    State(state): State<AppState>,
    ctx: RequestContext,
    headers: HeaderMap,
    body: Result<Json<TwoFactorLoginRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    two_factor_login(&state, &ctx, &headers, req, Door::App).await
}

/// The second step of a login: the challenge of the first, and a code.
pub(crate) async fn two_factor_login(
    state: &AppState,
    ctx: &RequestContext,
    headers: &HeaderMap,
    req: TwoFactorLoginRequest,
    door: Door,
) -> Result<Response, ApiError> {
    let expired = || {
        ApiError::invalid(
            "invalid_challenge",
            "this login has expired or had too many wrong codes: log in again",
        )
    };
    if !accounts::well_formed_token(&req.challenge, CHALLENGE_TOKEN_PREFIX) {
        return Err(expired());
    }
    let hash = accounts::hash_token(&req.challenge);
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    let user_id = store::lock_login_challenge(&mut *tx, &hash, CHALLENGE_ATTEMPTS, now)
        .await?
        .ok_or_else(expired)?;
    let row = store::user_by_id(&mut *tx, user_id)
        .await?
        .ok_or_else(expired)?;
    if row.disabled_at.is_some() {
        return Err(ApiError::Forbidden {
            code: "account_disabled",
            message: "this account is disabled".into(),
        });
    }
    if let Some(until) = row.locked_until
        && until > now
    {
        let left = u64::try_from((until - now).whole_seconds()).unwrap_or(1);
        return Err(ApiError::TooManyAttempts {
            retry_after: left.max(1),
        });
    }
    may_enter(&row, door)?;
    let Some(method) = second_factor(&mut tx, state, &row, &req.code, now).await? else {
        store::fail_login_challenge(&mut *tx, &hash).await?;
        let failures =
            store::record_failed_login(&mut *tx, row.id, LOCK_AFTER, now + LOCK_FOR).await?;
        tx.commit().await?;
        tracing::info!(user_id = %row.id, failures, "a second factor was wrong");
        return Err(invalid_code());
    };
    store::delete_login_challenge(&mut *tx, &hash).await?;
    store::reset_failed_logins(&mut *tx, row.id).await?;
    tx.commit().await?;
    start_login(state, ctx, headers, &row, method, now, door).await
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PasswordRequest {
    password: String,
}

async fn confirm_password(row: &UserRow, password: String) -> Result<(), ApiError> {
    if accounts::verify_password(row.password_hash.clone(), password).await {
        Ok(())
    } else {
        Err(ApiError::Forbidden {
            code: "wrong_password",
            message: "the password is wrong".into(),
        })
    }
}

async fn current_user(state: &AppState, user: &User) -> Result<UserRow, ApiError> {
    store::user_by_id(&state.db, user.id)
        .await?
        .ok_or(ApiError::NotLoggedIn)
}

fn already_on() -> ApiError {
    ApiError::conflict("two_factor_enabled", "two-factor login is already on")
}

/// Starts setting up an authenticator: a new secret, shown once, to confirm with a code.
async fn two_factor_setup(
    State(state): State<AppState>,
    user: User,
    body: Result<Json<PasswordRequest>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let key = secret_key(&state)?;
    let row = current_user(&state, &user).await?;
    if row.totp_enabled_at.is_some() {
        return Err(already_on());
    }
    confirm_password(&row, req.password).await?;
    let secret = totp::new_secret();
    let sealed = key
        .seal(&totp_context(user.id), &secret)
        .map_err(|e| anyhow::anyhow!("sealing a TOTP secret: {e}"))?;
    store::set_totp_pending(&state.db, user.id, &sealed).await?;
    Ok(Json(json!({
        "secret": secret,
        "otpauth_uri": totp::otpauth_uri(&state.config.app.name, &user.email, &secret),
        "digits": totp::DIGITS,
        "period": totp::STEP_SECS,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CodeRequest {
    code: String,
}

/// Turns two-factor login on with a code from the authenticator being set up. Answers the
/// recovery codes, once; every other login of the account ends.
async fn two_factor_enable(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    body: Result<Json<CodeRequest>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let key = secret_key(&state)?;
    let row = current_user(&state, &user).await?;
    if row.totp_enabled_at.is_some() {
        return Err(already_on());
    }
    let no_setup = || {
        ApiError::conflict(
            "no_setup",
            "nothing is being set up: start with POST /app/v1/two-factor/setup",
        )
    };
    let pending = row.totp_pending_sealed.ok_or_else(no_setup)?;
    let secret = key
        .open(&totp_context(user.id), &pending)
        .map_err(|e| anyhow::anyhow!("opening a pending TOTP secret: {e}"))?;
    let now = OffsetDateTime::now_utc();
    let step = totp::matching_step(&secret, &req.code, now, None).ok_or_else(invalid_code)?;
    let codes = totp::new_recovery_codes();
    let hashes: Vec<Vec<u8>> = codes.iter().map(|c| totp::hash_recovery_code(c)).collect();

    let mut tx = state.db.begin().await?;
    if !store::enable_totp(&mut *tx, user.id, &pending, step, now).await? {
        return Err(no_setup());
    }
    store::replace_recovery_codes(&mut tx, user.id, &hashes, now).await?;
    let ended = store::delete_user_sessions(&mut *tx, user.id, Some(user.session_id)).await?;
    let id = user.id.to_string();
    Audit {
        actor: &user.actor(),
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        None,
        "user.two_factor_enabled",
        Some(("user", &id)),
        json!({ "other_logins_ended": ended }),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "recovery_codes": codes })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmRequest {
    password: String,
    code: String,
}

/// Checks the password and a second factor of a person with two-factor login on, in `tx`.
async fn confirm_both(
    tx: &mut PgConnection,
    state: &AppState,
    user: &User,
    req: ConfirmRequest,
    now: OffsetDateTime,
) -> Result<&'static str, ApiError> {
    let row = store::user_by_id(&mut *tx, user.id)
        .await?
        .ok_or(ApiError::NotLoggedIn)?;
    if row.totp_enabled_at.is_none() {
        return Err(ApiError::conflict(
            "two_factor_disabled",
            "two-factor login is off",
        ));
    }
    confirm_password(&row, req.password).await?;
    second_factor(tx, state, &row, &req.code, now)
        .await?
        .ok_or_else(invalid_code)
}

/// Turns two-factor login off: the password and a code (or a recovery code).
async fn two_factor_disable(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    body: Result<Json<ConfirmRequest>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    let method = confirm_both(&mut tx, &state, &user, req, now).await?;
    store::disable_totp(&mut tx, user.id).await?;
    let id = user.id.to_string();
    Audit {
        actor: &user.actor(),
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        None,
        "user.two_factor_disabled",
        Some(("user", &id)),
        json!({ "with": method }),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// New recovery codes in place of the old ones: the password and a code.
async fn two_factor_recovery_codes(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    body: Result<Json<ConfirmRequest>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    let method = confirm_both(&mut tx, &state, &user, req, now).await?;
    let codes = totp::new_recovery_codes();
    let hashes: Vec<Vec<u8>> = codes.iter().map(|c| totp::hash_recovery_code(c)).collect();
    store::replace_recovery_codes(&mut tx, user.id, &hashes, now).await?;
    let id = user.id.to_string();
    Audit {
        actor: &user.actor(),
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        None,
        "user.recovery_codes",
        Some(("user", &id)),
        json!({ "with": method }),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "recovery_codes": codes })))
}

fn logged_out(state: &AppState) -> Response {
    logged_out_of(state, accounts::COOKIE_PATH)
}

/// `204` with the login cookie of the API under `path` removed.
pub(crate) fn logged_out_of(state: &AppState, path: &str) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    response.headers_mut().insert(
        SET_COOKIE,
        accounts::clear_cookie_at(path, state.config.app.cookie_secure),
    );
    response
}

async fn logout(State(state): State<AppState>, user: User) -> Result<Response, ApiError> {
    store::delete_user_session(&state.db, user.session_id).await?;
    Ok(logged_out(&state))
}

async fn logout_everywhere(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
) -> Result<Response, ApiError> {
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    let ended = store::delete_user_sessions(&mut *tx, user.id, None).await?;
    let id = user.id.to_string();
    Audit {
        actor: &user.actor(),
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        None,
        "user.logout_everywhere",
        Some(("user", &id)),
        json!({ "logins": ended }),
    )
    .await?;
    tx.commit().await?;
    Ok(logged_out(&state))
}

// ---- passwords ----------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ForgotRequest {
    email: String,
}

/// The same answer whether the address has an account or not.
async fn forgot_password(
    State(state): State<AppState>,
    body: Result<Json<ForgotRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let email = email_of(&req.email)?;
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    if let Some(user) = store::user_by_email(&mut *tx, &email).await?
        && user.disabled_at.is_none()
        && too_soon(&mut tx, user.id, KIND_RESET, now).await?.is_none()
    {
        let (token, hash) = accounts::new_token(EMAIL_TOKEN_PREFIX);
        store::insert_email_token(
            &mut *tx,
            &hash,
            user.id,
            KIND_RESET,
            &email,
            now,
            now + RESET_TTL,
        )
        .await?;
        let mail = mail::reset_password(app_url(&state), &token);
        store::enqueue_email(&mut *tx, &email, &mail.subject, &mail.body, now).await?;
    }
    tx.commit().await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "status": "reset_sent",
            "message": "if this address has an account, a link to choose a new password is on its way"
        })),
    )
        .into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResetRequest {
    token: String,
    password: String,
}

/// A new password from a link sent by e-mail. Every login of the account ends.
async fn reset_password(
    State(state): State<AppState>,
    ctx: RequestContext,
    body: Result<Json<ResetRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    if !accounts::well_formed_token(&req.token, EMAIL_TOKEN_PREFIX) {
        return Err(invalid_token());
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    let (user_id, sent_to) =
        store::consume_email_token(&mut tx, &accounts::hash_token(&req.token), KIND_RESET, now)
            .await?
            .ok_or_else(invalid_token)?;
    let user = store::user_by_id(&mut *tx, user_id)
        .await?
        .ok_or_else(invalid_token)?;
    if user.disabled_at.is_some() {
        return Err(invalid_token());
    }
    // Refused before anything is written: the transaction is dropped, the link stays usable.
    accounts::check_password(&req.password, &user.email)?;
    let hash = accounts::hash_password(req.password).await?;
    store::set_password(&mut *tx, user_id, &hash, now).await?;
    // The link reached the address: that proves it, as a verification link would.
    store::verify_user_email(&mut *tx, user_id, &sent_to, now).await?;
    let ended = store::delete_user_sessions(&mut *tx, user_id, None).await?;
    let actor = Actor::User {
        id: user_id,
        email: user.email,
    };
    let id = user_id.to_string();
    Audit {
        actor: &actor,
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        None,
        "user.password_reset",
        Some(("user", &id)),
        json!({ "logins": ended }),
    )
    .await?;
    tx.commit().await?;
    Ok(logged_out(&state))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangePasswordRequest {
    current_password: String,
    new_password: String,
}

/// A new password, knowing the current one. Every other login of the account ends.
async fn change_password(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    body: Result<Json<ChangePasswordRequest>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let row = store::user_by_id(&state.db, user.id)
        .await?
        .ok_or(ApiError::NotLoggedIn)?;
    if !accounts::verify_password(row.password_hash, req.current_password).await {
        return Err(ApiError::Forbidden {
            code: "wrong_password",
            message: "the current password is wrong".into(),
        });
    }
    accounts::check_password(&req.new_password, &user.email)?;
    let hash = accounts::hash_password(req.new_password).await?;
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    store::set_password(&mut *tx, user.id, &hash, now).await?;
    let ended = store::delete_user_sessions(&mut *tx, user.id, Some(user.session_id)).await?;
    let id = user.id.to_string();
    Audit {
        actor: &user.actor(),
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        None,
        "user.password_changed",
        Some(("user", &id)),
        json!({ "other_logins_ended": ended }),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- the person ---------------------------------------------------------------------------------

async fn me(
    State(state): State<AppState>,
    user: User,
) -> Result<Json<serde_json::Value>, ApiError> {
    let workspaces: Vec<WorkspaceView> = store::user_workspaces(&state.db, user.id)
        .await?
        .into_iter()
        .map(WorkspaceView::from)
        .collect();
    let recovery_codes_left = if user.two_factor_enabled {
        Some(store::unused_recovery_codes(&state.db, user.id).await?)
    } else {
        None
    };
    Ok(Json(json!({
        "user": UserView::from(&user),
        "csrf_token": user.csrf_token,
        "recovery_codes_left": recovery_codes_left,
        "workspaces": workspaces,
        // Where programs reach /v1, for the examples the dashboard shows.
        "api_url": state.config.app.api_url.as_deref().unwrap_or(app_url(&state)),
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateMeRequest {
    name: String,
}

async fn update_me(
    State(state): State<AppState>,
    user: User,
    body: Result<Json<UpdateMeRequest>, JsonRejection>,
) -> Result<Json<UserView>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let name = accounts::clean_name(&req.name, "name")?;
    store::set_user_name(&state.db, user.id, &name).await?;
    let mut view = UserView::from(&user);
    view.name = name;
    Ok(Json(view))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteAccountRequest {
    /// The account's e-mail address, typed again.
    confirm: String,
    password: String,
    /// With two-factor login on: a code or a recovery code.
    #[serde(default)]
    code: Option<String>,
}

/// `POST /app/v1/me/delete`: deletes the person's account, at once. They must own no
/// workspace (transfer or delete those first) and not be an operator; they type their e-mail
/// address, give their password and, with two-factor login on, a code. Every login of theirs
/// ends, and they leave every workspace they are in (each workspace's audit log says so).
async fn delete_account(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    body: Result<Json<DeleteAccountRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    if user.console {
        return Err(ApiError::NotFound("no such route"));
    }
    if accounts::normalize_email(&req.confirm).as_deref() != Some(user.email.as_str()) {
        return Err(ApiError::invalid(
            "confirmation",
            "type your e-mail address to confirm",
        ));
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    // Locks the user's row: a workspace created at the same moment is counted.
    let owned = store::lock_and_count_owned_workspaces(&mut tx, user.id).await?;
    let row = store::user_by_id(&mut *tx, user.id)
        .await?
        .ok_or(ApiError::NotLoggedIn)?;
    confirm_password(&row, req.password).await?;
    if row.totp_enabled_at.is_some() {
        let code = req.code.as_deref().unwrap_or_default();
        second_factor(&mut tx, &state, &row, code, now)
            .await?
            .ok_or_else(invalid_code)?;
    }
    if owned > 0 {
        return Err(ApiError::conflict(
            "owns_workspaces",
            format!(
                "you own {owned} workspace(s): transfer their ownership or delete them first \
                 (a workspace being deleted counts until its data is gone)"
            ),
        ));
    }
    if row.operator_since.is_some() {
        return Err(ApiError::conflict(
            "operator",
            "an operator's account is deleted only after `msgproxy user operator revoke`",
        ));
    }
    let audit = Audit {
        actor: &user.actor(),
        ctx: &ctx,
        at: now,
    };
    let target = user.id.to_string();
    for (tenant_id, role) in store::user_memberships(&mut *tx, user.id).await? {
        audit
            .write(
                &mut tx,
                Some(tenant_id),
                "member.leave",
                Some(("user", &target)),
                json!({ "role": role, "account_deleted": true }),
            )
            .await?;
    }
    audit
        .write(
            &mut tx,
            None,
            "user.delete",
            Some(("user", &target)),
            json!({ "email": user.email }),
        )
        .await?;
    let email = mail::account_deleted(&user.email);
    store::enqueue_email(&mut *tx, &user.email, &email.subject, &email.body, now).await?;
    store::delete_user(&mut tx, user.id).await?;
    tx.commit().await?;
    Ok(logged_out(&state))
}

// ---- workspaces ---------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateWorkspaceRequest {
    name: String,
    #[serde(default)]
    display_name: Option<String>,
}

async fn create_workspace(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    body: Result<Json<CreateWorkspaceRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    user.require_verified()?;
    if !is_slug(&req.name) {
        return Err(ApiError::invalid(
            "invalid_name",
            "name must be 1 to 63 lower-case letters, digits and hyphens, starting with a \
             letter or digit",
        ));
    }
    let display_name = accounts::clean_name(
        req.display_name.as_deref().unwrap_or(&req.name),
        "display_name",
    )?;
    let display_name = if display_name.is_empty() {
        req.name.clone()
    } else {
        display_name
    };
    let plan = &state.config.app.workspace_plan;
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    if !store::plan_exists(&mut *tx, plan).await? {
        return Err(anyhow::anyhow!(
            "app.workspace_plan names the plan {plan:?}, which does not exist: create it with \
             `msgproxy plan set {plan}`"
        )
        .into());
    }
    let owned = store::lock_and_count_owned_workspaces(&mut tx, user.id).await?;
    let max = state.config.app.max_owned_workspaces;
    if owned >= max {
        return Err(ApiError::Forbidden {
            code: "workspace_limit",
            message: format!("you can own at most {max} workspaces"),
        });
    }
    let id = match store::create_workspace(&mut tx, &req.name, &display_name, plan, user.id, now)
        .await
    {
        Ok(id) => id,
        Err(e) if store::is_unique_violation(&e, "tenants_name_key") => {
            return Err(ApiError::conflict(
                "name_taken",
                "a workspace with this name already exists: choose another",
            ));
        }
        Err(e) => return Err(e.into()),
    };
    // A trial of the plan, with billing on.
    crate::billing::start_subscription(&mut tx, &state, id, now).await?;
    let target = id.to_string();
    Audit {
        actor: &user.actor(),
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        Some(id),
        "workspace.create",
        Some(("workspace", &target)),
        json!({ "name": req.name, "plan": plan,
                "trial_days": state.config.billing.enabled
                    .then_some(state.config.billing.trial_days) }),
    )
    .await?;
    tx.commit().await?;
    let row = store::user_workspace(&state.db, user.id, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the new workspace is gone"))?;
    Ok((StatusCode::CREATED, Json(WorkspaceView::from(row))).into_response())
}

async fn list_workspaces(
    State(state): State<AppState>,
    user: User,
) -> Result<Json<serde_json::Value>, ApiError> {
    let workspaces: Vec<WorkspaceView> = store::user_workspaces(&state.db, user.id)
        .await?
        .into_iter()
        .map(WorkspaceView::from)
        .collect();
    Ok(Json(json!({ "workspaces": workspaces })))
}

pub(crate) async fn get_workspace(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<WorkspaceView>, ApiError> {
    let row = workspace_for(&state, &user, id, Role::Viewer).await?;
    Ok(Json(WorkspaceView::from(row)))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateWorkspaceRequest {
    display_name: String,
}

async fn update_workspace(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<UpdateWorkspaceRequest>, JsonRejection>,
) -> Result<Json<WorkspaceView>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let mut row = workspace_for(&state, &user, id, Role::Admin).await?;
    let display_name = accounts::clean_name(&req.display_name, "display_name")?;
    if display_name.is_empty() {
        return Err(ApiError::invalid(
            "invalid_name",
            "display_name must not be empty",
        ));
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    locked_role(&mut tx, &user, row.id, Role::Admin).await?;
    store::set_workspace_display_name(&mut *tx, row.id, &display_name).await?;
    let target = row.id.to_string();
    Audit {
        actor: &user.actor(),
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        Some(row.id),
        "workspace.update",
        Some(("workspace", &target)),
        json!({ "display_name": display_name }),
    )
    .await?;
    tx.commit().await?;
    row.display_name = Some(display_name);
    Ok(Json(WorkspaceView::from(row)))
}

// ---- members ------------------------------------------------------------------------------------

pub(crate) async fn list_members(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let row = workspace_for(&state, &user, id, Role::Viewer).await?;
    let members: Vec<MemberView> = store::workspace_members(&state.db, row.id)
        .await?
        .into_iter()
        .map(MemberView::from)
        .collect();
    Ok(Json(json!({ "members": members })))
}

/// The workspace and the member in the path.
fn member_path(path: Result<Path<(Uuid, Uuid)>, PathRejection>) -> Result<(Uuid, Uuid), ApiError> {
    path.map(|Path(ids)| ids)
        .map_err(|_| ApiError::NotFound("no such member"))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateMemberRequest {
    role: String,
}

async fn update_member(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
    body: Result<Json<UpdateMemberRequest>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let (tenant_id, member) = member_path(path)?;
    let role = assignable_role(&req.role)?;
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    locked_role(&mut tx, &user, tenant_id, Role::Admin).await?;
    let current = store::lock_member_role(&mut *tx, tenant_id, member)
        .await?
        .ok_or(ApiError::NotFound("no such member"))?;
    if current == Role::Owner.as_str() {
        return Err(ApiError::Forbidden {
            code: "owner",
            message: "the owner's role changes only by transferring ownership".into(),
        });
    }
    store::set_member_role(&mut *tx, tenant_id, member, role.as_str()).await?;
    let target = member.to_string();
    Audit {
        actor: &user.actor(),
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        Some(tenant_id),
        "member.role",
        Some(("user", &target)),
        json!({ "from": current, "to": role.as_str() }),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Removes a member; any member can remove themselves (leave), except the owner.
async fn remove_member(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<StatusCode, ApiError> {
    let (tenant_id, member) = member_path(path)?;
    let leaving = member == user.id;
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    let min = if leaving { Role::Viewer } else { Role::Admin };
    locked_role(&mut tx, &user, tenant_id, min).await?;
    let current = store::lock_member_role(&mut *tx, tenant_id, member)
        .await?
        .ok_or(ApiError::NotFound("no such member"))?;
    if current == Role::Owner.as_str() {
        return Err(ApiError::Forbidden {
            code: "owner",
            message: "the owner cannot leave or be removed: transfer ownership first".into(),
        });
    }
    store::delete_member(&mut *tx, tenant_id, member).await?;
    let target = member.to_string();
    let action = if leaving {
        "member.leave"
    } else {
        "member.remove"
    };
    Audit {
        actor: &user.actor(),
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        Some(tenant_id),
        action,
        Some(("user", &target)),
        json!({ "role": current }),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferRequest {
    user_id: Uuid,
}

/// Makes another member the owner; the owner becomes an admin.
async fn transfer_ownership(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<TransferRequest>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let Ok(Path(tenant_id)) = id else {
        return Err(ApiError::NotFound(NO_WORKSPACE));
    };
    if req.user_id == user.id {
        return Err(ApiError::invalid(
            "invalid_member",
            "you already own this workspace",
        ));
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    locked_role(&mut tx, &user, tenant_id, Role::Owner).await?;
    let previous = store::lock_member_role(&mut *tx, tenant_id, req.user_id)
        .await?
        .ok_or(ApiError::NotFound("no such member"))?;
    // In this order: there is never a moment with two owners.
    store::set_member_role(&mut *tx, tenant_id, user.id, Role::Admin.as_str()).await?;
    store::set_member_role(&mut *tx, tenant_id, req.user_id, Role::Owner.as_str()).await?;
    let target = req.user_id.to_string();
    Audit {
        actor: &user.actor(),
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        Some(tenant_id),
        "workspace.transfer",
        Some(("user", &target)),
        json!({ "new_owner_was": previous }),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- invitations --------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InviteRequest {
    email: String,
    role: String,
}

async fn invite(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<InviteRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let workspace = workspace_for(&state, &user, id, Role::Admin).await?;
    let email = email_of(&req.email)?;
    let role = assignable_role(&req.role)?;
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    locked_role(&mut tx, &user, workspace.id, Role::Admin).await?;
    if store::is_member_by_email(&mut *tx, workspace.id, &email).await? {
        return Err(ApiError::conflict(
            "already_member",
            "this address already belongs to a member",
        ));
    }
    let (token, hash) = accounts::new_token(INVITATION_TOKEN_PREFIX);
    let invitation = store::replace_invitation(
        &mut tx,
        &store::NewInvitation {
            tenant_id: workspace.id,
            email: &email,
            role: role.as_str(),
            token_hash: &hash,
            invited_by: user.id,
            expires_at: now + INVITATION_TTL,
        },
        now,
    )
    .await?;
    let inviter = if user.name.is_empty() {
        user.email.clone()
    } else {
        format!("{} ({})", user.name, user.email)
    };
    let name = workspace.display_name.as_deref().unwrap_or(&workspace.name);
    let mail = mail::invitation(app_url(&state), &token, name, &inviter, role.as_str());
    store::enqueue_email(&mut *tx, &email, &mail.subject, &mail.body, now).await?;
    let target = invitation.id.to_string();
    Audit {
        actor: &user.actor(),
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        Some(workspace.id),
        "invitation.create",
        Some(("invitation", &target)),
        json!({ "email": email, "role": role.as_str() }),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(InvitationView::from(invitation))).into_response())
}

async fn list_invitations(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let workspace = workspace_for(&state, &user, id, Role::Admin).await?;
    let now = OffsetDateTime::now_utc();
    let invitations: Vec<InvitationView> = store::open_invitations(&state.db, workspace.id, now)
        .await?
        .into_iter()
        .map(InvitationView::from)
        .collect();
    Ok(Json(json!({ "invitations": invitations })))
}

async fn revoke_invitation(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<StatusCode, ApiError> {
    let Ok(Path((tenant_id, invitation_id))) = path else {
        return Err(ApiError::NotFound("no such invitation"));
    };
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    locked_role(&mut tx, &user, tenant_id, Role::Admin).await?;
    if !store::revoke_invitation(&mut *tx, tenant_id, invitation_id, now).await? {
        return Err(ApiError::NotFound("no such invitation"));
    }
    let target = invitation_id.to_string();
    Audit {
        actor: &user.actor(),
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        Some(tenant_id),
        "invitation.revoke",
        Some(("invitation", &target)),
        json!({}),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Joins a workspace with an invitation sent to the user's (verified) address.
async fn accept_invitation(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    body: Result<Json<TokenRequest>, JsonRejection>,
) -> Result<Json<WorkspaceView>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    user.require_verified()?;
    if !accounts::well_formed_token(&req.token, INVITATION_TOKEN_PREFIX) {
        return Err(invalid_token());
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    let invitation = store::lock_invitation_by_token(&mut *tx, &accounts::hash_token(&req.token))
        .await?
        .filter(|i| i.accepted_at.is_none() && i.revoked_at.is_none() && i.expires_at > now)
        .ok_or_else(invalid_token)?;
    if invitation.email != user.email {
        return Err(ApiError::Forbidden {
            code: "invitation_for_another_address",
            message: "this invitation was sent to another e-mail address: log in with that one"
                .into(),
        });
    }
    let joined = store::insert_member(
        &mut *tx,
        invitation.tenant_id,
        user.id,
        &invitation.role,
        now,
    )
    .await?;
    store::mark_invitation_accepted(&mut *tx, invitation.id, user.id, now).await?;
    let target = invitation.id.to_string();
    Audit {
        actor: &user.actor(),
        ctx: &ctx,
        at: now,
    }
    .write(
        &mut tx,
        Some(invitation.tenant_id),
        "invitation.accept",
        Some(("invitation", &target)),
        json!({ "role": invitation.role, "already_member": !joined }),
    )
    .await?;
    tx.commit().await?;
    let row = store::user_workspace(&state.db, user.id, invitation.tenant_id)
        .await?
        .ok_or(ApiError::NotFound(NO_WORKSPACE))?;
    Ok(Json(WorkspaceView::from(row)))
}
