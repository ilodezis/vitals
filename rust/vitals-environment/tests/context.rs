//! Shaping for the surfaces: local times, pruned nulls, caps and truncation.

mod common;

use common::{add_garmin_sleep, add_sample_row, add_samples, at, date, migrated_db, spec};
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ToSpan};
use serde_json::{json, Value};
use vitals_core::db::Conn;
use vitals_core::timeutils::local_naive_to_utc;
use vitals_environment::context as ctx;
use vitals_environment::settings::EnvSettings;
use vitals_environment::types::{Co2Stats, NightSummary, RangeStats, Window};

fn local(day: Date, hour: i8, minute: i8) -> Timestamp {
    local_naive_to_utc(day.at(hour, minute, 0, 0))
}

fn naive(day: Date, hour: i8, minute: i8) -> DateTime {
    day.at(hour, minute, 0, 0)
}

fn night(day: Date) -> NightSummary {
    NightSummary {
        date: day,
        window: Window::new(local(day, 0, 0), local(day, 12, 0)),
        samples: 2000,
        coverage_pct: 93.44,
        co2: Co2Stats {
            median: Some(812.4),
            p90: Some(1180.0),
            max: Some(1620.0),
            minutes_above_warn: 95.0,
            minutes_above_bad: 22.46,
        },
        temperature: RangeStats {
            min: Some(19.21),
            mean: Some(20.14),
            max: Some(21.0),
        },
        humidity: RangeStats {
            min: Some(44.0),
            mean: Some(51.5),
            max: Some(58.04),
        },
    }
}

// ── shaping helpers ──────────────────────────────────────────────────────────

#[test]
fn prune_drops_nulls_and_empty_groups_but_keeps_zero() {
    let raw = json!({
        "a": null, "b": 0, "c": {"x": null}, "d": {"y": 1, "z": null},
        "e": [{"k": null, "v": 2}], "f": "",
    });
    assert_eq!(
        ctx::prune(raw),
        json!({"b": 0, "d": {"y": 1}, "e": [{"v": 2}], "f": ""})
    );
}

#[test]
fn a_night_is_shaped_in_local_time_with_rounded_numbers() {
    let shaped = ctx::night_dict(&night(date(2026, 9, 30)), None);
    assert_eq!(
        shaped,
        json!({
            "date": "2026-09-30",
            "window": {"start": "2026-09-30T00:00", "end": "2026-09-30T12:00"},
            "samples": 2000,
            "coverage_pct": 93.4,
            "co2": {"median": 812, "p90": 1180, "max": 1620, "minutes_above_warn": 95.0, "minutes_above_bad": 22.5},
            "temperature": {"min": 19.2, "mean": 20.1, "max": 21.0},
            "humidity": {"min": 44.0, "mean": 51.5, "max": 58.0},
        })
    );
}

#[test]
fn an_empty_night_is_just_its_date_window_and_zero() {
    let mut summary = night(date(2026, 9, 30));
    summary.samples = 0;
    let shaped = ctx::night_dict(&summary, Some("sleep"));
    assert_eq!(
        shaped,
        json!({
            "date": "2026-09-30",
            "window": {"start": "2026-09-30T00:00", "end": "2026-09-30T12:00", "basis": "sleep"},
            "samples": 0,
        })
    );
}

async fn readings(conn: &mut Conn, day: Date, from_h: f64, to_h: f64, co2: i64, tag: &str) {
    let start_local = naive(day, 0, 0) + SignedDuration::from_mins((from_h * 60.0) as i64);
    let minutes = ((to_h - from_h) * 60.0) as usize;
    let start = local_naive_to_utc(start_local);
    add_samples(
        conn,
        spec(start, minutes)
            .step(60)
            .co2(co2)
            .temp(19.0)
            .rh(45.0)
            .boot(tag),
    )
    .await
    .expect("readings");
}

async fn awake_then_asleep(conn: &mut Conn, day: Date) {
    let tag = format!("{}", day.strftime("%m%d"));
    readings(conn, day, 0.0, 0.5, 700, &format!("a{tag}")).await;
    readings(conn, day, 0.5, 2.0, 1500, &format!("b{tag}")).await;
    readings(conn, day, 2.0, 12.0, 700, &format!("c{tag}")).await;
}

async fn night_ending_noon(conn: &mut Conn, day: Date, co2: i64, hours: i64) {
    let end = local(day, 12, 0);
    let start = end - SignedDuration::from_mins(hours * 60);
    add_samples(
        conn,
        spec(start, (hours * 60) as usize)
            .step(60)
            .co2(co2)
            .temp(19.0)
            .rh(45.0)
            .boot(&format!("n{}", day.strftime("%d"))),
    )
    .await
    .expect("night");
}

// ── the live view ────────────────────────────────────────────────────────────

#[tokio::test]
async fn live_view_before_the_station_ever_reported() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let view = ctx::live_view(&mut conn, None).await.expect("view");
    assert_eq!(view["station"], json!({"status": "never"}));
    assert_eq!(view["now"], json!({"co2_zone": "none"}));
    assert_eq!(view["thresholds"]["co2_warn"], json!(1000));
    assert_eq!(view["thresholds"]["co2_bad"], json!(1400));
    assert_eq!(view["timezone"], json!("UTC"));
}

#[tokio::test]
async fn live_view_carries_the_reading_zone_trend_and_a_local_last_seen() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let current = vitals_core::timeutils::now_utc();
    add_samples(
        &mut conn,
        spec(current - SignedDuration::from_secs(300), 30)
            .step(10)
            .co2(1520)
            .temp(21.4)
            .rh(41.2),
    )
    .await
    .expect("samples");
    let view = ctx::live_view(&mut conn, None).await.expect("view");
    assert_eq!(view["station"]["status"], json!("online"));
    let age = view["station"]["age_s"].as_i64().unwrap_or(999);
    assert!((0..=10).contains(&age), "age {age}");
    let expected_seen =
        vitals_core::timeutils::to_local_naive(Some(current - SignedDuration::from_secs(10)))
            .map(|local| local.strftime("%Y-%m-%dT%H:%M:%S").to_string());
    assert_eq!(
        view["station"]["last_seen_at"]
            .as_str()
            .map(|s| s.to_string()),
        expected_seen
    );
    assert_eq!(view["now"]["co2_ppm"], json!(1520));
    assert_eq!(view["now"]["temperature_c"], json!(21.4));
    assert_eq!(view["now"]["humidity_pct"], json!(41.2));
    assert_eq!(view["now"]["co2_zone"], json!("bad"));
}

