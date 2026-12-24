//! `/api/v1/signals` routes (ported from `web/api/signals.py`).

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::Router;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use vitals_runtime::AppState;
use vitals_signals::signals_service;

use crate::api_errors::{ensure_module, map_result, not_found, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::{camelize_keys, empty, json};

use super::common::{path_id, query_limit};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/signals", get(read_signals))
        .route("/signals/{signal_id}", delete(delete_signal))
        .route("/signals/{batch_id}/misparse", post(mark_signal_misparse))
}

async fn read_signals(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "signals").await?;
    let limit = query_limit(&q, 200)?;
    let data = map_result(signals_service::collect(&mut conn, limit).await)?;
    Ok(json(StatusCode::OK, &camelize_keys(&data)))
}

async fn delete_signal(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(signal_id): Path<String>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "signals").await?;
    let id = path_id(&signal_id, "signal_id")?;
    conn.begin().await.map_err(ApiError::from)?;
    let deleted = map_result(signals_service::delete_signal(&mut conn, id).await)?;
    if !deleted {
        let _ = conn.rollback().await;
        return Err(not_found());
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(empty(StatusCode::NO_CONTENT))
}

async fn mark_signal_misparse(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(batch_id): Path<String>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "signals").await?;
    conn.begin().await.map_err(ApiError::from)?;
    let count = map_result(signals_service::mark_misparse(&mut conn, &batch_id).await)?;
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(StatusCode::OK, &json!({"ok": true, "count": count})))
}
