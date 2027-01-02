//! `/api/v1/medical/*` and `/api/v1/records*` routes: unified smart document
//! upload, reparse/discard, and clinical medical records CRUD with attachments.
//!
//! Responses use camelCase keys to match the frontend OpenAPI contract, while
//! JSON request bodies accept both camelCase and snake_case.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::Router;
use jiff::civil::Date;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path as FsPath, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use vitals_core::conflict_engine::Violation;
use vitals_core::conflict_registrations::owner_today;
use vitals_core::db::{Conn, DbRowHelpers};
use vitals_core::enums::{Domain, Source};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::i18n;
use vitals_core::timeutils::format_date;
use vitals_integrations::llm::{ExtractOptions, LlmClient, LlmConfig, LlmError};
use vitals_integrations::vision::{self, VisionError};
use vitals_labs::labs_service::{self, LabLlmClient};
use vitals_labs::{
    self, DocType, ExtractHint, ExtractedLabPreview, ExtractedRecordPreview, MedicalRecordDetail,
    MedicalRecordFile, MedicalRecordListItem, MedicalUploadPreview, NewMedicalRecord,
    NewRecordFile, RecordListFilter, UpdateMedicalRecord,
};
use vitals_media::{
    delete_file_and_derivatives, delete_file_and_derivatives_async, download_url_for_file,
    photo_derivatives, preview_urls_for_file, resolve_upload_path, thumb_url_for_file,
    write_pdf_page_previews_async,
};
use vitals_runtime::AppState;
use vitals_signals::plan_steps_service::{self as steps, StepInput};

use super::common::{
    double_opt_date, double_opt_str, iso_naive, parse_body_date, parse_iso_date, path_id,
};
use super::photo_upload::StagedFile;
use crate::api_errors::{ensure_module, http_error, invalid, not_found, ApiError, ApiResult};
use crate::auth::{check_user_rate, Authed};
use crate::http_util::{json, no_content, parse_json_object, query_str};
use crate::static_files::{
    classify_multipart_error, content_length_exceeds, drain_field, read_field_capped, static_dir,
    BodyReadError,
};

const MAX_FILE_BYTES: usize = 25 * 1024 * 1024;
const MAX_FILES_PER_UPLOAD: usize = 10;
const MAX_UPLOAD_REQUEST_BYTES: usize = MAX_FILES_PER_UPLOAD * MAX_FILE_BYTES + 1024 * 1024;
const MAX_VISION_PAGES: usize = 10;
const DOC_EXTS: &[&str] = &["pdf", "png", "jpg", "jpeg", "webp", "heic", "heif"];

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/medical/upload",
            post(upload_medical_document).layer(DefaultBodyLimit::max(MAX_UPLOAD_REQUEST_BYTES)),
        )
        .route("/medical/reparse", post(reparse_medical_document))
        .route("/medical/discard", post(discard_medical_upload))
        .route("/records", get(list_records).post(create_record))
        .route(
            "/records/{record_id}",
            get(get_record).patch(update_record).delete(delete_record),
        )
        .route(
            "/records/{record_id}/files",
            post(add_record_files).layer(DefaultBodyLimit::max(MAX_UPLOAD_REQUEST_BYTES)),
        )
        .route(
            "/records/{record_id}/files/{file_id}",
            delete(delete_record_file),
        )
}

// ── File validation & RAII staging ───────────────────────────────────────────

struct ValidatedUpload {
    original_name: Option<String>,
    ext: String,
    mime_type: &'static str,
    bytes: Vec<u8>,
}

struct StagedFileMeta {
    file_key: String,
    original_name: Option<String>,
    mime_type: String,
    size_bytes: i64,
    page_count: i64,
}

/// RAII guard wrapping [`StagedFile`] so both the raw upload and any generated
/// WebP derivatives are cleaned up if the request fails or is cancelled before
/// committing.
struct StagedRecordFile {
    guard: StagedFile,
    uploads_root: PathBuf,
    page_count: usize,
    armed: bool,
}

impl StagedRecordFile {
    fn new(file_key: String, path: PathBuf, uploads_root: PathBuf) -> Self {
        Self {
            guard: StagedFile::new(file_key, path),
            uploads_root,
            page_count: 1,
            armed: true,
        }
    }

    fn set_page_count(&mut self, page_count: usize) {
        self.page_count = page_count.max(1);
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.guard.disarm();
    }
}

impl Drop for StagedRecordFile {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Let the inner StagedFile drop clean up the raw file if needed, and
        // also clean up any generated image/PDF derivatives.
        let key = self.guard.file_key.clone();
        let root = self.uploads_root.clone();
        let pages = self.page_count;
        self.guard.disarm();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                if let Err(err) = delete_file_and_derivatives(&root, &key, pages) {
                    tracing::warn!("could not discard staged upload {key}: {err}");
                }
            });
        } else if let Err(err) = delete_file_and_derivatives(&root, &key, pages) {
            tracing::warn!("could not discard staged upload {key}: {err}");
        }
    }
}

async fn cleanup_staged(staged: &mut Vec<StagedRecordFile>) {
    for item in staged.iter_mut() {
        if !item.armed {
            continue;
        }
        let key = item.guard.file_key.clone();
        let root = item.uploads_root.clone();
        let pages = item.page_count;
        item.disarm();
        if let Err(err) = delete_file_and_derivatives_async(&root, &key, pages).await {
            tracing::warn!("could not discard staged upload {key}: {err}");
        }
    }
    staged.clear();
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

fn canonical_mime_for_ext(ext: &str) -> Option<&'static str> {
    match ext {
        ".pdf" => Some("application/pdf"),
        ".png" => Some("image/png"),
        ".jpg" | ".jpeg" => Some("image/jpeg"),
        ".webp" => Some("image/webp"),
        ".heic" => Some("image/heic"),
        ".heif" => Some("image/heif"),
        _ => None,
    }
}

fn magic_bytes_match_ext(ext: &str, bytes: &[u8]) -> bool {
    match ext {
        ".pdf" => bytes.starts_with(b"%PDF-"),
        ".png" => bytes.starts_with(b"\x89PNG"),
        ".jpg" | ".jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        ".webp" => bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        ".heic" | ".heif" => bytes.len() >= 12 && &bytes[4..8] == b"ftyp",
        _ => false,
    }
}

fn validate_file_ext_and_magic(
    filename: Option<&str>,
    bytes: &[u8],
) -> ApiResult<(String, &'static str)> {
    let ext = extension_of(filename);
    let ext_no_dot = ext.strip_prefix('.').unwrap_or("");
    if !DOC_EXTS.contains(&ext_no_dot) {
        let shown = if ext.is_empty() {
            "unknown"
        } else {
            ext.as_str()
        };
        return Err(invalid(format!("Unsupported file type: {shown}")));
    }
    let mime = canonical_mime_for_ext(&ext)
        .ok_or_else(|| invalid(format!("Unsupported file type: {ext}")))?;
    if bytes.is_empty() {
        return Err(invalid("Uploaded file is empty"));
    }
    if !magic_bytes_match_ext(&ext, bytes) {
        return Err(invalid(format!(
            "File contents do not match declared {ext} format"
        )));
    }
    Ok((ext, mime))
}

