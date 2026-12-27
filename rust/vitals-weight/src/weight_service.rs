//! Weight & body-composition service, ported from
//! `vitals/services/weight_service.py`.
//!
//! Business rules live here:
//!   * one active weight per date; manual/mcp/body_scan outrank passive
//!     devices (Garmin), with superseded rows kept in the data lake;
//!   * Navy body-fat % + LBM derived on measurement writes;
//!   * noise ranges excluded from the moving average / trend / projection;
//!   * the daily-nag noisy-period info alert;
//!   * chart-series and dashboard payload assembly.

use crate::body_scan_service;
use crate::util::{
    date_str, format_g, format_message_g, json_f64, opt_date_str, parse_date_safe, round_to,
};
use async_trait::async_trait;
use jiff::civil::{Date, DateTime};
use jiff::ToSpan;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};
use vitals_core::alerts_service;
use vitals_core::analytics::{
    exclude_ranges, fit_trend_windowed, lean_body_mass_kg, navy_body_fat_pct, project_from_level,
    rolling_mean_by_date, DateRange, Point, Trend,
};
use vitals_core::body_metrics;
use vitals_core::conflict_engine;
use vitals_core::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use vitals_core::enums::{Domain, Severity, Source};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::i18n;
use vitals_core::params;
use vitals_core::runtime_settings;
use vitals_core::timeutils::{db_now, today_local};

pub const DOMAIN: &str = "weight";
pub const NOISE_ALERT_KEY: &str = "weight.noisy_period_active";

/// The trend slope everywhere (chart, Today, brief, digest, nav, MCP, goal ETA)
/// is a least-squares fit over this many days ending at the last clean weigh-in.
pub const TREND_WINDOW_DAYS: i64 = 28;

pub const REJECTED_IMPORTS_SETTING: &str = "weight.rejected_imports";
const REJECTED_KEEP_DAYS: i64 = 400;
const REJECTED_TOLERANCE_KG: f64 = 0.05;

pub const WEIGHT_KG_RANGE: (f64, f64) = (20.0, 400.0);
pub const CIRCUMFERENCE_CM_RANGE: (f64, f64) = (10.0, 300.0);

/// Same transaction-scoped PostgreSQL advisory lock id used by the Garmin
/// weight-export outbox (`0x564954414C535747` = "VITALSWG").
const GARMIN_OUTBOX_LOCK_ID: i64 = 0x5649_5441_4C53_5747;

