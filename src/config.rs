//! Configuration: a TOML file, validated at start. `MSGPROXY_DATABASE_URL` overrides `database_url`.

use std::collections::HashSet;
use std::fmt;
use std::net::SocketAddr;
use std::path::Path;

use serde::Deserialize;

/// Longest message lifetime. Pinned retries must stay inside OpenWA's 24 h idempotency window.
pub const MAX_MESSAGE_TTL_SECS: u64 = 12 * 60 * 60;
/// Shortest message lifetime a client may ask for.
pub const MIN_MESSAGE_TTL_SECS: u64 = 30;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    #[serde(default)]
    pub database_url: Option<String>,
    #[serde(default)]
    pub dispatcher: DispatcherConfig,
    #[serde(default)]
    pub health: HealthConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub nodes: Vec<NodeConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DispatcherConfig {
    /// Concurrent dispatcher workers in this process.
    pub workers: usize,
    /// Messages claimed per worker per round.
    pub batch_size: i64,
    /// Sleep when the queue is empty, in milliseconds.
    pub idle_poll_ms: u64,
    /// How long a claimed message stays locked to its worker, in seconds.
    pub lease_secs: u64,
    /// First retry delay, in milliseconds. Doubles per attempt.
    pub retry_base_ms: u64,
    /// Longest retry delay, in seconds.
    pub retry_max_secs: u64,
    /// Attempts after which an unpinned message fails.
    pub max_attempts: i32,
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        Self {
            workers: 4,
            batch_size: 16,
            idle_poll_ms: 500,
            lease_secs: 60,
            retry_base_ms: 1_000,
            retry_max_secs: 60,
            max_attempts: 10,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct HealthConfig {
    /// How often every node's session list is polled, in seconds.
    pub poll_interval_secs: u64,
    /// A session not seen in a node's list for this long is ineligible, in seconds.
    pub stale_after_secs: u64,
    /// First cooldown after a failure, in seconds. Doubles per consecutive failure.
    pub cooldown_base_secs: u64,
    /// Longest cooldown, in seconds.
    pub cooldown_max_secs: u64,
    /// When non-zero, a session whose OpenWA `lastActive` is older than this is ineligible.
    pub max_idle_secs: u64,
}

impl Default for HealthConfig {
    fn default() -> Self {
        Self {
            poll_interval_secs: 10,
            stale_after_secs: 60,
            cooldown_base_secs: 30,
            cooldown_max_secs: 900,
            max_idle_secs: 0,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LimitsConfig {
    /// Sends per session in any 60 s window.
    pub per_session_per_minute: i64,
    /// Sends per session in any 24 h window.
    pub per_session_per_day: i64,
    /// Default message lifetime, in seconds.
    pub message_ttl_secs: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            per_session_per_minute: 20,
            per_session_per_day: 1_000,
            message_ttl_secs: 3_600,
        }
    }
}

/// A wa-gateway (OpenWA) node.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// Stable identifier, `[a-z0-9-]`. Sessions are keyed by it: never rename a node in use.
    pub name: String,
    /// Base URL, e.g. `https://wa-node-1.internal`. No trailing `/api`.
    pub base_url: String,
    /// An OpenWA API key with the `operator` role (or `admin`) for the sessions msgproxy uses.
    pub api_key: String,
    /// The secret configured on this node's webhooks (HMAC-SHA256), at least 16 characters.
    pub webhook_secret: String,
    /// Per-request timeout towards the node, in seconds.
    #[serde(default = "default_node_timeout")]
    pub timeout_secs: u64,
}

impl fmt::Debug for NodeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeConfig")
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("webhook_secret", &"<redacted>")
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("listen", &self.listen)
            .field(
                "database_url",
                &self.database_url.as_ref().map(|_| "<redacted>"),
            )
            .field("dispatcher", &self.dispatcher)
            .field("health", &self.health)
            .field("limits", &self.limits)
            .field("nodes", &self.nodes)
            .finish()
    }
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 8080))
}