fn is_pdf_file(file_key: &str, mime_type: &str) -> bool {
    mime_type.eq_ignore_ascii_case("application/pdf")
        || file_key.to_ascii_lowercase().ends_with(".pdf")
}

fn sanitize_original_name(filename: Option<&str>) -> Option<String> {
    let raw = filename?.trim();
    if raw.is_empty() {
        return None;
    }
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    if base.is_empty() {
        None
    } else {
        Some(base.to_string())
    }
}

/// Validate that `file_key` is a direct child under one of `allowed_folders`
/// (e.g. `records/<name>` or `labs/<name>`), with no nested subdirectories,
/// traversal, or symlink escape outside `uploads_root`.
fn validate_managed_key_lexical(file_key: &str, allowed_folders: &[&str]) -> ApiResult<()> {
    let trimmed = file_key.trim();
    if trimmed.is_empty() || trimmed != file_key {
        return Err(invalid("Invalid fileKey"));
    }
    vitals_media::validate_relative_key(trimmed).map_err(|_| invalid("Invalid fileKey"))?;
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() != 2 || !allowed_folders.contains(&parts[0]) || parts[1].is_empty() {
        return Err(invalid(format!(
            "fileKey must be under {} and contain no subdirectories",
            allowed_folders.join(" or ")
        )));
    }
    Ok(())
}

fn validate_managed_key(
    uploads_root: &FsPath,
    file_key: &str,
    allowed_folders: &[&str],
) -> ApiResult<PathBuf> {
    validate_managed_key_lexical(file_key, allowed_folders)?;
    resolve_upload_path(uploads_root, file_key).map_err(|_| invalid("Invalid fileKey"))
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

fn body_read_error(err: BodyReadError) -> ApiError {
    match err {
        BodyReadError::TooLarge => too_large(MAX_FILE_BYTES),
        BodyReadError::Read(msg) => http_error(
            StatusCode::BAD_REQUEST,
            json!(format!("Invalid multipart body: {msg}")),
        ),
    }
}

async fn read_multipart_uploads(
    mut multipart: Multipart,
    allow_hint: bool,
) -> ApiResult<(Vec<ValidatedUpload>, ExtractHint)> {
    let mut files: Vec<ValidatedUpload> = Vec::new();
    let mut hint = ExtractHint::Auto;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| body_read_error(classify_multipart_error(e)))?
    {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "file" | "files" => {
                if files.len() >= MAX_FILES_PER_UPLOAD {
                    return Err(invalid(format!(
                        "Too many files (max {MAX_FILES_PER_UPLOAD})"
                    )));
                }
                let filename = sanitize_original_name(field.file_name());
                let bytes = read_field_capped(&mut field, MAX_FILE_BYTES)
                    .await
                    .map_err(body_read_error)?
                    .to_vec();
                if filename.is_none() && bytes.is_empty() {
                    continue;
                }
                let (ext, mime_type) = validate_file_ext_and_magic(filename.as_deref(), &bytes)?;
                files.push(ValidatedUpload {
                    original_name: filename,
                    ext,
                    mime_type,
                    bytes,
                });
            }
            "hint" if allow_hint => {
                let raw = read_field_capped(&mut field, 64)
                    .await
                    .map_err(body_read_error)?;
                let text = String::from_utf8_lossy(&raw).trim().to_ascii_lowercase();
                if !text.is_empty() {
                    hint = match text.as_str() {
                        "auto" => ExtractHint::Auto,
                        "labs" => ExtractHint::Labs,
                        "record" => ExtractHint::Record,
                        _ => {
                            return Err(invalid("hint must be one of: auto, labs, record"));
                        }
                    };
                }
            }
            _ => {
                drain_field(&mut field).await.map_err(body_read_error)?;
            }
        }
    }

    if files.is_empty() {
        return Err(invalid("At least one file is required"));
    }

    Ok((files, hint))
}

// ── LLM adapter ──────────────────────────────────────────────────────────────

struct IntegrationLlm {
    client: LlmClient,
    failure: Mutex<Option<LlmError>>,
}

impl IntegrationLlm {
    fn new(config: LlmConfig) -> Self {
        Self {
            client: LlmClient::new(config),
            failure: Mutex::new(None),
        }
    }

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

// ── JSON parsing helpers ─────────────────────────────────────────────────────

fn parse_body(bytes: &Bytes) -> ApiResult<Map<String, Value>> {
    parse_json_object(bytes).map_err(ApiError::from_response)
}

fn parse_i64_value(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn parse_f64_value(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<f64>().ok().filter(|f| f.is_finite())
            }
        }
        _ => None,
    }
}

fn req_str(map: &Map<String, Value>, key: &str) -> ApiResult<String> {
    match map.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        None | Some(Value::Null) => Err(invalid(format!("{key} is required"))),
        Some(_) => Err(invalid(format!("{key} must be a string"))),
    }
}

fn opt_str(map: &Map<String, Value>, key: &str) -> ApiResult<Option<String>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(invalid(format!("{key} must be a string"))),
    }
}

fn opt_i64(map: &Map<String, Value>, key: &str) -> ApiResult<Option<i64>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => parse_i64_value(v)
            .map(Some)
            .ok_or_else(|| invalid(format!("{key} must be an integer"))),
    }
}

fn opt_bool(map: &Map<String, Value>, key: &str, default: bool) -> ApiResult<bool> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(invalid(format!("{key} must be a boolean"))),
    }
}

fn req_date(map: &Map<String, Value>, key: &str) -> ApiResult<Date> {
    let raw = req_str(map, key)?;
    parse_body_date(&raw)
}

fn opt_date(map: &Map<String, Value>, key: &str) -> ApiResult<Option<Date>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => parse_body_date(s.trim()).map(Some),
        Some(_) => Err(invalid(format!("{key} must be an ISO date (YYYY-MM-DD)"))),
    }
}

fn parse_confirm_markers(map: &Map<String, Value>) -> ApiResult<Vec<Value>> {
    let Some(value) = map.get("markers") else {
        return Ok(Vec::new());
    };
    let Value::Array(items) = value else {
        return Err(invalid("labConfirm.markers must be an array"));
    };
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(invalid("labConfirm.markers entries must be objects"));
        };
        for key in ["marker", "unit"] {
            match obj.get(key) {
                None | Some(Value::Null) | Some(Value::String(_)) => {}
                Some(_) => {
                    return Err(invalid(format!(
                        "labConfirm.markers.{key} must be a string"
                    )));
                }
            }
        }
        for key in ["value", "ref_low", "ref_high"] {
            match obj.get(key) {
                None | Some(Value::Null) => {}
                Some(v) if parse_f64_value(v).is_some() => {}
                Some(_) => {
                    return Err(invalid(format!(
                        "labConfirm.markers.{key} must be a number"
                    )));
                }
            }
        }
    }
    Ok(items.clone())
}

