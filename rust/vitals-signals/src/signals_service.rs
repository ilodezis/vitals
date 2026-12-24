//! Signals service — capture free text, keep the original, fold keys on read.
//!
//! Ported from `vitals/services/signals_service.py`. The Python module has no
//! keyword/regex parser: `parse` is an injected callable (the LLM-backed parser
//! lives in `vitals/services/proactive/inbound.py`). Here it is an async
//! [`Parser`] trait, so `ingest_text` / `reparse_unparsed` stay testable without
//! a network.
//!
//! Invariants preserved:
//! 1. raw text is written to `raw_payloads` before parsing starts;
//! 2. one phrase can become several rows sharing a `batch_id`;
//! 3. stored keys are left as written; aliases fold in on read;
//! 4. `misparse` rows leave chart reads but stay in the table.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;

use jiff::civil::{Date, DateTime, Time};
use serde_json::{json, Value};
use uuid::Uuid;
use vitals_core::alerts_service;
use vitals_core::db::{Conn, Db, DbRow, DbRowHelpers, SqlVal};
use vitals_core::enums::SIGNAL_KINDS;
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::i18n::t;
use vitals_core::params;
use vitals_core::raw_payload_service;
use vitals_core::timeutils::{db_now, format_date, now_local, today_local};

pub const DOMAIN: &str = "signals";

/// One unresolved row while the parser is down, not one per message sent.
pub const PARSER_FAILED_ALERT_KEY: &str = "signal_parser_failed";

/// Alias (as some parse once wrote it) → canonical key. Applied on **read**
/// only; stored rows keep their original spelling.
pub const KEY_ALIASES: &[(&str, &str)] = &[
    ("sleepy", "sleepiness"),
    ("sleepy_af", "sleepiness"),
    ("drowsiness", "sleepiness"),
    ("head_ache", "headache"),
    ("headaches", "headache"),
    ("coffee_late", "caffeine_late"),
    ("late_coffee", "caffeine_late"),
    ("energy", "energy_level"),
    ("computer_day", "sedentary"),
    ("desk_day", "sedentary"),
    ("inactive", "sedentary"),
    ("low_activity", "sedentary"),
    ("walking_day", "on_feet"),
    ("on_the_move", "on_feet"),
    ("worked_late", "long_work_day"),
    ("overtime", "long_work_day"),
    ("busy_day", "workload_high"),
    ("work_overload", "workload_high"),
    ("stressful_day", "stress"),
];

/// Canonical form of a stored key. Cheap slug hygiene + the alias table.
pub fn normalize_key(key: &str) -> String {
    let slug = slug_key(key);
    KEY_ALIASES
        .iter()
        .find(|(alias, _)| *alias == slug)
        .map(|(_, canonical)| (*canonical).to_string())
        .unwrap_or(slug)
}

