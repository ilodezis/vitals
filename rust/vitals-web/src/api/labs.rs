//! `/api/v1/labs` routes (ported from `web/api/labs.py`).
//!
//! All responses use the CamelModel aliases from `web/api/schemas/labs.py`
//! (camelCase keys, every schema field present with its default/null), while
//! request bodies accept both camelCase and snake_case.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::Router;
use jiff::civil::Date;
use serde_json::{json, Map, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use vitals_core::db::{Conn, DbRowHelpers};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::i18n;
use vitals_core::timeutils::format_date;
use vitals_integrations::llm::{ExtractOptions, LlmClient, LlmConfig, LlmError};
use vitals_labs::labs_service::{self, LabLlmClient, MarkerPatch, NewLabResult, UploadParseResult};
use vitals_labs::models::LabMarker;
use vitals_runtime::AppState;

use super::photo_upload::StagedFile;
use crate::api_errors::{ensure_module, invalid, not_found, ApiError, ApiResult};
use crate::auth::{check_user_rate, Authed};
use crate::http_util::{json, no_content, parse_json_object};
use crate::static_files::{
    classify_multipart_error, content_length_exceeds, drain_field, read_field_capped, BodyReadError,
};

const MAX_UPLOAD_BYTES: usize = 25 * 1024 * 1024;
const MAX_UPLOAD_REQUEST_BYTES: usize = MAX_UPLOAD_BYTES + 1024 * 1024;
const DOC_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "heic", "heif", "pdf"];

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/labs", get(read_labs))
        .route(
            "/labs/markers/{marker}",
            get(read_lab_marker).patch(update_lab_marker),
        )
        .route("/labs/markers/{marker_name}/defer", post(defer_lab_marker))
        .route(
            "/labs/upload",
            post(upload_lab_document).layer(DefaultBodyLimit::max(MAX_UPLOAD_REQUEST_BYTES)),
        )
        .route("/labs/reject", post(reject_lab_upload))
        .route("/labs/confirm", post(confirm_lab_document))
        .route("/labs/results", post(create_lab_result))
        .route("/labs/results/{result_id}", delete(delete_lab_result))
}

// ── request validation helpers (FastAPI-compatible 422/400 shapes) ──────────

fn validation_error(loc: Vec<String>, err_type: &str, msg: &str) -> ApiError {
    ApiError::from_response(json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": [{"type": err_type, "loc": loc, "msg": msg}]}),
    ))
}

fn missing_field(field: &str) -> ApiError {
    validation_error(
        vec!["body".to_string(), field.to_string()],
        "missing",
        "Field required",
    )
}

fn body_type_error(field: &str, err_type: &str, msg: &str) -> ApiError {
    validation_error(vec!["body".to_string(), field.to_string()], err_type, msg)
}

fn path_int_error(name: &str) -> ApiError {
    validation_error(
        vec!["path".to_string(), name.to_string()],
        "int_parsing",
        "Input should be a valid integer, unable to parse string as an integer",
    )
}

fn detail_error(status: StatusCode, detail: Value) -> ApiError {
    ApiError::from_response(json(status, &json!({"detail": detail})))
}

fn parse_body(bytes: &Bytes) -> Result<Map<String, Value>, ApiError> {
    parse_json_object(bytes).map_err(ApiError::from_response)
}

fn parse_iso_date(text: &str) -> Option<Date> {
    if text.len() != 10 {
        return None;
    }
    let bytes = text.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return None;
    }
    Date::strptime("%Y-%m-%d", text).ok()
}

fn required_string(map: &Map<String, Value>, key: &str) -> Result<String, ApiError> {
    match map.get(key) {
        None => Err(missing_field(key)),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Null) => Err(body_type_error(
            key,
            "string_type",
            "Input should be a valid string",
        )),
        Some(_) => Err(body_type_error(
            key,
            "string_type",
            "Input should be a valid string",
        )),
    }
}

fn required_date(map: &Map<String, Value>, key: &str) -> Result<Date, ApiError> {
    let raw = required_string(map, key)?;
    parse_iso_date(&raw).ok_or_else(|| {
        body_type_error(
            key,
            "date_from_datetime_parsing",
            "Input should be a valid date",
        )
    })
}

fn parse_f64_value(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<f64>().ok()
            }
        }
        _ => None,
    }
}

