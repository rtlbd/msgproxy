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
    pub circuit_breaker: CircuitBreakerConfig,
    #[serde(default)]
    pub recovery: RecoveryConfig,
    #[serde(default)]
    pub webhooks: WebhooksConfig,
    #[serde(default)]
    pub audit: AuditConfig,
    #[serde(default)]
    pub shutdown: ShutdownConfig,
    #[serde(default)]
    pub metrics: MetricsConfig,
    #[serde(default)]
    pub registration: RegistrationConfig,
    #[serde(default)]
    pub meta_cloud: MetaCloudConfig,
    #[serde(default)]
    pub app: AppConfig,
    #[serde(default)]
    pub console: ConsoleConfig,
    #[serde(default)]
    pub email: EmailConfig,
    #[serde(default)]
    pub stats: StatsConfig,
    #[serde(default)]
    pub billing: BillingConfig,
    #[serde(default)]
    pub data: DataConfig,
    #[serde(default)]
    pub legal: LegalConfig,
    /// The URL nodes reach msgproxy at, e.g. `https://msgproxy.internal` (no path). When set,
    /// msgproxy registers its webhook on every session a tenant uses.
    #[serde(default)]
    pub public_url: Option<String>,
    /// The key that seals the secrets of nodes defined in the database: 64 hexadecimal
    /// characters. `MSGPROXY_SECRET_KEY` overrides it. Needed only for `msgproxy node add`.
    #[serde(default)]
    pub secret_key: Option<String>,
    /// Reverse proxies in front of msgproxy that append to `X-Forwarded-For`. 0 uses the
    /// connection's address as the client address (audit log).
    #[serde(default)]
    pub trusted_proxy_hops: usize,
    #[serde(default)]
    pub nodes: Vec<NodeConfig>,
}

/// Who runs the service, as the App's privacy policy and terms (`/privacy`, `/terms`) name it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LegalConfig {
    /// The company or person that runs the service. Default: `billing.seller_name`.
    pub operator: Option<String>,
    /// Its postal address. Default: `billing.seller_address`.
    pub address: Option<String>,
    /// Where people write about their data and the terms.
    pub contact_email: Option<String>,
    /// Whose laws govern the terms and whose courts settle disputes, e.g. `Bangladesh`.
    pub jurisdiction: Option<String>,
}

impl LegalConfig {
    fn check(&self) -> Result<(), String> {
        for (name, value) in [
            ("operator", &self.operator),
            ("address", &self.address),
            ("contact_email", &self.contact_email),
            ("jurisdiction", &self.jurisdiction),
        ] {
            if value.as_deref().is_some_and(|v| v.trim().is_empty()) {
                return Err(format!(
                    "legal.{name} must not be empty; leave it out instead"
                ));
            }
        }
        if let Some(email) = &self.contact_email
            && email.parse::<lettre::Address>().is_err()
        {
            return Err(format!(
                "legal.contact_email {email:?} is not an e-mail address"
            ));
        }
        Ok(())
    }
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
    /// When non-zero, a request without an `Idempotency-Key` that repeats an identical request
    /// of the same tenant within this many seconds returns the earlier message.
    pub dedupe_window_secs: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            per_session_per_minute: 20,
            per_session_per_day: 1_000,
            message_ttl_secs: 3_600,
            dedupe_window_secs: 0,
        }
    }
}

/// Longest duplicate-suppression window.
pub const MAX_DEDUPE_WINDOW_SECS: u64 = 24 * 60 * 60;

/// Node circuit breaker: stops every request to a node that does not answer.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CircuitBreakerConfig {
    /// Failures in a row (failed polls, refused connections) that open a node's circuit.
    pub failure_threshold: i32,
    /// How long the circuit stays open before the node is probed, in seconds. Doubles each time
    /// the probe fails or the circuit opens again soon after closing.
    pub open_secs: u64,
    /// Longest open period, in seconds.
    pub open_max_secs: u64,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 3,
            open_secs: 30,
            open_max_secs: 600,
        }
    }
}

/// When msgproxy starts a session again on its node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartSessions {
    /// Never: the node (or its operator) starts its own sessions.
    Never,
    /// Sessions that were ready until their node stopped answering, once it answers again.
    AfterNodeOutage,
    /// Every assigned, linked session the node reports as disconnected without an engine.
    Always,
}

/// Session recovery after a node restart.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RecoveryConfig {
    pub restart_sessions: RestartSessions,
    /// Start requests per session before msgproxy gives up on it.
    pub max_attempts: i32,
    /// Delay before the second start request, in seconds. Doubles per attempt.
    pub retry_base_secs: u64,
    /// Sessions started per node per poll, so a node is not asked to launch every engine at once.
    pub starts_per_poll: i64,
}

impl Default for RecoveryConfig {
    fn default() -> Self {
        Self {
            restart_sessions: RestartSessions::AfterNodeOutage,
            max_attempts: 5,
            retry_base_secs: 30,
            starts_per_poll: 2,
        }
    }
}

/// Tenant webhooks: delivery of message events to each tenant's endpoint.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct WebhooksConfig {
    /// Concurrent delivery workers in this process. 0 disables delivery in this process.
    pub workers: usize,
    /// Events claimed per worker per round.
    pub batch_size: i64,
    /// Per-request timeout towards a tenant's endpoint, in seconds.
    pub timeout_secs: u64,
    /// Deliveries tried before an event is `failed` (it can still be replayed).
    pub max_attempts: i32,
    /// Delay before the second delivery, in seconds. Doubles per attempt.
    pub retry_base_secs: u64,
    /// Longest delay between deliveries, in seconds.
    pub retry_max_secs: u64,
    /// Events (and their delivery log) older than this are deleted. 0 keeps them forever.
    pub retention_days: u64,
    /// Accept `http://` endpoints. Off: only `https://`.
    pub allow_http: bool,
    /// Deliver to private, loopback and link-local addresses. Off: public addresses only.
    pub allow_private_addresses: bool,
}

impl Default for WebhooksConfig {
    fn default() -> Self {
        Self {
            workers: 2,
            batch_size: 16,
            timeout_secs: 10,
            max_attempts: 12,
            retry_base_secs: 30,
            retry_max_secs: 3_600,
            retention_days: 30,
            allow_http: false,
            allow_private_addresses: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AuditConfig {
    /// Audit records older than this are deleted. 0 keeps them forever.
    pub retention_days: u64,
}

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            retention_days: 365,
        }
    }
}

/// Registration of msgproxy's webhook on node sessions (active when `public_url` is set).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RegistrationConfig {
    /// How often a registration that is in order is looked at again on its node, in seconds.
    pub recheck_secs: u64,
    /// Delay before a failed registration is tried again, in seconds.
    pub retry_secs: u64,
    /// Sessions handled per node per poll.
    pub per_poll: i64,
}

impl Default for RegistrationConfig {
    fn default() -> Self {
        Self {
            recheck_secs: 3_600,
            retry_secs: 300,
            per_poll: 5,
        }
    }
}

/// What kind of gateway a node is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize)]
pub enum Provider {
    /// A wa-gateway (OpenWA) host: WhatsApp accounts linked as devices.
    #[default]
    #[serde(rename = "openwa")]
    OpenWa,
    /// A WhatsApp Business Account on Meta's official Cloud API: its phone numbers are the
    /// node's sessions.
    #[serde(rename = "meta-cloud")]
    MetaCloud,
}

impl Provider {
    pub const ALL: [Provider; 2] = [Provider::OpenWa, Provider::MetaCloud];

