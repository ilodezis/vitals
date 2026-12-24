use serde_json::{json, Value};
use vitals_core::conflict_catalog::{
    load_rule_catalog, normalize_ingredient, slugify, sync_catalog, SyncStats,
};
use vitals_core::db::{Db, DbRowHelpers, SqlVal};
use vitals_core::migrate::migrate;
use vitals_core::params;

#[test]
fn cyrillic_dictionary_hit() {
    assert_eq!(normalize_ingredient("Железо"), "iron");
}

#[test]
fn english_canonical_key_itself() {
    assert_eq!(normalize_ingredient("Iron"), "iron");
}

#[test]
fn multiword_alias() {
    assert_eq!(normalize_ingredient("Iron Bisglycinate"), "iron");
}

#[test]
fn vitamin_d_variants() {
    assert_eq!(normalize_ingredient("Витамин Д3"), "vitamin_d");
    assert_eq!(normalize_ingredient("vitamin d3"), "vitamin_d");
    assert_eq!(normalize_ingredient("Холекальциферол"), "vitamin_d");
}

#[test]
fn ascorbic_acid_is_vitamin_c() {
    assert_eq!(normalize_ingredient("Аскорбиновая кислота"), "vitamin_c");
}

#[test]
fn short_word_boundary_alias() {
    assert_eq!(normalize_ingredient("Fe complex 30mg"), "iron");
    assert_ne!(normalize_ingredient("Coffee break"), "iron");
}

#[test]
fn apostrophe_handling() {
    assert_eq!(normalize_ingredient("St. John's Wort"), "st_johns_wort");
}

#[test]
fn case_and_whitespace_insensitive() {
    assert_eq!(normalize_ingredient("  ЦИНК  "), "zinc");
}

#[test]
fn unknown_cyrillic_name_falls_back_to_transliteration() {
    let name = "Мнимая Добавка Экспериментальная";
    let key = normalize_ingredient(name);
    assert_eq!(key, slugify(name));
    assert_ne!(key, "supplement");
    assert!(!key.is_empty());
}

#[test]
fn unknown_name_is_stable_and_deterministic() {
    let a = normalize_ingredient("Совершенно новая добавка");
    let b = normalize_ingredient("Совершенно новая добавка");
    assert_eq!(a, b);
}

#[test]
fn empty_name_does_not_crash() {
    assert_eq!(normalize_ingredient(""), "supplement");
}

#[test]
fn slugify_transliterates_cyrillic() {
    assert_eq!(slugify("Железо"), "zhelezo");
    assert_eq!(slugify("Креатин"), "kreatin");
}

#[test]
fn slugify_ascii_unchanged() {
    assert_eq!(
        slugify("Iron (ferrous bisglycinate)"),
        "iron_ferrous_bisglycinate"
    );
    assert_eq!(slugify("  Vitamin D3 "), "vitamin_d3");
}

#[test]
fn catalog_loads_and_validates() {
    let catalog = load_rule_catalog().expect("catalog loads");
    assert_eq!(catalog.len(), 134);
    let mut codes = std::collections::HashSet::new();
    for entry in catalog {
        let code = entry.get("code").and_then(Value::as_str).unwrap();
        assert!(codes.insert(code.to_string()), "duplicate code {code}");
    }
}

#[test]
fn glp1_low_intake_rules_are_day_end_only() {
    let catalog = load_rule_catalog().unwrap();
    let by_code = |code: &str| {
        catalog
            .iter()
            .find(|e| e.get("code").and_then(Value::as_str) == Some(code))
            .unwrap_or_else(|| panic!("missing rule {code}"))
    };
    for code in ["glp1_low_protein_lbm_risk", "glp1_very_low_calorie_extreme"] {
        let entry = by_code(code);
        let day_end = entry
            .get("params")
            .and_then(|p| p.get("day_end_only"))
            .and_then(Value::as_bool);
        assert_eq!(day_end, Some(true), "{code}");
    }
}

async fn fresh_conn() -> (Db, vitals_core::Conn) {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    let conn = db.acquire().await.expect("acquire");
    (db, conn)
}

