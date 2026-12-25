//! MCP tool handlers for `profile` (ported from `web/routers/mcp/profile.py`).

use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_core::errors::CoreError;
use vitals_runtime::AppState;
use vitals_settings::modules_service::{self, ModuleToggleError};
use vitals_settings::profile_store;
use vitals_settings::weight_phase::{self, WeightPhase};

use super::common::{describe_value, fmt_num, opt_f64, opt_i64, opt_str, opt_str_list};
use super::{core_error_outcome, ToolOutcome};

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    if name != "update_user_profile" {
        return None;
    }
    Some(update_user_profile(args, state).await)
}

fn parse_num(saved: &std::collections::BTreeMap<String, String>, key: &str) -> Option<f64> {
    saved.get(key).and_then(|s| s.trim().parse::<f64>().ok())
}

fn parse_int(saved: &std::collections::BTreeMap<String, String>, key: &str) -> Option<i64> {
    saved
        .get(key)
        .and_then(|s| s.trim().parse::<f64>().ok())
        .map(|f| f as i64)
}

/// The owner's profile as Settings holds it — height, sex, age, timezone,
/// goals, program — and the nutrition goals (protein target, calorie corridor).
pub async fn get_user_profile(state: &Arc<AppState>) -> Result<Value, CoreError> {
    let mut conn = state.db.acquire().await?;
    let profile = profile_store::read_profile(&mut conn).await?;
    let nutrition = profile_store::read_nutrition_goals(&mut conn).await?;
    let phase = weight_phase::get(&mut conn).await?;
    let cfg = state.config();

    let goals_raw = profile.get("user_goals").cloned().unwrap_or_default();
    let goals: Vec<String> = goals_raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    let goals = if goals.is_empty() {
        cfg.user_goals.clone()
    } else {
        goals
    };
    let program = profile
        .get("user_program")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| cfg.user_program.clone());
    let height_cm = parse_num(&profile, "height_cm").unwrap_or(cfg.height_cm);
    let age = parse_int(&profile, "user_age").unwrap_or(cfg.user_age);
    let sex = profile
        .get("sex")
        .cloned()
        .unwrap_or_else(|| cfg.sex.clone());
    let timezone = profile
        .get("timezone")
        .cloned()
        .unwrap_or_else(|| cfg.timezone.clone());

    let protein = parse_num(&nutrition, "nutrition_protein_target_g")
        .unwrap_or(cfg.nutrition_protein_target_g);
    let cal_min =
        parse_int(&nutrition, "nutrition_calories_min").unwrap_or(cfg.nutrition_calories_min);
    let cal_max =
        parse_int(&nutrition, "nutrition_calories_max").unwrap_or(cfg.nutrition_calories_max);

    Ok(json!({
        "height_cm": height_cm,
        "sex": sex,
        "age": age,
        "timezone": timezone,
        "goals": goals,
        "program": program,
        "weight_phase": phase.to_json(),
        "nutrition_goals": {
            "protein_target_g": protein,
            "calories_min": cal_min,
            "calories_max": cal_max,
        },
    }))
}

