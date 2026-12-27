//! Weight service tests — source priority, superseded rows, Navy/LBM, noise
//! alerts, chart-series assembly, and editing/deleting rules.

mod common;

use common::{active_alerts, close, d, db, insert_block_rule, log_manual, log_source, weight_rows};
use jiff::tz::TimeZone;
use jiff::ToSpan;
use serde_json::json;
use vitals_core::alerts_service;
use vitals_core::db::DbRowHelpers;
use vitals_core::errors::CoreError;
use vitals_core::params;
use vitals_core::timeutils::{local_naive_to_utc, today_local};
use vitals_weight::weight_service as ws;

#[tokio::test]
async fn log_weight_creates_active_row() {
    let (_db, mut conn) = db().await;
    let w = log_manual(&mut conn, d(2026, 6, 1), 88.0).await;
    assert!(!w.superseded);
    let active = ws::get_active_weight(&mut conn, d(2026, 6, 1))
        .await
        .unwrap()
        .expect("active row");
    assert_eq!(active.weight_kg, 88.0);
}

#[tokio::test]
async fn manual_supersedes_garmin_same_date() {
    let (_db, mut conn) = db().await;
    let day = d(2026, 6, 2);
    log_source(&mut conn, day, 89.5, "garmin_api").await;
    log_source(&mut conn, day, 88.0, "manual").await;

    let active = ws::get_active_weight(&mut conn, day)
        .await
        .unwrap()
        .expect("active");
    assert_eq!((active.source.as_str(), active.weight_kg), ("manual", 88.0));
    let rows = ws::list_active_weights(&mut conn, None, None)
        .await
        .unwrap();
    assert_eq!(rows.iter().filter(|r| r.date == day).count(), 1);
    assert_eq!(weight_rows(&mut conn, day).await.len(), 2);
}

#[tokio::test]
async fn garmin_does_not_override_existing_manual() {
    let (_db, mut conn) = db().await;
    let day = d(2026, 6, 3);
    log_source(&mut conn, day, 88.0, "manual").await;
    log_source(&mut conn, day, 90.0, "garmin_api").await;

    let active = ws::get_active_weight(&mut conn, day)
        .await
        .unwrap()
        .expect("active");
    assert_eq!((active.source.as_str(), active.weight_kg), ("manual", 88.0));
}

#[tokio::test]
async fn repeated_garmin_import_under_manual_weight_is_deduplicated() {
    let (_db, mut conn) = db().await;
    let day = d(2026, 6, 3);
    log_manual(&mut conn, day, 84.0).await;
    for _ in 0..2 {
        log_source(&mut conn, day, 85.0, "garmin_api").await;
    }
    let rows = weight_rows(&mut conn, day).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.iter()
            .filter(|r| r.str("source").as_deref() == Some("garmin_api"))
            .count(),
        1
    );
}

#[tokio::test]
async fn inbound_dedupe_does_not_swallow_a_manual_reentry() {
    let (_db, mut conn) = db().await;
    let day = d(2026, 6, 3);
    log_manual(&mut conn, day, 85.0).await;
    log_manual(&mut conn, day, 84.0).await;
    let newest = log_manual(&mut conn, day, 85.0).await;

    let active = ws::get_active_weight(&mut conn, day)
        .await
        .unwrap()
        .expect("active");
    assert_eq!(active.id, newest.id);
    assert_eq!(active.weight_kg, 85.0);
    assert_eq!(weight_rows(&mut conn, day).await.len(), 3);
}

#[tokio::test]
async fn same_source_reentry_supersedes_not_overwrites() {
    let (_db, mut conn) = db().await;
    let day = d(2026, 6, 4);
    let first = log_manual(&mut conn, day, 88.0).await;
    let second = log_manual(&mut conn, day, 87.5).await;
    assert_ne!(first.id, second.id);
    assert!(!second.superseded);

    let active = ws::get_active_weight(&mut conn, day)
        .await
        .unwrap()
        .expect("active");
    assert_eq!((active.id, active.weight_kg), (second.id, 87.5));
    let rows = weight_rows(&mut conn, day).await;
    assert_eq!(rows.len(), 2);
    let old = rows.iter().find(|r| r.int("id") == Some(first.id)).unwrap();
    assert_eq!(old.opt_bool("superseded"), Some(true));
    assert_eq!(old.float("weight_kg"), Some(88.0));
}

