//! Thresholds and alert switches for the environment module.
//!
//! One `app_settings` row (`environment_prefs`), sanitized the way
//! `proactive.prefs` is: a hand-editable JSON blob is a trust boundary, so any
//! stored value is projected onto a field registry with hard bounds and a safe
//! fallback, and the getter **never fails** — a settings row edited into
//! nonsense degrades to the defaults instead of taking a screen or a job down.

use jiff::civil::Time;
use serde_json::{json, Map, Value};
use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_core::timeutils::db_now;
use vitals_core::{params, CoreResult};

use crate::util::py_round;

pub const SETTINGS_KEY: &str = "environment_prefs"; // app_settings.key
pub const MODULE_KEY: &str = "environment";

pub const CO2_RANGE: (i64, i64) = (400, 5000);
pub const TEMP_RANGE: (f64, f64) = (-10.0, 45.0);
pub const RH_RANGE: (f64, f64) = (0.0, 100.0);

pub const DEFAULT_NIGHT_START: &str = "00:00";
pub const DEFAULT_NIGHT_END: &str = "12:00";

#[derive(Debug, Clone, PartialEq)]
pub struct EnvSettings {
    // CO2 zones: good < co2_ok_max <= ok < co2_warn <= warn < co2_bad <= bad.
    pub co2_ok_max: i64,
    pub co2_warn: i64,
    pub co2_bad: i64,
    // Comfort range by day; the alert rules fire one degree beyond it.
    pub temp_day_min: f64,
    pub temp_day_max: f64,
    // Range for sleeping — drawn on the night layer and used by the brief,
    // never by an alert.
    pub temp_sleep_min: f64,
    pub temp_sleep_max: f64,
    // Humidity: the comfort band, and the wider band outside which an alert fires.
    pub rh_min: f64,
    pub rh_max: f64,
    pub rh_alert_low: f64,
    pub rh_alert_high: f64,
    // What "the night" means as a summary window: the date is the day you wake up.
    pub night_start: String,
    pub night_end: String,
    pub alerts_enabled: bool,
    pub alert_telegram: bool,
}

impl Default for EnvSettings {
    fn default() -> Self {
        Self {
            co2_ok_max: 800,
            co2_warn: 1000,
            co2_bad: 1400,
            temp_day_min: 18.0,
            temp_day_max: 26.0,
            temp_sleep_min: 17.0,
            temp_sleep_max: 20.0,
            rh_min: 35.0,
            rh_max: 60.0,
            rh_alert_low: 30.0,
            rh_alert_high: 70.0,
            night_start: DEFAULT_NIGHT_START.to_string(),
            night_end: DEFAULT_NIGHT_END.to_string(),
            alerts_enabled: true,
            alert_telegram: true,
        }
    }
}

impl EnvSettings {
    /// The numbers a chart draws as lines (no switches, no night window).
    pub fn thresholds_dict(&self) -> Value {
        let mut map = Map::new();
        map.insert("co2_good_max".into(), json!(self.co2_ok_max));
        map.insert("co2_ok_max".into(), json!(self.co2_ok_max));
        map.insert("co2_warn".into(), json!(self.co2_warn));
        map.insert("co2_bad".into(), json!(self.co2_bad));
        map.insert("temp_day_min".into(), json!(self.temp_day_min));
        map.insert("temp_day_max".into(), json!(self.temp_day_max));
        map.insert("temp_sleep_min".into(), json!(self.temp_sleep_min));
        map.insert("temp_sleep_max".into(), json!(self.temp_sleep_max));
        map.insert("rh_min".into(), json!(self.rh_min));
        map.insert("rh_max".into(), json!(self.rh_max));
        map.insert("rh_alert_low".into(), json!(self.rh_alert_low));
        map.insert("rh_alert_high".into(), json!(self.rh_alert_high));
        Value::Object(map)
    }

    pub fn to_dict(&self) -> Value {
        let mut map = Map::new();
        if let Value::Object(thresholds) = self.thresholds_dict() {
            for (key, value) in thresholds {
                map.insert(key, value);
            }
        }
        map.insert(
            "night_window".into(),
            json!({"start": self.night_start, "end": self.night_end}),
        );
        map.insert("alerts_enabled".into(), json!(self.alerts_enabled));
        map.insert("alert_telegram".into(), json!(self.alert_telegram));
        Value::Object(map)
    }

