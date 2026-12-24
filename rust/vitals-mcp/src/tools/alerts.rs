//! MCP tool handlers for `alerts` (ported from `web/routers/mcp/alerts.py`).

use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_core::alerts_service;
use vitals_core::conflict_catalog;
use vitals_core::conflict_engine;
use vitals_core::db::{Conn, DbRow, DbRowHelpers};
use vitals_core::enums::DOMAINS;
use vitals_core::errors::CoreError;
use vitals_core::timeutils::format_iso;
use vitals_runtime::AppState;

use super::common::{check_route, choice_error, error_json, given_except, strict_i64};
use super::{core_error_outcome, ToolOutcome};

fn serialize_alert_row(row: &DbRow) -> Value {
    let mut out = Map::new();
    if let Some(id) = row.int("id") {
        out.insert("id".into(), Value::from(id));
    }
    for key in ["severity", "message", "alert_key"] {
        if let Some(s) = row.opt_str(key) {
            out.insert(key.to_string(), Value::String(s));
        }
    }
    if let Some(value) = row.get("entity_ref") {
        if !value.is_null() {
            out.insert("entity_ref".into(), value.clone());
        }
    }
    for key in ["override_at", "resolved_at"] {
        if let Some(dt) = row.datetime(key) {
            if let Some(text) = format_iso(Some(dt), false, true) {
                out.insert(key.to_string(), Value::String(text));
            }
        }
    }
    Value::Object(out)
}

fn serialize_rule_row(row: &DbRow, firing: bool) -> Value {
    let mut out = Map::new();
    if let Some(id) = row.int("id") {
        out.insert("id".into(), Value::from(id));
    }
    for key in ["code", "rule_type", "domain_a"] {
        if let Some(s) = row.opt_str(key) {
            out.insert(key.to_string(), Value::String(s));
        }
    }
    if let Some(v) = row.opt_json("condition_a") {
        out.insert("condition_a".into(), v);
    }
    if let Some(s) = row.opt_str("domain_b") {
        out.insert("domain_b".into(), Value::String(s));
    }
    if let Some(v) = row.opt_json("condition_b") {
        out.insert("condition_b".into(), v);
    }
    for key in ["severity", "message"] {
        if let Some(s) = row.opt_str(key) {
            out.insert(key.to_string(), Value::String(s));
        }
    }
    if let Some(v) = row.opt_json("params").filter(|v| !v.is_null()) {
        out.insert("params".into(), v);
    }
    for key in ["category", "source", "evidence"] {
        if let Some(s) = row.opt_str(key) {
            out.insert(key.to_string(), Value::String(s));
        }
    }
    if let Some(active) = row.opt_bool("active") {
        out.insert("active".into(), Value::Bool(active));
    }
    out.insert("firing".into(), Value::Bool(firing));
    Value::Object(out)
}

fn violation_view(v: &conflict_engine::Violation) -> Value {
    let mut out = match v.to_dict() {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    out.insert("entities".into(), json!(v.entity_refs));
    Value::Object(out)
}

fn alert_error_outcome(err: CoreError) -> ToolOutcome {
    match core_error_outcome(err) {
        ToolOutcome::Value(v) => ToolOutcome::Value(Value::Array(vec![v])),
        other => other,
    }
}

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    match name {
        "get_alerts" => Some(get_alerts(args, state).await),
        "manage_alerts" => Some(manage_alerts(args, state).await),
        _ => None,
    }
}

async fn get_active_alerts(
    state: &Arc<AppState>,
    domain: Option<String>,
) -> Result<Vec<Value>, CoreError> {
    let mut conn = state.db.acquire().await?;
    // Strictly read-only: alerts are refreshed on write paths and by the scheduler.
    let rows = alerts_service::list_active(&mut conn, domain.as_deref()).await?;
    Ok(rows.iter().map(serialize_alert_row).collect())
}

async fn list_conflict_rules(
    state: &Arc<AppState>,
    domain: Option<String>,
    category: Option<String>,
) -> Result<Vec<Value>, CoreError> {
    let mut conn = state.db.acquire().await?;
    let rows = vitals_platform::conflict_service::list_rules_with_firing(
        &mut conn,
        domain.as_deref(),
        category.as_deref(),
    )
    .await?;
    Ok(rows
        .into_iter()
        .map(|(row, firing)| serialize_rule_row(&row, firing))
        .collect())
}