#[tokio::test]
async fn repeated_identical_import_does_not_pile_up_rows() {
    let (_db, mut conn) = db().await;
    let day = d(2026, 6, 6);
    for _ in 0..3 {
        log_source(&mut conn, day, 105.0, "garmin_api").await;
    }
    let rows = weight_rows(&mut conn, day).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].opt_bool("superseded"), Some(false));

    log_source(&mut conn, day, 104.6, "garmin_api").await;
    assert_eq!(weight_rows(&mut conn, day).await.len(), 2);
}

#[tokio::test]
async fn mcp_and_body_scan_tie_with_manual_and_newest_wins() {
    let (_db, mut conn) = db().await;
    let day = d(2026, 6, 7);
    log_source(&mut conn, day, 80.0, "manual").await;
    log_source(&mut conn, day, 79.8, "body_scan").await;
    log_source(&mut conn, day, 79.6, "mcp").await;
    let active = ws::get_active_weight(&mut conn, day)
        .await
        .unwrap()
        .expect("active");
    assert_eq!((active.source.as_str(), active.weight_kg), ("mcp", 79.6));
    assert_eq!(weight_rows(&mut conn, day).await.len(), 3);
}

#[tokio::test]
async fn body_measurement_computes_navy_and_lbm() {
    let (_db, mut conn) = db().await;
    let day = d(2026, 6, 5);
    log_manual(&mut conn, day, 88.0).await;
    let m = ws::upsert_body_measurement(
        &mut conn,
        day,
        Some(38.0),
        Some(85.0),
        None,
        None,
        false,
        true,
    )
    .await
    .unwrap();
    assert!(close(m.body_fat_pct.unwrap(), 14.52, 0.05));
    assert!(close(m.lbm_kg.unwrap(), 88.0 * (1.0 - 14.52 / 100.0), 0.05));
}

#[tokio::test]
async fn dashboard_navy_fallback_uses_first_measurement_by_ascending_date() {
    let (_db, mut conn) = db().await;
    let older_day = d(2026, 6, 1);
    let newer_day = d(2026, 6, 10);
    log_manual(&mut conn, older_day, 88.0).await;
    log_manual(&mut conn, newer_day, 86.0).await;
    let older = ws::upsert_body_measurement(
        &mut conn,
        older_day,
        Some(38.0),
        Some(85.0),
        None,
        None,
        false,
        false,
    )
    .await
    .unwrap();
    let newer = ws::upsert_body_measurement(
        &mut conn,
        newer_day,
        Some(39.0),
        Some(90.0),
        None,
        None,
        false,
        false,
    )
    .await
    .unwrap();
    assert_ne!(older.body_fat_pct, newer.body_fat_pct);
    let dash = ws::collect(&mut conn, false, false, true, "en")
        .await
        .unwrap();
    assert_eq!(dash["body_fat_source"].as_str(), Some("Navy"));
    assert_eq!(dash["body_fat_pct"].as_f64(), newer.body_fat_pct);
}

#[tokio::test]
async fn lbm_recomputed_when_weight_changes() {
    let (_db, mut conn) = db().await;
    let day = d(2026, 6, 6);
    log_manual(&mut conn, day, 90.0).await;
    let m = ws::upsert_body_measurement(
        &mut conn,
        day,
        Some(38.0),
        Some(85.0),
        None,
        None,
        false,
        true,
    )
    .await
    .unwrap();
    let before = m.lbm_kg.unwrap();
    log_manual(&mut conn, day, 85.0).await;
    let stored = ws::list_body_measurements(&mut conn)
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.id == m.id)
        .expect("measurement");
    assert!(stored.lbm_kg.unwrap() < before);
}

#[tokio::test]
async fn measurement_without_weight_has_null_lbm() {
    let (_db, mut conn) = db().await;
    let m = ws::upsert_body_measurement(
        &mut conn,
        d(2026, 6, 7),
        Some(38.0),
        Some(85.0),
        None,
        None,
        false,
        true,
    )
    .await
    .unwrap();
    assert!(m.body_fat_pct.is_some());
    assert!(m.lbm_kg.is_none());
}

