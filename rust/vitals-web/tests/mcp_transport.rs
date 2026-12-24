//! Wire-level MCP tests: streamable HTTP at `/mcp/`, bearer auth, stateful
//! sessions, SSE framing, JSON-RPC methods, resources, prompt, module
//! visibility and validation errors. Ported from `tests/test_mcp_transport.py`,
//! `test_mcp_access.py`, `test_mcp_oauth.py` and `rust/research/mcp.md`.

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use vitals_runtime::AppState;
use vitals_web::build_app;
use vitals_web::test_support::{send, test_state, TEST_USERNAME};

fn header_str<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).to_string()
}

fn parse_sse(bytes: &[u8]) -> Value {
    let raw = text(bytes);
    for line in raw.lines() {
        if let Some(data) = line.trim_end_matches('\r').strip_prefix("data: ") {
            return serde_json::from_str(data)
                .unwrap_or_else(|e| panic!("bad SSE data JSON {data:?}: {e}"));
        }
    }
    // Error responses before the SSE layer are plain JSON bodies.
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("neither SSE nor JSON body {raw:?}: {e}"))
}

fn access_token(state: &AppState) -> String {
    vitals_security::create_mcp_access_token(
        &state.web_config.session_secret,
        TEST_USERNAME,
        &state.web_config.mcp_client_id,
    )
    .expect("token")
}

const ACCEPT_BOTH: &str = "application/json, text/event-stream";

