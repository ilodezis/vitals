mod common;

use jiff::civil::Date;
use jiff::ToSpan;
use vitals_core::errors::CoreError;
use vitals_core::DbRowHelpers;
use vitals_settings::weight_phase::{self, WeightPhase};
use vitals_therapy::glp1_service::{
    self, InjectionInput, PLATEAU_ALERT_KEY, PLATEAU_SLOPE_THRESHOLD,
};

fn d(y: i16, m: i8, day: i8) -> Date {
    jiff::civil::date(y, m, day)
}

#[tokio::test]
async fn log_and_list_injection() {
    let (_db, mut conn) = common::setup().await;
    let mut input = InjectionInput::new(d(2026, 6, 1), "semaglutide", 0.25);
    input.site = Some("abdomen_left".to_string());
    let inj = glp1_service::log_injection(&mut conn, &input)
        .await
        .unwrap();
    assert!(inj.id > 0);
    let rows = glp1_service::list_injections(&mut conn).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].drug, "semaglutide");
    let last = glp1_service::last_injection(&mut conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(last.site.as_deref(), Some("abdomen_left"));
}

#[tokio::test]
async fn site_frequency_counts_by_site() {
    let (_db, mut conn) = common::setup().await;
    for (week, site) in [
        Some("abdomen_left"),
        Some("abdomen_left"),
        Some("thigh_right"),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        let on_date = d(2026, 6, 1) + (week as i64 * 7).days();
        let mut input = InjectionInput::new(on_date, "semaglutide", 0.25);
        input.site = site.map(str::to_string);
        glp1_service::log_injection(&mut conn, &input)
            .await
            .unwrap();
    }
    let rows = glp1_service::list_injections(&mut conn).await.unwrap();
    let counts = glp1_service::site_frequency(&rows);
    assert_eq!(counts.get("abdomen_left"), Some(&2));
    assert_eq!(counts.get("thigh_right"), Some(&1));
    assert_eq!(counts.len(), 2);
    assert!(glp1_service::site_frequency(&[]).is_empty());
}

#[tokio::test]
async fn update_and_delete_injection() {
    let (_db, mut conn) = common::setup().await;
    let inj = glp1_service::log_injection(
        &mut conn,
        &InjectionInput::new(d(2026, 6, 1), "semaglutide", 0.25),
    )
    .await
    .unwrap();
    let mut update = InjectionInput::new(d(2026, 6, 2), "tirzepatide", 2.5);
    let updated = glp1_service::update_injection(&mut conn, inj.id, &update)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.drug, "tirzepatide");
    assert_eq!(updated.dose_mg, 2.5);
    update.note = Some("moved".to_string());
    let _ = glp1_service::update_injection(&mut conn, inj.id, &update)
        .await
        .unwrap();
    assert!(glp1_service::delete_injection(&mut conn, inj.id)
        .await
        .unwrap());
    assert!(glp1_service::list_injections(&mut conn)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn injection_coordinates_round_and_validation() {
    let (_db, mut conn) = common::setup().await;
    let mut input = InjectionInput::new(d(2026, 6, 1), "tirzepatide", 5.0);
    input.site = Some("abdomen_left".to_string());
    input.site_x = Some(0.31234);
    input.site_y = Some(0.67891);
    let inj = glp1_service::log_injection(&mut conn, &input)
        .await
        .unwrap();
    assert_eq!(inj.site_x, Some(0.3123));
    assert_eq!(inj.site_y, Some(0.6789));

    for (site, x, y) in [
        (Some("abdomen_left"), Some(0.3), None),
        (Some("abdomen_left"), None, Some(0.3)),
        (Some("abdomen_left"), Some(1.2), Some(0.5)),
        (Some("abdomen_left"), Some(-0.1), Some(0.5)),
        (None, Some(0.3), Some(0.5)),
    ] {
        let mut bad = InjectionInput::new(d(2026, 6, 2), "tirzepatide", 5.0);
        bad.site = site.map(str::to_string);
        bad.site_x = x;
        bad.site_y = y;
        let err = glp1_service::log_injection(&mut conn, &bad)
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::Validation(_)));
    }
}

