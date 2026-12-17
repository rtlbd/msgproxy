//! Prometheus metrics: `GET /metrics` in the text exposition format (version 0.0.4).
//!
//! Two kinds of numbers, on purpose:
//!
//! - **Counters and histograms** count what *this process* did (sends, refusals, deliveries).
//!   They start at zero with the process, as Prometheus expects; sum them over instances.
//! - **Gauges** describe the shared state (queue depth, session health, node circuits). They are
//!   read from the database at scrape time, so every instance reports the same value: use
//!   `max` (or one instance), not `sum`, across instances.
//!
//! Labels are bounded: nodes, pools of outcomes and statuses, never tenants or recipients, so
//! the number of series does not grow with the number of customers.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Mutex;

use time::OffsetDateTime;

use crate::breaker::Circuit;
use crate::dispatcher::assess_session;
use crate::state::AppState;
use crate::store;

/// `Content-Type` of the exposition format.
pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Every counter this process keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Counter {
    MessagesAccepted,
    ApiRefusals,
    SendAttempts,
    MessagesEnded,
    Receipts,
    InboundMessages,
    WebhookDeliveries,
    NodePolls,
    CircuitOpens,
    SessionRecovery,
    HookRegistrations,
}

impl Counter {
    const ALL: [Counter; 11] = [
        Counter::MessagesAccepted,
        Counter::ApiRefusals,
        Counter::SendAttempts,
        Counter::MessagesEnded,
        Counter::Receipts,
        Counter::InboundMessages,
        Counter::WebhookDeliveries,
        Counter::NodePolls,
        Counter::CircuitOpens,
        Counter::SessionRecovery,
        Counter::HookRegistrations,
    ];

    fn name(self) -> &'static str {
        match self {
            Counter::MessagesAccepted => "msgproxy_messages_accepted_total",
            Counter::ApiRefusals => "msgproxy_api_refusals_total",
            Counter::SendAttempts => "msgproxy_send_attempts_total",
            Counter::MessagesEnded => "msgproxy_messages_ended_total",
            Counter::Receipts => "msgproxy_receipts_total",
            Counter::InboundMessages => "msgproxy_inbound_messages_total",
            Counter::WebhookDeliveries => "msgproxy_webhook_deliveries_total",
            Counter::NodePolls => "msgproxy_node_polls_total",
            Counter::CircuitOpens => "msgproxy_node_circuit_opens_total",
            Counter::SessionRecovery => "msgproxy_session_recovery_total",
            Counter::HookRegistrations => "msgproxy_hook_registrations_total",
        }
    }

    fn help(self) -> &'static str {
        match self {
            Counter::MessagesAccepted => "Messages accepted by POST /v1/messages (202).",
            Counter::ApiRefusals => {
                "Requests refused, by reason: rate_limited, quota_exceeded, queue_full (429), \
                 suspended (402)."
            }
            Counter::SendAttempts => {
                "Calls to a node's send endpoint, by node and classified outcome: sent, \
                 not_sent, rejected, ambiguous, unknown."
            }
            Counter::MessagesEnded => {
                "Messages that left the queue for good, by status: sent, failed, unknown."
            }
            Counter::Receipts => {
                "Delivery receipts applied to a message, by status: delivered, read, failed."
            }
            Counter::InboundMessages => {
                "Messages received on a session, by result: forwarded, ignored."
            }
            Counter::WebhookDeliveries => {
                "Requests to tenant webhook endpoints, by result: delivered, failed, refused."
            }
            Counter::NodePolls => "Polls of a node's session list, by node and result.",
            Counter::CircuitOpens => "Times a node's circuit opened, by node.",
            Counter::SessionRecovery => {
                "Session recovery steps, by node and step: begun, start_ok, start_failed, \
                 recovered, abandoned."
            }
            Counter::HookRegistrations => {
                "Registrations of msgproxy's webhook on node sessions, by node and result."
            }
        }
    }
}

