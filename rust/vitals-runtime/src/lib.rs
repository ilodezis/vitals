//! Shared runtime state: DB handle, Redis (real or in-memory), HTTP client,
//! configuration, and a scheduler reload hook.

use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::Db;

type MemoryStore = Arc<Mutex<HashMap<String, (String, Option<Instant>)>>>;
type MemoryHashStore = Arc<Mutex<HashMap<String, HashMap<String, String>>>>;

/// Timeout for one Redis request/response round-trip. Without it a stalled TCP
/// connection hangs GET/SET/PING forever, freezing `/health` and scheduler locks.
pub const REDIS_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout for establishing one Redis connection attempt.
pub const REDIS_CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
/// Connection-manager reconnect attempts before commands fail.
pub const REDIS_CONNECTION_RETRIES: usize = 3;

/// ConnectionManager configuration with bounded timeouts so stalled Redis
/// sockets never hang `/health` or scheduler locks indefinitely.
pub fn connection_manager_config() -> redis::aio::ConnectionManagerConfig {
    redis::aio::ConnectionManagerConfig::new()
        .set_response_timeout(Some(REDIS_RESPONSE_TIMEOUT))
        .set_connection_timeout(Some(REDIS_CONNECTION_TIMEOUT))
        .set_number_of_retries(REDIS_CONNECTION_RETRIES)
        .set_max_delay(Duration::from_millis(2_000))
}

#[derive(Clone)]
pub enum RedisHandle {
    Local(local::Local),
    Memory(MemoryStore, MemoryHashStore),
    Real(redis::aio::ConnectionManager),
    /// Test/fault-injection handle: every Redis operation fails as if the
    /// server were unreachable or rejecting commands.
    Unavailable,
}

impl RedisHandle {
    pub fn memory() -> Self {
        RedisHandle::Memory(
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(Mutex::new(HashMap::new())),
        )
    }

    /// A handle whose Redis operations all fail. Used to test degraded paths.
    pub fn unavailable() -> Self {
        RedisHandle::Unavailable
    }

    pub async fn connect(url: &str) -> Result<Self, String> {
        if url.starts_with("sqlite:") {
            return local::Local::open(url).await.map(Self::Local);
        }
        let client = redis::Client::open(url).map_err(|e| e.to_string())?;
        // redis-rs' ConnectionManager retries an initial connect indefinitely when
        // the server is unreachable; bound startup so callers can fail closed
        // promptly instead of hanging before the HTTP listener binds.
        let mgr = tokio::time::timeout(
            Duration::from_secs(2),
            redis::aio::ConnectionManager::new_with_config(client, connection_manager_config()),
        )
        .await
        .map_err(|_| "redis connect timed out".to_string())?
        .map_err(|e| e.to_string())?;
        Ok(RedisHandle::Real(mgr))
    }

    fn mem_get(store: &MemoryStore, key: &str) -> Option<String> {
        let mut guard = store.lock().ok()?;
        if let Some((v, exp)) = guard.get(key) {
            if let Some(exp) = exp {
                if Instant::now() >= *exp {
                    guard.remove(key);
                    return None;
                }
            }
            return Some(v.clone());
        }
        None
    }

    fn mem_set(
        store: &MemoryStore,
        key: &str,
        value: &str,
        ttl: Option<u64>,
        nx: bool,
    ) -> Result<bool, String> {
        let mut guard = store
            .lock()
            .map_err(|_| "redis memory store lock poisoned".to_string())?;
        if let Some((_, Some(exp))) = guard.get(key) {
            if Instant::now() >= *exp {
                guard.remove(key);
            }
        }
        if nx && guard.contains_key(key) {
            return Ok(false);
        }
        let expiry = ttl.map(|s| Instant::now() + Duration::from_secs(s));
        guard.insert(key.to_string(), (value.to_string(), expiry));
        Ok(true)
    }

