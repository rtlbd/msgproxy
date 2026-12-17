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
use msgproxy::config::Provider;
use msgproxy::config::{self, Config};
use msgproxy::error::ApiError;
use msgproxy::nodes::NodeRegistry;
use msgproxy::ops::{self, LimitArg, PlanChange, PriceChange, Who, parse_limit, parse_price};
use msgproxy::state::AppState;
use msgproxy::store::AuditFilter;
use msgproxy::{api, auth, quota, server, store, webhooks};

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
    /// The dashboard's daily message counts.
    #[command(subcommand)]
    Stats(StatsCommand),
    /// The dashboard's users: list them, disable or enable one, make one an operator.
    #[command(subcommand)]
    User(UserCommand),
    /// After restoring the database from a backup, before `serve`: ends every message that
    /// may have been sent after the backup was taken as `unknown` (never sending it again), and
    /// ends every login. Without --yes, only says what it would do. Run it with every msgproxy
    /// stopped.
    AfterRestore {
        /// Make the changes.
        #[arg(long)]
        yes: bool,
    },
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
    /// Suspend a tenant: its messages are refused (402 payment_required); reading still works.
    Suspend {
        tenant: String,
        /// Why, for the audit log and the Console.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Lift a suspension.
    Reinstate { tenant: String },
    /// Delete a suspended tenant and everything it has (keys, messages, events, members, its
    /// audit records). The numbers it created are deleted on their nodes; those assigned to it
    /// are unassigned. Cannot be undone.
    Delete {
        tenant: String,
        /// The tenant's name again, to confirm.
        #[arg(long)]
        confirm: String,
    },
}

#[derive(Subcommand)]
enum UserCommand {
    /// List users, with whether they are operators and have two-factor login on.
    List {
        /// Only operators.
        #[arg(long)]
        operators: bool,
    },
    /// Stop a user from logging in; every login of theirs ends.
    Disable { email: String },
    /// Let a disabled user log in again.
    Enable { email: String },
    /// Make a user an operator (the Console), or stop them being one.
    #[command(subcommand)]
    Operator(OperatorCommand),
}

