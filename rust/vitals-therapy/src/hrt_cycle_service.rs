//! HRT cycles — protocol plans, the schedule engine, and the active-release
//! model.

use crate::hrt_service;
use crate::models::{HrtCompound, HrtCycle, HrtCycleItem};
use crate::util::{parse_py_float, parse_py_int, py_truthy, round_to};
use jiff::civil::Date;
use jiff::{Span, ToSpan};
use serde_json::{json, Map, Value};
use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_core::enums::CYCLE_KINDS;
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::timeutils::{db_now, today_local};

use std::collections::HashMap;

const MAX_ADMIN_PER_SEGMENT: i64 = 100_000;
const MIN_INTERVAL_DAYS: f64 = 0.01;
const MAX_INTERVAL_DAYS: f64 = 365.0;
const MAX_SEGMENT_DURATION_DAYS: i64 = 3650;
const DEFAULT_RELEASE_LOOKBACK_DAYS: i64 = 365;

fn get_not_null<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    map.get(key).filter(|v| !v.is_null())
}

/// Validate a segment list and return a normalized copy (known keys only,
/// numbers coerced). Mirrors `hrt_cycle_service.validate_schedule`.
pub fn validate_schedule(schedule: &Value) -> CoreResult<Vec<Value>> {
    let Value::Array(segments) = schedule else {
        return Err(CoreError::Validation(
            "schedule must be a non-empty list of segments".to_string(),
        ));
    };
    if segments.is_empty() {
        return Err(CoreError::Validation(
            "schedule must be a non-empty list of segments".to_string(),
        ));
    }
    let mut out = Vec::with_capacity(segments.len());
    let last_idx = segments.len() - 1;
    for (idx, seg) in segments.iter().enumerate() {
        let where_ = format!("segment {}", idx + 1);
        let Value::Object(seg_map) = seg else {
            return Err(CoreError::Validation(format!(
                "{where_}: must be an object"
            )));
        };
        let mut clean = Map::new();
        let is_flat = get_not_null(seg_map, "dose").is_some();
        let is_ramp = get_not_null(seg_map, "dose_start").is_some()
            || get_not_null(seg_map, "dose_end").is_some();
        if is_flat == is_ramp {
            return Err(CoreError::Validation(format!(
                "{where_}: give either dose (flat) or dose_start+dose_end (ramp)"
            )));
        }
        if is_flat {
            let parsed = seg_map.get("dose").and_then(parse_py_float);
            match parsed {
                Some(dose) if dose.is_finite() && dose > 0.0 => {
                    clean.insert("dose".to_string(), json!(dose));
                }
                _ => {
                    return Err(CoreError::Validation(format!(
                        "{where_}: doses must be positive numbers"
                    )));
                }
            }
        } else {
            let start = seg_map.get("dose_start").and_then(parse_py_float);
            let end = seg_map.get("dose_end").and_then(parse_py_float);
            let (Some(start), Some(end)) = (start, end) else {
                return Err(CoreError::Validation(format!(
                    "{where_}: doses must be positive numbers"
                )));
            };
            if !start.is_finite() || !end.is_finite() || start <= 0.0 || end <= 0.0 {
                return Err(CoreError::Validation(format!(
                    "{where_}: doses must be positive numbers"
                )));
            }
            clean.insert("dose_start".to_string(), json!(start));
            clean.insert("dose_end".to_string(), json!(end));
            if let Some(step_val) = get_not_null(seg_map, "step") {
                let Some(step) = parse_py_float(step_val) else {
                    return Err(CoreError::Validation(format!(
                        "{where_}: doses must be positive numbers"
                    )));
                };
                if !step.is_finite() {
                    return Err(CoreError::Validation(format!(
                        "{where_}: doses must be positive numbers"
                    )));
                }
                clean.insert("step".to_string(), json!(step.abs()));
            }
            if let Some(every_val) = get_not_null(seg_map, "step_every_days") {
                let Some(every) = parse_py_float(every_val) else {
                    return Err(CoreError::Validation(format!(
                        "{where_}: doses must be positive numbers"
                    )));
                };
                if !every.is_finite() || every <= 0.0 {
                    return Err(CoreError::Validation(format!(
                        "{where_}: doses must be positive numbers"
                    )));
                }
                clean.insert("step_every_days".to_string(), json!(every));
            }
        }
        let interval_value = match seg_map.get("interval_days") {
            Some(v) if py_truthy(v) => Some(v),
            _ => None,
        };
        let interval = match interval_value {
            None => 1.0,
            Some(v) => match parse_py_float(v) {
                Some(n)
                    if n.is_finite() && (MIN_INTERVAL_DAYS..=MAX_INTERVAL_DAYS).contains(&n) =>
                {
                    n
                }
                _ => {
                    return Err(CoreError::Validation(format!(
                        "{where_}: interval_days must be a positive number"
                    )));
                }
            },
        };
        clean.insert("interval_days".to_string(), json!(interval));

        if let Some(dur_val) = get_not_null(seg_map, "duration_days") {
            let Some(dur) = parse_py_int(dur_val) else {
                return Err(CoreError::Validation(format!(
                    "{where_}: duration_days must be a positive integer"
                )));
            };
            if dur <= 0 || dur > MAX_SEGMENT_DURATION_DAYS {
                return Err(CoreError::Validation(format!(
                    "{where_}: duration_days must be a positive integer"
                )));
            }
            clean.insert("duration_days".to_string(), json!(dur));
        } else if idx != last_idx {
            return Err(CoreError::Validation(format!(
                "{where_}: only the last segment may omit duration_days"
            )));
        }
        out.push(Value::Object(clean));
    }
    Ok(out)
}

