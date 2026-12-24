//! MCP tool handlers for `signals` (ported from `web/routers/mcp/signals.py`).

use jiff::civil::{Date, Time};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_core::db::{Conn, DbRowHelpers};
use vitals_core::enums::Source;
use vitals_core::errors::CoreResult;
use vitals_core::timeutils::{format_date, today_local};
use vitals_runtime::AppState;
use vitals_signals::signals_service::{self, DayContext, Signal};

use super::common::{
    check_route, choice_error, describe_value, ensure_module_enabled, given_except,
    load_proactive_state, parse_date, parse_limit, MAX_LIST_LIMIT, MAX_SERIES_LIMIT,
};
use super::{core_error_outcome, ToolOutcome};

const MODULE_KEY: &str = "signals";
const LEGAL_ANSWERS: &str =
    "where: [\"office\", \"remote\", \"off\"]; gym: [true, false]; load: [\"light\", \"normal\", \"heavy\"]";

fn format_time_iso(time: Time) -> String {
    let base = time.strftime("%H:%M:%S").to_string();
    let micros = time.subsec_nanosecond() / 1_000;
    if micros == 0 {
        base
    } else {
        format!("{base}.{micros:06}")
    }
}

fn signal_to_json(s: &Signal) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), Value::from(s.id));
    out.insert("kind".into(), Value::String(s.kind.clone()));
    out.insert("key".into(), Value::String(s.key.clone()));
    if let Some(v) = s.value_num {
        out.insert("value_num".into(), json!(v));
    }
    if let Some(v) = &s.unit {
        out.insert("unit".into(), Value::String(v.clone()));
    }
    if let Some(v) = &s.note {
        out.insert("note".into(), Value::String(v.clone()));
    }
    if let Some(t) = s.at_time {
        out.insert("at_time".into(), Value::String(format_time_iso(t)));
    }
    if let Some(v) = s.raw_id {
        out.insert("raw_id".into(), Value::from(v));
    }
    out.insert("batch_id".into(), Value::String(s.batch_id.clone()));
    out.insert("misparse".into(), Value::Bool(s.misparse));
    out.insert("date".into(), Value::String(format_date(s.date)));
    out.insert("source".into(), Value::String(s.source.clone()));
    Value::Object(out)
}

fn day_context_to_json(dc: &DayContext) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), Value::from(dc.id));
    out.insert("answers".into(), dc.answers.clone());
    if let Some(planned) = &dc.planned {
        if !planned.is_null() {
            out.insert("planned".into(), planned.clone());
        }
    }
    out.insert("date".into(), Value::String(format_date(dc.date)));
    out.insert("source".into(), Value::String(dc.source.clone()));
    Value::Object(out)
}

async fn guess_for(conn: &mut Conn, on_date: Date) -> CoreResult<Value> {
    let template = vitals_proactive::day_plan::get_week_template(conn).await?;
    let idx = on_date.weekday().to_monday_zero_offset() as usize;
    let day = vitals_proactive::day_plan::WEEKDAYS
        .get(idx)
        .copied()
        .unwrap_or("mon");
    Ok(template
        .get(day)
        .cloned()
        .unwrap_or_else(|| json!({"where": "office", "gym": false})))
}

async fn record_answers(
    conn: &mut Conn,
    on_date: Date,
    updates: &Map<String, Value>,
) -> CoreResult<DayContext> {
    let existing = signals_service::get_day_context(conn, on_date).await?;
    let mut answers = match existing.as_ref().map(|r| r.answers.clone()) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    for (k, v) in updates {
        answers.insert(k.clone(), v.clone());
    }
    let has_planned = existing
        .as_ref()
        .and_then(|r| r.planned.as_ref())
        .is_some_and(|p| !p.is_null());
    let planned = if has_planned {
        None
    } else {
        Some(guess_for(conn, on_date).await?)
    };
    signals_service::set_day_context(
        conn,
        on_date,
        Value::Object(answers),
        planned,
        Source::Mcp.as_str(),
    )
    .await
}

