#![allow(dead_code)]

use jiff::civil::{Date, DateTime};
use serde_json::json;
use vitals_core::db::{Conn, Db, SqlVal};
use vitals_core::migrate::ensure_schema;

pub async fn setup() -> (Db, Conn) {
    let db = Db::connect_memory().await.expect("sqlite memory");
    ensure_schema(&db).await.expect("schema");
    let conn = db.acquire().await.expect("connection");
    (db, conn)
}

pub fn now() -> DateTime {
    vitals_core::timeutils::now_local()
}

pub async fn log_weight(conn: &mut Conn, date: Date, weight_kg: f64) {
    let affected = conn
        .execute(
            "UPDATE weight_logs SET weight_kg = ?, updated_at = ? WHERE date = ? AND superseded = ?",
            vec![
                SqlVal::Float(weight_kg),
                SqlVal::DateTime(now()),
                SqlVal::Date(date),
                SqlVal::Bool(false),
            ],
        )
        .await
        .expect("update weight");
    if affected > 0 {
        return;
    }
    conn.insert(
        "INSERT INTO weight_logs (date, domain, source, weight_kg, superseded, created_at, \
         updated_at) VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
        vec![
            SqlVal::Date(date),
            SqlVal::from("weight"),
            SqlVal::from("manual"),
            SqlVal::Float(weight_kg),
            SqlVal::Bool(false),
            SqlVal::DateTime(now()),
            SqlVal::DateTime(now()),
        ],
    )
    .await
    .expect("insert weight");
}

pub async fn add_conflict_rule(conn: &mut Conn, domain: &str, severity: &str, message: &str) {
    conn.insert(
        "INSERT INTO conflict_rules (rule_type, domain_a, condition_a, domain_b, \
         condition_b, severity, message, active, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        vec![
            SqlVal::from("hard_block"),
            SqlVal::from(domain),
            SqlVal::Json(json!({})),
            SqlVal::from(domain),
            SqlVal::Json(json!({})),
            SqlVal::from(severity),
            SqlVal::from(message),
            SqlVal::Bool(true),
            SqlVal::DateTime(now()),
            SqlVal::DateTime(now()),
        ],
    )
    .await
    .expect("insert conflict rule");
}
