//! MCP tool handlers for `settings` (ported from `web/routers/mcp/settings.py`).

use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_core::db::{Conn, DbRowHelpers};
use vitals_environment::settings as env_settings;
use vitals_runtime::AppState;
use vitals_settings::prefs;

use super::common::{
    check_route, choice_error, describe_value, error_json, load_proactive_state, module_enabled,
    parse_limit, strict_i64, MAX_LIST_LIMIT,
};
use super::profile::{get_modules, get_user_profile, set_module};
use super::{core_error_outcome, ToolOutcome};

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    match name {
        "get_settings" => Some(get_settings(args, state).await),
        "update_settings" => Some(update_settings(args, state).await),
        _ => None,
    }
}

const READ_SECTIONS: &[&str] = &["all", "profile", "modules", "proactive", "environment"];
const WRITE_SECTIONS: &[&str] = &[
    "modules",
    "conflict_rule",
    "proactive",
    "week_template",
    "environment",
];

fn nonnull<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    obj.get(key).filter(|v| !v.is_null())
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn is_conflict_rule_json_col(col: &str) -> bool {
    matches!(col, "condition_a" | "condition_b" | "params")
}

fn serialize_conflict_rule(row: &vitals_core::db::DbRow) -> Value {
    let columns: &[&str] = &[
        "id",
        "code",
        "rule_type",
        "domain_a",
        "condition_a",
        "domain_b",
        "condition_b",
        "severity",
        "message",
        "params",
        "category",
        "source",
        "evidence",
        "active",
    ];
    let mut out = Map::new();
    for col in columns {
        if let Some(raw) = row.get(*col) {
            if raw.is_null() {
                continue;
            }
            let value = if is_conflict_rule_json_col(col) {
                row.json(col).unwrap_or_else(|| raw.clone())
            } else {
                raw.clone()
            };
            out.insert((*col).to_string(), value);
        }
    }
    Value::Object(out)
}

fn module_disabled(key: &str) -> Value {
    error_json(format!("module '{key}' is disabled"))
}

