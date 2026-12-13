//! Daily message counts for the dashboard (`message_stats_daily`): how many of a tenant's
//! messages were accepted on each UTC day, by their status now.
//!
//! The counts are kept by a periodic job, not on the send path: every `stats.interval_secs`
//! one instance recounts the last `stats.recount_days` days from `messages` (through the
//! per-tenant index on `created_at`), replacing those days' rows. Nothing that sends a message
//! writes to the table, so it cannot slow or change delivery. The price is that the counts lag
//! by up to an interval, and a status that changes after the recount window (a `read` receipt
//! days later) is not reflected; `msgproxy stats recount --days N` recounts further back.

use std::time::Duration;

use time::{Date, OffsetDateTime};
use tokio_util::sync::CancellationToken;

use crate::state::AppState;
use crate::store;

/// Every status a message can have, in the order the dashboard shows them.
pub const STATUSES: [&str; 7] = [
    "queued",
    "sending",
    "sent",
    "delivered",
    "read",
    "failed",
    "unknown",
];

/// The first UTC day of a recount of `days` days ending today.
pub fn recount_from(now: OffsetDateTime, days: u32) -> Date {
    let today = now.date();
    today
        .checked_sub(time::Duration::days(i64::from(days.max(1)) - 1))
        .unwrap_or(today)
}

/// Recounts the days from `from` on. `None` when another instance is doing it right now.
pub async fn recount(state: &AppState, from: Date) -> sqlx::Result<Option<u64>> {
    store::recount_message_stats(&state.db, from, OffsetDateTime::now_utc()).await
}

/// The recount the worker does: the configured number of days up to today.
pub async fn recount_recent(state: &AppState) -> sqlx::Result<Option<u64>> {
    let now = OffsetDateTime::now_utc();
    recount(state, recount_from(now, state.config.stats.recount_days)).await
}

/// Recounts every `stats.interval_secs` until cancelled.
pub async fn run_worker(state: AppState, cancel: CancellationToken) {
    let every = Duration::from_secs(state.config.stats.interval_secs);
    loop {
        match recount_recent(&state).await {
            Ok(Some(rows)) => tracing::debug!(rows, "daily message counts recounted"),
            Ok(None) => tracing::debug!("another instance is recounting the daily counts"),
            Err(e) => tracing::warn!(error = %e, "recounting the daily message counts failed"),
        }
        tokio::select! {
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(every) => {}
        }
    }
}

/// One day of the chart: the messages accepted that day, by status, every status present.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Day {
    pub day: String,
    pub total: i64,
    pub by_status: std::collections::BTreeMap<&'static str, i64>,
}

/// `rows` (`(day, status, messages)`) as one entry per day from `from` to `to`, days without
/// messages included with zeros.
pub fn days(rows: &[(Date, String, i64)], from: Date, to: Date) -> Vec<Day> {
    let mut out = Vec::new();
    let mut day = from;
    while day <= to {
        let mut by_status: std::collections::BTreeMap<&'static str, i64> =
            STATUSES.iter().map(|s| (*s, 0)).collect();
        for (d, status, n) in rows.iter().filter(|(d, ..)| *d == day) {
            debug_assert_eq!(*d, day);
            if let Some(key) = STATUSES.iter().find(|s| **s == status.as_str()) {
                *by_status.entry(key).or_default() += n;
            }
        }
        out.push(Day {
            day: day.to_string(),
            total: by_status.values().sum(),
            by_status,
        });
        let Some(next) = day.next_day() else { break };
        day = next;
    }
    out
}

/// The sums of `days` by status.
pub fn totals(days: &[Day]) -> std::collections::BTreeMap<&'static str, i64> {
    let mut out: std::collections::BTreeMap<&'static str, i64> =
        STATUSES.iter().map(|s| (*s, 0)).collect();
    for d in days {
        for (status, n) in &d.by_status {
            *out.entry(status).or_default() += n;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::{date, datetime};

    #[test]
    fn a_recount_covers_today_and_the_days_before() {
        let now = datetime!(2026-12-11 00:30 UTC);
        assert_eq!(recount_from(now, 1), date!(2026 - 12 - 11));
        assert_eq!(recount_from(now, 3), date!(2026 - 12 - 09));
        assert_eq!(recount_from(now, 0), date!(2026 - 12 - 11));
    }

    #[test]
    fn days_without_messages_are_zero_and_unknown_statuses_ignored() {
        let rows = vec![
            (date!(2026 - 12 - 01), "sent".to_owned(), 3),
            (date!(2026 - 12 - 01), "failed".to_owned(), 1),
            (date!(2026 - 12 - 03), "read".to_owned(), 2),
            (date!(2026 - 12 - 03), "bogus".to_owned(), 9),
        ];
        let out = days(&rows, date!(2026 - 12 - 01), date!(2026 - 12 - 03));
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].day, "2026-12-01");
        assert_eq!(out[0].total, 4);
        assert_eq!(out[0].by_status["sent"], 3);
        assert_eq!(out[1].total, 0);
        assert_eq!(out[1].by_status.len(), STATUSES.len());
        assert_eq!(out[2].total, 2);
        let t = totals(&out);
        assert_eq!(t["sent"], 3);
        assert_eq!(t["read"], 2);
        assert_eq!(t["failed"], 1);
        assert_eq!(t.values().sum::<i64>(), 6);
    }

    #[test]
    fn an_empty_range_is_empty() {
        assert!(days(&[], date!(2026 - 12 - 02), date!(2026 - 12 - 01)).is_empty());
    }
}
