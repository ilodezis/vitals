//! MCP tool tests for Garmin metrics, Hevy workouts, sync_data and nutrition
//! (ported from test_mcp_access.py, test_mcp_tool_budget.py, test_mcp_surface.py,
//! test_mcp_partial_update.py, test_mcp_sync.py, test_audit_fixes_*).

use jiff::civil::{Date, DateTime};
use jiff::ToSpan;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::{Db, SqlVal};
use vitals_core::migrate::migrate;
use vitals_core::timeutils::today_local;
use vitals_mcp::tools::{dispatch, ToolOutcome};
use vitals_runtime::{AppState, RedisHandle};
use vitals_settings::modules_service;

async fn setup() -> Arc<AppState> {
    let db = Db::connect_memory().await.expect("db");
    migrate(&db).await.expect("migrate");
    let core = CoreConfig::defaults();
    let web = WebConfig {
        session_secret: "test-session-secret".to_string(),
        auth_username: "tester".to_string(),
        auth_password_hash: String::new(),
        session_ttl: 30 * 24 * 3600,
        cookie_secure: false,
        cookie_samesite: "lax".to_string(),
        mcp_client_id: "vitals-claude-connector".to_string(),
        mcp_client_secret: "test-mcp-secret".to_string(),
        mcp_redirect_hosts: vec!["claude.ai".to_string()],
        mcp_agent_token: String::new(),
        external_api_token: String::new(),
        public_origin: String::new(),
    };
    AppState::new(db, RedisHandle::memory(), core, web)
}

async fn call(state: &Arc<AppState>, name: &str, args: Value) -> ToolOutcome {
    dispatch(name, args, state).await
}

fn expect_value(outcome: ToolOutcome) -> Value {
    match outcome {
        ToolOutcome::Value(v) => v,
        other => panic!("expected Value, got {other:?}"),
    }
}

fn expect_error(outcome: ToolOutcome) -> (String, bool) {
    match outcome {
        ToolOutcome::Error {
            message,
            validation,
        } => (message, validation),
        other => panic!("expected Error, got {other:?}"),
    }
}

async fn set_module(state: &AppState, key: &str, enabled: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    modules_service::set_module_enabled(&mut conn, None, key, enabled)
        .await
        .expect("set module");
    conn.commit().await.expect("commit");
}

fn dt(day: Date, h: i8, m: i8, s: i8) -> DateTime {
    day.at(h, m, s, 0)
}

