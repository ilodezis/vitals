//! Data portability — full backup/restore + a curated LLM-ready export.
//!
//! Ported from `vitals/services/data_portability_service.py`.
//!
//! * **Full backup** (`export_full` / `import_full`) — a faithful,
//!   machine-round-trippable snapshot of every table (including `raw_payloads`
//!   and internal `id`s). Import runs **replace**: wipe every table and reload
//!   the file preserving primary keys so foreign keys stay valid. The caller
//!   owns the transaction.
//! * **LLM export** (`export_llm`) — a flat, human-readable digest grouped by
//!   domain. No raw dumps, no ids, no service tables, no secrets, no superseded
//!   rows.
//!
//! `shared_reports`, `environment_samples` and `passkeys` are excluded in both
//! directions; `app_settings` rows whose key looks like a credential are never
//! exported, never deleted, and never accepted from a file.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io::Write;
use std::sync::LazyLock;

use base64::Engine as _;
use jiff::civil::Date;
use serde_json::{json, Map, Value};
use vitals_care::supplements_service;
use vitals_core::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use vitals_core::runtime_settings;
use vitals_core::timeutils::{now_local, parse_date, parse_datetime, parse_time};
use vitals_core::{params, CoreError, CoreResult};
use vitals_environment::context as environment_context;
use vitals_labs::labs_service;
use vitals_labs::models::lab_result_from_row;
use vitals_signals::signals_service::normalize_key;

use crate::util;

const SQLITE_SCHEMA: &str = include_str!("../../vitals-core/migrations/schema_sqlite.sql");

/// Bump when the on-disk shape changes in a backward-incompatible way.
pub const BACKUP_VERSION: &str = "1.0";
pub const KIND_FULL: &str = "full_backup";
pub const KIND_LLM: &str = "llm_export";

/// An `app_settings` key is treated as a secret when it contains any of these
/// substrings — forward-looking guard for token rows.
pub const SECRET_KEY_MARKERS: &[&str] = &[
    "token",
    "secret",
    "password",
    "api_key",
    "apikey",
    "credential",
    "private_key",
    "session",
    "cookie",
    "webhook",
    "auth",
];

/// Tables the generic walk must not touch, in either direction.
pub const EXCLUDED_TABLES: &[&str] = &["shared_reports", "environment_samples", "passkeys"];

pub const LABELED_TABLES: &[&str] = &[
    "weight_logs",
    "body_measurements",
    "progress_photos",
    "hevy_workouts",
    "garmin_daily",
    "garmin_activities",
    "lab_results",
    "medical_records",
    "glp1_injections",
    "glp1_side_effects",
    "meal_logs",
    "supplements",
    "supplement_periods",
    "genetic_variants",
    "skincare_logs",
    "weekly_digests",
    "annotations",
    "hrt_doses",
    "hrt_cycles",
    "hrt_side_effects",
    "signals",
    "day_context",
    "body_scans",
    "milestones",
    "noise_markers",
];

/// The bedroom-air blocks are built on demand (see `export_llm`).
pub const ENVIRONMENT_BLOCKS: &[&str] = &["environment_nights", "environment_hours"];

/// Raised on a malformed/invalid backup file. The router turns it into a clean
/// HTTP 400.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortabilityError(pub String);

impl fmt::Display for PortabilityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PortabilityError {}

impl From<PortabilityError> for CoreError {
    fn from(err: PortabilityError) -> Self {
        CoreError::Validation(err.0)
    }
}

/// Per-table row counts of what was loaded, for the success message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportStats {
    pub counts: BTreeMap<String, i64>,
    pub skipped_tables: Vec<String>,
}

impl ImportStats {
    pub fn total(&self) -> i64 {
        self.counts.values().sum()
    }

    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let mut leftover: i64 = 0;
        for (table, count) in &self.counts {
            if *count <= 0 {
                continue;
            }
            if LABELED_TABLES.contains(&table.as_str()) {
                parts.push(format!(
                    "{} {}",
                    count,
                    vitals_core::i18n::t(&format!("import.label.{table}"), &[])
                ));
            } else {
                leftover += count;
            }
        }
        if leftover > 0 {
            parts.push(vitals_core::i18n::t(
                "import.summary_extra",
                &[("n", leftover.to_string())],
            ));
        }
        if parts.is_empty() {
            return vitals_core::i18n::t("import.summary_empty", &[]);
        }
        format!(
            "{}{}.",
            vitals_core::i18n::t("import.summary_prefix", &[]),
            parts.join(", ")
        )
    }
}

// ── Value (de)serialization ──────────────────────────────────────────────────

/// True when an `app_settings` key looks like a credential. Security invariant
/// mirrored on export and import.
pub fn is_secret_setting_key(key: &str) -> bool {
    let low = key.to_lowercase();
    SECRET_KEY_MARKERS.iter().any(|m| low.contains(m))
}

// ── Schema metadata ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColKind {
    Text,
    Int,
    Float,
    Bool,
    Date,
    DateTime,
    Time,
    Json,
    Bytes,
}

#[derive(Debug, Clone)]
pub struct ColumnInfo {
    pub name: String,
    pub kind: ColKind,
}

#[derive(Debug, Clone)]
pub struct TableInfo {
    pub name: String,
    pub columns: Vec<ColumnInfo>,
    pub parents: Vec<String>,
}

impl TableInfo {
    pub fn column(&self, name: &str) -> Option<&ColumnInfo> {
        self.columns.iter().find(|c| c.name == name)
    }
    pub fn has_id(&self) -> bool {
        self.columns.iter().any(|c| c.name == "id")
    }
}

fn json_columns(table: &str, column: &str) -> bool {
    matches!(
        (table, column),
        ("app_settings", "value")
            | ("conflict_rules", "condition_a")
            | ("conflict_rules", "condition_b")
            | ("conflict_rules", "params")
            | ("day_context", "answers")
            | ("day_context", "planned")
            | ("environment_samples", "extra")
            | ("hrt_compounds", "aliases")
            | ("notifications", "payload")
            | ("passkeys", "transports")
            | ("raw_payloads", "payload")
            | ("shared_reports", "domains")
            | ("shared_reports", "snapshot")
            | ("skincare_products", "schedule_days")
            | ("weekly_digests", "context_json")
            | ("garmin_activities", "hr_zone_seconds")
            | ("garmin_activities", "splits")
            | ("garmin_daily", "sleep_stages")
            | ("garmin_daily", "breathing_events")
            | ("hrt_cycle_items", "schedule")
            | ("hrt_cycle_template_items", "schedule")
    )
}

fn kind_for_type(decl: &str) -> ColKind {
    let upper = decl.to_uppercase();
    if upper.starts_with("DATETIME") || upper.starts_with("TIMESTAMP") {
        ColKind::DateTime
    } else if upper.starts_with("DATE") {
        ColKind::Date
    } else if upper.starts_with("TIME") {
        ColKind::Time
    } else if upper.starts_with("BOOL") {
        ColKind::Bool
    } else if upper.starts_with("INT")
        || upper.starts_with("BIGINT")
        || upper.starts_with("SMALLINT")
        || upper.starts_with("SERIAL")
    {
        ColKind::Int
    } else if upper.starts_with("FLOAT")
        || upper.starts_with("REAL")
        || upper.starts_with("DOUBLE")
        || upper.starts_with("NUMERIC")
        || upper.starts_with("DECIMAL")
    {
        ColKind::Float
    } else if upper.starts_with("BLOB") || upper.starts_with("BYTEA") {
        ColKind::Bytes
    } else {
        ColKind::Text
    }
}

