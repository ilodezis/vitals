//! vitals-scheduler: scheduler framework, Redis locks/heartbeats, job registry
//! and job wiring.
//!
//! Required public API for `vitals-web` health and `vitals-app`:
//! [`KEEPALIVE_JOB_ID`], [`heartbeat_budgets`], [`scheduler_heartbeat_age`],
//! [`record_scheduler_heartbeat`], [`seed_heartbeats`], [`start`].

pub mod jobs;
pub mod scheduler;
pub mod scheduler_lock;

pub use jobs::register_all_jobs;
pub use scheduler::{
    clear_jobs, cron_expression, get_job, heartbeat_budgets, heartbeat_job_ids, job_runner,
    register_job, register_job_fn, registry_map, registry_snapshot, replace_jobs, run_job_once,
    run_job_once_at, seed_heartbeats, start, JobFuture, JobRunContext, JobRunner, JobSpec,
    JobTickOutcome, SchedulerEngine, TriggerKind, BUDGET_SLACK_SECONDS, FIRE_SAMPLES,
    JOB_DEFAULTS_MISFIRE_GRACE_TIME, JOB_FAILED_KEY_PREFIX, KEEPALIVE_JOB_ID,
};
pub use scheduler_lock::{
    record_scheduler_heartbeat, scheduler_heartbeat_age, scheduler_lock, with_scheduler_lock,
    LockState, SchedulerLockGuard,
};
