mod common;

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use serde_json::json;
use std::collections::BTreeSet;
use vitals_core::alerts_service;
use vitals_core::db::DbRowHelpers;
use vitals_core::i18n;
use vitals_core::raw_payload_service;
use vitals_core::timeutils::{now_local, to_local_naive};
use vitals_garmin::garmin_service::*;
use vitals_garmin::models::*;
use vitals_garmin::weight_bridge::install_garmin_weight_hooks;
use vitals_runtime::RedisHandle;
use vitals_weight::weight_service;

use common::*;

// ── Pure normalization ───────────────────────────────────────────────────────
#[test]
fn normalize_daily_extracts_metrics() {
    let raw = raw_day();
    let f = normalize_daily(&raw);
    assert_eq!(f.steps, Some(8000));
    assert_eq!(f.sleep_seconds, Some(27000));
    assert_eq!(f.sleep_score, Some(78));
    assert_eq!(f.hrv_avg, Some(45.0));
    assert_eq!(f.hrv_status.as_deref(), Some("BALANCED"));
    assert_eq!(f.resting_hr, Some(52));
    assert_eq!(f.body_battery_high, Some(85));
    assert_eq!(f.body_battery_low, Some(25));
    assert_eq!(f.training_readiness, Some(72));
    assert_eq!(f.vo2max, Some(48.0));
    assert_eq!(f.active_calories, Some(600));
    assert_eq!(f.avg_respiration, Some(14.5));
}

#[test]
fn normalize_daily_extracts_sleep_detail() {
    let f = normalize_daily(&raw_day());
    assert_eq!(
        f.sleep_start,
        to_local_naive(Some(Timestamp::from_millisecond(utc_ms(9, 23, 0)).unwrap()))
    );
    assert_eq!(
        f.sleep_end,
        to_local_naive(Some(
            Timestamp::from_millisecond(utc_ms(10, 6, 30)).unwrap()
        ))
    );
    assert_eq!(f.awake_count, Some(2));
    assert_eq!(f.restless_moments, Some(8));
    assert_eq!(f.avg_sleep_stress, Some(18));
    assert_eq!(f.avg_sleep_hr, Some(54));
    assert_eq!(f.spo2_lowest, Some(91));
    assert_eq!(f.respiration_lowest, Some(12.5));
    assert_eq!(f.respiration_highest, Some(16.0));
    assert_eq!(f.body_battery_change, Some(55));
    assert_eq!(f.breathing_disruption.as_deref(), Some("NONE"));
    assert_eq!(f.sleep_need_actual, Some(480));
}

#[test]
fn normalize_daily_extracts_training_status_without_level_suffix() {
    let f = normalize_daily(&raw_day());
    assert_eq!(f.training_status.as_deref(), Some("PRODUCTIVE"));
    assert_eq!(f.acute_load, Some(450.5));
    assert_eq!(f.load_ratio, Some(105.0));
}

#[test]
fn normalize_daily_sparse_is_all_none() {
    let f = normalize_daily(&json!({"summary": {}}));
    assert!(f.steps.is_none());
    assert!(f.sleep_score.is_none());
    assert!(f.vo2max.is_none());
    assert!(f.sleep_start.is_none());
    assert!(f.spo2_lowest.is_none());
    assert!(f.body_battery_change.is_none());
    assert!(f.breathing_disruption.is_none());
    assert!(f.training_status.is_none());
    assert!(f.acute_load.is_none());
    assert!(f.load_ratio.is_none());
    assert!(f.sleep_stages.is_none());
    assert!(f.breathing_events.is_none());
}

#[test]
fn strip_level_suffix_variants() {
    assert_eq!(
        strip_level_suffix(Some("PRODUCTIVE_1")).as_deref(),
        Some("PRODUCTIVE")
    );
    assert_eq!(
        strip_level_suffix(Some("NO_STATUS_0")).as_deref(),
        Some("NO_STATUS")
    );
    assert_eq!(
        strip_level_suffix(Some("PEAKING")).as_deref(),
        Some("PEAKING")
    );
    assert_eq!(strip_level_suffix(None), None);
}

#[test]
fn normalize_hr_zones_from_detail_keeps_boundaries() {
    let zones =
        normalize_hr_zones(&json!({"_details": {"hr_zones": hr_zones_detail()}})).expect("zones");
    assert_eq!(zones.len(), 5);
    assert_eq!(
        zones[0],
        json!({"zone": 1, "secs": 1382.487, "low_hr": 101})
    );
    assert_eq!(zones[2], json!({"zone": 3, "secs": 433.0, "low_hr": 141}));
}

#[test]
fn normalize_hr_zones_falls_back_to_summary_fields() {
    let zones = normalize_hr_zones(&json!({
        "hrTimeInZone_1": 120.0,
        "hrTimeInZone_2": 300.0,
        "hrTimeInZone_3": 60.0
    }))
    .expect("zones");
    assert_eq!(
        zones,
        vec![
            json!({"zone": 1, "secs": 120.0, "low_hr": null}),
            json!({"zone": 2, "secs": 300.0, "low_hr": null}),
            json!({"zone": 3, "secs": 60.0, "low_hr": null}),
        ]
    );
    assert!(normalize_hr_zones(&json!({})).is_none());
}

#[test]
fn normalize_splits_from_lap_dtos() {
    let splits =
        normalize_splits(&json!({"_details": {"splits": splits_detail()}})).expect("splits");
    assert_eq!(splits.len(), 2);
    assert_eq!(
        splits[0],
        json!({"index": 1, "distance_m": 1000.0, "duration_s": 300.0,
               "avg_hr": 150, "max_hr": 165, "avg_speed_mps": 3.33})
    );
    assert!(normalize_splits(&json!({})).is_none());
    assert!(normalize_splits(&json!({"_details": {"splits": {"lapDTOs": []}}})).is_none());
}

#[test]
fn intraday_stress_drops_sentinel_readings() {
    let series = intraday_series(&raw_day());
    let stress = series.get(SERIES_STRESS).unwrap();
    assert_eq!(stress.len(), 2);
    assert_eq!(
        stress[0],
        (
            to_local_naive(Some(Timestamp::from_millisecond(utc_ms(10, 0, 6)).unwrap())).unwrap(),
            43.0
        )
    );
    assert_eq!(stress[1].1, 37.0);
}

#[test]
fn intraday_body_battery_reads_level_column_not_second() {
    let series = intraday_series(&raw_day());
    let bb = series.get(SERIES_BODY_BATTERY).unwrap();
    assert_eq!(bb.len(), 4);
    let values: Vec<f64> = bb.iter().map(|(_, v)| *v).collect();
    assert_eq!(values, vec![25.0, 27.0, 30.0, 34.0]);
}

#[test]
fn intraday_body_battery_falls_back_to_range_payload_shape() {
    let raw = json!({
        "stress": {"stressValuesArray": []},
        "body_battery": raw_day()["body_battery"].clone()
    });
    let bb = intraday_series(&raw)
        .get(SERIES_BODY_BATTERY)
        .cloned()
        .unwrap();
    assert_eq!(
        bb.iter().map(|(_, v)| *v).collect::<Vec<_>>(),
        vec![25.0, 82.0]
    );
}