    pub async fn ping(&self) -> bool {
        match self {
            RedisHandle::Memory(_, _) => true,
            RedisHandle::Local(db) => db.ping().await,
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                redis::cmd("PING")
                    .query_async::<String>(&mut c)
                    .await
                    .is_ok()
            }
            RedisHandle::Unavailable => false,
        }
    }

    pub async fn get(&self, key: &str) -> Option<String> {
        match self {
            RedisHandle::Memory(store, _) => Self::mem_get(store, key),
            RedisHandle::Local(db) => db.get(key).await,
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                redis::cmd("GET")
                    .arg(key)
                    .query_async::<Option<String>>(&mut c)
                    .await
                    .ok()
                    .flatten()
            }
            RedisHandle::Unavailable => None,
        }
    }

    pub async fn set(&self, key: &str, value: &str) -> bool {
        match self {
            RedisHandle::Memory(store, _) => {
                matches!(Self::mem_set(store, key, value, None, false), Ok(true))
            }
            RedisHandle::Local(db) => db.put(key, value, None, false).await.unwrap_or(false),
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                let r: redis::RedisResult<String> = redis::cmd("SET")
                    .arg(key)
                    .arg(value)
                    .query_async(&mut c)
                    .await;
                r.is_ok()
            }
            RedisHandle::Unavailable => false,
        }
    }

    pub async fn set_ex(&self, key: &str, value: &str, ttl_seconds: u64) -> bool {
        match self {
            RedisHandle::Memory(store, _) => matches!(
                Self::mem_set(store, key, value, Some(ttl_seconds), false),
                Ok(true)
            ),
            RedisHandle::Local(db) => db
                .put(key, value, Some(ttl_seconds), false)
                .await
                .unwrap_or(false),
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                let r: redis::RedisResult<String> = redis::cmd("SET")
                    .arg(key)
                    .arg(value)
                    .arg("EX")
                    .arg(ttl_seconds)
                    .query_async(&mut c)
                    .await;
                r.is_ok()
            }
            RedisHandle::Unavailable => false,
        }
    }

    /// Tri-state `SET key value NX EX ttl`: `Ok(true)` = acquired,
    /// `Ok(false)` = key already exists (lock busy), `Err` = Redis failed
    /// (connection error, OOM, paused server…).
    pub async fn set_nx_ex_result(
        &self,
        key: &str,
        value: &str,
        ttl_seconds: u64,
    ) -> Result<bool, String> {
        match self {
            RedisHandle::Memory(store, _) => {
                Self::mem_set(store, key, value, Some(ttl_seconds), true)
            }
            RedisHandle::Local(db) => db.put(key, value, Some(ttl_seconds), true).await,
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                let r: redis::RedisResult<Option<String>> = redis::cmd("SET")
                    .arg(key)
                    .arg(value)
                    .arg("NX")
                    .arg("EX")
                    .arg(ttl_seconds)
                    .query_async(&mut c)
                    .await;
                match r {
                    Ok(Some(_)) => Ok(true),
                    Ok(None) => Ok(false),
                    Err(err) => Err(err.to_string()),
                }
            }
            RedisHandle::Unavailable => Err("redis unavailable".to_string()),
        }
    }

    /// Boolean compatibility wrapper. `false` means either busy or Redis error;
    /// use [`Self::set_nx_ex_result`] when the difference matters.
    pub async fn set_nx_ex(&self, key: &str, value: &str, ttl_seconds: u64) -> bool {
        matches!(
            self.set_nx_ex_result(key, value, ttl_seconds).await,
            Ok(true)
        )
    }

    pub async fn del(&self, key: &str) -> bool {
        match self {
            RedisHandle::Memory(store, hashes) => {
                if let Ok(mut h) = hashes.lock() {
                    h.remove(key);
                }
                if let Ok(mut g) = store.lock() {
                    g.remove(key);
                    true
                } else {
                    false
                }
            }
            RedisHandle::Local(db) => db.del(key, None).await,
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                let r: redis::RedisResult<i64> =
                    redis::cmd("DEL").arg(key).query_async(&mut c).await;
                r.map(|n| n > 0).unwrap_or(false)
            }
            RedisHandle::Unavailable => false,
        }
    }

    pub async fn del_if_eq(&self, key: &str, expected: &str) -> bool {
        match self {
            RedisHandle::Memory(store, _) => {
                if let Ok(mut g) = store.lock() {
                    if let Some((v, exp)) = g.get(key) {
                        let live = exp.map(|e| Instant::now() < e).unwrap_or(true);
                        if live && v == expected {
                            g.remove(key);
                            return true;
                        }
                    }
                    false
                } else {
                    false
                }
            }
            RedisHandle::Local(db) => db.del(key, Some(expected)).await,
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                let script = r#"
if redis.call('get', KEYS[1]) == ARGV[1] then
    return redis.call('del', KEYS[1])
else
    return 0
end"#;
                let r: redis::RedisResult<i64> = redis::Script::new(script)
                    .key(key)
                    .arg(expected)
                    .invoke_async(&mut c)
                    .await;
                r.map(|n| n > 0).unwrap_or(false)
            }
            RedisHandle::Unavailable => false,
        }
    }

    /// Atomic `INCR` + `EXPIRE` returning `Err` on Redis outage so callers
    /// such as login rate-limiters can fail closed.
    pub async fn incr_ex_result(&self, key: &str, ttl_seconds: u64) -> Result<i64, String> {
        match self {
            RedisHandle::Memory(store, _) => {
                let mut g = store
                    .lock()
                    .map_err(|_| "redis memory store lock poisoned".to_string())?;
                if let Some((_, Some(exp))) = g.get(key) {
                    if Instant::now() >= *exp {
                        g.remove(key);
                    }
                }
                if let Some((v, exp)) = g.get_mut(key) {
                    let n = v.parse::<i64>().unwrap_or(0) + 1;
                    *v = n.to_string();
                    if exp.is_none() {
                        *exp = Some(Instant::now() + Duration::from_secs(ttl_seconds));
                    }
                    return Ok(n);
                }
                g.insert(
                    key.to_string(),
                    (
                        "1".to_string(),
                        Some(Instant::now() + Duration::from_secs(ttl_seconds)),
                    ),
                );
                Ok(1)
            }
            RedisHandle::Local(db) => db.incr(key, ttl_seconds).await,
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                let script = r#"
local n = redis.call('INCR', KEYS[1])
if n == 1 or redis.call('TTL', KEYS[1]) < 0 then
    redis.call('EXPIRE', KEYS[1], ARGV[1])
end
return n"#;
                let n: redis::RedisResult<i64> = redis::Script::new(script)
                    .key(key)
                    .arg(ttl_seconds)
                    .invoke_async(&mut c)
                    .await;
                n.map_err(|e| e.to_string())
            }
            RedisHandle::Unavailable => Err("redis unavailable".to_string()),
        }
    }

    pub async fn incr_ex(&self, key: &str, ttl_seconds: u64) -> i64 {
        self.incr_ex_result(key, ttl_seconds).await.unwrap_or(0)
    }

    pub async fn hget(&self, key: &str, field: &str) -> Option<String> {
        match self {
            RedisHandle::Memory(_, hashes) => hashes
                .lock()
                .ok()
                .and_then(|g| g.get(key).and_then(|m| m.get(field).cloned())),
            RedisHandle::Local(db) => db.hash(key).await.remove(field),
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                redis::cmd("HGET")
                    .arg(key)
                    .arg(field)
                    .query_async::<Option<String>>(&mut c)
                    .await
                    .ok()
                    .flatten()
            }
            RedisHandle::Unavailable => None,
        }
    }

    pub async fn expire(&self, key: &str, ttl_seconds: u64) -> bool {
        match self {
            RedisHandle::Memory(store, _) => {
                if let Ok(mut g) = store.lock() {
                    if let Some((_, exp)) = g.get_mut(key) {
                        *exp = Some(Instant::now() + Duration::from_secs(ttl_seconds));
                        return true;
                    }
                }
                false
            }
            RedisHandle::Local(db) => db.expire(key, None, ttl_seconds).await,
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                let r: redis::RedisResult<i64> = redis::cmd("EXPIRE")
                    .arg(key)
                    .arg(ttl_seconds)
                    .query_async(&mut c)
                    .await;
                r.map(|n| n > 0).unwrap_or(false)
            }
            RedisHandle::Unavailable => false,
        }
    }

    pub async fn expire_if_eq(&self, key: &str, expected: &str, ttl_seconds: u64) -> bool {
        match self {
            RedisHandle::Memory(store, _) => {
                if let Ok(mut g) = store.lock() {
                    if let Some((v, exp)) = g.get_mut(key) {
                        let live = exp.map(|e| Instant::now() < e).unwrap_or(true);
                        if live && v == expected {
                            *exp = Some(Instant::now() + Duration::from_secs(ttl_seconds));
                            return true;
                        }
                    }
                }
                false
            }
            RedisHandle::Local(db) => db.expire(key, Some(expected), ttl_seconds).await,
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                let script = r#"
if redis.call('get', KEYS[1]) == ARGV[1] then
    return redis.call('expire', KEYS[1], ARGV[2])
else
    return 0
end"#;
                let r: redis::RedisResult<i64> = redis::Script::new(script)
                    .key(key)
                    .arg(expected)
                    .arg(ttl_seconds)
                    .invoke_async(&mut c)
                    .await;
                r.map(|n| n > 0).unwrap_or(false)
            }
            RedisHandle::Unavailable => false,
        }
    }

    pub async fn hset(&self, key: &str, fields: &[(&str, &str)]) -> bool {
        if fields.is_empty() {
            return true;
        }
        match self {
            RedisHandle::Memory(_, hashes) => {
                if let Ok(mut g) = hashes.lock() {
                    let entry = g.entry(key.to_string()).or_default();
                    for (field, value) in fields {
                        entry.insert((*field).to_string(), (*value).to_string());
                    }
                    true
                } else {
                    false
                }
            }
            RedisHandle::Local(db) => db.hset(key, fields, None).await,
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                let mut cmd = redis::cmd("HSET");
                cmd.arg(key);
                for (field, value) in fields {
                    cmd.arg(*field).arg(*value);
                }
                cmd.query_async::<i64>(&mut c).await.is_ok()
            }
            RedisHandle::Unavailable => false,
        }
    }

    pub async fn hset_with_ttl(
        &self,
        key: &str,
        fields: &[(&str, &str)],
        ttl_seconds: u64,
    ) -> bool {
        if fields.is_empty() {
            return true;
        }
        match self {
            RedisHandle::Memory(_, hashes) => {
                if let Ok(mut g) = hashes.lock() {
                    let entry = g.entry(key.to_string()).or_default();
                    for (field, value) in fields {
                        entry.insert((*field).to_string(), (*value).to_string());
                    }
                    true
                } else {
                    false
                }
            }
            RedisHandle::Local(db) => db.hset(key, fields, Some(ttl_seconds)).await,
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                let mut cmd = redis::cmd("HSET");
                cmd.arg(key);
                for (field, value) in fields {
                    cmd.arg(*field).arg(*value);
                }
                if cmd.query_async::<i64>(&mut c).await.is_err() {
                    return false;
                }
                redis::cmd("EXPIRE")
                    .arg(key)
                    .arg(ttl_seconds)
                    .query_async::<i64>(&mut c)
                    .await
                    .is_ok()
            }
            RedisHandle::Unavailable => false,
        }
    }

    pub async fn hgetall(&self, key: &str) -> HashMap<String, String> {
        match self {
            RedisHandle::Memory(_, hashes) => hashes
                .lock()
                .ok()
                .and_then(|g| g.get(key).cloned())
                .unwrap_or_default(),
            RedisHandle::Local(db) => db.hash(key).await,
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                redis::cmd("HGETALL")
                    .arg(key)
                    .query_async::<HashMap<String, String>>(&mut c)
                    .await
                    .unwrap_or_default()
            }
            RedisHandle::Unavailable => HashMap::new(),
        }
    }

    pub async fn ttl(&self, key: &str) -> Option<i64> {
        match self {
            RedisHandle::Memory(store, _) => {
                if let Ok(g) = store.lock() {
                    if let Some((_, exp)) = g.get(key) {
                        return exp
                            .map(|e| e.saturating_duration_since(Instant::now()).as_secs() as i64);
                    }
                }
                None
            }
            RedisHandle::Local(db) => db.ttl(key).await,
            RedisHandle::Real(mgr) => {
                let mut c = mgr.clone();
                redis::cmd("TTL")
                    .arg(key)
                    .query_async::<i64>(&mut c)
                    .await
                    .ok()
            }
            RedisHandle::Unavailable => None,
        }
    }
}

