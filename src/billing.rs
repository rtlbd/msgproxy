//! Billing (phase 4 of `docs/dashboard.md`): each workspace's subscription, its trial,
//! invoices, payments and the states it goes through. Reference: `docs/app-api.md#billing`,
//! `docs/operations.md#billing`.
//!
//! - Prices are plan data the operator sets (`plan set --price`); none are in the code.
//! - A workspace made in the App starts on a trial of `app.workspace_plan`
//!   (`billing.trial_days`).
//! - Renewal is manual: the workspace pays for its next period through a provider's hosted
//!   checkout (`src/payments.rs`), or by bank transfer, which an operator marks paid. No card
//!   is stored and nothing is charged on its own.
//! - When a trial or a paid period ends without a payment the subscription is `past_due`;
//!   after `billing.grace_days` it is `suspended`, and so is the tenant (`tenants.status`: its
//!   sends are refused with `402`, everything else works). A payment makes it `active` again
//!   and lifts the suspension billing made (never an operator's own).
//!
//! Applying a payment, the subscription's change and the invoice's are one transaction
//! ([`apply_payment`]); a callback that comes twice is recorded once (`payment_events`) and
//! changes nothing the second time.
//!
//! The pure rules (what happens next, the period a payment buys, a plan change, prorating) are
//! functions of their inputs and `now`, tested below; the rest applies them.

use std::time::Duration;

use serde_json::json;
use sqlx::PgConnection;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::audit::Actor;
use crate::error::ApiError;
use crate::mail;
use crate::ops::Who;
use crate::state::AppState;
use crate::store::{self, InvoiceRow, SubscriptionRow};

pub const CURRENCIES: [&str; 2] = ["BDT", "USD"];
pub const CYCLES: [&str; 2] = ["month", "year"];
/// Subscriptions the periodic check takes at a time.
const BATCH: i64 = 100;
/// The audit log's actor for what billing does on its own.
pub const COMPONENT: &str = "billing";

pub fn is_currency(s: &str) -> bool {
    CURRENCIES.contains(&s)
}

pub fn is_cycle(s: &str) -> bool {
    CYCLES.contains(&s)
}

// ---- money --------------------------------------------------------------------------------------

/// An amount in minor units as a decimal with two places: `150000` → `"1500.00"`.
pub fn decimal(amount: i64) -> String {
    let sign = if amount < 0 { "-" } else { "" };
    let a = amount.unsigned_abs();
    format!("{sign}{}.{:02}", a / 100, a % 100)
}

/// An amount for people: `BDT 1,500.00`.
pub fn money(amount: i64, currency: &str) -> String {
    let text = decimal(amount.abs());
    let (whole, cents) = text.split_once('.').unwrap_or((&text, "00"));
    let mut grouped = String::new();
    for (i, c) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    let sign = if amount < 0 { "-" } else { "" };
    format!("{currency} {sign}{grouped}.{cents}")
}

/// A decimal amount as a provider writes it (`"1500"`, `"1500.00"`, `"1500.0000"`) in minor
/// units. `None` for anything else, or for a fraction of a minor unit.
pub fn parse_decimal(text: &str) -> Option<i64> {
    let text = text.trim();
    let (whole, frac) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (cents, rest) = frac.split_at(frac.len().min(2));
    if rest.bytes().any(|b| b != b'0') {
        return None;
    }
    let cents: i64 = format!("{cents:0<2}").parse().ok()?;
    whole
        .parse::<i64>()
        .ok()?
        .checked_mul(100)?
        .checked_add(cents)
}

/// VAT on `subtotal` at `bp` basis points, rounded half up.
pub fn vat_of(subtotal: i64, bp: i32) -> i64 {
    let v = i128::from(subtotal) * i128::from(bp);
    i64::try_from((v + 5_000) / 10_000).unwrap_or(i64::MAX)
}

/// What is left of a period to pay for when moving to a dearer plan at `now`: the difference
/// of the prices for the part of the period that remains, rounded up to a minor unit. A period
/// paid for in advance (it starts after `now`) has the rest of the running one before it, at
/// the same rate: more than one period's difference is left.
pub fn prorate(
    difference: i64,
    now: OffsetDateTime,
    start: OffsetDateTime,
    end: OffsetDateTime,
) -> i64 {
    if difference <= 0 || end <= now || end <= start {
        return 0;
    }
    let total = (end - start).whole_seconds();
    let left = (end - now).whole_seconds();
    let n = i128::from(difference) * i128::from(left);
    let d = i128::from(total.max(1));
    i64::try_from((n + d - 1) / d).unwrap_or(difference)
}

// ---- calendar -----------------------------------------------------------------------------------

/// `at` plus `months` calendar months; a day that the month does not have becomes its last
/// (31 January + 1 month = 28 or 29 February).
pub fn add_months(at: OffsetDateTime, months: i32) -> OffsetDateTime {
    let d = at.date();
    let index = d.year() * 12 + i32::from(u8::from(d.month())) - 1 + months;
    let year = index.div_euclid(12);
    let month = u8::try_from(index.rem_euclid(12) + 1)
        .ok()
        .and_then(|m| time::Month::try_from(m).ok())
        .unwrap_or(time::Month::January);
    let day = d.day().min(month.length(year));
    time::Date::from_calendar_date(year, month, day)
        .map(|date| at.replace_date(date))
        .unwrap_or(at)
}

