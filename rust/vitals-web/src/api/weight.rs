//! `/api/v1/weight` routes (ported from `web/api/weight.py`).

use super::photo_upload::{self, StagedPhoto};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{delete, get, patch, post};
use axum::Router;
use jiff::civil::Date;
use serde_json::{json, Map, Value};
use std::future::Future;
use std::path::Path as FsPath;
use std::pin::Pin;
use std::sync::Arc;
use uuid::Uuid;
use vitals_core::db::{Conn, DbRowHelpers};
use vitals_core::enums::{Domain, Source};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::i18n;
use vitals_core::raw_payload_service;
use vitals_core::timeutils::today_local;
use vitals_integrations::llm::{ExtractOptions, LlmClient};
use vitals_media::photo_derivatives;
use vitals_runtime::AppState;
use vitals_settings::{language_service, modules_service};
use vitals_weight::{body_scan_service, weight_service};

use crate::api_errors::{ensure_module, http_error, invalid, not_found, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::{json, no_content, parse_json_object};
use crate::static_files::{
    classify_multipart_error, content_length_exceeds, drain_field, read_field_capped, static_dir,
    BodyReadError,
};

pub const DEFAULT_MAX_BYTES: usize = 25 * 1024 * 1024;
const MAX_PHOTOS_PER_UPLOAD: usize = 5;
const MAX_UPLOAD_REQUEST_BYTES: usize = MAX_PHOTOS_PER_UPLOAD * DEFAULT_MAX_BYTES + 1024 * 1024;
const BODY_SCAN_REQUEST_BYTES: usize = DEFAULT_MAX_BYTES + 1024 * 1024;
pub const IMAGE_EXTS: &[&str] = &[".png", ".jpg", ".jpeg", ".webp", ".heic", ".heif"];
pub const DOC_EXTS: &[&str] = &[".png", ".jpg", ".jpeg", ".webp", ".heic", ".heif", ".pdf"];

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/weight", get(read_weight_dashboard))
        .route(
            "/weight/measures",
            get(read_weight_measures).post(create_body_measurement),
        )
        .route(
            "/weight/measures/{measurement_id}",
            patch(update_body_measurement).delete(delete_body_measurement),
        )
        .route("/weight/noise-markers", post(create_noise_marker))
        .route(
            "/weight/noise-markers/{marker_id}",
            delete(delete_noise_marker),
        )
        .route("/weight/photos", post(upload_progress_photos))
        .route("/weight/photos/{photo_id}", delete(delete_progress_photo))
        .route("/weight/body-scans/upload", post(upload_body_scan))
        .route("/weight/body-scans/reject", post(reject_body_scan))
        .route("/weight/body-scans/confirm", post(confirm_body_scan))
        .route("/weight/body-scans/{scan_id}", delete(delete_body_scan))
        .route("/weight/logs", post(create_weight_log))
        .route(
            "/weight/logs/{log_id}",
            patch(update_weight_log).delete(delete_weight_log),
        )
}

// ── Helpers ───────────────────────────────────────────────────────────────────

async fn rollback<T>(conn: &mut Conn, err: ApiError) -> ApiResult<T> {
    let _ = conn.rollback().await;
    Err(err)
}

fn acquire_err(err: CoreError) -> ApiError {
    ApiError::from(err)
}

fn field_error_at(loc: Vec<String>, msg: &str, kind: &str) -> ApiError {
    let loc_values: Vec<Value> = loc.into_iter().map(Value::String).collect();
    http_error(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!([{"type": kind, "loc": loc_values, "msg": msg}]),
    )
}

fn field_error(field: &str, msg: &str, kind: &str) -> ApiError {
    field_error_at(vec!["body".to_string(), field.to_string()], msg, kind)
}

fn parse_json(bytes: &Bytes) -> ApiResult<Map<String, Value>> {
    parse_json_object(bytes).map_err(ApiError::from_response)
}

fn parse_path_id(raw: &str, name: &str) -> ApiResult<i64> {
    raw.parse::<i64>().map_err(|_| {
        field_error_at(
            vec!["path".to_string(), name.to_string()],
            "Input should be a valid integer",
            "int_parsing",
        )
    })
}

fn opt_string(map: &Map<String, Value>, key: &str) -> ApiResult<Option<String>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(field_error(
            key,
            "Input should be a valid string",
            "string_type",
        )),
    }
}

