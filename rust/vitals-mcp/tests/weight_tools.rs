//! Dispatch tests for the MCP weight / body-composition / photos tools.

use base64::Engine as _;
use jiff::civil::Date;
use serde_json::{json, Value};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::{Db, SqlVal};
use vitals_core::migrate::migrate;
use vitals_core::timeutils::{now_local, today_local};
use vitals_mcp::tools::{dispatch, ToolOutcome};
use vitals_runtime::{AppState, RedisHandle};
use vitals_settings::modules_service;
use vitals_weight::weight_service;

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

fn static_root() -> PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let dir =
            std::env::temp_dir().join(format!("vitals-mcp-weight-tests-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::env::set_var("VITALS_WEB_STATIC_DIR", &dir);
        dir
    })
    .clone()
}

async fn call(state: &Arc<AppState>, name: &str, args: Value) -> ToolOutcome {
    dispatch(name, args, state).await
}

fn value_of(outcome: ToolOutcome) -> Value {
    match outcome {
        ToolOutcome::Value(v) => v,
        ToolOutcome::Blocks(_) => panic!("unexpected blocks outcome"),
        ToolOutcome::Error {
            message,
            validation,
        } => panic!("unexpected error outcome: {message} (validation={validation})"),
    }
}

fn validation_error(outcome: ToolOutcome) -> (String, bool) {
    match outcome {
        ToolOutcome::Error {
            message,
            validation,
        } => (message, validation),
        ToolOutcome::Value(v) => panic!("expected validation error, got {v}"),
        ToolOutcome::Blocks(_) => panic!("expected validation error, got blocks"),
    }
}

async fn seed_block_rule(state: &Arc<AppState>, domain: &str, message: &str) {
    let mut conn = state.db.acquire().await.expect("conn");
    let now = now_local();
    conn.execute(
        "INSERT INTO conflict_rules \
         (rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, active, \
          created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            "hard_block".into(),
            domain.into(),
            SqlVal::Json(json!({})),
            domain.into(),
            SqlVal::Json(json!({})),
            "block".into(),
            message.to_string().into(),
            true.into(),
            now.into(),
            now.into(),
        ],
    )
    .await
    .expect("seed conflict rule");
    conn.commit().await.expect("commit conflict rule");
}

async fn set_module(state: &Arc<AppState>, key: &str, enabled: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    modules_service::set_module_enabled(&mut conn, None, key, enabled)
        .await
        .expect("toggle module");
    conn.commit().await.expect("commit module toggle");
}

fn day(y: i16, m: i8, d: i8) -> Date {
    Date::new(y, m, d).expect("date")
}

fn png_b64(color: [u8; 3], w: u32, h: u32) -> String {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(color));
    let mut buf = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut buf, image::ImageFormat::Png)
        .expect("encode png");
    base64::engine::general_purpose::STANDARD.encode(buf.into_inner())
}

