mod common;

use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::Value;
use vitals_core::errors::CoreError;
use vitals_therapy::hrt_catalog;
use vitals_therapy::hrt_cycle_service;
use vitals_therapy::hrt_service::{self, HrtDoseInput};
use vitals_therapy::hrt_template_service;

fn d(y: i16, m: i8, day: i8) -> Date {
    jiff::civil::date(y, m, day)
}

fn dose_input(key: &str, date: Date, dose: f64, unit: &str) -> HrtDoseInput {
    let mut input = HrtDoseInput::new(key, date);
    input.dose = Some(dose);
    input.unit = Some(unit.to_string());
    input
}

#[tokio::test]
async fn sync_catalog_is_idempotent() {
    let (_db, mut conn) = common::setup().await;
    let r1 = hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    assert_eq!(r1.inserted, r1.total);
    assert!(r1.total > 0);
    assert_eq!(r1.updated, 0);
    let r2 = hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    assert_eq!(r2.inserted, 0);
    assert_eq!(r2.updated, r2.total);
    assert_eq!(r2.total, r1.total);
    let compounds = hrt_service::list_compounds(&mut conn, true, None)
        .await
        .unwrap();
    assert_eq!(compounds.len() as i64, r1.total);
    assert_eq!(r1.total, 73);
}

#[tokio::test]
async fn sync_catalog_loads_blend_components() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let sust = hrt_service::get_compound(&mut conn, "sustanon_250")
        .await
        .unwrap()
        .unwrap();
    let mut esters: Vec<(String, f64)> = sust
        .components
        .iter()
        .map(|c| (c.ester.clone(), c.mg))
        .collect();
    esters.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        esters,
        vec![
            ("decanoate".to_string(), 100.0),
            ("isocaproate".to_string(), 60.0),
            ("phenylpropionate".to_string(), 60.0),
            ("propionate".to_string(), 30.0),
        ]
    );
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let sust2 = hrt_service::get_compound(&mut conn, "sustanon_250")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sust2.components.len(), 4);
}

#[tokio::test]
async fn log_dose_direct_amount() {
    let (_db, mut conn) = common::setup().await;
    let row = hrt_service::log_dose(
        &mut conn,
        &dose_input("testosterone_enanthate", d(2026, 6, 1), 250.0, "mg"),
    )
    .await
    .unwrap();
    assert!(row.id > 0);
    assert_eq!(row.dose, 250.0);
    assert_eq!(row.unit, "mg");
    assert_eq!(row.compound_key, "testosterone_enanthate");
}

#[tokio::test]
async fn log_dose_computes_mg_from_volume_and_catalog_conc() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let mut input = HrtDoseInput::new("testosterone_enanthate", d(2026, 6, 1));
    input.volume_ml = Some(1.0);
    let row = hrt_service::log_dose(&mut conn, &input).await.unwrap();
    assert!((row.dose - 250.0).abs() < 1e-9);
    assert_eq!(row.unit, "mg");
    assert!(row.compound_id.is_some());
}

#[tokio::test]
async fn measured_concentration_overrides_catalog() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let mut input = HrtDoseInput::new("testosterone_enanthate", d(2026, 6, 1));
    input.volume_ml = Some(1.0);
    input.concentration_mg_ml = Some(200.0);
    input.brand = Some("Pharmacom".to_string());
    input.lab = Some("UGL".to_string());
    input.batch = Some("A123".to_string());
    let row = hrt_service::log_dose(&mut conn, &input).await.unwrap();
    assert!((row.dose - 200.0).abs() < 1e-9);
    assert_eq!(row.brand.as_deref(), Some("Pharmacom"));
    assert_eq!(row.lab.as_deref(), Some("UGL"));
    assert_eq!(row.batch.as_deref(), Some("A123"));
}

#[tokio::test]
async fn log_dose_without_amount_or_volume_raises() {
    let (_db, mut conn) = common::setup().await;
    let err = hrt_service::log_dose(
        &mut conn,
        &HrtDoseInput::new("testosterone_enanthate", d(2026, 6, 1)),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CoreError::Validation(_)));
}

