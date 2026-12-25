//! MCP tool handlers for `activity` (Garmin metrics, Hevy workouts, sync).

use jiff::civil::{Date, DateTime};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_core::db::{DbRowHelpers, SqlVal};
use vitals_core::errors::CoreError;
use vitals_core::timeutils::today_local;
use vitals_fitness::hevy_service::{self, HevyWorkout};
use vitals_garmin::garmin_service::{self, GarminApi};
use vitals_garmin::models::{GarminActivity, GarminDaily, GarminIntraday};
use vitals_integrations::{GarminClient, HevyClient};
use vitals_runtime::AppState;

use super::common::{
    choice_error, ensure_module_enabled, iso_naive_dt, opt_bool, opt_i64, parse_date, parse_limit,
    MAX_LIST_LIMIT,
};
use super::{core_error_outcome, ToolOutcome};

/// Must hold at least one full day: about 1,500 day samples and 2,000 night
/// samples. The `get_garmin_metrics` description states the same number.
const INTRADAY_POINT_CAP: usize = 5000;
const SYNC_DAILY_LIMIT: i64 = 3;

pub async fn dispatch(name: &str, args: &Value, state: &Arc<AppState>) -> Option<ToolOutcome> {
    let result = match name {
        "get_garmin_metrics" => handle_get_garmin_metrics(args, state).await,
        "get_hevy_workouts" => handle_get_hevy_workouts(args, state).await,
        "sync_data" => handle_sync_data(args, state).await,
        _ => return None,
    };
    Some(match result {
        Ok(v) => ToolOutcome::Value(v),
        Err(outcome) => outcome,
    })
}

// ── Row serialization ───────────────────────────────────────────────────────

fn insert_opt_i64(m: &mut Map<String, Value>, key: &str, v: Option<i64>) {
    if let Some(v) = v {
        m.insert(key.to_string(), json!(v));
    }
}

fn insert_opt_f64(m: &mut Map<String, Value>, key: &str, v: Option<f64>) {
    if let Some(v) = v {
        m.insert(key.to_string(), json!(v));
    }
}

fn insert_opt_str(m: &mut Map<String, Value>, key: &str, v: Option<String>) {
    if let Some(v) = v {
        m.insert(key.to_string(), Value::String(v));
    }
}

fn insert_opt_dt(m: &mut Map<String, Value>, key: &str, v: Option<DateTime>) {
    if let Some(dt) = v {
        m.insert(
            key.to_string(),
            Value::String(vitals_core::timeutils::format_iso_dt(dt, false, true)),
        );
    }
}

fn insert_opt_json(m: &mut Map<String, Value>, key: &str, v: Option<Value>) {
    if let Some(v) = v {
        if !v.is_null() {
            m.insert(key.to_string(), v);
        }
    }
}

