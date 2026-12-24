//! PostgreSQL integration coverage. Ignored by default; the CI `postgres` job
//! sets `VITALS_TEST_DATABASE_URL` and runs `cargo test --workspace -- --include-ignored`.
//!
//! One shared ignored test owns the `public` schema for its whole run so the
//! destructive fresh-install resets cannot race other test threads. It covers
//! the generated schema DDL, JSONB/partial indexes, transaction semantics,
//! migration atomicity, schema parity with Alembic 0041, parameter
//! translation/casts, statement timeout and raw-payload round-trips.

use jiff::civil::Date;
use serde_json::json;
use vitals_core::config::DbSettings;
use vitals_core::conflict_catalog;
use vitals_core::db::{Db, DbRowHelpers, SqlVal};
use vitals_core::migrate::{migrate, migrate_with, RustMigration};
use vitals_core::params;
use vitals_core::raw_payload_service;

fn database_url() -> String {
    let url = std::env::var("VITALS_TEST_DATABASE_URL")
        .or_else(|_| std::env::var("TEST_DATABASE_URL"))
        .expect("VITALS_TEST_DATABASE_URL must be set for ignored PostgreSQL tests");
    if !url.starts_with("postgres://") && !url.starts_with("postgresql://") {
        panic!("expected a postgres URL, got {url}");
    }
    url
}

const FRESH_MIGRATION: RustMigration = RustMigration {
    version: "9001_pg_fresh",
    sqlite: "CREATE TABLE test_rust_migr (id INTEGER NOT NULL PRIMARY KEY, note TEXT);",
    postgres: "CREATE TABLE test_rust_migr (id INTEGER NOT NULL PRIMARY KEY, note TEXT);",
};

const SECOND_MIGRATION: RustMigration = RustMigration {
    version: "9002_pg_existing",
    sqlite: "ALTER TABLE test_rust_migr ADD COLUMN extra TEXT;",
    postgres: "ALTER TABLE test_rust_migr ADD COLUMN extra TEXT;",
};

const FAILING_MIGRATION: RustMigration = RustMigration {
    version: "9003_pg_failure",
    sqlite: "CREATE TABLE should_rollback_pg (id INTEGER NOT NULL PRIMARY KEY);\n\
             INSERT INTO table_that_does_not_exist_pg (id) VALUES (1);",
    postgres: "CREATE TABLE should_rollback_pg (id INTEGER NOT NULL PRIMARY KEY);\n\
               INSERT INTO table_that_does_not_exist_pg (id) VALUES (1);",
};

async fn reset_public_schema(db: &Db) {
    let mut conn = db.acquire().await.expect("acquire");
    conn.execute_simple("DROP SCHEMA IF EXISTS public CASCADE")
        .await
        .expect("drop schema");
    conn.execute_simple("CREATE SCHEMA public")
        .await
        .expect("create schema");
    conn.commit().await.expect("commit schema reset");
}

async fn table_exists(conn: &mut vitals_core::db::Conn, table: &str) -> bool {
    conn.query_one(
        "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' AND table_name = ?",
        params![table],
    )
    .await
    .expect("information_schema")
    .is_some()
}

