//! Time-zone offset helpers without an external IANA database crate.
//!
//! Supports UTC/GMT, fixed offsets, `Etc/GMT±N`, a practical table of common
//! IANA zones (including US/EU/Australia/NZ DST rules), and falls back to 0
//! for unknown zones — matching upstream `resolveTzOffsetMs`'s catch fallback.

use chrono::{Datelike, Duration, Local, NaiveDate, TimeZone, Timelike, Utc, Weekday};

const DAY_MS: i64 = 86_400_000;

#[derive(Debug, Clone, Copy)]
enum DstRule {
    None,
    /// US rule: second Sunday of March 02:00 standard -> first Sunday of November 02:00 DST.
    Us,
    /// EU rule: last Sunday of March 01:00 UTC -> last Sunday of October 01:00 UTC.
    Eu,
    /// Southern hemisphere AU rule: first Sunday of April 03:00 DST -> first Sunday of October 02:00 standard.
    Australia,
    /// NZ rule: first Sunday of April 03:00 DST -> last Sunday of September 02:00 standard.
    NewZealand,
}

#[derive(Debug, Clone, Copy)]
struct ZoneSpec {
    standard_offset_minutes: i32,
    dst_offset_minutes: i32,
    rule: DstRule,
}

fn spec_for(time_zone: &str) -> Option<ZoneSpec> {
    let trimmed = time_zone.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let plain = |minutes: i32| ZoneSpec {
        standard_offset_minutes: minutes,
        dst_offset_minutes: minutes,
        rule: DstRule::None,
    };
    let spec = match lower.as_str() {
        "utc" | "gmt" | "etc/utc" | "etc/gmt" | "z" => plain(0),
        "asia/shanghai" | "asia/chongqing" | "asia/harbin" | "asia/urumqi" | "prc"
        | "asia/hong_kong" | "asia/taipei" | "asia/singapore" | "asia/kuala_lumpur"
        | "asia/manila" | "australia/perth" | "asia/brunei" => plain(480),
        "asia/tokyo" | "asia/seoul" | "asia/pyongyang" => plain(540),
        "asia/kolkata" | "asia/calcutta" | "asia/colombo" => plain(330),
        "asia/kathmandu" => plain(345),
        "asia/dhaka" => plain(360),
        "asia/dubai" | "asia/muscat" | "asia/baku" => plain(240),
        "asia/bangkok" | "asia/ho_chi_minh" | "asia/saigon" | "asia/jakarta" => plain(420),
        "europe/london" | "europe/dublin" | "europe/lisbon" | "europe/guernsey"
        | "europe/isle_of_man" | "europe/jersey" => ZoneSpec {
            standard_offset_minutes: 0,
            dst_offset_minutes: 60,
            rule: DstRule::Eu,
        },
        "europe/paris" | "europe/berlin" | "europe/madrid" | "europe/rome" | "europe/amsterdam"
        | "europe/brussels" | "europe/vienna" | "europe/zurich" | "europe/stockholm"
        | "europe/oslo" | "europe/copenhagen" | "europe/warsaw" | "europe/prague"
        | "europe/budapest" | "europe/athens" | "europe/helsinki" => ZoneSpec {
            standard_offset_minutes: 60,
            dst_offset_minutes: 120,
            rule: DstRule::Eu,
        },
        "europe/moscow"
        | "europe/istanbul"
        | "europe/minsk"
        | "asia/riyadh"
        | "africa/cairo"
        | "africa/johannesburg" => plain(180),
        "america/new_york" | "america/toronto" | "america/detroit" | "america/miami"
        | "america/nassau" => ZoneSpec {
            standard_offset_minutes: -300,
            dst_offset_minutes: -240,
            rule: DstRule::Us,
        },
        "america/chicago" | "america/winnipeg" => ZoneSpec {
            standard_offset_minutes: -360,
            dst_offset_minutes: -300,
            rule: DstRule::Us,
        },
        "america/denver" | "america/boise" => ZoneSpec {
            standard_offset_minutes: -420,
            dst_offset_minutes: -360,
            rule: DstRule::Us,
        },
        "america/los_angeles" | "america/vancouver" | "america/tijuana" => ZoneSpec {
            standard_offset_minutes: -480,
            dst_offset_minutes: -420,
            rule: DstRule::Us,
        },
        "america/anchorage" => ZoneSpec {
            standard_offset_minutes: -540,
            dst_offset_minutes: -480,
            rule: DstRule::Us,
        },
        "america/phoenix" | "america/honolulu" | "pacific/honolulu" | "america/mexico_city" => {
            plain(if lower == "america/mexico_city" {
                -360
            } else if lower == "america/phoenix" {
                -420
            } else {
                -600
            })
        }
        "america/sao_paulo" | "america/argentina/buenos_aires" => plain(-180),
        "australia/sydney" | "australia/melbourne" | "australia/canberra" | "australia/hobart" => {
            ZoneSpec {
                standard_offset_minutes: 600,
                dst_offset_minutes: 660,
                rule: DstRule::Australia,
            }
        }
        "australia/brisbane" => plain(600),
        "australia/adelaide" => ZoneSpec {
            standard_offset_minutes: 570,
            dst_offset_minutes: 630,
            rule: DstRule::Australia,
        },
        "pacific/auckland" => ZoneSpec {
            standard_offset_minutes: 720,
            dst_offset_minutes: 780,
            rule: DstRule::NewZealand,
        },
        _ => return parse_fixed_zone(trimmed),
    };
    Some(spec)
}