#[derive(Subcommand)]
enum OperatorCommand {
    /// Let the user log in to the Console. They need two-factor login on to use it.
    Grant { email: String },
    /// Stop the user from using the Console; their Console logins end.
    Revoke { email: String },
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
        /// Sessions a tenant may have. 0 (the default for a new plan): it cannot create any.
        #[arg(long, value_parser = parse_limit)]
        max_sessions: Option<LimitArg>,
        /// A price, repeatable: CURRENCY:INTERVAL:AMOUNT with BDT or USD, month or year, and
        /// the amount in the currency's unit (`BDT:month:1500`, `USD:year:150.50`), or `none`
        /// to remove it (`USD:year:none`). Prices not given stay.
        #[arg(long = "price", value_parser = parse_price)]
        prices: Vec<PriceChange>,
        /// Offer the plan on the pricing page and in the App (`true`), or not (`false`).
        #[arg(long)]
        public: Option<bool>,
        /// Days the texts of messages are kept, then cleared (`none`: forever). A new plan
        /// keeps them 90 days.
        #[arg(long, value_parser = parse_limit)]
        retention_days: Option<LimitArg>,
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
    /// List the nodes with their load and circuit state.
    List,
    /// Add a node while msgproxy runs (needs MSGPROXY_SECRET_KEY). Every instance starts using
    /// it within one poll interval.
    Add {
        /// A stable name, `[a-z0-9-]`. Sessions are stored by it.
        name: String,
        /// `openwa` (a wa-gateway host) or `meta-cloud` (a WhatsApp Business Account on
        /// Meta's Cloud API).
        #[arg(long, default_value = "openwa", value_parser = parse_provider)]
        provider: Provider,
        /// openwa: e.g. `http://10.77.0.11:2785`, without `/api`. meta-cloud: not needed
        /// (`https://graph.facebook.com`).
        #[arg(long)]
        base_url: Option<String>,
        /// openwa: a key of role `operator`, not restricted to certain sessions.
        /// meta-cloud: an access token for the business account (a system user's).
        #[arg(long, env = "MSGPROXY_NODE_API_KEY", hide_env_values = true)]
        api_key: String,
        /// The key this node's webhooks to msgproxy are signed with, at least 16 characters.
        /// openwa: not given, msgproxy makes one up (enough when it registers the webhooks
        /// itself). meta-cloud: the App Secret of the Meta app.
        #[arg(long, env = "MSGPROXY_NODE_WEBHOOK_SECRET", hide_env_values = true)]
        webhook_secret: Option<String>,
        /// meta-cloud: the WhatsApp Business Account id.
        #[arg(long)]
        account_id: Option<String>,
        /// meta-cloud: the token Meta sends when it verifies the webhook URL. Not given:
        /// msgproxy makes one up and prints it, to be entered in the Meta app.
        #[arg(long, env = "MSGPROXY_NODE_VERIFY_TOKEN", hide_env_values = true)]
        verify_token: Option<String>,
        /// meta-cloud: the Graph API version, e.g. `v24.0`. Not given: the configured default.
        #[arg(long)]
        api_version: Option<String>,
        #[arg(long, default_value_t = 30)]
        timeout_secs: u64,
        /// Sessions the node should hold at most; new sessions go elsewhere once it is full.
        #[arg(long)]
        max_sessions: Option<i64>,
        /// Change a node that already exists in the database.
        #[arg(long)]
        replace: bool,
        /// Do not call the node before adding it.
        #[arg(long)]
        no_check: bool,
    },
    /// Remove a node that was added with `node add`.
    Remove {
        name: String,
        /// Even while tenants have sessions on it (they become unusable).
        #[arg(long)]
        force: bool,
    },
    /// Take a node out of use: nothing is sent through it and no session is placed on it.
    Disable { name: String },
    /// Put a disabled node back into use.
    Enable { name: String },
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

#[derive(Subcommand)]
enum StatsCommand {
    /// Recount the daily message counts of the last DAYS UTC days, today included (for a
    /// history the periodic recount does not cover, e.g. after an upgrade).
    Recount {
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=3660))]
        days: u32,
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
            msgproxy::migrate(&db).await?;
            println!("migrations applied");
            Ok(())
        }
        Command::Tenant(cmd) => tenant(&db, &config, &operator, cmd).await,
        Command::Plan(cmd) => plan(&db, &operator, cmd).await,
        Command::Key(cmd) => key(&db, &operator, cmd).await,
        Command::Session(cmd) => session(db, config, &operator, cmd).await,
        Command::Node(cmd) => node(&db, &config, &operator, cmd).await,
        Command::Webhook(cmd) => webhook(&db, &config, &operator, cmd).await,
        Command::Audit(cmd) => audit_log(&db, cmd).await,
        Command::User(cmd) => user(&db, &operator, cmd).await,
        Command::Stats(StatsCommand::Recount { days }) => {
            let from = msgproxy::stats::recount_from(OffsetDateTime::now_utc(), days);
            match store::recount_message_stats(&db, from, OffsetDateTime::now_utc()).await? {
                Some(rows) => println!("recounted from {from}: {rows} row(s)"),
                None => bail!("another instance is recounting right now: try again in a moment"),
            }
            Ok(())
        }
        Command::AfterRestore { yes } => after_restore(&db, &operator, yes).await,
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

