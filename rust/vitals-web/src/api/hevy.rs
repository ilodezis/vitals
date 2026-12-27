//! `/api/v1/workouts` routes (ported from `web/api/hevy.py`).

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use jiff::civil::DateTime;
use jiff::Timestamp;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use vitals_core::errors::CoreError;
use vitals_core::timeutils::{to_local_naive, today_local};
use vitals_fitness::hevy_service::{self, ActivityTiming, ExerciseSessions};
use vitals_garmin::garmin_service;
use vitals_integrations::HevyClient;
use vitals_runtime::AppState;

use crate::api_errors::{ensure_module, map_result, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/workouts", get(read_workouts))
        .route("/workouts/sync", post(sync_hevy_now))
}

fn iso_naive(dt: DateTime) -> String {
    super::common::iso_naive(dt)
}

async fn read_workouts(State(state): State<Arc<AppState>>, _auth: Authed) -> Response {
    match read_workouts_inner(state).await {
        Ok(r) => r,
        Err(ApiError(resp)) => resp,
    }
}

async fn read_workouts_inner(state: Arc<AppState>) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "hevy").await?;

    let workouts = map_result(hevy_service::list_workouts(&mut conn, 50).await)?;
    let count = map_result(hevy_service::workout_count(&mut conn, None).await)?;
    let last_date = map_result(hevy_service::latest_workout_date(&mut conn).await)?;
    let days_since_last_workout = last_date.and_then(|d| {
        d.until(today_local())
            .ok()
            .map(|span| span.get_days() as i64)
    });
    let catalog = map_result(hevy_service::exercise_catalog(&mut conn).await)?;

    let garmin_activities = map_result(garmin_service::list_activities(&mut conn, 200).await)?;
    let timings: Vec<ActivityTiming> = garmin_activities
        .iter()
        .enumerate()
        .map(|(index, a)| ActivityTiming {
            index,
            activity_type: a.activity_type.clone().unwrap_or_default(),
            start_time: a.start_time,
            duration_seconds: a.duration_seconds,
        })
        .collect();
    let matched_by_workout = hevy_service::match_workouts_with_activities(&workouts, &timings);
    let matched_activity_indices: HashSet<usize> = matched_by_workout.values().copied().collect();
    let unmatched_activities: Vec<Value> = garmin_activities
        .iter()
        .enumerate()
        .filter(|(idx, _)| !matched_activity_indices.contains(idx))
        .map(|(_, a)| super::garmin::activity_item(a))
        .collect();

    let cfg = state.config();
    let client = HevyClient::from_config(&cfg);
    let is_configured = HevyClient::is_configured(&client);

    let mut last_sync: Option<String> = None;
    if let Some(raw) = state.redis.get("sync:last_success:hevy").await {
        if let Some(local_dt) = raw
            .trim()
            .parse::<i64>()
            .ok()
            .and_then(|epoch| Timestamp::from_second(epoch).ok())
            .and_then(|dt| to_local_naive(Some(dt)))
        {
            last_sync = Some(local_dt.strftime("%d-%m-%Y %H:%M").to_string());
        }
    }

    let mut workout_items: Vec<Value> = Vec::with_capacity(workouts.len());
    for (wi, w) in workouts.iter().enumerate() {
        let summary = hevy_service::workout_summary(w);
        let mut exercises_out: Vec<Value> = Vec::new();
        for ex in &w.exercises {
            let sets_out: Vec<Value> = ex
                .sets
                .iter()
                .map(|s| {
                    json!({
                        "set_index": s.set_index,
                        "set_type": s.set_type,
                        "weight_kg": s.weight_kg,
                        "reps": s.reps,
                        "rpe": s.rpe,
                    })
                })
                .collect();
            exercises_out.push(json!({
                "exercise_index": ex.exercise_index,
                "title": ex.title,
                "exercise_template_id": ex.exercise_template_id,
                "notes": ex.notes,
                "sets": sets_out,
            }));
        }
        let duration_min = summary
            .get("duration_min")
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)));
        let working_sets = summary
            .get("working_sets")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let volume_kg = summary
            .get("volume_kg")
            .and_then(Value::as_f64)
            .filter(|v| *v != 0.0);
        let id = if !w.external_id.is_empty() {
            w.external_id.clone()
        } else {
            w.id.to_string()
        };
        let matched_activity = matched_by_workout
            .get(&wi)
            .and_then(|ai| garmin_activities.get(*ai));
        workout_items.push(json!({
            "id": id,
            "date": w.date.strftime("%Y-%m-%d").to_string(),
            "title": w.title.clone().unwrap_or_default(),
            "program": w.program,
            "start_time": w.start_time.map(iso_naive),
            "duration_min": duration_min,
            "working_sets": working_sets,
            "volume_kg": volume_kg,
            "avg_hr": matched_activity.and_then(|a| a.avg_hr),
            "max_hr": matched_activity.and_then(|a| a.max_hr),
            "calories": matched_activity.and_then(|a| a.calories),
            "garmin_activity_id": matched_activity.map(super::garmin::activity_id),
            "exercises": exercises_out,
        }));
    }

    let histories = map_result(hevy_service::exercise_sessions_by_template(&mut conn, None).await)?;
    let mut catalog_items: Vec<Value> = Vec::with_capacity(catalog.len());
    for c in &catalog {
        let tid = c
            .get("exercise_template_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let sessions: ExerciseSessions = histories.get(&tid).cloned().unwrap_or_default();
        let series = hevy_service::series_from_sessions(&sessions);
        let verdict = hevy_service::progression_from_sessions(&sessions, None);
        let notes = hevy_service::notes_from_sessions(&sessions);
        let series_out: Vec<Value> = series
            .iter()
            .map(|p| {
                json!({
                    "date": p.get("date").and_then(Value::as_str).unwrap_or_default(),
                    "weight_kg": p.get("weight_kg").and_then(Value::as_f64).unwrap_or(0.0),
                    "top_reps": p.get("top_reps").and_then(Value::as_i64),
                    "sets": p.get("sets").and_then(Value::as_i64).unwrap_or(0),
                })
            })
            .collect();
        catalog_items.push(json!({
            "exercise_template_id": tid,
            "title": c.get("title").and_then(Value::as_str).unwrap_or_default(),
            "sessions_count": c.get("sessions").and_then(Value::as_i64).unwrap_or(0),
            "last_date": c.get("last_date").and_then(Value::as_str),
            "working_weight_series": series_out,
            "progression_verdict": verdict.map(|v| v.status),
            "latest_notes": notes,
        }));
    }

    let exercise_count = catalog.len();
    let body = json!({
        "workout_count": count,
        "last_workout_date": last_date.map(|d| d.strftime("%Y-%m-%d").to_string()),
        "days_since_last_workout": days_since_last_workout,
        "exercise_count": exercise_count,
        "is_configured": is_configured,
        "last_sync": last_sync,
        "workouts": workout_items,
        "catalog": catalog_items,
        "activities": unmatched_activities,
    });
    Ok(http_util::json_ok(&body))
}

