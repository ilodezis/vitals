//! Integration tests for `/api/v1/weight` — dashboard, measures, noise markers,
//! photos, body-composition scans and weight logs.

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::Router;
use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Value};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::{Db, DbRowHelpers, SqlVal};
use vitals_core::enums::Source;
use vitals_core::i18n;
use vitals_core::migrate::migrate;
use vitals_core::raw_payload_service;
use vitals_core::timeutils::{now_local, today_local};
use vitals_runtime::{AppState, RedisHandle};
use vitals_settings::modules_service;
use vitals_web::build_app;
use vitals_web::test_support::{
    get_authed, post_json_authed, send, session_cookie, test_state, TEST_PASSWORD_HASH,
    TEST_SESSION_SECRET, TEST_USERNAME,
};
use vitals_weight::weight_service;

const WEIGHT: &str = "/api/v1/weight";

fn static_root() -> PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let dir =
            std::env::temp_dir().join(format!("vitals-web-weight-tests-{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("uploads"));
        std::env::set_var("VITALS_WEB_STATIC_DIR", &dir);
        dir
    })
    .clone()
}

async fn fresh_app() -> (Arc<AppState>, Router) {
    let state = test_state().await;
    vitals_core::conflict_registrations::register_all_resolvers();
    let app = build_app(state.clone());
    (state, app)
}

async fn set_module(state: &AppState, key: &str, enabled: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    modules_service::set_module_enabled(&mut conn, Some(&state.redis), key, enabled)
        .await
        .expect("set module");
    conn.commit().await.expect("commit module toggle");
}

