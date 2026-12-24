//! MCP tool handlers for `skincare` (`get_skincare`, `save_skincare`).

use jiff::civil::Date;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use vitals_care::skincare_service::{
    self, ProductInput, SkincareCheck, SkincareLog, SkincareObservation, SkincareProduct,
    ACTIVE_FLAGS, SLOTS,
};
use vitals_core::errors::CoreError;
use vitals_core::timeutils::{format_iso, today_local};
use vitals_runtime::AppState;

use super::common::{
    arg_present, arg_value, choice_error, ensure_module_enabled, error_value, opt_bool, opt_i64,
    opt_str, opt_str_list, parse_date, parse_limit, MAX_LIST_LIMIT,
};
use super::ToolOutcome;

const SKINCARE_RANGE_MAX_DAYS: i64 = 31;
const SKINCARE_TIMES: &[&str] = &["morning", "evening", "both"];
const SKINCARE_CLEARABLE: &[&str] = &[
    "active_ingredient",
    "description",
    "usage_instructions",
    "usage_morning",
    "usage_evening",
    "step",
    "active_flag",
];
const SKINCARE_STEP_RANGE: (i64, i64) = (1, 99);

const PRODUCT_ADD_KEYS: &[&str] = &[
    "name",
    "type",
    "default_time",
    "schedule_days",
    "active_ingredient",
    "active_flag",
    "description",
    "usage_instructions",
    "usage_morning",
    "usage_evening",
    "step",
    "active",
];
const PRODUCT_UPDATE_KEYS: &[&str] = &[
    "product_id",
    "name",
    "type",
    "default_time",
    "schedule_days",
    "active_ingredient",
    "active_flag",
    "description",
    "usage_instructions",
    "usage_morning",
    "usage_evening",
    "step",
    "active",
    "clear",
];
const CHECK_KEYS: &[&str] = &["product_id", "slot", "done", "on_date", "override"];
const NOTE_KEYS: &[&str] = &["slot", "text", "on_date"];
const OBSERVATION_KEYS: &[&str] = &["on_date", "inflammation", "pih", "zone", "note"];
const SAVE_ARG_KEYS: &[&str] = &[
    "entry",
    "product_id",
    "slot",
    "done",
    "on_date",
    "text",
    "name",
    "type",
    "default_time",
    "schedule_days",
    "active_ingredient",
    "active_flag",
    "description",
    "usage_instructions",
    "usage_morning",
    "usage_evening",
    "step",
    "active",
    "clear",
    "inflammation",
    "pih",
    "zone",
    "note",
    "override",
];

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    match name {
        "get_skincare" => Some(get_skincare(args, state).await),
        "save_skincare" => Some(save_skincare(args, state).await),
        _ => None,
    }
}

fn schedule_days_error() -> ToolOutcome {
    error_value("schedule_days are weekday numbers 0..6 (Monday=1 … Saturday=6, Sunday=0)")
}

fn arg_schedule_days(args: &Value) -> Result<Option<Vec<i64>>, ToolOutcome> {
    match arg_value(args, "schedule_days") {
        None => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::Number(n) => match n.as_i64() {
                        Some(v) => out.push(v),
                        None => return Err(schedule_days_error()),
                    },
                    _ => return Err(schedule_days_error()),
                }
            }
            let set: BTreeSet<i64> = out.into_iter().collect();
            Ok(Some(set.into_iter().collect()))
        }
        Some(_) => Err(schedule_days_error()),
    }
}

fn format_day(d: Date) -> String {
    d.strftime("%Y-%m-%d").to_string()
}

// ── Row serialization (Python `serialize_row` conventions) ───────────────────

