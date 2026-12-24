//! Thresholds/alert switches and the pure stats helpers.

mod common;

use common::{at, migrated_db};
use jiff::{SignedDuration, Timestamp};
use serde_json::json;
use vitals_core::db::DbRowHelpers;
use vitals_environment::settings::{self as env_settings, EnvSettings, CO2_RANGE, TEMP_RANGE};
use vitals_environment::stats;

// ── Settings ─────────────────────────────────────────────────────────────────

#[test]
fn defaults_are_the_documented_numbers() {
    let d = env_settings::sanitize(&serde_json::Value::Null);
    assert_eq!((d.co2_ok_max, d.co2_warn, d.co2_bad), (800, 1000, 1400));
    assert_eq!((d.temp_day_min, d.temp_day_max), (18.0, 26.0));
    assert_eq!((d.temp_sleep_min, d.temp_sleep_max), (17.0, 20.0));
    assert_eq!(
        (d.rh_min, d.rh_max, d.rh_alert_low, d.rh_alert_high),
        (35.0, 60.0, 30.0, 70.0)
    );
    let (start, end) = d.night_times();
    assert_eq!((start.hour(), start.minute()), (0, 0));
    assert_eq!((end.hour(), end.minute()), (12, 0));
    assert!(d.alerts_enabled && d.alert_telegram);
}

#[test]
fn nonsense_degrades_to_defaults() {
    for junk in [
        serde_json::Value::Null,
        json!("nope"),
        json!(42),
        json!([]),
        json!({"co2_warn": "abc"}),
        json!({"co2_warn": null}),
    ] {
        assert_eq!(env_settings::sanitize(&junk).co2_warn, 1000, "junk: {junk}");
    }
}

#[test]
fn numbers_are_clamped_into_their_bounds() {
    let s = env_settings::sanitize(&json!({
        "co2_warn": 99999, "co2_ok_max": -5, "rh_min": -10, "temp_day_max": 500,
    }));
    assert_eq!(s.co2_ok_max, CO2_RANGE.0);
    // co2_warn is clamped to 5000 and stays ordered after co2_ok_max.
    assert_eq!(s.co2_warn, CO2_RANGE.1);
    assert_eq!(s.rh_min, 0.0);
    assert_eq!(s.temp_day_max, TEMP_RANGE.1);
}

#[test]
fn zones_stay_ordered_whatever_is_stored() {
    let s = env_settings::sanitize(&json!({"co2_ok_max": 1500, "co2_warn": 900, "co2_bad": 800}));
    assert!(s.co2_ok_max < s.co2_warn && s.co2_warn < s.co2_bad);
}

#[test]
fn a_band_never_collapses() {
    let s = env_settings::sanitize(&json!({
        "temp_day_min": 30, "temp_day_max": 20, "rh_min": 50, "rh_max": 50,
    }));
    assert!(s.temp_day_min < s.temp_day_max);
    assert!(s.rh_min < s.rh_max);
}

#[test]
fn bad_night_window_falls_back_and_an_empty_one_too() {
    assert_eq!(
        env_settings::sanitize(&json!({"night_window": {"start": "25:99", "end": "x"}}))
            .night_start,
        "00:00"
    );
    let s = env_settings::sanitize(&json!({"night_window": {"start": "06:00", "end": "06:00"}}));
    assert_eq!(
        (s.night_start.as_str(), s.night_end.as_str()),
        ("00:00", "12:00")
    );
    let s = env_settings::sanitize(&json!({"night_window": {"start": "22:30", "end": "07:00"}}));
    assert_eq!(
        (s.night_start.as_str(), s.night_end.as_str()),
        ("22:30", "07:00")
    );
}

#[test]
fn switches_only_accept_booleans() {
    assert!(env_settings::sanitize(&json!({"alerts_enabled": "false"})).alerts_enabled);
    assert!(!env_settings::sanitize(&json!({"alerts_enabled": false})).alerts_enabled);
}

#[test]
fn parse_hhmm_rejects_non_numeric_fraction() {
    assert!(env_settings::parse_hhmm("12:30.500").is_some());
    assert!(env_settings::parse_hhmm("12:30.junk").is_none());
    assert!(env_settings::parse_hhmm("12:30.").is_none());
}

#[test]
fn resolve_station_matches_station_id_truncation() {
    let prev = vitals_core::runtime_settings::env("VITALS_ENV_STATION_ID");
    vitals_core::runtime_settings::set_env("VITALS_ENV_STATION_ID", "very-long-station-identifier");
    assert_eq!(
        vitals_environment::config::resolve_station(None),
        vitals_environment::config::station_id()
    );
    assert_eq!(vitals_environment::config::station_id().chars().count(), 16);
    if let Some(old) = prev {
        vitals_core::runtime_settings::set_env("VITALS_ENV_STATION_ID", &old);
    } else {
        vitals_core::runtime_settings::discard("VITALS_ENV_STATION_ID");
    }
}

#[test]
fn thresholds_dict_has_the_chart_aliases() {
    let d = EnvSettings::default();
    let dict = d.thresholds_dict();
    assert_eq!(dict["co2_good_max"], json!(800));
    assert_eq!(dict["co2_ok_max"], json!(800));
    assert_eq!(dict["rh_alert_high"], json!(70.0));
    let full = d.to_dict();
    assert_eq!(
        full["night_window"],
        json!({"start": "00:00", "end": "12:00"})
    );
}

