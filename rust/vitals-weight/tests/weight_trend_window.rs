//! The weight trend is a recent-window fit and every surface shares one
//! projection. Ported from `tests/test_weight_trend_window.py`.

mod common;

use common::{close, d, db, log_manual};
use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::json;
use vitals_core::analytics::{
    fit_trend, fit_trend_windowed, project_date_for_value, project_from_level,
};
use vitals_core::db::Conn;
use vitals_weight::weight_service as ws;

const START_YEAR: i16 = 2026;

fn start() -> Date {
    d(START_YEAR, 6, 1)
}

fn last() -> Date {
    start() + 67.days()
}

async fn log_decelerating_loss(conn: &mut Conn) {
    for i in 0..68 {
        let kg = if i < 40 {
            120.0 - i as f64
        } else {
            80.0 - 0.1 * (i - 40) as f64
        };
        log_manual(conn, start() + i.days(), (kg * 1000.0).round() / 1000.0).await;
    }
}

#[test]
fn fit_trend_windowed_ignores_old_fast_loss() {
    let pts: Vec<(Date, f64)> = (0..68)
        .map(|i| {
            let kg = if i < 40 {
                120.0 - i as f64
            } else {
                80.0 - 0.1 * (i - 40) as f64
            };
            (start() + i.days(), kg)
        })
        .collect();
    let windowed = fit_trend_windowed(&pts, Some(28), None)
        .unwrap()
        .expect("windowed");
    assert_eq!(windowed.n, 28);
    assert!(close(windowed.slope_per_week(), -0.7, 1e-6));
    assert!(fit_trend(&pts, None).unwrap().slope_per_week() < -3.0);
}

#[test]
fn fit_trend_windowed_has_no_whole_history_fallback() {
    let pts = vec![
        (d(2026, 1, 1), 100.0),
        (d(2026, 1, 2), 99.0),
        (d(2026, 3, 1), 90.0),
    ];
    assert!(fit_trend_windowed(&pts, Some(28), None).unwrap().is_none());
    assert!(fit_trend_windowed(&pts, None, None).unwrap().is_some());
}

#[test]
fn fit_trend_windowed_excludes_noise_before_windowing() {
    let mut pts: Vec<(Date, f64)> = (0..10)
        .map(|i| (start() + i.days(), 100.0 - 0.5 * i as f64))
        .collect();
    pts.push((start() + 60.days(), 150.0));
    let noise = vec![(start() + 60.days(), None)];
    let trend = fit_trend_windowed(&pts, Some(28), Some(&noise))
        .unwrap()
        .expect("trend");
    assert!(close(trend.slope_per_day, -0.5, 1e-9));
}

#[test]
fn project_date_for_value_anchors_on_last_clean_point() {
    let mut pts: Vec<(Date, f64)> = (0..11)
        .map(|i| (d(2026, 1, 1) + i.days(), 100.0 - i as f64))
        .collect();
    pts.push((d(2026, 1, 13), 130.0));
    let got = project_date_for_value(
        &pts,
        87.5,
        Some(&[(d(2026, 1, 13), Some(d(2026, 1, 13)))]),
        3650,
    );
    assert!(got.is_some());
}

#[tokio::test]
async fn chart_series_trend_uses_recent_window() {
    let (_db, mut conn) = db().await;
    log_decelerating_loss(&mut conn).await;
    let series = ws::chart_series(&mut conn, None, false, false, true, None)
        .await
        .unwrap();
    let trend = &series["trend"];
    assert!(close(trend["slope_per_week"].as_f64().unwrap(), -0.7, 0.01));
    assert_eq!(trend["window_days"].as_i64(), Some(ws::TREND_WINDOW_DAYS));
    assert_eq!(trend["n"].as_i64(), Some(28));
    let weekly = ws::weekly_trend_delta(&mut conn, None, None)
        .await
        .unwrap()
        .expect("weekly trend");
    assert!(close(weekly, -0.7, 0.01));
}