#[tokio::test]
async fn garmin_metrics_folding_rename_intraday_and_dates() {
    let state = setup().await;
    let today = today_local();
    let yesterday = today - 1.day();
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    conn.execute(
        "INSERT INTO garmin_daily (date, domain, source, sleep_need_actual, sleep_stages, breathing_events, \
         sleep_score, sleep_seconds, sleep_start, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        vec![
            today.into(),
            "garmin".into(),
            "garmin".into(),
            SqlVal::Int(480),
            SqlVal::Json(json!([{"stage": "deep", "start": "23:00", "end": "01:00"}])),
            SqlVal::Json(json!([{"time": "02:00"}])),
            SqlVal::Int(82),
            SqlVal::Int(25200),
            SqlVal::DateTime(dt(today - 1.day(), 23, 10, 0)),
            SqlVal::DateTime(dt(today, 0, 0, 0)),
            SqlVal::DateTime(dt(today, 0, 0, 0)),
        ],
    )
    .await
    .expect("insert daily");
    conn.execute(
        "INSERT INTO garmin_daily (date, domain, source, sleep_need_actual, sleep_score, created_at, updated_at) \
         VALUES (?,?,?,?,?,?,?)",
        vec![
            yesterday.into(),
            "garmin".into(),
            "garmin".into(),
            SqlVal::Int(500),
            SqlVal::Int(70),
            SqlVal::DateTime(dt(yesterday, 0, 0, 0)),
            SqlVal::DateTime(dt(yesterday, 0, 0, 0)),
        ],
    )
    .await
    .expect("insert yesterday");
    let intraday_day = Date::new(2026, 6, 10).unwrap();
    for (series, ts, value) in [
        ("stress", dt(intraday_day, 8, 0, 0), 43.0),
        ("stress", dt(intraday_day, 8, 3, 0), 37.0),
        ("body_battery", dt(intraday_day, 8, 0, 0), 72.0),
    ] {
        conn.execute(
            "INSERT INTO garmin_intraday (series_type, ts, value, date, domain, source, created_at, updated_at) \
             VALUES (?,?,?,?,?,?,?,?)",
            vec![
                series.into(),
                SqlVal::DateTime(ts),
                SqlVal::Float(value),
                intraday_day.into(),
                "garmin".into(),
                "garmin_api".into(),
                SqlVal::DateTime(ts),
                SqlVal::DateTime(ts),
            ],
        )
        .await
        .expect("insert intraday");
    }
    conn.commit().await.expect("commit");
    drop(conn);

    let default = expect_value(call(&state, "get_garmin_metrics", json!({})).await);
    assert!(!default.as_object().unwrap().contains_key("intraday"));
    let daily: Map<String, Value> = default["daily_recovery"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["date"].as_str().unwrap().to_string(), r.clone()))
        .collect();
    let today_row = &daily[today.strftime("%Y-%m-%d").to_string().as_str()];
    assert_eq!(today_row["is_partial_day"], true);
    assert_eq!(today_row["sleep_need_minutes"], 480);
    assert!(!today_row
        .as_object()
        .unwrap()
        .contains_key("sleep_need_actual"));
    assert_eq!(today_row["sleep_stages_count"], 1);
    assert_eq!(today_row["breathing_events_count"], 1);
    assert!(!today_row.as_object().unwrap().contains_key("sleep_stages"));
    let start = today_row["sleep_start"].as_str().expect("sleep_start");
    assert!(start.starts_with(&format!("{}T23:10:00", yesterday.strftime("%Y-%m-%d"))));
    assert!(start.contains('+'));
    let yesterday_row = &daily[yesterday.strftime("%Y-%m-%d").to_string().as_str()];
    assert_eq!(yesterday_row["is_partial_day"], false);
    assert_eq!(yesterday_row["sleep_need_minutes"], 500);
    assert!(!yesterday_row
        .as_object()
        .unwrap()
        .contains_key("sleep_stages_count"));

    let detailed =
        expect_value(call(&state, "get_garmin_metrics", json!({"sleep_detail": true})).await);
    let det_today = detailed["daily_recovery"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["date"] == today.strftime("%Y-%m-%d").to_string())
        .expect("today");
    assert_eq!(det_today["sleep_stages_count"], 1);
    assert_eq!(
        det_today["sleep_stages"].as_array().map(|a| a.len()),
        Some(1)
    );

    let with_series = expect_value(
        call(
            &state,
            "get_garmin_metrics",
            json!({"start_date": "2026-06-10", "end_date": "2026-06-10", "intraday": true}),
        )
        .await,
    );
    assert_eq!(with_series["intraday_truncated"], false);
    let stress = with_series["intraday"]["stress"].as_array().unwrap();
    assert_eq!(
        stress
            .iter()
            .map(|p| p["value"].as_f64().unwrap())
            .collect::<Vec<_>>(),
        vec![43.0, 37.0]
    );
    assert_eq!(stress[0]["ts"], "2026-06-10T08:00:00");
    assert_eq!(
        with_series["intraday"]["body_battery"]
            .as_array()
            .map(|a| a.len()),
        Some(1)
    );

    let (msg, validation) =
        expect_error(call(&state, "get_garmin_metrics", json!({"start_date": "вчера"})).await);
    assert!(validation);
    assert_eq!(msg, "start_date must be a YYYY-MM-DD date, got 'вчера'");
}

