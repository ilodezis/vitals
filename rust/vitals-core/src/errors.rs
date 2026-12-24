//! Shared error type for core services and HTTP mapping.

use crate::conflict_engine::Violation;

/// Backwards-compatible alias for the conflict-engine violation payload.
pub type ConflictViolation = Violation;

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("database error: {0}")]
    Db(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("validation error: {0}")]
    Validation(String),
    #[error("module '{0}' is disabled")]
    ModuleDisabled(String),
    #[error("conflict blocked: {message}")]
    ConflictBlocked {
        message: String,
        violations: Vec<Violation>,
    },
    #[error("unauthorized")]
    Unauthorized,
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl CoreError {
    pub fn conflict(message: impl Into<String>, violations: Vec<Violation>) -> Self {
        CoreError::ConflictBlocked {
            message: message.into(),
            violations,
        }
    }

    pub fn is_conflict(&self) -> bool {
        matches!(self, CoreError::ConflictBlocked { .. })
    }
}

impl From<sqlx::Error> for CoreError {
    fn from(e: sqlx::Error) -> Self {
        CoreError::Db(e.to_string())
    }
}

pub type CoreResult<T> = Result<T, CoreError>;
