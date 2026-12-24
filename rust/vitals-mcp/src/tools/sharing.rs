//! MCP tool handlers for `sharing`: weekly digests, doctor reports and saved
//! charts (ported from `web/routers/mcp/sharing.py`).

use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::Arc;
use vitals_core::db::DbRowHelpers;
use vitals_core::errors::CoreError;
use vitals_core::timeutils::{format_iso_dt, today_local};
use vitals_platform::chart_data_service;
use vitals_platform::chart_registry;
use vitals_platform::custom_charts_service;
use vitals_platform::share_service;
use vitals_runtime::AppState;
use vitals_settings::{language_service, modules_service};
use vitals_signals::timeline_service;

use super::common::{
    choice_error, error_value, opt_str_list, parse_limit, strict_i64, MAX_LIST_LIMIT,
};
use super::ToolOutcome;

const DIGEST_DAILY_LIMIT: i64 = 5;

fn arg_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(|s| s.to_string())
}

fn arg_i64(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(strict_i64)
}

fn arg_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn core_err_outcome(err: CoreError) -> ToolOutcome {
    super::core_error_outcome(err)
}

fn serialize_digest(row: &vitals_proactive::digest_service::WeeklyDigest) -> Value {
    let mut out = Map::new();
    out.insert("id".to_string(), json!(row.id));
    out.insert("kind".to_string(), json!(row.kind));
    out.insert("content".to_string(), json!(row.content));
    if let Some(ctx) = &row.context_json {
        out.insert("context_json".to_string(), ctx.clone());
    }
    if let Some(model) = &row.model {
        out.insert("model".to_string(), json!(model));
    }
    out.insert(
        "date".to_string(),
        json!(row.date.strftime("%Y-%m-%d").to_string()),
    );
    out.insert("source".to_string(), json!(row.source));
    Value::Object(out)
}

async fn weekly_digests(state: &Arc<AppState>, limit: i64) -> Result<Value, CoreError> {
    let mut conn = state.db.acquire().await?;
    let rows = vitals_proactive::digest_service::list_digests(&mut conn, limit, "weekly").await?;
    Ok(Value::Array(rows.iter().map(serialize_digest).collect()))
}

async fn get_shared_reports_value(state: &Arc<AppState>) -> Result<Value, CoreError> {
    let mut conn = state.db.acquire().await?;
    let enabled = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let mut data = share_service::collect(&mut conn, Some(&enabled)).await?;
    if let Some(reports) = data.get_mut("reports").and_then(Value::as_array_mut) {
        for r in reports {
            if let Some(obj) = r.as_object_mut() {
                obj.remove("token");
            }
        }
    }
    Ok(data)
}

async fn overlays_for_chart(
    conn: &mut vitals_core::db::Conn,
    chart: &Value,
    with_supplements: bool,
) -> Result<Vec<Value>, CoreError> {
    let mut domains: Vec<String> = Vec::new();
    if let Some(series) = chart.get("series").and_then(Value::as_array) {
        for s in series {
            if let Some(domain) = s.get("domain").and_then(Value::as_str) {
                if !domain.is_empty() && !domains.iter().any(|d| d == domain) {
                    domains.push(domain.to_string());
                }
            }
        }
    }
    let mut seen: HashSet<(String, Option<String>, String)> = HashSet::new();
    let mut merged = Vec::new();
    for domain in domains {
        for overlay in
            timeline_service::overlays_for(conn, &domain, None, None, with_supplements).await?
        {
            let start = overlay
                .get("start")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let end = overlay
                .get("end")
                .and_then(Value::as_str)
                .map(str::to_string);
            let label = overlay
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if seen.insert((start, end, label)) {
                merged.push(overlay);
            }
        }
    }
    Ok(merged)
}