fn serialize_product(p: &SkincareProduct) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(p.id));
    m.insert("name".into(), json!(p.name));
    m.insert("type".into(), json!(p.r#type));
    if let Some(v) = &p.active_ingredient {
        m.insert("active_ingredient".into(), json!(v));
    }
    if let Some(v) = &p.description {
        m.insert("description".into(), json!(v));
    }
    if let Some(v) = &p.usage_instructions {
        m.insert("usage_instructions".into(), json!(v));
    }
    if let Some(v) = &p.usage_morning {
        m.insert("usage_morning".into(), json!(v));
    }
    if let Some(v) = &p.usage_evening {
        m.insert("usage_evening".into(), json!(v));
    }
    if let Some(v) = p.step {
        m.insert("step".into(), json!(v));
    }
    m.insert("default_time".into(), json!(p.default_time));
    m.insert("schedule_days".into(), json!(p.schedule_days));
    m.insert("active".into(), json!(p.active));
    if let Some(v) = &p.active_flag {
        m.insert("active_flag".into(), json!(v));
    }
    Value::Object(m)
}

fn serialize_observation(o: &SkincareObservation) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(o.id));
    m.insert("date".into(), json!(format_day(o.date)));
    m.insert("source".into(), json!(o.source));
    if let Some(v) = o.inflammation {
        m.insert("inflammation".into(), json!(v));
    }
    if let Some(v) = o.pih {
        m.insert("pih".into(), json!(v));
    }
    if let Some(v) = &o.zone {
        m.insert("zone".into(), json!(v));
    }
    if let Some(v) = &o.note {
        m.insert("note".into(), json!(v));
    }
    Value::Object(m)
}

fn serialize_log(row: &SkincareLog) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(row.id));
    m.insert("date".into(), json!(format_day(row.date)));
    m.insert("source".into(), json!(row.source));
    for (flag, value) in [
        ("retinoid", row.retinoid),
        ("azelaic", row.azelaic),
        ("peel", row.peel),
        ("niacinamide_spf", row.niacinamide_spf),
        ("moisturizer", row.moisturizer),
        ("vitamin_c", row.vitamin_c),
        ("benzoyl_peroxide", row.benzoyl_peroxide),
    ] {
        m.insert(flag.to_string(), json!(value));
    }
    if let Some(v) = &row.note {
        m.insert("note".into(), json!(v));
    }
    Value::Object(m)
}

fn serialize_check(row: &SkincareCheck) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(row.id));
    m.insert("date".into(), json!(format_day(row.date)));
    m.insert("source".into(), json!(row.source));
    if let Some(v) = row.product_id {
        m.insert("product_id".into(), json!(v));
    }
    m.insert("product_name".into(), json!(row.product_name));
    m.insert("slot".into(), json!(row.slot));
    if let Some(v) = &row.active_flag {
        m.insert("active_flag".into(), json!(v));
    }
    if let Some(v) = format_iso(Some(row.done_at), false, true) {
        m.insert("done_at".into(), json!(v));
    }
    Value::Object(m)
}

// ── get_skincare ─────────────────────────────────────────────────────────────

