//! Resolution of date boundaries.
//!
//! A boundary written as a date resolves to local midnight in a time zone.
//! A relative boundary counts calendar days from the local date of its basis.

use super::checked_naive_local;
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, Offset, TimeZone};

/// Why a boundary could not be resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimeError {
    /// The date, date-time or day offset is not valid.
    InvalidTime,
    /// The time zone is neither an IANA name nor a UTC offset.
    InvalidTimeZone,
}

enum Zone {
    Named(chrono_tz::Tz),
    Fixed(FixedOffset),
}

fn parse_zone(zone: &str) -> Result<Zone, TimeError> {
    if let Ok(zone) = zone.parse::<chrono_tz::Tz>() {
        return Ok(Zone::Named(zone));
    }
    if zone.eq_ignore_ascii_case("Z") {
        return Ok(Zone::Fixed(chrono::Utc.fix()));
    }
    // FixedOffset's parser also accepts compact offsets and trailing text.
    let clock = zone
        .strip_prefix(['+', '-', '−'])
        .ok_or(TimeError::InvalidTimeZone)?;
    if clock.len() != 5 || clock.as_bytes()[2] != b':' {
        return Err(TimeError::InvalidTimeZone);
    }
    zone.parse::<FixedOffset>()
        .map(Zone::Fixed)
        .map_err(|_| TimeError::InvalidTimeZone)
}

/// Converts an RFC 3339 date-time to Unix milliseconds.
///
/// # Errors
/// Returns [`TimeError::InvalidTime`] if `value` is not an RFC 3339 date-time.
#[cfg(test)]
pub(crate) fn timestamp(value: &str) -> Result<i64, TimeError> {
    DateTime::parse_from_rfc3339(value)
        .map(|d| d.timestamp_millis())
        .map_err(|_| TimeError::InvalidTime)
}

/// Resolves local midnight, choosing the earlier repeat or the end of a gap.
///
/// # Errors
/// Returns [`TimeError::InvalidTime`] if midnight cannot be represented in UTC, or
/// [`TimeError::InvalidTimeZone`] if the time zone cannot be parsed.
fn date_in_zone(date: NaiveDate, zone: &str) -> Result<i64, TimeError> {
    let midnight = date.and_hms_opt(0, 0, 0).ok_or(TimeError::InvalidTime)?;
    datetime_in_zone(midnight, zone)
}

fn datetime_in_zone(local: NaiveDateTime, zone: &str) -> Result<i64, TimeError> {
    match parse_zone(zone)? {
        Zone::Named(zone) => zone
            .from_local_datetime(&local)
            .earliest()
            .or_else(|| chrono_tz::GapInfo::new(&local, &zone).and_then(|gap| gap.end))
            .map(|d| d.timestamp_millis()),
        Zone::Fixed(offset) => offset
            .from_local_datetime(&local)
            .single()
            .map(|d| d.timestamp_millis()),
    }
    .ok_or(TimeError::InvalidTime)
}

/// Resolves a date or wall-clock time in the basis Memory's saved time zone.
///
/// # Errors
/// Returns [`TimeError::InvalidTime`] for invalid or unrepresentable dates and
/// times, or [`TimeError::InvalidTimeZone`] for an invalid time zone.
pub(crate) fn resolve_absolute(value: &str, zone: &str) -> Result<i64, TimeError> {
    if !absolute_shape(value.as_bytes()) {
        return Err(TimeError::InvalidTime);
    }
    if value.len() == 10 {
        let date =
            NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|_| TimeError::InvalidTime)?;
        date_in_zone(date, zone)
    } else {
        let local = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
            .map_err(|_| TimeError::InvalidTime)?;
        datetime_in_zone(local, zone)
    }
}

