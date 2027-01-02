//! MCP tool handlers for `labs`: `get_labs` and `save_lab`
//! (ported from `web/routers/mcp/labs.py`).

use serde_json::{json, Map, Value};
use std::sync::Arc;

use vitals_core::db::Conn;
use vitals_core::i18n;
use vitals_core::timeutils::{format_date, today_local};
use vitals_labs::labs_service::{
    self, effective_flag, effective_range, get_marker, list_markers, marker_history,
    normalize_marker, NewLabResult,
};
use vitals_labs::labs_types::{MarkerPatch, UpdateLabResult};
use vitals_labs::models::{LabMarker, LabResult};
use vitals_runtime::AppState;

use super::common::{
    build_given, check_route, choice_error, map_opt_f64, map_opt_i64, map_opt_str, owner_language,
    parse_date, parse_limit, strict_f64, strict_i64, MAX_HISTORY_ITEMS, MAX_LIST_LIMIT,
};
use super::{core_error_outcome, ToolOutcome};

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    match name {
        "get_labs" => Some(get_labs(args, state).await),
        "save_lab" => Some(save_lab(args, state).await),
        _ => None,
    }
}

// ── serialization (mirrors `_core.serialize_row`) ────────────────────────────

fn serialize_result(r: &LabResult) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(r.id));
    m.insert("marker".into(), json!(r.marker));
    m.insert("value".into(), json!(r.value));
    if let Some(v) = &r.unit {
        m.insert("unit".into(), json!(v));
    }
    if let Some(v) = r.ref_low {
        m.insert("ref_low".into(), json!(v));
    }
    if let Some(v) = r.ref_high {
        m.insert("ref_high".into(), json!(v));
    }
    if let Some(v) = &r.flag {
        m.insert("flag".into(), json!(v));
    }
    if let Some(v) = &r.lab_name {
        m.insert("lab_name".into(), json!(v));
    }
    // raw_payload_id is bookkeeping noise (dropped by serialize_row)
    if let Some(v) = &r.note {
        m.insert("note".into(), json!(v));
    }
    m.insert("date".into(), json!(format_date(r.date)));
    m.insert("source".into(), json!(r.source));
    Value::Object(m)
}

fn serialize_marker(m: &LabMarker) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(m.id));
    out.insert("name".into(), json!(m.name));
    if let Some(v) = &m.category {
        out.insert("category".into(), json!(v));
    }
    if let Some(v) = &m.unit {
        out.insert("unit".into(), json!(v));
    }
    if let Some(v) = m.ref_low {
        out.insert("ref_low".into(), json!(v));
    }
    if let Some(v) = m.ref_high {
        out.insert("ref_high".into(), json!(v));
    }
    out.insert("tier".into(), json!(m.tier));
    if let Some(v) = m.retest_interval_days {
        out.insert("retest_interval_days".into(), json!(v));
    }
    if let Some(v) = m.defer_until {
        out.insert("defer_until".into(), json!(format_date(v)));
    }
    if let Some(v) = &m.note {
        out.insert("note".into(), json!(v));
    }
    Value::Object(out)
}

fn value_or_null_f64(v: Option<f64>) -> Value {
    v.map(Value::from).unwrap_or(Value::Null)
}

async fn acquire(state: &Arc<AppState>) -> Result<Conn, ToolOutcome> {
    state.db.acquire().await.map_err(core_error_outcome)
}

// ── reads ────────────────────────────────────────────────────────────────────

async fn get_labs(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let view = super::common::arg_value(args, "view")
        .and_then(Value::as_str)
        .unwrap_or("results")
        .to_string();
    let given = build_given(args, &["marker", "start_date", "end_date", "limit"]);

    if view == "results" {
        if let Err(err) = check_route(
            "get_labs(view='results')",
            &given,
            &["marker", "start_date", "end_date", "limit"],
            &[],
        ) {
            return err;
        }
        match get_lab_results_inner(&given, state).await {
            Ok(rows) => ToolOutcome::Value(json!({"results": rows})),
            Err(outcome) => outcome,
        }
    } else if view == "markers" {
        if let Err(err) = check_route("get_labs(view='markers')", &given, &["marker"], &[]) {
            return err;
        }
        match get_lab_markers_inner(&given, state).await {
            Ok(value) => ToolOutcome::Value(value),
            Err(outcome) => outcome,
        }
    } else {
        ToolOutcome::Value(choice_error(
            "view",
            &Value::String(view),
            &["results", "markers"],
        ))
    }
}

