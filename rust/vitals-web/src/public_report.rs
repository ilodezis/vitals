//! Public doctor report routes: `GET/POST /r/{token}` (the only anonymous page
//! surface) and the owner's `GET /share/{id}/download`. Ported from
//! `web/routers/public_report.py` and `web/routers/share.py`.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use vitals_core::db::DbRowHelpers;
use vitals_platform::share_service;
use vitals_runtime::AppState;
use vitals_security::{passwords, REPORT_ACCESS_TTL};

use crate::auth::{current_lang, require_page_auth};
use crate::http_util::{
    append_cookie, cookie_header, get_cookie, html, json as json_resp, parse_form_body, redirect,
};
use crate::templates;

pub const REPORT_COOKIE: &str = "vitals_report";

/// CSP for a document with no scripts at all. Deliberately independent from
/// the app CSP.
pub const DOC_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src data:; form-action 'self'; base-uri 'none'; frame-ancestors 'none'";

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/r/{token}", get(open_report).post(unlock_report))
}

pub fn download_router() -> Router<Arc<AppState>> {
    Router::new().route("/share/{report_id}/download", get(download_report))
}

fn harden(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(DOC_CSP),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin"),
    );
    headers.insert(
        "x-robots-tag",
        HeaderValue::from_static("noindex, nofollow, noarchive"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn has_access(state: &AppState, headers: &HeaderMap, report_id: i64) -> bool {
    let cfg = crate::effective_web_config(state);
    let token = get_cookie(headers, REPORT_COOKIE);
    vitals_security::read_report_token(&cfg.session_secret, token.as_deref(), REPORT_ACCESS_TTL)
        == Some(report_id)
}

fn grant_access(state: &AppState, resp: &mut Response, report_id: i64) {
    let cfg = crate::effective_web_config(state);
    if let Ok(token) = vitals_security::create_report_token(&cfg.session_secret, report_id) {
        let c = cookie_header(
            REPORT_COOKIE,
            &token,
            Some(REPORT_ACCESS_TTL),
            "/r",
            cfg.cookie_secure,
            true,
            &cfg.cookie_samesite,
        );
        append_cookie(resp, &c);
    }
}

/// Render the frozen snapshot as a standalone HTML document. Shared by the
/// public link and the owner's download so both produce identical bytes.
pub fn render_document(
    row: &vitals_core::db::DbRow,
    path: &str,
    request_lang: &str,
    download: bool,
) -> String {
    let snapshot = row.opt_json("snapshot").unwrap_or(Value::Null);
    let lang = snapshot
        .get("lang")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(request_lang)
        .to_string();
    let mut ctx: BTreeMap<String, Value> = BTreeMap::new();
    ctx.insert(
        "report".to_string(),
        json!({
            "id": row.opt_int("id"),
            "note": row.opt_str("note"),
        }),
    );
    ctx.insert("snapshot".to_string(), snapshot.clone());
    ctx.insert(
        "blocks".to_string(),
        snapshot.get("blocks").cloned().unwrap_or_else(|| json!({})),
    );
    ctx.insert("download".to_string(), json!(download));
    templates::render_public_report(&lang, path, ctx)
}

fn gone(lang: &str, path: &str) -> Response {
    harden(html(
        StatusCode::NOT_FOUND,
        templates::render_share_gone(lang, path),
    ))
}

fn password_form(lang: &str, path: &str, error: bool) -> Response {
    let status = if error {
        StatusCode::UNAUTHORIZED
    } else {
        StatusCode::OK
    };
    harden(html(
        status,
        templates::render_share_password(lang, path, error),
    ))
}

async fn open_report(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let lang = current_lang(&state).await;
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(_) => {
            return harden(json_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"detail": "Internal Server Error"}),
            ))
        }
    };
    let row = match share_service::resolve_public(&mut conn, &token).await {
        Ok(Some(row)) => row,
        Ok(None) => return gone(&lang, uri.path()),
        Err(e) => {
            tracing::error!("public report lookup failed: {e}");
            return harden(json_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"detail": "Internal Server Error"}),
            ));
        }
    };
    let report_id = row.int("id").unwrap_or(0);
    if !has_access(&state, &headers, report_id) {
        return password_form(&lang, uri.path(), false);
    }
    let body = render_document(&row, uri.path(), &lang, false);
    harden(html(StatusCode::OK, body))
}

async fn unlock_report(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
    crate::auth::ConnectInfoOrParts(ip): crate::auth::ConnectInfoOrParts,
    _headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let lang = current_lang(&state).await;
    let token_hash = crate::auth::short_rate_key(&token);
    if let Err(resp) = crate::auth::check_login_rate(&state, "report_pw_ip", &ip, 40, 300).await {
        return harden(resp);
    }
    if let Err(resp) =
        crate::auth::check_login_rate(&state, "report_pw", &format!("{ip}:{token_hash}"), 20, 300)
            .await
    {
        return harden(resp);
    }
    let form = parse_form_body(&body);
    let Some(password) = form.get("password") else {
        return harden(json_resp(
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!({"detail": [{"type": "missing", "loc": ["body", "password"], "msg": "Field required"}]}),
        ));
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(_) => {
            return harden(json_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"detail": "Internal Server Error"}),
            ))
        }
    };
    let row = match share_service::resolve_public(&mut conn, &token).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            // Constant-time path for dead tokens: one dummy bcrypt verify.
            let _ = passwords::verify_password_dummy_async(password.clone()).await;
            return gone(&lang, uri.path());
        }
        Err(e) => {
            tracing::error!("public report lookup failed: {e}");
            return harden(json_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"detail": "Internal Server Error"}),
            ));
        }
    };
    let hash = row.opt_str("password_hash");
    if !passwords::verify_password_async(password.clone(), hash).await {
        return password_form(&lang, uri.path(), true);
    }
    let report_id = row.int("id").unwrap_or(0);
    if let Err(e) = share_service::register_open(&mut conn, report_id).await {
        tracing::error!("public report open registration failed: {e}");
    }
    if let Err(e) = conn.commit().await {
        tracing::error!("public report commit failed: {e}");
    }
    let mut resp = redirect(StatusCode::SEE_OTHER, &format!("/r/{token}"));
    grant_access(&state, &mut resp, report_id);
    harden(resp)
}

async fn download_report(
    State(state): State<Arc<AppState>>,
    Path(report_id): Path<i64>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(resp) = require_page_auth(&state, &method, &headers, uri.path(), uri.query()) {
        return resp;
    }
    let lang = current_lang(&state).await;
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(_) => {
            return json_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"detail": "Internal Server Error"}),
            )
        }
    };
    let row = match share_service::get_report(&mut conn, report_id).await {
        Ok(Some(row)) => row,
        Ok(None) => return redirect(StatusCode::SEE_OTHER, "/share"),
        Err(e) => {
            tracing::error!("report download lookup failed: {e}");
            return json_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"detail": "Internal Server Error"}),
            );
        }
    };
    let snapshot = row.opt_json("snapshot");
    if snapshot.is_none() {
        return redirect(StatusCode::SEE_OTHER, "/share");
    }
    let body = render_document(&row, uri.path(), &lang, true);
    let mut resp = html(StatusCode::OK, body);
    let headers = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&format!(
        "attachment; filename=\"vitals-report-{report_id}.html\""
    )) {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }
    headers.insert(
        "x-robots-tag",
        HeaderValue::from_static("noindex, nofollow"),
    );
    resp
}