    pub fn as_str(self) -> &'static str {
        match self {
            Provider::OpenWa => "openwa",
            Provider::MetaCloud => "meta-cloud",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == text)
    }

    /// Whether a session of this provider can send a message template. Linked devices cannot:
    /// templates exist only on the official API.
    pub fn sends_templates(self) -> bool {
        matches!(self, Provider::MetaCloud)
    }

    /// Whether repeating a send on the same session with the same key can never send twice.
    /// OpenWA keeps an idempotency key per session; the Cloud API has nothing of the kind, so
    /// an attempt whose answer was lost is never repeated there.
    pub fn retry_is_idempotent(self) -> bool {
        matches!(self, Provider::OpenWa)
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where the Cloud API lives unless a node says otherwise.
pub const META_BASE_URL: &str = "https://graph.facebook.com";

/// Settings for nodes of the `meta-cloud` provider.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct MetaCloudConfig {
    /// The Graph API version used for a node that names none, e.g. `v25.0`.
    pub api_version: String,
    /// How often a business account's phone numbers are read, in seconds. Meta limits these
    /// calls per account and hour, and all msgproxy instances share one reading.
    pub poll_interval_secs: u64,
    /// A phone number not seen for this long is not used, in seconds.
    pub stale_after_secs: u64,
    /// How long an attempt whose answer was lost waits for Meta's webhook to say what became
    /// of it, in seconds. Then the message ends `unknown`. It is never sent again.
    pub confirm_secs: u64,
    /// Sends through one phone number in any 60 s, before msgproxy uses another number or
    /// waits. Meta's own throughput limit (80 messages per second by default) stays above it.
    /// msgproxy sets no daily budget for a phone number: Meta's messaging limits apply.
    pub per_number_per_minute: i64,
}

impl Default for MetaCloudConfig {
    fn default() -> Self {
        Self {
            api_version: DEFAULT_META_API_VERSION.to_owned(),
            poll_interval_secs: 60,
            stale_after_secs: 300,
            confirm_secs: 120,
            per_number_per_minute: 600,
        }
    }
}

/// The Graph API version msgproxy was written against.
pub const DEFAULT_META_API_VERSION: &str = "v25.0";

/// `v<major>.<minor>`, as Graph API versions are written.
pub fn is_api_version(text: &str) -> bool {
    let Some((major, minor)) = text.strip_prefix('v').and_then(|v| v.split_once('.')) else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.len() <= 3 && s.bytes().all(|b| b.is_ascii_digit());
    digits(major) && digits(minor)
}

/// Prometheus metrics (`GET /metrics`).
#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct MetricsConfig {
    /// The bearer token a scraper must send. Not set: `/metrics` does not exist.
    pub token: Option<String>,
}

impl fmt::Debug for MetricsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetricsConfig")
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// The dashboard's accounts API (`/app/v1`, `docs/app-api.md`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AppConfig {
    /// `/app/v1` exists only when true.
    pub enabled: bool,
    /// The service's name as people see it: in authenticator apps, for one.
    pub name: String,
    /// Where people open the dashboard, e.g. `https://app.example.com` (no path): the links in
    /// e-mails point there, and a browser request from any other origin is refused.
    pub url: Option<String>,
    /// Whether anyone may create an account. Invitations need accounts too.
    pub signup: bool,
    /// The plan of a workspace created in the dashboard.
    pub workspace_plan: String,
    /// Workspaces one person may own.
    pub max_owned_workspaces: i64,
    /// Days a login lasts.
    pub session_days: u32,
    /// Send the login cookie only over HTTPS. Turn off only for local development over HTTP.
    pub cookie_secure: bool,
    /// Requests a minute per client address to the routes that take a password or send an
    /// e-mail (sign-up, login, password reset), in each instance; half of it at once.
    pub attempts_per_minute: u32,
    /// Where clients reach `/v1`, shown in the dashboard's examples (`curl`). Default: `url`.
    pub api_url: Option<String>,
    /// Most messages one CSV export of the message log holds.
    pub export_max_rows: i64,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            name: "msgproxy".to_owned(),
            url: None,
            signup: true,
            workspace_plan: "default".to_owned(),
            max_owned_workspaces: 3,
            session_days: 30,
            cookie_secure: true,
            attempts_per_minute: 20,
            api_url: None,
            export_max_rows: 100_000,
        }
    }
}

/// The operator Console (`/console/v1`, `docs/console-api.md`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ConsoleConfig {
    /// `/console/v1` exists only when true (and the App is enabled: operators are its users).
    pub enabled: bool,
    /// Where operators open the Console, e.g. `https://console.example.com` (no path). A browser
    /// request to `/console/v1` that changes something must come from here. Default: `app.url`.
    pub url: Option<String>,
    /// Hours a Console login lasts.
    pub session_hours: u32,
}

impl Default for ConsoleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: None,
            session_hours: 12,
        }
    }
}

impl ConsoleConfig {
    /// The origin browser requests to the Console come from.
    pub fn origin<'a>(&'a self, app: &'a AppConfig) -> Option<&'a str> {
        self.url.as_deref().or(app.url.as_deref())
    }
}

/// The daily message counts of the dashboard's charts (`message_stats_daily`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StatsConfig {
    /// How often the counts are recounted, in seconds.
    pub interval_secs: u64,
    /// UTC days recounted each time, today included: a message's status can still change
    /// (a receipt, a late `read`) for this long after it was accepted.
    pub recount_days: u32,
}

impl Default for StatsConfig {
    fn default() -> Self {
        Self {
            interval_secs: 60,
            recount_days: 3,
        }
    }
}

/// Data (phase 5, `docs/operations.md#data`): the retention of message texts, workspace
/// exports and the deletion of workspaces.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DataConfig {
    /// How often retention, the purge of deleted workspaces and the expiry of exports run, in
    /// seconds.
    pub interval_secs: u64,
    /// Messages (or inbound messages) whose text one statement of the retention job clears.
    pub retention_batch: i64,
    /// Statements the retention job runs at most each time, across every tenant: the most
    /// work one run does is `retention_batch * retention_max_batches` rows.
    pub retention_max_batches: u32,
    /// Days between a workspace's deletion and the removal of its data; the deletion can be
    /// cancelled until then.
    pub deletion_grace_days: i64,
    /// Rows one statement of the purge of a deleted workspace removes.
    pub purge_batch: i64,
    /// Statements the purge runs at most each time.
    pub purge_max_batches: u32,
    /// Where finished exports are written. Must be shared by every instance (a volume). Not
    /// set: they are stored in the database.
    pub export_dir: Option<std::path::PathBuf>,
    /// Hours an export can be downloaded once it is ready; then it is deleted.
    pub export_link_hours: i64,
    /// Most rows of each kind (messages, events, audit records) one export holds.
    pub export_max_rows: i64,
    /// How often an instance looks for an export to build, in seconds.
    pub export_poll_secs: u64,
}

impl Default for DataConfig {
    fn default() -> Self {
        Self {
            interval_secs: 300,
            retention_batch: 1_000,
            retention_max_batches: 50,
            deletion_grace_days: 7,
            purge_batch: 2_000,
            purge_max_batches: 50,
            export_dir: None,
            export_link_hours: 24,
            export_max_rows: 1_000_000,
            export_poll_secs: 5,
        }
    }
}

impl DataConfig {
    fn check(&self) -> Result<(), String> {
        if !(10..=86_400).contains(&self.interval_secs) {
            return Err("data.interval_secs must be 10..=86400".into());
        }
        if !(1..=100_000).contains(&self.retention_batch)
            || !(1..=100_000).contains(&self.purge_batch)
        {
            return Err("data.retention_batch and data.purge_batch must be 1..=100000".into());
        }
        if !(1..=10_000).contains(&self.retention_max_batches)
            || !(1..=10_000).contains(&self.purge_max_batches)
        {
            return Err(
                "data.retention_max_batches and data.purge_max_batches must be 1..=10000".into(),
            );
        }
        if !(0..=365).contains(&self.deletion_grace_days) {
            return Err("data.deletion_grace_days must be 0..=365".into());
        }
        if !(1..=24 * 30).contains(&self.export_link_hours) {
            return Err("data.export_link_hours must be 1..=720".into());
        }
        if !(1..=100_000_000).contains(&self.export_max_rows) {
            return Err("data.export_max_rows must be 1..=100000000".into());
        }
        if !(1..=3600).contains(&self.export_poll_secs) {
            return Err("data.export_poll_secs must be 1..=3600".into());
        }
        if self.export_dir.as_ref().is_some_and(|d| !d.is_absolute()) {
            return Err("data.export_dir must be an absolute path".into());
        }
        Ok(())
    }
}