async fn get_skincare(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let view = match args.get("view") {
        None | Some(Value::Null) => "routine".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => {
            return ToolOutcome::Value(choice_error("view", other, &["routine", "history"]));
        }
    };
    if view != "routine" && view != "history" {
        return ToolOutcome::Value(choice_error(
            "view",
            &Value::String(view),
            &["routine", "history"],
        ));
    }

    if view == "routine" {
        if arg_present(args, "limit") {
            return error_value("get_skincare(view='routine') does not take: limit");
        }
        let start = match parse_date(args.get("start_date"), None, "start_date") {
            Ok(v) => v,
            Err(outcome) => return outcome,
        };
        let end = match parse_date(args.get("end_date"), None, "end_date") {
            Ok(v) => v,
            Err(outcome) => return outcome,
        };
        return get_skincare_routine(state, start, end).await;
    }

    let start = match parse_date(args.get("start_date"), None, "start_date") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let end = match parse_date(args.get("end_date"), None, "end_date") {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    let limit = match parse_limit(args.get("limit"), 100, MAX_LIST_LIMIT) {
        Ok(v) => v,
        Err(outcome) => return outcome,
    };
    get_skincare_logs(state, start, end, limit).await
}

async fn get_skincare_routine(
    state: &Arc<AppState>,
    start: Option<Date>,
    end: Option<Date>,
) -> ToolOutcome {
    let mut conn = match state.db.acquire().await {
        Ok(conn) => conn,
        Err(err) => return crate::tools::core_error_outcome(err),
    };
    let today = match skincare_service::today(&mut conn).await {
        Ok(d) => d,
        Err(err) => return crate::tools::core_error_outcome(err),
    };
    let (start, end) = match (start, end) {
        (None, None) => (today, today),
        (Some(s), None) => (s, if s > today { s } else { today }),
        (None, Some(e)) => (e, e),
        (Some(s), Some(e)) => (s, e),
    };
    if end < start {
        return ToolOutcome::value(json!({ "error": "end_date is before start_date" }));
    }
    if end.duration_since(start).as_hours() / 24 >= SKINCARE_RANGE_MAX_DAYS {
        return ToolOutcome::value(json!({
            "error": format!("at most {SKINCARE_RANGE_MAX_DAYS} days per call — narrow the range")
        }));
    }
    let products = match skincare_service::list_products(&mut conn, false).await {
        Ok(rows) => rows,
        Err(err) => return crate::tools::core_error_outcome(err),
    };
    let days = match skincare_service::plans_between(&mut conn, start, end).await {
        Ok(days) => days,
        Err(err) => return crate::tools::core_error_outcome(err),
    };
    let product_values: Vec<Value> = products.iter().map(serialize_product).collect();
    ToolOutcome::value(json!({
        "today": format_day(today),
        "products": product_values,
        "days": days,
        "flags": ACTIVE_FLAGS,
    }))
}

async fn get_skincare_logs(
    state: &Arc<AppState>,
    start: Option<Date>,
    end: Option<Date>,
    limit: i64,
) -> ToolOutcome {
    let mut conn = match state.db.acquire().await {
        Ok(conn) => conn,
        Err(err) => return crate::tools::core_error_outcome(err),
    };
    let (checks, observations, logs) =
        match skincare_service::history_between(&mut conn, start, end, limit).await {
            Ok(rows) => rows,
            Err(err) => return crate::tools::core_error_outcome(err),
        };

    ToolOutcome::value(json!({
        "checks": checks.iter().map(serialize_check).collect::<Vec<_>>(),
        "observations": observations.iter().map(serialize_observation).collect::<Vec<_>>(),
        "day_flags": logs.iter().map(serialize_log).collect::<Vec<_>>(),
    }))
}

// ── save_skincare ────────────────────────────────────────────────────────────

async fn save_skincare(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    if let Err(outcome) = ensure_module_enabled(state, "skincare").await {
        return outcome;
    }

    let entry = match args.get("entry") {
        None | Some(Value::Null) => "check".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => {
            return ToolOutcome::Value(choice_error(
                "entry",
                other,
                &["product", "check", "note", "observation"],
            ));
        }
    };
    let choices = ["product", "check", "note", "observation"];
    if !choices.contains(&entry.as_str()) {
        return ToolOutcome::Value(choice_error("entry", &Value::String(entry), &choices));
    }

    let label = format!("save_skincare(entry='{entry}')");
    let present: Vec<&str> = SAVE_ARG_KEYS
        .iter()
        .copied()
        .filter(|k| *k != "entry" && arg_present(args, k))
        .collect();

    let editing_product = entry == "product" && arg_present(args, "product_id");
    let (allowed, required): (&[&str], &[&str]) = match entry.as_str() {
        "product" if editing_product => (PRODUCT_UPDATE_KEYS, &["product_id"]),
        "product" => (PRODUCT_ADD_KEYS, &["name", "type"]),
        "check" => (CHECK_KEYS, &["slot"]),
        "note" => (NOTE_KEYS, &["slot", "text"]),
        "observation" => (OBSERVATION_KEYS, &[]),
        _ => unreachable!(),
    };

    let mut unused: Vec<&str> = present
        .iter()
        .copied()
        .filter(|k| !allowed.contains(k))
        .collect();
    unused.sort_unstable();
    if !unused.is_empty() {
        return ToolOutcome::value(json!({
            "error": format!("{label} does not take: {}", unused.join(", "))
        }));
    }
    let mut missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|k| !present.contains(k))
        .collect();
    missing.sort_unstable();
    if !missing.is_empty() {
        return ToolOutcome::value(json!({
            "error": format!("{label} needs: {}", missing.join(", "))
        }));
    }

    match entry.as_str() {
        "product" if editing_product => {
            let product_id = match opt_i64(args, "product_id") {
                Ok(Some(v)) => v,
                Ok(None) => return error_value("product_id is required"),
                Err(outcome) => return outcome,
            };
            update_skincare_product(state, product_id, args).await
        }
        "product" => add_skincare_product(state, args).await,
        "check" => set_skincare_check(state, args).await,
        "note" => set_skincare_note(state, args).await,
        "observation" => log_skincare_observation(state, args).await,
        _ => unreachable!(),
    }
}

