//! Smaller copies of an uploaded photo, for the screens that show it.
//!
//! A phone photo is 3–4 MB, and the diaries show it as a tile the size of a
//! fingernail or, opened, at screen size. Each progress or face photo gets two
//! WebP copies next to the original — a tile and a screen view — and the
//! original stays exactly as it came.
//!
//! The copies are derived data: deleting them loses nothing, and [`backfill`]
//! makes any missing ones again. They are named after the original
//! (`uploads/ab12.jpeg` -> `uploads/derived/ab12.jpeg.thumb.webp`), so the name
//! alone leads from one to the other and no column records them.
//!
//! Paths here are `file_key` values — relative to the static directory, which
//! the caller passes in: the core does not know where the web layer keeps its
//! files.
//!
//! Note: the `image` crate's WebP encoder is lossless-only and takes no quality
//! parameter, so [`Variant::quality`] is kept for parity with Python but the
//! encoded copies are lossless WebP. EXIF orientation is read from the decoder
//! and applied to the pixels; the copies carry no EXIF metadata.

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufWriter, Cursor, ErrorKind, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::upload_paths::{resolve_upload_path, validate_relative_key, UploadPathError};
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageReader};
use vitals_core::db::{Conn, DbRowHelpers};
use vitals_core::CoreResult;

pub const DERIVED_DIR: &str = "derived";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Variant {
    pub name: &'static str,
    /// The longer side, in pixels; a smaller photo is never scaled up.
    pub size: u32,
    pub quality: u8,
}

/// A tile is 96×124 CSS px: 480 covers it on a 3x phone screen. The opened
/// photo is at most 760 CSS px wide, so 1600 stays sharp at 2x.
pub const THUMB: Variant = Variant {
    name: "thumb",
    size: 480,
    quality: 76,
};
pub const SCREEN: Variant = Variant {
    name: "screen",
    size: 1600,
    quality: 82,
};
pub const VARIANTS: &[Variant] = &[THUMB, SCREEN];

fn posix_split(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(idx) => {
            let i = idx + 1;
            let head = &path[..i];
            let tail = &path[i..];
            let head = if !head.is_empty() && !head.chars().all(|c| c == '/') {
                head.trim_end_matches('/')
            } else {
                head
            };
            (head, tail)
        }
        None => ("", path),
    }
}

fn posix_join(parts: &[&str]) -> String {
    let mut out = String::new();
    for part in parts {
        if part.starts_with('/') {
            out = (*part).to_string();
        } else if out.is_empty() || out.ends_with('/') {
            out.push_str(part);
        } else {
            out.push('/');
            out.push_str(part);
        }
    }
    out
}

fn posix_basename(path: &str) -> &str {
    posix_split(path).1
}

fn posix_dirname(path: &str) -> &str {
    let (head, _) = posix_split(path);
    if head.is_empty() {
        return "";
    }
    let trimmed = head.trim_end_matches('/');
    if trimmed.is_empty() {
        "/"
    } else {
        trimmed
    }
}

/// The derived copy key for a photo: `uploads/ab12.jpeg` + thumb ->
/// `uploads/derived/ab12.jpeg.thumb.webp`.
pub fn derived_key(file_key: &str, variant: impl Borrow<Variant>) -> String {
    let variant = variant.borrow();
    let (folder, name) = posix_split(file_key);
    let derived_name = format!("{name}.{}.webp", variant.name);
    posix_join(&[folder, DERIVED_DIR, &derived_name])
}

/// The derived copy key for a 1-indexed document page:
/// `records/abc.pdf` + page 1 + `SCREEN` -> `records/derived/abc.pdf.p1.screen.webp`.
pub fn page_derived_key(file_key: &str, page: usize, variant: impl Borrow<Variant>) -> String {
    let variant = variant.borrow();
    let (folder, name) = posix_split(file_key);
    let derived_name = format!("{name}.p{page}.{}.webp", variant.name);
    posix_join(&[folder, DERIVED_DIR, &derived_name])
}

enum DerivedKind<'a> {
    Image {
        folder: &'a str,
        original_name: &'a str,
    },
    Page,
}