// ── Weight ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn get_weight_logs_returns_active_weights_measurements_and_noise() {
    let state = test_state().await;

    let created = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "weight", "weight_kg": 89.5, "on_date": "2026-07-10"}),
        )
        .await,
    );
    assert_eq!(created["weight_kg"], 89.5);
    assert_eq!(created["source"], "mcp");
    assert_eq!(created["superseded"], false);
    assert_eq!(created["date"], "2026-07-10");
    assert!(created.get("domain").is_none());
    assert!(created.get("created_at").is_none());
    assert!(created.get("raw_payload_id").is_none());

    let _ = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "weight", "weight_kg": 88.0, "on_date": "2026-07-12"}),
        )
        .await,
    );

    let measured = value_of(
        call(
            &state,
            "save_weight",
            json!({
                "entry": "measurement", "on_date": "2026-07-10",
                "neck_cm": 38.0, "waist_cm": 85.0, "note": "tape"
            }),
        )
        .await,
    );
    assert_eq!(measured["waist_cm"], 85.0);
    assert!(measured["body_fat_pct_navy"].as_f64().unwrap_or(0.0) > 0.0);
    assert_eq!(measured["method"], "navy");
    assert!(measured.get("created_at").is_none());
    assert!(measured.get("domain").is_none());

    let noise = value_of(
        call(
            &state,
            "save_weight",
            json!({
                "entry": "noise_marker", "start_date": "2026-07-10",
                "end_date": "2026-07-12", "reason": "travel", "direction": "up"
            }),
        )
        .await,
    );
    assert_eq!(noise["reason"], "travel");
    assert_eq!(noise["direction"], "up");
    assert_eq!(noise["start_date"], "2026-07-10");

    let logs = value_of(call(&state, "get_weight_logs", json!({})).await);
    let weights = logs["weights"].as_array().expect("weights");
    assert_eq!(weights.len(), 2);
    assert_eq!(weights[0]["date"], "2026-07-12");
    assert_eq!(weights[1]["date"], "2026-07-10");
    assert_eq!(logs["measurements"].as_array().unwrap().len(), 1);
    assert_eq!(logs["measurements"][0]["note"], "tape");
    assert_eq!(
        logs["measurements"][0]["body_fat_pct_navy"],
        logs["measurements"][0]["body_fat_pct"]
    );
    assert_eq!(logs["noise_markers"].as_array().unwrap().len(), 1);
    assert!(logs["noise_markers"][0].get("domain").is_none());

    let filtered = value_of(
        call(
            &state,
            "get_weight_logs",
            json!({"start_date": "2026-07-11", "end_date": "2026-07-12"}),
        )
        .await,
    );
    assert_eq!(filtered["weights"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["weights"][0]["date"], "2026-07-12");
    assert_eq!(filtered["measurements"].as_array().unwrap().len(), 0);

    let limited = value_of(call(&state, "get_weight_logs", json!({"limit": 1})).await);
    assert_eq!(limited["weights"].as_array().unwrap().len(), 1);
    assert_eq!(limited["weights"][0]["date"], "2026-07-12");
}

#[tokio::test]
async fn save_weight_edit_is_partial_and_can_clear_note() {
    let state = test_state().await;
    let created = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "weight", "weight_kg": 95.0, "on_date": "2026-10-01", "note": "after dinner"}),
        )
        .await,
    );
    let id = created["id"].as_i64().unwrap();

    let fixed = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "weight", "record_id": id, "weight_kg": 90.5}),
        )
        .await,
    );
    assert_eq!(fixed["weight_kg"], 90.5);
    assert_eq!(fixed["date"], "2026-10-01");
    assert_eq!(fixed["note"], "after dinner");

    let cleared = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "weight", "record_id": id, "clear_note": true}),
        )
        .await,
    );
    assert!(cleared.get("note").is_none());
    assert_eq!(cleared["weight_kg"], 90.5);

    let moved = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "weight", "record_id": id, "on_date": "2026-10-02"}),
        )
        .await,
    );
    assert_eq!(moved["date"], "2026-10-02");

    let bad = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "weight", "record_id": moved["id"], "weight_kg": 900}),
        )
        .await,
    );
    assert!(bad["error"].as_str().unwrap_or("").contains("between"));

    // Measurement partial edit keeps fields not passed, keeping its date.
    let measured = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "measurement", "on_date": "2026-10-01", "neck_cm": 40.0, "waist_cm": 90.0}),
        )
        .await,
    );
    let mid = measured["id"].as_i64().unwrap();
    let edited = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "measurement", "record_id": mid, "waist_cm": 88.0}),
        )
        .await,
    );
    assert_eq!(edited["date"], "2026-10-01");
    assert_eq!(edited["waist_cm"], 88.0);
    assert_eq!(edited["neck_cm"], 40.0);

    let missing = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "measurement", "record_id": 9999, "waist_cm": 80.0}),
        )
        .await,
    );
    assert_eq!(missing, json!({"error": "Measurement 9999 not found"}));
}