fn require_string(map: &Map<String, Value>, key: &str) -> ApiResult<String> {
    match map.get(key) {
        None | Some(Value::Null) => Err(field_error(key, "Field required", "missing")),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(field_error(
            key,
            "Input should be a valid string",
            "string_type",
        )),
    }
}

fn value_as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn opt_f64(map: &Map<String, Value>, key: &str) -> ApiResult<Option<f64>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => value_as_f64(v)
            .filter(|x| x.is_finite())
            .map(Some)
            .ok_or_else(|| field_error(key, "Input should be a valid number", "float_parsing")),
    }
}

fn require_f64(map: &Map<String, Value>, key: &str) -> ApiResult<f64> {
    match map.get(key) {
        None | Some(Value::Null) => Err(field_error(key, "Field required", "missing")),
        Some(v) => value_as_f64(v)
            .filter(|x| x.is_finite())
            .ok_or_else(|| field_error(key, "Input should be a valid number", "float_parsing")),
    }
}

fn opt_i64(map: &Map<String, Value>, key: &str) -> ApiResult<Option<i64>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| field_error(key, "Input should be a valid integer", "int_parsing")),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| field_error(key, "Input should be a valid integer", "int_parsing")),
        Some(_) => Err(field_error(
            key,
            "Input should be a valid integer",
            "int_parsing",
        )),
    }
}

fn require_i64(map: &Map<String, Value>, key: &str) -> ApiResult<i64> {
    match map.get(key) {
        None | Some(Value::Null) => Err(field_error(key, "Field required", "missing")),
        _ => opt_i64(map, key)?.ok_or_else(|| field_error(key, "Field required", "missing")),
    }
}

fn parse_iso_date(s: &str) -> Option<Date> {
    if s.len() != 10 || !s.is_ascii() {
        return None;
    }
    Date::strptime("%Y-%m-%d", s).ok()
}

fn opt_date(map: &Map<String, Value>, key: &str) -> ApiResult<Option<Date>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => parse_iso_date(s).map(Some).ok_or_else(|| {
            field_error(
                key,
                "Input should be a valid date",
                "date_from_datetime_parsing",
            )
        }),
        Some(_) => Err(field_error(
            key,
            "Input should be a valid date",
            "date_type",
        )),
    }
}

fn require_date(map: &Map<String, Value>, key: &str) -> ApiResult<Date> {
    match map.get(key) {
        None | Some(Value::Null) => Err(field_error(key, "Field required", "missing")),
        _ => opt_date(map, key)?.ok_or_else(|| field_error(key, "Field required", "missing")),
    }
}

fn parse_bool_value(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().and_then(|i| match i {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn opt_bool(map: &Map<String, Value>, key: &str, default: bool) -> ApiResult<bool> {
    match map.get(key) {
        None => Ok(default),
        Some(v) => parse_bool_value(v)
            .ok_or_else(|| field_error(key, "Input should be a valid boolean", "bool_parsing")),
    }
}

fn file_ext(filename: &str) -> String {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    match base.rfind('.') {
        Some(idx) if idx > 0 => base[idx..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

fn validate_ext(filename: Option<&str>, allowed: &[&str]) -> ApiResult<String> {
    let ext = file_ext(filename.unwrap_or(""));
    if allowed.contains(&ext.as_str()) {
        Ok(ext)
    } else {
        let shown = if ext.is_empty() {
            "unknown".to_string()
        } else {
            ext
        };
        Err(http_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!(format!("Unsupported file type: {shown}")),
        ))
    }
}

fn too_large(max_bytes: usize) -> ApiError {
    http_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        json!(format!(
            "File too large (max {} MB)",
            max_bytes / (1024 * 1024)
        )),
    )
}

fn request_too_large() -> ApiError {
    http_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        json!("Request payload is too large"),
    )
}

fn field_read_error(err: BodyReadError) -> ApiError {
    match err {
        BodyReadError::TooLarge => too_large(DEFAULT_MAX_BYTES),
        BodyReadError::Read(_) => http_error(
            StatusCode::BAD_REQUEST,
            json!("There was an error parsing the body"),
        ),
    }
}

async fn write_upload(path: &FsPath, data: &[u8]) -> CoreResult<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| CoreError::Internal(format!("mkdir {}: {e}", parent.display())))?;
    }
    tokio::fs::write(path, data)
        .await
        .map_err(|e| CoreError::Internal(format!("write {}: {e}", path.display())))
}

