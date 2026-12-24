//! HRT cycle templates — save a cycle's plan as a reusable, shareable recipe.

use crate::hrt_cycle_service;
use crate::models::{HrtCycle, HrtCycleTemplate, HrtCycleTemplateItem};
use crate::util::py_str_value;
use jiff::civil::Date;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_core::enums::{CYCLE_KINDS, DOSE_UNITS};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::timeutils::db_now;

pub const EXPORT_FORMAT: &str = "vitals.hrt_cycle_template";
pub const EXPORT_VERSION: i64 = 1;
const MAX_ITEMS: usize = 50;

async fn template_items(
    conn: &mut Conn,
    template_id: i64,
) -> CoreResult<Vec<HrtCycleTemplateItem>> {
    let rows = conn
        .query_all(
            "SELECT * FROM hrt_cycle_template_items WHERE template_id = ? ORDER BY id ASC",
            vitals_core::params![template_id],
        )
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(crate::models::hrt_template_item_from_row(row)?);
    }
    Ok(out)
}

async fn template_items_for_templates(
    conn: &mut Conn,
    template_ids: &[i64],
) -> CoreResult<HashMap<i64, Vec<HrtCycleTemplateItem>>> {
    let mut map: HashMap<i64, Vec<HrtCycleTemplateItem>> = HashMap::new();
    if template_ids.is_empty() {
        return Ok(map);
    }
    let placeholders = vec!["?"; template_ids.len()].join(", ");
    let sql = format!(
        "SELECT * FROM hrt_cycle_template_items WHERE template_id IN ({placeholders}) ORDER BY id ASC"
    );
    let params: Vec<SqlVal> = template_ids.iter().copied().map(SqlVal::Int).collect();
    let rows = conn.query_all(&sql, params).await?;
    for row in &rows {
        let item = crate::models::hrt_template_item_from_row(row)?;
        map.entry(item.template_id).or_default().push(item);
    }
    Ok(map)
}

async fn template_by_id(conn: &mut Conn, template_id: i64) -> CoreResult<Option<HrtCycleTemplate>> {
    let Some(row) = conn
        .query_one(
            "SELECT * FROM hrt_cycle_templates WHERE id = ?",
            vitals_core::params![template_id],
        )
        .await?
    else {
        return Ok(None);
    };
    let mut template = crate::models::hrt_template_from_row(&row)?;
    template.items = template_items(conn, template.id).await?;
    Ok(Some(template))
}

// ── CRUD ──────────────────────────────────────────────────────────────────────

pub async fn list_templates(conn: &mut Conn) -> CoreResult<Vec<HrtCycleTemplate>> {
    let rows = conn
        .query_all(
            "SELECT * FROM hrt_cycle_templates WHERE domain = ? ORDER BY name ASC",
            vitals_core::params!["hrt"],
        )
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    let mut ids = Vec::with_capacity(rows.len());
    for row in &rows {
        let template = crate::models::hrt_template_from_row(row)?;
        ids.push(template.id);
        out.push(template);
    }
    let mut items_map = template_items_for_templates(conn, &ids).await?;
    for template in &mut out {
        if let Some(items) = items_map.remove(&template.id) {
            template.items = items;
        }
    }
    Ok(out)
}

pub async fn get_template(
    conn: &mut Conn,
    template_id: i64,
) -> CoreResult<Option<HrtCycleTemplate>> {
    template_by_id(conn, template_id).await
}

pub async fn delete_template(conn: &mut Conn, template_id: i64) -> CoreResult<bool> {
    let exists = conn
        .query_one(
            "SELECT id FROM hrt_cycle_templates WHERE id = ?",
            vitals_core::params![template_id],
        )
        .await?
        .is_some();
    if !exists {
        return Ok(false);
    }
    conn.execute(
        "DELETE FROM hrt_cycle_template_items WHERE template_id = ?",
        vitals_core::params![template_id],
    )
    .await?;
    let affected = conn
        .execute(
            "DELETE FROM hrt_cycle_templates WHERE id = ?",
            vitals_core::params![template_id],
        )
        .await?;
    Ok(affected > 0)
}

// ── Save / apply ──────────────────────────────────────────────────────────────