async fn update_user_profile(args: &Value, state: &Arc<AppState>) -> ToolOutcome {
    let height_cm = match opt_f64(args, "height_cm") {
        Ok(v) => v,
        Err(out) => return out,
    };
    let age = match opt_i64(args, "age") {
        Ok(v) => v,
        Err(out) => return out,
    };
    let sex = match opt_str(args, "sex") {
        Ok(v) => v,
        Err(out) => return out,
    };
    let timezone = match opt_str(args, "timezone") {
        Ok(v) => v,
        Err(out) => return out,
    };
    let program = match opt_str(args, "program") {
        Ok(v) => v,
        Err(out) => return out,
    };
    let goals = match opt_str_list(args, "goals") {
        Ok(v) => v,
        Err(out) => return out,
    };
    let protein_target_g = match opt_f64(args, "protein_target_g") {
        Ok(v) => v,
        Err(out) => return out,
    };
    let calories_min = match opt_i64(args, "calories_min") {
        Ok(v) => v,
        Err(out) => return out,
    };
    let calories_max = match opt_i64(args, "calories_max") {
        Ok(v) => v,
        Err(out) => return out,
    };

    let phase_mode = match opt_str(args, "weight_phase") {
        Ok(v) => v,
        Err(out) => return out,
    };
    let (weight_min_kg, weight_max_kg) = match (
        opt_f64(args, "weight_min_kg"),
        opt_f64(args, "weight_max_kg"),
    ) {
        (Ok(min), Ok(max)) => (min, max),
        (Err(out), _) | (_, Err(out)) => return out,
    };
    if phase_mode.is_none() && (weight_min_kg.is_some() || weight_max_kg.is_some()) {
        return ToolOutcome::Value(json!({
            "error": "weight_min_kg and weight_max_kg go with weight_phase=\"maintain\""
        }));
    }
    let phase = match phase_mode
        .map(|mode| WeightPhase::new(&mode, weight_min_kg, weight_max_kg))
        .transpose()
    {
        Ok(phase) => phase,
        Err(e) => return core_error_outcome(e),
    };

    let cfg = state.config();
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    let validation: Result<(), String> = (|| {
        let bounded = |name: &str, value: Option<f64>, low: f64, high: f64| -> Result<(), String> {
            if let Some(v) = value {
                if !(low..=high).contains(&v) {
                    return Err(format!(
                        "{name} must be between {} and {}",
                        fmt_num(low),
                        fmt_num(high)
                    ));
                }
            }
            Ok(())
        };
        bounded("height_cm", height_cm, 100.0, 250.0)?;
        bounded("age", age.map(|v| v as f64), 10.0, 120.0)?;
        bounded("protein_target_g", protein_target_g, 0.0, 500.0)?;
        bounded(
            "calories_min",
            calories_min.map(|v| v as f64),
            500.0,
            8000.0,
        )?;
        bounded(
            "calories_max",
            calories_max.map(|v| v as f64),
            500.0,
            8000.0,
        )?;
        if let Some(ref s) = sex {
            if s != "male" && s != "female" {
                return Err("sex must be one of male, female".to_string());
            }
        }
        if let Some(ref tz) = timezone {
            if !profile_store::is_valid_timezone(tz.trim()) {
                return Err(format!(
                    "unknown timezone {} — use an IANA name",
                    describe_value(&Value::String(tz.clone()))
                ));
            }
        }
        if let Some(ref list) = goals {
            if list.iter().any(|g| g.contains(',')) {
                return Err("a goal cannot contain a comma".to_string());
            }
        }
        Ok(())
    })();
    if let Err(msg) = validation {
        return ToolOutcome::Value(json!({"error": msg}));
    }
    let stored = match profile_store::read_nutrition_goals(&mut conn).await {
        Ok(v) => v,
        Err(e) => return core_error_outcome(e),
    };
    let stored_min = stored
        .get("nutrition_calories_min")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .map(|f| f as i64)
        .unwrap_or(cfg.nutrition_calories_min);
    let stored_max = stored
        .get("nutrition_calories_max")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .map(|f| f as i64)
        .unwrap_or(cfg.nutrition_calories_max);
    let low = calories_min.unwrap_or(stored_min);
    let high = calories_max.unwrap_or(stored_max);
    if low > high {
        return ToolOutcome::Value(json!({
            "error": format!("calories_min ({low}) is above calories_max ({high})")
        }));
    }

    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let profile_update = profile_store::ProfileUpdate {
        height_cm: height_cm.map(fmt_num),
        sex,
        user_age: age.map(|v| v.to_string()),
        timezone: timezone.clone(),
        user_program: program,
        user_goals: goals.map(|list| {
            list.iter()
                .map(|g| g.trim())
                .filter(|g| !g.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        }),
    };
    let nutrition_update = profile_store::NutritionGoalsUpdate {
        nutrition_protein_target_g: protein_target_g.map(fmt_num),
        nutrition_calories_min: calories_min.map(|v| v.to_string()),
        nutrition_calories_max: calories_max.map(|v| v.to_string()),
    };
    let mut written = match profile_store::apply_profile(&mut conn, &profile_update).await {
        Ok(w) => w,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    match profile_store::apply_nutrition_goals(&mut conn, &nutrition_update).await {
        Ok(w) => written.extend(w),
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    }
    if let Some(phase) = &phase {
        if let Err(e) = vitals_therapy::glp1_service::change_weight_phase(&mut conn, phase).await {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    }
    if written.is_empty() && phase.is_none() {
        let _ = conn.rollback().await;
        return ToolOutcome::Value(json!({
            "error": "nothing to change — pass at least one field"
        }));
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    drop(conn);
    if written.contains_key("VITALS_TIMEZONE") {
        let _ = state.reload_scheduler().await;
    }
    match get_user_profile(state).await {
        Ok(v) => ToolOutcome::Value(v),
        Err(e) => core_error_outcome(e),
    }
}

/// Returns which optional domains are enabled, plus the core and optional keys.
pub async fn get_modules(state: &Arc<AppState>) -> Result<Value, CoreError> {
    let mut conn = state.db.acquire().await?;
    let enabled = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let mut core: Vec<&str> = modules_service::CORE_KEYS.to_vec();
    core.sort_unstable();
    let mut optional: Vec<&str> = modules_service::OPTIONAL_KEYS.to_vec();
    optional.sort_unstable();
    Ok(json!({
        "enabled": enabled,
        "core": core,
        "optional": optional,
    }))
}

const MODULE_DATA_DESCRIPTIONS: &[(&str, &str)] = &[
    (
        "environment",
        "air quality, CO2, temperature, humidity readings",
    ),
    ("hevy", "workout logs, exercises, sets, and volume"),
    ("nutrition", "food and meal logs, calories, macronutrients"),
    ("glp1", "GLP-1 injection logs and side effects"),
    ("hrt", "hormone replacement therapy logs"),
    (
        "genetics",
        "genetic traits, SNP markers, and carrier status",
    ),
    ("supplements", "supplement regimes, intake logs, and timing"),
    ("skincare", "skincare routines and products"),
    (
        "interactions",
        "drug and supplement interactions and conflicts",
    ),
    (
        "signals",
        "free-text capture logs and proactive Telegram bot alerts",
    ),
    (
        "body_comp",
        "BIA scans (InBody/MedAss) and body composition metrics",
    ),
    ("timeline", "chronological health event journal"),
];

/// Enables or disables an optional module (core modules are locked).
pub async fn set_module(state: &Arc<AppState>, key: &str, enabled: bool) -> ToolOutcome {
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error_outcome(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error_outcome(e);
    }
    let state_map = match modules_service::set_module_enabled(
        &mut conn,
        Some(&state.redis),
        key,
        enabled,
    )
    .await
    {
        Ok(v) => v,
        Err(ModuleToggleError::UnknownModule(k)) => {
            let _ = conn.rollback().await;
            return ToolOutcome::Value(json!({"error": format!("unknown module '{k}'")}));
        }
        Err(ModuleToggleError::CoreModule(k)) => {
            let _ = conn.rollback().await;
            return ToolOutcome::Value(json!({
                "error": format!("module '{k}' is core and cannot be disabled")
            }));
        }
        Err(ModuleToggleError::Db(e)) => {
            let _ = conn.rollback().await;
            return core_error_outcome(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error_outcome(e);
    }
    let _ = state.reload_scheduler().await;
    let action = if enabled { "enabled" } else { "disabled" };
    let desc = MODULE_DATA_DESCRIPTIONS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, d)| *d)
        .unwrap_or_else(|| "");
    let desc = if desc.is_empty() {
        // Match Python's f"{key} domain data" fallback.
        format!("{key} domain data")
    } else {
        desc.to_string()
    };
    let impact = if enabled {
        "now visible in"
    } else {
        "hidden from"
    };
    let note = format!(
        "Module '{key}' {action}. Its data ({desc}) is {impact} today, snapshot, and navigation."
    );
    let enabled_json: Map<String, Value> = state_map
        .into_iter()
        .map(|(k, v)| (k, Value::Bool(v)))
        .collect();
    ToolOutcome::Value(json!({
        "enabled": enabled_json,
        "module": key,
        "status": action,
        "note": note,
    }))
}
