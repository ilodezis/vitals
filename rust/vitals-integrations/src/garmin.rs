//! Garmin Connect client backed by the native `garmin_proto` module.
//!
//! Safety invariants enforced at this layer:
//!
//! * a cached token session is never allowed to escalate into a credential
//!   login (resumed clients are built with empty credentials, and token load is
//!   local-only);
//! * credential logins are rationed by the Redis breaker (3 per 24 h, then a
//!   6 h pause);
//! * token persistence failures are collected in `token_warnings`.

use crate::garmin_proto::{
    ActivityFilters, Clock, Credentials, Error as CrateError, GarminConnect, OAuth1Token,
    OAuth2Token, WeightUnit,
};
use crate::http::encode_path_segment;
use async_trait::async_trait;
use jiff::civil::{Date, DateTime};
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use vitals_core::config::CoreConfig;
use vitals_runtime::{acquire_lock, LockOutcome, RedisHandle};

pub const REDIS_SESSION_KEY: &str = "garmin:session";
pub const SESSION_TTL_SECONDS: u64 = 24 * 3600;
pub const LOGIN_ATTEMPTS_KEY: &str = "garmin:login_attempts";
pub const LOGIN_PAUSE_KEY: &str = "garmin:login_pause";
pub const LOGIN_LOCK_KEY: &str = "garmin:login_lock";
pub const LOGIN_LOCK_TTL_SECONDS: u64 = 120;
pub const MAX_LOGINS_PER_DAY: i64 = 3;
pub const LOGIN_PAUSE_SECONDS: u64 = 6 * 3600;
pub const FAILED_KEY: &str = "_failed";

/// Maximum pages fetched for one `fetch_activities` call (Python parity guard).
const MAX_ACTIVITY_PAGES: usize = 2000;
const ACTIVITIES_PAGE_LIMIT: i64 = 20;

#[derive(Debug, Clone, thiserror::Error)]
pub enum GarminError {
    #[error("VITALS_GARMIN_EMAIL / VITALS_GARMIN_PASSWORD not set")]
    NotConfigured,
    #[error("{0}")]
    Auth(String),
    /// Authentication failed for a transient reason (refresh timeout, 5xx,
    /// network error). Callers should surface the failure but must not wipe
    /// cached/disk tokens or discard the session.
    #[error("{0}")]
    TransientAuth(String),
    #[error("Garmin requires an MFA code")]
    MfaRequired,
    #[error("{0}")]
    LoginThrottled(String),
    /// Another worker currently holds the distributed login lock. Distinct
    /// from [`Self::LoginThrottled`] so callers do not raise a lockout alert.
    #[error("{0}")]
    LoginInProgress(String),
    #[error("{0}")]
    Request(String),
    #[error("{0}")]
    Other(String),
}

impl GarminError {
    /// True for any credential/session failure (auth, MFA, breaker throttled).
    pub fn is_auth(&self) -> bool {
        matches!(
            self,
            GarminError::Auth(_)
                | GarminError::TransientAuth(_)
                | GarminError::MfaRequired
                | GarminError::LoginThrottled(_)
        )
    }

    /// Only a definitive token/session rejection may invalidate the stored
    /// session. Transient refresh failures must leave the cache intact.
    pub fn invalidates_session(&self) -> bool {
        matches!(self, GarminError::Auth(_))
    }

    pub fn is_throttled(&self) -> bool {
        matches!(self, GarminError::LoginThrottled(_))
    }

    pub fn is_mfa(&self) -> bool {
        matches!(self, GarminError::MfaRequired)
    }
}

#[derive(Debug, Clone)]
pub struct GarminConfig {
    pub email: String,
    pub password: String,
    pub token_dir: String,
    pub timezone: String,
    /// `garmin.com` or `garmin.cn`.
    pub domain: String,
    /// Optional `(sso_origin, connect_api, connect_modern)` override (proxy/test).
    pub base_urls: Option<(String, String, String)>,
    pub oauth_consumer_url: Option<String>,
    /// 0 reproduces Python's fail-fast rate-limit behaviour (the crate default is 3).
    pub rate_limit_retries: u32,
    pub request_timeout: Option<Duration>,
    pub refresh_deadline: Option<Duration>,
}

impl Default for GarminConfig {
    fn default() -> Self {
        Self {
            email: String::new(),
            password: String::new(),
            token_dir: "/data/garmin_session".to_string(),
            timezone: "UTC".to_string(),
            domain: "garmin.com".to_string(),
            base_urls: None,
            oauth_consumer_url: None,
            rate_limit_retries: 0,
            request_timeout: Some(Duration::from_secs(15)),
            refresh_deadline: None,
        }
    }
}

