//! The App's billing pages, `/app/v1/workspaces/{id}/billing/…`, and the public pricing,
//! `/app/v1/pricing`. Reference: `docs/app-api.md#billing`; the rules are in `src/billing.rs`,
//! the providers in `src/payments.rs`.
//!
//! Billing is the owner's: every route under `…/billing` needs the owner's role (`403 role`
//! below it). The workspace is always the one of the membership, and every change is written
//! with its audit record in one transaction.

use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::accounts::{self, Role, User};
use crate::api::{self, bad_body};
use crate::app_core::{Member, both_ids, member, workspace_id};
use crate::audit::Record;
use crate::auth::RequestContext;
use crate::billing::{self, PlanMove, Policy};
use crate::error::ApiError;
use crate::payments::{self, CheckoutRequest};
use crate::state::AppState;
use crate::store::{self, InvoiceRow, PaymentRow, PlanRow, PriceRow, SubscriptionRow};

/// Invoices and payments the billing page lists.
const RECENT: i64 = 24;
/// Longest billing details.
const MAX_NAME: usize = 200;
const MAX_ADDRESS: usize = 500;
const MAX_TAX_ID: usize = 50;

/// The routes under a workspace (with a login), and the public pricing (without).
pub fn routes() -> Router<AppState> {
    let w = "/app/v1/workspaces/{id}/billing";
    Router::new()
        .route(w, get(billing_page))
        .route(&format!("{w}/details"), put(set_details))
        .route(&format!("{w}/plan"), post(change_plan))
        .route(&format!("{w}/cancel"), post(cancel))
        .route(&format!("{w}/checkout"), post(checkout))
        .route(&format!("{w}/invoice"), post(issue_invoice))
        .route(&format!("{w}/invoices"), get(list_invoices))
        .route(&format!("{w}/invoices/{{invoice_id}}"), get(get_invoice))
        .route(
            &format!("{w}/invoices/{{invoice_id}}/print"),
            get(print_invoice),
        )
        .route(&format!("{w}/payments/{{payment_id}}"), get(get_payment))
}

/// What needs no login: the public plans and prices, and the printable invoice's stylesheet
/// and script (files of their own, for the App's Content-Security-Policy).
pub fn public_routes() -> Router<AppState> {
    Router::new()
        .route("/app/v1/pricing", get(pricing))
        .route("/app/v1/invoice.css", get(invoice_css))
        .route("/app/v1/invoice.js", get(invoice_js))
}

// ---- views --------------------------------------------------------------------------------------

fn rfc3339(at: OffsetDateTime) -> String {
    at.format(&Rfc3339).unwrap_or_default()
}

fn rfc(at: Option<OffsetDateTime>) -> Option<String> {
    at.map(rfc3339)
}

/// A plan as the pricing page and the billing page show it: its limits and prices.
pub fn plan_json(p: &PlanRow, public: bool, prices: &[PriceRow]) -> Value {
    let prices: Vec<&PriceRow> = prices.iter().filter(|x| x.plan == p.name).collect();
    json!({
        "name": p.name,
        "public": public,
        "requests_per_minute": p.requests_per_minute,
        "burst": p.burst,
        "messages_per_day": p.messages_per_day,
        "messages_per_month": p.messages_per_month,
        "max_queued": p.max_queued,
        "max_sessions": p.max_sessions,
        "prices": prices,
    })
}

/// The plans a workspace may choose (the public ones, and the one it is on), with prices.
async fn offered_plans(state: &AppState, current: Option<&str>) -> Result<Vec<Value>, ApiError> {
    let public = store::public_plan_names(&state.db).await?;
    let prices = store::plan_prices(&state.db, None).await?;
    let mut out = Vec::new();
    for p in store::list_plans(&state.db).await? {
        let is_public = public.contains(&p.name);
        if is_public || current == Some(p.name.as_str()) {
            let mut v = plan_json(&p, is_public, &prices);
            v["current"] = json!(current == Some(p.name.as_str()));
            out.push(v);
        }
    }
    Ok(out)
}

pub fn subscription_json(s: &SubscriptionRow, policy: Policy) -> Value {
    json!({
        "status": s.status,
        "plan": s.plan,
        "next_plan": s.next_plan,
        "next_plan_at": rfc(s.next_plan_at),
        "currency": s.currency,
        "interval": s.cycle,
        "trial_ends_at": rfc(s.trial_ends_at),
        "current_period_start": rfc(s.current_period_start),
        "current_period_end": rfc(s.current_period_end),
        "cancel_at_period_end": s.cancel_at_period_end,
        "past_due_since": rfc(s.past_due_since),
        "suspends_at": rfc(billing::suspends_at(s, policy)),
        "status_changed_at": rfc3339(s.status_changed_at),
    })
}

