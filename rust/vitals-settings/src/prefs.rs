//! Proactive settings — every knob the owner turns, in one ``app_settings`` row.
//!
//! One JSON row (``key='proactive'``), a sanitizer that projects arbitrary
//! stored data onto a field registry, and a getter that **never fails**. A
//! settings row edited into nonsense degrades to the defaults, not an outage.
//!
//! No Redis cache on purpose: a saved setting must apply immediately.
//!
//! Public API for other crates:
//! * [`get_prefs`] / [`set_prefs`] exchange a `serde_json::Value` object with the
//!   same keys and defaults as the Python `prefs` dict (`brief_time`,
//!   `evening_time`, `skincare_morning_time`, `skincare_evening_time`,
//!   `day_end`, `quiet_start`, `quiet_end`, `daily_budget`,
//!   `garmin_sync_hours`, `garmin_weight_export_minutes`,
//!   `garmin_weight_max_age_days`, `pulse_seconds`, `pulse_start_hour`,
//!   `pulse_end_hour`, `nudges` object, `weekly_digest_enabled`, `bot_enabled`).
//! * [`sanitize`] normalizes any stored JSON to that shape and clamps ranges.
//! * [`routine_today`] returns the routine day (yesterday until `day_end`).
//! * [`bot_enabled`] is the emergency switch.
//! * Time helpers [`as_time`], [`hhmm`], [`in_quiet_hours`].

use std::borrow::Borrow;
use std::sync::LazyLock;

use jiff::civil::{Date, DateTime, Time};
use serde_json::{Map, Value};
use vitals_core::db::Conn;
use vitals_core::timeutils::{day_of, now_local};
use vitals_core::CoreResult;

use crate::store;
use crate::util::{py_int, py_truthy};

pub const SETTINGS_KEY: &str = "proactive";

/// The module that gates the whole proactive layer. Off -> the bot says nothing.
pub const MODULE_KEY: &str = "signals";

// Nudge categories.
pub const CATEGORY_ACTIVITY: &str = "activity";
pub const CATEGORY_NUTRITION: &str = "nutrition";
pub const CATEGORY_DATA: &str = "data";
pub const CATEGORY_ENVIRONMENT: &str = "environment";
pub const CATEGORY_SKINCARE: &str = "skincare";

pub const NUDGE_CATEGORIES: &[&str] = &[
    CATEGORY_ACTIVITY,
    CATEGORY_NUTRITION,
    CATEGORY_DATA,
    CATEGORY_ENVIRONMENT,
    CATEGORY_SKINCARE,
];

// Hard bounds (the UI shows them, the sanitizer enforces them).
pub const BUDGET_RANGE: (i64, i64) = (1, 12);
pub const SYNC_HOURS_RANGE: (i64, i64) = (1, 24);
pub const WEIGHT_EXPORT_MINUTES_RANGE: (i64, i64) = (5, 1440);
pub const WEIGHT_MAX_AGE_DAYS_RANGE: (i64, i64) = (1, 30);
pub const PULSE_SECONDS_RANGE: (i64, i64) = (60, 3600);
/// The day may end past midnight, but never past 06:00.
pub const DAY_END_MAX: &str = "06:00";

// Scalar defaults, for callers that need one without loading the settings row.
pub const DEFAULT_BRIEF_TIME: &str = "11:00";
pub const DEFAULT_EVENING_TIME: &str = "23:45";
pub const DEFAULT_SKINCARE_MORNING_TIME: &str = "10:30";
pub const DEFAULT_SKINCARE_EVENING_TIME: &str = "22:30";
pub const DEFAULT_DAY_END: &str = "05:00";
pub const DEFAULT_QUIET_START: &str = "02:00";
pub const DEFAULT_QUIET_END: &str = "10:00";
pub const DEFAULT_DAILY_BUDGET: i64 = 4;
pub const DEFAULT_GARMIN_SYNC_HOURS: i64 = 6;
pub const DEFAULT_GARMIN_WEIGHT_EXPORT_MINUTES: i64 = 15;
pub const DEFAULT_GARMIN_WEIGHT_MAX_AGE_DAYS: i64 = 30;
pub const DEFAULT_PULSE_SECONDS: i64 = 900;
pub const DEFAULT_PULSE_START_HOUR: i64 = 8;
pub const DEFAULT_PULSE_END_HOUR: i64 = 24;
pub const DEFAULT_WEEKLY_DIGEST_ENABLED: bool = false;
pub const DEFAULT_BOT_ENABLED: bool = true;

