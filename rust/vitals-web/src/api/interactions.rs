//! `/api/v1/interactions` routes (ported from `web/api/interactions.py`).

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use vitals_platform::conflict_service;
use vitals_runtime::AppState;

use crate::api_errors::{ensure_module, not_found, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::{camelize_keys, json as json_response, json_ok, parse_json_object};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/interactions", get(read_interactions))
        .route("/interactions/{rule_id}/toggle", post(toggle_conflict_rule))
}

fn parse_body(bytes: &[u8]) -> ApiResult<Map<String, Value>> {
    parse_json_object(bytes).map_err(ApiError::from_response)
}

fn field_422(field: &str, msg: &str) -> ApiError {
    let body = json!({
        "detail": [{
            "type": "value_error",
            "loc": ["body", field],
            "msg": msg,
        }]
    });
    ApiError::from_response(json_response(StatusCode::UNPROCESSABLE_ENTITY, &body))
}

async fn read_interactions(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "interactions").await?;

    let body = conflict_service::collect(
        &mut conn,
        q.get("domain").map(String::as_str),
        q.get("severity").map(String::as_str),
    )
    .await
    .map_err(ApiError::from)?;
    Ok(json_ok(&camelize_keys(&body)))
}

async fn toggle_conflict_rule(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(rule_id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "interactions").await?;
    let map = parse_body(&body)?;
    let active = match map.get("active") {
        Some(Value::Bool(b)) => *b,
        None | Some(Value::Null) => return Err(field_422("active", "Field required")),
        Some(_) => {
            return Err(field_422("active", "Input should be a valid boolean"));
        }
    };

    conn.begin().await.map_err(ApiError::from)?;
    match conflict_service::toggle_rule(&mut conn, rule_id, active).await {
        Ok(Some(_row)) => {
            conn.commit().await.map_err(ApiError::from)?;
            Ok(json_ok(&json!({
                "ok": true,
                "id": rule_id,
                "active": active,
            })))
        }
        Ok(None) => {
            let _ = conn.rollback().await;
            Err(not_found())
        }
        Err(err) => {
            let _ = conn.rollback().await;
            Err(ApiError::from(err))
        }
    }
}