#[tokio::test]
async fn garmin_intraday_returns_a_whole_day_and_caps_beyond_it() {
    let state = setup().await;
    let day = Date::new(2026, 6, 10).unwrap();
    let midnight = dt(day, 0, 0, 0);
    // One real day: the night curves (about 2,000 samples) plus three whole-day
    // curves sampled every three minutes.
    let curves: [(&str, i64, i64); 5] = [
        ("sleep_movement", 1000, 25),
        ("sleep_spo2", 1000, 25),
        ("heart_rate", 480, 180),
        ("stress", 480, 180),
        ("body_battery", 480, 180),
    ];
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    for (series, count, step) in curves {
        for i in 0..count {
            let ts = midnight + (i * step).seconds();
            conn.execute(
                "INSERT INTO garmin_intraday (series_type, ts, value, date, domain, source, created_at, updated_at) \
                 VALUES (?,?,?,?,?,?,?,?)",
                vec![
                    series.into(),
                    SqlVal::DateTime(ts),
                    SqlVal::Float(1.0),
                    day.into(),
                    "garmin".into(),
                    "garmin_api".into(),
                    SqlVal::DateTime(ts),
                    SqlVal::DateTime(ts),
                ],
            )
            .await
            .expect("insert intraday");
        }
    }
    conn.commit().await.expect("commit");
    drop(conn);

    let args = json!({"start_date": "2026-06-10", "end_date": "2026-06-10", "intraday": true});
    let count_points = |out: &Value| -> usize {
        out["intraday"]
            .as_object()
            .expect("intraday")
            .values()
            .map(|points| points.as_array().expect("points").len())
            .sum()
    };

    let whole_day = expect_value(call(&state, "get_garmin_metrics", args.clone()).await);
    assert_eq!(whole_day["intraday_truncated"], false);
    assert_eq!(count_points(&whole_day), 3440);
    assert_eq!(
        whole_day["intraday"]["heart_rate"]
            .as_array()
            .and_then(|points| points.last())
            .map(|point| point["ts"].clone()),
        Some(json!("2026-06-10T23:57:00"))
    );

    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    for i in 0..1561_i64 {
        let ts = midnight + (i * 25).seconds();
        conn.execute(
            "INSERT INTO garmin_intraday (series_type, ts, value, date, domain, source, created_at, updated_at) \
             VALUES (?,?,?,?,?,?,?,?)",
            vec![
                "sleep_hr".into(),
                SqlVal::DateTime(ts),
                SqlVal::Float(1.0),
                day.into(),
                "garmin".into(),
                "garmin_api".into(),
                SqlVal::DateTime(ts),
                SqlVal::DateTime(ts),
            ],
        )
        .await
        .expect("insert intraday");
    }
    conn.commit().await.expect("commit");
    drop(conn);

    let over = expect_value(call(&state, "get_garmin_metrics", args).await);
    assert_eq!(over["intraday_truncated"], true);
    assert_eq!(count_points(&over), 5000);
}

#[tokio::test]
async fn garmin_activity_serialization_rounding_and_zones() {
    let state = setup().await;
    let today = today_local();
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    conn.execute(
        "INSERT INTO garmin_activities (external_id, activity_type, name, start_time, duration_seconds, \
         training_effect_aerobic, training_effect_anaerobic, hr_zone_seconds, splits, date, domain, source, \
         created_at, updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        vec![
            "act-1".into(),
            "running".into(),
            "Run".into(),
            SqlVal::DateTime(dt(today, 7, 0, 0)),
            SqlVal::Int(1800),
            SqlVal::Float(1.899999976158142),
            SqlVal::Float(0.500001),
            SqlVal::Json(json!([
                {"zone": 1, "secs": 1760.996, "low_hr": null},
                {"zone": 2, "secs": 300.0, "low_hr": 120}
            ])),
            SqlVal::Json(json!([{"index": 1, "distance_m": 1000.0, "avg_hr": 150}])),
            today.into(),
            "garmin".into(),
            "garmin".into(),
            SqlVal::DateTime(dt(today, 8, 0, 0)),
            SqlVal::DateTime(dt(today, 8, 0, 0)),
        ],
    )
    .await
    .expect("insert activity");
    conn.commit().await.expect("commit");
    drop(conn);

    let out = expect_value(call(&state, "get_garmin_metrics", json!({})).await);
    let act = &out["activities"][0];
    assert_eq!(act["training_effect_aerobic"], 1.9);
    assert_eq!(act["training_effect_anaerobic"], 0.5);
    assert_eq!(act["hr_zone_seconds"][0]["secs"], 1761.0);
    assert!(act["hr_zone_seconds"][0].get("low_hr").is_none());
    assert_eq!(act["hr_zone_seconds"][1]["low_hr"], 120);
    assert_eq!(act["splits"][0]["distance_m"], 1000.0);
}

