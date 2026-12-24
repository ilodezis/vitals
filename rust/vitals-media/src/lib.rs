//! Vitals media helpers (ported from Python `vitals/services/photo_derivatives.py`).
//!
//! Public API (all in [`photo_derivatives`], also re-exported at the crate root):
//! * [`photo_derivatives::derived_key`] / [`photo_derivatives::original_key`] /
//!   [`photo_derivatives::is_derived`] / [`photo_derivatives::photo_urls`]
//! * [`photo_derivatives::THUMB`], [`photo_derivatives::SCREEN`],
//!   [`photo_derivatives::VARIANTS`], [`photo_derivatives::Variant`]
//! * `derive(file_key, static_dir) -> bool` (blocking) and
//!   `derive_async(file_key, static_dir).await -> bool` (spawn_blocking)
//! * `remove_derivatives(file_key, static_dir)`
//! * `missing(static_dir, file_keys) -> Vec<String>`
//! * `photo_keys(conn).await -> CoreResult<Vec<String>>`
//! * `backfill(conn, static_dir).await -> usize`
//!
//! All `static_dir` parameters are `&Path`.

pub mod photo_derivatives;
pub mod upload_paths;

pub use photo_derivatives::*;
pub use upload_paths::*;
