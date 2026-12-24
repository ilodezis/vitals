use async_trait::async_trait;
use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::{Mutex, MutexGuard};
use vitals_core::alerts_service;
use vitals_core::conflict_catalog::sync_catalog;
use vitals_core::conflict_engine::{
    alert_entity_ref, clear_domain_resolvers, enforce, enforce_day_end, evaluate, matches,
    reconcile, register_domain_resolver, DomainResolver, Violation,
};
use vitals_core::conflict_registrations::register_all_resolvers;
use vitals_core::db::{Conn, Db, DbRowHelpers, SqlVal};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::migrate::migrate;
use vitals_core::params;
use vitals_core::timeutils::today_local;

static TEST_LOCK: Mutex<()> = Mutex::const_new(());

async fn serial() -> MutexGuard<'static, ()> {
    let guard = TEST_LOCK.lock().await;
    clear_domain_resolvers();
    guard
}

async fn fresh() -> (Db, Conn) {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    let conn = db.acquire().await.expect("acquire");
    (db, conn)
}

fn m(cond: Value, item: Value) -> bool {
    matches(&cond, &item)
}

// ── Backward compatibility: plain scalar equality ────────────────────────────

#[test]
fn scalar_equality_matches() {
    assert!(m(
        json!({"key": "iron", "active": true}),
        json!({"key": "iron", "active": true})
    ));
}

#[test]
fn scalar_equality_mismatch() {
    assert!(!m(json!({"key": "iron"}), json!({"key": "zinc"})));
}

#[test]
fn scalar_equality_missing_key_does_not_match() {
    assert!(!m(json!({"active": true}), json!({"key": "iron"})));
}

#[test]
fn empty_condition_matches_any_item() {
    assert!(m(json!({}), json!({"anything": 1})));
    assert!(m(json!({}), json!({})));
}

// ── Comparison operators ─────────────────────────────────────────────────────

#[test]
fn gt() {
    assert!(m(json!({"dose_mg": {"$gt": 2.0}}), json!({"dose_mg": 2.5})));
    assert!(!m(
        json!({"dose_mg": {"$gt": 2.0}}),
        json!({"dose_mg": 2.0})
    ));
    assert!(!m(
        json!({"dose_mg": {"$gt": 2.0}}),
        json!({"dose_mg": 1.0})
    ));
}

#[test]
fn gte() {
    assert!(m(
        json!({"dose_mg": {"$gte": 2.0}}),
        json!({"dose_mg": 2.0})
    ));
    assert!(!m(
        json!({"dose_mg": {"$gte": 2.0}}),
        json!({"dose_mg": 1.9})
    ));
}

#[test]
fn lt() {
    assert!(m(
        json!({"calories": {"$lt": 4000}}),
        json!({"calories": 3999})
    ));
    assert!(!m(
        json!({"calories": {"$lt": 4000}}),
        json!({"calories": 4000})
    ));
}

#[test]
fn lte() {
    assert!(m(json!({"value": {"$lte": 5.0}}), json!({"value": 5.0})));
    assert!(!m(json!({"value": {"$lte": 5.0}}), json!({"value": 5.1})));
}

#[test]
fn combined_range_on_one_field() {
    let cond = json!({"value": {"$gt": 5.0, "$lte": 10.0}});
    assert!(m(cond.clone(), json!({"value": 7})));
    assert!(m(cond.clone(), json!({"value": 10.0})));
    assert!(!m(cond.clone(), json!({"value": 5.0})));
    assert!(!m(cond, json!({"value": 10.1})));
}

#[test]
fn comparison_missing_field_never_matches() {
    assert!(!m(json!({"dose_mg": {"$gt": 2.0}}), json!({})));
}

#[test]
fn comparison_type_mismatch_is_safe_no_crash() {
    assert!(!m(
        json!({"dose_mg": {"$gt": 2.0}}),
        json!({"dose_mg": "a lot"})
    ));
}

// ── Membership operators ─────────────────────────────────────────────────────

#[test]
fn in_operator() {
    assert!(m(
        json!({"marker": {"$in": ["Калий", "Натрий"]}}),
        json!({"marker": "Калий"})
    ));
    assert!(!m(
        json!({"marker": {"$in": ["Калий", "Натрий"]}}),
        json!({"marker": "Кальций"})
    ));
}

