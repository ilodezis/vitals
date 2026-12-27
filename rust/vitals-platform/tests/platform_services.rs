//! Charts/registry/custom charts, milestones, conflicts and nav status.
//! Ported from the corresponding Python suites.

mod common;

use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Value};
use vitals_core::db::{DbRowHelpers, SqlVal};
use vitals_core::params;
use vitals_core::timeutils::today_local;
use vitals_core::CoreError;
use vitals_platform::chart_data_service;
use vitals_platform::chart_registry;
use vitals_platform::charts_service;
use vitals_platform::conflict_service;
use vitals_platform::custom_charts_service;
use vitals_platform::milestones_service::{self, MilestoneInput, MilestoneUpdate};
use vitals_platform::nav_status_service;
use vitals_runtime::RedisHandle;
use vitals_settings::modules_service;

fn day() -> Date {
    Date::new(2026, 6, 1).unwrap()
}

fn day2() -> Date {
    Date::new(2026, 6, 2).unwrap()
}

// ── chart registry (pure) ───────────────────────────────────────────────────

#[test]
fn registry_keys_are_unique_and_every_domain_has_a_label() {
    let mut keys: Vec<&str> = chart_registry::REGISTRY.iter().map(|m| m.key).collect();
    let count = keys.len();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), count);

    for domain in chart_registry::all_domains() {
        assert!(chart_registry::DOMAIN_LABELS
            .iter()
            .any(|(d, _, _)| *d == domain));
    }
}

#[test]
fn registry_get_and_domains() {
    let weight = chart_registry::get("weight.weight_kg").expect("weight");
    assert_eq!(weight.domain, "weight");
    assert_eq!(weight.table, Some("weight_logs"));
    assert_eq!(weight.column, Some("weight_kg"));
    assert!(chart_registry::get("does.not.exist").is_none());

    let domains = chart_registry::all_domains();
    assert!(!domains.contains(&"genetics"));
    assert!(!domains.contains(&"supplements"));
    assert!(domains.contains(&"body_comp"));
}

#[test]
fn parametrized_metrics_carry_no_table_or_column() {
    for metric in chart_registry::REGISTRY {
        if metric.param_kind != chart_registry::ParamKind::None {
            assert!(metric.table.is_none());
            assert!(metric.column.is_none());
        } else {
            assert!(metric.table.is_some());
            assert!(metric.column.is_some());
        }
    }
}

// ── chart data service ──────────────────────────────────────────────────────

