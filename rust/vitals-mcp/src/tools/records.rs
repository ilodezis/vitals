//! MCP tool handlers for `records`: notes, consolidated deletes, timeline and
//! milestones (ported from `web/routers/mcp/records.py`).

use jiff::civil::Date;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::Arc;
use vitals_core::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use vitals_core::enums::MILESTONE_STATUSES;
use vitals_core::errors::CoreError;
use vitals_core::i18n;
use vitals_core::params;
use vitals_core::timeutils::{format_iso_dt, today_local};
use vitals_platform::milestones_service::{self, MilestoneInput, MilestoneUpdate};
use vitals_runtime::AppState;
use vitals_signals::timeline_service;

use super::common::{
    describe_value, ensure_module_enabled, error_value, opt_f64, opt_i64, opt_str, opt_str_list,
    owner_language, parse_date, parse_limit, round_dec, strict_i64, MAX_LIST_LIMIT,
};
use super::{core_error_outcome, ToolOutcome};

const NOTE_MODELS: &[(&str, &str)] = &[
    ("weight", "weight_logs"),
    ("nutrition", "meal_logs"),
    ("glp1", "glp1_injections"),
    ("skincare", "skincare_logs"),
    ("measurement", "body_measurements"),
    ("body_comp", "body_scans"),
    ("labs", "lab_results"),
];

const DELETE_TARGETS: &[(&str, Option<&str>)] = &[
    ("weight", None),
    ("measurement", None),
    ("noise_marker", None),
    ("progress_photo", None),
    ("labs", None),
    ("medical_record", None),
    ("milestones", None),
    ("plan_step", None),
    ("shared_report", None),
    ("nutrition", Some("nutrition")),
    ("glp1", Some("glp1")),
    ("glp1_side_effect", Some("glp1")),
    ("glp1_dose_phase", Some("glp1")),
    ("hrt_dose", Some("hrt")),
    ("hrt_cycle", Some("hrt")),
    ("hrt_cycle_item", Some("hrt")),
    ("body_comp", Some("body_comp")),
    ("timeline", Some("timeline")),
    ("skincare_product", Some("skincare")),
    ("skincare_photo", Some("skincare")),
    ("skincare_observation", Some("skincare")),
    ("skincare_day_flags", Some("skincare")),
    ("supplements", Some("supplements")),
    ("genetics", Some("genetics")),
    ("signals", Some("signals")),
];

const DELETE_EXTRAS: &[&str] = &["shared_report_link", "saved_chart"];

const NOISE_COLUMNS: &[&str] = &["domain", "created_at", "updated_at", "raw_payload_id"];

fn arg_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(|s| s.to_string())
}

fn arg_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn parse_opt_date(
    args: &Value,
    key: &str,
    default: Option<Date>,
) -> Result<Option<Date>, ToolOutcome> {
    parse_date(args.get(key), default, key)
}

fn is_json_column(name: &str) -> bool {
    matches!(
        name,
        "context_json" | "answers" | "planned" | "schedule" | "payload" | "extra"
    )
}