#[tokio::test]
async fn partial_measurement_update_preserves_other_fields() {
    let (_db, mut conn) = db().await;
    let day = d(2026, 6, 8);
    log_manual(&mut conn, day, 88.0).await;
    let first = ws::upsert_body_measurement(
        &mut conn,
        day,
        Some(38.0),
        Some(85.0),
        Some(100.0),
        None,
        false,
        true,
    )
    .await
    .unwrap();
    let second =
        ws::upsert_body_measurement(&mut conn, day, None, Some(86.0), None, None, false, true)
            .await
            .unwrap();
    assert_eq!(second.id, first.id);
    assert_eq!(second.neck_cm, Some(38.0));
    assert_eq!(second.hips_cm, Some(100.0));
    assert_eq!(second.waist_cm, Some(86.0));
    assert!(second.body_fat_pct.is_some());
}

#[tokio::test]
async fn noise_alert_raise_and_resolve() {
    let (_db, mut conn) = db().await;
    ws::add_noise_marker(
        &mut conn,
        d(2026, 6, 1),
        Some(d(2026, 6, 30)),
        "creatine loading",
        None,
    )
    .await
    .unwrap();
    let raised = ws::refresh_noise_alert(&mut conn, Some(d(2026, 6, 10)))
        .await
        .unwrap()
        .expect("alert raised");
    assert_eq!(
        raised.str("alert_key").as_deref(),
        Some(ws::NOISE_ALERT_KEY)
    );
    assert_eq!(raised.str("severity").as_deref(), Some("info"));

    let active = active_alerts(&mut conn, "weight").await;
    assert!(active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(ws::NOISE_ALERT_KEY)));

    ws::refresh_noise_alert(&mut conn, Some(d(2026, 7, 10)))
        .await
        .unwrap();
    assert!(active_alerts(&mut conn, "weight").await.is_empty());
}

#[tokio::test]
async fn dismissed_noise_alert_returns_after_the_local_day_turns() {
    let (_db, mut conn) = db().await;
    ws::add_noise_marker(&mut conn, d(2026, 6, 1), None, "creatine loading", None)
        .await
        .unwrap();

    let alert = ws::refresh_noise_alert(&mut conn, None)
        .await
        .unwrap()
        .expect("alert");
    let alert_id = alert.int("id").unwrap();
    alerts_service::resolve_alert(&mut conn, alert_id)
        .await
        .unwrap();
    assert!(ws::refresh_noise_alert(&mut conn, None)
        .await
        .unwrap()
        .is_none());

    // Simulate the dismissal having happened yesterday: the daily nag returns.
    let day = today_local() - 1.day();
    let yesterday = TimeZone::UTC.to_datetime(local_naive_to_utc(day.at(12, 0, 0, 0)));
    conn.execute(
        "UPDATE system_alerts SET resolved_at = ? WHERE id = ?",
        params![yesterday, alert_id],
    )
    .await
    .unwrap();
    let again = ws::refresh_noise_alert(&mut conn, None)
        .await
        .unwrap()
        .expect("new alert");
    assert_ne!(again.int("id").unwrap(), alert_id);
}

#[tokio::test]
async fn chart_series_excludes_noise_from_trend() {
    let (_db, mut conn) = db().await;
    let base = d(2026, 6, 1);
    for i in 0..11 {
        log_manual(&mut conn, base + i.days(), 100.0 - i as f64).await;
    }
    log_manual(&mut conn, base + 5.days(), 120.0).await;
    ws::add_noise_marker(
        &mut conn,
        base + 5.days(),
        Some(base + 5.days()),
        "sodium",
        None,
    )
    .await
    .unwrap();

    let series = ws::chart_series(&mut conn, Some(85.0), false, false, true, None)
        .await
        .unwrap();
    let slope = series["trend"]["slope_per_week"].as_f64().unwrap();
    assert!(close(slope, -7.0, 0.05));
    assert_eq!(series["projection"]["date"].as_str(), Some("2026-06-19"));

    let ma = series["trend_ma"].as_array().unwrap();
    let by_date: std::collections::HashMap<&str, f64> = ma
        .iter()
        .filter_map(|p| Some((p.get("date")?.as_str()?, p.get("weight_kg")?.as_f64()?)))
        .collect();
    assert!(close(
        *by_date.get("2026-06-07").expect("06-07 MA"),
        97.333,
        0.05
    ));
    assert!(!by_date.contains_key("2026-06-06"));

    assert_eq!(series["noise"].as_array().unwrap().len(), 1);
    assert!(series["raw"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["date"] == "2026-06-06" && p["weight_kg"] == 120.0));
}

