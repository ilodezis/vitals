//! `/api/v1/nutrition` routes (ported from `web/api/nutrition.py`).

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, patch, post};
use axum::Router;
use jiff::civil::{Date, Time};
use jiff::ToSpan;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use vitals_core::conflict_registrations::owner_today;
use vitals_core::db::Conn;
use vitals_fitness::nutrition_service::{self, MealPatch, NewMeal};
use vitals_runtime::AppState;

use crate::api_errors::{ensure_module, not_found, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::{self, no_content, parse_json_object};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/nutrition", get(read_nutrition))
        .route("/nutrition/meals", post(create_meal))
        .route(
            "/nutrition/meals/{meal_id}",
            patch(update_meal).delete(delete_meal),
        )
}

async fn acquire(state: &Arc<AppState>) -> ApiResult<Conn> {
    state.db.acquire().await.map_err(ApiError::from)
}

fn body_detail(field: &str, kind: &str, msg: &str, input: Option<&Value>) -> ApiError {
    let mut item = Map::new();
    item.insert("type".into(), json!(kind));
    item.insert("loc".into(), json!(["body", field]));
    item.insert("msg".into(), json!(msg));
    if let Some(v) = input {
        item.insert("input".into(), v.clone());
    }
    ApiError::from_response(http_util::json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": [Value::Object(item)]}),
    ))
}

fn missing(field: &str) -> ApiError {
    body_detail(field, "missing", "Field required", None)
}

fn parse_date_str(s: &str) -> Option<Date> {
    Date::strptime("%Y-%m-%d", s).ok()
}

fn parse_date_value(v: &Value, wire: &str) -> ApiResult<Date> {
    let Some(s) = v.as_str() else {
        return Err(body_detail(
            wire,
            "date_type",
            "Input should be a valid date",
            Some(v),
        ));
    };
    parse_date_str(s).ok_or_else(|| {
        body_detail(
            wire,
            "date_from_datetime_parsing",
            "Input should be a valid date",
            Some(v),
        )
    })
}

fn req_date(map: &Map<String, Value>, key: &str, wire: &str) -> ApiResult<Date> {
    let v = map.get(key).ok_or_else(|| missing(wire))?;
    if v.is_null() {
        return Err(body_detail(
            wire,
            "date_type",
            "Input should be a valid date",
            Some(v),
        ));
    }
    parse_date_value(v, wire)
}

fn opt_date(map: &Map<String, Value>, key: &str, wire: &str) -> ApiResult<Option<Date>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => parse_date_value(v, wire).map(Some),
    }
}

fn req_str(map: &Map<String, Value>, key: &str, wire: &str) -> ApiResult<String> {
    let v = map.get(key).ok_or_else(|| missing(wire))?;
    match v.as_str() {
        Some(s) => Ok(s.to_string()),
        None => Err(body_detail(
            wire,
            "string_type",
            "Input should be a valid string",
            Some(v),
        )),
    }
}

fn opt_str(map: &Map<String, Value>, key: &str, wire: &str) -> ApiResult<Option<String>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_str() {
            Some(s) => Ok(Some(s.to_string())),
            None => Err(body_detail(
                wire,
                "string_type",
                "Input should be a valid string",
                Some(v),
            )),
        },
    }
}

fn opt_f64(map: &Map<String, Value>, key: &str, wire: &str) -> ApiResult<Option<f64>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_f64() {
            Some(f) => Ok(Some(f)),
            None => Err(body_detail(
                wire,
                "float_parsing",
                "Input should be a valid number",
                Some(v),
            )),
        },
    }
}

fn opt_override(map: &Map<String, Value>) -> ApiResult<bool> {
    match map.get("override") {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::Null) => Err(body_detail(
            "override",
            "bool_type",
            "Input should be a valid boolean",
            Some(&Value::Null),
        )),
        Some(v) => Err(body_detail(
            "override",
            "bool_parsing",
            "Input should be a valid boolean",
            Some(v),
        )),
    }
}