fn defaults_value() -> Value {
    let mut nudges = Map::new();
    for c in NUDGE_CATEGORIES {
        nudges.insert((*c).to_string(), Value::Bool(true));
    }
    let mut map = Map::new();
    map.insert("brief_time".into(), DEFAULT_BRIEF_TIME.into());
    map.insert("evening_time".into(), DEFAULT_EVENING_TIME.into());
    map.insert(
        "skincare_morning_time".into(),
        DEFAULT_SKINCARE_MORNING_TIME.into(),
    );
    map.insert(
        "skincare_evening_time".into(),
        DEFAULT_SKINCARE_EVENING_TIME.into(),
    );
    map.insert("day_end".into(), DEFAULT_DAY_END.into());
    map.insert("quiet_start".into(), DEFAULT_QUIET_START.into());
    map.insert("quiet_end".into(), DEFAULT_QUIET_END.into());
    map.insert("daily_budget".into(), DEFAULT_DAILY_BUDGET.into());
    map.insert("garmin_sync_hours".into(), DEFAULT_GARMIN_SYNC_HOURS.into());
    map.insert(
        "garmin_weight_export_minutes".into(),
        DEFAULT_GARMIN_WEIGHT_EXPORT_MINUTES.into(),
    );
    map.insert(
        "garmin_weight_max_age_days".into(),
        DEFAULT_GARMIN_WEIGHT_MAX_AGE_DAYS.into(),
    );
    map.insert("pulse_seconds".into(), DEFAULT_PULSE_SECONDS.into());
    map.insert("pulse_start_hour".into(), DEFAULT_PULSE_START_HOUR.into());
    map.insert("pulse_end_hour".into(), DEFAULT_PULSE_END_HOUR.into());
    map.insert("nudges".into(), Value::Object(nudges));
    map.insert(
        "weekly_digest_enabled".into(),
        Value::Bool(DEFAULT_WEEKLY_DIGEST_ENABLED),
    );
    map.insert("bot_enabled".into(), Value::Bool(DEFAULT_BOT_ENABLED));
    Value::Object(map)
}

/// The default settings object (same keys/defaults as Python's ``DEFAULTS``).
pub static DEFAULT_PREFS: LazyLock<Value> = LazyLock::new(defaults_value);

/// Clone of [`DEFAULT_PREFS`].
pub fn defaults() -> Value {
    DEFAULT_PREFS.clone()
}

/// Accepts `"HH:MM"`, `"HH:MM:SS"` (fractional seconds ignored), or `"HHMM"`.
fn normalize_time_str(raw: &str) -> Option<String> {
    let parts: Vec<&str> = raw.split(':').collect();
    let (h, m) = match parts.as_slice() {
        [h, m] => (parse_u32(h)?, parse_u32(m)?),
        [h, m, s] => {
            let sec = s.split('.').next().unwrap_or("");
            let parsed_s = parse_u32(sec)?;
            if parsed_s > 59 {
                return None;
            }
            (parse_u32(h)?, parse_u32(m)?)
        }
        [four] if four.len() == 4 && four.chars().all(|c| c.is_ascii_digit()) => (
            four[..2].parse::<u32>().ok()?,
            four[2..].parse::<u32>().ok()?,
        ),
        _ => return None,
    };
    if h > 23 || m > 59 {
        return None;
    }
    Some(format!("{h:02}:{m:02}"))
}

fn parse_u32(s: &str) -> Option<u32> {
    if s.is_empty() || !s.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

fn time_or(raw: Option<&Value>, default: &str) -> String {
    raw.and_then(|v| v.as_str())
        .and_then(normalize_time_str)
        .unwrap_or_else(|| default.to_string())
}

fn int_clamped(raw: Option<&Value>, default: i64, low: i64, high: i64) -> i64 {
    let n = raw.and_then(py_int).unwrap_or(default);
    n.clamp(low, high)
}

fn parse_bool(raw: &Value, default: bool) -> bool {
    match raw {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(default),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" | "" => false,
            _ => default,
        },
        _ => py_truthy(raw),
    }
}