fn split_top_level(body: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    for ch in body.chars() {
        match ch {
            '\'' if !in_double => {
                in_single = !in_single;
                cur.push(ch);
            }
            '"' if !in_single => {
                in_double = !in_double;
                cur.push(ch);
            }
            '(' if !in_single && !in_double => {
                depth += 1;
                cur.push(ch);
            }
            ')' if !in_single && !in_double => {
                depth -= 1;
                cur.push(ch);
            }
            ',' if depth == 0 && !in_single && !in_double => {
                let trimmed = cur.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_string());
    }
    parts
}

fn unquote_ident(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with('"') && t.ends_with('"') && t.len() >= 2 {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn parse_schema_tables() -> Vec<TableInfo> {
    let mut tables: Vec<TableInfo> = Vec::new();
    // The frozen baseline, then the tables added since that belong in a backup.
    let statements = vitals_core::migrate::split_sql(SQLITE_SCHEMA)
        .into_iter()
        .chain(vitals_core::migrate::split_sql(
            vitals_core::migrate::PLAN_STEPS_SQLITE,
        ))
        .chain(vitals_core::migrate::split_sql(
            vitals_core::migrate::MEDICAL_RECORDS_SQLITE,
        ));
    for stmt in statements {
        let trimmed = stmt.trim();
        if !trimmed.to_uppercase().starts_with("CREATE TABLE ") {
            continue;
        }
        let rest = trimmed["CREATE TABLE ".len()..].trim_start();
        let Some(open) = rest.find('(') else {
            continue;
        };
        let name = unquote_ident(&rest[..open]);
        let Some(close) = rest.rfind(')') else {
            continue;
        };
        let body = &rest[open + 1..close];
        let mut columns = Vec::new();
        let mut parents: Vec<String> = Vec::new();
        for seg in split_top_level(body) {
            let seg_trim = seg.trim();
            let upper = seg_trim.to_uppercase();
            if upper.starts_with("PRIMARY KEY")
                || upper.starts_with("CONSTRAINT")
                || upper.starts_with("UNIQUE")
                || upper.starts_with("CHECK")
            {
                continue;
            }
            if upper.starts_with("FOREIGN KEY") {
                if let Some(idx) = upper.find("REFERENCES") {
                    let after = seg_trim[idx + "REFERENCES".len()..].trim();
                    let parent = after
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim_matches('"')
                        .to_string();
                    if !parent.is_empty() && !parents.contains(&parent) {
                        parents.push(parent);
                    }
                }
                continue;
            }
            // Column definition: name, then declared type.
            let name: String;
            let after_name: &str;
            if let Some(stripped) = seg_trim.strip_prefix('"') {
                if let Some(endq) = stripped.find('"') {
                    name = stripped[..endq].to_string();
                    after_name = &stripped[endq + 1..];
                } else {
                    continue;
                }
            } else {
                let mut it = seg_trim.splitn(2, char::is_whitespace);
                name = it.next().unwrap_or("").to_string();
                after_name = it.next().unwrap_or("");
            }
            let decl = after_name
                .trim_start()
                .split(|c: char| c.is_whitespace() || c == '(')
                .next()
                .unwrap_or("");
            let kind = kind_for_type(decl);
            columns.push(ColumnInfo { name, kind });
        }
        // Fix JSON column kinds now that the table name is known.
        for col in &mut columns {
            if json_columns(&name, &col.name) {
                col.kind = ColKind::Json;
            }
        }
        tables.push(TableInfo {
            name,
            columns,
            parents,
        });
    }
    tables
}

struct SchemaCache {
    tables: Vec<TableInfo>,
    ordered: Vec<TableInfo>,
    names: HashSet<String>,
}

static SCHEMA_CACHE: LazyLock<SchemaCache> = LazyLock::new(|| {
    let tables = parse_schema_tables();
    let ordered = compute_ordered_tables(&tables);
    let names = tables.iter().map(|t| t.name.clone()).collect();
    SchemaCache {
        tables,
        ordered,
        names,
    }
});

fn compute_ordered_tables(tables: &[TableInfo]) -> Vec<TableInfo> {
    let by_name: HashMap<String, &TableInfo> = tables.iter().map(|t| (t.name.clone(), t)).collect();
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    let mut indegree: HashMap<String, usize> = HashMap::new();
    for t in tables {
        indegree.insert(t.name.clone(), 0);
    }
    for t in tables {
        for p in &t.parents {
            if by_name.contains_key(p) {
                children.entry(p.clone()).or_default().push(t.name.clone());
                *indegree.entry(t.name.clone()).or_insert(0) += 1;
            }
        }
    }
    let mut ready: Vec<String> = indegree
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(n, _)| n.clone())
        .collect();
    ready.sort();
    let mut ordered: Vec<String> = Vec::new();
    while let Some(name) = ready.first().cloned() {
        ready.remove(0);
        ordered.push(name.clone());
        if let Some(kids) = children.get(&name) {
            let mut kids_sorted = kids.clone();
            kids_sorted.sort();
            for kid in kids_sorted {
                if let Some(d) = indegree.get_mut(&kid) {
                    *d = d.saturating_sub(1);
                    if *d == 0 {
                        ready.push(kid);
                        ready.sort();
                    }
                }
            }
        }
    }
    if ordered.len() < tables.len() {
        for t in tables {
            if !ordered.contains(&t.name) {
                ordered.push(t.name.clone());
            }
        }
    }
    ordered
        .iter()
        .filter_map(|n| by_name.get(n).map(|t| (*t).clone()))
        .collect()
}

fn ordered_tables() -> &'static [TableInfo] {
    &SCHEMA_CACHE.ordered
}

fn schema_tables() -> &'static [TableInfo] {
    &SCHEMA_CACHE.tables
}

fn known_table_names() -> &'static HashSet<String> {
    &SCHEMA_CACHE.names
}

// ── Full backup: export ──────────────────────────────────────────────────────

fn serialize_temporal(value: Option<&Value>, kind: ColKind) -> Value {
    let Some(v) = value else {
        return Value::Null;
    };
    if v.is_null() {
        return Value::Null;
    }
    let Some(s) = v.as_str() else {
        return v.clone();
    };
    match kind {
        ColKind::DateTime => {
            if let Some(dt) = parse_datetime(s) {
                Value::String(util::datetime_iso(dt))
            } else {
                Value::String(s.to_string())
            }
        }
        ColKind::Date => {
            if let Some(d) = parse_date(s) {
                Value::String(util::date_str(d))
            } else {
                Value::String(s.to_string())
            }
        }
        ColKind::Time => {
            if let Some(t) = parse_time(s) {
                Value::String(util::time_iso(t))
            } else {
                Value::String(s.to_string())
            }
        }
        _ => Value::String(s.to_string()),
    }
}

fn serialize_row(row: &DbRow, table: &TableInfo) -> Value {
    let mut out = Map::new();
    for col in &table.columns {
        let raw = row.get(&col.name);
        let value = match col.kind {
            ColKind::Json => row.opt_json(&col.name).unwrap_or(Value::Null),
            ColKind::DateTime | ColKind::Date | ColKind::Time => serialize_temporal(raw, col.kind),
            ColKind::Bytes => match raw {
                Some(Value::String(s)) => {
                    Value::String(base64::engine::general_purpose::STANDARD.encode(s.as_bytes()))
                }
                Some(Value::Array(items)) => {
                    let bytes: Option<Vec<u8>> = items
                        .iter()
                        .map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                        .collect();
                    match bytes {
                        Some(b) => {
                            Value::String(base64::engine::general_purpose::STANDARD.encode(b))
                        }
                        None => Value::Null,
                    }
                }
                _ => Value::Null,
            },
            _ => raw.cloned().unwrap_or(Value::Null),
        };
        out.insert(col.name.clone(), value);
    }
    Value::Object(out)
}

/// Rows read per query while a backup is written, so memory does not grow with
/// the length of the history.
const EXPORT_CHUNK_ROWS: i64 = 500;
/// Raw source payloads run to megabytes each.
const RAW_PAYLOAD_CHUNK_ROWS: i64 = 20;

fn write_error(e: impl fmt::Display) -> CoreError {
    CoreError::Internal(format!("write backup: {e}"))
}

/// Write every table to `out` as `{table_name: [rows]}` behind a `metadata`
/// head. Tables are walked in FK order; `app_settings` secret-ish rows are
/// dropped. All reads see one state of the database.
pub async fn write_full<W: Write>(conn: &mut Conn, out: &mut W) -> CoreResult<()> {
    let own_snapshot = !conn.is_in_transaction();
    if own_snapshot {
        conn.begin_snapshot().await?;
    }
    let written = write_tables(conn, out).await;
    if own_snapshot {
        conn.rollback().await?;
    }
    written
}

async fn write_tables<W: Write>(conn: &mut Conn, out: &mut W) -> CoreResult<()> {
    let timezone = runtime_settings::env("VITALS_TIMEZONE")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "UTC".to_string());
    let metadata = json!({
        "version": BACKUP_VERSION,
        "kind": KIND_FULL,
        "exported_at": util::datetime_iso_seconds(now_local()),
        "timezone": timezone,
        "excluded_tables": EXCLUDED_TABLES,
    });
    out.write_all(b"{\"metadata\":").map_err(write_error)?;
    serde_json::to_writer(&mut *out, &metadata).map_err(write_error)?;

    for table in ordered_tables() {
        if EXCLUDED_TABLES.contains(&table.name.as_str()) {
            continue;
        }
        write!(out, ",\n\"{}\":[", table.name).map_err(write_error)?;
        write_rows(conn, table, out).await?;
        out.write_all(b"]").map_err(write_error)?;
    }
    out.write_all(b"}\n").map_err(write_error)
}