/// Billing (phase 4, `docs/operations.md#billing`): trials, the subscription's states, and
/// the payment providers. Prices are not here: they are plan data the operator sets.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BillingConfig {
    /// Workspaces made in the App get a subscription (and a trial), and are billed.
    pub enabled: bool,
    /// Days of the trial a new workspace starts with, on `app.workspace_plan`. 0: none, the
    /// first payment is due at once.
    pub trial_days: i64,
    /// Days a payment may be late before the workspace is suspended (sends refused).
    pub grace_days: i64,
    /// Days before a trial or a paid period ends that a reminder is e-mailed.
    pub reminder_days: i64,
    /// How often the subscriptions are checked, in seconds.
    pub interval_secs: u64,
    /// The currency of a new workspace (`BDT` or `USD`); the owner can change it.
    pub currency: String,
    /// VAT added to every invoice, in percent (15 for 15 %). 0: none.
    pub vat_percent: f64,
    /// The seller printed on invoices: name, address and BIN/VAT number.
    pub seller_name: Option<String>,
    pub seller_address: Option<String>,
    pub seller_tax_id: Option<String>,
    /// Shown in the App to those who pay by bank transfer (account name, number, bank, the
    /// reference to use). An operator marks such an invoice paid in the Console.
    pub bank_transfer: Option<String>,
    /// Where the providers send their callbacks and people back from a checkout, e.g.
    /// `https://app.example.com` (no path). Default: `app.url`.
    pub callback_url: Option<String>,
    pub sslcommerz: Option<SslcommerzConfig>,
    pub stripe: Option<StripeConfig>,
}

impl Default for BillingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            trial_days: 14,
            grace_days: 7,
            reminder_days: 3,
            interval_secs: 60,
            currency: "BDT".to_owned(),
            vat_percent: 0.0,
            seller_name: None,
            seller_address: None,
            seller_tax_id: None,
            bank_transfer: None,
            callback_url: None,
            sslcommerz: None,
            stripe: None,
        }
    }
}

impl BillingConfig {
    /// The secrets from the environment, which override the file:
    /// `MSGPROXY_SSLCOMMERZ_STORE_PASSWORD`, `MSGPROXY_STRIPE_SECRET_KEY`,
    /// `MSGPROXY_STRIPE_WEBHOOK_SECRET`.
    pub fn apply_env(&mut self, var: impl Fn(&str) -> Option<String>) {
        let var = |name: &str| var(name).filter(|v| !v.is_empty());
        if let Some(s) = &mut self.sslcommerz
            && let Some(password) = var("MSGPROXY_SSLCOMMERZ_STORE_PASSWORD")
        {
            s.store_password = password;
        }
        if let Some(s) = &mut self.stripe {
            if let Some(key) = var("MSGPROXY_STRIPE_SECRET_KEY") {
                s.secret_key = key;
            }
            if let Some(secret) = var("MSGPROXY_STRIPE_WEBHOOK_SECRET") {
                s.webhook_secret = secret;
            }
        }
    }

    /// VAT in basis points (15 % is 1500).
    pub fn vat_rate_bp(&self) -> i32 {
        // Checked to be 0..=100 %: at most 10 000, which fits.
        (self.vat_percent * 100.0).round() as i32
    }
}

impl fmt::Debug for BillingConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BillingConfig")
            .field("enabled", &self.enabled)
            .field("trial_days", &self.trial_days)
            .field("grace_days", &self.grace_days)
            .field("reminder_days", &self.reminder_days)
            .field("interval_secs", &self.interval_secs)
            .field("currency", &self.currency)
            .field("vat_percent", &self.vat_percent)
            .field("callback_url", &self.callback_url)
            .field("sslcommerz", &self.sslcommerz)
            .field("stripe", &self.stripe)
            .finish_non_exhaustive()
    }
}

/// SSLCommerz (Bangladesh: cards, bKash, Nagad, Rocket, internet banking), in BDT.
#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SslcommerzConfig {
    pub store_id: String,
    /// `MSGPROXY_SSLCOMMERZ_STORE_PASSWORD` overrides it.
    pub store_password: String,
    /// The sandbox (`sandbox.sslcommerz.com`) instead of the live gateway
    /// (`securepay.sslcommerz.com`).
    pub sandbox: bool,
    /// Another address for the gateway (tests).
    pub base_url: Option<String>,
}

impl SslcommerzConfig {
    pub fn base(&self) -> &str {
        match &self.base_url {
            Some(url) => url,
            None if self.sandbox => "https://sandbox.sslcommerz.com",
            None => "https://securepay.sslcommerz.com",
        }
    }
}

impl fmt::Debug for SslcommerzConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SslcommerzConfig")
            .field("store_id", &self.store_id)
            .field("store_password", &"<redacted>")
            .field("sandbox", &self.sandbox)
            .field("base_url", &self.base_url)
            .finish()
    }
}

/// Stripe (cards abroad), in USD, through Checkout.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StripeConfig {
    /// `sk_test_…` (or `rk_test_…`) unless `live`. `MSGPROXY_STRIPE_SECRET_KEY` overrides it.
    pub secret_key: String,
    /// The webhook endpoint's signing secret, `whsec_…`. `MSGPROXY_STRIPE_WEBHOOK_SECRET`
    /// overrides it.
    pub webhook_secret: String,
    /// Live keys instead of test ones: checked against the key, so a test key never runs live.
    pub live: bool,
    /// How old a signed webhook may be, in seconds.
    pub tolerance_secs: i64,
    /// Another address for the API (tests).
    pub api_base: Option<String>,
}

impl Default for StripeConfig {
    fn default() -> Self {
        Self {
            secret_key: String::new(),
            webhook_secret: String::new(),
            live: false,
            tolerance_secs: 300,
            api_base: None,
        }
    }
}

impl StripeConfig {
    pub fn base(&self) -> &str {
        self.api_base.as_deref().unwrap_or("https://api.stripe.com")
    }
}

impl fmt::Debug for StripeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StripeConfig")
            .field("secret_key", &"<redacted>")
            .field("webhook_secret", &"<redacted>")
            .field("live", &self.live)
            .field("tolerance_secs", &self.tolerance_secs)
            .field("api_base", &self.api_base)
            .finish()
    }
}

/// How msgproxy sends e-mail (account verification, password resets, invitations).
#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct EmailConfig {
    /// The sender, e.g. `msgproxy <no-reply@example.com>`.
    pub from: Option<String>,
    /// `smtps://user:password@host:465` (TLS), or `smtp://user:password@host:587?tls=required`
    /// (STARTTLS). `MSGPROXY_SMTP_URL` overrides it.
    pub smtp_url: Option<String>,
    /// Write e-mails to the log instead of sending them: for development only. Without it,
    /// `smtp_url` is required when the dashboard is enabled.
    pub log_only: bool,
}

impl fmt::Debug for EmailConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmailConfig")
            .field("from", &self.from)
            .field("smtp_url", &self.smtp_url.as_ref().map(|_| "<redacted>"))
            .field("log_only", &self.log_only)
            .finish()
    }
}

/// Shortest metrics token accepted.
pub const MIN_METRICS_TOKEN_LEN: usize = 16;

/// What `msgproxy serve` does on SIGTERM / Ctrl-C.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ShutdownConfig {
    /// Seconds `/readyz` answers 503 before the listener closes, so a load balancer can stop
    /// routing here first.
    pub drain_delay_secs: u64,
    /// Seconds in-flight requests, sends and webhook deliveries get to finish. After that they
    /// are abandoned (their leases expire and another instance takes over safely).
    pub grace_secs: u64,
}