async fn get_lab_results_inner(
    given: &Map<String, Value>,
    state: &Arc<AppState>,
) -> Result<Vec<Value>, ToolOutcome> {
    let start = parse_date(given.get("start_date"), None, "start_date")?;
    let end = parse_date(given.get("end_date"), None, "end_date")?;
    let limit = parse_limit(given.get("limit"), 100, MAX_LIST_LIMIT)?;
    let marker = map_opt_str(given, "marker")?;

    let mut conn = acquire(state).await?;
    let rows = labs_service::list_results_range(&mut conn, marker.as_deref(), start, end, limit)
        .await
        .map_err(core_error_outcome)?;
    let catalog = labs_service::markers_map(&mut conn)
        .await
        .map_err(core_error_outcome)?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let cat = catalog.get(&r.marker);
        let (ref_low, ref_high) = effective_range(&r, cat);
        let flag = effective_flag(&r, cat);
        let mut map = match serialize_result(&r) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        map.insert("ref_low".into(), value_or_null_f64(ref_low));
        map.insert("ref_high".into(), value_or_null_f64(ref_high));
        map.insert(
            "flag".into(),
            flag.map(Value::String).unwrap_or(Value::Null),
        );
        out.push(Value::Object(map));
    }
    Ok(out)
}

async fn get_lab_markers_inner(
    given: &Map<String, Value>,
    state: &Arc<AppState>,
) -> Result<Value, ToolOutcome> {
    let marker = map_opt_str(given, "marker")?;
    let mut conn = acquire(state).await?;
    let Some(marker) = marker else {
        let rows = list_markers(&mut conn).await.map_err(core_error_outcome)?;
        let out: Vec<Value> = rows.iter().map(serialize_marker).collect();
        return Ok(json!({"markers": out}));
    };
    let row = get_marker(&mut conn, &normalize_marker(&marker))
        .await
        .map_err(core_error_outcome)?;
    let Some(row) = row else {
        return Ok(json!({"error": format!("No marker '{marker}' in the catalog")}));
    };
    let mut history = marker_history(&mut conn, &row.name)
        .await
        .map_err(core_error_outcome)?;
    let truncated = history.len() > MAX_HISTORY_ITEMS;
    if truncated {
        history = history.split_off(history.len() - MAX_HISTORY_ITEMS);
    }
    let mut map = match serialize_marker(&row) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let history_json = serde_json::to_value(&history).unwrap_or_else(|_| json!([]));
    map.insert("history".into(), history_json);
    map.insert("history_truncated".into(), json!(truncated));
    Ok(Value::Object(map))
}

// ── writes ───────────────────────────────────────────────────────────────────

const LOG_LAB_RESULT_PARAMS: &[&str] = &[
    "marker", "value", "on_date", "unit", "ref_low", "ref_high", "lab_name", "note", "override",
];
const UPDATE_LAB_RESULT_PARAMS: &[&str] = &[
    "result_id",
    "value",
    "marker",
    "on_date",
    "unit",
    "ref_low",
    "ref_high",
    "lab_name",
    "note",
    "override",
];
const LOG_LAB_RESULTS_PARAMS: &[&str] = &["results", "on_date", "lab_name", "override"];
const UPDATE_LAB_MARKER_PARAMS: &[&str] = &[
    "marker",
    "ref_low",
    "ref_high",
    "category",
    "tier",
    "retest_interval_days",
    "defer_until",
    "note",
];
const SAVE_LAB_ARG_KEYS: &[&str] = &[
    "marker",
    "value",
    "on_date",
    "unit",
    "ref_low",
    "ref_high",
    "lab_name",
    "results",
    "category",
    "tier",
    "retest_interval_days",
    "defer_until",
    "note",
    "override",
];