async fn get_saved_charts_value(
    state: &Arc<AppState>,
    chart_id: Option<String>,
    include_catalog: bool,
) -> Result<Value, CoreError> {
    let mut conn = state.db.acquire().await?;
    let enabled = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let lang = language_service::get_language(&mut conn, Some(&state.redis)).await;
    let mut result = Map::new();
    match chart_id {
        None => {
            let charts = custom_charts_service::list_charts(&mut conn, Some(&state.redis)).await;
            result.insert("charts".to_string(), Value::Array(charts));
        }
        Some(chart_id) => {
            let Some(chart) =
                custom_charts_service::get_chart(&mut conn, &chart_id, Some(&state.redis)).await
            else {
                return Ok(json!({"error": format!("Chart '{chart_id}' not found")}));
            };
            let timeline_on = enabled.get("timeline").copied().unwrap_or(false);
            let overlays = if timeline_on {
                let with_supplements = enabled.get("supplements").copied().unwrap_or(false);
                overlays_for_chart(&mut conn, &chart, with_supplements).await?
            } else {
                Vec::new()
            };
            let series = chart_data_service::resolve_chart_series(&mut conn, &chart, &lang).await?;
            result.insert(
                "chart".to_string(),
                json!({
                    "id": chart.get("id").cloned().unwrap_or(Value::Null),
                    "name": chart.get("name").cloned().unwrap_or(Value::Null),
                    "normalize": chart.get("normalize").and_then(Value::as_bool).unwrap_or(false),
                    "series": series,
                    "overlays": overlays,
                }),
            );
        }
    }
    if include_catalog {
        let catalog = chart_data_service::build_catalog(&mut conn, &enabled, &lang).await?;
        result.insert("catalog".to_string(), catalog);
    }
    Ok(Value::Object(result))
}

async fn handle_get_reports(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let view = arg_str(args, "view").unwrap_or_else(|| "digests".to_string());
    let limit = match parse_limit(args.get("limit"), 5, MAX_LIST_LIMIT) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let has_limit = args.get("limit").is_some_and(|v| !v.is_null());
    let chart_id = arg_str(args, "chart_id");
    let include_catalog = arg_bool(args, "include_catalog");
    let label = format!("get_reports(view='{view}')");
    match view.as_str() {
        "digests" => {
            let mut unused: Vec<&str> = Vec::new();
            if chart_id.is_some() {
                unused.push("chart_id");
            }
            if include_catalog.is_some() {
                unused.push("include_catalog");
            }
            if !unused.is_empty() {
                unused.sort();
                return error_value(format!("{label} does not take: {}", unused.join(", ")));
            }
            match weekly_digests(state, limit).await {
                Ok(rows) if rows.is_array() => ToolOutcome::Value(json!({"digests": rows})),
                Ok(other) => ToolOutcome::Value(other),
                Err(e) => core_err_outcome(e),
            }
        }
        "shared" => {
            let mut unused: Vec<&str> = Vec::new();
            if has_limit {
                unused.push("limit");
            }
            if chart_id.is_some() {
                unused.push("chart_id");
            }
            if include_catalog.is_some() {
                unused.push("include_catalog");
            }
            if !unused.is_empty() {
                unused.sort();
                return error_value(format!("{label} does not take: {}", unused.join(", ")));
            }
            match get_shared_reports_value(state).await {
                Ok(v) => ToolOutcome::Value(v),
                Err(e) => core_err_outcome(e),
            }
        }
        "charts" => {
            if has_limit {
                return error_value(format!("{label} does not take: limit"));
            }
            match get_saved_charts_value(state, chart_id, include_catalog.unwrap_or(false)).await {
                Ok(v) => ToolOutcome::Value(v),
                Err(e) => core_err_outcome(e),
            }
        }
        _ => ToolOutcome::Value(choice_error(
            "view",
            &Value::String(view),
            &["digests", "shared", "charts"],
        )),
    }
}

async fn handle_create_saved_chart(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let name = arg_str(args, "name").unwrap_or_default();
    let Some(series) = args.get("series").and_then(Value::as_array) else {
        return error_value("series must be a list of series objects");
    };
    let normalize = arg_bool(args, "normalize").unwrap_or(false);
    let mut clean: Vec<Value> = Vec::new();
    for item in series {
        let Some(obj) = item.as_object() else {
            return error_value("every series needs a metric_key");
        };
        let metric_key = match obj.get("metric_key").and_then(Value::as_str) {
            Some(k) if !k.is_empty() => k.to_string(),
            _ => return error_value("every series needs a metric_key"),
        };
        let Some(field) = chart_registry::get(&metric_key) else {
            return error_value(format!("unknown metric_key '{metric_key}'"));
        };
        let domain = match obj.get("domain").and_then(Value::as_str) {
            Some(d) if !d.is_empty() => d.to_string(),
            _ => field.domain.to_string(),
        };
        let param = obj.get("param").cloned().unwrap_or(Value::Null);
        let label = obj.get("label").cloned().unwrap_or(Value::Null);
        clean.push(json!({
            "domain": domain,
            "metric_key": metric_key,
            "param": param,
            "label": label,
        }));
    }
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_err_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_err_outcome(e);
    }
    match custom_charts_service::create_chart(
        &mut conn,
        &name,
        &clean,
        normalize,
        Some(&state.redis),
    )
    .await
    {
        Ok(chart) => {
            if let Err(e) = conn.commit().await {
                return core_err_outcome(e);
            }
            ToolOutcome::Value(chart)
        }
        Err(e) => {
            let _ = conn.rollback().await;
            core_err_outcome(e)
        }
    }
}

