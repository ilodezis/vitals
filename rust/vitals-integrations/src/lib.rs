//! External integrations for Vitals: Garmin Connect, Hevy, OpenRouter LLM /
//! vision helpers, Telegram Bot API, HelloCubic display and the ESPHome
//! environment station.
//!
//! # Garmin token format
//!
//! The built-in Garmin Connect protocol client (`garmin_proto`) persists an
//! OAuth1 + OAuth2 token pair:
//!
//! * Redis key `garmin:session` holds JSON
//!   `{"oauth1": {...}, "oauth2": {...}}` (24 h TTL).
//! * Disk token dir holds `<dir>/oauth1_token.json` and `<dir>/oauth2_token.json`.
//!
//! Unrecognized or incomplete cached sessions are detected locally and ignored
//! so the next run performs a single login guarded by the Redis login breaker.
//!
//! # PDF vision rasterisation
//!
//! `vision::file_to_image_urls` encodes images directly and rasterises PDF
//! pages with `pdftoppm` (poppler-utils, installed in the runtime Docker
//! image) at 150 dpi. On hosts without poppler it returns
//! `VisionError::PdfRasterizerUnavailable`; callers that already rendered PNGs
//! can still use `vision::pdf_pages_to_image_urls`.

pub mod cubic;
pub mod esphome;
pub mod garmin;
mod garmin_proto;
pub mod hevy;
pub mod http;
pub mod llm;
pub mod telegram;
pub mod vision;

#[cfg(test)]
mod test_http;

pub use cubic::{upload_and_set, CubicError};
pub use esphome::{
    parse_snapshot, StationClient, StationError, StationSnapshot, ALLOWED_PATHS, BAD_RESPONSE,
    BAD_STATUS, CONTRACT_VERSION, MAX_BOOT_CHARS, MAX_EXTRA_BYTES, MAX_EXTRA_KEYS,
    MAX_EXTRA_KEY_CHARS, MAX_RESPONSE_BYTES, NOT_CONFIGURED, SNAPSHOT_PATH, TIMEOUT_ERR, TOO_LARGE,
    UNAUTHORIZED, UNSUPPORTED_VERSION,
};
pub use garmin::{
    login_breaker_state, GarminClient, GarminConfig, GarminError, GarminOperations,
    LoginBreakerState, FAILED_KEY, LOGIN_ATTEMPTS_KEY, LOGIN_PAUSE_KEY, LOGIN_PAUSE_SECONDS,
    MAX_LOGINS_PER_DAY, REDIS_SESSION_KEY, SESSION_TTL_SECONDS,
};
pub use hevy::{HevyClient, HevyConfig, HevyError};
pub use llm::{
    ChatCompletionChoice, CompleteOptions, ExtractOptions, LlmClient, LlmConfig, LlmError,
};
pub use telegram::{
    call_bot_api, chat_id_of, parse_update, send_message, Button, ParsedUpdate, TelegramConfig,
    TelegramError, TelegramNotifier, UpdateKind, MAX_TEXT, TELEGRAM_API,
};
pub use vision::{
    file_to_image_urls, file_to_image_urls_async, image_data_url, is_pdf, pdf_pages_to_image_urls,
    VisionError,
};