async fn after_restore(db: &sqlx::PgPool, operator: &Actor, yes: bool) -> anyhow::Result<()> {
    // A backup taken before an upgrade has the older schema; the changes need the current one.
    msgproxy::migrate(db).await?;
    let when = |at: Option<OffsetDateTime>| {
        at.and_then(|at| {
            at.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| "none".to_owned())
    };
    let report = if yes {
        msgproxy::restore::settle(db, operator, OffsetDateTime::now_utc()).await?
    } else {
        msgproxy::restore::preview(db).await?
    };
    println!("the restored database ends about here (what came later is not in it):");
    println!("  newest message        {}", when(report.last_message));
    println!("  newest audit record   {}", when(report.last_audit));
    println!("  newest payment        {}", when(report.last_payment));
    let (messages, logins) = if yes {
        ("ended as unknown", "ended")
    } else {
        ("to end as unknown", "to end")
    };
    println!(
        "messages queued or sending, {messages}: {} (in {} workspace(s))",
        report.messages, report.tenants
    );
    println!("logins {logins}: {}", report.logins);
    if !yes {
        println!("nothing was changed: run `msgproxy after-restore --yes` to make these changes");
        return Ok(());
    }
    println!(
        "next: start msgproxy; check payments made after the newest payment above with \
         SSLCommerz and Stripe, and redo what was done after the backup (keys revoked, tenants \
         suspended, deletions asked for): docs/operations.md, \"Backups and restore\""
    );
    Ok(())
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
    msgproxy::migrate(&db).await?;
    for index in store::invalid_indexes(&db).await? {
        tracing::warn!(
            index,
            "this index is INVALID (an interrupted CREATE INDEX CONCURRENTLY) and is not used: \
             run `REINDEX INDEX CONCURRENTLY {index}`"
        );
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
    // Nodes added with `msgproxy node add` join those of the configuration file.
    state
        .nodes
        .reload(&state.db)
        .await
        .context("reading the nodes")?;
    if state.nodes.is_empty() {
        tracing::warn!("no node is configured or added: nothing can be sent");
    }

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

async fn tenant(
    db: &sqlx::PgPool,
    config: &Config,
    operator: &Actor,
    cmd: TenantCommand,
) -> anyhow::Result<()> {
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
            println!("ID\tNAME\tPLAN\tSTATUS\tCREATED");
            for t in store::list_tenants(db).await? {
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    t.id, t.name, t.plan, t.status, t.created_at
                );
            }
        }
        TenantCommand::SetPlan { tenant, plan } => {
            let id = tenant_id(db, &tenant).await?;
            ops::set_tenant_plan(db, Who::cli(operator), id, &plan)
                .await
                .map_err(|e| match e {
                    ApiError::Invalid { message, .. } => {
                        anyhow!("{message} (see `msgproxy plan list`)")
                    }
                    other => other.into_cli(),
                })?;
            println!("{tenant} is on plan {plan}");
        }
        TenantCommand::Suspend { tenant, reason } => {
            let id = tenant_id(db, &tenant).await?;
            let changed =
                ops::set_tenant_suspended(db, Who::cli(operator), id, true, reason.as_deref())
                    .await
                    .map_err(ApiError::into_cli)?;
            if changed {
                println!("{tenant} suspended: its messages are refused until it is reinstated");
            } else {
                println!("{tenant} was already suspended");
            }
        }
        TenantCommand::Reinstate { tenant } => {
            let id = tenant_id(db, &tenant).await?;
            let changed = ops::set_tenant_suspended(db, Who::cli(operator), id, false, None)
                .await
                .map_err(ApiError::into_cli)?;
            if changed {
                println!("{tenant} reinstated");
            } else {
                println!("{tenant} was not suspended");
            }
        }
        TenantCommand::Delete { tenant, confirm } => {
            let id = tenant_id(db, &tenant).await?;
            let deleted = ops::delete_tenant(
                db,
                Who::cli(operator),
                id,
                &confirm,
                config.data.export_dir.as_deref(),
            )
            .await
            .map_err(ApiError::into_cli)?;
            println!(
                "deleted tenant {}: {} number(s) to delete on their nodes, {} unassigned{}",
                deleted.name,
                deleted.numbers_deleted,
                deleted.numbers_unassigned,
                if deleted.billing_kept {
                    "; its invoices and payments are kept"
                } else {
                    ""
                }
            );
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
            let mut conn = db.acquire().await?;
            let sessions = store::tenant_session_count(&mut conn, id).await?;
            println!("sessions\t{sessions} of {}", limit_text(plan.max_sessions));
        }
    }
    Ok(())
}

