//! API contract tests for `/api/v1/recovery`, `/api/v1/workouts` and
//! `/api/v1/nutrition` (ported from tests/test_api_garmin.py,
//! tests/test_api_hevy.py, tests/test_api_nutrition.py, tests/test_nutrition_web.py).

use axum::body::Body;
use axum::http::Method;
use axum::Router;
use jiff::civil::{date, datetime, Date, DateTime};
use jiff::ToSpan;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use vitals_core::db::{DbRowHelpers, SqlVal};
use vitals_core::timeutils::today_local;
use vitals_runtime::AppState;
use vitals_web::test_support::{get_authed, post_json_authed, send, session_cookie, test_state};

fn fitness_app(state: Arc<AppState>) -> Router {
    let api = vitals_web::api::garmin::router()
        .merge(vitals_web::api::hevy::router())
        .merge(vitals_web::api::nutrition::router());
    Router::new().nest("/api/v1", api).with_state(state)
}

async fn set_module(state: &AppState, key: &str, enabled: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    vitals_settings::modules_service::set_module_enabled(
        &mut conn,
        Some(&state.redis),
        key,
        enabled,
    )
    .await
    .expect("set module");
    conn.commit().await.expect("commit");
}

fn keys(v: &Value) -> BTreeSet<String> {
    v.as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

async fn insert_daily(state: &AppState, day: Date, extra: Value) {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    let cols = extra.as_object().cloned().unwrap_or_default();
    let sql = "INSERT INTO garmin_daily (date, domain, source, sleep_score, sleep_seconds, hrv_avg, resting_hr, \
         body_battery_low, body_battery_high, avg_stress, steps, awake_seconds, rem_sleep_seconds, \
         light_sleep_seconds, deep_sleep_seconds, sleep_start, sleep_end, sleep_need_actual, \
         breathing_disruption, sleep_stages, breathing_events, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)";
    let params: Vec<SqlVal> = vec![
        day.into(),
        "garmin".into(),
        "garmin_api".into(),
        cols.get("sleep_score")
            .and_then(Value::as_i64)
            .map(SqlVal::Int)
            .unwrap_or(SqlVal::NullInt),
        cols.get("sleep_seconds")
            .and_then(Value::as_i64)
            .map(SqlVal::Int)
            .unwrap_or(SqlVal::NullInt),
        cols.get("hrv_avg")
            .and_then(Value::as_f64)
            .map(SqlVal::Float)
            .unwrap_or(SqlVal::NullFloat),
        cols.get("resting_hr")
            .and_then(Value::as_i64)
            .map(SqlVal::Int)
            .unwrap_or(SqlVal::NullInt),
        cols.get("body_battery_low")
            .and_then(Value::as_i64)
            .map(SqlVal::Int)
            .unwrap_or(SqlVal::NullInt),
        cols.get("body_battery_high")
            .and_then(Value::as_i64)
            .map(SqlVal::Int)
            .unwrap_or(SqlVal::NullInt),
        cols.get("avg_stress")
            .and_then(Value::as_i64)
            .map(SqlVal::Int)
            .unwrap_or(SqlVal::NullInt),
        cols.get("steps")
            .and_then(Value::as_i64)
            .map(SqlVal::Int)
            .unwrap_or(SqlVal::NullInt),
        cols.get("awake_seconds")
            .and_then(Value::as_i64)
            .map(SqlVal::Int)
            .unwrap_or(SqlVal::NullInt),
        cols.get("rem_sleep_seconds")
            .and_then(Value::as_i64)
            .map(SqlVal::Int)
            .unwrap_or(SqlVal::NullInt),
        cols.get("light_sleep_seconds")
            .and_then(Value::as_i64)
            .map(SqlVal::Int)
            .unwrap_or(SqlVal::NullInt),
        cols.get("deep_sleep_seconds")
            .and_then(Value::as_i64)
            .map(SqlVal::Int)
            .unwrap_or(SqlVal::NullInt),
        cols.get("sleep_start")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::strptime("%Y-%m-%d %H:%M:%S", s).ok())
            .map(SqlVal::DateTime)
            .unwrap_or(SqlVal::NullDateTime),
        cols.get("sleep_end")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::strptime("%Y-%m-%d %H:%M:%S", s).ok())
            .map(SqlVal::DateTime)
            .unwrap_or(SqlVal::NullDateTime),
        cols.get("sleep_need_actual")
            .and_then(Value::as_i64)
            .map(SqlVal::Int)
            .unwrap_or(SqlVal::NullInt),
        cols.get("breathing_disruption")
            .and_then(Value::as_str)
            .map(|s| SqlVal::Text(s.to_string()))
            .unwrap_or(SqlVal::NullText),
        cols.get("sleep_stages")
            .cloned()
            .map(SqlVal::Json)
            .unwrap_or(SqlVal::NullJson),
        cols.get("breathing_events")
            .cloned()
            .map(SqlVal::Json)
            .unwrap_or(SqlVal::NullJson),
        SqlVal::DateTime(day.at(0, 0, 0, 0)),
        SqlVal::DateTime(day.at(0, 0, 0, 0)),
    ];
    conn.execute(sql, params).await.expect("insert daily");
    conn.commit().await.expect("commit");
}