/// The rows of one table, comma separated: in `id` order a chunk at a time, or
/// all at once for the few small tables without a numeric `id`.
async fn write_rows<W: Write>(conn: &mut Conn, table: &TableInfo, out: &mut W) -> CoreResult<()> {
    let by_id = table.column("id").is_some_and(|c| c.kind == ColKind::Int);
    let chunk = if table.name == "raw_payloads" {
        RAW_PAYLOAD_CHUNK_ROWS
    } else {
        EXPORT_CHUNK_ROWS
    };
    let mut after = i64::MIN;
    let mut separator = "\n";
    loop {
        let rows = if by_id {
            conn.query_all(
                &format!(
                    "SELECT * FROM \"{}\" WHERE id > ? ORDER BY id LIMIT ?",
                    table.name
                ),
                params![after, chunk],
            )
            .await?
        } else {
            conn.query_all(&format!("SELECT * FROM \"{}\"", table.name), vec![])
                .await?
        };
        for row in &rows {
            if table.name == "app_settings"
                && is_secret_setting_key(&row.str("key").unwrap_or_default())
            {
                continue;
            }
            out.write_all(separator.as_bytes()).map_err(write_error)?;
            serde_json::to_writer(&mut *out, &serialize_row(row, table)).map_err(write_error)?;
            separator = ",\n";
        }
        if !by_id || (rows.len() as i64) < chunk {
            return Ok(());
        }
        after = rows
            .last()
            .and_then(|row| row.int("id"))
            .ok_or_else(|| write_error(format!("row without id in {}", table.name)))?;
    }
}

/// [`write_full`] collected into memory: for tests and small databases.
pub async fn export_full(conn: &mut Conn) -> CoreResult<Value> {
    let mut out = Vec::new();
    write_full(conn, &mut out).await?;
    serde_json::from_slice(&out).map_err(write_error)
}

// ── Full backup: import (replace) ────────────────────────────────────────────

/// Structural validation. Raises a `PortabilityError` with a clear message on
/// anything malformed — no silent acceptance of junk.
pub fn validate_payload(payload: &Value) -> Result<(), PortabilityError> {
    let Some(obj) = payload.as_object() else {
        return Err(PortabilityError(vitals_core::i18n::t(
            "import.error.not_json_obj",
            &[],
        )));
    };
    let Some(meta) = obj.get("metadata") else {
        return Err(PortabilityError(vitals_core::i18n::t(
            "import.error.no_metadata",
            &[],
        )));
    };
    let Some(meta_obj) = meta.as_object() else {
        return Err(PortabilityError(vitals_core::i18n::t(
            "import.error.bad_metadata",
            &[("msg", "Input should be a valid dictionary".to_string())],
        )));
    };
    if !meta_obj.get("version").is_some_and(Value::is_string) {
        return Err(PortabilityError(vitals_core::i18n::t(
            "import.error.bad_metadata",
            &[("msg", "Field required: version".to_string())],
        )));
    }
    for key in ["kind", "exported_at", "timezone"] {
        if let Some(v) = meta_obj.get(key) {
            if !v.is_null() && !v.is_string() {
                return Err(PortabilityError(vitals_core::i18n::t(
                    "import.error.bad_metadata",
                    &[("msg", format!("Field {key} must be a string"))],
                )));
            }
        }
    }

    let known = known_table_names();
    for (key, value) in obj {
        if key == "metadata" {
            continue;
        }
        if !known.contains(key) {
            return Err(PortabilityError(vitals_core::i18n::t(
                "import.error.unknown_table",
                &[("key", key.clone())],
            )));
        }
        let Some(items) = value.as_array() else {
            return Err(PortabilityError(vitals_core::i18n::t(
                "import.error.not_list",
                &[("key", key.clone())],
            )));
        };
        for (i, item) in items.iter().enumerate() {
            if !item.is_object() {
                return Err(PortabilityError(vitals_core::i18n::t(
                    "import.error.not_object",
                    &[("i", i.to_string()), ("key", key.clone())],
                )));
            }
        }
    }
    Ok(())
}

/// The `app_settings` rows a backup never carries, read back verbatim so the
/// restore can put them down again after the wipe.
async fn secret_settings(conn: &mut Conn) -> CoreResult<Vec<Value>> {
    let table = schema_tables().iter().find(|t| t.name == "app_settings");
    let Some(table) = table else {
        return Ok(Vec::new());
    };
    let rows = conn
        .query_all("SELECT * FROM \"app_settings\"", vec![])
        .await?;
    let mut out = Vec::new();
    for row in &rows {
        let key = row.str("key").unwrap_or_default();
        if is_secret_setting_key(&key) {
            out.push(serialize_row(row, table));
        }
    }
    Ok(out)
}

fn sql_error(exc: impl fmt::Display) -> PortabilityError {
    PortabilityError(vitals_core::i18n::t(
        "import.error.generic",
        &[("exc", exc.to_string())],
    ))
}

fn invalid_value(table: &str, col: &ColumnInfo, value: &Value, expected: &str) -> PortabilityError {
    PortabilityError(vitals_core::i18n::t(
        "import.error.generic",
        &[(
            "exc",
            format!(
                "column \"{}.{}\" expects {expected}, got {}",
                table,
                col.name,
                compact_error_value(value)
            ),
        )],
    ))
}

fn compact_error_value(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() > 80 {
        format!("{}…", text.chars().take(80).collect::<String>())
    } else {
        text
    }
}

fn bind_value(
    postgres: bool,
    table: &str,
    col: &ColumnInfo,
    value: &Value,
) -> Result<(SqlVal, Option<&'static str>), PortabilityError> {
    // Both Text and NullText bind as TEXT. PostgreSQL needs the cast even
    // when the exported meal or signal has no time of day.
    let time_cast = (postgres && col.kind == ColKind::Time).then_some("CAST(? AS TIME)");
    if value.is_null() {
        let v = match col.kind {
            ColKind::Text => SqlVal::NullText,
            ColKind::Int => SqlVal::NullInt,
            ColKind::Float => SqlVal::NullFloat,
            ColKind::Bool => SqlVal::NullBool,
            ColKind::Date => SqlVal::NullDate,
            ColKind::DateTime => SqlVal::NullDateTime,
            ColKind::Time => SqlVal::NullText,
            ColKind::Json => SqlVal::NullJson,
            ColKind::Bytes => SqlVal::NullBytes,
        };
        return Ok((v, time_cast));
    }
    let bound = match col.kind {
        ColKind::DateTime => {
            let dt = value
                .as_str()
                .and_then(parse_datetime)
                .ok_or_else(|| invalid_value(table, col, value, "a valid datetime string"))?;
            (SqlVal::DateTime(dt), None)
        }
        ColKind::Date => {
            let d = value
                .as_str()
                .and_then(parse_date)
                .ok_or_else(|| invalid_value(table, col, value, "a valid date string"))?;
            (SqlVal::Date(d), None)
        }
        ColKind::Time => {
            let t = value
                .as_str()
                .and_then(parse_time)
                .ok_or_else(|| invalid_value(table, col, value, "a valid time string"))?;
            (SqlVal::Text(util::time_iso(t)), time_cast)
        }
        ColKind::Bool => {
            let b = match value {
                Value::Bool(b) => *b,
                Value::Number(n) => match n.as_i64() {
                    Some(0) => false,
                    Some(1) => true,
                    _ => return Err(invalid_value(table, col, value, "a boolean")),
                },
                Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "true" | "t" | "1" => true,
                    "false" | "f" | "0" => false,
                    _ => return Err(invalid_value(table, col, value, "a boolean")),
                },
                _ => return Err(invalid_value(table, col, value, "a boolean")),
            };
            (SqlVal::Bool(b), None)
        }
        ColKind::Int => {
            let i = util::json_i64(Some(value))
                .ok_or_else(|| invalid_value(table, col, value, "an integer"))?;
            (SqlVal::Int(i), None)
        }
        ColKind::Float => {
            let f = util::as_f64(Some(value))
                .filter(|f| f.is_finite())
                .ok_or_else(|| invalid_value(table, col, value, "a number"))?;
            (SqlVal::Float(f), None)
        }
        ColKind::Json => (SqlVal::Json(value.clone()), None),
        ColKind::Bytes => match value.as_str() {
            Some(s) => {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(s)
                    .map_err(|_| invalid_value(table, col, value, "a valid base64 string"))?;
                (SqlVal::Bytes(decoded), None)
            }
            None => return Err(invalid_value(table, col, value, "a base64 string")),
        },
        ColKind::Text => {
            let s = match value {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            (SqlVal::Text(s), None)
        }
    };
    Ok(bound)
}