#[tokio::test]
async fn chart_series_weekly_delta_is_last_week_not_lifetime_slope() {
    let (_db, mut conn) = db().await;
    let base = d(2026, 6, 1);
    for i in 0..10 {
        log_manual(&mut conn, base + i.days(), 100.0 - i as f64).await;
    }
    for i in 10..24 {
        log_manual(&mut conn, base + i.days(), 90.0).await;
    }
    let series = ws::chart_series(&mut conn, None, false, false, true, None)
        .await
        .unwrap();
    let delta = series["weekly_delta"].as_f64().expect("weekly delta");
    assert!(close(delta, 0.0, 0.01));
    assert!(series["trend"]["slope_per_week"].as_f64().unwrap() < -1.0);
}

#[tokio::test]
async fn write_path_validation_rejects_implausible_values() {
    let (_db, mut conn) = db().await;
    for bad in [0.0, -5.0, 900.0, f64::NAN] {
        let err = ws::log_weight(&mut conn, d(2026, 6, 20), bad, "manual", None, None, false)
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::Validation(_)));
    }
    let row = log_manual(&mut conn, d(2026, 6, 21), 88.0).await;
    let err = ws::update_weight_log(&mut conn, row.id, row.date, 900.0, None, false)
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Validation(_)));

    for (field, value) in [("neck_cm", 0.0), ("waist_cm", 500.0), ("hips_cm", -30.0)] {
        let (neck, waist, hips) = match field {
            "neck_cm" => (Some(value), None, None),
            "waist_cm" => (None, Some(value), None),
            _ => (None, None, Some(value)),
        };
        let err = ws::upsert_body_measurement(
            &mut conn,
            d(2026, 6, 22),
            neck,
            waist,
            hips,
            None,
            false,
            true,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CoreError::Validation(_)));
    }
}

#[tokio::test]
async fn delete_weight_log_reactivates_superseded() {
    let (_db, mut conn) = db().await;
    let day = d(2026, 6, 2);
    let garmin = log_source(&mut conn, day, 89.5, "garmin_api").await;
    let manual = log_source(&mut conn, day, 88.0, "manual").await;
    let active = ws::get_active_weight(&mut conn, day)
        .await
        .unwrap()
        .expect("active");
    assert_eq!(active.id, manual.id);

    assert!(ws::delete_weight_log(&mut conn, manual.id).await.unwrap());
    let active2 = ws::get_active_weight(&mut conn, day)
        .await
        .unwrap()
        .expect("reactivated");
    assert_eq!(active2.id, garmin.id);
    assert!(!active2.superseded);
}

