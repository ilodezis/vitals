//! Ported from test_labs_units_and_flags.py (service-level scenarios).

mod common;

use jiff::civil::Date;
use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_labs::labs_service::{self, NewLabResult};

fn day() -> Date {
    jiff::civil::date(2026, 3, 10)
}

async fn add(
    conn: &mut Conn,
    marker: &str,
    value: f64,
    unit: Option<&str>,
    lo: Option<f64>,
    hi: Option<f64>,
    on: Date,
) -> vitals_labs::models::LabResult {
    let mut input = NewLabResult::new(on, marker, value).range(lo, hi);
    if let Some(u) = unit {
        input = input.unit(u);
    }
    labs_service::add_result(conn, input).await.unwrap()
}

#[test]
fn unit_spellings_of_one_scale_are_compatible() {
    assert!(labs_service::units_compatible(
        Some("10^9/л"),
        Some("10*9/л")
    ));
    assert!(labs_service::units_compatible(
        Some("мМЕ/л"),
        Some("мкМЕ/мл")
    ));
    assert!(labs_service::units_compatible(
        Some("кл/мкл"),
        Some("количество/мкл")
    ));
    assert!(labs_service::units_compatible(
        Some("мМоль/л"),
        Some("ммоль/л")
    ));
    assert!(labs_service::units_compatible(Some("мм/ч"), Some("мм/час")));
    assert!(labs_service::units_compatible(None, Some("%")));
    assert!(!labs_service::units_compatible(Some("%"), Some("10^9/л")));
    assert!(!labs_service::units_compatible(Some("г/л"), Some("г/дл")));
    assert!(!labs_service::units_compatible(
        Some("10^12/л"),
        Some("кл/мкл")
    ));
}

#[tokio::test]
async fn differential_percent_and_count_go_to_their_own_markers() {
    let mut t = common::setup().await;
    let pct = add(
        &mut t.conn,
        "Лимфоциты",
        27.6,
        Some("%"),
        Some(19.0),
        Some(48.0),
        day(),
    )
    .await;
    let count = add(
        &mut t.conn,
        "Лимфоциты %",
        2.1,
        Some("10^9/л"),
        Some(0.9),
        Some(4.2),
        day(),
    )
    .await;
    let neutro = add(
        &mut t.conn,
        "Нейтрофилы сегментоядерные",
        60.0,
        Some("%"),
        Some(47.0),
        Some(72.0),
        day(),
    )
    .await;
    assert_eq!(pct.marker, "Лимфоциты %");
    assert_eq!(count.marker, "Лимфоциты");
    assert_eq!(neutro.marker, "Нейтрофилы %");
    assert_eq!(pct.flag.as_deref(), Some("normal"));
    assert_eq!(count.flag.as_deref(), Some("normal"));
    assert_eq!(neutro.flag.as_deref(), Some("normal"));
}

#[tokio::test]
async fn a_result_on_another_scale_gets_a_unit_qualified_marker() {
    let mut t = common::setup().await;
    let blood = add(
        &mut t.conn,
        "Эритроциты",
        5.1,
        Some("10^12/л"),
        Some(4.4),
        Some(5.6),
        day(),
    )
    .await;
    let urine = add(
        &mut t.conn,
        "Эритроциты",
        12.0,
        Some("кл/мкл"),
        Some(0.0),
        Some(19.0),
        day(),
    )
    .await;
    let urine_again = add(
        &mut t.conn,
        "Эритроциты",
        2.0,
        Some("количество/мкл"),
        Some(0.0),
        Some(13.0),
        day(),
    )
    .await;
    let blood_again = add(
        &mut t.conn,
        "Эритроциты",
        5.3,
        Some("10*12/л"),
        Some(4.4),
        Some(5.6),
        day(),
    )
    .await;
    let mchc_gl = add(
        &mut t.conn,
        "Средняя концентрация гемоглобина в эритроците",
        337.0,
        Some("г/л"),
        Some(300.0),
        Some(380.0),
        day(),
    )
    .await;
    let mchc_gdl = add(
        &mut t.conn,
        "Средняя концентрация гемоглобина в эритроците",
        34.2,
        Some("г/дл"),
        Some(32.0),
        Some(35.0),
        day(),
    )
    .await;
    assert_eq!(blood.marker, blood_again.marker);
    assert_eq!(blood.marker, "Эритроциты");
    assert_eq!(urine.marker, "Эритроциты (кл/мкл)");
    assert_eq!(urine_again.marker, urine.marker);
    assert_eq!(
        mchc_gl.marker,
        "Средняя концентрация гемоглобина в эритроците"
    );
    assert_eq!(
        mchc_gdl.marker,
        "Средняя концентрация гемоглобина в эритроците (г/дл)"
    );
}