fn parse_i64_value(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| {
            n.as_f64().and_then(|f| {
                if f.fract() == 0.0 {
                    Some(f as i64)
                } else {
                    None
                }
            })
        }),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn required_f64(map: &Map<String, Value>, key: &str) -> Result<f64, ApiError> {
    match map.get(key) {
        None => Err(missing_field(key)),
        Some(v) => parse_f64_value(v)
            .ok_or_else(|| body_type_error(key, "float_parsing", "Input should be a valid number")),
    }
}

fn required_i64(map: &Map<String, Value>, key: &str) -> Result<i64, ApiError> {
    match map.get(key) {
        None => Err(missing_field(key)),
        Some(v) => parse_i64_value(v).ok_or_else(|| {
            body_type_error(
                key,
                "int_parsing",
                "Input should be a valid integer, unable to parse string as an integer",
            )
        }),
    }
}

fn optional_string(map: &Map<String, Value>, key: &str) -> Result<Option<String>, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(body_type_error(
            key,
            "string_type",
            "Input should be a valid string",
        )),
    }
}

fn optional_f64(map: &Map<String, Value>, key: &str) -> Result<Option<f64>, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => parse_f64_value(v)
            .map(Some)
            .ok_or_else(|| body_type_error(key, "float_parsing", "Input should be a valid number")),
    }
}

fn optional_i64(map: &Map<String, Value>, key: &str) -> Result<Option<i64>, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => parse_i64_value(v).map(Some).ok_or_else(|| {
            body_type_error(
                key,
                "int_parsing",
                "Input should be a valid integer, unable to parse string as an integer",
            )
        }),
    }
}

fn bool_default(map: &Map<String, Value>, key: &str, default: bool) -> Result<bool, ApiError> {
    match map.get(key) {
        None => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::Number(n)) if n.as_i64() == Some(0) => Ok(false),
        Some(Value::Number(n)) if n.as_i64() == Some(1) => Ok(true),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(true),
            "false" | "0" | "no" | "off" => Ok(false),
            _ => Err(body_type_error(
                key,
                "bool_parsing",
                "Input should be a valid boolean",
            )),
        },
        Some(_) => Err(body_type_error(
            key,
            "bool_parsing",
            "Input should be a valid boolean",
        )),
    }
}

fn parse_confirm_markers(map: &Map<String, Value>) -> Result<Vec<Value>, ApiError> {
    let Some(value) = map.get("markers") else {
        return Ok(Vec::new());
    };
    let Value::Array(items) = value else {
        return Err(body_type_error(
            "markers",
            "list_type",
            "Input should be a valid list",
        ));
    };
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(body_type_error(
                "markers",
                "model_attributes_type",
                "Input should be a valid dictionary or object",
            ));
        };
        for key in ["marker", "unit"] {
            match obj.get(key) {
                None | Some(Value::Null) | Some(Value::String(_)) => {}
                Some(_) => {
                    return Err(body_type_error(
                        &format!("markers.{key}"),
                        "string_type",
                        "Input should be a valid string",
                    ));
                }
            }
        }
        for key in ["value", "ref_low", "ref_high"] {
            match obj.get(key) {
                None | Some(Value::Null) => {}
                Some(v) if parse_f64_value(v).is_some() => {}
                Some(_) => {
                    return Err(body_type_error(
                        &format!("markers.{key}"),
                        "float_parsing",
                        "Input should be a valid number",
                    ));
                }
            }
        }
    }
    Ok(items.clone())
}

// ── multipart upload helpers ─────────────────────────────────────────────────

struct UploadedFile {
    filename: Option<String>,
    content_type: Option<String>,
    ext: String,
    bytes: Vec<u8>,
}

fn extension_of(filename: Option<&str>) -> String {
    let Some(name) = filename else {
        return String::new();
    };
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    match base.rfind('.') {
        Some(0) | None => String::new(),
        Some(idx) => base[idx..].to_ascii_lowercase(),
    }
}

fn validate_extension(filename: Option<&str>, allowed: &[&str]) -> Result<String, ApiError> {
    let ext = extension_of(filename);
    let ok = ext
        .strip_prefix('.')
        .map(|e| allowed.contains(&e))
        .unwrap_or(false);
    if ok {
        Ok(ext)
    } else {
        let shown = if ext.is_empty() {
            "unknown"
        } else {
            ext.as_str()
        };
        Err(detail_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!(format!("Unsupported file type: {shown}")),
        ))
    }
}

