//! Shared argument parsing, routing, validation, module gating, and safe error
//! helpers used across MCP tool modules.

use jiff::civil::{Date, DateTime, Time};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_core::db::Conn;
use vitals_core::errors::CoreError;
use vitals_runtime::AppState;
use vitals_settings::{language_service, modules_service};

use crate::tools::ToolOutcome;

/// The owner's UI language, for text a tool stores rather than returns. Tool
/// output itself stays English.
pub(crate) async fn owner_language(conn: &mut Conn) -> String {
    language_service::read_language(conn, None).await
}

/// Default upper bound for list-returning tools.
pub(crate) const MAX_LIST_LIMIT: i64 = 500;
/// Upper bound for time-series style tools (environment, signals).
pub(crate) const MAX_SERIES_LIMIT: i64 = 1000;
/// Upper bound for history arrays embedded in single-record views.
pub(crate) const MAX_HISTORY_ITEMS: usize = 200;
/// Upper bound for `get_environment(view="alerts", hours=...)`.
pub(crate) const MAX_ALERT_HOURS: i64 = 24 * 90;

pub(crate) fn error_json(message: impl Into<String>) -> Value {
    json!({ "error": message.into() })
}

pub(crate) fn error_value(message: impl Into<String>) -> ToolOutcome {
    ToolOutcome::Value(error_json(message))
}

/// Format a JSON scalar safely for validation messages using single-quoted strings
/// for clean human-readable output in MCP error hints.
pub(crate) fn describe_value(value: &Value) -> String {
    match value {
        Value::String(s) => {
            if s.contains('\'') && !s.contains('"') {
                format!("\"{}\"", s.replace('\\', "\\\\"))
            } else {
                format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
            }
        }
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

/// Format a list of strings cleanly for validation messages.
pub(crate) fn describe_list(items: &[String]) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|s| describe_value(&Value::String(s.clone())))
        .collect();
    format!("[{}]", parts.join(", "))
}

/// Return a non-null field reference from a JSON object argument payload.
pub(crate) fn arg_value<'a>(args: &'a Value, key: &str) -> Option<&'a Value> {
    args.as_object()
        .and_then(|m| m.get(key))
        .filter(|v| !v.is_null())
}

pub(crate) fn arg_present(args: &Value, key: &str) -> bool {
    arg_value(args, key).is_some()
}

/// Strict integer parser: rejects booleans, strings, and fractional floats.
pub(crate) fn strict_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

/// Strict finite number parser: rejects booleans, strings, NaN, and Inf.
pub(crate) fn strict_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        _ => None,
    }
}

pub(crate) fn opt_str(args: &Value, key: &str) -> Result<Option<String>, ToolOutcome> {
    match arg_value(args, key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(ToolOutcome::validation(format!(
            "{key} must be a string, got {}",
            describe_value(other)
        ))),
    }
}

pub(crate) fn map_opt_str(
    map: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, ToolOutcome> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(ToolOutcome::validation(format!(
            "{key} must be a string, got {}",
            describe_value(other)
        ))),
    }
}

pub(crate) fn req_str(map: &Map<String, Value>, key: &str) -> Result<String, ToolOutcome> {
    match map.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(other) => Err(ToolOutcome::validation(format!(
            "{key} must be a string, got {}",
            describe_value(other)
        ))),
        None => Err(ToolOutcome::validation(format!("{key} is required"))),
    }
}

pub(crate) fn opt_i64(args: &Value, key: &str) -> Result<Option<i64>, ToolOutcome> {
    match arg_value(args, key) {
        None => Ok(None),
        Some(v) => strict_i64(v).map(Some).ok_or_else(|| {
            ToolOutcome::validation(format!(
                "{key} must be an integer, got {}",
                describe_value(v)
            ))
        }),
    }
}

pub(crate) fn map_opt_i64(map: &Map<String, Value>, key: &str) -> Result<Option<i64>, ToolOutcome> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => strict_i64(v).map(Some).ok_or_else(|| {
            ToolOutcome::validation(format!(
                "{key} must be an integer, got {}",
                describe_value(v)
            ))
        }),
    }
}