async fn sync_hevy_now(State(state): State<Arc<AppState>>, _auth: Authed) -> Response {
    match sync_hevy_now_inner(state).await {
        Ok(r) => r,
        Err(ApiError(resp)) => resp,
    }
}

fn hevy_error_text(err: &CoreError) -> Option<String> {
    match err {
        CoreError::Validation(msg) => Some(msg.clone()),
        CoreError::Internal(msg) => {
            tracing::error!("Hevy sync internal error: {msg}");
            Some("sync_failed".to_string())
        }
        _ => None,
    }
}

fn sync_response(ok: bool, synced: i64, deleted: i64, error: Option<String>) -> Response {
    http_util::json(
        StatusCode::OK,
        &json!({
            "ok": ok,
            "synced": synced,
            "deleted": deleted,
            "error": error,
        }),
    )
}

async fn sync_hevy_now_inner(state: Arc<AppState>) -> ApiResult<Response> {
    let cfg = state.config();
    let client = HevyClient::from_config(&cfg);
    let watermark = {
        let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
        ensure_module(&state, &mut conn, "hevy").await?;
        if !HevyClient::is_configured(&client) {
            return Ok(sync_response(
                false,
                0,
                0,
                Some("not_configured".to_string()),
            ));
        }
        hevy_service::prepare_sync(&mut conn, false)
            .await
            .map_err(ApiError::from)?
    };

    // Network fetch happens with no transaction/connection open.
    let events = match hevy_service::fetch_sync_events(&client, &watermark).await {
        Ok(events) => events,
        Err(e) => {
            if let Some(text) = hevy_error_text(&e) {
                tracing::warn!("Hevy sync error: {text}");
                return Ok(sync_response(false, 0, 0, Some(text)));
            }
            return Err(ApiError::from(e));
        }
    };

    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    conn.begin().await.map_err(ApiError::from)?;
    let summary = match hevy_service::apply_fetched(&mut conn, &events, &watermark, false).await {
        Ok(s) => s,
        Err(e) => {
            let _ = conn.rollback().await;
            if let Some(text) = hevy_error_text(&e) {
                tracing::warn!("Hevy sync error: {text}");
                return Ok(sync_response(false, 0, 0, Some(text)));
            }
            return Err(ApiError::from(e));
        }
    };
    conn.commit().await.map_err(ApiError::from)?;
    let epoch = Timestamp::now().as_second();
    state
        .redis
        .set("sync:last_success:hevy", &epoch.to_string())
        .await;

    let created = summary.get("created").and_then(Value::as_i64).unwrap_or(0);
    let updated = summary.get("updated").and_then(Value::as_i64).unwrap_or(0);
    let deleted = summary.get("deleted").and_then(Value::as_i64).unwrap_or(0);
    Ok(sync_response(true, created + updated, deleted, None))
}