// ── Response serialization (camelCase) ───────────────────────────────────────

fn staged_file_json(file: &StagedFileMeta) -> Value {
    let is_pdf = is_pdf_file(&file.file_key, &file.mime_type);
    let pages = usize::try_from(file.page_count.max(0)).unwrap_or(0);
    json!({
        "fileKey": file.file_key,
        "originalName": file.original_name,
        "mimeType": file.mime_type,
        "sizeBytes": file.size_bytes,
        "pageCount": file.page_count,
        "previewUrls": preview_urls_for_file(&file.file_key, is_pdf, pages),
        "thumbUrl": thumb_url_for_file(&file.file_key, is_pdf, pages),
        "downloadUrl": download_url_for_file(&file.file_key),
    })
}

fn record_file_json(file: &MedicalRecordFile) -> Value {
    let is_pdf = is_pdf_file(&file.file_key, &file.mime_type);
    let pages = usize::try_from(file.page_count.max(0)).unwrap_or(0);
    json!({
        "id": file.id,
        "recordId": file.record_id,
        "fileKey": file.file_key,
        "originalName": file.original_name,
        "mimeType": file.mime_type,
        "sizeBytes": file.size_bytes,
        "pageCount": file.page_count,
        "sortOrder": file.sort_order,
        "createdAt": file.created_at.map(iso_naive),
        "previewUrls": preview_urls_for_file(&file.file_key, is_pdf, pages),
        "thumbUrl": thumb_url_for_file(&file.file_key, is_pdf, pages),
        "downloadUrl": download_url_for_file(&file.file_key),
    })
}

fn record_list_item_json(item: &MedicalRecordListItem) -> Value {
    json!({
        "id": item.id,
        "date": format_date(item.date),
        "kind": item.kind,
        "title": item.title,
        "specialty": item.specialty,
        "doctor": item.doctor,
        "clinic": item.clinic,
        "summary": item.summary,
        "findings": item.findings,
        "recommendations": item.recommendations,
        "followUpDate": item.follow_up_date.map(format_date),
        "rawPayloadId": item.raw_payload_id,
        "domain": item.domain,
        "source": item.source,
        "createdAt": item.created_at.map(iso_naive),
        "updatedAt": item.updated_at.map(iso_naive),
        "filesCount": item.files_count,
    })
}

fn record_detail_json(detail: &MedicalRecordDetail) -> Value {
    let files: Vec<Value> = detail.files.iter().map(record_file_json).collect();
    json!({
        "id": detail.id,
        "date": format_date(detail.date),
        "kind": detail.kind,
        "title": detail.title,
        "specialty": detail.specialty,
        "doctor": detail.doctor,
        "clinic": detail.clinic,
        "summary": detail.summary,
        "findings": detail.findings,
        "recommendations": detail.recommendations,
        "body": detail.body,
        "followUpDate": detail.follow_up_date.map(format_date),
        "rawPayloadId": detail.raw_payload_id,
        "domain": detail.domain,
        "source": detail.source,
        "createdAt": detail.created_at.map(iso_naive),
        "updatedAt": detail.updated_at.map(iso_naive),
        "files": files,
        "nearbyLabsCount": detail.nearby_labs_count,
    })
}

fn extracted_lab_json(lab: &ExtractedLabPreview) -> Value {
    let markers: Vec<Value> = lab
        .markers
        .iter()
        .map(|m| {
            json!({
                "marker": m.marker,
                "value": m.value,
                "unit": m.unit,
                "refLow": m.ref_low,
                "refHigh": m.ref_high,
                "flag": m.flag,
                "matchedCatalog": m.matched_catalog,
                "duplicate": m.duplicate,
            })
        })
        .collect();
    json!({
        "date": lab.date,
        "labName": lab.lab_name,
        "markers": markers,
    })
}

fn extracted_record_json(rec: &ExtractedRecordPreview) -> Value {
    let follow_ups: Vec<Value> = rec
        .follow_ups
        .iter()
        .map(|f| {
            json!({
                "title": f.title,
                "date": f.date,
                "domain": f.domain,
            })
        })
        .collect();
    json!({
        "date": rec.date,
        "kind": rec.kind,
        "title": rec.title,
        "specialty": rec.specialty,
        "doctor": rec.doctor,
        "clinic": rec.clinic,
        "summary": rec.summary,
        "findings": rec.findings,
        "recommendations": rec.recommendations,
        "body": rec.body,
        "followUpDate": rec.follow_up_date,
        "followUps": follow_ups,
    })
}

fn upload_preview_json(preview: &MedicalUploadPreview, staged_files: &[StagedFileMeta]) -> Value {
    let files: Vec<Value> = staged_files.iter().map(staged_file_json).collect();
    json!({
        "ok": preview.ok,
        "reason": preview.reason,
        "message": preview.message,
        "rawPayloadId": preview.raw_payload_id,
        "docType": preview.doc_type.map(DocType::as_str),
        "stagedFiles": files,
        "lab": preview.lab.as_ref().map(extracted_lab_json),
        "record": preview.record.as_ref().map(extracted_record_json),
    })
}

fn upload_failure_json(
    reason: &str,
    message: String,
    raw_payload_id: Option<i64>,
    staged_files: &[StagedFileMeta],
) -> Value {
    let files: Vec<Value> = staged_files.iter().map(staged_file_json).collect();
    json!({
        "ok": false,
        "reason": reason,
        "message": message,
        "rawPayloadId": raw_payload_id,
        "docType": null,
        "stagedFiles": files,
        "lab": null,
        "record": null,
    })
}

async fn rollback(conn: &mut Conn) {
    let _ = conn.rollback().await;
}

// ── Handlers ─────────────────────────────────────────────────────────────────

