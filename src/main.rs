//! `msgproxy`: the server and its admin CLI.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use clap::{Parser, Subcommand};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use time::OffsetDateTime;
use tracing_subscriber::EnvFilter;

use msgproxy::audit::{Actor, Record};
use msgproxy::breaker::Circuit;
use msgproxy::config::{self, Config};
use msgproxy::state::AppState;
use msgproxy::store::{AuditFilter, PlanRow};
use msgproxy::{MIGRATOR, api, auth, dispatcher, quota, server, store, webhooks};

#[derive(Parser)]
#[command(
    version,
    about = "Routes WhatsApp messages to healthy wa-gateway sessions"
)]
struct Cli {
    /// Configuration file.
    #[arg(
        long,
        short,
        env = "MSGPROXY_CONFIG",
        default_value = "/etc/msgproxy/config.toml"
    )]
    config: PathBuf,
    /// Who is running this command, for the audit log. Default: the operating-system user.
    #[arg(long, env = "MSGPROXY_OPERATOR", default_value_t = os_user())]
    operator: String,
    #[command(subcommand)]
    command: Command,
}

/// The person at the terminal: the user who ran `sudo`, else the logged-in user.
fn os_user() -> String {
    ["SUDO_USER", "USER", "LOGNAME"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "unknown".to_owned())
}

#[derive(Subcommand)]
enum Command {
    /// Run the API, the dispatcher, the poller and webhook delivery (applies pending
    /// migrations first).
    Serve,
    /// Apply pending database migrations and exit.
    Migrate,
    /// Manage tenants.
    #[command(subcommand)]
    Tenant(TenantCommand),
    /// Manage plans: per-tenant rate limit, message quotas and queue cap.
    #[command(subcommand)]
    Plan(PlanCommand),
    /// Manage client API keys.
    #[command(subcommand)]
    Key(KeyCommand),
    /// Manage sessions (OpenWA numbers).
    #[command(subcommand)]
    Session(SessionCommand),
    /// Inspect nodes and their circuit breakers.
    #[command(subcommand)]
    Node(NodeCommand),
    /// Manage a tenant's webhook endpoint and replay its events.
    #[command(subcommand)]
    Webhook(WebhookCommand),
    /// Read the audit log.
    #[command(subcommand)]
    Audit(AuditCommand),
    /// Exit 0 when a running server answers its liveness check (for container healthchecks).
    /// Does not read the configuration.
    Healthcheck {
        #[arg(long, default_value = "http://127.0.0.1:8080/healthz")]
        url: String,
    },
}

#[derive(Subcommand)]
enum TenantCommand {
    /// Create a tenant (on the `default` plan).
    Create { name: String },
    /// List tenants with their plans.
    List,
    /// Move a tenant to a plan.
    SetPlan { tenant: String, plan: String },
    /// Show a tenant's plan, usage and queue.
    Usage { tenant: String },
}

/// A limit given on the command line: a number, or `none` for no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LimitArg(Option<i64>);

fn parse_limit(s: &str) -> Result<LimitArg, String> {
    match s.to_ascii_lowercase().as_str() {
        "none" | "unlimited" => Ok(LimitArg(None)),
        text => match text.parse::<i64>() {
            Ok(n) if n >= 0 => Ok(LimitArg(Some(n))),
            _ => Err("expected a number that is not negative, or `none`".into()),
        },
    }
}

#[derive(Subcommand)]
enum PlanCommand {
    /// List plans.
    List,
    /// Create a plan or change its limits. A limit that is not given keeps its value (no
    /// limit, for a new plan); `none` removes it.
    Set {
        name: String,
        /// Sustained API requests per minute for each tenant on the plan.
        #[arg(long, value_parser = parse_limit)]
        requests_per_minute: Option<LimitArg>,
        /// Requests allowed at once. Default: a tenth of --requests-per-minute.
        #[arg(long, value_parser = parse_limit)]
        burst: Option<LimitArg>,
        /// Messages accepted per UTC day.
        #[arg(long, value_parser = parse_limit)]
        messages_per_day: Option<LimitArg>,
        /// Messages accepted per UTC calendar month.
        #[arg(long, value_parser = parse_limit)]
        messages_per_month: Option<LimitArg>,
        /// Messages that may wait (queued or sending) at once.
        #[arg(long, value_parser = parse_limit)]
        max_queued: Option<LimitArg>,
    },
    /// Delete a plan no tenant is on.
    Delete { name: String },
}