/// Outcome of acquiring a distributed Redis lock.
#[derive(Debug)]
pub enum LockOutcome {
    Acquired(DistributedLockGuard),
    Busy,
    Unavailable(String),
}

/// Ownership guard for a `SET NX EX` lock released via Lua compare-and-delete.
#[derive(Debug)]
pub struct DistributedLockGuard {
    redis: Option<RedisHandle>,
    key: String,
    token: String,
    released: bool,
    renew_task: Option<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for RedisHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RedisHandle::Memory(_, _) => f.write_str("RedisHandle::Memory"),
            RedisHandle::Local(_) => f.write_str("Local"),
            RedisHandle::Real(_) => f.write_str("RedisHandle::Real"),
            RedisHandle::Unavailable => f.write_str("RedisHandle::Unavailable"),
        }
    }
}

impl DistributedLockGuard {
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Renew the lock TTL periodically (every `ttl / 3`, min 1s) while the
    /// guard stays held. Stopped automatically on [`Self::release`] or drop.
    pub fn spawn_lease_renewal(&mut self, ttl_seconds: u64) {
        if self.released || self.renew_task.is_some() || ttl_seconds < 3 {
            return;
        }
        let Some(redis) = self.redis.clone() else {
            return;
        };
        let key = self.key.clone();
        let token = self.token.clone();
        let interval = Duration::from_secs((ttl_seconds / 3).max(1));
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            self.renew_task = Some(handle.spawn(async move {
                loop {
                    tokio::time::sleep(interval).await;
                    if !redis.expire_if_eq(&key, &token, ttl_seconds).await {
                        break;
                    }
                }
            }));
        }
    }

    fn stop_renewal(&mut self) {
        if let Some(task) = self.renew_task.take() {
            task.abort();
        }
    }

    /// Release the lock if we still own it, returning `true` when deleted.
    pub async fn release(&mut self) -> bool {
        self.stop_renewal();
        if self.released {
            return false;
        }
        self.released = true;
        if let Some(redis) = self.redis.take() {
            return redis.del_if_eq(&self.key, &self.token).await;
        }
        false
    }
}