/// The end of one `cycle` that starts at `start`.
pub fn add_cycle(start: OffsetDateTime, cycle: &str) -> OffsetDateTime {
    match cycle {
        "year" => add_months(start, 12),
        _ => add_months(start, 1),
    }
}

// ---- the subscription's rules -------------------------------------------------------------------

/// The configured lengths the rules use.
#[derive(Debug, Clone, Copy)]
pub struct Policy {
    /// How long a payment may be late before the workspace is suspended.
    pub grace: time::Duration,
    /// How long before a trial or a period ends the reminder goes out.
    pub reminder: time::Duration,
}

impl Policy {
    pub fn of(config: &crate::config::BillingConfig) -> Self {
        Self {
            grace: time::Duration::days(config.grace_days),
            reminder: time::Duration::days(config.reminder_days),
        }
    }
}

/// What the periodic check does to a subscription now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The trial ends within the reminder's time: e-mail, once.
    RemindTrialEnding { ends_at: OffsetDateTime },
    /// The paid period ends within the reminder's time: e-mail, once.
    RemindRenewal { ends_at: OffsetDateTime },
    /// The trial or the period ended unpaid: `past_due` since then.
    PastDue { since: OffsetDateTime },
    /// The trial or the period ended, and the next one costs nothing: it starts at once.
    RenewFree { from: OffsetDateTime },
    /// The trial or the period ended and the subscription was cancelled for then.
    Cancel,
    /// A period paid for in advance at another plan's price started: the tenant moves to it.
    SwitchPlan { plan_at: OffsetDateTime },
    /// The payment is later than the grace period: `suspended`, and so is the tenant.
    Suspend,
}

/// What happens to `s` at `now`. `renewal_price`: what its next period costs (`None`: the plan
/// has no price in its currency and cycle, so it cannot be paid for).
pub fn next_step(
    s: &SubscriptionRow,
    renewal_price: Option<i64>,
    now: OffsetDateTime,
    policy: Policy,
) -> Option<Step> {
    let ends = |end: OffsetDateTime, remind: Step| -> Option<Step> {
        if end <= now {
            Some(if s.cancel_at_period_end {
                Step::Cancel
            } else if renewal_price == Some(0) {
                Step::RenewFree { from: end }
            } else {
                Step::PastDue { since: end }
            })
        } else if end - policy.reminder <= now
            && s.reminded_for != Some(end)
            && !s.cancel_at_period_end
            && renewal_price != Some(0)
        {
            Some(remind)
        } else {
            None
        }
    };
    match s.status.as_str() {
        "trialing" => {
            let end = s.trial_ends_at?;
            ends(end, Step::RemindTrialEnding { ends_at: end })
        }
        "active" => {
            if let (Some(_), Some(at)) = (&s.next_plan, s.next_plan_at)
                && at <= now
            {
                return Some(Step::SwitchPlan { plan_at: at });
            }
            let end = s.current_period_end?;
            ends(end, Step::RemindRenewal { ends_at: end })
        }
        "past_due" => {
            let since = s.past_due_since?;
            (since + policy.grace <= now).then_some(Step::Suspend)
        }
        _ => None,
    }
}

/// When a workspace that is `past_due` is suspended.
pub fn suspends_at(s: &SubscriptionRow, policy: Policy) -> Option<OffsetDateTime> {
    (s.status == "past_due")
        .then_some(s.past_due_since)
        .flatten()
        .map(|since| since + policy.grace)
}

/// The period a renewal paid at `now` buys: it follows what is already paid for (the rest of a
/// trial, or of the current period), or starts now when nothing is.
pub fn paid_period(
    s: &SubscriptionRow,
    cycle: &str,
    now: OffsetDateTime,
) -> (OffsetDateTime, OffsetDateTime) {
    let base = match s.status.as_str() {
        "trialing" => s.trial_ends_at,
        "active" => s.current_period_end,
        _ => None,
    }
    .unwrap_or(now);
    let start = base.max(now);
    (start, add_cycle(start, cycle))
}

/// How a change of plan is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanMove {
    /// The plan it is on: a change waiting for the end of the period is called off.
    Same,
    /// At once, with nothing to pay now: during a trial, or with no paid period running (the
    /// next payment is at the new plan's price).
    Now,
    /// A cheaper plan while a paid period runs: at the end of that period.
    AtPeriodEnd,
    /// A dearer plan while a paid period runs: at once, once the rest of the period is paid
    /// for at the difference (`amount`, before VAT).
    Upgrade { amount: i64 },
}

/// How `s` moves to a plan costing `new_price` (it costs `current_price` now), at `now`.
pub fn plan_move(
    s: &SubscriptionRow,
    same_plan: bool,
    current_price: Option<i64>,
    new_price: i64,
    now: OffsetDateTime,
) -> PlanMove {
    if same_plan {
        return PlanMove::Same;
    }
    if s.status != "active" {
        return PlanMove::Now;
    }
    let (Some(start), Some(end)) = (s.current_period_start, s.current_period_end) else {
        return PlanMove::Now;
    };
    let current = current_price.unwrap_or(0);
    if new_price <= current {
        return PlanMove::AtPeriodEnd;
    }
    match prorate(new_price - current, now, start, end) {
        0 => PlanMove::Now,
        amount => PlanMove::Upgrade { amount },
    }
}