// ── the history view ─────────────────────────────────────────────────────────

async fn hourly_row(
    conn: &mut Conn,
    day: Date,
    hour_start: Timestamp,
    co2_mean: Option<f64>,
    co2_max: Option<i64>,
    coverage: f64,
) {
    conn.execute(
        "INSERT INTO environment_hourly \
         (station_id, hour_start, sample_count, coverage_pct, co2_mean, co2_min, co2_max, co2_p90, \
          temp_mean, temp_min, temp_max, rh_mean, rh_min, rh_max, lux_mean, lux_max, date, domain, source) \
         VALUES ('bedroom', ?, 360, ?, ?, ?, ?, ?, 21.46, 21.0, 22.0, 44.04, 43.0, 46.0, 3.456, NULL, ?, 'environment', 'esphome')",
        vitals_core::params![
            TimeZone::UTC.to_datetime(hour_start),
            coverage,
            co2_mean,
            co2_max,
            co2_max,
            co2_max,
            day
        ],
    )
    .await
    .expect("hourly");
}

#[tokio::test]
async fn hourly_history_is_columnar_local_and_rounded() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    hourly_row(
        &mut conn,
        date(2026, 10, 1),
        local(date(2026, 10, 1), 9, 0),
        Some(612.4),
        Some(652),
        100.0,
    )
    .await;
    hourly_row(
        &mut conn,
        date(2026, 10, 1),
        local(date(2026, 10, 1), 10, 0),
        Some(655.0),
        Some(695),
        100.0,
    )
    .await;

    let out = ctx::history_view(
        &mut conn,
        Some(date(2026, 10, 1)),
        Some(date(2026, 10, 1)),
        "hour",
        800,
    )
    .await
    .expect("history");

    assert_eq!(out["granularity"], json!("hour"));
    assert_eq!(
        out["columns"],
        json!([
            "ts",
            "co2_ppm",
            "co2_max",
            "co2_min",
            "temperature_c",
            "humidity_pct",
            "lux"
        ])
    );
    assert_eq!(
        out["rows"],
        json!([
            ["2026-10-01T09:00", 612, 652, 652, 21.5, 44.0, 3.5],
            ["2026-10-01T10:00", 655, 695, 695, 21.5, 44.0, 3.5],
        ])
    );
    assert_eq!(out["count"], json!(2));
    assert_eq!(out["truncated"], json!(false));
    assert_eq!(
        out["window"],
        json!({"start": "2026-10-01", "end": "2026-10-01"})
    );
    assert_eq!(out["coverage_pct"], json!(8.3));
    assert_eq!(out["timezone"], json!("UTC"));
    assert_eq!(out["thresholds"]["co2_warn"], json!(1000));
}

#[tokio::test]
async fn minute_history_drops_the_columns_hours_only_carry() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(local(date(2026, 10, 5), 3, 7), 1).co2(900))
        .await
        .expect("sample");
    let out = ctx::history_view(
        &mut conn,
        Some(date(2026, 10, 5)),
        Some(date(2026, 10, 5)),
        "minute",
        800,
    )
    .await
    .expect("history");
    assert_eq!(
        out["columns"],
        json!(["ts", "co2_ppm", "temperature_c", "humidity_pct"])
    );
    assert_eq!(out["rows"], json!([["2026-10-05T03:07", 900, 21.0, 45.0]]));
}

#[tokio::test]
async fn a_light_column_appears_only_once_a_sensor_reports_it() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    hourly_row(
        &mut conn,
        date(2026, 10, 5),
        local(date(2026, 10, 5), 1, 0),
        Some(700.0),
        None,
        100.0,
    )
    .await;
    let out = ctx::history_view(
        &mut conn,
        Some(date(2026, 10, 5)),
        Some(date(2026, 10, 5)),
        "hour",
        800,
    )
    .await
    .expect("history");
    let cols = out["columns"].as_array().expect("columns");
    assert!(cols.iter().any(|c| c == "lux"));
}

#[tokio::test]
async fn hour_history_longer_than_a_month_is_cut_and_says_so() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let out = ctx::history_view(
        &mut conn,
        Some(date(2026, 8, 1)),
        Some(date(2026, 10, 5)),
        "hour",
        800,
    )
    .await
    .expect("history");
    assert_eq!(
        out["window"],
        json!({"start": "2026-08-01", "end": "2026-08-31"})
    );
    assert_eq!(out["truncated"], json!(true));
    let hint = out["hint"].as_str().unwrap_or_default();
    assert!(hint.contains("start_date") && hint.contains("31"), "{hint}");
}

#[tokio::test]
async fn minute_history_is_capped_at_two_days() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let out = ctx::history_view(
        &mut conn,
        Some(date(2026, 10, 1)),
        Some(date(2026, 10, 5)),
        "minute",
        3000,
    )
    .await
    .expect("history");
    assert_eq!(
        out["window"],
        json!({"start": "2026-10-01", "end": "2026-10-02"})
    );
    assert_eq!(out["truncated"], json!(true));
    assert!(out["hint"].as_str().unwrap_or_default().contains('2'));
}

#[tokio::test]
async fn two_days_across_a_clock_change_come_back_as_hours_and_say_so() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    hourly_row(
        &mut conn,
        date(2026, 10, 24),
        local(date(2026, 10, 24), 5, 0),
        Some(650.0),
        Some(690),
        100.0,
    )
    .await;
    let out = ctx::history_view(
        &mut conn,
        Some(date(2026, 10, 24)),
        Some(date(2026, 10, 25)),
        "minute",
        800,
    )
    .await
    .expect("history");
    assert_eq!(out["granularity"], json!("hour"));
    assert_eq!(out["truncated"], json!(false));
    assert!(out["hint"].as_str().unwrap_or_default().contains("hourly"));
}

