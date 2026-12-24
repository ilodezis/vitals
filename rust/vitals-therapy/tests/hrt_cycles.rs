mod common;

use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::json;
use vitals_core::db::DbRowHelpers;
use vitals_core::errors::CoreError;
use vitals_core::timeutils::today_local;
use vitals_therapy::{hrt_catalog, hrt_cycle_service, hrt_service};

fn d(y: i16, m: i8, day: i8) -> Date {
    jiff::civil::date(y, m, day)
}

fn anchor() -> Date {
    d(2026, 6, 1)
}

#[test]
fn expand_flat_fractional_interval() {
    let seg = json!([{"dose": 125, "interval_days": 3.5, "duration_days": 14}]);
    let adm =
        hrt_cycle_service::expand_schedule(Some(&seg), anchor(), anchor(), anchor() + 30.days());
    let offsets: Vec<i64> = adm
        .iter()
        .map(|(dd, _)| (*dd - anchor()).get_days() as i64)
        .collect();
    assert_eq!(offsets, vec![0, 4, 7, 10]);
    assert!(adm.iter().all(|(_, v)| *v == 125.0));
}

#[test]
fn expand_linear_ramp_and_clamp() {
    let seg = json!([{
        "dose_start": 250, "dose_end": 500, "step": 50,
        "step_every_days": 7, "interval_days": 7, "duration_days": 28
    }]);
    let adm =
        hrt_cycle_service::expand_schedule(Some(&seg), anchor(), anchor(), anchor() + 45.days());
    let got: Vec<(i64, f64)> = adm
        .iter()
        .map(|(dd, v)| ((*dd - anchor()).get_days() as i64, *v))
        .collect();
    assert_eq!(got, vec![(0, 250.0), (7, 300.0), (14, 350.0), (21, 400.0)]);

    let clamp = json!([{
        "dose_start": 200, "dose_end": 300, "step": 100,
        "step_every_days": 7, "interval_days": 7, "duration_days": 28
    }]);
    let adm =
        hrt_cycle_service::expand_schedule(Some(&clamp), anchor(), anchor(), anchor() + 45.days());
    let max_dose = adm.iter().map(|(_, v)| *v).fold(f64::MIN, f64::max);
    assert_eq!(max_dose, 300.0);
}

#[test]
fn expand_two_segments_blast_then_open_cruise() {
    let segs = json!([
        {"dose": 500, "interval_days": 7, "duration_days": 14},
        {"dose": 150, "interval_days": 7}
    ]);
    let adm =
        hrt_cycle_service::expand_schedule(Some(&segs), anchor(), anchor(), anchor() + 34.days());
    let got: Vec<(i64, f64)> = adm
        .iter()
        .map(|(dd, v)| ((*dd - anchor()).get_days() as i64, *v))
        .collect();
    assert_eq!(
        got,
        vec![
            (0, 500.0),
            (7, 500.0),
            (14, 150.0),
            (21, 150.0),
            (28, 150.0)
        ]
    );
}

#[test]
fn expand_windows_and_empty() {
    let seg = json!([{"dose": 100, "interval_days": 7}]);
    let adm = hrt_cycle_service::expand_schedule(
        Some(&seg),
        anchor(),
        anchor() + 10.days(),
        anchor() + 20.days(),
    );
    let offsets: Vec<i64> = adm
        .iter()
        .map(|(dd, _)| (*dd - anchor()).get_days() as i64)
        .collect();
    assert_eq!(offsets, vec![14]);
    assert!(hrt_cycle_service::expand_schedule(
        Some(&json!([])),
        anchor(),
        anchor(),
        anchor() + 10.days()
    )
    .is_empty());
}

#[test]
fn validate_schedule_normalizes_and_rejects_bad_shapes() {
    assert!(hrt_cycle_service::validate_schedule(&json!([])).is_err());
    assert!(
        hrt_cycle_service::validate_schedule(&json!([{"dose": -5, "interval_days": 1}])).is_err()
    );
    assert!(hrt_cycle_service::validate_schedule(
        &json!([{"dose_start": 10, "dose_end": 20, "dose": 5}])
    )
    .is_err());
    assert!(hrt_cycle_service::validate_schedule(&json!([
        {"dose": 10, "interval_days": 1},
        {"dose": 20, "interval_days": 1}
    ]))
    .is_err());
    let normalized = hrt_cycle_service::validate_schedule(&json!([
        {"dose": 20, "interval_days": 1, "duration_days": 14, "evil": "<script>"}
    ]))
    .unwrap();
    assert_eq!(
        normalized[0],
        json!({"dose": 20.0, "interval_days": 1.0, "duration_days": 14})
    );
}