// ---- starting a subscription --------------------------------------------------------------------

/// Starts a new workspace's subscription, in the transaction that creates it: a trial of
/// `billing.trial_days` (with none, its first payment is due at once). Nothing without
/// `billing.enabled`: such a workspace is not billed.
pub async fn start_subscription(
    conn: &mut PgConnection,
    state: &AppState,
    tenant_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    let b = &state.config.billing;
    if !b.enabled {
        return Ok(());
    }
    let ends = now + time::Duration::days(b.trial_days);
    store::insert_subscription(&mut *conn, tenant_id, &b.currency, ends, now).await
}

// ---- invoices -----------------------------------------------------------------------------------

fn no_price(plan: &str, currency: &str, cycle: &str) -> ApiError {
    ApiError::conflict(
        "no_price",
        format!("the plan {plan:?} has no price in {currency} per {cycle}"),
    )
}

/// Issues an invoice for `plan` over `[start, end)` at `subtotal`, with VAT, the seller from
/// the configuration and the buyer from the subscription.
#[allow(clippy::too_many_arguments)] // each is one field of the invoice
async fn issue(
    conn: &mut PgConnection,
    state: &AppState,
    s: &SubscriptionRow,
    kind: &str,
    plan: &str,
    cycle: &str,
    (start, end): (OffsetDateTime, OffsetDateTime),
    subtotal: i64,
    now: OffsetDateTime,
) -> sqlx::Result<InvoiceRow> {
    let b = &state.config.billing;
    let bp = b.vat_rate_bp();
    let label = store::tenant_label(&mut *conn, s.tenant_id).await?;
    let buyer_name = s.billing_name.clone().unwrap_or(label);
    store::insert_invoice(
        conn,
        &store::NewInvoice {
            tenant_id: s.tenant_id,
            kind,
            plan,
            currency: &s.currency,
            cycle,
            period_start: start,
            period_end: end,
            subtotal,
            vat_rate_bp: bp,
            vat: vat_of(subtotal, bp),
            seller_name: b.seller_name.as_deref(),
            seller_address: b.seller_address.as_deref(),
            seller_tax_id: b.seller_tax_id.as_deref(),
            buyer_name: Some(&buyer_name),
            buyer_address: s.billing_address.as_deref(),
            buyer_tax_id: s.billing_tax_id.as_deref(),
            buyer_email: s.billing_email.as_deref(),
            due_at: start,
            now,
        },
    )
    .await
}

/// The plan a renewal is for: the one waiting for the period's end, else the current one.
pub fn renewal_plan(s: &SubscriptionRow) -> &str {
    s.next_plan.as_deref().unwrap_or(&s.plan)
}

/// The open invoice for the next period, issued now if there is none. The subscription must be
/// locked by the caller.
pub async fn renewal_invoice(
    conn: &mut PgConnection,
    state: &AppState,
    s: &SubscriptionRow,
    now: OffsetDateTime,
) -> Result<InvoiceRow, ApiError> {
    if let Some(open) = store::lock_open_invoice(&mut *conn, s.tenant_id, "renewal").await? {
        return Ok(open);
    }
    let plan = renewal_plan(s).to_owned();
    let price = store::plan_price(&mut *conn, &plan, &s.currency, &s.cycle)
        .await?
        .ok_or_else(|| no_price(&plan, &s.currency, &s.cycle))?;
    let period = paid_period(s, &s.cycle, now);
    Ok(issue(
        conn, state, s, "renewal", &plan, &s.cycle, period, price, now,
    )
    .await?)
}

/// Issues the invoice of an upgrade to `plan` for the rest of the current period, replacing an
/// open one.
pub async fn upgrade_invoice(
    conn: &mut PgConnection,
    state: &AppState,
    s: &SubscriptionRow,
    plan: &str,
    amount: i64,
    now: OffsetDateTime,
) -> sqlx::Result<InvoiceRow> {
    store::void_open_invoices(&mut *conn, s.tenant_id, Some("upgrade"), now).await?;
    let end = s.current_period_end.unwrap_or(now);
    let start = now.min(end - time::Duration::SECOND);
    issue(
        conn,
        state,
        s,
        "upgrade",
        plan,
        &s.cycle,
        (start, end),
        amount,
        now,
    )
    .await
}

// ---- e-mail -------------------------------------------------------------------------------------

fn date_text(at: OffsetDateTime) -> String {
    at.date().to_string()
}

/// The workspace's billing page in the App.
pub fn billing_link(state: &AppState, tenant_id: Uuid) -> String {
    let app = state.config.app.url.as_deref().unwrap_or_default();
    format!("{app}/w/{tenant_id}/billing")
}

/// Queues `email` to the workspace's owner and billing address.
async fn send(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    email: &mail::Email,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    for to in store::billing_recipients(&mut *conn, tenant_id).await? {
        store::enqueue_email(&mut *conn, &to, &email.subject, &email.body, now).await?;
    }
    Ok(())
}

// ---- the periodic check -------------------------------------------------------------------------

