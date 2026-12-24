//! The hourly rollup and the chart reads built on it.

mod common;

use common::{add_samples, at, date, migrated_db, spec};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use vitals_core::db::DbRowHelpers;
use vitals_core::timeutils::as_utc;
use vitals_environment::queries;
use vitals_environment::rollup::{self, aggregate_hours, floor_hour, SampleRow};
use vitals_environment::types::Resolution;
use vitals_settings::modules_service;

fn h0() -> Timestamp {
    at("2026-10-05T10:00:00")
}

fn row(
    ts: Timestamp,
    co2: Option<i64>,
    temp: Option<f64>,
    rh: Option<f64>,
    lux: Option<f64>,
    lux_max: Option<f64>,
) -> SampleRow {
    SampleRow::new(ts, co2, temp, rh, lux, lux_max)
}

// ── The numbers of an hour ────────────────────────────────────────────────────

#[test]
fn an_hour_of_ten_second_samples_is_fully_covered() {
    let rows: Vec<SampleRow> = (0..360)
        .map(|i| {
            row(
                h0() + SignedDuration::from_secs(10 * i),
                Some(500 + i),
                Some(21.0),
                Some(45.0),
                None,
                None,
            )
        })
        .collect();
    let hours = aggregate_hours(&rows);
    let hs = hours.get(&h0()).expect("hour");
    assert_eq!(
        (hs.hour_start, hs.sample_count, hs.coverage_pct),
        (h0(), 360, 100.0)
    );
    assert_eq!((hs.co2_min, hs.co2_max), (Some(500), Some(859)));
    common::assert_close(hs.co2_mean.unwrap(), 679.5, 0.05);
    common::assert_close(hs.co2_p90.unwrap(), 500.0 + 0.9 * 359.0, 0.05);
    assert_eq!(
        (hs.temp_mean, hs.temp_min, hs.temp_max),
        (Some(21.0), Some(21.0), Some(21.0))
    );
    assert_eq!(
        (hs.rh_mean, hs.rh_min, hs.rh_max),
        (Some(45.0), Some(45.0), Some(45.0))
    );
    assert_eq!(hs.lux_mean, None);
    assert_eq!(hs.lux_max, None);
}

#[test]
fn coverage_counts_only_the_time_reported() {
    let mut rows: Vec<SampleRow> = (0..180)
        .map(|i| {
            row(
                h0() + SignedDuration::from_secs(10 * i),
                Some(800),
                Some(21.0),
                Some(45.0),
                None,
                None,
            )
        })
        .collect();
    rows.extend((0..60).map(|i| {
        row(
            h0() + SignedDuration::from_mins(50) + SignedDuration::from_secs(10 * i),
            Some(800),
            Some(21.0),
            Some(45.0),
            None,
            None,
        )
    }));
    let hs = aggregate_hours(&rows).remove(&h0()).expect("hour");
    // 179 intervals of 10 s and the last of them capped at 60 s, then 59 of 10 s
    // and the final snapshot's 10 s: 2450 s of the 3600.
    common::assert_close(hs.coverage_pct, 2450.0 / 3600.0 * 100.0, 0.05);
}

#[test]
fn a_gap_across_the_hour_boundary_is_split_not_double_counted() {
    let rows = vec![
        row(
            h0() + SignedDuration::from_mins(59) + SignedDuration::from_secs(40),
            Some(800),
            Some(21.0),
            Some(45.0),
            None,
            None,
        ),
        row(
            h0() + SignedDuration::from_hours(1) + SignedDuration::from_secs(20),
            Some(800),
            Some(21.0),
            Some(45.0),
            None,
            None,
        ),
    ];
    let hours = aggregate_hours(&rows);
    common::assert_close(hours[&h0()].coverage_pct, 20.0 / 3600.0 * 100.0, 0.1);
    common::assert_close(
        hours[&(h0() + SignedDuration::from_hours(1))].coverage_pct,
        30.0 / 3600.0 * 100.0,
        0.1,
    );
}

#[test]
fn missing_readings_are_left_out_of_the_hour() {
    let rows = vec![
        row(h0(), None, Some(20.0), Some(45.0), None, None),
        row(
            h0() + SignedDuration::from_secs(10),
            Some(900),
            None,
            Some(45.0),
            None,
            None,
        ),
    ];
    let hs = aggregate_hours(&rows).remove(&h0()).expect("hour");
    assert_eq!(
        (hs.co2_mean, hs.co2_min, hs.co2_max),
        (Some(900.0), Some(900), Some(900))
    );
    assert_eq!(hs.temp_mean, Some(20.0));
}