async fn plan(db: &sqlx::PgPool, operator: &Actor, cmd: PlanCommand) -> anyhow::Result<()> {
    match cmd {
        PlanCommand::List => {
            println!(
                "NAME\tREQUESTS/MIN\tBURST\tMESSAGES/DAY\tMESSAGES/MONTH\tMAX QUEUED\tMAX SESSIONS\tTENANTS\tPUBLIC\tPRICES\tRETENTION"
            );
            let public = store::public_plan_names(db).await?;
            let prices = store::plan_prices(db, None).await?;
            let retentions = store::plan_retentions(db).await?;
            for p in store::list_plans(db).await? {
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    p.name,
                    limit_text(p.requests_per_minute),
                    limit_text(p.burst),
                    limit_text(p.messages_per_day),
                    limit_text(p.messages_per_month),
                    limit_text(p.max_queued),
                    limit_text(p.max_sessions),
                    store::plan_tenant_count(db, &p.name).await?,
                    if public.contains(&p.name) {
                        "yes"
                    } else {
                        "no"
                    },
                    prices_text(&prices, &p.name),
                    retention_text(retentions.get(&p.name).copied().flatten()),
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
            max_sessions,
            prices,
            public,
            retention_days,
        } => {
            let change = PlanChange {
                retention_days,
                requests_per_minute,
                burst,
                messages_per_day,
                messages_per_month,
                max_queued,
                max_sessions,
                public,
                prices,
            };
            let (new, _) = ops::set_plan(db, Who::cli(operator), &name, &change)
                .await
                .map_err(ApiError::into_cli)?;
            println!(
                "{name}\trequests/min {} (burst {})\tmessages/day {}\tmessages/month {}\tmax queued {}\tmax sessions {}",
                limit_text(new.requests_per_minute),
                limit_text(new.burst),
                limit_text(new.messages_per_day),
                limit_text(new.messages_per_month),
                limit_text(new.max_queued),
                limit_text(new.max_sessions),
            );
            let public = store::plan_public(db, &name).await?.unwrap_or(false);
            let prices = store::plan_prices(db, Some(&name)).await?;
            let retention = store::plan_retention(db, &name).await?.flatten();
            println!(
                "{name}\tpublic {}\tprices {}\tretention {}",
                if public { "yes" } else { "no" },
                prices_text(&prices, &name),
                retention_text(retention)
            );
        }
        PlanCommand::Delete { name } => {
            ops::delete_plan(db, Who::cli(operator), &name)
                .await
                .map_err(ApiError::into_cli)?;
            println!("deleted plan {name}");
        }
    }
    Ok(())
}

/// How long a plan keeps message texts: `90 days`, or `forever`.
fn retention_text(days: Option<i32>) -> String {
    days.map_or_else(|| "forever".to_owned(), |d| format!("{d} days"))
}

/// A plan's prices for a listing: `BDT 1,500.00/month, USD 15.00/month`, or `none`.
fn prices_text(prices: &[store::PriceRow], plan: &str) -> String {
    let text: Vec<String> = prices
        .iter()
        .filter(|p| p.plan == plan)
        .map(|p| {
            format!(
                "{}/{}",
                msgproxy::billing::money(p.amount, &p.currency),
                p.cycle
            )
        })
        .collect();
    if text.is_empty() {
        "none".to_owned()
    } else {
        text.join(", ")
    }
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
            state.nodes.reload(&state.db).await?;
            println!(
                "ID\tNODE\tSESSION\tTENANT\tPOOL\tPHONE\tSTATUS\tELIGIBLE\tSCORE\tREASONS\tWEBHOOK\tPROVIDER\tQUALITY"
            );
            for s in ops::list_sessions(&state, now)
                .await
                .map_err(ApiError::into_cli)?
            {
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    s.id,
                    s.node,
                    s.remote_id,
                    s.tenant_id
                        .map_or_else(|| "-".to_owned(), |t| t.to_string()),
                    s.pool,
                    s.phone.as_deref().unwrap_or("-"),
                    s.status,
                    s.eligible,
                    s.score,
                    s.reasons.join(","),
                    s.webhook,
                    s.provider,
                    s.quality.as_deref().unwrap_or("-"),
                );
            }
        }
        SessionCommand::Assign {
            node,
            session,
            tenant,
            pool,
        } => {
            let registry = NodeRegistry::new(&config).map_err(anyhow::Error::msg)?;
            registry.reload(&db).await?;
            let tenant_id = tenant_id(&db, &tenant).await?;
            let id = ops::assign_session(
                &db,
                &registry,
                Who::cli(operator),
                &node,
                &session,
                tenant_id,
                &pool,
            )
            .await
            .map_err(ApiError::into_cli)?;
            println!("{id}\tassigned to {tenant} (pool {pool})");
        }
        SessionCommand::Unassign { node, session } => {
            ops::unassign_session(&db, Who::cli(operator), &node, &session)
                .await
                .map_err(ApiError::into_cli)?;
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
    let registry = NodeRegistry::new(config).map_err(anyhow::Error::msg)?;
    registry.reload(db).await?;
    let who = Who::cli(operator);
    match cmd {
        NodeCommand::List => {
            println!(
                "NODE\tSOURCE\tIN USE\tSESSIONS\tCIRCUIT\tFAILURES\tOPEN UNTIL\tLAST SUCCESS\tLAST ERROR\tPROVIDER"
            );
            let optional =
                |t: Option<OffsetDateTime>| t.map_or_else(|| "-".to_owned(), |t| t.to_string());
            for n in ops::list_nodes(db, &registry, now)
                .await
                .map_err(ApiError::into_cli)?
            {
                let source = match n.source {
                    "unusable" => "database (unusable: see the log of `serve`)",
                    other => other,
                };
                println!(
                    "{}\t{source}\t{}\t{}/{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    n.name,
                    n.in_use,
                    n.sessions,
                    n.max_sessions
                        .map_or_else(|| "-".to_owned(), |m| m.to_string()),
                    n.circuit,
                    n.consecutive_failures,
                    optional(n.circuit_open_until),
                    optional(n.last_success_at),
                    n.last_error.as_deref().unwrap_or(if n.polled {
                        "-"
                    } else {
                        "(not polled yet)"
                    }),
                    n.provider,
                );
            }
        }
        NodeCommand::Add {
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
            no_check,
        } => {
            let added = ops::add_node(
                db,
                config,
                &registry,
                who,
                ops::NodeAdd {
                    name: name.clone(),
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
                    check: !no_check,
                },
            )
            .await
            .map_err(ApiError::into_cli)?;
            if let Some((count, what)) = added.answered {
                eprintln!("node {name} answers: {count} {what}");
            }
            println!(
                "node {name} {}; running instances use it within one poll interval",
                if added.created { "added" } else { "updated" }
            );
            if added.secret_kept {
                eprintln!("its webhook secret is unchanged (--webhook-secret sets a new one)");
            }
            if provider == Provider::MetaCloud {
                eprintln!(
                    "in the Meta app, set the webhook's callback URL to \
                     <public address of msgproxy>/v1/hooks/meta/{name} and subscribe the \
                     `messages` field"
                );
            }
            if let Some(token) = &added.verify_token {
                // Printed once: it is stored sealed, and Meta needs to be told it.
                println!("verify token: {token}");
            }
            if added.secret_generated {
                eprintln!(
                    "its webhook secret was generated. With public_url set, msgproxy registers \
                     the webhooks with it; to register them by hand, add the node with \
                     --webhook-secret instead"
                );
            }
        }
        NodeCommand::Remove { name, force } => {
            ops::remove_node(db, &registry, who, &name, force)
                .await
                .map_err(ApiError::into_cli)?;
            println!("node {name} removed");
        }
        NodeCommand::Disable { name } => {
            ops::set_node_enabled(db, &registry, who, &name, false)
                .await
                .map_err(ApiError::into_cli)?;
            println!("node {name} disabled: nothing is sent through it, nothing is placed on it");
        }
        NodeCommand::Enable { name } => {
            ops::set_node_enabled(db, &registry, who, &name, true)
                .await
                .map_err(ApiError::into_cli)?;
            println!("node {name} enabled");
        }
        NodeCommand::Reset { name } => {
            ops::reset_node(db, &registry, who, &name)
                .await
                .map_err(ApiError::into_cli)?;
            println!("circuit of {name} closed");
        }
    }
    Ok(())
}

