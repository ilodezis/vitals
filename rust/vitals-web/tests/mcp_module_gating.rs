//! Disabled modules stay unavailable even to clients with a cached tool list.

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use vitals_core::db::SqlVal;
use vitals_mcp::spec;
use vitals_runtime::AppState;
use vitals_settings::modules_service::{self, MODULE_REGISTRY, REDIS_KEY};
use vitals_web::build_app;
use vitals_web::test_support::{send, test_state, TEST_USERNAME};

const ACCEPT_BOTH: &str = "application/json, text/event-stream";

fn access_token(state: &AppState) -> String {
    vitals_security::create_mcp_access_token(
        &state.web_config.session_secret,
        TEST_USERNAME,
        &state.web_config.mcp_client_id,
    )
    .expect("token")
}

fn parse_sse(bytes: &[u8]) -> Value {
    let raw = String::from_utf8_lossy(bytes);
    for line in raw.lines() {
        if let Some(data) = line.trim_end_matches('\r').strip_prefix("data: ") {
            return serde_json::from_str(data).unwrap_or_else(|e| panic!("bad SSE {data:?}: {e}"));
        }
    }
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("bad body {raw:?}: {e}"))
}

async fn post_rpc(
    app: &Router,
    token: &str,
    session: Option<&str>,
    body: Value,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let auth = format!("Bearer {token}");
    let mut headers: Vec<(&str, &str)> = vec![
        ("host", "test"),
        ("content-type", "application/json"),
        ("accept", ACCEPT_BOTH),
        ("authorization", auth.as_str()),
    ];
    if let Some(sid) = session {
        headers.push(("mcp-session-id", sid));
    }
    send(
        app,
        Method::POST,
        "/mcp/",
        Some(Body::from(body.to_string())),
        &headers,
    )
    .await
}

async fn initialize(app: &Router, token: &str) -> String {
    let (status, headers, bytes) = post_rpc(
        app,
        token,
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "rust-test", "version": "0"}
            }
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .expect("session id")
        .to_string()
}