#[tokio::test]
async fn a_point_limit_truncates_to_the_first_points_and_reports_the_rest() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    for hour in 0..10 {
        hourly_row(
            &mut conn,
            date(2026, 10, 5),
            local(date(2026, 10, 5), hour, 0),
            Some(700.0),
            None,
            100.0,
        )
        .await;
    }
    let out = ctx::history_view(
        &mut conn,
        Some(date(2026, 10, 5)),
        Some(date(2026, 10, 5)),
        "hour",
        3,
    )
    .await
    .expect("history");
    assert_eq!(out["count"], json!(3));
    assert_eq!(out["available"], json!(10));
    assert_eq!(out["truncated"], json!(true));
    assert!(out["hint"].as_str().unwrap_or_default().contains("limit"));
}

#[tokio::test]
async fn other_granularities_are_refused_with_the_valid_ones() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    for granularity in ["raw", "sample", "night", "day", ""] {
        let out = ctx::history_view(&mut conn, None, None, granularity, 800)
            .await
            .expect("history");
        let error = out["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("hour") && error.contains("minute"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn a_reversed_window_is_refused() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let out = ctx::history_view(
        &mut conn,
        Some(date(2026, 10, 5)),
        Some(date(2026, 10, 1)),
        "hour",
        800,
    )
    .await
    .expect("history");
    assert!(out["error"]
        .as_str()
        .unwrap_or_default()
        .contains("start_date"));
}

// ── the night view ───────────────────────────────────────────────────────────

#[tokio::test]
async fn night_view_adds_the_owners_sleeping_lines() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    night_ending_noon(&mut conn, date(2026, 9, 30), 1200, 12).await;
    let out = ctx::night_view(&mut conn, date(2026, 9, 30))
        .await
        .expect("night");
    assert_eq!(out["co2"]["max"], json!(1200));
    assert_eq!(out["window"]["start"], json!("2026-09-30T00:00"));
    assert_eq!(out["window"]["basis"], json!("clock"));
    assert_eq!(out["thresholds"]["temp_sleep_min"], json!(17.0));
    assert_eq!(out["thresholds"]["temp_sleep_max"], json!(20.0));
    assert_eq!(out["timezone"], json!("UTC"));
    assert!(out.get("note").is_none());
}

#[tokio::test]
async fn a_night_without_readings_says_so_instead_of_returning_zeros() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let out = ctx::night_view(&mut conn, date(2026, 9, 30))
        .await
        .expect("night");
    assert_eq!(out["samples"], json!(0));
    assert!(out["note"]
        .as_str()
        .unwrap_or_default()
        .to_lowercase()
        .contains("no station readings"));
    assert!(out.get("co2").is_none());
    assert_eq!(
        out["window"],
        json!({"start": "2026-09-30T00:00", "end": "2026-09-30T12:00", "basis": "clock"})
    );
}

// ── nights across a range ────────────────────────────────────────────────────

#[tokio::test]
async fn nights_lists_only_dates_that_have_station_data() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    for day in [date(2026, 9, 28), date(2026, 9, 30)] {
        add_samples(
            &mut conn,
            spec(local(day, 2, 0), 1)
                .co2(700)
                .boot(&format!("b{}", day.strftime("%d"))),
        )
        .await
        .expect("sample");
    }
    let (found, truncated) = ctx::nights(
        &mut conn,
        Some(date(2026, 9, 1)),
        Some(date(2026, 10, 5)),
        Some(ctx::NIGHTS_LIMIT),
        Some("bedroom"),
    )
    .await
    .expect("nights");
    assert_eq!(
        found.iter().map(|n| n.date).collect::<Vec<_>>(),
        vec![date(2026, 9, 28), date(2026, 9, 30)]
    );
    assert!(!truncated);
}

#[tokio::test]
async fn nights_skips_a_date_whose_window_holds_no_samples() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_samples(&mut conn, spec(local(date(2026, 9, 30), 15, 0), 1).co2(700))
        .await
        .expect("afternoon");
    let (found, _) = ctx::nights(
        &mut conn,
        Some(date(2026, 9, 1)),
        Some(date(2026, 10, 5)),
        Some(ctx::NIGHTS_LIMIT),
        Some("bedroom"),
    )
    .await
    .expect("nights");
    assert!(found.is_empty());
}

#[tokio::test]
async fn nights_keeps_the_newest_when_there_are_more_than_the_limit() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let days: Vec<_> = (0..5).map(|i| date(2026, 9, 20) + i.days()).collect();
    for (i, day) in days.iter().enumerate() {
        add_samples(
            &mut conn,
            spec(local(*day, 2, 0), 1).co2(700).first_seq(i as i64 + 1),
        )
        .await
        .expect("sample");
    }
    let (found, truncated) = ctx::nights(
        &mut conn,
        Some(date(2026, 9, 1)),
        Some(date(2026, 10, 5)),
        Some(3),
        Some("bedroom"),
    )
    .await
    .expect("nights");
    assert_eq!(
        found.iter().map(|n| n.date).collect::<Vec<_>>(),
        days[2..].to_vec()
    );
    assert!(truncated);
}

#[tokio::test]
async fn nights_over_a_range_read_archived_and_live_days_alike() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let archived = date(2026, 9, 20);
    let live = date(2026, 9, 30);
    for (day, count, co2) in [(archived, 3, 600), (live, 5, 900)] {
        add_samples(
            &mut conn,
            spec(local(day, 2, 0), count)
                .co2(co2)
                .boot(&format!("b{}", day.strftime("%d"))),
        )
        .await
        .expect("samples");
    }
    conn.commit().await.expect("commit");
    assert!(vitals_environment::archive::archive_one(&mut conn, live)
        .await
        .expect("archive"));

    let (found, _) = ctx::nights(&mut conn, None, None, None, Some("bedroom"))
        .await
        .expect("nights");

    assert_eq!(
        found
            .iter()
            .map(|n| (n.date, n.samples, n.co2.max))
            .collect::<Vec<_>>(),
        vec![(archived, 3, Some(600.0)), (live, 5, Some(900.0))]
    );
}