impl GarminConfig {
    pub fn from_core(core: &CoreConfig) -> Self {
        Self {
            email: core.garmin_email.clone(),
            password: core.garmin_password.clone(),
            token_dir: core.garmin_token_dir.clone(),
            timezone: core.timezone.clone(),
            ..Self::default()
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.email.is_empty() && !self.password.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginBreakerState {
    pub used: i64,
    pub max: i64,
    pub paused: Option<bool>,
}

/// Read-only breaker state for the settings card. An absent Redis reports
/// `paused: None` (unreadable is not "fine"), matching the Python API.
pub async fn login_breaker_state(redis: Option<&RedisHandle>) -> LoginBreakerState {
    let Some(redis) = redis else {
        return LoginBreakerState {
            used: 0,
            max: MAX_LOGINS_PER_DAY,
            paused: None,
        };
    };
    if !redis.ping().await {
        return LoginBreakerState {
            used: 0,
            max: MAX_LOGINS_PER_DAY,
            paused: None,
        };
    }
    let used = redis
        .get(LOGIN_ATTEMPTS_KEY)
        .await
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .unwrap_or(0);
    let paused = redis
        .get(LOGIN_PAUSE_KEY)
        .await
        .is_some_and(|raw| !raw.is_empty());
    LoginBreakerState {
        used,
        max: MAX_LOGINS_PER_DAY,
        paused: Some(paused),
    }
}

#[derive(Serialize, Deserialize)]
struct CachedTokens {
    oauth1: OAuth1Token,
    oauth2: OAuth2Token,
}

fn tokens_are_valid(oauth1: &OAuth1Token, oauth2: &OAuth2Token) -> bool {
    let non_empty = |s: Option<&str>| s.is_some_and(|v| !v.is_empty());
    non_empty(oauth1.oauth_token())
        && non_empty(oauth1.oauth_token_secret())
        && non_empty(oauth2.access_token())
}

fn parse_cached_tokens(raw: &str) -> Result<(OAuth1Token, OAuth2Token), String> {
    let cached: CachedTokens = serde_json::from_str(raw)
        .map_err(|e| format!("not a garmin-connect v1 token session: {e}"))?;
    if !tokens_are_valid(&cached.oauth1, &cached.oauth2) {
        return Err("cached session is missing required token fields".to_string());
    }
    Ok((cached.oauth1, cached.oauth2))
}

fn serialize_cached_tokens(oauth1: &OAuth1Token, oauth2: &OAuth2Token) -> Result<String, String> {
    serde_json::to_string(&CachedTokens {
        oauth1: oauth1.clone(),
        oauth2: oauth2.clone(),
    })
    .map_err(|e| e.to_string())
}

#[derive(Debug)]
struct VitalsClock {
    tz: TimeZone,
}

impl Clock for VitalsClock {
    fn nonce(&self) -> String {
        uuid::Uuid::new_v4().simple().to_string()
    }

    fn timestamp(&self) -> u64 {
        u64::try_from(Timestamp::now().as_second()).unwrap_or(0)
    }

    fn now_ms(&self) -> i64 {
        Timestamp::now().as_millisecond()
    }

    fn offset_seconds_at(&self, ms: i64) -> i32 {
        Timestamp::from_millisecond(ms)
            .map(|ts| self.tz.to_offset(ts).seconds())
            .unwrap_or(0)
    }
}

fn local_noon_utc(date: Date, tz: &TimeZone) -> Result<Timestamp, GarminError> {
    let naive = date.at(12, 0, 0, 0);
    local_naive_to_utc(naive, tz).map_err(|_| {
        GarminError::Other(format!(
            "local noon {naive} does not exist in the configured timezone"
        ))
    })
}

fn local_naive_to_utc(naive: DateTime, tz: &TimeZone) -> Result<Timestamp, GarminError> {
    let amb = tz.to_ambiguous_timestamp(naive);
    match amb.offset() {
        AmbiguousOffset::Unambiguous { offset } => offset
            .to_timestamp(naive)
            .map_err(|e| GarminError::Other(format!("invalid local time {naive}: {e}"))),
        AmbiguousOffset::Fold { before, .. } => before
            .to_timestamp(naive)
            .map_err(|e| GarminError::Other(format!("invalid local time {naive}: {e}"))),
        AmbiguousOffset::Gap { .. } => Err(GarminError::Other(format!(
            "local time {naive} does not exist in the configured timezone"
        ))),
    }
}

fn http_status(message: &str) -> Option<u16> {
    let rest = message.strip_prefix("ERROR: (")?;
    rest.split(')').next()?.parse::<u16>().ok()
}

fn login_error_is_rate_limit(err: &CrateError) -> bool {
    match err {
        CrateError::RateLimited { .. } => true,
        CrateError::Http(message) => matches!(http_status(message), Some(429) | Some(427)),
        CrateError::InMethod { source, .. } => {
            source.as_deref().is_some_and(login_error_is_rate_limit)
        }
        _ => false,
    }
}

fn looks_like_oauth_refresh_failure(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    ["invalid_grant", "invalid_token"]
        .iter()
        .any(|needle| lower.contains(needle))
}

fn classify_crate_error(err: CrateError) -> GarminError {
    fn inspect(err: &CrateError) -> Option<GarminError> {
        match err {
            CrateError::NotLoggedIn => Some(GarminError::Auth(
                "Garmin answered 401 and the client holds no OAuth2 token".to_string(),
            )),
            CrateError::RefreshFailed(message) => {
                if looks_like_oauth_refresh_failure(message) {
                    Some(GarminError::Auth(format!(
                        "Garmin token refresh failed: {message}"
                    )))
                } else {
                    Some(GarminError::TransientAuth(format!(
                        "Garmin token refresh failed: {message}"
                    )))
                }
            }
            CrateError::RefreshTimeout(ms) => Some(GarminError::TransientAuth(format!(
                "Garmin token refresh timed out after {ms}ms"
            ))),
            CrateError::MfaRequired => Some(GarminError::MfaRequired),
            CrateError::Http(message) => {
                let status = http_status(message);
                let definitive = status == Some(401)
                    || (status == Some(400) && looks_like_oauth_refresh_failure(message));
                if definitive {
                    Some(GarminError::Auth(message.clone()))
                } else {
                    None
                }
            }
            CrateError::InMethod { source, .. } => source.as_deref().and_then(inspect),
            _ => None,
        }
    }
    inspect(&err).unwrap_or_else(|| GarminError::Request(err.to_string()))
}

fn is_falsy(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(v) => !*v,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
    }
}

/// The crate represents an empty 2xx body as `""`; Python's transport turned
/// 204 into `{}`. Normalize for response parity.
fn normalize_response_body(value: Value) -> Value {
    match value {
        Value::String(s) if s.is_empty() => Value::Object(Map::new()),
        other => other,
    }
}

struct Inner {
    config: GarminConfig,
    redis: Option<RedisHandle>,
    clock_tz: TimeZone,
    cached: AsyncMutex<Option<Arc<GarminConnect>>>,
    token_warnings: StdMutex<Vec<String>>,
    last_tokens: StdMutex<Option<String>>,
    display_name: AsyncMutex<Option<String>>,
}

#[derive(Clone)]
pub struct GarminClient {
    inner: Arc<Inner>,
}

impl GarminClient {
    pub fn new(config: GarminConfig, redis: Option<RedisHandle>) -> Self {
        let clock_tz = TimeZone::get(&config.timezone).unwrap_or(TimeZone::UTC);
        Self {
            inner: Arc::new(Inner {
                config,
                redis,
                clock_tz,
                cached: AsyncMutex::new(None),
                token_warnings: StdMutex::new(Vec::new()),
                last_tokens: StdMutex::new(None),
                display_name: AsyncMutex::new(None),
            }),
        }
    }

    pub fn from_config(core: &CoreConfig, redis: Option<RedisHandle>) -> Self {
        Self::new(GarminConfig::from_core(core), redis)
    }

    pub fn config(&self) -> &GarminConfig {
        &self.inner.config
    }

    pub fn is_configured(&self) -> bool {
        self.inner.config.is_configured()
    }

    /// Token-store failures collected during this client's life.
    pub fn token_warnings(&self) -> Vec<String> {
        self.inner
            .token_warnings
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Read and clear the collected token-store failures.
    pub fn take_token_warnings(&self) -> Vec<String> {
        self.inner
            .token_warnings
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default()
    }

    fn warn_token(&self, message: impl Into<String>) {
        let message = message.into();
        tracing::warn!("Garmin token store: {message}");
        if let Ok(mut guard) = self.inner.token_warnings.lock() {
            guard.push(message);
        }
    }

    fn set_last_tokens(&self, raw: Option<String>) {
        if let Ok(mut guard) = self.inner.last_tokens.lock() {
            *guard = raw;
        }
    }

    fn tz(&self) -> Result<TimeZone, GarminError> {
        TimeZone::get(&self.inner.config.timezone).map_err(|_| {
            GarminError::Other(format!("invalid timezone: {}", self.inner.config.timezone))
        })
    }

    fn local_noon(&self, date: Date) -> Result<Timestamp, GarminError> {
        local_noon_utc(date, &self.tz()?)
    }

    fn build_connect(&self, credentials: Credentials) -> Result<GarminConnect, GarminError> {
        let config = &self.inner.config;
        let mut builder = GarminConnect::builder(credentials)
            .clock(Arc::new(VitalsClock {
                tz: self.inner.clock_tz.clone(),
            }))
            .rate_limit_retries(config.rate_limit_retries);
        if let Some((sso, api, modern)) = &config.base_urls {
            builder = builder.base_urls(sso, api, modern);
        } else if !config.domain.is_empty() {
            builder = builder.domain(&config.domain);
        }
        if let Some(url) = &config.oauth_consumer_url {
            builder = builder.oauth_consumer_url(url);
        }
        if let Some(timeout) = config.request_timeout {
            builder = builder.request_timeout(timeout);
        }
        if let Some(deadline) = config.refresh_deadline {
            builder = builder.refresh_deadline(deadline);
        }
        builder
            .build()
            .map_err(|e| GarminError::Other(format!("could not initialise Garmin client: {e}")))
    }

    /// Spend one credential login from the daily allowance, or refuse.
    /// Fails closed when Redis reports an error via a zero increment.
    async fn reserve_login(&self) -> Result<(), GarminError> {
        let Some(redis) = &self.inner.redis else {
            tracing::warn!("Garmin login breaker inactive: no Redis available");
            return Ok(());
        };
        if redis
            .get(LOGIN_PAUSE_KEY)
            .await
            .is_some_and(|value| !value.is_empty())
        {
            return Err(GarminError::LoginThrottled(format!(
                "login paused for up to {}h after the daily limit was hit",
                LOGIN_PAUSE_SECONDS / 3600
            )));
        }
        let used = redis.incr_ex(LOGIN_ATTEMPTS_KEY, SESSION_TTL_SECONDS).await;
        if used <= 0 {
            return Err(GarminError::LoginThrottled(
                "login breaker unavailable: redis counter failed".to_string(),
            ));
        }
        if used > MAX_LOGINS_PER_DAY {
            if !redis
                .set_ex(LOGIN_PAUSE_KEY, "1", LOGIN_PAUSE_SECONDS)
                .await
            {
                tracing::warn!("Garmin login breaker could not persist the pause key");
            }
            return Err(GarminError::LoginThrottled(format!(
                "{MAX_LOGINS_PER_DAY} logins already used in 24h — pausing for {}h",
                LOGIN_PAUSE_SECONDS / 3600
            )));
        }
        Ok(())
    }

    async fn export_serialized(&self, gc: &GarminConnect) -> Result<String, GarminError> {
        let (oauth1, oauth2) = gc
            .export_token()
            .await
            .map_err(|e| GarminError::Other(format!("could not serialise the session: {e}")))?;
        serialize_cached_tokens(&oauth1, &oauth2)
            .map_err(|e| GarminError::Other(format!("could not serialise the session: {e}")))
    }

    async fn store_redis_raw(&self, raw: &str) {
        let Some(redis) = &self.inner.redis else {
            return;
        };
        if raw.is_empty() {
            self.warn_token("the library returned an empty session");
            return;
        }
        if !redis
            .set_ex(REDIS_SESSION_KEY, raw, SESSION_TTL_SECONDS)
            .await
        {
            self.warn_token("could not cache the session in Redis: redis write failed");
        }
    }

    /// Resume from a local token session — Redis first, then the disk store.
    /// Pure local, no network and no credential login. Returns the client and
    /// its serialized token snapshot.
    async fn resume_session(
        &self,
        cached_raw: Option<&str>,
    ) -> Option<(Arc<GarminConnect>, String)> {
        if let Some(raw) = cached_raw.filter(|value| !value.is_empty()) {
            match parse_cached_tokens(raw) {
                Ok((oauth1, oauth2)) => match self.build_connect(Credentials::new("", "")) {
                    Ok(gc) => {
                        let serialized = serialize_cached_tokens(&oauth1, &oauth2)
                            .unwrap_or_else(|_| raw.to_string());
                        gc.load_token(oauth1, oauth2).await;
                        return Some((Arc::new(gc), serialized));
                    }
                    Err(e) => {
                        tracing::info!("Garmin Redis token session unusable: {e}");
                    }
                },
                Err(e) => {
                    tracing::info!("Garmin Redis token session unusable: {e}");
                }
            }
        }

        let token_dir = self.inner.config.token_dir.trim();
        if token_dir.is_empty() {
            return None;
        }
        let gc = match self.build_connect(Credentials::new("", "")) {
            Ok(gc) => gc,
            Err(e) => {
                tracing::info!("Garmin disk token session unusable: {e}");
                return None;
            }
        };
        match gc.load_token_by_file(Path::new(token_dir)).await {
            Ok(()) => match gc.export_token().await {
                Ok((oauth1, oauth2)) if tokens_are_valid(&oauth1, &oauth2) => {
                    match serialize_cached_tokens(&oauth1, &oauth2) {
                        Ok(serialized) => Some((Arc::new(gc), serialized)),
                        Err(e) => {
                            tracing::info!("Garmin disk token session unusable: {e}");
                            None
                        }
                    }
                }
                Ok(_) => {
                    tracing::info!(
                        "Garmin disk token session unusable: cached session is missing required token fields"
                    );
                    None
                }
                Err(e) => {
                    tracing::info!("Garmin disk token session unusable: {e}");
                    None
                }
            },
            Err(e) => {
                tracing::info!("Garmin disk token session unusable: {e}");
                None
            }
        }
    }

    async fn fresh_login(&self) -> Result<Arc<GarminConnect>, GarminError> {
        let gc = self.build_connect(Credentials::new(
            self.inner.config.email.clone(),
            self.inner.config.password.clone(),
        ))?;
        match gc.login().await {
            Ok(()) => {}
            Err(CrateError::MfaRequired) => return Err(GarminError::MfaRequired),
            Err(err) => {
                if login_error_is_rate_limit(&err) {
                    return Err(GarminError::LoginThrottled(format!(
                        "Garmin login rate limited: {err}"
                    )));
                }
                return Err(GarminError::Auth(err.to_string()));
            }
        }

        if !self.inner.config.token_dir.trim().is_empty() {
            if let Err(e) = gc
                .export_token_to_file(Path::new(self.inner.config.token_dir.trim()))
                .await
            {
                self.warn_token(format!(
                    "could not write the new session to the token store: {e}"
                ));
            }
        }

        match self.export_serialized(&gc).await {
            Ok(raw) => {
                self.set_last_tokens(Some(raw.clone()));
                self.store_redis_raw(&raw).await;
            }
            Err(GarminError::Other(message)) => self.warn_token(message),
            Err(other) => self.warn_token(format!("could not serialise the session: {other}")),
        }
        Ok(Arc::new(gc))
    }

    async fn ensure_login(&self) -> Result<Arc<GarminConnect>, GarminError> {
        let mut guard = self.inner.cached.lock().await;
        if let Some(gc) = guard.as_ref() {
            return Ok(Arc::clone(gc));
        }
        if !self.is_configured() {
            return Err(GarminError::NotConfigured);
        }
        let cached_raw = match &self.inner.redis {
            Some(redis) => redis.get(REDIS_SESSION_KEY).await,
            None => None,
        };
        if let Some((gc, raw)) = self.resume_session(cached_raw.as_deref()).await {
            self.set_last_tokens(Some(raw.clone()));
            if cached_raw.as_deref() != Some(raw.as_str()) {
                self.store_redis_raw(&raw).await;
            }
            *guard = Some(Arc::clone(&gc));
            return Ok(gc);
        }

        // Single-flight credential login across all GarminClient instances
        // (scheduler, web sync button, pulse, weight export, MCP). Without
        // this, two jobs with a dead/missing session can spend two of the
        // three daily logins at the same time and trigger captcha/lockout.
        let mut lock_guard = if let Some(redis) = &self.inner.redis {
            match acquire_lock(redis, LOGIN_LOCK_KEY, LOGIN_LOCK_TTL_SECONDS).await {
                LockOutcome::Acquired(guard) => Some(guard),
                LockOutcome::Busy => {
                    // Another worker may have just written a fresh session; use it
                    // instead of failing, otherwise report in-progress without
                    // burning a login or raising a lockout alert.
                    if let Some(raw) = redis.get(REDIS_SESSION_KEY).await {
                        if let Some((gc, resumed_raw)) = self.resume_session(Some(&raw)).await {
                            self.set_last_tokens(Some(resumed_raw.clone()));
                            if raw != resumed_raw {
                                self.store_redis_raw(&resumed_raw).await;
                            }
                            *guard = Some(Arc::clone(&gc));
                            return Ok(gc);
                        }
                    }
                    return Err(GarminError::LoginInProgress(
                        "another Garmin login is already in progress".to_string(),
                    ));
                }
                LockOutcome::Unavailable(err) => {
                    return Err(GarminError::Request(format!(
                        "Garmin login lock unavailable: {err}"
                    )));
                }
            }
        } else {
            None
        };

        let result = async {
            // Double-check Redis after acquiring the lock: a concurrent worker
            // may have finished its login just before releasing/failing.
            if let Some(redis) = &self.inner.redis {
                if let Some(raw) = redis.get(REDIS_SESSION_KEY).await {
                    if let Some((gc, resumed_raw)) = self.resume_session(Some(&raw)).await {
                        self.set_last_tokens(Some(resumed_raw.clone()));
                        if raw != resumed_raw {
                            self.store_redis_raw(&resumed_raw).await;
                        }
                        return Ok(gc);
                    }
                }
            }
            self.reserve_login().await?;
            self.fresh_login().await
        }
        .await;

        if let Some(mut lock_guard) = lock_guard.take() {
            let _ = lock_guard.release().await;
        }
        let gc = result?;
        *guard = Some(Arc::clone(&gc));
        Ok(gc)
    }

    /// Persist tokens when an API call refreshed them. Called after every
    /// batch/call that might have triggered a lazy refresh.
    async fn persist_if_refreshed(&self, gc: &GarminConnect) {
        let raw = match self.export_serialized(gc).await {
            Ok(raw) => raw,
            Err(GarminError::Other(message)) => {
                self.warn_token(message);
                return;
            }
            Err(other) => {
                self.warn_token(format!("could not serialise the session: {other}"));
                return;
            }
        };
        let unchanged = self
            .inner
            .last_tokens
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .as_deref()
            == Some(raw.as_str());
        if unchanged {
            return;
        }
        let token_dir = self.inner.config.token_dir.trim();
        if !token_dir.is_empty() {
            if let Err(e) = gc.export_token_to_file(Path::new(token_dir)).await {
                self.warn_token(format!(
                    "could not write the session to the token store: {e}"
                ));
            }
        }
        self.store_redis_raw(&raw).await;
        self.set_last_tokens(Some(raw));
    }

    async fn display_name(&self, gc: &GarminConnect) -> Result<String, GarminError> {
        let mut guard = self.inner.display_name.lock().await;
        if let Some(name) = guard.as_ref() {
            return Ok(name.clone());
        }
        let profile = gc.get_user_profile().await.map_err(classify_crate_error)?;
        let name = profile
            .get("displayName")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| GarminError::Request("Garmin profile has no displayName".to_string()))?;
        let name = name.to_string();
        *guard = Some(name.clone());
        Ok(name)
    }

    async fn raw_sleep(&self, gc: &GarminConnect, ds: &str) -> Result<Value, GarminError> {
        let name = self.display_name(gc).await?;
        let path = format!(
            "/wellness-service/wellness/dailySleepData/{}",
            encode_path_segment(&name)
        );
        gc.get_with_query(
            &gc.urls().api_path(&path),
            &[("date", Some(ds)), ("nonSleepBufferMinutes", Some("60"))],
        )
        .await
        .map_err(classify_crate_error)
    }

    async fn raw_heart_rate(&self, gc: &GarminConnect, ds: &str) -> Result<Value, GarminError> {
        let name = self.display_name(gc).await?;
        let path = format!(
            "/wellness-service/wellness/dailyHeartRate/{}",
            encode_path_segment(&name)
        );
        gc.get_with_query(&gc.urls().api_path(&path), &[("date", Some(ds))])
            .await
            .map_err(classify_crate_error)
    }

    async fn finish(
        &self,
        gc: &GarminConnect,
        result: Result<Value, GarminError>,
    ) -> Result<Value, GarminError> {
        if let Err(err) = &result {
            if err.invalidates_session() {
                self.invalidate_session_after_auth_failure(gc).await;
                return Err(err.clone());
            }
            if err.is_auth() {
                // Transient auth/refresh failure: surface it without wiping
                // healthy cached/disk tokens.
                return Err(err.clone());
            }
        }
        self.persist_if_refreshed(gc).await;
        result.map(normalize_response_body)
    }

    async fn clear_memory_cache(&self) {
        {
            let mut guard = self.inner.cached.lock().await;
            *guard = None;
        }
        {
            let mut guard = self.inner.display_name.lock().await;
            *guard = None;
        }
        self.set_last_tokens(None);
    }

    /// Rename the crate's disk token files to `*.rejected` so a dead session
    /// cannot be resumed forever from the persistent volume. The files stay
    /// on disk for inspection; the next breaker-rationed fresh login writes
    /// fresh `oauth1_token.json` / `oauth2_token.json` files.
    async fn quarantine_disk_tokens(&self) {
        let token_dir = self.inner.config.token_dir.trim();
        if token_dir.is_empty() {
            return;
        }
        for name in ["oauth1_token.json", "oauth2_token.json"] {
            let path = Path::new(token_dir).join(name);
            let exists = tokio::fs::metadata(&path)
                .await
                .map(|meta| meta.is_file())
                .unwrap_or(false);
            if !exists {
                continue;
            }
            let rejected = path.with_extension("json.rejected");
            let _ = tokio::fs::remove_file(&rejected).await;
            if let Err(e) = tokio::fs::rename(&path, &rejected).await {
                self.warn_token(format!(
                    "could not quarantine rejected session file {}: {e}",
                    path.display()
                ));
            }
        }
    }

    /// An API call rejected the resumed session (expired/revoked OAuth tokens
    /// or a definitive refresh rejection). Clear every cache layer so the next
    /// run performs one breaker-rationed fresh credential login instead of
    /// retrying the same dead tokens forever. Guard against deleting a newer
    /// session written by another client in the meantime: compare-and-delete
    /// Redis against this client's token snapshot and skip disk quarantine if
    /// a newer Redis session is present.
    async fn invalidate_session_after_auth_failure(&self, gc: &GarminConnect) {
        let snapshot = self
            .inner
            .last_tokens
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .or(self.export_serialized(gc).await.ok());
        self.clear_memory_cache().await;
        let mut newer_session = false;
        if let Some(redis) = &self.inner.redis {
            match &snapshot {
                Some(raw) => {
                    let removed = redis.del_if_eq(REDIS_SESSION_KEY, raw).await;
                    if !removed && redis.get(REDIS_SESSION_KEY).await.is_some() {
                        newer_session = true;
                    }
                }
                None => {
                    if redis.get(REDIS_SESSION_KEY).await.is_some() {
                        newer_session = true;
                    }
                }
            }
        }
        if !newer_session {
            self.quarantine_disk_tokens().await;
        }
    }

    /// Remove the in-memory session and the Redis cache entry. The disk token
    /// store is left untouched (it is the out-of-band recovery path).
    pub async fn clear_cached_session(&self) {
        self.clear_memory_cache().await;
        if let Some(redis) = &self.inner.redis {
            let _ = redis.del(REDIS_SESSION_KEY).await;
        }
    }

    // ── Individual raw reads ────────────────────────────────────────────────

    pub async fn fetch_user_summary(&self, on_date: Date) -> Result<Value, GarminError> {
        let day = self.local_noon(on_date)?;
        let gc = self.ensure_login().await?;
        let result = gc
            .get_user_summary(Some(day))
            .await
            .map_err(classify_crate_error);
        self.finish(&gc, result).await
    }

    pub async fn fetch_sleep(&self, on_date: Date) -> Result<Value, GarminError> {
        let ds = on_date.to_string();
        let gc = self.ensure_login().await?;
        let result = self.raw_sleep(&gc, &ds).await;
        self.finish(&gc, result).await
    }

    pub async fn fetch_rhr(&self, on_date: Date) -> Result<Value, GarminError> {
        let day = self.local_noon(on_date)?;
        let gc = self.ensure_login().await?;
        let result = gc
            .get_rhr_daily(day, Some(day))
            .await
            .map_err(classify_crate_error);
        self.finish(&gc, result).await
    }

    pub async fn fetch_hrv(&self, on_date: Date) -> Result<Value, GarminError> {
        let day = self.local_noon(on_date)?;
        let gc = self.ensure_login().await?;
        let result = gc
            .get_hrv_data(Some(day))
            .await
            .map_err(classify_crate_error);
        self.finish(&gc, result).await
    }

    pub async fn fetch_stress(&self, on_date: Date) -> Result<Value, GarminError> {
        let day = self.local_noon(on_date)?;
        let gc = self.ensure_login().await?;
        let result = gc
            .get_stress_data(Some(day))
            .await
            .map_err(classify_crate_error);
        self.finish(&gc, result).await
    }

    pub async fn fetch_heart_rate(&self, on_date: Date) -> Result<Value, GarminError> {
        let ds = on_date.to_string();
        let gc = self.ensure_login().await?;
        let result = self.raw_heart_rate(&gc, &ds).await;
        self.finish(&gc, result).await
    }

    pub async fn fetch_training_readiness(&self, on_date: Date) -> Result<Value, GarminError> {
        let day = self.local_noon(on_date)?;
        let gc = self.ensure_login().await?;
        let result = gc
            .get_training_readiness(Some(day))
            .await
            .map_err(classify_crate_error);
        self.finish(&gc, result).await
    }

    pub async fn fetch_max_metrics(&self, on_date: Date) -> Result<Value, GarminError> {
        let day = self.local_noon(on_date)?;
        let gc = self.ensure_login().await?;
        let result = gc
            .get_max_metrics(day, Some(day))
            .await
            .map_err(classify_crate_error);
        self.finish(&gc, result).await
    }

    pub async fn fetch_training_status(&self, on_date: Date) -> Result<Value, GarminError> {
        let day = self.local_noon(on_date)?;
        let gc = self.ensure_login().await?;
        let result = gc
            .get_training_status(Some(day))
            .await
            .map_err(classify_crate_error);
        self.finish(&gc, result).await
    }

    pub async fn fetch_body_battery(&self, on_date: Date) -> Result<Value, GarminError> {
        let day = self.local_noon(on_date)?;
        let gc = self.ensure_login().await?;
        let result = gc
            .get_body_battery(Some(day), Some(day))
            .await
            .map_err(classify_crate_error);
        self.finish(&gc, result).await
    }

    pub async fn fetch_body_composition(&self, on_date: Date) -> Result<Value, GarminError> {
        let day = self.local_noon(on_date)?;
        let gc = self.ensure_login().await?;
        let result = gc
            .get_weigh_ins(day, Some(day))
            .await
            .map_err(classify_crate_error);
        self.finish(&gc, result).await
    }

    // ── Daily bundle / light pulse ──────────────────────────────────────────

    /// All daily sub-metrics for `on_date`. Each upstream failure becomes
    /// `null` and is listed under `_failed`; login/config and session/auth
    /// errors propagate so sync stops instead of burning fresh logins.
    pub async fn fetch_daily(&self, on_date: Date) -> Result<Value, GarminError> {
        let ds = on_date.to_string();
        let day = self.local_noon(on_date)?;
        let gc = self.ensure_login().await?;

        let mut out = Map::new();
        let mut failed: Vec<String> = Vec::new();
        // A dead session makes every remaining call attempt a token refresh.
        // Keep the Python `_failed` shape but stop hammering the API once the
        // first call proves the session is unusable.
        let mut auth_error: Option<GarminError> = None;

        macro_rules! metric {
            ($key:literal, $method:literal, $future:expr) => {
                if auth_error.is_some() {
                    out.insert($key.to_string(), Value::Null);
                    failed.push($key.to_string());
                } else {
                    match $future {
                        Ok(value) => {
                            out.insert($key.to_string(), normalize_response_body(value));
                        }
                        Err(err) => {
                            tracing::warn!("Garmin {}({}) failed: {}", $method, ds, err);
                            if err.is_auth() {
                                auth_error = Some(err);
                            }
                            out.insert($key.to_string(), Value::Null);
                            failed.push($key.to_string());
                        }
                    }
                }
            };
        }

        metric!(
            "summary",
            "get_user_summary",
            gc.get_user_summary(Some(day))
                .await
                .map_err(classify_crate_error)
        );
        metric!("sleep", "get_sleep_data", self.raw_sleep(&gc, &ds).await);
        metric!(
            "rhr",
            "get_rhr_day",
            gc.get_rhr_daily(day, Some(day))
                .await
                .map_err(classify_crate_error)
        );
        metric!(
            "hrv",
            "get_hrv_data",
            gc.get_hrv_data(Some(day))
                .await
                .map_err(classify_crate_error)
        );
        metric!(
            "stress",
            "get_stress_data",
            gc.get_stress_data(Some(day))
                .await
                .map_err(classify_crate_error)
        );
        metric!(
            "heart_rate",
            "get_heart_rates",
            self.raw_heart_rate(&gc, &ds).await
        );
        metric!(
            "training_readiness",
            "get_training_readiness",
            gc.get_training_readiness(Some(day))
                .await
                .map_err(classify_crate_error)
        );
        metric!(
            "max_metrics",
            "get_max_metrics",
            gc.get_max_metrics(day, Some(day))
                .await
                .map_err(classify_crate_error)
        );
        metric!(
            "training_status",
            "get_training_status",
            gc.get_training_status(Some(day))
                .await
                .map_err(classify_crate_error)
        );
        metric!(
            "body_battery",
            "get_body_battery",
            gc.get_body_battery(Some(day), Some(day))
                .await
                .map_err(classify_crate_error)
        );
        metric!(
            "body_composition",
            "get_body_composition",
            gc.get_weigh_ins(day, Some(day))
                .await
                .map_err(classify_crate_error)
        );

        if auth_error.is_some() {
            tracing::debug!("Garmin daily bundle stopped early after a session/auth failure");
        }
        if let Some(err) = auth_error {
            if err.invalidates_session() {
                self.invalidate_session_after_auth_failure(&gc).await;
            } else {
                self.persist_if_refreshed(&gc).await;
            }
            return Err(err);
        }
        if !failed.is_empty() {
            out.insert(FAILED_KEY.to_string(), json!(failed));
        }
        self.persist_if_refreshed(&gc).await;
        Ok(Value::Object(out))
    }

    /// The day summary alone (light pulse). Upstream and auth failures
    /// propagate so callers never mistake an outage for an empty day.
    pub async fn fetch_summary(&self, on_date: Date) -> Result<Value, GarminError> {
        let ds = on_date.to_string();
        let day = self.local_noon(on_date)?;
        let gc = self.ensure_login().await?;
        let result = gc.get_user_summary(Some(day)).await;
        match result {
            Ok(value) => {
                self.persist_if_refreshed(&gc).await;
                let value = normalize_response_body(value);
                if is_falsy(&value) {
                    Ok(Value::Object(Map::new()))
                } else {
                    Ok(value)
                }
            }
            Err(err) => {
                let mapped = classify_crate_error(err);
                if mapped.invalidates_session() {
                    self.invalidate_session_after_auth_failure(&gc).await;
                } else {
                    self.persist_if_refreshed(&gc).await;
                    if !mapped.is_auth() {
                        tracing::warn!("Garmin get_user_summary({}) failed: {}", ds, mapped);
                    }
                }
                Err(mapped)
            }
        }
    }

    // ── Weight writes/reads ─────────────────────────────────────────────────

    /// Individual weigh-ins Garmin stores for `on_date` (raw `includeAll=true`
    /// dayview). Preserves `null` (missing/ambiguous) vs `{}`/`[]` (empty day).
    pub async fn fetch_daily_weigh_ins(&self, on_date: Date) -> Result<Value, GarminError> {
        let ds = on_date.to_string();
        let gc = self.ensure_login().await?;
        let path = format!("/weight-service/weight/dayview/{ds}");
        let result = gc
            .get_with_query(&gc.urls().api_path(&path), &[("includeAll", Some("true"))])
            .await
            .map_err(classify_crate_error);
        self.finish(&gc, result).await
    }

    /// Create a manual weigh-in at a local wall-clock moment (configured
    /// timezone). Milliseconds are preserved for outbox correlation.
    pub async fn add_weigh_in(
        &self,
        weight_kg: f64,
        measured_at: DateTime,
    ) -> Result<Value, GarminError> {
        let tz = self.tz()?;
        let instant = local_naive_to_utc(measured_at, &tz)?;
        let gc = self.ensure_login().await?;
        let result = gc
            .add_weigh_in(
                weight_kg,
                WeightUnit::Kilograms,
                Some(instant),
                &self.inner.config.timezone,
            )
            .await
            .map_err(classify_crate_error);
        self.finish(&gc, result).await
    }

    /// Delete one known Garmin weigh-in by its `samplePk`.
    pub async fn delete_weigh_in(
        &self,
        sample_pk: &str,
        on_date: Date,
    ) -> Result<Value, GarminError> {
        let pk: u64 = sample_pk
            .trim()
            .parse()
            .map_err(|_| GarminError::Other(format!("invalid samplePk: {sample_pk}")))?;
        if pk == 0 {
            return Err(GarminError::Other("invalid samplePk: 0".to_string()));
        }
        let tz = self.tz()?;
        let day = local_noon_utc(on_date, &tz)?;
        let gc = self.ensure_login().await?;
        let result = gc
            .delete_weigh_in(pk, day, &self.inner.config.timezone)
            .await
            .map_err(classify_crate_error);
        self.finish(&gc, result).await
    }

    // ── Activities ──────────────────────────────────────────────────────────

    /// Activities between `start` and `end` inclusive, paginated. Any upstream
    /// or payload error aborts the walk and propagates so partial data is never
    /// discarded silently as a green empty sync.
    pub async fn fetch_activities(
        &self,
        start: Date,
        end: Date,
    ) -> Result<Vec<Value>, GarminError> {
        let start_day = self.local_noon(start)?;
        let end_day = self.local_noon(end)?;
        let gc = self.ensure_login().await?;
        let filters = ActivityFilters::new()
            .start_date(start_day)
            .end_date(end_day);
        let mut activities: Vec<Value> = Vec::new();
        let mut offset: i64 = 0;

        for _ in 0..MAX_ACTIVITY_PAGES {
            match gc
                .search_activities(offset, ACTIVITIES_PAGE_LIMIT, &filters)
                .await
            {
                Ok(value) => {
                    let value = normalize_response_body(value);
                    match value {
                        Value::Array(items) => {
                            if items.is_empty() {
                                break;
                            }
                            let count = items.len();
                            activities.extend(items);
                            if count < ACTIVITIES_PAGE_LIMIT as usize {
                                break;
                            }
                            offset += ACTIVITIES_PAGE_LIMIT;
                        }
                        other if is_falsy(&other) => break,
                        other => {
                            tracing::warn!(
                                "Garmin get_activities_by_date returned unexpected payload: {other}"
                            );
                            self.persist_if_refreshed(&gc).await;
                            return Err(GarminError::Request(
                                "Garmin activities search returned unexpected payload".to_string(),
                            ));
                        }
                    }
                }
                Err(err) => {
                    let mapped = classify_crate_error(err);
                    if mapped.invalidates_session() {
                        self.invalidate_session_after_auth_failure(&gc).await;
                    } else {
                        self.persist_if_refreshed(&gc).await;
                        if !mapped.is_auth() {
                            tracing::warn!("Garmin get_activities_by_date failed: {mapped}");
                        }
                    }
                    return Err(mapped);
                }
            }
        }
        self.persist_if_refreshed(&gc).await;
        Ok(activities)
    }

    /// Convenience for services that hold the raw `activityId` as a string.
    pub async fn fetch_activity_details_str(
        &self,
        activity_id: &str,
    ) -> Result<Value, GarminError> {
        let activity_id: u64 = activity_id
            .trim()
            .parse()
            .map_err(|_| GarminError::Other(format!("invalid activity id: {activity_id}")))?;
        self.fetch_activity_details(activity_id).await
    }

    /// Per-activity HR zone boundaries and lap splits, each best-effort (`null`
    /// on failure). Login errors propagate.
    pub async fn fetch_activity_details(&self, activity_id: u64) -> Result<Value, GarminError> {
        let gc = self.ensure_login().await?;
        let mut out = Map::new();
        match gc.get_activity_hr_in_zones(activity_id).await {
            Ok(value) => {
                out.insert("hr_zones".to_string(), normalize_response_body(value));
            }
            Err(err) => {
                let mapped = classify_crate_error(err);
                if mapped.is_auth() {
                    if mapped.invalidates_session() {
                        self.invalidate_session_after_auth_failure(&gc).await;
                    } else {
                        self.persist_if_refreshed(&gc).await;
                    }
                    return Err(mapped);
                }
                tracing::warn!(
                    "Garmin get_activity_hr_in_timezones({}) failed: {}",
                    activity_id,
                    mapped
                );
                out.insert("hr_zones".to_string(), Value::Null);
            }
        }
        match gc.get_activity_splits(activity_id).await {
            Ok(value) => {
                out.insert("splits".to_string(), normalize_response_body(value));
            }
            Err(err) => {
                let mapped = classify_crate_error(err);
                if mapped.is_auth() {
                    if mapped.invalidates_session() {
                        self.invalidate_session_after_auth_failure(&gc).await;
                    } else {
                        self.persist_if_refreshed(&gc).await;
                    }
                    return Err(mapped);
                }
                tracing::warn!(
                    "Garmin get_activity_splits({}) failed: {}",
                    activity_id,
                    mapped
                );
                out.insert("splits".to_string(), Value::Null);
            }
        }
        self.persist_if_refreshed(&gc).await;
        Ok(Value::Object(out))
    }
}

/// Object-safe surface for service-level fakes in tests. `GarminClient`
/// implements it; a service may accept `&dyn GarminOperations`.
#[async_trait]
pub trait GarminOperations: Send + Sync {
    async fn fetch_daily(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_summary(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_daily_weigh_ins(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn add_weigh_in(
        &self,
        weight_kg: f64,
        measured_at: DateTime,
    ) -> Result<Value, GarminError>;
    async fn delete_weigh_in(&self, sample_pk: &str, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_activities(&self, start: Date, end: Date) -> Result<Vec<Value>, GarminError>;
    async fn fetch_activity_details(&self, activity_id: u64) -> Result<Value, GarminError>;
    async fn fetch_user_summary(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_sleep(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_rhr(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_hrv(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_stress(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_heart_rate(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_training_readiness(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_max_metrics(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_training_status(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_body_battery(&self, on_date: Date) -> Result<Value, GarminError>;
    async fn fetch_body_composition(&self, on_date: Date) -> Result<Value, GarminError>;
}

#[async_trait]
impl GarminOperations for GarminClient {
    async fn fetch_daily(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_daily(self, on_date).await
    }
    async fn fetch_summary(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_summary(self, on_date).await
    }
    async fn fetch_daily_weigh_ins(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_daily_weigh_ins(self, on_date).await
    }
    async fn add_weigh_in(
        &self,
        weight_kg: f64,
        measured_at: DateTime,
    ) -> Result<Value, GarminError> {
        GarminClient::add_weigh_in(self, weight_kg, measured_at).await
    }
    async fn delete_weigh_in(&self, sample_pk: &str, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::delete_weigh_in(self, sample_pk, on_date).await
    }
    async fn fetch_activities(&self, start: Date, end: Date) -> Result<Vec<Value>, GarminError> {
        GarminClient::fetch_activities(self, start, end).await
    }
    async fn fetch_activity_details(&self, activity_id: u64) -> Result<Value, GarminError> {
        GarminClient::fetch_activity_details(self, activity_id).await
    }
    async fn fetch_user_summary(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_user_summary(self, on_date).await
    }
    async fn fetch_sleep(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_sleep(self, on_date).await
    }
    async fn fetch_rhr(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_rhr(self, on_date).await
    }
    async fn fetch_hrv(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_hrv(self, on_date).await
    }
    async fn fetch_stress(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_stress(self, on_date).await
    }
    async fn fetch_heart_rate(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_heart_rate(self, on_date).await
    }
    async fn fetch_training_readiness(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_training_readiness(self, on_date).await
    }
    async fn fetch_max_metrics(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_max_metrics(self, on_date).await
    }
    async fn fetch_training_status(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_training_status(self, on_date).await
    }
    async fn fetch_body_battery(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_body_battery(self, on_date).await
    }
    async fn fetch_body_composition(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_body_composition(self, on_date).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn token_maps() -> (OAuth1Token, OAuth2Token) {
        let oauth1 = serde_json::from_value(json!({
            "oauth_token": "oauth-token-value",
            "oauth_token_secret": "oauth-token-secret-value",
            "mfa_token": null
        }))
        .expect("oauth1 map");
        let oauth2 = serde_json::from_value(json!({
            "access_token": "access-token-value",
            "token_type": "Bearer",
            "refresh_token": "refresh-token-value",
            "expires_in": 3600,
            "expires_at": 2_000_000_000.0
        }))
        .expect("oauth2 map");
        (oauth1, oauth2)
    }

    pub(super) fn configured_client(token_dir: &str, redis: Option<RedisHandle>) -> GarminClient {
        GarminClient::new(
            GarminConfig {
                email: "user@example.com".to_string(),
                password: "secret".to_string(),
                token_dir: token_dir.to_string(),
                ..GarminConfig::default()
            },
            redis,
        )
    }

    pub(super) fn temp_token_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vitals-garmin-test-{label}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create temp token dir");
        dir
    }

    #[test]
    fn config_from_core_maps_credentials_and_defaults() {
        let mut core = CoreConfig::defaults();
        core.garmin_email = "a@example.com".to_string();
        core.garmin_password = "pw".to_string();
        core.garmin_token_dir = "C:/tmp/tokens".to_string();
        core.timezone = "UTC".to_string();
        let config = GarminConfig::from_core(&core);
        assert_eq!(config.email, "a@example.com");
        assert_eq!(config.password, "pw");
        assert_eq!(config.token_dir, "C:/tmp/tokens");
        assert_eq!(config.timezone, "UTC");
        assert_eq!(config.domain, "garmin.com");
        assert_eq!(config.rate_limit_retries, 0);
        assert!(config.is_configured());
    }

    #[test]
    fn not_configured_requires_both_email_and_password() {
        let client = GarminClient::new(GarminConfig::default(), None);
        assert!(!client.is_configured());
        let client = GarminClient::new(
            GarminConfig {
                email: "user@example.com".to_string(),
                ..GarminConfig::default()
            },
            None,
        );
        assert!(!client.is_configured());
    }

    #[tokio::test]
    async fn ensure_login_returns_not_configured_without_touching_redis() {
        let redis = RedisHandle::memory();
        let client = GarminClient::new(GarminConfig::default(), Some(redis));
        let err = client
            .fetch_daily(Date::constant(2026, 10, 1))
            .await
            .unwrap_err();
        assert!(matches!(err, GarminError::NotConfigured));
    }

    #[tokio::test]
    async fn breaker_allows_three_logins_then_pauses_for_six_hours() {
        let redis = RedisHandle::memory();
        let client = configured_client("/nonexistent-garmin-dir", Some(redis.clone()));
        for _ in 0..MAX_LOGINS_PER_DAY {
            assert!(client.reserve_login().await.is_ok());
        }
        let err = client.reserve_login().await.unwrap_err();
        assert!(matches!(err, GarminError::LoginThrottled(_)));
        assert_eq!(redis.get(LOGIN_PAUSE_KEY).await.as_deref(), Some("1"));
        assert_eq!(redis.get(LOGIN_ATTEMPTS_KEY).await.as_deref(), Some("4"));
        let state = login_breaker_state(Some(&redis)).await;
        assert_eq!(state.used, 4);
        assert_eq!(state.max, MAX_LOGINS_PER_DAY);
        assert_eq!(state.paused, Some(true));
        // While the pause is set, another attempt is refused without spending a slot.
        assert!(matches!(
            client.reserve_login().await,
            Err(GarminError::LoginThrottled(_))
        ));
        assert_eq!(redis.get(LOGIN_ATTEMPTS_KEY).await.as_deref(), Some("4"));
        assert!(redis
            .ttl(LOGIN_PAUSE_KEY)
            .await
            .is_some_and(|ttl| ttl > 0 && ttl <= LOGIN_PAUSE_SECONDS as i64));
    }

    #[tokio::test]
    async fn breaker_without_redis_is_inactive_and_state_unreadable() {
        let client = configured_client("/nonexistent-garmin-dir", None);
        assert!(client.reserve_login().await.is_ok());
        let state = login_breaker_state(None).await;
        assert_eq!(state.used, 0);
        assert_eq!(state.max, MAX_LOGINS_PER_DAY);
        assert_eq!(state.paused, None);
    }

    #[test]
    fn cached_tokens_round_trip_and_old_di_tokens_are_rejected() {
        let (oauth1, oauth2) = token_maps();
        let raw = serialize_cached_tokens(&oauth1, &oauth2).unwrap();
        let (parsed1, parsed2) = parse_cached_tokens(&raw).unwrap();
        assert_eq!(parsed1.oauth_token(), Some("oauth-token-value"));
        assert_eq!(parsed2.access_token(), Some("access-token-value"));

        let old_python = json!({
            "di_token": "x".repeat(1600),
            "di_refresh_token": "refresh",
            "di_client_id": "client"
        })
        .to_string();
        assert!(parse_cached_tokens(&old_python).is_err());
        assert!(parse_cached_tokens("not json").is_err());
        assert!(parse_cached_tokens("").is_err());

        let missing_secret = json!({
            "oauth1": {"oauth_token": "t", "oauth_token_secret": ""},
            "oauth2": {"access_token": "a"}
        })
        .to_string();
        assert!(parse_cached_tokens(&missing_secret).is_err());
    }

    #[tokio::test]
    async fn stored_redis_session_resumes_and_round_trips_without_credentials() {
        let (oauth1, oauth2) = token_maps();
        let raw = serialize_cached_tokens(&oauth1, &oauth2).unwrap();
        let client = configured_client("/nonexistent-garmin-dir", None);
        let (gc, serialized) = client
            .resume_session(Some(&raw))
            .await
            .expect("redis cached session should resume");
        assert_eq!(serialized, raw);
        let (exported1, exported2) = gc.export_token().await.expect("tokens loaded");
        assert_eq!(exported1.oauth_token(), Some("oauth-token-value"));
        assert_eq!(exported2.access_token(), Some("access-token-value"));
        // A fresh login is not part of resume; calling ensure_login on a client
        // that already has a cached session never reaches credentials.
        *client.inner.cached.lock().await = Some(gc);
        let cached = client.ensure_login().await.expect("cached login used");
        let (again1, _) = cached.export_token().await.expect("tokens still present");
        assert_eq!(
            again1.oauth_token_secret(),
            Some("oauth-token-secret-value")
        );
    }

    #[tokio::test]
    async fn stale_corrupt_redis_session_is_ignored_and_falls_through() {
        let dir = temp_token_dir("corrupt-redis");
        let client = configured_client(dir.to_str().unwrap(), None);
        let old_python = json!({
            "di_token": "x".repeat(1600),
            "di_refresh_token": "refresh",
            "di_client_id": "client"
        })
        .to_string();
        assert!(client.resume_session(Some(&old_python)).await.is_none());
        assert!(client.resume_session(Some("truncated")).await.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn disk_token_store_resumes_and_invalid_fields_are_ignored() {
        let dir = temp_token_dir("disk");
        let (oauth1, oauth2) = token_maps();
        crate::garmin_proto::Tokens::new(Some(oauth1), Some(oauth2))
            .export_to_dir(&dir)
            .expect("export token files");
        let client = configured_client(dir.to_str().unwrap(), None);
        let (gc, serialized) = client
            .resume_session(None)
            .await
            .expect("disk session should resume");
        assert!(serialized.contains("access-token-value"));
        let (exported1, exported2) = gc.export_token().await.expect("tokens loaded");
        assert_eq!(exported1.oauth_token(), Some("oauth-token-value"));
        assert_eq!(exported2.access_token(), Some("access-token-value"));
        let _ = std::fs::remove_dir_all(&dir);

        // Missing token dir is gracefully ignored.
        let missing = temp_token_dir("missing");
        let missing_path = missing.join("does-not-exist");
        let client = configured_client(missing_path.to_str().unwrap(), None);
        assert!(client.resume_session(None).await.is_none());
        let _ = std::fs::remove_dir_all(&missing);
    }

    #[tokio::test]
    async fn disk_token_store_with_old_garmin_tokens_file_is_ignored() {
        let dir = temp_token_dir("old-disk");
        std::fs::write(
            dir.join("garmin_tokens.json"),
            r#"{"di_token":"x","di_refresh_token":"y","di_client_id":"z"}"#,
        )
        .expect("write old token file");
        let client = configured_client(dir.to_str().unwrap(), None);
        assert!(client.resume_session(None).await.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn redis_resume_prefers_redis_and_populates_cache() {
        let redis = RedisHandle::memory();
        let (oauth1, oauth2) = token_maps();
        let raw = serialize_cached_tokens(&oauth1, &oauth2).unwrap();
        redis
            .set_ex(REDIS_SESSION_KEY, &raw, SESSION_TTL_SECONDS)
            .await;
        let client = configured_client("/nonexistent-garmin-dir", Some(redis.clone()));
        let gc = client.ensure_login().await.expect("resume from redis");
        assert_eq!(client.token_warnings(), Vec::<String>::new());
        let state = login_breaker_state(Some(&redis)).await;
        assert_eq!(state.used, 0);
        let (exported, _) = gc.export_token().await.expect("tokens");
        assert_eq!(exported.oauth_token(), Some("oauth-token-value"));
    }

    #[test]
    fn classify_errors_maps_auth_mfa_and_rate_limits() {
        assert!(matches!(
            classify_crate_error(CrateError::NotLoggedIn),
            GarminError::Auth(_)
        ));
        let transient_failed = classify_crate_error(CrateError::RefreshFailed("nope".into()));
        assert!(transient_failed.is_auth());
        assert!(!transient_failed.invalidates_session());
        let refresh_timeout = classify_crate_error(CrateError::RefreshTimeout(9000));
        assert!(refresh_timeout.is_auth());
        assert!(!refresh_timeout.invalidates_session());
        let invalid_grant = classify_crate_error(CrateError::Http(
            "ERROR: (400), Bad Request, {\"error\":\"invalid_grant\"}".into(),
        ));
        assert!(invalid_grant.invalidates_session());
        let generic_400 = classify_crate_error(CrateError::Http(
            "ERROR: (400), Bad Request, {\"error\":\"bad value\"}".into(),
        ));
        assert!(matches!(generic_400, GarminError::Request(_)));
        assert!(matches!(
            classify_crate_error(CrateError::MfaRequired),
            GarminError::MfaRequired
        ));
        assert!(matches!(
            classify_crate_error(CrateError::Http("ERROR: (401), Unauthorized, body".into())),
            GarminError::Auth(_)
        ));
        assert!(matches!(
            classify_crate_error(CrateError::Http("ERROR: (500), Server, body".into())),
            GarminError::Request(_)
        ));
        assert!(login_error_is_rate_limit(&CrateError::Http(
            "ERROR: (429), Too Many Requests, body".into()
        )));
        assert!(login_error_is_rate_limit(&CrateError::Http(
            "ERROR: (427), Too Many Requests, body".into()
        )));
        assert!(!login_error_is_rate_limit(&CrateError::Http(
            "ERROR: (401), Unauthorized, body".into()
        )));
        assert!(!login_error_is_rate_limit(&CrateError::TicketNotFound));
    }

    #[test]
    fn local_date_helpers_use_configured_timezone() {
        let chisinau = TimeZone::get("Europe/Chisinau").unwrap();
        let date = Date::constant(2026, 1, 15);
        let noon = local_noon_utc(date, &chisinau).unwrap();
        // Chisinau is UTC+2 in January: local noon is 10:00 UTC.
        assert_eq!(noon.to_string(), "2026-01-15T10:00:00Z");

        let date = Date::constant(2026, 7, 15);
        let noon = local_noon_utc(date, &chisinau).unwrap();
        assert_eq!(noon.to_string(), "2026-07-15T09:00:00Z");

        let local = Date::constant(2026, 8, 15).at(23, 45, 0, 123_000_000);
        let utc = local_naive_to_utc(local, &chisinau).unwrap();
        assert_eq!(utc.to_string(), "2026-08-15T20:45:00.123Z");

        // Spring-forward gap (Europe/Chisinau jumps 03:00 -> 04:00 at 01:00 UTC on 2026-03-29) must error.
        let gap = Date::constant(2026, 3, 29).at(3, 30, 0, 0);
        assert!(matches!(
            local_naive_to_utc(gap, &chisinau),
            Err(GarminError::Other(_))
        ));

        // Fall-back overlap (Europe/Chisinau repeats 03:00..04:00 on 2026-10-25) picks earliest (UTC+3 -> 00:30Z).
        let fold = Date::constant(2026, 10, 25).at(3, 30, 0, 0);
        let earliest = local_naive_to_utc(fold, &chisinau).unwrap();
        assert_eq!(earliest.to_string(), "2026-10-25T00:30:00Z");
    }

    #[test]
    fn path_segment_encoding_matches_python_quote_safe_empty() {
        assert_eq!(encode_path_segment("user.name_1-2~"), "user.name_1-2~");
        assert_eq!(encode_path_segment("a b/c+d"), "a%20b%2Fc%2Bd");
        assert_eq!(encode_path_segment("тия"), "%D1%82%D0%B8%D1%8F");
    }

    #[test]
    fn empty_204_body_normalizes_to_empty_object() {
        assert_eq!(
            normalize_response_body(Value::String(String::new())),
            json!({})
        );
        assert_eq!(normalize_response_body(json!([])), json!([]));
        assert_eq!(normalize_response_body(Value::Null), Value::Null);
        assert!(is_falsy(&json!({})));
        assert!(!is_falsy(&json!({"ok": true})));
    }

    async fn mocked_garmin_client(base_url: &str) -> GarminClient {
        let redis = RedisHandle::memory();
        let (oauth1, oauth2) = token_maps();
        let raw = serialize_cached_tokens(&oauth1, &oauth2).unwrap();
        redis
            .set_ex(REDIS_SESSION_KEY, &raw, SESSION_TTL_SECONDS)
            .await;
        GarminClient::new(
            GarminConfig {
                email: "user@example.com".to_string(),
                password: "secret".to_string(),
                token_dir: "/nonexistent-garmin-dir".to_string(),
                timezone: "Europe/Chisinau".to_string(),
                base_urls: Some((
                    base_url.to_string(),
                    base_url.to_string(),
                    base_url.to_string(),
                )),
                ..GarminConfig::default()
            },
            Some(redis),
        )
    }

    #[tokio::test]
    async fn weight_writes_use_local_day_and_millisecond_contract() {
        use crate::test_http::{recorded, spawn_mock, MockResponse};

        let mut server = spawn_mock(vec![MockResponse::json(204, "No Content", "")]).await;
        let client = mocked_garmin_client(&server.base_url).await;
        let measured = Date::constant(2026, 8, 15).at(23, 45, 0, 123_000_000);
        let response = client.add_weigh_in(84.5, measured).await.expect("add");
        assert_eq!(response, json!({}));
        server.wait().await;
        let reqs = recorded(&server.requests);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].target, "/weight-service/user-weight");
        assert!(reqs[0]
            .header("authorization")
            .is_some_and(|value| value.starts_with("Bearer ")));
        let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(
            body,
            json!({
                "date": "2026-08-15",
                "dateTimestamp": "2026-08-15T23:45:00.123",
                "gmtTimestamp": "2026-08-15T20:45:00.123",
                "unitKey": "kg",
                "sourceType": "MANUAL",
                "value": 84.5
            })
        );
    }

    #[tokio::test]
    async fn daily_weigh_ins_use_raw_dayview_include_all() {
        use crate::test_http::{recorded, spawn_mock, MockResponse};

        let mut server = spawn_mock(vec![
            MockResponse::json(
                200,
                "OK",
                r#"{"dateWeightList":[{"samplePk":9,"weight":84500}]}"#,
            ),
            MockResponse::json(204, "No Content", ""),
        ])
        .await;
        let client = mocked_garmin_client(&server.base_url).await;
        let day = Date::constant(2026, 8, 15);
        let payload = client.fetch_daily_weigh_ins(day).await.expect("dayview");
        assert_eq!(payload["dateWeightList"][0]["samplePk"], 9);
        let empty = client.fetch_daily_weigh_ins(day).await.expect("empty day");
        assert_eq!(empty, json!({}));
        server.wait().await;
        let reqs = recorded(&server.requests);
        assert_eq!(reqs.len(), 2);
        assert_eq!(
            reqs[0].target,
            "/weight-service/weight/dayview/2026-08-15?includeAll=true"
        );
        assert_eq!(reqs[0].method, "GET");
    }

    #[tokio::test]
    async fn weigh_in_delete_uses_real_delete_and_local_day() {
        use crate::test_http::{recorded, spawn_mock, MockResponse};

        let mut server = spawn_mock(vec![MockResponse::json(204, "No Content", "")]).await;
        let client = mocked_garmin_client(&server.base_url).await;
        let day = Date::constant(2026, 8, 15);
        let response = client
            .delete_weigh_in("123456789", day)
            .await
            .expect("delete");
        assert_eq!(response, json!({}));
        server.wait().await;
        let reqs = recorded(&server.requests);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "DELETE");
        assert_eq!(
            reqs[0].target,
            "/weight-service/weight/2026-08-15/byversion/123456789"
        );
    }

    #[tokio::test]
    async fn activities_paginate_and_details_hit_the_python_endpoints() {
        use crate::test_http::{recorded, spawn_mock, MockResponse};

        let page1: Vec<Value> = (0..20).map(|id| json!({"activityId": id})).collect();
        let page2 = json!([{"activityId": 20}]).to_string();
        let mut server = spawn_mock(vec![
            MockResponse::json(200, "OK", json!(page1).to_string()),
            MockResponse::json(200, "OK", page2),
            MockResponse::json(200, "OK", r#"[{"zoneNumber":1,"secsInZone":60}]"#),
            MockResponse::json(200, "OK", r#"{"lapDTOs":[]}"#),
        ])
        .await;
        let client = mocked_garmin_client(&server.base_url).await;
        let activities = client
            .fetch_activities(Date::constant(2026, 8, 15), Date::constant(2026, 8, 16))
            .await
            .expect("activities");
        assert_eq!(activities.len(), 21);
        let details = client.fetch_activity_details(12345).await.expect("details");
        assert_eq!(details["hr_zones"][0]["zoneNumber"], 1);
        assert_eq!(details["splits"], json!({"lapDTOs": []}));
        server.wait().await;
        let reqs = recorded(&server.requests);
        assert_eq!(reqs.len(), 4);
        assert_eq!(
            reqs[0].target,
            "/activitylist-service/activities/search/activities?start=0&limit=20&startDate=2026-08-15&endDate=2026-08-16"
        );
        assert_eq!(reqs[1].query_value("start").as_deref(), Some("20"));
        assert_eq!(
            reqs[1].query_value("startDate").as_deref(),
            Some("2026-08-15")
        );
        assert_eq!(
            reqs[2].target,
            "/activity-service/activity/12345/hrTimeInZones"
        );
        assert_eq!(reqs[3].target, "/activity-service/activity/12345/splits");
    }

    #[tokio::test]
    async fn sleep_and_heart_rate_use_display_name_raw_paths() {
        use crate::test_http::{recorded, spawn_mock, MockResponse};

        let mut server = spawn_mock(vec![
            MockResponse::json(200, "OK", r#"{"displayName":"athlete"}"#),
            MockResponse::json(200, "OK", r#"{"dailySleepDTO":{}}"#),
            MockResponse::json(200, "OK", r#"{"heartRateValues":[]}"#),
        ])
        .await;
        let client = mocked_garmin_client(&server.base_url).await;
        let day = Date::constant(2026, 8, 15);
        client.fetch_sleep(day).await.expect("sleep");
        client.fetch_heart_rate(day).await.expect("heart rate");
        server.wait().await;
        let reqs = recorded(&server.requests);
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0].target, "/userprofile-service/socialProfile");
        assert_eq!(
            reqs[1].target,
            "/wellness-service/wellness/dailySleepData/athlete?date=2026-08-15&nonSleepBufferMinutes=60"
        );
        assert_eq!(
            reqs[2].target,
            "/wellness-service/wellness/dailyHeartRate/athlete?date=2026-08-15"
        );
    }

    #[test]
    fn operations_trait_is_object_safe_for_service_fakes() {
        let client = GarminClient::new(GarminConfig::default(), None);
        let _: Arc<dyn GarminOperations> = Arc::new(client);
    }

    #[tokio::test]
    async fn invalid_weight_inputs_are_errors_not_panics() {
        // These fail before any login/network call, so no credentials/Redis needed.
        let client = GarminClient::new(GarminConfig::default(), None);
        let day = Date::constant(2026, 10, 1);
        assert!(matches!(
            client.delete_weigh_in("not-a-number", day).await,
            Err(GarminError::Other(_))
        ));
        assert!(matches!(
            client.delete_weigh_in("0", day).await,
            Err(GarminError::Other(_))
        ));
    }

    #[tokio::test]
    async fn login_lock_blocks_concurrent_credential_login_without_spending_slot() {
        let redis = RedisHandle::memory();
        redis
            .set_ex(LOGIN_LOCK_KEY, "other-worker", LOGIN_LOCK_TTL_SECONDS)
            .await;
        let client = configured_client("/nonexistent-garmin-dir", Some(redis.clone()));
        let err = client.ensure_login().await.unwrap_err();
        assert!(matches!(err, GarminError::LoginInProgress(_)), "{err:?}");
        assert!(!err.is_auth(), "contention must not look like lockout");
        assert_eq!(redis.get(LOGIN_ATTEMPTS_KEY).await, None);
        assert_eq!(
            redis.get(LOGIN_LOCK_KEY).await.as_deref(),
            Some("other-worker")
        );
    }

    #[tokio::test]
    async fn fetch_activities_propagates_upstream_error_instead_of_returning_empty() {
        use crate::test_http::{spawn_mock, MockResponse};

        let page1: Vec<Value> = (0..20).map(|id| json!({"activityId": id})).collect();
        let mut server = spawn_mock(vec![
            MockResponse::json(200, "OK", json!(page1).to_string()),
            MockResponse::json(500, "Internal Server Error", "upstream error"),
        ])
        .await;
        let client = mocked_garmin_client(&server.base_url).await;
        let err = client
            .fetch_activities(Date::constant(2026, 8, 15), Date::constant(2026, 8, 16))
            .await
            .unwrap_err();
        assert!(matches!(err, GarminError::Request(_)), "{err:?}");
        server.wait().await;
    }

    #[tokio::test]
    async fn fetch_summary_propagates_upstream_error_instead_of_empty_object() {
        use crate::test_http::{spawn_mock, MockResponse};

        let mut server =
            spawn_mock(vec![MockResponse::json(503, "Service Unavailable", "down")]).await;
        let client = mocked_garmin_client(&server.base_url).await;
        let err = client
            .fetch_summary(Date::constant(2026, 8, 15))
            .await
            .unwrap_err();
        assert!(matches!(err, GarminError::Request(_)), "{err:?}");
        server.wait().await;
    }

    #[tokio::test]
    async fn login_lock_redis_outage_returns_request_error() {
        let client = configured_client("/nonexistent-garmin-dir", Some(RedisHandle::unavailable()));
        let err = client.ensure_login().await.unwrap_err();
        assert!(matches!(err, GarminError::Request(_)), "{err:?}");
        assert!(err.to_string().contains("unavailable"), "{err}");
    }

    #[tokio::test]
    async fn auth_failure_clears_redis_session_and_quarantines_disk_tokens() {
        use crate::test_http::{spawn_mock, MockResponse};

        let dir = temp_token_dir("auth-failure");
        let (oauth1, oauth2) = token_maps();
        crate::garmin_proto::Tokens::new(Some(oauth1.clone()), Some(oauth2.clone()))
            .export_to_dir(&dir)
            .expect("export token files");
        let redis = RedisHandle::memory();
        let raw = serialize_cached_tokens(&oauth1, &oauth2).unwrap();
        redis
            .set_ex(REDIS_SESSION_KEY, &raw, SESSION_TTL_SECONDS)
            .await;
        // A resumed session fetches the OAuth consumer before refreshing.
        // The SDK configures that URL independently of the API base URLs.
        let mut server = spawn_mock(vec![
            MockResponse::json(200, "OK", r#"{"displayName":"athlete"}"#),
            MockResponse::json(401, "Unauthorized", "{}"),
            MockResponse::json(
                200,
                "OK",
                r#"{"consumer_key":"mock-key","consumer_secret":"mock-secret"}"#,
            ),
            MockResponse::json(400, "Bad Request", r#"{"error":"invalid_grant"}"#),
        ])
        .await;
        let client = GarminClient::new(
            GarminConfig {
                email: "user@example.com".to_string(),
                password: "secret".to_string(),
                token_dir: dir.to_str().unwrap().to_string(),
                timezone: "Europe/Chisinau".to_string(),
                base_urls: Some((
                    server.base_url.clone(),
                    server.base_url.clone(),
                    server.base_url.clone(),
                )),
                oauth_consumer_url: Some(format!("{}/consumer", server.base_url)),
                ..GarminConfig::default()
            },
            Some(redis.clone()),
        );
        let day = Date::constant(2026, 12, 1);
        let err = client.fetch_summary(day).await.unwrap_err();
        assert!(err.is_auth(), "{err:?}");
        {
            let requests = server.requests.lock().unwrap();
            assert_eq!(requests.len(), 4);
            assert_eq!(requests[2].target, "/consumer");
            assert_eq!(requests[3].method, "POST");
            assert!(requests[3].target.contains("/exchange/user/2.0"));
        }
        assert_eq!(redis.get(REDIS_SESSION_KEY).await, None);
        assert!(!dir.join("oauth1_token.json").exists());
        assert!(!dir.join("oauth2_token.json").exists());
        assert!(dir.join("oauth1_token.json.rejected").exists());
        assert!(dir.join("oauth2_token.json.rejected").exists());
        assert!(client.inner.cached.lock().await.is_none());
        server.wait().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod invalidation_tests {
    use super::tests::{configured_client, temp_token_dir, token_maps};
    use super::*;

    #[tokio::test]
    async fn auth_failure_does_not_delete_a_newer_session_or_quarantine_new_disk_tokens() {
        let dir = temp_token_dir("race");
        let (oauth1, oauth2) = token_maps();
        crate::garmin_proto::Tokens::new(Some(oauth1.clone()), Some(oauth2.clone()))
            .export_to_dir(&dir)
            .expect("export token files");
        let redis = RedisHandle::memory();
        let old_raw = serialize_cached_tokens(&oauth1, &oauth2).unwrap();
        redis
            .set_ex(REDIS_SESSION_KEY, &old_raw, SESSION_TTL_SECONDS)
            .await;
        let client = configured_client(dir.to_str().unwrap(), Some(redis.clone()));
        let (gc, _) = client
            .resume_session(Some(&old_raw))
            .await
            .expect("resume old");
        client.set_last_tokens(Some(old_raw));

        let mut value = serde_json::to_value(&oauth2).unwrap();
        value["access_token"] = json!("new-access-token-value");
        let newer_oauth2: OAuth2Token = serde_json::from_value(value).unwrap();
        let newer_raw = serialize_cached_tokens(&oauth1, &newer_oauth2).unwrap();
        redis
            .set_ex(REDIS_SESSION_KEY, &newer_raw, SESSION_TTL_SECONDS)
            .await;

        client.invalidate_session_after_auth_failure(&gc).await;
        assert_eq!(
            redis.get(REDIS_SESSION_KEY).await.as_deref(),
            Some(newer_raw.as_str()),
            "newer session must survive an older client's auth failure"
        );
        assert!(dir.join("oauth1_token.json").exists());
        assert!(!dir.join("oauth1_token.json.rejected").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
