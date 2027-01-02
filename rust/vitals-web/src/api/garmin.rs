//! `/api/v1/recovery` routes (ported from `web/api/garmin.py`).

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use jiff::civil::{Date, DateTime};
use jiff::Timestamp;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use vitals_core::conflict_registrations::owner_today;
use vitals_core::db::Conn;
use vitals_core::timeutils::{to_local_naive, to_local_naive_from_naive};
use vitals_garmin::garmin_service::{self, GarminApi, GarminWeightApi};
use vitals_garmin::models::{
    GarminActivity, GarminDaily, IntradayPoint, Norm, SyncSummary, SERIES_BODY_BATTERY,
    SERIES_HEART_RATE, SERIES_STRESS, SLEEP_SERIES_TYPES,
};
use vitals_integrations::GarminClient;
use vitals_runtime::AppState;

use crate::api_errors::{not_found, ApiError, ApiResult};
use crate::auth::Authed;
use crate::http_util::{self, json as json_response};
use crate::static_files::{
    classify_multipart_error, content_length_exceeds, drain_field, read_body_capped,
    read_field_capped, BodyReadError,
};

const IMPORT_MAX_BYTES: usize = 25 * 1024 * 1024;
const IMPORT_REQUEST_BYTES: usize = IMPORT_MAX_BYTES + 1024 * 1024;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/recovery", get(read_recovery_overview))
        .route("/recovery/sleep/{on_date}", get(read_sleep_night_detail))
        .route("/recovery/nights", get(read_nights_list))
        .route("/recovery/activities", get(read_activities_list))
        .route("/recovery/sync", post(sync_garmin_now))
        .route(
            "/recovery/import",
            post(import_garmin_data).layer(DefaultBodyLimit::max(IMPORT_REQUEST_BYTES)),
        )
}

async fn acquire(state: &Arc<AppState>) -> ApiResult<Conn> {
    state.db.acquire().await.map_err(ApiError::from)
}

fn round_int(value: f64) -> i64 {
    super::common::round_int(value)
}

fn iso_naive(dt: DateTime) -> String {
    super::common::iso_naive(dt)
}

fn hhmm(dt: DateTime) -> String {
    dt.strftime("%H:%M").to_string()
}

fn validation_error(loc: &[&str], kind: &str, msg: &str, input: Option<&str>) -> ApiError {
    let mut item = Map::new();
    item.insert("type".into(), json!(kind));
    item.insert(
        "loc".into(),
        Value::Array(
            loc.iter()
                .map(|s| Value::String((*s).to_string()))
                .collect(),
        ),
    );
    item.insert("msg".into(), json!(msg));
    if let Some(v) = input {
        item.insert("input".into(), json!(v));
    }
    ApiError::from_response(json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": [Value::Object(item)]}),
    ))
}

fn path_date(raw: &str, name: &str) -> ApiResult<Date> {
    Date::strptime("%Y-%m-%d", raw.trim()).map_err(|_| {
        validation_error(
            &["path", name],
            "date_from_datetime_parsing",
            "Input should be a valid date",
            Some(raw),
        )
    })
}

fn query_limit(q: &HashMap<String, String>, default: i64) -> ApiResult<i64> {
    match q.get("limit") {
        None => Ok(default),
        Some(raw) => raw.trim().parse::<i64>().map_err(|_| {
            validation_error(
                &["query", "limit"],
                "int_parsing",
                "Input should be a valid integer, unable to parse string as an integer",
                Some(raw),
            )
        }),
    }
}

fn norm_unit(key: &str) -> &'static str {
    match key {
        "hrv" => "ms",
        "rhr" => "bpm",
        _ => "",
    }
}

fn bar_scale(key: &str) -> (f64, f64) {
    match key {
        "sleep" => (40.0, 100.0),
        "hrv" => (35.0, 75.0),
        "rhr" => (40.0, 65.0),
        "stress" => (0.0, 60.0),
        _ => (0.0, 100.0),
    }
}

