//! `/api/v1/genetics` routes (ported from `web/api/genetics.py`).

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::Router;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path as FsPath;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use vitals_core::errors::CoreError;
use vitals_labs::genetics_service::{self, NewGeneticVariant, UpsertVariant, MAX_RAW_VARIANTS};
use vitals_labs::genetics_vcf::{interpret, load_snp_catalog, parse_vcf_line};
use vitals_runtime::AppState;

use super::photo_upload::StagedFile;
use crate::api_errors::{ensure_module, invalid, not_found, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::{json as json_response, no_content, parse_json_object};
use crate::static_files::{content_length_exceeds, drain_field};

const MAX_VCF_BYTES: usize = 100 * 1024 * 1024;
const VCF_REQUEST_BYTES: usize = MAX_VCF_BYTES + 1024 * 1024;
const MAX_VCF_LINE_BYTES: u64 = 1024 * 1024;
const VCF_EXTS: &[&str] = &["vcf", "txt"];

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/genetics", get(read_genetics))
        .route(
            "/genetics/upload",
            post(upload_genetics_vcf).layer(DefaultBodyLimit::max(VCF_REQUEST_BYTES)),
        )
        .route("/genetics/variants", post(create_genetics_variant))
        .route(
            "/genetics/variants/{variant_id}",
            delete(delete_genetics_variant),
        )
}

fn validation_error(loc: Vec<String>, err_type: &str, msg: &str) -> ApiError {
    ApiError::from_response(json_response(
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
    ApiError::from_response(json_response(status, &json!({"detail": detail})))
}

fn parse_body(bytes: &Bytes) -> Result<Map<String, Value>, ApiError> {
    parse_json_object(bytes).map_err(ApiError::from_response)
}

fn required_string(map: &Map<String, Value>, key: &str) -> Result<String, ApiError> {
    match map.get(key) {
        None => Err(missing_field(key)),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(body_type_error(
            key,
            "string_type",
            "Input should be a valid string",
        )),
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

fn validate_extension(filename: Option<&str>) -> Result<(), ApiError> {
    let ext = extension_of(filename);
    let ok = ext
        .strip_prefix('.')
        .map(|e| VCF_EXTS.contains(&e))
        .unwrap_or(false);
    if ok {
        Ok(())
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

fn multipart_error(e: axum::extract::multipart::MultipartError) -> ApiError {
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return vcf_too_large();
    }
    detail_error(
        StatusCode::BAD_REQUEST,
        json!(format!("Invalid multipart body: {e}")),
    )
}

fn vcf_too_large() -> ApiError {
    detail_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        json!(format!(
            "File too large (max {} MB)",
            MAX_VCF_BYTES / (1024 * 1024)
        )),
    )
}

struct VcfUpload {
    filename: Option<String>,
    file: StagedFile,
}

async fn create_private_vcf_temp(path: &FsPath) -> std::io::Result<tokio::fs::File> {
    #[cfg(unix)]
    {
        tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .await
    }
    #[cfg(not(unix))]
    {
        tokio::fs::File::create_new(path).await
    }
}

async fn read_vcf_upload(
    multipart: &mut Multipart,
    temp_dir: &FsPath,
) -> Result<VcfUpload, ApiError> {
    tokio::fs::create_dir_all(temp_dir)
        .await
        .map_err(|e| ApiError::from(CoreError::Internal(format!("create vcf temp dir: {e}"))))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = tokio::fs::metadata(temp_dir).await {
            let mut perms = meta.permissions();
            perms.set_mode(0o700);
            let _ = tokio::fs::set_permissions(temp_dir, perms).await;
        }
    }
    loop {
        let next = multipart.next_field().await.map_err(multipart_error)?;
        let Some(mut field) = next else {
            break;
        };
        if field.name() != Some("file") {
            let _ = drain_field(&mut field).await;
            continue;
        }
        let filename = field.file_name().map(str::to_string);
        validate_extension(filename.as_deref())?;
        let name = format!("vitals-genetics-{}.vcf", Uuid::new_v4().simple());
        let path = temp_dir.join(&name);
        let mut file = create_private_vcf_temp(&path).await.map_err(|e| {
            ApiError::from(CoreError::Internal(format!("create vcf temp file: {e}")))
        })?;
        // Guard deletes the temp file on any early error, cancellation, or panic.
        let staged = StagedFile::new(name, path);
        let mut total = 0usize;
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    total = total.saturating_add(chunk.len());
                    if total > MAX_VCF_BYTES {
                        return Err(vcf_too_large());
                    }
                    file.write_all(&chunk).await.map_err(|e| {
                        ApiError::from(CoreError::Internal(format!("write vcf temp file: {e}")))
                    })?;
                }
                Ok(None) => break,
                Err(e) => return Err(multipart_error(e)),
            }
        }
        file.flush().await.map_err(|e| {
            ApiError::from(CoreError::Internal(format!("flush vcf temp file: {e}")))
        })?;
        drop(file);
        return Ok(VcfUpload {
            filename,
            file: staged,
        });
    }
    Err(validation_error(
        vec!["body".to_string(), "file".to_string()],
        "missing",
        "Field required",
    ))
}