fn default_node_timeout() -> u64 {
    30
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("invalid configuration in {path}: {source}")]
    Parse {
        path: String,
        source: Box<toml::de::Error>,
    },
    #[error("invalid configuration: {0}")]
    Invalid(String),
}

impl Config {
    /// Reads, parses and validates the file, then applies `MSGPROXY_DATABASE_URL`.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.display().to_string(),
            source,
        })?;
        let mut config = Self::parse(&text).map_err(|e| match e {
            ConfigError::Parse { source, .. } => ConfigError::Parse {
                path: path.display().to_string(),
                source,
            },
            other => other,
        })?;
        if let Ok(url) = std::env::var("MSGPROXY_DATABASE_URL")
            && !url.is_empty()
        {
            config.database_url = Some(url);
        }
        config.validate()?;
        Ok(config)
    }

    /// Parses without validating. Use [`Config::load`] or call [`Config::validate`].
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        toml::from_str(text).map_err(|source| ConfigError::Parse {
            path: "<string>".into(),
            source: Box::new(source),
        })
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        let bad = |msg: String| Err(ConfigError::Invalid(msg));

        match &self.database_url {
            None => return bad("database_url is not set (or set MSGPROXY_DATABASE_URL)".into()),
            Some(url) if !(url.starts_with("postgres://") || url.starts_with("postgresql://")) => {
                return bad("database_url must be a postgres:// URL".into());
            }
            Some(_) => {}
        }

        let d = &self.dispatcher;
        if d.workers == 0 || d.workers > 256 {
            return bad("dispatcher.workers must be 1..=256".into());
        }
        if !(1..=1000).contains(&d.batch_size) {
            return bad("dispatcher.batch_size must be 1..=1000".into());
        }
        if d.idle_poll_ms == 0 {
            return bad("dispatcher.idle_poll_ms must be > 0".into());
        }
        if d.retry_max_secs == 0 || d.retry_base_ms > d.retry_max_secs * 1000 {
            return bad("dispatcher.retry_max_secs must be > 0 and >= retry_base_ms".into());
        }
        if d.max_attempts < 1 {
            return bad("dispatcher.max_attempts must be >= 1".into());
        }

        let h = &self.health;
        if h.poll_interval_secs == 0 {
            return bad("health.poll_interval_secs must be > 0".into());
        }
        if h.stale_after_secs <= h.poll_interval_secs {
            return bad(
                "health.stale_after_secs must be greater than health.poll_interval_secs".into(),
            );
        }
        if h.cooldown_base_secs == 0 || h.cooldown_max_secs < h.cooldown_base_secs {
            return bad("health.cooldown_base_secs must be > 0 and <= cooldown_max_secs".into());
        }

        let l = &self.limits;
        if l.per_session_per_minute < 1 || l.per_session_per_day < l.per_session_per_minute {
            return bad(
                "limits.per_session_per_minute must be >= 1 and <= per_session_per_day".into(),
            );
        }
        if !(MIN_MESSAGE_TTL_SECS..=MAX_MESSAGE_TTL_SECS).contains(&l.message_ttl_secs) {
            return bad(format!(
                "limits.message_ttl_secs must be {MIN_MESSAGE_TTL_SECS}..={MAX_MESSAGE_TTL_SECS}"
            ));
        }

        let mut names = HashSet::new();
        for node in &self.nodes {
            if !is_slug(&node.name) {
                return bad(format!(
                    "node name {:?} must match [a-z0-9][a-z0-9-]{{0,62}}",
                    node.name
                ));
            }
            if !names.insert(node.name.as_str()) {
                return bad(format!("node name {:?} is used twice", node.name));
            }
            let url = node.base_url.trim_end_matches('/');
            if !(url.starts_with("https://") || url.starts_with("http://")) || url.len() < 10 {
                return bad(format!(
                    "node {:?}: base_url must be an http(s) URL",
                    node.name
                ));
            }
            if url.ends_with("/api") {
                return bad(format!(
                    "node {:?}: base_url must not end with /api",
                    node.name
                ));
            }
            if node.api_key.trim().is_empty() {
                return bad(format!("node {:?}: api_key is empty", node.name));
            }
            if node.webhook_secret.len() < 16 {
                return bad(format!(
                    "node {:?}: webhook_secret must be at least 16 characters",
                    node.name
                ));
            }
            if node.timeout_secs == 0 || node.timeout_secs + 5 > d.lease_secs {
                return bad(format!(
                    "node {:?}: timeout_secs must be > 0 and at least 5 s below dispatcher.lease_secs",
                    node.name
                ));
            }
        }
        Ok(())
    }

    pub fn node(&self, name: &str) -> Option<&NodeConfig> {
        self.nodes.iter().find(|n| n.name == name)
    }
}

