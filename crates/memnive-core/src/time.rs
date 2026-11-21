//! Clocks, time zones and the resolution of date boundaries.

pub(crate) mod bounds;
pub(crate) mod zone;

use std::time::{SystemTime, UNIX_EPOCH};

/// The system clock in UTC Unix milliseconds, never negative.
pub(crate) fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}