fn norm_bar(key: &str, value: Option<f64>, norm: Option<&Norm>) -> Value {
    let (lo_scale, hi_scale) = bar_scale(key);
    let mut marks: Vec<f64> = Vec::new();
    if let Some(v) = value {
        marks.push(v);
    }
    if let Some(n) = norm {
        marks.push(n.lo);
        marks.push(n.hi);
    }
    let mut min = lo_scale;
    let mut max = hi_scale;
    for m in marks {
        if m < min {
            min = m;
        }
        if m > max {
            max = m;
        }
    }
    let mut tone = "";
    if let (Some(v), Some(n)) = (value, norm) {
        if (n.better > 0 && v < n.lo) || (n.better < 0 && v > n.hi) {
            tone = "bad";
        } else if (n.better > 0 && v >= n.hi) || (n.better < 0 && v <= n.lo) {
            tone = "good";
        }
    }
    json!({
        "key": key,
        "min": min,
        "max": max,
        "value": value,
        "lo": norm.map(|n| n.lo),
        "hi": norm.map(|n| n.hi),
        "tone": tone,
        "unit": norm_unit(key),
    })
}

fn parse_iso_any_local(raw: &str) -> Option<DateTime> {
    let normalized = raw.replace('Z', "+00:00");
    if let Ok(ts) = normalized.parse::<Timestamp>() {
        return to_local_naive(Some(ts));
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%:z",
    ] {
        if let Ok(ts) = Timestamp::strptime(fmt, &normalized) {
            return to_local_naive(Some(ts));
        }
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
    ] {
        if let Ok(naive) = DateTime::strptime(fmt, raw) {
            return to_local_naive_from_naive(Some(naive));
        }
    }
    None
}

fn flank_i64_or_zero(value: Option<i64>) -> i64 {
    value.filter(|v| *v != 0).unwrap_or(0)
}

fn norm_map_json(raw: &std::collections::BTreeMap<String, Norm>) -> (Value, i64) {
    let mut map = Map::new();
    let mut days = 0i64;
    for (key, norm) in raw {
        days = days.max(norm.days as i64);
        map.insert(
            key.clone(),
            json!({
                "lo": norm.lo,
                "hi": norm.hi,
                "better": norm.better,
                "unit": norm_unit(key),
            }),
        );
    }
    (Value::Object(map), days)
}

// ── GET /api/v1/recovery ────────────────────────────────────────────────────

async fn read_recovery_overview(State(state): State<Arc<AppState>>, _auth: Authed) -> Response {
    match read_recovery_overview_inner(state).await {
        Ok(r) => r,
        Err(ApiError(resp)) => resp,
    }
}

