//! Local-time helpers - the only sanctioned source of "now"/"today".
//! Mirrors `vitals/utils/timeutils.py`, including the runtime overlay override.

use jiff::civil::{Date, DateTime, Time};
use jiff::tz::{AmbiguousOffset, Offset, TimeZone};
use jiff::Timestamp;

fn tz_name() -> String {
    crate::runtime_settings::env("VITALS_TIMEZONE")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Europe/Chisinau".to_string())
}

fn zone() -> TimeZone {
    TimeZone::get(&tz_name()).unwrap_or_else(|_| {
        TimeZone::get("Europe/Chisinau").expect("bundled Europe/Chisinau timezone")
    })
}

pub fn set_timezone(name: &str) {
    crate::runtime_settings::set_env("VITALS_TIMEZONE", name);
}

pub fn now_local() -> DateTime {
    let local = zone().to_datetime(Timestamp::now());
    local.with().subsec_nanosecond(0).build().unwrap_or(local)
}

/// The clock for `created_at` / `updated_at`: naive UTC, which is what the columns'
/// `now()` default stores and what every reader of them assumes. Moments a person
/// lives by (`done_at`, `taken_at`, "today") are [`now_local`].
pub fn db_now() -> DateTime {
    let now = TimeZone::UTC.to_datetime(Timestamp::now());
    let truncated_nanos = (now.subsec_nanosecond() / 1000) * 1000;
    now.with()
        .subsec_nanosecond(truncated_nanos)
        .build()
        .unwrap_or(now)
}

pub fn today_local() -> Date {
    now_local().date()
}

pub fn day_of(moment: DateTime, day_end: Time) -> Date {
    if moment.time() < day_end {
        moment.date().yesterday().unwrap_or(moment.date())
    } else {
        moment.date()
    }
}

pub fn to_local_naive(dt: Option<Timestamp>) -> Option<DateTime> {
    dt.map(|d| zone().to_datetime(d))
}

pub fn to_local_naive_from_naive(dt: Option<DateTime>) -> Option<DateTime> {
    dt.and_then(|d| Offset::UTC.to_timestamp(d).ok())
        .map(|ts| zone().to_datetime(ts))
}

pub fn now_utc() -> Timestamp {
    Timestamp::now()
}

pub fn as_utc(dt: DateTime) -> Timestamp {
    Offset::UTC.to_timestamp(dt).expect("valid UTC datetime")
}

/// Resolve a local wall time using Python `datetime.replace(tzinfo=zone, fold=0)`
/// semantics:
/// - Unambiguous times use their exact offset.
/// - Fall-back overlaps pick `fold=0` (the earlier / pre-transition offset).
/// - Spring-forward gaps keep the wall clock and apply the pre-transition offset
///   (matching Python's `ZoneInfo` `fold=0` rather than jumping forward).
fn resolve_local(tz: &TimeZone, dt: DateTime) -> (Offset, Timestamp) {
    let offset = match tz.to_ambiguous_timestamp(dt).offset() {
        AmbiguousOffset::Unambiguous { offset } => offset,
        AmbiguousOffset::Gap { before, .. } => before,
        AmbiguousOffset::Fold { before, .. } => before,
    };
    let utc = offset.to_timestamp(dt).unwrap_or_else(|_| {
        tz.to_ambiguous_timestamp(dt)
            .compatible()
            .expect("compatible timestamp")
    });
    (offset, utc)
}

fn local_resolved_offset(tz: &TimeZone, dt: DateTime) -> Offset {
    resolve_local(tz, dt).0
}

fn utc_from_local(tz: &TimeZone, dt: DateTime) -> Timestamp {
    resolve_local(tz, dt).1
}

pub fn local_naive_to_utc(dt: DateTime) -> Timestamp {
    utc_from_local(&zone(), dt)
}

fn offset_str(off: Offset) -> String {
    let secs = off.seconds();
    let sign = if secs < 0 { '-' } else { '+' };
    let a = secs.abs();
    format!("{}{:02}:{:02}", sign, a / 3600, (a % 3600) / 60)
}

/// Format a datetime as an ISO-8601 string with explicit offset and no microseconds.
pub fn format_iso(dt: Option<DateTime>, is_utc: bool, to_local: bool) -> Option<String> {
    dt.map(|d| format_iso_dt(d, is_utc, to_local))
}