fn validate_schedule(
    default_time: Option<&str>,
    schedule_days: Option<&[i64]>,
    active_flag: Option<&str>,
    step: Option<i64>,
) -> Result<(), String> {
    let (low, high) = SKINCARE_STEP_RANGE;
    if let Some(value) = step {
        if !(low..=high).contains(&value) {
            return Err(format!("step must be between {low} and {high}"));
        }
    }
    if let Some(time) = default_time {
        if !SKINCARE_TIMES.contains(&time) {
            return Err(format!(
                "default_time must be one of {}",
                SKINCARE_TIMES.join(", ")
            ));
        }
    }
    if let Some(days) = schedule_days {
        if days.iter().any(|d| !(0..=6).contains(d)) {
            return Err(
                "schedule_days are weekday numbers 0..6 (Monday=1 … Saturday=6, Sunday=0)"
                    .to_string(),
            );
        }
    }
    if let Some(flag) = active_flag {
        if !ACTIVE_FLAGS.contains(&flag) {
            return Err(format!(
                "active_flag must be one of {} (or left out / cleared for a product no rule concerns)",
                ACTIVE_FLAGS.join(", ")
            ));
        }
    }
    Ok(())
}

async fn add_skincare_product(state: &Arc<AppState>, args: &Value) -> ToolOutcome {
    macro_rules! take {
        ($expr:expr) => {
            match $expr {
                Ok(v) => v,
                Err(outcome) => return outcome,
            }
        };
    }

    let raw_name = take!(opt_str(args, "name")).unwrap_or_default();
    let raw_type = take!(opt_str(args, "type")).unwrap_or_default();
    let name = raw_name.trim().to_string();
    let type_val = raw_type.trim().to_string();
    if name.is_empty() || type_val.is_empty() {
        return ToolOutcome::value(json!({ "error": "name and type are required" }));
    }
    let default_time =
        take!(opt_str(args, "default_time")).unwrap_or_else(|| "evening".to_string());
    let schedule_days = match take!(arg_schedule_days(args)) {
        Some(days) => days,
        None => (0..7).collect(),
    };
    let active_ingredient = take!(opt_str(args, "active_ingredient"));
    let active_flag = take!(opt_str(args, "active_flag"));
    let description = take!(opt_str(args, "description"));
    let usage_instructions = take!(opt_str(args, "usage_instructions"));
    let usage_morning = take!(opt_str(args, "usage_morning"));
    let usage_evening = take!(opt_str(args, "usage_evening"));
    let step = take!(opt_i64(args, "step"));
    let active = take!(opt_bool(args, "active")).unwrap_or(true);

    if let Err(msg) = validate_schedule(
        Some(&default_time),
        Some(&schedule_days),
        active_flag.as_deref(),
        step,
    ) {
        return ToolOutcome::value(json!({ "error": msg }));
    }

    let mut conn = match state.db.acquire().await {
        Ok(conn) => conn,
        Err(err) => return crate::tools::core_error_outcome(err),
    };
    if let Err(err) = conn.begin().await {
        return crate::tools::core_error_outcome(err);
    }
    let input = ProductInput {
        name,
        r#type: type_val,
        active_ingredient,
        description,
        usage_instructions,
        default_time,
        schedule_days,
        active,
        active_flag,
        usage_morning,
        usage_evening,
        step,
    };
    let row = match skincare_service::add_product(&mut conn, &input).await {
        Ok(row) => row,
        Err(err) => {
            let _ = conn.rollback().await;
            return crate::tools::core_error_outcome(err);
        }
    };
    if let Err(err) = conn.commit().await {
        let _ = conn.rollback().await;
        return crate::tools::core_error_outcome(err);
    }
    ToolOutcome::value(serialize_product(&row))
}