fn daily_row(d: &GarminDaily) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("id".to_string(), json!(d.id));
    insert_opt_i64(&mut m, "sleep_seconds", d.sleep_seconds);
    insert_opt_i64(&mut m, "sleep_score", d.sleep_score);
    insert_opt_i64(&mut m, "deep_sleep_seconds", d.deep_sleep_seconds);
    insert_opt_i64(&mut m, "light_sleep_seconds", d.light_sleep_seconds);
    insert_opt_i64(&mut m, "rem_sleep_seconds", d.rem_sleep_seconds);
    insert_opt_i64(&mut m, "awake_seconds", d.awake_seconds);
    insert_opt_dt(&mut m, "sleep_start", d.sleep_start);
    insert_opt_dt(&mut m, "sleep_end", d.sleep_end);
    insert_opt_i64(&mut m, "awake_count", d.awake_count);
    insert_opt_i64(&mut m, "restless_moments", d.restless_moments);
    insert_opt_i64(&mut m, "avg_sleep_stress", d.avg_sleep_stress);
    insert_opt_i64(&mut m, "avg_sleep_hr", d.avg_sleep_hr);
    insert_opt_i64(&mut m, "spo2_lowest", d.spo2_lowest);
    insert_opt_f64(&mut m, "respiration_lowest", d.respiration_lowest);
    insert_opt_f64(&mut m, "respiration_highest", d.respiration_highest);
    insert_opt_i64(&mut m, "body_battery_change", d.body_battery_change);
    insert_opt_str(
        &mut m,
        "breathing_disruption",
        d.breathing_disruption.clone(),
    );
    insert_opt_i64(&mut m, "sleep_need_actual", d.sleep_need_actual);
    insert_opt_json(&mut m, "sleep_stages", d.sleep_stages.clone());
    insert_opt_json(&mut m, "breathing_events", d.breathing_events.clone());
    insert_opt_i64(&mut m, "resting_hr", d.resting_hr);
    insert_opt_i64(&mut m, "avg_hr", d.avg_hr);
    insert_opt_i64(&mut m, "max_hr", d.max_hr);
    insert_opt_i64(&mut m, "min_hr", d.min_hr);
    insert_opt_f64(&mut m, "hrv_avg", d.hrv_avg);
    insert_opt_str(&mut m, "hrv_status", d.hrv_status.clone());
    insert_opt_f64(&mut m, "avg_respiration", d.avg_respiration);
    insert_opt_f64(&mut m, "spo2_avg", d.spo2_avg);
    insert_opt_i64(&mut m, "avg_stress", d.avg_stress);
    insert_opt_i64(&mut m, "max_stress", d.max_stress);
    insert_opt_i64(&mut m, "body_battery_high", d.body_battery_high);
    insert_opt_i64(&mut m, "body_battery_low", d.body_battery_low);
    insert_opt_i64(&mut m, "steps", d.steps);
    insert_opt_i64(&mut m, "floors_climbed", d.floors_climbed);
    insert_opt_i64(&mut m, "active_calories", d.active_calories);
    insert_opt_i64(&mut m, "bmr_calories", d.bmr_calories);
    insert_opt_i64(&mut m, "total_calories", d.total_calories);
    insert_opt_i64(
        &mut m,
        "intensity_minutes_moderate",
        d.intensity_minutes_moderate,
    );
    insert_opt_i64(
        &mut m,
        "intensity_minutes_vigorous",
        d.intensity_minutes_vigorous,
    );
    insert_opt_i64(&mut m, "training_readiness", d.training_readiness);
    insert_opt_f64(&mut m, "vo2max", d.vo2max);
    insert_opt_str(&mut m, "training_status", d.training_status.clone());
    insert_opt_f64(&mut m, "acute_load", d.acute_load);
    insert_opt_f64(&mut m, "load_ratio", d.load_ratio);
    m.insert(
        "date".to_string(),
        Value::String(d.date.strftime("%Y-%m-%d").to_string()),
    );
    m.insert("source".to_string(), Value::String(d.source.clone()));
    m
}

fn transform_hr_zones(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|z| match z {
                    Value::Object(mut map) => {
                        if let Some(Value::Number(n)) = map.get("secs").cloned() {
                            if n.is_i64() || n.is_u64() {
                                // Python round(int, 1) returns an int unchanged.
                            } else if let Some(f) = n.as_f64() {
                                map.insert(
                                    "secs".to_string(),
                                    json!(garmin_service::round_dec(f, 1)),
                                );
                            }
                        }
                        if map.get("low_hr").map(Value::is_null).unwrap_or(false) {
                            map.remove("low_hr");
                        }
                        Value::Object(map)
                    }
                    other => other,
                })
                .collect(),
        ),
        other => other,
    }
}

fn activity_row(a: &GarminActivity) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("id".to_string(), json!(a.id));
    m.insert(
        "external_id".to_string(),
        Value::String(a.external_id.clone()),
    );
    insert_opt_str(&mut m, "activity_type", a.activity_type.clone());
    insert_opt_str(&mut m, "name", a.name.clone());
    insert_opt_dt(&mut m, "start_time", a.start_time);
    insert_opt_i64(&mut m, "duration_seconds", a.duration_seconds);
    insert_opt_f64(&mut m, "distance_m", a.distance_m);
    insert_opt_i64(&mut m, "calories", a.calories);
    insert_opt_i64(&mut m, "avg_hr", a.avg_hr);
    insert_opt_i64(&mut m, "max_hr", a.max_hr);
    insert_opt_f64(&mut m, "elevation_gain_m", a.elevation_gain_m);
    insert_opt_i64(&mut m, "avg_power", a.avg_power);
    insert_opt_f64(
        &mut m,
        "training_effect_aerobic",
        a.training_effect_aerobic
            .map(|v| garmin_service::round_dec(v, 1)),
    );
    insert_opt_f64(
        &mut m,
        "training_effect_anaerobic",
        a.training_effect_anaerobic
            .map(|v| garmin_service::round_dec(v, 1)),
    );
    insert_opt_json(
        &mut m,
        "hr_zone_seconds",
        a.hr_zone_seconds.clone().map(transform_hr_zones),
    );
    insert_opt_json(&mut m, "splits", a.splits.clone());
    m.insert(
        "date".to_string(),
        Value::String(a.date.strftime("%Y-%m-%d").to_string()),
    );
    m.insert("source".to_string(), Value::String(a.source.clone()));
    m
}