struct ParsedVcf {
    raw_variants: Vec<Vec<String>>,
    truncated: bool,
    imported: usize,
    markers: usize,
    upserts: Vec<UpsertVariant>,
}

/// Parse a VCF file line-by-line on a blocking thread (no DB, no transaction).
fn parse_vcf_file(path: &FsPath, only_interpreted: bool) -> Result<ParsedVcf, String> {
    use std::io::Read;
    let catalog = load_snp_catalog();
    let file = std::fs::File::open(path).map_err(|e| format!("open vcf temp file: {e}"))?;
    let mut reader = BufReader::new(file);
    let mut line_buf: Vec<u8> = Vec::new();
    let mut raw_variants: Vec<Vec<String>> = Vec::new();
    let mut truncated = false;
    let mut imported = 0usize;
    let mut markers = 0usize;
    let mut upserts: Vec<UpsertVariant> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    loop {
        line_buf.clear();
        let read = reader
            .by_ref()
            .take(MAX_VCF_LINE_BYTES + 1)
            .read_until(b'\n', &mut line_buf)
            .map_err(|e| format!("read vcf temp file: {e}"))?;
        if read == 0 {
            break;
        }
        if read as u64 > MAX_VCF_LINE_BYTES && !line_buf.ends_with(b"\n") {
            return Err("VCF line exceeds maximum allowed length".to_string());
        }
        let line = String::from_utf8_lossy(&line_buf);
        let Some(variant) = parse_vcf_line(&line) else {
            continue;
        };
        if raw_variants.len() < MAX_RAW_VARIANTS {
            raw_variants.push(vec![
                variant.rsid.clone(),
                variant.ref_allele.clone(),
                variant.alt.clone(),
                variant.genotype.clone(),
            ]);
        } else {
            truncated = true;
        }
        if !catalog.contains_key(&variant.rsid) {
            continue;
        }
        let fields = interpret(&variant);
        if only_interpreted && fields.marker.is_none() {
            continue;
        }
        imported += 1;
        if fields
            .marker
            .as_deref()
            .map(|marker| !marker.is_empty())
            .unwrap_or(false)
        {
            markers += 1;
        }
        let input = UpsertVariant::from_interpreted(&fields, "vcf_import", true);
        if let Some(&idx) = index.get(&variant.rsid) {
            upserts[idx] = input;
        } else {
            index.insert(variant.rsid.clone(), upserts.len());
            upserts.push(input);
        }
    }
    Ok(ParsedVcf {
        raw_variants,
        truncated,
        imported,
        markers,
        upserts,
    })
}

fn parse_query_bool(params: &HashMap<String, String>, key: &str) -> Result<bool, ApiError> {
    let Some(raw) = params.get(key) else {
        return Ok(false);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(validation_error(
            vec!["query".to_string(), key.to_string()],
            "bool_parsing",
            "Input should be a valid boolean, unable to interpret input",
        )),
    }
}

async fn read_genetics(State(state): State<Arc<AppState>>, _auth: Authed) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "genetics").await?;
    let enabled =
        vitals_settings::modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let disabled: std::collections::HashSet<String> = enabled
        .into_iter()
        .filter_map(|(k, on)| (!on).then_some(k))
        .collect();
    let data = genetics_service::collect_with_disabled(&mut conn, &disabled)
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::OK, &data))
}

