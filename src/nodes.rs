//! The nodes msgproxy knows, and can learn about while it runs.
//!
//! A node comes from the configuration file (`[[nodes]]`) or from the database (`msgproxy node
//! add`). The registry holds both as one map and is reloaded from the database before every
//! poll, so a node added, changed, disabled or removed on one instance is picked up by all of
//! them within `health.poll_interval_secs`, without a restart.
//!
//! A node from the database has its API key and webhook secret sealed there
//! ([`crate::secrets`]); without `MSGPROXY_SECRET_KEY` such a node cannot be used, and says so.
//! A name in the configuration file wins over the same name in the database.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::config::{Config, NodeConfig};
use crate::openwa::NodeClient;
use crate::secrets::SecretKey;
use crate::store::{self, NodeDefinition};

/// One wa-gateway node, ready to be called.
#[derive(Debug)]
pub struct Node {
    pub name: String,
    pub client: NodeClient,
    /// Signs the node's webhooks to msgproxy.
    pub webhook_secret: String,
    /// Sessions the node should hold at most.
    pub max_sessions: Option<i64>,
    /// `false`: draining. Nothing is sent through it and nothing new is placed on it.
    pub enabled: bool,
    /// Defined in the database rather than in the configuration file.
    pub managed: bool,
    /// How long one request to the node may take.
    pub timeout: Duration,
    /// Keys the fingerprint of what is registered on the node's sessions
    /// ([`crate::registration::fingerprint`]). Made from the node's API key, which is not in
    /// the database in the clear: the stored fingerprints alone give nothing to guess at.
    pub fingerprint_key: [u8; 32],
    /// Everything a client is built from: when it changes, the client is built anew.
    definition: String,
}

type NodeMap = HashMap<String, Arc<Node>>;

pub struct NodeRegistry {
    /// The nodes of the configuration file.
    fixed: Vec<NodeConfig>,
    lease_secs: u64,
    key: Option<SecretKey>,
    current: RwLock<Arc<NodeMap>>,
    reloaded: Mutex<Option<Instant>>,
}

/// The context a node's secret is sealed for: the node, the field, and the address the secret
/// is used at. A sealed value moved to another row, another column or another address does not
/// open, so nobody who can only write to the database can have a node's key sent elsewhere.
pub fn seal_context(node: &str, field: &str, base_url: &str) -> String {
    format!("node:{node}:{field}:{base_url}")
}

fn fingerprint_key(api_key: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"msgproxy node webhook fingerprint key v1\0");
    hasher.update(api_key.as_bytes());
    hasher.finalize().into()
}

fn definition(config: &NodeConfig) -> String {
    // Lengths in front, so that no part can run into the next.
    [
        config.base_url.as_str(),
        config.api_key.as_str(),
        &config.timeout_secs.to_string(),
    ]
    .iter()
    .map(|part| format!("{}:{part}", part.len()))
    .collect()
}

fn build(
    config: &NodeConfig,
    enabled: bool,
    managed: bool,
    previous: Option<&Arc<Node>>,
) -> Result<Arc<Node>, String> {
    let definition = definition(config);
    // Keep the client (and its open connections) while the node is defined the same way.
    let client = match previous {
        Some(node) if node.definition == definition => node.client.clone(),
        _ => NodeClient::new(config)?,
    };
    Ok(Arc::new(Node {
        name: config.name.clone(),
        client,
        webhook_secret: config.webhook_secret.clone(),
        max_sessions: config.max_sessions,
        enabled,
        managed,
        timeout: Duration::from_secs(config.timeout_secs),
        fingerprint_key: fingerprint_key(&config.api_key),
        definition,
    }))
}

impl NodeRegistry {
    /// The registry with the configuration file's nodes. Nodes from the database join on the
    /// first [`NodeRegistry::reload`]. The configuration must already be validated.
    pub fn new(config: &Config) -> Result<Self, String> {
        let key = match config.secret_key.as_deref() {
            Some(text) => Some(SecretKey::from_hex(text).map_err(|e| e.to_string())?),
            None => None,
        };
        let mut map = NodeMap::with_capacity(config.nodes.len());
        for node in &config.nodes {
            map.insert(node.name.clone(), build(node, true, false, None)?);
        }
        Ok(Self {
            fixed: config.nodes.clone(),
            lease_secs: config.dispatcher.lease_secs,
            key,
            current: RwLock::new(Arc::new(map)),
            reloaded: Mutex::new(None),
        })
    }

    /// The key nodes' secrets are sealed with, when one is configured.
    pub fn key(&self) -> Option<&SecretKey> {
        self.key.as_ref()
    }