#[tokio::test]
#[ignore = "requires VITALS_TEST_DATABASE_URL (PostgreSQL)"]
async fn postgres_integration_schema_transactions_migrations_and_casts() {
    let url = database_url();
    let db = Db::connect(&url).await.expect("connect postgres");
    assert!(db.is_postgres());

    // ── Fresh migration failure rolls back all DDL/stamp ──────────────────
    reset_public_schema(&db).await;
    {
        let mut conn = db.acquire().await.expect("acquire");
        // Not weight_logs, so the fresh-db probe proceeds and CREATE TABLE
        // raw_payloads collides mid-schema inside the transaction.
        conn.execute_simple("CREATE TABLE raw_payloads (x INTEGER)")
            .await
            .expect("collision table");
        conn.commit().await.expect("commit collision");
    }
    assert!(
        migrate(&db).await.is_err(),
        "fresh schema collision must fail migration"
    );
    {
        let mut conn = db.acquire().await.expect("acquire");
        assert!(!table_exists(&mut conn, "alembic_version").await);
        assert!(!table_exists(&mut conn, "annotations").await);
        assert!(!table_exists(&mut conn, "app_settings").await);
        assert!(!table_exists(&mut conn, "skincare_products").await);
    }

    // ── Fresh install + pending Rust migration, then idempotent rerun ─────
    reset_public_schema(&db).await;
    migrate_with(&db, &[FRESH_MIGRATION])
        .await
        .expect("migrate fresh postgres with pending migration");
    migrate_with(&db, &[FRESH_MIGRATION])
        .await
        .expect("migrate at head + applied Rust migration");

    let mut conn = db.acquire().await.expect("acquire");

    let head = conn
        .query_one("SELECT version_num FROM alembic_version", vec![])
        .await
        .unwrap()
        .expect("alembic_version row");
    assert_eq!(head.str("version_num").as_deref(), Some("0041"));
    assert!(table_exists(&mut conn, "rust_migrations").await);
    assert!(table_exists(&mut conn, "test_rust_migr").await);
    assert_eq!(
        conn.query_scalar_i64(
            "SELECT COUNT(*) AS v FROM rust_migrations WHERE version = ?",
            params![FRESH_MIGRATION.version],
        )
        .await
        .unwrap(),
        Some(1)
    );

    // Seeded enabled_modules follows the Python migration chain defaults.
    let seeded = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            params!["enabled_modules"],
        )
        .await
        .unwrap()
        .expect("seeded enabled_modules");
    let enabled = seeded.json("value").expect("json value");
    assert_eq!(enabled.get("weight"), Some(&json!(true)));
    assert_eq!(enabled.get("environment"), Some(&json!(false)));
    assert_eq!(enabled.get("hrt"), Some(&json!(false)));
    assert_eq!(enabled.get("signals"), Some(&json!(false)));

    // Seeded skincare products have active_flag backfilled (migration 0038).
    let products = conn
        .query_all(
            "SELECT name, active_flag FROM skincare_products ORDER BY id",
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(products.len(), 5);
    assert!(products.iter().all(|p| p.opt_str("active_flag").is_some()));

    // JSONB columns are real jsonb, not text.
    let cols = conn
        .query_all(
            "SELECT table_name, column_name, data_type FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name IN ('app_settings', 'raw_payloads', 'conflict_rules')",
            vec![],
        )
        .await
        .unwrap();
    let mut types = std::collections::HashMap::new();
    for row in &cols {
        types.insert(
            (
                row.str("table_name").unwrap_or_default(),
                row.str("column_name").unwrap_or_default(),
            ),
            row.str("data_type").unwrap_or_default(),
        );
    }
    for (table, col) in [
        ("app_settings", "value"),
        ("raw_payloads", "payload"),
        ("conflict_rules", "condition_a"),
    ] {
        assert_eq!(
            types
                .get(&(table.to_string(), col.to_string()))
                .map(String::as_str),
            Some("jsonb"),
            "{table}.{col} must be jsonb"
        );
    }

    // Partial unique indexes exist and enforce their predicate.
    let idx = conn
        .query_one(
            "SELECT indexdef FROM pg_indexes WHERE schemaname = 'public' AND indexname = ?",
            params!["uq_active_weight_per_date"],
        )
        .await
        .unwrap()
        .expect("uq_active_weight_per_date");
    let def = idx.str("indexdef").unwrap_or_default().to_lowercase();
    assert!(def.contains("unique"), "{def}");
    assert!(def.contains("where"), "{def}");

    // ── Schema parity with Alembic 0041 ────────────────────────────────────
    for table in ["signals", "day_context"] {
        let col = conn
            .query_one(
                "SELECT column_default FROM information_schema.columns \
                 WHERE table_schema = 'public' AND table_name = ? AND column_name = 'domain'",
                params![table],
            )
            .await
            .unwrap()
            .expect("domain column");
        let default = col.str("column_default").unwrap_or_default();
        assert!(
            default.contains("signals"),
            "{table}.domain default must be 'signals', got {default:?}"
        );
    }
    let extra_check = conn
        .query_one(
            "SELECT conname FROM pg_constraint \
             WHERE conname = 'ck_glp1_injections_site_coords_range'",
            vec![],
        )
        .await
        .unwrap();
    assert!(
        extra_check.is_none(),
        "Alembic 0041 has no glp1 coordinate CHECK constraint"
    );

    // Server defaults work for real inserts.
    let d = Date::constant(2026, 12, 15);
    let signal_id = conn
        .insert(
            "INSERT INTO signals (kind, key, batch_id, date) VALUES (?, ?, ?, ?) RETURNING id",
            vec![
                "symptom".into(),
                "headache".into(),
                "pg-batch".into(),
                d.into(),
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
            vec![d.into()],
        )
        .await
        .expect("insert day_context with default domain");
    let dc = conn
        .query_one("SELECT * FROM day_context WHERE id = ?", params![dc_id])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dc.str("domain").as_deref(), Some("signals"));

    // Out-of-range normalized coordinates are accepted (no extra CHECK).
    conn.execute(
        "INSERT INTO glp1_injections (drug, dose_mg, site_x, site_y, date, domain) \
         VALUES (?, ?, ?, ?, ?, ?)",
        vec![
            "tirzepatide".into(),
            5.0.into(),
            2.0.into(),
            2.0.into(),
            d.into(),
            "glp1".into(),
        ],
    )
    .await
    .expect("fresh postgres schema must match Alembic 0041 (no coord check)");
    conn.commit().await.expect("commit drift inserts");

    // ── Lazy transactions: rollback, commit, error, drop ──────────────────
    {
        let mut tx = db.acquire().await.expect("acquire");
        let now = vitals_core::timeutils::now_local();
        tx.execute(
            "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, ?, ?)",
            vec![
                "pg_lazy_rb".into(),
                json!({"x": 1}).into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .expect("lazy write");
        assert!(tx.is_in_transaction());
        tx.rollback().await.expect("rollback");
        assert!(tx
            .query_one(
                "SELECT * FROM app_settings WHERE key = ?",
                params!["pg_lazy_rb"]
            )
            .await
            .unwrap()
            .is_none());

        tx.begin().await.expect("begin");
        tx.execute(
            "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, ?, ?)",
            vec![
                "pg_lazy_commit".into(),
                json!({"x": 2}).into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .expect("write in tx");
        tx.begin().await.expect("idempotent begin");
        tx.commit().await.expect("commit");
        assert!(!tx.is_in_transaction());
    }
    {
        let mut check = db.acquire().await.expect("acquire");
        assert!(check
            .query_one(
                "SELECT * FROM app_settings WHERE key = ?",
                params!["pg_lazy_commit"],
            )
            .await
            .unwrap()
            .is_some());
    }

    // Error mid multi-step write aborts the transaction; rollback removes the
    // earlier write too.
    {
        let mut tx = db.acquire().await.expect("acquire");
        let now = vitals_core::timeutils::now_local();
        tx.execute(
            "INSERT INTO weight_logs (weight_kg, superseded, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vec![
                86.5.into(),
                false.into(),
                d.into(),
                "weight".into(),
                "manual".into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .expect("first weight");
        let dup = tx
            .execute(
                "INSERT INTO weight_logs (weight_kg, superseded, date, domain, source, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                vec![
                    87.0.into(),
                    false.into(),
                    d.into(),
                    "weight".into(),
                    "manual".into(),
                    now.into(),
                    now.into(),
                ],
            )
            .await;
        assert!(
            dup.is_err(),
            "partial unique index must reject duplicate active day"
        );
        tx.rollback().await.expect("rollback aborted transaction");
        let count = tx
            .query_scalar_i64(
                "SELECT COUNT(*) AS v FROM weight_logs WHERE date = ?",
                params![d],
            )
            .await
            .unwrap();
        assert_eq!(
            count,
            Some(0),
            "first insert must roll back with the transaction"
        );

        // Superseded duplicate on the same date is allowed by the predicate.
        tx.execute(
            "INSERT INTO weight_logs (weight_kg, superseded, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vec![
                86.5.into(),
                false.into(),
                d.into(),
                "weight".into(),
                "manual".into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .expect("active weight");
        tx.execute(
            "INSERT INTO weight_logs (weight_kg, superseded, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vec![
                87.0.into(),
                true.into(),
                d.into(),
                "weight".into(),
                "manual".into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .expect("superseded duplicate allowed");
        tx.commit().await.expect("commit weights");
    }

    // Drop without commit rolls back.
    {
        let mut tx = db.acquire().await.expect("acquire");
        let now = vitals_core::timeutils::now_local();
        tx.execute(
            "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, ?, ?)",
            vec![
                "pg_dropped_tx".into(),
                json!({"x": 3}).into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .expect("write before drop");
        assert!(tx.is_in_transaction());
    }
    {
        let mut check = db.acquire().await.expect("acquire");
        assert!(check
            .query_one(
                "SELECT * FROM app_settings WHERE key = ?",
                params!["pg_dropped_tx"],
            )
            .await
            .unwrap()
            .is_none());
    }

    // ── Existing 0041 + new Rust migration, idempotency, failure rollback ─
    migrate_with(&db, &[FRESH_MIGRATION, SECOND_MIGRATION])
        .await
        .expect("apply pending migration to existing 0041");
    migrate_with(&db, &[FRESH_MIGRATION, SECOND_MIGRATION])
        .await
        .expect("idempotent existing migration rerun");
    {
        let mut c = db.acquire().await.expect("acquire");
        let n = c
            .query_scalar_i64(
                "SELECT COUNT(*) AS v FROM rust_migrations WHERE version IN (?, ?)",
                params![FRESH_MIGRATION.version, SECOND_MIGRATION.version],
            )
            .await
            .unwrap();
        assert_eq!(n, Some(2));
        let col = c
            .query_one(
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_schema = 'public' AND table_name = 'test_rust_migr' AND column_name = 'extra'",
                vec![],
            )
            .await
            .unwrap();
        assert!(col.is_some(), "second migration added extra column");
        assert!(
            c.query_one(
                "SELECT * FROM app_settings WHERE key = ?",
                params!["pg_lazy_commit"],
            )
            .await
            .unwrap()
            .is_some(),
            "existing data kept across migration"
        );
    }
    let err = migrate_with(&db, &[FRESH_MIGRATION, SECOND_MIGRATION, FAILING_MIGRATION])
        .await
        .expect_err("failing Rust migration must abort");
    assert!(
        err.to_string().contains(FAILING_MIGRATION.version),
        "error must name the migration: {err}"
    );
    {
        let mut c = db.acquire().await.expect("acquire");
        assert!(!table_exists(&mut c, "should_rollback_pg").await);
        assert!(c
            .query_one(
                "SELECT * FROM rust_migrations WHERE version = ?",
                params![FAILING_MIGRATION.version],
            )
            .await
            .unwrap()
            .is_none());
    }

    // ── Raw payload upsert/refresh/sweep and JSONB round-trip ─────────────
    let raw = raw_payload_service::upsert_raw_payload(
        &mut conn,
        "weight",
        "manual",
        "ext-1",
        json!({"weight": 86.5, "tags": ["a", "b"]}),
    )
    .await
    .expect("upsert raw payload");
    let raw_id = raw.int("id").expect("raw id");
    conn.commit().await.expect("commit raw upsert");
    {
        let mut other = db.acquire().await.expect("acquire");
        let stored = raw_payload_service::find_raw_payload(&mut other, "weight", "manual", "ext-1")
            .await
            .unwrap()
            .expect("find raw payload");
        assert_eq!(
            stored
                .json("payload")
                .and_then(|v| v.get("weight").cloned()),
            Some(json!(86.5))
        );
    }
    assert!(raw_payload_service::mark_processed(&mut conn, raw_id)
        .await
        .unwrap());
    conn.commit().await.expect("commit processed");
    let refreshed = raw_payload_service::upsert_raw_payload(
        &mut conn,
        "weight",
        "manual",
        "ext-1",
        json!({"weight": 85.0}),
    )
    .await
    .unwrap();
    assert_eq!(refreshed.int("id"), Some(raw_id));
    assert!(refreshed.datetime("processed_at").is_none());
    assert_eq!(
        refreshed
            .json("payload")
            .and_then(|v| v.get("weight").cloned()),
        Some(json!(85.0))
    );
    conn.commit().await.expect("commit raw refresh");

    // ── translate_pg + casts on a real server ─────────────────────────────
    let cast_row = conn
        .query_one(
            "SELECT 'a?b' AS s, ? AS n, CAST(? AS TIME) AS t, ?::date AS d, ?::jsonb AS j",
            vec![
                SqlVal::Int(7),
                SqlVal::Text("22:15:00".to_string()),
                SqlVal::Date(d),
                SqlVal::Json(json!({"k": 1})),
            ],
        )
        .await
        .expect("translate/casts query")
        .expect("row");
    assert_eq!(cast_row.str("s").as_deref(), Some("a?b"));
    assert_eq!(cast_row.int("n"), Some(7));
    assert_eq!(cast_row.str("t").as_deref(), Some("22:15:00"));
    assert_eq!(cast_row.str("d").as_deref(), Some("2026-12-15"));
    assert_eq!(cast_row.json("j"), Some(json!({"k": 1})));

    // Session timezone is pinned to UTC and fractional timestamp precision
    // survives both TIMESTAMP and TIMESTAMPTZ decode paths.
    let tz_row = conn
        .query_one("SELECT current_setting('TimeZone') AS tz", vec![])
        .await
        .unwrap()
        .expect("timezone row");
    assert_eq!(tz_row.str("tz").as_deref(), Some("UTC"));
    let micro = Date::constant(2026, 3, 29).at(3, 30, 0, 123_456_000);
    let ts_row = conn
        .query_one(
            "SELECT ?::timestamp AS ts, (?::timestamp AT TIME ZONE 'UTC') AS tstz",
            vec![SqlVal::DateTime(micro), SqlVal::DateTime(micro)],
        )
        .await
        .unwrap()
        .expect("timestamp row");
    assert_eq!(ts_row.opt_datetime("ts"), Some(micro));
    assert_eq!(ts_row.opt_datetime("tstz"), Some(micro));

    // Conflict catalog sync works against JSONB + ON CONFLICT on Postgres.
    let stats = conflict_catalog::sync_catalog(&mut conn)
        .await
        .expect("sync conflict catalog");
    assert!(
        stats.total > 100,
        "expected curated rules, got {}",
        stats.total
    );
    conn.commit().await.expect("commit catalog");
    let count = conn
        .query_one("SELECT COUNT(*) AS n FROM conflict_rules", vec![])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count.int("n"), Some(stats.total as i64));
    let found = conn
        .query_one(
            "SELECT COUNT(*) AS n FROM conflict_rules WHERE condition_a @> ?::jsonb",
            vec![r#"{"domain":"glp1"}"#.into()],
        )
        .await
        .unwrap()
        .unwrap();
    assert!(found.int("n").unwrap_or(0) >= 0);

    // ── Configured pool/statement timeout apply on real Postgres ──────────
    let tuned = DbSettings {
        statement_timeout_ms: 1234,
        pool_size: 2,
        max_overflow: 1,
        pool_timeout: 5,
        pool_recycle: 120,
    };
    let tuned_db = Db::connect_with_settings(&url, &tuned)
        .await
        .expect("connect tuned postgres");
    let mut tconn = tuned_db.acquire().await.expect("acquire tuned");
    let timeout = tconn
        .query_one(
            "SELECT setting, unit FROM pg_settings WHERE name = 'statement_timeout'",
            vec![],
        )
        .await
        .unwrap()
        .expect("statement_timeout setting");
    assert_eq!(timeout.str("setting").as_deref(), Some("1234"));
    assert_eq!(timeout.str("unit").as_deref(), Some("ms"));
    let tuned_tz = tconn
        .query_one("SELECT current_setting('TimeZone') AS tz", vec![])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tuned_tz.str("tz").as_deref(), Some("UTC"));

    let short_timeout = DbSettings {
        statement_timeout_ms: 150,
        ..tuned.clone()
    };
    let fast_db = Db::connect_with_settings(&url, &short_timeout)
        .await
        .expect("connect short timeout postgres");
    let mut fconn = fast_db.acquire().await.expect("acquire fast");
    let timed_out = fconn.query_one("SELECT pg_sleep(1)", vec![]).await;
    assert!(
        timed_out.is_err(),
        "statement_timeout must cancel a slow query"
    );
}
