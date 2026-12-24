//! Redis-based distributed lock + liveness heartbeat for scheduler jobs,
//! delegating lock ownership and lease renewal to `vitals_runtime::acquire_lock`.

use std::future::Future;
use std::time::{SystemTime, UNIX_EPOCH};

use vitals_runtime::{acquire_lock, DistributedLockGuard, LockOutcome, RedisHandle};

fn heartbeat_key(job_id: &str) -> String {
    format!("scheduler:last_run:{job_id}")
}

fn lock_key(job_id: &str) -> String {
    format!("scheduler:lock:{job_id}")
}

fn now_epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn now_epoch_whole_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ── Heartbeat ────────────────────────────────────────────────────────────────

/// Stamp `scheduler:last_run:{job_id}` with now. Best-effort: a Redis hiccup
/// must never break the job whose liveness is being recorded.
pub async fn record_scheduler_heartbeat(redis: &RedisHandle, job_id: &str) {
    let value = now_epoch_whole_seconds().to_string();
    if !redis.set(&heartbeat_key(job_id), &value).await {
        tracing::warn!(job_id, "Could not record scheduler heartbeat");
    }
}

/// Seconds since `job_id` last recorded a heartbeat, or `None` if it never
/// has (key missing / unreadable) — `/health` treats that as stale too.
pub async fn scheduler_heartbeat_age(redis: &RedisHandle, job_id: &str) -> Option<f64> {
    let raw = redis.get(&heartbeat_key(job_id)).await?;
    let ts = raw.trim().parse::<f64>().ok()?;
    if !ts.is_finite() {
        return None;
    }
    Some((now_epoch_seconds() - ts).max(0.0))
}

// ── Distributed lock ─────────────────────────────────────────────────────────

/// Outcome of trying to acquire a scheduler lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockState {
    Acquired,
    Busy,
    Error(String),
}

/// Thin wrapper over `vitals_runtime::DistributedLockGuard` preserving the
/// scheduler's `LockState` and `Option<&RedisHandle>` semantics.
pub struct SchedulerLockGuard {
    guard: Option<DistributedLockGuard>,
    key: String,
    acquired: bool,
    error: Option<String>,
}

impl SchedulerLockGuard {
    pub fn acquired(&self) -> bool {
        self.acquired
    }

    /// Error from Redis while trying to acquire, distinct from a busy lock.
    pub fn lock_error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn state(&self) -> LockState {
        if let Some(error) = &self.error {
            LockState::Error(error.clone())
        } else if self.acquired {
            LockState::Acquired
        } else {
            LockState::Busy
        }
    }

    /// Start background lease renewal while this lock is held.
    pub fn spawn_lease_renewal(&mut self, ttl_seconds: u64) {
        if let Some(guard) = self.guard.as_mut() {
            guard.spawn_lease_renewal(ttl_seconds);
        }
    }

    /// Release only if we still own the lock. Errors are logged and the TTL is
    /// left as the safety net.
    pub async fn release(mut self) {
        if let Some(mut guard) = self.guard.take() {
            if !guard.release().await {
                tracing::warn!(
                    lock = %self.key,
                    "Could not release scheduler lock - relying on TTL"
                );
            }
        }
        self.acquired = false;
    }
}

/// Acquire `scheduler:lock:{job_id}` with a random token, NX + EX TTL.
///
/// The lock is always considered acquired when `redis` is `None` (dev/tests
/// with no Redis have nobody to collide with).
pub async fn scheduler_lock(
    redis: Option<&RedisHandle>,
    job_id: &str,
    ttl_seconds: u64,
) -> SchedulerLockGuard {
    let Some(redis) = redis else {
        return SchedulerLockGuard {
            guard: None,
            key: String::new(),
            acquired: true,
            error: None,
        };
    };
    let key = lock_key(job_id);
    match acquire_lock(redis, &key, ttl_seconds).await {
        LockOutcome::Acquired(guard) => {
            tracing::debug!(job_id, ttl_seconds, "Acquired scheduler lock");
            SchedulerLockGuard {
                guard: Some(guard),
                key,
                acquired: true,
                error: None,
            }
        }
        LockOutcome::Busy => {
            tracing::info!(job_id, "Scheduler lock busy — another worker holds it");
            SchedulerLockGuard {
                guard: None,
                key,
                acquired: false,
                error: None,
            }
        }
        LockOutcome::Unavailable(error) => {
            tracing::error!(job_id, error = %error, "Scheduler lock Redis error");
            SchedulerLockGuard {
                guard: None,
                key,
                acquired: false,
                error: Some(error),
            }
        }
    }
}

/// Acquire `scheduler:lock:{job_id}`, keep the lease renewed for long runs,
/// execute `f`, and release.
///
/// * `Ok(Some(value))` — lock acquired, body ran, returned `value`;
/// * `Ok(None)` — another worker holds the lock, body skipped;
/// * `Err(error)` — Redis failed while acquiring (not a busy lock).
pub async fn with_scheduler_lock<F, Fut, T>(
    redis: Option<&RedisHandle>,
    job_id: &str,
    ttl_seconds: u64,
    f: F,
) -> Result<Option<T>, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    let mut guard = scheduler_lock(redis, job_id, ttl_seconds).await;
    if let Some(error) = guard.lock_error() {
        return Err(error.to_string());
    }
    if !guard.acquired() {
        return Ok(None);
    }
    guard.spawn_lease_renewal(ttl_seconds);
    let result = f().await;
    guard.release().await;
    Ok(Some(result))
}
