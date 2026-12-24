//! Reads over the stored samples: chart series and the night / day summaries.
//!
//! Three resolutions, one rule per range so a screen and the connector see the
//! same numbers: `raw` is the samples themselves, `minute` buckets them in
//! Rust (the same result on SQLite and Postgres — no `date_trunc`), and `hour`
//! reads the rollup table. Minute buckets are only built for up to 48 hours;
//! beyond that the rollup is the source. The newest two hours always come from
//! the samples through the rollup's own aggregation, because the rollup row of
//! the hour in progress is still being filled.
//!
//! Ported from `vitals/services/environment/queries.py`.

use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ToSpan};
use std::collections::BTreeMap;

use vitals_core::db::{Conn, DbRow, DbRowHelpers};
use vitals_core::timeutils::{as_utc, local_naive_to_utc, now_utc};
use vitals_core::CoreResult;

use crate::config;
use crate::rollup::{aggregate_hours, floor_hour, load_rows, HourStats, SampleRow};
use crate::settings::{self as env_settings, EnvSettings};
use crate::stats;
use crate::types::{
    Co2Stats, DaySummary, NightSummary, PeriodSummary, Point, RangeStats, Resolution, Window,
};
use crate::util::py_round;

pub const DEFAULT_STATION: &str = config::DEFAULT_STATION;

// Raw samples are only worth drawing for a short window; minutes are built up to
// 48 hours.
pub const RAW_MAX_HOURS: f64 = 3.0;
pub const MINUTE_MAX_HOURS: f64 = 48.0;
// The newest hours are recomputed from samples instead of read from the rollup.
pub const LIVE_HOURS: i64 = 2;
// Hard cap on how far back a missing hourly rollup may fall back to raw rows.
pub const MAX_RAW_FALLBACK_HOURS: i64 = 72;

fn station_or_default(station_id: Option<&str>) -> String {
    config::resolve_station(station_id)
}

/// The resolution a range can be served at: raw up to 3 h, minutes up to 48 h,
/// hours beyond. A coarser request is always honoured.
pub fn effective_resolution(start: Timestamp, end: Timestamp, requested: Resolution) -> Resolution {
    let span_h = (end - start).as_millis() as f64 / 1000.0 / 3600.0;
    if requested == Resolution::Hour || span_h > MINUTE_MAX_HOURS {
        return Resolution::Hour;
    }
    if requested == Resolution::Minute || span_h > RAW_MAX_HOURS {
        return Resolution::Minute;
    }
    Resolution::Raw
}

// ── Hours (rollup table + the live tail) ──────────────────────────────────────

fn hour_stats_from_row(row: &DbRow) -> Option<HourStats> {
    let hour_start = as_utc(row.datetime("hour_start")?);
    Some(HourStats {
        hour_start,
        sample_count: row.opt_int("sample_count").unwrap_or(0),
        coverage_pct: row.opt_float("coverage_pct").unwrap_or(0.0),
        co2_mean: row.opt_float("co2_mean"),
        co2_min: row.opt_int("co2_min"),
        co2_max: row.opt_int("co2_max"),
        co2_p90: row.opt_float("co2_p90"),
        temp_mean: row.opt_float("temp_mean"),
        temp_min: row.opt_float("temp_min"),
        temp_max: row.opt_float("temp_max"),
        rh_mean: row.opt_float("rh_mean"),
        rh_min: row.opt_float("rh_min"),
        rh_max: row.opt_float("rh_max"),
        lux_mean: row.opt_float("lux_mean"),
        lux_max: row.opt_float("lux_max"),
    })
}

