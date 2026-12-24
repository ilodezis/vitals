//! Shared helpers for the environment integration tests.

#![allow(dead_code)]

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use vitals_core::db::{Conn, SqlVal};
use vitals_core::timeutils::to_local_naive;
use vitals_core::CoreResult;

/// `"2026-10-05T12:00:00"` -> aware UTC timestamp.
pub fn at(iso: &str) -> Timestamp {
    TimeZone::UTC
        .to_timestamp(DateTime::strptime("%Y-%m-%dT%H:%M:%S", iso).expect("timestamp"))
        .expect("utc timestamp")
}

pub async fn migrated_db() -> vitals_core::db::Db {
    let db = vitals_core::db::Db::connect_memory()
        .await
        .expect("memory db");
    vitals_core::migrate::migrate(&db).await.expect("migrate");
    db
}

pub fn date(y: i16, m: i8, d: i8) -> Date {
    Date::new(y, m, d).expect("date")
}

pub struct SampleSpec<'a> {
    pub start: Timestamp,
    pub count: usize,
    pub step_s: i64,
    pub co2: Box<dyn Fn(usize) -> Option<i64> + 'a>,
    pub temp: Box<dyn Fn(usize) -> Option<f64> + 'a>,
    pub rh: Box<dyn Fn(usize) -> Option<f64> + 'a>,
    pub station: &'a str,
    pub boot: &'a str,
    pub first_seq: i64,
}

pub fn spec<'a>(start: Timestamp, count: usize) -> SampleSpec<'a> {
    SampleSpec {
        start,
        count,
        step_s: 10,
        co2: Box::new(|_| Some(800)),
        temp: Box::new(|_| Some(21.0)),
        rh: Box::new(|_| Some(45.0)),
        station: "bedroom",
        boot: "b1",
        first_seq: 1,
    }
}

impl<'a> SampleSpec<'a> {
    pub fn step(mut self, step_s: i64) -> Self {
        self.step_s = step_s;
        self
    }
    pub fn co2(mut self, value: i64) -> Self {
        self.co2 = Box::new(move |_| Some(value));
        self
    }
    pub fn co2_fn<F: Fn(usize) -> Option<i64> + 'a>(mut self, f: F) -> Self {
        self.co2 = Box::new(f);
        self
    }
    pub fn temp(mut self, value: f64) -> Self {
        self.temp = Box::new(move |_| Some(value));
        self
    }
    pub fn temp_fn<F: Fn(usize) -> Option<f64> + 'a>(mut self, f: F) -> Self {
        self.temp = Box::new(f);
        self
    }
    pub fn rh(mut self, value: f64) -> Self {
        self.rh = Box::new(move |_| Some(value));
        self
    }
    pub fn rh_fn<F: Fn(usize) -> Option<f64> + 'a>(mut self, f: F) -> Self {
        self.rh = Box::new(f);
        self
    }
    pub fn station(mut self, value: &'a str) -> Self {
        self.station = value;
        self
    }
    pub fn boot(mut self, value: &'a str) -> Self {
        self.boot = value;
        self
    }
    pub fn first_seq(mut self, value: i64) -> Self {
        self.first_seq = value;
        self
    }
}

/// Lay down `count` samples `step_s` apart, like `tests/env_support.py`.
pub async fn add_samples(conn: &mut Conn, s: SampleSpec<'_>) -> CoreResult<()> {
    for i in 0..s.count {
        let ts = s.start + SignedDuration::from_secs(i as i64 * s.step_s);
        let co2 = (s.co2)(i);
        let temp = (s.temp)(i);
        let rh = (s.rh)(i);
        let ts_naive = TimeZone::UTC.to_datetime(ts);
        let date = to_local_naive(Some(ts))
            .map(|d| d.date())
            .unwrap_or_else(|| ts_naive.date());
        conn.execute(
            "INSERT INTO environment_samples \
             (station_id, boot_id, seq, ts, received_at, time_basis, co2_ppm, temperature_c, \
              humidity_pct, lux_avg, lux_max, quality, extra, date, domain, source) \
             VALUES (?, ?, ?, ?, ?, 'device', ?, ?, ?, NULL, NULL, 0, NULL, ?, 'environment', 'esphome')",
            vec![
                s.station.into(),
                s.boot.into(),
                SqlVal::Int(s.first_seq + i as i64),
                SqlVal::DateTime(ts_naive),
                SqlVal::DateTime(ts_naive),
                SqlVal::int_opt(co2),
                SqlVal::float_opt(temp),
                SqlVal::float_opt(rh),
                SqlVal::Date(date),
            ],
        )
        .await?;
    }
    Ok(())
}

/// One sample with extra control (lux, extra JSON).
#[allow(clippy::too_many_arguments)]
pub async fn add_sample_row(
    conn: &mut Conn,
    ts: Timestamp,
    seq: i64,
    station: &str,
    boot: &str,
    co2: Option<i64>,
    temp: Option<f64>,
    rh: Option<f64>,
    extra: Option<serde_json::Value>,
) -> CoreResult<()> {
    let ts_naive = TimeZone::UTC.to_datetime(ts);
    let date = to_local_naive(Some(ts))
        .map(|d| d.date())
        .unwrap_or_else(|| ts_naive.date());
    conn.execute(
        "INSERT INTO environment_samples \
         (station_id, boot_id, seq, ts, received_at, time_basis, co2_ppm, temperature_c, \
          humidity_pct, lux_avg, lux_max, quality, extra, date, domain, source) \
         VALUES (?, ?, ?, ?, ?, 'device', ?, ?, ?, NULL, NULL, 0, ?, ?, 'environment', 'esphome')",
        vec![
            station.into(),
            boot.into(),
            SqlVal::Int(seq),
            SqlVal::DateTime(ts_naive),
            SqlVal::DateTime(ts_naive),
            SqlVal::int_opt(co2),
            SqlVal::float_opt(temp),
            SqlVal::float_opt(rh),
            SqlVal::json_opt(extra),
            SqlVal::Date(date),
        ],
    )
    .await?;
    Ok(())
}

/// Sleep-window row in `garmin_daily`.
pub async fn add_garmin_sleep(
    conn: &mut Conn,
    day: Date,
    sleep_start: Option<DateTime>,
    sleep_end: Option<DateTime>,
) -> CoreResult<()> {
    conn.execute(
        "INSERT INTO garmin_daily (date, domain, source, sleep_start, sleep_end) \
         VALUES (?, 'garmin', 'garmin_api', ?, ?) \
         ON CONFLICT (date) DO UPDATE SET sleep_start = excluded.sleep_start, sleep_end = excluded.sleep_end",
        vec![
            SqlVal::Date(day),
            SqlVal::datetime_opt(sleep_start),
            SqlVal::datetime_opt(sleep_end),
        ],
    )
    .await?;
    Ok(())
}

pub fn assert_close(actual: f64, expected: f64, tol: f64) {
    assert!(
        (actual - expected).abs() <= tol,
        "expected {expected} ± {tol}, got {actual}"
    );
}
