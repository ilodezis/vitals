//! `/api/v1/timeline` routes (ported from `web/api/timeline.py`).

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, patch, post};
use axum::Router;
use jiff::civil::Date;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use vitals_core::timeutils::format_date;
use vitals_runtime::AppState;
use vitals_signals::timeline_service;

use crate::api_errors::{ensure_module, invalid, map_result, not_found, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::{camelize_keys, empty, json, parse_json_object, query_i64, query_str};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/timeline", get(read_timeline))
        .route("/timeline/annotations", post(create_annotation))
        .route(
            "/timeline/annotations/{annotation_id}",
            patch(update_annotation).delete(delete_annotation),
        )
}

fn unprocessable(loc: &str, msg: impl Into<String>) -> ApiError {
    ApiError::from_response(json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": [{"type": "missing", "loc": ["body", loc], "msg": msg.into()}]}),
    ))
}

fn path_id(raw: &str, name: &str) -> ApiResult<i64> {
    raw.trim().parse::<i64>().map_err(|_| {
        ApiError::from_response(json(
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!({"detail": [{"type": "int_parsing", "loc": ["path", name], "msg": "Input should be a valid integer"}]}),
        ))
    })
}

fn parse_body_date(raw: &str) -> ApiResult<Date> {
    Date::strptime("%Y-%m-%d", raw)
        .map_err(|_| invalid(format!("Invalid isoformat string: '{raw}'")))
}

fn required_str(obj: &Map<String, Value>, key: &str) -> ApiResult<String> {
    match obj.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Null) | None => Err(unprocessable(key, "Field required")),
        Some(_) => Err(unprocessable(key, "Input should be a valid string")),
    }
}

fn default_str(obj: &Map<String, Value>, key: &str, default: &str) -> ApiResult<String> {
    match obj.get(key) {
        None => Ok(default.to_string()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Null) => Err(unprocessable(key, "Input should be a valid string")),
        Some(_) => Err(unprocessable(key, "Input should be a valid string")),
    }
}

fn optional_str(obj: &Map<String, Value>, key: &str) -> ApiResult<Option<String>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(unprocessable(key, "Input should be a valid string")),
    }
}

async fn read_timeline(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "timeline").await?;
    let domain = query_str(&q, "domain");
    let limit = match q.get("limit") {
        None => 200_i64,
        Some(_) => query_i64(&q, "limit").ok_or_else(|| {
            ApiError::from_response(json(
                StatusCode::UNPROCESSABLE_ENTITY,
                &json!({"detail": [{"type": "int_parsing", "loc": ["query", "limit"], "msg": "Input should be a valid integer"}]}),
            ))
        })?,
    };
    let data = map_result(timeline_service::collect(&mut conn, domain.as_deref(), limit).await)?;
    Ok(json(StatusCode::OK, &camelize_keys(&data)))
}

async fn create_annotation(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "timeline").await?;

    let obj = parse_json_object(&body).map_err(ApiError::from_response)?;
    let title = required_str(&obj, "title")?;
    let date_raw = required_str(&obj, "date")?;
    let end_raw = optional_str(&obj, "end_date")?;
    let kind = default_str(&obj, "kind", "note")?;
    let domain = default_str(&obj, "domain", "timeline")?;
    let note = optional_str(&obj, "note")?;

    if title.trim().is_empty() {
        return Err(invalid("title is required"));
    }
    let on_date = parse_body_date(&date_raw)?;
    let end_date = match end_raw.as_deref() {
        Some(raw) if !raw.is_empty() => Some(parse_body_date(raw)?),
        _ => None,
    };
    if let Some(end) = end_date {
        if end < on_date {
            return Err(invalid("end_date cannot be before date"));
        }
    }

    conn.begin().await.map_err(ApiError::from)?;
    let row = map_result(
        timeline_service::create_annotation(
            &mut conn,
            title.trim(),
            on_date,
            end_date,
            &kind,
            &domain,
            note.as_deref(),
        )
        .await,
    )?;
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(StatusCode::CREATED, &json!({"id": row.id})))
}

async fn update_annotation(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(annotation_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "timeline").await?;
    let id = path_id(&annotation_id, "annotation_id")?;
    let obj = parse_json_object(&body).map_err(ApiError::from_response)?;
    let title_in = optional_str(&obj, "title")?;
    let date_in = optional_str(&obj, "date")?;
    let end_in = super::common::double_opt_str(&obj, "end_date")?;
    let kind_in = optional_str(&obj, "kind")?;
    let domain_in = optional_str(&obj, "domain")?;
    let note_in = super::common::double_opt_str(&obj, "note")?;

    let Some(existing) = map_result(timeline_service::get_annotation(&mut conn, id).await)? else {
        return Err(not_found());
    };

    let title = match title_in {
        Some(raw) => raw.trim().to_string(),
        None => existing.title.clone(),
    };
    if title.is_empty() {
        return Err(invalid("title cannot be empty"));
    }
    let on_date = match date_in {
        Some(raw) => parse_body_date(&raw)?,
        None => existing.date,
    };
    let end_date = match end_in {
        None => existing.end_date,
        Some(None) => None,
        Some(Some(raw)) if raw.is_empty() => None,
        Some(Some(raw)) => Some(parse_body_date(&raw)?),
    };
    if let Some(end) = end_date {
        if end < on_date {
            return Err(invalid("end_date cannot be before date"));
        }
    }
    let kind = kind_in.unwrap_or_else(|| existing.kind.clone());
    let domain = domain_in.unwrap_or_else(|| existing.domain.clone());
    let note = match note_in {
        None => existing.note.clone(),
        Some(val) => val,
    };

    conn.begin().await.map_err(ApiError::from)?;
    let row = match map_result(
        timeline_service::update_annotation(
            &mut conn,
            id,
            &title,
            on_date,
            end_date,
            &kind,
            &domain,
            note.as_deref(),
        )
        .await,
    )? {
        Some(row) => row,
        None => {
            let _ = conn.rollback().await;
            return Err(not_found());
        }
    };
    conn.commit().await.map_err(ApiError::from)?;
    let item = json!({
        "id": row.id,
        "date": format_date(row.date),
        "endDate": row.end_date.map(format_date),
        "domain": row.domain,
        "dom": row.domain,
        "kind": row.kind,
        "title": row.title,
        "detail": row.note,
        "tone": timeline_service::tone_for_kind(&row.kind),
        "source": "manual",
        "manual": true,
        "ref": format!("annotation:{}", row.id),
    });
    Ok(json(StatusCode::OK, &item))
}

async fn delete_annotation(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(annotation_id): Path<String>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "timeline").await?;
    let id = path_id(&annotation_id, "annotation_id")?;
    conn.begin().await.map_err(ApiError::from)?;
    let deleted = map_result(timeline_service::delete_annotation(&mut conn, id).await)?;
    if !deleted {
        let _ = conn.rollback().await;
        return Err(not_found());
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(empty(StatusCode::NO_CONTENT))
}
