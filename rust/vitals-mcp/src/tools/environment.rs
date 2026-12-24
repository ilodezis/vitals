//! MCP tool handlers for `environment` (ported from `web/routers/mcp/environment.py`).

use serde_json::Value;
use std::sync::Arc;
use vitals_core::timeutils::today_local;
use vitals_environment::environment_context as context;
use vitals_environment::settings as env_settings;
use vitals_runtime::AppState;

use super::common::{
    check_route, choice_error, ensure_module_enabled, given_except, parse_date, parse_limit,
    strict_i64, MAX_ALERT_HOURS, MAX_SERIES_LIMIT,
};
use super::{core_error_outcome, ToolOutcome};

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    if name != "get_environment" {
        return None;
    }
    Some(get_environment(args, state).await)
}

async fn get_environment(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let view = args
        .get("view")
        .and_then(Value::as_str)
        .unwrap_or("series")
        .to_string();

    if let Err(out) = ensure_module_enabled(state, env_settings::MODULE_KEY).await {
        return out;
    }

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(err) => return core_error_outcome(err),
    };

    let given = given_except(args, "view");
    let label = format!("get_environment(view='{view}')");

    match view.as_str() {
        "series" => {
            if let Err(out) = check_route(
                &label,
                &given,
                &["start_date", "end_date", "granularity", "limit"],
                &[],
            ) {
                return out;
            }
            let start = match parse_date(given.get("start_date"), None, "start_date") {
                Ok(v) => v,
                Err(out) => return out,
            };
            let end = match parse_date(given.get("end_date"), None, "end_date") {
                Ok(v) => v,
                Err(out) => return out,
            };
            let granularity = given
                .get("granularity")
                .and_then(Value::as_str)
                .unwrap_or("hour")
                .to_string();
            let limit = match parse_limit(given.get("limit"), 800, MAX_SERIES_LIMIT) {
                Ok(v) => v,
                Err(out) => return out,
            };
            match context::history_view(&mut conn, start, end, &granularity, limit).await {
                Ok(value) => ToolOutcome::Value(value),
                Err(err) => core_error_outcome(err),
            }
        }
        "live" => {
            if let Err(out) = check_route(&label, &given, &[], &[]) {
                return out;
            }
            match context::live_view(&mut conn, Some(&state.redis)).await {
                Ok(value) => ToolOutcome::Value(value),
                Err(err) => core_error_outcome(err),
            }
        }
        "night" => {
            if let Err(out) = check_route(&label, &given, &["on_date"], &[]) {
                return out;
            }
            let parsed = match parse_date(given.get("on_date"), Some(today_local()), "on_date") {
                Ok(v) => v.unwrap_or_else(today_local),
                Err(out) => return out,
            };
            match context::night_view(&mut conn, parsed).await {
                Ok(value) => ToolOutcome::Value(value),
                Err(err) => core_error_outcome(err),
            }
        }
        "vs_sleep" => {
            if let Err(out) = check_route(&label, &given, &["start_date", "end_date"], &[]) {
                return out;
            }
            let start = match parse_date(given.get("start_date"), None, "start_date") {
                Ok(v) => v,
                Err(out) => return out,
            };
            let end = match parse_date(given.get("end_date"), None, "end_date") {
                Ok(v) => v,
                Err(out) => return out,
            };
            match context::nights_with_sleep(&mut conn, start, end).await {
                Ok(value) => ToolOutcome::Value(value),
                Err(err) => core_error_outcome(err),
            }
        }
        "alerts" => {
            if let Err(out) = check_route(&label, &given, &["hours"], &[]) {
                return out;
            }
            let hours = match given.get("hours") {
                None => 24,
                Some(v) => match strict_i64(v) {
                    Some(h) if (1..=MAX_ALERT_HOURS).contains(&h) => h,
                    Some(_) => {
                        return ToolOutcome::Value(serde_json::json!({
                            "error": format!("hours must be between 1 and {MAX_ALERT_HOURS}")
                        }));
                    }
                    None => {
                        return ToolOutcome::error("hours must be an integer");
                    }
                },
            };
            match context::alerts_view(&mut conn, hours, None, None).await {
                Ok(value) => ToolOutcome::Value(value),
                Err(err) => core_error_outcome(err),
            }
        }
        "settings" => {
            if let Err(out) = check_route(&label, &given, &[], &[]) {
                return out;
            }
            let cfg = env_settings::get_settings(&mut conn).await;
            ToolOutcome::Value(cfg.to_dict())
        }
        other => ToolOutcome::Value(choice_error(
            "view",
            &Value::String(other.to_string()),
            &["series", "live", "night", "vs_sleep", "alerts", "settings"],
        )),
    }
}