fn hevy_workout_value(w: &HevyWorkout) -> Value {
    let mut m = Map::new();
    m.insert(
        "external_id".to_string(),
        Value::String(w.external_id.clone()),
    );
    insert_opt_str(&mut m, "title", w.title.clone());
    insert_opt_str(&mut m, "description", w.description.clone());
    insert_opt_dt(&mut m, "start_time", w.start_time);
    insert_opt_dt(&mut m, "end_time", w.end_time);
    insert_opt_i64(&mut m, "duration_seconds", w.duration_seconds);
    insert_opt_dt(&mut m, "hevy_updated_at", w.hevy_updated_at);
    insert_opt_str(&mut m, "program", w.program.clone());
    m.insert(
        "date".to_string(),
        Value::String(w.date.strftime("%Y-%m-%d").to_string()),
    );
    m.insert("source".to_string(), Value::String(w.source.clone()));

    let exercises: Vec<Value> = w
        .exercises
        .iter()
        .map(|e| {
            let mut em = Map::new();
            em.insert("exercise_index".to_string(), json!(e.exercise_index));
            em.insert("title".to_string(), Value::String(e.title.clone()));
            insert_opt_str(
                &mut em,
                "exercise_template_id",
                e.exercise_template_id.clone(),
            );
            insert_opt_str(&mut em, "notes", e.notes.clone());
            insert_opt_i64(&mut em, "superset_id", e.superset_id);
            let sets: Vec<Value> = e
                .sets
                .iter()
                .map(|s| {
                    let mut sm = Map::new();
                    sm.insert("set_index".to_string(), json!(s.set_index));
                    sm.insert("set_type".to_string(), Value::String(s.set_type.clone()));
                    insert_opt_f64(&mut sm, "weight_kg", s.weight_kg);
                    insert_opt_i64(&mut sm, "reps", s.reps);
                    insert_opt_f64(&mut sm, "rpe", s.rpe);
                    insert_opt_f64(&mut sm, "distance_m", s.distance_m);
                    insert_opt_i64(&mut sm, "duration_seconds", s.duration_seconds);
                    Value::Object(sm)
                })
                .collect();
            em.insert("sets".to_string(), Value::Array(sets));
            Value::Object(em)
        })
        .collect();
    m.insert("exercises".to_string(), Value::Array(exercises));
    Value::Object(m)
}

// ── get_garmin_metrics ──────────────────────────────────────────────────────

fn date_bind(sql: &mut String, binds: &mut Vec<SqlVal>, col: &str, op: &str, d: Date) {
    sql.push_str(&format!(" AND {col} {op} ?"));
    binds.push(SqlVal::Date(d));
}

fn fold_sleep_detail(row: &mut Map<String, Value>, sleep_detail: bool) {
    for name in ["sleep_stages", "breathing_events"] {
        if sleep_detail {
            if row.get(name).map(|v| !v.is_null()).unwrap_or(false) {
                let count = match row.get(name) {
                    Some(Value::Array(a)) => a.len() as i64,
                    _ => 0,
                };
                row.insert(format!("{name}_count"), json!(count));
            }
        } else if let Some(value) = row.remove(name) {
            let count = match value {
                Value::Array(a) => a.len() as i64,
                _ => 0,
            };
            row.insert(format!("{name}_count"), json!(count));
        }
    }
}

