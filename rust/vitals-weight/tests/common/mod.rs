#![allow(dead_code)]

use jiff::civil::Date;
use serde_json::Value;
use std::sync::Once;
use vitals_core::db::{Conn, Db, DbRow, DbRowHelpers};
use vitals_core::migrate::migrate;
use vitals_core::params;
use vitals_core::runtime_settings;
use vitals_weight::weight_service::WeightLog;

pub fn d(y: i16, m: i8, day: i8) -> Date {
    jiff::civil::date(y, m, day)
}

pub async fn db() -> (Db, Conn) {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        runtime_settings::set_env("VITALS_HEIGHT_CM", "190");
        runtime_settings::set_env("VITALS_SEX", "male");
        runtime_settings::discard("VITALS_BODY_FAT_SOURCE");
    });
    let db = Db::connect_memory().await.expect("connect sqlite");
    migrate(&db).await.expect("migrate");
    let conn = db.acquire().await.expect("acquire");
    (db, conn)
}

pub async fn log_manual(conn: &mut Conn, on_date: Date, kg: f64) -> WeightLog {
    vitals_weight::weight_service::log_weight(conn, on_date, kg, "manual", None, None, false)
        .await
        .expect("log weight")
}

pub async fn log_source(conn: &mut Conn, on_date: Date, kg: f64, source: &str) -> WeightLog {
    vitals_weight::weight_service::log_weight(conn, on_date, kg, source, None, None, false)
        .await
        .expect("log weight")
}

pub async fn weight_rows(conn: &mut Conn, on_date: Date) -> Vec<DbRow> {
    conn.query_all(
        "SELECT * FROM weight_logs WHERE date = ? ORDER BY id",
        params![on_date],
    )
    .await
    .expect("weight rows")
}

pub async fn count(conn: &mut Conn, sql: &str) -> i64 {
    conn.query_one(sql, vec![])
        .await
        .expect("count query")
        .and_then(|r| r.int("v"))
        .unwrap_or(0)
}

pub async fn insert_block_rule(conn: &mut Conn, domain: &str, message: &str) {
    conn.execute(
        "INSERT INTO conflict_rules \
         (rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, active, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        params![
            "hard_block",
            domain,
            Value::Object(Default::default()),
            domain,
            Value::Object(Default::default()),
            "block",
            message,
            true
        ],
    )
    .await
    .expect("insert conflict rule");
}

pub async fn active_alerts(conn: &mut Conn, domain: &str) -> Vec<DbRow> {
    conn.query_all(
        "SELECT * FROM system_alerts WHERE domain = ? AND resolved_at IS NULL ORDER BY id",
        params![domain],
    )
    .await
    .expect("alerts")
}

pub fn close(a: f64, b: f64, eps: f64) -> bool {
    (a - b).abs() <= eps
}

pub fn json_f64(value: &Value, key: &str) -> Option<f64> {
    value.get(key).and_then(|v| v.as_f64())
}