async fn insert_intraday(state: &AppState, day: Date, series: &str, ts: DateTime, value: f64) {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    conn.execute(
        "INSERT INTO garmin_intraday (series_type, ts, value, date, domain, source, created_at, updated_at) \
         VALUES (?,?,?,?,?,?,?,?)",
        vec![
            series.into(),
            SqlVal::DateTime(ts),
            SqlVal::Float(value),
            day.into(),
            "garmin".into(),
            "garmin_api".into(),
            SqlVal::DateTime(ts),
            SqlVal::DateTime(ts),
        ],
    )
    .await
    .expect("insert intraday");
    conn.commit().await.expect("commit");
}

#[tokio::test]
async fn recovery_routes_require_auth() {
    let state = test_state().await;
    let app = fitness_app(state);
    for (method, path) in [
        (Method::GET, "/api/v1/recovery"),
        (Method::GET, "/api/v1/recovery/sleep/2026-01-01"),
        (Method::GET, "/api/v1/recovery/nights"),
        (Method::GET, "/api/v1/recovery/activities"),
        (Method::POST, "/api/v1/recovery/sync"),
        (Method::POST, "/api/v1/recovery/import"),
        (Method::GET, "/api/v1/workouts"),
        (Method::POST, "/api/v1/workouts/sync"),
        (Method::GET, "/api/v1/nutrition"),
        (Method::POST, "/api/v1/nutrition/meals"),
    ] {
        let (status, _, bytes) = send(&app, method, path, None, &[]).await;
        assert_eq!(status, 401, "{path}");
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(body, json!({"error": "unauthenticated"}));
    }
}

