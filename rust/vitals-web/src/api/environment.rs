//! `/api/v1/environment` routes (ported from `web/api/environment.py`).

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use vitals_core::db::Conn;
use vitals_core::timeutils::now_utc;
use vitals_environment::environment_context as context;
use vitals_environment::settings::{self as env_settings, EnvSettings};
use vitals_environment::types::{LiveState, PeriodSummary, Point, Resolution};
use vitals_environment::{config as env_config, ingest, live, queries};
use vitals_runtime::AppState;

use crate::api_errors::{ensure_module, map_result, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::json;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/environment/live", get(read_environment_live))
        .route("/environment/series", get(read_environment_series))
        .route("/environment/day/{on_date}", get(read_environment_day))
        .route("/environment/night/{on_date}", get(read_environment_night))
        .route(
            "/environment/settings",
            get(read_environment_settings).put(write_environment_settings),
        )
        .route(
            "/environment/station/check",
            post(check_environment_station),
        )
}

fn unprocessable(loc: &str, msg: impl Into<String>) -> ApiError {
    ApiError::from_response(json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": [{"type": "value_error", "loc": ["query", loc], "msg": msg.into()}]}),
    ))
}

fn pyd_utc(dt: Timestamp) -> String {
    let naive = TimeZone::UTC.to_datetime(dt);
    let micros = naive.subsec_nanosecond() / 1_000;
    if micros == 0 {
        format!("{}Z", naive.strftime("%Y-%m-%dT%H:%M:%S"))
    } else {
        format!("{}.{:06}Z", naive.strftime("%Y-%m-%dT%H:%M:%S"), micros)
    }
}

fn thresholds_json(cfg: &EnvSettings) -> Value {
    match cfg.thresholds_dict() {
        Value::Object(mut m) => {
            m.remove("co2_good_max");
            Value::Object(m)
        }
        _ => json!({}),
    }
}

fn settings_json(cfg: &EnvSettings) -> Value {
    match cfg.to_dict() {
        Value::Object(mut m) => {
            m.remove("co2_good_max");
            Value::Object(m)
        }
        _ => json!({}),
    }
}

fn point_json(p: &Point) -> Value {
    json!({
        "ts": pyd_utc(p.ts),
        "co2_ppm": p.co2_ppm,
        "temperature_c": p.temperature_c,
        "humidity_pct": p.humidity_pct,
        "lux": p.lux,
        "co2_max": p.co2_max,
        "co2_min": p.co2_min,
    })
}

fn summary_json(s: &PeriodSummary) -> Value {
    json!({
        "date": s.date.strftime("%Y-%m-%d").to_string(),
        "window": {
            "start": pyd_utc(s.window.start),
            "end": pyd_utc(s.window.end),
            "basis": s.window.basis,
        },
        "samples": s.samples,
        "coverage_pct": s.coverage_pct,
        "co2": s.co2.to_dict(),
        "temperature": s.temperature.to_dict(),
        "humidity": s.humidity.to_dict(),
    })
}

fn parse_path_date(raw: &str) -> ApiResult<Date> {
    Date::strptime("%Y-%m-%d", raw).map_err(|_| {
        ApiError::from_response(json(
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!({"detail": [{"type": "date_from_datetime_parsing", "loc": ["path", "on_date"], "msg": "Input should be a valid date or datetime"}]}),
        ))
    })
}

async fn period_view(
    conn: &mut Conn,
    summary: PeriodSummary,
    cfg: &EnvSettings,
) -> ApiResult<Value> {
    let points = map_result(
        queries::series(
            conn,
            summary.window.start,
            summary.window.end,
            Resolution::Minute,
            None,
        )
        .await,
    )?;
    let series: Vec<Value> = points.iter().map(point_json).collect();
    Ok(json!({
        "summary": summary_json(&summary),
        "series": series,
        "thresholds": thresholds_json(cfg),
    }))
}

