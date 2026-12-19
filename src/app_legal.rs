//! What the App's privacy policy and terms (`/privacy`, `/terms`) state about this deployment:
//! who runs it, which payment providers it uses and how long what is kept. Public, like the
//! pricing: the pages are read before anyone has an account.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::error::ApiError;
use crate::state::AppState;
use crate::{mail, store};

pub fn public_routes() -> Router<AppState> {
    Router::new().route("/app/v1/legal", get(legal))
}

async fn legal(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let c = &state.config;
    let b = &c.billing;
    let retentions = store::plan_retentions(&state.db).await?;
    let plans: Vec<Value> = store::public_plan_names(&state.db)
        .await?
        .into_iter()
        .map(|name| {
            let days = retentions.get(&name).copied().flatten();
            json!({ "name": name, "texts_kept_days": days })
        })
        .collect();
    // Only a backup service with a bucket keeps copies.
    let backup_days = store::backup_service(&state.db)
        .await?
        .filter(|s| !s.bucket.is_empty())
        .map(|s| s.keep_days);
    let mut payments = Vec::new();
    if b.enabled {
        if b.sslcommerz.is_some() {
            payments.push("SSLCommerz");
        }
        if b.stripe.is_some() {
            payments.push("Stripe");
        }
    }
    // 0 keeps them forever: null.
    let days = |d: u64| (d > 0).then_some(d);
    Ok(Json(json!({
        "service": c.app.name,
        "operator": c.legal.operator.as_ref().or(b.seller_name.as_ref()),
        "address": c.legal.address.as_ref().or(b.seller_address.as_ref()),
        "contact_email": c.legal.contact_email,
        "jurisdiction": c.legal.jurisdiction,
        "session_days": c.app.session_days,
        "deletion_grace_days": c.data.deletion_grace_days,
        "export_link_hours": c.data.export_link_hours,
        "audit_days": days(c.audit.retention_days),
        "events_days": days(c.webhooks.retention_days),
        "emails_days": mail::KEEP_EMAILS.whole_days(),
        "backup_days": backup_days,
        "trial_days": b.enabled.then_some(b.trial_days),
        "payments": payments,
        "plans": plans,
    })))
}