fn too_large(max_bytes: usize) -> ApiError {
    detail_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        json!(format!(
            "File too large (max {} MB)",
            max_bytes / (1024 * 1024)
        )),
    )
}

#[allow(dead_code)]
fn multipart_error(e: axum::extract::multipart::MultipartError) -> ApiError {
    detail_error(
        StatusCode::BAD_REQUEST,
        json!(format!("Invalid multipart body: {e}")),
    )
}

fn body_read_error(err: BodyReadError) -> ApiError {
    match err {
        BodyReadError::TooLarge => too_large(MAX_UPLOAD_BYTES),
        BodyReadError::Read(msg) => detail_error(
            StatusCode::BAD_REQUEST,
            json!(format!("Invalid multipart body: {msg}")),
        ),
    }
}

async fn read_lab_upload(mut multipart: Multipart) -> Result<UploadedFile, ApiError> {
    loop {
        let next = multipart
            .next_field()
            .await
            .map_err(|e| body_read_error(classify_multipart_error(e)))?;
        let Some(mut field) = next else {
            break;
        };
        if field.name() != Some("file") {
            drain_field(&mut field).await.map_err(body_read_error)?;
            continue;
        }
        let filename = field.file_name().map(str::to_string);
        let content_type = field.content_type().map(str::to_string);
        let ext = validate_extension(filename.as_deref(), DOC_EXTS)?;
        let bytes = read_field_capped(&mut field, MAX_UPLOAD_BYTES)
            .await
            .map_err(body_read_error)?
            .to_vec();
        return Ok(UploadedFile {
            filename,
            content_type,
            ext,
            bytes,
        });
    }
    Err(validation_error(
        vec!["body".to_string(), "file".to_string()],
        "missing",
        "Field required",
    ))
}

/// Adapter exposing the shared OpenRouter client through the labs extraction
/// trait (`vitals_labs::labs_service::LabLlmClient`).
struct IntegrationLlm {
    client: LlmClient,
    /// The trait speaks `CoreError`; the provider's own answer is kept here so the
    /// upload screen can name it instead of blaming the file.
    failure: Mutex<Option<LlmError>>,
}

impl IntegrationLlm {
    fn new(config: LlmConfig) -> Self {
        Self {
            client: LlmClient::new(config),
            failure: Mutex::new(None),
        }
    }

    /// Localised text for a failure on the provider's side, `None` for any other.
    fn provider_message(&self, lang: &str) -> Option<String> {
        let failure = self.failure.lock().ok()?.take()?;
        match failure {
            LlmError::Api { status, .. } => Some(i18n::t_lang(
                lang,
                "labs.upload_provider_error",
                &[("status", status.to_string())],
            )),
            LlmError::Timeout | LlmError::Request(_) => {
                Some(i18n::t_lang(lang, "labs.upload_provider_unreachable", &[]))
            }
            _ => None,
        }
    }
}

impl LabLlmClient for IntegrationLlm {
    fn extract_json<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        prompt: &'life1 str,
        system: &'life2 str,
        image_urls: Vec<String>,
    ) -> Pin<Box<dyn Future<Output = CoreResult<Value>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let options = ExtractOptions::new()
                .system(system.to_string())
                .image_urls(image_urls);
            self.client
                .extract_json(prompt, options)
                .await
                .map_err(|e| {
                    let message = e.to_string();
                    if let Ok(mut failure) = self.failure.lock() {
                        *failure = Some(e);
                    }
                    CoreError::Internal(message)
                })
        })
    }
}

fn llm_config(state: &AppState) -> LlmConfig {
    let mut core = state.config();
    // `state.config()` falls back to the stored config when the environment is
    // incomplete (notably in tests); still honor runtime-overlay/env values for
    // the LLM settings.
    if let Some(key) = vitals_core::runtime_settings::env("VITALS_OPENROUTER_API_KEY") {
        if !key.is_empty() {
            core.openrouter_api_key = key;
        }
    }
    if let Some(url) = vitals_core::runtime_settings::env("VITALS_OPENROUTER_BASE_URL") {
        if !url.is_empty() {
            core.openrouter_base_url = url;
        }
    }
    if let Some(model) = vitals_core::runtime_settings::env("VITALS_LLM_MODEL_PARSER") {
        if !model.is_empty() {
            core.llm_model_parser = model;
        }
    }
    LlmConfig::from_core(&core)
}

