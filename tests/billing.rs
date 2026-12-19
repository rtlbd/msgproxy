//! Billing (phase 4): the trial, the subscription's states and their e-mails, suspension and
//! reinstatement, plan changes, invoices, SSLCommerz and Stripe (both entirely against
//! wiremock: valid, forged, duplicate and wrong-amount callbacks), the public pricing and the
//! Console's billing pages, against a real PostgreSQL.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;
use wiremock::matchers::{body_string_contains, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use common::browser::*;
use common::{Harness, harness_with};
use msgproxy::audit::Actor;
use msgproxy::billing;
use msgproxy::ops::{self, LimitArg, PlanChange, PriceChange, Who};
use msgproxy::{store, totp};

const SECRET_KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const CONSOLE_URL: &str = "https://console.example.com";
const OWNER: &str = "owner@example.com";
const OPERATOR: &str = "ops@example.com";
const STORE_PASSWORD: &str = "storepass-secret";
const STRIPE_KEY: &str = "sk_test_51abc";
const STRIPE_SECRET: &str = "whsec_testsecret";
const TO: &str = "8801712345678";
/// The default plan's prices: BDT 1,000.00 and USD 10.00 a month; with 15 % VAT.
const DEFAULT_BDT: i64 = 100_000;
const DEFAULT_USD: i64 = 1_000;
const DEFAULT_BDT_TOTAL: i64 = 115_000;
const DEFAULT_USD_TOTAL: i64 = 1_150;

struct Billing {
    h: Harness,
    ssl: MockServer,
    stripe: MockServer,
}

async fn billing_harness(db: PgPool, extra: &str) -> Billing {
    let ssl = MockServer::start().await;
    let stripe = MockServer::start().await;
    let toml = format!(
        r#"secret_key = "{SECRET_KEY}"
        {app}
        [console]
        enabled = true
        url = "{CONSOLE_URL}"

        [billing]
        enabled = true
        vat_percent = 15
        seller_name = "Rtl Ltd"
        seller_address = "House 1, Road 2\nDhaka"
        seller_tax_id = "000123456-0101"
        bank_transfer = "Rtl Ltd, account 123, City Bank"
        {extra}

        [billing.sslcommerz]
        store_id = "teststore"
        store_password = "{STORE_PASSWORD}"
        sandbox = true
        base_url = "{ssl}"

        [billing.stripe]
        secret_key = "{STRIPE_KEY}"
        webhook_secret = "{STRIPE_SECRET}"
        api_base = "{stripe}"
        "#,
        app = app_toml(""),
        ssl = ssl.uri(),
        stripe = stripe.uri(),
    );
    let h = harness_with(db, &toml).await;
    // Prices: none are in the code; the operator sets them.
    set_plan(
        &h,
        "default",
        &[("BDT", DEFAULT_BDT), ("USD", DEFAULT_USD)],
        true,
    )
    .await;
    set_plan(&h, "pro", &[("BDT", 300_000), ("USD", 3_000)], true).await;
    set_plan(&h, "lite", &[("BDT", 50_000), ("USD", 500)], true).await;
    set_plan(&h, "secret", &[("BDT", 1)], false).await;
    Billing { h, ssl, stripe }
}

fn cli() -> Actor {
    Actor::Operator {
        user: "root".into(),
    }
}

async fn set_plan(h: &Harness, name: &str, prices: &[(&str, i64)], public: bool) {
    let actor = cli();
    ops::set_plan(
        &h.state.db,
        Who::cli(&actor),
        name,
        &PlanChange {
            max_sessions: Some(LimitArg(Some(2))),
            public: Some(public),
            prices: prices
                .iter()
                .map(|(currency, amount)| PriceChange {
                    currency: (*currency).into(),
                    cycle: "month".into(),
                    amount: Some(*amount),
                })
                .collect(),
            ..PlanChange::default()
        },
    )
    .await
    .unwrap();
}

/// An owner with a new workspace: `(browser, workspace id)`.
async fn owner(h: &Harness) -> (Browser, Uuid) {
    let browser = member(h, OWNER).await;
    let (status, ws) = create_workspace(h, &browser, "acme-ltd").await;
    assert_eq!(status, StatusCode::CREATED, "{ws}");
    (browser, ws["id"].as_str().unwrap().parse().unwrap())
}

fn base(id: Uuid) -> String {
    format!("/app/v1/workspaces/{id}/billing")
}

async fn subscription(
    h: &Harness,
    id: Uuid,
) -> (
    String,
    Option<OffsetDateTime>,
    Option<OffsetDateTime>,
    Option<String>,
) {
    sqlx::query_as(
        "SELECT status, current_period_start, current_period_end, next_plan \
         FROM subscriptions WHERE tenant_id = $1",
    )
    .bind(id)
    .fetch_one(&h.state.db)
    .await
    .unwrap()
}

async fn tenant(h: &Harness, id: Uuid) -> (String, String) {
    sqlx::query_as("SELECT status, plan FROM tenants WHERE id = $1")
        .bind(id)
        .fetch_one(&h.state.db)
        .await
        .unwrap()
}

async fn payment_status(h: &Harness, id: &str) -> (String, Option<String>) {
    sqlx::query_as("SELECT status, detail FROM payments WHERE id = $1::uuid")
        .bind(id)
        .fetch_one(&h.state.db)
        .await
        .unwrap()
}

async fn actions(h: &Harness, tenant: Uuid) -> Vec<String> {
    sqlx::query_scalar("SELECT action FROM audit_log WHERE tenant_id = $1 ORDER BY id")
        .bind(tenant)
        .fetch_all(&h.state.db)
        .await
        .unwrap()
}

async fn subjects(h: &Harness, to: &str) -> Vec<String> {
    emails_to(h, to).await.into_iter().map(|(s, _)| s).collect()
}

/// An API key of the workspace, made in the App.
async fn api_key(h: &Harness, browser: &Browser, id: Uuid) -> String {
    let (status, key) = browser
        .post(
            h,
            &format!("/app/v1/workspaces/{id}/keys"),
            json!({ "name": "backend" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{key}");
    key["key"].as_str().unwrap().to_owned()
}

async fn send_with(h: &Harness, key: &str) -> StatusCode {
    h.call(
        "POST",
        "/v1/messages",
        Some(key),
        &[],
        Some(json!({ "to": TO, "text": "hi" })),
    )
    .await
    .0
}

async fn post_form(
    h: &Harness,
    uri: &str,
    form: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    h.raw_full(
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap(),
    )
    .await
}

// ---- trial and the state machine ----------------------------------------------------------------

#[sqlx::test]
async fn a_new_workspace_starts_on_a_trial_only_its_owner_sees_billing(db: PgPool) {
    let Billing { h, .. } = billing_harness(db, "").await;
    let (browser, id) = owner(&h).await;
    let (status, ws) = browser.get(&h, &format!("/app/v1/workspaces/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ws["billing"]["status"], "trialing", "{ws}");
    let ends = OffsetDateTime::parse(
        ws["billing"]["trial_ends_at"].as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    let days = (ends - OffsetDateTime::now_utc()).whole_hours();
    assert!(
        (13 * 24..=14 * 24).contains(&days),
        "14 days by default: {days} h"
    );

    let (status, page) = browser.get(&h, &base(id)).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["subscription"]["status"], "trialing");
    assert_eq!(page["subscription"]["plan"], "default");
    assert_eq!(page["subscription"]["currency"], "BDT");
    assert_eq!(page["due"]["total"], DEFAULT_BDT_TOTAL);
    assert_eq!(page["due"]["vat"], DEFAULT_BDT_TOTAL - DEFAULT_BDT);
    assert_eq!(page["vat_rate"], 15.0);
    let names: Vec<&str> = page["plans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["default", "lite", "pro"], "public plans only");
    assert_eq!(page["providers"].as_array().unwrap().len(), 2);
    assert!(
        page["bank_transfer"]
            .as_str()
            .unwrap()
            .contains("City Bank")
    );
    let created: Value = sqlx::query_scalar(
        "SELECT detail FROM audit_log WHERE action = 'workspace.create' AND tenant_id = $1",
    )
    .bind(id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(created["trial_days"], 14);

    // An admin is not the owner: billing is the owner's.
    let admin = member(&h, "admin@example.com").await;
    sqlx::query(
        "INSERT INTO memberships (tenant_id, user_id, role, created_at) \
         VALUES ($1, $2, 'admin', now())",
    )
    .bind(id)
    .bind(user_id(&h, "admin@example.com").await)
    .execute(&h.state.db)
    .await
    .unwrap();
    for (method, uri, body) in [
        ("GET", base(id), None),
        ("PUT", format!("{}/details", base(id)), Some(json!({}))),
        (
            "POST",
            format!("{}/plan", base(id)),
            Some(json!({ "plan": "pro" })),
        ),
        (
            "POST",
            format!("{}/cancel", base(id)),
            Some(json!({ "cancel": true })),
        ),
        (
            "POST",
            format!("{}/checkout", base(id)),
            Some(json!({ "provider": "stripe" })),
        ),
        ("GET", format!("{}/invoices", base(id)), None),
    ] {
        let (status, body) = admin.send(&h, method, &uri, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {body}");
        assert_eq!(body["error"]["code"], "role");
    }
    // Somebody else's workspace does not exist.
    let other = member(&h, "other@example.com").await;
    let (status, _) = other.get(&h, &base(id)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn without_billing_a_workspace_has_no_subscription(db: PgPool) {
    let h = harness_with(db, &app_toml("")).await;
    let (browser, id) = owner(&h).await;
    let (_, ws) = browser.get(&h, &format!("/app/v1/workspaces/{id}")).await;
    assert_eq!(ws["billing"], Value::Null);
    let (status, page) = browser.get(&h, &base(id)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["enabled"], false);
    assert_eq!(page["subscription"], Value::Null);
    let (status, body) = browser
        .post(
            &h,
            &format!("{}/checkout", base(id)),
            json!({ "provider": "stripe" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    // No provider callbacks without billing.
    let (status, _, _) = post_form(&h, "/billing/sslcommerz/ipn", &[("tran_id", "x")]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn a_trial_reminds_falls_due_is_suspended_and_a_payment_reinstates_it(db: PgPool) {
    let Billing { h, .. } = billing_harness(db, "").await;
    let (browser, id) = owner(&h).await;
    let key = api_key(&h, &browser, id).await;
    assert_eq!(send_with(&h, &key).await, StatusCode::ACCEPTED);
    let t0 = OffsetDateTime::now_utc();
    let day = time::Duration::DAY;

    assert_eq!(billing::tick(&h.state, t0 + day * 5).await.unwrap(), 0);
    // Three days before the end: one reminder.
    assert_eq!(billing::tick(&h.state, t0 + day * 12).await.unwrap(), 1);
    assert_eq!(billing::tick(&h.state, t0 + day * 12).await.unwrap(), 0);
    let mails = subjects(&h, OWNER).await;
    assert_eq!(
        mails
            .iter()
            .filter(|s| s.contains("trial of Acme Ltd ends"))
            .count(),
        1,
        "{mails:?}"
    );

    // The trial ends unpaid: past due, still sending during the grace period.
    assert_eq!(billing::tick(&h.state, t0 + day * 15).await.unwrap(), 1);
    assert_eq!(subscription(&h, id).await.0, "past_due");
    assert_eq!(tenant(&h, id).await.0, "active");
    assert_eq!(send_with(&h, &key).await, StatusCode::ACCEPTED);
    assert!(
        subjects(&h, OWNER)
            .await
            .iter()
            .any(|s| s.contains("a payment is due"))
    );
    assert_eq!(billing::tick(&h.state, t0 + day * 20).await.unwrap(), 0);

    // Seven days of grace after the trial's end: suspended, sends refused, reading works.
    assert_eq!(billing::tick(&h.state, t0 + day * 22).await.unwrap(), 1);
    assert_eq!(subscription(&h, id).await.0, "suspended");
    assert_eq!(tenant(&h, id).await.0, "suspended");
    assert_eq!(send_with(&h, &key).await, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(
        h.call("GET", "/v1/usage", Some(&key), &[], None).await.0,
        StatusCode::OK
    );
    assert!(
        subjects(&h, OWNER)
            .await
            .iter()
            .any(|s| s.contains("is suspended"))
    );
    assert_eq!(billing::tick(&h.state, t0 + day * 60).await.unwrap(), 0);
    let (status, page) = browser.get(&h, &base(id)).await;
    assert_eq!(status, StatusCode::OK, "paying still works");
    assert_eq!(page["tenant_status"], "suspended");

    // Paying (here a bank transfer an operator marks paid) makes it active again at once.
    let invoice = open_invoice(&h, &browser, id).await;
    let actor = cli();
    let paid = ops::record_bank_payment(&h.state, Who::cli(&actor), invoice, "TRX-1")
        .await
        .unwrap();
    assert_eq!(paid.status, "paid");
    let (status, start, end, _) = subscription(&h, id).await;
    assert_eq!(status, "active");
    let (start, end) = (start.unwrap(), end.unwrap());
    assert!((start - OffsetDateTime::now_utc()).abs() < time::Duration::MINUTE);
    assert_eq!(end, billing::add_months(start, 1));
    assert_eq!(tenant(&h, id).await.0, "active");
    assert_eq!(send_with(&h, &key).await, StatusCode::ACCEPTED);
    assert!(
        subjects(&h, OWNER)
            .await
            .iter()
            .any(|s| s.starts_with("Receipt for Acme Ltd"))
    );
    let log = actions(&h, id).await;
    for action in [
        "billing.trial_reminder",
        "billing.past_due",
        "billing.suspended",
        "billing.payment",
    ] {
        assert!(log.iter().any(|a| a == action), "{action}: {log:?}");
    }
    // The bank payment cannot be made twice.
    let again = ops::record_bank_payment(&h.state, Who::cli(&actor), invoice, "TRX-1").await;
    assert!(again.is_err());
}

/// The workspace's open renewal invoice, issued by starting a checkout the provider refuses
/// to open (nothing is mounted on the mock): the invoice stays open, the payment fails.
async fn open_invoice(h: &Harness, browser: &Browser, id: Uuid) -> Uuid {
    let (status, body) = browser
        .post(
            h,
            &format!("{}/checkout", base(id)),
            json!({ "provider": "sslcommerz" }),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "provider_unavailable");
    sqlx::query_scalar("SELECT id FROM invoices WHERE tenant_id = $1 AND status = 'open'")
        .bind(id)
        .fetch_one(&h.state.db)
        .await
        .unwrap()
}

#[sqlx::test]
async fn a_payment_does_not_lift_an_operators_own_suspension(db: PgPool) {
    let Billing { h, .. } = billing_harness(db, "").await;
    let (browser, id) = owner(&h).await;
    let actor = cli();
    ops::set_tenant_suspended(&h.state.db, Who::cli(&actor), id, true, Some("abuse"))
        .await
        .unwrap();
    let t0 = OffsetDateTime::now_utc();
    billing::tick(&h.state, t0 + time::Duration::days(15))
        .await
        .unwrap();
    billing::tick(&h.state, t0 + time::Duration::days(23))
        .await
        .unwrap();
    assert_eq!(subscription(&h, id).await.0, "suspended");
    let invoice = open_invoice(&h, &browser, id).await;
    ops::record_bank_payment(&h.state, Who::cli(&actor), invoice, "TRX-2")
        .await
        .unwrap();
    assert_eq!(subscription(&h, id).await.0, "active");
    assert_eq!(
        tenant(&h, id).await.0,
        "suspended",
        "the operator suspended it: only the operator reinstates it"
    );
}

#[sqlx::test]
async fn several_instances_take_each_subscription_once(db: PgPool) {
    let Billing { h, .. } = billing_harness(db, "").await;
    let (_, id) = owner(&h).await;
    let later = OffsetDateTime::now_utc() + time::Duration::days(15);
    let (a, b) = tokio::join!(
        billing::tick(&h.state, later),
        billing::tick(&h.state, later)
    );
    assert_eq!(a.unwrap() + b.unwrap(), 1);
    assert_eq!(subscription(&h, id).await.0, "past_due");
    let due: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE tenant_id = $1 AND action = 'billing.past_due'",
    )
    .bind(id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(due, 1);
}

#[sqlx::test]
async fn a_cancelled_subscription_ends_with_its_period(db: PgPool) {
    let Billing { h, .. } = billing_harness(db, "").await;
    let (browser, id) = owner(&h).await;
    let (status, body) = browser
        .post(
            &h,
            &format!("{}/cancel", base(id)),
            json!({ "cancel": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["subscription"]["cancel_at_period_end"], true);
    let t0 = OffsetDateTime::now_utc();
    // No reminder for what was cancelled.
    assert_eq!(
        billing::tick(&h.state, t0 + time::Duration::days(12))
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        billing::tick(&h.state, t0 + time::Duration::days(15))
            .await
            .unwrap(),
        1
    );
    assert_eq!(subscription(&h, id).await.0, "cancelled");
    assert_eq!(tenant(&h, id).await.0, "suspended");
    let (status, body) = browser
        .post(
            &h,
            &format!("{}/cancel", base(id)),
            json!({ "cancel": false }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(actions(&h, id).await.contains(&"billing.cancel".to_owned()));
}

// ---- SSLCommerz ---------------------------------------------------------------------------------

async fn ssl_session(ssl: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/gwprocess/v4/api.php"))
        .and(body_string_contains("store_id=teststore"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "SUCCESS", "failedreason": "", "sessionkey": "SESSKEY1",
            "GatewayPageURL": "https://sandbox.sslcommerz.com/EasyCheckOut/SESSKEY1",
        })))
        .mount(ssl)
        .await;
}

async fn ssl_validation(ssl: &MockServer, val_id: &str, answer: Value) {
    Mock::given(method("GET"))
        .and(path("/validator/api/validationserverAPI.php"))
        .and(query_param("val_id", val_id))
        .and(query_param("store_passwd", STORE_PASSWORD))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer))
        .mount(ssl)
        .await;
}

fn valid(tran_id: &str, val_id: &str, amount: &str) -> Value {
    json!({
        "status": "VALID", "tran_id": tran_id, "val_id": val_id, "amount": amount,
        "store_amount": amount, "currency": "BDT", "bank_tran_id": "BANK1",
        "risk_level": "0", "risk_title": "Safe",
    })
}

async fn validations(ssl: &MockServer) -> usize {
    ssl.received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/validator/api/validationserverAPI.php")
        .count()
}

/// Starts an SSLCommerz checkout of the next period: the payment's id.
async fn ssl_checkout(b: &Billing, browser: &Browser, id: Uuid) -> String {
    ssl_session(&b.ssl).await;
    let (status, body) = browser
        .post(
            &b.h,
            &format!("{}/checkout", base(id)),
            json!({ "provider": "sslcommerz" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["url"],
        "https://sandbox.sslcommerz.com/EasyCheckOut/SESSKEY1"
    );
    assert_eq!(body["invoice"]["total"], DEFAULT_BDT_TOTAL);
    body["payment_id"].as_str().unwrap().to_owned()
}

#[sqlx::test]
async fn sslcommerz_payments_are_validated_before_they_count(db: PgPool) {
    let b = billing_harness(db, "").await;
    let h = &b.h;
    let (browser, id) = owner(h).await;
    let pid = ssl_checkout(&b, &browser, id).await;
    // The session request carries the amount, the transaction and the callbacks.
    let sent = b.ssl.received_requests().await.unwrap();
    let session = String::from_utf8_lossy(&sent[0].body).into_owned();
    for part in [
        "total_amount=1150.00",
        "currency=BDT",
        &format!("tran_id={pid}"),
        "ipn_url=https%3A%2F%2Fapp.example.com%2Fbilling%2Fsslcommerz%2Fipn",
        "product_profile=non-physical-goods",
    ] {
        assert!(session.contains(part), "{part} in {session}");
    }
    assert_eq!(payment_status(h, &pid).await.0, "pending");

    // A forged IPN: SSLCommerz does not know the val_id. Nothing changes.
    ssl_validation(&b.ssl, "FORGED", json!({ "status": "INVALID_TRANSACTION" })).await;
    let (status, _, _) = post_form(
        h,
        "/billing/sslcommerz/ipn",
        &[
            ("tran_id", &pid),
            ("val_id", "FORGED"),
            ("status", "VALID"),
            ("amount", "1150.00"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payment_status(h, &pid).await.0, "pending");
    assert_eq!(subscription(h, id).await.0, "trialing");

    // A val_id of another transaction does not pay this one.
    ssl_validation(
        &b.ssl,
        "OTHER",
        valid(&Uuid::new_v4().to_string(), "OTHER", "1150.00"),
    )
    .await;
    post_form(
        h,
        "/billing/sslcommerz/ipn",
        &[("tran_id", &pid), ("val_id", "OTHER"), ("status", "VALID")],
    )
    .await;
    assert_eq!(payment_status(h, &pid).await.0, "pending");

    // The real one: validated, then applied with the invoice and the subscription.
    ssl_validation(&b.ssl, "VAL1", valid(&pid, "VAL1", "1150.00")).await;
    let (status, _, _) = post_form(
        h,
        "/billing/sslcommerz/ipn",
        &[("tran_id", &pid), ("val_id", "VAL1"), ("status", "VALID")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payment_status(h, &pid).await.0, "paid");
    let (status, start, end, _) = subscription(h, id).await;
    assert_eq!(status, "active");
    // Paid during the trial: the period follows the trial.
    let trial_end: OffsetDateTime =
        sqlx::query_scalar("SELECT trial_ends_at FROM subscriptions WHERE tenant_id = $1")
            .bind(id)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(start, Some(trial_end));
    assert_eq!(end, Some(billing::add_months(trial_end, 1)));
    let (inv_status, inv_start): (String, OffsetDateTime) = sqlx::query_as(
        "SELECT i.status, i.period_start FROM invoices i JOIN payments p ON p.invoice_id = i.id \
         WHERE p.id = $1::uuid",
    )
    .bind(&pid)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!((inv_status.as_str(), inv_start), ("paid", trial_end));
    let validated = validations(&b.ssl).await;

    // The same IPN again, and the browser coming back with it: nothing more happens.
    post_form(
        h,
        "/billing/sslcommerz/ipn",
        &[("tran_id", &pid), ("val_id", "VAL1"), ("status", "VALID")],
    )
    .await;
    let (status, headers, _) = post_form(
        h,
        &format!("/billing/sslcommerz/return/{pid}/success"),
        &[("tran_id", &pid), ("val_id", "VAL1"), ("status", "VALID")],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers["location"],
        format!("{APP_URL}/w/{id}/billing?payment={pid}").as_str()
    );
    assert_eq!(
        validations(&b.ssl).await,
        validated,
        "a known val_id is not asked again"
    );
    let payments: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE tenant_id = $1 AND action = 'billing.payment'",
    )
    .bind(id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(payments, 1);
    let receipts = subjects(h, OWNER)
        .await
        .into_iter()
        .filter(|s| s.starts_with("Receipt"))
        .count();
    assert_eq!(receipts, 1);
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM payment_events")
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(events, 1);

    // The receipt prints, for the owner only.
    let invoice: Uuid = sqlx::query_scalar("SELECT invoice_id FROM payments WHERE id = $1::uuid")
        .bind(&pid)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    let (status, headers, page) = browser
        .call(
            h,
            "GET",
            &format!("{}/invoices/{invoice}/print", base(id)),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    let page = page.as_str().unwrap();
    assert!(page.contains("Receipt <span>INV-000001</span>"), "{page}");
    assert!(page.contains("BDT 1,150.00"));
    assert!(page.contains("000123456-0101"));
    let stranger = member(h, "stranger@example.com").await;
    let (status, _) = stranger
        .get(h, &format!("{}/invoices/{invoice}/print", base(id)))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, css) = Browser::default()
        .call(h, "GET", "/app/v1/invoice.css", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(css.as_str().unwrap().contains("@media print"));
}

#[sqlx::test]
async fn sslcommerz_money_that_does_not_match_waits_for_an_operator(db: PgPool) {
    let b = billing_harness(db, "").await;
    let h = &b.h;
    let (browser, id) = owner(h).await;
    let pid = ssl_checkout(&b, &browser, id).await;
    // Charged less than the invoice: not applied.
    ssl_validation(&b.ssl, "CHEAP", valid(&pid, "CHEAP", "1.00")).await;
    post_form(
        h,
        "/billing/sslcommerz/ipn",
        &[("tran_id", &pid), ("val_id", "CHEAP"), ("status", "VALID")],
    )
    .await;
    let (status, detail) = payment_status(h, &pid).await;
    assert_eq!(status, "review");
    assert!(detail.unwrap().contains("1.00 BDT"));
    assert_eq!(subscription(h, id).await.0, "trialing");
    assert!(
        actions(h, id)
            .await
            .contains(&"billing.payment_review".to_owned())
    );

    // A risky transaction of the right amount waits too.
    let pid2 = {
        let (status, body) = browser
            .post(
                h,
                &format!("{}/checkout", base(id)),
                json!({ "provider": "sslcommerz" }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["payment_id"].as_str().unwrap().to_owned()
    };
    let mut risky = valid(&pid2, "RISKY", "1150.00");
    risky["risk_level"] = json!("1");
    risky["risk_title"] = json!("Card from a risky country");
    ssl_validation(&b.ssl, "RISKY", risky).await;
    post_form(
        h,
        "/billing/sslcommerz/ipn",
        &[("tran_id", &pid2), ("val_id", "RISKY"), ("status", "VALID")],
    )
    .await;
    let (status, detail) = payment_status(h, &pid2).await;
    assert_eq!(status, "review");
    assert!(detail.unwrap().contains("risky"));
    assert_eq!(subscription(h, id).await.0, "trialing");
}

#[sqlx::test]
async fn sslcommerz_failures_are_checked_with_sslcommerz(db: PgPool) {
    let b = billing_harness(db, "").await;
    let h = &b.h;
    let (browser, id) = owner(h).await;
    let pid = ssl_checkout(&b, &browser, id).await;
    // SSLCommerz knows of no attempt yet: a "fail" from a browser changes nothing.
    Mock::given(method("GET"))
        .and(path("/validator/api/merchantTransIDvalidationAPI.php"))
        .and(query_param("tran_id", pid.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "APIConnect": "DONE", "no_of_trans_found": 0, "element": [],
        })))
        .up_to_n_times(1)
        .mount(&b.ssl)
        .await;
    let (status, _, _) = post_form(h, &format!("/billing/sslcommerz/return/{pid}/fail"), &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(payment_status(h, &pid).await.0, "pending");
    // It does know of a declined attempt: failed, and the owner is told.
    Mock::given(method("GET"))
        .and(path("/validator/api/merchantTransIDvalidationAPI.php"))
        .and(query_param("tran_id", pid.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "APIConnect": "DONE", "no_of_trans_found": 1,
            "element": [{ "status": "FAILED", "tran_id": pid, "val_id": "", "amount": "1150.00" }],
        })))
        .mount(&b.ssl)
        .await;
    let (status, _, _) = post_form(
        h,
        "/billing/sslcommerz/ipn",
        &[("tran_id", &pid), ("status", "FAILED")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payment_status(h, &pid).await.0, "failed");
    let failed = subjects(h, OWNER)
        .await
        .into_iter()
        .filter(|s| s.contains("did not go through"))
        .count();
    assert_eq!(failed, 1);
    // Again: no second e-mail.
    post_form(
        h,
        "/billing/sslcommerz/ipn",
        &[("tran_id", &pid), ("status", "FAILED")],
    )
    .await;
    let again = subjects(h, OWNER)
        .await
        .into_iter()
        .filter(|s| s.contains("did not go through"))
        .count();
    assert_eq!(again, 1);
    // An IPN for a payment msgproxy does not have is answered and ignored.
    let (status, _, _) = post_form(
        h,
        "/billing/sslcommerz/ipn",
        &[
            ("tran_id", &Uuid::new_v4().to_string()),
            ("status", "VALID"),
            ("val_id", "X"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

// ---- Stripe -------------------------------------------------------------------------------------

fn stripe_signature(body: &str, at: i64, secret: &str) -> String {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("{at}.{body}").as_bytes());
    format!("t={at},v1={}", hex::encode(mac.finalize().into_bytes()))
}

async fn stripe_hook(h: &Harness, event: &Value, signature: &str) -> StatusCode {
    h.raw(
        Request::builder()
            .method("POST")
            .uri("/billing/stripe/webhook")
            .header("content-type", "application/json")
            .header("stripe-signature", signature)
            .body(Body::from(event.to_string()))
            .unwrap(),
    )
    .await
    .0
}

async fn signed_hook(h: &Harness, event: &Value) -> StatusCode {
    let at = OffsetDateTime::now_utc().unix_timestamp();
    stripe_hook(
        h,
        event,
        &stripe_signature(&event.to_string(), at, STRIPE_SECRET),
    )
    .await
}

fn completed(event: &str, session: &str, pid: &str, amount: i64, currency: &str) -> Value {
    json!({
        "id": event,
        "type": "checkout.session.completed",
        "data": { "object": {
            "id": session, "object": "checkout.session", "client_reference_id": pid,
            "payment_status": "paid", "amount_total": amount, "currency": currency,
            "payment_intent": "pi_123", "metadata": { "payment_id": pid },
        } },
    })
}

async fn stripe_session(stripe: &MockServer, session: &str) {
    Mock::given(method("POST"))
        .and(path("/v1/checkout/sessions"))
        .and(header(
            "authorization",
            format!("Bearer {STRIPE_KEY}").as_str(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": session, "object": "checkout.session",
            "url": format!("https://checkout.stripe.com/c/pay/{session}"),
        })))
        .mount(stripe)
        .await;
}

/// Switches the workspace to USD and starts a Stripe checkout: the payment's id.
async fn stripe_checkout(
    b: &Billing,
    browser: &Browser,
    id: Uuid,
    invoice: Option<&str>,
) -> String {
    let (status, body) = browser
        .send(
            &b.h,
            "PUT",
            &format!("{}/details", base(id)),
            Some(json!({ "name": "Acme Ltd", "tax_id": "BIN-42", "currency": "USD" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    stripe_session(&b.stripe, "cs_test_1").await;
    let (status, body) = browser
        .post(
            &b.h,
            &format!("{}/checkout", base(id)),
            json!({ "provider": "stripe", "invoice_id": invoice }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["url"], "https://checkout.stripe.com/c/pay/cs_test_1");
    body["payment_id"].as_str().unwrap().to_owned()
}

#[sqlx::test]
async fn stripe_webhooks_count_only_when_signed_and_once(db: PgPool) {
    let b = billing_harness(db, "").await;
    let h = &b.h;
    let (browser, id) = owner(h).await;
    let pid = stripe_checkout(&b, &browser, id, None).await;
    let sent = b.stripe.received_requests().await.unwrap();
    let request = String::from_utf8_lossy(&sent[0].body).into_owned();
    for part in [
        "mode=payment",
        &format!("client_reference_id={pid}"),
        "line_items%5B0%5D%5Bprice_data%5D%5Bcurrency%5D=usd",
        &format!("line_items%5B0%5D%5Bprice_data%5D%5Bunit_amount%5D={DEFAULT_USD_TOTAL}"),
    ] {
        assert!(request.contains(part), "{part} in {request}");
    }
    assert_eq!(
        sent[0].headers["idempotency-key"],
        format!("mp-checkout-{pid}").as_str()
    );

    let event = completed("evt_1", "cs_test_1", &pid, DEFAULT_USD_TOTAL, "usd");
    let now = OffsetDateTime::now_utc().unix_timestamp();
    // Forged: another secret, an old timestamp, no signature, a changed body.
    for signature in [
        stripe_signature(&event.to_string(), now, "whsec_forged"),
        stripe_signature(&event.to_string(), now - 600, STRIPE_SECRET),
        String::new(),
        stripe_signature(
            &completed("evt_1", "cs_test_1", &pid, 1, "usd").to_string(),
            now,
            STRIPE_SECRET,
        ),
    ] {
        assert_eq!(
            stripe_hook(h, &event, &signature).await,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(payment_status(h, &pid).await.0, "pending");

    // Signed: paid, active, receipt; the same event again changes nothing.
    assert_eq!(signed_hook(h, &event).await, StatusCode::OK);
    assert_eq!(payment_status(h, &pid).await.0, "paid");
    assert_eq!(subscription(h, id).await.0, "active");
    let stamp: (OffsetDateTime,) =
        sqlx::query_as("SELECT updated_at FROM subscriptions WHERE tenant_id = $1")
            .bind(id)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(signed_hook(h, &event).await, StatusCode::OK);
    // Another event about the same session (Stripe sends `completed` once, but a retry under
    // a new id is not a second payment).
    let other = completed("evt_2", "cs_test_1", &pid, DEFAULT_USD_TOTAL, "usd");
    assert_eq!(signed_hook(h, &other).await, StatusCode::OK);
    let after: (OffsetDateTime,) =
        sqlx::query_as("SELECT updated_at FROM subscriptions WHERE tenant_id = $1")
            .bind(id)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(stamp, after);
    let receipts = subjects(h, OWNER)
        .await
        .into_iter()
        .filter(|s| s.starts_with("Receipt"))
        .count();
    assert_eq!(receipts, 1);
    let (provider_payment,): (Option<String>,) =
        sqlx::query_as("SELECT provider_payment FROM payments WHERE id = $1::uuid")
            .bind(&pid)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(provider_payment.as_deref(), Some("pi_123"));
    // The invoice carries the buyer's details.
    let (buyer_tax,): (Option<String>,) = sqlx::query_as(
        "SELECT buyer_tax_id FROM invoices i JOIN payments p ON p.invoice_id = i.id \
         WHERE p.id = $1::uuid",
    )
    .bind(&pid)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(buyer_tax.as_deref(), Some("BIN-42"));
}

#[sqlx::test]
async fn stripe_amounts_must_match_and_expired_checkouts_are_cancelled(db: PgPool) {
    let b = billing_harness(db, "").await;
    let h = &b.h;
    let (browser, id) = owner(h).await;
    let pid = stripe_checkout(&b, &browser, id, None).await;
    // A session msgproxy did not open is ignored.
    let stray = completed("evt_0", "cs_other", &pid, DEFAULT_USD_TOTAL, "usd");
    assert_eq!(signed_hook(h, &stray).await, StatusCode::OK);
    assert_eq!(payment_status(h, &pid).await.0, "pending");
    // The wrong amount: review, not paid.
    let wrong = completed("evt_1", "cs_test_1", &pid, 5, "usd");
    assert_eq!(signed_hook(h, &wrong).await, StatusCode::OK);
    let (status, detail) = payment_status(h, &pid).await;
    assert_eq!(status, "review");
    assert!(detail.unwrap().contains("0.05 USD"));
    assert_eq!(subscription(h, id).await.0, "trialing");

    // A second checkout that expires: cancelled, no e-mail.
    let (_, body) = browser
        .post(
            h,
            &format!("{}/checkout", base(id)),
            json!({ "provider": "stripe" }),
        )
        .await;
    let pid2 = body["payment_id"].as_str().unwrap().to_owned();
    let expired = json!({
        "id": "evt_3", "type": "checkout.session.expired",
        "data": { "object": { "id": "cs_test_1", "client_reference_id": pid2,
                               "payment_status": "unpaid" } },
    });
    assert_eq!(signed_hook(h, &expired).await, StatusCode::OK);
    assert_eq!(payment_status(h, &pid2).await.0, "cancelled");
    assert!(
        !subjects(h, OWNER)
            .await
            .iter()
            .any(|s| s.contains("did not go through"))
    );
}

// ---- plan changes -------------------------------------------------------------------------------

#[sqlx::test]
async fn plans_change_at_once_after_paying_the_difference_or_at_the_periods_end(db: PgPool) {
    let b = billing_harness(db, "").await;
    let h = &b.h;
    let (browser, id) = owner(h).await;
    let plan = |body: Value| {
        let browser = browser.clone();
        async move { browser.post(h, &format!("{}/plan", base(id)), body).await }
    };
    // Not offered, or unknown.
    for name in ["secret", "nope"] {
        let (status, body) = plan(json!({ "plan": name })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], "unknown_plan");
    }
    let (status, body) = plan(json!({ "plan": "pro", "interval": "week" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = plan(json!({ "plan": "pro", "interval": "year" })).await;
    assert_eq!(status, StatusCode::CONFLICT, "no yearly price: {body}");
    assert_eq!(body["error"]["code"], "no_price");

    // During the trial: at once.
    let (status, body) = plan(json!({ "plan": "pro" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["change"], "now");
    assert_eq!(tenant(h, id).await.1, "pro");
    plan(json!({ "plan": "default" })).await;
    assert_eq!(tenant(h, id).await.1, "default");

    // Pay for a period: active on the default plan.
    let pid = stripe_checkout(&b, &browser, id, None).await;
    signed_hook(
        h,
        &completed("evt_1", "cs_test_1", &pid, DEFAULT_USD_TOTAL, "usd"),
    )
    .await;
    // Make the period run from yesterday, as if it had started then.
    sqlx::query(
        "UPDATE subscriptions SET current_period_start = $2, current_period_end = $3 \
         WHERE tenant_id = $1",
    )
    .bind(id)
    .bind(OffsetDateTime::now_utc() - time::Duration::days(1))
    .bind(OffsetDateTime::now_utc() + time::Duration::days(29))
    .execute(&h.state.db)
    .await
    .unwrap();

    // Upgrade: an invoice for the rest of the period at the difference, with VAT.
    let (status, body) = plan(json!({ "plan": "pro" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["change"], "upgrade");
    let invoice = body["invoice"].clone();
    let subtotal = invoice["subtotal"].as_i64().unwrap();
    // (3000 − 1000) × 29/30 cents, rounded up.
    assert!((1933..=1934).contains(&subtotal), "{invoice}");
    assert_eq!(invoice["kind"], "upgrade");
    assert_eq!(tenant(h, id).await.1, "default", "not before it is paid");
    let total = invoice["total"].as_i64().unwrap();
    stripe_session(&b.stripe, "cs_test_2").await;
    let (status, body) = browser
        .post(
            h,
            &format!("{}/checkout", base(id)),
            json!({ "provider": "stripe", "invoice_id": invoice["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let up = body["payment_id"].as_str().unwrap().to_owned();
    let session: String =
        sqlx::query_scalar("SELECT provider_session FROM payments WHERE id = $1::uuid")
            .bind(&up)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    signed_hook(h, &completed("evt_up", &session, &up, total, "usd")).await;
    assert_eq!(payment_status(h, &up).await.0, "paid");
    assert_eq!(tenant(h, id).await.1, "pro");
    let (_, _, end_after, _) = subscription(h, id).await;
    assert!(
        end_after.unwrap() > OffsetDateTime::now_utc() + time::Duration::days(28),
        "the period does not change"
    );

    // Downgrade: at the end of the period.
    let (status, body) = plan(json!({ "plan": "lite" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["change"], "at_period_end");
    let (_, _, end, next) = subscription(h, id).await;
    assert_eq!(next.as_deref(), Some("lite"));
    assert_eq!(tenant(h, id).await.1, "pro");
    let (_, page) = browser.get(h, &base(id)).await;
    assert_eq!(
        page["due"]["plan"], "lite",
        "the next period is invoiced at the new plan"
    );
    assert_eq!(page["due"]["subtotal"], 500);
    billing::tick(&h.state, end.unwrap() + time::Duration::SECOND)
        .await
        .unwrap();
    let (status, _, _, next) = subscription(h, id).await;
    assert_eq!((status.as_str(), next), ("past_due", None));
    assert_eq!(tenant(h, id).await.1, "lite");
    let log = actions(h, id).await;
    assert!(
        log.iter().filter(|a| *a == "billing.plan_change").count() >= 4,
        "{log:?}"
    );
}

#[sqlx::test]
async fn checkouts_and_details_are_checked(db: PgPool) {
    let b = billing_harness(db, "").await;
    let h = &b.h;
    let (browser, id) = owner(h).await;
    let checkout = |body: Value| {
        let browser = browser.clone();
        async move {
            browser
                .post(h, &format!("{}/checkout", base(id)), body)
                .await
        }
    };
    let (status, body) = checkout(json!({ "provider": "paypal" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "unknown_provider");
    // The workspace is in BDT: Stripe takes USD.
    let (status, body) = checkout(json!({ "provider": "stripe" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "wrong_currency");
    let (status, _) =
        checkout(json!({ "provider": "sslcommerz", "invoice_id": Uuid::new_v4() })).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for (body, code) in [
        (json!({ "email": "not an address" }), "invalid_email"),
        (json!({ "currency": "EUR" }), "invalid_currency"),
        (json!({ "name": "x".repeat(201) }), "invalid_details"),
        (json!({ "name": "two\nlines" }), "invalid_details"),
    ] {
        let (status, answer) = browser
            .send(h, "PUT", &format!("{}/details", base(id)), Some(body))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert_eq!(answer["error"]["code"], code);
    }
    let (status, body) = browser
        .send(
            h,
            "PUT",
            &format!("{}/details", base(id)),
            Some(json!({ "name": " Acme Ltd ", "address": "Road 1\r\nDhaka", "email": "Billing@Acme.example" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["details"]["name"], "Acme Ltd");
    assert_eq!(body["details"]["address"], "Road 1\nDhaka");
    assert_eq!(body["details"]["email"], "billing@acme.example");
    assert!(actions(h, id).await.contains(&"billing.details".to_owned()));
    // Reminders go to the billing address too.
    billing::tick(
        &h.state,
        OffsetDateTime::now_utc() + time::Duration::days(12),
    )
    .await
    .unwrap();
    assert_eq!(subjects(h, "billing@acme.example").await.len(), 1);
    // A payment of another workspace is not found.
    let (status, _) = browser
        .get(h, &format!("{}/payments/{}", base(id), Uuid::new_v4()))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- pricing ------------------------------------------------------------------------------------

#[sqlx::test]
async fn the_pricing_is_public_and_shows_only_public_plans(db: PgPool) {
    let b = billing_harness(db, "").await;
    let (status, body) = Browser::default().get(&b.h, "/app/v1/pricing").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["trial_days"], 14);
    assert_eq!(body["trial_plan"], "default");
    let plans = body["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 3);
    let pro = plans.iter().find(|p| p["name"] == "pro").unwrap();
    assert_eq!(pro["max_sessions"], 2);
    assert_eq!(
        pro["prices"],
        json!([
            { "plan": "pro", "currency": "BDT", "interval": "month", "amount": 300_000 },
            { "plan": "pro", "currency": "USD", "interval": "month", "amount": 3_000 },
        ])
    );
    assert!(!plans.iter().any(|p| p["name"] == "secret"));
}

// ---- the privacy policy and the terms -----------------------------------------------------------

#[sqlx::test]
async fn the_legal_pages_are_told_who_runs_the_service_and_how_long_what_is_kept(db: PgPool) {
    let b = billing_harness(db, "").await;
    let (status, body) = Browser::default().get(&b.h, "/app/v1/legal").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Without [legal], the invoices' seller runs the service; nobody is named to write to.
    assert_eq!(body["operator"], "Rtl Ltd");
    assert_eq!(body["address"], "House 1, Road 2\nDhaka");
    assert_eq!(body["contact_email"], Value::Null);
    assert_eq!(body["jurisdiction"], Value::Null);
    assert_eq!(body["payments"], json!(["SSLCommerz", "Stripe"]));
    assert_eq!(body["trial_days"], 14);
    assert_eq!(body["deletion_grace_days"], 7);
    assert_eq!(body["export_link_hours"], 24);
    assert_eq!(body["audit_days"], 365);
    assert_eq!(body["events_days"], 30);
    assert_eq!(body["emails_days"], 30);
    assert_eq!(
        body["backup_days"],
        Value::Null,
        "no backup service: no copies"
    );
    // Public plans only, with how long each keeps message texts (null: as long as it exists).
    store::set_plan_retention(&b.h.state.db, "pro", Some(90))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO backup_service (started_at, bucket, keep_days, backup_at, verify_day, \
                                     verify_possible, heartbeat) \
         VALUES (now(), 's3://b/p', 7, '21:30', 7, false, false)",
    )
    .execute(&b.h.state.db)
    .await
    .unwrap();
    let (_, body) = Browser::default().get(&b.h, "/app/v1/legal").await;
    let plans = body["plans"].as_array().unwrap();
    assert!(
        plans.contains(&json!({ "name": "pro", "texts_kept_days": 90 })),
        "{body}"
    );
    assert!(plans.contains(&json!({ "name": "default", "texts_kept_days": null })));
    assert!(!plans.iter().any(|p| p["name"] == "secret"));
    assert_eq!(body["backup_days"], 7);
}

#[sqlx::test]
async fn the_legal_section_names_the_operator_and_where_to_write(db: PgPool) {
    let b = billing_harness(
        db,
        "[legal]\noperator = \"Routes Bangladesh Ltd\"\n\
         contact_email = \"privacy@rtl.example\"\njurisdiction = \"Bangladesh\"\n",
    )
    .await;
    let (_, body) = Browser::default().get(&b.h, "/app/v1/legal").await;
    assert_eq!(body["operator"], "Routes Bangladesh Ltd");
    assert_eq!(
        body["address"], "House 1, Road 2\nDhaka",
        "still the seller's"
    );
    assert_eq!(body["contact_email"], "privacy@rtl.example");
    assert_eq!(body["jurisdiction"], "Bangladesh");
}

// ---- the Console --------------------------------------------------------------------------------

fn code(secret: &str, offset: i64) -> String {
    let bytes = totp::base32_decode(secret).unwrap();
    totp::code_at(&bytes, totp::step_at(OffsetDateTime::now_utc()) + offset)
}

/// An operator with two-factor login on, logged in to the Console.
async fn operator(h: &Harness) -> Browser {
    let app = member(h, OPERATOR).await;
    let (_, setup) = app
        .post(
            h,
            "/app/v1/two-factor/setup",
            json!({ "password": PASSWORD }),
        )
        .await;
    let secret = setup["secret"].as_str().unwrap().to_owned();
    let (status, _) = app
        .post(
            h,
            "/app/v1/two-factor/enable",
            json!({ "code": code(&secret, -1) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let actor = cli();
    ops::set_operator(&h.state.db, Who::cli(&actor), OPERATOR, true)
        .await
        .unwrap();
    let (_, _, first) = Browser::default()
        .call(
            h,
            "POST",
            "/console/v1/login",
            Some(json!({ "email": OPERATOR, "password": PASSWORD })),
        )
        .await;
    let (status, headers, body) = Browser::default()
        .call(
            h,
            "POST",
            "/console/v1/login/two-factor",
            Some(json!({ "challenge": first["challenge"], "code": code(&secret, 0) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    Browser {
        cookie: session_cookie(&headers),
        csrf: body["csrf_token"].as_str().map(str::to_owned),
    }
}

#[sqlx::test]
async fn operators_see_payments_and_revenue_and_mark_record_and_extend(db: PgPool) {
    let b = billing_harness(db, "").await;
    let h = &b.h;
    let (browser, id) = owner(h).await;
    let console = operator(h).await;

    // Nobody but an operator sees any of it.
    for uri in [
        "/console/v1/billing/payments",
        "/console/v1/billing/revenue",
        "/console/v1/billing/invoices",
    ] {
        let (status, _) = browser.get(h, uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }

    // A failed payment and a paid one.
    let failed_id = {
        let invoice = open_invoice(h, &browser, id).await;
        let (_, body) = console
            .post(
                h,
                &format!("/console/v1/billing/invoices/{invoice}/bank-payment"),
                json!({ "reference": "  " }),
            )
            .await;
        assert_eq!(body["error"]["code"], "invalid_reference");
        let (status, body) = console
            .post(
                h,
                &format!("/console/v1/billing/invoices/{invoice}/bank-payment"),
                json!({ "reference": "CITY-TRX-77" }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["payment"]["status"], "paid");
        assert_eq!(body["payment"]["provider"], "bank");
        let (status, body) = console
            .post(
                h,
                &format!("/console/v1/billing/invoices/{invoice}/bank-payment"),
                json!({ "reference": "CITY-TRX-77" }),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "invoice_not_open");
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM payments WHERE status = 'failed'")
            .fetch_one(&h.state.db)
            .await
            .unwrap()
    };
    assert_eq!(subscription(h, id).await.0, "active");
    let (_, record) = sqlx::query_as::<_, (String, Value)>(
        "SELECT actor_type, detail FROM audit_log WHERE action = 'billing.payment' AND tenant_id = $1",
    )
    .bind(id)
    .fetch_one(&h.state.db)
    .await
    .map(|(t, d)| (assert_eq!(t, "operator"), d))
    .unwrap();
    assert_eq!(record["provider"], "bank");

    let (status, list) = console.get(h, "/console/v1/billing/payments").await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["payments"].as_array().unwrap().len(), 2);
    assert_eq!(list["payments"][0]["tenant"]["name"], "acme-ltd");
    let (_, failed) = console
        .get(h, "/console/v1/billing/payments?status=failed")
        .await;
    assert_eq!(failed["payments"].as_array().unwrap().len(), 1);
    assert_eq!(failed["payments"][0]["id"], failed_id.to_string());
    let (status, _) = console
        .get(h, "/console/v1/billing/payments?status=lost")
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, one) = console.get(h, "/console/v1/billing/payments?limit=1").await;
    assert_eq!(one["payments"].as_array().unwrap().len(), 1);
    let (_, two) = console
        .get(
            h,
            &format!(
                "/console/v1/billing/payments?limit=1&before={}",
                one["next_before"].as_str().unwrap()
            ),
        )
        .await;
    assert_eq!(two["payments"].as_array().unwrap().len(), 1);
    assert_ne!(two["payments"][0]["id"], one["payments"][0]["id"]);
    assert_eq!(two["next_before"], Value::Null);

    // Refunds are recorded, never more than was paid.
    let paid_id = list["payments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["status"] == "paid")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let refunds = format!("/console/v1/billing/payments/{paid_id}/refunds");
    let (status, body) = console
        .post(h, &refunds, json!({ "amount": DEFAULT_BDT_TOTAL + 1 }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = console
        .post(
            h,
            &refunds,
            json!({ "amount": 15_000, "reason": "goodwill" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["payment"]["refunded"], 15_000);
    let (status, _) = console
        .post(
            h,
            &format!("/console/v1/billing/payments/{failed_id}/refunds"),
            json!({ "amount": 1 }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, revenue) = console.get(h, "/console/v1/billing/revenue").await;
    assert_eq!(status, StatusCode::OK, "{revenue}");
    let month = &revenue["months"][0];
    assert_eq!(month["currency"], "BDT");
    assert_eq!(month["gross"], DEFAULT_BDT_TOTAL);
    assert_eq!(month["refunds"], 15_000);
    assert_eq!(month["net"], DEFAULT_BDT_TOTAL - 15_000);
    assert_eq!(month["payments"], 1);

    // Invoices, and the tenant's page.
    let (_, invoices) = console
        .get(h, &format!("/console/v1/billing/invoices?tenant={id}"))
        .await;
    let invoice_id = invoices["invoices"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(invoices["invoices"][0]["tenant"]["name"], "acme-ltd");
    let (status, page) = console
        .call(
            h,
            "GET",
            &format!("/console/v1/billing/invoices/{invoice_id}/print"),
            None,
        )
        .await
        .into_status_and_body();
    assert_eq!(status, StatusCode::OK);
    assert!(page.as_str().unwrap().contains("/console/v1/invoice.css"));
    let (_, tenant_page) = console.get(h, &format!("/console/v1/tenants/{id}")).await;
    assert_eq!(tenant_page["billing"]["subscription"]["status"], "active");
    assert_eq!(
        tenant_page["trial"],
        Value::Null,
        "paid: no trial to extend"
    );
    let (_, tenants) = console.get(h, "/console/v1/tenants").await;
    let ours = tenants["tenants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id.to_string())
        .unwrap();
    assert_eq!(ours["billing_status"], "active");
    let (status, body) = console
        .post(
            h,
            &format!("/console/v1/tenants/{id}/trial"),
            json!({ "days": 7 }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "no_trial");
}

trait IntoStatusAndBody {
    fn into_status_and_body(self) -> (StatusCode, Value);
}

impl IntoStatusAndBody for (StatusCode, axum::http::HeaderMap, Value) {
    fn into_status_and_body(self) -> (StatusCode, Value) {
        (self.0, self.2)
    }
}

#[sqlx::test]
async fn operators_extend_trials_accept_reviewed_payments_and_price_plans(db: PgPool) {
    let b = billing_harness(db, "").await;
    let h = &b.h;
    let (browser, id) = owner(h).await;
    let console = operator(h).await;

    // A trial that ended and was suspended: extended, and the suspension lifted.
    let t0 = OffsetDateTime::now_utc();
    billing::tick(&h.state, t0 + time::Duration::days(15))
        .await
        .unwrap();
    billing::tick(&h.state, t0 + time::Duration::days(23))
        .await
        .unwrap();
    assert_eq!(tenant(h, id).await.0, "suspended");
    let (_, page) = console.get(h, &format!("/console/v1/tenants/{id}")).await;
    assert_eq!(page["trial"]["extendable"], true);
    for days in [0, 366] {
        let (status, _) = console
            .post(
                h,
                &format!("/console/v1/tenants/{id}/trial"),
                json!({ "days": days }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let (status, body) = console
        .post(
            h,
            &format!("/console/v1/tenants/{id}/trial"),
            json!({ "days": 7 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["subscription"]["status"], "trialing");
    assert_eq!(tenant(h, id).await.0, "active");
    assert!(
        actions(h, id)
            .await
            .contains(&"billing.trial_extended".to_owned())
    );

    // A payment in review (a wrong amount from SSLCommerz) is accepted by an operator.
    let pid = ssl_checkout(&b, &browser, id).await;
    ssl_validation(&b.ssl, "LOW", valid(&pid, "LOW", "1000.00")).await;
    post_form(
        h,
        "/billing/sslcommerz/ipn",
        &[("tran_id", &pid), ("val_id", "LOW"), ("status", "VALID")],
    )
    .await;
    assert_eq!(payment_status(h, &pid).await.0, "review");
    let (_, review) = console
        .get(h, "/console/v1/billing/payments?status=review")
        .await;
    assert_eq!(review["payments"][0]["id"], pid.as_str());
    let (status, body) = console
        .post(
            h,
            &format!("/console/v1/billing/payments/{pid}/accept"),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["payment"]["status"], "paid");
    assert_eq!(subscription(h, id).await.0, "active");
    let (status, _) = console
        .post(
            h,
            &format!("/console/v1/billing/payments/{pid}/accept"),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Plans: prices and the public flag through the Console.
    let (status, body) = console
        .send(
            h,
            "PUT",
            "/console/v1/plans/team",
            Some(json!({
                "max_sessions": 5, "public": true,
                "prices": [
                    { "currency": "BDT", "interval": "month", "amount": 250_000 },
                    { "currency": "USD", "interval": "year", "amount": 25_000 },
                ],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["public"], true);
    assert_eq!(body["prices"].as_array().unwrap().len(), 2);
    let (status, body) = console
        .send(
            h,
            "PUT",
            "/console/v1/plans/team",
            Some(json!({ "prices": [{ "currency": "USD", "interval": "year", "amount": null }] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["prices"].as_array().unwrap().len(),
        1,
        "removed, the other kept"
    );
    assert_eq!(body["public"], true, "kept");
    for prices in [
        json!([{ "currency": "EUR", "interval": "month", "amount": 1 }]),
        json!([{ "currency": "BDT", "interval": "week", "amount": 1 }]),
        json!([{ "currency": "BDT", "interval": "month", "amount": -1 }]),
    ] {
        let (status, body) = console
            .send(
                h,
                "PUT",
                "/console/v1/plans/team",
                Some(json!({ "prices": prices })),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    let (_, plans) = console.get(h, "/console/v1/plans").await;
    let team = plans["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "team")
        .unwrap();
    assert_eq!(team["prices"][0]["amount"], 250_000);
}

#[test]
fn prices_on_the_command_line_are_in_the_currencys_unit() {
    let p = ops::parse_price("bdt:Month:1500.5").unwrap();
    assert_eq!(
        p,
        PriceChange {
            currency: "BDT".into(),
            cycle: "month".into(),
            amount: Some(150_050),
        }
    );
    assert_eq!(ops::parse_price("USD:year:none").unwrap().amount, None);
    for bad in [
        "BDT:month",
        "EUR:month:1",
        "BDT:week:1",
        "BDT:month:1.234",
        "BDT:month:-1",
        "a:b:c:d",
    ] {
        assert!(ops::parse_price(bad).is_err(), "{bad}");
    }
}

#[sqlx::test]
async fn a_bank_transfer_starts_with_an_invoice_the_owner_asks_for(db: PgPool) {
    let b = billing_harness(db, "").await;
    let h = &b.h;
    let (browser, id) = owner(h).await;
    let uri = format!("{}/invoice", base(id));
    let (status, body) = browser.post(h, &uri, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let invoice = &body["invoice"];
    assert_eq!(invoice["status"], "open");
    assert_eq!(invoice["kind"], "renewal");
    assert_eq!(invoice["total"], DEFAULT_BDT_TOTAL);
    assert_eq!(invoice["number"], "INV-000001");
    // Asked again: the same invoice, audited once.
    let (_, again) = browser.post(h, &uri, json!({})).await;
    assert_eq!(again["invoice"]["id"], invoice["id"]);
    let issued = actions(h, id)
        .await
        .into_iter()
        .filter(|a| a == "billing.invoice")
        .count();
    assert_eq!(issued, 1);
    // The owner's only.
    let stranger = member(h, "stranger@example.com").await;
    let (status, _) = stranger.post(h, &uri, json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // An operator marks it paid.
    let console = operator(h).await;
    let (status, body) = console
        .post(
            h,
            &format!(
                "/console/v1/billing/invoices/{}/bank-payment",
                invoice["id"].as_str().unwrap()
            ),
            json!({ "reference": "INV-000001" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(subscription(h, id).await.0, "active");
}

// ---- review fixes -------------------------------------------------------------------------------

/// Pays the workspace's next period by a bank transfer an operator marks paid.
async fn pay_by_bank(h: &Harness, browser: &Browser, id: Uuid, reference: &str) {
    let invoice = open_invoice(h, browser, id).await;
    let actor = cli();
    let paid = ops::record_bank_payment(&h.state, Who::cli(&actor), invoice, reference)
        .await
        .unwrap();
    assert_eq!(paid.status, "paid");
}

#[sqlx::test]
async fn a_cheaper_plan_paid_in_advance_starts_with_the_period_it_paid_for(db: PgPool) {
    let Billing { h, .. } = billing_harness(db, "").await;
    let (browser, id) = owner(&h).await;
    // Paid during the trial: the period follows the trial.
    pay_by_bank(&h, &browser, id, "TRX-1").await;
    let (status, _, first_end, _) = subscription(&h, id).await;
    assert_eq!(status, "active");
    let first_end = first_end.unwrap();
    assert_eq!(tenant(&h, id).await.1, "default");

    // A cheaper plan for the next period, which is paid at once, in advance.
    let (status, body) = browser
        .post(&h, &format!("{}/plan", base(id)), json!({ "plan": "lite" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["change"], "at_period_end");
    pay_by_bank(&h, &browser, id, "TRX-2").await;
    let paid: (String, i64) = sqlx::query_as(
        "SELECT plan, subtotal FROM invoices WHERE tenant_id = $1 AND status = 'paid' \
         ORDER BY number DESC LIMIT 1",
    )
    .bind(id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(paid, ("lite".to_owned(), 50_000));
    assert_eq!(tenant(&h, id).await.1, "default", "the paid period runs on");

    // Another plan change would undo what was paid for.
    let (status, body) = browser
        .post(
            &h,
            &format!("{}/plan", base(id)),
            json!({ "plan": "default" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "plan_change_pending");

    billing::tick(&h.state, first_end - time::Duration::SECOND)
        .await
        .unwrap();
    assert_eq!(tenant(&h, id).await.1, "default");
    // The period paid at the cheaper plan's price is on the cheaper plan.
    billing::tick(&h.state, first_end + time::Duration::SECOND)
        .await
        .unwrap();
    assert_eq!(tenant(&h, id).await.1, "lite");
    let (status, _, _, next) = subscription(&h, id).await;
    assert_eq!((status.as_str(), next), ("active", None));
    assert!(
        actions(&h, id)
            .await
            .contains(&"billing.plan_switch".to_owned())
    );
    // And nothing more happens until that period ends.
    assert_eq!(
        billing::tick(&h.state, first_end + time::Duration::DAY)
            .await
            .unwrap(),
        0
    );
}

#[sqlx::test]
async fn an_upgrade_invoice_does_not_buy_a_period_paid_for_after_it(db: PgPool) {
    let Billing { h, .. } = billing_harness(db, "").await;
    let (browser, id) = owner(&h).await;
    pay_by_bank(&h, &browser, id, "TRX-1").await;
    // The paid period runs from yesterday.
    let now = OffsetDateTime::now_utc();
    sqlx::query(
        "UPDATE subscriptions SET current_period_start = $2, current_period_end = $3 \
         WHERE tenant_id = $1",
    )
    .bind(id)
    .bind(now - time::Duration::days(1))
    .bind(now + time::Duration::days(29))
    .execute(&h.state.db)
    .await
    .unwrap();
    let (status, body) = browser
        .post(&h, &format!("{}/plan", base(id)), json!({ "plan": "pro" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["change"], "upgrade");
    let upgrade: Uuid = body["invoice"]["id"].as_str().unwrap().parse().unwrap();

    // The next period is paid for (at the plan it is on) before the upgrade is.
    pay_by_bank(&h, &browser, id, "TRX-2").await;
    let actor = cli();
    let late = ops::record_bank_payment(&h.state, Who::cli(&actor), upgrade, "TRX-3").await;
    assert!(
        late.is_err(),
        "the upgrade's price was for the rest of the first period only"
    );
    assert_eq!(tenant(&h, id).await.1, "default");

    // Upgrading again prices the rest of both periods.
    let (status, body) = browser
        .post(&h, &format!("{}/plan", base(id)), json!({ "plan": "pro" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let subtotal = body["invoice"]["subtotal"].as_i64().unwrap();
    // (300,000 − 100,000) × (29 days + a month) / a month.
    assert!(subtotal > 200_000 + 150_000, "{subtotal}");
}

#[sqlx::test]
async fn the_periodic_check_is_not_held_up_by_subscriptions_with_nothing_to_do(db: PgPool) {
    let Billing { h, .. } = billing_harness(db, "").await;
    let (_, id) = owner(&h).await;
    set_plan(&h, "free", &[("BDT", 0)], true).await;
    let at = OffsetDateTime::now_utc() + time::Duration::days(15);
    // More than a batch of free trials ending soon (no reminder for them), sorted first.
    for n in 0..150_u32 {
        let tenant_id: Uuid = format!("00000000-0000-4000-8000-{n:012}").parse().unwrap();
        sqlx::query("INSERT INTO tenants (id, name, plan) VALUES ($1, $2, 'free')")
            .bind(tenant_id)
            .bind(format!("free-{n}"))
            .execute(&h.state.db)
            .await
            .unwrap();
        msgproxy::store::insert_subscription(
            &h.state.db,
            tenant_id,
            "BDT",
            at + time::Duration::DAY,
            at,
        )
        .await
        .unwrap();
    }
    billing::tick(&h.state, at).await.unwrap();
    assert_eq!(subscription(&h, id).await.0, "past_due");
}

#[sqlx::test]
async fn a_payment_does_not_lift_a_suspension_an_operator_made_after_reinstating(db: PgPool) {
    let Billing { h, .. } = billing_harness(db, "").await;
    let (browser, id) = owner(&h).await;
    let t0 = OffsetDateTime::now_utc();
    billing::tick(&h.state, t0 + time::Duration::days(15))
        .await
        .unwrap();
    billing::tick(&h.state, t0 + time::Duration::days(23))
        .await
        .unwrap();
    assert_eq!(tenant(&h, id).await.0, "suspended");
    // The operator reinstates it, then suspends it for a reason of their own.
    let actor = cli();
    ops::set_tenant_suspended(&h.state.db, Who::cli(&actor), id, false, None)
        .await
        .unwrap();
    ops::set_tenant_suspended(&h.state.db, Who::cli(&actor), id, true, Some("abuse"))
        .await
        .unwrap();
    pay_by_bank(&h, &browser, id, "TRX-1").await;
    assert_eq!(subscription(&h, id).await.0, "active");
    assert_eq!(
        tenant(&h, id).await.0,
        "suspended",
        "the operator's own suspension stays"
    );
}