#[tokio::test]
async fn simple_series_aggregate_filters_and_transform() {
    let mut env = common::setup().await;
    env.conn
        .execute(
            "INSERT INTO weight_logs (date, domain, source, weight_kg, superseded) VALUES (?, ?, ?, ?, ?)",
            params![day(), "weight", "garmin_api", 90.0, true],
        )
        .await
        .unwrap();
    env.conn
        .execute(
            "INSERT INTO weight_logs (date, domain, source, weight_kg, superseded) VALUES (?, ?, ?, ?, ?)",
            params![day(), "weight", "manual", 88.5, false],
        )
        .await
        .unwrap();
    env.conn
        .execute(
            "INSERT INTO weight_logs (date, domain, source, weight_kg, superseded) VALUES (?, ?, ?, ?, ?)",
            params![day2(), "weight", "manual", 88.0, false],
        )
        .await
        .unwrap();

    let points = chart_data_service::series_for(&mut env.conn, "weight.weight_kg", None)
        .await
        .unwrap();
    assert_eq!(
        points,
        vec![
            json!({"date": "2026-06-01", "value": 88.5}),
            json!({"date": "2026-06-02", "value": 88.0}),
        ]
    );

    for (name, calories) in [("Breakfast", 400.0), ("Lunch", 600.0)] {
        env.conn
            .execute(
                "INSERT INTO meal_logs (date, domain, source, name, calories) VALUES (?, ?, ?, ?, ?)",
                params![day(), "nutrition", "manual", name, calories],
            )
            .await
            .unwrap();
    }
    env.conn
        .execute(
            "INSERT INTO meal_logs (date, domain, source, name, calories) VALUES (?, ?, ?, ?, ?)",
            params![day2(), "nutrition", "manual", "Dinner", 500.0],
        )
        .await
        .unwrap();
    let points = chart_data_service::series_for(&mut env.conn, "nutrition.calories", None)
        .await
        .unwrap();
    assert_eq!(points[0]["value"], 1000.0);
    assert_eq!(points[1]["value"], 500.0);

    env.conn
        .execute(
            "INSERT INTO glp1_side_effects (date, domain, source, effect_type, severity) VALUES (?, ?, ?, ?, ?)",
            params![day(), "glp1", "manual", "nausea", 2],
        )
        .await
        .unwrap();
    env.conn
        .execute(
            "INSERT INTO glp1_side_effects (date, domain, source, effect_type, severity) VALUES (?, ?, ?, ?, ?)",
            params![day(), "glp1", "manual", "fatigue", 4],
        )
        .await
        .unwrap();
    let points = chart_data_service::series_for(&mut env.conn, "glp1.side_effect_severity", None)
        .await
        .unwrap();
    assert_eq!(points, vec![json!({"date": "2026-06-01", "value": 4.0})]);

    env.conn
        .execute(
            "INSERT INTO garmin_daily (date, domain, source, sleep_seconds) VALUES (?, ?, ?, ?)",
            params![day(), "garmin", "garmin_api", 7 * 3600],
        )
        .await
        .unwrap();
    let points = chart_data_service::series_for(&mut env.conn, "garmin.sleep_hours", None)
        .await
        .unwrap();
    assert_eq!(points[0]["value"], 7.0);

    assert!(
        chart_data_service::series_for(&mut env.conn, "does.not.exist", None)
            .await
            .is_err()
    );
    assert!(
        chart_data_service::series_for(&mut env.conn, "labs.marker", None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn parametrized_series_and_resolution() {
    let mut env = common::setup().await;
    vitals_labs::labs_service::add_result(
        &mut env.conn,
        vitals_labs::labs_types::NewLabResult::new(day(), "TSH", 2.1)
            .unit("mIU/L")
            .range(Some(0.4), Some(4.0)),
    )
    .await
    .unwrap();
    vitals_labs::labs_service::add_result(
        &mut env.conn,
        vitals_labs::labs_types::NewLabResult::new(day2(), "TSH", 2.4).unit("mIU/L"),
    )
    .await
    .unwrap();

    let points = chart_data_service::series_for(&mut env.conn, "labs.marker", Some("TSH"))
        .await
        .unwrap();
    assert_eq!(points.len(), 2);

    vitals_weight::body_scan_service::save_scan(
        &mut env.conn,
        day(),
        Some("InBody"),
        None,
        None,
        &[json!({"label": "Процент жира", "value": 18.5, "unit": "%"})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    let points =
        chart_data_service::series_for(&mut env.conn, "body_comp.metric", Some("body_fat_pct"))
            .await
            .unwrap();
    assert_eq!(points, vec![json!({"date": "2026-06-01", "value": 18.5})]);

    let config = json!({"series": [
        {"domain": "labs", "metric_key": "labs.marker", "param": "TSH", "color_slot": 0},
        {"domain": "weight", "metric_key": "no.such.metric", "param": null, "color_slot": 1},
    ]});
    let resolved = chart_data_service::resolve_chart_series(&mut env.conn, &config, "ru")
        .await
        .unwrap();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0]["label"], "TSH");
    assert_eq!(resolved[0]["unit"], "mIU/L");
    assert_eq!(resolved[0]["points"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn catalog_gates_optional_domains_and_localises_labels() {
    let mut env = common::setup().await;
    let enabled = common::modules_with(&[
        ("glp1", false),
        ("nutrition", false),
        ("skincare", false),
        ("hevy", false),
        ("body_comp", false),
    ]);
    let catalog = chart_data_service::build_catalog(&mut env.conn, &enabled, "ru")
        .await
        .unwrap();
    assert!(catalog.get("weight").is_some());
    assert!(catalog.get("garmin").is_some());
    assert!(catalog.get("glp1").is_none());
    assert!(catalog.get("nutrition").is_none());

    let catalog_en = chart_data_service::build_catalog(&mut env.conn, &enabled, "en")
        .await
        .unwrap();
    let weight_ru = catalog["weight"]["metrics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["key"] == "weight.weight_kg")
        .unwrap();
    let weight_en = catalog_en["weight"]["metrics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["key"] == "weight.weight_kg")
        .unwrap();
    assert_eq!(weight_ru["label"], "Вес");
    assert_eq!(weight_en["label"], "Weight");
}

// ── custom charts ───────────────────────────────────────────────────────────

#[tokio::test]
async fn custom_charts_crud_validation_and_cache() {
    let mut env = common::setup().await;
    let redis = RedisHandle::memory();
    assert!(
        custom_charts_service::list_charts(&mut env.conn, Some(&redis))
            .await
            .is_empty()
    );

    let weight_series = json!([{"domain": "weight", "metric_key": "weight.weight_kg"}]);
    let created = custom_charts_service::create_chart(
        &mut env.conn,
        "Вес и стресс",
        weight_series.as_array().unwrap(),
        false,
        Some(&redis),
    )
    .await
    .expect("create");
    assert_eq!(created["series"][0]["color_slot"], 0);

    assert!(redis.get(custom_charts_service::REDIS_KEY).await.is_none());
    let charts = custom_charts_service::list_charts(&mut env.conn, Some(&redis)).await;
    assert_eq!(charts.len(), 1);
    let cached: Value =
        serde_json::from_str(&redis.get(custom_charts_service::REDIS_KEY).await.unwrap()).unwrap();
    assert_eq!(cached[0]["id"], created["id"]);

    let second = custom_charts_service::create_chart(
        &mut env.conn,
        "Chart B",
        &[json!({"domain": "garmin", "metric_key": "garmin.avg_stress"})],
        false,
        None,
    )
    .await
    .unwrap();
    let charts = custom_charts_service::list_charts(&mut env.conn, None).await;
    assert_eq!(charts.len(), 2);

    // Validation.
    assert!(matches!(
        custom_charts_service::create_chart(
            &mut env.conn,
            "  ",
            weight_series.as_array().unwrap(),
            false,
            None
        )
        .await,
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        custom_charts_service::create_chart(&mut env.conn, "Empty", &[], false, None).await,
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        custom_charts_service::create_chart(
            &mut env.conn,
            "Bad",
            &[json!({"domain": "weight", "metric_key": "no.such.metric"})],
            false,
            None
        )
        .await,
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        custom_charts_service::create_chart(
            &mut env.conn,
            "Needs param",
            &[json!({"domain": "labs", "metric_key": "labs.marker"})],
            false,
            None
        )
        .await,
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        custom_charts_service::create_chart(
            &mut env.conn,
            "No param",
            &[json!({"domain": "weight", "metric_key": "weight.weight_kg", "param": "x"})],
            false,
            None
        )
        .await,
        Err(CoreError::Validation(_))
    ));

    assert!(custom_charts_service::delete_chart(
        &mut env.conn,
        created["id"].as_str().unwrap(),
        Some(&redis)
    )
    .await
    .unwrap());
    assert!(
        !custom_charts_service::delete_chart(&mut env.conn, "does-not-exist", None)
            .await
            .unwrap()
    );
    let remaining = custom_charts_service::list_charts(&mut env.conn, None).await;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["id"], second["id"]);
}

#[tokio::test]
async fn custom_charts_create_propagates_db_errors_instead_of_validation() {
    let mut env = common::setup().await;
    env.conn
        .execute("DROP TABLE app_settings", vec![])
        .await
        .unwrap();

    let err = custom_charts_service::create_chart(
        &mut env.conn,
        "Weight",
        &[json!({"domain": "weight", "metric_key": "weight.weight_kg"})],
        false,
        None,
    )
    .await;
    assert!(matches!(err, Err(CoreError::Db(_))), "got {err:?}");
}

#[tokio::test]
async fn malformed_custom_charts_fall_back() {
    let mut env = common::setup().await;
    env.conn
        .execute(
            "INSERT INTO app_settings (key, value) VALUES (?, ?)",
            vec![
                custom_charts_service::SETTINGS_KEY.into(),
                SqlVal::Json(json!({"not": "a list"})),
            ],
        )
        .await
        .unwrap();
    assert!(custom_charts_service::list_charts(&mut env.conn, None)
        .await
        .is_empty());

    let raw = json!([
        {"id": "ok1", "name": "Good", "series": [{"metric_key": "weight.weight_kg"}]},
        {"id": "bad1"},
        "not-even-a-dict",
        {"id": "ok2", "name": "Also good", "series": []}
    ]);
    assert_eq!(
        custom_charts_service::sanitize(&raw)
            .iter()
            .map(|c| c["id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>(),
        vec!["ok1"]
    );
}

#[tokio::test]
async fn charts_collect_carries_saved_series_and_points() {
    let mut env = common::setup().await;
    common::seed_weight(&mut env.conn, day(), 88.0).await;
    let redis = RedisHandle::memory();
    custom_charts_service::create_chart(
        &mut env.conn,
        "Weight only",
        &[json!({"domain": "weight", "metric_key": "weight.weight_kg"})],
        false,
        Some(&redis),
    )
    .await
    .unwrap();
    let payload = charts_service::collect(&mut env.conn, Some(&redis), &common::all_on(), "ru")
        .await
        .unwrap();
    assert_eq!(payload["count"], 1);
    assert_eq!(payload["empty"], false);
    let series = payload["charts"][0]["series"].as_array().unwrap();
    assert_eq!(series.len(), 1);
    assert_eq!(series[0]["label"], "Вес");
    assert_eq!(series[0]["points"][0]["value"], 88.0);
}

// ── milestones ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn milestone_crud_and_weight_progress() {
    let mut env = common::setup().await;
    let day = Date::new(2026, 6, 10).unwrap();
    common::seed_weight(&mut env.conn, day, 90.0).await;
    let created = milestones_service::create_milestone(
        &mut env.conn,
        &MilestoneInput::new("Дойти до 82")
            .target(82.0, "кг")
            .deadline(Some(day + 60.days())),
    )
    .await
    .unwrap();
    assert_eq!(created.status, "active");

    let cards = milestones_service::dashboard_cards(&mut env.conn)
        .await
        .unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["current"], 90.0);
    assert_eq!(cards[0]["remaining"], 8.0);
    assert!(cards[0]["days_left"].as_i64().is_some());

    assert!(
        milestones_service::set_status(&mut env.conn, created.id, "achieved")
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        milestones_service::list_milestones(&mut env.conn, Some("achieved"))
            .await
            .unwrap()[0]
            .id,
        created.id
    );
    assert!(
        milestones_service::delete_milestone(&mut env.conn, created.id)
            .await
            .unwrap()
    );
    assert!(milestones_service::list_milestones(&mut env.conn, None)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn weight_goal_closes_itself_once_crossed() {
    let mut env = common::setup().await;
    let day = Date::new(2026, 6, 10).unwrap();
    common::seed_weight(&mut env.conn, day, 105.3).await;
    milestones_service::create_milestone(
        &mut env.conn,
        &MilestoneInput::new("Дойти до 105").target(105.0, "кг"),
    )
    .await
    .unwrap();
    assert_eq!(
        milestones_service::dashboard_cards(&mut env.conn)
            .await
            .unwrap()[0]["status"],
        "active"
    );

    common::seed_weight(&mut env.conn, day + 1.day(), 104.1).await;
    let closed = milestones_service::reconcile_achieved(&mut env.conn)
        .await
        .unwrap();
    assert_eq!(closed.len(), 1);
    let card = &milestones_service::dashboard_cards(&mut env.conn)
        .await
        .unwrap()[0];
    let remaining = card["remaining"].as_f64().unwrap();
    assert!((remaining - -0.9).abs() < 0.01);
    assert_eq!(card["status"], "achieved");
    assert!(
        !milestones_service::list_milestones(&mut env.conn, Some("achieved"))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn weight_gain_goal_does_not_auto_close_below_target() {
    let mut env = common::setup().await;
    let day = Date::new(2026, 6, 10).unwrap();
    common::seed_weight(&mut env.conn, day, 75.0).await;
    common::seed_weight(&mut env.conn, day + 1.day(), 76.0).await;
    milestones_service::create_milestone(
        &mut env.conn,
        &MilestoneInput::new("Gain to 80").target(80.0, "kg"),
    )
    .await
    .unwrap();
    let closed = milestones_service::reconcile_achieved(&mut env.conn)
        .await
        .unwrap();
    assert!(closed.is_empty());
    let card = &milestones_service::dashboard_cards(&mut env.conn)
        .await
        .unwrap()[0];
    assert_eq!(card["status"], "active");

    common::seed_weight(&mut env.conn, day + 2.days(), 80.2).await;
    let closed = milestones_service::reconcile_achieved(&mut env.conn)
        .await
        .unwrap();
    assert_eq!(closed.len(), 1);
    let card = &milestones_service::dashboard_cards(&mut env.conn)
        .await
        .unwrap()[0];
    assert_eq!(card["status"], "achieved");
}

#[tokio::test]
async fn progress_guards_against_unit_domain_mismatch() {
    let mut env = common::setup().await;
    let day = Date::new(2026, 6, 10).unwrap();
    common::seed_weight(&mut env.conn, day, 86.1).await;
    let m = milestones_service::create_milestone(
        &mut env.conn,
        &MilestoneInput::new("Body fat under 15%")
            .domain("weight")
            .target(15.0, "%"),
    )
    .await
    .unwrap();
    let card = &milestones_service::dashboard_cards(&mut env.conn)
        .await
        .unwrap()[0];
    assert!(card["current"].is_null());
    assert!(card["remaining"].is_null());

    milestones_service::update_milestone(
        &mut env.conn,
        m.id,
        &MilestoneUpdate {
            target_unit: Some(Some("кг".to_string())),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let card = &milestones_service::dashboard_cards(&mut env.conn)
        .await
        .unwrap()[0];
    assert_eq!(card["current"], 86.1);

    milestones_service::update_milestone(
        &mut env.conn,
        m.id,
        &MilestoneUpdate {
            target_unit: Some(None),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let card = &milestones_service::dashboard_cards(&mut env.conn)
        .await
        .unwrap()[0];
    assert_eq!(card["current"], 86.1);
}

#[test]
fn weight_goal_pct_is_clamped_and_direction_aware() {
    assert_eq!(
        milestones_service::weight_goal_pct(Some(100.0), Some(94.0), Some(85.0)),
        Some(40)
    );
    assert_eq!(
        milestones_service::weight_goal_pct(Some(100.0), Some(110.0), Some(90.0)),
        Some(0)
    );
    assert_eq!(
        milestones_service::weight_goal_pct(Some(100.0), Some(80.0), Some(90.0)),
        Some(100)
    );
    assert_eq!(
        milestones_service::weight_goal_pct(Some(85.0), Some(80.0), Some(90.0)),
        None
    );
    assert!(milestones_service::unit_matches_domain(
        "weight",
        Some("kg")
    ));
    assert!(milestones_service::unit_matches_domain(
        "weight",
        Some("кг")
    ));
    assert!(!milestones_service::unit_matches_domain(
        "weight",
        Some("%")
    ));
    assert!(milestones_service::unit_matches_domain(
        "body_comp",
        Some("проценты")
    ));
}

#[tokio::test]
async fn body_fat_goal_prefers_bia_over_navy() {
    let mut env = common::setup().await;
    let day = Date::new(2026, 6, 10).unwrap();
    common::seed_weight(&mut env.conn, day, 88.0).await;
    vitals_weight::weight_service::upsert_body_measurement(
        &mut env.conn,
        day,
        Some(38.0),
        Some(85.0),
        None,
        None,
        false,
        false,
    )
    .await
    .unwrap();
    milestones_service::create_milestone(
        &mut env.conn,
        &MilestoneInput::new("Снизить жир до 12%")
            .domain("body_comp")
            .target(12.0, "%")
            .deadline(Some(day + 60.days())),
    )
    .await
    .unwrap();

    let card = &milestones_service::dashboard_cards(&mut env.conn)
        .await
        .unwrap()[0];
    let current = card["current"].as_f64().unwrap();
    assert!((current - 14.52).abs() < 0.1, "{current}");
    assert_eq!(card["source"], "navy");
    assert_eq!(card["as_of"], "2026-06-10");

    modules_service::set_module_enabled(&mut env.conn, None, "body_comp", true)
        .await
        .unwrap();
    vitals_weight::body_scan_service::save_scan(
        &mut env.conn,
        day + 1.day(),
        Some("InBody 770"),
        None,
        None,
        &[json!({"label": "Процент жира", "value": 15.5, "unit": "%"})],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    let card = &milestones_service::dashboard_cards(&mut env.conn)
        .await
        .unwrap()[0];
    assert_eq!(card["current"], 15.5);
    assert_eq!(card["source"], "bia");
    assert_eq!(card["as_of"], "2026-06-11");

    // A newer Navy tape does not steal the spot back from a BIA scan.
    vitals_weight::weight_service::upsert_body_measurement(
        &mut env.conn,
        day + 2.days(),
        Some(39.0),
        Some(90.0),
        None,
        None,
        false,
        false,
    )
    .await
    .unwrap();
    let card = &milestones_service::dashboard_cards(&mut env.conn)
        .await
        .unwrap()[0];
    assert_eq!(card["current"], 15.5);
}

// ── conflicts ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn conflict_rules_browse_filter_and_toggle() {
    let mut env = common::setup().await;
    for (code, rule_type, domain_a, domain_b, severity, category, params) in [
        (
            "r1",
            "timing_separation",
            "supplements",
            "labs",
            "warn",
            Some("absorption"),
            Some(json!({"hours": 4})),
        ),
        (
            "r2",
            "hard_block",
            "skincare",
            "skincare",
            "block",
            Some("dermatology"),
            None,
        ),
        (
            "r3",
            "soft_warn",
            "glp1",
            "nutrition",
            "info",
            None::<&str>,
            None,
        ),
    ] {
        env.conn
            .execute(
                "INSERT INTO conflict_rules \
                 (code, rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, params, category, active) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                vec![
                    code.into(),
                    rule_type.into(),
                    domain_a.into(),
                    SqlVal::Json(json!({})),
                    domain_b.into(),
                    SqlVal::Json(json!({})),
                    severity.into(),
                    format!("message {code}").into(),
                    params.map(SqlVal::Json).unwrap_or(SqlVal::NullJson),
                    category.map(SqlVal::from).unwrap_or(SqlVal::NullText),
                    true.into(),
                ],
            )
            .await
            .unwrap();
    }
    let rules = conflict_service::list_rules(&mut env.conn, Some("supplements"), None)
        .await
        .unwrap();
    assert_eq!(rules.len(), 1);
    let field_rules = conflict_service::list_rules(&mut env.conn, None, Some("block"))
        .await
        .unwrap();
    assert_eq!(field_rules.len(), 1);

    let block_rule_id = field_rules[0].int("id").unwrap();
    vitals_core::alerts_service::raise_alert(
        &mut env.conn,
        "skincare",
        "block",
        "Not together",
        &format!("conflict:{block_rule_id}"),
        "skincare:retinoid",
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        conflict_service::get_firing_rule_ids(&mut env.conn)
            .await
            .unwrap(),
        vec![block_rule_id]
    );

    let view = conflict_service::collect(&mut env.conn, Some("supplements"), None)
        .await
        .unwrap();
    assert_eq!(view["total_count"], 1);
    assert_eq!(view["rules"][0]["hours"], 4);
    assert_eq!(view["firing_count"], 0);

    let all = conflict_service::collect(&mut env.conn, None, None)
        .await
        .unwrap();
    assert_eq!(all["total_count"], 3);
    assert_eq!(all["ordered_categories"][0], "absorption");
    assert!(all["ordered_categories"]
        .as_array()
        .unwrap()
        .contains(&json!("dermatology")));
    assert!(all["all_domains"]
        .as_array()
        .unwrap()
        .contains(&json!("labs")));

    assert!(
        conflict_service::toggle_rule(&mut env.conn, block_rule_id, false)
            .await
            .unwrap()
            .is_some()
    );
    assert!(!conflict_service::toggle_rule(&mut env.conn, 99999, false)
        .await
        .unwrap()
        .is_some());
}

// ── nav status ──────────────────────────────────────────────────────────────

fn garmin_row(date: Date, sleep_seconds: Option<i64>, readiness: Option<i64>) -> Vec<SqlVal> {
    vec![
        date.into(),
        "garmin".into(),
        "garmin_api".into(),
        sleep_seconds.map(SqlVal::from).unwrap_or(SqlVal::NullInt),
        readiness.map(SqlVal::from).unwrap_or(SqlVal::NullInt),
    ]
}

#[tokio::test]
async fn rail_reports_weight_and_weekly_direction() {
    let mut env = common::setup().await;
    let today = today_local();
    common::seed_weight(&mut env.conn, today - 9.days(), 87.0).await;
    common::seed_weight(&mut env.conn, today, 86.1).await;

    let rows = nav_status_service::rail_stats_raw(&mut env.conn, None).await;
    let weight = rows.iter().find(|r| r.key == "weight").expect("weight row");
    assert!((weight.weight_kg.unwrap() - 86.1).abs() < 1e-9);
    assert!((weight.delta_kg.unwrap() - -0.7).abs() < 0.05);
    assert_eq!(weight.tone, "good");

    let phrased = nav_status_service::rail_stats(&mut env.conn, None).await;
    let weight = phrased.iter().find(|r| r.key == "weight").unwrap();
    assert!(weight.value.starts_with("86.1"));
    assert_eq!(weight.sub, "−0.7");
    assert_eq!(weight.tone, "good");
}

#[tokio::test]
async fn rail_reports_quiet_sources_and_sleep() {
    let mut env = common::setup().await;
    let today = today_local();
    env.conn
        .execute(
            "INSERT INTO garmin_daily (date, domain, source, sleep_seconds, training_readiness) VALUES (?, ?, ?, ?, ?)",
            garmin_row(today - 6.days(), Some(7 * 3600), None),
        )
        .await
        .unwrap();
    let rows = nav_status_service::rail_stats_raw(&mut env.conn, None).await;
    let recovery = rows.iter().find(|r| r.key == "recovery").unwrap();
    assert_eq!(recovery.tone, "warn");
    assert_eq!(recovery.days_since, Some(6));
    let phrased = nav_status_service::rail_stats(&mut env.conn, None).await;
    let recovery = phrased.iter().find(|r| r.key == "recovery").unwrap();
    assert!(recovery.value.contains('6'));

    env.conn
        .execute(
            "INSERT INTO garmin_daily (date, domain, source, sleep_seconds, training_readiness) VALUES (?, ?, ?, ?, ?)",
            garmin_row(today, Some(7 * 3600 + 20 * 60), Some(62)),
        )
        .await
        .unwrap();
    let rows = nav_status_service::rail_stats_raw(&mut env.conn, None).await;
    let recovery = rows.iter().find(|r| r.key == "recovery").unwrap();
    assert_eq!(recovery.sleep_seconds, Some(26400));
    assert_eq!(recovery.readiness, Some(62));
    assert_eq!(recovery.days_since, None);
    assert_eq!(nav_status_service::phrase(recovery).value, "7:20");
    assert!(nav_status_service::phrase(recovery).sub.contains("62"));
}

#[tokio::test]
async fn rail_skips_disabled_and_missing_domains() {
    let mut env = common::setup().await;
    assert!(nav_status_service::rail_stats(&mut env.conn, None)
        .await
        .is_empty());
    let today = today_local();
    env.conn
        .execute(
            "INSERT INTO garmin_daily (date, domain, source, sleep_seconds) VALUES (?, ?, ?, ?)",
            params![today, "garmin", "garmin_api", 7 * 3600],
        )
        .await
        .unwrap();
    let enabled = common::modules_with(&[("weight", true), ("garmin", false)]);
    assert!(
        nav_status_service::rail_stats(&mut env.conn, Some(&enabled))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn more_stats_carry_module_numbers() {
    let mut env = common::setup().await;
    let today = today_local();
    common::seed_weight(&mut env.conn, today, 86.14).await;
    env.conn
        .execute(
            "INSERT INTO garmin_daily (date, domain, source, sleep_seconds, sleep_score, hrv_avg) VALUES (?, ?, ?, ?, ?, ?)",
            params![today, "garmin", "garmin_api", 7 * 3600, 84, 51.6],
        )
        .await
        .unwrap();
    env.conn
        .execute(
            "INSERT INTO supplements (domain, source, name, key, active) VALUES (?, ?, ?, ?, ?)",
            params!["supplements", "manual", "Creatine", "creatine", true],
        )
        .await
        .unwrap();

    let stats = nav_status_service::more_stats_raw(&mut env.conn, Some(&common::all_on()))
        .await
        .unwrap();
    assert_eq!(stats["weight"]["weight_kg"], 86.1);
    assert_eq!(stats["garmin"]["sleep_score"], 84);
    assert_eq!(stats["garmin"]["hrv"], 52);
    assert_eq!(stats["supplements"]["active"], 1);
    assert!(stats["settings"]["enabled"].as_i64().unwrap() > 0);
    assert_eq!(
        stats["settings"]["total"].as_u64().unwrap(),
        modules_service::MODULE_REGISTRY.len() as u64
    );
}

#[tokio::test]
async fn more_stats_labs_out_of_range_matches_labs_grouping() {
    let mut env = common::setup().await;
    let now = vitals_core::timeutils::now_local();
    // Catalog sets a tighter range than the stale stored flag.
    vitals_labs::labs_service::create_marker(
        &mut env.conn,
        vitals_labs::labs_types::MarkerInput {
            name: "CatalogUpdated".to_string(),
            unit: Some("u1".to_string()),
            ref_low: Some(1.0),
            ref_high: Some(10.0),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    // Max date (day 0): normal stored flag, but effective flag is high via catalog.
    env.conn
        .execute(
            "INSERT INTO lab_results (date, domain, source, marker, value, unit, ref_low, ref_high, flag, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                jiff::civil::date(2026, 6, 10),
                "labs",
                "manual",
                "CatalogUpdated",
                15.0,
                "u1",
                vitals_core::db::SqlVal::NullFloat,
                vitals_core::db::SqlVal::NullFloat,
                "normal",
                now,
                now
            ],
        )
        .await
        .unwrap();
    // 2 days earlier (inside the 7-day latest window): also high.
    env.conn
        .execute(
            "INSERT INTO lab_results (date, domain, source, marker, value, unit, ref_low, ref_high, flag, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                jiff::civil::date(2026, 6, 8),
                "labs",
                "manual",
                "WindowHigh",
                20.0,
                "u1",
                1.0,
                10.0,
                "high",
                now,
                now
            ],
        )
        .await
        .unwrap();
    // Older than 7 days: high, must not inflate latest out_of_range count.
    env.conn
        .execute(
            "INSERT INTO lab_results (date, domain, source, marker, value, unit, ref_low, ref_high, flag, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                jiff::civil::date(2026, 3, 1),
                "labs",
                "manual",
                "OldHigh",
                30.0,
                "u1",
                1.0,
                10.0,
                "high",
                now,
                now
            ],
        )
        .await
        .unwrap();

    let view = vitals_labs::labs_service::collect(&mut env.conn)
        .await
        .unwrap();
    let stats = nav_status_service::more_stats_raw(&mut env.conn, Some(&common::all_on()))
        .await
        .unwrap();
    assert_eq!(view["outOfRangeCount"], 2);
    assert_eq!(stats["labs"]["out_of_range"], view["outOfRangeCount"]);
}

#[tokio::test]
async fn maintain_phase_controls_weight_tone_and_pauses_weight_loss_goals() {
    use vitals_settings::weight_phase::{self, WeightPhase};
    use vitals_weight::weight_service;

    let mut env = common::setup().await;
    let today = today_local();
    // Rising slightly from 80.6 to 81.4 over 10 days (ma7 around 81.0, delta positive).
    for i in (0..=10i64).rev() {
        let kg = 80.6 + (10 - i) as f64 * 0.08;
        common::seed_weight(&mut env.conn, today - i.days(), kg).await;
    }

    // Active weight-loss goal (start 80.6, target 75.0) and gain goal (target 85.0).
    let loss_goal = milestones_service::create_milestone(
        &mut env.conn,
        &MilestoneInput::new("Cut target")
            .domain("weight")
            .target(75.0, "kg")
            .deadline(Some(today + 60.days())),
    )
    .await
    .unwrap();
    let gain_goal = milestones_service::create_milestone(
        &mut env.conn,
        &MilestoneInput::new("Gain target")
            .domain("weight")
            .target(85.0, "kg")
            .deadline(Some(today + 60.days())),
    )
    .await
    .unwrap();

    // In goal mode: positive delta is bad, neither goal is paused.
    let rail_goal =
        nav_status_service::rail_stats_raw(&mut env.conn, Some(&common::all_on())).await;
    let w_goal = rail_goal.iter().find(|s| s.key == "weight").unwrap();
    assert_eq!(w_goal.tone, "bad");
    let dash_goal = weight_service::collect(&mut env.conn, false, false, false, "en")
        .await
        .unwrap();
    assert_eq!(dash_goal["week_delta_tone"], "bad");
    let cards_goal = milestones_service::dashboard_cards(&mut env.conn)
        .await
        .unwrap();
    assert_eq!(
        cards_goal.iter().find(|c| c["id"] == loss_goal.id).unwrap()["paused"],
        false
    );

    // Maintain mode with ma7 inside 80.0..=82.0: tone is neutral even with positive delta;
    // weight-loss goal is paused without mutating DB status; gain goal is not paused.
    let inside = WeightPhase::new("maintain", Some(80.0), Some(82.0)).unwrap();
    weight_phase::set(&mut env.conn, &inside).await.unwrap();
    let rail_in = nav_status_service::rail_stats_raw(&mut env.conn, Some(&common::all_on())).await;
    let w_in = rail_in.iter().find(|s| s.key == "weight").unwrap();
    assert_eq!(w_in.tone, "");
    let dash_in = weight_service::collect(&mut env.conn, false, false, false, "en")
        .await
        .unwrap();
    assert_eq!(dash_in["week_delta_tone"], "");
    assert_eq!(dash_in["weight_phase"]["mode"], "maintain");
    let cards_in = milestones_service::dashboard_cards(&mut env.conn)
        .await
        .unwrap();
    assert_eq!(
        cards_in.iter().find(|c| c["id"] == loss_goal.id).unwrap()["paused"],
        true
    );
    assert_eq!(
        cards_in.iter().find(|c| c["id"] == gain_goal.id).unwrap()["paused"],
        false
    );
    let stored = milestones_service::get_milestone(&mut env.conn, loss_goal.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "active");

    // Maintain mode with ma7 above 78.0..=79.5: tone is bad regardless of delta sign.
    let outside = WeightPhase::new("maintain", Some(78.0), Some(79.5)).unwrap();
    weight_phase::set(&mut env.conn, &outside).await.unwrap();
    let rail_out = nav_status_service::rail_stats_raw(&mut env.conn, Some(&common::all_on())).await;
    let w_out = rail_out.iter().find(|s| s.key == "weight").unwrap();
    assert_eq!(w_out.tone, "bad");
    let dash_out = weight_service::collect(&mut env.conn, false, false, false, "en")
        .await
        .unwrap();
    assert_eq!(dash_out["week_delta_tone"], "bad");

    // Pure helper check: negative delta inside corridor is neutral, not good.
    assert_eq!(
        weight_service::weight_change_tone(&inside, Some(81.0), Some(-0.5)),
        ""
    );
    assert_eq!(
        weight_service::weight_change_tone(&outside, Some(81.0), Some(-0.5)),
        "bad"
    );
    assert_eq!(
        weight_service::weight_change_tone(&WeightPhase::Goal, Some(81.0), Some(-0.5)),
        "good"
    );
}
