//! Shared parsing, validation, formatting, and error helpers for `/api/v1` routes.

use axum::http::StatusCode;
use jiff::civil::{Date, DateTime};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

use crate::api_errors::{invalid, ApiError, ApiResult};
use crate::http_util::json as json_response;

/// Format a naive datetime as ISO-8601 without timezone offset, preserving
/// fractional microseconds only when non-zero.
pub(super) fn iso_naive(dt: DateTime) -> String {
    let base = dt.strftime("%Y-%m-%dT%H:%M:%S").to_string();
    let nanos = dt.subsec_nanosecond();
    if nanos > 0 {
        let frac = format!("{nanos:09}");
        format!("{base}.{}", frac.trim_end_matches('0'))
    } else {
        base
    }
}

/// Round a finite float to `places` decimal places using ties-to-even without
/// formatting through strings.
pub(super) fn round_dec(value: f64, places: u32) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let scale = 10_f64.powi(places as i32);
    (value * scale).round_ties_even() / scale
}

/// Round a finite float to an integer using ties-to-even without string formatting.
pub(super) fn round_int(value: f64) -> i64 {
    if !value.is_finite() {
        return 0;
    }
    value.round_ties_even() as i64
}

pub(super) fn validation_error_at(loc: Vec<Value>, kind: &str, msg: impl Into<String>) -> ApiError {
    ApiError::from_response(json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": [{"type": kind, "loc": loc, "msg": msg.into()}]}),
    ))
}

pub(super) fn body_field_error(field: &str, kind: &str, msg: impl Into<String>) -> ApiError {
    validation_error_at(vec![json!("body"), json!(field)], kind, msg)
}

pub(super) fn path_id(raw: &str, name: &str) -> ApiResult<i64> {
    raw.trim().parse::<i64>().map_err(|_| {
        validation_error_at(
            vec![json!("path"), json!(name)],
            "int_parsing",
            "Input should be a valid integer",
        )
    })
}

pub(super) fn query_limit(q: &HashMap<String, String>, default: i64) -> ApiResult<i64> {
    match q.get("limit") {
        None => Ok(default),
        Some(raw) => raw.trim().parse::<i64>().map_err(|_| {
            validation_error_at(
                vec![json!("query"), json!("limit")],
                "int_parsing",
                "Input should be a valid integer",
            )
        }),
    }
}

pub(super) fn parse_iso_date(raw: &str) -> Option<Date> {
    if raw.len() != 10 || !raw.is_ascii() {
        return None;
    }
    Date::strptime("%Y-%m-%d", raw).ok()
}

pub(super) fn parse_body_date(raw: &str) -> ApiResult<Date> {
    parse_iso_date(raw).ok_or_else(|| invalid(format!("Invalid isoformat string: '{raw}'")))
}

/// Optional string field distinguishing omitted, explicit `null`, and string value.
pub(super) fn double_opt_str(
    obj: &Map<String, Value>,
    key: &str,
) -> ApiResult<Option<Option<String>>> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) => Ok(Some(Some(s.clone()))),
        Some(_) => Err(body_field_error(
            key,
            "string_type",
            "Input should be a valid string",
        )),
    }
}

/// Optional date field distinguishing omitted, explicit `null`, and date string.
#[allow(dead_code)]
pub(super) fn double_opt_date(
    obj: &Map<String, Value>,
    key: &str,
) -> ApiResult<Option<Option<Date>>> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) if s.is_empty() => Ok(Some(None)),
        Some(Value::String(s)) => parse_body_date(s).map(|d| Some(Some(d))),
        Some(_) => Err(body_field_error(
            key,
            "date_type",
            "Input should be a valid date",
        )),
    }
}
