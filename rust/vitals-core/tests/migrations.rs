//! Regression coverage for fresh seeding, schema drift, and versioned Rust
//! migrations layered on the Alembic 0041 baseline.

use serde_json::json;
use vitals_core::db::{Db, DbRowHelpers};
use vitals_core::migrate::{migrate, migrate_with, RustMigration};
use vitals_core::params;

const TEST_MIGRATION: RustMigration = RustMigration {
    version: "9001_test_table",
    sqlite: "CREATE TABLE test_rust_migr (id INTEGER NOT NULL PRIMARY KEY, note TEXT);",
    postgres: "CREATE TABLE test_rust_migr (id INTEGER NOT NULL PRIMARY KEY, note TEXT);",
};

const FAILING_MIGRATION: RustMigration = RustMigration {
    version: "9002_test_failure",
    sqlite: "CREATE TABLE should_rollback (id INTEGER NOT NULL PRIMARY KEY);\n\
             INSERT INTO table_that_does_not_exist (id) VALUES (1);",
    postgres: "CREATE TABLE should_rollback (id INTEGER NOT NULL PRIMARY KEY);\n\
               INSERT INTO table_that_does_not_exist (id) VALUES (1);",
};

const GOOD_RETRY_MIGRATION: RustMigration = RustMigration {
    version: "9002_test_failure",
    sqlite: "CREATE TABLE retried_ok (id INTEGER NOT NULL PRIMARY KEY);",
    postgres: "CREATE TABLE retried_ok (id INTEGER NOT NULL PRIMARY KEY);",
};

async fn table_names(conn: &mut vitals_core::db::Conn) -> Vec<String> {
    conn.query_all(
        "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
        vec![],
    )
    .await
    .expect("sqlite_master")
    .iter()
    .filter_map(|r| r.str("name"))
    .collect()
}

#[tokio::test]
async fn fresh_seed_backfills_skincare_active_flags() {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    let mut conn = db.acquire().await.expect("acquire");
    let rows = conn
        .query_all(
            "SELECT name, active_flag FROM skincare_products ORDER BY id",
            vec![],
        )
        .await
        .expect("products");
    assert_eq!(rows.len(), 5);
    let expected = [
        ("Дифферин (Ретиноид)", Some("retinoid")),
        ("Азелик (Азелаин)", Some("azelaic")),
        ("Кислотный пилинг", Some("peel")),
        ("Сыворотка + SPF", Some("niacinamide_spf")),
        ("Увлажняющий крем", Some("moisturizer")),
    ];
    for (row, (name, flag)) in rows.iter().zip(expected) {
        assert_eq!(row.str("name").as_deref(), Some(name));
        assert_eq!(
            row.opt_str("active_flag").as_deref(),
            flag,
            "active_flag for {name} must be seeded from migration 0038 keywords"
        );
    }
    assert!(
        rows.iter().all(|r| r.opt_str("active_flag").is_some()),
        "no seeded product may keep active_flag NULL"
    );
}

#[tokio::test]
async fn fresh_seed_enabled_modules_matches_python_migration_chain() {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    let mut conn = db.acquire().await.expect("acquire");
    let row = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            params!["enabled_modules"],
        )
        .await
        .expect("query")
        .expect("seeded enabled_modules");
    let map = row.json("value").expect("json map");
    for off in ["environment", "hrt", "signals"] {
        assert_eq!(map.get(off), Some(&json!(false)), "{off} must seed off");
    }
    for on in [
        "weight",
        "garmin",
        "hevy",
        "nutrition",
        "glp1",
        "labs",
        "genetics",
        "supplements",
        "skincare",
        "interactions",
        "body_comp",
        "timeline",
        "reports",
        "charts",
    ] {
        assert_eq!(map.get(on), Some(&json!(true)), "{on} must seed on");
    }
}