pub fn format_iso_dt(dt: DateTime, is_utc: bool, to_local: bool) -> String {
    let tz = zone();
    let (naive, fixed) = if is_utc {
        if to_local {
            let zoned = as_utc(dt).to_zoned_datetime(tz);
            (zoned.datetime(), zoned.offset())
        } else {
            (dt, Offset::UTC)
        }
    } else {
        (dt, local_resolved_offset(&tz, dt))
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}",
        naive.year(),
        naive.month(),
        naive.day(),
        naive.hour(),
        naive.minute(),
        naive.second(),
        offset_str(fixed)
    )
}

pub fn format_date(d: Date) -> String {
    format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day())
}

pub fn format_datetime(d: DateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        d.year(),
        d.month(),
        d.day(),
        d.hour(),
        d.minute(),
        d.second()
    )
}

pub fn format_db_datetime(d: DateTime) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        d.year(),
        d.month(),
        d.day(),
        d.hour(),
        d.minute(),
        d.second()
    )
}

pub fn parse_date(s: &str) -> Option<Date> {
    let s = s.trim();
    if let Some(head) = s.get(..10) {
        if let Ok(d) = head.parse::<Date>() {
            return Some(d);
        }
    }
    None
}

pub fn parse_datetime(s: &str) -> Option<DateTime> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // Parse timezone-aware timestamps first and normalize to UTC; otherwise
    // civil DateTime parsing could discard offsets.
    if let Ok(ts) = s.parse::<Timestamp>() {
        return Some(TimeZone::UTC.to_datetime(ts));
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%.f%z",
    ] {
        if let Ok(ts) = Timestamp::strptime(fmt, s) {
            return Some(TimeZone::UTC.to_datetime(ts));
        }
    }
    if let Ok(dt) = s.parse::<DateTime>() {
        return Some(dt);
    }
    if let Ok(d) = s.parse::<Date>() {
        return Some(d.at(0, 0, 0, 0));
    }
    None
}

pub fn parse_time(s: &str) -> Option<Time> {
    let s = s.trim();
    if !s.contains(':') {
        return None;
    }
    s.parse::<Time>().ok()
}

pub fn seconds_since(other: DateTime) -> f64 {
    let now = now_local();
    other.duration_until(now).as_millis() as f64 / 1000.0
}

pub fn month_name(lang: &str, month: u32) -> &'static str {
    const RU: [&str; 12] = [
        "января",
        "февраля",
        "марта",
        "апреля",
        "мая",
        "июня",
        "июля",
        "августа",
        "сентября",
        "октября",
        "ноября",
        "декабря",
    ];
    const EN: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let idx = month.saturating_sub(1).min(11) as usize;
    if lang == "ru" {
        RU[idx]
    } else {
        EN[idx]
    }
}

pub fn format_date_human(d: Date, lang: Option<&str>) -> String {
    let l = lang
        .map(|s| s.to_string())
        .unwrap_or_else(crate::i18n::current_lang);
    if l == "ru" {
        format!("{} {}", d.day(), month_name("ru", d.month() as u32))
    } else {
        format!("{} {}", month_name("en", d.month() as u32), d.day())
    }
}

pub fn parse_tz(name: &str) -> Option<TimeZone> {
    TimeZone::get(name).ok()
}