#[derive(Subcommand)]
enum KeyCommand {
    /// Create an API key for a tenant. The key is printed once.
    Create {
        #[arg(long)]
        tenant: String,
        /// A label, e.g. the application using it.
        #[arg(long, default_value = "default")]
        name: String,
    },
    /// Revoke a key by its prefix (`mpk_` + 8 characters).
    Revoke { prefix: String },
}

#[derive(Subcommand)]
enum SessionCommand {
    /// List every known session with its health.
    List,
    /// Let a tenant send through a session.
    Assign {
        #[arg(long)]
        node: String,
        /// The session id on the node (OpenWA's UUID).
        #[arg(long)]
        session: String,
        #[arg(long)]
        tenant: String,
        #[arg(long, default_value = "default")]
        pool: String,
    },
    /// Stop using a session.
    Unassign {
        #[arg(long)]
        node: String,
        #[arg(long)]
        session: String,
    },
}

#[derive(Subcommand)]
enum NodeCommand {
    /// List the configured nodes with their circuit state.
    List,
    /// Close a node's circuit and forget its failures (it is polled again at once).
    Reset { name: String },
}

#[derive(Subcommand)]
enum WebhookCommand {
    /// Set a tenant's endpoint. Creating it prints the signing secret once.
    Set {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        url: String,
        /// Event types to send, comma-separated. Default: all.
        #[arg(long, value_delimiter = ',')]
        events: Vec<String>,
        /// Keep the endpoint but send nothing (events are kept as `skipped`).
        #[arg(long)]
        disabled: bool,
    },
    /// Show a tenant's endpoint and its health.
    Show {
        #[arg(long)]
        tenant: String,
    },
    /// Replace the signing secret. Prints the new one once.
    RotateSecret {
        #[arg(long)]
        tenant: String,
    },
    /// Remove a tenant's endpoint.
    Remove {
        #[arg(long)]
        tenant: String,
    },
    /// Send events again: by default those that failed or were skipped.
    Replay {
        #[arg(long)]
        tenant: String,
        /// One event, by id. Without it, every event the other options select.
        #[arg(long)]
        event: Option<uuid::Uuid>,
        /// Statuses to replay, comma-separated: failed, skipped, delivered, pending.
        #[arg(long, value_delimiter = ',')]
        status: Vec<String>,
        /// Only this event type.
        #[arg(long = "type")]
        kind: Option<String>,
        /// Only events created at or after this instant (RFC 3339).
        #[arg(long, value_parser = parse_instant)]
        since: Option<OffsetDateTime>,
        /// Only events created at or before this instant (RFC 3339).
        #[arg(long, value_parser = parse_instant)]
        until: Option<OffsetDateTime>,
        /// Continue after this event (the id a previous run printed).
        #[arg(long)]
        after: Option<uuid::Uuid>,
        /// Events per run (1-1000).
        #[arg(long)]
        limit: Option<i64>,
    },
}

fn parse_instant(s: &str) -> Result<OffsetDateTime, String> {
    OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        .map_err(|e| format!("expected an RFC 3339 instant such as 2026-11-28T10:00:00Z: {e}"))
}