// ── hours, as they go into an export ─────────────────────────────────────────

#[tokio::test]
async fn hours_come_out_one_entry_per_day_with_parallel_arrays() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    hourly_row(
        &mut conn,
        date(2026, 10, 3),
        local(date(2026, 10, 3), 23, 0),
        Some(900.0),
        Some(990),
        50.0,
    )
    .await;
    hourly_row(
        &mut conn,
        date(2026, 10, 4),
        local(date(2026, 10, 4), 0, 0),
        Some(700.4),
        Some(780),
        100.0,
    )
    .await;
    let days = ctx::hours_by_day(&mut conn, None, None, None)
        .await
        .expect("hours");
    assert_eq!(
        days,
        vec![
            json!({"date": "2026-10-03", "hours": ["23"], "coverage_pct": [50], "co2_mean": [900],
                   "co2_max": [990], "temperature_mean": [21.5], "humidity_mean": [44.0]}),
            json!({"date": "2026-10-04", "hours": ["00"], "coverage_pct": [100], "co2_mean": [700],
                   "co2_max": [780], "temperature_mean": [21.5], "humidity_mean": [44.0]}),
        ]
    );
}

#[tokio::test]
async fn hours_respect_the_lower_bound() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    hourly_row(
        &mut conn,
        date(2026, 9, 1),
        local(date(2026, 9, 1), 3, 0),
        Some(700.0),
        None,
        100.0,
    )
    .await;
    hourly_row(
        &mut conn,
        date(2026, 10, 1),
        local(date(2026, 10, 1), 3, 0),
        Some(700.0),
        None,
        100.0,
    )
    .await;
    let days = ctx::hours_by_day(&mut conn, Some(date(2026, 9, 15)), None, None)
        .await
        .expect("hours");
    assert_eq!(days.len(), 1);
    assert_eq!(days[0]["date"], json!("2026-10-01"));
}

#[tokio::test]
async fn a_day_with_the_clocks_going_back_keeps_both_repeated_hours() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    // 25 October 2026: Chisinau (tzdb 2026f, EET-2EEST,M3.5.0/3,M10.5.0/4) goes
    // from 04:00 EEST back to 03:00 EET at 01:00 UTC, so local hour "03" happens twice.
    let first = at("2026-10-25T00:00:00"); // 03:00 EEST (+03:00)
    hourly_row(
        &mut conn,
        date(2026, 10, 25),
        first,
        Some(600.0),
        None,
        100.0,
    )
    .await;
    hourly_row(
        &mut conn,
        date(2026, 10, 25),
        first + SignedDuration::from_hours(1), // 03:00 EET (+02:00)
        Some(640.0),
        None,
        100.0,
    )
    .await;
    let days = ctx::hours_by_day(
        &mut conn,
        Some(date(2026, 10, 25)),
        Some(date(2026, 10, 25)),
        None,
    )
    .await
    .expect("hours");
    assert_eq!(days[0]["hours"], json!(["03", "03"]));
    assert_eq!(days[0]["co2_mean"], json!([600, 640]));
}

// ── alerts that fired ────────────────────────────────────────────────────────

async fn add_alert(
    conn: &mut Conn,
    key: &str,
    started_local: DateTime,
    ended_local: Option<DateTime>,
    severity: &str,
    domain: &str,
) {
    // Match production `system_alerts`: both `created_at` and `resolved_at`
    // are stored as naive UTC (`db_now()` / DB `now()`).
    let created_utc = TimeZone::UTC.to_datetime(local_naive_to_utc(started_local));
    let resolved_utc = ended_local.map(|d| TimeZone::UTC.to_datetime(local_naive_to_utc(d)));
    conn.execute(
        "INSERT INTO system_alerts (created_at, domain, severity, message, alert_key, entity_ref, override_at, resolved_at) \
         VALUES (?, ?, ?, ?, ?, ?, NULL, ?)",
        vitals_core::params![
            created_utc,
            domain,
            severity,
            "m",
            key,
            started_local.strftime("%Y-%m-%dT%H:%M:%S").to_string(),
            resolved_utc
        ],
    )
    .await
    .expect("alert");
}

#[tokio::test]
async fn an_alert_episode_comes_with_its_peak_read_off_the_samples() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let started = naive(date(2026, 10, 5), 3, 10);
    add_alert(
        &mut conn,
        "env_co2_bad",
        started,
        Some(naive(date(2026, 10, 5), 3, 40)),
        "warn",
        "environment",
    )
    .await;
    for (minute, co2, seq) in [
        (3 * 60 + 5, 1380, 1),
        (3 * 60 + 20, 1620, 2),
        (3 * 60 + 30, 1450, 3),
        (3 * 60 + 50, 2000, 4),
    ] {
        add_sample_row(
            &mut conn,
            local(date(2026, 10, 5), 0, 0) + SignedDuration::from_mins(minute),
            seq,
            "bedroom",
            "peak",
            Some(co2),
            Some(21.0),
            Some(45.0),
            None,
        )
        .await
        .expect("sample");
    }
    let out = ctx::alerts_view(
        &mut conn,
        24,
        Some(naive(date(2026, 10, 5), 12, 0)),
        Some("bedroom"),
    )
    .await
    .expect("alerts");
    assert_eq!(
        out["alerts"],
        json!([{
            "key": "env_co2_bad", "severity": "warn", "message": "m",
            "started_at": "2026-10-05T03:10:00", "ended_at": "2026-10-05T03:40:00",
            "ongoing": false, "minutes": 30,
            "peak": {"metric": "co2_ppm", "value": 1620, "at": "2026-10-05T03:20:00"},
        }])
    );
    assert_eq!(out["hours"], json!(24));
}