pub fn details_json(s: &SubscriptionRow) -> Value {
    json!({
        "name": s.billing_name,
        "address": s.billing_address,
        "tax_id": s.billing_tax_id,
        "email": s.billing_email,
    })
}

#[derive(Debug, Serialize)]
pub struct InvoiceView {
    pub id: Uuid,
    pub number: String,
    pub kind: String,
    pub plan: String,
    pub currency: String,
    pub interval: String,
    pub period_start: String,
    pub period_end: String,
    pub subtotal: i64,
    /// VAT in percent.
    pub vat_rate: f64,
    pub vat: i64,
    pub total: i64,
    pub status: String,
    pub issued_at: String,
    pub due_at: String,
    pub paid_at: Option<String>,
    pub seller: Value,
    pub buyer: Value,
}

impl From<&InvoiceRow> for InvoiceView {
    fn from(i: &InvoiceRow) -> Self {
        Self {
            id: i.id,
            number: billing::invoice_number(i.number),
            kind: i.kind.clone(),
            plan: i.plan.clone(),
            currency: i.currency.clone(),
            interval: i.cycle.clone(),
            period_start: rfc3339(i.period_start),
            period_end: rfc3339(i.period_end),
            subtotal: i.subtotal,
            vat_rate: f64::from(i.vat_rate_bp) / 100.0,
            vat: i.vat,
            total: i.total,
            status: i.status.clone(),
            issued_at: rfc3339(i.issued_at),
            due_at: rfc3339(i.due_at),
            paid_at: rfc(i.paid_at),
            seller: json!({ "name": i.seller_name, "address": i.seller_address,
                            "tax_id": i.seller_tax_id }),
            buyer: json!({ "name": i.buyer_name, "address": i.buyer_address,
                           "tax_id": i.buyer_tax_id, "email": i.buyer_email }),
        }
    }
}

pub fn payment_json(p: &PaymentRow) -> Value {
    json!({
        "id": p.id,
        "invoice_id": p.invoice_id,
        "provider": p.provider,
        "status": p.status,
        "amount": p.amount,
        "currency": p.currency,
        "refunded": p.refunded,
        "detail": p.detail,
        "created_at": rfc3339(p.created_at),
        "paid_at": rfc(p.paid_at),
    })
}

/// The providers a workspace can pay with now, and the currency each takes.
fn providers(state: &AppState) -> Vec<Value> {
    [payments::SSLCOMMERZ, payments::STRIPE]
        .into_iter()
        .filter(|p| payments::configured(state, p))
        .map(|p| json!({ "id": p, "currency": payments::currency_of(p) }))
        .collect()
}

// ---- helpers ------------------------------------------------------------------------------------

/// The owner's membership of the workspace in the path.
async fn owner(
    state: &AppState,
    user: &User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Member, ApiError> {
    member(state, user, workspace_id(id)?, Role::Owner).await
}

fn not_billed() -> ApiError {
    ApiError::conflict(
        "not_billed",
        "this workspace has no subscription: its plan is set by the operator",
    )
}

impl Member {
    fn audit<'a>(
        &'a self,
        ctx: &'a RequestContext,
        ip: Option<&'a str>,
        action: &'a str,
        target: Option<(&'a str, &'a str)>,
        detail: Value,
        at: OffsetDateTime,
    ) -> Record<'a> {
        Record {
            actor: &self.caller.actor,
            tenant_id: Some(self.caller.tenant_id),
            action,
            target,
            detail,
            ip,
            request_id: Some(&ctx.request_id),
            at,
        }
    }
}

// ---- the billing page ---------------------------------------------------------------------------

