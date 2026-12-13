//! The Console's billing pages, `/console/v1/billing/…`: payments (failed ones too), revenue
//! per month, invoices, a bank transfer marked paid, a payment in review accepted, refunds
//! recorded, and a trial extended. Reference: `docs/console-api.md#billing`.
//!
//! Mounted inside the Console's router, so the same rules hold: operators only (`404` for
//! anyone else), reads recorded before they are answered, every change recorded in its own
//! transaction (through `src/ops.rs`).

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::accounts::User;
use crate::api::{bad_body, bad_query};
use crate::app_billing::{self, InvoiceView, payment_json, subscription_json};
use crate::auth::RequestContext;
use crate::billing::{self, Policy};
use crate::console::{Operator, existing_tenant, tenant_path};
use crate::error::ApiError;
use crate::ops;
use crate::state::AppState;
use crate::store::{self, PaymentFilter};

/// Invoices and payments on a tenant's page.
const TENANT_RECENT: i64 = 20;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/console/v1/billing/payments", get(list_payments))
        .route(
            "/console/v1/billing/payments/{id}/accept",
            post(accept_payment),
        )
        .route(
            "/console/v1/billing/payments/{id}/refunds",
            post(record_refund),
        )
        .route("/console/v1/billing/revenue", get(revenue))
        .route("/console/v1/billing/invoices", get(list_invoices))
        .route("/console/v1/billing/invoices/{id}", get(get_invoice))
        .route(
            "/console/v1/billing/invoices/{id}/print",
            get(print_invoice),
        )
        .route(
            "/console/v1/billing/invoices/{id}/bank-payment",
            post(bank_payment),
        )
        .route("/console/v1/tenants/{id}/trial", post(extend_trial))
}

fn query<T>(q: Result<Query<T>, QueryRejection>) -> Result<T, ApiError> {
    q.map(|Query(q)| q).map_err(|e| bad_query(&e))
}

fn id_path(path: Result<Path<Uuid>, PathRejection>, what: &'static str) -> Result<Uuid, ApiError> {
    path.map(|Path(id)| id)
        .map_err(|_| ApiError::NotFound(what))
}

/// A payment as the Console lists it.
fn listed(p: &store::PaymentListRow) -> Value {
    let mut v = payment_json(&p.payment);
    v["tenant"] = json!({ "id": p.payment.tenant_id, "name": p.tenant_name });
    v["invoice_number"] = json!(billing::invoice_number(p.invoice_number));
    v["provider_payment"] = json!(p.payment.provider_payment);
    v["provider_session"] = json!(p.payment.provider_session);
    v
}