#[test]
fn intraday_reads_value_position_without_descriptors() {
    let raw =
        json!({"stress": {"bodyBatteryValuesArray": [[utc_ms(10, 1, 0), "MEASURED", 40, 3]]}});
    let bb = intraday_series(&raw)
        .get(SERIES_BODY_BATTERY)
        .cloned()
        .unwrap();
    assert_eq!(bb.iter().map(|(_, v)| *v).collect::<Vec<_>>(), vec![40.0]);
}

#[test]
fn intraday_heart_rate_drops_unmeasured_minutes() {
    let hr = intraday_series(&raw_day())
        .get(SERIES_HEART_RATE)
        .cloned()
        .unwrap();
    assert_eq!(
        hr.iter().map(|(_, v)| *v).collect::<Vec<_>>(),
        vec![58.0, 61.0]
    );
}

#[test]
fn intraday_series_absent_is_empty() {
    let series = intraday_series(&json!({"summary": {}}));
    assert!(series.get(SERIES_STRESS).unwrap().is_empty());
    assert!(series.get(SERIES_BODY_BATTERY).unwrap().is_empty());
    assert!(series.get(SERIES_HEART_RATE).unwrap().is_empty());
}

#[test]
fn sleep_series_parse_epoch_ms_arrays() {
    let series = intraday_series(&raw_day());
    assert_eq!(
        series
            .get(SERIES_SLEEP_HR)
            .unwrap()
            .iter()
            .map(|(_, v)| *v)
            .collect::<Vec<_>>(),
        vec![69.0, 58.0, 54.0]
    );
    assert_eq!(
        series
            .get(SERIES_SLEEP_STRESS)
            .unwrap()
            .iter()
            .map(|(_, v)| *v)
            .collect::<Vec<_>>(),
        vec![12.0, 20.0]
    );
    assert_eq!(
        series
            .get(SERIES_SLEEP_BB)
            .unwrap()
            .iter()
            .map(|(_, v)| *v)
            .collect::<Vec<_>>(),
        vec![35.0, 100.0]
    );
    assert_eq!(
        series
            .get(SERIES_SLEEP_HRV)
            .unwrap()
            .iter()
            .map(|(_, v)| *v)
            .collect::<Vec<_>>(),
        vec![47.0, 52.0]
    );
}

#[test]
fn sleep_respiration_drops_sentinels_and_spo2_movement_parse_iso_gmt() {
    let series = intraday_series(&raw_day());
    let respiration = series.get(SERIES_SLEEP_RESPIRATION).unwrap();
    assert_eq!(
        respiration.iter().map(|(_, v)| *v).collect::<Vec<_>>(),
        vec![19.0, 13.0]
    );
    let spo2 = series.get(SERIES_SLEEP_SPO2).unwrap();
    assert_eq!(
        spo2.iter().map(|(_, v)| *v).collect::<Vec<_>>(),
        vec![96.0, 91.0]
    );
    let movement = series.get(SERIES_SLEEP_MOVEMENT).unwrap();
    assert_eq!(
        movement.iter().map(|(_, v)| *v).collect::<Vec<_>>(),
        vec![6.14, 0.0]
    );
    assert_eq!(
        spo2[0].0,
        to_local_naive(Some(
            DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-06-09T23:20:00")
                .unwrap()
                .to_zoned_datetime(TimeZone::UTC)
                .unwrap()
                .timestamp()
        ))
        .unwrap()
    );
    for series_type in SLEEP_SERIES_TYPES {
        assert!(series.contains_key(*series_type));
    }
}

#[test]
fn normalize_sleep_stages_builds_hypnogram_and_breathing_events_keep_zero() {
    let f = normalize_daily(&raw_day());
    let stages = f.sleep_stages.unwrap();
    let names: Vec<&str> = stages
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["stage"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["light", "deep", "rem", "awake"]);
    assert!(stages[0]["start"]
        .as_str()
        .unwrap()
        .starts_with("2026-06-10T02:00:00"));
    assert_eq!(stages[0]["end"], stages[1]["start"]);

    let events = f.breathing_events.unwrap();
    let values: Vec<i64> = events
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["value"].as_i64().unwrap())
        .collect();
    assert_eq!(values, vec![0, 1]);
}

#[test]
fn parse_sleep_boundary_prefers_gmt_and_local_is_not_double_shifted() {
    let dto = json!({
        "sleepStartTimestampGMT": utc_ms(9, 23, 0),
        "sleepStartTimestampLocal": 0
    });
    assert_eq!(
        parse_sleep_boundary(&dto, "sleepStart"),
        to_local_naive(Some(Timestamp::from_millisecond(utc_ms(9, 23, 0)).unwrap()))
    );
    let local_ms = utc_ms(9, 23, 0);
    let local = parse_sleep_boundary(&json!({"sleepStartTimestampLocal": local_ms}), "sleepStart");
    assert_eq!(local, Some(Date::constant(2026, 6, 9).at(23, 0, 0, 0)));
    assert!(parse_sleep_boundary(&json!({}), "sleepStart").is_none());
}

#[test]
fn merge_daily_bundle_keeps_stored_on_failure_or_none() {
    let stored = raw_day();
    let fresh = json!({"summary": {"totalSteps": 9100}, "sleep": null, "_failed": ["sleep"]});
    let merged = merge_daily_bundle(Some(&stored), &fresh);
    assert_eq!(merged["summary"]["totalSteps"], 9100);
    assert_eq!(merged["sleep"], stored["sleep"]);
    assert!(merged.get("_failed").is_none());
}

#[test]
fn norms_are_mean_plus_minus_one_population_deviation_before_today() {
    let today = Date::constant(2026, 9, 30);
    let mut rows = Vec::new();
    for i in 1..=20i64 {
        let mut d = GarminDaily::new(today.checked_sub(i.days()).unwrap());
        d.hrv_avg = Some(if i % 2 == 0 { 60.0 } else { 50.0 });
        rows.push(d);
    }
    let mut today_row = GarminDaily::new(today);
    today_row.hrv_avg = Some(5.0);
    rows.push(today_row);
    let norms = norms_from(&rows, today, NORM_WINDOW_DAYS, NORM_MIN_DAYS);
    assert_eq!(
        norms.get("hrv"),
        Some(&Norm {
            mean: 55.0,
            sd: 5.0,
            lo: 50.0,
            hi: 60.0,
            better: 1,
            days: 20
        })
    );
    assert!(!norms.contains_key("rhr"));

    let few: Vec<GarminDaily> = (1..14i64)
        .map(|i| {
            let mut d = GarminDaily::new(today.checked_sub(i.days()).unwrap());
            d.hrv_avg = Some(50.0);
            d
        })
        .collect();
    assert!(norms_from(&few, today, NORM_WINDOW_DAYS, NORM_MIN_DAYS).is_empty());
    let old: Vec<GarminDaily> = (61..100i64)
        .map(|i| {
            let mut d = GarminDaily::new(today.checked_sub(i.days()).unwrap());
            d.hrv_avg = Some(50.0);
            d
        })
        .collect();
    assert!(norms_from(&old, today, NORM_WINDOW_DAYS, NORM_MIN_DAYS).is_empty());
}

