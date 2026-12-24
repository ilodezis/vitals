//! Opt-in, retryable export of the latest local weight to Garmin Connect.
//!
//! Ported from `vitals/services/garmin_weight_service.py` with all safety
//! invariants preserved: latest fresh direct measurement only, POST only into a
//! freshly observed empty Garmin day, ambiguous POSTs are read-reconciled and
//! never blindly retried, delete only a `samplePk` established as
//! Vitals-owned, and local saves never call Garmin.

use crate::garmin_service::{refresh_token_cache_alert, GarminError, GarminWeightApi};
use crate::models::*;
use crate::redis_lock;
use jiff::civil::{Date, DateTime};
use jiff::{SignedDuration, ToSpan};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Reverse;
use tracing::warn;
use vitals_core::alerts_service;
use vitals_core::db::{Conn, Db, DbRowHelpers, SqlVal};
use vitals_core::enums::Severity;
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::i18n;
use vitals_core::timeutils::{db_now, local_naive_to_utc, now_local};
use vitals_runtime::RedisHandle;

// ── Constants ────────────────────────────────────────────────────────────────
pub const SETTING_KEY: &str = "garmin_weight_export_enabled";
pub const ALERT_KEY: &str = "garmin.weight_export";
pub const ALERT_ENTITY: &str = "weight";
pub const WEIGHT_TOLERANCE_KG: f64 = 0.05;
pub const LOCAL_WEIGHT_TOLERANCE_KG: f64 = 1e-6;
pub const MAX_ERROR_LENGTH: usize = 500;
pub const OPERATION_LOCK_TTL_SECONDS: u64 = 900;
/// ASCII-ish "VITALSWG", signed bigint-safe.
pub const DB_OPERATION_LOCK_ID: i64 = 0x564954414C535747;

pub const ELIGIBLE_SOURCES: &[&str] = &["manual", "mcp", "body_scan"];
pub const EXPORT_INTENT_STATUSES: &[&str] = &[
    WEIGHT_EXPORT_PENDING,
    WEIGHT_EXPORT_FAILED,
    WEIGHT_EXPORT_CONFLICT,
];
pub const SUPERSEDEABLE_STATUSES: &[&str] = &[
    WEIGHT_EXPORT_PENDING,
    WEIGHT_EXPORT_FAILED,
    WEIGHT_EXPORT_CONFLICT,
    WEIGHT_EXPORT_CHECKING,
];
pub const DUE_STATUSES: &[&str] = &[
    WEIGHT_EXPORT_PENDING,
    WEIGHT_EXPORT_FAILED,
    WEIGHT_EXPORT_CONFLICT,
    WEIGHT_EXPORT_CHECKING,
    WEIGHT_EXPORT_UNVERIFIED,
    WEIGHT_EXPORT_DELETE_PENDING,
    WEIGHT_EXPORT_DELETE_FAILED,
];
pub const DELETE_STATUSES: &[&str] = &[
    WEIGHT_EXPORT_DELETE_PENDING,
    WEIGHT_EXPORT_DELETE_FAILED,
    WEIGHT_EXPORT_DELETE_CHECKING,
];
pub const ISSUE_STATUSES: &[&str] = &[
    WEIGHT_EXPORT_FAILED,
    WEIGHT_EXPORT_CONFLICT,
    WEIGHT_EXPORT_UNVERIFIED,
    WEIGHT_EXPORT_DELETE_FAILED,
];

// ── Data classes ─────────────────────────────────────────────────────────────
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteWeighIn {
    pub sample_pk: Option<String>,
    pub weight_kg: Option<f64>,
    pub timestamp_ms: Option<i64>,
    pub source_type: Option<String>,
    pub sample_pk_exact: bool,
}

/// Identity of one committed network attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct OperationLease {
    pub row_id: i64,
    pub status: String,
    pub attempts: i64,
    pub last_attempt_at: Option<DateTime>,
    pub next_attempt_at: Option<DateTime>,
    pub weight_log_id: Option<i64>,
    pub weight_kg: f64,
    pub measured_at: DateTime,
    pub dispatch_timestamp_ms: Option<i64>,
    pub remote_sample_pk: Option<String>,
    pub remote_weight_kg: Option<f64>,
    pub remote_owned: bool,
}

/// Durable identity of one non-idempotent POST attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct DispatchIdentity {
    pub row_id: i64,
    pub measured_at: DateTime,
    pub dispatch_timestamp_ms: i64,
    pub remote_weight_kg: f64,
}

#[derive(Debug)]
pub enum OpError {
    Conflict(String),
    Upstream(String),
    Db(CoreError),
}

impl From<CoreError> for OpError {
    fn from(e: CoreError) -> Self {
        OpError::Db(e)
    }
}

type OpResult<T> = Result<T, OpError>;

fn garmin_error_text(e: GarminError) -> String {
    match e {
        GarminError::NotConfigured(m) => format!("GarminNotConfigured: {m}"),
        GarminError::Auth(m) => format!("GarminAuthError: {m}"),
        GarminError::TransientAuth(m) => format!("GarminTransientAuthError: {m}"),
        GarminError::MfaRequired(m) => format!("GarminMFARequired: {m}"),
        GarminError::LoginThrottled(m) => format!("GarminLoginThrottled: {m}"),
        GarminError::LoginInProgress(m) => format!("GarminLoginInProgress: {m}"),
        GarminError::Upstream(m) => m,
    }
}

// ── Transaction / lock helpers ────────────────────────────────────────────────
/// Serialize every production outbox transition for the transaction lifetime.
/// On PostgreSQL this takes the transaction-scoped advisory lock; SQLite tests
/// run single-connection and don't need it.
pub async fn acquire_operation_lock(conn: &mut Conn) -> CoreResult<()> {
    conn.begin().await?;
    if conn.is_postgres() {
        // Ensure the caller's statement has a transaction to attach the
        // transaction-scoped lock to. `begin()` is idempotent on our Conn
        // wrapper and does not emit a nested BEGIN when already in a tx.
        conn.execute(
            "SELECT pg_advisory_xact_lock(?)",
            vec![SqlVal::Int(DB_OPERATION_LOCK_ID)],
        )
        .await?;
    }
    Ok(())
}

/// Python's service does an internal `commit()` at a few durable checkpoints.
/// On SQLite a commit when the caller never opened a transaction is harmless
/// (autocommit released the writes already); ignore that specific error.
pub async fn commit_durable(conn: &mut Conn) -> CoreResult<()> {
    match conn.commit().await {
        Ok(()) => Ok(()),
        Err(e) => {
            let msg = e.to_string().to_lowercase();
            if msg.contains("no transaction") || msg.contains("not in a transaction") {
                Ok(())
            } else {
                Err(e)
            }
        }
    }
}

/// Take the outbox lock before a local delete can touch its FK.
pub async fn lock_active_weight_change(conn: &mut Conn) -> CoreResult<()> {
    acquire_operation_lock(conn).await
}

/// Invalidate/project the outbox in the same transaction as a local save.
pub async fn handle_active_weight_changed(
    conn: &mut Conn,
    now: Option<DateTime>,
) -> CoreResult<()> {
    acquire_operation_lock(conn).await?;
    if is_enabled(conn).await? {
        reconcile_latest(conn, now, None).await?;
    }
    Ok(())
}

// ── Pure helpers ─────────────────────────────────────────────────────────────
fn lease_for(row: &GarminWeightExport) -> OperationLease {
    OperationLease {
        row_id: row.id,
        status: row.status.clone(),
        attempts: row.attempts,
        last_attempt_at: row.last_attempt_at,
        next_attempt_at: row.next_attempt_at,
        weight_log_id: row.weight_log_id,
        weight_kg: row.weight_kg,
        measured_at: row.measured_at,
        dispatch_timestamp_ms: row.dispatch_timestamp_ms,
        remote_sample_pk: row.remote_sample_pk.clone(),
        remote_weight_kg: row.remote_weight_kg,
        remote_owned: row.remote_owned,
    }
}

fn lease_matches(row: &GarminWeightExport, lease: &OperationLease) -> bool {
    &lease_for(row) == lease
}

pub fn same_weight(left: Option<f64>, right: Option<f64>) -> bool {
    match (left, right) {
        (Some(l), Some(r)) => (l - r).abs() <= WEIGHT_TOLERANCE_KG,
        _ => false,
    }
}

pub fn same_local_weight(left: f64, right: f64) -> bool {
    (left - right).abs() <= LOCAL_WEIGHT_TOLERANCE_KG
}

fn subsec_micros(dt: DateTime) -> i32 {
    dt.subsec_nanosecond() / 1_000
}

/// Embed a per-attempt correlation token in the date-only fact's timestamp.
pub fn stamp_dispatch_timestamp(row: &mut GarminWeightExport) {
    let micro = i64::from(subsec_micros(row.measured_at));
    let existing_ms = micro / 1000;
    let slot = if micro % 1000 == 0 && (1..=999).contains(&existing_ms) {
        (i64::from(row.measured_at.second()) * 999 + existing_ms - 1 + 7_919) % (60 * 999)
    } else {
        let seed = row.id * 1_000_003 + row.attempts * 97_409;
        seed.rem_euclid(60 * 999)
    };
    let second = slot / 999;
    let millisecond_index = slot % 999;
    let new_micro = (millisecond_index + 1) * 1000;
    if let Ok(new_dt) = DateTime::new(
        row.date.year(),
        row.date.month(),
        row.date.day(),
        row.measured_at.hour(),
        row.measured_at.minute(),
        second as i8,
        (new_micro * 1000) as i32,
    ) {
        row.measured_at = new_dt;
    }
}

