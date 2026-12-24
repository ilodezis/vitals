//! Telegram Bot API sender and inbound update parsing.
//!
//! Mirrors `vitals/services/proactive/channels.py` (`TelegramNotifier`) and the
//! Telegram-shape helpers in `vitals/services/proactive/inbound.py`.

use crate::http::{
    client_without_redirects, read_response_text_capped, redact_secrets, sanitize_reqwest_error,
    CappedBodyError,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::time::Duration;
use vitals_core::config::CoreConfig;

pub const TELEGRAM_API: &str = "https://api.telegram.org";
pub const TIMEOUT_SECONDS: u64 = 15;
pub const MAX_TEXT: usize = 4096;
pub const MAX_CALLBACK_DATA_BYTES: usize = 64;
pub const MAX_RESPONSE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Button {
    pub text: String,
    pub callback_data: String,
}

impl Button {
    pub fn new(text: impl Into<String>, callback_data: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            callback_data: callback_data.into(),
        }
    }
}

impl<S: Into<String>, C: Into<String>> From<(S, C)> for Button {
    fn from((text, callback_data): (S, C)) -> Self {
        Self::new(text, callback_data)
    }
}

#[derive(Debug, Clone)]
pub struct TelegramConfig {
    pub bot_token: String,
    pub chat_id: String,
    pub base_url: String,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            bot_token: String::new(),
            chat_id: String::new(),
            base_url: TELEGRAM_API.to_string(),
        }
    }
}

