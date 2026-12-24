//! Dispatch tests for MCP orchestration tools: overview, sharing and records.

use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::Db;
use vitals_core::migrate::migrate;
use vitals_core::timeutils::today_local;
use vitals_mcp::tools::{dispatch, ToolOutcome};
use vitals_runtime::{AppState, RedisHandle};
use vitals_settings::modules_service;

async fn test_state() -> Arc<AppState> {
    let db = Db::connect_memory().await.expect("db");
    migrate(&db).await.expect("migrate");
    let mut core = CoreConfig::defaults();
    core.database_url = "sqlite::memory:".to_string();
    let web = WebConfig {
        session_secret: "test-session-secret".to_string(),
        auth_username: "tester".to_string(),
        auth_password_hash: String::new(),
        session_ttl: 30 * 24 * 3600,
        cookie_secure: false,
        cookie_samesite: "lax".to_string(),
        mcp_client_id: "vitals-claude-connector".to_string(),
        mcp_client_secret: "test-mcp-secret".to_string(),
        mcp_redirect_hosts: vec![],
        mcp_agent_token: String::new(),
        external_api_token: String::new(),
        public_origin: String::new(),
    };
    AppState::new(db, RedisHandle::memory(), core, web)
}

async fn call(state: &Arc<AppState>, name: &str, args: Value) -> ToolOutcome {
    dispatch(name, args, state).await
}

async fn value_of(state: &Arc<AppState>, name: &str, args: Value) -> Value {
    match call(state, name, args).await {
        ToolOutcome::Value(v) => v,
        ToolOutcome::Blocks(_) => panic!("unexpected blocks from {name}"),
        ToolOutcome::Error {
            message,
            validation,
        } => panic!("unexpected error from {name}: {message} (validation={validation})"),
    }
}

async fn insert_weight(state: &Arc<AppState>, on_date: Date, kg: f64) -> i64 {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    let id = conn
        .insert(
            "INSERT INTO weight_logs (weight_kg, date, domain, source, superseded) \
             VALUES (?, ?, ?, ?, ?) RETURNING id",
            vec![
                kg.into(),
                on_date.into(),
                "weight".into(),
                "manual".into(),
                false.into(),
            ],
        )
        .await
        .expect("insert weight");
    conn.commit().await.expect("commit");
    id
}

async fn insert_meal(state: &Arc<AppState>, on_date: Date, name: &str, calories: f64) -> i64 {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    let id = conn
        .insert(
            "INSERT INTO meal_logs (name, calories, date, domain, source) \
             VALUES (?, ?, ?, ?, ?) RETURNING id",
            vec![
                name.into(),
                calories.into(),
                on_date.into(),
                "nutrition".into(),
                "manual".into(),
            ],
        )
        .await
        .expect("insert meal");
    conn.commit().await.expect("commit");
    id
}

async fn set_module(state: &Arc<AppState>, key: &str, enabled: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    modules_service::set_module_enabled(&mut conn, Some(&state.redis), key, enabled)
        .await
        .expect("toggle");
    conn.commit().await.expect("commit");
}

#[tokio::test]
async fn overview_snapshot_validation_and_sections() {
    let state = test_state().await;
    insert_weight(&state, Date::new(2026, 7, 1).unwrap(), 90.0).await;

    let snap = value_of(&state, "get_full_snapshot", json!({})).await;
    assert_eq!(snap["schema_version"], 2);
    assert_eq!(snap["report_meta"]["period_days"], 7);
    assert!(snap.get("user_profile").is_some());
    assert!(snap.get("weight").is_some());
    assert!(snap.get("labs").map(|v| v.is_null()).unwrap_or(true));

    let err = value_of(&state, "get_full_snapshot", json!({"period_days": 91})).await;
    assert_eq!(
        err,
        json!({"error": "period_days must be between 1 and 90"})
    );
    let err = value_of(&state, "get_full_snapshot", json!({"period_days": 0})).await;
    assert_eq!(
        err,
        json!({"error": "period_days must be between 1 and 90"})
    );

    let all = value_of(&state, "get_full_snapshot", json!({"sections": ["all"]})).await;
    assert!(all.get("weight").is_some());
    assert!(all.get("labs").is_some());
    assert!(all.get("milestones").is_some());

    let only_labs = value_of(&state, "get_full_snapshot", json!({"sections": ["labs"]})).await;
    assert!(only_labs.get("labs").is_some());
    assert_eq!(only_labs["weight"], Value::Null);
    assert_eq!(only_labs["garmin"], Value::Null);

    match call(&state, "get_full_snapshot", json!({"on_date": "вчера"})).await {
        ToolOutcome::Error {
            message,
            validation,
        } => {
            assert!(validation);
            assert!(message.contains("on_date must be a YYYY-MM-DD date"));
        }
        other => panic!("expected validation error, got {other:?}"),
    }
}

