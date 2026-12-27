//! MCP tool handlers for `nutrition` (get_nutrition, save_meal).

use jiff::civil::{Date, Time};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use vitals_core::conflict_registrations::owner_today;
use vitals_core::db::{Conn, DbRow, DbRowHelpers, SqlVal};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::params;
use vitals_core::timeutils::format_iso_dt;
use vitals_fitness::nutrition_service::{self, MealPatch, NewMeal};
use vitals_runtime::AppState;
use vitals_settings::profile_store;

use super::common::{
    arg_present, choice_error, describe_value, ensure_module_enabled, opt_bool, opt_f64, opt_str,
    opt_str_list, parse_date, parse_limit, parse_time, MAX_LIST_LIMIT,
};
use super::{core_error_outcome, ToolOutcome};

const NOISE_COLUMNS: &[&str] = &["domain", "created_at", "updated_at", "raw_payload_id"];
const MEAL_CLEARABLE: &[&str] = &[
    "eaten_at",
    "calories",
    "protein_g",
    "fat_g",
    "carbs_g",
    "note",
];

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    let result = match name {
        "get_nutrition" => handle_get_nutrition(args, state).await,
        "save_meal" => handle_save_meal(args, state).await,
        _ => return None,
    };
    Some(match result {
        Ok(v) => ToolOutcome::Value(v),
        Err(outcome) => outcome,
    })
}

fn parse_loose_time(raw: &str) -> Option<Time> {
    Time::strptime("%H:%M", raw)
        .or_else(|_| Time::strptime("%H:%M:%S", raw))
        .or_else(|_| Time::strptime("%H:%M:%S%.f", raw))
        .ok()
}

fn time_isoformat(t: Time) -> String {
    let base = t.strftime("%H:%M:%S").to_string();
    let micros = t.subsec_nanosecond() / 1000;
    if micros != 0 {
        format!("{base}.{micros:06}")
    } else {
        base
    }
}

/// Python `serialize_row` for `meal_logs`: drop bookkeeping and nulls, emit
/// `eaten_at` (ISO time or explicit null) and `logged_at` (UTC -> local ISO offset).
fn meal_row_value(row: &DbRow) -> Value {
    let mut out = Map::new();
    for (col, value) in row.iter() {
        if NOISE_COLUMNS.contains(&col.as_str()) {
            continue;
        }
        if value.is_null() {
            continue;
        }
        if col == "eaten_at" {
            if let Some(s) = value.as_str() {
                let converted = match parse_loose_time(s) {
                    Some(t) => time_isoformat(t),
                    None => s.to_string(),
                };
                out.insert(col.clone(), Value::String(converted));
            } else {
                out.insert(col.clone(), value.clone());
            }
        } else {
            out.insert(col.clone(), value.clone());
        }
    }
    if let Some(created) = row.opt_datetime("created_at") {
        out.insert(
            "logged_at".to_string(),
            Value::String(format_iso_dt(created, true, true)),
        );
    }
    out.entry("eaten_at".to_string()).or_insert(Value::Null);
    Value::Object(out)
}

async fn serialize_written_meal(conn: &mut Conn, id: i64) -> CoreResult<Value> {
    let row = conn
        .query_one("SELECT * FROM meal_logs WHERE id = ?", params![id])
        .await?
        .ok_or_else(|| CoreError::NotFound(format!("meal {id}")))?;
    Ok(meal_row_value(&row))
}

fn core_error_value(err: CoreError) -> Result<Value, ToolOutcome> {
    match core_error_outcome(err) {
        ToolOutcome::Value(v) => Ok(v),
        other => Err(other),
    }
}

// ── get_nutrition ───────────────────────────────────────────────────────────

fn arg_str_default(args: &Value, key: &str, default: &str) -> Result<String, ToolOutcome> {
    Ok(opt_str(args, key)?.unwrap_or_else(|| default.to_string()))
}

async fn effective_config(
    conn: &mut Conn,
    state: &AppState,
) -> CoreResult<vitals_core::config::CoreConfig> {
    let mut cfg = state.config();
    let stored = profile_store::read_nutrition_goals(conn).await?;
    if let Some(f) = stored
        .get("nutrition_protein_target_g")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
    {
        cfg.nutrition_protein_target_g = f;
    }
    if let Some(i) = stored
        .get("nutrition_calories_min")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v as i64)
    {
        cfg.nutrition_calories_min = i;
    }
    if let Some(i) = stored
        .get("nutrition_calories_max")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v as i64)
    {
        cfg.nutrition_calories_max = i;
    }
    Ok(cfg)
}