#[tokio::test]
async fn chart_trend_is_none_with_too_few_points_in_window() {
    let (_db, mut conn) = db().await;
    log_manual(&mut conn, d(2026, 1, 1), 100.0).await;
    log_manual(&mut conn, d(2026, 1, 3), 99.0).await;
    log_manual(&mut conn, d(2026, 6, 1), 90.0).await;
    let series = ws::chart_series(&mut conn, Some(85.0), false, false, true, None)
        .await
        .unwrap();
    assert!(series["trend"].is_null());
    assert!(series["projection"].is_null());
    assert!(ws::weekly_trend_delta(&mut conn, None, None)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn projection_starts_from_latest_ma_and_agrees_with_weeks_to_goal() {
    let (_db, mut conn) = db().await;
    log_decelerating_loss(&mut conn).await;
    let goal = 75.0;
    let series = ws::chart_series(&mut conn, Some(goal), false, false, true, None)
        .await
        .unwrap();
    let ma = series["trend_ma"].as_array().unwrap();
    let last_ma = ma.last().unwrap();
    let ma_date = Date::strptime("%Y-%m-%d", last_ma["date"].as_str().unwrap()).unwrap();
    assert_eq!(ma_date, last());
    let ma_level = last_ma["weight_kg"].as_f64().unwrap();
    let per_week = series["trend"]["slope_per_week"].as_f64().unwrap();
    let expected = project_from_level(ma_level, ma_date, Some(per_week / 7.0), goal, 730)
        .expect("expected projection");
    let proj = Date::strptime("%Y-%m-%d", series["projection"]["date"].as_str().unwrap()).unwrap();
    assert!((proj - expected).get_days().abs() <= 1);
    let days = (proj - ma_date).get_days() as i64;
    assert!((24..=28).contains(&days), "days = {days}");

    let weeks = ws::weeks_to_goal(Some(ma_level), goal, Some(per_week)).expect("weeks");
    assert!(weeks >= 1);
    assert!((weeks * 7 - days).abs() <= 4);
}

#[tokio::test]
async fn collect_goal_weeks_matches_chart_projection() {
    let (_db, mut conn) = db().await;
    log_decelerating_loss(&mut conn).await;
    conn.execute(
        "INSERT INTO milestones (name, domain, target_value, target_unit, status) \
         VALUES (?, ?, ?, ?, ?)",
        vitals_core::params!["goal", "weight", 75.0, "kg", "active"],
    )
    .await
    .unwrap();

    let payload = ws::collect(&mut conn, false, false, false, "en")
        .await
        .unwrap();
    let series = ws::chart_series(&mut conn, Some(75.0), false, false, true, None)
        .await
        .unwrap();
    let proj = Date::strptime("%Y-%m-%d", series["projection"]["date"].as_str().unwrap()).unwrap();
    let days = (proj - last()).get_days() as i64;
    let weeks = payload["pace"]["goal"]["weeks"]
        .as_i64()
        .expect("goal weeks");
    assert!((weeks * 7 - days).abs() <= 4);
    assert_eq!(
        payload["pace"]["per_week_kg"],
        series["trend"]["slope_per_week"]
    );
}

#[test]
fn weeks_to_goal_semantics() {
    assert!(ws::weeks_to_goal(None, 90.0, Some(-0.5)).is_none());
    assert!(ws::weeks_to_goal(Some(95.0), 90.0, None).is_none());
    assert!(ws::weeks_to_goal(Some(95.0), 90.0, Some(0.2)).is_none());
    assert!(ws::weeks_to_goal(Some(89.0), 90.0, Some(-0.5)).is_none());
    assert_eq!(ws::weeks_to_goal(Some(90.1), 90.0, Some(-1.0)), Some(1));
    assert_eq!(ws::weeks_to_goal(Some(95.0), 90.0, Some(-0.5)), Some(10));
}

#[tokio::test]
async fn weekly_delta_is_none_across_a_logging_gap() {
    let (_db, mut conn) = db().await;
    for i in 0..3 {
        log_manual(&mut conn, d(2026, 6, 1) + i.days(), 100.0).await;
    }
    log_manual(&mut conn, d(2026, 6, 19), 90.0).await;
    let series = ws::chart_series(&mut conn, None, false, false, true, None)
        .await
        .unwrap();
    assert!(series["weekly_delta"].is_null());
}

#[tokio::test]
async fn weekly_delta_uses_point_seven_to_ten_days_back() {
    let (_db, mut conn) = db().await;
    log_manual(&mut conn, d(2026, 6, 1), 100.0).await;
    log_manual(&mut conn, d(2026, 6, 9), 99.0).await;
    let series = ws::chart_series(&mut conn, None, false, false, true, None)
        .await
        .unwrap();
    assert!(close(series["weekly_delta"].as_f64().unwrap(), -1.0, 0.01));
}

#[tokio::test]
async fn dose_phase_delta_excludes_noise_ranges() {
    let (_db, mut conn) = db().await;
    let phase_start = d(2026, 6, 1);
    log_manual(&mut conn, phase_start, 90.0).await;
    log_manual(&mut conn, d(2026, 6, 5), 89.0).await;
    log_manual(&mut conn, d(2026, 6, 9), 95.0).await;
    ws::add_noise_marker(
        &mut conn,
        d(2026, 6, 9),
        Some(d(2026, 6, 9)),
        "sodium",
        None,
    )
    .await
    .unwrap();

    assert_eq!(
        ws::dose_phase_delta(&mut conn, &phase_start, None, None)
            .await
            .unwrap(),
        Some(-1.0)
    );
    let weights = ws::list_active_weights(&mut conn, None, None)
        .await
        .unwrap();
    let phase = json!({"from_date": "2026-06-01", "to_date": null});
    assert_eq!(
        ws::dose_phase_delta(&mut conn, &phase, Some(&weights), None)
            .await
            .unwrap(),
        Some(-1.0)
    );
}

#[tokio::test]
async fn dose_phase_delta_none_when_noise_leaves_one_point() {
    let (_db, mut conn) = db().await;
    let phase_start = d(2026, 6, 1);
    log_manual(&mut conn, phase_start, 90.0).await;
    log_manual(&mut conn, d(2026, 6, 4), 95.0).await;
    ws::add_noise_marker(&mut conn, d(2026, 6, 4), None, "sodium", None)
        .await
        .unwrap();
    assert!(ws::dose_phase_delta(&mut conn, &phase_start, None, None)
        .await
        .unwrap()
        .is_none());
}