#[test]
fn nin_operator() {
    assert!(m(
        json!({"marker": {"$nin": ["Калий"]}}),
        json!({"marker": "Кальций"})
    ));
    assert!(!m(
        json!({"marker": {"$nin": ["Калий"]}}),
        json!({"marker": "Калий"})
    ));
}

// ── Presence / substring operators ──────────────────────────────────────────

#[test]
fn exists_true() {
    assert!(m(
        json!({"dose_mg": {"$exists": true}}),
        json!({"dose_mg": 5})
    ));
    assert!(!m(json!({"dose_mg": {"$exists": true}}), json!({})));
    assert!(!m(
        json!({"dose_mg": {"$exists": true}}),
        json!({"dose_mg": null})
    ));
}

#[test]
fn exists_false() {
    assert!(m(json!({"dose_mg": {"$exists": false}}), json!({})));
    assert!(!m(
        json!({"dose_mg": {"$exists": false}}),
        json!({"dose_mg": 5})
    ));
}

#[test]
fn contains_operator() {
    assert!(m(
        json!({"note": {"$contains": "grapefruit"}}),
        json!({"note": "avoid grapefruit juice"})
    ));
    assert!(!m(
        json!({"note": {"$contains": "grapefruit"}}),
        json!({"note": "plain water"})
    ));
    assert!(!m(json!({"note": {"$contains": "grapefruit"}}), json!({})));
}

// ── Top-level logic: $any (OR) / $all (AND) / $not ──────────────────────────

#[test]
fn any_or() {
    let cond = json!({"$any": [{"key": "iron"}, {"key": "ferrous_sulfate"}]});
    assert!(m(cond.clone(), json!({"key": "iron"})));
    assert!(m(cond.clone(), json!({"key": "ferrous_sulfate"})));
    assert!(!m(cond, json!({"key": "zinc"})));
}

#[test]
fn all_and() {
    let cond = json!({"$all": [{"key": "iron"}, {"active": true}]});
    assert!(m(cond.clone(), json!({"key": "iron", "active": true})));
    assert!(!m(cond, json!({"key": "iron", "active": false})));
}

#[test]
fn not_operator() {
    let cond = json!({"$not": {"active": true}});
    assert!(m(cond.clone(), json!({"key": "iron", "active": false})));
    assert!(m(cond.clone(), json!({"key": "iron"})));
    assert!(!m(cond, json!({"key": "iron", "active": true})));
}

#[test]
fn logic_combined_with_plain_fields() {
    let cond = json!({"active": true, "$any": [{"key": "iron"}, {"key": "ferrous_sulfate"}]});
    assert!(m(cond.clone(), json!({"key": "iron", "active": true})));
    assert!(!m(cond.clone(), json!({"key": "iron", "active": false})));
    assert!(!m(cond, json!({"key": "zinc", "active": true})));
}

#[test]
fn nested_any_of_all() {
    let cond = json!({
        "$any": [
            {"$all": [{"key": "iron"}, {"dose_mg": {"$gte": 45}}]},
            {"key": "vitamin_c", "dose_mg": {"$gte": 1000}}
        ]
    });
    assert!(m(cond.clone(), json!({"key": "iron", "dose_mg": 50})));
    assert!(!m(cond.clone(), json!({"key": "iron", "dose_mg": 20})));
    assert!(m(cond, json!({"key": "vitamin_c", "dose_mg": 1200})));
}

#[test]
fn violation_to_dict_shape_matches_python() {
    let v = Violation {
        rule_id: Some(7),
        rule_type: "hard_block".into(),
        severity: "block".into(),
        message: "msg".into(),
        domain_a: "supplements".into(),
        domain_b: "labs".into(),
        params: json!({"hours": 2}),
        category: Some("lab_safety".into()),
        source: None,
        evidence: Some("A".into()),
        entity_refs: vec!["supplement:iron".into(), "supplement:zinc".into()],
    };
    let d = v.to_dict();
    let obj = d.as_object().unwrap();
    for key in [
        "rule_id",
        "rule_type",
        "severity",
        "message",
        "domain_a",
        "domain_b",
        "params",
        "category",
        "source",
        "evidence",
    ] {
        assert!(obj.contains_key(key), "missing key {key}");
    }
    assert!(!obj.contains_key("entity_refs"));
    assert_eq!(d["rule_id"], json!(7));
    assert_eq!(d["source"], Value::Null);
    assert_eq!(d["entity_refs"], Value::Null);
    assert_eq!(
        alert_entity_ref(&v, "fallback"),
        "supplement:iron,supplement:zinc"
    );
    let empty = Violation {
        entity_refs: vec![],
        ..v.clone()
    };
    assert_eq!(alert_entity_ref(&empty, "fallback"), "fallback");
    assert_eq!(v.alert_key(), "conflict:7");
    assert!(v.is_blocking());
}