async fn read_recovery_overview_inner(state: Arc<AppState>) -> ApiResult<Response> {
    let mut conn = acquire(&state).await?;
    let today = owner_today(&mut conn).await.map_err(ApiError::from)?;
    let latest = garmin_service::latest_daily(&mut conn, None)
        .await
        .map_err(ApiError::from)?;
    let history = garmin_service::list_daily(&mut conn, 14)
        .await
        .map_err(ApiError::from)?;

    let cfg = state.config();
    let client = GarminClient::from_config(&cfg, Some(state.redis.clone()));
    let is_configured = GarminClient::is_configured(&client);

    let mut last_sync: Option<String> = None;
    if let Some(raw) = state.redis.get("sync:last_success:garmin").await {
        if let Some(local_dt) = raw
            .trim()
            .parse::<i64>()
            .ok()
            .and_then(|epoch| Timestamp::from_second(epoch).ok())
            .and_then(|dt| to_local_naive(Some(dt)))
        {
            last_sync = Some(local_dt.strftime("%Y-%m-%dT%H:%M").to_string());
        }
    }

    let date_shown = latest.as_ref().map(|d| d.date).unwrap_or(today);
    let is_today = date_shown == today;

    let raw_norms = garmin_service::personal_norms(
        &mut conn,
        date_shown,
        garmin_service::NORM_WINDOW_DAYS,
        garmin_service::NORM_MIN_DAYS,
    )
    .await
    .map_err(ApiError::from)?;
    let (norms_json, norms_days) = norm_map_json(&raw_norms);
    let norms_min_days = garmin_service::NORM_MIN_DAYS as i64;

    let hrv_norm = raw_norms.get("hrv");
    let mut hrv_nights_below = 0i64;
    for d in &history {
        if hrv_norm.is_none() {
            break;
        }
        if let Some(v) = d.hrv_avg {
            if v < hrv_norm.map(|n| n.lo).unwrap_or(0.0) {
                hrv_nights_below += 1;
            } else {
                break;
            }
        }
    }

    let rhr_norm = raw_norms.get("rhr");
    let mut rhr_note = "";
    if let (Some(d), Some(norm)) = (latest.as_ref(), rhr_norm) {
        if let Some(rhr) = d.resting_hr {
            let rhr_f = rhr as f64;
            if rhr_f > norm.hi {
                rhr_note = "above";
            } else if rhr_f > (norm.lo + norm.hi) / 2.0 {
                rhr_note = "upper";
            } else if rhr_f < norm.lo {
                rhr_note = "below";
            } else {
                rhr_note = "normal";
            }
        }
    }

    let sleep_minutes = latest
        .as_ref()
        .and_then(|d| d.sleep_seconds)
        .filter(|s| *s != 0)
        .map(|s| round_int(s as f64 / 60.0));
    let headline = json!({
        "sleep_score": latest.as_ref().and_then(|d| d.sleep_score),
        "sleep_minutes": sleep_minutes,
        "hrv": latest.as_ref().and_then(|d| d.hrv_avg),
        "hrv_nights_below": hrv_nights_below,
        "rhr": latest.as_ref().and_then(|d| d.resting_hr),
        "rhr_note": rhr_note,
        "body_battery_from": latest.as_ref().and_then(|d| d.body_battery_low),
        "body_battery_to": latest.as_ref().and_then(|d| d.body_battery_high),
    });

    let mut night_preview: Option<Value> = None;
    if let Some(d) = latest.as_ref() {
        if d.sleep_seconds.filter(|s| *s != 0).is_some() {
            let start_str = d.sleep_start.map(hhmm).unwrap_or_default();
            let end_str = d.sleep_end.map(hhmm).unwrap_or_default();
            let stage_mins = vec![
                round_int(d.awake_seconds.unwrap_or(0) as f64 / 60.0),
                round_int(d.rem_sleep_seconds.unwrap_or(0) as f64 / 60.0),
                round_int(d.light_sleep_seconds.unwrap_or(0) as f64 / 60.0),
                round_int(d.deep_sleep_seconds.unwrap_or(0) as f64 / 60.0),
            ];
            let mut stages_num: Vec<i64> = Vec::new();
            if let Some(Value::Array(stages)) = d.sleep_stages.as_ref() {
                for s in stages {
                    if let Value::Object(obj) = s {
                        if obj.contains_key("stage") {
                            let code = match obj.get("stage").and_then(|v| v.as_str()) {
                                Some("awake") => 0,
                                Some("rem") => 1,
                                Some("light") => 2,
                                Some("deep") => 3,
                                _ => 2,
                            };
                            stages_num.push(code);
                        }
                    }
                }
            }
            night_preview = Some(json!({
                "date": d.date.strftime("%Y-%m-%d").to_string(),
                "start": start_str,
                "end": end_str,
                "stages": stages_num,
                "stage_minutes": stage_mins,
            }));
        }
    }

    let bars = vec![
        norm_bar(
            "sleep",
            latest
                .as_ref()
                .and_then(|d| d.sleep_score)
                .filter(|v| *v != 0)
                .map(|v| v as f64),
            raw_norms.get("sleep"),
        ),
        norm_bar(
            "hrv",
            latest.as_ref().and_then(|d| d.hrv_avg),
            raw_norms.get("hrv"),
        ),
        norm_bar(
            "rhr",
            latest
                .as_ref()
                .and_then(|d| d.resting_hr)
                .filter(|v| *v != 0)
                .map(|v| v as f64),
            raw_norms.get("rhr"),
        ),
        norm_bar(
            "stress",
            latest
                .as_ref()
                .and_then(|d| d.avg_stress)
                .filter(|v| *v != 0)
                .map(|v| v as f64),
            raw_norms.get("stress"),
        ),
    ];

    let mut days_sorted: Vec<&GarminDaily> = history.iter().collect();
    days_sorted.sort_by_key(|a| a.date);
    let days_items: Vec<Value> = days_sorted
        .iter()
        .map(|d| {
            json!({
                "date": d.date.strftime("%Y-%m-%d").to_string(),
                "sleep": d.sleep_score,
                "hrv": d.hrv_avg,
                "rhr": d.resting_hr,
                "stress": d.avg_stress,
                "steps": d.steps,
                "bb": d.body_battery_high,
                "awake_count": d.awake_count,
            })
        })
        .collect();

    let curves = if let Some(d) = latest.as_ref() {
        garmin_service::intraday_series_map(
            &mut conn,
            d.date,
            Some(&[SERIES_STRESS, SERIES_BODY_BATTERY, SERIES_HEART_RATE]),
        )
        .await
        .map_err(ApiError::from)?
    } else {
        std::collections::BTreeMap::new()
    };
    let points_json = |key: &str| -> Vec<Value> {
        curves
            .get(key)
            .map(|pts: &Vec<IntradayPoint>| {
                pts.iter()
                    .map(|p| json!({"ts": p.ts, "value": p.value}))
                    .collect()
            })
            .unwrap_or_default()
    };
    let intraday = json!({
        "stress": points_json(SERIES_STRESS),
        "body_battery": points_json(SERIES_BODY_BATTERY),
        "heart_rate": points_json(SERIES_HEART_RATE),
    });

    let activity = json!({
        "steps": latest.as_ref().and_then(|d| d.steps),
        "stress": latest.as_ref().and_then(|d| d.avg_stress),
        "intensity_moderate": latest.as_ref().and_then(|d| d.intensity_minutes_moderate),
        "intensity_vigorous": latest.as_ref().and_then(|d| d.intensity_minutes_vigorous),
        "active_calories": latest.as_ref().and_then(|d| d.active_calories),
    });

    let advice = garmin_service::recovery_advice_for(&mut conn, latest.as_ref())
        .await
        .map_err(ApiError::from)?;

    let body = json!({
        "date": date_shown.strftime("%Y-%m-%d").to_string(),
        "today_date": today.strftime("%Y-%m-%d").to_string(),
        "is_today": is_today,
        "is_configured": is_configured,
        "last_sync": last_sync,
        "headline": headline,
        "activity": activity,
        "intraday": intraday,
        "advice": advice,
        "night": night_preview,
        "norms": norms_json,
        "norms_days": norms_days,
        "norms_min_days": norms_min_days,
        "bars": bars,
        "days": days_items,
    });
    Ok(http_util::json_ok(&body))
}

