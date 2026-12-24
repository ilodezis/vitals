//! Single-user authentication: signed session cookies, password login, TOTP
//! second step, passkey sign-in, logout, cookies and rate limiting.

use axum::body::Bytes;
use axum::extract::{ConnectInfo, FromRequestParts, Query, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use vitals_core::config::{
    PASSKEY_CEREMONY_COOKIE, PASSKEY_CEREMONY_TTL, PENDING_2FA_COOKIE, PENDING_2FA_TTL,
    SESSION_COOKIE,
};
use vitals_core::i18n;
use vitals_runtime::AppState;
use vitals_security::passkey_service;
use vitals_security::passwords;
use vitals_security::twofa_service;

use crate::http_util::{
    append_cookie, cookie_header, delete_cookie_header, get_cookie, html, json, parse_form_body,
    redirect, safe_next,
};
use crate::templates;

pub async fn current_lang(_state: &AppState) -> String {
    i18n::current_lang()
}

pub fn session_from_headers(state: &AppState, headers: &HeaderMap) -> Option<String> {
    let cfg = crate::effective_web_config(state);
    let token = get_cookie(headers, SESSION_COOKIE);
    let username =
        vitals_security::read_session(&cfg.session_secret, token.as_deref(), cfg.session_ttl)?;
    // Password changes revoke all previously issued stateless session cookies;
    // the changing client gets a fresh cookie minted after this cut-off.
    if let Some(revoked_before) =
        vitals_core::runtime_settings::env("VITALS_SESSIONS_REVOKED_BEFORE")
            .and_then(|raw| raw.trim().parse::<i64>().ok())
    {
        let issued_at = token.as_deref().and_then(vitals_security::token_issued_at);
        match issued_at {
            Some(issued_at) if issued_at > revoked_before => {}
            _ => return None,
        }
    }
    Some(username)
}

pub fn pending_twofa_from_headers(state: &AppState, headers: &HeaderMap) -> Option<String> {
    let cfg = crate::effective_web_config(state);
    let token = get_cookie(headers, PENDING_2FA_COOKIE);
    vitals_security::read_pending_2fa(&cfg.session_secret, token.as_deref())
}

pub fn set_session_cookie(state: &AppState, resp: &mut Response, token: &str) {
    let cfg = crate::effective_web_config(state);
    let ttl = cfg.session_ttl;
    let mut c = cookie_header(
        SESSION_COOKIE,
        token,
        Some(ttl),
        "/",
        cfg.cookie_secure,
        true,
        &cfg.cookie_samesite,
    );
    // Only the persistent session also carries an absolute HTTP date.
    if let Ok(expires) =
        vitals_core::timeutils::now_utc().checked_add(jiff::SignedDuration::from_secs(ttl))
    {
        c.push_str(
            &expires
                .strftime("; expires=%a, %d %b %Y %H:%M:%S GMT")
                .to_string(),
        );
    }
    append_cookie(resp, &c);
}

pub fn clear_session_cookie(state: &AppState, resp: &mut Response) {
    let cfg = crate::effective_web_config(state);
    append_cookie(
        resp,
        &delete_cookie_header(SESSION_COOKIE, "/", cfg.cookie_secure, &cfg.cookie_samesite),
    );
}

pub fn set_pending_cookie(state: &AppState, resp: &mut Response, token: &str) {
    let cfg = crate::effective_web_config(state);
    append_cookie(
        resp,
        &cookie_header(
            PENDING_2FA_COOKIE,
            token,
            Some(PENDING_2FA_TTL),
            "/",
            cfg.cookie_secure,
            true,
            &cfg.cookie_samesite,
        ),
    );
}

pub fn clear_pending_cookie(state: &AppState, resp: &mut Response) {
    let cfg = crate::effective_web_config(state);
    append_cookie(
        resp,
        &delete_cookie_header(
            PENDING_2FA_COOKIE,
            "/",
            cfg.cookie_secure,
            &cfg.cookie_samesite,
        ),
    );
}

pub fn set_passkey_cookie(state: &AppState, resp: &mut Response, id: &str) {
    let cfg = crate::effective_web_config(state);
    append_cookie(
        resp,
        &cookie_header(
            PASSKEY_CEREMONY_COOKIE,
            id,
            Some(PASSKEY_CEREMONY_TTL),
            "/",
            cfg.cookie_secure,
            true,
            &cfg.cookie_samesite,
        ),
    );
}

pub fn clear_passkey_cookie(state: &AppState, resp: &mut Response) {
    let cfg = crate::effective_web_config(state);
    append_cookie(
        resp,
        &delete_cookie_header(
            PASSKEY_CEREMONY_COOKIE,
            "/",
            cfg.cookie_secure,
            &cfg.cookie_samesite,
        ),
    );
}

/// Parse an IP address from a forwarded header entry.
///
/// Accepts plain IPv4/IPv6, bracketed IPv6 (`[::1]`) and `ip:port` / `[ip]:port`
/// forms; anything else is ignored so malformed header values never become a
/// rate-limit key.
fn parse_forwarded_ip(raw: &str) -> Option<std::net::IpAddr> {
    let token = raw.trim().trim_matches('"').trim();
    if token.is_empty() {
        return None;
    }
    if let Ok(ip) = token.parse::<std::net::IpAddr>() {
        return Some(ip);
    }
    if let Ok(addr) = token.parse::<SocketAddr>() {
        return Some(addr.ip());
    }
    if token.starts_with('[') && token.ends_with(']') {
        return token[1..token.len() - 1].parse::<std::net::IpAddr>().ok();
    }
    None
}

/// Trusted proxies in addition to loopback (the local Caddy sidecar):
/// `VITALS_TRUSTED_PROXIES` is a comma-separated list of exact IP addresses.
pub(crate) fn is_trusted_proxy(ip: std::net::IpAddr) -> bool {
    if ip.is_loopback() {
        return true;
    }
    let Some(raw) = vitals_core::runtime_settings::env("VITALS_TRUSTED_PROXIES") else {
        return false;
    };
    raw.split(',')
        .filter_map(parse_forwarded_ip)
        .any(|trusted| trusted == ip)
}

/// Resolve the client IP from the peer address and forwarding headers.
///
/// `X-Forwarded-For` / `X-Real-IP` are honoured **only** when the immediate
/// peer is a trusted proxy (loopback Caddy, or an IP listed in
/// `VITALS_TRUSTED_PROXIES`). The forwarding chain is walked right-to-left,
/// skipping trusted proxies, so an attacker-supplied prefix in XFF cannot
/// spoof the key: the right-most untrusted hop is the address the trusted
/// proxy actually observed. Untrusted peers have their headers ignored
/// entirely. Without `ConnectInfo` (unit/in-process tests) the legacy behavior
/// is kept: first XFF entry, else `testclient`.
pub fn client_ip_from(peer: Option<SocketAddr>, headers: &HeaderMap) -> String {
    match peer {
        Some(addr) => {
            let peer_ip = addr.ip();
            if !is_trusted_proxy(peer_ip) {
                return peer_ip.to_string();
            }
            if let Some(raw) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
                let hops: Vec<std::net::IpAddr> =
                    raw.split(',').filter_map(parse_forwarded_ip).collect();
                if let Some(ip) = hops
                    .iter()
                    .rev()
                    .find(|ip| !is_trusted_proxy(**ip))
                    .copied()
                    .or_else(|| hops.first().copied())
                {
                    return ip.to_string();
                }
            }
            if let Some(ip) = headers
                .get("x-real-ip")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_forwarded_ip)
            {
                if !is_trusted_proxy(ip) {
                    return ip.to_string();
                }
            }
            peer_ip.to_string()
        }
        None => {
            if let Some(ip) = headers
                .get("x-forwarded-for")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(',').next())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                return ip;
            }
            "testclient".to_string()
        }
    }
}