#[tokio::test]
async fn an_ongoing_alert_peaks_up_to_now() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_alert(
        &mut conn,
        "env_co2_bad",
        naive(date(2026, 10, 5), 11, 0),
        None,
        "warn",
        "environment",
    )
    .await;
    add_sample_row(
        &mut conn,
        local(date(2026, 10, 5), 11, 30),
        1,
        "bedroom",
        "peak",
        Some(1500),
        Some(21.0),
        Some(45.0),
        None,
    )
    .await
    .expect("sample 1");
    add_sample_row(
        &mut conn,
        local(date(2026, 10, 5), 11, 50),
        2,
        "bedroom",
        "peak",
        Some(1700),
        Some(21.0),
        Some(45.0),
        None,
    )
    .await
    .expect("sample 2");
    let out = ctx::alerts_view(
        &mut conn,
        24,
        Some(naive(date(2026, 10, 5), 12, 0)),
        Some("bedroom"),
    )
    .await
    .expect("alerts");
    let row = &out["alerts"][0];
    assert_eq!(row["ongoing"], json!(true));
    assert!(row.get("ended_at").is_none());
    assert_eq!(row["minutes"], json!(60));
    assert_eq!(row["peak"]["value"], json!(1700));
}

#[tokio::test]
async fn each_rule_peaks_in_its_own_direction() {
    let cases: Vec<(&str, &str, Vec<f64>, f64)> = vec![
        (
            "env_temp_high",
            "temperature_c",
            vec![27.5, 29.1, 28.0],
            29.1,
        ),
        (
            "env_temp_low",
            "temperature_c",
            vec![16.0, 14.2, 15.0],
            14.2,
        ),
        ("env_rh_high", "humidity_pct", vec![71.0, 78.5, 74.0], 78.5),
        ("env_rh_low", "humidity_pct", vec![28.0, 22.5, 25.0], 22.5),
    ];
    for (key, column, values, expected) in cases {
        let db = migrated_db().await;
        let mut conn = db.acquire().await.expect("conn");
        add_alert(
            &mut conn,
            key,
            naive(date(2026, 10, 5), 9, 0),
            Some(naive(date(2026, 10, 5), 10, 0)),
            "warn",
            "environment",
        )
        .await;
        for (i, value) in values.iter().enumerate() {
            let (temp, rh) = if column == "temperature_c" {
                (Some(*value), Some(45.0))
            } else {
                (Some(21.0), Some(*value))
            };
            add_sample_row(
                &mut conn,
                local(date(2026, 10, 5), 9, 10 * (i as i8 + 1)),
                i as i64 + 1,
                "bedroom",
                "peak",
                Some(700),
                temp,
                rh,
                None,
            )
            .await
            .expect("sample");
        }
        let out = ctx::alerts_view(
            &mut conn,
            24,
            Some(naive(date(2026, 10, 5), 12, 0)),
            Some("bedroom"),
        )
        .await
        .expect("alerts");
        let row = &out["alerts"][0];
        assert_eq!(row["peak"]["value"], json!(expected), "{key}");
        assert_eq!(row["peak"]["metric"], json!(column), "{key}");
    }
}

#[tokio::test]
async fn a_silent_station_has_a_length_and_no_peak() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_alert(
        &mut conn,
        "env_station_silent",
        naive(date(2026, 10, 5), 8, 0),
        Some(naive(date(2026, 10, 5), 8, 47)),
        "warn",
        "environment",
    )
    .await;
    let out = ctx::alerts_view(
        &mut conn,
        24,
        Some(naive(date(2026, 10, 5), 12, 0)),
        Some("bedroom"),
    )
    .await
    .expect("alerts");
    let row = &out["alerts"][0];
    assert_eq!(row["minutes"], json!(47));
    assert!(row.get("peak").is_none());
}

#[tokio::test]
async fn only_environment_alerts_inside_the_window_are_listed_newest_first() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_alert(
        &mut conn,
        "env_co2_bad",
        naive(date(2026, 10, 3), 3, 0),
        Some(naive(date(2026, 10, 3), 3, 30)),
        "warn",
        "environment",
    )
    .await;
    add_alert(
        &mut conn,
        "env_co2_warn",
        naive(date(2026, 10, 5), 6, 0),
        Some(naive(date(2026, 10, 5), 6, 20)),
        "info",
        "environment",
    )
    .await;
    add_alert(
        &mut conn,
        "env_temp_high",
        naive(date(2026, 10, 5), 10, 0),
        Some(naive(date(2026, 10, 5), 10, 30)),
        "warn",
        "environment",
    )
    .await;
    add_alert(
        &mut conn,
        "garmin_sync_stale",
        naive(date(2026, 10, 5), 9, 0),
        Some(naive(date(2026, 10, 5), 9, 30)),
        "warn",
        "garmin",
    )
    .await;
    add_alert(
        &mut conn,
        "env_rh_low",
        naive(date(2026, 10, 1), 9, 0),
        None,
        "warn",
        "environment",
    )
    .await;
    let out = ctx::alerts_view(
        &mut conn,
        24,
        Some(naive(date(2026, 10, 5), 12, 0)),
        Some("bedroom"),
    )
    .await
    .expect("alerts");
    let keys: Vec<&str> = out["alerts"]
        .as_array()
        .expect("alerts")
        .iter()
        .filter_map(|a| a["key"].as_str())
        .collect();
    assert_eq!(keys, vec!["env_temp_high", "env_co2_warn", "env_rh_low"]);
    assert_eq!(out["active"], json!(1));
}

#[tokio::test]
async fn the_alert_window_is_clamped_to_a_week() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    add_alert(
        &mut conn,
        "env_co2_bad",
        naive(date(2026, 9, 20), 3, 0),
        Some(naive(date(2026, 9, 20), 3, 30)),
        "warn",
        "environment",
    )
    .await;
    let out = ctx::alerts_view(
        &mut conn,
        100_000,
        Some(naive(date(2026, 10, 5), 12, 0)),
        Some("bedroom"),
    )
    .await
    .expect("alerts");
    assert_eq!(out["hours"], json!(168));
    let out = ctx::alerts_view(
        &mut conn,
        0,
        Some(naive(date(2026, 10, 5), 12, 0)),
        Some("bedroom"),
    )
    .await
    .expect("alerts");
    assert_eq!(out["hours"], json!(1));
}