impl TelegramConfig {
    pub fn from_core(core: &CoreConfig) -> Self {
        Self {
            bot_token: core.telegram_bot_token.clone(),
            chat_id: core.telegram_chat_id.clone(),
            base_url: TELEGRAM_API.to_string(),
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.bot_token.is_empty() && !self.chat_id.is_empty()
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum TelegramError {
    #[error("Telegram bot token / chat id is not configured")]
    NotConfigured,
    #[error("Telegram {method} rate limited (retry after {retry_after_s:?}s): {message}")]
    RateLimited {
        method: String,
        retry_after_s: Option<u64>,
        message: String,
    },
    #[error("Telegram {method} failed ({status}): {message}")]
    Api {
        method: String,
        status: u16,
        message: String,
    },
    #[error("Telegram request failed: {0}")]
    Request(String),
    #[error("Telegram response error: {0}")]
    Response(String),
}

/// Truncate text to Telegram's 4096 UTF-16 code unit limit, keeping a visible
/// ellipsis marker on a valid Unicode scalar boundary.
pub fn clip_text(text: &str) -> String {
    let total_units: usize = text.encode_utf16().count();
    if total_units <= MAX_TEXT {
        return text.to_string();
    }
    tracing::warn!("message of {total_units} UTF-16 units truncated to {MAX_TEXT}");
    let budget = MAX_TEXT - 1; // Reserve 1 UTF-16 unit for '…'.
    let mut used = 0usize;
    let mut end_byte = 0usize;
    for (idx, ch) in text.char_indices() {
        let len_utf16 = ch.len_utf16();
        if used + len_utf16 > budget {
            break;
        }
        used += len_utf16;
        end_byte = idx + ch.len_utf8();
    }
    let mut clipped = String::with_capacity(end_byte + '…'.len_utf8());
    clipped.push_str(&text[..end_byte]);
    clipped.push('…');
    clipped
}

/// Validate Telegram's 1..=64 UTF-8 byte limit on every button's `callback_data`.
pub fn validate_buttons(buttons: Option<&[Button]>) -> Result<(), TelegramError> {
    if let Some(list) = buttons {
        for button in list {
            let len = button.callback_data.len();
            if len == 0 || len > MAX_CALLBACK_DATA_BYTES {
                return Err(TelegramError::Request(format!(
                    "callback_data must be 1..={MAX_CALLBACK_DATA_BYTES} UTF-8 bytes (got {len})"
                )));
            }
        }
    }
    Ok(())
}

/// One button per row (the Python `_keyboard` shape).
pub fn build_keyboard(buttons: Option<&[Button]>) -> Value {
    let rows: Vec<Value> = buttons
        .unwrap_or_default()
        .iter()
        .map(|button| {
            json!([{
                "text": button.text,
                "callback_data": button.callback_data
            }])
        })
        .collect();
    json!({"inline_keyboard": rows})
}

pub fn build_send_payload(
    chat_id: &str,
    text: &str,
    buttons: Option<&[Button]>,
    reply_to: Option<&str>,
) -> Result<Value, TelegramError> {
    validate_buttons(buttons)?;
    let mut payload = Map::new();
    payload.insert("chat_id".to_string(), Value::String(chat_id.to_string()));
    payload.insert("text".to_string(), Value::String(clip_text(text)));
    if buttons.is_some_and(|buttons| !buttons.is_empty()) {
        payload.insert("reply_markup".to_string(), build_keyboard(buttons));
    }
    if let Some(reply_to) = reply_to.filter(|value| !value.is_empty()) {
        let message_id: i64 = reply_to.trim().parse().map_err(|_| {
            TelegramError::Request(format!("invalid reply_to message_id: {reply_to}"))
        })?;
        payload.insert("reply_to_message_id".to_string(), Value::from(message_id));
        payload.insert("allow_sending_without_reply".to_string(), Value::Bool(true));
    }
    Ok(Value::Object(payload))
}

pub fn build_edit_payload(
    chat_id: &str,
    message_id: &str,
    text: &str,
    buttons: Option<&[Button]>,
) -> Result<Value, TelegramError> {
    validate_buttons(buttons)?;
    let message_id: i64 = message_id
        .trim()
        .parse()
        .map_err(|_| TelegramError::Request(format!("invalid message_id: {message_id}")))?;
    Ok(json!({
        "chat_id": chat_id,
        "message_id": message_id,
        "text": clip_text(text),
        // Always sent, empty keyboard included: leaving it out keeps the old
        // keyboard tappable under an already-answered message.
        "reply_markup": build_keyboard(buttons)
    }))
}

pub fn build_answer_callback_payload(callback_id: &str, text: &str) -> Value {
    json!({"callback_query_id": callback_id, "text": text})
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn string_or_empty(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) if text.is_empty() => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) if number.as_f64() == Some(0.0) => String::new(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(value)) => {
            if *value {
                "True".to_string()
            } else {
                String::new()
            }
        }
        Some(Value::Array(items)) if items.is_empty() => String::new(),
        Some(Value::Object(map)) if map.is_empty() => String::new(),
        Some(other) => other.to_string(),
    }
}

fn message_id_string(result: &Value) -> String {
    match result.get("message_id") {
        Some(Value::Number(number)) if number.as_f64() != Some(0.0) => number.to_string(),
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        _ => String::new(),
    }
}

fn request_error(error: reqwest::Error, token: &str) -> TelegramError {
    TelegramError::Request(sanitize_reqwest_error(error, &[token]))
}

async fn call_bot_api_with(
    http: &reqwest::Client,
    token: &str,
    base_url: &str,
    method: &str,
    payload: &Value,
) -> Result<Value, TelegramError> {
    let url = format!("{}/bot{}/{method}", base_url.trim_end_matches('/'), token);
    let response = http
        .post(&url)
        .json(payload)
        .send()
        .await
        .map_err(|e| request_error(e, token))?;
    let status = response.status().as_u16();
    let text = read_response_text_capped(response, MAX_RESPONSE_BYTES)
        .await
        .map_err(|e| match e {
            CappedBodyError::TooLarge { limit } => {
                TelegramError::Response(format!("response too large (max {} bytes)", limit))
            }
            CappedBodyError::Request(err) => request_error(err, token),
        })?;
    let data: Value = if text.is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(&text)
            .map_err(|e| TelegramError::Response(format!("invalid JSON response: {e}")))?
    };
    let ok = data.get("ok").is_some_and(is_truthy);
    if status >= 400 || !ok {
        let description = data
            .get("description")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let message = description
            .map(str::to_string)
            .unwrap_or_else(|| text.chars().take(200).collect());
        let redacted = redact_secrets(&message, &[token]);
        if status == 429 {
            let retry_after_s = data
                .pointer("/parameters/retry_after")
                .and_then(Value::as_u64);
            return Err(TelegramError::RateLimited {
                method: method.to_string(),
                retry_after_s,
                message: redacted,
            });
        }
        return Err(TelegramError::Api {
            method: method.to_string(),
            status,
            message: redacted,
        });
    }
    let result = data.get("result").cloned().unwrap_or(Value::Null);
    if is_truthy(&result) {
        Ok(result)
    } else {
        Ok(json!({}))
    }
}