#[test]
fn an_hour_with_no_values_for_a_quantity_leaves_it_null() {
    let hs = aggregate_hours(&[row(h0(), None, None, None, None, None)])
        .remove(&h0())
        .expect("hour");
    assert_eq!(hs.sample_count, 1);
    assert_eq!(
        (hs.co2_mean, hs.co2_min, hs.temp_mean, hs.rh_mean),
        (None, None, None, None)
    );
}

#[test]
fn light_peaks_prefer_the_explicit_maximum() {
    let hs = aggregate_hours(&[
        row(
            h0(),
            Some(800),
            Some(21.0),
            Some(45.0),
            Some(2.0),
            Some(9.0),
        ),
        row(
            h0() + SignedDuration::from_secs(10),
            Some(800),
            Some(21.0),
            Some(45.0),
            Some(4.0),
            Some(5.0),
        ),
    ])
    .remove(&h0())
    .expect("hour");
    assert_eq!((hs.lux_mean, hs.lux_max), (Some(3.0), Some(9.0)));

    let hs = aggregate_hours(&[
        row(h0(), Some(800), Some(21.0), Some(45.0), Some(2.0), None),
        row(
            h0() + SignedDuration::from_secs(10),
            Some(800),
            Some(21.0),
            Some(45.0),
            Some(4.0),
            None,
        ),
    ])
    .remove(&h0())
    .expect("hour");
    assert_eq!(hs.lux_max, Some(4.0));
}

// ── Writing them ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn rollup_range_writes_one_row_per_hour_with_data() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(h0(), 720).co2_fn(|i| Some(if i < 360 { 600 } else { 1200 })),
    )
    .await
    .expect("samples");
    let written = rollup::rollup_range(
        &mut conn,
        "bedroom",
        h0(),
        h0() + SignedDuration::from_hours(4),
    )
    .await
    .expect("rollup");
    assert_eq!(written, 2);

    let rows = conn
        .query_all(
            "SELECT * FROM environment_hourly ORDER BY hour_start",
            vec![],
        )
        .await
        .expect("hourly");
    assert_eq!(rows.len(), 2);
    let first = &rows[0];
    let second = &rows[1];
    assert_eq!(first.datetime("hour_start").map(as_utc), Some(h0()));
    assert_eq!(second.opt_float("co2_mean"), Some(1200.0));
    assert_eq!(
        (
            first.str("domain").as_deref(),
            first.str("source").as_deref(),
            first.str("station_id").as_deref()
        ),
        (Some("environment"), Some("esphome"), Some("bedroom"))
    );
    assert_eq!(first.date("date"), Some(date(2026, 10, 5)));
    assert_eq!(first.opt_float("coverage_pct"), Some(100.0));
    assert_eq!(first.opt_int("sample_count"), Some(360));
}

#[tokio::test]
async fn rolling_up_twice_changes_nothing() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(h0(), 360))
        .await
        .expect("samples");
    rollup::rollup_range(
        &mut conn,
        "bedroom",
        h0(),
        h0() + SignedDuration::from_hours(1),
    )
    .await
    .expect("first");
    let before = conn
        .query_one(
            "SELECT id, sample_count, co2_mean, updated_at FROM environment_hourly",
            vec![],
        )
        .await
        .expect("row");
    rollup::rollup_range(
        &mut conn,
        "bedroom",
        h0(),
        h0() + SignedDuration::from_hours(1),
    )
    .await
    .expect("second");
    let after = conn
        .query_one(
            "SELECT id, sample_count, co2_mean, updated_at FROM environment_hourly",
            vec![],
        )
        .await
        .expect("row");
    assert_eq!(before, after);
    let count = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM environment_hourly", vec![])
        .await
        .expect("count");
    assert_eq!(count, Some(1));
}

#[tokio::test]
async fn a_late_sample_updates_the_hour_it_belongs_to() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(h0(), 100).co2(700))
        .await
        .expect("samples");
    rollup::rollup_range(
        &mut conn,
        "bedroom",
        h0(),
        h0() + SignedDuration::from_hours(1),
    )
    .await
    .expect("first");
    common::add_sample_row(
        &mut conn,
        h0() + SignedDuration::from_mins(50),
        9999,
        "bedroom",
        "b2",
        Some(1700),
        Some(21.0),
        Some(45.0),
        None,
    )
    .await
    .expect("late");
    rollup::rollup_range(
        &mut conn,
        "bedroom",
        h0(),
        h0() + SignedDuration::from_hours(1),
    )
    .await
    .expect("second");
    let hour = conn
        .query_one("SELECT * FROM environment_hourly", vec![])
        .await
        .expect("hour")
        .expect("row");
    assert_eq!(hour.opt_int("sample_count"), Some(101));
    assert_eq!(hour.opt_int("co2_max"), Some(1700));
}

