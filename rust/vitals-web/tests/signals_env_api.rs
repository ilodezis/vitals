//! Integration tests for `/api/v1/{signals,timeline,environment,alerts}`.

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::Router;
use jiff::civil::date;
use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::alerts_service;
use vitals_core::db::DbRowHelpers;
use vitals_runtime::AppState;
use vitals_settings::modules_service;
use vitals_signals::signals_service;
use vitals_web::test_support::{get_authed, post_json_authed, send, session_cookie, test_state};

async fn set_module(state: &Arc<AppState>, key: &str, enabled: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    modules_service::set_module_enabled(&mut conn, Some(&state.redis), key, enabled)
        .await
        .expect("toggle");
    conn.commit().await.expect("commit");
}

async fn request(
    app: &Router,
    state: &AppState,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let cookie = session_cookie(state);
    let payload = body.map(|v| Body::from(v.to_string()));
    let (status, _, bytes) = send(
        app,
        method,
        path,
        payload,
        &[
            ("cookie", cookie.as_str()),
            ("content-type", "application/json"),
        ],
    )
    .await;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn anon_status(app: &Router, method: Method, path: &str) -> (StatusCode, Value) {
    let (status, _, bytes) = send(app, method, path, None, &[]).await;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

// ── Signals ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn signals_auth_gate_and_camel_case_lifecycle() {
    let state = test_state().await;
    let app = vitals_web::build_app(state.clone());

    let (status, body) = anon_status(&app, Method::GET, "/api/v1/signals").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, json!({"error": "unauthenticated"}));

    set_module(&state, "signals", false).await;
    let (status, body) = get_authed(&app, &state, "/api/v1/signals").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "module_disabled"}));

    // The write endpoints are gated too.
    let (status, body) = request(
        &app,
        &state,
        Method::POST,
        "/api/v1/signals/some-batch/misparse",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "module_disabled"}));

    set_module(&state, "signals", true).await;

    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    let rows = signals_service::create_signals(
        &mut conn,
        &[json!({
            "kind": "symptom",
            "key": "headache",
            "note": "Голова раскалывается",
        })],
        Some(date(2026, 9, 29)),
        "telegram",
        None,
        Some("batch-123"),
    )
    .await
    .expect("create");
    conn.commit().await.expect("commit");
    drop(conn);
    let signal_id = rows[0].id;

    let (status, data) = get_authed(&app, &state, "/api/v1/signals").await;
    assert_eq!(status, StatusCode::OK);
    assert!(data["totalCount"].as_i64().unwrap() >= 1);
    assert_eq!(data["misparseCount"], 0);
    assert!(data.get("total_count").is_none());
    let found = data["signals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == signal_id)
        .expect("signal in feed");
    assert_eq!(found["rawKey"], "headache");
    assert_eq!(found["batchId"], "batch-123");
    assert_eq!(found["misparse"], false);
    let freq = data["frequency"].as_array().unwrap();
    assert!(freq
        .iter()
        .any(|f| f["key"] == "headache" && f["count"] == 1));

    // Mark misparse: still present in the feed, flagged.
    let (status, marked) = request(
        &app,
        &state,
        Method::POST,
        "/api/v1/signals/batch-123/misparse",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(marked, json!({"ok": true, "count": 1}));

    let (_, data) = get_authed(&app, &state, "/api/v1/signals").await;
    assert_eq!(data["misparseCount"], 1);
    let found = data["signals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == signal_id)
        .expect("signal still in feed");
    assert_eq!(found["misparse"], true);

    // Delete removes it completely; a second delete is not_found.
    let (status, _) = request(
        &app,
        &state,
        Method::DELETE,
        &format!("/api/v1/signals/{signal_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, data) = get_authed(&app, &state, "/api/v1/signals").await;
    assert!(!data["signals"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == signal_id));

    let (status, body) = request(
        &app,
        &state,
        Method::DELETE,
        &format!("/api/v1/signals/{signal_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "not_found"}));
}

// ── Timeline ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn timeline_gate_and_annotation_crud() {
    let state = test_state().await;
    let app = vitals_web::build_app(state.clone());

    let (status, _) = anon_status(&app, Method::GET, "/api/v1/timeline").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    set_module(&state, "timeline", false).await;
    let (status, body) = get_authed(&app, &state, "/api/v1/timeline").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "module_disabled"}));
    let (status, _) = request(
        &app,
        &state,
        Method::POST,
        "/api/v1/timeline/annotations",
        Some(json!({"title": "x", "date": "2026-09-29"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    set_module(&state, "timeline", true).await;

    // Create with camelCase body.
    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/timeline/annotations",
        &json!({
            "title": "Поездка в горы",
            "date": "2026-09-29",
            "endDate": "2026-10-02",
            "kind": "travel",
            "domain": "timeline",
            "note": "Акклиматизация",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let ann_id = created["id"].as_i64().expect("id");

    let (status, data) = get_authed(&app, &state, "/api/v1/timeline").await;
    assert_eq!(status, StatusCode::OK);
    assert!(data["manualCount"].as_i64().unwrap() >= 1);
    assert!(data.get("manual_count").is_none());
    let found = data["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == ann_id)
        .expect("event");
    assert_eq!(found["title"], "Поездка в горы");
    assert_eq!(found["kind"], "travel");
    assert_eq!(found["endDate"], "2026-10-02");
    assert_eq!(found["manual"], true);
    assert_eq!(found["ref"], format!("annotation:{ann_id}"));

    // Filter by domain.
    let (status, filtered) = get_authed(&app, &state, "/api/v1/timeline?domain=timeline").await;
    assert_eq!(status, StatusCode::OK);
    assert!(filtered["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["id"] == ann_id));

    // Patch keeps omitted fields.
    let (status, updated) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("/api/v1/timeline/annotations/{ann_id}"),
        &json!({"title": "Поездка на Кавказ", "note": "Высота 2000м"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["title"], "Поездка на Кавказ");
    assert_eq!(updated["detail"], "Высота 2000м");
    assert_eq!(updated["date"], "2026-09-29");
    assert_eq!(updated["endDate"], "2026-10-02");
    assert_eq!(updated["kind"], "travel");
    assert_eq!(updated["tone"], "warn");
    assert_eq!(updated["dom"], "timeline");
    assert_eq!(updated["manual"], true);
    assert_eq!(updated["source"], "manual");
    assert_eq!(updated["ref"], format!("annotation:{ann_id}"));

    // Validation errors.
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/timeline/annotations",
        &json!({"title": "  ", "date": "2026-09-29"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");
    assert_eq!(body["message"], "title is required");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/timeline/annotations",
        &json!({"title": "x", "date": "not-a-date"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/timeline/annotations",
        &json!({"title": 123, "date": "2026-09-29"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["detail"].is_array());

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("/api/v1/timeline/annotations/{ann_id}"),
        &json!({"title": "   "}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["message"], "title cannot be empty");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        "/api/v1/timeline/annotations/99999",
        &json!({"title": "nope"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "not_found"}));

    // Delete.
    let (status, _) = request(
        &app,
        &state,
        Method::DELETE,
        &format!("/api/v1/timeline/annotations/{ann_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, data) = get_authed(&app, &state, "/api/v1/timeline").await;
    assert!(!data["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["id"] == ann_id));
    let (status, body) = request(
        &app,
        &state,
        Method::DELETE,
        &format!("/api/v1/timeline/annotations/{ann_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "not_found"}));
}

// ── Environment ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn environment_auth_and_module_gate() {
    let state = test_state().await;
    let app = vitals_web::build_app(state.clone());

    for path in [
        "/api/v1/environment/live",
        "/api/v1/environment/series",
        "/api/v1/environment/settings",
        "/api/v1/environment/day/2026-10-05",
        "/api/v1/environment/night/2026-10-05",
    ] {
        let (status, _) = anon_status(&app, Method::GET, path).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let (status, _) = anon_status(&app, Method::POST, "/api/v1/environment/station/check").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    set_module(&state, "environment", false).await;
    for path in [
        "/api/v1/environment/live",
        "/api/v1/environment/series",
        "/api/v1/environment/settings",
    ] {
        let (status, body) = get_authed(&app, &state, path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(body, json!({"error": "module_disabled"}), "{path}");
    }
    let (status, _) = request(
        &app,
        &state,
        Method::POST,
        "/api/v1/environment/station/check",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = request(
        &app,
        &state,
        Method::PUT,
        "/api/v1/environment/settings",
        Some(json!({"co2_warn": 1100})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn environment_empty_live_and_station_check() {
    let state = test_state().await;
    let app = vitals_web::build_app(state.clone());
    vitals_core::runtime_settings::set_env("VITALS_ENV_STATION_URL", "");

    let (status, body) = get_authed(&app, &state, "/api/v1/environment/live").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["configured"], false);
    assert_eq!(body["station"]["status"], "never");
    assert!(body["station"].get("last_seen_at").is_some());
    assert_eq!(body["now"]["co2_zone"], "none");
    assert!(body["now"]["co2_ppm"].is_null());
    assert_eq!(body["now"]["co2_trend_ppm_per_h"], Value::Null);
    assert_eq!(body["thresholds"]["co2_warn"], 1000);
    assert_eq!(body["thresholds"]["co2_bad"], 1400);
    assert!(body["thresholds"].get("co2_good_max").is_none());

    let (status, body) = request(
        &app,
        &state,
        Method::POST,
        "/api/v1/environment/station/check",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"ok": false, "status": "never", "error": "not_configured"})
    );
}

#[tokio::test]
async fn environment_settings_round_trip_and_clamp() {
    let state = test_state().await;
    let app = vitals_web::build_app(state.clone());

    let (status, got) = get_authed(&app, &state, "/api/v1/environment/settings").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got["co2_ok_max"], 800);
    assert_eq!(got["co2_bad"], 1400);
    assert_eq!(
        got["night_window"],
        json!({"start": "00:00", "end": "12:00"})
    );
    assert_eq!(got["alerts_enabled"], true);
    assert_eq!(got["alert_telegram"], true);
    assert!(got.get("co2_good_max").is_none());

    let (status, saved) = request(
        &app,
        &state,
        Method::PUT,
        "/api/v1/environment/settings",
        Some(json!({
            "co2_warn": 1100,
            "night_window": {"start": "23:00", "end": "09:00"},
            "alert_telegram": false,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["co2_warn"], 1100);
    assert_eq!(saved["co2_bad"], 1400);
    assert_eq!(saved["alert_telegram"], false);
    assert_eq!(saved["alerts_enabled"], true);
    assert_eq!(
        saved["night_window"],
        json!({"start": "23:00", "end": "09:00"})
    );

    let (_, got_again) = get_authed(&app, &state, "/api/v1/environment/settings").await;
    assert_eq!(got_again, saved);

    // Partial window patch keeps the untouched end.
    let (status, partial) = request(
        &app,
        &state,
        Method::PUT,
        "/api/v1/environment/settings",
        Some(json!({"night_window": {"start": "22:30"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        partial["night_window"],
        json!({"start": "22:30", "end": "09:00"})
    );

    // Out of range is clamped, across CO2 zones too.
    let (status, clamped) = request(
        &app,
        &state,
        Method::PUT,
        "/api/v1/environment/settings",
        Some(json!({"co2_warn": 99999, "temp_day_max": 900})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(clamped["co2_warn"], 5000);
    assert_eq!(clamped["temp_day_max"], 45.0);

    let (status, body) = request(
        &app,
        &state,
        Method::PUT,
        "/api/v1/environment/settings",
        Some(json!({"co2_warn": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["detail"].is_array());

    let (status, body) = request(
        &app,
        &state,
        Method::PUT,
        "/api/v1/environment/settings",
        Some(json!({"night_window": {"start": 5}})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["detail"].is_array());
}

#[tokio::test]
async fn environment_series_day_and_night_shapes() {
    let state = test_state().await;
    let app = vitals_web::build_app(state.clone());

    for query in ["hours=0", "hours=169", "resolution=second", "hours=x"] {
        let (status, _) = anon_status(&app, Method::GET, "/api/v1/environment/series").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) =
            get_authed(&app, &state, &format!("/api/v1/environment/series?{query}")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
    }

    let (status, day) = get_authed(&app, &state, "/api/v1/environment/series?hours=24").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(day["resolution"], "minute");
    assert_eq!(day["points"], json!([]));
    assert_eq!(day["coverage_pct"], 0.0);
    assert_eq!(day["thresholds"]["co2_warn"], 1000);
    assert!(day["window"]["start"].as_str().unwrap().ends_with('Z'));
    assert!(day["window"]["end"].as_str().unwrap().ends_with('Z'));

    let (_, long) = get_authed(
        &app,
        &state,
        "/api/v1/environment/series?hours=72&resolution=minute",
    )
    .await;
    assert_eq!(long["resolution"], "hour");
    let (_, short) = get_authed(
        &app,
        &state,
        "/api/v1/environment/series?hours=1&resolution=raw",
    )
    .await;
    assert_eq!(short["resolution"], "raw");

    let (status, body) = get_authed(&app, &state, "/api/v1/environment/day/2026-10-05").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["summary"]["date"], "2026-10-05");
    assert!(body["summary"]["window"]["basis"].is_null());
    assert_eq!(body["summary"]["samples"], 0);
    assert_eq!(body["series"], json!([]));
    assert_eq!(body["thresholds"]["co2_ok_max"], 800);
    assert!(body["summary"]["window"]["start"]
        .as_str()
        .unwrap()
        .ends_with('Z'));

    let (status, body) = get_authed(&app, &state, "/api/v1/environment/night/2026-10-05").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["summary"]["window"]["basis"], "clock");
    assert_eq!(body["summary"]["samples"], 0);
    assert_eq!(body["series"], json!([]));

    let (status, _) = get_authed(&app, &state, "/api/v1/environment/day/not-a-date").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = get_authed(&app, &state, "/api/v1/environment/night/not-a-date").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

// ── Alerts ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn alerts_auth_read_filter_resolve_override_and_resolve_all() {
    let state = test_state().await;
    let app = vitals_web::build_app(state.clone());

    let (status, body) = anon_status(&app, Method::GET, "/api/v1/alerts").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, json!({"error": "unauthenticated"}));

    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    let raised = alerts_service::raise_alert(
        &mut conn,
        "weight",
        "warn",
        "Вес подскочил",
        "test_weight_spike",
        "weight:2026-09-29",
        false,
    )
    .await
    .expect("raise");
    let alert_id = raised.int("id").unwrap();
    let block =
        alerts_service::raise_alert(&mut conn, "weight", "block", "Конфликт", "kept", "", false)
            .await
            .expect("raise block");
    let block_id = block.int("id").unwrap();
    let labs = alerts_service::raise_alert(
        &mut conn,
        "labs",
        "warn",
        "Калий низкий",
        "lab_alert",
        "",
        false,
    )
    .await
    .expect("raise labs");
    let labs_id = labs.int("id").unwrap();
    conn.commit().await.expect("commit");
    drop(conn);

    let (status, data) = get_authed(&app, &state, "/api/v1/alerts").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        data["count"].as_i64().unwrap(),
        data["alerts"].as_array().unwrap().len() as i64
    );
    let found = data["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == alert_id)
        .expect("alert");
    assert_eq!(found["domain"], "weight");
    assert_eq!(found["severity"], "warn");
    assert_eq!(found["alertKey"], "test_weight_spike");
    assert_eq!(found["entityRef"], "weight:2026-09-29");
    assert_eq!(found["message"], "Вес подскочил");
    assert!(found["createdAt"].is_string());
    assert!(found["resolvedAt"].is_null());
    assert_eq!(found["overridden"], false);
    assert!(found.get("alert_key").is_none());

    let (_, filtered) = get_authed(&app, &state, "/api/v1/alerts?domain=weight").await;
    let domains: Vec<&str> = filtered["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["domain"].as_str().unwrap())
        .collect();
    assert!(domains.iter().all(|d| *d == "weight"));
    assert_eq!(filtered["count"], 2);

    // Resolve one.
    let (status, body) = request(
        &app,
        &state,
        Method::POST,
        &format!("/api/v1/alerts/{alert_id}/resolve"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"ok": true, "id": alert_id}));

    // Missing alert ID returns 404 instead of false 200 OK.
    let (status, body) = request(
        &app,
        &state,
        Method::POST,
        "/api/v1/alerts/999999/resolve",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "not_found"}));
    let (status, body) = request(
        &app,
        &state,
        Method::POST,
        "/api/v1/alerts/999999/override",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "not_found"}));
    let (_, data) = get_authed(&app, &state, "/api/v1/alerts").await;
    assert!(!data["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["id"] == alert_id));

    // Override marks it without removing it.
    let (status, body) = request(
        &app,
        &state,
        Method::POST,
        &format!("/api/v1/alerts/{block_id}/override"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"ok": true, "id": block_id}));
    let (_, data) = get_authed(&app, &state, "/api/v1/alerts?domain=weight").await;
    let block = data["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == block_id)
        .expect("block still active");
    assert_eq!(block["overridden"], true);

    // Resolve-all clears one domain only.
    let (status, body) = request(
        &app,
        &state,
        Method::POST,
        "/api/v1/alerts/resolve-all?domain=weight",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"ok": true}));
    let (_, data) = get_authed(&app, &state, "/api/v1/alerts").await;
    let remaining: Vec<i64> = data["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_i64().unwrap())
        .collect();
    assert_eq!(remaining, vec![labs_id]);

    let (status, _) = request(
        &app,
        &state,
        Method::POST,
        "/api/v1/alerts/resolve-all",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, data) = get_authed(&app, &state, "/api/v1/alerts").await;
    assert_eq!(data["alerts"], json!([]));
    assert_eq!(data["count"], 0);
}