#[tokio::test]
async fn same_quantity_in_convertible_unit_keeps_marker() {
    let mut t = common::setup().await;
    let first = add(
        &mut t.conn,
        "Кортизол",
        10.0,
        Some("мкг/дл"),
        Some(3.5),
        Some(18.3),
        day(),
    )
    .await;
    let second = add(
        &mut t.conn,
        "Кортизол",
        300.0,
        Some("нмоль/л"),
        Some(140.0),
        Some(600.0),
        day(),
    )
    .await;
    assert_eq!(first.marker, "Кортизол");
    assert_eq!(second.marker, "Кортизол");
    assert_eq!(
        labs_service::rule_value("Кортизол", 10.0, Some("мкг/дл")),
        Some(275.9)
    );
    assert_eq!(
        labs_service::rule_value("Кортизол", 300.0, Some("нмоль/л")),
        Some(300.0)
    );
}

#[tokio::test]
async fn unitless_result_keeps_its_name() {
    let mut t = common::setup().await;
    add(
        &mut t.conn,
        "Эритроциты",
        5.1,
        Some("10^12/л"),
        Some(4.4),
        Some(5.6),
        day(),
    )
    .await;
    let row = add(
        &mut t.conn,
        "Эритроциты",
        5.0,
        None,
        Some(4.4),
        Some(5.6),
        day(),
    )
    .await;
    assert_eq!(row.marker, "Эритроциты");
}

#[tokio::test]
async fn catalog_range_on_another_scale_is_not_borrowed() {
    let mut t = common::setup().await;
    add(
        &mut t.conn,
        "Тромбоциты",
        300.0,
        Some("10^9/л"),
        Some(150.0),
        Some(400.0),
        day(),
    )
    .await;
    let row = add(
        &mut t.conn,
        "Тромбоциты",
        12.0,
        Some("кл/мкл"),
        None,
        None,
        day(),
    )
    .await;
    assert_eq!(row.marker, "Тромбоциты (кл/мкл)");
    assert_eq!(
        (row.ref_low, row.ref_high, row.flag.as_deref()),
        (None, None, None)
    );
}

#[allow(clippy::too_many_arguments)]
async fn legacy(
    conn: &mut Conn,
    marker: &str,
    value: f64,
    unit: Option<&str>,
    lo: Option<f64>,
    hi: Option<f64>,
    flag: Option<&str>,
    on: Date,
) {
    conn.insert(
        "INSERT INTO lab_results (date, domain, source, marker, value, unit, ref_low, ref_high, flag, raw_payload_id, note, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        vec![
            SqlVal::Date(on),
            "labs".into(),
            "lab_parser".into(),
            marker.into(),
            SqlVal::Float(value),
            SqlVal::text_opt(unit.map(|s| s.to_string())),
            SqlVal::float_opt(lo),
            SqlVal::float_opt(hi),
            SqlVal::text_opt(flag.map(|s| s.to_string())),
            SqlVal::NullInt,
            SqlVal::NullText,
            SqlVal::DateTime(vitals_core::timeutils::now_local()),
            SqlVal::DateTime(vitals_core::timeutils::now_local()),
        ],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn stored_legacy_row_flags_recompute_from_catalog_or_suspect() {
    let mut t = common::setup().await;
    let m = labs_service::create_marker(
        &mut t.conn,
        labs_service::MarkerInput {
            name: "25-ОН витамин D".to_string(),
            unit: Some("нг/мл".to_string()),
            ref_low: Some(30.0),
            ref_high: Some(100.0),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(m.tier, 2);
    legacy(
        &mut t.conn,
        "25-ОН витамин D",
        28.9,
        Some("нг/мл"),
        None,
        None,
        None,
        day(),
    )
    .await;
    let history = labs_service::marker_history(&mut t.conn, "25-ОН витамин D")
        .await
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].flag.as_deref(), Some("low"));
    assert_eq!(
        (history[0].ref_low, history[0].ref_high),
        (Some(30.0), Some(100.0))
    );

    legacy(
        &mut t.conn,
        "Эритроциты",
        51.0,
        Some("10^12/л"),
        Some(4.4),
        Some(5.6),
        Some("critical_high"),
        day(),
    )
    .await;
    let history = labs_service::marker_history(&mut t.conn, "Эритроциты")
        .await
        .unwrap();
    assert_eq!(history[0].flag.as_deref(), Some("suspect"));
}

#[tokio::test]
async fn impossible_value_is_suspect_and_raises_nothing() {
    let mut t = common::setup().await;
    let rbc = add(
        &mut t.conn,
        "Эритроциты",
        51.0,
        Some("10^12/л"),
        Some(4.4),
        Some(5.6),
        day(),
    )
    .await;
    let pct = add(
        &mut t.conn,
        "Гематокрит",
        150.0,
        Some("%"),
        Some(40.0),
        Some(50.0),
        day(),
    )
    .await;
    let real_critical = add(
        &mut t.conn,
        "Калий",
        7.2,
        Some("ммоль/л"),
        Some(3.5),
        Some(5.1),
        day(),
    )
    .await;
    assert_eq!(rbc.flag.as_deref(), Some("suspect"));
    assert_eq!(pct.flag.as_deref(), Some("suspect"));
    assert_eq!(real_critical.flag.as_deref(), Some("critical_high"));

    labs_service::refresh_alerts(&mut t.conn, Some(day()), None, None)
        .await
        .unwrap();
    let active = vitals_core::alerts_service::list_active(&mut t.conn, Some("labs"))
        .await
        .unwrap();
    let texts: Vec<String> = active.iter().filter_map(|a| a.str("message")).collect();
    assert!(texts.iter().any(|t| t.contains("Калий")));
    assert!(!texts
        .iter()
        .any(|t| t.contains("Эритроциты") || t.contains("Гематокрит")));

    let resolved: Vec<String> = labs_service::resolve_latest(&mut t.conn)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|i| i.get("marker").and_then(|m| m.as_str()).map(String::from))
        .collect();
    assert!(!resolved.iter().any(|m| m == "Эритроциты"));
    assert!(resolved.iter().any(|m| m == "Калий"));
}

