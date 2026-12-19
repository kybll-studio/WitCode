//! Time helpers without external date/time dependencies.

use std::sync::Arc;

/// Returns the current epoch time in milliseconds.
pub fn system_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Injectable millisecond clock shared by the manager and its tests.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Formats epoch milliseconds as an ISO-8601 UTC timestamp with milliseconds,
/// e.g. `1970-01-01T00:00:00.000Z`.
pub fn format_iso8601_utc(epoch_ms: i64) -> String {
    let ms_per_day = 86_400_000_i64;
    let days = epoch_ms.div_euclid(ms_per_day);
    let millis_of_day = epoch_ms.rem_euclid(ms_per_day);
    let hour = millis_of_day / 3_600_000;
    let minute = (millis_of_day % 3_600_000) / 60_000;
    let second = (millis_of_day % 60_000) / 1_000;
    let millis = millis_of_day % 1_000;

    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 {
        z / 146_097
    } else {
        (z - 146_096) / 146_097
    };
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_epoch_and_fractional_timestamps() {
        assert_eq!(format_iso8601_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_iso8601_utc(1_700_000_000_123),
            "2023-11-14T22:13:20.123Z"
        );
        assert_eq!(
            format_iso8601_utc(1_735_689_599_999),
            "2024-12-31T23:59:59.999Z"
        );
    }
}
