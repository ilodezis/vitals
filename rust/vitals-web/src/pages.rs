//! Root redirect, branded 404 fallback and localization for error pages.

use axum::extract::State;
use axum::http::header::HeaderMap;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use std::sync::Arc;
use vitals_core::i18n;
use vitals_runtime::AppState;

use crate::http_util::{html, json, redirect};
use crate::templates;

pub fn root_router() -> Router<Arc<AppState>> {
    Router::new().route(
        "/",
        get(|| async { redirect(StatusCode::SEE_OTHER, "/today") }),
    )
}

pub async fn not_found_handler(
    State(_state): State<Arc<AppState>>,
    method: Method,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let path = uri.path().to_string();
    if path.starts_with("/api/") {
        return json(
            StatusCode::NOT_FOUND,
            &serde_json::json!({"error": "not_found"}),
        );
    }
    let accept_html = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("text/html"))
        .unwrap_or(false);
    if method == Method::GET && accept_html {
        let lang = i18n::current_lang();
        return html(StatusCode::NOT_FOUND, templates::render_404(&lang, &path));
    }
    json(
        StatusCode::NOT_FOUND,
        &serde_json::json!({"detail": "Not Found"}),
    )
}
