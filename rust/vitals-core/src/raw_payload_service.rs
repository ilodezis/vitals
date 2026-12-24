//! Helpers for the central `raw_payloads` JSON store, ported from
//! `vitals/services/raw_payload_service.py`.

use crate::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use crate::errors::CoreResult;
use crate::timeutils::{db_now, format_datetime};
use async_trait::async_trait;
use jiff::SignedDuration;
use serde_json::{json, Map, Value};

pub const REPARSE_WINDOW_DAYS: i64 = 14;
pub const REPARSE_BATCH: i64 = 20;

/// Stamped into an upload's raw payload when the owner discards its preview.
pub const REJECTED_KEY: &str = "_rejected_at";

/// The stored raw payload for `(domain, source, external_id)`, if any.
pub async fn find_raw_payload(
    conn: &mut Conn,
    domain: &str,
    source: &str,
    external_id: &str,
) -> CoreResult<Option<DbRow>> {
    conn.query_one(
        "SELECT * FROM raw_payloads WHERE domain = ? AND source = ? AND external_id = ?",
        crate::params![domain, source, external_id],
    )
    .await
}

async fn get_by_id(conn: &mut Conn, id: i64) -> CoreResult<Option<DbRow>> {
    conn.query_one(
        "SELECT * FROM raw_payloads WHERE id = ?",
        crate::params![id],
    )
    .await
}

/// Insert or refresh the raw payload for `(domain, source, external_id)`.
/// Refreshing resets `processed_at` to `NULL` ("re-parse pending") and sets
/// `fetched_at` to now.
pub async fn upsert_raw_payload(
    conn: &mut Conn,
    domain: &str,
    source: &str,
    external_id: &str,
    payload: Value,
) -> CoreResult<DbRow> {
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO raw_payloads (domain, source, external_id, fetched_at, payload, processed_at) \
             VALUES (?, ?, ?, ?, ?, NULL) \
             ON CONFLICT (domain, source, external_id) WHERE external_id IS NOT NULL \
             DO UPDATE SET payload = EXCLUDED.payload, fetched_at = EXCLUDED.fetched_at, processed_at = NULL \
             RETURNING id",
            vec![
                domain.into(),
                source.into(),
                external_id.into(),
                SqlVal::DateTime(now),
                SqlVal::Json(payload),
            ],
        )
        .await?;
    get_by_id(conn, id)
        .await?
        .ok_or_else(|| crate::errors::CoreError::NotFound(format!("raw_payload {id}")))
}

fn is_null_field(row: &DbRow, col: &str) -> bool {
    row.v(col).map(|v| v.is_null()).unwrap_or(true)
}

/// Record that the owner discarded an upload's preview (Cancel / Skip).
/// Returns `false` for an unknown row, another domain's row, or a row already
/// processed/confirmed.
pub async fn reject_upload(conn: &mut Conn, raw_payload_id: i64, domain: &str) -> CoreResult<bool> {
    let Some(row) = get_by_id(conn, raw_payload_id).await? else {
        return Ok(false);
    };
    if row.str("domain").as_deref() != Some(domain) || !is_null_field(&row, "processed_at") {
        return Ok(false);
    }
    let stamp = db_now();
    let payload = row.json("payload").unwrap_or(Value::Null);
    let mut map = match payload {
        Value::Object(map) => map,
        other => {
            let mut m = Map::new();
            m.insert("_unparsed".to_string(), other);
            m
        }
    };
    map.insert(
        REJECTED_KEY.to_string(),
        Value::String(format_datetime(stamp)),
    );
    conn.execute(
        "UPDATE raw_payloads SET payload = ?, processed_at = ? WHERE id = ?",
        vec![
            SqlVal::Json(Value::Object(map)),
            SqlVal::DateTime(stamp),
            SqlVal::Int(raw_payload_id),
        ],
    )
    .await?;
    Ok(true)
}

