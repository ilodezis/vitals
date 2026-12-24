//! `/api/v1/charts` routes (ported from `web/api/charts.py`).

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::errors::CoreError;
use vitals_runtime::AppState;
use vitals_settings::{language_service, modules_service};

use crate::api_errors::{map_core_error, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::{json, json_ok, no_content, parse_json_object};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/charts", get(read_charts).post(create_chart))
        .route("/charts/{chart_id}", axum::routing::delete(delete_chart))
}

fn unprocessable_at(loc: Vec<Value>, kind: &str, msg: &str) -> ApiError {
    ApiError(json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": [{"type": kind, "loc": loc, "msg": msg}]}),
    ))
}

fn unprocessable(field: &str, kind: &str, msg: &str) -> ApiError {
    unprocessable_at(vec![json!("body"), json!(field)], kind, msg)
}

fn series_unprocessable(idx: usize, field: Option<&str>, kind: &str, msg: &str) -> ApiError {
    let mut loc = vec![json!("body"), json!("series"), json!(idx)];
    if let Some(field) = field {
        loc.push(json!(field));
    }
    unprocessable_at(loc, kind, msg)
}

async fn read_charts(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    let enabled = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let lang = language_service::get_language(&mut conn, Some(&state.redis)).await;
    let mut data =
        vitals_platform::charts_service::collect(&mut conn, Some(&state.redis), &enabled, &lang)
            .await
            .map_err(|e| ApiError(map_core_error(e)))?;
    // ChartsView models charts/items (camelCase), but `catalog` is an untyped
    // dict[str, Any] in Pydantic and keeps its snake_case keys untouched.
    if let Some(charts) = data.get_mut("charts").and_then(Value::as_array_mut) {
        for chart in charts {
            if let Some(series) = chart.get_mut("series").and_then(Value::as_array_mut) {
                for s in series {
                    if let Some(obj) = s.as_object_mut() {
                        if let Some(slot) = obj.remove("color_slot") {
                            obj.insert("colorSlot".to_string(), slot);
                        }
                    }
                }
            }
        }
    }
    Ok(json_ok(&data))
}

async fn create_chart(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let obj = parse_json_object(&body).map_err(ApiError::from_response)?;
    // Pydantic validates the whole request model before the handler runs:
    // fields in declaration order (name, series, normalize; then each series
    // item's domain, metric_key, param, label) and empty metric_key is only
    // filtered by the handler after every item passed validation.
    let name = match obj.get("name") {
        None | Some(Value::Null) => {
            return Err(unprocessable("name", "missing", "Field required"));
        }
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return Err(unprocessable(
                "name",
                "string_type",
                "Input should be a valid string",
            ));
        }
    };
    let series_input: Vec<Value> = match obj.get("series") {
        None => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            return Err(unprocessable(
                "series",
                "list_type",
                "Input should be a valid list",
            ));
        }
    };
    let normalize = match obj.get("normalize") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(unprocessable(
                "normalize",
                "bool_type",
                "Input should be a valid boolean",
            ));
        }
    };
    let mut series_dicts: Vec<Value> = Vec::new();
    for (idx, item) in series_input.iter().enumerate() {
        let Some(s) = item.as_object() else {
            return Err(series_unprocessable(
                idx,
                None,
                "model_attributes_type",
                "Input should be a valid dictionary or object",
            ));
        };
        let domain = match s.get("domain") {
            None | Some(Value::Null) => {
                return Err(series_unprocessable(
                    idx,
                    Some("domain"),
                    "missing",
                    "Field required",
                ));
            }
            Some(Value::String(v)) => v.clone(),
            Some(_) => {
                return Err(series_unprocessable(
                    idx,
                    Some("domain"),
                    "string_type",
                    "Input should be a valid string",
                ));
            }
        };
        let metric_key = match s.get("metric_key") {
            None | Some(Value::Null) => {
                return Err(series_unprocessable(
                    idx,
                    Some("metric_key"),
                    "missing",
                    "Field required",
                ));
            }
            Some(Value::String(v)) => v.clone(),
            Some(_) => {
                return Err(series_unprocessable(
                    idx,
                    Some("metric_key"),
                    "string_type",
                    "Input should be a valid string",
                ));
            }
        };
        let param = match s.get("param") {
            Some(Value::String(v)) => Some(Value::String(v.clone())),
            Some(Value::Null) | None => None,
            Some(_) => {
                return Err(series_unprocessable(
                    idx,
                    Some("param"),
                    "string_type",
                    "Input should be a valid string",
                ));
            }
        };
        let label = match s.get("label") {
            Some(Value::String(v)) => Some(Value::String(v.clone())),
            Some(Value::Null) | None => None,
            Some(_) => {
                return Err(series_unprocessable(
                    idx,
                    Some("label"),
                    "string_type",
                    "Input should be a valid string",
                ));
            }
        };
        if metric_key.is_empty() {
            continue;
        }
        series_dicts.push(json!({
            "domain": domain,
            "metric_key": metric_key,
            "param": param,
            "label": label,
        }));
    }
    if name.trim().is_empty() {
        return Err(ApiError::from(CoreError::Validation(
            "name is required".to_string(),
        )));
    }
    if series_dicts.is_empty() {
        return Err(ApiError::from(CoreError::Validation(
            "at least one series is required".to_string(),
        )));
    }

    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let res = vitals_platform::charts_service::create_chart(
        &mut conn,
        name.trim(),
        &series_dicts,
        normalize,
        Some(&state.redis),
    )
    .await
    .map_err(ApiError::from)?;
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(
        StatusCode::CREATED,
        &json!({"id": res.get("id").cloned().unwrap_or(Value::Null)}),
    )
    .into_response())
}

async fn delete_chart(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
    Path(chart_id): Path<String>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let deleted =
        vitals_platform::charts_service::delete_chart(&mut conn, &chart_id, Some(&state.redis))
            .await
            .map_err(|e| ApiError(map_core_error(e)))?;
    if !deleted {
        let _ = conn.rollback().await;
        return Err(crate::api_errors::not_found());
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(no_content())
}