fn absolute_shape(value: &[u8]) -> bool {
    fn digits(value: &[u8]) -> bool {
        value.iter().all(u8::is_ascii_digit)
    }

    let [y1, y2, y3, y4, b'-', m1, m2, b'-', d1, d2, suffix @ ..] = value else {
        return false;
    };
    if !digits(&[*y1, *y2, *y3, *y4, *m1, *m2, *d1, *d2]) {
        return false;
    }
    if suffix.is_empty() {
        return true;
    }
    let [
        b'T',
        h1,
        h2,
        b':',
        m1,
        m2,
        b':',
        s1 @ b'0'..=b'5',
        s2,
        fraction @ ..,
    ] = suffix
    else {
        return false;
    };
    digits(&[*h1, *h2, *m1, *m2, *s1, *s2])
        && (fraction.is_empty()
            || matches!(fraction, [b'.', digits_after_dot @ ..]
                if !digits_after_dot.is_empty() && digits(digits_after_dot)))
}

/// Converts UTC Unix milliseconds to the local wall-clock time in `zone`.
pub(crate) fn local_time(at: i64, zone: &str) -> Result<NaiveDateTime, TimeError> {
    let base = DateTime::from_timestamp_millis(at).ok_or(TimeError::InvalidTime)?;
    match parse_zone(zone)? {
        Zone::Named(zone) => checked_naive_local(&base.with_timezone(&zone)),
        Zone::Fixed(offset) => checked_naive_local(&base.with_timezone(&offset)),
    }
    .ok_or(TimeError::InvalidTime)
}