#[test]
fn recovery_advice_flags_low_values_and_breathing() {
    i18n::set_current_lang("ru");
    let mut low = GarminDaily::new(day());
    low.sleep_seconds = Some(6 * 3600);
    low.sleep_score = Some(50);
    low.body_battery_high = Some(30);
    let advice = recovery_advice(Some(&low), None).expect("advice");
    assert!(advice.contains("низкий сон"));
    assert!(advice.contains("Body Battery"));

    // One deep reading is not a bad night; a long dip is.
    let mut spo2 = GarminDaily::new(day());
    spo2.spo2_lowest = Some(80);
    assert!(recovery_advice(Some(&spo2), None).is_none());
    assert!(recovery_advice(Some(&spo2), Some(4.0)).is_none());
    let advice = recovery_advice(Some(&spo2), Some(27.0)).expect("advice");
    assert!(
        advice.contains("SpO2") && advice.contains("27 мин"),
        "{advice}"
    );
    let mut breathing = GarminDaily::new(day());
    breathing.breathing_disruption = Some("MILD".to_string());
    assert!(recovery_advice(Some(&breathing), None)
        .unwrap()
        .contains("дыхания"));

    let mut fine = GarminDaily::new(day());
    fine.sleep_seconds = Some(7 * 3600);
    fine.sleep_score = Some(85);
    fine.body_battery_high = Some(90);
    fine.spo2_lowest = Some(95);
    fine.breathing_disruption = Some("NONE".to_string());
    assert!(recovery_advice(Some(&fine), None).is_none());
    assert!(recovery_advice(None, None).is_none());
}

#[test]
fn recovery_advice_ignores_body_battery_before_sleep() {
    i18n::set_current_lang("ru");
    let mut no_sleep = GarminDaily::new(day());
    no_sleep.body_battery_high = Some(30);
    assert!(recovery_advice(Some(&no_sleep), None).is_none());

    let mut zero_sleep = GarminDaily::new(day());
    zero_sleep.sleep_seconds = Some(0);
    zero_sleep.body_battery_high = Some(30);
    assert!(recovery_advice(Some(&zero_sleep), None).is_none());

    let mut with_sleep = GarminDaily::new(day());
    with_sleep.sleep_seconds = Some(5 * 3600);
    with_sleep.body_battery_high = Some(30);
    let advice = recovery_advice(Some(&with_sleep), None).expect("advice");
    assert!(advice.contains("Body Battery"));
}

// ── DB ingestion ─────────────────────────────────────────────────────────────
#[tokio::test]
async fn sync_creates_daily_row_and_raw_payload() {
    let (_db, mut conn) = test_db().await;
    let client = FakeGarmin::new();
    let summary = sync(&mut conn, &client, 1, Some(day())).await.unwrap();
    assert_eq!(summary.days, 1);
    assert!(summary.error.is_none());
    let row = get_daily(&mut conn, day()).await.unwrap().unwrap();
    assert_eq!(row.steps, Some(8000));
    assert_eq!(row.sleep_score, Some(78));
    assert_eq!(row.source, "garmin_api");
    let raw = raw_payload_service::find_raw_payload(
        &mut conn,
        DOMAIN,
        SOURCE_GARMIN_API,
        "daily:2026-06-10",
    )
    .await
    .unwrap()
    .unwrap();
    assert!(raw.opt_datetime("processed_at").is_some());
    assert_eq!(row.raw_payload_id, raw.opt_int("id"));
}

#[tokio::test]
async fn sync_is_idempotent_per_date() {
    let (_db, mut conn) = test_db().await;
    let client = FakeGarmin::new();
    sync(&mut conn, &client, 1, Some(day())).await.unwrap();
    sync(&mut conn, &client, 1, Some(day())).await.unwrap();
    let count = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM garmin_daily", vec![])
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(count, 1);
    let raws = conn
        .query_scalar_i64(
            "SELECT COUNT(*) AS v FROM raw_payloads WHERE external_id = ?",
            vec!["daily:2026-06-10".into()],
        )
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(raws, 1);
}

#[tokio::test]
async fn sync_persists_sleep_detail_and_training_columns() {
    let (_db, mut conn) = test_db().await;
    sync(&mut conn, &FakeGarmin::new(), 1, Some(day()))
        .await
        .unwrap();
    let row = get_daily(&mut conn, day()).await.unwrap().unwrap();
    assert_eq!(row.awake_count, Some(2));
    assert_eq!(row.restless_moments, Some(8));
    assert_eq!(row.avg_sleep_stress, Some(18));
    assert_eq!(row.avg_sleep_hr, Some(54));
    assert_eq!(row.spo2_lowest, Some(91));
    assert_eq!(row.respiration_lowest, Some(12.5));
    assert_eq!(row.body_battery_change, Some(55));
    assert_eq!(row.breathing_disruption.as_deref(), Some("NONE"));
    assert_eq!(row.sleep_need_actual, Some(480));
    assert_eq!(row.training_status.as_deref(), Some("PRODUCTIVE"));
    assert_eq!(row.acute_load, Some(450.5));
    assert_eq!(row.load_ratio, Some(105.0));
}

#[tokio::test]
async fn sync_persists_intraday_and_sleep_series_without_duplicates() {
    let (_db, mut conn) = test_db().await;
    let client = FakeGarmin::new();
    sync(&mut conn, &client, 1, Some(day())).await.unwrap();
    let stress = list_intraday(
        &mut conn,
        Some(day()),
        Some(day()),
        Some(&[SERIES_STRESS]),
        None,
    )
    .await
    .unwrap();
    assert_eq!(stress.len(), 2);
    assert_eq!(stress[0].value, 43.0);
    assert_eq!(stress[0].date, day());
    assert_eq!(stress[0].domain, "garmin");
    assert_eq!(stress[0].source, "garmin_api");
    assert!(stress[0].raw_payload_id.is_some());

    let sleep_hr = list_intraday(
        &mut conn,
        Some(day()),
        Some(day()),
        Some(&[SERIES_SLEEP_HR]),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        sleep_hr.iter().map(|r| r.value).collect::<Vec<_>>(),
        vec![69.0, 58.0, 54.0]
    );
    let movement = list_intraday(
        &mut conn,
        Some(day()),
        Some(day()),
        Some(&[SERIES_SLEEP_MOVEMENT]),
        None,
    )
    .await
    .unwrap();
    assert_eq!(movement[0].ts.date(), Date::constant(2026, 6, 9));
    assert!(movement.iter().all(|r| r.date == day()));

    sync(&mut conn, &client, 1, Some(day())).await.unwrap();
    let count = conn
        .query_scalar_i64(
            "SELECT COUNT(*) AS v FROM garmin_intraday WHERE series_type = ?",
            vec![SERIES_STRESS.into()],
        )
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(count, 2);
}

