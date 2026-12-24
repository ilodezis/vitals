//! CSRF origin check, security/CSP headers, cache policy, and scoped gzip -
//! ported from `web/csrf.py` and `web/compression.py`.

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{Extensions, HeaderMap, Method, StatusCode, Version};
use axum::middleware::Next;
use axum::response::Response;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Semaphore;
use tower::{Service, ServiceExt};
use tower_http::compression::predicate::{Predicate, SizeAbove};
use tower_http::compression::Compression;
use vitals_runtime::AppState;
use vitals_settings::language_service;

pub const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; font-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'";
pub const OAUTH_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; font-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self' https:";

const MAX_IN_FLIGHT_WRITES: usize = 64;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

fn write_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| Semaphore::new(MAX_IN_FLIGHT_WRITES))
}

/// Finish a write whose client has gone away. Bounded by a semaphore so a flood
/// of slow mutating requests cannot spawn unbounded detached tasks.
///
/// Must stay outside `language_context`: the task-local language is bound inside it.
pub async fn finish_writes(req: Request, next: Next) -> Response {
    if matches!(
        *req.method(),
        Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
    ) {
        return next.run(req).await;
    }
    let Ok(permit) = write_semaphore().try_acquire() else {
        return crate::http_util::json(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({"error": "server_busy"}),
        );
    };
    let handle = tokio::spawn(async move {
        let _permit = permit;
        next.run(req).await
    });
    match handle.await {
        Ok(response) => response,
        Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
        Err(_) => crate::http_util::internal_error("Internal Server Error"),
    }
}

/// Cap standard HTTP request duration so stalled handlers cannot hold resources
/// indefinitely. Long-lived MCP streams and Telegram LLM webhooks are exempt.
pub async fn request_timeout(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if path.starts_with("/mcp") || path.starts_with("/tg/") {
        return next.run(req).await;
    }
    match tokio::time::timeout(REQUEST_TIMEOUT, next.run(req)).await {
        Ok(resp) => resp,
        Err(_) => crate::http_util::json(
            StatusCode::GATEWAY_TIMEOUT,
            &serde_json::json!({"error": "timeout"}),
        ),
    }
}

/// Resolve the UI language once per request and bind it to the Tokio task so
/// every handler/service sees the same language across awaits.
pub async fn language_context(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    // Python mounts MCP as a separate Starlette sub-app, so FastAPI's
    // UI-language dependency never runs for /mcp requests and MCP stays in the
    // default English locale (tools that want the owner's language read it
    // explicitly, e.g. get_today). Mirror that: do not let the UI language
    // leak into MCP tool output (timeline titles, recovery advice).
    if req.uri().path().starts_with("/mcp") {
        return vitals_core::i18n::with_lang("en".to_string(), next.run(req)).await;
    }
    let lang = match state.db.acquire().await {
        Ok(mut conn) => language_service::get_language(&mut conn, Some(&state.redis)).await,
        Err(_) => "en".to_string(),
    };
    vitals_core::i18n::with_lang(lang, next.run(req)).await
}

/// FastAPI's `redirect_slashes=True`: `/api/v1/foo/` redirects (307) to
/// `/api/v1/foo` preserving the query string. Other paths (notably `/mcp/`)
/// keep their exact trailing slash.
pub async fn redirect_trailing_slash(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if path.starts_with("/api/v1/") && path.ends_with('/') {
        let trimmed = path.trim_end_matches('/');
        let mut location = trimmed.to_string();
        if let Some(query) = req.uri().query() {
            location.push('?');
            location.push_str(query);
        }
        return Response::builder()
            .status(StatusCode::TEMPORARY_REDIRECT)
            .header(header::LOCATION, location)
            .body(Body::empty())
            .unwrap_or_else(|_| Response::new(Body::empty()));
    }
    next.run(req).await
}

fn normalized_origin(raw: &str) -> Option<(String, String, u16)> {
    let parsed = url::Url::parse(raw).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let port = parsed.port_or_known_default()?;
    Some((scheme, host, port))
}

fn normalized_host(host_header: &str, default_scheme: &str) -> Option<(String, String, u16)> {
    let trimmed = host_header.trim();
    if trimmed.is_empty()
        || trimmed.contains('@')
        || trimmed.contains('/')
        || trimmed.contains('?')
        || trimmed.contains('#')
    {
        return None;
    }
    normalized_origin(&format!("{default_scheme}://{trimmed}"))
}

fn forbidden_origin() -> Response {
    Response::builder()
        .status(StatusCode::FORBIDDEN)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from("Origin not allowed."))
        .unwrap_or_else(|_| crate::http_util::plain(StatusCode::FORBIDDEN, "Origin not allowed."))
}

