use jiff::civil::Date;
use serde_json::json;
use vitals_core::db::{Db, DbRowHelpers, SqlVal};
use vitals_core::migrate::migrate;
use vitals_core::params;

#[tokio::test]
async fn schema_and_dynamic_rows_roundtrip() {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    let mut conn = db.acquire().await.expect("acquire");

    // App settings seeded as JSON text in sqlite.
    let row = conn
        .query_one(
            "SELECT key, value, created_at FROM app_settings WHERE key = ?",
            params!["enabled_modules"],
        )
        .await
        .unwrap()
        .expect("seeded row");
    assert_eq!(row.str("key").as_deref(), Some("enabled_modules"));
    let value = row.json("value").expect("json value");
    assert_eq!(value.get("weight"), Some(&json!(true)));
    assert!(row.datetime("created_at").is_some());

    // Insert weight log with date, bool, json.
    let id = conn
        .insert(
            "INSERT INTO raw_payloads (domain, source, external_id, fetched_at, payload) VALUES (?, ?, ?, ?, ?) RETURNING id",
            vec![
                "weight".into(),
                "manual".into(),
                SqlVal::NullText,
                vitals_core::timeutils::now_local().into(),
                json!({"weight": 86.5}).into(),
            ],
        )
        .await
        .expect("insert raw");
    assert!(id > 0);
    let d = Date::constant(2026, 12, 15);
    let wid = conn
        .insert(
            "INSERT INTO weight_logs (weight_kg, superseded, date, domain, source, raw_payload_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                86.5.into(),
                false.into(),
                d.into(),
                "weight".into(),
                "manual".into(),
                id.into(),
                vitals_core::timeutils::now_local().into(),
                vitals_core::timeutils::now_local().into(),
            ],
        )
        .await
        .expect("insert weight");
    let row = conn
        .query_one("SELECT * FROM weight_logs WHERE id = ?", params![wid])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.str("date").as_deref(), Some("2026-12-15"));
    assert_eq!(row.opt_bool("superseded"), Some(false));
    assert_eq!(row.float("weight_kg"), Some(86.5));
    assert_eq!(row.int("raw_payload_id"), Some(id));
    // partial unique index active
    let dup = conn
        .execute(
            "INSERT INTO weight_logs (weight_kg, superseded, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            vec![
                87.0.into(),
                false.into(),
                d.into(),
                "weight".into(),
                "manual".into(),
                vitals_core::timeutils::now_local().into(),
                vitals_core::timeutils::now_local().into(),
            ],
        )
        .await;
    assert!(dup.is_err());
}

#[tokio::test]
async fn dropping_conn_mid_transaction_rolls_back_before_reuse() {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    {
        let mut conn = db.acquire().await.expect("acquire");
        conn.begin().await.expect("begin");
        conn.execute(
            "INSERT INTO app_settings (\"key\", value, created_at, updated_at) VALUES (?, ?, ?, ?)",
            vec![
                "dropped_tx_test".into(),
                json!({"x": 1}).into(),
                vitals_core::timeutils::now_local().into(),
                vitals_core::timeutils::now_local().into(),
            ],
        )
        .await
        .expect("insert inside tx");
        // Dropped without commit: Drop must roll back asynchronously before the
        // single pooled SQLite connection is handed to the next caller.
    }
    let mut conn = db.acquire().await.expect("acquire after drop");
    let row = conn
        .query_one(
            "SELECT \"key\" FROM app_settings WHERE \"key\" = ?",
            params!["dropped_tx_test"],
        )
        .await
        .expect("query");
    assert!(row.is_none(), "uncommitted transaction must be rolled back");
}

