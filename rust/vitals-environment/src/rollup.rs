//! Hourly rollup of `environment_samples` into `environment_hourly`.
//!
//! A week of 10-second samples is ~60 000 rows; the same week by the hour is
//! 168. The rollup job keeps that table current, so long charts read the small
//! one.
//!
//! `aggregate_hours` is a pure function over sample rows and is the one
//! definition of an hour's numbers: the job stores its result, and the chart
//! reads of the most recent hours (not yet rolled up, or still changing)
//! compute it on the fly through the same function — so the two can never
//! disagree.
//!
//! Ported from `vitals/services/environment/rollup.py`.

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use std::collections::BTreeMap;

use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_core::timeutils::{as_utc, now_utc, to_local_naive};
use vitals_core::{params, CoreResult};
use vitals_settings::modules_service;

use crate::config;
use crate::settings::MODULE_KEY;
use crate::stats;
use crate::util::py_round;

pub const HOUR_SECONDS: i64 = 3600;
// A first run over a long history is done in slices so no single run holds the
// lock or the transaction for long; the next tick carries on.
pub const CHUNK_HOURS: i64 = 72;
pub const MAX_CHUNKS_PER_RUN: usize = 10;

/// The columns of a sample the numbers are built from (`ts` aware UTC).
#[derive(Debug, Clone, PartialEq)]
pub struct SampleRow {
    pub ts: Timestamp,
    pub co2: Option<i64>,
    pub temp: Option<f64>,
    pub rh: Option<f64>,
    pub lux: Option<f64>,
    pub lux_max: Option<f64>,
}