pub(crate) async fn delete_saved_chart(
    state: &Arc<AppState>,
    chart_id: &str,
) -> Result<Value, CoreError> {
    let mut conn = state.db.acquire().await?;
    conn.begin().await?;
    let ok =
        match custom_charts_service::delete_chart(&mut conn, chart_id, Some(&state.redis)).await {
            Ok(v) => v,
            Err(e) => {
                let _ = conn.rollback().await;
                return Err(e);
            }
        };
    conn.commit().await?;
    Ok(json!({"deleted": ok, "chart_id": chart_id}))
}

pub(crate) async fn revoke_shared_report(
    state: &Arc<AppState>,
    report_id: i64,
) -> Result<Value, CoreError> {
    let mut conn = state.db.acquire().await?;
    conn.begin().await?;
    let row = match share_service::get_report(&mut conn, report_id).await {
        Ok(r) => r,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(e);
        }
    };
    let Some(row) = row else {
        let _ = conn.rollback().await;
        return Ok(json!({"error": format!("Shared report {report_id} not found")}));
    };
    if row.opt_datetime("revoked_at").is_some() {
        let _ = conn.rollback().await;
        return Ok(json!({"error": format!("Shared report {report_id} is already revoked")}));
    }
    if let Err(e) = share_service::revoke(&mut conn, report_id).await {
        let _ = conn.rollback().await;
        return Err(e);
    }
    conn.commit().await?;
    Ok(json!({"revoked": true, "id": report_id}))
}

async fn handle_generate_digest_now(state: &Arc<AppState>, period_days: i64) -> ToolOutcome {
    let cfg = vitals_proactive::llm::load_config();
    if cfg.openrouter_api_key.is_empty() {
        return error_value("LLM not configured — set VITALS_OPENROUTER_API_KEY");
    }
    let quota_key = format!("mcp:digest_quota:{}", today_local().strftime("%Y-%m-%d"));
    let used = state.redis.incr_ex(&quota_key, 86400).await;
    if used > DIGEST_DAILY_LIMIT {
        return error_value(format!(
            "Digest generation has already run {DIGEST_DAILY_LIMIT} times today. The quota resets at midnight."
        ));
    }
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_err_outcome(e),
    };
    let _lang = language_service::get_language(&mut conn, Some(&state.redis)).await;
    if let Err(e) = conn.begin().await {
        return core_err_outcome(e);
    }
    let client = vitals_proactive::llm::llm_client();
    let row = match vitals_proactive::digest_service::generate_digest(
        &mut conn,
        &client,
        None,
        period_days,
        "manual",
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_err_outcome(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_err_outcome(e);
    }
    ToolOutcome::Value(serialize_digest(&row))
}

