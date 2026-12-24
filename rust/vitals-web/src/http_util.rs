//! Response, cookie and request helpers shared by routers.

use axum::body::Body;
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde_json::Value;

fn build_error_fallback() -> Response {
    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"error":"internal_error"}"#))
        .unwrap_or_else(|_| {
            let mut r = Response::new(Body::from(r#"{"error":"internal_error"}"#));
            *r.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            r
        })
}

pub fn json(status: StatusCode, body: &Value) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"null".to_vec());
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| build_error_fallback())
}

pub fn json_ok(body: &Value) -> Response {
    json(StatusCode::OK, body)
}

pub fn html(status: StatusCode, body: String) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Body::from(body))
        .unwrap_or_else(|_| build_error_fallback())
}

pub fn plain(status: StatusCode, body: impl Into<String>) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(body.into()))
        .unwrap_or_else(|_| build_error_fallback())
}

pub fn empty(status: StatusCode) -> Response {
    Response::builder()
        .status(status)
        .body(Body::empty())
        .unwrap_or_else(|_| build_error_fallback())
}

pub fn redirect(status: StatusCode, location: &str) -> Response {
    Response::builder()
        .status(status)
        .header(header::LOCATION, location)
        .body(Body::empty())
        .unwrap_or_else(|_| build_error_fallback())
}

pub fn append_cookie(resp: &mut Response, cookie: &str) {
    if let Ok(v) = HeaderValue::from_str(cookie) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
}

pub fn cookie_header(
    name: &str,
    value: &str,
    max_age: Option<i64>,
    path: &str,
    secure: bool,
    http_only: bool,
    same_site: &str,
) -> String {
    let mut parts = vec![format!("{name}={value}")];
    if let Some(age) = max_age {
        parts.push(format!("Max-Age={age}"));
    }
    parts.push(format!("Path={path}"));
    if http_only {
        parts.push("HttpOnly".to_string());
    }
    if secure {
        parts.push("Secure".to_string());
    }
    if !same_site.is_empty() {
        let s = match same_site.to_ascii_lowercase().as_str() {
            "strict" => "strict",
            "none" => "none",
            _ => "lax",
        };
        parts.push(format!("SameSite={s}"));
    }
    parts.join("; ")
}

pub fn delete_cookie_header(name: &str, path: &str, secure: bool, same_site: &str) -> String {
    let s = match same_site.to_ascii_lowercase().as_str() {
        "strict" => "Strict",
        "none" => "None",
        _ => "Lax",
    };
    let secure_attr = if secure { "; Secure" } else { "" };
    format!(
        "{name}=; Max-Age=0; expires=Thu, 01 Jan 1970 00:00:00 GMT; Path={path}; HttpOnly{secure_attr}; SameSite={s}"
    )
}

pub fn get_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for hv in headers.get_all(header::COOKIE).iter() {
        if let Ok(raw) = hv.to_str() {
            for part in raw.split(';') {
                let part = part.trim();
                if let Some((k, v)) = part.split_once('=') {
                    if k.trim() == name {
                        return Some(v.trim().to_string());
                    }
                }
            }
        }
    }
    None
}

pub fn safe_next(next: Option<&str>) -> String {
    vitals_security::safe_next(next)
}

pub fn parse_form_body(bytes: &[u8]) -> std::collections::HashMap<String, String> {
    url::form_urlencoded::parse(bytes)
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub fn query_params(query: Option<&str>) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    if let Some(q) = query {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            out.insert(k.to_string(), v.to_string());
        }
    }
    out
}

/// Convert a dict key from snake_case to lowerCamelCase (Pydantic `to_camel`).
pub fn to_camel_key(key: &str) -> String {
    let mut out = String::new();
    let mut upper = false;
    for ch in key.chars() {
        if ch == '_' {
            upper = true;
        } else if upper {
            out.extend(ch.to_uppercase());
            upper = false;
        } else {
            out.push(ch);
        }
    }
    if out.is_empty() {
        return key.to_string();
    }
    let mut chars = out.chars();
    let first = chars.next().unwrap_or_default().to_ascii_lowercase();
    format!("{first}{}", chars.as_str())
}

/// Convert a dict key from camelCase (or any case) to snake_case.
pub fn to_snake_key(key: &str) -> String {
    let mut out = String::new();
    for (i, ch) in key.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else if ch == '-' || ch == ' ' {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn camelize_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(to_camel_key(k), camelize_keys(v));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(camelize_keys).collect()),
        other => other.clone(),
    }
}

pub fn snakeize_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(to_snake_key(k), snakeize_keys(v));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(snakeize_keys).collect()),
        other => other.clone(),
    }
}

/// Parse a JSON request body into a normalized snake_case object; supports
/// both camelCase and snake_case inputs for CamelModel endpoints.
pub fn parse_json_object(bytes: &[u8]) -> Result<serde_json::Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(map)) => {
            let normalized = snakeize_keys(&Value::Object(map));
            match normalized {
                Value::Object(m) => Ok(m),
                _ => Ok(serde_json::Map::new()),
            }
        }
        Ok(_) => Err(json(
            StatusCode::UNPROCESSABLE_ENTITY,
            &serde_json::json!({"detail": [{"type": "model_attributes_type", "loc": ["body"], "msg": "Input should be a valid dictionary or object"}]}),
        )),
        Err(_) => Err(json(
            StatusCode::UNPROCESSABLE_ENTITY,
            &serde_json::json!({"detail": [{"type": "json_invalid", "loc": ["body"], "msg": "JSON decode error"}]}),
        )),
    }
}

pub fn no_content() -> Response {
    empty(StatusCode::NO_CONTENT)
}

pub fn internal_error(message: &str) -> Response {
    json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &serde_json::json!({"detail": message}),
    )
}

pub fn unprocessable(detail: &str) -> Response {
    json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &serde_json::json!({"detail": [{"type": "missing", "loc": ["query"], "msg": detail}]}),
    )
}

pub fn query_str(params: &std::collections::HashMap<String, String>, key: &str) -> Option<String> {
    params
        .get(key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn query_i64(params: &std::collections::HashMap<String, String>, key: &str) -> Option<i64> {
    params.get(key).and_then(|s| s.trim().parse::<i64>().ok())
}