#[tokio::test]
async fn fresh_schema_matches_alembic_0041_defaults_and_constraints() {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    let mut conn = db.acquire().await.expect("acquire");

    let ddl_rows = conn
        .query_all(
            "SELECT name, sql FROM sqlite_master WHERE type = 'table' AND name IN ('signals', 'day_context', 'glp1_injections')",
            vec![],
        )
        .await
        .expect("ddl");
    let ddl: std::collections::HashMap<String, String> = ddl_rows
        .iter()
        .map(|r| {
            (
                r.str("name").unwrap_or_default(),
                r.str("sql").unwrap_or_default(),
            )
        })
        .collect();
    for table in ["signals", "day_context"] {
        assert!(
            ddl[table].contains("DEFAULT 'signals'"),
            "{table}.domain must default to signals: {}",
            ddl[table]
        );
    }
    assert!(
        !ddl["glp1_injections"].contains("ck_glp1_injections_site_coords_range"),
        "Alembic 0041 has no coordinate CHECK: {}",
        ddl["glp1_injections"]
    );

    // Omitting domain relies on the server default for both tables.
    let signal_id = conn
        .insert(
            "INSERT INTO signals (kind, key, batch_id, date) VALUES (?, ?, ?, ?) RETURNING id",
            vec![
                "symptom".into(),
                "headache".into(),
                "batch-default-test".into(),
                jiff::civil::Date::constant(2026, 12, 15).into(),
            ],
        )
        .await
        .expect("insert signal with default domain");
    let signal = conn
        .query_one("SELECT * FROM signals WHERE id = ?", params![signal_id])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(signal.str("domain").as_deref(), Some("signals"));

    let dc_id = conn
        .insert(
            "INSERT INTO day_context (date) VALUES (?) RETURNING id",
            vec![jiff::civil::Date::constant(2026, 12, 15).into()],
        )
        .await
        .expect("insert day_context with defaults");
    let dc = conn
        .query_one("SELECT * FROM day_context WHERE id = ?", params![dc_id])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dc.str("domain").as_deref(), Some("signals"));

    // Out-of-range normalized coordinates are accepted (matching Alembic).
    let now = vitals_core::timeutils::now_local();
    conn.execute(
        "INSERT INTO glp1_injections (drug, dose_mg, site_x, site_y, date, domain, source, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            "tirzepatide".into(),
            5.0.into(),
            2.0.into(),
            2.0.into(),
            jiff::civil::Date::constant(2026, 12, 15).into(),
            "glp1".into(),
            "manual".into(),
            now.into(),
            now.into(),
        ],
    )
    .await
    .expect("no server-side coordinate range CHECK on fresh schema");
}

