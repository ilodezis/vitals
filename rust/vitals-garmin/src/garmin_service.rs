//! Garmin activity & recovery service.
//!
//! Pure normalization helpers are public and unit-testable; DB service
//! functions take `&mut Conn` and never own a global session. Garmin API calls
//! go through the [`GarminApi`] / [`GarminWeightApi`] traits so tests can
//! inject a fake client.

use crate::garmin_weight_service;
use crate::models::*;
use crate::redis_lock::SchedulerLock;
use async_trait::async_trait;
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::{Offset, TimeZone};
use jiff::{Timestamp, ToSpan};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use vitals_core::alerts_service;
use vitals_core::db::{Conn, Db, DbRow, DbRowHelpers, SqlVal};
use vitals_core::enums::Severity;
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::i18n;
use vitals_core::raw_payload_service;
use vitals_core::timeutils::{
    db_now, local_naive_to_utc, now_local, to_local_naive, to_local_naive_from_naive,
};
use vitals_runtime::RedisHandle;

// ── Constants ────────────────────────────────────────────────────────────────
pub const AUTH_ALERT_KEY: &str = "garmin.auth";
pub const TOKEN_ALERT_KEY: &str = "garmin.token_cache";
pub const METRIC_ALERT_KEY: &str = "garmin.metric_failing";
pub const METRIC_FAILURE_STREAK: i64 = 3;
pub const METRIC_FAILURES_SETTING: &str = "garmin.metric_failures";

pub const PULL_LOCK_ID: &str = "garmin";
pub const PULL_LOCK_TTL: u64 = 1800;
pub const SYNC_BUSY: &str = "busy";

pub const SLEEP_SCORE_FLOOR: f64 = 60.0;
pub const BODY_BATTERY_FLOOR: f64 = 40.0;
pub const SPO2_FLOOR: f64 = 90.0;
/// Minutes of a night below [`SPO2_FLOOR`] that make it worth a remark. A few
/// stray wrist readings add up to 3–4 minutes; a real dip runs to 25 and more.
pub const SPO2_LOW_MINUTES: f64 = 15.0;
/// Longest stretch one SpO2 sample speaks for; a wider gap is missing data.
const SPO2_SAMPLE_MAX_MINUTES: f64 = 2.0;

pub const NORM_WINDOW_DAYS: i64 = 60;
pub const NORM_MIN_DAYS: usize = 14;

pub const NORM_METRICS: &[(&str, &str, i64)] = &[
    ("sleep", "sleep_score", 1),
    ("hrv", "hrv_avg", 1),
    ("rhr", "resting_hr", -1),
    ("stress", "avg_stress", -1),
    ("steps", "steps", 1),
    ("bb", "body_battery_high", 1),
];

// ── Error / client trait ─────────────────────────────────────────────────────
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GarminError {
    NotConfigured(String),
    Auth(String),
    /// Transient token refresh failure (timeout/5xx). Never raises the auth alert.
    TransientAuth(String),
    MfaRequired(String),
    LoginThrottled(String),
    /// Another worker holds the distributed login lock. Distinct from lockout.
    LoginInProgress(String),
    Upstream(String),
}

impl std::fmt::Display for GarminError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GarminError::NotConfigured(m) => write!(f, "GarminNotConfigured: {m}"),
            GarminError::Auth(m) => write!(f, "GarminAuthError: {m}"),
            GarminError::TransientAuth(m) => write!(f, "GarminTransientAuthError: {m}"),
            GarminError::MfaRequired(m) => write!(f, "GarminMFARequired: {m}"),
            GarminError::LoginThrottled(m) => write!(f, "GarminLoginThrottled: {m}"),
            GarminError::LoginInProgress(m) => write!(f, "GarminLoginInProgress: {m}"),
            GarminError::Upstream(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for GarminError {}

impl GarminError {
    pub fn is_auth(&self) -> bool {
        matches!(
            self,
            GarminError::Auth(_) | GarminError::MfaRequired(_) | GarminError::LoginThrottled(_)
        )
    }
    pub fn message(&self) -> &str {
        match self {
            GarminError::NotConfigured(m)
            | GarminError::Auth(m)
            | GarminError::TransientAuth(m)
            | GarminError::MfaRequired(m)
            | GarminError::LoginThrottled(m)
            | GarminError::LoginInProgress(m)
            | GarminError::Upstream(m) => m,
        }
    }
}

impl From<GarminError> for CoreError {
    fn from(e: GarminError) -> Self {
        CoreError::Internal(e.to_string())
    }
}

/// Weight-write subset of the Garmin client (used by `garmin_weight_service`).
#[async_trait]
pub trait GarminWeightApi: Send + Sync {
    fn is_configured(&self) -> bool;
    fn token_warnings(&self) -> Vec<String> {
        Vec::new()
    }
    async fn fetch_daily_weigh_ins(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn add_weigh_in(
        &self,
        weight_kg: f64,
        measured_at: DateTime,
    ) -> Result<Value, GarminError>;
    async fn delete_weigh_in(&self, sample_pk: &str, on_date: Date) -> Result<Value, GarminError>;
}

/// Full Garmin read client used by sync / pulse.
#[async_trait]
pub trait GarminApi: GarminWeightApi {
    async fn fetch_daily(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_summary(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_activities(&self, start: Date, end: Date) -> Result<Vec<Value>, GarminError>;
    async fn fetch_activity_details(&self, activity_id: &Value) -> Result<Value, GarminError>;
}

// ── Pure extraction helpers ──────────────────────────────────────────────────
/// Walk nested object keys, tolerating missing keys / non-objects -> None.
pub fn dig<'a>(payload: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut cur = payload;
    for key in path {
        cur = cur.as_object()?.get(*key)?;
    }
    Some(cur)
}

fn non_null(v: Option<&Value>) -> Option<&Value> {
    v.filter(|x| !x.is_null())
}

/// Python `float(value)` semantics for JSON-ish values.
pub fn num(value: Option<&Value>) -> Option<f64> {
    let v = non_null(value)?;
    match v {
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let t = s.trim().replace('_', "");
            if t.is_empty() {
                return None;
            }
            t.parse::<f64>().ok()
        }
        _ => None,
    }
}

/// Round to `decimals` places using ties-to-even semantics without formatting
/// through a heap string.
pub fn round_dec(value: f64, decimals: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let scale = 10_f64.powi(decimals.min(15) as i32);
    let scaled = value * scale;
    if !scaled.is_finite() {
        return value;
    }
    let rounded = scaled.round_ties_even() / scale;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn python_round_int(value: f64) -> Option<i64> {
    if !value.is_finite() {
        return None;
    }
    let rounded = value.round_ties_even();
    if !rounded.is_finite() || rounded < i64::MIN as f64 || rounded >= (i64::MAX as f64) {
        return None;
    }
    Some(rounded as i64)
}

pub fn intish(value: Option<&Value>) -> Option<i64> {
    num(value).and_then(python_round_int)
}

pub fn first<'a>(values: &[Option<&'a Value>]) -> Option<&'a Value> {
    values.iter().find_map(|v| non_null(*v))
}

pub fn strip_level_suffix(phrase: Option<&str>) -> Option<String> {
    let phrase = phrase?;
    let Some(idx) = phrase.rfind('_') else {
        return Some(phrase.to_string());
    };
    let base = &phrase[..idx];
    let suffix = &phrase[idx + 1..];
    if !base.is_empty() && !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
        Some(base.to_string())
    } else {
        Some(phrase.to_string())
    }
}

fn epoch_ms_to_datetime(ms: f64) -> Option<Timestamp> {
    if !ms.is_finite() {
        return None;
    }
    let secs = ms / 1000.0;
    let mut whole = secs.floor() as i64;
    let mut nanos = ((secs - whole as f64) * 1e9).round() as i64;
    if nanos >= 1_000_000_000 {
        whole += 1;
        nanos -= 1_000_000_000;
    }
    if nanos < 0 {
        whole -= 1;
        nanos += 1_000_000_000;
    }
    Timestamp::new(whole, nanos as i32).ok()
}

fn epoch_ms_to_local_value(value: Option<&Value>) -> Option<DateTime> {
    let ms = num(value)?;
    let dt = epoch_ms_to_datetime(ms)?;
    to_local_naive(Some(dt))
}

pub enum ParsedIso {
    Naive(DateTime),
    Aware(Timestamp),
}

fn parse_offset(off: &str) -> Option<Offset> {
    if off == "Z" || off == "z" {
        return Some(Offset::UTC);
    }
    let sign = match off.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    let rest = &off[1..];
    if rest.is_empty() {
        return None;
    }
    let (h_str, m_str) = if let Some((h, m)) = rest.split_once(':') {
        (h, m)
    } else if rest.len() == 4 {
        (&rest[..2], &rest[2..])
    } else if rest.len() == 2 {
        (rest, "0")
    } else {
        return None;
    };
    let h: i32 = h_str.parse().ok()?;
    let m: i32 = m_str.parse().ok()?;
    if !(0..24).contains(&h) || !(0..60).contains(&m) {
        return None;
    }
    Offset::from_seconds(sign * (h * 3600 + m * 60)).ok()
}

fn parse_time_part(s: &str) -> Option<Time> {
    let (base, frac) = match s.split_once('.') {
        Some((b, f)) => (b, Some(f)),
        None => (s, None),
    };
    let parts: Vec<&str> = base.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    let h: i8 = parts[0].parse().ok()?;
    let m: i8 = parts[1].parse().ok()?;
    let sec: i8 = if parts.len() == 3 {
        parts[2].parse().ok()?
    } else {
        0
    };
    let mut nano: i32 = 0;
    if let Some(f) = frac {
        if f.is_empty() || !f.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let mut padded: String = f.chars().take(9).collect();
        while padded.len() < 3 {
            padded.push('0');
        }
        let digits = if padded.len() >= 9 {
            9
        } else if padded.len() >= 6 {
            6
        } else {
            3
        };
        let padded = &padded[..digits];
        let mut scaled = padded.to_string();
        while scaled.len() < 9 {
            scaled.push('0');
        }
        nano = scaled.parse().ok()?;
    }
    Time::new(h, m, sec, nano).ok()
}

/// A tolerant subset of Python's `datetime.fromisoformat`: accepts `T` or
/// space separator, optional seconds/fraction, `Z` / `+HH:MM` / `+HHMM` offsets
/// and date-only strings.
pub fn parse_python_iso(input: &str) -> Option<ParsedIso> {
    let t = input.trim();
    if t.is_empty() {
        return None;
    }
    let sep = t.find(['T', 't', ' ']);
    let Some(sep) = sep else {
        let d = Date::strptime("%Y-%m-%d", t).ok()?;
        return Some(ParsedIso::Naive(d.at(0, 0, 0, 0)));
    };
    let date_part = &t[..sep];
    let date = Date::strptime("%Y-%m-%d", date_part).ok()?;
    let rest = &t[sep + 1..];
    if rest.is_empty() {
        return None;
    }
    // Split an offset suffix, if any. The search starts after the time's first
    // character so a leading negative sign can't confuse it.
    let mut offset_str: Option<&str> = None;
    let mut time_str = rest;
    if let Some(last) = rest.chars().last() {
        if last == 'Z' || last == 'z' {
            offset_str = Some(&rest[rest.len() - 1..]);
            time_str = &rest[..rest.len() - 1];
        }
    }
    if offset_str.is_none() {
        if let Some(idx) = rest.rfind(['+', '-']) {
            if idx > 0 {
                offset_str = Some(&rest[idx..]);
                time_str = &rest[..idx];
            }
        }
    }
    let time = parse_time_part(time_str)?;
    let naive = date.to_datetime(time);
    match offset_str {
        None => Some(ParsedIso::Naive(naive)),
        Some(off) => {
            let off = parse_offset(off)?;
            let ts = off.to_timestamp(naive).ok()?;
            Some(ParsedIso::Aware(ts))
        }
    }
}