impl SampleRow {
    pub fn new(
        ts: Timestamp,
        co2: Option<i64>,
        temp: Option<f64>,
        rh: Option<f64>,
        lux: Option<f64>,
        lux_max: Option<f64>,
    ) -> Self {
        Self {
            ts,
            co2,
            temp,
            rh,
            lux,
            lux_max,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HourStats {
    pub hour_start: Timestamp,
    pub sample_count: i64,
    pub coverage_pct: f64,
    pub co2_mean: Option<f64>,
    pub co2_min: Option<i64>,
    pub co2_max: Option<i64>,
    pub co2_p90: Option<f64>,
    pub temp_mean: Option<f64>,
    pub temp_min: Option<f64>,
    pub temp_max: Option<f64>,
    pub rh_mean: Option<f64>,
    pub rh_min: Option<f64>,
    pub rh_max: Option<f64>,
    pub lux_mean: Option<f64>,
    pub lux_max: Option<f64>,
}

pub fn floor_hour(ts: Timestamp) -> Timestamp {
    let dt = TimeZone::UTC.to_datetime(ts);
    TimeZone::UTC
        .to_timestamp(dt.date().at(dt.hour(), 0, 0, 0))
        .unwrap_or(ts)
}

fn r(value: Option<f64>, digits: usize) -> Option<f64> {
    value.map(|v| py_round(v, digits))
}

/// Rows (sorted by `ts`) -> one [`HourStats`] per clock hour that has any.
pub fn aggregate_hours(rows: &[SampleRow]) -> BTreeMap<Timestamp, HourStats> {
    let mut by_hour: BTreeMap<Timestamp, Vec<&SampleRow>> = BTreeMap::new();
    for row in rows {
        by_hour.entry(floor_hour(row.ts)).or_default().push(row);
    }
    let timestamps: Vec<Timestamp> = rows.iter().map(|r| r.ts).collect();
    let covered = stats::covered_by_hour(&timestamps);

    let mut out = BTreeMap::new();
    for (hour, group) in by_hour {
        let co2: Vec<i64> = group.iter().filter_map(|r| r.co2).collect();
        let co2_f: Vec<f64> = co2.iter().map(|v| *v as f64).collect();
        let temp: Vec<f64> = group.iter().filter_map(|r| r.temp).collect();
        let rh: Vec<f64> = group.iter().filter_map(|r| r.rh).collect();
        let lux: Vec<f64> = group.iter().filter_map(|r| r.lux).collect();
        let mut lux_peaks: Vec<f64> = group.iter().filter_map(|r| r.lux_max).collect();
        if lux_peaks.is_empty() {
            lux_peaks = lux.clone();
        }
        let coverage = py_round(
            (covered.get(&hour).copied().unwrap_or(0.0) / 3600.0 * 100.0).min(100.0),
            1,
        );
        out.insert(
            hour,
            HourStats {
                hour_start: hour,
                sample_count: group.len() as i64,
                coverage_pct: coverage,
                co2_mean: r(stats::mean(&co2_f), 1),
                co2_min: co2.iter().copied().min(),
                co2_max: co2.iter().copied().max(),
                co2_p90: r(stats::percentile(&co2_f, 90.0), 1),
                temp_mean: r(stats::mean(&temp), 2),
                temp_min: temp.iter().copied().reduce(f64::min),
                temp_max: temp.iter().copied().reduce(f64::max),
                rh_mean: r(stats::mean(&rh), 2),
                rh_min: rh.iter().copied().reduce(f64::min),
                rh_max: rh.iter().copied().reduce(f64::max),
                lux_mean: r(stats::mean(&lux), 2),
                lux_max: lux_peaks.iter().copied().reduce(f64::max),
            },
        );
    }
    out
}

/// Samples with `start <= ts < end`, oldest first.
pub async fn load_rows(
    conn: &mut Conn,
    station_id: &str,
    start: Timestamp,
    end: Timestamp,
) -> CoreResult<Vec<SampleRow>> {
    let start_naive = TimeZone::UTC.to_datetime(start);
    let end_naive = TimeZone::UTC.to_datetime(end);
    let mut sql=String::from("SELECT ts,co2_ppm,temperature_c,humidity_pct,lux_avg,lux_max,NULL AS payload,NULL AS sample_count FROM environment_samples WHERE station_id=? AND ts>=? AND ts<?");
    if !conn.is_postgres() {
        sql.push_str(" UNION ALL SELECT NULL,NULL,NULL,NULL,NULL,NULL,payload,sample_count FROM environment_archive WHERE station_id=?1 AND last_ts>=?2 AND first_ts<?3");
    }
    let rows = conn
        .query_all(
            &sql,
            vec![
                SqlVal::Text(station_id.to_string()),
                SqlVal::DateTime(start_naive),
                SqlVal::DateTime(end_naive),
            ],
        )
        .await?;
    let mut result = Vec::with_capacity(rows.len());
    let mut add = |row: &vitals_core::DbRow| {
        if let Some(ts) = row
            .datetime("ts")
            .filter(|t| *t >= start_naive && *t < end_naive)
        {
            result.push(SampleRow::new(
                as_utc(ts),
                row.opt_int("co2_ppm"),
                row.opt_float("temperature_c"),
                row.opt_float("humidity_pct"),
                row.opt_float("lux_avg"),
                row.opt_float("lux_max"),
            ));
        }
    };
    for row in rows {
        if row.int("sample_count").is_some() {
            for item in crate::archive::decode(&row)? {
                add(&item)
            }
        } else {
            add(&row)
        }
    }
    result.sort_by_key(|row| row.ts);
    Ok(result)
}

/// Recompute the hourly rows for hours in `[start_hour, end_hour)`. Returns how
/// many rows exist for them afterwards. Flushes; the caller commits.
pub async fn rollup_range(
    conn: &mut Conn,
    station_id: &str,
    start_hour: Timestamp,
    end_hour: Timestamp,
) -> CoreResult<usize> {
    let start_hour = floor_hour(start_hour);
    let end_hour = floor_hour(end_hour);
    // Read a minute past the range so the last sample's gap to its successor is
    // measured, not assumed — otherwise every chunk edge would under-report.
    let rows = load_rows(
        conn,
        station_id,
        start_hour,
        end_hour + SignedDuration::from_micros((stats::GAP_CAP_S * 1_000_000.0) as i64),
    )
    .await?;
    let computed: BTreeMap<Timestamp, HourStats> = aggregate_hours(&rows)
        .into_iter()
        .filter(|(hour, _)| *hour >= start_hour && *hour < end_hour)
        .collect();
    if computed.is_empty() {
        return Ok(0);
    }

    let now = TimeZone::UTC.to_datetime(now_utc());
    for (hour, hs) in &computed {
        let hour_naive = TimeZone::UTC.to_datetime(*hour);
        let date = to_local_naive(Some(*hour))
            .map(|d| d.date())
            .unwrap_or_else(|| hour_naive.date());
        conn.execute(
            "INSERT INTO environment_hourly \
             (station_id, hour_start, sample_count, coverage_pct, co2_mean, co2_min, co2_max, \
              co2_p90, temp_mean, temp_min, temp_max, rh_mean, rh_min, rh_max, lux_mean, \
              lux_max, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (station_id, hour_start) DO UPDATE SET \
              sample_count = EXCLUDED.sample_count, \
              coverage_pct = EXCLUDED.coverage_pct, \
              co2_mean = EXCLUDED.co2_mean, \
              co2_min = EXCLUDED.co2_min, \
              co2_max = EXCLUDED.co2_max, \
              co2_p90 = EXCLUDED.co2_p90, \
              temp_mean = EXCLUDED.temp_mean, \
              temp_min = EXCLUDED.temp_min, \
              temp_max = EXCLUDED.temp_max, \
              rh_mean = EXCLUDED.rh_mean, \
              rh_min = EXCLUDED.rh_min, \
              rh_max = EXCLUDED.rh_max, \
              lux_mean = EXCLUDED.lux_mean, \
              lux_max = EXCLUDED.lux_max, \
              updated_at = EXCLUDED.updated_at \
             WHERE environment_hourly.sample_count IS DISTINCT FROM EXCLUDED.sample_count \
              OR environment_hourly.coverage_pct IS DISTINCT FROM EXCLUDED.coverage_pct \
              OR environment_hourly.co2_mean IS DISTINCT FROM EXCLUDED.co2_mean \
              OR environment_hourly.co2_min IS DISTINCT FROM EXCLUDED.co2_min \
              OR environment_hourly.co2_max IS DISTINCT FROM EXCLUDED.co2_max \
              OR environment_hourly.co2_p90 IS DISTINCT FROM EXCLUDED.co2_p90 \
              OR environment_hourly.temp_mean IS DISTINCT FROM EXCLUDED.temp_mean \
              OR environment_hourly.temp_min IS DISTINCT FROM EXCLUDED.temp_min \
              OR environment_hourly.temp_max IS DISTINCT FROM EXCLUDED.temp_max \
              OR environment_hourly.rh_mean IS DISTINCT FROM EXCLUDED.rh_mean \
              OR environment_hourly.rh_min IS DISTINCT FROM EXCLUDED.rh_min \
              OR environment_hourly.rh_max IS DISTINCT FROM EXCLUDED.rh_max \
              OR environment_hourly.lux_mean IS DISTINCT FROM EXCLUDED.lux_mean \
              OR environment_hourly.lux_max IS DISTINCT FROM EXCLUDED.lux_max",
            vec![
                station_id.into(),
                SqlVal::DateTime(hour_naive),
                SqlVal::Int(hs.sample_count),
                SqlVal::Float(hs.coverage_pct),
                SqlVal::float_opt(hs.co2_mean),
                SqlVal::int_opt(hs.co2_min),
                SqlVal::int_opt(hs.co2_max),
                SqlVal::float_opt(hs.co2_p90),
                SqlVal::float_opt(hs.temp_mean),
                SqlVal::float_opt(hs.temp_min),
                SqlVal::float_opt(hs.temp_max),
                SqlVal::float_opt(hs.rh_mean),
                SqlVal::float_opt(hs.rh_min),
                SqlVal::float_opt(hs.rh_max),
                SqlVal::float_opt(hs.lux_mean),
                SqlVal::float_opt(hs.lux_max),
                SqlVal::Date(date),
                "environment".into(),
                "esphome".into(),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    }
    Ok(computed.len())
}

async fn max_hour_start(conn: &mut Conn, station_id: &str) -> CoreResult<Option<Timestamp>> {
    let row = conn
        .query_one(
            "SELECT MAX(hour_start) AS v FROM environment_hourly WHERE station_id = ?",
            params![station_id],
        )
        .await?;
    Ok(row
        .and_then(|r| r.datetime("v").map(as_utc))
        .map(floor_hour))
}

async fn min_sample_ts(conn: &mut Conn, station_id: &str) -> CoreResult<Option<Timestamp>> {
    let sql = if conn.is_postgres() {
        "SELECT MIN(ts) AS v FROM environment_samples WHERE station_id = ?"
    } else {
        "SELECT MIN(t) AS v FROM (
            SELECT MIN(ts) t FROM environment_samples WHERE station_id = ?1
            UNION ALL SELECT MIN(first_ts) FROM environment_archive WHERE station_id = ?1)"
    };
    let row = conn.query_one(sql, params![station_id]).await?;
    Ok(row.and_then(|r| r.datetime("v").map(as_utc)))
}

/// Bring `environment_hourly` up to date. Returns early without a configured
/// station or with the module off. Commits per chunk; the caller owns no
/// surrounding transaction.
pub async fn rollup_job_with(
    conn: &mut Conn,
    redis: Option<&vitals_runtime::RedisHandle>,
    station_url: &str,
    station_id: &str,
    now: Timestamp,
) -> CoreResult<()> {
    if station_url.is_empty() {
        return Ok(());
    }
    let enabled = modules_service::get_enabled_modules(conn, redis).await;
    if !enabled.get(MODULE_KEY).copied().unwrap_or(false) {
        return Ok(());
    }

    let start = match max_hour_start(conn, station_id).await? {
        Some(last) => floor_hour(last) - SignedDuration::from_hours(1), // late samples of the last hour
        None => match min_sample_ts(conn, station_id).await? {
            Some(first) => floor_hour(first),
            None => return Ok(()),
        },
    };

    let end = floor_hour(now) + SignedDuration::from_hours(1);
    let mut cursor = start;
    for _ in 0..MAX_CHUNKS_PER_RUN {
        if cursor >= end {
            break;
        }
        let chunk_end = end.min(cursor + SignedDuration::from_hours(CHUNK_HOURS));
        conn.begin().await?;
        rollup_range(conn, station_id, cursor, chunk_end).await?;
        conn.commit().await?;
        cursor = chunk_end;
    }
    Ok(())
}

/// Scheduler entry point: read the station from the environment and roll up.
pub async fn environment_rollup_job(state: &vitals_runtime::AppState) -> CoreResult<()> {
    let station_url = config::station_url();
    if station_url.is_empty() {
        return Ok(());
    }
    let station_id = config::station_id();
    let mut conn = state.db.acquire().await?;
    rollup_job_with(
        &mut conn,
        Some(&state.redis),
        &station_url,
        &station_id,
        now_utc(),
    )
    .await
}