async fn update_skincare_product(
    state: &Arc<AppState>,
    product_id: i64,
    args: &Value,
) -> ToolOutcome {
    macro_rules! take {
        ($expr:expr) => {
            match $expr {
                Ok(v) => v,
                Err(outcome) => return outcome,
            }
        };
    }

    let clear_list = take!(opt_str_list(args, "clear")).unwrap_or_default();
    let mut unknown: Vec<String> = clear_list
        .iter()
        .filter(|field| !SKINCARE_CLEARABLE.contains(&field.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    unknown.dedup();
    if !unknown.is_empty() {
        return error_value(format!(
            "cannot clear {} — clearable: {}",
            super::common::describe_list(&unknown),
            SKINCARE_CLEARABLE.join(", ")
        ));
    }

    let schedule_days = take!(arg_schedule_days(args));
    let default_time = take!(opt_str(args, "default_time"));
    let active_flag = take!(opt_str(args, "active_flag"));
    let step = take!(opt_i64(args, "step"));
    if let Err(msg) = validate_schedule(
        default_time.as_deref(),
        schedule_days.as_deref(),
        active_flag.as_deref(),
        step,
    ) {
        return error_value(msg);
    }

    let name = take!(opt_str(args, "name"));
    let type_val = take!(opt_str(args, "type"));
    if name.as_deref().is_some_and(|v| v.trim().is_empty())
        || type_val.as_deref().is_some_and(|v| v.trim().is_empty())
    {
        return error_value("name and type cannot be empty");
    }
    let active_ingredient = take!(opt_str(args, "active_ingredient"));
    let description = take!(opt_str(args, "description"));
    let usage_instructions = take!(opt_str(args, "usage_instructions"));
    let usage_morning = take!(opt_str(args, "usage_morning"));
    let usage_evening = take!(opt_str(args, "usage_evening"));
    let active = take!(opt_bool(args, "active"));

    let mut conn = match state.db.acquire().await {
        Ok(conn) => conn,
        Err(err) => return crate::tools::core_error_outcome(err),
    };
    if let Err(err) = conn.begin().await {
        return crate::tools::core_error_outcome(err);
    }
    let existing = match skincare_service::get_product(&mut conn, product_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = conn.rollback().await;
            return ToolOutcome::value(json!({
                "error": format!("Skincare product {product_id} not found")
            }));
        }
        Err(err) => {
            let _ = conn.rollback().await;
            return crate::tools::core_error_outcome(err);
        }
    };

    let merged_name = match name {
        Some(v) => v.trim().to_string(),
        None => existing.name.clone(),
    };
    let merged_type = match type_val {
        Some(v) => v.trim().to_string(),
        None => existing.r#type.clone(),
    };
    let mut merged = ProductInput {
        name: merged_name,
        r#type: merged_type,
        active_ingredient: active_ingredient.or(existing.active_ingredient.clone()),
        description: description.or(existing.description.clone()),
        usage_instructions: usage_instructions.or(existing.usage_instructions.clone()),
        default_time: default_time.unwrap_or_else(|| existing.default_time.clone()),
        schedule_days: schedule_days.unwrap_or_else(|| existing.schedule_days.clone()),
        active: active.unwrap_or(existing.active),
        active_flag: active_flag.or(existing.active_flag.clone()),
        usage_morning: usage_morning.or(existing.usage_morning.clone()),
        usage_evening: usage_evening.or(existing.usage_evening.clone()),
        step: step.or(existing.step),
    };

    for field in &clear_list {
        match field.as_str() {
            "active_ingredient" => merged.active_ingredient = None,
            "description" => merged.description = None,
            "usage_instructions" => merged.usage_instructions = None,
            "usage_morning" => merged.usage_morning = None,
            "usage_evening" => merged.usage_evening = None,
            "step" => merged.step = None,
            "active_flag" => merged.active_flag = None,
            _ => {}
        }
    }

    let row = match skincare_service::update_product(&mut conn, product_id, &merged).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = conn.rollback().await;
            return ToolOutcome::value(json!({
                "error": format!("Skincare product {product_id} not found")
            }));
        }
        Err(err) => {
            let _ = conn.rollback().await;
            return crate::tools::core_error_outcome(err);
        }
    };
    if let Err(err) = conn.commit().await {
        let _ = conn.rollback().await;
        return crate::tools::core_error_outcome(err);
    }
    ToolOutcome::value(serialize_product(&row))
}