/// Snapshot a cycle's plan into a new template (by value).
pub async fn save_cycle_as_template(
    conn: &mut Conn,
    cycle_id: i64,
    name: &str,
    note: Option<&str>,
) -> CoreResult<Option<HrtCycleTemplate>> {
    let Some(row) = conn
        .query_one(
            "SELECT * FROM hrt_cycles WHERE id = ?",
            vitals_core::params![cycle_id],
        )
        .await?
    else {
        return Ok(None);
    };
    let mut cycle = crate::models::hrt_cycle_from_row(&row)?;
    let item_rows = conn
        .query_all(
            "SELECT * FROM hrt_cycle_items WHERE cycle_id = ? ORDER BY id ASC",
            vitals_core::params![cycle.id],
        )
        .await?;
    for item_row in &item_rows {
        cycle
            .items
            .push(crate::models::hrt_cycle_item_from_row(item_row)?);
    }

    let name = name.trim();
    if name.is_empty() {
        return Err(CoreError::Validation(
            "template name is required".to_string(),
        ));
    }
    if cycle.items.is_empty() {
        return Err(CoreError::Validation(
            "cycle has no compounds to save".to_string(),
        ));
    }
    let now = db_now();
    let template_id = conn
        .insert(
            "INSERT INTO hrt_cycle_templates (domain, source, name, kind, note, created_at, \
             updated_at) VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::from("hrt"),
                SqlVal::from("manual"),
                SqlVal::from(name),
                SqlVal::from(cycle.kind.as_str()),
                SqlVal::text_opt(note.map(|s| s.to_string())),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    for item in &cycle.items {
        conn.insert(
            "INSERT INTO hrt_cycle_template_items (template_id, compound_key, unit, \
             start_offset_days, schedule, note, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::Int(template_id),
                SqlVal::from(item.compound_key.as_str()),
                SqlVal::from(item.unit.as_str()),
                SqlVal::Int(item.start_offset_days),
                SqlVal::Json(item.schedule.clone()),
                SqlVal::text_opt(item.note.clone()),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    }
    template_by_id(conn, template_id).await
}

/// Materialize a template into a real cycle starting on `start_date`.
pub async fn create_cycle_from_template(
    conn: &mut Conn,
    template_id: i64,
    start_date: Date,
    name: Option<&str>,
) -> CoreResult<Option<HrtCycle>> {
    let Some(template) = template_by_id(conn, template_id).await? else {
        return Ok(None);
    };
    let name_value = name.map(str::trim).filter(|s| !s.is_empty());
    let cycle_name = name_value.unwrap_or(template.name.as_str());
    let cycle = hrt_cycle_service::add_cycle(
        conn,
        &template.kind,
        start_date,
        Some(cycle_name),
        None,
        template.note.as_deref(),
    )
    .await?;
    for item in &template.items {
        hrt_cycle_service::add_cycle_item(
            conn,
            cycle.id,
            &item.compound_key,
            &item.schedule,
            Some(&item.unit),
            item.start_offset_days,
            item.note.as_deref(),
        )
        .await?;
    }
    // Return the materialized cycle with its freshly-inserted items.
    let rows = conn
        .query_all(
            "SELECT * FROM hrt_cycle_items WHERE cycle_id = ? ORDER BY id ASC",
            vitals_core::params![cycle.id],
        )
        .await?;
    let mut cycle = cycle;
    for row in &rows {
        cycle
            .items
            .push(crate::models::hrt_cycle_item_from_row(row)?);
    }
    Ok(Some(cycle))
}

// ── Share: portable JSON ──────────────────────────────────────────────────────

fn py_json_dumps_sorted(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_default(),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_json_dumps_sorted).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    format!(
                        "{}: {}",
                        serde_json::to_string(k).unwrap_or_default(),
                        py_json_dumps_sorted(&map[k])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// Content identity of a template — what makes two imports "the same".
pub fn signature(
    kind: &str,
    items: &[HrtCycleTemplateItem],
) -> (String, Vec<(String, String, i64, String)>) {
    let item_sig = items
        .iter()
        .map(|it| {
            (
                it.compound_key.clone(),
                it.unit.clone(),
                it.start_offset_days,
                py_json_dumps_sorted(&it.schedule),
            )
        })
        .collect();
    (kind.to_string(), item_sig)
}

fn signature_for_clean(
    kind: &str,
    items: &[CleanTemplateItem],
) -> (String, Vec<(String, String, i64, String)>) {
    let item_sig = items
        .iter()
        .map(|it| {
            (
                it.compound_key.clone(),
                it.unit.clone(),
                it.start_offset_days,
                py_json_dumps_sorted(&it.schedule),
            )
        })
        .collect();
    (kind.to_string(), item_sig)
}

/// A template as a portable dict.
pub fn export_template(template: &HrtCycleTemplate) -> Value {
    let items: Vec<Value> = template
        .items
        .iter()
        .map(|item| {
            json!({
                "compound_key": item.compound_key.clone(),
                "unit": item.unit.clone(),
                "start_offset_days": item.start_offset_days,
                "schedule": item.schedule.clone(),
                "note": item.note.clone(),
            })
        })
        .collect();
    json!({
        "format": EXPORT_FORMAT,
        "version": EXPORT_VERSION,
        "name": template.name.clone(),
        "kind": template.kind.clone(),
        "note": template.note.clone(),
        "items": items,
    })
}

/// `json.dumps(export_template(...), ensure_ascii=False, indent=2)`.
pub fn export_template_json(template: &HrtCycleTemplate) -> String {
    serde_json::to_string_pretty(&export_template(template)).unwrap_or_default()
}

#[derive(Debug, Clone)]
struct CleanTemplateItem {
    compound_key: String,
    unit: String,
    start_offset_days: i64,
    schedule: Value,
    note: Option<String>,
}

pub enum TemplatePayload {
    Object(Value),
    Text(String),
}

impl From<Value> for TemplatePayload {
    fn from(value: Value) -> Self {
        TemplatePayload::Object(value)
    }
}

impl From<&Value> for TemplatePayload {
    fn from(value: &Value) -> Self {
        TemplatePayload::Object(value.clone())
    }
}

impl From<String> for TemplatePayload {
    fn from(value: String) -> Self {
        TemplatePayload::Text(value)
    }
}

impl From<&str> for TemplatePayload {
    fn from(value: &str) -> Self {
        TemplatePayload::Text(value.to_string())
    }
}

/// Validate a pasted share payload and save it as a new local template.
pub async fn import_template(
    conn: &mut Conn,
    payload: impl Into<TemplatePayload>,
) -> CoreResult<HrtCycleTemplate> {
    let payload = match payload.into() {
        TemplatePayload::Object(value) => value,
        TemplatePayload::Text(text) => serde_json::from_str::<Value>(&text)
            .map_err(|e| CoreError::Validation(format!("not valid JSON: {e}")))?,
    };
    let Value::Object(payload_map) = &payload else {
        return Err(CoreError::Validation(
            "payload must be a JSON object".to_string(),
        ));
    };
    if payload_map.get("format").and_then(|v| v.as_str()) != Some(EXPORT_FORMAT) {
        return Err(CoreError::Validation(format!(
            "unrecognized format — expected '{}'",
            EXPORT_FORMAT
        )));
    }
    let version = match payload_map.get("version") {
        None | Some(Value::Null) => 0,
        Some(Value::Number(n)) => n
            .as_i64()
            .ok_or_else(|| CoreError::Validation("version must be a number".to_string()))?,
        Some(_) => {
            return Err(CoreError::Validation(
                "version must be a number".to_string(),
            ));
        }
    };
    if version < 1 || version > EXPORT_VERSION {
        return Err(CoreError::Validation(format!(
            "unsupported version {} (this app reads up to {})",
            version, EXPORT_VERSION
        )));
    }

    let name_raw = match payload_map.get("name") {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => {
            return Err(CoreError::Validation(
                "template name must be a string".to_string(),
            ));
        }
    };
    let name: String = name_raw.trim().chars().take(128).collect();
    if name.is_empty() {
        return Err(CoreError::Validation(
            "template name is required".to_string(),
        ));
    }
    let kind = match payload_map.get("kind") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_string(),
        Some(_) => {
            return Err(CoreError::Validation(
                "cycle kind must be a string".to_string(),
            ));
        }
    };
    if !CYCLE_KINDS.contains(&kind.as_str()) {
        return Err(CoreError::Validation(format!(
            "unknown cycle kind '{}'",
            kind
        )));
    }
    let raw_items = match payload_map.get("items") {
        Some(Value::Array(items)) => items,
        _ => {
            return Err(CoreError::Validation(
                "items must be a non-empty list".to_string(),
            ));
        }
    };
    if raw_items.is_empty() {
        return Err(CoreError::Validation(
            "items must be a non-empty list".to_string(),
        ));
    }
    if raw_items.len() > MAX_ITEMS {
        return Err(CoreError::Validation(format!(
            "too many items (max {})",
            MAX_ITEMS
        )));
    }

    let mut requested_keys: Vec<String> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    for raw in raw_items {
        if let Some(key) = raw
            .as_object()
            .and_then(|m| m.get("compound_key"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if seen_keys.insert(key.to_string()) {
                requested_keys.push(key.to_string());
            }
        }
    }
    let mut known_units: HashMap<String, String> = HashMap::new();
    if !requested_keys.is_empty() {
        let placeholders = vec!["?"; requested_keys.len()].join(", ");
        let sql = format!("SELECT key, dose_unit FROM hrt_compounds WHERE key IN ({placeholders})");
        let params: Vec<SqlVal> = requested_keys
            .iter()
            .map(|k| SqlVal::from(k.as_str()))
            .collect();
        let rows = conn.query_all(&sql, params).await?;
        for row in &rows {
            if let Some(k) = row.str("key") {
                let unit = row
                    .str("dose_unit")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "mg".to_string());
                known_units.insert(k, unit);
            }
        }
    }

    let mut clean_items: Vec<CleanTemplateItem> = Vec::with_capacity(raw_items.len());
    let mut missing: Vec<String> = Vec::new();
    for (idx, raw) in raw_items.iter().enumerate() {
        let where_ = format!("item {}", idx + 1);
        let Value::Object(raw_map) = raw else {
            return Err(CoreError::Validation(format!(
                "{where_}: must be an object"
            )));
        };
        let key = match raw_map.get("compound_key") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.trim().to_string(),
            Some(_) => {
                return Err(CoreError::Validation(format!(
                    "{where_}: compound_key must be a string"
                )));
            }
        };
        if key.is_empty() {
            return Err(CoreError::Validation(format!(
                "{where_}: compound_key is required"
            )));
        }
        let Some(default_unit) = known_units.get(&key) else {
            missing.push(key);
            continue;
        };
        let unit = match raw_map.get("unit") {
            None | Some(Value::Null) => default_unit.clone(),
            Some(Value::String(s)) => {
                let normalized = s.trim().to_lowercase();
                if normalized.is_empty() {
                    default_unit.clone()
                } else {
                    normalized
                }
            }
            Some(_) => {
                return Err(CoreError::Validation(format!(
                    "{where_}: unit must be a string"
                )));
            }
        };
        if !DOSE_UNITS.contains(&unit.as_str()) {
            return Err(CoreError::Validation(format!(
                "{where_}: unknown unit '{}'",
                unit
            )));
        }
        let offset = match raw_map.get("start_offset_days") {
            None | Some(Value::Null) => 0,
            Some(Value::Number(n)) => n.as_i64().ok_or_else(|| {
                CoreError::Validation(format!("{where_}: start_offset_days must be an integer"))
            })?,
            Some(_) => {
                return Err(CoreError::Validation(format!(
                    "{where_}: start_offset_days must be an integer"
                )));
            }
        };
        if offset < 0 {
            return Err(CoreError::Validation(format!(
                "{where_}: start_offset_days must be >= 0"
            )));
        }
        let schedule_value = raw_map.get("schedule").cloned().unwrap_or(Value::Null);
        let schedule = hrt_cycle_service::validate_schedule(&schedule_value)
            .map_err(|e| CoreError::Validation(format!("{where_}: {e}")))?;
        let note = match raw_map.get("note") {
            None | Some(Value::Null) => None,
            Some(v) => Some(py_str_value(v)),
        };
        clean_items.push(CleanTemplateItem {
            compound_key: key,
            unit,
            start_offset_days: offset,
            schedule: Value::Array(schedule),
            note,
        });
    }
    if !missing.is_empty() {
        return Err(CoreError::Validation(format!(
            "unknown compound keys (not in this instance's catalog): {}",
            missing.join(", ")
        )));
    }

    let existing = list_templates(conn).await?;
    let new_sig = signature_for_clean(&kind, &clean_items);
    for tp in &existing {
        if tp.name == name && signature(&tp.kind, &tp.items) == new_sig {
            return Err(CoreError::Validation(format!(
                "an identical template '{}' is already imported",
                name
            )));
        }
    }
    let mut final_name = name.clone();
    let taken: Vec<String> = existing.iter().map(|tp| tp.name.clone()).collect();
    if taken.iter().any(|n| n == &name) {
        let base: String = name.chars().take(118).collect();
        let mut n = 2;
        loop {
            let candidate = format!("{} ({})", base, n);
            if !taken
                .iter()
                .any(|existing_name| existing_name == &candidate)
            {
                final_name = candidate;
                break;
            }
            n += 1;
        }
    }

    let note = payload_map
        .get("note")
        .filter(|v| !v.is_null())
        .map(py_str_value);
    let now = db_now();
    let template_id = conn
        .insert(
            "INSERT INTO hrt_cycle_templates (domain, source, name, kind, note, created_at, \
             updated_at) VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::from("hrt"),
                SqlVal::from("manual"),
                SqlVal::from(final_name.as_str()),
                SqlVal::from(kind.as_str()),
                SqlVal::text_opt(note),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    for item in &clean_items {
        conn.insert(
            "INSERT INTO hrt_cycle_template_items (template_id, compound_key, unit, \
             start_offset_days, schedule, note, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::Int(template_id),
                SqlVal::from(item.compound_key.as_str()),
                SqlVal::from(item.unit.as_str()),
                SqlVal::Int(item.start_offset_days),
                SqlVal::Json(item.schedule.clone()),
                SqlVal::text_opt(item.note.clone()),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    }
    template_by_id(conn, template_id)
        .await?
        .ok_or_else(|| CoreError::Internal("inserted template not found".to_string()))
}