impl Default for ShutdownConfig {
    fn default() -> Self {
        Self {
            drain_delay_secs: 0,
            grace_secs: 40,
        }
    }
}

/// A node: a wa-gateway (OpenWA) host, or a WhatsApp Business Account on Meta's Cloud API.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// Stable identifier, `[a-z0-9-]`. Sessions are keyed by it: never rename a node in use.
    pub name: String,
    /// What kind of gateway it is. Default `openwa`.
    #[serde(default)]
    pub provider: Provider,
    /// `openwa`: the base URL, e.g. `https://wa-node-1.internal`, no trailing `/api`.
    /// `meta-cloud`: where the Graph API is; not set, `https://graph.facebook.com`.
    #[serde(default)]
    pub base_url: String,
    /// `openwa`: an API key with the `operator` role (or `admin`) for the sessions msgproxy
    /// uses. `meta-cloud`: an access token (a system user's) for the business account.
    pub api_key: String,
    /// The key the node's webhooks are signed with (HMAC-SHA256), at least 16 characters.
    /// `openwa`: the secret configured on the node's webhooks. `meta-cloud`: the App Secret
    /// of the Meta app that delivers the account's webhooks.
    pub webhook_secret: String,
    /// `meta-cloud`: the id of the WhatsApp Business Account whose phone numbers are used.
    #[serde(default)]
    pub account_id: Option<String>,
    /// `meta-cloud`: the token Meta sends when it verifies the webhook URL, at least 16
    /// characters. Chosen by the operator and entered in the Meta app's webhook settings.
    #[serde(default)]
    pub verify_token: Option<String>,
    /// `meta-cloud`: the Graph API version, e.g. `v25.0`. Not set: `meta_cloud.api_version`.
    #[serde(default)]
    pub api_version: Option<String>,
    /// Per-request timeout towards the node, in seconds.
    #[serde(default = "default_node_timeout")]
    pub timeout_secs: u64,
    /// Sessions the node should hold at most. Not set: no limit known.
    #[serde(default)]
    pub max_sessions: Option<i64>,
}