fn parse_web_time(raw: &str) -> Option<Time> {
    Time::strptime("%H:%M", raw)
        .or_else(|_| Time::strptime("%H:%M:%S", raw))
        .or_else(|_| Time::strptime("%H:%M:%S%.f", raw))
        .ok()
}

fn round1(value: f64) -> f64 {
    super::common::round_dec(value, 1)
}

fn value_f64(v: Option<&Value>, default: f64) -> f64 {
    v.and_then(Value::as_f64).unwrap_or(default)
}

fn effective_config(state: &AppState) -> vitals_core::config::CoreConfig {
    let mut cfg = state.config();
    if let Some(v) = vitals_core::runtime_settings::env("VITALS_NUTRITION_PROTEIN_TARGET_G") {
        if let Ok(f) = v.trim().parse::<f64>() {
            cfg.nutrition_protein_target_g = f;
        }
    }
    if let Some(v) = vitals_core::runtime_settings::env("VITALS_NUTRITION_CALORIES_MIN") {
        if let Ok(i) = v.trim().parse::<i64>() {
            cfg.nutrition_calories_min = i;
        }
    }
    if let Some(v) = vitals_core::runtime_settings::env("VITALS_NUTRITION_CALORIES_MAX") {
        if let Ok(i) = v.trim().parse::<i64>() {
            cfg.nutrition_calories_max = i;
        }
    }
    cfg
}

// ── GET /api/v1/nutrition ───────────────────────────────────────────────────

fn query_date(raw: &str) -> ApiResult<Date> {
    parse_date_str(raw).ok_or_else(|| {
        ApiError::from_response(http_util::json(
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!({"detail": [{
                "type": "date_from_datetime_parsing",
                "loc": ["query", "date"],
                "msg": "Input should be a valid date",
                "input": raw,
            }]}),
        ))
    })
}

async fn read_nutrition(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    match read_nutrition_inner(state, &q).await {
        Ok(r) => r,
        Err(ApiError(resp)) => resp,
    }
}

