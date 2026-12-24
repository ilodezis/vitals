//! Delivery channel abstraction.
//!
//! `Notifier` is the whole contract: send some text, optionally with tap-buttons,
//! optionally as a reply to an earlier message; get back the channel's own id for
//! what was sent (so a later reply can be matched to it) — plus redraw one already
//! sent. Nothing above this module knows a chat id or depends on Telegram.

use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use tracing::debug;
use vitals_core::config::CoreConfig;
use vitals_integrations::telegram as tg;

pub const TELEGRAM_API: &str = tg::TELEGRAM_API;
pub const TIMEOUT_SECONDS: f64 = tg::TIMEOUT_SECONDS as f64;
// Bot API hard limit (UTF-16 code units). Truncating visibly beats silent drops.
pub use vitals_integrations::telegram::{clip_text as clip, MAX_TEXT};

/// One button = (visible label, callback payload). A flat list renders one button
/// per row.
pub type Button = (String, String);
pub type Buttons = Vec<Button>;

/// Channel-level failure message. Delivery treats any error as a transport drop.
pub type NotifyResult<T> = Result<T, String>;

fn to_tg_buttons(buttons: Option<&Buttons>) -> Option<Vec<tg::Button>> {
    buttons.map(|list| {
        list.iter()
            .map(|(label, data)| tg::Button::new(label.as_str(), data.as_str()))
            .collect()
    })
}

pub fn keyboard(buttons: Option<&Buttons>) -> Value {
    let converted = to_tg_buttons(buttons);
    tg::build_keyboard(converted.as_deref())
}

/// The exact JSON payload for Telegram's `sendMessage`.
pub fn build_send_payload(
    chat_id: &str,
    text: &str,
    buttons: Option<&Buttons>,
    reply_to: Option<&str>,
) -> NotifyResult<Value> {
    // No parse_mode: messages are plain prose so arbitrary '_' or '*' characters
    // never fail delivery.
    let converted = to_tg_buttons(buttons);
    tg::build_send_payload(chat_id, text, converted.as_deref(), reply_to)
        .map_err(|err| err.to_string())
}

/// The exact JSON payload for Telegram's `editMessageText`.
/// `reply_markup` always rides along, empty included: left out entirely,
/// Telegram keeps the previous keyboard.
pub fn build_edit_payload(
    chat_id: &str,
    message_id: &str,
    text: &str,
    buttons: Option<&Buttons>,
) -> NotifyResult<Value> {
    let converted = to_tg_buttons(buttons);
    tg::build_edit_payload(chat_id, message_id, text, converted.as_deref())
        .map_err(|err| err.to_string())
}

/// The exact JSON payload for Telegram's `answerCallbackQuery`.
pub fn build_callback_payload(callback_id: &str, text: &str) -> Value {
    tg::build_answer_callback_payload(callback_id, text)
}

#[async_trait]
pub trait Notifier: Send + Sync {
    fn channel(&self) -> &str;

    /// Deliver `text`; return the channel's id for the sent message.
    async fn send(
        &self,
        text: &str,
        buttons: Option<&Buttons>,
        reply_to: Option<&str>,
    ) -> NotifyResult<String>;

    /// Acknowledge a button tap (no-op on channels without buttons).
    async fn answer_callback(&self, callback_id: &str, text: &str) -> NotifyResult<()>;

    /// Redraw an already-sent message (no-op where the channel can't).
    async fn edit(
        &self,
        message_id: &str,
        text: &str,
        buttons: Option<&Buttons>,
    ) -> NotifyResult<()>;
}

/// Thin adapter over `vitals_integrations::telegram::TelegramNotifier` so all
/// outbound sends, edits and callbacks reuse a pooled `reqwest::Client`.
#[derive(Debug, Clone)]
pub struct TelegramNotifier {
    inner: tg::TelegramNotifier,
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
        let base_url = base_url.into();
        let base_url = base_url.trim_end_matches('/').to_string();
        Self {
            inner: tg::TelegramNotifier::with_base_url(token, chat_id, base_url),
        }
    }

    pub fn chat_id(&self) -> &str {
        self.inner.chat_id()
    }

    pub fn base_url(&self) -> &str {
        &self.inner.config().base_url
    }

    pub async fn call(&self, method: &str, payload: &Value) -> NotifyResult<Value> {
        self.inner
            .call(method, payload)
            .await
            .map_err(|err| err.to_string())
    }
}

#[async_trait]
impl Notifier for TelegramNotifier {
    fn channel(&self) -> &str {
        self.inner.channel()
    }

    async fn send(
        &self,
        text: &str,
        buttons: Option<&Buttons>,
        reply_to: Option<&str>,
    ) -> NotifyResult<String> {
        let converted = to_tg_buttons(buttons);
        self.inner
            .send(text, converted.as_deref(), reply_to)
            .await
            .map_err(|err| err.to_string())
    }

    async fn answer_callback(&self, callback_id: &str, text: &str) -> NotifyResult<()> {
        self.inner
            .answer_callback(callback_id, text)
            .await
            .map_err(|err| err.to_string())
    }

    async fn edit(
        &self,
        message_id: &str,
        text: &str,
        buttons: Option<&Buttons>,
    ) -> NotifyResult<()> {
        let converted = to_tg_buttons(buttons);
        self.inner
            .edit(message_id, text, converted.as_deref())
            .await
            .map_err(|err| err.to_string())
    }
}

/// The factory. `None` = no channel configured — callers treat that as "stay
/// quiet", which is how the app behaves before the bot exists.
pub fn build_notifier(config: Option<&CoreConfig>) -> Option<Arc<dyn Notifier>> {
    let loaded;
    let config = match config {
        Some(c) => c,
        None => match CoreConfig::load() {
            Ok(c) => {
                loaded = c;
                &loaded
            }
            Err(err) => {
                debug!(error = %err, "could not load config; no delivery channel");
                return None;
            }
        },
    };
    if !config.telegram_bot_token.is_empty() && !config.telegram_chat_id.is_empty() {
        Some(Arc::new(TelegramNotifier::new(
            config.telegram_bot_token.clone(),
            config.telegram_chat_id.clone(),
        )))
    } else {
        debug!("no delivery channel configured; proactive messages are dropped");
        None
    }
}