/// A tenant's billing for its page in the Console: `(trial, billing)`. `trial` says whether it
/// can be extended; both are `null` for a tenant that is not billed.
pub async fn tenant_billing(state: &AppState, id: Uuid) -> Result<(Value, Value), ApiError> {
    let Some(s) = store::subscription(&state.db, id).await? else {
        return Ok((Value::Null, Value::Null));
    };
    let policy = Policy::of(&state.config.billing);
    let trial = match s.trial_ends_at {
        Some(ends) if s.current_period_end.is_none() => json!({
            "ends_at": ends.format(&time::format_description::well_known::Rfc3339).ok(),
            "extendable": matches!(s.status.as_str(), "trialing" | "past_due" | "suspended"),
        }),
        _ => Value::Null,
    };
    let invoices: Vec<InvoiceView> = store::list_invoices(&state.db, Some(id), None, TENANT_RECENT)
        .await?
        .iter()
        .map(InvoiceView::from)
        .collect();
    let payments: Vec<Value> = store::list_payments(
        &state.db,
        &PaymentFilter {
            tenant_id: Some(id),
            ..PaymentFilter::default()
        },
        TENANT_RECENT,
    )
    .await?
    .iter()
    .map(listed)
    .collect();
    Ok((
        trial,
        json!({
            "subscription": subscription_json(&s, policy),
            "details": app_billing::details_json(&s),
            "invoices": invoices,
            "payments": payments,
        }),
    ))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PaymentsQuery {
    #[serde(default)]
    tenant: Option<Uuid>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    before: Option<Uuid>,
    #[serde(default)]
    limit: Option<i64>,
}

const STATUSES: [&str; 5] = ["pending", "paid", "failed", "cancelled", "review"];
const PROVIDERS: [&str; 3] = ["sslcommerz", "stripe", "bank"];

fn invalid_query(message: &str) -> ApiError {
    ApiError::invalid("invalid_query", message)
}

/// `GET /console/v1/billing/payments`: newest first, filtered.
async fn list_payments(
    State(state): State<AppState>,
    q: Result<Query<PaymentsQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let q = query(q)?;
    if q.status.as_deref().is_some_and(|s| !STATUSES.contains(&s)) {
        return Err(invalid_query(
            "status must be pending, paid, failed, cancelled or review",
        ));
    }
    if q.provider
        .as_deref()
        .is_some_and(|p| !PROVIDERS.contains(&p))
    {
        return Err(invalid_query("provider must be sslcommerz, stripe or bank"));
    }
    let limit = q.limit.unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return Err(invalid_query("limit must be 1 to 200"));
    }
    let before = match q.before {
        Some(id) => Some(
            store::payment(&state.db, None, id)
                .await?
                .map(|p| (p.created_at, p.id))
                .ok_or_else(|| invalid_query("before is not a payment"))?,
        ),
        None => None,
    };
    let rows = store::list_payments(
        &state.db,
        &PaymentFilter {
            tenant_id: q.tenant,
            status: q.status,
            provider: q.provider,
            before,
        },
        limit + 1,
    )
    .await?;
    let more = rows.len() > usize::try_from(limit).unwrap_or(usize::MAX);
    let page: Vec<Value> = rows
        .iter()
        .take(usize::try_from(limit).unwrap_or(0))
        .map(listed)
        .collect();
    let next = if more {
        page.last().map(|p| p["id"].clone())
    } else {
        None
    };
    Ok(Json(json!({ "payments": page, "next_before": next })))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevenueQuery {
    #[serde(default)]
    months: Option<i64>,
}

/// `GET /console/v1/billing/revenue`: per UTC month and currency, the last `months` (12).
async fn revenue(
    State(state): State<AppState>,
    q: Result<Query<RevenueQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let months = query(q)?.months.unwrap_or(12);
    if !(1..=120).contains(&months) {
        return Err(invalid_query("months must be 1 to 120"));
    }
    let now = OffsetDateTime::now_utc();
    let this_month = crate::quota::month_start(now);
    let first = billing::add_months(
        this_month.midnight().assume_utc(),
        -i32::try_from(months - 1).unwrap_or(0),
    );
    let rows = store::revenue_by_month(&state.db, first).await?;
    let months: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "month": r.month, "currency": r.currency, "payments": r.payments,
                "gross": r.gross, "refunds": r.refunds, "net": r.gross - r.refunds,
            })
        })
        .collect();
    Ok(Json(json!({
        "from": first.date().to_string(),
        "months": months,
    })))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct InvoicesQuery {
    #[serde(default)]
    tenant: Option<Uuid>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

async fn list_invoices(
    State(state): State<AppState>,
    q: Result<Query<InvoicesQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let q = query(q)?;
    if q.status
        .as_deref()
        .is_some_and(|s| !["open", "paid", "void"].contains(&s))
    {
        return Err(invalid_query("status must be open, paid or void"));
    }
    let limit = q.limit.unwrap_or(100);
    if !(1..=500).contains(&limit) {
        return Err(invalid_query("limit must be 1 to 500"));
    }
    let rows = store::list_invoices(&state.db, q.tenant, q.status.as_deref(), limit).await?;
    let ids: Vec<Uuid> = rows.iter().map(|i| i.tenant_id).collect();
    let names = store::tenant_names(&state.db, &ids).await?;
    let mut invoices = Vec::new();
    for i in &rows {
        let mut v = serde_json::to_value(InvoiceView::from(i)).unwrap_or_default();
        v["tenant"] = json!({ "id": i.tenant_id, "name": names.get(&i.tenant_id) });
        invoices.push(v);
    }
    Ok(Json(json!({ "invoices": invoices })))
}

async fn invoice_of(
    state: &AppState,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<store::InvoiceRow, ApiError> {
    let id = id_path(path, "no such invoice")?;
    store::invoice(&state.db, None, id)
        .await?
        .ok_or(ApiError::NotFound("no such invoice"))
}

async fn get_invoice(
    State(state): State<AppState>,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let invoice = invoice_of(&state, path).await?;
    let payments: Vec<Value> = store::list_payments(
        &state.db,
        &PaymentFilter {
            tenant_id: Some(invoice.tenant_id),
            ..PaymentFilter::default()
        },
        200,
    )
    .await?
    .iter()
    .filter(|p| p.payment.invoice_id == invoice.id)
    .map(listed)
    .collect();
    Ok(Json(json!({
        "invoice": InvoiceView::from(&invoice),
        "tenant": { "id": invoice.tenant_id },
        "payments": payments,
    })))
}

async fn print_invoice(
    State(state): State<AppState>,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<Response, ApiError> {
    let invoice = invoice_of(&state, path).await?;
    Ok(app_billing::html(app_billing::invoice_html(
        &invoice,
        &state.config.app.name,
        "/console/v1",
    )))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BankPaymentRequest {
    /// The transfer's reference, as the bank statement shows it.
    reference: String,
}

async fn bank_payment(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<BankPaymentRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let id = id_path(path, "no such invoice")?;
    let op = Operator::new(&user, &ctx);
    let payment = ops::record_bank_payment(&state, op.who(), id, &req.reference).await?;
    Ok(Json(json!({ "payment": payment_json(&payment) })))
}

async fn accept_payment(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let id = id_path(path, "no such payment")?;
    let op = Operator::new(&user, &ctx);
    let payment = ops::accept_payment(&state, op.who(), id).await?;
    Ok(Json(json!({ "payment": payment_json(&payment) })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefundRequest {
    /// In the payment's currency's minor unit.
    amount: i64,
    #[serde(default)]
    reason: Option<String>,
}

async fn record_refund(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RefundRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let id = id_path(path, "no such payment")?;
    let op = Operator::new(&user, &ctx);
    let payment =
        ops::record_refund(&state.db, op.who(), id, req.amount, req.reason.as_deref()).await?;
    Ok(Json(json!({ "payment": payment_json(&payment) })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrialRequest {
    days: i64,
}

async fn extend_trial(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<TrialRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let id = tenant_path(path)?;
    existing_tenant(&state, id).await?;
    let op = Operator::new(&user, &ctx);
    let s = ops::extend_trial(&state.db, op.who(), id, req.days).await?;
    Ok(Json(json!({
        "subscription": subscription_json(&s, Policy::of(&state.config.billing)),
    })))
}