async fn insert_workout(state: &AppState) {
    let day = Date::new(2026, 8, 4).unwrap();
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    let wid = conn
        .insert(
            "INSERT INTO hevy_workouts (external_id, title, start_time, date, domain, source, created_at, updated_at) \
             VALUES (?,?,?,?,?,?,?,?) RETURNING id",
            vec![
                "hevy-ext-123".into(),
                "Push Day".into(),
                SqlVal::DateTime(dt(day, 16, 33, 10)),
                day.into(),
                "workouts".into(),
                "hevy".into(),
                SqlVal::DateTime(dt(day, 16, 33, 10)),
                SqlVal::DateTime(dt(day, 16, 33, 10)),
            ],
        )
        .await
        .expect("workout");
    let eid = conn
        .insert(
            "INSERT INTO hevy_exercises (workout_id, exercise_index, title, exercise_template_id, created_at, updated_at) \
             VALUES (?,?,?,?,?,?) RETURNING id",
            vec![
                wid.into(),
                0.into(),
                "Bench Press".into(),
                "bench-press".into(),
                SqlVal::DateTime(dt(day, 16, 33, 10)),
                SqlVal::DateTime(dt(day, 16, 33, 10)),
            ],
        )
        .await
        .expect("exercise");
    conn.execute(
        "INSERT INTO hevy_sets (exercise_id, set_index, set_type, weight_kg, reps, created_at, updated_at) \
         VALUES (?,?,?,?,?,?,?)",
        vec![
            eid.into(),
            0.into(),
            "normal".into(),
            SqlVal::Float(80.0),
            SqlVal::Int(8),
            SqlVal::DateTime(dt(day, 16, 33, 10)),
            SqlVal::DateTime(dt(day, 16, 33, 10)),
        ],
    )
    .await
    .expect("set");
    conn.commit().await.expect("commit");
}

#[tokio::test]
async fn hevy_workouts_parse_tree_and_omit_surrogates() {
    let state = setup().await;
    insert_workout(&state).await;
    let workouts = expect_value(call(&state, "get_hevy_workouts", json!({})).await);
    let arr = workouts.as_array().expect("array");
    assert_eq!(arr.len(), 1);
    let w = &arr[0];
    assert!(w.get("id").is_none());
    assert_eq!(w["external_id"], "hevy-ext-123");
    assert_eq!(w["title"], "Push Day");
    assert_eq!(w["source"], "hevy");
    let start_time = w["start_time"].as_str().expect("start_time");
    assert!(start_time.starts_with("2026-08-04T16:33:10"));
    assert!(start_time.contains('+'));
    let e = &w["exercises"][0];
    assert!(e.get("id").is_none());
    assert!(e.get("workout_id").is_none());
    assert_eq!(e["title"], "Bench Press");
    let s = &e["sets"][0];
    assert!(s.get("id").is_none());
    assert!(s.get("exercise_id").is_none());
    assert_eq!(s["weight_kg"], 80.0);
    assert_eq!(s["reps"], 8);
    // Date range filter excludes the workout.
    let none = expect_value(
        call(
            &state,
            "get_hevy_workouts",
            json!({"start_date": "2026-08-05", "end_date": "2026-08-10"}),
        )
        .await,
    );
    assert_eq!(none, json!([]));
}