/// Dose for an administration `elapsed_days` into its segment.
pub fn dose_at(seg: &Value, elapsed_days: f64, interval: f64) -> f64 {
    let Some(seg_map) = seg.as_object() else {
        return 0.0;
    };
    if let Some(dose) = get_not_null(seg_map, "dose") {
        return parse_py_float(dose).unwrap_or(0.0);
    }
    let start = get_not_null(seg_map, "dose_start")
        .and_then(parse_py_float)
        .unwrap_or(0.0);
    let finish = get_not_null(seg_map, "dose_end")
        .and_then(parse_py_float)
        .unwrap_or(0.0);
    let step = match get_not_null(seg_map, "step") {
        Some(v) => parse_py_float(v).unwrap_or(0.0).abs(),
        None => 0.0,
    };
    let every_raw = match get_not_null(seg_map, "step_every_days") {
        Some(v) if py_truthy(v) => parse_py_float(v).unwrap_or(0.0),
        _ => {
            if interval != 0.0 {
                interval
            } else {
                1.0
            }
        }
    };
    let every = if every_raw > 0.0 {
        every_raw
    } else if interval != 0.0 {
        interval
    } else {
        1.0
    };
    let n = if step > 0.0 {
        (elapsed_days / every).floor() as i64
    } else {
        0
    };
    let direction = if finish >= start { 1.0 } else { -1.0 };
    let value = start + direction * step * n as f64;
    let (low, high) = if start <= finish {
        (start, finish)
    } else {
        (finish, start)
    };
    value.max(low).min(high)
}

fn interval_or_one(seg_map: &Map<String, Value>) -> f64 {
    let raw = match seg_map.get("interval_days") {
        Some(v) if py_truthy(v) => parse_py_float(v).unwrap_or(1.0),
        _ => 1.0,
    };
    if raw <= 0.0 {
        1.0
    } else {
        raw
    }
}

