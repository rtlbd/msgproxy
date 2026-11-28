//! Session health: eligibility rules, score and cooldown. Pure functions; see
//! `docs/architecture.md#session-health`.

use serde::Serialize;
use time::{Duration, OffsetDateTime};

use crate::config::{HealthConfig, LimitsConfig};

/// What msgproxy knows about a session at one instant.
#[derive(Debug, Clone)]
pub struct HealthInputs {
    pub status: String,
    pub engine_loaded: bool,
    pub last_seen_at: Option<OffsetDateTime>,
    pub last_active_at: Option<OffsetDateTime>,
    pub restriction_kind: Option<String>,
    pub restriction_expires_at: Option<OffsetDateTime>,
    pub cooldown_until: Option<OffsetDateTime>,
    pub consecutive_failures: i32,
    pub sent_last_minute: i64,
    pub sent_last_day: i64,
    /// The provider's rating of the number, where it has one: `green`, `yellow` or `red`.
    pub quality: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct HealthPolicy {
    pub stale_after: Duration,
    pub max_idle: Option<Duration>,
    pub per_minute: i64,
    pub per_day: i64,
}

impl HealthPolicy {
    pub fn new(health: &HealthConfig, limits: &LimitsConfig) -> Self {
        Self {
            stale_after: secs(health.stale_after_secs),
            max_idle: (health.max_idle_secs > 0).then(|| secs(health.max_idle_secs)),
            per_minute: limits.per_session_per_minute,
            per_day: limits.per_session_per_day,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Assessment {
    pub eligible: bool,
    /// 1–100 when eligible, 0 otherwise.
    pub score: u8,
    /// Why the session is not eligible. Empty when it is.
    pub reasons: Vec<String>,
}

pub fn assess(s: &HealthInputs, policy: &HealthPolicy, now: OffsetDateTime) -> Assessment {
    let mut reasons = Vec::new();

    if s.status != "ready" {
        reasons.push(format!("status_{}", s.status));
    }
    if !s.engine_loaded {
        reasons.push("engine_not_loaded".to_owned());
    }
    match s.last_seen_at {
        Some(seen) if now - seen <= policy.stale_after => {}
        _ => reasons.push("stale".to_owned()),
    }
    if let Some(kind) = &s.restriction_kind {
        let in_force = s.restriction_expires_at.is_none_or(|until| until > now);
        if in_force {
            reasons.push(format!("restricted_{kind}"));
        }
    }
    if s.cooldown_until.is_some_and(|until| until > now) {
        reasons.push("cooling_down".to_owned());
    }
    if s.sent_last_minute >= policy.per_minute {
        reasons.push("minute_budget_exhausted".to_owned());
    }
    if s.sent_last_day >= policy.per_day {
        reasons.push("day_budget_exhausted".to_owned());
    }
    if let Some(max_idle) = policy.max_idle {
        match s.last_active_at {
            Some(active) if now - active <= max_idle => {}
            _ => reasons.push("idle".to_owned()),
        }
    }

    if !reasons.is_empty() {
        return Assessment {
            eligible: false,
            score: 0,
            reasons,
        };
    }

    let failures_penalty = (15 * i64::from(s.consecutive_failures.max(0))).min(60);
    let load_penalty = 30 * s.sent_last_day.max(0) / policy.per_day.max(1);
    // A number whose rating the provider lowered is used after the others: more traffic is
    // what lowers a rating further.
    let quality_penalty = match s.quality.as_deref() {
        Some("yellow") => 15,
        Some("red") => 40,
        _ => 0,
    };
    let score = (100 - failures_penalty - load_penalty - quality_penalty).clamp(1, 100);
    Assessment {
        eligible: true,
        score: u8::try_from(score).unwrap_or(1),
        reasons,
    }
}

/// Cooldown after the `failures`-th consecutive failure (1-based):
/// `base × 2^(failures − 1)`, capped at `max`, and never shorter than `at_least`.
pub fn cooldown(health: &HealthConfig, failures: i32, at_least: Option<Duration>) -> Duration {
    let exponent = u32::try_from(failures.saturating_sub(1).clamp(0, 20)).unwrap_or(20);
    let base = health.cooldown_base_secs.saturating_mul(1u64 << exponent);
    let backoff = secs(base.min(health.cooldown_max_secs));
    match at_least {
        Some(min) if min > backoff => min,
        _ => backoff,
    }
}

pub fn secs(s: u64) -> Duration {
    Duration::seconds(i64::try_from(s).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    const NOW: OffsetDateTime = datetime!(2026-11-28 12:00 UTC);

    fn policy() -> HealthPolicy {
        HealthPolicy {
            stale_after: Duration::seconds(60),
            max_idle: None,
            per_minute: 20,
            per_day: 1000,
        }
    }

    fn healthy() -> HealthInputs {
        HealthInputs {
            status: "ready".into(),
            engine_loaded: true,
            last_seen_at: Some(NOW - Duration::seconds(5)),
            last_active_at: Some(NOW - Duration::hours(2)),
            restriction_kind: None,
            restriction_expires_at: None,
            cooldown_until: None,
            consecutive_failures: 0,
            sent_last_minute: 0,
            sent_last_day: 0,
            quality: None,
        }
    }

    #[test]
    fn a_number_the_provider_rates_lower_is_used_after_the_others() {
        let score = |quality: Option<&str>| {
            let inputs = HealthInputs {
                quality: quality.map(str::to_owned),
                ..healthy()
            };
            let assessed = assess(&inputs, &policy(), NOW);
            assert!(
                assessed.eligible,
                "a rating never makes a number ineligible"
            );
            assessed.score
        };
        assert_eq!(score(None), 100);
        assert_eq!(score(Some("green")), 100);
        assert_eq!(score(Some("yellow")), 85);
        assert_eq!(score(Some("red")), 60);
        // No daily budget (a Cloud API number): the day's sends do not lower the score.
        let no_day_budget = HealthPolicy {
            per_day: i64::MAX,
            ..policy()
        };
        let busy = HealthInputs {
            sent_last_day: 5_000_000,
            ..healthy()
        };
        let assessed = assess(&busy, &no_day_budget, NOW);
        assert!(assessed.eligible);
        assert_eq!(assessed.score, 100);
    }

    #[test]
    fn healthy_session_scores_100() {
        let a = assess(&healthy(), &policy(), NOW);
        assert_eq!(
            a,
            Assessment {
                eligible: true,
                score: 100,
                reasons: vec![]
            }
        );
    }

    #[test]
    fn every_rule_reports_its_reason() {
        let mut s = healthy();
        s.status = "disconnected".into();
        s.engine_loaded = false;
        s.last_seen_at = Some(NOW - Duration::seconds(61));
        s.restriction_kind = Some("reachout_timelock".into());
        s.cooldown_until = Some(NOW + Duration::seconds(1));
        s.sent_last_minute = 20;
        s.sent_last_day = 1000;
        let a = assess(&s, &policy(), NOW);
        assert!(!a.eligible);
        assert_eq!(a.score, 0);
        assert_eq!(
            a.reasons,
            [
                "status_disconnected",
                "engine_not_loaded",
                "stale",
                "restricted_reachout_timelock",
                "cooling_down",
                "minute_budget_exhausted",
                "day_budget_exhausted",
            ]
        );
    }

    #[test]
    fn never_seen_is_stale() {
        let mut s = healthy();
        s.last_seen_at = None;
        assert_eq!(assess(&s, &policy(), NOW).reasons, ["stale"]);
    }

    #[test]
    fn expired_restriction_and_cooldown_do_not_block() {
        let mut s = healthy();
        s.restriction_kind = Some("reachout_timelock".into());
        s.restriction_expires_at = Some(NOW - Duration::seconds(1));
        s.cooldown_until = Some(NOW);
        assert!(assess(&s, &policy(), NOW).eligible);
    }

    #[test]
    fn restriction_without_expiry_blocks() {
        let mut s = healthy();
        s.restriction_kind = Some("tos_block".into());
        assert_eq!(assess(&s, &policy(), NOW).reasons, ["restricted_tos_block"]);
    }

    #[test]
    fn idle_rule_only_when_configured() {
        let mut s = healthy();
        s.last_active_at = Some(NOW - Duration::hours(2));
        assert!(assess(&s, &policy(), NOW).eligible);
        let strict = HealthPolicy {
            max_idle: Some(Duration::hours(1)),
            ..policy()
        };
        assert_eq!(assess(&s, &strict, NOW).reasons, ["idle"]);
        s.last_active_at = None;
        assert_eq!(assess(&s, &strict, NOW).reasons, ["idle"]);
    }

    #[test]
    fn score_drops_with_failures_and_load() {
        let mut s = healthy();
        s.consecutive_failures = 2;
        assert_eq!(assess(&s, &policy(), NOW).score, 70);
        s.consecutive_failures = 10;
        assert_eq!(assess(&s, &policy(), NOW).score, 40);
        s.consecutive_failures = 0;
        s.sent_last_day = 500;
        assert_eq!(assess(&s, &policy(), NOW).score, 85);
        s.consecutive_failures = 10;
        s.sent_last_day = 999;
        assert_eq!(assess(&s, &policy(), NOW).score, 11);
    }

    #[test]
    fn cooldown_doubles_and_caps() {
        let h = HealthConfig::default(); // base 30 s, max 900 s
        assert_eq!(cooldown(&h, 1, None), Duration::seconds(30));
        assert_eq!(cooldown(&h, 2, None), Duration::seconds(60));
        assert_eq!(cooldown(&h, 5, None), Duration::seconds(480));
        assert_eq!(cooldown(&h, 6, None), Duration::seconds(900));
        assert_eq!(cooldown(&h, 1000, None), Duration::seconds(900));
        assert_eq!(cooldown(&h, 0, None), Duration::seconds(30));
        assert_eq!(
            cooldown(&h, 1, Some(Duration::seconds(120))),
            Duration::seconds(120)
        );
        assert_eq!(
            cooldown(&h, 2, Some(Duration::seconds(5))),
            Duration::seconds(60)
        );
    }
}