struct UploadPart {
    filename: Option<String>,
    content_type: Option<String>,
    data: Bytes,
}

async fn parse_multipart(
    request: Request,
    state: &Arc<AppState>,
    max_request_bytes: usize,
) -> ApiResult<Multipart> {
    if content_length_exceeds(request.headers(), max_request_bytes) {
        return Err(request_too_large());
    }
    let mut request = request;
    DefaultBodyLimit::max(max_request_bytes).apply(&mut request);
    Multipart::from_request(request, state).await.map_err(|_| {
        http_error(
            StatusCode::BAD_REQUEST,
            json!("There was an error parsing the body"),
        )
    })
}

fn photo_derivative_urls(file_key: &str) -> (String, String, String) {
    let urls = photo_derivatives::photo_urls(file_key);
    (
        urls.get("url").cloned().unwrap_or_default(),
        urls.get("thumb_url").cloned().unwrap_or_default(),
        urls.get("screen_url").cloned().unwrap_or_default(),
    )
}

fn scan_metric_item(row: &Value) -> Value {
    let get = |key: &str| row.get(key).cloned().unwrap_or(Value::Null);
    json!({
        "id": Value::Null,
        "metric_key": get("metric_key"),
        "label": get("label"),
        "value": get("value"),
        "unit": get("unit"),
        "ref_low": get("ref_low"),
        "ref_high": get("ref_high"),
        "segment": get("segment"),
        "category": get("category"),
    })
}

fn parse_scan_metrics(value: Option<&Value>) -> ApiResult<Vec<Value>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Err(field_error(
            "metrics",
            "Input should be a valid list",
            "list_type",
        ));
    }
    let Some(items) = value.as_array() else {
        return Err(field_error(
            "metrics",
            "Input should be a valid list",
            "list_type",
        ));
    };
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(field_error_at(
                vec!["body".to_string(), "metrics".to_string(), idx.to_string()],
                "Input should be a valid dictionary or object",
                "model_attributes_type",
            ));
        };
        let metric = |field: &str| {
            vec![
                "body".to_string(),
                "metrics".to_string(),
                idx.to_string(),
                field.to_string(),
            ]
        };
        let label = match obj.get("label") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => {
                return Err(field_error_at(metric("label"), "Field required", "missing"))
            }
            Some(_) => {
                return Err(field_error_at(
                    metric("label"),
                    "Input should be a valid string",
                    "string_type",
                ))
            }
        };
        let value = match obj.get("value") {
            Some(v) => value_as_f64(v).filter(|x| x.is_finite()).ok_or_else(|| {
                field_error_at(
                    metric("value"),
                    "Input should be a valid number",
                    "float_parsing",
                )
            })?,
            None => return Err(field_error_at(metric("value"), "Field required", "missing")),
        };
        let opt_str = |field: &str| -> ApiResult<Option<String>> {
            match obj.get(field) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.clone())),
                Some(_) => Err(field_error_at(
                    metric(field),
                    "Input should be a valid string",
                    "string_type",
                )),
            }
        };
        let opt_num = |field: &str| -> ApiResult<Option<f64>> {
            match obj.get(field) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => value_as_f64(v)
                    .filter(|x| x.is_finite())
                    .map(Some)
                    .ok_or_else(|| {
                        field_error_at(
                            metric(field),
                            "Input should be a valid number",
                            "float_parsing",
                        )
                    }),
            }
        };
        let metric_key = opt_str("metric_key")?;
        let unit = opt_str("unit")?;
        let segment = opt_str("segment")?;
        let category = opt_str("category")?;
        let ref_low = opt_num("ref_low")?;
        let ref_high = opt_num("ref_high")?;
        out.push(json!({
            "label": label,
            "value": value,
            "metric_key": metric_key,
            "unit": unit,
            "ref_low": ref_low,
            "ref_high": ref_high,
            "segment": segment,
            "category": category,
        }));
    }
    Ok(out)
}

// ── Vision adapter ────────────────────────────────────────────────────────────

struct ServiceVisionExtractor<'a> {
    client: &'a LlmClient,
}