async fn save_lab(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let entry = super::common::arg_value(args, "entry")
        .and_then(Value::as_str)
        .unwrap_or("result")
        .to_string();
    let choices = ["result", "results", "marker"];
    if !choices.contains(&entry.as_str()) {
        return ToolOutcome::Value(choice_error("entry", &Value::String(entry), &choices));
    }
    let record_id = match super::common::opt_i64(args, "record_id") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let editing = record_id.is_some();
    let label = format!("save_lab(entry='{entry}')");

    let (accepted, required, inject_id): (&[&str], &[&str], bool) = match (entry.as_str(), editing)
    {
        ("result", false) => (LOG_LAB_RESULT_PARAMS, &["marker", "value"], false),
        ("result", true) => (UPDATE_LAB_RESULT_PARAMS, &["result_id"], true),
        ("results", false) => (LOG_LAB_RESULTS_PARAMS, &["results"], false),
        ("marker", false) => (UPDATE_LAB_MARKER_PARAMS, &["marker"], false),
        _ => {
            return ToolOutcome::Value(json!({
                "error": format!("{label} does not take record_id")
            }))
        }
    };

    let mut given = build_given(args, SAVE_LAB_ARG_KEYS);
    if inject_id {
        if let Some(id) = record_id {
            given.insert("result_id".to_string(), Value::from(id));
        }
    }
    if let Err(err) = check_route(&label, &given, accepted, required) {
        return err;
    }

    match entry.as_str() {
        "result" if !editing => log_lab_result(&given, state).await,
        "result" => update_lab_result(&given, state).await,
        "results" => log_lab_results(&given, state).await,
        "marker" => update_lab_marker(&given, state).await,
        _ => ToolOutcome::Value(choice_error("entry", &Value::String(entry), &choices)),
    }
}

