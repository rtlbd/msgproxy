//! The operator Console (`/console/v1`): who may reach it (operators with two-factor login,
//! nobody else, not even to learn it is there), and every action with its audit record,
//! against a real PostgreSQL.

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use common::browser::*;
use common::{
    Harness, NODE, harness_with, hook_url, lists, plan, receiver, receiver_answers, remote,
};
use msgproxy::audit::Actor;
use msgproxy::ops::{self, Who};
use msgproxy::totp;

const SECRET_KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const CONSOLE_URL: &str = "https://console.example.com";
const OPERATOR: &str = "ops@example.com";
const TO: &str = "8801712345678";
const TEXT: &str = "Your one-time code is 482913. It expires in five minutes.";

fn console_toml(with_key: bool) -> String {
    let key = if with_key {
        format!("secret_key = \"{SECRET_KEY}\"\n")
    } else {
        String::new()
    };
    format!(
        "{key}{}\n[console]\nenabled = true\nurl = \"{CONSOLE_URL}\"\n",
        app_toml("")
    )
}

/// A harness with the App and the Console on, and a secret key.
async fn console(db: PgPool) -> Harness {
    harness_with(db, &console_toml(true)).await
}

/// The authenticator's code for `secret`, `offset` steps from now.
fn code(secret: &str, offset: i64) -> String {
    let bytes = totp::base32_decode(secret).unwrap();
    totp::code_at(&bytes, totp::step_at(OffsetDateTime::now_utc()) + offset)
}

/// Turns two-factor login on in the App; returns the secret. The code used is the previous
/// step's, so the current one is left for a login.
async fn enable_two_factor(h: &Harness, browser: &Browser) -> String {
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
    secret
}

fn cli() -> Actor {
    Actor::Operator {
        user: "root".into(),
    }
}

/// `msgproxy user operator grant|revoke`.
async fn set_operator(h: &Harness, email: &str, grant: bool) {
    let actor = cli();
    ops::set_operator(&h.state.db, Who::cli(&actor), email, grant)
        .await
        .unwrap();
}

/// The first step of a Console login: `(status, headers' cookie, body)`.
async fn console_password(h: &Harness, email: &str) -> (StatusCode, Option<String>, Value) {
    let (status, headers, body) = Browser::default()
        .call(
            h,
            "POST",
            "/console/v1/login",
            Some(json!({ "email": email, "password": PASSWORD })),
        )
        .await;
    (status, session_cookie(&headers), body)
}