#[derive(Subcommand)]
enum AuditCommand {
    /// List audit records, newest first.
    List {
        /// Only this tenant's records.
        #[arg(long)]
        tenant: Option<String>,
        /// Only this action, e.g. `key.revoke`.
        #[arg(long)]
        action: Option<String>,
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(i64).range(1..=1000))]
        limit: i64,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();
    let cli = Cli::parse();
    if let Command::Healthcheck { url } = &cli.command {
        return healthcheck(url).await;
    }
    let config = Config::load(&cli.config)?;
    let db = connect(&config).await?;
    let operator = Actor::Operator {
        user: cli.operator.clone(),
    };

    match cli.command {
        Command::Serve => serve(db, config).await,
        Command::Migrate => {
            MIGRATOR.run(&db).await.context("running migrations")?;
            println!("migrations applied");
            Ok(())
        }
        Command::Tenant(cmd) => tenant(&db, &operator, cmd).await,
        Command::Plan(cmd) => plan(&db, &operator, cmd).await,
        Command::Key(cmd) => key(&db, &operator, cmd).await,
        Command::Session(cmd) => session(db, config, &operator, cmd).await,
        Command::Node(cmd) => node(&db, &config, &operator, cmd).await,
        Command::Webhook(cmd) => webhook(&db, &config, &operator, cmd).await,
        Command::Audit(cmd) => audit_log(&db, cmd).await,
        Command::Healthcheck { .. } => unreachable!("handled before loading the configuration"),
    }
}

/// One audit record for something done at the CLI.
fn done<'a>(
    operator: &'a Actor,
    tenant_id: Option<uuid::Uuid>,
    action: &'a str,
    target: Option<(&'a str, &'a str)>,
    detail: serde_json::Value,
) -> Record<'a> {
    Record {
        actor: operator,
        tenant_id,
        action,
        target,
        detail,
        ip: None,
        request_id: None,
        at: OffsetDateTime::now_utc(),
    }
}

async fn healthcheck(url: &str) -> anyhow::Result<()> {
    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?
        .get(url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    if !response.status().is_success() {
        bail!("GET {url}: HTTP {}", response.status());
    }
    Ok(())
}

fn init_tracing() {
    let filter = EnvFilter::try_from_env("MSGPROXY_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    if std::env::var("MSGPROXY_LOG_FORMAT").as_deref() == Ok("json") {
        builder.json().init();
    } else {
        builder.init();
    }
}

async fn connect(config: &Config) -> anyhow::Result<sqlx::PgPool> {
    let url = config
        .database_url
        .as_deref()
        .context("database_url is not set")?;
    let workers = config.dispatcher.workers + config.webhooks.workers;
    PgPoolOptions::new()
        .max_connections(u32::try_from(workers * 2 + 8).unwrap_or(64))
        .acquire_timeout(Duration::from_secs(10))
        .connect(url)
        .await
        .context("connecting to PostgreSQL")
}

async fn serve(db: sqlx::PgPool, config: Config) -> anyhow::Result<()> {
    MIGRATOR.run(&db).await.context("running migrations")?;
    for index in store::invalid_indexes(&db).await? {
        tracing::warn!(
            index,
            "this index is INVALID (an interrupted CREATE INDEX CONCURRENTLY) and is not used: \
             run `REINDEX INDEX CONCURRENTLY {index}`"
        );
    }
    if config.nodes.is_empty() {
        tracing::warn!("no [[nodes]] configured: nothing can be sent");
    }
    let slowest = config.nodes.iter().map(|n| n.timeout_secs).max();
    if let Some(timeout) = slowest
        && config.shutdown.grace_secs < timeout + 5
    {
        tracing::warn!(
            grace_secs = config.shutdown.grace_secs,
            node_timeout_secs = timeout,
            "shutdown.grace_secs is shorter than a node's timeout_secs + 5: a send in flight at \
             shutdown may be abandoned and end as `unknown`"
        );
    }
    let listen = config.listen;
    let state = AppState::new(db, config).map_err(anyhow::Error::msg)?;

    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("binding {listen}"))?;
    tracing::info!(
        %listen,
        workers = state.config.dispatcher.workers,
        webhook_workers = state.config.webhooks.workers,
        nodes = state.nodes.len(),
        "msgproxy started"
    );

    let stopped = server::run(state.clone(), listener, async {
        wait_for_signal().await;
        // A second signal means "now": stop waiting for what is in flight.
        tokio::spawn(async {
            wait_for_signal().await;
            tracing::warn!("second signal: exiting without waiting");
            std::process::exit(130);
        });
    })
    .await?;
    state.db.close().await;
    tracing::info!(?stopped, "stopped");
    Ok(())
}