async fn list_day_context(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
    limit: i64,
) -> CoreResult<Vec<Value>> {
    let mut sql = String::from("SELECT * FROM day_context WHERE 1 = 1");
    let mut params: Vec<vitals_core::SqlVal> = Vec::new();
    if let Some(start) = start {
        sql.push_str(" AND date >= ?");
        params.push(start.into());
    }
    if let Some(end) = end {
        sql.push_str(" AND date <= ?");
        params.push(end.into());
    }
    sql.push_str(" ORDER BY date DESC LIMIT ?");
    params.push(limit.into());
    let rows = conn.query_all(&sql, params).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let mut item = Map::new();
        if let Some(id) = row.int("id") {
            item.insert("id".into(), Value::from(id));
        }
        if let Some(answers) = row.opt_json("answers") {
            item.insert("answers".into(), answers);
        }
        if let Some(planned) = row.opt_json("planned") {
            if !planned.is_null() {
                item.insert("planned".into(), planned);
            }
        }
        if let Some(date) = row.date("date") {
            item.insert("date".into(), Value::String(format_date(date)));
        }
        if let Some(source) = row.opt_str("source") {
            item.insert("source".into(), Value::String(source));
        }
        out.push(Value::Object(item));
    }
    Ok(out)
}

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    match name {
        "get_signals" => Some(get_signals(args, state).await),
        "save_signal" => Some(save_signal(args, state).await),
        _ => None,
    }
}

