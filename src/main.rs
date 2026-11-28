//! `msgproxy`: the server and its admin CLI.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use sqlx::postgres::PgPoolOptions;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use msgproxy::config::{self, Config};
use msgproxy::state::AppState;
use msgproxy::{MIGRATOR, api, auth, dispatcher, poller, store};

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
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the API, the dispatcher and the poller (applies pending migrations first).
    Serve,
    /// Apply pending database migrations and exit.
    Migrate,
    /// Manage tenants.
    #[command(subcommand)]
    Tenant(TenantCommand),
    /// Manage client API keys.
    #[command(subcommand)]
    Key(KeyCommand),
    /// Manage sessions (OpenWA numbers).
    #[command(subcommand)]
    Session(SessionCommand),
    /// Exit 0 when a running server answers its liveness check (for container healthchecks).
    /// Does not read the configuration.
    Healthcheck {
        #[arg(long, default_value = "http://127.0.0.1:8080/healthz")]
        url: String,
    },
}

#[derive(Subcommand)]
enum TenantCommand {
    /// Create a tenant.
    Create { name: String },
    /// List tenants.
    List,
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();
    let cli = Cli::parse();
    if let Command::Healthcheck { url } = &cli.command {
        return healthcheck(url).await;
    }
    let config = Config::load(&cli.config)?;
    let db = connect(&config).await?;

    match cli.command {
        Command::Serve => serve(db, config).await,
        Command::Migrate => {
            MIGRATOR.run(&db).await.context("running migrations")?;
            println!("migrations applied");
            Ok(())
        }
        Command::Tenant(cmd) => tenant(&db, cmd).await,
        Command::Key(cmd) => key(&db, cmd).await,
        Command::Session(cmd) => session(db, config, cmd).await,
        Command::Healthcheck { .. } => unreachable!("handled before loading the configuration"),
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
    PgPoolOptions::new()
        .max_connections(u32::try_from(config.dispatcher.workers * 2 + 8).unwrap_or(64))
        .acquire_timeout(Duration::from_secs(10))
        .connect(url)
        .await
        .context("connecting to PostgreSQL")
}

async fn serve(db: sqlx::PgPool, config: Config) -> anyhow::Result<()> {
    MIGRATOR.run(&db).await.context("running migrations")?;
    if config.nodes.is_empty() {
        tracing::warn!("no [[nodes]] configured: nothing can be sent");
    }
    let listen = config.listen;
    let workers = config.dispatcher.workers;
    let state = AppState::new(db, config).map_err(anyhow::Error::msg)?;
    let cancel = CancellationToken::new();

    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(poller::run(state.clone(), cancel.clone()));
    for worker in 0..workers {
        tasks.spawn(dispatcher::run_worker(
            state.clone(),
            cancel.clone(),
            worker,
        ));
    }

    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("binding {listen}"))?;
    tracing::info!(%listen, workers, nodes = state.nodes.len(), "msgproxy started");

    let shutdown = cancel.clone();
    tokio::spawn(async move {
        wait_for_signal().await;
        tracing::info!("shutting down");
        shutdown.cancel();
    });
    axum::serve(listener, api::router(state))
        .with_graceful_shutdown(cancel.clone().cancelled_owned())
        .await
        .context("HTTP server")?;

    cancel.cancel();
    while tasks.join_next().await.is_some() {}
    tracing::info!("stopped");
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

async fn tenant(db: &sqlx::PgPool, cmd: TenantCommand) -> anyhow::Result<()> {
    match cmd {
        TenantCommand::Create { name } => {
            if !config::is_slug(&name) {
                bail!("tenant name must match [a-z0-9][a-z0-9-]{{0,62}}");
            }
            let id = store::create_tenant(db, &name).await?;
            println!("{id}\t{name}");
        }
        TenantCommand::List => {
            for t in store::list_tenants(db).await? {
                println!("{}\t{}\t{}", t.id, t.name, t.created_at);
            }
        }
    }
    Ok(())
}

async fn tenant_id(db: &sqlx::PgPool, name: &str) -> anyhow::Result<uuid::Uuid> {
    store::tenant_id_by_name(db, name)
        .await?
        .with_context(|| format!("no tenant named {name:?}"))
}

async fn key(db: &sqlx::PgPool, cmd: KeyCommand) -> anyhow::Result<()> {
    match cmd {
        KeyCommand::Create { tenant, name } => {
            let tenant_id = tenant_id(db, &tenant).await?;
            let new = auth::generate();
            store::insert_api_key(db, tenant_id, &name, &new.prefix, &new.hash).await?;
            eprintln!("API key for {tenant} ({name}); it is shown only once:");
            println!("{}", new.secret);
        }
        KeyCommand::Revoke { prefix } => {
            let n = store::revoke_api_key(db, &prefix, OffsetDateTime::now_utc()).await?;
            if n == 0 {
                bail!("no active key with prefix {prefix:?}");
            }
            println!("revoked {n} key(s)");
        }
    }
    Ok(())
}

async fn session(db: sqlx::PgPool, config: Config, cmd: SessionCommand) -> anyhow::Result<()> {
    let now = OffsetDateTime::now_utc();
    match cmd {
        SessionCommand::List => {
            let state = AppState::new(db, config).map_err(anyhow::Error::msg)?;
            println!("ID\tNODE\tSESSION\tTENANT\tPOOL\tPHONE\tSTATUS\tELIGIBLE\tSCORE\tREASONS");
            for row in store::all_sessions(&state.db, now).await? {
                let a = dispatcher::assess_session(&state, &row, now);
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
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
                    a.reasons.join(","),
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
            let id = store::assign_session(&db, &node, &session, tenant_id, &pool, now).await?;
            println!("{id}\tassigned to {tenant} (pool {pool})");
        }
        SessionCommand::Unassign { node, session } => {
            if store::unassign_session(&db, &node, &session, now).await? == 0 {
                bail!("no session {session:?} on node {node:?}");
            }
            println!("unassigned");
        }
    }
    Ok(())
}
