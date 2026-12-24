//! MCP tool handlers for `glp1`.

use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_core::db::SqlVal;
use vitals_core::timeutils::today_local;
use vitals_runtime::AppState;
use vitals_therapy::glp1_service::{self, InjectionInput};
use vitals_therapy::models::{injection_from_row, DosePhase, Glp1SideEffect, Injection};

use super::common::{
    arg_value, build_given, check_route, describe_value, ensure_module_enabled, error_value,
    parse_date, parse_limit, strict_i64, MAX_LIST_LIMIT,
};
use super::{core_error_outcome, ToolOutcome};

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    match name {
        "get_glp1_logs" => Some(get_glp1_logs(args, state).await),
        "save_glp1" => Some(save_glp1(args, state).await),
        _ => None,
    }
}

fn g_str(given: &Map<String, Value>, key: &str) -> Option<String> {
    given.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

fn g_f64(given: &Map<String, Value>, key: &str) -> Option<f64> {
    given.get(key).and_then(|v| v.as_f64())
}

fn g_i64(given: &Map<String, Value>, key: &str) -> Option<i64> {
    given.get(key).and_then(strict_i64)
}

fn g_bool(given: &Map<String, Value>, key: &str) -> Option<bool> {
    given.get(key).and_then(|v| v.as_bool())
}

fn serialize_injection(inj: &Injection) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(inj.id));
    out.insert(
        "date".into(),
        json!(inj.date.strftime("%Y-%m-%d").to_string()),
    );
    out.insert("source".into(), json!(inj.source));
    out.insert("drug".into(), json!(inj.drug));
    out.insert("dose_mg".into(), json!(inj.dose_mg));
    out.insert(
        "site".into(),
        inj.site.as_ref().map(|s| json!(s)).unwrap_or(Value::Null),
    );
    if let Some(x) = inj.site_x {
        out.insert("site_x".into(), json!(x));
    }
    if let Some(y) = inj.site_y {
        out.insert("site_y".into(), json!(y));
    }
    if let Some(note) = &inj.note {
        out.insert("note".into(), json!(note));
    }
    Value::Object(out)
}

fn serialize_dose_phase(phase: &DosePhase) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(phase.id));
    out.insert("source".into(), json!(phase.source));
    out.insert(
        "start_date".into(),
        json!(phase.start_date.strftime("%Y-%m-%d").to_string()),
    );
    if let Some(end) = phase.end_date {
        out.insert(
            "end_date".into(),
            json!(end.strftime("%Y-%m-%d").to_string()),
        );
    }
    out.insert("drug".into(), json!(phase.drug));
    out.insert("dose_mg".into(), json!(phase.dose_mg));
    if let Some(note) = &phase.note {
        out.insert("note".into(), json!(note));
    }
    Value::Object(out)
}

fn serialize_side_effect(row: &Glp1SideEffect) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(row.id));
    out.insert(
        "date".into(),
        json!(row.date.strftime("%Y-%m-%d").to_string()),
    );
    out.insert("source".into(), json!(row.source));
    out.insert("effect_type".into(), json!(row.effect_type));
    out.insert("severity".into(), json!(row.severity));
    if let Some(note) = &row.note {
        out.insert("note".into(), json!(note));
    }
    Value::Object(out)
}

async fn get_glp1_logs(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let start = match parse_date(arg_value(args, "start_date"), None, "start_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let end = match parse_date(arg_value(args, "end_date"), None, "end_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let limit = match parse_limit(arg_value(args, "limit"), 100, MAX_LIST_LIMIT) {
        Ok(v) => v,
        Err(o) => return o,
    };

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };

    let injections = match glp1_service::list_injections_range(&mut conn, start, end, limit).await {
        Ok(rows) => rows.iter().map(serialize_injection).collect::<Vec<_>>(),
        Err(e) => return core_error_outcome(e),
    };
    let phases = match glp1_service::list_dose_phases_desc(&mut conn).await {
        Ok(rows) => rows.iter().map(serialize_dose_phase).collect::<Vec<_>>(),
        Err(e) => return core_error_outcome(e),
    };
    let side_effects =
        match glp1_service::list_side_effects_range(&mut conn, start, end, limit).await {
            Ok(rows) => rows.iter().map(serialize_side_effect).collect::<Vec<_>>(),
            Err(e) => return core_error_outcome(e),
        };

    ToolOutcome::value(json!({
        "injections": injections,
        "dose_phases": phases,
        "side_effects": side_effects,
    }))
}