#[tokio::test]
async fn log_dose_rejects_unknown_site_and_non_positive() {
    let (_db, mut conn) = common::setup().await;
    let mut bad = dose_input("testosterone_enanthate", d(2026, 6, 1), 250.0, "mg");
    bad.site = Some("left_earlobe".to_string());
    assert!(hrt_service::log_dose(&mut conn, &bad).await.is_err());
    let zero = dose_input("oxandrolone", d(2026, 6, 1), 0.0, "mg");
    assert!(hrt_service::log_dose(&mut conn, &zero).await.is_err());
}

#[tokio::test]
async fn update_and_delete_dose() {
    let (_db, mut conn) = common::setup().await;
    let row = hrt_service::log_dose(
        &mut conn,
        &dose_input("oxandrolone", d(2026, 6, 1), 20.0, "mg"),
    )
    .await
    .unwrap();
    let updated = hrt_service::update_dose(
        &mut conn,
        row.id,
        &dose_input("oxandrolone", d(2026, 6, 2), 30.0, "mg"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(updated.dose, 30.0);
    assert_eq!(updated.date, d(2026, 6, 2));
    assert!(hrt_service::delete_dose(&mut conn, row.id).await.unwrap());
    assert!(!hrt_service::delete_dose(&mut conn, row.id).await.unwrap());
}

#[tokio::test]
async fn side_effect_severity_bounds_and_crud() {
    let (_db, mut conn) = common::setup().await;
    let ok = hrt_service::log_side_effect(&mut conn, d(2026, 6, 1), "acne", 3, None)
        .await
        .unwrap();
    assert!(ok.id > 0);
    let err = hrt_service::log_side_effect(&mut conn, d(2026, 6, 1), "acne", 9, None)
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Validation(_)));
    assert!(matches!(
        hrt_service::resolve_amount(Some(f64::NAN), Some("mg"), None, None, None),
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        hrt_service::resolve_amount(Some(f64::INFINITY), Some("mg"), None, None, None),
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        hrt_service::resolve_amount(None, None, Some(f64::INFINITY), Some(200.0), None),
        Err(CoreError::Validation(_))
    ));
    assert_eq!(
        hrt_service::list_side_effects(&mut conn)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(hrt_service::delete_side_effect(&mut conn, ok.id)
        .await
        .unwrap());
    assert!(hrt_service::list_side_effects(&mut conn)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn resolve_active_returns_recent_compound_class() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    hrt_service::log_dose(
        &mut conn,
        &dose_input(
            "oxandrolone",
            vitals_core::timeutils::today_local(),
            20.0,
            "mg",
        ),
    )
    .await
    .unwrap();
    let items = hrt_service::resolve_active(&mut conn).await.unwrap();
    let oxa = items
        .iter()
        .find(|i| i["compound_key"] == "oxandrolone")
        .unwrap();
    assert_eq!(oxa["compound_class"], "oral_aas");
    assert_eq!(oxa["active"], true);
}

#[tokio::test]
async fn resolve_active_ignores_old_doses_and_dedupes() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    hrt_service::log_dose(
        &mut conn,
        &dose_input("oxandrolone", d(2020, 1, 1), 20.0, "mg"),
    )
    .await
    .unwrap();
    assert!(hrt_service::resolve_active(&mut conn)
        .await
        .unwrap()
        .is_empty());

    for _ in 0..3 {
        hrt_service::log_dose(
            &mut conn,
            &dose_input(
                "oxandrolone",
                vitals_core::timeutils::today_local(),
                20.0,
                "mg",
            ),
        )
        .await
        .unwrap();
    }
    let items = hrt_service::resolve_active(&mut conn).await.unwrap();
    let oxa: Vec<_> = items
        .iter()
        .filter(|i| i["compound_key"] == "oxandrolone")
        .collect();
    assert_eq!(oxa.len(), 1);
}

#[tokio::test]
async fn catalog_validation_rules() {
    let good: Value = serde_saphyr::from_str(
        "name: X\ncompound_class: testosterone\nroute: intramuscular\nhalf_life_hours: 100\nactive_fraction: 0.7\naromatizes: partial\n",
    )
    .unwrap();
    assert!(hrt_catalog::validate_entry("x", &good).is_ok());

    let bad_class: Value = serde_saphyr::from_str(
        "name: X\ncompound_class: bogus\nroute: intramuscular\nhalf_life_hours: 100\nactive_fraction: 0.7\n",
    )
    .unwrap();
    assert!(hrt_catalog::validate_entry("x", &bad_class).is_err());

    let bad_route: Value = serde_saphyr::from_str(
        "name: X\ncompound_class: testosterone\nroute: snorted\nhalf_life_hours: 100\nactive_fraction: 0.7\n",
    )
    .unwrap();
    assert!(hrt_catalog::validate_entry("x", &bad_route).is_err());

    let bad_unit: Value = serde_saphyr::from_str(
        "name: X\ncompound_class: testosterone\nroute: intramuscular\ndose_unit: teaspoon\nhalf_life_hours: 100\nactive_fraction: 0.7\n",
    )
    .unwrap();
    assert!(hrt_catalog::validate_entry("x", &bad_unit).is_err());

    let missing: Value = serde_saphyr::from_str(
        "name: X\ncompound_class: testosterone\nhalf_life_hours: 100\nactive_fraction: 0.7\n",
    )
    .unwrap();
    assert!(hrt_catalog::validate_entry("x", &missing).is_err());

    let bad_component: Value = serde_saphyr::from_str(
        "name: X\ncompound_class: testosterone\nroute: intramuscular\nhalf_life_hours: 100\nactive_fraction: 0.7\ncomponents:\n  - ester: propionate\n",
    )
    .unwrap();
    assert!(hrt_catalog::validate_entry("x", &bad_component).is_err());
}

#[test]
fn catalog_yaml_edge_cases() {
    // Empty and null YAML documents return an empty catalog.
    assert!(hrt_catalog::parse_compound_catalog("").unwrap().is_empty());
    assert!(hrt_catalog::parse_compound_catalog("null\n")
        .unwrap()
        .is_empty());
    assert!(hrt_catalog::parse_compound_catalog("# comment only\n")
        .unwrap()
        .is_empty());

    // Non-mapping top-level values and syntax errors fail cleanly.
    let err = hrt_catalog::parse_compound_catalog("- a\n- b\n").unwrap_err();
    assert!(err.to_string().contains("top level must be a mapping"));
    let err = hrt_catalog::parse_compound_catalog("foo: [unterminated").unwrap_err();
    assert!(err.to_string().contains("hrt_compounds.yaml:"));

    // Non-mapping entry fails cleanly.
    let err = hrt_catalog::parse_compound_catalog("test_e: 42\n").unwrap_err();
    assert!(err.to_string().contains("is not a mapping"));

    // Explicit null for a required key is rejected as missing.
    let err = hrt_catalog::parse_compound_catalog(
        "test_e:\n  name: null\n  compound_class: testosterone\n  route: intramuscular\n  half_life_hours: 108\n  active_fraction: 0.72\n",
    )
    .unwrap_err();
    assert!(err.to_string().contains("missing ['name']"));

    // Boolean vs string aromatizes and flow lists normalize identically.
    let items = hrt_catalog::parse_compound_catalog(
        "test_e:\n  name: Test E\n  compound_class: testosterone\n  route: intramuscular\n  half_life_hours: 108\n  active_fraction: 0.72\n  aromatizes: true\n  aliases: [test e, enanthate]\n",
    )
    .unwrap();
    assert_eq!(items.len(), 1);
    let norm = hrt_catalog::normalize_values(&items[0].1).unwrap();
    assert_eq!(norm.aromatizes.as_deref(), Some("true"));
    assert_eq!(norm.dose_unit, "mg");
    assert_eq!(
        norm.aliases,
        Some(serde_json::json!(["test e", "enanthate"]))
    );

    // Invalid aromatizes is rejected.
    let err = hrt_catalog::parse_compound_catalog(
        "test_e:\n  name: Test E\n  compound_class: testosterone\n  route: intramuscular\n  half_life_hours: 108\n  active_fraction: 0.72\n  aromatizes: maybe\n",
    )
    .unwrap_err();
    assert!(err.to_string().contains("invalid aromatizes"));
}

#[tokio::test]
async fn compound_queries_and_active_toggle() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let anastrozole = hrt_service::get_compound(&mut conn, "anastrozole")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(anastrozole.source, "system");
    let ais = hrt_service::list_compounds(&mut conn, true, Some("ai"))
        .await
        .unwrap();
    let keys: Vec<&str> = ais.iter().map(|c| c.key.as_str()).collect();
    assert_eq!(keys, vec!["anastrozole", "exemestane", "letrozole"]);

    hrt_service::set_compound_active(&mut conn, anastrozole.id, false)
        .await
        .unwrap();
    let active_ais = hrt_service::list_compounds(&mut conn, true, Some("ai"))
        .await
        .unwrap();
    assert!(!active_ais.iter().any(|c| c.key == "anastrozole"));
    let all_ais = hrt_service::list_compounds(&mut conn, false, Some("ai"))
        .await
        .unwrap();
    assert!(all_ais.iter().any(|c| c.key == "anastrozole"));
}