async fn get_nutrition_summary(args: &Value, state: &Arc<AppState>) -> Result<Value, ToolOutcome> {
    let mut conn = state.db.acquire().await.map_err(core_error_outcome)?;
    let today = owner_today(&mut conn).await.map_err(core_error_outcome)?;
    let start = parse_date(args.get("start_date"), Some(today), "start_date")?.unwrap_or(today);
    let end = parse_date(args.get("end_date"), Some(today), "end_date")?.unwrap_or(today);
    let cfg = effective_config(&mut conn, state)
        .await
        .map_err(core_error_outcome)?;
    let result = if start == end {
        nutrition_service::daily_summary(&mut conn, start, &cfg).await
    } else {
        nutrition_service::nutrition_summary(&mut conn, start, end, &cfg).await
    };
    match result {
        Ok(v) => Ok(v),
        Err(e) => core_error_value(e),
    }
}

async fn search_meals(
    conn: &mut Conn,
    query: Option<&str>,
    start: Option<Date>,
    end: Option<Date>,
    limit: i64,
) -> CoreResult<Vec<Value>> {
    let mut sql = "SELECT * FROM meal_logs WHERE 1 = 1".to_string();
    let mut binds: Vec<SqlVal> = Vec::new();
    if let Some(q) = query.filter(|q| !q.is_empty()) {
        sql.push_str(" AND LOWER(name) LIKE LOWER(?)");
        binds.push(SqlVal::Text(format!("%{q}%")));
    }
    if let Some(s) = start {
        sql.push_str(" AND date >= ?");
        binds.push(SqlVal::Date(s));
    }
    if let Some(e) = end {
        sql.push_str(" AND date <= ?");
        binds.push(SqlVal::Date(e));
    }
    sql.push_str(
        " ORDER BY date DESC, CASE WHEN eaten_at IS NULL THEN 1 ELSE 0 END, eaten_at DESC LIMIT ?",
    );
    binds.push(SqlVal::Int(limit));
    let rows = conn.query_all(&sql, binds).await?;
    Ok(rows.iter().map(meal_row_value).collect())
}

async fn get_nutrition_meals(args: &Value, state: &Arc<AppState>) -> Result<Value, ToolOutcome> {
    let start = parse_date(args.get("start_date"), None, "start_date")?;
    let end = parse_date(args.get("end_date"), None, "end_date")?;
    let query = opt_str(args, "query")?;
    let limit = parse_limit(args.get("limit"), 50, MAX_LIST_LIMIT)?;
    let mut conn = state.db.acquire().await.map_err(core_error_outcome)?;
    match search_meals(&mut conn, query.as_deref(), start, end, limit).await {
        Ok(rows) => Ok(json!({"meals": rows})),
        Err(e) => Err(core_error_outcome(e)),
    }
}

async fn handle_get_nutrition(args: &Value, state: &Arc<AppState>) -> Result<Value, ToolOutcome> {
    let view = arg_str_default(args, "view", "summary")?;
    if view == "summary" {
        let mut unused: Vec<String> = Vec::new();
        if arg_present(args, "limit") {
            unused.push("limit".to_string());
        }
        if arg_present(args, "query") {
            unused.push("query".to_string());
        }
        if !unused.is_empty() {
            unused.sort();
            return Ok(json!({
                "error": format!(
                    "get_nutrition(view='summary') does not take: {}",
                    unused.join(", ")
                )
            }));
        }
        return get_nutrition_summary(args, state).await;
    }
    if view == "meals" {
        return get_nutrition_meals(args, state).await;
    }
    Ok(choice_error(
        "view",
        &Value::String(view),
        &["summary", "meals"],
    ))
}

// ── save_meal ───────────────────────────────────────────────────────────────

