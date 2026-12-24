//! Streamable-HTTP MCP server (JSON-RPC 2.0): optional sessions, SSE
//! responses, bearer auth, module visibility filtering, consolidated tools,
//! resources, and prompts.

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Extension, FromRequest, Request};
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vitals_runtime::AppState;
use vitals_settings::modules_service;

use crate::spec;
use crate::tools;

const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(1800);
const MAX_SESSIONS: usize = 1024;
const SESSION_PRUNE_INTERVAL: Duration = Duration::from_secs(60);
// General JSON-RPC messages are capped conservatively; only `add_photo`
// needs room for a base64-encoded gallery photo.
const DEFAULT_RPC_LIMIT: usize = 2 * 1024 * 1024;
const PHOTO_RPC_LIMIT: usize = tools::photos::PHOTO_MAX_BYTES.div_ceil(3) * 4 + 64 * 1024;
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    "2026-07-28",
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

pub trait TokenValidator: Send + Sync {
    fn validate(&self, token: &str) -> bool;
}

struct SessionEntry {
    last_seen: Instant,
}

struct SessionStore {
    entries: HashMap<String, SessionEntry>,
    last_prune: Instant,
}

pub struct McpState {
    pub app: Arc<AppState>,
    pub validator: Arc<dyn TokenValidator>,
    sessions: Mutex<SessionStore>,
}

fn lock_sessions(sessions: &Mutex<SessionStore>) -> std::sync::MutexGuard<'_, SessionStore> {
    sessions.lock().unwrap_or_else(|e| e.into_inner())
}

fn maybe_prune_sessions(store: &mut SessionStore, force: bool) {
    let now = Instant::now();
    if force || now.duration_since(store.last_prune) >= SESSION_PRUNE_INTERVAL {
        store
            .entries
            .retain(|_, entry| now.duration_since(entry.last_seen) <= SESSION_IDLE_TIMEOUT);
        store.last_prune = now;
    }
}

fn insert_session(sessions: &Mutex<SessionStore>, sid: String) {
    let mut store = lock_sessions(sessions);
    let force_prune = store.entries.len() >= MAX_SESSIONS;
    maybe_prune_sessions(&mut store, force_prune);
    if store.entries.len() >= MAX_SESSIONS {
        if let Some(oldest_key) = store
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_seen)
            .map(|(k, _)| k.clone())
        {
            store.entries.remove(&oldest_key);
        }
    }
    store.entries.insert(
        sid,
        SessionEntry {
            last_seen: Instant::now(),
        },
    );
}

fn touch_session(sessions: &Mutex<SessionStore>, sid: &str) -> bool {
    let mut store = lock_sessions(sessions);
    maybe_prune_sessions(&mut store, false);
    match store.entries.get_mut(sid) {
        Some(entry) if entry.last_seen.elapsed() <= SESSION_IDLE_TIMEOUT => {
            entry.last_seen = Instant::now();
            true
        }
        Some(_) => {
            store.entries.remove(sid);
            false
        }
        None => false,
    }
}

fn remove_session(sessions: &Mutex<SessionStore>, sid: &str) -> bool {
    let mut store = lock_sessions(sessions);
    maybe_prune_sessions(&mut store, false);
    store.entries.remove(sid).is_some()
}

pub fn mcp_router(app: Arc<AppState>, validator: Arc<dyn TokenValidator>) -> Router<Arc<AppState>> {
    let state = Arc::new(McpState {
        app,
        validator,
        sessions: Mutex::new(SessionStore {
            entries: HashMap::new(),
            last_prune: Instant::now(),
        }),
    });
    Router::<Arc<AppState>>::new()
        .route("/mcp", any(mcp_redirect))
        .route("/mcp/", any(handle_mcp))
        // Upper transport cap allows `add_photo` while `handle_mcp` enforces
        // DEFAULT_RPC_LIMIT for every other JSON-RPC method/tool.
        .layer(DefaultBodyLimit::max(PHOTO_RPC_LIMIT))
        .layer(Extension(state))
}