/// One [`HourStats`] per hour with data, for hours starting in
/// `[floor_hour(start), end)`, oldest first.
pub async fn hour_stats(
    conn: &mut Conn,
    start: Timestamp,
    end: Timestamp,
    station_id: Option<&str>,
) -> CoreResult<Vec<HourStats>> {
    let station_id = station_or_default(station_id);
    let first = floor_hour(start);
    let live_from = first.max(floor_hour(end) - SignedDuration::from_hours(LIVE_HOURS - 1));

    let mut older: BTreeMap<Timestamp, HourStats> = BTreeMap::new();
    if first < live_from {
        let table_rows = conn
            .query_all(
                "SELECT * FROM environment_hourly WHERE station_id = ? \
                 AND hour_start >= ? AND hour_start < ?",
                vitals_core::params![
                    station_id.as_str(),
                    TimeZone::UTC.to_datetime(first),
                    TimeZone::UTC.to_datetime(live_from)
                ],
            )
            .await?;
        for row in &table_rows {
            if let Some(stats) = hour_stats_from_row(row) {
                older.insert(floor_hour(stats.hour_start), stats);
            }
        }
        if older.is_empty() {
            // The rollup has not run over this range (a fresh install, or the
            // job was off): serve a bounded recent slice from raw samples
            // rather than loading an unbounded multi-week history into RAM.
            let fallback_from =
                first.max(live_from - SignedDuration::from_hours(MAX_RAW_FALLBACK_HOURS));
            older = aggregate_hours(&load_rows(conn, &station_id, fallback_from, live_from).await?);
        }
    }

    let recent = aggregate_hours(&load_rows(conn, &station_id, live_from, end).await?);
    let mut merged = older;
    for (hour, stats) in recent {
        merged.insert(hour, stats);
    }
    Ok(merged.into_values().collect())
}

fn hour_point(hs: &HourStats) -> Point {
    Point {
        ts: hs.hour_start,
        co2_ppm: hs.co2_mean,
        temperature_c: hs.temp_mean,
        humidity_pct: hs.rh_mean,
        lux: hs.lux_mean,
        co2_max: hs.co2_max.map(|v| v as f64),
        co2_min: hs.co2_min.map(|v| v as f64),
    }
}

// ── Series ────────────────────────────────────────────────────────────────────

fn minute_points(rows: &[SampleRow]) -> Vec<Point> {
    let mut buckets: BTreeMap<Timestamp, Vec<&SampleRow>> = BTreeMap::new();
    for row in rows {
        let dt = TimeZone::UTC.to_datetime(row.ts);
        let minute = TimeZone::UTC
            .to_timestamp(dt.date().at(dt.hour(), dt.minute(), 0, 0))
            .unwrap_or(row.ts);
        buckets.entry(minute).or_default().push(row);
    }
    let avg = |values: Vec<f64>, digits: usize| -> Option<f64> {
        stats::mean(&values).map(|m| py_round(m, digits))
    };
    buckets
        .into_iter()
        .map(|(minute, group)| {
            let co2: Vec<f64> = group
                .iter()
                .filter_map(|r| r.co2.map(|v| v as f64))
                .collect();
            let temp: Vec<f64> = group.iter().filter_map(|r| r.temp).collect();
            let rh: Vec<f64> = group.iter().filter_map(|r| r.rh).collect();
            let lux: Vec<f64> = group.iter().filter_map(|r| r.lux).collect();
            Point {
                ts: minute,
                co2_ppm: avg(co2, 1),
                temperature_c: avg(temp, 2),
                humidity_pct: avg(rh, 2),
                lux: avg(lux, 2),
                co2_max: None,
                co2_min: None,
            }
        })
        .collect()
}

fn raw_points(rows: &[SampleRow]) -> Vec<Point> {
    rows.iter()
        .map(|r| Point {
            ts: r.ts,
            co2_ppm: r.co2.map(|v| v as f64),
            temperature_c: r.temp,
            humidity_pct: r.rh,
            lux: r.lux,
            co2_max: None,
            co2_min: None,
        })
        .collect()
}

/// Points and coverage share (0-100) for `[start, end]` in a single DB read
/// for raw/minute resolutions.
pub async fn series_and_coverage(
    conn: &mut Conn,
    start: Timestamp,
    end: Timestamp,
    resolution: Resolution,
    station_id: Option<&str>,
) -> CoreResult<(Vec<Point>, f64)> {
    let station_id = station_or_default(station_id);
    let resolution = effective_resolution(start, end, resolution);
    let span = (end - start).as_millis() as f64 / 1000.0;

    if resolution == Resolution::Hour {
        let hours = hour_stats(conn, start, end, Some(&station_id)).await?;
        let coverage = if span <= 0.0 {
            0.0
        } else {
            let total_hours = span / 3600.0;
            let sum: f64 = crate::util::py_sum(hours.iter().map(|h| h.coverage_pct));
            py_round((sum / total_hours).min(100.0), 1)
        };
        let points = hours
            .iter()
            .filter(|h| h.hour_start < end)
            .map(hour_point)
            .collect();
        return Ok((points, coverage));
    }

    let inclusive_end = if conn.is_postgres() {
        end + SignedDuration::from_micros(1)
    } else {
        // SQLite string timestamps carry whole seconds: +1 µs truncates back to
        // `end`, so a sample in the closing second would be lost.
        end + SignedDuration::from_secs(1)
    };
    let rows = load_rows(conn, &station_id, start, inclusive_end).await?;
    let coverage = if span <= 0.0 {
        0.0
    } else {
        let timestamps: Vec<Timestamp> = rows.iter().filter(|r| r.ts < end).map(|r| r.ts).collect();
        py_round(
            (stats::covered_seconds(&timestamps, start, end) / span * 100.0).min(100.0),
            1,
        )
    };
    let points = match resolution {
        Resolution::Raw => raw_points(&rows),
        _ => minute_points(&rows),
    };
    Ok((points, coverage))
}