async fn billing_page(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let m = owner(&state, &user, id).await?;
    let tenant_id = m.caller.tenant_id;
    let policy = Policy::of(&state.config.billing);
    let now = OffsetDateTime::now_utc();
    let sub = store::subscription(&state.db, tenant_id).await?;
    let prices = store::plan_prices(&state.db, Some(&m.caller.plan.name)).await?;
    let public = store::plan_public(&state.db, &m.caller.plan.name)
        .await?
        .unwrap_or(false);
    let invoices: Vec<InvoiceView> = store::list_invoices(&state.db, Some(tenant_id), None, RECENT)
        .await?
        .iter()
        .map(InvoiceView::from)
        .collect();
    let payments: Vec<Value> = store::list_payments(
        &state.db,
        &store::PaymentFilter {
            tenant_id: Some(tenant_id),
            ..store::PaymentFilter::default()
        },
        RECENT,
    )
    .await?
    .iter()
    .map(|p| payment_json(&p.payment))
    .collect();
    // What the next period costs, as it would be invoiced now.
    let due = match &sub {
        Some(s) => {
            let plan = billing::renewal_plan(s);
            let price = store::plan_price(&state.db, plan, &s.currency, &s.cycle).await?;
            let (start, end) = billing::paid_period(s, &s.cycle, now);
            let bp = state.config.billing.vat_rate_bp();
            price.map(|amount| {
                let vat = billing::vat_of(amount, bp);
                json!({
                    "plan": plan, "currency": s.currency, "interval": s.cycle,
                    "subtotal": amount, "vat": vat, "total": amount + vat,
                    "period_start": rfc3339(start), "period_end": rfc3339(end),
                })
            })
        }
        None => None,
    };
    Ok(Json(json!({
        "enabled": state.config.billing.enabled,
        "subscription": sub.as_ref().map(|s| subscription_json(s, policy)),
        "tenant_status": store::tenant_status(&state.db, tenant_id).await?,
        "plan": plan_json(&m.caller.plan, public, &prices),
        "usage": api::usage(&state, &m.caller).await?,
        "plans": offered_plans(&state, Some(&m.caller.plan.name)).await?,
        "details": sub.as_ref().map(details_json),
        "due": due,
        "vat_rate": f64::from(state.config.billing.vat_rate_bp()) / 100.0,
        "providers": providers(&state),
        "bank_transfer": state.config.billing.bank_transfer,
        "invoices": invoices,
        "payments": payments,
    })))
}

// ---- billing details ----------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DetailsRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    tax_id: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    currency: Option<String>,
}

/// A detail as stored: trimmed, `None` when empty; at most `max` characters, no control
/// characters but line breaks (in an address).
fn detail(value: Option<&str>, field: &str, max: usize) -> Result<Option<String>, ApiError> {
    let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let v = v.replace("\r\n", "\n");
    if v.chars().count() > max || v.chars().any(|c| c.is_control() && c != '\n') {
        return Err(ApiError::invalid(
            "invalid_details",
            format!("{field} must be at most {max} characters, without control characters"),
        ));
    }
    Ok(Some(v))
}

