//! MCP tool handlers for `hrt`.

use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_core::db::SqlVal;
use vitals_core::timeutils::today_local;
use vitals_runtime::AppState;
use vitals_therapy::hrt_cycle_service;
use vitals_therapy::hrt_service::{self, HrtDoseInput, HrtDosePatch};
use vitals_therapy::models::{
    hrt_side_effect_from_row, HrtCycle, HrtCycleItem, HrtDose, HrtSideEffect,
};

use super::common::{
    arg_value, build_given, check_route, describe_value, ensure_module_enabled, error_value,
    opt_i64, parse_date, parse_limit, strict_i64, MAX_LIST_LIMIT,
};
use super::{core_error_outcome, ToolOutcome};

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    match name {
        "get_hrt" => Some(get_hrt(args, state).await),
        "save_hrt" => Some(save_hrt(args, state).await),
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

fn serialize_dose(d: &HrtDose) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(d.id));
    out.insert(
        "date".into(),
        json!(d.date.strftime("%Y-%m-%d").to_string()),
    );
    out.insert("source".into(), json!(d.source));
    if let Some(cid) = d.compound_id {
        out.insert("compound_id".into(), json!(cid));
    }
    out.insert("compound_key".into(), json!(d.compound_key));
    out.insert("dose".into(), json!(d.dose));
    out.insert("unit".into(), json!(d.unit));
    if let Some(v) = d.volume_ml {
        out.insert("volume_ml".into(), json!(v));
    }
    if let Some(v) = d.concentration_mg_ml {
        out.insert("concentration_mg_ml".into(), json!(v));
    }
    if let Some(v) = &d.brand {
        out.insert("brand".into(), json!(v));
    }
    if let Some(v) = &d.lab {
        out.insert("lab".into(), json!(v));
    }
    if let Some(v) = &d.batch {
        out.insert("batch".into(), json!(v));
    }
    if let Some(v) = &d.site {
        out.insert("site".into(), json!(v));
    }
    if let Some(v) = &d.note {
        out.insert("note".into(), json!(v));
    }
    Value::Object(out)
}

fn serialize_side_effect(row: &HrtSideEffect) -> Value {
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

fn serialize_cycle_item(item: &HrtCycleItem) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(item.id));
    out.insert("cycle_id".into(), json!(item.cycle_id));
    if let Some(cid) = item.compound_id {
        out.insert("compound_id".into(), json!(cid));
    }
    out.insert("compound_key".into(), json!(item.compound_key));
    out.insert("unit".into(), json!(item.unit));
    out.insert("start_offset_days".into(), json!(item.start_offset_days));
    out.insert("schedule".into(), item.schedule.clone());
    if let Some(note) = &item.note {
        out.insert("note".into(), json!(note));
    }
    Value::Object(out)
}

fn serialize_cycle(cycle: &HrtCycle, with_items: bool) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(cycle.id));
    out.insert("source".into(), json!(cycle.source));
    if let Some(name) = &cycle.name {
        out.insert("name".into(), json!(name));
    }
    out.insert("kind".into(), json!(cycle.kind));
    out.insert(
        "start_date".into(),
        json!(cycle.start_date.strftime("%Y-%m-%d").to_string()),
    );
    if let Some(end) = cycle.end_date {
        out.insert(
            "end_date".into(),
            json!(end.strftime("%Y-%m-%d").to_string()),
        );
    }
    if let Some(note) = &cycle.note {
        out.insert("note".into(), json!(note));
    }
    if with_items {
        out.insert(
            "items".into(),
            Value::Array(cycle.items.iter().map(serialize_cycle_item).collect()),
        );
    }
    Value::Object(out)
}