async fn wait_for_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %e, "cannot listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::error!(error = %e, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

fn limit_text(limit: Option<impl std::fmt::Display>) -> String {
    limit.map_or_else(|| "none".to_owned(), |n| n.to_string())
}

async fn tenant(db: &sqlx::PgPool, operator: &Actor, cmd: TenantCommand) -> anyhow::Result<()> {
    match cmd {
        TenantCommand::Create { name } => {
            if !config::is_slug(&name) {
                bail!("tenant name must match [a-z0-9][a-z0-9-]{{0,62}}");
            }
            let mut tx = db.begin().await?;
            let id = store::create_tenant(&mut *tx, &name).await?;
            done(
                operator,
                Some(id),
                "tenant.create",
                Some(("tenant", &id.to_string())),
                json!({ "name": name }),
            )
            .write(&mut *tx)
            .await?;
            tx.commit().await?;
            println!("{id}\t{name}");
        }
        TenantCommand::List => {
            println!("ID\tNAME\tPLAN\tCREATED");
            for t in store::list_tenants(db).await? {
                println!("{}\t{}\t{}\t{}", t.id, t.name, t.plan, t.created_at);
            }
        }
        TenantCommand::SetPlan { tenant, plan } => {
            let id = tenant_id(db, &tenant).await?;
            if store::plan_by_name(db, &plan).await?.is_none() {
                bail!("no plan named {plan:?} (see `msgproxy plan list`)");
            }
            let mut tx = db.begin().await?;
            store::set_tenant_plan(&mut *tx, id, &plan).await?;
            done(
                operator,
                Some(id),
                "tenant.set_plan",
                Some(("tenant", &id.to_string())),
                json!({ "plan": plan }),
            )
            .write(&mut *tx)
            .await?;
            tx.commit().await?;
            println!("{tenant} is on plan {plan}");
        }
        TenantCommand::Usage { tenant } => {
            let id = tenant_id(db, &tenant).await?;
            let now = OffsetDateTime::now_utc();
            let plan = store::tenant_plan(db, id).await?;
            let (day, month) =
                store::usage_counts(db, id, quota::day_start(now), quota::month_start(now)).await?;
            let waiting = store::waiting_count(db, id).await?;
            println!("plan\t{}", plan.name);
            println!(
                "requests per minute\t{} (burst {})",
                limit_text(plan.requests_per_minute),
                limit_text(plan.burst)
            );
            println!(
                "messages today (UTC)\t{day} of {}",
                limit_text(plan.messages_per_day)
            );
            println!(
                "messages this month (UTC)\t{month} of {}",
                limit_text(plan.messages_per_month)
            );
            println!("waiting\t{waiting} of {}", limit_text(plan.max_queued));
        }
    }
    Ok(())
}