/// Python `serialize_row`: drop bookkeeping and nulls; date/time values become
/// ISO strings; JSON columns are decoded; a few tables get derived keys.
fn serialize_row_map(table: &str, row: &DbRow) -> Map<String, Value> {
    let mut out = Map::new();
    for (col, value) in row.iter() {
        if NOISE_COLUMNS.contains(&col.as_str()) {
            continue;
        }
        if value.is_null() {
            continue;
        }
        let converted = if is_json_column(col) {
            match row.opt_json(col) {
                Some(parsed) => parsed,
                None => value.clone(),
            }
        } else {
            value.clone()
        };
        if converted.is_null() {
            continue;
        }
        out.insert(col.clone(), converted);
    }
    if table == "meal_logs" {
        if let Some(created) = row.opt_datetime("created_at") {
            out.insert(
                "logged_at".to_string(),
                Value::String(format_iso_dt(created, true, true)),
            );
        }
        out.entry("eaten_at".to_string()).or_insert(Value::Null);
    } else if table == "body_measurements" {
        if let Some(bf) = out.get("body_fat_pct").cloned() {
            out.insert("body_fat_pct_navy".to_string(), bf);
            out.insert("method".to_string(), Value::String("navy".to_string()));
        }
    } else if table == "body_scan_metrics" {
        if out.get("metric_key").and_then(Value::as_str) == Some("body_fat_pct") {
            if let Some(v) = out.get("value").cloned() {
                out.insert("body_fat_pct_bia".to_string(), v);
            }
            out.insert("method".to_string(), Value::String("bia".to_string()));
        }
    } else if table == "glp1_injections" {
        out.entry("site".to_string()).or_insert(Value::Null);
    } else if table == "garmin_activities" {
        for key in ["training_effect_aerobic", "training_effect_anaerobic"] {
            if let Some(Value::Number(n)) = out.get(key).cloned() {
                if let Some(f) = n.as_f64() {
                    out.insert(key.to_string(), json!(round_dec(f, 1)));
                }
            }
        }
        if let Some(Value::Array(zones)) = out.get("hr_zone_seconds").cloned() {
            let converted: Vec<Value> = zones
                .into_iter()
                .map(|z| match z {
                    Value::Object(mut map) => {
                        if let Some(Value::Number(n)) = map.get("secs").cloned() {
                            if n.is_i64() || n.is_u64() {
                                // Keep integer seconds as integers.
                            } else if let Some(f) = n.as_f64() {
                                map.insert("secs".to_string(), json!(round_dec(f, 1)));
                            }
                        }
                        if map.get("low_hr").map(Value::is_null).unwrap_or(false) {
                            map.remove("low_hr");
                        }
                        Value::Object(map)
                    }
                    other => other,
                })
                .collect();
            out.insert("hr_zone_seconds".to_string(), Value::Array(converted));
        }
    }
    out
}

fn serialize_row(row: &DbRow, table: &str) -> Value {
    Value::Object(serialize_row_map(table, row))
}

async fn serialize_written(conn: &mut Conn, table: &str, id: i64) -> Result<Value, CoreError> {
    let row = conn
        .query_one(&format!("SELECT * FROM {table} WHERE id = ?"), params![id])
        .await?
        .ok_or_else(|| CoreError::NotFound(format!("{table} {id}")))?;
    Ok(serialize_row(&row, table))
}

fn note_module(domain: &str) -> &str {
    match domain {
        "measurement" => "weight",
        other => other,
    }
}

fn note_models_list() -> String {
    NOTE_MODELS
        .iter()
        .map(|(d, _)| *d)
        .collect::<Vec<_>>()
        .join(", ")
}

fn delete_domains_list() -> String {
    DELETE_TARGETS
        .iter()
        .map(|(d, _)| *d)
        .chain(DELETE_EXTRAS.iter().copied())
        .collect::<Vec<_>>()
        .join(", ")
}

