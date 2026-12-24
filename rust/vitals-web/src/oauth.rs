//! OAuth 2.0 authorization server + RFC 8414 / RFC 9728 discovery for MCP.

use axum::body::Bytes;
use axum::extract::{ConnectInfo, FromRequestParts, State};
use axum::http::header::{self, HeaderMap};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use vitals_core::config::WebConfig;
use vitals_core::i18n;
use vitals_runtime::AppState;

use crate::auth::{
    check_login_rate, current_lang, is_trusted_proxy, session_from_headers, ConnectInfoOrParts,
};
use crate::http_util::{html, json as json_resp, parse_form_body, redirect};
use crate::templates;

pub const PROTECTED_RESOURCE_PATH: &str = "/.well-known/oauth-protected-resource";

struct OptionalPeer(Option<SocketAddr>);

impl<S> FromRequestParts<S> for OptionalPeer
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(OptionalPeer(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ci| ci.0),
        ))
    }
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/.well-known/oauth-authorization-server", get(metadata))
        .route(PROTECTED_RESOURCE_PATH, get(protected_resource))
        .route("/oauth/authorize", get(authorize_page))
        .route("/oauth/authorize/approve", post(authorize_approve))
        .route("/oauth/token", post(token_exchange))
}

fn base_url(state: &AppState, peer: Option<SocketAddr>, headers: &HeaderMap) -> String {
    let cfg = crate::effective_web_config(state);
    let configured = cfg.public_origin.trim().trim_end_matches('/');
    if !configured.is_empty() {
        if let Ok(parsed) = url::Url::parse(configured) {
            if matches!(parsed.scheme(), "http" | "https")
                && parsed.host_str().is_some()
                && parsed.username().is_empty()
                && parsed.password().is_none()
            {
                return configured.to_string();
            }
        }
    }
    let trust_proxy = peer
        .map(|addr| is_trusted_proxy(addr.ip()))
        .unwrap_or(false);
    let scheme = if trust_proxy {
        headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .map(|s| {
                s.split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            })
            .filter(|s| s == "http" || s == "https")
            .unwrap_or_else(|| "http".to_string())
    } else {
        "http".to_string()
    };
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|h| {
            !h.is_empty()
                && !h.contains('/')
                && !h.contains('\\')
                && !h.contains('@')
                && !h.chars().any(|c| c.is_whitespace() || c.is_control())
        })
        .unwrap_or("localhost");
    format!("{scheme}://{host}")
}

async fn metadata(
    State(state): State<Arc<AppState>>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
) -> Response {
    let base = base_url(&state, peer, &headers);
    json_resp(
        StatusCode::OK,
        &json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/oauth/authorize"),
            "token_endpoint": format!("{base}/oauth/token"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code"],
            "token_endpoint_auth_methods_supported": ["client_secret_post", "client_secret_basic"],
            "code_challenge_methods_supported": ["S256"],
        }),
    )
}

async fn protected_resource(
    State(state): State<Arc<AppState>>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
) -> Response {
    let base = base_url(&state, peer, &headers);
    json_resp(
        StatusCode::OK,
        &json!({
            "resource": format!("{base}/mcp"),
            "authorization_servers": [base],
            "bearer_methods_supported": ["header"],
        }),
    )
}

pub fn redirect_allowed(redirect_uri: Option<&str>, cfg: &WebConfig) -> bool {
    let Some(uri) = redirect_uri else {
        return false;
    };
    let Ok(parsed) = url::Url::parse(uri) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return false;
    }
    let mut netloc = match parsed.host_str() {
        Some(host) => host.to_ascii_lowercase(),
        None => return false,
    };
    if let Some(port) = parsed.port() {
        netloc = format!("{netloc}:{port}");
    }
    cfg.mcp_redirect_hosts
        .iter()
        .any(|h| h.to_ascii_lowercase() == netloc)
}

fn pkce_requested(challenge: Option<&str>, method: Option<&str>) -> bool {
    challenge.map(|c| !c.is_empty()).unwrap_or(false) && method == Some("S256")
}

pub fn verify_pkce(verifier: &str, challenge: &str, method: Option<&str>) -> bool {
    if method != Some("S256") {
        return false;
    }
    let hash = Sha256::digest(verifier.as_bytes());
    let calculated = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash);
    let stripped = challenge.trim_end_matches('=');
    vitals_security::constant_time_eq_str(&calculated, stripped)
}

fn oauth_error_page(
    state: &AppState,
    lang: &str,
    err_key: &str,
    client_id: &str,
    redirect_uri: &str,
) -> Response {
    let _ = state;
    let msg = i18n::t(err_key, &[]);
    let body = templates::render_oauth(lang, Some(&msg), client_id, redirect_uri, "", "", "", "");
    html(StatusCode::BAD_REQUEST, body)
}