pub(crate) fn req_i64(map: &Map<String, Value>, key: &str) -> Result<i64, ToolOutcome> {
    match map.get(key) {
        Some(v) => strict_i64(v).ok_or_else(|| {
            ToolOutcome::validation(format!(
                "{key} must be an integer, got {}",
                describe_value(v)
            ))
        }),
        None => Err(ToolOutcome::validation(format!("{key} is required"))),
    }
}

pub(crate) fn opt_f64(args: &Value, key: &str) -> Result<Option<f64>, ToolOutcome> {
    match arg_value(args, key) {
        None => Ok(None),
        Some(v) => strict_f64(v).map(Some).ok_or_else(|| {
            ToolOutcome::validation(format!(
                "{key} must be a finite number, got {}",
                describe_value(v)
            ))
        }),
    }
}

pub(crate) fn map_opt_f64(map: &Map<String, Value>, key: &str) -> Result<Option<f64>, ToolOutcome> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => strict_f64(v).map(Some).ok_or_else(|| {
            ToolOutcome::validation(format!(
                "{key} must be a finite number, got {}",
                describe_value(v)
            ))
        }),
    }
}

pub(crate) fn req_f64(map: &Map<String, Value>, key: &str) -> Result<f64, ToolOutcome> {
    match map.get(key) {
        Some(v) => strict_f64(v).ok_or_else(|| {
            ToolOutcome::validation(format!(
                "{key} must be a finite number, got {}",
                describe_value(v)
            ))
        }),
        None => Err(ToolOutcome::validation(format!("{key} is required"))),
    }
}

pub(crate) fn opt_bool(args: &Value, key: &str) -> Result<Option<bool>, ToolOutcome> {
    match arg_value(args, key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(other) => Err(ToolOutcome::validation(format!(
            "{key} must be a boolean, got {}",
            describe_value(other)
        ))),
    }
}

pub(crate) fn map_opt_bool(
    map: &Map<String, Value>,
    key: &str,
    default: bool,
) -> Result<bool, ToolOutcome> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(other) => Err(ToolOutcome::validation(format!(
            "{key} must be a boolean, got {}",
            describe_value(other)
        ))),
    }
}

pub(crate) fn opt_str_list(args: &Value, key: &str) -> Result<Option<Vec<String>>, ToolOutcome> {
    match arg_value(args, key) {
        None => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    other => {
                        return Err(ToolOutcome::validation(format!(
                            "{key} must be a list of strings, got {}",
                            describe_value(other)
                        )))
                    }
                }
            }
            Ok(Some(out))
        }
        Some(other) => Err(ToolOutcome::validation(format!(
            "{key} must be a list of strings, got {}",
            describe_value(other)
        ))),
    }
}

/// Strictly parse a `YYYY-MM-DD` ASCII date string (10 bytes).
pub(crate) fn parse_iso_date_str(text: &str) -> Option<Date> {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return None;
    }
    Date::strptime("%Y-%m-%d", text).ok()
}

pub(crate) fn parse_date(
    value: Option<&Value>,
    default: Option<Date>,
    field: &str,
) -> Result<Option<Date>, ToolOutcome> {
    match value {
        None | Some(Value::Null) => Ok(default),
        Some(Value::String(s)) => parse_iso_date_str(s).map(Some).ok_or_else(|| {
            ToolOutcome::validation(format!(
                "{field} must be a YYYY-MM-DD date, got {}",
                describe_value(&Value::String(s.clone()))
            ))
        }),
        Some(other) => Err(ToolOutcome::validation(format!(
            "{field} must be a YYYY-MM-DD date, got {}",
            describe_value(other)
        ))),
    }
}

pub(crate) fn parse_time(value: Option<&Value>, field: &str) -> Result<Option<Time>, ToolOutcome> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Time::strptime("%H:%M", s)
            .or_else(|_| Time::strptime("%H:%M:%S", s))
            .or_else(|_| Time::strptime("%H:%M:%S%.f", s))
            .map(Some)
            .map_err(|_| {
                ToolOutcome::validation(format!(
                    "{field} must be an HH:MM time, got {}",
                    describe_value(&Value::String(s.clone()))
                ))
            }),
        Some(other) => Err(ToolOutcome::validation(format!(
            "{field} must be an HH:MM time, got {}",
            describe_value(other)
        ))),
    }
}