async fn log_glp1(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let on_date = match parse_date(given.get("on_date"), Some(today_local()), "on_date") {
        Ok(v) => v.unwrap_or_else(today_local),
        Err(o) => return o,
    };
    let input = InjectionInput {
        on_date,
        drug: g_str(given, "drug").unwrap_or_default(),
        dose_mg: g_f64(given, "dose_mg").unwrap_or(0.0),
        site: g_str(given, "site"),
        site_x: g_f64(given, "site_x"),
        site_y: g_f64(given, "site_y"),
        note: g_str(given, "note"),
        override_: g_bool(given, "override").unwrap_or(false),
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let row = match glp1_service::log_injection(&mut conn, &input).await {
        Ok(r) => r,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    ToolOutcome::value(serialize_injection(&row))
}

async fn update_glp1(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let parsed_date = match parse_date(given.get("on_date"), None, "on_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let injection_id = g_i64(given, "injection_id").unwrap_or(0);
    let drug = g_str(given, "drug");
    let dose_mg = g_f64(given, "dose_mg");
    let site = g_str(given, "site");
    let site_x = g_f64(given, "site_x");
    let site_y = g_f64(given, "site_y");
    let note = g_str(given, "note");
    let override_ = g_bool(given, "override").unwrap_or(false);
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let existing_row = match conn
        .query_one(
            "SELECT * FROM glp1_injections WHERE id = ?",
            vec![SqlVal::Int(injection_id)],
        )
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = conn.rollback().await;
            return ToolOutcome::value(
                json!({"error": format!("Injection {injection_id} not found")}),
            );
        }
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    let existing = match injection_from_row(&existing_row) {
        Ok(inj) => inj,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    let clear_coords = match site.as_deref() {
        Some(s) => (Some(s) != existing.site.as_deref()) && site_x.is_none() && site_y.is_none(),
        None => false,
    };
    let mut merged_site_x = site_x.or(existing.site_x);
    let mut merged_site_y = site_y.or(existing.site_y);
    if clear_coords {
        merged_site_x = None;
        merged_site_y = None;
    }
    let input = InjectionInput {
        on_date: parsed_date.unwrap_or(existing.date),
        drug: drug.unwrap_or(existing.drug.clone()),
        dose_mg: dose_mg.unwrap_or(existing.dose_mg),
        site: site.or(existing.site.clone()),
        site_x: merged_site_x,
        site_y: merged_site_y,
        note: note.or(existing.note.clone()),
        override_,
    };
    let row = match glp1_service::update_injection(&mut conn, injection_id, &input).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            let _ = conn.rollback().await;
            return ToolOutcome::value(
                json!({"error": format!("Injection {injection_id} not found")}),
            );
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
    ToolOutcome::value(serialize_injection(&row))
}

async fn log_side_effect(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let on_date = match parse_date(given.get("on_date"), Some(today_local()), "on_date") {
        Ok(v) => v.unwrap_or_else(today_local),
        Err(o) => return o,
    };
    let effect_type = g_str(given, "effect_type").unwrap_or_default();
    let severity = g_i64(given, "severity").unwrap_or(0);
    let note = g_str(given, "note");
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let row = match glp1_service::log_side_effect(
        &mut conn,
        on_date,
        &effect_type,
        severity,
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
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    ToolOutcome::value(serialize_side_effect(&row))
}

async fn add_dose_phase(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let drug = g_str(given, "drug").unwrap_or_default();
    let dose_mg = g_f64(given, "dose_mg").unwrap_or(0.0);
    if let Err(err) = glp1_service::validate_dose_phase_fields(&drug, dose_mg) {
        return core_error_outcome(err);
    }
    let start_date = match parse_date(given.get("start_date"), None, "start_date") {
        Ok(Some(d)) => d,
        Ok(None) => return ToolOutcome::error("start_date must be a YYYY-MM-DD date, got null"),
        Err(o) => return o,
    };
    let end_date = match parse_date(given.get("end_date"), None, "end_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let note = g_str(given, "note");
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let row = match glp1_service::add_dose_phase(
        &mut conn,
        start_date,
        &drug,
        dose_mg,
        end_date,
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
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    ToolOutcome::value(serialize_dose_phase(&row))
}

async fn close_dose_phase(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let parsed_end = match parse_date(given.get("end_date"), Some(today_local()), "end_date") {
        Ok(v) => v.unwrap_or_else(today_local),
        Err(o) => return o,
    };
    let phase_id = g_i64(given, "phase_id");
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let phase = match glp1_service::close_dose_phase(&mut conn, phase_id, parsed_end).await {
        Ok(Some(phase)) => phase,
        Ok(None) => {
            let _ = conn.rollback().await;
            let msg = if phase_id.is_some() {
                "No such dose phase"
            } else {
                "No dose phase covers today"
            };
            return ToolOutcome::value(json!({"error": msg}));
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
    ToolOutcome::value(serialize_dose_phase(&phase))
}

async fn save_glp1(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    if let Err(outcome) = ensure_module_enabled(state, "glp1").await {
        return outcome;
    }
    let entry = arg_value(args, "entry")
        .and_then(|v| v.as_str())
        .unwrap_or("injection")
        .to_string();
    let record_id = match super::common::opt_i64(args, "record_id") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let editing = record_id.is_some();
    let choices = ["injection", "side_effect", "dose_phase", "close_phase"];
    if !choices.contains(&entry.as_str()) {
        return error_value(format!(
            "unknown entry {} — use one of: {}",
            describe_value(&Value::String(entry)),
            choices.join(", ")
        ));
    }
    let label = format!("save_glp1(entry='{entry}')");
    let handler_and_id: Option<(&str, Option<&str>)> = match (entry.as_str(), editing) {
        ("injection", false) => Some(("log_glp1", None)),
        ("injection", true) => Some(("update_glp1", Some("injection_id"))),
        ("side_effect", false) => Some(("log_side_effect", None)),
        ("dose_phase", false) => Some(("add_dose_phase", None)),
        ("close_phase", false) => Some(("close_dose_phase", None)),
        ("close_phase", true) => Some(("close_dose_phase", Some("phase_id"))),
        _ => None,
    };
    let Some((handler, id_param)) = handler_and_id else {
        let msg = if record_id.is_none() {
            format!("{label} needs record_id")
        } else {
            format!("{label} does not take record_id")
        };
        return ToolOutcome::value(json!({"error": msg}));
    };
    let keys = [
        "drug",
        "dose_mg",
        "on_date",
        "site",
        "site_x",
        "site_y",
        "effect_type",
        "severity",
        "start_date",
        "end_date",
        "note",
        "override",
    ];
    let mut given = build_given(args, &keys);
    if let Some(id_param) = id_param {
        if let Some(id) = record_id {
            given.insert(id_param.to_string(), json!(id));
        }
    }
    let (allowed, required): (&[&str], &[&str]) = match handler {
        "log_glp1" => (
            &[
                "drug", "dose_mg", "on_date", "site", "site_x", "site_y", "note", "override",
            ],
            &["drug", "dose_mg"],
        ),
        "update_glp1" => (
            &[
                "injection_id",
                "drug",
                "dose_mg",
                "on_date",
                "site",
                "site_x",
                "site_y",
                "note",
                "override",
            ],
            &["injection_id"],
        ),
        "log_side_effect" => (
            &["effect_type", "severity", "on_date", "note"],
            &["effect_type", "severity"],
        ),
        "add_dose_phase" => (
            &["start_date", "drug", "dose_mg", "end_date", "note"],
            &["start_date", "drug", "dose_mg"],
        ),
        "close_dose_phase" => (&["phase_id", "end_date"], &[]),
        _ => (&[], &[]),
    };
    if let Err(outcome) = check_route(&label, &given, allowed, required) {
        return outcome;
    }
    match handler {
        "log_glp1" => log_glp1(&given, state).await,
        "update_glp1" => update_glp1(&given, state).await,
        "log_side_effect" => log_side_effect(&given, state).await,
        "add_dose_phase" => add_dose_phase(&given, state).await,
        "close_dose_phase" => close_dose_phase(&given, state).await,
        _ => ToolOutcome::value(json!({"error": "unknown handler"})),
    }
}
