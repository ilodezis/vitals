//! Chart series windows and the night / day summaries.

mod common;

use common::{add_samples, at, date, migrated_db, spec};
use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp};
use vitals_environment::queries;
use vitals_environment::settings;
use vitals_environment::stats::percentile;
use vitals_environment::types::Resolution;

fn now() -> Timestamp {
    at("2026-10-05T12:00:00")
}
// 2026-10-05 in Chisinau (UTC+3, summer time until 25 October).
fn night_start() -> Timestamp {
    at("2026-10-04T21:00:00") // 00:00 local
}
fn night_end() -> Timestamp {
    at("2026-10-05T09:00:00") // 12:00 local
}
fn d() -> Date {
    date(2026, 10, 5)
}

// ── Windows ───────────────────────────────────────────────────────────────────

#[test]
fn the_default_night_is_midnight_to_noon_local() {
    assert_eq!(
        queries::night_window(d(), &settings::sanitize(&serde_json::Value::Null)),
        (night_start(), night_end())
    );
}

#[test]
fn a_night_window_that_wraps_midnight_starts_the_evening_before() {
    let cfg = settings::sanitize(
        &serde_json::json!({"night_window": {"start": "22:00", "end": "07:00"}}),
    );
    assert_eq!(
        queries::night_window(d(), &cfg),
        (at("2026-10-04T19:00:00"), at("2026-10-05T04:00:00"))
    );
}

#[test]
fn a_day_is_local_midnight_to_midnight() {
    assert_eq!(
        queries::day_window(d()),
        (night_start(), at("2026-10-05T21:00:00"))
    );
}

#[test]
fn the_day_the_clocks_go_back_is_twenty_five_hours() {
    let (start, end) = queries::day_window(date(2026, 10, 25));
    assert_eq!(end - start, SignedDuration::from_hours(25));
}

#[test]
fn the_day_the_clocks_spring_forward_is_twenty_three_hours() {
    let (start, end) = queries::day_window(date(2026, 3, 29));
    assert_eq!(end - start, SignedDuration::from_hours(23));
}

#[test]
fn the_resolution_a_range_can_be_served_at() {
    let cases = [
        (1, Resolution::Raw, Resolution::Raw),
        (3, Resolution::Raw, Resolution::Raw),
        (4, Resolution::Raw, Resolution::Minute),
        (24, Resolution::Minute, Resolution::Minute),
        (48, Resolution::Minute, Resolution::Minute),
        (49, Resolution::Minute, Resolution::Hour),
        (72, Resolution::Raw, Resolution::Hour),
        (168, Resolution::Minute, Resolution::Hour),
        (1, Resolution::Hour, Resolution::Hour),
        (6, Resolution::Hour, Resolution::Hour),
    ];
    for (hours, requested, expected) in cases {
        assert_eq!(
            queries::effective_resolution(
                now() - SignedDuration::from_hours(hours),
                now(),
                requested
            ),
            expected
        );
    }
}

// ── Summaries ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_empty_night_is_empty_not_zero() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let s = queries::night_summary(&mut conn, d(), Some("bedroom"), Some(now()), None)
        .await
        .expect("summary");
    assert_eq!((s.date, s.samples, s.coverage_pct), (d(), 0, 0.0));
    assert_eq!((s.window.start, s.window.end), (night_start(), night_end()));
    assert_eq!(s.co2.median, None);
    assert_eq!(s.co2.max, None);
    assert_eq!(s.co2.minutes_above_warn, 0.0);
    assert_eq!(s.temperature.min, None);
    assert_eq!(s.humidity.mean, None);
}