#[tokio::test]
async fn release_series_single_dose_decay() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let d0 = d(2026, 6, 1);
    let mut input = hrt_service::HrtDoseInput::new("testosterone_enanthate", d0);
    input.dose = Some(250.0);
    input.unit = Some("mg".to_string());
    hrt_service::log_dose(&mut conn, &input).await.unwrap();
    let series = hrt_cycle_service::release_series(&mut conn, d0, d0 + 9.days(), 1, false, None)
        .await
        .unwrap();
    assert!((series[0]["total_mg"].as_f64().unwrap() - 180.0).abs() < 0.5);
    assert!((series[9]["total_mg"].as_f64().unwrap() - 45.0).abs() < 0.5);
    assert!((series[0]["by_class"]["testosterone"].as_f64().unwrap() - 180.0).abs() < 0.5);
}

#[tokio::test]
async fn release_series_skips_non_mg_units() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let d0 = d(2026, 6, 1);
    let mut input = hrt_service::HrtDoseInput::new("somatropin", d0);
    input.dose = Some(4.0);
    hrt_service::log_dose(&mut conn, &input).await.unwrap();
    let series = hrt_cycle_service::release_series(&mut conn, d0, d0 + 3.days(), 1, false, None)
        .await
        .unwrap();
    assert!(series.iter().all(|p| p["total_mg"] == 0.0));
}

#[tokio::test]
async fn add_open_cycle_closes_previous_and_same_day_supersedes() {
    let (_db, mut conn) = common::setup().await;
    let c1 = hrt_cycle_service::add_cycle(&mut conn, "course", d(2026, 5, 1), None, None, None)
        .await
        .unwrap();
    let c2 = hrt_cycle_service::add_cycle(&mut conn, "course", d(2026, 6, 1), None, None, None)
        .await
        .unwrap();
    let cycles = hrt_cycle_service::list_cycles(&mut conn).await.unwrap();
    let c1_now = cycles.iter().find(|c| c.id == c1.id).unwrap();
    assert_eq!(c1_now.end_date, Some(d(2026, 5, 31)));
    assert!(c2.end_date.is_none());

    let today = today_local();
    let a = hrt_cycle_service::add_cycle(&mut conn, "course", today, None, None, None)
        .await
        .unwrap();
    let b = hrt_cycle_service::add_cycle(&mut conn, "course", today, None, None, None)
        .await
        .unwrap();
    let active = hrt_cycle_service::active_cycle(&mut conn, Some(today))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.id, b.id);
    let cycles = hrt_cycle_service::list_cycles(&mut conn).await.unwrap();
    let a_now = cycles.iter().find(|c| c.id == a.id).unwrap();
    assert_eq!(a_now.end_date, Some(today));
}

#[tokio::test]
async fn only_one_open_cycle_after_three_supersedes() {
    let (_db, mut conn) = common::setup().await;
    for _ in 0..3 {
        hrt_cycle_service::add_cycle(&mut conn, "course", today_local(), None, None, None)
            .await
            .unwrap();
    }
    let open = conn
        .query_all("SELECT * FROM hrt_cycles WHERE end_date IS NULL", vec![])
        .await
        .unwrap();
    assert_eq!(open.len(), 1);
}

#[tokio::test]
async fn switch_kind_via_new_cycle() {
    let (_db, mut conn) = common::setup().await;
    let today = today_local();
    hrt_cycle_service::add_cycle(&mut conn, "course", today, None, None, None)
        .await
        .unwrap();
    hrt_cycle_service::add_cycle(&mut conn, "pct", today, None, None, None)
        .await
        .unwrap();
    let active = hrt_cycle_service::active_cycle(&mut conn, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.kind, "pct");
}

#[tokio::test]
async fn lifecycle_delete_reveals_none_and_close_validation() {
    let (_db, mut conn) = common::setup().await;
    let today = today_local();
    let a = hrt_cycle_service::add_cycle(&mut conn, "course", today - 5.days(), None, None, None)
        .await
        .unwrap();
    let b = hrt_cycle_service::add_cycle(&mut conn, "course", today, None, None, None)
        .await
        .unwrap();
    assert!(hrt_cycle_service::delete_cycle(&mut conn, b.id)
        .await
        .unwrap());
    assert!(hrt_cycle_service::active_cycle(&mut conn, None)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        hrt_cycle_service::list_cycles(&mut conn)
            .await
            .unwrap()
            .iter()
            .find(|c| c.id == a.id)
            .unwrap()
            .end_date,
        Some(today - 1.day())
    );

    let c = hrt_cycle_service::add_cycle(&mut conn, "course", today, None, None, None)
        .await
        .unwrap();
    let err = hrt_cycle_service::close_cycle(&mut conn, c.id, today - 1.day())
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Validation(_)));
    let closed = hrt_cycle_service::close_cycle(&mut conn, c.id, today)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(closed.end_date, Some(today));
}

