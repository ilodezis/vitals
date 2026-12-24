//! Small shared helpers for the platform services: half-even rounding,
//! `app_settings` JSON storage, and terse JSON row building.

use jiff::civil::{Date, DateTime, Time};
use serde_json::{Map, Value};
use vitals_core::db::{upsert_setting, Conn, DbRowHelpers};
use vitals_core::{params, CoreResult};

/// Round to `decimals` places using half-even rounding without string
/// allocation.
pub fn round_to(value: f64, decimals: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let factor = 10_f64.powi(decimals.min(12) as i32);
    let rounded = (value * factor).round_ties_even() / factor;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

/// Half-even rounding to an integer.
pub fn py_round_int(value: f64) -> i64 {
    if !value.is_finite() {
        return 0;
    }
    value.round_ties_even() as i64
}

/// `86.0 -> 86`, `86.13 -> 86.1` — no trailing-zero noise.
pub fn num_text(value: f64) -> String {
    fmt_g(round_to(value, 1))
}

/// Compact `g`-style formatting (up to 6 significant digits).
pub fn fmt_g(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    let sign = if value < 0.0 { "-" } else { "" };
    let abs = value.abs();
    let sci = format!("{abs:.5e}");
    let Some((mantissa, exp_str)) = sci.split_once('e') else {
        return format!("{value}");
    };
    let exp: i32 = exp_str.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let trimmed = digits.trim_end_matches('0');
    let digits = if trimmed.is_empty() { "0" } else { trimmed };
    if !(-4..6).contains(&exp) {
        let mut m = digits.to_string();
        if m.len() > 1 {
            m.insert(1, '.');
        }
        let exp_sign = if exp < 0 { "-" } else { "+" };
        return format!("{sign}{m}e{exp_sign}{:02}", exp.abs());
    }
    let mut out = String::new();
    if exp >= 0 {
        let pos = (exp + 1) as usize;
        if pos >= digits.len() {
            out.push_str(digits);
            out.push_str(&"0".repeat(pos - digits.len()));
        } else {
            out.push_str(&digits[..pos]);
            out.push('.');
            out.push_str(&digits[pos..]);
        }
    } else {
        out.push_str("0.");
        out.push_str(&"0".repeat((-exp - 1) as usize));
        out.push_str(digits);
    }
    format!("{sign}{out}")
}

/// Truthiness check for loosely typed JSON values stored in `app_settings`.
pub fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub fn date_str(d: Date) -> String {
    d.strftime("%Y-%m-%d").to_string()
}

/// ISO-8601 datetime string keeping fractional seconds when non-zero.
pub fn datetime_iso(dt: DateTime) -> String {
    let mut text = dt.strftime("%Y-%m-%dT%H:%M:%S").to_string();
    let nanos = dt.subsec_nanosecond();
    if nanos > 0 {
        let frac = format!("{nanos:09}");
        let frac = frac.trim_end_matches('0');
        text.push('.');
        text.push_str(frac);
    }
    text
}

/// ISO-8601 datetime string truncated to seconds.
pub fn datetime_iso_seconds(dt: DateTime) -> String {
    dt.strftime("%Y-%m-%dT%H:%M:%S").to_string()
}

/// ISO-8601 datetime string truncated to minutes.
pub fn datetime_iso_minutes(dt: DateTime) -> String {
    dt.strftime("%Y-%m-%dT%H:%M").to_string()
}

pub fn time_iso(t: Time) -> String {
    t.strftime("%H:%M:%S").to_string()
}

/// Drop `null` and empty-string fields from a JSON object.
pub fn compact(map: Map<String, Value>) -> Value {
    let mut out = Map::new();
    for (k, v) in map {
        if v.is_null() {
            continue;
        }
        if let Value::String(s) = &v {
            if s.is_empty() {
                continue;
            }
        }
        out.insert(k, v);
    }
    Value::Object(out)
}

/// Parse a finite `f64` from a JSON number or numeric string (booleans rejected).
pub fn as_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

/// Parse an `i64` from a JSON number or numeric string (booleans rejected).
pub fn json_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|v| v.is_finite()).map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok().or_else(|| {
            s.trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .map(|f| f as i64)
        }),
        _ => None,
    }
}

// ── app_settings JSON storage ────────────────────────────────────────────────

/// Read the decoded JSON value for `key` (`None` when no row exists).
pub async fn read_setting(conn: &mut Conn, key: &str) -> CoreResult<Option<Value>> {
    let row = conn
        .query_one("SELECT value FROM app_settings WHERE key = ?", params![key])
        .await?;
    Ok(row.and_then(|r| r.opt_json("value")))
}

/// Same as [`read_setting`], taking a row lock on Postgres so read-modify-write
/// callers serialize while their transaction stays open.
pub async fn read_setting_for_update(conn: &mut Conn, key: &str) -> CoreResult<Option<Value>> {
    conn.begin().await?;
    let sql = if conn.is_postgres() {
        "SELECT value FROM app_settings WHERE key = ? FOR UPDATE"
    } else {
        "SELECT value FROM app_settings WHERE key = ?"
    };
    let row = conn.query_one(sql, params![key]).await?;
    Ok(row.and_then(|r| r.opt_json("value")))
}

/// Insert or update the JSON `value` of an `app_settings` row.
pub async fn write_setting(conn: &mut Conn, key: &str, value: &Value) -> CoreResult<()> {
    upsert_setting(conn, key, value).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::{date, datetime, time};

    #[test]
    fn temporal_formatting_matches_legacy_contract() {
        assert_eq!(date_str(date(2026, 3, 29)), "2026-03-29");
        assert_eq!(time_iso(time(7, 5, 9, 500_000_000)), "07:05:09");
        assert_eq!(
            datetime_iso(datetime(2026, 3, 29, 2, 30, 0, 0)),
            "2026-03-29T02:30:00"
        );
        assert_eq!(
            datetime_iso(datetime(2026, 3, 29, 2, 30, 0, 123_000_000)),
            "2026-03-29T02:30:00.123"
        );
        assert_eq!(
            datetime_iso(datetime(2026, 3, 29, 2, 30, 0, 1_000)),
            "2026-03-29T02:30:00.000001"
        );
        assert_eq!(
            datetime_iso_seconds(datetime(2026, 3, 29, 2, 30, 45, 999_000_000)),
            "2026-03-29T02:30:45"
        );
        assert_eq!(
            datetime_iso_minutes(datetime(2026, 3, 29, 2, 30, 45, 0)),
            "2026-03-29T02:30"
        );
    }
}
