//! The payment providers: SSLCommerz (Bangladesh, BDT) and Stripe (abroad, USD), each through
//! its hosted checkout, and their callbacks (`/billing/…`). Reference:
//! `docs/operations.md#billing`.
//!
//! Nothing a browser or a callback says is believed on its own:
//!
//! - **SSLCommerz**: a success (the IPN, or the person's browser coming back) names a
//!   `val_id`; msgproxy asks SSLCommerz's validation API about it and applies the payment only
//!   when SSLCommerz says it is valid, for this transaction, in this currency and for this
//!   amount. A failure or cancellation is checked with SSLCommerz's transaction query before a
//!   pending payment is marked so. Money that arrives but cannot be applied (a wrong amount, a
//!   risky transaction) waits for an operator (`review`).
//! - **Stripe**: a webhook is applied only with a valid `Stripe-Signature` (HMAC-SHA256 of
//!   `timestamp.body` under the endpoint's secret, within `tolerance_secs`), and only for the
//!   Checkout Session msgproxy opened, for its amount and currency.
//!
//! A callback is recorded in `payment_events` in the transaction that applies it: the same one
//! again changes nothing.

use std::collections::HashMap;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::audit::Actor;
use crate::billing::{self, Applied};
use crate::config::{SslcommerzConfig, StripeConfig};
use crate::error::ApiError;
use crate::ops::Who;
use crate::state::AppState;
use crate::store::{self, PaymentRow};

pub const SSLCOMMERZ: &str = "sslcommerz";
pub const STRIPE: &str = "stripe";
pub const BANK: &str = "bank";

/// The client for the providers' APIs. It follows the system's proxy settings and no redirect.
pub fn build_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("msgproxy/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("payment providers' HTTP client: {e}"))
}

/// A request's error without its URL: SSLCommerz's carry the store password in the query.
fn http_error(e: reqwest::Error) -> String {
    e.without_url().to_string()
}

/// The currency a provider takes.
pub fn currency_of(provider: &str) -> Option<&'static str> {
    match provider {
        SSLCOMMERZ => Some("BDT"),
        STRIPE => Some("USD"),
        _ => None,
    }
}

/// Whether the provider is configured.
pub fn configured(state: &AppState, provider: &str) -> bool {
    let b = &state.config.billing;
    match provider {
        SSLCOMMERZ => b.sslcommerz.is_some(),
        STRIPE => b.stripe.is_some(),
        _ => false,
    }
}

/// Where the providers send callbacks and people back: `billing.callback_url`, else `app.url`.
fn callback_base(state: &AppState) -> &str {
    let b = &state.config.billing;
    b.callback_url
        .as_deref()
        .or(state.config.app.url.as_deref())
        .unwrap_or_default()
}

fn app_url(state: &AppState) -> &str {
    state.config.app.url.as_deref().unwrap_or_default()
}

/// What a checkout is for.
#[derive(Debug, Clone)]
pub struct CheckoutRequest<'a> {
    pub payment_id: Uuid,
    pub tenant_id: Uuid,
    pub amount: i64,
    pub currency: &'a str,
    /// What is bought, as the checkout page shows it.
    pub description: &'a str,
    pub customer_name: &'a str,
    pub customer_email: &'a str,
    pub customer_address: Option<&'a str>,
}

/// A checkout opened at a provider: its id, and the page to send the person to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkout {
    pub session: String,
    pub url: String,
}

/// Opens a hosted checkout. The error is for the log (never a secret).
pub async fn start_checkout(
    state: &AppState,
    provider: &str,
    req: &CheckoutRequest<'_>,
) -> Result<Checkout, String> {
    let b = &state.config.billing;
    match provider {
        SSLCOMMERZ => {
            let cfg = b
                .sslcommerz
                .as_ref()
                .ok_or("SSLCommerz is not configured")?;
            sslcommerz_session(state, cfg, req).await
        }
        STRIPE => {
            let cfg = b.stripe.as_ref().ok_or("Stripe is not configured")?;
            stripe_session(state, cfg, req).await
        }
        other => Err(format!("no checkout with {other}")),
    }
}

// ---- SSLCommerz ---------------------------------------------------------------------------------

