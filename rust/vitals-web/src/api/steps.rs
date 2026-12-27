//! `/api/v1/steps` routes: the dated steps of the owner's plan.

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, patch};
use axum::Router;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use vitals_core::conflict_registrations::owner_today;
use vitals_core::db::Conn;
use vitals_core::enums::Source;
use vitals_runtime::AppState;
use vitals_signals::plan_steps_service::{self as steps, StepInput, STATUSES};

use super::common::{double_opt_str, parse_body_date};
use crate::api_errors::{invalid, map_result, not_found, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::{empty, json, json_ok, parse_json_object, query_str};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/steps", get(read_steps).post(create_step))
        .route("/steps/{step_id}", patch(update_step).delete(delete_step))
}

fn opt_int(obj: &Map<String, Value>, key: &str) -> ApiResult<Option<Option<i64>>> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(value) => value
            .as_i64()
            .map(|v| Some(Some(v)))
            .ok_or_else(|| invalid(format!("{key} must be an integer"))),
    }
}

/// Lay the fields the body carries over `input`.
fn overlay(obj: &Map<String, Value>, input: &mut StepInput) -> ApiResult<()> {
    if let Some(title) = double_opt_str(obj, "title")? {
        input.title = title.unwrap_or_default();
    }
    if let Some(date) = double_opt_str(obj, "date")? {
        input.date = parse_body_date(&date.unwrap_or_default())?;
    }
    if let Some(Some(domain)) = double_opt_str(obj, "domain")? {
        input.domain = domain;
    }
    if let Some(remind_at) = double_opt_str(obj, "remind_at")? {
        input.remind_at = remind_at;
    }
    if let Some(note) = double_opt_str(obj, "note")? {
        input.note = note;
    }
    if let Some(after) = opt_int(obj, "after_step_id")? {
        input.after_step_id = after;
    }
    Ok(())
}

async fn view_json(conn: &mut Conn, step_id: i64) -> ApiResult<Value> {
    let today = owner_today(conn).await.map_err(ApiError::from)?;
    map_result(steps::get_view(conn, step_id).await)?
        .map(|view| view.to_json(today))
        .ok_or_else(not_found)
}

async fn read_steps(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let status = query_str(&q, "status");
    if status.as_deref().is_some_and(|s| !STATUSES.contains(&s)) {
        return Err(invalid(format!(
            "status must be one of: {}",
            STATUSES.join(", ")
        )));
    }
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    let today = owner_today(&mut conn).await.map_err(ApiError::from)?;
    let rows: Vec<Value> = map_result(steps::list_views(&mut conn, status.as_deref()).await)?
        .iter()
        .map(|view| view.to_json(today))
        .collect();
    Ok(json_ok(&json!({"steps": rows})))
}

async fn create_step(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let obj = parse_json_object(&body).map_err(ApiError::from_response)?;
    if !obj.contains_key("date") {
        return Err(invalid("date is required"));
    }
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    let today = owner_today(&mut conn).await.map_err(ApiError::from)?;
    let mut input = StepInput::new("", today);
    overlay(&obj, &mut input)?;
    conn.begin().await.map_err(ApiError::from)?;
    let step = map_result(steps::create_step(&mut conn, &input, Source::Manual.as_str()).await)?;
    let out = view_json(&mut conn, step.id).await?;
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(StatusCode::CREATED, &out))
}

/// Edit the fields given, move the step by `postpone_days`, or set its status.
async fn update_step(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(step_id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    let obj = parse_json_object(&body).map_err(ApiError::from_response)?;
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let step = map_result(steps::get_step(&mut conn, step_id).await)?.ok_or_else(not_found)?;
    let before = StepInput::from_step(&step);
    let mut input = before.clone();
    overlay(&obj, &mut input)?;
    if input != before {
        map_result(steps::update_step(&mut conn, step_id, &input).await)?;
    }
    if let Some(Some(days)) = opt_int(&obj, "postpone_days")? {
        let today = owner_today(&mut conn).await.map_err(ApiError::from)?;
        map_result(steps::postpone(&mut conn, step_id, days, today).await)?
            .ok_or_else(|| invalid("a closed step cannot be moved"))?;
    }
    if let Some(Some(status)) = double_opt_str(&obj, "status")? {
        map_result(steps::set_status(&mut conn, step_id, &status).await)?;
    }
    let out = view_json(&mut conn, step_id).await?;
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_ok(&out))
}

async fn delete_step(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(step_id): Path<i64>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    if !map_result(steps::delete_step(&mut conn, step_id).await)? {
        return Err(not_found());
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(empty(StatusCode::NO_CONTENT))
}
