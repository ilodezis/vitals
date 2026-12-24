//! Vision extraction helpers shared by document parsers.
//!
//! Images are encoded as base64 `data:` URLs. PDFs are rasterised page-by-page
//! at 150 dpi with `pdftoppm` (poppler-utils, shipped in the runtime image)
//! and the resulting PNGs are encoded as `data:image/png;base64,...` URLs.
//! When the binary is absent (local dev/test hosts without poppler) the PDF
//! path reports [`VisionError::PdfRasterizerUnavailable`] instead of panicking.

use base64::Engine as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const PDF_RASTER_DPI: &str = "150";
const PDF_RENDER_TIMEOUT: Duration = Duration::from_secs(120);
/// Hard cap on a single rendered PNG page before loading it into memory.
pub const MAX_PAGE_BYTES: u64 = 16 * 1024 * 1024;
/// Hard cap on total rendered PNG bytes for one PDF conversion.
pub const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VisionError {
    #[error("PDF rasterisation is not available: pdftoppm not found")]
    PdfRasterizerUnavailable,
    #[error("PDF rasterisation failed: {0}")]
    PdfRender(String),
}

/// Base64 `data:` URL for a single image. Unknown/non-image content types
/// default to `image/jpeg` (matching Python `image_data_url`).
pub fn image_data_url(content_type: &str, file_bytes: &[u8]) -> String {
    let content_type = if content_type.starts_with("image/") {
        content_type
    } else {
        "image/jpeg"
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(file_bytes);
    format!("data:{content_type};base64,{encoded}")
}

/// Base64 `data:image/png;base64,...` URL for a rendered PDF page.
pub fn png_data_url(png_bytes: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(png_bytes);
    format!("data:image/png;base64,{encoded}")
}

pub fn is_pdf(content_type: &str, filename: Option<&str>) -> bool {
    content_type.eq_ignore_ascii_case("application/pdf")
        || filename.is_some_and(|name| name.to_ascii_lowercase().ends_with(".pdf"))
}

/// Encode up to `max_pages` rendered PDF page PNGs as data URLs.
pub fn pdf_pages_to_image_urls(pages_png: &[Vec<u8>], max_pages: usize) -> Vec<String> {
    pages_png
        .iter()
        .take(max_pages)
        .map(|page| png_data_url(page))
        .collect()
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pdftoppm_binary() -> String {
    std::env::var("VITALS_PDFTOPPM")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "pdftoppm".to_string())
}

fn create_private_dir(dir: &Path) -> Result<(), VisionError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder
            .create(dir)
            .map_err(|e| VisionError::PdfRender(format!("create temp dir: {e}")))
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
            .map_err(|e| VisionError::PdfRender(format!("create temp dir: {e}")))
    }
}

fn create_private_file(path: &Path) -> Result<std::fs::File, VisionError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| VisionError::PdfRender(format!("create temp file: {e}")))
    }
    #[cfg(not(unix))]
    {
        std::fs::File::create(path)
            .map_err(|e| VisionError::PdfRender(format!("create temp file: {e}")))
    }
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), VisionError> {
    use std::io::Write;
    let mut file = create_private_file(path)?;
    file.write_all(bytes)
        .map_err(|e| VisionError::PdfRender(format!("write temp pdf: {e}")))
}

fn stderr_tail(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_default();
    let raw = String::from_utf8_lossy(&bytes);
    let trimmed = raw.trim();
    if trimmed.chars().count() <= 500 {
        trimmed.to_string()
    } else {
        trimmed
            .chars()
            .rev()
            .take(500)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    }
}

fn page_number(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("page-")?.strip_suffix(".png")?;
    rest.trim_start_matches('0')
        .parse::<u32>()
        .ok()
        .or_else(|| {
            if rest.chars().all(|c| c == '0') && !rest.is_empty() {
                Some(0)
            } else {
                None
            }
        })
}

fn apply_sanitized_env(cmd: &mut Command) {
    cmd.env_clear();
    #[cfg(unix)]
    {
        cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
    }
    #[cfg(not(unix))]
    {
        for key in ["PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP"] {
            if let Ok(value) = std::env::var(key) {
                cmd.env(key, value);
            }
        }
    }
}