#[tokio::test]
async fn open_phase_closes_previous() {
    let (_db, mut conn) = common::setup().await;
    let p1 =
        glp1_service::add_dose_phase(&mut conn, d(2026, 5, 1), "semaglutide", 0.25, None, None)
            .await
            .unwrap();
    assert!(p1.end_date.is_none());
    let p2 = glp1_service::add_dose_phase(&mut conn, d(2026, 6, 1), "semaglutide", 0.5, None, None)
        .await
        .unwrap();
    let p1 = glp1_service::list_dose_phases(&mut conn)
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.id == p1.id)
        .unwrap();
    assert_eq!(p1.end_date, Some(d(2026, 5, 31)));
    assert!(p2.end_date.is_none());
    let active = glp1_service::active_dose_phase(&mut conn, Some(d(2026, 6, 15)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.id, p2.id);
    assert_eq!(active.dose_mg, 0.5);
}

#[tokio::test]
async fn dose_phase_overlays_and_resolver() {
    let (_db, mut conn) = common::setup().await;
    glp1_service::add_dose_phase(
        &mut conn,
        d(2026, 5, 1),
        "semaglutide",
        0.25,
        Some(d(2026, 5, 31)),
        None,
    )
    .await
    .unwrap();
    let overlays = glp1_service::dose_phase_overlays(&mut conn).await.unwrap();
    assert_eq!(overlays[0]["start"], "2026-05-01");
    assert_eq!(overlays[0]["end"], "2026-05-31");
    assert!(overlays[0]["label"].as_str().unwrap().contains("0.25"));
}

#[tokio::test]
async fn resolve_active_returns_current_phase() {
    let (_db, mut conn) = common::setup().await;
    glp1_service::add_dose_phase(
        &mut conn,
        vitals_core::timeutils::today_local() - 5.days(),
        "semaglutide",
        0.5,
        None,
        None,
    )
    .await
    .unwrap();
    let active = glp1_service::resolve_active(&mut conn).await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0]["drug"], "semaglutide");
    assert_eq!(active[0]["active"], true);
}

#[tokio::test]
async fn side_effect_crud() {
    let (_db, mut conn) = common::setup().await;
    let se = glp1_service::log_side_effect(&mut conn, d(2026, 6, 1), "Тошнота", 3, None)
        .await
        .unwrap();
    let rows = glp1_service::list_side_effects(&mut conn).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].severity, 3);
    let err = glp1_service::log_side_effect(&mut conn, d(2026, 6, 1), " ", 3, None)
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Validation(_)));
    let err = glp1_service::log_side_effect(&mut conn, d(2026, 6, 1), "nausea", 9, None)
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Validation(_)));
    assert!(matches!(
        glp1_service::validate_injection("semaglutide", Some(f64::NAN), None, None, None),
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        glp1_service::validate_injection("semaglutide", Some(f64::INFINITY), None, None, None),
        Err(CoreError::Validation(_))
    ));
    assert!(glp1_service::delete_side_effect(&mut conn, se.id)
        .await
        .unwrap());
    assert!(glp1_service::list_side_effects(&mut conn)
        .await
        .unwrap()
        .is_empty());
}

async fn seed_phase_and_weights(
    conn: &mut vitals_core::db::Conn,
    weights_by_offset: &[(i64, f64)],
    start: Date,
) {
    glp1_service::add_dose_phase(conn, start, "semaglutide", 0.5, None, None)
        .await
        .unwrap();
    for (offset, kg) in weights_by_offset {
        common::log_weight(conn, start + (*offset).days(), *kg).await;
    }
}

#[tokio::test]
async fn no_plateau_before_min_days() {
    let (_db, mut conn) = common::setup().await;
    let start = d(2026, 5, 1);
    seed_phase_and_weights(&mut conn, &[(0, 88.0), (5, 88.0)], start).await;
    let result = glp1_service::evaluate_plateau(&mut conn, Some(start + 5.days()))
        .await
        .unwrap();
    assert!(result.is_none());
}