async fn handle_log_note(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let domain = arg_str(args, "domain").unwrap_or_default();
    let Some((_, table)) = NOTE_MODELS.iter().find(|(d, _)| *d == domain) else {
        return error_value(format!(
            "Unknown domain '{domain}'. Use: {}",
            note_models_list()
        ));
    };
    let record_id = match opt_i64(args, "record_id") {
        Ok(Some(id)) => id,
        Ok(None) => return error_value("record_id is required"),
        Err(o) => return o,
    };
    let note = match opt_str(args, "note") {
        Ok(Some(n)) => n,
        Ok(None) => return error_value("note is required"),
        Err(o) => return o,
    };

    if let Err(out) = ensure_module_enabled(state, note_module(&domain)).await {
        return out;
    }
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let now = vitals_core::timeutils::db_now();
    let affected = match conn
        .execute(
            &format!("UPDATE {table} SET note = ?, updated_at = ? WHERE id = ?"),
            params![note, now, record_id],
        )
        .await
    {
        Ok(n) => n,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if affected == 0 {
        let _ = conn.rollback().await;
        return error_value(format!("{domain} record {record_id} not found"));
    }
    let serialized = match serialize_written(&mut conn, table, record_id).await {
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
    ToolOutcome::Value(serialized)
}

async fn handle_get_notes(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let domain = arg_str(args, "domain").filter(|d| !d.is_empty());
    if let Some(d) = &domain {
        if !NOTE_MODELS.iter().any(|(name, _)| name == d) {
            return ToolOutcome::Value(json!([{
                "error": format!("Unknown domain '{d}'. Use: {}", note_models_list())
            }]));
        }
    }
    let start = match parse_opt_date(args, "start_date", None) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let end = match parse_opt_date(args, "end_date", None) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let limit = match parse_limit(args.get("limit"), 50, MAX_LIST_LIMIT) {
        Ok(v) => v,
        Err(e) => return e,
    };

    let targets: Vec<(&str, &str)> = match &domain {
        Some(d) => NOTE_MODELS
            .iter()
            .filter(|(name, _)| name == d)
            .copied()
            .collect(),
        None => NOTE_MODELS.to_vec(),
    };

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    let enabled =
        vitals_settings::modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let mut results: Vec<(String, Value)> = Vec::new();
    for (domain_name, table) in targets {
        if !enabled
            .get(note_module(domain_name))
            .copied()
            .unwrap_or(false)
        {
            if domain.is_some() {
                return ToolOutcome::Value(
                    json!([{"error": format!("module '{domain_name}' is disabled")}]),
                );
            }
            continue;
        }
        let mut sql = format!("SELECT * FROM {table} WHERE note IS NOT NULL AND note != ''");
        let mut binds: Vec<SqlVal> = Vec::new();
        if let Some(start) = start {
            sql.push_str(" AND date >= ?");
            binds.push(SqlVal::Date(start));
        }
        if let Some(end) = end {
            sql.push_str(" AND date <= ?");
            binds.push(SqlVal::Date(end));
        }
        sql.push_str(" ORDER BY date DESC LIMIT ?");
        binds.push(SqlVal::Int(limit));
        let rows = match conn.query_all(&sql, binds).await {
            Ok(r) => r,
            Err(e) => return core_error_outcome(e),
        };
        for row in rows {
            let mut obj = serialize_row_map(table, &row);
            obj.insert(
                "_domain".to_string(),
                Value::String(domain_name.to_string()),
            );
            let date_key = obj
                .get("date")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            results.push((date_key, Value::Object(obj)));
        }
    }
    results.sort_by(|a, b| b.0.cmp(&a.0));
    let out: Vec<Value> = results
        .into_iter()
        .take(limit as usize)
        .map(|(_, v)| v)
        .collect();
    ToolOutcome::Value(Value::Array(out))
}

/// Remove an uploaded file and its derivatives under `static_root`. Refuses
/// keys that escape the root or traverse symlinks. Kept synchronous so tests
/// can call it directly; the async handler runs it on a blocking thread.
fn remove_upload_under(static_root: &Path, rel_path: Option<&str>) {
    let Some(rel_path) = rel_path.filter(|p| !p.is_empty()) else {
        return;
    };
    if let Err(err) = vitals_media::remove_upload_and_derivatives(rel_path, static_root) {
        tracing::warn!("refusing to remove upload {rel_path}: {err}");
    }
}

async fn remove_upload(static_root: std::path::PathBuf, rel_path: Option<String>) {
    let _ = tokio::task::spawn_blocking(move || {
        remove_upload_under(&static_root, rel_path.as_deref());
    })
    .await;
}

fn parse_record_id(domain: &str, raw: &Value) -> Result<i64, ToolOutcome> {
    strict_i64(raw).ok_or_else(|| {
        error_value(format!(
            "record_id for {domain} must be an integer, got {}",
            describe_value(raw)
        ))
    })
}

fn record_id_as_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => describe_value(other),
    }
}