#[tokio::test]
async fn save_weight_routing_and_validation_errors() {
    let state = test_state().await;

    let unknown = value_of(call(&state, "save_weight", json!({"entry": "bogus"})).await);
    let err = unknown["error"].as_str().unwrap_or("");
    assert!(err.contains("unknown entry 'bogus'"));
    assert!(err.contains("weight, measurement, noise_marker"));

    let unused = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "weight", "weight_kg": 80.0, "waist_cm": 90.0}),
        )
        .await,
    );
    assert!(unused["error"]
        .as_str()
        .unwrap_or("")
        .contains("does not take: waist_cm"));

    let missing = value_of(call(&state, "save_weight", json!({"entry": "weight"})).await);
    assert!(missing["error"]
        .as_str()
        .unwrap_or("")
        .contains("needs: weight_kg"));

    let noise_with_id = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "noise_marker", "record_id": 1, "start_date": "2026-07-10", "reason": "x"}),
        )
        .await,
    );
    assert!(noise_with_id["error"]
        .as_str()
        .unwrap_or("")
        .contains("does not take record_id"));

    let (msg, validation) = validation_error(
        call(
            &state,
            "get_weight_logs",
            json!({"start_date": "01.07.2026"}),
        )
        .await,
    );
    assert!(validation);
    assert_eq!(
        msg,
        "start_date must be a YYYY-MM-DD date, got '01.07.2026'"
    );

    let (msg, validation) = validation_error(
        call(
            &state,
            "save_weight",
            json!({"entry": "weight", "weight_kg": 80.0, "on_date": "вчера"}),
        )
        .await,
    );
    assert!(validation);
    assert!(msg.starts_with("on_date must be a YYYY-MM-DD date, got "));

    // update_measurement on_date parse error surfaces as validation too.
    let (msg, validation) = validation_error(
        call(
            &state,
            "save_weight",
            json!({"entry": "measurement", "record_id": 1, "on_date": "nope"}),
        )
        .await,
    );
    assert!(validation);
    assert!(msg.starts_with("on_date must be a YYYY-MM-DD date"));
}

#[tokio::test]
async fn save_weight_conflict_returns_blocked_payload_and_override_saves() {
    let state = test_state().await;
    seed_block_rule(&state, "weight", "Simulated weight block").await;

    let blocked = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "weight", "weight_kg": 80.0, "on_date": "2026-07-10"}),
        )
        .await,
    );
    assert_eq!(blocked["blocked"], true);
    assert_eq!(blocked["violations"][0]["severity"], "block");
    assert_eq!(
        blocked["violations"][0]["message"],
        "Simulated weight block"
    );
    assert_eq!(
        blocked["hint"],
        "Retry the same call with override=true to save anyway."
    );

    let logs = value_of(call(&state, "get_weight_logs", json!({})).await);
    assert_eq!(logs["weights"].as_array().unwrap().len(), 0);

    let saved = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "weight", "weight_kg": 80.0, "on_date": "2026-07-10", "override": true}),
        )
        .await,
    );
    assert_eq!(saved["weight_kg"], 80.0);
    assert_eq!(saved["source"], "mcp");

    // Measurement conflict + override.
    seed_block_rule(&state, "weight", "Tape block").await;
    let measured_blocked = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "measurement", "on_date": "2026-07-10", "waist_cm": 90.0}),
        )
        .await,
    );
    assert_eq!(measured_blocked["blocked"], true);
    let measured_saved = value_of(
        call(
            &state,
            "save_weight",
            json!({"entry": "measurement", "on_date": "2026-07-10", "waist_cm": 90.0, "override": true}),
        )
        .await,
    );
    assert_eq!(measured_saved["waist_cm"], 90.0);
}

// ── Body composition ──────────────────────────────────────────────────────────