fn upload_preview_json(parsed: UploadParseResult) -> Value {
    let UploadParseResult {
        ok,
        reason,
        message,
        lab,
    } = parsed;
    let lab = lab.map(|p| {
        let markers: Vec<Value> = p
            .markers
            .iter()
            .map(|m| {
                json!({
                    "marker": m.marker,
                    "value": m.value,
                    "unit": m.unit,
                    "refLow": m.ref_low,
                    "refHigh": m.ref_high,
                })
            })
            .collect();
        json!({
            "date": p.date,
            "labName": p.lab_name,
            "fileKey": p.file_key,
            "rawPayloadId": p.raw_payload_id,
            "markers": markers,
        })
    });
    json!({
        "ok": ok,
        "reason": reason,
        "message": message,
        "lab": lab,
    })
}

// ── response serialization helpers ───────────────────────────────────────────

fn marker_detail_json(marker: &LabMarker, history: Value) -> Value {
    json!({
        "id": marker.id.to_string(),
        "name": marker.name,
        "unit": marker.unit,
        "refLow": marker.ref_low,
        "refHigh": marker.ref_high,
        "category": marker.category,
        "tier": marker.tier,
        "deferUntil": marker.defer_until.map(format_date),
        "history": history,
    })
}

async fn rollback(conn: &mut Conn) {
    let _ = conn.rollback().await;
}

// ── handlers ─────────────────────────────────────────────────────────────────

async fn read_labs(State(state): State<Arc<AppState>>, _auth: Authed) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;
    let hrt_enabled =
        vitals_settings::modules_service::get_enabled_modules(&mut conn, Some(&state.redis))
            .await
            .get("hrt")
            .copied()
            .unwrap_or(false);
    conn.begin().await.map_err(ApiError::from)?;
    let data = match labs_service::collect_with_catalog_opts(&mut conn, hrt_enabled).await {
        Ok(data) => data,
        Err(e) => {
            rollback(&mut conn).await;
            return Err(ApiError::from(e));
        }
    };
    if let Err(e) = conn.commit().await {
        rollback(&mut conn).await;
        return Err(ApiError::from(e));
    }
    Ok(json(StatusCode::OK, &data))
}

async fn read_lab_marker(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(marker_arg): Path<String>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;

    let mut marker_row: Option<LabMarker> = None;
    if !marker_arg.is_empty() && marker_arg.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(id) = marker_arg.parse::<i64>() {
            marker_row = labs_service::get_marker_by_id(&mut conn, id)
                .await
                .map_err(ApiError::from)?;
            if marker_row.is_none() {
                if let Some(row) = conn
                    .query_one(
                        "SELECT marker FROM lab_results WHERE id = ?",
                        vitals_core::params![id],
                    )
                    .await
                    .map_err(ApiError::from)?
                {
                    if let Some(name) = row.opt_str("marker") {
                        marker_row = labs_service::get_marker(&mut conn, &name)
                            .await
                            .map_err(ApiError::from)?;
                    }
                }
            }
        }
    }
    if marker_row.is_none() {
        marker_row = labs_service::get_marker(&mut conn, &marker_arg)
            .await
            .map_err(ApiError::from)?;
    }
    let Some(marker) = marker_row else {
        return Err(not_found());
    };
    let history = labs_service::marker_history(&mut conn, &marker.name)
        .await
        .map_err(ApiError::from)?;
    let history_json = serde_json::to_value(&history).unwrap_or_else(|_| json!([]));
    Ok(json(
        StatusCode::OK,
        &marker_detail_json(&marker, history_json),
    ))
}