async fn post_raw(
    app: &Router,
    bearer: Option<&str>,
    session: Option<&str>,
    body: &str,
    content_type: &str,
    accept: &str,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let auth = bearer.map(|t| format!("Bearer {t}")).unwrap_or_default();
    let mut headers: Vec<(&str, &str)> = vec![
        ("host", "test"),
        ("content-type", content_type),
        ("accept", accept),
    ];
    if !auth.is_empty() {
        headers.push(("authorization", auth.as_str()));
    }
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

async fn post_rpc(
    app: &Router,
    bearer: &str,
    session: Option<&str>,
    body: Value,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    post_raw(
        app,
        Some(bearer),
        session,
        &body.to_string(),
        "application/json",
        ACCEPT_BOTH,
    )
    .await
}

async fn initialize(app: &Router, bearer: &str) -> (String, Value) {
    let (status, headers, bytes) = post_rpc(
        app,
        bearer,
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
    assert_eq!(status, StatusCode::OK, "{}", text(&bytes));
    assert_eq!(
        header_str(&headers, "content-type"),
        "text/event-stream; charset=utf-8"
    );
    let session = header_str(&headers, "mcp-session-id").to_string();
    assert_eq!(session.len(), 32, "{session}");
    (session, parse_sse(&bytes))
}

#[tokio::test]
async fn unauthenticated_requests_are_rejected_with_resource_metadata_challenge() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}});
    for bearer in [None, Some(""), Some("anything"), Some("token from query")] {
        let (status, headers, bytes) =
            post_rpc(&app, bearer.unwrap_or(""), None, body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(header_str(&headers, "content-type"), "application/json");
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            parsed["detail"],
            "Unauthorized. Invalid or missing MCP access token."
        );
        assert_eq!(
            header_str(&headers, "www-authenticate"),
            "Bearer resource_metadata=\"http://test/.well-known/oauth-protected-resource\""
        );
    }

    // Query-string tokens are ignored even when valid.
    let token = access_token(&state);
    let (status, _, _) = send(
        &app,
        Method::POST,
        &format!("/mcp/?token={token}&access_token={token}"),
        Some(Body::from(body.to_string())),
        &[
            ("host", "test"),
            ("content-type", "application/json"),
            ("accept", ACCEPT_BOTH),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // OPTIONS is anonymous and carries the CORS allow lists (no wildcard origin).
    let (status, headers, bytes) = send(&app, Method::OPTIONS, "/mcp/", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header_str(&headers, "access-control-allow-methods"),
        "POST, DELETE, OPTIONS"
    );
    assert_eq!(
        header_str(&headers, "access-control-allow-headers"),
        "Authorization, Content-Type, Mcp-Session-Id, MCP-Protocol-Version"
    );
    assert_eq!(
        header_str(&headers, "access-control-expose-headers"),
        "Mcp-Session-Id"
    );
    assert!(headers.get("access-control-allow-origin").is_none());
    assert!(bytes.is_empty());

    // /mcp without slash permanently redirects to /mcp/.
    let (status, headers, _) = send(&app, Method::POST, "/mcp", None, &[]).await;
    assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(header_str(&headers, "location"), "/mcp/");

    // Webhook endpoint is not on this path.
    let (status, _, _) = send(&app, Method::POST, "/mcp/other", None, &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn initialize_negotiates_session_and_lists_the_45_tools() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let token = access_token(&state);

    let (session, init) = initialize(&app, &token).await;
    assert_eq!(init["id"], 1);
    assert_eq!(init["jsonrpc"], "2.0");
    let result = &init["result"];
    assert_eq!(result["protocolVersion"], "2025-03-26");
    assert_eq!(result["serverInfo"]["name"], "Vitals");
    assert_eq!(result["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(result["capabilities"]["tools"].is_object());
    assert!(result["capabilities"]["resources"].is_object());
    assert!(result["capabilities"]["prompts"].is_object());
    assert!(result["capabilities"]["logging"].is_object());
    let instructions = result["instructions"].as_str().expect("instructions");
    assert!(instructions.contains("get_today"));
    assert!(instructions.contains("override=true"));
    assert!(instructions.contains("confirm=true"));

    // Notification gets 202 with empty body.
    let (status, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(bytes.is_empty());

    // tools/list carries all 45 consolidated tools with complete annotations.
    let (status, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let resp = parse_sse(&bytes);
    let tools = resp["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 45);
    let by_name: std::collections::HashMap<&str, &Value> = tools
        .iter()
        .map(|t| (t["name"].as_str().unwrap(), t))
        .collect();
    assert_eq!(
        by_name["get_weight_logs"]["annotations"]["readOnlyHint"],
        true
    );
    assert_eq!(
        by_name["delete_record"]["annotations"]["destructiveHint"],
        true
    );
    assert_eq!(
        by_name["delete_record"]["annotations"]["readOnlyHint"],
        false
    );
    assert_eq!(by_name["sync_data"]["annotations"]["openWorldHint"], true);
    assert!(by_name["get_weight_logs"]["inputSchema"].is_object());
    assert_eq!(by_name["get_weight_logs"]["title"], "Get Weight Logs");
    assert!(by_name["get_weight_logs"].get("_meta").is_none());
    // List-returning tools advertise the wrapped output schema.
    assert!(by_name["get_alerts"]["outputSchema"]["properties"]["result"].is_object());

    // The same session continues across requests.
    let (status, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({"jsonrpc": "2.0", "id": 3, "method": "ping", "params": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_sse(&bytes)["result"], json!({}));

    // DELETE terminates the session; subsequent requests get 404.
    let (status, _, bytes) = send(
        &app,
        Method::DELETE,
        "/mcp/",
        None,
        &[
            ("host", "test"),
            ("authorization", &format!("Bearer {token}")),
            ("mcp-session-id", session.as_str()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(bytes.is_empty());
    let (status, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list", "params": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let err = parse_sse(&bytes)["error"].clone();
    assert_eq!(err["code"], -32600);
    assert_eq!(err["message"], "Session not found");
}

#[tokio::test]
async fn standalone_tool_call_checks_bearer_and_rejects_stale_session_ids() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let token = access_token(&state);
    let call = json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"get_weight_logs","arguments":{"limit":1}}});
    for bearer in ["", "invalid"] {
        let (status, _, _) = post_rpc(&app, bearer, None, call.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let (status, headers, bytes) = post_rpc(&app, &token, None, call.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!headers.contains_key("mcp-session-id"));
    let body = parse_sse(&bytes);
    assert!(body["result"]["content"].is_array());
    assert_ne!(body["result"]["isError"], true);
    for id in ["", "stale"] {
        let (status, _, _) = post_rpc(&app, &token, Some(id), call.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn transport_validation_and_session_errors() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let token = access_token(&state);
    // Unsupported requested protocol versions negotiate down to a supported one.
    let (status, _, bytes) = post_rpc(
        &app,
        &token,
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "1999-01-01",
                "capabilities": {},
                "clientInfo": {"name": "rust-test", "version": "0"}
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_sse(&bytes)["result"]["protocolVersion"], "2026-07-28");

    let (session, _) = initialize(&app, &token).await;
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}});

    // Stateless clients reuse the bearer token without storing the transport ID.
    let (status, _, bytes) = post_rpc(
        &app,
        &token,
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_sse(&bytes)["result"], json!({}));

    let (status, _, bytes) = post_rpc(&app, &token, None, list.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(parse_sse(&bytes)["result"]["tools"].is_array());

    // Unknown session id.
    let (status, _, bytes) = post_rpc(&app, &token, Some("deadbeef"), list.clone()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let err = parse_sse(&bytes)["error"].clone();
    assert_eq!(err["code"], -32600);
    assert_eq!(err["message"], "Session not found");

    // Wrong content type -> 400 like FastMCP.
    let (status, _, bytes) = post_raw(
        &app,
        Some(&token),
        Some(&session),
        &list.to_string(),
        "text/plain",
        ACCEPT_BOTH,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        String::from_utf8_lossy(&bytes),
        "Invalid Content-Type header"
    );

    // Accept without both media types -> 406 JSON-RPC error.
    let (status, _, bytes) = post_raw(
        &app,
        Some(&token),
        Some(&session),
        &list.to_string(),
        "application/json",
        "application/json",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_ACCEPTABLE);
    let parsed: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(parsed["error"]["code"], -32600);
    assert!(parsed["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Not Acceptable"));

    // Wildcard accept works.
    let (status, _, _) = post_raw(
        &app,
        Some(&token),
        Some(&session),
        &list.to_string(),
        "application/json; charset=utf-8",
        "*/*",
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Malformed JSON -> 400 parse error.
    let (status, _, bytes) = post_raw(
        &app,
        Some(&token),
        Some(&session),
        "{not-json",
        "application/json",
        ACCEPT_BOTH,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let parsed: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(parsed["error"]["code"], -32700);

    // Standalone GET SSE stream is not offered: unauthenticated GET still
    // challenges with 401, while authenticated GET returns 405 Method Not
    // Allowed with Allow header per the MCP Streamable HTTP spec, leaving the
    // session active for subsequent POST calls.
    let (status, headers, _) = send(
        &app,
        Method::GET,
        "/mcp/",
        None,
        &[
            ("host", "test"),
            ("accept", "text/event-stream"),
            ("mcp-session-id", session.as_str()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(header_str(&headers, "www-authenticate").contains("resource_metadata="));

    for session_hdr in [Some(session.as_str()), None, Some("unknown")] {
        let auth = format!("Bearer {token}");
        let mut req_headers = vec![
            ("host", "test"),
            ("authorization", auth.as_str()),
            ("accept", "text/event-stream"),
        ];
        if let Some(sid) = session_hdr {
            req_headers.push(("mcp-session-id", sid));
        }
        let (status, headers, bytes) = send(&app, Method::GET, "/mcp/", None, &req_headers).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(header_str(&headers, "allow"), "POST, DELETE, OPTIONS");
        assert!(
            !header_str(&headers, "content-type").contains("text/event-stream"),
            "405 must not open an SSE stream"
        );
        assert!(bytes.is_empty());
    }

    // Session stays valid after GET 405.
    let (status, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({"jsonrpc": "2.0", "id": 4, "method": "ping", "params": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_sse(&bytes)["result"], json!({}));

    // Unknown RPC method -> -32601 with data.
    let (status, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({"jsonrpc": "2.0", "id": 5, "method": "no/such", "params": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let err = parse_sse(&bytes)["error"].clone();
    assert_eq!(err["code"], -32601);
    assert_eq!(err["message"], "Method not found");
    assert_eq!(err["data"], "no/such");
}

#[tokio::test]
async fn mcp_photo_payloads_reach_validation_above_the_default_body_limit() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let token = access_token(&state);
    let (session, _) = initialize(&app, &token).await;
    let body = json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "add_photo", "arguments": {
            "kind": "progress", "image_base64": "!".repeat(2 * 1024 * 1024)
        }}
    })
    .to_string();
    let (status, _, _) = post_raw(&app, None, None, &body, "application/json", ACCEPT_BOTH).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, bytes) = post_raw(
        &app,
        Some(&token),
        Some(&session),
        &body,
        "application/json",
        ACCEPT_BOTH,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        parse_sse(&bytes)["result"]["structuredContent"]["error"],
        "image_base64 is not valid base64"
    );
}

#[tokio::test]
async fn tool_calls_validate_shape_gate_modules_and_serialize_results() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let token = access_token(&state);
    let (session, _) = initialize(&app, &token).await;

    let call = |id: i64, name: &str, args: Value| {
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": name, "arguments": args}
        });
        let app = app.clone();
        let token = token.clone();
        let session = session.clone();
        async move {
            let (status, _, bytes) = post_rpc(&app, &token, Some(&session), body).await;
            assert_eq!(status, StatusCode::OK);
            parse_sse(&bytes)
        }
    };

    // Object result: text JSON + structuredContent both carry the payload.
    let resp = call(1, "get_settings", json!({"section": "modules"})).await;
    assert_eq!(resp["result"]["isError"], false);
    let structured = &resp["result"]["structuredContent"];
    assert_eq!(structured["enabled"]["nutrition"], true);
    let content_text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let parsed_text: Value = serde_json::from_str(content_text).unwrap();
    assert_eq!(&parsed_text, structured);

    // List-returning tool wraps structuredContent in {"result": [...]}.
    let resp = call(2, "get_alerts", json!({"view": "active"})).await;
    assert_eq!(resp["result"]["isError"], false);
    assert!(resp["result"].get("_meta").is_none());
    let alerts = &resp["result"]["structuredContent"]["result"];
    assert!(alerts.is_array());
    if alerts == &json!([]) {
        assert_eq!(resp["result"]["content"], json!([]));
    } else {
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Value>(text).unwrap(), *alerts);
    }

    // Unknown tool is a normal tool result with isError true.
    let resp = call(3, "nope", json!({})).await;
    assert_eq!(resp["result"]["isError"], true);
    assert_eq!(resp["result"]["content"][0]["text"], "Unknown tool: 'nope'");

    // Unknown argument / missing required argument are validation errors.
    let resp = call(4, "get_weight_logs", json!({"bogus": 1})).await;
    assert_eq!(resp["result"]["isError"], true);
    assert!(resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Unexpected keyword argument"));
    let resp = call(5, "log_note", json!({"domain": "weight"})).await;
    assert_eq!(resp["result"]["isError"], true);
    assert!(resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Field required"));
    let resp = call(51, "get_weight_logs", json!({"limit": "ten"})).await;
    assert_eq!(resp["result"]["isError"], true);
    assert!(resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("valid integer"));
    let resp = call(
        52,
        "log_note",
        json!({"domain": null, "record_id": 1, "note": "x"}),
    )
    .await;
    assert_eq!(resp["result"]["isError"], true);
    assert!(resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("valid string"));

    // Disabling an optional module hides its tools from tools/list and blocks
    // mapped writes with the recoverable module error payload.
    {
        let mut conn = state.db.acquire().await.unwrap();
        vitals_settings::modules_service::set_module_enabled(
            &mut conn,
            Some(&state.redis),
            "nutrition",
            false,
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }
    let (_, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/list", "params": {}}),
    )
    .await;
    let listed = parse_sse(&bytes);
    let names: std::collections::BTreeSet<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(!names.contains("get_nutrition"));
    assert!(!names.contains("save_meal"));
    assert_eq!(names.len(), 43);
    assert!(names.contains("get_weight_logs"));

    let resp = call(7, "save_meal", json!({"name": "Eggs", "calories": 100})).await;
    assert_eq!(resp["result"]["isError"], false);
    let payload: Value =
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["error"], "module 'nutrition' is disabled");

    // Re-enabling restores the surface.
    {
        let mut conn = state.db.acquire().await.unwrap();
        vitals_settings::modules_service::set_module_enabled(
            &mut conn,
            Some(&state.redis),
            "nutrition",
            true,
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }
    let (_, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({"jsonrpc": "2.0", "id": 8, "method": "tools/list", "params": {}}),
    )
    .await;
    assert_eq!(
        parse_sse(&bytes)["result"]["tools"]
            .as_array()
            .unwrap()
            .len(),
        45
    );
}

#[tokio::test]
async fn resources_and_prompt_are_served_over_http() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let token = access_token(&state);
    let (session, _) = initialize(&app, &token).await;

    let (_, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({"jsonrpc": "2.0", "id": 1, "method": "resources/list", "params": {}}),
    )
    .await;
    let listed = parse_sse(&bytes);
    let resources = listed["result"]["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 2);
    assert_eq!(resources[0]["uri"], "vitals://profile");
    assert_eq!(resources[1]["uri"], "vitals://digest/latest");
    assert_eq!(resources[0]["mimeType"], "text/plain");
    assert!(resources[0]["name"].is_string());
    assert!(resources[0]["description"].is_string());

    let (_, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({"jsonrpc": "2.0", "id": 20, "method": "resources/templates/list", "params": {}}),
    )
    .await;
    assert_eq!(
        parse_sse(&bytes)["result"],
        json!({"resourceTemplates": []})
    );

    let (_, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/read",
            "params": {"uri": "vitals://profile"}
        }),
    )
    .await;
    let profile_resp = parse_sse(&bytes);
    assert_eq!(
        profile_resp["result"]["contents"][0]["uri"],
        "vitals://profile"
    );
    assert_eq!(
        profile_resp["result"]["contents"][0]["mimeType"],
        "text/plain"
    );
    let profile: Value = serde_json::from_str(
        profile_resp["result"]["contents"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert!(profile.get("height_cm").is_some());
    assert!(profile.get("goals").is_some());

    // Empty digest store -> no digests yet.
    let (_, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "resources/read",
            "params": {"uri": "vitals://digest/latest"}
        }),
    )
    .await;
    let empty_digest: Value = serde_json::from_str(
        parse_sse(&bytes)["result"]["contents"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(empty_digest, json!({"error": "No digests yet"}));

    // Insert a weekly digest and read it back.
    {
        let mut conn = state.db.acquire().await.unwrap();
        conn.begin().await.unwrap();
        conn.execute(
            "INSERT INTO weekly_digests (date, kind, content, model, domain, source) \
             VALUES (?, ?, ?, ?, ?, ?)",
            vitals_core::params![
                "2026-07-05",
                "weekly",
                "Weekly narrative.",
                "test-model",
                "milestones",
                "manual"
            ],
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }
    let (_, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "resources/read",
            "params": {"uri": "vitals://digest/latest"}
        }),
    )
    .await;
    let digest: Value = serde_json::from_str(
        parse_sse(&bytes)["result"]["contents"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(digest["date"], "2026-07-05");
    assert_eq!(digest["content"], "Weekly narrative.");
    assert_eq!(digest["model"], "test-model");

    // Unknown resource -> JSON-RPC error mentioning the URI.
    let (_, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "resources/read",
            "params": {"uri": "vitals://nope"}
        }),
    )
    .await;
    let err = parse_sse(&bytes)["error"].clone();
    assert_eq!(err["code"], -32602);
    assert_eq!(err["message"], "Resource not found: 'vitals://nope'");
    assert_eq!(err["data"]["uri"], "vitals://nope");

    // Prompt list + get.
    let (_, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({"jsonrpc": "2.0", "id": 6, "method": "prompts/list", "params": {}}),
    )
    .await;
    let listed = parse_sse(&bytes);
    assert_eq!(listed["result"]["prompts"][0]["name"], "weekly_review");
    assert_eq!(listed["result"]["prompts"][0]["arguments"], json!([]));
    assert!(listed["result"]["prompts"][0].get("_meta").is_none());

    let (_, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "prompts/get",
            "params": {"name": "weekly_review"}
        }),
    )
    .await;
    let prompt = parse_sse(&bytes);
    assert!(prompt["result"]["description"].is_string());
    let msg_text = prompt["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(msg_text.contains("get_full_snapshot"));
    assert_eq!(prompt["result"]["messages"][0]["role"], "user");

    let (_, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "prompts/get",
            "params": {"name": "nope"}
        }),
    )
    .await;
    assert_eq!(parse_sse(&bytes)["error"]["code"], -32602);
}

#[tokio::test]
async fn mcp_requests_stay_english_despite_russian_ui_language() {
    // test_state seeds ui_language = "ru"; Python mounts MCP outside the UI
    // language dependency, so derived timeline titles must stay English.
    let state = test_state().await;
    let app = build_app(state.clone());
    let token = access_token(&state);
    {
        let mut conn = state.db.acquire().await.unwrap();
        conn.begin().await.unwrap();
        conn.execute(
            "INSERT INTO lab_results (marker, value, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vitals_core::params![
                "test-marker",
                1.0,
                "2026-12-01",
                "labs",
                "manual",
                vitals_core::timeutils::now_local(),
                vitals_core::timeutils::now_local()
            ],
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }
    let (session, _) = initialize(&app, &token).await;
    let (_, _, bytes) = post_rpc(
        &app,
        &token,
        Some(&session),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "get_timeline", "arguments": {"limit": 10}}
        }),
    )
    .await;
    let response = parse_sse(&bytes);
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text");
    let payload: Value = serde_json::from_str(text).expect("tool json");
    let titles: Vec<&str> = payload
        .as_array()
        .expect("timeline array")
        .iter()
        .filter_map(|event| event["title"].as_str())
        .collect();
    assert!(
        titles.iter().any(|title| title.starts_with("Labs:")),
        "expected English derived title, got {titles:?}"
    );
}
