//! Resolution of date boundaries, copied from memnive's temporal rules.
//!
//! A boundary written as a date resolves to local midnight in a time zone.
//! A relative boundary counts calendar days from the local date of its basis.

use super::checked_naive_local;
use chrono::{DateTime, FixedOffset, NaiveDate, Offset, TimeZone};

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
    if zone == "UTC" || zone == "Z" {
        return Ok(Zone::Fixed(chrono::Utc.fix()));
    }
    DateTime::parse_from_rfc3339(&format!("2000-01-01T00:00:00{zone}"))
        .map(|value| Zone::Fixed(*value.offset()))
        .map_err(|_| TimeError::InvalidTimeZone)
}

/// Converts an RFC 3339 date-time to Unix milliseconds.
///
/// # Errors
/// Returns [`TimeError::InvalidTime`] if `value` is not an RFC 3339 date-time.
pub(crate) fn timestamp(value: &str) -> Result<i64, TimeError> {
    DateTime::parse_from_rfc3339(value)
        .map(|d| d.timestamp_millis())
        .map_err(|_| TimeError::InvalidTime)
}

/// Resolves local midnight, choosing the earlier repeat or the end of a gap.
/// Returns `None` when the time zone has no representable boundary.
///
/// # Errors
/// Returns [`TimeError::InvalidTime`] if midnight cannot be constructed, or
/// [`TimeError::InvalidTimeZone`] if the time zone cannot be parsed.
pub(crate) fn date_in_zone(date: NaiveDate, zone: &str) -> Result<Option<i64>, TimeError> {
    let midnight = date.and_hms_opt(0, 0, 0).ok_or(TimeError::InvalidTime)?;
    Ok(match parse_zone(zone)? {
        Zone::Named(zone) => zone
            .from_local_datetime(&midnight)
            .earliest()
            .or_else(|| chrono_tz::GapInfo::new(&midnight, &zone).and_then(|gap| gap.end))
            .map(|d| d.timestamp_millis()),
        Zone::Fixed(offset) => offset
            .from_local_datetime(&midnight)
            .single()
            .map(|d| d.timestamp_millis()),
    })
}

/// Resolves an absolute boundary: a date (`YYYY-MM-DD`) or an RFC 3339
/// date-time. A date without a time zone stays unresolved (`None`).
///
/// # Errors
/// Returns [`TimeError::InvalidTime`] for an invalid date or date-time, or
/// [`TimeError::InvalidTimeZone`] for an invalid time zone a date needs.
pub(crate) fn resolve_absolute(value: &str, zone: Option<&str>) -> Result<Option<i64>, TimeError> {
    if value.len() == 10 {
        let day =
            NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|_| TimeError::InvalidTime)?;
        Ok(zone
            .map(|zone| date_in_zone(day, zone))
            .transpose()?
            .flatten())
    } else {
        Ok(Some(timestamp(value)?))
    }
}

/// Resolves a boundary `offset_days` calendar days from the local date of its
/// basis. Stays unresolved (`None`) when the basis has no time or no zone.
///
/// # Errors
/// Returns [`TimeError::InvalidTime`] when the basis time (UTC or local) or
/// the offset is out of range, or [`TimeError::InvalidTimeZone`] for an
/// invalid time zone.
pub(crate) fn resolve_relative(
    basis_at: Option<i64>,
    zone: Option<&str>,
    offset_days: i64,
) -> Result<Option<i64>, TimeError> {
    let (Some(basis_at), Some(zone)) = (basis_at, zone) else {
        return Ok(None);
    };
    let base = DateTime::from_timestamp_millis(basis_at).ok_or(TimeError::InvalidTime)?;
    let local = match parse_zone(zone)? {
        Zone::Named(zone) => checked_naive_local(&base.with_timezone(&zone)),
        Zone::Fixed(offset) => checked_naive_local(&base.with_timezone(&offset)),
    }
    .ok_or(TimeError::InvalidTime)?;
    let days = chrono::Duration::try_days(offset_days).ok_or(TimeError::InvalidTime)?;
    date_in_zone(
        local
            .date()
            .checked_add_signed(days)
            .ok_or(TimeError::InvalidTime)?,
        zone,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_boundaries_resolve_midnight_dst_gap() {
        let expected = timestamp("2018-11-04T01:00:00-02:00").unwrap();
        assert_eq!(
            resolve_absolute("2018-11-04", Some("America/Sao_Paulo")),
            Ok(Some(expected))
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
            resolve_absolute("2020-11-01", Some("America/Havana")),
            Ok(Some(expected))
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
                resolve_absolute(date, Some(zone)),
                Ok(Some(timestamp(expected).unwrap())),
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
            resolve_absolute("2039-02-30", Some("UTC")),
            Err(TimeError::InvalidTime)
        );
        assert_eq!(resolve_absolute("2039-02-01", None), Ok(None));
        assert_eq!(
            resolve_absolute("2039-02-01", Some("Mars/Base")),
            Err(TimeError::InvalidTimeZone)
        );
    }

    #[test]
    fn offsets_and_names_agree() {
        assert_eq!(
            resolve_absolute("2024-05-01", Some("+09:00")),
            resolve_absolute("2024-05-01", Some("Asia/Tokyo"))
        );
        assert_eq!(
            resolve_absolute("2024-05-01T00:00:00+09:00", None),
            resolve_absolute("2024-05-01", Some("Asia/Tokyo"))
        );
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
