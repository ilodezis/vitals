//! OpenRouter OpenAI-compatible chat client and vision/JSON helpers.

use crate::http::{
    client_without_redirects, read_response_text_capped, redact_secrets, sanitize_reqwest_error,
    CappedBodyError,
};
use serde_json::{json, Map, Value};
use std::time::Duration;
use vitals_core::config::CoreConfig;

pub const REQUEST_TIMEOUT_SECONDS: u64 = 90;
pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const DEFAULT_DIGEST_MODEL: &str = "anthropic/claude-sonnet-4.6";
pub const DEFAULT_PARSER_MODEL: &str = "anthropic/claude-haiku-5.5";
pub const DEFAULT_TEMPERATURE: f64 = 0.4;
pub const DEFAULT_EXTRACT_TEMPERATURE: f64 = 0.0;

#[derive(Debug, Clone, thiserror::Error)]
pub enum LlmError {
    #[error("VITALS_OPENROUTER_API_KEY is not set")]
    NotConfigured,
    #[error("LLM request timed out")]
    Timeout,
    #[error("LLM request failed: {0}")]
    Request(String),
    #[error("LLM API error ({status}): {message}")]
    Api { status: u16, message: String },
    #[error("LLM response error: {0}")]
    Response(String),
    #[error("{0}")]
    EmptyResponse(String),
}

#[derive(Debug, Clone)]
pub struct LlmConfig {
    pub api_key: String,
    pub base_url: String,
    pub http_referer: Option<String>,
    pub x_title: Option<String>,
    pub digest_model: String,
    pub parser_model: String,
    pub brief_model: String,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            base_url: DEFAULT_OPENROUTER_BASE_URL.to_string(),
            http_referer: None,
            x_title: None,
            digest_model: DEFAULT_DIGEST_MODEL.to_string(),
            parser_model: DEFAULT_PARSER_MODEL.to_string(),
            brief_model: String::new(),
        }
    }
}

