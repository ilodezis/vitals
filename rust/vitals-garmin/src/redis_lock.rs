//! Redis distributed lock helper for Garmin jobs, delegating to
//! `vitals_runtime::acquire_lock`.

use vitals_runtime::{acquire_lock, DistributedLockGuard, LockOutcome, RedisHandle};

pub struct SchedulerLock {
    guard: Option<DistributedLockGuard>,
    acquired: bool,
    error: Option<String>,
}

impl SchedulerLock {
    pub fn acquired(&self) -> bool {
        self.acquired
    }

    /// Redis error encountered while acquiring the lock, distinct from a busy
    /// lock held by another worker.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn noop() -> Self {
        Self {
            guard: None,
            acquired: true,
            error: None,
        }
    }

    /// Release the lock if we still own it (compare-and-delete by token).
    pub async fn release(mut self) {
        if let Some(mut guard) = self.guard.take() {
            let _ = guard.release().await;
        }
    }
}

/// Acquire `scheduler:lock:{job_id}` with NX+EX, preserving Redis errors so
/// callers do not mistake an outage for a busy lock. With no Redis there is
/// nobody to collide with, so the lock is always acquired (dev/tests).
pub async fn acquire(redis: Option<&RedisHandle>, job_id: &str, ttl_seconds: u64) -> SchedulerLock {
    let Some(redis) = redis else {
        return SchedulerLock::noop();
    };
    let key = format!("scheduler:lock:{job_id}");
    match acquire_lock(redis, &key, ttl_seconds).await {
        LockOutcome::Acquired(guard) => {
            tracing::debug!(job_id, ttl_seconds, "Acquired scheduler lock");
            SchedulerLock {
                guard: Some(guard),
                acquired: true,
                error: None,
            }
        }
        LockOutcome::Busy => {
            tracing::info!(job_id, "Scheduler lock busy - another worker holds it");
            SchedulerLock {
                guard: None,
                acquired: false,
                error: None,
            }
        }
        LockOutcome::Unavailable(err) => {
            tracing::error!(job_id, error = %err, "Scheduler lock Redis error");
            SchedulerLock {
                guard: None,
                acquired: false,
                error: Some(err),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unavailable_redis_surfaces_error_instead_of_busy() {
        let redis = RedisHandle::unavailable();
        let lock = acquire(Some(&redis), "garmin", 30).await;
        assert!(!lock.acquired());
        assert!(
            lock.error().is_some_and(|e| e.contains("unavailable")),
            "expected unavailable error, got {:?}",
            lock.error()
        );
    }
}