async fn sslcommerz_session(
    state: &AppState,
    cfg: &SslcommerzConfig,
    req: &CheckoutRequest<'_>,
) -> Result<Checkout, String> {
    let base = callback_base(state);
    let ret = |outcome: &str| {
        format!(
            "{base}/billing/sslcommerz/return/{}/{outcome}",
            req.payment_id
        )
    };
    let tran_id = req.payment_id.to_string();
    let amount = billing::decimal(req.amount);
    let ipn = format!("{base}/billing/sslcommerz/ipn");
    let (success, fail, cancel) = (ret("success"), ret("fail"), ret("cancel"));
    let tenant = req.tenant_id.to_string();
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("store_id", &cfg.store_id)
        .append_pair("store_passwd", &cfg.store_password)
        .append_pair("total_amount", &amount)
        .append_pair("currency", req.currency)
        .append_pair("tran_id", &tran_id)
        .append_pair("success_url", &success)
        .append_pair("fail_url", &fail)
        .append_pair("cancel_url", &cancel)
        .append_pair("ipn_url", &ipn)
        .append_pair("cus_name", req.customer_name)
        .append_pair("cus_email", req.customer_email)
        .append_pair("cus_add1", req.customer_address.unwrap_or("N/A"))
        .append_pair("cus_city", "N/A")
        .append_pair("cus_country", "Bangladesh")
        .append_pair("cus_phone", "N/A")
        .append_pair("shipping_method", "NO")
        .append_pair("num_of_item", "1")
        .append_pair("product_name", req.description)
        .append_pair("product_category", "Software")
        .append_pair("product_profile", "non-physical-goods")
        .append_pair("value_a", &tenant)
        .finish();
    let answer: Value = state
        .billing_http
        .post(format!("{}/gwprocess/v4/api.php", cfg.base()))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(http_error)?
        .error_for_status()
        .map_err(http_error)?
        .json()
        .await
        .map_err(http_error)?;
    let text = |key: &str| answer.get(key).and_then(Value::as_str).unwrap_or_default();
    if !text("status").eq_ignore_ascii_case("SUCCESS") || text("GatewayPageURL").is_empty() {
        return Err(format!(
            "SSLCommerz refused the session: {}",
            text("failedreason")
        ));
    }
    Ok(Checkout {
        session: text("sessionkey").to_owned(),
        url: text("GatewayPageURL").to_owned(),
    })
}

/// What SSLCommerz's validation API (or its transaction query) says about a transaction.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SslTransaction {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub tran_id: String,
    #[serde(default)]
    pub val_id: String,
    #[serde(default)]
    pub amount: String,
    #[serde(default)]
    pub currency: String,
    /// The currency and amount the customer was charged in, when the store's currency differs.
    #[serde(default)]
    pub currency_type: String,
    #[serde(default)]
    pub currency_amount: String,
    #[serde(default)]
    pub risk_level: String,
    #[serde(default)]
    pub risk_title: String,
    #[serde(default)]
    pub bank_tran_id: String,
}

impl SslTransaction {
    fn valid(&self) -> bool {
        matches!(self.status.as_str(), "VALID" | "VALIDATED")
    }

    /// The amount and currency the payment was made in.
    pub fn charged(&self) -> (Option<i64>, &str) {
        if self.currency_type.is_empty() {
            (billing::parse_decimal(&self.amount), &self.currency)
        } else {
            (
                billing::parse_decimal(&self.currency_amount),
                &self.currency_type,
            )
        }
    }
}

async fn sslcommerz_get(
    state: &AppState,
    cfg: &SslcommerzConfig,
    path: &str,
    params: &[(&str, &str)],
) -> Result<Value, String> {
    let mut url = url::Url::parse(&format!("{}{path}", cfg.base())).map_err(|e| e.to_string())?;
    url.query_pairs_mut()
        .extend_pairs(params)
        .append_pair("store_id", &cfg.store_id)
        .append_pair("store_passwd", &cfg.store_password)
        .append_pair("format", "json");
    state
        .billing_http
        .get(url)
        .send()
        .await
        .map_err(http_error)?
        .error_for_status()
        .map_err(http_error)?
        .json()
        .await
        .map_err(http_error)
}

