//! Integration tests for `/api/v1/settings/*`.

use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::Router;
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use vitals_core::db::SqlVal;
use vitals_runtime::{AppState, SchedulerReload};
use vitals_security::twofa_service;
use vitals_settings::profile_store;
use vitals_web::build_app;
use vitals_web::test_support::{
    get_authed, post_json_authed, send, session_cookie, test_state, test_state_with_web,
    test_web_config, TEST_PASSWORD, TEST_PASSWORD_HASH, TEST_USERNAME,
};

const URL: &str = "/api/v1/settings";

fn env_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

const ENV_KEYS: &[&str] = &[
    "VITALS_ENV_FILE",
    "VITALS_GARMIN_EMAIL",
    "VITALS_GARMIN_PASSWORD",
    "VITALS_MCP_CLIENT_ID",
    "VITALS_MCP_CLIENT_SECRET",
    "VITALS_AUTH_PASSWORD_HASH",
    "VITALS_OPENROUTER_API_KEY",
    "VITALS_OPENROUTER_BASE_URL",
    "VITALS_LLM_MODEL_DIGEST",
    "VITALS_LLM_MODEL_PARSER",
    "VITALS_LLM_MODEL_BRIEF",
    "VITALS_HEVY_API_KEY",
    "VITALS_PUBLIC_ORIGIN",
    "VITALS_RESTART_MARKER",
    "VITALS_RESTART_DISABLE",
    "VITALS_MCP_TOKENS_REVOKED_BEFORE",
    "VITALS_SESSIONS_REVOKED_BEFORE",
    "VITALS_OPENROUTER_ALLOWED_HOSTS",
    "VITALS_TRUSTED_PROXIES",
];

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
    dir: PathBuf,
    path: PathBuf,
}

