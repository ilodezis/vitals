//! UI language preference — stored in ``app_settings``, cached in Redis.
//!
//! Mirrors the ``modules_service`` pattern: DB is source of truth, Redis is a
//! read-through cache with 300 s TTL. Supported codes: ``"en"`` (default),
//! ``"ru"``.

use serde_json::Value;
use vitals_core::db::Conn;
use vitals_core::CoreResult;
use vitals_runtime::RedisHandle;

use crate::store;

pub const SETTINGS_KEY: &str = "ui_language";
pub const REDIS_KEY: &str = "settings:ui_language";
pub const REDIS_TTL: u64 = 300;
pub const SUPPORTED: &[&str] = &["en", "ru"];
pub const DEFAULT: &str = "en";

pub fn is_supported(lang: &str) -> bool {
    SUPPORTED.contains(&lang)
}

/// Coerce a raw value to a supported language code (default ``en``).
pub fn sanitize(raw: &Value) -> &'static str {
    match raw {
        Value::String(s) if s == "ru" => "ru",
        Value::String(s) if s == "en" => "en",
        _ => DEFAULT,
    }
}

fn sanitize_str(raw: &str) -> &'static str {
    if raw == "ru" {
        "ru"
    } else if raw == "en" {
        "en"
    } else {
        DEFAULT
    }
}

/// Prime the Redis cache with a resolved language. Best-effort (logged on fail).
pub async fn prime_cache(redis: Option<&RedisHandle>, lang: &str) {
    let Some(redis) = redis else { return };
    if !redis.set_ex(REDIS_KEY, lang, REDIS_TTL).await {
        tracing::warn!("language: Redis prime failed");
    }
}

/// Resolve the UI language without mutating global/task-local state.
///
/// Order: Redis cache -> DB (``app_settings.ui_language``) -> default.
pub async fn read_language(conn: &mut Conn, redis: Option<&RedisHandle>) -> String {
    if let Some(redis) = redis {
        if let Some(cached) = redis.get(REDIS_KEY).await {
            if !cached.is_empty() {
                return sanitize_str(&cached).to_string();
            }
        }
    }

    match store::read_json(conn, SETTINGS_KEY).await {
        Ok(Some(value)) => {
            let lang = sanitize(&value).to_string();
            prime_cache(redis, &lang).await;
            lang
        }
        Ok(None) => {
            tracing::debug!("language: no app_settings row; using default '{}'", DEFAULT);
            DEFAULT.to_string()
        }
        Err(e) => {
            tracing::warn!("language: DB read failed; using default: {e}");
            DEFAULT.to_string()
        }
    }
}

/// Resolve the UI language and update the current task/thread language.
/// Prefer [`read_language`] + `vitals_core::i18n::with_lang` in new callers.
pub async fn get_language(conn: &mut Conn, redis: Option<&RedisHandle>) -> String {
    let lang = read_language(conn, redis).await;
    vitals_core::i18n::set_current_lang(&lang);
    lang
}

/// Persist a supported language (invalid values coerce to ``en``), prime cache.
pub async fn set_language(
    conn: &mut Conn,
    lang: &str,
    redis: Option<&RedisHandle>,
) -> CoreResult<String> {
    let lang = sanitize_str(lang).to_string();
    store::write_json(conn, SETTINGS_KEY, &Value::String(lang.clone())).await?;
    prime_cache(redis, &lang).await;
    Ok(lang)
}