/// Validate a pagination `limit` strictly within `1..=max`.
pub(crate) fn parse_limit(
    value: Option<&Value>,
    default: i64,
    max: i64,
) -> Result<i64, ToolOutcome> {
    match value {
        None | Some(Value::Null) => Ok(default.clamp(1, max)),
        Some(v) => {
            let n = strict_i64(v).ok_or_else(|| {
                ToolOutcome::validation(format!(
                    "limit must be an integer, got {}",
                    describe_value(v)
                ))
            })?;
            if !(1..=max).contains(&n) {
                return Err(error_value(format!("limit must be between 1 and {max}")));
            }
            Ok(n)
        }
    }
}

pub(crate) fn choice_error(param: &str, value: &Value, options: &[&str]) -> Value {
    error_json(format!(
        "unknown {param} {} — use one of: {}",
        describe_value(value),
        options.join(", ")
    ))
}

pub(crate) fn build_given(args: &Value, keys: &[&str]) -> Map<String, Value> {
    let mut given = Map::new();
    for key in keys {
        if let Some(v) = arg_value(args, key) {
            given.insert((*key).to_string(), v.clone());
        }
    }
    given
}

pub(crate) fn given_except(args: &Value, skip: &str) -> Map<String, Value> {
    let mut given = Map::new();
    if let Some(obj) = args.as_object() {
        for (k, v) in obj {
            if k != skip && !v.is_null() {
                given.insert(k.clone(), v.clone());
            }
        }
    }
    given
}

pub(crate) fn check_route(
    label: &str,
    given: &Map<String, Value>,
    allowed: &[&str],
    required: &[&str],
) -> Result<(), ToolOutcome> {
    let mut unused: Vec<&str> = given
        .keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    unused.sort_unstable();
    if !unused.is_empty() {
        return Err(error_value(format!(
            "{label} does not take: {}",
            unused.join(", ")
        )));
    }
    let mut missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|k| !given.contains_key(*k))
        .collect();
    missing.sort_unstable();
    if !missing.is_empty() {
        return Err(error_value(format!(
            "{label} needs: {}",
            missing.join(", ")
        )));
    }
    Ok(())
}

/// Check whether a module is enabled using the DB directly (authoritative)
/// for write gates so stale caches never block a freshly re-enabled module.
pub(crate) async fn module_enabled(
    conn: &mut Conn,
    _state: &Arc<AppState>,
    key: &str,
) -> Result<bool, ToolOutcome> {
    let row = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            vitals_core::params![modules_service::SETTINGS_KEY],
        )
        .await
        .map_err(crate::tools::core_error_outcome)?;
    let raw = row
        .and_then(|r| {
            use vitals_core::db::DbRowHelpers;
            r.opt_json("value")
        })
        .unwrap_or(Value::Null);
    let enabled = modules_service::sanitize(&raw);
    Ok(enabled.get(key).copied().unwrap_or(false))
}

/// Check whether a module is enabled, acquiring a connection from `state`.
/// Uses DB-backed lookup (no stale Redis cache when tests or services toggle modules
/// directly on SQLite without invalidating a shared Redis handle).
pub(crate) async fn ensure_module_enabled(
    state: &Arc<AppState>,
    key: &str,
) -> Result<(), ToolOutcome> {
    let mut conn = state
        .db
        .acquire()
        .await
        .map_err(crate::tools::core_error_outcome)?;
    let enabled = modules_service::get_enabled_modules(&mut conn, None).await;
    if !enabled.get(key).copied().unwrap_or(false) {
        return Err(error_value(format!("module '{key}' is disabled")));
    }
    Ok(())
}

/// Arithmetic rounding without string formatting/parsing overhead.
pub(crate) fn round_dec(value: f64, decimals: u32) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let factor = 10_f64.powi(decimals as i32);
    let rounded = (value * factor).round() / factor;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