fn parse_derived(key: &str) -> Option<DerivedKind<'_>> {
    let (folder, name) = posix_split(key);
    if posix_basename(folder) != DERIVED_DIR {
        return None;
    }
    for variant in VARIANTS {
        let suffix = format!(".{}.webp", variant.name);
        if name.ends_with(&suffix) && name.len() > suffix.len() {
            let stem = &name[..name.len() - suffix.len()];
            if let Some((base, page_str)) = stem.rsplit_once(".p") {
                if !page_str.is_empty() && page_str.bytes().all(|b| b.is_ascii_digit()) {
                    if !base.is_empty()
                        && !page_str.starts_with('0')
                        && page_str.parse::<usize>().is_ok_and(|n| n >= 1)
                    {
                        return Some(DerivedKind::Page);
                    }
                    // Reject malformed `.p0`, `.p01`, or missing base like `.p1.screen.webp`.
                    return None;
                }
            }
            return Some(DerivedKind::Image {
                folder,
                original_name: stem,
            });
        }
    }
    None
}

/// The photo a derived copy was made from, or `None` when `key` is not a photo
/// copy (including `.p<N>.` PDF page previews, which must never fall back to
/// serving the raw PDF inline).
pub fn original_key(key: &str) -> Option<String> {
    match parse_derived(key) {
        Some(DerivedKind::Image {
            folder,
            original_name,
        }) => Some(posix_join(&[posix_dirname(folder), original_name])),
        Some(DerivedKind::Page) | None => None,
    }
}

/// True when `key` names a derived WebP copy — either a photo variant
/// (`*.thumb.webp`, `*.screen.webp`) or a document page preview
/// (`*.p<N>.thumb.webp`, `*.p<N>.screen.webp`) in root or nested folders.
pub fn is_derived(key: &str) -> bool {
    parse_derived(key).is_some()
}

fn normalize_upload_key(file_key: &str) -> &str {
    let mut key = file_key.trim_start_matches('/');
    while let Some(rest) = key.strip_prefix("uploads/") {
        key = rest;
    }
    key
}

/// Preview `/static/uploads/<derived_key>` URLs for an uploaded image or PDF.
///
/// Leading `uploads/` prefixes are stripped so URLs never duplicate
/// `/static/uploads/uploads/`. For PDFs with `page_count == 0`, returns empty.
pub fn preview_urls_for_file(file_key: &str, is_pdf: bool, page_count: usize) -> Vec<String> {
    let normalized = normalize_upload_key(file_key);
    if normalized.is_empty() {
        return Vec::new();
    }
    if is_pdf {
        if page_count == 0 {
            return Vec::new();
        }
        return (1..=page_count)
            .map(|page| {
                format!(
                    "/static/uploads/{}",
                    page_derived_key(normalized, page, SCREEN)
                )
            })
            .collect();
    }
    vec![format!(
        "/static/uploads/{}",
        derived_key(normalized, SCREEN)
    )]
}

/// Thumbnail `/static/uploads/<derived_key>` URL for an uploaded image or PDF.
///
/// Leading `uploads/` prefixes are stripped so URLs never duplicate
/// `/static/uploads/uploads/`. For PDFs with `page_count == 0`, returns `None`.
pub fn thumb_url_for_file(file_key: &str, is_pdf: bool, page_count: usize) -> Option<String> {
    let normalized = normalize_upload_key(file_key);
    if normalized.is_empty() {
        return None;
    }
    if is_pdf {
        if page_count == 0 {
            return None;
        }
        return Some(format!(
            "/static/uploads/{}",
            page_derived_key(normalized, 1, THUMB)
        ));
    }
    Some(format!(
        "/static/uploads/{}",
        derived_key(normalized, THUMB)
    ))
}

/// Authenticated download URL for an uploaded original under `/static/uploads/`.
pub fn download_url_for_file(file_key: &str) -> String {
    format!("/static/uploads/{}", normalize_upload_key(file_key))
}