async fn upload_medical_document(
    State(state): State<Arc<AppState>>,
    auth: Authed,
    headers: HeaderMap,
    multipart: Multipart,
) -> ApiResult<Response> {
    let lang = i18n::current_lang();
    if content_length_exceeds(&headers, MAX_UPLOAD_REQUEST_BYTES) {
        return Err(too_large(MAX_FILE_BYTES));
    }
    {
        let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
        ensure_module(&state, &mut conn, "labs").await?;
    }
    check_user_rate(&state, &auth.username, "labs_upload", 20, 60)
        .await
        .map_err(ApiError::from_response)?;

    let (uploads, hint) = read_multipart_uploads(multipart, true).await?;

    let cfg = llm_config(&state);
    if !cfg.is_configured() {
        return Ok(json(
            StatusCode::OK,
            &upload_failure_json(
                "not_configured",
                i18n::t_lang(&lang, "labs.upload_not_configured", &[]),
                None,
                &[],
            ),
        ));
    }

    let uploads_root = static_dir(&state).join("uploads");
    let records_dir = uploads_root.join("records");
    tokio::fs::create_dir_all(&records_dir)
        .await
        .map_err(|e| ApiError::from(CoreError::Internal(format!("create upload dir: {e}"))))?;

    let mut guards: Vec<StagedRecordFile> = Vec::with_capacity(uploads.len());
    let mut staged_meta: Vec<StagedFileMeta> = Vec::with_capacity(uploads.len());
    let mut image_urls: Vec<String> = Vec::new();

    for file in uploads {
        let file_key = format!("records/{}{}", uuid::Uuid::new_v4().simple(), file.ext);
        let path = uploads_root.join(&file_key);
        if let Err(err) = tokio::fs::write(&path, &file.bytes).await {
            cleanup_staged(&mut guards).await;
            return Err(ApiError::from(CoreError::Internal(format!(
                "write upload: {err}"
            ))));
        }
        guards.push(StagedRecordFile::new(
            file_key.clone(),
            path,
            uploads_root.clone(),
        ));
        let size_bytes = file.bytes.len() as i64;

        let page_count = if file.ext == ".pdf" {
            let pdf_bytes = file.bytes;
            let render_res = tokio::task::spawn_blocking(move || {
                vision::pdf_pages_png(&pdf_bytes, MAX_VISION_PAGES)
            })
            .await
            .map_err(|e| CoreError::Internal(format!("pdf rasterizer task failed: {e}")));
            let pages = match render_res {
                Ok(Ok(pages)) => pages,
                Ok(Err(VisionError::PdfRasterizerUnavailable)) => {
                    cleanup_staged(&mut guards).await;
                    return Ok(json(
                        StatusCode::OK,
                        &upload_failure_json(
                            "pdf_rasterizer_unavailable",
                            "PDF rasterization is not available on this host".to_string(),
                            None,
                            &[],
                        ),
                    ));
                }
                Ok(Err(VisionError::PdfRender(msg))) => {
                    tracing::warn!(error = %msg, "medical PDF rasterization failed");
                    cleanup_staged(&mut guards).await;
                    return Ok(json(
                        StatusCode::OK,
                        &upload_failure_json(
                            "unreadable",
                            i18n::t_lang(&lang, "labs.upload_unreadable", &[]),
                            None,
                            &[],
                        ),
                    ));
                }
                Err(err) => {
                    cleanup_staged(&mut guards).await;
                    return Err(ApiError::from(err));
                }
            };

            let remaining = MAX_VISION_PAGES.saturating_sub(image_urls.len());
            if remaining > 0 {
                image_urls.extend(vision::pdf_pages_to_image_urls(&pages, remaining));
            }
            let rendered =
                match write_pdf_page_previews_async(&file_key, pages, &uploads_root).await {
                    Ok(n) => n,
                    Err(err) => {
                        cleanup_staged(&mut guards).await;
                        return Err(ApiError::from(CoreError::Internal(format!(
                            "write pdf previews: {err}"
                        ))));
                    }
                };
            let pages_usize = rendered.max(1);
            if let Some(guard) = guards.last_mut() {
                guard.set_page_count(pages_usize);
            }
            pages_usize as i64
        } else {
            if image_urls.len() < MAX_VISION_PAGES {
                image_urls.push(vision::image_data_url(file.mime_type, &file.bytes));
            }
            photo_derivatives::derive_async(&file_key, &uploads_root).await;
            1
        };

        staged_meta.push(StagedFileMeta {
            file_key,
            original_name: file.original_name,
            mime_type: file.mime_type.to_string(),
            size_bytes,
            page_count,
        });
    }

    let llm = IntegrationLlm::new(cfg);
    let extracted = match vitals_labs::extract_document_with_urls(&llm, image_urls, hint).await {
        Ok(val) => val,
        Err(err) => {
            tracing::warn!(error = %err, "medical document extraction failed");
            let (reason, message) = match llm.provider_message(&lang) {
                Some(message) => ("provider_error", message),
                None => ("error", i18n::t_lang(&lang, "labs.upload_error", &[])),
            };
            cleanup_staged(&mut guards).await;
            return Ok(json(
                StatusCode::OK,
                &upload_failure_json(reason, message, None, &[]),
            ));
        }
    };

    let external_id = format!("medical:{}", staged_meta[0].file_key);
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let mut parsed =
        match vitals_labs::parse_medical_upload(&mut conn, extracted, &external_id).await {
            Ok(parsed) => parsed,
            Err(err) => {
                rollback(&mut conn).await;
                cleanup_staged(&mut guards).await;
                return Err(ApiError::from(err));
            }
        };
    if let Err(err) = conn.commit().await {
        rollback(&mut conn).await;
        cleanup_staged(&mut guards).await;
        return Err(ApiError::from(err));
    }

    for guard in &mut guards {
        guard.disarm();
    }
    if !parsed.ok && parsed.reason.as_deref() == Some("unreadable") {
        parsed.message = Some(i18n::t_lang(&lang, "labs.upload_unreadable", &[]));
    }

    Ok(json(
        StatusCode::OK,
        &upload_preview_json(&parsed, &staged_meta),
    ))
}