#[tokio::test]
async fn set_settings_merges_a_partial_patch() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    env_settings::set_settings(&mut conn, &json!({"co2_warn": 1100}))
        .await
        .expect("first patch");
    let saved = env_settings::set_settings(
        &mut conn,
        &json!({"night_window": {"start": "22:00"}, "alert_telegram": false, "unknown": 1}),
    )
    .await
    .expect("second patch");
    assert_eq!(saved.co2_warn, 1100); // the earlier patch survives
    assert_eq!(
        (saved.night_start.as_str(), saved.night_end.as_str()),
        ("22:00", "12:00")
    );
    assert!(!saved.alert_telegram);
    assert_eq!(env_settings::get_settings(&mut conn).await, saved);

    let row = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            vitals_core::params![env_settings::SETTINGS_KEY],
        )
        .await
        .expect("settings row")
        .expect("row exists");
    let value = row.opt_json("value").expect("json");
    assert_eq!(
        value["night_window"],
        json!({"start": "22:00", "end": "12:00"})
    );
    assert!(value.get("unknown").is_none());
}

#[tokio::test]
async fn get_settings_survives_a_corrupt_row() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    conn.execute(
        "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        vec![
            env_settings::SETTINGS_KEY.into(),
            vitals_core::db::SqlVal::Text("garbage".to_string()),
        ],
    )
    .await
    .expect("insert");
    assert_eq!(env_settings::get_settings(&mut conn).await.co2_bad, 1400);
}

// ── Stats ────────────────────────────────────────────────────────────────────

fn t0() -> Timestamp {
    at("2026-10-05T10:00:00")
}

fn ts(seconds: &[i64]) -> Vec<Timestamp> {
    seconds
        .iter()
        .map(|s| t0() + SignedDuration::from_secs(*s))
        .collect()
}

#[test]
fn percentile_interpolates_like_numpy() {
    let cases: Vec<(Vec<f64>, f64, Option<f64>)> = vec![
        (vec![], 50.0, None),
        (vec![7.0], 90.0, Some(7.0)),
        (vec![1.0, 2.0, 3.0, 4.0], 50.0, Some(2.5)),
        (vec![1.0, 2.0, 3.0, 4.0, 5.0], 50.0, Some(3.0)),
        ((1..=10).map(|v| v as f64).collect(), 90.0, Some(9.1)),
        (vec![5.0, 1.0, 3.0], 0.0, Some(1.0)),
        (vec![5.0, 1.0, 3.0], 100.0, Some(5.0)),
    ];
    for (values, q, expected) in cases {
        assert_eq!(stats::percentile(&values, q), expected, "{values:?} q={q}");
    }
}

#[test]
fn a_snapshot_stands_for_the_time_to_the_next_but_never_more_than_a_minute() {
    let ivs = stats::intervals(&ts(&[0, 10, 200]));
    let starts: Vec<i64> = ivs.iter().map(|(a, _)| (*a - t0()).as_secs()).collect();
    let spans: Vec<i64> = ivs.iter().map(|(a, b)| (*b - *a).as_secs()).collect();
    assert_eq!(starts, vec![0, 10, 200]);
    assert_eq!(spans, vec![10, 60, 10]); // gap capped; the last = one interval
}

#[test]
fn covered_seconds_clips_to_the_window() {
    let timestamps = ts(&[0, 10, 20]);
    common::assert_close(
        stats::covered_seconds(&timestamps, t0(), t0() + SignedDuration::from_secs(30)),
        30.0,
        1e-9,
    );
    common::assert_close(
        stats::covered_seconds(
            &timestamps,
            t0() + SignedDuration::from_secs(15),
            t0() + SignedDuration::from_secs(100),
        ),
        15.0,
        1e-9,
    );
    assert_eq!(
        stats::covered_seconds(
            &timestamps,
            t0() + SignedDuration::from_hours(1),
            t0() + SignedDuration::from_hours(2)
        ),
        0.0
    );
}

#[test]
fn seconds_where_counts_only_flagged_snapshots() {
    let timestamps = ts(&[0, 10, 20, 30]);
    common::assert_close(
        stats::seconds_where(
            &timestamps,
            &[true, false, true, false],
            t0(),
            t0() + SignedDuration::from_hours(1),
        ),
        20.0,
        1e-9,
    );
}

#[test]
fn covered_by_hour_splits_an_interval_across_the_boundary() {
    let out = stats::covered_by_hour(&[
        t0() + SignedDuration::from_mins(59) + SignedDuration::from_secs(45),
        t0() + SignedDuration::from_hours(1) + SignedDuration::from_secs(30),
    ]);
    assert_eq!(out.get(&t0()).copied(), Some(15.0));
    assert_eq!(
        out.get(&(t0() + SignedDuration::from_hours(1))).copied(),
        Some(40.0)
    );
}

#[test]
fn slope_is_per_hour() {
    let points: Vec<_> = (0..10)
        .map(|i| (t0() + SignedDuration::from_secs(10 * i), 600.0 + i as f64))
        .collect();
    common::assert_close(stats::slope_per_hour(&points).expect("slope"), 360.0, 1e-6);
    assert_eq!(stats::slope_per_hour(&[(t0(), 1.0)]), None);
    assert_eq!(stats::slope_per_hour(&[(t0(), 1.0), (t0(), 2.0)]), None);
}
