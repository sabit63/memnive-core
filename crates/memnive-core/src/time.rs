//! Clocks, time zones and the resolution of date boundaries.

pub(crate) mod bounds;
pub(crate) mod zone;

use chrono::{DateTime, NaiveDateTime, Offset, TimeZone};
use std::time::{SystemTime, UNIX_EPOCH};

/// Converts to local time if the offset keeps it in Chrono's range.
pub(crate) fn checked_naive_local<Tz: TimeZone>(instant: &DateTime<Tz>) -> Option<NaiveDateTime> {
    instant
        .naive_utc()
        .checked_add_offset(instant.offset().fix())
}

/// The system clock in UTC Unix milliseconds, never negative.
pub(crate) fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}