impl LlmConfig {
    pub fn from_core(core: &CoreConfig) -> Self {
        Self {
            api_key: core.openrouter_api_key.clone(),
            base_url: if core.openrouter_base_url.is_empty() {
                DEFAULT_OPENROUTER_BASE_URL.to_string()
            } else {
                core.openrouter_base_url.clone()
            },
            http_referer: core.openrouter_http_referer.clone(),
            x_title: core.openrouter_x_title.clone(),
            digest_model: if core.llm_model_digest.is_empty() {
                DEFAULT_DIGEST_MODEL.to_string()
            } else {
                core.llm_model_digest.clone()
            },
            parser_model: if core.llm_model_parser.is_empty() {
                DEFAULT_PARSER_MODEL.to_string()
            } else {
                core.llm_model_parser.clone()
            },
            brief_model: core.llm_model_brief.trim().to_string(),
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.api_key.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompleteOptions {
    pub model: Option<String>,
    pub system: Option<String>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
}

impl CompleteOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    pub fn temperature(mut self, temperature: f64) -> Self {
        self.temperature = Some(temperature);
        self
    }

    pub fn max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExtractOptions {
    pub model: Option<String>,
    pub system: Option<String>,
    pub image_url: Option<String>,
    pub image_urls: Option<Vec<String>>,
    pub temperature: Option<f64>,
}

impl ExtractOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    pub fn image_url(mut self, image_url: impl Into<String>) -> Self {
        self.image_url = Some(image_url.into());
        self
    }

    pub fn image_urls(mut self, image_urls: Vec<String>) -> Self {
        self.image_urls = Some(image_urls);
        self
    }

    pub fn temperature(mut self, temperature: f64) -> Self {
        self.temperature = Some(temperature);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatCompletionChoice {
    pub content: String,
    pub finish_reason: Option<String>,
}

fn build_messages(system: Option<&str>, user_content: Value) -> Value {
    let mut messages = Vec::new();
    if let Some(system) = system.filter(|value| !value.is_empty()) {
        messages.push(json!({"role": "system", "content": system}));
    }
    messages.push(json!({"role": "user", "content": user_content}));
    Value::Array(messages)
}

fn build_complete_body(model: &str, prompt: &str, options: &CompleteOptions) -> Value {
    let temperature = options.temperature.unwrap_or(DEFAULT_TEMPERATURE);
    let messages = build_messages(options.system.as_deref(), Value::String(prompt.to_string()));
    json!({
        "model": model,
        "messages": messages,
        "temperature": temperature,
        "max_tokens": match options.max_tokens {
            Some(value) => Value::from(value),
            None => Value::Null,
        }
    })
}

/// Build the exact JSON body sent to `POST {base_url}/chat/completions` for
/// `complete_text`.
pub fn build_complete_request(
    config: &LlmConfig,
    prompt: &str,
    options: &CompleteOptions,
) -> Value {
    let model = options
        .model
        .as_deref()
        .unwrap_or(config.digest_model.as_str());
    build_complete_body(model, prompt, options)
}

fn extract_user_content(
    prompt: &str,
    image_url: Option<&str>,
    image_urls: Option<&[String]>,
) -> Value {
    if let Some(urls) = image_urls.filter(|urls| !urls.is_empty()) {
        let mut blocks = Vec::with_capacity(urls.len() + 1);
        blocks.push(json!({"type": "text", "text": prompt}));
        for url in urls {
            blocks.push(json!({"type": "image_url", "image_url": {"url": url}}));
        }
        Value::Array(blocks)
    } else if let Some(url) = image_url.filter(|url| !url.is_empty()) {
        Value::Array(vec![
            json!({"type": "text", "text": prompt}),
            json!({"type": "image_url", "image_url": {"url": url}}),
        ])
    } else {
        Value::String(prompt.to_string())
    }
}

fn build_extract_body(model: &str, prompt: &str, options: &ExtractOptions) -> Value {
    let temperature = options.temperature.unwrap_or(DEFAULT_EXTRACT_TEMPERATURE);
    let content = extract_user_content(
        prompt,
        options.image_url.as_deref(),
        options.image_urls.as_deref(),
    );
    let messages = build_messages(options.system.as_deref(), content);
    json!({
        "model": model,
        "messages": messages,
        "temperature": temperature,
        "response_format": {"type": "json_object"}
    })
}

/// Build the exact JSON body sent to `POST {base_url}/chat/completions` for
/// `extract_json`.
pub fn build_extract_request(config: &LlmConfig, prompt: &str, options: &ExtractOptions) -> Value {
    let model = options
        .model
        .as_deref()
        .unwrap_or(config.parser_model.as_str());
    build_extract_body(model, prompt, options)
}

/// Parse the non-streaming OpenAI chat completion envelope.
pub fn parse_chat_completion(body: &Value) -> Result<ChatCompletionChoice, LlmError> {
    let choices = body
        .get("choices")
        .and_then(Value::as_array)
        .filter(|choices| !choices.is_empty())
        .ok_or_else(|| LlmError::Response("response has no choices".to_string()))?;
    let choice = &choices[0];
    let content = match choice.get("message").and_then(|m| m.get("content")) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => {
            return Err(LlmError::Response(
                "choice message content is not a string".to_string(),
            ))
        }
    };
    let finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(ChatCompletionChoice {
        content,
        finish_reason,
    })
}

fn try_parse_object(raw: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

fn strip_code_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let after_line = match rest.find('\n') {
        Some(index) => &rest[index + 1..],
        None => rest,
    };
    let without_close = after_line
        .trim_end()
        .strip_suffix("```")
        .unwrap_or(after_line);
    without_close.trim()
}

fn find_balanced_object(raw: &str) -> Option<&str> {
    let bytes = raw.as_bytes();
    for (start, _) in raw.match_indices('{') {
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escaped = false;
        for (offset, byte) in bytes[start..].iter().enumerate() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if *byte == b'\\' {
                    escaped = true;
                } else if *byte == b'"' {
                    in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        let end = start + offset;
                        return raw.get(start..=end);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Robustly parse a JSON object from model text: direct JSON first, then a
/// stripped markdown code fence, then the first balanced `{...}` object
/// embedded in surrounding prose. Non-objects return `None`.
pub fn parse_json_object(raw: &str) -> Option<Map<String, Value>> {
    let trimmed = raw.trim();
    if let Some(map) = try_parse_object(trimmed) {
        return Some(map);
    }
    let unfenced = strip_code_fence(trimmed);
    if unfenced != trimmed {
        if let Some(map) = try_parse_object(unfenced) {
            return Some(map);
        }
    }
    for candidate_source in [trimmed, unfenced] {
        if let Some(candidate) = find_balanced_object(candidate_source) {
            if let Some(map) = try_parse_object(candidate) {
                return Some(map);
            }
        }
    }
    None
}

/// Turn the raw model text (already stripped or not) into the Python contract:
/// `_unparsed` for blank/non-JSON and `_truncated` when the token limit cut it.
pub fn parse_extract_content(content: &str, finish_reason: Option<&str>) -> Value {
    let raw = content.trim();
    if raw.is_empty() {
        return json!({"_unparsed": ""});
    }
    if finish_reason == Some("length") {
        return json!({"_unparsed": raw, "_truncated": true});
    }
    match parse_json_object(raw) {
        Some(map) => Value::Object(map),
        None => json!({"_unparsed": raw}),
    }
}

fn api_error_message(text: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        if let Some(message) = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
        {
            return message.to_string();
        }
        if let Some(message) = value
            .get("message")
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
        {
            return message.to_string();
        }
    }
    text.chars().take(500).collect()
}

#[derive(Clone)]
pub struct LlmClient {
    config: LlmConfig,
    http: reqwest::Client,
}

impl LlmClient {
    pub fn new(config: LlmConfig) -> Self {
        let http = client_without_redirects(Duration::from_secs(REQUEST_TIMEOUT_SECONDS));
        Self { config, http }
    }

    fn request_error(&self, error: reqwest::Error) -> LlmError {
        if error.is_timeout() {
            LlmError::Timeout
        } else {
            LlmError::Request(sanitize_reqwest_error(error, &[&self.config.api_key]))
        }
    }

    pub fn from_config(core: &CoreConfig) -> Self {
        Self::new(LlmConfig::from_core(core))
    }

    pub fn config(&self) -> &LlmConfig {
        &self.config
    }

    pub fn is_configured(&self) -> bool {
        self.config.is_configured()
    }

    pub fn digest_model(&self) -> &str {
        &self.config.digest_model
    }

    pub fn parser_model(&self) -> &str {
        &self.config.parser_model
    }

    /// Brief model, falling back to the digest model when unset.
    pub fn brief_model(&self) -> &str {
        if self.config.brief_model.is_empty() {
            &self.config.digest_model
        } else {
            &self.config.brief_model
        }
    }

    fn ensure_configured(&self) -> Result<(), LlmError> {
        if !self.config.is_configured() {
            return Err(LlmError::NotConfigured);
        }
        Ok(())
    }

    async fn chat(&self, body: Value) -> Result<ChatCompletionChoice, LlmError> {
        self.ensure_configured()?;
        let url = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        let mut request = self
            .http
            .post(&url)
            .bearer_auth(&self.config.api_key)
            .json(&body);
        if let Some(referer) = self
            .config
            .http_referer
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            request = request.header("http-referer", referer);
        }
        if let Some(title) = self
            .config
            .x_title
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            request = request.header("x-title", title);
        }
        let response = request.send().await.map_err(|e| self.request_error(e))?;
        let status = response.status().as_u16();
        let text = read_response_text_capped(response, MAX_RESPONSE_BYTES)
            .await
            .map_err(|e| match e {
                CappedBodyError::TooLarge { limit } => {
                    LlmError::Response(format!("LLM response too large (max {} bytes)", limit))
                }
                CappedBodyError::Request(err) => self.request_error(err),
            })?;
        if !(200..300).contains(&status) {
            return Err(LlmError::Api {
                status,
                message: redact_secrets(&api_error_message(&text), &[&self.config.api_key]),
            });
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| LlmError::Response(format!("invalid JSON response: {e}")))?;
        parse_chat_completion(&value)
    }

    /// Free-text completion (narrative digest / brief / reply).
    ///
    /// A blank completion is `Ok("")` and a token-truncated one is its text: both
    /// were answered and billed, so the caller decides what they are worth. Only a
    /// request that got no answer is an error.
    pub async fn complete_text(
        &self,
        prompt: &str,
        options: CompleteOptions,
    ) -> Result<String, LlmError> {
        self.ensure_configured()?;
        let model = options
            .model
            .clone()
            .unwrap_or_else(|| self.config.digest_model.clone());
        let body = build_complete_body(&model, prompt, &options);
        let choice = self.chat(body).await?;
        let content = choice.content.trim().to_string();
        if content.is_empty() {
            tracing::warn!(
                "LLM returned empty content (model={}, finish_reason={:?})",
                model,
                choice.finish_reason
            );
        } else if choice.finish_reason.as_deref() == Some("length") {
            tracing::warn!(
                "LLM completion truncated by max_tokens (model={}, max_tokens={:?})",
                model,
                options.max_tokens
            );
        }
        Ok(content)
    }

    /// Structured/JSON extraction, optionally with one or more image URLs.
    ///
    /// A reply that is not usable JSON comes back as `{"_unparsed": raw}` (plus
    /// `_truncated` when the token limit cut it) so the caller can keep the raw
    /// text next to the uploaded file instead of losing both.
    pub async fn extract_json(
        &self,
        prompt: &str,
        options: ExtractOptions,
    ) -> Result<Value, LlmError> {
        self.ensure_configured()?;
        let model = options
            .model
            .clone()
            .unwrap_or_else(|| self.config.parser_model.clone());
        let body = build_extract_body(&model, prompt, &options);
        let choice = self.chat(body).await?;
        let value = parse_extract_content(&choice.content, choice.finish_reason.as_deref());
        if let Some(Value::String(raw)) = value.get("_unparsed") {
            tracing::warn!(
                "LLM extract_json reply is not usable JSON (model={}, finish_reason={:?}, {} chars)",
                model,
                choice.finish_reason,
                raw.chars().count()
            );
        }
        Ok(value)
    }

    /// Lightweight reachability check; returns false on any failure.
    pub async fn ping(&self) -> bool {
        let options = CompleteOptions::new()
            .system("Reply with the single word: pong")
            .max_tokens(5);
        match self.complete_text("ping", options).await {
            Ok(text) => !text.is_empty(),
            Err(err) => {
                tracing::warn!("LLM ping failed: {err}");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::{recorded, spawn_mock, MockResponse};

    fn completion(content: Value, finish_reason: &str) -> String {
        json!({
            "choices": [{
                "message": {"role": "assistant", "content": content},
                "finish_reason": finish_reason
            }]
        })
        .to_string()
    }

    fn mock_client(base_url: &str) -> LlmClient {
        LlmClient::new(LlmConfig {
            api_key: "or-key".to_string(),
            base_url: format!("{base_url}/api/v1"),
            ..LlmConfig::default()
        })
    }

    fn config() -> LlmConfig {
        LlmConfig {
            api_key: "or-key".to_string(),
            base_url: "https://openrouter.example/api/v1".to_string(),
            http_referer: Some("https://vitals.example".to_string()),
            x_title: Some("Vitals".to_string()),
            ..LlmConfig::default()
        }
    }

    #[test]
    fn config_from_core_and_model_fallbacks() {
        let mut core = CoreConfig::defaults();
        core.openrouter_api_key = "k".to_string();
        core.llm_model_brief = "  anthropic/claude-haiku-4.5  ".to_string();
        let cfg = LlmConfig::from_core(&core);
        assert_eq!(cfg.api_key, "k");
        assert_eq!(cfg.base_url, DEFAULT_OPENROUTER_BASE_URL);
        assert_eq!(cfg.digest_model, DEFAULT_DIGEST_MODEL);
        assert_eq!(cfg.parser_model, DEFAULT_PARSER_MODEL);
        assert_eq!(cfg.brief_model, "anthropic/claude-haiku-4.5");
        let client = LlmClient::new(cfg);
        assert_eq!(client.digest_model(), DEFAULT_DIGEST_MODEL);
        assert_eq!(client.parser_model(), DEFAULT_PARSER_MODEL);
        assert_eq!(client.brief_model(), "anthropic/claude-haiku-4.5");

        let fallback = LlmClient::new(LlmConfig::default());
        assert_eq!(fallback.brief_model(), DEFAULT_DIGEST_MODEL);
        assert!(!fallback.is_configured());
    }

    #[test]
    fn complete_request_shape_with_system_temperature_and_max_tokens() {
        let cfg = config();
        let options = CompleteOptions::new()
            .system("be brief")
            .temperature(0.1)
            .max_tokens(20);
        let body = build_complete_request(&cfg, "hello", &options);
        assert_eq!(
            body,
            json!({
                "model": DEFAULT_DIGEST_MODEL,
                "messages": [
                    {"role": "system", "content": "be brief"},
                    {"role": "user", "content": "hello"}
                ],
                "temperature": 0.1,
                "max_tokens": 20
            })
        );
        let default_body = build_complete_request(&cfg, "hello", &CompleteOptions::new());
        assert_eq!(default_body["temperature"], 0.4);
        assert_eq!(default_body["max_tokens"], Value::Null);
        assert_eq!(default_body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(
            build_complete_request(&cfg, "hello", &CompleteOptions::new().model("m"))["model"],
            "m"
        );
    }

    #[test]
    fn extract_request_shape_plain_and_images() {
        let cfg = config();
        let plain = build_extract_request(&cfg, "extract", &ExtractOptions::new());
        assert_eq!(
            plain,
            json!({
                "model": DEFAULT_PARSER_MODEL,
                "messages": [{"role": "user", "content": "extract"}],
                "temperature": 0.0,
                "response_format": {"type": "json_object"}
            })
        );
        assert!(plain.get("max_tokens").is_none());

        let one = build_extract_request(
            &cfg,
            "extract",
            &ExtractOptions::new()
                .system("sys")
                .image_url("data:image/png;base64,AAA")
                .temperature(0.2),
        );
        assert_eq!(one["temperature"], 0.2);
        assert_eq!(one["messages"][0]["role"], "system");
        assert_eq!(
            one["messages"][1]["content"],
            json!([
                {"type": "text", "text": "extract"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}}
            ])
        );

        let many = build_extract_request(
            &cfg,
            "extract",
            &ExtractOptions::new()
                .image_url("first-ignored")
                .image_urls(vec![
                    "data:image/png;base64,AAA".into(),
                    "https://img/x.jpg".into(),
                ]),
        );
        let content = many["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 3);
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,AAA");
        assert_eq!(content[2]["image_url"]["url"], "https://img/x.jpg");

        // Empty image_urls falls back to image_url, and empty image_url to plain text.
        let fallback = build_extract_request(
            &cfg,
            "extract",
            &ExtractOptions::new().image_urls(vec![]).image_url("one"),
        );
        assert_eq!(
            fallback["messages"][0]["content"].as_array().unwrap().len(),
            2
        );
        let no_image = build_extract_request(&cfg, "extract", &ExtractOptions::new().image_url(""));
        assert_eq!(no_image["messages"][0]["content"], "extract");
    }

    #[test]
    fn parse_chat_completion_handles_content_and_finish_reason() {
        let body = json!({
            "choices": [{
                "message": {"role": "assistant", "content": "  hello  "},
                "finish_reason": "length"
            }]
        });
        let choice = parse_chat_completion(&body).unwrap();
        assert_eq!(choice.content, "  hello  ");
        assert_eq!(choice.finish_reason.as_deref(), Some("length"));

        let null_content = json!({"choices": [{"message": {"content": null}}]});
        let choice = parse_chat_completion(&null_content).unwrap();
        assert_eq!(choice.content, "");
        assert_eq!(choice.finish_reason, None);

        assert!(matches!(
            parse_chat_completion(&json!({"choices": []})),
            Err(LlmError::Response(_))
        ));
        assert!(matches!(
            parse_chat_completion(&json!({})),
            Err(LlmError::Response(_))
        ));
        assert!(matches!(
            parse_chat_completion(&json!({"choices": [{"message": {"content": [1]}}]})),
            Err(LlmError::Response(_))
        ));
    }

    #[test]
    fn extract_content_contract_unparsed_truncated_and_robust_json() {
        assert_eq!(
            parse_extract_content("   ", Some("stop")),
            json!({"_unparsed": ""})
        );
        assert_eq!(
            parse_extract_content("  ", Some("length")),
            json!({"_unparsed": ""})
        );
        let valid = r#"{"date":"2026-06-10","results":[{"marker":"TSH","value":2.1}]}"#;
        assert_eq!(
            parse_extract_content(valid, Some("length")),
            json!({"_unparsed": valid, "_truncated": true})
        );
        assert_eq!(
            parse_extract_content(valid, Some("stop")),
            json!({"date": "2026-06-10", "results": [{"marker": "TSH", "value": 2.1}]})
        );
        assert_eq!(
            parse_extract_content("Sorry, I cannot read this image.", Some("stop")),
            json!({"_unparsed": "Sorry, I cannot read this image."})
        );
        assert_eq!(
            parse_extract_content("[1,2,3]", Some("stop")),
            json!({"_unparsed": "[1,2,3]"})
        );
        // Robust parsing: markdown fences and surrounding prose.
        let fenced = "```json\n{\"results\": []}\n```";
        assert_eq!(
            parse_extract_content(fenced, Some("stop")),
            json!({"results": []})
        );
        let prose = "Here is the JSON:\n{\"a\": {\"b\": \"}\"}}\nThanks!";
        assert_eq!(
            parse_extract_content(prose, Some("stop")),
            json!({"a": {"b": "}"}})
        );
        assert_eq!(
            parse_json_object("{\"a\": [1, {\"b\": 2}]}"),
            Some(
                serde_json::from_value::<Map<String, Value>>(json!({"a": [1, {"b": 2}]})).unwrap()
            )
        );
    }

    #[test]
    fn api_error_message_prefers_provider_message() {
        assert_eq!(
            api_error_message(r#"{"error":{"message":"Rate limit exceeded","code":429}}"#),
            "Rate limit exceeded"
        );
        assert_eq!(api_error_message(r#"{"message":"bad model"}"#), "bad model");
        let long = "x".repeat(600);
        assert_eq!(api_error_message(&long).chars().count(), 500);
    }

    #[tokio::test]
    async fn missing_key_returns_not_configured_without_network() {
        let client = LlmClient::new(LlmConfig::default());
        let err = client
            .complete_text("hi", CompleteOptions::new())
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::NotConfigured));
        let err = client
            .extract_json("hi", ExtractOptions::new())
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::NotConfigured));
        assert!(!client.ping().await);
    }

    #[tokio::test]
    async fn complete_text_hands_back_blank_and_truncated_answers() {
        let mut server = spawn_mock(vec![
            MockResponse::json(
                200,
                "OK",
                completion(Value::String("   ".to_string()), "stop"),
            ),
            MockResponse::json(
                200,
                "OK",
                completion(Value::String("partial answer".to_string()), "length"),
            ),
            MockResponse::json(
                200,
                "OK",
                completion(Value::String("  good  ".to_string()), "stop"),
            ),
        ])
        .await;
        let client = mock_client(&server.base_url);

        let blank = client.complete_text("hi", CompleteOptions::new()).await;
        assert_eq!(blank.expect("answered"), "");

        let clipped = client
            .complete_text("hi", CompleteOptions::new().max_tokens(20))
            .await;
        assert_eq!(clipped.expect("answered"), "partial answer");

        let ok = client
            .complete_text("hi", CompleteOptions::new())
            .await
            .expect("valid completion");
        assert_eq!(ok, "good");
        server.wait().await;
    }

    #[tokio::test]
    async fn ping_returns_false_for_empty_content() {
        let mut server = spawn_mock(vec![MockResponse::json(
            200,
            "OK",
            completion(Value::String(String::new()), "stop"),
        )])
        .await;
        let client = mock_client(&server.base_url);
        assert!(!client.ping().await);
        server.wait().await;
    }

    #[tokio::test]
    async fn extract_json_keeps_the_raw_text_of_an_unusable_reply() {
        let mut server = spawn_mock(vec![
            MockResponse::json(
                200,
                "OK",
                completion(
                    Value::String("Sorry, I cannot read this image.".to_string()),
                    "stop",
                ),
            ),
            MockResponse::json(
                200,
                "OK",
                completion(Value::String("  ".to_string()), "stop"),
            ),
            MockResponse::json(
                200,
                "OK",
                completion(Value::String(r#"{"results": []}"#.to_string()), "length"),
            ),
            MockResponse::json(
                200,
                "OK",
                completion(
                    Value::String(r#"{"results":[{"marker":"TSH","value":2.1}]}"#.to_string()),
                    "stop",
                ),
            ),
        ])
        .await;
        let client = mock_client(&server.base_url);

        for expected in [
            json!({"_unparsed": "Sorry, I cannot read this image."}),
            json!({"_unparsed": ""}),
            json!({"_unparsed": r#"{"results": []}"#, "_truncated": true}),
        ] {
            let value = client
                .extract_json("extract", ExtractOptions::new())
                .await
                .expect("answered");
            assert_eq!(value, expected);
        }

        let ok = client
            .extract_json("extract", ExtractOptions::new())
            .await
            .expect("valid json");
        assert_eq!(ok["results"][0]["marker"], "TSH");
        server.wait().await;
    }

    #[tokio::test]
    async fn llm_does_not_follow_redirects() {
        let mut target = spawn_mock(vec![MockResponse::json(
            200,
            "OK",
            completion(Value::String("redirected".to_string()), "stop"),
        )])
        .await;
        let mut redirector = spawn_mock(vec![MockResponse::json(302, "Found", "").with_header(
            "Location",
            &format!("{}/api/v1/chat/completions", target.base_url),
        )])
        .await;
        let client = mock_client(&redirector.base_url);
        let err = client
            .complete_text("hi", CompleteOptions::new())
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::Api { status: 302, .. }), "{err}");
        redirector.wait().await;
        assert!(recorded(&target.requests).is_empty());
        target.abort();
    }

    #[tokio::test]
    async fn api_errors_redact_the_api_key() {
        let mut server = spawn_mock(vec![MockResponse::json(
            500,
            "Internal Server Error",
            r#"{"error":{"message":"provider rejected or-key"}}"#,
        )])
        .await;
        let client = mock_client(&server.base_url);
        let err = client
            .complete_text("hi", CompleteOptions::new())
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(!text.contains("or-key"), "{text}");
        assert!(text.contains("[REDACTED]"), "{text}");
        server.wait().await;
    }
}
