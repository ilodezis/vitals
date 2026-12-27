//! HTTP contract tests for the server-rendered pages, auth perimeter, security
//! middleware, SPA shell/static serving, 2FA and the OAuth token flow. Ported
//! from the Python web contract suites (`tests/test_web.py`,
//! `test_public_report.py`, `test_spa_serving.py`, `test_csp.py`,
//! `test_security_headers.py`, `test_mcp_oauth.py`, ...).

use axum::body::Body;
use axum::http::{header, Method, StatusCode};
use axum::Router;
use base64::Engine;
use sha2::{Digest, Sha256};
use vitals_runtime::AppState;
use vitals_web::test_support::{
    post_json_authed, send, session_cookie, test_state, test_state_with_web, test_web_config,
    TEST_PASSWORD, TEST_USERNAME,
};
use vitals_web::{build_app, test_support};

fn header_str<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

fn body_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).to_string()
}

fn form(parts: &[(&str, &str)]) -> Body {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in parts {
        ser.append_pair(k, v);
    }
    Body::from(ser.finish())
}

fn cookie_pair(set_cookie: &str) -> String {
    set_cookie
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

async fn form_post(
    app: &Router,
    path: &str,
    parts: &[(&str, &str)],
    extra: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut headers: Vec<(&str, &str)> =
        vec![("content-type", "application/x-www-form-urlencoded")];
    headers.extend_from_slice(extra);
    let _ = headers;
    let mut builder = axum::http::Request::builder()
        .method(Method::POST)
        .uri(path);
    builder = builder.header("content-type", "application/x-www-form-urlencoded");
    for (k, v) in extra {
        builder = builder.header(*k, *v);
    }
    let req = builder.body(form(parts)).expect("request");
    let resp = tower::ServiceExt::oneshot(app.clone(), req)
        .await
        .expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap_or_default()
        .to_vec();
    (status, headers, bytes)
}

async fn set_scheduler_heartbeats(state: &AppState) {
    vitals_scheduler::seed_heartbeats(&state.redis).await;
}

fn health_env_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

struct BackupDirGuard {
    dir: std::path::PathBuf,
}

impl BackupDirGuard {
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "vitals-web-health-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("backup temp dir");
        vitals_core::runtime_settings::set_env("VITALS_BACKUP_STATUS_DIR", &dir.to_string_lossy());
        let guard = Self { dir };
        guard.fresh_ok();
        guard
    }

    fn fresh_ok(&self) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = std::fs::remove_file(self.dir.join("backup_failed"));
        std::fs::write(self.dir.join("backup_ok"), format!("{now}\n")).expect("write backup_ok");
    }

    fn mark_failed(&self) {
        std::fs::write(self.dir.join("backup_failed"), "").expect("write backup_failed");
    }

    fn mark_stale(&self) {
        let _ = std::fs::remove_file(self.dir.join("backup_failed"));
        let old = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
            .saturating_sub(48 * 3600);
        std::fs::write(self.dir.join("backup_ok"), format!("{old}\n"))
            .expect("write stale backup_ok");
    }

    fn remove_marker(&self) {
        let _ = std::fs::remove_file(self.dir.join("backup_ok"));
        let _ = std::fs::remove_file(self.dir.join("backup_failed"));
    }
}

impl Drop for BackupDirGuard {
    fn drop(&mut self) {
        vitals_core::runtime_settings::discard("VITALS_BACKUP_STATUS_DIR");
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn health_reports_503_until_scheduler_heartbeats_then_ok() {
    let _health = health_env_lock().lock().await;
    let _backup = BackupDirGuard::new("ok");
    let state = test_state().await;
    let app = build_app(state.clone());

    let (status, _, bytes) = send(&app, Method::GET, "/health", None, &[]).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["status"], "error");
    assert_eq!(body["database"], "ok");
    assert_eq!(body["redis"], "ok");
    assert_eq!(body["scheduler"], "stale");
    assert_eq!(body["backup"], "ok");
    assert!(body.get("stale_jobs").is_none());

    set_scheduler_heartbeats(&state).await;
    let (status, _, bytes) = send(&app, Method::GET, "/health", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["scheduler"], "ok");
    assert_eq!(body["backup"], "ok");
    assert!(body.get("stale_jobs").is_none());
    assert!(body.get("scheduler_heartbeat_age_seconds").is_none());

    let cookie = session_cookie(&state);
    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/health",
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(body.get("scheduler_heartbeat_age_seconds").is_some());
    assert!(body.get("stale_jobs").is_some());
}

#[tokio::test]
async fn health_fails_for_missing_stale_or_failed_backup_markers() {
    let _health = health_env_lock().lock().await;
    let backup = BackupDirGuard::new("states");
    let state = test_state().await;
    set_scheduler_heartbeats(&state).await;
    let app = build_app(state.clone());

    for (case, expected_value) in [
        ("stale", "stale"),
        ("failed", "failed"),
        ("missing-marker", "failed"),
    ] {
        match case {
            "stale" => backup.mark_stale(),
            "failed" => backup.mark_failed(),
            _ => backup.remove_marker(),
        }
        let (status, _, bytes) = send(&app, Method::GET, "/health", None, &[]).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{case}");
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "error", "{case}");
        assert_eq!(body["backup"], expected_value, "{case}");
    }