// ── DB helpers ───────────────────────────────────────────────────────────────

struct StaticResolver(Vec<Value>);

#[async_trait]
impl DomainResolver for StaticResolver {
    async fn resolve(&self, _conn: &mut Conn) -> CoreResult<Vec<Value>> {
        Ok(self.0.clone())
    }
}

#[allow(clippy::too_many_arguments)]
async fn insert_rule(
    conn: &mut Conn,
    rule_type: &str,
    domain_a: &str,
    condition_a: Value,
    domain_b: &str,
    condition_b: Value,
    severity: &str,
    message: &str,
    params: Option<Value>,
    category: Option<&str>,
    source: Option<&str>,
    evidence: Option<&str>,
) -> i64 {
    conn.insert(
        "INSERT INTO conflict_rules \
         (rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, \
          params, category, source, evidence, active) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        vec![
            rule_type.into(),
            domain_a.into(),
            SqlVal::Json(condition_a),
            domain_b.into(),
            SqlVal::Json(condition_b),
            severity.into(),
            message.into(),
            SqlVal::json_opt(params),
            SqlVal::text_opt(category.map(str::to_string)),
            SqlVal::text_opt(source.map(str::to_string)),
            SqlVal::text_opt(evidence.map(str::to_string)),
            true.into(),
        ],
    )
    .await
    .unwrap()
}

async fn add_lab_result(
    conn: &mut Conn,
    on_date: Date,
    marker: &str,
    value: f64,
    unit: Option<&str>,
    ref_low: Option<f64>,
    ref_high: Option<f64>,
) -> i64 {
    conn.insert(
        "INSERT INTO lab_results \
         (marker, value, unit, ref_low, ref_high, flag, date, domain, source) \
         VALUES (?, ?, ?, ?, ?, NULL, ?, 'labs', 'manual') RETURNING id",
        vec![
            marker.into(),
            value.into(),
            SqlVal::text_opt(unit.map(str::to_string)),
            SqlVal::float_opt(ref_low),
            SqlVal::float_opt(ref_high),
            on_date.into(),
        ],
    )
    .await
    .unwrap()
}

async fn add_supplement(
    conn: &mut Conn,
    name: &str,
    key: &str,
    timing: Option<&str>,
    active: bool,
) -> i64 {
    conn.insert(
        "INSERT INTO supplements (domain, source, name, \"key\", timing, active) \
         VALUES ('supplements', 'manual', ?, ?, ?, ?) RETURNING id",
        vec![
            name.into(),
            key.into(),
            SqlVal::text_opt(timing.map(str::to_string)),
            active.into(),
        ],
    )
    .await
    .unwrap()
}

async fn add_glp1_phase(conn: &mut Conn, start_date: Date, drug: &str, dose_mg: f64) -> i64 {
    conn.insert(
        "INSERT INTO glp1_dose_phases (domain, source, start_date, drug, dose_mg) \
         VALUES ('glp1', 'manual', ?, ?, ?) RETURNING id",
        vec![start_date.into(), drug.into(), dose_mg.into()],
    )
    .await
    .unwrap()
}

async fn add_meal(
    conn: &mut Conn,
    on_date: Date,
    name: &str,
    calories: f64,
    protein_g: f64,
) -> i64 {
    conn.insert(
        "INSERT INTO meal_logs (name, calories, protein_g, date, domain, source) \
         VALUES (?, ?, ?, ?, 'nutrition', 'manual') RETURNING id",
        vec![
            name.into(),
            calories.into(),
            protein_g.into(),
            on_date.into(),
        ],
    )
    .await
    .unwrap()
}

async fn active_count(conn: &mut Conn, domain: Option<&str>) -> usize {
    alerts_service::list_active(conn, domain)
        .await
        .unwrap()
        .len()
}

// ── day_end_only rules ────────────────────────────────────────────────────────