// ── Row structs ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WeightLog {
    pub id: i64,
    pub weight_kg: f64,
    pub raw_payload_id: Option<i64>,
    pub note: Option<String>,
    pub superseded: bool,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BodyMeasurement {
    pub id: i64,
    pub neck_cm: Option<f64>,
    pub waist_cm: Option<f64>,
    pub hips_cm: Option<f64>,
    pub body_fat_pct: Option<f64>,
    pub lbm_kg: Option<f64>,
    pub note: Option<String>,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NoiseMarker {
    pub id: i64,
    pub domain: String,
    pub source: String,
    pub start_date: Date,
    pub end_date: Option<Date>,
    pub reason: String,
    pub direction: Option<String>,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProgressPhoto {
    pub id: i64,
    pub file_key: String,
    pub note: Option<String>,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub created_at: Option<DateTime>,
    pub updated_at: Option<DateTime>,
}

fn weight_log_from_row(row: &DbRow) -> CoreResult<WeightLog> {
    Ok(WeightLog {
        id: row
            .opt_int("id")
            .ok_or_else(|| CoreError::Db("weight_logs.id missing".to_string()))?,
        weight_kg: row
            .float("weight_kg")
            .ok_or_else(|| CoreError::Db("weight_logs.weight_kg missing".to_string()))?,
        raw_payload_id: row.opt_int("raw_payload_id"),
        note: row.opt_str("note"),
        superseded: row.opt_bool("superseded").unwrap_or(false),
        date: row
            .opt_date("date")
            .ok_or_else(|| CoreError::Db("weight_logs.date missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

fn body_measurement_from_row(row: &DbRow) -> CoreResult<BodyMeasurement> {
    Ok(BodyMeasurement {
        id: row
            .opt_int("id")
            .ok_or_else(|| CoreError::Db("body_measurements.id missing".to_string()))?,
        neck_cm: row.opt_float("neck_cm"),
        waist_cm: row.opt_float("waist_cm"),
        hips_cm: row.opt_float("hips_cm"),
        body_fat_pct: row.opt_float("body_fat_pct"),
        lbm_kg: row.opt_float("lbm_kg"),
        note: row.opt_str("note"),
        date: row
            .opt_date("date")
            .ok_or_else(|| CoreError::Db("body_measurements.date missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

fn noise_marker_from_row(row: &DbRow) -> CoreResult<NoiseMarker> {
    Ok(NoiseMarker {
        id: row
            .opt_int("id")
            .ok_or_else(|| CoreError::Db("noise_markers.id missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        start_date: row
            .opt_date("start_date")
            .ok_or_else(|| CoreError::Db("noise_markers.start_date missing".to_string()))?,
        end_date: row.opt_date("end_date"),
        reason: row
            .str("reason")
            .ok_or_else(|| CoreError::Db("noise_markers.reason missing".to_string()))?,
        direction: row.opt_str("direction"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

fn progress_photo_from_row(row: &DbRow) -> CoreResult<ProgressPhoto> {
    Ok(ProgressPhoto {
        id: row
            .opt_int("id")
            .ok_or_else(|| CoreError::Db("progress_photos.id missing".to_string()))?,
        file_key: row
            .str("file_key")
            .ok_or_else(|| CoreError::Db("progress_photos.file_key missing".to_string()))?,
        note: row.opt_str("note"),
        date: row
            .opt_date("date")
            .ok_or_else(|| CoreError::Db("progress_photos.date missing".to_string()))?,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row.str("source").unwrap_or_else(|| "manual".to_string()),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

// ── Config helpers ────────────────────────────────────────────────────────────

/// `(height_cm, sex)` for the Navy formula, read fresh on every call so a
/// height or sex saved from Settings lands without a restart.
pub fn body_config() -> (f64, String) {
    let height_cm = runtime_settings::env("VITALS_HEIGHT_CM")
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .unwrap_or(190.0);
    let sex_raw = runtime_settings::env("VITALS_SEX").unwrap_or_else(|| "male".to_string());
    let sex = sex_raw.trim().to_ascii_lowercase();
    let sex = if sex == "female" { "female" } else { "male" }.to_string();
    (height_cm, sex)
}

/// Resolved body-fat percentage reading with its measurement date and method.
#[derive(Debug, Clone, PartialEq)]
pub struct BodyFatReading {
    pub pct: f64,
    pub date: Date,
    /// `"bia"` (scan) or `"navy"` (tape-formula estimate).
    pub method: &'static str,
    /// Display label (scan device name / `"InBody"`, or `"Navy"`).
    pub source_label: String,
}

/// Primary and optional secondary body-fat readings for consistent display
/// across Weight, Measures, goals, and reports.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BodyFatPair {
    pub primary: Option<BodyFatReading>,
    pub secondary: Option<BodyFatReading>,
}

/// The `VITALS_BODY_FAT_SOURCE` preference (`bia` | `navy` | `latest`),
/// defaulting to `bia` (latest scan first, falling back to Navy).
pub fn body_fat_source_setting() -> String {
    let raw = runtime_settings::env("VITALS_BODY_FAT_SOURCE")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if matches!(raw.as_str(), "latest" | "navy" | "bia") {
        raw
    } else {
        "bia".to_string()
    }
}

/// Choose primary and secondary body-fat readings from scans (newest first)
/// and tape measurements (ascending by date) according to `pref`.
pub fn resolve_body_fat(
    scans: &[body_scan_service::BodyScan],
    measurements: &[BodyMeasurement],
    pref: &str,
) -> BodyFatPair {
    let bia = scans.iter().find_map(|s| {
        let values = scan_metrics_as_values(&s.metrics);
        let pct = body_metrics::body_fat_pct_from_scan(&values)?;
        Some(BodyFatReading {
            pct,
            date: s.date,
            method: "bia",
            source_label: s
                .device
                .clone()
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "InBody".to_string()),
        })
    });
    let navy = measurements.iter().rev().find_map(|m| {
        let pct = m.body_fat_pct?;
        Some(BodyFatReading {
            pct,
            date: m.date,
            method: "navy",
            source_label: "Navy".to_string(),
        })
    });
    let (primary, secondary) = match pref {
        "navy" => (navy, bia),
        "latest" => match (bia, navy) {
            (Some(b), Some(n)) => {
                if n.date > b.date {
                    (Some(n), Some(b))
                } else {
                    (Some(b), Some(n))
                }
            }
            (Some(b), None) => (Some(b), None),
            (None, Some(n)) => (Some(n), None),
            (None, None) => (None, None),
        },
        // Default: "bia" (scan first, Navy fallback).
        _ => (bia, navy),
    };
    match (primary, secondary) {
        (Some(p), s) => BodyFatPair {
            primary: Some(p),
            secondary: s,
        },
        (None, Some(s)) => BodyFatPair {
            primary: Some(s),
            secondary: None,
        },
        (None, None) => BodyFatPair {
            primary: None,
            secondary: None,
        },
    }
}

/// True when an OpenRouter API key is configured.
pub fn llm_configured() -> bool {
    runtime_settings::env("VITALS_OPENROUTER_API_KEY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

// ── Source priority ───────────────────────────────────────────────────────────

/// A direct measurement — manual, MCP, or a body-composition scan — outranks a
/// passive device import. Manual and scan tie at the top; the latest wins.
pub fn source_priority(source: &str) -> i64 {
    match source {
        "manual" | "mcp" | "body_scan" => 2,
        _ => 1,
    }
}

pub fn is_passive(source: &str) -> bool {
    source_priority(source) < 2
}

pub fn same_reading(left: f64, right: f64) -> bool {
    (left - right).abs() <= REJECTED_TOLERANCE_KG
}

// ── Rejected imports ──────────────────────────────────────────────────────────

/// Rejected-import map from `app_settings` (`date -> [weight_kg, ...]`).
pub async fn rejected_values(conn: &mut Conn) -> CoreResult<HashMap<String, Vec<f64>>> {
    let row = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            params![REJECTED_IMPORTS_SETTING],
        )
        .await?;
    let Some(row) = row else {
        return Ok(HashMap::new());
    };
    let Some(Value::Object(map)) = row.opt_json("value") else {
        return Ok(HashMap::new());
    };
    let mut out = HashMap::new();
    for (day, values) in map {
        let Some(values) = values.as_array() else {
            continue;
        };
        if values.is_empty() {
            out.insert(day, Vec::new());
            continue;
        }
        let nums: Vec<f64> = values
            .iter()
            .filter_map(|v| match v {
                Value::Number(n) => n.as_f64(),
                _ => None,
            })
            .collect();
        out.insert(day, nums);
    }
    Ok(out)
}

pub async fn remember_rejected(conn: &mut Conn, on_date: Date, weight_kg: f64) -> CoreResult<()> {
    let mut values = rejected_values(conn).await?;
    let day = date_str(on_date);
    let known = values.entry(day).or_default();
    if !known.iter().any(|v| same_reading(*v, weight_kg)) {
        known.push(weight_kg);
    }
    let horizon = date_str(today_local() - REJECTED_KEEP_DAYS.days());
    values.retain(|d, _| d.as_str() >= horizon.as_str());

    let mut map = Map::new();
    for (day, vals) in values {
        map.insert(day, Value::Array(vals.into_iter().map(json_f64).collect()));
    }
    let value = Value::Object(map);
    let now = db_now();
    let existing = conn
        .query_one(
            "SELECT key FROM app_settings WHERE key = ?",
            params![REJECTED_IMPORTS_SETTING],
        )
        .await?;
    if existing.is_some() {
        conn.execute(
            "UPDATE app_settings SET value = ?, updated_at = ? WHERE key = ?",
            params![SqlVal::Json(value), now, REJECTED_IMPORTS_SETTING],
        )
        .await?;
    } else {
        conn.execute(
            "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, ?, ?)",
            params![REJECTED_IMPORTS_SETTING, SqlVal::Json(value), now, now],
        )
        .await?;
    }
    Ok(())
}

/// True when the owner already deleted this value for this date.
pub async fn is_rejected_import(
    conn: &mut Conn,
    on_date: Date,
    weight_kg: f64,
) -> CoreResult<bool> {
    let values = rejected_values(conn).await?;
    Ok(values
        .get(&date_str(on_date))
        .map(|vals| vals.iter().any(|v| same_reading(*v, weight_kg)))
        .unwrap_or(false))
}

// ── Validation ────────────────────────────────────────────────────────────────

/// Reject a non-finite or out-of-range number. `None` passes through.
pub fn check_range(name: &str, value: Option<f64>, bounds: (f64, f64)) -> CoreResult<Option<f64>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let (low, high) = bounds;
    if !value.is_finite() || !(low..=high).contains(&value) {
        return Err(CoreError::Validation(format!(
            "{name} must be between {} and {} (got {value:?})",
            format_g(low),
            format_g(high),
        )));
    }
    Ok(Some(value))
}

// ── Garmin outbox hooks ───────────────────────────────────────────────────────
//
// In Python `weight_service` lazily imports `garmin_weight_service`; the Rust
// crate graph has `vitals-garmin` depending on `vitals-weight`, so the garmin
// crate registers these hooks instead (see `set_garmin_hooks`).

#[async_trait]
pub trait GarminWeightHooks: Send + Sync {
    async fn lock_active_weight_change(&self, conn: &mut Conn) -> CoreResult<()>;
    async fn handle_active_weight_changed(&self, conn: &mut Conn) -> CoreResult<()>;
    async fn handle_active_weight_deleted(
        &self,
        conn: &mut Conn,
        deleted_id: i64,
        on_date: Date,
        deleted_weight_kg: f64,
        replacement: Option<&WeightLog>,
    ) -> CoreResult<()>;
}

fn garmin_hooks() -> &'static RwLock<Option<Arc<dyn GarminWeightHooks>>> {
    static HOOKS: OnceLock<RwLock<Option<Arc<dyn GarminWeightHooks>>>> = OnceLock::new();
    HOOKS.get_or_init(|| RwLock::new(None))
}

pub fn set_garmin_hooks(hooks: Arc<dyn GarminWeightHooks>) {
    if let Ok(mut guard) = garmin_hooks().write() {
        *guard = Some(hooks);
    }
}

pub fn clear_garmin_hooks() {
    if let Ok(mut guard) = garmin_hooks().write() {
        *guard = None;
    }
}

fn current_garmin_hooks() -> Option<Arc<dyn GarminWeightHooks>> {
    garmin_hooks().read().ok().and_then(|g| g.clone())
}

async fn lock_active_weight_change(conn: &mut Conn) -> CoreResult<()> {
    conn.begin().await?;
    if let Some(hooks) = current_garmin_hooks() {
        return hooks.lock_active_weight_change(conn).await;
    }
    // Default lock keeps the advisory lock order even when the garmin crate is
    // not wired in yet (PostgreSQL only; SQLite has no advisory locks).
    if conn.is_postgres() {
        conn.execute(
            "SELECT pg_advisory_xact_lock(?)",
            params![GARMIN_OUTBOX_LOCK_ID],
        )
        .await?;
    }
    Ok(())
}

async fn handle_active_weight_changed(conn: &mut Conn) -> CoreResult<()> {
    if let Some(hooks) = current_garmin_hooks() {
        return hooks.handle_active_weight_changed(conn).await;
    }
    Ok(())
}

async fn handle_active_weight_deleted(
    conn: &mut Conn,
    deleted_id: i64,
    on_date: Date,
    deleted_weight_kg: f64,
    replacement: Option<&WeightLog>,
) -> CoreResult<()> {
    if let Some(hooks) = current_garmin_hooks() {
        return hooks
            .handle_active_weight_deleted(conn, deleted_id, on_date, deleted_weight_kg, replacement)
            .await;
    }
    Ok(())
}

// ── Weight logs ───────────────────────────────────────────────────────────────

pub async fn get_active_weight(conn: &mut Conn, on_date: Date) -> CoreResult<Option<WeightLog>> {
    let row = conn
        .query_one(
            "SELECT * FROM weight_logs WHERE date = ? AND superseded = false",
            params![on_date],
        )
        .await?;
    row.as_ref().map(weight_log_from_row).transpose()
}

async fn get_weight_log_by_id(conn: &mut Conn, log_id: i64) -> CoreResult<Option<WeightLog>> {
    let row = conn
        .query_one("SELECT * FROM weight_logs WHERE id = ?", params![log_id])
        .await?;
    row.as_ref().map(weight_log_from_row).transpose()
}

/// One weight row by id, superseded or not — what an edit starts from.
pub async fn get_weight_log(conn: &mut Conn, log_id: i64) -> CoreResult<Option<WeightLog>> {
    get_weight_log_by_id(conn, log_id).await
}

/// Record a weight for a date, honouring source priority and the
/// one-active-per-date invariant.
pub async fn log_weight(
    conn: &mut Conn,
    on_date: Date,
    weight_kg: f64,
    source: &str,
    raw_payload_id: Option<i64>,
    note: Option<&str>,
    override_flag: bool,
) -> CoreResult<WeightLog> {
    log_weight_impl(
        conn,
        on_date,
        weight_kg,
        source,
        raw_payload_id,
        note,
        override_flag,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn log_weight_impl(
    conn: &mut Conn,
    on_date: Date,
    weight_kg: f64,
    source: &str,
    raw_payload_id: Option<i64>,
    note: Option<&str>,
    override_flag: bool,
    enforce_conflict: bool,
) -> CoreResult<WeightLog> {
    check_range("weight_kg", Some(weight_kg), WEIGHT_KG_RANGE)?;

    lock_active_weight_change(conn).await?;
    if enforce_conflict {
        conflict_engine::enforce(
            conn,
            Domain::Weight.as_str(),
            Some(json!({"weight_kg": weight_kg, "source": source})),
            override_flag,
            &format!("weight:{}", date_str(on_date)),
            false,
        )
        .await?;
    }

    let existing = get_active_weight(conn, on_date).await?;

    // Re-import of a fact already held is not a new reading.
    if let Some(existing) = &existing {
        if existing.source == source && existing.weight_kg == weight_kg {
            return Ok(existing.clone());
        }
    }

    // A lower-priority import identical to an already-superseded row reuses it
    // instead of piling up clones under the visible manual row.
    if let Some(existing) = &existing {
        if source_priority(source) < source_priority(&existing.source) {
            let duplicate = conn
                .query_one(
                    "SELECT * FROM weight_logs WHERE date = ? AND source = ? AND weight_kg = ? \
                     ORDER BY id DESC LIMIT 1",
                    params![on_date, source, weight_kg],
                )
                .await?;
            if let Some(row) = duplicate {
                return weight_log_from_row(&row);
            }
        }
    }

    let mut insert_as_active = true;
    let now = db_now();
    if let Some(existing) = &existing {
        if source_priority(source) >= source_priority(&existing.source) {
            // New row outranks (or ties) the active one: supersede it first to
            // keep the partial-unique invariant; the old row stays as history.
            conn.execute(
                "UPDATE weight_logs SET superseded = ?, updated_at = ? WHERE id = ?",
                params![true, now, existing.id],
            )
            .await?;
        } else {
            insert_as_active = false;
        }
    }

    let id = conn
        .insert(
            "INSERT INTO weight_logs \
             (weight_kg, raw_payload_id, note, superseded, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params![
                weight_kg,
                raw_payload_id,
                note,
                !insert_as_active,
                on_date,
                DOMAIN,
                source,
                now,
                now
            ],
        )
        .await?;
    let row = get_weight_log_by_id(conn, id)
        .await?
        .ok_or_else(|| CoreError::Internal("inserted weight log not found".to_string()))?;

    let active_weight = if insert_as_active {
        Some(weight_kg)
    } else {
        existing.as_ref().map(|e| e.weight_kg)
    };
    if let Some(active_weight) = active_weight {
        recompute_lbm_for_date(conn, on_date, active_weight).await?;
    }
    if insert_as_active {
        handle_active_weight_changed(conn).await?;
    }
    Ok(row)
}

/// Active weigh-ins, oldest first.
pub async fn list_active_weights(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
) -> CoreResult<Vec<WeightLog>> {
    let mut sql = String::from("SELECT * FROM weight_logs WHERE superseded = false");
    let mut bind: Vec<SqlVal> = Vec::new();
    if let Some(start) = start {
        sql.push_str(" AND date >= ?");
        bind.push(start.into());
    }
    if let Some(end) = end {
        sql.push_str(" AND date <= ?");
        bind.push(end.into());
    }
    sql.push_str(" ORDER BY date");
    let rows = conn.query_all(&sql, bind).await?;
    rows.iter().map(weight_log_from_row).collect()
}

// ── Body measurements ─────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub async fn upsert_body_measurement(
    conn: &mut Conn,
    on_date: Date,
    neck_cm: Option<f64>,
    waist_cm: Option<f64>,
    hips_cm: Option<f64>,
    note: Option<&str>,
    override_flag: bool,
    partial: bool,
) -> CoreResult<BodyMeasurement> {
    upsert_body_measurement_impl(
        conn,
        on_date,
        neck_cm,
        waist_cm,
        hips_cm,
        note,
        override_flag,
        partial,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn upsert_body_measurement_impl(
    conn: &mut Conn,
    on_date: Date,
    neck_cm: Option<f64>,
    waist_cm: Option<f64>,
    hips_cm: Option<f64>,
    note: Option<&str>,
    override_flag: bool,
    partial: bool,
    enforce_conflict: bool,
) -> CoreResult<BodyMeasurement> {
    check_range("neck_cm", neck_cm, CIRCUMFERENCE_CM_RANGE)?;
    check_range("waist_cm", waist_cm, CIRCUMFERENCE_CM_RANGE)?;
    check_range("hips_cm", hips_cm, CIRCUMFERENCE_CM_RANGE)?;
    if enforce_conflict {
        conflict_engine::enforce(
            conn,
            Domain::Weight.as_str(),
            Some(json!({"measurement": true})),
            override_flag,
            &format!("body_measurement:{}", date_str(on_date)),
            false,
        )
        .await?;
    }

    let existing_row = conn
        .query_one(
            "SELECT * FROM body_measurements WHERE date = ?",
            params![on_date],
        )
        .await?;
    let existing = existing_row
        .as_ref()
        .map(body_measurement_from_row)
        .transpose()?;

    let (effective_neck, effective_waist, effective_hips) = if partial {
        (
            neck_cm.or(existing.as_ref().and_then(|r| r.neck_cm)),
            waist_cm.or(existing.as_ref().and_then(|r| r.waist_cm)),
            hips_cm.or(existing.as_ref().and_then(|r| r.hips_cm)),
        )
    } else {
        (neck_cm, waist_cm, hips_cm)
    };

    let (height_cm, sex) = body_config();
    let mut body_fat_pct = None;
    if let (Some(neck), Some(waist)) = (effective_neck, effective_waist) {
        if neck != 0.0 && waist != 0.0 {
            if let Ok(bf) = navy_body_fat_pct(waist, neck, height_cm, &sex, effective_hips) {
                body_fat_pct = Some(bf);
            }
        }
    }

    let mut lbm_kg = None;
    if let Some(bf) = body_fat_pct {
        if let Some(active) = get_active_weight(conn, on_date).await? {
            lbm_kg = Some(lean_body_mass_kg(active.weight_kg, bf));
        }
    }

    let effective_note: Option<String> = if note.is_some() || !partial {
        note.map(str::to_string)
    } else {
        existing.as_ref().and_then(|r| r.note.clone())
    };

    let now = db_now();
    let id = if let Some(existing) = &existing {
        conn.execute(
            "UPDATE body_measurements SET neck_cm = ?, waist_cm = ?, hips_cm = ?, \
             body_fat_pct = ?, lbm_kg = ?, note = ?, updated_at = ? WHERE id = ?",
            params![
                effective_neck,
                effective_waist,
                effective_hips,
                body_fat_pct,
                lbm_kg,
                effective_note.as_deref(),
                now,
                existing.id
            ],
        )
        .await?;
        existing.id
    } else {
        conn.insert(
            "INSERT INTO body_measurements \
             (neck_cm, waist_cm, hips_cm, body_fat_pct, lbm_kg, note, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params![
                effective_neck,
                effective_waist,
                effective_hips,
                body_fat_pct,
                lbm_kg,
                effective_note.as_deref(),
                on_date,
                DOMAIN,
                Source::Manual.as_str(),
                now,
                now
            ],
        )
        .await?
    };

    let row = conn
        .query_one("SELECT * FROM body_measurements WHERE id = ?", params![id])
        .await?
        .ok_or_else(|| CoreError::Internal("saved body measurement not found".to_string()))?;
    body_measurement_from_row(&row)
}

/// Refresh a measurement's LBM after the day's active weight changes.
async fn recompute_lbm_for_date(conn: &mut Conn, on_date: Date, weight_kg: f64) -> CoreResult<()> {
    let row = conn
        .query_one(
            "SELECT * FROM body_measurements WHERE date = ?",
            params![on_date],
        )
        .await?;
    let Some(row) = row else {
        return Ok(());
    };
    if let (Some(id), Some(bf)) = (row.opt_int("id"), row.opt_float("body_fat_pct")) {
        let lbm = lean_body_mass_kg(weight_kg, bf);
        conn.execute(
            "UPDATE body_measurements SET lbm_kg = ?, updated_at = ? WHERE id = ?",
            params![lbm, db_now(), id],
        )
        .await?;
    }
    Ok(())
}

/// Clear LBM for a date because no active weight log remains.
async fn recompute_lbm_for_date_null(conn: &mut Conn, on_date: Date) -> CoreResult<()> {
    let row = conn
        .query_one(
            "SELECT * FROM body_measurements WHERE date = ?",
            params![on_date],
        )
        .await?;
    if let Some(row) = row {
        if let Some(id) = row.opt_int("id") {
            conn.execute(
                "UPDATE body_measurements SET lbm_kg = NULL, updated_at = ? WHERE id = ?",
                params![db_now(), id],
            )
            .await?;
        }
    }
    Ok(())
}

pub async fn list_body_measurements(conn: &mut Conn) -> CoreResult<Vec<BodyMeasurement>> {
    let rows = conn
        .query_all("SELECT * FROM body_measurements ORDER BY date", vec![])
        .await?;
    rows.iter().map(body_measurement_from_row).collect()
}

// ── Noise markers ─────────────────────────────────────────────────────────────

pub async fn add_noise_marker(
    conn: &mut Conn,
    start_date: Date,
    end_date: Option<Date>,
    reason: &str,
    direction: Option<&str>,
) -> CoreResult<NoiseMarker> {
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO noise_markers \
             (domain, source, start_date, end_date, reason, direction, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params![
                DOMAIN,
                Source::Manual.as_str(),
                start_date,
                end_date,
                reason,
                direction,
                now,
                now
            ],
        )
        .await?;
    let row = conn
        .query_one("SELECT * FROM noise_markers WHERE id = ?", params![id])
        .await?
        .ok_or_else(|| CoreError::Internal("inserted noise marker not found".to_string()))?;
    noise_marker_from_row(&row)
}

pub async fn list_noise_markers(conn: &mut Conn) -> CoreResult<Vec<NoiseMarker>> {
    let rows = conn
        .query_all(
            "SELECT * FROM noise_markers WHERE domain = ? ORDER BY start_date, id",
            params![DOMAIN],
        )
        .await?;
    rows.iter().map(noise_marker_from_row).collect()
}

/// Noise ranges as `(start, end)` pairs (`end = None` = open-ended).
pub async fn noise_ranges(conn: &mut Conn) -> CoreResult<Vec<DateRange>> {
    Ok(list_noise_markers(conn)
        .await?
        .into_iter()
        .map(|m| (m.start_date, m.end_date))
        .collect())
}

// ── Progress photos ───────────────────────────────────────────────────────────

pub async fn add_progress_photo(
    conn: &mut Conn,
    on_date: Date,
    file_key: &str,
    note: Option<&str>,
) -> CoreResult<ProgressPhoto> {
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO progress_photos \
             (date, domain, source, file_key, note, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params![
                on_date,
                DOMAIN,
                Source::Manual.as_str(),
                file_key,
                note,
                now,
                now
            ],
        )
        .await?;
    let row = conn
        .query_one("SELECT * FROM progress_photos WHERE id = ?", params![id])
        .await?
        .ok_or_else(|| CoreError::Internal("inserted progress photo not found".to_string()))?;
    progress_photo_from_row(&row)
}

pub async fn list_progress_photos(conn: &mut Conn) -> CoreResult<Vec<ProgressPhoto>> {
    let rows = conn
        .query_all("SELECT * FROM progress_photos ORDER BY date DESC", vec![])
        .await?;
    rows.iter().map(progress_photo_from_row).collect()
}

// ── Alerts ────────────────────────────────────────────────────────────────────

/// Raise an `info` alert while `today` sits inside a noise range; resolve it
/// once it doesn't. Idempotent; a dismissal hides it for the rest of the local
/// calendar day.
pub async fn refresh_noise_alert(
    conn: &mut Conn,
    on_date: Option<Date>,
) -> CoreResult<Option<DbRow>> {
    let today = on_date.unwrap_or_else(today_local);
    let mut active_reason: Option<String> = None;
    for marker in list_noise_markers(conn).await? {
        let inside = match marker.end_date {
            None => today >= marker.start_date,
            Some(end) => marker.start_date <= today && today <= end,
        };
        if inside {
            active_reason = Some(marker.reason);
            break;
        }
    }

    if let Some(reason) = active_reason {
        // Dismissal is based on the actual current local date (Python calls
        // `_was_dismissed_today` without on_date).
        if alerts_service::was_dismissed_today(conn, NOISE_ALERT_KEY, "", None).await? {
            return Ok(None);
        }
        let lang = i18n::current_lang();
        let message = format_message_g(
            lang.as_str(),
            "alert.weight_noisy",
            &[],
            &[("reason", &reason)],
        );
        let row = alerts_service::raise_alert(
            conn,
            Domain::Weight.as_str(),
            Severity::Info.as_str(),
            &message,
            NOISE_ALERT_KEY,
            "",
            false,
        )
        .await?;
        return Ok(Some(row));
    }
    alerts_service::resolve_by_key(conn, NOISE_ALERT_KEY, "").await
}

// ── Chart series ──────────────────────────────────────────────────────────────

fn round_opt_f64(v: Option<f64>, decimals: usize) -> Option<f64> {
    v.map(|x| round_to(x, decimals))
}

/// GLp-1 dose phases for the chart overlay.
pub async fn glp1_phase_overlays(conn: &mut Conn) -> CoreResult<Vec<Value>> {
    let rows = conn
        .query_all(
            "SELECT * FROM glp1_dose_phases WHERE domain = ? ORDER BY start_date, id",
            params!["glp1"],
        )
        .await?;
    let lang = i18n::current_lang();
    let mg = i18n::t_lang(&lang, "common.mg", &[]);
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let drug = row.str("drug").unwrap_or_default();
        let dose = row.float("dose_mg").unwrap_or(0.0);
        let start = row.opt_date("start_date");
        out.push(json!({
            "start": start.map(date_str),
            "end": row.opt_date("end_date").map(date_str),
            "drug": drug,
            "dose_mg": dose,
            "label": format!("{} {} {}", drug, format_g(dose), mg),
        }));
    }
    Ok(out)
}

fn tone_by_kind(kind: &str) -> &'static str {
    match kind {
        "illness" | "travel" => "warn",
        _ => "",
    }
}

async fn list_annotation_overlays(conn: &mut Conn, domain: &str) -> CoreResult<Vec<Value>> {
    let rows = conn
        .query_all(
            "SELECT * FROM annotations WHERE domain = ? ORDER BY date DESC, id DESC",
            params![domain],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let kind = row.str("kind").unwrap_or_else(|| "note".to_string());
            json!({
                "start": row.opt_date("date").map(date_str),
                "end": row.opt_date("end_date").map(date_str),
                "label": row.str("title").unwrap_or_default(),
                "tone": tone_by_kind(&kind),
                "kind": kind,
            })
        })
        .collect())
}

async fn timeline_overlays_for(conn: &mut Conn, domain: &str) -> CoreResult<Vec<Value>> {
    let mut out = list_annotation_overlays(conn, domain).await?;
    if domain != Domain::Timeline.as_str() {
        out.extend(list_annotation_overlays(conn, Domain::Timeline.as_str()).await?);
    }
    Ok(out)
}

/// Assemble everything the weight dashboard chart needs.
pub async fn chart_series(
    conn: &mut Conn,
    goal_kg: Option<f64>,
    include_bia: bool,
    include_timeline: bool,
    include_glp1: bool,
    end: Option<Date>,
) -> CoreResult<Value> {
    let weights = list_active_weights(conn, None, end).await?;
    let ranges = noise_ranges(conn).await?;
    let measurements = list_body_measurements(conn).await?;
    let bia = if include_bia {
        body_scan_service::bia_chart_points(conn).await?
    } else {
        Value::Null
    };
    build_chart_series(
        conn,
        &weights,
        &ranges,
        &measurements,
        bia,
        goal_kg,
        include_timeline,
        include_glp1,
        end,
    )
    .await
}

fn bia_chart_points_from_scans(scans: &[body_scan_service::BodyScan]) -> Value {
    let mut by_date: std::collections::BTreeMap<Date, &body_scan_service::BodyScan> =
        std::collections::BTreeMap::new();
    // list_scans is ordered DESC by (date, id); iterate reversed so latest wins.
    for scan in scans.iter().rev() {
        by_date.insert(scan.date, scan);
    }
    let mut bf = Vec::new();
    let mut lbm = Vec::new();
    for (date, scan) in by_date {
        let values = scan_metrics_as_values(&scan.metrics);
        if let Some(b) = body_metrics::body_fat_pct_from_scan(&values) {
            bf.push(json!({"date": date_str(date), "value": b}));
        }
        if let Some(l) = body_metrics::lbm_from_scan(&values, None) {
            lbm.push(json!({"date": date_str(date), "value": l}));
        }
    }
    json!({"bf": bf, "lbm": lbm})
}

#[allow(clippy::too_many_arguments)]
async fn build_chart_series(
    conn: &mut Conn,
    weights: &[WeightLog],
    all_ranges: &[DateRange],
    measurements: &[BodyMeasurement],
    bia: Value,
    goal_kg: Option<f64>,
    include_timeline: bool,
    include_glp1: bool,
    end: Option<Date>,
) -> CoreResult<Value> {
    let raw_points: Vec<Point> = weights
        .iter()
        .filter(|w| end.map(|e| w.date <= e).unwrap_or(true))
        .map(|w| (w.date, w.weight_kg))
        .collect();

    let ranges: Vec<DateRange> = all_ranges
        .iter()
        .copied()
        .filter(|(start, _)| end.map(|e| *start <= e).unwrap_or(true))
        .collect();
    let clean_points = exclude_ranges(&raw_points, &ranges);
    let ma = rolling_mean_by_date(&clean_points, 7)?;

    let lbm_points: Vec<Value> = measurements
        .iter()
        .filter(|m| end.map(|e| m.date <= e).unwrap_or(true))
        .filter_map(|m| {
            m.lbm_kg.map(|lbm| {
                json!({
                    "date": date_str(m.date),
                    "lbm_kg": lbm,
                })
            })
        })
        .collect();

    let mut weekly_delta: Option<f64> = None;
    if let Some((last_date, last_ma)) = ma.last().copied() {
        let newest = last_date - 7.days();
        let oldest = last_date - 10.days();
        let prior: Vec<f64> = ma
            .iter()
            .filter(|(d, _)| oldest <= *d && *d <= newest)
            .map(|(_, v)| *v)
            .collect();
        if let Some(prior_last) = prior.last() {
            weekly_delta = Some(round_to(last_ma - *prior_last, 2));
        }
    }

    let trend: Option<Trend> = fit_trend_windowed(&clean_points, Some(TREND_WINDOW_DAYS), None)?;
    let mut projection = Value::Null;
    if let (Some(goal), Some((ma_date, ma_value)), Some(tr)) = (goal_kg, ma.last().copied(), trend)
    {
        if let Some(proj_date) =
            project_from_level(ma_value, ma_date, Some(tr.slope_per_day), goal, 730)
        {
            projection = json!({
                "target_kg": goal,
                "date": date_str(proj_date),
            });
        }
    }

    let phases = if include_glp1 {
        glp1_phase_overlays(conn).await?
    } else {
        Vec::new()
    };

    let annotations = if include_timeline {
        Value::Array(timeline_overlays_for(conn, DOMAIN).await?)
    } else {
        Value::Null
    };

    Ok(json!({
        "raw": raw_points.iter().map(|(d, v)| json!({"date": date_str(*d), "weight_kg": v})).collect::<Vec<_>>(),
        "trend_ma": ma.iter().map(|(d, v)| json!({"date": date_str(*d), "weight_kg": v})).collect::<Vec<_>>(),
        "lbm": lbm_points,
        "noise": ranges.iter().map(|(s, e)| json!({"start": date_str(*s), "end": e.map(date_str)})).collect::<Vec<_>>(),
        "phases": phases,
        "projection": projection,
        "trend": trend.map(|tr| json!({
            "slope_per_week": round_to(tr.slope_per_week(), 3),
            "window_days": TREND_WINDOW_DAYS,
            "n": tr.n,
        })),
        "weekly_delta": weekly_delta,
        "bia": bia,
        "annotations": annotations,
    }))
}

// ── Deletion and editing helpers ──────────────────────────────────────────────

/// Delete a weight log by id. If it was active, reactivate the next highest
/// priority log for that date and recompute LBM.
pub async fn delete_weight_log(conn: &mut Conn, log_id: i64) -> CoreResult<bool> {
    delete_weight_log_impl(conn, log_id, true).await
}

async fn delete_weight_log_impl(
    conn: &mut Conn,
    log_id: i64,
    record_rejected: bool,
) -> CoreResult<bool> {
    lock_active_weight_change(conn).await?;
    let Some(row) = get_weight_log_by_id(conn, log_id).await? else {
        return Ok(false);
    };
    let was_active = !row.superseded;
    let target_date = row.date;
    let deleted_id = row.id;
    let deleted_weight_kg = row.weight_kg;
    conn.execute("DELETE FROM weight_logs WHERE id = ?", params![log_id])
        .await?;

    if was_active {
        if record_rejected {
            remember_rejected(conn, target_date, deleted_weight_kg).await?;
        }
        let remaining = conn
            .query_all(
                "SELECT * FROM weight_logs WHERE date = ? ORDER BY id DESC",
                params![target_date],
            )
            .await?;
        let mut next_row: Option<WeightLog> = None;
        for r in remaining {
            let candidate = weight_log_from_row(&r)?;
            if is_passive(&candidate.source) && same_reading(candidate.weight_kg, deleted_weight_kg)
            {
                continue;
            }
            let replace = match &next_row {
                None => true,
                Some(current) => {
                    (source_priority(&candidate.source), candidate.id)
                        > (source_priority(&current.source), current.id)
                }
            };
            if replace {
                next_row = Some(candidate);
            }
        }
        if let Some(next) = next_row.as_mut() {
            let now = db_now();
            conn.execute(
                "UPDATE weight_logs SET superseded = ?, updated_at = ? WHERE id = ?",
                params![false, now, next.id],
            )
            .await?;
            next.superseded = false;
            next.updated_at = Some(now);
            recompute_lbm_for_date(conn, target_date, next.weight_kg).await?;
            handle_active_weight_deleted(
                conn,
                deleted_id,
                target_date,
                deleted_weight_kg,
                Some(next),
            )
            .await?;
        } else {
            recompute_lbm_for_date_null(conn, target_date).await?;
            handle_active_weight_deleted(conn, deleted_id, target_date, deleted_weight_kg, None)
                .await?;
        }
    }
    Ok(true)
}

pub async fn delete_body_measurement(conn: &mut Conn, measurement_id: i64) -> CoreResult<bool> {
    let affected = conn
        .execute(
            "DELETE FROM body_measurements WHERE id = ?",
            params![measurement_id],
        )
        .await?;
    Ok(affected > 0)
}

/// Delete a progress photo record; returns the file_key of the deleted photo.
pub async fn delete_progress_photo(conn: &mut Conn, photo_id: i64) -> CoreResult<Option<String>> {
    let Some(row) = conn
        .query_one(
            "SELECT * FROM progress_photos WHERE id = ?",
            params![photo_id],
        )
        .await?
    else {
        return Ok(None);
    };
    let file_key = row.str("file_key").unwrap_or_default();
    conn.execute(
        "DELETE FROM progress_photos WHERE id = ?",
        params![photo_id],
    )
    .await?;
    Ok(Some(file_key))
}

pub async fn delete_noise_marker(conn: &mut Conn, marker_id: i64) -> CoreResult<bool> {
    let affected = conn
        .execute("DELETE FROM noise_markers WHERE id = ?", params![marker_id])
        .await?;
    Ok(affected > 0)
}

/// Edit an existing weight log. If the date changed, the old row is deleted
/// (reactivating other rows there) and a new log is inserted at the new date.
pub async fn update_weight_log(
    conn: &mut Conn,
    log_id: i64,
    on_date: Date,
    weight_kg: f64,
    note: Option<&str>,
    override_flag: bool,
) -> CoreResult<Option<WeightLog>> {
    check_range("weight_kg", Some(weight_kg), WEIGHT_KG_RANGE)?;
    lock_active_weight_change(conn).await?;
    let Some(row) = get_weight_log_by_id(conn, log_id).await? else {
        return Ok(None);
    };

    if row.date != on_date {
        // Check the cross-domain conflict BEFORE removing the old row, so a
        // blocked 409 can never leave the move half-applied.
        conflict_engine::enforce(
            conn,
            Domain::Weight.as_str(),
            Some(json!({"weight_kg": weight_kg, "source": row.source})),
            override_flag,
            &format!("weight:{}", date_str(on_date)),
            false,
        )
        .await?;
        let source = row.source.clone();
        let raw_payload_id = row.raw_payload_id;
        // Moving a weigh-in to another date is a correction, not a rejection
        // of the original value for future imports.
        delete_weight_log_impl(conn, log_id, false).await?;
        let moved = log_weight_impl(
            conn,
            on_date,
            weight_kg,
            &source,
            raw_payload_id,
            note,
            override_flag,
            false,
        )
        .await?;
        Ok(Some(moved))
    } else {
        conflict_engine::enforce(
            conn,
            Domain::Weight.as_str(),
            Some(json!({"weight_kg": weight_kg, "source": row.source})),
            override_flag,
            &format!("weight:{}", date_str(on_date)),
            false,
        )
        .await?;
        let mut source = row.source.clone();
        if is_passive(&row.source) && !same_reading(row.weight_kg, weight_kg) {
            // A corrected import is the owner's number now.
            remember_rejected(conn, on_date, row.weight_kg).await?;
            source = Source::Manual.as_str().to_string();
        }
        let now = db_now();
        conn.execute(
            "UPDATE weight_logs SET weight_kg = ?, note = ?, source = ?, updated_at = ? WHERE id = ?",
            params![weight_kg, note, source, now, row.id],
        )
        .await?;
        let updated = get_weight_log_by_id(conn, row.id)
            .await?
            .ok_or_else(|| CoreError::Internal("updated weight log not found".to_string()))?;
        // Editing a retained, superseded fact must not change body composition.
        if !updated.superseded {
            recompute_lbm_for_date(conn, on_date, weight_kg).await?;
            handle_active_weight_changed(conn).await?;
        }
        Ok(Some(updated))
    }
}

/// Edit an existing body measurement. If the date changed, delete the old row
/// and upsert at the new date.
#[allow(clippy::too_many_arguments)]
pub async fn update_body_measurement(
    conn: &mut Conn,
    measurement_id: i64,
    on_date: Date,
    neck_cm: Option<f64>,
    waist_cm: Option<f64>,
    hips_cm: Option<f64>,
    note: Option<&str>,
    override_flag: bool,
    partial: bool,
) -> CoreResult<Option<BodyMeasurement>> {
    let Some(row) = conn
        .query_one(
            "SELECT * FROM body_measurements WHERE id = ?",
            params![measurement_id],
        )
        .await?
        .map(|r| body_measurement_from_row(&r))
        .transpose()?
    else {
        return Ok(None);
    };

    if row.date != on_date {
        let (neck, waist, hips, note_owned) = if partial {
            (
                neck_cm.or(row.neck_cm),
                waist_cm.or(row.waist_cm),
                hips_cm.or(row.hips_cm),
                note.map(str::to_string).or_else(|| row.note.clone()),
            )
        } else {
            (neck_cm, waist_cm, hips_cm, note.map(str::to_string))
        };
        // Pre-enforce so a blocked move never deletes the old row.
        conflict_engine::enforce(
            conn,
            Domain::Weight.as_str(),
            Some(json!({"measurement": true})),
            override_flag,
            &format!("body_measurement:{}", date_str(on_date)),
            false,
        )
        .await?;
        conn.execute(
            "DELETE FROM body_measurements WHERE id = ?",
            params![measurement_id],
        )
        .await?;
        let saved = upsert_body_measurement_impl(
            conn,
            on_date,
            neck,
            waist,
            hips,
            note_owned.as_deref(),
            override_flag,
            partial,
            false,
        )
        .await?;
        Ok(Some(saved))
    } else {
        let saved = upsert_body_measurement_impl(
            conn,
            on_date,
            neck_cm,
            waist_cm,
            hips_cm,
            note,
            override_flag,
            partial,
            true,
        )
        .await?;
        Ok(Some(saved))
    }
}

// ── Shared trend & dose delta helpers ─────────────────────────────────────────

/// Noise-excluded regression slope (kg/week) over the last 28 days.
pub async fn weekly_trend_delta(
    conn: &mut Conn,
    logs: Option<&[WeightLog]>,
    end: Option<Date>,
) -> CoreResult<Option<f64>> {
    let owned: Vec<WeightLog>;
    let weights: &[WeightLog] = match logs {
        Some(logs) => logs,
        None => {
            owned = list_active_weights(conn, None, end).await?;
            &owned
        }
    };
    let raw_points: Vec<Point> = weights.iter().map(|w| (w.date, w.weight_kg)).collect();
    let ranges: Vec<DateRange> = noise_ranges(conn)
        .await?
        .into_iter()
        .filter(|(start, _)| end.map(|e| *start <= e).unwrap_or(true))
        .collect();
    let trend = fit_trend_windowed(&raw_points, Some(TREND_WINDOW_DAYS), Some(&ranges))?;
    Ok(round_opt_f64(trend.map(|t| t.slope_per_week()), 3))
}

/// Latest noise-excluded 7-day rolling mean weight, or `None` when empty.
pub fn latest_ma7(logs: &[WeightLog], ranges: &[DateRange]) -> CoreResult<Option<f64>> {
    let raw_points: Vec<Point> = logs.iter().map(|w| (w.date, w.weight_kg)).collect();
    let clean_points = exclude_ranges(&raw_points, ranges);
    let ma = rolling_mean_by_date(&clean_points, 7)?;
    Ok(ma.last().map(|(_, v)| *v))
}

/// Display tone for a weekly weight delta or trend under the active phase.
/// In `Maintain`, tone depends on where the 7-day moving average sits against
/// the corridor (`""` inside, `"bad"` outside); in `Goal`, losing is `"good"`
/// and gaining is `"bad"`.
pub fn weight_change_tone(
    phase: &vitals_settings::weight_phase::WeightPhase,
    ma7_kg: Option<f64>,
    delta_kg: Option<f64>,
) -> &'static str {
    if phase.is_maintain() {
        return match ma7_kg.and_then(|kg| phase.status(kg)) {
            Some("in") => "",
            Some(_) => "bad",
            None => "",
        };
    }
    match delta_kg {
        Some(d) if d < 0.0 => "good",
        Some(d) if d > 0.0 => "bad",
        _ => "",
    }
}

/// A dose-phase window input: a bare date, a dict-like JSON object with
/// `start_date`/`from_date`/`start` and `end_date`/`to_date`/`end`, or an
/// explicit [`PhaseWindow`].
pub trait PhaseInput {
    fn phase_dates(&self) -> (Option<Date>, Option<Date>);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhaseWindow {
    pub start_date: Option<Date>,
    pub end_date: Option<Date>,
}

impl PhaseInput for PhaseWindow {
    fn phase_dates(&self) -> (Option<Date>, Option<Date>) {
        (self.start_date, self.end_date)
    }
}

impl PhaseInput for Date {
    fn phase_dates(&self) -> (Option<Date>, Option<Date>) {
        (Some(*self), None)
    }
}

fn date_from_json(v: Option<&Value>) -> Option<Date> {
    let v = v?;
    if v.is_null() {
        return None;
    }
    if let Some(s) = v.as_str() {
        if s.is_empty() {
            return None;
        }
        return parse_date_safe(s);
    }
    None
}

impl PhaseInput for Value {
    fn phase_dates(&self) -> (Option<Date>, Option<Date>) {
        let Some(obj) = self.as_object() else {
            return (None, None);
        };
        let start = obj
            .get("start_date")
            .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
            .or_else(|| {
                obj.get("from_date")
                    .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
            })
            .or_else(|| {
                obj.get("start")
                    .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
            });
        let end = obj
            .get("end_date")
            .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
            .or_else(|| {
                obj.get("to_date")
                    .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
            })
            .or_else(|| {
                obj.get("end")
                    .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
            });
        (date_from_json(start), date_from_json(end))
    }
}

/// Weight change (last - first) across a dose phase, measured on
/// noise-excluded weigh-ins. `None` when fewer than two clean weigh-ins.
pub async fn dose_phase_delta<P: PhaseInput + ?Sized>(
    conn: &mut Conn,
    phase: &P,
    weights: Option<&[WeightLog]>,
    end: Option<Date>,
) -> CoreResult<Option<f64>> {
    let (start_d, mut end_d) = phase.phase_dates();
    if end_d.is_none() {
        end_d = end;
    }
    let Some(start_d) = start_d else {
        return Ok(None);
    };

    let owned: Vec<WeightLog>;
    let weights_on_dose: Vec<WeightLog> = match weights {
        None => {
            owned = list_active_weights(conn, Some(start_d), end_d).await?;
            owned
        }
        Some(weights) => weights
            .iter()
            .filter(|w| w.date >= start_d && end_d.map(|e| w.date <= e).unwrap_or(true))
            .cloned()
            .collect(),
    };
    let ranges: Vec<DateRange> = noise_ranges(conn)
        .await?
        .into_iter()
        .filter(|(start, _)| end_d.map(|e| *start <= e).unwrap_or(true))
        .collect();
    let points_in: Vec<Point> = weights_on_dose
        .iter()
        .map(|w| (w.date, w.weight_kg))
        .collect();
    let mut points = exclude_ranges(&points_in, &ranges);
    points.sort_by_key(|p| p.0);
    if points.len() >= 2 {
        let delta = points[points.len() - 1].1 - points[0].1;
        return Ok(Some(round_to(delta, 1)));
    }
    Ok(None)
}

/// Whole weeks (at least 1) until the present trend meets a "get below" goal.
pub fn weeks_to_goal(
    level_kg: Option<f64>,
    target_kg: f64,
    per_week_kg: Option<f64>,
) -> Option<i64> {
    let level = level_kg?;
    let per_week = per_week_kg?;
    if per_week >= 0.0 || level <= target_kg {
        return None;
    }
    let anchor = jiff::civil::date(2000, 1, 1);
    let reached = project_from_level(level, anchor, Some(per_week / 7.0), target_kg, 730)?;
    let weeks = (((reached - anchor).get_days() as i64) as f64 / 7.0).round_ties_even() as i64;
    Some(weeks.max(1))
}

pub fn norm_source(src: &str) -> String {
    if src == "garmin_api" || src == "garmin" {
        "garmin".to_string()
    } else if src == "body_scan" || src == "bia" {
        "bia".to_string()
    } else {
        "manual".to_string()
    }
}

pub fn superseded_by_source(src: Option<&str>) -> Option<&'static str> {
    let src = src?;
    if src.is_empty() {
        return None;
    }
    if src == Source::BodyScan.as_str() || src == "bia" {
        Some(Source::BodyScan.as_str())
    } else {
        Some(Source::Manual.as_str())
    }
}

fn unit_matches_weight_domain(unit: Option<&str>) -> bool {
    let Some(unit) = unit else {
        return true;
    };
    // Python truthiness: None and "" are permissive; a whitespace-only unit is
    // truthy and then fails the normalized check.
    if unit.is_empty() {
        return true;
    }
    let normalized = unit.trim().to_lowercase();
    normalized == "kg" || normalized == "кг"
}

async fn active_weight_target_kg(conn: &mut Conn) -> CoreResult<Option<f64>> {
    // A goal to lose more is on hold while the weight is held in its corridor.
    if vitals_settings::weight_phase::get(conn)
        .await?
        .is_maintain()
    {
        return Ok(None);
    }
    let rows = conn
        .query_all(
            "SELECT * FROM milestones WHERE status = ? AND domain = ? \
             ORDER BY CASE WHEN deadline IS NULL THEN 1 ELSE 0 END, deadline, id",
            params!["active", Domain::Weight.as_str()],
        )
        .await?;
    for row in rows {
        if let Some(target) = row.opt_float("target_value") {
            if unit_matches_weight_domain(row.opt_str("target_unit").as_deref()) {
                return Ok(Some(target));
            }
        }
    }
    Ok(None)
}

fn scan_metrics_as_values(metrics: &[body_scan_service::BodyScanMetric]) -> Vec<Value> {
    metrics
        .iter()
        .map(|m| {
            json!({
                "metric_key": m.metric_key,
                "value": m.value,
                "segment": m.segment,
            })
        })
        .collect()
}

fn headline_rows(metrics: &[body_scan_service::BodyScanMetric], lang: &str) -> Vec<Value> {
    let mut by_key: HashMap<&str, &body_scan_service::BodyScanMetric> = HashMap::new();
    for m in metrics {
        if !m.metric_key.is_empty() {
            by_key.insert(m.metric_key.as_str(), m);
        }
    }
    let mut rows = Vec::new();
    for key in body_metrics::HEADLINE_KEYS {
        if let Some(m) = by_key.get(key) {
            let label = match body_metrics::display_name(key, lang) {
                Some(name) if !name.is_empty() => name.to_string(),
                _ => m.label.clone(),
            };
            rows.push(json!({
                "label": label,
                "value": m.value,
                "unit": body_metrics::display_unit(Some(key), lang, None),
            }));
        }
    }
    rows
}

/// Assemble the full Weight dashboard payload in one service call.
pub async fn collect(
    conn: &mut Conn,
    include_bia: bool,
    include_timeline: bool,
    include_glp1: bool,
    lang: &str,
) -> CoreResult<Value> {
    refresh_noise_alert(conn, None).await?;
    if include_bia {
        body_scan_service::refresh_alerts(conn).await?;
    }

    let all_rows = conn
        .query_all(
            "SELECT * FROM weight_logs ORDER BY date DESC, superseded ASC, id DESC",
            vec![],
        )
        .await?;
    let mut all_weights = Vec::with_capacity(all_rows.len());
    for row in &all_rows {
        all_weights.push(weight_log_from_row(row)?);
    }
    let mut active_source_by_date: HashMap<Date, String> = HashMap::new();
    let mut weights: Vec<WeightLog> = Vec::new();
    for w in &all_weights {
        if !w.superseded {
            active_source_by_date.insert(w.date, w.source.clone());
            weights.push(w.clone());
        }
    }
    weights.reverse(); // ascending by date

    let measurements = list_body_measurements(conn).await?;
    let ranges = noise_ranges(conn).await?;
    let bc_scans = if include_bia {
        body_scan_service::list_scans(conn, None, None).await?
    } else {
        Vec::new()
    };
    let bia = if include_bia {
        bia_chart_points_from_scans(&bc_scans)
    } else {
        Value::Null
    };
    let series = build_chart_series(
        conn,
        &weights,
        &ranges,
        &measurements,
        bia,
        None,
        include_timeline,
        include_glp1,
        None,
    )
    .await?;
    let bc_latest = bc_scans.first();

    let bf = resolve_body_fat(&bc_scans, &measurements, &body_fat_source_setting());
    let body_fat_pct = bf.primary.as_ref().map(|r| r.pct);
    let body_fat_source = bf.primary.as_ref().map(|r| r.source_label.clone());
    let body_fat_date = bf.primary.as_ref().map(|r| date_str(r.date));

    let latest = weights.last();
    let latest_kg = latest.map(|w| w.weight_kg);
    let latest_date = latest.map(|w| date_str(w.date));
    let average7 = series
        .get("trend_ma")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.last())
        .and_then(|p| p.get("weight_kg"))
        .and_then(|v| v.as_f64());
    let week_delta_kg = series.get("weekly_delta").cloned().unwrap_or(Value::Null);

    let mut drug_name = "GLP-1".to_string();
    if include_glp1 {
        let phases = series
            .get("phases")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut from_phase = None;
        if let Some(last) = phases.last() {
            if let Some(drug) = last.get("drug").and_then(|v| v.as_str()) {
                if !drug.is_empty() {
                    from_phase = Some(drug.to_string());
                }
            }
        }
        if let Some(drug) = from_phase {
            drug_name = drug;
        } else {
            let row = conn
                .query_one(
                    "SELECT * FROM glp1_injections ORDER BY date DESC, id DESC LIMIT 1",
                    vec![],
                )
                .await?;
            if let Some(drug) = row
                .and_then(|r| r.opt_str("drug"))
                .filter(|d| !d.is_empty())
            {
                drug_name = drug;
            }
        }
    }

    let array_from = |key: &str| -> Vec<Value> {
        series
            .get(key)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
    };
    let weighings: Vec<Value> = array_from("raw")
        .into_iter()
        .filter_map(|p| {
            let date = p.get("date")?.as_str()?;
            let kg = p.get("weight_kg")?.as_f64()?;
            Some(json!({"date": date, "kg": kg}))
        })
        .collect();
    let trend: Vec<Value> = array_from("trend_ma")
        .into_iter()
        .filter_map(|p| {
            let date = p.get("date")?.as_str()?;
            let kg = p.get("weight_kg")?.as_f64()?;
            Some(json!({"date": date, "kg": kg}))
        })
        .collect();
    let dose_phases: Vec<Value> = array_from("phases")
        .into_iter()
        .map(|p| {
            json!({
                "from_date": p.get("start").cloned().unwrap_or(Value::Null),
                "to_date": p.get("end").cloned().unwrap_or(Value::Null),
                "drug": p.get("drug").and_then(|v| v.as_str()).unwrap_or(""),
                "dose_mg": p.get("dose_mg").and_then(|v| v.as_f64()).unwrap_or(0.0),
            })
        })
        .collect();

    let history: Vec<Value> = all_weights
        .iter()
        .map(|w| {
            let superseded_by = if w.superseded {
                superseded_by_source(active_source_by_date.get(&w.date).map(|s| s.as_str()))
                    .map(|s| Value::String(s.to_string()))
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            json!({
                "id": w.id,
                "date": date_str(w.date),
                "time": "",
                "weight_kg": w.weight_kg,
                "source": norm_source(&w.source),
                "superseded": w.superseded,
                "superseded_by": superseded_by,
                "note": w.note,
            })
        })
        .collect();

    let per_week_kg = series
        .get("trend")
        .filter(|v| !v.is_null())
        .and_then(|t| t.get("slope_per_week"))
        .and_then(|v| v.as_f64());

    let mut dose_pace = Value::Null;
    if include_glp1 && !dose_phases.is_empty() {
        let active_phase = &dose_phases[dose_phases.len() - 1];
        let from_date = active_phase
            .get("from_date")
            .and_then(|v| v.as_str())
            .and_then(parse_date_safe);
        let today = today_local();
        let days_on_dose = from_date
            .map(|d| ((today - d).get_days() as i64).max(0))
            .unwrap_or(0);
        let delta_kg = dose_phase_delta(conn, active_phase, Some(&weights), None).await?;
        let drug_val = active_phase
            .get("drug")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let dose_val = active_phase
            .get("dose_mg")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        dose_pace = json!({
            "drug": drug_val,
            "dose_mg": dose_val,
            "since_date": active_phase.get("from_date").cloned().unwrap_or(Value::Null),
            "days": days_on_dose,
            "delta_kg": delta_kg,
        });
    }

    let mut goal_pace = Value::Null;
    if let Some(target_kg) = active_weight_target_kg(conn).await? {
        goal_pace = json!({
            "target_kg": target_kg,
            "weeks": weeks_to_goal(average7, target_kg, per_week_kg),
        });
    }

    let pace = json!({
        "per_week_kg": per_week_kg,
        "dose": dose_pace,
        "goal": goal_pace,
    });

    let last_scan = match bc_latest {
        Some(scan) => json!({
            "device": scan.device,
            "date": date_str(scan.date),
            "rows": headline_rows(&scan.metrics, lang),
        }),
        None => Value::Null,
    };

    let phase = vitals_settings::weight_phase::get(conn).await?;
    let week_delta_tone = weight_change_tone(&phase, average7, week_delta_kg.as_f64());

    Ok(json!({
        "latest_kg": latest_kg,
        "latest_date": latest_date,
        "average7": average7,
        "week_delta_kg": week_delta_kg,
        "week_delta_tone": week_delta_tone,
        "weight_phase": phase.to_json(),
        "body_fat_pct": body_fat_pct,
        "body_fat_source": body_fat_source,
        "body_fat_date": body_fat_date,
        "drug": drug_name,
        "weighings": weighings,
        "trend": trend,
        "dose_phases": dose_phases,
        "history": history,
        "pace": pace,
        "last_scan": last_scan,
    }))
}

/// Assemble the Weight Measurements screen payload in one service call.
pub async fn collect_measures(
    conn: &mut Conn,
    include_bia: bool,
    include_timeline: bool,
    lang: &str,
) -> CoreResult<Value> {
    let (height_cm, sex) = body_config();
    let weights = list_active_weights(conn, None, None).await?;
    let measurements = list_body_measurements(conn).await?;
    let noise_markers = list_noise_markers(conn).await?;
    let ranges: Vec<DateRange> = noise_markers
        .iter()
        .map(|m| (m.start_date, m.end_date))
        .collect();
    let photos = list_progress_photos(conn).await?;

    let bc_scans = if include_bia {
        body_scan_service::list_scans(conn, None, None).await?
    } else {
        Vec::new()
    };
    let bia = if include_bia {
        bia_chart_points_from_scans(&bc_scans)
    } else {
        Value::Null
    };
    let series = build_chart_series(
        conn,
        &weights,
        &ranges,
        &measurements,
        bia,
        None,
        include_timeline,
        true,
        None,
    )
    .await?;
    let bc_latest = bc_scans.first();

    let mut unified: Vec<(Date, Value)> = Vec::new();
    for m in &measurements {
        unified.push((
            m.date,
            json!({
                "id": m.id,
                "date": date_str(m.date),
                "neck_cm": m.neck_cm,
                "waist_cm": m.waist_cm,
                "hips_cm": m.hips_cm,
                "body_fat_pct": m.body_fat_pct,
                "lbm_kg": m.lbm_kg,
                "source": "navy",
                "source_label": "Navy",
                "note": m.note,
            }),
        ));
    }
    if include_bia {
        for s in &bc_scans {
            let values = scan_metrics_as_values(&s.metrics);
            let bf_val = body_metrics::body_fat_pct_from_scan(&values);
            let lbm_val = body_metrics::lbm_from_scan(&values, None);
            if bf_val.is_some() || lbm_val.is_some() {
                unified.push((
                    s.date,
                    json!({
                        "id": s.id,
                        "date": date_str(s.date),
                        "neck_cm": null,
                        "waist_cm": null,
                        "hips_cm": null,
                        "body_fat_pct": bf_val,
                        "lbm_kg": lbm_val,
                        "source": "scan",
                        "source_label": s.device.clone().filter(|d| !d.is_empty()).unwrap_or_else(|| "InBody".to_string()),
                        "note": s.note,
                    }),
                ));
            }
        }
    }
    // Stable reverse-date order (newest first).
    unified.sort_by_key(|a| std::cmp::Reverse(a.0));
    let sorted_unified: Vec<Value> = unified.iter().map(|(_, v)| v.clone()).collect();

    let bf = resolve_body_fat(&bc_scans, &measurements, &body_fat_source_setting());
    let latest_bf = bf
        .primary
        .as_ref()
        .map(|r| json!(r.pct))
        .unwrap_or(Value::Null);
    let latest_bf_source = bf
        .primary
        .as_ref()
        .map(|r| json!(r.source_label))
        .unwrap_or(Value::Null);
    let latest_bf_date = bf
        .primary
        .as_ref()
        .map(|r| json!(date_str(r.date)))
        .unwrap_or(Value::Null);
    let secondary_bf = bf
        .secondary
        .as_ref()
        .map(|r| {
            json!({
                "pct": r.pct,
                "source": r.source_label,
                "date": date_str(r.date),
            })
        })
        .unwrap_or(Value::Null);

    let headline_metrics = match bc_latest {
        Some(scan) => Value::Array(headline_rows(&scan.metrics, lang)),
        None => Value::Array(Vec::new()),
    };

    let mut scans_out = Vec::with_capacity(bc_scans.len());
    for s in &bc_scans {
        let metrics: Vec<Value> = s
            .metrics
            .iter()
            .map(|m| {
                json!({
                    "id": m.id,
                    "metric_key": m.metric_key,
                    "label": m.label,
                    "value": m.value,
                    "unit": body_metrics::display_unit(
                        if m.metric_key.is_empty() { None } else { Some(m.metric_key.as_str()) },
                        lang,
                        m.unit.as_deref(),
                    ),
                    "ref_low": m.ref_low,
                    "ref_high": m.ref_high,
                    "segment": m.segment,
                    "category": m.category,
                })
            })
            .collect();
        scans_out.push(json!({
            "id": s.id,
            "date": date_str(s.date),
            "device": s.device,
            "file_key": s.file_key,
            "note": s.note,
            "metrics_count": s.metrics.len(),
            "metrics": metrics,
        }));
    }

    let mut photos_out = Vec::with_capacity(photos.len());
    for p in &photos {
        let urls = vitals_media::photo_derivatives::photo_urls(&p.file_key);
        let mut obj = Map::new();
        obj.insert("id".to_string(), json!(p.id));
        obj.insert("date".to_string(), json!(date_str(p.date)));
        obj.insert("file_key".to_string(), json!(p.file_key));
        for (k, v) in urls {
            obj.insert(k, Value::String(v));
        }
        obj.insert("note".to_string(), json!(p.note));
        photos_out.push(Value::Object(obj));
    }

    let noise_out: Vec<Value> = noise_markers
        .iter()
        .map(|n| {
            json!({
                "id": n.id,
                "start_date": date_str(n.start_date),
                "end_date": opt_date_str(n.end_date),
                "reason": n.reason,
                "direction": n.direction,
            })
        })
        .collect();

    let latest_kg = weights.last().map(|w| w.weight_kg);
    let average7 = series
        .get("trend_ma")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.last())
        .and_then(|p| p.get("weight_kg"))
        .and_then(|v| v.as_f64());
    let week_delta = series.get("weekly_delta").cloned().unwrap_or(Value::Null);

    Ok(json!({
        "latest_kg": latest_kg,
        "average7": average7,
        "body_fat_pct": latest_bf,
        "body_fat_source": latest_bf_source,
        "body_fat_date": latest_bf_date,
        "body_fat_secondary": secondary_bf,
        "week_delta_kg": week_delta,
        "height_cm": height_cm,
        "sex": sex,
        "body_comp_enabled": include_bia,
        "llm_configured": llm_configured(),
        "headline_metrics": headline_metrics,
        "measurements": sorted_unified,
        "scans": scans_out,
        "photos": photos_out,
        "noise_markers": noise_out,
    }))
}
