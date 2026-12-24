use jiff::civil::Date;
use jiff::ToSpan;
use vitals_core::analytics::{
    exclude_ranges, fit_trend, fit_trend_windowed, lean_body_mass_kg, navy_body_fat_pct,
    project_date_for_value, project_from_level, rolling_mean_by_date, trend_summary, Point,
};

fn d(y: i16, m: i8, day: i8) -> Date {
    Date::new(y, m, day).unwrap()
}

fn line(start: Date, n: i64, v0: f64, slope: f64) -> Vec<Point> {
    (0..n)
        .map(|i| (start.checked_add(i.days()).unwrap(), v0 + slope * i as f64))
        .collect()
}

#[test]
fn navy_male_known_value() {
    let bf = navy_body_fat_pct(85.0, 38.0, 190.0, "male", None).unwrap();
    assert!((bf - 14.52).abs() < 0.05, "bf = {bf}");
}

#[test]
fn navy_male_smaller_waist_means_lower_bf() {
    let lean = navy_body_fat_pct(80.0, 38.0, 190.0, "male", None).unwrap();
    let fuller = navy_body_fat_pct(95.0, 38.0, 190.0, "male", None).unwrap();
    assert!(lean < fuller);
}

#[test]
fn navy_invalid_geometry_errors() {
    assert!(navy_body_fat_pct(38.0, 38.0, 190.0, "male", None).is_err());
}

#[test]
fn navy_female_requires_hips() {
    assert!(navy_body_fat_pct(70.0, 32.0, 170.0, "female", None).is_err());
    let bf = navy_body_fat_pct(70.0, 32.0, 170.0, "female", Some(95.0)).unwrap();
    assert!(bf > 0.0 && bf < 60.0);
}

#[test]
fn navy_rejects_non_finite_inputs() {
    assert!(navy_body_fat_pct(f64::NAN, 38.0, 190.0, "male", None).is_err());
    assert!(navy_body_fat_pct(85.0, f64::INFINITY, 190.0, "male", None).is_err());
    assert!(navy_body_fat_pct(85.0, 38.0, f64::NAN, "male", None).is_err());
    assert!(navy_body_fat_pct(70.0, 32.0, 170.0, "female", Some(f64::NAN)).is_err());
}

#[test]
fn lean_body_mass() {
    let lbm = lean_body_mass_kg(88.0, 14.52);
    assert!((lbm - 75.22).abs() < 0.02, "lbm = {lbm}");
}

#[test]
fn rolling_mean_calendar_window_not_row_index() {
    let d1 = d(2026, 1, 1);
    let d2 = d(2026, 1, 2);
    let d8 = d(2026, 1, 8);
    let out = rolling_mean_by_date(&[(d1, 1.0), (d2, 2.0), (d8, 8.0)], 7).unwrap();
    assert_eq!(out[0], (d1, 1.0));
    assert_eq!(out[1], (d2, 1.5));
    assert_eq!(out[2], (d8, 5.0));
}

#[test]
fn rolling_mean_sorts_input() {
    let d1 = d(2026, 1, 1);
    let d2 = d(2026, 1, 2);
    let out = rolling_mean_by_date(&[(d2, 2.0), (d1, 1.0)], 7).unwrap();
    let dates: Vec<_> = out.iter().map(|p| p.0).collect();
    assert_eq!(dates, vec![d1, d2]);
}

#[test]
fn rolling_mean_rejects_bad_window() {
    assert!(rolling_mean_by_date(&[], 0).is_err());
}

#[test]
fn fit_trend_recovers_slope() {
    let pts = line(d(2026, 1, 1), 11, 100.0, -1.0);
    let trend = fit_trend(&pts, None).unwrap();
    assert!((trend.slope_per_day - -1.0).abs() < 1e-9);
    assert!((trend.slope_per_week() - -7.0).abs() < 1e-9);
}

#[test]
fn fit_trend_needs_two_distinct_dates() {
    assert!(fit_trend(&[(d(2026, 1, 1), 80.0)], None).is_none());
    assert!(fit_trend(&[(d(2026, 1, 1), 80.0), (d(2026, 1, 1), 81.0)], None).is_none());
}

#[test]
fn fit_trend_handles_duplicate_dates_weighted() {
    // Two values on Jan 1 and one on Jan 2: slope from OLS over all 3 points.
    let pts = vec![
        (d(2026, 1, 1), 80.0),
        (d(2026, 1, 1), 82.0),
        (d(2026, 1, 2), 84.0),
    ];
    let trend = fit_trend(&pts, None).unwrap();
    assert_eq!(trend.n, 3);
    assert!((trend.slope_per_day - 3.0).abs() < 1e-9);
    assert!((trend.intercept - 81.0).abs() < 1e-9);
}