#[tokio::test]
async fn day_end_only_rule_skipped_by_default() {
    let _guard = serial().await;
    let (_db, mut conn) = fresh().await;
    register_all_resolvers();
    insert_rule(
        &mut conn,
        "soft_warn",
        "supplements",
        json!({"key": "potassium", "active": true}),
        "labs",
        json!({"marker": "Калий", "value": {"$gt": 5.0}}),
        "warn",
        "test day-end rule",
        Some(json!({"day_end_only": true})),
        None,
        None,
        None,
    )
    .await;
    add_lab_result(
        &mut conn,
        today_local(),
        "Калий",
        5.5,
        None,
        Some(3.5),
        Some(5.1),
    )
    .await;

    let live = evaluate(
        &mut conn,
        "supplements",
        Some(json!({"key": "potassium", "active": true})),
        false,
    )
    .await
    .unwrap();
    assert!(live.is_empty());

    let day_end = evaluate(
        &mut conn,
        "supplements",
        Some(json!({"key": "potassium", "active": true})),
        true,
    )
    .await
    .unwrap();
    assert_eq!(day_end.len(), 1);
    assert_eq!(day_end[0].message, "test day-end rule");
}

#[tokio::test]
async fn glp1_low_intake_rules_skip_mid_day_but_fire_at_day_end() {
    let _guard = serial().await;
    let (_db, mut conn) = fresh().await;
    register_all_resolvers();
    sync_catalog(&mut conn).await.unwrap();
    add_glp1_phase(&mut conn, today_local(), "semaglutide", 1.0).await;
    add_meal(&mut conn, today_local(), "breakfast", 300.0, 20.0).await;

    let live = evaluate(&mut conn, "nutrition", None, false).await.unwrap();
    assert!(
        !live
            .iter()
            .any(|v| v.message.to_lowercase().contains("низкое")),
        "a partial-day total must not raise the low-calorie/protein warnings"
    );

    let day_end = evaluate(&mut conn, "nutrition", None, true).await.unwrap();
    let messages: Vec<&str> = day_end.iter().map(|v| v.message.as_str()).collect();
    assert!(
        messages
            .iter()
            .any(|m| m.contains("Очень низкое потребление калорий")),
        "messages: {messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.contains("Низкое потребление белка")),
        "messages: {messages:?}"
    );
}

#[tokio::test]
async fn low_protein_rule_ignores_a_day_with_nothing_logged() {
    let _guard = serial().await;
    let (_db, mut conn) = fresh().await;
    register_all_resolvers();
    sync_catalog(&mut conn).await.unwrap();
    add_glp1_phase(&mut conn, today_local(), "semaglutide", 1.0).await;

    let empty = evaluate(&mut conn, "nutrition", None, true).await.unwrap();
    assert!(!empty
        .iter()
        .any(|v| v.message.contains("Низкое потребление белка")));

    add_meal(&mut conn, today_local(), "protein-light lunch", 500.0, 40.0).await;
    let logged = evaluate(&mut conn, "nutrition", None, true).await.unwrap();
    assert!(logged
        .iter()
        .any(|v| v.message.contains("Низкое потребление белка")));
}

// ── enforce_day_end: raises AND auto-clears ─────────────────────────────────

#[tokio::test]
async fn enforce_day_end_raises_the_alert_when_violated() {
    let _guard = serial().await;
    let (_db, mut conn) = fresh().await;
    register_all_resolvers();
    insert_rule(
        &mut conn,
        "soft_warn",
        "supplements",
        json!({"key": "potassium", "active": true}),
        "labs",
        json!({"marker": "Калий", "value": {"$gt": 5.0}}),
        "warn",
        "test day-end rule",
        Some(json!({"day_end_only": true})),
        None,
        None,
        None,
    )
    .await;
    add_supplement(&mut conn, "Potassium", "potassium", None, true).await;
    add_lab_result(
        &mut conn,
        today_local(),
        "Калий",
        5.5,
        None,
        Some(3.5),
        Some(5.1),
    )
    .await;
    enforce_day_end(&mut conn, "supplements", "day:1")
        .await
        .unwrap();
    let active = alerts_service::list_active(&mut conn, Some("supplements"))
        .await
        .unwrap();
    assert!(active
        .iter()
        .any(|a| a.str("message").as_deref() == Some("test day-end rule")));
}