/// The original's URL and its two copies'. A copy not made yet is still a valid
/// URL: the server answers it with the original until it exists.
pub fn photo_urls(file_key: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    out.insert("url".to_string(), format!("/static/{file_key}"));
    out.insert(
        "thumb_url".to_string(),
        format!("/static/{}", derived_key(file_key, THUMB)),
    );
    out.insert(
        "screen_url".to_string(),
        format!("/static/{}", derived_key(file_key, SCREEN)),
    );
    out
}

fn fit(size: (u32, u32), longest: u32) -> (u32, u32) {
    let (w, h) = size;
    let max_side = w.max(h).max(1) as f64;
    let scale = (f64::from(longest.max(1)) / max_side).min(1.0);
    let tw = ((f64::from(w) * scale).round_ties_even() as i64).max(1) as u32;
    let th = ((f64::from(h) * scale).round_ties_even() as i64).max(1) as u32;
    (tw, th)
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write a WebP copy beside the target and rename it into place: a reader
/// never sees half a file. `quality` is kept in the signature for parity; the
/// `image` WebP encoder is lossless and ignores it.
fn write_webp(path: &Path, image: &DynamicImage, _quality: u8) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "target has no parent directory".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("image.webp");

    for _ in 0..16 {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{file_name}.{}.{n}.part", std::process::id()));
        let file = match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create temp {}: {e}", tmp.display())),
        };

        let result = (|| -> Result<(), String> {
            let mut writer = BufWriter::new(file);
            let encoded = match image {
                DynamicImage::ImageRgb8(rgb) => {
                    image::codecs::webp::WebPEncoder::new_lossless(&mut writer).write_image(
                        rgb.as_raw(),
                        rgb.width(),
                        rgb.height(),
                        image::ExtendedColorType::Rgb8,
                    )
                }
                DynamicImage::ImageRgba8(rgba) => {
                    image::codecs::webp::WebPEncoder::new_lossless(&mut writer).write_image(
                        rgba.as_raw(),
                        rgba.width(),
                        rgba.height(),
                        image::ExtendedColorType::Rgba8,
                    )
                }
                other => {
                    let rgb = other.to_rgb8();
                    image::codecs::webp::WebPEncoder::new_lossless(&mut writer).write_image(
                        rgb.as_raw(),
                        rgb.width(),
                        rgb.height(),
                        image::ExtendedColorType::Rgb8,
                    )
                }
            };
            encoded.map_err(|e| format!("encode {}: {e}", path.display()))?;
            writer
                .flush()
                .map_err(|e| format!("flush {}: {e}", path.display()))?;
            drop(writer);
            fs::rename(&tmp, path)
                .map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), path.display()))?;
            Ok(())
        })();

        if let Err(e) = result {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        return Ok(());
    }
    Err(format!(
        "could not allocate a temp file for {}",
        path.display()
    ))
}

const MAX_IMAGE_WIDTH: u32 = 12_000;
const MAX_IMAGE_HEIGHT: u32 = 12_000;
const MAX_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;

fn decode_image_reader<R: BufRead + Seek>(
    mut reader: ImageReader<R>,
) -> Result<DynamicImage, String> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_WIDTH);
    limits.max_image_height = Some(MAX_IMAGE_HEIGHT);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    let reader = reader
        .with_guessed_format()
        .map_err(|e| format!("guess format: {e}"))?;
    let mut decoder = reader.into_decoder().map_err(|e| format!("decoder: {e}"))?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(|e| format!("decode: {e}"))?;
    // Bake the camera's EXIF rotation into the pixels; copies carry no EXIF.
    image.apply_orientation(orientation);
    let has_alpha = image.color().has_alpha();
    Ok(if has_alpha {
        DynamicImage::ImageRgba8(image.into_rgba8())
    } else {
        DynamicImage::ImageRgb8(image.into_rgb8())
    })
}