#[tokio::test]
async fn log_body_scan_bridges_weight_and_reads_scan_and_history() {
    let state = test_state().await;
    let created = value_of(
        call(
            &state,
            "log_body_scan",
            json!({
                "metrics": [
                    {"metric_key": "body_fat_pct", "value": 18.5, "unit": "%"},
                    {"metric_key": "weight", "value": 80.0, "unit": "kg"}
                ],
                "on_date": "2026-06-10",
                "device": "InBody 770"
            }),
        )
        .await,
    );
    assert!(
        created.get("error").is_none(),
        "unexpected error: {created}"
    );
    assert_eq!(created["device"], "InBody 770");
    let scan_id = created["id"].as_i64().unwrap();
    let metrics = created["metrics"].as_array().unwrap();
    for metric in metrics {
        let obj = metric.as_object().expect("metric object");
        assert!(
            obj.values().all(|v| !v.is_null()),
            "body_comp metrics must omit unset fields instead of emitting nulls: {metric}"
        );
        assert!(
            metric["category"].is_string(),
            "category must be a concrete string: {metric}"
        );
    }
    let bf = metrics
        .iter()
        .find(|m| m["metric_key"] == "body_fat_pct")
        .expect("body fat metric");
    assert_eq!(bf["value"], 18.5);
    assert_eq!(bf["body_fat_pct_bia"], 18.5);
    assert_eq!(bf["method"], "bia");
    assert!(bf.get("created_at").is_none());

    let mut conn = state.db.acquire().await.expect("conn");
    let active = weight_service::get_active_weight(&mut conn, day(2026, 6, 10))
        .await
        .unwrap()
        .expect("active weight");
    assert_eq!(active.weight_kg, 80.0);
    assert_eq!(active.source, "body_scan");
    drop(conn);

    let listed = value_of(
        call(
            &state,
            "get_body_comp",
            json!({"start_date": "2026-06-01", "end_date": "2026-06-30"}),
        )
        .await,
    );
    let scans = listed["scans"].as_array().unwrap();
    assert_eq!(scans.len(), 1);
    assert_eq!(scans[0]["id"], scan_id);
    assert!(!scans[0]["metrics"].as_array().unwrap().is_empty());

    let one = value_of(call(&state, "get_body_comp", json!({"scan_id": scan_id})).await);
    assert_eq!(one["id"], scan_id);

    let history = value_of(
        call(
            &state,
            "get_body_comp",
            json!({"metric_key": "body_fat_pct"}),
        )
        .await,
    );
    let rows = history["history"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["value"], 18.5);
    assert_eq!(rows[0]["date"], "2026-06-10");

    let missing = value_of(call(&state, "get_body_comp", json!({"scan_id": 9999})).await);
    assert_eq!(missing, json!({"error": "Body scan 9999 not found"}));

    let extra = value_of(
        call(
            &state,
            "get_body_comp",
            json!({"scan_id": scan_id, "metric_key": "body_fat_pct"}),
        )
        .await,
    );
    assert_eq!(
        extra,
        json!({"error": "get_body_comp(scan_id) does not take: metric_key"})
    );
    let extra_limit = value_of(
        call(
            &state,
            "get_body_comp",
            json!({"metric_key": "body_fat_pct", "limit": 5}),
        )
        .await,
    );
    assert_eq!(
        extra_limit,
        json!({"error": "get_body_comp(metric_key) does not take: limit"})
    );
    let extra_segment = value_of(call(&state, "get_body_comp", json!({"segment": "trunk"})).await);
    assert_eq!(
        extra_segment,
        json!({"error": "get_body_comp does not take: segment"})
    );
}

#[tokio::test]
async fn log_body_scan_is_gated_and_handles_conflicts() {
    let state = test_state().await;
    set_module(&state, "body_comp", false).await;
    let refused = value_of(
        call(
            &state,
            "log_body_scan",
            json!({"metrics": [{"metric_key": "weight", "value": 80.0}], "on_date": "2026-06-10"}),
        )
        .await,
    );
    assert_eq!(refused, json!({"error": "module 'body_comp' is disabled"}));

    set_module(&state, "body_comp", true).await;
    seed_block_rule(&state, "body_comp", "Scan block").await;
    let blocked = value_of(
        call(
            &state,
            "log_body_scan",
            json!({"metrics": [{"metric_key": "weight", "value": 80.0}], "on_date": "2026-06-10"}),
        )
        .await,
    );
    assert_eq!(blocked["blocked"], true);
    let listed = value_of(state_scan_list(&state).await);
    assert_eq!(listed["scans"].as_array().unwrap().len(), 0);

    let saved = value_of(
        call(
            &state,
            "log_body_scan",
            json!({
                "metrics": [{"metric_key": "weight", "value": 80.0}],
                "on_date": "2026-06-10",
                "override": true
            }),
        )
        .await,
    );
    assert_eq!(saved["date"], "2026-06-10");

    let invalid = call(&state, "log_body_scan", json!({})).await;
    match invalid {
        ToolOutcome::Error { validation, .. } => assert!(validation),
        other => panic!("expected validation error, got {other:?}"),
    }
}