async fn plan(db: &sqlx::PgPool, operator: &Actor, cmd: PlanCommand) -> anyhow::Result<()> {
    match cmd {
        PlanCommand::List => {
            println!(
                "NAME\tREQUESTS/MIN\tBURST\tMESSAGES/DAY\tMESSAGES/MONTH\tMAX QUEUED\tTENANTS"
            );
            for p in store::list_plans(db).await? {
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    p.name,
                    limit_text(p.requests_per_minute),
                    limit_text(p.burst),
                    limit_text(p.messages_per_day),
                    limit_text(p.messages_per_month),
                    limit_text(p.max_queued),
                    store::plan_tenant_count(db, &p.name).await?,
                );
            }
        }
        PlanCommand::Set {
            name,
            requests_per_minute,
            burst,
            messages_per_day,
            messages_per_month,
            max_queued,
        } => {
            if !config::is_slug(&name) {
                bail!("plan name must match [a-z0-9][a-z0-9-]{{0,62}}");
            }
            let current = store::plan_by_name(db, &name).await?;
            let new = merge_plan(
                &name,
                current.as_ref(),
                &PlanChange {
                    requests_per_minute,
                    burst,
                    messages_per_day,
                    messages_per_month,
                    max_queued,
                },
            )
            .map_err(anyhow::Error::msg)?;
            let mut tx = db.begin().await?;
            store::upsert_plan(&mut *tx, &new, OffsetDateTime::now_utc()).await?;
            done(
                operator,
                None,
                "plan.set",
                Some(("plan", &name)),
                json!({
                    "requests_per_minute": new.requests_per_minute,
                    "burst": new.burst,
                    "messages_per_day": new.messages_per_day,
                    "messages_per_month": new.messages_per_month,
                    "max_queued": new.max_queued,
                    "created": current.is_none(),
                }),
            )
            .write(&mut *tx)
            .await?;
            tx.commit().await?;
            println!(
                "{name}\trequests/min {} (burst {})\tmessages/day {}\tmessages/month {}\tmax queued {}",
                limit_text(new.requests_per_minute),
                limit_text(new.burst),
                limit_text(new.messages_per_day),
                limit_text(new.messages_per_month),
                limit_text(new.max_queued),
            );
        }
        PlanCommand::Delete { name } => {
            if name == "default" {
                bail!("the default plan cannot be deleted: new tenants start on it");
            }
            let tenants = store::plan_tenant_count(db, &name).await?;
            if tenants > 0 {
                bail!("{tenants} tenant(s) are on plan {name:?}: move them first");
            }
            let mut tx = db.begin().await?;
            if store::delete_plan(&mut *tx, &name).await? == 0 {
                bail!("no plan named {name:?}");
            }
            done(
                operator,
                None,
                "plan.delete",
                Some(("plan", &name)),
                json!({}),
            )
            .write(&mut *tx)
            .await?;
            tx.commit().await?;
            println!("deleted plan {name}");
        }
    }
    Ok(())
}

struct PlanChange {
    requests_per_minute: Option<LimitArg>,
    burst: Option<LimitArg>,
    messages_per_day: Option<LimitArg>,
    messages_per_month: Option<LimitArg>,
    max_queued: Option<LimitArg>,
}

/// The plan after `change`: a limit that was not given keeps its current value.
fn merge_plan(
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
    })
}

async fn tenant_id(db: &sqlx::PgPool, name: &str) -> anyhow::Result<uuid::Uuid> {
    store::tenant_id_by_name(db, name)
        .await?
        .with_context(|| format!("no tenant named {name:?}"))
}