impl fmt::Debug for NodeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeConfig")
            .field("name", &self.name)
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("webhook_secret", &"<redacted>")
            .field("account_id", &self.account_id)
            .field(
                "verify_token",
                &self.verify_token.as_ref().map(|_| "<redacted>"),
            )
            .field("api_version", &self.api_version)
            .field("timeout_secs", &self.timeout_secs)
            .field("max_sessions", &self.max_sessions)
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
            .field("circuit_breaker", &self.circuit_breaker)
            .field("recovery", &self.recovery)
            .field("webhooks", &self.webhooks)
            .field("audit", &self.audit)
            .field("shutdown", &self.shutdown)
            .field("metrics", &self.metrics)
            .field("registration", &self.registration)
            .field("meta_cloud", &self.meta_cloud)
            .field("public_url", &self.public_url)
            .field(
                "secret_key",
                &self.secret_key.as_ref().map(|_| "<redacted>"),
            )
            .field("trusted_proxy_hops", &self.trusted_proxy_hops)
            .field("billing", &self.billing)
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
        if let Ok(key) = std::env::var("MSGPROXY_SECRET_KEY")
            && !key.is_empty()
        {
            config.secret_key = Some(key);
        }
        if let Ok(url) = std::env::var("MSGPROXY_SMTP_URL")
            && !url.is_empty()
        {
            config.email.smtp_url = Some(url);
        }
        config.billing.apply_env(|name| std::env::var(name).ok());
        config.validate()?;
        Ok(config)
    }

    /// Parses without validating. Use [`Config::load`] or call [`Config::validate`].
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut config: Self = toml::from_str(text).map_err(|source| ConfigError::Parse {
            path: "<string>".into(),
            source: Box::new(source),
        })?;
        for node in &mut config.nodes {
            node.base_url = node.base_url.trim_end_matches('/').to_owned();
            if node.provider == Provider::MetaCloud && node.base_url.is_empty() {
                node.base_url = META_BASE_URL.to_owned();
            }
        }
        Ok(config)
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

        if l.dedupe_window_secs > MAX_DEDUPE_WINDOW_SECS {
            return bad(format!(
                "limits.dedupe_window_secs must be 0..={MAX_DEDUPE_WINDOW_SECS}"
            ));
        }

        let b = &self.circuit_breaker;
        if b.failure_threshold < 1 {
            return bad("circuit_breaker.failure_threshold must be >= 1".into());
        }
        if b.open_secs == 0 || b.open_max_secs < b.open_secs {
            return bad("circuit_breaker.open_secs must be > 0 and <= open_max_secs".into());
        }

        let r = &self.recovery;
        if r.max_attempts < 1 || r.retry_base_secs == 0 || r.starts_per_poll < 1 {
            return bad(
                "recovery.max_attempts, retry_base_secs and starts_per_poll must be >= 1".into(),
            );
        }

        let w = &self.webhooks;
        if w.workers > 64 {
            return bad("webhooks.workers must be 0..=64".into());
        }
        if !(1..=1000).contains(&w.batch_size) {
            return bad("webhooks.batch_size must be 1..=1000".into());
        }
        if !(1..=120).contains(&w.timeout_secs) {
            return bad("webhooks.timeout_secs must be 1..=120".into());
        }
        if w.max_attempts < 1 {
            return bad("webhooks.max_attempts must be >= 1".into());
        }
        if w.retry_base_secs == 0 || w.retry_max_secs < w.retry_base_secs {
            return bad("webhooks.retry_base_secs must be > 0 and <= retry_max_secs".into());
        }

        if self.shutdown.grace_secs == 0 || self.shutdown.grace_secs > 3_600 {
            return bad("shutdown.grace_secs must be 1..=3600".into());
        }
        if self.shutdown.drain_delay_secs > 300 {
            return bad("shutdown.drain_delay_secs must be 0..=300".into());
        }
        if let Some(token) = &self.metrics.token
            && (token.len() < MIN_METRICS_TOKEN_LEN
                || !token.bytes().all(|b| (0x21..=0x7e).contains(&b)))
        {
            return bad(format!(
                "metrics.token must be at least {MIN_METRICS_TOKEN_LEN} printable characters \
                 without spaces"
            ));
        }
        let g = &self.registration;
        if g.recheck_secs < 60 || g.retry_secs < 10 || !(1..=100).contains(&g.per_poll) {
            return bad(
                "registration.recheck_secs must be >= 60, retry_secs >= 10, per_poll 1..=100"
                    .into(),
            );
        }
        if let Some(url) = &self.public_url {
            // Scheme and host (and port) only: msgproxy appends its own path.
            if !is_origin(url) {
                return bad(
                    "public_url must be http(s)://host[:port] without a path, query or trailing /"
                        .into(),
                );
            }
        }
        if let Some(key) = &self.secret_key
            && crate::secrets::SecretKey::from_hex(key).is_err()
        {
            return bad(
                "secret_key (or MSGPROXY_SECRET_KEY) must be 64 hexadecimal characters: \
                 generate one with `openssl rand -hex 32`"
                    .into(),
            );
        }
        if let Err(reason) = self.check_app() {
            return bad(reason);
        }
        if let Err(reason) = self.check_billing() {
            return bad(reason);
        }
        if let Err(reason) = self.check_console() {
            return bad(reason);
        }
        if self.trusted_proxy_hops > 16 {
            return bad("trusted_proxy_hops must be 0..=16".into());
        }
        if !(10..=3600).contains(&self.stats.interval_secs) {
            return bad("stats.interval_secs must be 10..=3600".into());
        }
        if !(1..=90).contains(&self.stats.recount_days) {
            return bad("stats.recount_days must be 1..=90".into());
        }
        if let Err(reason) = self.data.check() {
            return bad(reason);
        }
        if let Err(reason) = self.legal.check() {
            return bad(reason);
        }
        let meta = &self.meta_cloud;
        if !is_api_version(&meta.api_version) {
            return bad("meta_cloud.api_version must look like v25.0".into());
        }
        // Meta allows about 200 of these calls per hour and business account.
        if !(30..=3600).contains(&meta.poll_interval_secs) {
            return bad("meta_cloud.poll_interval_secs must be 30..=3600".into());
        }
        if meta.stale_after_secs <= meta.poll_interval_secs {
            return bad(
                "meta_cloud.stale_after_secs must be greater than meta_cloud.poll_interval_secs"
                    .into(),
            );
        }
        if !(10..=3600).contains(&meta.confirm_secs) {
            return bad("meta_cloud.confirm_secs must be 10..=3600".into());
        }
        if !(1..=10_000).contains(&meta.per_number_per_minute) {
            return bad("meta_cloud.per_number_per_minute must be 1..=10000".into());
        }

        let mut names = HashSet::new();
        for node in &self.nodes {
            if !names.insert(node.name.as_str()) {
                return bad(format!("node name {:?} is used twice", node.name));
            }
            if let Err(reason) = check_node(node, d.lease_secs) {
                return bad(reason);
            }
        }
        Ok(())
    }

    /// The `[app]` and `[email]` sections.
    fn check_app(&self) -> Result<(), String> {
        let a = &self.app;
        if !a.enabled {
            return Ok(());
        }
        match &a.url {
            None => return Err("app.url is required when app.enabled is true".into()),
            Some(url) if !is_origin(url) => {
                return Err(
                    "app.url must be http(s)://host[:port] without a path, query or trailing /"
                        .into(),
                );
            }
            Some(_) => {}
        }
        if a.name.trim().is_empty()
            || a.name.chars().count() > 64
            || a.name.chars().any(|c| c.is_control() || c == ':')
        {
            return Err("app.name must be 1 to 64 characters, without ':'".into());
        }
        if !is_slug(&a.workspace_plan) {
            return Err("app.workspace_plan must be the name of a plan".into());
        }
        if let Some(url) = &a.api_url
            && !is_origin(url)
        {
            return Err(
                "app.api_url must be http(s)://host[:port] without a path, query or trailing /"
                    .into(),
            );
        }
        if !(1..=10_000_000).contains(&a.export_max_rows) {
            return Err("app.export_max_rows must be 1..=10000000".into());
        }
        if !(1..=100).contains(&a.max_owned_workspaces) {
            return Err("app.max_owned_workspaces must be 1..=100".into());
        }
        if !(2..=100_000).contains(&a.attempts_per_minute) {
            return Err("app.attempts_per_minute must be 2..=100000".into());
        }
        if !(1..=365).contains(&a.session_days) {
            return Err("app.session_days must be 1..=365".into());
        }
        let e = &self.email;
        match &e.from {
            None => return Err("email.from is required when app.enabled is true".into()),
            Some(from) if from.parse::<lettre::message::Mailbox>().is_err() => {
                return Err(format!("email.from {from:?} is not an e-mail address"));
            }
            Some(_) => {}
        }
        match &e.smtp_url {
            Some(url) if !(url.starts_with("smtp://") || url.starts_with("smtps://")) => {
                return Err("email.smtp_url must be an smtp:// or smtps:// URL".into());
            }
            None if !e.log_only => {
                return Err(
                    "email.smtp_url (or MSGPROXY_SMTP_URL) is required when app.enabled is true; \
                     set email.log_only = true to only log e-mails during development"
                        .into(),
                );
            }
            _ => {}
        }
        Ok(())
    }

    /// The `[billing]` section.
    fn check_billing(&self) -> Result<(), String> {
        let b = &self.billing;
        if !b.enabled {
            return Ok(());
        }
        if !self.app.enabled || self.app.url.is_none() {
            return Err(
                "billing.enabled needs app.enabled and app.url: workspaces pay in the App, \
                        and the providers send people back there"
                    .into(),
            );
        }
        if let Some(url) = &b.callback_url
            && !is_origin(url)
        {
            return Err(
                "billing.callback_url must be http(s)://host[:port] without a path, query or \
                 trailing /"
                    .into(),
            );
        }
        if !(0..=365).contains(&b.trial_days) {
            return Err("billing.trial_days must be 0..=365".into());
        }
        if !(0..=90).contains(&b.grace_days) {
            return Err("billing.grace_days must be 0..=90".into());
        }
        if !(0..=30).contains(&b.reminder_days) {
            return Err("billing.reminder_days must be 0..=30".into());
        }
        if !(1..=3600).contains(&b.interval_secs) {
            return Err("billing.interval_secs must be 1..=3600".into());
        }
        if !(0.0..=100.0).contains(&b.vat_percent) {
            return Err("billing.vat_percent must be 0..=100".into());
        }
        if !matches!(b.currency.as_str(), "BDT" | "USD") {
            return Err("billing.currency must be BDT or USD".into());
        }
        if let Some(s) = &b.sslcommerz {
            if s.store_id.trim().is_empty() || s.store_password.trim().is_empty() {
                return Err("billing.sslcommerz needs store_id and store_password (or \
                            MSGPROXY_SSLCOMMERZ_STORE_PASSWORD)"
                    .into());
            }
            if let Some(url) = &s.base_url
                && !is_origin(url)
            {
                return Err("billing.sslcommerz.base_url must be http(s)://host[:port]".into());
            }
        }
        if let Some(s) = &b.stripe {
            let (want, other) = if s.live {
                ("sk_live_", "a live")
            } else {
                ("sk_test_", "a test")
            };
            let restricted = format!("rk_{}", &want[3..]);
            if !s.secret_key.starts_with(want) && !s.secret_key.starts_with(&restricted) {
                return Err(format!(
                    "billing.stripe.secret_key (or MSGPROXY_STRIPE_SECRET_KEY) must be {other} \
                     key ({want}…) with live = {}",
                    s.live
                ));
            }
            if !s.webhook_secret.starts_with("whsec_") {
                return Err(
                    "billing.stripe.webhook_secret (or MSGPROXY_STRIPE_WEBHOOK_SECRET) \
                            must be the endpoint's signing secret, whsec_…"
                        .into(),
                );
            }
            if !(1..=3600).contains(&s.tolerance_secs) {
                return Err("billing.stripe.tolerance_secs must be 1..=3600".into());
            }
            if let Some(url) = &s.api_base
                && !is_origin(url)
            {
                return Err("billing.stripe.api_base must be http(s)://host[:port]".into());
            }
        }
        Ok(())
    }

    /// The `[console]` section.
    fn check_console(&self) -> Result<(), String> {
        let c = &self.console;
        if !c.enabled {
            return Ok(());
        }
        if !self.app.enabled {
            return Err(
                "console.enabled needs app.enabled: operators log in with their App account".into(),
            );
        }
        if let Some(url) = &c.url
            && !is_origin(url)
        {
            return Err(
                "console.url must be http(s)://host[:port] without a path, query or trailing /"
                    .into(),
            );
        }
        if !(1..=720).contains(&c.session_hours) {
            return Err("console.session_hours must be 1..=720".into());
        }
        Ok(())
    }

    pub fn node(&self, name: &str) -> Option<&NodeConfig> {
        self.nodes.iter().find(|n| n.name == name)
    }
}