#[tokio::test]
async fn delete_progress_photo_and_noise_marker_and_measurement() {
    let (_db, mut conn) = db().await;
    let photo = ws::add_progress_photo(
        &mut conn,
        d(2026, 6, 1),
        "uploads/test_photo.jpg",
        Some("Test photo"),
    )
    .await
    .unwrap();
    assert_eq!(ws::list_progress_photos(&mut conn).await.unwrap().len(), 1);
    let file_key = ws::delete_progress_photo(&mut conn, photo.id)
        .await
        .unwrap();
    assert_eq!(file_key.as_deref(), Some("uploads/test_photo.jpg"));
    assert!(ws::list_progress_photos(&mut conn)
        .await
        .unwrap()
        .is_empty());

    let marker = ws::add_noise_marker(
        &mut conn,
        d(2026, 6, 1),
        Some(d(2026, 6, 10)),
        "sodium",
        None,
    )
    .await
    .unwrap();
    assert!(ws::delete_noise_marker(&mut conn, marker.id).await.unwrap());
    assert!(ws::list_noise_markers(&mut conn).await.unwrap().is_empty());

    let m = ws::upsert_body_measurement(
        &mut conn,
        d(2026, 6, 5),
        Some(38.0),
        Some(85.0),
        None,
        None,
        false,
        true,
    )
    .await
    .unwrap();
    assert!(ws::delete_body_measurement(&mut conn, m.id).await.unwrap());
    assert!(ws::list_body_measurements(&mut conn)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn editing_superseded_weight_does_not_change_lbm() {
    let (_db, mut conn) = db().await;
    let day = d(2026, 6, 24);
    let inactive = log_source(&mut conn, day, 90.0, "garmin_api").await;
    log_source(&mut conn, day, 80.0, "manual").await;
    let measurement = ws::upsert_body_measurement(
        &mut conn,
        day,
        Some(39.0),
        Some(86.0),
        None,
        None,
        false,
        true,
    )
    .await
    .unwrap();
    let lbm_before = measurement.lbm_kg;

    let edited = ws::update_weight_log(&mut conn, inactive.id, day, 100.0, None, false)
        .await
        .unwrap()
        .expect("edited");
    assert!(edited.superseded);
    let active = ws::get_active_weight(&mut conn, day)
        .await
        .unwrap()
        .expect("active");
    assert_eq!(active.weight_kg, 80.0);
    let measurement_after = ws::list_body_measurements(&mut conn)
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.id == measurement.id)
        .unwrap();
    assert_eq!(measurement_after.lbm_kg, lbm_before);
}

#[tokio::test]
async fn blocked_weight_date_move_keeps_original_row() {
    let (_db, mut conn) = db().await;
    let original_date = d(2026, 6, 25);
    let target_date = d(2026, 6, 26);
    let original = log_manual(&mut conn, original_date, 81.0).await;
    insert_block_rule(&mut conn, "weight", "Simulated weight block").await;

    let err = ws::update_weight_log(&mut conn, original.id, target_date, 80.5, None, false)
        .await
        .unwrap_err();
    assert!(err.is_conflict());

    let preserved = ws::get_weight_log(&mut conn, original.id)
        .await
        .unwrap()
        .expect("original preserved");
    assert_eq!((preserved.date, preserved.weight_kg), (original_date, 81.0));
    assert!(ws::get_active_weight(&mut conn, target_date)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn update_measurement_date_change_keeps_untouched_fields() {
    let (_db, mut conn) = db().await;
    log_manual(&mut conn, d(2026, 7, 2), 88.0).await;
    let row = ws::upsert_body_measurement(
        &mut conn,
        d(2026, 7, 1),
        Some(39.0),
        Some(86.0),
        Some(99.0),
        Some("morning"),
        false,
        true,
    )
    .await
    .unwrap();
    assert!(row.body_fat_pct.is_some());

    let moved = ws::update_body_measurement(
        &mut conn,
        row.id,
        d(2026, 7, 2),
        None,
        Some(85.0),
        None,
        None,
        false,
        true,
    )
    .await
    .unwrap()
    .expect("moved");
    assert_eq!(moved.date, d(2026, 7, 2));
    assert_eq!(moved.waist_cm, Some(85.0));
    assert_eq!(moved.neck_cm, Some(39.0));
    assert_eq!(moved.hips_cm, Some(99.0));
    assert_eq!(moved.note.as_deref(), Some("morning"));
    assert!(moved.body_fat_pct.is_some());
    assert!(moved.lbm_kg.is_some());
    assert_eq!(
        ws::list_body_measurements(&mut conn).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn non_partial_measurement_edit_clears_blanked_fields() {
    let (_db, mut conn) = db().await;
    log_manual(&mut conn, d(2026, 7, 5), 88.0).await;
    let row = ws::upsert_body_measurement(
        &mut conn,
        d(2026, 7, 5),
        Some(39.0),
        Some(86.0),
        None,
        Some("morning"),
        false,
        true,
    )
    .await
    .unwrap();
    assert!(row.body_fat_pct.is_some() && row.lbm_kg.is_some());

    let edited = ws::update_body_measurement(
        &mut conn,
        row.id,
        d(2026, 7, 5),
        None,
        Some(85.0),
        None,
        None,
        false,
        false,
    )
    .await
    .unwrap()
    .expect("edited");
    assert_eq!(edited.waist_cm, Some(85.0));
    assert!(edited.neck_cm.is_none());
    assert!(edited.note.is_none());
    assert!(edited.body_fat_pct.is_none());
    assert!(edited.lbm_kg.is_none());
}

#[tokio::test]
async fn rejected_import_remembers_a_deleted_value() {
    let (_db, mut conn) = db().await;
    let day = d(2026, 6, 30);
    let row = log_manual(&mut conn, day, 88.0).await;
    assert!(!ws::is_rejected_import(&mut conn, day, 88.0).await.unwrap());
    assert!(ws::delete_weight_log(&mut conn, row.id).await.unwrap());
    assert!(ws::is_rejected_import(&mut conn, day, 88.0).await.unwrap());
    assert!(!ws::is_rejected_import(&mut conn, day, 87.0).await.unwrap());

    // The setting survives and keeps only the day -> [88.0] shape.
    let setting = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            params![ws::REJECTED_IMPORTS_SETTING],
        )
        .await
        .unwrap()
        .expect("rejected setting");
    let map = setting.json("value").unwrap();
    assert_eq!(map["2026-06-30"], json!([88.0]));
}

#[tokio::test]
async fn collect_empty_dashboard_shape_and_history_superseded_by() {
    let (_db, mut conn) = db().await;
    let empty = ws::collect(&mut conn, false, false, false, "en")
        .await
        .unwrap();
    for key in [
        "latest_kg",
        "latest_date",
        "average7",
        "week_delta_kg",
        "body_fat_pct",
        "body_fat_source",
        "drug",
        "weighings",
        "trend",
        "dose_phases",
        "history",
        "pace",
        "last_scan",
    ] {
        assert!(empty.get(key).is_some(), "missing {key}");
    }
    assert!(empty["latest_kg"].is_null());
    assert_eq!(empty["weighings"], json!([]));

    let day = d(2026, 6, 15);
    log_source(&mut conn, day, 80.0, "garmin_api").await;
    log_source(&mut conn, day, 79.5, "body_scan").await;
    log_source(&mut conn, day, 79.6, "manual").await;
    let payload = ws::collect(&mut conn, false, false, false, "en")
        .await
        .unwrap();
    let history = payload["history"].as_array().unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history[0]["superseded"], false);
    assert_eq!(history[0]["source"], "manual");
    assert_eq!(history[0]["weight_kg"], 79.6);
    assert_eq!(history[0]["superseded_by"], serde_json::Value::Null);
    for row in &history[1..] {
        assert_eq!(row["superseded"], json!(true));
        assert_eq!(row["superseded_by"], json!("manual"));
    }
}

#[tokio::test]
async fn collect_and_measures_payloads_include_scan_phases_goal_and_photos() {
    let (_db, mut conn) = db().await;
    let day = d(2026, 6, 1);
    log_manual(&mut conn, day, 90.0).await;
    log_manual(&mut conn, d(2026, 6, 15), 88.0).await;
    conn.execute(
        "INSERT INTO glp1_dose_phases (domain, source, start_date, end_date, drug, dose_mg) \
         VALUES (?, ?, ?, ?, ?, ?)",
        params![
            "glp1",
            "manual",
            d(2026, 6, 1),
            d(2026, 6, 30),
            "semaglutide",
            0.25
        ],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO milestones (name, domain, target_value, target_unit, status) \
         VALUES (?, ?, ?, ?, ?)",
        params!["goal", "weight", 80.0, "kg", "active"],
    )
    .await
    .unwrap();
    vitals_weight::body_scan_service::save_scan(
        &mut conn,
        d(2026, 6, 15),
        Some("InBody 770"),
        None,
        None,
        &[
            json!({"label": "Вес", "value": 88.0, "unit": "кг"}),
            json!({"label": "Процент жира", "value": 18.5, "unit": "%"}),
            json!({"label": "Скелетно-мышечная масса", "value": 39.0, "unit": "кг"}),
            json!({"label": "Segmental Lean Analysis", "value": 3.9, "unit": "кг", "segment": "right_arm"}),
        ],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    ws::add_progress_photo(&mut conn, day, "uploads/a.jpg", Some("note"))
        .await
        .unwrap();

    let dash = ws::collect(&mut conn, true, false, true, "en")
        .await
        .unwrap();
    assert_eq!(dash["latest_kg"].as_f64(), Some(88.0));
    assert_eq!(dash["latest_date"].as_str(), Some("2026-06-15"));
    assert_eq!(dash["body_fat_pct"].as_f64(), Some(18.5));
    assert_eq!(dash["body_fat_source"].as_str(), Some("InBody 770"));
    assert_eq!(dash["drug"].as_str(), Some("semaglutide"));
    assert_eq!(dash["dose_phases"].as_array().unwrap().len(), 1);
    assert_eq!(
        dash["dose_phases"][0]["from_date"].as_str(),
        Some("2026-06-01")
    );
    assert_eq!(dash["pace"]["dose"]["drug"].as_str(), Some("semaglutide"));
    assert_eq!(dash["pace"]["dose"]["delta_kg"].as_f64(), Some(-2.0));
    assert_eq!(dash["pace"]["goal"]["target_kg"].as_f64(), Some(80.0));
    assert!(dash["pace"]["goal"]["weeks"].as_i64().is_some());
    let last_scan = &dash["last_scan"];
    assert_eq!(last_scan["device"].as_str(), Some("InBody 770"));
    assert_eq!(last_scan["date"].as_str(), Some("2026-06-15"));
    let rows = last_scan["rows"].as_array().unwrap();
    assert!(rows.iter().any(|r| r["label"] == "Body Fat (%)"
        || r["label"] == "Percent Body Fat"
        || r["label"] == "Visceral Fat Area"
        || r["label"] == "Skeletal Muscle Mass"));
    assert!(rows
        .iter()
        .any(|r| r["label"] == "Skeletal Muscle Mass" && r["unit"] == "kg"));
    // Weight from the scan (2026-06-15, body_scan) supersedes the same-day manual.
    assert_eq!(dash["history"][0]["source"].as_str(), Some("bia"));
    assert_eq!(dash["history"][1]["source"].as_str(), Some("manual"));
    assert_eq!(
        dash["history"][1]["superseded_by"].as_str(),
        Some("body_scan")
    );

    let measures = ws::collect_measures(&mut conn, true, false, "en")
        .await
        .unwrap();
    assert_eq!(measures["body_fat_pct"].as_f64(), Some(18.5));
    assert_eq!(measures["body_fat_source"].as_str(), Some("InBody 770"));
    assert_eq!(measures["body_comp_enabled"], true);
    assert!(measures["height_cm"].as_f64().is_some());
    assert!(measures["sex"].as_str().is_some());
    assert!(measures.get("llm_configured").is_some());
    let scans = measures["scans"].as_array().unwrap();
    assert_eq!(scans.len(), 1);
    assert_eq!(scans[0]["metrics_count"].as_i64(), Some(4));
    let head = measures["headline_metrics"].as_array().unwrap();
    assert!(head
        .iter()
        .any(|r| r["label"] == "Skeletal Muscle Mass" && r["unit"] == "kg"));
    assert!(measures["measurements"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["source"] == "scan" && m["lbm_kg"].as_f64().is_some()));
    let photos = measures["photos"].as_array().unwrap();
    assert_eq!(photos[0]["url"], "/static/uploads/a.jpg");
    assert!(photos[0]["thumb_url"]
        .as_str()
        .unwrap()
        .contains("derived/a.jpg.thumb.webp"));
    assert_eq!(
        photos[0]["screen_url"],
        "/static/uploads/derived/a.jpg.screen.webp"
    );
}

#[tokio::test]
async fn moving_weight_date_does_not_blacklist_original_value() {
    let (_db, mut conn) = db().await;
    let old_day = d(2026, 7, 1);
    let new_day = d(2026, 7, 2);
    let raw = vitals_core::raw_payload_service::upsert_raw_payload(
        &mut conn,
        "weight",
        "garmin_api",
        "garmin:2026-07-01",
        json!({"kg": 84.3}),
    )
    .await
    .unwrap();
    let raw_id = raw.int("id").unwrap();
    let saved = ws::log_weight(
        &mut conn,
        old_day,
        84.3,
        "garmin_api",
        Some(raw_id),
        None,
        false,
    )
    .await
    .unwrap();
    let moved = ws::update_weight_log(&mut conn, saved.id, new_day, 84.3, Some("fixed"), false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.date, new_day);
    assert_eq!(moved.raw_payload_id, Some(raw_id));
    assert!(!ws::is_rejected_import(&mut conn, old_day, 84.3)
        .await
        .unwrap());
}

#[tokio::test]
async fn body_fat_resolution_defaults_to_bia_with_navy_fallback_and_matches_across_views() {
    assert_eq!(ws::body_fat_source_setting(), "bia");
    assert_eq!(
        vitals_core::config::CoreConfig::defaults().body_fat_source,
        "bia"
    );

    let (_db, mut conn) = db().await;
    // Older BIA scan and newer Navy tape measurement.
    let scan_day = d(2026, 6, 1);
    let navy_day = d(2026, 6, 20);
    ws::log_weight(&mut conn, scan_day, 86.0, "manual", None, None, false)
        .await
        .unwrap();
    ws::log_weight(&mut conn, navy_day, 85.0, "manual", None, None, false)
        .await
        .unwrap();
    vitals_weight::body_scan_service::save_scan(
        &mut conn,
        scan_day,
        Some("TestScan"),
        None,
        None,
        &[json!({"label": "Процент жира", "value": 19.2, "unit": "%"})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    let navy_row = ws::upsert_body_measurement(
        &mut conn,
        navy_day,
        Some(39.0),
        Some(92.0),
        None,
        None,
        false,
        false,
    )
    .await
    .unwrap();
    let expected_navy = navy_row.body_fat_pct.expect("navy bf computed");

    // Weight and Measures must agree on the primary BIA reading despite newer Navy.
    let dash = ws::collect(&mut conn, true, false, true, "en")
        .await
        .unwrap();
    let measures = ws::collect_measures(&mut conn, true, false, "en")
        .await
        .unwrap();
    assert_eq!(dash["body_fat_pct"].as_f64(), Some(19.2));
    assert_eq!(dash["body_fat_source"].as_str(), Some("TestScan"));
    assert_eq!(dash["body_fat_date"].as_str(), Some("2026-06-01"));
    assert_eq!(measures["body_fat_pct"].as_f64(), Some(19.2));
    assert_eq!(measures["body_fat_source"].as_str(), Some("TestScan"));
    assert_eq!(measures["body_fat_date"].as_str(), Some("2026-06-01"));
    assert_eq!(
        measures["body_fat_secondary"],
        json!({
            "pct": expected_navy,
            "source": "Navy",
            "date": "2026-06-20",
        })
    );

    // Without scans, `bia` falls back to Navy with no secondary reading.
    let navy_only = ws::resolve_body_fat(&[], std::slice::from_ref(&navy_row), "bia");
    assert_eq!(navy_only.primary.as_ref().map(|r| r.method), Some("navy"));
    assert!(navy_only.secondary.is_none());

    // Explicit `navy` and `latest` modes swap primary and secondary.
    let scans = vitals_weight::body_scan_service::list_scans(&mut conn, None, None)
        .await
        .unwrap();
    let navy_pref = ws::resolve_body_fat(&scans, std::slice::from_ref(&navy_row), "navy");
    assert_eq!(navy_pref.primary.as_ref().map(|r| r.method), Some("navy"));
    assert_eq!(navy_pref.secondary.as_ref().map(|r| r.method), Some("bia"));

    let latest_pref = ws::resolve_body_fat(&scans, std::slice::from_ref(&navy_row), "latest");
    assert_eq!(latest_pref.primary.as_ref().map(|r| r.method), Some("navy"));
    assert_eq!(
        latest_pref.secondary.as_ref().map(|r| r.method),
        Some("bia")
    );
}