async fn reparse_medical_document(
    State(state): State<Arc<AppState>>,
    auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let lang = i18n::current_lang();
    {
        let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
        ensure_module(&state, &mut conn, "labs").await?;
    }
    check_user_rate(&state, &auth.username, "labs_upload", 20, 60)
        .await
        .map_err(ApiError::from_response)?;

    let map = parse_body(&body)?;
    let raw_payload_id = opt_i64(&map, "raw_payload_id")?;
    let mode_raw = req_str(&map, "mode")?;
    let hint = match mode_raw.trim().to_ascii_lowercase().as_str() {
        "labs" => ExtractHint::Labs,
        "record" => ExtractHint::Record,
        _ => return Err(invalid("mode must be 'labs' or 'record'")),
    };

    let staged_arr = match map.get("staged_files") {
        Some(Value::Array(arr)) if !arr.is_empty() => arr,
        _ => return Err(invalid("stagedFiles must be a non-empty array")),
    };
    if staged_arr.len() > MAX_FILES_PER_UPLOAD {
        return Err(invalid(format!(
            "Too many staged files (max {MAX_FILES_PER_UPLOAD})"
        )));
    }

    let uploads_root = static_dir(&state).join("uploads");
    struct ReparseFile {
        file_key: String,
        original_name: Option<String>,
        mime_type: String,
        ext: String,
        bytes: Vec<u8>,
        page_count: i64,
    }

    let mut files: Vec<ReparseFile> = Vec::with_capacity(staged_arr.len());
    for entry in staged_arr {
        let Some(obj) = entry.as_object() else {
            return Err(invalid("stagedFiles entries must be objects"));
        };
        let file_key = req_str(obj, "file_key")?;
        let original_name = opt_str(obj, "original_name")?;
        let requested_pages = opt_i64(obj, "page_count")?.unwrap_or(1).max(1);
        let resolved = validate_managed_key(&uploads_root, &file_key, &["records", "labs"])?;
        let meta = tokio::fs::metadata(&resolved)
            .await
            .map_err(|_| invalid(format!("Staged file not found: {file_key}")))?;
        if !meta.is_file() {
            return Err(invalid(format!("Staged file not found: {file_key}")));
        }
        if meta.len() > MAX_FILE_BYTES as u64 {
            return Err(too_large(MAX_FILE_BYTES));
        }
        let bytes = tokio::fs::read(&resolved)
            .await
            .map_err(|_| invalid(format!("Could not read staged file: {file_key}")))?;
        let (ext, canonical_mime) = validate_file_ext_and_magic(Some(&file_key), &bytes)?;
        let mime_type = opt_str(obj, "mime_type")?
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| canonical_mime.to_string());
        files.push(ReparseFile {
            file_key,
            original_name,
            mime_type,
            ext,
            bytes,
            page_count: requested_pages,
        });
    }

    let initial_meta: Vec<StagedFileMeta> = files
        .iter()
        .map(|f| StagedFileMeta {
            file_key: f.file_key.clone(),
            original_name: f.original_name.clone(),
            mime_type: f.mime_type.clone(),
            size_bytes: f.bytes.len() as i64,
            page_count: f.page_count,
        })
        .collect();

    let cfg = llm_config(&state);
    if !cfg.is_configured() {
        return Ok(json(
            StatusCode::OK,
            &upload_failure_json(
                "not_configured",
                i18n::t_lang(&lang, "labs.upload_not_configured", &[]),
                raw_payload_id,
                &initial_meta,
            ),
        ));
    }

    let mut image_urls: Vec<String> = Vec::new();
    let mut staged_meta: Vec<StagedFileMeta> = Vec::with_capacity(files.len());
    for file in files {
        let size_bytes = file.bytes.len() as i64;
        let page_count = if file.ext == ".pdf" {
            let pdf_bytes = file.bytes;
            let render_res = tokio::task::spawn_blocking(move || {
                vision::pdf_pages_png(&pdf_bytes, MAX_VISION_PAGES)
            })
            .await
            .map_err(|e| ApiError::from(CoreError::Internal(format!("pdf render task: {e}"))))?;
            let pages = match render_res {
                Ok(pages) => pages,
                Err(VisionError::PdfRasterizerUnavailable) => {
                    return Ok(json(
                        StatusCode::OK,
                        &upload_failure_json(
                            "pdf_rasterizer_unavailable",
                            "PDF rasterization is not available on this host".to_string(),
                            raw_payload_id,
                            &initial_meta,
                        ),
                    ));
                }
                Err(VisionError::PdfRender(msg)) => {
                    tracing::warn!(error = %msg, "medical PDF reparse rasterization failed");
                    return Ok(json(
                        StatusCode::OK,
                        &upload_failure_json(
                            "unreadable",
                            i18n::t_lang(&lang, "labs.upload_unreadable", &[]),
                            raw_payload_id,
                            &initial_meta,
                        ),
                    ));
                }
            };
            let remaining = MAX_VISION_PAGES.saturating_sub(image_urls.len());
            if remaining > 0 {
                image_urls.extend(vision::pdf_pages_to_image_urls(&pages, remaining));
            }
            pages.len().max(1) as i64
        } else {
            if image_urls.len() < MAX_VISION_PAGES {
                image_urls.push(vision::image_data_url(&file.mime_type, &file.bytes));
            }
            1
        };

        staged_meta.push(StagedFileMeta {
            file_key: file.file_key,
            original_name: file.original_name,
            mime_type: file.mime_type,
            size_bytes,
            page_count,
        });
    }

    let llm = IntegrationLlm::new(cfg);
    let extracted = match vitals_labs::extract_document_with_urls(&llm, image_urls, hint).await {
        Ok(val) => val,
        Err(err) => {
            tracing::warn!(error = %err, "medical document reparse failed");
            let (reason, message) = match llm.provider_message(&lang) {
                Some(message) => ("provider_error", message),
                None => ("error", i18n::t_lang(&lang, "labs.upload_error", &[])),
            };
            return Ok(json(
                StatusCode::OK,
                &upload_failure_json(reason, message, raw_payload_id, &staged_meta),
            ));
        }
    };

    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    let external_id = if let Some(raw_id) = raw_payload_id {
        conn.query_one(
            "SELECT external_id FROM raw_payloads WHERE id = ? AND domain = ?",
            vitals_core::params![raw_id, Domain::Medical.as_str()],
        )
        .await
        .map_err(ApiError::from)?
        .and_then(|row| row.opt_str("external_id"))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("medical:{}", staged_meta[0].file_key))
    } else {
        format!("medical:{}", staged_meta[0].file_key)
    };

    conn.begin().await.map_err(ApiError::from)?;
    let mut parsed =
        match vitals_labs::parse_medical_upload(&mut conn, extracted, &external_id).await {
            Ok(parsed) => parsed,
            Err(err) => {
                rollback(&mut conn).await;
                return Err(ApiError::from(err));
            }
        };
    if let Err(err) = conn.commit().await {
        rollback(&mut conn).await;
        return Err(ApiError::from(err));
    }
    if !parsed.ok && parsed.reason.as_deref() == Some("unreadable") {
        parsed.message = Some(i18n::t_lang(&lang, "labs.upload_unreadable", &[]));
    }

    Ok(json(
        StatusCode::OK,
        &upload_preview_json(&parsed, &staged_meta),
    ))
}

