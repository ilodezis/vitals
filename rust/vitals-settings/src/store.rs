//! Internal helpers for the ``app_settings`` key/value JSON table.

use serde_json::Value;
use vitals_core::db::{Conn, DbRowHelpers};
use vitals_core::{params, CoreResult};

/// Read the decoded JSON value for ``key`` (``None`` when no row exists).
pub(crate) async fn read_json(conn: &mut Conn, key: &str) -> CoreResult<Option<Value>> {
    let row = conn
        .query_one("SELECT value FROM app_settings WHERE key = ?", params![key])
        .await?;
    Ok(row.and_then(|r| r.opt_json("value")))
}

/// Same as [`read_json`], taking a row lock on Postgres so read-modify-write
/// callers serialize while their transaction stays open (a no-op on SQLite).
pub(crate) async fn read_json_for_update(conn: &mut Conn, key: &str) -> CoreResult<Option<Value>> {
    conn.begin().await?;
    let sql = if conn.is_postgres() {
        "SELECT value FROM app_settings WHERE key = ? FOR UPDATE"
    } else {
        "SELECT value FROM app_settings WHERE key = ?"
    };
    let row = conn.query_one(sql, params![key]).await?;
    Ok(row.and_then(|r| r.opt_json("value")))
}

/// Insert or update the JSON ``value`` of an ``app_settings`` row atomically.
pub(crate) async fn write_json(conn: &mut Conn, key: &str, value: &Value) -> CoreResult<()> {
    vitals_core::db::upsert_setting(conn, key, value).await
}