#[tokio::test]
async fn empty_intraday_series_does_not_delete_existing_samples() {
    let (_db, mut conn) = test_db().await;
    sync(&mut conn, &FakeGarmin::new(), 1, Some(day()))
        .await
        .unwrap();
    let mut empty = raw_day();
    empty["stress"] = json!({"stressValuesArray": []});
    empty["body_battery"] = serde_json::Value::Null;
    empty["heart_rate"] = json!({"heartRateValues": []});
    empty["sleep"] = json!({});
    ingest_daily(&mut conn, day(), empty).await.unwrap();
    let count = conn
        .query_scalar_i64(
            "SELECT COUNT(*) AS v FROM garmin_intraday WHERE series_type IN (?, ?)",
            vec![SERIES_STRESS.into(), SERIES_BODY_BATTERY.into()],
        )
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(count, 6);
}

#[tokio::test]
async fn failed_sub_metric_never_erases_a_stored_day_and_metric_alert_clears() {
    let (_db, mut conn) = test_db().await;
    sync(&mut conn, &FakeGarmin::new(), 1, Some(day()))
        .await
        .unwrap();

    let mut hiccup_day = raw_day();
    hiccup_day["sleep"] = serde_json::Value::Null;
    hiccup_day["hrv"] = serde_json::Value::Null;
    hiccup_day["_failed"] = json!(["sleep", "hrv"]);
    let mut hiccup = FakeGarmin::new();
    hiccup.daily.insert(day(), hiccup_day);
    sync(&mut conn, &hiccup, 1, Some(day())).await.unwrap();
    let row = get_daily(&mut conn, day()).await.unwrap().unwrap();
    assert_eq!(row.sleep_seconds, Some(27000));
    assert_eq!(row.hrv_avg, Some(45.0));
    let raw = raw_payload_service::find_raw_payload(
        &mut conn,
        DOMAIN,
        SOURCE_GARMIN_API,
        "daily:2026-06-10",
    )
    .await
    .unwrap()
    .unwrap();
    let payload = raw.json("payload").unwrap();
    assert_eq!(payload["sleep"], raw_day()["sleep"]);
    assert!(payload.get("_failed").is_none());

    // A fresh value still replaces the stored one.
    let mut fresher = FakeGarmin::new();
    let mut fresh_day = raw_day();
    fresh_day["summary"]["totalSteps"] = json!(9100);
    fresher.daily.insert(day(), fresh_day);
    sync(&mut conn, &fresher, 1, Some(day())).await.unwrap();
    assert_eq!(
        get_daily(&mut conn, day()).await.unwrap().unwrap().steps,
        Some(9100)
    );

    // Three consecutive failures raise one entity alert; a good sync clears it.
    let mut failing = FakeGarmin::new();
    let mut fail_day = raw_day();
    fail_day["sleep"] = serde_json::Value::Null;
    fail_day["_failed"] = json!(["sleep"]);
    failing.daily.insert(day(), fail_day);
    for _ in 0..(METRIC_FAILURE_STREAK - 1) {
        sync(&mut conn, &failing, 1, Some(day())).await.unwrap();
    }
    let active = alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap();
    assert!(active.is_empty());
    sync(&mut conn, &failing, 1, Some(day())).await.unwrap();
    let active = alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap();
    assert_eq!(
        active
            .iter()
            .filter_map(|a| a.opt_str("entity_ref"))
            .collect::<Vec<_>>(),
        vec!["sleep".to_string()]
    );
    sync(&mut conn, &FakeGarmin::new(), 1, Some(day()))
        .await
        .unwrap();
    assert!(alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn daily_bridges_weigh_in_and_manual_supersedes() {
    let (_db, mut conn) = test_db().await;
    install_garmin_weight_hooks();
    ingest_daily(&mut conn, day(), raw_day()).await.unwrap();
    let active = weight_service::get_active_weight(&mut conn, day())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.weight_kg, 85.0);
    assert_eq!(active.source, "garmin_api");

    weight_service::log_weight(&mut conn, day(), 84.0, "manual", None, None, false)
        .await
        .unwrap();
    let active = weight_service::get_active_weight(&mut conn, day())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.weight_kg, 84.0);
    assert_eq!(active.source, "manual");
    let rows = conn
        .query_all(
            "SELECT * FROM weight_logs WHERE date = ?",
            vec![day().into()],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
}

#[tokio::test]
async fn deleted_garmin_weight_is_not_reimported_but_a_new_value_is() {
    let (_db, mut conn) = test_db().await;
    install_garmin_weight_hooks();
    ingest_daily(&mut conn, day(), raw_day()).await.unwrap();
    let row = weight_service::get_active_weight(&mut conn, day())
        .await
        .unwrap()
        .unwrap();
    weight_service::delete_weight_log(&mut conn, row.id)
        .await
        .unwrap();
    ingest_daily(&mut conn, day(), raw_day()).await.unwrap();
    assert!(weight_service::get_active_weight(&mut conn, day())
        .await
        .unwrap()
        .is_none());

    let mut fresh = raw_day();
    fresh["body_composition"]["totalAverage"]["weight"] = json!(84600.0);
    ingest_daily(&mut conn, day(), fresh).await.unwrap();
    let active = weight_service::get_active_weight(&mut conn, day())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.weight_kg, 84.6);
}

#[tokio::test]
async fn edited_garmin_weight_survives_the_next_poll() {
    let (_db, mut conn) = test_db().await;
    install_garmin_weight_hooks();
    ingest_daily(&mut conn, day(), raw_day()).await.unwrap();
    let row = weight_service::get_active_weight(&mut conn, day())
        .await
        .unwrap()
        .unwrap();
    weight_service::update_weight_log(&mut conn, row.id, day(), 84.2, None, false)
        .await
        .unwrap();
    ingest_daily(&mut conn, day(), raw_day()).await.unwrap();
    let active = weight_service::get_active_weight(&mut conn, day())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.weight_kg, 84.2);
    assert_eq!(active.source, "manual");
}

