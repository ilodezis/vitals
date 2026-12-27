//! `/api/v1/reports` routes (ported from `web/api/reports.py`).

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::Router;
use jiff::civil::Date;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_core::errors::CoreError;
use vitals_platform::milestones_service::{self, MilestoneInput};
use vitals_platform::reports_service;
use vitals_runtime::AppState;

use crate::api_errors::{map_core_error, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::{
    camelize_keys, json as json_response, json_ok, no_content, parse_json_object,
};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/reports", get(read_reports))
        .route("/reports/milestones", post(create_milestone))
        .route(
            "/reports/milestones/{milestone_id}/status",
            patch(update_milestone_status),
        )
        .route(
            "/reports/milestones/{milestone_id}",
            delete(delete_milestone),
        )
        .route("/reports/digests", post(generate_digest))
        .route("/reports/briefs/build", post(build_brief))
        .route("/reports/briefs/test", post(send_test_brief))
}

fn unprocessable(field: &str, msg: &str) -> ApiError {
    ApiError(json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": [{"type": "missing", "loc": ["body", field], "msg": msg}]}),
    ))
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::from(CoreError::Validation(message.into()))
}

fn opt_string(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, ApiError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(unprocessable(key, "Input should be a valid string")),
    }
}

fn opt_f64(obj: &Map<String, Value>, key: &str) -> Result<Option<f64>, ApiError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_f64()),
        Some(_) => Err(unprocessable(key, "Input should be a valid number")),
    }
}

async fn read_reports(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    let data = reports_service::collect(&mut conn)
        .await
        .map_err(|e| ApiError(map_core_error(e)))?;
    let mut out = camelize_keys(&data);
    if let Some(obj) = out.as_object_mut() {
        for key in ["activeGoals", "closedGoals"] {
            let goals = data
                .get(if key == "activeGoals" {
                    "active_goals"
                } else {
                    "closed_goals"
                })
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            obj.insert(
                key.to_string(),
                Value::Array(goals.iter().map(project_milestone).collect()),
            );
        }
    }
    Ok(json_ok(&out))
}

fn opt_float(value: Option<&Value>) -> Value {
    value
        .and_then(Value::as_f64)
        .map(|v| serde_json::json!(v))
        .unwrap_or(Value::Null)
}

fn opt_value(map: &Map<String, Value>, key: &str) -> Value {
    map.get(key).cloned().unwrap_or(Value::Null)
}

/// Exact `MilestoneItem` (web/api/schemas/reports.py) projection: every
/// nullable field is always present, the service-only `method` is dropped and
/// `pct` serializes as float.
fn project_milestone(value: &Value) -> Value {
    let Some(map) = value.as_object() else {
        return value.clone();
    };
    let num_float = |key: &str| opt_float(map.get(key));
    json!({
        "id": opt_value(map, "id"),
        "name": opt_value(map, "name"),
        "domain": opt_value(map, "domain"),
        "status": opt_value(map, "status"),
        "paused": map.get("paused").and_then(Value::as_bool).unwrap_or(false),
        "targetValue": num_float("target_value"),
        "targetUnit": opt_value(map, "target_unit"),
        "deadline": opt_value(map, "deadline"),
        "daysLeft": opt_value(map, "days_left"),
        "current": num_float("current"),
        "remaining": num_float("remaining"),
        "pct": num_float("pct"),
        "closedOn": opt_value(map, "closed_on"),
        "deadlineMarginDays": opt_value(map, "deadline_margin_days"),
        "asOf": opt_value(map, "as_of"),
        "source": opt_value(map, "source"),
    })
}

async fn create_milestone(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let obj = parse_json_object(&body).map_err(ApiError::from_response)?;
    let name = match obj.get("name") {
        None | Some(Value::Null) => return Err(unprocessable("name", "Field required")),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err(unprocessable("name", "Input should be a valid string")),
    };
    if name.trim().is_empty() {
        return Err(invalid("name is required"));
    }
    let domain = match obj.get("domain") {
        None | Some(Value::Null) => "weight".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err(unprocessable("domain", "Input should be a valid string")),
    };
    let target_value = opt_f64(&obj, "target_value")?;
    let target_unit = opt_string(&obj, "target_unit")?;
    let deadline = match opt_string(&obj, "deadline")? {
        Some(raw) if !raw.is_empty() => match Date::strptime("%Y-%m-%d", &raw) {
            Ok(d) => Some(d),
            Err(_) => {
                return Err(invalid(format!("Invalid isoformat string: '{raw}'")));
            }
        },
        _ => None,
    };
    let note = opt_string(&obj, "note")?;

    let mut input = MilestoneInput::new(name.trim()).domain(domain);
    input.target_value = target_value;
    input.target_unit = target_unit;
    input.deadline = deadline;
    input.note = note;
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let row = milestones_service::create_milestone(&mut conn, &input)
        .await
        .map_err(ApiError::from)?;
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_response(StatusCode::CREATED, &json!({"id": row.id})).into_response())
}

async fn update_milestone_status(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
    Path(milestone_id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    let obj = parse_json_object(&body).map_err(ApiError::from_response)?;
    let status = match obj.get("status") {
        None | Some(Value::Null) => return Err(unprocessable("status", "Field required")),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err(unprocessable("status", "Input should be a valid string")),
    };
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let row = milestones_service::set_status(&mut conn, milestone_id, &status)
        .await
        .map_err(ApiError::from)?;
    let Some(row) = row else {
        let _ = conn.rollback().await;
        return Err(crate::api_errors::not_found());
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_ok(
        &json!({"ok": true, "id": row.id, "status": row.status}),
    ))
}

async fn delete_milestone(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
    Path(milestone_id): Path<i64>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let deleted = milestones_service::delete_milestone(&mut conn, milestone_id)
        .await
        .map_err(ApiError::from)?;
    if !deleted {
        let _ = conn.rollback().await;
        return Err(crate::api_errors::not_found());
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(no_content())
}

fn parse_pydantic_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if n.is_u64() {
                None
            } else {
                let f = n.as_f64()?;
                if f.is_finite()
                    && f.fract() == 0.0
                    && f >= (i64::MIN as f64)
                    && f < (i64::MAX as f64)
                {
                    Some(f as i64)
                } else {
                    None
                }
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

async fn generate_digest(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut period_days = 7i64;
    let raw = String::from_utf8_lossy(&body);
    if !raw.trim().is_empty() && raw.trim() != "null" {
        let obj = parse_json_object(&body).map_err(ApiError::from_response)?;
        if let Some(value) = obj.get("period_days") {
            period_days = parse_pydantic_int(value)
                .ok_or_else(|| unprocessable("periodDays", "Input should be a valid integer"))?;
        }
    }
    if !(1..=365).contains(&period_days) {
        return Err(invalid("period_days must be between 1 and 365"));
    }
    // No explicit BEGIN around the LLM call: the connection must not sit
    // "idle in transaction" while the network request is in flight. The
    // service inserts only after the model answers; commit any write at the end.
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    let result = match reports_service::generate_digest(&mut conn, period_days).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(e));
        }
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_ok(&camelize_keys(&result)))
}

async fn build_brief(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    let result = match reports_service::build_brief(&mut conn).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(e));
        }
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_ok(&camelize_keys(&result)))
}

async fn send_test_brief(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    let cfg = vitals_proactive::llm::load_config();
    let notifier = vitals_notify::channels::build_notifier(Some(&cfg));
    let result = match reports_service::send_test_brief(&mut conn, notifier.as_deref()).await {
        Ok(value) => value,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(e));
        }
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_ok(&json!({"ok": true, "result": result})))
}
