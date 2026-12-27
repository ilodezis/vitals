//! Read-only external API (`GET /external/summary`) guarded by a static bearer
//! token, ported from `web/routers/external_api.py`.

use axum::extract::State;
use axum::http::header::HeaderMap;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_core::db::DbRowHelpers;
use vitals_core::timeutils::today_local;
use vitals_runtime::AppState;

use crate::http_util::json as json_resp;

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/external/summary", get(external_summary))
}

fn require_external_token(state: &AppState, headers: &HeaderMap) -> Option<Response> {
    let cfg = crate::effective_web_config(state);
    let expected = cfg.external_api_token.trim();
    if expected.is_empty() {
        return Some(json_resp(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"detail": "external_api_disabled"}),
        ));
    }
    let header = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let (scheme, token) = header.split_once(' ').unwrap_or(("", ""));
    let token = token.trim();
    if !scheme.eq_ignore_ascii_case("bearer")
        || token.is_empty()
        || !vitals_security::constant_time_eq_str(token, expected)
    {
        return Some(json_resp(
            StatusCode::UNAUTHORIZED,
            &json!({"detail": "invalid_token"}),
        ));
    }
    None
}

async fn external_summary(
    State(state): State<Arc<AppState>>,
    crate::auth::ConnectInfoOrParts(ip): crate::auth::ConnectInfoOrParts,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = crate::auth::check_login_rate(&state, "external_api", &ip, 60, 60).await {
        return resp;
    }
    if let Some(resp) = require_external_token(&state, &headers) {
        return resp;
    }
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("external summary db acquire failed: {e}");
            return json_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"detail": "Internal Server Error"}),
            );
        }
    };

    let enabled =
        vitals_settings::modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let is_on = |key: &str| enabled.get(key).copied().unwrap_or(false);

    let weight = match weight_block(&mut conn).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("external weight block failed: {e}");
            json!({"latest_kg": null, "latest_date": null, "sparkline": [], "slope_kg_per_week": null, "goal": null})
        }
    };
    let cfg = state.config();
    let today = vitals_core::conflict_registrations::owner_today(&mut conn)
        .await
        .unwrap_or_else(|_| today_local());
    let nutrition_today = if is_on("nutrition") {
        match vitals_fitness::nutrition_service::daily_summary(&mut conn, today, &cfg).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("external nutrition block failed: {e}");
                json!({})
            }
        }
    } else {
        json!({})
    };
    let recovery = match recovery_block(&mut conn).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("external recovery block failed: {e}");
            Value::Null
        }
    };
    let activity_today = match activity_today_block(&mut conn).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("external activity_today block failed: {e}");
            Value::Null
        }
    };
    let latest_workout = if is_on("hevy") {
        match latest_workout_block(&mut conn).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("external latest_workout block failed: {e}");
                Value::Null
            }
        }
    } else {
        Value::Null
    };
    let skincare_today = if is_on("skincare") {
        skincare_today_block(&mut conn).await
    } else {
        json!({"morning": [], "evening": []})
    };
    let environment = if is_on("environment") {
        environment_block(&mut conn, &state).await
    } else {
        Value::Null
    };
    let activity = activity_block(&mut conn, is_on("nutrition")).await;

    json_resp(
        StatusCode::OK,
        &json!({
            "weight": weight,
            "nutrition_today": nutrition_today,
            "recovery": recovery,
            "activity_today": activity_today,
            "latest_workout": latest_workout,
            "skincare_today": skincare_today,
            "environment": environment,
            "activity": activity,
        }),
    )
}