#[test]
fn projection_reaches_target() {
    let pts = line(d(2026, 1, 1), 11, 100.0, -1.0);
    let got = project_date_for_value(&pts, 85.0, None, 3650);
    assert_eq!(got, Some(d(2026, 1, 16)));
}

#[test]
fn projection_none_when_moving_away() {
    let pts = line(d(2026, 1, 1), 11, 100.0, -1.0);
    assert_eq!(project_date_for_value(&pts, 120.0, None, 3650), None);
}

#[test]
fn projection_none_when_flat() {
    let pts = line(d(2026, 1, 1), 11, 90.0, 0.0);
    assert_eq!(project_date_for_value(&pts, 85.0, None, 3650), None);
}

#[test]
fn exclude_ranges_drops_points_in_range() {
    let pts: Vec<Point> = (1..=10).map(|day| (d(2026, 1, day), day as f64)).collect();
    let kept = exclude_ranges(&pts, &[(d(2026, 1, 3), Some(d(2026, 1, 5)))]);
    let kept_days: Vec<i8> = kept.iter().map(|(dt, _)| dt.day()).collect();
    assert!(!kept_days.contains(&3));
    assert!(!kept_days.contains(&4));
    assert!(!kept_days.contains(&5));
    assert!(kept_days.contains(&2));
    assert!(kept_days.contains(&6));
}

#[test]
fn exclude_ranges_open_ended() {
    let pts: Vec<Point> = (1..=10).map(|day| (d(2026, 1, day), day as f64)).collect();
    let kept = exclude_ranges(&pts, &[(d(2026, 1, 8), None)]);
    let max_day = kept.iter().map(|(dt, _)| dt.day()).max().unwrap();
    assert_eq!(max_day, 7);
}

#[test]
fn projection_excludes_noise() {
    let mut pts = line(d(2026, 1, 1), 11, 100.0, -1.0);
    pts.push((d(2026, 1, 5), 130.0));
    let clean = project_date_for_value(
        &pts,
        85.0,
        Some(&[(d(2026, 1, 5), Some(d(2026, 1, 5)))]),
        3650,
    );
    assert_eq!(clean, Some(d(2026, 1, 16)));
}

#[test]
fn fit_trend_windowed_limits_to_recent_window() {
    let pts = line(d(2026, 1, 1), 30, 100.0, -1.0);
    let trend = fit_trend_windowed(&pts, Some(5), None).unwrap().unwrap();
    assert!((trend.slope_per_day - -1.0).abs() < 1e-9);
    assert_eq!(trend.anchor, d(2026, 1, 26));
    assert_eq!(trend.n, 5);
    assert!(fit_trend_windowed(&pts, Some(1), None).unwrap().is_none());
    assert!(fit_trend_windowed(&pts, Some(0), None).is_err());
}

#[test]
fn project_from_level_cases() {
    let level_date = d(2026, 1, 11);
    assert_eq!(
        project_from_level(90.0, level_date, Some(-1.0), 85.0, 730),
        Some(d(2026, 1, 16))
    );
    assert_eq!(
        project_from_level(90.0, level_date, Some(0.0), 85.0, 730),
        None
    );
    assert_eq!(
        project_from_level(90.0, level_date, Some(-1.0), 95.0, 730),
        None
    );
    assert_eq!(
        project_from_level(90.0, level_date, Some(-1.0), 90.0, 730),
        None
    );
    assert_eq!(
        project_from_level(90.0, level_date, Some(-1.0), 85.0, 2),
        None
    );
}

#[test]
fn trend_summary_combines_fit_rolling_and_projection() {
    let pts = line(d(2026, 1, 1), 11, 100.0, -1.0);
    let summary = trend_summary(&pts, Some(30), 7, Some(85.0), false)
        .unwrap()
        .unwrap();
    let trend = summary.trend.unwrap();
    assert!((trend.slope_per_day - -1.0).abs() < 1e-9);
    assert_eq!(summary.rolling_last, (d(2026, 1, 11), 93.0));
    assert_eq!(summary.projection_date, Some(d(2026, 1, 19)));
    assert!(trend_summary(&[], Some(30), 7, None, false)
        .unwrap()
        .is_none());
}

#[test]
fn trend_summary_fallback_to_all_for_sparse_series() {
    let pts = vec![(d(2026, 1, 1), 10.0), (d(2026, 3, 1), 6.0)];
    let no_fallback = trend_summary(&pts, Some(7), 7, None, false)
        .unwrap()
        .unwrap();
    assert!(no_fallback.trend.is_none());
    let fallback = trend_summary(&pts, Some(7), 7, None, true)
        .unwrap()
        .unwrap();
    assert!(fallback.trend.is_some());
}