    // Pointing at a nonexistent status directory is also unhealthy.
    vitals_core::runtime_settings::set_env(
        "VITALS_BACKUP_STATUS_DIR",
        "C:/definitely/not/a/real/vitals-backup-status-dir",
    );
    let (status, _, bytes) = send(&app, Method::GET, "/health", None, &[]).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["backup"], "failed");

    backup.fresh_ok();
    vitals_core::runtime_settings::set_env(
        "VITALS_BACKUP_STATUS_DIR",
        &backup.dir.to_string_lossy(),
    );
    let (status, _, bytes) = send(&app, Method::GET, "/health", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["backup"], "ok");
}

#[tokio::test]
async fn login_page_renders_and_failure_shows_localized_error() {
    let state = test_state().await;
    let app = build_app(state.clone());

    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/login",
        None,
        &[("accept", "text/html")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = body_text(&bytes);
    assert!(html.contains("С возвращением"), "{html}");
    assert!(html.contains(r#"id="lg-username""#));
    assert!(html.contains(r#"id="lg-password""#));
    assert!(!html.contains("Личный кабинет здоровья"));

    let (status, _, bytes) = form_post(
        &app,
        "/login",
        &[("username", "wrong-user"), ("password", "wrong-password")],
        &[("accept", "text/html")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = body_text(&bytes);
    assert!(
        html.contains("Неверное имя пользователя или пароль"),
        "{html}"
    );
    assert!(!html.contains("Ошибка: "));
    assert!(html.contains("lg-field is-error"));
}

#[tokio::test]
async fn login_success_redirects_and_sets_cookie_with_open_redirect_guard() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let before = vitals_core::timeutils::now_utc().as_second();

    let (status, headers, _) = form_post(
        &app,
        "/login",
        &[
            ("username", TEST_USERNAME),
            ("password", TEST_PASSWORD),
            ("next", "https://evil.com"),
        ],
        &[("accept", "text/html")],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(header_str(&headers, "location"), "/");
    let set_cookie = header_str(&headers, "set-cookie");
    assert!(set_cookie.starts_with("vitals_session="), "{set_cookie}");
    let ttl = state.web_config.session_ttl;
    assert!(set_cookie.contains(&format!("Max-Age={ttl};")));
    let expires = set_cookie
        .split("; ")
        .find_map(|v| v.strip_prefix("expires="))
        .unwrap();
    let issued = jiff::fmt::rfc2822::DateTimeParser::new()
        .parse_timestamp(expires)
        .unwrap()
        .as_second()
        - ttl;
    assert!((before..=vitals_core::timeutils::now_utc().as_second()).contains(&issued));

    let (status, headers, _) = form_post(
        &app,
        "/login",
        &[
            ("username", TEST_USERNAME),
            ("password", TEST_PASSWORD),
            ("next", "//evil.com"),
        ],
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(header_str(&headers, "location"), "/");

    // Tabs and other controls are stripped by browsers/URL parsers; they must
    // never smuggle a protocol-relative redirect through the allowlist.
    for bad_next in ["/\t/evil.com", "/weight\r\n", "/evil\u{0000}"] {
        let (status, headers, _) = form_post(
            &app,
            "/login",
            &[
                ("username", TEST_USERNAME),
                ("password", TEST_PASSWORD),
                ("next", bad_next),
            ],
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{bad_next:?}");
        assert_eq!(header_str(&headers, "location"), "/", "{bad_next:?}");
    }

    let (status, headers, _) = form_post(
        &app,
        "/login",
        &[
            ("username", TEST_USERNAME),
            ("password", TEST_PASSWORD),
            ("next", "/glp1"),
        ],
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(header_str(&headers, "location"), "/glp1");
}

#[tokio::test]
async fn logout_clears_cookies_and_root_redirects_to_today() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let cookie = session_cookie(&state);

    let (status, headers, _) = send(
        &app,
        Method::POST,
        "/logout",
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(header_str(&headers, "location"), "/login");
    let cookies: Vec<&str> = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    assert!(
        cookies
            .iter()
            .any(|c| c.starts_with("vitals_session=") && c.contains("Max-Age=0")),
        "{cookies:?}"
    );

    let (status, headers, _) = send(&app, Method::GET, "/", None, &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(header_str(&headers, "location"), "/today");
}

#[tokio::test]
async fn csrf_origin_check_blocks_cross_origin_posts_only() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let cookie = session_cookie(&state);

    let (status, headers, bytes) = send(
        &app,
        Method::POST,
        "/api/v1/settings/modules",
        Some(Body::from(r#"{"module":"hevy","enabled":false}"#)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", "application/json"),
            ("origin", "http://evil.example"),
            ("host", "test"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_text(&bytes), "Origin not allowed.");
    assert!(header_str(&headers, "x-robots-tag").contains("noindex"));

    // Matching origin passes the middleware (the route itself is covered by
    // the settings API contract tests).
    let (status, _, _) = send(
        &app,
        Method::GET,
        "/api/v1/session",
        None,
        &[
            ("cookie", cookie.as_str()),
            ("origin", "http://test"),
            ("host", "test"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn security_headers_csp_and_branded_404() {
    let state = test_state().await;
    let app = build_app(state.clone());

    for path in ["/", "/login", "/nope-does-not-exist"] {
        let (_, headers, _) = send(
            &app,
            Method::GET,
            path,
            None,
            &[("accept", "text/html"), ("host", "test")],
        )
        .await;
        assert_eq!(
            header_str(&headers, "x-robots-tag"),
            "noindex, nofollow, noarchive",
            "{path}"
        );
        assert_eq!(header_str(&headers, "x-frame-options"), "DENY");
        assert_eq!(header_str(&headers, "x-content-type-options"), "nosniff");
        assert_eq!(
            header_str(&headers, "referrer-policy"),
            "strict-origin-when-cross-origin"
        );
        let csp = header_str(&headers, "content-security-policy");
        assert!(csp.contains("script-src 'self'"), "{csp}");
        assert!(!csp.contains("unsafe-eval"));
        let script_src = csp
            .split(';')
            .map(str::trim)
            .find(|p| p.starts_with("script-src"))
            .unwrap_or("");
        assert!(!script_src.contains("unsafe-inline"), "{script_src}");
    }

    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/no-such-page-anywhere",
        None,
        &[("accept", "text/html"), ("host", "test")],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let html = body_text(&bytes);
    assert!(html.contains(r#"data-history-back="/today""#));
    assert!(!html.contains("<script>"));
    assert!(!html.contains("onclick="));

    // OpenAPI/docs routes are gone.
    for path in ["/openapi.json", "/docs", "/redoc"] {
        let (status, _, bytes) = send(
            &app,
            Method::GET,
            path,
            None,
            &[("accept", "application/json"), ("host", "test")],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        let body: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        if body.is_object() {
            assert_eq!(body["detail"], "Not Found", "{path}");
        }
    }
}

#[tokio::test]
async fn api_requires_session_and_rejects_mcp_token_as_cookie() {
    let state = test_state().await;
    let app = build_app(state.clone());

    let (status, headers, bytes) = send(
        &app,
        Method::GET,
        "/api/v1/session",
        None,
        &[("accept", "application/json")],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(header_str(&headers, "content-type"), "application/json");
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], "unauthenticated");

    let mcp_token = vitals_security::create_mcp_access_token(
        &state.web_config.session_secret,
        TEST_USERNAME,
        &state.web_config.mcp_client_id,
    )
    .unwrap();
    let (status, _, _) = send(
        &app,
        Method::GET,
        "/api/v1/session",
        None,
        &[("cookie", &format!("vitals_session={mcp_token}"))],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Happy path returns the session view.
    let cookie = session_cookie(&state);
    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/api/v1/session",
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["username"], TEST_USERNAME);
    assert_eq!(body["lang"], "ru");
    assert_eq!(body["enabled_modules"]["nutrition"], true);
}

#[tokio::test]
async fn spa_shell_auth_module_gates_and_legacy_redirects() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let cookie = session_cookie(&state);

    // Stranger with HTML navigation gets redirected with a preserved `next`.
    let (status, headers, bytes) = send(
        &app,
        Method::GET,
        "/weight",
        None,
        &[("accept", "text/html")],
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(header_str(&headers, "location"), "/login?next=%2Fweight");
    assert!(!body_text(&bytes).contains("root"));

    // Fetch without session gets 401, not the shell.
    let (status, _, _) = send(&app, Method::GET, "/weight", None, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    for path in [
        "/today",
        "/weight",
        "/weight/measures",
        "/recovery",
        "/recovery/sleep/2026-09-28",
        "/workouts",
        "/share",
        "/settings",
    ] {
        let (status, headers, bytes) = send(
            &app,
            Method::GET,
            path,
            None,
            &[("cookie", cookie.as_str()), ("accept", "text/html")],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(header_str(&headers, "content-type").starts_with("text/html"));
        assert!(header_str(&headers, "cache-control").contains("no-store"));
        let html = body_text(&bytes);
        assert!(
            html.to_lowercase().contains("<div id=\"root\""),
            "{path}: {html}"
        );
    }

    // Switching a module off redirects its screen to /today.
    {
        let mut conn = state.db.acquire().await.unwrap();
        vitals_settings::modules_service::set_module_enabled(
            &mut conn,
            Some(&state.redis),
            "genetics",
            false,
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }
    let (status, headers, _) = send(
        &app,
        Method::GET,
        "/genetics",
        None,
        &[("cookie", cookie.as_str()), ("accept", "text/html")],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(header_str(&headers, "location"), "/today");

    // Legacy addresses move permanently (auth required first).
    for (old, new) in [
        ("/app", "/today"),
        ("/app/", "/today"),
        ("/app/weight", "/weight"),
        (
            "/app/recovery/sleep/2026-09-28",
            "/recovery/sleep/2026-09-28",
        ),
        ("/app/labs?marker=ldl", "/labs?marker=ldl"),
        ("/labs", "/medical"),
        ("/labs?marker=ldl", "/medical?marker=ldl"),
        ("/garmin", "/recovery"),
        ("/garmin/sleep/2026-09-28", "/recovery/sleep/2026-09-28"),
        ("/garmin/activities", "/recovery/activities"),
        ("/recovery/activities", "/workouts"),
        ("/hevy", "/workouts"),
        ("/app//evil.example", "/evil.example"),
    ] {
        let (status, headers, _) =
            send(&app, Method::GET, old, None, &[("cookie", cookie.as_str())]).await;
        assert_eq!(status, StatusCode::MOVED_PERMANENTLY, "{old}");
        assert_eq!(header_str(&headers, "location"), new, "{old}");
    }
    let (status, headers, _) = send(
        &app,
        Method::GET,
        "/app/weight",
        None,
        &[("accept", "text/html")],
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(header_str(&headers, "location").starts_with("/login"));
}

#[tokio::test]
async fn static_assets_cache_and_uploads_are_guarded() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let cookie = session_cookie(&state);

    // Public CSS is reachable anonymously and revalidates (no-cache).
    let (status, headers, bytes) = send(&app, Method::GET, "/static/server.css", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(header_str(&headers, "content-type").contains("text/css"));
    assert_eq!(header_str(&headers, "cache-control"), "no-cache");
    assert!(!bytes.is_empty());

    // Hashed app asset gets a long-lived immutable cache.
    let app_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/static/app");
    std::fs::create_dir_all(app_dir.join("assets")).unwrap();
    let probe_name = format!("rust-probe-{}.js", uuid::Uuid::new_v4().simple());
    let probe_path = app_dir.join("assets").join(&probe_name);
    std::fs::write(&probe_path, b"console.log(1)").unwrap();
    let url = format!("/static/app/assets/{probe_name}");
    let (status, headers, _) = send(&app, Method::GET, &url, None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header_str(&headers, "cache-control"),
        "public, max-age=31536000, immutable"
    );
    let _ = std::fs::remove_file(&probe_path);

    let (status, headers, _) = send(
        &app,
        Method::GET,
        "/static/app/assets/absent-000000.js",
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!header_str(&headers, "cache-control").contains("immutable"));

    // Service worker is allowed to control the site and is never pinned.
    let sw_path = app_dir.join("sw.js");
    let sw_existed = sw_path.exists();
    if !sw_existed {
        std::fs::write(&sw_path, b"self.addEventListener('install', () => {});").unwrap();
    }
    let (status, headers, _) = send(&app, Method::GET, "/static/app/sw.js", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_str(&headers, "service-worker-allowed"), "/");
    assert_eq!(header_str(&headers, "cache-control"), "no-cache");
    if !sw_existed {
        let _ = std::fs::remove_file(&sw_path);
    }

    // Uploaded medical files are guarded ahead of the public /static mount.
    let uploads_dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/static/uploads");
    std::fs::create_dir_all(&uploads_dir).unwrap();
    let upload_name = format!("rust-upload-probe-{}.txt", uuid::Uuid::new_v4().simple());
    let upload_path = uploads_dir.join(&upload_name);
    std::fs::write(&upload_path, b"lab sheet bytes").unwrap();
    let upload_url = format!("/static/uploads/{upload_name}");

    let (status, _, bytes) = send(&app, Method::GET, &upload_url, None, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!body_text(&bytes).contains("lab sheet bytes"));

    let (status, headers, _) = send(
        &app,
        Method::GET,
        &upload_url,
        None,
        &[("accept", "text/html")],
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(header_str(&headers, "location").starts_with("/login"));

    let (status, headers, bytes) = send(
        &app,
        Method::GET,
        &upload_url,
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"lab sheet bytes");
    assert!(header_str(&headers, "cache-control").contains("no-store"));

    // Traversal is a miss.
    let (status, _, _) = send(
        &app,
        Method::GET,
        "/static/uploads/..%2F..%2Fserver.css",
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Encoded-dot paths must not escape the guarded uploads route into the
    // public /static mount or the surrounding filesystem.
    for path in [
        format!("/static/%2e/uploads/{upload_name}"),
        format!("/static/%2e%2e/web/static/uploads/{upload_name}"),
        format!("/static/%2e%2euploads/{upload_name}"),
        "/static/uploads/%2e%2e/%2e%2e/server.css".to_string(),
    ] {
        let (status, _, bytes) = send(&app, Method::GET, &path, None, &[]).await;
        assert!(
            status == StatusCode::NOT_FOUND || status == StatusCode::UNAUTHORIZED,
            "{path} -> {status}"
        );
        assert!(!body_text(&bytes).contains("lab sheet bytes"), "{path}");
    }

    let _ = std::fs::remove_file(&upload_path);
}

#[tokio::test]
async fn two_factor_login_requires_totp_step() {
    let state = test_state().await;
    let app = build_app(state.clone());

    let secret = {
        let mut conn = state.db.acquire().await.unwrap();
        let secret = vitals_security::twofa_service::start_enrolment(&mut conn)
            .await
            .unwrap();
        let counter = jiff::Timestamp::now().as_second() / 30;
        let code = vitals_security::twofa_service::code_at(&secret, counter).unwrap();
        assert!(
            vitals_security::twofa_service::confirm_enrolment(&mut conn, &code)
                .await
                .unwrap()
        );
        conn.commit().await.unwrap();
        secret
    };

    let (status, headers, _) = form_post(
        &app,
        "/login",
        &[("username", TEST_USERNAME), ("password", TEST_PASSWORD)],
        &[("accept", "text/html")],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(header_str(&headers, "location"), "/login/2fa?next=%2F");
    let pending_cookie = header_str(&headers, "set-cookie");
    assert!(pending_cookie.starts_with("vitals_2fa="));
    assert!(!pending_cookie.to_ascii_lowercase().contains("expires="));
    let pending_cookie = cookie_pair(pending_cookie);

    // No session yet.
    let (status, _, _) = send(
        &app,
        Method::GET,
        "/api/v1/session",
        None,
        &[(
            "cookie",
            &format!("vitals_2fa={}", pending_cookie.split_once('=').unwrap().1),
        )],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/login/2fa?next=%2F",
        None,
        &[("cookie", pending_cookie.as_str()), ("accept", "text/html")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body_text(&bytes).contains(r#"id="lg-code""#));

    // Wrong code stays on the challenge page with an error.
    let (status, _, bytes) = form_post(
        &app,
        "/login/2fa",
        &[("code", "000000"), ("next", "/")],
        &[("cookie", pending_cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body_text(&bytes).contains("Код не подошёл"),
        "{}",
        body_text(&bytes)
    );

    // Fresh code completes the sign-in and clears the pending cookie.
    let counter = jiff::Timestamp::now().as_second() / 30;
    let code = vitals_security::twofa_service::code_at(&secret, counter).unwrap();
    let (status, headers, _) = form_post(
        &app,
        "/login/2fa",
        &[("code", &code), ("next", "/weight")],
        &[("cookie", pending_cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(header_str(&headers, "location"), "/weight");
    let cookies: Vec<&str> = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    assert!(cookies.iter().any(|c| c.starts_with("vitals_session=")));
    assert!(cookies
        .iter()
        .any(|c| c.starts_with("vitals_2fa=") && c.contains("Max-Age=0")));
}

#[tokio::test]
async fn oauth_discovery_consent_and_pkce_token_exchange() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let cookie = session_cookie(&state);

    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/.well-known/oauth-authorization-server",
        None,
        &[("host", "test")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let meta: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(meta["issuer"], "http://test");
    assert_eq!(
        meta["authorization_endpoint"],
        "http://test/oauth/authorize"
    );
    assert_eq!(meta["token_endpoint"], "http://test/oauth/token");
    assert_eq!(meta["code_challenge_methods_supported"][0], "S256");

    let (_, _, bytes) = send(
        &app,
        Method::GET,
        "/.well-known/oauth-protected-resource",
        None,
        &[("host", "test")],
    )
    .await;
    let meta: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(meta["resource"], "http://test/mcp");
    assert_eq!(meta["bearer_methods_supported"][0], "header");

    // Mixed-case bearer schemes are accepted as in Python's HTTP auth parsing.
    let mcp_token = vitals_security::create_mcp_access_token(
        &state.web_config.session_secret,
        TEST_USERNAME,
        &state.web_config.mcp_client_id,
    )
    .expect("token");
    let (status, _headers, bytes) = send(
        &app,
        Method::POST,
        "/mcp/",
        Some(Body::from(
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2024-11-05", "capabilities": {},
                "clientInfo": {"name": "contract", "version": "0"}
            }})
            .to_string(),
        )),
        &[
            ("host", "test"),
            ("content-type", "application/json"),
            ("accept", "application/json, text/event-stream"),
            ("authorization", &format!("bEaReR {mcp_token}")),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_text(&bytes);
    assert!(
        body.contains("\"protocolVersion\":\"2024-11-05\""),
        "{body}"
    );

    let verifier = "pkce-verifier-for-vitals-test-0123456789abcdef";
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(verifier.as_bytes()));
    let redirect_uri = "https://claude.ai/api/mcp/auth_callback";
    let authorize_path = format!(
        "/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&state=s1&code_challenge={}&code_challenge_method=S256",
        state.web_config.mcp_client_id,
        url::form_urlencoded::byte_serialize(redirect_uri.as_bytes()).collect::<String>(),
        challenge
    );

    // Not signed in: redirect to login carrying the full consent URL.
    let (status, headers, _) = send(
        &app,
        Method::GET,
        &authorize_path,
        None,
        &[("host", "test")],
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    let loc = header_str(&headers, "location");
    assert!(loc.starts_with("/login?next="), "{loc}");
    assert!(loc.contains("%3Fresponse_type%3Dcode"));

    // Bad redirect host is refused on the consent page with HTTP 400.
    let bad = format!(
        "/oauth/authorize?response_type=code&client_id={}&redirect_uri=https%3A%2F%2Fevil.example%2Fcb&state=s&code_challenge={}&code_challenge_method=S256",
        state.web_config.mcp_client_id, challenge
    );
    let (status, _, bytes) = send(
        &app,
        Method::GET,
        &bad,
        None,
        &[("cookie", cookie.as_str()), ("host", "test")],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let html = body_text(&bytes);
    assert!(
        html.contains("redirect_uri") || html.contains("redirect"),
        "{html}"
    );

    // Signed in: consent page renders the approve form.
    let (status, _, bytes) = send(
        &app,
        Method::GET,
        &authorize_path,
        None,
        &[("cookie", cookie.as_str()), ("host", "test")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = body_text(&bytes);
    assert!(html.contains("/oauth/authorize/approve"));
    assert!(html.contains("claude.ai"));
    assert!(!html.contains("read-only"));

    // Approve mints a single-use code and redirects with state.
    let approved = form_post(
        &app,
        "/oauth/authorize/approve",
        &[
            ("client_id", &state.web_config.mcp_client_id),
            ("redirect_uri", redirect_uri),
            ("state", "s1&x=2"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ],
        &[("cookie", cookie.as_str()), ("host", "test")],
    )
    .await;
    assert_eq!(approved.0, StatusCode::FOUND);
    let location = header_str(&approved.1, "location").to_string();
    assert!(location.starts_with(redirect_uri), "{location}");
    let query = location.split_once('?').map(|(_, q)| q).unwrap_or("");
    let params: std::collections::HashMap<String, String> =
        url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
    let code = params.get("code").cloned().expect("code in redirect");
    assert!(code.starts_with("code_"));
    assert_eq!(params.get("state").map(String::as_str), Some("s1&x=2"));

    // Wrong verifier fails and burns the code (single-use GETDEL semantics).
    let (status, _, bytes) = form_post(
        &app,
        "/oauth/token",
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", redirect_uri),
            ("client_id", &state.web_config.mcp_client_id),
            ("client_secret", &state.web_config.mcp_client_secret),
            ("code_verifier", "wrong-verifier"),
        ],
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], "invalid_grant");

    // Second use is rejected.
    let (status, _, bytes) = form_post(
        &app,
        "/oauth/token",
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", redirect_uri),
            ("client_id", &state.web_config.mcp_client_id),
            ("client_secret", &state.web_config.mcp_client_secret),
            ("code_verifier", verifier),
        ],
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], "invalid_grant");

    // Run a clean approval and exchange using Basic auth for client credentials.
    let approved = form_post(
        &app,
        "/oauth/authorize/approve",
        &[
            ("client_id", &state.web_config.mcp_client_id),
            ("redirect_uri", redirect_uri),
            ("state", "s2"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ],
        &[("cookie", cookie.as_str()), ("host", "test")],
    )
    .await;
    assert_eq!(approved.0, StatusCode::FOUND);
    let location = header_str(&approved.1, "location").to_string();
    let code = url::form_urlencoded::parse(
        location
            .split_once('?')
            .map(|(_, q)| q)
            .unwrap_or("")
            .as_bytes(),
    )
    .find(|(k, _)| k == "code")
    .map(|(_, v)| v.into_owned())
    .expect("code");

    let basic = base64::engine::general_purpose::STANDARD.encode(format!(
        "{}:{}",
        state.web_config.mcp_client_id, state.web_config.mcp_client_secret
    ));
    let auth_header = format!("Basic {basic}");
    let req = axum::http::Request::builder()
        .method(Method::POST)
        .uri("/oauth/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("authorization", auth_header)
        .header("host", "test")
        .body(form(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", verifier),
        ]))
        .unwrap();
    let resp = tower::ServiceExt::oneshot(app.clone(), req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let token_body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(token_body["token_type"], "Bearer");
    assert_eq!(token_body["expires_in"], 31536000);
    let access = token_body["access_token"].as_str().expect("access token");

    // The issued token opens /mcp/ but not the REST API.
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#;
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/mcp/",
        Some(Body::from(init)),
        &[
            ("authorization", &format!("Bearer {access}")),
            ("content-type", "application/json"),
            ("accept", "application/json, text/event-stream"),
            ("host", "test"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body_text(&bytes).contains("serverInfo"));

    let (status, _, _) = send(
        &app,
        Method::GET,
        "/api/v1/settings",
        None,
        &[("authorization", &format!("Bearer {access}"))],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A session cookie cannot authenticate /mcp/ as a bearer token.
    let mcp_cookie = session_cookie(&state);
    let session_token = mcp_cookie.trim_start_matches("vitals_session=");
    let (status, headers, _) = send(
        &app,
        Method::POST,
        "/mcp/",
        Some(Body::from(init)),
        &[
            ("authorization", &format!("Bearer {session_token}")),
            ("content-type", "application/json"),
            ("accept", "application/json, text/event-stream"),
            ("host", "test"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(header_str(&headers, "www-authenticate").contains("resource_metadata="));
}

#[tokio::test]
async fn static_agent_token_only_opens_mcp_endpoint() {
    let mut web = test_web_config();
    let agent_token = format!("agent-token-{}", "x".repeat(32));
    web.mcp_agent_token = agent_token.clone();
    let state = test_state_with_web(web).await;
    let app = build_app(state.clone());
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#;

    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/mcp/",
        Some(Body::from(init)),
        &[
            ("authorization", &format!("Bearer {agent_token}")),
            ("content-type", "application/json"),
            ("accept", "application/json, text/event-stream"),
            ("host", "test"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body_text(&bytes).contains("serverInfo"));

    let wrong = format!("{}y", &agent_token[..agent_token.len() - 1]);
    for bearer in ["", "anything", wrong.as_str()] {
        let (status, headers, _) = send(
            &app,
            Method::POST,
            "/mcp/",
            Some(Body::from(init)),
            &[
                ("authorization", &format!("Bearer {bearer}")),
                ("content-type", "application/json"),
                ("accept", "application/json, text/event-stream"),
                ("host", "test"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{bearer}");
        assert!(header_str(&headers, "www-authenticate").contains("resource_metadata="));
    }

    // The static token is scoped to /mcp only.
    let (status, _, _) = send(
        &app,
        Method::GET,
        "/api/v1/settings",
        None,
        &[("authorization", &format!("Bearer {agent_token}"))],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = send(
        &app,
        Method::GET,
        "/today",
        None,
        &[("authorization", &format!("Bearer {agent_token}"))],
    )
    .await;
    assert!(matches!(
        status,
        StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::UNAUTHORIZED
    ));
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/oauth/token",
        Some(Body::from("")),
        &[
            ("authorization", &format!("Bearer {agent_token}")),
            ("content-type", "application/x-www-form-urlencoded"),
        ],
    )
    .await;
    assert!(matches!(
        status,
        StatusCode::BAD_REQUEST
            | StatusCode::UNAUTHORIZED
            | StatusCode::FORBIDDEN
            | StatusCode::UNPROCESSABLE_ENTITY
    ));
    assert!(!body_text(&bytes).contains("access_token"));
}

#[tokio::test]
async fn external_api_requires_configured_token_and_delivers_summary() {
    // Disabled by default -> 503 detail external_api_disabled.
    let state = test_state().await;
    let app = build_app(state.clone());
    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/external/summary",
        None,
        &[("authorization", "Bearer anything")],
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["detail"], "external_api_disabled");

    let mut web = test_web_config();
    web.external_api_token = "external-secret".to_string();
    let state = test_state_with_web(web).await;
    let app = build_app(state.clone());
    let (status, _, _) = send(&app, Method::GET, "/external/summary", None, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/external/summary",
        None,
        &[("authorization", "Bearer external-secret")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    for key in [
        "weight",
        "nutrition_today",
        "recovery",
        "activity_today",
        "latest_workout",
        "skincare_today",
        "environment",
        "activity",
    ] {
        assert!(body.get(key).is_some(), "missing {key}");
    }
    assert!(body["weight"].get("sparkline").is_some());
}

#[tokio::test]
async fn settings_modules_toggle_guards_core_and_unknown_modules() {
    let state = test_state().await;
    let app = build_app(state.clone());

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/modules",
        &serde_json::json!({"module": "weight", "enabled": false}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body.get("detail").is_some() || body.get("error").is_some(),
        "{body}"
    );

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/modules",
        &serde_json::json!({"module": "hevy", "enabled": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["saved"], true);

    // Disabled module API route answers 404 module_disabled.
    let (status, body) = test_support::get_authed(&app, &state, "/api/v1/workouts").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "module_disabled");

    // Re-enabling restores the route.
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/settings/modules",
        &serde_json::json!({"module": "hevy", "enabled": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = test_support::get_authed(&app, &state, "/api/v1/workouts").await;
    assert_eq!(status, StatusCode::OK);
}
