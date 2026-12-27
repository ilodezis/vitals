//! SPA shell routes, module gates and legacy address redirects.

use axum::extract::{Path, State};
use axum::http::header::HeaderMap;
use axum::http::{Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use std::sync::Arc;
use vitals_runtime::AppState;
use vitals_settings::modules_service;

use crate::auth::require_page_auth;
use crate::http_util::{json, redirect};
use crate::static_files::serve_spa_shell;

pub const SPA_SCREENS: &[(&str, Option<&str>)] = &[
    ("/today", None),
    ("/more", None),
    ("/weight", None),
    ("/weight/measures", None),
    ("/recovery", None),
    ("/recovery/sleep", None),
    ("/recovery/nights", None),
    ("/workouts", Some("hevy")),
    ("/nutrition", Some("nutrition")),
    ("/glp1", Some("glp1")),
    ("/hrt", Some("hrt")),
    ("/medical", None),
    ("/genetics", Some("genetics")),
    ("/supplements", Some("supplements")),
    ("/skincare", Some("skincare")),
    ("/interactions", Some("interactions")),
    ("/signals", Some("signals")),
    ("/environment", Some("environment")),
    ("/timeline", Some("timeline")),
    ("/reports", None),
    ("/charts", None),
    ("/share", None),
    ("/settings", None),
];

pub fn router() -> Router<Arc<AppState>> {
    let mut r = Router::new();
    for (path, module) in SPA_SCREENS {
        let p = path.to_string();
        let m = module.map(|s| s.to_string());
        r = r.route(
            path,
            get(
                move |st: State<Arc<AppState>>, headers: HeaderMap, uri: Uri| {
                    let p = p.clone();
                    let m = m.clone();
                    async move { screen_handler(st, headers, uri, p, m).await }
                },
            ),
        );
    }
    // `/recovery/sleep/{on_date}`
    r = r.route(
        "/recovery/sleep/{on_date}",
        get(
            |st: State<Arc<AppState>>, headers: HeaderMap, uri: Uri| async move {
                screen_handler(st, headers, uri, "/recovery/sleep".to_string(), None).await
            },
        ),
    );
    r.route("/app", get(app_root))
        .route("/app/", get(app_root))
        .route("/app/{*path}", get(app_path))
        .route("/recovery/activities", get(recovery_activities_redirect))
        .route("/garmin", get(garmin_root))
        .route("/garmin/{*path}", get(garmin_path))
        .route("/hevy", get(hevy_root))
        .route("/labs", get(labs_root))
}

async fn screen_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
    path: String,
    module: Option<String>,
) -> Response {
    if let Err(resp) = require_page_auth(&state, &Method::GET, &headers, &path, uri.query()) {
        return resp;
    }
    if let Some(key) = module {
        let enabled = match state.db.acquire().await {
            Ok(mut conn) => {
                let em = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
                em.get(&key).copied().unwrap_or(false)
            }
            Err(err) => {
                tracing::error!("spa module gate db acquire failed: {err}");
                return crate::http_util::plain(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Service Unavailable",
                );
            }
        };
        if !enabled {
            let accept_html = headers
                .get(axum::http::header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.contains("text/html"))
                .unwrap_or(false);
            if accept_html {
                return redirect(StatusCode::SEE_OTHER, "/today");
            }
            return json(
                StatusCode::NOT_FOUND,
                &serde_json::json!({"detail": format!("Module '{key}' is disabled")}),
            );
        }
    }
    serve_spa_shell(&state).await
}

fn encode_path_preserving_slashes(path: &str) -> String {
    let mut out = String::new();
    for b in path.bytes() {
        let ch = b as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~' | '/') {
            out.push(ch);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn moved(uri: &Uri, target: String) -> Response {
    let full = match uri.query() {
        Some(q) => format!("{target}?{q}"),
        None => target,
    };
    redirect(StatusCode::MOVED_PERMANENTLY, &full)
}

async fn app_root(State(state): State<Arc<AppState>>, headers: HeaderMap, uri: Uri) -> Response {
    if let Err(r) = require_page_auth(&state, &Method::GET, &headers, "/app", uri.query()) {
        return r;
    }
    moved(&uri, "/today".to_string())
}

async fn app_path(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
    Path(path): Path<String>,
) -> Response {
    if let Err(r) = require_page_auth(&state, &Method::GET, &headers, "/app", uri.query()) {
        return r;
    }
    let stripped = path.trim_start_matches('/');
    moved(
        &uri,
        format!("/{}", encode_path_preserving_slashes(stripped)),
    )
}

async fn garmin_root(State(state): State<Arc<AppState>>, headers: HeaderMap, uri: Uri) -> Response {
    if let Err(r) = require_page_auth(&state, &Method::GET, &headers, "/garmin", uri.query()) {
        return r;
    }
    moved(&uri, "/recovery".to_string())
}

async fn garmin_path(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
    Path(path): Path<String>,
) -> Response {
    if let Err(r) = require_page_auth(&state, &Method::GET, &headers, "/garmin", uri.query()) {
        return r;
    }
    let stripped = path.trim_start_matches('/');
    moved(
        &uri,
        format!("/recovery/{}", encode_path_preserving_slashes(stripped)),
    )
}

async fn recovery_activities_redirect(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(r) = require_page_auth(
        &state,
        &Method::GET,
        &headers,
        "/recovery/activities",
        uri.query(),
    ) {
        return r;
    }
    moved(&uri, "/workouts".to_string())
}

async fn labs_root(State(state): State<Arc<AppState>>, headers: HeaderMap, uri: Uri) -> Response {
    if let Err(r) = require_page_auth(&state, &Method::GET, &headers, "/labs", uri.query()) {
        return r;
    }
    moved(&uri, "/medical".to_string())
}

async fn hevy_root(State(state): State<Arc<AppState>>, headers: HeaderMap, uri: Uri) -> Response {
    if let Err(r) = require_page_auth(&state, &Method::GET, &headers, "/hevy", uri.query()) {
        return r;
    }
    moved(&uri, "/workouts".to_string())
}
