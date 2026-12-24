//! `/health`: anonymous liveness answering 503 when DB, Redis, scheduler
//! heartbeats or the backup marker are unhealthy.

use axum::extract::State;
use axum::http::header::HeaderMap;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use vitals_runtime::AppState;

use crate::auth::session_from_headers;
use crate::http_util::json as json_resp;

pub const DEFAULT_BACKUP_STATUS_DIR: &str = "/backup_status";
/// A backup older than 36 hours is considered stale (the sidecar should run
/// daily; this tolerates one missed run/night before failing `/health`).
pub const DEFAULT_BACKUP_MAX_AGE_SECONDS: u64 = 36 * 3600;
pub const BACKUP_OK_MARKER: &str = "backup_ok";
pub const BACKUP_FAILED_MARKER: &str = "backup_failed";

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/health", get(health))
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn backup_status_dir() -> String {
    vitals_core::runtime_settings::env("VITALS_BACKUP_STATUS_DIR")
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BACKUP_STATUS_DIR.to_string())
}

fn backup_max_age_seconds() -> u64 {
    vitals_core::runtime_settings::env("VITALS_BACKUP_MAX_AGE_SECONDS")
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_BACKUP_MAX_AGE_SECONDS)
}

/// Contract with the backup sidecar: `backup_ok` holds the unix timestamp of
/// the last successful full backup, `backup_failed` exists on any failure.
/// Missing dir/marker or an unreadable marker is never healthy.
pub fn backup_state_at(path: &Path, now_epoch: i64, max_age_seconds: u64) -> &'static str {
    if !path.is_dir() {
        return "failed";
    }
    if path.join(BACKUP_FAILED_MARKER).exists() {
        return "failed";
    }
    let raw = match std::fs::read_to_string(path.join(BACKUP_OK_MARKER)) {
        Ok(raw) => raw,
        Err(_) => return "failed",
    };
    let Ok(stamp) = raw.trim().parse::<i64>() else {
        return "failed";
    };
    if stamp <= 0 {
        return "failed";
    }
    let age = now_epoch.saturating_sub(stamp);
    if age > max_age_seconds as i64 {
        "stale"
    } else {
        "ok"
    }
}

async fn backup_state_at_async(path: &Path, now_epoch: i64, max_age_seconds: u64) -> &'static str {
    let is_dir = tokio::fs::metadata(path)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if !is_dir {
        return "failed";
    }
    if tokio::fs::try_exists(path.join(BACKUP_FAILED_MARKER))
        .await
        .unwrap_or(true)
    {
        return "failed";
    }
    let raw = match tokio::fs::read_to_string(path.join(BACKUP_OK_MARKER)).await {
        Ok(raw) => raw,
        Err(_) => return "failed",
    };
    let Ok(stamp) = raw.trim().parse::<i64>() else {
        return "failed";
    };
    if stamp <= 0 {
        return "failed";
    }
    let age = now_epoch.saturating_sub(stamp);
    if age > max_age_seconds as i64 {
        "stale"
    } else {
        "ok"
    }
}

async fn backup_state() -> &'static str {
    let dir = backup_status_dir();
    backup_state_at_async(Path::new(&dir), unix_now(), backup_max_age_seconds()).await
}

async fn health(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let db_ok = state.db.ping().await.is_ok();

    let mut redis_ok = state.redis.ping().await;
    let mut heartbeat_age: Option<f64> = None;
    let mut stale_jobs: Option<Vec<String>> = None;
    if redis_ok {
        let cfg = state.config();
        let timezone = cfg.timezone.clone();
        let budgets = vitals_scheduler::heartbeat_budgets(&timezone);
        let mut stale = Vec::new();
        for (job_id, budget) in budgets {
            let age = vitals_scheduler::scheduler_heartbeat_age(&state.redis, &job_id).await;
            if job_id == vitals_scheduler::KEEPALIVE_JOB_ID {
                heartbeat_age = age;
            }
            if age.map(|a| a > budget).unwrap_or(true) {
                stale.push(job_id);
            }
        }
        stale_jobs = Some(stale);
    } else {
        redis_ok = false;
    }
    let scheduler_ok = stale_jobs.as_ref().map(|s| s.is_empty()).unwrap_or(false);
    let backup = backup_state().await;
    let backup_ok = backup == "ok";
    let status_str = if db_ok && redis_ok && scheduler_ok && backup_ok {
        "ok"
    } else {
        "error"
    };
    let mut body = Map::new();
    body.insert("status".into(), json!(status_str));
    body.insert("database".into(), json!(if db_ok { "ok" } else { "down" }));
    body.insert("redis".into(), json!(if redis_ok { "ok" } else { "down" }));
    body.insert(
        "scheduler".into(),
        json!(if scheduler_ok { "ok" } else { "stale" }),
    );
    body.insert("backup".into(), json!(backup));
    if session_from_headers(&state, &headers).is_some() {
        body.insert(
            "scheduler_heartbeat_age_seconds".into(),
            json!(heartbeat_age),
        );
        body.insert("stale_jobs".into(), json!(stale_jobs.unwrap_or_default()));
    }
    let status = if status_str == "ok" {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    json_resp(status, &Value::Object(body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_status_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("vitals-health-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn backup_state_requires_fresh_ok_marker() {
        let now = 1_800_000_000i64;
        let max_age = DEFAULT_BACKUP_MAX_AGE_SECONDS;

        let missing =
            std::env::temp_dir().join(format!("vitals-health-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        assert_eq!(backup_state_at(&missing, now, max_age), "failed");

        let dir = temp_status_dir("cases");
        assert_eq!(
            backup_state_at(&dir, now, max_age),
            "failed",
            "missing backup_ok marker is not healthy"
        );

        std::fs::write(dir.join(BACKUP_OK_MARKER), format!("{now}\n")).expect("ok marker");
        assert_eq!(backup_state_at(&dir, now, max_age), "ok");
        assert_eq!(backup_state_at(&dir, now + max_age as i64, max_age), "ok");
        assert_eq!(
            backup_state_at(&dir, now + max_age as i64 + 1, max_age),
            "stale"
        );

        std::fs::write(dir.join(BACKUP_OK_MARKER), format!("{}", now - 48 * 3600))
            .expect("stale marker");
        assert_eq!(backup_state_at(&dir, now, max_age), "stale");

        std::fs::write(dir.join(BACKUP_FAILED_MARKER), "").expect("failed marker");
        assert_eq!(
            backup_state_at(&dir, now, max_age),
            "failed",
            "failed marker wins even next to a fresh backup_ok"
        );

        std::fs::write(dir.join(BACKUP_OK_MARKER), "not-a-timestamp").expect("bad marker");
        std::fs::remove_file(dir.join(BACKUP_FAILED_MARKER)).expect("rm failed");
        assert_eq!(backup_state_at(&dir, now, max_age), "failed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_max_age_env_defaults_and_parses() {
        const KEY: &str = "VITALS_BACKUP_MAX_AGE_SECONDS";
        vitals_core::runtime_settings::discard(KEY);
        assert_eq!(backup_max_age_seconds(), DEFAULT_BACKUP_MAX_AGE_SECONDS);
        vitals_core::runtime_settings::set_env(KEY, "60");
        assert_eq!(backup_max_age_seconds(), 60);
        vitals_core::runtime_settings::set_env(KEY, "nonsense");
        assert_eq!(backup_max_age_seconds(), DEFAULT_BACKUP_MAX_AGE_SECONDS);
        vitals_core::runtime_settings::discard(KEY);
    }
}