/// Applies what is due now to every subscription that has something due. Safe with several
/// instances: each subscription is taken with `SKIP LOCKED` and decided again under its lock.
/// Returns how many changed.
pub async fn tick(state: &AppState, now: OffsetDateTime) -> anyhow::Result<usize> {
    let policy = Policy::of(&state.config.billing);
    let mut changed = 0;
    let mut after = None;
    loop {
        // Paged by id: a subscription left as it is (nothing to do, or another instance holds
        // it) is not read again, and never keeps the ones after it waiting.
        let due = store::due_subscriptions(
            &state.db,
            now,
            now + policy.reminder,
            now - policy.grace,
            after,
            BATCH,
        )
        .await?;
        let Some(last) = due.last().copied() else {
            return Ok(changed);
        };
        for tenant_id in &due {
            if step_one(state, *tenant_id, now, policy).await? {
                changed += 1;
            }
        }
        if i64::try_from(due.len()).unwrap_or(0) < BATCH {
            return Ok(changed);
        }
        after = Some(last);
    }
}

/// Decides and applies one subscription's step, under its lock. `false` when there was
/// nothing to do (or another instance holds it).
async fn step_one(
    state: &AppState,
    tenant_id: Uuid,
    now: OffsetDateTime,
    policy: Policy,
) -> anyhow::Result<bool> {
    let mut tx = state.db.begin().await?;
    let Some(s) = store::try_lock_subscription(&mut tx, tenant_id).await? else {
        return Ok(false);
    };
    // A workspace being deleted is neither reminded, charged nor suspended: if the deletion is
    // cancelled, the next check picks it up where it is.
    if store::tenant_status(&mut *tx, tenant_id).await? == "deleting" {
        return Ok(false);
    }
    let price = store::plan_price(&mut *tx, renewal_plan(&s), &s.currency, &s.cycle).await?;
    let Some(step) = next_step(&s, price, now, policy) else {
        return Ok(false);
    };
    apply_step(&mut tx, state, &s, step, now, policy).await?;
    tx.commit().await?;
    Ok(true)
}

/// The reasons billing gives the tenant's suspension start with this, and only such a
/// suspension is lifted by billing: an operator may have reinstated the tenant and suspended it
/// again for a reason of their own since.
pub const SUSPENSION_REASON_PREFIX: &str = "billing: ";

/// Lifts the tenant's suspension if billing made it (its reason is billing's), never an
/// operator's own.
pub async fn lift_suspension(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    let (status, reason) = store::tenant_standing(&mut *conn, tenant_id).await?;
    if status == "suspended"
        && reason
            .as_deref()
            .is_some_and(|r| r.starts_with(SUSPENSION_REASON_PREFIX))
    {
        store::set_tenant_status(&mut *conn, tenant_id, "active", None, now).await?;
    }
    Ok(())
}

/// The tenant is suspended by billing unless it already is (by an operator): `true` when
/// billing did it, and so lifts it on payment.
async fn suspend_tenant(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    reason: &str,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    let (_, status) = store::lock_tenant_status(&mut *conn, tenant_id)
        .await?
        .unwrap_or_default();
    // An operator's suspension stays theirs; a workspace being deleted stays so.
    if matches!(status.as_str(), "suspended" | "deleting" | "deleted") {
        return Ok(false);
    }
    store::set_tenant_status(&mut *conn, tenant_id, "suspended", Some(reason), now).await
}

async fn apply_step(
    conn: &mut PgConnection,
    state: &AppState,
    s: &SubscriptionRow,
    step: Step,
    now: OffsetDateTime,
    policy: Policy,
) -> anyhow::Result<()> {
    let label = store::tenant_label(&mut *conn, s.tenant_id).await?;
    let link = billing_link(state, s.tenant_id);
    let mut u = s.update();
    let mut new_plan = None;
    let (action, email) = match step {
        Step::RemindTrialEnding { ends_at } => {
            u.reminded_for = Some(ends_at);
            (
                "billing.trial_reminder",
                mail::trial_ending(&label, &date_text(ends_at), &link),
            )
        }
        Step::RemindRenewal { ends_at } => {
            u.reminded_for = Some(ends_at);
            (
                "billing.renewal_reminder",
                mail::renewal_due(&label, &date_text(ends_at), &link),
            )
        }
        Step::SwitchPlan { plan_at } => {
            u.next_plan = None;
            u.next_plan_at = None;
            if let Some(plan) = s.next_plan.as_deref() {
                store::set_tenant_plan(&mut *conn, s.tenant_id, plan).await?;
            }
            store::update_subscription(&mut *conn, s.tenant_id, &u, now).await?;
            write_audit(
                conn,
                s.tenant_id,
                "billing.plan_switch",
                json!({ "from": s.plan, "to": s.next_plan,
                        "at": plan_at.format(&Rfc3339).unwrap_or_default() }),
                now,
            )
            .await?;
            return Ok(());
        }
        Step::PastDue { since } => {
            u.status = "past_due";
            u.past_due_since = Some(since);
            new_plan = s.next_plan.as_deref();
            u.next_plan = None;
            u.next_plan_at = None;
            store::void_open_invoices(&mut *conn, s.tenant_id, Some("upgrade"), now).await?;
            let suspends = since + policy.grace;
            (
                "billing.past_due",
                mail::payment_due(&label, &date_text(suspends.max(now)), &link),
            )
        }
        Step::RenewFree { from } => {
            u.status = "active";
            u.current_period_start = Some(from);
            u.current_period_end = Some(add_cycle(from, &s.cycle));
            u.reminded_for = None;
            new_plan = s.next_plan.as_deref();
            u.next_plan = None;
            u.next_plan_at = None;
            store::void_open_invoices(&mut *conn, s.tenant_id, None, now).await?;
            write_audit(
                conn,
                s.tenant_id,
                "billing.renewed",
                json!({ "free": true }),
                now,
            )
            .await?;
            if let Some(plan) = new_plan {
                store::set_tenant_plan(&mut *conn, s.tenant_id, plan).await?;
            }
            store::update_subscription(&mut *conn, s.tenant_id, &u, now).await?;
            return Ok(());
        }
        Step::Cancel => {
            u.status = "cancelled";
            u.cancel_at_period_end = false;
            u.next_plan = None;
            u.next_plan_at = None;
            u.suspended_tenant =
                suspend_tenant(conn, s.tenant_id, "billing: the subscription ended", now).await?
                    || s.suspended_tenant;
            store::void_open_invoices(&mut *conn, s.tenant_id, None, now).await?;
            (
                "billing.cancelled",
                mail::subscription_cancelled(&label, &link),
            )
        }
        Step::Suspend => {
            u.status = "suspended";
            u.suspended_tenant = suspend_tenant(conn, s.tenant_id, "billing: payment overdue", now)
                .await?
                || s.suspended_tenant;
            (
                "billing.suspended",
                mail::suspended_for_payment(&label, &link),
            )
        }
    };
    if let Some(plan) = new_plan {
        store::set_tenant_plan(&mut *conn, s.tenant_id, plan).await?;
    }
    store::update_subscription(&mut *conn, s.tenant_id, &u, now).await?;
    write_audit(
        conn,
        s.tenant_id,
        action,
        json!({ "status": u.status, "plan": new_plan }),
        now,
    )
    .await?;
    send(conn, s.tenant_id, &email, now).await?;
    Ok(())
}