fn parse_provider(text: &str) -> Result<Provider, String> {
    Provider::parse(text).ok_or_else(|| "must be `openwa` or `meta-cloud`".to_owned())
}

async fn user(db: &sqlx::PgPool, operator: &Actor, cmd: UserCommand) -> anyhow::Result<()> {
    let who = Who::cli(operator);
    match cmd {
        UserCommand::List { operators } => {
            println!(
                "ID\tEMAIL\tNAME\tVERIFIED\tTWO-FACTOR\tOPERATOR\tDISABLED\tWORKSPACES\tLAST SEEN"
            );
            let optional =
                |t: Option<OffsetDateTime>| t.map_or_else(|| "-".to_owned(), |t| t.to_string());
            for u in store::list_users(db, operators).await? {
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    u.id,
                    u.email,
                    if u.name.is_empty() { "-" } else { &u.name },
                    u.email_verified_at.is_some(),
                    if u.totp_enabled_at.is_some() {
                        "on"
                    } else {
                        "off"
                    },
                    optional(u.operator_since),
                    optional(u.disabled_at),
                    u.workspaces,
                    optional(u.last_seen_at),
                );
            }
        }
        UserCommand::Disable { email } | UserCommand::Enable { email }
            if email.trim().is_empty() =>
        {
            bail!("give the user's e-mail address");
        }
        UserCommand::Disable { email } => {
            if ops::set_user_disabled(db, who, &email, true)
                .await
                .map_err(ApiError::into_cli)?
            {
                println!("{email} disabled; every login of theirs ended");
            } else {
                println!("{email} was already disabled");
            }
        }
        UserCommand::Enable { email } => {
            if ops::set_user_disabled(db, who, &email, false)
                .await
                .map_err(ApiError::into_cli)?
            {
                println!("{email} enabled");
            } else {
                println!("{email} was not disabled");
            }
        }
        UserCommand::Operator(OperatorCommand::Grant { email }) => {
            let (user, changed) = ops::set_operator(db, who, &email, true)
                .await
                .map_err(ApiError::into_cli)?;
            if changed {
                println!("{} is an operator", user.email);
            } else {
                println!("{} already is an operator", user.email);
            }
            if user.totp_enabled_at.is_none() {
                eprintln!(
                    "{} has two-factor login off: the Console refuses them until they turn it \
                     on in the App (Account, Two-factor login)",
                    user.email
                );
            }
        }
        UserCommand::Operator(OperatorCommand::Revoke { email }) => {
            let (user, changed) = ops::set_operator(db, who, &email, false)
                .await
                .map_err(ApiError::into_cli)?;
            if changed {
                println!(
                    "{} is no longer an operator; their Console logins ended",
                    user.email
                );
            } else {
                println!("{} was not an operator", user.email);
            }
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
                    ..AuditFilter::default()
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

    #[test]
    fn the_command_line_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