#[tokio::test]
async fn recovery_empty_overview() {
    let state = test_state().await;
    let app = fitness_app(state.clone());
    let (status, data) = get_authed(&app, &state, "/api/v1/recovery").await;
    assert_eq!(status, 200);
    assert_eq!(
        keys(&data),
        [
            "date",
            "today_date",
            "is_today",
            "is_configured",
            "last_sync",
            "headline",
            "activity",
            "intraday",
            "advice",
            "night",
            "norms",
            "norms_days",
            "norms_min_days",
            "bars",
            "days",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<BTreeSet<_>>()
    );
    assert_eq!(data["intraday"]["stress"], json!([]));
    assert_eq!(data["intraday"]["body_battery"], json!([]));
    assert_eq!(data["intraday"]["heart_rate"], json!([]));
    assert!(data["advice"].is_null());
    assert!(data["headline"]["sleep_score"].is_null());
    assert!(data["night"].is_null());
    assert_eq!(data["days"], json!([]));
    assert_eq!(data["bars"].as_array().map(|a| a.len()), Some(4));
    assert_eq!(data["norms_min_days"], 14);
}

#[tokio::test]
async fn recovery_overview_with_data_and_curves() {
    let state = test_state().await;
    let today = today_local();
    insert_daily(
        &state,
        today,
        json!({
            "sleep_score": 85,
            "sleep_seconds": 7 * 3600,
            "hrv_avg": 55.0,
            "resting_hr": 52,
            "body_battery_low": 25,
            "body_battery_high": 90,
            "avg_stress": 22,
            "steps": 10500,
            "awake_seconds": 1800,
            "rem_sleep_seconds": 5400,
            "light_sleep_seconds": 12600,
            "deep_sleep_seconds": 5400,
            "sleep_start": format!("{} 23:00:00", today - 1.days()),
            "sleep_end": format!("{} 06:30:00", today),
        }),
    )
    .await;
    insert_intraday(&state, today, "stress", today.at(9, 0, 0, 0), 25.0).await;
    insert_intraday(&state, today, "sleep_hr", today.at(2, 0, 0, 0), 50.0).await;
    state
        .redis
        .set("sync:last_success:garmin", "1790000000")
        .await;
    let app = fitness_app(state.clone());
    let (status, data) = get_authed(&app, &state, "/api/v1/recovery").await;
    assert_eq!(status, 200);
    assert_eq!(data["headline"]["sleep_score"], 85);
    assert_eq!(data["headline"]["sleep_minutes"], 420);
    assert_eq!(data["headline"]["hrv"], 55.0);
    assert_eq!(data["headline"]["rhr"], 52);
    assert_eq!(data["headline"]["body_battery_from"], 25);
    assert_eq!(data["headline"]["body_battery_to"], 90);
    assert_eq!(data["night"]["start"], "23:00");
    assert_eq!(data["night"]["end"], "06:30");
    assert_eq!(data["days"].as_array().map(|a| a.len()), Some(1));
    assert_eq!(data["days"][0]["sleep"], 85);
    assert_eq!(data["intraday"]["stress"][0]["value"], 25.0);
    assert!(data["intraday"]["heart_rate"]
        .as_array()
        .unwrap()
        .is_empty());
    let last_sync = data["last_sync"].as_str().expect("last_sync");
    assert!(last_sync.contains('T'));
    assert_eq!(last_sync.len(), 16);
}

#[tokio::test]
async fn sleep_night_detail_and_not_found() {
    let state = test_state().await;
    let app = fitness_app(state.clone());
    let (status, body) = get_authed(&app, &state, "/api/v1/recovery/sleep/2020-01-01").await;
    assert_eq!(status, 404);
    assert_eq!(body, json!({"error": "not_found"}));

    let day = date(2026, 3, 15);
    insert_daily(
        &state,
        day,
        json!({
            "sleep_score": 80,
            "sleep_seconds": 8 * 3600,
            "resting_hr": 50,
            "sleep_start": "2026-03-14 23:00:00",
            "sleep_end": "2026-03-15 07:00:00",
            "deep_sleep_seconds": 120 * 60,
            "light_sleep_seconds": 240 * 60,
            "rem_sleep_seconds": 100 * 60,
            "awake_seconds": 20 * 60,
            "sleep_stages": [
                {"stage": "light", "start": "2026-03-14T23:00:00Z", "end": "2026-03-15T01:00:00Z"},
                {"stage": "deep", "start": "2026-03-15T01:00:00Z", "end": "2026-03-15T03:00:00Z"}
            ],
        }),
    )
    .await;
    insert_intraday(
        &state,
        day,
        "sleep_hr",
        datetime(2026, 3, 14, 23, 30, 0, 0),
        52.0,
    )
    .await;
    insert_intraday(
        &state,
        day,
        "sleep_hrv",
        datetime(2026, 3, 14, 23, 30, 0, 0),
        58.0,
    )
    .await;
    let (status, body) = get_authed(&app, &state, "/api/v1/recovery/sleep/2026-03-15").await;
    assert_eq!(status, 200);
    assert_eq!(body["score"], 80);
    assert_eq!(body["stages_minutes"]["deep"], 120);
    assert_eq!(body["stages_minutes"]["light"], 240);
    assert_eq!(body["stages_series"].as_array().map(|a| a.len()), Some(2));
    assert_eq!(body["heart_rate"][0]["value"], 52.0);
    assert_eq!(body["hrv"][0]["value"], 58.0);
    assert_eq!(body["heart_rate"][0]["time"], "23:30");
    assert_eq!(body["heart_rate"][0]["ts"], "2026-03-14T23:30:00");
    assert!(body["prev_date"].is_null());
    assert!(body["next_date"].is_null());
}

#[tokio::test]
async fn nights_and_activities_lists() {
    let state = test_state().await;
    insert_daily(
        &state,
        date(2026, 4, 3),
        json!({
            "sleep_score": 77,
            "sleep_seconds": 7 * 3600,
            "sleep_start": "2026-04-02 23:10:00",
            "sleep_end": "2026-04-03 06:40:00",
        }),
    )
    .await;
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    conn.execute(
        "UPDATE garmin_daily SET awake_count = ?, body_battery_change = ? WHERE date = ?",
        vec![2.into(), 48.into(), date(2026, 4, 3).into()],
    )
    .await
    .expect("update night");
    conn.execute(
        "INSERT INTO garmin_activities (external_id, activity_type, name, start_time, duration_seconds, \
         training_effect_aerobic, training_effect_anaerobic, elevation_gain_m, avg_power, hr_zone_seconds, \
         splits, distance_m, calories, avg_hr, max_hr, date, domain, source, created_at, updated_at) \
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        vec![
            "run-1".into(),
            "running".into(),
            "Morning run".into(),
            SqlVal::DateTime(datetime(2026, 4, 3, 7, 0, 0, 0)),
            1800.into(),
            SqlVal::Float(3.2),
            SqlVal::Float(1.1),
            SqlVal::Float(42.0),
            250.into(),
            SqlVal::Json(json!([{"zone": 1, "secs": 120.0, "low_hr": null}, {"zone": 2, "secs": 900.0, "low_hr": null}])),
            SqlVal::Json(json!([
                {"index": 1, "distance_m": 1000.0, "duration_s": 300.0, "avg_hr": 140},
                {"index": 2, "distance_m": 1000.0, "duration_s": 290.0, "avg_hr": 150}
            ])),
            SqlVal::Float(5000.0),
            350.into(),
            145.into(),
            168.into(),
            date(2026, 4, 3).into(),
            "garmin".into(),
            "garmin_api".into(),
            SqlVal::DateTime(datetime(2026, 4, 3, 7, 0, 0, 0)),
            SqlVal::DateTime(datetime(2026, 4, 3, 7, 0, 0, 0)),
        ],
    )
    .await
    .expect("insert activity");
    conn.execute(
        "INSERT INTO garmin_activities (external_id, activity_type, start_time, duration_seconds, splits, date, domain, source, created_at, updated_at) \
         VALUES (?,?,?,?,?,?,?,?,?,?)",
        vec![
            "lift-1".into(),
            "strength_training".into(),
            SqlVal::DateTime(datetime(2026, 4, 2, 18, 0, 0, 0)),
            3600.into(),
            SqlVal::Json(json!([{"index": 1, "distance_m": null, "duration_s": 3600.0, "avg_hr": 110}])),
            date(2026, 4, 2).into(),
            "garmin".into(),
            "garmin_api".into(),
            SqlVal::DateTime(datetime(2026, 4, 2, 18, 0, 0, 0)),
            SqlVal::DateTime(datetime(2026, 4, 2, 18, 0, 0, 0)),
        ],
    )
    .await
    .expect("insert activity 2");
    conn.commit().await.expect("commit");
    drop(conn);

    let app = fitness_app(state.clone());
    let (status, nights) = get_authed(&app, &state, "/api/v1/recovery/nights").await;
    assert_eq!(status, 200);
    assert_eq!(nights["total"], 1);
    assert!(nights["sleep_norm"].is_null());
    let night = &nights["nights"][0];
    assert_eq!(night["start_time"], "23:10");
    assert_eq!(night["end_time"], "06:40");
    assert_eq!(night["awake_count"], 2);
    assert_eq!(night["bb_change"], 48);

    let (status, acts) = get_authed(&app, &state, "/api/v1/recovery/activities").await;
    assert_eq!(status, 200);
    assert_eq!(acts["total"], 2);
    let items: Vec<&Value> = acts["activities"].as_array().unwrap().iter().collect();
    let run = items
        .iter()
        .find(|a| a["id"] == "run-1")
        .copied()
        .expect("run");
    assert_eq!(run["name"], "Morning run");
    assert_eq!(run["duration_seconds"], 1800);
    assert_eq!(run["training_effect_aerobic"], 3.2);
    assert_eq!(run["elevation_gain_meters"], 42.0);
    assert_eq!(run["avg_power"], 250);
    assert_eq!(
        run["hr_zones"],
        json!([{"zone": 1, "seconds": 120.0}, {"zone": 2, "seconds": 900.0}])
    );
    assert_eq!(
        run["splits"][0],
        json!({"index": 1, "distance_meters": 1000.0, "duration_seconds": 300.0, "avg_hr": 140})
    );
    let lift = items
        .iter()
        .find(|a| a["id"] == "lift-1")
        .copied()
        .expect("lift");
    assert_eq!(lift["name"], "strength_training");
    assert_eq!(lift["splits"], json!([]));
    assert_eq!(lift["hr_zones"], json!([]));
}