impl Drop for DistributedLockGuard {
    fn drop(&mut self) {
        self.stop_renewal();
        if self.released {
            return;
        }
        self.released = true;
        if let Some(redis) = self.redis.take() {
            let key = std::mem::take(&mut self.key);
            let token = std::mem::take(&mut self.token);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = redis.del_if_eq(&key, &token).await;
                });
            }
        }
    }
}

/// Acquire a distributed lock distinguishing busy vs Redis outage.
pub async fn acquire_lock(redis: &RedisHandle, key: &str, ttl_seconds: u64) -> LockOutcome {
    let token = uuid::Uuid::new_v4().simple().to_string();
    match redis.set_nx_ex_result(key, &token, ttl_seconds).await {
        Ok(true) => LockOutcome::Acquired(DistributedLockGuard {
            redis: Some(redis.clone()),
            key: key.to_string(),
            token,
            released: false,
            renew_task: None,
        }),
        Ok(false) => LockOutcome::Busy,
        Err(err) => LockOutcome::Unavailable(err),
    }
}

#[async_trait]
pub trait SchedulerReload: Send + Sync {
    async fn reload(&self) -> Result<(), String>;
}

pub struct AppState {
    pub db: Db,
    pub redis: RedisHandle,
    pub core_config: CoreConfig,
    pub web_config: WebConfig,
    pub http: reqwest::Client,
    pub scheduler: tokio::sync::Mutex<Option<Arc<dyn SchedulerReload>>>,
    config_cache: std::sync::RwLock<(u64, CoreConfig)>,
}