#[tokio::test]
async fn activities_upsert_by_id_with_detail_columns_and_raw_bundle() {
    let (_db, mut conn) = test_db().await;
    let details = json!({"hr_zones": hr_zones_detail(), "splits": splits_detail()});
    let client = FakeGarmin::new()
        .with_activities(vec![activity_with_details()])
        .with_details(12345, details);
    let summary = sync(&mut conn, &client, 1, Some(day())).await.unwrap();
    assert_eq!(summary.activities, 1);
    let rows = list_activities(&mut conn, 30).await.unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.activity_type.as_deref(), Some("running"));
    assert_eq!(row.distance_m, Some(5000.0));
    assert_eq!(row.avg_hr, Some(140));
    assert_eq!(row.elevation_gain_m, Some(42.0));
    assert_eq!(row.avg_power, Some(210));
    assert_eq!(row.training_effect_aerobic, Some(3.4));
    let zones = row.hr_zone_seconds.as_ref().unwrap().as_array().unwrap();
    assert_eq!(zones.len(), 5);
    assert_eq!(
        zones[0],
        json!({"zone": 1, "secs": 1382.487, "low_hr": 101})
    );
    let splits = row.splits.as_ref().unwrap().as_array().unwrap();
    assert_eq!(splits.len(), 2);
    assert_eq!(splits[1]["avg_hr"], json!(155));
    let raw = raw_payload_service::find_raw_payload(
        &mut conn,
        DOMAIN,
        SOURCE_GARMIN_API,
        "activity:12345",
    )
    .await
    .unwrap()
    .unwrap();
    let payload = raw.json("payload").unwrap();
    assert_eq!(payload["_details"]["hr_zones"][0]["zoneNumber"], json!(1));

    sync(&mut conn, &client, 1, Some(day())).await.unwrap();
    let count = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM garmin_activities", vec![])
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(count, 1);
}