#[tokio::test]
async fn garmin_sync_unconfigured_and_import() {
    let state = test_state().await;
    let app = fitness_app(state.clone());

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/recovery/sync",
        &json!({}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        json!({"ok": false, "synced_days": 0, "error": "not_configured"})
    );

    let export = json!({
        "data": {"metrics": [
            {"name": "step_count", "data": [
                {"date": "2026-03-14 00:00:00 +0000", "qty": 9100},
                {"date": "2026-03-15 00:00:00 +0000", "qty": 7400}
            ]},
            {"name": "resting_heart_rate", "data": [{"date": "2026-03-14 00:00:00 +0000", "qty": 52}]}
        ]}
    });
    let cookie = session_cookie(&state);
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/recovery/import",
        Some(Body::from(export.to_string())),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", "application/json"),
        ],
    )
    .await;
    assert_eq!(status, 200);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["imported_days"], 2);
    assert_eq!(body["imported_dates"], json!([]));
    assert_eq!(body["message"], "Imported successfully");

    let mut conn = state.db.acquire().await.expect("conn");
    let rows = conn
        .query_all("SELECT date, steps FROM garmin_daily ORDER BY date", vec![])
        .await
        .expect("rows");
    let got: Vec<(String, Option<i64>)> = rows
        .iter()
        .map(|r| {
            (
                r.date("date").unwrap().strftime("%Y-%m-%d").to_string(),
                r.opt_int("steps"),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            ("2026-03-14".to_string(), Some(9100)),
            ("2026-03-15".to_string(), Some(7400))
        ]
    );
    drop(conn);

    let bad = send(
        &app,
        Method::POST,
        "/api/v1/recovery/import",
        Some(Body::from("not json")),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", "application/json"),
        ],
    )
    .await;
    assert_eq!(bad.0, 400);
    let bad_body: Value = serde_json::from_slice(&bad.2).unwrap();
    assert_eq!(
        bad_body,
        json!({"error": "invalid", "message": "invalid JSON"})
    );

    // Multipart upload with a JSON file.
    let boundary = "----vitals-test-boundary";
    let file_json = json!({"data": {"metrics": []}}).to_string();
    let multipart = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"export.json\"\r\nContent-Type: application/json\r\n\r\n{file_json}\r\n--{boundary}--\r\n"
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/recovery/import",
        Some(Body::from(multipart.clone())),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", content_type.as_str()),
        ],
    )
    .await;
    assert_eq!(status, 200);
    let mp_body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(mp_body["ok"], true);

    let bad_name = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"export.txt\"\r\nContent-Type: text/plain\r\n\r\nhello\r\n--{boundary}--\r\n"
    );
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/recovery/import",
        Some(Body::from(bad_name)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", content_type.as_str()),
        ],
    )
    .await;
    assert_eq!(status, 415);
    let err: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(err, json!({"detail": "Unsupported file type: .txt"}));
}