async fn log_lab_result(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let marker = match given.get("marker").and_then(Value::as_str) {
        Some(m) => m.to_string(),
        None => return ToolOutcome::error("marker: Input should be a valid string"),
    };
    let value = match given.get("value").and_then(strict_f64) {
        Some(v) => v,
        None => return ToolOutcome::error("value: Input should be a valid number"),
    };
    let parsed_date = match parse_date(given.get("on_date"), Some(today_local()), "on_date") {
        Ok(d) => d.unwrap_or_else(today_local),
        Err(outcome) => return outcome,
    };
    let unit = match map_opt_str(given, "unit") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let ref_low = match map_opt_f64(given, "ref_low") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let ref_high = match map_opt_f64(given, "ref_high") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let lab_name = match map_opt_str(given, "lab_name") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let note = match map_opt_str(given, "note") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let override_conflict = given
        .get("override")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut conn = match acquire(state).await {
        Ok(c) => c,
        Err(outcome) => return outcome,
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let input = NewLabResult {
        date: parsed_date,
        marker,
        value,
        unit,
        ref_low,
        ref_high,
        lab_name,
        note,
        source: "mcp".to_string(),
        raw_payload_id: None,
        override_conflict,
    };
    let row = match labs_service::add_result(&mut conn, input).await {
        Ok(row) => row,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    let lang = owner_language(&mut conn).await;
    if let Err(e) = i18n::with_lang(
        lang,
        labs_service::refresh_alerts(&mut conn, None, None, None),
    )
    .await
    {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    ToolOutcome::Value(serialize_result(&row))
}

async fn update_lab_result(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let result_id = match given.get("result_id").and_then(strict_i64) {
        Some(id) => id,
        None => return ToolOutcome::error("result_id: Input should be a valid integer"),
    };
    let on_date = match parse_date(given.get("on_date"), None, "on_date") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let marker = match map_opt_str(given, "marker") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let value = match map_opt_f64(given, "value") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let unit = match map_opt_str(given, "unit") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let ref_low = match map_opt_f64(given, "ref_low") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let ref_high = match map_opt_f64(given, "ref_high") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let lab_name = match map_opt_str(given, "lab_name") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let note = match map_opt_str(given, "note") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let override_conflict = given
        .get("override")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut conn = match acquire(state).await {
        Ok(c) => c,
        Err(outcome) => return outcome,
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let patch = UpdateLabResult {
        on_date,
        marker,
        value,
        unit,
        ref_low,
        ref_high,
        lab_name,
        note,
    };
    let row = match labs_service::update_result_with_override(
        &mut conn,
        result_id,
        patch,
        override_conflict,
    )
    .await
    {
        Ok(row) => row,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    let Some(row) = row else {
        let _ = conn.rollback().await;
        return ToolOutcome::Value(json!({
            "error": format!("Lab result {result_id} not found")
        }));
    };
    let lang = owner_language(&mut conn).await;
    if let Err(e) = i18n::with_lang(
        lang,
        labs_service::refresh_alerts(&mut conn, None, None, None),
    )
    .await
    {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    ToolOutcome::Value(serialize_result(&row))
}

async fn log_lab_results(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let parsed_date = match parse_date(given.get("on_date"), Some(today_local()), "on_date") {
        Ok(d) => d.unwrap_or_else(today_local),
        Err(outcome) => return outcome,
    };
    let results = match given.get("results") {
        Some(v) if v.is_array() => v.clone(),
        _ => return ToolOutcome::error("results: Input should be a valid list"),
    };
    let lab_name = match map_opt_str(given, "lab_name") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let override_conflict = given
        .get("override")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut conn = match acquire(state).await {
        Ok(c) => c,
        Err(outcome) => return outcome,
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let extracted = json!({
        "date": format_date(parsed_date),
        "lab_name": lab_name,
        "results": results,
    });
    let summary = match labs_service::ingest_extracted(
        &mut conn,
        &extracted,
        None,
        override_conflict,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    let lang = owner_language(&mut conn).await;
    if let Err(e) = i18n::with_lang(
        lang,
        labs_service::refresh_alerts(&mut conn, None, None, None),
    )
    .await
    {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    let rows: Vec<Value> = summary.results.iter().map(serialize_result).collect();
    ToolOutcome::Value(json!({
        "created": summary.created,
        "skipped": summary.skipped,
        "results": rows,
    }))
}

async fn update_lab_marker(given: &Map<String, Value>, state: &Arc<AppState>) -> ToolOutcome {
    let marker = match given.get("marker").and_then(Value::as_str) {
        Some(m) => m.to_string(),
        None => return ToolOutcome::error("marker: Input should be a valid string"),
    };
    let parsed_defer = match parse_date(given.get("defer_until"), None, "defer_until") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let tier = match map_opt_i64(given, "tier") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    if let Some(t) = tier {
        if !(1..=3).contains(&t) {
            return ToolOutcome::Value(json!({"error": "tier must be 1, 2 or 3"}));
        }
    }
    let retest_interval_days = match map_opt_i64(given, "retest_interval_days") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    if let Some(days) = retest_interval_days {
        if days <= 0 {
            return ToolOutcome::Value(json!({"error": "retest_interval_days must be positive"}));
        }
    }
    let ref_low = match map_opt_f64(given, "ref_low") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let ref_high = match map_opt_f64(given, "ref_high") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let category = match map_opt_str(given, "category") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let note = match map_opt_str(given, "note") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };

    let mut conn = match acquire(state).await {
        Ok(c) => c,
        Err(outcome) => return outcome,
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let row = match get_marker(&mut conn, &normalize_marker(&marker)).await {
        Ok(row) => row,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    let Some(row) = row else {
        let _ = conn.rollback().await;
        return ToolOutcome::Value(json!({
            "error": format!("No marker '{marker}' in the catalog")
        }));
    };
    let patch = MarkerPatch {
        category,
        unit: None,
        ref_low,
        ref_high,
        tier,
        retest_interval_days,
        defer_until: None,
        note,
    };
    let updated = match labs_service::update_marker(&mut conn, row.id, patch).await {
        Ok(Some(updated)) => updated,
        Ok(None) => {
            let _ = conn.rollback().await;
            return ToolOutcome::Value(json!({
                "error": format!("No marker '{marker}' in the catalog")
            }));
        }
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if let Some(until) = parsed_defer {
        if let Err(e) = labs_service::defer_retest(&mut conn, &updated.name, until, None).await {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    }
    let lang = owner_language(&mut conn).await;
    if let Err(e) = i18n::with_lang(
        lang,
        labs_service::refresh_alerts(&mut conn, None, None, None),
    )
    .await
    {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    let final_row = match get_marker(&mut conn, &updated.name).await {
        Ok(Some(row)) => row,
        Ok(None) => updated,
        Err(e) => return core_error_outcome(e),
    };
    ToolOutcome::Value(serialize_marker(&final_row))
}