/// Points for `[start, end]` at `resolution`. `minute` over more than 48 hours
/// is served as `hour` (see [`effective_resolution`]).
pub async fn series(
    conn: &mut Conn,
    start: Timestamp,
    end: Timestamp,
    resolution: Resolution,
    station_id: Option<&str>,
) -> CoreResult<Vec<Point>> {
    let (points, _) = series_and_coverage(conn, start, end, resolution, station_id).await?;
    Ok(points)
}

/// Share of `[start, end]` the station actually reported (0-100). Counted from
/// the real gaps between snapshots for up to 48 hours, from the hourly rollup
/// beyond.
pub async fn coverage_pct(
    conn: &mut Conn,
    start: Timestamp,
    end: Timestamp,
    station_id: Option<&str>,
) -> CoreResult<f64> {
    let station_id = station_or_default(station_id);
    let span = (end - start).as_millis() as f64 / 1000.0;
    if span <= 0.0 {
        return Ok(0.0);
    }

    if span / 3600.0 <= MINUTE_MAX_HOURS {
        let rows = load_rows(conn, &station_id, start, end).await?;
        let timestamps: Vec<Timestamp> = rows.iter().map(|r| r.ts).collect();
        return Ok(py_round(
            (stats::covered_seconds(&timestamps, start, end) / span * 100.0).min(100.0),
            1,
        ));
    }

    let hours = hour_stats(conn, start, end, Some(&station_id)).await?;
    // An hour with no row at all counts as zero, so weight by the window's hours.
    let total_hours = span / 3600.0;
    let sum: f64 = crate::util::py_sum(hours.iter().map(|h| h.coverage_pct));
    Ok(py_round((sum / total_hours).min(100.0), 1))
}

// ── Night / day summaries ─────────────────────────────────────────────────────

/// The night that ends on `on_date` as a UTC range. A window that wraps
/// midnight (22:00-07:00) starts the evening before.
pub fn night_window(on_date: Date, cfg: &EnvSettings) -> (Timestamp, Timestamp) {
    let (start_t, end_t) = cfg.night_times();
    let start_day = if start_t < end_t {
        on_date
    } else {
        on_date - 1.days()
    };
    (
        local_naive_to_utc(start_day.to_datetime(start_t)),
        local_naive_to_utc(on_date.to_datetime(end_t)),
    )
}

/// A local calendar day as a UTC range.
pub fn day_window(on_date: Date) -> (Timestamp, Timestamp) {
    let midnight = Time::MIN;
    (
        local_naive_to_utc(on_date.to_datetime(midnight)),
        local_naive_to_utc((on_date + 1.days()).to_datetime(midnight)),
    )
}

fn range_stats(values: &[f64]) -> RangeStats {
    if values.is_empty() {
        return RangeStats::default();
    }
    let sum: f64 = crate::util::py_sum(values.iter().copied());
    let min = values.iter().copied().reduce(f64::min).unwrap_or(0.0);
    let max = values.iter().copied().reduce(f64::max).unwrap_or(0.0);
    RangeStats {
        min: Some(py_round(min, 1)),
        mean: Some(py_round(sum / values.len() as f64, 1)),
        max: Some(py_round(max, 1)),
    }
}