async fn upload_lab_document(
    State(state): State<Arc<AppState>>,
    auth: Authed,
    headers: HeaderMap,
    multipart: Multipart,
) -> ApiResult<Response> {
    let lang = i18n::current_lang();
    if content_length_exceeds(&headers, MAX_UPLOAD_REQUEST_BYTES) {
        return Err(too_large(MAX_UPLOAD_BYTES));
    }
    {
        let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
        ensure_module(&state, &mut conn, "labs").await?;
    }
    check_user_rate(&state, &auth.username, "labs_upload", 20, 60)
        .await
        .map_err(ApiError::from_response)?;
    let file = read_lab_upload(multipart).await?;

    let cfg = llm_config(&state);
    if !cfg.is_configured() {
        return Ok(json(
            StatusCode::OK,
            &json!({
                "ok": false,
                "reason": "not_configured",
                "message": i18n::t_lang(&lang, "labs.upload_not_configured", &[]),
                "lab": null,
            }),
        ));
    }

    let llm = IntegrationLlm::new(cfg);
    let content_type = file
        .content_type
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("image/jpeg");
    let extracted = match labs_service::extract_from_file(
        &file.bytes,
        &llm,
        content_type,
        file.filename.as_deref(),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "lab extraction failed");
            let (reason, message) = match llm.provider_message(&lang) {
                Some(message) => ("provider_error", message),
                None => ("error", i18n::t_lang(&lang, "labs.upload_error", &[])),
            };
            return Ok(json(
                StatusCode::OK,
                &json!({
                    "ok": false,
                    "reason": reason,
                    "message": message,
                    "lab": null,
                }),
            ));
        }
    };

    let file_key = format!("labs/{}{}", uuid::Uuid::new_v4().simple(), file.ext);
    let path = crate::static_files::static_dir(&state)
        .join("uploads")
        .join(&file_key);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| ApiError::from(CoreError::Internal(format!("create upload dir: {e}"))))?;
    }
    tokio::fs::write(&path, &file.bytes)
        .await
        .map_err(|e| ApiError::from(CoreError::Internal(format!("write upload: {e}"))))?;
    let mut staged = StagedFile::new(file_key.clone(), path);

    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let mut parsed = match labs_service::parse_upload(&mut conn, extracted, &file_key).await {
        Ok(parsed) => parsed,
        Err(e) => {
            rollback(&mut conn).await;
            return Err(ApiError::from(e));
        }
    };
    if let Err(e) = conn.commit().await {
        rollback(&mut conn).await;
        return Err(ApiError::from(e));
    }
    staged.disarm();
    if !parsed.ok && parsed.reason.as_deref() == Some("unreadable") {
        parsed.message = Some(i18n::t_lang(&lang, "labs.upload_unreadable", &[]));
    }
    Ok(json(StatusCode::OK, &upload_preview_json(parsed)))
}

async fn reject_lab_upload(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;
    let map = parse_body(&body)?;
    let raw_payload_id = required_i64(&map, "raw_payload_id")?;
    conn.begin().await.map_err(ApiError::from)?;
    let ok = match labs_service::reject_upload(&mut conn, raw_payload_id).await {
        Ok(ok) => ok,
        Err(e) => {
            rollback(&mut conn).await;
            return Err(ApiError::from(e));
        }
    };
    if let Err(e) = conn.commit().await {
        rollback(&mut conn).await;
        return Err(ApiError::from(e));
    }
    Ok(json(StatusCode::OK, &json!({"ok": ok})))
}

async fn confirm_lab_document(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;
    let map = parse_body(&body)?;
    let date_text = required_string(&map, "date")?;
    let lab_name = optional_string(&map, "lab_name")?;
    let _file_key = optional_string(&map, "file_key")?;
    let raw_payload_id = optional_i64(&map, "raw_payload_id")?;
    let markers = parse_confirm_markers(&map)?;
    let override_conflict = bool_default(&map, "override", false)?;
    let Some(on_date) = parse_iso_date(&date_text) else {
        return Err(invalid("Invalid date format"));
    };

    conn.begin().await.map_err(ApiError::from)?;
    let created = match labs_service::confirm_extracted(
        &mut conn,
        on_date,
        &markers,
        lab_name.as_deref(),
        raw_payload_id,
        override_conflict,
    )
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            rollback(&mut conn).await;
            return Err(ApiError::from(e));
        }
    };
    if let Err(e) = labs_service::refresh_alerts(&mut conn, None, None, None).await {
        rollback(&mut conn).await;
        return Err(ApiError::from(e));
    }
    if let Err(e) = conn.commit().await {
        rollback(&mut conn).await;
        return Err(ApiError::from(e));
    }
    Ok(json(
        StatusCode::OK,
        &json!({"ok": true, "created": created.len()}),
    ))
}

