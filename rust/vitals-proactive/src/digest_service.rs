//! Period AI digest service — versioned cross-domain context + narrative.
//!
//! Ported from `vitals/services/digest_service.py`.

use std::collections::{BTreeMap, HashMap, HashSet};

use jiff::civil::{Date, DateTime};
use jiff::ToSpan;
use serde_json::{json, Map, Value};

use vitals_care::{skincare_service, supplements_service};
use vitals_core::alerts_service;
use vitals_core::body_metrics::{self, HEADLINE_KEYS};
use vitals_core::conflict_registrations::owner_today;
use vitals_core::db::{Conn, Db, DbRow, DbRowHelpers, SqlVal};
use vitals_core::enums::Source;
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::i18n;
use vitals_core::params;
use vitals_core::timeutils::{db_now, format_datetime, today_local};
use vitals_environment::environment_context;
use vitals_environment::settings as environment_settings;
use vitals_fitness::{hevy_service, nutrition_service};
use vitals_garmin::garmin_service;
use vitals_garmin::models::{GarminActivity, GarminDaily};
use vitals_integrations::llm::{CompleteOptions, LlmClient};
use vitals_labs::labs_service;
use vitals_labs::models::{lab_marker_from_row, lab_result_from_row, LabMarker, LabResult};
use vitals_settings::{modules_service, weight_phase};
use vitals_signals::{signals_service, timeline_service};
use vitals_therapy::{glp1_service, hrt_cycle_service, hrt_service};

use crate::llm::{load_config, Llm};
use crate::util::{mean_opt, round1, round2, round3, truthy, value_as_f64};

type LabTrendSeries = Vec<((String, Option<String>), Vec<LabResult>)>;

pub const DIGEST_MAX_TOKENS: u32 = 16000;
pub const _DIGEST_MAX_TOKENS: u32 = DIGEST_MAX_TOKENS;
pub const _SIGNALS_PER_DAY: i64 = 50;
pub const _BODY_MEASUREMENT_LIMIT: i64 = 6;
pub const _BODY_SCAN_LIMIT: usize = 3;
pub const _GARMIN_ACTIVITY_LIMIT: usize = 500;
pub const _HEVY_SESSION_LIMIT: usize = 300;
pub const _TREATMENT_EVENT_LIMIT: usize = 500;
pub const _SKINCARE_EVENT_LIMIT: usize = 500;
pub const _LAB_HISTORY_PER_MARKER: usize = 3;
pub const _GENETICS_LIMIT: usize = 200;
pub const _MEDICAL_RECORD_LIMIT: usize = 10;
pub const _MEDICAL_RECORD_DAYS: i64 = 180;
/// Longest text field of one medical record in the context, in characters.
pub const _MEDICAL_TEXT_CHARS: usize = 600;
pub const _TIMELINE_LIMIT: usize = 200;

pub const CONTEXT_SCHEMA_VERSION: i64 = 2;
pub const REPORT_MODE_CLOSED: &str = "closed_period";
pub const REPORT_MODE_BRIEF: &str = "daily_brief";
pub const MIN_PERIOD_DAYS: i64 = 1;
pub const MAX_PERIOD_DAYS: i64 = 90;
pub const DIGEST_DOMAIN: &str = "milestones";

pub const DIGEST_SYSTEM: &str = include_str!("prompts/digest_system_ru.txt");
pub const DIGEST_SYSTEM_EN: &str = include_str!("prompts/digest_system_en.txt");

const REPORT_BODY_METRIC_KEYS: &[&str] = &[
    "weight",
    "skeletal_muscle_mass",
    "body_fat_mass",
    "body_fat_pct",
    "lean_body_mass",
    "fat_free_mass",
    "protein",
    "minerals",
    "total_body_water",
    "intracellular_water",
    "extracellular_water",
    "ecw_tbw_ratio",
    "visceral_fat_area",
    "visceral_fat_level",
    "phase_angle",
    "inbody_score",
    "bmr",
    "waist_hip_ratio",
];

pub const DOMAIN_MODULE: &[(&str, &str)] = &[
    ("weight", "weight"),
    ("body_comp", "body_comp"),
    ("glp1", "glp1"),
    ("supplements", "supplements"),
    ("genetics", "genetics"),
    ("skincare", "skincare"),
    ("workouts", "hevy"),
    ("garmin", "garmin"),
    ("labs", "labs"),
    ("medical", "labs"),
    ("nutrition", "nutrition"),
    ("hrt", "hrt"),
    ("timeline", "timeline"),
    ("signals", "signals"),
    ("environment", "environment"),
    ("milestones", "reports"),
    ("system", "reports"),
];

pub fn domain_module(domain: &str) -> Option<&'static str> {
    DOMAIN_MODULE
        .iter()
        .find(|(d, _)| *d == domain)
        .map(|(_, m)| *m)
}

const GARMIN_DAILY_FIELDS: &[&str] = &[
    "sleep_seconds",
    "sleep_score",
    "deep_sleep_seconds",
    "light_sleep_seconds",
    "rem_sleep_seconds",
    "awake_seconds",
    "awake_count",
    "restless_moments",
    "avg_sleep_stress",
    "avg_sleep_hr",
    "spo2_lowest",
    "respiration_lowest",
    "respiration_highest",
    "body_battery_change",
    "breathing_disruption",
    "sleep_need_actual",
    "resting_hr",
    "avg_hr",
    "max_hr",
    "min_hr",
    "hrv_avg",
    "hrv_status",
    "avg_respiration",
    "spo2_avg",
    "avg_stress",
    "max_stress",
    "body_battery_high",
    "body_battery_low",
    "steps",
    "floors_climbed",
    "active_calories",
    "bmr_calories",
    "total_calories",
    "intensity_minutes_moderate",
    "intensity_minutes_vigorous",
    "training_readiness",
    "vo2max",
    "training_status",
    "acute_load",
    "load_ratio",
];

const SKINCARE_FLAGS: &[&str] = &[
    "retinoid",
    "azelaic",
    "peel",
    "niacinamide_spf",
    "moisturizer",
    "vitamin_c",
    "benzoyl_peroxide",
];

const NUTRITION_FIELDS: &[(&str, &str)] = &[
    ("calories", "calories"),
    ("protein_g", "protein_g"),
    ("fat_g", "fat_g"),
    ("carbs_g", "carbs_g"),
];

const GARMIN_NUMERIC_STATS: &[(&str, &str, f64)] = &[
    ("sleep_score", "sleep_score", 1.0),
    ("sleep_hours", "sleep_seconds", 1.0 / 3600.0),
    ("deep_sleep_hours", "deep_sleep_seconds", 1.0 / 3600.0),
    ("light_sleep_hours", "light_sleep_seconds", 1.0 / 3600.0),
    ("rem_sleep_hours", "rem_sleep_seconds", 1.0 / 3600.0),
    ("awake_hours", "awake_seconds", 1.0 / 3600.0),
    ("awake_count", "awake_count", 1.0),
    ("restless_moments", "restless_moments", 1.0),
    ("avg_sleep_stress", "avg_sleep_stress", 1.0),
    ("avg_sleep_hr", "avg_sleep_hr", 1.0),
    ("respiration_lowest", "respiration_lowest", 1.0),
    ("respiration_highest", "respiration_highest", 1.0),
    ("sleep_need_hours", "sleep_need_actual", 1.0 / 60.0),
    ("resting_hr", "resting_hr", 1.0),
    ("avg_hr", "avg_hr", 1.0),
    ("max_hr", "max_hr", 1.0),
    ("min_hr", "min_hr", 1.0),
    ("hrv_avg", "hrv_avg", 1.0),
    ("avg_respiration", "avg_respiration", 1.0),
    ("spo2_avg", "spo2_avg", 1.0),
    ("spo2_lowest", "spo2_lowest", 1.0),
    ("avg_stress", "avg_stress", 1.0),
    ("max_stress", "max_stress", 1.0),
    ("body_battery_high", "body_battery_high", 1.0),
    ("body_battery_low", "body_battery_low", 1.0),
    ("body_battery_change", "body_battery_change", 1.0),
    ("steps", "steps", 1.0),
    ("floors_climbed", "floors_climbed", 1.0),
    ("active_calories", "active_calories", 1.0),
    ("bmr_calories", "bmr_calories", 1.0),
    ("total_calories", "total_calories", 1.0),
    (
        "intensity_minutes_moderate",
        "intensity_minutes_moderate",
        1.0,
    ),
    (
        "intensity_minutes_vigorous",
        "intensity_minutes_vigorous",
        1.0,
    ),
    ("training_readiness", "training_readiness", 1.0),
    ("vo2max", "vo2max", 1.0),
    ("acute_load", "acute_load", 1.0),
    ("load_ratio", "load_ratio", 1.0),
];

/// One authoritative set of date boundaries for every context query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportWindow {
    pub report_date: Date,
    pub period_start: Date,
    pub period_end: Date,
    pub previous_start: Date,
    pub previous_end: Date,
    pub period_days: i64,
    pub mode: &'static str,
}

pub fn report_window(
    on_date: Option<Date>,
    period_days: i64,
    mode: &str,
    max_period_days: i64,
) -> CoreResult<ReportWindow> {
    report_window_at(today_local(), on_date, period_days, mode, max_period_days)
}

pub fn report_window_at(
    local_today: Date,
    on_date: Option<Date>,
    period_days: i64,
    mode: &str,
    max_period_days: i64,
) -> CoreResult<ReportWindow> {
    if !(MIN_PERIOD_DAYS..=max_period_days).contains(&period_days) {
        return Err(CoreError::Validation(format!(
            "period_days must be between {MIN_PERIOD_DAYS} and {max_period_days}"
        )));
    }
    let mode_static = match mode {
        REPORT_MODE_CLOSED => REPORT_MODE_CLOSED,
        REPORT_MODE_BRIEF => REPORT_MODE_BRIEF,
        _ => {
            return Err(CoreError::Validation(format!(
                "unsupported report mode: {mode}"
            )))
        }
    };
    if mode_static == REPORT_MODE_BRIEF && period_days != 1 {
        return Err(CoreError::Validation(
            "daily_brief mode requires period_days=1".to_string(),
        ));
    }
    let report_date = on_date.unwrap_or(local_today);
    if report_date > local_today {
        return Err(CoreError::Validation(
            "on_date cannot be in the future".to_string(),
        ));
    }
    let mut period_end = report_date;
    if mode_static == REPORT_MODE_CLOSED && report_date == local_today {
        period_end -= 1.day();
    }
    let period_start = period_end - (period_days - 1).days();
    let previous_end = period_start - 1.day();
    let previous_start = previous_end - (period_days - 1).days();
    Ok(ReportWindow {
        report_date,
        period_start,
        period_end,
        previous_start,
        previous_end,
        period_days,
        mode: mode_static,
    })
}

fn period_name(on_date: Date, window: &ReportWindow) -> Option<&'static str> {
    if window.period_start <= on_date && on_date <= window.period_end {
        return Some("current");
    }
    if window.previous_start <= on_date && on_date <= window.previous_end {
        return Some("previous");
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn coverage(
    module: &str,
    enabled: bool,
    dates: &[Date],
    window: &ReportWindow,
    rows: Option<i64>,
    truncated: bool,
    extra: Option<Map<String, Value>>,
) -> Value {
    let current_rows = dates
        .iter()
        .filter(|d| window.period_start <= **d && **d <= window.period_end)
        .count() as i64;
    let previous_rows = dates
        .iter()
        .filter(|d| window.previous_start <= **d && **d <= window.previous_end)
        .count() as i64;
    let total_rows = rows.unwrap_or(dates.len() as i64);
    let latest_date = dates.iter().max().copied();
    let first_date = dates.iter().min().copied();
    let status = if !enabled {
        "disabled"
    } else if total_rows != 0 {
        "available"
    } else {
        "empty"
    };
    let mut out = Map::new();
    out.insert("module".into(), Value::String(module.to_string()));
    out.insert("enabled".into(), Value::Bool(enabled));
    out.insert("status".into(), Value::String(status.to_string()));
    out.insert("rows".into(), json!(total_rows));
    out.insert("current_rows".into(), json!(current_rows));
    out.insert("previous_rows".into(), json!(previous_rows));
    out.insert(
        "first_date".into(),
        first_date
            .map(|d| Value::String(d.strftime("%Y-%m-%d").to_string()))
            .unwrap_or(Value::Null),
    );
    out.insert(
        "last_date".into(),
        latest_date
            .map(|d| Value::String(d.strftime("%Y-%m-%d").to_string()))
            .unwrap_or(Value::Null),
    );
    out.insert(
        "freshness_days".into(),
        latest_date
            .map(|d| json!(i64::from((window.period_end - d).get_days())))
            .unwrap_or(Value::Null),
    );
    out.insert("truncated".into(), Value::Bool(truncated));
    if let Some(extra) = extra {
        for (k, v) in extra {
            out.insert(k, v);
        }
    }
    Value::Object(out)
}

fn as_object(value: Option<&Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    }
}

fn resolved_day_context(
    date: Date,
    source: &str,
    planned: &Map<String, Value>,
    answers: &Map<String, Value>,
) -> Value {
    let mut resolved = Map::new();
    for (k, v) in planned {
        resolved.insert(k.clone(), v.clone());
    }
    for (k, v) in answers {
        resolved.insert(k.clone(), v.clone());
    }
    let mut answered_keys: Vec<String> = answers.keys().cloned().collect();
    answered_keys.sort();
    let mut source_by_field = Map::new();
    for key in resolved.keys() {
        source_by_field.insert(
            key.clone(),
            Value::String(if answers.contains_key(key) {
                source.to_string()
            } else {
                "template".to_string()
            }),
        );
    }
    json!({
        "date": date.strftime("%Y-%m-%d").to_string(),
        "answers": Value::Object(answers.clone()),
        "planned": Value::Object(planned.clone()),
        "resolved": Value::Object(resolved),
        "answered_keys": answered_keys,
        "source": source,
        "source_by_field": Value::Object(source_by_field),
    })
}

// ── Garmin shaping ───────────────────────────────────────────────────────────