#[tokio::test]
async fn overview_trend_slope_projection_noise_and_errors() {
    let state = test_state().await;
    let d1 = Date::new(2026, 6, 1).unwrap();
    let d2 = Date::new(2026, 6, 8).unwrap();
    let d3 = Date::new(2026, 6, 15).unwrap();
    insert_weight(&state, d1, 92.0).await;
    insert_weight(&state, d2, 91.0).await;
    insert_weight(&state, d3, 90.0).await;

    let trend = value_of(
        &state,
        "get_trend",
        json!({"metric_key": "weight.weight_kg", "target": 88.0}),
    )
    .await;
    assert_eq!(trend["points"], 3);
    assert!(trend["trend"]["slope_per_week"].as_f64().unwrap() < 0.0);
    assert_eq!(trend["unit"], "кг");
    assert_eq!(trend["first"]["date"], "2026-06-01");
    assert_eq!(trend["last"]["date"], "2026-06-15");
    assert_eq!(trend["rolling_mean"]["window_days"], 7);
    assert_eq!(trend["noise_excluded"], false);
    assert!(trend["projection"]["date"].as_str().unwrap() > "2026-06-15");

    let unknown = value_of(&state, "get_trend", json!({"metric_key": "not.a_metric"})).await;
    assert!(unknown["error"]
        .as_str()
        .unwrap()
        .contains("Unknown metric 'not.a_metric'"));
    assert!(unknown["available_metrics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "weight.weight_kg"));

    // Noise marker excludes the marked day.
    let state2 = test_state().await;
    insert_weight(&state2, d1, 92.0).await;
    insert_weight(&state2, d2, 91.0).await;
    let mut conn = state2.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    conn.execute(
        "INSERT INTO noise_markers (domain, source, start_date, end_date, reason) \
         VALUES ('weight', 'manual', ?, ?, ?)",
        vec![d2.into(), d2.into(), "creatine".into()],
    )
    .await
    .expect("noise");
    conn.commit().await.expect("commit");
    drop(conn);
    let excluded = value_of(
        &state2,
        "get_trend",
        json!({"metric_key": "weight.weight_kg"}),
    )
    .await;
    assert_eq!(excluded["points"], 1);
    assert_eq!(excluded["noise_excluded"], true);

    let empty = value_of(
        &state2,
        "get_trend",
        json!({"metric_key": "weight.neck_cm"}),
    )
    .await;
    assert_eq!(empty["points"], 0);
    assert_eq!(empty["metric_key"], "weight.neck_cm");
}

#[tokio::test]
async fn overview_export_windows_domains_overview_and_errors() {
    let state = test_state().await;
    let today = today_local();
    insert_weight(&state, today - 10.days(), 88.5).await;
    insert_weight(&state, today - 400.days(), 110.0).await;
    insert_weight(&state, Date::new(2025, 1, 10).unwrap(), 105.0).await;
    insert_weight(&state, Date::new(2025, 2, 10).unwrap(), 101.0).await;
    insert_weight(&state, Date::new(2025, 3, 10).unwrap(), 98.0).await;

    let overview = value_of(&state, "export_data", json!({"mode": "overview"})).await;
    assert_eq!(overview["weight"]["count"], 5);
    assert_eq!(overview["weight"]["earliest"], "2025-01-10");
    assert_eq!(
        overview["weight"]["latest"],
        (today - 10.days()).strftime("%Y-%m-%d").to_string()
    );
    assert_eq!(overview["supplements"]["count"], 0);
    assert!(overview.get("milestones").is_some());
    assert!(overview.get("garmin_intraday").is_some());

    let default_export = value_of(&state, "export_data", json!({"mode": "export"})).await;
    let weights: Vec<f64> = default_export["weight_history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["weight_kg"].as_f64().unwrap())
        .collect();
    assert_eq!(weights, vec![88.5]);

    let full = value_of(
        &state,
        "export_data",
        json!({"mode": "export", "since": "2000-01-01"}),
    )
    .await;
    let mut all_weights: Vec<f64> = full["weight_history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["weight_kg"].as_f64().unwrap())
        .collect();
    all_weights.sort_by(|a, b| a.total_cmp(b));
    assert_eq!(all_weights, vec![88.5, 98.0, 101.0, 105.0, 110.0]);

    let sliced = value_of(
        &state,
        "export_data",
        json!({"mode": "export", "since": "2025-02-01", "until": "2025-02-28"}),
    )
    .await;
    assert_eq!(
        sliced["profile"]["period"],
        json!({"since": "2025-02-01", "until": "2025-02-28"})
    );
    assert_eq!(sliced["weight_history"].as_array().unwrap().len(), 1);
    assert_eq!(sliced["weight_history"][0]["weight_kg"], 101.0);

    let anchored = value_of(
        &state,
        "export_data",
        json!({"mode": "export", "until": "2025-02-28"}),
    )
    .await;
    let anchored_weights: Vec<f64> = anchored["weight_history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["weight_kg"].as_f64().unwrap())
        .collect();
    assert_eq!(anchored_weights, vec![105.0, 101.0]);

    let only_weight = value_of(
        &state,
        "export_data",
        json!({"mode": "export", "domains": ["weight_history"]}),
    )
    .await;
    let keys: std::collections::BTreeSet<&str> = only_weight
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["profile", "weight_history"].into_iter().collect());

    let unknown = value_of(
        &state,
        "export_data",
        json!({"mode": "export", "domains": ["weight_history", "нет_такого"]}),
    )
    .await;
    assert!(unknown["error"].as_str().unwrap().contains("нет_такого"));
    assert!(unknown["error"].as_str().unwrap().contains("biomarkers"));

    let inverted = value_of(
        &state,
        "export_data",
        json!({"mode": "export", "since": "2025-03-01", "until": "2025-02-01"}),
    )
    .await;
    assert!(inverted["error"]
        .as_str()
        .unwrap()
        .contains("until cannot be before since"));

    let unused = value_of(
        &state,
        "export_data",
        json!({"mode": "overview", "domains": ["weight_history"]}),
    )
    .await;
    assert_eq!(
        unused["error"],
        "export_data(mode='overview') does not take: domains"
    );

    let bad_mode = value_of(&state, "export_data", json!({"mode": "bogus"})).await;
    assert!(bad_mode["error"].as_str().unwrap().contains("unknown mode"));

    match call(
        &state,
        "export_data",
        json!({"mode": "export", "since": "вчера"}),
    )
    .await
    {
        ToolOutcome::Error {
            message,
            validation,
        } => {
            assert!(validation);
            assert!(message.contains("since must be a YYYY-MM-DD date"));
        }
        other => panic!("expected validation error, got {other:?}"),
    }
}

#[tokio::test]
async fn having_get_today_returns_today_payload() {
    let state = test_state().await;
    let today = today_local();
    insert_weight(&state, today, 90.0).await;
    let today_json = value_of(&state, "get_today", json!({})).await;
    assert_eq!(today_json["date"], today.strftime("%Y-%m-%d").to_string());
    assert_eq!(today_json["latest_weight"]["kg"], 90.0);
    assert!(today_json.get("narrative").is_some());
    assert!(today_json.get("figures").is_some());
    assert!(today_json.get("changes").is_some());
    assert!(today_json.get("feed").is_some());
    assert!(today_json.get("attention").is_some());
    assert!(today_json.get("goal").is_some());
}

#[tokio::test]
async fn records_notes_delete_preview_confirm_and_module_gates() {
    let state = test_state().await;
    set_module(&state, "nutrition", true).await;
    let today = today_local();
    let weight_id = insert_weight(&state, today, 88.4).await;
    let meal_id = insert_meal(&state, today, "Обед", 500.0).await;

    let noted = value_of(
        &state,
        "log_note",
        json!({"domain": "weight", "record_id": weight_id, "note": "после ужина"}),
    )
    .await;
    assert_eq!(noted["id"], weight_id);
    assert_eq!(noted["note"], "после ужина");
    assert!(noted.get("domain").is_none());
    assert!(noted.get("created_at").is_none());

    let meal_noted = value_of(
        &state,
        "log_note",
        json!({"domain": "nutrition", "record_id": meal_id, "note": "дома"}),
    )
    .await;
    assert_eq!(meal_noted["note"], "дома");
    assert!(meal_noted.as_object().unwrap().contains_key("eaten_at"));
    assert!(meal_noted.get("logged_at").is_some());

    let notes = value_of(&state, "get_notes", json!({"domain": "weight"})).await;
    assert_eq!(notes.as_array().unwrap().len(), 1);
    assert_eq!(notes[0]["_domain"], "weight");
    assert_eq!(notes[0]["note"], "после ужина");

    let meal_notes = value_of(&state, "get_notes", json!({"domain": "nutrition"})).await;
    assert_eq!(meal_notes[0]["_domain"], "nutrition");
    assert_eq!(meal_notes[0]["eaten_at"], Value::Null);

    let bad_note = value_of(
        &state,
        "log_note",
        json!({"domain": "food", "record_id": 1, "note": "x"}),
    )
    .await;
    assert!(bad_note["error"]
        .as_str()
        .unwrap()
        .contains("Unknown domain 'food'. Use: weight, nutrition, glp1, skincare, measurement, body_comp, labs"));
    let bad_notes = value_of(&state, "get_notes", json!({"domain": "food"})).await;
    assert!(bad_notes.is_array());
    assert!(bad_notes[0]["error"]
        .as_str()
        .unwrap()
        .contains("Unknown domain 'food'"));
    let missing = value_of(
        &state,
        "log_note",
        json!({"domain": "weight", "record_id": 99999, "note": "x"}),
    )
    .await;
    assert_eq!(missing, json!({"error": "weight record 99999 not found"}));

    // Unknown delete domain lists valid ones.
    let unknown = value_of(
        &state,
        "delete_record",
        json!({"domain": "meals", "record_id": 1}),
    )
    .await;
    assert!(unknown["error"]
        .as_str()
        .unwrap()
        .contains("Unknown domain 'meals'"));
    assert!(unknown["error"].as_str().unwrap().contains("nutrition"));
    assert!(unknown["error"].as_str().unwrap().contains("saved_chart"));

    // Non-integer id.
    let bad_id = value_of(
        &state,
        "delete_record",
        json!({"domain": "weight", "record_id": "abc"}),
    )
    .await;
    assert!(bad_id["error"]
        .as_str()
        .unwrap()
        .contains("must be an integer"));

    // Preview does not delete.
    let preview = value_of(
        &state,
        "delete_record",
        json!({"domain": "weight", "record_id": weight_id}),
    )
    .await;
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["confirm_required"], true);
    assert_eq!(preview["action"], "delete");
    assert_eq!(preview["domain"], "weight");
    assert_eq!(preview["record_id"], weight_id);
    assert_eq!(
        preview["hint"],
        format!("To permanently delete weight record {weight_id}, call delete_record with {{\"domain\": \"weight\", \"record_id\": {weight_id}, \"confirm\": true}}.")
    );
    assert_eq!(
        value_of(&state, "get_notes", json!({"domain": "weight"}))
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Module gate fires before the preview.
    set_module(&state, "nutrition", false).await;
    let gated = value_of(
        &state,
        "delete_record",
        json!({"domain": "nutrition", "record_id": meal_id}),
    )
    .await;
    assert_eq!(gated, json!({"error": "module 'nutrition' is disabled"}));
    let update = value_of(
        &state,
        "log_note",
        json!({"domain": "nutrition", "record_id": meal_id, "note": "overwrite"}),
    )
    .await;
    assert_eq!(update, gated);
    let hidden = value_of(&state, "get_notes", json!({"domain": "nutrition"})).await;
    assert_eq!(hidden, json!([gated]));
    let visible = value_of(&state, "get_notes", json!({})).await;
    assert_eq!(visible, notes);
    set_module(&state, "nutrition", true).await;
    assert_eq!(
        value_of(&state, "get_notes", json!({"domain": "nutrition"})).await,
        meal_notes
    );

    // Confirm deletes; a second confirm reports false.
    let deleted = value_of(
        &state,
        "delete_record",
        json!({"domain": "weight", "record_id": weight_id, "confirm": true}),
    )
    .await;
    assert_eq!(
        deleted,
        json!({"deleted": true, "domain": "weight", "record_id": weight_id})
    );
    let again = value_of(
        &state,
        "delete_record",
        json!({"domain": "weight", "record_id": weight_id, "confirm": true}),
    )
    .await;
    assert_eq!(
        again,
        json!({"deleted": false, "domain": "weight", "record_id": weight_id})
    );
    assert!(value_of(&state, "get_notes", json!({"domain": "weight"}))
        .await
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn records_milestones_and_timeline() {
    let state = test_state().await;

    let created = value_of(
        &state,
        "save_milestone",
        json!({
            "name": "Reach 85 kg",
            "domain": "weight",
            "target_value": 85.0,
            "target_unit": "kg",
            "deadline": "2026-12-31"
        }),
    )
    .await;
    assert!(created["id"].as_i64().unwrap() > 0);
    assert_eq!(created["status"], "active");
    let mid = created["id"].as_i64().unwrap();

    let listed = value_of(&state, "get_milestones", json!({})).await;
    let card = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == mid)
        .expect("milestone listed");
    assert_eq!(card["target_value"], 85.0);
    assert!(card.as_object().unwrap().contains_key("days_left"));

    let updated = value_of(
        &state,
        "save_milestone",
        json!({"record_id": mid, "status": "achieved", "note": "done"}),
    )
    .await;
    assert_eq!(updated["status"], "achieved");
    assert_eq!(updated["note"], "done");

    assert!(
        value_of(&state, "get_milestones", json!({"status": "active"}))
            .await
            .as_array()
            .unwrap()
            .is_empty()
    );
    let achieved = value_of(&state, "get_milestones", json!({"status": "achieved"})).await;
    assert_eq!(achieved.as_array().unwrap().len(), 1);

    let bad_status = value_of(
        &state,
        "save_milestone",
        json!({"record_id": mid, "status": "not_a_status"}),
    )
    .await;
    assert!(bad_status["error"]
        .as_str()
        .unwrap()
        .contains("Unknown status"));
    let missing = value_of(
        &state,
        "save_milestone",
        json!({"record_id": 9999, "name": "x"}),
    )
    .await;
    assert_eq!(missing, json!({"error": "Milestone 9999 not found"}));

    // Save_event create / edit / clear / validation.
    let event = value_of(
        &state,
        "save_event",
        json!({
            "title": "Простуда",
            "on_date": "2026-06-01",
            "end_date": "2026-06-05",
            "kind": "illness",
            "domain": "timeline",
            "note": "температура три дня"
        }),
    )
    .await;
    assert_eq!(event["title"], "Простуда");
    assert_eq!(event["kind"], "illness");
    assert_eq!(event["date"], "2026-06-01");
    assert_eq!(event["end_date"], "2026-06-05");
    assert_eq!(event["note"], "температура три дня");
    let event_id = event["id"].as_i64().unwrap();

    let timeline = value_of(&state, "get_timeline", json!({})).await;
    assert!(timeline
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["title"] == "Простуда" && e["date"] == "2026-06-01"));
    let by_domain = value_of(&state, "get_timeline", json!({"domain": "weight"})).await;
    assert!(by_domain
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["title"] == "Простуда"));
    let by_range = value_of(
        &state,
        "get_timeline",
        json!({"start_date": "2026-07-01", "end_date": "2026-07-31"}),
    )
    .await;
    assert!(by_range.as_array().unwrap().is_empty());

    let renamed = value_of(
        &state,
        "save_event",
        json!({"record_id": event_id, "title": "Простуда с температурой"}),
    )
    .await;
    assert_eq!(renamed["title"], "Простуда с температурой");
    assert_eq!(renamed["date"], "2026-06-01");
    assert_eq!(renamed["end_date"], "2026-06-05");
    assert_eq!(renamed["kind"], "illness");
    assert_eq!(renamed["note"], "температура три дня");

    let cleared = value_of(
        &state,
        "save_event",
        json!({"record_id": event_id, "clear": ["note", "end_date"]}),
    )
    .await;
    assert!(cleared.get("note").is_none() || cleared["note"].is_null());
    assert!(cleared.get("end_date").is_none() || cleared["end_date"].is_null());
    assert_eq!(renamed["date"], "2026-06-01");

    let not_found = value_of(
        &state,
        "save_event",
        json!({"record_id": 9999, "title": "x"}),
    )
    .await;
    assert_eq!(not_found, json!({"error": "Event 9999 not found"}));
    let bad_clear = value_of(
        &state,
        "save_event",
        json!({"record_id": event_id, "clear": ["kind"]}),
    )
    .await;
    assert!(bad_clear["error"]
        .as_str()
        .unwrap()
        .contains("cannot clear ['kind']"));
    let needs_title = value_of(&state, "save_event", json!({"on_date": "2026-06-01"})).await;
    assert_eq!(
        needs_title["error"],
        "save_event(entry='event') needs: title"
    );
    let unused = value_of(
        &state,
        "save_event",
        json!({"title": "x", "clear": ["note"]}),
    )
    .await;
    assert_eq!(
        unused["error"],
        "save_event(entry='event') does not take: clear"
    );

    // Timeline module gate on write.
    set_module(&state, "timeline", false).await;
    let gated = value_of(
        &state,
        "save_event",
        json!({"title": "Should not save", "on_date": "2026-06-01"}),
    )
    .await;
    assert_eq!(gated, json!({"error": "module 'timeline' is disabled"}));
    set_module(&state, "timeline", true).await;

    let deleted_event = value_of(
        &state,
        "delete_record",
        json!({"domain": "timeline", "record_id": event_id, "confirm": true}),
    )
    .await;
    assert_eq!(
        deleted_event,
        json!({"deleted": true, "domain": "timeline", "record_id": event_id})
    );
    assert!(value_of(&state, "get_timeline", json!({}))
        .await
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["title"] != "Простуда с температурой"));

    let deleted_milestone = value_of(
        &state,
        "delete_record",
        json!({"domain": "milestones", "record_id": mid, "confirm": true}),
    )
    .await;
    assert_eq!(
        deleted_milestone,
        json!({"deleted": true, "domain": "milestones", "record_id": mid})
    );
    assert!(value_of(&state, "get_milestones", json!({}))
        .await
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn sharing_charts_reports_preview_confirm_and_lifecycle() {
    let state = test_state().await;
    vitals_core::runtime_settings::set_env("VITALS_OPENROUTER_API_KEY", "");
    let today = today_local();
    insert_weight(&state, today - 1.day(), 90.0).await;
    insert_weight(&state, today - 2.days(), 91.0).await;
    insert_weight(&state, today - 3.days(), 92.0).await;

    // Saved chart lifecycle.
    let chart = value_of(
        &state,
        "create_saved_chart",
        json!({"name": "Вес", "series": [{"metric_key": "weight.weight_kg"}]}),
    )
    .await;
    assert_eq!(chart["series"][0]["domain"], "weight");
    let chart_id = chart["id"].as_str().unwrap().to_string();

    let listed = value_of(&state, "get_reports", json!({"view": "charts"})).await;
    assert!(listed["charts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["id"] == chart_id));
    let one = value_of(
        &state,
        "get_reports",
        json!({"view": "charts", "chart_id": chart_id, "include_catalog": true}),
    )
    .await;
    assert_eq!(one["chart"]["id"], chart_id);
    assert_eq!(
        one["chart"]["series"][0]["points"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(one["catalog"].get("weight").is_some());

    let digests = value_of(&state, "get_reports", json!({"view": "digests"})).await;
    assert!(digests["digests"].is_array());
    let bad_view = value_of(&state, "get_reports", json!({"view": "nope"})).await;
    assert!(bad_view["error"].as_str().unwrap().contains("unknown view"));
    let bad_arg = value_of(&state, "get_reports", json!({"view": "shared", "limit": 3})).await;
    assert_eq!(
        bad_arg["error"],
        "get_reports(view='shared') does not take: limit"
    );

    let bad_metric = value_of(
        &state,
        "create_saved_chart",
        json!({"name": "x", "series": [{"metric_key": "nope.nope"}]}),
    )
    .await;
    assert!(bad_metric["error"]
        .as_str()
        .unwrap()
        .contains("unknown metric_key"));
    let missing_metric = value_of(
        &state,
        "create_saved_chart",
        json!({"name": "x", "series": [{"param": "x"}]}),
    )
    .await;
    assert_eq!(missing_metric["error"], "every series needs a metric_key");

    // Digest generation without LLM.
    let digest_err = value_of(&state, "create_report", json!({"kind": "digest"})).await;
    assert!(digest_err["error"]
        .as_str()
        .unwrap()
        .contains("LLM not configured"));

    // The report is for a person. The connector's English locale must not
    // override the owner's chosen language in the persisted snapshot.
    vitals_settings::language_service::prime_cache(Some(&state.redis), "ru").await;
    vitals_core::i18n::set_current_lang("en");
    let preview = value_of(
        &state,
        "create_report",
        json!({"kind": "shared", "title": "Doctor visit", "domains": ["weight"], "period": "30"}),
    )
    .await;
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["confirm_required"], true);
    assert_eq!(preview["action"], "create_shared_report");
    assert_eq!(preview["title"], "Doctor visit");
    assert_eq!(preview["domains"], json!(["weight"]));
    assert_eq!(preview["expires_days"], 30);
    assert!(preview["period_start"].is_string());
    assert!(preview["period_end"].is_string());
    assert!(preview["warning"]
        .as_str()
        .unwrap()
        .contains("confirm=true"));
    assert!(preview["hint"].as_str().unwrap().contains("create_report"));

    let created = value_of(
        &state,
        "create_report",
        json!({"kind": "shared", "title": "Doctor visit", "domains": ["weight"], "period": "30", "confirm": true}),
    )
    .await;
    let report_id = created["id"].as_i64().unwrap();
    {
        use vitals_core::db::DbRowHelpers;
        let mut conn = state.db.acquire().await.unwrap();
        let row = conn
            .query_one(
                "SELECT snapshot FROM shared_reports WHERE id = ?",
                vec![report_id.into()],
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.opt_json("snapshot").unwrap()["lang"], "ru");
    }
    assert!(created["url"].as_str().unwrap().starts_with("/r/"));
    assert!(created["password"].as_str().unwrap().len() >= 8);
    assert_eq!(created["domains"], json!(["weight"]));
    assert!(created["expires_at"].as_str().unwrap().contains("T"));

    let shared = value_of(&state, "get_reports", json!({"view": "shared"})).await;
    let report = shared["reports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == report_id)
        .expect("shared report listed");
    assert_eq!(report["title"], "Doctor visit");
    assert_eq!(report["state"], "live");
    assert!(report.get("token").is_none());
    assert!(shared["available_domains"]
        .as_array()
        .unwrap()
        .contains(&json!("weight")));

    // Validation errors.
    let blank_title = value_of(
        &state,
        "create_report",
        json!({"kind": "shared", "title": " ", "domains": ["weight"]}),
    )
    .await;
    assert_eq!(blank_title["error"], "title is required");
    let no_domains = value_of(
        &state,
        "create_report",
        json!({"kind": "shared", "title": "x", "domains": ["nope"]}),
    )
    .await;
    assert!(no_domains["error"]
        .as_str()
        .unwrap()
        .contains("at least one available domain is required"));
    let bad_preset = value_of(
        &state,
        "create_report",
        json!({"kind": "shared", "title": "x", "preset": "none"}),
    )
    .await;
    assert!(bad_preset["error"]
        .as_str()
        .unwrap()
        .contains("unknown preset"));
    let bad_period = value_of(
        &state,
        "create_report",
        json!({"kind": "shared", "title": "x", "domains": ["weight"], "period": "custom"}),
    )
    .await;
    assert!(bad_period["error"]
        .as_str()
        .unwrap()
        .contains("custom period"));
    let empty_doc = value_of(
        &state,
        "create_report",
        json!({"kind": "shared", "title": "x", "domains": ["labs"], "period": "30", "confirm": true}),
    )
    .await;
    assert!(empty_doc.get("error").is_some());
    let bad_kind = value_of(&state, "create_report", json!({"kind": "nope"})).await;
    assert!(bad_kind["error"].as_str().unwrap().contains("unknown kind"));

    // Revoke via delete_record preview + confirm.
    let revoke_preview = value_of(
        &state,
        "delete_record",
        json!({"domain": "shared_report_link", "record_id": report_id}),
    )
    .await;
    assert_eq!(revoke_preview["confirm_required"], true);
    let revoked = value_of(
        &state,
        "delete_record",
        json!({"domain": "shared_report_link", "record_id": report_id, "confirm": true}),
    )
    .await;
    assert_eq!(
        revoked,
        json!({"deleted": true, "domain": "shared_report_link", "record_id": report_id})
    );
    let shared = value_of(&state, "get_reports", json!({"view": "shared"})).await;
    assert_eq!(shared["reports"][0]["state"], "revoked");

    // Delete the record completely.
    let deleted = value_of(
        &state,
        "delete_record",
        json!({"domain": "shared_report", "record_id": report_id, "confirm": true}),
    )
    .await;
    assert_eq!(
        deleted,
        json!({"deleted": true, "domain": "shared_report", "record_id": report_id})
    );
    let shared = value_of(&state, "get_reports", json!({"view": "shared"})).await;
    assert!(shared["reports"].as_array().unwrap().is_empty());

    // Delete the saved chart via two-step delete_record.
    let chart_preview = value_of(
        &state,
        "delete_record",
        json!({"domain": "saved_chart", "record_id": chart_id}),
    )
    .await;
    assert_eq!(chart_preview["confirm_required"], true);
    assert_eq!(chart_preview["record_id"], chart_id);
    let chart_deleted = value_of(
        &state,
        "delete_record",
        json!({"domain": "saved_chart", "record_id": chart_id, "confirm": true}),
    )
    .await;
    assert_eq!(
        chart_deleted,
        json!({"deleted": true, "domain": "saved_chart", "record_id": chart_id})
    );
    let listed = value_of(&state, "get_reports", json!({"view": "charts"})).await;
    assert!(listed["charts"].as_array().unwrap().is_empty());
}

fn assert_db_tool_error(outcome: ToolOutcome, context: &str) {
    match outcome {
        ToolOutcome::Error {
            message,
            validation,
        } => {
            assert!(!validation, "{context}: expected non-validation error");
            assert!(
                !message.contains("no such table")
                    && !message.contains("app_settings")
                    && !message.contains("shared_reports")
                    && !message.contains("pool closed"),
                "{context}: raw DB error leaked: {message}"
            );
        }
        other => panic!("{context}: expected ToolOutcome::Error, got {other:?}"),
    }
}

#[tokio::test]
async fn saved_chart_and_shared_report_db_errors_return_tool_error() {
    // Missing records on a healthy DB still return Value outcomes (isError: false).
    let healthy = test_state().await;
    let missing_chart = value_of(
        &healthy,
        "delete_record",
        json!({"domain": "saved_chart", "record_id": "missing", "confirm": true}),
    )
    .await;
    assert_eq!(missing_chart["deleted"], false);
    let missing_report = value_of(
        &healthy,
        "delete_record",
        json!({"domain": "shared_report_link", "record_id": 999999, "confirm": true}),
    )
    .await;
    assert_eq!(missing_report["error"], "Shared report 999999 not found");

    // Storage failures must surface as ToolOutcome::Error (isError: true) without raw SQL.
    let broken = test_state().await;
    {
        let mut conn = broken.db.acquire().await.expect("conn");
        conn.execute("DROP TABLE app_settings", vec![])
            .await
            .expect("drop app_settings");
        conn.execute("DROP TABLE shared_reports", vec![])
            .await
            .expect("drop shared_reports");
        conn.commit().await.expect("commit drop");
    }

    assert_db_tool_error(
        call(
            &broken,
            "create_saved_chart",
            json!({
                "name": "Weight",
                "series": [{"domain": "weight", "metric_key": "weight.weight_kg"}]
            }),
        )
        .await,
        "create_saved_chart",
    );
    assert_db_tool_error(
        call(
            &broken,
            "delete_record",
            json!({"domain": "saved_chart", "record_id": "abc", "confirm": true}),
        )
        .await,
        "delete_record(saved_chart)",
    );
    assert_db_tool_error(
        call(
            &broken,
            "delete_record",
            json!({"domain": "shared_report_link", "record_id": 1, "confirm": true}),
        )
        .await,
        "delete_record(shared_report_link)",
    );
}