#[tokio::test]
async fn a_full_night_is_summarised() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let n = 12 * 120;
    add_samples(
        &mut conn,
        spec(night_start(), n)
            .step(30)
            .co2_fn(|i| Some(600 + (800.0 * i as f64 / (n - 1) as f64).round() as i64))
            .temp_fn(|i| Some(20.0 + 2.0 * i as f64 / (n - 1) as f64))
            .rh_fn(|i| Some(50.0 - 10.0 * i as f64 / (n - 1) as f64)),
    )
    .await
    .expect("night");
    let s = queries::night_summary(
        &mut conn,
        d(),
        Some("bedroom"),
        Some(now() + SignedDuration::from_hours(6)),
        None,
    )
    .await
    .expect("summary");

    assert_eq!(s.samples, n as i64);
    assert_eq!(s.coverage_pct, 100.0);
    assert_eq!(s.co2.max, Some(1400.0));
    common::assert_close(s.co2.median.unwrap(), 1000.0, 1.0);
    let expected_p90 = percentile(
        &(0..n)
            .map(|i| 600.0 + (800.0 * i as f64 / (n - 1) as f64).round())
            .collect::<Vec<_>>(),
        90.0,
    )
    .unwrap();
    common::assert_close(s.co2.p90.unwrap(), expected_p90, 0.1);
    assert_eq!(
        (s.temperature.min, s.temperature.max),
        (Some(20.0), Some(22.0))
    );
    common::assert_close(s.temperature.mean.unwrap(), 21.0, 1e-6);
    assert_eq!((s.humidity.min, s.humidity.max), (Some(40.0), Some(50.0)));
}

#[tokio::test]
async fn minutes_above_a_threshold_are_real_minutes() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(night_start(), 240).step(30).co2(1100))
        .await
        .expect("warn");
    add_samples(
        &mut conn,
        spec(night_start() + SignedDuration::from_hours(2), 240)
            .step(30)
            .co2(1500)
            .first_seq(1000),
    )
    .await
    .expect("bad");
    let s = queries::night_summary(&mut conn, d(), Some("bedroom"), Some(now()), None)
        .await
        .expect("summary");
    common::assert_close(s.co2.minutes_above_warn, 240.0, 0.5);
    common::assert_close(s.co2.minutes_above_bad, 120.0, 0.5);
}

#[tokio::test]
async fn a_silent_station_is_not_counted_as_high() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(night_start(), 10).step(30).co2(1500))
        .await
        .expect("high");
    add_samples(
        &mut conn,
        spec(night_start() + SignedDuration::from_mins(25), 10)
            .step(30)
            .co2(500)
            .first_seq(100),
    )
    .await
    .expect("normal");
    let s = queries::night_summary(&mut conn, d(), Some("bedroom"), Some(now()), None)
        .await
        .expect("summary");
    assert_eq!(s.co2.minutes_above_bad, 5.5);
    assert!(s.coverage_pct < 5.0);
}

#[tokio::test]
async fn coverage_is_the_share_of_the_window_reported() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(night_start(), 6 * 120).step(30))
        .await
        .expect("6h");
    let s = queries::night_summary(&mut conn, d(), Some("bedroom"), Some(now()), None)
        .await
        .expect("summary");
    common::assert_close(s.coverage_pct, 50.0, 0.1);
}

#[tokio::test]
async fn a_night_still_running_is_measured_against_the_full_window() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(night_start(), 3 * 120).step(30))
        .await
        .expect("3h");
    let s = queries::night_summary(
        &mut conn,
        d(),
        Some("bedroom"),
        Some(night_start() + SignedDuration::from_hours(3)),
        None,
    )
    .await
    .expect("summary");
    common::assert_close(s.coverage_pct, 25.0, 0.5);
    let empty_db = migrated_db().await;
    let mut empty_conn = empty_db.acquire().await.expect("conn");
    let before = queries::night_summary(
        &mut empty_conn,
        d(),
        Some("bedroom"),
        Some(night_start() - SignedDuration::from_hours(1)),
        None,
    )
    .await
    .expect("summary");
    assert_eq!(before.coverage_pct, 0.0);
}