pub fn client_ip(parts: &Parts) -> String {
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0);
    client_ip_from(peer, &parts.headers)
}

pub async fn check_login_rate(
    state: &AppState,
    bucket: &str,
    scope: &str,
    limit: i64,
    window: u64,
) -> Result<(), Response> {
    let key = format!("ratelimit:{bucket}:{scope}");
    let count = match state.redis.incr_ex_result(&key, window).await {
        Ok(c) => c,
        Err(err) => {
            tracing::error!(bucket, error = %err, "rate limiter redis unavailable");
            return Err(json(
                StatusCode::SERVICE_UNAVAILABLE,
                &json!({"error": "rate_limit_unavailable", "detail": "Service temporarily unavailable"}),
            ));
        }
    };
    if count > limit {
        let msg = i18n::t("common.rate_limit", &[]);
        return Err(json(StatusCode::TOO_MANY_REQUESTS, &json!({"detail": msg})));
    }
    Ok(())
}

pub async fn check_user_rate(
    state: &AppState,
    username: &str,
    bucket: &str,
    limit: i64,
    window: u64,
) -> Result<(), Response> {
    check_login_rate(state, bucket, username, limit, window).await
}

/// Extractor for session-guarded API routes: `{"error":"unauthenticated"}` 401.
pub struct Authed {
    pub username: String,
}