fn collect_rendered_pages(dir: &Path, max_pages: usize) -> Result<Vec<Vec<u8>>, VisionError> {
    let mut pages: Vec<(u32, PathBuf)> = Vec::new();
    let entries = std::fs::read_dir(dir)
        .map_err(|e| VisionError::PdfRender(format!("read temp dir: {e}")))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(num) = page_number(&name) {
            pages.push((num, entry.path()));
        }
    }
    pages.sort_by_key(|(num, _)| *num);
    pages.truncate(max_pages);
    let mut total_bytes: u64 = 0;
    let mut out = Vec::with_capacity(pages.len());
    for (_, path) in pages {
        let size = std::fs::metadata(&path)
            .map_err(|e| VisionError::PdfRender(format!("stat rendered page: {e}")))?
            .len();
        if size > MAX_PAGE_BYTES {
            return Err(VisionError::PdfRender(format!(
                "rendered page exceeds {MAX_PAGE_BYTES} byte limit"
            )));
        }
        total_bytes = total_bytes.saturating_add(size);
        if total_bytes > MAX_TOTAL_BYTES {
            return Err(VisionError::PdfRender(format!(
                "rendered PDF pages exceed {MAX_TOTAL_BYTES} byte total limit"
            )));
        }
        let bytes = std::fs::read(&path)
            .map_err(|e| VisionError::PdfRender(format!("read rendered page: {e}")))?;
        if bytes.len() as u64 > MAX_PAGE_BYTES {
            return Err(VisionError::PdfRender(format!(
                "rendered page exceeds {MAX_PAGE_BYTES} byte limit"
            )));
        }
        out.push(bytes);
    }
    if out.is_empty() {
        return Err(VisionError::PdfRender(
            "pdftoppm produced no page images".to_string(),
        ));
    }
    Ok(out)
}

fn prepare_pdftoppm_cmd(
    binary: &str,
    input: &Path,
    prefix: &Path,
    stderr_file: std::fs::File,
    max_pages: usize,
) -> Command {
    let mut cmd = Command::new(binary);
    cmd.arg("-png")
        .arg("-r")
        .arg(PDF_RASTER_DPI)
        .arg("-f")
        .arg("1")
        .arg("-l")
        .arg(max_pages.to_string())
        .arg(input)
        .arg(prefix)
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file));
    // Child processes never need server secrets (DB/LLM/notification tokens).
    apply_sanitized_env(&mut cmd);
    cmd
}

fn render_pdf_with(
    binary: &str,
    file_bytes: &[u8],
    max_pages: usize,
) -> Result<Vec<Vec<u8>>, VisionError> {
    if max_pages == 0 {
        return Ok(Vec::new());
    }
    let dir = std::env::temp_dir().join(format!("vitals-pdf-{}", uuid::Uuid::new_v4().simple()));
    create_private_dir(&dir)?;
    let _guard = TempDirGuard(dir.clone());
    let input = dir.join("input.pdf");
    write_private_file(&input, file_bytes)?;
    let prefix: PathBuf = dir.join("page");
    let stderr_path = dir.join("stderr.log");
    let stderr_file = create_private_file(&stderr_path)?;

    let mut cmd = prepare_pdftoppm_cmd(binary, &input, &prefix, stderr_file, max_pages);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(VisionError::PdfRasterizerUnavailable)
        }
        Err(e) => return Err(VisionError::PdfRender(format!("spawn {binary}: {e}"))),
    };
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() > PDF_RENDER_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(VisionError::PdfRender("pdftoppm timed out".to_string()));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(VisionError::PdfRender(format!("wait pdftoppm: {e}")));
            }
        }
    };
    if !status.success() {
        let tail = stderr_tail(&stderr_path);
        if !tail.is_empty() {
            tracing::warn!(stderr = %tail, "pdftoppm failed");
        }
        return Err(VisionError::PdfRender(format!(
            "pdftoppm exited with status {status}: {tail}"
        )));
    }
    collect_rendered_pages(&dir, max_pages)
}