fn derive_inner(file_key: &str, static_dir: &Path) -> Result<(), String> {
    let source = resolve_upload_path(static_dir, file_key).map_err(|e| e.to_string())?;
    let reader =
        ImageReader::open(&source).map_err(|e| format!("open {}: {e}", source.display()))?;
    let mut image = decode_image_reader(reader)?;

    let mut variants: Vec<Variant> = VARIANTS.to_vec();
    variants.sort_by_key(|a| std::cmp::Reverse(a.size));
    for variant in variants {
        let target = fit((image.width(), image.height()), variant.size);
        if target != (image.width(), image.height()) {
            image = image.resize_exact(target.0, target.1, FilterType::Lanczos3);
        }
        let derived = derived_key(file_key, variant);
        let path = resolve_upload_path(static_dir, &derived).map_err(|e| e.to_string())?;
        write_webp(&path, &image, variant.quality)?;
    }
    Ok(())
}

/// Encode rendered PNG pages of a PDF as WebP previews under `uploads_root`.
///
/// Writes a `SCREEN` (1600px max) WebP for each page at
/// `page_derived_key(file_key, page, SCREEN)` and a page-1 `THUMB` (480px max)
/// WebP at `page_derived_key(file_key, 1, THUMB)`. Returns the number of
/// rendered pages written.
pub fn write_pdf_page_previews(
    file_key: &str,
    pages_png: &[Vec<u8>],
    uploads_root: &Path,
) -> Result<usize, UploadPathError> {
    let _ = resolve_upload_path(uploads_root, file_key)?;
    if pages_png.is_empty() {
        return Ok(0);
    }

    let mut written: Vec<PathBuf> = Vec::with_capacity(pages_png.len() + 1);
    let result = (|| -> Result<usize, UploadPathError> {
        for (idx, png_bytes) in pages_png.iter().enumerate() {
            let page = idx + 1;
            let image =
                decode_image_reader(ImageReader::new(Cursor::new(png_bytes))).map_err(|e| {
                    UploadPathError::Io(format!("decode page {page} for {file_key}: {e}"))
                })?;

            let screen_target = fit((image.width(), image.height()), SCREEN.size);
            let screen_image = if screen_target != (image.width(), image.height()) {
                image.resize_exact(screen_target.0, screen_target.1, FilterType::Lanczos3)
            } else {
                image
            };
            let screen_key = page_derived_key(file_key, page, SCREEN);
            let screen_path = resolve_upload_path(uploads_root, &screen_key)?;
            write_webp(&screen_path, &screen_image, SCREEN.quality).map_err(UploadPathError::Io)?;
            written.push(screen_path);

            if page == 1 {
                let thumb_target = fit((screen_image.width(), screen_image.height()), THUMB.size);
                let thumb_image = if thumb_target != (screen_image.width(), screen_image.height()) {
                    screen_image.resize_exact(thumb_target.0, thumb_target.1, FilterType::Lanczos3)
                } else {
                    screen_image
                };
                let thumb_key = page_derived_key(file_key, 1, THUMB);
                let thumb_path = resolve_upload_path(uploads_root, &thumb_key)?;
                write_webp(&thumb_path, &thumb_image, THUMB.quality)
                    .map_err(UploadPathError::Io)?;
                written.push(thumb_path);
            }
        }
        Ok(pages_png.len())
    })();

    if result.is_err() {
        for path in written {
            let _ = fs::remove_file(path);
        }
    }
    result
}

/// Async wrapper around [`write_pdf_page_previews`] running image decode/encode
/// work on a blocking thread.
pub async fn write_pdf_page_previews_async(
    file_key: &str,
    pages_png: Vec<Vec<u8>>,
    uploads_root: &Path,
) -> Result<usize, UploadPathError> {
    let key = file_key.to_string();
    let root = uploads_root.to_path_buf();
    tokio::task::spawn_blocking(move || write_pdf_page_previews(&key, &pages_png, &root))
        .await
        .map_err(|e| UploadPathError::Io(format!("pdf preview task failed: {e}")))?
}

/// Write both copies of a photo. `false` when the original cannot be read as an
/// image (unknown format, damaged file) — the original is kept either way and
/// screens fall back to it.
///
/// Blocking (decoding and encoding take time): callers on an async task should
/// use [`derive_async`].
pub fn derive(file_key: &str, static_dir: &Path) -> bool {
    match derive_inner(file_key, static_dir) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("could not make the photo copies for {file_key}: {e}");
            false
        }
    }
}