async fn weight_block(conn: &mut vitals_core::db::Conn) -> vitals_core::CoreResult<Value> {
    let weights = vitals_weight::weight_service::list_active_weights(conn, None, None).await?;
    let latest = weights.last().cloned();
    // Active weight goal (soonest deadline first). Query directly so external
    // does not depend on the milestones module gate.
    let goal_row = conn
        .query_one(
            "SELECT * FROM milestones WHERE status = ? AND domain = ? AND target_value IS NOT NULL ORDER BY deadline IS NULL, deadline ASC, id ASC LIMIT 1",
            vitals_core::params!["active", "weight"],
        )
        .await?;
    // A goal to lose more is on hold while the weight is held in its corridor.
    let phase = vitals_settings::weight_phase::get(conn).await?;
    let goal_row = goal_row.filter(|_| !phase.is_maintain());
    let goal_kg = goal_row.as_ref().and_then(|r| r.opt_float("target_value"));
    let series =
        vitals_weight::weight_service::chart_series(conn, goal_kg, true, true, true, None).await?;
    let sparkline: Vec<Value> = series
        .get("trend_ma")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|p| {
                    Some(json!({
                        "date": p.get("date")?.as_str()?,
                        "kg": p.get("weight_kg")?.as_f64()?,
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    let slope = series
        .get("trend")
        .filter(|t| !t.is_null())
        .and_then(|t| t.get("slope_per_week"))
        .and_then(|v| v.as_f64());
    let projection = series.get("projection").cloned().unwrap_or(Value::Null);
    let goal = match goal_row {
        Some(row) => {
            let deadline = row.opt_date("deadline");
            let eta = if projection.is_null() {
                Value::Null
            } else {
                projection.get("date").cloned().unwrap_or(Value::Null)
            };
            json!({
                "target_kg": row.opt_float("target_value"),
                "eta_date": eta,
                "deadline": deadline.map(|d| d.strftime("%Y-%m-%d").to_string()),
                "days_left": deadline.map(|d| (d - today_local()).get_days() as i64),
            })
        }
        None => Value::Null,
    };
    Ok(json!({
        "latest_kg": latest.as_ref().map(|w| w.weight_kg),
        "latest_date": latest.as_ref().map(|w| w.date.strftime("%Y-%m-%d").to_string()),
        "sparkline": sparkline,
        "slope_kg_per_week": slope,
        "goal": goal,
    }))
}

async fn recovery_block(conn: &mut vitals_core::db::Conn) -> vitals_core::CoreResult<Value> {
    let Some(g) = vitals_garmin::garmin_service::latest_daily(conn, None).await? else {
        return Ok(Value::Null);
    };
    Ok(json!({
        "date": g.date.strftime("%Y-%m-%d").to_string(),
        "sleep_score": g.sleep_score,
        "sleep_seconds": g.sleep_seconds,
        "deep_sleep_seconds": g.deep_sleep_seconds,
        "rem_sleep_seconds": g.rem_sleep_seconds,
        "light_sleep_seconds": g.light_sleep_seconds,
        "awake_seconds": g.awake_seconds,
        "awake_count": g.awake_count,
        "body_battery_high": g.body_battery_high,
        "training_readiness": g.training_readiness,
        "resting_hr": g.resting_hr,
        "hrv_avg": g.hrv_avg,
        "hrv_status": g.hrv_status,
        "avg_stress": g.avg_stress,
        "max_stress": g.max_stress,
        "avg_sleep_stress": g.avg_sleep_stress,
    }))
}

async fn activity_today_block(conn: &mut vitals_core::db::Conn) -> vitals_core::CoreResult<Value> {
    let today = vitals_core::conflict_registrations::owner_today(conn).await?;
    let g = match vitals_garmin::garmin_service::get_daily(conn, today).await? {
        Some(g) => Some(g),
        None => vitals_garmin::garmin_service::latest_daily(conn, None).await?,
    };
    let Some(g) = g else {
        return Ok(Value::Null);
    };
    let moderate = g.intensity_minutes_moderate.unwrap_or(0);
    let vigorous = g.intensity_minutes_vigorous.unwrap_or(0);
    Ok(json!({
        "date": g.date.strftime("%Y-%m-%d").to_string(),
        "steps": g.steps,
        "active_calories": g.active_calories,
        "intensity_minutes": moderate + vigorous,
    }))
}

async fn latest_workout_block(conn: &mut vitals_core::db::Conn) -> vitals_core::CoreResult<Value> {
    let row = conn
        .query_one(
            "SELECT * FROM hevy_workouts ORDER BY start_time IS NULL, start_time DESC, date DESC LIMIT 1",
            vec![],
        )
        .await?;
    let Some(workout) = row else {
        return Ok(Value::Null);
    };
    let wid = workout.int("id").unwrap_or(0);
    let start_time = workout.opt_datetime("start_time");
    let end_time = workout.opt_datetime("end_time");
    let duration_seconds = workout.opt_int("duration_seconds");
    let date_str = start_time
        .map(|d| d.date().strftime("%Y-%m-%d").to_string())
        .or_else(|| {
            workout
                .opt_date("date")
                .map(|d| d.strftime("%Y-%m-%d").to_string())
        });
    let duration_minutes = if let (Some(e), Some(s)) = (end_time, start_time) {
        Some(e.duration_since(s).as_secs() / 60)
    } else {
        duration_seconds.map(|d| d / 60)
    };
    let exercises_rows = conn
        .query_all(
            "SELECT * FROM hevy_exercises WHERE workout_id = ? ORDER BY exercise_index, id",
            vitals_core::params![wid],
        )
        .await?;
    let mut sets_by_exercise: std::collections::HashMap<i64, Vec<vitals_core::db::DbRow>> =
        std::collections::HashMap::new();
    if !exercises_rows.is_empty() {
        let ex_ids: Vec<i64> = exercises_rows.iter().filter_map(|e| e.int("id")).collect();
        if !ex_ids.is_empty() {
            let placeholders = vec!["?"; ex_ids.len()].join(", ");
            let sql = format!(
                "SELECT * FROM hevy_sets WHERE exercise_id IN ({placeholders}) ORDER BY exercise_id, set_index, id"
            );
            let params = ex_ids
                .into_iter()
                .map(vitals_core::db::SqlVal::from)
                .collect();
            for row in conn.query_all(&sql, params).await? {
                if let Some(eid) = row.int("exercise_id") {
                    sets_by_exercise.entry(eid).or_default().push(row);
                }
            }
        }
    }
    let mut total_vol = 0.0f64;
    let mut exercises_data: Vec<Value> = Vec::new();
    for ex in &exercises_rows {
        let ex_id = ex.int("id").unwrap_or(0);
        let sets = sets_by_exercise
            .get(&ex_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let weights: Vec<f64> = sets
            .iter()
            .filter_map(|s| s.opt_float("weight_kg"))
            .collect();
        let max_w = weights.iter().cloned().fold(None::<f64>, |acc, w| {
            Some(acc.map(|a| a.max(w)).unwrap_or(w))
        });
        let top_set = if let Some(mw) = max_w {
            sets.iter().find(|s| s.opt_float("weight_kg") == Some(mw))
        } else {
            sets.first()
        };
        let reps = top_set.and_then(|s| s.opt_int("reps"));
        let vol: f64 = sets
            .iter()
            .map(|s| {
                s.opt_float("weight_kg").unwrap_or(0.0) * s.opt_int("reps").unwrap_or(0) as f64
            })
            .sum();
        total_vol += vol;
        exercises_data.push(json!({
            "name": ex.opt_str("title").unwrap_or_default(),
            "max_weight_kg": max_w,
            "reps": reps,
            "_vol": vol,
        }));
    }
    exercises_data.sort_by(|a, b| {
        let av = a.get("_vol").and_then(Value::as_f64).unwrap_or(0.0);
        let bv = b.get("_vol").and_then(Value::as_f64).unwrap_or(0.0);
        let am = a
            .get("max_weight_kg")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let bm = b
            .get("max_weight_kg")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        bv.partial_cmp(&av)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(bm.partial_cmp(&am).unwrap_or(std::cmp::Ordering::Equal))
    });
    let exercises: Vec<Value> = exercises_data
        .into_iter()
        .take(5)
        .map(|e| {
            json!({
                "name": e.get("name").cloned().unwrap_or(Value::Null),
                "max_weight_kg": e.get("max_weight_kg").cloned().unwrap_or(Value::Null),
                "reps": e.get("reps").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let volume_kg = if total_vol > 0.0 {
        Some((total_vol * 10.0).round() / 10.0)
    } else {
        None
    };
    Ok(json!({
        "id": wid.to_string(),
        "title": workout.opt_str("title"),
        "date": date_str,
        "duration_minutes": duration_minutes,
        "volume_kg": volume_kg,
        "exercises": exercises,
    }))
}

async fn skincare_today_block(conn: &mut vitals_core::db::Conn) -> Value {
    let today = vitals_core::conflict_registrations::owner_today(conn)
        .await
        .unwrap_or_else(|_| today_local());
    let plan = match vitals_care::skincare_service::plan_for(conn, today).await {
        Ok(p) => p,
        Err(_) => return json!({"morning": [], "evening": []}),
    };
    let map_items = |arr: Option<&Value>| -> Vec<Value> {
        arr.and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .map(|item| {
                        json!({
                            "name": item.get("name").cloned().unwrap_or(Value::Null),
                            "type": item.get("type").cloned().unwrap_or(Value::Null),
                            "done": item.get("done").and_then(Value::as_bool).unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    json!({
        "morning": map_items(plan.get("morning")),
        "evening": map_items(plan.get("evening")),
    })
}

async fn environment_block(conn: &mut vitals_core::db::Conn, state: &AppState) -> Value {
    match vitals_environment::live::get_live(conn, Some(&state.redis), None, None).await {
        Ok(Some(st)) if st.station.status != vitals_environment::types::STATUS_NEVER => {
            let now = &st.now;
            if now.co2_ppm.is_none() && now.temperature_c.is_none() && now.humidity_pct.is_none() {
                return Value::Null;
            }
            json!({
                "status": st.station.status,
                "co2_ppm": now.co2_ppm,
                "co2_zone": now.co2_zone,
                "co2_trend_ppm_per_h": now.co2_trend_ppm_per_h,
                "temperature_c": now.temperature_c,
                "humidity_pct": now.humidity_pct,
                "lux": now.lux,
            })
        }
        _ => Value::Null,
    }
}

async fn activity_block(conn: &mut vitals_core::db::Conn, nutrition_on: bool) -> Value {
    let today = today_local();
    let since = today - 59.days();
    let weights =
        match vitals_weight::weight_service::list_active_weights(conn, Some(since), Some(today))
            .await
        {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("external activity weights failed: {e}");
                Vec::new()
            }
        };
    let meals = if nutrition_on {
        match vitals_fitness::nutrition_service::list_meals(conn, Some(since), Some(today)).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("external activity meals failed: {e}");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let daily = match vitals_garmin::garmin_service::list_daily(conn, 60).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("external activity garmin failed: {e}");
            Vec::new()
        }
    };

    fn dates<I: Iterator<Item = Date>>(iter: I) -> Vec<String> {
        let mut seen: std::collections::BTreeSet<Date> = iter.collect();
        let mut out: Vec<String> = Vec::new();
        while let Some(d) = seen.pop_last() {
            out.push(d.strftime("%Y-%m-%d").to_string());
        }
        out
    }
    let weight_days = dates(weights.iter().map(|w| w.date));
    let nutrition_days = dates(meals.iter().map(|m| m.date));
    let recovery_days = dates(
        daily
            .iter()
            .filter(|g| g.sleep_score.is_some() || g.body_battery_high.is_some())
            .map(|g| g.date),
    );
    let mut m = Map::new();
    m.insert("weight_days".into(), json!(weight_days));
    m.insert("nutrition_days".into(), json!(nutrition_days));
    m.insert("recovery_days".into(), json!(recovery_days));
    Value::Object(m)
}