async fn seed_block_rule(state: &AppState, domain: &str, message: &str) {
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

struct Multipart {
    boundary: &'static str,
    buf: Vec<u8>,
}

impl Multipart {
    fn new() -> Self {
        Self {
            boundary: "----vitalsWeightTestBoundary",
            buf: Vec::new(),
        }
    }

    fn text(mut self, name: &str, value: &str) -> Self {
        let part = format!(
            "--{}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n",
            self.boundary, name, value
        );
        self.buf.extend_from_slice(part.as_bytes());
        self
    }

    fn file(mut self, name: &str, filename: &str, content_type: &str, data: &[u8]) -> Self {
        let head = format!(
            "--{}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
            self.boundary, name, filename, content_type
        );
        self.buf.extend_from_slice(head.as_bytes());
        self.buf.extend_from_slice(data);
        self.buf.extend_from_slice(b"\r\n");
        self
    }

    fn build(mut self) -> (String, Vec<u8>) {
        self.buf
            .extend_from_slice(format!("--{}--\r\n", self.boundary).as_bytes());
        (
            format!("multipart/form-data; boundary={}", self.boundary),
            self.buf,
        )
    }
}

async fn send_multipart(
    app: &Router,
    state: &AppState,
    method: Method,
    path: &str,
    mp: Multipart,
) -> (StatusCode, Value) {
    let (ct, body) = mp.build();
    let cookie = session_cookie(state);
    let headers = [("content-type", ct.as_str()), ("cookie", cookie.as_str())];
    let (status, _, bytes) = send(app, method, path, Some(Body::from(body)), &headers).await;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn delete_authed(app: &Router, state: &AppState, path: &str) -> (StatusCode, Value) {
    let cookie = session_cookie(state);
    let (status, _, bytes) = send(
        app,
        Method::DELETE,
        path,
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

fn png_bytes(color: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(20, 10, image::Rgb(color));
    let mut cursor = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .expect("encode png");
    cursor.into_inner()
}

fn day(y: i16, m: i8, d: i8) -> Date {
    Date::new(y, m, d).expect("date")
}

async fn state_with_llm(base_url: String) -> Arc<AppState> {
    let db = Db::connect_memory().await.expect("db");
    migrate(&db).await.expect("migrate");
    if let Ok(mut conn) = db.acquire().await {
        let _ = conn
            .execute(
                "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                vec![
                    "ui_language".into(),
                    SqlVal::Json(json!("ru")),
                ],
            )
            .await;
        let _ = conn.commit().await;
    }
    let mut core = CoreConfig::defaults();
    core.database_url = "sqlite::memory:".to_string();
    core.openrouter_api_key = "test-key".to_string();
    core.openrouter_base_url = base_url;
    let web = WebConfig {
        session_secret: TEST_SESSION_SECRET.to_string(),
        auth_username: TEST_USERNAME.to_string(),
        auth_password_hash: TEST_PASSWORD_HASH.to_string(),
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

async fn spawn_llm_server(content: String) -> String {
    let app = Router::new().route(
        "/api/v1/chat/completions",
        axum::routing::post(move || {
            let content = content.clone();
            async move {
                axum::Json(json!({
                    "choices": [{
                        "message": {"role": "assistant", "content": content},
                        "finish_reason": "stop"
                    }]
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock llm");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/api/v1")
}

// ── Auth & dashboard ──────────────────────────────────────────────────────────

#[tokio::test]
async fn weight_routes_require_auth() {
    let (_state, app) = fresh_app().await;
    for (method, path) in [
        (Method::GET, WEIGHT.to_string()),
        (Method::POST, format!("{WEIGHT}/logs")),
        (Method::PATCH, format!("{WEIGHT}/measures/1")),
        (Method::DELETE, format!("{WEIGHT}/logs/1")),
        (Method::POST, format!("{WEIGHT}/photos")),
        (Method::POST, format!("{WEIGHT}/body-scans/upload")),
    ] {
        let (status, _, bytes) = send(&app, method.clone(), &path, None, &[]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(body, json!({"error": "unauthenticated"}));
    }
}

#[tokio::test]
async fn weight_dashboard_empty_shape_and_history() {
    let (state, app) = fresh_app().await;
    let (status, body) = get_authed(&app, &state, WEIGHT).await;
    assert_eq!(status, StatusCode::OK);
    let keys: std::collections::BTreeSet<&str> = body
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    let expected: std::collections::BTreeSet<&str> = [
        "latest_kg",
        "latest_date",
        "average7",
        "week_delta_kg",
        "week_delta_tone",
        "weight_phase",
        "body_fat_pct",
        "body_fat_source",
        "body_fat_date",
        "drug",
        "weighings",
        "trend",
        "dose_phases",
        "history",
        "pace",
        "last_scan",
    ]
    .into_iter()
    .collect();
    assert_eq!(keys, expected);
    assert!(body["latest_kg"].is_null());
    assert_eq!(body["weighings"], json!([]));
    assert_eq!(body["trend"], json!([]));
    assert_eq!(body["history"], json!([]));

    let today = today_local();
    {
        let mut conn = state.db.acquire().await.expect("conn");
        weight_service::log_weight(
            &mut conn,
            today,
            86.5,
            Source::GarminApi.as_str(),
            None,
            None,
            false,
        )
        .await
        .expect("garmin");
        weight_service::log_weight(
            &mut conn,
            today,
            86.0,
            Source::Manual.as_str(),
            None,
            Some("Morning reading"),
            false,
        )
        .await
        .expect("manual");
        conn.commit().await.expect("commit weights");
    }
    let (status, body) = get_authed(&app, &state, WEIGHT).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["latest_kg"], 86.0);
    assert_eq!(body["latest_date"], today.strftime("%Y-%m-%d").to_string());
    let history = body["history"].as_array().unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0]["superseded"], false);
    assert_eq!(history[0]["source"], "manual");
    assert_eq!(history[0]["note"], "Morning reading");
    assert_eq!(history[1]["superseded"], true);
    assert_eq!(history[1]["source"], "garmin");
    assert_eq!(history[1]["superseded_by"], "manual");

    let (status, measures) = get_authed(&app, &state, &format!("{WEIGHT}/measures")).await;
    assert_eq!(status, StatusCode::OK);
    let keys: std::collections::BTreeSet<&str> = measures
        .as_object()
        .expect("measures object")
        .keys()
        .map(String::as_str)
        .collect();
    let expected: std::collections::BTreeSet<&str> = [
        "latest_kg",
        "average7",
        "body_fat_pct",
        "body_fat_source",
        "body_fat_date",
        "body_fat_secondary",
        "week_delta_kg",
        "height_cm",
        "sex",
        "body_comp_enabled",
        "llm_configured",
        "headline_metrics",
        "measurements",
        "scans",
        "photos",
        "noise_markers",
    ]
    .into_iter()
    .collect();
    assert_eq!(keys, expected);
    assert_eq!(measures["latest_kg"], 86.0);
}

// ── Weight logs ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn weight_logs_crud_priority_validation_and_delete_restores_garmin() {
    let (state, app) = fresh_app().await;
    let logs = format!("{WEIGHT}/logs");
    let today = today_local();

    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &logs,
        &json!({"date": today.strftime("%Y-%m-%d").to_string(), "weight_kg": 86.1, "note": "утром"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["created"], true);
    let id = created["id"].as_i64().expect("id");
    assert_eq!(created.as_object().unwrap().len(), 2);

    let (status, again) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &logs,
        &json!({"date": today.strftime("%Y-%m-%d").to_string(), "weight_kg": 86.1}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(again, json!({"id": id, "created": false}));

    // Manual outranks Garmin for the day.
    let garmin_day = day(2026, 6, 1);
    {
        let mut conn = state.db.acquire().await.expect("conn");
        weight_service::log_weight(
            &mut conn,
            garmin_day,
            86.9,
            Source::GarminApi.as_str(),
            None,
            None,
            false,
        )
        .await
        .expect("garmin seed");
        conn.commit().await.expect("commit garmin seed");
    }
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &logs,
        &json!({"date": "2026-06-01", "weight_kg": 86.1}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    {
        let mut conn = state.db.acquire().await.expect("conn");
        let active = weight_service::get_active_weight(&mut conn, garmin_day)
            .await
            .unwrap()
            .expect("active");
        assert_eq!(active.source, Source::Manual.as_str());
        let rows = weight_service::list_active_weights(&mut conn, None, None)
            .await
            .unwrap();
        assert!(rows
            .iter()
            .any(|r| r.date == garmin_day && r.source == "manual"));
    }

    let (status, invalid) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &logs,
        &json!({"date": "2026-06-03", "weight_kg": 900}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(invalid["error"], "invalid");
    assert!(invalid["message"]
        .as_str()
        .unwrap_or("")
        .contains("weight_kg"));

    let (status, malformed) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &logs,
        &json!({"date": "not-a-date", "weight_kg": "heavy"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(malformed["detail"].is_array());

    // PATCH only changes what is sent; explicit note null clears.
    let (status, patched) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{logs}/{id}"),
        &json!({"weight_kg": 85.7}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched, json!({"id": id}));
    {
        let mut conn = state.db.acquire().await.expect("conn");
        let row = weight_service::get_weight_log(&mut conn, id)
            .await
            .unwrap()
            .expect("row");
        assert_eq!((row.weight_kg, row.note.as_deref()), (85.7, Some("утром")));
        assert_eq!(row.date, today);
    }
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{logs}/{id}"),
        &json!({"note": null}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    {
        let mut conn = state.db.acquire().await.expect("conn");
        let row = weight_service::get_weight_log(&mut conn, id)
            .await
            .unwrap()
            .expect("row");
        assert!(row.note.is_none());
        assert_eq!(row.weight_kg, 85.7);
    }

    let (status, missing) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{logs}/9999"),
        &json!({"weight_kg": 85.0}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing, json!({"error": "not_found"}));

    // Deleting the manual reading brings the Garmin import back.
    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &logs,
        &json!({"date": "2026-06-02", "weight_kg": 86.1}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let manual_id = created["id"].as_i64().expect("id");
    {
        let mut conn = state.db.acquire().await.expect("conn");
        weight_service::log_weight(
            &mut conn,
            day(2026, 6, 2),
            86.9,
            Source::GarminApi.as_str(),
            None,
            None,
            false,
        )
        .await
        .expect("seed garmin after?");
        conn.commit().await.expect("commit garmin seed");
    }
    // Garmin was seeded after manual: it stays superseded; instead test direct
    // delete of the manual API row on a date that had Garmin first.
    let garmin_first_day = day(2026, 6, 4);
    {
        let mut conn = state.db.acquire().await.expect("conn");
        weight_service::log_weight(
            &mut conn,
            garmin_first_day,
            86.9,
            Source::GarminApi.as_str(),
            None,
            None,
            false,
        )
        .await
        .expect("garmin");
        conn.commit().await.expect("commit garmin");
    }
    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &logs,
        &json!({"date": "2026-06-04", "weight_kg": 86.1}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let manual_id_2 = created["id"].as_i64().expect("id");
    let (status, _, bytes) = send(
        &app,
        Method::DELETE,
        &format!("{logs}/{manual_id_2}"),
        None,
        &[("cookie", session_cookie(&state).as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(bytes.is_empty());
    {
        let mut conn = state.db.acquire().await.expect("conn");
        let active = weight_service::get_active_weight(&mut conn, garmin_first_day)
            .await
            .unwrap()
            .expect("garmin back");
        assert_eq!(active.source, Source::GarminApi.as_str());
        assert!(!active.superseded);
    }
    let (status, missing) = delete_authed(&app, &state, &format!("{logs}/{manual_id_2}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing, json!({"error": "not_found"}));

    let _ = manual_id;
}

#[tokio::test]
async fn weight_logs_conflict_override() {
    let (state, app) = fresh_app().await;
    let logs = format!("{WEIGHT}/logs");
    let today = today_local().strftime("%Y-%m-%d").to_string();
    seed_block_rule(&state, "weight", "Simulated weight block").await;

    let (status, blocked) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &logs,
        &json!({"date": today, "weight_kg": 86.1}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(blocked["error"], "conflict");
    assert_eq!(
        blocked["violations"][0]["message"],
        "Simulated weight block"
    );
    assert_eq!(blocked["violations"][0]["severity"], "block");

    let (status, saved) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &logs,
        &json!({"date": today, "weight_kg": 86.1, "override": true}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = saved["id"].as_i64().expect("id");

    let (status, blocked) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{logs}/{id}"),
        &json!({"weight_kg": 80.0}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(blocked["error"], "conflict");
    {
        let mut conn = state.db.acquire().await.expect("conn");
        let row = weight_service::get_weight_log(&mut conn, id)
            .await
            .unwrap()
            .expect("row");
        assert_eq!(row.weight_kg, 86.1);
    }
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{logs}/{id}"),
        &json!({"weight_kg": 80.0, "override": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    {
        let mut conn = state.db.acquire().await.expect("conn");
        let row = weight_service::get_weight_log(&mut conn, id)
            .await
            .unwrap()
            .expect("row");
        assert_eq!(row.weight_kg, 80.0);
    }
}

// ── Body measurements & noise markers ────────────────────────────────────────

#[tokio::test]
async fn body_measurements_crud_edit_partial_full_and_conflict() {
    let (state, app) = fresh_app().await;
    let measures = format!("{WEIGHT}/measures");
    let today = today_local();
    let date_s = today.strftime("%Y-%m-%d").to_string();

    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &measures,
        &json!({"date": date_s, "neck_cm": 38.5, "waist_cm": 84.0, "note": "Tape test", "override": false}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let mid = created["id"].as_i64().expect("id");
    assert!(created["body_fat_pct"].as_f64().is_some_and(|v| v > 0.0));
    assert!(created.get("lbm_kg").is_some());

    let (status, listed) = get_authed(&app, &state, &measures).await;
    assert_eq!(status, StatusCode::OK);
    let row = listed["measurements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == mid)
        .expect("measurement listed");
    assert_eq!(row["neck_cm"], 38.5);
    assert_eq!(row["source"], "navy");

    let (status, edited) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{measures}/{mid}"),
        &json!({"date": date_s, "neck_cm": 39.0, "waist_cm": 82.5, "note": "Retaken"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(edited["id"], mid);
    assert!(edited["body_fat_pct"].as_f64().is_some_and(|v| v > 0.0));
    let (_, listed) = get_authed(&app, &state, &measures).await;
    let row = listed["measurements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == mid)
        .expect("measurement");
    assert_eq!(row["neck_cm"], 39.0);
    assert_eq!(row["waist_cm"], 82.5);
    assert_eq!(row["note"], "Retaken");

    // Whole-row PATCH: omitted fields are cleared.
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{measures}/{mid}"),
        &json!({"date": date_s, "neck_cm": 39.0}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, listed) = get_authed(&app, &state, &measures).await;
    let row = listed["measurements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == mid)
        .expect("measurement");
    assert_eq!(row["neck_cm"], 39.0);
    assert!(row["waist_cm"].is_null());
    assert!(row["note"].is_null());
    assert!(row["body_fat_pct"].is_null());

    // Moving a measurement to another day answers with its new id.
    let yesterday = today - 1.days();
    let (status, moved) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{measures}/{mid}"),
        &json!({"date": yesterday.strftime("%Y-%m-%d").to_string(), "neck_cm": 38.5, "waist_cm": 84.0}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let moved_id = moved["id"].as_i64().expect("moved id");
    let (_, listed) = get_authed(&app, &state, &measures).await;
    let rows = listed["measurements"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], moved_id);
    assert_eq!(rows[0]["date"], yesterday.strftime("%Y-%m-%d").to_string());

    let (status, missing) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{measures}/9999"),
        &json!({"date": date_s, "neck_cm": 39.0}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing, json!({"error": "not_found"}));

    let (status, invalid) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{measures}/{moved_id}"),
        &json!({"date": yesterday.strftime("%Y-%m-%d").to_string(), "neck_cm": 900}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(invalid["error"], "invalid");

    // Blocked edit is 409 until overridden.
    seed_block_rule(&state, "weight", "Simulated block").await;
    let body = json!({"date": yesterday.strftime("%Y-%m-%d").to_string(), "neck_cm": 40.0, "waist_cm": 84.0});
    let (status, blocked) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{measures}/{moved_id}"),
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(blocked["violations"][0]["message"], "Simulated block");
    let (_, listed) = get_authed(&app, &state, &measures).await;
    assert_eq!(listed["measurements"][0]["neck_cm"], 38.5);

    let mut override_body = body.clone();
    override_body["override"] = json!(true);
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{measures}/{moved_id}"),
        &override_body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, listed) = get_authed(&app, &state, &measures).await;
    assert_eq!(listed["measurements"][0]["neck_cm"], 40.0);

    // POST is blocked by the same active rule until override.
    let (status, _blocked) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &measures,
        &json!({"date": date_s, "neck_cm": 38.0, "waist_cm": 84.0}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &measures,
        &json!({"date": date_s, "neck_cm": 38.0, "waist_cm": 84.0, "override": true}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let new_id = created["id"].as_i64().expect("id");

    let (status, _) = delete_authed(&app, &state, &format!("{measures}/{moved_id}")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, missing) = delete_authed(&app, &state, &format!("{measures}/{moved_id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing, json!({"error": "not_found"}));
    let (status, _) = delete_authed(&app, &state, &format!("{measures}/{new_id}")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn noise_markers_crud_and_direction_trim() {
    let (state, app) = fresh_app().await;
    let today = today_local();
    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{WEIGHT}/noise-markers"),
        &json!({
            "start_date": today.strftime("%Y-%m-%d").to_string(),
            "end_date": (today + 3.days()).strftime("%Y-%m-%d").to_string(),
            "reason": "Creatine loading",
            "direction": "  up  ",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let nid = created["id"].as_i64().expect("id");

    let (status, blank) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{WEIGHT}/noise-markers"),
        &json!({
            "start_date": today.strftime("%Y-%m-%d").to_string(),
            "reason": "Travel",
            "direction": "   ",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let blank_id = blank["id"].as_i64().expect("id");

    let (_, measures) = get_authed(&app, &state, &format!("{WEIGHT}/measures")).await;
    let noise = measures["noise_markers"].as_array().unwrap();
    let marker = noise.iter().find(|n| n["id"] == nid).expect("marker");
    assert_eq!(marker["direction"], "up");
    assert_eq!(marker["reason"], "Creatine loading");
    let blank_marker = noise.iter().find(|n| n["id"] == blank_id).expect("blank");
    assert!(blank_marker["direction"].is_null());

    let (status, _) = delete_authed(&app, &state, &format!("{WEIGHT}/noise-markers/{nid}")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, missing) =
        delete_authed(&app, &state, &format!("{WEIGHT}/noise-markers/{nid}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing, json!({"error": "not_found"}));

    let (status, bad) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{WEIGHT}/noise-markers"),
        &json!({"start_date": today.strftime("%Y-%m-%d").to_string()}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(bad["detail"].is_array());
}

// ── Photos ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn rejected_photo_forms_leave_no_files_when_a_later_field_is_too_large() {
    let root = static_root();
    let (state, app) = fresh_app().await;
    let marker = uuid::Uuid::new_v4().to_string();
    for path in ["/api/v1/weight/photos", "/api/v1/skincare/photos"] {
        let mp = Multipart::new()
            .file("files", "first.jpg", "image/jpeg", marker.as_bytes())
            .text("date", &"1".repeat(1025));
        let (status, _) = send_multipart(&app, &state, Method::POST, path, mp).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{path}");
        // StagedFile queues removal on the blocking pool when the request is dropped.
        let marker_present = || {
            std::fs::read_dir(root.join("uploads"))
                .unwrap()
                .any(|entry| {
                    let file = entry.unwrap().path();
                    if file.extension().is_none_or(|ext| ext != "jpg") {
                        return false;
                    }
                    match std::fs::read(file) {
                        Ok(bytes) => bytes == marker.as_bytes(),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                        Err(err) => panic!("could not inspect staged photo: {err}"),
                    }
                })
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while marker_present() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("rejected photo still present after {path}"));
    }
}

#[tokio::test]
async fn progress_photos_upload_list_delete_and_errors() {
    let root = static_root();
    let (state, app) = fresh_app().await;
    let today = today_local();
    let date_s = today.strftime("%Y-%m-%d").to_string();
    let png = png_bytes([200, 10, 10]);

    let mp = Multipart::new()
        .text("date", &date_s)
        .text("note", "Front check")
        .file("file", "progress.png", "image/png", &png);
    let (status, body) =
        send_multipart(&app, &state, Method::POST, &format!("{WEIGHT}/photos"), mp).await;
    assert_eq!(status, StatusCode::CREATED);
    let items = body.as_array().expect("array");
    assert_eq!(items.len(), 1);
    let item = &items[0];
    let pid = item["id"].as_i64().expect("id");
    assert_eq!(item["date"], date_s);
    assert_eq!(item["note"], "Front check");
    for key in ["file_key", "url", "thumb_url", "screen_url"] {
        assert!(item[key].as_str().is_some(), "missing {key}");
    }
    let file_key = item["file_key"].as_str().unwrap();
    assert!(root.join(file_key).exists());
    for key in ["thumb_url", "screen_url"] {
        let rel = item[key].as_str().unwrap().trim_start_matches("/static/");
        let path = root.join(rel);
        for _ in 0..50 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(path.exists(), "missing derivative {rel}");
    }

    let (_, measures) = get_authed(&app, &state, &format!("{WEIGHT}/measures")).await;
    assert!(measures["photos"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["id"] == pid));

    let (status, _) = delete_authed(&app, &state, &format!("{WEIGHT}/photos/{pid}")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!root.join(file_key).exists());
    for key in ["thumb_url", "screen_url"] {
        let rel = item[key].as_str().unwrap().trim_start_matches("/static/");
        assert!(!root.join(rel).exists());
    }
    let (status, missing) = delete_authed(&app, &state, &format!("{WEIGHT}/photos/{pid}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing, json!({"error": "not_found"}));

    // Plural files field.
    let mp = Multipart::new()
        .text("date", &date_s)
        .file("files", "a.png", "image/png", &png)
        .file("files", "b.png", "image/png", &png);
    let (status, body) =
        send_multipart(&app, &state, Method::POST, &format!("{WEIGHT}/photos"), mp).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body.as_array().unwrap().len(), 2);

    // No files -> 400 detail.
    let mp = Multipart::new().text("date", &date_s);
    let (status, body) =
        send_multipart(&app, &state, Method::POST, &format!("{WEIGHT}/photos"), mp).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, json!({"detail": "No files uploaded"}));

    // Too many files -> 400 detail.
    let mut mp = Multipart::new().text("date", &date_s);
    for _ in 0..6 {
        mp = mp.file("files", "a.png", "image/png", &png);
    }
    let (status, body) =
        send_multipart(&app, &state, Method::POST, &format!("{WEIGHT}/photos"), mp).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, json!({"detail": "Too many files (max 5)"}));

    // Bad extension -> 415 detail.
    let mp =
        Multipart::new()
            .text("date", &date_s)
            .file("file", "anim.gif", "image/gif", b"GIF89a");
    let (status, body) =
        send_multipart(&app, &state, Method::POST, &format!("{WEIGHT}/photos"), mp).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(body, json!({"detail": "Unsupported file type: .gif"}));

    // Missing date -> 422.
    let mp = Multipart::new().file("file", "a.png", "image/png", &png);
    let (status, body) =
        send_multipart(&app, &state, Method::POST, &format!("{WEIGHT}/photos"), mp).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["detail"].is_array());

    // Malformed date -> 400 invalid.
    let mp = Multipart::new()
        .text("date", "not-a-date")
        .file("file", "a.png", "image/png", &png);
    let (status, body) =
        send_multipart(&app, &state, Method::POST, &format!("{WEIGHT}/photos"), mp).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");
    assert_eq!(body["message"], "Invalid isoformat string: 'not-a-date'");

    // Size cap -> 413 detail.
    let big = vec![b'x'; 25 * 1024 * 1024 + 1];
    let mp = Multipart::new()
        .text("date", &date_s)
        .file("file", "big.png", "image/png", &big);
    let (status, body) =
        send_multipart(&app, &state, Method::POST, &format!("{WEIGHT}/photos"), mp).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body, json!({"detail": "File too large (max 25 MB)"}));
}

// ── Body scans ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn body_scans_are_gated_validated_confirmed_rejected_and_deleted() {
    let (state, app) = fresh_app().await;
    let upload_url = format!("{WEIGHT}/body-scans/upload");
    let reject_url = format!("{WEIGHT}/body-scans/reject");
    let confirm_url = format!("{WEIGHT}/body-scans/confirm");

    set_module(&state, "body_comp", false).await;
    let mp = Multipart::new().file("file", "scan.jpg", "image/jpeg", b"jpeg-bytes");
    let (status, body) = send_multipart(&app, &state, Method::POST, &upload_url, mp).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "module_disabled"}));
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &reject_url,
        &json!({"raw_payload_id": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "module_disabled"}));
    let today = today_local();
    let date_s = today.strftime("%Y-%m-%d").to_string();
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &confirm_url,
        &json!({"date": date_s, "metrics": []}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "module_disabled"}));
    let (status, body) = delete_authed(&app, &state, &format!("{WEIGHT}/body-scans/1")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "module_disabled"}));

    set_module(&state, "body_comp", true).await;

    // Extension validation and missing file.
    let mp = Multipart::new().file("file", "scan.txt", "text/plain", b"hello");
    let (status, body) = send_multipart(&app, &state, Method::POST, &upload_url, mp).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(body, json!({"detail": "Unsupported file type: .txt"}));
    let mp = Multipart::new().text("date", &date_s);
    let (status, body) = send_multipart(&app, &state, Method::POST, &upload_url, mp).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["detail"].is_array());

    // No LLM key configured -> 200 with localized not_configured.
    let mp = Multipart::new().file("file", "scan.jpg", "image/jpeg", b"jpeg-bytes");
    let (status, body) = send_multipart(&app, &state, Method::POST, &upload_url, mp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], false);
    assert_eq!(body["reason"], "not_configured");
    assert_eq!(
        body["message"],
        i18n::t_lang("ru", "app.weight.scan_no_llm", &[])
    );
    assert!(body["scan"].is_null());

    // Confirm persists metrics and bridges weight.
    let payload = json!({
        "date": date_s,
        "device": "InBody 770",
        "note": "Clinic scan",
        "override": false,
        "metrics": [
            {"metric_key": "weight", "label": "Вес", "value": 85.5, "unit": "кг", "category": "composition"},
            {"metric_key": "body_fat_pct", "label": "Процент жира", "value": 18.2, "unit": "%", "category": "composition"},
            {"metric_key": "skeletal_muscle_mass", "label": "Скелетная масса", "value": 39.0, "unit": "кг", "category": "composition"}
        ]
    });
    let (status, confirmed) =
        post_json_authed(&app, &state, Method::POST, &confirm_url, &payload).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(confirmed["ok"], true);
    let scan_id = confirmed["scan_id"].as_i64().expect("scan id");
    {
        let mut conn = state.db.acquire().await.expect("conn");
        let active = weight_service::get_active_weight(&mut conn, today)
            .await
            .unwrap()
            .expect("bridged weight");
        assert_eq!(active.weight_kg, 85.5);
        assert_eq!(active.source, Source::BodyScan.as_str());
    }
    let (_, measures) = get_authed(&app, &state, &format!("{WEIGHT}/measures")).await;
    let scan = measures["scans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == scan_id)
        .expect("scan listed");
    assert_eq!(scan["device"], "InBody 770");
    assert_eq!(scan["metrics_count"], 3);

    // Invalid metric list -> 422.
    let (status, bad) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &confirm_url,
        &json!({"date": date_s, "metrics": [{"label": "Вес"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(bad["detail"].is_array());

    // Conflict + override on confirm.
    seed_block_rule(&state, "body_comp", "Simulated scan block").await;
    let (status, blocked) =
        post_json_authed(&app, &state, Method::POST, &confirm_url, &payload).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(blocked["violations"][0]["message"], "Simulated scan block");
    let mut override_payload = payload.clone();
    override_payload["override"] = json!(true);
    let (status, _) =
        post_json_authed(&app, &state, Method::POST, &confirm_url, &override_payload).await;
    assert_eq!(status, StatusCode::OK);

    // Reject closes a raw payload preview.
    let raw_id = {
        let mut conn = state.db.acquire().await.expect("conn");
        let raw = raw_payload_service::upsert_raw_payload(
            &mut conn,
            "body_comp",
            "body_scan",
            "test-scan-preview",
            json!({"device": "InBody 770", "metrics": [{"label": "Вес", "value": 84.0}]}),
        )
        .await
        .expect("raw payload");
        let id = raw.int("id").expect("raw id");
        conn.commit().await.expect("commit raw payload");
        id
    };
    let (status, rejected) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &reject_url,
        &json!({"raw_payload_id": raw_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rejected, json!({"ok": true}));
    let (_, rejected_again) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &reject_url,
        &json!({"raw_payload_id": raw_id}),
    )
    .await;
    assert_eq!(rejected_again, json!({"ok": false}));
    {
        let mut conn = state.db.acquire().await.expect("conn");
        let row = conn
            .query_one(
                "SELECT * FROM raw_payloads WHERE id = ?",
                vitals_core::params![raw_id],
            )
            .await
            .expect("query")
            .expect("raw row");
        assert!(row.opt_datetime("processed_at").is_some());
        let payload = row.json("payload").unwrap_or(Value::Null);
        assert!(payload.get("_rejected_at").is_some());
    }

    // Delete scan.
    let (status, _) = delete_authed(&app, &state, &format!("{WEIGHT}/body-scans/{scan_id}")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, measures) = get_authed(&app, &state, &format!("{WEIGHT}/measures")).await;
    assert!(!measures["scans"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == scan_id));
    let (status, missing) =
        delete_authed(&app, &state, &format!("{WEIGHT}/body-scans/{scan_id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing, json!({"error": "not_found"}));
}

#[tokio::test]
async fn body_scan_upload_with_mock_vision_returns_preview_and_keeps_raw_payload() {
    let root = static_root();
    let extracted = json!({
        "date": "2026-06-10",
        "device": "InBody 770",
        "metrics": [
            {"metric_key": "weight", "value": 85.5, "unit": "kg"},
            {"metric_key": "body_fat_pct", "value": 18.2, "unit": "%"}
        ]
    });
    let base = spawn_llm_server(extracted.to_string()).await;
    let state = state_with_llm(base).await;
    let app = build_app(state.clone());
    let upload_url = format!("{WEIGHT}/body-scans/upload");
    let mp = Multipart::new().text("date", "2026-07-01").file(
        "file",
        "scan.jpg",
        "image/jpeg",
        b"jpeg-bytes",
    );
    let (status, body) = send_multipart(&app, &state, Method::POST, &upload_url, mp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert!(body["reason"].is_null());
    assert!(body["message"].is_null());
    let scan = &body["scan"];
    assert_eq!(scan["date"], "2026-07-01");
    assert_eq!(scan["device"], "InBody 770");
    let file_key = scan["file_key"].as_str().expect("file_key");
    assert!(file_key.starts_with("body/"));
    assert!(root.join("uploads").join(file_key).exists());
    let raw_id = scan["raw_payload_id"].as_i64().expect("raw id");
    let metrics = scan["metrics"].as_array().expect("metrics");
    assert_eq!(metrics.len(), 2);
    assert!(metrics
        .iter()
        .any(|m| m["metric_key"] == "body_fat_pct" && m["value"] == 18.2));
    assert!(metrics[0].get("id").is_some());

    {
        let mut conn = state.db.acquire().await.expect("conn");
        let raw = conn
            .query_one(
                "SELECT * FROM raw_payloads WHERE id = ?",
                vitals_core::params![raw_id],
            )
            .await
            .expect("query")
            .expect("raw row");
        assert_eq!(raw.str("domain").as_deref(), Some("body_comp"));
        assert_eq!(raw.str("source").as_deref(), Some("body_scan"));
        assert_eq!(raw.str("external_id").as_deref(), Some(file_key));
        assert!(raw.opt_datetime("processed_at").is_none());
        assert_eq!(raw.json("payload").unwrap_or(Value::Null), extracted);
    }

    // Unfinished / non-JSON reply is kept raw but reported as unreadable.
    let base = spawn_llm_server("Sorry, I cannot read this image.".to_string()).await;
    let state = state_with_llm(base).await;
    let app = build_app(state.clone());
    let mp = Multipart::new().file("file", "scan.jpg", "image/jpeg", b"jpeg-bytes");
    let (status, body) = send_multipart(&app, &state, Method::POST, &upload_url, mp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], false);
    assert_eq!(body["reason"], "unreadable");
    assert_eq!(
        body["message"],
        i18n::t_lang("ru", "body.upload.unreadable", &[])
    );
    assert!(body["scan"].is_null());
    {
        let mut conn = state.db.acquire().await.expect("conn");
        let raw = conn
            .query_one(
                "SELECT * FROM raw_payloads WHERE domain = ? ORDER BY id DESC LIMIT 1",
                vitals_core::params!["body_comp"],
            )
            .await
            .expect("query")
            .expect("raw row");
        assert!(raw.opt_datetime("processed_at").is_none());
        assert!(raw
            .json("payload")
            .unwrap_or(Value::Null)
            .get("_unparsed")
            .is_some());
    }
}

#[tokio::test]
async fn progress_photo_delete_and_confirm_reject_traversal_file_keys() {
    let root = static_root();
    let (state, app) = fresh_app().await;
    let today = today_local();
    let secret_name = format!(
        "vitals-weight-outside-{}-{}.txt",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let outside = root.parent().expect("temp parent").join(&secret_name);
    std::fs::write(&outside, b"keep").expect("write outside secret");
    let malicious_key = format!("../{secret_name}");

    // A tampered DB file_key must not delete a file outside the uploads root.
    let photo_id = {
        let mut conn = state.db.acquire().await.expect("conn");
        let photo = weight_service::add_progress_photo(&mut conn, today, &malicious_key, None)
            .await
            .expect("seed photo");
        conn.commit().await.expect("commit photo");
        photo.id
    };
    let (status, _) = delete_authed(&app, &state, &format!("{WEIGHT}/photos/{photo_id}")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(outside.is_file(), "traversal path deleted outside file");

    // confirm_body_scan validates the body-supplied file_key with the same
    // resolver: traversal is rejected, a normal nested key still works.
    set_module(&state, "body_comp", true).await;
    let confirm_url = format!("{WEIGHT}/body-scans/confirm");
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &confirm_url,
        &json!({
            "date": "2026-05-05",
            "file_key": malicious_key,
            "metrics": []
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &confirm_url,
        &json!({
            "date": "2026-05-05",
            "file_key": "body/2026/scan-ok.jpg",
            "metrics": []
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);
    let scan_id = body["scan_id"].as_i64().expect("scan id");
    // Normal nested key: delete removes the stored upload inside uploads/body.
    let upload_dir = root.join("uploads/body/2026");
    std::fs::create_dir_all(&upload_dir).expect("upload dir");
    let upload = upload_dir.join("scan-ok.jpg");
    std::fs::write(&upload, b"scan").expect("write upload");
    let (status, _) = delete_authed(&app, &state, &format!("{WEIGHT}/body-scans/{scan_id}")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!upload.exists());
    assert!(outside.is_file());
    let _ = std::fs::remove_file(&outside);
}

#[tokio::test]
async fn uploads_stream_over_2mb_and_reject_oversize_requests_early() {
    let root = static_root();
    let (state, app) = fresh_app().await;
    let today = today_local().strftime("%Y-%m-%d").to_string();
    let big_png = vec![b'x'; 2 * 1024 * 1024 + 128];
    let mp = Multipart::new()
        .text("date", &today)
        .file("file", "big.png", "image/png", &big_png);
    let (status, body) =
        send_multipart(&app, &state, Method::POST, &format!("{WEIGHT}/photos"), mp).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let key = body[0]["file_key"].as_str().expect("file_key");
    assert!(root.join(key).exists());
    let photo_id = body[0]["id"].as_i64().expect("id");
    let (status, _) = delete_authed(&app, &state, &format!("{WEIGHT}/photos/{photo_id}")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!root.join(key).exists());

    // Declared Content-Length beyond the request cap is rejected before
    // reading the multipart body.
    let cookie = session_cookie(&state);
    let (ct, body_bytes) = Multipart::new().text("date", &today).build();
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        &format!("{WEIGHT}/photos"),
        Some(Body::from(body_bytes)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", ct.as_str()),
            ("content-length", "200000000"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(String::from_utf8_lossy(&bytes).contains("too large"));

    let (ct, body_bytes) = Multipart::new()
        .file("file", "scan.jpg", "image/jpeg", b"jpeg")
        .build();
    let (status, _, _) = send(
        &app,
        Method::POST,
        &format!("{WEIGHT}/body-scans/upload"),
        Some(Body::from(body_bytes)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", ct.as_str()),
            ("content-length", "30000000"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}