#[tokio::test]
async fn rust_migrations_apply_to_fresh_and_existing_baseline_idempotently() {
    // Fresh database applies baseline then pending Rust migrations.
    let fresh = Db::connect_memory().await.expect("connect");
    migrate_with(&fresh, &[TEST_MIGRATION])
        .await
        .expect("migrate fresh with migration");
    {
        let mut conn = fresh.acquire().await.expect("acquire");
        let names = table_names(&mut conn).await;
        assert!(names.contains(&"rust_migrations".to_string()));
        assert!(names.contains(&"test_rust_migr".to_string()));
        let row = conn
            .query_one(
                "SELECT version FROM rust_migrations WHERE version = ?",
                params![TEST_MIGRATION.version],
            )
            .await
            .unwrap();
        assert!(row.is_some());
        let head = conn
            .query_one("SELECT version_num FROM alembic_version LIMIT 1", vec![])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(head.str("version_num").as_deref(), Some("0041"));
    }
    migrate_with(&fresh, &[TEST_MIGRATION])
        .await
        .expect("second run is a no-op");
    {
        let mut conn = fresh.acquire().await.expect("acquire");
        let n = conn
            .query_scalar_i64("SELECT COUNT(*) AS v FROM rust_migrations", vec![])
            .await
            .unwrap();
        assert_eq!(n, Some(1));
    }

    // Existing baseline at 0041 with data gets the new migration, keeping rows.
    let existing = Db::connect_memory().await.expect("connect");
    migrate_with(&existing, &[]).await.expect("fresh baseline");
    {
        let mut conn = existing.acquire().await.expect("acquire");
        let now = vitals_core::timeutils::now_local();
        conn.execute(
            "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, ?, ?)",
            vec![
                "keep_me".into(),
                json!({"ok": true}).into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }
    migrate_with(&existing, &[TEST_MIGRATION])
        .await
        .expect("apply pending migration to existing 0041");
    {
        let mut conn = existing.acquire().await.expect("acquire");
        let names = table_names(&mut conn).await;
        assert!(names.contains(&"test_rust_migr".to_string()));
        assert!(conn
            .query_one(
                "SELECT * FROM app_settings WHERE key = ?",
                params!["keep_me"],
            )
            .await
            .unwrap()
            .is_some());
    }
    migrate_with(&existing, &[TEST_MIGRATION])
        .await
        .expect("idempotent on existing db");
}

#[tokio::test]
async fn failed_rust_migration_rolls_back_ddl_and_is_not_recorded() {
    let db = Db::connect_memory().await.expect("connect");
    let err = migrate_with(&db, &[FAILING_MIGRATION])
        .await
        .expect_err("failing migration must abort");
    assert!(
        err.to_string().contains(FAILING_MIGRATION.version),
        "error must name the migration: {err}"
    );
    {
        let mut conn = db.acquire().await.expect("acquire");
        let names = table_names(&mut conn).await;
        assert!(
            !names.contains(&"should_rollback".to_string()),
            "partial DDL must be rolled back: {names:?}"
        );
        let recorded = conn
            .query_one(
                "SELECT version FROM rust_migrations WHERE version = ?",
                params![FAILING_MIGRATION.version],
            )
            .await
            .unwrap();
        assert!(recorded.is_none(), "failed migration must not be recorded");
    }
    // The failed transaction left the baseline usable for a corrected migration.
    migrate_with(&db, &[GOOD_RETRY_MIGRATION])
        .await
        .expect("retry after rollback");
    let mut conn = db.acquire().await.expect("acquire");
    assert!(table_names(&mut conn)
        .await
        .contains(&"retried_ok".to_string()));
}

#[tokio::test]
async fn fresh_ddl_failure_rolls_back_schema_seed_and_alembic_version() {
    let db = Db::connect_memory().await.expect("connect");
    {
        let mut conn = db.acquire().await.expect("acquire");
        // Not weight_logs, so the fresh-db probe proceeds until CREATE TABLE
        // raw_payloads collides mid-schema.
        conn.execute_simple("CREATE TABLE raw_payloads (x INTEGER)")
            .await
            .expect("collision table");
        conn.commit().await.expect("commit collision");
    }
    let err = migrate(&db).await.expect_err("schema collision must fail");
    assert!(!err.to_string().is_empty());
    {
        let mut conn = db.acquire().await.expect("acquire");
        let names = table_names(&mut conn).await;
        assert!(
            !names.contains(&"alembic_version".to_string()),
            "stamp must be rolled back: {names:?}"
        );
        assert!(!names.contains(&"annotations".to_string()));
        assert!(!names.contains(&"skincare_products".to_string()));
        assert!(!names.contains(&"weight_logs".to_string()));
        conn.execute_simple("DROP TABLE raw_payloads")
            .await
            .expect("drop collision");
        conn.commit().await.expect("commit drop");
    }
    migrate(&db)
        .await
        .expect("clean retry after rolled-back failure");
}

#[tokio::test]
async fn wrong_alembic_revision_has_actionable_error_without_alembic_command() {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    {
        let mut conn = db.acquire().await.expect("acquire");
        conn.execute(
            "UPDATE alembic_version SET version_num = ?",
            vec!["0040".into()],
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }
    let err = migrate(&db).await.expect_err("0040 is not supported");
    let text = err.to_string();
    assert!(text.contains("0040"), "{text}");
    assert!(text.contains("0041"), "{text}");
    assert!(
        !text.to_lowercase().contains("alembic upgrade head"),
        "must not tell operators to run a retired Alembic command: {text}"
    );
}

#[tokio::test]
async fn migration_0045_creates_medical_records_and_files_tables() {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    let mut conn = db.acquire().await.expect("acquire");

    let names = table_names(&mut conn).await;
    assert!(
        names.contains(&"medical_records".to_string()),
        "medical_records missing: {names:?}"
    );
    assert!(
        names.contains(&"medical_record_files".to_string()),
        "medical_record_files missing: {names:?}"
    );

    let applied = conn
        .query_one(
            "SELECT version FROM rust_migrations WHERE version = ?",
            params!["0045_medical_records"],
        )
        .await
        .expect("query rust_migrations");
    assert!(applied.is_some(), "0045_medical_records must be recorded");

    let index_rows = conn
        .query_all(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name IN ('medical_records', 'medical_record_files') ORDER BY name",
            vec![],
        )
        .await
        .expect("indexes");
    let index_names: Vec<String> = index_rows.iter().filter_map(|r| r.str("name")).collect();
    for expected in [
        "ix_medical_records_domain_date",
        "ix_medical_records_kind_date",
        "ix_medical_records_raw_payload_id",
        "ix_medical_record_files_record_order",
    ] {
        assert!(
            index_names.iter().any(|n| n == expected),
            "missing index {expected}: {index_names:?}"
        );
    }

    // Verify defaults, FK SET NULL on raw_payload_id, and FK CASCADE on files.
    let now = vitals_core::timeutils::db_now();
    let raw_id = conn
        .insert(
            "INSERT INTO raw_payloads (domain, source, external_id, fetched_at, payload) VALUES (?, ?, ?, ?, ?) RETURNING id",
            vec![
                "medical".into(),
                "doc_parser".into(),
                "doc-0045".into(),
                now.into(),
                json!({"doc_type": "record"}).into(),
            ],
        )
        .await
        .expect("insert raw payload");
    let rec_id = conn
        .insert(
            "INSERT INTO medical_records (date, kind, title, raw_payload_id) VALUES (?, ?, ?, ?) RETURNING id",
            vec![
                jiff::civil::Date::constant(2026, 12, 20).into(),
                "consultation".into(),
                "Cardiology follow-up".into(),
                raw_id.into(),
            ],
        )
        .await
        .expect("insert medical record");
    let rec = conn
        .query_one(
            "SELECT * FROM medical_records WHERE id = ?",
            params![rec_id],
        )
        .await
        .expect("select record")
        .expect("record exists");
    assert_eq!(rec.str("domain").as_deref(), Some("medical"));
    assert_eq!(rec.str("source").as_deref(), Some("manual"));
    assert_eq!(rec.opt_int("raw_payload_id"), Some(raw_id));

    let file_id = conn
        .insert(
            "INSERT INTO medical_record_files (record_id, file_key, mime_type, size_bytes) VALUES (?, ?, ?, ?) RETURNING id",
            vec![
                rec_id.into(),
                "medical/abc.pdf".into(),
                "application/pdf".into(),
                12345_i64.into(),
            ],
        )
        .await
        .expect("insert file");
    let file = conn
        .query_one(
            "SELECT * FROM medical_record_files WHERE id = ?",
            params![file_id],
        )
        .await
        .expect("select file")
        .expect("file exists");
    assert_eq!(file.opt_int("page_count"), Some(1));
    assert_eq!(file.opt_int("sort_order"), Some(0));

    // Deleting raw_payload sets raw_payload_id to NULL without removing the record.
    conn.execute("DELETE FROM raw_payloads WHERE id = ?", params![raw_id])
        .await
        .expect("delete raw payload");
    let rec_after_raw = conn
        .query_one(
            "SELECT raw_payload_id FROM medical_records WHERE id = ?",
            params![rec_id],
        )
        .await
        .expect("select record after raw delete")
        .expect("record still exists");
    assert_eq!(rec_after_raw.opt_int("raw_payload_id"), None);

    // Deleting the medical record cascades to medical_record_files.
    conn.execute("DELETE FROM medical_records WHERE id = ?", params![rec_id])
        .await
        .expect("delete medical record");
    let file_after_rec = conn
        .query_one(
            "SELECT id FROM medical_record_files WHERE id = ?",
            params![file_id],
        )
        .await
        .expect("select file after record delete");
    assert!(
        file_after_rec.is_none(),
        "medical_record_files row must cascade on record delete"
    );
}
