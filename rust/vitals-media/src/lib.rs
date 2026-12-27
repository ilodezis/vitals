//! Vitals media helpers (photo and document page WebP derivatives and safe upload paths).
//!
//! Public API (all in [`photo_derivatives`], also re-exported at the crate root):
//! * [`photo_derivatives::derived_key`] / [`photo_derivatives::page_derived_key`] /
//!   [`photo_derivatives::original_key`] / [`photo_derivatives::is_derived`]
//! * [`photo_derivatives::photo_urls`] / [`photo_derivatives::preview_urls_for_file`] /
//!   [`photo_derivatives::thumb_url_for_file`] / [`photo_derivatives::download_url_for_file`]
//! * [`photo_derivatives::THUMB`], [`photo_derivatives::SCREEN`],
//!   [`photo_derivatives::VARIANTS`], [`photo_derivatives::Variant`]
//! * `derive(file_key, static_dir) -> bool` (blocking) and
//!   `derive_async(file_key, static_dir).await -> bool` (spawn_blocking)
//! * `write_pdf_page_previews(file_key, pages_png, uploads_root)` and
//!   `write_pdf_page_previews_async(file_key, pages_png, uploads_root)`
//! * `remove_derivatives(file_key, static_dir)` /
//!   `remove_upload_and_derivatives(file_key, static_dir)` /
//!   `delete_file_and_derivatives(uploads_root, file_key, page_count)` /
//!   `delete_file_and_derivatives_async(uploads_root, file_key, page_count)`
//! * `missing(static_dir, file_keys) -> Vec<String>`
//! * `photo_keys(conn).await -> CoreResult<Vec<String>>`
//! * `backfill(conn, static_dir).await -> usize`

pub mod photo_derivatives;
pub mod upload_paths;

pub use photo_derivatives::*;
pub use upload_paths::*;