async fn set_skincare_check(state: &Arc<AppState>, args: &Value) -> ToolOutcome {
    macro_rules! take {
        ($expr:expr) => {
            match $expr {
                Ok(v) => v,
                Err(outcome) => return outcome,
            }
        };
    }

    let slot = take!(opt_str(args, "slot")).unwrap_or_default();
    let product_id = take!(opt_i64(args, "product_id"));
    let done = take!(opt_bool(args, "done")).unwrap_or(true);
    let override_conflict = take!(opt_bool(args, "override")).unwrap_or(false);
    let parsed_on_date = take!(parse_date(args.get("on_date"), None, "on_date"));

    if !SLOTS.contains(&slot.as_str()) {
        return ToolOutcome::value(json!({
            "error": format!("slot must be one of {}", SLOTS.join(", "))
        }));
    }
    if product_id.is_none() && !done {
        return ToolOutcome::value(json!({
            "error": "a whole slot can only be ticked, not unticked — pass product_id"
        }));
    }

    let mut conn = match state.db.acquire().await {
        Ok(conn) => conn,
        Err(err) => return crate::tools::core_error_outcome(err),
    };
    let parsed_date = match parsed_on_date {
        Some(d) => d,
        None => match skincare_service::today(&mut conn).await {
            Ok(d) => d,
            Err(err) => return crate::tools::core_error_outcome(err),
        },
    };
    if let Err(err) = conn.begin().await {
        return crate::tools::core_error_outcome(err);
    }
    let outcome = match product_id {
        None => {
            skincare_service::complete_slot(&mut conn, parsed_date, &slot, override_conflict, "mcp")
                .await
        }
        Some(pid) => {
            skincare_service::set_check(
                &mut conn,
                parsed_date,
                pid,
                &slot,
                done,
                override_conflict,
                "mcp",
            )
            .await
        }
    };
    let violations = match outcome {
        Ok(violations) => violations,
        Err(err) => {
            let _ = conn.rollback().await;
            if let (Some(pid), CoreError::NotFound(_)) = (product_id, &err) {
                return ToolOutcome::value(json!({
                    "error": format!("Skincare product {pid} not found")
                }));
            }
            return crate::tools::core_error_outcome(err);
        }
    };
    if let Err(err) = conn.commit().await {
        let _ = conn.rollback().await;
        return crate::tools::core_error_outcome(err);
    }
    let plan = match skincare_service::plan_for(&mut conn, parsed_date).await {
        Ok(plan) => plan,
        Err(err) => return crate::tools::core_error_outcome(err),
    };
    let mut out = Map::new();
    out.insert("date".into(), json!(format_day(parsed_date)));
    if let Value::Object(map) = plan {
        for (key, value) in map {
            out.insert(key, value);
        }
    }
    if !violations.is_empty() {
        out.insert(
            "warnings".into(),
            Value::Array(violations.iter().map(|v| v.to_dict()).collect()),
        );
    }
    ToolOutcome::value(Value::Object(out))
}