#[tokio::test]
async fn alerts_view_reconciles_utc_created_at_with_local_resolved_at() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");

    // 1. Live `alerts_service` lifecycle: both `created_at` and `resolved_at`
    // are written in naive UTC. Duration must be ~0m and both rendered times
    // must share the same local timezone.
    vitals_core::alerts_service::raise_alert(
        &mut conn,
        "environment",
        "warn",
        "CO2 high",
        "env_co2_warn",
        "bedroom",
        false,
    )
    .await
    .expect("raise");
    vitals_core::alerts_service::resolve_by_key(&mut conn, "env_co2_warn", "bedroom")
        .await
        .expect("resolve");
    let live = ctx::alerts_view(&mut conn, 24, None, Some("bedroom"))
        .await
        .expect("live alerts");
    let first = &live["alerts"][0];
    assert_eq!(first["ongoing"], json!(false));
    assert!(
        first["minutes"].as_i64().unwrap() <= 1,
        "expected ~0 minutes, got {first}"
    );
    assert_eq!(
        first["started_at"].as_str().map(|s| &s[..16]),
        first["ended_at"].as_str().map(|s| &s[..16]),
        "started_at and ended_at must be in the same local timezone: {first}"
    );

    // 2. Explicit episode: a higher sample from before `started_at` (inside the
    // old UTC-shifted window) must NOT leak into the episode's peak.
    let db2 = migrated_db().await;
    let mut conn2 = db2.acquire().await.expect("conn2");
    let started_local = naive(date(2026, 10, 5), 7, 22);
    let ended_local = naive(date(2026, 10, 5), 8, 24);
    add_alert(
        &mut conn2,
        "env_co2_warn",
        started_local,
        Some(ended_local),
        "warn",
        "environment",
    )
    .await;
    // Higher reading 1 hour before the alert started — must be excluded.
    add_sample_row(
        &mut conn2,
        local(date(2026, 10, 5), 6, 30),
        1,
        "bedroom",
        "peak",
        Some(1900),
        Some(21.0),
        Some(45.0),
        None,
    )
    .await
    .expect("pre-episode sample");
    // Real peak inside the episode.
    add_sample_row(
        &mut conn2,
        local(date(2026, 10, 5), 7, 25),
        2,
        "bedroom",
        "peak",
        Some(1210),
        Some(21.0),
        Some(45.0),
        None,
    )
    .await
    .expect("episode sample");

    let out = ctx::alerts_view(
        &mut conn2,
        24,
        Some(naive(date(2026, 10, 5), 12, 0)),
        Some("bedroom"),
    )
    .await
    .expect("alerts");
    assert_eq!(
        out["alerts"],
        json!([{
            "key": "env_co2_warn",
            "severity": "warn",
            "message": "m",
            "started_at": "2026-10-05T07:22:00",
            "ended_at": "2026-10-05T08:24:00",
            "ongoing": false,
            "minutes": 62,
            "peak": {"metric": "co2_ppm", "value": 1210, "at": "2026-10-05T07:25:00"},
        }])
    );
}

#[tokio::test]
async fn no_alerts_is_an_empty_list_not_an_error() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let out = ctx::alerts_view(
        &mut conn,
        24,
        Some(naive(date(2026, 10, 5), 12, 0)),
        Some("bedroom"),
    )
    .await
    .expect("alerts");
    assert_eq!(out["alerts"], json!([]));
    assert_eq!(out["active"], json!(0));
}

// ── brief night and sleep windows ────────────────────────────────────────────

const DAY_FALLBACK: (i16, i8, i8) = (2026, 9, 20);

fn day() -> Date {
    date(DAY_FALLBACK.0, DAY_FALLBACK.1, DAY_FALLBACK.2)
}

#[tokio::test]
async fn the_awake_evening_in_the_room_is_not_part_of_the_night() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    awake_then_asleep(&mut conn, day()).await;
    add_garmin_sleep(
        &mut conn,
        day(),
        Some(naive(day(), 2, 30)),
        Some(naive(day(), 10, 0)),
    )
    .await
    .expect("garmin");
    let night = ctx::brief_night(&mut conn, day())
        .await
        .expect("brief")
        .expect("night");
    assert_eq!(
        night["window"],
        json!({"start": "2026-09-20T02:30", "end": "2026-09-20T10:00", "basis": "sleep"})
    );
    assert_eq!(night["co2"]["max"], json!(700));
    assert_eq!(night["co2"]["median"], json!(700));
    assert_eq!(night["co2"]["minutes_above_warn"], json!(0.0));
    assert_eq!(night["samples"], json!(450));
}

#[tokio::test]
async fn without_garmin_sleep_times_the_clock_window_is_used() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    awake_then_asleep(&mut conn, day()).await;
    add_garmin_sleep(&mut conn, day(), None, None)
        .await
        .expect("garmin");
    let night = ctx::brief_night(&mut conn, day())
        .await
        .expect("brief")
        .expect("night");
    assert_eq!(
        night["window"],
        json!({"start": "2026-09-20T00:00", "end": "2026-09-20T12:00", "basis": "clock"})
    );
    assert_eq!(night["co2"]["max"], json!(1500));
    common::assert_close(
        night["co2"]["minutes_above_warn"].as_f64().unwrap(),
        90.0,
        2.0,
    );
}

#[tokio::test]
async fn an_implausible_sleep_span_is_not_trusted() {
    for (start, end) in [(2.5, 3.5), (2.5, 2.5), (10.0, 2.5), (2.0, 23.0)] {
        let db = migrated_db().await;
        let mut conn = db.acquire().await.expect("conn");
        awake_then_asleep(&mut conn, day()).await;
        let to_minutes = |h: f64| {
            let total = (h * 60.0) as i32;
            naive(day(), (total / 60) as i8, (total % 60) as i8)
        };
        add_garmin_sleep(
            &mut conn,
            day(),
            Some(to_minutes(start)),
            Some(to_minutes(end)),
        )
        .await
        .expect("garmin");
        let night = ctx::brief_night(&mut conn, day())
            .await
            .expect("brief")
            .expect("night");
        assert_eq!(
            night["window"]["basis"],
            json!("clock"),
            "start {start} end {end}"
        );
        assert_eq!(night["co2"]["max"], json!(1500));
    }
}

