//! Shared application state.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::health::HealthPolicy;
use crate::mail::Mailer;
use crate::metrics::Metrics;
use crate::nodes::NodeRegistry;
use crate::ratelimit::RateLimiter;
use crate::webhooks;

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub config: Arc<Config>,
    /// The nodes of the configuration file and of the database; reloaded before every poll.
    pub nodes: Arc<NodeRegistry>,
    pub policy: HealthPolicy,
    /// Per-tenant API rate limit buckets of this process.
    pub limiter: Arc<RateLimiter>,
    /// Per-address buckets of the dashboard's login and sign-up routes, in this process.
    pub address_limiter: Arc<RateLimiter>,
    /// Where the dashboard's e-mail goes.
    pub mailer: Arc<Mailer>,
    /// This process's counters (`GET /metrics`).
    pub metrics: Arc<Metrics>,
    /// HTTP client for deliveries to tenant webhook endpoints.
    pub webhook_http: reqwest::Client,
    /// HTTP client for the payment providers (`src/payments.rs`).
    pub billing_http: reqwest::Client,
    /// Cancelled when the process is asked to stop: workers finish what they hold and take
    /// nothing new.
    pub shutdown: CancellationToken,
    /// Set first on shutdown: `/readyz` answers 503 so load balancers stop routing here.
    draining: Arc<AtomicBool>,
}

impl AppState {
    /// Builds the node clients. The configuration must already be validated.
    pub fn new(db: PgPool, config: Config) -> Result<Self, String> {
        let nodes = NodeRegistry::new(&config)?;
        let mailer = Mailer::new(&config)?;
        Ok(Self {
            db,
            policy: HealthPolicy::new(&config.health, &config.limits),
            webhook_http: webhooks::build_client(&config.webhooks)?,
            billing_http: crate::payments::build_client()?,
            config: Arc::new(config),
            nodes: Arc::new(nodes),
            limiter: Arc::new(RateLimiter::new()),
            address_limiter: Arc::new(RateLimiter::new()),
            mailer: Arc::new(mailer),
            metrics: Arc::new(Metrics::new()),
            shutdown: CancellationToken::new(),
            draining: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn set_draining(&self) {
        self.draining.store(true, Ordering::SeqCst);
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }
}