#[tokio::test]
async fn dose_units_default_and_normalize() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let mut gh = HrtDoseInput::new("somatropin", d(2026, 6, 1));
    gh.dose = Some(4.0);
    assert_eq!(
        hrt_service::log_dose(&mut conn, &gh).await.unwrap().unit,
        "iu"
    );
    let mut peptide = HrtDoseInput::new("bpc_157", d(2026, 6, 1));
    peptide.dose = Some(250.0);
    assert_eq!(
        hrt_service::log_dose(&mut conn, &peptide)
            .await
            .unwrap()
            .unit,
        "mcg"
    );
    let normalized = hrt_service::log_dose(
        &mut conn,
        &dose_input("testosterone_enanthate", d(2026, 6, 1), 250.0, "  MG "),
    )
    .await
    .unwrap();
    assert_eq!(normalized.unit, "mg");
}

#[tokio::test]
async fn dose_volume_persisted_and_unknown_key_has_no_compound_id() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let mut input = HrtDoseInput::new("testosterone_enanthate", d(2026, 6, 1));
    input.volume_ml = Some(0.8);
    let row = hrt_service::log_dose(&mut conn, &input).await.unwrap();
    assert!((row.volume_ml.unwrap() - 0.8).abs() < 1e-9);
    assert!((row.dose - 200.0).abs() < 1e-9);

    let unknown =
        hrt_service::log_dose(&mut conn, &dose_input("anavar", d(2026, 6, 1), 20.0, "mg"))
            .await
            .unwrap();
    assert!(unknown.compound_id.is_none());
    assert_eq!(unknown.compound_key, "anavar");
}

