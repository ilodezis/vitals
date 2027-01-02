//! MCP tool handlers for `body_comp` (`log_body_scan`, `get_body_comp`).

use jiff::civil::Date;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_core::enums::Source;
use vitals_core::i18n;
use vitals_core::timeutils::today_local;
use vitals_runtime::AppState;
use vitals_weight::body_scan_service::{self, BodyScan, BodyScanMetric};

use super::common::{
    build_given, check_route, error_value, opt_bool, opt_i64, opt_str, owner_language, parse_date,
    parse_limit, MAX_HISTORY_ITEMS, MAX_LIST_LIMIT,
};
use super::{core_error_outcome, ToolOutcome};

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    match name {
        "log_body_scan" => Some(handle_log_body_scan(args, state).await),
        "get_body_comp" => Some(handle_get_body_comp(args, state).await),
        _ => None,
    }
}

fn date_str(d: Date) -> String {
    d.strftime("%Y-%m-%d").to_string()
}

fn serialize_metric(m: &BodyScanMetric) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(m.id));
    out.insert("scan_id".into(), json!(m.scan_id));
    out.insert("metric_key".into(), json!(m.metric_key));
    out.insert("label".into(), json!(m.label));
    out.insert("value".into(), json!(m.value));
    if let Some(unit) = &m.unit {
        out.insert("unit".into(), json!(unit));
    }
    if let Some(v) = m.ref_low {
        out.insert("ref_low".into(), json!(v));
    }
    if let Some(v) = m.ref_high {
        out.insert("ref_high".into(), json!(v));
    }
    if let Some(segment) = &m.segment {
        out.insert("segment".into(), json!(segment));
    }
    // Row serialization omits unset fields instead of emitting nulls; the
    // model defaults missing categories to "other", so never write a null.
    if !m.category.is_empty() {
        out.insert("category".into(), json!(m.category));
    }
    if m.metric_key == "body_fat_pct" {
        out.insert("body_fat_pct_bia".into(), json!(m.value));
        out.insert("method".into(), json!("bia"));
    }
    Value::Object(out)
}

fn serialize_scan(scan: &BodyScan) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(scan.id));
    if let Some(device) = &scan.device {
        out.insert("device".into(), json!(device));
    }
    if let Some(file_key) = &scan.file_key {
        out.insert("file_key".into(), json!(file_key));
    }
    if let Some(note) = &scan.note {
        out.insert("note".into(), json!(note));
    }
    out.insert("date".into(), json!(date_str(scan.date)));
    out.insert("source".into(), json!(scan.source));
    out.insert(
        "metrics".into(),
        Value::Array(scan.metrics.iter().map(serialize_metric).collect()),
    );
    Value::Object(out)
}

