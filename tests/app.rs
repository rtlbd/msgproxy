//! The dashboard's accounts API (`/app/v1`): sign-up, verification, login, passwords,
//! workspaces, members and invitations, against a real PostgreSQL.

mod common;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use common::{Harness, harness_with};
use msgproxy::{mail, totp};

const APP_URL: &str = "https://app.example.com";
const PASSWORD: &str = "correct horse battery";

fn app_toml(extra_app: &str) -> String {
    format!(
        r#"
        [app]
        enabled = true
        url = "{APP_URL}"
        cookie_secure = false
        attempts_per_minute = 100000
        {extra_app}

        [email]
        from = "msgproxy <no-reply@example.com>"
        log_only = true
        "#
    )
}

async fn app(db: PgPool) -> Harness {
    harness_with(db, &app_toml("")).await
}

/// A browser: the login cookie and the CSRF token it was given.
#[derive(Clone, Default)]
struct Browser {
    cookie: Option<String>,
    csrf: Option<String>,
}

impl Browser {
    async fn call(
        &self,
        h: &Harness,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(cookie) = &self.cookie {
            req = req.header("cookie", format!("theme=dark; mp_session={cookie}"));
        }
        if let Some(csrf) = &self.csrf {
            req = req.header("x-csrf-token", csrf);
        }
        let req = match body {
            Some(b) => req
                .header("content-type", "application/json")
                .body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        h.raw_full(req).await
    }

    async fn post(&self, h: &Harness, uri: &str, body: Value) -> (StatusCode, Value) {
        let (status, _, value) = self.call(h, "POST", uri, Some(body)).await;
        (status, value)
    }

    async fn get(&self, h: &Harness, uri: &str) -> (StatusCode, Value) {
        let (status, _, value) = self.call(h, "GET", uri, None).await;
        (status, value)
    }
}

/// The value of `mp_session` in a `Set-Cookie`.
fn session_cookie(headers: &HeaderMap) -> Option<String> {
    let set = headers.get("set-cookie")?.to_str().ok()?;
    let value = set.strip_prefix("mp_session=")?.split(';').next()?;
    (!value.is_empty()).then(|| value.to_owned())
}

async fn login(h: &Harness, email: &str, password: &str) -> (StatusCode, Browser, Value) {
    let (status, headers, body) = Browser::default()
        .call(
            h,
            "POST",
            "/app/v1/login",
            Some(json!({ "email": email, "password": password })),
        )
        .await;
    let browser = Browser {
        cookie: session_cookie(&headers),
        csrf: body["csrf_token"].as_str().map(str::to_owned),
    };
    (status, browser, body)
}

/// The subjects and bodies of the e-mails waiting for `to`, oldest first.
async fn emails_to(h: &Harness, to: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT subject, COALESCE(body, '') FROM outbound_emails WHERE to_address = $1 ORDER BY id",
    )
    .bind(to)
    .fetch_all(&h.state.db)
    .await
    .unwrap()
}

/// The token in the link of the latest e-mail to `to`.
async fn token_sent_to(h: &Harness, to: &str) -> String {
    let (_, body) = emails_to(h, to).await.pop().expect("an e-mail was sent");
    let start = body.find("#token=").expect("the e-mail has a link") + "#token=".len();
    body[start..].split_whitespace().next().unwrap().to_owned()
}

async fn signup(h: &Harness, email: &str) -> (StatusCode, Value) {
    Browser::default()
        .post(
            h,
            "/app/v1/signup",
            json!({ "email": email, "password": PASSWORD, "name": "Ana" }),
        )
        .await
}

