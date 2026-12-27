//! MCP tool handlers for `photos` (`add_photo`, `get_photos`).

use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits};
use serde_json::{json, Map, Value};
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;
use vitals_care::skincare_service::{self, SkincarePhoto};
use vitals_core::db::Conn;
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::timeutils::today_local;
use vitals_media::photo_derivatives;
use vitals_runtime::AppState;
use vitals_weight::weight_service::{self, ProgressPhoto};

use super::common::{
    build_given, check_route, error_json, error_value, module_enabled, opt_i64, opt_str,
    parse_date, parse_limit,
};
use super::{core_error_outcome, ToolOutcome};

const PHOTO_KINDS: &[&str] = &["face", "progress"];
pub(crate) const PHOTO_MAX_BYTES: usize = 25 * 1024 * 1024;
const PHOTOS_PER_LIST_MAX: i64 = 200;
const MAX_IMAGE_WIDTH: u32 = 12_000;
const MAX_IMAGE_HEIGHT: u32 = 12_000;
const MAX_IMAGE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;

fn image_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_WIDTH);
    limits.max_image_height = Some(MAX_IMAGE_HEIGHT);
    limits.max_alloc = Some(MAX_IMAGE_ALLOC_BYTES);
    limits
}

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    match name {
        "add_photo" => Some(handle_add_photo(args, state).await),
        "get_photos" => Some(handle_get_photos(args, state).await),
        _ => None,
    }
}

fn photo_urls_into(out: &mut Map<String, Value>, file_key: &str) {
    for (k, v) in photo_derivatives::photo_urls(file_key) {
        out.insert(k, Value::String(v));
    }
}

fn serialize_progress_photo(p: &ProgressPhoto) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(p.id));
    out.insert("file_key".into(), json!(p.file_key));
    if let Some(note) = &p.note {
        out.insert("note".into(), json!(note));
    }
    out.insert(
        "date".into(),
        json!(p.date.strftime("%Y-%m-%d").to_string()),
    );
    out.insert("source".into(), json!(p.source));
    photo_urls_into(&mut out, &p.file_key);
    Value::Object(out)
}

fn serialize_skincare_photo(p: &SkincarePhoto) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(p.id));
    out.insert(
        "date".into(),
        json!(p.date.strftime("%Y-%m-%d").to_string()),
    );
    out.insert("source".into(), json!(p.source));
    out.insert("file_key".into(), json!(p.file_key));
    if let Some(note) = &p.note {
        out.insert("note".into(), json!(note));
    }
    photo_urls_into(&mut out, &p.file_key);
    Value::Object(out)
}

async fn kind_problem(
    conn: &mut Conn,
    state: &Arc<AppState>,
    kind: &str,
) -> Result<Option<Value>, ToolOutcome> {
    if !PHOTO_KINDS.contains(&kind) {
        return Ok(Some(error_json(format!(
            "kind must be one of {}",
            PHOTO_KINDS.join(", ")
        ))));
    }
    if kind == "face" && !module_enabled(conn, state, "skincare").await? {
        return Ok(Some(error_json("module 'skincare' is disabled")));
    }
    Ok(None)
}

async fn write_upload(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    tokio::fs::write(path, data)
        .await
        .map_err(|e| format!("write {}: {e}", path.display()))
}