async fn mcp_redirect() -> Response {
    Response::builder()
        .status(StatusCode::TEMPORARY_REDIRECT)
        .header(header::LOCATION, "/mcp/")
        .body(Body::empty())
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn json_response(status: StatusCode, body: &Value) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"null".to_vec());
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header("access-control-expose-headers", "Mcp-Session-Id")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn sse_response(body: &Value, session_id: Option<&str>) -> Response {
    let data = serde_json::to_string(body).unwrap_or_else(|_| "null".to_string());
    let payload = format!("event: message\r\ndata: {data}\r\n\r\n");
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("access-control-expose-headers", "Mcp-Session-Id");
    if let Some(sid) = session_id {
        builder = builder.header("mcp-session-id", sid);
    }
    builder
        .body(Body::from(payload))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn rpc_error(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut err = Map::new();
    err.insert("code".into(), json!(code));
    err.insert("message".into(), json!(message));
    if let Some(d) = data {
        err.insert("data".into(), d);
    }
    json!({"jsonrpc": "2.0", "id": id, "error": err})
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn media_type_accepted(accept_header: &str, target: &str) -> bool {
    for part in accept_header.split(',') {
        let mut segments = part.split(';');
        let mime = segments
            .next()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if mime != target && mime != "*/*" {
            continue;
        }
        let mut q = 1.0_f64;
        for param in segments {
            if let Some((k, v)) = param.split_once('=') {
                if k.trim().eq_ignore_ascii_case("q") {
                    q = v.trim().parse::<f64>().unwrap_or(1.0);
                }
            }
        }
        if q > 0.0 {
            return true;
        }
    }
    false
}

fn accepts_sse_and_json(headers: &HeaderMap) -> bool {
    let Some(raw) = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    media_type_accepted(raw, "application/json") && media_type_accepted(raw, "text/event-stream")
}

fn get_session(headers: &HeaderMap) -> Option<String> {
    headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

fn is_safe_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
}

fn www_authenticate(headers: &HeaderMap) -> String {
    let configured = std::env::var("VITALS_PUBLIC_ORIGIN").unwrap_or_default();
    let origin = configured.trim().trim_end_matches('/');
    if !origin.is_empty()
        && (origin.starts_with("https://") || origin.starts_with("http://"))
        && !origin.contains('"')
        && !origin.contains('\\')
    {
        return format!(
            "Bearer resource_metadata=\"{origin}/.well-known/oauth-protected-resource\""
        );
    }
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if !is_safe_host(host) {
        return "Bearer".to_string();
    }
    let scheme = match headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("https") => "https",
        _ => "http",
    };
    format!("Bearer resource_metadata=\"{scheme}://{host}/.well-known/oauth-protected-resource\"")
}

fn is_add_photo_payload(bytes: &[u8]) -> bool {
    // Fast pre-check so non-photo requests cannot hold large buffers in memory.
    let needle = b"\"add_photo\"";
    bytes.windows(needle.len()).any(|w| w == needle)
}

fn render_prompt_text(template: &str, args: Option<&Map<String, Value>>) -> String {
    let Some(args) = args else {
        return template.to_string();
    };
    let mut rendered = template.to_string();
    for (k, v) in args {
        let replacement = match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        rendered = rendered.replace(&format!("{{{k}}}"), &replacement);
    }
    rendered
}

async fn handle_mcp(
    Extension(state): Extension<Arc<McpState>>,
    method: Method,
    headers: HeaderMap,
    request: Request,
) -> Response {
    if method == Method::OPTIONS {
        return Response::builder()
            .status(StatusCode::OK)
            .header("access-control-allow-methods", "POST, DELETE, OPTIONS")
            .header(
                "access-control-allow-headers",
                "Authorization, Content-Type, Mcp-Session-Id, MCP-Protocol-Version",
            )
            .header("access-control-expose-headers", "Mcp-Session-Id")
            .header(header::CONTENT_LENGTH, "0")
            .body(Body::empty())
            .unwrap_or_else(|_| Response::new(Body::empty()));
    }

    // Bearer header only (query tokens deliberately ignored).
    let auth_header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let token = if auth_header
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
    {
        &auth_header[7..]
    } else {
        ""
    };
    let authorized = !token.is_empty() && state.validator.validate(token);
    if !authorized {
        let body = json!({"detail": "Unauthorized. Invalid or missing MCP access token."});
        let mut resp = json_response(StatusCode::UNAUTHORIZED, &body);
        if let Ok(v) = HeaderValue::from_str(&www_authenticate(&headers)) {
            resp.headers_mut().insert(header::WWW_AUTHENTICATE, v);
        }
        return resp;
    }

    if method == Method::DELETE {
        let sid = get_session(&headers).unwrap_or_default();
        let removed = remove_session(&state.sessions, &sid);
        if !removed {
            return json_response(
                StatusCode::NOT_FOUND,
                &rpc_error(Value::Null, -32600, "Session not found", None),
            );
        }
        return Response::builder()
            .status(StatusCode::OK)
            .body(Body::empty())
            .unwrap_or_else(|_| Response::new(Body::empty()));
    }

    // No unsolicited server-initiated notifications are emitted, so GET
    // (standalone SSE stream) and other unsupported methods return 405 Method
    // Not Allowed per the MCP Streamable HTTP specification.
    if method != Method::POST {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "POST, DELETE, OPTIONS")
            .body(Body::empty())
            .unwrap_or_else(|_| Response::new(Body::empty()));
    }

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !content_type
        .to_ascii_lowercase()
        .contains("application/json")
    {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(Body::from("Invalid Content-Type header"))
            .unwrap_or_else(|_| Response::new(Body::empty()));
    }

    if !accepts_sse_and_json(&headers) {
        return json_response(
            StatusCode::NOT_ACCEPTABLE,
            &rpc_error(
                Value::Null,
                -32600,
                "Not Acceptable: Client must accept both application/json and text/event-stream",
                None,
            ),
        );
    }

    // Authenticate before buffering large requests.
    let body = match axum::body::Bytes::from_request(request, &()).await {
        Ok(bytes) => bytes,
        Err(rejection) => return rejection.into_response(),
    };
    if body.len() > DEFAULT_RPC_LIMIT && !is_add_photo_payload(&body) {
        return json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &rpc_error(
                Value::Null,
                -32600,
                "Request payload exceeds the maximum allowed size for this method",
                None,
            ),
        );
    }

    let mut payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &rpc_error(Value::Null, -32700, &format!("Parse error: {err}"), None),
            )
        }
    };
    let over_default = body.len() > DEFAULT_RPC_LIMIT;
    drop(body);

    let Some(obj) = payload.as_object_mut() else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &rpc_error(
                Value::Null,
                -32600,
                "Invalid Request: JSON-RPC payload must be an object",
                None,
            ),
        );
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return json_response(
            StatusCode::BAD_REQUEST,
            &rpc_error(
                Value::Null,
                -32600,
                "Invalid Request: jsonrpc version must be \"2.0\"",
                None,
            ),
        );
    }
    let Some(method_name) = obj
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &rpc_error(
                Value::Null,
                -32600,
                "Invalid Request: method must be a string",
                None,
            ),
        );
    };
    let id = obj.get("id").cloned();
    let params = match obj.get_mut("params") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(v) if v.is_object() => v.take(),
        Some(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &rpc_error(
                    id.unwrap_or(Value::Null),
                    -32602,
                    "Invalid params: expected an object",
                    None,
                ),
            );
        }
    };

    if over_default {
        let is_photo_call = method_name == "tools/call"
            && params.get("name").and_then(Value::as_str) == Some("add_photo");
        if !is_photo_call {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                &rpc_error(
                    id.unwrap_or(Value::Null),
                    -32600,
                    "Request payload exceeds the maximum allowed size for this method",
                    None,
                ),
            );
        }
    }

    let session_header = get_session(&headers);
    let is_initialize = method_name == "initialize";

    // Some clients do not retain the transport ID across calls. Bearer
    // authentication above applies to every request. A supplied ID must
    // still refer to a live session, including after an explicit DELETE.
    if !is_initialize
        && headers.contains_key("mcp-session-id")
        && !session_header
            .as_deref()
            .is_some_and(|sid| touch_session(&state.sessions, sid))
    {
        return json_response(
            StatusCode::NOT_FOUND,
            &rpc_error(Value::Null, -32600, "Session not found", None),
        );
    }

    // Notifications (no id) are acknowledged with 202 and no body.
    let Some(id) = id else {
        return Response::builder()
            .status(StatusCode::ACCEPTED)
            .body(Body::empty())
            .unwrap_or_else(|_| Response::new(Body::empty()));
    };

    if is_initialize {
        let requested = params
            .get("protocolVersion")
            .and_then(|v| v.as_str())
            .unwrap_or("2025-06-18");
        let protocol = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
            requested
        } else {
            SUPPORTED_PROTOCOL_VERSIONS[0]
        }
        .to_string();
        let sid = uuid::Uuid::new_v4().simple().to_string();
        insert_session(&state.sessions, sid.clone());
        let m = spec::manifest();
        let result = json!({
            "protocolVersion": protocol,
            "capabilities": {
                "logging": {},
                "prompts": {},
                "resources": {"subscribe": false},
                "tools": {},
            },
            "serverInfo": {"name": m.server_name, "version": env!("CARGO_PKG_VERSION")},
            "instructions": m.instructions,
        });
        return sse_response(&rpc_result(id, result), Some(&sid));
    }

    let mut params = params;
    let response = match method_name.as_str() {
        "ping" => rpc_result(id, json!({})),
        "tools/list" => {
            let enabled = enabled_modules(&state.app).await;
            let tools: Vec<Value> = spec::list_tools_payload()
                .iter()
                .filter(|t| {
                    let name = t.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    spec::tool_module(name)
                        .as_deref()
                        .is_none_or(|m| enabled.get(m).copied().unwrap_or(false))
                })
                .cloned()
                .collect();
            rpc_result(id, json!({"tools": tools}))
        }
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let args = match params.get_mut("arguments") {
                None | Some(Value::Null) => Value::Object(Map::new()),
                Some(v) if v.is_object() => v.take(),
                Some(_) => {
                    return sse_response(
                        &rpc_error(
                            id,
                            -32602,
                            "Invalid params: arguments must be an object",
                            None,
                        ),
                        None,
                    );
                }
            };
            match call_tool(&state, &name, args).await {
                Ok(result) => rpc_result(id, result),
                Err(err) => rpc_result(id, err),
            }
        }
        "resources/list" => {
            let resources: Vec<Value> = spec::manifest()
                .resources
                .iter()
                .map(|r| {
                    json!({
                        "uri": r.uri,
                        "name": r.name,
                        "description": r.description,
                        "mimeType": r.mime_type,
                    })
                })
                .collect();
            rpc_result(id, json!({"resources": resources}))
        }
        "resources/templates/list" => rpc_result(id, json!({"resourceTemplates": []})),
        "resources/read" => {
            let uri = params.get("uri").and_then(|v| v.as_str()).unwrap_or("");
            let Some(resource_spec) = spec::manifest().resources.iter().find(|r| r.uri == uri)
            else {
                return sse_response(
                    &rpc_error(
                        id,
                        -32602,
                        &format!("Resource not found: '{uri}'"),
                        Some(json!({"uri": uri})),
                    ),
                    None,
                );
            };
            match tools::read_resource(uri, &state.app).await {
                Ok(text) => rpc_result(
                    id,
                    json!({"contents": [{
                        "uri": uri,
                        "mimeType": resource_spec.mime_type,
                        "text": text
                    }]}),
                ),
                Err(e) => rpc_error(
                    id,
                    -32603,
                    &format!("Error reading resource '{uri}': {e}"),
                    None,
                ),
            }
        }
        "prompts/list" => {
            let prompts: Vec<Value> = spec::manifest()
                .prompts
                .iter()
                .map(|p| {
                    json!({
                        "name": p.name,
                        "description": p.description,
                        "arguments": p.arguments,
                    })
                })
                .collect();
            rpc_result(id, json!({"prompts": prompts}))
        }
        "prompts/get" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let prompt_args = params.get("arguments").and_then(Value::as_object);
            match spec::manifest().prompts.iter().find(|p| p.name == name) {
                Some(p) => {
                    let rendered =
                        render_prompt_text(p.prompt_text.as_deref().unwrap_or(""), prompt_args);
                    rpc_result(
                        id,
                        json!({
                            "description": p.description,
                            "messages": [{
                                "role": "user",
                                "content": {"type": "text", "text": rendered}
                            }],
                        }),
                    )
                }
                None => rpc_error(id, -32602, &format!("Unknown prompt: '{name}'"), None),
            }
        }
        other => rpc_error(id, -32601, "Method not found", Some(json!(other))),
    };
    sse_response(&response, None)
}