async fn read_environment_live(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "environment").await?;
    let cfg = env_settings::get_settings(&mut conn).await;
    let live_state = map_result(live::get_live(&mut conn, Some(&state.redis), None, None).await)?
        .unwrap_or_else(LiveState::default);
    let station = json!({
        "status": live_state.station.status,
        "last_seen_at": live_state.station.last_seen_at.map(pyd_utc),
        "age_s": live_state.station.age_s,
        "rssi": live_state.station.rssi,
        "fw": live_state.station.fw,
    });
    let body = json!({
        "configured": !env_config::station_url().is_empty(),
        "station": station,
        "now": live_state.now.to_dict(),
        "thresholds": thresholds_json(&cfg),
    });
    Ok(json(StatusCode::OK, &body))
}

async fn read_environment_series(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "environment").await?;
    let hours = match q.get("hours") {
        None => 24_i64,
        Some(raw) => raw
            .trim()
            .parse::<i64>()
            .map_err(|_| unprocessable("hours", "Input should be a valid integer"))?,
    };
    if !(1..=168).contains(&hours) {
        return Err(unprocessable(
            "hours",
            "Input should be greater than or equal to 1 and less than or equal to 168",
        ));
    }
    let resolution_raw = q.get("resolution").map(String::as_str).unwrap_or("minute");
    let requested = Resolution::parse(resolution_raw)
        .ok_or_else(|| unprocessable("resolution", "Input should be 'raw', 'minute' or 'hour'"))?;

    let cfg = env_settings::get_settings(&mut conn).await;
    let end = now_utc();
    let start = end - SignedDuration::from_hours(hours);
    let effective = queries::effective_resolution(start, end, requested);
    let points = map_result(queries::series(&mut conn, start, end, effective, None).await)?;
    let coverage = map_result(queries::coverage_pct(&mut conn, start, end, None).await)?;
    let points_json: Vec<Value> = points.iter().map(point_json).collect();
    let body = json!({
        "points": points_json,
        "resolution": effective.as_str(),
        "coverage_pct": coverage,
        "thresholds": thresholds_json(&cfg),
        "window": {"start": pyd_utc(start), "end": pyd_utc(end)},
    });
    Ok(json(StatusCode::OK, &body))
}

async fn read_environment_day(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(on_date): Path<String>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "environment").await?;
    let day = parse_path_date(&on_date)?;
    let cfg = env_settings::get_settings(&mut conn).await;
    let summary = map_result(queries::day_summary(&mut conn, day, None, None).await)?;
    let body = period_view(&mut conn, summary, &cfg).await?;
    Ok(json(StatusCode::OK, &body))
}

async fn read_environment_night(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(on_date): Path<String>,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "environment").await?;
    let day = parse_path_date(&on_date)?;
    let cfg = env_settings::get_settings(&mut conn).await;
    let summary = map_result(context::night_for_date(&mut conn, day, None).await)?;
    let body = period_view(&mut conn, summary, &cfg).await?;
    Ok(json(StatusCode::OK, &body))
}

async fn read_environment_settings(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "environment").await?;
    let cfg = env_settings::get_settings(&mut conn).await;
    Ok(json(StatusCode::OK, &settings_json(&cfg)))
}

fn validation_error(field: &str, msg: impl Into<String>) -> ApiError {
    ApiError::from_response(json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": [{"type": "type_error", "loc": ["body", field], "msg": msg.into()}]}),
    ))
}

fn int_field(field: &str, value: &Value) -> ApiResult<Value> {
    match value {
        Value::Null => Ok(Value::Null),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(json!(i))
            } else if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.is_finite() {
                    Ok(json!(f as i64))
                } else {
                    Err(validation_error(field, "Input should be a valid integer"))
                }
            } else {
                Err(validation_error(field, "Input should be a valid integer"))
            }
        }
        _ => Err(validation_error(field, "Input should be a valid integer")),
    }
}

fn float_field(field: &str, value: &Value) -> ApiResult<Value> {
    match value {
        Value::Null => Ok(Value::Null),
        Value::Number(n) => n
            .as_f64()
            .map(|f| json!(f))
            .ok_or_else(|| validation_error(field, "Input should be a valid number")),
        _ => Err(validation_error(field, "Input should be a valid number")),
    }
}

fn bool_field(field: &str, value: &Value) -> ApiResult<Value> {
    match value {
        Value::Null => Ok(Value::Null),
        Value::Bool(b) => Ok(json!(b)),
        Value::Number(n) if n.as_i64() == Some(0) => Ok(json!(false)),
        Value::Number(n) if n.as_i64() == Some(1) => Ok(json!(true)),
        _ => Err(validation_error(field, "Input should be a valid boolean")),
    }
}

