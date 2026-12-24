//! Shared helpers for Rust integration tests (in-memory SQLite + Redis, mock
//! credentials mirroring `tests/conftest.py`).

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use std::sync::Arc;
use tower::ServiceExt;
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::Db;
use vitals_core::migrate::migrate;
use vitals_runtime::{AppState, RedisHandle};

pub const TEST_USERNAME: &str = "tester";
pub const TEST_PASSWORD: &str = "password";
pub const TEST_PASSWORD_HASH: &str = "$2b$04$V2PTdRXGL2bhQbX8frCBeuQp8X01Cj84UQCRKDsVNGAOU/siMDlha";
pub const TEST_SESSION_SECRET: &str = "test-session-secret";

pub fn test_web_config() -> WebConfig {
    WebConfig {
        session_secret: TEST_SESSION_SECRET.to_string(),
        auth_username: TEST_USERNAME.to_string(),
        auth_password_hash: TEST_PASSWORD_HASH.to_string(),
        session_ttl: 30 * 24 * 3600,
        cookie_secure: false,
        cookie_samesite: "lax".to_string(),
        mcp_client_id: "vitals-claude-connector".to_string(),
        mcp_client_secret: "test-mcp-secret".to_string(),
        mcp_redirect_hosts: vec![
            "claude.ai".to_string(),
            "oauth-redirect.googleusercontent.com".to_string(),
        ],
        mcp_agent_token: String::new(),
        external_api_token: String::new(),
        public_origin: String::new(),
    }
}

fn ensure_spa_fixture() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // CI builds the real SPA before `cargo test`, but a clean `cargo test`
        // checkout has no ignored `web/static/app` output. The HTML-shell tests
        // only need a shell with the mount node, so create a stand-in if absent.
        let root = std::env::var("VITALS_WEB_STATIC_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/static")
            });
        let app = root.join("app");
        let index = app.join("index.html");
        if !index.exists() {
            let _ = std::fs::create_dir_all(&app);
            let _ = std::fs::write(
                index,
                "<!doctype html><html><body><div id=\"root\"></div></body></html>",
            );
        }
    });
}

pub async fn test_state_with_web(web: WebConfig) -> Arc<AppState> {
    ensure_spa_fixture();
    let db = Db::connect_memory().await.expect("db");
    migrate(&db).await.expect("migrate");
    // Default client RU language, all modules enabled (mirrors tests/conftest.py).
    if let Ok(mut conn) = db.acquire().await {
        let _ = conn
            .execute(
                "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                vec![
                    "ui_language".into(),
                    vitals_core::db::SqlVal::Json(serde_json::json!("ru")),
                ],
            )
            .await;
        let all_on = serde_json::Value::Object(
            vitals_settings::modules_service::MODULE_REGISTRY
                .iter()
                .map(|spec| (spec.key.to_string(), serde_json::Value::Bool(true)))
                .collect(),
        );
        let _ = conn
            .execute(
                "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                vec![
                    "enabled_modules".into(),
                    vitals_core::db::SqlVal::Json(all_on),
                ],
            )
            .await;
        let _ = conn.commit().await;
    }
    let mut core = CoreConfig::defaults();
    core.database_url = "sqlite::memory:".to_string();
    AppState::new(db, RedisHandle::memory(), core, web)
}

pub async fn test_state() -> Arc<AppState> {
    test_state_with_web(test_web_config()).await
}

pub fn session_cookie(state: &AppState) -> String {
    let token = vitals_security::create_session(
        &state.web_config.session_secret,
        &state.web_config.auth_username,
    )
    .expect("token");
    format!("vitals_session={token}")
}

pub async fn send(
    app: &Router,
    method: Method,
    path: &str,
    body: Option<Body>,
    headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(path);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let req = match body {
        Some(b) => builder
            .body(b)
            .unwrap_or_else(|_| Request::new(Body::empty())),
        None => builder
            .body(Body::empty())
            .unwrap_or_else(|_| Request::new(Body::empty())),
    };
    let resp = app.clone().oneshot(req).await.expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap_or_default()
        .to_vec();
    (status, headers, bytes)
}

pub async fn get_authed(
    app: &Router,
    state: &AppState,
    path: &str,
) -> (StatusCode, serde_json::Value) {
    let cookie = session_cookie(state);
    let (status, _, bytes) =
        send(app, Method::GET, path, None, &[("cookie", cookie.as_str())]).await;
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}

pub async fn post_json_authed(
    app: &Router,
    state: &AppState,
    method: Method,
    path: &str,
    body: &serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let cookie = session_cookie(state);
    let (status, _, bytes) = send(
        app,
        method,
        path,
        Some(Body::from(body.to_string())),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", "application/json"),
        ],
    )
    .await;
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}

pub fn form_headers(cookie: Option<&str>) -> Vec<(&'static str, String)> {
    let mut v = vec![(
        "content-type",
        "application/x-www-form-urlencoded".to_string(),
    )];
    if let Some(c) = cookie {
        v.push(("cookie", c.to_string()));
    }
    v
}