fn check_schema(schema: &Value, value: &Value) -> Option<String> {
    if let Some(any_of) = schema.get("anyOf").and_then(Value::as_array) {
        if any_of.iter().any(|s| check_schema(s, value).is_none()) {
            return None;
        }
        return Some(schema_type_message(schema).to_string());
    }
    if let Some(enum_values) = schema.get("enum").and_then(Value::as_array) {
        if !enum_values.contains(value) {
            let allowed: Vec<String> = enum_values.iter().map(Value::to_string).collect();
            return Some(format!("Input should be one of: {}", allowed.join(", ")));
        }
    }
    if let Some(kind) = schema.get("type").and_then(Value::as_str) {
        let type_ok = match kind {
            "null" => value.is_null(),
            "string" => value.is_string(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.as_f64().is_some_and(|n| n.is_finite()),
            "boolean" => value.is_boolean(),
            "array" => value.is_array(),
            "object" => value.is_object(),
            _ => true,
        };
        if !type_ok {
            return Some(schema_type_message(schema).to_string());
        }
    }
    if let Some(n) = value.as_f64() {
        if let Some(min) = schema.get("minimum").and_then(Value::as_f64) {
            if n < min {
                return Some(format!("Input should be greater than or equal to {min}"));
            }
        }
        if let Some(max) = schema.get("maximum").and_then(Value::as_f64) {
            if n > max {
                return Some(format!("Input should be less than or equal to {max}"));
            }
        }
    }
    None
}

fn schema_type_message(schema: &Value) -> &'static str {
    let kind = schema
        .get("anyOf")
        .and_then(Value::as_array)
        .and_then(|opts| {
            opts.iter()
                .filter_map(|o| o.get("type").and_then(Value::as_str))
                .find(|t| *t != "null")
        })
        .or_else(|| schema.get("type").and_then(Value::as_str));
    match kind {
        Some("string") => "Input should be a valid string",
        Some("integer") => "Input should be a valid integer",
        Some("number") => "Input should be a valid number",
        Some("boolean") => "Input should be a valid boolean",
        Some("array") => "Input should be a valid list",
        Some("object") => "Input should be a valid dictionary",
        _ => "Input should be valid",
    }
}