async fn write_audit(
    conn: &mut PgConnection,
    tenant_id: Uuid,
    action: &str,
    detail: serde_json::Value,
    now: OffsetDateTime,
) -> sqlx::Result<()> {
    let actor = Actor::System {
        component: COMPONENT,
    };
    let target = tenant_id.to_string();
    Who::cli(&actor)
        .record(
            Some(tenant_id),
            action,
            Some(("subscription", &target)),
            detail,
            now,
        )
        .write(&mut *conn)
        .await
}

/// Checks the subscriptions every `billing.interval_secs` until cancelled.
pub async fn run_worker(state: AppState, cancel: CancellationToken) {
    let every = Duration::from_secs(state.config.billing.interval_secs);
    loop {
        match tick(&state, OffsetDateTime::now_utc()).await {
            Ok(0) => {}
            Ok(changed) => tracing::info!(changed, "billing: subscriptions moved on"),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "billing: the periodic check failed")
            }
        }
        tokio::select! {
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(every) => {}
        }
    }
}

// ---- payments -----------------------------------------------------------------------------------

/// What applying a payment did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// Paid: the invoice and the subscription changed with it.
    Paid { invoice: Box<InvoiceRow> },
    /// It was already paid: nothing changed.
    AlreadyPaid,
    /// The money cannot be applied on its own (the invoice is no longer open, …): the payment
    /// waits for an operator (`review`) with this reason.
    Review(String),
    /// No such payment.
    Missing,
}

/// Puts a payment aside for an operator: money arrived that is not applied.
pub async fn review(
    conn: &mut PgConnection,
    payment_id: Uuid,
    provider_payment: Option<&str>,
    reason: &str,
    who: Who<'_>,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    let changed = store::set_payment_status(
        &mut *conn,
        payment_id,
        "review",
        &["pending", "failed", "cancelled", "review"],
        provider_payment,
        Some(reason),
        now,
    )
    .await?;
    if changed && let Some(p) = store::payment(&mut *conn, None, payment_id).await? {
        let target = payment_id.to_string();
        who.record(
            Some(p.tenant_id),
            "billing.payment_review",
            Some(("payment", &target)),
            json!({ "reason": reason, "provider": p.provider, "amount": p.amount,
                    "currency": p.currency }),
            now,
        )
        .write(&mut *conn)
        .await?;
    }
    Ok(changed)
}