fn decode_image(image_base64: &str) -> Result<(Vec<u8>, &'static str), String> {
    let mut raw = image_base64.trim();
    if raw.starts_with("data:") {
        if let Some(idx) = raw.find(',') {
            raw = &raw[idx + 1..];
        }
    }
    if raw.len() > PHOTO_MAX_BYTES.div_ceil(3) * 4 {
        return Err(format!(
            "image too large (max {} MB)",
            PHOTO_MAX_BYTES / (1024 * 1024)
        ));
    }
    let data = base64::engine::general_purpose::STANDARD
        .decode(raw.as_bytes())
        .map_err(|_| "image_base64 is not valid base64".to_string())?;
    if data.len() > PHOTO_MAX_BYTES {
        return Err(format!(
            "image too large (max {} MB)",
            PHOTO_MAX_BYTES / (1024 * 1024)
        ));
    }
    let format = image::guess_format(&data)
        .map_err(|_| "image_base64 does not decode to an image".to_string())?;
    let ext = match format {
        image::ImageFormat::Jpeg => ".jpg",
        image::ImageFormat::Png => ".png",
        image::ImageFormat::WebP => ".webp",
        other => {
            let name = format!("{other:?}").to_ascii_uppercase();
            return Err(format!(
                "unsupported image format {name} — send JPEG, PNG or WebP"
            ));
        }
    };
    let mut dim_reader = ImageReader::with_format(Cursor::new(&data), format);
    dim_reader.limits(image_limits());
    let (w, h) = dim_reader
        .into_dimensions()
        .map_err(|_| "image_base64 exceeds safe image dimensions or is invalid".to_string())?;
    if w == 0 || h == 0 || w > MAX_IMAGE_WIDTH || h > MAX_IMAGE_HEIGHT {
        return Err("image dimensions exceed the maximum allowed size".to_string());
    }
    let mut reader = ImageReader::with_format(Cursor::new(&data), format);
    reader.limits(image_limits());
    let mut decoder = reader
        .into_decoder()
        .map_err(|_| "image_base64 does not decode to an image".to_string())?;
    decoder
        .set_limits(image_limits())
        .map_err(|_| "image dimensions exceed the maximum allowed size".to_string())?;
    DynamicImage::from_decoder(decoder)
        .map_err(|_| "image_base64 does not decode to an image".to_string())?;
    Ok((data, ext))
}

pub(crate) fn scaled_jpeg(path: &Path, max_px: u32) -> Result<Vec<u8>, String> {
    let mut reader = ImageReader::open(path)
        .map_err(|e| e.to_string())?
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    reader.limits(image_limits());
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    decoder
        .set_limits(image_limits())
        .map_err(|e| e.to_string())?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    image.apply_orientation(orientation);
    let fitted = image.thumbnail(max_px, max_px);
    let rgb = DynamicImage::ImageRgb8(fitted.to_rgb8());
    let mut buf = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut buf, 85);
    encoder.encode_image(&rgb).map_err(|e| e.to_string())?;
    Ok(buf)
}

async fn handle_add_photo(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let kind = match opt_str(args, "kind") {
        Ok(Some(v)) => v,
        Ok(None) => return ToolOutcome::error("kind: Field required"),
        Err(o) => return o,
    };
    let image_base64 = match opt_str(args, "image_base64") {
        Ok(Some(v)) => v,
        Ok(None) => return ToolOutcome::error("image_base64: Field required"),
        Err(o) => return o,
    };
    let decode_input = image_base64;
    let (data, ext) = match tokio::task::spawn_blocking(move || decode_image(&decode_input)).await {
        Ok(Ok(v)) => v,
        Ok(Err(msg)) => return error_value(msg),
        Err(err) => {
            tracing::error!(%err, "photo decode task failed");
            return ToolOutcome::error("image decode failed");
        }
    };
    let parsed_date = match parse_date(args.get("on_date"), Some(today_local()), "on_date") {
        Ok(v) => v.unwrap_or_else(today_local),
        Err(o) => return o,
    };
    let note_raw = match opt_str(args, "note") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let note = note_raw.and_then(|s| {
        let trimmed = s.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    });

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    match kind_problem(&mut conn, state, &kind).await {
        Ok(Some(problem)) => return ToolOutcome::Value(problem),
        Ok(None) => {}
        Err(o) => return o,
    }

    let file_key = format!("uploads/{}{}", Uuid::new_v4().simple(), ext);
    let dir = vitals_media::static_dir_from_env();
    let saved = save_photo(
        &mut conn,
        &dir,
        &file_key,
        &kind,
        parsed_date,
        note.as_deref(),
        &data,
    )
    .await;
    drop(conn);
    match saved {
        Ok(row) => {
            photo_derivatives::derive_async(&file_key, &dir).await;
            ToolOutcome::Value(row)
        }
        Err(err) => core_error_outcome(err),
    }
}