#[tokio::test]
async fn suspect_value_does_not_trip_a_safety_block() {
    let mut t = common::setup().await;
    vitals_core::conflict_registrations::register_all_resolvers();
    t.conn
        .insert(
            "INSERT INTO conflict_rules (rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, active) VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                "hard_block".into(),
                "supplements".into(),
                SqlVal::Json(serde_json::json!({"key": "potassium", "active": true})),
                "labs".into(),
                SqlVal::Json(serde_json::json!({"marker": "Калий", "value": {"$gt": 5.0}})),
                "block".into(),
                "hyperkalemia".into(),
                true.into(),
            ],
        )
        .await
        .unwrap();
    t.conn
        .insert(
            "INSERT INTO supplements (name, \"key\", active) VALUES (?, ?, ?) RETURNING id",
            vec!["Potassium".into(), "potassium".into(), true.into()],
        )
        .await
        .unwrap();
    let row = add(
        &mut t.conn,
        "Калий",
        55.0,
        Some("ммоль/л"),
        Some(3.5),
        Some(5.1),
        day(),
    )
    .await;
    assert_eq!(row.flag.as_deref(), Some("suspect"));
}

async fn glp1_lipase_violations(
    conn: &mut Conn,
    value: f64,
) -> Vec<vitals_core::conflict_engine::Violation> {
    vitals_core::conflict_catalog::sync_catalog(conn)
        .await
        .unwrap();
    vitals_core::conflict_registrations::register_all_resolvers();
    let today = vitals_core::timeutils::today_local();
    conn.insert(
        "INSERT INTO glp1_dose_phases (domain, source, start_date, drug, dose_mg) VALUES (?, ?, ?, ?, ?) RETURNING id",
        vec![
            "glp1".into(),
            "manual".into(),
            SqlVal::Date(today),
            "semaglutide".into(),
            SqlVal::Float(1.0),
        ],
    )
    .await
    .unwrap();
    labs_service::add_result(
        conn,
        NewLabResult::new(today, "Липаза", value).range(Some(0.0), Some(60.0)),
    )
    .await
    .unwrap();
    vitals_core::conflict_engine::evaluate(conn, "labs", None, false)
        .await
        .unwrap()
}

#[tokio::test]
async fn glp1_high_lipase_fires() {
    let mut t = common::setup().await;
    let violations = glp1_lipase_violations(&mut t.conn, 180.0).await;
    let rule_id = t
        .conn
        .query_one(
            "SELECT id FROM conflict_rules WHERE code = ?",
            vitals_core::params!["glp1_pancreatic_enzymes_elevated"],
        )
        .await
        .unwrap()
        .expect("rule synced")
        .int("id");
    let fired: Vec<_> = violations.iter().filter(|v| v.rule_id == rule_id).collect();
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].severity, "warn");
    assert_eq!(fired[0].category.as_deref(), Some("lab_safety"));
}

#[tokio::test]
async fn glp1_normal_lipase_silent() {
    let mut t = common::setup().await;
    let violations = glp1_lipase_violations(&mut t.conn, 30.0).await;
    let rule_id = t
        .conn
        .query_one(
            "SELECT id FROM conflict_rules WHERE code = ?",
            vitals_core::params!["glp1_pancreatic_enzymes_elevated"],
        )
        .await
        .unwrap()
        .expect("rule synced")
        .int("id");
    assert!(!violations.iter().any(|v| v.rule_id == rule_id));
}