#[tokio::test]
async fn the_gap_to_the_next_chunk_is_measured_not_assumed() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(h0() + SignedDuration::from_mins(50), 30).step(40),
    )
    .await
    .expect("samples");
    rollup::rollup_range(
        &mut conn,
        "bedroom",
        h0(),
        h0() + SignedDuration::from_hours(1),
    )
    .await
    .expect("rollup");
    let hour = conn
        .query_one("SELECT * FROM environment_hourly", vec![])
        .await
        .expect("hour")
        .expect("row");
    common::assert_close(
        hour.opt_float("coverage_pct").unwrap(),
        10.0 * 60.0 / 3600.0 * 100.0,
        0.2,
    );
}

// ── The job ───────────────────────────────────────────────────────────────────

async fn enable_environment(conn: &mut vitals_core::db::Conn) {
    modules_service::set_module_enabled(conn, None, "environment", true)
        .await
        .expect("module");
}

#[tokio::test]
async fn the_first_run_backfills_everything_and_is_then_stable() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    enable_environment(&mut conn).await;
    add_samples(&mut conn, spec(at("2026-10-05T09:15:00"), 6 * 60 * 5))
        .await
        .expect("5h");

    let now = at("2026-10-05T14:30:00");
    rollup::rollup_job_with(&mut conn, None, "http://station.test", "bedroom", now)
        .await
        .expect("first run");
    let hours: Vec<Timestamp> = conn
        .query_all(
            "SELECT * FROM environment_hourly ORDER BY hour_start",
            vec![],
        )
        .await
        .expect("hours")
        .iter()
        .filter_map(|r| r.datetime("hour_start").map(as_utc))
        .collect();
    assert_eq!(
        hours,
        (9..=14)
            .map(|h| at(&format!("2026-10-05T{h:02}:00:00")))
            .collect::<Vec<_>>()
    );
    let snapshot: Vec<(Option<i64>, Option<i64>, Option<f64>)> = conn
        .query_all(
            "SELECT * FROM environment_hourly ORDER BY hour_start",
            vec![],
        )
        .await
        .expect("hours")
        .iter()
        .map(|r| {
            (
                r.opt_int("id"),
                r.opt_int("sample_count"),
                r.opt_float("coverage_pct"),
            )
        })
        .collect();
    rollup::rollup_job_with(&mut conn, None, "http://station.test", "bedroom", now)
        .await
        .expect("second run");
    let snapshot2: Vec<(Option<i64>, Option<i64>, Option<f64>)> = conn
        .query_all(
            "SELECT * FROM environment_hourly ORDER BY hour_start",
            vec![],
        )
        .await
        .expect("hours")
        .iter()
        .map(|r| {
            (
                r.opt_int("id"),
                r.opt_int("sample_count"),
                r.opt_float("coverage_pct"),
            )
        })
        .collect();
    assert_eq!(snapshot, snapshot2);
}

#[tokio::test]
async fn a_later_run_picks_up_new_data_and_the_previous_hour() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    enable_environment(&mut conn).await;
    add_samples(&mut conn, spec(at("2026-10-05T13:00:00"), 6 * 60).step(10))
        .await
        .expect("13:00 hour");
    let now = at("2026-10-05T14:30:00");
    rollup::rollup_job_with(&mut conn, None, "http://station.test", "bedroom", now)
        .await
        .expect("first run");

    add_samples(
        &mut conn,
        spec(at("2026-10-05T14:00:00"), 6 * 30)
            .step(10)
            .first_seq(10_000),
    )
    .await
    .expect("14:00 hour");
    common::add_sample_row(
        &mut conn,
        at("2026-10-05T13:59:55"),
        20_000,
        "bedroom",
        "b2",
        Some(2500),
        Some(21.0),
        Some(45.0),
        None,
    )
    .await
    .expect("late");
    rollup::rollup_job_with(&mut conn, None, "http://station.test", "bedroom", now)
        .await
        .expect("second run");

    let rows = conn
        .query_all(
            "SELECT * FROM environment_hourly ORDER BY hour_start",
            vec![],
        )
        .await
        .expect("hours");
    let by_hour: std::collections::HashMap<Timestamp, _> = rows
        .iter()
        .filter_map(|r| r.datetime("hour_start").map(|d| (as_utc(d), r)))
        .collect();
    assert_eq!(
        by_hour[&at("2026-10-05T13:00:00")].opt_int("co2_max"),
        Some(2500)
    );
    assert_eq!(
        by_hour[&at("2026-10-05T14:00:00")].opt_int("sample_count"),
        Some(180)
    );
}

