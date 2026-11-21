//! The time zone recorded with every saved Memory.

/// The system time zone at the moment of a save.
///
/// Tries the `TZ` environment variable, then the IANA name the OS reports,
/// and falls back to the current UTC offset (for example `+09:00`). An
/// unreadable `TZ` does not stop the OS name from being tried.
pub(crate) fn system_time_zone() -> String {
    resolve(
        std::env::var("TZ").ok().as_deref(),
        iana_time_zone::get_timezone().ok().as_deref(),
    )
    .unwrap_or_else(|| chrono::Local::now().offset().to_string())
}

fn resolve(tz: Option<&str>, os: Option<&str>) -> Option<String> {
    [tz, os]
        .into_iter()
        .flatten()
        .find_map(|zone| zone.trim_start_matches(':').parse::<chrono_tz::Tz>().ok())
        .map(|zone| zone.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreadable_tz_falls_through_to_the_os_name() {
        assert_eq!(
            resolve(Some(":Asia/Tokyo"), Some("Europe/Paris")).as_deref(),
            Some("Asia/Tokyo")
        );
        assert_eq!(
            resolve(Some("not a zone"), Some("Europe/Paris")).as_deref(),
            Some("Europe/Paris")
        );
        assert_eq!(
            resolve(None, Some("Europe/Paris")).as_deref(),
            Some("Europe/Paris")
        );
        assert_eq!(resolve(Some("nope"), None), None);
    }

    #[test]
    fn the_system_zone_fits_the_column() {
        let zone = system_time_zone();
        assert!((1..=64).contains(&zone.chars().count()), "{zone}");
    }
}