    pub fn night_times(&self) -> (Time, Time) {
        (
            parse_hhmm(&self.night_start).unwrap_or(Time::MIN),
            parse_hhmm(&self.night_end).unwrap_or(Time::MIN),
        )
    }
}

pub fn defaults() -> EnvSettings {
    EnvSettings::default()
}

// ── Sanitizing ────────────────────────────────────────────────────────────────

fn number(raw: Option<&Value>, default: f64) -> f64 {
    let parsed = match raw {
        None | Some(Value::Null) => return default,
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::Bool(flag)) => Some(if *flag { 1.0 } else { 0.0 }),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    match parsed {
        Some(value) if !value.is_nan() => value,
        _ => default,
    }
}

fn clamp_number(raw: Option<&Value>, default: f64, low: f64, high: f64) -> f64 {
    let value = number(raw, default);
    value.max(low).min(high)
}

/// Parse the `HH:MM` shapes Python's `time.fromisoformat` accepts for our
/// stored values.
pub fn parse_hhmm(raw: &str) -> Option<Time> {
    let text = raw.trim();
    // Optional seconds and fractional part, dot separator.
    let (main, fraction) = match text.split_once('.') {
        Some((main, frac)) => (main, Some(frac)),
        None => (text, None),
    };
    let parts: Vec<&str> = main.split(':').collect();
    let (h, m, s) = match parts.as_slice() {
        [h, m] => (parse_i8(h)?, parse_i8(m)?, 0),
        [h, m, s] => (parse_i8(h)?, parse_i8(m)?, parse_i8(s)?),
        [_] if main.len() == 4 && main.chars().all(|c| c.is_ascii_digit()) => (
            main[..2].parse::<i8>().ok()?,
            main[2..].parse::<i8>().ok()?,
            0,
        ),
        _ => return None,
    };
    if let Some(frac) = fraction {
        if frac.is_empty() || !frac.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
    }
    Time::new(h, m, s, 0).ok()
}

fn parse_i8(raw: &str) -> Option<i8> {
    if raw.is_empty() || !raw.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    raw.parse::<i8>().ok()
}

