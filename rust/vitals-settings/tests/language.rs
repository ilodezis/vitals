use serde_json::{json, Value};
use vitals_core::db::{Db, DbRowHelpers, SqlVal};
use vitals_core::params;
use vitals_runtime::RedisHandle;
use vitals_settings::language_service::{
    get_language, is_supported, sanitize, set_language, DEFAULT, REDIS_KEY, SETTINGS_KEY,
};

async fn test_conn() -> (Db, vitals_core::db::Conn) {
    let db = Db::connect_memory().await.unwrap();
    vitals_core::migrate::migrate(&db).await.unwrap();
    let conn = db.acquire().await.unwrap();
    (db, conn)
}

#[tokio::test]
async fn default_is_english_on_empty_db() {
    let (_db, mut conn) = test_conn().await;
    assert_eq!(get_language(&mut conn, None).await, DEFAULT);
    assert_eq!(vitals_core::i18n::current_lang(), "en");
}

#[tokio::test]
async fn set_language_persists_and_coerces_unknown() {
    let (_db, mut conn) = test_conn().await;
    let lang = set_language(&mut conn, "ru", None).await.unwrap();
    assert_eq!(lang, "ru");
    assert_eq!(get_language(&mut conn, None).await, "ru");
    assert_eq!(vitals_core::i18n::current_lang(), "ru");

    // Unknown values fall back to en.
    let lang = set_language(&mut conn, "de", None).await.unwrap();
    assert_eq!(lang, "en");
    assert_eq!(get_language(&mut conn, None).await, "en");

    let row = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            params![SETTINGS_KEY],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.json("value"), Some(Value::String("en".into())));
}

#[tokio::test]
async fn redis_cache_is_read_through_and_primed() {
    let (_db, mut conn) = test_conn().await;
    let redis = RedisHandle::memory();
    set_language(&mut conn, "ru", Some(&redis)).await.unwrap();
    assert_eq!(redis.get(REDIS_KEY).await.as_deref(), Some("ru"));

    // DB no longer has the row, but the cache still answers.
    conn.execute(
        "DELETE FROM app_settings WHERE key = ?",
        params![SETTINGS_KEY],
    )
    .await
    .unwrap();
    assert_eq!(get_language(&mut conn, Some(&redis)).await, "ru");
    assert_eq!(get_language(&mut conn, None).await, "en");

    // A DB read primes the cache.
    let fresh = RedisHandle::memory();
    conn.execute(
        "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        vec![SETTINGS_KEY.into(), SqlVal::Json(json!("ru"))],
    )
    .await
    .unwrap();
    assert_eq!(get_language(&mut conn, Some(&fresh)).await, "ru");
    assert_eq!(fresh.get(REDIS_KEY).await.as_deref(), Some("ru"));
}

#[tokio::test]
async fn malformed_row_uses_default() {
    let (_db, mut conn) = test_conn().await;
    conn.execute(
        "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        vec![SETTINGS_KEY.into(), SqlVal::Json(json!(42))],
    )
    .await
    .unwrap();
    assert_eq!(get_language(&mut conn, None).await, "en");
    assert!(is_supported("en"));
    assert!(is_supported("ru"));
    assert!(!is_supported("de"));
    assert_eq!(sanitize(&json!("ru")), "ru");
    assert_eq!(sanitize(&json!("xx")), "en");
    assert_eq!(sanitize(&json!(null)), "en");
}