/// Checks one node's definition, from the configuration file or for the database.
pub fn check_node(node: &NodeConfig, lease_secs: u64) -> Result<(), String> {
    if !is_slug(&node.name) {
        return Err(format!(
            "node name {:?} must match [a-z0-9][a-z0-9-]{{0,62}}",
            node.name
        ));
    }
    let name = &node.name;
    let url = node.base_url.trim_end_matches('/');
    if !(url.starts_with("https://") || url.starts_with("http://")) || url.len() < 10 {
        return Err(format!("node {name:?}: base_url must be an http(s) URL"));
    }
    if node.api_key.trim().is_empty() {
        return Err(format!("node {name:?}: api_key is empty"));
    }
    if node.webhook_secret.len() < 16 {
        return Err(format!(
            "node {name:?}: webhook_secret must be at least 16 characters"
        ));
    }
    if node.timeout_secs == 0 || node.timeout_secs + 5 > lease_secs {
        return Err(format!(
            "node {name:?}: timeout_secs must be > 0 and at least 5 s below dispatcher.lease_secs"
        ));
    }
    match node.provider {
        Provider::OpenWa => {
            if url.ends_with("/api") {
                return Err(format!("node {name:?}: base_url must not end with /api"));
            }
            if node.max_sessions.is_some_and(|max| max < 1) {
                return Err(format!("node {name:?}: max_sessions must be at least 1"));
            }
            for (field, set) in [
                ("account_id", node.account_id.is_some()),
                ("verify_token", node.verify_token.is_some()),
                ("api_version", node.api_version.is_some()),
            ] {
                if set {
                    return Err(format!(
                        "node {name:?}: {field} belongs to provider \"meta-cloud\""
                    ));
                }
            }
        }
        Provider::MetaCloud => {
            let account = node.account_id.as_deref().unwrap_or_default();
            if account.is_empty()
                || account.len() > 32
                || !account.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(format!(
                    "node {name:?}: account_id must be the WhatsApp Business Account id (digits)"
                ));
            }
            let token = node.verify_token.as_deref().unwrap_or_default();
            if token.len() < 16 || !token.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
                return Err(format!(
                    "node {name:?}: verify_token must be at least 16 printable characters \
                     without spaces"
                ));
            }
            if node
                .api_version
                .as_deref()
                .is_some_and(|v| !is_api_version(v))
            {
                return Err(format!("node {name:?}: api_version must look like v25.0"));
            }
            // Phone numbers are added in Meta's Business Manager, not placed by msgproxy.
            if node.max_sessions.is_some() {
                return Err(format!(
                    "node {name:?}: max_sessions does not apply to provider \"meta-cloud\""
                ));
            }
        }
    }
    Ok(())
}

