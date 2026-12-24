//! Hevy public REST API client (workout events feed).

use crate::http::{
    client_without_redirects, read_response_text_capped, redact_secrets, sanitize_reqwest_error,
    CappedBodyError,
};
use serde_json::Value;
use std::time::Duration;
use vitals_core::config::CoreConfig;

const DEFAULT_TIMEOUT_SECONDS: u64 = 30;
const MAX_PAGE_SIZE: i64 = 10;
const DEFAULT_HEVY_BASE_URL: &str = "https://api.hevyapp.com";
pub const MAX_RESPONSE_BYTES: usize = 10 * 1024 * 1024;

#[derive(Debug, Clone, thiserror::Error)]
pub enum HevyError {
    #[error("VITALS_HEVY_API_KEY is not set")]
    NotConfigured,
    #[error("Hevy API {status_code}: {message}")]
    Api { status_code: u16, message: String },
    #[error("Hevy request failed: {0}")]
    Request(String),
}

impl HevyError {
    pub fn status_code(&self) -> Option<u16> {
        match self {
            HevyError::Api { status_code, .. } => Some(*status_code),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HevyConfig {
    pub api_key: String,
    pub base_url: String,
}

impl Default for HevyConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            base_url: DEFAULT_HEVY_BASE_URL.to_string(),
        }
    }
}

impl HevyConfig {
    pub fn from_core(core: &CoreConfig) -> Self {
        Self {
            api_key: core.hevy_api_key.clone(),
            base_url: if core.hevy_base_url.is_empty() {
                DEFAULT_HEVY_BASE_URL.to_string()
            } else {
                core.hevy_base_url.clone()
            },
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.api_key.is_empty()
    }
}

#[derive(Clone)]
pub struct HevyClient {
    config: HevyConfig,
    http: reqwest::Client,
}

impl HevyClient {
    pub fn new(config: HevyConfig) -> Self {
        let http = client_without_redirects(Duration::from_secs(DEFAULT_TIMEOUT_SECONDS));
        Self { config, http }
    }

    fn request_error(&self, error: reqwest::Error) -> HevyError {
        HevyError::Request(sanitize_reqwest_error(error, &[&self.config.api_key]))
    }

    pub fn from_config(core: &CoreConfig) -> Self {
        Self::new(HevyConfig::from_core(core))
    }

    pub fn config(&self) -> &HevyConfig {
        &self.config
    }

    pub fn is_configured(&self) -> bool {
        self.config.is_configured()
    }

    fn headers(&self) -> Result<reqwest::header::HeaderMap, HevyError> {
        if self.config.api_key.is_empty() {
            return Err(HevyError::NotConfigured);
        }
        let mut headers = reqwest::header::HeaderMap::new();
        let api_key = reqwest::header::HeaderValue::from_str(&self.config.api_key)
            .map_err(|_| HevyError::Request("invalid api-key header value".to_string()))?;
        let accept = reqwest::header::HeaderValue::from_static("application/json");
        headers.insert(reqwest::header::HeaderName::from_static("api-key"), api_key);
        headers.insert(reqwest::header::ACCEPT, accept);
        Ok(headers)
    }

    async fn get_value(&self, path: &str, params: &[(&str, String)]) -> Result<Value, HevyError> {
        let headers = self.headers()?;
        let url = format!("{}{}", self.config.base_url.trim_end_matches('/'), path);
        let response = self
            .http
            .get(&url)
            .headers(headers)
            .query(params)
            .send()
            .await
            .map_err(|e| self.request_error(e))?;
        let status = response.status().as_u16();
        let text = read_response_text_capped(response, MAX_RESPONSE_BYTES)
            .await
            .map_err(|e| match e {
                CappedBodyError::TooLarge { limit } => {
                    HevyError::Request(format!("Hevy response too large (max {} bytes)", limit))
                }
                CappedBodyError::Request(err) => self.request_error(err),
            })?;
        if status >= 300 {
            let message: String = redact_secrets(
                &text.chars().take(200).collect::<String>(),
                &[&self.config.api_key],
            );
            return Err(HevyError::Api {
                status_code: status,
                message,
            });
        }
        serde_json::from_str::<Value>(&text)
            .map_err(|e| HevyError::Request(format!("invalid JSON response: {e}")))
    }