async fn save_photo(
    conn: &mut Conn,
    dir: &Path,
    file_key: &str,
    kind: &str,
    date: jiff::civil::Date,
    note: Option<&str>,
    data: &[u8],
) -> CoreResult<Value> {
    let path = vitals_media::resolve_upload_path(dir, file_key)
        .map_err(|e| CoreError::Internal(e.to_string()))?;
    conn.begin().await?;
    let inserted = if kind == "face" {
        skincare_service::add_photo(conn, date, file_key, note)
            .await
            .map(|row| serialize_skincare_photo(&row))
    } else {
        weight_service::add_progress_photo(conn, date, file_key, note)
            .await
            .map(|row| serialize_progress_photo(&row))
    };
    let row = match inserted {
        Ok(row) => row,
        Err(err) => {
            let _ = conn.rollback().await;
            return Err(err);
        }
    };
    if let Err(err) = write_upload(&path, data).await {
        let _ = conn.rollback().await;
        let _ = tokio::fs::remove_file(path).await;
        return Err(CoreError::Internal(err));
    }
    if let Err(err) = conn.commit().await {
        // A dropped connection can also mean a lost COMMIT acknowledgement.
        // Only remove the original if we can prove it has no owner.
        let _ = conn.rollback().await;
        let table = if kind == "face" {
            "skincare_photos"
        } else {
            "progress_photos"
        };
        let owner = conn
            .query_one(
                &format!("SELECT id FROM {table} WHERE file_key = ?"),
                vec![file_key.into()],
            )
            .await;
        if matches!(owner, Ok(None)) {
            let _ = tokio::fs::remove_file(path).await;
        }
        return Err(err);
    }
    Ok(row)
}

async fn list_photos_values(
    kind: &str,
    start: Option<jiff::civil::Date>,
    end: Option<jiff::civil::Date>,
    limit: i64,
    state: &Arc<AppState>,
) -> Result<Vec<Value>, ToolOutcome> {
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return Err(core_error_outcome(e)),
    };
    if !PHOTO_KINDS.contains(&kind) {
        return Err(error_value(format!(
            "kind must be one of {}",
            PHOTO_KINDS.join(", ")
        )));
    }
    if kind == "face" && !module_enabled(&mut conn, state, "skincare").await? {
        return Err(error_value("module 'skincare' is disabled"));
    }
    let clamped = limit as usize;
    if kind == "face" {
        let mut photos = match skincare_service::list_photos(&mut conn).await {
            Ok(v) => v,
            Err(e) => return Err(core_error_outcome(e)),
        };
        photos.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| b.id.cmp(&a.id)));
        Ok(photos
            .into_iter()
            .filter(|p| start.map(|s| p.date >= s).unwrap_or(true))
            .filter(|p| end.map(|e| p.date <= e).unwrap_or(true))
            .take(clamped)
            .map(|p| serialize_skincare_photo(&p))
            .collect())
    } else {
        let mut photos = match weight_service::list_progress_photos(&mut conn).await {
            Ok(v) => v,
            Err(e) => return Err(core_error_outcome(e)),
        };
        // MCP list_photos orders both galleries by date DESC, id DESC (the
        // weight REST service intentionally keeps its own date-only order).
        photos.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| b.id.cmp(&a.id)));
        Ok(photos
            .into_iter()
            .filter(|p| start.map(|s| p.date >= s).unwrap_or(true))
            .filter(|p| end.map(|e| p.date <= e).unwrap_or(true))
            .take(clamped)
            .map(|p| serialize_progress_photo(&p))
            .collect())
    }
}

