//! Per-tenant API rate limit: a token bucket per tenant, held in this process.
//!
//! A bucket holds up to `burst` tokens and refills at `per_minute / 60` tokens a second; every
//! request takes one. A tenant that sends faster than its plan allows gets `429` and cannot use
//! more of the API's capacity than its plan gives it, whatever the others do. With several
//! msgproxy instances each keeps its own buckets, so the limit applies per instance.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use uuid::Uuid;

/// A plan's rate limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rate {
    pub per_minute: u32,
    pub burst: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allowed {
        /// Requests that can still be made at once.
        remaining: u32,
        /// Time until the bucket is full again.
        full_in: Duration,
    },
    Limited {
        /// Time until the next request is allowed.
        retry_after: Duration,
    },
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    updated: Instant,
    /// The rate last applied, to tell when the bucket is full again.
    capacity: f64,
    per_second: f64,
}

#[derive(Debug, Default)]
pub struct RateLimiter {
    buckets: Mutex<HashMap<Uuid, Bucket>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes one token from the tenant's bucket, if it has one.
    pub fn check(&self, tenant: Uuid, rate: Rate, now: Instant) -> Decision {
        let capacity = f64::from(rate.burst.max(1));
        let per_second = f64::from(rate.per_minute.max(1)) / 60.0;

        // A poisoned lock only means another request panicked mid-update; the map is still sound.
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bucket = buckets.entry(tenant).or_insert(Bucket {
            tokens: capacity,
            updated: now,
            capacity,
            per_second,
        });
        let elapsed = now.saturating_duration_since(bucket.updated).as_secs_f64();
        // `min` also applies a plan whose burst was lowered.
        bucket.tokens = (bucket.tokens + elapsed * per_second).min(capacity);
        bucket.updated = now;
        bucket.capacity = capacity;
        bucket.per_second = per_second;

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Decision::Allowed {
                // Whole tokens left; the value is within 0..=burst, so the cast is exact.
                remaining: bucket.tokens.floor() as u32,
                full_in: Duration::from_secs_f64((capacity - bucket.tokens) / per_second),
            }
        } else {
            Decision::Limited {
                retry_after: Duration::from_secs_f64((1.0 - bucket.tokens) / per_second),
            }
        }
    }

    /// Drops the buckets that are full again: they hold no information.
    pub fn prune(&self, now: Instant) {
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        buckets.retain(|_, b| {
            let elapsed = now.saturating_duration_since(b.updated).as_secs_f64();
            b.tokens + elapsed * b.per_second < b.capacity
        });
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.buckets.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: Rate = Rate {
        per_minute: 60, // one token a second
        burst: 3,
    };

    fn allowed(d: Decision) -> u32 {
        match d {
            Decision::Allowed { remaining, .. } => remaining,
            Decision::Limited { .. } => panic!("expected to be allowed: {d:?}"),
        }
    }

    fn limited(d: Decision) -> Duration {
        match d {
            Decision::Limited { retry_after } => retry_after,
            Decision::Allowed { .. } => panic!("expected to be limited: {d:?}"),
        }
    }

    #[test]
    fn a_burst_is_allowed_then_requests_are_limited() {
        let limiter = RateLimiter::new();
        let (tenant, t0) = (Uuid::from_u128(1), Instant::now());
        assert_eq!(allowed(limiter.check(tenant, RATE, t0)), 2);
        assert_eq!(allowed(limiter.check(tenant, RATE, t0)), 1);
        assert_eq!(allowed(limiter.check(tenant, RATE, t0)), 0);
        let wait = limited(limiter.check(tenant, RATE, t0));
        assert_eq!(wait, Duration::from_secs(1));
        // A refused request takes nothing: the wait does not grow.
        assert_eq!(limited(limiter.check(tenant, RATE, t0)), wait);
    }

    #[test]
    fn tokens_come_back_at_the_plan_rate_up_to_the_burst() {
        let limiter = RateLimiter::new();
        let (tenant, t0) = (Uuid::from_u128(1), Instant::now());
        for _ in 0..3 {
            limiter.check(tenant, RATE, t0);
        }
        let half = t0 + Duration::from_millis(500);
        assert_eq!(
            limited(limiter.check(tenant, RATE, half)),
            Duration::from_millis(500)
        );
        assert_eq!(
            allowed(limiter.check(tenant, RATE, t0 + Duration::from_secs(1))),
            0
        );
        // A long pause refills to the burst, never beyond it.
        let later = t0 + Duration::from_secs(3600);
        assert_eq!(allowed(limiter.check(tenant, RATE, later)), 2);
    }

    #[test]
    fn one_tenant_cannot_use_another_tenants_tokens() {
        let limiter = RateLimiter::new();
        let (noisy, quiet, t0) = (Uuid::from_u128(1), Uuid::from_u128(2), Instant::now());
        for _ in 0..100 {
            limiter.check(noisy, RATE, t0);
        }
        limited(limiter.check(noisy, RATE, t0));
        assert_eq!(allowed(limiter.check(quiet, RATE, t0)), 2);
    }

    #[test]
    fn full_in_reports_the_time_to_a_full_bucket() {
        let limiter = RateLimiter::new();
        let (tenant, t0) = (Uuid::from_u128(1), Instant::now());
        match limiter.check(tenant, RATE, t0) {
            Decision::Allowed { full_in, .. } => assert_eq!(full_in, Duration::from_secs(1)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_lowered_plan_applies_to_an_existing_bucket() {
        let limiter = RateLimiter::new();
        let (tenant, t0) = (Uuid::from_u128(1), Instant::now());
        let generous = Rate {
            per_minute: 60,
            burst: 100,
        };
        assert_eq!(allowed(limiter.check(tenant, generous, t0)), 99);
        let strict = Rate {
            per_minute: 60,
            burst: 2,
        };
        assert_eq!(allowed(limiter.check(tenant, strict, t0)), 1);
        assert_eq!(allowed(limiter.check(tenant, strict, t0)), 0);
        limited(limiter.check(tenant, strict, t0));
    }

    #[test]
    fn a_clock_that_steps_back_changes_nothing() {
        let limiter = RateLimiter::new();
        let tenant = Uuid::from_u128(1);
        let t1 = Instant::now() + Duration::from_secs(10);
        assert_eq!(allowed(limiter.check(tenant, RATE, t1)), 2);
        assert_eq!(
            allowed(limiter.check(tenant, RATE, t1 - Duration::from_secs(5))),
            1
        );
    }

    #[test]
    fn idle_buckets_are_pruned() {
        let limiter = RateLimiter::new();
        let t0 = Instant::now();
        limiter.check(Uuid::from_u128(1), RATE, t0);
        limiter.check(Uuid::from_u128(2), RATE, t0 + Duration::from_secs(10));
        // One token a second: the first bucket is full again after one second, the second
        // is still one token short half a second after its request.
        limiter.prune(t0 + Duration::from_millis(10_500));
        assert_eq!(limiter.len(), 1);
        // A pruned tenant simply starts from a full bucket, which is what it had.
        assert_eq!(
            allowed(limiter.check(Uuid::from_u128(1), RATE, t0 + Duration::from_secs(11))),
            2
        );
    }
}