#[tokio::test]
async fn reparse_daily_and_activity_from_raw_preserve_fetched_at() {
    let (_db, mut conn) = test_db().await;
    let old = Date::constant(2026, 1, 1).at(3, 0, 0, 0);
    let daily_raw = raw_payload_service::upsert_raw_payload(
        &mut conn,
        DOMAIN,
        SOURCE_GARMIN_API,
        "daily:2026-06-10",
        raw_day(),
    )
    .await
    .unwrap();
    conn.execute(
        "UPDATE raw_payloads SET fetched_at = ? WHERE id = ?",
        vec![old.into(), daily_raw.opt_int("id").unwrap().into()],
    )
    .await
    .unwrap();
    let daily_raw = raw_payload_service::find_raw_payload(
        &mut conn,
        DOMAIN,
        SOURCE_GARMIN_API,
        "daily:2026-06-10",
    )
    .await
    .unwrap()
    .unwrap();
    let row = reparse_daily_from_raw(&mut conn, &daily_raw).await.unwrap();
    assert_eq!(row.date, day());
    assert_eq!(row.spo2_lowest, Some(91));
    assert_eq!(row.training_status.as_deref(), Some("PRODUCTIVE"));
    let refreshed = raw_payload_service::find_raw_payload(
        &mut conn,
        DOMAIN,
        SOURCE_GARMIN_API,
        "daily:2026-06-10",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(refreshed.opt_datetime("fetched_at"), Some(old));

    let mut activity = activity_fixture();
    activity["activityId"] = json!(99001);
    activity["elevationGain"] = json!(12.0);
    activity["avgPower"] = json!(200);
    activity["aerobicTrainingEffect"] = json!(2.8);
    activity["anaerobicTrainingEffect"] = json!(0.5);
    let raw = raw_payload_service::upsert_raw_payload(
        &mut conn,
        DOMAIN,
        SOURCE_GARMIN_API,
        "activity:99001",
        activity,
    )
    .await
    .unwrap();
    conn.execute(
        "UPDATE raw_payloads SET fetched_at = ? WHERE id = ?",
        vec![old.into(), raw.opt_int("id").unwrap().into()],
    )
    .await
    .unwrap();
    let raw = raw_payload_service::find_raw_payload(
        &mut conn,
        DOMAIN,
        SOURCE_GARMIN_API,
        "activity:99001",
    )
    .await
    .unwrap()
    .unwrap();
    reparse_activity_from_raw(&mut conn, &raw).await.unwrap();
    let rows = list_activities(&mut conn, 30).await.unwrap();
    let row = rows.iter().find(|r| r.external_id == "99001").unwrap();
    assert_eq!(row.elevation_gain_m, Some(12.0));
    assert_eq!(row.avg_power, Some(200));
    assert_eq!(row.training_effect_aerobic, Some(2.8));
    assert!(row.hr_zone_seconds.is_none());
    assert!(row.splits.is_none());
    let refreshed = raw_payload_service::find_raw_payload(
        &mut conn,
        DOMAIN,
        SOURCE_GARMIN_API,
        "activity:99001",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(refreshed.opt_datetime("fetched_at"), Some(old));
}

#[tokio::test]
async fn reparse_pending_recovers_daily_and_activity() {
    let (_db, mut conn) = test_db().await;
    raw_payload_service::upsert_raw_payload(
        &mut conn,
        DOMAIN,
        SOURCE_GARMIN_API,
        "daily:2026-06-10",
        json!({"summary": {"totalSteps": 4000}}),
    )
    .await
    .unwrap();
    raw_payload_service::upsert_raw_payload(
        &mut conn,
        DOMAIN,
        SOURCE_GARMIN_API,
        "activity:act1",
        json!({"activityId": "act1", "activityName": "Run"}),
    )
    .await
    .unwrap();
    let done = reparse_pending_default(&mut conn).await.unwrap();
    assert_eq!(done, 2);
    let daily = get_daily(&mut conn, day()).await.unwrap().unwrap();
    assert_eq!(daily.steps, Some(4000));
    let activity = conn
        .query_one(
            "SELECT * FROM garmin_activities WHERE external_id = ?",
            vec!["act1".into()],
        )
        .await
        .unwrap()
        .unwrap();
    assert!(activity.opt_int("raw_payload_id").is_some());
}

#[tokio::test]
async fn nights_listing_and_adjacent_navigation_skip_days_without_sleep() {
    let (_db, mut conn) = test_db().await;
    for (d, sleep, steps) in [
        (Date::constant(2026, 6, 7), Some(24000), None),
        (Date::constant(2026, 6, 8), None, Some(5000)),
        (Date::constant(2026, 6, 10), Some(27000), None),
        (Date::constant(2026, 6, 12), Some(25000), None),
    ] {
        let mut row = GarminDaily::new(d);
        row.sleep_seconds = sleep;
        row.steps = steps;
        insert_daily_for_test(&mut conn, &row).await;
    }
    let nights = list_nights(&mut conn, 60).await.unwrap();
    assert_eq!(
        nights.iter().map(|n| n.date).collect::<Vec<_>>(),
        vec![
            Date::constant(2026, 6, 12),
            Date::constant(2026, 6, 10),
            Date::constant(2026, 6, 7)
        ]
    );
    let limited = list_nights(&mut conn, 2).await.unwrap();
    assert_eq!(limited.len(), 2);
    let (prev, next) = adjacent_night_dates(&mut conn, day()).await.unwrap();
    assert_eq!(prev, Some(Date::constant(2026, 6, 7)));
    assert_eq!(next, Some(Date::constant(2026, 6, 12)));
    let (prev, next) = adjacent_night_dates(&mut conn, Date::constant(2020, 1, 1))
        .await
        .unwrap();
    assert!(prev.is_none());
    assert_eq!(next, Some(Date::constant(2026, 6, 7)));
}

#[tokio::test]
async fn latest_daily_skips_empty_placeholder_and_counts_real_metrics() {
    let (_db, mut conn) = test_db().await;
    ingest_daily(&mut conn, day(), json!({"summary": {}}))
        .await
        .unwrap();
    let placeholder = get_daily(&mut conn, day()).await.unwrap().unwrap();
    assert!(placeholder.id > 0);
    assert!(latest_daily(&mut conn, None).await.unwrap().is_none());
    assert_eq!(daily_count(&mut conn).await.unwrap(), 0);

    let prev_day = day().checked_sub(1.days()).unwrap();
    let mut prev = GarminDaily::new(prev_day);
    prev.steps = Some(5000);
    insert_daily_for_test(&mut conn, &prev).await;
    let latest = latest_daily(&mut conn, None).await.unwrap().unwrap();
    assert_eq!(latest.date, prev_day);
}

#[tokio::test]
async fn token_cache_alerts_raise_and_resolve() {
    let (_db, mut conn) = test_db().await;
    let mut client = FakeGarmin::new();
    client.token_warnings = vec!["could not write the session: boom".to_string()];
    let summary = sync(&mut conn, &client, 1, Some(day())).await.unwrap();
    assert!(summary.error.is_none());
    let alerts = alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap();
    let token = alerts
        .iter()
        .find(|a| a.opt_str("alert_key").as_deref() == Some(TOKEN_ALERT_KEY))
        .expect("token alert");
    assert_eq!(token.opt_str("severity").as_deref(), Some("warn"));

    sync(&mut conn, &FakeGarmin::new(), 1, Some(day()))
        .await
        .unwrap();
    let alerts = alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap();
    assert!(!alerts
        .iter()
        .any(|a| a.opt_str("alert_key").as_deref() == Some(TOKEN_ALERT_KEY)));
}

#[tokio::test]
async fn mfa_and_throttled_failures_set_auth_alert_with_distinct_codes() {
    let (_db, mut conn) = test_db().await;
    let mut client = FakeGarmin::new();
    client.raise = Some(GarminError::MfaRequired("mfa needed".to_string()));
    let summary = sync(&mut conn, &client, 1, Some(day())).await.unwrap();
    assert_eq!(summary.error.as_deref(), Some("mfa"));
    let alerts = alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap();
    assert!(alerts
        .iter()
        .any(|a| a.opt_str("alert_key").as_deref() == Some(AUTH_ALERT_KEY)));

    let mut throttled = FakeGarmin::new();
    throttled.raise = Some(GarminError::LoginThrottled("daily cap".to_string()));
    let summary = sync(&mut conn, &throttled, 1, Some(day())).await.unwrap();
    assert_eq!(summary.error.as_deref(), Some("throttled"));
    let alerts = alerts_service::list_active(&mut conn, Some("garmin"))
        .await
        .unwrap();
    assert!(alerts
        .iter()
        .any(|a| a.opt_str("alert_key").as_deref() == Some(AUTH_ALERT_KEY)));
}

#[tokio::test]
async fn auth_failure_keeps_days_fetched_before_it() {
    let (_db, mut conn) = test_db().await;
    let prev_day = day().checked_sub(1.days()).unwrap();
    let mut client = FakeGarmin::new();
    client.daily.insert(prev_day, raw_day());
    client.raise = Some(GarminError::MfaRequired("late mfa".to_string()));
    client.fail_on_fetch = Some(2);
    let summary = sync(&mut conn, &client, 2, Some(day())).await.unwrap();
    assert_eq!(summary.days, 1);
    assert_eq!(summary.error.as_deref(), Some("mfa"));
    assert!(get_daily(&mut conn, prev_day).await.unwrap().is_some());
    assert!(get_daily(&mut conn, day()).await.unwrap().is_none());
}

#[tokio::test]
async fn pulse_persists_summary_over_stored_bundle_and_handles_auth() {
    let (_db, mut conn) = test_db().await;
    sync(&mut conn, &FakeGarmin::new(), 1, Some(day()))
        .await
        .unwrap();
    let mut pulse_client = FakeGarmin::new();
    let mut summary = raw_day()["summary"].clone();
    summary["totalSteps"] = json!(9100);
    pulse_client
        .daily
        .insert(day(), json!({"summary": summary}));
    let out = pulse(&mut conn, &pulse_client, Some(day())).await.unwrap();
    assert_eq!(out.steps, Some(9100));
    assert!(out.error.is_none());
    let row = get_daily(&mut conn, day()).await.unwrap().unwrap();
    assert_eq!(row.sleep_seconds, Some(27000));
    assert_eq!(row.steps, Some(9100));

    let mut auth = FakeGarmin::new();
    auth.raise = Some(GarminError::LoginThrottled("cap".to_string()));
    let out = pulse(&mut conn, &auth, Some(day())).await.unwrap();
    assert_eq!(out.error.as_deref(), Some("throttled"));
    assert!(out.steps.is_none());
}

#[tokio::test]
async fn pull_lock_is_shared_and_busy_sync_does_not_fetch() {
    let (db, conn) = test_db().await;
    drop(conn);
    let redis = RedisHandle::memory();
    redis.set("scheduler:lock:garmin", "other-pull").await;
    let client = FakeGarmin::new();
    let busy = sync_job(&db, Some(&redis), &client, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(busy, SyncSummary::busy());
    assert!(client.fetch_calls().is_empty());

    redis.del("scheduler:lock:garmin").await;
    let done = sync_job(&db, Some(&redis), &client, 1)
        .await
        .unwrap()
        .unwrap();
    assert!(done.error.is_none());
    assert_eq!(client.fetch_calls().len(), 1);
    assert!(redis.get("sync:last_success:garmin").await.is_some());
}

#[tokio::test]
async fn a_sync_that_could_not_be_saved_is_not_reported_as_done() {
    let (db, mut conn) = test_db().await;
    // A deferred foreign key is checked only by COMMIT.
    for sql in [
        "CREATE TABLE commit_guard (parent INTEGER REFERENCES commit_guard_parent(id) \
         DEFERRABLE INITIALLY DEFERRED)",
        "CREATE TABLE commit_guard_parent (id INTEGER PRIMARY KEY)",
        "CREATE TRIGGER fail_commit AFTER INSERT ON garmin_daily \
         BEGIN INSERT INTO commit_guard VALUES (1); END",
    ] {
        conn.execute(sql, vec![]).await.unwrap();
    }
    conn.commit().await.unwrap();
    drop(conn);
    let redis = RedisHandle::memory();
    let client = FakeGarmin::new();
    assert!(sync_job(&db, Some(&redis), &client, 1).await.is_err());
    assert!(redis.get("sync:last_success:garmin").await.is_none());

    let mut client = FakeGarmin::new();
    client.daily.insert(now_local().date(), raw_day());
    assert!(pulse_now(&db, Some(&redis), &client).await.is_err());
}

#[tokio::test]
async fn intraday_series_map_groups_and_filters_series() {
    let (_db, mut conn) = test_db().await;
    sync(&mut conn, &FakeGarmin::new(), 1, Some(day()))
        .await
        .unwrap();
    let series = intraday_series_map(&mut conn, day(), None).await.unwrap();
    assert!(series.contains_key(SERIES_STRESS));
    assert_eq!(series.get(SERIES_STRESS).unwrap()[0].value, 43.0);
    assert!(series.get(SERIES_STRESS).unwrap()[0].ts.ends_with(":06:00"));
    assert_eq!(series.get(SERIES_BODY_BATTERY).unwrap().len(), 4);
    assert!(
        intraday_series_map(&mut conn, Date::constant(2020, 1, 1), None)
            .await
            .unwrap()
            .is_empty()
    );

    let day_series = intraday_series_map(
        &mut conn,
        day(),
        Some(&[SERIES_STRESS, SERIES_BODY_BATTERY]),
    )
    .await
    .unwrap();
    assert_eq!(
        day_series.keys().cloned().collect::<BTreeSet<_>>(),
        [SERIES_STRESS.to_string(), SERIES_BODY_BATTERY.to_string()]
            .into_iter()
            .collect()
    );
    let night = intraday_series_map(&mut conn, day(), Some(SLEEP_SERIES_TYPES))
        .await
        .unwrap();
    assert_eq!(
        night.keys().cloned().collect::<BTreeSet<_>>(),
        SLEEP_SERIES_TYPES
            .iter()
            .map(|s| s.to_string())
            .collect::<BTreeSet<_>>()
    );
}

// ── Health Auto Export ───────────────────────────────────────────────────────
fn hae(metrics: Vec<serde_json::Value>) -> serde_json::Value {
    json!({"data": {"metrics": metrics}})
}

#[tokio::test]
async fn health_auto_export_reuses_the_python_upload_id_and_falls_back_to_metrics() {
    let (_db, mut conn) = test_db().await;
    let payload = json!({
        "data": {"metrics": []},
        "metrics": [{"name": "step_count", "data": [{"date": "2026-06-10", "qty": 3210}]}],
        "🌙": "Часы °C",
        "extra": [1e-6, 1e-5, 1e16, 1.5, 0.0001, -0.0]
    });
    // ID produced by Python's ingest_health_auto_export for this payload.
    let raw = raw_payload_service::upsert_raw_payload(
        &mut conn,
        "garmin",
        SOURCE_HEALTH_AUTO_EXPORT,
        "hae:upload:45d26d8ff8a4e983281ff193fdd07a1f",
        payload.clone(),
    )
    .await
    .unwrap();
    let result = ingest_health_auto_export(&mut conn, &payload)
        .await
        .unwrap();
    assert_eq!(result.dates, 1);
    let row = get_daily(&mut conn, day()).await.unwrap().unwrap();
    assert_eq!(row.raw_payload_id, raw.opt_int("id"));
    assert_eq!(row.steps, Some(3210));
}

#[tokio::test]
async fn health_auto_export_ingest_keeps_raw_and_converts_units() {
    let (_db, mut conn) = test_db().await;
    let payload = hae(vec![
        json!({"name": "step_count", "units": "count",
               "data": [{"date": "2026-06-10 00:00:00 +0000", "qty": 9000}]}),
        json!({"name": "resting_heart_rate", "units": "count/min",
               "data": [{"date": "2026-06-10 00:00:00 +0000", "qty": 50}]}),
        json!({"name": "sleep_analysis", "units": "hr",
               "data": [{"date": "2026-06-10 00:00:00 +0000", "qty": 7.5}]}),
        json!({"name": "unmapped_metric", "units": "x",
               "data": [{"date": "2026-06-10 00:00:00 +0000", "qty": 1}]}),
    ]);
    let result = ingest_health_auto_export(&mut conn, &payload)
        .await
        .unwrap();
    assert_eq!(result.dates, 1);
    let row = get_daily(&mut conn, day()).await.unwrap().unwrap();
    assert_eq!(row.steps, Some(9000));
    assert_eq!(row.resting_hr, Some(50));
    assert_eq!(row.sleep_seconds, Some(27000));
    assert_eq!(row.source, "health_auto_export");
    let raws = conn
        .query_all(
            "SELECT * FROM raw_payloads WHERE source = ?",
            vec![SOURCE_HEALTH_AUTO_EXPORT.into()],
        )
        .await
        .unwrap();
    assert_eq!(raws.len(), 1);
    assert_eq!(raws[0].json("payload").unwrap(), payload);
    assert_eq!(row.raw_payload_id, raws[0].opt_int("id"));
}

#[tokio::test]
async fn health_auto_export_sums_totals_averages_rates_and_converts_kj() {
    let (_db, mut conn) = test_db().await;
    let payload = hae(vec![
        json!({"name": "step_count", "units": "count", "data": [
            {"date": "2026-06-10 08:00:00 +0000", "qty": 1200},
            {"date": "2026-06-10 09:00:00 +0000", "qty": 800}
        ]}),
        json!({"name": "heart_rate_variability", "units": "ms", "data": [
            {"date": "2026-06-10 02:00:00 +0000", "qty": 40},
            {"date": "2026-06-10 04:00:00 +0000", "qty": 60}
        ]}),
        json!({"name": "active_energy", "units": "kJ", "data": [
            {"date": "2026-06-10 00:00:00 +0000", "qty": 2092}
        ]}),
        json!({"name": "blood_oxygen_saturation", "units": "%", "data": [
            {"date": "2026-06-10 00:00:00 +0000", "qty": 0.96}
        ]}),
    ]);
    ingest_health_auto_export(&mut conn, &payload)
        .await
        .unwrap();
    let row = get_daily(&mut conn, day()).await.unwrap().unwrap();
    assert_eq!(row.steps, Some(2000));
    assert_eq!(row.hrv_avg, Some(50.0));
    assert_eq!(row.active_calories, Some(500));
    assert_eq!(row.spo2_avg, Some(96.0));
}

#[tokio::test]
async fn health_auto_export_only_fills_gaps_on_a_garmin_day() {
    let (_db, mut conn) = test_db().await;
    ingest_daily(&mut conn, day(), raw_day()).await.unwrap();
    let before = get_daily(&mut conn, day()).await.unwrap().unwrap();
    let payload = hae(vec![
        json!({"name": "step_count", "units": "count",
               "data": [{"date": "2026-06-10 00:00:00 +0000", "qty": 1}]}),
        json!({"name": "blood_oxygen_saturation", "units": "%",
               "data": [{"date": "2026-06-10 00:00:00 +0000", "qty": 0.96}]}),
    ]);
    ingest_health_auto_export(&mut conn, &payload)
        .await
        .unwrap();
    let row = get_daily(&mut conn, day()).await.unwrap().unwrap();
    assert_eq!(row.steps, before.steps);
    assert_eq!(row.source, before.source);
    if before.spo2_avg.is_none() {
        assert_eq!(row.spo2_avg, Some(96.0));
    }
}

#[tokio::test]
async fn watch_synced_at_reads_last_upstream_sync() {
    let raw = json!({"summary": {"lastSyncTimestampGMT": "2026-06-10T06:31:00.0"}});
    let parsed = watch_synced_at(&raw).expect("parsed");
    assert_eq!(
        parsed.strftime("%Y-%m-%dT%H:%M:%S").to_string(),
        "2026-06-10T09:31:00"
    );
    assert!(watch_synced_at(&json!({"summary": {}})).is_none());
}

#[tokio::test]
async fn fetch_sync_runs_without_db_and_ingest_rolls_back_on_error() {
    let (_db, mut conn) = test_db().await;
    let mut client = FakeGarmin::new();
    client
        .daily
        .insert(day().checked_sub(1.days()).unwrap(), raw_day());
    client.daily.insert(day(), raw_day());

    // Network phase happens before any connection/transaction use.
    let fetched = fetch_sync(&client, 2, Some(day())).await.unwrap();
    assert_eq!(fetched.daily_payloads.len(), 2);
    assert!(fetched.auth_error.is_none());

    conn.execute_simple(
        "CREATE TRIGGER fail_second_daily BEFORE INSERT ON garmin_daily \
         WHEN NEW.date = '2026-06-10' BEGIN SELECT RAISE(ABORT, 'boom'); END",
    )
    .await
    .expect("trigger");
    conn.commit().await.expect("commit trigger");
    conn.begin().await.expect("begin");
    let result = ingest_sync(&mut conn, &fetched, &client as &dyn GarminWeightApi).await;
    assert!(result.is_err());
    conn.rollback().await.expect("rollback");
    let daily = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM garmin_daily", vec![])
        .await
        .unwrap()
        .unwrap_or(0);
    let raws = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM raw_payloads", vec![])
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(daily, 0);
    assert_eq!(raws, 0);

    conn.execute_simple("DROP TRIGGER fail_second_daily")
        .await
        .expect("drop trigger");
    conn.begin().await.expect("begin");
    let summary = ingest_sync(&mut conn, &fetched, &client as &dyn GarminWeightApi)
        .await
        .unwrap();
    conn.commit().await.expect("commit");
    assert_eq!(summary.days, 2);
    let daily = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM garmin_daily", vec![])
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(daily, 2);
}

#[tokio::test]
async fn fetch_pulse_phase_runs_without_db_and_ingest_persists() {
    let (_db, mut conn) = test_db().await;
    let client = FakeGarmin::new();
    let fetched = fetch_pulse(&client, Some(day())).await.unwrap();
    assert!(fetched.summary.is_some());
    assert!(fetched.error.is_none());
    let out = ingest_pulse(&mut conn, &fetched).await.unwrap();
    assert_eq!(out.steps, Some(8000));
    assert!(out.error.is_none());
    assert_eq!(
        get_daily(&mut conn, day()).await.unwrap().unwrap().steps,
        Some(8000)
    );
}

#[test]
fn parse_python_iso_supports_date_separators_offsets_and_subseconds() {
    match parse_python_iso("2026-06-10").unwrap() {
        ParsedIso::Naive(dt) => assert_eq!(dt, Date::constant(2026, 6, 10).at(0, 0, 0, 0)),
        ParsedIso::Aware(_) => panic!("expected naive"),
    }
    match parse_python_iso("2026-06-10 06:15:30.123").unwrap() {
        ParsedIso::Naive(dt) => {
            assert_eq!(dt, Date::constant(2026, 6, 10).at(6, 15, 30, 123_000_000))
        }
        ParsedIso::Aware(_) => panic!("expected naive"),
    }
    match parse_python_iso("2026-06-10t06:15Z").unwrap() {
        ParsedIso::Aware(ts) => assert_eq!(ts.to_string(), "2026-06-10T06:15:00Z"),
        ParsedIso::Naive(_) => panic!("expected aware"),
    }
    match parse_python_iso("2026-06-10T09:15:00+03:00").unwrap() {
        ParsedIso::Aware(ts) => assert_eq!(ts.to_string(), "2026-06-10T06:15:00Z"),
        ParsedIso::Naive(_) => panic!("expected aware"),
    }
    match parse_python_iso("2026-06-10T02:15:00-0400").unwrap() {
        ParsedIso::Aware(ts) => assert_eq!(ts.to_string(), "2026-06-10T06:15:00Z"),
        ParsedIso::Naive(_) => panic!("expected aware"),
    }
    match parse_python_iso("2026-06-10T08:15:00+02").unwrap() {
        ParsedIso::Aware(ts) => assert_eq!(ts.to_string(), "2026-06-10T06:15:00Z"),
        ParsedIso::Naive(_) => panic!("expected aware"),
    }
    assert!(parse_python_iso("").is_none());
    assert!(parse_python_iso("not-a-date").is_none());
}

// Helper: insert a fully-formed daily test row using the service's SQL shape.
async fn insert_daily_for_test(conn: &mut vitals_core::db::Conn, row: &GarminDaily) {
    let params = vec![
        row.date.into(),
        row.domain.clone().into(),
        row.source.clone().into(),
        vitals_core::db::SqlVal::int_opt(row.sleep_seconds),
        vitals_core::db::SqlVal::int_opt(row.sleep_score),
        vitals_core::db::SqlVal::int_opt(row.resting_hr),
        vitals_core::db::SqlVal::float_opt(row.hrv_avg),
        vitals_core::db::SqlVal::int_opt(row.steps),
        row.sleep_start
            .map_or(vitals_core::db::SqlVal::NullDateTime, |d| {
                vitals_core::db::SqlVal::DateTime(d)
            }),
        row.sleep_end
            .map_or(vitals_core::db::SqlVal::NullDateTime, |d| {
                vitals_core::db::SqlVal::DateTime(d)
            }),
        vitals_core::db::SqlVal::int_opt(row.training_readiness),
        vitals_core::db::SqlVal::float_opt(row.vo2max),
    ];
    conn.execute(
        "INSERT INTO garmin_daily \
         (date, domain, source, sleep_seconds, sleep_score, resting_hr, hrv_avg, steps, \
          sleep_start, sleep_end, training_readiness, vo2max) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params,
    )
    .await
    .unwrap();
    let _ = now_local();
}

#[tokio::test]
async fn spo2_low_minutes_counts_time_not_the_lowest_point() {
    let (_db, mut conn) = test_db().await;
    let start = day().at(3, 0, 0, 0);
    assert_eq!(spo2_low_minutes(&mut conn, day()).await.unwrap(), None);
    let mut points: Vec<(DateTime, f64)> = (0..30i64)
        .map(|i| {
            (
                start + i.minutes(),
                if (5..9).contains(&i) { 80.0 } else { 96.0 },
            )
        })
        .collect();
    // A low sample before a 40-minute gap speaks for itself, not for the gap.
    points.push((start + 30.minutes(), 88.0));
    points.push((start + 70.minutes(), 97.0));
    ingest_intraday(&mut conn, day(), "sleep_spo2", &points, None, "garmin_api")
        .await
        .unwrap();
    let minutes = spo2_low_minutes(&mut conn, day()).await.unwrap().unwrap();
    assert!((minutes - 6.0).abs() < 1e-6, "{minutes}");
}