async fn get_hrt_logs(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let start = match parse_date(given.get("start_date"), None, "start_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let end = match parse_date(given.get("end_date"), None, "end_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let limit = match parse_limit(given.get("limit"), 100, MAX_LIST_LIMIT) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    let doses = match hrt_service::list_doses(&mut conn, start, end, Some(limit)).await {
        Ok(rows) => rows.iter().map(serialize_dose).collect::<Vec<_>>(),
        Err(e) => return core_error_outcome(e),
    };
    let mut se_sql = "SELECT * FROM hrt_side_effects WHERE 1 = 1".to_string();
    let mut se_binds: Vec<SqlVal> = Vec::new();
    if let Some(s) = start {
        se_sql.push_str(" AND date >= ?");
        se_binds.push(SqlVal::Date(s));
    }
    if let Some(e) = end {
        se_sql.push_str(" AND date <= ?");
        se_binds.push(SqlVal::Date(e));
    }
    se_sql.push_str(" ORDER BY date DESC LIMIT ?");
    se_binds.push(SqlVal::Int(limit));
    let effect_rows = match conn.query_all(&se_sql, se_binds).await {
        Ok(r) => r,
        Err(e) => return core_error_outcome(e),
    };
    let mut side_effects = Vec::with_capacity(effect_rows.len());
    for row in &effect_rows {
        match hrt_side_effect_from_row(row) {
            Ok(se) => side_effects.push(serialize_side_effect(&se)),
            Err(e) => return core_error_outcome(e),
        }
    }
    let active_cycle = match hrt_cycle_service::active_cycle(&mut conn, None).await {
        Ok(Some(cycle)) => serialize_cycle(&cycle, true),
        Ok(None) => Value::Null,
        Err(e) => return core_error_outcome(e),
    };
    ToolOutcome::value(json!({
        "doses": doses,
        "side_effects": side_effects,
        "active_cycle": active_cycle,
    }))
}

async fn get_hrt_cycles(state: &Arc<AppState>) -> ToolOutcome {
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    let cycles = match hrt_cycle_service::list_cycles(&mut conn).await {
        Ok(rows) => rows
            .iter()
            .map(|c| serialize_cycle(c, true))
            .collect::<Vec<_>>(),
        Err(e) => return core_error_outcome(e),
    };
    ToolOutcome::value(json!({"cycles": cycles}))
}

async fn log_hrt_dose(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let on_date = match parse_date(given.get("on_date"), Some(today_local()), "on_date") {
        Ok(v) => v.unwrap_or_else(today_local),
        Err(o) => return o,
    };
    let mut input = HrtDoseInput::new(g_str(given, "compound_key").unwrap_or_default(), on_date);
    input.dose = g_f64(given, "dose");
    input.unit = g_str(given, "unit");
    input.volume_ml = g_f64(given, "volume_ml");
    input.concentration_mg_ml = g_f64(given, "concentration_mg_ml");
    input.brand = g_str(given, "brand");
    input.lab = g_str(given, "lab");
    input.batch = g_str(given, "batch");
    input.site = g_str(given, "site");
    input.note = g_str(given, "note");
    input.override_ = g_bool(given, "override").unwrap_or(false);
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let row = match hrt_service::log_dose(&mut conn, &input).await {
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
    ToolOutcome::value(serialize_dose(&row))
}

async fn update_hrt_dose(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let parsed_date = match parse_date(given.get("on_date"), None, "on_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let dose_id = g_i64(given, "dose_id").unwrap_or(0);
    let has = |key: &str| given.contains_key(key);
    let patch = HrtDosePatch {
        compound_key: g_str(given, "compound_key"),
        on_date: parsed_date,
        dose: g_f64(given, "dose"),
        unit: g_str(given, "unit"),
        volume_ml: if has("volume_ml") {
            Some(g_f64(given, "volume_ml"))
        } else {
            None
        },
        concentration_mg_ml: if has("concentration_mg_ml") {
            Some(g_f64(given, "concentration_mg_ml"))
        } else {
            None
        },
        brand: if has("brand") {
            Some(g_str(given, "brand"))
        } else {
            None
        },
        lab: if has("lab") {
            Some(g_str(given, "lab"))
        } else {
            None
        },
        batch: if has("batch") {
            Some(g_str(given, "batch"))
        } else {
            None
        },
        site: if has("site") {
            Some(g_str(given, "site"))
        } else {
            None
        },
        note: if has("note") {
            Some(g_str(given, "note"))
        } else {
            None
        },
        override_: g_bool(given, "override").unwrap_or(false),
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let row = match hrt_service::update_dose_patch(&mut conn, dose_id, &patch).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            let _ = conn.rollback().await;
            return ToolOutcome::value(json!({"error": format!("HRT dose {dose_id} not found")}));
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
    ToolOutcome::value(serialize_dose(&row))
}

async fn add_hrt_cycle(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let start = match parse_date(given.get("start_date"), Some(today_local()), "start_date") {
        Ok(v) => v.unwrap_or_else(today_local),
        Err(o) => return o,
    };
    let end = match parse_date(given.get("end_date"), None, "end_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let kind = g_str(given, "kind").unwrap_or_default();
    let name = g_str(given, "name");
    let note = g_str(given, "note");
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let cycle = match hrt_cycle_service::add_cycle(
        &mut conn,
        &kind,
        start,
        name.as_deref(),
        end,
        note.as_deref(),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    ToolOutcome::value(serialize_cycle(&cycle, false))
}

async fn add_hrt_cycle_item(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let cycle_id = g_i64(given, "cycle_id").unwrap_or(0);
    let compound_key = g_str(given, "compound_key").unwrap_or_default();
    let schedule_value = match given.get("schedule") {
        Some(Value::Array(arr)) if arr.is_empty() => {
            return error_value("schedule cannot be empty");
        }
        Some(Value::Array(arr)) => Value::Array(arr.clone()),
        Some(_) => {
            return error_value("schedule must be a list of segments");
        }
        None => {
            let (Some(dose), Some(interval_days)) =
                (g_f64(given, "dose"), g_f64(given, "interval_days"))
            else {
                return error_value("provide schedule, or both dose and interval_days");
            };
            let mut seg = Map::new();
            seg.insert("dose".into(), json!(dose));
            seg.insert("interval_days".into(), json!(interval_days));
            if let Some(d) = g_i64(given, "duration_days") {
                if d != 0 {
                    seg.insert("duration_days".into(), json!(d));
                }
            }
            Value::Array(vec![Value::Object(seg)])
        }
    };
    let unit = g_str(given, "unit");
    let note = g_str(given, "note");
    let start_offset_days = g_i64(given, "start_offset_days").unwrap_or(0);
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let item = match hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle_id,
        &compound_key,
        &schedule_value,
        unit.as_deref(),
        start_offset_days,
        note.as_deref(),
    )
    .await
    {
        Ok(Some(item)) => item,
        Ok(None) => {
            let _ = conn.rollback().await;
            return ToolOutcome::value(json!({"error": format!("cycle {cycle_id} not found")}));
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
    ToolOutcome::value(serialize_cycle_item(&item))
}

async fn log_hrt_side_effect(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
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
    let row = match hrt_service::log_side_effect(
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

async fn close_hrt_cycle(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let end = match parse_date(given.get("end_date"), Some(today_local()), "end_date") {
        Ok(v) => v.unwrap_or_else(today_local),
        Err(o) => return o,
    };
    let cycle_id = g_i64(given, "cycle_id").unwrap_or(0);
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let cycle = match hrt_cycle_service::close_cycle(&mut conn, cycle_id, end).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            let _ = conn.rollback().await;
            return ToolOutcome::value(json!({"error": format!("cycle {cycle_id} not found")}));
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
    ToolOutcome::value(serialize_cycle(&cycle, false))
}

async fn get_hrt(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let view = arg_value(args, "view")
        .and_then(|v| v.as_str())
        .unwrap_or("logs")
        .to_string();
    let choices = ["logs", "cycles"];
    if !choices.contains(&view.as_str()) {
        return error_value(format!(
            "unknown view {} — use one of: {}",
            describe_value(&Value::String(view)),
            choices.join(", ")
        ));
    }
    let label = format!("get_hrt(view='{view}')");
    let given = build_given(args, &["start_date", "end_date", "limit"]);
    if view == "cycles" {
        if let Err(outcome) = check_route(&label, &given, &[], &[]) {
            return outcome;
        }
        get_hrt_cycles(state).await
    } else {
        if let Err(outcome) = check_route(&label, &given, &["start_date", "end_date", "limit"], &[])
        {
            return outcome;
        }
        get_hrt_logs(&given, state).await
    }
}

async fn save_hrt(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    if let Err(outcome) = ensure_module_enabled(state, "hrt").await {
        return outcome;
    }
    let entry = arg_value(args, "entry")
        .and_then(|v| v.as_str())
        .unwrap_or("dose")
        .to_string();
    let record_id = match opt_i64(args, "record_id") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let editing = record_id.is_some();
    let choices = ["dose", "side_effect", "cycle", "cycle_item", "close_cycle"];
    if !choices.contains(&entry.as_str()) {
        return error_value(format!(
            "unknown entry {} — use one of: {}",
            describe_value(&Value::String(entry)),
            choices.join(", ")
        ));
    }
    let label = format!("save_hrt(entry='{entry}')");
    let handler_and_id: Option<(&str, Option<&str>)> = match (entry.as_str(), editing) {
        ("dose", false) => Some(("log_hrt_dose", None)),
        ("dose", true) => Some(("update_hrt_dose", Some("dose_id"))),
        ("side_effect", false) => Some(("log_hrt_side_effect", None)),
        ("cycle", false) => Some(("add_hrt_cycle", None)),
        ("cycle_item", false) => Some(("add_hrt_cycle_item", None)),
        ("close_cycle", false) => Some(("close_hrt_cycle", None)),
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
        "compound_key",
        "dose",
        "unit",
        "volume_ml",
        "concentration_mg_ml",
        "on_date",
        "brand",
        "lab",
        "batch",
        "site",
        "effect_type",
        "severity",
        "kind",
        "name",
        "start_date",
        "end_date",
        "cycle_id",
        "schedule",
        "interval_days",
        "duration_days",
        "start_offset_days",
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
        "log_hrt_dose" => (
            &[
                "compound_key",
                "dose",
                "unit",
                "volume_ml",
                "concentration_mg_ml",
                "on_date",
                "brand",
                "lab",
                "batch",
                "site",
                "note",
                "override",
            ],
            &["compound_key"],
        ),
        "update_hrt_dose" => (
            &[
                "dose_id",
                "compound_key",
                "dose",
                "unit",
                "volume_ml",
                "concentration_mg_ml",
                "on_date",
                "brand",
                "lab",
                "batch",
                "site",
                "note",
                "override",
            ],
            &["dose_id"],
        ),
        "log_hrt_side_effect" => (
            &["effect_type", "severity", "on_date", "note"],
            &["effect_type", "severity"],
        ),
        "add_hrt_cycle" => (
            &["kind", "start_date", "name", "end_date", "note"],
            &["kind"],
        ),
        "add_hrt_cycle_item" => (
            &[
                "cycle_id",
                "compound_key",
                "schedule",
                "dose",
                "interval_days",
                "duration_days",
                "start_offset_days",
                "unit",
                "note",
            ],
            &["cycle_id", "compound_key"],
        ),
        "close_hrt_cycle" => (&["cycle_id", "end_date"], &["cycle_id"]),
        _ => (&[], &[]),
    };
    if let Err(outcome) = check_route(&label, &given, allowed, required) {
        return outcome;
    }
    match handler {
        "log_hrt_dose" => log_hrt_dose(&given, state).await,
        "update_hrt_dose" => update_hrt_dose(&given, state).await,
        "log_hrt_side_effect" => log_hrt_side_effect(&given, state).await,
        "add_hrt_cycle" => add_hrt_cycle(&given, state).await,
        "add_hrt_cycle_item" => add_hrt_cycle_item(&given, state).await,
        "close_hrt_cycle" => close_hrt_cycle(&given, state).await,
        _ => ToolOutcome::value(json!({"error": "unknown handler"})),
    }
}
