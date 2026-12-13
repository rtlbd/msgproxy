//! What an operator does, shared by the CLI (`src/main.rs`) and the Console
//! (`src/console.rs`): one rule, one audit record, whichever door the operator came in by.
//!
//! Every change is written with its audit record in one transaction. Errors are
//! [`ApiError`]s: the Console answers them as they are, the CLI prints their message
//! ([`ApiError::into_cli`]).

use anyhow::anyhow;
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::audit::{Actor, Record};
use crate::breaker::Circuit;
use crate::config::{self, Config, Provider};
use crate::dispatcher;
use crate::error::ApiError;
use crate::meta::MetaClient;
use crate::nodes::{self, NodeRegistry};
use crate::openwa::NodeClient;
use crate::state::AppState;
use crate::store::{self, PlanRow};
use crate::webhooks;

/// Who acts, for the audit records: the operator, and the request when there is one.
#[derive(Debug, Clone, Copy)]
pub struct Who<'a> {
    pub actor: &'a Actor,
    pub ip: Option<&'a str>,
    pub request_id: Option<&'a str>,
}

impl<'a> Who<'a> {
    /// An operator at the terminal.
    pub fn cli(actor: &'a Actor) -> Self {
        Self {
            actor,
            ip: None,
            request_id: None,
        }
    }

    pub fn record(
        &self,
        tenant_id: Option<Uuid>,
        action: &'a str,
        target: Option<(&'a str, &'a str)>,
        detail: serde_json::Value,
        at: OffsetDateTime,
    ) -> Record<'a> {
        Record {
            actor: self.actor,
            tenant_id,
            action,
            target,
            detail,
            ip: self.ip,
            request_id: self.request_id,
            at,
        }
    }
}

fn invalid(code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::invalid(code, message)
}

// ---- plans --------------------------------------------------------------------------------------

/// A limit as given: a number, or `None` for no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitArg(pub Option<i64>);

/// A limit on the command line: a number, or `none` for no limit.
pub fn parse_limit(s: &str) -> Result<LimitArg, String> {
    match s.to_ascii_lowercase().as_str() {
        "none" | "unlimited" => Ok(LimitArg(None)),
        text => match text.parse::<i64>() {
            Ok(n) if n >= 0 => Ok(LimitArg(Some(n))),
            _ => Err("expected a number that is not negative, or `none`".into()),
        },
    }
}

/// A change of a plan's limits. A limit that is `None` keeps its value; `Some(LimitArg(None))`
/// removes it.
#[derive(Debug, Clone, Default)]
pub struct PlanChange {
    pub requests_per_minute: Option<LimitArg>,
    pub burst: Option<LimitArg>,
    pub messages_per_day: Option<LimitArg>,
    pub messages_per_month: Option<LimitArg>,
    pub max_queued: Option<LimitArg>,
    pub max_sessions: Option<LimitArg>,
    /// Offered on the pricing page (`Some`), or as it was.
    pub public: Option<bool>,
    /// Days message texts are kept (`Some(LimitArg(None))`: forever), or as it was.
    pub retention_days: Option<LimitArg>,
    /// Prices to set or (amount `None`) remove; the others stay.
    pub prices: Vec<PriceChange>,
}

/// A plan's price for one currency and period length: set, or removed (`amount` `None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceChange {
    pub currency: String,
    /// `month` or `year`.
    pub cycle: String,
    /// In the currency's minor unit (poisha, cents).
    pub amount: Option<i64>,
}

/// A price on the command line: `BDT:month:1500` (in the currency's unit, up to two decimals)
/// or `USD:year:none` to remove it.
pub fn parse_price(s: &str) -> Result<PriceChange, String> {
    let mut parts = s.split(':');
    let (Some(currency), Some(cycle), Some(amount), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("expected CURRENCY:INTERVAL:AMOUNT, e.g. BDT:month:1500".into());
    };
    let change = PriceChange {
        currency: currency.to_ascii_uppercase(),
        cycle: cycle.to_ascii_lowercase(),
        amount: match amount.to_ascii_lowercase().as_str() {
            "none" => None,
            text => Some(
                crate::billing::parse_decimal(text)
                    .ok_or("the amount must be a number with up to two decimals, or `none`")?,
            ),
        },
    };
    check_price(&change)?;
    Ok(change)
}

fn check_price(p: &PriceChange) -> Result<(), String> {
    if !crate::billing::is_currency(&p.currency) {
        return Err(format!("currency {:?} must be BDT or USD", p.currency));
    }
    if !crate::billing::is_cycle(&p.cycle) {
        return Err(format!("interval {:?} must be month or year", p.cycle));
    }
    if p.amount
        .is_some_and(|a| !(0..=1_000_000_000_000).contains(&a))
    {
        return Err("a price must be 0 to 10 000 000 000".into());
    }
    Ok(())
}

/// The plan after `change`: a limit that was not given keeps its current value.
pub fn merge_plan(
    name: &str,
    current: Option<&PlanRow>,
    change: &PlanChange,
) -> Result<PlanRow, String> {
    let keep = |given: Option<LimitArg>, current: Option<i64>| given.map_or(current, |g| g.0);
    let small = |what: &str, value: Option<i64>| -> Result<Option<i32>, String> {
        match value {
            None => Ok(None),
            Some(n) => match i32::try_from(n) {
                Ok(n) if n > 0 => Ok(Some(n)),
                _ => Err(format!("{what} must be 1..={} or `none`", i32::MAX)),
            },
        }
    };
    let requests_per_minute = small(
        "--requests-per-minute",
        keep(
            change.requests_per_minute,
            current.and_then(|c| c.requests_per_minute.map(i64::from)),
        ),
    )?;
    let burst = match requests_per_minute {
        // No rate limit: a burst means nothing.
        None => {
            if matches!(change.burst, Some(LimitArg(Some(_)))) {
                return Err("--burst needs --requests-per-minute".into());
            }
            None
        }
        Some(rpm) => {
            let given = small(
                "--burst",
                keep(change.burst, current.and_then(|c| c.burst.map(i64::from))),
            )?;
            if matches!(change.burst, Some(LimitArg(None))) {
                return Err("--burst cannot be `none` while there is a rate limit".into());
            }
            Some(given.unwrap_or((rpm / 10).max(1)))
        }
    };
    let max_queued = keep(change.max_queued, current.and_then(|c| c.max_queued));
    if max_queued == Some(0) {
        return Err("--max-queued must be at least 1, or `none`".into());
    }
    // A new plan lets tenants create no sessions until it says how many.
    let max_sessions = match keep(
        change.max_sessions,
        current.map_or(Some(0), |c| c.max_sessions.map(i64::from)),
    ) {
        None => None,
        Some(n) => {
            Some(i32::try_from(n).map_err(|_| format!("--max-sessions must be 0..={}", i32::MAX))?)
        }
    };
    Ok(PlanRow {
        name: name.to_owned(),
        requests_per_minute,
        burst,
        messages_per_day: keep(
            change.messages_per_day,
            current.and_then(|c| c.messages_per_day),
        ),
        messages_per_month: keep(
            change.messages_per_month,
            current.and_then(|c| c.messages_per_month),
        ),
        max_queued,
        max_sessions,
    })
}