async fn key(db: &sqlx::PgPool, operator: &Actor, cmd: KeyCommand) -> anyhow::Result<()> {
    match cmd {
        KeyCommand::Create { tenant, name } => {
            let tenant_id = tenant_id(db, &tenant).await?;
            let new = auth::generate();
            let mut tx = db.begin().await?;
            let id =
                store::insert_api_key(&mut *tx, tenant_id, &name, &new.prefix, &new.hash).await?;
            done(
                operator,
                Some(tenant_id),
                "key.create",
                Some(("api_key", &id.to_string())),
                json!({ "name": name, "prefix": new.prefix }),
            )
            .write(&mut *tx)
            .await?;
            tx.commit().await?;
            eprintln!("API key for {tenant} ({name}); it is shown only once:");
            println!("{}", new.secret);
        }
        KeyCommand::Revoke { prefix } => {
            let mut tx = db.begin().await?;
            let revoked =
                store::revoke_api_key(&mut *tx, &prefix, OffsetDateTime::now_utc()).await?;
            if revoked.is_empty() {
                bail!("no active key with prefix {prefix:?}");
            }
            for (id, tenant_id) in &revoked {
                done(
                    operator,
                    Some(*tenant_id),
                    "key.revoke",
                    Some(("api_key", &id.to_string())),
                    json!({ "prefix": prefix }),
                )
                .write(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            println!("revoked {} key(s)", revoked.len());
        }
    }
    Ok(())
}

async fn session(
    db: sqlx::PgPool,
    config: Config,
    operator: &Actor,
    cmd: SessionCommand,
) -> anyhow::Result<()> {
    let now = OffsetDateTime::now_utc();
    match cmd {
        SessionCommand::List => {
            let state = AppState::new(db, config).map_err(anyhow::Error::msg)?;
            println!(
                "ID\tNODE\tSESSION\tTENANT\tPOOL\tPHONE\tSTATUS\tELIGIBLE\tSCORE\tREASONS\tWEBHOOK"
            );
            for row in store::all_sessions(&state.db, now).await? {
                let a = dispatcher::assess_session(&state, &row, now);
                let mut reasons = a.reasons.clone();
                if row.recovery_started_at.is_some() {
                    reasons.push("recovering".to_owned());
                }
                // msgproxy's webhook on the node: in order, failing (why), or not registered.
                let webhook = match (&row.hook_error, row.hook_checked_at) {
                    (Some(error), _) => format!("error: {error}"),
                    (None, Some(_)) => "registered".to_owned(),
                    (None, None) => "-".to_owned(),
                };
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    row.id,
                    row.node,
                    row.remote_id,
                    row.tenant_id
                        .map_or_else(|| "-".to_owned(), |t| t.to_string()),
                    row.pool,
                    row.phone.as_deref().unwrap_or("-"),
                    row.status,
                    a.eligible,
                    a.score,
                    reasons.join(","),
                    webhook,
                );
            }
        }
        SessionCommand::Assign {
            node,
            session,
            tenant,
            pool,
        } => {
            if config.node(&node).is_none() {
                bail!("node {node:?} is not in the configuration");
            }
            if !config::is_slug(&pool) {
                bail!("pool must match [a-z0-9][a-z0-9-]{{0,62}}");
            }
            let tenant_id = tenant_id(&db, &tenant).await?;
            let mut tx = db.begin().await?;
            let id =
                store::assign_session(&mut *tx, &node, &session, tenant_id, &pool, now).await?;
            done(
                operator,
                Some(tenant_id),
                "session.assign",
                Some(("session", &id.to_string())),
                json!({ "node": node, "remote_id": session, "pool": pool }),
            )
            .write(&mut *tx)
            .await?;
            tx.commit().await?;
            println!("{id}\tassigned to {tenant} (pool {pool})");
        }
        SessionCommand::Unassign { node, session } => {
            let mut tx = db.begin().await?;
            let Some((id, tenant_id)) =
                store::unassign_session(&mut tx, &node, &session, now).await?
            else {
                bail!("no session {session:?} on node {node:?}");
            };
            done(
                operator,
                tenant_id,
                "session.unassign",
                Some(("session", &id.to_string())),
                json!({ "node": node, "remote_id": session }),
            )
            .write(&mut *tx)
            .await?;
            tx.commit().await?;
            println!("unassigned");
        }
    }
    Ok(())
}

async fn node(
    db: &sqlx::PgPool,
    config: &Config,
    operator: &Actor,
    cmd: NodeCommand,
) -> anyhow::Result<()> {
    let now = OffsetDateTime::now_utc();
    match cmd {
        NodeCommand::List => {
            let rows = store::all_nodes(db).await?;
            println!("NODE\tCIRCUIT\tFAILURES\tOPEN UNTIL\tLAST SUCCESS\tLAST ERROR");
            for n in &config.nodes {
                let Some(row) = rows.iter().find(|r| r.name == n.name) else {
                    println!("{}\tclosed\t0\t-\t-\t(not polled yet)", n.name);
                    continue;
                };
                let circuit = Circuit::of(row, now);
                let optional =
                    |t: Option<OffsetDateTime>| t.map_or_else(|| "-".to_owned(), |t| t.to_string());
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    row.name,
                    circuit.as_str(),
                    row.consecutive_failures,
                    optional(row.circuit_open_until),
                    optional(row.last_success_at),
                    row.last_error.as_deref().unwrap_or("-"),
                );
            }
        }
        NodeCommand::Reset { name } => {
            if config.node(&name).is_none() {
                bail!("node {name:?} is not in the configuration");
            }
            let mut tx = db.begin().await?;
            if !store::reset_node(&mut *tx, &name, now).await? {
                bail!("node {name:?} has no recorded state yet: nothing to reset");
            }
            done(
                operator,
                None,
                "node.circuit_reset",
                Some(("node", &name)),
                json!({}),
            )
            .write(&mut *tx)
            .await?;
            tx.commit().await?;
            println!("circuit of {name} closed");
        }
    }
    Ok(())
}

