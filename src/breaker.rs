//! Node circuit breaker: stops every request to a wa-gateway node that does not answer.
//!
//! ```text
//! closed ──failure_threshold failures in a row──▶ open ──open period over──▶ probing
//!    ▲                                             ▲                           │
//!    └──────────────── the probe (a poll) succeeds ┼───────────────────────────┤
//!                                                  └── the probe fails ────────┘
//! ```
//!
//! Only evidence about the **node** counts: a failed poll of its session list, or a connection
//! that could not be opened. A send that fails after it was accepted says something about one
//! session (which cools down on its own, `health::cooldown`), so one tenant's broken session
//! can never open the circuit for the other tenants on the node.
//!
//! While the circuit is open, sessions on the node are not eligible (`node_circuit_open`) and
//! the poller leaves the node alone. The poll after the open period is the probe, so no message
//! is risked to find out whether the node is back. The state is in the `nodes` table: every
//! msgproxy instance sees the same circuit.

use time::{Duration, OffsetDateTime};

use crate::audit;
use crate::config::CircuitBreakerConfig;
use crate::health::secs;
use crate::state::AppState;
use crate::store::{self, NodeRow};

/// A node's circuit, as far as `now` can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Circuit {
    Closed,
    /// No request may be made until the instant given.
    Open(OffsetDateTime),
    /// The open period is over: the next poll decides.
    Probing,
}

impl Circuit {
    pub fn of(row: &NodeRow, now: OffsetDateTime) -> Self {
        match (row.circuit_opened_at, row.circuit_open_until) {
            (Some(_), Some(until)) if until > now => Circuit::Open(until),
            (Some(_), _) => Circuit::Probing,
            (None, _) => Circuit::Closed,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Circuit::Closed => "closed",
            Circuit::Open(_) => "open",
            Circuit::Probing => "probing",
        }
    }
}

/// How long the circuit stays open the `trips + 1`-th time in a row: `open_secs × 2^trips`,
/// at most `open_max_secs`.
pub fn open_for(config: &CircuitBreakerConfig, trips: i32) -> Duration {
    let exponent = u32::try_from(trips.clamp(0, 20)).unwrap_or(20);
    let seconds = config.open_secs.saturating_mul(1u64 << exponent);
    secs(seconds.min(config.open_max_secs))
}

/// Trips that still count when a closed circuit opens again: none once it has stayed closed
/// for longer than the longest open period (the earlier trouble is over).
pub fn trips_carried(config: &CircuitBreakerConfig, row: &NodeRow, now: OffsetDateTime) -> i32 {
    match row.circuit_closed_at {
        Some(closed) if now - closed <= secs(config.open_max_secs) => row.circuit_trips,
        _ => 0,
    }
}

/// What a failure did to the circuit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    None,
    Opened { until: OffsetDateTime },
    Reopened { until: OffsetDateTime },
}

/// Counts a failure that proves the node (not one session) is in trouble. `probe` says the
/// failure is that of a poll, which is what probes an open circuit.
pub async fn record_failure(
    state: &AppState,
    node: &str,
    error: &str,
    probe: bool,
    now: OffsetDateTime,
) -> sqlx::Result<Transition> {
    let config = &state.config.circuit_breaker;
    let row = store::count_node_failure(&state.db, node, error, now).await?;
    let transition = match Circuit::of(&row, now) {
        Circuit::Closed if row.consecutive_failures >= config.failure_threshold => {
            let trips = trips_carried(config, &row, now);
            let until = now + open_for(config, trips);
            let opened = store::open_node_circuit(
                &state.db,
                node,
                now,
                until,
                trips + 1,
                config.failure_threshold,
            )
            .await?;
            if opened {
                Transition::Opened { until }
            } else {
                Transition::None
            }
        }
        Circuit::Probing if probe => {
            let until = now + open_for(config, row.circuit_trips);
            if store::reopen_node_circuit(&state.db, node, now, until).await? {
                Transition::Reopened { until }
            } else {
                Transition::None
            }
        }
        _ => Transition::None,
    };
    match transition {
        Transition::Opened { until } => {
            state
                .metrics
                .inc(crate::metrics::Counter::CircuitOpens, &[("node", node)]);
            tracing::warn!(node, %until, failures = row.consecutive_failures, error,
                "node circuit opened: no requests to this node until it is probed");
            audit::system(
                state,
                None,
                "circuit-breaker",
                "node.circuit_opened",
                Some(("node", node)),
                serde_json::json!({
                    "failures": row.consecutive_failures,
                    "open_until": until.unix_timestamp(),
                    "error": error,
                }),
            )
            .await;
        }
        Transition::Reopened { until } => {
            tracing::warn!(node, %until, error, "node still failing: circuit stays open");
        }
        Transition::None => {}
    }
    Ok(transition)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    const NOW: OffsetDateTime = datetime!(2026-11-28 12:00 UTC);

    fn row() -> NodeRow {
        NodeRow {
            name: "node-1".into(),
            consecutive_failures: 0,
            failing_since: None,
            circuit_opened_at: None,
            circuit_open_until: None,
            circuit_trips: 0,
            circuit_closed_at: None,
            last_success_at: None,
            last_failure_at: None,
            last_error: None,
            enabled: true,
            managed: false,
            max_sessions: None,
            provider: "openwa".into(),
        }
    }

    #[test]
    fn circuit_state_follows_the_open_period() {
        let mut r = row();
        assert_eq!(Circuit::of(&r, NOW), Circuit::Closed);
        r.circuit_opened_at = Some(NOW - Duration::seconds(10));
        r.circuit_open_until = Some(NOW + Duration::seconds(20));
        assert_eq!(
            Circuit::of(&r, NOW),
            Circuit::Open(NOW + Duration::seconds(20))
        );
        // At the instant the period ends the node may be probed.
        r.circuit_open_until = Some(NOW);
        assert_eq!(Circuit::of(&r, NOW), Circuit::Probing);
        assert_eq!(Circuit::of(&r, NOW).as_str(), "probing");
    }

    #[test]
    fn open_period_doubles_and_caps() {
        let c = CircuitBreakerConfig::default(); // 30 s, at most 600 s
        assert_eq!(open_for(&c, 0), Duration::seconds(30));
        assert_eq!(open_for(&c, 1), Duration::seconds(60));
        assert_eq!(open_for(&c, 4), Duration::seconds(480));
        assert_eq!(open_for(&c, 5), Duration::seconds(600));
        assert_eq!(open_for(&c, 1_000), Duration::seconds(600));
        assert_eq!(open_for(&c, -1), Duration::seconds(30));
    }

    #[test]
    fn trips_are_forgotten_after_a_quiet_time() {
        let c = CircuitBreakerConfig::default();
        let mut r = row();
        r.circuit_trips = 3;
        assert_eq!(
            trips_carried(&c, &r, NOW),
            0,
            "never closed: nothing to carry"
        );
        r.circuit_closed_at = Some(NOW - Duration::seconds(600));
        assert_eq!(trips_carried(&c, &r, NOW), 3);
        r.circuit_closed_at = Some(NOW - Duration::seconds(601));
        assert_eq!(trips_carried(&c, &r, NOW), 0);
    }
}
