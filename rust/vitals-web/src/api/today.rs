//! `/api/v1/today` route (ported from `web/api/today.py`).

use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde_json::{Map, Value};
use std::sync::Arc;
use vitals_runtime::AppState;
use vitals_settings::modules_service;

use crate::api_errors::{map_core_error, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::json_ok;

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/today", get(read_today))
}

async fn read_today(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    let enabled = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let data = vitals_platform::today_service::collect(
        &mut conn,
        Some(&enabled),
        true,
        Some(&state.redis),
    )
    .await
    .map_err(|e| ApiError(map_core_error(e)))?;
    // TodayView response model projects the service dict onto exactly these fields.
    let fields = [
        "date",
        "narrative",
        "narrative_source",
        "sync",
        "figures",
        "changes",
        "feed",
        "attention",
        "goal",
        "phase",
        "steps",
        "todo",
        "latest_weight",
    ];
    let mut out = Map::new();
    if let Value::Object(mut map) = data {
        // Project figures through TodayFigure as well: Pydantic drops the
        // service-only `tone` / `baseline_sd` fields and coerces the numeric
        // fields of the schema to floats.
        if let Some(Value::Array(figures)) = map.remove("figures") {
            let projected: Vec<Value> = figures.iter().map(project_figure).collect();
            map.insert("figures".to_string(), Value::Array(projected));
        }
        if let Some(Value::Object(goal)) = map.remove("goal") {
            map.insert("goal".to_string(), Value::Object(goal));
        }
        for field in fields {
            out.insert(
                field.to_string(),
                map.get(field).cloned().unwrap_or(Value::Null),
            );
        }
    }
    Ok(json_ok(&Value::Object(out)))
}

fn opt_float(value: Option<&Value>) -> Value {
    value
        .and_then(Value::as_f64)
        .map(|v| serde_json::json!(v))
        .unwrap_or(Value::Null)
}

fn project_figure(figure: &Value) -> Value {
    let Some(obj) = figure.as_object() else {
        return Value::Null;
    };
    let corridor = obj.get("corridor").and_then(|c| {
        let c = c.as_object()?;
        Some(serde_json::json!({
            "lo": opt_float(c.get("lo")),
            "hi": opt_float(c.get("hi")),
        }))
    });
    serde_json::json!({
        "key": obj.get("key").cloned().unwrap_or(Value::Null),
        "value": opt_float(obj.get("value")),
        "trend": opt_float(obj.get("trend")),
        "baseline": opt_float(obj.get("baseline")),
        "corridor": corridor.unwrap_or(Value::Null),
        "sleep_seconds": obj.get("sleep_seconds").cloned().unwrap_or(Value::Null),
        "gained": obj.get("gained").cloned().unwrap_or(Value::Null),
        "series": obj.get("series").cloned().unwrap_or_else(|| serde_json::json!([])),
    })
}