const INSERT_BATCH_SIZE: usize = 200;

async fn insert_batch(
    conn: &mut Conn,
    table: &TableInfo,
    rows: &[Map<String, Value>],
) -> Result<(), PortabilityError> {
    if rows.is_empty() {
        return Ok(());
    }
    // Group rows by their exact present-column signature so multi-row INSERT
    // statements stay aligned across partially populated records.
    let mut groups: BTreeMap<Vec<usize>, Vec<&Map<String, Value>>> = BTreeMap::new();
    for row in rows {
        let sig: Vec<usize> = table
            .columns
            .iter()
            .enumerate()
            .filter_map(|(i, col)| row.contains_key(&col.name).then_some(i))
            .collect();
        if !sig.is_empty() {
            groups.entry(sig).or_default().push(row);
        }
    }
    let postgres = conn.is_postgres();
    for (sig, group_rows) in groups {
        let col_sql: Vec<String> = sig
            .iter()
            .map(|&i| format!("\"{}\"", table.columns[i].name))
            .collect();
        let col_list = col_sql.join(", ");
        // Keep bind count well below SQLite's default parameter limit.
        let max_rows = (900usize / sig.len().max(1)).clamp(1, INSERT_BATCH_SIZE);
        for chunk in group_rows.chunks(max_rows) {
            let mut tuples: Vec<String> = Vec::with_capacity(chunk.len());
            let mut binds: Vec<SqlVal> = Vec::with_capacity(chunk.len() * sig.len());
            for row in chunk {
                let mut placeholders: Vec<&'static str> = Vec::with_capacity(sig.len());
                for &col_idx in &sig {
                    let col = &table.columns[col_idx];
                    let value = row.get(&col.name).unwrap_or(&Value::Null);
                    let (bound, cast) = bind_value(postgres, &table.name, col, value)?;
                    placeholders.push(cast.unwrap_or("?"));
                    binds.push(bound);
                }
                tuples.push(format!("({})", placeholders.join(", ")));
            }
            let sql = format!(
                "INSERT INTO \"{}\" ({col_list}) VALUES {}",
                table.name,
                tuples.join(", ")
            );
            conn.execute(&sql, binds).await.map_err(sql_error)?;
        }
    }
    Ok(())
}

async fn reset_sequences(conn: &mut Conn) -> Result<(), PortabilityError> {
    if !conn.is_postgres() {
        return Ok(());
    }
    for table in schema_tables() {
        if !table.has_id() {
            continue;
        }
        let seq_row = conn
            .query_one(
                "SELECT pg_get_serial_sequence(?, 'id') AS seq",
                params![table.name.clone()],
            )
            .await
            .map_err(sql_error)?;
        let seq = seq_row.and_then(|r| r.opt_str("seq"));
        let Some(seq) = seq.filter(|s| !s.is_empty()) else {
            continue;
        };
        let max_row = conn
            .query_one(
                &format!("SELECT MAX(id) AS m FROM \"{}\"", table.name),
                vec![],
            )
            .await
            .map_err(sql_error)?;
        match max_row.and_then(|r| r.int("m")) {
            Some(max_id) => {
                conn.execute(
                    "SELECT setval(CAST(? AS regclass), ?, true)",
                    params![seq, max_id],
                )
                .await
                .map_err(sql_error)?;
            }
            None => {
                conn.execute("SELECT setval(CAST(? AS regclass), 1, false)", params![seq])
                    .await
                    .map_err(sql_error)?;
            }
        }
    }
    Ok(())
}

/// Replace the whole DB with the file's contents, inside a savepoint so a
/// mid-restore failure never leaves wiped tables behind even if the caller
/// forgets to roll back.
pub async fn import_full(
    conn: &mut Conn,
    payload: &Value,
) -> Result<ImportStats, PortabilityError> {
    validate_payload(payload)?;
    let payload_obj = payload.as_object().cloned().unwrap_or_default();

    conn.execute("SAVEPOINT vitals_import_full", vec![])
        .await
        .map_err(sql_error)?;

    let res = import_full_inner(conn, &payload_obj).await;
    match res {
        Ok(stats) => {
            conn.execute("RELEASE SAVEPOINT vitals_import_full", vec![])
                .await
                .map_err(sql_error)?;
            Ok(stats)
        }
        Err(err) => {
            let _ = conn
                .execute("ROLLBACK TO SAVEPOINT vitals_import_full", vec![])
                .await;
            let _ = conn
                .execute("RELEASE SAVEPOINT vitals_import_full", vec![])
                .await;
            Err(err)
        }
    }
}

async fn import_full_inner(
    conn: &mut Conn,
    payload_obj: &Map<String, Value>,
) -> Result<ImportStats, PortabilityError> {
    let preserved = secret_settings(conn).await.map_err(sql_error)?;

    let ordered = ordered_tables();
    let mut skipped_tables: Vec<String> = Vec::new();
    for table in EXCLUDED_TABLES {
        if payload_obj.contains_key(*table) {
            skipped_tables.push((*table).to_string());
        }
    }

    // Wipe in reverse FK order so child rows go before the parents they reference.
    for table in ordered.iter().rev() {
        if EXCLUDED_TABLES.contains(&table.name.as_str()) {
            continue;
        }
        conn.execute(&format!("DELETE FROM \"{}\"", table.name), vec![])
            .await
            .map_err(sql_error)?;
    }

    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    // Reload in FK order, preserving ids and all columns.
    for table in ordered {
        if EXCLUDED_TABLES.contains(&table.name.as_str()) {
            continue;
        }
        let rows: Vec<Map<String, Value>> = payload_obj
            .get(&table.name)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_object)
                    .filter(|row| {
                        if table.name == "app_settings" {
                            let key = row.get("key").and_then(Value::as_str).unwrap_or("");
                            !is_secret_setting_key(key)
                        } else {
                            true
                        }
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if rows.is_empty() {
            continue;
        }
        insert_batch(conn, table, &rows).await?;
        counts.insert(table.name.clone(), rows.len() as i64);
    }

    if !preserved.is_empty() {
        if let Some(table) = ordered.iter().find(|t| t.name == "app_settings") {
            let preserved_maps: Vec<Map<String, Value>> = preserved
                .iter()
                .filter_map(Value::as_object)
                .cloned()
                .collect();
            insert_batch(conn, table, &preserved_maps).await?;
        }
    }

    reset_sequences(conn).await?;
    Ok(ImportStats {
        counts,
        skipped_tables,
    })
}

// ── LLM export ───────────────────────────────────────────────────────────────

/// Drop empty (`null` / `""`) fields so the digest stays terse.
pub fn compact_row(row: Map<String, Value>) -> Value {
    util::compact(row)
}

/// Insert a value into a compact row, skipping `null` and empty strings.
fn put(map: &mut Map<String, Value>, key: &str, value: Value) {
    if value.is_null() {
        return;
    }
    if let Value::String(s) = &value {
        if s.is_empty() {
            return;
        }
    }
    map.insert(key.to_string(), value);
}

fn opt_str_value(v: Option<String>) -> Value {
    match v {
        Some(s) if !s.is_empty() => Value::String(s),
        _ => Value::Null,
    }
}

fn opt_float_value(v: Option<f64>) -> Value {
    match v {
        Some(f) => json!(f),
        None => Value::Null,
    }
}

fn opt_int_value(v: Option<i64>) -> Value {
    match v {
        Some(i) => json!(i),
        None => Value::Null,
    }
}

/// Owner context (saved profile, else .env) so the LLM reads the data with the
/// right frame.
pub fn llm_profile(since: Option<Date>, until: Option<Date>) -> Value {
    let mut profile = Map::new();
    profile.insert(
        "height_cm".to_string(),
        Value::String(
            runtime_settings::env("VITALS_HEIGHT_CM")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "190".to_string()),
        ),
    );
    profile.insert(
        "sex".to_string(),
        Value::String(
            runtime_settings::env("VITALS_SEX")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "male".to_string()),
        ),
    );
    profile.insert(
        "age".to_string(),
        Value::String(
            runtime_settings::env("VITALS_USER_AGE")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "18".to_string()),
        ),
    );
    profile.insert(
        "program".to_string(),
        Value::String(runtime_settings::env("VITALS_USER_PROGRAM").unwrap_or_default()),
    );
    profile.insert(
        "goals".to_string(),
        Value::String(runtime_settings::env("VITALS_USER_GOALS").unwrap_or_default()),
    );
    profile.insert(
        "timezone".to_string(),
        Value::String(
            runtime_settings::env("VITALS_TIMEZONE")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Europe/Chisinau".to_string()),
        ),
    );
    profile.insert(
        "exported_at".to_string(),
        Value::String(util::datetime_iso_seconds(now_local())),
    );
    profile.insert(
        "units".to_string(),
        json!({"weight": "kg", "distance": "m", "energy": "kcal"}),
    );
    profile.insert(
        "note".to_string(),
        Value::String(
            "Экспорт данных здоровья одного пользователя (Vitals) для анализа LLM. \
             Даты в ISO 8601, вес в кг. Это навигатор для поддержки решений, не врач."
                .to_string(),
        ),
    );
    if since.is_some() || until.is_some() {
        let mut period = Map::new();
        put(
            &mut period,
            "since",
            since
                .map(|d| Value::String(util::date_str(d)))
                .unwrap_or(Value::Null),
        );
        put(
            &mut period,
            "until",
            until
                .map(|d| Value::String(util::date_str(d)))
                .unwrap_or(Value::Null),
        );
        profile.insert("period".to_string(), Value::Object(period));
    }
    Value::Object(profile)
}