/// Async wrapper around [`derive`] running the CPU work on a blocking thread.
pub async fn derive_async(file_key: &str, static_dir: &Path) -> bool {
    let key = file_key.to_string();
    let dir = static_dir.to_path_buf();
    match tokio::task::spawn_blocking(move || derive(&key, &dir)).await {
        Ok(ok) => ok,
        Err(e) => {
            tracing::warn!("photo derive task failed for {file_key}: {e}");
            false
        }
    }
}

/// Python-named alias for [`derive`] (note the argument order: `static_dir`
/// first, like the Python function).
pub fn make_derivatives(static_dir: &Path, file_key: &str) -> bool {
    derive(file_key, static_dir)
}

/// Remove both copies of a photo; missing files are ignored. The original is
/// left untouched. Paths outside the uploads root are refused.
pub fn remove_derivatives(file_key: &str, static_dir: &Path) {
    for variant in VARIANTS {
        let derived = derived_key(file_key, *variant);
        let path = match resolve_upload_path(static_dir, &derived) {
            Ok(path) => path,
            Err(e) => {
                tracing::warn!("refusing to remove derivative for {file_key}: {e}");
                continue;
            }
        };
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!("could not remove {}: {e}", path.display());
            }
        }
    }
}

fn remove_file_ignoring_not_found(path: &Path) -> Result<(), UploadPathError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(UploadPathError::Io(format!(
            "remove {}: {e}",
            path.display()
        ))),
    }
}

/// Remove an uploaded original and its derivatives, refusing any `file_key`
/// that escapes `static_dir` (or contains a symlink).
pub fn remove_upload_and_derivatives(
    file_key: &str,
    static_dir: &Path,
) -> Result<(), UploadPathError> {
    let path = resolve_upload_path(static_dir, file_key)?;
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            tracing::warn!("could not remove {}: {e}", path.display());
        }
    }
    remove_derivatives(file_key, static_dir);
    Ok(())
}

/// Safely delete an uploaded file under `uploads_root` together with its image
/// derivatives (`THUMB`, `SCREEN`) and PDF page derivatives (`1..=page_count`
/// `SCREEN` plus page 1 `THUMB`), ignoring `NotFound`.
pub fn delete_file_and_derivatives(
    uploads_root: &Path,
    file_key: &str,
    page_count: usize,
) -> Result<(), UploadPathError> {
    let _ = validate_relative_key(file_key)?;
    match fs::symlink_metadata(uploads_root) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(UploadPathError::Io(format!(
                "{}: {e}",
                uploads_root.display()
            )))
        }
    }

    let original_path = resolve_upload_path(uploads_root, file_key)?;
    remove_file_ignoring_not_found(&original_path)?;

    for variant in VARIANTS {
        let derived = derived_key(file_key, *variant);
        let path = resolve_upload_path(uploads_root, &derived)?;
        remove_file_ignoring_not_found(&path)?;
    }

    if page_count > 0 {
        let thumb = page_derived_key(file_key, 1, THUMB);
        let thumb_path = resolve_upload_path(uploads_root, &thumb)?;
        remove_file_ignoring_not_found(&thumb_path)?;

        for page in 1..=page_count {
            let screen = page_derived_key(file_key, page, SCREEN);
            let screen_path = resolve_upload_path(uploads_root, &screen)?;
            remove_file_ignoring_not_found(&screen_path)?;
        }
    }

    Ok(())
}

/// Async wrapper around [`delete_file_and_derivatives`] running filesystem
/// removals on a blocking thread.
pub async fn delete_file_and_derivatives_async(
    uploads_root: &Path,
    file_key: &str,
    page_count: usize,
) -> Result<(), UploadPathError> {
    let root = uploads_root.to_path_buf();
    let key = file_key.to_string();
    tokio::task::spawn_blocking(move || delete_file_and_derivatives(&root, &key, page_count))
        .await
        .map_err(|e| UploadPathError::Io(format!("delete upload task failed: {e}")))?
}

fn is_file(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}