#[tokio::test]
async fn list_doses_date_range() {
    let (_db, mut conn) = common::setup().await;
    for day in [1, 10, 20] {
        hrt_service::log_dose(
            &mut conn,
            &dose_input("oxandrolone", d(2026, 6, day), 20.0, "mg"),
        )
        .await
        .unwrap();
    }
    let rows = hrt_service::list_doses(&mut conn, Some(d(2026, 6, 5)), Some(d(2026, 6, 15)), None)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].date, d(2026, 6, 10));
}

#[tokio::test]
async fn site_frequency_counts_by_site() {
    let (_db, mut conn) = common::setup().await;
    for site in [
        Some("glute_left"),
        Some("glute_left"),
        Some("delt_right"),
        None,
    ] {
        let mut input = dose_input("oxandrolone", d(2026, 6, 1), 20.0, "mg");
        input.site = site.map(str::to_string);
        hrt_service::log_dose(&mut conn, &input).await.unwrap();
    }
    let rows = hrt_service::list_doses(&mut conn, None, None, None)
        .await
        .unwrap();
    let counts = hrt_service::site_frequency(&rows);
    assert_eq!(counts.get("glute_left"), Some(&2));
    assert_eq!(counts.get("delt_right"), Some(&1));
}

#[tokio::test]
async fn collect_open_ended_cycle_progress_and_optional_interval() {
    let (_db, mut conn) = common::setup().await;
    let today = d(2026, 6, 30);
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let cycle = hrt_cycle_service::add_cycle(
        &mut conn,
        "course",
        today - 30.days(),
        Some("TRT Cruise"),
        None,
        None,
    )
    .await
    .unwrap();
    // Raw item with an un-normalized schedule (no interval_days), mirroring the
    // Python test that inserts HrtCycleItem directly.
    vitals_core::db::Conn::insert(
        &mut conn,
        "INSERT INTO hrt_cycle_items (cycle_id, compound_id, compound_key, unit, \
         start_offset_days, schedule, note, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        vec![
            vitals_core::db::SqlVal::Int(cycle.id),
            vitals_core::db::SqlVal::NullInt,
            vitals_core::db::SqlVal::from("testosterone_enanthate"),
            vitals_core::db::SqlVal::from("mg"),
            vitals_core::db::SqlVal::Int(0),
            vitals_core::db::SqlVal::Json(serde_json::json!([{"dose": 125.0}])),
            vitals_core::db::SqlVal::NullText,
            vitals_core::db::SqlVal::DateTime(common::now()),
            vitals_core::db::SqlVal::DateTime(common::now()),
        ],
    )
    .await
    .unwrap();
    let data = hrt_service::collect(&mut conn, Some(today)).await.unwrap();
    let active = &data["cycle"];
    assert_eq!(active["week"], 5);
    assert_eq!(active["weeks"], serde_json::Value::Null);
    assert_eq!(active["pct"], serde_json::Value::Null);
    assert_eq!(active["items"][0]["every"], serde_json::Value::Null);
}