/// Plumbing an LLM has no use for: ids, FK links and row bookkeeping.
pub const LLM_SKIP_COLUMNS: &[&str] = &[
    "id",
    "raw_payload_id",
    "domain",
    "source",
    "external_id",
    "created_at",
    "updated_at",
];

fn row_dump(row: &DbRow, table: &TableInfo) -> Value {
    let mut out = Map::new();
    for col in &table.columns {
        if LLM_SKIP_COLUMNS.contains(&col.name.as_str()) {
            continue;
        }
        let raw = row.get(&col.name);
        let value = match col.kind {
            ColKind::Json => row.opt_json(&col.name).unwrap_or(Value::Null),
            ColKind::DateTime | ColKind::Date | ColKind::Time => serialize_temporal(raw, col.kind),
            _ => raw.cloned().unwrap_or(Value::Null),
        };
        if value.is_null() {
            continue;
        }
        if let Value::String(s) = &value {
            if s.is_empty() {
                continue;
            }
        }
        out.insert(col.name.clone(), value);
    }
    Value::Object(out)
}

/// Keep a row that overlaps the `[since, until]` window (either end may be
/// open). Period rows (`start_date`) survive when they overlap; catalog rows
/// carry no date and always stay.
pub fn row_within(row: &Value, since_iso: Option<&str>, until_iso: Option<&str>) -> bool {
    let Some(obj) = row.as_object() else {
        return true;
    };
    let end = obj.get("end_date").and_then(Value::as_str);
    if let Some(start_val) = obj.get("start_date") {
        let start = start_val.as_str();
        if let (Some(since), Some(end)) = (since_iso, end) {
            if end < since {
                return false;
            }
        }
        if let (Some(until), Some(start)) = (until_iso, start) {
            if start > until {
                return false;
            }
        }
        return true;
    }
    let day = match obj.get("date") {
        None | Some(Value::Null) => return true,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(other) => other.as_str(),
    };
    let Some(day) = day else {
        return true;
    };
    if let Some(since) = since_iso {
        if end.unwrap_or(day) < since {
            return false;
        }
    }
    if let Some(until) = until_iso {
        if day > until {
            return false;
        }
    }
    true
}

fn put_opt_str(map: &mut Map<String, Value>, key: &str, value: Option<String>) {
    put(map, key, opt_str_value(value));
}

fn put_opt_f64(map: &mut Map<String, Value>, key: &str, value: Option<f64>) {
    put(map, key, opt_float_value(value));
}

fn put_opt_i64(map: &mut Map<String, Value>, key: &str, value: Option<i64>) {
    put(map, key, opt_int_value(value));
}

async fn query_all(conn: &mut Conn, sql: &str) -> CoreResult<Vec<DbRow>> {
    conn.query_all(sql, vec![]).await
}