#[tokio::test]
async fn the_job_does_nothing_without_a_station_or_with_the_module_off() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    enable_environment(&mut conn).await;
    add_samples(&mut conn, spec(h0(), 100))
        .await
        .expect("samples");

    rollup::rollup_job_with(&mut conn, None, "", "bedroom", at("2026-10-05T14:30:00"))
        .await
        .expect("no station");
    let count = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM environment_hourly", vec![])
        .await
        .expect("count");
    assert_eq!(count, Some(0));

    modules_service::set_module_enabled(&mut conn, None, "environment", false)
        .await
        .expect("off");
    rollup::rollup_job_with(
        &mut conn,
        None,
        "http://station.test",
        "bedroom",
        at("2026-10-05T14:30:00"),
    )
    .await
    .expect("module off");
    let count = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM environment_hourly", vec![])
        .await
        .expect("count");
    assert_eq!(count, Some(0));
}

#[tokio::test]
async fn the_job_with_no_samples_is_a_no_op() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    enable_environment(&mut conn).await;
    rollup::rollup_job_with(
        &mut conn,
        None,
        "http://station.test",
        "bedroom",
        at("2026-10-05T14:30:00"),
    )
    .await
    .expect("no samples");
    let count = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM environment_hourly", vec![])
        .await
        .expect("count");
    assert_eq!(count, Some(0));
}

#[tokio::test]
async fn hour_points_come_from_the_table_and_the_live_tail_agree() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(at("2026-10-05T08:00:00"), 6 * 60 * 6 + 6 * 30)
            .step(10)
            .co2_fn(|i| Some(500 + (i as i64 / 360) * 100)),
    )
    .await
    .expect("samples");
    rollup::rollup_range(
        &mut conn,
        "bedroom",
        at("2026-10-05T08:00:00"),
        at("2026-10-05T15:00:00"),
    )
    .await
    .expect("rollup");

    // Corrupt a stored old hour: the read must prefer the table for old hours…
    conn.execute(
        "UPDATE environment_hourly SET co2_mean = 12345.0 WHERE hour_start = ?",
        vitals_core::params![TimeZone::UTC.to_datetime(at("2026-10-05T09:00:00"))],
    )
    .await
    .expect("corrupt old");
    // …and recompute the newest two hours from the samples, whatever the table says.
    conn.execute(
        "UPDATE environment_hourly SET co2_mean = 54321.0 WHERE hour_start = ?",
        vitals_core::params![TimeZone::UTC.to_datetime(at("2026-10-05T14:00:00"))],
    )
    .await
    .expect("corrupt new");

    let now = at("2026-10-05T14:30:00");
    let points = queries::series(
        &mut conn,
        now - SignedDuration::from_hours(7),
        now,
        Resolution::Hour,
        Some("bedroom"),
    )
    .await
    .expect("series");
    let by_ts: std::collections::HashMap<_, _> = points.iter().map(|p| (p.ts, p)).collect();
    assert_eq!(by_ts[&at("2026-10-05T09:00:00")].co2_ppm, Some(12345.0));
    assert_eq!(by_ts[&at("2026-10-05T14:00:00")].co2_ppm, Some(1100.0));
    assert_eq!(by_ts[&at("2026-10-05T14:00:00")].co2_max, Some(1100.0));
    let hours: Vec<i8> = points
        .iter()
        .map(|p| TimeZone::UTC.to_datetime(p.ts).hour())
        .collect();
    assert_eq!(hours, vec![8, 9, 10, 11, 12, 13, 14]);
}

#[tokio::test]
async fn long_coverage_is_read_from_the_hourly_rows() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let now = at("2026-10-05T14:00:00");
    add_samples(
        &mut conn,
        spec(now - SignedDuration::from_hours(72), 6 * 60 * 36).step(10),
    )
    .await
    .expect("36h");
    rollup::rollup_range(
        &mut conn,
        "bedroom",
        now - SignedDuration::from_hours(72),
        now,
    )
    .await
    .expect("rollup");
    let coverage = queries::coverage_pct(
        &mut conn,
        now - SignedDuration::from_hours(72),
        now,
        Some("bedroom"),
    )
    .await
    .expect("coverage");
    common::assert_close(coverage, 50.0, 0.5);
}

#[tokio::test]
async fn floor_hour_strips_minutes_and_seconds() {
    let ts = at("2026-10-05T10:42:31");
    assert_eq!(floor_hour(ts), at("2026-10-05T10:00:00"));
    assert_eq!(
        floor_hour(at("2026-10-05T10:00:00")),
        at("2026-10-05T10:00:00")
    );
}
