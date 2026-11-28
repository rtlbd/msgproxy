//! Message quotas: accepted messages per UTC day and per UTC calendar month. Pure helpers; the
//! counters live in `tenant_usage` and are incremented by `store::accept_message`.

use time::{Date, Duration, Month, OffsetDateTime, Time, UtcOffset};

use crate::store::QuotaPeriod;

/// The UTC date of `now`.
pub fn day_start(now: OffsetDateTime) -> Date {
    now.to_offset(UtcOffset::UTC).date()
}

/// The first day of the UTC month of `now`.
pub fn month_start(now: OffsetDateTime) -> Date {
    let date = day_start(now);
    date.replace_day(1).expect("every month has a first day")
}

/// When the period that contains `now` ends and its counter starts again from zero.
pub fn resets_at(period: QuotaPeriod, now: OffsetDateTime) -> OffsetDateTime {
    let next = match period {
        QuotaPeriod::Day => day_start(now).next_day(),
        QuotaPeriod::Month => {
            let first = month_start(now);
            match first.month() {
                Month::December => Date::from_calendar_date(first.year() + 1, Month::January, 1),
                month => Date::from_calendar_date(first.year(), month.next(), 1),
            }
            .ok()
        }
    };
    // Only the last representable date has no successor.
    next.map_or(now + Duration::days(1), |date| {
        date.with_time(Time::MIDNIGHT).assume_utc()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::{date, datetime};

    #[test]
    fn periods_follow_the_utc_calendar() {
        let now = datetime!(2026-11-28 23:59:59.5 UTC);
        assert_eq!(day_start(now), date!(2026 - 11 - 28));
        assert_eq!(month_start(now), date!(2026 - 11 - 01));
        assert_eq!(
            resets_at(QuotaPeriod::Day, now),
            datetime!(2026-11-29 00:00 UTC)
        );
        assert_eq!(
            resets_at(QuotaPeriod::Month, now),
            datetime!(2026-12-01 00:00 UTC)
        );
    }

    #[test]
    fn other_offsets_are_converted_to_utc_first() {
        // 02:00 in Dhaka on the 1st is still the last day of the previous month in UTC.
        let dhaka = datetime!(2026-12-01 02:00 +06:00);
        assert_eq!(day_start(dhaka), date!(2026 - 11 - 30));
        assert_eq!(month_start(dhaka), date!(2026 - 11 - 01));
        assert_eq!(
            resets_at(QuotaPeriod::Month, dhaka),
            datetime!(2026-12-01 00:00 UTC)
        );
    }

    #[test]
    fn december_rolls_into_the_next_year_and_february_knows_leap_years() {
        assert_eq!(
            resets_at(QuotaPeriod::Month, datetime!(2026-12-31 12:00 UTC)),
            datetime!(2027-01-01 00:00 UTC)
        );
        assert_eq!(
            resets_at(QuotaPeriod::Day, datetime!(2026-12-31 12:00 UTC)),
            datetime!(2027-01-01 00:00 UTC)
        );
        assert_eq!(
            resets_at(QuotaPeriod::Day, datetime!(2028-02-28 12:00 UTC)),
            datetime!(2028-02-29 00:00 UTC)
        );
        assert_eq!(
            resets_at(QuotaPeriod::Month, datetime!(2028-02-29 12:00 UTC)),
            datetime!(2028-03-01 00:00 UTC)
        );
    }
}