/// Python `str(raw)` for the JSON shapes that can reach a stored setting.
fn py_str(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => {
            if *flag {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(Value::Number(number)) => {
            if let Some(int) = number.as_i64() {
                int.to_string()
            } else {
                number.to_string()
            }
        }
        Some(other) => other.to_string(),
    }
}

fn hhmm(raw: Option<&Value>, default: &str) -> String {
    match parse_hhmm(&py_str(raw)) {
        Some(time) => time.strftime("%H:%M").to_string(),
        None => default.to_string(),
    }
}

fn strict_bool(raw: Option<&Value>, default: bool) -> bool {
    match raw {
        Some(Value::Bool(flag)) => *flag,
        _ => default,
    }
}

fn night_window(src: &Map<String, Value>) -> (String, String) {
    let (start, end) = match src.get("night_window") {
        Some(Value::Object(window)) => (
            hhmm(window.get("start"), DEFAULT_NIGHT_START),
            hhmm(window.get("end"), DEFAULT_NIGHT_END),
        ),
        _ => (
            DEFAULT_NIGHT_START.to_string(),
            DEFAULT_NIGHT_END.to_string(),
        ),
    };
    // An empty window is a summary that never has any data in it.
    if start == end {
        return (
            DEFAULT_NIGHT_START.to_string(),
            DEFAULT_NIGHT_END.to_string(),
        );
    }
    (start, end)
}

/// Arbitrary stored data -> a full, in-range `EnvSettings`. Never fails.
pub fn sanitize(raw: &Value) -> EnvSettings {
    let empty = Map::new();
    let src = match raw {
        Value::Object(map) => map,
        _ => &empty,
    };
    let d = EnvSettings::default();

    let co2_ok = clamp_number(
        src.get("co2_ok_max"),
        d.co2_ok_max as f64,
        CO2_RANGE.0 as f64,
        CO2_RANGE.1 as f64,
    ) as i64;
    let co2_warn = clamp_number(
        src.get("co2_warn"),
        d.co2_warn as f64,
        CO2_RANGE.0 as f64,
        CO2_RANGE.1 as f64,
    ) as i64;
    let co2_bad = clamp_number(
        src.get("co2_bad"),
        d.co2_bad as f64,
        CO2_RANGE.0 as f64,
        CO2_RANGE.1 as f64,
    ) as i64;
    // The zones must stay ordered or a reading could be "bad" and "good" at once.
    let co2_warn = co2_warn.max(co2_ok + 1);
    let co2_bad = co2_bad.max(co2_warn + 1);

    let pair = |low_key: &str, high_key: &str, low_d: f64, high_d: f64, bounds: (f64, f64)| {
        let mut low = clamp_number(src.get(low_key), low_d, bounds.0, bounds.1);
        let mut high = clamp_number(src.get(high_key), high_d, bounds.0, bounds.1);
        if high <= low {
            // A band with no width can never hold a reading.
            high = bounds.1.min(low + 1.0);
            low = low.min(high - 1.0);
        }
        (py_round(low, 1), py_round(high, 1))
    };

    let (temp_day_min, temp_day_max) = pair(
        "temp_day_min",
        "temp_day_max",
        d.temp_day_min,
        d.temp_day_max,
        TEMP_RANGE,
    );
    let (temp_sleep_min, temp_sleep_max) = pair(
        "temp_sleep_min",
        "temp_sleep_max",
        d.temp_sleep_min,
        d.temp_sleep_max,
        TEMP_RANGE,
    );
    let (rh_min, rh_max) = pair("rh_min", "rh_max", d.rh_min, d.rh_max, RH_RANGE);
    let (rh_alert_low, rh_alert_high) = pair(
        "rh_alert_low",
        "rh_alert_high",
        d.rh_alert_low,
        d.rh_alert_high,
        RH_RANGE,
    );
    let (night_start, night_end) = night_window(src);

    EnvSettings {
        co2_ok_max: co2_ok,
        co2_warn,
        co2_bad,
        temp_day_min,
        temp_day_max,
        temp_sleep_min,
        temp_sleep_max,
        rh_min,
        rh_max,
        rh_alert_low,
        rh_alert_high,
        night_start,
        night_end,
        alerts_enabled: strict_bool(src.get("alerts_enabled"), d.alerts_enabled),
        alert_telegram: strict_bool(src.get("alert_telegram"), d.alert_telegram),
    }
}

// ── Storage ───────────────────────────────────────────────────────────────────

/// The stored settings, or the defaults. Never fails (a DB read error is logged
/// and degrades to defaults).
pub async fn get_settings(conn: &mut Conn) -> EnvSettings {
    match conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            params![SETTINGS_KEY],
        )
        .await
    {
        Ok(Some(row)) => sanitize(&row.opt_json("value").unwrap_or(Value::Null)),
        Ok(None) => EnvSettings::default(),
        Err(err) => {
            tracing::warn!("environment settings: DB read failed; using defaults: {err}");
            EnvSettings::default()
        }
    }
}

/// Merge `patch` onto the stored settings, sanitize, store. Flushes; the caller
/// commits.
///
/// A patch is partial: omitted fields keep their stored value. `night_window`
/// may itself be partial (just `start`).
pub async fn set_settings(conn: &mut Conn, patch: &Value) -> CoreResult<EnvSettings> {
    let existing = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            params![SETTINGS_KEY],
        )
        .await?
        .and_then(|row| row.opt_json("value"));
    let current = sanitize(existing.as_ref().unwrap_or(&Value::Null)).to_dict();

    let mut merged = match current.clone() {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    if let Value::Object(patch_map) = patch {
        for (key, value) in patch_map {
            if key == "night_window" {
                if let (Some(Value::Object(current_window)), Value::Object(patch_window)) =
                    (merged.get(key).cloned(), value)
                {
                    let mut window = current_window;
                    for (k, v) in patch_window {
                        window.insert(k.clone(), v.clone());
                    }
                    merged.insert("night_window".into(), Value::Object(window));
                } else if merged.contains_key(key) {
                    merged.insert(key.clone(), value.clone());
                }
            } else if merged.contains_key(key) {
                merged.insert(key.clone(), value.clone());
            }
        }
    }
    let clean = sanitize(&Value::Object(merged));

    let now = db_now();
    let encoded = clean.to_dict();
    conn.execute(
        "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, ?, ?) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
        vec![
            SETTINGS_KEY.into(),
            SqlVal::Json(encoded),
            now.into(),
            now.into(),
        ],
    )
    .await?;
    Ok(clean)
}

/// A copy with fields replaced — for tests and what-if reads.
pub fn with_overrides(settings: &EnvSettings, changes: &Value) -> EnvSettings {
    let mut base = match settings.to_dict() {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    if let Value::Object(changes) = changes {
        for (key, value) in changes {
            base.insert(key.clone(), value.clone());
        }
    }
    sanitize(&Value::Object(base))
}