/// Format a float cleanly without trailing `.0` noise where possible.
pub(crate) fn fmt_num(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    if value.fract() == 0.0 && value.abs() < (i64::MAX as f64) {
        format!("{}", value as i64)
    } else {
        let s = format!("{value:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Safe resource error wrapper: never leaks SQL or internal paths.
pub(crate) fn resource_error(context: &str, err: CoreError) -> String {
    tracing::error!(context, %err, "MCP resource failed");
    "Vitals could not complete the operation.".to_string()
}

/// Format a naive timestamp as ISO without timezone offset (preserving microseconds).
pub(crate) fn iso_naive_dt(dt: DateTime) -> String {
    let base = dt.strftime("%Y-%m-%dT%H:%M:%S").to_string();
    let nanos = dt.subsec_nanosecond();
    if nanos != 0 {
        format!("{base}.{:06}", nanos / 1000)
    } else {
        base
    }
}

/// Safe wrapper to read the shared `notifications` + `prefs` + `week_template`
/// proactive state once for both `get_signals(view="proactive")` and
/// `get_settings(section="proactive")`.
pub(crate) async fn load_proactive_state(conn: &mut Conn, limit: i64) -> Result<Value, CoreError> {
    let enabled = vitals_settings::prefs::bot_enabled(conn).await?;
    let prefs = vitals_settings::prefs::get_prefs(conn).await?;
    let week_template = vitals_proactive::day_plan::get_week_template(conn).await?;
    let rows = conn
        .query_all(
            "SELECT * FROM notifications ORDER BY sent_at DESC LIMIT ?",
            vec![limit.into()],
        )
        .await?;
    let recent_notifications: Vec<Value> = rows
        .iter()
        .map(vitals_settings::notifications::serialize_notification)
        .collect();
    Ok(json!({
        "enabled": enabled,
        "prefs": prefs,
        "week_template": week_template,
        "recent_notifications": recent_notifications,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_parsers_reject_bool_string_and_fractional_float() {
        assert_eq!(strict_i64(&json!(42)), Some(42));
        assert_eq!(strict_i64(&json!(true)), None);
        assert_eq!(strict_i64(&json!("42")), None);
        assert_eq!(strict_i64(&json!(1.9)), None);
        assert_eq!(strict_f64(&json!(1.5)), Some(1.5));
        assert_eq!(strict_f64(&json!(false)), None);
        assert_eq!(strict_f64(&json!("1.5")), None);
    }

    #[test]
    fn parse_limit_rejects_negative_and_oversized_values() {
        assert_eq!(parse_limit(None, 100, MAX_LIST_LIMIT).unwrap(), 100);
        assert_eq!(
            parse_limit(Some(&json!(50)), 100, MAX_LIST_LIMIT).unwrap(),
            50
        );
        assert!(parse_limit(Some(&json!(0)), 100, MAX_LIST_LIMIT).is_err());
        assert!(parse_limit(Some(&json!(-1)), 100, MAX_LIST_LIMIT).is_err());
        assert!(parse_limit(Some(&json!(MAX_LIST_LIMIT + 1)), 100, MAX_LIST_LIMIT).is_err());
        assert!(parse_limit(Some(&json!(true)), 100, MAX_LIST_LIMIT).is_err());
    }

    #[test]
    fn parse_iso_date_str_requires_strict_ten_ascii_chars() {
        assert!(parse_iso_date_str("2026-07-05").is_some());
        assert!(parse_iso_date_str("2026-7-5").is_none());
        assert!(parse_iso_date_str("2026-02-30").is_none());
        assert!(parse_iso_date_str("2026-07-05T00:00:00").is_none());
    }

    #[test]
    fn parse_time_handles_hm_hms_and_fractional() {
        assert_eq!(
            parse_time(Some(&json!("08:30")), "t").unwrap(),
            Some(jiff::civil::time(8, 30, 0, 0))
        );
        assert_eq!(
            parse_time(Some(&json!("08:30:45")), "t").unwrap(),
            Some(jiff::civil::time(8, 30, 45, 0))
        );
        assert_eq!(
            parse_time(Some(&json!("08:30:45.123456")), "t").unwrap(),
            Some(jiff::civil::time(8, 30, 45, 123_456_000))
        );
        assert!(parse_time(Some(&json!("25:00")), "t").is_err());
        assert!(parse_time(Some(&json!("nope")), "t").is_err());
    }

    #[test]
    fn iso_naive_dt_preserves_microseconds_only_when_nonzero() {
        assert_eq!(
            iso_naive_dt(jiff::civil::datetime(2026, 3, 29, 2, 30, 0, 0)),
            "2026-03-29T02:30:00"
        );
        assert_eq!(
            iso_naive_dt(jiff::civil::datetime(2026, 3, 29, 2, 30, 5, 42_000)),
            "2026-03-29T02:30:05.000042"
        );
    }
}