async fn check_conflicts(
    state: &Arc<AppState>,
    domain: String,
    payload: Value,
) -> Result<Vec<Value>, CoreError> {
    if !DOMAINS.contains(&domain.as_str()) {
        let mut sorted: Vec<&str> = DOMAINS.to_vec();
        sorted.sort_unstable();
        return Ok(vec![json!({
            "error": format!("Unknown domain '{domain}'. Use one of: {}", sorted.join(", "))
        })]);
    }
    let mut conn = state.db.acquire().await?;
    let payload = if domain == "supplements" {
        match payload {
            Value::Object(mut map) => {
                let key_truthy = map.get("key").map(is_truthy).unwrap_or(false);
                if key_truthy && !map.contains_key("ref") {
                    let key = match map.get("key") {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => format!("{other}"),
                        None => String::new(),
                    };
                    map.insert("ref".into(), Value::String(format!("supplement:{key}")));
                }
                Value::Object(map)
            }
            other => other,
        }
    } else {
        payload
    };
    let violations = conflict_engine::evaluate(&mut conn, &domain, Some(payload), false).await?;
    Ok(violations.iter().map(violation_view).collect())
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

async fn check_supplement_conflicts(
    state: &Arc<AppState>,
    supplement_name: String,
) -> Result<Vec<Value>, CoreError> {
    let key = conflict_catalog::normalize_ingredient(&supplement_name);
    let mut conn = state.db.acquire().await?;
    let payload = json!({
        "key": key,
        "name": supplement_name,
        "active": true,
        "ref": format!("supplement:{key}"),
    });
    let violations =
        conflict_engine::evaluate(&mut conn, "supplements", Some(payload), false).await?;
    Ok(violations.iter().map(violation_view).collect())
}

async fn get_alerts(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let view = args
        .get("view")
        .and_then(Value::as_str)
        .unwrap_or("active")
        .to_string();
    let label = format!("get_alerts(view='{view}')");
    let given = given_except(args, "view");

    match view.as_str() {
        "active" => {
            if let Err(ToolOutcome::Value(err)) = check_route(&label, &given, &["domain"], &[]) {
                return ToolOutcome::Value(Value::Array(vec![err]));
            }
            let domain = given
                .get("domain")
                .and_then(Value::as_str)
                .map(|s| s.to_string());
            match get_active_alerts(state, domain).await {
                Ok(items) => ToolOutcome::Value(Value::Array(items)),
                Err(err) => alert_error_outcome(err),
            }
        }
        "rules" => {
            if let Err(ToolOutcome::Value(err)) =
                check_route(&label, &given, &["domain", "category"], &[])
            {
                return ToolOutcome::Value(Value::Array(vec![err]));
            }
            let domain = given
                .get("domain")
                .and_then(Value::as_str)
                .map(|s| s.to_string());
            let category = given
                .get("category")
                .and_then(Value::as_str)
                .map(|s| s.to_string());
            match list_conflict_rules(state, domain, category).await {
                Ok(items) => ToolOutcome::Value(Value::Array(items)),
                Err(err) => alert_error_outcome(err),
            }
        }
        "check" => {
            if let Err(ToolOutcome::Value(err)) = check_route(
                &label,
                &given,
                &["domain", "payload"],
                &["domain", "payload"],
            ) {
                return ToolOutcome::Value(Value::Array(vec![err]));
            }
            let domain = given
                .get("domain")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let payload = given.get("payload").cloned().unwrap_or(Value::Null);
            match check_conflicts(state, domain, payload).await {
                Ok(items) => ToolOutcome::Value(Value::Array(items)),
                Err(err) => alert_error_outcome(err),
            }
        }
        "supplement" => {
            if let Err(ToolOutcome::Value(err)) =
                check_route(&label, &given, &["supplement_name"], &["supplement_name"])
            {
                return ToolOutcome::Value(Value::Array(vec![err]));
            }
            let name = given
                .get("supplement_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            match check_supplement_conflicts(state, name).await {
                Ok(items) => ToolOutcome::Value(Value::Array(items)),
                Err(err) => alert_error_outcome(err),
            }
        }
        other => ToolOutcome::Value(Value::Array(vec![choice_error(
            "view",
            &Value::String(other.to_string()),
            &["active", "rules", "check", "supplement"],
        )])),
    }
}

async fn resolve_alert(state: &Arc<AppState>, alert_id: i64) -> ToolOutcome {
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(err) => return core_error_outcome(err),
    };
    if let Err(err) = conn.begin().await {
        return core_error_outcome(err);
    }
    match alerts_service::resolve_alert(&mut conn, alert_id).await {
        Ok(Some(row)) => {
            if let Err(err) = conn.commit().await {
                let _ = conn.rollback().await;
                return core_error_outcome(err);
            }
            ToolOutcome::Value(serialize_alert_row(&row))
        }
        Ok(None) => {
            let _ = conn.rollback().await;
            ToolOutcome::Value(error_json(format!("Alert {alert_id} not found")))
        }
        Err(err) => {
            let _ = conn.rollback().await;
            core_error_outcome(err)
        }
    }
}

