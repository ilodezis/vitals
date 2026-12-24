//! Shared HTTP safety helpers for third-party API clients.
//!
//! Every outbound API client disables redirects (so credentials in headers or
//! URL paths can never be replayed to another host), bounds what it reads from
//! the response body, and keeps secrets out of error strings that end up in
//! logs.

use reqwest::redirect::Policy;
use std::fmt::Write as _;
use std::time::Duration;
use url::Url;

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Build a `reqwest::Client` with bounded connect/request timeouts and no
/// redirect following, returning an error instead of falling back to defaults.
pub fn try_client_without_redirects(timeout: Duration) -> Result<reqwest::Client, reqwest::Error> {
    let connect_timeout = timeout.min(DEFAULT_CONNECT_TIMEOUT);
    reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(timeout)
        .redirect(Policy::none())
        .build()
}

/// Build a `reqwest::Client` with bounded connect/request timeouts and no
/// redirect following. Fails loudly instead of falling back to a client that
/// follows redirects or drops timeouts.
pub fn client_without_redirects(timeout: Duration) -> reqwest::Client {
    try_client_without_redirects(timeout).expect("failed to initialize HTTP client")
}

/// Validate a bare `http(s)://host[:port]` origin (no path, query, fragment,
/// or embedded credentials) and return it without a trailing slash.
pub fn validate_origin_url(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim();
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || parsed.path() != "/"
        || parsed.query().is_some_and(|value| !value.is_empty())
        || parsed.fragment().is_some_and(|value| !value.is_empty())
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(format!("{}://{authority}", parsed.scheme()))
}

/// RFC 3986 unreserved-safe percent-encoding for a single URL path segment.
pub fn encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[derive(Debug)]
pub enum CappedBodyError {
    Request(reqwest::Error),
    TooLarge { limit: usize },
}

/// Stream a response body into memory, aborting as soon as it exceeds `limit`.
///
/// `Content-Length` is checked first when present; chunked responses are
/// counted while reading so an oversized body is never fully buffered.
pub async fn read_response_capped(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, CappedBodyError> {
    if let Some(length) = response.content_length() {
        if length > limit as u64 {
            return Err(CappedBodyError::TooLarge { limit });
        }
    }
    let mut out: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(CappedBodyError::Request)? {
        if chunk.len() > limit.saturating_sub(out.len()) {
            return Err(CappedBodyError::TooLarge { limit });
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub async fn read_response_text_capped(
    response: reqwest::Response,
    limit: usize,
) -> Result<String, CappedBodyError> {
    let bytes = read_response_capped(response, limit).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Redact every non-empty secret from `text`.
pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    out
}

/// Render a `reqwest::Error` without its URL and with any secrets redacted.
///
/// The URL can contain credentials (Telegram puts the bot token in the path),
/// and the error text itself may echo response/request details.
pub fn sanitize_reqwest_error(error: reqwest::Error, secrets: &[&str]) -> String {
    let text = error.without_url().to_string();
    redact_secrets(&text, secrets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::{spawn_mock, MockResponse};
    use serde_json::json;

    #[tokio::test]
    async fn capped_reader_rejects_content_length_above_limit() {
        let mut server = spawn_mock(vec![MockResponse::json(200, "OK", "x".repeat(100))]).await;
        let response = reqwest::Client::new()
            .get(&server.base_url)
            .send()
            .await
            .expect("response");
        let err = read_response_capped(response, 10).await.unwrap_err();
        assert!(matches!(err, CappedBodyError::TooLarge { limit: 10 }));
        server.wait().await;
    }

    #[tokio::test]
    async fn capped_reader_rejects_streamed_body_without_content_length() {
        let mut server = spawn_mock(vec![
            MockResponse::json(200, "OK", "x".repeat(100)).without_content_length()
        ])
        .await;
        let response = reqwest::Client::new()
            .get(&server.base_url)
            .send()
            .await
            .expect("response");
        let err = read_response_capped(response, 10).await.unwrap_err();
        assert!(matches!(err, CappedBodyError::TooLarge { limit: 10 }));
        server.wait().await;

        let mut server = spawn_mock(vec![MockResponse::json(200, "OK", "hello")]).await;
        let response = reqwest::Client::new()
            .get(&server.base_url)
            .send()
            .await
            .expect("response");
        let text = read_response_text_capped(response, 10).await.unwrap();
        assert_eq!(text, "hello");
        server.wait().await;
    }

    #[tokio::test]
    async fn request_error_drops_url_and_redacts_secret_token() {
        let (_socket, addr) = crate::test_http::unreachable_endpoint();
        let url = format!("http://{addr}/botSUPER_SECRET_TOKEN/sendMessage");
        let error = reqwest::Client::new()
            .post(url)
            .json(&json!({"chat_id": "1"}))
            .send()
            .await
            .unwrap_err();
        let text = sanitize_reqwest_error(error, &["SUPER_SECRET_TOKEN"]);
        assert!(!text.contains("SUPER_SECRET_TOKEN"), "{text}");
        assert!(!text.contains(&addr.to_string()), "{text}");
    }

    #[test]
    fn redact_secrets_replaces_every_occurrence_and_ignores_empty() {
        assert_eq!(
            redact_secrets("token aaa and aaa", &["aaa", "", "bbb"]),
            "token [REDACTED] and [REDACTED]"
        );
    }
}