    /// `GET /v1/workouts/count` -> `{"workout_count": n}` parsed as int.
    pub async fn workout_count(&self) -> Result<i64, HevyError> {
        let data = self.get_value("/v1/workouts/count", &[]).await?;
        parse_workout_count(&data)
            .ok_or_else(|| HevyError::Request("invalid workout_count in response".to_string()))
    }

    /// One page of workout events since `since` (ISO-8601). Returns the raw
    /// `{page, page_count, events}` envelope. `page_size` is clamped to 1..=10.
    pub async fn fetch_workout_events_page(
        &self,
        since: &str,
        page: i64,
        page_size: i64,
    ) -> Result<Value, HevyError> {
        let page_size = clamp_page_size(page_size);
        let params = [
            ("page", page.to_string()),
            ("pageSize", page_size.to_string()),
            ("since", since.to_string()),
        ];
        self.get_value("/v1/workouts/events", &params).await
    }

    /// Every workout event since `since`, walking all `page_count` pages.
    /// No page cap (a first sync from the epoch must reach the oldest workout);
    /// any failed page aborts the whole walk (never returns partial history).
    pub async fn fetch_workout_events(&self, since: &str) -> Result<Vec<Value>, HevyError> {
        let mut events: Vec<Value> = Vec::new();
        let mut page: i64 = 1;
        loop {
            let envelope = self
                .fetch_workout_events_page(since, page, MAX_PAGE_SIZE)
                .await?;
            let batch: Vec<Value> = envelope
                .get("events")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let batch_len = batch.len();
            events.extend(batch);
            let page_count = page_count_from(envelope.get("page_count"), page);
            if page >= page_count || batch_len == 0 {
                break;
            }
            page += 1;
        }
        Ok(events)
    }
}

pub fn clamp_page_size(page_size: i64) -> i64 {
    page_size.clamp(1, MAX_PAGE_SIZE)
}

fn parse_workout_count(data: &Value) -> Option<i64> {
    let Some(value) = data.get("workout_count") else {
        return Some(0);
    };
    match value {
        Value::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.trunc() as i64)
        }),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn page_count_from(value: Option<&Value>, current_page: i64) -> i64 {
    let Some(value) = value else {
        return current_page;
    };
    match value {
        Value::Number(number) => {
            let parsed = number.as_i64().unwrap_or_else(|| {
                number
                    .as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.trunc() as i64)
                    .unwrap_or(0)
            });
            if parsed > 0 {
                parsed
            } else {
                current_page
            }
        }
        Value::String(text) => {
            let parsed = text.trim().parse::<i64>().unwrap_or(0);
            if parsed > 0 {
                parsed
            } else {
                current_page
            }
        }
        Value::Bool(true) => 1,
        Value::Bool(false) | Value::Null => current_page,
        _ => current_page,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::{recorded, spawn_mock, MockResponse};

    fn mock_client(base_url: &str, key: &str) -> HevyClient {
        HevyClient::new(HevyConfig {
            api_key: key.to_string(),
            base_url: base_url.to_string(),
        })
    }

    #[test]
    fn page_size_is_clamped_to_hevy_limits() {
        assert_eq!(clamp_page_size(10), 10);
        assert_eq!(clamp_page_size(99), 10);
        assert_eq!(clamp_page_size(1), 1);
        assert_eq!(clamp_page_size(0), 1);
        assert_eq!(clamp_page_size(-5), 1);
    }

    #[test]
    fn parsing_helpers_match_python_tolerant_ints() {
        assert_eq!(parse_workout_count(&serde_json::json!({})), Some(0));
        assert_eq!(
            parse_workout_count(&serde_json::json!({"workout_count": 12})),
            Some(12)
        );
        assert_eq!(
            parse_workout_count(&serde_json::json!({"workout_count": "12"})),
            Some(12)
        );
        assert_eq!(
            parse_workout_count(&serde_json::json!({"workout_count": 12.9})),
            Some(12)
        );
        assert_eq!(
            parse_workout_count(&serde_json::json!({"workout_count": null})),
            None
        );
        assert_eq!(page_count_from(None, 3), 3);
        assert_eq!(page_count_from(Some(&serde_json::json!(0)), 3), 3);
        assert_eq!(page_count_from(Some(&serde_json::json!(7)), 3), 7);
        assert_eq!(page_count_from(Some(&serde_json::json!("7")), 3), 7);
        assert_eq!(page_count_from(Some(&serde_json::json!(null)), 3), 3);
    }

    #[tokio::test]
    async fn not_configured_fails_before_any_request() {
        let client = mock_client("http://127.0.0.1:1", "");
        assert!(!client.is_configured());
        assert!(matches!(
            client.workout_count().await,
            Err(HevyError::NotConfigured)
        ));
        assert!(matches!(
            client.fetch_workout_events("1970-01-01T00:00:00Z").await,
            Err(HevyError::NotConfigured)
        ));
    }

    #[tokio::test]
    async fn workout_count_sends_api_key_header_and_parses_count() {
        let mut server = spawn_mock(vec![MockResponse::json(
            200,
            "OK",
            r#"{"workout_count": 42}"#,
        )])
        .await;
        let client = mock_client(&server.base_url, "hevy-secret-key");
        let count = client.workout_count().await.expect("count");
        assert_eq!(count, 42);
        server.wait().await;
        let reqs = recorded(&server.requests);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "GET");
        assert_eq!(reqs[0].target, "/v1/workouts/count");
        assert_eq!(reqs[0].header("api-key"), Some("hevy-secret-key"));
        assert_eq!(reqs[0].header("accept"), Some("application/json"));
    }

    #[tokio::test]
    async fn events_page_clamps_page_size_and_sends_query_params() {
        let mut server = spawn_mock(vec![
            MockResponse::json(200, "OK", r#"{"page":2,"page_count":5,"events":[]}"#),
            MockResponse::json(200, "OK", r#"{"page":3,"page_count":5,"events":[]}"#),
        ])
        .await;
        let client = mock_client(&format!("{}/", server.base_url), "key");
        let envelope = client
            .fetch_workout_events_page("1970-01-01T00:00:00Z", 2, 99)
            .await
            .expect("page");
        assert_eq!(envelope["page"], 2);
        let _ = client
            .fetch_workout_events_page("1970-01-01T00:00:00Z", 3, 0)
            .await
            .expect("page");
        server.wait().await;
        let reqs = recorded(&server.requests);
        assert_eq!(reqs.len(), 2);
        assert_eq!(
            reqs[0].target,
            "/v1/workouts/events?page=2&pageSize=10&since=1970-01-01T00%3A00%3A00Z"
        );
        assert_eq!(reqs[0].query_value("page").as_deref(), Some("2"));
        assert_eq!(reqs[0].query_value("pageSize").as_deref(), Some("10"));
        assert_eq!(
            reqs[0].query_value("since").as_deref(),
            Some("1970-01-01T00:00:00Z")
        );
        assert_eq!(reqs[1].query_value("pageSize").as_deref(), Some("1"));
    }

    #[tokio::test]
    async fn fetch_workout_events_walks_all_pages_and_collects_every_event() {
        let page1 = serde_json::json!({
            "page": 1,
            "page_count": 3,
            "events": [{"type": "updated", "workout": {"id": "w1"}}, {"type": "deleted", "id": "w2"}]
        })
        .to_string();
        let page2 = serde_json::json!({
            "page": 2,
            "page_count": 3,
            "events": [{"type": "deleted", "id": "w3"}]
        })
        .to_string();
        let page3 = serde_json::json!({
            "page": 3,
            "page_count": 3,
            "events": [{"type": "updated", "workout": {"id": "w4"}}]
        })
        .to_string();
        let mut server = spawn_mock(vec![
            MockResponse::json(200, "OK", page1),
            MockResponse::json(200, "OK", page2),
            MockResponse::json(200, "OK", page3),
        ])
        .await;
        let client = mock_client(&server.base_url, "key");
        let events = client
            .fetch_workout_events("2026-01-01T00:00:00Z")
            .await
            .expect("events");
        assert_eq!(events.len(), 4);
        server.wait().await;
        let reqs = recorded(&server.requests);
        assert_eq!(reqs.len(), 3);
        for (index, req) in reqs.iter().enumerate() {
            assert_eq!(req.query_value("page"), Some((index + 1).to_string()));
            assert_eq!(req.query_value("pageSize").as_deref(), Some("10"));
        }
    }

    #[tokio::test]
    async fn fetch_workout_events_stops_on_empty_batch() {
        let mut server = spawn_mock(vec![
            MockResponse::json(
                200,
                "OK",
                r#"{"page":1,"page_count":50,"events":[{"type":"deleted","id":"w1"}]}"#,
            ),
            MockResponse::json(200, "OK", r#"{"page":2,"page_count":50,"events":[]}"#),
        ])
        .await;
        let client = mock_client(&server.base_url, "key");
        let events = client
            .fetch_workout_events("1970-01-01T00:00:00Z")
            .await
            .expect("events");
        assert_eq!(events.len(), 1);
        server.wait().await;
        assert_eq!(recorded(&server.requests).len(), 2);
    }

    #[tokio::test]
    async fn failed_page_raises_api_error_and_never_returns_partial_history() {
        let mut server = spawn_mock(vec![
            MockResponse::json(
                200,
                "OK",
                r#"{"page":1,"page_count":3,"events":[{"type":"deleted","id":"w1"}]}"#,
            ),
            MockResponse::json(500, "Internal Server Error", "server exploded ".repeat(30)),
        ])
        .await;
        let client = mock_client(&server.base_url, "key");
        let err = client
            .fetch_workout_events("1970-01-01T00:00:00Z")
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), Some(500));
        match &err {
            HevyError::Api {
                status_code,
                message,
            } => {
                assert_eq!(*status_code, 500);
                assert!(message.len() <= 200);
                assert!(message.starts_with("server exploded"));
            }
            other => panic!("unexpected error: {other}"),
        }
        server.wait().await;
        assert_eq!(recorded(&server.requests).len(), 2);
    }

    #[tokio::test]
    async fn redirects_are_not_followed_and_api_key_never_reaches_other_host() {
        let mut target = spawn_mock(vec![MockResponse::json(
            200,
            "OK",
            r#"{"workout_count": 1}"#,
        )])
        .await;
        let mut redirector = spawn_mock(vec![MockResponse::json(302, "Found", "").with_header(
            "Location",
            &format!("{}/v1/workouts/count", target.base_url),
        )])
        .await;
        let client = mock_client(&redirector.base_url, "secret-api-key");
        let err = client.workout_count().await.unwrap_err();
        assert_eq!(err.status_code(), Some(302));
        redirector.wait().await;
        assert!(recorded(&target.requests).is_empty());
        target.abort();
    }

    #[tokio::test]
    async fn api_errors_redact_the_api_key() {
        let mut server = spawn_mock(vec![MockResponse::json(
            500,
            "Internal Server Error",
            r#"{"error":"bad key secret-api-key"}"#,
        )])
        .await;
        let client = mock_client(&server.base_url, "secret-api-key");
        let err = client.workout_count().await.unwrap_err();
        let text = err.to_string();
        assert!(!text.contains("secret-api-key"), "{text}");
        assert!(text.contains("[REDACTED]"), "{text}");
        server.wait().await;
    }
}