async fn upload_genetics_vcf(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> ApiResult<Response> {
    let only_interpreted = parse_query_bool(&params, "only_interpreted")?;
    if content_length_exceeds(&headers, VCF_REQUEST_BYTES) {
        return Err(vcf_too_large());
    }
    {
        let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
        ensure_module(&state, &mut conn, "genetics").await?;
    }
    // Keep genome temp files out of the served static tree.
    let temp_dir = std::env::temp_dir().join("vitals-vcf-uploads");
    let upload = read_vcf_upload(&mut multipart, &temp_dir).await?;
    let VcfUpload { filename, file } = upload;

    let parse_path = file
        .path()
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| ApiError::from(CoreError::Internal("missing vcf temp file".into())))?;
    let parsed = tokio::task::spawn_blocking(move || {
        // Keep the RAII guard alive until parsing completes so cancellation cleans up.
        let _guard = file;
        parse_vcf_file(&parse_path, only_interpreted)
    })
    .await
    .map_err(|e| ApiError::from(CoreError::Internal(format!("vcf parse task failed: {e}"))))?
    .map_err(|msg| {
        if msg.contains("maximum allowed length") {
            invalid(msg)
        } else {
            ApiError::from(CoreError::Internal(msg))
        }
    })?;

    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    for input in parsed.upserts {
        if let Err(e) = genetics_service::upsert_by_rsid(&mut conn, input).await {
            let _ = conn.rollback().await;
            return Err(ApiError::from(e));
        }
    }
    if !parsed.raw_variants.is_empty() {
        if let Err(e) = genetics_service::store_raw_vcf(
            &mut conn,
            filename.as_deref(),
            &parsed.raw_variants,
            parsed.truncated,
        )
        .await
        {
            let _ = conn.rollback().await;
            return Err(ApiError::from(e));
        }
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return Err(ApiError::from(e));
    }
    Ok(json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "imported": parsed.imported,
            "markers": parsed.markers,
            "truncated": parsed.truncated,
        }),
    ))
}

async fn create_genetics_variant(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "genetics").await?;
    let map = parse_body(&body)?;
    let gene = required_string(&map, "gene")?;
    let rsid = optional_string(&map, "rsid")?;
    let genotype = optional_string(&map, "genotype")?;
    let marker = optional_string(&map, "marker")?;
    let impact = optional_string(&map, "impact")?;
    let impact_domain = optional_string(&map, "impact_domain")?;
    let interpretation = optional_string(&map, "interpretation")?;
    let action_notes = optional_string(&map, "action_notes")?;
    if gene.trim().is_empty() {
        return Err(invalid("gene is required"));
    }

    conn.begin().await.map_err(ApiError::from)?;
    let result = if let Some(rsid) = rsid.filter(|r| !r.is_empty()) {
        let mut input = UpsertVariant::new(gene.trim(), rsid.trim());
        input.genotype = genotype;
        input.marker = marker;
        input.impact = impact;
        input.impact_domain = impact_domain;
        input.interpretation = interpretation;
        input.action_notes = action_notes;
        input.source = "manual".to_string();
        input.replace_marker = false;
        genetics_service::upsert_by_rsid(&mut conn, input).await
    } else {
        let mut input = NewGeneticVariant::new(gene.trim());
        input.rsid = None;
        input.genotype = genotype;
        input.marker = marker;
        input.impact = impact;
        input.impact_domain = impact_domain;
        input.interpretation = interpretation;
        input.action_notes = action_notes;
        input.source = "manual".to_string();
        genetics_service::add_variant(&mut conn, input).await
    };
    let row = match result {
        Ok(row) => row,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(e));
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return Err(ApiError::from(e));
    }
    Ok(json_response(StatusCode::CREATED, &json!({"id": row.id})))
}

async fn delete_genetics_variant(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(variant_id): Path<String>,
) -> ApiResult<Response> {
    let id = variant_id
        .parse::<i64>()
        .map_err(|_| path_int_error("variant_id"))?;
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "genetics").await?;
    conn.begin().await.map_err(ApiError::from)?;
    let deleted = match genetics_service::delete_variant(&mut conn, id).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(e));
        }
    };
    if !deleted {
        let _ = conn.rollback().await;
        return Err(not_found());
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return Err(ApiError::from(e));
    }
    Ok(no_content())
}