async fn seed_workout(state: &AppState, today: Date) {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    let wid = conn
        .insert(
            "INSERT INTO hevy_workouts (external_id, title, program, duration_seconds, start_time, date, domain, source, created_at, updated_at) \
             VALUES (?,?,?,?,?,?,?,?,?,?) RETURNING id",
            vec![
                "hevy_12345".into(),
                "Push Day A".into(),
                "A".into(),
                3600.into(),
                SqlVal::DateTime(today.at(18, 0, 0, 0)),
                today.into(),
                "workouts".into(),
                "hevy_api".into(),
                SqlVal::DateTime(today.at(19, 0, 0, 0)),
                SqlVal::DateTime(today.at(19, 0, 0, 0)),
            ],
        )
        .await
        .expect("insert workout");
    let eid = conn
        .insert(
            "INSERT INTO hevy_exercises (workout_id, exercise_index, title, exercise_template_id, notes, created_at, updated_at) \
             VALUES (?,?,?,?,?,?,?) RETURNING id",
            vec![
                wid.into(),
                0.into(),
                "Bench Press".into(),
                "template_bench_press".into(),
                "Felt good, solid form".into(),
                SqlVal::DateTime(today.at(19, 0, 0, 0)),
                SqlVal::DateTime(today.at(19, 0, 0, 0)),
            ],
        )
        .await
        .expect("insert exercise");
    for (idx, set_type, weight, reps, rpe) in
        [(0, "warmup", 60.0, 10, 6.0), (1, "normal", 90.0, 8, 8.5)]
    {
        conn.execute(
            "INSERT INTO hevy_sets (exercise_id, set_index, set_type, weight_kg, reps, rpe, created_at, updated_at) \
             VALUES (?,?,?,?,?,?,?,?)",
            vec![
                eid.into(),
                idx.into(),
                set_type.into(),
                SqlVal::Float(weight),
                reps.into(),
                SqlVal::Float(rpe),
                SqlVal::DateTime(today.at(19, 0, 0, 0)),
                SqlVal::DateTime(today.at(19, 0, 0, 0)),
            ],
        )
        .await
        .expect("insert set");
    }
    conn.commit().await.expect("commit");
}