async fn handle_get_body_comp(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let scan_id = match opt_i64(args, "scan_id") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let metric_key = match opt_str(args, "metric_key") {
        Ok(v) => v,
        Err(o) => return o,
    };

    if let Some(scan_id) = scan_id {
        let label = "get_body_comp(scan_id)";
        let given = build_given(
            args,
            &[
                "scan_id",
                "metric_key",
                "segment",
                "start_date",
                "end_date",
                "limit",
            ],
        );
        if let Err(o) = check_route(label, &given, &["scan_id"], &["scan_id"]) {
            return o;
        }
        let mut conn = match state.db.acquire().await {
            Ok(c) => c,
            Err(e) => return core_error_outcome(e),
        };
        return match body_scan_service::get_scan(&mut conn, scan_id).await {
            Ok(Some(scan)) => ToolOutcome::Value(serialize_scan(&scan)),
            Ok(None) => error_value(format!("Body scan {scan_id} not found")),
            Err(e) => core_error_outcome(e),
        };
    }

    if let Some(metric_key) = metric_key {
        let label = "get_body_comp(metric_key)";
        let given = build_given(
            args,
            &["metric_key", "segment", "start_date", "end_date", "limit"],
        );
        if let Err(o) = check_route(
            label,
            &given,
            &["metric_key", "segment", "start_date", "end_date"],
            &["metric_key"],
        ) {
            return o;
        }
        let start = match parse_date(given.get("start_date"), None, "start_date") {
            Ok(v) => v,
            Err(o) => return o,
        };
        let end = match parse_date(given.get("end_date"), None, "end_date") {
            Ok(v) => v,
            Err(o) => return o,
        };
        let segment = match opt_str(args, "segment") {
            Ok(v) => v,
            Err(o) => return o,
        };
        let mut conn = match state.db.acquire().await {
            Ok(c) => c,
            Err(e) => return core_error_outcome(e),
        };
        return match body_scan_service::metric_history(
            &mut conn,
            &metric_key,
            segment.as_deref(),
            start,
            end,
        )
        .await
        {
            Ok(mut rows) => {
                let truncated = rows.len() > MAX_HISTORY_ITEMS;
                if truncated {
                    rows = rows.split_off(rows.len() - MAX_HISTORY_ITEMS);
                }
                ToolOutcome::Value(json!({"history": rows, "truncated": truncated}))
            }
            Err(e) => core_error_outcome(e),
        };
    }

    let label = "get_body_comp";
    let given = build_given(args, &["segment", "start_date", "end_date", "limit"]);
    if let Err(o) = check_route(label, &given, &["start_date", "end_date", "limit"], &[]) {
        return o;
    }
    let start = match parse_date(given.get("start_date"), None, "start_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let end = match parse_date(given.get("end_date"), None, "end_date") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let limit = match parse_limit(args.get("limit"), 100, MAX_LIST_LIMIT) {
        Ok(n) => n as usize,
        Err(o) => return o,
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    let mut scans = match body_scan_service::list_scans(&mut conn, start, end).await {
        Ok(v) => v,
        Err(e) => return core_error_outcome(e),
    };
    scans.truncate(limit);
    ToolOutcome::Value(json!({
        "scans": scans.iter().map(serialize_scan).collect::<Vec<_>>(),
    }))
}

async fn handle_log_body_scan(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let enabled = {
        let mut conn = match state.db.acquire().await {
            Ok(c) => c,
            Err(e) => return core_error_outcome(e),
        };
        let state_map =
            vitals_settings::modules_service::get_enabled_modules(&mut conn, None).await;
        state_map.get("body_comp").copied().unwrap_or(false)
    };
    if !enabled {
        return error_value("module 'body_comp' is disabled");
    }

    let metrics = match args.get("metrics") {
        None | Some(Value::Null) => return ToolOutcome::validation("metrics: Field required"),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                if !item.is_object() {
                    return ToolOutcome::validation("metrics must be a list of objects");
                }
                out.push(item.clone());
            }
            out
        }
        Some(_) => return ToolOutcome::validation("metrics must be a list of objects"),
    };
    let on_date = match parse_date(args.get("on_date"), Some(today_local()), "on_date") {
        Ok(v) => v.unwrap_or_else(today_local),
        Err(o) => return o,
    };
    let device = match opt_str(args, "device") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let note = match opt_str(args, "note") {
        Ok(v) => v,
        Err(o) => return o,
    };
    let override_flag = match opt_bool(args, "override") {
        Ok(v) => v.unwrap_or(false),
        Err(o) => return o,
    };

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let scan = match body_scan_service::save_scan(
        &mut conn,
        on_date,
        device.as_deref(),
        None,
        None,
        &metrics,
        note.as_deref(),
        Source::BodyScan.as_str(),
        override_flag,
    )
    .await
    {
        Ok(scan) => scan,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    let lang = owner_language(&mut conn).await;
    if let Err(e) = i18n::with_lang(lang, body_scan_service::refresh_alerts(&mut conn)).await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    match body_scan_service::get_scan(&mut conn, scan.id).await {
        Ok(Some(full)) => ToolOutcome::Value(serialize_scan(&full)),
        Ok(None) => ToolOutcome::Value(json!({"scan_id": scan.id})),
        Err(e) => core_error_outcome(e),
    }
}