async fn get_photo_outcome(
    kind: &str,
    photo_id: i64,
    max_px: i64,
    state: &Arc<AppState>,
) -> ToolOutcome {
    let clamped_px = max_px.clamp(256, 2048) as u32;
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    match kind_problem(&mut conn, state, kind).await {
        Ok(Some(problem)) => return ToolOutcome::Value(problem),
        Ok(None) => {}
        Err(o) => return o,
    }

    let (meta, file_key) = {
        use vitals_core::db::DbRowHelpers;
        let table = if kind == "face" {
            "skincare_photos"
        } else {
            "progress_photos"
        };
        let row = match conn
            .query_one(
                &format!("SELECT * FROM {table} WHERE id = ?"),
                vec![photo_id.into()],
            )
            .await
        {
            Ok(Some(r)) => r,
            Ok(None) => return error_value(format!("{kind} photo {photo_id} not found")),
            Err(e) => return core_error_outcome(e),
        };
        let id = row.int("id").unwrap_or(photo_id);
        let Some(date) = row.date("date") else {
            return core_error_outcome(CoreError::Internal(format!(
                "{table} {photo_id} missing date"
            )));
        };
        let source = row.opt_str("source").unwrap_or_default();
        let file_key = row.opt_str("file_key").unwrap_or_default();
        let note = row.opt_str("note");
        let mut out = Map::new();
        out.insert("id".into(), json!(id));
        out.insert("date".into(), json!(date.strftime("%Y-%m-%d").to_string()));
        out.insert("source".into(), json!(source));
        out.insert("file_key".into(), json!(file_key));
        if let Some(n) = note {
            out.insert("note".into(), json!(n));
        }
        photo_urls_into(&mut out, &file_key);
        (Value::Object(out), file_key)
    };
    drop(conn);

    let path = vitals_media::resolve_upload_path(&vitals_media::static_dir_from_env(), &file_key);
    let mut meta = match meta {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let Some(path) = path
        .ok()
        .filter(|p| p.is_file() && file_key.starts_with("uploads/"))
    else {
        meta.insert("error".into(), json!("the file is missing on disk"));
        return ToolOutcome::Value(Value::Object(meta));
    };
    let rendered = tokio::task::spawn_blocking(move || scaled_jpeg(&path, clamped_px)).await;
    let data = match rendered {
        Ok(Ok(data)) => data,
        Ok(Err(e)) => {
            tracing::warn!("mcp: cannot render photo {file_key}: {e}");
            meta.insert(
                "error".into(),
                json!("this file can't be rendered here (unsupported or damaged image)"),
            );
            return ToolOutcome::Value(Value::Object(meta));
        }
        Err(e) => {
            tracing::warn!("mcp: cannot render photo {file_key}: {e}");
            meta.insert(
                "error".into(),
                json!("this file can't be rendered here (unsupported or damaged image)"),
            );
            return ToolOutcome::Value(Value::Object(meta));
        }
    };
    let meta_value = Value::Object(meta);
    let text = serde_json::to_string(&meta_value).unwrap_or_else(|_| "{}".to_string());
    let encoded = base64::engine::general_purpose::STANDARD.encode(&data);
    ToolOutcome::Blocks(vec![
        json!({"type": "text", "text": text}),
        json!({"type": "image", "data": encoded, "mimeType": "image/jpeg"}),
    ])
}

async fn handle_get_photos(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let kind = match opt_str(args, "kind") {
        Ok(Some(v)) => v,
        Ok(None) => return ToolOutcome::error("kind: Field required"),
        Err(o) => return o,
    };
    let photo_id = match opt_i64(args, "photo_id") {
        Ok(v) => v,
        Err(o) => return o,
    };

    if let Some(photo_id) = photo_id {
        let given = build_given(
            args,
            &[
                "kind",
                "photo_id",
                "max_px",
                "start_date",
                "end_date",
                "limit",
            ],
        );
        if let Err(o) = check_route(
            "get_photos(photo_id)",
            &given,
            &["kind", "photo_id", "max_px"],
            &["kind", "photo_id"],
        ) {
            return o;
        }
        let max_px = match opt_i64(args, "max_px") {
            Ok(Some(v)) => v,
            Ok(None) => 1024,
            Err(o) => return o,
        };
        return get_photo_outcome(&kind, photo_id, max_px, state).await;
    }

    let given = build_given(args, &["kind", "start_date", "end_date", "limit", "max_px"]);
    if let Err(o) = check_route(
        "get_photos",
        &given,
        &["kind", "start_date", "end_date", "limit"],
        &["kind"],
    ) {
        return o;
    }
    let start = match parse_date(args.get("start_date"), None, "start_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let end = match parse_date(args.get("end_date"), None, "end_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let limit = match parse_limit(args.get("limit"), 50, PHOTOS_PER_LIST_MAX) {
        Ok(v) => v,
        Err(o) => return o,
    };
    match list_photos_values(&kind, start, end, limit, state).await {
        Ok(rows) => ToolOutcome::Value(json!({"photos": rows})),
        Err(o) => o,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejected_photo_insert_leaves_no_file() {
        let db = vitals_core::db::Db::connect_memory().await.unwrap();
        let mut conn = db.acquire().await.unwrap();
        // Intentionally missing both tables: even valid files cannot be saved.
        let root = std::env::temp_dir().join(format!("photo-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        for kind in PHOTO_KINDS {
            let result = save_photo(
                &mut conn,
                &root,
                "uploads/test.png",
                kind,
                today_local(),
                None,
                b"test",
            )
            .await;
            assert!(matches!(result, Err(CoreError::Db(_))));
            assert!(!root.join("uploads").exists());
        }
        std::fs::remove_dir(root).unwrap();
    }
}