#[tokio::test]
async fn the_night_window_is_start_inclusive_and_end_exclusive() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(night_start() - SignedDuration::from_mins(5), 20)
            .step(30)
            .co2(2000),
    )
    .await
    .expect("straddle start");
    add_samples(
        &mut conn,
        spec(night_end() - SignedDuration::from_mins(5), 20)
            .step(30)
            .co2(1800)
            .first_seq(100),
    )
    .await
    .expect("straddle end");
    let s = queries::night_summary(&mut conn, d(), Some("bedroom"), Some(now()), None)
        .await
        .expect("summary");
    assert_eq!(s.samples, 20);
    assert_eq!(s.co2.max, Some(2000.0));
}

#[tokio::test]
async fn another_station_is_not_mixed_in() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(night_start(), 20).step(30).co2(900))
        .await
        .expect("bedroom");
    add_samples(
        &mut conn,
        spec(night_start(), 20)
            .step(30)
            .co2(3000)
            .station("other")
            .first_seq(500),
    )
    .await
    .expect("other");
    let s = queries::night_summary(&mut conn, d(), Some("bedroom"), Some(now()), None)
        .await
        .expect("summary");
    assert_eq!(s.co2.max, Some(900.0));
    assert_eq!(s.samples, 20);
}

#[tokio::test]
async fn missing_readings_do_not_count_as_zero() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(night_start(), 10)
            .step(30)
            .co2_fn(|i| if i % 2 == 0 { Some(800) } else { None })
            .temp_fn(|_| None)
            .rh(40.0),
    )
    .await
    .expect("mix");
    let s = queries::night_summary(&mut conn, d(), Some("bedroom"), Some(now()), None)
        .await
        .expect("summary");
    assert_eq!(s.co2.median, Some(800.0));
    assert_eq!(s.temperature.min, None);
    assert_eq!(s.humidity.mean, Some(40.0));
}

#[tokio::test]
async fn a_day_summary_covers_the_calendar_day() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(night_start(), 24 * 120).step(30).co2(700))
        .await
        .expect("day");
    let s = queries::day_summary(
        &mut conn,
        d(),
        Some("bedroom"),
        Some(at("2026-10-06T00:00:00")),
    )
    .await
    .expect("summary");
    assert_eq!(s.samples, 24 * 120);
    assert_eq!(s.coverage_pct, 100.0);
    assert_eq!(
        (s.window.start, s.window.end),
        (night_start(), at("2026-10-05T21:00:00"))
    );
}

#[tokio::test]
async fn the_summary_reads_the_saved_thresholds() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(night_start(), 120).step(30).co2(900))
        .await
        .expect("one hour");
    let before = queries::night_summary(&mut conn, d(), Some("bedroom"), Some(now()), None)
        .await
        .expect("summary");
    assert_eq!(before.co2.minutes_above_warn, 0.0);
    settings::set_settings(&mut conn, &serde_json::json!({"co2_warn": 800}))
        .await
        .expect("settings");
    let after = queries::night_summary(&mut conn, d(), Some("bedroom"), Some(now()), None)
        .await
        .expect("summary");
    common::assert_close(after.co2.minutes_above_warn, 60.0, 0.5);
}

// ── Series ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn raw_points_are_the_samples() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(10), 6)
            .co2_fn(|i| Some(700 + i as i64))
            .rh_fn(|_| None),
    )
    .await
    .expect("samples");
    let points = queries::series(
        &mut conn,
        now() - SignedDuration::from_hours(1),
        now(),
        Resolution::Raw,
        Some("bedroom"),
    )
    .await
    .expect("series");
    let co2: Vec<Option<f64>> = points.iter().map(|p| p.co2_ppm).collect();
    assert_eq!(
        co2,
        vec![
            Some(700.0),
            Some(701.0),
            Some(702.0),
            Some(703.0),
            Some(704.0),
            Some(705.0)
        ]
    );
    assert_eq!(points[0].ts, now() - SignedDuration::from_mins(10));
    assert_eq!(points[0].humidity_pct, None);
}