async fn state_scan_list(state: &Arc<AppState>) -> ToolOutcome {
    call(state, "get_body_comp", json!({})).await
}

// ── Photos ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn add_and_list_and_show_photos() {
    let root = static_root();
    let state = test_state().await;
    let added = value_of(
        call(
            &state,
            "add_photo",
            json!({"kind": "face", "image_base64": png_b64([200, 10, 10], 40, 30), "on_date": "2026-10-21", "note": "  day 3  "}),
        )
        .await,
    );
    assert_eq!(added["date"], "2026-10-21");
    assert_eq!(added["note"], "day 3");
    let url = added["url"].as_str().unwrap();
    assert!(url.starts_with("/static/uploads/"));
    let file_key = added["file_key"].as_str().unwrap();
    assert!(root.join(file_key).exists());
    for key in ["thumb_url", "screen_url"] {
        let rel = added[key].as_str().unwrap().trim_start_matches("/static/");
        assert!(root.join(rel).exists(), "missing derivative {rel}");
    }

    let face_list = value_of(call(&state, "get_photos", json!({"kind": "face"})).await);
    assert_eq!(face_list["photos"].as_array().unwrap().len(), 1);
    assert_eq!(face_list["photos"][0]["id"], added["id"]);
    let progress_list = value_of(call(&state, "get_photos", json!({"kind": "progress"})).await);
    assert_eq!(progress_list["photos"].as_array().unwrap().len(), 0);

    let progress = value_of(
        call(
            &state,
            "add_photo",
            json!({"kind": "progress", "image_base64": format!("data:image/png;base64,{}", png_b64([10, 10, 200], 40, 30))}),
        )
        .await,
    );
    assert_eq!(
        progress["date"],
        today_local().strftime("%Y-%m-%d").to_string()
    );
    let progress_list = value_of(call(&state, "get_photos", json!({"kind": "progress"})).await);
    assert_eq!(progress_list["photos"].as_array().unwrap().len(), 1);
    assert_eq!(progress_list["photos"][0]["id"], progress["id"]);

    let shown = call(
        &state,
        "get_photos",
        json!({"kind": "face", "photo_id": added["id"], "max_px": 300}),
    )
    .await;
    let blocks = match shown {
        ToolOutcome::Blocks(blocks) => blocks,
        other => panic!("expected blocks, got {other:?}"),
    };
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[1]["type"], "image");
    assert_eq!(blocks[1]["mimeType"], "image/jpeg");
    let meta: Value = serde_json::from_str(blocks[0]["text"].as_str().unwrap()).expect("meta json");
    assert_eq!(meta["id"], added["id"]);
    let jpeg = base64::engine::general_purpose::STANDARD
        .decode(blocks[1]["data"].as_str().unwrap())
        .expect("image base64");
    assert!(jpeg.starts_with(&[0xFF, 0xD8]), "jpeg magic");
}