/// UTC epoch milliseconds of a naive local wall-clock datetime.
pub fn dispatch_timestamp_ms(measured_at: DateTime) -> i64 {
    let utc = local_naive_to_utc(measured_at);
    (utc.as_microsecond() as f64 / 1000.0).round() as i64
}

/// Return the one entry carrying Vitals' exact timestamp correlation token.
pub fn exact_dispatch_match<'a>(
    row: &GarminWeightExport,
    remote: &'a [RemoteWeighIn],
) -> Option<&'a RemoteWeighIn> {
    if remote.len() != 1 {
        return None;
    }
    let micro = subsec_micros(row.measured_at) as i64;
    let marker_ms = micro / 1000;
    if micro % 1000 != 0 || !(1..=999).contains(&marker_ms) {
        return None;
    }
    let entry = &remote[0];
    let attempted_weight = row.remote_weight_kg?;
    if entry.sample_pk.is_none()
        || !entry.sample_pk_exact
        || entry.source_type.as_deref() != Some("MANUAL")
        || row.dispatch_timestamp_ms.is_none()
        || entry.timestamp_ms != row.dispatch_timestamp_ms
        || entry.weight_kg.is_none()
    {
        return None;
    }
    let entry_weight = entry.weight_kg?;
    if !same_local_weight(entry_weight, attempted_weight) {
        return None;
    }
    Some(entry)
}

fn dispatch_identity(row: &GarminWeightExport) -> Option<DispatchIdentity> {
    let remote_weight_kg = row.remote_weight_kg?;
    let dispatch_timestamp_ms = row.dispatch_timestamp_ms?;
    Some(DispatchIdentity {
        row_id: row.id,
        measured_at: row.measured_at,
        dispatch_timestamp_ms,
        remote_weight_kg,
    })
}

fn dispatch_identity_matches(row: &GarminWeightExport, dispatch: &DispatchIdentity) -> bool {
    row.id == dispatch.row_id
        && row.status == WEIGHT_EXPORT_UNVERIFIED
        && row.measured_at == dispatch.measured_at
        && row.dispatch_timestamp_ms == Some(dispatch.dispatch_timestamp_ms)
        && row
            .remote_weight_kg
            .map(|w| same_local_weight(w, dispatch.remote_weight_kg))
            .unwrap_or(false)
        && !row.remote_owned
        && row.remote_sample_pk.is_none()
}

fn value_to_py_string(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(if *b { "True".into() } else { "False".into() }),
        Value::Number(n) => Some(n.to_string()),
        other => Some(other.to_string()),
    }
}

fn entry_weight_kg(entry: &Value) -> Option<f64> {
    let raw = ["weight", "weightValue", "value"]
        .iter()
        .find_map(|k| entry.get(*k).filter(|v| !v.is_null()))?;
    let value = crate::garmin_service::num(Some(raw))?;
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    Some(if value > 400.0 { value / 1000.0 } else { value })
}