#[tokio::test]
async fn lazy_autobegin_reads_stay_outside_and_writes_need_commit_or_rollback() {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    {
        let mut conn = db.acquire().await.expect("acquire");
        let now = vitals_core::timeutils::now_local();
        assert!(!conn.is_in_transaction());

        // Pure reads never open a transaction.
        conn.execute_simple("SELECT 1")
            .await
            .expect("select simple");
        assert!(
            !conn.is_in_transaction(),
            "SELECT must not autobegin a transaction"
        );
        conn.query_one("SELECT 1 AS v", vec![])
            .await
            .expect("select query")
            .expect("row");
        assert!(
            !conn.is_in_transaction(),
            "query_one SELECT must not autobegin"
        );

        // First write opens a transaction lazily; rollback discards it.
        conn.execute(
            "INSERT INTO app_settings (\"key\", value, created_at, updated_at) VALUES (?, ?, ?, ?)",
            vec![
                "lazy_rolled_back".into(),
                json!({"x": 1}).into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .expect("lazy write");
        assert!(conn.is_in_transaction(), "write must autobegin");
        conn.rollback().await.expect("rollback");
        assert!(!conn.is_in_transaction());
        assert!(conn
            .query_one(
                "SELECT * FROM app_settings WHERE \"key\" = ?",
                params!["lazy_rolled_back"],
            )
            .await
            .unwrap()
            .is_none());

        // Explicit begin is idempotent even after a write already autobegan.
        conn.begin().await.expect("begin");
        conn.execute(
            "INSERT INTO app_settings (\"key\", value, created_at, updated_at) VALUES (?, ?, ?, ?)",
            vec![
                "lazy_committed".into(),
                json!({"x": 2}).into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .expect("write in tx");
        conn.begin().await.expect("second begin is idempotent");
        assert!(conn.is_in_transaction());
        conn.commit().await.expect("commit");
        assert!(!conn.is_in_transaction());
    }
    // A fresh acquire reuses the pooled connection but sees the committed row.
    let mut conn = db.acquire().await.expect("acquire");
    let row = conn
        .query_one(
            "SELECT * FROM app_settings WHERE \"key\" = ?",
            params!["lazy_committed"],
        )
        .await
        .unwrap()
        .expect("committed row must persist");
    assert_eq!(row.json("value"), Some(json!({"x": 2})));
}

#[tokio::test]
async fn error_in_middle_of_multi_step_write_rolls_back_the_whole_transaction() {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    let mut conn = db.acquire().await.expect("acquire");
    let d = Date::constant(2026, 12, 15);
    let now = vitals_core::timeutils::now_local();
    conn.execute(
        "INSERT INTO weight_logs (weight_kg, superseded, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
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
    .expect("first step");
    assert!(conn.is_in_transaction());
    let dup = conn
        .execute(
            "INSERT INTO weight_logs (weight_kg, superseded, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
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
    assert!(dup.is_err(), "second step violates active-day unique index");
    conn.rollback().await.expect("rollback");
    let count = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM weight_logs", vec![])
        .await
        .unwrap();
    assert_eq!(count, Some(0), "the first step must be rolled back too");
}

#[tokio::test]
async fn dropping_conn_after_lazy_write_rolls_back_without_explicit_begin() {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    {
        let mut conn = db.acquire().await.expect("acquire");
        let now = vitals_core::timeutils::now_local();
        conn.execute(
            "INSERT INTO app_settings (\"key\", value, created_at, updated_at) VALUES (?, ?, ?, ?)",
            vec![
                "dropped_lazy".into(),
                json!({"x": 1}).into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .expect("lazy write");
        assert!(conn.is_in_transaction());
    }
    let mut conn = db.acquire().await.expect("acquire after drop");
    let row = conn
        .query_one(
            "SELECT * FROM app_settings WHERE \"key\" = ?",
            params!["dropped_lazy"],
        )
        .await
        .unwrap();
    assert!(row.is_none(), "drop must roll back a lazy transaction");
}

#[tokio::test]
async fn db_pool_and_statement_settings_are_applied() {
    use vitals_core::config::{CoreConfig, DbSettings};

    let settings = DbSettings {
        statement_timeout_ms: 4321,
        pool_size: 3,
        max_overflow: 2,
        pool_timeout: 7,
        pool_recycle: 120,
    };
    assert_eq!(settings.pg_max_connections(), 5);
    let startup = vitals_core::db::postgres_startup_options(&settings);
    assert_eq!(startup[0], ("timezone", "UTC".to_string()));
    assert_eq!(startup[1], ("statement_timeout", "4321".to_string()));

    let defaults = DbSettings::default();
    assert_eq!(defaults.pg_max_connections(), 30);
    assert_eq!(CoreConfig::defaults().db_pool_size, 20);
    assert_eq!(DbSettings::from_config(&CoreConfig::defaults()), defaults);

    let db = Db::connect_with_settings("sqlite::memory:", &settings)
        .await
        .expect("connect with settings");
    let mut conn = db.acquire().await.expect("acquire");
    let busy_timeout = conn
        .query_scalar_i64("PRAGMA busy_timeout", vec![])
        .await
        .expect("busy_timeout pragma");
    assert_eq!(busy_timeout, Some(4321));
}
