//! Static site furniture, guarded uploads and the SPA shell.

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::multipart::{Field, MultipartError};
use axum::extract::{Path, State};
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use std::path::{Component, Path as FsPath, PathBuf};
use std::sync::Arc;
use vitals_runtime::AppState;

use crate::http_util::{empty, html, plain};

pub const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "heic", "heif"];

pub fn static_dir(_state: &AppState) -> PathBuf {
    vitals_media::static_dir_from_env()
}

/// Result of reading a raw or multipart body with a hard byte ceiling.
#[derive(Debug)]
pub enum BodyReadError {
    TooLarge,
    Read(String),
}

impl BodyReadError {
    pub fn is_too_large(&self) -> bool {
        matches!(self, BodyReadError::TooLarge)
    }
}

/// True when a declared `Content-Length` already exceeds `limit`.
pub fn content_length_exceeds(headers: &HeaderMap, limit: usize) -> bool {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .is_some_and(|length| length > limit as u64)
}

/// Stream a request body into memory, aborting as soon as it passes `limit`.
pub async fn read_body_capped(body: Body, limit: usize) -> Result<Bytes, BodyReadError> {
    let mut body = std::pin::pin!(body);
    let mut out: Vec<u8> = Vec::new();
    loop {
        let next = std::future::poll_fn(|cx| HttpBody::poll_frame(body.as_mut(), cx)).await;
        match next {
            None => break,
            Some(Err(err)) => return Err(BodyReadError::Read(err.to_string())),
            Some(Ok(frame)) => {
                if let Ok(chunk) = frame.into_data() {
                    if chunk.len() > limit.saturating_sub(out.len()) {
                        return Err(BodyReadError::TooLarge);
                    }
                    out.extend_from_slice(&chunk);
                }
            }
        }
    }
    Ok(Bytes::from(out))
}

/// Classify a multipart stream error; overall request-size violations become
/// `TooLarge` (413) instead of a generic parse failure.
pub fn classify_multipart_error(err: MultipartError) -> BodyReadError {
    if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
        BodyReadError::TooLarge
    } else {
        BodyReadError::Read(err.body_text())
    }
}

/// Read one multipart field in chunks with a hard byte ceiling.
pub async fn read_field_capped(
    field: &mut Field<'_>,
    limit: usize,
) -> Result<Bytes, BodyReadError> {
    let mut out: Vec<u8> = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(classify_multipart_error)? {
        if chunk.len() > limit.saturating_sub(out.len()) {
            return Err(BodyReadError::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(out))
}

/// Discard a multipart field without buffering it.
pub async fn drain_field(field: &mut Field<'_>) -> Result<(), BodyReadError> {
    while field
        .chunk()
        .await
        .map_err(classify_multipart_error)?
        .is_some()
    {}
    Ok(())
}

pub fn file_ext(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    match name.rsplit_once('.') {
        Some((_, ext)) => format!(".{}", ext.to_ascii_lowercase()),
        None => String::new(),
    }
}

fn has_image_ext(key: &str) -> bool {
    IMAGE_EXTS.contains(&file_ext(key).trim_start_matches('.'))
}

fn is_photo_key(key: &str) -> bool {
    !key.contains('/') && has_image_ext(key)
}

fn detect_mime(path: &FsPath) -> String {
    mime_guess::from_path(path)
        .first_or_octet_stream()
        .essence_str()
        .to_string()
}

fn format_http_date(secs: i64) -> Option<String> {
    jiff::Timestamp::from_second(secs)
        .ok()
        .map(|d| d.strftime("%a, %d %b %Y %H:%M:%S GMT").to_string())
}

async fn serve_file(
    path: &FsPath,
    headers: &HeaderMap,
    extra_cache: Option<&str>,
    force_attachment: bool,
) -> Response {
    let meta = match tokio::fs::metadata(path).await {
        Ok(m) if m.is_file() => m,
        _ => return plain(StatusCode::NOT_FOUND, "Not Found"),
    };
    let modified = meta.modified().ok();
    let mtime_secs = modified
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let size = meta.len();
    let etag = format!("\"{:x}-{:x}\"", size, mtime_secs.unwrap_or(0));

    if let Some(inm) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    {
        if inm.trim() == etag || inm.trim() == "*" {
            let mut resp = empty(StatusCode::NOT_MODIFIED);
            if let Ok(v) = HeaderValue::from_str(&etag) {
                resp.headers_mut().insert(header::ETAG, v);
            }
            return resp;
        }
    }
    let file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(_) => return plain(StatusCode::NOT_FOUND, "Not Found"),
    };
    let mime = detect_mime(path);
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, size.to_string())
        .header(header::ETAG, etag.clone());
    if let Some(secs) = mtime_secs {
        if let Some(s) = format_http_date(secs as i64) {
            builder = builder.header(header::LAST_MODIFIED, s);
        }
    }
    if let Some(cache) = extra_cache {
        builder = builder.header(header::CACHE_CONTROL, cache);
    }
    if force_attachment {
        builder = builder.header(header::CONTENT_DISPOSITION, "attachment");
    }
    builder
        .body(file_body(file))
        .unwrap_or_else(|_| crate::http_util::internal_error("Internal Server Error"))
}