// ── GET /api/v1/recovery/sleep/{on_date} ────────────────────────────────────

async fn read_sleep_night_detail(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(on_date): Path<String>,
) -> Response {
    match read_sleep_night_detail_inner(state, &on_date).await {
        Ok(r) => r,
        Err(ApiError(resp)) => resp,
    }
}

fn points_from_series(
    series: &std::collections::BTreeMap<String, Vec<IntradayPoint>>,
    key: &str,
) -> Vec<Value> {
    series
        .get(key)
        .map(|pts| {
            pts.iter()
                .map(|p| {
                    let mut t_str = p.ts.clone();
                    if t_str.len() >= 16 && t_str.contains('T') {
                        if let Some(slice) = t_str.get(11..16) {
                            t_str = slice.to_string();
                        }
                    }
                    json!({
                        "time": t_str,
                        "value": p.value,
                        "ts": p.ts,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn read_sleep_night_detail_inner(
    state: Arc<AppState>,
    on_date_raw: &str,
) -> ApiResult<Response> {
    let on_date = path_date(on_date_raw, "on_date")?;
    let mut conn = acquire(&state).await?;
    let Some(daily) = garmin_service::get_daily(&mut conn, on_date)
        .await
        .map_err(ApiError::from)?
    else {
        return Err(not_found());
    };
    let today = owner_today(&mut conn).await.map_err(ApiError::from)?;
    let series = garmin_service::intraday_series_map(&mut conn, on_date, Some(SLEEP_SERIES_TYPES))
        .await
        .map_err(ApiError::from)?;
    let (prev_date, next_date) = garmin_service::adjacent_night_dates(&mut conn, on_date)
        .await
        .map_err(ApiError::from)?;

    let mut stages_series: Vec<Value> = Vec::new();
    if let (Some(Value::Array(stages)), Some(base_time)) =
        (daily.sleep_stages.as_ref(), daily.sleep_start)
    {
        for s in stages {
            let Value::Object(obj) = s else { continue };
            let (Some(stage), Some(start_s), Some(end_s)) = (
                obj.get("stage").and_then(Value::as_str),
                obj.get("start").and_then(Value::as_str),
                obj.get("end").and_then(Value::as_str),
            ) else {
                continue;
            };
            let (Some(s_local), Some(e_local)) =
                (parse_iso_any_local(start_s), parse_iso_any_local(end_s))
            else {
                continue;
            };
            let s_min = (s_local.duration_since(base_time).as_secs().div_euclid(60)).max(0);
            let e_min = e_local
                .duration_since(base_time)
                .as_secs()
                .div_euclid(60)
                .max(s_min);
            stages_series.push(json!({
                "stage": stage,
                "start_min": s_min,
                "end_min": e_min,
                "duration_min": e_min - s_min,
            }));
        }
    }

    let stages_minutes = json!({
        "deep": round_int(daily.deep_sleep_seconds.unwrap_or(0) as f64 / 60.0),
        "light": round_int(daily.light_sleep_seconds.unwrap_or(0) as f64 / 60.0),
        "rem": round_int(daily.rem_sleep_seconds.unwrap_or(0) as f64 / 60.0),
        "awake": round_int(daily.awake_seconds.unwrap_or(0) as f64 / 60.0),
    });

    let rhr = daily.avg_sleep_hr.filter(|v| *v != 0).or(daily.resting_hr);
    let spo2_min = daily.spo2_lowest.filter(|v| *v != 0).map(|v| v as f64);
    let breathing_disrupted = daily
        .breathing_disruption
        .as_deref()
        .map(|s| !s.is_empty() && s != "NONE")
        .unwrap_or(false);

    let body = json!({
        "date": daily.date.strftime("%Y-%m-%d").to_string(),
        "today_date": today.strftime("%Y-%m-%d").to_string(),
        "is_today": daily.date == today,
        "score": daily.sleep_score,
        "duration_seconds": daily.sleep_seconds,
        "start_time": daily.sleep_start.map(hhmm),
        "end_time": daily.sleep_end.map(hhmm),
        "rhr": rhr,
        "spo2_min": spo2_min,
        "bb_change": daily.body_battery_change,
        "awake_count": daily.awake_count,
        "restless_moments": daily.restless_moments,
        "sleep_need_minutes": daily.sleep_need_actual,
        "breathing_disrupted": breathing_disrupted,
        "deep_seconds": daily.deep_sleep_seconds,
        "light_seconds": daily.light_sleep_seconds,
        "rem_seconds": daily.rem_sleep_seconds,
        "awake_seconds": daily.awake_seconds,
        "stages_minutes": stages_minutes,
        "stages_series": stages_series,
        "heart_rate": points_from_series(&series, vitals_garmin::models::SERIES_SLEEP_HR),
        "respiration": points_from_series(&series, vitals_garmin::models::SERIES_SLEEP_RESPIRATION),
        "hrv": points_from_series(&series, vitals_garmin::models::SERIES_SLEEP_HRV),
        "movement": points_from_series(&series, vitals_garmin::models::SERIES_SLEEP_MOVEMENT),
        "spo2": points_from_series(&series, vitals_garmin::models::SERIES_SLEEP_SPO2),
        "stress": points_from_series(&series, vitals_garmin::models::SERIES_SLEEP_STRESS),
        "body_battery": points_from_series(&series, vitals_garmin::models::SERIES_SLEEP_BB),
        "prev_date": prev_date.map(|d| d.strftime("%Y-%m-%d").to_string()),
        "next_date": next_date.map(|d| d.strftime("%Y-%m-%d").to_string()),
    });
    Ok(http_util::json_ok(&body))
}

// ── GET /api/v1/recovery/nights ─────────────────────────────────────────────

async fn read_nights_list(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    match read_nights_list_inner(state, &q).await {
        Ok(r) => r,
        Err(ApiError(resp)) => resp,
    }
}

async fn read_nights_list_inner(
    state: Arc<AppState>,
    q: &HashMap<String, String>,
) -> ApiResult<Response> {
    let limit = query_limit(q, 60)?;
    let mut conn = acquire(&state).await?;
    let nights = garmin_service::list_nights(&mut conn, limit)
        .await
        .map_err(ApiError::from)?;
    let items: Vec<Value> = nights
        .iter()
        .map(|n| {
            json!({
                "date": n.date.strftime("%Y-%m-%d").to_string(),
                "score": n.sleep_score,
                "duration_seconds": n.sleep_seconds,
                "start_time": n.sleep_start.map(hhmm),
                "end_time": n.sleep_end.map(hhmm),
                "awake_count": n.awake_count,
                "bb_change": n.body_battery_change,
                "hrv": n.hrv_avg,
                "rhr": n.resting_hr.filter(|v| *v != 0).or(n.avg_sleep_hr),
                "deep_seconds": n.deep_sleep_seconds,
                "rem_seconds": n.rem_sleep_seconds,
                "light_seconds": n.light_sleep_seconds,
                "awake_seconds": n.awake_seconds,
            })
        })
        .collect();
    let anchor = match nights.first() {
        Some(n) => n.date,
        None => owner_today(&mut conn).await.map_err(ApiError::from)?,
    };
    let norms = garmin_service::personal_norms(
        &mut conn,
        anchor,
        garmin_service::NORM_WINDOW_DAYS,
        garmin_service::NORM_MIN_DAYS,
    )
    .await
    .map_err(ApiError::from)?;
    let sleep_norm = norms
        .get("sleep")
        .map(|n| json!({"lo": n.lo, "hi": n.hi}))
        .unwrap_or(Value::Null);
    let total = items.len();
    Ok(http_util::json_ok(&json!({
        "nights": items,
        "total": total,
        "sleep_norm": sleep_norm,
    })))
}

// ── GET /api/v1/recovery/activities ─────────────────────────────────────────

fn zones(raw: Option<&Value>) -> Vec<Value> {
    let Some(Value::Array(items)) = raw else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for z in items {
        let Value::Object(obj) = z else { continue };
        let Some(zone) = obj.get("zone").and_then(Value::as_i64) else {
            continue;
        };
        let secs = obj
            .get("secs")
            .and_then(Value::as_f64)
            .filter(|v| *v != 0.0)
            .unwrap_or(0.0);
        out.push(json!({"zone": zone, "seconds": secs}));
    }
    out
}

fn splits(raw: Option<&Value>) -> Vec<Value> {
    let Some(Value::Array(items)) = raw else {
        return Vec::new();
    };
    if items.len() < 2 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (i, s) in items.iter().enumerate() {
        let Value::Object(obj) = s else { continue };
        let index = obj
            .get("index")
            .and_then(Value::as_i64)
            .unwrap_or((i + 1) as i64);
        let avg_hr = obj.get("avg_hr").and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))
        });
        out.push(json!({
            "index": index,
            "distance_meters": obj.get("distance_m").and_then(Value::as_f64),
            "duration_seconds": obj.get("duration_s").and_then(Value::as_f64),
            "avg_hr": avg_hr,
        }));
    }
    out
}

pub(crate) fn activity_id(a: &GarminActivity) -> String {
    let ext = a.external_id.as_str();
    if !ext.is_empty() {
        ext.to_string()
    } else {
        a.id.to_string()
    }
}

pub(crate) fn activity_item(a: &GarminActivity) -> Value {
    let id = activity_id(a);
    let name = a
        .name
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| a.activity_type.clone().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "Activity".to_string());
    let activity_type = a
        .activity_type
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "other".to_string());
    let start_time = match a.start_time {
        Some(dt) => iso_naive(dt),
        None => a.date.strftime("%Y-%m-%d").to_string(),
    };
    json!({
        "id": id,
        "name": name,
        "activity_type": activity_type,
        "start_time": start_time,
        "duration_seconds": flank_i64_or_zero(a.duration_seconds),
        "distance_meters": a.distance_m,
        "calories": a.calories,
        "avg_hr": a.avg_hr,
        "max_hr": a.max_hr,
        "training_effect_aerobic": a.training_effect_aerobic,
        "training_effect_anaerobic": a.training_effect_anaerobic,
        "elevation_gain_meters": a.elevation_gain_m,
        "avg_power": a.avg_power,
        "hr_zones": zones(a.hr_zone_seconds.as_ref()),
        "splits": splits(a.splits.as_ref()),
    })
}

async fn read_activities_list(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    match read_activities_list_inner(state, &q).await {
        Ok(r) => r,
        Err(ApiError(resp)) => resp,
    }
}

async fn read_activities_list_inner(
    state: Arc<AppState>,
    q: &HashMap<String, String>,
) -> ApiResult<Response> {
    let limit = query_limit(q, 30)?;
    let mut conn = acquire(&state).await?;
    let activities = garmin_service::list_activities(&mut conn, limit)
        .await
        .map_err(ApiError::from)?;
    let items: Vec<Value> = activities.iter().map(activity_item).collect();
    let total = items.len();
    Ok(http_util::json_ok(
        &json!({"activities": items, "total": total}),
    ))
}

// ── POST /api/v1/recovery/sync ──────────────────────────────────────────────

async fn sync_garmin_now(State(state): State<Arc<AppState>>, _auth: Authed) -> Response {
    match sync_garmin_now_inner(state).await {
        Ok(r) => r,
        Err(ApiError(resp)) => resp,
    }
}

async fn sync_garmin_now_inner(state: Arc<AppState>) -> ApiResult<Response> {
    let cfg = state.config();
    let client = GarminClient::from_config(&cfg, Some(state.redis.clone()));
    if !GarminClient::is_configured(&client) {
        return Ok(http_util::json_ok(&json!({
            "ok": false,
            "synced_days": 0,
            "error": "not_configured",
        })));
    }
    let lock = garmin_service::pull_lock(Some(&state.redis)).await;
    if !lock.acquired() {
        return Ok(http_util::json_ok(&json!({
            "ok": false,
            "synced_days": 0,
            "error": garmin_service::SYNC_BUSY,
        })));
    }
    let outcome: ApiResult<SyncSummary> = async {
        // Fetch phase runs before any connection/transaction is acquired.
        let fetched = garmin_service::fetch_sync(&client as &dyn GarminApi, 2, None).await?;
        let mut conn = acquire(&state).await?;
        conn.begin().await.map_err(ApiError::from)?;
        let sync_result =
            garmin_service::ingest_sync(&mut conn, &fetched, &client as &dyn GarminWeightApi).await;
        match sync_result {
            Ok(summary) => {
                conn.commit().await.map_err(ApiError::from)?;
                Ok(summary)
            }
            Err(e) => {
                let _ = conn.rollback().await;
                Err(ApiError::from(e))
            }
        }
    }
    .await;
    lock.release().await;
    let summary = outcome?;
    if let Some(error) = summary.error.clone() {
        return Ok(http_util::json_ok(&json!({
            "ok": false,
            "synced_days": 0,
            "error": error,
        })));
    }
    let epoch = Timestamp::now().as_second();
    state
        .redis
        .set("sync:last_success:garmin", &epoch.to_string())
        .await;
    Ok(http_util::json_ok(&json!({
        "ok": true,
        "synced_days": summary.days,
        "error": Value::Null,
    })))
}

// ── POST /api/v1/recovery/import ────────────────────────────────────────────

fn file_ext(filename: Option<&str>) -> String {
    let name = filename.unwrap_or("");
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    match base.rfind('.') {
        Some(idx) if idx > 0 => base[idx..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

fn import_http_error(status: StatusCode, detail: String) -> ApiError {
    ApiError::from_response(json_response(status, &json!({"detail": detail})))
}

fn invalid_json() -> ApiError {
    ApiError::from_response(json_response(
        StatusCode::BAD_REQUEST,
        &json!({"error": "invalid", "message": "invalid JSON"}),
    ))
}

fn validate_import_extension(filename: Option<&str>) -> ApiResult<()> {
    let ext = file_ext(filename);
    if ext != ".json" {
        let shown = if ext.is_empty() {
            "unknown".to_string()
        } else {
            ext
        };
        return Err(import_http_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("Unsupported file type: {shown}"),
        ));
    }
    Ok(())
}

fn parse_import_bytes(filename: Option<&str>, bytes: &[u8]) -> ApiResult<Value> {
    validate_import_extension(filename)?;
    if bytes.len() > IMPORT_MAX_BYTES {
        return Err(import_http_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "File too large (max 25 MB)".to_string(),
        ));
    }
    serde_json::from_slice::<Value>(bytes).map_err(|_| invalid_json())
}

fn import_too_large() -> ApiError {
    import_http_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "File too large (max 25 MB)".to_string(),
    )
}

fn import_body_error(err: BodyReadError) -> ApiError {
    match err {
        BodyReadError::TooLarge => import_too_large(),
        BodyReadError::Read(_) => import_http_error(
            StatusCode::BAD_REQUEST,
            "There was an error parsing the body".to_string(),
        ),
    }
}

async fn import_garmin_data(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    req: Request,
) -> Response {
    match import_garmin_data_inner(state, req).await {
        Ok(r) => r,
        Err(ApiError(resp)) => resp,
    }
}

async fn import_garmin_data_inner(state: Arc<AppState>, req: Request) -> ApiResult<Response> {
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_multipart = content_type.starts_with("multipart/form-data");
    let max_request = if is_multipart {
        IMPORT_REQUEST_BYTES
    } else {
        IMPORT_MAX_BYTES
    };
    if content_length_exceeds(req.headers(), max_request) {
        return Err(import_too_large());
    }
    let payload: Value = if is_multipart {
        let mut multipart = Multipart::from_request(req, &state).await.map_err(|_| {
            import_http_error(
                StatusCode::BAD_REQUEST,
                "There was an error parsing the body".to_string(),
            )
        })?;
        let mut found: Option<(Option<String>, Bytes)> = None;
        loop {
            match multipart.next_field().await {
                Ok(Some(mut field)) => {
                    if field.name() == Some("file") {
                        let filename = field.file_name().map(|s| s.to_string());
                        validate_import_extension(filename.as_deref())?;
                        let data = read_field_capped(&mut field, IMPORT_MAX_BYTES)
                            .await
                            .map_err(import_body_error)?;
                        found = Some((filename, data));
                        break;
                    } else {
                        let _ = drain_field(&mut field).await;
                    }
                }
                Ok(None) => break,
                Err(err) => return Err(import_body_error(classify_multipart_error(err))),
            }
        }
        match found {
            Some((filename, data)) => parse_import_bytes(filename.as_deref(), &data)?,
            None => return Err(invalid_json()),
        }
    } else {
        let bytes = read_body_capped(req.into_body(), IMPORT_MAX_BYTES)
            .await
            .map_err(import_body_error)?;
        serde_json::from_slice::<Value>(&bytes).map_err(|_| invalid_json())?
    };

    let mut conn = acquire(&state).await?;
    conn.begin().await.map_err(ApiError::from)?;
    let result = match garmin_service::ingest_health_auto_export(&mut conn, &payload).await {
        Ok(result) => result,
        Err(e) => {
            let _ = conn.rollback().await;
            return Err(ApiError::from(e));
        }
    };
    conn.commit().await.map_err(ApiError::from)?;
    let imported_days = result.dates as i64;
    Ok(json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "imported_days": imported_days,
            "imported_dates": [],
            "message": "Imported successfully",
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_iso_any_local_handles_z_offset_space_and_naive() {
        let z = parse_iso_any_local("2026-03-14T23:00:00Z").expect("Z");
        let plus_zero = parse_iso_any_local("2026-03-14T23:00:00+00:00").expect("+00:00");
        let offset_space =
            parse_iso_any_local("2026-03-15 02:00:00.000+03:00").expect("space +03:00");
        assert_eq!(z, plus_zero);
        assert_eq!(z, offset_space);

        // Naive UTC forms (T, space, minutes-only) match the same instant.
        let naive_t = parse_iso_any_local("2026-03-14T23:00:00").expect("naive T");
        let naive_space = parse_iso_any_local("2026-03-14 23:00:00.000").expect("naive space");
        let naive_hm = parse_iso_any_local("2026-03-14T23:00").expect("naive HM");
        assert_eq!(naive_t, z);
        assert_eq!(naive_space, z);
        assert_eq!(naive_hm, z);

        assert!(parse_iso_any_local("not-a-timestamp").is_none());
    }
}