/// Write-side hygiene: lowercase, trimmed, spaces/dashes → underscore.
pub fn slug_key(key: &str) -> String {
    key.trim()
        .to_lowercase()
        .replace('-', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("_")
}

/// Every stored spelling that folds to `canonical`, sorted for deterministic SQL.
pub fn stored_keys_for(canonical: &str) -> Vec<String> {
    let canonical = normalize_key(canonical);
    let mut keys = BTreeSet::new();
    keys.insert(canonical.clone());
    for (alias, target) in KEY_ALIASES {
        if *target == canonical {
            keys.insert((*alias).to_string());
        }
    }
    keys.into_iter().collect()
}

// ── Capture ───────────────────────────────────────────────────────────────────

/// Result of one parser call. `Err` is caught by `ingest_text` / `reparse_unparsed`
/// (the message stays raw and pending; a parser-outage alert is raised).
pub type ParseFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<Value>, String>> + Send + 'a>>;

pub trait Parser: Send + Sync {
    fn parse<'a>(&'a self, text: &'a str) -> ParseFuture<'a>;
}

/// True when a JSON value is truthy under Python's `bool()` rules.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `str(value)` for the scalar shapes parser JSON can carry.
fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

/// `time.fromisoformat(s)` for the shapes the parser emits (`HH:MM`, optional
/// seconds/fraction). Naive result; invalid input returns `None`.
fn parse_time_iso(raw: &str) -> Option<Time> {
    if let Ok(time) = raw.parse::<Time>() {
        return Some(time);
    }
    for fmt in [
        "%H:%M:%S%.f",
        "%H:%M:%S",
        "%H:%M",
        "%H%M%S%.f",
        "%H%M%S",
        "%H%M",
    ] {
        if let Ok(time) = Time::strptime(fmt, raw) {
            return Some(time);
        }
    }
    None
}

/// Python `time.isoformat()` formatting: seconds always, microseconds only when
/// non-zero.
fn format_time_iso(time: Time) -> String {
    let base = format!(
        "{:02}:{:02}:{:02}",
        time.hour(),
        time.minute(),
        time.second()
    );
    let micros = time.subsec_nanosecond() / 1_000;
    if micros == 0 {
        base
    } else {
        format!("{base}.{micros:06}")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Signal {
    pub id: i64,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub kind: String,
    pub key: String,
    pub value_num: Option<f64>,
    pub unit: Option<String>,
    pub note: Option<String>,
    pub at_time: Option<Time>,
    pub raw_id: Option<i64>,
    pub batch_id: String,
    pub misparse: bool,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

fn signal_from_row(row: &DbRow) -> CoreResult<Signal> {
    let id = row
        .int("id")
        .ok_or_else(|| CoreError::Db("signals row missing id".to_string()))?;
    let date = row
        .date("date")
        .ok_or_else(|| CoreError::Db("signals row missing date".to_string()))?;
    let domain = row
        .str("domain")
        .ok_or_else(|| CoreError::Db("signals row missing domain".to_string()))?;
    let source = row
        .str("source")
        .ok_or_else(|| CoreError::Db("signals row missing source".to_string()))?;
    let kind = row
        .str("kind")
        .ok_or_else(|| CoreError::Db("signals row missing kind".to_string()))?;
    let key = row
        .str("key")
        .ok_or_else(|| CoreError::Db("signals row missing key".to_string()))?;
    let batch_id = row
        .str("batch_id")
        .ok_or_else(|| CoreError::Db("signals row missing batch_id".to_string()))?;
    let at_time = row.opt_str("at_time").and_then(|raw| parse_time_iso(&raw));
    Ok(Signal {
        id,
        date,
        domain,
        source,
        kind,
        key,
        value_num: row.opt_float("value_num"),
        unit: row.opt_str("unit"),
        note: row.opt_str("note"),
        at_time,
        raw_id: row.opt_int("raw_id"),
        batch_id,
        misparse: row.opt_bool("misparse").unwrap_or(false),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

struct CoercedSignal {
    kind: String,
    key: String,
    value_num: Option<f64>,
    unit: Option<String>,
    note: Option<String>,
    at_time: Option<Time>,
}

/// Validate one parsed fact. `None` = unusable, drop it (raw still has it).
fn coerce_item(item: &Value) -> Option<CoercedSignal> {
    let Value::Object(obj) = item else {
        return None;
    };

    let kind_value = obj.get("kind").cloned().unwrap_or(Value::Null);
    let kind = if truthy(&kind_value) {
        py_str(&kind_value)
    } else {
        String::new()
    }
    .trim()
    .to_lowercase();
    if !SIGNAL_KINDS.contains(&kind.as_str()) {
        return None;
    }

    let key_value = obj.get("key").cloned().unwrap_or(Value::Null);
    let key_slug = if truthy(&key_value) {
        slug_key(&py_str(&key_value))
    } else {
        String::new()
    };
    if key_slug.is_empty() {
        return None;
    }
    let key: String = key_slug.chars().take(64).collect();

    let value_num = match obj.get("value_num") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(_) => None,
    };

    let at_time = match obj.get("at_time") {
        Some(Value::String(s)) => parse_time_iso(s),
        _ => None,
    };

    let unit = obj
        .get("unit")
        .filter(|v| truthy(v))
        .map(|v| py_str(v).chars().take(16).collect::<String>());
    let note = obj.get("note").filter(|v| truthy(v)).map(py_str);

    Some(CoercedSignal {
        kind,
        key,
        value_num,
        unit,
        note,
        at_time,
    })
}

/// Persist one parsed fact batch. Every row shares `batch_id`; invalid items are
/// dropped silently (the raw message still has the original text).
pub async fn create_signals(
    conn: &mut Conn,
    items: &[Value],
    on_date: Option<Date>,
    source: &str,
    raw_id: Option<i64>,
    batch_id: Option<&str>,
) -> CoreResult<Vec<Signal>> {
    let on_date = on_date.unwrap_or_else(today_local);
    let batch_id = match batch_id {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => Uuid::new_v4().simple().to_string(),
    };
    let now = db_now();
    let at_time_sql = if conn.is_postgres() {
        "CAST(? AS TIME)"
    } else {
        "?"
    };
    let sql = format!(
        "INSERT INTO signals (kind, key, value_num, unit, note, at_time, raw_id, batch_id, misparse, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, {at_time_sql}, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id"
    );

    let mut rows = Vec::new();
    for item in items {
        let Some(fields) = coerce_item(item) else {
            continue;
        };
        let at_time_text = fields.at_time.map(format_time_iso);
        let id = conn
            .insert(
                &sql,
                params![
                    fields.kind.clone(),
                    fields.key.clone(),
                    fields.value_num,
                    fields.unit.clone(),
                    fields.note.clone(),
                    at_time_text,
                    raw_id,
                    batch_id.clone(),
                    false,
                    on_date,
                    DOMAIN,
                    source,
                    now,
                    now
                ],
            )
            .await?;
        rows.push(Signal {
            id,
            date: on_date,
            domain: DOMAIN.to_string(),
            source: source.to_string(),
            kind: fields.kind,
            key: fields.key,
            value_num: fields.value_num,
            unit: fields.unit,
            note: fields.note,
            at_time: fields.at_time,
            raw_id,
            batch_id: batch_id.clone(),
            misparse: false,
            created_at: Some(now),
            updated_at: Some(now),
        });
    }
    Ok(rows)
}

/// Park the incoming message in `raw_payloads` before anything can fail.
///
/// `external_id` is the channel's own message id so a webhook retry refreshes
/// the same raw row. `processed` stamps rows that must never reach the re-parse
/// sweep (slash commands, questions). Callers own the transaction boundary.
pub async fn store_raw_text(
    conn: &mut Conn,
    text: &str,
    external_id: Option<&str>,
    source: &str,
    processed: bool,
) -> CoreResult<DbRow> {
    let external_id = match external_id {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => Uuid::new_v4().simple().to_string(),
    };
    let received_at = now_local().strftime("%Y-%m-%dT%H:%M:%S").to_string();
    let mut raw = raw_payload_service::upsert_raw_payload(
        conn,
        DOMAIN,
        source,
        &external_id,
        json!({"text": text, "received_at": received_at}),
    )
    .await?;
    if processed {
        let id = raw
            .int("id")
            .ok_or_else(|| CoreError::Db("raw_payloads row missing id".to_string()))?;
        raw_payload_service::mark_processed(conn, id).await?;
        if let Some(refreshed) =
            raw_payload_service::find_raw_payload(conn, DOMAIN, source, &external_id).await?
        {
            raw = refreshed;
        }
    }
    Ok(raw)
}

/// Commit a raw message in its own short transaction before any LLM call runs.
pub async fn store_raw_text_committed(
    db: &Db,
    text: &str,
    external_id: Option<&str>,
    source: &str,
    processed: bool,
) -> CoreResult<DbRow> {
    let mut conn = db.acquire().await?;
    conn.begin().await?;
    let result = store_raw_text(&mut conn, text, external_id, source, processed).await;
    match result {
        Ok(raw) => {
            conn.commit().await?;
            Ok(raw)
        }
        Err(err) => {
            let _ = conn.rollback().await;
            Err(err)
        }
    }
}

/// The one entry point for incoming free text on an existing connection. Raw
/// first, parse second; a parser failure costs the batch, never the message, and
/// raises the parser alert. A successful parse with zero facts still marks the
/// raw row processed so chatter is not re-sent to the LLM for days.
pub async fn ingest_text(
    conn: &mut Conn,
    text: &str,
    parse: &dyn Parser,
    external_id: Option<&str>,
    on_date: Option<Date>,
    source: &str,
) -> CoreResult<Vec<Signal>> {
    let raw = store_raw_text(conn, text, external_id, source, false).await?;

    let parsed = match parse.parse(text).await {
        Ok(items) => items,
        Err(err) => {
            tracing::warn!(error = %err, "signal parser failed; message kept raw");
            alerts_service::raise_alert(
                conn,
                DOMAIN,
                "warn",
                &t("alert.signal_parser_failed", &[]),
                PARSER_FAILED_ALERT_KEY,
                "",
                false,
            )
            .await?;
            return Ok(Vec::new());
        }
    };

    // The model answered — whatever it returned, the parser itself is back up.
    alerts_service::resolve_by_key(conn, PARSER_FAILED_ALERT_KEY, "").await?;

    let raw_id = raw
        .int("id")
        .ok_or_else(|| CoreError::Db("raw_payloads row missing id".to_string()))?;
    let rows = create_signals(conn, &parsed, on_date, source, Some(raw_id), None).await?;
    raw_payload_service::mark_processed(conn, raw_id).await?;
    Ok(rows)
}

/// Ingest free text without holding a database connection across the LLM call.
pub async fn ingest_text_db(
    db: &Db,
    text: &str,
    parse: &dyn Parser,
    external_id: Option<&str>,
    on_date: Option<Date>,
    source: &str,
) -> CoreResult<Vec<Signal>> {
    let raw = store_raw_text_committed(db, text, external_id, source, false).await?;
    let raw_id = raw
        .int("id")
        .ok_or_else(|| CoreError::Db("raw_payloads row missing id".to_string()))?;

    let parse_result = parse.parse(text).await;

    let mut conn = db.acquire().await?;
    conn.begin().await?;
    let outcome = async {
        let parsed = match parse_result {
            Ok(items) => items,
            Err(err) => {
                tracing::warn!(error = %err, "signal parser failed; message kept raw");
                alerts_service::raise_alert(
                    &mut conn,
                    DOMAIN,
                    "warn",
                    &t("alert.signal_parser_failed", &[]),
                    PARSER_FAILED_ALERT_KEY,
                    "",
                    false,
                )
                .await?;
                return Ok(Vec::new());
            }
        };
        alerts_service::resolve_by_key(&mut conn, PARSER_FAILED_ALERT_KEY, "").await?;
        let rows = create_signals(&mut conn, &parsed, on_date, source, Some(raw_id), None).await?;
        raw_payload_service::mark_processed(&mut conn, raw_id).await?;
        Ok::<Vec<Signal>, CoreError>(rows)
    }
    .await;
    match outcome {
        Ok(rows) => {
            conn.commit().await?;
            Ok(rows)
        }
        Err(err) => {
            let _ = conn.rollback().await;
            Err(err)
        }
    }
}

/// How far back a second attempt is worth making, and how many messages one
/// sweep may cost. A phrase still unparseable after a few days is material for
/// the key registry, not something to keep paying a model for.
pub const REPARSE_WINDOW_DAYS: i64 = 7;
pub const REPARSE_BATCH: i64 = 20;

/// Second pass over stored messages that never became rows, using the default
/// window/batch bounds.
pub async fn reparse_unparsed(conn: &mut Conn, parse: &dyn Parser) -> CoreResult<Vec<Signal>> {
    reparse_unparsed_limited(conn, parse, REPARSE_BATCH, REPARSE_WINDOW_DAYS).await
}

/// Second pass with explicit bounds. A candidate is a stored message with no
/// signals of its own; a successful reparse resolves the parser alert, stamps
/// `processed_at` when rows were created, and dates rows by `fetched_at`.
pub async fn reparse_unparsed_limited(
    conn: &mut Conn,
    parse: &dyn Parser,
    limit: i64,
    since_days: i64,
) -> CoreResult<Vec<Signal>> {
    let raw_rows = raw_payload_service::select_pending_raw_payloads(
        conn,
        DOMAIN,
        "EXISTS (SELECT 1 FROM signals WHERE signals.raw_id = raw_payloads.id)",
        limit,
        since_days,
    )
    .await?;

    let mut made = Vec::new();
    for row in raw_rows {
        let raw_id = row
            .int("id")
            .ok_or_else(|| CoreError::Db("raw_payloads row missing id".to_string()))?;
        let raw_source = row.str("source").unwrap_or_default();
        let fetched_at = row
            .datetime("fetched_at")
            .ok_or_else(|| CoreError::Db("raw_payloads row missing fetched_at".to_string()))?;
        let payload = raw_payload_service::payload_value(&row);
        let text = payload
            .as_object()
            .and_then(|p| p.get("text"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() {
            continue; // a button tap, not something anyone said
        }
        let parsed = match parse.parse(&text).await {
            Ok(items) => items,
            Err(err) => {
                tracing::warn!(raw_id, error = %err, "re-parse failed for raw payload");
                continue;
            }
        };
        // Same as ingest_text: the model answered, so the outage alert clears
        // and the raw row is marked processed even when zero facts were found.
        alerts_service::resolve_by_key(conn, PARSER_FAILED_ALERT_KEY, "").await?;
        let rows = create_signals(
            conn,
            &parsed,
            Some(fetched_at.date()),
            &raw_source,
            Some(raw_id),
            None,
        )
        .await?;
        raw_payload_service::mark_processed(conn, raw_id).await?;
        made.extend(rows);
    }
    Ok(made)
}

/// Re-parse pending raw messages without holding a DB connection during LLM calls.
pub async fn reparse_unparsed_limited_db(
    db: &Db,
    parse: &dyn Parser,
    limit: i64,
    since_days: i64,
) -> CoreResult<Vec<Signal>> {
    let candidates = {
        let mut conn = db.acquire().await?;
        let raw_rows = raw_payload_service::select_pending_raw_payloads(
            &mut conn,
            DOMAIN,
            "EXISTS (SELECT 1 FROM signals WHERE signals.raw_id = raw_payloads.id)",
            limit,
            since_days,
        )
        .await?;
        let mut out = Vec::with_capacity(raw_rows.len());
        for row in raw_rows {
            let raw_id = row
                .int("id")
                .ok_or_else(|| CoreError::Db("raw_payloads row missing id".to_string()))?;
            let raw_source = row.str("source").unwrap_or_default();
            let fetched_at = row
                .datetime("fetched_at")
                .ok_or_else(|| CoreError::Db("raw_payloads row missing fetched_at".to_string()))?;
            let payload = raw_payload_service::payload_value(&row);
            let text = payload
                .as_object()
                .and_then(|p| p.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if text.is_empty() {
                continue;
            }
            out.push((raw_id, raw_source, fetched_at.date(), text));
        }
        out
    };

    let mut made = Vec::new();
    for (raw_id, raw_source, on_date, text) in candidates {
        let parsed = match parse.parse(&text).await {
            Ok(items) => items,
            Err(err) => {
                tracing::warn!(raw_id, error = %err, "re-parse failed for raw payload");
                continue;
            }
        };
        let mut conn = db.acquire().await?;
        conn.begin().await?;
        let result = async {
            alerts_service::resolve_by_key(&mut conn, PARSER_FAILED_ALERT_KEY, "").await?;
            let rows = create_signals(
                &mut conn,
                &parsed,
                Some(on_date),
                &raw_source,
                Some(raw_id),
                None,
            )
            .await?;
            raw_payload_service::mark_processed(&mut conn, raw_id).await?;
            Ok::<Vec<Signal>, CoreError>(rows)
        }
        .await;
        match result {
            Ok(rows) => {
                conn.commit().await?;
                made.extend(rows);
            }
            Err(err) => {
                let _ = conn.rollback().await;
                return Err(err);
            }
        }
    }
    Ok(made)
}

/// Pinpoint removal from the signals page. The raw message stays regardless.
pub async fn delete_signal(conn: &mut Conn, signal_id: i64) -> CoreResult<bool> {
    let affected = conn
        .execute("DELETE FROM signals WHERE id = ?", params![signal_id])
        .await?;
    Ok(affected > 0)
}

/// "Не то" — drop the whole batch out of charts, keep the rows and raw text.
pub async fn mark_misparse(conn: &mut Conn, batch_id: &str) -> CoreResult<i64> {
    let now = db_now();
    let affected = conn
        .execute(
            "UPDATE signals SET misparse = ?, updated_at = ? WHERE batch_id = ?",
            params![true, now, batch_id],
        )
        .await?;
    Ok(affected as i64)
}

// ── Read ──────────────────────────────────────────────────────────────────────

/// Newest first. `key` matches every stored spelling that folds to it.
pub async fn list_signals(
    conn: &mut Conn,
    key: Option<&str>,
    kind: Option<&str>,
    start: Option<Date>,
    end: Option<Date>,
    include_misparse: bool,
    limit: i64,
) -> CoreResult<Vec<Signal>> {
    let mut sql = String::from("SELECT * FROM signals WHERE domain = ?");
    let mut params_out: Vec<SqlVal> = vec![DOMAIN.into()];
    if !include_misparse {
        sql.push_str(" AND misparse = ?");
        params_out.push(false.into());
    }
    if let Some(key) = key {
        let keys = stored_keys_for(key);
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; keys.len()].join(", ");
        sql.push_str(&format!(" AND key IN ({placeholders})"));
        for stored in keys {
            params_out.push(stored.into());
        }
    }
    if let Some(kind) = kind {
        sql.push_str(" AND kind = ?");
        params_out.push(kind.into());
    }
    if let Some(start) = start {
        sql.push_str(" AND date >= ?");
        params_out.push(start.into());
    }
    if let Some(end) = end {
        sql.push_str(" AND date <= ?");
        params_out.push(end.into());
    }
    sql.push_str(" ORDER BY date DESC, id DESC LIMIT ?");
    params_out.push(limit.into());

    let rows = conn.query_all(&sql, params_out).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(signal_from_row(&row)?);
    }
    Ok(out)
}

/// One canonical key, as the revision screen needs to see it: count, stored
/// spellings that fold into it, and his own wording (newest first, capped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyStat {
    pub key: String,
    pub count: i64,
    pub variants: Vec<String>,
    pub examples: Vec<String>,
}

pub const EXAMPLES_PER_KEY: usize = 3;

/// Canonical keys, most-used first — aggregated in SQL with alias folding in
/// Rust. Counts default to including misparses: the point is seeing what the
/// parser actually emits, mistakes included.
pub async fn key_frequency(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
    include_misparse: bool,
) -> CoreResult<Vec<KeyStat>> {
    let mut filter_sql = String::from("WHERE domain = ?");
    let mut params_out: Vec<SqlVal> = vec![DOMAIN.into()];
    if !include_misparse {
        filter_sql.push_str(" AND misparse = ?");
        params_out.push(false.into());
    }
    if let Some(start) = start {
        filter_sql.push_str(" AND date >= ?");
        params_out.push(start.into());
    }
    if let Some(end) = end {
        filter_sql.push_str(" AND date <= ?");
        params_out.push(end.into());
    }

    let count_sql = format!("SELECT key, COUNT(*) AS cnt FROM signals {filter_sql} GROUP BY key");
    let count_rows = conn.query_all(&count_sql, params_out.clone()).await?;
    let mut counts: HashMap<String, i64> = HashMap::new();
    let mut variants: HashMap<String, BTreeSet<String>> = HashMap::new();

    for row in count_rows {
        let Some(stored_key) = row.str("key") else {
            continue;
        };
        let cnt = row.int("cnt").unwrap_or(0);
        let canonical = normalize_key(&stored_key);
        *counts.entry(canonical.clone()).or_insert(0) += cnt;
        if stored_key != canonical {
            variants
                .entry(canonical.clone())
                .or_default()
                .insert(stored_key);
        }
    }

    let mut examples: HashMap<String, Vec<String>> = HashMap::new();
    if !counts.is_empty() {
        let mut ex_params = params_out;
        ex_params.push((EXAMPLES_PER_KEY as i64).into());
        let ex_sql = format!(
            "SELECT key, note, id FROM ( \
                 SELECT key, note, id, \
                        ROW_NUMBER() OVER (PARTITION BY key, note ORDER BY id DESC) AS dup_rn \
                 FROM signals {filter_sql} AND note IS NOT NULL AND note != '' \
             ) dedup \
             WHERE dup_rn = 1"
        );
        // Bound per stored key after deduplicating identical notes (SQLite + Postgres).
        let bounded_sql = format!(
            "SELECT key, note FROM ( \
                 SELECT key, note, id, \
                        ROW_NUMBER() OVER (PARTITION BY key ORDER BY id DESC) AS rn \
                 FROM ({ex_sql}) t \
             ) ranked WHERE rn <= ? ORDER BY id DESC"
        );
        for row in conn.query_all(&bounded_sql, ex_params).await? {
            let Some(stored_key) = row.str("key") else {
                continue;
            };
            let Some(note) = row.opt_str("note").filter(|n| !n.is_empty()) else {
                continue;
            };
            let canonical = normalize_key(&stored_key);
            let seen = examples.entry(canonical).or_default();
            if !seen.contains(&note) && seen.len() < EXAMPLES_PER_KEY {
                seen.push(note);
            }
        }
    }

    let mut stats: Vec<KeyStat> = counts
        .into_iter()
        .map(|(key, count)| KeyStat {
            variants: variants
                .remove(&key)
                .map(|set| set.into_iter().collect())
                .unwrap_or_default(),
            examples: examples.remove(&key).unwrap_or_default(),
            key,
            count,
        })
        .collect();
    stats.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.key.cmp(&b.key)));
    Ok(stats)
}

// ── Day context ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct DayContext {
    pub id: i64,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub answers: Value,
    pub planned: Option<Value>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

fn day_context_from_row(row: &DbRow) -> CoreResult<DayContext> {
    let id = row
        .int("id")
        .ok_or_else(|| CoreError::Db("day_context row missing id".to_string()))?;
    let date = row
        .date("date")
        .ok_or_else(|| CoreError::Db("day_context row missing date".to_string()))?;
    Ok(DayContext {
        id,
        date,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row
            .str("source")
            .ok_or_else(|| CoreError::Db("day_context row missing source".to_string()))?,
        answers: row.json("answers").unwrap_or_else(|| json!({})),
        planned: row.opt_json("planned"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

/// Upsert the day's context — the latest answer wins, nothing is versioned.
/// Passing `None` for `planned` leaves an existing template guess in place.
pub async fn set_day_context(
    conn: &mut Conn,
    on_date: Date,
    answers: Value,
    planned: Option<Value>,
    source: &str,
) -> CoreResult<DayContext> {
    let now = db_now();
    if let Some(mut row) = get_day_context(conn, on_date).await? {
        if let Some(planned_value) = planned.clone() {
            conn.execute(
                "UPDATE day_context SET answers = ?, source = ?, planned = ?, updated_at = ? WHERE id = ?",
                params![
                    SqlVal::Json(answers.clone()),
                    source,
                    SqlVal::Json(planned_value.clone()),
                    now,
                    row.id
                ],
            )
            .await?;
            row.planned = Some(planned_value);
        } else {
            conn.execute(
                "UPDATE day_context SET answers = ?, source = ?, updated_at = ? WHERE id = ?",
                params![SqlVal::Json(answers.clone()), source, now, row.id],
            )
            .await?;
        }
        row.answers = answers;
        row.source = source.to_string();
        row.updated_at = Some(now);
        return Ok(row);
    }

    let id = conn
        .insert(
            "INSERT INTO day_context (answers, planned, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params![
                SqlVal::Json(answers.clone()),
                SqlVal::json_opt(planned.clone()),
                on_date,
                DOMAIN,
                source,
                now,
                now
            ],
        )
        .await?;
    Ok(DayContext {
        id,
        date: on_date,
        domain: DOMAIN.to_string(),
        source: source.to_string(),
        answers,
        planned,
        created_at: Some(now),
        updated_at: Some(now),
    })
}

pub async fn get_day_context(conn: &mut Conn, on_date: Date) -> CoreResult<Option<DayContext>> {
    let row = conn
        .query_one(
            "SELECT * FROM day_context WHERE date = ? LIMIT 1",
            params![on_date],
        )
        .await?;
    match row {
        Some(row) => Ok(Some(day_context_from_row(&row)?)),
        None => Ok(None),
    }
}

// ── Full view collection for API / UI ─────────────────────────────────────────

/// Collect everything needed by the Signals screen in one round-trip.
pub async fn collect(conn: &mut Conn, limit: i64) -> CoreResult<Value> {
    let signals = list_signals(conn, None, None, None, None, true, limit).await?;
    let freq = key_frequency(conn, None, None, true).await?;

    let mut sig_items = Vec::with_capacity(signals.len());
    for s in &signals {
        sig_items.push(json!({
            "id": s.id,
            "date": format_date(s.date),
            "time": s.at_time.map(format_time_iso),
            "kind": s.kind,
            "key": normalize_key(&s.key),
            "raw_key": s.key,
            "value": s.value_num,
            "unit": s.unit,
            "note": s.note,
            "misparse": s.misparse,
            "batch_id": s.batch_id,
        }));
    }

    let freq_items: Vec<Value> = freq
        .iter()
        .map(|f| {
            json!({
                "key": f.key,
                "count": f.count,
                "n": f.count,
                "variants": f.variants,
                "alias": f.variants,
                "examples": f.examples,
                "ex": f.examples,
            })
        })
        .collect();

    let misparse_count = signals.iter().filter(|s| s.misparse).count();
    let total_count = signals.len();
    let keys_count = freq_items.len();

    Ok(json!({
        "signals": sig_items,
        "frequency": freq_items,
        "kinds": SIGNAL_KINDS,
        "misparse_count": misparse_count,
        "total_count": total_count,
        "keys_count": keys_count,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_time_iso_preserve_python_semantics() {
        let t1 = parse_time_iso("22:00").expect("HH:MM");
        assert_eq!(format_time_iso(t1), "22:00:00");
        let t2 = parse_time_iso("08:05:09").expect("HH:MM:SS");
        assert_eq!(format_time_iso(t2), "08:05:09");
        let t3 = parse_time_iso("08:05:09.123456").expect("HH:MM:SS.ffffff");
        assert_eq!(format_time_iso(t3), "08:05:09.123456");
        let t4 = parse_time_iso("2230").expect("HHMM");
        assert_eq!(format_time_iso(t4), "22:30:00");
        assert!(parse_time_iso("not-a-time").is_none());
    }
}
