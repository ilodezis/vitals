//! Small numeric/JSON helpers shared across the environment modules.

use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::Timestamp;
use serde_json::Value;

/// Python 3.12+ builtin `sum()` over floats (Neumaier compensated summation),
/// with the positive-zero identity of an empty sum.
pub fn py_sum<I: Iterator<Item = f64>>(values: I) -> f64 {
    let mut sum = 0.0f64;
    let mut comp = 0.0f64;
    let mut any = false;
    for value in values {
        any = true;
        let next = sum + value;
        if sum.abs() >= value.abs() {
            comp += (sum - next) + value;
        } else {
            comp += (value - next) + sum;
        }
        sum = next;
    }
    if !any {
        return 0.0;
    }
    let total = sum + comp;
    if total == 0.0 {
        0.0
    } else {
        total
    }
}

/// Python's `round(value, digits)` semantics for the magnitudes used here:
/// correct decimal rounding with ties-to-even (matches CPython's dtoa-based
/// rounding much closer than multiplying and calling `round()`).
pub fn py_round(value: f64, digits: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let text = format!("{value:.digits$}");
    text.parse::<f64>().unwrap_or(value)
}

/// Python's `round(value)` / `int(round(value))`: banker's rounding to the
/// nearest integer.
pub fn py_round_int(value: f64) -> i64 {
    value.round_ties_even() as i64
}

/// Python's `round(value)` returning an f64 integer value.
pub fn py_round_int_f64(value: f64) -> f64 {
    value.round_ties_even()
}

/// Python `datetime.isoformat()` for an aware UTC datetime (`+00:00`, and
/// microseconds only when nonzero).
pub fn python_iso(dt: Timestamp) -> String {
    let naive = TimeZone::UTC.to_datetime(dt);
    let micros = naive.subsec_nanosecond() / 1_000;
    if micros == 0 {
        format!("{}+00:00", naive.strftime("%Y-%m-%dT%H:%M:%S"))
    } else {
        format!(
            "{}.{:06}+00:00",
            naive.strftime("%Y-%m-%dT%H:%M:%S"),
            micros
        )
    }
}

/// Parse an ISO datetime that carries `+00:00`/`Z` (or is naive, read as UTC).
pub fn parse_utc(text: &str) -> Option<Timestamp> {
    let trimmed = text.trim();
    if let Ok(ts) = trimmed.parse::<Timestamp>() {
        return Some(ts);
    }
    if let Ok(dt) = DateTime::strptime("%Y-%m-%dT%H:%M:%S%.f", trimmed) {
        return TimeZone::UTC.to_timestamp(dt).ok();
    }
    if let Ok(dt) = DateTime::strptime("%Y-%m-%d %H:%M:%S%.f", trimmed) {
        return TimeZone::UTC.to_timestamp(dt).ok();
    }
    DateTime::strptime("%Y-%m-%dT%H:%M", trimmed)
        .ok()
        .and_then(|dt| TimeZone::UTC.to_timestamp(dt).ok())
}

/// Python's `f"{value:g}"` for the small positive thresholds used in text.
pub fn py_g(value: f64) -> String {
    if !value.is_finite() {
        return format!("{value}");
    }
    if value == value.trunc() && value.abs() < 1e16 {
        format!("{}", value as i64)
    } else {
        format!("{}", value)
    }
}

/// Python `round(v)` as an integer, used for text formatting.
pub fn py_int(value: f64) -> i64 {
    py_round_int(value)
}

/// Python truthiness for a JSON value (`None`, false, 0, "", [], {} are false).
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py_sum_matches_compensated_python_sum_and_positive_zero() {
        let sum = py_sum([26.7, 26.7, 26.7, 26.6].into_iter());
        assert_eq!(sum, 106.7);
        assert_eq!(py_round(sum / 4.0, 2), 26.68);
        let empty = py_sum(std::iter::empty());
        assert_eq!(empty, 0.0);
        assert!(empty.is_sign_positive());
    }

    #[test]
    fn python_iso_emits_plus_zero_and_six_digit_micros_only_when_nonzero() {
        let whole = "2026-10-05T11:30:12Z".parse::<Timestamp>().unwrap();
        assert_eq!(python_iso(whole), "2026-10-05T11:30:12+00:00");

        let with_micros = "2026-10-05T11:30:12.000042Z".parse::<Timestamp>().unwrap();
        assert_eq!(python_iso(with_micros), "2026-10-05T11:30:12.000042+00:00");

        // Sub-microsecond nanos truncate to 0 -> omitted.
        let sub_us = Timestamp::new(whole.as_second(), 999).unwrap();
        assert_eq!(python_iso(sub_us), "2026-10-05T11:30:12+00:00");

        // Pre-epoch negative timestamp still formats positive fractional micros.
        let pre_epoch = "1969-12-31T23:59:59.250000Z".parse::<Timestamp>().unwrap();
        assert_eq!(python_iso(pre_epoch), "1969-12-31T23:59:59.250000+00:00");
    }

    #[test]
    fn parse_utc_accepts_offset_and_naive_forms() {
        let expected = "2026-10-05T12:00:00Z".parse::<Timestamp>().unwrap();
        assert_eq!(parse_utc("2026-10-05T12:00:00+00:00"), Some(expected));
        assert_eq!(parse_utc("2026-10-05T12:00:00Z"), Some(expected));
        assert_eq!(parse_utc("2026-10-05T15:00:00+03:00"), Some(expected));
        assert_eq!(parse_utc("2026-10-05T12:00:00"), Some(expected));
        assert_eq!(parse_utc("2026-10-05 12:00:00"), Some(expected));
        assert_eq!(parse_utc("2026-10-05T12:00"), Some(expected));
        assert_eq!(
            parse_utc("2026-10-05T12:00:00.123456"),
            Some("2026-10-05T12:00:00.123456Z".parse::<Timestamp>().unwrap())
        );
    }
}
