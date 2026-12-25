use serde_json::json;
use vitals_core::db::{upsert_setting, Db};
use vitals_core::migrate::migrate;
use vitals_settings::weight_phase::{self, WeightPhase};

#[tokio::test]
async fn phase_defaults_to_goal_and_round_trips() {
    let db = Db::connect_memory().await.unwrap();
    migrate(&db).await.unwrap();
    let mut conn = db.acquire().await.unwrap();
    assert_eq!(
        weight_phase::get(&mut conn).await.unwrap(),
        WeightPhase::Goal
    );

    let phase = WeightPhase::new("maintain", Some(70.0), Some(71.0)).unwrap();
    weight_phase::set(&mut conn, &phase).await.unwrap();
    assert_eq!(weight_phase::get(&mut conn).await.unwrap(), phase);

    weight_phase::set(&mut conn, &WeightPhase::Goal)
        .await
        .unwrap();
    assert_eq!(
        weight_phase::get(&mut conn).await.unwrap(),
        WeightPhase::Goal
    );

    let broken = json!({"mode": "maintain", "min_kg": 71});
    upsert_setting(&mut conn, weight_phase::SETTINGS_KEY, &broken)
        .await
        .unwrap();
    assert_eq!(
        weight_phase::get(&mut conn).await.unwrap(),
        WeightPhase::Goal
    );
}

#[test]
fn corridor_is_validated_and_places_a_weight() {
    for (mode, lo, hi) in [
        ("maintain", None, Some(71.0)),
        ("maintain", Some(71.0), Some(70.0)),
        ("maintain", Some(70.0), Some(70.0)),
        ("maintain", Some(1.0), Some(70.0)),
        ("maintain", Some(f64::NAN), Some(70.0)),
        ("bulk", None, None),
    ] {
        assert!(
            WeightPhase::new(mode, lo, hi).is_err(),
            "{mode} {lo:?} {hi:?}"
        );
    }
    let phase = WeightPhase::new("maintain", Some(70.0), Some(71.0)).unwrap();
    assert_eq!(phase.status(69.9), Some("below"));
    assert_eq!(phase.status(70.0), Some("in"));
    assert_eq!(phase.status(71.0), Some("in"));
    assert_eq!(phase.status(71.1), Some("above"));
    assert_eq!(WeightPhase::Goal.status(70.0), None);
}