async fn log_meal_handler(args: &Value, state: &Arc<AppState>) -> Result<Value, ToolOutcome> {
    let mut conn = state.db.acquire().await.map_err(core_error_outcome)?;
    let today = owner_today(&mut conn).await.map_err(core_error_outcome)?;
    let on_date = parse_date(args.get("on_date"), Some(today), "on_date")?.unwrap_or(today);
    let eaten_at = parse_time(args.get("eaten_at"), "eaten_at")?;
    let name = match args.get("name") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => {
            return Err(ToolOutcome::error(format!(
                "name must be a string, got {}",
                describe_value(other)
            )))
        }
        None => return Ok(json!({"error": "save_meal(entry='meal') needs: name"})),
    };
    let calories = opt_f64(args, "calories")?;
    let protein_g = opt_f64(args, "protein_g")?;
    let fat_g = opt_f64(args, "fat_g")?;
    let carbs_g = opt_f64(args, "carbs_g")?;
    let note = opt_str(args, "note")?;
    let override_flag = opt_bool(args, "override")?.unwrap_or(false);

    let mut meal = NewMeal::new(on_date, name)
        .source("mcp")
        .macros(calories, protein_g, fat_g, carbs_g)
        .override_conflict(override_flag);
    if let Some(t) = eaten_at {
        meal = meal.eaten_at(t);
    }
    if let Some(n) = note {
        meal = meal.note(n);
    }

    conn.begin().await.map_err(core_error_outcome)?;
    let row = match nutrition_service::log_meal(&mut conn, &meal).await {
        Ok(r) => r,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_value(e);
        }
    };
    let serialized = match serialize_written_meal(&mut conn, row.id).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_value(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return Err(core_error_outcome(e));
    }
    Ok(serialized)
}

async fn update_meal_handler(
    args: &Value,
    state: &Arc<AppState>,
    meal_id: i64,
) -> Result<Value, ToolOutcome> {
    let parsed_date = parse_date(args.get("on_date"), None, "on_date")?;
    let parsed_time = parse_time(args.get("eaten_at"), "eaten_at")?;
    let name_arg = opt_str(args, "name")?;
    let calories_arg = opt_f64(args, "calories")?;
    let protein_arg = opt_f64(args, "protein_g")?;
    let fat_arg = opt_f64(args, "fat_g")?;
    let carbs_arg = opt_f64(args, "carbs_g")?;
    let note_arg = opt_str(args, "note")?;
    let clear_arg = opt_str_list(args, "clear")?;

    let mut conn = state.db.acquire().await.map_err(core_error_outcome)?;
    match nutrition_service::get_meal(&mut conn, meal_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return Ok(json!({"error": format!("Meal {meal_id} not found")})),
        Err(e) => return Err(core_error_outcome(e)),
    }

    let mut patch = MealPatch {
        on_date: parsed_date,
        name: name_arg,
        eaten_at: parsed_time.map(Some),
        calories: calories_arg.map(Some),
        protein_g: protein_arg.map(Some),
        fat_g: fat_arg.map(Some),
        carbs_g: carbs_arg.map(Some),
        note: note_arg.map(Some),
    };

    if let Some(clear) = clear_arg {
        let allowed: BTreeSet<&str> = MEAL_CLEARABLE.iter().copied().collect();
        let unknown: Vec<String> = clear
            .iter()
            .filter(|f| !allowed.contains(f.as_str()))
            .cloned()
            .collect::<BTreeSet<String>>()
            .into_iter()
            .collect();
        if !unknown.is_empty() {
            return Ok(json!({
                "error": format!(
                    "cannot clear {} — clearable: {}",
                    super::common::describe_list(&unknown),
                    MEAL_CLEARABLE.join(", ")
                )
            }));
        }
        for field in &clear {
            patch.clear(field);
        }
    }
    conn.begin().await.map_err(core_error_outcome)?;
    let updated = match nutrition_service::update_meal_patch(&mut conn, meal_id, &patch).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_value(e);
        }
    };
    let Some(updated) = updated else {
        let _ = conn.rollback().await;
        return Ok(json!({"error": format!("Meal {meal_id} not found")}));
    };
    let serialized = match serialize_written_meal(&mut conn, updated.id).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_value(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return Err(core_error_outcome(e));
    }
    Ok(serialized)
}

async fn handle_save_meal(args: &Value, state: &Arc<AppState>) -> Result<Value, ToolOutcome> {
    ensure_module_enabled(state, "nutrition").await?;
    let record_id = super::common::opt_i64(args, "record_id")?;
    if let Some(meal_id) = record_id {
        // update_meal(meal_id, name, ..., clear) — no override parameter.
        if arg_present(args, "override") {
            return Ok(json!({
                "error": "save_meal(entry='meal') does not take: override"
            }));
        }
        update_meal_handler(args, state, meal_id).await
    } else {
        // log_meal(name, ...) — no clear parameter.
        if arg_present(args, "clear") {
            return Ok(json!({
                "error": "save_meal(entry='meal') does not take: clear"
            }));
        }
        if !arg_present(args, "name") {
            return Ok(json!({
                "error": "save_meal(entry='meal') needs: name"
            }));
        }
        log_meal_handler(args, state).await
    }
}