async fn webhook(
    db: &sqlx::PgPool,
    config: &Config,
    operator: &Actor,
    cmd: WebhookCommand,
) -> anyhow::Result<()> {
    let now = OffsetDateTime::now_utc();
    match cmd {
        WebhookCommand::Set {
            tenant,
            url,
            events,
            disabled,
        } => {
            let id = tenant_id(db, &tenant).await?;
            let url = webhooks::validate_url(&url, &config.webhooks).map_err(anyhow::Error::msg)?;
            let types = api::checked_event_types(Some(events)).map_err(|e| anyhow!("{e}"))?;
            let secret = webhooks::generate_secret();
            let mut tx = db.begin().await?;
            let (row, created) =
                store::put_endpoint(&mut tx, id, url.as_str(), &types, !disabled, &secret, now)
                    .await?;
            done(
                operator,
                Some(id),
                "webhook.set",
                Some(("webhook", &webhooks::origin_of(url.as_str()))),
                json!({ "events": types, "enabled": row.enabled, "created": created }),
            )
            .write(&mut *tx)
            .await?;
            tx.commit().await?;
            if created {
                eprintln!(
                    "webhook endpoint for {tenant} created; its signing secret is shown only once:"
                );
                println!("{secret}");
            } else {
                println!("webhook endpoint for {tenant} updated (the secret is unchanged)");
            }
        }
        WebhookCommand::Show { tenant } => {
            let id = tenant_id(db, &tenant).await?;
            let Some(row) = store::endpoint(db, id).await? else {
                bail!("{tenant} has no webhook endpoint");
            };
            let optional =
                |t: Option<OffsetDateTime>| t.map_or_else(|| "-".to_owned(), |t| t.to_string());
            println!("url\t{}", row.url);
            println!(
                "events\t{}",
                if row.events.is_empty() {
                    "all".to_owned()
                } else {
                    row.events.join(",")
                }
            );
            println!("enabled\t{}", row.enabled);
            println!("consecutive failures\t{}", row.consecutive_failures);
            println!(
                "paused until\t{}",
                optional(row.paused_until.filter(|until| *until > now))
            );
            println!("last success\t{}", optional(row.last_success_at));
            println!("last failure\t{}", optional(row.last_failure_at));
            println!("last error\t{}", row.last_error.as_deref().unwrap_or("-"));
        }
        WebhookCommand::RotateSecret { tenant } => {
            let id = tenant_id(db, &tenant).await?;
            let secret = webhooks::generate_secret();
            let mut tx = db.begin().await?;
            if !store::rotate_endpoint_secret(&mut *tx, id, &secret, now).await? {
                bail!("{tenant} has no webhook endpoint");
            }
            done(operator, Some(id), "webhook.rotate_secret", None, json!({}))
                .write(&mut *tx)
                .await?;
            tx.commit().await?;
            eprintln!("new signing secret for {tenant}; it is shown only once:");
            println!("{secret}");
        }
        WebhookCommand::Remove { tenant } => {
            let id = tenant_id(db, &tenant).await?;
            let mut tx = db.begin().await?;
            if !store::delete_endpoint(&mut tx, id, now).await? {
                bail!("{tenant} has no webhook endpoint");
            }
            done(operator, Some(id), "webhook.delete", None, json!({}))
                .write(&mut *tx)
                .await?;
            tx.commit().await?;
            println!("webhook endpoint of {tenant} removed");
        }
        WebhookCommand::Replay {
            tenant,
            event,
            status,
            kind,
            since,
            until,
            after,
            limit,
        } => {
            let id = tenant_id(db, &tenant).await?;
            let mut tx = db.begin().await?;
            match store::endpoint_for_update(&mut tx, id).await? {
                None => bail!("{tenant} has no webhook endpoint to replay to"),
                Some(row) if !row.enabled => bail!("the webhook endpoint of {tenant} is disabled"),
                Some(_) => {}
            }
            if let Some(event) = event {
                if store::replay_event(&mut tx, id, event, now)
                    .await?
                    .is_none()
                {
                    bail!("no event {event} of {tenant} that can be replayed right now");
                }
                store::unpause_endpoint(&mut *tx, id, now).await?;
                done(
                    operator,
                    Some(id),
                    "event.replay",
                    Some(("event", &event.to_string())),
                    json!({}),
                )
                .write(&mut *tx)
                .await?;
                tx.commit().await?;
                println!("event {event} scheduled for delivery");
                return Ok(());
            }
            let position = api::replay_position(&mut tx, id, after)
                .await
                .map_err(|e| anyhow!("{e}"))?;
            let (filter, limit) = api::checked_replay(
                api::ReplayRequest {
                    statuses: (!status.is_empty()).then_some(status),
                    kind,
                    message_id: None,
                    since,
                    until,
                    after,
                    limit,
                },
                position,
            )
            .map_err(|e| anyhow!("{e}"))?;
            let outcome = store::replay_events(&mut tx, id, &filter, limit, now).await?;
            let replayed = outcome.count;
            if replayed > 0 {
                store::unpause_endpoint(&mut *tx, id, now).await?;
            }
            done(
                operator,
                Some(id),
                "events.replay",
                None,
                json!({ "statuses": filter.statuses, "type": filter.kind, "replayed": replayed }),
            )
            .write(&mut *tx)
            .await?;
            tx.commit().await?;
            match outcome.next_after {
                Some(last) => println!(
                    "{replayed} event(s) scheduled for delivery; more match: run again with \
                     --after {last}"
                ),
                None => println!("{replayed} event(s) scheduled for delivery"),
            }
        }
    }
    Ok(())
}