/// `[a-z0-9][a-z0-9-]{0,62}`: tenant, pool and node names.
pub fn is_slug(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
        database_url = "postgres://u:p@localhost/msgproxy"

        [[nodes]]
        name = "node-1"
        base_url = "https://wa.example.com/"
        api_key = "k"
        webhook_secret = "0123456789abcdef"
    "#;

    #[test]
    fn minimal_config_is_valid_with_defaults() {
        let c = Config::parse(MINIMAL).unwrap();
        c.validate().unwrap();
        assert_eq!(c.listen, default_listen());
        assert_eq!(c.dispatcher.workers, 4);
        assert_eq!(c.limits.message_ttl_secs, 3_600);
        assert_eq!(c.nodes[0].timeout_secs, 30);
        assert!(c.node("node-1").is_some());
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let text = format!("{MINIMAL}\nunexpected = 1\n");
        assert!(matches!(
            Config::parse(&text),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn invalid_values_are_rejected() {
        let cases = [
            ("short secret", MINIMAL.replace("0123456789abcdef", "short")),
            ("node name", MINIMAL.replace("node-1", "Node_1")),
            ("url", MINIMAL.replace("https://wa.example.com/", "ftp://x")),
            (
                "api suffix",
                MINIMAL.replace("wa.example.com/", "wa.example.com/api"),
            ),
            ("db url", MINIMAL.replace("postgres://", "mysql://")),
            (
                "ttl",
                format!("{MINIMAL}\n[limits]\nmessage_ttl_secs = 99999\n"),
            ),
            (
                "stale",
                format!("{MINIMAL}\n[health]\npoll_interval_secs = 60\nstale_after_secs = 60\n"),
            ),
        ];
        for (what, text) in cases {
            let c = Config::parse(&text).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert!(c.validate().is_err(), "{what} should be rejected");
        }
    }

    #[test]
    fn duplicate_nodes_are_rejected() {
        let node = &MINIMAL[MINIMAL.find("[[nodes]]").unwrap()..];
        let text = format!("{MINIMAL}\n{node}");
        assert!(Config::parse(&text).unwrap().validate().is_err());
    }

    #[test]
    fn debug_redacts_secrets() {
        let c = Config::parse(MINIMAL).unwrap();
        let shown = format!("{c:?}");
        assert!(!shown.contains("0123456789abcdef"));
        assert!(!shown.contains("u:p@"));
        assert!(shown.contains("<redacted>"));
    }

    #[test]
    fn the_example_config_is_valid() {
        let c = Config::parse(include_str!("../config.example.toml")).unwrap();
        c.validate().unwrap();
        // The example documents the defaults.
        let d = Config::parse("database_url = \"postgres://x\"").unwrap();
        assert_eq!(c.listen, d.listen);
        assert_eq!(format!("{:?}", c.dispatcher), format!("{:?}", d.dispatcher));
        assert_eq!(format!("{:?}", c.health), format!("{:?}", d.health));
        assert_eq!(format!("{:?}", c.limits), format!("{:?}", d.limits));
        assert_eq!(c.nodes[0].timeout_secs, default_node_timeout());
    }

    #[test]
    fn slug_rules() {
        assert!(is_slug("acme"));
        assert!(is_slug("a-1"));
        assert!(!is_slug(""));
        assert!(!is_slug("-a"));
        assert!(!is_slug("A"));
        assert!(!is_slug(&"a".repeat(64)));
    }
}
