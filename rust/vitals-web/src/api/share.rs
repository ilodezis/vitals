//! `/api/v1/share` routes (ported from `web/api/share.py`).

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::Router;
use jiff::civil::DateTime;
use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::db::DbRowHelpers;
use vitals_core::errors::CoreError;
use vitals_platform::share_service;
use vitals_runtime::AppState;
use vitals_settings::modules_service;

use crate::api_errors::{map_core_error, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::{
    camelize_keys, json as json_response, json_ok, no_content, parse_json_object,
};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/share", get(read_share).post(create_share_report))
        .route("/share/{report_id}/revoke", post(revoke_share_report))
        .route("/share/{report_id}", delete(delete_share_report))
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

fn naive_datetime_iso(dt: DateTime) -> String {
    super::common::iso_naive(dt)
}

async fn read_share(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    let enabled = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let data = share_service::collect(&mut conn, Some(&enabled))
        .await
        .map_err(|e| ApiError(map_core_error(e)))?;
    let mut out = camelize_keys(&data);
    // Preset names are id-like map keys (`labs_meds`), not response field
    // names; only camelize the fields inside each preset value.
    if let (Some(map), Some(Value::Object(presets))) = (out.as_object_mut(), data.get("presets")) {
        let mut projected = serde_json::Map::new();
        for (name, value) in presets {
            projected.insert(name.clone(), camelize_keys(value));
        }
        map.insert("presets".to_string(), Value::Object(projected));
    }
    Ok(json_ok(&out))
}

fn opt_string(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>, ApiError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(unprocessable(key, "Input should be a valid string")),
    }
}

async fn create_share_report(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let obj = parse_json_object(&body).map_err(ApiError::from_response)?;
    let title = match obj.get("title") {
        None | Some(Value::Null) => return Err(unprocessable("title", "Field required")),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err(unprocessable("title", "Input should be a valid string")),
    };
    let preset = opt_string(&obj, "preset")?;
    let domains: Vec<String> = match obj.get("domains") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out = Vec::new();
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err(unprocessable("domains", "Input should be a valid string"));
                };
                out.push(s.to_string());
            }
            out
        }
        Some(_) => return Err(unprocessable("domains", "Input should be a valid list")),
    };
    let period = match obj.get("period") {
        None => "90".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err(unprocessable("period", "Input should be a valid string")),
    };
    let period_start = opt_string(&obj, "period_start")?;
    let period_end = opt_string(&obj, "period_end")?;
    let expires_days = match obj.get("expires_days") {
        None => Some(14),
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(_) => None,
    };
    // A public link must never outlive what was asked because the ask was unreadable.
    let Some(expires_days) = expires_days else {
        return Err(unprocessable(
            "expires_days",
            "Input should be a valid integer",
        ));
    };
    if !(1..=365).contains(&expires_days) {
        return Err(invalid("expires_days must be between 1 and 365"));
    }
    let labs_flagged_only = match obj.get("labs_flagged_only") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(unprocessable(
                "labs_flagged_only",
                "Input should be a valid boolean",
            ))
        }
    };
    let note = opt_string(&obj, "note")?;

    if title.trim().is_empty() {
        return Err(invalid("title is required"));
    }

    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    let enabled = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let chosen = share_service::resolve_domains(&domains, Some(&enabled));
    if chosen.is_empty() {
        return Err(invalid("at least one valid domain must be selected"));
    }
    let (start, end) = share_service::resolve_period(
        &mut conn,
        &period,
        period_start.as_deref(),
        period_end.as_deref(),
    )
    .await
    .map_err(ApiError::from)?;

    let req = share_service::CreateReportRequest {
        title: title.trim().to_string(),
        domains: chosen,
        period_start: start,
        period_end: end,
        expires_days,
        note,
        labs_flagged_only,
        preset: preset.filter(|p| !p.is_empty()),
        enabled: Some(enabled),
    };
    conn.begin().await.map_err(ApiError::from)?;
    let created = match share_service::create_report(&mut conn, &req).await {
        Ok(c) => c,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(e));
        }
    };

    let snapshot = created.row.opt_json("snapshot").unwrap_or(Value::Null);
    let has_blocks = snapshot
        .get("blocks")
        .and_then(Value::as_object)
        .map(|m| !m.is_empty())
        .unwrap_or(false);
    if !has_blocks {
        let _ = conn.rollback().await;
        return Err(invalid(vitals_core::i18n::t("share.error.empty", &[])));
    }
    conn.commit().await.map_err(ApiError::from)?;

    let id = created
        .row
        .int("id")
        .ok_or_else(|| ApiError::from(CoreError::Db("shared report row missing id".into())))?;
    let token = created
        .row
        .str("token")
        .ok_or_else(|| ApiError::from(CoreError::Db("shared report row missing token".into())))?;
    let expires_at = created
        .row
        .opt_datetime("expires_at")
        .map(naive_datetime_iso)
        .ok_or_else(|| {
            ApiError::from(CoreError::Db("shared report row missing expires_at".into()))
        })?;
    Ok(json_response(
        StatusCode::CREATED,
        &json!({
            "id": id,
            "token": token,
            "password": created.password,
            "url": format!("/r/{token}"),
            "expiresAt": expires_at,
        }),
    )
    .into_response())
}

async fn revoke_share_report(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
    Path(report_id): Path<i64>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let revoked = match share_service::revoke(&mut conn, report_id).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(e));
        }
    };
    if !revoked {
        let _ = conn.rollback().await;
        return Err(crate::api_errors::not_found());
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_ok(&json!({"ok": true, "id": report_id})))
}

async fn delete_share_report(
    State(state): State<Arc<AppState>>,
    Authed { username: _ }: Authed,
    Path(report_id): Path<i64>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let deleted = match share_service::delete_report(&mut conn, report_id).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(e));
        }
    };
    if !deleted {
        let _ = conn.rollback().await;
        return Err(crate::api_errors::not_found());
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(no_content())
}