/// SSLCommerz's validation API for a `val_id`.
async fn sslcommerz_validate(
    state: &AppState,
    cfg: &SslcommerzConfig,
    val_id: &str,
) -> Result<SslTransaction, String> {
    let v = sslcommerz_get(
        state,
        cfg,
        "/validator/api/validationserverAPI.php",
        &[("val_id", val_id), ("v", "1")],
    )
    .await?;
    serde_json::from_value(v).map_err(|e| format!("SSLCommerz's validation answer: {e}"))
}

/// SSLCommerz's transaction query: every attempt made for `tran_id`.
async fn sslcommerz_query(
    state: &AppState,
    cfg: &SslcommerzConfig,
    tran_id: &str,
) -> Result<Vec<SslTransaction>, String> {
    let v = sslcommerz_get(
        state,
        cfg,
        "/validator/api/merchantTransIDvalidationAPI.php",
        &[("tran_id", tran_id)],
    )
    .await?;
    match v.get("element") {
        Some(elements) => serde_json::from_value(elements.clone())
            .map_err(|e| format!("SSLCommerz's transaction query: {e}")),
        None => Ok(Vec::new()),
    }
}

/// What a callback did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    /// Already applied: nothing changed.
    Duplicate,
    /// Money that waits for an operator.
    Review(String),
    /// Marked failed or cancelled.
    Failed,
    /// Nothing to do (unknown payment, not valid, still pending).
    Ignored(&'static str),
}

fn system() -> Actor {
    Actor::System {
        component: billing::COMPONENT,
    }
}

/// The payment `tran_id` names, if it is an SSLCommerz one.
async fn ssl_payment(state: &AppState, tran_id: &str) -> sqlx::Result<Option<PaymentRow>> {
    let Ok(id) = tran_id.parse::<Uuid>() else {
        return Ok(None);
    };
    Ok(store::payment(&state.db, None, id)
        .await?
        .filter(|p| p.provider == SSLCOMMERZ))
}

fn unavailable(e: String) -> ApiError {
    tracing::warn!(error = %e, "billing: a payment provider did not answer");
    ApiError::Unavailable {
        code: "provider_unavailable",
        message: "the payment provider did not answer: try again".into(),
    }
}

/// A success SSLCommerz reported for `payment` with `val_id`: validated with SSLCommerz, then
/// applied, put aside for review, or ignored.
async fn sslcommerz_success(
    state: &AppState,
    payment: &PaymentRow,
    val_id: &str,
) -> Result<Outcome, ApiError> {
    let Some(cfg) = state.config.billing.sslcommerz.as_ref() else {
        return Ok(Outcome::Ignored("SSLCommerz is not configured"));
    };
    if val_id.is_empty() {
        return Ok(Outcome::Ignored("no val_id"));
    }
    if store::payment_event_seen(&state.db, SSLCOMMERZ, val_id).await? {
        return Ok(Outcome::Duplicate);
    }
    let v = sslcommerz_validate(state, cfg, val_id)
        .await
        .map_err(unavailable)?;
    if !v.valid() {
        tracing::warn!(payment_id = %payment.id, status = %v.status,
            "billing: SSLCommerz does not confirm a payment it was said to have made");
        return Ok(Outcome::Ignored("SSLCommerz says it is not valid"));
    }
    if v.tran_id != payment.id.to_string() {
        tracing::warn!(payment_id = %payment.id, "billing: a val_id of another transaction");
        return Ok(Outcome::Ignored("the val_id is another transaction's"));
    }
    let now = OffsetDateTime::now_utc();
    let actor = system();
    let who = Who::cli(&actor);
    let mut tx = state.db.begin().await?;
    if !store::record_payment_event(
        &mut *tx,
        SSLCOMMERZ,
        val_id,
        Some(payment.id),
        "validated",
        now,
    )
    .await?
    {
        return Ok(Outcome::Duplicate);
    }
    let (amount, currency) = v.charged();
    let outcome = if amount != Some(payment.amount) || currency != payment.currency {
        let reason = format!(
            "SSLCommerz charged {} {currency}, the invoice is for {}",
            if v.currency_type.is_empty() {
                &v.amount
            } else {
                &v.currency_amount
            },
            billing::money(payment.amount, &payment.currency)
        );
        billing::review(&mut tx, payment.id, Some(val_id), &reason, who, now).await?;
        Outcome::Review(reason)
    } else if v.risk_level == "1" {
        let reason = format!(
            "SSLCommerz marked the transaction risky ({}): check it, then accept or refund it",
            v.risk_title
        );
        billing::review(&mut tx, payment.id, Some(val_id), &reason, who, now).await?;
        Outcome::Review(reason)
    } else {
        applied(billing::apply_payment(&mut tx, state, payment.id, Some(val_id), who, now).await?)
    };
    tx.commit().await?;
    Ok(outcome)
}