pub fn ms_to_local_datetime(ms: i64) -> Option<DateTime> {
    Timestamp::from_millisecond(ms)
        .ok()
        .map(|ts| zone().to_datetime(ts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_and_repeated_hours_follow_fold_zero_semantics() {
        let tz = TimeZone::get("Europe/Chisinau").expect("Europe/Chisinau");
        // Moldova's spring transition skips 02:00-02:59 local; the pre-transition
        // offset is +02:00.
        let gap = Date::constant(2026, 3, 29).at(2, 30, 0, 0);
        assert_eq!(
            utc_from_local(&tz, gap),
            "2026-03-29T00:30:00Z".parse::<Timestamp>().expect("utc")
        );
        assert_eq!(offset_str(local_resolved_offset(&tz, gap)), "+02:00");

        let repeated = Date::constant(2026, 10, 25).at(2, 30, 0, 0);
        // fold=0 is the first (DST, +03:00) occurrence.
        assert_eq!(
            utc_from_local(&tz, repeated),
            "2026-10-24T23:30:00Z".parse::<Timestamp>().expect("utc")
        );
        assert_eq!(offset_str(local_resolved_offset(&tz, repeated)), "+03:00");
    }

    #[test]
    fn dst_transitions_for_negative_and_fixed_offsets() {
        let ny = TimeZone::get("America/New_York").expect("America/New_York");
        // 2026-03-08 02:00 EST (-05:00) springs forward to 03:00 EDT (-04:00).
        let ny_gap = Date::constant(2026, 3, 8).at(2, 30, 0, 0);
        assert_eq!(offset_str(local_resolved_offset(&ny, ny_gap)), "-05:00");
        assert_eq!(
            utc_from_local(&ny, ny_gap),
            "2026-03-08T07:30:00Z".parse::<Timestamp>().expect("utc")
        );

        // 2026-11-01 01:00-01:59 repeats; fold=0 is EDT (-04:00).
        let ny_fold = Date::constant(2026, 11, 1).at(1, 30, 0, 0);
        assert_eq!(offset_str(local_resolved_offset(&ny, ny_fold)), "-04:00");
        assert_eq!(
            utc_from_local(&ny, ny_fold),
            "2026-11-01T05:30:00Z".parse::<Timestamp>().expect("utc")
        );

        // Extreme positive and negative offsets.
        let kiritimati = TimeZone::get("Pacific/Kiritimati").expect("Pacific/Kiritimati");
        let pago = TimeZone::get("Pacific/Pago_Pago").expect("Pacific/Pago_Pago");
        let sample = Date::constant(2026, 7, 1).at(12, 0, 0, 0);
        assert_eq!(
            offset_str(local_resolved_offset(&kiritimati, sample)),
            "+14:00"
        );
        assert_eq!(offset_str(local_resolved_offset(&pago, sample)), "-11:00");
    }

    #[test]
    fn parse_date_rejects_multibyte_without_panicking() {
        assert_eq!(parse_date("2026-12-15"), Some(Date::constant(2026, 12, 15)));
        assert_eq!(parse_date("2026-12-1Привет"), None);
        assert_eq!(parse_date("Привет мир"), None);
    }

    #[test]
    fn format_iso_dt_honors_utc_and_local_conversion() {
        let dt = Date::constant(2026, 7, 1).at(12, 0, 0, 0);
        let utc_text = format_iso_dt(dt, true, false);
        assert_eq!(utc_text, "2026-07-01T12:00:00+00:00");
        let local_text = format_iso_dt(dt, false, true);
        assert_eq!(local_text, format_iso(Some(dt), false, true).expect("iso"));
        // UTC -> local conversion preserves the instant while emitting an explicit offset.
        let utc_to_local = format_iso_dt(dt, true, true);
        assert!(!utc_to_local.ends_with('Z'));
        assert!(utc_to_local.len() == 25);
    }

    #[test]
    fn parse_datetime_normalizes_offsets_to_utc() {
        assert_eq!(
            parse_datetime("2026-07-01T12:00:00+03:00"),
            Some(Date::constant(2026, 7, 1).at(9, 0, 0, 0))
        );
        assert_eq!(
            parse_datetime("2026-07-01T12:00:00-05:00"),
            Some(Date::constant(2026, 7, 1).at(17, 0, 0, 0))
        );
        assert_eq!(
            parse_datetime("2026-07-01 12:00:00+0300"),
            Some(Date::constant(2026, 7, 1).at(9, 0, 0, 0))
        );
        assert_eq!(
            parse_datetime("2026-07-01 12:00:00.123456+00"),
            Some(Date::constant(2026, 7, 1).at(12, 0, 0, 123_456_000))
        );
        assert_eq!(
            parse_datetime("2026-07-01T12:00:00Z"),
            Some(Date::constant(2026, 7, 1).at(12, 0, 0, 0))
        );
        assert_eq!(
            parse_datetime("2026-07-01T12:00:00"),
            Some(Date::constant(2026, 7, 1).at(12, 0, 0, 0))
        );
        assert_eq!(
            parse_datetime("2026-07-01"),
            Some(Date::constant(2026, 7, 1).at(0, 0, 0, 0))
        );
    }
}