async fn discard_medical_upload(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;

    let map = parse_body(&body)?;
    let raw_payload_id = opt_i64(&map, "raw_payload_id")?;
    let uploads_root = static_dir(&state).join("uploads");

    let mut candidates: Vec<(String, usize)> = Vec::new();
    if let Some(val) = map.get("staged_files") {
        if !val.is_null() {
            let Value::Array(arr) = val else {
                return Err(invalid("stagedFiles must be an array"));
            };
            for item in arr {
                let Some(obj) = item.as_object() else {
                    return Err(invalid("stagedFiles entries must be objects"));
                };
                let file_key = req_str(obj, "file_key")?;
                validate_managed_key_lexical(&file_key, &["records", "labs"])?;
                if uploads_root.exists() {
                    let _ = resolve_upload_path(&uploads_root, &file_key)
                        .map_err(|_| invalid("Invalid fileKey"))?;
                }
                let default_pages = if file_key.to_ascii_lowercase().ends_with(".pdf") {
                    MAX_VISION_PAGES
                } else {
                    1
                };
                let page_count = match opt_i64(obj, "page_count")? {
                    Some(n) if n > 0 => usize::try_from(n).unwrap_or(default_pages).min(100),
                    _ => default_pages,
                };
                candidates.push((file_key, page_count));
            }
        }
    }

    conn.begin().await.map_err(ApiError::from)?;
    if let Some(raw_id) = raw_payload_id {
        if let Err(err) = vitals_labs::reject_medical_upload(&mut conn, raw_id).await {
            rollback(&mut conn).await;
            return Err(ApiError::from(err));
        }
    }

    // Never allow /discard to remove files already committed to a medical record.
    let mut to_delete: Vec<(String, usize)> = Vec::new();
    for (file_key, page_count) in candidates {
        let linked = match conn
            .query_one(
                "SELECT 1 AS v FROM medical_record_files WHERE file_key = ? LIMIT 1",
                vitals_core::params![file_key.clone()],
            )
            .await
        {
            Ok(row) => row.is_some(),
            Err(err) => {
                rollback(&mut conn).await;
                return Err(ApiError::from(err));
            }
        };
        if !linked {
            to_delete.push((file_key, page_count));
        }
    }

    if let Err(err) = conn.commit().await {
        rollback(&mut conn).await;
        return Err(ApiError::from(err));
    }

    for (file_key, page_count) in to_delete {
        if let Err(err) =
            delete_file_and_derivatives_async(&uploads_root, &file_key, page_count).await
        {
            tracing::warn!("could not delete discarded upload {file_key}: {err}");
        }
    }

    Ok(json(StatusCode::OK, &json!({"ok": true})))
}

async fn list_records(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;

    let start_date = match query_str(&q, "start_date").or_else(|| query_str(&q, "startDate")) {
        Some(raw) => Some(
            parse_iso_date(&raw).ok_or_else(|| invalid(format!("Invalid start_date: '{raw}'")))?,
        ),
        None => None,
    };
    let end_date = match query_str(&q, "end_date").or_else(|| query_str(&q, "endDate")) {
        Some(raw) => Some(
            parse_iso_date(&raw).ok_or_else(|| invalid(format!("Invalid end_date: '{raw}'")))?,
        ),
        None => None,
    };
    let limit = match query_str(&q, "limit") {
        Some(raw) => Some(
            raw.parse::<i64>()
                .map_err(|_| invalid("limit must be an integer"))?,
        ),
        None => None,
    };
    let offset = match query_str(&q, "offset") {
        Some(raw) => Some(
            raw.parse::<i64>()
                .map_err(|_| invalid("offset must be an integer"))?,
        ),
        None => None,
    };

    let filter = RecordListFilter {
        kind: query_str(&q, "kind"),
        specialty: query_str(&q, "specialty"),
        query: query_str(&q, "q"),
        start_date,
        end_date,
        limit,
        offset,
    };
    let result = vitals_labs::list_records(&mut conn, filter)
        .await
        .map_err(ApiError::from)?;

    let items: Vec<Value> = result.items.iter().map(record_list_item_json).collect();
    Ok(json(
        StatusCode::OK,
        &json!({
            "items": items,
            "total": result.total,
            "specialties": result.specialties,
            "kindCounts": result.kind_counts,
        }),
    ))
}

struct ParsedLabConfirm {
    date: Date,
    lab_name: Option<String>,
    markers: Vec<Value>,
    override_conflict: bool,
}

/// Refuse a file that another record already holds byte for byte: the same PDF
/// uploaded twice, or entered by hand first and parsed later.
async fn refuse_duplicate_files(
    conn: &mut Conn,
    uploads_root: &FsPath,
    files: &[NewRecordFile],
) -> CoreResult<()> {
    for file in files {
        let same_size = conn
            .query_all(
                "SELECT f.file_key, r.id, r.title, r.date FROM medical_record_files f \
                 JOIN medical_records r ON r.id = f.record_id \
                 WHERE f.size_bytes = ? AND f.file_key <> ? ORDER BY r.id",
                vitals_core::params![file.size_bytes, file.file_key.clone()],
            )
            .await?;
        if same_size.is_empty() {
            continue;
        }
        let Ok(uploaded) = tokio::fs::read(uploads_root.join(&file.file_key)).await else {
            continue;
        };
        for row in same_size {
            let (Some(key), Some(id), Some(date)) =
                (row.str("file_key"), row.int("id"), row.date("date"))
            else {
                continue;
            };
            let Ok(path) = resolve_upload_path(uploads_root, &key) else {
                continue;
            };
            // A file missing from disk cannot be compared, so it blocks nothing.
            if tokio::fs::read(path).await.ok().as_ref() != Some(&uploaded) {
                continue;
            }
            let message = i18n::t(
                "records.duplicate_file",
                &[
                    ("title", row.str("title").unwrap_or_default()),
                    ("date", format_date(date)),
                ],
            );
            return Err(CoreError::conflict(
                message.clone(),
                vec![Violation::duplicate(
                    Domain::Medical.as_str(),
                    message,
                    json!({"record_id": id}),
                )],
            ));
        }
    }
    Ok(())
}