impl FromRequestParts<Arc<AppState>> for Authed {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        match session_from_headers(state, &parts.headers) {
            Some(username) => Ok(Authed { username }),
            None => Err(json(
                StatusCode::UNAUTHORIZED,
                &json!({"error": "unauthenticated"}),
            )),
        }
    }
}

/// Page guard: HTML GET -> 302 /login?next=...; other -> 401 detail.
pub fn require_page_auth(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
    path: &str,
    query: Option<&str>,
) -> Result<String, Response> {
    if let Some(user) = session_from_headers(state, headers) {
        return Ok(user);
    }
    if *method == Method::GET
        && headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.contains("text/html"))
            .unwrap_or(false)
    {
        let mut next = path.to_string();
        if let Some(q) = query {
            if !q.is_empty() {
                next.push('?');
                next.push_str(q);
            }
        }
        let location = if next.is_empty() || next == "/" {
            "/login".to_string()
        } else {
            format!(
                "/login?{}",
                url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("next", &next)
                    .finish()
            )
        };
        return Err(redirect(StatusCode::FOUND, &location));
    }
    Err(json(
        StatusCode::UNAUTHORIZED,
        &json!({"detail": "Not authenticated"}),
    ))
}

pub fn short_rate_key(value: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(value.as_bytes());
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn passkey_rp(state: &AppState) -> Option<passkey_service::RelyingParty> {
    let cfg = crate::effective_web_config(state);
    passkey_service::relying_party(Some(&cfg.public_origin))
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/login", get(login_page).post(login_submit))
        .route("/login/2fa", get(login_2fa_page).post(login_2fa_submit))
        .route("/login/passkey/options", post(login_passkey_options))
        .route("/login/passkey/verify", post(login_passkey_verify))
        .route("/logout", post(logout))
}

async fn login_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if session_from_headers(&state, &headers).is_some() {
        return redirect(StatusCode::FOUND, "/");
    }
    let lang = current_lang(&state).await;
    let next = safe_next(q.get("next").map(String::as_str));
    let body = templates::render_login(&lang, &next, passkey_rp(&state).is_some(), None);
    html(StatusCode::OK, body)
}

async fn login_submit(
    State(state): State<Arc<AppState>>,
    ConnectInfoOrParts(ip): ConnectInfoOrParts,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_login_rate(&state, "login", &ip, 10, 300).await {
        return resp;
    }
    let form = parse_form_body(&body);
    let lang = current_lang(&state).await;
    let (Some(username), Some(password)) = (form.get("username"), form.get("password")) else {
        return json(
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!({"detail": [{"type": "missing", "loc": ["body", "username"], "msg": "Field required"}]}),
        );
    };
    let next = safe_next(form.get("next").map(String::as_str));
    let live_cfg = crate::effective_web_config(&state);
    let cfg = &live_cfg;
    let valid = if username == &cfg.auth_username {
        passwords::verify_password_async(password.clone(), Some(cfg.auth_password_hash.clone()))
            .await
    } else {
        passwords::verify_password_dummy_async(password.clone()).await
    };
    if !valid {
        let body = templates::render_login(
            &lang,
            &next,
            passkey_rp(&state).is_some(),
            Some(&i18n::t("login.error.bad_credentials", &[])),
        );
        return html(StatusCode::OK, body);
    }
    // Fail closed: a transient database failure must never downgrade a
    // 2FA-enabled account to a password-only session.
    let twofa_enabled = {
        let mut conn = match state.db.acquire().await {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("2FA state lookup failed (db acquire): {e}");
                return json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({"detail": "Internal Server Error"}),
                );
            }
        };
        match twofa_service::get_state(&mut conn).await {
            Ok(s) => s.enabled(),
            Err(e) => {
                tracing::error!("2FA state lookup failed: {e}");
                return json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({"detail": "Internal Server Error"}),
                );
            }
        }
    };
    if twofa_enabled {
        let token = match vitals_security::create_pending_2fa(&cfg.session_secret, username) {
            Ok(t) => t,
            Err(_) => {
                return json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({"detail": "token error"}),
                )
            }
        };
        let encoded = url::form_urlencoded::byte_serialize(next.as_bytes()).collect::<String>();
        let mut resp = redirect(StatusCode::SEE_OTHER, &format!("/login/2fa?next={encoded}"));
        set_pending_cookie(&state, &mut resp, &token);
        return resp;
    }
    match vitals_security::create_session(&cfg.session_secret, username) {
        Ok(token) => {
            let mut resp = redirect(StatusCode::SEE_OTHER, &next);
            set_session_cookie(&state, &mut resp, &token);
            resp
        }
        Err(_) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"detail": "token error"}),
        ),
    }
}