async fn get_settings(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let empty = Map::new();
    let obj = args.as_object().unwrap_or(&empty);
    let section = match obj.get("section") {
        None | Some(Value::Null) => "all".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let has_limit = obj.get("limit").is_some_and(|v| !v.is_null());
    match section.as_str() {
        "all" => {
            if has_limit {
                return ToolOutcome::Value(error_json(
                    "get_settings(section='all') does not take: limit",
                ));
            }
            let profile = match get_user_profile(state).await {
                Ok(v) => v,
                Err(e) => return core_error_outcome(e),
            };
            let modules = match get_modules(state).await {
                Ok(v) => v,
                Err(e) => return core_error_outcome(e),
            };
            ToolOutcome::Value(json!({"profile": profile, "modules": modules}))
        }
        "profile" => {
            if has_limit {
                return ToolOutcome::Value(error_json(
                    "get_settings(section='profile') does not take: limit",
                ));
            }
            match get_user_profile(state).await {
                Ok(v) => ToolOutcome::Value(v),
                Err(e) => core_error_outcome(e),
            }
        }
        "modules" => {
            if has_limit {
                return ToolOutcome::Value(error_json(
                    "get_settings(section='modules') does not take: limit",
                ));
            }
            match get_modules(state).await {
                Ok(v) => ToolOutcome::Value(v),
                Err(e) => core_error_outcome(e),
            }
        }
        "proactive" => {
            let limit = match parse_limit(obj.get("limit"), 10, MAX_LIST_LIMIT) {
                Ok(v) => v,
                Err(o) => return o,
            };
            let mut conn = match state.db.acquire().await {
                Ok(c) => c,
                Err(e) => return core_error_outcome(e),
            };
            match load_proactive_state(&mut conn, limit).await {
                Ok(v) => ToolOutcome::Value(v),
                Err(e) => core_error_outcome(e),
            }
        }
        "environment" => {
            if has_limit {
                return ToolOutcome::Value(error_json(
                    "get_settings(section='environment') does not take: limit",
                ));
            }
            let mut conn = match state.db.acquire().await {
                Ok(c) => c,
                Err(e) => return core_error_outcome(e),
            };
            match module_enabled(&mut conn, state, env_settings::MODULE_KEY).await {
                Ok(true) => {}
                Ok(false) => return ToolOutcome::Value(module_disabled(env_settings::MODULE_KEY)),
                Err(o) => return o,
            }
            ToolOutcome::Value(env_settings::get_settings(&mut conn).await.to_dict())
        }
        other => ToolOutcome::Value(choice_error(
            "section",
            &Value::String(other.to_string()),
            READ_SECTIONS,
        )),
    }
}

const PROACTIVE_FIELDS: &[&str] = &[
    "brief_time",
    "evening_time",
    "skincare_morning_time",
    "skincare_evening_time",
    "quiet_start",
    "quiet_end",
    "daily_budget",
    "nudges",
    "garmin_sync_hours",
    "garmin_weight_export_minutes",
    "garmin_weight_max_age_days",
    "pulse_seconds",
    "pulse_start_hour",
    "pulse_end_hour",
];

async fn set_proactive_settings(
    conn: &mut Conn,
    state: &Arc<AppState>,
    given: &Map<String, Value>,
) -> ToolOutcome {
    let label = "update_settings(section='proactive')";
    if let Err(out) = check_route(label, given, PROACTIVE_FIELDS, &[]) {
        return out;
    }
    if given.is_empty() {
        return ToolOutcome::Value(error_json("nothing to change — pass at least one field"));
    }
    let current = match prefs::get_prefs(conn).await {
        Ok(v) => v,
        Err(e) => return core_error_outcome(e),
    };
    let mut raw = match current.clone() {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    for field in PROACTIVE_FIELDS {
        if *field == "nudges" {
            continue;
        }
        if let Some(value) = given.get(*field) {
            raw.insert((*field).to_string(), value.clone());
        }
    }
    if let Some(nudges_value) = given.get("nudges") {
        let Some(provided) = nudges_value.as_object() else {
            return ToolOutcome::Value(error_json("nudges must be a dict of categories"));
        };
        let mut unknown: Vec<String> = provided
            .keys()
            .filter(|k| !prefs::NUDGE_CATEGORIES.contains(&k.as_str()))
            .cloned()
            .collect();
        unknown.sort();
        if !unknown.is_empty() {
            return ToolOutcome::Value(error_json(format!(
                "unknown nudge categories {} — use {}",
                super::common::describe_list(&unknown),
                prefs::NUDGE_CATEGORIES.join(", ")
            )));
        }
        let mut merged = match current.get("nudges").cloned() {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        for (k, v) in provided {
            merged.insert(k.clone(), Value::Bool(is_truthy(v)));
        }
        raw.insert("nudges".into(), Value::Object(merged));
    }
    let raw_value = Value::Object(raw);
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let settings = match prefs::set_prefs(conn, &raw_value).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    let _ = state.reload_scheduler().await;
    let adjusted = raw_value != settings;
    ToolOutcome::Value(json!({"prefs": settings, "adjusted": adjusted}))
}

async fn set_proactive_settings_entry(
    state: &Arc<AppState>,
    values: &Map<String, Value>,
) -> ToolOutcome {
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    set_proactive_settings(&mut conn, state, values).await
}

async fn set_week_template_entry(conn: &mut Conn, template: &Value) -> ToolOutcome {
    let legal = vitals_proactive::day_plan::WEEKDAYS.join("/");
    let Some(obj) = template.as_object() else {
        return ToolOutcome::Value(json!({
            "error": format!("template must be a dict of weekday → answers ({legal})")
        }));
    };
    if obj.is_empty() {
        return ToolOutcome::Value(json!({
            "error": format!("template must be a dict of weekday → answers ({legal})")
        }));
    }
    let mut unknown: Vec<String> = obj
        .keys()
        .filter(|k| !vitals_proactive::day_plan::WEEKDAYS.contains(&k.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        return ToolOutcome::Value(error_json(format!(
            "unknown weekday(s) {} — use {legal}",
            super::common::describe_list(&unknown)
        )));
    }
    let mut merged = match vitals_proactive::day_plan::get_week_template(conn).await {
        Ok(v) => v,
        Err(e) => return core_error_outcome(e),
    };
    for (day, values) in obj {
        let Some(day_obj) = values.as_object() else {
            return ToolOutcome::Value(error_json(format!(
                "{day} must be a dict of answers, got {}",
                describe_value(values)
            )));
        };
        if let Some(Value::Object(existing)) = merged.get_mut(day) {
            for (k, v) in day_obj {
                existing.insert(k.clone(), v.clone());
            }
        } else if let Some(root) = merged.as_object_mut() {
            root.insert(day.clone(), Value::Object(day_obj.clone()));
        }
    }
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let clean = match vitals_proactive::day_plan::set_week_template(conn, &merged).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    ToolOutcome::Value(clean)
}

const ENV_FIELDS: &[&str] = &[
    "co2_ok_max",
    "co2_warn",
    "co2_bad",
    "co2_good_max",
    "temp_day_min",
    "temp_day_max",
    "temp_sleep_min",
    "temp_sleep_max",
    "rh_min",
    "rh_max",
    "rh_alert_low",
    "rh_alert_high",
    "night_start",
    "night_end",
    "alerts_enabled",
    "alert_telegram",
];

fn build_env_patch(given: &Map<String, Value>) -> Map<String, Value> {
    let mut patch = Map::new();
    let ok = given
        .get("co2_good_max")
        .or_else(|| given.get("co2_ok_max"));
    if let Some(v) = ok {
        patch.insert("co2_ok_max".into(), v.clone());
    }
    for key in [
        "co2_warn",
        "co2_bad",
        "temp_day_min",
        "temp_day_max",
        "temp_sleep_min",
        "temp_sleep_max",
        "rh_min",
        "rh_max",
        "rh_alert_low",
        "rh_alert_high",
        "alerts_enabled",
        "alert_telegram",
    ] {
        if let Some(v) = given.get(key) {
            patch.insert(key.into(), v.clone());
        }
    }
    let mut window = Map::new();
    if let Some(v) = given.get("night_start") {
        window.insert("start".into(), v.clone());
    }
    if let Some(v) = given.get("night_end") {
        window.insert("end".into(), v.clone());
    }
    if !window.is_empty() {
        patch.insert("night_window".into(), Value::Object(window));
    }
    patch
}

async fn set_environment_settings_entry(
    conn: &mut Conn,
    state: &Arc<AppState>,
    given: &Map<String, Value>,
) -> ToolOutcome {
    let label = "update_settings(section='environment')";
    if let Err(out) = check_route(label, given, ENV_FIELDS, &[]) {
        return out;
    }
    match module_enabled(conn, state, env_settings::MODULE_KEY).await {
        Ok(true) => {}
        Ok(false) => return ToolOutcome::Value(module_disabled(env_settings::MODULE_KEY)),
        Err(o) => return o,
    }
    let patch = build_env_patch(given);
    if patch.is_empty() {
        return ToolOutcome::Value(json!({"error": "nothing to change — pass at least one field"}));
    }
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let saved = match env_settings::set_settings(conn, &Value::Object(patch)).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    ToolOutcome::Value(saved.to_dict())
}

async fn update_settings(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let empty = Map::new();
    let obj = args.as_object().unwrap_or(&empty);
    let section = match obj.get("section") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    let top_given: Map<String, Value> = ["key", "enabled", "rule_id", "active", "values"]
        .iter()
        .filter_map(|k| nonnull(obj, k).map(|v| ((*k).to_string(), v.clone())))
        .collect();

    match section.as_str() {
        "modules" => {
            let label = "update_settings(section='modules')";
            if let Err(out) =
                check_route(label, &top_given, &["key", "enabled"], &["key", "enabled"])
            {
                return out;
            }
            let key = top_given
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let enabled = top_given
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            set_module(state, &key, enabled).await
        }
        "conflict_rule" => {
            let label = "update_settings(section='conflict_rule')";
            let active_raw = nonnull(obj, "active");
            let enabled_raw = nonnull(obj, "enabled");
            let flag = active_raw.or(enabled_raw).cloned();
            let mut given = Map::new();
            if let Some(v) = nonnull(obj, "rule_id") {
                given.insert("rule_id".into(), v.clone());
            }
            if let Some(v) = flag {
                given.insert("active".into(), v);
            }
            if let Some(v) = nonnull(obj, "key") {
                given.insert("key".into(), v.clone());
            }
            if let Some(v) = nonnull(obj, "values") {
                given.insert("values".into(), v.clone());
            }
            if active_raw.is_some() && enabled_raw.is_some() {
                if let Some(v) = enabled_raw {
                    given.insert("enabled".into(), v.clone());
                }
            }
            if let Err(out) = check_route(
                label,
                &given,
                &["rule_id", "active"],
                &["rule_id", "active"],
            ) {
                return out;
            }
            let Some(rule_id) = given.get("rule_id").and_then(strict_i64) else {
                return ToolOutcome::Value(error_json("rule_id must be an integer"));
            };
            let Some(active) = given.get("active").and_then(Value::as_bool) else {
                return ToolOutcome::Value(error_json("active must be a boolean"));
            };
            let mut conn = match state.db.acquire().await {
                Ok(c) => c,
                Err(e) => return core_error_outcome(e),
            };
            match module_enabled(&mut conn, state, "interactions").await {
                Ok(true) => {}
                Ok(false) => return ToolOutcome::Value(module_disabled("interactions")),
                Err(o) => return o,
            }
            if let Err(e) = conn.begin().await {
                return core_error_outcome(e);
            }
            match vitals_platform::conflict_service::toggle_rule(&mut conn, rule_id, active).await {
                Ok(Some(row)) => {
                    if let Err(e) = conn.commit().await {
                        let _ = conn.rollback().await;
                        return core_error_outcome(e);
                    }
                    ToolOutcome::Value(serialize_conflict_rule(&row))
                }
                Ok(None) => {
                    let _ = conn.rollback().await;
                    ToolOutcome::Value(error_json(format!("Conflict rule {rule_id} not found")))
                }
                Err(e) => {
                    let _ = conn.rollback().await;
                    core_error_outcome(e)
                }
            }
        }
        "proactive" => {
            let mut unused: Vec<&str> = ["key", "enabled", "rule_id", "active"]
                .iter()
                .copied()
                .filter(|k| nonnull(obj, k).is_some())
                .collect();
            unused.sort_unstable();
            if !unused.is_empty() {
                return ToolOutcome::Value(error_json(format!(
                    "update_settings(section='proactive') does not take: {}",
                    unused.join(", ")
                )));
            }
            let Some(Value::Object(values)) = nonnull(obj, "values") else {
                return ToolOutcome::Value(error_json(
                    "update_settings(section='proactive') needs: values (dict of changed fields)",
                ));
            };
            let given: Map<String, Value> = values
                .iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            set_proactive_settings_entry(state, &given).await
        }
        "week_template" => {
            let label = "update_settings(section='week_template')";
            let mut unused: Vec<&str> = ["key", "enabled", "rule_id", "active"]
                .iter()
                .copied()
                .filter(|k| nonnull(obj, k).is_some())
                .collect();
            unused.sort_unstable();
            if !unused.is_empty() {
                return ToolOutcome::Value(error_json(format!(
                    "{label} does not take: {}",
                    unused.join(", ")
                )));
            }
            let Some(template) = nonnull(obj, "values") else {
                return ToolOutcome::Value(error_json(format!("{label} needs: values")));
            };
            let mut conn = match state.db.acquire().await {
                Ok(c) => c,
                Err(e) => return core_error_outcome(e),
            };
            match module_enabled(&mut conn, state, "signals").await {
                Ok(true) => {}
                Ok(false) => return ToolOutcome::Value(module_disabled("signals")),
                Err(o) => return o,
            }
            set_week_template_entry(&mut conn, template).await
        }
        "environment" => {
            let mut unused: Vec<&str> = ["key", "enabled", "rule_id", "active"]
                .iter()
                .copied()
                .filter(|k| nonnull(obj, k).is_some())
                .collect();
            unused.sort_unstable();
            if !unused.is_empty() {
                return ToolOutcome::Value(error_json(format!(
                    "update_settings(section='environment') does not take: {}",
                    unused.join(", ")
                )));
            }
            let Some(Value::Object(values)) = nonnull(obj, "values") else {
                return ToolOutcome::Value(error_json(
                    "update_settings(section='environment') needs: values (dict of changed fields)",
                ));
            };
            let given: Map<String, Value> = values
                .iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let mut conn = match state.db.acquire().await {
                Ok(c) => c,
                Err(e) => return core_error_outcome(e),
            };
            set_environment_settings_entry(&mut conn, state, &given).await
        }
        other => ToolOutcome::Value(choice_error(
            "section",
            &Value::String(other.to_string()),
            WRITE_SECTIONS,
        )),
    }
}