#[tokio::test]
async fn sleep_that_began_the_evening_before_is_read_across_midnight() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let previous = day() - 1.days();
    readings(&mut conn, previous, 22.0, 24.0, 1500, "d").await;
    readings(&mut conn, day(), 0.0, 12.0, 700, "e").await;
    add_garmin_sleep(
        &mut conn,
        day(),
        Some(naive(previous, 23, 30)),
        Some(naive(day(), 7, 30)),
    )
    .await
    .expect("garmin");
    let night = ctx::brief_night(&mut conn, day())
        .await
        .expect("brief")
        .expect("night");
    assert_eq!(
        night["window"]["start"],
        json!(format!("{}T23:30", previous.strftime("%Y-%m-%d")))
    );
    assert_eq!(night["window"]["basis"], json!("sleep"));
    assert_eq!(night["samples"], json!(480));
}

#[tokio::test]
async fn coverage_is_judged_against_the_sleep_window() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    readings(&mut conn, day(), 2.5, 10.0, 900, "f").await;
    add_garmin_sleep(
        &mut conn,
        day(),
        Some(naive(day(), 2, 30)),
        Some(naive(day(), 10, 0)),
    )
    .await
    .expect("garmin");
    let night = ctx::brief_night(&mut conn, day())
        .await
        .expect("brief")
        .expect("night");
    assert!(night["coverage_pct"].as_f64().unwrap() >= ctx::COVERAGE_ADEQUATE_PCT);
    assert_eq!(night["co2"]["median"], json!(900));
}

#[tokio::test]
async fn a_sleep_window_the_station_missed_is_still_no_line() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    readings(&mut conn, day(), 0.0, 3.0, 900, "g").await;
    add_garmin_sleep(
        &mut conn,
        day(),
        Some(naive(day(), 2, 30)),
        Some(naive(day(), 10, 0)),
    )
    .await
    .expect("garmin");
    assert!(ctx::brief_night(&mut conn, day())
        .await
        .expect("brief")
        .is_none());
}

#[tokio::test]
async fn the_baseline_reads_each_prior_night_over_its_own_sleep() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    for back in 1..=5 {
        let prior = day() - back.days();
        awake_then_asleep(&mut conn, prior).await;
        add_garmin_sleep(
            &mut conn,
            prior,
            Some(naive(prior, 2, 30)),
            Some(naive(prior, 10, 0)),
        )
        .await
        .expect("garmin");
    }
    readings(&mut conn, day(), 0.0, 12.0, 700, "h").await;
    add_garmin_sleep(
        &mut conn,
        day(),
        Some(naive(day(), 2, 30)),
        Some(naive(day(), 10, 0)),
    )
    .await
    .expect("garmin");
    let night = ctx::brief_night(&mut conn, day())
        .await
        .expect("brief")
        .expect("night");
    assert_eq!(night["baseline"]["nights"], json!(5));
    assert_eq!(night["baseline"]["minutes_above_warn"], json!(0.0));
    assert_eq!(night["baseline"]["co2_median"], json!(700));
}

#[tokio::test]
async fn a_night_with_no_garmin_row_at_all_falls_back_to_the_clock_window() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    awake_then_asleep(&mut conn, day()).await;
    let night = ctx::brief_night(&mut conn, day())
        .await
        .expect("brief")
        .expect("night");
    assert_eq!(night["window"]["basis"], json!("clock"));
    assert_eq!(night["co2"]["max"], json!(1500));
}

#[tokio::test]
async fn the_nights_list_reads_each_night_over_its_own_basis() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let slept = day() - 1.days();
    let unknown = day();
    awake_then_asleep(&mut conn, slept).await;
    awake_then_asleep(&mut conn, unknown).await;
    add_garmin_sleep(
        &mut conn,
        slept,
        Some(naive(slept, 2, 30)),
        Some(naive(slept, 10, 0)),
    )
    .await
    .expect("garmin slept");
    let (found, _) = ctx::nights(
        &mut conn,
        Some(slept),
        Some(unknown),
        Some(ctx::NIGHTS_LIMIT),
        Some("bedroom"),
    )
    .await
    .expect("nights");
    let by_date: std::collections::HashMap<_, _> = found.iter().map(|n| (n.date, n)).collect();
    assert_eq!(by_date[&slept].window.basis.as_deref(), Some("sleep"));
    assert_eq!(by_date[&unknown].window.basis.as_deref(), Some("clock"));
    assert_eq!(by_date[&slept].co2.max, Some(700.0));
    assert_eq!(by_date[&unknown].co2.max, Some(1500.0));
    let shaped: Vec<Value> = found.iter().map(|n| ctx::night_dict(n, None)).collect();
    assert_eq!(shaped[0]["window"]["basis"], json!("sleep"));
    assert_eq!(shaped[0]["window"]["start"], json!("2026-09-19T02:30"));
    assert_eq!(shaped[1]["window"]["basis"], json!("clock"));
}

#[tokio::test]
async fn night_window_label_counts_the_real_bases() {
    let prefs = EnvSettings::default();
    let mut slept = night(day());
    slept.window.basis = Some("sleep".to_string());
    let mut clock = night(day());
    clock.window.basis = Some("clock".to_string());
    assert_eq!(
        ctx::night_window_label(&[slept.clone(), clock.clone()], &prefs),
        "Garmin sleep window (bed to wake) on 1 of 2 nights, otherwise 00:00-12:00 local clock window"
    );
    assert_eq!(
        ctx::night_window_label(&[slept.clone()], &prefs),
        "Garmin sleep window (bed to wake), per night"
    );
    assert_eq!(
        ctx::night_window_label(&[clock.clone()], &prefs),
        "00:00-12:00 local clock window"
    );
    assert_eq!(
        ctx::night_window_label(&[], &prefs),
        "Garmin sleep window (bed to wake) where known, else 00:00-12:00 local clock window"
    );
}