async fn create_record(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;

    let map = parse_body(&body)?;
    let date = req_date(&map, "date")?;
    let kind = req_str(&map, "kind")?;
    let title = req_str(&map, "title")?;
    let specialty = opt_str(&map, "specialty")?;
    let doctor = opt_str(&map, "doctor")?;
    let clinic = opt_str(&map, "clinic")?;
    let summary = opt_str(&map, "summary")?;
    let findings = opt_str(&map, "findings")?;
    let recommendations = opt_str(&map, "recommendations")?;
    let body_text = opt_str(&map, "body")?;
    let follow_up_date = opt_date(&map, "follow_up_date")?;
    let raw_payload_id = opt_i64(&map, "raw_payload_id")?;
    let source = opt_str(&map, "source")?
        .or_else(|| raw_payload_id.map(|_| Source::DocParser.as_str().to_string()));

    let uploads_root = static_dir(&state).join("uploads");
    let mut files: Vec<NewRecordFile> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    if let Some(val) = map.get("files") {
        if !val.is_null() {
            let Value::Array(arr) = val else {
                return Err(invalid("files must be an array"));
            };
            if arr.len() > MAX_FILES_PER_UPLOAD {
                return Err(invalid(format!(
                    "Too many files (max {MAX_FILES_PER_UPLOAD})"
                )));
            }
            for item in arr {
                let Some(obj) = item.as_object() else {
                    return Err(invalid("files entries must be objects"));
                };
                let file_key = req_str(obj, "file_key")?;
                if !seen_keys.insert(file_key.clone()) {
                    return Err(invalid(format!("Duplicate fileKey: {file_key}")));
                }
                let resolved = validate_managed_key(&uploads_root, &file_key, &["records"])?;
                let meta = tokio::fs::metadata(&resolved)
                    .await
                    .map_err(|_| invalid(format!("Staged file not found: {file_key}")))?;
                if !meta.is_file() {
                    return Err(invalid(format!("Staged file not found: {file_key}")));
                }
                let original_name = opt_str(obj, "original_name")?;
                let mime_type = req_str(obj, "mime_type")?;
                let size_bytes = match opt_i64(obj, "size_bytes")? {
                    Some(n) => n,
                    None => meta.len() as i64,
                };
                let page_count = opt_i64(obj, "page_count")?.unwrap_or(1);
                files.push(NewRecordFile {
                    file_key,
                    original_name,
                    mime_type,
                    size_bytes,
                    page_count,
                    sort_order: None,
                });
            }
        }
    }

    if !opt_bool(&map, "override", false)? {
        refuse_duplicate_files(&mut conn, &uploads_root, &files)
            .await
            .map_err(ApiError::from)?;
    }

    let mut plan_inputs: Vec<StepInput> = Vec::new();
    if let Some(val) = map.get("create_plan_steps") {
        if !val.is_null() {
            let Value::Array(arr) = val else {
                return Err(invalid("createPlanSteps must be an array"));
            };
            for item in arr {
                let Some(obj) = item.as_object() else {
                    return Err(invalid("createPlanSteps entries must be objects"));
                };
                let step_title = req_str(obj, "title")?;
                let step_date = req_date(obj, "date")?;
                let remind_at = opt_str(obj, "remind_at")?;
                let note = opt_str(obj, "note")?;
                let domain = opt_str(obj, "domain")?
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| Domain::Medical.as_str().to_string());
                let mut input = StepInput::new(step_title, step_date);
                input.remind_at = remind_at;
                input.note = note;
                input.domain = domain;
                plan_inputs.push(input);
            }
        }
    }

    let lab_confirm = match map.get("lab_confirm") {
        None | Some(Value::Null) => None,
        Some(Value::Object(lc)) => {
            let override_conflict = if lc.contains_key("override") {
                opt_bool(lc, "override", false)?
            } else {
                opt_bool(lc, "override_conflict", false)?
            };
            Some(ParsedLabConfirm {
                date: req_date(lc, "date")?,
                lab_name: opt_str(lc, "lab_name")?,
                markers: parse_confirm_markers(lc)?,
                override_conflict,
            })
        }
        Some(_) => return Err(invalid("labConfirm must be an object")),
    };

    let new_record = NewMedicalRecord {
        date,
        kind,
        title,
        specialty,
        doctor,
        clinic,
        summary,
        findings,
        recommendations,
        body: body_text,
        follow_up_date,
        raw_payload_id,
        source,
        files,
    };

    conn.begin().await.map_err(ApiError::from)?;
    let mut detail = match vitals_labs::create_record(&mut conn, new_record).await {
        Ok(detail) => detail,
        Err(err) => {
            rollback(&mut conn).await;
            return Err(ApiError::from(err));
        }
    };

    let step_source = if raw_payload_id.is_some() {
        Source::DocParser.as_str()
    } else {
        Source::Manual.as_str()
    };
    let mut created_step_ids: Vec<i64> = Vec::with_capacity(plan_inputs.len());
    for step_input in &plan_inputs {
        let step = match steps::create_step(&mut conn, step_input, step_source).await {
            Ok(step) => step,
            Err(err) => {
                rollback(&mut conn).await;
                return Err(ApiError::from(err));
            }
        };
        created_step_ids.push(step.id);
    }

    let created_lab_count = if let Some(lc) = lab_confirm {
        let confirmed = match labs_service::confirm_upload(
            &mut conn,
            lc.date,
            &lc.markers,
            lc.lab_name.as_deref(),
            raw_payload_id,
            lc.override_conflict,
        )
        .await
        {
            Ok(res) => res,
            Err(err) => {
                rollback(&mut conn).await;
                return Err(ApiError::from(err));
            }
        };
        // Re-read record so `nearbyLabsCount` reflects labs saved in this tx.
        if let Ok(Some(refreshed)) = vitals_labs::get_record(&mut conn, detail.id).await {
            detail = refreshed;
        }
        confirmed.created
    } else {
        0
    };

    let mut created_steps_json: Vec<Value> = Vec::with_capacity(created_step_ids.len());
    if !created_step_ids.is_empty() {
        let today = match owner_today(&mut conn).await {
            Ok(day) => day,
            Err(err) => {
                rollback(&mut conn).await;
                return Err(ApiError::from(err));
            }
        };
        for step_id in created_step_ids {
            match steps::get_view(&mut conn, step_id).await {
                Ok(Some(view)) => created_steps_json.push(view.to_json(today)),
                Ok(None) => {}
                Err(err) => {
                    rollback(&mut conn).await;
                    return Err(ApiError::from(err));
                }
            }
        }
    }

    if let Err(err) = conn.commit().await {
        rollback(&mut conn).await;
        return Err(ApiError::from(err));
    }

    Ok(json(
        StatusCode::CREATED,
        &json!({
            "record": record_detail_json(&detail),
            "createdPlanSteps": created_steps_json,
            "createdLabCount": created_lab_count,
        }),
    ))
}

async fn get_record(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(record_id): Path<String>,
) -> ApiResult<Response> {
    let id = path_id(&record_id, "record_id")?;
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;

    let Some(detail) = vitals_labs::get_record(&mut conn, id)
        .await
        .map_err(ApiError::from)?
    else {
        return Err(not_found());
    };
    Ok(json(StatusCode::OK, &record_detail_json(&detail)))
}