#[tokio::test]
async fn photo_errors_and_gates() {
    let state = test_state().await;
    let bad_b64 = value_of(
        call(
            &state,
            "add_photo",
            json!({"kind": "face", "image_base64": "%%%"}),
        )
        .await,
    );
    assert!(bad_b64["error"].as_str().unwrap_or("").contains("base64"));

    let not_image = base64::engine::general_purpose::STANDARD.encode(b"<svg onload=alert(1)>");
    let bad_image = value_of(
        call(
            &state,
            "add_photo",
            json!({"kind": "face", "image_base64": not_image}),
        )
        .await,
    );
    assert!(bad_image["error"].as_str().unwrap_or("").contains("image"));

    let bad_kind = value_of(
        call(
            &state,
            "add_photo",
            json!({"kind": "selfie", "image_base64": png_b64([1, 2, 3], 10, 10)}),
        )
        .await,
    );
    assert!(bad_kind["error"].as_str().unwrap_or("").contains("kind"));

    set_module(&state, "skincare", false).await;
    let disabled = value_of(
        call(
            &state,
            "add_photo",
            json!({"kind": "face", "image_base64": png_b64([1, 2, 3], 10, 10)}),
        )
        .await,
    );
    assert_eq!(disabled, json!({"error": "module 'skincare' is disabled"}));
    let progress = value_of(
        call(
            &state,
            "add_photo",
            json!({"kind": "progress", "image_base64": png_b64([1, 2, 3], 10, 10)}),
        )
        .await,
    );
    assert!(progress["id"].as_i64().is_some());

    let face_list = value_of(call(&state, "get_photos", json!({"kind": "face"})).await);
    assert_eq!(face_list, json!({"error": "module 'skincare' is disabled"}));
    let bad_kind_list = value_of(call(&state, "get_photos", json!({"kind": "nope"})).await);
    assert_eq!(
        bad_kind_list,
        json!({"error": "kind must be one of face, progress"})
    );
    set_module(&state, "skincare", true).await;

    let missing = value_of(
        call(
            &state,
            "get_photos",
            json!({"kind": "face", "photo_id": 999}),
        )
        .await,
    );
    assert_eq!(missing, json!({"error": "face photo 999 not found"}));

    let extra = value_of(
        call(
            &state,
            "get_photos",
            json!({"kind": "progress", "photo_id": progress["id"], "limit": 5}),
        )
        .await,
    );
    assert_eq!(
        extra,
        json!({"error": "get_photos(photo_id) does not take: limit"})
    );
    let extra_list = value_of(
        call(
            &state,
            "get_photos",
            json!({"kind": "progress", "max_px": 100}),
        )
        .await,
    );
    assert_eq!(
        extra_list,
        json!({"error": "get_photos does not take: max_px"})
    );

    // Missing file / damaged file are reported in metadata, not raised.
    let root = static_root();
    let file_key = progress["file_key"].as_str().unwrap();
    std::fs::write(root.join(file_key), b"not an image").expect("damage file");
    let damaged = value_of(
        call(
            &state,
            "get_photos",
            json!({"kind": "progress", "photo_id": progress["id"]}),
        )
        .await,
    );
    assert!(damaged["error"].as_str().unwrap_or("").contains("rendered"));
    std::fs::remove_file(root.join(file_key)).expect("remove file");
    let gone = value_of(
        call(
            &state,
            "get_photos",
            json!({"kind": "progress", "photo_id": progress["id"]}),
        )
        .await,
    );
    assert_eq!(gone["error"], "the file is missing on disk");
    assert_eq!(gone["id"], progress["id"]);
}

#[tokio::test]
async fn get_photos_progress_orders_same_date_by_id_desc_and_limits() {
    let _root = static_root();
    let state = test_state().await;
    let b64 = png_b64([12, 34, 56], 40, 30);
    let mut ids = Vec::new();
    for day in ["2026-08-02", "2026-08-02", "2026-08-02"] {
        let added = value_of(
            call(
                &state,
                "add_photo",
                json!({"kind": "progress", "image_base64": b64, "on_date": day}),
            )
            .await,
        );
        ids.push(added["id"].as_i64().expect("id"));
    }
    let second_day = value_of(
        call(
            &state,
            "add_photo",
            json!({"kind": "progress", "image_base64": b64, "on_date": "2026-08-01"}),
        )
        .await,
    );
    let older_id = second_day["id"].as_i64().expect("id");

    let listed = value_of(call(&state, "get_photos", json!({"kind": "progress"})).await);
    let got: Vec<i64> = listed["photos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_i64().unwrap())
        .collect();
    assert_eq!(
        got,
        vec![ids[2], ids[1], ids[0], older_id],
        "same-date progress photos must be newest id first"
    );

    let limited = value_of(
        call(
            &state,
            "get_photos",
            json!({"kind": "progress", "start_date": "2026-08-02", "end_date": "2026-08-02", "limit": 2}),
        )
        .await,
    );
    let limited_ids: Vec<i64> = limited["photos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_i64().unwrap())
        .collect();
    assert_eq!(limited_ids, vec![ids[2], ids[1]]);
}