async fn read_nutrition_inner(
    state: Arc<AppState>,
    q: &HashMap<String, String>,
) -> ApiResult<Response> {
    let mut conn = acquire(&state).await?;
    ensure_module(&state, &mut conn, "nutrition").await?;

    let today = owner_today(&mut conn).await.map_err(ApiError::from)?;
    let selected_date = match q.get("date") {
        Some(raw) => query_date(raw)?,
        None => today,
    };

    let day_meals = nutrition_service::list_meals_for_date(&mut conn, selected_date)
        .await
        .map_err(ApiError::from)?;
    let cfg = effective_config(&state);
    let summary = nutrition_service::daily_summary(&mut conn, selected_date, &cfg)
        .await
        .map_err(ApiError::from)?;
    let recent = nutrition_service::nutrition_summary(&mut conn, today - 29.days(), today, &cfg)
        .await
        .map_err(ApiError::from)?;
    let goals_data = nutrition_service::get_goals(&cfg);

    let totals = summary.get("totals");
    let cal = value_f64(totals.and_then(|t| t.get("calories")), 0.0);
    let prot = value_f64(totals.and_then(|t| t.get("protein_g")), 0.0);
    let fat = value_f64(totals.and_then(|t| t.get("fat_g")), 0.0);
    let carbs = value_f64(totals.and_then(|t| t.get("carbs_g")), 0.0);

    let cal_max = goals_data.calories_max as f64;
    let prot_target = goals_data.protein_target_g;
    let cal_pct = if cal_max != 0.0 {
        round1(cal / cal_max * 100.0)
    } else {
        0.0
    };
    let prot_pct = if prot_target != 0.0 {
        round1(prot / prot_target * 100.0)
    } else {
        0.0
    };

    let totals_value = json!({
        "calories": cal,
        "protein_g": prot,
        "fat_g": fat,
        "carbs_g": carbs,
    });
    let split = nutrition_service::macro_energy_shares(&totals_value);
    let split_f = |key: &str| split.get(key).and_then(Value::as_f64).unwrap_or(0.0);

    let meals_out: Vec<Value> = day_meals.iter().map(|m| m.to_json()).collect();
    let recent_days: Vec<Value> = recent
        .get("per_day")
        .and_then(Value::as_array)
        .map(|days| {
            days.iter()
                .map(|d| {
                    json!({
                        "date": d.get("date").and_then(Value::as_str).unwrap_or_default(),
                        "calories": value_f64(d.get("calories"), 0.0),
                        "protein_g": value_f64(d.get("protein_g"), 0.0),
                        "meal_count": d.get("meal_count").and_then(Value::as_i64).unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let body = json!({
        "date": selected_date.strftime("%Y-%m-%d").to_string(),
        "today_date": today.strftime("%Y-%m-%d").to_string(),
        "is_today": selected_date == today,
        "prev_date": (selected_date - 1.days()).strftime("%Y-%m-%d").to_string(),
        "next_date": (selected_date + 1.days()).strftime("%Y-%m-%d").to_string(),
        "totals": {
            "calories": cal,
            "protein_g": prot,
            "fat_g": fat,
            "carbs_g": carbs,
        },
        "goals": {
            "calories_min": goals_data.calories_min as f64,
            "calories_max": cal_max,
            "protein_target_g": prot_target,
            "fat_target_g": 65.0,
            "carbs_target_g": 200.0,
        },
        "calories_pct": cal_pct,
        "protein_pct": prot_pct,
        "macro_split": {
            "protein_pct": split_f("protein"),
            "fat_pct": split_f("fat"),
            "carbs_pct": split_f("carbs"),
        },
        "meals": meals_out,
        "recent_days": recent_days,
    });
    Ok(http_util::json_ok(&body))
}

// ── POST /api/v1/nutrition/meals ────────────────────────────────────────────

async fn create_meal(State(state): State<Arc<AppState>>, _auth: Authed, body: Bytes) -> Response {
    match create_meal_inner(state, &body).await {
        Ok(r) => r,
        Err(ApiError(resp)) => resp,
    }
}

async fn create_meal_inner(state: Arc<AppState>, bytes: &[u8]) -> ApiResult<Response> {
    let mut conn = acquire(&state).await?;
    ensure_module(&state, &mut conn, "nutrition").await?;
    let map = parse_json_object(bytes).map_err(ApiError::from_response)?;

    let date = req_date(&map, "date", "date")?;
    let name = req_str(&map, "name", "name")?;
    let time = opt_str(&map, "time", "time")?;
    let calories = opt_f64(&map, "calories", "calories")?;
    let protein_g = opt_f64(&map, "protein_g", "protein_g")?;
    let fat_g = opt_f64(&map, "fat_g", "fat_g")?;
    let carbs_g = opt_f64(&map, "carbs_g", "carbs_g")?;
    let note = opt_str(&map, "note", "note")?;
    let override_flag = opt_override(&map)?;

    let parsed_time = match time.as_deref().filter(|s| !s.is_empty()) {
        Some(raw) => Some(parse_web_time(raw).ok_or_else(|| {
            body_detail(
                "time",
                "time_parsing",
                "Input should be a valid time (HH:MM or HH:MM:SS)",
                Some(&Value::String(raw.to_string())),
            )
        })?),
        None => None,
    };

    let mut meal = NewMeal::new(date, name)
        .macros(calories, protein_g, fat_g, carbs_g)
        .override_conflict(override_flag);
    if let Some(t) = parsed_time {
        meal = meal.eaten_at(t);
    }
    if let Some(n) = note {
        meal = meal.note(n);
    }

    conn.begin().await.map_err(ApiError::from)?;
    let row = match nutrition_service::log_meal(&mut conn, &meal).await {
        Ok(r) => r,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(e));
        }
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(http_util::json(StatusCode::CREATED, &json!({"id": row.id})))
}

// ── PATCH /api/v1/nutrition/meals/{meal_id} ─────────────────────────────────

fn path_id(raw: &str) -> ApiResult<i64> {
    raw.trim().parse::<i64>().map_err(|_| {
        ApiError::from_response(http_util::json(
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!({"detail": [{
                "type": "int_parsing",
                "loc": ["path", "meal_id"],
                "msg": "Input should be a valid integer, unable to parse string as an integer",
            }]}),
        ))
    })
}

async fn update_meal(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(meal_id): Path<String>,
    body: Bytes,
) -> Response {
    match update_meal_inner(state, &meal_id, &body).await {
        Ok(r) => r,
        Err(ApiError(resp)) => resp,
    }
}

async fn update_meal_inner(
    state: Arc<AppState>,
    meal_id_raw: &str,
    bytes: &[u8],
) -> ApiResult<Response> {
    let mut conn = acquire(&state).await?;
    ensure_module(&state, &mut conn, "nutrition").await?;
    let meal_id = path_id(meal_id_raw)?;
    let map = parse_json_object(bytes).map_err(ApiError::from_response)?;

    // Pydantic validates the whole patch model before the handler runs.
    let body_date = opt_date(&map, "date", "date")?;
    let body_name = opt_str(&map, "name", "name")?;
    let body_time = opt_str(&map, "time", "time")?;
    let body_calories = opt_f64(&map, "calories", "calories")?;
    let body_protein = opt_f64(&map, "protein_g", "protein_g")?;
    let body_fat = opt_f64(&map, "fat_g", "fat_g")?;
    let body_carbs = opt_f64(&map, "carbs_g", "carbs_g")?;
    let body_note = opt_str(&map, "note", "note")?;
    let override_conflict = opt_override(&map)?;

    let new_time = if map.contains_key("time") {
        match body_time.as_deref() {
            None | Some("") => Some(None),
            Some(raw) => Some(Some(parse_web_time(raw).ok_or_else(|| {
                body_detail(
                    "time",
                    "time_parsing",
                    "Input should be a valid time (HH:MM or HH:MM:SS)",
                    Some(&Value::String(raw.to_string())),
                )
            })?)),
        }
    } else {
        None
    };
    let patch = MealPatch {
        on_date: body_date,
        name: body_name,
        eaten_at: new_time,
        calories: map.contains_key("calories").then_some(body_calories),
        protein_g: map.contains_key("protein_g").then_some(body_protein),
        fat_g: map.contains_key("fat_g").then_some(body_fat),
        carbs_g: map.contains_key("carbs_g").then_some(body_carbs),
        note: map.contains_key("note").then_some(body_note),
    };
    conn.begin().await.map_err(ApiError::from)?;
    let updated = match nutrition_service::update_meal_patch_with_override(
        &mut conn,
        meal_id,
        &patch,
        override_conflict,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(e));
        }
    };
    let Some(updated) = updated else {
        let _ = conn.rollback().await;
        return Err(not_found());
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(http_util::json_ok(&json!({"id": updated.id})))
}

async fn delete_meal(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(meal_id): Path<String>,
) -> Response {
    match delete_meal_inner(state, &meal_id).await {
        Ok(r) => r,
        Err(ApiError(resp)) => resp,
    }
}

async fn delete_meal_inner(state: Arc<AppState>, meal_id_raw: &str) -> ApiResult<Response> {
    let mut conn = acquire(&state).await?;
    ensure_module(&state, &mut conn, "nutrition").await?;
    let meal_id = path_id(meal_id_raw)?;
    conn.begin().await.map_err(ApiError::from)?;
    let deleted = match nutrition_service::delete_meal(&mut conn, meal_id).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(e));
        }
    };
    if !deleted {
        let _ = conn.rollback().await;
        return Err(not_found());
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(no_content())
}