async fn override_alert(state: &Arc<AppState>, alert_id: i64) -> ToolOutcome {
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(err) => return core_error_outcome(err),
    };
    if let Err(err) = conn.begin().await {
        return core_error_outcome(err);
    }
    match alerts_service::override_alert(&mut conn, alert_id).await {
        Ok(Some(row)) => {
            if let Err(err) = conn.commit().await {
                let _ = conn.rollback().await;
                return core_error_outcome(err);
            }
            ToolOutcome::Value(serialize_alert_row(&row))
        }
        Ok(None) => {
            let _ = conn.rollback().await;
            ToolOutcome::Value(error_json(format!("Alert {alert_id} not found")))
        }
        Err(err) => {
            let _ = conn.rollback().await;
            core_error_outcome(err)
        }
    }
}

async fn resolve_all_alerts(
    state: &Arc<AppState>,
    domain: Option<String>,
    confirm: bool,
) -> ToolOutcome {
    let mut conn: Conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(err) => return core_error_outcome(err),
    };
    if confirm {
        if let Err(err) = conn.begin().await {
            return core_error_outcome(err);
        }
    }
    let active = match alerts_service::list_active(&mut conn, domain.as_deref()).await {
        Ok(rows) => rows,
        Err(err) => {
            if confirm {
                let _ = conn.rollback().await;
            }
            return core_error_outcome(err);
        }
    };
    let count = active.len();
    if !confirm {
        let samples: Vec<String> = active
            .iter()
            .take(5)
            .map(|a| a.opt_str("message").unwrap_or_default())
            .collect();
        let domain_arg = match domain.as_deref() {
            Some(d) => format!(", \"domain\": {d:?}"),
            None => String::new(),
        };
        let hint = format!(
            "To resolve all {count} active alerts, call manage_alerts with {{\"action\": \"resolve_all\"{domain_arg}, \"confirm\": true}}."
        );
        return ToolOutcome::Value(json!({
            "preview": true,
            "confirm_required": true,
            "action": "resolve_all",
            "domain": domain,
            "count": count,
            "sample_messages": samples,
            "hint": hint,
        }));
    }
    if let Err(err) = alerts_service::resolve_all(&mut conn, domain.as_deref()).await {
        let _ = conn.rollback().await;
        return core_error_outcome(err);
    }
    if let Err(err) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(err);
    }
    ToolOutcome::Value(json!({"resolved": count, "domain": domain}))
}

async fn manage_alerts(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let label = format!("manage_alerts(action='{action}')");
    let given = given_except(args, "action");

    match action.as_str() {
        "resolve" => {
            if let Err(out) = check_route(&label, &given, &["alert_id"], &["alert_id"]) {
                return out;
            }
            let Some(alert_id) = given.get("alert_id").and_then(strict_i64) else {
                return ToolOutcome::Value(error_json("alert_id must be an integer"));
            };
            resolve_alert(state, alert_id).await
        }
        "override" => {
            if let Err(out) = check_route(&label, &given, &["alert_id"], &["alert_id"]) {
                return out;
            }
            let Some(alert_id) = given.get("alert_id").and_then(strict_i64) else {
                return ToolOutcome::Value(error_json("alert_id must be an integer"));
            };
            override_alert(state, alert_id).await
        }
        "resolve_all" => {
            if let Err(out) = check_route(&label, &given, &["domain", "confirm"], &[]) {
                return out;
            }
            let domain = given
                .get("domain")
                .and_then(Value::as_str)
                .map(|s| s.to_string());
            let confirm = given
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            resolve_all_alerts(state, domain, confirm).await
        }
        other => ToolOutcome::Value(choice_error(
            "action",
            &Value::String(other.to_string()),
            &["resolve", "override", "resolve_all"],
        )),
    }
}