#[tokio::test]
async fn collect_full_payload_with_cycle_dose_and_template() {
    let (_db, mut conn) = common::setup().await;
    let today = vitals_core::timeutils::today_local();
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let cycle = hrt_cycle_service::add_cycle(
        &mut conn,
        "course",
        today - 10.days(),
        Some("Blast"),
        None,
        None,
    )
    .await
    .unwrap();
    hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle.id,
        "testosterone_enanthate",
        &serde_json::json!([{"dose": 125, "interval_days": 7, "duration_days": 30}]),
        None,
        0,
        None,
    )
    .await
    .unwrap();
    hrt_template_service::save_cycle_as_template(&mut conn, cycle.id, "My template", None)
        .await
        .unwrap();
    let mut input = HrtDoseInput::new("testosterone_enanthate", today);
    input.dose = Some(125.0);
    input.unit = Some("mg".to_string());
    input.brand = Some("TestBrand".to_string());
    hrt_service::log_dose(&mut conn, &input).await.unwrap();
    hrt_service::log_side_effect(&mut conn, today, "acne", 2, None)
        .await
        .unwrap();

    let prev = vitals_core::i18n::current_lang();
    vitals_core::i18n::set_current_lang("en");
    let data = hrt_service::collect(&mut conn, Some(today)).await.unwrap();
    vitals_core::i18n::set_current_lang(&prev);

    let active = &data["cycle"];
    assert_eq!(active["name"], "Blast");
    assert_eq!(active["kind"], "course");
    assert_eq!(active["cadence"], 90);
    assert_eq!(active["items"][0]["name"], "Testosterone enanthate");
    assert_eq!(active["items"][0]["dose"], 125.0);
    assert_eq!(active["items"][0]["unit"], "mg");
    assert_eq!(active["items"][0]["every"], 7.0);
    assert_eq!(active["items"][0]["durationDays"], 30);
    assert_eq!(active["items"][0]["from"], 1);
    assert_eq!(active["items"][0]["flat"], true);
    assert_eq!(data["doses"][0]["dose"], "125 mg");
    assert_eq!(data["doses"][0]["brand"], "TestBrand");
    assert_eq!(data["sideEffects"][0]["name"], "acne");
    assert_eq!(data["templates"][0]["name"], "My template");
    assert_eq!(
        data["templates"][0]["items"][0][0],
        "Testosterone enanthate"
    );
    assert_eq!(data["templates"][0]["items"][0][1], 0);
    let export_json = data["templates"][0]["exportJson"].as_str().unwrap();
    let parsed: serde_json::Value = serde_json::from_str(export_json).unwrap();
    assert_eq!(parsed["format"], hrt_template_service::EXPORT_FORMAT);
    assert!(!data["planned"].as_array().unwrap().is_empty());
    assert_eq!(data["release"].as_array().unwrap().len(), 91);
    assert_eq!(data["catalog"], 73);
    assert_eq!(data["last"]["dose"], "125 mg");
    assert_eq!(data["siteLabels"]["delt_left"], "Delt L");
}