/// Arbitrary stored data -> a full, in-range settings object. Never fails.
pub fn sanitize(raw: impl Borrow<Value>) -> Value {
    let raw = raw.borrow();
    let empty = Map::new();
    let src = match raw {
        Value::Object(map) => map,
        _ => &empty,
    };
    let stored_nudges = match src.get("nudges") {
        Some(Value::Object(map)) => map,
        _ => &empty,
    };

    let pulse_raw = src
        .get("pulse_seconds")
        .cloned()
        .unwrap_or(Value::from(DEFAULT_PULSE_SECONDS));
    let pulse = match py_int(&pulse_raw) {
        Some(n) if n <= 0 => 0,
        Some(n) => n.clamp(PULSE_SECONDS_RANGE.0, PULSE_SECONDS_RANGE.1),
        None => DEFAULT_PULSE_SECONDS,
    };

    let start_hour = int_clamped(src.get("pulse_start_hour"), DEFAULT_PULSE_START_HOUR, 0, 23);
    let end_hour = int_clamped(src.get("pulse_end_hour"), DEFAULT_PULSE_END_HOUR, 1, 24);
    // An end at or before the start is a window the pulse could never run in —
    // widen it by an hour instead.
    let end_hour = end_hour.max(start_hour + 1);

    let day_end_candidate = time_or(src.get("day_end"), DEFAULT_DAY_END);
    let day_end = if day_end_candidate.as_str() > DAY_END_MAX {
        DAY_END_MAX.to_string()
    } else {
        day_end_candidate
    };

    let mut nudges = Map::new();
    for c in NUDGE_CATEGORIES {
        let enabled = stored_nudges
            .get(*c)
            .map(|v| parse_bool(v, true))
            .unwrap_or(true);
        nudges.insert((*c).to_string(), Value::Bool(enabled));
    }

    let weekly_digest = src
        .get("weekly_digest_enabled")
        .map(|v| parse_bool(v, DEFAULT_WEEKLY_DIGEST_ENABLED))
        .unwrap_or(DEFAULT_WEEKLY_DIGEST_ENABLED);
    let bot_enabled = src
        .get("bot_enabled")
        .map(|v| parse_bool(v, DEFAULT_BOT_ENABLED))
        .unwrap_or(DEFAULT_BOT_ENABLED);

    let mut out = Map::new();
    out.insert(
        "brief_time".into(),
        time_or(src.get("brief_time"), DEFAULT_BRIEF_TIME).into(),
    );
    out.insert(
        "evening_time".into(),
        time_or(src.get("evening_time"), DEFAULT_EVENING_TIME).into(),
    );
    out.insert(
        "skincare_morning_time".into(),
        time_or(
            src.get("skincare_morning_time"),
            DEFAULT_SKINCARE_MORNING_TIME,
        )
        .into(),
    );
    out.insert(
        "skincare_evening_time".into(),
        time_or(
            src.get("skincare_evening_time"),
            DEFAULT_SKINCARE_EVENING_TIME,
        )
        .into(),
    );
    out.insert("day_end".into(), day_end.into());
    out.insert(
        "quiet_start".into(),
        time_or(src.get("quiet_start"), DEFAULT_QUIET_START).into(),
    );
    out.insert(
        "quiet_end".into(),
        time_or(src.get("quiet_end"), DEFAULT_QUIET_END).into(),
    );
    out.insert(
        "daily_budget".into(),
        int_clamped(
            src.get("daily_budget"),
            DEFAULT_DAILY_BUDGET,
            BUDGET_RANGE.0,
            BUDGET_RANGE.1,
        )
        .into(),
    );
    out.insert(
        "garmin_sync_hours".into(),
        int_clamped(
            src.get("garmin_sync_hours"),
            DEFAULT_GARMIN_SYNC_HOURS,
            SYNC_HOURS_RANGE.0,
            SYNC_HOURS_RANGE.1,
        )
        .into(),
    );
    out.insert(
        "garmin_weight_export_minutes".into(),
        int_clamped(
            src.get("garmin_weight_export_minutes"),
            DEFAULT_GARMIN_WEIGHT_EXPORT_MINUTES,
            WEIGHT_EXPORT_MINUTES_RANGE.0,
            WEIGHT_EXPORT_MINUTES_RANGE.1,
        )
        .into(),
    );
    out.insert(
        "garmin_weight_max_age_days".into(),
        int_clamped(
            src.get("garmin_weight_max_age_days"),
            DEFAULT_GARMIN_WEIGHT_MAX_AGE_DAYS,
            WEIGHT_MAX_AGE_DAYS_RANGE.0,
            WEIGHT_MAX_AGE_DAYS_RANGE.1,
        )
        .into(),
    );
    out.insert("pulse_seconds".into(), pulse.into());
    out.insert("pulse_start_hour".into(), start_hour.into());
    out.insert("pulse_end_hour".into(), end_hour.into());
    out.insert("nudges".into(), Value::Object(nudges));
    out.insert("weekly_digest_enabled".into(), Value::Bool(weekly_digest));
    out.insert("bot_enabled".into(), Value::Bool(bot_enabled));
    Value::Object(out)
}