/// Helper extractor giving us the client IP without requiring ConnectInfo in tests.
pub struct ConnectInfoOrParts(pub String);

impl<S> FromRequestParts<S> for ConnectInfoOrParts
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(ConnectInfoOrParts(client_ip(parts)))
    }
}

async fn login_2fa_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if pending_twofa_from_headers(&state, &headers).is_none() {
        return redirect(StatusCode::FOUND, "/login");
    }
    let lang = current_lang(&state).await;
    let next = safe_next(q.get("next").map(String::as_str));
    html(
        StatusCode::OK,
        templates::render_login_2fa(&lang, &next, None),
    )
}

async fn login_2fa_submit(
    State(state): State<Arc<AppState>>,
    ConnectInfoOrParts(ip): ConnectInfoOrParts,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let lang = current_lang(&state).await;
    let form = parse_form_body(&body);
    let Some(code) = form.get("code") else {
        return json(
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!({"detail": [{"type": "missing", "loc": ["body", "code"], "msg": "Field required"}]}),
        );
    };
    let next = safe_next(form.get("next").map(String::as_str));
    let Some(username) = pending_twofa_from_headers(&state, &headers) else {
        return redirect(StatusCode::SEE_OTHER, "/login");
    };
    let pending_hash = short_rate_key(
        get_cookie(&headers, PENDING_2FA_COOKIE)
            .as_deref()
            .unwrap_or(""),
    );
    if let Err(resp) = check_login_rate(&state, "login_2fa_ip", &ip, 30, 300).await {
        return resp;
    }
    if let Err(resp) = check_login_rate(
        &state,
        "login_2fa_token",
        &format!("{ip}:{pending_hash}"),
        10,
        300,
    )
    .await
    {
        return resp;
    }
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(_) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"detail": "db error"}),
            )
        }
    };
    let st = match twofa_service::get_state(&mut conn).await {
        Ok(s) => s,
        Err(_) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"detail": "db error"}),
            )
        }
    };
    let step = if st.enabled() {
        twofa_service::verify_code(st.secret.as_deref(), code)
    } else {
        None
    };
    let ok = match step {
        Some(step) => twofa_service::consume_step(Some(&state.redis), step).await,
        None => false,
    };
    if !ok {
        let body =
            templates::render_login_2fa(&lang, &next, Some(&i18n::t("login.error.bad_code", &[])));
        return html(StatusCode::OK, body);
    }
    let cfg = crate::effective_web_config(&state);
    match vitals_security::create_session(&cfg.session_secret, &username) {
        Ok(token) => {
            let mut resp = redirect(StatusCode::SEE_OTHER, &next);
            set_session_cookie(&state, &mut resp, &token);
            clear_pending_cookie(&state, &mut resp);
            resp
        }
        Err(_) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"detail": "token error"}),
        ),
    }
}

fn passkey_refused(state: &AppState, code: &str, status: StatusCode) -> Response {
    let mut resp = json(status, &json!({"error": code}));
    clear_passkey_cookie(state, &mut resp);
    resp
}