/// The photos whose original is on disk but a copy is not.
pub fn missing<I, S>(static_dir: &Path, file_keys: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    for key in file_keys {
        let key = key.as_ref();
        let Ok(source) = resolve_upload_path(static_dir, key) else {
            continue;
        };
        if !is_file(&source) {
            continue;
        }
        let all_copies = VARIANTS.iter().all(|v| {
            resolve_upload_path(static_dir, &derived_key(key, *v))
                .map(|path| is_file(&path))
                .unwrap_or(false)
        });
        if !all_copies {
            out.push(key.to_string());
        }
    }
    out
}

/// Every progress and face photo on record.
pub async fn photo_keys(conn: &mut Conn) -> CoreResult<Vec<String>> {
    let mut keys = Vec::new();
    for table in ["progress_photos", "skincare_photos"] {
        let sql = format!("SELECT file_key FROM {table}");
        let rows = conn.query_all(&sql, vec![]).await?;
        for row in rows {
            if let Some(key) = row.opt_str("file_key") {
                keys.push(key);
            }
        }
    }
    Ok(keys)
}

/// Generate missing derivatives for an already-loaded list of photo keys
/// without holding a database connection during image processing.
pub async fn backfill_keys(keys: Vec<String>, static_dir: &Path) -> usize {
    let dir_for_missing = static_dir.to_path_buf();
    let todo = match tokio::task::spawn_blocking(move || missing(&dir_for_missing, &keys)).await {
        Ok(todo) => todo,
        Err(e) => {
            tracing::warn!("photo copy backfill failed: {e}");
            return 0;
        }
    };
    let mut made = 0;
    for key in &todo {
        if derive_async(key, static_dir).await {
            made += 1;
        }
    }
    if !todo.is_empty() {
        tracing::info!(
            "photo copies: made for {made} of {} photos missing them",
            todo.len()
        );
    }
    made
}

/// Make the copies every recorded photo is missing; returns how many photos got
/// them. Failures are logged, never fatal (a photo that cannot be decoded is
/// retried next time).
pub async fn backfill(conn: &mut Conn, static_dir: &Path) -> usize {
    let keys = match photo_keys(conn).await {
        Ok(keys) => keys,
        Err(e) => {
            tracing::warn!("photo copy backfill failed: {e}");
            return 0;
        }
    };
    backfill_keys(keys, static_dir).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vitals-media-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn traversal_keys_never_read_or_delete_outside_static_dir() {
        let root = temp_dir("root");
        let outside = temp_dir("outside");
        let secret = outside.join("secret.txt");
        fs::write(&secret, b"keep").expect("outside file");
        // A derived-looking path outside the root that a traversal removal
        // could target if it joined `..` unchecked.
        let parent_derived = root.parent().unwrap().join("derived_outside_test");
        let _ = fs::remove_dir_all(&parent_derived);

        assert!(!derive("../outside/secret.txt", &root));
        remove_derivatives("../outside/secret.txt", &root);
        assert!(remove_upload_and_derivatives("../secret.txt", &root).is_err());
        assert!(secret.is_file());

        // Lexical checks reject backslash traversal on every platform.
        assert!(remove_upload_and_derivatives("..\\secret.txt", &root).is_err());
        assert!(missing(&root, ["../outside/secret.txt", "uploads/x.jpg"]).is_empty());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
        let _ = fs::remove_dir_all(&parent_derived);
    }

    #[test]
    fn remove_upload_and_derivatives_still_removes_normal_nested_upload() {
        let root = temp_dir("normal");
        let upload = root.join("uploads/2026/a.jpg");
        fs::create_dir_all(upload.parent().unwrap()).expect("dirs");
        fs::write(&upload, b"img").expect("write upload");
        let thumb = root.join(derived_key("uploads/2026/a.jpg", THUMB));
        fs::create_dir_all(thumb.parent().unwrap()).expect("derived dir");
        fs::write(&thumb, b"thumb").expect("write derived");

        remove_upload_and_derivatives("uploads/2026/a.jpg", &root).expect("remove");
        assert!(!upload.exists());
        assert!(!thumb.exists());
        let _ = fs::remove_dir_all(&root);
    }
}