/// A re-parse callback for [`sweep_domain`]. In Python this is an async
/// function `(session, raw_row) -> Any`; in Rust a small trait object keeps
/// the callback async without boxing futures at every call site.
#[async_trait]
pub trait ReparseCallback: Send {
    async fn reparse(&mut self, conn: &mut Conn, raw: DbRow) -> CoreResult<()>;
}

/// Select up to `limit` pending raw rows for `domain` (processed_at IS NULL)
/// within `since_days` of `fetched_at`, excluding rows that already have a
/// normalized child.
///
/// `has_normalized` is a trusted SQL boolean condition correlated to
/// `raw_payloads.id` that is true when a normalized child exists (e.g.
/// `"EXISTS (SELECT 1 FROM hevy_workouts w WHERE w.raw_payload_id = raw_payloads.id)"`).
/// It is negated by this function, mirroring Python's `~has_normalized`.
pub async fn select_pending_raw_payloads(
    conn: &mut Conn,
    domain: &str,
    has_normalized: &str,
    limit: i64,
    since_days: i64,
) -> CoreResult<Vec<DbRow>> {
    let cutoff = db_now()
        .checked_sub(SignedDuration::from_hours(since_days.saturating_mul(24)))
        .unwrap_or(db_now());
    let sql = format!(
        "SELECT * FROM raw_payloads \
         WHERE domain = ? AND processed_at IS NULL AND fetched_at >= ? AND NOT ({has_normalized}) \
         ORDER BY id LIMIT ?"
    );
    conn.query_all(
        &sql,
        vec![domain.into(), SqlVal::DateTime(cutoff), SqlVal::Int(limit)],
    )
    .await
}

/// Stamp `processed_at` on one raw payload row.
pub async fn mark_processed(conn: &mut Conn, raw_payload_id: i64) -> CoreResult<bool> {
    let now = db_now();
    let affected = conn
        .execute(
            "UPDATE raw_payloads SET processed_at = ? WHERE id = ?",
            vec![SqlVal::DateTime(now), SqlVal::Int(raw_payload_id)],
        )
        .await?;
    Ok(affected > 0)
}

/// Generic re-parse sweep with the default batch/window.
pub async fn sweep_domain(
    conn: &mut Conn,
    domain: &str,
    has_normalized: &str,
    reparse: &mut dyn ReparseCallback,
) -> CoreResult<usize> {
    sweep_domain_opts(
        conn,
        domain,
        has_normalized,
        reparse,
        REPARSE_BATCH,
        REPARSE_WINDOW_DAYS,
    )
    .await
}

/// Generic re-parse sweep with explicit batch/window limits. A failing
/// callback is logged and skipped; `processed_at` is stamped only after a
/// successful callback. Does not commit — the caller owns the transaction.
pub async fn sweep_domain_opts(
    conn: &mut Conn,
    domain: &str,
    has_normalized: &str,
    reparse: &mut dyn ReparseCallback,
    limit: i64,
    since_days: i64,
) -> CoreResult<usize> {
    let rows = select_pending_raw_payloads(conn, domain, has_normalized, limit, since_days).await?;
    let mut done = 0usize;
    for row in rows {
        let id = row.int("id").unwrap_or_default();
        match reparse.reparse(conn, row).await {
            Ok(()) => {
                mark_processed(conn, id).await?;
                done += 1;
            }
            Err(e) => {
                tracing::warn!(domain = domain, raw_id = id, error = %e, "re-parse failed for raw payload");
            }
        }
    }
    Ok(done)
}

/// Helper for callers that only need the JSON payload value of a row.
pub fn payload_value(row: &DbRow) -> Value {
    row.json("payload").unwrap_or(Value::Null)
}

/// Serialize the raw payload row as JSON (timestamps as naive ISO strings).
pub fn raw_payload_to_json(row: &DbRow) -> Value {
    json!({
        "id": row.int("id"),
        "domain": row.str("domain"),
        "source": row.str("source"),
        "external_id": row.opt_str("external_id"),
        "fetched_at": row.datetime("fetched_at").map(crate::timeutils::format_datetime),
        "processed_at": row.datetime("processed_at").map(crate::timeutils::format_datetime),
        "payload": row.json("payload"),
    })
}