/// ``"23:45"`` -> `(23, 45)`, for a scheduler cron trigger (`None` if invalid).
pub fn hhmm(value: &str) -> Option<(u32, u32)> {
    as_time(value).map(|t| (t.hour() as u32, t.minute() as u32))
}

/// Parse a stored ``HH:MM`` string to a time (`None` if invalid).
pub fn as_time(value: &str) -> Option<Time> {
    vitals_core::timeutils::parse_time(value)
}

/// Is `at` inside the quiet window? Handles a window that wraps midnight.
pub fn in_quiet_hours(at: Time, start: Time, end: Time) -> bool {
    if start == end {
        return false;
    }
    if start < end {
        start <= at && at < end
    } else {
        at >= start || at < end
    }
}

/// The stored settings, or the defaults. Never fails (returns `Ok` always;
/// the `Result` keeps the service-call signature uniform).
pub async fn get_prefs(conn: &mut Conn) -> CoreResult<Value> {
    match store::read_json(conn, SETTINGS_KEY).await {
        Ok(value) => Ok(sanitize(value.unwrap_or(Value::Null))),
        Err(e) => {
            tracing::warn!("proactive prefs: DB read failed; using defaults: {e}");
            Ok(sanitize(Value::Null))
        }
    }
}

/// Store the settings (sanitized). The caller owns the transaction/commit.
pub async fn set_prefs(conn: &mut Conn, raw: impl Borrow<Value>) -> CoreResult<Value> {
    let clean = sanitize(raw);
    store::write_json(conn, SETTINGS_KEY, &clean).await?;
    Ok(clean)
}

/// The day the owner's routines are on right now — yesterday until ``day_end``
/// has passed. Never fails (falls back to defaults).
pub async fn routine_today(conn: &mut Conn, now: Option<DateTime>) -> CoreResult<Date> {
    let moment = now.unwrap_or_else(now_local);
    match vitals_core::conflict_registrations::owner_day_at(conn, moment).await {
        Ok(d) => Ok(d),
        Err(e) => {
            tracing::warn!("proactive prefs: DB read failed; using defaults: {e}");
            Ok(day_of(
                moment,
                Time::constant(
                    vitals_core::conflict_registrations::DEFAULT_DAY_END_HOUR,
                    0,
                    0,
                    0,
                ),
            ))
        }
    }
}

/// Is the proactive layer switched on at all (the emergency switch)?
pub async fn bot_enabled(conn: &mut Conn) -> CoreResult<bool> {
    let settings = get_prefs(conn).await?;
    Ok(settings
        .get("bot_enabled")
        .map(|v| parse_bool(v, DEFAULT_BOT_ENABLED))
        .unwrap_or(DEFAULT_BOT_ENABLED))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sanitize_parses_string_booleans_accurately() {
        let off = sanitize(json!({
            "weekly_digest_enabled": "false",
            "bot_enabled": "0",
            "nudges": {"activity": "no", "nutrition": "off"}
        }));
        assert_eq!(off["weekly_digest_enabled"], json!(false));
        assert_eq!(off["bot_enabled"], json!(false));
        assert_eq!(off["nudges"]["activity"], json!(false));
        assert_eq!(off["nudges"]["nutrition"], json!(false));

        let on = sanitize(json!({
            "weekly_digest_enabled": "true",
            "bot_enabled": "1",
            "nudges": {"activity": "yes", "nutrition": "on"}
        }));
        assert_eq!(on["weekly_digest_enabled"], json!(true));
        assert_eq!(on["bot_enabled"], json!(true));
        assert_eq!(on["nudges"]["activity"], json!(true));
        assert_eq!(on["nudges"]["nutrition"], json!(true));
    }
}