impl AppState {
    pub fn new(
        db: Db,
        redis: RedisHandle,
        core_config: CoreConfig,
        web_config: WebConfig,
    ) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .user_agent("Vitals/0.1")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let gen = vitals_core::runtime_settings::generation();
        let cached = core_config.clone();
        Arc::new(Self {
            db,
            redis,
            core_config,
            web_config,
            http,
            scheduler: tokio::sync::Mutex::new(None),
            config_cache: std::sync::RwLock::new((gen, cached)),
        })
    }

    /// Return the effective configuration, rebuilding only when the runtime
    /// overlay generation advances.
    pub fn config(&self) -> CoreConfig {
        let gen = vitals_core::runtime_settings::generation();
        if let Ok(guard) = self.config_cache.read() {
            if guard.0 == gen {
                return guard.1.clone();
            }
        }
        let fresh = CoreConfig::load().unwrap_or_else(|_| self.core_config.clone());
        if let Ok(mut guard) = self.config_cache.write() {
            *guard = (gen, fresh.clone());
        }
        fresh
    }

    pub async fn set_scheduler(&self, scheduler: Arc<dyn SchedulerReload>) {
        *self.scheduler.lock().await = Some(scheduler);
    }

    pub async fn reload_scheduler(&self) -> Result<(), String> {
        let guard = self.scheduler.lock().await;
        if let Some(s) = guard.as_ref() {
            s.reload().await
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_manager_config_sets_bounded_timeouts() {
        let debug = format!("{:?}", connection_manager_config());
        assert!(
            debug.contains("response_timeout: Some(5s)"),
            "response timeout missing: {debug}"
        );
        assert!(
            debug.contains("connection_timeout: Some(5s)"),
            "connection timeout missing: {debug}"
        );
        assert!(
            debug.contains(&format!("number_of_retries: {}", REDIS_CONNECTION_RETRIES)),
            "retry count missing: {debug}"
        );
    }

    #[tokio::test]
    async fn set_nx_ex_result_distinguishes_busy_from_error() {
        let memory = RedisHandle::memory();
        assert_eq!(memory.set_nx_ex_result("k", "v1", 30).await, Ok(true));
        assert_eq!(memory.set_nx_ex_result("k", "v2", 30).await, Ok(false));
        assert!(
            !memory.set_nx_ex("k", "v3", 30).await,
            "boolean wrapper still reports false for busy"
        );

        let down = RedisHandle::unavailable();
        let err = down.set_nx_ex_result("k", "v", 30).await.unwrap_err();
        assert!(err.contains("unavailable"), "{err}");
        assert!(!down.set_nx_ex("k", "v", 30).await);
        assert!(!down.ping().await);
    }

    #[tokio::test]
    async fn incr_ex_result_hash_and_lock_outcome_work() {
        let mem = RedisHandle::memory();
        assert_eq!(mem.incr_ex_result("hits", 60).await, Ok(1));
        assert_eq!(mem.incr_ex_result("hits", 60).await, Ok(2));
        assert!(mem.hset("st:1", &[("a", "1"), ("b", "2")]).await);
        assert_eq!(mem.hget("st:1", "a").await.as_deref(), Some("1"));
        assert_eq!(mem.hgetall("st:1").await.len(), 2);

        let LockOutcome::Acquired(mut guard) = acquire_lock(&mem, "lock:1", 30).await else {
            panic!("expected acquired");
        };
        assert!(matches!(
            acquire_lock(&mem, "lock:1", 30).await,
            LockOutcome::Busy
        ));
        assert!(guard.release().await);
        assert!(matches!(
            acquire_lock(&mem, "lock:1", 30).await,
            LockOutcome::Acquired(_)
        ));

        let down = RedisHandle::unavailable();
        assert!(down.incr_ex_result("hits", 60).await.is_err());
        assert!(matches!(
            acquire_lock(&down, "lock:1", 30).await,
            LockOutcome::Unavailable(_)
        ));
    }

    #[tokio::test]
    async fn expire_if_eq_and_lease_renewal_preserve_ownership() {
        let mem = RedisHandle::memory();
        assert!(mem.set_ex("lease:1", "tok-a", 1).await);
        assert!(!mem.expire_if_eq("lease:1", "tok-b", 60).await);
        assert!(mem.expire_if_eq("lease:1", "tok-a", 60).await);
        assert!(mem.ttl("lease:1").await.is_some_and(|ttl| ttl >= 50));

        let LockOutcome::Acquired(mut guard) = acquire_lock(&mem, "lease:2", 3).await else {
            panic!("expected acquired");
        };
        guard.spawn_lease_renewal(3);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(mem.ttl("lease:2").await.is_some_and(|ttl| ttl >= 2));
        assert!(guard.release().await);
        assert!(mem.get("lease:2").await.is_none());
    }
}

pub mod local;