#[tokio::test]
async fn enforce_day_end_auto_clears_once_no_longer_violated() {
    let _guard = serial().await;
    let (_db, mut conn) = fresh().await;
    register_all_resolvers();
    insert_rule(
        &mut conn,
        "soft_warn",
        "supplements",
        json!({"key": "potassium", "active": true}),
        "labs",
        json!({"marker": "Калий", "value": {"$gt": 5.0}}),
        "warn",
        "test day-end rule",
        Some(json!({"day_end_only": true})),
        None,
        None,
        None,
    )
    .await;
    add_supplement(&mut conn, "Potassium", "potassium", None, true).await;
    add_lab_result(
        &mut conn,
        today_local(),
        "Калий",
        5.5,
        None,
        Some(3.5),
        Some(5.1),
    )
    .await;
    enforce_day_end(&mut conn, "supplements", "day:1")
        .await
        .unwrap();
    assert!(alerts_service::list_active(&mut conn, Some("supplements"))
        .await
        .unwrap()
        .iter()
        .any(|a| a.str("message").as_deref() == Some("test day-end rule")));

    add_lab_result(
        &mut conn,
        today_local().checked_add(1.day()).unwrap(),
        "Калий",
        4.0,
        None,
        Some(3.5),
        Some(5.1),
    )
    .await;
    enforce_day_end(&mut conn, "supplements", "day:2")
        .await
        .unwrap();
    let active = alerts_service::list_active(&mut conn, Some("supplements"))
        .await
        .unwrap();
    assert!(!active
        .iter()
        .any(|a| a.str("message").as_deref() == Some("test day-end rule")));
}

// ── Timing-separation slot gating ───────────────────────────────────────────

async fn seed_iron_zinc_timing_rule(conn: &mut Conn) -> i64 {
    insert_rule(
        conn,
        "timing_separation",
        "supplements",
        json!({"key": "iron", "active": true}),
        "supplements",
        json!({"key": "zinc", "active": true}),
        "warn",
        "Железо и цинк конкурируют за всасывание — разнести на 2+ часа.",
        Some(json!({"hours": 2})),
        None,
        None,
        None,
    )
    .await
}

#[tokio::test]
async fn timing_separation_fires_when_same_slot() {
    let _guard = serial().await;
    let (_db, mut conn) = fresh().await;
    register_all_resolvers();
    seed_iron_zinc_timing_rule(&mut conn).await;
    add_supplement(&mut conn, "Iron", "iron", Some("утро"), true).await;
    add_supplement(&mut conn, "Zinc", "zinc", Some("утро"), true).await;
    let violations = evaluate(&mut conn, "supplements", None, false)
        .await
        .unwrap();
    assert!(violations
        .iter()
        .any(|v| v.rule_type == "timing_separation"));
}

#[tokio::test]
async fn timing_separation_silent_when_different_slot() {
    let _guard = serial().await;
    let (_db, mut conn) = fresh().await;
    register_all_resolvers();
    seed_iron_zinc_timing_rule(&mut conn).await;
    add_supplement(&mut conn, "Iron", "iron", Some("утро"), true).await;
    add_supplement(&mut conn, "Zinc", "zinc", Some("вечер"), true).await;
    let violations = evaluate(&mut conn, "supplements", None, false)
        .await
        .unwrap();
    assert!(!violations
        .iter()
        .any(|v| v.rule_type == "timing_separation"));
}

#[tokio::test]
async fn timing_separation_silent_when_slot_unknown() {
    let _guard = serial().await;
    let (_db, mut conn) = fresh().await;
    register_all_resolvers();
    seed_iron_zinc_timing_rule(&mut conn).await;
    add_supplement(&mut conn, "Iron", "iron", None, true).await;
    add_supplement(&mut conn, "Zinc", "zinc", None, true).await;
    let violations = evaluate(&mut conn, "supplements", None, false)
        .await
        .unwrap();
    assert!(!violations
        .iter()
        .any(|v| v.rule_type == "timing_separation"));
}

// ── Operator-based rules, metadata, override ────────────────────────────────

async fn seed_potassium_rule(
    conn: &mut Conn,
    severity: &str,
    message: &str,
    category: Option<&str>,
    source: Option<&str>,
    evidence: Option<&str>,
) -> i64 {
    insert_rule(
        conn,
        "hard_block",
        "supplements",
        json!({"key": "potassium", "active": true}),
        "labs",
        json!({"marker": "Калий", "value": {"$gt": 5.0}}),
        severity,
        message,
        None,
        category,
        source,
        evidence,
    )
    .await
}