async fn count_rules(conn: &mut vitals_core::Conn) -> i64 {
    conn.query_scalar_i64("SELECT COUNT(*) AS v FROM conflict_rules", vec![])
        .await
        .unwrap()
        .unwrap_or(0)
}

#[tokio::test]
async fn sync_catalog_inserts_everything_once() {
    let (_db, mut conn) = fresh_conn().await;
    let stats = sync_catalog(&mut conn).await.unwrap();
    let expected = load_rule_catalog().unwrap().len();
    assert_eq!(
        stats,
        SyncStats {
            inserted: expected,
            updated: 0,
            total: expected
        }
    );
    assert_eq!(count_rules(&mut conn).await, expected as i64);
}

#[tokio::test]
async fn sync_catalog_is_idempotent() {
    let (_db, mut conn) = fresh_conn().await;
    sync_catalog(&mut conn).await.unwrap();
    let expected = load_rule_catalog().unwrap().len();
    let stats = sync_catalog(&mut conn).await.unwrap();
    assert_eq!(
        stats,
        SyncStats {
            inserted: 0,
            updated: expected,
            total: expected
        }
    );
    assert_eq!(count_rules(&mut conn).await, expected as i64);
}

#[tokio::test]
async fn sync_catalog_preserves_user_active_toggle() {
    let (_db, mut conn) = fresh_conn().await;
    sync_catalog(&mut conn).await.unwrap();
    let one_code = load_rule_catalog().unwrap()[0]
        .get("code")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    conn.execute(
        "UPDATE conflict_rules SET active = ? WHERE code = ?",
        params![false, one_code.clone()],
    )
    .await
    .unwrap();
    sync_catalog(&mut conn).await.unwrap();
    let row = conn
        .query_one(
            "SELECT active FROM conflict_rules WHERE code = ?",
            params![one_code],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.opt_bool("active"), Some(false));
}

#[tokio::test]
async fn sync_catalog_refreshes_changed_fields() {
    let (_db, mut conn) = fresh_conn().await;
    let catalog = load_rule_catalog().unwrap();
    let real_entry = &catalog[0];
    let code = real_entry.get("code").and_then(Value::as_str).unwrap();
    conn.execute(
        "INSERT INTO conflict_rules \
         (code, rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, active) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            code.into(),
            real_entry.get("rule_type").unwrap().as_str().unwrap().into(),
            real_entry.get("domain_a").unwrap().as_str().unwrap().into(),
            SqlVal::Json(real_entry.get("condition_a").unwrap().clone()),
            real_entry.get("domain_b").unwrap().as_str().unwrap().into(),
            SqlVal::Json(real_entry.get("condition_b").unwrap().clone()),
            real_entry.get("severity").unwrap().as_str().unwrap().into(),
            "устаревший текст, который должен быть заменён".into(),
            false.into(),
        ],
    )
    .await
    .unwrap();
    sync_catalog(&mut conn).await.unwrap();
    let row = conn
        .query_one(
            "SELECT message, active, category, evidence FROM conflict_rules WHERE code = ?",
            params![code],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.str("message").as_deref(),
        real_entry.get("message").and_then(Value::as_str)
    );
    assert_eq!(row.opt_bool("active"), Some(false));
    assert_eq!(
        row.opt_str("category").as_deref(),
        real_entry.get("category").and_then(Value::as_str)
    );
    assert_eq!(
        row.opt_str("evidence").as_deref(),
        real_entry.get("evidence").and_then(Value::as_str)
    );
}

#[test]
fn catalog_contains_expected_rule_shape() {
    let catalog = load_rule_catalog().unwrap();
    let entry = catalog
        .iter()
        .find(|e| e.get("code").and_then(Value::as_str) == Some("derm_retinoid_peel_same_day"))
        .unwrap();
    assert_eq!(
        entry.get("rule_type").and_then(Value::as_str),
        Some("hard_block")
    );
    assert_eq!(
        entry.get("condition_a").unwrap(),
        &json!({"retinoid": true})
    );
}
