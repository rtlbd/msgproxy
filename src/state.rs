//! Shared application state.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::health::HealthPolicy;
use crate::metrics::Metrics;
use crate::openwa::NodeClient;
use crate::ratelimit::RateLimiter;
use crate::webhooks;

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub config: Arc<Config>,
    pub nodes: Arc<HashMap<String, NodeClient>>,
    pub policy: HealthPolicy,
    /// Per-tenant API rate limit buckets of this process.
    pub limiter: Arc<RateLimiter>,
    /// This process's counters (`GET /metrics`).
    pub metrics: Arc<Metrics>,
    /// HTTP client for deliveries to tenant webhook endpoints.
    pub webhook_http: reqwest::Client,
    /// Cancelled when the process is asked to stop: workers finish what they hold and take
    /// nothing new.
    pub shutdown: CancellationToken,
    /// Set first on shutdown: `/readyz` answers 503 so load balancers stop routing here.
    draining: Arc<AtomicBool>,
}

impl AppState {
    /// Builds the node clients. The configuration must already be validated.
    pub fn new(db: PgPool, config: Config) -> Result<Self, String> {
        let mut nodes = HashMap::with_capacity(config.nodes.len());
        for node in &config.nodes {
            nodes.insert(node.name.clone(), NodeClient::new(node)?);
        }
        Ok(Self {
            db,
            policy: HealthPolicy::new(&config.health, &config.limits),
            webhook_http: webhooks::build_client(&config.webhooks)?,
            config: Arc::new(config),
            nodes: Arc::new(nodes),
            limiter: Arc::new(RateLimiter::new()),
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