#[tokio::test]
async fn operator_rule_fires_on_lab_value_threshold() {
    let _guard = serial().await;
    let (_db, mut conn) = fresh().await;
    register_all_resolvers();
    seed_potassium_rule(
        &mut conn,
        "block",
        "Гиперкалиемия — препараты калия противопоказаны.",
        None,
        None,
        None,
    )
    .await;
    add_lab_result(
        &mut conn,
        today_local(),
        "Калий",
        5.5,
        None,
        Some(3.5),
        Some(5.1),
    )
    .await;
    let result = enforce(
        &mut conn,
        "supplements",
        Some(json!({"key": "potassium", "active": true})),
        false,
        "supplement:potassium",
        false,
    )
    .await;
    match result {
        Err(CoreError::ConflictBlocked {
            message,
            violations,
            ..
        }) => {
            assert_eq!(message, "Гиперкалиемия — препараты калия противопоказаны.");
            assert_eq!(violations.len(), 1);
        }
        other => panic!("expected ConflictBlocked, got {other:?}"),
    }
    assert_eq!(active_count(&mut conn, Some("supplements")).await, 0);

    // Save anyway (override) proceeds and stamps override_at on the alert.
    let violations = enforce(
        &mut conn,
        "supplements",
        Some(json!({"key": "potassium", "active": true})),
        true,
        "supplement:potassium",
        false,
    )
    .await
    .unwrap();
    assert_eq!(violations.len(), 1);
    let active = alerts_service::list_active(&mut conn, Some("supplements"))
        .await
        .unwrap();
    assert_eq!(active.len(), 1);
    assert!(active[0].datetime("override_at").is_some());
}

#[tokio::test]
async fn violation_carries_catalog_metadata() {
    let _guard = serial().await;
    let (_db, mut conn) = fresh().await;
    register_all_resolvers();
    seed_potassium_rule(
        &mut conn,
        "block",
        "test",
        Some("lab_safety"),
        Some("NIH reference"),
        Some("A"),
    )
    .await;
    add_lab_result(
        &mut conn,
        today_local(),
        "Калий",
        5.5,
        None,
        Some(3.5),
        Some(5.1),
    )
    .await;
    let violations = evaluate(
        &mut conn,
        "supplements",
        Some(json!({"key": "potassium", "active": true})),
        false,
    )
    .await
    .unwrap();
    assert_eq!(violations.len(), 1);
    let v = &violations[0];
    assert_eq!(v.category.as_deref(), Some("lab_safety"));
    assert_eq!(v.source.as_deref(), Some("NIH reference"));
    assert_eq!(v.evidence.as_deref(), Some("A"));
    assert_eq!(v.to_dict()["category"], json!("lab_safety"));
    // The proposed item carried no `ref`, so no entity refs are collected —
    // matching the Python engine when the catalog row is not resolved.
    assert!(v.entity_refs.is_empty());
}

#[tokio::test]
async fn operator_rule_silent_when_lab_value_below_threshold() {
    let _guard = serial().await;
    let (_db, mut conn) = fresh().await;
    register_all_resolvers();
    seed_potassium_rule(
        &mut conn,
        "block",
        "Гиперкалиемия — препараты калия противопоказаны.",
        None,
        None,
        None,
    )
    .await;
    add_lab_result(
        &mut conn,
        today_local(),
        "Калий",
        4.2,
        None,
        Some(3.5),
        Some(5.1),
    )
    .await;
    let violations = enforce(
        &mut conn,
        "supplements",
        Some(json!({"key": "potassium", "active": true})),
        false,
        "supplement:potassium",
        false,
    )
    .await
    .unwrap();
    assert!(violations.is_empty());
}

#[tokio::test]
async fn stale_lab_result_downgrades_to_note_with_date() {
    let _guard = serial().await;
    let (_db, mut conn) = fresh().await;
    register_all_resolvers();
    seed_potassium_rule(&mut conn, "block", "Гиперкалиемия", None, None, None).await;
    let old_date = today_local().checked_sub(200.days()).unwrap();
    add_lab_result(
        &mut conn,
        old_date,
        "Калий",
        5.5,
        None,
        Some(3.5),
        Some(5.1),
    )
    .await;
    let violations = evaluate(
        &mut conn,
        "supplements",
        Some(json!({"key": "potassium", "active": true})),
        false,
    )
    .await
    .unwrap();
    assert_eq!(violations.len(), 1);
    let v = &violations[0];
    assert_eq!(v.severity, "note");
    let expected = format!(
        "Гиперкалиемия (по анализу от {:02}.{:02}.{:04})",
        old_date.day(),
        old_date.month(),
        old_date.year()
    );
    assert_eq!(v.message, expected);
}

