//! MCP tool handlers for the dated steps of the owner's plan.

use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::conflict_registrations::owner_today;
use vitals_core::db::Conn;
use vitals_core::enums::Source;
use vitals_core::errors::{CoreError, CoreResult};
use vitals_runtime::AppState;
use vitals_signals::plan_steps_service::{self as steps, StepInput, STATUSES, STATUS_OPEN};

use super::common::{opt_i64, opt_str, opt_str_list, parse_date};
use super::{core_error_outcome, ToolOutcome};

const CLEARABLE: &[&str] = &["note", "remind_at", "after_step_id"];

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    let result = match name {
        "get_plan_steps" => get_plan_steps(args, state).await,
        "save_plan_step" => save_plan_step(args, state).await,
        _ => return None,
    };
    Some(result.unwrap_or_else(|outcome| outcome))
}

fn refuse(message: impl Into<String>) -> ToolOutcome {
    ToolOutcome::Value(json!({"error": message.into()}))
}

async fn get_plan_steps(args: &Value, state: &Arc<AppState>) -> Result<ToolOutcome, ToolOutcome> {
    let status = opt_str(args, "status")?.unwrap_or_else(|| STATUS_OPEN.to_string());
    if status != "all" && !STATUSES.contains(&status.as_str()) {
        return Err(refuse(format!(
            "status must be one of: {}, all",
            STATUSES.join(", ")
        )));
    }
    let filter = (status != "all").then_some(status.as_str());
    let mut conn = state.db.acquire().await.map_err(core_error_outcome)?;
    let today = owner_today(&mut conn).await.map_err(core_error_outcome)?;
    let rows: Vec<Value> = steps::list_views(&mut conn, filter)
        .await
        .map_err(core_error_outcome)?
        .iter()
        .map(|view| view.to_json(today))
        .collect();
    Ok(ToolOutcome::Value(json!({"steps": rows})))
}

struct Change {
    record_id: Option<i64>,
    title: Option<String>,
    date: Option<jiff::civil::Date>,
    remind_at: Option<String>,
    domain: Option<String>,
    note: Option<String>,
    after_step_id: Option<i64>,
    status: Option<String>,
    clear: Vec<String>,
}

async fn apply(conn: &mut Conn, change: Change) -> CoreResult<Value> {
    let existing = match change.record_id {
        Some(id) => Some(
            steps::get_step(conn, id)
                .await?
                .ok_or_else(|| CoreError::NotFound(format!("Plan step {id} not found")))?,
        ),
        None => None,
    };
    let mut input = match (&existing, change.date) {
        (Some(step), _) => StepInput::from_step(step),
        (None, Some(date)) => StepInput::new("", date),
        (None, None) => {
            return Err(CoreError::Validation(
                "a new step needs: title, on_date".to_string(),
            ))
        }
    };
    for field in &change.clear {
        match field.as_str() {
            "note" => input.note = None,
            "remind_at" => input.remind_at = None,
            "after_step_id" => input.after_step_id = None,
            other => {
                return Err(CoreError::Validation(format!(
                    "cannot clear '{other}', only: {}",
                    CLEARABLE.join(", ")
                )))
            }
        }
    }
    input.title = change.title.unwrap_or(input.title);
    input.date = change.date.unwrap_or(input.date);
    input.domain = change.domain.unwrap_or(input.domain);
    input.note = change.note.or(input.note);
    input.remind_at = change.remind_at.or(input.remind_at);
    input.after_step_id = change.after_step_id.or(input.after_step_id);
    let id = match existing {
        Some(step) => {
            steps::update_step(conn, step.id, &input).await?;
            step.id
        }
        None => {
            steps::create_step(conn, &input, Source::Mcp.as_str())
                .await?
                .id
        }
    };
    if let Some(status) = change.status {
        steps::set_status(conn, id, &status).await?;
    }
    let view = steps::get_view(conn, id)
        .await?
        .ok_or_else(|| CoreError::Internal(format!("plan step {id} disappeared")))?;
    let today = owner_today(conn).await?;
    Ok(view.to_json(today))
}

async fn save_plan_step(args: &Value, state: &Arc<AppState>) -> Result<ToolOutcome, ToolOutcome> {
    let change = Change {
        record_id: opt_i64(args, "record_id")?,
        title: opt_str(args, "title")?,
        date: parse_date(args.get("on_date"), None, "on_date")?,
        remind_at: opt_str(args, "remind_at")?,
        domain: opt_str(args, "domain")?,
        note: opt_str(args, "note")?,
        after_step_id: opt_i64(args, "after_step_id")?,
        status: opt_str(args, "status")?,
        clear: opt_str_list(args, "clear")?.unwrap_or_default(),
    };
    let mut conn = state.db.acquire().await.map_err(core_error_outcome)?;
    conn.begin().await.map_err(core_error_outcome)?;
    let saved = match apply(&mut conn, change).await {
        Ok(saved) => saved,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(core_error_outcome(e));
        }
    };
    conn.commit().await.map_err(core_error_outcome)?;
    Ok(ToolOutcome::Value(saved))
}
