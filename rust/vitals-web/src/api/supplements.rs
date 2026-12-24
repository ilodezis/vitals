//! `/api/v1/supplements` routes (ported from `web/api/supplements.py`).

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, patch, post};
use axum::Router;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_care::supplements_service::{self, SupplementInput};
use vitals_runtime::AppState;

use crate::api_errors::{ensure_module, invalid, not_found, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::{camelize_keys, json as json_response, json_ok, parse_json_object};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/supplements",
            get(read_supplements).post(create_supplement),
        )
        .route(
            "/supplements/{supplement_id}",
            patch(update_supplement).delete(delete_supplement),
        )
        .route(
            "/supplements/{supplement_id}/toggle",
            post(toggle_supplement),
        )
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

fn required_string(map: &Map<String, Value>, field: &str) -> ApiResult<String> {
    match map.get(field) {
        None | Some(Value::Null) => Err(field_422(field, "Field required")),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(field_422(field, "Input should be a valid string")),
    }
}

fn optional_string(map: &Map<String, Value>, field: &str) -> ApiResult<Option<String>> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(field_422(field, "Input should be a valid string")),
    }
}

fn bool_or_default(map: &Map<String, Value>, field: &str, default: bool) -> ApiResult<bool> {
    match map.get(field) {
        None => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(field_422(field, "Input should be a valid boolean")),
    }
}

fn required_bool(map: &Map<String, Value>, field: &str) -> ApiResult<bool> {
    match map.get(field) {
        Some(Value::Bool(b)) => Ok(*b),
        None | Some(Value::Null) => Err(field_422(field, "Field required")),
        Some(_) => Err(field_422(field, "Input should be a valid boolean")),
    }
}

async fn read_supplements(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "supplements").await?;
    let data = supplements_service::collect(&mut conn)
        .await
        .map_err(ApiError::from)?;
    Ok(json_ok(&camelize_keys(&data)))
}

async fn create_supplement(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "supplements").await?;
    let map = parse_body(&body)?;

    let raw_name = required_string(&map, "name")?;
    let name = raw_name.trim().to_string();
    if name.is_empty() {
        return Err(invalid("name is required"));
    }
    let input = SupplementInput {
        name,
        key: optional_string(&map, "key")?,
        dose: optional_string(&map, "dose")?,
        timing: optional_string(&map, "timing")?,
        evidence: optional_string(&map, "evidence")?.filter(|e| !e.is_empty()),
        active: bool_or_default(&map, "active", true)?,
        contraindications: optional_string(&map, "contraindications")?,
        note: optional_string(&map, "note")?,
        override_conflict: bool_or_default(&map, "override", false)?,
        source: "manual".to_string(),
    };

    conn.begin().await.map_err(ApiError::from)?;
    let row = match supplements_service::add_supplement(&mut conn, &input).await {
        Ok(row) => row,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_response(StatusCode::CREATED, &json!({ "id": row.id })))
}

async fn update_supplement(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(supplement_id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "supplements").await?;
    let map = parse_body(&body)?;

    let Some(existing) = supplements_service::get_supplement(&mut conn, supplement_id)
        .await
        .map_err(ApiError::from)?
    else {
        return Err(not_found());
    };

    let name = match optional_string(&map, "name")? {
        Some(n) => n.trim().to_string(),
        None => existing.name.clone(),
    };
    if name.is_empty() {
        return Err(invalid("name cannot be empty"));
    }
    let key = match optional_string(&map, "key")? {
        Some(k) if !k.is_empty() => k,
        _ => existing.key.clone(),
    };
    let input = SupplementInput {
        name,
        key: Some(key),
        dose: super::common::double_opt_str(&map, "dose")?.unwrap_or(existing.dose),
        timing: super::common::double_opt_str(&map, "timing")?.unwrap_or(existing.timing),
        evidence: super::common::double_opt_str(&map, "evidence")?.unwrap_or(existing.evidence),
        active: match map.get("active") {
            None | Some(Value::Null) => existing.active,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(field_422("active", "Input should be a valid boolean")),
        },
        contraindications: super::common::double_opt_str(&map, "contraindications")?
            .unwrap_or(existing.contraindications),
        note: super::common::double_opt_str(&map, "note")?.unwrap_or(existing.note),
        override_conflict: bool_or_default(&map, "override", false)?,
        source: "manual".to_string(),
    };

    conn.begin().await.map_err(ApiError::from)?;
    let row = match supplements_service::update_supplement(&mut conn, supplement_id, &input).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = conn.rollback().await;
            return Err(not_found());
        }
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    let item = match supplements_service::item_view(&mut conn, &row).await {
        Ok(item) => item,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_ok(&camelize_keys(&item)))
}

async fn toggle_supplement(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(supplement_id): Path<i64>,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "supplements").await?;
    let map = parse_body(&body)?;
    let active = required_bool(&map, "active")?;
    let override_conflict = bool_or_default(&map, "override", false)?;

    conn.begin().await.map_err(ApiError::from)?;
    let row = match supplements_service::set_active(
        &mut conn,
        supplement_id,
        active,
        override_conflict,
        "manual",
    )
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = conn.rollback().await;
            return Err(not_found());
        }
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    let item = match supplements_service::item_view(&mut conn, &row).await {
        Ok(item) => item,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_ok(&camelize_keys(&item)))
}

async fn delete_supplement(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(supplement_id): Path<i64>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "supplements").await?;

    conn.begin().await.map_err(ApiError::from)?;
    let result = match supplements_service::remove_supplement(&mut conn, supplement_id).await {
        Ok(result) => result,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(err));
        }
    };
    let Some(result) = result else {
        let _ = conn.rollback().await;
        return Err(not_found());
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json_ok(&json!({ "result": result })))
}