fn parse_iso_gmt_to_local(input: &str) -> Option<DateTime> {
    match parse_python_iso(input)? {
        ParsedIso::Naive(ndt) => to_local_naive_from_naive(Some(ndt)),
        ParsedIso::Aware(dt) => to_local_naive(Some(dt)),
    }
}

fn iso_naive(dt: DateTime) -> String {
    let micro = dt.subsec_nanosecond() / 1_000;
    if micro == 0 {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second()
        )
    } else {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second(),
            micro
        )
    }
}

/// Sleep bed/wake timestamp (`prefix` is e.g. `"sleepStart"`) -> local naive.
pub fn parse_sleep_boundary(sleep_dto: &Value, prefix: &str) -> Option<DateTime> {
    let gmt_key = format!("{prefix}TimestampGMT");
    let local_key = format!("{prefix}TimestampLocal");
    let gmt_ms = num(sleep_dto.get(&gmt_key));
    if let Some(ms) = gmt_ms {
        let dt = epoch_ms_to_datetime(ms)?;
        return to_local_naive(Some(dt));
    }
    let local_ms = num(sleep_dto.get(&local_key));
    if let Some(ms) = local_ms {
        return epoch_ms_to_datetime(ms).map(|d| TimeZone::UTC.to_datetime(d));
    }
    None
}

pub fn epoch_ms_to_local(value: Option<&Value>) -> Option<DateTime> {
    epoch_ms_to_local_value(value)
}

pub fn descriptor_index(descriptors: Option<&Value>, wanted_key: &str) -> Option<i64> {
    let list = descriptors?.as_array()?;
    for item in list {
        if !item.is_object() {
            continue;
        }
        let key = first(&[item.get("key"), item.get("bodyBatteryValueDescriptorKey")]);
        if key.and_then(|k| k.as_str()) == Some(wanted_key) {
            return intish(first(&[
                item.get("index"),
                item.get("bodyBatteryValueDescriptorIndex"),
            ]));
        }
    }
    None
}

pub fn parse_intraday_points(
    rows: Option<&Value>,
    value_index: Option<i64>,
) -> Vec<(DateTime, f64)> {
    let mut out = Vec::new();
    let Some(rows) = rows.and_then(|r| r.as_array()) else {
        return out;
    };
    for row in rows {
        let Some(arr) = row.as_array() else { continue };
        if arr.len() < 2 {
            continue;
        }
        let Some(ts) = epoch_ms_to_local_value(arr.first()) else {
            continue;
        };
        let value = if let Some(idx) = value_index {
            if idx >= 0 && (idx as usize) < arr.len() {
                num(arr.get(idx as usize))
            } else {
                arr.iter().skip(1).find_map(|c| num(Some(c)))
            }
        } else {
            arr.iter().skip(1).find_map(|c| num(Some(c)))
        };
        let Some(value) = value else { continue };
        if value < 0.0 {
            continue;
        }
        out.push((ts, value));
    }
    out.sort_by_key(|p| p.0);
    out
}

pub fn gmt_moment(value: Option<&Value>) -> Option<DateTime> {
    let v = non_null(value)?;
    match v {
        Value::Number(n) => {
            let ms = n.as_f64()?;
            epoch_ms_to_datetime(ms).and_then(|d| to_local_naive(Some(d)))
        }
        Value::String(s) => {
            if s.trim().is_empty() {
                return None;
            }
            parse_iso_gmt_to_local(s)
        }
        _ => None,
    }
}

pub fn parse_sleep_points(
    rows: Option<&Value>,
    ts_key: &str,
    value_key: &str,
) -> Vec<(DateTime, f64)> {
    let mut out = Vec::new();
    let Some(rows) = rows.and_then(|r| r.as_array()) else {
        return out;
    };
    for row in rows {
        if !row.is_object() {
            continue;
        }
        let ts = gmt_moment(row.get(ts_key));
        let value = num(row.get(value_key));
        let (Some(ts), Some(value)) = (ts, value) else {
            continue;
        };
        if value < 0.0 {
            continue;
        }
        out.push((ts, value));
    }
    out.sort_by_key(|p| p.0);
    out
}

const SLEEP_SERIES: &[(&str, &str, &str, &str)] = &[
    (SERIES_SLEEP_HR, "sleepHeartRate", "startGMT", "value"),
    (SERIES_SLEEP_STRESS, "sleepStress", "startGMT", "value"),
    (SERIES_SLEEP_BB, "sleepBodyBattery", "startGMT", "value"),
    (SERIES_SLEEP_HRV, "hrvData", "startGMT", "value"),
    (
        SERIES_SLEEP_RESPIRATION,
        "wellnessEpochRespirationDataDTOList",
        "startTimeGMT",
        "respirationValue",
    ),
    (
        SERIES_SLEEP_SPO2,
        "wellnessEpochSPO2DataDTOList",
        "epochTimestamp",
        "spo2Reading",
    ),
    (
        SERIES_SLEEP_MOVEMENT,
        "sleepMovement",
        "startGMT",
        "activityLevel",
    ),
];

