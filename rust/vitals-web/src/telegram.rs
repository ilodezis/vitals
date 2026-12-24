//! Telegram webhook (`POST /tg/{secret_path}`), ported from
//! `web/routers/telegram.py`. Layered: random secret path, Telegram's secret
//! header token, constant-time comparison, per-IP rate limit, and chat-id
//! filtering. Fail-closed while unconfigured.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header::HeaderMap;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use vitals_runtime::{AppState, RedisHandle};

use crate::auth::{check_login_rate, ConnectInfoOrParts};
use crate::http_util::json as json_resp;

/// Bounds one Telegram update's processing (LLM parser/reply max ~90 s).
pub const UPDATE_LOCK_TTL_SECONDS: u64 = 180;

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/tg/{secret_path}", post(telegram_webhook))
}

/// Redis idempotency key for a Telegram `update_id`, mirroring the DB raw
/// payload external id (`tg:<id>`).
pub fn update_lock_key(update: &Value) -> Option<String> {
    let id = update.get("update_id").filter(|v| !v.is_null())?;
    let text = match id {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    };
    if text.is_empty() {
        None
    } else {
        Some(format!("tg:{text}"))
    }
}

pub struct UpdateLockGuard {
    redis: RedisHandle,
    key: String,
    token: String,
    held: bool,
}

impl UpdateLockGuard {
    pub async fn release(mut self) {
        if !self.held {
            return;
        }
        self.held = false;
        if !self.redis.del_if_eq(&self.key, &self.token).await {
            tracing::warn!(lock = %self.key, "could not release telegram update lock");
        }
    }
}

impl Drop for UpdateLockGuard {
    fn drop(&mut self) {
        if !self.held {
            return;
        }
        let redis = self.redis.clone();
        let key = self.key.clone();
        let token = self.token.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = redis.del_if_eq(&key, &token).await;
            });
        }
    }
}

pub enum UpdateLock {
    Acquired(UpdateLockGuard),
    Busy,
    Unavailable,
}

/// Atomically claim a Telegram update before any DB/LLM work. `Busy` means a
/// concurrent retry is already processing it; `Unavailable` falls back to the
/// existing DB raw-payload dedupe when Redis is down.
pub async fn acquire_update_lock(redis: &RedisHandle, key: &str, ttl_seconds: u64) -> UpdateLock {
    let token = uuid::Uuid::new_v4().simple().to_string();
    match redis.set_nx_ex_result(key, &token, ttl_seconds).await {
        Ok(true) => UpdateLock::Acquired(UpdateLockGuard {
            redis: redis.clone(),
            key: key.to_string(),
            token,
            held: true,
        }),
        Ok(false) => UpdateLock::Busy,
        Err(error) => {
            tracing::warn!(
                lock = key,
                error = %error,
                "telegram update lock unavailable; falling back to raw-payload dedupe"
            );
            UpdateLock::Unavailable
        }
    }
}