fn garmin_fields_map(row: &GarminDaily) -> Map<String, Value> {
    let mut m = Map::new();
    macro_rules! put_opt_int {
        ($name:literal, $field:expr) => {
            m.insert(
                $name.into(),
                $field.map(|v| json!(v)).unwrap_or(Value::Null),
            );
        };
    }
    macro_rules! put_opt_float {
        ($name:literal, $field:expr) => {
            m.insert(
                $name.into(),
                $field.map(|v| json!(v)).unwrap_or(Value::Null),
            );
        };
    }
    put_opt_int!("sleep_seconds", row.sleep_seconds);
    put_opt_int!("sleep_score", row.sleep_score);
    put_opt_int!("deep_sleep_seconds", row.deep_sleep_seconds);
    put_opt_int!("light_sleep_seconds", row.light_sleep_seconds);
    put_opt_int!("rem_sleep_seconds", row.rem_sleep_seconds);
    put_opt_int!("awake_seconds", row.awake_seconds);
    put_opt_int!("awake_count", row.awake_count);
    put_opt_int!("restless_moments", row.restless_moments);
    put_opt_int!("avg_sleep_stress", row.avg_sleep_stress);
    put_opt_int!("avg_sleep_hr", row.avg_sleep_hr);
    put_opt_int!("spo2_lowest", row.spo2_lowest);
    put_opt_float!("respiration_lowest", row.respiration_lowest);
    put_opt_float!("respiration_highest", row.respiration_highest);
    put_opt_int!("body_battery_change", row.body_battery_change);
    m.insert(
        "breathing_disruption".into(),
        row.breathing_disruption
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    put_opt_int!("sleep_need_actual", row.sleep_need_actual);
    put_opt_int!("resting_hr", row.resting_hr);
    put_opt_int!("avg_hr", row.avg_hr);
    put_opt_int!("max_hr", row.max_hr);
    put_opt_int!("min_hr", row.min_hr);
    put_opt_float!("hrv_avg", row.hrv_avg);
    m.insert(
        "hrv_status".into(),
        row.hrv_status
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    put_opt_float!("avg_respiration", row.avg_respiration);
    put_opt_float!("spo2_avg", row.spo2_avg);
    put_opt_int!("avg_stress", row.avg_stress);
    put_opt_int!("max_stress", row.max_stress);
    put_opt_int!("body_battery_high", row.body_battery_high);
    put_opt_int!("body_battery_low", row.body_battery_low);
    put_opt_int!("steps", row.steps);
    put_opt_int!("floors_climbed", row.floors_climbed);
    put_opt_int!("active_calories", row.active_calories);
    put_opt_int!("bmr_calories", row.bmr_calories);
    put_opt_int!("total_calories", row.total_calories);
    put_opt_int!("intensity_minutes_moderate", row.intensity_minutes_moderate);
    put_opt_int!("intensity_minutes_vigorous", row.intensity_minutes_vigorous);
    put_opt_int!("training_readiness", row.training_readiness);
    put_opt_float!("vo2max", row.vo2max);
    m.insert(
        "training_status".into(),
        row.training_status
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    put_opt_float!("acute_load", row.acute_load);
    put_opt_float!("load_ratio", row.load_ratio);
    m
}

fn garmin_field_present(row: &GarminDaily, key: &str) -> bool {
    match key {
        "sleep_seconds" => row.sleep_seconds.is_some(),
        "sleep_score" => row.sleep_score.is_some(),
        "deep_sleep_seconds" => row.deep_sleep_seconds.is_some(),
        "light_sleep_seconds" => row.light_sleep_seconds.is_some(),
        "rem_sleep_seconds" => row.rem_sleep_seconds.is_some(),
        "awake_seconds" => row.awake_seconds.is_some(),
        "awake_count" => row.awake_count.is_some(),
        "restless_moments" => row.restless_moments.is_some(),
        "avg_sleep_stress" => row.avg_sleep_stress.is_some(),
        "avg_sleep_hr" => row.avg_sleep_hr.is_some(),
        "spo2_lowest" => row.spo2_lowest.is_some(),
        "respiration_lowest" => row.respiration_lowest.is_some(),
        "respiration_highest" => row.respiration_highest.is_some(),
        "body_battery_change" => row.body_battery_change.is_some(),
        "breathing_disruption" => row.breathing_disruption.is_some(),
        "sleep_need_actual" => row.sleep_need_actual.is_some(),
        "resting_hr" => row.resting_hr.is_some(),
        "avg_hr" => row.avg_hr.is_some(),
        "max_hr" => row.max_hr.is_some(),
        "min_hr" => row.min_hr.is_some(),
        "hrv_avg" => row.hrv_avg.is_some(),
        "hrv_status" => row.hrv_status.is_some(),
        "avg_respiration" => row.avg_respiration.is_some(),
        "spo2_avg" => row.spo2_avg.is_some(),
        "avg_stress" => row.avg_stress.is_some(),
        "max_stress" => row.max_stress.is_some(),
        "body_battery_high" => row.body_battery_high.is_some(),
        "body_battery_low" => row.body_battery_low.is_some(),
        "steps" => row.steps.is_some(),
        "floors_climbed" => row.floors_climbed.is_some(),
        "active_calories" => row.active_calories.is_some(),
        "bmr_calories" => row.bmr_calories.is_some(),
        "total_calories" => row.total_calories.is_some(),
        "intensity_minutes_moderate" => row.intensity_minutes_moderate.is_some(),
        "intensity_minutes_vigorous" => row.intensity_minutes_vigorous.is_some(),
        "training_readiness" => row.training_readiness.is_some(),
        "vo2max" => row.vo2max.is_some(),
        "training_status" => row.training_status.is_some(),
        "acute_load" => row.acute_load.is_some(),
        "load_ratio" => row.load_ratio.is_some(),
        _ => false,
    }
}

fn garmin_daily_row(row: &GarminDaily) -> Map<String, Value> {
    let mut out = garmin_fields_map(row);
    out.insert(
        "date".into(),
        Value::String(row.date.strftime("%Y-%m-%d").to_string()),
    );
    out.insert("source".into(), Value::String(row.source.clone()));
    out.insert(
        "sleep_start".into(),
        row.sleep_start
            .map(|d| Value::String(format_datetime(d)))
            .unwrap_or(Value::Null),
    );
    out.insert(
        "sleep_end".into(),
        row.sleep_end
            .map(|d| Value::String(format_datetime(d)))
            .unwrap_or(Value::Null),
    );
    out.insert(
        "sleep_hours".into(),
        row.sleep_seconds
            .map(|s| json!(round2(s as f64 / 3600.0)))
            .unwrap_or(Value::Null),
    );
    out
}

fn garmin_activity_row(row: &GarminActivity) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert(
        "date".into(),
        Value::String(row.date.strftime("%Y-%m-%d").to_string()),
    );
    out.insert("external_id".into(), Value::String(row.external_id.clone()));
    out.insert(
        "activity_type".into(),
        row.activity_type
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    out.insert(
        "name".into(),
        row.name.clone().map(Value::String).unwrap_or(Value::Null),
    );
    out.insert(
        "start_time".into(),
        row.start_time
            .map(|d| Value::String(format_datetime(d)))
            .unwrap_or(Value::Null),
    );
    out.insert(
        "duration_min".into(),
        row.duration_seconds
            .map(|s| json!(round1(s as f64 / 60.0)))
            .unwrap_or(Value::Null),
    );
    out.insert(
        "distance_km".into(),
        row.distance_m
            .map(|m| json!(round3(m / 1000.0)))
            .unwrap_or(Value::Null),
    );
    out.insert(
        "calories".into(),
        row.calories.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    out.insert(
        "avg_hr".into(),
        row.avg_hr.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    out.insert(
        "max_hr".into(),
        row.max_hr.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    out.insert(
        "elevation_gain_m".into(),
        row.elevation_gain_m
            .map(|v| json!(v))
            .unwrap_or(Value::Null),
    );
    out.insert(
        "avg_power".into(),
        row.avg_power.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    out.insert(
        "training_effect_aerobic".into(),
        row.training_effect_aerobic
            .map(|v| json!(v))
            .unwrap_or(Value::Null),
    );
    out.insert(
        "training_effect_anaerobic".into(),
        row.training_effect_anaerobic
            .map(|v| json!(v))
            .unwrap_or(Value::Null),
    );
    out.insert(
        "hr_zone_seconds".into(),
        row.hr_zone_seconds.clone().unwrap_or(Value::Null),
    );
    out.insert("source".into(), Value::String(row.source.clone()));
    out
}

// ── Context assembly ─────────────────────────────────────────────────────────

pub async fn assemble_context(
    conn: &mut Conn,
    on_date: Option<Date>,
    period_days: i64,
    mode: &str,
    enabled_modules: Option<&BTreeMap<String, bool>>,
    max_period_days: i64,
) -> CoreResult<Value> {
    assemble_context_for_domains(
        conn,
        on_date,
        period_days,
        mode,
        enabled_modules,
        max_period_days,
        None,
    )
    .await
}

/// Same as [`assemble_context`], optionally restricting heavy domain queries
/// to a caller-supplied module mask (e.g. `share_service` snapshots).
pub async fn assemble_context_for_domains(
    conn: &mut Conn,
    on_date: Option<Date>,
    period_days: i64,
    mode: &str,
    enabled_modules: Option<&BTreeMap<String, bool>>,
    max_period_days: i64,
    only_domains: Option<&[&str]>,
) -> CoreResult<Value> {
    let mut effective_enabled = match enabled_modules {
        Some(map) => map.clone(),
        None => modules_service::get_enabled_modules(conn, None).await,
    };
    if let Some(domains) = only_domains {
        let wanted: HashSet<&str> = domains.iter().copied().collect();
        for (k, v) in effective_enabled.iter_mut() {
            let is_core =
                modules_service::module_spec(k).is_some_and(|spec| spec.category == "core");
            if !is_core && !wanted.contains(k.as_str()) {
                *v = false;
            }
        }
        for spec in modules_service::MODULE_REGISTRY {
            if spec.category != "core" && !wanted.contains(spec.key) {
                effective_enabled.insert(spec.key.to_string(), false);
            }
        }
    }
    assemble_context_at(
        conn,
        today_local(),
        on_date,
        period_days,
        mode,
        Some(&effective_enabled),
        max_period_days,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn assemble_context_at(
    conn: &mut Conn,
    local_today: Date,
    on_date: Option<Date>,
    period_days: i64,
    mode: &str,
    enabled_modules: Option<&BTreeMap<String, bool>>,
    max_period_days: i64,
) -> CoreResult<Value> {
    let window = report_window_at(local_today, on_date, period_days, mode, max_period_days)?;
    let today = window.report_date;
    let period_start = window.period_start;
    let period_end = window.period_end;
    let prev_start = window.previous_start;
    let prev_end = window.previous_end;

    let enabled_map = match enabled_modules {
        Some(map) => map.clone(),
        None => modules_service::get_enabled_modules(conn, None).await,
    };
    let module_on = |key: &str| -> bool {
        match modules_service::module_spec(key) {
            Some(spec) if spec.category == "core" => true,
            _ => enabled_map.get(key).copied().unwrap_or(false),
        }
    };
    let domain_visible = |domain: &str| -> bool {
        match domain_module(domain) {
            Some(module) => module_on(module),
            None => false,
        }
    };

    let cfg = load_config();

    let mut ctx = Map::new();
    ctx.insert("schema_version".into(), json!(CONTEXT_SCHEMA_VERSION));
    ctx.insert(
        "date".into(),
        Value::String(today.strftime("%Y-%m-%d").to_string()),
    );
    ctx.insert(
        "report_meta".into(),
        json!({
            "report_date": today.strftime("%Y-%m-%d").to_string(),
            "period_days": period_days,
            "mode": mode,
            "period_start": period_start.strftime("%Y-%m-%d").to_string(),
            "period_end": period_end.strftime("%Y-%m-%d").to_string(),
            "previous_start": prev_start.strftime("%Y-%m-%d").to_string(),
            "previous_end": prev_end.strftime("%Y-%m-%d").to_string(),
        }),
    );
    ctx.insert("coverage".into(), Value::Object(Map::new()));
    ctx.insert(
        "user_profile".into(),
        json!({
            "age": cfg.user_age,
            "sex": cfg.sex,
            "height_cm": cfg.height_cm,
            "program": cfg.user_program,
            "goals": cfg.user_goals,
        }),
    );

    // ── Weight ───────────────────────────────────────────────────────────────
    let series = vitals_weight::weight_service::chart_series(
        conn,
        None,
        false,
        false,
        false,
        Some(period_end),
    )
    .await?;
    let all_weights =
        vitals_weight::weight_service::list_active_weights(conn, None, Some(period_end)).await?;
    let weights: Vec<_> = all_weights
        .iter()
        .filter(|w| prev_start <= w.date && w.date <= period_end)
        .cloned()
        .collect();

    let markers = vitals_weight::weight_service::list_noise_markers(conn).await?;
    let mut matching_markers: Vec<Value> = Vec::new();
    for m in &markers {
        if m.start_date <= period_end && m.end_date.is_none_or(|d| d >= prev_start) {
            let mut marker_periods: Vec<&str> = Vec::new();
            if m.start_date <= period_end && m.end_date.is_none_or(|d| d >= period_start) {
                marker_periods.push("current");
            }
            if m.start_date <= prev_end && m.end_date.is_none_or(|d| d >= prev_start) {
                marker_periods.push("previous");
            }
            matching_markers.push(json!({
                "start": m.start_date.strftime("%Y-%m-%d").to_string(),
                "end": m.end_date.map(|d| d.strftime("%Y-%m-%d").to_string()),
                "periods": marker_periods,
                "reason": m.reason,
                "direction": m.direction,
            }));
        }
    }

    let last_ma = series
        .get("trend_ma")
        .and_then(Value::as_array)
        .and_then(|a| a.last())
        .cloned();
    let latest_weight = all_weights.last().cloned();
    let latest_kg = latest_weight.as_ref().map(|w| w.weight_kg);
    let latest_date = latest_weight.as_ref().map(|w| w.date);
    let ma7_kg = last_ma
        .as_ref()
        .and_then(|m| m.get("weight_kg"))
        .and_then(value_as_f64);
    let ma7_date = last_ma
        .as_ref()
        .and_then(|m| m.get("date"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let trend_kg_per_week = series
        .get("trend")
        .filter(|v| !v.is_null())
        .and_then(|t| t.get("slope_per_week"))
        .and_then(Value::as_f64);

    let measurement_rows_raw = conn
        .query_all(
            "SELECT * FROM body_measurements WHERE date <= ? ORDER BY date DESC, id DESC LIMIT ?",
            params![period_end, _BODY_MEASUREMENT_LIMIT + 1],
        )
        .await?;
    let measurements_truncated = measurement_rows_raw.len() as i64 > _BODY_MEASUREMENT_LIMIT;
    let measurement_rows: Vec<DbRow> = measurement_rows_raw
        .into_iter()
        .take(_BODY_MEASUREMENT_LIMIT as usize)
        .collect();
    let mut measurement_history: Vec<Value> = Vec::new();
    for row in measurement_rows.iter().rev() {
        let body_fat_pct = row.opt_float("body_fat_pct");
        measurement_history.push(json!({
            "date": row.date("date").map(|d| d.strftime("%Y-%m-%d").to_string()),
            "neck_cm": row.opt_float("neck_cm"),
            "waist_cm": row.opt_float("waist_cm"),
            "hips_cm": row.opt_float("hips_cm"),
            "body_fat_pct": body_fat_pct,
            "body_fat_pct_navy": body_fat_pct,
            "method": "navy",
            "lbm_kg": row.opt_float("lbm_kg"),
            "note": row.opt_str("note"),
            "source": row.opt_str("source"),
        }));
    }
    let measurement_delta = if measurement_history.len() >= 2 {
        let prev = &measurement_history[measurement_history.len() - 2];
        let latest = &measurement_history[measurement_history.len() - 1];
        let mut delta = Map::new();
        for key in ["neck_cm", "waist_cm", "hips_cm", "body_fat_pct", "lbm_kg"] {
            let diff = match (
                latest.get(key).and_then(value_as_f64),
                prev.get(key).and_then(value_as_f64),
            ) {
                (Some(a), Some(b)) => json!(round2(a - b)),
                _ => Value::Null,
            };
            delta.insert(key.to_string(), diff);
        }
        delta.insert(
            "from_date".into(),
            prev.get("date").cloned().unwrap_or(Value::Null),
        );
        delta.insert(
            "to_date".into(),
            latest.get("date").cloned().unwrap_or(Value::Null),
        );
        Some(Value::Object(delta))
    } else {
        None
    };
    let phase = weight_phase::get(conn).await?;
    let mut phase_json = phase.to_json();
    phase_json["status"] = json!(ma7_kg.or(latest_kg).and_then(|kg| phase.status(kg)));
    ctx.insert(
        "weight".into(),
        json!({
            "phase": phase_json,
            "latest_kg": latest_kg,
            "latest_date": latest_date.map(|d| d.strftime("%Y-%m-%d").to_string()),
            "ma7_kg": ma7_kg,
            "ma7_date": ma7_date,
            "trend_kg_per_week": trend_kg_per_week,
            "noise_markers": matching_markers,
            "measurements": if measurement_history.is_empty() { Value::Null } else { Value::Array(measurement_history.clone()) },
            "measurement_delta": measurement_delta,
        }),
    );
    let mut extra = Map::new();
    extra.insert("measurement_rows".into(), json!(measurement_rows.len()));
    extra.insert("measurement_limit".into(), json!(_BODY_MEASUREMENT_LIMIT));
    extra.insert(
        "measurements_truncated".into(),
        Value::Bool(measurements_truncated),
    );
    let weight_dates: Vec<Date> = all_weights.iter().map(|w| w.date).collect();
    let weight_cov = coverage(
        "weight",
        true,
        &weight_dates,
        &window,
        None,
        measurements_truncated,
        Some(extra),
    );
    coverage_insert(&mut ctx, "weight", weight_cov);

    // ── GLP-1 ────────────────────────────────────────────────────────────────
    let glp1_enabled = module_on("glp1");
    let mut glp1_injections: Vec<vitals_therapy::models::Injection> = Vec::new();
    let mut glp1_effects: Vec<vitals_therapy::models::Glp1SideEffect> = Vec::new();
    let mut glp1_phases: Vec<vitals_therapy::models::DosePhase> = Vec::new();
    let mut injections_truncated = false;
    let mut effects_truncated = false;
    let mut phases_truncated = false;
    let mut all_injection_dates: Vec<Date> = Vec::new();
    let mut last_injection_str: Option<String> = None;
    if glp1_enabled {
        let mut all_inj: Vec<_> = glp1_service::list_injections(conn)
            .await?
            .into_iter()
            .filter(|r| r.date <= period_end)
            .collect();
        all_inj.sort_by_key(|r| (r.date, r.id));
        all_injection_dates = all_inj.iter().map(|r| r.date).collect();
        last_injection_str = all_injection_dates
            .last()
            .map(|d| d.strftime("%Y-%m-%d").to_string());

        let mut inj: Vec<_> = all_inj
            .into_iter()
            .filter(|r| r.date >= prev_start)
            .collect();
        injections_truncated = inj.len() > _TREATMENT_EVENT_LIMIT;
        inj.truncate(_TREATMENT_EVENT_LIMIT);
        glp1_injections = inj;

        let mut eff: Vec<_> = glp1_service::list_side_effects(conn)
            .await?
            .into_iter()
            .filter(|r| r.date >= prev_start && r.date <= period_end)
            .collect();
        eff.sort_by_key(|r| (r.date, r.id));
        effects_truncated = eff.len() > _TREATMENT_EVENT_LIMIT;
        eff.truncate(_TREATMENT_EVENT_LIMIT);
        glp1_effects = eff;

        let mut phases: Vec<_> = glp1_service::list_dose_phases(conn)
            .await?
            .into_iter()
            .filter(|r| r.start_date <= period_end && r.end_date.is_none_or(|d| d >= prev_start))
            .collect();
        phases.sort_by_key(|r| (r.start_date, r.id));
        phases_truncated = phases.len() > _TREATMENT_EVENT_LIMIT;
        phases.truncate(_TREATMENT_EVENT_LIMIT);
        glp1_phases = phases;

        let phase = glp1_service::active_dose_phase(conn, Some(period_end)).await?;
        let injections_list: Vec<Value> = glp1_injections
            .iter()
            .map(|row| {
                json!({
                    "date": row.date.strftime("%Y-%m-%d").to_string(),
                    "period": period_name(row.date, &window),
                    "drug": row.drug,
                    "dose_mg": row.dose_mg,
                    "site": row.site,
                    "note": row.note,
                    "source": row.source,
                })
            })
            .collect();
        let phases_list: Vec<Value> = glp1_phases
            .iter()
            .map(|row| {
                json!({
                    "start_date": row.start_date.strftime("%Y-%m-%d").to_string(),
                    "end_date": row.end_date.map(|d| d.strftime("%Y-%m-%d").to_string()),
                    "drug": row.drug,
                    "dose_mg": row.dose_mg,
                    "note": row.note,
                    "source": row.source,
                })
            })
            .collect();
        let effects_list: Vec<Value> = glp1_effects
            .iter()
            .map(|row| {
                json!({
                    "date": row.date.strftime("%Y-%m-%d").to_string(),
                    "period": period_name(row.date, &window),
                    "effect_type": row.effect_type,
                    "severity": row.severity,
                    "note": row.note,
                    "source": row.source,
                })
            })
            .collect();
        let plateau = glp1_service::evaluate_plateau(conn, Some(period_end)).await?;
        ctx.insert(
            "glp1".into(),
            json!({
                "drug": phase.as_ref().map(|p| p.drug.clone()),
                "dose_mg": phase.as_ref().map(|p| p.dose_mg),
                "last_injection": last_injection_str,
                "plateau": plateau,
                "active_phase": phase.as_ref().map(|p| json!({
                    "start_date": p.start_date.strftime("%Y-%m-%d").to_string(),
                    "end_date": p.end_date.map(|d| d.strftime("%Y-%m-%d").to_string()),
                    "drug": p.drug,
                    "dose_mg": p.dose_mg,
                    "note": p.note,
                    "source": p.source,
                })),
                "phases": if phases_list.is_empty() { Value::Null } else { Value::Array(phases_list) },
                "injections": if glp1_injections.is_empty() && all_injection_dates.is_empty() { Value::Null } else { Value::Array(injections_list) },
                "side_effects": if effects_list.is_empty() { Value::Null } else { Value::Array(effects_list) },
            }),
        );
    } else {
        ctx.insert("glp1".into(), Value::Null);
    }
    let glp1_truncated = injections_truncated || effects_truncated || phases_truncated;
    let (coverage_dates, coverage_rows) = if !all_injection_dates.is_empty() {
        (
            all_injection_dates.clone(),
            all_injection_dates.len() as i64,
        )
    } else {
        let mut dates: Vec<Date> = Vec::new();
        for row in &glp1_injections {
            dates.push(row.date);
        }
        for row in &glp1_effects {
            dates.push(row.date);
        }
        for row in &glp1_phases {
            dates.push(row.start_date);
        }
        (
            dates.clone(),
            (glp1_injections.len() + glp1_effects.len() + glp1_phases.len()) as i64,
        )
    };
    let mut extra = Map::new();
    extra.insert(
        "event_limit_per_collection".into(),
        json!(_TREATMENT_EVENT_LIMIT),
    );
    extra.insert("phase_rows".into(), json!(glp1_phases.len()));
    extra.insert(
        "injections_truncated".into(),
        Value::Bool(injections_truncated),
    );
    extra.insert(
        "side_effects_truncated".into(),
        Value::Bool(effects_truncated),
    );
    extra.insert("phases_truncated".into(), Value::Bool(phases_truncated));
    extra.insert(
        "last_injection".into(),
        last_injection_str
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    let glp1_cov = coverage(
        "glp1",
        glp1_enabled,
        &coverage_dates,
        &window,
        Some(coverage_rows),
        glp1_truncated,
        Some(extra),
    );
    coverage_insert(&mut ctx, "glp1", glp1_cov);

    // ── Body composition ─────────────────────────────────────────────────────
    let body_comp_enabled = module_on("body_comp");
    let mut scans: Vec<vitals_weight::body_scan_service::BodyScan> = Vec::new();
    let mut scans_truncated = false;
    if body_comp_enabled {
        let all_scans =
            vitals_weight::body_scan_service::list_scans(conn, None, Some(period_end)).await?;
        scans_truncated = all_scans.len() > _BODY_SCAN_LIMIT;
        scans = all_scans.into_iter().take(_BODY_SCAN_LIMIT).collect();
    }
    let scan = scans.first().cloned();
    if let Some(scan) = &scan {
        let mut by_key: HashMap<String, &vitals_weight::body_scan_service::BodyScanMetric> =
            HashMap::new();
        for m in &scan.metrics {
            by_key.insert(m.metric_key.clone(), m);
        }
        let mut comp_metrics = Map::new();
        for k in HEADLINE_KEYS {
            if let Some(m) = by_key.get(*k) {
                let spec_unit = body_metrics::metric_def(k).and_then(|def| def.unit);
                let unit = m
                    .unit
                    .clone()
                    .filter(|u| !u.is_empty())
                    .or_else(|| spec_unit.map(str::to_string));
                comp_metrics.insert((*k).to_string(), json!({"value": m.value, "unit": unit}));
            }
        }
        let metric_values: Vec<Value> = scan.metrics.iter().map(body_scan_metric_value).collect();
        let lbm = body_metrics::lbm_from_scan(&metric_values, None);
        if let Some(lbm) = lbm {
            comp_metrics.insert("lean_body_mass".into(), json!({"value": lbm, "unit": "кг"}));
        }
        let mut scan_history: Vec<Value> = Vec::new();
        for history_scan in scans.iter().rev() {
            let mut metrics: Vec<Value> = Vec::new();
            let mut seen: HashMap<(String, Option<String>, String), usize> = HashMap::new();
            for metric in &history_scan.metrics {
                if !REPORT_BODY_METRIC_KEYS.contains(&metric.metric_key.as_str()) {
                    continue;
                }
                let spec_unit = body_metrics::metric_def(&metric.metric_key).and_then(|d| d.unit);
                let unit = metric
                    .unit
                    .clone()
                    .filter(|u| !u.is_empty())
                    .or_else(|| spec_unit.map(str::to_string));
                let key = (
                    metric.metric_key.clone(),
                    metric.segment.clone(),
                    format!("{:?}:{}", metric.value, unit.clone().unwrap_or_default()),
                );
                if let Some(&idx) = seen.get(&key) {
                    if let Some(first) = metrics.get_mut(idx) {
                        if first.get("ref_low").map(Value::is_null).unwrap_or(true)
                            && metric.ref_low.is_some()
                        {
                            first["ref_low"] = json!(metric.ref_low);
                        }
                        if first.get("ref_high").map(Value::is_null).unwrap_or(true)
                            && metric.ref_high.is_some()
                        {
                            first["ref_high"] = json!(metric.ref_high);
                        }
                    }
                    continue;
                }
                seen.insert(key, metrics.len());
                metrics.push(json!({
                    "key": metric.metric_key,
                    "value": metric.value,
                    "unit": unit,
                    "segment": metric.segment,
                    "ref_low": metric.ref_low,
                    "ref_high": metric.ref_high,
                }));
            }
            let values: Vec<Value> = history_scan
                .metrics
                .iter()
                .map(body_scan_metric_value)
                .collect();
            let derived_lbm = body_metrics::lbm_from_scan(&values, None);
            let has_lean = metrics.iter().any(|item| {
                item.get("key").and_then(Value::as_str) == Some("lean_body_mass")
                    && item.get("segment").map(Value::is_null).unwrap_or(true)
            });
            if let Some(derived_lbm) = derived_lbm {
                if !has_lean {
                    metrics.push(json!({
                        "key": "lean_body_mass",
                        "value": derived_lbm,
                        "unit": "кг",
                        "segment": Value::Null,
                        "ref_low": Value::Null,
                        "ref_high": Value::Null,
                    }));
                }
            }
            scan_history.push(json!({
                "date": history_scan.date.strftime("%Y-%m-%d").to_string(),
                "device": history_scan.device,
                "metrics": metrics,
                "source": history_scan.source,
            }));
        }
        let mut deltas: Vec<Value> = Vec::new();
        if scan_history.len() >= 2 {
            let prev_metrics: HashMap<(String, Option<String>), f64> = scan_history
                [scan_history.len() - 2]
                .get("metrics")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            let key = item.get("key")?.as_str()?.to_string();
                            let segment = item
                                .get("segment")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            let value = item.get("value")?.as_f64()?;
                            Some(((key, segment), value))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if let Some(items) = scan_history
                .last()
                .and_then(|s| s.get("metrics"))
                .and_then(Value::as_array)
            {
                for item in items {
                    let key = item
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let segment = item
                        .get("segment")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let Some(value) = item.get("value").and_then(Value::as_f64) else {
                        continue;
                    };
                    let Some(prev) = prev_metrics.get(&(key.clone(), segment.clone())) else {
                        continue;
                    };
                    deltas.push(json!({
                        "key": key,
                        "segment": segment,
                        "value": round3(value - prev),
                        "unit": item.get("unit").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
        ctx.insert(
            "body_comp".into(),
            json!({
                "date": scan.date.strftime("%Y-%m-%d").to_string(),
                "device": scan.device,
                "metrics": Value::Object(comp_metrics),
                "scans": scan_history,
                "deltas_from_previous_scan": if deltas.is_empty() { Value::Null } else { Value::Array(deltas) },
            }),
        );
    } else {
        ctx.insert("body_comp".into(), Value::Null);
    }
    let mut extra = Map::new();
    extra.insert("scan_limit".into(), json!(_BODY_SCAN_LIMIT));
    let scan_dates: Vec<Date> = scans.iter().map(|s| s.date).collect();
    let body_cov = coverage(
        "body_comp",
        body_comp_enabled,
        &scan_dates,
        &window,
        None,
        scans_truncated,
        Some(extra),
    );
    coverage_insert(&mut ctx, "body_comp", body_cov);

    // ── Garmin ───────────────────────────────────────────────────────────────
    let g = garmin_service::latest_daily(conn, Some(period_end)).await?;
    let garmin_rows = garmin_service::list_daily_between(conn, prev_start, period_end).await?;
    let mut garmin_activities: Vec<GarminActivity> = Vec::new();
    let garmin_activities_truncated;
    {
        let rows = conn
            .query_all(
                "SELECT * FROM garmin_activities WHERE date >= ? AND date <= ? \
                 ORDER BY date, start_time, id LIMIT ?",
                params![prev_start, period_end, (_GARMIN_ACTIVITY_LIMIT + 1) as i64],
            )
            .await?;
        garmin_activities_truncated = rows.len() > _GARMIN_ACTIVITY_LIMIT;
        for row in rows.iter().take(_GARMIN_ACTIVITY_LIMIT) {
            garmin_activities.push(GarminActivity::from_row(row)?);
        }
    }
    let total_days_logged = conn
        .query_scalar_i64(
            "SELECT COUNT(*) AS v FROM garmin_daily WHERE date <= ? AND (\
             sleep_score IS NOT NULL OR sleep_seconds IS NOT NULL OR resting_hr IS NOT NULL \
             OR hrv_avg IS NOT NULL OR body_battery_high IS NOT NULL OR avg_stress IS NOT NULL \
             OR steps IS NOT NULL OR active_calories IS NOT NULL)",
            params![period_end],
        )
        .await?
        .unwrap_or(0);

    if g.is_some() || !garmin_activities.is_empty() {
        let mut headline = match &g {
            Some(row) => garmin_daily_row(row),
            None => {
                let mut m = Map::new();
                m.insert("date".into(), Value::Null);
                m
            }
        };
        headline.insert(
            "advice".into(),
            garmin_service::recovery_advice_for(conn, g.as_ref())
                .await?
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        headline.insert("total_days_logged".into(), json!(total_days_logged));
        let activities: Vec<Value> = garmin_activities
            .iter()
            .map(|row| {
                let mut m = garmin_activity_row(row);
                m.insert(
                    "period".into(),
                    period_name(row.date, &window)
                        .map(|s| Value::String(s.to_string()))
                        .unwrap_or(Value::Null),
                );
                Value::Object(m)
            })
            .collect();
        headline.insert(
            "activities".into(),
            if activities.is_empty() {
                Value::Null
            } else {
                Value::Array(activities)
            },
        );
        ctx.insert("garmin".into(), Value::Object(headline));
    } else {
        ctx.insert("garmin".into(), Value::Null);
    }

    let garmin_metric_counts = |start: Date, end: Date| -> Map<String, Value> {
        let mut counts_idx = [0usize; 40];
        for row in &garmin_rows {
            if !(start <= row.date && row.date <= end) {
                continue;
            }
            for (idx, key) in GARMIN_DAILY_FIELDS.iter().enumerate() {
                if garmin_field_present(row, key) {
                    counts_idx[idx] += 1;
                }
            }
        }
        let mut counts = Map::new();
        for (idx, key) in GARMIN_DAILY_FIELDS.iter().enumerate() {
            if counts_idx[idx] > 0 {
                counts.insert((*key).to_string(), json!(counts_idx[idx]));
            }
        }
        counts
    };
    let garmin_headline_outside_windows = g
        .as_ref()
        .is_some_and(|row| !garmin_rows.iter().any(|r| r.id == row.id));
    let mut garmin_dates: Vec<Date> = garmin_rows.iter().map(|r| r.date).collect();
    garmin_dates.extend(garmin_activities.iter().map(|r| r.date));
    if garmin_headline_outside_windows {
        if let Some(g) = &g {
            garmin_dates.push(g.date);
        }
    }
    let mut metric_samples = Map::new();
    metric_samples.insert(
        "current".into(),
        Value::Object(garmin_metric_counts(period_start, period_end)),
    );
    metric_samples.insert(
        "previous".into(),
        Value::Object(garmin_metric_counts(prev_start, prev_end)),
    );
    let mut extra = Map::new();
    extra.insert("daily_rows".into(), json!(garmin_rows.len()));
    extra.insert("activity_rows".into(), json!(garmin_activities.len()));
    extra.insert(
        "headline_outside_windows".into(),
        Value::Bool(garmin_headline_outside_windows),
    );
    extra.insert("activity_limit".into(), json!(_GARMIN_ACTIVITY_LIMIT));
    extra.insert(
        "activities_truncated".into(),
        Value::Bool(garmin_activities_truncated),
    );
    extra.insert("metric_samples".into(), Value::Object(metric_samples));
    let garmin_cov = coverage(
        "garmin",
        true,
        &garmin_dates,
        &window,
        Some(
            (garmin_rows.len()
                + garmin_activities.len()
                + usize::from(garmin_headline_outside_windows)) as i64,
        ),
        garmin_activities_truncated,
        Some(extra),
    );
    coverage_insert(&mut ctx, "garmin", garmin_cov);

    // ── Hevy ─────────────────────────────────────────────────────────────────
    let since = period_start;
    let hevy_enabled = module_on("hevy");
    let mut hevy_rows: Vec<hevy_service::HevyWorkout> = Vec::new();
    let mut hevy_truncated = false;
    let mut last_workout: Option<Date> = None;
    if hevy_enabled {
        let mut all = hevy_service::list_workouts(conn, 10_000).await?;
        all.retain(|w| w.date >= prev_start && w.date <= period_end);
        all.sort_by_key(|w| (w.date, w.start_time, w.id));
        hevy_truncated = all.len() > _HEVY_SESSION_LIMIT;
        all.truncate(_HEVY_SESSION_LIMIT);
        hevy_rows = all;
        last_workout = conn
            .query_one(
                "SELECT MAX(date) AS d FROM hevy_workouts WHERE date <= ?",
                params![period_end],
            )
            .await?
            .and_then(|r| r.opt_date("d"));
    }
    let mut sessions: Vec<Value> = Vec::new();
    for row in &hevy_rows {
        let summary = hevy_service::workout_summary(row);
        let mut obj = match summary {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        obj.insert("in_period".into(), Value::Bool(row.date >= since));
        obj.insert(
            "period".into(),
            period_name(row.date, &window)
                .map(|s| Value::String(s.to_string()))
                .unwrap_or(Value::Null),
        );
        obj.insert("source".into(), Value::String(row.source.clone()));
        sessions.push(Value::Object(obj));
    }
    let mut gaps: Vec<i64> = Vec::new();
    for pair in sessions.windows(2) {
        let a = pair[0].get("date").and_then(Value::as_str).unwrap_or("");
        let b = pair[1].get("date").and_then(Value::as_str).unwrap_or("");
        if let (Ok(da), Ok(db)) = (Date::strptime("%Y-%m-%d", a), Date::strptime("%Y-%m-%d", b)) {
            gaps.push(i64::from((db - da).get_days()));
        }
    }
    let hevy_value = if hevy_enabled {
        let total_workouts = sessions
            .iter()
            .filter(|s| s.get("in_period").and_then(Value::as_bool).unwrap_or(false))
            .count();
        let mean_gap = if gaps.is_empty() {
            None
        } else {
            Some(round1(gaps.iter().sum::<i64>() as f64 / gaps.len() as f64))
        };
        json!({
            "total_workouts": total_workouts,
            "last_workout": last_workout.map(|d| d.strftime("%Y-%m-%d").to_string()),
            "mean_gap_days": mean_gap,
            "gap_samples": gaps.len(),
            "sessions": if sessions.is_empty() { Value::Null } else { Value::Array(sessions.clone()) },
        })
    } else {
        Value::Null
    };
    ctx.insert("hevy".into(), hevy_value);
    let hevy_latest_outside =
        last_workout.is_some_and(|last| !hevy_rows.iter().any(|r| r.date == last));
    let mut hevy_dates: Vec<Date> = hevy_rows.iter().map(|r| r.date).collect();
    if hevy_latest_outside {
        if let Some(last) = last_workout {
            hevy_dates.push(last);
        }
    }
    let mut extra = Map::new();
    extra.insert("session_limit".into(), json!(_HEVY_SESSION_LIMIT));
    extra.insert("session_rows_in_windows".into(), json!(hevy_rows.len()));
    extra.insert(
        "latest_outside_windows".into(),
        Value::Bool(hevy_latest_outside),
    );
    let hevy_cov = coverage(
        "hevy",
        hevy_enabled,
        &hevy_dates,
        &window,
        Some((hevy_rows.len() + usize::from(hevy_latest_outside)) as i64),
        hevy_truncated,
        Some(extra),
    );
    coverage_insert(&mut ctx, "hevy", hevy_cov);

    // ── Labs ─────────────────────────────────────────────────────────────────
    let all_lab_rows: Vec<LabResult> = conn
        .query_all(
            "SELECT * FROM lab_results WHERE date <= ? ORDER BY date DESC, id DESC",
            params![period_end],
        )
        .await?
        .iter()
        .map(lab_result_from_row)
        .collect::<CoreResult<Vec<_>>>()?;
    let total_lab_rows_as_of = all_lab_rows.len() as i64;

    let window_lab_rows: Vec<LabResult> = all_lab_rows
        .iter()
        .filter(|r| r.date >= prev_start && r.date <= period_end)
        .cloned()
        .collect();
    let mut recent_by_series: HashMap<(String, Option<String>), usize> = HashMap::new();
    let mut recent_lab_rows: Vec<LabResult> = Vec::new();
    for row in &all_lab_rows {
        let key = (row.marker.clone(), row.unit.clone());
        let count = recent_by_series.entry(key).or_insert(0);
        if *count < _LAB_HISTORY_PER_MARKER {
            *count += 1;
            recent_lab_rows.push(row.clone());
        }
    }
    let mut lab_rows_by_id: BTreeMap<i64, LabResult> = BTreeMap::new();
    for row in window_lab_rows.into_iter().chain(recent_lab_rows) {
        lab_rows_by_id.entry(row.id).or_insert(row);
    }
    let mut lab_rows: Vec<LabResult> = lab_rows_by_id.into_values().collect();
    lab_rows.sort_by_key(|a| std::cmp::Reverse((a.date, a.id)));
    let labs_truncated = total_lab_rows_as_of > lab_rows.len() as i64;

    let marker_catalog_rows: Vec<LabMarker> = conn
        .query_all("SELECT * FROM lab_markers ORDER BY name", vec![])
        .await?
        .iter()
        .map(lab_marker_from_row)
        .collect::<CoreResult<Vec<_>>>()?;
    let marker_catalog: HashMap<String, LabMarker> = marker_catalog_rows
        .into_iter()
        .map(|m| (m.name.clone(), m))
        .collect();

    let mut marker_groups_map: HashMap<String, usize> = HashMap::new();
    let mut marker_groups: Vec<(String, Vec<LabResult>)> = Vec::new();
    for row in &lab_rows {
        if let Some(&idx) = marker_groups_map.get(&row.marker) {
            marker_groups[idx].1.push(row.clone());
        } else {
            marker_groups_map.insert(row.marker.clone(), marker_groups.len());
            marker_groups.push((row.marker.clone(), vec![row.clone()]));
        }
    }
    let latest_labs: Vec<LabResult> = marker_groups
        .iter()
        .map(|(_, rows)| rows[0].clone())
        .collect();
    let results_in_period: Vec<LabResult> = lab_rows
        .iter()
        .filter(|r| period_start <= r.date && r.date <= period_end)
        .cloned()
        .collect();

    let mut retest_rows: Vec<Value> = Vec::new();
    for (marker, rows) in &marker_groups {
        let latest = &rows[0];
        let catalog = marker_catalog.get(marker);
        let interval = catalog.and_then(|c| c.retest_interval_days);
        let next_retest = interval
            .filter(|v| *v != 0)
            .map(|days| latest.date + days.days());
        let deferred = catalog
            .and_then(|c| c.defer_until)
            .is_some_and(|d| d > period_end);
        retest_rows.push(json!({
            "marker": marker,
            "latest_date": latest.date.strftime("%Y-%m-%d").to_string(),
            "tier": catalog.map(|c| c.tier),
            "retest_interval_days": interval,
            "next_retest_date": next_retest.map(|d| d.strftime("%Y-%m-%d").to_string()),
            "defer_until": catalog.and_then(|c| c.defer_until).map(|d| d.strftime("%Y-%m-%d").to_string()),
            "due": next_retest.is_some_and(|d| d <= period_end) && !deferred,
            "note": catalog.and_then(|c| c.note.clone()),
        }));
    }

    struct LabView {
        flag: Option<String>,
        ref_low: Option<f64>,
        ref_high: Option<f64>,
    }
    let mut lab_view: HashMap<i64, LabView> = HashMap::new();
    for row in &lab_rows {
        let catalog = marker_catalog.get(&row.marker);
        let (ref_low, ref_high) = labs_service::effective_range(row, catalog);
        lab_view.insert(
            row.id,
            LabView {
                flag: labs_service::effective_flag(row, catalog),
                ref_low,
                ref_high,
            },
        );
    }
    let lab_result_json = |row: &LabResult| -> Value {
        let view = &lab_view[&row.id];
        json!({
            "marker": row.marker,
            "value": row.value,
            "unit": row.unit,
            "flag": view.flag,
            "date": row.date.strftime("%Y-%m-%d").to_string(),
            "ref_low": view.ref_low,
            "ref_high": view.ref_high,
            "lab_name": row.lab_name,
            "note": row.note,
            "source": row.source,
        })
    };

    let mut trend_series_map: HashMap<(String, Option<String>), usize> = HashMap::new();
    let mut trend_series: LabTrendSeries = Vec::new();
    for (marker, rows) in &marker_groups {
        for row in rows {
            let key = (
                marker.clone(),
                labs_service::unit_class(row.unit.as_deref()),
            );
            if let Some(&idx) = trend_series_map.get(&key) {
                trend_series[idx].1.push(row.clone());
            } else {
                trend_series_map.insert(key.clone(), trend_series.len());
                trend_series.push((key, vec![row.clone()]));
            }
        }
    }
    let mut trends: Vec<Value> = Vec::new();
    for ((marker, _unit_class), rows) in &trend_series {
        if rows.len() < 2 {
            continue;
        }
        let latest = &lab_view[&rows[0].id];
        let mut points: Vec<Value> = Vec::new();
        for row in rows.iter().take(_LAB_HISTORY_PER_MARKER).rev() {
            let view = &lab_view[&row.id];
            let mut point = Map::new();
            point.insert(
                "date".into(),
                Value::String(row.date.strftime("%Y-%m-%d").to_string()),
            );
            point.insert("value".into(), json!(row.value));
            point.insert(
                "flag".into(),
                view.flag.clone().map(Value::String).unwrap_or(Value::Null),
            );
            if (view.ref_low, view.ref_high) != (latest.ref_low, latest.ref_high) {
                point.insert(
                    "ref_low".into(),
                    view.ref_low.map(|v| json!(v)).unwrap_or(Value::Null),
                );
                point.insert(
                    "ref_high".into(),
                    view.ref_high.map(|v| json!(v)).unwrap_or(Value::Null),
                );
            }
            points.push(Value::Object(point));
        }
        trends.push(json!({
            "marker": marker,
            "unit": rows[0].unit,
            "ref_low": latest.ref_low,
            "ref_high": latest.ref_high,
            "points": points,
        }));
    }
    let out_of_range: Vec<Value> = latest_labs
        .iter()
        .filter(|row| {
            labs_service::is_out_of_range(lab_view[&row.id].flag.as_deref()) && {
                let days = i64::from((period_end - row.date).get_days());
                (0..=14).contains(&days)
            }
        })
        .map(lab_result_json)
        .collect();
    let results_in_period_json: Vec<Value> = results_in_period
        .iter()
        .rev()
        .map(lab_result_json)
        .collect();
    let retest_filtered: Vec<Value> = retest_rows
        .iter()
        .filter(|r| {
            r.get("due").and_then(Value::as_bool).unwrap_or(false)
                || !r
                    .get("retest_interval_days")
                    .map(Value::is_null)
                    .unwrap_or(true)
        })
        .cloned()
        .collect();
    ctx.insert(
        "labs".into(),
        json!({
            "out_of_range": out_of_range,
            "results_in_period": if results_in_period_json.is_empty() { Value::Null } else { Value::Array(results_in_period_json) },
            "trends": if trends.is_empty() { Value::Null } else { Value::Array(trends) },
            "retest": if retest_filtered.is_empty() { Value::Null } else { Value::Array(retest_filtered) },
        }),
    );
    let lab_dates: Vec<Date> = lab_rows.iter().map(|r| r.date).collect();
    let mut extra = Map::new();
    extra.insert("markers".into(), json!(marker_groups.len()));
    extra.insert(
        "history_limit_per_marker".into(),
        json!(_LAB_HISTORY_PER_MARKER),
    );
    extra.insert(
        "total_rows_as_of_period_end".into(),
        json!(total_lab_rows_as_of),
    );
    let labs_cov = coverage(
        "labs",
        true,
        &lab_dates,
        &window,
        None,
        labs_truncated,
        Some(extra),
    );
    coverage_insert(&mut ctx, "labs", labs_cov);

    // ── Medical records ──────────────────────────────────────────────────────
    let medical = vitals_labs::list_records(
        conn,
        vitals_labs::RecordListFilter {
            start_date: Some(period_end - _MEDICAL_RECORD_DAYS.days()),
            end_date: Some(period_end),
            limit: Some(_MEDICAL_RECORD_LIMIT as i64),
            ..Default::default()
        },
    )
    .await?;
    let medical_dates: Vec<Date> = medical.items.iter().map(|r| r.date).collect();
    let medical_records: Vec<Value> = medical
        .items
        .iter()
        .map(|r| {
            json!({
                "date": r.date.strftime("%Y-%m-%d").to_string(),
                "kind": r.kind,
                "title": r.title,
                "specialty": r.specialty,
                "clinic": r.clinic,
                "summary": clip_text(r.summary.as_deref()),
                "findings": clip_text(r.findings.as_deref()),
                "recommendations": clip_text(r.recommendations.as_deref()),
                "follow_up_date": r.follow_up_date.map(|d| d.strftime("%Y-%m-%d").to_string()),
            })
        })
        .collect();
    ctx.insert(
        "medical".into(),
        if medical_records.is_empty() {
            Value::Null
        } else {
            json!({ "medical_records": medical_records })
        },
    );
    let mut extra = Map::new();
    extra.insert("lookback_days".into(), json!(_MEDICAL_RECORD_DAYS));
    let medical_cov = coverage(
        "labs",
        true,
        &medical_dates,
        &window,
        Some(medical.total),
        medical.total > medical_dates.len() as i64,
        Some(extra),
    );
    coverage_insert(&mut ctx, "medical", medical_cov);

    // ── Nutrition ────────────────────────────────────────────────────────────
    let nutrition_enabled = module_on("nutrition");
    let all_meals = if nutrition_enabled {
        nutrition_service::list_meals(conn, Some(prev_start), Some(period_end)).await?
    } else {
        Vec::new()
    };
    let mut all_meals_idx: HashMap<Date, usize> = HashMap::new();
    let mut all_meals_by_date: Vec<(Date, Vec<nutrition_service::MealLog>)> = Vec::new();
    for meal in &all_meals {
        if let Some(&idx) = all_meals_idx.get(&meal.date) {
            all_meals_by_date[idx].1.push(meal.clone());
        } else {
            all_meals_idx.insert(meal.date, all_meals_by_date.len());
            all_meals_by_date.push((meal.date, vec![meal.clone()]));
        }
    }
    let nutrition_day_totals = |meals: &[nutrition_service::MealLog]| -> Map<String, Value> {
        let mut out = Map::new();
        for (key, attr) in NUTRITION_FIELDS {
            let values: Vec<f64> = meals
                .iter()
                .filter_map(|m| match *attr {
                    "calories" => m.calories,
                    "protein_g" => m.protein_g,
                    "fat_g" => m.fat_g,
                    "carbs_g" => m.carbs_g,
                    _ => None,
                })
                .collect();
            if values.is_empty() {
                out.insert((*key).to_string(), Value::Null);
            } else {
                out.insert((*key).to_string(), json!(round1(values.iter().sum())));
            }
        }
        out
    };
    let nutrition_totals_by_date: Vec<(Date, Map<String, Value>)> = all_meals_by_date
        .iter()
        .map(|(d, meals)| (*d, nutrition_day_totals(meals)))
        .collect();
    let nutrition_meals: Vec<&nutrition_service::MealLog> =
        all_meals.iter().filter(|m| m.date >= since).collect();
    if nutrition_meals.is_empty() {
        ctx.insert("nutrition".into(), Value::Null);
    } else {
        let current_totals: Vec<&Map<String, Value>> = nutrition_totals_by_date
            .iter()
            .filter(|(d, _)| period_start <= *d && *d <= period_end)
            .map(|(_, totals)| totals)
            .collect();
        let days_with_logs = current_totals.len();
        let meals_after_21 = nutrition_meals
            .iter()
            .filter(|m| m.eaten_at.is_some_and(|t| t.hour() >= 21))
            .count();
        let goals = nutrition_service::get_goals_json(&cfg);
        let avg = |key: &str| -> Option<f64> {
            mean_opt(
                current_totals
                    .iter()
                    .filter_map(|t| t.get(key).and_then(value_as_f64)),
            )
        };
        let mut metric_samples = Map::new();
        for (key, _) in NUTRITION_FIELDS {
            let n = current_totals
                .iter()
                .filter(|t| t.get(*key).map(|v| !v.is_null()).unwrap_or(false))
                .count();
            metric_samples.insert((*key).to_string(), json!(n));
        }
        ctx.insert(
            "nutrition".into(),
            json!({
                "avg_calories_per_day": avg("calories"),
                "avg_protein_per_day_g": avg("protein_g"),
                "avg_fat_per_day_g": avg("fat_g"),
                "avg_carbs_per_day_g": avg("carbs_g"),
                "days_with_logs": days_with_logs,
                "total_meals": nutrition_meals.len(),
                "meals_after_21": meals_after_21,
                "metric_samples": Value::Object(metric_samples),
                "goals": goals,
            }),
        );
    }
    let meal_dates: Vec<Date> = all_meals.iter().map(|m| m.date).collect();
    let mut nutrition_metric_samples = Map::new();
    for (period, start, end) in [
        ("current", period_start, period_end),
        ("previous", prev_start, prev_end),
    ] {
        let mut counts = Map::new();
        for (key, _) in NUTRITION_FIELDS {
            let n = nutrition_totals_by_date
                .iter()
                .filter(|(d, _)| start <= *d && *d <= end)
                .filter(|(_, totals)| totals.get(*key).map(|v| !v.is_null()).unwrap_or(false))
                .count();
            counts.insert((*key).to_string(), json!(n));
        }
        nutrition_metric_samples.insert(period.to_string(), Value::Object(counts));
    }
    let mut extra = Map::new();
    extra.insert(
        "metric_samples".into(),
        Value::Object(nutrition_metric_samples),
    );
    let nutrition_cov = coverage(
        "nutrition",
        nutrition_enabled,
        &meal_dates,
        &window,
        None,
        false,
        Some(extra),
    );
    coverage_insert(&mut ctx, "nutrition", nutrition_cov);

    // ── Supplements ──────────────────────────────────────────────────────────
    let supplements_enabled = module_on("supplements");
    let all_supps = if supplements_enabled {
        supplements_service::list_supplements(conn, false).await?
    } else {
        Vec::new()
    };
    let supp_history = if supplements_enabled {
        supplements_service::periods_by_supplement(conn, None).await?
    } else {
        HashMap::new()
    };
    let active_supps: Vec<_> = all_supps.iter().filter(|s| s.active).collect();
    let shown_supps: Vec<_> = all_supps
        .iter()
        .filter(|row| {
            row.active
                || supp_history
                    .get(&row.id)
                    .and_then(|periods| supplements_service::last_stopped(periods))
                    .is_some_and(|stopped| period_start <= stopped && stopped <= period_end)
        })
        .collect();
    let supplement_rows: Vec<Value> = shown_supps
        .iter()
        .map(|s| {
            let periods = supp_history.get(&s.id).cloned().unwrap_or_default();
            let periods_value = supplements_service::periods_view(&periods);
            json!({
                "key": s.key,
                "name": s.name,
                "dose": s.dose,
                "timing": s.timing,
                "evidence": s.evidence,
                "contraindications": s.contraindications,
                "note": s.note,
                "source": s.source,
                "active": s.active,
                "periods": if periods_value.is_empty() { Value::Null } else { Value::Array(periods_value) },
            })
        })
        .collect();
    ctx.insert(
        "supplements".into(),
        if supplement_rows.is_empty() {
            Value::Null
        } else {
            Value::Array(supplement_rows)
        },
    );
    let mut extra = Map::new();
    extra.insert("active_rows".into(), json!(active_supps.len()));
    extra.insert("historical_state_reliable".into(), Value::Bool(true));
    let supps_cov = coverage(
        "supplements",
        supplements_enabled,
        &[],
        &window,
        Some(all_supps.len() as i64),
        false,
        Some(extra),
    );
    coverage_insert(&mut ctx, "supplements", supps_cov);

    // ── Skincare ─────────────────────────────────────────────────────────────
    let skincare_enabled = module_on("skincare");
    let mut skin_logs: Vec<Value> = Vec::new();
    let mut skin_obs: Vec<Value> = Vec::new();
    let mut skin_log_dates: Vec<Date> = Vec::new();
    let mut skin_obs_dates: Vec<Date> = Vec::new();
    let mut skin_logs_truncated = false;
    let mut skin_obs_truncated = false;
    let mut all_products: Vec<skincare_service::SkincareProduct> = Vec::new();
    let mut active_products: Vec<skincare_service::SkincareProduct> = Vec::new();
    let mut skin_obs_by_date_all: HashMap<Date, Vec<Value>> = HashMap::new();
    if skincare_enabled {
        let logs_raw = conn
            .query_all(
                "SELECT * FROM skincare_logs WHERE date >= ? AND date <= ? \
                 ORDER BY date DESC, id DESC LIMIT ?",
                params![prev_start, period_end, (_SKINCARE_EVENT_LIMIT + 1) as i64],
            )
            .await?;
        skin_logs_truncated = logs_raw.len() > _SKINCARE_EVENT_LIMIT;
        let mut log_rows: Vec<DbRow> = logs_raw.into_iter().take(_SKINCARE_EVENT_LIMIT).collect();
        log_rows.reverse();
        for row in &log_rows {
            skin_log_dates.push(row.date("date").unwrap_or(period_start));
            let applied: Vec<&str> = SKINCARE_FLAGS
                .iter()
                .filter(|flag| row.opt_bool(flag).unwrap_or(false))
                .copied()
                .collect();
            let date = row.date("date").unwrap_or(period_start);
            skin_logs.push(json!({
                "date": date.strftime("%Y-%m-%d").to_string(),
                "period": period_name(date, &window),
                "applied": applied,
                "note": row.opt_str("note"),
                "source": row.opt_str("source"),
            }));
        }
        // Single query for skincare_observations covering both windows.
        let obs_raw = conn
            .query_all(
                "SELECT * FROM skincare_observations WHERE date >= ? AND date <= ? \
                 ORDER BY date DESC, id DESC LIMIT ?",
                params![prev_start, period_end, (_SKINCARE_EVENT_LIMIT + 1) as i64],
            )
            .await?;
        skin_obs_truncated = obs_raw.len() > _SKINCARE_EVENT_LIMIT;
        for row in &obs_raw {
            if let Some(d) = row.date("date") {
                skin_obs_by_date_all.entry(d).or_default().push(json!({
                    "inflammation": row.opt_int("inflammation"),
                    "pih": row.opt_int("pih"),
                    "zone": row.opt_str("zone"),
                }));
            }
        }
        let mut obs_rows: Vec<DbRow> = obs_raw.into_iter().take(_SKINCARE_EVENT_LIMIT).collect();
        obs_rows.reverse();
        for row in &obs_rows {
            let date = row.date("date").unwrap_or(period_start);
            skin_obs_dates.push(date);
            skin_obs.push(json!({
                "date": date.strftime("%Y-%m-%d").to_string(),
                "inflammation": row.opt_int("inflammation"),
                "pih": row.opt_int("pih"),
                "zone": row.opt_str("zone"),
                "note": row.opt_str("note"),
                "source": row.opt_str("source"),
            }));
        }
        all_products = skincare_service::list_products(conn, false).await?;
        active_products = all_products.iter().filter(|p| p.active).cloned().collect();
    }
    let current_skin_obs: Vec<Value> = skin_obs
        .iter()
        .filter(|o| {
            o.get("date")
                .and_then(Value::as_str)
                .and_then(|d| Date::strptime("%Y-%m-%d", d).ok())
                .is_some_and(|d| d >= period_start)
        })
        .cloned()
        .collect();
    let current_skin_logs: Vec<&Value> = skin_logs
        .iter()
        .filter(|l| {
            l.get("date")
                .and_then(Value::as_str)
                .and_then(|d| Date::strptime("%Y-%m-%d", d).ok())
                .is_some_and(|d| d >= period_start)
        })
        .collect();
    if !current_skin_obs.is_empty() || !current_skin_logs.is_empty() || !active_products.is_empty()
    {
        let recent_observations = current_skin_obs;
        let products: Vec<Value> = active_products
            .iter()
            .map(|p| {
                json!({
                    "name": p.name,
                    "type": p.r#type,
                    "active_ingredient": p.active_ingredient,
                    "default_time": p.default_time,
                    "schedule_days": p.schedule_days,
                    "usage_instructions": p.usage_instructions,
                    "state_is_current_catalog": true,
                })
            })
            .collect();
        let comparison_logs: Vec<Value> = skin_logs
            .iter()
            .filter(|l| {
                l.get("date")
                    .and_then(Value::as_str)
                    .and_then(|d| Date::strptime("%Y-%m-%d", d).ok())
                    .is_some_and(|d| d <= prev_end)
            })
            .cloned()
            .collect();
        let comparison_obs: Vec<Value> = skin_obs
            .iter()
            .filter(|o| {
                o.get("date")
                    .and_then(Value::as_str)
                    .and_then(|d| Date::strptime("%Y-%m-%d", d).ok())
                    .is_some_and(|d| d <= prev_end)
            })
            .cloned()
            .collect();
        ctx.insert(
            "skincare".into(),
            json!({
                "recent_observations": recent_observations,
                "active_products": active_products.len(),
                "products": if products.is_empty() { Value::Null } else { Value::Array(products) },
                "logs": if current_skin_logs.is_empty() { Value::Null } else { Value::Array(current_skin_logs.into_iter().cloned().collect()) },
                "comparison_logs": if comparison_logs.is_empty() { Value::Null } else { Value::Array(comparison_logs) },
                "comparison_observations": if comparison_obs.is_empty() { Value::Null } else { Value::Array(comparison_obs) },
            }),
        );
    } else {
        ctx.insert("skincare".into(), Value::Null);
    }
    let mut skin_dates = skin_log_dates.clone();
    skin_dates.extend(skin_obs_dates.iter().copied());
    let mut extra = Map::new();
    extra.insert("product_rows".into(), json!(active_products.len()));
    extra.insert(
        "event_limit_per_collection".into(),
        json!(_SKINCARE_EVENT_LIMIT),
    );
    extra.insert("logs_truncated".into(), Value::Bool(skin_logs_truncated));
    extra.insert(
        "observations_truncated".into(),
        Value::Bool(skin_obs_truncated),
    );
    extra.insert(
        "historical_product_state_reliable".into(),
        Value::Bool(false),
    );
    let skin_cov = coverage(
        "skincare",
        skincare_enabled,
        &skin_dates,
        &window,
        Some((skin_logs.len() + skin_obs.len() + all_products.len()) as i64),
        skin_logs_truncated || skin_obs_truncated,
        Some(extra),
    );
    coverage_insert(&mut ctx, "skincare", skin_cov);

    // ── Genetics ─────────────────────────────────────────────────────────────
    let genetics_enabled = module_on("genetics");
    let mut variants: Vec<vitals_labs::models::GeneticVariant> = Vec::new();
    let mut genetics_truncated = false;
    if genetics_enabled {
        let rows = conn
            .query_all(
                "SELECT * FROM genetic_variants WHERE marker IS NOT NULL \
                 OR impact IS NOT NULL OR interpretation IS NOT NULL OR action_notes IS NOT NULL \
                 ORDER BY gene, rsid LIMIT ?",
                params![(_GENETICS_LIMIT + 1) as i64],
            )
            .await?;
        genetics_truncated = rows.len() > _GENETICS_LIMIT;
        for row in rows.iter().take(_GENETICS_LIMIT) {
            variants.push(vitals_labs::models::genetic_variant_from_row(row)?);
        }
    }
    let genetics_json: Vec<Value> = variants
        .iter()
        .map(|row| {
            json!({
                "marker": row.marker,
                "gene": row.gene,
                "rsid": row.rsid,
                "genotype": row.genotype,
                "impact": row.impact,
                "impact_domain": row.impact_domain,
                "interpretation": row.interpretation,
                "action_notes": row.action_notes,
                "source": row.source,
            })
        })
        .collect();
    ctx.insert(
        "genetics".into(),
        if genetics_json.is_empty() {
            Value::Null
        } else {
            Value::Array(genetics_json)
        },
    );
    let genetics_cov = coverage(
        "genetics",
        genetics_enabled,
        &[],
        &window,
        Some(variants.len() as i64),
        genetics_truncated,
        None,
    );
    coverage_insert(&mut ctx, "genetics", genetics_cov);

    // ── Alerts ───────────────────────────────────────────────────────────────
    let active_alerts: Vec<DbRow> = alerts_service::list_active(conn, None)
        .await?
        .into_iter()
        .filter(|row| {
            row.datetime("created_at")
                .map(|dt| dt.date() <= period_end)
                .unwrap_or(false)
                && row
                    .opt_str("domain")
                    .map(|d| domain_visible(&d))
                    .unwrap_or(false)
        })
        .collect();
    let alerts_json: Vec<Value> = active_alerts
        .iter()
        .map(|a| {
            json!({
                "severity": a.opt_str("severity"),
                "domain": a.opt_str("domain"),
                "message": a.opt_str("message"),
                "alert_key": a.opt_str("alert_key"),
            })
        })
        .collect();
    ctx.insert(
        "alerts".into(),
        if alerts_json.is_empty() {
            Value::Null
        } else {
            Value::Array(alerts_json)
        },
    );
    let alerts_cov = coverage(
        "reports",
        true,
        &[],
        &window,
        Some(active_alerts.len() as i64),
        false,
        None,
    );
    coverage_insert(&mut ctx, "alerts", alerts_cov);

    // ── HRT ──────────────────────────────────────────────────────────────────
    let hrt_enabled = module_on("hrt");
    let mut cycle: Option<vitals_therapy::models::HrtCycle> = None;
    let mut hrt_all_doses: Vec<vitals_therapy::models::HrtDose> = Vec::new();
    let mut hrt_effects: Vec<vitals_therapy::models::HrtSideEffect> = Vec::new();
    let mut planned_hrt: Vec<Value> = Vec::new();
    let mut hrt_truncated = false;
    let mut doses_truncated = false;
    let mut hrt_effects_truncated = false;
    let mut planned_truncated = false;
    let mut compound_names: HashMap<String, vitals_therapy::models::HrtCompound> = HashMap::new();
    if hrt_enabled {
        cycle = hrt_cycle_service::active_cycle(conn, Some(period_end)).await?;
        let mut doses: Vec<_> =
            hrt_service::list_doses(conn, Some(prev_start), Some(period_end), None)
                .await?
                .into_iter()
                .collect();
        doses.sort_by_key(|d| (d.date, d.id));
        doses_truncated = doses.len() > _TREATMENT_EVENT_LIMIT;
        doses.truncate(_TREATMENT_EVENT_LIMIT);
        hrt_all_doses = doses;
        let mut effects: Vec<_> = hrt_service::list_side_effects(conn)
            .await?
            .into_iter()
            .filter(|e| e.date >= prev_start && e.date <= period_end)
            .collect();
        effects.sort_by_key(|e| (e.date, e.id));
        hrt_effects_truncated = effects.len() > _TREATMENT_EVENT_LIMIT;
        effects.truncate(_TREATMENT_EVENT_LIMIT);
        hrt_effects = effects;
        for c in hrt_service::list_compounds(conn, false, None).await? {
            compound_names.insert(c.key.clone(), c);
        }
        if let Some(cycle_ref) = &cycle {
            let all_planned = hrt_cycle_service::planned_administrations(
                conn,
                prev_start,
                period_end,
                Some(cycle_ref),
            )
            .await?;
            planned_truncated = all_planned.len() > _TREATMENT_EVENT_LIMIT;
            planned_hrt = all_planned
                .into_iter()
                .take(_TREATMENT_EVENT_LIMIT)
                .collect();
        }
        hrt_truncated = doses_truncated || hrt_effects_truncated || planned_truncated;
    }
    let hrt_dose_row = |row: &vitals_therapy::models::HrtDose| -> Value {
        let meta = compound_names.get(&row.compound_key);
        json!({
            "date": row.date.strftime("%Y-%m-%d").to_string(),
            "period": period_name(row.date, &window),
            "compound_key": row.compound_key,
            "compound": meta.map(|c| c.name.clone()),
            "compound_ru": meta.and_then(|c| c.name_ru.clone()),
            "dose": row.dose,
            "unit": row.unit,
            "site": row.site,
            "note": row.note,
            "source": row.source,
        })
    };
    let hrt_doses: Vec<&vitals_therapy::models::HrtDose> = hrt_all_doses
        .iter()
        .filter(|r| r.date >= period_start)
        .collect();
    let previous_hrt_doses: Vec<&vitals_therapy::models::HrtDose> = hrt_all_doses
        .iter()
        .filter(|r| r.date <= prev_end)
        .collect();
    let current_hrt_effects: Vec<&vitals_therapy::models::HrtSideEffect> = hrt_effects
        .iter()
        .filter(|r| r.date >= period_start)
        .collect();
    let previous_hrt_effects: Vec<&vitals_therapy::models::HrtSideEffect> =
        hrt_effects.iter().filter(|r| r.date <= prev_end).collect();
    let hrt_value = if cycle.is_some() || !hrt_all_doses.is_empty() || !hrt_effects.is_empty() {
        let cycle_value = cycle.as_ref().map(|c| {
            let items: Vec<Value> = c
                .items
                .iter()
                .map(|item| {
                    let meta = compound_names.get(&item.compound_key);
                    json!({
                        "compound_key": item.compound_key,
                        "name": meta.map(|x| x.name.clone()),
                        "name_ru": meta.and_then(|x| x.name_ru.clone()),
                        "class": meta.map(|x| x.compound_class.clone()),
                        "route": meta.map(|x| x.route.clone()),
                        "half_life_hours": meta.and_then(|x| x.half_life_hours),
                        "unit": item.unit,
                        "start_offset_days": item.start_offset_days,
                        "schedule": item.schedule,
                        "note": item.note,
                    })
                })
                .collect();
            json!({
                "kind": c.kind,
                "name": c.name,
                "start_date": c.start_date.strftime("%Y-%m-%d").to_string(),
                "end_date": c.end_date.map(|d| d.strftime("%Y-%m-%d").to_string()),
                "note": c.note,
                "compounds": c.items.iter().map(|i| i.compound_key.clone()).collect::<Vec<_>>(),
                "items": items,
            })
        });
        let side_effect_json =
            |row: &vitals_therapy::models::HrtSideEffect, period: &str| -> Value {
                json!({
                    "date": row.date.strftime("%Y-%m-%d").to_string(),
                    "period": period,
                    "effect_type": row.effect_type,
                    "severity": row.severity,
                    "note": row.note,
                    "source": row.source,
                })
            };
        let planned_json: Vec<Value> = planned_hrt
            .iter()
            .map(|item| {
                let date_str = item.get("date").and_then(Value::as_str).unwrap_or("");
                let date = Date::strptime("%Y-%m-%d", date_str).ok();
                let key = item
                    .get("compound_key")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                json!({
                    "date": date_str,
                    "period": date.and_then(|d| period_name(d, &window)),
                    "compound_key": key,
                    "compound": compound_names.get(key).map(|c| c.name.clone()),
                    "dose": item.get("dose").cloned().unwrap_or(Value::Null),
                    "unit": item.get("unit").cloned().unwrap_or(Value::Null),
                })
            })
            .collect();
        json!({
            "cycle": cycle_value,
            "doses": hrt_doses.iter().map(|r| hrt_dose_row(r)).collect::<Vec<_>>(),
            "side_effects": current_hrt_effects.iter().map(|r| side_effect_json(r, "current")).collect::<Vec<_>>(),
            "comparison_doses": if previous_hrt_doses.is_empty() { Value::Null } else { Value::Array(previous_hrt_doses.iter().map(|r| hrt_dose_row(r)).collect()) },
            "comparison_side_effects": if previous_hrt_effects.is_empty() { Value::Null } else { Value::Array(previous_hrt_effects.iter().map(|r| side_effect_json(r, "previous")).collect()) },
            "planned_administrations": if planned_json.is_empty() { Value::Null } else { Value::Array(planned_json) },
        })
    } else {
        Value::Null
    };
    ctx.insert("hrt".into(), hrt_value);
    let mut hrt_dates: Vec<Date> = Vec::new();
    hrt_dates.extend(hrt_all_doses.iter().map(|r| r.date));
    hrt_dates.extend(hrt_effects.iter().map(|r| r.date));
    if let Some(c) = &cycle {
        hrt_dates.push(c.start_date);
    }
    let mut extra = Map::new();
    extra.insert(
        "event_limit_per_collection".into(),
        json!(_TREATMENT_EVENT_LIMIT),
    );
    extra.insert("cycle_rows".into(), json!(usize::from(cycle.is_some())));
    extra.insert("planned_rows".into(), json!(planned_hrt.len()));
    extra.insert("doses_truncated".into(), Value::Bool(doses_truncated));
    extra.insert(
        "side_effects_truncated".into(),
        Value::Bool(hrt_effects_truncated),
    );
    extra.insert("planned_truncated".into(), Value::Bool(planned_truncated));
    let hrt_rows_count = (hrt_all_doses.len()
        + hrt_effects.len()
        + planned_hrt.len()
        + usize::from(cycle.is_some())) as i64;
    let hrt_cov = coverage(
        "hrt",
        hrt_enabled,
        &hrt_dates,
        &window,
        Some(hrt_rows_count),
        hrt_truncated,
        Some(extra),
    );
    coverage_insert(&mut ctx, "hrt", hrt_cov);

    // ── Timeline (first part: annotations, supplements, skincare, genetics) ──
    let timeline_enabled = module_on("timeline");
    let mut timeline_entries: Vec<Value> = Vec::new();
    if timeline_enabled {
        for row in
            timeline_service::list_annotations(conn, None, Some(since), Some(period_end)).await?
        {
            if !domain_visible(&row.domain) {
                continue;
            }
            timeline_entries.push(json!({
                "date": row.date.strftime("%Y-%m-%d").to_string(),
                "end_date": row.end_date.map(|d| d.strftime("%Y-%m-%d").to_string()),
                "kind": row.kind,
                "domain": row.domain,
                "title": row.title,
                "note": row.note,
                "source": "manual",
                "ref": format!("annotation:{}", row.id),
                "certainty": "exact",
            }));
        }
        if supplements_enabled {
            for ev in
                supplements_service::switch_events(conn, Some(since), Some(period_end)).await?
            {
                timeline_entries.push(json!({
                    "date": ev.date.strftime("%Y-%m-%d").to_string(),
                    "end_date": Value::Null,
                    "kind": format!("supplement_{}", ev.kind),
                    "domain": "supplements",
                    "title": ev.name,
                    "note": Value::Null,
                    "source": "derived",
                    "ref": format!("supplement_{}:{}", ev.kind, ev.period_id),
                    "certainty": if ev.inferred { "inferred" } else { "exact" },
                }));
            }
        }
        for product in &all_products {
            if let Some(created) = product.created_at {
                let added = created.date();
                if since <= added && added <= period_end {
                    timeline_entries.push(json!({
                        "date": added.strftime("%Y-%m-%d").to_string(),
                        "end_date": Value::Null,
                        "kind": "skincare_product_added",
                        "domain": "skincare",
                        "title": product.name,
                        "note": product.active_ingredient,
                        "source": "derived",
                        "ref": format!("skincare_added:{}", product.id),
                        "certainty": "audit_timestamp",
                    }));
                }
            }
            if let Some(updated) = product.updated_at {
                let removed = updated.date();
                if !product.active && since <= removed && removed <= period_end {
                    timeline_entries.push(json!({
                        "date": removed.strftime("%Y-%m-%d").to_string(),
                        "end_date": Value::Null,
                        "kind": "skincare_product_removed",
                        "domain": "skincare",
                        "title": product.name,
                        "note": Value::Null,
                        "source": "derived",
                        "ref": format!("skincare_removed:{}", product.id),
                        "certainty": "audit_timestamp",
                    }));
                }
            }
        }
        let mut genetics_by_day: BTreeMap<Date, usize> = BTreeMap::new();
        for row in &variants {
            if let Some(created) = row.created_at {
                let imported = created.date();
                if since <= imported && imported <= period_end {
                    *genetics_by_day.entry(imported).or_insert(0) += 1;
                }
            }
        }
        for (imported, count) in genetics_by_day {
            timeline_entries.push(json!({
                "date": imported.strftime("%Y-%m-%d").to_string(),
                "end_date": Value::Null,
                "kind": "genetics_import",
                "domain": "genetics",
                "title": format!("{count} curated variants imported"),
                "note": Value::Null,
                "source": "derived",
                "ref": format!("genetics_import:{}", imported.strftime("%Y-%m-%d")),
                "certainty": "audit_timestamp",
            }));
        }
    }

    // ── Signals ──────────────────────────────────────────────────────────────
    let signals_enabled = module_on("signals");
    let signal_limit = std::cmp::min(period_days * _SIGNALS_PER_DAY, 1000);
    let raw_signals = if signals_enabled {
        signals_service::list_signals(
            conn,
            None,
            None,
            Some(since),
            Some(period_end),
            false,
            signal_limit + 1,
        )
        .await?
    } else {
        Vec::new()
    };
    let signals_truncated = raw_signals.len() as i64 > signal_limit;
    let signals: Vec<signals_service::Signal> = raw_signals
        .into_iter()
        .take(signal_limit as usize)
        .collect();
    let signals_json: Vec<Value> = signals.iter().rev().map(signal_row).collect();
    ctx.insert(
        "signals".into(),
        if signals_json.is_empty() {
            Value::Null
        } else {
            Value::Array(signals_json)
        },
    );
    let signal_dates: Vec<Date> = signals.iter().map(|s| s.date).collect();
    let mut extra = Map::new();
    extra.insert("signal_limit".into(), json!(signal_limit));
    let signals_cov = coverage(
        "signals",
        signals_enabled,
        &signal_dates,
        &window,
        None,
        signals_truncated,
        Some(extra),
    );
    coverage_insert(&mut ctx, "signals", signals_cov);

    // ── Milestones ───────────────────────────────────────────────────────────
    let milestone_rows: Vec<DbRow> = conn
        .query_all(
            "SELECT * FROM milestones ORDER BY CASE WHEN deadline IS NULL THEN 1 ELSE 0 END, \
             deadline, id",
            vec![],
        )
        .await?;
    let active_milestones: Vec<&DbRow> = milestone_rows
        .iter()
        .filter(|row| {
            row.opt_str("status").as_deref() == Some("active")
                && row
                    .datetime("created_at")
                    .map(|dt| dt.date() <= period_end)
                    .unwrap_or(true)
                && row
                    .opt_str("domain")
                    .map(|d| domain_visible(&d))
                    .unwrap_or(false)
                // While the weight is held, a goal to lose more of it is on hold.
                && !(phase.is_maintain() && row.opt_str("domain").as_deref() == Some("weight"))
        })
        .collect();
    let latest_navy_bf = measurement_history
        .iter()
        .rev()
        .find_map(|row| row.get("body_fat_pct").and_then(value_as_f64));
    let latest_bia_bf = scan.as_ref().and_then(|s| {
        s.metrics
            .iter()
            .find(|m| m.metric_key == "body_fat_pct" && m.segment.is_none())
            .map(|m| m.value)
    });
    let mut milestone_context: Vec<Value> = Vec::new();
    for row in &active_milestones {
        let domain = row.opt_str("domain").unwrap_or_default();
        let target_value = row.opt_float("target_value");
        let mut current = None;
        let mut method: Option<&str> = None;
        if domain == "weight" && target_value.is_some() && latest_weight.is_some() {
            current = latest_kg;
        } else if domain == "body_comp" && target_value.is_some() {
            current = latest_bia_bf.or(latest_navy_bf);
            method = Some(if latest_bia_bf.is_some() {
                "bia"
            } else {
                "navy"
            });
        }
        let deadline = row.opt_date("deadline");
        let mut item = Map::new();
        item.insert("id".into(), json!(row.opt_int("id")));
        item.insert(
            "name".into(),
            row.opt_str("name")
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        item.insert("domain".into(), Value::String(domain));
        item.insert(
            "status".into(),
            row.opt_str("status")
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        item.insert(
            "target_value".into(),
            target_value.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        item.insert(
            "target_unit".into(),
            row.opt_str("target_unit")
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        item.insert(
            "deadline".into(),
            deadline
                .map(|d| Value::String(d.strftime("%Y-%m-%d").to_string()))
                .unwrap_or(Value::Null),
        );
        item.insert(
            "days_left".into(),
            deadline
                .map(|d| json!(i64::from((d - period_end).get_days())))
                .unwrap_or(Value::Null),
        );
        item.insert(
            "current".into(),
            current.map(|v| json!(round2(v))).unwrap_or(Value::Null),
        );
        item.insert(
            "remaining".into(),
            match (current, target_value) {
                (Some(c), Some(t)) => json!(round2(c - t)),
                _ => Value::Null,
            },
        );
        item.insert(
            "note".into(),
            row.opt_str("note")
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        item.insert("state_is_current_catalog".into(), Value::Bool(true));
        if let Some(method) = method {
            item.insert("method".into(), Value::String(method.to_string()));
        }
        milestone_context.push(Value::Object(item));
    }
    ctx.insert("milestones".into(), Value::Array(milestone_context));
    let mut extra = Map::new();
    extra.insert("historical_state_reliable".into(), Value::Bool(false));
    let milestones_cov = coverage(
        "milestones",
        true,
        &[],
        &window,
        Some(active_milestones.len() as i64),
        false,
        Some(extra),
    );
    coverage_insert(&mut ctx, "milestones", milestones_cov);

    if timeline_enabled {
        for row in &milestone_rows {
            let domain = row.opt_str("domain").unwrap_or_default();
            if !domain_visible(&domain) {
                continue;
            }
            let id = row.opt_int("id").unwrap_or(0);
            let name = row.opt_str("name");
            let note = row.opt_str("note");
            if let Some(created_at) = row.datetime("created_at") {
                let created = created_at.date();
                if since <= created && created <= period_end {
                    timeline_entries.push(json!({
                        "date": created.strftime("%Y-%m-%d").to_string(),
                        "end_date": Value::Null,
                        "kind": "milestone_created",
                        "domain": domain,
                        "title": name,
                        "note": note,
                        "source": "derived",
                        "ref": format!("milestone_created:{id}"),
                        "certainty": "audit_timestamp",
                    }));
                }
            }
            let status = row.opt_str("status").unwrap_or_default();
            if status == "achieved" || status == "missed" {
                if let Some(updated_at) = row.datetime("updated_at") {
                    let resolved = updated_at.date();
                    if since <= resolved && resolved <= period_end {
                        timeline_entries.push(json!({
                            "date": resolved.strftime("%Y-%m-%d").to_string(),
                            "end_date": Value::Null,
                            "kind": format!("milestone_{status}"),
                            "domain": domain,
                            "title": name,
                            "note": note,
                            "source": "derived",
                            "ref": format!("milestone_{status}:{id}"),
                            "certainty": "audit_timestamp",
                        }));
                    }
                }
            }
        }
    }
    timeline_entries.sort_by(|a, b| {
        let ad = a.get("date").and_then(Value::as_str).unwrap_or("");
        let bd = b.get("date").and_then(Value::as_str).unwrap_or("");
        let ar = a.get("ref").and_then(Value::as_str).unwrap_or("");
        let br = b.get("ref").and_then(Value::as_str).unwrap_or("");
        (ad, ar).cmp(&(bd, br))
    });
    let timeline_truncated = timeline_entries.len() > _TIMELINE_LIMIT;
    if timeline_truncated {
        timeline_entries = timeline_entries[timeline_entries.len() - _TIMELINE_LIMIT..].to_vec();
    }
    let timeline_dates: Vec<Date> = timeline_entries
        .iter()
        .filter_map(|item| {
            item.get("date")
                .and_then(Value::as_str)
                .and_then(|d| Date::strptime("%Y-%m-%d", d).ok())
        })
        .collect();
    ctx.insert(
        "timeline".into(),
        if timeline_entries.is_empty() {
            Value::Null
        } else {
            Value::Array(timeline_entries)
        },
    );
    let mut extra = Map::new();
    extra.insert("event_limit".into(), json!(_TIMELINE_LIMIT));
    let timeline_cov = coverage(
        "timeline",
        timeline_enabled,
        &timeline_dates,
        &window,
        None,
        timeline_truncated,
        Some(extra),
    );
    coverage_insert(&mut ctx, "timeline", timeline_cov);

    // ── Day context ──────────────────────────────────────────────────────────
    let day_rows: Vec<DbRow> = if signals_enabled {
        conn.query_all(
            "SELECT * FROM day_context WHERE date >= ? AND date <= ? ORDER BY date",
            params![since, period_end],
        )
        .await?
    } else {
        Vec::new()
    };
    let day_context_json: Vec<Value> = day_rows
        .iter()
        .map(|row| {
            let date = row.date("date").unwrap_or(period_start);
            let source = row
                .opt_str("source")
                .unwrap_or_else(|| "manual".to_string());
            let planned = as_object(Some(&row.opt_json("planned").unwrap_or(Value::Null)));
            let answers = as_object(Some(&row.opt_json("answers").unwrap_or(Value::Null)));
            resolved_day_context(date, &source, &planned, &answers)
        })
        .collect();
    ctx.insert(
        "day_context".into(),
        if day_context_json.is_empty() {
            Value::Null
        } else {
            Value::Array(day_context_json)
        },
    );
    let day_context_dates: Vec<Date> = day_rows.iter().filter_map(|r| r.date("date")).collect();
    let day_context_cov = coverage(
        "day_context",
        signals_enabled,
        &day_context_dates,
        &window,
        None,
        false,
        None,
    );
    coverage_insert(&mut ctx, "day_context", day_context_cov);

    // ── Environment ──────────────────────────────────────────────────────────
    let environment_enabled = module_on("environment");
    let mut env_nights: Vec<vitals_environment::types::NightSummary> = Vec::new();
    let mut env_truncated = false;
    if environment_enabled && window.mode == REPORT_MODE_CLOSED {
        let (found, truncated) = environment_context::nights(
            conn,
            Some(prev_start),
            Some(period_end),
            Some(environment_context::NIGHTS_LIMIT),
            None,
        )
        .await?;
        env_nights = found;
        env_truncated = truncated;
    }
    let environment_prefs = environment_settings::get_settings(conn).await;
    let environment_value = if env_nights.is_empty() {
        Value::Null
    } else {
        let nights_json: Vec<Value> = env_nights
            .iter()
            .map(|n| {
                let mut night = environment_context::night_dict(n, None);
                if let Some(obj) = night.as_object_mut() {
                    obj.insert(
                        "period".into(),
                        period_name(n.date, &window)
                            .map(|s| Value::String(s.to_string()))
                            .unwrap_or(Value::Null),
                    );
                }
                night
            })
            .collect();
        json!({
            "nights": nights_json,
            "thresholds": environment_context::night_thresholds(&environment_prefs),
        })
    };
    ctx.insert("environment".into(), environment_value);
    let env_dates: Vec<Date> = env_nights.iter().map(|n| n.date).collect();
    let mut extra = Map::new();
    extra.insert(
        "night_limit".into(),
        json!(environment_context::NIGHTS_LIMIT),
    );
    extra.insert(
        "night_window".into(),
        Value::String(environment_context::night_window_label(
            &env_nights,
            &environment_prefs,
        )),
    );
    let environment_cov = coverage(
        "environment",
        environment_enabled,
        &env_dates,
        &window,
        None,
        env_truncated,
        Some(extra),
    );
    coverage_insert(&mut ctx, "environment", environment_cov);

    // ── The join ─────────────────────────────────────────────────────────────
    if window.mode != REPORT_MODE_BRIEF {
        let mut by_date_workouts: HashMap<String, Vec<Value>> = HashMap::new();
        for workout in &sessions {
            if workout.get("in_period").and_then(Value::as_bool) == Some(true) {
                if let Some(date) = workout.get("date").and_then(Value::as_str) {
                    by_date_workouts
                        .entry(date.to_string())
                        .or_default()
                        .push(workout.clone());
                }
            }
        }
        let mut by_date_activities: HashMap<Date, Vec<GarminActivity>> = HashMap::new();
        for activity in &garmin_activities {
            if period_start <= activity.date && activity.date <= period_end {
                by_date_activities
                    .entry(activity.date)
                    .or_default()
                    .push(activity.clone());
            }
        }
        let owner_today = owner_today(conn).await?;
        let by_date_day: HashMap<Date, &DbRow> = day_rows
            .iter()
            .filter_map(|r| Some((r.date("date")?, r)))
            .collect();
        let by_date_garmin: HashMap<Date, &GarminDaily> =
            garmin_rows.iter().map(|r| (r.date, r)).collect();
        let by_date_weight: HashMap<Date, &vitals_weight::weight_service::WeightLog> =
            weights.iter().map(|w| (w.date, w)).collect();
        let period_measurement_rows = conn
            .query_all(
                "SELECT * FROM body_measurements WHERE date >= ? AND date <= ? ORDER BY date",
                params![period_start, period_end],
            )
            .await?;
        let by_date_measurement: HashMap<Date, DbRow> = period_measurement_rows
            .into_iter()
            .filter_map(|row| Some((row.date("date")?, row)))
            .collect();
        let mut by_date_meals: HashMap<Date, &Vec<nutrition_service::MealLog>> = HashMap::new();
        for (d, meals) in &all_meals_by_date {
            by_date_meals.insert(*d, meals);
        }
        let mut signals_by_date: HashMap<Date, Vec<&signals_service::Signal>> = HashMap::new();
        for s in &signals {
            signals_by_date.entry(s.date).or_default().push(s);
        }
        let mut skin_logs_by_date: HashMap<Date, Value> = HashMap::new();
        for row in &skin_logs {
            if let Some(d) = row
                .get("date")
                .and_then(Value::as_str)
                .and_then(|x| Date::strptime("%Y-%m-%d", x).ok())
            {
                skin_logs_by_date.insert(d, row.clone());
            }
        }
        let skin_obs_by_date = skin_obs_by_date_all;
        let mut glp1_injections_by_date: HashMap<Date, Vec<vitals_therapy::models::Injection>> =
            HashMap::new();
        for row in &glp1_injections {
            glp1_injections_by_date
                .entry(row.date)
                .or_default()
                .push(row.clone());
        }
        let mut glp1_effects_by_date: HashMap<Date, Vec<vitals_therapy::models::Glp1SideEffect>> =
            HashMap::new();
        for row in &glp1_effects {
            glp1_effects_by_date
                .entry(row.date)
                .or_default()
                .push(row.clone());
        }
        let mut hrt_doses_by_date: HashMap<Date, Vec<vitals_therapy::models::HrtDose>> =
            HashMap::new();
        for row in &hrt_all_doses {
            hrt_doses_by_date
                .entry(row.date)
                .or_default()
                .push(row.clone());
        }
        let mut hrt_effects_by_date: HashMap<Date, Vec<vitals_therapy::models::HrtSideEffect>> =
            HashMap::new();
        for row in &hrt_effects {
            hrt_effects_by_date
                .entry(row.date)
                .or_default()
                .push(row.clone());
        }

        let mut days_out: Vec<Value> = Vec::new();
        for i in 0..period_days {
            let d = period_start + i.days();
            let g_row = by_date_garmin.get(&d).copied();
            let meals: Vec<nutrition_service::MealLog> = by_date_meals
                .get(&d)
                .map(|list| (*list).clone())
                .unwrap_or_default();
            let day_row = by_date_day.get(&d).copied();
            let workouts = by_date_workouts
                .get(&d.strftime("%Y-%m-%d").to_string())
                .cloned()
                .unwrap_or_default();
            let activities = by_date_activities.get(&d).cloned().unwrap_or_default();
            let trained = !workouts.is_empty()
                || activities.iter().any(|a| {
                    a.activity_type
                        .as_deref()
                        .is_some_and(hevy_service::is_strength_activity_type)
                });
            let measurement = by_date_measurement.get(&d);
            let nutrition_day = nutrition_day_totals(&meals);
            let last_meal_time = meals
                .iter()
                .filter_map(|m| m.eaten_at)
                .max()
                .map(|t| format!("{:02}:{:02}", t.hour(), t.minute()));
            let mut day = Map::new();
            day.insert(
                "date".into(),
                Value::String(d.strftime("%Y-%m-%d").to_string()),
            );
            day.insert(
                "weekday".into(),
                Value::String(d.strftime("%a").to_string()),
            );
            day.insert(
                "weight_kg".into(),
                by_date_weight
                    .get(&d)
                    .map(|w| json!(w.weight_kg))
                    .unwrap_or(Value::Null),
            );
            for (key, _) in NUTRITION_FIELDS {
                day.insert(
                    (*key).to_string(),
                    nutrition_day.get(*key).cloned().unwrap_or(Value::Null),
                );
            }
            day.insert(
                "meal_count".into(),
                if meals.is_empty() {
                    Value::Null
                } else {
                    json!(meals.len())
                },
            );
            day.insert(
                "last_meal_time".into(),
                last_meal_time.map(Value::String).unwrap_or(Value::Null),
            );
            if let Some(last) = workouts.last() {
                day.insert(
                    "workout".into(),
                    json!({
                        "title": last.get("title").cloned().unwrap_or(Value::Null),
                        "volume_kg": last.get("volume_kg").cloned().unwrap_or(Value::Null),
                        "working_sets": last.get("working_sets").cloned().unwrap_or(Value::Null),
                        "duration_min": last.get("duration_min").cloned().unwrap_or(Value::Null),
                    }),
                );
            } else {
                day.insert("workout".into(), Value::Null);
            }
            if workouts.is_empty() {
                day.insert("hevy_workouts".into(), Value::Null);
            } else {
                let list: Vec<Value> = workouts
                    .iter()
                    .map(|row| {
                        json!({
                            "title": row.get("title").cloned().unwrap_or(Value::Null),
                            "program": row.get("program").cloned().unwrap_or(Value::Null),
                            "start_time": row.get("start_time").cloned().unwrap_or(Value::Null),
                            "volume_kg": row.get("volume_kg").cloned().unwrap_or(Value::Null),
                            "working_sets": row.get("working_sets").cloned().unwrap_or(Value::Null),
                            "duration_min": row.get("duration_min").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .collect();
                day.insert("hevy_workouts".into(), Value::Array(list));
            }
            if activities.is_empty() {
                day.insert("garmin_activities".into(), Value::Null);
            } else {
                day.insert(
                    "garmin_activities".into(),
                    Value::Array(
                        activities
                            .iter()
                            .map(|a| Value::Object(garmin_activity_row(a)))
                            .collect(),
                    ),
                );
            }
            if let Some(row) = day_row {
                let planned = as_object(Some(&row.opt_json("planned").unwrap_or(Value::Null)));
                let answers = as_object(Some(&row.opt_json("answers").unwrap_or(Value::Null)));
                let mut resolved = Map::new();
                // A day that is over is described by what happened: an answer, or
                // a recorded session. The template only said what was expected.
                for (k, v) in planned {
                    if d >= owner_today {
                        resolved.insert(k, v);
                    } else if k == "gym" && trained {
                        resolved.insert(k, Value::Bool(true));
                    }
                }
                for (k, v) in answers {
                    resolved.insert(k, v);
                }
                day.insert("day".into(), Value::Object(resolved));
            } else {
                day.insert("day".into(), Value::Null);
            }
            if let Some(list) = signals_by_date.get(&d) {
                let labels: Vec<Value> = list
                    .iter()
                    .map(|s| {
                        let key = signals_service::normalize_key(&s.key);
                        let label = match s.at_time {
                            Some(t) => format!("{key}@{:02}:{:02}", t.hour(), t.minute()),
                            None => key,
                        };
                        Value::String(label)
                    })
                    .collect();
                day.insert("signals".into(), Value::Array(labels));
            } else {
                day.insert("signals".into(), Value::Null);
            }
            day.insert(
                "body_measurement".into(),
                measurement
                    .map(|m| {
                        json!({
                            "neck_cm": m.opt_float("neck_cm"),
                            "waist_cm": m.opt_float("waist_cm"),
                            "hips_cm": m.opt_float("hips_cm"),
                            "body_fat_pct": m.opt_float("body_fat_pct"),
                            "lbm_kg": m.opt_float("lbm_kg"),
                        })
                    })
                    .unwrap_or(Value::Null),
            );
            day.insert(
                "glp1_injections".into(),
                match glp1_injections_by_date.get(&d) {
                    Some(list) if !list.is_empty() => Value::Array(
                        list.iter()
                            .map(|r| json!({"drug": r.drug, "dose_mg": r.dose_mg, "site": r.site}))
                            .collect(),
                    ),
                    _ => Value::Null,
                },
            );
            day.insert(
                "glp1_side_effects".into(),
                match glp1_effects_by_date.get(&d) {
                    Some(list) if !list.is_empty() => Value::Array(
                        list.iter()
                            .map(|r| json!({"type": r.effect_type, "severity": r.severity}))
                            .collect(),
                    ),
                    _ => Value::Null,
                },
            );
            day.insert(
                "hrt_doses".into(),
                match hrt_doses_by_date.get(&d) {
                    Some(list) if !list.is_empty() => Value::Array(
                        list.iter()
                            .map(|r| json!({"compound_key": r.compound_key, "dose": r.dose, "unit": r.unit}))
                            .collect(),
                    ),
                    _ => Value::Null,
                },
            );
            day.insert(
                "hrt_side_effects".into(),
                match hrt_effects_by_date.get(&d) {
                    Some(list) if !list.is_empty() => Value::Array(
                        list.iter()
                            .map(|r| json!({"type": r.effect_type, "severity": r.severity}))
                            .collect(),
                    ),
                    _ => Value::Null,
                },
            );
            day.insert(
                "skincare".into(),
                match skin_logs_by_date.get(&d) {
                    Some(log) => log.get("applied").cloned().unwrap_or(Value::Null),
                    None => Value::Null,
                },
            );
            day.insert(
                "skin_observations".into(),
                match skin_obs_by_date.get(&d) {
                    Some(list) if !list.is_empty() => Value::Array(list.clone()),
                    _ => Value::Null,
                },
            );
            if let Some(g_row) = g_row {
                let garmin_day = garmin_daily_row(g_row);
                for (key, value) in garmin_day {
                    if key == "date" || key == "source" || value.is_null() {
                        continue;
                    }
                    day.insert(key, value);
                }
            }
            let cleaned: Map<String, Value> =
                day.into_iter().filter(|(_, v)| !v.is_null()).collect();
            days_out.push(Value::Object(cleaned));
        }
        ctx.insert("days".into(), Value::Array(days_out));
    }

    let training_source_stats = |start: Date, end: Date| -> Value {
        let start_iso = start.strftime("%Y-%m-%d").to_string();
        let end_iso = end.strftime("%Y-%m-%d").to_string();
        let period_activities: Vec<&GarminActivity> = garmin_activities
            .iter()
            .filter(|a| start <= a.date && a.date <= end)
            .collect();
        let period_hevy: Vec<&Value> = sessions
            .iter()
            .filter(|row| {
                let d = row.get("date").and_then(Value::as_str).unwrap_or("");
                start_iso.as_str() <= d && d <= end_iso.as_str()
            })
            .collect();
        let garmin_duration = round1(
            period_activities
                .iter()
                .map(|a| a.duration_seconds.unwrap_or(0) as f64)
                .sum::<f64>()
                / 60.0,
        );
        let garmin_distance = round2(
            period_activities
                .iter()
                .map(|a| a.distance_m.unwrap_or(0.0))
                .sum::<f64>()
                / 1000.0,
        );
        let hevy_duration: f64 = period_hevy
            .iter()
            .map(|r| r.get("duration_min").and_then(value_as_f64).unwrap_or(0.0))
            .sum();
        let hevy_volume = mean_opt(
            period_hevy
                .iter()
                .filter_map(|r| r.get("volume_kg").and_then(value_as_f64)),
        );
        let volume_samples = period_hevy
            .iter()
            .filter(|r| r.get("volume_kg").map(|v| !v.is_null()).unwrap_or(false))
            .count();
        json!({
            "garmin": {
                "activities": period_activities.len(),
                "duration_min": if garmin_duration == 0.0 { Value::Null } else { json!(garmin_duration) },
                "distance_km": if garmin_distance == 0.0 { Value::Null } else { json!(garmin_distance) },
            },
            "hevy": {
                "sessions": period_hevy.len(),
                "duration_min": if hevy_duration == 0.0 { Value::Null } else { json!(hevy_duration) },
                "volume_per_session_kg": hevy_volume,
                "volume_samples": volume_samples,
            }
        })
    };
    ctx.insert(
        "training".into(),
        json!({
            "deduplication": "Garmin activities and Hevy sessions are source-separated; do not sum them as unique workouts without matching timestamps/types.",
            "current": training_source_stats(period_start, period_end),
            "previous": training_source_stats(prev_start, prev_end),
        }),
    );

    if window.mode != REPORT_MODE_BRIEF {
        let current = window_stats(
            period_start,
            period_end,
            &garmin_rows,
            &weights,
            &all_meals,
            &sessions,
            &garmin_activities,
        );
        let previous = window_stats(
            prev_start,
            prev_end,
            &garmin_rows,
            &weights,
            &all_meals,
            &sessions,
            &garmin_activities,
        );
        ctx.insert(
            "period_stats".into(),
            json!({"current": current, "previous": previous}),
        );
    }

    Ok(Value::Object(ctx))
}

/// A medical record's text field, cut to [`_MEDICAL_TEXT_CHARS`].
fn clip_text(text: Option<&str>) -> Option<String> {
    let text = text?;
    match text.char_indices().nth(_MEDICAL_TEXT_CHARS) {
        Some((cut, _)) => Some(format!("{}…", text[..cut].trim_end())),
        None => Some(text.to_string()),
    }
}

fn coverage_insert(ctx: &mut Map<String, Value>, key: &str, coverage_value: Value) {
    if let Some(Value::Object(cov)) = ctx.get_mut("coverage") {
        cov.insert(key.to_string(), coverage_value);
    }
}

fn body_scan_metric_value(m: &vitals_weight::body_scan_service::BodyScanMetric) -> Value {
    json!({
        "metric_key": m.metric_key,
        "label": m.label,
        "value": m.value,
        "unit": m.unit,
        "segment": m.segment,
        "ref_low": m.ref_low,
        "ref_high": m.ref_high,
        "category": m.category,
    })
}

// ── Window statistics ────────────────────────────────────────────────────────

pub fn window_stats(
    start: Date,
    end: Date,
    garmin_rows: &[GarminDaily],
    weights: &[vitals_weight::weight_service::WeightLog],
    meals: &[nutrition_service::MealLog],
    sessions: &[Value],
    garmin_activities: &[GarminActivity],
) -> Value {
    let g: Vec<&GarminDaily> = garmin_rows
        .iter()
        .filter(|r| start <= r.date && r.date <= end)
        .collect();
    let w: Vec<&vitals_weight::weight_service::WeightLog> = weights
        .iter()
        .filter(|x| start <= x.date && x.date <= end)
        .collect();
    let m: Vec<&nutrition_service::MealLog> = meals
        .iter()
        .filter(|x| start <= x.date && x.date <= end)
        .collect();
    let s_iso = start.strftime("%Y-%m-%d").to_string();
    let e_iso = end.strftime("%Y-%m-%d").to_string();
    let s: Vec<&Value> = sessions
        .iter()
        .filter(|row| {
            let d = row.get("date").and_then(Value::as_str).unwrap_or("");
            s_iso.as_str() <= d && d <= e_iso.as_str()
        })
        .collect();
    let a: Vec<&GarminActivity> = garmin_activities
        .iter()
        .filter(|x| start <= x.date && x.date <= end)
        .collect();

    let mut meals_by_date_map: BTreeMap<Date, Vec<&nutrition_service::MealLog>> = BTreeMap::new();
    for meal in &m {
        meals_by_date_map.entry(meal.date).or_default().push(meal);
    }
    let meals_by_date: Vec<(Date, Vec<&nutrition_service::MealLog>)> =
        meals_by_date_map.into_iter().collect();
    let nutrition_days: Vec<Map<String, Value>> = meals_by_date
        .iter()
        .map(|(_, day_meals)| {
            let mut out = Map::new();
            for (key, attr) in NUTRITION_FIELDS {
                let values: Vec<f64> = day_meals
                    .iter()
                    .filter_map(|meal| match *attr {
                        "calories" => meal.calories,
                        "protein_g" => meal.protein_g,
                        "fat_g" => meal.fat_g,
                        "carbs_g" => meal.carbs_g,
                        _ => None,
                    })
                    .collect();
                if values.is_empty() {
                    out.insert((*key).to_string(), Value::Null);
                } else {
                    out.insert((*key).to_string(), json!(round1(values.iter().sum())));
                }
            }
            out
        })
        .collect();
    let logged_days = nutrition_days.len();
    let days = i64::from((end - start).get_days()) + 1;

    let garmin_maps: Vec<Map<String, Value>> = g.iter().map(|r| garmin_fields_map(r)).collect();
    let mut garmin_means = Map::new();
    let mut sample_counts = Map::new();
    for (key, attr, scale) in GARMIN_NUMERIC_STATS {
        let values: Vec<f64> = garmin_maps
            .iter()
            .filter_map(|m| m.get(*attr).and_then(value_as_f64).map(|v| v * scale))
            .collect();
        let count = garmin_maps
            .iter()
            .filter(|m| m.get(*attr).map(|v| !v.is_null()).unwrap_or(false))
            .count();
        garmin_means.insert(
            (*key).to_string(),
            mean_opt(values).map(|v| json!(v)).unwrap_or(Value::Null),
        );
        sample_counts.insert((*key).to_string(), json!(count));
    }
    let count_opt = |key: &str| -> usize {
        nutrition_days
            .iter()
            .filter(|d| d.get(key).map(|v| !v.is_null()).unwrap_or(false))
            .count()
    };
    sample_counts.insert("weight_kg".into(), json!(w.len()));
    sample_counts.insert(
        "volume_per_session_kg".into(),
        json!(s
            .iter()
            .filter(|row| row.get("volume_kg").map(|v| !v.is_null()).unwrap_or(false))
            .count()),
    );
    sample_counts.insert("calories_per_day".into(), json!(count_opt("calories")));
    sample_counts.insert("protein_per_day_g".into(), json!(count_opt("protein_g")));
    sample_counts.insert("fat_per_day_g".into(), json!(count_opt("fat_g")));
    sample_counts.insert("carbs_per_day_g".into(), json!(count_opt("carbs_g")));
    sample_counts.insert(
        "garmin_activity_duration_min".into(),
        json!(a.iter().filter(|x| x.duration_seconds.is_some()).count()),
    );
    sample_counts.insert(
        "garmin_activity_distance_km".into(),
        json!(a.iter().filter(|x| x.distance_m.is_some()).count()),
    );
    sample_counts.insert(
        "garmin_aerobic_effect".into(),
        json!(a
            .iter()
            .filter(|x| x.training_effect_aerobic.is_some())
            .count()),
    );
    sample_counts.insert(
        "garmin_anaerobic_effect".into(),
        json!(a
            .iter()
            .filter(|x| x.training_effect_anaerobic.is_some())
            .count()),
    );

    let latest_training_status = g
        .iter()
        .rev()
        .find_map(|row| row.training_status.clone().filter(|s| !s.is_empty()));
    let latest_hrv_status = g
        .iter()
        .rev()
        .find_map(|row| row.hrv_status.clone().filter(|s| !s.is_empty()));

    let garmin_stat_cols: Vec<&str> = GARMIN_NUMERIC_STATS.iter().map(|(_, a, _)| *a).collect();
    let garmin_days = garmin_maps
        .iter()
        .filter(|m| {
            garmin_stat_cols
                .iter()
                .any(|c| m.get(*c).map(|v| !v.is_null()).unwrap_or(false))
        })
        .count();

    let garmin_duration = round1(
        a.iter()
            .map(|x| x.duration_seconds.unwrap_or(0) as f64)
            .sum::<f64>()
            / 60.0,
    );
    let garmin_distance =
        round2(a.iter().map(|x| x.distance_m.unwrap_or(0.0)).sum::<f64>() / 1000.0);
    let training_volume: f64 = s
        .iter()
        .map(|row| row.get("volume_kg").and_then(value_as_f64).unwrap_or(0.0))
        .sum();
    let calories_per_day = mean_opt(
        nutrition_days
            .iter()
            .filter_map(|d| d.get("calories").and_then(value_as_f64)),
    );
    let protein_per_day = mean_opt(
        nutrition_days
            .iter()
            .filter_map(|d| d.get("protein_g").and_then(value_as_f64)),
    );
    let fat_per_day = mean_opt(
        nutrition_days
            .iter()
            .filter_map(|d| d.get("fat_g").and_then(value_as_f64)),
    );
    let carbs_per_day = mean_opt(
        nutrition_days
            .iter()
            .filter_map(|d| d.get("carbs_g").and_then(value_as_f64)),
    );
    let filtered_counts: Map<String, Value> = sample_counts
        .into_iter()
        .filter(|(_, v)| v.as_i64().unwrap_or(0) > 0)
        .collect();

    let mut out = Map::new();
    out.insert("start".into(), Value::String(s_iso));
    out.insert("end".into(), Value::String(e_iso));
    out.insert("days".into(), json!(days));
    for (k, v) in garmin_means {
        out.insert(k, v);
    }
    out.insert(
        "training_status_latest".into(),
        latest_training_status
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    out.insert(
        "hrv_status_latest".into(),
        latest_hrv_status.map(Value::String).unwrap_or(Value::Null),
    );
    out.insert("garmin_days".into(), json!(garmin_days));
    out.insert(
        "weight_kg".into(),
        mean_opt(w.iter().map(|x| x.weight_kg))
            .map(|v| json!(v))
            .unwrap_or(Value::Null),
    );
    out.insert("workouts".into(), json!(s.len()));
    out.insert("garmin_activities".into(), json!(a.len()));
    out.insert(
        "garmin_activity_duration_min".into(),
        if garmin_duration == 0.0 {
            Value::Null
        } else {
            json!(garmin_duration)
        },
    );
    out.insert(
        "garmin_activity_distance_km".into(),
        if garmin_distance == 0.0 {
            Value::Null
        } else {
            json!(garmin_distance)
        },
    );
    out.insert(
        "garmin_aerobic_effect".into(),
        mean_opt(a.iter().filter_map(|x| x.training_effect_aerobic))
            .map(|v| json!(v))
            .unwrap_or(Value::Null),
    );
    out.insert(
        "garmin_anaerobic_effect".into(),
        mean_opt(a.iter().filter_map(|x| x.training_effect_anaerobic))
            .map(|v| json!(v))
            .unwrap_or(Value::Null),
    );
    out.insert(
        "volume_per_session_kg".into(),
        mean_opt(
            s.iter()
                .filter_map(|row| row.get("volume_kg").and_then(value_as_f64)),
        )
        .map(|v| json!(v))
        .unwrap_or(Value::Null),
    );
    out.insert(
        "training_volume_kg".into(),
        if training_volume == 0.0 {
            Value::Null
        } else {
            json!(training_volume)
        },
    );
    out.insert(
        "calories_per_day".into(),
        calories_per_day.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    out.insert(
        "protein_per_day_g".into(),
        protein_per_day.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    out.insert(
        "fat_per_day_g".into(),
        fat_per_day.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    out.insert(
        "carbs_per_day_g".into(),
        carbs_per_day.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    out.insert("nutrition_days_logged".into(), json!(logged_days));
    out.insert("sample_counts".into(), Value::Object(filtered_counts));
    Value::Object(out)
}

/// One signal as the model sees it.
pub fn signal_row(signal: &signals_service::Signal) -> Value {
    let normalized = signals_service::normalize_key(&signal.key);
    let stored_key = if normalized != signal.key {
        Value::String(signal.key.clone())
    } else {
        Value::Null
    };
    json!({
        "date": signal.date.strftime("%Y-%m-%d").to_string(),
        "kind": signal.kind,
        "key": normalized,
        "stored_key": stored_key,
        "value_num": signal.value_num,
        "unit": signal.unit,
        "at_time": signal.at_time.map(|t| format!("{:02}:{:02}", t.hour(), t.minute())),
        "note": signal.note,
    })
}

pub fn build_prompt(context: &Value, lang: &str) -> String {
    let (prefix, suffix) = if lang == "en" {
        (
            "Structured data snapshot for the period (JSON):\n\n",
            "\n\nWrite an analytical digest based on this data.",
        )
    } else {
        (
            "Структурный срез данных за период (JSON):\n\n",
            "\n\nНапиши аналитический разбор по этим данным.",
        )
    };
    let json_text = serde_json::to_string(context).unwrap_or_else(|_| "{}".to_string());
    format!("{prefix}{json_text}{suffix}")
}

/// Stored narrative row (`weekly_digests`).
#[derive(Debug, Clone, PartialEq)]
pub struct WeeklyDigest {
    pub id: i64,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub kind: String,
    pub content: String,
    pub context_json: Option<Value>,
    pub model: Option<String>,
    pub created_at: Option<DateTime>,
}

impl WeeklyDigest {
    pub fn from_row(row: &DbRow) -> CoreResult<Self> {
        Ok(Self {
            id: row
                .int("id")
                .ok_or_else(|| CoreError::Db("weekly_digest row missing id".to_string()))?,
            date: row
                .date("date")
                .ok_or_else(|| CoreError::Db("weekly_digest row missing date".to_string()))?,
            domain: row
                .str("domain")
                .unwrap_or_else(|| DIGEST_DOMAIN.to_string()),
            source: row
                .str("source")
                .unwrap_or_else(|| Source::Manual.as_str().to_string()),
            kind: row.str("kind").unwrap_or_else(|| "weekly".to_string()),
            content: row.str("content").unwrap_or_default(),
            context_json: row.opt_json("context_json"),
            model: row.opt_str("model"),
            created_at: row.opt_datetime("created_at"),
        })
    }
}

pub async fn insert_weekly_digest(
    conn: &mut Conn,
    date: Date,
    source: &str,
    kind: &str,
    content: &str,
    context_json: Option<&Value>,
    model: Option<&str>,
) -> CoreResult<WeeklyDigest> {
    let now = db_now();
    let id = conn
        .insert(
            "INSERT INTO weekly_digests \
             (kind, content, context_json, model, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::from(kind),
                SqlVal::from(content),
                SqlVal::json_opt(context_json.cloned()),
                SqlVal::text_opt(model.map(str::to_string)),
                SqlVal::Date(date),
                SqlVal::from(DIGEST_DOMAIN),
                SqlVal::from(source),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;
    let row = conn
        .query_one("SELECT * FROM weekly_digests WHERE id = ?", params![id])
        .await?
        .ok_or_else(|| CoreError::Internal("inserted weekly digest not found".to_string()))?;
    WeeklyDigest::from_row(&row)
}

fn assistant_text(content: &str) -> String {
    content.trim().to_string()
}

pub async fn generate_digest(
    conn: &mut Conn,
    llm: &dyn Llm,
    on_date: Option<Date>,
    period_days: i64,
    source: &str,
) -> CoreResult<WeeklyDigest> {
    let lang = i18n::current_lang();
    let context = assemble_context(
        conn,
        on_date,
        period_days,
        REPORT_MODE_CLOSED,
        None,
        MAX_PERIOD_DAYS,
    )
    .await?;
    let prompt = build_prompt(&context, &lang);
    let system = if lang == "en" {
        DIGEST_SYSTEM_EN
    } else {
        DIGEST_SYSTEM
    };
    let options = CompleteOptions::new()
        .system(system)
        .max_tokens(_DIGEST_MAX_TOKENS);
    // Only a blank answer gets a second try. An error may already have been
    // billed, so repeating it could charge twice for one digest.
    let mut content = String::new();
    for _ in 0..2 {
        content = llm
            .complete_text(&prompt, options.clone())
            .await
            .map_err(|e| CoreError::Internal(e.to_string()))?;
        if !content.trim().is_empty() {
            break;
        }
    }
    if content.trim().is_empty() {
        return Err(CoreError::Internal(
            "LLM returned an empty digest narrative twice in a row".to_string(),
        ));
    }
    let model = llm.digest_model();
    insert_weekly_digest(
        conn,
        on_date.unwrap_or_else(today_local),
        source,
        "weekly",
        &assistant_text(&content),
        Some(&context),
        model.as_deref(),
    )
    .await
}

pub async fn latest_digest(conn: &mut Conn, kind: &str) -> CoreResult<Option<WeeklyDigest>> {
    let row = conn
        .query_one(
            "SELECT * FROM weekly_digests WHERE kind = ? ORDER BY date DESC, id DESC LIMIT 1",
            params![kind],
        )
        .await?;
    row.as_ref().map(WeeklyDigest::from_row).transpose()
}

pub async fn list_digests(
    conn: &mut Conn,
    limit: i64,
    kind: &str,
) -> CoreResult<Vec<WeeklyDigest>> {
    let rows = conn
        .query_all(
            "SELECT * FROM weekly_digests WHERE kind = ? ORDER BY date DESC, id DESC LIMIT ?",
            params![kind, limit],
        )
        .await?;
    rows.iter().map(WeeklyDigest::from_row).collect()
}

pub async fn digest_job(db: &Db, redis: Option<&vitals_runtime::RedisHandle>) -> CoreResult<()> {
    let cfg = load_config();
    if cfg.openrouter_api_key.is_empty() {
        return Ok(());
    }
    let mut conn = db.acquire().await?;
    let prefs = vitals_settings::prefs::get_prefs(&mut conn).await?;
    if !prefs
        .get("weekly_digest_enabled")
        .map(truthy)
        .unwrap_or(false)
    {
        tracing::info!("weekly digest job skipped: weekly_digest_enabled is false");
        return Ok(());
    }
    let _lang = vitals_settings::language_service::get_language(&mut conn, redis).await;
    let llm = LlmClient::from_config(&cfg);
    generate_digest(&mut conn, &llm, None, 7, Source::Scheduler.as_str()).await?;
    conn.commit().await?;
    Ok(())
}