/// A response body that reads `file` in chunks from its current position.
pub(crate) fn file_body(file: tokio::fs::File) -> Body {
    Body::from_stream(futures::stream::try_unfold(file, |mut file| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 64 * 1024];
        let n = file.read(&mut buf).await?;
        if n == 0 {
            Ok::<Option<(Bytes, tokio::fs::File)>, std::io::Error>(None)
        } else {
            buf.truncate(n);
            Ok(Some((Bytes::from(buf), file)))
        }
    }))
}

/// Lexically validate a URL-supplied relative path. Only plain normal path
/// components are allowed: no `.`/`..`, no absolute/root/prefix components, no
/// backslashes (Windows separator), no drive/ADS colons and no NUL bytes.
fn safe_relative(path: &str) -> Option<PathBuf> {
    if path.is_empty() || path.contains('\\') || path.contains('\0') || path.contains(':') {
        return None;
    }
    let parsed = FsPath::new(path);
    let mut out = PathBuf::new();
    for component in parsed.components() {
        match component {
            Component::Normal(part) if !part.is_empty() => out.push(part),
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Resolve `base/rel` and verify the canonical file is inside the canonical
/// base directory (blocks symlinks/junctions and platform path tricks too).
async fn resolve_under(base: &FsPath, rel: &FsPath) -> Option<PathBuf> {
    let base_canon = tokio::fs::canonicalize(base).await.ok()?;
    let candidate = base_canon.join(rel);
    let canon = tokio::fs::canonicalize(&candidate).await.ok()?;
    if !canon.starts_with(&base_canon) {
        return None;
    }
    let meta = tokio::fs::metadata(&canon).await.ok()?;
    if meta.is_file() {
        Some(canon)
    } else {
        None
    }
}

/// `/static/{*path}` public static files.
pub async fn serve_static(
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
    headers: HeaderMap,
) -> Response {
    let base = static_dir(&state);
    let rel = path.trim_start_matches('/');
    let Some(rel_path) = safe_relative(rel) else {
        return plain(StatusCode::NOT_FOUND, "Not Found");
    };
    // Uploaded medical records are never public, regardless of case or
    // encoded-dot tricks; the guarded /static/uploads route claims that tree.
    if rel_path
        .components()
        .next()
        .and_then(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .as_deref()
        == Some("uploads")
    {
        return plain(StatusCode::NOT_FOUND, "Not Found");
    }
    let Some(full) = resolve_under(&base, &rel_path).await else {
        return plain(StatusCode::NOT_FOUND, "Not Found");
    };
    serve_file(&full, &headers, None, false).await
}

/// `/static/uploads/{*key}` - owner's medical records, behind the session guard.
pub async fn serve_upload(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) =
        crate::auth::require_page_auth(&state, &method, &headers, uri.path(), uri.query())
    {
        return resp;
    }
    let base = static_dir(&state).join("uploads");
    serve_upload_from(&base, &key, &headers).await
}

async fn serve_upload_from(base: &FsPath, raw_key: &str, headers: &HeaderMap) -> Response {
    let key = raw_key.trim_start_matches('/');
    if vitals_media::validate_relative_key(key).is_err() {
        return plain(StatusCode::NOT_FOUND, "Not Found");
    }
    if let Some(full) = resolve_upload_file(base, key).await {
        // Derived WebP previews (root `derived/...` or nested `records/derived/...`,
        // `labs/derived/...`) and root-level photos serve inline with private
        // immutable caching. Raw originals inside subdirectories (especially PDFs
        // and untrusted uploads) always download as attachments with `no-store`.
        let serve_inline = vitals_media::photo_derivatives::is_derived(key) || is_photo_key(key);
        let cache = if serve_inline {
            "private, max-age=31536000, immutable"
        } else {
            "private, no-store"
        };
        return serve_file(&full, headers, Some(cache), !serve_inline).await;
    }
    if let Some(orig) = vitals_media::photo_derivatives::original_key(key) {
        // Only raster image originals may act as a fallback when a derived copy
        // is not yet on disk; PDFs and non-image uploads never fall back.
        if has_image_ext(&orig) {
            if let Some(full) = resolve_upload_file(base, &orig).await {
                let serve_inline = is_photo_key(&orig);
                return serve_file(&full, headers, Some("private, no-store"), !serve_inline).await;
            }
        }
    }
    plain(StatusCode::NOT_FOUND, "Not Found")
}

async fn resolve_upload_file(base: &FsPath, key: &str) -> Option<PathBuf> {
    let base = base.to_path_buf();
    let key = key.to_string();
    tokio::task::spawn_blocking(move || {
        let path = vitals_media::resolve_upload_path(&base, &key).ok()?;
        if std::fs::metadata(&path).ok()?.is_file() {
            Some(path)
        } else {
            None
        }
    })
    .await
    .ok()?
}

pub fn spa_index_path(state: &AppState) -> PathBuf {
    static_dir(state).join("app").join("index.html")
}

pub async fn serve_spa_shell(state: &AppState) -> Response {
    let p = spa_index_path(state);
    match tokio::fs::read_to_string(&p).await {
        Ok(body) => {
            let mut resp = html(StatusCode::OK, body);
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            resp
        }
        Err(_) => plain(StatusCode::SERVICE_UNAVAILABLE, "frontend not built"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn read_body_capped_enforces_limit_without_content_length() {
        let ok = read_body_capped(Body::from("hello"), 10)
            .await
            .expect("small");
        assert_eq!(&ok[..], b"hello");
        let err = read_body_capped(Body::from(vec![b'x'; 11]), 10)
            .await
            .unwrap_err();
        assert!(err.is_too_large());
    }

    #[test]
    fn content_length_check_parses_header() {
        let mut headers = HeaderMap::new();
        assert!(!content_length_exceeds(&headers, 10));
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("11"));
        assert!(content_length_exceeds(&headers, 10));
        assert!(!content_length_exceeds(&headers, 11));
    }

    #[test]
    fn http_date_matches_rfc_7231_gmt_format() {
        assert_eq!(
            format_http_date(0).as_deref(),
            Some("Thu, 01 Jan 1970 00:00:00 GMT")
        );
        // 2026-03-29 02:30:05 UTC (Sunday, single-digit hour/second, zero-padded day).
        assert_eq!(
            format_http_date(1_774_751_405).as_deref(),
            Some("Sun, 29 Mar 2026 02:30:05 GMT")
        );
        // 2026-10-05 14:07:09 UTC (single-digit day must be 05, not 5).
        assert_eq!(
            format_http_date(1_791_209_229).as_deref(),
            Some("Mon, 05 Oct 2026 14:07:09 GMT")
        );
    }

    fn tiny_png_bytes() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(32, 24, image::Rgb([12, 120, 210]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .expect("encode tiny png");
        buf.into_inner()
    }

    fn header_value(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    }

    #[tokio::test]
    async fn serve_upload_from_serves_derived_previews_inline_and_nested_originals_as_attachments()
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let uploads = tmp.path().join("uploads");
        std::fs::create_dir_all(uploads.join("records")).unwrap();
        std::fs::create_dir_all(uploads.join("labs")).unwrap();
        std::fs::write(tmp.path().join("secret.txt"), b"outside").unwrap();

        // Write a real nested PDF + its WebP previews, a lab PDF + previews,
        // a nested raw image + its derived WebP, and a root-level photo.
        std::fs::write(uploads.join("records/doc.pdf"), b"%PDF-1.4 record").unwrap();
        vitals_media::write_pdf_page_previews(
            "records/doc.pdf",
            &[tiny_png_bytes(), tiny_png_bytes()],
            &uploads,
        )
        .expect("record pdf previews");

        std::fs::write(uploads.join("labs/panel.pdf"), b"%PDF-1.4 lab").unwrap();
        vitals_media::write_pdf_page_previews("labs/panel.pdf", &[tiny_png_bytes()], &uploads)
            .expect("lab pdf previews");

        std::fs::write(uploads.join("records/scan.png"), tiny_png_bytes()).unwrap();
        assert!(vitals_media::derive("records/scan.png", &uploads));

        std::fs::write(
            uploads.join("records/note.html"),
            b"<script>alert(1)</script>",
        )
        .unwrap();
        std::fs::write(uploads.join("root_photo.png"), tiny_png_bytes()).unwrap();

        let empty_headers = HeaderMap::new();

        // Derived PDF page previews (records + labs) serve inline with immutable private cache.
        for derived_key in [
            "records/derived/doc.pdf.p1.screen.webp",
            "records/derived/doc.pdf.p2.screen.webp",
            "records/derived/doc.pdf.p1.thumb.webp",
            "labs/derived/panel.pdf.p1.screen.webp",
            "labs/derived/panel.pdf.p1.thumb.webp",
            "records/derived/scan.png.screen.webp",
            "records/derived/scan.png.thumb.webp",
        ] {
            let resp = serve_upload_from(&uploads, derived_key, &empty_headers).await;
            assert_eq!(resp.status(), StatusCode::OK, "{derived_key}");
            assert_eq!(
                header_value(resp.headers(), header::CONTENT_TYPE).as_deref(),
                Some("image/webp"),
                "{derived_key}"
            );
            assert_eq!(
                header_value(resp.headers(), header::CONTENT_DISPOSITION),
                None,
                "derived preview must serve inline: {derived_key}"
            );
            assert_eq!(
                header_value(resp.headers(), header::CACHE_CONTROL).as_deref(),
                Some("private, max-age=31536000, immutable"),
                "{derived_key}"
            );
        }

        // Raw nested originals (PDFs, images, HTML) MUST keep Content-Disposition: attachment + no-store.
        for raw_key in [
            "records/doc.pdf",
            "labs/panel.pdf",
            "records/scan.png",
            "records/note.html",
        ] {
            let resp = serve_upload_from(&uploads, raw_key, &empty_headers).await;
            assert_eq!(resp.status(), StatusCode::OK, "{raw_key}");
            assert_eq!(
                header_value(resp.headers(), header::CONTENT_DISPOSITION).as_deref(),
                Some("attachment"),
                "nested raw upload must force attachment: {raw_key}"
            );
            assert_eq!(
                header_value(resp.headers(), header::CACHE_CONTROL).as_deref(),
                Some("private, no-store"),
                "{raw_key}"
            );
        }

        // Missing PDF page preview or forged non-page PDF derivative NEVER falls back to raw PDF.
        for missing_pdf_preview in [
            "records/derived/doc.pdf.p9.screen.webp",
            "records/derived/doc.pdf.screen.webp",
            "labs/derived/panel.pdf.p2.thumb.webp",
            "labs/derived/panel.pdf.thumb.webp",
        ] {
            let resp = serve_upload_from(&uploads, missing_pdf_preview, &empty_headers).await;
            assert_eq!(
                resp.status(),
                StatusCode::NOT_FOUND,
                "{missing_pdf_preview}"
            );
        }

        // Existing root photo keys stay backward-compatible (inline + fallback when copy missing).
        let resp = serve_upload_from(&uploads, "root_photo.png", &empty_headers).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            header_value(resp.headers(), header::CONTENT_DISPOSITION),
            None
        );
        assert_eq!(
            header_value(resp.headers(), header::CACHE_CONTROL).as_deref(),
            Some("private, max-age=31536000, immutable")
        );

        let fallback = serve_upload_from(
            &uploads,
            "derived/root_photo.png.thumb.webp",
            &empty_headers,
        )
        .await;
        assert_eq!(fallback.status(), StatusCode::OK);
        assert_eq!(
            header_value(fallback.headers(), header::CONTENT_DISPOSITION),
            None
        );
        assert_eq!(
            header_value(fallback.headers(), header::CACHE_CONTROL).as_deref(),
            Some("private, no-store")
        );

        // Path traversal is rejected with 404.
        for traversal in [
            "../secret.txt",
            "records/../../secret.txt",
            "records/derived/../../../secret.txt",
            "..\\secret.txt",
            "records/derived/..\\doc.pdf",
            "C:/Windows/win.ini",
            "",
        ] {
            let resp = serve_upload_from(&uploads, traversal, &empty_headers).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{traversal}");
        }
    }

    struct CleanupFiles(Vec<PathBuf>);
    impl Drop for CleanupFiles {
        fn drop(&mut self) {
            for path in &self.0 {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    #[tokio::test]
    async fn serve_upload_route_enforces_auth_headers_and_csp_on_nested_previews() {
        let state = crate::test_support::test_state().await;
        let app = crate::build_app(state.clone());
        let cookie = crate::test_support::session_cookie(&state);

        let uploads = static_dir(&state).join("uploads");
        std::fs::create_dir_all(uploads.join("records")).unwrap();

        let id = uuid::Uuid::new_v4().simple().to_string();
        let pdf_key = format!("records/test-preview-{id}.pdf");
        let pdf_path = uploads.join(&pdf_key);
        std::fs::write(&pdf_path, b"%PDF-1.4 test").unwrap();
        let screen_key = vitals_media::page_derived_key(&pdf_key, 1, vitals_media::SCREEN);
        let thumb_key = vitals_media::page_derived_key(&pdf_key, 1, vitals_media::THUMB);
        let _cleanup = CleanupFiles(vec![
            pdf_path.clone(),
            uploads.join(&screen_key),
            uploads.join(&thumb_key),
        ]);

        vitals_media::write_pdf_page_previews(&pdf_key, &[tiny_png_bytes()], &uploads)
            .expect("write preview");

        let screen_url = format!("/static/uploads/{screen_key}");
        let raw_url = format!("/static/uploads/{pdf_key}");

        // Unauthenticated requests are blocked.
        let (status, _, _) =
            crate::test_support::send(&app, axum::http::Method::GET, &screen_url, None, &[]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Authenticated derived preview serves inline with security headers preserved.
        let (status, headers, _) = crate::test_support::send(
            &app,
            axum::http::Method::GET,
            &screen_url,
            None,
            &[("cookie", cookie.as_str())],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            header_value(&headers, header::CONTENT_TYPE).as_deref(),
            Some("image/webp")
        );
        assert_eq!(header_value(&headers, header::CONTENT_DISPOSITION), None);
        assert_eq!(
            header_value(&headers, header::CACHE_CONTROL).as_deref(),
            Some("private, max-age=31536000, immutable")
        );
        assert_eq!(
            headers.get("x-frame-options").and_then(|v| v.to_str().ok()),
            Some("DENY")
        );
        assert_eq!(
            headers
                .get("content-security-policy")
                .and_then(|v| v.to_str().ok()),
            Some(crate::middleware::CSP)
        );
        assert_eq!(
            headers
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );

        // Authenticated raw PDF keeps attachment + no-store + strict CSP/X-Frame-Options.
        let (status, headers, _) = crate::test_support::send(
            &app,
            axum::http::Method::GET,
            &raw_url,
            None,
            &[("cookie", cookie.as_str())],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            header_value(&headers, header::CONTENT_DISPOSITION).as_deref(),
            Some("attachment")
        );
        assert_eq!(
            header_value(&headers, header::CACHE_CONTROL).as_deref(),
            Some("private, no-store")
        );
        assert_eq!(
            headers.get("x-frame-options").and_then(|v| v.to_str().ok()),
            Some("DENY")
        );

        // Path traversal through route is rejected.
        let (status, _, _) = crate::test_support::send(
            &app,
            axum::http::Method::GET,
            "/static/uploads/records/derived/..%2F..%2F..%2Fserver.css",
            None,
            &[("cookie", cookie.as_str())],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