async fn authorize_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let params: HashMap<String, String> = uri
        .query()
        .map(|q| {
            url::form_urlencoded::parse(q.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default();
    let lang = current_lang(&state).await;
    let response_type = params.get("response_type").cloned();
    let client_id = params.get("client_id").cloned();
    let redirect_uri = params.get("redirect_uri").cloned();
    let state_param = params.get("state").cloned().unwrap_or_default();
    let challenge = params.get("code_challenge").cloned();
    let method = params.get("code_challenge_method").cloned();
    // FastAPI validation: missing required query params -> 422.
    let (Some(response_type), Some(client_id), Some(redirect_uri)) =
        (response_type, client_id.clone(), redirect_uri.clone())
    else {
        return json_resp(
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!({"detail": [{"type": "missing", "loc": ["query"], "msg": "Field required"}]}),
        );
    };
    let cfg = crate::effective_web_config(&state);
    if client_id != cfg.mcp_client_id {
        return oauth_error_page(
            &state,
            &lang,
            "oauth.error.invalid_client",
            &client_id,
            &redirect_uri,
        );
    }
    if response_type != "code" {
        return oauth_error_page(
            &state,
            &lang,
            "oauth.error.unsupported_response",
            &client_id,
            &redirect_uri,
        );
    }
    if !redirect_allowed(Some(&redirect_uri), &cfg) {
        return oauth_error_page(
            &state,
            &lang,
            "oauth.error.invalid_redirect",
            &client_id,
            &redirect_uri,
        );
    }
    if !pkce_requested(challenge.as_deref(), method.as_deref()) {
        return oauth_error_page(
            &state,
            &lang,
            "oauth.error.pkce_required",
            &client_id,
            &redirect_uri,
        );
    }
    if session_from_headers(&state, &headers).is_none() {
        let mut next_path = uri.path().to_string();
        if let Some(q) = uri.query() {
            next_path.push('?');
            next_path.push_str(q);
        }
        let encoded =
            url::form_urlencoded::byte_serialize(next_path.as_bytes()).collect::<String>();
        return redirect(StatusCode::FOUND, &format!("/login?next={encoded}"));
    }
    let redirect_domain = url::Url::parse(&redirect_uri)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .map(|h| {
            if let Some(port) = url::Url::parse(&redirect_uri).ok().and_then(|u| u.port()) {
                format!("{h}:{port}")
            } else {
                h
            }
        })
        .unwrap_or_default();
    let body = templates::render_oauth(
        &lang,
        None,
        &client_id,
        &redirect_uri,
        &redirect_domain,
        &state_param,
        challenge.as_deref().unwrap_or(""),
        method.as_deref().unwrap_or(""),
    );
    html(StatusCode::OK, body)
}

async fn authorize_approve(
    State(state): State<Arc<AppState>>,
    ConnectInfoOrParts(ip): ConnectInfoOrParts,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_login_rate(&state, "oauth_approve", &ip, 20, 60).await {
        return resp;
    }
    let Some(username) = session_from_headers(&state, &headers) else {
        return json_resp(
            StatusCode::UNAUTHORIZED,
            &json!({"detail": "Not authenticated"}),
        );
    };
    let form = parse_form_body(&body);
    let cfg = crate::effective_web_config(&state);
    let response_type = form.get("response_type").map(String::as_str);
    let client_id = form.get("client_id").cloned().unwrap_or_default();
    let redirect_uri = form.get("redirect_uri").cloned().unwrap_or_default();
    let state_param = form.get("state").cloned().unwrap_or_default();
    let challenge = form.get("code_challenge").cloned();
    let method = form.get("code_challenge_method").cloned();
    if response_type.is_some_and(|rt| rt != "code") {
        return json_resp(
            StatusCode::BAD_REQUEST,
            &json!({"detail": "Unsupported response_type"}),
        );
    }
    if client_id != cfg.mcp_client_id {
        return json_resp(
            StatusCode::BAD_REQUEST,
            &json!({"detail": "Invalid client_id"}),
        );
    }
    if !redirect_allowed(Some(&redirect_uri), &cfg) {
        return json_resp(
            StatusCode::BAD_REQUEST,
            &json!({"detail": "redirect_uri not allowed"}),
        );
    }
    if !pkce_requested(challenge.as_deref(), method.as_deref()) {
        return json_resp(
            StatusCode::BAD_REQUEST,
            &json!({"detail": "code_challenge with S256 is required"}),
        );
    }
    let Ok(mut target_url) = url::Url::parse(&redirect_uri) else {
        return json_resp(
            StatusCode::BAD_REQUEST,
            &json!({"detail": "redirect_uri not allowed"}),
        );
    };
    let code = format!("code_{}", random_token_urlsafe(32));
    let payload = json!({
        "client_id": client_id,
        "redirect_uri": redirect_uri,
        "code_challenge": challenge,
        "code_challenge_method": method,
        "username": username,
    });
    if !state
        .redis
        .set_ex(&format!("oauth_code:{code}"), &payload.to_string(), 300)
        .await
    {
        tracing::error!("oauth authorize_approve: failed to persist auth code in redis");
        return json_resp(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"error": "temporarily_unavailable"}),
        );
    }
    {
        let mut qp = target_url.query_pairs_mut();
        qp.append_pair("code", &code);
        if !state_param.is_empty() {
            qp.append_pair("state", &state_param);
        }
    }
    redirect(StatusCode::FOUND, target_url.as_str())
}