impl body_scan_service::VisionExtractor for ServiceVisionExtractor<'_> {
    fn extract_json<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        prompt: &'life1 str,
        system: &'life2 str,
        image_urls: &'life3 [String],
    ) -> Pin<Box<dyn Future<Output = CoreResult<Value>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let options = ExtractOptions::new()
                .system(system.to_string())
                .image_urls(image_urls.to_vec());
            self.client
                .extract_json(prompt, options)
                .await
                .map_err(|e| CoreError::Internal(e.to_string()))
        })
    }
}

// ── GET /api/v1/weight ────────────────────────────────────────────────────────

async fn read_weight_dashboard(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    let lang = language_service::get_language(&mut conn, Some(&state.redis)).await;
    let em = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let include_bia = em.get("body_comp").copied().unwrap_or(false);
    let include_timeline = em.get("timeline").copied().unwrap_or(false);
    let include_glp1 = em.get("glp1").copied().unwrap_or(false);
    conn.begin().await.map_err(ApiError::from)?;
    let data = match weight_service::collect(
        &mut conn,
        include_bia,
        include_timeline,
        include_glp1,
        &lang,
    )
    .await
    {
        Ok(data) => data,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(StatusCode::OK, &data))
}

// ── GET /api/v1/weight/measures ───────────────────────────────────────────────

async fn read_weight_measures(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    let lang = language_service::get_language(&mut conn, Some(&state.redis)).await;
    let em = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let include_bia = em.get("body_comp").copied().unwrap_or(false);
    let include_timeline = em.get("timeline").copied().unwrap_or(false);
    let data =
        match weight_service::collect_measures(&mut conn, include_bia, include_timeline, &lang)
            .await
        {
            Ok(data) => data,
            Err(e) => return Err(ApiError::from(e)),
        };
    Ok(json(StatusCode::OK, &data))
}

// ── Measurements mutations ────────────────────────────────────────────────────

async fn create_body_measurement(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let map = parse_json(&body)?;
    let date = require_date(&map, "date")?;
    let neck = opt_f64(&map, "neck_cm")?;
    let waist = opt_f64(&map, "waist_cm")?;
    let hips = opt_f64(&map, "hips_cm")?;
    let note = opt_string(&map, "note")?;
    let override_flag = opt_bool(&map, "override", false)?;

    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    conn.begin().await.map_err(ApiError::from)?;
    let row = match weight_service::upsert_body_measurement(
        &mut conn,
        date,
        neck,
        waist,
        hips,
        note.as_deref(),
        override_flag,
        true,
    )
    .await
    {
        Ok(row) => row,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(
        StatusCode::CREATED,
        &json!({
            "id": row.id,
            "body_fat_pct": row.body_fat_pct,
            "lbm_kg": row.lbm_kg,
        }),
    ))
}

async fn update_body_measurement(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
    Path(measurement_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let measurement_id = parse_path_id(&measurement_id, "measurement_id")?;
    let map = parse_json(&body)?;
    let date = require_date(&map, "date")?;
    let neck = opt_f64(&map, "neck_cm")?;
    let waist = opt_f64(&map, "waist_cm")?;
    let hips = opt_f64(&map, "hips_cm")?;
    let note = opt_string(&map, "note")?;
    let override_flag = opt_bool(&map, "override", false)?;

    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    conn.begin().await.map_err(ApiError::from)?;
    let row = match weight_service::update_body_measurement(
        &mut conn,
        measurement_id,
        date,
        neck,
        waist,
        hips,
        note.as_deref(),
        override_flag,
        false,
    )
    .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return rollback(&mut conn, not_found()).await,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(
        StatusCode::OK,
        &json!({
            "id": row.id,
            "body_fat_pct": row.body_fat_pct,
            "lbm_kg": row.lbm_kg,
        }),
    ))
}