/// Creates a plan or changes its limits (`plan set`). Returns the plan and whether it is new.
pub async fn set_plan(
    db: &PgPool,
    who: Who<'_>,
    name: &str,
    change: &PlanChange,
) -> Result<(PlanRow, bool), ApiError> {
    if !config::is_slug(name) {
        return Err(invalid(
            "invalid_name",
            "plan name must match [a-z0-9][a-z0-9-]{0,62}",
        ));
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = db.begin().await?;
    // Locked, so that two changes of one plan do not merge into each other's old values.
    let current = store::plan_by_name_for_update(&mut tx, name).await?;
    let new = merge_plan(name, current.as_ref(), change).map_err(|e| invalid("invalid_plan", e))?;
    for price in &change.prices {
        check_price(price).map_err(|e| invalid("invalid_plan", e))?;
    }
    let retention = match change.retention_days {
        None => None,
        Some(LimitArg(None)) => Some(None),
        Some(LimitArg(Some(days))) => match i32::try_from(days) {
            Ok(d) if (1..=MAX_RETENTION_DAYS).contains(&d) => Some(Some(d)),
            _ => {
                return Err(invalid(
                    "invalid_plan",
                    format!("retention must be 1..={MAX_RETENTION_DAYS} days, or `none`"),
                ));
            }
        },
    };
    store::upsert_plan(&mut *tx, &new, now).await?;
    if let Some(days) = retention {
        store::set_plan_retention(&mut *tx, name, days).await?;
    }
    let retention_days = store::plan_retention(&mut *tx, name).await?.flatten();
    if let Some(public) = change.public {
        store::set_plan_public(&mut *tx, name, public).await?;
    }
    for p in &change.prices {
        store::set_plan_price(&mut *tx, name, &p.currency, &p.cycle, p.amount, now).await?;
    }
    let prices: Vec<serde_json::Value> = change
        .prices
        .iter()
        .map(|p| json!({ "currency": p.currency, "interval": p.cycle, "amount": p.amount }))
        .collect();
    who.record(
        None,
        "plan.set",
        Some(("plan", name)),
        json!({
            "requests_per_minute": new.requests_per_minute,
            "burst": new.burst,
            "messages_per_day": new.messages_per_day,
            "messages_per_month": new.messages_per_month,
            "max_queued": new.max_queued,
            "max_sessions": new.max_sessions,
            "public": change.public,
            "retention_days": retention_days,
            "prices": prices,
            "created": current.is_none(),
        }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((new, current.is_none()))
}

/// Longest retention a plan may have: ten years.
pub const MAX_RETENTION_DAYS: i32 = 3_650;

/// Deletes a plan no tenant is on (`plan delete`).
pub async fn delete_plan(db: &PgPool, who: Who<'_>, name: &str) -> Result<(), ApiError> {
    if name == "default" {
        return Err(ApiError::conflict(
            "default_plan",
            "the default plan cannot be deleted: new tenants start on it",
        ));
    }
    let mut tx = db.begin().await?;
    let tenants = store::plan_tenant_count(&mut *tx, name).await?;
    if tenants > 0 {
        return Err(ApiError::conflict(
            "plan_in_use",
            format!("{tenants} tenant(s) are on plan {name:?}: move them first"),
        ));
    }
    if store::delete_plan(&mut *tx, name).await? == 0 {
        return Err(ApiError::Missing(format!("no plan named {name:?}")));
    }
    who.record(
        None,
        "plan.delete",
        Some(("plan", name)),
        json!({}),
        OffsetDateTime::now_utc(),
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---- tenants ------------------------------------------------------------------------------------

fn no_tenant() -> ApiError {
    ApiError::Missing("no such tenant".into())
}

/// Moves a tenant to a plan (`tenant set-plan`).
pub async fn set_tenant_plan(
    db: &PgPool,
    who: Who<'_>,
    tenant_id: Uuid,
    plan: &str,
) -> Result<(), ApiError> {
    let mut tx = db.begin().await?;
    if store::plan_by_name(&mut *tx, plan).await?.is_none() {
        return Err(invalid("unknown_plan", format!("no plan named {plan:?}")));
    }
    if !store::set_tenant_plan(&mut *tx, tenant_id, plan).await? {
        return Err(no_tenant());
    }
    let target = tenant_id.to_string();
    who.record(
        Some(tenant_id),
        "tenant.set_plan",
        Some(("tenant", &target)),
        json!({ "plan": plan }),
        OffsetDateTime::now_utc(),
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Most characters of the reason for a suspension.
pub const MAX_REASON_CHARS: usize = 500;

/// Suspends a tenant (`suspend`: its sends are refused with `402`, everything else works) or
/// reinstates it. Returns `false` when it already was so (and nothing is recorded).
pub async fn set_tenant_suspended(
    db: &PgPool,
    who: Who<'_>,
    tenant_id: Uuid,
    suspend: bool,
    reason: Option<&str>,
) -> Result<bool, ApiError> {
    let reason = reason.map(str::trim).filter(|r| !r.is_empty());
    if reason.is_some_and(|r| r.chars().count() > MAX_REASON_CHARS || r.contains('\0')) {
        return Err(invalid(
            "invalid_reason",
            format!("the reason is at most {MAX_REASON_CHARS} characters"),
        ));
    }
    let (status, action) = if suspend {
        ("suspended", "tenant.suspend")
    } else {
        ("active", "tenant.reinstate")
    };
    let now = OffsetDateTime::now_utc();
    let mut tx = db.begin().await?;
    let (_, before) = store::lock_tenant_status(&mut tx, tenant_id)
        .await?
        .ok_or_else(no_tenant)?;
    if matches!(before.as_str(), "deleting" | "deleted") {
        return Err(ApiError::conflict(
            "workspace_deleting",
            "the tenant is being deleted: cancel the deletion first",
        ));
    }
    if before == status {
        return Ok(false);
    }
    store::set_tenant_status(&mut *tx, tenant_id, status, reason, now).await?;
    let target = tenant_id.to_string();
    who.record(
        Some(tenant_id),
        action,
        Some(("tenant", &target)),
        json!({ "reason": reason, "before": before }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// What deleting a tenant did.
#[derive(Debug, Clone, Serialize)]
pub struct DeletedTenant {
    pub name: String,
    /// Numbers it created, now deleted on their nodes (by the poller).
    pub numbers_deleted: usize,
    /// Numbers an operator had assigned to it, now unassigned.
    pub numbers_unassigned: usize,
    /// Its invoices and payments are kept, on a stub of the tenant.
    pub billing_kept: bool,
}

/// The numbers a tenant gave up.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ReleasedNumbers {
    /// Numbers it created, to be deleted on their nodes.
    pub deleted: Vec<Uuid>,
    /// Numbers an operator had assigned to it, now unassigned.
    pub unassigned: Vec<Uuid>,
}

/// Gives up every number of the tenant, in `tx`: those it created are deleted on their nodes
/// the way `DELETE /v1/sessions/{id}` does when the node is out of reach (the poller of an
/// instance that reaches the node deletes it there, `provisioning::after_poll`); those an
/// operator assigned are unassigned. Nothing is sent through them from then on: a message
/// pinned to one of them ends `unknown`, any other finds no number and ends `failed` at its
/// deadline.
pub async fn release_numbers(
    tx: &mut sqlx::PgConnection,
    tenant_id: Uuid,
    now: OffsetDateTime,
) -> sqlx::Result<ReleasedNumbers> {
    let mut released = ReleasedNumbers::default();
    for (id, node, remote_id, self_service) in
        store::tenant_session_refs(&mut *tx, tenant_id).await?
    {
        if self_service {
            store::retire_session(&mut *tx, tenant_id, id, now, true).await?;
            released.deleted.push(id);
        } else {
            store::unassign_session(&mut *tx, &node, &remote_id, now).await?;
            released.unassigned.push(id);
        }
    }
    Ok(released)
}

/// Deletes a suspended tenant (or one being deleted) at once (`tenant delete`): everything that
/// belongs to it, keys, messages, events, members and audit records, but its invoices and
/// payments, which stay for the law on a stub of the tenant. `confirm` must be its name. Its
/// numbers are given up ([`release_numbers`]). The record of the deletion belongs to no
/// tenant, so it stays. The files of its exports in `export_dir` are deleted.
pub async fn delete_tenant(
    db: &PgPool,
    who: Who<'_>,
    tenant_id: Uuid,
    confirm: &str,
    export_dir: Option<&std::path::Path>,
) -> Result<DeletedTenant, ApiError> {
    let now = OffsetDateTime::now_utc();
    let mut tx = db.begin().await?;
    let (name, status) = store::lock_tenant_status(&mut tx, tenant_id)
        .await?
        .ok_or_else(no_tenant)?;
    if status == "deleted" {
        return Err(no_tenant());
    }
    if confirm != name {
        return Err(invalid(
            "confirmation",
            format!("type the tenant's name, {name:?}, to confirm"),
        ));
    }
    if status != "suspended" && status != "deleting" {
        return Err(ApiError::conflict(
            "not_suspended",
            "suspend the tenant first: deleting it cannot be undone",
        ));
    }
    let released = release_numbers(&mut tx, tenant_id, now).await?;
    let files = store::tenant_export_paths(&mut *tx, tenant_id).await?;
    let purged = store::purge_tenant(&mut tx, tenant_id, now).await?;
    let deleted = DeletedTenant {
        name: name.clone(),
        numbers_deleted: released.deleted.len(),
        numbers_unassigned: released.unassigned.len(),
        billing_kept: purged == store::Purged::Stub,
    };
    let target = tenant_id.to_string();
    who.record(
        None,
        "tenant.delete",
        Some(("tenant", &target)),
        json!({
            "name": name,
            "numbers_deleted": deleted.numbers_deleted,
            "numbers_unassigned": deleted.numbers_unassigned,
            "billing_kept": deleted.billing_kept,
        }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    crate::exports::remove_files(export_dir, &files).await;
    Ok(deleted)
}

// ---- nodes --------------------------------------------------------------------------------------

/// A node as `node list` and the Console show it.
#[derive(Debug, Clone, Serialize)]
pub struct NodeInfo {
    pub name: String,
    /// `config`, `database`, or `unusable` (defined in the database but not usable here).
    pub source: &'static str,
    /// `yes`, `disabled` or `no` (not usable).
    pub in_use: &'static str,
    pub provider: String,
    pub sessions: i64,
    pub assigned_sessions: i64,
    pub max_sessions: Option<i64>,
    /// `closed`, `open` or `probing` (the open period is over; the next call decides), as
    /// `Circuit::as_str`.
    pub circuit: &'static str,
    pub consecutive_failures: i32,
    #[serde(with = "time::serde::rfc3339::option")]
    pub circuit_open_until: Option<OffsetDateTime>,
    pub circuit_trips: i32,
    #[serde(with = "time::serde::rfc3339::option")]
    pub circuit_opened_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub failing_since: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_success_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_failure_at: Option<OffsetDateTime>,
    pub last_error: Option<String>,
    /// Whether it was ever polled (it has a row in the database).
    pub polled: bool,
}

/// Every node: those this process can use, and those the database defines but this process
/// cannot use (no key, a bad definition): that is where an operator looks for them.
pub async fn list_nodes(
    db: &PgPool,
    registry: &NodeRegistry,
    now: OffsetDateTime,
) -> Result<Vec<NodeInfo>, ApiError> {
    let rows = store::all_nodes(db).await?;
    let counts = store::node_session_counts(db).await?;
    let nodes = registry.snapshot();
    let mut names: Vec<&String> = nodes.keys().collect();
    for row in rows.iter().filter(|r| r.managed) {
        if !nodes.contains_key(&row.name) {
            names.push(&row.name);
        }
    }
    names.sort();
    Ok(names
        .into_iter()
        .map(|name| {
            let known = nodes.get(name);
            let row = rows.iter().find(|r| &r.name == name);
            let (sessions, assigned) = counts
                .iter()
                .find(|(node, ..)| node == name)
                .map_or((0, 0), |(_, all, assigned)| (*all, *assigned));
            NodeInfo {
                name: name.clone(),
                source: match known {
                    Some(node) if node.managed => "database",
                    Some(_) => "config",
                    None => "unusable",
                },
                in_use: match known {
                    Some(node) if node.enabled => "yes",
                    Some(_) => "disabled",
                    None => "no",
                },
                provider: known.map_or_else(
                    || row.map_or_else(|| "-".to_owned(), |r| r.provider.clone()),
                    |node| node.provider.as_str().to_owned(),
                ),
                sessions,
                assigned_sessions: assigned,
                max_sessions: known.map_or_else(
                    || row.and_then(|r| r.max_sessions).map(i64::from),
                    |n| n.max_sessions,
                ),
                circuit: row.map_or("closed", |r| Circuit::of(r, now).as_str()),
                consecutive_failures: row.map_or(0, |r| r.consecutive_failures),
                circuit_open_until: row.and_then(|r| r.circuit_open_until),
                circuit_trips: row.map_or(0, |r| r.circuit_trips),
                circuit_opened_at: row.and_then(|r| r.circuit_opened_at),
                failing_since: row.and_then(|r| r.failing_since),
                last_success_at: row.and_then(|r| r.last_success_at),
                last_failure_at: row.and_then(|r| r.last_failure_at),
                last_error: row.and_then(|r| r.last_error.clone()),
                polled: row.is_some(),
            }
        })
        .collect())
}

/// A node to add or change (`node add`).
#[derive(Debug, Clone)]
pub struct NodeAdd {
    pub name: String,
    pub provider: Provider,
    pub base_url: Option<String>,
    pub api_key: String,
    pub webhook_secret: Option<String>,
    pub account_id: Option<String>,
    pub verify_token: Option<String>,
    pub api_version: Option<String>,
    pub timeout_secs: u64,
    pub max_sessions: Option<i64>,
    /// Change a node that already exists in the database.
    pub replace: bool,
    /// Call the node before adding it.
    pub check: bool,
}

/// What adding a node did.
#[derive(Debug, Clone, Serialize)]
pub struct NodeAdded {
    pub created: bool,
    /// What the node answered when it was called: a count and what was counted.
    pub answered: Option<(usize, &'static str)>,
    /// The webhook secret was kept from the node's previous definition.
    pub secret_kept: bool,
    /// The webhook secret was made up here (msgproxy registers the webhooks with it).
    pub secret_generated: bool,
    /// The verify token made up here, shown this once (meta-cloud): Meta must be told it.
    pub verify_token: Option<String>,
}

/// Adds a node to the database, or changes one added before (`node add`). Its key, webhook
/// secret and verify token are sealed under the secret key, never stored in the clear.
pub async fn add_node(
    db: &PgPool,
    config: &Config,
    registry: &NodeRegistry,
    who: Who<'_>,
    add: NodeAdd,
) -> Result<NodeAdded, ApiError> {
    let NodeAdd {
        name,
        provider,
        base_url,
        api_key,
        webhook_secret,
        account_id,
        verify_token,
        api_version,
        timeout_secs,
        max_sessions,
        replace,
        check,
    } = add;
    let now = OffsetDateTime::now_utc();
    if registry.is_fixed(&name) {
        return Err(ApiError::conflict(
            "configured_node",
            format!("node {name:?} is defined in the configuration file: change it there"),
        ));
    }
    let Some(key) = registry.key() else {
        return Err(ApiError::Unavailable {
            code: "no_secret_key",
            message: "MSGPROXY_SECRET_KEY is not set. A node added here has its API key stored \
                      in the database, sealed with that key. Generate one with `openssl rand \
                      -hex 32`, give it to every msgproxy instance, and keep it out of the \
                      database's backups"
                .into(),
        });
    };
    let base_url = match (base_url.filter(|u| !u.trim().is_empty()), provider) {
        (Some(url), _) => checked_base_url(&url)?,
        (None, Provider::MetaCloud) => config::META_BASE_URL.to_owned(),
        (None, Provider::OpenWa) => {
            return Err(invalid(
                "invalid_node",
                "--base-url is needed for a wa-gateway node",
            ));
        }
    };
    let rows = store::node_definitions(db).await?;
    let existing = rows.iter().find(|n| n.name == name);
    match existing {
        Some(existing) if !replace && existing.managed => {
            return Err(ApiError::conflict(
                "node_exists",
                format!("node {name:?} already exists: pass --replace to change it"),
            ));
        }
        // A row without a definition is the health record of a configuration file's node:
        // this instance's file does not have it, another's may.
        Some(_) if !replace => {
            return Err(ApiError::conflict(
                "node_exists",
                format!(
                    "a node named {name:?} is already known to the database, from a \
                     configuration file (possibly another instance's). Use another name, or \
                     pass --replace to define it in the database from now on"
                ),
            ));
        }
        _ => {}
    }
    // Sessions are stored by their node's name, and a session of one provider is nothing the
    // other could use.
    if let Some(existing) = existing.filter(|e| e.managed)
        && existing.provider != provider.as_str()
    {
        return Err(ApiError::conflict(
            "provider_change",
            format!(
                "node {name:?} is a {} node and cannot become a {provider} node: add the new \
                 one under another name",
                existing.provider
            ),
        ));
    }
    // Changing a node keeps its webhook secret (and its verify token) unless a new one is
    // given: the node's webhooks are signed with the one they were set up with, and a new one
    // would make msgproxy refuse them until every one is set up again.
    let kept = |field: &str, sealed: fn(&store::NodeDefinition) -> Option<&[u8]>| {
        let existing = existing.filter(|e| e.managed)?;
        let sealed = sealed(existing)?;
        let opened = existing.base_url.as_deref().and_then(|old_url| {
            key.open(&nodes::seal_context(&name, field, old_url), sealed)
                .ok()
        });
        Some(opened.ok_or_else(|| {
            invalid(
                "sealed_secret",
                format!(
                    "the {} of node {name:?} does not open with MSGPROXY_SECRET_KEY, so it \
                     cannot be kept: pass --{}",
                    field.replace('_', " "),
                    field.replace('_', "-")
                ),
            )
        }))
    };
    let webhook_secret = webhook_secret.filter(|s| !s.is_empty());
    let verify_token = verify_token.filter(|s| !s.is_empty());
    let kept_secret = match &webhook_secret {
        Some(_) => None,
        None => kept("webhook_secret", |e| e.webhook_secret_sealed.as_deref()).transpose()?,
    };
    let kept_token = match &verify_token {
        Some(_) => None,
        None => kept("verify_token", |e| e.verify_token_sealed.as_deref()).transpose()?,
    };
    let secret_kept = kept_secret.is_some();
    let generated = webhook_secret.is_none() && !secret_kept;
    if generated && provider == Provider::MetaCloud {
        return Err(invalid(
            "invalid_node",
            "--webhook-secret is needed: for a meta-cloud node it is the App Secret of the Meta \
             app that delivers the account's webhooks (App settings, Basic)",
        ));
    }
    // The verify token is msgproxy's to choose: Meta only repeats it.
    let token_generated =
        provider == Provider::MetaCloud && verify_token.is_none() && kept_token.is_none();
    let made_up = || {
        webhooks::generate_secret()
            .trim_start_matches(webhooks::SECRET_PREFIX)
            .to_owned()
    };
    let verify_token = match provider {
        Provider::MetaCloud => Some(verify_token.or(kept_token).unwrap_or_else(made_up)),
        Provider::OpenWa => verify_token,
    };
    let definition = config::NodeConfig {
        name: name.clone(),
        provider,
        base_url,
        api_key,
        webhook_secret: webhook_secret.or(kept_secret).unwrap_or_else(made_up),
        account_id: account_id.filter(|a| !a.is_empty()),
        verify_token,
        api_version: api_version.filter(|v| !v.is_empty()),
        timeout_secs,
        max_sessions,
    };
    config::check_node(&definition, config.dispatcher.lease_secs)
        .map_err(|e| invalid("invalid_node", e))?;
    let answered = if check {
        Some(call_node(config, &definition).await?)
    } else {
        None
    };
    let seal = |field: &str, value: &str| {
        key.seal(
            &nodes::seal_context(&name, field, &definition.base_url),
            value,
        )
        .map_err(|e| ApiError::Internal(anyhow!("sealing the {field} of node {name}: {e}")))
    };
    let api_key_sealed = seal("api_key", &definition.api_key)?;
    let webhook_secret_sealed = seal("webhook_secret", &definition.webhook_secret)?;
    let verify_token_sealed = definition
        .verify_token
        .as_deref()
        .map(|token| seal("verify_token", token))
        .transpose()?;
    let timeout = i32::try_from(timeout_secs)
        .map_err(|_| invalid("invalid_node", "--timeout-secs is too large"))?;
    let max = max_sessions
        .map(i32::try_from)
        .transpose()
        .map_err(|_| invalid("invalid_node", "--max-sessions is too large"))?;
    let mut tx = db.begin().await?;
    let created = store::put_managed_node(
        &mut *tx,
        &store::ManagedNode {
            name: &name,
            provider: provider.as_str(),
            base_url: &definition.base_url,
            api_key_sealed: &api_key_sealed,
            webhook_secret_sealed: &webhook_secret_sealed,
            account_id: definition.account_id.as_deref(),
            api_version: definition.api_version.as_deref(),
            verify_token_sealed: verify_token_sealed.as_deref(),
            timeout_secs: timeout,
            max_sessions: max,
        },
        now,
    )
    .await?;
    who.record(
        None,
        if created { "node.add" } else { "node.update" },
        Some(("node", &name)),
        // Where it is and how big; never its key or secret.
        json!({
            "provider": provider.as_str(),
            "base_url": definition.base_url,
            "account_id": definition.account_id,
            "timeout_secs": timeout_secs,
            "max_sessions": max_sessions,
        }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(NodeAdded {
        created,
        answered,
        secret_kept,
        secret_generated: generated,
        verify_token: if token_generated {
            definition.verify_token
        } else {
            None
        },
    })
}

/// Calls a node about to be added: it lists its sessions (or the account its numbers).
async fn call_node(
    config: &Config,
    definition: &config::NodeConfig,
) -> Result<(usize, &'static str), ApiError> {
    let name = &definition.name;
    let unreachable = |message: String| ApiError::Unavailable {
        code: "node_unreachable",
        message,
    };
    match definition.provider {
        Provider::OpenWa => NodeClient::new(definition)
            .map_err(|e| invalid("invalid_node", e))?
            .list_sessions()
            .await
            .map(|sessions| (sessions.len(), "session(s)"))
            .map_err(|e| {
                unreachable(format!(
                    "node {name:?} did not answer as a wa-gateway node (--no-check adds it \
                     anyway): {e}"
                ))
            }),
        Provider::MetaCloud => MetaClient::new(definition, &config.meta_cloud.api_version)
            .map_err(|e| invalid("invalid_node", e))?
            .list_sessions()
            .await
            .map(|numbers| (numbers.len(), "phone number(s)"))
            .map_err(|e| {
                unreachable(format!(
                    "the business account of node {name:?} could not be read with this token \
                     (--no-check adds it anyway): {e}"
                ))
            }),
    }
}

/// The address of a node to store: an http(s) URL with a host and nothing that does not
/// belong in the database or the audit log (credentials, a query).
pub fn checked_base_url(text: &str) -> Result<String, ApiError> {
    let bad = |m: String| invalid("invalid_base_url", m);
    let trimmed = text.trim().trim_end_matches('/');
    let url = reqwest::Url::parse(trimmed).map_err(|e| bad(format!("--base-url: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(bad("--base-url must be an http(s) URL with a host".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(bad(
            "--base-url must not contain credentials: the node's key is given as --api-key".into(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(bad("--base-url must not have a query or a fragment".into()));
    }
    Ok(trimmed.to_owned())
}

/// Whether `name` is a node: one this process can use, or one the database knows (defined
/// there, or polled by an instance whose configuration file has it).
pub async fn node_known(
    db: &PgPool,
    registry: &NodeRegistry,
    name: &str,
) -> Result<bool, ApiError> {
    Ok(registry.get(name).is_some() || store::node_row(db, name).await?.is_some())
}

fn unknown_node(name: &str) -> ApiError {
    ApiError::Missing(format!(
        "node {name:?} is not in the configuration and was not added (`node add`)"
    ))
}

/// Removes a node added to the database (`node remove`). Returns how many of its sessions were
/// assigned to tenants (they become unusable; refused without `force`).
pub async fn remove_node(
    db: &PgPool,
    registry: &NodeRegistry,
    who: Who<'_>,
    name: &str,
    force: bool,
) -> Result<i64, ApiError> {
    if registry.is_fixed(name) {
        return Err(ApiError::conflict(
            "configured_node",
            format!("node {name:?} is defined in the configuration file: remove it there"),
        ));
    }
    let mut tx = db.begin().await?;
    let assigned = store::node_session_counts(&mut *tx)
        .await?
        .iter()
        .find(|(node, ..)| node == name)
        .map_or(0, |(_, _, assigned)| *assigned);
    if assigned > 0 && !force {
        return Err(ApiError::conflict(
            "node_in_use",
            format!(
                "{assigned} session(s) on node {name:?} are assigned to tenants: unassign them, \
                 or pass --force (they become unusable)"
            ),
        ));
    }
    if !store::remove_managed_node(&mut *tx, name).await? {
        return Err(ApiError::Missing(format!(
            "no node {name:?} was added with `node add`"
        )));
    }
    who.record(
        None,
        "node.remove",
        Some(("node", name)),
        json!({ "assigned_sessions": assigned }),
        OffsetDateTime::now_utc(),
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(assigned)
}

/// Takes a node out of use, or puts it back (`node disable`, `node enable`). A node this
/// process cannot use (no key for it here) can still be drained from here.
pub async fn set_node_enabled(
    db: &PgPool,
    registry: &NodeRegistry,
    who: Who<'_>,
    name: &str,
    enabled: bool,
) -> Result<(), ApiError> {
    if !node_known(db, registry, name).await? {
        return Err(unknown_node(name));
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = db.begin().await?;
    store::set_node_enabled(&mut *tx, name, enabled, now).await?;
    who.record(
        None,
        if enabled {
            "node.enable"
        } else {
            "node.disable"
        },
        Some(("node", name)),
        json!({}),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Closes a node's circuit and forgets its failures (`node reset`).
pub async fn reset_node(
    db: &PgPool,
    registry: &NodeRegistry,
    who: Who<'_>,
    name: &str,
) -> Result<(), ApiError> {
    if !node_known(db, registry, name).await? {
        return Err(unknown_node(name));
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = db.begin().await?;
    if !store::reset_node(&mut *tx, name, now).await? {
        return Err(ApiError::conflict(
            "nothing_to_reset",
            format!("node {name:?} has no recorded state yet: nothing to reset"),
        ));
    }
    who.record(
        None,
        "node.circuit_reset",
        Some(("node", name)),
        json!({}),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---- sessions -----------------------------------------------------------------------------------

/// A session on any node, as `session list` and the Console show it.
#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub id: Uuid,
    pub node: String,
    pub remote_id: String,
    pub tenant_id: Option<Uuid>,
    pub pool: String,
    pub name: Option<String>,
    pub phone: Option<String>,
    pub status: String,
    pub eligible: bool,
    pub score: u8,
    /// Why it cannot send, with `recovering` while msgproxy starts it again.
    pub reasons: Vec<String>,
    /// msgproxy's webhook on the node: `registered`, `error: …`, or `-` (not registered).
    pub webhook: String,
    pub provider: String,
    pub quality: Option<String>,
    /// Created by its tenant through the API.
    pub self_service: bool,
}

/// Every session msgproxy knows, with its health as routing sees it.
pub async fn list_sessions(
    state: &AppState,
    now: OffsetDateTime,
) -> Result<Vec<SessionInfo>, ApiError> {
    Ok(store::all_sessions(&state.db, now)
        .await?
        .into_iter()
        .map(|row| {
            let a = dispatcher::assess_session(state, &row, now);
            let mut reasons = a.reasons;
            if row.recovery_started_at.is_some() {
                reasons.push("recovering".to_owned());
            }
            let webhook = match (&row.hook_error, row.hook_checked_at) {
                (Some(error), _) => format!("error: {error}"),
                (None, Some(_)) => "registered".to_owned(),
                (None, None) => "-".to_owned(),
            };
            let provider = state
                .nodes
                .get(&row.node)
                .map_or_else(|| "-".to_owned(), |node| node.provider.as_str().to_owned());
            SessionInfo {
                id: row.id,
                node: row.node,
                remote_id: row.remote_id,
                tenant_id: row.tenant_id,
                pool: row.pool,
                name: row.name,
                phone: row.phone,
                status: row.status,
                eligible: a.eligible,
                score: a.score,
                reasons,
                webhook,
                provider,
                quality: row.quality,
                self_service: row.self_service,
            }
        })
        .collect())
}

/// Lets a tenant send through a session (`session assign`). Returns the session's id.
pub async fn assign_session(
    db: &PgPool,
    registry: &NodeRegistry,
    who: Who<'_>,
    node: &str,
    remote_id: &str,
    tenant_id: Uuid,
    pool: &str,
) -> Result<Uuid, ApiError> {
    if !node_known(db, registry, node).await? {
        return Err(unknown_node(node));
    }
    if !config::is_slug(pool) {
        return Err(invalid(
            "invalid_pool",
            "pool must match [a-z0-9][a-z0-9-]{0,62}",
        ));
    }
    if remote_id.trim().is_empty() || remote_id.len() > 200 {
        return Err(invalid(
            "invalid_session",
            "the session id on the node is 1 to 200 characters",
        ));
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = db.begin().await?;
    let (_, status) = store::lock_tenant_status(&mut tx, tenant_id)
        .await?
        .ok_or_else(no_tenant)?;
    match status.as_str() {
        // A stub that only holds billing records.
        "deleted" => return Err(no_tenant()),
        // Its numbers were given up so that it sends nothing more.
        "deleting" => {
            return Err(ApiError::conflict(
                "workspace_deleting",
                "the tenant is being deleted: cancel the deletion first",
            ));
        }
        _ => {}
    }
    let id = store::assign_session(&mut *tx, node, remote_id, tenant_id, pool, now).await?;
    let target = id.to_string();
    who.record(
        Some(tenant_id),
        "session.assign",
        Some(("session", &target)),
        json!({ "node": node, "remote_id": remote_id, "pool": pool }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

/// Stops using a session (`session unassign`).
pub async fn unassign_session(
    db: &PgPool,
    who: Who<'_>,
    node: &str,
    remote_id: &str,
) -> Result<Uuid, ApiError> {
    let now = OffsetDateTime::now_utc();
    let mut tx = db.begin().await?;
    let Some((id, tenant_id)) = store::unassign_session(&mut tx, node, remote_id, now).await?
    else {
        return Err(ApiError::Missing(format!(
            "no session {remote_id:?} on node {node:?}"
        )));
    };
    let target = id.to_string();
    who.record(
        tenant_id,
        "session.unassign",
        Some(("session", &target)),
        json!({ "node": node, "remote_id": remote_id }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

// ---- users --------------------------------------------------------------------------------------

async fn user_by_email(db: &PgPool, email: &str) -> Result<store::UserRow, ApiError> {
    let normalized = crate::accounts::normalize_email(email).ok_or_else(|| {
        invalid(
            "invalid_email",
            format!("{email:?} is not an e-mail address"),
        )
    })?;
    store::user_by_email(db, &normalized)
        .await?
        .ok_or_else(|| ApiError::Missing(format!("no user with the address {normalized:?}")))
}

/// Makes a user an operator, or not (`user operator grant|revoke`). Only the CLI does this.
/// Revoking ends their Console logins. Returns the user as they were, and whether it changed.
pub async fn set_operator(
    db: &PgPool,
    who: Who<'_>,
    email: &str,
    grant: bool,
) -> Result<(store::UserRow, bool), ApiError> {
    let user = user_by_email(db, email).await?;
    if user.operator_since.is_some() == grant {
        return Ok((user, false));
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = db.begin().await?;
    store::set_operator(&mut *tx, user.id, grant.then_some(now)).await?;
    let ended = if grant {
        0
    } else {
        store::delete_console_sessions(&mut *tx, user.id).await?
    };
    let target = user.id.to_string();
    who.record(
        None,
        if grant {
            "user.operator_grant"
        } else {
            "user.operator_revoke"
        },
        Some(("user", &target)),
        json!({ "email": user.email, "console_logins_ended": ended }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((user, true))
}

/// Disables a user (they cannot log in, and every login of theirs ends) or enables them.
/// Returns whether it changed.
pub async fn set_user_disabled(
    db: &PgPool,
    who: Who<'_>,
    email: &str,
    disable: bool,
) -> Result<bool, ApiError> {
    let user = user_by_email(db, email).await?;
    if user.disabled_at.is_some() == disable {
        return Ok(false);
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = db.begin().await?;
    store::set_user_disabled(&mut *tx, user.id, disable.then_some(now)).await?;
    let ended = if disable {
        store::delete_user_sessions(&mut *tx, user.id, None).await?
    } else {
        0
    };
    let target = user.id.to_string();
    who.record(
        None,
        if disable {
            "user.disable"
        } else {
            "user.enable"
        },
        Some(("user", &target)),
        json!({ "email": user.email, "logins_ended": ended }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

// ---- billing ------------------------------------------------------------------------------------

fn not_billed() -> ApiError {
    ApiError::conflict("not_billed", "the tenant has no subscription")
}

/// Marks an open invoice paid by a bank transfer (`reference`: the bank's, or the transfer's
/// note): a `bank` payment is recorded and applied as a provider's would be, in one
/// transaction.
pub async fn record_bank_payment(
    state: &AppState,
    who: Who<'_>,
    invoice_id: Uuid,
    reference: &str,
) -> Result<store::PaymentRow, ApiError> {
    let reference = reference.trim();
    if reference.is_empty() || reference.chars().count() > 200 {
        return Err(invalid(
            "invalid_reference",
            "reference must be 1 to 200 characters: the transfer's reference",
        ));
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    let invoice = store::invoice(&mut *tx, None, invoice_id)
        .await?
        .ok_or_else(|| ApiError::Missing("no such invoice".into()))?;
    store::lock_subscription(&mut tx, invoice.tenant_id)
        .await?
        .ok_or_else(not_billed)?;
    let invoice = store::lock_invoice(&mut tx, invoice_id)
        .await?
        .ok_or_else(|| ApiError::Missing("no such invoice".into()))?;
    if invoice.status != "open" {
        return Err(ApiError::conflict(
            "invoice_not_open",
            format!("the invoice is {}", invoice.status),
        ));
    }
    let payment_id = Uuid::new_v4();
    store::insert_payment(&mut *tx, payment_id, &invoice, crate::payments::BANK, now).await?;
    match crate::billing::apply_payment(&mut tx, state, payment_id, Some(reference), who, now)
        .await?
    {
        crate::billing::Applied::Paid { .. } => {}
        other => return Err(anyhow!("a bank payment was not applied: {other:?}").into()),
    }
    tx.commit().await?;
    store::payment(&state.db, None, payment_id)
        .await?
        .ok_or_else(|| anyhow!("the payment is gone").into())
}

/// Applies a payment that waits for review (an operator checked it).
pub async fn accept_payment(
    state: &AppState,
    who: Who<'_>,
    payment_id: Uuid,
) -> Result<store::PaymentRow, ApiError> {
    let now = OffsetDateTime::now_utc();
    let mut tx = state.db.begin().await?;
    let payment = store::payment(&mut *tx, None, payment_id)
        .await?
        .ok_or_else(|| ApiError::Missing("no such payment".into()))?;
    if payment.status != "review" {
        return Err(ApiError::conflict(
            "not_in_review",
            format!(
                "the payment is {}: only one in review is accepted",
                payment.status
            ),
        ));
    }
    match crate::billing::apply_payment(&mut tx, state, payment_id, None, who, now).await? {
        crate::billing::Applied::Paid { .. } => {}
        crate::billing::Applied::Review(reason) => {
            // Rolled back: nothing changes.
            return Err(ApiError::conflict("invoice_not_open", reason));
        }
        other => return Err(anyhow!("the payment was not applied: {other:?}").into()),
    }
    tx.commit().await?;
    store::payment(&state.db, None, payment_id)
        .await?
        .ok_or_else(|| anyhow!("the payment is gone").into())
}

/// Records a refund made at the provider (msgproxy sends no money itself). The subscription
/// does not change: suspend the tenant if it should stop.
pub async fn record_refund(
    db: &PgPool,
    who: Who<'_>,
    payment_id: Uuid,
    amount: i64,
    reason: Option<&str>,
) -> Result<store::PaymentRow, ApiError> {
    let reason = reason.map(str::trim).filter(|r| !r.is_empty());
    if reason.is_some_and(|r| r.chars().count() > MAX_REASON_CHARS) {
        return Err(invalid(
            "invalid_reason",
            format!("the reason is at most {MAX_REASON_CHARS} characters"),
        ));
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = db.begin().await?;
    let payment = store::lock_payment(&mut tx, payment_id)
        .await?
        .ok_or_else(|| ApiError::Missing("no such payment".into()))?;
    if !matches!(payment.status.as_str(), "paid" | "review") {
        return Err(ApiError::conflict(
            "not_paid",
            format!(
                "the payment is {}: there is nothing to refund",
                payment.status
            ),
        ));
    }
    let left = payment.amount - payment.refunded;
    if amount <= 0 || amount > left {
        return Err(invalid(
            "invalid_amount",
            format!(
                "amount must be 1 to {left} ({} left to refund)",
                crate::billing::money(left, &payment.currency)
            ),
        ));
    }
    let refund = store::insert_refund(&mut tx, &payment, amount, reason, now)
        .await?
        .ok_or_else(|| invalid("invalid_amount", "more than was paid"))?;
    let target = payment_id.to_string();
    who.record(
        Some(payment.tenant_id),
        "billing.refund",
        Some(("payment", &target)),
        json!({ "refund": refund, "amount": amount, "currency": payment.currency,
                "reason": reason }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    store::payment(db, None, payment_id)
        .await?
        .ok_or_else(|| anyhow!("the payment is gone").into())
}

/// Most days a trial is extended by at once.
pub const MAX_TRIAL_EXTENSION_DAYS: i64 = 365;

/// Extends a tenant's trial by `days` (from its end, or from now when it has ended). Only
/// where there is a trial: a subscription that never paid. A suspension billing made for the
/// trial's end is lifted.
pub async fn extend_trial(
    db: &PgPool,
    who: Who<'_>,
    tenant_id: Uuid,
    days: i64,
) -> Result<store::SubscriptionRow, ApiError> {
    if !(1..=MAX_TRIAL_EXTENSION_DAYS).contains(&days) {
        return Err(invalid(
            "invalid_days",
            format!("days must be 1 to {MAX_TRIAL_EXTENSION_DAYS}"),
        ));
    }
    let now = OffsetDateTime::now_utc();
    let mut tx = db.begin().await?;
    let s = store::lock_subscription(&mut tx, tenant_id)
        .await?
        .ok_or_else(not_billed)?;
    let had_trial = s.trial_ends_at.is_some() && s.current_period_end.is_none();
    if !had_trial || !matches!(s.status.as_str(), "trialing" | "past_due" | "suspended") {
        return Err(ApiError::conflict(
            "no_trial",
            "only a trial is extended: this subscription has paid, or was cancelled",
        ));
    }
    let ends = s.trial_ends_at.unwrap_or(now).max(now) + time::Duration::days(days);
    let mut u = s.update();
    u.status = "trialing";
    u.trial_ends_at = Some(ends);
    u.past_due_since = None;
    u.reminded_for = None;
    if s.suspended_tenant {
        crate::billing::lift_suspension(&mut tx, tenant_id, now).await?;
        u.suspended_tenant = false;
    }
    store::update_subscription(&mut *tx, tenant_id, &u, now).await?;
    let target = tenant_id.to_string();
    who.record(
        Some(tenant_id),
        "billing.trial_extended",
        Some(("subscription", &target)),
        json!({ "days": days, "from": s.trial_ends_at.and_then(|t| t.format(&Rfc3339).ok()),
                "trial_ends_at": ends.format(&Rfc3339).ok(), "before": s.status }),
        now,
    )
    .write(&mut *tx)
    .await?;
    tx.commit().await?;
    store::subscription(db, tenant_id)
        .await?
        .ok_or_else(|| anyhow!("the subscription is gone").into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some(n: i64) -> Option<LimitArg> {
        Some(LimitArg(Some(n)))
    }

    const NONE: Option<LimitArg> = Some(LimitArg(None));

    #[test]
    fn limits_parse_numbers_and_none() {
        assert_eq!(parse_limit("0"), Ok(LimitArg(Some(0))));
        assert_eq!(parse_limit("1500"), Ok(LimitArg(Some(1500))));
        assert_eq!(parse_limit("none"), Ok(LimitArg(None)));
        assert_eq!(parse_limit("Unlimited"), Ok(LimitArg(None)));
        assert!(parse_limit("-1").is_err());
        assert!(parse_limit("many").is_err());
        assert!(parse_limit("").is_err());
    }

    #[test]
    fn a_new_plan_has_only_the_limits_given() {
        let p = merge_plan(
            "pro",
            None,
            &PlanChange {
                requests_per_minute: some(600),
                messages_per_month: some(100_000),
                ..PlanChange::default()
            },
        )
        .unwrap();
        assert_eq!(p.name, "pro");
        assert_eq!(p.requests_per_minute, Some(600));
        assert_eq!(p.burst, Some(60), "a tenth of the rate when not given");
        assert_eq!(p.messages_per_month, Some(100_000));
        assert_eq!(p.messages_per_day, None);
        assert_eq!(p.max_queued, None);
        assert_eq!(
            p.max_sessions,
            Some(0),
            "a new plan lets tenants create no sessions until it says how many"
        );
        let generous = merge_plan(
            "big",
            None,
            &PlanChange {
                max_sessions: some(25),
                ..PlanChange::default()
            },
        )
        .unwrap();
        assert_eq!(generous.max_sessions, Some(25));
        let unlimited = merge_plan(
            "any",
            None,
            &PlanChange {
                max_sessions: NONE,
                ..PlanChange::default()
            },
        )
        .unwrap();
        assert_eq!(unlimited.max_sessions, None);

        let unlimited = merge_plan("free", None, &PlanChange::default()).unwrap();
        assert_eq!(
            (unlimited.requests_per_minute, unlimited.burst),
            (None, None)
        );
    }

    #[test]
    fn changing_a_plan_keeps_what_is_not_given() {
        let current = PlanRow {
            name: "pro".into(),
            requests_per_minute: Some(600),
            burst: Some(40),
            messages_per_day: Some(5_000),
            messages_per_month: Some(100_000),
            max_queued: Some(2_000),
            max_sessions: Some(3),
        };
        let p = merge_plan(
            "pro",
            Some(&current),
            &PlanChange {
                messages_per_day: NONE,
                messages_per_month: some(200_000),
                ..PlanChange::default()
            },
        )
        .unwrap();
        assert_eq!(
            p,
            PlanRow {
                messages_per_day: None,
                messages_per_month: Some(200_000),
                ..current.clone()
            }
        );

        // Removing the rate limit removes the burst with it.
        let p = merge_plan(
            "pro",
            Some(&current),
            &PlanChange {
                requests_per_minute: NONE,
                ..PlanChange::default()
            },
        )
        .unwrap();
        assert_eq!((p.requests_per_minute, p.burst), (None, None));

        // A small rate still gets a burst of at least one.
        let p = merge_plan(
            "slow",
            None,
            &PlanChange {
                requests_per_minute: some(5),
                ..PlanChange::default()
            },
        )
        .unwrap();
        assert_eq!(p.burst, Some(1));
    }

    #[test]
    fn impossible_plans_are_refused() {
        let change = PlanChange::default;
        let bad = [
            PlanChange {
                requests_per_minute: some(0),
                ..change()
            },
            PlanChange {
                requests_per_minute: some(i64::from(i32::MAX) + 1),
                ..change()
            },
            PlanChange {
                burst: some(10), // no rate limit to burst over
                ..change()
            },
            PlanChange {
                requests_per_minute: some(60),
                burst: NONE,
                ..change()
            },
            PlanChange {
                requests_per_minute: some(60),
                burst: some(0),
                ..change()
            },
            PlanChange {
                max_queued: some(0),
                ..change()
            },
        ];
        for (i, c) in bad.iter().enumerate() {
            assert!(merge_plan("p", None, c).is_err(), "case {i}");
        }
        // A zero quota is allowed: it suspends sending without touching anything else.
        let p = merge_plan(
            "suspended",
            None,
            &PlanChange {
                messages_per_month: some(0),
                ..change()
            },
        )
        .unwrap();
        assert_eq!(p.messages_per_month, Some(0));
    }

    #[test]
    fn node_addresses_are_checked() {
        assert_eq!(
            checked_base_url(" http://10.0.0.1:2785/ ").unwrap(),
            "http://10.0.0.1:2785"
        );
        for bad in [
            "ftp://example.com",
            "http://user:pw@example.com",
            "http://example.com/?a=1",
            "http://example.com/#x",
            "not a url",
        ] {
            assert!(checked_base_url(bad).is_err(), "{bad}");
        }
    }
}
