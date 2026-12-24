//! MCP tool handlers for `weight` (consolidated `get_weight_logs` / `save_weight`).

use jiff::civil::Date;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_core::db::DbRowHelpers;
use vitals_core::enums::Source;
use vitals_core::params;
use vitals_core::timeutils::today_local;
use vitals_runtime::AppState;
use vitals_weight::weight_service::{self, BodyMeasurement, NoiseMarker, WeightLog};

use super::common::{
    build_given, check_route, describe_value, error_value, map_opt_bool, map_opt_f64, map_opt_str,
    opt_i64, parse_date, parse_limit, req_f64, req_i64, req_str, MAX_LIST_LIMIT,
};
use super::{core_error_outcome, ToolOutcome};

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    match name {
        "get_weight_logs" => Some(handle_get_weight_logs(args, state).await),
        "save_weight" => Some(handle_save_weight(args, state).await),
        _ => None,
    }
}

// ── Row serialization ────────────────────────────────────────────────────────

fn date_str(d: Date) -> String {
    d.strftime("%Y-%m-%d").to_string()
}

pub(crate) fn serialize_weight_log(w: &WeightLog) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(w.id));
    m.insert("weight_kg".into(), json!(w.weight_kg));
    if let Some(note) = &w.note {
        m.insert("note".into(), json!(note));
    }
    m.insert("superseded".into(), json!(w.superseded));
    m.insert("date".into(), json!(date_str(w.date)));
    m.insert("source".into(), json!(w.source));
    Value::Object(m)
}

pub(crate) fn serialize_body_measurement(m: &BodyMeasurement) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(m.id));
    if let Some(v) = m.neck_cm {
        out.insert("neck_cm".into(), json!(v));
    }
    if let Some(v) = m.waist_cm {
        out.insert("waist_cm".into(), json!(v));
    }
    if let Some(v) = m.hips_cm {
        out.insert("hips_cm".into(), json!(v));
    }
    if let Some(bf) = m.body_fat_pct {
        out.insert("body_fat_pct".into(), json!(bf));
        out.insert("body_fat_pct_navy".into(), json!(bf));
        out.insert("method".into(), json!("navy"));
    }
    if let Some(v) = m.lbm_kg {
        out.insert("lbm_kg".into(), json!(v));
    }
    if let Some(note) = &m.note {
        out.insert("note".into(), json!(note));
    }
    out.insert("date".into(), json!(date_str(m.date)));
    out.insert("source".into(), json!(m.source));
    Value::Object(out)
}

pub(crate) fn serialize_noise_marker(n: &NoiseMarker) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(n.id));
    out.insert("source".into(), json!(n.source));
    out.insert("start_date".into(), json!(date_str(n.start_date)));
    if let Some(end) = n.end_date {
        out.insert("end_date".into(), json!(date_str(end)));
    }
    out.insert("reason".into(), json!(n.reason));
    if let Some(direction) = &n.direction {
        out.insert("direction".into(), json!(direction));
    }
    Value::Object(out)
}

// ── get_weight_logs ───────────────────────────────────────────────────────────

async fn handle_get_weight_logs(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let start = match parse_date(args.get("start_date"), None, "start_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let end = match parse_date(args.get("end_date"), None, "end_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let limit = match parse_limit(args.get("limit"), 100, MAX_LIST_LIMIT) {
        Ok(n) => n as usize,
        Err(o) => return o,
    };

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };

    let mut weights = match weight_service::list_active_weights(&mut conn, start, end).await {
        Ok(v) => v,
        Err(e) => return core_error_outcome(e),
    };
    weights.sort_by_key(|a| std::cmp::Reverse(a.date));
    weights.truncate(limit);

    let mut measurements = match weight_service::list_body_measurements(&mut conn).await {
        Ok(v) => v,
        Err(e) => return core_error_outcome(e),
    };
    measurements.retain(|m| start.map(|s| m.date >= s).unwrap_or(true));
    measurements.retain(|m| end.map(|e| m.date <= e).unwrap_or(true));
    measurements.sort_by_key(|a| std::cmp::Reverse(a.date));
    measurements.truncate(limit);

    let mut noise = match weight_service::list_noise_markers(&mut conn).await {
        Ok(v) => v,
        Err(e) => return core_error_outcome(e),
    };
    noise.sort_by_key(|a| std::cmp::Reverse(a.start_date));
    let noise_truncated = noise.len() > limit;
    noise.truncate(limit);

    ToolOutcome::Value(json!({
        "weights": weights.iter().map(serialize_weight_log).collect::<Vec<_>>(),
        "measurements": measurements.iter().map(serialize_body_measurement).collect::<Vec<_>>(),
        "noise_markers": noise.iter().map(serialize_noise_marker).collect::<Vec<_>>(),
        "noise_markers_truncated": noise_truncated,
    }))
}