async fn login_passkey_options(
    State(state): State<Arc<AppState>>,
    ConnectInfoOrParts(ip): ConnectInfoOrParts,
) -> Response {
    if let Err(resp) = check_login_rate(&state, "login_passkey_options", &ip, 30, 300).await {
        return resp;
    }
    let Some(rp) = passkey_rp(&state) else {
        return passkey_refused(&state, "unavailable", StatusCode::NOT_FOUND);
    };
    let (options, challenge) = passkey_service::authentication_options(&rp);
    let ceremony_id =
        match passkey_service::start_ceremony(&state.redis, passkey_service::LOGIN, &challenge)
            .await
        {
            Ok(id) => id,
            Err(_) => {
                return passkey_refused(&state, "unavailable", StatusCode::SERVICE_UNAVAILABLE)
            }
        };
    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(options))
        .unwrap_or_else(|_| Response::new(axum::body::Body::empty()));
    set_passkey_cookie(&state, &mut resp, &ceremony_id);
    resp
}

async fn login_passkey_verify(
    State(state): State<Arc<AppState>>,
    ConnectInfoOrParts(ip): ConnectInfoOrParts,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_login_rate(&state, "login_passkey", &ip, 10, 300).await {
        return resp;
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return json(
                StatusCode::UNPROCESSABLE_ENTITY,
                &json!({"detail": [{"type": "json_invalid", "loc": ["body"], "msg": "JSON decode error"}]}),
            )
        }
    };
    let Some(credential) = payload
        .as_object()
        .and_then(|obj| obj.get("credential"))
        .filter(|v| v.is_object())
        .cloned()
    else {
        return json(
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!({"detail": [{"type": "missing", "loc": ["body", "credential"], "msg": "Field required"}]}),
        );
    };
    if payload
        .get("next")
        .is_some_and(|v| !v.is_null() && !v.is_string())
    {
        return json(
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!({"detail": [{"type": "string_type", "loc": ["body", "next"], "msg": "Input should be a valid string"}]}),
        );
    }
    let Some(rp) = passkey_rp(&state) else {
        return passkey_refused(&state, "unavailable", StatusCode::NOT_FOUND);
    };
    let next = payload.get("next").and_then(|v| v.as_str());
    let cookie = get_cookie(&headers, PASSKEY_CEREMONY_COOKIE);
    let challenge = match passkey_service::take_ceremony(
        Some(&state.redis),
        cookie.as_deref(),
        passkey_service::LOGIN,
    )
    .await
    {
        Some(c) => c,
        None => return passkey_refused(&state, "expired", StatusCode::BAD_REQUEST),
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(_) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"detail": "db error"}),
            )
        }
    };
    match passkey_service::finish_authentication(&mut conn, &rp, &credential, &challenge).await {
        Ok(_) => {}
        Err(e) => {
            if e.is_internal() {
                tracing::error!("passkey auth internal error: {e}");
                return json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({"detail": "Internal Server Error"}),
                );
            }
            return passkey_refused(&state, e.code(), StatusCode::BAD_REQUEST);
        }
    }
    // The signature counter must be saved, or a cloned key would go unnoticed.
    if let Err(e) = conn.commit().await {
        tracing::error!("passkey auth commit failed: {e}");
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"detail": "Internal Server Error"}),
        );
    }
    let live_cfg = crate::effective_web_config(&state);
    let cfg = &live_cfg;
    let token = match vitals_security::create_session(&cfg.session_secret, &cfg.auth_username) {
        Ok(t) => t,
        Err(_) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"detail": "token error"}),
            )
        }
    };
    let mut resp = json(StatusCode::OK, &json!({"redirect": safe_next(next)}));
    set_session_cookie(&state, &mut resp, &token);
    clear_pending_cookie(&state, &mut resp);
    clear_passkey_cookie(&state, &mut resp);
    resp
}