/// Applies a payment that is proven paid, in the caller's transaction: the payment, its
/// invoice, the subscription (a renewal buys the next period and makes it `active`, lifting a
/// suspension billing made; an upgrade moves the tenant to the plan at once), the audit record
/// and the receipt. A payment already paid changes nothing.
pub async fn apply_payment(
    conn: &mut PgConnection,
    state: &AppState,
    payment_id: Uuid,
    provider_payment: Option<&str>,
    who: Who<'_>,
    now: OffsetDateTime,
) -> sqlx::Result<Applied> {
    // Locks in the order every billing change takes them: the subscription (with its
    // tenant), then the payment, then the invoice.
    let Some(unlocked) = store::payment(&mut *conn, None, payment_id).await? else {
        return Ok(Applied::Missing);
    };
    let subscription = store::lock_subscription(&mut *conn, unlocked.tenant_id).await?;
    let Some(payment) = store::lock_payment(&mut *conn, payment_id).await? else {
        return Ok(Applied::Missing);
    };
    if payment.status == "paid" {
        return Ok(Applied::AlreadyPaid);
    }
    let Some(invoice) = store::lock_invoice(&mut *conn, payment.invoice_id).await? else {
        return Ok(Applied::Missing);
    };
    let Some(s) = subscription else {
        let reason = "the workspace has no subscription".to_owned();
        review(conn, payment_id, provider_payment, &reason, who, now).await?;
        return Ok(Applied::Review(reason));
    };
    if invoice.status != "open" {
        let reason = format!(
            "invoice {} is {} (another payment paid it, or the plan changed): refund this \
             payment or apply it by hand",
            invoice_number(invoice.number),
            invoice.status
        );
        review(conn, payment_id, provider_payment, &reason, who, now).await?;
        return Ok(Applied::Review(reason));
    }
    if !store::plan_exists(&mut *conn, &invoice.plan).await? {
        let reason = format!("the plan {:?} no longer exists", invoice.plan);
        review(conn, payment_id, provider_payment, &reason, who, now).await?;
        return Ok(Applied::Review(reason));
    }
    let mut u = s.update();
    let mut plan_now = None;
    let (start, end) = if invoice.kind == "upgrade" {
        plan_now = Some(invoice.plan.as_str());
        u.next_plan = None;
        u.next_plan_at = None;
        // A renewal still open was priced at the plan it leaves.
        store::void_open_invoices(&mut *conn, s.tenant_id, Some("renewal"), now).await?;
        (invoice.period_start, invoice.period_end)
    } else {
        // An upgrade still open was priced for the period that ran when it was asked for, not
        // for the one this pays for: asked for again, it is priced for both.
        store::void_open_invoices(&mut *conn, s.tenant_id, Some("upgrade"), now).await?;
        let (start, end) = paid_period(&s, &invoice.cycle, now);
        u.status = "active";
        u.cycle = &invoice.cycle;
        u.current_period_start = Some(start);
        u.current_period_end = Some(end);
        u.past_due_since = None;
        u.reminded_for = None;
        u.cancel_at_period_end = false;
        if start <= now {
            plan_now = Some(invoice.plan.as_str());
            u.next_plan = None;
            u.next_plan_at = None;
        } else if invoice.plan != s.plan {
            // Paid in advance at another plan's price: the tenant moves to it when the period
            // it paid for starts (or stays with an earlier one already paid for it).
            u.next_plan = Some(invoice.plan.as_str());
            u.next_plan_at = match (s.next_plan.as_deref(), s.next_plan_at) {
                (Some(plan), Some(at)) if plan == invoice.plan => Some(at),
                _ => Some(start),
            };
        } else {
            u.next_plan = None;
            u.next_plan_at = None;
        }
        if s.suspended_tenant {
            lift_suspension(&mut *conn, s.tenant_id, now).await?;
            u.suspended_tenant = false;
        }
        (start, end)
    };
    if let Some(plan) = plan_now
        && plan != s.plan
    {
        store::set_tenant_plan(&mut *conn, s.tenant_id, plan).await?;
    }
    store::update_subscription(&mut *conn, s.tenant_id, &u, now).await?;
    store::mark_invoice_paid(&mut *conn, invoice.id, start, end, now).await?;
    store::set_payment_status(
        &mut *conn,
        payment_id,
        "paid",
        &["pending", "failed", "cancelled", "review"],
        provider_payment,
        None,
        now,
    )
    .await?;
    let target = payment_id.to_string();
    who.record(
        Some(s.tenant_id),
        "billing.payment",
        Some(("payment", &target)),
        json!({
            "invoice": invoice_number(invoice.number), "kind": invoice.kind, "plan": invoice.plan,
            "amount": payment.amount, "currency": payment.currency, "provider": payment.provider,
            "provider_payment": provider_payment,
            "period_end": end.format(&Rfc3339).unwrap_or_default(),
        }),
        now,
    )
    .write(&mut *conn)
    .await?;
    let label = store::tenant_label(&mut *conn, s.tenant_id).await?;
    let email = mail::receipt(
        &label,
        &invoice_number(invoice.number),
        &money(payment.amount, &payment.currency),
        &date_text(if invoice.kind == "upgrade" {
            s.current_period_end.unwrap_or(end)
        } else {
            end
        }),
        &billing_link(state, s.tenant_id),
    );
    send(conn, s.tenant_id, &email, now).await?;
    let paid = store::lock_invoice(&mut *conn, invoice.id)
        .await?
        .unwrap_or(invoice);
    Ok(Applied::Paid {
        invoice: Box::new(paid),
    })
}

/// A payment the provider says did not go through (`failed`) or that the person abandoned
/// (`cancelled`). Only a pending payment changes, so a late or repeated callback undoes
/// nothing; a failure is e-mailed. Returns whether it changed.
pub async fn payment_failed(
    state: &AppState,
    payment_id: Uuid,
    status: &str,
    detail: &str,
    now: OffsetDateTime,
) -> sqlx::Result<bool> {
    let mut tx = state.db.begin().await?;
    let changed = store::set_payment_status(
        &mut *tx,
        payment_id,
        status,
        &["pending"],
        None,
        Some(detail),
        now,
    )
    .await?;
    if changed && let Some(p) = store::payment(&mut *tx, None, payment_id).await? {
        let actor = Actor::System {
            component: COMPONENT,
        };
        let target = payment_id.to_string();
        Who::cli(&actor)
            .record(
                Some(p.tenant_id),
                if status == "failed" {
                    "billing.payment_failed"
                } else {
                    "billing.payment_cancelled"
                },
                Some(("payment", &target)),
                json!({ "provider": p.provider, "amount": p.amount, "currency": p.currency,
                        "detail": detail }),
                now,
            )
            .write(&mut *tx)
            .await?;
        if status == "failed" {
            let label = store::tenant_label(&mut *tx, p.tenant_id).await?;
            let email = mail::payment_failed(
                &label,
                &money(p.amount, &p.currency),
                &billing_link(state, p.tenant_id),
            );
            send(&mut tx, p.tenant_id, &email, now).await?;
        }
    }
    tx.commit().await?;
    Ok(changed)
}