// ── save_weight consolidated dispatch ─────────────────────────────────────────

async fn handle_save_weight(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let entry = match args.get("entry") {
        None | Some(Value::Null) => "weight".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return ToolOutcome::error("entry must be a string"),
    };
    let choices = ["weight", "measurement", "noise_marker"];
    if !choices.contains(&entry.as_str()) {
        return error_value(format!(
            "unknown entry {} — use one of: {}",
            describe_value(&Value::String(entry)),
            choices.join(", ")
        ));
    }
    let record_id = match opt_i64(args, "record_id") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let label = format!("save_weight(entry='{entry}')");
    let editing = record_id.is_some();

    let (allowed, required, id_param): (&[&str], &[&str], Option<&str>) =
        match (entry.as_str(), editing) {
            ("weight", false) => (
                &["weight_kg", "on_date", "note", "override"],
                &["weight_kg"],
                None,
            ),
            ("weight", true) => (
                &[
                    "log_id",
                    "weight_kg",
                    "on_date",
                    "note",
                    "clear_note",
                    "override",
                ],
                &["log_id"],
                Some("log_id"),
            ),
            ("measurement", false) => (
                &[
                    "on_date", "neck_cm", "waist_cm", "hips_cm", "note", "override",
                ],
                &[],
                None,
            ),
            ("measurement", true) => (
                &[
                    "measurement_id",
                    "on_date",
                    "neck_cm",
                    "waist_cm",
                    "hips_cm",
                    "note",
                    "override",
                ],
                &["measurement_id"],
                Some("measurement_id"),
            ),
            ("noise_marker", false) => (
                &["start_date", "reason", "end_date", "direction"],
                &["start_date", "reason"],
                None,
            ),
            ("noise_marker", true) => {
                return error_value(format!("{label} does not take record_id"));
            }
            _ => unreachable!(),
        };

    let mut given = build_given(
        args,
        &[
            "weight_kg",
            "on_date",
            "neck_cm",
            "waist_cm",
            "hips_cm",
            "note",
            "clear_note",
            "start_date",
            "end_date",
            "reason",
            "direction",
            "override",
        ],
    );
    if let (Some(id_param), Some(id)) = (id_param, record_id) {
        given.insert(id_param.to_string(), json!(id));
    }
    if let Err(o) = check_route(&label, &given, allowed, required) {
        return o;
    }

    match (entry.as_str(), editing) {
        ("weight", false) => op_log_weight(&given, state).await,
        ("weight", true) => op_update_weight(&given, state).await,
        ("measurement", false) => op_log_measurement(&given, state).await,
        ("measurement", true) => op_update_measurement(&given, state).await,
        ("noise_marker", false) => op_add_noise_marker(&given, state).await,
        _ => error_value(format!("{label} is not available")),
    }
}