#[tokio::test]
async fn plateau_detected_when_flat() {
    let (_db, mut conn) = common::setup().await;
    let start = d(2026, 5, 1);
    seed_phase_and_weights(
        &mut conn,
        &[(0, 88.0), (7, 88.05), (14, 87.95), (18, 88.0)],
        start,
    )
    .await;
    let result = glp1_service::evaluate_plateau(&mut conn, Some(start + 18.days()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result["drug"], "semaglutide");
    assert_eq!(result["days_on_dose"], 18);
    assert!(result["slope_per_week"].as_f64().unwrap() >= PLATEAU_SLOPE_THRESHOLD);
}

#[tokio::test]
async fn no_plateau_when_losing() {
    let (_db, mut conn) = common::setup().await;
    let start = d(2026, 5, 1);
    seed_phase_and_weights(
        &mut conn,
        &[(0, 90.0), (7, 88.5), (14, 87.0), (18, 86.0)],
        start,
    )
    .await;
    let result = glp1_service::evaluate_plateau(&mut conn, Some(start + 18.days()))
        .await
        .unwrap();
    assert!(result.is_none());
}

#[tokio::test]
async fn plateau_judged_on_recent_window_not_whole_phase() {
    let (_db, mut conn) = common::setup().await;
    let start = d(2026, 5, 24);
    let today = start + 180.days();
    let mut weights: Vec<(i64, f64)> = (0..127)
        .step_by(7)
        .map(|off| (off as i64, 110.0 - (off as f64) / 7.0))
        .collect();
    for off in [140i64, 147, 154, 161, 168, 175, 180] {
        weights.push((off, 92.0));
    }
    seed_phase_and_weights(&mut conn, &weights, start).await;
    let result = glp1_service::evaluate_plateau(&mut conn, Some(today))
        .await
        .unwrap()
        .unwrap();
    assert!(result["slope_per_week"].as_f64().unwrap() >= PLATEAU_SLOPE_THRESHOLD);
    assert_eq!(result["days_on_dose"], 180);
    assert_eq!(result["window_start"], "2026-10-24");
    assert_eq!(result["weigh_ins"], 5);
    assert_eq!(result["window_days"], 28);
}

#[tokio::test]
async fn steady_loss_in_recent_window_is_not_a_plateau() {
    let (_db, mut conn) = common::setup().await;
    let start = d(2026, 5, 24);
    let today = start + 180.days();
    let weights: Vec<(i64, f64)> = (0..=180)
        .step_by(7)
        .map(|off| (off as i64, 110.0 - (off as f64) * 0.07))
        .collect();
    seed_phase_and_weights(&mut conn, &weights, start).await;
    let result = glp1_service::evaluate_plateau(&mut conn, Some(today))
        .await
        .unwrap();
    assert!(result.is_none());
}

#[tokio::test]
async fn plateau_needs_two_weigh_ins_inside_window() {
    let (_db, mut conn) = common::setup().await;
    let start = d(2026, 5, 24);
    let today = start + 180.days();
    let mut weights: Vec<(i64, f64)> = (0..150)
        .step_by(7)
        .map(|off| (off as i64, 110.0 - (off as f64) * 0.07))
        .collect();
    weights.push((170, 92.0));
    seed_phase_and_weights(&mut conn, &weights, start).await;
    let result = glp1_service::evaluate_plateau(&mut conn, Some(today))
        .await
        .unwrap();
    assert!(result.is_none());
}

#[tokio::test]
async fn three_weigh_ins_are_not_enough_for_a_plateau() {
    let (_db, mut conn) = common::setup().await;
    let start = d(2026, 5, 1);
    seed_phase_and_weights(&mut conn, &[(4, 88.0), (11, 88.4), (16, 88.1)], start).await;
    let today = start + 19.days();
    assert!(glp1_service::evaluate_plateau(&mut conn, Some(today))
        .await
        .unwrap()
        .is_none());

    // A fourth reading is enough once the readings cover two weeks.
    common::log_weight(&mut conn, start + 19.days(), 88.2).await;
    assert!(glp1_service::evaluate_plateau(&mut conn, Some(today))
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn holding_the_weight_on_purpose_is_not_a_plateau() {
    let (_db, mut conn) = common::setup().await;
    let start = d(2026, 5, 1);
    seed_phase_and_weights(
        &mut conn,
        &[(0, 88.0), (7, 88.0), (14, 88.0), (18, 88.0)],
        start,
    )
    .await;
    let today = start + 18.days();
    assert!(glp1_service::refresh_plateau_alert(&mut conn, Some(today))
        .await
        .unwrap()
        .is_some());

    let hold = WeightPhase::new("maintain", Some(87.0), Some(89.0)).unwrap();
    weight_phase::set(&mut conn, &hold).await.unwrap();
    glp1_service::refresh_plateau_alert(&mut conn, Some(today))
        .await
        .unwrap();
    let active = vitals_core::alerts_service::list_active(&mut conn, Some("glp1"))
        .await
        .unwrap();
    assert!(active.is_empty());
}

#[tokio::test]
async fn refresh_plateau_raises_and_resolves() {
    let (_db, mut conn) = common::setup().await;
    let start = d(2026, 5, 1);
    seed_phase_and_weights(
        &mut conn,
        &[(0, 88.0), (7, 88.0), (14, 88.0), (18, 88.0)],
        start,
    )
    .await;
    let today = start + 18.days();
    let alert = glp1_service::refresh_plateau_alert(&mut conn, Some(today))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(alert.str("severity").as_deref(), Some("note"));
    assert!(!vitals_core::alerts_service::is_blocking("note"));
    let active = vitals_core::alerts_service::list_active(&mut conn, Some("glp1"))
        .await
        .unwrap();
    assert!(active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(PLATEAU_ALERT_KEY)));

    common::log_weight(&mut conn, today, 84.0).await;
    glp1_service::refresh_plateau_alert(&mut conn, Some(today))
        .await
        .unwrap();
    let active = vitals_core::alerts_service::list_active(&mut conn, Some("glp1"))
        .await
        .unwrap();
    assert!(!active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(PLATEAU_ALERT_KEY)));
}

#[tokio::test]
async fn collect_cycle_overdue_when_last_injection_over_seven_days_ago() {
    let (_db, mut conn) = common::setup().await;
    let today = d(2026, 6, 15);
    let mut input = InjectionInput::new(today - 10.days(), "semaglutide", 0.5);
    input.note = None;
    glp1_service::log_injection(&mut conn, &input)
        .await
        .unwrap();
    let data = glp1_service::collect(&mut conn, Some(today)).await.unwrap();
    assert_eq!(data["cycle"]["daysToNext"], -3);
    assert_eq!(data["cycle"]["overdue"], true);
}

#[tokio::test]
async fn log_rejects_nonpositive_dose_and_unknown_site() {
    let (_db, mut conn) = common::setup().await;
    let mut bad = InjectionInput::new(d(2026, 6, 1), "semaglutide", 0.0);
    assert!(matches!(
        glp1_service::log_injection(&mut conn, &bad)
            .await
            .unwrap_err(),
        CoreError::Validation(_)
    ));
    bad.dose_mg = -5.0;
    assert!(matches!(
        glp1_service::log_injection(&mut conn, &bad)
            .await
            .unwrap_err(),
        CoreError::Validation(_)
    ));
    let mut ear = InjectionInput::new(d(2026, 6, 1), "semaglutide", 0.25);
    ear.site = Some("left_earlobe".to_string());
    assert!(matches!(
        glp1_service::log_injection(&mut conn, &ear)
            .await
            .unwrap_err(),
        CoreError::Validation(_)
    ));
}

#[tokio::test]
async fn collect_full_payload_with_active_phase() {
    let (_db, mut conn) = common::setup().await;
    let start = d(2026, 6, 1);
    let today = d(2026, 6, 20);
    glp1_service::add_dose_phase(&mut conn, start, "semaglutide", 0.5, None, None)
        .await
        .unwrap();
    common::log_weight(&mut conn, start, 80.0).await;
    common::log_weight(&mut conn, d(2026, 6, 10), 79.0).await;
    common::log_weight(&mut conn, today, 78.0).await;
    let mut inj = InjectionInput::new(d(2026, 6, 15), "semaglutide", 0.5);
    inj.site = Some("arm_left".to_string());
    inj.site_x = Some(0.25);
    inj.site_y = Some(0.5);
    glp1_service::log_injection(&mut conn, &inj).await.unwrap();
    glp1_service::log_side_effect(&mut conn, d(2026, 6, 16), "nausea", 2, Some("morning"))
        .await
        .unwrap();

    let prev = vitals_core::i18n::current_lang();
    vitals_core::i18n::set_current_lang("en");
    let data = glp1_service::collect(&mut conn, Some(today)).await.unwrap();
    vitals_core::i18n::set_current_lang(&prev);

    assert_eq!(data["drug"], "semaglutide");
    assert_eq!(data["doseMg"], 0.5);
    assert_eq!(data["sinceIso"], "2026-06-01");
    assert_eq!(data["dayOnDose"], 20);
    assert_eq!(data["deltaOnDoseKg"], -2.0);
    assert_eq!(data["cycle"]["lastIso"], "2026-06-15");
    assert_eq!(data["cycle"]["nextIso"], "2026-06-22");
    assert_eq!(data["cycle"]["daysToNext"], 2);
    assert_eq!(data["cycle"]["overdue"], false);
    assert_eq!(data["cycle"]["unscheduled"], false);
    assert_eq!(data["dosePhases"][0]["fromIso"], "2026-06-01");
    assert_eq!(data["dosePhases"][0]["toIso"], "2026-06-20");
    assert_eq!(data["dosePhases"][0]["open"], true);
    assert_eq!(data["trend"].as_array().unwrap().len(), 3);
    assert_eq!(data["trend"][2]["kg"], 78.0);
    assert_eq!(data["siteLabels"]["shoulder_left"], "Shoulder L");
    assert_eq!(data["injections"][0]["site"], "shoulder_left");
    assert_eq!(data["injections"][0]["siteX"], 0.25);
    assert_eq!(data["sideEffects"][0]["name"], "nausea");
    assert_eq!(data["sideEffects"][0]["severity"], 2);
}

#[tokio::test]
async fn plateau_alert_message_formats_and_respects_dismissal() {
    let (_db, mut conn) = common::setup().await;
    let today = vitals_core::timeutils::today_local();
    let start = today - 20.days();
    seed_phase_and_weights(
        &mut conn,
        &[(0, 88.0), (7, 88.0), (14, 88.0), (20, 88.0)],
        start,
    )
    .await;
    let prev = vitals_core::i18n::current_lang();
    vitals_core::i18n::set_current_lang("ru");
    let alert = glp1_service::refresh_plateau_alert(&mut conn, Some(today))
        .await
        .unwrap()
        .unwrap();
    let msg = vitals_core::db::DbRowHelpers::str(&alert, "message").unwrap();
    assert!(
        msg.contains("Плато на semaglutide 0.5 мг: 21 дн."),
        "msg={msg}"
    );
    assert!(msg.contains("+0.00 кг/нед"), "msg={msg}");
    assert!(!msg.contains('{'), "msg={msg}");

    // Dismiss (resolve) today -> not raised again today.
    vitals_core::alerts_service::resolve_by_key(&mut conn, PLATEAU_ALERT_KEY, "")
        .await
        .unwrap();
    let again = glp1_service::refresh_plateau_alert(&mut conn, Some(today))
        .await
        .unwrap();
    assert!(again.is_none());
    let active = vitals_core::alerts_service::list_active(&mut conn, Some("glp1"))
        .await
        .unwrap();
    assert!(active.is_empty());
    vitals_core::i18n::set_current_lang(&prev);
}

#[tokio::test]
async fn update_injection_runs_conflict_engine() {
    let (_db, mut conn) = common::setup().await;
    let inj = glp1_service::log_injection(
        &mut conn,
        &InjectionInput::new(d(2026, 6, 1), "semaglutide", 0.25),
    )
    .await
    .unwrap();
    common::add_conflict_rule(&mut conn, "glp1", "block", "test block").await;
    let err = glp1_service::update_injection(
        &mut conn,
        inj.id,
        &InjectionInput::new(d(2026, 6, 2), "tirzepatide", 2.5),
    )
    .await
    .unwrap_err();
    assert!(err.is_conflict());
}

#[tokio::test]
async fn second_injection_on_a_date_needs_an_override() {
    let (_db, mut conn) = common::setup().await;
    let mut input = InjectionInput::new(d(2026, 6, 1), "tirzepatide", 12.5);
    let first = glp1_service::log_injection(&mut conn, &input)
        .await
        .unwrap();
    // The other client may spell the drug by its brand name.
    input.drug = "Mounjaro".to_string();
    match glp1_service::log_injection(&mut conn, &input).await {
        Err(CoreError::ConflictBlocked { violations, .. }) => {
            assert_eq!(violations[0].rule_type, "duplicate");
            assert_eq!(violations[0].params["injection_id"], first.id);
        }
        other => panic!("expected a conflict, got {other:?}"),
    }
    input.override_ = true;
    glp1_service::log_injection(&mut conn, &input)
        .await
        .unwrap();
    assert_eq!(
        glp1_service::list_injections(&mut conn)
            .await
            .unwrap()
            .len(),
        2
    );
}
