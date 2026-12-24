//! Thin vision-upload hook for lab document extraction, delegating encoding to
//! `vitals_integrations::vision` (images) and allowing callers to pass rendered
//! PDF page URLs via `extract_with_urls`.

use vitals_core::errors::{CoreError, CoreResult};

/// Base64 `data:` URL for a single image (defaults to jpeg if unknown).
pub fn image_data_url(content_type: &str, file_bytes: &[u8]) -> String {
    vitals_integrations::vision::image_data_url(content_type, file_bytes)
}

/// Turn an uploaded image into one image data URL, or render PDF pages to PNG
/// data URLs (up to 10 pages at 150 dpi) off the async runtime thread.
pub async fn file_to_image_urls(
    file_bytes: &[u8],
    content_type: &str,
    filename: Option<&str>,
) -> CoreResult<Vec<String>> {
    vitals_integrations::vision::file_to_image_urls_async(file_bytes, content_type, filename, 10)
        .await
        .map_err(|e| CoreError::Validation(e.to_string()))
}

/// Generate an upload storage key `labs/<uuid><ext>` from the original
/// filename, mirroring the router's `file_key` construction.
pub fn new_file_key(filename: Option<&str>) -> String {
    let ext = filename
        .and_then(|f| {
            let name = f.rsplit(['/', '\\']).next().unwrap_or(f);
            name.rfind('.').map(|idx| name[idx..].to_lowercase())
        })
        .filter(|e| e.len() > 1 && e.len() <= 16)
        .unwrap_or_else(|| ".bin".to_string());
    format!("labs/{}{}", uuid::Uuid::new_v4().simple(), ext)
}