#[tokio::test]
async fn workouts_module_gate_view_and_sync() {
    let state = test_state().await;
    let app = fitness_app(state.clone());
    set_module(&state, "hevy", false).await;
    let (status, body) = get_authed(&app, &state, "/api/v1/workouts").await;
    assert_eq!(status, 404);
    assert_eq!(body, json!({"error": "module_disabled"}));

    set_module(&state, "hevy", true).await;
    let (status, data) = get_authed(&app, &state, "/api/v1/workouts").await;
    assert_eq!(status, 200);
    assert_eq!(
        keys(&data),
        [
            "workout_count",
            "last_workout_date",
            "days_since_last_workout",
            "exercise_count",
            "is_configured",
            "last_sync",
            "workouts",
            "catalog",
            "activities",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<BTreeSet<_>>()
    );
    assert_eq!(data["workout_count"], 0);
    assert!(data["days_since_last_workout"].is_null());
    assert_eq!(data["workouts"], json!([]));
    assert_eq!(data["catalog"], json!([]));
    assert_eq!(data["activities"], json!([]));

    let today = today_local();
    seed_workout(&state, today).await;
    let (status, data) = get_authed(&app, &state, "/api/v1/workouts").await;
    assert_eq!(status, 200);
    assert_eq!(data["workout_count"], 1);
    assert_eq!(
        data["last_workout_date"],
        today.strftime("%Y-%m-%d").to_string()
    );
    let w = &data["workouts"][0];
    assert_eq!(w["id"], "hevy_12345");
    assert_eq!(w["title"], "Push Day A");
    assert_eq!(w["program"], "A");
    assert_eq!(w["duration_min"], 60);
    assert_eq!(w["working_sets"], 1);
    let ex = &w["exercises"][0];
    assert_eq!(ex["title"], "Bench Press");
    assert_eq!(ex["exercise_template_id"], "template_bench_press");
    assert_eq!(ex["sets"].as_array().map(|a| a.len()), Some(2));
    assert_eq!(ex["sets"][0]["set_type"], "warmup");
    assert_eq!(ex["sets"][1]["weight_kg"], 90.0);
    let cat = &data["catalog"][0];
    assert_eq!(cat["title"], "Bench Press");
    assert_eq!(cat["sessions_count"], 1);
    assert_eq!(cat["working_weight_series"][0]["weight_kg"], 90.0);

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/workouts/sync",
        &json!({}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        json!({"ok": false, "synced": 0, "deleted": 0, "error": "not_configured"})
    );
}

#[tokio::test]
async fn workouts_dedupes_exercise_titles_merges_strength_and_keeps_other_activities() {
    let state = test_state().await;
    let app = fitness_app(state.clone());
    set_module(&state, "hevy", true).await;

    let today = today_local();
    let older = today - 20.days();
    let newer = today - 16.days();
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");

    // Same exercise_template_id recorded under different language titles; latest wins.
    let w_old = conn
        .insert(
            "INSERT INTO hevy_workouts (external_id, title, duration_seconds, start_time, date, domain, source, created_at, updated_at) \
             VALUES (?,?,?,?,?,?,?,?,?) RETURNING id",
            vec![
                "hevy_old".into(),
                "Upper A".into(),
                3600.into(),
                SqlVal::DateTime(older.at(18, 0, 0, 0)),
                older.into(),
                "workouts".into(),
                "hevy_api".into(),
                SqlVal::DateTime(older.at(19, 0, 0, 0)),
                SqlVal::DateTime(older.at(19, 0, 0, 0)),
            ],
        )
        .await
        .expect("insert older workout");
    conn.execute(
        "INSERT INTO hevy_exercises (workout_id, exercise_index, title, exercise_template_id, created_at, updated_at) \
         VALUES (?,?,?,?,?,?)",
        vec![
            w_old.into(),
            0.into(),
            "Жим лёжа".into(),
            "tpl_bench".into(),
            SqlVal::DateTime(older.at(19, 0, 0, 0)),
            SqlVal::DateTime(older.at(19, 0, 0, 0)),
        ],
    )
    .await
    .expect("insert older exercise");

    let w_new = conn
        .insert(
            "INSERT INTO hevy_workouts (external_id, title, duration_seconds, start_time, date, domain, source, created_at, updated_at) \
             VALUES (?,?,?,?,?,?,?,?,?) RETURNING id",
            vec![
                "hevy_new".into(),
                "Upper B".into(),
                3600.into(),
                SqlVal::DateTime(newer.at(18, 0, 0, 0)),
                newer.into(),
                "workouts".into(),
                "hevy_api".into(),
                SqlVal::DateTime(newer.at(19, 0, 0, 0)),
                SqlVal::DateTime(newer.at(19, 0, 0, 0)),
            ],
        )
        .await
        .expect("insert newer workout");
    let e_new = conn
        .insert(
            "INSERT INTO hevy_exercises (workout_id, exercise_index, title, exercise_template_id, created_at, updated_at) \
             VALUES (?,?,?,?,?,?) RETURNING id",
            vec![
                w_new.into(),
                0.into(),
                "Bench Press (Barbell)".into(),
                "tpl_bench".into(),
                SqlVal::DateTime(newer.at(19, 0, 0, 0)),
                SqlVal::DateTime(newer.at(19, 0, 0, 0)),
            ],
        )
        .await
        .expect("insert newer exercise");
    conn.execute(
        "INSERT INTO hevy_sets (exercise_id, set_index, set_type, weight_kg, reps, rpe, created_at, updated_at) \
         VALUES (?,?,?,?,?,?,?,?)",
        vec![
            e_new.into(),
            0.into(),
            "normal".into(),
            SqlVal::Float(85.0),
            8.into(),
            SqlVal::Float(8.0),
            SqlVal::DateTime(newer.at(19, 0, 0, 0)),
            SqlVal::DateTime(newer.at(19, 0, 0, 0)),
        ],
    )
    .await
    .expect("insert set");

    // Overlapping Garmin strength activity -> merges into hevy_new.
    conn.execute(
        "INSERT INTO garmin_activities (external_id, activity_type, name, start_time, duration_seconds, \
         calories, avg_hr, max_hr, date, domain, source, created_at, updated_at) \
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
        vec![
            "garmin_strength_1".into(),
            "strength_training".into(),
            "Strength".into(),
            SqlVal::DateTime(newer.at(18, 5, 0, 0)),
            3300.into(),
            310.into(),
            118.into(),
            149.into(),
            newer.into(),
            "garmin".into(),
            "garmin_api".into(),
            SqlVal::DateTime(newer.at(19, 0, 0, 0)),
            SqlVal::DateTime(newer.at(19, 0, 0, 0)),
        ],
    )
    .await
    .expect("insert strength activity");

    // Non-overlapping Garmin run -> stays in activities with full details.
    conn.execute(
        "INSERT INTO garmin_activities (external_id, activity_type, name, start_time, duration_seconds, \
         distance_m, calories, avg_hr, max_hr, elevation_gain_m, date, domain, source, created_at, updated_at) \
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        vec![
            "garmin_run_1".into(),
            "running".into(),
            "Easy run".into(),
            SqlVal::DateTime(newer.at(8, 0, 0, 0)),
            1800.into(),
            SqlVal::Float(4200.0),
            295.into(),
            142.into(),
            162.into(),
            SqlVal::Float(24.0),
            newer.into(),
            "garmin".into(),
            "garmin_api".into(),
            SqlVal::DateTime(newer.at(8, 30, 0, 0)),
            SqlVal::DateTime(newer.at(8, 30, 0, 0)),
        ],
    )
    .await
    .expect("insert run activity");

    conn.commit().await.expect("commit");
    drop(conn);

    let (status, data) = get_authed(&app, &state, "/api/v1/workouts").await;
    assert_eq!(status, 200);
    assert_eq!(data["days_since_last_workout"], 16);

    // Duplicate template ID collapsed to one row with latest workout's title.
    assert_eq!(data["exercise_count"], 1);
    let catalog = data["catalog"].as_array().expect("catalog array");
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0]["exercise_template_id"], "tpl_bench");
    assert_eq!(catalog[0]["title"], "Bench Press (Barbell)");
    assert_eq!(catalog[0]["sessions_count"], 2);

    // Matched workout carries HR + calories + garmin_activity_id.
    let workouts = data["workouts"].as_array().expect("workouts array");
    let matched = workouts
        .iter()
        .find(|w| w["id"] == "hevy_new")
        .expect("hevy_new");
    assert_eq!(matched["avg_hr"], 118);
    assert_eq!(matched["max_hr"], 149);
    assert_eq!(matched["calories"], 310);
    assert_eq!(matched["garmin_activity_id"], "garmin_strength_1");

    let unmatched_w = workouts
        .iter()
        .find(|w| w["id"] == "hevy_old")
        .expect("hevy_old");
    assert!(unmatched_w["avg_hr"].is_null());
    assert!(unmatched_w["calories"].is_null());
    assert!(unmatched_w["garmin_activity_id"].is_null());

    // Only the unmatched run remains in activities with full details.
    let activities = data["activities"].as_array().expect("activities array");
    assert_eq!(activities.len(), 1);
    assert_eq!(activities[0]["id"], "garmin_run_1");
    assert_eq!(activities[0]["activity_type"], "running");
    assert_eq!(activities[0]["distance_meters"], 4200.0);
    assert_eq!(activities[0]["elevation_gain_meters"], 24.0);
    assert_eq!(activities[0]["avg_hr"], 142);
}