async fn render_pdf_with_async(
    binary: String,
    file_bytes: &[u8],
    max_pages: usize,
) -> Result<Vec<Vec<u8>>, VisionError> {
    if max_pages == 0 {
        return Ok(Vec::new());
    }
    let dir = std::env::temp_dir().join(format!("vitals-pdf-{}", uuid::Uuid::new_v4().simple()));
    let dir_setup = dir.clone();
    let bytes = file_bytes.to_vec();
    let (input, prefix, stderr_path, stderr_file) = tokio::task::spawn_blocking(move || {
        create_private_dir(&dir_setup)?;
        let input = dir_setup.join("input.pdf");
        write_private_file(&input, &bytes)?;
        let prefix = dir_setup.join("page");
        let stderr_path = dir_setup.join("stderr.log");
        let stderr_file = create_private_file(&stderr_path)?;
        Ok::<_, VisionError>((input, prefix, stderr_path, stderr_file))
    })
    .await
    .map_err(|e| VisionError::PdfRender(format!("rasterizer worker failed: {e}")))??;
    let _guard = TempDirGuard(dir.clone());

    let std_cmd = prepare_pdftoppm_cmd(&binary, &input, &prefix, stderr_file, max_pages);
    let mut cmd = tokio::process::Command::from(std_cmd);
    cmd.kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(VisionError::PdfRasterizerUnavailable)
        }
        Err(e) => return Err(VisionError::PdfRender(format!("spawn {binary}: {e}"))),
    };
    let status = match tokio::time::timeout(PDF_RENDER_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => {
            let _ = child.start_kill();
            return Err(VisionError::PdfRender(format!("wait pdftoppm: {e}")));
        }
        Err(_) => {
            let _ = child.kill().await;
            return Err(VisionError::PdfRender("pdftoppm timed out".to_string()));
        }
    };
    if !status.success() {
        let stderr_path_read = stderr_path.clone();
        let tail = tokio::task::spawn_blocking(move || stderr_tail(&stderr_path_read))
            .await
            .unwrap_or_default();
        if !tail.is_empty() {
            tracing::warn!(stderr = %tail, "pdftoppm failed");
        }
        return Err(VisionError::PdfRender(format!(
            "pdftoppm exited with status {status}: {tail}"
        )));
    }
    let dir_read = dir.clone();
    tokio::task::spawn_blocking(move || collect_rendered_pages(&dir_read, max_pages))
        .await
        .map_err(|e| VisionError::PdfRender(format!("rasterizer worker failed: {e}")))?
}

/// Render up to `max_pages` PDF pages to PNG bytes at 150 dpi using `pdftoppm`.
pub fn pdf_pages_png(file_bytes: &[u8], max_pages: usize) -> Result<Vec<Vec<u8>>, VisionError> {
    render_pdf_with(&pdftoppm_binary(), file_bytes, max_pages)
}

/// Turn an uploaded document into a list of image data URLs for a vision
/// model. Images become one data URL; PDFs are rasterised page-by-page via
/// `pdftoppm` (see [`VisionError::PdfRasterizerUnavailable`]).
pub fn file_to_image_urls(
    file_bytes: &[u8],
    content_type: &str,
    filename: Option<&str>,
    max_pages: usize,
) -> Result<Vec<String>, VisionError> {
    if is_pdf(content_type, filename) {
        let pages = pdf_pages_png(file_bytes, max_pages)?;
        return Ok(pdf_pages_to_image_urls(&pages, max_pages));
    }
    Ok(vec![image_data_url(content_type, file_bytes)])
}