fn delete_table_for(domain: &str) -> Option<&'static str> {
    Some(match domain {
        "weight" => "weight_logs",
        "measurement" => "body_measurements",
        "noise_marker" => "noise_markers",
        "progress_photo" => "progress_photos",
        "labs" => "lab_results",
        "medical_record" => "medical_records",
        "milestones" => "milestones",
        "plan_step" => "plan_steps",
        "shared_report" | "shared_report_link" => "shared_reports",
        "nutrition" => "meal_logs",
        "glp1" => "glp1_injections",
        "glp1_side_effect" => "glp1_side_effects",
        "glp1_dose_phase" => "glp1_dose_phases",
        "hrt_dose" => "hrt_doses",
        "hrt_cycle" => "hrt_cycles",
        "hrt_cycle_item" => "hrt_cycle_items",
        "body_comp" => "body_scans",
        "timeline" => "annotations",
        "skincare_product" => "skincare_products",
        "skincare_photo" => "skincare_photos",
        "skincare_observation" => "skincare_observations",
        "skincare_day_flags" => "skincare_logs",
        "supplements" => "supplements",
        "genetics" => "genetic_variants",
        "signals" => "signals",
        _ => return None,
    })
}

async fn perform_delete(
    domain: &str,
    id: i64,
    conn: &mut Conn,
) -> Result<(bool, Option<String>), CoreError> {
    match domain {
        "weight" => Ok((
            vitals_weight::weight_service::delete_weight_log(conn, id).await?,
            None,
        )),
        "measurement" => Ok((
            vitals_weight::weight_service::delete_body_measurement(conn, id).await?,
            None,
        )),
        "noise_marker" => Ok((
            vitals_weight::weight_service::delete_noise_marker(conn, id).await?,
            None,
        )),
        "progress_photo" => {
            let key = vitals_weight::weight_service::delete_progress_photo(conn, id).await?;
            let deleted = key.as_deref().map(|k| !k.is_empty()).unwrap_or(false);
            Ok((deleted, key))
        }
        "labs" => {
            let deleted = vitals_labs::labs_service::delete_result(conn, id).await?;
            if deleted {
                let lang = owner_language(conn).await;
                i18n::with_lang(
                    lang,
                    vitals_labs::labs_service::refresh_alerts(conn, None, None, None),
                )
                .await?;
            }
            Ok((deleted, None))
        }
        "milestones" => Ok((milestones_service::delete_milestone(conn, id).await?, None)),
        "plan_step" => Ok((
            vitals_signals::plan_steps_service::delete_step(conn, id).await?,
            None,
        )),
        "shared_report" => Ok((
            vitals_platform::share_service::delete_report(conn, id).await?,
            None,
        )),
        "nutrition" => Ok((
            vitals_fitness::nutrition_service::delete_meal(conn, id).await?,
            None,
        )),
        "glp1" => Ok((
            vitals_therapy::glp1_service::delete_injection(conn, id).await?,
            None,
        )),
        "glp1_side_effect" => Ok((
            vitals_therapy::glp1_service::delete_side_effect(conn, id).await?,
            None,
        )),
        "glp1_dose_phase" => Ok((
            vitals_therapy::glp1_service::delete_dose_phase(conn, id).await?,
            None,
        )),
        "hrt_dose" => Ok((
            vitals_therapy::hrt_service::delete_dose(conn, id).await?,
            None,
        )),
        "hrt_cycle" => Ok((
            vitals_therapy::hrt_cycle_service::delete_cycle(conn, id).await?,
            None,
        )),
        "hrt_cycle_item" => Ok((
            vitals_therapy::hrt_cycle_service::delete_cycle_item(conn, id).await?,
            None,
        )),
        "body_comp" => {
            let scan_row = conn
                .query_one("SELECT file_key FROM body_scans WHERE id = ?", params![id])
                .await?;
            let upload = scan_row
                .and_then(|r| r.opt_str("file_key"))
                .filter(|k| !k.is_empty())
                .map(|k| {
                    if k.starts_with("uploads/") {
                        k
                    } else {
                        format!("uploads/{k}")
                    }
                });
            let deleted = vitals_weight::body_scan_service::delete_scan(conn, id).await?;
            if deleted {
                let lang = owner_language(conn).await;
                i18n::with_lang(lang, vitals_weight::body_scan_service::refresh_alerts(conn))
                    .await?;
            }
            Ok((deleted, upload))
        }
        "timeline" => Ok((
            vitals_signals::timeline_service::delete_annotation(conn, id).await?,
            None,
        )),
        "skincare_product" => Ok((
            vitals_care::skincare_service::delete_product(conn, id).await?,
            None,
        )),
        "skincare_photo" => {
            let key = vitals_care::skincare_service::delete_photo(conn, id).await?;
            let deleted = key.as_deref().map(|k| !k.is_empty()).unwrap_or(false);
            Ok((deleted, key))
        }
        "skincare_observation" => Ok((
            vitals_care::skincare_service::delete_observation(conn, id).await?,
            None,
        )),
        "skincare_day_flags" => Ok((
            vitals_care::skincare_service::delete_log(conn, id).await?,
            None,
        )),
        "supplements" => Ok((
            vitals_care::supplements_service::delete_supplement(conn, id).await?,
            None,
        )),
        "genetics" => Ok((
            vitals_labs::genetics_service::delete_variant(conn, id).await?,
            None,
        )),
        "signals" => Ok((
            vitals_signals::signals_service::delete_signal(conn, id).await?,
            None,
        )),
        _ => Err(CoreError::Internal(format!(
            "unknown delete target {domain}"
        ))),
    }
}