fn timeout_client() -> reqwest::Client {
    client_without_redirects(Duration::from_secs(TIMEOUT_SECONDS))
}

/// Call one Bot API method with a fresh 15 s-timeout HTTP client.
pub async fn call_bot_api(
    token: &str,
    base_url: &str,
    method: &str,
    payload: &Value,
) -> Result<Value, TelegramError> {
    if token.is_empty() {
        return Err(TelegramError::NotConfigured);
    }
    let http = timeout_client();
    call_bot_api_with(&http, token, base_url, method, payload).await
}

/// Convenience sender for a configured bot, with a chat override.
pub async fn send_message(
    config: &TelegramConfig,
    chat_id: &str,
    text: &str,
    buttons: Option<&[Button]>,
    reply_to: Option<&str>,
) -> Result<String, TelegramError> {
    if config.bot_token.is_empty() {
        return Err(TelegramError::NotConfigured);
    }
    let payload = build_send_payload(chat_id, text, buttons, reply_to)?;
    let result = call_bot_api(&config.bot_token, &config.base_url, "sendMessage", &payload).await?;
    Ok(message_id_string(&result))
}

/// The Telegram channel used by the proactive layer.
#[derive(Debug, Clone)]
pub struct TelegramNotifier {
    config: TelegramConfig,
    http: reqwest::Client,
}

impl TelegramNotifier {
    pub fn new(token: impl Into<String>, chat_id: impl Into<String>) -> Self {
        Self::with_base_url(token, chat_id, TELEGRAM_API)
    }

    pub fn with_base_url(
        token: impl Into<String>,
        chat_id: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            config: TelegramConfig {
                bot_token: token.into(),
                chat_id: chat_id.into(),
                base_url: base_url.into(),
            },
            http: timeout_client(),
        }
    }

    /// Production factory: `None` when either token or chat id is unset.
    pub fn from_config(core: &CoreConfig) -> Option<Self> {
        Self::from_telegram_config(TelegramConfig::from_core(core))
    }

    pub fn from_telegram_config(config: TelegramConfig) -> Option<Self> {
        if !config.is_configured() {
            return None;
        }
        Some(Self {
            http: timeout_client(),
            config,
        })
    }

    pub fn channel(&self) -> &'static str {
        "telegram"
    }

    pub fn chat_id(&self) -> &str {
        &self.config.chat_id
    }

    pub fn config(&self) -> &TelegramConfig {
        &self.config
    }

    pub async fn call(&self, method: &str, payload: &Value) -> Result<Value, TelegramError> {
        call_bot_api_with(
            &self.http,
            &self.config.bot_token,
            &self.config.base_url,
            method,
            payload,
        )
        .await
    }

    /// Send plain text; returns the Telegram message id as a string (empty if
    /// Telegram did not return one).
    pub async fn send(
        &self,
        text: &str,
        buttons: Option<&[Button]>,
        reply_to: Option<&str>,
    ) -> Result<String, TelegramError> {
        let payload = build_send_payload(&self.config.chat_id, text, buttons, reply_to)?;
        let result = self.call("sendMessage", &payload).await?;
        Ok(message_id_string(&result))
    }

    pub async fn answer_callback(
        &self,
        callback_id: &str,
        text: &str,
    ) -> Result<(), TelegramError> {
        let payload = build_answer_callback_payload(callback_id, text);
        self.call("answerCallbackQuery", &payload).await?;
        Ok(())
    }

    pub async fn edit(
        &self,
        message_id: &str,
        text: &str,
        buttons: Option<&[Button]>,
    ) -> Result<(), TelegramError> {
        let payload = build_edit_payload(&self.config.chat_id, message_id, text, buttons)?;
        self.call("editMessageText", &payload).await?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateKind {
    Message,
    EditedMessage,
    CallbackQuery,
    Other,
}

/// Parsed Telegram update shape used by the proactive inbound pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUpdate {
    pub update_id: Option<i64>,
    pub kind: UpdateKind,
    pub chat_id: Option<String>,
    pub message_id: Option<i64>,
    pub reply_to_message_id: Option<i64>,
    /// Trimmed message text (empty for callbacks/unsupported updates).
    pub text: String,
    pub callback_query_id: Option<String>,
    pub callback_data: Option<String>,
    pub callback_message_text: Option<String>,
}