#[tokio::test]
async fn active_cycle_future_or_past_end_is_not_active() {
    let (_db, mut conn) = common::setup().await;
    hrt_cycle_service::add_cycle(
        &mut conn,
        "pct",
        today_local() - 30.days(),
        None,
        Some(today_local() - 1.day()),
        None,
    )
    .await
    .unwrap();
    assert!(hrt_cycle_service::active_cycle(&mut conn, None)
        .await
        .unwrap()
        .is_none());
    let (_db2, mut conn2) = common::setup().await;
    hrt_cycle_service::add_cycle(
        &mut conn2,
        "course",
        today_local() + 7.days(),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(hrt_cycle_service::active_cycle(&mut conn2, None)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn add_item_planned_and_delete_cascade() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let today = today_local();
    let cycle = hrt_cycle_service::add_cycle(&mut conn, "course", today, None, None, None)
        .await
        .unwrap();
    let item = hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle.id,
        "testosterone_enanthate",
        &json!([{"dose": 125, "interval_days": 3.5}]),
        None,
        0,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(item.compound_id.is_some());
    assert_eq!(item.unit, "mg");
    let planned =
        hrt_cycle_service::planned_administrations(&mut conn, today, today + 7.days(), None)
            .await
            .unwrap();
    assert!(planned.len() >= 2);
    assert_eq!(planned[0]["compound_key"], "testosterone_enanthate");

    let err = hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle.id,
        "oxandrolone",
        &json!([]),
        None,
        0,
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CoreError::Validation(_)));

    assert!(hrt_cycle_service::delete_cycle(&mut conn, cycle.id)
        .await
        .unwrap());
    let count = conn
        .query_one("SELECT COUNT(*) AS v FROM hrt_cycle_items", vec![])
        .await
        .unwrap()
        .unwrap()
        .int("v");
    assert_eq!(count, Some(0));
}

#[tokio::test]
async fn item_offset_delays_and_grids_anchored_at_offset() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let start = today_local();
    let cycle = hrt_cycle_service::add_cycle(&mut conn, "course", start, None, None, None)
        .await
        .unwrap();
    hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle.id,
        "stanozolol_oral",
        &json!([{"dose": 30, "interval_days": 1, "duration_days": 28}]),
        None,
        28,
        None,
    )
    .await
    .unwrap();
    let planned =
        hrt_cycle_service::planned_administrations(&mut conn, start, start + 60.days(), None)
            .await
            .unwrap();
    let offsets: Vec<i64> = planned
        .iter()
        .map(|p| (p["date"].as_str().unwrap().parse::<Date>().unwrap() - start).get_days() as i64)
        .collect();
    assert!(!offsets.is_empty());
    assert_eq!(*offsets.iter().min().unwrap(), 28);
    assert_eq!(*offsets.iter().max().unwrap(), 28 + 27);

    let cycle2 =
        hrt_cycle_service::add_cycle(&mut conn, "course", start + 1.day(), None, None, None)
            .await
            .unwrap();
    hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle2.id,
        "anastrozole",
        &json!([{"dose": 0.5, "interval_days": 2, "duration_days": 7}]),
        None,
        14,
        None,
    )
    .await
    .unwrap();
    let start2 = cycle2.start_date;
    let active = hrt_cycle_service::active_cycle(&mut conn, Some(start2))
        .await
        .unwrap()
        .unwrap();
    let planned3 = hrt_cycle_service::planned_administrations(
        &mut conn,
        start2,
        start2 + 30.days(),
        Some(&active),
    )
    .await
    .unwrap();
    let offsets3: Vec<i64> = planned3
        .iter()
        .map(|p| (p["date"].as_str().unwrap().parse::<Date>().unwrap() - start2).get_days() as i64)
        .collect();
    assert_eq!(offsets3, vec![14, 16, 18, 20]);
}