fn validation_error(name: &str, field: &str, message: &str) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": format!("Invalid argument for {name}: {field} — {message}")
        }],
        "isError": true,
    })
}

async fn call_tool(state: &McpState, name: &str, args: Value) -> Result<Value, Value> {
    let Some(spec_tool) = spec::tool_spec(name) else {
        return Ok(json!({
            "content": [{"type": "text", "text": format!("Unknown tool: '{name}'")}],
            "isError": true,
        }));
    };
    // A client can retain tool names long after the owner disables a module.
    if let Some(module) = spec::tool_module(name) {
        if !enabled_modules(&state.app)
            .await
            .get(&module)
            .copied()
            .unwrap_or(false)
        {
            let payload = json!({"error": format!("module '{module}' is disabled")});
            return Ok(tool_result(name, &payload));
        }
    }
    // Validate arguments against the tool schema (additionalProperties: false).
    if let Some(props) = spec_tool
        .input_schema
        .get("properties")
        .and_then(|v| v.as_object())
    {
        if let Some(args_obj) = args.as_object() {
            for (key, value) in args_obj {
                let Some(prop_schema) = props.get(key) else {
                    return Ok(validation_error(name, key, "Unexpected keyword argument"));
                };
                if let Some(msg) = check_schema(prop_schema, value) {
                    return Ok(validation_error(name, key, &msg));
                }
            }
        }
    }
    if let Some(required) = spec_tool
        .input_schema
        .get("required")
        .and_then(|v| v.as_array())
    {
        if let Some(args_obj) = args.as_object() {
            for req in required {
                if let Some(key) = req.as_str() {
                    if !args_obj.contains_key(key) {
                        return Ok(validation_error(name, key, "Field required"));
                    }
                }
            }
        }
    }

    match tools::dispatch(name, args, &state.app).await {
        tools::ToolOutcome::Value(v) => Ok(tool_result(name, &v)),
        tools::ToolOutcome::Blocks(blocks) => Ok(json!({
            "content": blocks,
            "isError": false,
        })),
        tools::ToolOutcome::Error { message, .. } => Ok(json!({
            "content": [{"type": "text", "text": message}],
            "isError": true,
        })),
    }
}

fn tool_result(name: &str, payload: &Value) -> Value {
    let mut obj = Map::new();
    let content = if payload.as_array().is_some_and(Vec::is_empty) {
        json!([])
    } else {
        json!([{"type": "text", "text": payload.to_string()}])
    };
    obj.insert("content".into(), content);
    obj.insert("isError".into(), json!(false));
    if spec::wraps_result(name) && !payload.is_object() {
        obj.insert("structuredContent".into(), json!({"result": payload}));
    } else if payload.is_object() {
        obj.insert("structuredContent".into(), payload.clone());
    }
    Value::Object(obj)
}

async fn enabled_modules(app: &Arc<AppState>) -> modules_service::EnabledModules {
    match app.db.acquire().await {
        Ok(mut conn) => modules_service::get_enabled_modules(&mut conn, Some(&app.redis)).await,
        Err(error) => {
            tracing::warn!(%error, "MCP module settings unavailable, using core tools only");
            modules_service::default_state()
        }
    }
}
