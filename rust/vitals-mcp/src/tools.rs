//! MCP tool handlers. Domain implementations live in submodules and are
//! dispatched here; a missing implementation returns a recoverable error.

pub mod activity;
pub mod alerts;
pub mod body_comp;
pub(crate) mod common;
pub mod environment;
pub mod glp1;
pub mod hrt;
pub mod labs;
pub mod medical;
pub mod nutrition;
pub mod overview;
pub mod photos;
pub mod plan_steps;
pub mod profile;
pub mod records;
pub mod resources;
pub mod settings;
pub mod sharing;
pub mod signals;
pub mod skincare;
pub mod supplements;
pub mod weight;

use serde_json::{json, Value};
use std::sync::Arc;
use vitals_runtime::AppState;

#[derive(Debug, Clone)]
pub enum ToolOutcome {
    Value(Value),
    Blocks(Vec<Value>),
    Error { message: String, validation: bool },
}

impl ToolOutcome {
    pub fn value(v: Value) -> Self {
        ToolOutcome::Value(v)
    }
    pub fn error(message: impl Into<String>) -> Self {
        ToolOutcome::Error {
            message: message.into(),
            validation: false,
        }
    }
    pub fn validation(message: impl Into<String>) -> Self {
        ToolOutcome::Error {
            message: message.into(),
            validation: true,
        }
    }
}

pub async fn dispatch(name: &str, args: Value, state: &Arc<AppState>) -> ToolOutcome {
    match dispatch_impl(name, &args, state).await {
        Some(outcome) => outcome,
        None => ToolOutcome::error(format!("tool '{name}' is not implemented yet")),
    }
}

async fn dispatch_impl(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    match name {
        "update_user_profile" => profile::dispatch(name, args, state).await,
        "get_weight_logs" | "save_weight" => weight::dispatch(name, args, state).await,
        "get_glp1_logs" | "save_glp1" => glp1::dispatch(name, args, state).await,
        "get_garmin_metrics" | "get_hevy_workouts" | "sync_data" => {
            activity::dispatch(name, args, state).await
        }
        "get_nutrition" | "save_meal" => nutrition::dispatch(name, args, state).await,
        "get_hrt" | "save_hrt" => hrt::dispatch(name, args, state).await,
        "get_supplements_catalog"
        | "save_supplement"
        | "get_genetics_snps"
        | "upsert_genetic_variant" => supplements::dispatch(name, args, state).await,
        "get_skincare" | "save_skincare" => skincare::dispatch(name, args, state).await,
        "log_body_scan" | "get_body_comp" => body_comp::dispatch(name, args, state).await,
        "get_labs" | "save_lab" => labs::dispatch(name, args, state).await,
        "get_medical_records" | "save_medical_record" => medical::dispatch(name, args, state).await,
        "add_photo" | "get_photos" => photos::dispatch(name, args, state).await,
        "log_note" | "get_notes" | "delete_record" | "get_timeline" | "get_milestones"
        | "save_event" | "save_milestone" => records::dispatch(name, args, state).await,
        "get_plan_steps" | "save_plan_step" => plan_steps::dispatch(name, args, state).await,
        "get_alerts" | "manage_alerts" => alerts::dispatch(name, args, state).await,
        "get_signals" | "save_signal" => signals::dispatch(name, args, state).await,
        "get_environment" => environment::dispatch(name, args, state).await,
        "create_saved_chart" | "get_reports" | "create_report" => {
            sharing::dispatch(name, args, state).await
        }
        "get_full_snapshot" | "get_trend" | "get_today" | "export_data" => {
            overview::dispatch(name, args, state).await
        }
        "get_settings" | "update_settings" => settings::dispatch(name, args, state).await,
        _ => None,
    }
}

pub async fn read_resource(uri: &str, state: &Arc<AppState>) -> Result<String, String> {
    resources::read_resource(uri, state).await
}

/// Conflict-blocked payload for an MCP write tool.
pub fn conflict_payload(err: &vitals_core::errors::CoreError) -> Option<Value> {
    match err {
        vitals_core::errors::CoreError::ConflictBlocked {
            message,
            violations,
        } => Some(json!({
            "blocked": true,
            "message": message,
            "violations": violations.iter().map(|v| v.to_dict()).collect::<Vec<_>>(),
            "hint": "Retry the same call with override=true to save anyway.",
        })),
        _ => None,
    }
}

/// Map a CoreError from a tool handler into the MCP recoverable/structured outcome.
/// Fail-closed: unknown/internal/database errors never leak details to callers.
pub fn core_error_outcome(err: vitals_core::errors::CoreError) -> ToolOutcome {
    if let Some(payload) = conflict_payload(&err) {
        return ToolOutcome::Value(payload);
    }
    match err {
        vitals_core::errors::CoreError::Validation(msg) => {
            ToolOutcome::Value(json!({"error": msg}))
        }
        vitals_core::errors::CoreError::NotFound(msg) => ToolOutcome::Value(json!({"error": msg})),
        vitals_core::errors::CoreError::ModuleDisabled(key) => {
            ToolOutcome::Value(json!({"error": format!("module '{key}' is disabled")}))
        }
        other => {
            // A connector must not receive SQL, internal errors, or local paths.
            // An interrupted commit can be ambiguous, so do not encourage an automatic retry.
            tracing::error!(err = %other, "MCP operation failed");
            ToolOutcome::error(
                "Vitals could not complete the operation. Check the record before retrying a write.",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vitals_core::errors::CoreError;

    #[test]
    fn internal_failures_are_tool_errors_without_storage_details() {
        for err in [
            CoreError::Db("private SQL".into()),
            CoreError::Internal("private path".into()),
        ] {
            let ToolOutcome::Error {
                message,
                validation: false,
            } = core_error_outcome(err)
            else {
                panic!("expected a tool failure");
            };
            assert!(!message.contains("private"));
        }
        assert!(matches!(
            core_error_outcome(CoreError::Validation("invalid".into())),
            ToolOutcome::Value(_)
        ));
    }
}