async fn create_lab_result(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;
    let map = parse_body(&body)?;
    let date = required_date(&map, "date")?;
    let marker = required_string(&map, "marker")?;
    let value = required_f64(&map, "value")?;
    let unit = optional_string(&map, "unit")?;
    let ref_low = optional_f64(&map, "ref_low")?;
    let ref_high = optional_f64(&map, "ref_high")?;
    let lab_name = optional_string(&map, "lab_name")?;
    let note = optional_string(&map, "note")?;
    let override_conflict = bool_default(&map, "override", false)?;

    conn.begin().await.map_err(ApiError::from)?;
    let input = NewLabResult {
        date,
        marker: marker.trim().to_string(),
        value,
        unit,
        ref_low,
        ref_high,
        lab_name,
        note,
        source: "manual".to_string(),
        raw_payload_id: None,
        override_conflict,
    };
    let row = match labs_service::add_result(&mut conn, input).await {
        Ok(row) => row,
        Err(e) => {
            rollback(&mut conn).await;
            return Err(ApiError::from(e));
        }
    };
    if let Err(e) = labs_service::refresh_alerts(&mut conn, None, None, None).await {
        rollback(&mut conn).await;
        return Err(ApiError::from(e));
    }
    if let Err(e) = conn.commit().await {
        rollback(&mut conn).await;
        return Err(ApiError::from(e));
    }
    Ok(json(StatusCode::CREATED, &json!({"id": row.id})))
}

async fn delete_lab_result(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(result_id): Path<String>,
) -> ApiResult<Response> {
    let id = result_id
        .parse::<i64>()
        .map_err(|_| path_int_error("result_id"))?;
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;
    conn.begin().await.map_err(ApiError::from)?;
    let deleted = match labs_service::delete_result(&mut conn, id).await {
        Ok(v) => v,
        Err(e) => {
            rollback(&mut conn).await;
            return Err(ApiError::from(e));
        }
    };
    if !deleted {
        rollback(&mut conn).await;
        return Err(not_found());
    }
    if let Err(e) = labs_service::refresh_alerts(&mut conn, None, None, None).await {
        rollback(&mut conn).await;
        return Err(ApiError::from(e));
    }
    if let Err(e) = conn.commit().await {
        rollback(&mut conn).await;
        return Err(ApiError::from(e));
    }
    Ok(no_content())
}

async fn defer_lab_marker(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(marker_name): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;
    let map = parse_body(&body)?;
    let until = required_date(&map, "until")?;
    let note = optional_string(&map, "note")?;
    conn.begin().await.map_err(ApiError::from)?;
    let row =
        match labs_service::defer_retest(&mut conn, &marker_name, until, note.as_deref()).await {
            Ok(Some(row)) => row,
            Ok(None) => {
                rollback(&mut conn).await;
                return Err(not_found());
            }
            Err(e) => {
                rollback(&mut conn).await;
                return Err(ApiError::from(e));
            }
        };
    if let Err(e) = labs_service::refresh_alerts(&mut conn, None, None, None).await {
        rollback(&mut conn).await;
        return Err(ApiError::from(e));
    }
    if let Err(e) = conn.commit().await {
        rollback(&mut conn).await;
        return Err(ApiError::from(e));
    }
    Ok(json(
        StatusCode::OK,
        &json!({"id": row.id, "name": row.name}),
    ))
}

async fn update_lab_marker(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(marker_arg): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let marker_id = marker_arg
        .parse::<i64>()
        .map_err(|_| path_int_error("marker_id"))?;
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;
    let map = parse_body(&body)?;
    let patch = MarkerPatch {
        category: optional_string(&map, "category")?,
        unit: None,
        ref_low: optional_f64(&map, "ref_low")?,
        ref_high: optional_f64(&map, "ref_high")?,
        tier: optional_i64(&map, "tier")?,
        retest_interval_days: optional_i64(&map, "retest_interval_days")?,
        defer_until: None,
        note: optional_string(&map, "note")?,
    };
    conn.begin().await.map_err(ApiError::from)?;
    let row = match labs_service::update_marker(&mut conn, marker_id, patch).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            rollback(&mut conn).await;
            return Err(not_found());
        }
        Err(e) => {
            rollback(&mut conn).await;
            return Err(ApiError::from(e));
        }
    };
    if let Err(e) = conn.commit().await {
        rollback(&mut conn).await;
        return Err(ApiError::from(e));
    }
    Ok(json(
        StatusCode::OK,
        &json!({"id": row.id, "name": row.name}),
    ))
}
