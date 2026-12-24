//! What the environment domain hands to the surfaces that read the whole lake:
//! the MCP tools, the AI digest and the exports.
//!
//! The storage layer answers in its own result types, with instants in UTC. A
//! model reading the answer reasons in the owner's wall clock, so everything
//! leaving here is shaped for a reader: local times, nulls pruned, numbers
//! rounded to what a sensor can claim, and any cut made to keep an answer small
//! said out loud (`truncated` plus how to get the rest).
//!
//! Ported from `vitals/services/environment_context.py`.

use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ToSpan};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

use vitals_core::db::{Conn, DbRow, DbRowHelpers};
use vitals_core::timeutils::{as_utc, local_naive_to_utc, now_local, to_local_naive, today_local};
use vitals_core::CoreResult;
use vitals_settings::modules_service;

use crate::config;
use crate::live as env_live;
use crate::queries;
use crate::rollup::{load_rows, SampleRow};
use crate::settings::{self as env_settings, EnvSettings};
use crate::types::{NightSummary, Point, Resolution};
use crate::util::{py_round, py_round_int};

// Nights a report carries — the current period and the one before it.
pub const NIGHTS_LIMIT: i64 = 62;

// How far one history call may reach, by granularity (days), and how many points.
pub fn history_days(granularity: &str) -> Option<i64> {
    match granularity {
        "hour" => Some(31),
        "minute" => Some(2),
        _ => None,
    }
}

pub fn history_default_days(granularity: &str) -> i64 {
    match granularity {
        "minute" => 1,
        _ => 7,
    }
}

pub const MAX_POINTS: i64 = 3000;

pub const ALERT_HOURS_MAX: i64 = 168;

/// The blocks `export_blocks` writes when the caller names none (Python's
/// default argument).
pub const DEFAULT_EXPORT_BLOCKS: &[&str] = &["environment_nights", "environment_hours"];

// ── shaping ──────────────────────────────────────────────────────────────────

/// Drop nulls and groups that end up empty — an absent field is cheaper to read
/// than a null, and says the same. Zero and the empty string are values.
pub fn prune(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                let cleaned = prune(item);
                if cleaned.is_null() {
                    continue;
                }
                if let Value::Object(ref inner) = cleaned {
                    if inner.is_empty() {
                        continue;
                    }
                }
                out.insert(key, cleaned);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(prune).collect()),
        other => other,
    }
}

fn int(value: Option<f64>) -> Option<i64> {
    value.map(py_round_int)
}

fn r1(value: Option<f64>) -> Option<f64> {
    value.map(|v| py_round(v, 1))
}

fn opt_num(value: Option<f64>) -> Value {
    value.map(|v| json!(v)).unwrap_or(Value::Null)
}

fn opt_int(value: Option<i64>) -> Value {
    value.map(Value::from).unwrap_or(Value::Null)
}