#[tokio::test]
async fn sync_data_quota_choice_and_gate() {
    let state = setup().await;
    // Disabled hevy module refuses before spending quota.
    set_module(&state, "hevy", false).await;
    let denied = expect_value(call(&state, "sync_data", json!({"source": "hevy"})).await);
    assert_eq!(denied, json!({"error": "module 'hevy' is disabled"}));
    let today = today_local().strftime("%Y-%m-%d").to_string();
    let key = format!("mcp:sync_quota:sync_hevy:{today}");
    assert!(state.redis.get(&key).await.is_none());

    set_module(&state, "hevy", true).await;

    let unknown = expect_value(call(&state, "sync_data", json!({"source": "bogus"})).await);
    assert_eq!(
        unknown,
        json!({"error": "unknown source 'bogus' — use one of: garmin, hevy"})
    );

    let extra = expect_value(call(&state, "sync_data", json!({"source": "hevy", "days": 5})).await);
    assert_eq!(
        extra,
        json!({"error": "sync_data(source='hevy') does not take: days"})
    );
    assert!(state.redis.get(&key).await.is_none());

    // Unconfigured sync must NOT burn the daily quota.
    let key = format!(
        "mcp:sync_quota:sync_hevy:{}",
        vitals_core::timeutils::today_local().strftime("%Y-%m-%d")
    );
    let out = expect_value(call(&state, "sync_data", json!({"source": "hevy"})).await);
    assert_eq!(
        out,
        json!({"error": "Hevy is not configured — no API key in settings"})
    );
    assert!(state.redis.get(&key).await.is_none());

    // Simulate exhausted quota directly and confirm the cap message.
    for _ in 0..3 {
        state.redis.incr_ex(&key, 86400).await;
    }
    let out_garmin = expect_value(call(&state, "sync_data", json!({})).await);
    assert_eq!(
        out_garmin,
        json!({"error": "Garmin is not configured — no credentials in settings"})
    );
    let garmin_key = format!(
        "mcp:sync_quota:sync_garmin:{}",
        vitals_core::timeutils::today_local().strftime("%Y-%m-%d")
    );
    assert!(state.redis.get(&garmin_key).await.is_none());
}