async fn handle_get_garmin_metrics(
    args: &Value,
    state: &Arc<AppState>,
) -> Result<Value, ToolOutcome> {
    let start = parse_date(args.get("start_date"), None, "start_date")?;
    let end = parse_date(args.get("end_date"), None, "end_date")?;
    let limit = parse_limit(args.get("limit"), 100, MAX_LIST_LIMIT)?;
    let intraday = opt_bool(args, "intraday")?.unwrap_or(false);
    let sleep_detail = opt_bool(args, "sleep_detail")?.unwrap_or(false);

    let mut conn = state.db.acquire().await.map_err(core_error_outcome)?;

    let mut d_sql = "SELECT * FROM garmin_daily WHERE 1 = 1".to_string();
    let mut d_binds: Vec<SqlVal> = Vec::new();
    if let Some(s) = start {
        date_bind(&mut d_sql, &mut d_binds, "date", ">=", s);
    }
    if let Some(e) = end {
        date_bind(&mut d_sql, &mut d_binds, "date", "<=", e);
    }
    d_sql.push_str(" ORDER BY date DESC LIMIT ?");
    d_binds.push(SqlVal::Int(limit));
    let daily_rows_raw = conn
        .query_all(&d_sql, d_binds)
        .await
        .map_err(core_error_outcome)?;
    let today_iso = today_local().strftime("%Y-%m-%d").to_string();
    let mut daily_rows: Vec<Value> = Vec::with_capacity(daily_rows_raw.len());
    for row in &daily_rows_raw {
        let d = GarminDaily::from_row(row).map_err(core_error_outcome)?;
        let mut m = daily_row(&d);
        fold_sleep_detail(&mut m, sleep_detail);
        let is_partial = m.get("date").and_then(Value::as_str) == Some(today_iso.as_str());
        m.insert("is_partial_day".to_string(), Value::Bool(is_partial));
        if let Some(v) = m.remove("sleep_need_actual") {
            m.insert("sleep_need_minutes".to_string(), v);
        }
        daily_rows.push(Value::Object(m));
    }

    let mut a_sql = "SELECT * FROM garmin_activities WHERE 1 = 1".to_string();
    let mut a_binds: Vec<SqlVal> = Vec::new();
    if let Some(s) = start {
        date_bind(&mut a_sql, &mut a_binds, "date", ">=", s);
    }
    if let Some(e) = end {
        date_bind(&mut a_sql, &mut a_binds, "date", "<=", e);
    }
    a_sql.push_str(" ORDER BY date DESC, start_time DESC LIMIT ?");
    a_binds.push(SqlVal::Int(limit));
    let activity_rows_raw = conn
        .query_all(&a_sql, a_binds)
        .await
        .map_err(core_error_outcome)?;
    let mut activities: Vec<Value> = Vec::with_capacity(activity_rows_raw.len());
    for row in &activity_rows_raw {
        let a = GarminActivity::from_row(row).map_err(core_error_outcome)?;
        activities.push(Value::Object(activity_row(&a)));
    }

    let mut result = Map::new();
    result.insert("daily_recovery".to_string(), Value::Array(daily_rows));
    result.insert("activities".to_string(), Value::Array(activities));

    if intraday {
        let cap = INTRADAY_POINT_CAP;
        let mut i_sql = "SELECT * FROM garmin_intraday WHERE 1 = 1".to_string();
        let mut i_binds: Vec<SqlVal> = Vec::new();
        if let Some(s) = start {
            date_bind(&mut i_sql, &mut i_binds, "date", ">=", s);
        }
        if let Some(e) = end {
            date_bind(&mut i_sql, &mut i_binds, "date", "<=", e);
        }
        i_sql.push_str(" ORDER BY ts, id LIMIT ?");
        i_binds.push(SqlVal::Int((cap + 1) as i64));
        let point_rows = conn
            .query_all(&i_sql, i_binds)
            .await
            .map_err(core_error_outcome)?;
        let truncated = point_rows.len() > cap;
        let mut series = Map::new();
        for row in point_rows.iter().take(cap) {
            let p = GarminIntraday::from_row(row).map_err(core_error_outcome)?;
            let entry = series
                .entry(p.series_type.clone())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Value::Array(arr) = entry {
                arr.push(json!({"ts": iso_naive_dt(p.ts), "value": p.value}));
            }
        }
        result.insert("intraday_truncated".to_string(), Value::Bool(truncated));
        result.insert("intraday".to_string(), Value::Object(series));
    }

    Ok(Value::Object(result))
}

// ── get_hevy_workouts ───────────────────────────────────────────────────────