/// Expand a segment list into `(date, dose)` planned administrations within
/// `[start, end]`, off a fixed grid anchored at `anchor`.
pub fn expand_schedule(
    schedule: Option<&Value>,
    anchor: Date,
    start: Date,
    end: Date,
) -> Vec<(Date, f64)> {
    let mut out = Vec::new();
    let Some(Value::Array(segments)) = schedule else {
        return out;
    };
    if segments.is_empty() {
        return out;
    }
    let total_window = (end - anchor).get_days() as i64;
    let mut seg_offset: i64 = 0;
    let last_idx = segments.len() - 1;
    for (idx, seg) in segments.iter().enumerate() {
        let Some(seg_map) = seg.as_object() else {
            continue;
        };
        let interval = interval_or_one(seg_map);
        if !interval.is_finite() || interval < MIN_INTERVAL_DAYS {
            break;
        }
        let duration = seg_map
            .get("duration_days")
            .and_then(parse_py_int)
            .filter(|d| *d > 0 && *d <= MAX_SEGMENT_DURATION_DAYS);
        let is_last = idx == last_idx;
        if duration.is_none() && !is_last {
            continue;
        }
        let seg_span = match duration {
            Some(d) => d as f64,
            None => (total_window - seg_offset) as f64 + 1.0,
        };
        if !seg_span.is_finite() || seg_span <= 0.0 {
            break;
        }
        let mut k: i64 = 0;
        while k < MAX_ADMIN_PER_SEGMENT {
            let elapsed = k as f64 * interval;
            if !elapsed.is_finite() || elapsed >= seg_span {
                break;
            }
            let rounded = elapsed.round_ties_even() as i64;
            let Some(total_days) = seg_offset.checked_add(rounded) else {
                break;
            };
            let Some(adm_date) = Span::new()
                .try_days(total_days)
                .ok()
                .and_then(|s| anchor.checked_add(s).ok())
            else {
                break;
            };
            if adm_date > end {
                break;
            }
            if adm_date >= start {
                out.push((adm_date, dose_at(seg, elapsed, interval)));
            }
            k += 1;
        }
        if let Some(d) = duration {
            seg_offset = match seg_offset.checked_add(d) {
                Some(next) => next,
                None => break,
            };
        } else {
            break;
        }
    }
    out
}

/// Expand an item's schedule off the cycle anchor shifted by the item's own
/// `start_offset_days`.
pub fn expand_item_schedule(
    item: &HrtCycleItem,
    anchor: Date,
    start: Date,
    end: Date,
) -> Vec<(Date, f64)> {
    let offset = item.start_offset_days;
    expand_schedule(Some(&item.schedule), anchor + offset.days(), start, end)
}

// ── Cycle CRUD ────────────────────────────────────────────────────────────────

async fn cycle_items(conn: &mut Conn, cycle_id: i64) -> CoreResult<Vec<HrtCycleItem>> {
    let rows = conn
        .query_all(
            "SELECT * FROM hrt_cycle_items WHERE cycle_id = ? ORDER BY id ASC",
            vitals_core::params![cycle_id],
        )
        .await?;
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        items.push(crate::models::hrt_cycle_item_from_row(row)?);
    }
    Ok(items)
}

async fn cycle_items_for_cycles(
    conn: &mut Conn,
    cycle_ids: &[i64],
) -> CoreResult<HashMap<i64, Vec<HrtCycleItem>>> {
    let mut map: HashMap<i64, Vec<HrtCycleItem>> = HashMap::new();
    if cycle_ids.is_empty() {
        return Ok(map);
    }
    let placeholders = vec!["?"; cycle_ids.len()].join(", ");
    let sql =
        format!("SELECT * FROM hrt_cycle_items WHERE cycle_id IN ({placeholders}) ORDER BY id ASC");
    let params: Vec<SqlVal> = cycle_ids.iter().copied().map(SqlVal::Int).collect();
    let rows = conn.query_all(&sql, params).await?;
    for row in &rows {
        let item = crate::models::hrt_cycle_item_from_row(row)?;
        map.entry(item.cycle_id).or_default().push(item);
    }
    Ok(map)
}

async fn cycle_by_id(conn: &mut Conn, cycle_id: i64) -> CoreResult<Option<HrtCycle>> {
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
    cycle.items = cycle_items(conn, cycle.id).await?;
    Ok(Some(cycle))
}