fn build_settings_patch(obj: &Map<String, Value>) -> ApiResult<Map<String, Value>> {
    let mut patch = Map::new();
    if let Some(v) = obj.get("co2_ok_max") {
        patch.insert("co2_ok_max".into(), int_field("co2_ok_max", v)?);
    }
    if let Some(v) = obj.get("co2_warn") {
        patch.insert("co2_warn".into(), int_field("co2_warn", v)?);
    }
    if let Some(v) = obj.get("co2_bad") {
        patch.insert("co2_bad".into(), int_field("co2_bad", v)?);
    }
    for key in [
        "temp_day_min",
        "temp_day_max",
        "temp_sleep_min",
        "temp_sleep_max",
        "rh_min",
        "rh_max",
        "rh_alert_low",
        "rh_alert_high",
    ] {
        if let Some(v) = obj.get(key) {
            patch.insert(key.to_string(), float_field(key, v)?);
        }
    }
    if let Some(v) = obj.get("night_window") {
        match v {
            Value::Null => {
                // Pydantic includes an explicit null in exclude_unset; the
                // sanitizer resets a non-object window to the defaults.
                patch.insert(
                    "night_window".into(),
                    json!({"start": "00:00", "end": "12:00"}),
                );
            }
            Value::Object(w) => {
                let mut out = Map::new();
                for key in ["start", "end"] {
                    if let Some(inner) = w.get(key) {
                        match inner {
                            Value::String(s) => {
                                out.insert(key.to_string(), Value::String(s.clone()));
                            }
                            _ => {
                                return Err(validation_error(
                                    &format!("night_window.{key}"),
                                    "Input should be a valid string",
                                ))
                            }
                        }
                    }
                }
                patch.insert("night_window".into(), Value::Object(out));
            }
            _ => {
                return Err(validation_error(
                    "night_window",
                    "Input should be a valid dictionary or object",
                ))
            }
        }
    }
    for key in ["alerts_enabled", "alert_telegram"] {
        if let Some(v) = obj.get(key) {
            patch.insert(key.to_string(), bool_field(key, v)?);
        }
    }
    Ok(patch)
}

async fn write_environment_settings(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> ApiResult<Response> {
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "environment").await?;
    let value: Value = serde_json::from_slice(&body).map_err(|_| {
        ApiError::from_response(json(
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!({"detail": [{"type": "json_invalid", "loc": ["body"], "msg": "JSON decode error"}]}),
        ))
    })?;
    let Value::Object(obj) = value else {
        return Err(validation_error(
            "body",
            "Input should be a valid dictionary or object",
        ));
    };
    let patch = build_settings_patch(&obj)?;

    conn.begin().await.map_err(ApiError::from)?;
    let saved = map_result(env_settings::set_settings(&mut conn, &Value::Object(patch)).await)?;
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(StatusCode::OK, &settings_json(&saved)))
}

async fn check_environment_station(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
) -> ApiResult<Response> {
    // Do not open an explicit transaction before the network call to the station.
    let mut conn = state.db.acquire().await.map_err(ApiError::from)?;
    ensure_module(&state, &mut conn, "environment").await?;
    let result = map_result(ingest::check_station(&mut conn, Some(&state.redis)).await)?;
    conn.commit().await.map_err(ApiError::from)?;
    Ok(json(StatusCode::OK, &result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pyd_utc_formats_with_optional_micros_and_z() {
        let exact: Timestamp = "2026-03-29T02:30:05Z".parse().unwrap();
        assert_eq!(pyd_utc(exact), "2026-03-29T02:30:05Z");

        let with_micros: Timestamp = "2026-03-29T02:30:05.004200Z".parse().unwrap();
        assert_eq!(pyd_utc(with_micros), "2026-03-29T02:30:05.004200Z");

        // Sub-microsecond nanos truncate to 0 micros and omit the decimal.
        let sub_micro: Timestamp = "2026-03-29T02:30:05.000000900Z".parse().unwrap();
        assert_eq!(pyd_utc(sub_micro), "2026-03-29T02:30:05Z");
    }
}