/// Curated, flat, secret-free digest grouped by domain — paste-into-chat ready.
pub async fn export_llm(
    conn: &mut Conn,
    domains: Option<&[String]>,
    since: Option<Date>,
    until: Option<Date>,
) -> CoreResult<Value> {
    if let (Some(since), Some(until)) = (since, until) {
        if until < since {
            return Err(CoreError::Validation(
                "until cannot be before since".to_string(),
            ));
        }
    }

    let mut out = Map::new();
    out.insert("profile".to_string(), llm_profile(since, until));

    // Weight — active rows only.
    let weights = query_all(
        conn,
        "SELECT * FROM weight_logs WHERE superseded = false ORDER BY date",
    )
    .await?;
    let mut rows = Vec::new();
    for w in &weights {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", w.opt_date("date").map(util::date_str));
        put_opt_f64(&mut m, "weight_kg", w.opt_float("weight_kg"));
        put_opt_str(&mut m, "note", w.opt_str("note"));
        rows.push(Value::Object(m));
    }
    out.insert("weight_history".to_string(), Value::Array(rows));

    let measurements = query_all(conn, "SELECT * FROM body_measurements ORDER BY date").await?;
    let mut rows = Vec::new();
    for mrow in &measurements {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", mrow.opt_date("date").map(util::date_str));
        put_opt_f64(&mut m, "waist_cm", mrow.opt_float("waist_cm"));
        put_opt_f64(&mut m, "neck_cm", mrow.opt_float("neck_cm"));
        put_opt_f64(&mut m, "hips_cm", mrow.opt_float("hips_cm"));
        put_opt_f64(&mut m, "body_fat_pct", mrow.opt_float("body_fat_pct"));
        put_opt_f64(&mut m, "lbm_kg", mrow.opt_float("lbm_kg"));
        rows.push(Value::Object(m));
    }
    out.insert("body_measurements".to_string(), Value::Array(rows));

    // Body composition — scans with every captured metric per scan.
    let scans = query_all(conn, "SELECT * FROM body_scans ORDER BY date, id").await?;
    let metrics_rows = query_all(conn, "SELECT * FROM body_scan_metrics ORDER BY id").await?;
    let mut metrics_by_scan: HashMap<i64, Vec<&DbRow>> = HashMap::new();
    for m in &metrics_rows {
        if let Some(scan_id) = m.int("scan_id") {
            metrics_by_scan.entry(scan_id).or_default().push(m);
        }
    }
    let mut rows = Vec::new();
    for s in &scans {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", s.opt_date("date").map(util::date_str));
        put_opt_str(&mut m, "device", s.opt_str("device"));
        put_opt_str(&mut m, "note", s.opt_str("note"));
        let scan_id = s.int("id").unwrap_or_default();
        let metrics: Vec<Value> = metrics_by_scan
            .get(&scan_id)
            .map(|items| {
                items
                    .iter()
                    .map(|item| {
                        let mut mm = Map::new();
                        put_opt_str(&mut mm, "metric", item.opt_str("metric_key"));
                        put_opt_f64(&mut mm, "value", item.opt_float("value"));
                        put_opt_str(&mut mm, "unit", item.opt_str("unit"));
                        put_opt_str(&mut mm, "segment", item.opt_str("segment"));
                        Value::Object(mm)
                    })
                    .collect()
            })
            .unwrap_or_default();
        m.insert("metrics".to_string(), Value::Array(metrics));
        rows.push(Value::Object(m));
    }
    out.insert("body_scans".to_string(), Value::Array(rows));

    let noise = query_all(conn, "SELECT * FROM noise_markers ORDER BY start_date").await?;
    let mut rows = Vec::new();
    for n in &noise {
        let mut m = Map::new();
        put_opt_str(
            &mut m,
            "start_date",
            n.opt_date("start_date").map(util::date_str),
        );
        put_opt_str(
            &mut m,
            "end_date",
            n.opt_date("end_date").map(util::date_str),
        );
        put_opt_str(&mut m, "reason", n.opt_str("reason"));
        rows.push(Value::Object(m));
    }
    out.insert("noise_periods".to_string(), Value::Array(rows));

    // GLP-1 protocol.
    let injections = query_all(conn, "SELECT * FROM glp1_injections ORDER BY date").await?;
    let mut rows = Vec::new();
    for i in &injections {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", i.opt_date("date").map(util::date_str));
        put_opt_str(&mut m, "drug", i.opt_str("drug"));
        put_opt_f64(&mut m, "dose_mg", i.opt_float("dose_mg"));
        put_opt_str(&mut m, "site", i.opt_str("site"));
        rows.push(Value::Object(m));
    }
    out.insert("glp1_injections".to_string(), Value::Array(rows));

    let phases = query_all(conn, "SELECT * FROM glp1_dose_phases ORDER BY start_date").await?;
    let mut rows = Vec::new();
    for p in &phases {
        let mut m = Map::new();
        put_opt_str(
            &mut m,
            "start_date",
            p.opt_date("start_date").map(util::date_str),
        );
        put_opt_str(
            &mut m,
            "end_date",
            p.opt_date("end_date").map(util::date_str),
        );
        put_opt_str(&mut m, "drug", p.opt_str("drug"));
        put_opt_f64(&mut m, "dose_mg", p.opt_float("dose_mg"));
        rows.push(Value::Object(m));
    }
    out.insert("glp1_dose_phases".to_string(), Value::Array(rows));

    let effects = query_all(conn, "SELECT * FROM glp1_side_effects ORDER BY date").await?;
    let mut rows = Vec::new();
    for e in &effects {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", e.opt_date("date").map(util::date_str));
        put_opt_str(&mut m, "effect_type", e.opt_str("effect_type"));
        put_opt_i64(&mut m, "severity", e.opt_int("severity"));
        rows.push(Value::Object(m));
    }
    out.insert("glp1_side_effects".to_string(), Value::Array(rows));

    // HRT / TRT protocol.
    let hrt_doses = query_all(conn, "SELECT * FROM hrt_doses ORDER BY date, id").await?;
    let mut rows = Vec::new();
    for d in &hrt_doses {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", d.opt_date("date").map(util::date_str));
        put_opt_str(&mut m, "compound", d.opt_str("compound_key"));
        put_opt_f64(&mut m, "dose", d.opt_float("dose"));
        put_opt_str(&mut m, "unit", d.opt_str("unit"));
        put_opt_f64(&mut m, "volume_ml", d.opt_float("volume_ml"));
        put_opt_str(&mut m, "brand", d.opt_str("brand"));
        put_opt_str(&mut m, "lab", d.opt_str("lab"));
        put_opt_str(&mut m, "batch", d.opt_str("batch"));
        put_opt_str(&mut m, "site", d.opt_str("site"));
        put_opt_str(&mut m, "note", d.opt_str("note"));
        rows.push(Value::Object(m));
    }
    out.insert("hrt_doses".to_string(), Value::Array(rows));

    let hrt_cycles = query_all(conn, "SELECT * FROM hrt_cycles ORDER BY start_date, id").await?;
    let hrt_items = query_all(conn, "SELECT * FROM hrt_cycle_items ORDER BY id").await?;
    let mut items_by_cycle: HashMap<i64, Vec<&DbRow>> = HashMap::new();
    for it in &hrt_items {
        if let Some(cycle_id) = it.int("cycle_id") {
            items_by_cycle.entry(cycle_id).or_default().push(it);
        }
    }
    let mut rows = Vec::new();
    for c in &hrt_cycles {
        let mut m = Map::new();
        put_opt_str(
            &mut m,
            "start_date",
            c.opt_date("start_date").map(util::date_str),
        );
        put_opt_str(
            &mut m,
            "end_date",
            c.opt_date("end_date").map(util::date_str),
        );
        put_opt_str(&mut m, "kind", c.opt_str("kind"));
        put_opt_str(&mut m, "name", c.opt_str("name"));
        put_opt_str(&mut m, "note", c.opt_str("note"));
        let cid = c.int("id").unwrap_or_default();
        let items: Vec<Value> = items_by_cycle
            .get(&cid)
            .map(|list| list.iter().map(|it| hrt_item_json(it)).collect())
            .unwrap_or_default();
        m.insert("items".to_string(), Value::Array(items));
        rows.push(Value::Object(m));
    }
    out.insert("hrt_cycles".to_string(), Value::Array(rows));

    let hrt_effects = query_all(conn, "SELECT * FROM hrt_side_effects ORDER BY date").await?;
    let mut rows = Vec::new();
    for e in &hrt_effects {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", e.opt_date("date").map(util::date_str));
        put_opt_str(&mut m, "effect_type", e.opt_str("effect_type"));
        put_opt_i64(&mut m, "severity", e.opt_int("severity"));
        rows.push(Value::Object(m));
    }
    out.insert("hrt_side_effects".to_string(), Value::Array(rows));

    let hrt_templates = query_all(conn, "SELECT * FROM hrt_cycle_templates ORDER BY name").await?;
    let template_items =
        query_all(conn, "SELECT * FROM hrt_cycle_template_items ORDER BY id").await?;
    let mut items_by_template: HashMap<i64, Vec<&DbRow>> = HashMap::new();
    for it in &template_items {
        if let Some(template_id) = it.int("template_id") {
            items_by_template.entry(template_id).or_default().push(it);
        }
    }
    let mut rows = Vec::new();
    for tp in &hrt_templates {
        let mut m = Map::new();
        put_opt_str(&mut m, "name", tp.opt_str("name"));
        put_opt_str(&mut m, "kind", tp.opt_str("kind"));
        put_opt_str(&mut m, "note", tp.opt_str("note"));
        let tid = tp.int("id").unwrap_or_default();
        let items: Vec<Value> = items_by_template
            .get(&tid)
            .map(|list| list.iter().map(|it| hrt_item_json(it)).collect())
            .unwrap_or_default();
        m.insert("items".to_string(), Value::Array(items));
        rows.push(Value::Object(m));
    }
    out.insert("hrt_cycle_templates".to_string(), Value::Array(rows));

    // Labs.
    let labs = query_all(conn, "SELECT * FROM lab_results ORDER BY date, marker").await?;
    let markers = labs_service::list_markers(conn).await?;
    let catalog: HashMap<String, vitals_labs::models::LabMarker> =
        markers.into_iter().map(|m| (m.name.clone(), m)).collect();
    let mut rows = Vec::new();
    for row in &labs {
        let result = lab_result_from_row(row)?;
        let marker_cat = catalog.get(&result.marker);
        let (ref_low, ref_high) = labs_service::effective_range(&result, marker_cat);
        let flag = labs_service::effective_flag(&result, marker_cat);
        let mut m = Map::new();
        put_opt_str(&mut m, "date", Some(util::date_str(result.date)));
        put_opt_str(&mut m, "marker", Some(result.marker.clone()));
        put_opt_f64(&mut m, "value", Some(result.value));
        put_opt_str(&mut m, "unit", result.unit.clone());
        put_opt_f64(&mut m, "ref_low", ref_low);
        put_opt_f64(&mut m, "ref_high", ref_high);
        put_opt_str(&mut m, "flag", flag);
        rows.push(Value::Object(m));
    }
    out.insert("biomarkers".to_string(), Value::Array(rows));

    // Medical records — the text of each document; attachments stay out.
    let records = query_all(conn, "SELECT * FROM medical_records ORDER BY date, id").await?;
    let mut rows = Vec::new();
    for r in &records {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", r.opt_date("date").map(util::date_str));
        for field in [
            "kind",
            "title",
            "specialty",
            "doctor",
            "clinic",
            "summary",
            "findings",
            "recommendations",
            "body",
        ] {
            put_opt_str(&mut m, field, r.opt_str(field));
        }
        put_opt_str(
            &mut m,
            "follow_up_date",
            r.opt_date("follow_up_date").map(util::date_str),
        );
        rows.push(Value::Object(m));
    }
    out.insert("medical_records".to_string(), Value::Array(rows));

    // Workouts — rebuild the Hevy tree without ids.
    out.insert("workouts".to_string(), llm_workouts(conn).await?);

    // Garmin — the whole daily row and the whole activity row, minus plumbing.
    let tables = schema_tables();
    let daily_table = tables.iter().find(|t| t.name == "garmin_daily");
    let activity_table = tables.iter().find(|t| t.name == "garmin_activities");
    let garmin_daily = query_all(conn, "SELECT * FROM garmin_daily ORDER BY date").await?;
    let rows: Vec<Value> = match daily_table {
        Some(table) => garmin_daily.iter().map(|r| row_dump(r, table)).collect(),
        None => Vec::new(),
    };
    out.insert("garmin_daily".to_string(), Value::Array(rows));
    let activities = query_all(conn, "SELECT * FROM garmin_activities ORDER BY date, id").await?;
    let rows: Vec<Value> = match activity_table {
        Some(table) => activities.iter().map(|r| row_dump(r, table)).collect(),
        None => Vec::new(),
    };
    out.insert("garmin_activities".to_string(), Value::Array(rows));

    // Nutrition.
    let meals = query_all(conn, "SELECT * FROM meal_logs ORDER BY date").await?;
    let mut rows = Vec::new();
    for mrow in &meals {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", mrow.opt_date("date").map(util::date_str));
        put_opt_str(&mut m, "name", mrow.opt_str("name"));
        put_opt_f64(&mut m, "calories", mrow.opt_float("calories"));
        put_opt_f64(&mut m, "protein_g", mrow.opt_float("protein_g"));
        put_opt_f64(&mut m, "fat_g", mrow.opt_float("fat_g"));
        put_opt_f64(&mut m, "carbs_g", mrow.opt_float("carbs_g"));
        rows.push(Value::Object(m));
    }
    out.insert("nutrition".to_string(), Value::Array(rows));

    // Reference catalogs.
    let supplements = query_all(conn, "SELECT * FROM supplements ORDER BY name").await?;
    let periods_map = supplements_service::periods_by_supplement(conn, None).await?;
    let mut rows = Vec::new();
    for s in &supplements {
        let mut m = Map::new();
        put_opt_str(&mut m, "name", s.opt_str("name"));
        put_opt_str(&mut m, "dose", s.opt_str("dose"));
        put_opt_str(&mut m, "timing", s.opt_str("timing"));
        put_opt_str(&mut m, "evidence", s.opt_str("evidence"));
        if let Some(active) = s.opt_bool("active") {
            m.insert("active".to_string(), Value::Bool(active));
        }
        put_opt_str(&mut m, "contraindications", s.opt_str("contraindications"));
        let sid = s.int("id").unwrap_or_default();
        if let Some(periods) = periods_map.get(&sid) {
            let view = supplements_service::periods_view(periods);
            if !view.is_empty() {
                m.insert("periods".to_string(), Value::Array(view));
            }
        }
        rows.push(Value::Object(m));
    }
    out.insert("supplements".to_string(), Value::Array(rows));

    let variants = query_all(conn, "SELECT * FROM genetic_variants ORDER BY gene").await?;
    let mut rows = Vec::new();
    for v in &variants {
        let mut m = Map::new();
        put_opt_str(&mut m, "gene", v.opt_str("gene"));
        put_opt_str(&mut m, "rsid", v.opt_str("rsid"));
        put_opt_str(&mut m, "genotype", v.opt_str("genotype"));
        put_opt_str(&mut m, "impact", v.opt_str("impact"));
        put_opt_str(&mut m, "interpretation", v.opt_str("interpretation"));
        rows.push(Value::Object(m));
    }
    out.insert("genetics".to_string(), Value::Array(rows));

    // Skincare logs + observations.
    let sk_logs = query_all(conn, "SELECT * FROM skincare_logs ORDER BY date").await?;
    let mut rows = Vec::new();
    for s in &sk_logs {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", s.opt_date("date").map(util::date_str));
        for flag in [
            "retinoid",
            "azelaic",
            "peel",
            "niacinamide_spf",
            "moisturizer",
            "vitamin_c",
            "benzoyl_peroxide",
        ] {
            if let Some(b) = s.opt_bool(flag) {
                m.insert(flag.to_string(), Value::Bool(b));
            }
        }
        rows.push(Value::Object(m));
    }
    out.insert("skincare_logs".to_string(), Value::Array(rows));

    let sk_products = query_all(conn, "SELECT * FROM skincare_products ORDER BY name").await?;
    let mut rows = Vec::new();
    for p in &sk_products {
        let mut m = Map::new();
        put_opt_str(&mut m, "name", p.opt_str("name"));
        put_opt_str(&mut m, "type", p.opt_str("type"));
        put_opt_str(&mut m, "active_ingredient", p.opt_str("active_ingredient"));
        put_opt_str(&mut m, "default_time", p.opt_str("default_time"));
        let days = p.opt_json("schedule_days").unwrap_or(Value::Null);
        let days_empty = match &days {
            Value::Array(items) => items.is_empty(),
            Value::Null => true,
            _ => false,
        };
        if !days_empty {
            m.insert("schedule_days".to_string(), days);
        }
        if let Some(active) = p.opt_bool("active") {
            m.insert("active".to_string(), Value::Bool(active));
        }
        put_opt_str(&mut m, "active_flag", p.opt_str("active_flag"));
        put_opt_i64(&mut m, "step", p.opt_int("step"));
        put_opt_str(
            &mut m,
            "usage_instructions",
            p.opt_str("usage_instructions"),
        );
        put_opt_str(&mut m, "usage_morning", p.opt_str("usage_morning"));
        put_opt_str(&mut m, "usage_evening", p.opt_str("usage_evening"));
        rows.push(Value::Object(m));
    }
    out.insert("skincare_products".to_string(), Value::Array(rows));

    let sk_checks = query_all(conn, "SELECT * FROM skincare_checks ORDER BY date, done_at").await?;
    let mut rows = Vec::new();
    for c in &sk_checks {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", c.opt_date("date").map(util::date_str));
        put_opt_str(&mut m, "slot", c.opt_str("slot"));
        put_opt_str(&mut m, "product", c.opt_str("product_name"));
        rows.push(Value::Object(m));
    }
    out.insert("skincare_checks".to_string(), Value::Array(rows));

    let sk_notes = query_all(conn, "SELECT * FROM skincare_notes ORDER BY date, slot").await?;
    let mut rows = Vec::new();
    for n in &sk_notes {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", n.opt_date("date").map(util::date_str));
        put_opt_str(&mut m, "slot", n.opt_str("slot"));
        put_opt_str(&mut m, "text", n.opt_str("text"));
        rows.push(Value::Object(m));
    }
    out.insert("skincare_notes".to_string(), Value::Array(rows));

    let sk_obs = query_all(conn, "SELECT * FROM skincare_observations ORDER BY date").await?;
    let mut rows = Vec::new();
    for o in &sk_obs {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", o.opt_date("date").map(util::date_str));
        put_opt_i64(&mut m, "inflammation", o.opt_int("inflammation"));
        put_opt_i64(&mut m, "pih", o.opt_int("pih"));
        put_opt_str(&mut m, "zone", o.opt_str("zone"));
        rows.push(Value::Object(m));
    }
    out.insert("skincare_observations".to_string(), Value::Array(rows));

    // Goals + generated narratives.
    let milestones = query_all(conn, "SELECT * FROM milestones ORDER BY id").await?;
    let mut rows = Vec::new();
    for ms in &milestones {
        let mut m = Map::new();
        put_opt_str(&mut m, "name", ms.opt_str("name"));
        put_opt_str(&mut m, "domain", ms.opt_str("domain"));
        put_opt_f64(&mut m, "target_value", ms.opt_float("target_value"));
        put_opt_str(&mut m, "target_unit", ms.opt_str("target_unit"));
        put_opt_str(
            &mut m,
            "deadline",
            ms.opt_date("deadline").map(util::date_str),
        );
        put_opt_str(&mut m, "status", ms.opt_str("status"));
        rows.push(Value::Object(m));
    }
    out.insert("milestones".to_string(), Value::Array(rows));

    let digests = query_all(conn, "SELECT * FROM weekly_digests ORDER BY date").await?;
    let mut rows = Vec::new();
    for d in &digests {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", d.opt_date("date").map(util::date_str));
        put_opt_str(&mut m, "content", d.opt_str("content"));
        rows.push(Value::Object(m));
    }
    out.insert("weekly_digests".to_string(), Value::Array(rows));

    // Timeline — manual annotations.
    let annotations = query_all(conn, "SELECT * FROM annotations ORDER BY date").await?;
    let mut rows = Vec::new();
    for a in &annotations {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", a.opt_date("date").map(util::date_str));
        put_opt_str(
            &mut m,
            "end_date",
            a.opt_date("end_date").map(util::date_str),
        );
        put_opt_str(&mut m, "domain", a.opt_str("domain"));
        put_opt_str(&mut m, "kind", a.opt_str("kind"));
        put_opt_str(&mut m, "title", a.opt_str("title"));
        put_opt_str(&mut m, "note", a.opt_str("note"));
        rows.push(Value::Object(m));
    }
    out.insert("timeline_annotations".to_string(), Value::Array(rows));

    // Signals — canonical keys, misparsed batches excluded.
    let signals = query_all(
        conn,
        "SELECT * FROM signals WHERE misparse = false ORDER BY date",
    )
    .await?;
    let mut rows = Vec::new();
    for s in &signals {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", s.opt_date("date").map(util::date_str));
        put_opt_str(&mut m, "kind", s.opt_str("kind"));
        let key = s.str("key").unwrap_or_default();
        put_opt_str(&mut m, "key", Some(normalize_key(&key)));
        put_opt_f64(&mut m, "value", s.opt_float("value_num"));
        put_opt_str(&mut m, "unit", s.opt_str("unit"));
        put_opt_str(
            &mut m,
            "at_time",
            s.opt_str("at_time")
                .and_then(|t| parse_time(&t))
                .map(util::time_iso),
        );
        put_opt_str(&mut m, "note", s.opt_str("note"));
        rows.push(Value::Object(m));
    }
    out.insert("signals".to_string(), Value::Array(rows));

    let contexts = query_all(conn, "SELECT * FROM day_context ORDER BY date").await?;
    let mut rows = Vec::new();
    for c in &contexts {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", c.opt_date("date").map(util::date_str));
        let answers = c.opt_json("answers").unwrap_or(Value::Null);
        if !answers.is_null() {
            m.insert("answers".to_string(), answers);
        }
        put_opt_str(&mut m, "source", c.opt_str("source"));
        rows.push(Value::Object(m));
    }
    out.insert("day_context".to_string(), Value::Array(rows));

    // Environment — computed only when asked for.
    let wanted_air: Vec<&str> = ENVIRONMENT_BLOCKS
        .iter()
        .filter(|b| domains.map(|d| d.iter().any(|x| x == *b)).unwrap_or(true))
        .copied()
        .collect();
    if !wanted_air.is_empty() {
        let blocks = environment_context::export_blocks(conn, since, until, &wanted_air).await?;
        if let Value::Object(map) = blocks {
            for (k, v) in map {
                out.insert(k, v);
            }
        }
    }

    // Narrowing happens on the assembled digest.
    if let Some(domains) = domains {
        let mut available: Vec<String> = out
            .keys()
            .filter(|k| k.as_str() != "profile")
            .cloned()
            .collect();
        for b in ENVIRONMENT_BLOCKS {
            if !out.contains_key(*b) {
                available.push((*b).to_string());
            }
        }
        let unknown: Vec<String> = domains
            .iter()
            .filter(|d| !out.contains_key(d.as_str()) && !ENVIRONMENT_BLOCKS.contains(&d.as_str()))
            .cloned()
            .collect();
        if !unknown.is_empty() {
            return Err(CoreError::Validation(format!(
                "unknown domains: {}; available: {}",
                unknown.join(", "),
                available.join(", ")
            )));
        }
        let wanted: HashSet<&str> = domains.iter().map(String::as_str).collect();
        out = out
            .into_iter()
            .filter(|(k, _)| k == "profile" || wanted.contains(k.as_str()))
            .collect();
    }

    if since.is_some() || until.is_some() {
        let since_iso = since.map(util::date_str);
        let until_iso = until.map(util::date_str);
        let since_ref = since_iso.as_deref();
        let until_ref = until_iso.as_deref();
        let mut filtered = Map::new();
        for (k, v) in out {
            let value = match v {
                Value::Array(items) => Value::Array(
                    items
                        .into_iter()
                        .filter(|row| row_within(row, since_ref, until_ref))
                        .collect(),
                ),
                other => other,
            };
            filtered.insert(k, value);
        }
        out = filtered;
    }

    Ok(Value::Object(out))
}