// ── Reconciler / attribution ─────────────────────────────────────────────────

#[tokio::test]
async fn alerts_are_bound_to_rule_entities_and_reconcile_clears_resolved() {
    let _guard = serial().await;
    let (_db, mut conn) = fresh().await;
    register_all_resolvers();
    register_domain_resolver(
        "labs",
        Arc::new(StaticResolver(vec![
            json!({"marker": "Кортизол", "value": 100}),
        ])),
    );
    let cortisol_rule = insert_rule(
        &mut conn,
        "soft_warn",
        "labs",
        json!({"marker": "Кортизол", "value": {"$lt": 140}}),
        "supplements",
        json!({"key": "ashwagandha", "active": true}),
        "warn",
        "cortisol low + ashwagandha",
        None,
        None,
        None,
        None,
    )
    .await;
    let zinc_rule = insert_rule(
        &mut conn,
        "timing_separation",
        "supplements",
        json!({"key": "zinc", "active": true}),
        "supplements",
        json!({"key": "magnesium", "active": true}),
        "warn",
        "zinc + magnesium same slot",
        Some(json!({"hours": 2})),
        None,
        None,
        None,
    )
    .await;
    let ash_id = add_supplement(&mut conn, "Ashwagandha", "ashwagandha", Some("утро"), true).await;
    let mag_id = add_supplement(&mut conn, "Magnesium", "magnesium", Some("утро"), true).await;
    let zinc_id = add_supplement(&mut conn, "Zinc", "zinc", Some("утро"), true).await;
    let maca_id = add_supplement(&mut conn, "Maca", "maca", Some("утро"), true).await;

    // Saving zinc raises the timing conflict bound to both matched entities
    // (sorted by ref).
    enforce(
        &mut conn,
        "supplements",
        Some(json!({"id": zinc_id, "key": "zinc", "active": true, "timing_slot": "AM", "ref": "supplement:zinc"})),
        false,
        "supplement:zinc",
        false,
    )
    .await
    .unwrap();
    let active = alerts_service::list_active(&mut conn, None).await.unwrap();
    let zinc_rows: Vec<_> = active
        .iter()
        .filter(|a| a.str("alert_key") == Some(format!("conflict:{zinc_rule}")))
        .collect();
    assert_eq!(zinc_rows.len(), 1);
    assert_eq!(
        zinc_rows[0].str("entity_ref").as_deref(),
        Some("supplement:magnesium,supplement:zinc")
    );

    // Saving ashwagandha raises its cortisol alert bound to the matched entity.
    enforce(
        &mut conn,
        "supplements",
        Some(json!({"id": ash_id, "key": "ashwagandha", "active": true, "timing_slot": "AM", "ref": "supplement:ashwagandha"})),
        false,
        "supplement:ashwagandha",
        false,
    )
    .await
    .unwrap();
    let active = alerts_service::list_active(&mut conn, None).await.unwrap();
    let cortisol_rows: Vec<_> = active
        .iter()
        .filter(|a| a.str("alert_key") == Some(format!("conflict:{cortisol_rule}")))
        .collect();
    assert_eq!(cortisol_rows.len(), 1);
    assert_eq!(
        cortisol_rows[0].str("entity_ref").as_deref(),
        Some("supplement:ashwagandha")
    );

    // Saving an unrelated supplement (maca) must not hang the alert on maca.
    enforce(
        &mut conn,
        "supplements",
        Some(json!({"id": maca_id, "key": "maca", "active": false, "timing_slot": "AM", "ref": "supplement:maca"})),
        false,
        "supplement:maca",
        false,
    )
    .await
    .unwrap();
    reconcile(&mut conn, "supplements").await.unwrap();
    let active = alerts_service::list_active(&mut conn, None).await.unwrap();
    let cortisol_rows: Vec<_> = active
        .iter()
        .filter(|a| a.str("alert_key") == Some(format!("conflict:{cortisol_rule}")))
        .collect();
    assert_eq!(cortisol_rows.len(), 1);
    assert_eq!(
        cortisol_rows[0].str("entity_ref").as_deref(),
        Some("supplement:ashwagandha")
    );
    assert!(!active
        .iter()
        .any(|a| a.str("entity_ref").as_deref() == Some("supplement:maca")));
    let zinc_rows: Vec<_> = active
        .iter()
        .filter(|a| a.str("alert_key") == Some(format!("conflict:{zinc_rule}")))
        .collect();
    assert_eq!(zinc_rows.len(), 1);
    assert_eq!(
        zinc_rows[0].str("entity_ref").as_deref(),
        Some("supplement:magnesium,supplement:zinc")
    );

    // Editing zinc in place replaces its old state — switching it off clears
    // the timing conflict on reconcile, leaving the cortisol one.
    enforce(
        &mut conn,
        "supplements",
        Some(json!({"id": zinc_id, "key": "zinc", "active": false, "timing_slot": "AM", "ref": "supplement:zinc"})),
        false,
        "supplement:zinc",
        false,
    )
    .await
    .unwrap();
    conn.execute(
        "UPDATE supplements SET active = ? WHERE id = ?",
        params![false, zinc_id],
    )
    .await
    .unwrap();
    reconcile(&mut conn, "supplements").await.unwrap();
    let active = alerts_service::list_active(&mut conn, None).await.unwrap();
    assert!(!active
        .iter()
        .any(|a| a.str("alert_key") == Some(format!("conflict:{zinc_rule}"))));
    assert_eq!(
        active
            .iter()
            .filter(|a| a.str("alert_key") == Some(format!("conflict:{cortisol_rule}")))
            .count(),
        1
    );

    // A dismissed rule is not resurrected by an unrelated toggle.
    let cortisol_alert_id = active
        .iter()
        .find(|a| a.str("alert_key") == Some(format!("conflict:{cortisol_rule}")))
        .and_then(|a| a.int("id"))
        .unwrap();
    alerts_service::resolve_alert(&mut conn, cortisol_alert_id)
        .await
        .unwrap();
    conn.execute(
        "UPDATE supplements SET active = ? WHERE id = ?",
        params![false, maca_id],
    )
    .await
    .unwrap();
    reconcile(&mut conn, "supplements").await.unwrap();
    let active = alerts_service::list_active(&mut conn, None).await.unwrap();
    assert!(!active
        .iter()
        .any(|a| a.str("alert_key") == Some(format!("conflict:{cortisol_rule}"))));
    let _ = (mag_id, ash_id);
}