async fn set_details(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<DetailsRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let m = owner(&state, &user, id).await?;
    let details = store::BillingDetails {
        name: detail(req.name.as_deref(), "name", MAX_NAME)?,
        address: detail(req.address.as_deref(), "address", MAX_ADDRESS)?,
        tax_id: detail(req.tax_id.as_deref(), "tax_id", MAX_TAX_ID)?,
        email: match req
            .email
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
        {
            None => None,
            Some(raw) => Some(accounts::normalize_email(raw).ok_or_else(|| {
                ApiError::invalid("invalid_email", "email is not an e-mail address")
            })?),
        },
    };
    if details.name.as_deref().is_some_and(|n| n.contains('\n')) {
        return Err(ApiError::invalid(
            "invalid_details",
            "name must be one line",
        ));
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    m.caller.recheck(&mut tx).await?;
    let s = store::lock_subscription(&mut tx, m.caller.tenant_id)
        .await?
        .ok_or_else(not_billed)?;
    let currency = req.currency.unwrap_or_else(|| s.currency.clone());
    if !billing::is_currency(&currency) {
        return Err(ApiError::invalid(
            "invalid_currency",
            "currency must be BDT or USD",
        ));
    }
    if currency != s.currency {
        // What is open was in the other currency.
        store::void_open_invoices(&mut *tx, s.tenant_id, None, now).await?;
    }
    store::set_billing_details(&mut *tx, s.tenant_id, &details, &currency, now).await?;
    let ip = ctx.ip_text();
    let target = s.tenant_id.to_string();
    m.audit(
        &ctx,
        ip.as_deref(),
        "billing.details",
        Some(("subscription", &target)),
        json!({ "name": details.name, "address": details.address, "tax_id": details.tax_id,
                "email": details.email, "currency": currency }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    let s = store::subscription(&state.db, m.caller.tenant_id)
        .await?
        .ok_or_else(not_billed)?;
    Ok(Json(
        json!({ "details": details_json(&s), "currency": s.currency }),
    ))
}

// ---- plan change and cancellation ---------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanRequest {
    plan: String,
    /// `month` or `year`; default: the subscription's.
    #[serde(default)]
    interval: Option<String>,
}

async fn change_plan(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<PlanRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let m = owner(&state, &user, id).await?;
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    m.caller.recheck(&mut tx).await?;
    let s = store::lock_subscription(&mut tx, m.caller.tenant_id)
        .await?
        .ok_or_else(not_billed)?;
    if let (Some(next), Some(at)) = (&s.next_plan, s.next_plan_at) {
        // A period is paid for at that plan's price: a change now would undo what was paid.
        return Err(ApiError::conflict(
            "plan_change_pending",
            format!(
                "a period is paid for on the {next:?} plan from {}: change the plan once it has \
                 started",
                at.date()
            ),
        ));
    }
    let same = req.plan == s.plan;
    if !same && store::plan_public(&mut *tx, &req.plan).await? != Some(true) {
        return Err(ApiError::invalid(
            "unknown_plan",
            format!("there is no plan {:?} to choose", req.plan),
        ));
    }
    let cycle = req.interval.unwrap_or_else(|| s.cycle.clone());
    if !billing::is_cycle(&cycle) {
        return Err(ApiError::invalid(
            "invalid_interval",
            "interval must be month or year",
        ));
    }
    let no_price = || {
        ApiError::conflict(
            "no_price",
            format!(
                "the plan {:?} has no price in {} per {cycle}",
                req.plan, s.currency
            ),
        )
    };
    let new_price = store::plan_price(&mut *tx, &req.plan, &s.currency, &cycle)
        .await?
        .ok_or_else(no_price)?;
    let current_price = store::plan_price(&mut *tx, &s.plan, &s.currency, &s.cycle).await?;
    let mv = if cycle != s.cycle && s.status == "active" {
        // A new length of period starts with the next period, and the plan with it.
        if same {
            PlanMove::Same
        } else {
            PlanMove::AtPeriodEnd
        }
    } else {
        // The upgrade's difference is between the prices of the running period's length.
        let comparable = if cycle == s.cycle {
            Some(new_price)
        } else {
            store::plan_price(&mut *tx, &req.plan, &s.currency, &s.cycle).await?
        };
        billing::plan_move(
            &s,
            same,
            current_price,
            comparable.unwrap_or(new_price),
            now,
        )
    };
    let mut u = s.update();
    u.cycle = &cycle;
    let mut invoice = None;
    let change = match mv {
        PlanMove::Same => {
            u.next_plan = None;
            store::void_open_invoices(&mut *tx, s.tenant_id, None, now).await?;
            "none"
        }
        PlanMove::Now => {
            if !same {
                store::set_tenant_plan(&mut *tx, s.tenant_id, &req.plan).await?;
            }
            u.next_plan = None;
            store::void_open_invoices(&mut *tx, s.tenant_id, None, now).await?;
            "now"
        }
        PlanMove::AtPeriodEnd => {
            u.next_plan = Some(&req.plan);
            store::void_open_invoices(&mut *tx, s.tenant_id, None, now).await?;
            "at_period_end"
        }
        PlanMove::Upgrade { amount } => {
            // The renewal follows the new plan once it is paid for.
            store::void_open_invoices(&mut *tx, s.tenant_id, Some("renewal"), now).await?;
            invoice =
                Some(billing::upgrade_invoice(&mut tx, &state, &s, &req.plan, amount, now).await?);
            "upgrade"
        }
    };
    store::update_subscription(&mut *tx, s.tenant_id, &u, now).await?;
    let ip = ctx.ip_text();
    let target = s.tenant_id.to_string();
    m.audit(
        &ctx,
        ip.as_deref(),
        "billing.plan_change",
        Some(("subscription", &target)),
        json!({ "from": s.plan, "to": req.plan, "interval": cycle, "change": change,
                "invoice": invoice.as_ref().map(|i| billing::invoice_number(i.number)),
                "amount": invoice.as_ref().map(|i| i.total) }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({
        "change": change,
        "invoice": invoice.as_ref().map(InvoiceView::from),
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelRequest {
    /// `true`: end with the trial or the paid period; `false`: go on after all.
    cancel: bool,
}

async fn cancel(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<CancelRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let m = owner(&state, &user, id).await?;
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    m.caller.recheck(&mut tx).await?;
    let s = store::lock_subscription(&mut tx, m.caller.tenant_id)
        .await?
        .ok_or_else(not_billed)?;
    if !matches!(s.status.as_str(), "trialing" | "active") {
        return Err(ApiError::conflict(
            "nothing_to_cancel",
            "only a trial or a paid period can be cancelled for its end; a workspace that is \
             not paid for ends on its own",
        ));
    }
    let mut u = s.update();
    u.cancel_at_period_end = req.cancel;
    store::update_subscription(&mut *tx, s.tenant_id, &u, now).await?;
    let ip = ctx.ip_text();
    let target = s.tenant_id.to_string();
    m.audit(
        &ctx,
        ip.as_deref(),
        if req.cancel {
            "billing.cancel"
        } else {
            "billing.resume"
        },
        Some(("subscription", &target)),
        json!({ "ends_at": rfc(s.current_period_end.or(s.trial_ends_at)) }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    let s = store::subscription(&state.db, m.caller.tenant_id)
        .await?
        .ok_or_else(not_billed)?;
    Ok(Json(json!({
        "subscription": subscription_json(&s, Policy::of(&state.config.billing)),
    })))
}

/// `POST …/billing/invoice`: the next period's invoice, issued now (or the open one), for paying
/// by bank transfer with its number as the reference. An operator marks it paid.
async fn issue_invoice(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let m = owner(&state, &user, id).await?;
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    m.caller.recheck(&mut tx).await?;
    let s = store::lock_subscription(&mut tx, m.caller.tenant_id)
        .await?
        .ok_or_else(not_billed)?;
    let existed = store::lock_open_invoice(&mut tx, s.tenant_id, "renewal")
        .await?
        .is_some();
    let invoice = billing::renewal_invoice(&mut tx, &state, &s, now).await?;
    if !existed {
        let ip = ctx.ip_text();
        let target = invoice.id.to_string();
        m.audit(
            &ctx,
            ip.as_deref(),
            "billing.invoice",
            Some(("invoice", &target)),
            json!({ "invoice": billing::invoice_number(invoice.number), "amount": invoice.total,
                    "currency": invoice.currency }),
            now,
        )
        .write(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Json(json!({ "invoice": InvoiceView::from(&invoice) })))
}

// ---- paying -------------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckoutBody {
    /// `sslcommerz` (BDT) or `stripe` (USD).
    provider: String,
    /// An open invoice to pay (an upgrade's); default: the next period's.
    #[serde(default)]
    invoice_id: Option<Uuid>,
}

async fn checkout(
    State(state): State<AppState>,
    ctx: RequestContext,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<CheckoutBody>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(req) = body.map_err(bad_body)?;
    let m = owner(&state, &user, id).await?;
    let Some(currency) = payments::currency_of(&req.provider) else {
        return Err(ApiError::invalid(
            "unknown_provider",
            "provider must be sslcommerz or stripe",
        ));
    };
    if !payments::configured(&state, &req.provider) {
        return Err(ApiError::conflict(
            "provider_not_configured",
            format!("{} is not available here", req.provider),
        ));
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    m.caller.recheck(&mut tx).await?;
    let s = store::lock_subscription(&mut tx, m.caller.tenant_id)
        .await?
        .ok_or_else(not_billed)?;
    let invoice = match req.invoice_id {
        Some(invoice_id) => {
            let invoice = store::lock_invoice(&mut tx, invoice_id)
                .await?
                .filter(|i| i.tenant_id == s.tenant_id)
                .ok_or(ApiError::NotFound("no such invoice"))?;
            if invoice.status != "open" {
                return Err(ApiError::conflict(
                    "invoice_not_open",
                    format!("the invoice is {}", invoice.status),
                ));
            }
            invoice
        }
        None => billing::renewal_invoice(&mut tx, &state, &s, now).await?,
    };
    if invoice.currency != currency {
        return Err(ApiError::invalid(
            "wrong_currency",
            format!(
                "{} takes {currency}, and the invoice is in {}: change the currency in the \
                 billing details, or pay with the other provider",
                req.provider, invoice.currency
            ),
        ));
    }
    if invoice.total == 0 {
        return Err(ApiError::conflict(
            "nothing_to_pay",
            "the invoice is for nothing",
        ));
    }
    let payment_id = Uuid::new_v4();
    store::insert_payment(&mut *tx, payment_id, &invoice, &req.provider, now).await?;
    let ip = ctx.ip_text();
    let target = payment_id.to_string();
    m.audit(
        &ctx,
        ip.as_deref(),
        "billing.checkout",
        Some(("payment", &target)),
        json!({ "provider": req.provider, "invoice": billing::invoice_number(invoice.number),
                "amount": invoice.total, "currency": invoice.currency }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;

    // The payment exists before the provider is called: whatever the provider does next has a
    // payment to settle.
    let description = format!(
        "{} plan, {} to {} ({}, invoice {})",
        invoice.plan,
        invoice.period_start.date(),
        invoice.period_end.date(),
        m.workspace.name,
        billing::invoice_number(invoice.number)
    );
    let customer_email = s
        .billing_email
        .clone()
        .unwrap_or_else(|| user.email.clone());
    let customer_name = invoice
        .buyer_name
        .clone()
        .unwrap_or_else(|| m.workspace.name.clone());
    let opened = payments::start_checkout(
        &state,
        &req.provider,
        &CheckoutRequest {
            payment_id,
            tenant_id: s.tenant_id,
            amount: invoice.total,
            currency,
            description: &description,
            customer_name: &customer_name,
            customer_email: &customer_email,
            customer_address: invoice.buyer_address.as_deref(),
        },
    )
    .await;
    let now = OffsetDateTime::now_utc();
    match opened {
        Ok(c) => {
            store::set_payment_session(&state.db, payment_id, &c.session, now).await?;
            Ok((
                StatusCode::CREATED,
                Json(json!({
                    "payment_id": payment_id,
                    "url": c.url,
                    "invoice": InvoiceView::from(&invoice),
                })),
            )
                .into_response())
        }
        Err(e) => {
            tracing::warn!(payment_id = %payment_id, provider = %req.provider, error = %e,
                "billing: the checkout could not be opened");
            store::set_payment_status(
                &state.db,
                payment_id,
                "failed",
                &["pending"],
                None,
                Some("the checkout could not be opened"),
                now,
            )
            .await?;
            Err(ApiError::Unavailable {
                code: "provider_unavailable",
                message: format!("{} did not open the checkout: try again", req.provider),
            })
        }
    }
}

async fn get_payment(
    State(state): State<AppState>,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let (tenant_id, payment_id) = both_ids(path, "no such payment")?;
    let m = member(&state, &user, tenant_id, Role::Owner).await?;
    let p = store::payment(&state.db, Some(m.caller.tenant_id), payment_id)
        .await?
        .ok_or(ApiError::NotFound("no such payment"))?;
    Ok(Json(payment_json(&p)))
}

// ---- invoices -----------------------------------------------------------------------------------

async fn list_invoices(
    State(state): State<AppState>,
    user: User,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let m = owner(&state, &user, id).await?;
    let invoices: Vec<InvoiceView> =
        store::list_invoices(&state.db, Some(m.caller.tenant_id), None, 500)
            .await?
            .iter()
            .map(InvoiceView::from)
            .collect();
    Ok(Json(json!({ "invoices": invoices })))
}

async fn tenant_invoice(
    state: &AppState,
    user: &User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<InvoiceRow, ApiError> {
    let (tenant_id, invoice_id) = both_ids(path, "no such invoice")?;
    let m = member(state, user, tenant_id, Role::Owner).await?;
    store::invoice(&state.db, Some(m.caller.tenant_id), invoice_id)
        .await?
        .ok_or(ApiError::NotFound("no such invoice"))
}

async fn get_invoice(
    State(state): State<AppState>,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<Json<InvoiceView>, ApiError> {
    let invoice = tenant_invoice(&state, &user, path).await?;
    Ok(Json(InvoiceView::from(&invoice)))
}

async fn print_invoice(
    State(state): State<AppState>,
    user: User,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Result<Response, ApiError> {
    let invoice = tenant_invoice(&state, &user, path).await?;
    Ok(html(invoice_html(
        &invoice,
        &state.config.app.name,
        "/app/v1",
    )))
}

/// An HTML page, never cached.
pub fn html(body: String) -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
        .into_response()
}

/// Escapes text for HTML.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Lines of an address, escaped, joined with `<br>`.
fn lines(text: Option<&str>) -> String {
    text.unwrap_or_default()
        .lines()
        .map(escape)
        .collect::<Vec<_>>()
        .join("<br>")
}

/// The printable invoice (a receipt once paid): plain HTML for the browser to print or save
/// as PDF. Its stylesheet and script are at `{assets}/invoice.css` and `{assets}/invoice.js`
/// (the Content-Security-Policy of the App's and the Console's hosts allows no inline style or
/// script).
pub fn invoice_html(i: &InvoiceRow, service: &str, assets: &str) -> String {
    let number = billing::invoice_number(i.number);
    let paid = i.status == "paid";
    let title = if paid { "Receipt" } else { "Invoice" };
    let date = |at: OffsetDateTime| at.date().to_string();
    let money = |amount: i64| escape(&billing::money(amount, &i.currency));
    let what = format!(
        "{} plan{}, {} to {}",
        i.plan,
        if i.kind == "upgrade" {
            " (upgrade, the rest of the period)"
        } else {
            ""
        },
        date(i.period_start),
        date(i.period_end)
    );
    let status = match i.status.as_str() {
        "paid" => format!("Paid on {}", i.paid_at.map(date).unwrap_or_default()),
        "void" => "Void: not to be paid".to_owned(),
        _ => format!("Due on {}", date(i.due_at)),
    };
    let tax = |label: &str, value: Option<&str>| {
        value
            .map(|v| format!("<p>{label}: {}</p>", escape(v)))
            .unwrap_or_default()
    };
    let vat_row = if i.vat_rate_bp > 0 || i.vat > 0 {
        format!(
            "<tr><th scope=\"row\">VAT {}%</th><td>{}</td></tr>",
            f64::from(i.vat_rate_bp) / 100.0,
            money(i.vat)
        )
    } else {
        String::new()
    };
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} {number}</title>
<link rel="stylesheet" href="{assets}/invoice.css">
<script src="{assets}/invoice.js" defer></script>
</head>
<body>
<main class="sheet {status_class}">
<header>
<div>
<p class="service">{service}</p>
<h1>{title} <span>{number}</span></h1>
<p class="status">{status_text}</p>
</div>
<button type="button" id="print">Print or save as PDF</button>
</header>
<section class="parties">
<div>
<h2>From</h2>
<p class="name">{seller_name}</p>
<p>{seller_address}</p>
{seller_tax}
</div>
<div>
<h2>To</h2>
<p class="name">{buyer_name}</p>
<p>{buyer_address}</p>
{buyer_tax}
{buyer_email}
</div>
<div>
<h2>Dates</h2>
<p>Issued {issued}</p>
<p>Period {period_start} to {period_end}</p>
</div>
</section>
<table>
<thead><tr><th scope="col">Description</th><th scope="col">Amount</th></tr></thead>
<tbody><tr><td>{what}</td><td>{subtotal}</td></tr></tbody>
<tfoot>
<tr><th scope="row">Subtotal</th><td>{subtotal}</td></tr>
{vat_row}
<tr class="total"><th scope="row">Total</th><td>{total}</td></tr>
</tfoot>
</table>
<p class="note">Amounts in {currency}. {paid_note}</p>
</main>
</body>
</html>
"#,
        status_class = escape(&i.status),
        service = escape(service),
        status_text = escape(&status),
        seller_name = escape(i.seller_name.as_deref().unwrap_or(service)),
        seller_address = lines(i.seller_address.as_deref()),
        seller_tax = tax("BIN/VAT", i.seller_tax_id.as_deref()),
        buyer_name = escape(i.buyer_name.as_deref().unwrap_or_default()),
        buyer_address = lines(i.buyer_address.as_deref()),
        buyer_tax = tax("BIN/VAT", i.buyer_tax_id.as_deref()),
        buyer_email = i
            .buyer_email
            .as_deref()
            .map(|e| format!("<p>{}</p>", escape(e)))
            .unwrap_or_default(),
        issued = date(i.issued_at),
        period_start = date(i.period_start),
        period_end = date(i.period_end),
        what = escape(&what),
        subtotal = money(i.subtotal),
        total = money(i.total),
        currency = escape(&i.currency),
        paid_note = if paid {
            "Received with thanks."
        } else {
            "Pay it from the workspace's billing page."
        },
    )
}

const INVOICE_CSS: &str = r#"
:root { color: #17241c; background: #eef1ea; font: 16px/1.5 "Hind Siliguri", system-ui, sans-serif; }
body { margin: 0; padding: 2rem 1rem; }
.sheet { max-width: 46rem; margin: 0 auto; background: #fff; padding: 2.5rem; border-top: 6px solid #1f4d36; }
.sheet.void { border-top-color: #a4472f; }
header { display: flex; justify-content: space-between; align-items: flex-start; gap: 1rem; }
.service { margin: 0; color: #1f4d36; font-weight: 700; }
h1 { margin: 0.25rem 0; font-size: 1.9rem; }
h1 span { color: #4f6355; font-weight: 500; }
.status { margin: 0; font-weight: 600; }
.paid .status { color: #1f4d36; }
.void .status { color: #a4472f; }
button { font: inherit; padding: 0.5rem 1rem; border: 1px solid #1f4d36; background: #1f4d36; color: #fff; border-radius: 6px; cursor: pointer; }
button:focus-visible { outline: 3px solid #e0b23e; outline-offset: 2px; }
.parties { display: grid; grid-template-columns: repeat(auto-fit, minmax(12rem, 1fr)); gap: 1.5rem; margin: 2rem 0; }
.parties h2 { font-size: 0.85rem; color: #4f6355; margin: 0 0 0.25rem; font-weight: 600; }
.parties p { margin: 0; }
.parties .name { font-weight: 600; }
table { width: 100%; border-collapse: collapse; }
th, td { text-align: left; padding: 0.6rem 0; border-bottom: 1px solid #d5dccf; }
td:last-child, th:last-child { text-align: right; }
thead th { font-size: 0.85rem; color: #4f6355; font-weight: 600; }
tfoot th { font-weight: 500; }
.total th, .total td { font-weight: 700; font-size: 1.15rem; border-bottom: 3px double #17241c; }
.note { color: #4f6355; font-size: 0.9rem; margin-top: 1.5rem; }
@media print {
  :root { background: #fff; }
  body { padding: 0; }
  .sheet { padding: 0; border-top: 0; }
  button { display: none; }
}
"#;

const INVOICE_JS: &str =
    "document.getElementById('print')?.addEventListener('click', () => window.print());\n";

pub async fn invoice_css() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        INVOICE_CSS,
    )
        .into_response()
}

pub async fn invoice_js() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        INVOICE_JS,
    )
        .into_response()
}

// ---- pricing ------------------------------------------------------------------------------------

/// `GET /app/v1/pricing`: the public plans, their limits and prices, and the trial.
async fn pricing(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let b = &state.config.billing;
    Ok(Json(json!({
        "plans": offered_plans(&state, None).await?,
        "trial_days": b.enabled.then_some(b.trial_days),
        "trial_plan": b.enabled.then_some(&state.config.app.workspace_plan),
        "vat_rate": f64::from(b.vat_rate_bp()) / 100.0,
        "currencies": billing::CURRENCIES,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    fn invoice() -> InvoiceRow {
        InvoiceRow {
            id: Uuid::nil(),
            tenant_id: Uuid::nil(),
            number: 7,
            kind: "renewal".into(),
            plan: "team".into(),
            currency: "BDT".into(),
            cycle: "month".into(),
            period_start: datetime!(2026-12-15 0:00 UTC),
            period_end: datetime!(2027-01-15 0:00 UTC),
            subtotal: 150_000,
            vat_rate_bp: 1500,
            vat: 22_500,
            total: 172_500,
            status: "open".into(),
            seller_name: Some("Rtl <Bd> Ltd".into()),
            seller_address: Some("House 1\nDhaka".into()),
            seller_tax_id: Some("000123456-0101".into()),
            buyer_name: Some("Acme & Sons".into()),
            buyer_address: None,
            buyer_tax_id: None,
            buyer_email: None,
            issued_at: datetime!(2026-12-11 0:00 UTC),
            due_at: datetime!(2026-12-15 0:00 UTC),
            paid_at: None,
            voided_at: None,
        }
    }

    #[test]
    fn an_invoice_prints_with_everything_escaped() {
        let page = invoice_html(&invoice(), "msgproxy", "/app/v1");
        assert!(page.contains("Invoice <span>INV-000007</span>"), "{page}");
        assert!(page.contains("Rtl &lt;Bd&gt; Ltd"));
        assert!(page.contains("Acme &amp; Sons"));
        assert!(page.contains("House 1<br>Dhaka"));
        assert!(page.contains("BDT 1,725.00"));
        assert!(page.contains("VAT 15%"));
        assert!(page.contains("Due on 2026-12-15"));
        assert!(page.contains("href=\"/app/v1/invoice.css\""));
        assert!(
            !page.contains("<style"),
            "no inline style: the CSP forbids it"
        );
        let mut paid = invoice();
        paid.status = "paid".into();
        paid.paid_at = Some(datetime!(2026-12-12 9:00 UTC));
        let page = invoice_html(&paid, "msgproxy", "/console/v1");
        assert!(page.contains("Receipt <span>INV-000007</span>"));
        assert!(page.contains("Paid on 2026-12-12"));
    }

    #[test]
    fn details_are_trimmed_and_bounded() {
        assert_eq!(detail(Some("  "), "name", 10).unwrap(), None);
        assert_eq!(
            detail(Some(" a\r\nb "), "address", 10).unwrap(),
            Some("a\nb".into())
        );
        assert!(detail(Some("x".repeat(11).as_str()), "name", 10).is_err());
        assert!(detail(Some("a\u{7}b"), "name", 10).is_err());
    }
}