async fn list_tool_names(app: &Router, token: &str, session: &str) -> Vec<String> {
    let (status, _, bytes) = post_rpc(
        app,
        token,
        Some(session),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    parse_sse(&bytes)["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect()
}

async fn call_tool(app: &Router, token: &str, session: &str, name: &str, args: Value) -> Value {
    let (status, _, bytes) = post_rpc(
        app,
        token,
        Some(session),
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {"name": name, "arguments": args}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let resp = parse_sse(&bytes);
    assert_eq!(resp["result"]["isError"], false, "{resp}");
    if let Some(text) = resp["result"]["content"][0]["text"].as_str() {
        serde_json::from_str(text).expect("tool JSON")
    } else {
        assert_eq!(resp["result"]["content"], json!([]));
        json!([])
    }
}

async fn set_module(state: &AppState, key: &str, enabled: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    modules_service::set_module_enabled(&mut conn, Some(&state.redis), key, enabled)
        .await
        .expect("toggle");
    conn.commit().await.expect("commit");
}

#[tokio::test]
async fn disabled_module_hides_and_blocks_every_mapped_tool_read_and_write() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let token = access_token(&state);
    let session = initialize(&app, &token).await;

    // Every tool module must be a registered optional module (no side list).
    let mapped_modules: std::collections::BTreeSet<String> = spec::manifest()
        .tools
        .iter()
        .filter_map(|t| spec::tool_module(&t.name))
        .filter(|m| !m.is_empty())
        .collect();
    assert!(!mapped_modules.is_empty());
    for key in &mapped_modules {
        let entry = MODULE_REGISTRY
            .iter()
            .find(|s| s.key == key)
            .unwrap_or_else(|| panic!("tool module '{key}' is not in MODULE_REGISTRY"));
        assert_eq!(entry.category, "optional", "{key} must be optional");
    }

    let optional_keys: Vec<&str> = MODULE_REGISTRY
        .iter()
        .filter(|s| s.category == "optional")
        .map(|s| s.key)
        .collect();
    for key in optional_keys {
        let tools: Vec<(&str, bool)> = spec::manifest()
            .tools
            .iter()
            .filter(|t| spec::tool_module(&t.name).as_deref() == Some(key))
            .map(|t| (t.name.as_str(), spec::is_read_only(&t.name)))
            .collect();
        if tools.is_empty() {
            continue;
        }
        set_module(&state, key, false).await;
        let listed = list_tool_names(&app, &token, &session).await;
        assert!(
            listed.iter().any(|n| n == "get_weight_logs"),
            "core tool must stay listed with {key} disabled"
        );
        for (tool, _) in &tools {
            assert!(
                !listed.iter().any(|n| n == tool),
                "tool {tool} should be hidden while module {key} is disabled"
            );
            let raw = call_tool(&app, &token, &session, tool, json!({})).await;
            assert_eq!(
                raw["error"],
                json!(format!("module '{key}' is disabled")),
                "{tool}"
            );
        }
        assert!(
            tools.iter().any(|(_, read)| *read),
            "expected a read tool for module {key}"
        );
        set_module(&state, key, true).await;
        let listed = list_tool_names(&app, &token, &session).await;
        for (tool, _) in &tools {
            assert!(
                listed.iter().any(|n| n == tool),
                "tool {tool} should reappear when module {key} is enabled"
            );
        }
    }
}

#[tokio::test]
async fn database_unavailable_does_not_expose_optional_tools() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let token = access_token(&state);
    let session = initialize(&app, &token).await;
    state.db.close().await;
    let listed = list_tool_names(&app, &token, &session).await;
    assert!(listed.iter().any(|n| n == "get_weight_logs"));
    assert!(!listed.iter().any(|n| n == "get_nutrition"));
    let raw = call_tool(&app, &token, &session, "get_nutrition", json!({})).await;
    assert_eq!(raw, json!({"error": "module 'nutrition' is disabled"}));
}

#[tokio::test]
async fn corrupt_module_config_uses_safe_defaults_from_service() {
    let state = test_state().await;
    {
        let mut conn = state.db.acquire().await.expect("conn");
        conn.execute(
            "UPDATE app_settings SET value = ? WHERE key = ?",
            vec![
                SqlVal::Json(json!("not-an-object")),
                "enabled_modules".into(),
            ],
        )
        .await
        .expect("corrupt setting");
        conn.commit().await.expect("commit");
    }
    // Drop any cached copy so the service reads the DB fallback.
    state.redis.del(REDIS_KEY).await;

    let app = build_app(state.clone());
    let token = access_token(&state);
    let session = initialize(&app, &token).await;
    let listed = list_tool_names(&app, &token, &session).await;
    assert!(!listed.iter().any(|n| n == "get_nutrition"));
    assert!(!listed.iter().any(|n| n == "save_meal"));
    assert!(listed.iter().any(|n| n == "get_weight_logs"));

    // Old hardcoded parser failed open on an unreadable value; the shared
    // service projects to safe defaults (core on, optional off).
    let raw = call_tool(&app, &token, &session, "save_meal", json!({"name": "Eggs"})).await;
    assert_eq!(raw, json!({"error": "module 'nutrition' is disabled"}));
}

#[tokio::test]
async fn stored_truthy_values_follow_service_semantics() {
    let state = test_state().await;
    {
        let mut conn = state.db.acquire().await.expect("conn");
        conn.execute(
            "UPDATE app_settings SET value = ? WHERE key = ?",
            vec![
                SqlVal::Json(json!({"hevy": "yes", "nutrition": 1})),
                "enabled_modules".into(),
            ],
        )
        .await
        .expect("setting");
        conn.commit().await.expect("commit");
    }
    state.redis.del(REDIS_KEY).await;

    let app = build_app(state.clone());
    let token = access_token(&state);
    let session = initialize(&app, &token).await;
    let listed = list_tool_names(&app, &token, &session).await;
    assert!(listed.iter().any(|n| n == "get_hevy_workouts"));
    assert!(listed.iter().any(|n| n == "get_nutrition"));
    let raw = call_tool(&app, &token, &session, "get_hevy_workouts", json!({})).await;
    assert!(raw.get("error").is_none() || raw["error"] != json!("module 'hevy' is disabled"));
}