async fn logout(State(state): State<Arc<AppState>>) -> Response {
    let mut resp = redirect(StatusCode::SEE_OTHER, "/login");
    clear_session_cookie(&state, &mut resp);
    clear_pending_cookie(&state, &mut resp);
    clear_passkey_cookie(&state, &mut resp);
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderValue, Request};

    fn parts(peer: Option<&str>, headers: &[(&str, &str)]) -> Parts {
        let mut builder = Request::builder().uri("/login");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut req = builder.body(()).expect("request");
        if let Some(peer) = peer {
            req.extensions_mut().insert(ConnectInfo(
                peer.parse::<SocketAddr>().expect("peer socket addr"),
            ));
        }
        let (parts, _) = req.into_parts();
        parts
    }

    #[test]
    fn loopback_proxy_uses_distinct_forwarded_clients() {
        let a = client_ip(&parts(
            Some("127.0.0.1:40000"),
            &[("x-forwarded-for", "203.0.113.10")],
        ));
        let b = client_ip(&parts(
            Some("127.0.0.1:40001"),
            &[("x-forwarded-for", "203.0.113.11")],
        ));
        assert_eq!(a, "203.0.113.10");
        assert_eq!(b, "203.0.113.11");
        assert_ne!(a, b, "clients behind Caddy must not share one rate key");

        let ipv6 = client_ip(&parts(
            Some("[::1]:40000"),
            &[("x-forwarded-for", "2001:db8:1::5")],
        ));
        assert_eq!(ipv6, "2001:db8:1::5");
    }

    #[test]
    fn untrusted_peer_cannot_spoof_forwarded_headers() {
        let ip = client_ip(&parts(
            Some("198.51.100.20:5555"),
            &[
                ("x-forwarded-for", "203.0.113.10"),
                ("x-real-ip", "203.0.113.11"),
            ],
        ));
        assert_eq!(ip, "198.51.100.20");
    }

    #[test]
    fn forwarding_chain_skips_trusted_hops_and_spoofed_prefix() {
        // Attacker sends "1.1.1.1"; Caddy appends the real client 203.0.113.5.
        let spoofed = client_ip(&parts(
            Some("127.0.0.1:40000"),
            &[("x-forwarded-for", "1.1.1.1, 203.0.113.5")],
        ));
        assert_eq!(spoofed, "203.0.113.5");
        // Extra loopback/trusted proxy hops on the right are skipped.
        let chained = client_ip_from(Some("127.0.0.1:40000".parse().unwrap()), &{
            let mut h = HeaderMap::new();
            h.insert(
                "x-forwarded-for",
                HeaderValue::from_static("203.0.113.5, 127.0.0.1"),
            );
            h
        });
        assert_eq!(chained, "203.0.113.5");
    }

    #[test]
    fn empty_or_garbage_forwarded_header_falls_back_to_peer() {
        for headers in [
            &[("x-forwarded-for", "")][..],
            &[("x-forwarded-for", " , , ")][..],
            &[("x-forwarded-for", "not-an-ip, ???")][..],
            &[("x-real-ip", "also-garbage")][..],
        ] {
            let ip = client_ip(&parts(Some("127.0.0.1:40000"), headers));
            assert!(!ip.is_empty());
            assert_eq!(ip, "127.0.0.1", "headers: {headers:?}");
        }
        // Garbage mixed with a valid client address still resolves the client.
        let mixed = client_ip(&parts(
            Some("127.0.0.1:40000"),
            &[("x-forwarded-for", "garbage, 203.0.113.9")],
        ));
        assert_eq!(mixed, "203.0.113.9");
    }

    #[test]
    fn x_real_ip_is_used_when_xff_missing() {
        let ip = client_ip(&parts(
            Some("127.0.0.1:40000"),
            &[("x-real-ip", "203.0.113.42")],
        ));
        assert_eq!(ip, "203.0.113.42");
    }

    #[tokio::test]
    async fn anonymous_flood_on_2fa_does_not_lock_out_valid_pending_session() {
        let state = crate::test_support::test_state().await;
        let app = crate::build_app(state.clone());
        let pending = vitals_security::create_pending_2fa(
            &state.web_config.session_secret,
            &state.web_config.auth_username,
        )
        .expect("pending token");
        for _ in 0..15 {
            let (status, _, _) = crate::test_support::send(
                &app,
                Method::POST,
                "/login/2fa",
                Some(axum::body::Body::from("code=000000")),
                &[("content-type", "application/x-www-form-urlencoded")],
            )
            .await;
            assert_eq!(status, StatusCode::SEE_OTHER);
        }
        let cookie = format!("{PENDING_2FA_COOKIE}={pending}");
        let (status, _, _) = crate::test_support::send(
            &app,
            Method::POST,
            "/login/2fa",
            Some(axum::body::Body::from("code=000000")),
            &[
                ("content-type", "application/x-www-form-urlencoded"),
                ("cookie", cookie.as_str()),
            ],
        )
        .await;
        assert_ne!(status, StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn without_connect_info_keeps_legacy_fallback() {
        assert_eq!(client_ip(&parts(None, &[])), "testclient");
        assert_eq!(
            client_ip(&parts(
                None,
                &[("x-forwarded-for", "203.0.113.1, 10.0.0.1")]
            )),
            "203.0.113.1"
        );
    }
}