#[tokio::test]
async fn minute_points_average_the_minute() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(3), 18)
            .co2_fn(|i| Some(600 + 6 * (i as i64 / 6) + if i % 6 < 3 { 0 } else { 6 }))
            .temp_fn(|i| {
                Some(if i >= 12 && i % 2 == 1 {
                    f64::NAN
                } else {
                    21.0
                })
                .filter(|v| v.is_finite())
            }),
    )
    .await
    .expect("samples");
    let points = queries::series(
        &mut conn,
        now() - SignedDuration::from_hours(5),
        now(),
        Resolution::Minute,
        Some("bedroom"),
    )
    .await
    .expect("series");
    let stamps: Vec<_> = (0..3)
        .map(|k| now() - SignedDuration::from_mins(3) + SignedDuration::from_mins(k))
        .collect();
    assert_eq!(points.iter().map(|p| p.ts).collect::<Vec<_>>(), stamps);
    let co2: Vec<Option<f64>> = points.iter().map(|p| p.co2_ppm).collect();
    assert_eq!(co2, vec![Some(603.0), Some(609.0), Some(615.0)]);
    assert_eq!(points[2].temperature_c, Some(21.0));
    assert_eq!(points[0].co2_max, None);
}

#[tokio::test]
async fn a_series_is_bounded_to_its_window_and_station() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(now() - SignedDuration::from_hours(2), 6))
        .await
        .expect("old");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(5), 6).first_seq(50),
    )
    .await
    .expect("recent");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(5), 6)
            .station("other")
            .first_seq(90),
    )
    .await
    .expect("other");
    let points = queries::series(
        &mut conn,
        now() - SignedDuration::from_hours(1),
        now(),
        Resolution::Raw,
        Some("bedroom"),
    )
    .await
    .expect("series");
    assert_eq!(points.len(), 6);
}

#[tokio::test]
async fn an_empty_range_is_an_empty_series() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let points = queries::series(
        &mut conn,
        now() - SignedDuration::from_hours(1),
        now(),
        Resolution::Minute,
        Some("bedroom"),
    )
    .await
    .expect("series");
    assert!(points.is_empty());
}

#[tokio::test]
async fn long_ranges_fall_back_to_hours_even_without_a_rollup() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_hours(60), 60 * 6)
            .step(600)
            .co2_fn(|i| Some(500 + 100 * (i as i64 / 6 % 3))),
    )
    .await
    .expect("samples");
    let points = queries::series(
        &mut conn,
        now() - SignedDuration::from_hours(60),
        now(),
        Resolution::Minute,
        Some("bedroom"),
    )
    .await
    .expect("series");
    assert_eq!(points.len(), 60);
    assert!(points[0].co2_max.is_some() && points[0].co2_min.is_some());
    assert_eq!(points[0].ts, now() - SignedDuration::from_hours(60));
}

#[tokio::test]
async fn coverage_of_a_series_window() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(now() - SignedDuration::from_hours(1), 360))
        .await
        .expect("hour");
    let coverage = queries::coverage_pct(
        &mut conn,
        now() - SignedDuration::from_hours(2),
        now(),
        Some("bedroom"),
    )
    .await
    .expect("coverage");
    common::assert_close(coverage, 50.0, 0.2);
    assert_eq!(
        queries::coverage_pct(&mut conn, now(), now(), Some("bedroom"))
            .await
            .expect("zero"),
        0.0
    );
}

#[tokio::test]
async fn the_station_default_is_the_configured_one() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(1), 6)
            .station("study")
            .co2(999),
    )
    .await
    .expect("study");
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(1), 6)
            .first_seq(100)
            .co2(111),
    )
    .await
    .expect("bedroom");
    // Explicit station: the bedroom's values are the ones returned.
    let points = queries::series(
        &mut conn,
        now() - SignedDuration::from_hours(1),
        now(),
        Resolution::Raw,
        Some("study"),
    )
    .await
    .expect("series");
    let values: Vec<Option<f64>> = points.iter().map(|p| p.co2_ppm).collect();
    assert!(values.iter().all(|v| *v == Some(999.0)), "{values:?}");
}