fn hrt_item_json(it: &DbRow) -> Value {
    let mut m = Map::new();
    put_opt_str(&mut m, "compound", it.opt_str("compound_key"));
    put_opt_str(&mut m, "unit", it.opt_str("unit"));
    let offset = it.opt_int("start_offset_days").filter(|v| *v != 0);
    put_opt_i64(&mut m, "start_offset_days", offset);
    let schedule = it.opt_json("schedule").unwrap_or(Value::Null);
    if !schedule.is_null() {
        m.insert("schedule".to_string(), schedule);
    }
    Value::Object(m)
}

/// Assemble Hevy workouts with their exercises and sets, id-free, in two
/// passes (no N+1): load all rows, then group children by parent.
async fn llm_workouts(conn: &mut Conn) -> CoreResult<Value> {
    let workouts = query_all(conn, "SELECT * FROM hevy_workouts ORDER BY date").await?;
    let exercises = query_all(
        conn,
        "SELECT * FROM hevy_exercises ORDER BY workout_id, exercise_index",
    )
    .await?;
    let sets = query_all(
        conn,
        "SELECT * FROM hevy_sets ORDER BY exercise_id, set_index",
    )
    .await?;

    let mut sets_by_exercise: HashMap<i64, Vec<&DbRow>> = HashMap::new();
    for s in &sets {
        if let Some(exercise_id) = s.int("exercise_id") {
            sets_by_exercise.entry(exercise_id).or_default().push(s);
        }
    }
    let mut exercises_by_workout: HashMap<i64, Vec<&DbRow>> = HashMap::new();
    for e in &exercises {
        if let Some(workout_id) = e.int("workout_id") {
            exercises_by_workout.entry(workout_id).or_default().push(e);
        }
    }

    let mut result = Vec::new();
    for w in &workouts {
        let mut m = Map::new();
        put_opt_str(&mut m, "date", w.opt_date("date").map(util::date_str));
        put_opt_str(&mut m, "title", w.opt_str("title"));
        put_opt_str(&mut m, "program", w.opt_str("program"));
        let duration = w
            .opt_int("duration_seconds")
            .filter(|d| *d != 0)
            .map(|d| util::round_to(d as f64 / 60.0, 1));
        put_opt_f64(&mut m, "duration_min", duration);

        let wid = w.int("id").unwrap_or_default();
        let exercises_json: Vec<Value> = exercises_by_workout
            .get(&wid)
            .map(|list| {
                list.iter()
                    .map(|ex| {
                        let mut em = Map::new();
                        put_opt_str(&mut em, "title", ex.opt_str("title"));
                        let ex_id = ex.int("id").unwrap_or_default();
                        let sets_json: Vec<Value> = sets_by_exercise
                            .get(&ex_id)
                            .map(|sets_list| {
                                sets_list
                                    .iter()
                                    .map(|st| {
                                        let mut sm = Map::new();
                                        put_opt_f64(
                                            &mut sm,
                                            "weight_kg",
                                            st.opt_float("weight_kg"),
                                        );
                                        put_opt_i64(&mut sm, "reps", st.opt_int("reps"));
                                        put_opt_f64(&mut sm, "rpe", st.opt_float("rpe"));
                                        let set_type = st.opt_str("set_type");
                                        if let Some(t) = set_type.filter(|t| t != "normal") {
                                            sm.insert("set_type".to_string(), Value::String(t));
                                        }
                                        Value::Object(sm)
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        em.insert("sets".to_string(), Value::Array(sets_json));
                        Value::Object(em)
                    })
                    .collect()
            })
            .unwrap_or_default();
        m.insert("exercises".to_string(), Value::Array(exercises_json));
        result.push(Value::Object(m));
    }
    Ok(Value::Array(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_casts_missing_and_present_times_only_on_postgres() {
        for (table, name) in [("signals", "at_time"), ("meal_logs", "eaten_at")] {
            let tables = schema_tables();
            let col = tables
                .iter()
                .find(|t| t.name == table)
                .unwrap()
                .column(name)
                .unwrap();
            for value in [Value::Null, json!("08:30:00")] {
                let (_, pg) = bind_value(true, table, col, &value).unwrap();
                assert_eq!(pg, Some("CAST(? AS TIME)"));
                let (_, sqlite) = bind_value(false, table, col, &value).unwrap();
                assert_eq!(sqlite, None);
            }
        }
    }

    #[test]
    fn bytes_column_roundtrips_base64_and_rejects_invalid() {
        let col = ColumnInfo {
            name: "blob_col".to_string(),
            kind: ColKind::Bytes,
        };
        let raw = vec![0u8, 1, 254, 255];
        let encoded = base64::engine::general_purpose::STANDARD.encode(&raw);
        let (bound, cast) = bind_value(false, "t", &col, &Value::String(encoded)).unwrap();
        assert_eq!(cast, None);
        match bound {
            SqlVal::Bytes(b) => assert_eq!(b, raw),
            other => panic!("expected Bytes, got {other:?}"),
        }
        assert!(bind_value(false, "t", &col, &json!("!!!not-base64!!!")).is_err());
    }
}