pub async fn list_cycles(conn: &mut Conn) -> CoreResult<Vec<HrtCycle>> {
    let rows = conn
        .query_all(
            "SELECT * FROM hrt_cycles WHERE domain = ? ORDER BY start_date DESC",
            vitals_core::params!["hrt"],
        )
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    let mut ids = Vec::with_capacity(rows.len());
    for row in &rows {
        let cycle = crate::models::hrt_cycle_from_row(row)?;
        ids.push(cycle.id);
        out.push(cycle);
    }
    let mut items_map = cycle_items_for_cycles(conn, &ids).await?;
    for cycle in &mut out {
        if let Some(items) = items_map.remove(&cycle.id) {
            cycle.items = items;
        }
    }
    Ok(out)
}

/// The cycle covering `on_date` (today by default). Newest match wins
/// (`start_date DESC, id DESC`).
pub async fn active_cycle(conn: &mut Conn, on_date: Option<Date>) -> CoreResult<Option<HrtCycle>> {
    let day = on_date.unwrap_or_else(today_local);
    let Some(row) = conn
        .query_one(
            "SELECT * FROM hrt_cycles \
             WHERE domain = ? AND start_date <= ? AND (end_date IS NULL OR end_date >= ?) \
             ORDER BY start_date DESC, id DESC LIMIT 1",
            vitals_core::params!["hrt", day, day],
        )
        .await?
    else {
        return Ok(None);
    };
    let mut cycle = crate::models::hrt_cycle_from_row(&row)?;
    cycle.items = cycle_items(conn, cycle.id).await?;
    Ok(Some(cycle))
}