/// Signs up, verifies the address and logs in.
async fn member(h: &Harness, email: &str) -> Browser {
    let (status, _) = signup(h, email).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let token = token_sent_to(h, email).await;
    let (status, body) = Browser::default()
        .post(h, "/app/v1/email/verify", json!({ "token": token }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, browser, body) = login(h, email, PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    browser
}

async fn create_workspace(h: &Harness, browser: &Browser, name: &str) -> (StatusCode, Value) {
    browser
        .post(
            h,
            "/app/v1/workspaces",
            json!({ "name": name, "display_name": "Acme Ltd" }),
        )
        .await
}

async fn user_id(h: &Harness, email: &str) -> Uuid {
    sqlx::query_scalar("SELECT id FROM users WHERE email = $1")
        .bind(email)
        .fetch_one(&h.state.db)
        .await
        .unwrap()
}

#[sqlx::test]
async fn a_person_signs_up_verifies_logs_in_and_creates_a_workspace(db: PgPool) {
    let h = app(db).await;

    let (status, body) = signup(&h, " Ana@Example.com ").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "verification_sent");
    let sent = emails_to(&h, "ana@example.com").await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "Confirm your e-mail address");
    assert!(
        sent[0]
            .1
            .contains(&format!("{APP_URL}/verify-email#token=mpt_"))
    );

    // Before verifying: logged in, but not allowed to own a workspace.
    let (status, browser, body) = login(&h, "ana@example.com", PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["email_verified"], false);
    let cookie = browser.cookie.clone().expect("a login cookie");
    assert!(cookie.starts_with("mps_"));
    let (status, body) = create_workspace(&h, &browser, "acme-ltd").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "email_not_verified");

    let token = token_sent_to(&h, "ana@example.com").await;
    let (status, body) = Browser::default()
        .post(&h, "/app/v1/email/verify", json!({ "token": token }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Used once only.
    let (status, body) = Browser::default()
        .post(&h, "/app/v1/email/verify", json!({ "token": token }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_token");

    // The same login now has a verified address.
    let (status, me) = browser.get(&h, "/app/v1/me").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["user"]["email"], "ana@example.com");
    assert_eq!(me["user"]["email_verified"], true);
    assert_eq!(me["csrf_token"], browser.csrf.clone().unwrap());
    assert_eq!(me["workspaces"], json!([]));

    let (status, ws) = create_workspace(&h, &browser, "acme-ltd").await;
    assert_eq!(status, StatusCode::CREATED, "{ws}");
    assert_eq!(ws["name"], "acme-ltd");
    assert_eq!(ws["display_name"], "Acme Ltd");
    assert_eq!(ws["role"], "owner");
    assert_eq!(ws["plan"], "default");
    let (_, me) = browser.get(&h, "/app/v1/me").await;
    assert_eq!(me["workspaces"][0]["id"], ws["id"]);

    // The workspace is a tenant like any other.
    let tenant: Uuid = ws["id"].as_str().unwrap().parse().unwrap();
    let plan: String = sqlx::query_scalar("SELECT plan FROM tenants WHERE id = $1")
        .bind(tenant)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(plan, "default");
    assert_eq!(h.audit_actions(Some(tenant)).await, ["workspace.create"]);
    let actors: Vec<String> = sqlx::query_scalar(
        "SELECT actor_type || ':' || action FROM audit_log WHERE actor_type = 'user' ORDER BY id",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert_eq!(
        actors,
        [
            "user:user.signup",
            "user:user.login",
            "user:user.email_verified",
            "user:workspace.create"
        ]
    );

    // Logging out ends the login: the old cookie is refused.
    let (status, headers, _) = browser.call(&h, "POST", "/app/v1/logout", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let cleared = headers.get("set-cookie").unwrap().to_str().unwrap();
    assert!(cleared.starts_with("mp_session=;") && cleared.contains("Max-Age=0"));
    let (status, body) = browser.get(&h, "/app/v1/me").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "not_logged_in");
}

#[sqlx::test]
async fn signing_up_with_a_taken_address_reveals_nothing_and_changes_nothing(db: PgPool) {
    let h = app(db).await;
    let (_, first) = signup(&h, "ana@example.com").await;
    let (status, second) = Browser::default()
        .post(
            &h,
            "/app/v1/signup",
            json!({ "email": "ana@example.com", "password": "another long password" }),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(first, second);

    // The owner of the address is told instead.
    let subjects: Vec<String> = emails_to(&h, "ana@example.com")
        .await
        .into_iter()
        .map(|(subject, _)| subject)
        .collect();
    assert_eq!(
        subjects,
        ["Confirm your e-mail address", "You already have an account"]
    );
    // The account keeps its password.
    assert_eq!(
        login(&h, "ana@example.com", PASSWORD).await.0,
        StatusCode::OK
    );
    assert_eq!(
        login(&h, "ana@example.com", "another long password")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test]
async fn sign_up_checks_what_it_is_given(db: PgPool) {
    let h = app(db).await;
    for (body, code) in [
        (
            json!({ "email": "nope", "password": PASSWORD }),
            "invalid_email",
        ),
        (
            json!({ "email": "ana@example.com", "password": "short" }),
            "weak_password",
        ),
        (
            json!({ "email": "ana@example.com", "password": "ana@example.com" }),
            "weak_password",
        ),
        (
            json!({ "email": "ana@example.com", "password": PASSWORD, "name": "a\u{0007}b" }),
            "invalid_name",
        ),
        (
            json!({ "email": "ana@example.com", "password": PASSWORD, "extra": 1 }),
            "invalid_body",
        ),
    ] {
        let (status, answer) = Browser::default().post(&h, "/app/v1/signup", body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert_eq!(answer["error"]["code"], code);
    }
    assert_eq!(h.count("SELECT count(*) FROM users").await, 0);
}

#[sqlx::test]
async fn sign_up_can_be_closed(db: PgPool) {
    let h = harness_with(db, &app_toml("signup = false")).await;
    let (status, answer) = signup(&h, "ana@example.com").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(answer["error"]["code"], "signup_closed");
}

#[sqlx::test]
async fn wrong_passwords_are_refused_alike_and_lock_the_account_for_a_while(db: PgPool) {
    let h = app(db).await;
    member(&h, "ana@example.com").await;

    let (status, _, unknown) = login(&h, "nobody@example.com", PASSWORD).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, wrong) = login(&h, "ana@example.com", "wrong horse battery").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        unknown, wrong,
        "an unknown address looks like a wrong password"
    );
    assert_eq!(wrong["error"]["code"], "invalid_credentials");

    for _ in 1..10 {
        assert_eq!(
            login(&h, "ana@example.com", "wrong horse battery").await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    // Ten in a row: even the right password waits now.
    let (status, _, body) = login(&h, "ana@example.com", PASSWORD).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "too_many_attempts");

    // Once the lock has passed, the right password works and the count starts again.
    sqlx::query("UPDATE users SET locked_until = $1")
        .bind(OffsetDateTime::now_utc() - time::Duration::seconds(1))
        .execute(&h.state.db)
        .await
        .unwrap();
    assert_eq!(
        login(&h, "ana@example.com", PASSWORD).await.0,
        StatusCode::OK
    );
    let failures: i32 = sqlx::query_scalar("SELECT failed_logins FROM users")
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(failures, 0);

    // A disabled account is refused, even with the right password.
    sqlx::query("UPDATE users SET disabled_at = $1")
        .bind(OffsetDateTime::now_utc())
        .execute(&h.state.db)
        .await
        .unwrap();
    let (status, _, body) = login(&h, "ana@example.com", PASSWORD).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "account_disabled");
}

#[sqlx::test]
async fn changes_need_the_csrf_token_and_the_dashboards_origin(db: PgPool) {
    let h = app(db).await;
    let browser = member(&h, "ana@example.com").await;

    let without_csrf = Browser {
        csrf: None,
        ..browser.clone()
    };
    let (status, body) = create_workspace(&h, &without_csrf, "acme").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "csrf");
    let wrong_csrf = Browser {
        csrf: Some("0".repeat(64)),
        ..browser.clone()
    };
    assert_eq!(
        create_workspace(&h, &wrong_csrf, "acme").await.0,
        StatusCode::FORBIDDEN
    );
    // Reading needs no CSRF token.
    assert_eq!(without_csrf.get(&h, "/app/v1/me").await.0, StatusCode::OK);

    // A browser on another site is refused, even with everything else right.
    let request = |origin: &str| {
        Request::builder()
            .method("POST")
            .uri("/app/v1/workspaces")
            .header(
                "cookie",
                format!("mp_session={}", browser.cookie.clone().unwrap()),
            )
            .header("x-csrf-token", browser.csrf.clone().unwrap())
            .header("origin", origin)
            .header("content-type", "application/json")
            .body(Body::from(json!({ "name": "acme-two" }).to_string()))
            .unwrap()
    };
    let (status, body) = h.raw(request("https://evil.example.com")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "cross_origin");
    let (status, body) = h.raw(request(APP_URL)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // No cookie, or a cookie that is no login.
    let (status, _) = Browser::default().get(&h, "/app/v1/me").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let forged = Browser {
        cookie: Some(format!("mps_{}", "a".repeat(64))),
        csrf: None,
    };
    assert_eq!(
        forged.get(&h, "/app/v1/me").await.0,
        StatusCode::UNAUTHORIZED
    );
    // An API key opens nothing here.
    let (status, _) = h
        .call("GET", "/app/v1/me", Some(&h.key.clone()), &[], None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A login past its expiry is refused.
    sqlx::query("UPDATE user_sessions SET expires_at = $1")
        .bind(OffsetDateTime::now_utc())
        .execute(&h.state.db)
        .await
        .unwrap();
    assert_eq!(
        browser.get(&h, "/app/v1/me").await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test]
async fn a_password_reset_ends_every_login_and_proves_the_address(db: PgPool) {
    let h = app(db).await;
    signup(&h, "ana@example.com").await;
    let (_, old_login, _) = login(&h, "ana@example.com", PASSWORD).await;

    // The same answer whether the address has an account or not.
    let (status, known) = Browser::default()
        .post(
            &h,
            "/app/v1/password/forgot",
            json!({ "email": "ana@example.com" }),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, unknown) = Browser::default()
        .post(
            &h,
            "/app/v1/password/forgot",
            json!({ "email": "nobody@example.com" }),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(known, unknown);
    assert!(emails_to(&h, "nobody@example.com").await.is_empty());
    // A second request within a minute sends nothing more.
    Browser::default()
        .post(
            &h,
            "/app/v1/password/forgot",
            json!({ "email": "ana@example.com" }),
        )
        .await;
    let resets = emails_to(&h, "ana@example.com")
        .await
        .into_iter()
        .filter(|(subject, _)| subject == "Choose a new password")
        .count();
    assert_eq!(resets, 1);

    let token = token_sent_to(&h, "ana@example.com").await;
    // A weak password is refused, and the link still works afterwards.
    let (status, body) = Browser::default()
        .post(
            &h,
            "/app/v1/password/reset",
            json!({ "token": token, "password": "short" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "weak_password");
    let (status, body) = Browser::default()
        .post(
            &h,
            "/app/v1/password/reset",
            json!({ "token": token, "password": "a brand new password" }),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = Browser::default()
        .post(
            &h,
            "/app/v1/password/reset",
            json!({ "token": token, "password": "yet another password" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    assert_eq!(
        old_login.get(&h, "/app/v1/me").await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        login(&h, "ana@example.com", PASSWORD).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, _, body) = login(&h, "ana@example.com", "a brand new password").await;
    assert_eq!(status, StatusCode::OK);
    // The link reached the inbox: the address is verified too.
    assert_eq!(body["user"]["email_verified"], true);
}

#[sqlx::test]
async fn changing_the_password_keeps_this_login_and_ends_the_others(db: PgPool) {
    let h = app(db).await;
    let here = member(&h, "ana@example.com").await;
    let (_, elsewhere, _) = login(&h, "ana@example.com", PASSWORD).await;

    let (status, body) = here
        .post(
            &h,
            "/app/v1/password/change",
            json!({ "current_password": "wrong horse battery", "new_password": "a brand new password" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "wrong_password");

    let (status, body) = here
        .post(
            &h,
            "/app/v1/password/change",
            json!({ "current_password": PASSWORD, "new_password": "a brand new password" }),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(here.get(&h, "/app/v1/me").await.0, StatusCode::OK);
    assert_eq!(
        elsewhere.get(&h, "/app/v1/me").await.0,
        StatusCode::UNAUTHORIZED
    );

    // Logging out everywhere ends this one too.
    let (_, elsewhere, _) = login(&h, "ana@example.com", "a brand new password").await;
    let (status, _, _) = here
        .call(&h, "POST", "/app/v1/logout/everywhere", None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(here.get(&h, "/app/v1/me").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        elsewhere.get(&h, "/app/v1/me").await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test]
async fn resending_the_verification_waits_a_minute(db: PgPool) {
    let h = app(db).await;
    signup(&h, "ana@example.com").await;
    let (_, browser, _) = login(&h, "ana@example.com", PASSWORD).await;
    let (status, body) = browser.post(&h, "/app/v1/email/resend", json!({})).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");

    sqlx::query("UPDATE email_tokens SET created_at = created_at - interval '2 minutes'")
        .execute(&h.state.db)
        .await
        .unwrap();
    let (status, _) = browser.post(&h, "/app/v1/email/resend", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    // Only the newest link works.
    let newest = token_sent_to(&h, "ana@example.com").await;
    let first = {
        let (_, body) = emails_to(&h, "ana@example.com").await.remove(0);
        let start = body.find("#token=").unwrap() + 7;
        body[start..].split_whitespace().next().unwrap().to_owned()
    };
    assert_ne!(first, newest);
    let (status, _) = Browser::default()
        .post(&h, "/app/v1/email/verify", json!({ "token": newest }))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = Browser::default()
        .post(&h, "/app/v1/email/verify", json!({ "token": first }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, body) = browser.post(&h, "/app/v1/email/resend", json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "already_verified");
}

#[sqlx::test]
async fn workspace_names_are_unique_slugs_and_ownership_is_limited(db: PgPool) {
    let h = app(db).await;
    let ana = member(&h, "ana@example.com").await;
    let ben = member(&h, "ben@example.com").await;

    let (status, body) = create_workspace(&h, &ana, "Not A Slug").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_name");
    assert_eq!(
        create_workspace(&h, &ana, "one").await.0,
        StatusCode::CREATED
    );
    // Taken, by anyone: here by the harness's own tenant, and by Ana.
    let (status, body) = create_workspace(&h, &ben, "acme").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "name_taken");
    assert_eq!(
        create_workspace(&h, &ben, "one").await.0,
        StatusCode::CONFLICT
    );

    assert_eq!(
        create_workspace(&h, &ana, "two").await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        create_workspace(&h, &ana, "three").await.0,
        StatusCode::CREATED
    );
    let (status, body) = create_workspace(&h, &ana, "four").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "workspace_limit");
    let (_, list) = ana.get(&h, "/app/v1/workspaces").await;
    assert_eq!(list["workspaces"].as_array().unwrap().len(), 3);
}

#[sqlx::test]
async fn members_are_invited_given_roles_and_can_leave(db: PgPool) {
    let h = app(db).await;
    let ana = member(&h, "ana@example.com").await;
    let (_, ws) = create_workspace(&h, &ana, "acme-ltd").await;
    let id = ws["id"].as_str().unwrap().to_owned();
    let base = format!("/app/v1/workspaces/{id}");

    // Somebody who is not a member does not see the workspace at all.
    let eve = member(&h, "eve@example.com").await;
    let (status, _) = eve.get(&h, &base).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = eve
        .post(
            &h,
            &format!("{base}/invitations"),
            json!({ "email": "eve@example.com", "role": "admin" }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Ana invites Ben, who has no account yet.
    let (status, invitation) = ana
        .post(
            &h,
            &format!("{base}/invitations"),
            json!({ "email": "Ben@Example.com", "role": "developer" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{invitation}");
    assert_eq!(invitation["email"], "ben@example.com");
    let (_, mail) = emails_to(&h, "ben@example.com").await.pop().unwrap();
    assert!(mail.contains("Ana (ana@example.com) invited you to the workspace Acme Ltd"));
    let invite_token = token_sent_to(&h, "ben@example.com").await;
    assert!(invite_token.starts_with("mpi_"));
    let (status, body) = ana
        .post(
            &h,
            &format!("{base}/invitations"),
            json!({ "email": "ana@example.com", "role": "viewer" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "already_member");
    let (status, body) = ana
        .post(
            &h,
            &format!("{base}/invitations"),
            json!({ "email": "x@example.com", "role": "owner" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_role");

    // Only the address it was sent to can use it.
    let (status, body) = eve
        .post(
            &h,
            "/app/v1/invitations/accept",
            json!({ "token": invite_token }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "invitation_for_another_address");

    let ben = member(&h, "ben@example.com").await;
    let (status, joined) = ben
        .post(
            &h,
            "/app/v1/invitations/accept",
            json!({ "token": invite_token }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{joined}");
    assert_eq!(joined["role"], "developer");
    let (status, _) = ben
        .post(
            &h,
            "/app/v1/invitations/accept",
            json!({ "token": invite_token }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "used once only");

    let (_, members) = ben.get(&h, &format!("{base}/members")).await;
    let roles: Vec<(String, String)> = members["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["email"].as_str().unwrap().into(),
                m["role"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(
        roles,
        [
            ("ana@example.com".to_owned(), "owner".to_owned()),
            ("ben@example.com".to_owned(), "developer".to_owned())
        ]
    );

    // A developer cannot invite or change roles.
    let (status, body) = ben
        .post(
            &h,
            &format!("{base}/invitations"),
            json!({ "email": "cy@example.com", "role": "viewer" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "role");

    // Ana makes Ben an admin; he invites Cy, then revokes it.
    let ben_id = user_id(&h, "ben@example.com").await;
    let ana_id = user_id(&h, "ana@example.com").await;
    let (status, _, _) = ana
        .call(
            &h,
            "PATCH",
            &format!("{base}/members/{ben_id}"),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, cy) = ben
        .post(
            &h,
            &format!("{base}/invitations"),
            json!({ "email": "cy@example.com", "role": "viewer" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, open) = ben.get(&h, &format!("{base}/invitations")).await;
    assert_eq!(open["invitations"].as_array().unwrap().len(), 1);
    let (status, _, _) = ben
        .call(
            &h,
            "DELETE",
            &format!("{base}/invitations/{}", cy["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, open) = ben.get(&h, &format!("{base}/invitations")).await;
    assert_eq!(open["invitations"], json!([]));
    let cy_token = token_sent_to(&h, "cy@example.com").await;
    let cy = member(&h, "cy@example.com").await;
    let (status, _) = cy
        .post(
            &h,
            "/app/v1/invitations/accept",
            json!({ "token": cy_token }),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a revoked invitation"
    );

    // An admin cannot touch the owner.
    let (status, _, body) = ben
        .call(
            &h,
            "PATCH",
            &format!("{base}/members/{ana_id}"),
            Some(json!({ "role": "viewer" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "owner");

    // Only the owner hands ownership over; then Ana is an admin and can leave.
    let (status, body) = ben
        .post(&h, &format!("{base}/owner"), json!({ "user_id": ana_id }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "role");
    let (status, _) = ana
        .post(&h, &format!("{base}/owner"), json!({ "user_id": ben_id }))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, ws) = ana.get(&h, &base).await;
    assert_eq!(ws["role"], "admin");
    let (status, _, body) = ben
        .call(&h, "DELETE", &format!("{base}/members/{ben_id}"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the owner cannot leave: {body}"
    );
    let (status, _, _) = ana
        .call(&h, "DELETE", &format!("{base}/members/{ana_id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(ana.get(&h, &base).await.0, StatusCode::NOT_FOUND);

    let tenant: Uuid = id.parse().unwrap();
    assert_eq!(
        h.audit_actions(Some(tenant)).await,
        [
            "workspace.create",
            "invitation.create",
            "invitation.accept",
            "member.role",
            "invitation.create",
            "invitation.revoke",
            "workspace.transfer",
            "member.leave"
        ]
    );
}

#[sqlx::test]
async fn e_mails_are_sent_by_the_worker_and_forgotten_once_sent(db: PgPool) {
    let h = app(db).await;
    signup(&h, "ana@example.com").await;
    assert_eq!(mail::send_once(&h.state).await.unwrap(), 1);
    let (status, body): (String, Option<String>) =
        sqlx::query_as("SELECT status, body FROM outbound_emails")
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(status, "sent");
    assert_eq!(body, None, "the link is not kept once sent");
    assert_eq!(mail::send_once(&h.state).await.unwrap(), 0);
}

#[sqlx::test]
async fn an_e_mail_the_server_refuses_is_retried_then_given_up(db: PgPool) {
    // Nothing listens on port 1: every attempt fails at once.
    let toml = app_toml("").replace("log_only = true", "smtp_url = \"smtp://127.0.0.1:1\"");
    let h = harness_with(db, &toml).await;
    signup(&h, "ana@example.com").await;
    assert_eq!(mail::send_once(&h.state).await.unwrap(), 1);
    let (status, attempts, error): (String, i32, Option<String>) =
        sqlx::query_as("SELECT status, attempts, last_error FROM outbound_emails")
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!((status.as_str(), attempts), ("pending", 1));
    assert!(error.is_some());
    // Not due again yet.
    assert_eq!(mail::send_once(&h.state).await.unwrap(), 0);

    for _ in 1..mail::MAX_ATTEMPTS {
        sqlx::query("UPDATE outbound_emails SET next_attempt_at = $1")
            .bind(OffsetDateTime::now_utc())
            .execute(&h.state.db)
            .await
            .unwrap();
        assert_eq!(mail::send_once(&h.state).await.unwrap(), 1);
    }
    let (status, body): (String, Option<String>) =
        sqlx::query_as("SELECT status, body FROM outbound_emails")
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(body, None);
}

#[sqlx::test]
async fn logins_from_one_address_are_limited(db: PgPool) {
    let h = harness_with(db, &app_toml("").replace("100000", "4")).await;
    for _ in 0..2 {
        assert_eq!(
            login(&h, "ana@example.com", PASSWORD).await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    let (status, headers, body) = Browser::default()
        .call(
            &h,
            "POST",
            "/app/v1/login",
            Some(json!({ "email": "ana@example.com", "password": PASSWORD })),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "too_many_attempts");
    assert!(headers.get("retry-after").is_some());
}

#[sqlx::test]
async fn without_app_enabled_the_routes_do_not_exist(db: PgPool) {
    let h = common::harness(db).await;
    let (status, _) = signup(&h, "ana@example.com").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = login(&h, "ana@example.com", PASSWORD).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- two-factor login ---------------------------------------------------------------------------

const SECRET_KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

/// A harness whose server has a secret key, which two-factor login needs.
async fn app_with_key(db: PgPool) -> Harness {
    harness_with(
        db,
        &format!("secret_key = \"{SECRET_KEY}\"\n{}", app_toml("")),
    )
    .await
}

/// The authenticator's code for `secret`, `offset` steps from now.
fn code(secret: &str, offset: i64) -> String {
    let bytes = totp::base32_decode(secret).unwrap();
    totp::code_at(&bytes, totp::step_at(OffsetDateTime::now_utc()) + offset)
}

/// Turns two-factor login on; returns the secret and the recovery codes.
async fn enable_two_factor(h: &Harness, browser: &Browser) -> (String, Vec<String>) {
    let (status, setup) = browser
        .post(
            h,
            "/app/v1/two-factor/setup",
            json!({ "password": PASSWORD }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{setup}");
    let secret = setup["secret"].as_str().unwrap().to_owned();
    let (status, enabled) = browser
        .post(
            h,
            "/app/v1/two-factor/enable",
            json!({ "code": code(&secret, -1) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{enabled}");
    let codes = enabled["recovery_codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap().to_owned())
        .collect();
    (secret, codes)
}

/// The first step of a login with two-factor login on: the challenge.
async fn challenge(h: &Harness, email: &str) -> String {
    let (status, browser, body) = login(h, email, PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["two_factor_required"], true);
    assert!(
        browser.cookie.is_none(),
        "no login before the second factor"
    );
    body["challenge"].as_str().unwrap().to_owned()
}

async fn second_step(h: &Harness, challenge: &str, code: &str) -> (StatusCode, Browser, Value) {
    let (status, headers, body) = Browser::default()
        .call(
            h,
            "POST",
            "/app/v1/login/two-factor",
            Some(json!({ "challenge": challenge, "code": code })),
        )
        .await;
    let browser = Browser {
        cookie: session_cookie(&headers),
        csrf: body["csrf_token"].as_str().map(str::to_owned),
    };
    (status, browser, body)
}

#[sqlx::test]
async fn two_factor_login_is_set_up_with_a_code_and_then_asked_for(db: PgPool) {
    let h = app_with_key(db).await;
    let here = member(&h, "ana@example.com").await;
    let (_, elsewhere, _) = login(&h, "ana@example.com", PASSWORD).await;

    // Setting up needs the password; the secret is stored sealed, not in clear.
    let (status, body) = here
        .post(
            &h,
            "/app/v1/two-factor/setup",
            json!({ "password": "wrong horse battery" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "wrong_password");
    let (status, setup) = here
        .post(
            &h,
            "/app/v1/two-factor/setup",
            json!({ "password": PASSWORD }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{setup}");
    let secret = setup["secret"].as_str().unwrap().to_owned();
    let uri = setup["otpauth_uri"].as_str().unwrap();
    assert!(
        uri.starts_with("otpauth://totp/msgproxy%3Aana%40example.com?"),
        "{uri}"
    );
    let stored: Vec<u8> = sqlx::query_scalar("SELECT totp_pending_sealed FROM users")
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&stored).contains(&secret));
    // Not on until confirmed: logins still need only the password.
    let (_, _, body) = login(&h, "ana@example.com", PASSWORD).await;
    assert!(body["two_factor_required"].is_null(), "{body}");

    let (status, body) = here
        .post(&h, "/app/v1/two-factor/enable", json!({ "code": "000000" }))
        .await;
    if code(&secret, 0) != "000000" && code(&secret, -1) != "000000" && code(&secret, 1) != "000000"
    {
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "invalid_code");
    }
    let (status, enabled) = here
        .post(
            &h,
            "/app/v1/two-factor/enable",
            json!({ "code": code(&secret, -1) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{enabled}");
    let recovery: Vec<String> = enabled["recovery_codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(recovery.len(), 10);
    // Every other login ended; this one stays.
    assert_eq!(
        elsewhere.get(&h, "/app/v1/me").await.0,
        StatusCode::UNAUTHORIZED
    );
    let (_, me) = here.get(&h, "/app/v1/me").await;
    assert_eq!(me["user"]["two_factor_enabled"], true);
    assert_eq!(me["recovery_codes_left"], 10);
    let (status, _) = here
        .post(
            &h,
            "/app/v1/two-factor/setup",
            json!({ "password": PASSWORD }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "already on");

    // Now a login is two steps. The code used to turn it on is not accepted again.
    let first = challenge(&h, "ana@example.com").await;
    assert!(first.starts_with("mpc_"));
    let (status, _, body) = second_step(&h, &first, &code(&secret, -1)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "invalid_code");
    let (status, browser, body) = second_step(&h, &first, &code(&secret, 0)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["two_factor_enabled"], true);
    assert!(browser.cookie.is_some());
    assert_eq!(browser.get(&h, "/app/v1/me").await.0, StatusCode::OK);
    // A challenge is used once.
    let (status, _, body) = second_step(&h, &first, &code(&secret, 1)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_challenge");

    // A recovery code works once, with or without its hyphen.
    let second = challenge(&h, "ana@example.com").await;
    let (status, _, _) =
        second_step(&h, &second, &recovery[0].to_uppercase().replace('-', "")).await;
    assert_eq!(status, StatusCode::OK);
    let third = challenge(&h, "ana@example.com").await;
    let (status, _, _) = second_step(&h, &third, &recovery[0]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, me) = browser.get(&h, "/app/v1/me").await;
    assert_eq!(me["recovery_codes_left"], 9);

    let logins: Vec<String> = sqlx::query_scalar(
        "SELECT detail->>'with' FROM audit_log WHERE action = 'user.login' ORDER BY id",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert_eq!(
        logins,
        ["password", "password", "password", "totp", "recovery_code"]
    );
}

#[sqlx::test]
async fn a_login_waiting_for_its_second_factor_allows_few_codes_and_little_time(db: PgPool) {
    let h = app_with_key(db).await;
    let browser = member(&h, "ana@example.com").await;
    let (secret, _) = enable_two_factor(&h, &browser).await;
    let wrong = if code(&secret, 0) == "123456" {
        "654321"
    } else {
        "123456"
    };

    let first = challenge(&h, "ana@example.com").await;
    for _ in 0..5 {
        let (status, _, body) = second_step(&h, &first, wrong).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], "invalid_code");
    }
    // Five wrong codes: the challenge is spent, even with the right code now.
    let (_, _, body) = second_step(&h, &first, &code(&secret, 0)).await;
    assert_eq!(body["error"]["code"], "invalid_challenge");
    // Wrong codes count as failed logins.
    let failures: i32 = sqlx::query_scalar("SELECT failed_logins FROM users")
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(failures, 5);

    // A challenge expires.
    let second = challenge(&h, "ana@example.com").await;
    sqlx::query("UPDATE login_challenges SET expires_at = $1")
        .bind(OffsetDateTime::now_utc())
        .execute(&h.state.db)
        .await
        .unwrap();
    let (_, _, body) = second_step(&h, &second, &code(&secret, 0)).await;
    assert_eq!(body["error"]["code"], "invalid_challenge");

    // Rubbish is refused before any lookup.
    let (_, _, body) = second_step(&h, "mpc_nope", &code(&secret, 0)).await;
    assert_eq!(body["error"]["code"], "invalid_challenge");
}

#[sqlx::test]
async fn two_factor_login_is_turned_off_and_codes_renewed_with_password_and_code(db: PgPool) {
    let h = app_with_key(db).await;
    let browser = member(&h, "ana@example.com").await;
    let (secret, recovery) = enable_two_factor(&h, &browser).await;

    // New recovery codes: the old ones stop working.
    let (status, body) = browser
        .post(
            &h,
            "/app/v1/two-factor/recovery-codes",
            json!({ "password": PASSWORD, "code": "abcde-fghij" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, renewed) = browser
        .post(
            &h,
            "/app/v1/two-factor/recovery-codes",
            json!({ "password": PASSWORD, "code": recovery[0] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{renewed}");
    let fresh = renewed["recovery_codes"][0].as_str().unwrap().to_owned();
    assert!(!recovery.contains(&fresh));
    let c = challenge(&h, "ana@example.com").await;
    assert_eq!(
        second_step(&h, &c, &recovery[1]).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Off: the password and a code are both needed.
    let (status, body) = browser
        .post(
            &h,
            "/app/v1/two-factor/disable",
            json!({ "password": "wrong horse battery", "code": code(&secret, 0) }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, _) = browser
        .post(
            &h,
            "/app/v1/two-factor/disable",
            json!({ "password": PASSWORD, "code": fresh }),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, me) = browser.get(&h, "/app/v1/me").await;
    assert_eq!(me["user"]["two_factor_enabled"], false);
    assert!(me["recovery_codes_left"].is_null());
    assert_eq!(h.count("SELECT count(*) FROM recovery_codes").await, 0);
    let (_, _, body) = login(&h, "ana@example.com", PASSWORD).await;
    assert!(body["two_factor_required"].is_null(), "{body}");
    let (status, body) = browser
        .post(
            &h,
            "/app/v1/two-factor/disable",
            json!({ "password": PASSWORD, "code": code(&secret, 1) }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "two_factor_disabled");

    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_log WHERE action LIKE 'user.two_factor%' \
         OR action = 'user.recovery_codes' ORDER BY id",
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert_eq!(
        actions,
        [
            "user.two_factor_enabled",
            "user.recovery_codes",
            "user.two_factor_disabled"
        ]
    );
}

#[sqlx::test]
async fn a_password_reset_leaves_two_factor_login_on(db: PgPool) {
    let h = app_with_key(db).await;
    let browser = member(&h, "ana@example.com").await;
    let (secret, _) = enable_two_factor(&h, &browser).await;
    Browser::default()
        .post(
            &h,
            "/app/v1/password/forgot",
            json!({ "email": "ana@example.com" }),
        )
        .await;
    let token = token_sent_to(&h, "ana@example.com").await;
    let (status, _) = Browser::default()
        .post(
            &h,
            "/app/v1/password/reset",
            json!({ "token": token, "password": "a brand new password" }),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // Whoever has the mailbox still needs the authenticator.
    let (_, _, body) = login(&h, "ana@example.com", "a brand new password").await;
    assert_eq!(body["two_factor_required"], true);
    let c = body["challenge"].as_str().unwrap();
    assert_eq!(
        second_step(&h, c, &code(&secret, 0)).await.0,
        StatusCode::OK
    );
}

#[sqlx::test]
async fn without_a_secret_key_two_factor_login_cannot_be_set_up(db: PgPool) {
    let h = app(db).await;
    let browser = member(&h, "ana@example.com").await;
    let (status, body) = browser
        .post(
            &h,
            "/app/v1/two-factor/setup",
            json!({ "password": PASSWORD }),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "two_factor_unavailable");
}