#[tokio::test]
async fn item_offset_negative_rejected_and_update_validates() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let today = today_local();
    let cycle = hrt_cycle_service::add_cycle(&mut conn, "course", today, None, None, None)
        .await
        .unwrap();
    let err = hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle.id,
        "oxandrolone",
        &json!([{"dose": 20, "interval_days": 1}]),
        None,
        -7,
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CoreError::Validation(_)));
    let item = hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle.id,
        "oxandrolone",
        &json!([{"dose": 20, "interval_days": 1}]),
        None,
        0,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let updated = hrt_cycle_service::update_cycle_item(
        &mut conn,
        item.id,
        Some(&json!([{"dose": 30, "interval_days": 1}])),
        None,
        Some(7),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(updated.schedule[0]["dose"], 30.0);
    assert_eq!(updated.start_offset_days, 7);
    assert!(
        hrt_cycle_service::update_cycle_item(&mut conn, 99999, None, None, None, None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        hrt_cycle_service::update_cycle_item(&mut conn, item.id, None, None, Some(-1), None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn resolve_active_includes_cycle_compound() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let cycle = hrt_cycle_service::add_cycle(&mut conn, "course", today_local(), None, None, None)
        .await
        .unwrap();
    hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle.id,
        "trenbolone_acetate",
        &json!([{"dose": 50, "interval_days": 2}]),
        None,
        0,
        None,
    )
    .await
    .unwrap();
    let items = hrt_service::resolve_active(&mut conn).await.unwrap();
    let tren = items
        .iter()
        .find(|i| i["compound_key"] == "trenbolone_acetate")
        .unwrap();
    assert_eq!(tren["compound_class"], "trenbolone");
}

#[tokio::test]
async fn item_offset_release_series_shifts() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let start = today_local();
    let cycle = hrt_cycle_service::add_cycle(&mut conn, "course", start, None, None, None)
        .await
        .unwrap();
    hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle.id,
        "testosterone_propionate",
        &json!([{"dose": 100, "interval_days": 2, "duration_days": 14}]),
        None,
        7,
        None,
    )
    .await
    .unwrap();
    let series =
        hrt_cycle_service::release_series(&mut conn, start, start + 10.days(), 1, true, None)
            .await
            .unwrap();
    let by_day: std::collections::BTreeMap<String, f64> = series
        .iter()
        .map(|p| {
            (
                p["date"].as_str().unwrap().to_string(),
                p["total_mg"].as_f64().unwrap(),
            )
        })
        .collect();
    let key0 = start.to_string();
    let key6 = (start + 6.days()).to_string();
    let key7 = (start + 7.days()).to_string();
    assert_eq!(by_day.get(&key0).copied(), Some(0.0));
    assert_eq!(by_day.get(&key6).copied(), Some(0.0));
    assert!(*by_day.get(&key7).unwrap() > 0.0);
}

#[tokio::test]
async fn add_cycle_rejects_unknown_kind() {
    let (_db, mut conn) = common::setup().await;
    let err = hrt_cycle_service::add_cycle(&mut conn, "blast", today_local(), None, None, None)
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Validation(ref msg) if msg.contains("kind")));
}

#[tokio::test]
async fn add_remove_readd_item() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let a = hrt_cycle_service::add_cycle(&mut conn, "course", today_local(), None, None, None)
        .await
        .unwrap();
    let it = hrt_cycle_service::add_cycle_item(
        &mut conn,
        a.id,
        "oxandrolone",
        &json!([{"dose": 20, "interval_days": 1}]),
        None,
        0,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(hrt_cycle_service::delete_cycle_item(&mut conn, it.id)
        .await
        .unwrap());
    let it2 = hrt_cycle_service::add_cycle_item(
        &mut conn,
        a.id,
        "oxandrolone",
        &json!([{"dose": 30, "interval_days": 1}]),
        None,
        0,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let cycles = hrt_cycle_service::list_cycles(&mut conn).await.unwrap();
    let refreshed = cycles.iter().find(|c| c.id == a.id).unwrap();
    assert_eq!(refreshed.items.len(), 1);
    assert_eq!(refreshed.items[0].id, it2.id);
}

#[tokio::test]
async fn cycle_progress_closed_cycle() {
    let (_db, mut conn) = common::setup().await;
    let start = d(2026, 6, 1);
    let cycle = hrt_cycle_service::add_cycle(&mut conn, "course", start, None, None, None)
        .await
        .unwrap();
    let closed = hrt_cycle_service::close_cycle(&mut conn, cycle.id, start + 13.days())
        .await
        .unwrap()
        .unwrap();
    let today = start + 6.days();
    let prog = hrt_service::cycle_progress_data(Some(&closed), today).unwrap();
    assert_eq!(prog.week, 1);
    assert_eq!(prog.weeks, Some(2));
    assert_eq!(prog.pct, Some(50));
    assert!(hrt_service::cycle_progress_data(None, today).is_none());
}
