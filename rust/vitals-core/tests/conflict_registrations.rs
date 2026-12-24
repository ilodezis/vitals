use jiff::ToSpan;
use serde_json::{json, Value};
use vitals_core::conflict_engine::DomainResolver;
use vitals_core::conflict_registrations::{
    register_all_resolvers, skincare_routine_today, GeneticsResolver, Glp1Resolver, HrtResolver,
    LabsResolver, NutritionResolver, SkincareResolver, SupplementsResolver,
};
use vitals_core::db::{Conn, Db};
use vitals_core::migrate::migrate;
use vitals_core::params;
use vitals_core::timeutils::today_local;

async fn fresh() -> (Db, Conn) {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    let conn = db.acquire().await.expect("acquire");
    (db, conn)
}

#[tokio::test]
async fn glp1_resolve_active_empty_without_phase() {
    let (_db, mut conn) = fresh().await;
    let items = Glp1Resolver.resolve(&mut conn).await.unwrap();
    assert!(items.is_empty());
}

#[tokio::test]
async fn glp1_resolve_active_shape() {
    let (_db, mut conn) = fresh().await;
    let today = today_local();
    conn.execute(
        "INSERT INTO glp1_dose_phases (domain, source, start_date, drug, dose_mg) \
         VALUES ('glp1', 'manual', ?, 'semaglutide', 1.0)",
        params![today],
    )
    .await
    .unwrap();
    let items = Glp1Resolver.resolve(&mut conn).await.unwrap();
    assert_eq!(
        items,
        vec![json!({"drug": "semaglutide", "dose_mg": 1.0, "active": true})]
    );
}

#[tokio::test]
async fn labs_resolve_latest_shape() {
    let (_db, mut conn) = fresh().await;
    let today = today_local();
    conn.execute(
        "INSERT INTO lab_results (marker, value, ref_low, ref_high, date, domain, source) \
         VALUES ('Калий', 5.5, 3.5, 5.1, ?, 'labs', 'manual')",
        params![today],
    )
    .await
    .unwrap();
    let items = LabsResolver.resolve(&mut conn).await.unwrap();
    assert_eq!(
        items,
        vec![json!({"marker": "Калий", "value": 5.5, "flag": "high"})]
    );
}

#[tokio::test]
async fn labs_resolver_converts_rule_units_and_skips_suspect() {
    let (_db, mut conn) = fresh().await;
    let day = today_local();
    // Cortisol 10 ug/dl -> 275.9 nmol/l (the unit rules are written in).
    conn.execute(
        "INSERT INTO lab_results (marker, value, unit, ref_low, ref_high, date, domain, source) \
         VALUES ('Кортизол', 10, 'мкг/дл', 3.5, 18.3, ?, 'labs', 'manual')",
        params![day],
    )
    .await
    .unwrap();
    // Unconvertible unit yields null value rather than comparing scales.
    conn.execute(
        "INSERT INTO lab_results (marker, value, unit, ref_low, ref_high, date, domain, source) \
         VALUES ('Глюкоза', 5.0, 'ммоль/л', 4.0, 6.0, ?, 'labs', 'manual')",
        params![day],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO lab_results (marker, value, unit, ref_low, ref_high, date, domain, source) \
         VALUES ('Глюкоза', 90, 'мг/дл', 70, 100, ?, 'labs', 'manual')",
        params![day],
    )
    .await
    .unwrap();
    // A misread value (outside plausible bounds) must be skipped.
    conn.execute(
        "INSERT INTO lab_results (marker, value, unit, ref_low, ref_high, date, domain, source) \
         VALUES ('Калий', 999, 'ммоль/л', 3.5, 5.1, ?, 'labs', 'manual')",
        params![day],
    )
    .await
    .unwrap();
    let items = LabsResolver.resolve(&mut conn).await.unwrap();
    let cortisol = items
        .iter()
        .find(|i| i.get("marker").and_then(Value::as_str) == Some("Кортизол"))
        .unwrap();
    assert_eq!(cortisol.get("value").and_then(Value::as_f64), Some(275.9));
    assert_eq!(cortisol.get("flag").and_then(Value::as_str), Some("normal"));
    let glucose = items
        .iter()
        .find(|i| i.get("marker").and_then(Value::as_str) == Some("Глюкоза"))
        .unwrap();
    // Latest glucose result is 90 mg/dl -> 4.995 mmol/l.
    assert_eq!(glucose.get("value").and_then(Value::as_f64), Some(4.995));
    assert!(!items
        .iter()
        .any(|i| i.get("marker").and_then(Value::as_str) == Some("Калий")));
}

#[tokio::test]
async fn labs_resolver_uses_latest_result_per_marker() {
    let (_db, mut conn) = fresh().await;
    let day = today_local();
    let earlier = day.checked_sub(2.days()).unwrap();
    conn.execute(
        "INSERT INTO lab_results (marker, value, ref_low, ref_high, date, domain, source) \
         VALUES ('Калий', 5.5, 3.5, 5.1, ?, 'labs', 'manual')",
        params![earlier],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO lab_results (marker, value, ref_low, ref_high, date, domain, source) \
         VALUES ('Калий', 4.2, 3.5, 5.1, ?, 'labs', 'manual')",
        params![day],
    )
    .await
    .unwrap();
    let items = LabsResolver.resolve(&mut conn).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].get("value").and_then(Value::as_f64), Some(4.2));
    assert_eq!(items[0].get("flag").and_then(Value::as_str), Some("normal"));
}