#[tokio::test]
async fn nutrition_routes_view_crud_and_gate() {
    let state = test_state().await;
    let app = fitness_app(state.clone());
    set_module(&state, "nutrition", false).await;
    let (status, body) = get_authed(&app, &state, "/api/v1/nutrition").await;
    assert_eq!(status, 404);
    assert_eq!(body, json!({"error": "module_disabled"}));
    set_module(&state, "nutrition", true).await;

    let (status, data) = get_authed(&app, &state, "/api/v1/nutrition").await;
    assert_eq!(status, 200);
    assert_eq!(
        keys(&data),
        [
            "date",
            "today_date",
            "is_today",
            "prev_date",
            "next_date",
            "totals",
            "goals",
            "calories_pct",
            "protein_pct",
            "macro_split",
            "meals",
            "recent_days",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<BTreeSet<_>>()
    );
    assert_eq!(data["totals"]["calories"], 0.0);
    assert_eq!(data["meals"], json!([]));
    assert!(data["goals"]["calories_max"].as_f64().unwrap() > 0.0);

    let today = today_local().strftime("%Y-%m-%d").to_string();
    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/nutrition/meals",
        &json!({
            "date": today,
            "time": "12:30",
            "name": "Chicken Breast with Rice",
            "calories": 650.0,
            "protein_g": 55.0,
            "fat_g": 12.0,
            "carbs_g": 75.0,
            "note": "Post-workout meal"
        }),
    )
    .await;
    assert_eq!(status, 201);
    let meal_id = created["id"].as_i64().expect("meal id");

    let (status, data) = get_authed(&app, &state, &format!("/api/v1/nutrition?date={today}")).await;
    assert_eq!(status, 200);
    assert_eq!(data["totals"]["calories"], 650.0);
    assert_eq!(data["totals"]["protein_g"], 55.0);
    assert_eq!(data["meals"][0]["name"], "Chicken Breast with Rice");
    assert_eq!(data["meals"][0]["time"], "12:30");
    assert!(data["calories_pct"].as_f64().unwrap() > 0.0);

    let (status, patched) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("/api/v1/nutrition/meals/{meal_id}"),
        &json!({"calories": 700.0, "carbs_g": 85.0, "note": "Extra portion of rice"}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(patched["id"], meal_id);

    let (status, data) = get_authed(&app, &state, &format!("/api/v1/nutrition?date={today}")).await;
    assert_eq!(status, 200);
    assert_eq!(data["totals"]["calories"], 700.0);
    assert_eq!(data["meals"][0]["note"], "Extra portion of rice");

    // Explicit null clears a macro, omitted fields are preserved.
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("/api/v1/nutrition/meals/{meal_id}"),
        &json!({"note": null}),
    )
    .await;
    assert_eq!(status, 200);
    let (_, data) = get_authed(&app, &state, &format!("/api/v1/nutrition?date={today}")).await;
    assert!(data["meals"][0]["note"].is_null());
    assert_eq!(data["totals"]["calories"], 700.0);

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        "/api/v1/nutrition/meals/999999",
        &json!({"calories": 100}),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(body, json!({"error": "not_found"}));

    let cookie = session_cookie(&state);
    let (status, _, bytes) = send(
        &app,
        Method::DELETE,
        &format!("/api/v1/nutrition/meals/{meal_id}"),
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, 204);
    assert!(bytes.is_empty());
    let (status, _, bytes) = send(
        &app,
        Method::DELETE,
        &format!("/api/v1/nutrition/meals/{meal_id}"),
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, 404);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body, json!({"error": "not_found"}));

    let (status, data) = get_authed(&app, &state, &format!("/api/v1/nutrition?date={today}")).await;
    assert_eq!(status, 200);
    assert_eq!(data["totals"]["calories"], 0.0);
    assert_eq!(data["meals"], json!([]));

    let (status, _) = get_authed(&app, &state, "/api/v1/nutrition?date=not-a-date").await;
    assert_eq!(status, 422);

    // Invalid time string is rejected with 422 instead of silently dropped.
    let day = (today_local() - 3.days()).strftime("%Y-%m-%d").to_string();
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/nutrition/meals",
        &json!({"date": day, "name": "Buckwheat", "time": "nope", "calories": 420}),
    )
    .await;
    assert_eq!(status, 422);
    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/nutrition/meals",
        &json!({"date": day, "name": "Buckwheat", "calories": 420}),
    )
    .await;
    assert_eq!(status, 201);
    assert!(created["id"].as_i64().is_some());
    let (_, data) = get_authed(&app, &state, &format!("/api/v1/nutrition?date={day}")).await;
    assert_eq!(data["meals"][0]["name"], "Buckwheat");
    assert!(data["meals"][0]["time"].is_null());
    assert_eq!(data["is_today"], false);
    let logged = data["recent_days"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["date"] == day.as_str())
        .expect("recent day");
    assert_eq!(logged["calories"], 420.0);
    assert_eq!(logged["meal_count"], 1);
}