fn exact_sample_pk(entry: &Value) -> Option<String> {
    let value = entry.get("samplePk")?;
    match value {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                let s = n.to_string();
                if !s.is_empty() {
                    Some(s)
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

fn entry_sample_pk(entry: &Value) -> Option<String> {
    for key in ["samplePk", "samplePK", "sampleId", "id"] {
        if let Some(value) = entry.get(key) {
            if value.is_null() || value.is_boolean() {
                continue;
            }
            match value {
                Value::String(s) => {
                    if !s.is_empty() {
                        return Some(s.clone());
                    }
                }
                Value::Number(n) if n.is_i64() || n.is_u64() => {
                    let s = n.to_string();
                    if !s.is_empty() {
                        return Some(s);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

fn entry_timestamp_ms(entry: &Value) -> Option<i64> {
    let raw = entry.get("timestampGMT")?;
    if raw.is_boolean() {
        return None;
    }
    let n = raw.as_number()?;
    // Only JSON integers, not floats (Python rejects floats).
    if !(n.is_i64() || n.is_u64()) {
        return None;
    }
    let value = n.as_i64()?;
    if (100_000_000_000..100_000_000_000_000).contains(&value) {
        Some(value)
    } else {
        None
    }
}

fn entry_to_remote(entry: &Value) -> RemoteWeighIn {
    RemoteWeighIn {
        sample_pk: entry_sample_pk(entry),
        weight_kg: entry_weight_kg(entry),
        timestamp_ms: entry_timestamp_ms(entry),
        source_type: entry
            .get("sourceType")
            .filter(|v| !v.is_null())
            .and_then(value_to_py_string),
        sample_pk_exact: exact_sample_pk(entry).is_some(),
    }
}

/// Normalise the individual-weigh-in response without using daily averages.
pub fn parse_daily_weigh_ins(payload: &Value) -> Result<Vec<RemoteWeighIn>, String> {
    if payload.is_null() {
        return Err("Garmin daily weigh-ins response is missing".to_string());
    }
    let entries: Vec<&Value> = match payload {
        Value::Array(arr) => parse_entry_list(arr)?,
        Value::Object(map) => {
            if map.is_empty() {
                return Ok(Vec::new());
            }
            let mut selected: Option<&Value> = None;
            for key in ["dateWeightList", "weightList", "weighIns"] {
                if let Some(v) = map.get(key) {
                    selected = Some(v);
                    break;
                }
            }
            if selected.is_none() && (map.contains_key("samplePk") || map.contains_key("weight")) {
                return Ok(vec![entry_to_remote(payload)]);
            }
            let Some(selected) = selected else {
                return Err("unexpected Garmin daily weigh-ins response".to_string());
            };
            let Some(arr) = selected.as_array() else {
                return Err("Garmin daily weigh-ins list is not an array".to_string());
            };
            parse_entry_list(arr)?
        }
        _ => return Err("unexpected Garmin daily weigh-ins response".to_string()),
    };
    Ok(entries.into_iter().map(entry_to_remote).collect())
}

fn parse_entry_list(arr: &[Value]) -> Result<Vec<&Value>, String> {
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        if !entry.is_object() {
            return Err("Garmin daily weigh-ins contain a non-object entry".to_string());
        }
        out.push(entry);
    }
    Ok(out)
}

fn validated_remote(payload: &Value) -> Result<Vec<RemoteWeighIn>, OpError> {
    let rows = parse_daily_weigh_ins(payload).map_err(OpError::Conflict)?;
    if rows
        .iter()
        .any(|row| row.sample_pk.is_none() || row.weight_kg.is_none())
    {
        return Err(OpError::Conflict(
            "Garmin returned an incomplete daily weigh-in".to_string(),
        ));
    }
    Ok(rows)
}

fn response_sample_pk(payload: &Value) -> Option<String> {
    let map = payload.as_object()?;
    if let Some(pk) = exact_sample_pk(payload) {
        return Some(pk);
    }
    for key in ["userWeight", "data"] {
        if let Some(nested) = map.get(key).and_then(|v| v.as_object()) {
            if let Some(pk) = exact_sample_pk(&Value::Object(nested.clone())) {
                return Some(pk);
            }
        }
    }
    None
}

// ── DB row helpers ───────────────────────────────────────────────────────────
async fn get_outbox_by_date(
    conn: &mut Conn,
    on_date: Date,
) -> CoreResult<Option<GarminWeightExport>> {
    let row = conn
        .query_one(
            "SELECT * FROM garmin_weight_exports WHERE date = ?",
            vec![on_date.into()],
        )
        .await?;
    match row {
        Some(r) => Ok(Some(GarminWeightExport::from_row(&r)?)),
        None => Ok(None),
    }
}

async fn get_outbox_by_id(conn: &mut Conn, id: i64) -> CoreResult<Option<GarminWeightExport>> {
    let row = conn
        .query_one(
            "SELECT * FROM garmin_weight_exports WHERE id = ?",
            vec![id.into()],
        )
        .await?;
    match row {
        Some(r) => Ok(Some(GarminWeightExport::from_row(&r)?)),
        None => Ok(None),
    }
}

async fn save_outbox(conn: &mut Conn, row: &GarminWeightExport) -> CoreResult<()> {
    let now = db_now();
    let params = vec![
        SqlVal::int_opt(row.weight_log_id),
        SqlVal::Float(row.weight_kg),
        sql_datetime(conn, row.measured_at),
        SqlVal::int_opt(row.dispatch_timestamp_ms),
        row.status.clone().into(),
        SqlVal::Int(row.attempts),
        match row.last_attempt_at {
            Some(d) => sql_datetime(conn, d),
            None => SqlVal::NullDateTime,
        },
        match row.next_attempt_at {
            Some(d) => sql_datetime(conn, d),
            None => SqlVal::NullDateTime,
        },
        match row.exported_at {
            Some(d) => sql_datetime(conn, d),
            None => SqlVal::NullDateTime,
        },
        SqlVal::text_opt(row.remote_sample_pk.clone()),
        SqlVal::float_opt(row.remote_weight_kg),
        SqlVal::Bool(row.remote_owned),
        SqlVal::text_opt(row.last_error.clone()),
        sql_datetime(conn, now),
        SqlVal::Int(row.id),
    ];
    conn.execute(
        "UPDATE garmin_weight_exports SET weight_log_id = ?, weight_kg = ?, measured_at = ?, \
         dispatch_timestamp_ms = ?, status = ?, attempts = ?, last_attempt_at = ?, \
         next_attempt_at = ?, exported_at = ?, remote_sample_pk = ?, remote_weight_kg = ?, \
         remote_owned = ?, last_error = ?, updated_at = ? WHERE id = ?",
        params,
    )
    .await?;
    Ok(())
}

// ── Opt-in switch / projection ────────────────────────────────────────────────
pub async fn is_enabled(conn: &mut Conn) -> CoreResult<bool> {
    let row = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            vec![SETTING_KEY.into()],
        )
        .await?;
    Ok(row
        .as_ref()
        .and_then(|r| r.json("value"))
        .map(|v| v == Value::Bool(true))
        .unwrap_or(false))
}

async fn write_enabled_setting(conn: &mut Conn, enabled: bool) -> CoreResult<()> {
    let now = db_now();
    let existing = conn
        .query_one(
            "SELECT key FROM app_settings WHERE key = ?",
            vec![SETTING_KEY.into()],
        )
        .await?;
    let params = vec![
        SqlVal::Json(Value::Bool(enabled)),
        sql_datetime(conn, now),
        SETTING_KEY.into(),
    ];
    if existing.is_some() {
        conn.execute(
            "UPDATE app_settings SET value = ?, updated_at = ? WHERE key = ?",
            params,
        )
        .await?;
    } else {
        conn.execute(
            "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, ?, ?)",
            vec![
                SETTING_KEY.into(),
                SqlVal::Json(Value::Bool(enabled)),
                sql_datetime(conn, now),
                sql_datetime(conn, now),
            ],
        )
        .await?;
    }
    Ok(())
}

fn reset_retry(row: &mut GarminWeightExport) {
    row.attempts = 0;
    row.last_attempt_at = None;
    row.next_attempt_at = None;
    row.last_error = None;
}

fn normalize_legacy_status(row: &mut GarminWeightExport) {
    if row.status != WEIGHT_EXPORT_SENT || row.remote_owned {
        return;
    }
    row.status = if row.remote_sample_pk.is_some() {
        WEIGHT_EXPORT_MATCHED
    } else {
        WEIGHT_EXPORT_UNVERIFIED
    }
    .to_string();
    row.next_attempt_at = None;
    if row.status == WEIGHT_EXPORT_UNVERIFIED
        && row
            .last_error
            .as_deref()
            .map(|s| s.is_empty())
            .unwrap_or(true)
    {
        row.last_error =
            Some("Garmin ownership could not be established for the previous export".to_string());
    }
}

/// Persist the opt-in switch. Enabling queues locally; disabling cancels fresh
/// preflights and resolves the alert.
pub async fn set_enabled(
    conn: &mut Conn,
    enabled: bool,
    now: Option<DateTime>,
) -> CoreResult<bool> {
    acquire_operation_lock(conn).await?;
    let clean = enabled;
    write_enabled_setting(conn, clean).await?;
    if clean {
        reconcile_latest(conn, now, None).await?;
    } else {
        skip_actionable_except(conn, None).await?;
        let rows = conn
            .query_all(
                "SELECT * FROM garmin_weight_exports WHERE status = ?",
                vec![WEIGHT_EXPORT_DELETE_CHECKING.into()],
            )
            .await?;
        for r in rows {
            let mut outbox = GarminWeightExport::from_row(&r)?;
            outbox.status = WEIGHT_EXPORT_DELETE_PENDING.to_string();
            reset_retry(&mut outbox);
            save_outbox(conn, &outbox).await?;
        }
        alerts_service::resolve_by_key(conn, ALERT_KEY, ALERT_ENTITY).await?;
    }
    Ok(clean)
}

fn measurement_time(on_date: Date, now: DateTime) -> DateTime {
    if on_date == now.date() {
        now
    } else {
        on_date.at(12, 0, 0, 0)
    }
}

async fn skip_actionable_except(conn: &mut Conn, keep_date: Option<Date>) -> CoreResult<()> {
    let rows = conn
        .query_all(
            "SELECT * FROM garmin_weight_exports WHERE status IN (?, ?, ?, ?)",
            vec![
                WEIGHT_EXPORT_PENDING.into(),
                WEIGHT_EXPORT_FAILED.into(),
                WEIGHT_EXPORT_CONFLICT.into(),
                WEIGHT_EXPORT_CHECKING.into(),
            ],
        )
        .await?;
    for r in rows {
        let mut row = GarminWeightExport::from_row(&r)?;
        if keep_date == Some(row.date) {
            continue;
        }
        row.status = WEIGHT_EXPORT_SKIPPED.to_string();
        row.attempts = 0;
        row.last_attempt_at = None;
        row.next_attempt_at = None;
        row.last_error = None;
        save_outbox(conn, &row).await?;
    }
    Ok(())
}

async fn watermark_date(conn: &mut Conn, through_date: Option<Date>) -> CoreResult<Option<Date>> {
    let row = match through_date {
        Some(d) => {
            conn.query_one(
                "SELECT MAX(date) AS v FROM garmin_weight_exports WHERE date <= ?",
                vec![d.into()],
            )
            .await?
        }
        None => {
            conn.query_one("SELECT MAX(date) AS v FROM garmin_weight_exports", vec![])
                .await?
        }
    };
    Ok(row.and_then(|r| r.opt_date("v")))
}

async fn ensure_outbox_row(
    conn: &mut Conn,
    on_date: Date,
    weight_log_id: Option<i64>,
    weight_kg: f64,
    measured_at: DateTime,
    status: &str,
) -> CoreResult<GarminWeightExport> {
    let now = db_now();
    let params = vec![
        on_date.into(),
        SqlVal::int_opt(weight_log_id),
        SqlVal::Float(weight_kg),
        sql_datetime(conn, measured_at),
        status.into(),
        sql_datetime(conn, now),
        sql_datetime(conn, now),
    ];
    conn.execute(
        "INSERT INTO garmin_weight_exports \
         (date, weight_log_id, weight_kg, measured_at, status, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?) ON CONFLICT (date) DO NOTHING",
        params,
    )
    .await?;
    get_outbox_by_date(conn, on_date).await?.ok_or_else(|| {
        CoreError::Internal("garmin_weight_exports row missing after upsert".to_string())
    })
}

fn prefs_get_i64(prefs: &Value, key: &str, default: i64) -> i64 {
    prefs.get(key).and_then(|v| v.as_i64()).unwrap_or(default)
}

async fn latest_active_weight(
    conn: &mut Conn,
    through_date: Date,
) -> CoreResult<Option<WeightLogRow>> {
    let row = conn
        .query_one(
            "SELECT * FROM weight_logs WHERE superseded = ? AND date <= ? \
             ORDER BY date DESC, id DESC LIMIT 1",
            vec![SqlVal::Bool(false), through_date.into()],
        )
        .await?;
    match row {
        Some(r) => Ok(Some(WeightLogRow::from_row(&r)?)),
        None => Ok(None),
    }
}

/// Project only the latest fresh direct measurement into the outbox.
pub async fn reconcile_latest(
    conn: &mut Conn,
    now: Option<DateTime>,
    max_age_days: Option<i64>,
) -> CoreResult<Option<GarminWeightExport>> {
    acquire_operation_lock(conn).await?;
    let clock = now.unwrap_or_else(now_local);
    let max_age_days = match max_age_days {
        Some(v) => v,
        None => {
            let prefs = vitals_settings::prefs::get_prefs(conn).await?;
            prefs_get_i64(&prefs, "garmin_weight_max_age_days", 30)
        }
    };
    let local = latest_active_weight(conn, clock.date()).await?;
    let watermark = watermark_date(conn, Some(clock.date())).await?;

    // Once a newer local fact has been observed, deleting it must never expose
    // an older measurement as a new export intent.
    if let (Some(local), Some(watermark)) = (&local, watermark) {
        if local.date < watermark {
            skip_actionable_except(conn, None).await?;
            resolve_alert_if_clear(conn).await?;
            return Ok(None);
        }
    }

    let cutoff = clock
        .date()
        .checked_sub(max_age_days.days())
        .unwrap_or(Date::MIN);
    let eligible = match &local {
        Some(local) => local.date >= cutoff && ELIGIBLE_SOURCES.contains(&local.source.as_str()),
        None => false,
    };
    if !eligible {
        if let Some(local) = &local {
            if watermark.map(|w| local.date >= w).unwrap_or(true) {
                ensure_outbox_row(
                    conn,
                    local.date,
                    Some(local.id),
                    local.weight_kg,
                    measurement_time(local.date, clock),
                    WEIGHT_EXPORT_SKIPPED,
                )
                .await?;
            }
        }
        skip_actionable_except(conn, None).await?;
        resolve_alert_if_clear(conn).await?;
        return Ok(None);
    }
    let Some(local) = local else {
        return Ok(None);
    };
    let mut outbox = ensure_outbox_row(
        conn,
        local.date,
        Some(local.id),
        local.weight_kg,
        measurement_time(local.date, clock),
        WEIGHT_EXPORT_PENDING,
    )
    .await?;
    normalize_legacy_status(&mut outbox);
    let weight_changed = !same_local_weight(outbox.weight_kg, local.weight_kg);
    outbox.weight_log_id = Some(local.id);
    if weight_changed {
        outbox.weight_kg = local.weight_kg;
        if outbox.status == WEIGHT_EXPORT_UNVERIFIED {
            outbox.attempts = 0;
            outbox.last_attempt_at = None;
            outbox.next_attempt_at = None;
            outbox.last_error = Some(
                "The previous Garmin POST is still unverified; the local correction is waiting \
                 for safe reconciliation"
                    .to_string(),
            );
        } else {
            outbox.status = WEIGHT_EXPORT_PENDING.to_string();
            reset_retry(&mut outbox);
        }
        outbox.exported_at = None;
    } else if matches!(
        outbox.status.as_str(),
        WEIGHT_EXPORT_SKIPPED
            | WEIGHT_EXPORT_DELETED
            | WEIGHT_EXPORT_DELETE_PENDING
            | WEIGHT_EXPORT_DELETE_FAILED
    ) {
        outbox.status = WEIGHT_EXPORT_PENDING.to_string();
        reset_retry(&mut outbox);
    }
    save_outbox(conn, &outbox).await?;
    skip_actionable_except(conn, Some(local.date)).await?;
    resolve_alert_if_clear(conn).await?;
    Ok(Some(outbox))
}

/// Update the local outbox after an active weight is deleted; never networks.
pub async fn handle_active_weight_deleted(
    conn: &mut Conn,
    deleted_id: i64,
    on_date: Date,
    deleted_weight_kg: f64,
    replacement: Option<&WeightLogRow>,
    now: Option<DateTime>,
) -> CoreResult<()> {
    acquire_operation_lock(conn).await?;
    let clock = now.unwrap_or_else(now_local);
    let mut outbox = match get_outbox_by_date(conn, on_date).await? {
        Some(row) => {
            let linked_to_other = match row.weight_log_id {
                None => false,
                Some(id) => id != deleted_id,
            };
            if linked_to_other {
                return Ok(());
            }
            row
        }
        None => {
            if on_date > clock.date() {
                return Ok(());
            }
            let watermark = watermark_date(conn, Some(clock.date())).await?;
            if !is_enabled(conn).await? || watermark.map(|w| on_date < w).unwrap_or(false) {
                return Ok(());
            }
            let replacement_is_eligible = replacement
                .map(|r| ELIGIBLE_SOURCES.contains(&r.source.as_str()))
                .unwrap_or(false);
            let weight_log_id = if replacement_is_eligible {
                replacement.map(|r| r.id)
            } else {
                None
            };
            let weight_kg = match (replacement_is_eligible, replacement) {
                (true, Some(r)) => r.weight_kg,
                _ => deleted_weight_kg,
            };
            let status = if replacement_is_eligible {
                WEIGHT_EXPORT_PENDING
            } else {
                WEIGHT_EXPORT_DELETED
            };
            ensure_outbox_row(
                conn,
                on_date,
                weight_log_id,
                weight_kg,
                measurement_time(on_date, clock),
                status,
            )
            .await?
        }
    };
    normalize_legacy_status(&mut outbox);

    if let Some(replacement) = replacement {
        if ELIGIBLE_SOURCES.contains(&replacement.source.as_str()) {
            let changed = !same_local_weight(outbox.weight_kg, replacement.weight_kg);
            outbox.weight_log_id = Some(replacement.id);
            if changed {
                outbox.weight_kg = replacement.weight_kg;
                if outbox.status == WEIGHT_EXPORT_UNVERIFIED {
                    outbox.attempts = 0;
                    outbox.last_attempt_at = None;
                    outbox.next_attempt_at = None;
                    outbox.last_error = Some(
                        "The previous Garmin POST is still unverified; the replacement weight \
                         is waiting for safe reconciliation"
                            .to_string(),
                    );
                } else {
                    outbox.status = WEIGHT_EXPORT_PENDING.to_string();
                    reset_retry(&mut outbox);
                }
                outbox.exported_at = None;
            } else if matches!(
                outbox.status.as_str(),
                WEIGHT_EXPORT_SKIPPED
                    | WEIGHT_EXPORT_DELETED
                    | WEIGHT_EXPORT_DELETE_PENDING
                    | WEIGHT_EXPORT_DELETE_FAILED
                    | WEIGHT_EXPORT_DELETE_CHECKING
            ) {
                outbox.status = WEIGHT_EXPORT_PENDING.to_string();
                reset_retry(&mut outbox);
            }
            save_outbox(conn, &outbox).await?;
            resolve_alert_if_clear(conn).await?;
            return Ok(());
        }
    }

    outbox.weight_log_id = None;
    if outbox.status == WEIGHT_EXPORT_UNVERIFIED {
        outbox.next_attempt_at = None;
        outbox.last_error = Some(
            "The local weight was deleted while Garmin ownership is still unverified".to_string(),
        );
    } else if outbox.remote_owned && outbox.remote_sample_pk.is_some() {
        outbox.status = WEIGHT_EXPORT_DELETE_PENDING.to_string();
        reset_retry(&mut outbox);
    } else {
        mark_deleted(&mut outbox, clock);
    }
    save_outbox(conn, &outbox).await?;
    resolve_alert_if_clear(conn).await?;
    Ok(())
}

// ── State-machine helpers ────────────────────────────────────────────────────
fn due(row: &GarminWeightExport, now: DateTime, force: bool) -> bool {
    if matches!(
        row.status.as_str(),
        WEIGHT_EXPORT_CHECKING | WEIGHT_EXPORT_DELETE_CHECKING
    ) {
        return row.next_attempt_at.map(|t| t <= now).unwrap_or(true);
    }
    DUE_STATUSES.contains(&row.status.as_str())
        && (force || row.next_attempt_at.map(|t| t <= now).unwrap_or(true))
}

fn begin_attempt(row: &mut GarminWeightExport, now: DateTime) {
    row.attempts += 1;
    row.last_attempt_at = Some(now);
}

fn retry_at(row: &GarminWeightExport, now: DateTime, base_minutes: i64) -> DateTime {
    let exponent = (row.attempts - 1).clamp(0, 5);
    let delay_minutes = (base_minutes * (1i64 << exponent)).min(360);
    now.checked_add(SignedDuration::from_mins(delay_minutes))
        .unwrap_or(now)
}

fn truncate_error(s: &str) -> String {
    s.chars().take(MAX_ERROR_LENGTH).collect()
}

fn mark_issue(
    row: &mut GarminWeightExport,
    status: &str,
    error: &str,
    now: DateTime,
    base_minutes: i64,
) -> String {
    let message = truncate_error(error);
    row.status = status.to_string();
    row.next_attempt_at = Some(retry_at(row, now, base_minutes));
    row.last_error = Some(message.clone());
    message
}

fn mark_sent(
    row: &mut GarminWeightExport,
    now: DateTime,
    sample_pk: &str,
    remote_weight_kg: Option<f64>,
) {
    row.status = WEIGHT_EXPORT_SENT.to_string();
    row.exported_at = Some(now);
    row.attempts = 0;
    row.next_attempt_at = None;
    row.last_error = None;
    row.remote_sample_pk = Some(sample_pk.to_string());
    row.remote_weight_kg = Some(remote_weight_kg.unwrap_or(row.weight_kg));
    row.remote_owned = true;
}

fn mark_matched(row: &mut GarminWeightExport, now: DateTime, remote: &RemoteWeighIn) {
    row.status = WEIGHT_EXPORT_MATCHED.to_string();
    row.exported_at = Some(now);
    row.attempts = 0;
    row.next_attempt_at = None;
    row.last_error = None;
    row.remote_sample_pk = remote.sample_pk.clone();
    row.remote_weight_kg = remote.weight_kg;
    row.remote_owned = false;
    row.dispatch_timestamp_ms = None;
}

fn mark_deleted(row: &mut GarminWeightExport, now: DateTime) {
    row.status = WEIGHT_EXPORT_DELETED.to_string();
    row.exported_at = Some(now);
    row.attempts = 0;
    row.next_attempt_at = None;
    row.last_error = None;
    row.remote_sample_pk = None;
    row.remote_weight_kg = None;
    row.remote_owned = false;
    row.dispatch_timestamp_ms = None;
}

async fn raise_failure_alert(
    conn: &mut Conn,
    row: &GarminWeightExport,
    error: &str,
) -> CoreResult<()> {
    let message_key = match row.status.as_str() {
        WEIGHT_EXPORT_CONFLICT => "alert.garmin_weight_conflict",
        WEIGHT_EXPORT_UNVERIFIED => "alert.garmin_weight_unverified",
        WEIGHT_EXPORT_DELETE_FAILED => "alert.garmin_weight_delete",
        _ => "alert.garmin_weight_export",
    };
    let date = row.date.to_string();
    let message = i18n::t(message_key, &[("date", date), ("error", error.to_string())]);
    alerts_service::raise_alert(
        conn,
        DOMAIN,
        Severity::Warn.as_str(),
        &message,
        ALERT_KEY,
        ALERT_ENTITY,
        false,
    )
    .await?;
    Ok(())
}

fn issue_priority(status: &str) -> i32 {
    match status {
        WEIGHT_EXPORT_DELETE_FAILED => 0,
        WEIGHT_EXPORT_UNVERIFIED => 1,
        WEIGHT_EXPORT_CONFLICT => 2,
        WEIGHT_EXPORT_FAILED => 3,
        _ => 99,
    }
}

async fn resolve_alert_if_clear(conn: &mut Conn) -> CoreResult<()> {
    let rows = conn
        .query_all(
            "SELECT * FROM garmin_weight_exports WHERE status IN (?, ?, ?, ?) \
             ORDER BY date DESC, id DESC",
            vec![
                WEIGHT_EXPORT_FAILED.into(),
                WEIGHT_EXPORT_CONFLICT.into(),
                WEIGHT_EXPORT_UNVERIFIED.into(),
                WEIGHT_EXPORT_DELETE_FAILED.into(),
            ],
        )
        .await?;
    if rows.is_empty() {
        alerts_service::resolve_by_key(conn, ALERT_KEY, ALERT_ENTITY).await?;
        return Ok(());
    }
    let mut issues: Vec<GarminWeightExport> = Vec::with_capacity(rows.len());
    for r in &rows {
        issues.push(GarminWeightExport::from_row(r)?);
    }
    let Some(mut issue) = issues
        .iter()
        .min_by_key(|r| (issue_priority(&r.status), Reverse(r.date), Reverse(r.id)))
        .cloned()
    else {
        return Ok(());
    };
    let last_error_empty = issue
        .last_error
        .as_deref()
        .map(|s| s.is_empty())
        .unwrap_or(true);
    if last_error_empty {
        let default_error = match issue.status.as_str() {
            WEIGHT_EXPORT_DELETE_FAILED => {
                "The Vitals-owned Garmin weight could not be removed safely"
            }
            WEIGHT_EXPORT_UNVERIFIED => "Garmin ownership could not be verified",
            WEIGHT_EXPORT_CONFLICT => "The Garmin day is unsafe to mutate automatically",
            _ => "The Garmin weight operation failed without diagnostic details",
        };
        issue.last_error = Some(default_error.to_string());
        save_outbox(conn, &issue).await?;
    }
    let error = issue.last_error.clone().unwrap_or_default();
    raise_failure_alert(conn, &issue, &error).await?;
    Ok(())
}

async fn fetch_remote(client: &dyn GarminWeightApi, on_date: Date) -> OpResult<Vec<RemoteWeighIn>> {
    match client.fetch_daily_weigh_ins(on_date).await {
        Ok(payload) => validated_remote(&payload),
        Err(e) => Err(OpError::Upstream(garmin_error_text(e))),
    }
}

async fn issue_result(
    conn: &mut Conn,
    row: &mut GarminWeightExport,
    status: &str,
    error: &str,
    now: DateTime,
    base_minutes: i64,
) -> CoreResult<WeightExportResult> {
    let message = mark_issue(row, status, error, now, base_minutes);
    save_outbox(conn, row).await?;
    resolve_alert_if_clear(conn).await?;
    warn!(
        status = %row.status,
        date = %row.date,
        error = %message,
        "Garmin weight operation is not clear"
    );
    Ok(WeightExportResult::issue(&row.status, row.date, message))
}

fn current_result(row: &GarminWeightExport) -> WeightExportResult {
    WeightExportResult::sent_status(&row.status, false, Some(row.date))
}

async fn revalidate_network_attempt(
    conn: &mut Conn,
    row: &mut GarminWeightExport,
    lease: &OperationLease,
    require_enabled: bool,
) -> CoreResult<bool> {
    acquire_operation_lock(conn).await?;
    let fresh = get_outbox_by_id(conn, row.id)
        .await?
        .ok_or_else(|| CoreError::NotFound(format!("garmin_weight_export {}", row.id)))?;
    *row = fresh;
    if require_enabled && !is_enabled(conn).await? {
        return Ok(false);
    }
    Ok(lease_matches(row, lease))
}

async fn revalidate_dispatch_identity(
    conn: &mut Conn,
    row: &mut GarminWeightExport,
    dispatch: &DispatchIdentity,
) -> CoreResult<bool> {
    acquire_operation_lock(conn).await?;
    let fresh = get_outbox_by_id(conn, row.id)
        .await?
        .ok_or_else(|| CoreError::NotFound(format!("garmin_weight_export {}", row.id)))?;
    *row = fresh;
    Ok(dispatch_identity_matches(row, dispatch))
}

async fn finalize_owned_dispatch_locked(
    conn: &mut Conn,
    row: &mut GarminWeightExport,
    sample_pk: &str,
    dispatched_weight: f64,
    now: DateTime,
) -> CoreResult<WeightExportResult> {
    row.remote_sample_pk = Some(sample_pk.to_string());
    row.remote_weight_kg = Some(dispatched_weight);
    row.remote_owned = true;
    if row.weight_log_id.is_none() {
        row.status = WEIGHT_EXPORT_DELETE_PENDING.to_string();
        reset_retry(row);
    } else if !same_local_weight(row.weight_kg, dispatched_weight) {
        row.status = WEIGHT_EXPORT_PENDING.to_string();
        reset_retry(row);
        row.exported_at = None;
    } else {
        mark_sent(row, now, sample_pk, Some(dispatched_weight));
    }
    save_outbox(conn, row).await?;
    resolve_alert_if_clear(conn).await?;
    commit_durable(conn).await?;
    Ok(WeightExportResult::sent_status(
        &row.status,
        row.status == WEIGHT_EXPORT_SENT,
        Some(row.date),
    ))
}

async fn finalize_response_identity(
    conn: &mut Conn,
    row: &mut GarminWeightExport,
    dispatch: &DispatchIdentity,
    sample_pk: &str,
    now: DateTime,
) -> CoreResult<WeightExportResult> {
    acquire_operation_lock(conn).await?;
    let fresh = get_outbox_by_id(conn, row.id)
        .await?
        .ok_or_else(|| CoreError::NotFound(format!("garmin_weight_export {}", row.id)))?;
    *row = fresh;
    if row.remote_owned && row.remote_sample_pk.as_deref() == Some(sample_pk) {
        return Ok(current_result(row));
    }
    if !dispatch_identity_matches(row, dispatch) {
        return Ok(current_result(row));
    }
    finalize_owned_dispatch_locked(conn, row, sample_pk, dispatch.remote_weight_kg, now).await
}

async fn persist_post_intent(
    conn: &mut Conn,
    row: &mut GarminWeightExport,
    lease: &OperationLease,
    require_enabled: bool,
    now: DateTime,
    base_minutes: i64,
) -> OpResult<Option<WeightExportResult>> {
    save_outbox(conn, row).await?;
    if !revalidate_network_attempt(conn, row, lease, require_enabled).await? {
        return Ok(Some(current_result(row)));
    }
    if row.weight_log_id.is_none() {
        if row.remote_owned && row.remote_sample_pk.is_some() {
            row.status = WEIGHT_EXPORT_DELETE_PENDING.to_string();
            reset_retry(row);
        } else if row.status != WEIGHT_EXPORT_UNVERIFIED {
            mark_deleted(row, now);
        }
        save_outbox(conn, row).await?;
        resolve_alert_if_clear(conn).await?;
        return Ok(Some(WeightExportResult::sent_status(
            &row.status,
            false,
            Some(row.date),
        )));
    }
    let watermark = watermark_date(conn, Some(now.date())).await?;
    if let Some(watermark) = watermark {
        if row.date < watermark {
            row.status = WEIGHT_EXPORT_SKIPPED.to_string();
            reset_retry(row);
            save_outbox(conn, row).await?;
            resolve_alert_if_clear(conn).await?;
            return Ok(Some(WeightExportResult::sent_status(
                &row.status,
                false,
                Some(row.date),
            )));
        }
    }
    if row.status != WEIGHT_EXPORT_CHECKING {
        return Ok(Some(WeightExportResult::sent_status(
            &row.status,
            false,
            Some(row.date),
        )));
    }
    stamp_dispatch_timestamp(row);
    row.dispatch_timestamp_ms = Some(dispatch_timestamp_ms(row.measured_at));
    row.status = WEIGHT_EXPORT_UNVERIFIED.to_string();
    row.remote_sample_pk = None;
    row.remote_weight_kg = Some(row.weight_kg);
    row.remote_owned = false;
    row.last_error = Some(
        "Garmin POST dispatch was recorded before the request; its outcome must be verified \
         without a duplicate retry"
            .to_string(),
    );
    row.next_attempt_at = Some(retry_at(row, now, base_minutes));
    save_outbox(conn, row).await?;
    resolve_alert_if_clear(conn).await?;
    commit_durable(conn).await?;
    Ok(None)
}

/// Connection handle that can either borrow a caller-owned `Conn` or lazily
/// acquire/release pooled connections around network calls so HTTP requests
/// never pin a database connection.
enum DbSlot<'a> {
    Borrowed(&'a mut Conn),
    Pooled { db: &'a Db, held: Option<Conn> },
}

impl DbSlot<'_> {
    async fn conn(&mut self) -> CoreResult<&mut Conn> {
        match self {
            DbSlot::Borrowed(c) => Ok(*c),
            DbSlot::Pooled { db, held } => {
                if held.is_none() {
                    *held = Some(db.acquire().await?);
                }
                Ok(held.as_mut().expect("connection just acquired"))
            }
        }
    }

    fn release(&mut self) {
        if let DbSlot::Pooled { held, .. } = self {
            *held = None;
        }
    }
}

async fn post_weight(
    slot: &mut DbSlot<'_>,
    client: &dyn GarminWeightApi,
    row: &mut GarminWeightExport,
    lease: &OperationLease,
    require_enabled: bool,
    now: DateTime,
    base_minutes: i64,
) -> OpResult<WeightExportResult> {
    if let Some(aborted) = persist_post_intent(
        slot.conn().await?,
        row,
        lease,
        require_enabled,
        now,
        base_minutes,
    )
    .await?
    {
        return Ok(aborted);
    }
    let dispatch = dispatch_identity(row).ok_or_else(|| {
        OpError::Db(CoreError::Internal(
            "Garmin POST dispatch marker has no attempted weight".to_string(),
        ))
    })?;
    slot.release();
    let response = match client
        .add_weigh_in(dispatch.remote_weight_kg, dispatch.measured_at)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let err_text = garmin_error_text(e);
            let conn = slot.conn().await?;
            if !revalidate_dispatch_identity(conn, row, &dispatch).await? {
                return Ok(current_result(row));
            }
            return issue_result(
                conn,
                row,
                WEIGHT_EXPORT_UNVERIFIED,
                &err_text,
                now,
                base_minutes,
            )
            .await
            .map_err(OpError::from);
        }
    };
    let conn = slot.conn().await?;
    if let Some(response_pk) = response_sample_pk(&response) {
        return finalize_response_identity(conn, row, &dispatch, &response_pk, now)
            .await
            .map_err(OpError::from);
    }
    if !revalidate_dispatch_identity(conn, row, &dispatch).await? {
        return Ok(current_result(row));
    }
    commit_durable(conn).await?;
    slot.release();
    let post_remote = match fetch_remote(client, row.date).await {
        Ok(r) => r,
        Err(err) => {
            warn!("Garmin weight POST succeeded but read-back failed");
            let err_text = match err {
                OpError::Conflict(m) => format!("GarminWeightConflict: {m}"),
                OpError::Upstream(m) => m,
                OpError::Db(e) => return Err(OpError::Db(e)),
            };
            let conn = slot.conn().await?;
            if !revalidate_dispatch_identity(conn, row, &dispatch).await? {
                return Ok(current_result(row));
            }
            return issue_result(
                conn,
                row,
                WEIGHT_EXPORT_UNVERIFIED,
                &err_text,
                now,
                base_minutes,
            )
            .await
            .map_err(OpError::from);
        }
    };
    let conn = slot.conn().await?;
    if !revalidate_dispatch_identity(conn, row, &dispatch).await? {
        return Ok(current_result(row));
    }
    if let Some(exact) = exact_dispatch_match(row, &post_remote) {
        let pk = exact.sample_pk.clone().ok_or_else(|| {
            OpError::Db(CoreError::Internal(
                "exact match missing samplePk".to_string(),
            ))
        })?;
        return finalize_owned_dispatch_locked(conn, row, &pk, dispatch.remote_weight_kg, now)
            .await
            .map_err(OpError::from);
    }
    let err_text = format!(
        "Garmin accepted the weight but did not return its identity; read-back found {} record(s), which cannot prove ownership",
        post_remote.len()
    );
    issue_result(
        conn,
        row,
        WEIGHT_EXPORT_UNVERIFIED,
        &err_text,
        now,
        base_minutes,
    )
    .await
    .map_err(OpError::from)
}

#[allow(clippy::too_many_arguments)]
async fn process_remote_export(
    slot: &mut DbSlot<'_>,
    client: &dyn GarminWeightApi,
    row: &mut GarminWeightExport,
    remote: &[RemoteWeighIn],
    lease: &OperationLease,
    require_enabled: bool,
    now: DateTime,
    base_minutes: i64,
) -> OpResult<WeightExportResult> {
    if row.remote_owned {
        if let Some(sample_pk_owned) = row.remote_sample_pk.clone() {
            let owned = remote
                .iter()
                .find(|item| item.sample_pk.as_deref() == Some(sample_pk_owned.as_str()));
            let foreign: Vec<&RemoteWeighIn> = remote
                .iter()
                .filter(|item| item.sample_pk.as_deref() != Some(sample_pk_owned.as_str()))
                .collect();
            if owned.is_some() && !foreign.is_empty() {
                let conn = slot.conn().await?;
                return issue_result(
                    conn,
                    row,
                    WEIGHT_EXPORT_CONFLICT,
                    "Garmin has another weigh-in next to the Vitals-owned record",
                    now,
                    base_minutes,
                )
                .await
                .map_err(OpError::from);
            }
            if let Some(owned) = owned {
                if let Some(owned_weight) = owned.weight_kg {
                    if same_local_weight(owned_weight, row.weight_kg) {
                        let conn = slot.conn().await?;
                        mark_sent(row, now, &sample_pk_owned, owned.weight_kg);
                        save_outbox(conn, row).await?;
                        resolve_alert_if_clear(conn).await?;
                        return Ok(WeightExportResult::sent_status(
                            &row.status,
                            false,
                            Some(row.date),
                        ));
                    }
                }
                // Delete only the exact object we own. A subsequent GET must
                // prove the day empty before a corrected value may be posted.
                commit_durable(slot.conn().await?).await?;
                slot.release();
                if let Err(e) = client.delete_weigh_in(&sample_pk_owned, row.date).await {
                    return Err(OpError::Upstream(garmin_error_text(e)));
                }
                let after_delete = fetch_remote(client, row.date).await?;
                let conn = slot.conn().await?;
                if !revalidate_network_attempt(conn, row, lease, require_enabled).await? {
                    return Ok(current_result(row));
                }
                if after_delete
                    .iter()
                    .any(|item| item.sample_pk.as_deref() == Some(sample_pk_owned.as_str()))
                {
                    return Err(OpError::Upstream(
                        "RuntimeError: Garmin did not confirm deletion of the owned weigh-in"
                            .to_string(),
                    ));
                }
                row.remote_sample_pk = None;
                row.remote_weight_kg = None;
                row.remote_owned = false;
                save_outbox(conn, row).await?;
                if !after_delete.is_empty() {
                    return issue_result(
                        conn,
                        row,
                        WEIGHT_EXPORT_CONFLICT,
                        "Garmin has an external weigh-in on the correction date",
                        now,
                        base_minutes,
                    )
                    .await
                    .map_err(OpError::from);
                }
                let new_lease = lease_for(row);
                return post_weight(
                    slot,
                    client,
                    row,
                    &new_lease,
                    require_enabled,
                    now,
                    base_minutes,
                )
                .await;
            }
            // The owned object was removed outside Vitals. Its absence is safe;
            // any remaining record is external and must pass conservative rules.
            let conn = slot.conn().await?;
            row.remote_sample_pk = None;
            row.remote_weight_kg = None;
            row.remote_owned = false;
            save_outbox(conn, row).await?;
        }
    }

    if remote.is_empty() {
        let new_lease = lease_for(row);
        return post_weight(
            slot,
            client,
            row,
            &new_lease,
            require_enabled,
            now,
            base_minutes,
        )
        .await;
    }
    let conn = slot.conn().await?;
    if remote.len() == 1
        && remote[0]
            .weight_kg
            .map(|w| same_weight(Some(w), Some(row.weight_kg)))
            .unwrap_or(false)
    {
        mark_matched(row, now, &remote[0]);
        save_outbox(conn, row).await?;
        resolve_alert_if_clear(conn).await?;
        return Ok(WeightExportResult::sent_status(
            &row.status,
            false,
            Some(row.date),
        ));
    }
    issue_result(
        conn,
        row,
        WEIGHT_EXPORT_CONFLICT,
        "Garmin already has a different or multiple weigh-in for this date",
        now,
        base_minutes,
    )
    .await
    .map_err(OpError::from)
}

#[allow(clippy::too_many_arguments)]
async fn process_unverified(
    slot: &mut DbSlot<'_>,
    client: &dyn GarminWeightApi,
    row: &mut GarminWeightExport,
    remote: &[RemoteWeighIn],
    lease: &OperationLease,
    require_enabled: bool,
    now: DateTime,
    base_minutes: i64,
) -> OpResult<WeightExportResult> {
    if row.remote_owned && row.remote_sample_pk.is_some() {
        return process_remote_export(
            slot,
            client,
            row,
            remote,
            lease,
            require_enabled,
            now,
            base_minutes,
        )
        .await;
    }
    let conn = slot.conn().await?;
    let attempted_weight = row.remote_weight_kg;
    let matches: Vec<&RemoteWeighIn> = remote
        .iter()
        .filter(|item| same_weight(item.weight_kg, attempted_weight))
        .collect();
    if matches.is_empty() {
        let error = if row.weight_log_id.is_none() {
            "The deleted local weight may still appear in Garmin; cleanup remains unverified"
                .to_string()
        } else {
            "The previous POST is still unverified; duplicate retry is blocked".to_string()
        };
        return issue_result(
            conn,
            row,
            WEIGHT_EXPORT_UNVERIFIED,
            &error,
            now,
            base_minutes,
        )
        .await
        .map_err(OpError::from);
    }
    let error = if remote.len() == 1 && matches.len() == 1 {
        "A matching Garmin record is visible, but the POST response did not identify it; \
         Vitals cannot claim or delete that sample safely"
            .to_string()
    } else {
        "The previous POST cannot be identified among Garmin records".to_string()
    };
    issue_result(
        conn,
        row,
        WEIGHT_EXPORT_UNVERIFIED,
        &error,
        now,
        base_minutes,
    )
    .await
    .map_err(OpError::from)
}

#[allow(clippy::too_many_arguments)]
async fn process_delete(
    slot: &mut DbSlot<'_>,
    client: &dyn GarminWeightApi,
    row: &mut GarminWeightExport,
    remote: &[RemoteWeighIn],
    lease: &OperationLease,
    require_enabled: bool,
    now: DateTime,
    base_minutes: i64,
) -> OpResult<WeightExportResult> {
    let sample_pk = if row.remote_owned {
        row.remote_sample_pk.clone()
    } else {
        None
    };
    let Some(sample_pk) = sample_pk else {
        let conn = slot.conn().await?;
        return issue_result(
            conn,
            row,
            WEIGHT_EXPORT_DELETE_FAILED,
            "Vitals has no verified ownership token for Garmin deletion",
            now,
            base_minutes,
        )
        .await
        .map_err(OpError::from);
    };
    if !remote
        .iter()
        .any(|item| item.sample_pk.as_deref() == Some(sample_pk.as_str()))
    {
        let conn = slot.conn().await?;
        mark_deleted(row, now);
        save_outbox(conn, row).await?;
        resolve_alert_if_clear(conn).await?;
        return Ok(WeightExportResult::sent_status(
            &row.status,
            false,
            Some(row.date),
        ));
    }
    commit_durable(slot.conn().await?).await?;
    slot.release();
    if let Err(e) = client.delete_weigh_in(&sample_pk, row.date).await {
        return Err(OpError::Upstream(garmin_error_text(e)));
    }
    let after_delete = fetch_remote(client, row.date).await?;
    let conn = slot.conn().await?;
    if !revalidate_network_attempt(conn, row, lease, require_enabled).await? {
        return Ok(current_result(row));
    }
    if after_delete
        .iter()
        .any(|item| item.sample_pk.as_deref() == Some(sample_pk.as_str()))
    {
        return Err(OpError::Upstream(
            "RuntimeError: Garmin did not confirm deletion of the owned weigh-in".to_string(),
        ));
    }
    mark_deleted(row, now);
    save_outbox(conn, row).await?;
    resolve_alert_if_clear(conn).await?;
    Ok(WeightExportResult::sent_status(
        &row.status,
        false,
        Some(row.date),
    ))
}

async fn next_protected_operation(
    conn: &mut Conn,
    now: DateTime,
    force: bool,
) -> CoreResult<Option<GarminWeightExport>> {
    let rows = conn
        .query_all(
            "SELECT * FROM garmin_weight_exports WHERE status IN (?, ?, ?, ?)",
            vec![
                WEIGHT_EXPORT_DELETE_PENDING.into(),
                WEIGHT_EXPORT_DELETE_FAILED.into(),
                WEIGHT_EXPORT_DELETE_CHECKING.into(),
                WEIGHT_EXPORT_UNVERIFIED.into(),
            ],
        )
        .await?;
    let mut candidates: Vec<GarminWeightExport> = Vec::new();
    for r in rows {
        let row = GarminWeightExport::from_row(&r)?;
        if due(&row, now, force) {
            candidates.push(row);
        }
    }
    let priority = |status: &str| match status {
        WEIGHT_EXPORT_DELETE_FAILED => 0,
        WEIGHT_EXPORT_DELETE_PENDING => 1,
        WEIGHT_EXPORT_DELETE_CHECKING => 2,
        WEIGHT_EXPORT_UNVERIFIED => 3,
        _ => 99,
    };
    Ok(candidates
        .into_iter()
        .min_by_key(|row| (priority(&row.status), row.date, row.id)))
}

// ── Public export entry point ────────────────────────────────────────────────
/// Reconcile and send at most one weight using a caller-owned connection.
pub async fn export_latest(
    conn: &mut Conn,
    client: &dyn GarminWeightApi,
    now: Option<DateTime>,
    force: bool,
    require_enabled: bool,
) -> CoreResult<WeightExportResult> {
    let mut slot = DbSlot::Borrowed(conn);
    export_latest_slot(&mut slot, client, now, force, require_enabled).await
}

async fn export_latest_slot(
    slot: &mut DbSlot<'_>,
    client: &dyn GarminWeightApi,
    now: Option<DateTime>,
    force: bool,
    require_enabled: bool,
) -> CoreResult<WeightExportResult> {
    let clock = now.unwrap_or_else(now_local);
    let (mut row, base_minutes) = {
        let conn = slot.conn().await?;
        acquire_operation_lock(conn).await?;
        if require_enabled && !is_enabled(conn).await? {
            return Ok(WeightExportResult::status("disabled"));
        }
        let prefs = vitals_settings::prefs::get_prefs(conn).await?;
        let base_minutes = prefs_get_i64(&prefs, "garmin_weight_export_minutes", 15);
        let max_age_days = prefs_get_i64(&prefs, "garmin_weight_max_age_days", 30);
        let projected = reconcile_latest(conn, Some(clock), Some(max_age_days)).await?;
        let mut row = match next_protected_operation(conn, clock, force).await? {
            Some(r) => r,
            None => match projected {
                Some(r) => r,
                None => {
                    resolve_alert_if_clear(conn).await?;
                    return Ok(WeightExportResult::status("empty"));
                }
            },
        };
        row = get_outbox_by_id(conn, row.id)
            .await?
            .ok_or_else(|| CoreError::NotFound(format!("garmin_weight_export {}", row.id)))?;
        if !due(&row, clock, force) {
            if matches!(
                row.status.as_str(),
                WEIGHT_EXPORT_SENT | WEIGHT_EXPORT_MATCHED
            ) {
                resolve_alert_if_clear(conn).await?;
            }
            return Ok(WeightExportResult::sent_status(
                &row.status,
                false,
                Some(row.date),
            ));
        }

        let operation_status = row.status.clone();
        begin_attempt(&mut row, clock);
        if DELETE_STATUSES.contains(&operation_status.as_str()) {
            row.status = WEIGHT_EXPORT_DELETE_CHECKING.to_string();
            row.next_attempt_at = Some(
                clock
                    .checked_add(SignedDuration::from_secs(OPERATION_LOCK_TTL_SECONDS as i64))
                    .unwrap_or(clock),
            );
        } else if SUPERSEDEABLE_STATUSES.contains(&operation_status.as_str()) {
            row.status = WEIGHT_EXPORT_CHECKING.to_string();
            row.next_attempt_at = Some(
                clock
                    .checked_add(SignedDuration::from_secs(OPERATION_LOCK_TTL_SECONDS as i64))
                    .unwrap_or(clock),
            );
        }
        save_outbox(conn, &row).await?;
        commit_durable(conn).await?;
        (row, base_minutes)
    };
    let lease = lease_for(&row);
    slot.release();

    let outcome: OpResult<WeightExportResult> = async {
        let remote = fetch_remote(client, row.date).await?;
        let conn = slot.conn().await?;
        if lease.status == WEIGHT_EXPORT_UNVERIFIED {
            let dispatch = match (lease.remote_weight_kg, lease.dispatch_timestamp_ms) {
                (Some(w), Some(ts)) => Some(DispatchIdentity {
                    row_id: lease.row_id,
                    measured_at: lease.measured_at,
                    dispatch_timestamp_ms: ts,
                    remote_weight_kg: w,
                }),
                _ => None,
            };
            if let Some(dispatch) = dispatch {
                if !revalidate_dispatch_identity(conn, &mut row, &dispatch)
                    .await
                    .map_err(OpError::from)?
                {
                    return Ok(current_result(&row));
                }
                if let Some(exact) = exact_dispatch_match(&row, &remote) {
                    let pk = exact.sample_pk.clone().ok_or_else(|| {
                        OpError::Db(CoreError::Internal(
                            "exact match missing samplePk".to_string(),
                        ))
                    })?;
                    return finalize_owned_dispatch_locked(
                        conn,
                        &mut row,
                        &pk,
                        dispatch.remote_weight_kg,
                        clock,
                    )
                    .await
                    .map_err(OpError::from);
                }
                if (require_enabled && !is_enabled(conn).await.map_err(OpError::from)?)
                    || !lease_matches(&row, &lease)
                {
                    return Ok(current_result(&row));
                }
            } else if !revalidate_network_attempt(conn, &mut row, &lease, require_enabled)
                .await
                .map_err(OpError::from)?
            {
                return Ok(current_result(&row));
            }
        } else if !revalidate_network_attempt(conn, &mut row, &lease, require_enabled)
            .await
            .map_err(OpError::from)?
        {
            return Ok(current_result(&row));
        }
        if lease.status == WEIGHT_EXPORT_DELETE_CHECKING {
            return process_delete(
                slot,
                client,
                &mut row,
                &remote,
                &lease,
                require_enabled,
                clock,
                base_minutes,
            )
            .await;
        }
        if lease.status == WEIGHT_EXPORT_UNVERIFIED {
            return process_unverified(
                slot,
                client,
                &mut row,
                &remote,
                &lease,
                require_enabled,
                clock,
                base_minutes,
            )
            .await;
        }
        process_remote_export(
            slot,
            client,
            &mut row,
            &remote,
            &lease,
            require_enabled,
            clock,
            base_minutes,
        )
        .await
    }
    .await;

    match outcome {
        Ok(res) => Ok(res),
        Err(OpError::Db(e)) => Err(e),
        Err(OpError::Conflict(msg)) => {
            let conn = slot.conn().await?;
            if !revalidate_network_attempt(conn, &mut row, &lease, require_enabled).await? {
                return Ok(current_result(&row));
            }
            let status = if lease.status == WEIGHT_EXPORT_DELETE_CHECKING {
                WEIGHT_EXPORT_DELETE_FAILED
            } else if lease.status == WEIGHT_EXPORT_UNVERIFIED {
                WEIGHT_EXPORT_UNVERIFIED
            } else {
                WEIGHT_EXPORT_CONFLICT
            };
            let err_text = format!("GarminWeightConflict: {msg}");
            issue_result(conn, &mut row, status, &err_text, clock, base_minutes).await
        }
        Err(OpError::Upstream(msg)) => {
            let conn = slot.conn().await?;
            if !revalidate_network_attempt(conn, &mut row, &lease, require_enabled).await? {
                return Ok(current_result(&row));
            }
            let status = if lease.status == WEIGHT_EXPORT_DELETE_CHECKING {
                WEIGHT_EXPORT_DELETE_FAILED
            } else if lease.status == WEIGHT_EXPORT_UNVERIFIED {
                WEIGHT_EXPORT_UNVERIFIED
            } else {
                WEIGHT_EXPORT_FAILED
            };
            issue_result(conn, &mut row, status, &msg, clock, base_minutes).await
        }
    }
}

/// Small settings-card projection, prioritising unresolved safety states.
pub async fn get_status(conn: &mut Conn) -> CoreResult<WeightExportStatusView> {
    let enabled = is_enabled(conn).await?;
    let raw = conn
        .query_one(
            "SELECT * FROM garmin_weight_exports \
             ORDER BY CASE status \
                 WHEN ? THEN 0 \
                 WHEN ? THEN 1 \
                 WHEN ? THEN 2 \
                 WHEN ? THEN 3 \
                 WHEN ? THEN 4 \
                 WHEN ? THEN 5 \
                 WHEN ? THEN 6 \
                 WHEN ? THEN 7 \
                 ELSE 10 \
             END, date DESC, id DESC LIMIT 1",
            vec![
                WEIGHT_EXPORT_DELETE_FAILED.into(),
                WEIGHT_EXPORT_UNVERIFIED.into(),
                WEIGHT_EXPORT_CONFLICT.into(),
                WEIGHT_EXPORT_FAILED.into(),
                WEIGHT_EXPORT_DELETE_PENDING.into(),
                WEIGHT_EXPORT_DELETE_CHECKING.into(),
                WEIGHT_EXPORT_CHECKING.into(),
                WEIGHT_EXPORT_PENDING.into(),
            ],
        )
        .await?;
    let row = raw.as_ref().map(GarminWeightExport::from_row).transpose()?;
    Ok(WeightExportStatusView {
        enabled,
        status: row.as_ref().map(|r| r.status.clone()),
        date: row.as_ref().map(|r| r.date),
        weight_kg: row.as_ref().map(|r| r.weight_kg),
        exported_at: row.as_ref().and_then(|r| r.exported_at),
        next_attempt_at: row.as_ref().and_then(|r| r.next_attempt_at),
        last_error: row.as_ref().and_then(|r| r.last_error.clone()),
    })
}

/// Explicit user-triggered reconciliation. The caller owns the commit.
pub async fn send_now(
    conn: &mut Conn,
    redis: Option<&RedisHandle>,
    client: &dyn GarminWeightApi,
) -> CoreResult<WeightExportResult> {
    send_now_at(conn, redis, client, None).await
}

/// `send_now` with an injectable wall clock (tests/frozen-time callers).
pub async fn send_now_at(
    conn: &mut Conn,
    redis: Option<&RedisHandle>,
    client: &dyn GarminWeightApi,
    now: Option<DateTime>,
) -> CoreResult<WeightExportResult> {
    if !is_enabled(conn).await? {
        return Ok(WeightExportResult::status("disabled"));
    }
    if !client.is_configured() {
        return Ok(WeightExportResult::status("unconfigured"));
    }
    let result: CoreResult<WeightExportResult> = if let Some(redis) = redis {
        let lock = redis_lock::acquire(
            Some(redis),
            "garmin_weight_export",
            OPERATION_LOCK_TTL_SECONDS,
        )
        .await;
        if let Some(err) = lock.error() {
            Err(CoreError::Internal(format!(
                "Garmin weight export lock error: {err}"
            )))
        } else if !lock.acquired() {
            Ok(WeightExportResult::status("busy"))
        } else {
            let result = export_latest(conn, client, now, true, true).await;
            lock.release().await;
            result
        }
    } else {
        export_latest(conn, client, now, true, true).await
    };
    // Surface token-store failures even when the export itself failed.
    refresh_token_cache_alert(conn, client, false).await?;
    result
}

/// Scheduled entry point; no network while opt-in is off or unconfigured.
pub async fn export_job(
    db: &Db,
    redis: Option<&RedisHandle>,
    client: &dyn GarminWeightApi,
) -> CoreResult<()> {
    let lang = {
        let mut conn = db.acquire().await?;
        if !is_enabled(&mut conn).await? {
            return Ok(());
        }
        vitals_settings::language_service::get_language(&mut conn, redis).await
    };
    if !client.is_configured() {
        return Ok(());
    }
    i18n::with_lang(lang, async {
        let mut slot = DbSlot::Pooled { db, held: None };
        let result = export_latest_slot(&mut slot, client, None, false, true).await;
        let conn = slot.conn().await?;
        refresh_token_cache_alert(conn, client, false).await?;
        finish_export_job(result, || commit_durable(conn)).await
    })
    .await
}

/// Factory-based job variant: the client is constructed only after the opt-in
/// check passes and releases the DB connection before network calls.
pub async fn export_job_with_factory<F>(
    db: &Db,
    redis: Option<&RedisHandle>,
    make_client: F,
) -> CoreResult<()>
where
    F: FnOnce() -> Box<dyn GarminWeightApi>,
{
    let lang = {
        let mut conn = db.acquire().await?;
        if !is_enabled(&mut conn).await? {
            return Ok(());
        }
        vitals_settings::language_service::get_language(&mut conn, redis).await
    };
    let client = make_client();
    if !client.is_configured() {
        return Ok(());
    }
    i18n::with_lang(lang, async {
        let mut slot = DbSlot::Pooled { db, held: None };
        let result = export_latest_slot(&mut slot, client.as_ref(), None, false, true).await;
        let conn = slot.conn().await?;
        refresh_token_cache_alert(conn, client.as_ref(), false).await?;
        finish_export_job(result, || commit_durable(conn)).await
    })
    .await
}

/// Commit the outbox/alert changes and propagate a commit failure instead of
/// reporting a successful job whose durable state was never saved. An export
/// error is still returned after a successful commit.
pub(crate) async fn finish_export_job<F, Fut>(
    result: CoreResult<WeightExportResult>,
    commit: F,
) -> CoreResult<()>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = CoreResult<()>>,
{
    commit().await?;
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn export_job_propagates_commit_failure() {
        let err = finish_export_job(Ok(WeightExportResult::status("empty")), || async {
            Err(CoreError::Db("commit failed: disk full".to_string()))
        })
        .await
        .expect_err("commit failure must fail the job, not report success");
        assert!(err.to_string().contains("commit failed"), "{err}");

        // A successful commit still surfaces the underlying export error.
        let export_err: CoreResult<WeightExportResult> =
            Err(CoreError::Internal("export failed".to_string()));
        let err = finish_export_job(export_err, || async { Ok(()) })
            .await
            .expect_err("export error must still be returned");
        assert!(err.to_string().contains("export failed"), "{err}");

        finish_export_job(Ok(WeightExportResult::status("empty")), || async { Ok(()) })
            .await
            .expect("success");
    }
}
