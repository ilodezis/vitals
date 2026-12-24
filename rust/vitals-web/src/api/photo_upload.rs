//! A photo belongs to the request until its database row is committed.

use axum::extract::multipart::Field;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;
use vitals_core::db::Conn;

use crate::api_errors::{ApiError, ApiResult};
use crate::static_files::{classify_multipart_error, BodyReadError};

/// RAII guard for a staged file on disk; removes it on drop unless disarmed
/// after the database commit succeeds.
pub(super) struct StagedFile {
    pub file_key: String,
    pending: Option<PathBuf>,
}

impl StagedFile {
    pub(super) fn new(file_key: String, path: PathBuf) -> Self {
        Self {
            file_key,
            pending: Some(path),
        }
    }

    pub(super) fn disarm(&mut self) {
        self.pending = None;
    }

    pub(super) fn path(&self) -> Option<&Path> {
        self.pending.as_deref()
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        // Also runs if the multipart stream ends early or the task is cancelled.
        if let Some(path) = self.pending.take() {
            let key = self.file_key.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    if let Err(err) = std::fs::remove_file(&path) {
                        if err.kind() != std::io::ErrorKind::NotFound {
                            tracing::warn!("could not discard staged file {key}: {err}");
                        }
                    }
                });
            } else if let Err(err) = std::fs::remove_file(&path) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!("could not discard staged file {key}: {err}");
                }
            }
        }
    }
}

pub(super) type StagedPhoto = StagedFile;

fn io_error(err: std::io::Error) -> ApiError {
    tracing::error!("photo upload failed: {err}");
    ApiError::from_response(crate::http_util::internal_error("Internal Server Error"))
}

pub(super) async fn stage(
    field: &mut Field<'_>,
    uploads: &Path,
    ext: &str,
    limit: usize,
    body_error: fn(BodyReadError) -> ApiError,
) -> ApiResult<StagedPhoto> {
    tokio::fs::create_dir_all(uploads).await.map_err(io_error)?;
    let name = format!("{}{ext}", Uuid::new_v4().simple());
    let path = uploads.join(&name);
    let mut file = tokio::fs::File::create_new(&path).await.map_err(io_error)?;
    let photo = StagedFile::new(format!("uploads/{name}"), path);
    let mut remaining = limit;
    while let Some(chunk) = field
        .chunk()
        .await
        .map_err(|e| body_error(classify_multipart_error(e)))?
    {
        remaining = remaining
            .checked_sub(chunk.len())
            .ok_or_else(|| body_error(BodyReadError::TooLarge))?;
        file.write_all(&chunk).await.map_err(io_error)?;
    }
    file.flush().await.map_err(io_error)?;
    Ok(photo)
}

pub(super) async fn commit(
    mut conn: Conn,
    mut photos: Vec<StagedPhoto>,
    root: PathBuf,
) -> ApiResult<()> {
    // A client disconnect while COMMIT is in flight must not discard photos
    // whose rows the database is about to make permanent.
    let keys: Vec<String> = tokio::spawn(async move {
        conn.commit().await.map_err(ApiError::from)?;
        drop(conn);
        let mut keys = Vec::with_capacity(photos.len());
        for photo in &mut photos {
            photo.disarm();
            keys.push(photo.file_key.clone());
        }
        Ok::<Vec<String>, ApiError>(keys)
    })
    .await
    .map_err(|err| io_error(std::io::Error::other(err)))??;
    // Generate derivatives after returning the committed response.
    tokio::spawn(async move {
        for key in keys {
            vitals_media::photo_derivatives::derive_async(&key, &root).await;
        }
    });
    Ok(())
}