async fn handle_create_shared_report(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let title = arg_str(args, "title")
        .unwrap_or_default()
        .trim()
        .to_string();
    if title.is_empty() {
        return error_value("title is required");
    }
    let mut wanted: Vec<String> = match opt_str_list(args, "domains") {
        Ok(v) => v.unwrap_or_default(),
        Err(e) => return e,
    };
    let preset_opt = arg_str(args, "preset");
    let mut labs_flagged_only = arg_bool(args, "labs_flagged_only").unwrap_or(false);
    let period = arg_str(args, "period").unwrap_or_else(|| "90".to_string());
    let period_start = arg_str(args, "period_start");
    let period_end = arg_str(args, "period_end");
    let expires_days = arg_i64(args, "expires_days").unwrap_or(30);
    let note = arg_str(args, "note");
    let confirm = arg_bool(args, "confirm").unwrap_or(false);

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_err_outcome(e),
    };
    let enabled = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;

    if let Some(preset) = preset_opt.as_deref().filter(|p| !p.is_empty()) {
        let Some((_, domains, flagged)) = share_service::PRESETS
            .iter()
            .find(|(key, _, _)| *key == preset)
        else {
            let names: Vec<&str> = share_service::PRESETS.iter().map(|(k, _, _)| *k).collect();
            return error_value(format!(
                "unknown preset '{preset}' — use {}",
                names.join(", ")
            ));
        };
        wanted.extend(domains.iter().map(|d| (*d).to_string()));
        labs_flagged_only = labs_flagged_only || *flagged;
    }
    let chosen = share_service::resolve_domains(&wanted, Some(&enabled));
    if chosen.is_empty() {
        return error_value(format!(
            "at least one available domain is required — choose from {}",
            share_service::available_domains(Some(&enabled)).join(", ")
        ));
    }
    let (start, end) = match share_service::resolve_period(
        &mut conn,
        &period,
        period_start.as_deref(),
        period_end.as_deref(),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return core_err_outcome(e),
    };

    if !confirm {
        let preset_value = preset_opt.clone().map(Value::String).unwrap_or(Value::Null);
        let hint = format!(
            "To publish this shared report, call create_report with {{\"kind\": \"shared\", \"title\": {title:?}, \"domains\": {chosen:?}, \"confirm\": true}}."
        );
        return ToolOutcome::Value(json!({
            "preview": true,
            "confirm_required": true,
            "action": "create_shared_report",
            "title": title,
            "domains": chosen,
            "preset": preset_value,
            "period_start": start.strftime("%Y-%m-%d").to_string(),
            "period_end": end.strftime("%Y-%m-%d").to_string(),
            "expires_days": expires_days,
            "labs_flagged_only": labs_flagged_only,
            "warning": "Publishes an outward-facing report containing medical data. Call with confirm=true to create.",
            "hint": hint,
        }));
    }

    let req = share_service::CreateReportRequest {
        title: title.clone(),
        domains: chosen.clone(),
        period_start: start,
        period_end: end,
        expires_days,
        note,
        labs_flagged_only,
        preset: preset_opt.clone(),
        enabled: Some(enabled),
    };
    if let Err(e) = conn.begin().await {
        return core_err_outcome(e);
    }
    let _lang = language_service::get_language(&mut conn, Some(&state.redis)).await;
    let created = match share_service::create_report(&mut conn, &req).await {
        Ok(c) => c,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_err_outcome(e);
        }
    };
    let snapshot = created.row.opt_json("snapshot").unwrap_or(Value::Null);
    let has_blocks = snapshot
        .get("blocks")
        .and_then(Value::as_object)
        .map(|m| !m.is_empty())
        .unwrap_or(false);
    if !has_blocks {
        let _ = conn.rollback().await;
        return error_value("No data found for the selected domains and period");
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_err_outcome(e);
    }
    let id = created.row.int("id").unwrap_or(0);
    let token = created.row.str("token").unwrap_or_default();
    let expires_at = created
        .row
        .opt_datetime("expires_at")
        .map(|dt| format_iso_dt(dt, false, true))
        .unwrap_or_default();
    ToolOutcome::Value(json!({
        "id": id,
        "url": format!("/r/{token}"),
        "password": created.password,
        "domains": chosen,
        "period_start": start.strftime("%Y-%m-%d").to_string(),
        "period_end": end.strftime("%Y-%m-%d").to_string(),
        "expires_at": expires_at,
    }))
}

async fn handle_create_report(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let kind = arg_str(args, "kind").unwrap_or_else(|| "digest".to_string());
    if kind != "digest" && kind != "shared" {
        return ToolOutcome::Value(choice_error(
            "kind",
            &Value::String(kind),
            &["digest", "shared"],
        ));
    }
    let label = format!("create_report(kind={kind:?})");
    if kind == "digest" {
        let accepted = ["period_days"];
        let keys = [
            "period_days",
            "title",
            "domains",
            "preset",
            "period",
            "period_start",
            "period_end",
            "expires_days",
            "labs_flagged_only",
            "note",
            "confirm",
        ];
        let mut unused: Vec<&str> = keys
            .iter()
            .filter(|k| !accepted.contains(k))
            .filter(|k| !matches!(args.get(**k), None | Some(Value::Null)))
            .copied()
            .collect();
        if !unused.is_empty() {
            unused.sort();
            return error_value(format!("{label} does not take: {}", unused.join(", ")));
        }
        let period_days = arg_i64(args, "period_days").unwrap_or(7);
        return handle_generate_digest_now(state, period_days).await;
    }
    handle_create_shared_report(args, state).await
}

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    Some(match name {
        "create_saved_chart" => handle_create_saved_chart(args, state).await,
        "get_reports" => handle_get_reports(args, state).await,
        "create_report" => handle_create_report(args, state).await,
        _ => return None,
    })
}