#[tokio::test]
async fn nights_beside_sleep_use_the_sleep_window_and_name_it() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let slept = day() - 1.days();
    let unknown = day();
    awake_then_asleep(&mut conn, slept).await;
    awake_then_asleep(&mut conn, unknown).await;
    add_garmin_sleep(
        &mut conn,
        slept,
        Some(naive(slept, 2, 30)),
        Some(naive(slept, 10, 0)),
    )
    .await
    .expect("garmin");
    let out = ctx::nights_with_sleep(&mut conn, Some(slept), Some(unknown))
        .await
        .expect("nights");
    let columns: Vec<String> = out["columns"]
        .as_array()
        .expect("columns")
        .iter()
        .filter_map(|c| c.as_str().map(|s| s.to_string()))
        .collect();
    let rows: Vec<std::collections::HashMap<String, Value>> = out["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|row| {
            columns
                .iter()
                .cloned()
                .zip(row.as_array().expect("row").iter().cloned())
                .collect()
        })
        .collect();
    assert_eq!(rows[0]["window_basis"], json!("sleep"));
    assert_eq!(rows[0]["co2_max"], json!(700));
    assert_eq!(rows[0]["co2_min_above_warn"], json!(0));
    assert_eq!(rows[1]["window_basis"], json!("clock"));
    assert_eq!(rows[1]["co2_max"], json!(1500));
}

#[tokio::test]
async fn nights_sit_beside_that_nights_sleep() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    night_ending_noon(&mut conn, day(), 1200, 12).await;
    night_ending_noon(&mut conn, day() - 1.days(), 700, 12).await;
    vitals_core::db::Conn::execute(
        &mut conn,
        "INSERT INTO garmin_daily (date, domain, source, sleep_score, sleep_seconds, deep_sleep_seconds, hrv_avg, resting_hr, awake_count) \
         VALUES (?, 'garmin', 'garmin_api', 71, 25200, 3600, 48.0, 55, 3)",
        vitals_core::params![day()],
    )
    .await
    .expect("garmin");
    vitals_core::db::Conn::execute(
        &mut conn,
        "INSERT INTO garmin_daily (date, domain, source, sleep_score) VALUES (?, 'garmin', 'garmin_api', 85)",
        vitals_core::params![day() - 2.days()],
    )
    .await
    .expect("garmin no air");
    let out = ctx::nights_with_sleep(&mut conn, Some(day() - 2.days()), Some(day()))
        .await
        .expect("nights");
    let cols: Vec<&str> = out["columns"]
        .as_array()
        .expect("columns")
        .iter()
        .filter_map(|c| c.as_str())
        .collect();
    assert_eq!(cols[0], "date");
    assert!(cols.contains(&"co2_median") && cols.contains(&"sleep_score") && cols.contains(&"hrv"));
    let dates: Vec<&str> = out["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|r| r[0].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        dates,
        vec![
            (day() - 2.days()).strftime("%Y-%m-%d").to_string(),
            (day() - 1.days()).strftime("%Y-%m-%d").to_string(),
            day().strftime("%Y-%m-%d").to_string(),
        ]
    );
    let last: std::collections::HashMap<&str, &Value> = cols
        .iter()
        .copied()
        .zip(
            out["rows"].as_array().expect("rows")[2]
                .as_array()
                .expect("row")
                .iter(),
        )
        .collect();
    assert_eq!(last["co2_median"], &json!(1200));
    assert_eq!(last["sleep_score"], &json!(71));
    assert_eq!(last["sleep_min"], &json!(420));
    assert_eq!(last["deep_min"], &json!(60));
    assert_eq!(last["hrv"], &json!(48.0));
    assert_eq!(last["awake_count"], &json!(3));
}

#[tokio::test]
async fn a_long_window_is_cut_and_says_so() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let out = ctx::nights_with_sleep(&mut conn, Some(day() - 60.days()), Some(day()))
        .await
        .expect("nights");
    assert_eq!(out["truncated"], json!(true));
    assert!(out.get("hint").is_some());
    let start = Date::strptime(
        "%Y-%m-%d",
        out["window"]["start"].as_str().unwrap_or_default(),
    )
    .expect("start");
    let end = Date::strptime(
        "%Y-%m-%d",
        out["window"]["end"].as_str().unwrap_or_default(),
    )
    .expect("end");
    assert_eq!(
        (end - start).get_days() as i64 + 1,
        ctx::SLEEP_NIGHTS_MAX_DAYS
    );
}

// ── exports ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_exports_nights_say_their_basis() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    awake_then_asleep(&mut conn, day()).await;
    add_garmin_sleep(
        &mut conn,
        day(),
        Some(naive(day(), 2, 30)),
        Some(naive(day(), 10, 0)),
    )
    .await
    .expect("garmin");
    let out = ctx::export_blocks(&mut conn, Some(day()), Some(day()), &["environment_nights"])
        .await
        .expect("export");
    let night = &out["environment_nights"][0];
    assert_eq!(night["window"]["basis"], json!("sleep"));
    assert_eq!(night["co2"]["minutes_above_warn"], json!(0.0));
}

#[tokio::test]
async fn naming_the_nights_block_skips_the_hours_and_vice_versa() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let only_hours = ctx::export_blocks(&mut conn, None, None, &["environment_hours"])
        .await
        .expect("export");
    assert_eq!(
        only_hours
            .as_object()
            .map(|m| m.keys().cloned().collect::<Vec<_>>()),
        Some(vec!["environment_hours".to_string()])
    );
    let only_nights = ctx::export_blocks(&mut conn, None, None, &["environment_nights"])
        .await
        .expect("export");
    assert_eq!(
        only_nights
            .as_object()
            .map(|m| m.keys().cloned().collect::<Vec<_>>()),
        Some(vec!["environment_nights".to_string()])
    );
}