async fn handle_delete_record(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let domain = arg_str(args, "domain").unwrap_or_default();
    let target = DELETE_TARGETS.iter().find(|(d, _)| *d == domain).copied();
    let is_extra = DELETE_EXTRAS.contains(&domain.as_str());
    if target.is_none() && !is_extra {
        return error_value(format!(
            "Unknown domain '{domain}'. Use: {}",
            delete_domains_list()
        ));
    }
    let confirm = arg_bool(args, "confirm").unwrap_or(false);
    let raw_id = args.get("record_id").cloned().unwrap_or(Value::Null);

    let (norm_id_value, int_id): (Value, Option<i64>) = if domain == "saved_chart" {
        (raw_id.clone(), None)
    } else {
        match parse_record_id(&domain, &raw_id) {
            Ok(id) => (json!(id), Some(id)),
            Err(e) => return e,
        }
    };

    if !confirm {
        if let Some((_, Some(module_key))) = target {
            if let Err(out) = ensure_module_enabled(state, module_key).await {
                return out;
            }
        }
        let mut exists = true;
        if let (Some(table), Some(id)) = (delete_table_for(&domain), int_id) {
            let mut conn = match state.db.acquire().await {
                Ok(c) => c,
                Err(e) => return core_error_outcome(e),
            };
            exists = match conn
                .query_one(&format!("SELECT id FROM {table} WHERE id = ?"), params![id])
                .await
            {
                Ok(r) => r.is_some(),
                Err(e) => return core_error_outcome(e),
            };
        }
        let hint = format!(
            "To permanently delete {domain} record {norm_id_value}, call delete_record with {{\"domain\": \"{domain}\", \"record_id\": {norm_id_value}, \"confirm\": true}}."
        );
        return ToolOutcome::Value(json!({
            "preview": true,
            "confirm_required": true,
            "action": "delete",
            "domain": domain,
            "record_id": norm_id_value,
            "exists": exists,
            "hint": hint,
        }));
    }

    if domain == "shared_report_link" {
        let id = int_id.unwrap_or_default();
        let result = match super::sharing::revoke_shared_report(state, id).await {
            Ok(v) => v,
            Err(e) => return core_error_outcome(e),
        };
        if result.get("error").is_some() {
            return ToolOutcome::Value(result);
        }
        let revoked = result
            .get("revoked")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        return ToolOutcome::Value(json!({
            "deleted": revoked,
            "domain": domain,
            "record_id": norm_id_value,
        }));
    }
    if domain == "saved_chart" {
        let chart_id = record_id_as_string(&raw_id);
        let result = match super::sharing::delete_saved_chart(state, &chart_id).await {
            Ok(v) => v,
            Err(e) => return core_error_outcome(e),
        };
        let deleted = result
            .get("deleted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        return ToolOutcome::Value(json!({
            "deleted": deleted,
            "domain": domain,
            "record_id": norm_id_value,
        }));
    }
    let Some((_, module_key)) = target else {
        return error_value(format!(
            "Unknown domain '{domain}'. Use: {}",
            delete_domains_list()
        ));
    };
    if let Some(key) = module_key {
        if let Err(out) = ensure_module_enabled(state, key).await {
            return out;
        }
    }
    let id = int_id.unwrap_or_default();
    if domain == "medical_record" {
        return match super::medical::delete_medical_record(state, id).await {
            Ok(deleted) => ToolOutcome::Value(json!({
                "deleted": deleted,
                "domain": domain,
                "record_id": norm_id_value,
            })),
            Err(e) => core_error_outcome(e),
        };
    }
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let (deleted, upload) = match perform_delete(&domain, id, &mut conn).await {
        Ok(res) => res,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    if deleted {
        remove_upload(vitals_media::static_dir_from_env(), upload).await;
    }
    ToolOutcome::Value(json!({
        "deleted": deleted,
        "domain": domain,
        "record_id": norm_id_value,
    }))
}