async fn op_log_weight(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let weight_kg = match req_f64(given, "weight_kg") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let on_date = match parse_date(given.get("on_date"), Some(today_local()), "on_date") {
        Ok(v) => v.unwrap_or_else(today_local),
        Err(o) => return o,
    };
    let note = match map_opt_str(given, "note") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let override_flag = match map_opt_bool(given, "override", false) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let row = match weight_service::log_weight(
        &mut conn,
        on_date,
        weight_kg,
        Source::Mcp.as_str(),
        None,
        note.as_deref(),
        override_flag,
    )
    .await
    {
        Ok(row) => row,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if let Err(e) = vitals_platform::milestones_service::reconcile_achieved(&mut conn).await {
        tracing::warn!("milestone reconciliation failed after MCP weight log: {e}");
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    ToolOutcome::Value(serialize_weight_log(&row))
}

async fn op_update_weight(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let log_id = match req_i64(given, "log_id") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let weight_opt = match map_opt_f64(given, "weight_kg") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let parsed_date = match parse_date(given.get("on_date"), None, "on_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let note_opt = match map_opt_str(given, "note") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let clear_note = match map_opt_bool(given, "clear_note", false) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let override_flag = match map_opt_bool(given, "override", false) {
        Ok(v) => v,
        Err(o) => return o,
    };

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let row = match weight_service::get_weight_log(&mut conn, log_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = conn.rollback().await;
            return error_value(format!("Weight log {log_id} not found"));
        }
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    let effective_note = if clear_note {
        None
    } else if note_opt.is_some() {
        note_opt
    } else {
        row.note.clone()
    };
    let updated = match weight_service::update_weight_log(
        &mut conn,
        log_id,
        parsed_date.unwrap_or(row.date),
        weight_opt.unwrap_or(row.weight_kg),
        effective_note.as_deref(),
        override_flag,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    match updated {
        Some(row) => ToolOutcome::Value(serialize_weight_log(&row)),
        None => ToolOutcome::Value(json!({})),
    }
}

async fn op_log_measurement(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let on_date = match parse_date(given.get("on_date"), Some(today_local()), "on_date") {
        Ok(v) => v.unwrap_or_else(today_local),
        Err(o) => return o,
    };
    let neck = match map_opt_f64(given, "neck_cm") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let waist = match map_opt_f64(given, "waist_cm") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let hips = match map_opt_f64(given, "hips_cm") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let note = match map_opt_str(given, "note") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let override_flag = match map_opt_bool(given, "override", false) {
        Ok(v) => v,
        Err(o) => return o,
    };

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let row = match weight_service::upsert_body_measurement(
        &mut conn,
        on_date,
        neck,
        waist,
        hips,
        note.as_deref(),
        override_flag,
        true,
    )
    .await
    {
        Ok(row) => row,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    ToolOutcome::Value(serialize_body_measurement(&row))
}

async fn op_update_measurement(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let measurement_id = match req_i64(given, "measurement_id") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let parsed_date = match parse_date(given.get("on_date"), None, "on_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let neck = match map_opt_f64(given, "neck_cm") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let waist = match map_opt_f64(given, "waist_cm") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let hips = match map_opt_f64(given, "hips_cm") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let note = match map_opt_str(given, "note") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let override_flag = match map_opt_bool(given, "override", false) {
        Ok(v) => v,
        Err(o) => return o,
    };

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let on_date = match parsed_date {
        Some(d) => d,
        None => {
            let existing = match conn
                .query_one(
                    "SELECT * FROM body_measurements WHERE id = ?",
                    params![measurement_id],
                )
                .await
            {
                Ok(row) => row,
                Err(e) => {
                    let _ = conn.rollback().await;
                    return core_error_outcome(e);
                }
            };
            let Some(date) = existing.and_then(|r| r.opt_date("date")) else {
                let _ = conn.rollback().await;
                return error_value(format!("Measurement {measurement_id} not found"));
            };
            date
        }
    };
    let row = match weight_service::update_body_measurement(
        &mut conn,
        measurement_id,
        on_date,
        neck,
        waist,
        hips,
        note.as_deref(),
        override_flag,
        true,
    )
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = conn.rollback().await;
            return error_value(format!("Measurement {measurement_id} not found"));
        }
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    ToolOutcome::Value(serialize_body_measurement(&row))
}

async fn op_add_noise_marker(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let start_date = match parse_date(given.get("start_date"), None, "start_date") {
        Ok(Some(d)) => d,
        Ok(None) => return ToolOutcome::error("start_date is required"),
        Err(o) => return o,
    };
    let end_date = match parse_date(given.get("end_date"), None, "end_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let reason = match req_str(given, "reason") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let direction = match map_opt_str(given, "direction") {
        Ok(v) => v,
        Err(o) => return o,
    };

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let row = match weight_service::add_noise_marker(
        &mut conn,
        start_date,
        end_date,
        &reason,
        direction.as_deref(),
    )
    .await
    {
        Ok(row) => row,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    ToolOutcome::Value(serialize_noise_marker(&row))
}