fn parse_fixed_zone(value: &str) -> Option<ZoneSpec> {
    let lower = value.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("etc/gmt") {
        let (sign, digits) = match rest.as_bytes().first() {
            Some(b'+') => (-1, &rest[1..]),
            Some(b'-') => (1, &rest[1..]),
            _ => return None,
        };
        let hours: i32 = digits.parse().ok()?;
        if !(0..=14).contains(&hours) {
            return None;
        }
        let minutes = sign * hours * 60;
        return Some(ZoneSpec {
            standard_offset_minutes: minutes,
            dst_offset_minutes: minutes,
            rule: DstRule::None,
        });
    }
    let candidate = lower
        .strip_prefix("utc")
        .or_else(|| lower.strip_prefix("gmt"))
        .unwrap_or(&lower);
    if candidate.is_empty() {
        return None;
    }
    let bytes = candidate.as_bytes();
    if bytes[0] != b'+' && bytes[0] != b'-' {
        return None;
    }
    let sign = if bytes[0] == b'-' { -1 } else { 1 };
    let digits: String = candidate[1..].chars().filter(|c| *c != ':').collect();
    if digits.len() != 2 && digits.len() != 4 {
        return None;
    }
    let hours: i32 = digits[..2].parse().ok()?;
    let minutes: i32 = if digits.len() == 4 {
        digits[2..].parse().ok()?
    } else {
        0
    };
    if hours > 14 || minutes > 59 {
        return None;
    }
    let total = sign * (hours * 60 + minutes);
    Some(ZoneSpec {
        standard_offset_minutes: total,
        dst_offset_minutes: total,
        rule: DstRule::None,
    })
}

fn nth_weekday(year: i32, month: u32, weekday: Weekday, nth: u32) -> Option<NaiveDate> {
    let first = NaiveDate::from_ymd_opt(year, month, 1)?;
    let offset =
        (weekday.num_days_from_sunday() as i64 - first.weekday().num_days_from_sunday() as i64 + 7)
            % 7;
    let day = 1 + offset as u32 + (nth - 1) * 7;
    NaiveDate::from_ymd_opt(year, month, day)
}

fn last_weekday(year: i32, month: u32, weekday: Weekday) -> Option<NaiveDate> {
    let first_next = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)?
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)?
    };
    let last = first_next.pred_opt()?;
    let back =
        (last.weekday().num_days_from_sunday() as i64 - weekday.num_days_from_sunday() as i64 + 7)
            % 7;
    last.checked_sub_signed(Duration::days(back))
}

fn date_utc_ms(date: NaiveDate, hour: u32, minute: u32) -> i64 {
    let datetime = date.and_hms_opt(hour, minute, 0).expect("valid time");
    Utc.from_utc_datetime(&datetime).timestamp_millis()
}

fn in_dst(spec: &ZoneSpec, at_ms: i64) -> bool {
    let standard_ms = at_ms + i64::from(spec.standard_offset_minutes) * 60_000;
    let Some(local) = chrono::DateTime::from_timestamp_millis(standard_ms) else {
        return false;
    };
    let year = local.year();
    let offset = i64::from(spec.standard_offset_minutes) * 60_000;
    match spec.rule {
        DstRule::None => false,
        DstRule::Us => {
            let (Some(start), Some(end)) = (
                nth_weekday(year, 3, Weekday::Sun, 2),
                nth_weekday(year, 11, Weekday::Sun, 1),
            ) else {
                return false;
            };
            let start_ms = date_utc_ms(start, 2, 0) - offset;
            // 02:00 DST is 01:00 standard; using standard offset directly from
            // transition date works because the end local time is 02:00 DST.
            let end_ms = date_utc_ms(end, 1, 0) - offset;
            at_ms >= start_ms && at_ms < end_ms
        }
        DstRule::Eu => {
            let (Some(start), Some(end)) = (
                last_weekday(year, 3, Weekday::Sun),
                last_weekday(year, 10, Weekday::Sun),
            ) else {
                return false;
            };
            let start_ms = date_utc_ms(start, 1, 0);
            let end_ms = date_utc_ms(end, 1, 0);
            at_ms >= start_ms && at_ms < end_ms
        }
        DstRule::Australia => {
            let (Some(end), Some(start)) = (
                nth_weekday(year, 4, Weekday::Sun, 1),
                nth_weekday(year, 10, Weekday::Sun, 1),
            ) else {
                return false;
            };
            let end_ms = date_utc_ms(end, 2, 0) - offset;
            let start_ms = date_utc_ms(start, 2, 0) - offset;
            at_ms >= start_ms || at_ms < end_ms
        }
        DstRule::NewZealand => {
            let (Some(end), Some(start)) = (
                nth_weekday(year, 4, Weekday::Sun, 1),
                last_weekday(year, 9, Weekday::Sun),
            ) else {
                return false;
            };
            let end_ms = date_utc_ms(end, 2, 0) - offset;
            let start_ms = date_utc_ms(start, 2, 0) - offset;
            at_ms >= start_ms || at_ms < end_ms
        }
    }
}