async fn audit_log(db: &sqlx::PgPool, cmd: AuditCommand) -> anyhow::Result<()> {
    match cmd {
        AuditCommand::List {
            tenant,
            action,
            limit,
        } => {
            let tenant_id = match tenant {
                Some(name) => Some(tenant_id(db, &name).await?),
                None => None,
            };
            let rows = store::list_audit(
                db,
                &AuditFilter {
                    tenant_id,
                    action,
                    before: None,
                },
                limit,
            )
            .await?;
            println!("ID\tAT\tACTOR\tACTION\tTARGET\tTENANT\tIP\tDETAIL");
            for r in rows {
                let actor = match (r.actor_name, r.actor_id) {
                    (Some(name), _) => format!("{}:{name}", r.actor_type),
                    (None, Some(id)) => format!("{}:{id}", r.actor_type),
                    (None, None) => r.actor_type,
                };
                let target = match (r.target_type, r.target_id) {
                    (Some(kind), Some(id)) => format!("{kind}:{id}"),
                    (Some(kind), None) => kind,
                    _ => "-".to_owned(),
                };
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    r.id,
                    r.at,
                    actor,
                    r.action,
                    target,
                    r.tenant_id
                        .map_or_else(|| "-".to_owned(), |t| t.to_string()),
                    r.ip.as_deref().unwrap_or("-"),
                    r.detail.0,
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change() -> PlanChange {
        PlanChange {
            requests_per_minute: None,
            burst: None,
            messages_per_day: None,
            messages_per_month: None,
            max_queued: None,
        }
    }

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
                ..change()
            },
        )
        .unwrap();
        assert_eq!(p.name, "pro");
        assert_eq!(p.requests_per_minute, Some(600));
        assert_eq!(p.burst, Some(60), "a tenth of the rate when not given");
        assert_eq!(p.messages_per_month, Some(100_000));
        assert_eq!(p.messages_per_day, None);
        assert_eq!(p.max_queued, None);

        let unlimited = merge_plan("free", None, &change()).unwrap();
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
        };
        let p = merge_plan(
            "pro",
            Some(&current),
            &PlanChange {
                messages_per_day: NONE,
                messages_per_month: some(200_000),
                ..change()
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
                ..change()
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
                ..change()
            },
        )
        .unwrap();
        assert_eq!(p.burst, Some(1));
    }

    #[test]
    fn impossible_plans_are_refused() {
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
    fn the_command_line_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