pub async fn origin_check(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let method = req.method().clone();

    let exempt = path.starts_with("/mcp") || path.starts_with("/tg/") || path == "/oauth/token";
    if !exempt
        && !matches!(
            method,
            Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
        )
    {
        if req
            .headers()
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("cross-site"))
        {
            return forbidden_origin();
        }
        if let Some(origin) = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
        {
            let Some(origin_parts) = normalized_origin(origin.trim()) else {
                return forbidden_origin();
            };
            let cfg = crate::effective_web_config(&state);
            let peer_trusted = req
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ci| crate::auth::is_trusted_proxy(ci.0.ip()))
                .unwrap_or(false);
            let expected = if let Some(configured) = normalized_origin(cfg.public_origin.trim()) {
                Some(configured)
            } else {
                let host = req
                    .headers()
                    .get(header::HOST)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let forwarded_scheme = if peer_trusted {
                    req.headers()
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
                } else {
                    None
                };
                let expected_scheme = forwarded_scheme.as_deref().unwrap_or(&origin_parts.0);
                normalized_host(host, expected_scheme)
            };
            if expected.as_ref() != Some(&origin_parts) {
                return forbidden_origin();
            }
        }
    }
    next.run(req).await
}

pub async fn security_headers(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let cfg = crate::effective_web_config(&state);
    let mut resp = next.run(req).await;

    {
        let status = resp.status();
        let headers = resp.headers_mut();
        let csp = if path.starts_with("/oauth/authorize") {
            OAUTH_CSP
        } else {
            CSP
        };
        let defaults: [(&str, &str); 8] = [
            ("x-frame-options", "DENY"),
            ("content-security-policy", csp),
            ("x-content-type-options", "nosniff"),
            ("referrer-policy", "strict-origin-when-cross-origin"),
            ("x-robots-tag", "noindex, nofollow, noarchive"),
            (
                "permissions-policy",
                "camera=(), microphone=(), geolocation=()",
            ),
            ("cross-origin-opener-policy", "same-origin"),
            ("cross-origin-resource-policy", "same-origin"),
        ];
        for (name, value) in defaults {
            let hn = HeaderName::from_static(name);
            if !headers.contains_key(&hn) {
                if let Ok(hv) = HeaderValue::from_str(value) {
                    headers.insert(hn, hv);
                }
            }
        }
        if cfg.cookie_secure && !headers.contains_key(header::STRICT_TRANSPORT_SECURITY) {
            headers.insert(
                header::STRICT_TRANSPORT_SECURITY,
                HeaderValue::from_static("max-age=31536000; includeSubDomains"),
            );
        }

        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let cacheable = status == StatusCode::OK || status == StatusCode::NOT_MODIFIED;

        if cacheable && path.starts_with("/static/app/assets/") {
            headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
        } else if cacheable && path == "/static/app/sw.js" {
            headers.insert(
                HeaderName::from_static("service-worker-allowed"),
                HeaderValue::from_static("/"),
            );
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        } else if content_type.contains("text/html") {
            headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-store, no-cache, must-revalidate, max-age=0"),
            );
        } else if (content_type.contains("javascript") || content_type.contains("text/css"))
            && !headers.contains_key(header::CACHE_CONTROL)
        {
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        }
    }
    resp
}

fn header_accepts_gzip(headers: &HeaderMap) -> bool {
    let Some(raw) = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    for part in raw.split(',') {
        let mut pieces = part.split(';');
        let coding = pieces.next().unwrap_or("").trim().to_ascii_lowercase();
        if coding != "gzip" && coding != "*" {
            continue;
        }
        let mut allowed = true;
        for param in pieces {
            if let Some((name, value)) = param.split_once('=') {
                if name.trim().eq_ignore_ascii_case("q") {
                    allowed = value
                        .trim()
                        .parse::<f32>()
                        .map(|q| q > 0.0)
                        .unwrap_or(false);
                }
            }
        }
        if allowed {
            return true;
        }
    }
    false
}

