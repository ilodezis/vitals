//! `/api/v1/session` and `/api/v1/more` routes (ported from `web/api/session.py`).

use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::conflict_registrations::{format_day_end, owner_day_end};
use vitals_core::timeutils::{day_of, now_local};
use vitals_runtime::AppState;
use vitals_settings::{language_service, modules_service};

use crate::api_errors::{ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::json_ok;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/session", get(read_session))
        .route("/more", get(read_more))
}

async fn read_session_ext(state: Arc<AppState>, username: String) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    let enabled = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let lang = language_service::get_language(&mut conn, Some(&state.redis)).await;
    let rail: Vec<Value> =
        vitals_platform::nav_status_service::rail_stats_raw(&mut conn, Some(&enabled))
            .await
            .iter()
            .map(|s| s.to_json())
            .collect();
    let day_end = owner_day_end(&mut conn).await.map_err(ApiError::from)?;
    let now = now_local();
    let owner_day = day_of(now, day_end);

    let enabled_json: Value = Value::Object(
        enabled
            .iter()
            .map(|(k, v)| (k.clone(), Value::Bool(*v)))
            .collect(),
    );
    let body = json!({
        "username": username,
        "lang": lang,
        "today": now.date().strftime("%Y-%m-%d").to_string(),
        "owner_today": owner_day.strftime("%Y-%m-%d").to_string(),
        "day_end": format_day_end(day_end),
        "enabled_modules": enabled_json,
        "nav": modules_service::nav_payload(&enabled),
        "rail": rail,
    });
    Ok(json_ok(&body))
}

async fn read_more_ext(state: Arc<AppState>) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    let enabled = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let stats = vitals_platform::nav_status_service::more_stats_raw(&mut conn, Some(&enabled))
        .await
        .map_err(ApiError::from)?;
    Ok(json_ok(&json!({ "stats": stats })))
}

async fn read_session(State(state): State<Arc<AppState>>, Authed { username }: Authed) -> Response {
    match read_session_ext(state, username).await {
        Ok(r) => r,
        Err(ApiError(r)) => r,
    }
}

async fn read_more(State(state): State<Arc<AppState>>, Authed { username: _ }: Authed) -> Response {
    match read_more_ext(state).await {
        Ok(r) => r,
        Err(ApiError(r)) => r,
    }
}