/// Logs in to the Console with the code `offset` steps from now.
async fn console_login(h: &Harness, email: &str, secret: &str, offset: i64) -> Browser {
    let (status, cookie, body) = console_password(h, email).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["two_factor_required"], true);
    assert!(cookie.is_none());
    let (status, headers, body) = Browser::default()
        .call(
            h,
            "POST",
            "/console/v1/login/two-factor",
            Some(json!({ "challenge": body["challenge"], "code": code(secret, offset) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let set = headers.get("set-cookie").unwrap().to_str().unwrap();
    assert!(set.contains("Path=/console"), "{set}");
    Browser {
        cookie: session_cookie(&headers),
        csrf: body["csrf_token"].as_str().map(str::to_owned),
    }
}

/// An operator with two-factor login on, logged in to the Console: `(console, app, secret)`.
async fn operator(h: &Harness) -> (Browser, Browser, String) {
    let app = member(h, OPERATOR).await;
    let secret = enable_two_factor(h, &app).await;
    set_operator(h, OPERATOR, true).await;
    let console = console_login(h, OPERATOR, &secret, 0).await;
    (console, app, secret)
}

/// The latest audit record with `action`: `(tenant, actor type, actor id, target id, detail)`.
async fn last_record(
    h: &Harness,
    action: &str,
) -> (Option<Uuid>, String, Option<String>, Option<String>, Value) {
    sqlx::query_as(
        "SELECT tenant_id, actor_type, actor_id, target_id, detail FROM audit_log \
          WHERE action = $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(action)
    .fetch_optional(&h.state.db)
    .await
    .unwrap()
    .unwrap_or_else(|| panic!("no audit record {action}"))
}

/// Asserts the latest `action` was the operator's, in `tenant`'s log (or no tenant's).
async fn recorded(h: &Harness, action: &str, tenant: Option<Uuid>) -> Value {
    let operator = user_id(h, OPERATOR).await.to_string();
    let (t, actor_type, actor_id, _, detail) = last_record(h, action).await;
    assert_eq!(t, tenant, "{action}");
    assert_eq!(actor_type, "operator", "{action}");
    assert_eq!(actor_id.as_deref(), Some(operator.as_str()), "{action}");
    detail
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_else(|| panic!("no {key} in {v}"))
}

// ---- who may come in ----------------------------------------------------------------------------

#[sqlx::test]
async fn the_console_is_there_only_for_operators_with_two_factor_login(db: PgPool) {
    let h = console(db).await;

    // Nobody logged in: nothing here, not even a hint that something needs a login.
    for uri in ["/console/v1/me", "/console/v1/tenants", "/console/v1/nope"] {
        let (status, body) = Browser::default().get(&h, uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_eq!(body["error"]["code"], "not_found");
    }

    // A person of the App is no operator: the Console's login refuses them as a wrong password.
    let app = member(&h, OPERATOR).await;
    let (status, cookie, body) = console_password(&h, OPERATOR).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"]["code"], "invalid_credentials");
    assert!(cookie.is_none());
    // Their App login opens nothing here.
    let (status, _) = app.get(&h, "/console/v1/me").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // An operator without two-factor login is told to turn it on.
    set_operator(&h, OPERATOR, true).await;
    let (status, cookie, body) = console_password(&h, OPERATOR).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "two_factor_required");
    assert!(cookie.is_none());

    let secret = enable_two_factor(&h, &app).await;
    let console = console_login(&h, OPERATOR, &secret, 0).await;
    let (status, me) = console.get(&h, "/console/v1/me").await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["operator"], true);
    assert_eq!(me["user"]["email"], OPERATOR);
    assert_eq!(me["csrf_token"], console.csrf.clone().unwrap());
    recorded(&h, "operator.login", None).await;

    // The App's login and the Console's are not one another's.
    let (status, _) = app.get(&h, "/console/v1/me").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = console.get(&h, "/app/v1/me").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // Two-factor login turned off (by a reset of the database, say): every request says so.
    sqlx::query("UPDATE users SET totp_enabled_at = NULL WHERE email = $1")
        .bind(OPERATOR)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (status, body) = console.get(&h, "/console/v1/tenants").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "two_factor_required");
    sqlx::query("UPDATE users SET totp_enabled_at = now() WHERE email = $1")
        .bind(OPERATOR)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (status, _) = console.get(&h, "/console/v1/tenants").await;
    assert_eq!(status, StatusCode::OK);

    // Revoked at the CLI: the Console login ends, the App's does not.
    set_operator(&h, OPERATOR, false).await;
    let (status, _) = console.get(&h, "/console/v1/me").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = app.get(&h, "/app/v1/me").await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, _, _, detail) = last_record(&h, "user.operator_revoke").await;
    assert_eq!(detail["console_logins_ended"], 1);

    // Logging out ends the login.
    set_operator(&h, OPERATOR, true).await;
    let console = console_login(&h, OPERATOR, &secret, 1).await;
    let (status, _) = console.post(&h, "/console/v1/logout", json!({})).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = console.get(&h, "/console/v1/me").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn without_console_enabled_the_routes_do_not_exist(db: PgPool) {
    let h = harness_with(db, &app_toml("")).await;
    let (status, _, _) = console_password(&h, OPERATOR).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn changes_need_the_csrf_token_and_the_consoles_origin(db: PgPool) {
    let h = console(db).await;
    let (console, _, _) = operator(&h).await;
    let uri = format!("/console/v1/tenants/{}/suspend", h.tenant_id);

    let no_token = Browser {
        csrf: None,
        ..console.clone()
    };
    let (status, body) = no_token.post(&h, &uri, json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "csrf");

    // The App's origin is not the Console's.
    let (status, _, body) = console
        .call_with(&h, "POST", &uri, &[("origin", APP_URL)], Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "cross_origin");
    let (status, _, body) = console
        .call_with(
            &h,
            "POST",
            &uri,
            &[("origin", CONSOLE_URL)],
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tenant"]["status"], "suspended");

    // And the App keeps its own.
    let app = member(&h, "ana@example.com").await;
    let (status, _, body) = app
        .call_with(
            &h,
            "POST",
            "/app/v1/workspaces",
            &[("origin", CONSOLE_URL)],
            Some(json!({ "name": "acme-ltd" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "cross_origin");
}

// ---- reading ------------------------------------------------------------------------------------

#[sqlx::test]
async fn the_overview_operators_and_audit_log_are_read_and_reads_are_recorded(db: PgPool) {
    let h = console(db).await;
    let (console, _, _) = operator(&h).await;

    let (status, overview) = console.get(&h, "/console/v1/overview").await;
    assert_eq!(status, StatusCode::OK, "{overview}");
    assert_eq!(overview["queue"]["queued"], 0);
    assert_eq!(overview["sends"]["minutes"].as_array().unwrap().len(), 30);
    assert_eq!(overview["nodes"]["total"], 1);
    assert_eq!(overview["tenants"]["total"], 1);
    assert_eq!(overview["webhooks"]["paused"], 0);

    let (status, list) = console.get(&h, "/console/v1/operators").await;
    assert_eq!(status, StatusCode::OK);
    let operators = list["operators"].as_array().unwrap();
    assert_eq!(operators.len(), 1);
    assert_eq!(operators[0]["email"], OPERATOR);
    assert_eq!(operators[0]["two_factor_enabled"], true);

    // Each read is in the log, but left out of it unless asked for.
    let (status, page) = console.get(&h, "/console/v1/audit-logs").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let actions: Vec<&str> = page["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["action"].as_str().unwrap())
        .collect();
    assert!(actions.contains(&"operator.login"), "{actions:?}");
    assert!(actions.contains(&"user.operator_grant"), "{actions:?}");
    assert!(!actions.contains(&"console.read"), "{actions:?}");
    let (_, page) = console
        .get(&h, "/console/v1/audit-logs?reads=true&action=console.read")
        .await;
    let paths: Vec<&str> = page["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["detail"]["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"/console/v1/overview"), "{paths:?}");
    assert!(paths.contains(&"/console/v1/operators"), "{paths:?}");
    recorded(&h, "console.read", None).await;

    // Records of a tenant name it.
    let (_, page) = console
        .get(
            &h,
            &format!("/console/v1/audit-logs?tenant={}&reads=true", h.tenant_id),
        )
        .await;
    assert_eq!(page["records"], json!([]));
    console
        .post(
            &h,
            &format!("/console/v1/tenants/{}/suspend", h.tenant_id),
            json!({}),
        )
        .await;
    let (_, page) = console
        .get(
            &h,
            &format!("/console/v1/audit-logs?tenant={}", h.tenant_id),
        )
        .await;
    assert_eq!(page["records"][0]["action"], "tenant.suspend");
    assert_eq!(page["records"][0]["tenant_id"], h.tenant_id.to_string());
    assert_eq!(page["records"][0]["tenant_name"], "acme");
    assert_eq!(page["records"][0]["actor"]["type"], "operator");

    let (status, body) = console
        .get(&h, "/console/v1/audit-logs?actor_type=robot")
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _) = console.get(&h, "/console/v1/audit-logs?bogus=1").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

// ---- tenants ------------------------------------------------------------------------------------

#[sqlx::test]
async fn a_suspended_workspace_cannot_send_but_reads_and_comes_back(db: PgPool) {
    let h = console(db).await;
    let (console, _, _) = operator(&h).await;
    let owner = member(&h, "ana@example.com").await;
    let (_, ws) = create_workspace(&h, &owner, "acme-ltd").await;
    let id: Uuid = str_of(&ws, "id").parse().unwrap();
    let base = format!("/app/v1/workspaces/{id}");

    let (status, list) = console.get(&h, "/console/v1/tenants").await;
    assert_eq!(status, StatusCode::OK);
    let row = list["tenants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == ws["id"])
        .unwrap()
        .clone();
    assert_eq!(row["status"], "active");
    assert_eq!(row["members"], 1);
    assert_eq!(row["plan"], "default");

    let (status, body) = console
        .post(
            &h,
            &format!("/console/v1/tenants/{id}/suspend"),
            json!({ "reason": "invoice 2026-11 unpaid" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["changed"], true);
    assert_eq!(body["tenant"]["status_reason"], "invoice 2026-11 unpaid");
    let detail = recorded(&h, "tenant.suspend", Some(id)).await;
    assert_eq!(detail["reason"], "invoice 2026-11 unpaid");
    // Again: nothing changes, nothing is recorded.
    let (_, body) = console
        .post(&h, &format!("/console/v1/tenants/{id}/suspend"), json!({}))
        .await;
    assert_eq!(body["changed"], false);
    assert_eq!(
        h.audit_actions(Some(id))
            .await
            .iter()
            .filter(|a| *a == "tenant.suspend")
            .count(),
        1
    );

    // A test send from the App is refused as the API refuses it; reading still works.
    let (status, body) = owner
        .post(
            &h,
            &format!("{base}/messages"),
            json!({ "to": TO, "text": TEXT }),
        )
        .await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{body}");
    assert_eq!(body["error"]["code"], "payment_required");
    let (status, _) = owner.get(&h, &format!("{base}/messages")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = owner.get(&h, &format!("{base}/overview")).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = console
        .post(
            &h,
            &format!("/console/v1/tenants/{id}/reinstate"),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tenant"]["status"], "active");
    recorded(&h, "tenant.reinstate", Some(id)).await;
    let (status, body) = owner
        .post(
            &h,
            &format!("{base}/messages"),
            json!({ "to": TO, "text": TEXT }),
        )
        .await;
    assert_ne!(status, StatusCode::PAYMENT_REQUIRED, "{body}");

    // A tenant that is not there.
    let (status, _) = console
        .post(
            &h,
            &format!("/console/v1/tenants/{}/suspend", Uuid::new_v4()),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = console
        .post(
            &h,
            &format!("/console/v1/tenants/{id}/suspend"),
            json!({ "reason": "x".repeat(501) }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[sqlx::test]
async fn the_api_refuses_a_suspended_tenants_sends_with_402(db: PgPool) {
    let h = console(db).await;
    let (console, _, _) = operator(&h).await;
    let (status, _) = console
        .post(
            &h,
            &format!("/console/v1/tenants/{}/suspend", h.tenant_id),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = h.send(json!({ "to": TO, "text": TEXT })).await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{body}");
    assert_eq!(body["error"]["code"], "payment_required");
    assert_eq!(h.count("SELECT count(*) FROM messages").await, 0);
    let (status, _) = h.call("GET", "/v1/usage", Some(&h.key), &[], None).await;
    assert_eq!(status, StatusCode::OK);
}

/// A message accepted before the suspension is still sent: a client that retries it with its
/// Idempotency-Key must be told so (the original answer), not `402`, or it would believe the
/// message refused and send it again under another key.
#[sqlx::test]
async fn a_retry_of_a_message_accepted_before_the_suspension_gets_its_original_answer(db: PgPool) {
    let h = console(db).await;
    let (console, _, _) = operator(&h).await;
    let body = json!({ "to": TO, "text": TEXT });
    let key = [("idempotency-key", "order-1")];
    let (status, first) = h
        .call(
            "POST",
            "/v1/messages",
            Some(&h.key),
            &key,
            Some(body.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let (status, _) = console
        .post(
            &h,
            &format!("/console/v1/tenants/{}/suspend", h.tenant_id),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, again) = h
        .call(
            "POST",
            "/v1/messages",
            Some(&h.key),
            &key,
            Some(body.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["id"], first["id"]);
    // A new message is still refused, and nothing new was stored.
    let (status, _) = h
        .call(
            "POST",
            "/v1/messages",
            Some(&h.key),
            &[("idempotency-key", "order-2")],
            Some(body),
        )
        .await;
    assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(h.count("SELECT count(*) FROM messages").await, 1);
}

#[sqlx::test]
async fn a_tenants_plan_is_changed_and_a_suspended_tenant_deleted(db: PgPool) {
    let h = console(db).await;
    let (console, _, _) = operator(&h).await;
    let id = h.tenant_id;

    let (status, page) = console.get(&h, &format!("/console/v1/tenants/{id}")).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["tenant"]["name"], "acme");
    assert_eq!(page["keys"].as_array().unwrap().len(), 1);
    assert!(page["keys"][0]["prefix"].is_string());
    assert_eq!(page["trial"], Value::Null);
    // The read is recorded, but not in the tenant's own log: the tenant's page is not the App.
    let (t, _, _, _, detail) = last_record(&h, "console.read").await;
    assert_eq!(t, None);
    assert_eq!(detail["path"], format!("/console/v1/tenants/{id}"));

    let (status, body) = console
        .post(
            &h,
            &format!("/console/v1/tenants/{id}/plan"),
            json!({ "plan": "nope" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _) = console
        .send(&h, "PUT", "/console/v1/plans/team", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = console
        .post(
            &h,
            &format!("/console/v1/tenants/{id}/plan"),
            json!({ "plan": "team" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tenant"]["plan"], "team");
    let detail = recorded(&h, "tenant.set_plan", Some(id)).await;
    assert_eq!(detail["plan"], "team");

    // Deleting needs the tenant suspended first, and its name typed again.
    let uri = format!("/console/v1/tenants/{id}");
    let (status, body) = console
        .send(&h, "DELETE", &uri, Some(json!({ "confirm": "acme" })))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "not_suspended");
    console.post(&h, &format!("{uri}/suspend"), json!({})).await;
    let (status, body) = console
        .send(&h, "DELETE", &uri, Some(json!({ "confirm": "acme-ltd" })))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "confirmation");
    let (status, body) = console
        .send(&h, "DELETE", &uri, Some(json!({ "confirm": "acme" })))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "acme");
    assert_eq!(h.count("SELECT count(*) FROM tenants").await, 0);
    let detail = recorded(&h, "tenant.delete", None).await;
    assert_eq!(detail["name"], "acme");
    let (_, _, _, target, _) = last_record(&h, "tenant.delete").await;
    assert_eq!(target, Some(id.to_string()));
    let (status, _) = console.get(&h, &uri).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- plans --------------------------------------------------------------------------------------

#[sqlx::test]
async fn plans_are_set_and_deleted_as_the_cli_does(db: PgPool) {
    let h = console(db).await;
    let (console, _, _) = operator(&h).await;

    let (status, made) = console
        .send(
            &h,
            "PUT",
            "/console/v1/plans/team",
            Some(json!({ "messages_per_day": 1000, "max_sessions": 3 })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["messages_per_day"], 1000);
    assert_eq!(made["requests_per_minute"], Value::Null);
    recorded(&h, "plan.set", None).await;

    // Absent keeps, null removes.
    let (status, changed) = console
        .send(
            &h,
            "PUT",
            "/console/v1/plans/team",
            Some(json!({ "messages_per_day": null, "requests_per_minute": 600, "burst": 20 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["messages_per_day"], Value::Null);
    assert_eq!(changed["max_sessions"], 3);
    assert_eq!(changed["burst"], 20);

    for bad in [
        json!({ "max_queued": -1 }),
        json!({ "price": 10 }),
        json!({ "burst": "lots" }),
    ] {
        let (status, body) = console
            .send(&h, "PUT", "/console/v1/plans/team", Some(bad.clone()))
            .await;
        assert!(status.is_client_error(), "{bad}: {status} {body}");
    }
    let (status, _) = console
        .send(
            &h,
            "PUT",
            "/console/v1/plans/Not%20A%20Slug",
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (_, list) = console.get(&h, "/console/v1/plans").await;
    let names: Vec<&str> = list["plans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"team") && names.contains(&"default"),
        "{names:?}"
    );

    // A plan in use is not deleted, nor is the default.
    h.set_plan(h.tenant_id, plan("team")).await;
    let (status, body) = console
        .send(&h, "DELETE", "/console/v1/plans/team", None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, _) = console
        .send(&h, "DELETE", "/console/v1/plans/default", None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = console
        .send(&h, "DELETE", "/console/v1/plans/nope", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    msgproxy::store::set_tenant_plan(&h.state.db, h.tenant_id, "default")
        .await
        .unwrap();
    let (status, _) = console
        .send(&h, "DELETE", "/console/v1/plans/team", None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    recorded(&h, "plan.delete", None).await;
}

// ---- nodes and numbers --------------------------------------------------------------------------

#[sqlx::test]
async fn nodes_are_added_with_sealed_secrets_changed_and_removed(db: PgPool) {
    let h = console(db).await;
    let (console, _, _) = operator(&h).await;
    let other = wiremock::MockServer::start().await;
    lists(&other, vec![remote("n2-a", "ready", true)]).await;

    // The configuration file's node is changed there only.
    let (status, body) = console
        .post(
            &h,
            "/console/v1/nodes",
            json!({ "name": NODE, "base_url": other.uri(), "api_key": "k" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "configured_node");

    let (status, body) = console
        .post(
            &h,
            "/console/v1/nodes",
            json!({ "name": "node-2", "provider": "carrier-pigeon", "api_key": "k" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, added) = console
        .post(
            &h,
            "/console/v1/nodes",
            json!({ "name": "node-2", "base_url": other.uri(), "api_key": common::NODE_KEY }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    assert_eq!(added["secret_generated"], true);
    // The key is stored sealed, and neither answered nor recorded.
    assert!(!added.to_string().contains(common::NODE_KEY));
    let sealed: Vec<u8> =
        sqlx::query_scalar("SELECT api_key_sealed FROM nodes WHERE name = 'node-2'")
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert!(
        !String::from_utf8_lossy(&sealed).contains(common::NODE_KEY),
        "sealed"
    );
    let detail = recorded(&h, "node.add", None).await;
    assert!(!detail.to_string().contains(common::NODE_KEY));
    assert_eq!(detail["base_url"], other.uri());

    // This instance uses it at once.
    let (_, list) = console.get(&h, "/console/v1/nodes").await;
    assert_eq!(list["can_add"], true);
    let names: Vec<&str> = list["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 2, "{list}");
    assert!(names.contains(&"node-2"));

    let (status, again) = console
        .post(
            &h,
            "/console/v1/nodes",
            json!({ "name": "node-2", "base_url": other.uri(), "api_key": "k2" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    let (status, again) = console
        .post(
            &h,
            "/console/v1/nodes",
            json!({ "name": "node-2", "base_url": other.uri(), "api_key": "k2",
                    "replace": true, "check": false, "max_sessions": 5 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["secret_kept"], true);
    recorded(&h, "node.update", None).await;

    for (action, audited) in [
        ("disable", "node.disable"),
        ("enable", "node.enable"),
        ("reset", "node.circuit_reset"),
    ] {
        let (status, body) = console
            .post(&h, &format!("/console/v1/nodes/node-2/{action}"), json!({}))
            .await;
        assert_eq!(status, StatusCode::OK, "{action}: {body}");
        assert_eq!(body["node"]["name"], "node-2");
        recorded(&h, audited, None).await;
    }
    let (status, _) = console
        .post(&h, "/console/v1/nodes/nope/disable", json!({}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = console
        .send(&h, "DELETE", "/console/v1/nodes/node-2", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    recorded(&h, "node.remove", None).await;
    let (_, list) = console.get(&h, "/console/v1/nodes").await;
    assert_eq!(list["nodes"].as_array().unwrap().len(), 1);
}

#[sqlx::test]
async fn without_a_secret_key_no_operator_can_log_in(db: PgPool) {
    let h = harness_with(db, &console_toml(false)).await;
    // Two-factor login needs the key, and operators need two-factor login.
    member(&h, OPERATOR).await;
    set_operator(&h, OPERATOR, true).await;
    let (status, _, body) = console_password(&h, OPERATOR).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "two_factor_required");
}

#[sqlx::test]
async fn numbers_are_assigned_to_tenants_and_unassigned(db: PgPool) {
    let h = console(db).await;
    let (console, _, _) = operator(&h).await;
    h.node_lists(vec![remote("s1", "ready", true)]).await;
    h.poll().await;

    let (status, list) = console
        .get(&h, "/console/v1/sessions?unassigned=true")
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let sessions = list["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{list}");
    assert_eq!(sessions[0]["remote_id"], "s1");
    assert_eq!(list["tenants"][0]["name"], "acme");

    let (status, body) = console
        .post(
            &h,
            "/console/v1/sessions/assign",
            json!({ "node": NODE, "session": "s1", "tenant_id": Uuid::new_v4() }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = console
        .post(
            &h,
            "/console/v1/sessions/assign",
            json!({ "node": "nope", "session": "s1", "tenant_id": h.tenant_id }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = console
        .post(
            &h,
            "/console/v1/sessions/assign",
            json!({ "node": NODE, "session": "s1", "tenant_id": h.tenant_id, "pool": "Bad Pool" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, body) = console
        .post(
            &h,
            "/console/v1/sessions/assign",
            json!({ "node": NODE, "session": "s1", "tenant_id": h.tenant_id, "pool": "otp" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["pool"], "otp");
    let detail = recorded(&h, "session.assign", Some(h.tenant_id)).await;
    assert_eq!(detail["remote_id"], "s1");
    let (_, mine) = console
        .get(&h, &format!("/console/v1/sessions?tenant={}", h.tenant_id))
        .await;
    assert_eq!(mine["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(mine["sessions"][0]["pool"], "otp");

    let (status, body) = console
        .post(
            &h,
            "/console/v1/sessions/unassign",
            json!({ "node": NODE, "session": "s1" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    recorded(&h, "session.unassign", Some(h.tenant_id)).await;
    let (status, _) = console
        .post(
            &h,
            "/console/v1/sessions/unassign",
            json!({ "node": NODE, "session": "zz" }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- messages and webhooks ----------------------------------------------------------------------

#[sqlx::test]
async fn message_texts_are_shown_only_when_opened_and_that_is_recorded(db: PgPool) {
    let h = console(db).await;
    let (console, _, _) = operator(&h).await;
    h.node_lists(vec![remote("s1", "ready", true)]).await;
    h.poll().await;
    h.assign("s1", "default").await;
    let (status, sent) = h.send(json!({ "to": TO, "text": TEXT })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{sent}");
    let id = str_of(&sent, "id").to_owned();

    let (status, body) = console.get(&h, "/console/v1/messages").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, list) = console
        .get(&h, &format!("/console/v1/messages?tenant={}", h.tenant_id))
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["messages"][0]["id"], id.as_str());
    assert_eq!(list["messages"][0]["text_length"], TEXT.chars().count());
    assert!(!list.to_string().contains("482913"), "{list}");
    let (_, by_id) = console
        .get(&h, &format!("/console/v1/messages?id={id}"))
        .await;
    assert_eq!(by_id["messages"].as_array().unwrap().len(), 1);
    let (_, nothing) = console
        .get(&h, &format!("/console/v1/messages?id={}", Uuid::new_v4()))
        .await;
    assert_eq!(nothing["messages"], json!([]));

    let (status, page) = console.get(&h, &format!("/console/v1/messages/{id}")).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["tenant"]["name"], "acme");
    assert!(!page.to_string().contains("482913"), "{page}");
    assert!(
        !h.audit_actions(Some(h.tenant_id))
            .await
            .contains(&"message.text_viewed".to_owned())
    );

    // Opening the text is a change of its own: recorded in the tenant's log, then answered.
    let (status, text) = console
        .post(&h, &format!("/console/v1/messages/{id}/text"), json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(text["text"], TEXT);
    recorded(&h, "message.text_viewed", Some(h.tenant_id)).await;
    let (_, _, _, target, _) = last_record(&h, "message.text_viewed").await;
    assert_eq!(target.as_deref(), Some(id.as_str()));
    let (status, _) = console
        .post(
            &h,
            &format!("/console/v1/messages/{}/text", Uuid::new_v4()),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn failing_webhooks_are_listed_and_replayed_on_the_tenants_behalf(db: PgPool) {
    let h = console(db).await;
    let (console, _, _) = operator(&h).await;
    h.node_lists(vec![remote("s1", "ready", true)]).await;
    h.poll().await;
    h.assign("s1", "default").await;
    h.node_send_answers(
        "s1",
        200,
        json!({ "messageId": format!("true_{TO}@c.us_A1"), "timestamp": 1_764_280_000 }),
        None,
    )
    .await;
    let hook = receiver(500).await;
    h.set_webhook(&h.key.clone(), &hook_url(&hook)).await;
    h.send(json!({ "to": TO, "text": TEXT })).await;
    h.dispatch().await;
    h.deliver().await;

    let (status, list) = console.get(&h, "/console/v1/webhooks").await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let endpoints = list["endpoints"].as_array().unwrap();
    assert_eq!(endpoints.len(), 1, "{list}");
    assert_eq!(endpoints[0]["tenant_name"], "acme");
    assert!(["failing", "paused"].contains(&str_of(&endpoints[0], "state")));
    // Retried still: nothing has failed for good yet.
    assert_eq!(endpoints[0]["failed_events"], 0);

    let (status, events) = console
        .get(&h, &format!("/console/v1/tenants/{}/events", h.tenant_id))
        .await;
    assert_eq!(status, StatusCode::OK, "{events}");
    let event_id = str_of(&events["events"][0], "id").to_owned();

    receiver_answers(&hook, 200).await;
    let (status, body) = console
        .post(
            &h,
            &format!(
                "/console/v1/tenants/{}/events/{event_id}/replay",
                h.tenant_id
            ),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    recorded(&h, "event.replay", Some(h.tenant_id)).await;
    let (status, body) = console
        .post(
            &h,
            &format!("/console/v1/tenants/{}/events/replay", h.tenant_id),
            json!({ "since": "2020-01-01T00:00:00Z" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    recorded(&h, "events.replay", Some(h.tenant_id)).await;
    let (status, _) = console
        .post(
            &h,
            &format!(
                "/console/v1/tenants/{}/events/{}/replay",
                h.tenant_id,
                Uuid::new_v4()
            ),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- view as tenant -----------------------------------------------------------------------------

#[sqlx::test]
async fn viewing_as_a_tenant_is_read_only_and_shown_in_the_tenants_log(db: PgPool) {
    let h = console(db).await;
    let (console, _, _) = operator(&h).await;
    let owner = member(&h, "ana@example.com").await;
    let (_, ws) = create_workspace(&h, &owner, "acme-ltd").await;
    let id: Uuid = str_of(&ws, "id").parse().unwrap();
    let view = format!("/console/v1/view/{id}");

    let (status, got) = console.get(&h, &view).await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["name"], "acme-ltd");
    assert_eq!(got["role"], "viewer");
    for page in [
        "overview", "usage", "sessions", "messages", "inbound", "members",
    ] {
        let (status, body) = console.get(&h, &format!("{view}/{page}")).await;
        assert_eq!(status, StatusCode::OK, "{page}: {body}");
    }

    // Nothing is changed this way, and pages a viewer does not see are not there.
    let (status, _) = console
        .post(
            &h,
            &format!("{view}/messages"),
            json!({ "to": TO, "text": TEXT }),
        )
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    for page in ["keys", "webhook", "audit-logs", "messages/export"] {
        let (status, _) = console.get(&h, &format!("{view}/{page}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{page}");
    }
    let (status, _) = console
        .send(
            &h,
            "PATCH",
            &view,
            Some(json!({ "display_name": "Taken Over" })),
        )
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(h.count("SELECT count(*) FROM messages").await, 0);

    // The tenant sees every look in its own audit log, by the operator.
    let (status, log) = owner
        .get(
            &h,
            &format!("/app/v1/workspaces/{id}/audit-logs?action=tenant.view_as"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{log}");
    let records = log["records"].as_array().unwrap();
    assert!(records.len() >= 7, "{log}");
    assert_eq!(records[0]["actor"]["type"], "operator");
    assert_eq!(records[0]["actor"]["name"], OPERATOR);
    recorded(&h, "tenant.view_as", Some(id)).await;

    // An App login of the operator is no way in, and a tenant that is not there is not.
    let (status, _) = console
        .get(&h, &format!("/console/v1/view/{}", Uuid::new_v4()))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- data ---------------------------------------------------------------------------------------

#[sqlx::test]
async fn an_operator_sees_pending_deletions_and_cancels_one(db: PgPool) {
    let h = console(db).await;
    let (console, _, _) = operator(&h).await;
    let id = h.tenant_id;

    let (status, list) = console.get(&h, "/console/v1/deletions").await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["deletions"], json!([]));
    assert!(list["grace_days"].as_u64().unwrap() > 0);
    let (status, body) = console
        .send(
            &h,
            "DELETE",
            &format!("/console/v1/tenants/{id}/deletion"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "not_deleting");

    // As the owner would: the workspace is being deleted.
    let actor = cli();
    let mut tx = h.state.db.begin().await.unwrap();
    msgproxy::deletion::request(
        &mut tx,
        &h.state,
        Who::cli(&actor),
        id,
        "acme",
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let (_, list) = console.get(&h, "/console/v1/deletions").await;
    let deletions = list["deletions"].as_array().unwrap();
    assert_eq!(deletions.len(), 1, "{list}");
    assert_eq!(deletions[0]["tenant_id"], id.to_string());
    assert_eq!(deletions[0]["name"], "acme");
    assert!(deletions[0]["purge_at"].is_string());
    let (_, page) = console.get(&h, &format!("/console/v1/tenants/{id}")).await;
    assert_eq!(page["tenant"]["status"], "deleting", "{page}");
    assert!(page["deletion"]["purge_at"].is_string(), "{page}");

    // A workspace being deleted is not suspended or resumed: the deletion is cancelled first.
    let (status, body) = console
        .post(&h, &format!("/console/v1/tenants/{id}/suspend"), json!({}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "workspace_deleting");

    let (status, body) = console
        .send(
            &h,
            "DELETE",
            &format!("/console/v1/tenants/{id}/deletion"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "active");
    recorded(&h, "workspace.delete_cancel", Some(id)).await;
    let (_, list) = console.get(&h, "/console/v1/deletions").await;
    assert_eq!(list["deletions"], json!([]));
}

#[sqlx::test]
async fn a_plans_retention_is_set_in_the_console(db: PgPool) {
    let h = console(db).await;
    let (console, _, _) = operator(&h).await;

    let (status, made) = console
        .send(&h, "PUT", "/console/v1/plans/team", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["retention_days"], 90, "a new plan keeps texts 90 days");
    let (status, changed) = console
        .send(
            &h,
            "PUT",
            "/console/v1/plans/team",
            Some(json!({ "retention_days": 30 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["retention_days"], 30);
    let detail = recorded(&h, "plan.set", None).await;
    assert!(detail.to_string().contains("retention_days"), "{detail}");
    let (_, kept) = console
        .send(
            &h,
            "PUT",
            "/console/v1/plans/team",
            Some(json!({ "retention_days": null })),
        )
        .await;
    assert_eq!(
        kept["retention_days"],
        Value::Null,
        "null keeps texts forever"
    );
    for bad in [
        json!({ "retention_days": 0 }),
        json!({ "retention_days": 4000 }),
    ] {
        let (status, body) = console
            .send(&h, "PUT", "/console/v1/plans/team", Some(bad.clone()))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
    }
}

// ---- backups ------------------------------------------------------------------------------------

/// A job of the backup service, as `job` in ops/backup/msgproxy-backup records it.
async fn backup_run(h: &Harness, kind: &str, ok: bool, finished: OffsetDateTime, cluster: &str) {
    sqlx::query(
        "INSERT INTO backup_runs (kind, started_at, finished_at, ok, cluster, base_name, \
                                  dump_name, dump_bytes, detail) \
         VALUES ($1, $2, $3, $4, $5, 'base_000000010000000000000004', \
                 'msgproxy-20261216T213000Z.dump', 4096, $6)",
    )
    .bind(kind)
    .bind(finished - time::Duration::minutes(2))
    .bind(finished)
    .bind(ok)
    .bind(cluster)
    .bind((!ok).then_some("the dump failed"))
    .execute(&h.state.db)
    .await
    .unwrap();
}

fn series(text: &str, name_and_labels: &str) -> Option<f64> {
    text.lines()
        .find_map(|l| l.strip_prefix(name_and_labels)?.strip_prefix(' '))
        .map(|v| v.parse().unwrap())
}

#[sqlx::test]
async fn the_backups_page_shows_what_the_backup_service_recorded(db: PgPool) {
    let h = console(db).await;
    let (console, app, secret) = operator(&h).await;

    // Nothing set up (the test server does not archive its WAL): off, and nothing to fix.
    let (status, b) = console.get(&h, "/console/v1/backups").await;
    assert_eq!(status, StatusCode::OK, "{b}");
    assert_eq!(b["state"], "off");
    assert_eq!(b["problems"], json!([]));
    assert_eq!(b["service"], Value::Null);
    assert_eq!(b["archiver"]["mode"], "off");
    assert!(b["database_bytes"].as_i64().unwrap() > 0, "{b}");
    assert_eq!(b["runs"], json!([]));
    assert_eq!(b["window"], Value::Null);
    let (_, overview) = console.get(&h, "/console/v1/overview").await;
    assert_eq!(overview["backups"]["state"], "off");
    let metrics = msgproxy::metrics::gather(&h.state).await;
    assert_eq!(series(&metrics, "msgproxy_backup_failing"), Some(0.0));

    // What the backup service writes: how it is set up, its jobs.
    let now = OffsetDateTime::now_utc();
    sqlx::query(
        "INSERT INTO backup_service (started_at, bucket, keep_days, backup_at, verify_day, \
                                     verify_possible, heartbeat, check_ok, check_at) \
         VALUES ($1, 's3://backups/msgproxy', 7, '21:30', 7, false, true, true, $1)",
    )
    .bind(now - time::Duration::days(4))
    .execute(&h.state.db)
    .await
    .unwrap();
    let first = now - time::Duration::days(3);
    let newest = now - time::Duration::hours(20);
    backup_run(&h, "backup", true, now - time::Duration::days(12), "old").await;
    backup_run(&h, "backup", true, first, "7450").await;
    backup_run(&h, "verify", true, now - time::Duration::days(2), "7450").await;
    backup_run(&h, "backup", true, newest, "7450").await;
    backup_run(&h, "backup", false, now - time::Duration::hours(1), "7450").await;

    let (status, b) = console.get(&h, "/console/v1/backups").await;
    assert_eq!(status, StatusCode::OK, "{b}");
    // PostgreSQL does not archive, and the last backup failed.
    assert_eq!(b["state"], "failing", "{b}");
    let problems: Vec<&str> = b["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["text"].as_str().unwrap())
        .collect();
    assert!(problems[0].contains("archive_mode is off"), "{problems:?}");
    assert!(
        problems[1].starts_with("The last backup") && problems[1].ends_with("the dump failed."),
        "{problems:?}"
    );
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert_eq!(b["service"]["bucket"], "s3://backups/msgproxy");
    assert_eq!(b["service"]["verify_possible"], false);
    assert_eq!(b["last_backup"]["finished_at"], rfc3339(newest));
    assert_eq!(b["last_backup"]["dump_bytes"], 4096);
    assert_eq!(b["last_verify"]["kind"], "verify");
    // The oldest backup of the same cluster within the retention, to the newest (no WAL).
    assert_eq!(b["window"]["from"], rfc3339(first));
    assert_eq!(b["window"]["to"], rfc3339(newest));
    let runs = b["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 5);
    assert_eq!(runs[0]["ok"], false);
    assert_eq!(runs[0]["detail"], "the dump failed");
    assert_eq!(b["restored"], Value::Null);

    let (_, overview) = console.get(&h, "/console/v1/overview").await;
    assert_eq!(overview["backups"]["state"], "failing");
    assert_eq!(overview["backups"]["problems"].as_array().unwrap().len(), 2);
    assert_eq!(overview["backups"]["last_backup_at"], rfc3339(newest));
    let metrics = msgproxy::metrics::gather(&h.state).await;
    assert_eq!(series(&metrics, "msgproxy_backup_failing"), Some(1.0));
    assert_eq!(
        series(
            &metrics,
            "msgproxy_backup_last_success_timestamp_seconds{kind=\"backup\"}"
        ),
        Some(newest.unix_timestamp() as f64)
    );

    // A restore is shown with who ran `msgproxy after-restore`.
    let alice = Actor::Operator {
        user: "alice".into(),
    };
    msgproxy::restore::settle(&h.state.db, &alice, now)
        .await
        .unwrap();
    // It ended every login, the operator's too.
    let (status, _) = console.get(&h, "/console/v1/backups").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let console = console_login(&h, OPERATOR, &secret, 1).await;
    let (_, b) = console.get(&h, "/console/v1/backups").await;
    assert_eq!(b["restored"]["by"], "alice", "{b}");
    assert_eq!(b["restored"]["messages_unknown"], 0);

    // Only the Console's login reaches it, not the App's.
    let (status, _) = app.get(&h, "/console/v1/backups").await;
    assert_ne!(status, StatusCode::OK);
}

fn rfc3339(at: OffsetDateTime) -> String {
    at.replace_nanosecond(at.microsecond() * 1000)
        .unwrap()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

#[sqlx::test]
async fn a_backup_is_asked_for_once_at_a_time_and_a_restore_is_reviewed(db: PgPool) {
    let h = console(db).await;
    let (console, _, secret) = operator(&h).await;
    let sql = |q: &'static str| {
        let db = h.state.db.clone();
        async move { sqlx::query(q).execute(&db).await.unwrap() }
    };

    // Nothing would take it.
    let (status, body) = console.post(&h, "/console/v1/backups/now", json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "backups_off");

    sql(
        "INSERT INTO backup_service (started_at, bucket, keep_days, backup_at, verify_day, \
                                     verify_possible, heartbeat) \
         VALUES (now(), 's3://backups/msgproxy', 7, '21:30', 7, false, true)",
    )
    .await;
    let (status, body) = console.post(&h, "/console/v1/backups/now", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["request"]["requested_by_name"], OPERATOR);
    assert_eq!(body["request"]["started_at"], Value::Null);
    let first = body["request"]["id"].as_i64().unwrap();
    let (_, _, _, target, _) = last_record(&h, "backup.request").await;
    assert_eq!(target, Some(first.to_string()));
    recorded(&h, "backup.request", None).await;

    // One at a time, while it waits and while it runs.
    let (status, body) = console.post(&h, "/console/v1/backups/now", json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "backup_requested");
    sql("UPDATE backup_requests SET started_at = now()").await;
    let (status, _) = console.post(&h, "/console/v1/backups/now", json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, b) = console.get(&h, "/console/v1/backups").await;
    assert_eq!(b["request"]["id"], first);
    assert_eq!(b["request"]["finished_at"], Value::Null);

    // The backup service finishes it, as ops/backup/msgproxy-backup does: another may come.
    backup_run(&h, "backup", true, OffsetDateTime::now_utc(), "7450").await;
    sql(
        "UPDATE backup_requests SET finished_at = now(), ok = true, \
            run_id = (SELECT max(id) FROM backup_runs)",
    )
    .await;
    let (_, b) = console.get(&h, "/console/v1/backups").await;
    assert_eq!(b["request"]["ok"], true);
    assert_eq!(b["request"]["run_id"], b["runs"][0]["id"]);
    let (status, body) = console.post(&h, "/console/v1/backups/now", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");

    // One the backup service never takes is given up after 10 minutes.
    sql(
        "UPDATE backup_requests SET requested_at = now() - interval '11 minutes' \
         WHERE finished_at IS NULL",
    )
    .await;
    let (status, body) = console.post(&h, "/console/v1/backups/now", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let given_up: (bool, String) = sqlx::query_as(
        "SELECT ok, detail FROM backup_requests WHERE finished_at IS NOT NULL \
         ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(
        given_up,
        (false, "the backup service did not take it".into())
    );

    // A restore: nothing to review before it.
    let (status, body) = console
        .post(&h, "/console/v1/backups/restore/review", json!({}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "not_restored");
    sqlx::query(
        "INSERT INTO messages (id, tenant_id, request_hash, recipient, body, status, expires_at) \
         SELECT gen_random_uuid(), $1, '\\x00', '8801712345678', 'hi', 'queued', \
                now() + interval '1 hour' FROM generate_series(1, 2)",
    )
    .bind(h.tenant_id)
    .execute(&h.state.db)
    .await
    .unwrap();
    let restored_at = OffsetDateTime::now_utc();
    msgproxy::restore::settle(&h.state.db, &cli(), restored_at)
        .await
        .unwrap();
    let console = console_login(&h, OPERATOR, &secret, 1).await;
    let (_, b) = console.get(&h, "/console/v1/backups").await;
    let r = &b["restored"];
    assert_eq!(r["messages_unknown"], 2, "{r}");
    assert_eq!(
        r["per_tenant"],
        json!([{ "tenant_id": h.tenant_id, "name": "acme", "messages": 2 }])
    );
    assert!(r["data_until"].is_string(), "{r}");
    assert_eq!(r["backed_up_since"], false);
    assert_eq!(r["reviewed"], Value::Null);
    let (_, overview) = console.get(&h, "/console/v1/overview").await;
    assert_eq!(
        overview["backups"]["restore_to_review"],
        rfc3339(restored_at)
    );

    // restore.sh takes a backup after it; an operator goes through the checklist.
    backup_run(&h, "backup", true, OffsetDateTime::now_utc(), "7450").await;
    let (status, body) = console
        .post(&h, "/console/v1/backups/restore/review", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["restored"]["backed_up_since"], true);
    assert_eq!(body["restored"]["reviewed"]["by"], OPERATOR);
    recorded(&h, "database.restore_reviewed", None).await;
    let (_, overview) = console.get(&h, "/console/v1/overview").await;
    assert_eq!(overview["backups"]["restore_to_review"], Value::Null);
    let (status, _) = console
        .post(&h, "/console/v1/backups/restore/review", json!({}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
}