fn applied(a: Applied) -> Outcome {
    match a {
        Applied::Paid { .. } => Outcome::Applied,
        Applied::AlreadyPaid => Outcome::Duplicate,
        Applied::Review(reason) => Outcome::Review(reason),
        Applied::Missing => Outcome::Ignored("no such payment"),
    }
}

/// A failure or cancellation reported for `payment` (by the IPN or the person's browser):
/// checked with SSLCommerz's transaction query, which may also show a success instead.
async fn sslcommerz_unsuccessful(
    state: &AppState,
    payment: &PaymentRow,
    cancelled: bool,
) -> Result<Outcome, ApiError> {
    let Some(cfg) = state.config.billing.sslcommerz.as_ref() else {
        return Ok(Outcome::Ignored("SSLCommerz is not configured"));
    };
    if payment.status != "pending" {
        return Ok(Outcome::Ignored("the payment is not pending"));
    }
    let attempts = sslcommerz_query(state, cfg, &payment.id.to_string())
        .await
        .map_err(unavailable)?;
    if let Some(ok) = attempts.iter().find(|t| t.valid()) {
        return sslcommerz_success(state, payment, &ok.val_id).await;
    }
    let now = OffsetDateTime::now_utc();
    let failed = attempts.iter().any(|t| t.status == "FAILED");
    let gave_up = attempts
        .iter()
        .any(|t| matches!(t.status.as_str(), "CANCELLED" | "EXPIRED" | "UNATTEMPTED"));
    let changed = if failed {
        billing::payment_failed(
            state,
            payment.id,
            "failed",
            "SSLCommerz: the payment was declined",
            now,
        )
        .await?
    } else if gave_up || cancelled {
        billing::payment_failed(
            state,
            payment.id,
            "cancelled",
            "SSLCommerz: the checkout was cancelled",
            now,
        )
        .await?
    } else {
        false
    };
    Ok(if changed {
        Outcome::Failed
    } else {
        Outcome::Ignored("nothing to change")
    })
}

fn form(body: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(body).into_owned().collect()
}

/// `POST /billing/sslcommerz/ipn`: SSLCommerz's notification of a transaction. Only `tran_id`,
/// `status` and `val_id` are read, and none is believed without asking SSLCommerz. Answers
/// `200` once handled (or when there is nothing to do), `503` when SSLCommerz or the database
/// could not be asked, so that SSLCommerz sends it again.
async fn sslcommerz_ipn(State(state): State<AppState>, body: Bytes) -> Response {
    let f = form(&body);
    let get = |k: &str| f.get(k).map(String::as_str).unwrap_or_default();
    let payment = match ssl_payment(&state, get("tran_id")).await {
        Ok(Some(p)) => p,
        Ok(None) => return (StatusCode::OK, "ignored").into_response(),
        Err(e) => return ApiError::from(e).into_response(),
    };
    let outcome = match get("status") {
        "VALID" | "VALIDATED" => sslcommerz_success(&state, &payment, get("val_id")).await,
        _ => sslcommerz_unsuccessful(&state, &payment, false).await,
    };
    match outcome {
        Ok(outcome) => {
            tracing::info!(payment_id = %payment.id, ?outcome, "billing: SSLCommerz IPN");
            (StatusCode::OK, "ok").into_response()
        }
        Err(e) => e.into_response(),
    }
}