/// Local naive ISO with minutes (or seconds) precision.
pub fn local_iso(value: Option<Timestamp>, seconds: bool) -> Option<String> {
    let naive = to_local_naive(value)?;
    Some(if seconds {
        naive.strftime("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        naive.strftime("%Y-%m-%dT%H:%M").to_string()
    })
}

pub fn local_iso_naive(value: Option<DateTime>, seconds: bool) -> Option<String> {
    let naive = value?;
    Some(if seconds {
        naive.strftime("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        naive.strftime("%Y-%m-%dT%H:%M").to_string()
    })
}

pub fn timezone() -> String {
    config::timezone()
}

fn station_or_default(station_id: Option<&str>) -> String {
    config::resolve_station(station_id)
}

fn local_midnight_utc(day: Date) -> Timestamp {
    local_naive_to_utc(day.to_datetime(Time::MIN))
}

/// The owner's own lines a night is read against.
pub fn night_thresholds(settings: &EnvSettings) -> Value {
    let full = settings.thresholds_dict();
    let mut out = Map::new();
    for key in [
        "co2_ok_max",
        "co2_warn",
        "co2_bad",
        "temp_sleep_min",
        "temp_sleep_max",
        "rh_min",
        "rh_max",
    ] {
        if let Some(value) = full.get(key) {
            out.insert(key.to_string(), value.clone());
        }
    }
    Value::Object(out)
}

fn spread(min: Option<f64>, mean: Option<f64>, max: Option<f64>) -> Value {
    let mut map = Map::new();
    map.insert("min".into(), opt_num(r1(min)));
    map.insert("mean".into(), opt_num(r1(mean)));
    map.insert("max".into(), opt_num(r1(max)));
    Value::Object(map)
}

/// One night as the surfaces show it. A night with no readings is just its
/// date, window and a zero.
pub fn night_dict(summary: &NightSummary, basis: Option<&str>) -> Value {
    let mut window = Map::new();
    window.insert(
        "start".into(),
        local_iso(Some(summary.window.start), false)
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    window.insert(
        "end".into(),
        local_iso(Some(summary.window.end), false)
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    let basis = basis
        .map(|b| b.to_string())
        .or_else(|| summary.window.basis.clone());
    if let Some(basis) = basis {
        window.insert("basis".into(), Value::String(basis));
    }
    if summary.samples == 0 {
        return json!({
            "date": summary.date.strftime("%Y-%m-%d").to_string(),
            "window": Value::Object(window),
            "samples": 0,
        });
    }

    let co2 = {
        let mut map = Map::new();
        map.insert("median".into(), opt_int(int(summary.co2.median)));
        map.insert("p90".into(), opt_int(int(summary.co2.p90)));
        map.insert("max".into(), opt_int(int(summary.co2.max)));
        map.insert(
            "minutes_above_warn".into(),
            opt_num(r1(Some(summary.co2.minutes_above_warn))),
        );
        map.insert(
            "minutes_above_bad".into(),
            opt_num(r1(Some(summary.co2.minutes_above_bad))),
        );
        Value::Object(map)
    };

    prune(json!({
        "date": summary.date.strftime("%Y-%m-%d").to_string(),
        "window": Value::Object(window),
        "samples": summary.samples,
        "coverage_pct": opt_num(r1(Some(summary.coverage_pct))),
        "co2": co2,
        "temperature": spread(summary.temperature.min, summary.temperature.mean, summary.temperature.max),
        "humidity": spread(summary.humidity.min, summary.humidity.mean, summary.humidity.max),
    }))
}

// ── live ─────────────────────────────────────────────────────────────────────

pub async fn live_view(
    conn: &mut Conn,
    redis: Option<&vitals_runtime::RedisHandle>,
) -> CoreResult<Value> {
    let prefs = env_settings::get_settings(conn).await;
    let state = match env_live::get_live(conn, redis, None, None).await {
        Ok(state) => state,
        Err(err) => {
            if redis.is_none() {
                return Err(err);
            }
            tracing::warn!("environment: live cache unavailable; reading the database: {err}");
            env_live::get_live(conn, None, None, None).await?
        }
    };
    let state = state.unwrap_or_default();
    let dict = state.to_dict();
    let mut station = match dict.get("station").cloned() {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    station.insert(
        "last_seen_at".into(),
        local_iso(state.station.last_seen_at, true)
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    let now = dict.get("now").cloned().unwrap_or_else(|| json!({}));
    let mut out = Map::new();
    out.insert("station".into(), Value::Object(station));
    out.insert("now".into(), now);
    let mut out = match prune(Value::Object(out)) {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    out.insert("thresholds".into(), prefs.thresholds_dict());
    out.insert("timezone".into(), Value::String(timezone()));
    Ok(Value::Object(out))
}

// ── history ──────────────────────────────────────────────────────────────────

pub async fn history_view(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
    granularity: &str,
    limit: i64,
) -> CoreResult<Value> {
    let Some(max_days) = history_days(granularity) else {
        return Ok(json!({
            "error": format!(
                "granularity must be 'hour' or 'minute', got '{granularity}' (raw samples are not exposed)"
            )
        }));
    };

    let mut end = end.unwrap_or_else(today_local);
    let start = start.unwrap_or_else(|| end - (history_default_days(granularity) - 1).days());
    if start > end {
        return Ok(json!({"error": "start_date is after end_date"}));
    }

    let mut hints: Vec<String> = Vec::new();
    let mut cut = false;
    if (end - start).get_days() as i64 + 1 > max_days {
        end = start + (max_days - 1).days();
        cut = true;
        hints.push(format!(
            "{granularity} granularity covers at most {max_days} days: the window was cut to its \
             first {max_days} — call again with a later start_date for the rest."
        ));
    }

    let limit = limit.clamp(1, MAX_POINTS);
    let start_utc = local_midnight_utc(start);
    let end_utc = local_midnight_utc(end + 1.days());

    // Per-minute data is served for at most 48 hours; two local days are 49 when
    // the clocks go back. Say what the rows are rather than label hours as minutes.
    let requested = Resolution::parse(granularity).unwrap_or(Resolution::Minute);
    let mut granularity_owned = granularity.to_string();
    let served = queries::effective_resolution(start_utc, end_utc, requested);
    if served.as_str() != granularity {
        hints.push(format!(
            "This window is longer than 48 hours, so hourly means are returned instead of {granularity} values."
        ));
        granularity_owned = served.as_str().to_string();
    }

    let prefs = env_settings::get_settings(conn).await;
    let (mut points, coverage) = queries::series_and_coverage(
        conn,
        start_utc,
        end_utc,
        Resolution::parse(&granularity_owned).unwrap_or(Resolution::Hour),
        None,
    )
    .await?;
    let available = points.len();
    if available as i64 > limit {
        points.truncate(limit as usize);
        cut = true;
        hints.push(format!(
            "Returned the first {limit} of {available} points — narrow start_date/end_date or raise \
             limit (max {MAX_POINTS})."
        ));
    }

    let (columns, rows) = columnar(&points, &granularity_owned);
    let mut out = Map::new();
    out.insert("granularity".into(), Value::String(granularity_owned));
    out.insert("timezone".into(), Value::String(timezone()));
    out.insert(
        "window".into(),
        json!({
            "start": start.strftime("%Y-%m-%d").to_string(),
            "end": end.strftime("%Y-%m-%d").to_string(),
        }),
    );
    out.insert("columns".into(), json!(columns));
    out.insert("rows".into(), Value::Array(rows));
    out.insert("count".into(), json!(out_count(&out)));
    out.insert("coverage_pct".into(), opt_num(r1(Some(coverage))));
    out.insert("truncated".into(), json!(cut));
    out.insert("thresholds".into(), prefs.thresholds_dict());
    if available as i64 > out.get("count").and_then(Value::as_i64).unwrap_or(0) {
        out.insert("available".into(), json!(available));
    }
    if !hints.is_empty() {
        out.insert("hint".into(), Value::String(hints.join(" ")));
    }
    Ok(Value::Object(out))
}

fn out_count(map: &Map<String, Value>) -> i64 {
    map.get("rows")
        .and_then(Value::as_array)
        .map(|rows| rows.len() as i64)
        .unwrap_or(0)
}

fn columnar(points: &[Point], granularity: &str) -> (Vec<&'static str>, Vec<Value>) {
    type Getter = fn(&Point) -> Value;
    let spec: Vec<(&'static str, Getter, bool)> = vec![
        (
            "ts",
            |p| Value::String(local_iso(Some(p.ts), false).unwrap_or_default()),
            true,
        ),
        ("co2_ppm", |p| opt_int(int(p.co2_ppm)), true),
        (
            "co2_max",
            |p| opt_int(int(p.co2_max)),
            granularity == "hour",
        ),
        (
            "co2_min",
            |p| opt_int(int(p.co2_min)),
            granularity == "hour",
        ),
        ("temperature_c", |p| opt_num(r1(p.temperature_c)), true),
        ("humidity_pct", |p| opt_num(r1(p.humidity_pct)), true),
        ("lux", |p| opt_num(r1(p.lux)), false),
    ];
    let table: Vec<Vec<Value>> = points
        .iter()
        .map(|p| spec.iter().map(|(_, get, _)| get(p)).collect())
        .collect();
    let core = ["ts", "co2_ppm", "temperature_c", "humidity_pct"];
    let mut keep: Vec<usize> = Vec::new();
    for (i, (name, _, wanted)) in spec.iter().enumerate() {
        let any_value = table.iter().any(|row| !row[i].is_null());
        let include = if *wanted {
            core.contains(name) || any_value
        } else {
            any_value
        };
        if include {
            keep.push(i);
        }
    }
    let columns: Vec<&'static str> = keep.iter().map(|i| spec[*i].0).collect();
    let rows: Vec<Value> = table
        .into_iter()
        .map(|row| Value::Array(keep.iter().map(|i| row[*i].clone()).collect()))
        .collect();
    (columns, rows)
}

// ── nights ───────────────────────────────────────────────────────────────────

pub async fn night_view(conn: &mut Conn, on_date: Date) -> CoreResult<Value> {
    let prefs = env_settings::get_settings(conn).await;
    let summary = night_for_date(conn, on_date, None).await?;
    let mut out = match night_dict(&summary, None) {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    out.insert("thresholds".into(), night_thresholds(&prefs));
    out.insert("timezone".into(), Value::String(timezone()));
    if summary.samples == 0 {
        out.insert(
            "note".into(),
            Value::String("No station readings for this night window.".to_string()),
        );
    }
    Ok(Value::Object(out))
}

async fn sample_dates(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
    station_id: &str,
) -> CoreResult<Vec<Date>> {
    let mut sql =
        String::from("SELECT DISTINCT date FROM environment_samples WHERE station_id = ?");
    if !conn.is_postgres() {
        sql=String::from("SELECT DISTINCT date FROM (SELECT station_id,date FROM environment_samples UNION ALL SELECT station_id,date FROM environment_archive) WHERE station_id=?");
    }
    let mut params: Vec<vitals_core::SqlVal> = vec![station_id.into()];
    if let Some(start) = start {
        sql.push_str(" AND date >= ?");
        params.push(start.into());
    }
    if let Some(end) = end {
        sql.push_str(" AND date <= ?");
        params.push(end.into());
    }
    sql.push_str(" ORDER BY date");
    let rows = conn.query_all(&sql, params).await?;
    Ok(rows.iter().filter_map(|row| row.date("date")).collect())
}

/// Summaries of the nights between `start` and `end` (either may be open) that
/// have station data, oldest first. With more than `limit`, the newest are kept
/// and the second element says so.
pub async fn nights(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
    limit: Option<i64>,
    station_id: Option<&str>,
) -> CoreResult<(Vec<NightSummary>, bool)> {
    let station_id = station_or_default(station_id);
    let mut days = sample_dates(conn, start, end, &station_id).await?;

    let truncated = limit.map(|l| days.len() as i64 > l).unwrap_or(false);
    if let Some(limit) = limit {
        if truncated {
            // Python's `days[-limit:]`: limit 0 slices from the start.
            let keep = if limit <= 0 {
                days.len()
            } else {
                (limit as usize).min(days.len())
            };
            days = days[days.len() - keep..].to_vec();
        }
    }
    let sleep_windows = if let (Some(first), Some(last)) = (days.first(), days.last()) {
        sleep_windows(conn, *first, *last).await?
    } else {
        HashMap::new()
    };
    let found = nights_from_windows(conn, &days, &sleep_windows, &station_id).await?;
    Ok((found, truncated))
}

async fn nights_from_windows(
    conn: &mut Conn,
    days: &[Date],
    sleep_windows: &HashMap<Date, (Timestamp, Timestamp)>,
    station_id: &str,
) -> CoreResult<Vec<NightSummary>> {
    if days.is_empty() {
        return Ok(Vec::new());
    }
    let cfg = env_settings::get_settings(conn).await;
    let now = vitals_core::timeutils::now_utc();
    struct NightWindowSpec {
        day: Date,
        window: (Timestamp, Timestamp),
        basis: &'static str,
    }
    let specs: Vec<NightWindowSpec> = days
        .iter()
        .map(|&day| match sleep_windows.get(&day).copied() {
            Some(window) => NightWindowSpec {
                day,
                window,
                basis: BASIS_SLEEP,
            },
            None => NightWindowSpec {
                day,
                window: queries::night_window(day, &cfg),
                basis: BASIS_CLOCK,
            },
        })
        .collect();
    let min_start = specs.iter().map(|spec| spec.window.0).min();
    let max_end = specs.iter().map(|spec| spec.window.1).max();
    let all_rows = match (min_start, max_end) {
        (Some(lo), Some(hi)) if lo < hi => load_rows(conn, station_id, lo, hi).await?,
        _ => Vec::new(),
    };

    let mut found = Vec::new();
    for spec in specs {
        let start_idx = all_rows.partition_point(|r| r.ts < spec.window.0);
        let end_idx = all_rows.partition_point(|r| r.ts < spec.window.1);
        let slice = &all_rows[start_idx..end_idx];
        let mut summary = queries::summarize(slice, spec.day, spec.window, &cfg, now);
        summary.window.basis = Some(spec.basis.to_string());
        // A date with samples only in the afternoon has no night to report.
        if summary.samples > 0 {
            found.push(summary);
        }
    }
    Ok(found)
}

// Below this share of the window a night's numbers describe the part the
// station saw, not the night — so no verdict is drawn from it and it is no
// one's baseline.
pub const COVERAGE_ADEQUATE_PCT: f64 = 80.0;

// The owner's own recent nights the brief compares last night with, and the
// fewest adequately covered ones that still make a norm.
pub const BRIEF_BASELINE_NIGHTS: i64 = 14;
pub const BRIEF_BASELINE_MIN_NIGHTS: usize = 4;

fn median(values: &[Option<f64>]) -> Option<f64> {
    let mut present: Vec<f64> = values.iter().filter_map(|v| *v).collect();
    if present.is_empty() {
        return None;
    }
    present.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = present.len();
    if n % 2 == 1 {
        Some(present[n / 2])
    } else {
        Some((present[n / 2 - 1] + present[n / 2]) / 2.0)
    }
}

// A Garmin sleep span outside these bounds is a nap, a watch left on the
// nightstand or a sync glitch — not a night to read the room against.
pub const SLEEP_WINDOW_MIN_HOURS: i64 = 2;
pub const SLEEP_WINDOW_MAX_HOURS: i64 = 16;

pub const BASIS_SLEEP: &str = "sleep";
pub const BASIS_CLOCK: &str = "clock";

/// Garmin's bed and wake times (local wall clock, as stored) as the UTC range
/// the samples are compared in; `None` when either is missing or the span is
/// not a plausible night.
pub fn sleep_window_utc(
    sleep_start: Option<DateTime>,
    sleep_end: Option<DateTime>,
) -> Option<(Timestamp, Timestamp)> {
    let start = sleep_start?;
    let end = sleep_end?;
    let span = end.duration_since(start);
    if span < SignedDuration::from_hours(SLEEP_WINDOW_MIN_HOURS)
        || span > SignedDuration::from_hours(SLEEP_WINDOW_MAX_HOURS)
    {
        return None;
    }
    Some((local_naive_to_utc(start), local_naive_to_utc(end)))
}

/// The usable Garmin sleep window of each date in `[start, end]` that has one.
pub async fn sleep_windows(
    conn: &mut Conn,
    start: Date,
    end: Date,
) -> CoreResult<HashMap<Date, (Timestamp, Timestamp)>> {
    let rows = conn
        .query_all(
            "SELECT date, sleep_start, sleep_end FROM garmin_daily \
             WHERE date >= ? AND date <= ? AND sleep_start IS NOT NULL AND sleep_end IS NOT NULL",
            vitals_core::params![start, end],
        )
        .await?;
    let mut out = HashMap::new();
    for row in rows {
        let Some(day) = row.date("date") else {
            continue;
        };
        let window = sleep_window_utc(row.datetime("sleep_start"), row.datetime("sleep_end"));
        if let Some(window) = window {
            out.insert(day, window);
        }
    }
    Ok(out)
}

/// The night that ended on `day`, over the hours he slept when Garmin knows
/// them and over the configured clock window otherwise; `window.basis` says
/// which.
pub async fn night_on_own_window(
    conn: &mut Conn,
    day: Date,
    windows: &HashMap<Date, (Timestamp, Timestamp)>,
    station_id: Option<&str>,
) -> CoreResult<NightSummary> {
    let window = windows.get(&day).copied();
    let mut summary = queries::night_summary(conn, day, station_id, None, window).await?;
    summary.window.basis = Some(if window.is_some() {
        BASIS_SLEEP.to_string()
    } else {
        BASIS_CLOCK.to_string()
    });
    Ok(summary)
}

/// One night, read the way every surface reads it.
pub async fn night_for_date(
    conn: &mut Conn,
    day: Date,
    station_id: Option<&str>,
) -> CoreResult<NightSummary> {
    let windows = sleep_windows(conn, day, day).await?;
    night_on_own_window(conn, day, &windows, station_id).await
}

/// Last night's air for the morning brief, beside his own recent nights.
pub async fn brief_night(conn: &mut Conn, on_date: Date) -> CoreResult<Option<Value>> {
    let first = on_date - BRIEF_BASELINE_NIGHTS.days();
    let windows = sleep_windows(conn, first, on_date).await?;
    let station = config::station_id();
    let mut days = sample_dates(conn, Some(first), Some(on_date), &station).await?;
    if !days.contains(&on_date) {
        days.push(on_date);
    }
    let all_nights = nights_from_windows(conn, &days, &windows, &station).await?;
    let Some(summary) = all_nights.iter().find(|n| n.date == on_date).cloned() else {
        return Ok(None);
    };
    if summary.samples == 0 || summary.coverage_pct < COVERAGE_ADEQUATE_PCT {
        return Ok(None);
    }
    let prior: Vec<NightSummary> = all_nights
        .into_iter()
        .filter(|n| n.date < on_date && n.samples > 0 && n.coverage_pct >= COVERAGE_ADEQUATE_PCT)
        .collect();
    let baseline = if prior.len() >= BRIEF_BASELINE_MIN_NIGHTS {
        let co2_medians: Vec<Option<f64>> = prior.iter().map(|n| n.co2.median).collect();
        let above_warn: Vec<Option<f64>> = prior
            .iter()
            .map(|n| Some(n.co2.minutes_above_warn))
            .collect();
        let means: Vec<Option<f64>> = prior.iter().map(|n| n.temperature.mean).collect();
        json!({
            "nights": prior.len(),
            "co2_median": opt_int(median(&co2_medians).map(py_round_int)),
            "minutes_above_warn": opt_num(r1(median(&above_warn))),
            "temperature_mean": opt_num(r1(median(&means))),
        })
    } else {
        Value::Null
    };
    let prefs = env_settings::get_settings(conn).await;
    let night = night_dict(&summary, None);
    let mut out = match night {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    out.insert("baseline".into(), baseline);
    out.insert("thresholds".into(), night_thresholds(&prefs));
    Ok(Some(prune(Value::Object(out))))
}

/// The window the nights were read over, in words for a coverage note.
pub fn night_window_label(nights_read: &[NightSummary], prefs: &EnvSettings) -> String {
    let clock = format!(
        "{}-{} local clock window",
        prefs.night_start, prefs.night_end
    );
    let mut sleep_n = 0;
    let mut clock_n = 0;
    for night in nights_read {
        match night.window.basis.as_deref() {
            Some(BASIS_SLEEP) => sleep_n += 1,
            Some(BASIS_CLOCK) => clock_n += 1,
            _ => {}
        }
    }
    if sleep_n > 0 && clock_n > 0 {
        return format!(
            "Garmin sleep window (bed to wake) on {sleep_n} of {} nights, otherwise {clock}",
            sleep_n + clock_n
        );
    }
    if sleep_n > 0 {
        return "Garmin sleep window (bed to wake), per night".to_string();
    }
    if clock_n > 0 {
        return clock;
    }
    format!("Garmin sleep window (bed to wake) where known, else {clock}")
}

// ── nights × sleep ───────────────────────────────────────────────────────────

pub const SLEEP_NIGHTS_MAX_DAYS: i64 = 31;
pub const SLEEP_NIGHTS_DEFAULT_DAYS: i64 = 14;

fn garmin_minutes(seconds: Option<i64>) -> Option<i64> {
    seconds.map(|s| py_round_int(s as f64 / 60.0))
}

type NightColumn = (&'static str, fn(&NightSummary) -> Value);
type SleepColumn = (&'static str, fn(&DbRow) -> Value);

fn night_air_columns() -> [NightColumn; 9] {
    [
        ("window_basis", |n| {
            n.window
                .basis
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null)
        }),
        ("coverage_pct", |n| opt_num(r1(Some(n.coverage_pct)))),
        ("co2_median", |n| opt_int(int(n.co2.median))),
        ("co2_p90", |n| opt_int(int(n.co2.p90))),
        ("co2_max", |n| opt_int(int(n.co2.max))),
        ("co2_min_above_warn", |n| {
            opt_int(int(Some(n.co2.minutes_above_warn)))
        }),
        ("temp_min", |n| opt_num(r1(n.temperature.min))),
        ("temp_max", |n| opt_num(r1(n.temperature.max))),
        ("rh_mean", |n| opt_int(int(n.humidity.mean))),
    ]
}

fn sleep_columns() -> [SleepColumn; 9] {
    [
        ("sleep_score", |g| opt_int(g.opt_int("sleep_score"))),
        ("sleep_min", |g| {
            opt_int(garmin_minutes(g.opt_int("sleep_seconds")))
        }),
        ("deep_min", |g| {
            opt_int(garmin_minutes(g.opt_int("deep_sleep_seconds")))
        }),
        ("rem_min", |g| {
            opt_int(garmin_minutes(g.opt_int("rem_sleep_seconds")))
        }),
        ("awake_count", |g| opt_int(g.opt_int("awake_count"))),
        ("hrv", |g| opt_num(r1(g.opt_float("hrv_avg")))),
        ("resting_hr", |g| opt_int(g.opt_int("resting_hr"))),
        ("sleep_hr", |g| opt_int(g.opt_int("avg_sleep_hr"))),
        ("respiration", |g| {
            opt_num(r1(g.opt_float("avg_respiration")))
        }),
    ]
}

fn sleep_row_has_data(g: &DbRow) -> bool {
    sleep_columns().iter().any(|(_, get)| !get(g).is_null())
}

/// One row per night: the bedroom's air beside that night's Garmin sleep.
pub async fn nights_with_sleep(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
) -> CoreResult<Value> {
    let mut end = end.unwrap_or_else(today_local);
    let start = start.unwrap_or_else(|| end - (SLEEP_NIGHTS_DEFAULT_DAYS - 1).days());
    if start > end {
        return Ok(json!({"error": "start_date is after end_date"}));
    }
    let mut out = Map::new();
    if (end - start).get_days() as i64 + 1 > SLEEP_NIGHTS_MAX_DAYS {
        end = start + (SLEEP_NIGHTS_MAX_DAYS - 1).days();
        out.insert("truncated".into(), json!(true));
        out.insert(
            "hint".into(),
            Value::String(format!(
                "At most {SLEEP_NIGHTS_MAX_DAYS} nights per call: the window was cut to its first \
                 {SLEEP_NIGHTS_MAX_DAYS} — call again with a later start_date for the rest."
            )),
        );
    }

    let station = config::station_id();
    let garmin_rows = conn
        .query_all(
            "SELECT date, sleep_start, sleep_end, sleep_score, sleep_seconds, \
             deep_sleep_seconds, rem_sleep_seconds, awake_count, hrv_avg, resting_hr, \
             avg_sleep_hr, avg_respiration \
             FROM garmin_daily WHERE date >= ? AND date <= ?",
            vitals_core::params![start, end],
        )
        .await?;
    let mut sleep_windows_map: HashMap<Date, (Timestamp, Timestamp)> = HashMap::new();
    let mut sleep_by_date: HashMap<Date, DbRow> = HashMap::new();
    for row in garmin_rows {
        let Some(day) = row.date("date") else {
            continue;
        };
        if let Some(window) =
            sleep_window_utc(row.datetime("sleep_start"), row.datetime("sleep_end"))
        {
            sleep_windows_map.insert(day, window);
        }
        if sleep_row_has_data(&row) {
            sleep_by_date.insert(day, row);
        }
    }

    let sample_days = sample_dates(conn, Some(start), Some(end), &station).await?;
    let air = nights_from_windows(conn, &sample_days, &sleep_windows_map, &station).await?;
    let air_by_date: HashMap<Date, NightSummary> = air.into_iter().map(|n| (n.date, n)).collect();

    let mut dates: Vec<Date> = air_by_date
        .keys()
        .chain(sleep_by_date.keys())
        .copied()
        .collect::<HashSet<Date>>()
        .into_iter()
        .collect();
    dates.sort();
    let air_columns = night_air_columns();
    let sleep_columns = sleep_columns();
    let mut rows: Vec<Value> = Vec::new();
    for day in dates {
        let night = air_by_date.get(&day);
        let sleep = sleep_by_date.get(&day);
        let mut row: Vec<Value> = vec![Value::String(day.strftime("%Y-%m-%d").to_string())];
        for (_, get) in air_columns.iter() {
            row.push(night.map(get).unwrap_or(Value::Null));
        }
        for (_, get) in sleep_columns.iter() {
            row.push(sleep.map(get).unwrap_or(Value::Null));
        }
        rows.push(Value::Array(row));
    }
    let prefs = env_settings::get_settings(conn).await;
    let mut columns: Vec<&'static str> = vec!["date"];
    columns.extend(air_columns.iter().map(|(name, _)| *name));
    columns.extend(sleep_columns.iter().map(|(name, _)| *name));

    let mut result = Map::new();
    result.insert(
        "window".into(),
        json!({
            "start": start.strftime("%Y-%m-%d").to_string(),
            "end": end.strftime("%Y-%m-%d").to_string(),
        }),
    );
    result.insert("columns".into(), json!(columns));
    result.insert("rows".into(), Value::Array(rows));
    for (key, value) in out {
        result.insert(key, value);
    }
    result.insert("thresholds".into(), night_thresholds(&prefs));
    Ok(Value::Object(result))
}

// ── hours (exports) ──────────────────────────────────────────────────────────

/// The hourly rollup as one entry per local day, the hours as parallel arrays.
pub async fn hours_by_day(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
    station_id: Option<&str>,
) -> CoreResult<Vec<Value>> {
    let station = station_or_default(station_id);
    let mut sql = String::from("SELECT * FROM environment_hourly WHERE station_id = ?");
    let mut params: Vec<vitals_core::SqlVal> = vec![station.into()];
    if let Some(start) = start {
        sql.push_str(" AND date >= ?");
        params.push(start.into());
    }
    if let Some(end) = end {
        sql.push_str(" AND date <= ?");
        params.push(end.into());
    }
    sql.push_str(" ORDER BY hour_start");
    let rows = conn.query_all(&sql, params).await?;

    let mut days: BTreeMap<Date, Map<String, Value>> = BTreeMap::new();
    for row in rows {
        let Some(day) = row.date("date") else {
            continue;
        };
        let entry = days.entry(day).or_insert_with(|| {
            let mut map = Map::new();
            map.insert(
                "date".into(),
                Value::String(day.strftime("%Y-%m-%d").to_string()),
            );
            map.insert("hours".into(), Value::Array(Vec::new()));
            map.insert("coverage_pct".into(), Value::Array(Vec::new()));
            map.insert("co2_mean".into(), Value::Array(Vec::new()));
            map.insert("co2_max".into(), Value::Array(Vec::new()));
            map.insert("temperature_mean".into(), Value::Array(Vec::new()));
            map.insert("humidity_mean".into(), Value::Array(Vec::new()));
            map
        });
        let hour = row
            .datetime("hour_start")
            .and_then(|d| to_local_naive(Some(as_utc(d))))
            .map(|local| format!("{:02}", local.hour()))
            .unwrap_or_else(|| "00".to_string());
        push_array(entry, "hours", Value::String(hour));
        push_array(
            entry,
            "coverage_pct",
            opt_int(row.opt_float("coverage_pct").map(py_round_int)),
        );
        push_array(entry, "co2_mean", opt_int(int(row.opt_float("co2_mean"))));
        push_array(entry, "co2_max", opt_int(row.opt_int("co2_max")));
        push_array(
            entry,
            "temperature_mean",
            opt_num(r1(row.opt_float("temp_mean"))),
        );
        push_array(
            entry,
            "humidity_mean",
            opt_num(r1(row.opt_float("rh_mean"))),
        );
    }
    Ok(days.into_values().map(Value::Object).collect())
}

fn push_array(map: &mut Map<String, Value>, key: &str, value: Value) {
    if let Some(Value::Array(items)) = map.get_mut(key) {
        items.push(value);
    }
}

/// The export's environment blocks, only the ones asked for.
pub async fn export_blocks(
    conn: &mut Conn,
    since: Option<Date>,
    until: Option<Date>,
    blocks: &[&str],
) -> CoreResult<Value> {
    let mut out = Map::new();
    if blocks.contains(&"environment_nights") {
        let (found, _) = nights(conn, since, until, None, None).await?;
        out.insert(
            "environment_nights".into(),
            Value::Array(found.iter().map(|n| night_dict(n, None)).collect()),
        );
    }
    if blocks.contains(&"environment_hours") {
        out.insert(
            "environment_hours".into(),
            Value::Array(hours_by_day(conn, since, until, None).await?),
        );
    }
    Ok(Value::Object(out))
}

/// [`export_blocks`] with Python's default block set.
pub async fn export_blocks_default(
    conn: &mut Conn,
    since: Option<Date>,
    until: Option<Date>,
) -> CoreResult<Value> {
    export_blocks(conn, since, until, DEFAULT_EXPORT_BLOCKS).await
}

// ── alerts ───────────────────────────────────────────────────────────────────

/// Which reading an alert is about, found from its key:
/// `(column, name in the answer, wants the maximum)`.
pub fn peak_spec(key: &str) -> Option<(&'static str, &'static str, bool)> {
    let k = key.to_lowercase();
    if k.contains("co2") {
        return Some(("co2_ppm", "co2_ppm", true));
    }
    if k.contains("temp") {
        return Some(("temperature_c", "temperature_c", !k.contains("low")));
    }
    if k.contains("rh") || k.contains("humid") {
        return Some(("humidity_pct", "humidity_pct", !k.contains("low")));
    }
    None
}

async fn peak(
    conn: &mut Conn,
    key: &str,
    start_utc: DateTime,
    end_utc: DateTime,
    station_id: &str,
) -> CoreResult<Option<Value>> {
    let Some((column, metric, highest)) = peak_spec(key) else {
        return Ok(None);
    };
    if !conn.is_postgres() {
        let start_ts = as_utc(start_utc);
        let end_ts = as_utc(end_utc);
        let rows = crate::rollup::load_rows(
            conn,
            station_id,
            start_ts,
            end_ts + SignedDuration::from_micros(1),
        )
        .await?;
        return Ok(peak_from_samples(key, &rows, start_ts, end_ts));
    }
    let order = if highest { "DESC" } else { "ASC" };
    let sql = format!(
        "SELECT ts, {column} AS v FROM environment_samples WHERE station_id = ? \
         AND ts >= ? AND ts <= ? AND {column} IS NOT NULL ORDER BY {column} {order}, ts LIMIT 1"
    );
    let row = conn
        .query_one(&sql, vitals_core::params![station_id, start_utc, end_utc])
        .await?;
    let Some(row) = row else { return Ok(None) };
    let ts = row.datetime("ts").map(as_utc);
    let value = if metric == "co2_ppm" {
        opt_int(row.opt_int("v"))
    } else {
        opt_num(r1(row.opt_float("v")))
    };
    Ok(Some(json!({
        "metric": metric,
        "value": value,
        "at": local_iso(ts, true),
    })))
}

fn peak_from_samples(
    key: &str,
    samples: &[SampleRow],
    start: Timestamp,
    end: Timestamp,
) -> Option<Value> {
    let (_, metric, highest) = peak_spec(key)?;
    let start_idx = samples.partition_point(|r| r.ts < start);
    let end_idx = samples.partition_point(|r| r.ts <= end);
    let mut best: Option<(Timestamp, f64)> = None;
    for row in &samples[start_idx..end_idx] {
        let val = match metric {
            "co2_ppm" => row.co2.map(|v| v as f64),
            "temperature_c" => row.temp,
            "humidity_pct" => row.rh,
            _ => None,
        };
        let Some(v) = val else { continue };
        let replace = match best {
            None => true,
            Some((_, cur)) => {
                if highest {
                    v > cur
                } else {
                    v < cur
                }
            }
        };
        if replace {
            best = Some((row.ts, v));
        }
    }
    let (ts, val) = best?;
    let value = if metric == "co2_ppm" {
        opt_int(Some(val.round_ties_even() as i64))
    } else {
        opt_num(r1(Some(val)))
    };
    Some(json!({
        "metric": metric,
        "value": value,
        "at": local_iso(Some(ts), true),
    }))
}

/// The environment alerts that were open at any point in the last `hours`.
pub async fn alerts_view(
    conn: &mut Conn,
    hours: i64,
    now: Option<DateTime>,
    station_id: Option<&str>,
) -> CoreResult<Value> {
    let hours = hours.clamp(1, ALERT_HOURS_MAX);
    let station_id = station_or_default(station_id);
    let now = now.unwrap_or_else(now_local);
    let now_utc = local_naive_to_utc(now);
    let since_utc = TimeZone::UTC.to_datetime(now_utc - SignedDuration::from_hours(hours));

    // Both `system_alerts.created_at` and `system_alerts.resolved_at` are
    // stored in naive UTC (`db_now()` / DB `now()`).
    let rows = conn
        .query_all(
            "SELECT * FROM system_alerts WHERE domain = ? \
             AND (created_at >= ? OR resolved_at IS NULL OR resolved_at >= ?) \
             ORDER BY created_at DESC, id DESC",
            vitals_core::params!["environment", since_utc, since_utc],
        )
        .await?;

    let mut bounds: Vec<(Timestamp, Timestamp)> = Vec::with_capacity(rows.len());
    for row in &rows {
        let started_utc = row.datetime("created_at").map(as_utc).unwrap_or(now_utc);
        let ended_utc = row.datetime("resolved_at").map(as_utc);
        let until_utc = ended_utc.unwrap_or(now_utc);
        bounds.push((started_utc, until_utc));
    }
    let batch_samples: Option<Vec<SampleRow>> = match (
        bounds.iter().map(|(s, _)| *s).min(),
        bounds.iter().map(|(_, e)| *e).max(),
    ) {
        (Some(lo), Some(hi))
            if hi >= lo && hi - lo <= SignedDuration::from_hours(ALERT_HOURS_MAX + 24) =>
        {
            Some(load_rows(conn, &station_id, lo, hi + SignedDuration::from_secs(1)).await?)
        }
        _ => None,
    };

    let mut alerts: Vec<Value> = Vec::new();
    for (row, (started_utc, until_utc)) in rows.into_iter().zip(bounds) {
        let started_local = to_local_naive(Some(started_utc)).unwrap_or(now);
        let ended_utc = row.datetime("resolved_at").map(as_utc);
        let ended_local = ended_utc.and_then(|e| to_local_naive(Some(e)));
        let minutes =
            py_round_int((until_utc - started_utc).as_millis() as f64 / 1000.0 / 60.0).max(0);
        let key = row.opt_str("alert_key").unwrap_or_default();
        let peak_value = match &batch_samples {
            Some(samples) => peak_from_samples(&key, samples, started_utc, until_utc),
            None => {
                peak(
                    conn,
                    &key,
                    TimeZone::UTC.to_datetime(started_utc),
                    TimeZone::UTC.to_datetime(until_utc),
                    &station_id,
                )
                .await?
            }
        };
        let mut alert = Map::new();
        alert.insert(
            "key".into(),
            row.opt_str("alert_key")
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        alert.insert(
            "severity".into(),
            row.opt_str("severity")
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        alert.insert(
            "message".into(),
            row.opt_str("message")
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        alert.insert(
            "started_at".into(),
            local_iso_naive(Some(started_local), true)
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        alert.insert(
            "ended_at".into(),
            ended_local
                .and_then(|e| local_iso_naive(Some(e), true))
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        alert.insert("ongoing".into(), json!(ended_local.is_none()));
        alert.insert("minutes".into(), json!(minutes));
        alert.insert("peak".into(), peak_value.unwrap_or(Value::Null));
        alerts.push(prune(Value::Object(alert)));
    }
    let active = alerts
        .iter()
        .filter(|a| a.get("ongoing").and_then(Value::as_bool) == Some(true))
        .count();
    Ok(json!({
        "hours": hours,
        "alerts": alerts,
        "active": active,
        "timezone": timezone(),
    }))
}

/// The enabled-modules gate used by surfaces that only want a boolean.
pub async fn environment_module_enabled(
    conn: &mut Conn,
    redis: Option<&vitals_runtime::RedisHandle>,
) -> bool {
    modules_service::get_enabled_modules(conn, redis)
        .await
        .get(env_settings::MODULE_KEY)
        .copied()
        .unwrap_or(false)
}
