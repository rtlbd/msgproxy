//! Shared application state.

use std::collections::HashMap;
use std::sync::Arc;

use sqlx::PgPool;

use crate::config::Config;
use crate::health::HealthPolicy;
use crate::openwa::NodeClient;

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub config: Arc<Config>,
    pub nodes: Arc<HashMap<String, NodeClient>>,
    pub policy: HealthPolicy,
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
            config: Arc::new(config),
            nodes: Arc::new(nodes),
        })
    }
}