/// Resolves the UTC offset in milliseconds for `time_zone` at `at_ms`.
/// Unknown zones fall back to 0 (UTC).
pub fn resolve_tz_offset_ms(time_zone: &str, at_ms: i64) -> i64 {
    let trimmed = time_zone.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("local") {
        if let chrono::LocalResult::Single(local) = Local.timestamp_millis_opt(at_ms) {
            return i64::from(local.offset().local_minus_utc()) * 1000;
        }
        return 0;
    }
    let Some(spec) = spec_for(trimmed) else {
        return 0;
    };
    let minutes = if in_dst(&spec, at_ms) {
        spec.dst_offset_minutes
    } else {
        spec.standard_offset_minutes
    };
    i64::from(minutes) * 60_000
}

/// Formats the local calendar date (`YYYY-MM-DD`) in `time_zone` at `at_ms`.
pub fn format_date_in_time_zone(at_ms: i64, time_zone: Option<&str>) -> String {
    let offset = resolve_tz_offset_ms(time_zone.unwrap_or("local"), at_ms);
    let Some(datetime) = chrono::DateTime::from_timestamp_millis(at_ms + offset) else {
        return "1970-01-01".to_owned();
    };
    format!(
        "{:04}-{:02}-{:02}",
        datetime.year(),
        datetime.month(),
        datetime.day()
    )
}

pub fn add_days_to_date_key(date_key: &str, days: i64) -> String {
    let mut parts = date_key.split('-');
    let year: i32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(1970);
    let month: u32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(1);
    let day: u32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(1);
    let base = NaiveDate::from_ymd_opt(year, month, day)
        .unwrap_or_else(|| NaiveDate::from_ymd_opt(1970, 1, 1).expect("epoch date"));
    let shifted = base
        .checked_add_signed(Duration::days(days))
        .unwrap_or(base);
    format!(
        "{:04}-{:02}-{:02}",
        shifted.year(),
        shifted.month(),
        shifted.day()
    )
}

pub fn day_index_to_date(day_index: i64) -> String {
    let Some(datetime) = chrono::DateTime::from_timestamp_millis(day_index * DAY_MS) else {
        return "1970-01-01".to_owned();
    };
    format!(
        "{:04}-{:02}-{:02}",
        datetime.year(),
        datetime.month(),
        datetime.day()
    )
}

pub fn date_key_to_utc_day_index(date_key: &str) -> Option<i64> {
    let date = NaiveDate::parse_from_str(date_key, "%Y-%m-%d").ok()?;
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1)?;
    Some((date - epoch).num_days())
}

pub fn utc_day_index_to_date_key(day_index: i64) -> String {
    day_index_to_date(day_index)
}

pub fn local_hour_of_day(at_ms: i64, time_zone: Option<&str>) -> u32 {
    let offset = resolve_tz_offset_ms(time_zone.unwrap_or("local"), at_ms);
    let Some(datetime) = chrono::DateTime::from_timestamp_millis(at_ms + offset) else {
        return 0;
    };
    datetime.hour()
}

/// Local-time day boundaries around `at_ms` in the current system timezone.
pub fn local_day_bounds(at: chrono::DateTime<Local>) -> (i64, i64) {
    let date = at.date_naive();
    let start = date
        .and_hms_opt(0, 0, 0)
        .and_then(|naive| Local.from_local_datetime(&naive).earliest())
        .map(|dt| dt.timestamp_millis())
        .unwrap_or_else(|| at.timestamp_millis() - 12 * 3_600_000);
    let next = date
        .succ_opt()
        .unwrap_or(date)
        .and_hms_opt(0, 0, 0)
        .and_then(|naive| Local.from_local_datetime(&naive).earliest())
        .map(|dt| dt.timestamp_millis())
        .unwrap_or_else(|| at.timestamp_millis() + 12 * 3_600_000);
    (start, next)
}