async fn telegram_webhook(
    State(state): State<Arc<AppState>>,
    Path(secret_path): Path<String>,
    ConnectInfoOrParts(ip): ConnectInfoOrParts,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_login_rate(&state, "telegram", &ip, 60, 60).await {
        return resp;
    }

    let cfg = state.config();
    let expected_path = &cfg.telegram_webhook_path;
    let expected_secret = &cfg.telegram_webhook_secret;
    if expected_path.is_empty() || expected_secret.is_empty() {
        tracing::warn!("telegram webhook hit while unconfigured");
        return json_resp(StatusCode::UNAUTHORIZED, &json!({"detail": "unauthorized"}));
    }

    let header = headers
        .get("x-telegram-bot-api-secret-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    // Always run both comparisons so timing does not reveal which half matched.
    let path_ok = vitals_security::constant_time_eq_str(&secret_path, expected_path);
    let secret_ok = vitals_security::constant_time_eq_str(header, expected_secret);
    if !(path_ok && secret_ok) {
        return json_resp(StatusCode::UNAUTHORIZED, &json!({"detail": "unauthorized"}));
    }

    let update: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            tracing::info!("telegram webhook: unparseable body, discarded");
            return json_resp(StatusCode::OK, &json!({"ok": true}));
        }
    };
    if !update.is_object() {
        return json_resp(StatusCode::OK, &json!({"ok": true}));
    }

    let chat_id = vitals_proactive::inbound::chat_id_of(&update);
    let allowed = !cfg.telegram_chat_id.is_empty()
        && chat_id.as_deref() == Some(cfg.telegram_chat_id.as_str());
    if !allowed {
        tracing::info!(
            "telegram webhook: update from chat {} discarded",
            chat_id.as_deref().unwrap_or("none")
        );
        return json_resp(StatusCode::OK, &json!({"ok": true}));
    }

    // A retry with the same update_id finds the committed raw row before
    // any model call. Without an id we cannot safely replay a request.
    let key = update_lock_key(&update);
    let storage_failure = || {
        if key.is_some() {
            json_resp(StatusCode::SERVICE_UNAVAILABLE, &json!({"ok": false}))
        } else {
            json_resp(StatusCode::OK, &json!({"ok": true}))
        }
    };
    let lock_guard = match key.as_deref() {
        Some(key) => match acquire_update_lock(&state.redis, key, UPDATE_LOCK_TTL_SECONDS).await {
            UpdateLock::Acquired(guard) => Some(guard),
            UpdateLock::Busy => {
                // The first handler may still fail before saving the message.
                tracing::info!(lock = %key, "telegram update still in progress");
                return storage_failure();
            }
            UpdateLock::Unavailable => None,
        },
        None => None,
    };

    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("telegram webhook: db acquire failed: {e}");
            if let Some(lock) = lock_guard {
                lock.release().await;
            }
            return storage_failure();
        }
    };
    let notifier = vitals_notify::channels::build_notifier(Some(&cfg));
    let result = match vitals_proactive::inbound::handle_update(
        &mut conn,
        &update,
        notifier.as_deref(),
        None,
    )
    .await
    {
        Ok(()) => conn.commit().await,
        Err(e) => {
            let _ = conn.rollback().await;
            Err(e)
        }
    };
    drop(conn);
    if let Some(lock) = lock_guard {
        lock.release().await;
    }
    if let Err(e) = result {
        tracing::error!("telegram update failed: {e}");
        if matches!(e, vitals_core::errors::CoreError::Db(_)) {
            return storage_failure();
        }
    }
    json_resp(StatusCode::OK, &json!({"ok": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn update_lock_is_atomic_busy_and_released() {
        let redis = RedisHandle::memory();
        let key = update_lock_key(&json!({"update_id": 77})).expect("key");
        assert_eq!(key, "tg:77");
        let guard = match acquire_update_lock(&redis, &key, UPDATE_LOCK_TTL_SECONDS).await {
            UpdateLock::Acquired(guard) => guard,
            _ => panic!("first acquire must win"),
        };
        assert!(matches!(
            acquire_update_lock(&redis, &key, UPDATE_LOCK_TTL_SECONDS).await,
            UpdateLock::Busy
        ));
        guard.release().await;
        let again = match acquire_update_lock(&redis, &key, UPDATE_LOCK_TTL_SECONDS).await {
            UpdateLock::Acquired(guard) => guard,
            _ => panic!("released lock must be acquirable"),
        };
        again.release().await;
    }

    #[tokio::test]
    async fn update_lock_falls_back_when_redis_is_unavailable() {
        assert!(update_lock_key(&json!({"update_id": 77})).is_some());
        assert!(update_lock_key(&json!({})).is_none());
        let redis = RedisHandle::unavailable();
        assert!(matches!(
            acquire_update_lock(&redis, "tg:88", UPDATE_LOCK_TTL_SECONDS).await,
            UpdateLock::Unavailable
        ));
    }
}
