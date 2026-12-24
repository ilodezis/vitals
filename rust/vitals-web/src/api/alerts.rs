//! `/api/v1/alerts` routes (ported from `web/api/alerts.py`).

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use vitals_core::alerts_service;
use vitals_core::db::DbRowHelpers;
use vitals_core::timeutils::format_datetime;
use vitals_runtime::AppState;

use crate::api_errors::{map_result, not_found, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::json;

use super::common::path_id;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/alerts", get(read_alerts))
        .route("/alerts/{alert_id}/resolve", post(resolve_alert))
        .route("/alerts/{alert_id}/override", post(override_alert))
        .route("/alerts/resolve-all", post(resolve_all_alerts))
}

fn query_domain(q: &HashMap<String, String>) -> Option<String> {
    q.get("domain").cloned()
}

async fn read_alerts(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let domain = query_domain(&q);
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    let rows = map_result(alerts_service::list_active(&mut conn, domain.as_deref()).await)?;
    let mut items: Vec<Value> = Vec::with_capacity(rows.len());
    for row in rows {
        let created_at = row.datetime("created_at").map(format_datetime);
        let resolved_at = row.datetime("resolved_at").map(format_datetime);
        items.push(json!({
            "id": row.int("id"),
            "domain": row.str("domain"),
            "severity": row.str("severity"),
            "alertKey": row.str("alert_key"),
            "entityRef": row.opt_str("entity_ref"),
            "message": row.str("message"),
            "createdAt": created_at,
            "resolvedAt": resolved_at,
            "overridden": row.datetime("override_at").is_some(),
        }));
    }
    let count = items.len();
    Ok(json(
        StatusCode::OK,
        &json!({"alerts": items, "count": count}),
    ))
}

async fn resolve_alert(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(alert_id): Path<String>,
) -> ApiResult<Response> {
    let id = path_id(&alert_id, "alert_id")?;
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let resolved = match alerts_service::resolve_alert(&mut conn, id).await {
        Ok(row) => row,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    if resolved.is_none() {
        let _ = conn.rollback().await;
        return Err(not_found());
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(StatusCode::OK, &json!({"ok": true, "id": id})))
}

async fn override_alert(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(alert_id): Path<String>,
) -> ApiResult<Response> {
    let id = path_id(&alert_id, "alert_id")?;
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let overridden = match alerts_service::override_alert(&mut conn, id).await {
        Ok(row) => row,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    if overridden.is_none() {
        let _ = conn.rollback().await;
        return Err(not_found());
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(StatusCode::OK, &json!({"ok": true, "id": id})))
}

async fn resolve_all_alerts(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let domain = query_domain(&q);
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    map_result(alerts_service::resolve_all(&mut conn, domain.as_deref()).await)?;
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(StatusCode::OK, &json!({"ok": true})))
}
