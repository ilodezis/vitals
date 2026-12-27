//! Integration tests for `/api/v1/labs` and `/api/v1/genetics`
//! (ported from `tests/test_api_labs.py` / `test_api_genetics.py`).

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::Router;
use jiff::ToSpan;
use serde_json::{json, Value};
use std::sync::Arc;

use vitals_care::supplements_service::{self, SupplementInput};
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::{Db, DbRowHelpers, SqlVal};
use vitals_core::migrate::migrate;
use vitals_core::raw_payload_service;
use vitals_core::timeutils::{now_local, today_local};
use vitals_runtime::{AppState, RedisHandle};
use vitals_settings::modules_service;
use vitals_web::build_app;
use vitals_web::test_support::{
    post_json_authed, send, session_cookie, test_state, TEST_PASSWORD_HASH, TEST_SESSION_SECRET,
    TEST_USERNAME,
};

fn today_iso() -> String {
    today_local().strftime("%Y-%m-%d").to_string()
}

async fn get_json(app: &Router, state: &AppState, path: &str) -> (StatusCode, Value) {
    let cookie = session_cookie(state);
    let (status, _, bytes) =
        send(app, Method::GET, path, None, &[("cookie", cookie.as_str())]).await;
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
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
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn multipart_parts(filename: Option<&str>, content_type: &str, bytes: &[u8]) -> (String, Vec<u8>) {
    let boundary = "----VitalsTestBoundary";
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    match filename {
        Some(name) => body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n")
                .as_bytes(),
        ),
        None => body.extend_from_slice(b"Content-Disposition: form-data; name=\"file\"\r\n"),
    }
    body.extend_from_slice(format!("Content-Type: {content_type}\r\n\r\n").as_bytes());
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

async fn post_multipart(
    app: &Router,
    state: &AppState,
    path: &str,
    filename: Option<&str>,
    content_type: &str,
    bytes: &[u8],
) -> (StatusCode, Value) {
    let cookie = session_cookie(state);
    let (ct, body) = multipart_parts(filename, content_type, bytes);
    let (status, _, resp) = send(
        app,
        Method::POST,
        path,
        Some(Body::from(body)),
        &[("cookie", cookie.as_str()), ("content-type", ct.as_str())],
    )
    .await;
    (status, serde_json::from_slice(&resp).unwrap_or(Value::Null))
}

async fn seed_hard_rule(conn: &mut vitals_core::db::Conn) {
    let now = now_local();
    let _ = conn
        .insert(
            "INSERT INTO conflict_rules \
             (rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, active, \
              created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                "hard_block".into(),
                "supplements".into(),
                SqlVal::Json(json!({"key": "potassium", "active": true})),
                "labs".into(),
                SqlVal::Json(json!({"marker": "Калий", "value": {"$gt": 5.0}})),
                "block".into(),
                "Калий в крови высокий на фоне добавки калия".into(),
                true.into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .expect("seed rule");
}

#[tokio::test]
async fn labs_unauthenticated_and_empty() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let (status, _, bytes) = send(&app, Method::GET, "/api/v1/labs", None, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(body, json!({"error": "unauthenticated"}));

    let (status, data) = get_json(&app, &state, "/api/v1/labs").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["markers"], json!([]));
    assert_eq!(data["catalog"], json!([]));
    assert_eq!(data["outOfRangeCount"], 0);
    assert!(data["collectedIso"].is_string());
    assert!(data["lab"].is_string());
    assert!(data["source"].is_string());
}

#[tokio::test]
async fn labs_results_crud_markers_catalog_and_camel_case() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let today = today_iso();

    let create = json!({
        "date": today,
        "marker": "TSH",
        "value": 5.5,
        "unit": "mIU/L",
        "refLow": 0.4,
        "refHigh": 4.0,
        "labName": "Invitro",
        "note": "Morning fasting"
    });
    let (status, created) =
        post_json_authed(&app, &state, Method::POST, "/api/v1/labs/results", &create).await;
    assert_eq!(status, StatusCode::CREATED);
    let result_id = created["id"].as_i64().expect("result id");

    let (status, data) = get_json(&app, &state, "/api/v1/labs").await;
    assert_eq!(status, StatusCode::OK);
    let markers = data["markers"].as_array().unwrap();
    assert_eq!(markers.len(), 1);
    let m = &markers[0];
    assert_eq!(m["name"], "TSH");
    assert_eq!(m["value"], 5.5);
    assert_eq!(m["unit"], "mIU/L");
    assert_eq!(m["lo"], 0.4);
    assert_eq!(m["hi"], 4.0);
    assert!(m["id"].is_string());
    assert!(m["groupKey"].is_string());
    assert!(m["group"].is_string());
    assert!(m["min"].is_number());
    assert!(m["max"].is_number());
    assert!(m["decimals"].is_i64());
    assert_eq!(m["dateIso"], today);
    assert_eq!(m["freshness"], "latest");
    assert_eq!(m["flag"], "high");
    assert_eq!(data["outOfRangeCount"], 1);
    assert_eq!(m["history"][0]["dateIso"], today);
    assert_eq!(m["history"][0]["value"], 5.5);

    // Catalog entry carries every schema field.
    let catalog = data["catalog"].as_array().unwrap();
    assert_eq!(
        catalog[0],
        json!({
            "name": "TSH",
            "tier": 2,
            "retestIntervalDays": null,
            "deferUntil": null,
        })
    );

    // Marker detail by name, by marker id, and by result id fallback.
    let (status, detail) = get_json(&app, &state, "/api/v1/labs/markers/TSH").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["name"], "TSH");
    assert_eq!(detail["unit"], "mIU/L");
    assert_eq!(detail["refLow"], 0.4);
    assert_eq!(detail["refHigh"], 4.0);
    assert_eq!(detail["category"], Value::Null);
    assert_eq!(detail["tier"], 2);
    assert_eq!(detail["deferUntil"], Value::Null);
    assert_eq!(detail["history"][0]["date"], today);
    assert_eq!(detail["history"][0]["value"], 5.5);
    let marker_db_id = detail["id"].as_str().unwrap().to_string();

    let (status, by_result) =
        get_json(&app, &state, &format!("/api/v1/labs/markers/{result_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(by_result["name"], "TSH");

    let (status, patched) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("/api/v1/labs/markers/{marker_db_id}"),
        &json!({
            "category": "hormones",
            "tier": 1,
            "retestIntervalDays": 180,
            "refLow": 0.5,
            "refHigh": 4.2,
            "note": "Thyroid stimulating hormone"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["name"], "TSH");
    assert_eq!(patched["id"].as_i64().unwrap().to_string(), marker_db_id);

    let defer_date = (today_local() + 90.days()).strftime("%Y-%m-%d").to_string();
    let (status, deferred) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/labs/markers/TSH/defer",
        &json!({"until": defer_date, "note": "Checked recently"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deferred["name"], "TSH");
    assert!(deferred["id"].is_i64());

    let (_, data) = get_json(&app, &state, "/api/v1/labs").await;
    let entry = data["catalog"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "TSH")
        .cloned()
        .unwrap();
    assert_eq!(
        entry,
        json!({
            "name": "TSH",
            "tier": 1,
            "retestIntervalDays": 180,
            "deferUntil": defer_date,
        })
    );

    // snake_case request body keys are accepted too.
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/labs/results",
        &json!({
            "date": today,
            "marker": "Ferritin",
            "value": 95,
            "unit": "ng/mL",
            "ref_low": 30,
            "ref_high": 400,
            "lab_name": "Synevo",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _) =
        delete_authed(&app, &state, &format!("/api/v1/labs/results/{result_id}")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, deleted) =
        delete_authed(&app, &state, &format!("/api/v1/labs/results/{result_id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(deleted, json!({"error": "not_found"}));

    // Unknown marker / invalid path id.
    let (status, missing) = get_json(&app, &state, "/api/v1/labs/markers/Nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing, json!({"error": "not_found"}));
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        "/api/v1/labs/markers/9999",
        &json!({"tier": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/labs/markers/Nope/defer",
        &json!({"until": defer_date}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        "/api/v1/labs/markers/not-an-int",
        &json!({"tier": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn labs_upload_validation_and_unconfigured_llm() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let png = b"\x89PNG\r\n\x1a\nfake-png";

    let (status, val) = post_multipart(
        &app,
        &state,
        "/api/v1/labs/upload",
        Some("report.png"),
        "image/png",
        png,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(val["ok"], false);
    assert_eq!(val["reason"], "not_configured");
    assert!(val["message"]
        .as_str()
        .unwrap()
        .contains("VITALS_OPENROUTER_API_KEY"));
    assert_eq!(val["lab"], Value::Null);
    let obj = val.as_object().unwrap();
    assert!(obj.contains_key("ok") && obj.contains_key("reason"));
    assert!(obj.contains_key("message") && obj.contains_key("lab"));

    let (status, val) = post_multipart(
        &app,
        &state,
        "/api/v1/labs/upload",
        Some("malware.exe"),
        "application/octet-stream",
        b"abc",
    )
    .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(val, json!({"detail": "Unsupported file type: .exe"}));

    let (status, val) = post_multipart(
        &app,
        &state,
        "/api/v1/labs/upload",
        Some("report"),
        "application/octet-stream",
        b"abc",
    )
    .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(val, json!({"detail": "Unsupported file type: unknown"}));

    let big = vec![b'a'; 25 * 1024 * 1024 + 1];
    let (status, val) = post_multipart(
        &app,
        &state,
        "/api/v1/labs/upload",
        Some("big.png"),
        "image/png",
        &big,
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(val, json!({"detail": "File too large (max 25 MB)"}));

    // Missing file field -> 422 validation error.
    let cookie = session_cookie(&state);
    let boundary = "----Empty";
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/labs/upload",
        Some(Body::from(format!("--{boundary}--\r\n"))),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", "multipart/form-data; boundary=----Empty"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert!(val.get("detail").is_some());
}

#[tokio::test]
async fn labs_upload_rate_limit_is_20_per_minute() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let png = b"\x89PNG\r\n\x1a\nfake-png";
    for i in 0..20 {
        let (status, _) = post_multipart(
            &app,
            &state,
            "/api/v1/labs/upload",
            Some("report.png"),
            "image/png",
            png,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "request {i}");
    }
    let (status, val) = post_multipart(
        &app,
        &state,
        "/api/v1/labs/upload",
        Some("report.png"),
        "image/png",
        png,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(val["detail"].is_string());
}

/// The file is fine and the provider is not: the screen has to say which.
#[tokio::test]
async fn labs_upload_names_a_provider_failure() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock llm");
    let refusing = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = vec![0u8; 65536];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\n\
                      content-length: 2\r\nconnection: close\r\n\r\n{}",
                )
                .await;
        }
    });
    let closed = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        probe.local_addr().expect("addr")
    };

    for (addr, expected) in [(refusing, Some("404")), (closed, None)] {
        let db = Db::connect_memory().await.expect("db");
        migrate(&db).await.expect("migrate");
        let mut core = CoreConfig::defaults();
        core.database_url = "sqlite::memory:".to_string();
        core.openrouter_api_key = "test-key".to_string();
        core.openrouter_base_url = format!("http://{addr}");
        let web = WebConfig {
            session_secret: TEST_SESSION_SECRET.to_string(),
            auth_username: TEST_USERNAME.to_string(),
            auth_password_hash: TEST_PASSWORD_HASH.to_string(),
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
        let state: Arc<AppState> = AppState::new(db, RedisHandle::memory(), core, web);
        let app = build_app(state.clone());
        let (status, body) = post_multipart(
            &app,
            &state,
            "/api/v1/labs/upload",
            Some("report.png"),
            "image/png",
            b"\x89PNG\r\n\x1a\nfake-png",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], false);
        assert_eq!(body["reason"], "provider_error", "{body}");
        let message = body["message"].as_str().expect("message");
        assert_ne!(message, "labs.upload_provider_unreachable");
        if let Some(code) = expected {
            assert!(message.contains(code), "{message}");
        }
    }
}

#[tokio::test]
async fn labs_upload_success_with_mock_llm_and_confirm() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let payload = json!({
        "date": today_iso(),
        "lab_name": "Synevo",
        "results": [
            {"marker": "Ferritin", "value": 95.0, "unit": "ng/mL", "ref_low": 30.0, "ref_high": 400.0},
            {"marker": "Vitamin D", "value": 45.0, "unit": "ng/mL", "ref_low": 30.0, "ref_high": 100.0}
        ]
    });
    let completion = json!({
        "choices": [{
            "message": {"role": "assistant", "content": payload.to_string()},
            "finish_reason": "stop"
        }]
    })
    .to_string();
    let http_response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        completion.len(),
        completion
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock llm");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = socket.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]);
                    let content_length = head
                        .lines()
                        .find_map(|line| {
                            let lower = line.to_ascii_lowercase();
                            lower
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if buf.len() >= pos + 4 + content_length {
                        break;
                    }
                }
            }
            let _ = socket.write_all(http_response.as_bytes()).await;
            let _ = socket.flush().await;
        }
    });

    let db = Db::connect_memory().await.expect("db");
    migrate(&db).await.expect("migrate");
    let mut core = CoreConfig::defaults();
    core.database_url = "sqlite::memory:".to_string();
    core.openrouter_api_key = "test-key".to_string();
    core.openrouter_base_url = format!("http://{addr}");
    let web = WebConfig {
        session_secret: TEST_SESSION_SECRET.to_string(),
        auth_username: TEST_USERNAME.to_string(),
        auth_password_hash: TEST_PASSWORD_HASH.to_string(),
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
    let state: Arc<AppState> = AppState::new(db, RedisHandle::memory(), core, web);
    let app = build_app(state.clone());

    let temp = std::env::temp_dir().join(format!("vitals-labs-upload-{}", std::process::id()));
    std::fs::create_dir_all(&temp).expect("temp dir");
    std::env::set_var("VITALS_WEB_STATIC_DIR", &temp);

    let png = b"\x89PNG\r\n\x1a\nfake-png";
    let (status, up) = post_multipart(
        &app,
        &state,
        "/api/v1/labs/upload",
        Some("report.png"),
        "image/png",
        png,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(up["ok"], true);
    assert_eq!(up["reason"], Value::Null);
    assert_eq!(up["message"], Value::Null);
    let lab = &up["lab"];
    assert_eq!(lab["labName"], "Synevo");
    assert_eq!(lab["date"], today_iso());
    let file_key = lab["fileKey"].as_str().expect("file key");
    assert!(file_key.starts_with("labs/") && file_key.ends_with(".png"));
    assert!(lab["rawPayloadId"].is_i64());
    let markers = lab["markers"].as_array().unwrap();
    assert_eq!(markers.len(), 2);
    assert_eq!(markers[0]["marker"], "Ferritin");
    assert_eq!(markers[0]["refLow"], 30.0);
    assert_eq!(markers[0]["refHigh"], 400.0);
    assert_eq!(markers[0]["unit"], "ng/mL");
    assert!(temp.join("uploads").join(file_key).is_file());

    // Upload alone does not create results until confirmed.
    let (_, data) = get_json(&app, &state, "/api/v1/labs").await;
    assert_eq!(data["markers"], json!([]));

    let confirm = json!({
        "date": lab["date"],
        "labName": lab["labName"],
        "fileKey": lab["fileKey"],
        "rawPayloadId": lab["rawPayloadId"],
        "markers": lab["markers"],
        "override": false
    });
    let (status, confirmed) =
        post_json_authed(&app, &state, Method::POST, "/api/v1/labs/confirm", &confirm).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(confirmed, json!({"ok": true, "created": 2}));

    let (_, data) = get_json(&app, &state, "/api/v1/labs").await;
    let names: Vec<String> = data["markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(names.contains(&"Ferritin".to_string()));
    assert!(names.contains(&"Vitamin D".to_string()));

    let _ = std::fs::remove_dir_all(&temp);
}

#[tokio::test]
async fn labs_confirm_reject_and_validation() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let today = today_iso();

    let confirm = json!({
        "date": today,
        "labName": "Synevo",
        "markers": [
            {"marker": "Ferritin", "value": 95.0, "unit": "ng/mL", "refLow": 30.0, "refHigh": 400.0},
            {"marker": "Vitamin D", "value": 45.0, "unit": "ng/mL", "refLow": 30.0, "refHigh": 100.0}
        ],
        "override": false
    });
    let (status, created) =
        post_json_authed(&app, &state, Method::POST, "/api/v1/labs/confirm", &confirm).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created, json!({"ok": true, "created": 2}));

    let (status, bad_date) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/labs/confirm",
        &json!({"date": "not-a-date", "markers": []}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        bad_date,
        json!({"error": "invalid", "message": "Invalid date format"})
    );

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/labs/confirm",
        &json!({"markers": []}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // reject: seed a raw labs payload, first reject closes it, repeat returns false.
    let mut conn = state.db.acquire().await.expect("conn");
    let raw = raw_payload_service::upsert_raw_payload(
        &mut conn,
        "labs",
        "lab_parser",
        "labs/doc.png",
        json!({"date": today}),
    )
    .await
    .expect("raw payload");
    let raw_id = raw.int("id").expect("raw id");
    let other = raw_payload_service::upsert_raw_payload(
        &mut conn,
        "genetics",
        "vcf_import",
        "fake.vcf",
        json!({}),
    )
    .await
    .expect("other raw");
    let other_id = other.int("id").expect("other id");
    conn.commit().await.expect("commit");
    drop(conn);

    let (status, val) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/labs/reject",
        &json!({"rawPayloadId": raw_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(val, json!({"ok": true}));

    let (status, val) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/labs/reject",
        &json!({"rawPayloadId": raw_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(val, json!({"ok": false}));

    let (_, val) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/labs/reject",
        &json!({"rawPayloadId": other_id}),
    )
    .await;
    assert_eq!(val, json!({"ok": false}));

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/labs/reject",
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // invalid result body / implausible value.
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/labs/results",
        &json!({"date": "2026-13-40", "marker": "TSH", "value": 1.0}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, val) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/labs/results",
        &json!({"date": today, "marker": "Ferritin", "value": 1e12}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(val["error"], "invalid");
    assert!(val["message"].as_str().unwrap().contains("implausible"));
}

#[tokio::test]
async fn labs_results_conflict_block_and_override() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let today = today_iso();
    vitals_core::conflict_registrations::register_all_resolvers();

    let mut conn = state.db.acquire().await.expect("conn");
    seed_hard_rule(&mut conn).await;
    let input = SupplementInput::new("Калий");
    let mut input = input;
    input.key = Some("potassium".to_string());
    supplements_service::add_supplement(&mut conn, &input)
        .await
        .expect("add supplement");
    conn.commit().await.expect("commit");
    drop(conn);

    let payload = json!({
        "date": today,
        "marker": "Калий",
        "value": 5.5,
        "refLow": 3.5,
        "refHigh": 5.1
    });
    let (status, blocked) =
        post_json_authed(&app, &state, Method::POST, "/api/v1/labs/results", &payload).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(blocked["error"], "conflict");
    assert!(!blocked["violations"].as_array().unwrap().is_empty());
    assert_eq!(blocked["violations"][0]["severity"], "block");

    let mut override_payload = payload.clone();
    override_payload["override"] = json!(true);
    let (status, saved) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/labs/results",
        &override_payload,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(saved["id"].is_i64());
}

// ── genetics ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn genetics_module_gated_and_crud() {
    let state = test_state().await;
    let app = build_app(state.clone());

    let mut conn = state.db.acquire().await.expect("conn");
    modules_service::set_module_enabled(&mut conn, Some(&state.redis), "genetics", true)
        .await
        .expect("enable genetics");
    conn.commit().await.expect("commit");
    drop(conn);

    let (status, data) = get_json(&app, &state, "/api/v1/genetics").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["empty"], true);
    assert_eq!(data["variants"], json!([]));
    assert_eq!(data["count"], 0);

    let payload = json!({
        "gene": "HFE",
        "rsid": "rs1800562",
        "genotype": "G/A",
        "marker": "hemochromatosis_carrier",
        "impact": "moderate",
        "impactDomain": "metabolism",
        "interpretation": "Elevated iron absorption risk",
        "actionNotes": "Monitor ferritin annually"
    });
    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/genetics/variants",
        &payload,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let variant_id = created["id"].as_i64().expect("variant id");

    // Same rsid upserts in place.
    let mut second = payload.clone();
    second["gene"] = json!("HFE");
    second["genotype"] = json!("G/G");
    let (status, upserted) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/genetics/variants",
        &second,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(upserted["id"].as_i64(), Some(variant_id));

    let (status, data) = get_json(&app, &state, "/api/v1/genetics").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["empty"], false);
    assert_eq!(data["count"], 1);
    let variants = data["variants"].as_array().unwrap();
    assert_eq!(variants.len(), 1);
    let v = &variants[0];
    assert_eq!(v["gene"], "HFE");
    assert_eq!(v["rsid"], "rs1800562");
    assert_eq!(v["genotype"], "G/G");
    assert_eq!(v["gt"], "G/G");
    assert_eq!(v["impact"], "moderate");
    assert_eq!(v["impactDomain"], "metabolism");
    assert_eq!(v["dom"], "metabolism");
    assert_eq!(v["interpretation"], "Elevated iron absorption risk");
    assert_eq!(v["interp"], "Elevated iron absorption risk");
    assert_eq!(v["actionNotes"], "Monitor ferritin annually");
    assert_eq!(v["action"], "Monitor ferritin annually");
    assert_eq!(v["hasRisk"], true);
    assert_eq!(v["source"], "manual");

    let (status, _) = delete_authed(
        &app,
        &state,
        &format!("/api/v1/genetics/variants/{variant_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = delete_authed(
        &app,
        &state,
        &format!("/api/v1/genetics/variants/{variant_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, data) = get_json(&app, &state, "/api/v1/genetics").await;
    assert_eq!(data["empty"], true);

    // Blank gene -> 400 invalid; missing gene -> 422.
    let (status, val) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/genetics/variants",
        &json!({"gene": "   "}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        val,
        json!({"error": "invalid", "message": "gene is required"})
    );
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/genetics/variants",
        &json!({"rsid": "rs1"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Disable the optional module -> 404 module_disabled.
    let mut conn = state.db.acquire().await.expect("conn");
    modules_service::set_module_enabled(&mut conn, Some(&state.redis), "genetics", false)
        .await
        .expect("disable genetics");
    conn.commit().await.expect("commit");
    drop(conn);
    let (status, val) = get_json(&app, &state, "/api/v1/genetics").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(val, json!({"error": "module_disabled"}));
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/genetics/variants",
        &json!({"gene": "MTHFR"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn genetics_vcf_upload_and_validation() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let mut conn = state.db.acquire().await.expect("conn");
    modules_service::set_module_enabled(&mut conn, Some(&state.redis), "genetics", true)
        .await
        .expect("enable");
    conn.commit().await.expect("commit");
    drop(conn);

    let vcf = concat!(
        "##fileformat=VCFv4.2\n",
        "#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tSAMPLE\n",
        "6\t26093141\trs1800562\tG\tA\t.\tPASS\t.\tGT\t0/1\n"
    );
    let (status, res) = post_multipart(
        &app,
        &state,
        "/api/v1/genetics/upload",
        Some("genome.vcf"),
        "text/plain",
        vcf.as_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(res["ok"], true);
    assert_eq!(res["truncated"], false);
    assert!(res["imported"].as_i64().unwrap() >= 1);
    assert!(res["markers"].is_i64());

    let (_, data) = get_json(&app, &state, "/api/v1/genetics").await;
    assert_eq!(data["empty"], false);
    assert!(data["variants"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["rsid"] == "rs1800562"));

    // only_interpreted query keeps only variants carrying a conflict marker.
    let vcf2 = concat!(
        "##fileformat=VCFv4.2\n",
        "#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tSAMPLE\n",
        "6\t26093141\trs1800562\tG\tA\t.\tPASS\t.\tGT\t0/1\n",
        "1\t12345\trs0000001\tA\tG\t.\tPASS\t.\tGT\t0/1\n"
    );
    let (status, res) = post_multipart(
        &app,
        &state,
        "/api/v1/genetics/upload?only_interpreted=true",
        Some("some.txt"),
        "text/plain",
        vcf2.as_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(res["imported"], res["markers"]);

    // Wrong extension -> 415.
    let (status, val) = post_multipart(
        &app,
        &state,
        "/api/v1/genetics/upload",
        Some("genome.csv"),
        "text/csv",
        b"a,b",
    )
    .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(val, json!({"detail": "Unsupported file type: .csv"}));

    // Invalid query boolean -> 422.
    let (status, _) = post_multipart(
        &app,
        &state,
        "/api/v1/genetics/upload?only_interpreted=maybe",
        Some("genome.vcf"),
        "text/plain",
        b"",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Missing file -> 422.
    let cookie = session_cookie(&state);
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/genetics/upload",
        Some(Body::from("------Empty--\r\n")),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", "multipart/form-data; boundary=----Empty"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert!(val.get("detail").is_some());

    // A VCF larger than axum's 2 MB default is parsed via the temp-file
    // streaming path; a declared size above 100 MB is rejected early.
    let boundary = "----vitalsVcfBig";
    let mut big_vcf = String::from("##fileformat=VCFv4.2\n");
    let comment = format!("##pad={}\n", "x".repeat(1024));
    while big_vcf.len() < 2 * 1024 * 1024 + 1024 {
        big_vcf.push_str(&comment);
    }
    big_vcf.push_str("6\t26093141\trs1800562\tG\tA\t.\tPASS\t.\tGT\t0/1\n");
    let mp_body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"big.vcf\"\r\nContent-Type: text/plain\r\n\r\n{big_vcf}\r\n--{boundary}--\r\n"
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/genetics/upload",
        Some(Body::from(mp_body)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", content_type.as_str()),
        ],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let val: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(val["ok"], true);
    assert!(val["imported"].as_i64().unwrap() >= 1);

    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/genetics/upload",
        Some(Body::from("--x--\r\n")),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", content_type.as_str()),
            ("content-length", "120000000"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(String::from_utf8_lossy(&bytes).contains("max 100 MB"));
}