/// `[a-z0-9][a-z0-9-]{0,62}`: tenant, pool and node names.
/// `http(s)://host[:port]`: an origin, without a path, a query or a trailing `/`.
pub fn is_origin(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    rest.is_some_and(|r| {
        !r.is_empty()
            && r.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    })
}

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
    fn the_console_needs_the_app_and_a_valid_origin() {
        let with = |extra: &str| {
            let c = Config::parse(&format!("{MINIMAL}\n{extra}")).unwrap();
            c.validate().map(|()| c).map_err(|e| e.to_string())
        };
        let app = "[app]\nenabled = true\nurl = \"https://app.example.com\"\n\
                   [email]\nfrom = \"m <m@example.com>\"\nlog_only = true\n";
        let off = with(app).unwrap();
        assert!(!off.console.enabled);
        assert_eq!(off.console.session_hours, 12);
        let err = with("[console]\nenabled = true\n").unwrap_err();
        assert!(err.contains("app.enabled"), "{err}");
        let same = with(&format!("{app}[console]\nenabled = true\n")).unwrap();
        assert_eq!(
            same.console.origin(&same.app),
            Some("https://app.example.com"),
            "without its own url the Console is on the App's origin"
        );
        let own = with(&format!(
            "{app}[console]\nenabled = true\nurl = \"https://console.example.com\"\n"
        ))
        .unwrap();
        assert_eq!(
            own.console.origin(&own.app),
            Some("https://console.example.com")
        );
        let err = with(&format!(
            "{app}[console]\nenabled = true\nurl = \"https://console.example.com/x\"\n"
        ))
        .unwrap_err();
        assert!(err.contains("console.url"), "{err}");
        let err = with(&format!(
            "{app}[console]\nenabled = true\nsession_hours = 0\n"
        ))
        .unwrap_err();
        assert!(err.contains("console.session_hours"), "{err}");
    }

    #[test]
    fn the_dashboard_needs_its_url_and_a_way_to_send_email() {
        let with = |extra: &str| {
            let c = Config::parse(&format!("{MINIMAL}\n{extra}")).unwrap();
            c.validate().map_err(|e| e.to_string())
        };
        // Off by default: nothing is required.
        assert!(with("").is_ok());
        let err = with("[app]\nenabled = true\n").unwrap_err();
        assert!(err.contains("app.url"), "{err}");
        let err = with("[app]\nenabled = true\nurl = \"https://app.example.com/\"\n").unwrap_err();
        assert!(err.contains("app.url must be"), "{err}");
        let app = "[app]\nenabled = true\nurl = \"https://app.example.com\"\n";
        let err = with(app).unwrap_err();
        assert!(err.contains("email.from"), "{err}");
        let err = with(&format!("{app}[email]\nfrom = \"not an address\"\n")).unwrap_err();
        assert!(err.contains("email.from"), "{err}");
        let from = "[email]\nfrom = \"msgproxy <no-reply@example.com>\"\n";
        let err = with(&format!("{app}{from}")).unwrap_err();
        assert!(err.contains("smtp_url"), "{err}");
        assert!(with(&format!("{app}{from}log_only = true\n")).is_ok());
        assert!(
            with(&format!(
                "{app}{from}smtp_url = \"smtps://u:p@smtp.example.com\"\n"
            ))
            .is_ok()
        );
        let err = with(&format!(
            "{app}{from}smtp_url = \"https://smtp.example.com\"\n"
        ))
        .unwrap_err();
        assert!(err.contains("smtp://"), "{err}");
        let err = with(&format!("{app}session_days = 0\n{from}log_only = true\n")).unwrap_err();
        assert!(err.contains("session_days"), "{err}");
        let err = with(&format!(
            "{app}name = \"Acme: SMS\"\n{from}log_only = true\n"
        ))
        .unwrap_err();
        assert!(err.contains("app.name"), "{err}");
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
            (
                "breaker threshold",
                format!("{MINIMAL}\n[circuit_breaker]\nfailure_threshold = 0\n"),
            ),
            (
                "breaker open",
                format!("{MINIMAL}\n[circuit_breaker]\nopen_secs = 60\nopen_max_secs = 30\n"),
            ),
            (
                "dedupe window",
                format!("{MINIMAL}\n[limits]\ndedupe_window_secs = 86401\n"),
            ),
            (
                "webhook timeout",
                format!("{MINIMAL}\n[webhooks]\ntimeout_secs = 0\n"),
            ),
            (
                "webhook retry",
                format!("{MINIMAL}\n[webhooks]\nretry_base_secs = 10\nretry_max_secs = 5\n"),
            ),
            ("grace", format!("{MINIMAL}\n[shutdown]\ngrace_secs = 0\n")),
            (
                "public url with a path",
                format!("public_url = \"https://mp.example.com/base\"\n{MINIMAL}"),
            ),
            (
                "public url with a trailing slash",
                format!("public_url = \"https://mp.example.com/\"\n{MINIMAL}"),
            ),
            (
                "public url without a scheme",
                format!("public_url = \"mp.example.com\"\n{MINIMAL}"),
            ),
            (
                "public url with credentials",
                format!("public_url = \"https://u:p@mp.example.com\"\n{MINIMAL}"),
            ),
            (
                "registration recheck",
                format!("{MINIMAL}\n[registration]\nrecheck_secs = 5\n"),
            ),
            ("secret key", format!("secret_key = \"not-hex\"\n{MINIMAL}")),
            (
                "node capacity",
                format!("{MINIMAL}        max_sessions = 0\n"),
            ),
            (
                "metrics token",
                format!("{MINIMAL}\n[metrics]\ntoken = \"short\"\n"),
            ),
            (
                "metrics token with a space",
                format!("{MINIMAL}\n[metrics]\ntoken = \"0123456789 abcdefgh\"\n"),
            ),
            (
                "recovery attempts",
                format!("{MINIMAL}\n[recovery]\nmax_attempts = 0\n"),
            ),
        ];
        for (what, text) in cases {
            let c = Config::parse(&text).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert!(c.validate().is_err(), "{what} should be rejected");
        }
    }

    #[test]
    fn recovery_mode_parses_and_rejects_unknown_values() {
        for (text, want) in [
            ("never", RestartSessions::Never),
            ("after_node_outage", RestartSessions::AfterNodeOutage),
            ("always", RestartSessions::Always),
        ] {
            let c = Config::parse(&format!(
                "{MINIMAL}\n[recovery]\nrestart_sessions = \"{text}\"\n"
            ))
            .unwrap();
            assert_eq!(c.recovery.restart_sessions, want);
        }
        assert!(
            Config::parse(&format!(
                "{MINIMAL}\n[recovery]\nrestart_sessions = \"sometimes\"\n"
            ))
            .is_err()
        );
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
        let with_token = Config::parse(&format!(
            "{MINIMAL}\n[metrics]\ntoken = \"scrape-token-0123456789\"\n"
        ))
        .unwrap();
        with_token.validate().unwrap();
        assert!(!format!("{with_token:?}").contains("scrape-token"));
        assert!(shown.contains("<redacted>"));
    }

    #[test]
    fn the_cloud_api_part_of_the_example_is_valid_once_it_is_filled_in() {
        // The example shows a `meta-cloud` node and its settings as comments. Taken out of
        // their comments, with the placeholders filled in, they are a valid configuration
        // that says what the defaults are.
        let example = include_str!("../config.example.toml");
        let (before, after) = example
            .split_once("# A WhatsApp Business Account")
            .expect("the example has a Cloud API part");
        let setting = |line: &str| {
            let text = line.strip_prefix("# ")?;
            let is_setting = text.starts_with('[')
                || text.split_once(" = ").is_some_and(|(key, _)| {
                    key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                });
            is_setting.then(|| text.replace('…', "0123456789abcdef"))
        };
        let filled: Vec<String> = after.lines().filter_map(setting).collect();
        assert!(filled.len() >= 12, "{filled:?}");
        let config = Config::parse(&format!("{before}\n{}\n", filled.join("\n"))).unwrap();
        config.validate().unwrap();
        let meta = config
            .nodes
            .iter()
            .find(|n| n.provider == Provider::MetaCloud)
            .expect("a meta-cloud node");
        assert_eq!(meta.name, "meta-1");
        assert_eq!(meta.base_url, META_BASE_URL);
        assert_eq!(
            format!("{:?}", config.meta_cloud),
            format!("{:?}", MetaCloudConfig::default()),
            "the example documents the defaults"
        );
        assert_eq!(meta.api_version.as_deref(), Some(DEFAULT_META_API_VERSION));
    }

    #[test]
    fn the_minimal_config_is_enough_to_start() {
        // With the database from the environment, as in compose.prod.yaml.
        let mut c = Config::parse(include_str!("../config.minimal.toml")).unwrap();
        assert!(
            c.database_url.is_none(),
            "it comes from MSGPROXY_DATABASE_URL"
        );
        assert!(
            c.validate().is_err(),
            "and without one there is nothing to start on"
        );
        c.database_url = Some("postgres://msgproxy:secret@postgres:5432/msgproxy".into());
        c.validate().unwrap();
        assert_eq!(c.nodes.len(), 1);
        assert_eq!(c.nodes[0].provider, Provider::OpenWa);
        // Everything it does not say is the default.
        let d = Config::parse("database_url = \"postgres://x\"").unwrap();
        assert_eq!(c.listen, d.listen);
        assert_eq!(format!("{:?}", c.health), format!("{:?}", d.health));
        assert_eq!(format!("{:?}", c.dispatcher), format!("{:?}", d.dispatcher));
        // The database line it shows for running without Docker is a valid one.
        let shown = include_str!("../config.minimal.toml")
            .lines()
            .find_map(|line| line.strip_prefix("# database_url = "))
            .expect("the file shows how to name the database");
        let with_database = Config::parse(&format!(
            "database_url = {shown}\n{}",
            include_str!("../config.minimal.toml")
        ))
        .unwrap();
        with_database.validate().unwrap();
    }

    /// `[app]` and `[email]` as billing needs them, then `extra`.
    fn with_billing(extra: &str) -> Result<Config, String> {
        let c = Config::parse(&format!(
            "{MINIMAL}\n[app]\nenabled = true\nurl = \"https://app.example.com\"\n\
             [email]\nfrom = \"x <x@example.com>\"\nlog_only = true\n{extra}"
        ))
        .map_err(|e| e.to_string())?;
        c.validate().map_err(|e| e.to_string())?;
        Ok(c)
    }

    #[test]
    fn the_billing_part_of_the_example_is_valid_once_it_is_filled_in() {
        let example = include_str!("../config.example.toml");
        let start = example
            .find("# [billing]")
            .expect("the example has billing");
        let end = start + example[start..].find("\n\n").unwrap();
        let filled: Vec<String> = example[start..end]
            .lines()
            .filter_map(|l| l.strip_prefix("# "))
            .filter(|l| l.starts_with('[') || l.contains(" = "))
            .map(|l| l.replace('…', "0123456789abcdef"))
            .collect();
        let c = with_billing(&filled.join("\n")).unwrap();
        assert!(c.billing.enabled);
        let d = BillingConfig::default();
        assert_eq!(
            (
                c.billing.trial_days,
                c.billing.grace_days,
                c.billing.reminder_days
            ),
            (d.trial_days, d.grace_days, d.reminder_days),
            "the example documents the defaults"
        );
        assert_eq!(c.billing.interval_secs, d.interval_secs);
        assert_eq!(c.billing.currency, d.currency);
        let ssl = c.billing.sslcommerz.as_ref().unwrap();
        assert_eq!(ssl.base(), "https://sandbox.sslcommerz.com");
        let stripe = c.billing.stripe.as_ref().unwrap();
        assert_eq!(stripe.base(), "https://api.stripe.com");
        assert_eq!(
            stripe.tolerance_secs,
            StripeConfig::default().tolerance_secs
        );
        let shown = format!("{c:?}");
        assert!(
            !shown.contains("0123456789abcdef"),
            "no secret is shown: {shown}"
        );
    }

    #[test]
    fn billing_is_checked() {
        let stripe = |key: &str, secret: &str, live: bool| {
            format!(
                "[billing]\nenabled = true\n[billing.stripe]\nsecret_key = \"{key}\"\n\
                 webhook_secret = \"{secret}\"\nlive = {live}\n"
            )
        };
        with_billing("[billing]\nenabled = true\n").unwrap();
        with_billing(&stripe("sk_test_1", "whsec_1", false)).unwrap();
        with_billing(&stripe("rk_live_1", "whsec_1", true)).unwrap();
        for bad in [
            stripe("sk_live_1", "whsec_1", false),
            stripe("sk_test_1", "whsec_1", true),
            stripe("sk_test_1", "secret", false),
            "[billing]\nenabled = true\ntrial_days = 400\n".to_owned(),
            "[billing]\nenabled = true\ngrace_days = -1\n".to_owned(),
            "[billing]\nenabled = true\ncurrency = \"EUR\"\n".to_owned(),
            "[billing]\nenabled = true\nvat_percent = 101\n".to_owned(),
            "[billing]\nenabled = true\ncallback_url = \"https://a.example.com/x\"\n".to_owned(),
            "[billing]\nenabled = true\n[billing.sslcommerz]\nstore_id = \"s\"\n".to_owned(),
        ] {
            assert!(with_billing(&bad).is_err(), "{bad}");
        }
        // Billing needs the App.
        let c = Config::parse(&format!("{MINIMAL}\n[billing]\nenabled = true\n")).unwrap();
        assert!(c.validate().is_err());
        // Secrets come from the environment too.
        let mut c = with_billing(&stripe("sk_test_1", "whsec_1", false)).unwrap();
        c.billing.sslcommerz = Some(SslcommerzConfig::default());
        c.billing.apply_env(|name| match name {
            "MSGPROXY_STRIPE_SECRET_KEY" => Some("sk_test_env".into()),
            "MSGPROXY_STRIPE_WEBHOOK_SECRET" => Some(String::new()),
            "MSGPROXY_SSLCOMMERZ_STORE_PASSWORD" => Some("pw-env".into()),
            _ => None,
        });
        let s = c.billing.stripe.as_ref().unwrap();
        assert_eq!(s.secret_key, "sk_test_env");
        assert_eq!(s.webhook_secret, "whsec_1", "an empty variable is no value");
        assert_eq!(
            c.billing.sslcommerz.as_ref().unwrap().store_password,
            "pw-env"
        );
        assert_eq!(
            BillingConfig {
                vat_percent: 15.0,
                ..BillingConfig::default()
            }
            .vat_rate_bp(),
            1500
        );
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
        assert_eq!(
            format!("{:?}", c.circuit_breaker),
            format!("{:?}", d.circuit_breaker)
        );
        assert_eq!(format!("{:?}", c.recovery), format!("{:?}", d.recovery));
        assert_eq!(format!("{:?}", c.webhooks), format!("{:?}", d.webhooks));
        assert_eq!(format!("{:?}", c.audit), format!("{:?}", d.audit));
        assert_eq!(format!("{:?}", c.data), format!("{:?}", d.data));
        assert_eq!(format!("{:?}", c.shutdown), format!("{:?}", d.shutdown));
        assert_eq!(c.trusted_proxy_hops, d.trusted_proxy_hops);
        assert!(c.metrics.token.is_none(), "metrics are off in the example");
        assert!(c.public_url.is_none(), "so is webhook registration");
        assert!(c.secret_key.is_none());
        let keyed =
            Config::parse(&format!("secret_key = \"{}\"\n{MINIMAL}", "ab".repeat(32))).unwrap();
        keyed.validate().unwrap();
        assert!(
            !format!("{keyed:?}").contains("abab"),
            "the key is not shown"
        );
        assert_eq!(
            format!("{:?}", c.registration),
            format!("{:?}", d.registration)
        );
        for url in [
            "https://mp.example.com",
            "http://10.0.0.5:8080",
            "https://[fd00::1]:8443",
        ] {
            let ok = Config::parse(&format!("public_url = \"{url}\"\n{MINIMAL}")).unwrap();
            ok.validate().unwrap_or_else(|e| panic!("{url}: {e}"));
        }
        assert_eq!(c.nodes[0].timeout_secs, default_node_timeout());
    }

    #[test]
    fn the_legal_section_is_optional_but_checked() {
        let with = |extra: &str| {
            let c = Config::parse(&format!("{MINIMAL}\n{extra}")).unwrap();
            c.validate().map(|()| c).map_err(|e| e.to_string())
        };
        let none = with("").unwrap();
        assert!(none.legal.contact_email.is_none());
        let set = with(
            "[legal]\noperator = \"Rtl Ltd\"\ncontact_email = \"privacy@rtl.example\"\n\
             jurisdiction = \"Bangladesh\"\n",
        )
        .unwrap();
        assert_eq!(set.legal.jurisdiction.as_deref(), Some("Bangladesh"));
        let err = with("[legal]\ncontact_email = \"not an address\"\n").unwrap_err();
        assert!(err.contains("legal.contact_email"), "{err}");
        let err = with("[legal]\noperator = \"  \"\n").unwrap_err();
        assert!(err.contains("legal.operator must not be empty"), "{err}");
        assert!(
            Config::parse(&format!("{MINIMAL}\n[legal]\ncompany = \"x\"\n")).is_err(),
            "unknown keys"
        );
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

    const META_NODE: &str = r#"
        database_url = "postgres://x"
        [[nodes]]
        name = "meta-1"
        provider = "meta-cloud"
        account_id = "102290129340398"
        api_key = "EAAG-token"
        webhook_secret = "0123456789abcdef0123456789abcdef"
        verify_token = "a-verify-token-0123"
    "#;

    #[test]
    fn a_cloud_api_node_needs_its_account_and_tokens_and_defaults_to_metas_address() {
        let config = Config::parse(META_NODE).unwrap();
        config.validate().unwrap();
        let node = &config.nodes[0];
        assert_eq!(node.provider, Provider::MetaCloud);
        assert_eq!(node.base_url, "https://graph.facebook.com");
        assert_eq!(config.meta_cloud.api_version, DEFAULT_META_API_VERSION);
        assert!(is_api_version(DEFAULT_META_API_VERSION));
        // Secrets stay out of anything that prints the configuration.
        let shown = format!("{config:?}");
        assert!(
            !shown.contains("EAAG-token") && !shown.contains("a-verify-token"),
            "{shown}"
        );

        let refused = |change: &dyn Fn(&str) -> String, complaint: &str| {
            let config = Config::parse(&change(META_NODE)).unwrap();
            let error = config.validate().unwrap_err().to_string();
            assert!(error.contains(complaint), "{error}");
        };
        refused(
            &|t| t.replace("account_id = \"102290129340398\"", ""),
            "account_id",
        );
        refused(
            &|t| t.replace("102290129340398", "not-digits"),
            "account_id",
        );
        refused(
            &|t| t.replace("verify_token = \"a-verify-token-0123\"", ""),
            "verify_token",
        );
        refused(
            &|t| t.replace("a-verify-token-0123", "short"),
            "verify_token",
        );
        refused(&|t| format!("{t}\napi_version = \"25\""), "api_version");
        refused(&|t| format!("{t}\nmax_sessions = 5"), "max_sessions");
        refused(&|t| format!("{t}\nbase_url = \"ftp://x\""), "base_url");
        // What belongs to the Cloud API is a mistake on a gateway, and a gateway still needs
        // its address.
        refused(
            &|t| {
                t.replace(
                    "provider = \"meta-cloud\"",
                    "base_url = \"http://10.0.0.1:2785\"",
                )
            },
            "account_id",
        );
        refused(&|t| t.replace("provider = \"meta-cloud\"", ""), "base_url");
        let unknown = Config::parse(&META_NODE.replace("meta-cloud", "telegram"));
        assert!(
            unknown.is_err(),
            "an unknown provider is refused when the file is read"
        );
    }

    #[test]
    fn cloud_api_settings_are_checked() {
        let with = |section: &str| {
            let config = Config::parse(&format!("{META_NODE}\n[meta_cloud]\n{section}\n")).unwrap();
            config.validate().map_err(|e| e.to_string())
        };
        assert!(
            with("api_version = \"v27.0\"\npoll_interval_secs = 30\nstale_after_secs = 31").is_ok()
        );
        for (section, complaint) in [
            ("api_version = \"27\"", "api_version"),
            // Meta allows about 200 of these calls an hour for each account.
            ("poll_interval_secs = 10", "poll_interval_secs"),
            ("stale_after_secs = 60", "stale_after_secs"),
            ("confirm_secs = 5", "confirm_secs"),
            ("per_number_per_minute = 0", "per_number_per_minute"),
        ] {
            let error = with(section).unwrap_err();
            assert!(error.contains(complaint), "{section}: {error}");
        }
        assert!(Config::parse(&format!("{META_NODE}\n[meta_cloud]\nunknown = 1\n")).is_err());
        for (text, valid) in [
            ("v25.0", true),
            ("v2.12", true),
            ("25.0", false),
            ("v25", false),
            ("v25.", false),
            ("v.0", false),
            ("v25.0/../x", false),
        ] {
            assert_eq!(is_api_version(text), valid, "{text}");
        }
        assert_eq!(Provider::parse("openwa"), Some(Provider::OpenWa));
        assert_eq!(Provider::parse("meta-cloud"), Some(Provider::MetaCloud));
        assert_eq!(Provider::parse("Meta-Cloud"), None);
        assert!(Provider::MetaCloud.sends_templates() && !Provider::OpenWa.sends_templates());
        assert!(
            Provider::OpenWa.retry_is_idempotent() && !Provider::MetaCloud.retry_is_idempotent()
        );
    }
}