impl ParsedUpdate {
    pub fn external_id(&self) -> Option<String> {
        self.update_id.map(|id| format!("tg:{id}"))
    }
}

fn value_as_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|n| i64::try_from(n).ok())),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn id_value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(value) => Some(if *value {
            "True".to_string()
        } else {
            "False".to_string()
        }),
        _ => None,
    }
}

fn object_of(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

fn chat_id_from_message(message: &Map<String, Value>) -> Option<String> {
    let chat = object_of(message.get("chat"))?;
    let id = chat.get("id")?;
    id_value_to_string(id)
}

/// The chat an update came from, whichever shape it arrived in.
pub fn chat_id_of(update: &Value) -> Option<String> {
    let update = update.as_object()?;
    let callback_message = update
        .get("callback_query")
        .and_then(Value::as_object)
        .and_then(|callback| callback.get("message"));
    for holder in [
        update.get("message"),
        update.get("edited_message"),
        callback_message,
    ] {
        if let Some(message) = object_of(holder) {
            if let Some(chat_id) = chat_id_from_message(message) {
                return Some(chat_id);
            }
        }
    }
    None
}

/// Parse the three inbound shapes Vitals handles plus an `Other` fallback.
pub fn parse_update(update: &Value) -> Option<ParsedUpdate> {
    let update = update.as_object()?;
    let update_id = value_as_i64(update.get("update_id"));

    if let Some(callback) = update
        .get("callback_query")
        .filter(|value| is_truthy(value))
        .and_then(Value::as_object)
    {
        let message = object_of(callback.get("message"));
        let callback_query_id =
            Some(string_or_empty(callback.get("id"))).filter(|value| !value.is_empty());
        let callback_data =
            Some(string_or_empty(callback.get("data"))).filter(|value| !value.is_empty());
        return Some(ParsedUpdate {
            update_id,
            kind: UpdateKind::CallbackQuery,
            chat_id: message.and_then(chat_id_from_message),
            message_id: message.and_then(|m| value_as_i64(m.get("message_id"))),
            reply_to_message_id: message.and_then(|m| {
                object_of(m.get("reply_to_message"))
                    .and_then(|reply| value_as_i64(reply.get("message_id")))
            }),
            text: String::new(),
            callback_query_id,
            callback_data,
            callback_message_text: message
                .and_then(|m| m.get("text"))
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    }

    let (kind, message) = if let Some(message) = update
        .get("message")
        .filter(|value| is_truthy(value))
        .and_then(Value::as_object)
    {
        (UpdateKind::Message, Some(message))
    } else if let Some(message) = update
        .get("edited_message")
        .filter(|value| is_truthy(value))
        .and_then(Value::as_object)
    {
        (UpdateKind::EditedMessage, Some(message))
    } else {
        (UpdateKind::Other, None)
    };

    match message {
        Some(message) => Some(ParsedUpdate {
            update_id,
            kind,
            chat_id: chat_id_from_message(message),
            message_id: value_as_i64(message.get("message_id")),
            reply_to_message_id: object_of(message.get("reply_to_message"))
                .and_then(|reply| value_as_i64(reply.get("message_id"))),
            text: message
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            callback_query_id: None,
            callback_data: None,
            callback_message_text: None,
        }),
        None => Some(ParsedUpdate {
            update_id,
            kind: UpdateKind::Other,
            chat_id: None,
            message_id: None,
            reply_to_message_id: None,
            text: String::new(),
            callback_query_id: None,
            callback_data: None,
            callback_message_text: None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::{recorded, spawn_mock, MockResponse};

    #[test]
    fn text_clipping_uses_utf16_code_units_and_ellipsis() {
        let short = "hello";
        assert_eq!(clip_text(short), "hello");
        let exact = "x".repeat(MAX_TEXT);
        assert_eq!(clip_text(&exact), exact);
        let long = "ж".repeat(MAX_TEXT + 5);
        let clipped = clip_text(&long);
        assert_eq!(clipped.encode_utf16().count(), MAX_TEXT);
        assert!(clipped.ends_with('…'));
        assert!(clipped.starts_with("жж"));

        // Each emoji below is 1 Unicode scalar but 2 UTF-16 code units.
        let emojis = "😀".repeat(2050);
        assert!(emojis.chars().count() < MAX_TEXT);
        let clipped_emoji = clip_text(&emojis);
        assert!(clipped_emoji.encode_utf16().count() <= MAX_TEXT);
        assert!(clipped_emoji.ends_with('…'));
    }

    #[test]
    fn callback_data_byte_limit_is_enforced() {
        let too_long = vec![Button::new("x", "a".repeat(MAX_CALLBACK_DATA_BYTES + 1))];
        assert!(matches!(
            build_send_payload("123", "hi", Some(&too_long), None),
            Err(TelegramError::Request(_))
        ));
        assert!(matches!(
            build_edit_payload("123", "1", "hi", Some(&too_long)),
            Err(TelegramError::Request(_))
        ));
        let empty = vec![Button::new("x", "")];
        assert!(matches!(
            build_send_payload("123", "hi", Some(&empty), None),
            Err(TelegramError::Request(_))
        ));
    }

    #[tokio::test]
    async fn rate_limited_response_exposes_retry_after() {
        let mut server = spawn_mock(vec![MockResponse::json(
            429,
            "Too Many Requests",
            r#"{"ok":false,"description":"Too Many Requests: retry after 12","parameters":{"retry_after":12}}"#,
        )])
        .await;
        let notifier = TelegramNotifier::with_base_url("TOKEN", "123", &server.base_url);
        let err = notifier.send("hello", None, None).await.unwrap_err();
        match err {
            TelegramError::RateLimited {
                method,
                retry_after_s,
                message,
            } => {
                assert_eq!(method, "sendMessage");
                assert_eq!(retry_after_s, Some(12));
                assert!(message.contains("retry after 12"));
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
        server.wait().await;
    }

    #[test]
    fn keyboard_puts_one_button_per_row_including_empty_keyboard() {
        let buttons = vec![Button::new("A", "a"), Button::new("B", "b")];
        assert_eq!(
            build_keyboard(Some(&buttons)),
            json!({"inline_keyboard": [
                [{"text": "A", "callback_data": "a"}],
                [{"text": "B", "callback_data": "b"}]
            ]})
        );
        assert_eq!(build_keyboard(None), json!({"inline_keyboard": []}));
        assert_eq!(build_keyboard(Some(&[])), json!({"inline_keyboard": []}));
    }

    #[test]
    fn send_payload_matches_python_plain_text_contract() {
        let payload = build_send_payload("123", "hello", None, None).unwrap();
        assert_eq!(payload, json!({"chat_id": "123", "text": "hello"}));

        let buttons = vec![Button::new("yes", "ctx:yes")];
        let payload = build_send_payload("123", "hello", Some(&buttons), Some("42")).unwrap();
        assert_eq!(
            payload,
            json!({
                "chat_id": "123",
                "text": "hello",
                "reply_markup": {"inline_keyboard": [[{"text": "yes", "callback_data": "ctx:yes"}]]},
                "reply_to_message_id": 42,
                "allow_sending_without_reply": true
            })
        );
        assert!(payload.get("parse_mode").is_none());
        assert!(matches!(
            build_send_payload("123", "hello", None, Some("nope")),
            Err(TelegramError::Request(_))
        ));
    }

    #[test]
    fn edit_payload_always_carries_reply_markup() {
        let payload = build_edit_payload("1", "7", "text", None).unwrap();
        assert_eq!(
            payload,
            json!({
                "chat_id": "1",
                "message_id": 7,
                "text": "text",
                "reply_markup": {"inline_keyboard": []}
            })
        );
        assert!(matches!(
            build_edit_payload("1", "bad", "text", None),
            Err(TelegramError::Request(_))
        ));
    }

    #[test]
    fn parse_update_handles_message_edited_and_callback_shapes() {
        let message = json!({
            "update_id": 100,
            "message": {
                "message_id": 5,
                "text": "  hello  ",
                "chat": {"id": 123},
                "reply_to_message": {"message_id": 4}
            }
        });
        let parsed = parse_update(&message).unwrap();
        assert_eq!(parsed.kind, UpdateKind::Message);
        assert_eq!(parsed.update_id, Some(100));
        assert_eq!(parsed.external_id().as_deref(), Some("tg:100"));
        assert_eq!(parsed.chat_id.as_deref(), Some("123"));
        assert_eq!(parsed.message_id, Some(5));
        assert_eq!(parsed.reply_to_message_id, Some(4));
        assert_eq!(parsed.text, "hello");

        let edited = json!({
            "update_id": 101,
            "edited_message": {
                "message_id": 6,
                "text": "edited",
                "chat": {"id": "abc"}
            }
        });
        let parsed = parse_update(&edited).unwrap();
        assert_eq!(parsed.kind, UpdateKind::EditedMessage);
        assert_eq!(parsed.chat_id.as_deref(), Some("abc"));
        assert_eq!(parsed.text, "edited");

        let callback = json!({
            "update_id": 102,
            "callback_query": {
                "id": "cb-1",
                "data": "ctx:2026-06-10:sleep:good",
                "message": {
                    "message_id": 9,
                    "text": "question",
                    "chat": {"id": 555}
                }
            }
        });
        let parsed = parse_update(&callback).unwrap();
        assert_eq!(parsed.kind, UpdateKind::CallbackQuery);
        assert_eq!(parsed.chat_id.as_deref(), Some("555"));
        assert_eq!(parsed.message_id, Some(9));
        assert_eq!(parsed.callback_query_id.as_deref(), Some("cb-1"));
        assert_eq!(
            parsed.callback_data.as_deref(),
            Some("ctx:2026-06-10:sleep:good")
        );
        assert_eq!(parsed.callback_message_text.as_deref(), Some("question"));

        let other = parse_update(&json!({"update_id": 103})).unwrap();
        assert_eq!(other.kind, UpdateKind::Other);
        assert!(parse_update(&json!([])).is_none());
        assert!(parse_update(&json!("text")).is_none());
    }

    #[test]
    fn chat_id_of_matches_the_python_holder_order() {
        let callback = json!({
            "update_id": 1,
            "message": {"chat": {"id": 1}},
            "edited_message": {"chat": {"id": 2}},
            "callback_query": {"message": {"chat": {"id": 3}}}
        });
        assert_eq!(chat_id_of(&callback).as_deref(), Some("1"));
        let callback_only =
            json!({"update_id": 1, "callback_query": {"message": {"chat": {"id": 3}}}});
        assert_eq!(chat_id_of(&callback_only).as_deref(), Some("3"));
        assert_eq!(chat_id_of(&json!({"update_id": 1})), None);
    }

    #[tokio::test]
    async fn notifier_sends_via_bot_token_path_and_returns_message_id() {
        let mut server = spawn_mock(vec![MockResponse::json(
            200,
            "OK",
            r#"{"ok":true,"result":{"message_id":42}}"#,
        )])
        .await;
        let notifier = TelegramNotifier::with_base_url("TOKEN", "123", &server.base_url);
        let buttons = vec![Button::new("one", "1")];
        let message_id = notifier
            .send("hello", Some(&buttons), Some("7"))
            .await
            .expect("send");
        assert_eq!(message_id, "42");
        server.wait().await;
        let reqs = recorded(&server.requests);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].target, "/botTOKEN/sendMessage");
        let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(body["chat_id"], "123");
        assert_eq!(body["text"], "hello");
        assert_eq!(body["reply_to_message_id"], 7);
        assert_eq!(body["allow_sending_without_reply"], true);
    }

    #[tokio::test]
    async fn bot_api_errors_use_description_or_text_and_not_configured_fails() {
        let mut server = spawn_mock(vec![MockResponse::json(
            400,
            "Bad Request",
            r#"{"ok":false,"description":"chat not found"}"#,
        )])
        .await;
        let notifier = TelegramNotifier::with_base_url("TOKEN", "123", &server.base_url);
        let err = notifier.send("hello", None, None).await.unwrap_err();
        match err {
            TelegramError::Api {
                method,
                status,
                message,
            } => {
                assert_eq!(method, "sendMessage");
                assert_eq!(status, 400);
                assert_eq!(message, "chat not found");
            }
            other => panic!("unexpected error: {other}"),
        }
        server.wait().await;

        let config = TelegramConfig::default();
        assert!(matches!(
            send_message(&config, "1", "text", None, None).await,
            Err(TelegramError::NotConfigured)
        ));
        assert!(TelegramNotifier::from_telegram_config(config).is_none());
    }

    #[tokio::test]
    async fn request_errors_never_leak_the_bot_token() {
        let (_socket, addr) = crate::test_http::unreachable_endpoint();
        let base_url = format!("http://{addr}");
        let err = call_bot_api("SECRET_BOT_TOKEN", &base_url, "sendMessage", &json!({}))
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(!text.contains("SECRET_BOT_TOKEN"), "{text}");
        assert!(!text.contains(&addr.to_string()), "{text}");
        assert!(text.contains("Telegram request failed"), "{text}");
    }

    #[tokio::test]
    async fn api_errors_redact_token_echoed_in_body() {
        let mut server = spawn_mock(vec![MockResponse::json(
            400,
            "Bad Request",
            r#"{"ok":false,"description":"bad token SECRET_BOT_TOKEN"}"#,
        )])
        .await;
        let notifier = TelegramNotifier::with_base_url("SECRET_BOT_TOKEN", "123", &server.base_url);
        let err = notifier.send("hello", None, None).await.unwrap_err();
        let text = err.to_string();
        assert!(!text.contains("SECRET_BOT_TOKEN"), "{text}");
        assert!(text.contains("[REDACTED]"), "{text}");
        server.wait().await;
    }

    #[tokio::test]
    async fn telegram_does_not_follow_redirects() {
        let mut target = spawn_mock(vec![MockResponse::json(
            200,
            "OK",
            r#"{"ok":true,"result":{"message_id":1}}"#,
        )])
        .await;
        let mut redirector = spawn_mock(vec![MockResponse::json(302, "Found", "").with_header(
            "Location",
            &format!("{}/botTOKEN/sendMessage", target.base_url),
        )])
        .await;
        let notifier = TelegramNotifier::with_base_url("TOKEN", "123", &redirector.base_url);
        let err = notifier.send("hello", None, None).await.unwrap_err();
        assert!(
            matches!(err, TelegramError::Api { status: 302, .. }),
            "unexpected error: {err}"
        );
        redirector.wait().await;
        assert!(recorded(&target.requests).is_empty());
        target.abort();
    }
}