async fn set_skincare_note(state: &Arc<AppState>, args: &Value) -> ToolOutcome {
    macro_rules! take {
        ($expr:expr) => {
            match $expr {
                Ok(v) => v,
                Err(outcome) => return outcome,
            }
        };
    }

    let slot = take!(opt_str(args, "slot")).unwrap_or_default();
    let text = take!(opt_str(args, "text")).unwrap_or_default();
    let parsed_on_date = take!(parse_date(args.get("on_date"), None, "on_date"));

    if !SLOTS.contains(&slot.as_str()) {
        return ToolOutcome::value(json!({
            "error": format!("slot must be one of {}", SLOTS.join(", "))
        }));
    }

    let mut conn = match state.db.acquire().await {
        Ok(conn) => conn,
        Err(err) => return crate::tools::core_error_outcome(err),
    };
    let parsed_date = match parsed_on_date {
        Some(d) => d,
        None => match skincare_service::today(&mut conn).await {
            Ok(d) => d,
            Err(err) => return crate::tools::core_error_outcome(err),
        },
    };
    if let Err(err) = conn.begin().await {
        return crate::tools::core_error_outcome(err);
    }
    if let Err(err) =
        skincare_service::set_note(&mut conn, parsed_date, &slot, Some(&text), "mcp").await
    {
        let _ = conn.rollback().await;
        return crate::tools::core_error_outcome(err);
    }
    if let Err(err) = conn.commit().await {
        let _ = conn.rollback().await;
        return crate::tools::core_error_outcome(err);
    }
    let plan = match skincare_service::plan_for(&mut conn, parsed_date).await {
        Ok(plan) => plan,
        Err(err) => return crate::tools::core_error_outcome(err),
    };
    let mut out = Map::new();
    out.insert("date".into(), json!(format_day(parsed_date)));
    if let Value::Object(map) = plan {
        for (key, value) in map {
            out.insert(key, value);
        }
    }
    ToolOutcome::value(Value::Object(out))
}

async fn log_skincare_observation(state: &Arc<AppState>, args: &Value) -> ToolOutcome {
    macro_rules! take {
        ($expr:expr) => {
            match $expr {
                Ok(v) => v,
                Err(outcome) => return outcome,
            }
        };
    }

    let parsed_on_date = take!(parse_date(args.get("on_date"), None, "on_date"));
    let inflammation = take!(opt_i64(args, "inflammation"));
    let pih = take!(opt_i64(args, "pih"));
    let zone = take!(opt_str(args, "zone"));
    let note = take!(opt_str(args, "note"));
    let parsed_date = parsed_on_date.unwrap_or_else(today_local);

    let mut conn = match state.db.acquire().await {
        Ok(conn) => conn,
        Err(err) => return crate::tools::core_error_outcome(err),
    };
    if let Err(err) = conn.begin().await {
        return crate::tools::core_error_outcome(err);
    }
    let row = match skincare_service::add_observation(
        &mut conn,
        parsed_date,
        inflammation,
        pih,
        zone.as_deref(),
        note.as_deref(),
    )
    .await
    {
        Ok(row) => row,
        Err(err) => {
            let _ = conn.rollback().await;
            return crate::tools::core_error_outcome(err);
        }
    };
    if let Err(err) = conn.commit().await {
        let _ = conn.rollback().await;
        return crate::tools::core_error_outcome(err);
    }
    ToolOutcome::value(serialize_observation(&row))
}