pub fn random_token_urlsafe(n: usize) -> String {
    use base64::Engine;
    use rand::Rng;
    let mut bytes = vec![0u8; n];
    rand::rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

async fn token_exchange(
    State(state): State<Arc<AppState>>,
    ConnectInfoOrParts(ip): ConnectInfoOrParts,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_login_rate(&state, "oauth_token", &ip, 20, 60).await {
        return resp;
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let parsed: Value = if content_type.contains("application/json") {
        match serde_json::from_slice::<Value>(&body) {
            Ok(v) if v.is_object() => v,
            _ => {
                return json_resp(
                    StatusCode::BAD_REQUEST,
                    &json!({"error": "invalid_request", "error_description": "Invalid JSON body"}),
                );
            }
        }
    } else {
        let map = parse_form_body(&body);
        let mut obj = serde_json::Map::new();
        for (k, v) in map {
            obj.insert(k, Value::String(v));
        }
        Value::Object(obj)
    };
    let field = |k: &str| {
        parsed
            .get(k)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    };
    let grant_type = field("grant_type");
    let code = field("code");
    let redirect_uri = field("redirect_uri");
    let mut client_id = field("client_id");
    let mut client_secret = field("client_secret");
    let code_verifier = field("code_verifier");
    let cfg = crate::effective_web_config(&state);
    if client_secret
        .as_deref()
        .map(|s| s.is_empty())
        .unwrap_or(true)
    {
        if let Some(auth) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .filter(|v| v.to_ascii_lowercase().starts_with("basic "))
        {
            if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(auth[6..].trim())
            {
                if let Ok(text) = String::from_utf8(decoded) {
                    if let Some((cid, csec)) = text.split_once(':') {
                        if client_id.as_deref().map(|s| s.is_empty()).unwrap_or(true) {
                            client_id = Some(cid.to_string());
                        }
                        client_secret = Some(csec.to_string());
                    }
                }
            }
        }
    }
    let err = |error: &str, desc: &str| {
        json_resp(
            StatusCode::BAD_REQUEST,
            &json!({"error": error, "error_description": desc}),
        )
    };
    if client_id.as_deref() != Some(cfg.mcp_client_id.as_str()) {
        return err("invalid_client", "Client ID mismatch");
    }
    if cfg.mcp_client_secret.is_empty() {
        return err("invalid_client", "Client secret not configured");
    }
    if !vitals_security::constant_time_eq_str(
        client_secret.as_deref().unwrap_or(""),
        &cfg.mcp_client_secret,
    ) {
        return err("invalid_client", "Client secret mismatch");
    }
    if grant_type.as_deref() != Some("authorization_code") {
        return err(
            "unsupported_grant_type",
            "Only authorization_code is supported",
        );
    }
    let Some(code) = code else {
        return err("invalid_request", "Missing code");
    };
    let code_key = format!("oauth_code:{code}");
    let code_raw = match state.redis.get(&code_key).await {
        Some(v) => v,
        None => return err("invalid_grant", "Code expired or invalid"),
    };
    if !state.redis.del_if_eq(&code_key, &code_raw).await {
        return err("invalid_grant", "Code expired or invalid");
    }
    let code_data: Value = match serde_json::from_str(&code_raw) {
        Ok(v) => v,
        Err(_) => return err("invalid_grant", "Code expired or invalid"),
    };
    let stored_redirect = code_data
        .get("redirect_uri")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !redirect_allowed(redirect_uri.as_deref(), &cfg)
        || redirect_uri.as_deref() != Some(stored_redirect)
    {
        return err("invalid_grant", "Redirect URI mismatch");
    }
    let stored_challenge = code_data.get("code_challenge").and_then(|v| v.as_str());
    let stored_method = code_data
        .get("code_challenge_method")
        .and_then(|v| v.as_str());
    if !pkce_requested(stored_challenge, stored_method) {
        return err("invalid_grant", "Code was issued without PKCE");
    }
    let Some(verifier) = code_verifier else {
        return err("invalid_grant", "Missing code_verifier");
    };
    if !verify_pkce(&verifier, stored_challenge.unwrap_or(""), stored_method) {
        return err("invalid_grant", "PKCE verification failed");
    }
    let username = code_data
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match vitals_security::create_mcp_access_token(
        &cfg.session_secret,
        username,
        &cfg.mcp_client_id,
    ) {
        Ok(token) => json_resp(
            StatusCode::OK,
            &json!({
                "access_token": token,
                "token_type": "Bearer",
                "expires_in": 31536000,
            }),
        ),
        Err(_) => json_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"error": "server_error"}),
        ),
    }
}
