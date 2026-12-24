//! Vitals HTTP server: axum app with auth, security middleware, API, SPA shell,
//! static/uploads, health, OAuth, public report, external API, Telegram webhook
//! and the mounted MCP endpoint.

pub mod api;
pub mod api_errors;
pub mod auth;
pub mod external;
pub mod health;
pub mod http_util;
pub mod middleware;
pub mod oauth;
pub mod pages;
pub mod public_report;
pub mod spa;
pub mod static_files;
pub mod telegram;
pub mod templates;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

use axum::routing::get;
use axum::Router;
use std::sync::Arc;
use vitals_core::config::WebConfig;
use vitals_mcp::server::TokenValidator;
use vitals_runtime::AppState;

struct AppTokenValidator {
    secret: String,
    client_id: String,
    agent_token: String,
}

fn runtime_value(key: &str, fallback: &str) -> String {
    vitals_core::runtime_settings::env(key)
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

/// Unix timestamp before which MCP access tokens were revoked by a password
/// change or MCP client-secret rotation (`VITALS_MCP_TOKENS_REVOKED_BEFORE`).
fn mcp_tokens_revoked_before() -> Option<i64> {
    vitals_core::runtime_settings::env("VITALS_MCP_TOKENS_REVOKED_BEFORE")
        .and_then(|raw| raw.trim().parse::<i64>().ok())
}

impl TokenValidator for AppTokenValidator {
    fn validate(&self, token: &str) -> bool {
        // Settings can rotate MCP credentials and the static agent token
        // without a restart; read the live values with the startup snapshot as
        // the fallback (tests construct state without process env).
        let secret = runtime_value("VITALS_SESSION_SECRET", &self.secret);
        let client_id = runtime_value("VITALS_MCP_CLIENT_ID", &self.client_id);
        let agent_token = runtime_value("VITALS_MCP_AGENT_TOKEN", &self.agent_token)
            .trim()
            .to_string();
        if vitals_security::validate_mcp_access_token(
            &secret,
            Some(token),
            &client_id,
            vitals_security::MCP_ACCESS_TOKEN_TTL,
        )
        .is_some()
        {
            // Revoked tokens are rejected by issuance time (strictly newer than
            // `revoked_before`, so tokens created earlier in the same second
            // are invalidated immediately). Unparseable timestamps fail closed.
            if let Some(revoked_before) = mcp_tokens_revoked_before() {
                match vitals_security::mcp_token_issued_at(token) {
                    Some(issued_at) if issued_at > revoked_before => {}
                    _ => return false,
                }
            }
            return true;
        }
        !agent_token.is_empty() && vitals_security::constant_time_eq_str(token, &agent_token)
    }
}

/// Web configuration with live runtime overrides from Settings applied on top
/// of the startup snapshot (password hash, MCP client credentials, etc.).
pub fn effective_web_config(state: &AppState) -> WebConfig {
    let mut cfg = state.web_config.clone();
    let overlay = |key: &str, slot: &mut String| {
        if let Some(v) = vitals_core::runtime_settings::env(key) {
            *slot = v;
        }
    };
    overlay("VITALS_AUTH_PASSWORD_HASH", &mut cfg.auth_password_hash);
    overlay("VITALS_AUTH_USERNAME", &mut cfg.auth_username);
    overlay("VITALS_SESSION_SECRET", &mut cfg.session_secret);
    overlay("VITALS_MCP_CLIENT_ID", &mut cfg.mcp_client_id);
    cfg.mcp_client_id = cfg.mcp_client_id.trim().to_string();
    overlay("VITALS_MCP_CLIENT_SECRET", &mut cfg.mcp_client_secret);
    overlay("VITALS_MCP_AGENT_TOKEN", &mut cfg.mcp_agent_token);
    cfg.mcp_agent_token = cfg.mcp_agent_token.trim().to_string();
    overlay("VITALS_EXTERNAL_API_TOKEN", &mut cfg.external_api_token);
    overlay("VITALS_PUBLIC_ORIGIN", &mut cfg.public_origin);
    cfg.public_origin = cfg.public_origin.trim().to_string();
    cfg
}

pub fn validator_from_config(cfg: &WebConfig) -> Arc<dyn TokenValidator> {
    Arc::new(AppTokenValidator {
        secret: cfg.session_secret.clone(),
        client_id: cfg.mcp_client_id.clone(),
        agent_token: cfg.mcp_agent_token.clone(),
    })
}

pub fn build_app(state: Arc<AppState>) -> Router {
    let cfg = effective_web_config(&state);
    if !vitals_security::is_strong_secret(&cfg.session_secret) {
        tracing::warn!(
            min_len = vitals_security::MIN_SECRET_LENGTH,
            "VITALS_SESSION_SECRET is shorter than recommended minimum length"
        );
    }
    let validator = validator_from_config(&cfg);
    let language_state = state.clone();
    let header_state = state.clone();
    let origin_state = state.clone();

    let router = Router::new()
        .route("/static/uploads/{*key}", get(static_files::serve_upload))
        .route("/static/{*path}", get(static_files::serve_static))
        .merge(pages::root_router())
        .merge(health::router())
        .merge(external::router())
        .merge(auth::router())
        .merge(oauth::router())
        .merge(telegram::router())
        .merge(public_report::router())
        .merge(public_report::download_router())
        .merge(spa::router())
        .nest("/api/v1", api::router())
        .merge(vitals_mcp::mcp_router(state.clone(), validator))
        .method_not_allowed_fallback(method_not_allowed)
        .fallback(pages::not_found_handler)
        .with_state(state);

    // Outermost -> innermost: finish writes (bounded), language context,
    // request timeout, gzip, security headers/cache, trailing-slash redirect,
    // CSRF origin check.
    router
        .layer(axum::middleware::from_fn_with_state(
            origin_state,
            middleware::origin_check,
        ))
        .layer(axum::middleware::from_fn(
            middleware::redirect_trailing_slash,
        ))
        .layer(axum::middleware::from_fn_with_state(
            header_state,
            middleware::security_headers,
        ))
        .layer(axum::middleware::from_fn(middleware::gzip_middleware))
        .layer(axum::middleware::from_fn(middleware::request_timeout))
        .layer(axum::middleware::from_fn_with_state(
            language_state,
            middleware::language_context,
        ))
        .layer(axum::middleware::from_fn(middleware::finish_writes))
}

async fn method_not_allowed() -> axum::response::Response {
    crate::http_util::json(
        axum::http::StatusCode::METHOD_NOT_ALLOWED,
        &serde_json::json!({"detail": "Method Not Allowed"}),
    )
}

pub async fn run_server(state: Arc<AppState>, host: &str, port: u16) -> Result<(), String> {
    let app = build_app(state);
    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("bind {addr}: {e}"))?;
    tracing::info!("Vitals listening on {addr}");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .map_err(|e| e.to_string())
}

/// Graceful shutdown for Ctrl-C and, on Unix, SIGTERM (sent by `docker stop`).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = ctrl_c => {},
                    _ = terminate.recv() => {},
                }
            }
            Err(_) => ctrl_c.await,
        }
    }
    #[cfg(not(unix))]
    {
        ctrl_c.await;
    }
}