async fn update_record(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(record_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let id = path_id(&record_id, "record_id")?;
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;

    let map = parse_body(&body)?;
    let date = match map.get("date") {
        None => None,
        Some(Value::Null) => return Err(invalid("date cannot be null")),
        Some(Value::String(s)) => Some(parse_body_date(s.trim())?),
        Some(_) => return Err(invalid("date must be an ISO date (YYYY-MM-DD)")),
    };
    let kind = match map.get("kind") {
        None => None,
        Some(Value::Null) => return Err(invalid("kind cannot be null")),
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(invalid("kind must be a string")),
    };
    let title = match map.get("title") {
        None => None,
        Some(Value::Null) => return Err(invalid("title cannot be null")),
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(invalid("title must be a string")),
    };

    let patch = UpdateMedicalRecord {
        date,
        kind,
        title,
        specialty: double_opt_str(&map, "specialty")?,
        doctor: double_opt_str(&map, "doctor")?,
        clinic: double_opt_str(&map, "clinic")?,
        summary: double_opt_str(&map, "summary")?,
        findings: double_opt_str(&map, "findings")?,
        recommendations: double_opt_str(&map, "recommendations")?,
        body: double_opt_str(&map, "body")?,
        follow_up_date: double_opt_date(&map, "follow_up_date")?,
    };

    conn.begin().await.map_err(ApiError::from)?;
    let updated = match vitals_labs::update_record(&mut conn, id, patch).await {
        Ok(Some(detail)) => detail,
        Ok(None) => {
            rollback(&mut conn).await;
            return Err(not_found());
        }
        Err(err) => {
            rollback(&mut conn).await;
            return Err(ApiError::from(err));
        }
    };
    if let Err(err) = conn.commit().await {
        rollback(&mut conn).await;
        return Err(ApiError::from(err));
    }

    Ok(json(StatusCode::OK, &record_detail_json(&updated)))
}

async fn delete_record(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(record_id): Path<String>,
) -> ApiResult<Response> {
    let id = path_id(&record_id, "record_id")?;
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;

    conn.begin().await.map_err(ApiError::from)?;
    let deleted_files = match vitals_labs::delete_record(&mut conn, id).await {
        Ok(Some(files)) => files,
        Ok(None) => {
            rollback(&mut conn).await;
            return Err(not_found());
        }
        Err(err) => {
            rollback(&mut conn).await;
            return Err(ApiError::from(err));
        }
    };
    if let Err(err) = conn.commit().await {
        rollback(&mut conn).await;
        return Err(ApiError::from(err));
    }

    let uploads_root = static_dir(&state).join("uploads");
    for file in deleted_files {
        let pages = usize::try_from(file.page_count.max(0)).unwrap_or(0);
        if let Err(err) =
            delete_file_and_derivatives_async(&uploads_root, &file.file_key, pages).await
        {
            tracing::warn!("could not delete record file {}: {err}", file.file_key);
        }
    }

    Ok(no_content())
}

async fn add_record_files(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(record_id): Path<String>,
    headers: HeaderMap,
    multipart: Multipart,
) -> ApiResult<Response> {
    let id = path_id(&record_id, "record_id")?;
    if content_length_exceeds(&headers, MAX_UPLOAD_REQUEST_BYTES) {
        return Err(too_large(MAX_FILE_BYTES));
    }
    {
        let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
        ensure_module(&state, &mut conn, "labs").await?;
        if vitals_labs::get_record(&mut conn, id)
            .await
            .map_err(ApiError::from)?
            .is_none()
        {
            return Err(not_found());
        }
    }

    let (uploads, _) = read_multipart_uploads(multipart, false).await?;

    let uploads_root = static_dir(&state).join("uploads");
    let records_dir = uploads_root.join("records");
    tokio::fs::create_dir_all(&records_dir)
        .await
        .map_err(|e| ApiError::from(CoreError::Internal(format!("create upload dir: {e}"))))?;

    let mut guards: Vec<StagedRecordFile> = Vec::with_capacity(uploads.len());
    let mut new_files: Vec<NewRecordFile> = Vec::with_capacity(uploads.len());

    for file in uploads {
        let file_key = format!("records/{}{}", uuid::Uuid::new_v4().simple(), file.ext);
        let path = uploads_root.join(&file_key);
        if let Err(err) = tokio::fs::write(&path, &file.bytes).await {
            cleanup_staged(&mut guards).await;
            return Err(ApiError::from(CoreError::Internal(format!(
                "write upload: {err}"
            ))));
        }
        guards.push(StagedRecordFile::new(
            file_key.clone(),
            path,
            uploads_root.clone(),
        ));
        let size_bytes = file.bytes.len() as i64;

        let page_count = if file.ext == ".pdf" {
            let pdf_bytes = file.bytes;
            let render_res = tokio::task::spawn_blocking(move || {
                vision::pdf_pages_png(&pdf_bytes, MAX_VISION_PAGES)
            })
            .await;
            match render_res {
                Ok(Ok(pages)) => {
                    match write_pdf_page_previews_async(&file_key, pages, &uploads_root).await {
                        Ok(rendered) => {
                            let pages_usize = rendered.max(1);
                            if let Some(guard) = guards.last_mut() {
                                guard.set_page_count(pages_usize);
                            }
                            pages_usize as i64
                        }
                        Err(err) => {
                            tracing::warn!("could not write PDF previews for {file_key}: {err}");
                            1
                        }
                    }
                }
                Ok(Err(err)) => {
                    tracing::warn!("PDF preview rasterization skipped for {file_key}: {err}");
                    1
                }
                Err(err) => {
                    tracing::warn!("PDF preview task failed for {file_key}: {err}");
                    1
                }
            }
        } else {
            photo_derivatives::derive_async(&file_key, &uploads_root).await;
            1
        };

        new_files.push(NewRecordFile {
            file_key,
            original_name: file.original_name,
            mime_type: file.mime_type.to_string(),
            size_bytes,
            page_count,
            sort_order: None,
        });
    }

    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let added = match vitals_labs::add_record_files(&mut conn, id, &new_files).await {
        Ok(rows) => rows,
        Err(err) => {
            rollback(&mut conn).await;
            cleanup_staged(&mut guards).await;
            return Err(ApiError::from(err));
        }
    };
    if let Err(err) = conn.commit().await {
        rollback(&mut conn).await;
        cleanup_staged(&mut guards).await;
        return Err(ApiError::from(err));
    }

    for guard in &mut guards {
        guard.disarm();
    }

    let files_json: Vec<Value> = added.iter().map(record_file_json).collect();
    Ok(json(StatusCode::CREATED, &json!({ "files": files_json })))
}

async fn delete_record_file(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path((record_id, file_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    let rec_id = path_id(&record_id, "record_id")?;
    let f_id = path_id(&file_id, "file_id")?;
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "labs").await?;

    conn.begin().await.map_err(ApiError::from)?;
    let deleted = match vitals_labs::delete_record_file(&mut conn, rec_id, f_id).await {
        Ok(Some(file)) => file,
        Ok(None) => {
            rollback(&mut conn).await;
            return Err(not_found());
        }
        Err(err) => {
            rollback(&mut conn).await;
            return Err(ApiError::from(err));
        }
    };
    if let Err(err) = conn.commit().await {
        rollback(&mut conn).await;
        return Err(ApiError::from(err));
    }

    let uploads_root = static_dir(&state).join("uploads");
    let pages = usize::try_from(deleted.page_count.max(0)).unwrap_or(0);
    if let Err(err) =
        delete_file_and_derivatives_async(&uploads_root, &deleted.file_key, pages).await
    {
        tracing::warn!(
            "could not delete detached record file {}: {err}",
            deleted.file_key
        );
    }

    Ok(no_content())
}