/// Async PDF rasterisation using `tokio::process::Command` with timeout and
/// `kill_on_drop(true)` so stalled or cancelled renders are reaped immediately.
pub async fn file_to_image_urls_async(
    file_bytes: &[u8],
    content_type: &str,
    filename: Option<&str>,
    max_pages: usize,
) -> Result<Vec<String>, VisionError> {
    if !is_pdf(content_type, filename) {
        return Ok(vec![image_data_url(content_type, file_bytes)]);
    }
    let pages = render_pdf_with_async(pdftoppm_binary(), file_bytes, max_pages).await?;
    Ok(pdf_pages_to_image_urls(&pages, max_pages))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_data_url_uses_content_type_or_jpeg_fallback() {
        assert_eq!(
            image_data_url("image/png", b"abc"),
            "data:image/png;base64,YWJj"
        );
        assert_eq!(
            image_data_url("application/octet-stream", b"abc"),
            "data:image/jpeg;base64,YWJj"
        );
        assert_eq!(image_data_url("", b""), "data:image/jpeg;base64,");
    }

    #[test]
    fn pdf_detection_and_page_encoding() {
        assert!(is_pdf("application/pdf", None));
        assert!(is_pdf("APPLICATION/PDF", None));
        assert!(is_pdf("image/jpeg", Some("scan.PDF")));
        assert!(!is_pdf("image/jpeg", Some("scan.jpg")));
        assert_eq!(
            pdf_pages_to_image_urls(&[b"one".to_vec(), b"two".to_vec(), b"three".to_vec()], 2),
            vec![
                "data:image/png;base64,b25l".to_string(),
                "data:image/png;base64,dHdv".to_string()
            ]
        );
        assert!(pdf_pages_to_image_urls(&[b"one".to_vec()], 0).is_empty());
    }

    #[test]
    fn file_to_image_urls_handles_images_and_reports_pdf_limitation() {
        let urls = file_to_image_urls(b"abc", "image/jpeg", Some("photo.jpg"), 10).unwrap();
        assert_eq!(urls, vec!["data:image/jpeg;base64,YWJj".to_string()]);
        // Invalid PDF bytes either report the missing renderer (hosts without
        // poppler) or the renderer failure; neither panics.
        assert!(matches!(
            file_to_image_urls(b"%PDF-1.4", "application/pdf", None, 10),
            Err(VisionError::PdfRasterizerUnavailable) | Err(VisionError::PdfRender(_))
        ));
        assert!(matches!(
            file_to_image_urls(b"%PDF-1.4", "image/jpeg", Some("doc.pdf"), 10),
            Err(VisionError::PdfRasterizerUnavailable) | Err(VisionError::PdfRender(_))
        ));
    }

    #[test]
    fn page_number_parses_zero_padded_names() {
        assert_eq!(page_number("page-1.png"), Some(1));
        assert_eq!(page_number("page-001.png"), Some(1));
        assert_eq!(page_number("page-12.png"), Some(12));
        assert_eq!(page_number("page-.png"), None);
        assert_eq!(page_number("other-1.png"), None);
    }

    #[cfg(unix)]
    #[test]
    fn render_pdf_with_fake_pdftoppm_collects_numeric_pages() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "vitals-fake-pdftoppm-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("pdftoppm");
        std::fs::write(
            &script,
            "#!/bin/sh\nprefix=\"\"\nfor a in \"$@\"; do prefix=\"$a\"; done\n\
             printf png10 > \"${prefix}-10.png\"\nprintf png2 > \"${prefix}-2.png\"\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let pages = render_pdf_with(script.to_str().unwrap(), b"%PDF-1.4", 10).unwrap();
        assert_eq!(
            pages,
            vec![b"png2".to_vec(), b"png10".to_vec()],
            "pages must be sorted numerically"
        );
        let limited = render_pdf_with(script.to_str().unwrap(), b"%PDF-1.4", 1).unwrap();
        assert_eq!(limited, vec![b"png2".to_vec()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_max_pages_returns_empty_without_spawning() {
        let pages = render_pdf_with("definitely-not-a-real-binary", b"%PDF-1.4", 0).unwrap();
        assert!(pages.is_empty());
    }

    #[test]
    fn collect_rendered_pages_rejects_oversized_page() {
        let dir = std::env::temp_dir().join(format!(
            "vitals-pdf-cap-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = std::fs::File::create(dir.join("page-1.png")).unwrap();
        file.set_len(MAX_PAGE_BYTES + 1).unwrap();
        let err = collect_rendered_pages(&dir, 1).unwrap_err();
        assert!(matches!(err, VisionError::PdfRender(ref m) if m.contains("limit")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
