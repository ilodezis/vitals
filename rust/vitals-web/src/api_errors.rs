//! API error contract (`web/api/errors.py`): every failure under `/api/` is
//! `{"error": <code>, ...}`; 409 carries the violations list, 400 the message.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};
use vitals_core::errors::{CoreError, CoreResult};

use crate::http_util::json;

#[derive(Debug)]
pub struct ApiError(pub Response);

impl ApiError {
    pub fn from_response(r: Response) -> Self {
        ApiError(r)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        self.0
    }
}

pub fn map_core_error(err: CoreError) -> Response {
    match err {
        CoreError::ConflictBlocked { violations, .. } => {
            let list: Vec<Value> = violations.iter().map(|v| v.to_dict()).collect();
            json(
                StatusCode::CONFLICT,
                &json!({"error": "conflict", "violations": list}),
            )
        }
        CoreError::Validation(msg) => json(
            StatusCode::BAD_REQUEST,
            &json!({"error": "invalid", "message": msg}),
        ),
        CoreError::NotFound(_) => json(StatusCode::NOT_FOUND, &json!({"error": "not_found"})),
        CoreError::ModuleDisabled(_) => {
            json(StatusCode::NOT_FOUND, &json!({"error": "module_disabled"}))
        }
        CoreError::Unauthorized => json(
            StatusCode::UNAUTHORIZED,
            &json!({"error": "unauthenticated"}),
        ),
        CoreError::Forbidden(msg) => json(
            StatusCode::FORBIDDEN,
            &json!({"error": "forbidden", "message": msg}),
        ),
        CoreError::Db(msg) => {
            tracing::error!("api db error: {msg}");
            json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"error": "internal_error"}),
            )
        }
        CoreError::Internal(msg) => {
            tracing::error!("api internal error: {msg}");
            json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"error": "internal_error"}),
            )
        }
    }
}

impl From<CoreError> for ApiError {
    fn from(e: CoreError) -> Self {
        ApiError(map_core_error(e))
    }
}

pub fn http_error(status: StatusCode, detail: Value) -> ApiError {
    ApiError(json(status, &json!({"detail": detail})))
}

pub fn not_found() -> ApiError {
    ApiError(json(StatusCode::NOT_FOUND, &json!({"error": "not_found"})))
}

pub fn module_disabled() -> ApiError {
    ApiError(json(
        StatusCode::NOT_FOUND,
        &json!({"error": "module_disabled"}),
    ))
}

pub fn unauthenticated() -> ApiError {
    ApiError(json(
        StatusCode::UNAUTHORIZED,
        &json!({"error": "unauthenticated"}),
    ))
}

pub fn invalid(message: impl Into<String>) -> ApiError {
    ApiError(json(
        StatusCode::BAD_REQUEST,
        &json!({"error": "invalid", "message": message.into()}),
    ))
}

pub type ApiResult<T> = Result<T, ApiError>;

pub fn map_result<T>(r: CoreResult<T>) -> ApiResult<T> {
    r.map_err(ApiError::from)
}

/// Optional-module gate: returns `404 {"error":"module_disabled"}` when the
/// requested optional module is switched off.
pub async fn ensure_module(
    state: &vitals_runtime::AppState,
    conn: &mut vitals_core::db::Conn,
    key: &str,
) -> Result<(), ApiError> {
    let enabled =
        vitals_settings::modules_service::get_enabled_modules(conn, Some(&state.redis)).await;
    if enabled.get(key).copied().unwrap_or(false) {
        Ok(())
    } else {
        Err(module_disabled())
    }
}