/// Gzip `/api/` and `/static/app/` responses with tower-http's streaming
/// encoder (no whole-body buffering). Keeps the old 1024-byte threshold for
/// known-size bodies, skips 1xx/204/304, range and already-encoded responses,
/// and adds `Vary: Accept-Encoding` when compression applies.
pub async fn gzip_middleware(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let accepts_gzip = header_accepts_gzip(req.headers());
    let should_try = path.starts_with("/api/") || path.starts_with("/static/app/");
    if !should_try || !accepts_gzip {
        return next.run(req).await;
    }
    let status_filter =
        |status: StatusCode, _version: Version, headers: &HeaderMap, _extensions: &Extensions| {
            if status == StatusCode::NO_CONTENT
                || status == StatusCode::NOT_MODIFIED
                || status.is_informational()
            {
                return false;
            }
            !headers.contains_key(header::CONTENT_ENCODING)
                && !headers.contains_key(header::CONTENT_RANGE)
        };
    let predicate = status_filter.and(SizeAbove::new(1024));
    let mut compression = Compression::new(next)
        .gzip(true)
        .no_deflate()
        .no_br()
        .no_zstd()
        .compress_when(predicate);
    let response = match compression.ready().await {
        Ok(service) => service.call(req).await,
        Err(never) => match never {},
    };
    match response {
        Ok(resp) => resp.map(Body::new),
        Err(never) => match never {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use axum::http::Request;
    use axum::routing::get;
    use axum::Router;
    use flate2::read::GzDecoder;
    use futures::StreamExt;
    use std::io::Read;
    use std::time::Duration;

    fn response_with(status: StatusCode, body: Body, content_encoding: Option<&str>) -> Response {
        let mut builder = Response::builder().status(status);
        if let Some(enc) = content_encoding {
            builder = builder.header(header::CONTENT_ENCODING, enc);
        }
        builder.body(body).expect("response")
    }

    fn test_app() -> Router {
        Router::new()
            .route(
                "/api/v1/big",
                get(|| async { response_with(StatusCode::OK, Body::from("a".repeat(4096)), None) }),
            )
            .route(
                "/api/v1/small",
                get(|| async { response_with(StatusCode::OK, Body::from("tiny"), None) }),
            )
            .route(
                "/api/v1/no-content",
                get(|| async { response_with(StatusCode::NO_CONTENT, Body::empty(), None) }),
            )
            .route(
                "/api/v1/not-modified",
                get(|| async { response_with(StatusCode::NOT_MODIFIED, Body::empty(), None) }),
            )
            .route(
                "/api/v1/already-compressed",
                get(|| async {
                    response_with(StatusCode::OK, Body::from(vec![b'z'; 4096]), Some("br"))
                }),
            )
            .route(
                "/page/big",
                get(|| async { response_with(StatusCode::OK, Body::from("a".repeat(4096)), None) }),
            )
            .route(
                "/api/v1/stream",
                get(|| async {
                    let stream = futures::stream::iter(vec![Ok::<Bytes, std::io::Error>(
                        Bytes::from(vec![b'x'; 8192]),
                    )])
                    .chain(futures::stream::pending());
                    response_with(StatusCode::OK, Body::from_stream(stream), None)
                }),
            )
            .layer(axum::middleware::from_fn(gzip_middleware))
    }

    async fn send(
        app: &Router,
        path: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut builder = Request::builder().uri(path);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let req = builder.body(Body::empty()).expect("request");
        let resp = app.clone().oneshot(req).await.expect("response");
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap_or_default()
            .to_vec();
        (status, headers, body)
    }

    #[tokio::test]
    async fn compresses_large_api_response_streaming_and_decompresses() {
        let app = test_app();
        let (status, headers, body) =
            send(&app, "/api/v1/big", &[("accept-encoding", "gzip")]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get(header::CONTENT_ENCODING).unwrap(), "gzip");
        assert!(headers.get_all(header::VARY).iter().any(|v| v
            .to_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("accept-encoding")));
        assert!(headers.get(header::CONTENT_LENGTH).is_none());
        let mut decoded = String::new();
        GzDecoder::new(body.as_slice())
            .read_to_string(&mut decoded)
            .expect("valid gzip");
        assert_eq!(decoded, "a".repeat(4096));
    }

    #[tokio::test]
    async fn skips_small_unaccepted_compressed_and_non_api_responses() {
        let app = test_app();
        // Known-size body below threshold stays identity.
        let (_, headers, body) = send(&app, "/api/v1/small", &[("accept-encoding", "gzip")]).await;
        assert!(headers.get(header::CONTENT_ENCODING).is_none());
        assert_eq!(body, b"tiny");

        // No Accept-Encoding / gzip;q=0 -> identity.
        for accept in [None, Some("gzip;q=0"), Some("br")] {
            let headers_in: Vec<(&str, &str)> = accept
                .map(|v| vec![("accept-encoding", v)])
                .unwrap_or_default();
            let (_, headers, body) = send(&app, "/api/v1/big", &headers_in).await;
            assert!(
                headers.get(header::CONTENT_ENCODING).is_none(),
                "{accept:?}"
            );
            assert_eq!(body.len(), 4096);
        }

        // Already compressed response is passed through untouched.
        let (_, headers, body) = send(
            &app,
            "/api/v1/already-compressed",
            &[("accept-encoding", "gzip")],
        )
        .await;
        assert_eq!(headers.get(header::CONTENT_ENCODING).unwrap(), "br");
        assert_eq!(body.len(), 4096);

        // Non-/api/ and non-/static/app/ paths are out of scope.
        let (_, headers, _) = send(&app, "/page/big", &[("accept-encoding", "gzip")]).await;
        assert!(headers.get(header::CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn skips_204_304_and_informational_responses() {
        let app = test_app();
        for path in ["/api/v1/no-content", "/api/v1/not-modified"] {
            let (status, headers, _) = send(&app, path, &[("accept-encoding", "gzip")]).await;
            assert!(
                headers.get(header::CONTENT_ENCODING).is_none(),
                "{path}: unexpected compression for {status}"
            );
        }
    }

    #[tokio::test]
    async fn streams_body_without_buffering_whole_response() {
        let app = test_app();
        let req = Request::builder()
            .uri("/api/v1/stream")
            .header("accept-encoding", "gzip")
            .body(Body::empty())
            .unwrap();
        let resp = tokio::time::timeout(Duration::from_millis(500), app.oneshot(req))
            .await
            .expect("middleware must return headers before the stream ends")
            .expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_ENCODING).unwrap(),
            "gzip"
        );
    }
}
