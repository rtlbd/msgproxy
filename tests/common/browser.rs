//! A browser for the dashboard's API (`/app/v1`): sign-up, verification, login, and the
//! login cookie and CSRF token it keeps.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Harness, harness_with};

pub const APP_URL: &str = "https://app.example.com";
pub const PASSWORD: &str = "correct horse battery";

pub fn app_toml(extra_app: &str) -> String {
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

pub async fn app(db: PgPool) -> Harness {
    harness_with(db, &app_toml("")).await
}

/// A browser: the login cookie and the CSRF token it was given.
#[derive(Clone, Default)]
pub struct Browser {
    pub cookie: Option<String>,
    pub csrf: Option<String>,
}

impl Browser {
    pub async fn call(
        &self,
        h: &Harness,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        self.call_with(h, method, uri, &[], body).await
    }

    /// [`Browser::call`] with more request headers.
    pub async fn call_with(
        &self,
        h: &Harness,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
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

    pub async fn post(&self, h: &Harness, uri: &str, body: Value) -> (StatusCode, Value) {
        let (status, _, value) = self.call(h, "POST", uri, Some(body)).await;
        (status, value)
    }

    pub async fn get(&self, h: &Harness, uri: &str) -> (StatusCode, Value) {
        let (status, _, value) = self.call(h, "GET", uri, None).await;
        (status, value)
    }

    /// Any method, with an optional JSON body: `(status, body)`.
    pub async fn send(
        &self,
        h: &Harness,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let (status, _, value) = self.call(h, method, uri, body).await;
        (status, value)
    }
}

/// The value of `mp_session` in a `Set-Cookie`.
pub fn session_cookie(headers: &HeaderMap) -> Option<String> {
    let set = headers.get("set-cookie")?.to_str().ok()?;
    let value = set.strip_prefix("mp_session=")?.split(';').next()?;
    (!value.is_empty()).then(|| value.to_owned())
}

pub async fn login(h: &Harness, email: &str, password: &str) -> (StatusCode, Browser, Value) {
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
pub async fn emails_to(h: &Harness, to: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT subject, COALESCE(body, '') FROM outbound_emails WHERE to_address = $1 ORDER BY id",
    )
    .bind(to)
    .fetch_all(&h.state.db)
    .await
    .unwrap()
}

/// The token in the link of the latest e-mail to `to`.
pub async fn token_sent_to(h: &Harness, to: &str) -> String {
    let (_, body) = emails_to(h, to).await.pop().expect("an e-mail was sent");
    let start = body.find("#token=").expect("the e-mail has a link") + "#token=".len();
    body[start..].split_whitespace().next().unwrap().to_owned()
}

pub async fn signup(h: &Harness, email: &str) -> (StatusCode, Value) {
    Browser::default()
        .post(
            h,
            "/app/v1/signup",
            json!({ "email": email, "password": PASSWORD, "name": "Ana" }),
        )
        .await
}

/// Signs up, verifies the address and logs in.
pub async fn member(h: &Harness, email: &str) -> Browser {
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

pub async fn create_workspace(h: &Harness, browser: &Browser, name: &str) -> (StatusCode, Value) {
    browser
        .post(
            h,
            "/app/v1/workspaces",
            json!({ "name": name, "display_name": "Acme Ltd" }),
        )
        .await
}

pub async fn user_id(h: &Harness, email: &str) -> Uuid {
    sqlx::query_scalar("SELECT id FROM users WHERE email = $1")
        .bind(email)
        .fetch_one(&h.state.db)
        .await
        .unwrap()
}
