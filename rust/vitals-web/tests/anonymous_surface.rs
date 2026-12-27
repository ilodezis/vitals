//! Anonymous HTTP surface sweep (Rust counterpart of Python's
//! `tests/test_anonymous_surface.py`) + module-gating checks.
//!
//! Every public door is exercised with the exact status/behaviour it is allowed
//! to have without a session: login/passkey/logout, health, OAuth metadata and
//! handshake endpoints, public report tokens, the Telegram webhook, external
//! API, static files/uploads and the MCP redirect/auth challenge. Protected
//! SPA routes, API routes and upload files must reject anonymous callers, and
//! disabling an optional module must gate its API and SPA screen.

use axum::body::Body;
use axum::http::{Method, StatusCode};
use serde_json::Value;
use std::ffi::OsString;
use std::path::Path;
use vitals_web::build_app;
use vitals_web::test_support::{
    post_json_authed, send, session_cookie, test_state, test_state_with_web, test_web_config,
};

fn header_str<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

fn body_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).to_string()
}

async fn form_post(
    app: &axum::Router,
    path: &str,
    parts: &[(&str, &str)],
    extra: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut builder = axum::http::Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("content-type", "application/x-www-form-urlencoded");
    for (k, v) in extra {
        builder = builder.header(*k, *v);
    }
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in parts {
        ser.append_pair(k, v);
    }
    let req = builder.body(Body::from(ser.finish())).expect("request");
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

#[tokio::test]
async fn anonymous_allowlist_surface_has_expected_statuses_and_never_leaks() {
    // /health requires a fresh backup_ok marker; point it at a temp status dir
    // so the liveness assertions below exercise DB/Redis/scheduler only.
    let backup_dir = std::env::temp_dir().join(format!(
        "vitals-anonymous-surface-backup-{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&backup_dir);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    std::fs::write(backup_dir.join("backup_ok"), format!("{now}\n")).expect("backup_ok");
    let _ = std::fs::remove_file(backup_dir.join("backup_failed"));
    vitals_core::runtime_settings::set_env(
        "VITALS_BACKUP_STATUS_DIR",
        &backup_dir.to_string_lossy(),
    );
    let state = test_state().await;
    let app = build_app(state.clone());

    // Root redirect carries nothing and is safe for a stranger.
    let (status, headers, _) = send(&app, Method::GET, "/", None, &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(header_str(&headers, "location"), "/today");

    // Login page + passkey challenge endpoints + logout are anonymous by design.
    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/login",
        None,
        &[("accept", "text/html")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let login_html = body_text(&bytes);
    assert!(login_html.contains("id=\"lg-username\""), "{login_html}");
    assert!(!login_html.contains("id=\"root\""));

    let (status, _, bytes) = form_post(
        &app,
        "/login",
        &[("username", "wrong-user"), ("password", "wrong-password")],
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body_text(&bytes).contains("vitals_session="));

    let (status, headers, _) = send(&app, Method::GET, "/login/2fa", None, &[]).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(header_str(&headers, "location"), "/login");

    let (status, _, bytes) = send(&app, Method::POST, "/login/passkey/options", None, &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(body["error"], "unavailable");

    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/login/passkey/verify",
        Some(Body::from(r#"{"credential":{}}"#)),
        &[("content-type", "application/json")],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(body["error"], "unavailable");

    let (status, headers, _) = send(&app, Method::POST, "/logout", None, &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(header_str(&headers, "location"), "/login");

    // Liveness: anonymous, no session-only diagnostic fields.
    let (status, _, bytes) = send(&app, Method::GET, "/health", None, &[]).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["status"], "error");
    assert_eq!(body["database"], "ok");
    assert_eq!(body["redis"], "ok");
    assert_eq!(body["scheduler"], "stale");
    assert!(body.get("stale_jobs").is_none());
    assert!(body.get("scheduler_heartbeat_age_seconds").is_none());
    vitals_scheduler::seed_heartbeats(&state.redis).await;
    let (status, _, bytes) = send(&app, Method::GET, "/health", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["status"], "ok");

    // OAuth discovery + handshake are anonymous, but approve/token fail closed.
    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/.well-known/oauth-authorization-server",
        None,
        &[("host", "test")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let meta: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(meta["issuer"], "http://test");
    assert_eq!(
        meta["authorization_endpoint"],
        "http://test/oauth/authorize"
    );
    assert_eq!(meta["token_endpoint"], "http://test/oauth/token");
    assert_eq!(meta["code_challenge_methods_supported"][0], "S256");

    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/.well-known/oauth-protected-resource",
        None,
        &[("host", "test")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let meta: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(meta["resource"], "http://test/mcp");
    assert_eq!(meta["bearer_methods_supported"][0], "header");

    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/oauth/authorize",
        None,
        &[("host", "test")],
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(body["detail"][0]["type"], "missing");

    let redirect_uri = "https://claude.ai/api/mcp/auth_callback";
    let authorize_path = format!(
        "/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&state=s1&code_challenge=challenge&code_challenge_method=S256",
        state.web_config.mcp_client_id,
        url::form_urlencoded::byte_serialize(redirect_uri.as_bytes()).collect::<String>()
    );
    let (status, headers, bytes) = send(
        &app,
        Method::GET,
        &authorize_path,
        None,
        &[("host", "test")],
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    let location = header_str(&headers, "location");
    assert!(location.starts_with("/login?next="), "{location}");
    assert!(location.contains("response_type%3Dcode"), "{location}");
    assert!(!body_text(&bytes).contains("id=\"root\""));

    let (status, headers, _) = form_post(
        &app,
        "/oauth/authorize/approve",
        &[("client_id", &state.web_config.mcp_client_id)],
        &[("host", "test")],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(header_str(&headers, "set-cookie").is_empty());

    let (status, _, bytes) = form_post(
        &app,
        "/oauth/token",
        &[
            ("grant_type", "authorization_code"),
            ("code", "code_bogus"),
            ("redirect_uri", redirect_uri),
            ("client_id", &state.web_config.mcp_client_id),
            ("client_secret", &state.web_config.mcp_client_secret),
            ("code_verifier", "verifier"),
        ],
        &[("host", "test")],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], "invalid_grant");
    assert!(body.get("access_token").is_none());

    // Public doctor report token: unknown token is a hardened 404/410 page.
    let (status, headers, bytes) = send(&app, Method::GET, "/r/dead-token", None, &[]).await;
    assert!(
        status == StatusCode::NOT_FOUND || status == StatusCode::GONE,
        "dead report token -> {status}"
    );
    assert!(header_str(&headers, "cache-control").contains("no-store"));
    assert!(header_str(&headers, "x-robots-tag").contains("noindex"));
    assert!(!body_text(&bytes).to_lowercase().contains("vitals_session"));
    let (status, _, _) = form_post(
        &app,
        "/r/dead-token",
        &[("password", "nope")],
        &[("host", "test")],
    )
    .await;
    assert!(status == StatusCode::NOT_FOUND || status == StatusCode::GONE);

    // Telegram webhook unconfigured -> fail closed before body parsing.
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        "/tg/anything",
        Some(Body::from("{}")),
        &[("content-type", "application/json")],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(body["detail"], "unauthorized");

    // MCP: bare /mcp redirects; /mcp/ requires a Bearer token and advertises
    // RFC 9728 discovery; CORS preflight is unauthenticated by design.
    let (status, headers, _) = send(&app, Method::GET, "/mcp", None, &[]).await;
    assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(header_str(&headers, "location"), "/mcp/");
    let (status, headers, _) = send(&app, Method::POST, "/mcp", None, &[]).await;
    assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(header_str(&headers, "location"), "/mcp/");

    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"anonymous-sweep","version":"0"}}}"#;
    for headers in [
        vec![("host", "test"), ("content-type", "application/json")],
        vec![
            ("host", "test"),
            ("content-type", "application/json"),
            ("authorization", "Bearer definitely-not-a-token"),
        ],
    ] {
        let (status, headers, bytes) = send(
            &app,
            Method::POST,
            "/mcp/",
            Some(Body::from(init)),
            &headers,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let www = header_str(&headers, "www-authenticate");
        assert!(
            www.contains("resource_metadata=\"http://test/.well-known/oauth-protected-resource\""),
            "{www}"
        );
        let body = body_text(&bytes);
        assert!(!body.contains("serverInfo"), "{body}");
    }
    let (status, _, _) = send(&app, Method::GET, "/mcp/", None, &[("host", "test")]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = send(&app, Method::OPTIONS, "/mcp/", None, &[]).await;
    assert_eq!(status, StatusCode::OK);

    // Schema endpoints are gone, not merely hidden.
    for path in ["/openapi.json", "/docs", "/redoc"] {
        let (status, _, bytes) = send(&app, Method::GET, path, None, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert!(!body_text(&bytes).contains("/api/v1/"), "{path}");
    }

    // Protected SPA doors reject anonymous callers both for fetch and browser.
    for path in [
        "/today",
        "/weight",
        "/weight/measures",
        "/recovery",
        "/recovery/sleep/2026-09-28",
        "/workouts",
        "/nutrition",
        "/glp1",
        "/hrt",
        "/labs",
        "/medical",
        "/genetics",
        "/supplements",
        "/skincare",
        "/interactions",
        "/signals",
        "/environment",
        "/timeline",
        "/reports",
        "/charts",
        "/share",
        "/more",
        "/settings",
        "/share/1/download",
        "/app",
        "/app/weight",
        "/garmin",
        "/garmin/sleep/2026-09-28",
        "/hevy",
    ] {
        let (status, _, bytes) = send(&app, Method::GET, path, None, &[]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(body["detail"], "Not authenticated", "{path}");
        assert!(!body_text(&bytes).contains("id=\"root\""), "{path}");

        let (status, headers, bytes) =
            send(&app, Method::GET, path, None, &[("accept", "text/html")]).await;
        assert_eq!(status, StatusCode::FOUND, "{path}");
        let loc = header_str(&headers, "location");
        assert!(loc.starts_with("/login?next="), "{path}: {loc}");
        assert!(!body_text(&bytes).contains("id=\"root\""), "{path}");
    }

    // Unknown page / API paths do not leak the SPA shell or the schema.
    let (status, _, bytes) = send(&app, Method::GET, "/no-such-door", None, &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(body["detail"], "Not Found");
    let (status, headers, bytes) = send(
        &app,
        Method::GET,
        "/no-such-door",
        None,
        &[("accept", "text/html")],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(header_str(&headers, "content-type").starts_with("text/html"));
    assert!(!body_text(&bytes).contains("id=\"root\""));

    // API perimeter: protected routes reject anonymous callers, unknown API
    // routes stay JSON 404 (route coverage test sweeps all 144 operations).
    let (status, _, bytes) = send(&app, Method::GET, "/api/v1/session", None, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], "unauthenticated");
    let (status, _, bytes) = send(&app, Method::POST, "/api/v1/settings/modules", None, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], "unauthenticated");
    let (status, _, bytes) = send(&app, Method::GET, "/api/v1/does-not-exist", None, &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], "not_found");

    // Static site furniture is public; uploaded medical files are guarded.
    let (status, headers, _) = send(&app, Method::GET, "/static/server.css", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(header_str(&headers, "content-type").contains("text/css"));

    let uploads_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/static/uploads");
    std::fs::create_dir_all(&uploads_dir).unwrap();
    let upload_name = format!("rust-anon-probe-{}.txt", uuid::Uuid::new_v4().simple());
    let upload_path = uploads_dir.join(&upload_name);
    std::fs::write(&upload_path, b"private lab sheet").unwrap();
    let upload_url = format!("/static/uploads/{upload_name}");
    let (status, _, bytes) = send(&app, Method::GET, &upload_url, None, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!body_text(&bytes).contains("private lab sheet"));
    let (status, headers, bytes) = send(
        &app,
        Method::GET,
        &upload_url,
        None,
        &[("accept", "text/html")],
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(header_str(&headers, "location").starts_with("/login"));
    assert!(!body_text(&bytes).contains("private lab sheet"));
    let _ = std::fs::remove_file(&upload_path);
    for path in [
        "/static/uploads/..%2F..%2Fserver.css",
        "/static/uploads/%2e%2e/%2e%2e/server.css",
    ] {
        let (status, _, bytes) = send(&app, Method::GET, path, None, &[]).await;
        assert!(
            status == StatusCode::UNAUTHORIZED || status == StatusCode::NOT_FOUND,
            "{path} -> {status}"
        );
        assert!(!body_text(&bytes).contains("color:"), "{path}");
    }
}

#[tokio::test]
async fn external_api_is_bearer_only_and_fails_closed_when_disabled() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let (status, _, bytes) = send(&app, Method::GET, "/external/summary", None, &[]).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["detail"], "external_api_disabled");

    let mut web = test_web_config();
    web.external_api_token = "external-secret".to_string();
    let state = test_state_with_web(web).await;
    let app = build_app(state.clone());
    for headers in [
        vec![],
        vec![("authorization", "Bearer wrong-secret")],
        vec![("cookie", "vitals_session=whatever")],
    ] {
        let owned: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, *v)).collect();
        let (status, _, _) = send(&app, Method::GET, "/external/summary", None, &owned).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{headers:?}");
    }
    let (status, _, _) = send(
        &app,
        Method::GET,
        "/external/summary",
        None,
        &[("authorization", "Bearer external-secret")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

struct EnvRestore {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvRestore {
    fn set(pairs: &[(&'static str, &str)]) -> Self {
        let saved = pairs
            .iter()
            .map(|(k, v)| {
                let old = std::env::var_os(k);
                std::env::set_var(k, v);
                (*k, old)
            })
            .collect();
        Self { saved }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (k, old) in self.saved.drain(..) {
            match old {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

#[tokio::test]
async fn telegram_webhook_rejects_wrong_path_or_secret_when_configured() {
    // CoreConfig::load() requires VITALS_DATABASE_URL; set it so state.config()
    // reads the telegram env values instead of falling back to test defaults.
    let _env = EnvRestore::set(&[
        ("VITALS_DATABASE_URL", "sqlite::memory:"),
        ("VITALS_TELEGRAM_WEBHOOK_PATH", "secret-path-xyz"),
        ("VITALS_TELEGRAM_WEBHOOK_SECRET", "secret-token-xyz"),
        ("VITALS_TELEGRAM_CHAT_ID", "12345"),
    ]);
    let mut state = test_state().await;
    let core = vitals_core::config::CoreConfig::load().expect("core config");
    let web = state.web_config.clone();
    state = vitals_runtime::AppState::new(state.db.clone(), state.redis.clone(), core, web);
    let app = build_app(state.clone());
    let update = r#"{"update_id":1,"message":{"chat":{"id":999},"text":"hello"}}"#;

    let cases: [(&str, Option<&str>); 4] = [
        ("/tg/secret-path-xyz", None),
        ("/tg/secret-path-xyz", Some("wrong-token")),
        ("/tg/wrong-path", Some("secret-token-xyz")),
        ("/tg/secret-path-xyz", Some("secret-token-xyz")),
    ];
    for (idx, (path, secret)) in cases.into_iter().enumerate() {
        let mut builder = axum::http::Request::builder()
            .method(Method::POST)
            .uri(path)
            .header("content-type", "application/json");
        if let Some(secret) = secret {
            builder = builder.header("x-telegram-bot-api-secret-token", secret);
        }
        let req = builder.body(Body::from(update)).expect("request");
        let resp = tower::ServiceExt::oneshot(app.clone(), req)
            .await
            .expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        if idx < 3 {
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} secret={secret:?}");
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            assert_eq!(body["detail"], "unauthorized");
        } else {
            // Valid secret path + header reaches the handler; the unknown chat
            // is acknowledged and discarded rather than leaking an error.
            assert_eq!(status, StatusCode::OK, "{path}");
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["ok"], true);
        }
    }
}

#[tokio::test]
async fn optional_module_gating_blocks_api_and_spa_but_not_anonymous_guard() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let cookie = session_cookie(&state);

    let cases: [(&str, &str, &str); 11] = [
        ("hevy", "/api/v1/workouts", "/workouts"),
        ("nutrition", "/api/v1/nutrition", "/nutrition"),
        ("glp1", "/api/v1/glp1", "/glp1"),
        ("hrt", "/api/v1/hrt", "/hrt"),
        ("genetics", "/api/v1/genetics", "/genetics"),
        ("supplements", "/api/v1/supplements", "/supplements"),
        ("skincare", "/api/v1/skincare", "/skincare"),
        ("interactions", "/api/v1/interactions", "/interactions"),
        ("signals", "/api/v1/signals", "/signals"),
        ("environment", "/api/v1/environment/live", "/environment"),
        ("timeline", "/api/v1/timeline", "/timeline"),
    ];

    for (module, api_path, spa_path) in cases {
        let (status, _, bytes) = send(
            &app,
            Method::GET,
            api_path,
            None,
            &[("cookie", cookie.as_str())],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "baseline {module} {api_path}: {}",
            body_text(&bytes)
        );

        {
            let mut conn = state.db.acquire().await.unwrap();
            vitals_settings::modules_service::set_module_enabled(
                &mut conn,
                Some(&state.redis),
                module,
                false,
            )
            .await
            .unwrap();
            conn.commit().await.unwrap();
        }

        // Auth extractor still comes first for anonymous callers.
        let (status, _, bytes) = send(&app, Method::GET, api_path, None, &[]).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{module} anonymous {api_path}"
        );
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(body["error"], "unauthenticated", "{module}");

        // Authenticated API -> 404 module_disabled.
        let (status, body) = vitals_web::test_support::get_authed(&app, &state, api_path).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{module} disabled {api_path}"
        );
        assert_eq!(
            body["error"], "module_disabled",
            "{module} disabled {api_path}"
        );

        // SPA screen with Accept: text/html redirects to /today.
        let (status, headers, _) = send(
            &app,
            Method::GET,
            spa_path,
            None,
            &[("cookie", cookie.as_str()), ("accept", "text/html")],
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{module} SPA {spa_path}");
        assert_eq!(header_str(&headers, "location"), "/today", "{module}");

        // Non-HTML SPA request gets 404 with the disabled-module detail.
        let (status, _, bytes) = send(
            &app,
            Method::GET,
            spa_path,
            None,
            &[("cookie", cookie.as_str())],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{module} SPA fetch {spa_path}"
        );
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(
            body["detail"],
            format!("Module '{module}' is disabled"),
            "{module} SPA fetch"
        );

        // Core session view reflects the switch.
        let (status, body) =
            vitals_web::test_support::get_authed(&app, &state, "/api/v1/session").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["enabled_modules"][module], false,
            "{module} session view"
        );

        {
            let mut conn = state.db.acquire().await.unwrap();
            vitals_settings::modules_service::set_module_enabled(
                &mut conn,
                Some(&state.redis),
                module,
                true,
            )
            .await
            .unwrap();
            conn.commit().await.unwrap();
        }
        let (status, _, _) = send(
            &app,
            Method::GET,
            api_path,
            None,
            &[("cookie", cookie.as_str())],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{module} re-enabled {api_path}");
    }

    // Core modules are locked: the settings endpoint refuses to disable them.
    for key in vitals_settings::modules_service::CORE_KEYS {
        let (status, body) = post_json_authed(
            &app,
            &state,
            Method::POST,
            "/api/v1/settings/modules",
            &serde_json::json!({"module": key, "enabled": false}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "core module {key}");
        let detail = body["detail"].to_string();
        assert!(detail.contains("core"), "core module {key}: {body}");
    }
}