async fn handle_get_hevy_workouts(
    args: &Value,
    state: &Arc<AppState>,
) -> Result<Value, ToolOutcome> {
    let start = parse_date(args.get("start_date"), None, "start_date")?;
    let end = parse_date(args.get("end_date"), None, "end_date")?;
    let limit = parse_limit(args.get("limit"), 100, MAX_LIST_LIMIT)?;

    let mut conn = state.db.acquire().await.map_err(core_error_outcome)?;
    let mut sql = "SELECT id FROM hevy_workouts WHERE 1 = 1".to_string();
    let mut binds: Vec<SqlVal> = Vec::new();
    if let Some(s) = start {
        date_bind(&mut sql, &mut binds, "date", ">=", s);
    }
    if let Some(e) = end {
        date_bind(&mut sql, &mut binds, "date", "<=", e);
    }
    sql.push_str(" ORDER BY date DESC LIMIT ?");
    binds.push(SqlVal::Int(limit));
    let rows = conn
        .query_all(&sql, binds)
        .await
        .map_err(core_error_outcome)?;
    let mut out: Vec<Value> = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(id) = row.int("id") else { continue };
        if let Some(workout) = hevy_service::get_workout_by_id(&mut conn, id)
            .await
            .map_err(core_error_outcome)?
        {
            out.push(hevy_workout_value(&workout));
        }
    }
    Ok(Value::Array(out))
}

// ── sync_data ───────────────────────────────────────────────────────────────

async fn spend_sync_quota(state: &Arc<AppState>, bucket: &str) -> Option<Value> {
    let key = format!(
        "mcp:sync_quota:{bucket}:{}",
        today_local().strftime("%Y-%m-%d")
    );
    let used = state.redis.incr_ex(&key, 86400).await;
    if used > SYNC_DAILY_LIMIT {
        return Some(json!({
            "error": format!(
                "{bucket} has already run {SYNC_DAILY_LIMIT} times today, which is the daily cap for on-demand syncs. The scheduled sync keeps running regardless; the quota resets at midnight."
            )
        }));
    }
    None
}

fn core_error_value(err: CoreError) -> Result<Value, ToolOutcome> {
    match core_error_outcome(err) {
        ToolOutcome::Value(v) => Ok(v),
        other => Err(other),
    }
}

async fn sync_garmin(state: &Arc<AppState>, days: Option<i64>) -> Result<Value, ToolOutcome> {
    let cfg = state.config();
    let days = days.unwrap_or(2).clamp(1, 30);
    let client = GarminClient::from_config(&cfg, Some(state.redis.clone()));
    if !client.is_configured() {
        return Ok(json!({"error": "Garmin is not configured — no credentials in settings"}));
    }
    if let Some(spent) = spend_sync_quota(state, "sync_garmin").await {
        return Ok(spent);
    }
    let result = garmin_service::sync_job(
        &state.db,
        Some(&state.redis),
        &client as &dyn GarminApi,
        days,
    )
    .await;
    match result {
        Ok(None) => Ok(json!({"error": "Garmin is not configured — no credentials in settings"})),
        Ok(Some(summary)) => {
            if summary.error.as_deref() == Some(garmin_service::SYNC_BUSY) {
                Ok(json!({
                    "error": "A Garmin sync is already running — try again in a few minutes"
                }))
            } else {
                Ok(json!({
                    "days": summary.days,
                    "activities": summary.activities,
                    "error": summary.error,
                }))
            }
        }
        Err(e) => core_error_value(e),
    }
}

async fn sync_hevy(state: &Arc<AppState>) -> Result<Value, ToolOutcome> {
    ensure_module_enabled(state, "hevy").await?;
    let cfg = state.config();
    let client = HevyClient::from_config(&cfg);
    if !client.is_configured() {
        return Ok(json!({"error": "Hevy is not configured — no API key in settings"}));
    }
    if let Some(spent) = spend_sync_quota(state, "sync_hevy").await {
        return Ok(spent);
    }
    match hevy_service::sync_job_with_client(&state.db, Some(&state.redis), &client).await {
        Ok(None) => Ok(json!({"error": "Hevy is not configured — no API key in settings"})),
        Ok(Some(summary)) => Ok(summary),
        Err(e) => core_error_value(e),
    }
}

async fn handle_sync_data(args: &Value, state: &Arc<AppState>) -> Result<Value, ToolOutcome> {
    let source_value = args.get("source").cloned().unwrap_or(Value::Null);
    let source = match &source_value {
        Value::Null => "garmin".to_string(),
        Value::String(s) => s.clone(),
        other => {
            return Ok(choice_error("source", other, &["garmin", "hevy"]));
        }
    };
    if source != "garmin" && source != "hevy" {
        return Ok(choice_error(
            "source",
            &Value::String(source),
            &["garmin", "hevy"],
        ));
    }
    let days = opt_i64(args, "days")?;
    if source == "hevy" {
        if days.is_some() {
            return Ok(json!({
                "error": "sync_data(source='hevy') does not take: days"
            }));
        }
        return sync_hevy(state).await;
    }
    sync_garmin(state, days).await
}