/// An invoice's number as printed: `INV-000042`.
pub fn invoice_number(n: i64) -> String {
    format!("INV-{n:06}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    fn sub(status: &str) -> SubscriptionRow {
        SubscriptionRow {
            tenant_id: Uuid::nil(),
            plan: "team".into(),
            status: status.into(),
            currency: "BDT".into(),
            cycle: "month".into(),
            trial_ends_at: None,
            current_period_start: None,
            current_period_end: None,
            cancel_at_period_end: false,
            next_plan: None,
            next_plan_at: None,
            past_due_since: None,
            suspended_tenant: false,
            reminded_for: None,
            billing_name: None,
            billing_address: None,
            billing_tax_id: None,
            billing_email: None,
            status_changed_at: datetime!(2026-12-01 0:00 UTC),
            created_at: datetime!(2026-12-01 0:00 UTC),
        }
    }

    const POLICY: Policy = Policy {
        grace: time::Duration::days(7),
        reminder: time::Duration::days(3),
    };

    #[test]
    fn amounts_are_written_and_read_in_minor_units() {
        assert_eq!(decimal(150_000), "1500.00");
        assert_eq!(decimal(5), "0.05");
        assert_eq!(money(123_456_789, "BDT"), "BDT 1,234,567.89");
        assert_eq!(money(1500, "USD"), "USD 15.00");
        assert_eq!(money(0, "USD"), "USD 0.00");
        assert_eq!(parse_decimal("1500"), Some(150_000));
        assert_eq!(parse_decimal("1500.5"), Some(150_050));
        assert_eq!(parse_decimal("1500.00"), Some(150_000));
        assert_eq!(parse_decimal(" 1500.0000 "), Some(150_000));
        for bad in ["", "1500.001", "-5", "1,500", "abc", "1.2.3", ".50", "15e2"] {
            assert_eq!(parse_decimal(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn vat_is_rounded_half_up() {
        assert_eq!(vat_of(150_000, 1500), 22_500);
        assert_eq!(vat_of(1, 5000), 1);
        assert_eq!(vat_of(1, 4999), 0);
        assert_eq!(vat_of(100, 0), 0);
    }

    #[test]
    fn months_end_on_the_last_day_they_have() {
        assert_eq!(
            add_months(datetime!(2027-01-31 10:00 UTC), 1),
            datetime!(2027-02-28 10:00 UTC)
        );
        assert_eq!(
            add_months(datetime!(2028-01-31 10:00 UTC), 1),
            datetime!(2028-02-29 10:00 UTC)
        );
        assert_eq!(
            add_months(datetime!(2026-12-15 0:00 UTC), 1),
            datetime!(2027-01-15 0:00 UTC)
        );
        assert_eq!(
            add_cycle(datetime!(2026-12-15 0:00 UTC), "year"),
            datetime!(2027-12-15 0:00 UTC)
        );
    }

    #[test]
    fn an_upgrade_pays_the_difference_for_what_is_left() {
        let start = datetime!(2026-12-01 0:00 UTC);
        let end = datetime!(2026-12-31 0:00 UTC);
        // Half the period left: half the difference.
        assert_eq!(
            prorate(1000, datetime!(2026-12-16 0:00 UTC), start, end),
            500
        );
        // Rounded up to a minor unit.
        assert_eq!(prorate(1, datetime!(2026-12-30 0:00 UTC), start, end), 1);
        assert_eq!(prorate(1000, end, start, end), 0);
        // Paid in advance: the rest of the running period comes on top, at the same rate.
        assert_eq!(
            prorate(1000, datetime!(2026-11-16 0:00 UTC), start, end),
            1500
        );
        assert_eq!(prorate(-5, start, start, end), 0);
    }

    #[test]
    fn a_trial_reminds_once_then_falls_due() {
        let mut s = sub("trialing");
        let end = datetime!(2026-12-15 0:00 UTC);
        s.trial_ends_at = Some(end);
        assert_eq!(
            next_step(&s, Some(100), datetime!(2026-12-10 0:00 UTC), POLICY),
            None
        );
        let soon = datetime!(2026-12-12 1:00 UTC);
        assert_eq!(
            next_step(&s, Some(100), soon, POLICY),
            Some(Step::RemindTrialEnding { ends_at: end })
        );
        s.reminded_for = Some(end);
        assert_eq!(next_step(&s, Some(100), soon, POLICY), None);
        assert_eq!(
            next_step(&s, Some(100), end, POLICY),
            Some(Step::PastDue { since: end })
        );
        // A plan that cannot be paid for falls due all the same.
        assert_eq!(
            next_step(&s, None, end, POLICY),
            Some(Step::PastDue { since: end })
        );
        // A free plan goes on, without reminders.
        s.reminded_for = None;
        assert_eq!(next_step(&s, Some(0), soon, POLICY), None);
        assert_eq!(
            next_step(&s, Some(0), end, POLICY),
            Some(Step::RenewFree { from: end })
        );
        // Cancelled for the end of the trial: it ends then, quietly.
        s.cancel_at_period_end = true;
        assert_eq!(next_step(&s, Some(100), soon, POLICY), None);
        assert_eq!(next_step(&s, Some(100), end, POLICY), Some(Step::Cancel));
    }

    #[test]
    fn a_paid_period_reminds_falls_due_and_is_suspended_after_the_grace() {
        let mut s = sub("active");
        let end = datetime!(2027-01-15 0:00 UTC);
        s.current_period_start = Some(datetime!(2026-12-15 0:00 UTC));
        s.current_period_end = Some(end);
        assert_eq!(
            next_step(&s, Some(100), datetime!(2027-01-13 0:00 UTC), POLICY),
            Some(Step::RemindRenewal { ends_at: end })
        );
        assert_eq!(
            next_step(&s, Some(100), end, POLICY),
            Some(Step::PastDue { since: end })
        );
        let mut due = sub("past_due");
        due.past_due_since = Some(end);
        assert_eq!(suspends_at(&due, POLICY), Some(end + POLICY.grace));
        assert_eq!(
            next_step(&due, Some(100), end + time::Duration::days(6), POLICY),
            None
        );
        assert_eq!(
            next_step(&due, Some(100), end + POLICY.grace, POLICY),
            Some(Step::Suspend)
        );
        for done in ["suspended", "cancelled"] {
            let mut s = sub(done);
            s.past_due_since = Some(end);
            assert_eq!(
                next_step(&s, Some(100), end + time::Duration::days(400), POLICY),
                None
            );
        }
    }

    #[test]
    fn a_plan_paid_for_in_advance_takes_over_when_its_period_starts() {
        let mut s = sub("active");
        let start = datetime!(2027-01-15 0:00 UTC);
        s.current_period_start = Some(start);
        s.current_period_end = Some(datetime!(2027-02-15 0:00 UTC));
        s.next_plan = Some("lite".into());
        s.next_plan_at = Some(start);
        let before = datetime!(2027-01-14 0:00 UTC);
        assert_eq!(next_step(&s, Some(100), before, POLICY), None);
        assert_eq!(
            next_step(&s, Some(100), start, POLICY),
            Some(Step::SwitchPlan { plan_at: start })
        );
        // A change waiting for the period's end does not take over before it.
        s.next_plan_at = None;
        assert_eq!(next_step(&s, Some(100), start, POLICY), None);
    }

    #[test]
    fn a_payment_buys_the_period_after_what_is_paid_for() {
        let now = datetime!(2026-12-10 12:00 UTC);
        let mut trial = sub("trialing");
        trial.trial_ends_at = Some(datetime!(2026-12-20 0:00 UTC));
        assert_eq!(
            paid_period(&trial, "month", now),
            (
                datetime!(2026-12-20 0:00 UTC),
                datetime!(2027-01-20 0:00 UTC)
            )
        );
        let mut active = sub("active");
        active.current_period_end = Some(datetime!(2026-12-31 0:00 UTC));
        assert_eq!(
            paid_period(&active, "year", now).1,
            datetime!(2027-12-31 0:00 UTC)
        );
        // Late: the period starts when it is paid.
        for late in ["past_due", "suspended", "cancelled"] {
            let mut s = sub(late);
            s.current_period_end = Some(datetime!(2026-11-30 0:00 UTC));
            assert_eq!(
                paid_period(&s, "month", now),
                (now, datetime!(2027-01-10 12:00 UTC))
            );
        }
        // A trial that already ended does not start the period in the past.
        trial.trial_ends_at = Some(datetime!(2026-12-01 0:00 UTC));
        assert_eq!(paid_period(&trial, "month", now).0, now);
    }

    #[test]
    fn plans_change_at_once_at_the_periods_end_or_after_paying_the_difference() {
        let now = datetime!(2026-12-16 0:00 UTC);
        let mut s = sub("active");
        s.current_period_start = Some(datetime!(2026-12-01 0:00 UTC));
        s.current_period_end = Some(datetime!(2026-12-31 0:00 UTC));
        assert_eq!(plan_move(&s, true, Some(100), 500, now), PlanMove::Same);
        assert_eq!(
            plan_move(&s, false, Some(1000), 500, now),
            PlanMove::AtPeriodEnd
        );
        assert_eq!(
            plan_move(&s, false, Some(1000), 2000, now),
            PlanMove::Upgrade { amount: 500 }
        );
        // Not on a paid period: at once.
        for status in ["trialing", "past_due", "suspended", "cancelled"] {
            assert_eq!(
                plan_move(&sub(status), false, Some(1000), 2000, now),
                PlanMove::Now,
                "{status}"
            );
        }
    }

    #[test]
    fn invoice_numbers_are_padded() {
        assert_eq!(invoice_number(42), "INV-000042");
        assert_eq!(invoice_number(1_234_567), "INV-1234567");
    }
}