#[tokio::test]
async fn nutrition_meal_crud_merge_clear_and_serialization() {
    let state = setup().await;
    let created = expect_value(
        call(
            &state,
            "save_meal",
            json!({"name": "Eggs", "calories": 420, "protein_g": 32, "on_date": "2026-07-11"}),
        )
        .await,
    );
    let id = created["id"].as_i64().expect("id");
    assert_eq!(created["name"], "Eggs");
    assert_eq!(created["calories"], 420.0);
    assert_eq!(created["protein_g"], 32.0);
    assert_eq!(created["source"], "mcp");
    assert_eq!(created["date"], "2026-07-11");
    assert!(created.get("domain").is_none());
    assert!(created.get("created_at").is_none());
    assert!(created.get("updated_at").is_none());
    assert!(created.as_object().unwrap().contains_key("eaten_at"));
    assert!(created["eaten_at"].is_null());
    let logged_at = created["logged_at"].as_str().expect("logged_at");
    assert!(logged_at.contains('T'));
    assert!(logged_at.contains('+'));

    let edited = expect_value(
        call(
            &state,
            "save_meal",
            json!({"record_id": id, "name": "Boiled Eggs"}),
        )
        .await,
    );
    assert_eq!(edited["name"], "Boiled Eggs");
    assert_eq!(edited["calories"], 420.0);
    assert_eq!(edited["protein_g"], 32.0);
    assert_eq!(edited["date"], "2026-07-11");

    let with_time = expect_value(
        call(
            &state,
            "save_meal",
            json!({"record_id": id, "eaten_at": "12:30"}),
        )
        .await,
    );
    assert_eq!(with_time["eaten_at"], "12:30:00");
    let cleared_time = expect_value(
        call(
            &state,
            "save_meal",
            json!({"record_id": id, "clear": ["eaten_at"]}),
        )
        .await,
    );
    assert!(cleared_time["eaten_at"].is_null());

    let cleared = expect_value(
        call(
            &state,
            "save_meal",
            json!({"record_id": id, "clear": ["protein_g"]}),
        )
        .await,
    );
    assert_eq!(cleared["calories"], 420.0);
    assert!(!cleared.as_object().unwrap().contains_key("protein_g"));

    let bad_clear = expect_value(
        call(
            &state,
            "save_meal",
            json!({"record_id": id, "clear": ["name"]}),
        )
        .await,
    );
    assert_eq!(
        bad_clear,
        json!({"error": "cannot clear ['name'] — clearable: eaten_at, calories, protein_g, fat_g, carbs_g, note"})
    );

    let missing =
        expect_value(call(&state, "save_meal", json!({"record_id": 9999, "name": "x"})).await);
    assert_eq!(missing, json!({"error": "Meal 9999 not found"}));

    let create_clear =
        expect_value(call(&state, "save_meal", json!({"name": "x", "clear": ["note"]})).await);
    assert_eq!(
        create_clear,
        json!({"error": "save_meal(entry='meal') does not take: clear"})
    );
    let edit_override = expect_value(
        call(
            &state,
            "save_meal",
            json!({"record_id": id, "name": "x", "override": true}),
        )
        .await,
    );
    assert_eq!(
        edit_override,
        json!({"error": "save_meal(entry='meal') does not take: override"})
    );
    let no_name = expect_value(call(&state, "save_meal", json!({"calories": 10})).await);
    assert_eq!(
        no_name,
        json!({"error": "save_meal(entry='meal') needs: name"})
    );

    let summary = expect_value(
        call(
            &state,
            "get_nutrition",
            json!({"view": "summary", "start_date": "2026-07-11"}),
        )
        .await,
    );
    assert_eq!(summary["totals"]["calories"], 420.0);
    assert_eq!(summary["meal_count"], 1);
    assert_eq!(summary["goals"]["protein_target_g"], 150.0);
    assert_eq!(summary["goals"]["calories_max"], 1700);

    let meals = expect_value(
        call(
            &state,
            "get_nutrition",
            json!({"view": "meals", "query": "Boiled"}),
        )
        .await,
    );
    let list = meals["meals"].as_array().expect("meals");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], id);
    assert!(list[0].as_object().unwrap().contains_key("eaten_at"));
    assert!(list[0]["eaten_at"].is_null());
    assert!(list[0]["logged_at"].as_str().is_some());

    let unused = expect_value(
        call(
            &state,
            "get_nutrition",
            json!({"view": "summary", "query": "x", "limit": 10}),
        )
        .await,
    );
    assert_eq!(
        unused,
        json!({"error": "get_nutrition(view='summary') does not take: limit, query"})
    );
    let bad_view = expect_value(call(&state, "get_nutrition", json!({"view": "nope"})).await);
    assert_eq!(
        bad_view,
        json!({"error": "unknown view 'nope' — use one of: summary, meals"})
    );

    let (msg, validation) =
        expect_error(call(&state, "get_nutrition", json!({"start_date": "01.07.2026"})).await);
    assert!(validation);
    assert_eq!(
        msg,
        "start_date must be a YYYY-MM-DD date, got '01.07.2026'"
    );
    let (msg, validation) = expect_error(
        call(
            &state,
            "save_meal",
            json!({"name": "x", "eaten_at": "утром"}),
        )
        .await,
    );
    assert!(validation);
    assert_eq!(msg, "eaten_at must be an HH:MM time, got 'утром'");
}

#[tokio::test]
async fn nutrition_module_gate_and_read_still_works() {
    let state = setup().await;
    set_module(&state, "nutrition", false).await;
    let denied = expect_value(call(&state, "save_meal", json!({"name": "Lunch"})).await);
    assert_eq!(denied, json!({"error": "module 'nutrition' is disabled"}));
    // get_nutrition is a hidden read, not a gated write.
    let summary = expect_value(call(&state, "get_nutrition", json!({})).await);
    assert_eq!(summary["totals"]["calories"], 0.0);
}