impl EnvGuard {
    fn new(contents: &str) -> Self {
        let saved = ENV_KEYS
            .iter()
            .map(|k| (*k, std::env::var(k).ok()))
            .collect();
        for k in ENV_KEYS {
            std::env::remove_var(k);
        }
        let dir =
            std::env::temp_dir().join(format!("vitals-settings-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("test.env");
        std::fs::write(&path, contents).expect("write env");
        std::env::set_var("VITALS_ENV_FILE", &path);
        // Keep the restart endpoint from signalling the cargo test process.
        std::env::set_var("VITALS_RESTART_DISABLE", "1");
        Self { saved, dir, path }
    }

    fn contents(&self) -> String {
        std::fs::read_to_string(&self.path).unwrap_or_default()
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.saved {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn setup(content: &str) -> (EnvGuard, Arc<AppState>, Router) {
    let env = EnvGuard::new(content);
    vitals_core::runtime_settings::clear();
    let state = test_state().await;
    let app = build_app(state.clone());
    (env, state, app)
}

struct FakeScheduler(Arc<AtomicUsize>);

impl SchedulerReload for FakeScheduler {
    fn reload<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

struct FailingScheduler;

impl SchedulerReload for FailingScheduler {
    fn reload<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { Err("scheduler boom".to_string()) })
    }
}

/// Parse the single-path SVG produced by `twofa_service::qr_svg`, rasterize it
/// and decode it with a real QR reader to prove the provisioning URI is
/// actually scannable.
fn decode_qr_svg(svg: &str) -> String {
    assert!(svg.contains("role=\"img\""), "missing role=img: {svg}");
    assert!(svg.contains("aria-label=\"QR code\""));
    assert!(svg.contains("width=\"185\" height=\"185\""));
    let view_box = svg
        .split("viewBox=\"0 0 ")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("viewBox");
    let mut dims = view_box.split_whitespace();
    let total: usize = dims.next().expect("viewBox width").parse().expect("width");
    assert_eq!(
        dims.next().and_then(|v| v.parse::<usize>().ok()),
        Some(total)
    );
    let path = svg
        .split("<path d=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("qr path");
    let mut dark = vec![vec![false; total]; total];
    for segment in path.split('M').skip(1) {
        let (xy, rest) = segment.split_once('h').expect("M x y h width");
        let mut coords = xy.split_whitespace();
        let x: usize = coords.next().expect("x").parse().expect("x");
        let y: usize = coords.next().expect("y").parse().expect("y");
        let run: usize = rest
            .split_once('v')
            .expect("h width v height")
            .0
            .parse()
            .expect("width");
        assert!(y < total, "module row out of bounds");
        for cell in dark[y].iter_mut().skip(x).take(run) {
            assert!(!*cell, "overlapping module");
            *cell = true;
        }
    }
    let scale = 4usize;
    let side = total * scale;
    let mut prepared = rqrr::PreparedImage::prepare_from_greyscale(side, side, |x, y| {
        if dark[y / scale][x / scale] {
            0
        } else {
            255
        }
    });
    let grids = prepared.detect_grids();
    assert_eq!(grids.len(), 1, "expected exactly one QR grid");
    let (_meta, content) = grids[0].decode().expect("QR must decode");
    content
}

fn env_value<'a>(contents: &'a str, key: &str) -> Option<&'a str> {
    contents.lines().find_map(|line| {
        line.strip_prefix(&format!("{key}="))
            .map(|value| value.trim())
    })
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

async fn post_multipart(
    app: &Router,
    state: &AppState,
    filename: &str,
    data: &[u8],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let boundary = "----vitals-test-boundary";
    let cookie = session_cookie(state);
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"backup_file\"; filename=\"{filename}\"\r\nContent-Type: application/json\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let content_type = format!("multipart/form-data; boundary={boundary}");
    send(
        app,
        Method::POST,
        "/api/v1/settings/import",
        Some(Body::from(body)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", content_type.as_str()),
        ],
    )
    .await
}

/// The server must take back what it exports, and a real export is far past the
/// 2 MB a body is allowed by default.
#[tokio::test]
async fn a_backup_larger_than_the_default_body_limit_is_imported() {
    let _lock = env_lock().lock().await;
    let (_env, state, app) = setup("").await;
    let cookie = session_cookie(&state);
    let (status, _, mut backup) = send(
        &app,
        Method::GET,
        "/api/v1/settings/export",
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    backup.extend(std::iter::repeat_n(b' ', 5 * 1024 * 1024));
    let (status, _, bytes) = post_multipart(&app, &state, "backup.json", &backup).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
}

#[tokio::test]
async fn settings_requires_auth() {
    let _lock = env_lock().lock().await;
    let (_env, _state, app) = setup("").await;
    let (status, _, bytes) = send(&app, Method::GET, URL, None, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body, json!({"error": "unauthenticated"}));
    for path in [
        "/api/v1/settings/profile",
        "/api/v1/settings/modules",
        "/api/v1/settings/password",
        "/api/v1/settings/export",
        "/api/v1/settings/restart",
    ] {
        let (status, _, _) = send(&app, Method::POST, path, None, &[]).await;
        assert!(matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::METHOD_NOT_ALLOWED
        ));
        if path.ends_with("/export") {
            let (status, _, _) = send(&app, Method::GET, path, None, &[]).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
    }
}

#[tokio::test]
async fn settings_read_structure_and_secret_redaction() {
    let _lock = env_lock().lock().await;
    let (_env, state, app) = setup(
        "VITALS_OPENROUTER_API_KEY=SUPER_SECRET_AI_KEY_12345\n\
         VITALS_GARMIN_EMAIL=test@example.com\n\
         VITALS_GARMIN_PASSWORD=GARMIN_SECRET_PASS_999\n\
         VITALS_MCP_CLIENT_SECRET=MCP_SECRET_VAL_777\n\
         VITALS_HEVY_API_KEY=HEVY_KEY_000\n",
    )
    .await;
    let cookie = session_cookie(&state);
    let (status, headers, bytes) =
        send(&app, Method::GET, URL, None, &[("cookie", cookie.as_str())]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(header_str(&headers, "content-type").contains("application/json"));
    let raw = String::from_utf8_lossy(&bytes);
    for secret in [
        "SUPER_SECRET_AI_KEY_12345",
        "GARMIN_SECRET_PASS_999",
        "MCP_SECRET_VAL_777",
        "HEVY_KEY_000",
    ] {
        assert!(!raw.contains(secret), "secret leaked: {secret}");
    }
    let data: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(data["username"], "tester");
    for section in [
        "profile",
        "nutrition_goals",
        "language",
        "modules",
        "ai",
        "hevy",
        "garmin",
        "mcp",
        "security",
        "proactive",
    ] {
        assert!(data.get(section).is_some(), "missing section {section}");
    }
    assert_eq!(data["ai"]["openrouter_api_key_set"], true);
    assert!(data["ai"].get("openrouter_api_key").is_none());
    assert_eq!(data["garmin"]["garmin_email"], "test@example.com");
    assert_eq!(data["garmin"]["garmin_password_set"], true);
    assert_eq!(data["garmin"]["garmin_credentials_configured"], true);
    assert!(data["garmin"].get("garmin_password").is_none());
    assert_eq!(data["mcp"]["mcp_client_id"], "vitals-claude-connector");
    assert_eq!(data["mcp"]["mcp_client_secret_set"], true);
    assert!(data["mcp"].get("mcp_client_secret").is_none());
    assert_eq!(data["hevy"]["hevy_api_key_set"], true);
    assert!(data["hevy"].get("hevy_api_key").is_none());
    assert_eq!(data["security"]["twofa_enabled"], false);
    assert_eq!(data["security"]["twofa_pending"], false);
    assert_eq!(data["security"]["passkeys_available"], false);
    assert_eq!(data["security"]["passkeys"], json!([]));
    assert!(data["security"].get("secret").is_none());
    assert_eq!(data["profile"]["height_cm"], "190");
    assert_eq!(data["nutrition_goals"]["nutrition_protein_target_g"], "150");
    assert_eq!(data["language"]["language"], "ru");

    let registry = data["modules"]["registry"].as_array().unwrap();
    let by_key: std::collections::HashMap<&str, &Value> = registry
        .iter()
        .map(|m| (m["key"].as_str().unwrap_or(""), m))
        .collect();
    assert_eq!(
        by_key["genetics"],
        &json!({"key": "genetics", "rubric": "markers", "core": false})
    );
    assert_eq!(by_key["body_comp"]["rubric"], "health");
    assert_eq!(by_key["weight"]["core"], true);
    assert_eq!(data["modules"]["enabled_modules"]["weight"], true);
    assert_eq!(data["garmin"]["garmin_weight_export_enabled"], false);
    assert!(data["garmin"]["breaker"].is_object());
}

#[tokio::test]
async fn profile_nutrition_language_updates_apply_live() {
    let _lock = env_lock().lock().await;
    let (env, state, app) = setup("").await;
    let reloads = Arc::new(AtomicUsize::new(0));
    state
        .set_scheduler(Arc::new(FakeScheduler(reloads.clone())))
        .await;

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/profile",
        &json!({
            "height_cm": "185",
            "sex": "female",
            "user_age": "30",
            "timezone": "Europe/Berlin",
            "user_program": "Fat loss and toning",
            "user_goals": "Sub 20% fat",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["saved"], true);
    assert_eq!(env.contents(), "");
    {
        let mut conn = state.db.acquire().await.unwrap();
        let overrides = profile_store::read(&mut conn).await.unwrap();
        assert_eq!(
            overrides.get("VITALS_HEIGHT_CM").map(String::as_str),
            Some("185")
        );
        assert_eq!(
            overrides.get("VITALS_SEX").map(String::as_str),
            Some("female")
        );
        assert_eq!(
            overrides.get("VITALS_USER_AGE").map(String::as_str),
            Some("30")
        );
        assert_eq!(
            overrides.get("VITALS_TIMEZONE").map(String::as_str),
            Some("Europe/Berlin")
        );
    }
    assert_eq!(
        vitals_core::runtime_settings::env("VITALS_HEIGHT_CM").as_deref(),
        Some("185")
    );
    assert_eq!(
        vitals_core::runtime_settings::env("VITALS_SEX").as_deref(),
        Some("female")
    );
    assert!(reloads.load(Ordering::SeqCst) >= 1);

    // Invalid timezone is ignored, valid fields still saved.
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/profile",
        &json!({"timezone": "Mars/Olympus", "height_cm": "180"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    {
        let mut conn = state.db.acquire().await.unwrap();
        let overrides = profile_store::read(&mut conn).await.unwrap();
        assert_eq!(
            overrides.get("VITALS_HEIGHT_CM").map(String::as_str),
            Some("180")
        );
        assert_eq!(
            overrides.get("VITALS_TIMEZONE").map(String::as_str),
            Some("Europe/Berlin")
        );
    }
    let (status, data) = get_authed(&app, &state, URL).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["profile"]["height_cm"], "180");
    assert_eq!(data["profile"]["timezone"], "Europe/Berlin");

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/nutrition",
        &json!({
            "nutrition_protein_target_g": "160",
            "nutrition_calories_min": "1500",
            "nutrition_calories_max": "1900",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(env.contents(), "");
    {
        let mut conn = state.db.acquire().await.unwrap();
        let goals = profile_store::read_nutrition_goals(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            goals.get("nutrition_protein_target_g").map(String::as_str),
            Some("160")
        );
        assert_eq!(
            goals.get("nutrition_calories_min").map(String::as_str),
            Some("1500")
        );
        assert_eq!(
            goals.get("nutrition_calories_max").map(String::as_str),
            Some("1900")
        );
    }
    let (_, data) = get_authed(&app, &state, URL).await;
    assert_eq!(
        data["nutrition_goals"],
        json!({
            "nutrition_protein_target_g": "160",
            "nutrition_calories_min": "1500",
            "nutrition_calories_max": "1900",
        })
    );

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/language",
        &json!({"language": "en"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["saved"], true);
    let (_, data) = get_authed(&app, &state, URL).await;
    assert_eq!(data["language"]["language"], "en");
}

#[tokio::test]
async fn module_toggle_core_rejection_and_scheduler_reload() {
    let _lock = env_lock().lock().await;
    let (_env, state, app) = setup("").await;
    let reloads = Arc::new(AtomicUsize::new(0));
    state
        .set_scheduler(Arc::new(FakeScheduler(reloads.clone())))
        .await;

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/modules",
        &json!({"module": "genetics", "enabled": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["saved"], true);
    assert_eq!(reloads.load(Ordering::SeqCst), 1);

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/modules",
        &json!({"module": "today", "enabled": false}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["detail"]
        .as_str()
        .unwrap_or("")
        .contains("unknown module 'today'"));

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/modules",
        &json!({"module": "weight", "enabled": false}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["detail"].as_str().unwrap_or("").contains("core"));

    let (_, data) = get_authed(&app, &state, URL).await;
    assert_eq!(data["modules"]["enabled_modules"]["genetics"], false);
    let registry = data["modules"]["registry"].as_array().unwrap();
    assert!(registry.iter().any(|m| m["key"] == "genetics"));
    assert!(registry
        .iter()
        .any(|m| m["key"] == "weight" && m["core"] == true));
}

#[tokio::test]
async fn env_integration_updates_keep_comments_and_redact_secrets() {
    let _lock = env_lock().lock().await;
    let (env, state, app) =
        setup("# Comment\nVITALS_OPENROUTER_API_KEY=existing_key\nVITALS_HEIGHT_CM=190\n").await;

    let sentinel = "••••••••";
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/ai",
        &json!({
            "openrouter_api_key": sentinel,
            "openrouter_base_url": "",
            "llm_model_digest": "anthropic/claude-3-opus",
            "llm_model_parser": " google/gemini-2.5-flash ",
            "llm_model_brief": "",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["saved"], true);
    let text = env.contents();
    assert!(text.contains("# Comment"));
    assert!(text.contains("VITALS_OPENROUTER_API_KEY=existing_key"));
    assert!(text.contains("VITALS_LLM_MODEL_DIGEST=anthropic/claude-3-opus"));
    assert!(text.contains("VITALS_OPENROUTER_BASE_URL=\n"));
    assert!(text.contains("VITALS_LLM_MODEL_PARSER=google/gemini-2.5-flash"));
    assert!(text.contains("VITALS_LLM_MODEL_BRIEF=\n"));

    let (status, _, bytes) = {
        let cookie = session_cookie(&state);
        send(
            &app,
            Method::POST,
            "/api/v1/settings/ai",
            Some(Body::from(
                json!({"openrouter_api_key": "new_secret_key_555"}).to_string(),
            )),
            &[
                ("cookie", cookie.as_str()),
                ("content-type", "application/json"),
            ],
        )
        .await
    };
    assert_eq!(status, StatusCode::OK);
    assert!(!String::from_utf8_lossy(&bytes).contains("new_secret_key_555"));
    assert!(env
        .contents()
        .contains("VITALS_OPENROUTER_API_KEY=new_secret_key_555"));

    let (status, _, bytes) = {
        let cookie = session_cookie(&state);
        send(
            &app,
            Method::POST,
            "/api/v1/settings/hevy",
            Some(Body::from(
                json!({"hevy_api_key": "hevy_test_secret"}).to_string(),
            )),
            &[
                ("cookie", cookie.as_str()),
                ("content-type", "application/json"),
            ],
        )
        .await
    };
    assert_eq!(status, StatusCode::OK);
    assert!(!String::from_utf8_lossy(&bytes).contains("hevy_test_secret"));
    assert!(env
        .contents()
        .contains("VITALS_HEVY_API_KEY=hevy_test_secret"));

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/garmin",
        &json!({"garmin_email": "runner@example.com", "garmin_password": "supersecretpassword"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["saved"], true);
    assert!(env
        .contents()
        .contains("VITALS_GARMIN_EMAIL=runner@example.com"));
    assert!(env
        .contents()
        .contains("VITALS_GARMIN_PASSWORD=supersecretpassword"));
    assert_eq!(
        vitals_core::runtime_settings::env("VITALS_GARMIN_EMAIL").as_deref(),
        Some("runner@example.com")
    );
    assert_eq!(
        vitals_core::runtime_settings::env("VITALS_GARMIN_PASSWORD").as_deref(),
        Some("supersecretpassword")
    );

    // Sentinel password keeps the stored one, while the email can change.
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/garmin",
        &json!({"garmin_email": "new@example.com", "garmin_password": sentinel}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(env
        .contents()
        .contains("VITALS_GARMIN_EMAIL=new@example.com"));
    assert!(env
        .contents()
        .contains("VITALS_GARMIN_PASSWORD=supersecretpassword"));
    assert_eq!(
        vitals_core::runtime_settings::env("VITALS_GARMIN_PASSWORD").as_deref(),
        Some("supersecretpassword")
    );

    let (status, _, bytes) = {
        let cookie = session_cookie(&state);
        send(
            &app,
            Method::POST,
            "/api/v1/settings/mcp",
            Some(Body::from(
                json!({"mcp_client_id": "custom-connector", "mcp_client_secret": "connector-secret"})
                    .to_string(),
            )),
            &[
                ("cookie", cookie.as_str()),
                ("content-type", "application/json"),
            ],
        )
        .await
    };
    assert_eq!(status, StatusCode::OK);
    assert!(!String::from_utf8_lossy(&bytes).contains("connector-secret"));
    assert!(env
        .contents()
        .contains("VITALS_MCP_CLIENT_ID=custom-connector"));
    assert!(env
        .contents()
        .contains("VITALS_MCP_CLIENT_SECRET=connector-secret"));
    assert_eq!(
        vitals_core::runtime_settings::env("VITALS_MCP_CLIENT_SECRET").as_deref(),
        Some("connector-secret")
    );

    // OAuth uses the rotated credentials immediately, without a restart.
    let verifier = "rotated-client-verifier-0123456789abcdef";
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(verifier.as_bytes()));
    let redirect_uri = "https://claude.ai/api/mcp/auth_callback";
    let encoded_redirect =
        url::form_urlencoded::byte_serialize(redirect_uri.as_bytes()).collect::<String>();
    let cookie = session_cookie(&state);
    let authorize = format!(
        "/oauth/authorize?response_type=code&client_id=custom-connector&redirect_uri={encoded_redirect}&state=rot&code_challenge={challenge}&code_challenge_method=S256"
    );
    let (status, _, bytes) = send(
        &app,
        Method::GET,
        &authorize,
        None,
        &[("cookie", cookie.as_str()), ("host", "test")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&bytes).contains("/oauth/authorize/approve"));

    let approve_form = format!(
        "client_id=custom-connector&redirect_uri={encoded_redirect}&state=rot&code_challenge={challenge}&code_challenge_method=S256"
    );
    let (status, headers, _) = send(
        &app,
        Method::POST,
        "/oauth/authorize/approve",
        Some(Body::from(approve_form)),
        &[
            ("content-type", "application/x-www-form-urlencoded"),
            ("cookie", cookie.as_str()),
            ("host", "test"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    let location = header_str(&headers, "location").to_string();
    let code = url::form_urlencoded::parse(
        location
            .split_once('?')
            .map(|(_, q)| q)
            .unwrap_or("")
            .as_bytes(),
    )
    .find(|(k, _)| k == "code")
    .map(|(_, v)| v.into_owned())
    .expect("oauth code");

    // The previous secret is rejected immediately.
    let old_secret_form = format!(
        "grant_type=authorization_code&code={code}&redirect_uri={encoded_redirect}&client_id=custom-connector&client_secret=test-mcp-secret&code_verifier={verifier}"
    );
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/oauth/token",
        Some(Body::from(old_secret_form)),
        &[("content-type", "application/x-www-form-urlencoded")],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], "invalid_client");

    // The code was not consumed by the rejected client authentication.
    let token_form = format!(
        "grant_type=authorization_code&code={code}&redirect_uri={encoded_redirect}&client_id=custom-connector&client_secret=connector-secret&code_verifier={verifier}"
    );
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/oauth/token",
        Some(Body::from(token_form)),
        &[("content-type", "application/x-www-form-urlencoded")],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let token_body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(token_body["token_type"], "Bearer");
    assert!(token_body["access_token"]
        .as_str()
        .is_some_and(|t| !t.is_empty()));

    // Newline injection is refused and does not alter the file.
    let before = env.contents();
    let (status, _, _) = {
        let cookie = session_cookie(&state);
        send(
            &app,
            Method::POST,
            "/api/v1/settings/ai",
            Some(Body::from(
                json!({"openrouter_base_url": "evil\nVITALS_SESSION_SECRET=x"}).to_string(),
            )),
            &[
                ("cookie", cookie.as_str()),
                ("content-type", "application/json"),
            ],
        )
        .await
    };
    assert_ne!(status, StatusCode::OK);
    assert_eq!(env.contents(), before);
}

#[tokio::test]
async fn password_change_validates_and_writes_hash_live() {
    let _lock = env_lock().lock().await;
    let (env, state, app) = setup("VITALS_AUTH_PASSWORD_HASH=old_hash\n").await;
    assert!(TEST_PASSWORD_HASH.len() > 10);

    for (old, new, confirm, reason) in [
        (
            "wrongpassword",
            "newpassword123",
            "newpassword123",
            "wrong_password",
        ),
        (
            "password",
            "newpass123",
            "different456",
            "password_mismatch",
        ),
        ("password", "short", "short", "password_too_short"),
    ] {
        let (status, body) = post_json_authed(
            &app,
            &state,
            Method::POST,
            "/api/v1/settings/password",
            &json!({
                "old_password": old,
                "new_password": new,
                "new_password_confirm": confirm,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reason}");
        assert_eq!(body["detail"], reason);
        assert_eq!(env.contents(), "VITALS_AUTH_PASSWORD_HASH=old_hash\n");
    }

    let cookie = session_cookie(&state);
    let (status, headers, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/settings/password",
        Some(Body::from(
            json!({
                "old_password": "password",
                "new_password": "freshpassword123",
                "new_password_confirm": "freshpassword123",
            })
            .to_string(),
        )),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", "application/json"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["saved"], true);
    let set_cookie = header_str(&headers, "set-cookie");
    assert!(set_cookie.contains("vitals_session="));
    assert!(set_cookie.contains("Max-Age="));
    let content = env.contents();
    assert!(content.contains("$2"));
    assert!(!content.contains("old_hash"));
    let stored =
        vitals_core::runtime_settings::env("VITALS_AUTH_PASSWORD_HASH").unwrap_or_default();
    assert!(vitals_security::passwords::verify_password(
        "freshpassword123",
        Some(&stored)
    ));
    assert!(!vitals_security::passwords::verify_password(
        "password",
        Some(&stored)
    ));

    // Password login verifies against the rotated hash immediately.
    let old_login = format!("username={TEST_USERNAME}&password={TEST_PASSWORD}");
    let (status, _, _) = send(
        &app,
        Method::POST,
        "/login",
        Some(Body::from(old_login)),
        &[("content-type", "application/x-www-form-urlencoded")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let new_login = format!("username={TEST_USERNAME}&password=freshpassword123");
    let (status, headers, bytes) = send(
        &app,
        Method::POST,
        "/login",
        Some(Body::from(new_login)),
        &[("content-type", "application/x-www-form-urlencoded")],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SEE_OTHER,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(header_str(&headers, "location"), "/");
    assert!(header_str(&headers, "set-cookie").contains("vitals_session="));
}

#[tokio::test]
async fn twofa_lifecycle_start_enable_disable() {
    let _lock = env_lock().lock().await;
    let (_env, state, app) = setup("").await;

    let (status, started) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/2fa/start",
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let secret_display = started["secret"].as_str().expect("secret");
    assert!(secret_display.contains(' '));
    let uri = started["otpauth_uri"].as_str().expect("otpauth uri");
    assert!(uri.starts_with("otpauth://totp/"));
    let qr_svg = started["qr_svg"].as_str().expect("qr svg");
    assert!(qr_svg.contains("<svg"));
    assert!(
        !qr_svg.contains("M2 2h7v7H2z"),
        "QR must not be the old stub"
    );
    assert_eq!(
        decode_qr_svg(qr_svg),
        uri,
        "start/2fa QR must encode the otpauth URI"
    );

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/2fa/enable",
        &json!({"code": "000000"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], "twofa_bad_code");

    let (secret, code) = {
        let mut conn = state.db.acquire().await.unwrap();
        let st = twofa_service::get_state(&mut conn).await.unwrap();
        let secret = st.secret.expect("secret");
        let step = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            / twofa_service::STEP_SECONDS;
        let code = twofa_service::code_at(&secret, step).unwrap();
        (secret, code)
    };
    assert!(!secret.is_empty());

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/2fa/enable",
        &json!({"code": code}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["saved"], true);

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/2fa/start",
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], "twofa_already_enabled");

    let (_, data) = get_authed(&app, &state, URL).await;
    assert_eq!(data["security"]["twofa_enabled"], true);
    assert_eq!(data["security"]["twofa_pending"], false);

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/2fa/disable",
        &json!({"code": "000000"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], "twofa_bad_code");

    // Enable and disable in separate TOTP steps so replay protection rejects
    // reusing the enrolment code within the same 30-second window.
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/2fa/disable",
        &json!({"code": code}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], "twofa_bad_code");
    let next_step = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        / twofa_service::STEP_SECONDS
        + 1;
    let next_code = twofa_service::code_at(&secret, next_step).unwrap();
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/2fa/disable",
        &json!({"code": next_code}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["saved"], true);
    let (_, data) = get_authed(&app, &state, URL).await;
    assert_eq!(data["security"]["twofa_enabled"], false);
}

#[tokio::test]
async fn passkeys_options_verify_errors_and_delete() {
    let _lock = env_lock().lock().await;
    let (_env, state, app) = setup("").await;
    let (status, data) = get_authed(&app, &state, URL).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["security"]["passkeys_available"], false);
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/passkeys/register/options",
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");
    assert!(body["message"]
        .as_str()
        .unwrap_or("")
        .contains("VITALS_PUBLIC_ORIGIN"));

    for (payload, expected) in [
        (json!({}), StatusCode::UNPROCESSABLE_ENTITY),
        (
            json!({"credential": {}, "name": null}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (json!({"credential": {}}), StatusCode::BAD_REQUEST),
    ] {
        let (status, _) = post_json_authed(
            &app,
            &state,
            Method::POST,
            "/api/v1/settings/passkeys/register/verify",
            &payload,
        )
        .await;
        assert_eq!(status, expected);
    }

    let mut web = test_web_config();
    web.public_origin = "https://vitals.test".to_string();
    let state = test_state_with_web(web).await;
    let app = build_app(state.clone());
    // Switch UI language to English for predictable passkey error text.
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/language",
        &json!({"language": "en"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let cookie = session_cookie(&state);
    let (status, headers, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/settings/passkeys/register/options",
        Some(Body::from("{}")),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", "application/json"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let options: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(options["rp"]["id"], "vitals.test");
    assert!(options["challenge"].as_str().unwrap().len() > 10);
    assert_eq!(options["authenticatorSelection"]["residentKey"], "required");
    assert_eq!(
        options["authenticatorSelection"]["userVerification"],
        "required"
    );
    assert_eq!(options["attestation"], "none");
    assert!(options["excludeCredentials"].is_array());
    let set_cookie = header_str(&headers, "set-cookie");
    assert!(set_cookie.contains("vitals_passkey="));
    let ceremony_cookie = set_cookie
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    assert!(ceremony_cookie.starts_with("vitals_passkey="));

    let (status, data) = get_authed(&app, &state, URL).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["security"]["passkeys_available"], true);
    assert_eq!(data["security"]["passkey_rp_id"], "vitals.test");

    // Verify without ceremony cookie -> expired message, 400 invalid.
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/passkeys/register/verify",
        &json!({"credential": {"id": "x", "rawId": "x", "type": "public-key", "response": {}}, "name": "iPhone"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");
    assert_eq!(body["message"], "That took too long. Try again.");

    // With a valid ceremony cookie but garbage credential -> passkey_failed.
    let with_cookie = format!("{}; {}", cookie, ceremony_cookie);
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/settings/passkeys/register/verify",
        Some(Body::from(
            json!({"credential": {"id": "x", "rawId": "x", "type": "public-key", "response": {}}, "name": "iPhone"})
                .to_string(),
        )),
        &[
            ("cookie", with_cookie.as_str()),
            ("content-type", "application/json"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], "invalid");
    assert_eq!(body["message"], "The passkey wasn't added. Try again.");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::DELETE,
        "/api/v1/settings/passkeys/999",
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "not_found"}));
}

#[tokio::test]
async fn proactive_prefs_save_clamp_and_reload_scheduler() {
    let _lock = env_lock().lock().await;
    let (_env, state, app) = setup("").await;
    let reloads = Arc::new(AtomicUsize::new(0));
    state
        .set_scheduler(Arc::new(FakeScheduler(reloads.clone())))
        .await;

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/proactive",
        &json!({
            "brief_time": "10:30",
            "evening_time": "21:00",
            "daily_budget": 5,
            "nudges": ["activity", "nutrition"],
            "week_template": {
                "mon": {"where": "office", "gym": true, "load": "normal"},
                "tue": {"where": "remote", "gym": false}
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["saved"], true);
    assert_eq!(body["adjusted"], false);
    assert!(reloads.load(Ordering::SeqCst) >= 1);

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/proactive",
        &json!({"weekly_digest_enabled": true, "bot_enabled": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["saved"], true);

    let (_, data) = get_authed(&app, &state, URL).await;
    let proactive = &data["proactive"];
    assert_eq!(proactive["brief_time"], "10:30");
    assert_eq!(proactive["evening_time"], "21:00");
    assert_eq!(proactive["daily_budget"], 5);
    assert_eq!(proactive["nudges"]["activity"], true);
    assert_eq!(proactive["nudges"]["nutrition"], true);
    assert_eq!(proactive["nudges"]["data"], false);
    assert_eq!(proactive["weekly_digest_enabled"], true);
    assert_eq!(proactive["bot_enabled"], false);
    assert_eq!(proactive["week_template"]["mon"]["gym"], true);
    assert_eq!(proactive["week_template"]["tue"]["where"], "remote");
    assert_eq!(proactive["week_template"]["sun"]["where"], "off");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/proactive",
        &json!({"daily_budget": 9000}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["saved"], true);
    assert_eq!(body["adjusted"], true);
    let (_, data) = get_authed(&app, &state, URL).await;
    assert_eq!(data["proactive"]["daily_budget"], 12);
}

#[tokio::test]
async fn garmin_weight_toggle_send_now_and_rate_limits() {
    let _lock = env_lock().lock().await;
    let (_env, state, app) = setup("").await;
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/garmin/weight-toggle",
        &json!({"enabled": true}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], "credentials_required");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/garmin/weight/send-now",
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"status": "disabled"}));

    let (env, state, app) =
        setup("VITALS_GARMIN_EMAIL=a@b.com\nVITALS_GARMIN_PASSWORD=pass\n").await;
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/garmin/weight-toggle",
        &json!({"enabled": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["saved"], true);
    assert_eq!(
        vitals_core::runtime_settings::env("VITALS_GARMIN_EMAIL").as_deref(),
        Some("a@b.com")
    );
    assert_eq!(
        vitals_core::runtime_settings::env("VITALS_GARMIN_PASSWORD").as_deref(),
        Some("pass")
    );
    {
        let mut conn = state.db.acquire().await.unwrap();
        let status_view = vitals_garmin::garmin_weight_service::get_status(&mut conn)
            .await
            .unwrap();
        assert!(status_view.enabled);
    }
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/garmin/weight-toggle",
        &json!({"enabled": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["saved"], true);
    {
        let mut conn = state.db.acquire().await.unwrap();
        let status_view = vitals_garmin::garmin_weight_service::get_status(&mut conn)
            .await
            .unwrap();
        assert!(!status_view.enabled);
    }
    assert!(!env.contents().contains("enabled"));
    drop(env);
    drop(state);
    drop(app);

    // send-now rate limit: 6 / 3600
    let (_env2, state2, app2) = setup("").await;
    for i in 0..6 {
        let (status, _) = post_json_authed(
            &app2,
            &state2,
            Method::POST,
            "/api/v1/settings/garmin/weight/send-now",
            &json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "call {i}");
    }
    let (status, body) = post_json_authed(
        &app2,
        &state2,
        Method::POST,
        "/api/v1/settings/garmin/weight/send-now",
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(body["detail"].is_string());
}

#[tokio::test]
async fn export_redacts_secrets_and_export_llm_filters_period() {
    let _lock = env_lock().lock().await;
    let (_env, state, app) = setup("").await;
    {
        let mut conn = state.db.acquire().await.unwrap();
        conn.begin().await.unwrap();
        conn.execute(
            "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
            vec![
                "garmin_oauth_token".into(),
                SqlVal::Json(json!("super-secret-xyz")),
            ],
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }
    let cookie = session_cookie(&state);
    let (status, headers, bytes) = send(
        &app,
        Method::GET,
        "/api/v1/settings/export",
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let disposition = header_str(&headers, "content-disposition");
    assert!(disposition.contains("attachment"));
    assert!(disposition.contains("vitals_backup_"));
    let raw = String::from_utf8_lossy(&bytes);
    assert!(!raw.contains("super-secret-xyz"));
    let full: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(full["metadata"]["version"], "1.0");
    assert_eq!(full["metadata"]["kind"], "full_backup");
    for excluded in ["shared_reports", "environment_samples", "passkeys"] {
        assert!(
            full.get(excluded).is_none(),
            "{excluded} should be excluded"
        );
    }
    let settings_rows = full["app_settings"].as_array().unwrap();
    assert!(!settings_rows
        .iter()
        .any(|r| r["key"] == "garmin_oauth_token"));
    assert!(settings_rows.iter().any(|r| r["key"] == "enabled_modules"));

    // export-llm shares the 2/60 export bucket: this is the second call.
    let (status, headers, bytes) = send(
        &app,
        Method::GET,
        "/api/v1/settings/export-llm?since=2026-04-01&until=2026-04-30",
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let disposition = header_str(&headers, "content-disposition");
    assert!(disposition.contains("vitals_llm_2026-04-01_2026-04-30.json"));
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["profile"]["period"]["since"], "2026-04-01");
    assert_eq!(body["profile"]["period"]["until"], "2026-04-30");
    assert!(body.get("weight_history").is_some());
    assert!(!String::from_utf8_lossy(&bytes).contains("super-secret-xyz"));

    // Third export in the window is rate limited.
    let (status, _, _) = send(
        &app,
        Method::GET,
        "/api/v1/settings/export",
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

    // Invalid period on a fresh state returns 400 invalid.
    let (_env2, state2, app2) = setup("").await;
    let (status, body) = get_authed(
        &app2,
        &state2,
        "/api/v1/settings/export-llm?since=2026-05-01&until=2026-04-01",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");
    assert!(body["message"].is_string());
}

#[tokio::test]
async fn import_roundtrip_preserves_secrets_and_validates_file() {
    let _lock = env_lock().lock().await;
    let (_env, state, app) = setup("").await;
    {
        let mut conn = state.db.acquire().await.unwrap();
        conn.begin().await.unwrap();
        conn.execute(
            "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
            vec![
                "twofa_secret".into(),
                SqlVal::Json(json!({"secret": "KEEP_ME", "confirmed": true})),
            ],
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }
    let cookie = session_cookie(&state);
    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/api/v1/settings/export",
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let snapshot: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(!snapshot["app_settings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["key"] == "twofa_secret"));
    // Plant a credential in a copy -> must be ignored on restore.
    let mut planted = snapshot.clone();
    planted["app_settings"].as_array_mut().unwrap().push(json!({
        "key": "twofa_secret",
        "value": {"secret": "PLANTED", "confirmed": true}
    }));
    let (status, _, bytes) = post_multipart(
        &app,
        &state,
        "backup.json",
        serde_json::to_string(&planted).unwrap().as_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["restored"], true);
    assert!(body["summary"].is_string());
    {
        let mut conn = state.db.acquire().await.unwrap();
        let st = twofa_service::get_state(&mut conn).await.unwrap();
        assert_eq!(st.secret.as_deref(), Some("KEEP_ME"));
        assert!(st.enabled());
    }

    // Bad extension -> 415.
    let (status, _, bytes) = post_multipart(&app, &state, "backup.txt", b"not json").await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(body["detail"]
        .as_str()
        .unwrap_or("")
        .contains("Unsupported file type"));
    // Bad JSON -> 400.
    let (_env2, state2, app2) = setup("").await;
    let (status, _, bytes) = post_multipart(&app2, &state2, "backup.json", b"{oops").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(body["detail"].as_str().unwrap_or("").contains("JSON"));
    // Missing metadata -> 400.
    let (status, _, _) =
        post_multipart(&app2, &state2, "backup.json", br#"{"weight_logs": []}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn restart_returns_restarting() {
    let _lock = env_lock().lock().await;
    let (env, state, app) = setup("").await;
    let marker = env.dir.join("restart.marker");
    std::env::set_var("VITALS_RESTART_MARKER", &marker);
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/restart",
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"status": "restarting"}));
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap_or_default(),
        format!("{TEST_USERNAME}\n")
    );
    // VITALS_RESTART_DISABLE=1 is set by EnvGuard: the delayed SIGTERM branch
    // must not fire and kill this test process.
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
}

#[tokio::test]
async fn openrouter_base_url_validation_blocks_ssrf() {
    let _lock = env_lock().lock().await;
    let (env, state, app) =
        setup("VITALS_OPENROUTER_BASE_URL=https://openrouter.ai/api/v1\n").await;
    let before = env.contents();

    for bad in [
        "http://openrouter.ai/api/v1",
        "https://127.0.0.1/api/v1",
        "https://169.254.169.254/latest/meta-data",
        "https://[::1]/api/v1",
        "https://10.0.0.5/api/v1",
        "https://192.168.1.10/api/v1",
        "https://localhost:8443/api/v1",
        "https://printer.local/api/v1",
        "https://user:pass@openrouter.ai/api/v1",
        "https://user@openrouter.ai/api/v1",
        "https://evil.example/api/v1",
        "ftp://openrouter.ai/api/v1",
        "not a url",
        "https://openrouter.ai/api/v1\nVITALS_SESSION_SECRET=x",
    ] {
        let (status, body) = post_json_authed(
            &app,
            &state,
            Method::POST,
            "/api/v1/settings/ai",
            &json!({"openrouter_base_url": bad, "openrouter_api_key": "should_not_save"}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        assert_eq!(
            body["detail"][0]["loc"],
            json!(["body", "openrouter_base_url"])
        );
        assert!(body["detail"][0]["msg"]
            .as_str()
            .is_some_and(|m| !m.is_empty()));
        assert_eq!(
            env.contents(),
            before,
            "invalid URL must not write .env: {bad}"
        );
        assert_eq!(
            vitals_core::runtime_settings::env("VITALS_OPENROUTER_API_KEY")
                .or_else(|| std::env::var("VITALS_OPENROUTER_API_KEY").ok()),
            None
        );
    }

    // Default trusted host and subdomain work.
    for good in [
        "https://openrouter.ai/api/v1",
        "https://api.openrouter.ai/v1",
    ] {
        let (status, body) = post_json_authed(
            &app,
            &state,
            Method::POST,
            "/api/v1/settings/ai",
            &json!({"openrouter_base_url": good}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{good}: {body}");
        assert_eq!(body["saved"], true);
        assert!(env
            .contents()
            .contains(&format!("VITALS_OPENROUTER_BASE_URL={good}")));
    }

    // Explicit allowlist enables a custom public host; clearing still works.
    std::env::set_var("VITALS_OPENROUTER_ALLOWED_HOSTS", "llm.example.com");
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/ai",
        &json!({"openrouter_base_url": "https://llm.example.com/v1"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(env
        .contents()
        .contains("VITALS_OPENROUTER_BASE_URL=https://llm.example.com/v1"));
    std::env::remove_var("VITALS_OPENROUTER_ALLOWED_HOSTS");
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/ai",
        &json!({"openrouter_base_url": ""}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn password_change_and_mcp_secret_rotation_revoke_mcp_tokens() {
    let _lock = env_lock().lock().await;
    let (env, state, app) = setup("").await;
    let validator = vitals_web::validator_from_config(&state.web_config);
    let secret = vitals_web::test_support::TEST_SESSION_SECRET;
    let serializer =
        vitals_security::URLSafeTimedSerializer::new(secret, vitals_security::SALT_MCP);
    let token_at = |ts: i64| {
        serializer
            .dumps_at(
                &json!({
                    "username": TEST_USERNAME,
                    "client_id": "vitals-claude-connector",
                    "type": "mcp_access_token",
                }),
                ts,
            )
            .expect("token")
    };
    let now = vitals_security::unix_now();

    let old_token = token_at(now - 3600);
    assert!(validator.validate(&old_token));
    assert_eq!(
        vitals_security::mcp_token_issued_at(&old_token),
        Some(now - 3600)
    );
    let old_session =
        vitals_security::URLSafeTimedSerializer::new(secret, vitals_security::SALT_SESSION)
            .dumps_at(&TEST_USERNAME, now - 3600)
            .expect("old session token");
    let old_session_cookie = format!("vitals_session={old_session}");
    {
        let (status, _, _) = send(
            &app,
            Method::GET,
            URL,
            None,
            &[("cookie", old_session_cookie.as_str())],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "old session works before password change"
        );
    }

    // Password change revokes tokens issued before the change.
    let (status, headers, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/settings/password",
        Some(Body::from(
            json!({
                "old_password": TEST_PASSWORD,
                "new_password": "freshpassword123",
                "new_password_confirm": "freshpassword123",
            })
            .to_string(),
        )),
        &[
            ("cookie", session_cookie(&state).as_str()),
            ("content-type", "application/json"),
        ],
    )
    .await;
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let env_text = env.contents();
    let revoked_after_password: i64 = env_value(&env_text, "VITALS_MCP_TOKENS_REVOKED_BEFORE")
        .expect("revocation timestamp in .env")
        .parse()
        .expect("unix ts");
    assert!(revoked_after_password >= now);
    assert_eq!(
        vitals_core::runtime_settings::env("VITALS_MCP_TOKENS_REVOKED_BEFORE")
            .and_then(|v| v.parse::<i64>().ok()),
        Some(revoked_after_password)
    );
    assert!(!validator.validate(&old_token), "old token must be revoked");
    // Other stateless session cookies issued before the password change are
    // rejected too; a freshly minted session cookie still authenticates.
    let (status, _, _) = send(
        &app,
        Method::GET,
        URL,
        None,
        &[("cookie", old_session_cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let fresh_set_cookie = headers
        .get_all("set-cookie")
        .iter()
        .find_map(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .unwrap_or("")
        .to_string();
    // Fresh cookie minted by update_password authenticates after 1s (itsdangerous
    // timestamps have 1s resolution and revocation uses strict `issued_at > revoked_before`).
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (status, _, _) = send(
        &app,
        Method::GET,
        URL,
        None,
        &[("cookie", fresh_set_cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // A token issued in the same second as the revocation (at `revoked_after_password`)
    // is rejected under strict `issued_at > revoked_before`.
    assert!(!validator.validate(&token_at(revoked_after_password)));
    assert!(validator.validate(&token_at(revoked_after_password + 1)));

    // A token minted strictly after the revocation passes too.
    let token_after_password =
        vitals_security::create_mcp_access_token(secret, TEST_USERNAME, "vitals-claude-connector")
            .expect("fresh token");
    let issued_after_password =
        vitals_security::mcp_token_issued_at(&token_after_password).expect("issued_at");
    assert!(issued_after_password > revoked_after_password);
    assert!(validator.validate(&token_after_password));

    // Rotating mcp_client_secret revokes tokens issued before that moment too.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/mcp",
        &json!({"mcp_client_secret": "new-mcp-secret-123"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let env_text = env.contents();
    let revoked_after_mcp: i64 = env_value(&env_text, "VITALS_MCP_TOKENS_REVOKED_BEFORE")
        .expect("revocation timestamp in .env")
        .parse()
        .expect("unix ts");
    assert!(revoked_after_mcp > issued_after_password);
    assert!(!validator.validate(&token_after_password));
    assert!(!validator.validate(&token_at(revoked_after_mcp)));
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert!(validator.validate(&token_at(revoked_after_mcp + 1)));
    let token_after_mcp =
        vitals_security::create_mcp_access_token(secret, TEST_USERNAME, "vitals-claude-connector")
            .expect("fresh token after rotation");
    assert!(vitals_security::mcp_token_issued_at(&token_after_mcp).unwrap() > revoked_after_mcp);
    assert!(validator.validate(&token_after_mcp));
    assert!(env_text.contains("VITALS_MCP_CLIENT_SECRET=new-mcp-secret-123"));
}

#[tokio::test]
async fn oauth_token_endpoint_is_rate_limited() {
    let _lock = env_lock().lock().await;
    let (_env, _state, app) = setup("").await;
    let body = "grant_type=authorization_code&code=bogus&client_id=nope&client_secret=nope";
    for attempt in 1..=20 {
        let (status, _, _) = send(
            &app,
            Method::POST,
            "/oauth/token",
            Some(Body::from(body)),
            &[("content-type", "application/x-www-form-urlencoded")],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "attempt {attempt}");
    }
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/oauth/token",
        Some(Body::from(body)),
        &[("content-type", "application/x-www-form-urlencoded")],
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(json["detail"].is_string());
}

#[tokio::test]
async fn scheduler_reload_failure_is_reported_not_swallowed() {
    let _lock = env_lock().lock().await;
    let (_env, state, app) = setup("").await;
    state.set_scheduler(Arc::new(FailingScheduler)).await;

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/modules",
        &json!({"module": "genetics", "enabled": false}),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"], "scheduler_reload_failed");
    assert!(body["detail"]
        .as_str()
        .unwrap_or("")
        .contains("scheduler boom"));
    assert_ne!(body["saved"], true);

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/profile",
        &json!({"timezone": "Europe/Berlin"}),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"], "scheduler_reload_failed");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/proactive",
        &json!({"brief_time": "08:15"}),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"], "scheduler_reload_failed");

    // Import: export a snapshot first, then import it with the failing scheduler.
    let cookie = session_cookie(&state);
    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/api/v1/settings/export",
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, bytes) = post_multipart(&app, &state, "backup.json", &bytes).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], "scheduler_reload_failed");
}

#[cfg(unix)]
#[tokio::test]
async fn env_file_is_written_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let _lock = env_lock().lock().await;
    let (env, state, app) = setup("VITALS_HEIGHT_CM=190\n").await;
    std::fs::set_permissions(&env.path, std::fs::Permissions::from_mode(0o644))
        .expect("chmod old env");
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/ai",
        &json!({"llm_model_brief": "gpt-4o-mini"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mode = std::fs::metadata(&env.path)
        .expect("env metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "final .env must be owner-only, got {mode:o}");
    let tmp = PathBuf::from(format!("{}.tmp", env.path.to_string_lossy()));
    assert!(!tmp.exists(), "temp env file must not be left behind");
}

#[tokio::test]
async fn env_write_fails_without_wiping_unreadable_env_file() {
    let _lock = env_lock().lock().await;
    let (env, state, app) = setup("VITALS_SESSION_SECRET=keep-me\n").await;
    let corrupted = b"# bad\xffbyte\nVITALS_SESSION_SECRET=keep-me\n";
    std::fs::write(&env.path, corrupted).expect("write non-utf8 env");

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/ai",
        &json!({"llm_model_brief": "gpt-4o-mini"}),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        std::fs::read(&env.path).expect("env file preserved"),
        corrupted
    );

    // Missing file (ErrorKind::NotFound) still creates a fresh .env cleanly.
    std::fs::remove_file(&env.path).expect("remove env");
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/ai",
        &json!({"llm_model_brief": "gpt-4o-mini"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(env
        .contents()
        .contains("VITALS_LLM_MODEL_BRIEF=gpt-4o-mini"));
}

#[tokio::test]
async fn read_settings_fails_on_unreadable_env_file_and_tolerates_missing() {
    let _lock = env_lock().lock().await;
    let (env, state, app) = setup("VITALS_OPENROUTER_API_KEY=sk-secret\n").await;
    std::fs::write(
        &env.path,
        b"\xff\xfe\nVITALS_OPENROUTER_API_KEY=sk-secret\n",
    )
    .expect("write non-utf8 env");

    let (status, _) = get_authed(&app, &state, URL).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

    // Missing file falls back to empty values.
    std::fs::remove_file(&env.path).expect("remove env");
    let (status, body) = get_authed(&app, &state, URL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ai"]["openrouter_api_key_set"], false);
}