/// `POST /billing/sslcommerz/return/{payment_id}/{success|fail|cancel}`: the person's browser
/// coming back from SSLCommerz's page (SSLCommerz posts the transaction's fields). Settled as
/// the IPN would be, then sent on to the workspace's billing page.
async fn sslcommerz_return(
    State(state): State<AppState>,
    Path((payment_id, outcome)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Response {
    let mut f = form(&body);
    if f.is_empty()
        && let Some(q) = query
    {
        f = form(q.as_bytes());
    }
    let payment = match ssl_payment(&state, &payment_id).await {
        Ok(Some(p)) => p,
        Ok(None) => return see_other(&format!("{}/", app_url(&state))),
        Err(e) => return ApiError::from(e).into_response(),
    };
    let result = match outcome.as_str() {
        "success" => {
            let val_id = f.get("val_id").map(String::as_str).unwrap_or_default();
            sslcommerz_success(&state, &payment, val_id).await
        }
        "cancel" => sslcommerz_unsuccessful(&state, &payment, true).await,
        _ => sslcommerz_unsuccessful(&state, &payment, false).await,
    };
    if let Err(e) = result {
        // The person goes back all the same: the page shows the payment as it stands, and the
        // IPN settles it.
        tracing::warn!(payment_id = %payment.id, error = %e, "billing: settling on return failed");
    }
    let to = format!(
        "{}/w/{}/billing?payment={}",
        app_url(&state),
        payment.tenant_id,
        payment.id
    );
    see_other(&to)
}

fn see_other(to: &str) -> Response {
    match header::HeaderValue::from_str(to) {
        Ok(location) => (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response(),
        Err(_) => StatusCode::BAD_REQUEST.into_response(),
    }
}

// ---- Stripe -------------------------------------------------------------------------------------

async fn stripe_session(
    state: &AppState,
    cfg: &StripeConfig,
    req: &CheckoutRequest<'_>,
) -> Result<Checkout, String> {
    let back = format!(
        "{}/w/{}/billing?payment={}",
        app_url(state),
        req.tenant_id,
        req.payment_id
    );
    let payment = req.payment_id.to_string();
    let tenant = req.tenant_id.to_string();
    let amount = req.amount.to_string();
    let currency = req.currency.to_ascii_lowercase();
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("mode", "payment")
        .append_pair("success_url", &format!("{back}&result=success"))
        .append_pair("cancel_url", &format!("{back}&result=cancel"))
        .append_pair("client_reference_id", &payment)
        .append_pair("customer_email", req.customer_email)
        .append_pair("metadata[payment_id]", &payment)
        .append_pair("metadata[tenant_id]", &tenant)
        .append_pair("payment_intent_data[metadata][payment_id]", &payment)
        .append_pair("line_items[0][quantity]", "1")
        .append_pair("line_items[0][price_data][currency]", &currency)
        .append_pair("line_items[0][price_data][unit_amount]", &amount)
        .append_pair(
            "line_items[0][price_data][product_data][name]",
            req.description,
        )
        .finish();
    let response = state
        .billing_http
        .post(format!("{}/v1/checkout/sessions", cfg.base()))
        .bearer_auth(&cfg.secret_key)
        // One payment opens one session, however often this is retried.
        .header("Idempotency-Key", format!("mp-checkout-{payment}"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(http_error)?;
    let status = response.status();
    let answer: Value = response.json().await.map_err(http_error)?;
    let text = |key: &str| answer.get(key).and_then(Value::as_str).unwrap_or_default();
    if !status.is_success() || text("id").is_empty() || text("url").is_empty() {
        let reason = answer["error"]["message"].as_str().unwrap_or_default();
        return Err(format!("Stripe refused the session ({status}): {reason}"));
    }
    Ok(Checkout {
        session: text("id").to_owned(),
        url: text("url").to_owned(),
    })
}

/// Checks a `Stripe-Signature` header (`t=…,v1=…[,v1=…]`): one `v1` must be the HMAC-SHA256
/// of `t.body` under `secret`, and `t` within `tolerance` seconds of `now`.
pub fn verify_stripe_signature(
    secret: &str,
    header: &str,
    body: &[u8],
    now: i64,
    tolerance: i64,
) -> Result<(), &'static str> {
    let mut timestamp = None;
    let mut signatures = Vec::new();
    for part in header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", t)) => timestamp = t.parse::<i64>().ok(),
            Some(("v1", sig)) => signatures.push(sig),
            _ => {}
        }
    }
    let timestamp = timestamp.ok_or("no timestamp")?;
    if (now - timestamp).abs() > tolerance {
        return Err("the timestamp is outside the tolerance");
    }
    for sig in signatures {
        let Ok(expected) = hex::decode(sig) else {
            continue;
        };
        let Ok(mut mac) = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes()) else {
            return Err("unusable secret");
        };
        mac.update(timestamp.to_string().as_bytes());
        mac.update(b".");
        mac.update(body);
        if mac.verify_slice(&expected).is_ok() {
            return Ok(());
        }
    }
    Err("no valid signature")
}

/// `POST /billing/stripe/webhook`: Stripe's events, signed. `400` for a bad signature (Stripe
/// shows it in the endpoint's log); `200` once handled or when there is nothing to do; `503`
/// when the database could not be reached, so that Stripe sends it again.
async fn stripe_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(cfg) = state.config.billing.stripe.as_ref() else {
        return ApiError::NotFound("no such route").into_response();
    };
    let signature = headers
        .get("stripe-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let now = OffsetDateTime::now_utc();
    if let Err(why) = verify_stripe_signature(
        &cfg.webhook_secret,
        signature,
        &body,
        now.unix_timestamp(),
        cfg.tolerance_secs,
    ) {
        tracing::warn!(why, "billing: a Stripe webhook without a valid signature");
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "code": "invalid_signature", "message": why } })),
        )
            .into_response();
    }
    let Ok(event) = serde_json::from_slice::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, "not JSON").into_response();
    };
    match stripe_event(&state, &event, now).await {
        Ok(outcome) => {
            tracing::info!(event = %event["id"], kind = %event["type"], ?outcome,
                "billing: Stripe webhook");
            Json(json!({ "received": true })).into_response()
        }
        Err(e) => e.into_response(),
    }
}