#[tokio::test]
async fn nutrition_resolve_today_shape() {
    let (_db, mut conn) = fresh().await;
    let today = today_local();
    conn.execute(
        "INSERT INTO meal_logs (name, calories, protein_g, date, domain, source) \
         VALUES ('Test meal', 500, 40, ?, 'nutrition', 'manual')",
        params![today],
    )
    .await
    .unwrap();
    let items = NutritionResolver.resolve(&mut conn).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0].get("calories").and_then(Value::as_f64),
        Some(500.0)
    );
    assert_eq!(
        items[0].get("protein_g").and_then(Value::as_f64),
        Some(40.0)
    );
}

#[tokio::test]
async fn supplements_resolver_shape_and_slot() {
    let (_db, mut conn) = fresh().await;
    conn.execute(
        "INSERT INTO supplements (domain, source, name, \"key\", timing, active) \
         VALUES ('supplements', 'manual', 'Iron', 'iron', 'утро', 1)",
        vec![],
    )
    .await
    .unwrap();
    let items = SupplementsResolver.resolve(&mut conn).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].get("key").and_then(Value::as_str), Some("iron"));
    assert_eq!(
        items[0].get("ref").and_then(Value::as_str),
        Some("supplement:iron")
    );
    assert_eq!(items[0].get("active").and_then(Value::as_bool), Some(true));
    assert_eq!(
        items[0].get("timing_slot").and_then(Value::as_str),
        Some("AM")
    );
}

#[tokio::test]
async fn genetics_resolver_skips_missing_marker() {
    let (_db, mut conn) = fresh().await;
    conn.execute(
        "INSERT INTO genetic_variants (gene, marker, genotype) VALUES ('HFE', 'hemochromatosis_carrier', 'C282Y')",
        vec![],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO genetic_variants (gene, marker, genotype) VALUES ('MTHFR', NULL, 'CT')",
        vec![],
    )
    .await
    .unwrap();
    let items = GeneticsResolver.resolve(&mut conn).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0],
        json!({"marker": "hemochromatosis_carrier", "gene": "HFE", "genotype": "C282Y"})
    );
}

#[tokio::test]
async fn skincare_resolver_reads_routine_today_log() {
    let (_db, mut conn) = fresh().await;
    let routine_day = skincare_routine_today(&mut conn).await.unwrap();
    conn.execute(
        "INSERT INTO skincare_logs \
         (retinoid, azelaic, peel, niacinamide_spf, moisturizer, vitamin_c, benzoyl_peroxide, date, domain, source) \
         VALUES (1, 0, 1, 0, 1, 0, 0, ?, 'skincare', 'manual')",
        params![routine_day],
    )
    .await
    .unwrap();
    let items = SkincareResolver.resolve(&mut conn).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0].get("retinoid").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(items[0].get("peel").and_then(Value::as_bool), Some(true));
    assert_eq!(
        items[0].get("azelaic").and_then(Value::as_bool),
        Some(false)
    );
}

#[tokio::test]
async fn skincare_resolver_empty_without_log() {
    let (_db, mut conn) = fresh().await;
    assert!(SkincareResolver
        .resolve(&mut conn)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn hrt_resolver_combines_recent_doses_and_active_cycle() {
    let (_db, mut conn) = fresh().await;
    let today = today_local();
    let compound_id = conn
        .insert(
            "INSERT INTO hrt_compounds (\"key\", name, compound_class, route, aromatizes) \
             VALUES ('testosterone_enanthate', 'Test E', 'testosterone', 'intramuscular', 'true') RETURNING id",
            vec![],
        )
        .await
        .unwrap();
    conn.execute(
        "INSERT INTO hrt_doses (compound_id, compound_key, dose, unit, date, domain, source) \
         VALUES (?, 'testosterone_enanthate', 250, 'mg', ?, 'hrt', 'manual')",
        params![compound_id, today],
    )
    .await
    .unwrap();
    let cycle_id = conn
        .insert(
            "INSERT INTO hrt_cycles (domain, source, name, kind, start_date) \
             VALUES ('hrt', 'manual', 'Course', 'course', ?) RETURNING id",
            params![today],
        )
        .await
        .unwrap();
    conn.execute(
        "INSERT INTO hrt_cycle_items (cycle_id, compound_id, compound_key, schedule) \
         VALUES (?, NULL, 'anavar', '{}')",
        params![cycle_id],
    )
    .await
    .unwrap();
    let items = HrtResolver.resolve(&mut conn).await.unwrap();
    assert_eq!(items.len(), 2);
    let test = items
        .iter()
        .find(|i| i.get("compound_key").and_then(Value::as_str) == Some("testosterone_enanthate"))
        .unwrap();
    assert_eq!(
        test.get("compound_class").and_then(Value::as_str),
        Some("testosterone")
    );
    assert_eq!(test.get("aromatizes").and_then(Value::as_str), Some("true"));
    let anavar = items
        .iter()
        .find(|i| i.get("compound_key").and_then(Value::as_str) == Some("anavar"))
        .unwrap();
    assert!(anavar
        .get("compound_class")
        .map(Value::is_null)
        .unwrap_or(false));
    assert_eq!(anavar.get("active").and_then(Value::as_bool), Some(true));
}

#[test]
fn register_all_resolvers_is_idempotent() {
    register_all_resolvers();
    register_all_resolvers();
}
