mod common;

use jiff::civil::Date;
use vitals_core::errors::CoreError;
use vitals_therapy::glp1_service;
use vitals_therapy::hrt_catalog;
use vitals_therapy::hrt_service::{self, HrtDoseInput, HrtDosePatch};

fn d(y: i16, m: i8, day: i8) -> Date {
    jiff::civil::date(y, m, day)
}

#[tokio::test]
async fn glp1_dose_phase_validation_and_close_are_shared() {
    let (_db, mut conn) = common::setup().await;

    // Scalar validation lives in the service.
    let err = glp1_service::add_dose_phase(&mut conn, d(2026, 7, 1), "  ", 0.5, None, None)
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Validation(ref m) if m == "drug is required"));
    let err =
        glp1_service::add_dose_phase(&mut conn, d(2026, 7, 1), "semaglutide", 0.0, None, None)
            .await
            .unwrap_err();
    assert!(
        matches!(err, CoreError::Validation(ref m) if m == "dose_mg must be a positive number")
    );

    // end_date before start_date is rejected by both add and close.
    let err = glp1_service::add_dose_phase(
        &mut conn,
        d(2026, 7, 1),
        "semaglutide",
        0.25,
        Some(d(2026, 6, 30)),
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CoreError::Validation(ref m) if m.contains("2026-07-01")));

    let phase =
        glp1_service::add_dose_phase(&mut conn, d(2026, 8, 1), "semaglutide", 0.5, None, None)
            .await
            .unwrap();
    let err = glp1_service::close_dose_phase(&mut conn, Some(phase.id), d(2026, 7, 15))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CoreError::Validation(ref m) if m == "end_date is before the phase's start (2026-08-01)")
    );
    assert!(
        glp1_service::close_dose_phase(&mut conn, Some(9999), d(2026, 8, 1))
            .await
            .unwrap()
            .is_none()
    );

    let closed = glp1_service::close_dose_phase(&mut conn, Some(phase.id), d(2026, 8, 15))
        .await
        .unwrap()
        .expect("closed phase");
    assert_eq!(closed.id, phase.id);
    assert_eq!(closed.end_date, Some(d(2026, 8, 15)));
}

#[tokio::test]
async fn glp1_read_views_use_service_listings() {
    let (_db, mut conn) = common::setup().await;
    glp1_service::log_injection(
        &mut conn,
        &glp1_service::InjectionInput::new(d(2026, 6, 1), "semaglutide", 0.25),
    )
    .await
    .unwrap();
    glp1_service::log_injection(
        &mut conn,
        &glp1_service::InjectionInput::new(d(2026, 7, 1), "semaglutide", 0.5),
    )
    .await
    .unwrap();
    glp1_service::add_dose_phase(&mut conn, d(2026, 6, 1), "semaglutide", 0.25, None, None)
        .await
        .unwrap();
    glp1_service::add_dose_phase(&mut conn, d(2026, 7, 1), "semaglutide", 0.5, None, None)
        .await
        .unwrap();
    glp1_service::log_side_effect(&mut conn, d(2026, 6, 2), "nausea", 2, None)
        .await
        .unwrap();
    glp1_service::log_side_effect(&mut conn, d(2026, 7, 2), "nausea", 3, None)
        .await
        .unwrap();

    let july = glp1_service::list_injections_range(
        &mut conn,
        Some(d(2026, 7, 1)),
        Some(d(2026, 7, 31)),
        10,
    )
    .await
    .unwrap();
    assert_eq!(july.len(), 1);
    assert_eq!(july[0].date, d(2026, 7, 1));
    assert_eq!(
        glp1_service::list_injections_range(&mut conn, None, None, 1)
            .await
            .unwrap()
            .len(),
        1
    );

    let phases = glp1_service::list_dose_phases_desc(&mut conn)
        .await
        .unwrap();
    assert_eq!(phases.len(), 2);
    assert_eq!(phases[0].start_date, d(2026, 7, 1));

    let effects = glp1_service::list_side_effects_range(&mut conn, Some(d(2026, 7, 1)), None, 10)
        .await
        .unwrap();
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].date, d(2026, 7, 2));
}

#[tokio::test]
async fn hrt_dose_patch_recomputes_mg_from_new_volume_or_concentration() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();

    let mut input = HrtDoseInput::new("testosterone_enanthate", d(2026, 6, 1));
    input.dose = Some(250.0);
    input.unit = Some("mg".to_string());
    input.volume_ml = Some(1.0);
    input.note = Some("initial".to_string());
    let row = hrt_service::log_dose(&mut conn, &input).await.unwrap();
    assert_eq!(row.dose, 250.0);

    // A new volume without dose recomputes mg from the stored/catalog conc.
    let patch = HrtDosePatch {
        volume_ml: Some(Some(0.5)),
        ..Default::default()
    };
    let updated = hrt_service::update_dose_patch(&mut conn, row.id, &patch)
        .await
        .unwrap()
        .expect("updated");
    assert!((updated.dose - 125.0).abs() < 1e-9, "dose {}", updated.dose);
    assert_eq!(updated.volume_ml, Some(0.5));
    assert_eq!(updated.note.as_deref(), Some("initial"));

    // Explicit dose wins over a simultaneous volume change.
    let patch = HrtDosePatch {
        dose: Some(200.0),
        volume_ml: Some(Some(0.8)),
        ..Default::default()
    };
    let updated = hrt_service::update_dose_patch(&mut conn, row.id, &patch)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.dose, 200.0);
    assert_eq!(updated.volume_ml, Some(0.8));

    // New concentration without dose recomputes from the stored volume.
    let patch = HrtDosePatch {
        concentration_mg_ml: Some(Some(100.0)),
        ..Default::default()
    };
    let updated = hrt_service::update_dose_patch(&mut conn, row.id, &patch)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.dose, 80.0);
    assert_eq!(updated.concentration_mg_ml, Some(100.0));
    assert_eq!(updated.volume_ml, Some(0.8));

    // Clearing a nullable field with Some(None) keeps the rest intact.
    let patch = HrtDosePatch {
        note: Some(None),
        ..Default::default()
    };
    let updated = hrt_service::update_dose_patch(&mut conn, row.id, &patch)
        .await
        .unwrap()
        .unwrap();
    assert!(updated.note.is_none());
    assert_eq!(updated.dose, 80.0);
}