async fn delete_body_measurement(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
    Path(measurement_id): Path<String>,
) -> ApiResult<Response> {
    let measurement_id = parse_path_id(&measurement_id, "measurement_id")?;
    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    conn.begin().await.map_err(ApiError::from)?;
    let deleted = match weight_service::delete_body_measurement(&mut conn, measurement_id).await {
        Ok(v) => v,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    if !deleted {
        return rollback(&mut conn, not_found()).await;
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(no_content())
}

// ── Noise markers ─────────────────────────────────────────────────────────────

async fn create_noise_marker(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let map = parse_json(&body)?;
    let start_date = require_date(&map, "start_date")?;
    let end_date = opt_date(&map, "end_date")?;
    let reason = require_string(&map, "reason")?;
    let direction = opt_string(&map, "direction")?;
    let direction: Option<String> = direction.and_then(|d| {
        let trimmed = d.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    });

    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    conn.begin().await.map_err(ApiError::from)?;
    let row = match weight_service::add_noise_marker(
        &mut conn,
        start_date,
        end_date,
        &reason,
        direction.as_deref(),
    )
    .await
    {
        Ok(row) => row,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(StatusCode::CREATED, &json!({"id": row.id})))
}

async fn delete_noise_marker(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
    Path(marker_id): Path<String>,
) -> ApiResult<Response> {
    let marker_id = parse_path_id(&marker_id, "marker_id")?;
    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    conn.begin().await.map_err(ApiError::from)?;
    let deleted = match weight_service::delete_noise_marker(&mut conn, marker_id).await {
        Ok(v) => v,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    if !deleted {
        return rollback(&mut conn, not_found()).await;
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(no_content())
}

// ── Photos ────────────────────────────────────────────────────────────────────

async fn upload_progress_photos(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
    request: Request,
) -> ApiResult<Response> {
    let mut multipart = parse_multipart(request, &state, MAX_UPLOAD_REQUEST_BYTES).await?;
    let dir = static_dir(&state);
    let uploads_dir = dir.join("uploads");

    let mut date_field: Option<String> = None;
    let mut note_field: Option<String> = None;
    let mut staged: Vec<StagedPhoto> = Vec::new();
    let mut rejection = None;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|err| field_read_error(classify_multipart_error(err)))?
    {
        if rejection.is_some() {
            drain_field(&mut field).await.map_err(field_read_error)?;
            continue;
        }
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "date" => {
                let data = read_field_capped(&mut field, 1024)
                    .await
                    .map_err(field_read_error)?;
                date_field = Some(String::from_utf8_lossy(&data).into_owned());
            }
            "note" => {
                let data = read_field_capped(&mut field, 1024 * 1024)
                    .await
                    .map_err(field_read_error)?;
                note_field = Some(String::from_utf8_lossy(&data).into_owned());
            }
            "file" | "files" => {
                let filename = field.file_name().map(str::to_string);
                if filename.as_deref().map(|n| !n.is_empty()).unwrap_or(false) {
                    if staged.len() >= MAX_PHOTOS_PER_UPLOAD {
                        return Err(http_error(
                            StatusCode::BAD_REQUEST,
                            json!("Too many files (max 5)"),
                        ));
                    }
                    let ext = match validate_ext(filename.as_deref(), IMAGE_EXTS) {
                        Ok(ext) => ext,
                        Err(err) => {
                            // The sender may still be writing the body. Finish
                            // reading the bounded request before sending 415.
                            rejection = Some(err);
                            drain_field(&mut field).await.map_err(field_read_error)?;
                            continue;
                        }
                    };
                    staged.push(
                        photo_upload::stage(
                            &mut field,
                            &uploads_dir,
                            &ext,
                            DEFAULT_MAX_BYTES,
                            field_read_error,
                        )
                        .await?,
                    );
                } else {
                    let _ = drain_field(&mut field).await;
                }
            }
            _ => {
                let _ = drain_field(&mut field).await;
            }
        }
    }

    if let Some(err) = rejection {
        return Err(err);
    }
    let Some(date_str) = date_field else {
        return Err(field_error("date", "Field required", "missing"));
    };
    let on_date = parse_iso_date(&date_str)
        .ok_or_else(|| invalid(format!("Invalid isoformat string: '{date_str}'")))?;
    if staged.is_empty() {
        return Err(http_error(
            StatusCode::BAD_REQUEST,
            json!("No files uploaded"),
        ));
    }
    let note = note_field.and_then(|raw| {
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    });

    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    conn.begin().await.map_err(ApiError::from)?;

    let mut saved: Vec<Value> = Vec::with_capacity(staged.len());
    for item in &staged {
        let photo = match weight_service::add_progress_photo(
            &mut conn,
            on_date,
            &item.file_key,
            note.as_deref(),
        )
        .await
        {
            Ok(photo) => photo,
            Err(e) => {
                let _ = conn.rollback().await;
                return Err(ApiError::from(e));
            }
        };
        let (url, thumb_url, screen_url) = photo_derivative_urls(&item.file_key);
        saved.push(json!({
            "id": photo.id,
            "date": on_date.strftime("%Y-%m-%d").to_string(),
            "file_key": item.file_key,
            "url": url,
            "thumb_url": thumb_url,
            "screen_url": screen_url,
            "note": photo.note,
        }));
    }
    photo_upload::commit(conn, staged, dir).await?;
    Ok(json(StatusCode::CREATED, &Value::Array(saved)))
}

async fn delete_progress_photo(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
    Path(photo_id): Path<String>,
) -> ApiResult<Response> {
    let photo_id = parse_path_id(&photo_id, "photo_id")?;
    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    conn.begin().await.map_err(ApiError::from)?;
    let file_key = match weight_service::delete_progress_photo(&mut conn, photo_id).await {
        Ok(Some(key)) if !key.is_empty() => key,
        Ok(_) => return rollback(&mut conn, not_found()).await,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    conn.commit().await.map_err(ApiError::from)?;

    let dir = static_dir(&state);
    let key = file_key.clone();
    let root = dir.clone();
    let removed = tokio::task::spawn_blocking(move || {
        vitals_media::remove_upload_and_derivatives(&key, &root)
    })
    .await
    .unwrap_or_else(|err| Err(vitals_media::UploadPathError::Io(err.to_string())));
    if let Err(err) = removed {
        tracing::warn!("refusing to remove progress photo {file_key}: {err}");
        return Err(ApiError::from(CoreError::Internal(format!(
            "invalid upload path: {err}"
        ))));
    }
    Ok(no_content())
}

// ── Body scans (BIA) ──────────────────────────────────────────────────────────

async fn upload_body_scan(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
    request: Request,
) -> ApiResult<Response> {
    let lang = {
        let mut conn = state.db.acquire().await.map_err(acquire_err)?;
        ensure_module(&state, &mut conn, "body_comp").await?;
        language_service::get_language(&mut conn, Some(&state.redis)).await
    };

    let mut multipart = parse_multipart(request, &state, BODY_SCAN_REQUEST_BYTES).await?;
    let mut date_field: Option<String> = None;
    let mut file: Option<UploadPart> = None;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|err| field_read_error(classify_multipart_error(err)))?
    {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "date" => {
                let data = read_field_capped(&mut field, 1024)
                    .await
                    .map_err(field_read_error)?;
                date_field = Some(String::from_utf8_lossy(&data).into_owned());
            }
            "file" => {
                let filename = field.file_name().map(str::to_string);
                let content_type = field.content_type().map(str::to_string);
                let data = read_field_capped(&mut field, DEFAULT_MAX_BYTES)
                    .await
                    .map_err(field_read_error)?;
                file = Some(UploadPart {
                    filename,
                    content_type,
                    data,
                });
            }
            _ => {
                let _ = drain_field(&mut field).await;
            }
        }
    }
    let file = file.ok_or_else(|| field_error("file", "Field required", "missing"))?;
    let ext = validate_ext(file.filename.as_deref(), DOC_EXTS)?;

    let client = LlmClient::from_config(&state.config());
    if !client.is_configured() {
        return Ok(json(
            StatusCode::OK,
            &json!({
                "ok": false,
                "reason": "not_configured",
                "message": i18n::t_lang(&lang, "app.weight.scan_no_llm", &[]),
                "scan": null,
            }),
        ));
    }
    let extractor = ServiceVisionExtractor { client: &client };
    let content_type = file
        .content_type
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("image/jpeg");
    let extracted = match body_scan_service::extract_from_file(
        &file.data,
        &extractor,
        content_type,
        file.filename.as_deref(),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("Body-scan extraction failed for {:?}: {e}", file.filename);
            return Ok(json(
                StatusCode::OK,
                &json!({
                    "ok": false,
                    "reason": "error",
                    "message": i18n::t_lang(&lang, "body.upload.error", &[]),
                    "scan": null,
                }),
            ));
        }
    };

    let dir = static_dir(&state);
    let file_ext_final = if ext.is_empty() {
        ".bin".to_string()
    } else {
        ext
    };
    let file_key = format!("body/{}{}", Uuid::new_v4().simple(), file_ext_final);
    let path = dir.join("uploads").join(&file_key);
    write_upload(&path, &file.data)
        .await
        .map_err(ApiError::from)?;
    let mut staged_scan = StagedPhoto::new(file_key.clone(), path);

    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    conn.begin().await.map_err(ApiError::from)?;
    let raw_row = match raw_payload_service::upsert_raw_payload(
        &mut conn,
        Domain::BodyComp.as_str(),
        Source::BodyScan.as_str(),
        &file_key,
        extracted.clone(),
    )
    .await
    {
        Ok(row) => row,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    let raw_payload_id = raw_row
        .int("id")
        .ok_or_else(|| ApiError::from(CoreError::Db("raw payload row missing id".into())))?;
    conn.commit().await.map_err(ApiError::from)?;
    staged_scan.disarm();

    if extracted.get("_unparsed").is_some() {
        return Ok(json(
            StatusCode::OK,
            &json!({
                "ok": false,
                "reason": "unreadable",
                "message": i18n::t_lang(&lang, "body.upload.unreadable", &[]),
                "scan": null,
            }),
        ));
    }

    let rows = body_scan_service::normalize_extracted(&extracted);
    let raw_date = match date_field.as_deref() {
        Some(d) if !d.is_empty() => Some(Value::String(d.to_string())),
        _ => extracted.get("date").cloned(),
    };
    let scan_date = raw_date
        .and_then(|v| match v {
            Value::String(s) => parse_iso_date(&s.chars().take(10).collect::<String>()),
            _ => None,
        })
        .unwrap_or_else(today_local);
    let device = extracted
        .get("device")
        .and_then(Value::as_str)
        .map(|s| s.to_string());
    let metrics: Vec<Value> = rows.iter().map(scan_metric_item).collect();

    Ok(json(
        StatusCode::OK,
        &json!({
            "ok": true,
            "reason": null,
            "message": null,
            "scan": {
                "date": scan_date.strftime("%Y-%m-%d").to_string(),
                "device": device,
                "file_key": file_key,
                "raw_payload_id": raw_payload_id,
                "metrics": metrics,
            },
        }),
    ))
}

async fn reject_body_scan(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    ensure_module(&state, &mut conn, "body_comp").await?;
    let map = parse_json(&body)?;
    let raw_payload_id = require_i64(&map, "raw_payload_id")?;

    conn.begin().await.map_err(ApiError::from)?;
    let ok = match raw_payload_service::reject_upload(
        &mut conn,
        raw_payload_id,
        Domain::BodyComp.as_str(),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(StatusCode::OK, &json!({"ok": ok})))
}

async fn confirm_body_scan(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    ensure_module(&state, &mut conn, "body_comp").await?;
    let map = parse_json(&body)?;
    let date = require_date(&map, "date")?;
    let device = opt_string(&map, "device")?;
    let file_key = opt_string(&map, "file_key")?;
    let raw_payload_id = opt_i64(&map, "raw_payload_id")?;
    let note = opt_string(&map, "note")?;
    let override_flag = opt_bool(&map, "override", false)?;
    let metrics = parse_scan_metrics(map.get("metrics"))?;

    if let Some(key) = file_key.as_deref().filter(|key| !key.is_empty()) {
        let uploads_root = static_dir(&state).join("uploads");
        if let Err(err) = vitals_media::resolve_upload_path(&uploads_root, key) {
            return Err(invalid(format!("Invalid file_key: {err}")));
        }
    }

    conn.begin().await.map_err(ApiError::from)?;
    let scan = match body_scan_service::save_scan(
        &mut conn,
        date,
        device.as_deref(),
        file_key.as_deref(),
        raw_payload_id,
        &metrics,
        note.as_deref(),
        Source::BodyScan.as_str(),
        override_flag,
    )
    .await
    {
        Ok(scan) => scan,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    if let Err(e) = body_scan_service::refresh_alerts(&mut conn).await {
        return rollback(&mut conn, ApiError::from(e)).await;
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(
        StatusCode::OK,
        &json!({"ok": true, "scan_id": scan.id}),
    ))
}

async fn delete_body_scan(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
    Path(scan_id): Path<String>,
) -> ApiResult<Response> {
    let scan_id = parse_path_id(&scan_id, "scan_id")?;
    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    ensure_module(&state, &mut conn, "body_comp").await?;
    conn.begin().await.map_err(ApiError::from)?;
    let scan = match body_scan_service::get_scan(&mut conn, scan_id).await {
        Ok(scan) => scan,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    let Some(scan) = scan else {
        return rollback(&mut conn, not_found()).await;
    };
    let file_key = scan.file_key;
    if let Err(e) = body_scan_service::delete_scan(&mut conn, scan_id).await {
        return rollback(&mut conn, ApiError::from(e)).await;
    }
    conn.commit().await.map_err(ApiError::from)?;

    if let Some(file_key) = file_key.filter(|k| !k.is_empty()) {
        let uploads_root = static_dir(&state).join("uploads");
        let key = file_key.clone();
        let removed = tokio::task::spawn_blocking(move || {
            vitals_media::remove_upload_and_derivatives(&key, &uploads_root)
        })
        .await
        .unwrap_or_else(|err| Err(vitals_media::UploadPathError::Io(err.to_string())));
        if let Err(err) = removed {
            tracing::warn!("refusing to remove body scan upload {file_key}: {err}");
            return Err(ApiError::from(CoreError::Internal(format!(
                "invalid upload path: {err}"
            ))));
        }
    }
    Ok(no_content())
}

// ── Weight logs ───────────────────────────────────────────────────────────────

async fn create_weight_log(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let map = parse_json(&body)?;
    let date = require_date(&map, "date")?;
    let weight_kg = require_f64(&map, "weight_kg")?;
    let note = opt_string(&map, "note")?;
    let override_flag = opt_bool(&map, "override", false)?;

    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    conn.begin().await.map_err(ApiError::from)?;
    let before = match weight_service::get_active_weight(&mut conn, date).await {
        Ok(v) => v,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    let row = match weight_service::log_weight(
        &mut conn,
        date,
        weight_kg,
        Source::Manual.as_str(),
        None,
        note.as_deref(),
        override_flag,
    )
    .await
    {
        Ok(row) => row,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    if let Err(e) = vitals_platform::milestones_service::reconcile_achieved(&mut conn).await {
        tracing::warn!("milestone reconciliation failed after logging weight: {e}");
    }
    conn.commit().await.map_err(ApiError::from)?;
    let created = before.map(|b| b.id != row.id).unwrap_or(true);
    Ok(json(
        StatusCode::CREATED,
        &json!({"id": row.id, "created": created}),
    ))
}

async fn update_weight_log(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
    Path(log_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let log_id = parse_path_id(&log_id, "log_id")?;
    let map = parse_json(&body)?;
    let date = opt_date(&map, "date")?;
    let weight_kg = opt_f64(&map, "weight_kg")?;
    let note_present = map.contains_key("note");
    let note_value: Option<String> = if note_present {
        match map.get("note") {
            Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                return Err(field_error(
                    "note",
                    "Input should be a valid string",
                    "string_type",
                ))
            }
            None => None,
        }
    } else {
        None
    };
    let override_flag = opt_bool(&map, "override", false)?;

    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    conn.begin().await.map_err(ApiError::from)?;
    let row = match weight_service::get_weight_log(&mut conn, log_id).await {
        Ok(Some(row)) => row,
        Ok(None) => return rollback(&mut conn, not_found()).await,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    let on_date = date.unwrap_or(row.date);
    let effective_weight = weight_kg.unwrap_or(row.weight_kg);
    let effective_note = if note_present {
        note_value
    } else {
        row.note.clone()
    };
    let updated = match weight_service::update_weight_log(
        &mut conn,
        log_id,
        on_date,
        effective_weight,
        effective_note.as_deref(),
        override_flag,
    )
    .await
    {
        Ok(Some(updated)) => updated,
        Ok(None) => return rollback(&mut conn, not_found()).await,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    if let Err(e) = vitals_platform::milestones_service::reconcile_achieved(&mut conn).await {
        tracing::warn!("milestone reconciliation failed after updating weight: {e}");
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(StatusCode::OK, &json!({"id": updated.id})))
}

async fn delete_weight_log(
    State(state): State<Arc<AppState>>,
    _authed: Authed,
    Path(log_id): Path<String>,
) -> ApiResult<Response> {
    let log_id = parse_path_id(&log_id, "log_id")?;
    let mut conn = state.db.acquire().await.map_err(acquire_err)?;
    conn.begin().await.map_err(ApiError::from)?;
    let deleted = match weight_service::delete_weight_log(&mut conn, log_id).await {
        Ok(v) => v,
        Err(e) => return rollback(&mut conn, ApiError::from(e)).await,
    };
    if !deleted {
        return rollback(&mut conn, not_found()).await;
    }
    conn.commit().await.map_err(ApiError::from)?;
    Ok(no_content())
}