pub fn sleep_intraday_series(raw: &Value) -> BTreeMap<String, Vec<(DateTime, f64)>> {
    let sleep = raw
        .get("sleep")
        .filter(|s| s.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut out = BTreeMap::new();
    for (series_type, key, ts_key, value_key) in SLEEP_SERIES {
        out.insert(
            (*series_type).to_string(),
            parse_sleep_points(sleep.get(*key), ts_key, value_key),
        );
    }
    out
}

/// Every intraday curve in the day's bundle, keyed by `series_type`.
pub fn intraday_series(raw: &Value) -> BTreeMap<String, Vec<(DateTime, f64)>> {
    let stress_payload = raw
        .get("stress")
        .filter(|s| s.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));

    let stress_rows = stress_payload.get("stressValuesArray");
    let stress_index = descriptor_index(
        stress_payload.get("stressValueDescriptorsDTOList"),
        "stressLevel",
    );

    let mut bb_rows = stress_payload.get("bodyBatteryValuesArray").cloned();
    let mut bb_descriptors = stress_payload
        .get("bodyBatteryValueDescriptorsDTOList")
        .cloned();
    let has_bb_rows = bb_rows
        .as_ref()
        .and_then(|v| v.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    if !has_bb_rows {
        let bb_payload = raw.get("body_battery").cloned().unwrap_or(Value::Null);
        let bb0 = if let Some(arr) = bb_payload.as_array() {
            arr.first().cloned().unwrap_or(Value::Null)
        } else {
            bb_payload
        };
        if bb0.is_object() {
            bb_rows = bb0.get("bodyBatteryValuesArray").cloned();
            bb_descriptors = first(&[
                bb0.get("bodyBatteryValueDescriptorDTOList"),
                bb0.get("bodyBatteryValueDescriptorsDTOList"),
            ])
            .cloned();
        }
    }
    let bb_index = descriptor_index(bb_descriptors.as_ref(), "bodyBatteryLevel");

    let hr_payload = raw
        .get("heart_rate")
        .filter(|s| s.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let hr_rows = hr_payload.get("heartRateValues");
    let hr_index = descriptor_index(hr_payload.get("heartRateValueDescriptors"), "heartrate");

    let mut out = BTreeMap::new();
    out.insert(
        SERIES_STRESS.to_string(),
        parse_intraday_points(stress_rows, stress_index),
    );
    out.insert(
        SERIES_BODY_BATTERY.to_string(),
        parse_intraday_points(bb_rows.as_ref(), bb_index),
    );
    out.insert(
        SERIES_HEART_RATE.to_string(),
        parse_intraday_points(hr_rows, hr_index),
    );
    out.extend(sleep_intraday_series(raw));
    out
}

/// A nightly interval array -> `[{"start","end",out_key}, ...]`.
pub fn parse_sleep_intervals(
    rows: Option<&Value>,
    value_key: &str,
    out_key: &str,
) -> Option<Vec<Value>> {
    let rows = rows?.as_array()?;
    if rows.is_empty() {
        return None;
    }
    let mut out: Vec<(String, Value)> = Vec::new();
    for item in rows {
        if !item.is_object() {
            continue;
        }
        let start = gmt_moment(item.get("startGMT"));
        let end = gmt_moment(item.get("endGMT"));
        let (Some(start), Some(end)) = (start, end) else {
            continue;
        };
        let start_s = iso_naive(start);
        let end_s = iso_naive(end);
        let mut obj = Map::new();
        obj.insert("start".to_string(), Value::String(start_s.clone()));
        obj.insert("end".to_string(), Value::String(end_s));
        obj.insert(
            out_key.to_string(),
            intish(item.get(value_key))
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        out.push((start_s, Value::Object(obj)));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    if out.is_empty() {
        None
    } else {
        Some(out.into_iter().map(|(_, v)| v).collect())
    }
}

pub fn normalize_sleep_stages(raw: &Value) -> Option<Vec<Value>> {
    let rows = dig(raw, &["sleep", "sleepLevels"]);
    let mut stages = parse_sleep_intervals(rows, "activityLevel", "stage")?;
    for stage in &mut stages {
        if let Some(obj) = stage.as_object_mut() {
            let code = obj.get("stage").and_then(|v| v.as_i64());
            let name = match code {
                Some(0) => "deep",
                Some(1) => "light",
                Some(2) => "rem",
                Some(3) => "awake",
                _ => "unknown",
            };
            obj.insert("stage".to_string(), Value::String(name.to_string()));
        }
    }
    Some(stages)
}

pub fn normalize_breathing_events(raw: &Value) -> Option<Vec<Value>> {
    let rows = dig(raw, &["sleep", "breathingDisruptionData"]);
    parse_sleep_intervals(rows, "value", "value")
}

// ── Daily normalization ──────────────────────────────────────────────────────
/// Normalized values for every `garmin_daily` metric column.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DailyFields {
    pub sleep_seconds: Option<i64>,
    pub sleep_score: Option<i64>,
    pub deep_sleep_seconds: Option<i64>,
    pub light_sleep_seconds: Option<i64>,
    pub rem_sleep_seconds: Option<i64>,
    pub awake_seconds: Option<i64>,
    pub sleep_start: Option<DateTime>,
    pub sleep_end: Option<DateTime>,
    pub awake_count: Option<i64>,
    pub restless_moments: Option<i64>,
    pub avg_sleep_stress: Option<i64>,
    pub avg_sleep_hr: Option<i64>,
    pub spo2_lowest: Option<i64>,
    pub respiration_lowest: Option<f64>,
    pub respiration_highest: Option<f64>,
    pub body_battery_change: Option<i64>,
    pub breathing_disruption: Option<String>,
    pub sleep_need_actual: Option<i64>,
    pub sleep_stages: Option<Value>,
    pub breathing_events: Option<Value>,
    pub resting_hr: Option<i64>,
    pub avg_hr: Option<i64>,
    pub max_hr: Option<i64>,
    pub min_hr: Option<i64>,
    pub hrv_avg: Option<f64>,
    pub hrv_status: Option<String>,
    pub avg_respiration: Option<f64>,
    pub spo2_avg: Option<f64>,
    pub avg_stress: Option<i64>,
    pub max_stress: Option<i64>,
    pub body_battery_high: Option<i64>,
    pub body_battery_low: Option<i64>,
    pub steps: Option<i64>,
    pub floors_climbed: Option<i64>,
    pub active_calories: Option<i64>,
    pub bmr_calories: Option<i64>,
    pub total_calories: Option<i64>,
    pub intensity_minutes_moderate: Option<i64>,
    pub intensity_minutes_vigorous: Option<i64>,
    pub training_readiness: Option<i64>,
    pub vo2max: Option<f64>,
    pub training_status: Option<String>,
    pub acute_load: Option<f64>,
    pub load_ratio: Option<f64>,
}

impl DailyFields {
    pub fn apply_to(&self, row: &mut GarminDaily) {
        row.sleep_seconds = self.sleep_seconds;
        row.sleep_score = self.sleep_score;
        row.deep_sleep_seconds = self.deep_sleep_seconds;
        row.light_sleep_seconds = self.light_sleep_seconds;
        row.rem_sleep_seconds = self.rem_sleep_seconds;
        row.awake_seconds = self.awake_seconds;
        row.sleep_start = self.sleep_start;
        row.sleep_end = self.sleep_end;
        row.awake_count = self.awake_count;
        row.restless_moments = self.restless_moments;
        row.avg_sleep_stress = self.avg_sleep_stress;
        row.avg_sleep_hr = self.avg_sleep_hr;
        row.spo2_lowest = self.spo2_lowest;
        row.respiration_lowest = self.respiration_lowest;
        row.respiration_highest = self.respiration_highest;
        row.body_battery_change = self.body_battery_change;
        row.breathing_disruption = self.breathing_disruption.clone();
        row.sleep_need_actual = self.sleep_need_actual;
        row.sleep_stages = self.sleep_stages.clone();
        row.breathing_events = self.breathing_events.clone();
        row.resting_hr = self.resting_hr;
        row.avg_hr = self.avg_hr;
        row.max_hr = self.max_hr;
        row.min_hr = self.min_hr;
        row.hrv_avg = self.hrv_avg;
        row.hrv_status = self.hrv_status.clone();
        row.avg_respiration = self.avg_respiration;
        row.spo2_avg = self.spo2_avg;
        row.avg_stress = self.avg_stress;
        row.max_stress = self.max_stress;
        row.body_battery_high = self.body_battery_high;
        row.body_battery_low = self.body_battery_low;
        row.steps = self.steps;
        row.floors_climbed = self.floors_climbed;
        row.active_calories = self.active_calories;
        row.bmr_calories = self.bmr_calories;
        row.total_calories = self.total_calories;
        row.intensity_minutes_moderate = self.intensity_minutes_moderate;
        row.intensity_minutes_vigorous = self.intensity_minutes_vigorous;
        row.training_readiness = self.training_readiness;
        row.vo2max = self.vo2max;
        row.training_status = self.training_status.clone();
        row.acute_load = self.acute_load;
        row.load_ratio = self.load_ratio;
    }
}

/// Reduce the raw per-day sub-payload bundle to `garmin_daily` column values.
/// Pure (no DB); every field defaults to `None` so a sparse day is fine.
pub fn normalize_daily(raw: &Value) -> DailyFields {
    let empty = json!({});
    let obj_or_empty = |v: Option<&Value>| -> Value {
        v.filter(|x| x.is_object())
            .cloned()
            .unwrap_or_else(|| empty.clone())
    };
    let summary = obj_or_empty(raw.get("summary"));
    let sleep_dto = obj_or_empty(dig(raw, &["sleep", "dailySleepDTO"]).or(Some(&Value::Null)));
    let hrv = obj_or_empty(dig(raw, &["hrv", "hrvSummary"]).or(Some(&Value::Null)));
    let tr = raw.get("training_readiness");
    let tr0 = match tr {
        Some(Value::Array(a)) if !a.is_empty() => a[0].clone(),
        Some(v) if v.is_object() => v.clone(),
        _ => empty.clone(),
    };
    let mm = raw.get("max_metrics");
    let mm0 = match mm {
        Some(Value::Array(a)) if !a.is_empty() => a[0].clone(),
        Some(v) if v.is_object() => v.clone(),
        _ => empty.clone(),
    };
    let ts_map = dig(
        raw,
        &[
            "training_status",
            "mostRecentTrainingStatus",
            "latestTrainingStatusData",
        ],
    );
    let ts0 = match ts_map.and_then(|v| v.as_object()) {
        Some(map) => map
            .values()
            .next()
            .cloned()
            .filter(|v| v.is_object())
            .unwrap_or_else(|| empty.clone()),
        None => empty.clone(),
    };
    let acute_load_dto = obj_or_empty(ts0.get("acuteTrainingLoadDTO"));

    let sleep_stages = normalize_sleep_stages(raw)
        .map(Value::Array)
        .unwrap_or(Value::Null);
    let breathing_events = normalize_breathing_events(raw)
        .map(Value::Array)
        .unwrap_or(Value::Null);

    DailyFields {
        sleep_seconds: intish(sleep_dto.get("sleepTimeSeconds")),
        sleep_score: intish(
            dig(&sleep_dto, &["sleepScores", "overall", "value"]).or(Some(&Value::Null)),
        ),
        deep_sleep_seconds: intish(sleep_dto.get("deepSleepSeconds")),
        light_sleep_seconds: intish(sleep_dto.get("lightSleepSeconds")),
        rem_sleep_seconds: intish(sleep_dto.get("remSleepSeconds")),
        awake_seconds: intish(sleep_dto.get("awakeSleepSeconds")),
        sleep_start: parse_sleep_boundary(&sleep_dto, "sleepStart"),
        sleep_end: parse_sleep_boundary(&sleep_dto, "sleepEnd"),
        awake_count: intish(sleep_dto.get("awakeCount")),
        restless_moments: intish(first(&[
            sleep_dto.get("restlessMomentsCount"),
            dig(raw, &["sleep", "restlessMomentsCount"]),
        ])),
        avg_sleep_stress: intish(sleep_dto.get("avgSleepStress")),
        avg_sleep_hr: intish(sleep_dto.get("avgHeartRate")),
        spo2_lowest: intish(sleep_dto.get("lowestSpO2Value")),
        respiration_lowest: num(sleep_dto.get("lowestRespirationValue")),
        respiration_highest: num(sleep_dto.get("highestRespirationValue")),
        body_battery_change: intish(dig(raw, &["sleep", "bodyBatteryChange"])),
        breathing_disruption: sleep_dto
            .get("breathingDisruptionSeverity")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        sleep_need_actual: intish(first(&[
            dig(&sleep_dto, &["nextSleepNeed", "actual"]),
            dig(raw, &["sleep", "nextSleepNeed", "actual"]),
        ])),
        sleep_stages: if sleep_stages.is_null() {
            None
        } else {
            Some(sleep_stages)
        },
        breathing_events: if breathing_events.is_null() {
            None
        } else {
            Some(breathing_events)
        },
        resting_hr: intish(first(&[
            summary.get("restingHeartRate"),
            dig(raw, &["rhr", "restingHeartRate"]),
        ])),
        avg_hr: intish(summary.get("averageHeartRate")),
        max_hr: intish(summary.get("maxHeartRate")),
        min_hr: intish(summary.get("minHeartRate")),
        hrv_avg: num(first(&[hrv.get("lastNightAvg"), hrv.get("weeklyAvg")])),
        hrv_status: hrv
            .get("status")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        avg_respiration: num(summary.get("avgWakingRespirationValue")),
        spo2_avg: num(first(&[
            summary.get("averageSpo2"),
            summary.get("averageSpo2Value"),
        ])),
        avg_stress: intish(summary.get("averageStressLevel")),
        max_stress: intish(summary.get("maxStressLevel")),
        body_battery_high: intish(summary.get("bodyBatteryHighestValue")),
        body_battery_low: intish(summary.get("bodyBatteryLowestValue")),
        steps: intish(summary.get("totalSteps")),
        floors_climbed: intish(summary.get("floorsAscended")),
        active_calories: intish(summary.get("activeKilocalories")),
        bmr_calories: intish(summary.get("bmrKilocalories")),
        total_calories: intish(summary.get("totalKilocalories")),
        intensity_minutes_moderate: intish(summary.get("moderateIntensityMinutes")),
        intensity_minutes_vigorous: intish(summary.get("vigorousIntensityMinutes")),
        training_readiness: intish(tr0.get("score")),
        vo2max: num(dig(&mm0, &["generic", "vo2MaxValue"])),
        training_status: strip_level_suffix(
            ts0.get("trainingStatusFeedbackPhrase")
                .and_then(|v| v.as_str()),
        ),
        acute_load: num(acute_load_dto.get("acuteTrainingLoad")),
        load_ratio: num(acute_load_dto.get("acwrPercent")),
    }
}

/// Garmin weigh-in (grams) -> kg, if the day had one.
pub fn extract_weight_kg(raw: &Value) -> Option<f64> {
    let grams = first(&[
        dig(raw, &["body_composition", "totalAverage", "weight"]),
        dig(raw, &["summary", "weight"]),
    ]);
    let kg = num(grams)?;
    if kg > 1000.0 {
        Some(round_dec(kg / 1000.0, 2))
    } else {
        Some(round_dec(kg, 2))
    }
}

// ── Daily upsert / DB row helpers ────────────────────────────────────────────
fn daily_select_columns() -> &'static str {
    "id, raw_payload_id, sleep_seconds, sleep_score, deep_sleep_seconds, \
     light_sleep_seconds, rem_sleep_seconds, awake_seconds, sleep_start, sleep_end, \
     awake_count, restless_moments, avg_sleep_stress, avg_sleep_hr, spo2_lowest, \
     respiration_lowest, respiration_highest, body_battery_change, breathing_disruption, \
     sleep_need_actual, sleep_stages, breathing_events, resting_hr, avg_hr, max_hr, min_hr, \
     hrv_avg, hrv_status, avg_respiration, spo2_avg, avg_stress, max_stress, \
     body_battery_high, body_battery_low, steps, floors_climbed, active_calories, \
     bmr_calories, total_calories, intensity_minutes_moderate, intensity_minutes_vigorous, \
     training_readiness, vo2max, training_status, acute_load, load_ratio, date, domain, source, \
     created_at, updated_at"
}

fn opt_json_sql(v: &Option<Value>) -> SqlVal {
    SqlVal::json_opt(v.clone())
}

async fn insert_daily_row(conn: &mut Conn, row: &mut GarminDaily, now: DateTime) -> CoreResult<()> {
    let sql = "INSERT INTO garmin_daily (\
        raw_payload_id, sleep_seconds, sleep_score, deep_sleep_seconds, light_sleep_seconds, \
        rem_sleep_seconds, awake_seconds, sleep_start, sleep_end, awake_count, restless_moments, \
        avg_sleep_stress, avg_sleep_hr, spo2_lowest, respiration_lowest, respiration_highest, \
        body_battery_change, breathing_disruption, sleep_need_actual, sleep_stages, \
        breathing_events, resting_hr, avg_hr, max_hr, min_hr, hrv_avg, hrv_status, \
        avg_respiration, spo2_avg, avg_stress, max_stress, body_battery_high, \
        body_battery_low, steps, floors_climbed, active_calories, bmr_calories, \
        total_calories, intensity_minutes_moderate, intensity_minutes_vigorous, \
        training_readiness, vo2max, training_status, acute_load, load_ratio, date, domain, source, \
        created_at, updated_at) \
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
        ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id";
    let dt = |d: Option<DateTime>| -> SqlVal {
        match d {
            Some(d) => sql_datetime(conn, d),
            None => SqlVal::NullDateTime,
        }
    };
    // `sql_datetime` borrows `conn`, so compute the parameter vector before the
    // mutable execute call.
    let params = vec![
        SqlVal::int_opt(row.raw_payload_id),
        SqlVal::int_opt(row.sleep_seconds),
        SqlVal::int_opt(row.sleep_score),
        SqlVal::int_opt(row.deep_sleep_seconds),
        SqlVal::int_opt(row.light_sleep_seconds),
        SqlVal::int_opt(row.rem_sleep_seconds),
        SqlVal::int_opt(row.awake_seconds),
        dt(row.sleep_start),
        dt(row.sleep_end),
        SqlVal::int_opt(row.awake_count),
        SqlVal::int_opt(row.restless_moments),
        SqlVal::int_opt(row.avg_sleep_stress),
        SqlVal::int_opt(row.avg_sleep_hr),
        SqlVal::int_opt(row.spo2_lowest),
        SqlVal::float_opt(row.respiration_lowest),
        SqlVal::float_opt(row.respiration_highest),
        SqlVal::int_opt(row.body_battery_change),
        SqlVal::text_opt(row.breathing_disruption.clone()),
        SqlVal::int_opt(row.sleep_need_actual),
        opt_json_sql(&row.sleep_stages),
        opt_json_sql(&row.breathing_events),
        SqlVal::int_opt(row.resting_hr),
        SqlVal::int_opt(row.avg_hr),
        SqlVal::int_opt(row.max_hr),
        SqlVal::int_opt(row.min_hr),
        SqlVal::float_opt(row.hrv_avg),
        SqlVal::text_opt(row.hrv_status.clone()),
        SqlVal::float_opt(row.avg_respiration),
        SqlVal::float_opt(row.spo2_avg),
        SqlVal::int_opt(row.avg_stress),
        SqlVal::int_opt(row.max_stress),
        SqlVal::int_opt(row.body_battery_high),
        SqlVal::int_opt(row.body_battery_low),
        SqlVal::int_opt(row.steps),
        SqlVal::int_opt(row.floors_climbed),
        SqlVal::int_opt(row.active_calories),
        SqlVal::int_opt(row.bmr_calories),
        SqlVal::int_opt(row.total_calories),
        SqlVal::int_opt(row.intensity_minutes_moderate),
        SqlVal::int_opt(row.intensity_minutes_vigorous),
        SqlVal::int_opt(row.training_readiness),
        SqlVal::float_opt(row.vo2max),
        SqlVal::text_opt(row.training_status.clone()),
        SqlVal::float_opt(row.acute_load),
        SqlVal::float_opt(row.load_ratio),
        row.date.into(),
        row.domain.clone().into(),
        row.source.clone().into(),
        sql_datetime(conn, now),
        sql_datetime(conn, now),
    ];
    let id = conn.insert(sql, params).await?;
    row.id = id;
    row.created_at = Some(now);
    row.updated_at = Some(now);
    Ok(())
}

async fn update_daily_row(conn: &mut Conn, row: &GarminDaily, now: DateTime) -> CoreResult<()> {
    let sql = "UPDATE garmin_daily SET raw_payload_id = ?, sleep_seconds = ?, sleep_score = ?, \
        deep_sleep_seconds = ?, light_sleep_seconds = ?, rem_sleep_seconds = ?, awake_seconds = ?, \
        sleep_start = ?, sleep_end = ?, awake_count = ?, restless_moments = ?, avg_sleep_stress = ?, \
        avg_sleep_hr = ?, spo2_lowest = ?, respiration_lowest = ?, respiration_highest = ?, \
        body_battery_change = ?, breathing_disruption = ?, sleep_need_actual = ?, sleep_stages = ?, \
        breathing_events = ?, resting_hr = ?, avg_hr = ?, max_hr = ?, min_hr = ?, hrv_avg = ?, \
        hrv_status = ?, avg_respiration = ?, spo2_avg = ?, avg_stress = ?, max_stress = ?, \
        body_battery_high = ?, body_battery_low = ?, steps = ?, floors_climbed = ?, \
        active_calories = ?, bmr_calories = ?, total_calories = ?, \
        intensity_minutes_moderate = ?, intensity_minutes_vigorous = ?, training_readiness = ?, \
        vo2max = ?, training_status = ?, acute_load = ?, load_ratio = ?, domain = ?, source = ?, \
        updated_at = ? WHERE id = ?";
    let dt = |d: Option<DateTime>| -> SqlVal {
        match d {
            Some(d) => sql_datetime(conn, d),
            None => SqlVal::NullDateTime,
        }
    };
    let params = vec![
        SqlVal::int_opt(row.raw_payload_id),
        SqlVal::int_opt(row.sleep_seconds),
        SqlVal::int_opt(row.sleep_score),
        SqlVal::int_opt(row.deep_sleep_seconds),
        SqlVal::int_opt(row.light_sleep_seconds),
        SqlVal::int_opt(row.rem_sleep_seconds),
        SqlVal::int_opt(row.awake_seconds),
        dt(row.sleep_start),
        dt(row.sleep_end),
        SqlVal::int_opt(row.awake_count),
        SqlVal::int_opt(row.restless_moments),
        SqlVal::int_opt(row.avg_sleep_stress),
        SqlVal::int_opt(row.avg_sleep_hr),
        SqlVal::int_opt(row.spo2_lowest),
        SqlVal::float_opt(row.respiration_lowest),
        SqlVal::float_opt(row.respiration_highest),
        SqlVal::int_opt(row.body_battery_change),
        SqlVal::text_opt(row.breathing_disruption.clone()),
        SqlVal::int_opt(row.sleep_need_actual),
        opt_json_sql(&row.sleep_stages),
        opt_json_sql(&row.breathing_events),
        SqlVal::int_opt(row.resting_hr),
        SqlVal::int_opt(row.avg_hr),
        SqlVal::int_opt(row.max_hr),
        SqlVal::int_opt(row.min_hr),
        SqlVal::float_opt(row.hrv_avg),
        SqlVal::text_opt(row.hrv_status.clone()),
        SqlVal::float_opt(row.avg_respiration),
        SqlVal::float_opt(row.spo2_avg),
        SqlVal::int_opt(row.avg_stress),
        SqlVal::int_opt(row.max_stress),
        SqlVal::int_opt(row.body_battery_high),
        SqlVal::int_opt(row.body_battery_low),
        SqlVal::int_opt(row.steps),
        SqlVal::int_opt(row.floors_climbed),
        SqlVal::int_opt(row.active_calories),
        SqlVal::int_opt(row.bmr_calories),
        SqlVal::int_opt(row.total_calories),
        SqlVal::int_opt(row.intensity_minutes_moderate),
        SqlVal::int_opt(row.intensity_minutes_vigorous),
        SqlVal::int_opt(row.training_readiness),
        SqlVal::float_opt(row.vo2max),
        SqlVal::text_opt(row.training_status.clone()),
        SqlVal::float_opt(row.acute_load),
        SqlVal::float_opt(row.load_ratio),
        row.domain.clone().into(),
        row.source.clone().into(),
        sql_datetime(conn, now),
        row.id.into(),
    ];
    conn.execute(sql, params).await?;
    Ok(())
}

pub async fn get_daily(conn: &mut Conn, on_date: Date) -> CoreResult<Option<GarminDaily>> {
    let sql = format!(
        "SELECT {} FROM garmin_daily WHERE date = ?",
        daily_select_columns()
    );
    let row = conn.query_one(&sql, vec![on_date.into()]).await?;
    match row {
        Some(r) => Ok(Some(GarminDaily::from_row(&r)?)),
        None => Ok(None),
    }
}

/// The day's bundle after a fetch: `fresh` over what is already stored.
pub fn merge_daily_bundle(stored: Option<&Value>, fresh: &Value) -> Value {
    let failed: BTreeSet<String> = fresh
        .get(FAILED_KEY)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let mut merged: Map<String, Value> = stored
        .and_then(|s| s.as_object())
        .map(|m| {
            m.iter()
                .filter(|(k, _)| k.as_str() != FAILED_KEY)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    if let Some(fresh_map) = fresh.as_object() {
        for (key, value) in fresh_map {
            if key == FAILED_KEY {
                continue;
            }
            let stored_non_null = merged.get(key).map(|v| !v.is_null()).unwrap_or(false);
            if (value.is_null() || failed.contains(key)) && stored_non_null {
                continue;
            }
            merged.insert(key.clone(), value.clone());
        }
    }
    Value::Object(merged)
}

async fn set_raw_processed(conn: &mut Conn, raw_id: i64) -> CoreResult<()> {
    conn.execute(
        "UPDATE raw_payloads SET processed_at = ? WHERE id = ?",
        vec![sql_datetime(conn, db_now()), SqlVal::Int(raw_id)],
    )
    .await?;
    Ok(())
}

async fn set_raw_fetched_at(conn: &mut Conn, raw_id: i64, dt: DateTime) -> CoreResult<()> {
    conn.execute(
        "UPDATE raw_payloads SET fetched_at = ? WHERE id = ?",
        vec![sql_datetime(conn, dt), SqlVal::Int(raw_id)],
    )
    .await?;
    Ok(())
}

/// Store the raw bundle, upsert the normalized daily row, rebuild the day's
/// intraday series, and bridge any weigh-in into the weight domain. Does not
/// commit (except the `Conn` autocommit semantics of callers that don't begin
/// a transaction).
pub async fn ingest_daily(conn: &mut Conn, on_date: Date, raw: Value) -> CoreResult<GarminDaily> {
    ingest_daily_with_source(conn, on_date, raw, SOURCE_GARMIN_API).await
}

pub async fn ingest_daily_with_source(
    conn: &mut Conn,
    on_date: Date,
    raw: Value,
    source: &str,
) -> CoreResult<GarminDaily> {
    let external_id = format!("daily:{on_date}");
    let stored = raw_payload_service::find_raw_payload(conn, DOMAIN, source, &external_id).await?;
    let stored_payload = stored.as_ref().and_then(|r| r.json("payload"));
    let fresh = raw;
    let merged = merge_daily_bundle(stored_payload.as_ref(), &fresh);
    let weight_kg = extract_weight_kg(&merged);
    if weight_kg.is_some() {
        garmin_weight_service::lock_active_weight_change(conn).await?;
    }
    let raw_row =
        raw_payload_service::upsert_raw_payload(conn, DOMAIN, source, &external_id, merged.clone())
            .await?;
    let raw_id = raw_row
        .int("id")
        .ok_or_else(|| CoreError::Internal("raw_payload missing id".to_string()))?;
    let fields = normalize_daily(&merged);

    let now = db_now();
    let mut row = match get_daily(conn, on_date).await? {
        Some(r) => r,
        None => {
            let mut r = GarminDaily::new(on_date);
            fields.apply_to(&mut r);
            r.source = source.to_string();
            r.raw_payload_id = Some(raw_id);
            insert_daily_row(conn, &mut r, now).await?;
            r
        }
    };
    if row.id != 0 {
        row.source = source.to_string();
        row.raw_payload_id = Some(raw_id);
        fields.apply_to(&mut row);
        update_daily_row(conn, &row, now).await?;
        row.updated_at = Some(now);
    }
    set_raw_processed(conn, raw_id).await?;

    let series = intraday_series(&fresh);
    for (series_type, points) in series {
        ingest_intraday(conn, on_date, &series_type, &points, Some(raw_id), source).await?;
    }

    if let Some(weight_kg) = weight_kg {
        crate::weight_bridge::bridge_garmin_weight(conn, on_date, weight_kg).await?;
    }
    Ok(row)
}

/// Replace the day's samples for one `series_type`. Returns rows written.
/// Empty `points` is a no-op (must not delete samples already captured).
pub async fn ingest_intraday(
    conn: &mut Conn,
    on_date: Date,
    series_type: &str,
    points: &[(DateTime, f64)],
    raw_payload_id: Option<i64>,
    source: &str,
) -> CoreResult<usize> {
    if points.is_empty() {
        return Ok(0);
    }
    conn.execute(
        "DELETE FROM garmin_intraday WHERE date = ? AND series_type = ?",
        vec![on_date.into(), series_type.into()],
    )
    .await?;
    const BATCH_SIZE: usize = 100; // 100 * 9 params = 900 (fits SQLite's 999 limit).
    let now = db_now();
    let now_sql = sql_datetime(conn, now);
    for chunk in points.chunks(BATCH_SIZE) {
        let mut sql = String::from(
            "INSERT INTO garmin_intraday \
             (raw_payload_id, series_type, ts, value, date, domain, source, created_at, updated_at) \
             VALUES ",
        );
        let mut params = Vec::with_capacity(chunk.len() * 9);
        for (idx, (ts, value)) in chunk.iter().enumerate() {
            if idx > 0 {
                sql.push_str(", ");
            }
            sql.push_str("(?, ?, ?, ?, ?, ?, ?, ?, ?)");
            params.push(SqlVal::int_opt(raw_payload_id));
            params.push(series_type.into());
            params.push(sql_datetime(conn, *ts));
            params.push(SqlVal::Float(*value));
            params.push(on_date.into());
            params.push(DOMAIN.into());
            params.push(source.into());
            params.push(now_sql.clone());
            params.push(now_sql.clone());
        }
        conn.execute(&sql, params).await?;
    }
    Ok(points.len())
}

/// Re-run the current parser against a daily payload already on disk.
pub async fn reparse_daily_from_raw(conn: &mut Conn, raw_row: &DbRow) -> CoreResult<GarminDaily> {
    let external_id = raw_row.opt_str("external_id").unwrap_or_default();
    let date_part = external_id.split_once(':').map(|(_, b)| b).unwrap_or("");
    let on_date = Date::strptime("%Y-%m-%d", date_part)
        .map_err(|e| CoreError::Validation(format!("bad daily external_id {external_id}: {e}")))?;
    let original_fetched_at = raw_row.opt_datetime("fetched_at");
    let payload = raw_row.json("payload").unwrap_or(Value::Null);
    let row = ingest_daily(conn, on_date, payload).await?;
    if let (Some(id), Some(dt)) = (raw_row.opt_int("id"), original_fetched_at) {
        set_raw_fetched_at(conn, id, dt).await?;
    }
    Ok(row)
}

// ── Activities ───────────────────────────────────────────────────────────────
fn value_to_py_string(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(if *b { "True".into() } else { "False".into() }),
        Value::Number(n) => Some(n.to_string()),
        other => Some(other.to_string()),
    }
}

pub fn parse_activity_start(raw: &Value) -> Option<DateTime> {
    for key in ["startTimeGMT", "startTimeLocal"] {
        let value = raw.get(key);
        let Some(value) = non_null(value) else {
            continue;
        };
        // Python `if value:` — empty string / false / 0 skip.
        let truthy = match value {
            Value::String(s) => !s.is_empty(),
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
            Value::Null => false,
        };
        if !truthy {
            continue;
        }
        let text = value_to_py_string(value).unwrap_or_default();
        if text.trim().is_empty() {
            continue;
        }
        if let Some(dt) = parse_iso_gmt_to_local(&text) {
            return Some(dt);
        }
    }
    None
}

pub fn normalize_hr_zones(raw: &Value) -> Option<Vec<Value>> {
    if let Some(detail) = dig(raw, &["_details", "hr_zones"]).and_then(|v| v.as_array()) {
        if !detail.is_empty() {
            let mut out = Vec::new();
            for z in detail {
                if !z.is_object() {
                    continue;
                }
                let mut obj = Map::new();
                obj.insert(
                    "zone".to_string(),
                    intish(z.get("zoneNumber"))
                        .map(Value::from)
                        .unwrap_or(Value::Null),
                );
                obj.insert(
                    "secs".to_string(),
                    num(z.get("secsInZone"))
                        .map(Value::from)
                        .unwrap_or(Value::Null),
                );
                obj.insert(
                    "low_hr".to_string(),
                    intish(z.get("zoneLowBoundary"))
                        .map(Value::from)
                        .unwrap_or(Value::Null),
                );
                out.push(Value::Object(obj));
            }
            if !out.is_empty() {
                return Some(out);
            }
        }
    }
    let mut fallback = Vec::new();
    for n in 1..=5 {
        let key = format!("hrTimeInZone_{n}");
        if let Some(v) = raw.get(&key) {
            if !v.is_null() {
                let mut obj = Map::new();
                obj.insert("zone".to_string(), Value::from(n));
                obj.insert(
                    "secs".to_string(),
                    num(Some(v)).map(Value::from).unwrap_or(Value::Null),
                );
                obj.insert("low_hr".to_string(), Value::Null);
                fallback.push(Value::Object(obj));
            }
        }
    }
    if fallback.is_empty() {
        None
    } else {
        Some(fallback)
    }
}

pub fn normalize_splits(raw: &Value) -> Option<Vec<Value>> {
    let laps = dig(raw, &["_details", "splits", "lapDTOs"])?.as_array()?;
    if laps.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for lap in laps {
        if !lap.is_object() {
            continue;
        }
        let mut obj = Map::new();
        obj.insert(
            "index".to_string(),
            intish(lap.get("lapIndex"))
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        obj.insert(
            "distance_m".to_string(),
            num(lap.get("distance"))
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        obj.insert(
            "duration_s".to_string(),
            num(lap.get("duration"))
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        obj.insert(
            "avg_hr".to_string(),
            intish(lap.get("averageHR"))
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        obj.insert(
            "max_hr".to_string(),
            intish(lap.get("maxHR"))
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        obj.insert(
            "avg_speed_mps".to_string(),
            num(lap.get("averageSpeed"))
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        out.push(Value::Object(obj));
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

async fn fetch_activity_details_best_effort(client: &dyn GarminApi, activities: &mut [Value]) {
    for act in activities.iter_mut() {
        let Some(obj) = act.as_object() else { continue };
        let activity_id = first(&[obj.get("activityId"), obj.get("activityid")]).cloned();
        let Some(activity_id) = activity_id else {
            continue;
        };
        if activity_id.is_null() {
            continue;
        }
        match client.fetch_activity_details(&activity_id).await {
            Ok(details) => {
                if let Some(map) = act.as_object_mut() {
                    map.insert("_details".to_string(), details);
                }
            }
            Err(e) => {
                tracing::warn!(activity_id = %activity_id, error = %e, "Garmin activity-detail fetch failed");
                // Do not loop into another ensure_login/fresh-login attempt for
                // every remaining activity when the session is unusable.
                if e.is_auth() {
                    break;
                }
            }
        }
    }
}

fn activity_external_id(raw: &Value) -> String {
    let value = first(&[raw.get("activityId"), raw.get("activityid")]);
    match value.and_then(value_to_py_string) {
        Some(s) => s.trim().to_string(),
        None => String::new(),
    }
}

pub async fn ingest_activities(conn: &mut Conn, activities: &[Value]) -> CoreResult<i64> {
    let mut written = 0i64;
    let now = db_now();
    for raw in activities {
        let external_id = activity_external_id(raw);
        if external_id.is_empty() {
            continue;
        }
        let raw_row = raw_payload_service::upsert_raw_payload(
            conn,
            DOMAIN,
            SOURCE_GARMIN_API,
            &format!("activity:{external_id}"),
            raw.clone(),
        )
        .await?;
        let raw_id = raw_row.int("id");
        let start = parse_activity_start(raw);
        let existing = conn
            .query_one(
                "SELECT * FROM garmin_activities WHERE external_id = ?",
                vec![external_id.clone().into()],
            )
            .await?;
        let activity_type = {
            let type_key = dig(raw, &["activityType", "typeKey"]).and_then(|v| v.as_str());
            if let Some(t) = type_key.filter(|s| !s.is_empty()) {
                Some(t.to_string())
            } else {
                raw.get("activityType")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            }
        };
        let name = raw
            .get("activityName")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let date = start
            .map(|s| s.date())
            .unwrap_or_else(|| now_local().date());
        let hr_zones = normalize_hr_zones(raw).map(Value::Array);
        let splits = normalize_splits(raw).map(Value::Array);

        let dt = |d: Option<DateTime>| -> SqlVal {
            match d {
                Some(d) => sql_datetime(conn, d),
                None => SqlVal::NullDateTime,
            }
        };
        if let Some(row) = existing {
            let id = row.int("id").unwrap_or(0);
            let params = vec![
                SqlVal::int_opt(raw_id),
                SqlVal::text_opt(activity_type),
                SqlVal::text_opt(name),
                dt(start),
                SqlVal::int_opt(intish(raw.get("duration"))),
                SqlVal::float_opt(num(raw.get("distance"))),
                SqlVal::int_opt(intish(raw.get("calories"))),
                SqlVal::int_opt(intish(raw.get("averageHR"))),
                SqlVal::int_opt(intish(raw.get("maxHR"))),
                SqlVal::float_opt(num(raw.get("elevationGain"))),
                SqlVal::int_opt(intish(raw.get("avgPower"))),
                SqlVal::float_opt(num(raw.get("aerobicTrainingEffect"))),
                SqlVal::float_opt(num(raw.get("anaerobicTrainingEffect"))),
                SqlVal::json_opt(hr_zones),
                SqlVal::json_opt(splits),
                date.into(),
                SOURCE_GARMIN_API.into(),
                sql_datetime(conn, now),
                id.into(),
            ];
            conn.execute(
                "UPDATE garmin_activities SET raw_payload_id = ?, activity_type = ?, name = ?, \
                 start_time = ?, duration_seconds = ?, distance_m = ?, calories = ?, avg_hr = ?, \
                 max_hr = ?, elevation_gain_m = ?, avg_power = ?, training_effect_aerobic = ?, \
                 training_effect_anaerobic = ?, hr_zone_seconds = ?, splits = ?, date = ?, \
                 source = ?, updated_at = ? WHERE id = ?",
                params,
            )
            .await?;
        } else {
            let params = vec![
                external_id.clone().into(),
                SqlVal::int_opt(raw_id),
                SqlVal::text_opt(activity_type),
                SqlVal::text_opt(name),
                dt(start),
                SqlVal::int_opt(intish(raw.get("duration"))),
                SqlVal::float_opt(num(raw.get("distance"))),
                SqlVal::int_opt(intish(raw.get("calories"))),
                SqlVal::int_opt(intish(raw.get("averageHR"))),
                SqlVal::int_opt(intish(raw.get("maxHR"))),
                SqlVal::float_opt(num(raw.get("elevationGain"))),
                SqlVal::int_opt(intish(raw.get("avgPower"))),
                SqlVal::float_opt(num(raw.get("aerobicTrainingEffect"))),
                SqlVal::float_opt(num(raw.get("anaerobicTrainingEffect"))),
                SqlVal::json_opt(hr_zones),
                SqlVal::json_opt(splits),
                date.into(),
                DOMAIN.into(),
                SOURCE_GARMIN_API.into(),
                sql_datetime(conn, now),
                sql_datetime(conn, now),
            ];
            conn.execute(
                "INSERT INTO garmin_activities \
                 (external_id, raw_payload_id, activity_type, name, start_time, duration_seconds, \
                  distance_m, calories, avg_hr, max_hr, elevation_gain_m, avg_power, \
                  training_effect_aerobic, training_effect_anaerobic, hr_zone_seconds, splits, \
                  date, domain, source, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params,
            )
            .await?;
        }
        if let Some(id) = raw_id {
            set_raw_processed(conn, id).await?;
        }
        written += 1;
    }
    Ok(written)
}

pub async fn reparse_activity_from_raw(conn: &mut Conn, raw_row: &DbRow) -> CoreResult<()> {
    let original_fetched_at = raw_row.opt_datetime("fetched_at");
    let payload = raw_row.json("payload").unwrap_or(Value::Null);
    ingest_activities(conn, &[payload]).await?;
    if let (Some(id), Some(dt)) = (raw_row.opt_int("id"), original_fetched_at) {
        set_raw_fetched_at(conn, id, dt).await?;
    }
    Ok(())
}

pub async fn reparse_from_raw(conn: &mut Conn, raw_row: &DbRow) -> CoreResult<()> {
    let external_id = raw_row.opt_str("external_id").unwrap_or_default();
    if external_id.starts_with("daily:") {
        reparse_daily_from_raw(conn, raw_row).await?;
    } else if external_id.starts_with("activity:") {
        reparse_activity_from_raw(conn, raw_row).await?;
    } else {
        return Err(CoreError::Validation(format!(
            "unrecognized garmin raw_payload external_id: {external_id}",
        )));
    }
    Ok(())
}

struct GarminReparse;

#[async_trait]
impl raw_payload_service::ReparseCallback for GarminReparse {
    async fn reparse(&mut self, conn: &mut Conn, raw: DbRow) -> CoreResult<()> {
        reparse_from_raw(conn, &raw).await
    }
}

/// Sweep garmin raw payloads (daily metrics + activities) still pending.
pub async fn reparse_pending(conn: &mut Conn, limit: i64, since_days: i64) -> CoreResult<usize> {
    let mut cb = GarminReparse;
    raw_payload_service::sweep_domain_opts(
        conn,
        DOMAIN,
        "EXISTS (SELECT 1 FROM garmin_daily WHERE garmin_daily.raw_payload_id = raw_payloads.id) \
         OR EXISTS (SELECT 1 FROM garmin_activities WHERE garmin_activities.raw_payload_id = raw_payloads.id)",
        &mut cb,
        limit,
        since_days,
    )
    .await
}

pub async fn reparse_pending_default(conn: &mut Conn) -> CoreResult<usize> {
    reparse_pending(
        conn,
        raw_payload_service::REPARSE_BATCH,
        raw_payload_service::REPARSE_WINDOW_DAYS,
    )
    .await
}

// ── Sync orchestration ───────────────────────────────────────────────────────
/// Hold the shared Garmin pull lock; `acquired()` is false when another pull
/// holds it. Without Redis (tests/scripts) there is nobody to collide with.
pub async fn pull_lock(redis: Option<&RedisHandle>) -> SchedulerLock {
    crate::redis_lock::acquire(redis, PULL_LOCK_ID, PULL_LOCK_TTL).await
}

/// Surface token-store failures collected by any Garmin client operation.
pub async fn refresh_token_cache_alert(
    conn: &mut Conn,
    client: &dyn GarminWeightApi,
    resolve_if_clear: bool,
) -> CoreResult<()> {
    let warnings = client.token_warnings();
    if let Some(first_warning) = warnings.first() {
        let message = i18n::t(
            "alert.garmin_token_cache",
            &[("error", first_warning.clone())],
        );
        alerts_service::raise_alert(
            conn,
            DOMAIN,
            Severity::Warn.as_str(),
            &message,
            TOKEN_ALERT_KEY,
            "",
            false,
        )
        .await?;
    } else if resolve_if_clear {
        alerts_service::resolve_by_key(conn, TOKEN_ALERT_KEY, "").await?;
    }
    Ok(())
}

async fn track_metric_failures(conn: &mut Conn, bundles: &[Value]) -> CoreResult<()> {
    let mut failed: BTreeSet<String> = BTreeSet::new();
    let mut answered: BTreeSet<String> = BTreeSet::new();
    for bundle in bundles {
        let bad: BTreeSet<String> = bundle
            .get(FAILED_KEY)
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        for metric in &bad {
            failed.insert(metric.clone());
        }
        if let Some(map) = bundle.as_object() {
            for key in map.keys() {
                if key != FAILED_KEY && !bad.contains(key) {
                    answered.insert(key.clone());
                }
            }
        }
    }
    for metric in &failed {
        answered.remove(metric);
    }

    let existing = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            vec![METRIC_FAILURES_SETTING.into()],
        )
        .await?;
    let mut streaks: BTreeMap<String, i64> = existing
        .as_ref()
        .and_then(|r| r.json("value"))
        .and_then(|v| v.as_object().cloned())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| {
                    v.as_i64()
                        .or_else(|| v.as_f64().map(|f| f as i64))
                        .map(|n| (k.clone(), n))
                })
                .collect()
        })
        .unwrap_or_default();

    for metric in &failed {
        let entry = streaks.entry(metric.clone()).or_insert(0);
        *entry += 1;
        let count = *entry;
        if count >= METRIC_FAILURE_STREAK {
            let message = i18n::t(
                "alert.garmin_metric_failing",
                &[("metric", metric.clone()), ("count", count.to_string())],
            );
            alerts_service::raise_alert(
                conn,
                DOMAIN,
                Severity::Warn.as_str(),
                &message,
                METRIC_ALERT_KEY,
                metric,
                false,
            )
            .await?;
        }
    }
    for metric in &answered {
        streaks.remove(metric);
        alerts_service::resolve_by_key(conn, METRIC_ALERT_KEY, metric).await?;
    }

    let value = Value::Object(
        streaks
            .iter()
            .map(|(k, v)| (k.clone(), Value::from(*v)))
            .collect(),
    );
    let now = db_now();
    if existing.is_some() {
        conn.execute(
            "UPDATE app_settings SET value = ?, updated_at = ? WHERE key = ?",
            vec![
                SqlVal::Json(value),
                sql_datetime(conn, now),
                METRIC_FAILURES_SETTING.into(),
            ],
        )
        .await?;
    } else {
        conn.execute(
            "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, ?, ?)",
            vec![
                METRIC_FAILURES_SETTING.into(),
                SqlVal::Json(value),
                sql_datetime(conn, now),
                sql_datetime(conn, now),
            ],
        )
        .await?;
    }
    Ok(())
}

/// Network phase of a sync: every upstream call happens here, with no database
/// connection or transaction open.
#[derive(Debug, Clone)]
pub struct SyncFetch {
    pub today: Date,
    pub daily_payloads: Vec<(Date, Value)>,
    pub activities: Option<Vec<Value>>,
    pub auth_error: Option<GarminError>,
}

/// Fetch the last `days` days of daily metrics + that window's activities.
/// Does not touch the database; pair with [`ingest_sync`] inside a short
/// transaction.
pub async fn fetch_sync(
    client: &dyn GarminApi,
    days: i64,
    on_date: Option<Date>,
) -> CoreResult<SyncFetch> {
    let today = on_date.unwrap_or_else(|| now_local().date());
    let start = today.checked_sub((days - 1).days()).unwrap_or(today);
    let mut daily_payloads: Vec<(Date, Value)> = Vec::new();
    let mut activities: Option<Vec<Value>> = None;
    let mut auth_error: Option<GarminError> = None;

    let mut fetch_result: Result<(), CoreError> = Ok(());
    for offset in 0..days {
        let day = start.checked_add(offset.days()).unwrap_or(start);
        match client.fetch_daily(day).await {
            Ok(raw) => daily_payloads.push((day, raw)),
            Err(e) if e.is_auth() || matches!(e, GarminError::LoginInProgress(_)) => {
                auth_error = Some(e);
                break;
            }
            Err(e) => {
                fetch_result = Err(CoreError::Internal(e.to_string()));
                break;
            }
        }
    }
    if fetch_result.is_ok() && auth_error.is_none() {
        match client.fetch_activities(start, today).await {
            Ok(list) => {
                let mut list = list;
                fetch_activity_details_best_effort(client, &mut list).await;
                activities = Some(list);
            }
            Err(e) if e.is_auth() || matches!(e, GarminError::LoginInProgress(_)) => {
                auth_error = Some(e)
            }
            Err(e) => fetch_result = Err(CoreError::Internal(e.to_string())),
        }
    }
    fetch_result?;

    Ok(SyncFetch {
        today,
        daily_payloads,
        activities,
        auth_error,
    })
}

/// Database phase of a sync: applies a completed [`SyncFetch`] and updates
/// alerts. Does not commit (the caller owns the transaction).
pub async fn ingest_sync(
    conn: &mut Conn,
    fetched: &SyncFetch,
    client: &dyn GarminWeightApi,
) -> CoreResult<SyncSummary> {
    let mut summary = SyncSummary::new();
    for (day, raw) in &fetched.daily_payloads {
        ingest_daily(conn, *day, raw.clone()).await?;
        summary.days += 1;
    }
    if !fetched.daily_payloads.is_empty() {
        let raws: Vec<Value> = fetched
            .daily_payloads
            .iter()
            .map(|(_, r)| r.clone())
            .collect();
        track_metric_failures(conn, &raws).await?;
    }
    if let Some(activities) = &fetched.activities {
        summary.activities = ingest_activities(conn, activities).await?;
    }

    if fetched.auth_error.is_none() {
        alerts_service::resolve_by_key(conn, AUTH_ALERT_KEY, "").await?;
    } else if let Some(GarminError::LoginInProgress(_)) = &fetched.auth_error {
        // Another worker is actively logging in; do not raise or resolve the auth alert.
        summary.error = Some(SYNC_BUSY.to_string());
    } else if let Some(e) = &fetched.auth_error {
        let (code, message) = match e {
            GarminError::MfaRequired(_) => ("mfa".to_string(), i18n::t("alert.garmin_mfa", &[])),
            GarminError::LoginThrottled(_) => (
                "throttled".to_string(),
                i18n::t("alert.garmin_login_throttled", &[]),
            ),
            _ => (
                "auth".to_string(),
                i18n::t(
                    "alert.garmin_auth_fail",
                    &[("error", e.message().to_string())],
                ),
            ),
        };
        summary.error = Some(code);
        alerts_service::raise_alert(
            conn,
            DOMAIN,
            Severity::Warn.as_str(),
            &message,
            AUTH_ALERT_KEY,
            "",
            false,
        )
        .await?;
    }
    refresh_token_cache_alert(conn, client, true).await?;
    Ok(summary)
}

/// Sync the last `days` days of daily metrics + that window's activities.
///
/// Convenience wrapper around [`fetch_sync`] + [`ingest_sync`]; callers that
/// own a transaction should call the two phases separately so no transaction
/// is open during network I/O.
pub async fn sync(
    conn: &mut Conn,
    client: &dyn GarminApi,
    days: i64,
    on_date: Option<Date>,
) -> CoreResult<SyncSummary> {
    let fetched = fetch_sync(client, days, on_date).await?;
    let weight_client: &dyn GarminWeightApi = client;
    ingest_sync(conn, &fetched, weight_client).await
}

// ── Light pulse ──────────────────────────────────────────────────────────────
/// Network phase of a pulse: today's summary only, with no database access.
#[derive(Debug, Clone)]
pub struct PulseFetch {
    pub day: Date,
    pub summary: Option<Value>,
    pub error: Option<String>,
}

pub async fn fetch_pulse(client: &dyn GarminApi, on_date: Option<Date>) -> CoreResult<PulseFetch> {
    let day = on_date.unwrap_or_else(|| now_local().date());
    let fresh = match client.fetch_summary(day).await {
        Ok(v) => v,
        Err(e) if matches!(e, GarminError::LoginInProgress(_)) => {
            tracing::info!(error = %e, "Garmin pulse skipped: login already in progress");
            return Ok(PulseFetch {
                day,
                summary: None,
                error: Some(SYNC_BUSY.to_string()),
            });
        }
        Err(e) if e.is_auth() => {
            tracing::warn!(error = %e, "Garmin pulse skipped");
            let code = if matches!(e, GarminError::LoginThrottled(_)) {
                "throttled"
            } else {
                "auth"
            };
            return Ok(PulseFetch {
                day,
                summary: None,
                error: Some(code.to_string()),
            });
        }
        Err(e) => return Err(CoreError::Internal(e.to_string())),
    };
    let is_empty = match &fresh {
        Value::Null => true,
        Value::Object(m) => m.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::String(s) => s.is_empty(),
        Value::Bool(b) => !*b,
        Value::Number(n) => n.as_f64() == Some(0.0),
    };
    if is_empty {
        return Ok(PulseFetch {
            day,
            summary: None,
            error: Some("empty".to_string()),
        });
    }
    Ok(PulseFetch {
        day,
        summary: Some(fresh),
        error: None,
    })
}

/// Database phase of a pulse. Does not commit.
pub async fn ingest_pulse(conn: &mut Conn, fetched: &PulseFetch) -> CoreResult<PulseSummary> {
    let mut out = PulseSummary::empty(None);
    if let Some(error) = &fetched.error {
        out.error = Some(error.clone());
        return Ok(out);
    }
    let Some(fresh) = &fetched.summary else {
        return Ok(out);
    };
    let row = ingest_daily(conn, fetched.day, json!({ "summary": fresh })).await?;
    out.steps = row.steps;
    Ok(out)
}

/// Today's summary only — one upstream call, merged into the day's bundle.
pub async fn pulse(
    conn: &mut Conn,
    client: &dyn GarminApi,
    on_date: Option<Date>,
) -> CoreResult<PulseSummary> {
    let fetched = fetch_pulse(client, on_date).await?;
    ingest_pulse(conn, &fetched).await
}

pub async fn pulse_now(
    db: &Db,
    redis: Option<&RedisHandle>,
    client: &dyn GarminApi,
) -> CoreResult<()> {
    if !client.is_configured() {
        return Ok(());
    }
    let lock = pull_lock(redis).await;
    if let Some(err) = lock.error() {
        return Err(CoreError::Internal(format!(
            "Garmin pull lock error: {err}"
        )));
    }
    if !lock.acquired() {
        tracing::info!("Garmin pulse skipped: another pull is running");
        return Ok(());
    }
    let result = async {
        let fetched = fetch_pulse(client, None).await?;
        let mut conn = db.acquire().await?;
        ingest_pulse(&mut conn, &fetched).await?;
        conn.commit().await?;
        Ok(())
    }
    .await;
    lock.release().await;
    result
}

/// When the watch last handed its data to Garmin Connect (local wall clock).
pub fn watch_synced_at(raw: &Value) -> Option<DateTime> {
    let value = dig(raw, &["summary", "lastSyncTimestampGMT"])?;
    let s = value.as_str()?;
    if s.trim().is_empty() {
        return None;
    }
    parse_iso_gmt_to_local(s)
}

pub async fn last_watch_sync(
    conn: &mut Conn,
    row: Option<&GarminDaily>,
) -> CoreResult<Option<DateTime>> {
    let Some(row) = row else { return Ok(None) };
    let Some(raw_id) = row.raw_payload_id else {
        return Ok(None);
    };
    let raw_row = conn
        .query_one(
            "SELECT * FROM raw_payloads WHERE id = ?",
            vec![raw_id.into()],
        )
        .await?;
    match raw_row {
        Some(r) => {
            let payload = r.json("payload").unwrap_or(Value::Null);
            Ok(watch_synced_at(&payload))
        }
        None => Ok(None),
    }
}

pub async fn pulse_job(
    db: &Db,
    redis: Option<&RedisHandle>,
    client: &dyn GarminApi,
) -> CoreResult<()> {
    let mut conn = db.acquire().await?;
    let prefs = vitals_settings::prefs::get_prefs(&mut conn).await?;
    drop(conn);
    let pulse_seconds = prefs
        .get("pulse_seconds")
        .and_then(|v| v.as_i64())
        .unwrap_or(900);
    if pulse_seconds == 0 {
        return Ok(());
    }
    let start_hour = prefs
        .get("pulse_start_hour")
        .and_then(|v| v.as_i64())
        .unwrap_or(8);
    let end_hour = prefs
        .get("pulse_end_hour")
        .and_then(|v| v.as_i64())
        .unwrap_or(24);
    let hour = now_local().hour() as i64;
    if !(start_hour <= hour && hour < end_hour) {
        return Ok(());
    }
    pulse_now(db, redis, client).await
}

// ── Health Auto Export (backup channel) ──────────────────────────────────────
pub const HAE_METRIC_MAP: &[(&str, &str, &str)] = &[
    ("step_count", "steps", "sum"),
    ("active_energy", "active_calories", "sum"),
    ("basal_energy_burned", "bmr_calories", "sum"),
    ("resting_heart_rate", "resting_hr", "mean"),
    ("heart_rate_variability", "hrv_avg", "mean"),
    ("respiratory_rate", "avg_respiration", "mean"),
    ("blood_oxygen_saturation", "spo2_avg", "mean"),
    ("sleep_analysis", "sleep_seconds", "sum"),
];
pub const HAE_INT_COLUMNS: &[&str] = &[
    "steps",
    "active_calories",
    "bmr_calories",
    "resting_hr",
    "sleep_seconds",
];
pub const KJ_PER_KCAL: f64 = 4.184;

pub fn hae_point_value(name: &str, units: Option<&str>, point: &Value) -> Option<f64> {
    let mut qty = non_null(point.get("qty")).cloned();
    if name == "sleep_analysis" && qty.is_none() {
        qty = first(&[point.get("totalSleep"), point.get("asleep")]).cloned();
    }
    let mut value = num(qty.as_ref())?;
    let unit = units.unwrap_or("").trim().to_lowercase();
    if (name == "active_energy" || name == "basal_energy_burned") && unit == "kj" {
        value /= KJ_PER_KCAL;
    }
    if name == "sleep_analysis" {
        value *= if matches!(unit.as_str(), "min" | "mins" | "minutes") {
            60.0
        } else {
            3600.0
        };
    }
    if name == "blood_oxygen_saturation" && value <= 1.0 {
        value *= 100.0;
    }
    Some(value)
}

pub fn parse_hae_date(value: Option<&Value>) -> Option<Date> {
    let v = non_null(value)?;
    let text = match v {
        Value::String(s) => {
            if s.is_empty() {
                return None;
            }
            s.clone()
        }
        Value::Bool(false) => return None,
        Value::Number(n) => {
            if n.as_f64() == Some(0.0) {
                return None;
            }
            n.to_string()
        }
        other => other.to_string(),
    };
    let prefix: String = text.chars().take(10).collect();
    Date::strptime("%Y-%m-%d", &prefix).ok()
}

/// `date -> {column -> value}` for a Health Auto Export metrics list.
pub fn hae_daily_fields(metrics: &[Value]) -> BTreeMap<Date, BTreeMap<String, f64>> {
    let mut sums: BTreeMap<Date, BTreeMap<String, Vec<f64>>> = BTreeMap::new();
    for metric in metrics {
        let Some(m) = metric.as_object() else {
            continue;
        };
        let Some(name) = m.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some((_, column, _)) = HAE_METRIC_MAP.iter().find(|(n, _, _)| *n == name) else {
            continue;
        };
        let units = m.get("units").and_then(|v| v.as_str());
        if let Some(data) = m.get("data").and_then(|v| v.as_array()) {
            for point in data {
                if !point.is_object() {
                    continue;
                }
                let Some(day) = parse_hae_date(point.get("date")) else {
                    continue;
                };
                if let Some(value) = hae_point_value(name, units, point) {
                    sums.entry(day)
                        .or_default()
                        .entry((*column).to_string())
                        .or_default()
                        .push(value);
                }
            }
        }
    }
    let mut out = BTreeMap::new();
    for (day, columns) in sums {
        let mut fields = BTreeMap::new();
        for (column, values) in columns {
            let how = HAE_METRIC_MAP
                .iter()
                .find(|(_, c, _)| *c == column)
                .map(|(_, _, h)| *h)
                .unwrap_or("sum");
            let total = if how == "sum" {
                values.iter().sum::<f64>()
            } else {
                values.iter().sum::<f64>() / values.len() as f64
            };
            let rounded = if HAE_INT_COLUMNS.contains(&column.as_str()) {
                python_round_int(total).map(|v| v as f64).unwrap_or(0.0)
            } else {
                round_dec(total, 2)
            };
            fields.insert(column, rounded);
        }
        out.insert(day, fields);
    }
    out
}

// Python's json.dumps(sort_keys=True) uses ASCII escapes, including surrogate
// pairs. Existing uploads must keep their identity across a server switch.
fn quoted_ascii(s: &str, out: &mut String) {
    for unit in serde_json::to_string(s)
        .expect("JSON string")
        .encode_utf16()
    {
        if unit < 0x7f {
            out.push(unit as u8 as char);
        } else {
            write!(out, "\\u{unit:04x}").unwrap();
        }
    }
}

fn canonical_json(v: &Value, out: &mut String) {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                quoted_ascii(k, out);
                out.push_str(": ");
                canonical_json(&map[*k], out);
            }
            out.push('}');
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                canonical_json(item, out);
            }
            out.push(']');
        }
        Value::String(s) => quoted_ascii(s, out),
        Value::Number(n) if n.is_f64() => {
            let value = n.as_f64().unwrap();
            // Python switches to scientific notation outside [1e-4, 1e16).
            if value != 0.0 && !(1e-4..1e16).contains(&value.abs()) {
                let scientific = format!("{value:e}");
                let (digits, exponent) = scientific.split_once('e').unwrap();
                write!(out, "{digits}e{:+03}", exponent.parse::<i32>().unwrap()).unwrap();
            } else {
                write!(out, "{value:?}").unwrap();
            }
        }
        other => out.push_str(&other.to_string()),
    }
}

fn hae_digest(payload: &Value) -> String {
    let mut canonical = String::new();
    canonical_json(payload, &mut canonical);
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex.chars().take(32).collect()
}

fn hae_apply_field(row: &mut GarminDaily, column: &str, value: f64) {
    let as_i = || python_round_int(value).unwrap_or(0);
    match column {
        "steps" => row.steps = Some(as_i()),
        "active_calories" => row.active_calories = Some(as_i()),
        "bmr_calories" => row.bmr_calories = Some(as_i()),
        "resting_hr" => row.resting_hr = Some(as_i()),
        "hrv_avg" => row.hrv_avg = Some(value),
        "avg_respiration" => row.avg_respiration = Some(value),
        "spo2_avg" => row.spo2_avg = Some(value),
        "sleep_seconds" => row.sleep_seconds = Some(as_i()),
        _ => {}
    }
}

/// Ingest a Health Auto Export JSON dump into `garmin_daily` rows.
pub async fn ingest_health_auto_export(
    conn: &mut Conn,
    payload: &Value,
) -> CoreResult<HaeImportResult> {
    let metrics = dig(payload, &["data", "metrics"])
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .or_else(|| payload.get("metrics").and_then(Value::as_array))
        .map(Vec::as_slice)
        .unwrap_or_default();
    let by_date = hae_daily_fields(metrics);
    let digest = hae_digest(payload);
    let external_id = format!("hae:upload:{digest}");
    let now = db_now();
    let raw_row = raw_payload_service::upsert_raw_payload(
        conn,
        DOMAIN,
        SOURCE_HEALTH_AUTO_EXPORT,
        &external_id,
        payload.clone(),
    )
    .await?;
    let raw_id = raw_row.int("id");

    let mut written = 0usize;
    for (day, fields) in by_date {
        let mut row = match get_daily(conn, day).await? {
            Some(r) => r,
            None => {
                let mut r = GarminDaily::new(day);
                r.source = SOURCE_HEALTH_AUTO_EXPORT.to_string();
                r
            }
        };
        let is_new = row.id == 0;
        let backup_owns_day = row.source == SOURCE_HEALTH_AUTO_EXPORT;
        if backup_owns_day {
            row.raw_payload_id = raw_id;
        }
        for (key, value) in &fields {
            if backup_owns_day || row.column_is_null(key) {
                hae_apply_field(&mut row, key, *value);
            }
        }
        if is_new {
            if row.source != SOURCE_HEALTH_AUTO_EXPORT {
                row.source = SOURCE_HEALTH_AUTO_EXPORT.to_string();
            }
            insert_daily_row(conn, &mut row, now).await?;
        } else {
            update_daily_row(conn, &row, now).await?;
        }
        written += 1;
    }
    if let Some(id) = raw_id {
        set_raw_processed(conn, id).await?;
    }
    Ok(HaeImportResult { dates: written })
}

// ── Reads / advice ───────────────────────────────────────────────────────────
/// Minutes of `on_date`'s night spent below [`SPO2_FLOOR`], or None when the
/// night has no SpO2 curve: its lowest point alone says nothing about length.
pub async fn spo2_low_minutes(conn: &mut Conn, on_date: Date) -> CoreResult<Option<f64>> {
    let samples = list_intraday(
        conn,
        Some(on_date),
        Some(on_date),
        Some(&[SERIES_SLEEP_SPO2]),
        None,
    )
    .await?;
    if samples.is_empty() {
        return Ok(None);
    }
    let mut minutes = 0.0;
    for (i, sample) in samples.iter().enumerate() {
        if sample.value >= SPO2_FLOOR {
            continue;
        }
        let gap = samples.get(i + 1).map_or(1.0, |next| {
            next.ts.duration_since(sample.ts).as_secs_f64() / 60.0
        });
        minutes += gap.clamp(0.0, SPO2_SAMPLE_MAX_MINUTES);
    }
    Ok(Some(minutes))
}

/// [`recovery_advice`] for a stored day, with the length of its SpO2 dips.
pub async fn recovery_advice_for(
    conn: &mut Conn,
    daily: Option<&GarminDaily>,
) -> CoreResult<Option<String>> {
    let low_minutes = match daily {
        Some(day) => spo2_low_minutes(conn, day.date).await?,
        None => None,
    };
    Ok(recovery_advice(daily, low_minutes))
}

/// Passive recovery hint for the training block, or None when recovery is fine.
pub fn recovery_advice(
    daily: Option<&GarminDaily>,
    spo2_low_minutes: Option<f64>,
) -> Option<String> {
    let daily = daily?;
    let mut notes: Vec<String> = Vec::new();
    if let Some(score) = daily.sleep_score {
        if (score as f64) < SLEEP_SCORE_FLOOR {
            notes.push(i18n::t(
                "alert.recovery_sleep",
                &[("score", score.to_string())],
            ));
        }
    }
    let has_sleep = daily.sleep_seconds.is_some_and(|s| s > 0);
    if has_sleep {
        if let Some(bb) = daily.body_battery_high {
            if (bb as f64) < BODY_BATTERY_FLOOR {
                notes.push(i18n::t(
                    "alert.recovery_battery",
                    &[("value", bb.to_string())],
                ));
            }
        }
    }
    if let Some(minutes) = spo2_low_minutes.filter(|m| *m >= SPO2_LOW_MINUTES) {
        notes.push(i18n::t(
            "alert.recovery_spo2",
            &[("minutes", format!("{minutes:.0}"))],
        ));
    }
    if let Some(bd) = &daily.breathing_disruption {
        if !bd.is_empty() && bd != "NONE" {
            notes.push(i18n::t("alert.recovery_breathing", &[]));
        }
    }
    if notes.is_empty() {
        return None;
    }
    Some(format!(
        "{}{}{}",
        i18n::t("alert.recovery_prefix", &[]),
        notes.join(", "),
        i18n::t("alert.recovery_suffix", &[])
    ))
}

pub async fn list_daily(conn: &mut Conn, limit: i64) -> CoreResult<Vec<GarminDaily>> {
    let sql = format!(
        "SELECT {} FROM garmin_daily ORDER BY date DESC LIMIT ?",
        daily_select_columns()
    );
    let rows = conn.query_all(&sql, vec![limit.into()]).await?;
    rows.iter().map(GarminDaily::from_row).collect()
}

pub async fn list_daily_between(
    conn: &mut Conn,
    start: Date,
    end: Date,
) -> CoreResult<Vec<GarminDaily>> {
    let sql = format!(
        "SELECT {} FROM garmin_daily WHERE date >= ? AND date <= ? ORDER BY date",
        daily_select_columns()
    );
    let rows = conn.query_all(&sql, vec![start.into(), end.into()]).await?;
    rows.iter().map(GarminDaily::from_row).collect()
}

/// His own corridor per metric: mean ± one population stdev of the days
/// strictly before `today` in the window.
pub fn norms_from(
    rows: &[GarminDaily],
    today: Date,
    window: i64,
    minimum: usize,
) -> BTreeMap<String, Norm> {
    let past: Vec<&GarminDaily> = rows
        .iter()
        .filter(|r| {
            let diff = r
                .date
                .until(today)
                .map(|s| i64::from(s.get_days()))
                .unwrap_or(0);
            diff > 0 && diff <= window
        })
        .collect();
    let mut norms = BTreeMap::new();
    for (key, column, better) in NORM_METRICS {
        let values: Vec<f64> = past.iter().filter_map(|r| r.metric_value(column)).collect();
        if values.len() < minimum {
            continue;
        }
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        let variance = values
            .iter()
            .map(|v| {
                let d = *v - mean;
                d * d
            })
            .sum::<f64>()
            / values.len() as f64;
        let spread = variance.sqrt();
        norms.insert(
            (*key).to_string(),
            Norm {
                mean: round_dec(mean, 1),
                sd: round_dec(spread, 2),
                lo: round_dec(mean - spread, 1),
                hi: round_dec(mean + spread, 1),
                better: *better,
                days: values.len(),
            },
        );
    }
    norms
}

pub async fn personal_norms(
    conn: &mut Conn,
    today: Date,
    window: i64,
    minimum: usize,
) -> CoreResult<BTreeMap<String, Norm>> {
    let start = today.checked_sub(window.days()).unwrap_or(today);
    let end = today.checked_sub(1.days()).unwrap_or(today);
    let rows = list_daily_between(conn, start, end).await?;
    Ok(norms_from(&rows, today, window, minimum))
}

pub async fn list_nights(conn: &mut Conn, limit: i64) -> CoreResult<Vec<GarminDaily>> {
    let sql = format!(
        "SELECT {} FROM garmin_daily WHERE sleep_seconds IS NOT NULL ORDER BY date DESC LIMIT ?",
        daily_select_columns()
    );
    let rows = conn.query_all(&sql, vec![limit.into()]).await?;
    rows.iter().map(GarminDaily::from_row).collect()
}

pub async fn list_activities(conn: &mut Conn, limit: i64) -> CoreResult<Vec<GarminActivity>> {
    let rows = conn
        .query_all(
            "SELECT * FROM garmin_activities ORDER BY date DESC, start_time DESC LIMIT ?",
            vec![limit.into()],
        )
        .await?;
    rows.iter().map(GarminActivity::from_row).collect()
}

pub async fn list_intraday(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
    series_types: Option<&[&str]>,
    limit: Option<i64>,
) -> CoreResult<Vec<GarminIntraday>> {
    let mut sql = "SELECT * FROM garmin_intraday WHERE 1 = 1".to_string();
    let mut params: Vec<SqlVal> = Vec::new();
    if let Some(s) = start {
        sql.push_str(" AND date >= ?");
        params.push(s.into());
    }
    if let Some(e) = end {
        sql.push_str(" AND date <= ?");
        params.push(e.into());
    }
    if let Some(types) = series_types {
        if !types.is_empty() {
            sql.push_str(" AND series_type IN (");
            for (i, t) in types.iter().enumerate() {
                if i > 0 {
                    sql.push(',');
                }
                sql.push('?');
                params.push((*t).into());
            }
            sql.push(')');
        }
    }
    sql.push_str(" ORDER BY ts, series_type");
    if let Some(l) = limit {
        sql.push_str(" LIMIT ?");
        params.push(l.into());
    }
    let rows = conn.query_all(&sql, params).await?;
    rows.iter().map(GarminIntraday::from_row).collect()
}

pub async fn intraday_series_map(
    conn: &mut Conn,
    on_date: Date,
    series_types: Option<&[&str]>,
) -> CoreResult<BTreeMap<String, Vec<IntradayPoint>>> {
    let rows = list_intraday(conn, Some(on_date), Some(on_date), series_types, None).await?;
    let mut out: BTreeMap<String, Vec<IntradayPoint>> = BTreeMap::new();
    for row in rows {
        out.entry(row.series_type).or_default().push(IntradayPoint {
            ts: iso_naive(row.ts),
            value: row.value,
        });
    }
    Ok(out)
}

const REPORTED_DAILY_COLS: &[&str] = &[
    "sleep_score",
    "sleep_seconds",
    "resting_hr",
    "hrv_avg",
    "body_battery_high",
    "avg_stress",
    "steps",
    "active_calories",
];

pub async fn latest_daily(
    conn: &mut Conn,
    before_or_on: Option<Date>,
) -> CoreResult<Option<GarminDaily>> {
    let any_cols = REPORTED_DAILY_COLS
        .iter()
        .map(|c| format!("{c} IS NOT NULL"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let sql = match before_or_on {
        Some(_) => format!(
            "SELECT {} FROM garmin_daily WHERE ({any_cols}) AND date <= ? ORDER BY date DESC LIMIT 1",
            daily_select_columns()
        ),
        None => format!(
            "SELECT {} FROM garmin_daily WHERE ({any_cols}) ORDER BY date DESC LIMIT 1",
            daily_select_columns()
        ),
    };
    let params = match before_or_on {
        Some(d) => vec![d.into()],
        None => vec![],
    };
    let row = conn.query_one(&sql, params).await?;
    match row {
        Some(r) => Ok(Some(GarminDaily::from_row(&r)?)),
        None => Ok(None),
    }
}

pub async fn adjacent_night_dates(
    conn: &mut Conn,
    on_date: Date,
) -> CoreResult<(Option<Date>, Option<Date>)> {
    let prev = conn
        .query_one(
            "SELECT date FROM garmin_daily WHERE sleep_seconds IS NOT NULL AND date < ? \
             ORDER BY date DESC LIMIT 1",
            vec![on_date.into()],
        )
        .await?;
    let next = conn
        .query_one(
            "SELECT date FROM garmin_daily WHERE sleep_seconds IS NOT NULL AND date > ? \
             ORDER BY date ASC LIMIT 1",
            vec![on_date.into()],
        )
        .await?;
    Ok((
        prev.and_then(|r| r.opt_date("date")),
        next.and_then(|r| r.opt_date("date")),
    ))
}

pub async fn daily_count(conn: &mut Conn) -> CoreResult<i64> {
    let row = conn
        .query_one(
            "SELECT COUNT(*) AS v FROM garmin_daily WHERE sleep_score IS NOT NULL \
             OR resting_hr IS NOT NULL OR hrv_avg IS NOT NULL",
            vec![],
        )
        .await?;
    Ok(row.and_then(|r| r.int("v")).unwrap_or(0))
}

// ── Scheduler jobs ───────────────────────────────────────────────────────────
pub async fn sync_job(
    db: &Db,
    redis: Option<&RedisHandle>,
    client: &dyn GarminApi,
    days: i64,
) -> CoreResult<Option<SyncSummary>> {
    if !client.is_configured() {
        return Ok(None);
    }
    let lock = pull_lock(redis).await;
    if let Some(err) = lock.error() {
        return Err(CoreError::Internal(format!(
            "Garmin pull lock error: {err}"
        )));
    }
    if !lock.acquired() {
        tracing::info!("Garmin sync skipped: another pull is running");
        return Ok(Some(SyncSummary::busy()));
    }
    let result = async {
        let fetched = fetch_sync(client, days, None).await?;
        let mut conn = db.acquire().await?;
        let lang = vitals_settings::language_service::get_language(&mut conn, redis).await;
        let weight_client: &dyn GarminWeightApi = client;
        let summary =
            i18n::with_lang(lang, ingest_sync(&mut conn, &fetched, weight_client)).await?;
        conn.commit().await?;
        if let Some(redis) = redis {
            if summary.error.is_none() {
                let epoch = Timestamp::now().as_second();
                redis
                    .set("sync:last_success:garmin", &epoch.to_string())
                    .await;
            }
        }
        Ok(Some(summary))
    }
    .await;
    lock.release().await;
    result
}

// Re-exported for callers/tests that need the configured timezone.
pub fn local_timestamp_ms(dt: DateTime) -> i64 {
    let utc = local_naive_to_utc(dt);
    (utc.as_microsecond() as f64 / 1000.0).round() as i64
}