async fn stripe_event(
    state: &AppState,
    event: &Value,
    now: OffsetDateTime,
) -> Result<Outcome, ApiError> {
    let id = event["id"].as_str().unwrap_or_default();
    let kind = event["type"].as_str().unwrap_or_default();
    let session = &event["data"]["object"];
    if id.is_empty() {
        return Ok(Outcome::Ignored("no event id"));
    }
    if store::payment_event_seen(&state.db, STRIPE, id).await? {
        return Ok(Outcome::Duplicate);
    }
    if !kind.starts_with("checkout.session.") {
        return Ok(Outcome::Ignored("not a Checkout event"));
    }
    let reference = session["client_reference_id"]
        .as_str()
        .or_else(|| session["metadata"]["payment_id"].as_str())
        .and_then(|r| r.parse::<Uuid>().ok());
    let Some(payment) = (match reference {
        Some(pid) => store::payment(&state.db, None, pid).await?,
        None => None,
    })
    .filter(|p| p.provider == STRIPE) else {
        return Ok(Outcome::Ignored("not a payment of msgproxy's"));
    };
    if payment.provider_session.as_deref() != session["id"].as_str() {
        tracing::warn!(payment_id = %payment.id, "billing: a Stripe session msgproxy did not open");
        return Ok(Outcome::Ignored("another Checkout Session"));
    }
    match kind {
        "checkout.session.completed" | "checkout.session.async_payment_succeeded" => {
            if session["payment_status"].as_str() != Some("paid") {
                // Paid later (a bank debit): `async_payment_succeeded` follows.
                return Ok(Outcome::Ignored("not paid yet"));
            }
            let actor = system();
            let who = Who::cli(&actor);
            let intent = session["payment_intent"].as_str();
            let mut tx = state.db.begin().await?;
            if !store::record_payment_event(&mut *tx, STRIPE, id, Some(payment.id), kind, now)
                .await?
            {
                return Ok(Outcome::Duplicate);
            }
            let amount = session["amount_total"].as_i64();
            let currency = session["currency"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_uppercase();
            let outcome = if amount != Some(payment.amount) || currency != payment.currency {
                let reason = format!(
                    "Stripe charged {} {currency}, the invoice is for {}",
                    amount.map_or_else(|| "?".to_owned(), billing::decimal),
                    billing::money(payment.amount, &payment.currency)
                );
                billing::review(&mut tx, payment.id, intent, &reason, who, now).await?;
                Outcome::Review(reason)
            } else {
                applied(billing::apply_payment(&mut tx, state, payment.id, intent, who, now).await?)
            };
            tx.commit().await?;
            Ok(outcome)
        }
        "checkout.session.async_payment_failed" | "checkout.session.expired" => {
            let failed = kind.ends_with("failed");
            store::record_payment_event(&state.db, STRIPE, id, Some(payment.id), kind, now).await?;
            let changed = billing::payment_failed(
                state,
                payment.id,
                if failed { "failed" } else { "cancelled" },
                if failed {
                    "Stripe: the payment failed"
                } else {
                    "Stripe: the checkout expired unpaid"
                },
                now,
            )
            .await?;
            Ok(if changed {
                Outcome::Failed
            } else {
                Outcome::Ignored("nothing to change")
            })
        }
        _ => Ok(Outcome::Ignored("an event msgproxy does not use")),
    }
}

/// The providers' callbacks. Mounted with `billing.enabled`, outside the App's login, CSRF and
/// origin checks: each is checked as described in the module's docs instead.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/billing/sslcommerz/ipn", post(sslcommerz_ipn))
        .route(
            "/billing/sslcommerz/return/{payment_id}/{outcome}",
            post(sslcommerz_return).get(sslcommerz_return),
        )
        .route("/billing/stripe/webhook", post(stripe_webhook))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sign(secret: &str, t: i64, body: &[u8]) -> String {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(format!("{t}.").as_bytes());
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    #[test]
    fn stripe_signatures_are_checked_with_their_timestamp() {
        let secret = "whsec_test";
        let body = br#"{"id":"evt_1"}"#;
        let t = 1_800_000_000;
        let good = sign(secret, t, body);
        let header = format!("t={t},v1={good}");
        assert_eq!(
            verify_stripe_signature(secret, &header, body, t + 10, 300),
            Ok(())
        );
        // Any one of several signatures (a secret being rolled).
        let rolled = format!("t={t},v1={},v1={good},v0=abc", "00".repeat(32));
        assert_eq!(
            verify_stripe_signature(secret, &rolled, body, t, 300),
            Ok(())
        );
        // Too old, or from the future.
        assert!(verify_stripe_signature(secret, &header, body, t + 301, 300).is_err());
        assert!(verify_stripe_signature(secret, &header, body, t - 301, 300).is_err());
        // Another body, another secret, another timestamp, no signature at all.
        assert!(verify_stripe_signature(secret, &header, b"{}", t, 300).is_err());
        assert!(verify_stripe_signature("whsec_other", &header, body, t, 300).is_err());
        let moved = format!("t={},v1={good}", t + 1);
        assert!(verify_stripe_signature(secret, &moved, body, t, 300).is_err());
        assert!(verify_stripe_signature(secret, &format!("t={t}"), body, t, 300).is_err());
        assert!(verify_stripe_signature(secret, "", body, t, 300).is_err());
        assert!(verify_stripe_signature(secret, &format!("v1={good}"), body, t, 300).is_err());
    }

    #[test]
    fn sslcommerz_amounts_are_read_in_the_currency_charged() {
        let plain = SslTransaction {
            status: "VALID".into(),
            amount: "1500.00".into(),
            currency: "BDT".into(),
            ..SslTransaction::default()
        };
        assert!(plain.valid());
        assert_eq!(plain.charged(), (Some(150_000), "BDT"));
        let converted = SslTransaction {
            status: "VALIDATED".into(),
            amount: "1800.00".into(),
            currency: "BDT".into(),
            currency_type: "USD".into(),
            currency_amount: "15.00".into(),
            ..SslTransaction::default()
        };
        assert_eq!(converted.charged(), (Some(1500), "USD"));
        assert!(
            !SslTransaction {
                status: "INVALID_TRANSACTION".into(),
                ..SslTransaction::default()
            }
            .valid()
        );
    }

    #[test]
    fn providers_take_one_currency_each() {
        assert_eq!(currency_of(SSLCOMMERZ), Some("BDT"));
        assert_eq!(currency_of(STRIPE), Some("USD"));
        assert_eq!(currency_of(BANK), None);
    }
}