/// The numbers of one window. A window still running is measured against the
/// part of it that has elapsed, so an unfinished night isn't "half uncovered".
pub fn summarize(
    rows: &[SampleRow],
    on_date: Date,
    window: (Timestamp, Timestamp),
    cfg: &EnvSettings,
    now: Timestamp,
) -> PeriodSummary {
    let (start, end) = window;
    let elapsed_end = end.min(now);
    let timestamps: Vec<Timestamp> = rows.iter().map(|r| r.ts).collect();

    let span = (elapsed_end - start).as_millis() as f64 / 1000.0;
    let coverage = if span > 0.0 {
        py_round(
            (stats::covered_seconds(&timestamps, start, elapsed_end) / span * 100.0).min(100.0),
            1,
        )
    } else {
        0.0
    };

    let co2: Vec<f64> = rows
        .iter()
        .filter_map(|r| r.co2.map(|v| v as f64))
        .collect();
    let co2_stats = if co2.is_empty() {
        Co2Stats::default()
    } else {
        let warn_flags: Vec<bool> = rows
            .iter()
            .map(|r| r.co2.map(|v| v >= cfg.co2_warn).unwrap_or(false))
            .collect();
        let bad_flags: Vec<bool> = rows
            .iter()
            .map(|r| r.co2.map(|v| v >= cfg.co2_bad).unwrap_or(false))
            .collect();
        Co2Stats {
            median: stats::percentile(&co2, 50.0).map(|v| py_round(v, 1)),
            p90: stats::percentile(&co2, 90.0).map(|v| py_round(v, 1)),
            max: co2.iter().copied().reduce(f64::max),
            minutes_above_warn: py_round(
                stats::seconds_where(&timestamps, &warn_flags, start, end) / 60.0,
                1,
            ),
            minutes_above_bad: py_round(
                stats::seconds_where(&timestamps, &bad_flags, start, end) / 60.0,
                1,
            ),
        }
    };

    let temp: Vec<f64> = rows.iter().filter_map(|r| r.temp).collect();
    let rh: Vec<f64> = rows.iter().filter_map(|r| r.rh).collect();

    PeriodSummary {
        date: on_date,
        window: Window::new(start, end),
        samples: rows.len() as i64,
        coverage_pct: coverage,
        co2: co2_stats,
        temperature: range_stats(&temp),
        humidity: range_stats(&rh),
    }
}

async fn summary_with_settings(
    conn: &mut Conn,
    on_date: Date,
    window: (Timestamp, Timestamp),
    station_id: Option<&str>,
    now: Option<Timestamp>,
    cfg: &EnvSettings,
) -> CoreResult<PeriodSummary> {
    let station_id = station_or_default(station_id);
    let rows = load_rows(conn, &station_id, window.0, window.1).await?;
    Ok(summarize(
        &rows,
        on_date,
        window,
        cfg,
        now.unwrap_or_else(now_utc),
    ))
}

/// The night that ended on `on_date` using preloaded settings (avoids redundant
/// `app_settings` queries in loops).
pub async fn night_summary_with_settings(
    conn: &mut Conn,
    on_date: Date,
    station_id: Option<&str>,
    now: Option<Timestamp>,
    window: Option<(Timestamp, Timestamp)>,
    cfg: &EnvSettings,
) -> CoreResult<NightSummary> {
    let window = window.unwrap_or_else(|| night_window(on_date, cfg));
    summary_with_settings(conn, on_date, window, station_id, now, cfg).await
}

/// The night that ended on `on_date` (the date you woke up).
///
/// `window` (a UTC range) replaces the configured clock window — the caller
/// knows when he actually slept. Everything else, coverage included, is judged
/// against whichever window is used.
pub async fn night_summary(
    conn: &mut Conn,
    on_date: Date,
    station_id: Option<&str>,
    now: Option<Timestamp>,
    window: Option<(Timestamp, Timestamp)>,
) -> CoreResult<NightSummary> {
    let cfg = env_settings::get_settings(conn).await;
    night_summary_with_settings(conn, on_date, station_id, now, window, &cfg).await
}

/// A whole local calendar day.
pub async fn day_summary(
    conn: &mut Conn,
    on_date: Date,
    station_id: Option<&str>,
    now: Option<Timestamp>,
) -> CoreResult<DaySummary> {
    let cfg = env_settings::get_settings(conn).await;
    summary_with_settings(conn, on_date, day_window(on_date), station_id, now, &cfg).await
}