async fn handle_get_timeline(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let start = match parse_opt_date(args, "start_date", None) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let end = match parse_opt_date(args, "end_date", None) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let domain = arg_str(args, "domain").filter(|d| !d.is_empty());
    let limit = match parse_limit(args.get("limit"), 100, MAX_LIST_LIMIT) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let domains: Option<Vec<String>> = domain.map(|d| vec![d]);
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    let events =
        match timeline_service::list_events(&mut conn, domains.as_deref(), start, end, limit).await
        {
            Ok(ev) => ev,
            Err(e) => return core_error_outcome(e),
        };
    ToolOutcome::Value(Value::Array(events.iter().map(|e| e.to_dict()).collect()))
}

async fn handle_log_event(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    if let Err(out) = ensure_module_enabled(state, "timeline").await {
        return out;
    }
    let title = arg_str(args, "title").unwrap_or_default();
    let on_date = match parse_opt_date(args, "on_date", Some(today_local())) {
        Ok(v) => v.unwrap_or_else(today_local),
        Err(e) => return e,
    };
    let end_date = match parse_opt_date(args, "end_date", None) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let kind = arg_str(args, "kind").unwrap_or_else(|| "note".to_string());
    let domain = arg_str(args, "domain").unwrap_or_else(|| "timeline".to_string());
    let note = arg_str(args, "note");
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let row = match timeline_service::create_annotation(
        &mut conn,
        &title,
        on_date,
        end_date,
        &kind,
        &domain,
        note.as_deref(),
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    let serialized = match serialize_written(&mut conn, "annotations", row.id).await {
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
    ToolOutcome::Value(serialized)
}

async fn handle_update_event(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    if let Err(out) = ensure_module_enabled(state, "timeline").await {
        return out;
    }
    let event_id = match opt_i64(args, "record_id") {
        Ok(Some(id)) => id,
        Ok(None) => return ToolOutcome::error("save_event(entry='event') needs: record_id"),
        Err(o) => return o,
    };
    let parsed_date = match parse_opt_date(args, "on_date", None) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let parsed_end = match parse_opt_date(args, "end_date", None) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let Some(existing) = (match timeline_service::get_annotation(&mut conn, event_id).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    }) else {
        let _ = conn.rollback().await;
        return error_value(format!("Event {event_id} not found"));
    };
    let clear = match opt_str_list(args, "clear") {
        Ok(v) => v.unwrap_or_default(),
        Err(o) => {
            let _ = conn.rollback().await;
            return o;
        }
    };
    let mut unknown: Vec<String> = clear
        .iter()
        .filter(|c| !matches!(c.as_str(), "end_date" | "note"))
        .cloned()
        .collect();
    unknown.sort();
    unknown.dedup();
    if !unknown.is_empty() {
        let _ = conn.rollback().await;
        return error_value(format!(
            "cannot clear {} — clearable: end_date, note",
            super::common::describe_list(&unknown)
        ));
    }
    let title = arg_str(args, "title").unwrap_or_else(|| existing.title.clone());
    let on_date = parsed_date.unwrap_or(existing.date);
    let mut end_date = parsed_end.or(existing.end_date);
    let kind = arg_str(args, "kind").unwrap_or_else(|| existing.kind.clone());
    let domain = arg_str(args, "domain").unwrap_or_else(|| existing.domain.clone());
    let mut note = arg_str(args, "note").or_else(|| existing.note.clone());
    for field in &clear {
        if field == "end_date" {
            end_date = None;
        } else if field == "note" {
            note = None;
        }
    }
    let row = match timeline_service::update_annotation(
        &mut conn,
        event_id,
        &title,
        on_date,
        end_date,
        &kind,
        &domain,
        note.as_deref(),
    )
    .await
    {
        Ok(Some(r)) => r,
        Ok(None) => {
            let _ = conn.rollback().await;
            return error_value(format!("Event {event_id} not found"));
        }
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    let serialized = match serialize_written(&mut conn, "annotations", row.id).await {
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
    ToolOutcome::Value(serialized)
}

async fn handle_get_milestones(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let status = arg_str(args, "status");
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    // Keep milestone reads strictly side-effect-free (no DB commit on readOnlyHint tool).
    let mut rows = match milestones_service::list_milestones(&mut conn, status.as_deref()).await {
        Ok(r) => r,
        Err(e) => return core_error_outcome(e),
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows.iter_mut() {
        match milestones_service::progress(&mut conn, row).await {
            Ok(v) => out.push(v),
            Err(e) => return core_error_outcome(e),
        }
    }
    ToolOutcome::Value(Value::Array(out))
}

async fn handle_create_milestone(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let name = arg_str(args, "name").unwrap_or_default();
    let domain = arg_str(args, "domain").unwrap_or_else(|| "weight".to_string());
    let target_value = match opt_f64(args, "target_value") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let target_unit = arg_str(args, "target_unit");
    let deadline = match parse_opt_date(args, "deadline", None) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let note = arg_str(args, "note");
    let mut input = MilestoneInput::new(name).domain(domain);
    input.target_value = target_value;
    input.target_unit = target_unit;
    input.deadline = deadline;
    input.note = note;
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let row = match milestones_service::create_milestone(&mut conn, &input).await {
        Ok(r) => r,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    let serialized = match serialize_written(&mut conn, "milestones", row.id).await {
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
    ToolOutcome::Value(serialized)
}

async fn handle_update_milestone(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let milestone_id = match opt_i64(args, "record_id") {
        Ok(Some(id)) => id,
        Ok(None) => {
            return ToolOutcome::error("save_milestone(entry='milestone') needs: record_id")
        }
        Err(o) => return o,
    };
    let status = arg_str(args, "status");
    if let Some(s) = status.as_deref() {
        if !MILESTONE_STATUSES.contains(&s) {
            let mut sorted: Vec<&str> = MILESTONE_STATUSES.to_vec();
            sorted.sort_unstable();
            return error_value(format!("Unknown status '{s}'. Use: {}", sorted.join(", ")));
        }
    }
    let deadline = match parse_opt_date(args, "deadline", None) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let target_value = match opt_f64(args, "target_value") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let update = MilestoneUpdate {
        name: arg_str(args, "name"),
        domain: arg_str(args, "domain"),
        target_value: target_value.map(Some),
        target_unit: arg_str(args, "target_unit").map(Some),
        deadline: deadline.map(Some),
        status: status.clone(),
        note: arg_str(args, "note").map(Some),
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let row = match milestones_service::update_milestone(&mut conn, milestone_id, &update).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            let _ = conn.rollback().await;
            return error_value(format!("Milestone {milestone_id} not found"));
        }
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    let serialized = match serialize_written(&mut conn, "milestones", row.id).await {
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
    ToolOutcome::Value(serialized)
}

fn given_non_null(args: &Value, keys: &[&str]) -> Vec<String> {
    keys.iter()
        .filter(|k| {
            matches!(
                args.get(**k),
                Some(v) if !v.is_null()
            )
        })
        .map(|k| (*k).to_string())
        .collect()
}

async fn handle_save_event(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    if let Err(out) = ensure_module_enabled(state, "timeline").await {
        return out;
    }
    let record_id_present = matches!(args.get("record_id"), Some(v) if !v.is_null());
    if record_id_present {
        return handle_update_event(args, state).await;
    }
    let allowed = ["title", "on_date", "end_date", "kind", "domain", "note"];
    let given = given_non_null(
        args,
        &[
            "title", "on_date", "end_date", "kind", "domain", "note", "clear",
        ],
    );
    let mut unused: Vec<String> = given
        .iter()
        .filter(|k| !allowed.contains(&k.as_str()))
        .cloned()
        .collect();
    if !unused.is_empty() {
        unused.sort();
        return error_value(format!(
            "save_event(entry='event') does not take: {}",
            unused.join(", ")
        ));
    }
    if !given.iter().any(|k| k == "title") {
        return error_value("save_event(entry='event') needs: title");
    }
    handle_log_event(args, state).await
}

async fn handle_save_milestone(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let record_id_present = matches!(args.get("record_id"), Some(v) if !v.is_null());
    if record_id_present {
        return handle_update_milestone(args, state).await;
    }
    let allowed = [
        "name",
        "domain",
        "target_value",
        "target_unit",
        "deadline",
        "note",
    ];
    let given = given_non_null(
        args,
        &[
            "name",
            "domain",
            "target_value",
            "target_unit",
            "deadline",
            "status",
            "note",
        ],
    );
    let mut unused: Vec<String> = given
        .iter()
        .filter(|k| !allowed.contains(&k.as_str()))
        .cloned()
        .collect();
    if !unused.is_empty() {
        unused.sort();
        return error_value(format!(
            "save_milestone(entry='milestone') does not take: {}",
            unused.join(", ")
        ));
    }
    if !given.iter().any(|k| k == "name") {
        return error_value("save_milestone(entry='milestone') needs: name");
    }
    handle_create_milestone(args, state).await
}

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    Some(match name {
        "log_note" => handle_log_note(args, state).await,
        "get_notes" => handle_get_notes(args, state).await,
        "delete_record" => handle_delete_record(args, state).await,
        "get_timeline" => handle_get_timeline(args, state).await,
        "get_milestones" => handle_get_milestones(args, state).await,
        "save_event" => handle_save_event(args, state).await,
        "save_milestone" => handle_save_milestone(args, state).await,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vitals-mcp-records-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("uploads/derived")).expect("temp uploads");
        dir
    }

    #[test]
    fn remove_upload_under_deletes_upload_and_derivatives() {
        let root = temp_root("delete");
        let key = "uploads/photo.jpg";
        std::fs::write(root.join(key), b"img").expect("write upload");
        let thumb = root.join("uploads/derived/photo.jpg.thumb.webp");
        let screen = root.join("uploads/derived/photo.jpg.screen.webp");
        std::fs::write(&thumb, b"thumb").expect("write thumb");
        std::fs::write(&screen, b"screen").expect("write screen");

        remove_upload_under(&root, Some(key));
        assert!(!root.join(key).exists());
        assert!(!thumb.exists());
        assert!(!screen.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_upload_under_refuses_traversal_and_absolute_keys() {
        let root = temp_root("traversal");
        let outside_dir = temp_root("outside");
        let secret = outside_dir.join("secret.txt");
        std::fs::write(&secret, b"keep").expect("write secret");
        let absolute = secret.to_string_lossy().to_string();
        let relative = format!(
            "../{}/secret.txt",
            outside_dir.file_name().unwrap().to_string_lossy()
        );
        for key in [
            "../secret.txt".to_string(),
            relative,
            "uploads/../../secret.txt".to_string(),
            absolute,
            "..\\secret.txt".to_string(),
        ] {
            remove_upload_under(&root, Some(&key));
        }
        assert!(secret.is_file());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside_dir);
    }

    #[test]
    fn static_dir_prefers_web_env_over_legacy_and_fallback() {
        let dir = temp_root("env");
        let web = dir.to_string_lossy().to_string();
        assert_eq!(
            vitals_media::static_dir_from_vars(Some(&web), Some("/legacy")),
            dir
        );
        assert_eq!(
            vitals_media::static_dir_from_vars(Some(" "), Some("/legacy")),
            std::path::PathBuf::from("/legacy")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