    /// Every node, as of the last reload.
    pub fn snapshot(&self) -> Arc<NodeMap> {
        self.current
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn get(&self, name: &str) -> Option<Arc<Node>> {
        self.snapshot().get(name).cloned()
    }

    pub fn len(&self) -> usize {
        self.snapshot().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether `name` is a node of the configuration file (which cannot be changed at runtime).
    pub fn is_fixed(&self, name: &str) -> bool {
        self.fixed.iter().any(|n| n.name == name)
    }

    /// Turns a node's row into its configuration: opens its sealed secrets and checks it can be
    /// used with this process's settings. The reason is for the operator's log.
    fn open(&self, row: &NodeDefinition) -> Result<NodeConfig, String> {
        let (Some(base_url), Some(api_key), Some(webhook_secret), Some(timeout_secs)) = (
            row.base_url.as_deref(),
            row.api_key_sealed.as_deref(),
            row.webhook_secret_sealed.as_deref(),
            row.timeout_secs,
        ) else {
            return Err("its definition is incomplete".to_owned());
        };
        let Some(key) = &self.key else {
            return Err(
                "it is defined in the database, and MSGPROXY_SECRET_KEY is not set".to_owned(),
            );
        };
        let open = |field: &str, sealed: &[u8]| {
            key.open(&seal_context(&row.name, field, base_url), sealed)
                .map_err(|_| {
                    format!(
                        "its {field} does not open: MSGPROXY_SECRET_KEY is not the key it was \
                         sealed with, or its address was changed outside `node add --replace`"
                    )
                })
        };
        let timeout_secs = u64::try_from(timeout_secs).unwrap_or(0);
        if timeout_secs == 0 || timeout_secs + 5 > self.lease_secs {
            return Err(format!(
                "its timeout_secs ({timeout_secs}) must be at least 5 s below \
                 dispatcher.lease_secs ({})",
                self.lease_secs
            ));
        }
        Ok(NodeConfig {
            name: row.name.clone(),
            base_url: base_url.to_owned(),
            api_key: open("api_key", api_key)?,
            webhook_secret: open("webhook_secret", webhook_secret)?,
            timeout_secs,
            max_sessions: row.max_sessions.map(i64::from),
        })
    }

    /// Reads the nodes from the database and replaces the map: the configuration file's nodes
    /// (with the `enabled` flag the database holds for them) and the database's own.
    pub async fn reload(&self, db: &PgPool) -> sqlx::Result<()> {
        let rows = store::node_definitions(db).await?;
        let previous = self.snapshot();
        let mut map = NodeMap::with_capacity(self.fixed.len() + rows.len());
        for config in &self.fixed {
            let enabled = rows
                .iter()
                .find(|r| r.name == config.name)
                .is_none_or(|r| r.enabled);
            match build(config, enabled, false, previous.get(&config.name)) {
                Ok(node) => {
                    map.insert(config.name.clone(), node);
                }
                Err(reason) => tracing::error!(node = %config.name, reason, "node unusable"),
            }
        }
        for row in rows.iter().filter(|r| r.managed) {
            if map.contains_key(&row.name) {
                tracing::warn!(node = %row.name,
                    "this node is defined in the configuration file and in the database: the \
                     file wins");
                continue;
            }
            let node = self
                .open(row)
                .and_then(|config| build(&config, row.enabled, true, previous.get(&row.name)));
            match node {
                Ok(node) => {
                    map.insert(row.name.clone(), node);
                }
                Err(reason) => {
                    tracing::error!(node = %row.name, reason, "node from the database unusable");
                }
            }
        }
        *self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(map);
        *self
            .reloaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
        Ok(())
    }

    /// Reloads unless that was done within `max_age`. For a caller that just missed a node (a
    /// webhook from a node another instance added a moment ago) without letting such misses
    /// turn into a query each.
    pub async fn reload_if_older(&self, db: &PgPool, max_age: Duration) -> sqlx::Result<()> {
        let fresh = self
            .reloaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some_and(|at| at.elapsed() < max_age);
        if fresh {
            return Ok(());
        }
        self.reload(db).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(base_url: &str, api_key: &str, timeout_secs: u64) -> NodeConfig {
        NodeConfig {
            name: "n".into(),
            base_url: base_url.into(),
            api_key: api_key.into(),
            webhook_secret: "0123456789abcdef".into(),
            timeout_secs,
            max_sessions: None,
        }
    }

    #[test]
    fn a_client_is_kept_while_the_node_is_defined_the_same_way() {
        let config = node("https://wa.example.com", "k", 30);
        let first = build(&config, true, false, None).unwrap();
        assert!(first.enabled && !first.managed);
        // Disabling it, or changing only what is not part of the client, keeps the definition.
        let disabled = build(&config, false, true, Some(&first)).unwrap();
        assert_eq!(disabled.definition, first.definition);
        assert!(!disabled.enabled && disabled.managed);
        // Each of these is a different node to talk to.
        for changed in [
            node("https://other.example.com", "k", 30),
            node("https://wa.example.com", "k2", 30),
            node("https://wa.example.com", "k", 10),
        ] {
            assert_ne!(definition(&changed), first.definition);
        }
        // Parts cannot run into each other.
        assert_ne!(
            definition(&node("https://a", "bc", 30)),
            definition(&node("https://ab", "c", 30))
        );
    }

    #[test]
    fn secrets_are_sealed_per_node_field_and_address() {
        let at = "http://10.0.0.1:2785";
        assert_eq!(
            seal_context("node-1", "api_key", at),
            "node:node-1:api_key:http://10.0.0.1:2785"
        );
        assert_ne!(
            seal_context("node-1", "api_key", at),
            seal_context("node-1", "webhook_secret", at)
        );
        assert_ne!(
            seal_context("node-1", "api_key", at),
            seal_context("node-1", "api_key", "http://attacker.example.com"),
            "a key sealed for one address does not open for another"
        );
        assert_ne!(fingerprint_key("key-a"), fingerprint_key("key-b"));
    }
}