/// Upper bounds of the send-duration buckets, in seconds.
const SEND_BUCKETS: [f64; 9] = [0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 20.0, 30.0];
const SEND_DURATION: &str = "msgproxy_send_duration_seconds";

type Labels = Vec<(&'static str, String)>;

#[derive(Debug, Default, Clone)]
struct Histogram {
    /// Observations per bucket (not cumulative), then those above the last bound.
    buckets: [u64; SEND_BUCKETS.len() + 1],
    sum: f64,
    count: u64,
}

#[derive(Debug, Default)]
struct Inner {
    counters: BTreeMap<(Counter, Labels), u64>,
    send_durations: BTreeMap<Labels, Histogram>,
}

/// The process's counters. Cheap to update: one short lock per event.
#[derive(Debug, Default)]
pub struct Metrics {
    inner: Mutex<Inner>,
}

fn owned(labels: &[(&'static str, &str)]) -> Labels {
    labels.iter().map(|(k, v)| (*k, (*v).to_owned())).collect()
}

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A poisoned lock only means another thread panicked mid-update; counts are still usable.
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn inc(&self, counter: Counter, labels: &[(&'static str, &str)]) {
        self.add(counter, labels, 1);
    }

    pub fn add(&self, counter: Counter, labels: &[(&'static str, &str)], n: u64) {
        let mut inner = self.lock();
        let value = inner.counters.entry((counter, owned(labels))).or_insert(0);
        *value = value.saturating_add(n);
    }

    /// Records how long a call to a node's send endpoint took.
    pub fn observe_send(&self, node: &str, seconds: f64) {
        if !seconds.is_finite() || seconds < 0.0 {
            return;
        }
        let mut inner = self.lock();
        let h = inner
            .send_durations
            .entry(owned(&[("node", node)]))
            .or_default();
        let bucket = SEND_BUCKETS
            .iter()
            .position(|bound| seconds <= *bound)
            .unwrap_or(SEND_BUCKETS.len());
        h.buckets[bucket] += 1;
        h.sum += seconds;
        h.count += 1;
    }

    /// The value of one counter series (tests, and nothing else).
    pub fn get(&self, counter: Counter, labels: &[(&'static str, &str)]) -> u64 {
        self.lock()
            .counters
            .get(&(counter, owned(labels)))
            .copied()
            .unwrap_or(0)
    }

    /// Writes every counter and histogram, each family under its `# HELP` and `# TYPE`.
    pub fn render(&self, out: &mut String) {
        let inner = self.lock();
        for counter in Counter::ALL {
            header(out, counter.name(), "counter", counter.help());
            let mut any = false;
            for ((c, labels), value) in &inner.counters {
                if *c == counter {
                    sample(out, counter.name(), labels, &value.to_string());
                    any = true;
                }
            }
            // A counter without labels exists from the start; say so with a zero.
            if !any && counter == Counter::MessagesAccepted {
                sample(out, counter.name(), &[], "0");
            }
        }
        header(
            out,
            SEND_DURATION,
            "histogram",
            "Duration of calls to a node's send endpoint, by node.",
        );
        for (labels, h) in &inner.send_durations {
            let mut cumulative = 0;
            for (i, bound) in SEND_BUCKETS.iter().enumerate() {
                cumulative += h.buckets[i];
                let mut with_le = labels.clone();
                with_le.push(("le", bound.to_string()));
                sample(
                    out,
                    &format!("{SEND_DURATION}_bucket"),
                    &with_le,
                    &cumulative.to_string(),
                );
            }
            let mut with_le = labels.clone();
            with_le.push(("le", "+Inf".to_owned()));
            sample(
                out,
                &format!("{SEND_DURATION}_bucket"),
                &with_le,
                &h.count.to_string(),
            );
            sample(out, &format!("{SEND_DURATION}_sum"), labels, &number(h.sum));
            sample(
                out,
                &format!("{SEND_DURATION}_count"),
                labels,
                &h.count.to_string(),
            );
        }
    }
}

/// A float as Prometheus reads it.
fn number(v: f64) -> String {
    if v.is_nan() {
        "NaN".to_owned()
    } else if v == f64::INFINITY {
        "+Inf".to_owned()
    } else if v == f64::NEG_INFINITY {
        "-Inf".to_owned()
    } else {
        v.to_string()
    }
}

fn header(out: &mut String, name: &str, kind: &str, help: &str) {
    // In HELP text only the backslash and the line feed are escaped.
    let help = help.replace('\\', "\\\\").replace('\n', "\\n");
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {kind}");
}

/// A label value with the backslash, the double quote and the line feed escaped.
fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn sample(out: &mut String, name: &str, labels: &[(&'static str, String)], value: &str) {
    out.push_str(name);
    if !labels.is_empty() {
        out.push('{');
        for (i, (key, v)) in labels.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{key}=\"{}\"", escape(v));
        }
        out.push('}');
    }
    out.push(' ');
    out.push_str(value);
    out.push('\n');
}

fn gauge(out: &mut String, name: &str, labels: &[(&'static str, &str)], value: impl ToString) {
    sample(out, name, &owned(labels), &value.to_string());
}

/// The whole exposition: this process's counters, then gauges read from the database now.
/// When the database cannot be read, `msgproxy_database_up` is 0 and the gauges are left out
/// (a scrape that fails would hide the counters too).
pub async fn gather(state: &AppState) -> String {
    let mut out = String::with_capacity(8 * 1024);

    header(
        &mut out,
        "msgproxy_build_info",
        "gauge",
        "Always 1; the version is in the label.",
    );
    gauge(
        &mut out,
        "msgproxy_build_info",
        &[("version", env!("CARGO_PKG_VERSION"))],
        1,
    );
    header(
        &mut out,
        "msgproxy_draining",
        "gauge",
        "1 while this instance is shutting down.",
    );
    gauge(
        &mut out,
        "msgproxy_draining",
        &[],
        u8::from(state.is_draining()),
    );
    state.metrics.render(&mut out);

    let mut shared = String::new();
    let up = match shared_gauges(state, &mut shared).await {
        Ok(()) => {
            out.push_str(&shared);
            1
        }
        Err(e) => {
            tracing::warn!(error = %e, "reading metrics from the database failed");
            0
        }
    };
    header(
        &mut out,
        "msgproxy_database_up",
        "gauge",
        "1 when the gauges below this instance's counters could be read from PostgreSQL.",
    );
    gauge(&mut out, "msgproxy_database_up", &[], up);
    out
}

async fn shared_gauges(state: &AppState, out: &mut String) -> sqlx::Result<()> {
    let now = OffsetDateTime::now_utc();

    // ---- queue --------------------------------------------------------------------------------
    let queue = store::queue_stats(&state.db, now).await?;
    header(
        out,
        "msgproxy_queue_messages",
        "gauge",
        "Messages waiting, by status: queued (for a session or a retry), sending (held by a \
         worker).",
    );
    gauge(
        out,
        "msgproxy_queue_messages",
        &[("status", "queued")],
        queue.queued,
    );
    gauge(
        out,
        "msgproxy_queue_messages",
        &[("status", "sending")],
        queue.sending,
    );
    header(
        out,
        "msgproxy_queue_due_messages",
        "gauge",
        "Queued messages whose next attempt is due now: what the dispatcher has not got to.",
    );
    gauge(out, "msgproxy_queue_due_messages", &[], queue.due);
    header(
        out,
        "msgproxy_queue_oldest_due_seconds",
        "gauge",
        "How long the longest-waiting due message has been due; 0 when none is.",
    );
    gauge(
        out,
        "msgproxy_queue_oldest_due_seconds",
        &[],
        number(queue.oldest_due_secs.max(0.0)),
    );

    // ---- sessions -----------------------------------------------------------------------------
    // Counted per node and status, with the same eligibility rules routing uses.
    let mut by_status: BTreeMap<(String, String), u64> = BTreeMap::new();
    let mut eligible: BTreeMap<String, u64> = BTreeMap::new();
    let mut recovering: BTreeMap<String, u64> = BTreeMap::new();
    let nodes = state.nodes.snapshot();
    for name in nodes.keys() {
        eligible.insert(name.clone(), 0);
        recovering.insert(name.clone(), 0);
    }
    // Only sessions a tenant uses: an unassigned session is never sent through.
    for row in store::assigned_sessions(&state.db, now).await? {
        *by_status
            .entry((row.node.clone(), row.status.clone()))
            .or_insert(0) += 1;
        if assess_session(state, &row, now).eligible {
            *eligible.entry(row.node.clone()).or_insert(0) += 1;
        }
        if row.recovery_started_at.is_some() {
            *recovering.entry(row.node.clone()).or_insert(0) += 1;
        }
    }
    header(
        out,
        "msgproxy_sessions",
        "gauge",
        "Sessions assigned to a tenant, by node and status as the node reports it.",
    );
    for ((node, status), n) in &by_status {
        gauge(
            out,
            "msgproxy_sessions",
            &[("node", node), ("status", status)],
            n,
        );
    }
    header(
        out,
        "msgproxy_sessions_eligible",
        "gauge",
        "Assigned sessions a message could be sent through right now, by node.",
    );
    for (node, n) in &eligible {
        gauge(out, "msgproxy_sessions_eligible", &[("node", node)], n);
    }
    header(
        out,
        "msgproxy_sessions_recovering",
        "gauge",
        "Sessions msgproxy is starting again after a node outage, by node.",
    );
    for (node, n) in &recovering {
        gauge(out, "msgproxy_sessions_recovering", &[("node", node)], n);
    }

    // ---- nodes --------------------------------------------------------------------------------
    let rows = store::all_nodes(&state.db).await?;
    let mut names: Vec<&String> = nodes.keys().collect();
    names.sort();
    header(
        out,
        "msgproxy_node_circuit_open",
        "gauge",
        "1 while a node's circuit is open or being probed (nothing is sent to it), else 0.",
    );
    for name in &names {
        let open = rows
            .iter()
            .find(|r| &&r.name == name)
            .is_some_and(|r| Circuit::of(r, now) != Circuit::Closed);
        gauge(
            out,
            "msgproxy_node_circuit_open",
            &[("node", name)],
            u8::from(open),
        );
    }
    header(
        out,
        "msgproxy_node_consecutive_failures",
        "gauge",
        "Failures in a row of a node (failed polls, refused connections).",
    );
    for name in &names {
        let failures = rows
            .iter()
            .find(|r| &&r.name == name)
            .map_or(0, |r| r.consecutive_failures);
        gauge(
            out,
            "msgproxy_node_consecutive_failures",
            &[("node", name)],
            failures,
        );
    }

    let counts = store::node_session_counts(&state.db).await?;
    header(
        out,
        "msgproxy_node_enabled",
        "gauge",
        "0 while a node is disabled (draining): nothing is sent through it or placed on it.",
    );
    for name in &names {
        let enabled = nodes.get(*name).is_some_and(|n| n.enabled);
        gauge(
            out,
            "msgproxy_node_enabled",
            &[("node", name)],
            u8::from(enabled),
        );
    }
    header(
        out,
        "msgproxy_node_sessions",
        "gauge",
        "Sessions that exist on a node, whoever uses them: what placement balances.",
    );
    for name in &names {
        let sessions = counts
            .iter()
            .find(|(node, ..)| &node == name)
            .map_or(0, |(_, all, _)| *all);
        gauge(out, "msgproxy_node_sessions", &[("node", name)], sessions);
    }
    header(
        out,
        "msgproxy_node_max_sessions",
        "gauge",
        "Sessions a node should hold at most, for the nodes that have a limit.",
    );
    for name in &names {
        if let Some(max) = nodes.get(*name).and_then(|n| n.max_sessions) {
            gauge(out, "msgproxy_node_max_sessions", &[("node", name)], max);
        }
    }

    // ---- tenant webhooks ----------------------------------------------------------------------
    let events = store::event_stats(&state.db, now).await?;
    header(
        out,
        "msgproxy_tenant_events",
        "gauge",
        "Events for tenant webhooks not yet delivered, by status: pending, delivering.",
    );
    gauge(
        out,
        "msgproxy_tenant_events",
        &[("status", "pending")],
        events.pending,
    );
    gauge(
        out,
        "msgproxy_tenant_events",
        &[("status", "delivering")],
        events.delivering,
    );
    header(
        out,
        "msgproxy_webhook_endpoints_paused",
        "gauge",
        "Tenant webhook endpoints left alone for now because their deliveries fail.",
    );
    gauge(
        out,
        "msgproxy_webhook_endpoints_paused",
        &[],
        events.endpoints_paused,
    );

    // ---- backups ------------------------------------------------------------------------------
    let backups = crate::backups::status(&state.db, now).await?;
    header(
        out,
        "msgproxy_backup_failing",
        "gauge",
        "1 when a restore would lose data or fail: WAL archiving fails, the newest backup is \
         older than 26 hours, or the last backup or test restore failed (Console, Backups).",
    );
    gauge(
        out,
        "msgproxy_backup_failing",
        &[],
        u8::from(backups.state == crate::backups::State::Failing),
    );
    header(
        out,
        "msgproxy_backup_last_success_timestamp_seconds",
        "gauge",
        "When the newest backup (kind=backup) and test restore (kind=verify) that succeeded \
         finished, in Unix seconds.",
    );
    for (kind, run) in [
        ("backup", &backups.last_backup),
        ("verify", &backups.last_verify),
    ] {
        if let Some(run) = run {
            gauge(
                out,
                "msgproxy_backup_last_success_timestamp_seconds",
                &[("kind", kind)],
                run.finished_at.unix_timestamp(),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_add_up_per_label_set() {
        let m = Metrics::new();
        m.inc(
            Counter::SendAttempts,
            &[("node", "n1"), ("outcome", "sent")],
        );
        m.inc(
            Counter::SendAttempts,
            &[("node", "n1"), ("outcome", "sent")],
        );
        m.add(
            Counter::SendAttempts,
            &[("node", "n1"), ("outcome", "ambiguous")],
            3,
        );
        m.inc(Counter::MessagesAccepted, &[]);
        assert_eq!(
            m.get(
                Counter::SendAttempts,
                &[("node", "n1"), ("outcome", "sent")]
            ),
            2
        );
        assert_eq!(
            m.get(
                Counter::SendAttempts,
                &[("node", "n1"), ("outcome", "ambiguous")]
            ),
            3
        );
        assert_eq!(
            m.get(
                Counter::SendAttempts,
                &[("node", "n2"), ("outcome", "sent")]
            ),
            0
        );
        let mut out = String::new();
        m.render(&mut out);
        assert!(
            out.contains("msgproxy_send_attempts_total{node=\"n1\",outcome=\"sent\"} 2\n"),
            "{out}"
        );
        assert!(out.contains("msgproxy_messages_accepted_total 1\n"));
    }

    #[test]
    fn every_family_has_help_and_type_once_and_before_its_samples() {
        let m = Metrics::new();
        m.inc(Counter::ApiRefusals, &[("reason", "rate_limited")]);
        m.observe_send("n1", 0.3);
        let mut out = String::new();
        m.render(&mut out);
        for counter in Counter::ALL {
            let name = counter.name();
            assert_eq!(out.matches(&format!("# HELP {name} ")).count(), 1, "{name}");
            assert_eq!(
                out.matches(&format!("# TYPE {name} counter\n")).count(),
                1,
                "{name}"
            );
            assert!(name.ends_with("_total"), "{name}: counters end in _total");
        }
        assert_eq!(
            out.matches("# TYPE msgproxy_send_duration_seconds histogram\n")
                .count(),
            1
        );
        // No sample before its family's TYPE line, and every line is a comment or a sample.
        let mut declared = Vec::new();
        for line in out.lines() {
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                declared.push(rest.split(' ').next().unwrap().to_owned());
            } else if !line.starts_with('#') {
                let name = line.split(['{', ' ']).next().unwrap();
                let family = name
                    .trim_end_matches("_bucket")
                    .trim_end_matches("_sum")
                    .trim_end_matches("_count");
                assert!(
                    declared.iter().any(|d| d == name || d == family),
                    "sample before its TYPE: {line}"
                );
                let value = line.rsplit(' ').next().unwrap();
                assert!(value.parse::<f64>().is_ok(), "not a number: {line}");
            }
        }
        // A counter that has never counted still exists, at zero, when it has no labels.
        assert!(out.contains("msgproxy_messages_accepted_total 0\n"));
    }

    #[test]
    fn histogram_buckets_are_cumulative_and_end_at_infinity() {
        let m = Metrics::new();
        for seconds in [0.05, 0.1, 0.3, 4.0, 45.0] {
            m.observe_send("n1", seconds);
        }
        m.observe_send("n1", f64::NAN); // ignored
        m.observe_send("n1", -1.0); // ignored
        let mut out = String::new();
        m.render(&mut out);
        let bucket = |le: &str| {
            let needle =
                format!("msgproxy_send_duration_seconds_bucket{{node=\"n1\",le=\"{le}\"}} ");
            let line = out
                .lines()
                .find(|l| l.starts_with(&needle))
                .unwrap_or_else(|| panic!("no bucket {le}: {out}"));
            line[needle.len()..].parse::<u64>().unwrap()
        };
        assert_eq!(
            bucket("0.1"),
            2,
            "a value on the bound belongs to the bucket"
        );
        assert_eq!(bucket("0.25"), 2);
        assert_eq!(bucket("0.5"), 3);
        assert_eq!(bucket("5"), 4);
        assert_eq!(bucket("30"), 4);
        assert_eq!(bucket("+Inf"), 5);
        assert!(out.contains("msgproxy_send_duration_seconds_count{node=\"n1\"} 5\n"));
        let sum_line = out
            .lines()
            .find(|l| l.starts_with("msgproxy_send_duration_seconds_sum{node=\"n1\"} "))
            .unwrap();
        let sum: f64 = sum_line.rsplit(' ').next().unwrap().parse().unwrap();
        assert!((sum - 49.45).abs() < 1e-9, "{sum}");
    }

    #[test]
    fn label_values_and_help_are_escaped() {
        assert_eq!(escape(r#"a"b\c"#), r#"a\"b\\c"#);
        assert_eq!(escape("two\nlines"), "two\\nlines");
        let mut out = String::new();
        sample(&mut out, "m", &[("k", "v\"\n\\".to_owned())], "1");
        assert_eq!(out, "m{k=\"v\\\"\\n\\\\\"} 1\n");
        let mut out = String::new();
        header(&mut out, "m", "gauge", "a\\b\nc");
        assert_eq!(out, "# HELP m a\\\\b\\nc\n# TYPE m gauge\n");
    }

    #[test]
    fn floats_are_written_as_prometheus_reads_them() {
        assert_eq!(number(1.5), "1.5");
        assert_eq!(number(0.0), "0");
        assert_eq!(number(f64::INFINITY), "+Inf");
        assert_eq!(number(f64::NEG_INFINITY), "-Inf");
        assert_eq!(number(f64::NAN), "NaN");
    }
}