#[tokio::test]
async fn lab_threshold_is_compared_in_the_rules_unit() {
    let _guard = serial().await;
    let (_db, mut conn) = fresh().await;
    register_all_resolvers();
    insert_rule(
        &mut conn,
        "soft_warn",
        "labs",
        json!({"marker": "Кортизол", "value": {"$lt": 140}}),
        "supplements",
        json!({"key": "ashwagandha", "active": true}),
        "warn",
        "cortisol low + ashwagandha",
        None,
        None,
        None,
        None,
    )
    .await;
    add_supplement(&mut conn, "Ashwagandha", "ashwagandha", None, true).await;
    let today = today_local();
    // 10 ug/dl ~ 276 nmol/l is normal -> no violation.
    add_lab_result(
        &mut conn,
        today.checked_sub(2.days()).unwrap(),
        "Кортизол",
        10.0,
        Some("мкг/дл"),
        Some(3.5),
        Some(18.3),
    )
    .await;
    let violations = evaluate(&mut conn, "supplements", None, false)
        .await
        .unwrap();
    assert!(violations.is_empty());

    // 3.0 ug/dl ~ 82.77 nmol/l is low -> fires.
    add_lab_result(
        &mut conn,
        today.checked_sub(1.day()).unwrap(),
        "Кортизол",
        3.0,
        Some("мкг/дл"),
        Some(3.5),
        Some(18.3),
    )
    .await;
    let violations = evaluate(&mut conn, "supplements", None, false)
        .await
        .unwrap();
    assert_eq!(violations.len(), 1);

    // Normal nmol/l result afterwards ends the conflict.
    add_lab_result(
        &mut conn,
        today,
        "Кортизол",
        300.0,
        Some("нмоль/л"),
        Some(140.0),
        Some(600.0),
    )
    .await;
    let violations = evaluate(&mut conn, "supplements", None, false)
        .await
        .unwrap();
    assert!(violations.is_empty());
}