/// Resolves a boundary `offset_days` calendar days from the local date of its
/// basis. Stays unresolved (`None`) when the basis has no time or no zone.
///
/// # Errors
/// Returns [`TimeError::InvalidTime`] when the basis time, offset or resulting
/// boundary is out of range, or [`TimeError::InvalidTimeZone`] for an invalid time zone.
pub(crate) fn resolve_relative(
    basis_at: Option<i64>,
    zone: Option<&str>,
    offset_days: i64,
) -> Result<Option<i64>, TimeError> {
    let (Some(basis_at), Some(zone)) = (basis_at, zone) else {
        return Ok(None);
    };
    let local = local_time(basis_at, zone)?;
    let days = chrono::Duration::try_days(offset_days).ok_or(TimeError::InvalidTime)?;
    date_in_zone(
        local
            .date()
            .checked_add_signed(days)
            .ok_or(TimeError::InvalidTime)?,
        zone,
    )
    .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_boundaries_resolve_midnight_dst_gap() {
        let expected = timestamp("2018-11-04T01:00:00-02:00").unwrap();
        assert_eq!(
            resolve_absolute("2018-11-04", "America/Sao_Paulo"),
            Ok(expected)
        );
        let basis = timestamp("2018-11-03T12:00:00-03:00").unwrap();
        assert_eq!(
            resolve_relative(Some(basis), Some("America/Sao_Paulo"), 1),
            Ok(Some(expected))
        );
    }

    #[test]
    fn date_boundaries_choose_earlier_repeated_midnight() {
        let expected = timestamp("2020-11-01T00:00:00-04:00").unwrap();
        assert_eq!(
            resolve_absolute("2020-11-01", "America/Havana"),
            Ok(expected)
        );
        let basis = timestamp("2020-10-31T12:00:00-04:00").unwrap();
        assert_eq!(
            resolve_relative(Some(basis), Some("America/Havana"), 1),
            Ok(Some(expected))
        );
    }

    #[test]
    fn date_boundaries_use_exact_gap_end_for_non_hour_and_skipped_day() {
        for (zone, date, expected) in [
            ("Africa/Monrovia", "1972-01-07", "1972-01-07T00:44:30Z"),
            ("Pacific/Apia", "2011-12-30", "2011-12-31T00:00:00+14:00"),
        ] {
            assert_eq!(
                resolve_absolute(date, zone),
                Ok(timestamp(expected).unwrap()),
                "{zone}"
            );
        }
    }

    #[test]
    fn relative_dates_use_calendar_days_and_stay_unknown_without_a_zone_or_basis() {
        let basis = timestamp("2039-03-12T12:00:00-05:00").unwrap();
        assert_eq!(
            resolve_relative(Some(basis), Some("America/New_York"), 1),
            Ok(Some(timestamp("2039-03-13T00:00:00-05:00").unwrap()))
        );
        assert_eq!(resolve_relative(Some(basis), None, 1), Ok(None));
        assert_eq!(resolve_relative(None, Some("UTC"), 1), Ok(None));
        assert_eq!(
            resolve_absolute("2039-02-30", "UTC"),
            Err(TimeError::InvalidTime)
        );
        assert_eq!(
            resolve_absolute("2039-02-01", "Mars/Base"),
            Err(TimeError::InvalidTimeZone)
        );
    }

    #[test]
    fn offsets_and_names_agree() {
        assert_eq!(
            resolve_absolute("2024-05-01", "+09:00"),
            resolve_absolute("2024-05-01", "Asia/Tokyo")
        );
        assert_eq!(
            resolve_absolute("2024-05-01T00:00:00", "+09:00"),
            resolve_absolute("2024-05-01", "Asia/Tokyo")
        );
        for (zone, expected) in [
            ("Z", "2024-05-01T00:00:00Z"),
            ("z", "2024-05-01T00:00:00Z"),
            ("−03:30", "2024-05-01T00:00:00-03:30"),
        ] {
            assert_eq!(resolve_absolute("2024-05-01", zone), timestamp(expected));
        }
        for invalid in [".123+09:00", "+09:00tail", "+0900", "+24:00", "+09:60"] {
            assert_eq!(
                resolve_absolute("2024-05-01", invalid),
                Err(TimeError::InvalidTimeZone),
                "{invalid}"
            );
        }
    }

    #[test]
    fn local_times_use_earliest_repeat_and_exact_gap_end() {
        for (local, expected) in [
            ("2026-11-01T01:30:00.125", "2026-11-01T01:30:00.125-04:00"),
            ("2026-03-08T02:49:00.125", "2026-03-08T03:00:00-04:00"),
        ] {
            assert_eq!(
                resolve_absolute(local, "America/New_York"),
                Ok(timestamp(expected).unwrap())
            );
        }
    }

    #[test]
    fn absolute_boundaries_reject_offsets_invalid_dates_and_invalid_times() {
        for invalid in [
            "2026-11-01T01:30:00Z",
            "2026-11-01T01:30:00.1+09:00",
            "2026-02-30",
            "2026-11-01T24:00:00",
            "2026-11-01T01:30:60",
            "2026-11-01T01:30:00.",
        ] {
            assert_eq!(
                resolve_absolute(invalid, "UTC"),
                Err(TimeError::InvalidTime),
                "{invalid}"
            );
        }
    }

    #[test]
    fn relative_boundary_rejects_local_midnight_outside_the_utc_range() {
        let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
        let days = NaiveDate::MIN.signed_duration_since(epoch).num_days();
        for zone in ["+09:00", "Asia/Tokyo"] {
            assert_eq!(
                resolve_relative(Some(0), Some(zone), days),
                Err(TimeError::InvalidTime),
                "{zone}"
            );
        }
    }

    #[test]
    fn relative_boundary_checks_the_basis_in_its_local_zone() {
        const MAX_UTC: i64 = 8_210_266_876_799_999;
        for (at, fits) in [
            (MAX_UTC, [false, false, true, true]),
            (MAX_UTC - 3_600_000, [false, false, true, true]),
            (i64::MAX, [false; 4]),
            (0, [true; 4]),
        ] {
            for (zone, fits) in ["Asia/Tokyo", "+14:00", "-12:00", "UTC"]
                .into_iter()
                .zip(fits)
            {
                let resolved = resolve_relative(Some(at), Some(zone), 0);
                if fits {
                    assert!(
                        matches!(resolved, Ok(Some(_))),
                        "{at} in {zone}: {resolved:?}"
                    );
                } else {
                    assert_eq!(resolved, Err(TimeError::InvalidTime), "{at} in {zone}");
                }
            }
        }
    }
}