/// Create a cycle. An open-ended one closes every other still-open cycle so at
/// most one protocol is current.
pub async fn add_cycle(
    conn: &mut Conn,
    kind: &str,
    start_date: Date,
    name: Option<&str>,
    end_date: Option<Date>,
    note: Option<&str>,
) -> CoreResult<HrtCycle> {
    let mut valid_kinds: Vec<&str> = CYCLE_KINDS.to_vec();
    valid_kinds.sort_unstable();
    if !valid_kinds.contains(&kind) {
        return Err(CoreError::Validation(format!(
            "kind must be one of: {}",
            valid_kinds.join(", ")
        )));
    }
    if let Some(end) = end_date {
        if end < start_date {
            return Err(CoreError::Validation(
                "end_date cannot be before the cycle's start date".to_string(),
            ));
        }
    }
    let now = db_now();
    if end_date.is_none() {
        let open_rows = conn
            .query_all(
                "SELECT id, start_date FROM hrt_cycles WHERE domain = ? AND end_date IS NULL",
                vitals_core::params!["hrt"],
            )
            .await?;
        let new_start_minus_one = start_date - 1.day();
        for row in &open_rows {
            let Some(id) = row.int("id") else { continue };
            let Some(open_start) = row.date("start_date") else {
                continue;
            };
            let closed_end = open_start.max(new_start_minus_one);
            conn.execute(
                "UPDATE hrt_cycles SET end_date = ?, updated_at = ? WHERE id = ?",
                vitals_core::params![closed_end, now, id],
            )
            .await?;
        }
    }
    let id = conn
        .insert(
            "INSERT INTO hrt_cycles (domain, source, name, kind, start_date, end_date, note, \
             created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::from("hrt"),
                SqlVal::from("manual"),
                SqlVal::text_opt(name.map(|s| s.to_string())),
                SqlVal::from(kind),
                SqlVal::Date(start_date),
                SqlVal::date_opt(end_date),
                SqlVal::text_opt(note.map(|s| s.to_string())),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    cycle_by_id(conn, id)
        .await?
        .ok_or_else(|| CoreError::Internal("inserted cycle not found".to_string()))
}

pub async fn add_cycle_item(
    conn: &mut Conn,
    cycle_id: i64,
    compound_key: &str,
    schedule: &Value,
    unit: Option<&str>,
    start_offset_days: i64,
    note: Option<&str>,
) -> CoreResult<Option<HrtCycleItem>> {
    let exists = conn
        .query_one(
            "SELECT id FROM hrt_cycles WHERE id = ?",
            vitals_core::params![cycle_id],
        )
        .await?
        .is_some();
    if !exists {
        return Ok(None);
    }
    let key = compound_key.trim();
    if key.is_empty() {
        return Err(CoreError::Validation(
            "compound_key is required".to_string(),
        ));
    }
    let normalized = Value::Array(validate_schedule(schedule)?);
    if start_offset_days < 0 {
        return Err(CoreError::Validation(
            "start_offset_days must be >= 0".to_string(),
        ));
    }
    let compound = hrt_service::get_compound(conn, key).await?;
    let resolved_unit = match unit {
        Some(u) if !u.is_empty() => u.to_string(),
        _ => match &compound {
            Some(c) => c.dose_unit.clone(),
            None => "mg".to_string(),
        },
    };
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO hrt_cycle_items (cycle_id, compound_id, compound_key, unit, \
             start_offset_days, schedule, note, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::Int(cycle_id),
                SqlVal::int_opt(compound.as_ref().map(|c| c.id)),
                SqlVal::from(key),
                SqlVal::from(resolved_unit.as_str()),
                SqlVal::Int(start_offset_days),
                SqlVal::Json(normalized),
                SqlVal::text_opt(note.map(|s| s.to_string())),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    let row = conn
        .query_one(
            "SELECT * FROM hrt_cycle_items WHERE id = ?",
            vitals_core::params![id],
        )
        .await?
        .ok_or_else(|| CoreError::Internal("inserted cycle item not found".to_string()))?;
    Ok(Some(crate::models::hrt_cycle_item_from_row(&row)?))
}

pub async fn update_cycle_item(
    conn: &mut Conn,
    item_id: i64,
    schedule: Option<&Value>,
    unit: Option<&str>,
    start_offset_days: Option<i64>,
    note: Option<&str>,
) -> CoreResult<Option<HrtCycleItem>> {
    let Some(row) = conn
        .query_one(
            "SELECT * FROM hrt_cycle_items WHERE id = ?",
            vitals_core::params![item_id],
        )
        .await?
    else {
        return Ok(None);
    };
    let mut item = crate::models::hrt_cycle_item_from_row(&row)?;
    let mut changed = false;
    if let Some(schedule) = schedule {
        item.schedule = Value::Array(validate_schedule(schedule)?);
        changed = true;
    }
    if let Some(unit) = unit {
        item.unit = unit.to_string();
        changed = true;
    }
    if let Some(offset) = start_offset_days {
        if offset < 0 {
            return Err(CoreError::Validation(
                "start_offset_days must be >= 0".to_string(),
            ));
        }
        item.start_offset_days = offset;
        changed = true;
    }
    if let Some(note) = note {
        item.note = if note.is_empty() {
            None
        } else {
            Some(note.to_string())
        };
        changed = true;
    }
    if changed {
        let now = db_now();
        conn.execute(
            "UPDATE hrt_cycle_items SET schedule = ?, unit = ?, start_offset_days = ?, \
             note = ?, updated_at = ? WHERE id = ?",
            vec![
                SqlVal::Json(item.schedule.clone()),
                SqlVal::from(item.unit.as_str()),
                SqlVal::Int(item.start_offset_days),
                SqlVal::text_opt(item.note.clone()),
                SqlVal::DateTime(now),
                SqlVal::Int(item_id),
            ],
        )
        .await?;
        let refreshed = conn
            .query_one(
                "SELECT * FROM hrt_cycle_items WHERE id = ?",
                vitals_core::params![item_id],
            )
            .await?
            .ok_or_else(|| CoreError::Internal("updated cycle item not found".to_string()))?;
        item = crate::models::hrt_cycle_item_from_row(&refreshed)?;
    }
    Ok(Some(item))
}

pub async fn close_cycle(
    conn: &mut Conn,
    cycle_id: i64,
    end_date: Date,
) -> CoreResult<Option<HrtCycle>> {
    let Some(cycle) = cycle_by_id(conn, cycle_id).await? else {
        return Ok(None);
    };
    if end_date < cycle.start_date {
        return Err(CoreError::Validation(
            "end_date cannot be before the cycle's start date".to_string(),
        ));
    }
    let now = db_now();
    conn.execute(
        "UPDATE hrt_cycles SET end_date = ?, updated_at = ? WHERE id = ?",
        vitals_core::params![end_date, now, cycle.id],
    )
    .await?;
    cycle_by_id(conn, cycle_id).await
}

pub async fn delete_cycle(conn: &mut Conn, cycle_id: i64) -> CoreResult<bool> {
    let exists = conn
        .query_one(
            "SELECT id FROM hrt_cycles WHERE id = ?",
            vitals_core::params![cycle_id],
        )
        .await?
        .is_some();
    if !exists {
        return Ok(false);
    }
    conn.execute(
        "DELETE FROM hrt_cycle_items WHERE cycle_id = ?",
        vitals_core::params![cycle_id],
    )
    .await?;
    let affected = conn
        .execute(
            "DELETE FROM hrt_cycles WHERE id = ?",
            vitals_core::params![cycle_id],
        )
        .await?;
    Ok(affected > 0)
}

pub async fn delete_cycle_item(conn: &mut Conn, item_id: i64) -> CoreResult<bool> {
    let affected = conn
        .execute(
            "DELETE FROM hrt_cycle_items WHERE id = ?",
            vitals_core::params![item_id],
        )
        .await?;
    Ok(affected > 0)
}

/// Planned administrations from the active cycle within `[start, end]`, one
/// entry per shot: `{date, compound_key, unit, dose}` (date is ISO string).
pub async fn planned_administrations(
    conn: &mut Conn,
    start: Date,
    end: Date,
    cycle: Option<&HrtCycle>,
) -> CoreResult<Vec<Value>> {
    let fetched = if cycle.is_none() {
        active_cycle(conn, None).await?
    } else {
        None
    };
    let Some(cycle) = cycle.or(fetched.as_ref()) else {
        return Ok(Vec::new());
    };
    let window_start = std::cmp::max(start, cycle.start_date);
    let window_end = match cycle.end_date {
        Some(end_date) => std::cmp::min(end, end_date),
        None => end,
    };
    let mut entries: Vec<(Date, Value)> = Vec::new();
    for item in &cycle.items {
        for (adm_date, dose) in
            expand_item_schedule(item, cycle.start_date, window_start, window_end)
        {
            entries.push((
                adm_date,
                json!({
                    "date": adm_date.to_string(),
                    "compound_key": item.compound_key,
                    "unit": item.unit,
                    "dose": dose,
                }),
            ));
        }
    }
    entries.sort_by_key(|(date, _)| *date);
    Ok(entries.into_iter().map(|(_, v)| v).collect())
}

// ── Active-release model ──────────────────────────────────────────────────────

/// Active-hormone mg an administration contributes to the release curve, or
/// `None` if it can't be modelled (non-mg unit, or no half-life/fraction).
pub fn active_mg(dose: f64, unit: &str, compound: Option<&HrtCompound>) -> Option<f64> {
    if unit != "mg" {
        return None;
    }
    let compound = compound?;
    let hl = compound.half_life_hours?;
    if hl == 0.0 {
        return None;
    }
    let fraction = compound.active_fraction;
    Some(dose * fraction)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReleaseContribution {
    pub adm_date: Date,
    pub active_mg: f64,
    pub half_life_days: f64,
    pub compound_class: String,
}

async fn actual_contributions(
    conn: &mut Conn,
    start: Date,
    end: Date,
) -> CoreResult<Vec<ReleaseContribution>> {
    let lookback_start = start - DEFAULT_RELEASE_LOOKBACK_DAYS.days();
    let rows = conn
        .query_all(
            "SELECT hrt_doses.date AS dose_date, hrt_doses.dose AS dose, \
             hrt_doses.unit AS unit, hrt_compounds.half_life_hours AS half_life_hours, \
             hrt_compounds.active_fraction AS active_fraction, \
             hrt_compounds.compound_class AS compound_class \
             FROM hrt_doses JOIN hrt_compounds ON hrt_doses.compound_id = hrt_compounds.id \
             WHERE hrt_doses.date >= ? AND hrt_doses.date <= ? ORDER BY hrt_doses.id ASC",
            vitals_core::params![lookback_start, end],
        )
        .await?;
    let mut out = Vec::new();
    for row in &rows {
        let unit = row.str("unit").unwrap_or_else(|| "mg".to_string());
        if unit != "mg" {
            continue;
        }
        let Some(dose) = row.float("dose") else {
            continue;
        };
        let Some(hl) = row.opt_float("half_life_hours") else {
            continue;
        };
        if hl == 0.0 {
            continue;
        }
        let fraction = row.opt_float("active_fraction").unwrap_or(1.0);
        let Some(date) = row.date("dose_date") else {
            continue;
        };
        let class = row.str("compound_class").unwrap_or_default();
        out.push(ReleaseContribution {
            adm_date: date,
            active_mg: dose * fraction,
            half_life_days: hl / 24.0,
            compound_class: class,
        });
    }
    Ok(out)
}

async fn planned_contributions(
    conn: &mut Conn,
    start: Date,
    end: Date,
    cycle: Option<&HrtCycle>,
) -> CoreResult<Vec<ReleaseContribution>> {
    let fetched = if cycle.is_none() {
        active_cycle(conn, None).await?
    } else {
        None
    };
    let Some(cycle) = cycle.or(fetched.as_ref()) else {
        return Ok(Vec::new());
    };
    let window_start = std::cmp::max(start, cycle.start_date);
    let window_end = match cycle.end_date {
        Some(end_date) => std::cmp::min(end, end_date),
        None => end,
    };
    let mut out = Vec::new();
    for item in &cycle.items {
        let Some(compound) = hrt_service::get_compound(conn, &item.compound_key).await? else {
            continue;
        };
        for (adm_date, dose) in
            expand_item_schedule(item, cycle.start_date, window_start, window_end)
        {
            let Some(active) = active_mg(dose, &item.unit, Some(&compound)) else {
                continue;
            };
            let Some(hl) = compound.half_life_hours else {
                continue;
            };
            out.push(ReleaseContribution {
                adm_date,
                active_mg: active,
                half_life_days: hl / 24.0,
                compound_class: compound.compound_class.clone(),
            });
        }
    }
    Ok(out)
}

/// Pure exponential-decay summation given a contribution list.
pub fn release_series_from_contributions(
    contributions: &[ReleaseContribution],
    start: Date,
    end: Date,
    step_days: i64,
) -> CoreResult<Vec<Value>> {
    if step_days <= 0 {
        return Err(CoreError::Validation(
            "step_days must be a positive integer".to_string(),
        ));
    }
    let mut series = Vec::new();
    let mut day = start;
    while day <= end {
        let mut total = 0.0f64;
        let mut by_class: Map<String, Value> = Map::new();
        let mut sums: std::collections::BTreeMap<&str, f64> = std::collections::BTreeMap::new();
        for c in contributions {
            if c.adm_date > day || !c.half_life_days.is_finite() || c.half_life_days <= 0.0 {
                continue;
            }
            if !c.active_mg.is_finite() {
                continue;
            }
            let delta_days = (day - c.adm_date).get_days() as f64;
            let remaining = c.active_mg * 0.5f64.powf(delta_days / c.half_life_days);
            total += remaining;
            *sums.entry(c.compound_class.as_str()).or_insert(0.0) += remaining;
        }
        for (class, value) in sums {
            by_class.insert(class.to_string(), json!(round_to(value, 2)));
        }
        series.push(json!({
            "date": day.to_string(),
            "total_mg": round_to(total, 2),
            "by_class": Value::Object(by_class),
        }));
        day += step_days.days();
    }
    Ok(series)
}

/// Daily active-hormone-in-body estimate over `[start, end]`.
pub async fn release_series(
    conn: &mut Conn,
    start: Date,
    end: Date,
    step_days: i64,
    include_planned: bool,
    cycle: Option<&HrtCycle>,
) -> CoreResult<Vec<Value>> {
    let mut contribs = actual_contributions(conn, start, end).await?;
    if include_planned {
        let today = today_local();
        let planned = planned_contributions(conn, today + 1.day(), end, cycle).await?;
        contribs.extend(planned);
    }
    release_series_from_contributions(&contribs, start, end, step_days)
}