#[tokio::test]
async fn garmin_import_accepts_over_2mb_and_rejects_oversize_requests() {
    let state = test_state().await;
    let app = fitness_app(state.clone());
    let cookie = session_cookie(&state);

    let mut export = json!({
        "data": {"metrics": [
            {"name": "step_count", "data": [
                {"date": "2026-03-14 00:00:00 +0000", "qty": 4321}
            ]}
        ]}
    });
    export["pad"] = json!("x".repeat(2 * 1024 * 1024 + 100));
    let raw_body = export.to_string();
    assert!(raw_body.len() > 2 * 1024 * 1024);
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/recovery/import",
        Some(Body::from(raw_body)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", "application/json"),
        ],
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["imported_days"], 1);

    // Multipart upload over axum's default 2 MB body limit still succeeds.
    let boundary = "----vitals-big-import";
    let file_json = json!({
        "data": {"metrics": []},
        "pad": "y".repeat(2 * 1024 * 1024 + 100)
    })
    .to_string();
    assert!(file_json.len() > 2 * 1024 * 1024);
    let multipart = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"export.json\"\r\nContent-Type: application/json\r\n\r\n{file_json}\r\n--{boundary}--\r\n"
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/recovery/import",
        Some(Body::from(multipart)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", content_type.as_str()),
        ],
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["ok"], true);

    // Declared Content-Length above the 25 MB cap is rejected before reading.
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/recovery/import",
        Some(Body::from("{}")),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", "application/json"),
            ("content-length", "30000000"),
        ],
    )
    .await;
    assert_eq!(status, 413);
    assert!(String::from_utf8_lossy(&bytes).contains("max 25 MB"));

    let small_mp = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"export.json\"\r\nContent-Type: application/json\r\n\r\n{{}}\r\n--{boundary}--\r\n"
    );
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/recovery/import",
        Some(Body::from(small_mp)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", content_type.as_str()),
            ("content-length", "30000000"),
        ],
    )
    .await;
    assert_eq!(status, 413);
    assert!(String::from_utf8_lossy(&bytes).contains("max 25 MB"));
}