async fn get_signals(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let view = args
        .get("view")
        .and_then(Value::as_str)
        .unwrap_or("signals")
        .to_string();
    let label = format!("get_signals(view='{view}')");
    let given = given_except(args, "view");

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(err) => return core_error_outcome(err),
    };

    match view.as_str() {
        "signals" => {
            if let Err(out) = check_route(
                &label,
                &given,
                &["start_date", "end_date", "kind", "key", "limit"],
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
            let kind = given
                .get("kind")
                .and_then(Value::as_str)
                .map(|s| s.to_string());
            let key = given
                .get("key")
                .and_then(Value::as_str)
                .map(|s| s.to_string());
            let limit = match parse_limit(given.get("limit"), 200, MAX_SERIES_LIMIT) {
                Ok(v) => v,
                Err(out) => return out,
            };
            match signals_service::list_signals(
                &mut conn,
                key.as_deref(),
                kind.as_deref(),
                start,
                end,
                false,
                limit,
            )
            .await
            {
                Ok(rows) => {
                    ToolOutcome::Value(Value::Array(rows.iter().map(signal_to_json).collect()))
                }
                Err(err) => core_error_outcome(err),
            }
        }
        "day_context" => {
            if let Err(out) = check_route(&label, &given, &["start_date", "end_date", "limit"], &[])
            {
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
            let limit = match parse_limit(given.get("limit"), 100, MAX_LIST_LIMIT) {
                Ok(v) => v,
                Err(out) => return out,
            };
            match list_day_context(&mut conn, start, end, limit).await {
                Ok(rows) => ToolOutcome::Value(Value::Array(rows)),
                Err(err) => core_error_outcome(err),
            }
        }
        "proactive" => {
            if let Err(out) = check_route(&label, &given, &["limit"], &[]) {
                return out;
            }
            let limit = match parse_limit(given.get("limit"), 10, MAX_LIST_LIMIT) {
                Ok(v) => v,
                Err(out) => return out,
            };
            match load_proactive_state(&mut conn, limit).await {
                Ok(v) => ToolOutcome::Value(v),
                Err(err) => core_error_outcome(err),
            }
        }
        other => ToolOutcome::Value(choice_error(
            "view",
            &Value::String(other.to_string()),
            &["signals", "day_context", "proactive"],
        )),
    }
}

async fn save_signal(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    if let Err(out) = ensure_module_enabled(state, MODULE_KEY).await {
        return out;
    }
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(err) => return core_error_outcome(err),
    };

    let entry = args
        .get("entry")
        .and_then(Value::as_str)
        .unwrap_or("signal")
        .to_string();
    let label = format!("save_signal(entry='{entry}')");
    let given = given_except(args, "entry");

    match entry.as_str() {
        "signal" => {
            if let Err(out) = check_route(
                &label,
                &given,
                &[
                    "key",
                    "kind",
                    "value_num",
                    "unit",
                    "at_time",
                    "on_date",
                    "note",
                ],
                &["key", "kind"],
            ) {
                return out;
            }
            let parsed_date = match parse_date(given.get("on_date"), Some(today_local()), "on_date")
            {
                Ok(v) => v.unwrap_or_else(today_local),
                Err(out) => return out,
            };
            let item = json!({
                "kind": given.get("kind").cloned().unwrap_or(Value::Null),
                "key": given.get("key").cloned().unwrap_or(Value::Null),
                "value_num": given.get("value_num").cloned().unwrap_or(Value::Null),
                "unit": given.get("unit").cloned().unwrap_or(Value::Null),
                "note": given.get("note").cloned().unwrap_or(Value::Null),
                "at_time": given.get("at_time").cloned().unwrap_or(Value::Null),
            });
            let items = vec![item];
            if let Err(err) = conn.begin().await {
                return core_error_outcome(err);
            }
            let rows = match signals_service::create_signals(
                &mut conn,
                &items,
                Some(parsed_date),
                Source::Mcp.as_str(),
                None,
                None,
            )
            .await
            {
                Ok(rows) => rows,
                Err(err) => {
                    let _ = conn.rollback().await;
                    return core_error_outcome(err);
                }
            };
            if rows.is_empty() {
                let _ = conn.rollback().await;
                return ToolOutcome::Value(json!({
                    "error": "kind must be state, symptom or exposure, and key must be non-empty"
                }));
            }
            if let Err(err) = conn.commit().await {
                let _ = conn.rollback().await;
                return core_error_outcome(err);
            }
            ToolOutcome::Value(signal_to_json(&rows[0]))
        }
        "misparse" => {
            if let Err(out) = check_route(&label, &given, &["batch_id"], &["batch_id"]) {
                return out;
            }
            let batch_id = given
                .get("batch_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Err(err) = conn.begin().await {
                return core_error_outcome(err);
            }
            let marked = match signals_service::mark_misparse(&mut conn, &batch_id).await {
                Ok(n) => n,
                Err(err) => {
                    let _ = conn.rollback().await;
                    return core_error_outcome(err);
                }
            };
            if let Err(err) = conn.commit().await {
                let _ = conn.rollback().await;
                return core_error_outcome(err);
            }
            ToolOutcome::Value(json!({"marked": marked, "batch_id": batch_id}))
        }
        "day_context" => {
            if let Err(out) = check_route(&label, &given, &["answers", "on_date"], &["answers"]) {
                return out;
            }
            let parsed_date = match parse_date(given.get("on_date"), Some(today_local()), "on_date")
            {
                Ok(v) => v.unwrap_or_else(today_local),
                Err(out) => return out,
            };
            let Some(Value::Object(answers)) = given.get("answers") else {
                return ToolOutcome::Value(json!({
                    "error": format!("answers must contain at least one of — {LEGAL_ANSWERS}")
                }));
            };
            if answers.is_empty() {
                return ToolOutcome::Value(json!({
                    "error": format!("answers must contain at least one of — {LEGAL_ANSWERS}")
                }));
            }
            for (key, value) in answers {
                let valid = match key.as_str() {
                    "where" => matches!(
                        value.as_str(),
                        Some("office") | Some("remote") | Some("off")
                    ),
                    "gym" => value.is_boolean() || matches!(value.as_i64(), Some(0) | Some(1)),
                    "load" => matches!(
                        value.as_str(),
                        Some("light") | Some("normal") | Some("heavy")
                    ),
                    _ => false,
                };
                if !valid {
                    return ToolOutcome::Value(json!({
                        "error": format!(
                            "{key}={} is not a day-context answer — {LEGAL_ANSWERS}",
                            describe_value(value)
                        )
                    }));
                }
            }
            if let Err(err) = conn.begin().await {
                return core_error_outcome(err);
            }
            let row = match record_answers(&mut conn, parsed_date, answers).await {
                Ok(row) => row,
                Err(err) => {
                    let _ = conn.rollback().await;
                    return core_error_outcome(err);
                }
            };
            if let Err(err) = conn.commit().await {
                let _ = conn.rollback().await;
                return core_error_outcome(err);
            }
            ToolOutcome::Value(day_context_to_json(&row))
        }
        other => ToolOutcome::Value(choice_error(
            "entry",
            &Value::String(other.to_string()),
            &["signal", "misparse", "day_context"],
        )),
    }
}
