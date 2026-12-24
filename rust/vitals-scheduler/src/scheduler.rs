//! Lightweight async scheduler framework.
//!
//! Uses a Tokio loop over `croner` cron expressions and interval durations:
//!
//! * an atomically swappable job registry (`JobSpec`, `replace_jobs`);
//! * per-job Redis lock (`scheduler:lock:{job_id}`) and heartbeat
//!   (`scheduler:last_run:{job_id}`) recorded after acquiring the lock;
//! * a `warn` `system` alert `scheduler.job_failed:{job_id}` on failure,
//!   resolved on the next successful execution (not on `LockBusy`);
//! * an always-on `keepalive` tick every minute;
//! * `/health` budgets derived from each heartbeat-enabled job's schedule;
//! * graceful shutdown draining in-flight job tasks before exit.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration as StdDuration;

use croner::Cron;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ZonedDateTime};
use serde_json::{Map, Value};
use tokio::sync::watch;
use tokio::task::{JoinError, JoinHandle, JoinSet};
use vitals_core::alerts_service;
use vitals_core::enums::{Domain, Severity};
use vitals_core::i18n;
use vitals_runtime::{AppState, SchedulerReload};

use crate::scheduler_lock::{record_scheduler_heartbeat, with_scheduler_lock};

pub const KEEPALIVE_JOB_ID: &str = "keepalive";

/// Allow a late tick up to an hour after its scheduled fire time.
pub const JOB_DEFAULTS_MISFIRE_GRACE_TIME: u64 = 3600;
const SHUTDOWN_DRAIN_TIMEOUT: StdDuration = StdDuration::from_secs(30);

/// One active alert per failing job — the id is part of the key.
pub const JOB_FAILED_KEY_PREFIX: &str = "scheduler.job_failed";

/// How many upcoming fires to sample when sizing a job's staleness budget.
pub const FIRE_SAMPLES: usize = 8;
/// Slack on top of the widest gap.
pub const BUDGET_SLACK_SECONDS: f64 = 300.0;
const DEFAULT_GAP_SECONDS: f64 = 86_400.0;
const KEEPALIVE_BUDGET_SECONDS: f64 = 120.0;
const KEEPALIVE_INTERVAL_SECONDS: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TriggerKind {
    Interval,
    Cron,
}

impl TriggerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TriggerKind::Interval => "interval",
            TriggerKind::Cron => "cron",
        }
    }
}

impl fmt::Display for TriggerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// When a tick was actually scheduled to fire, plus the local calendar date
/// that fire belongs to. A late tick after midnight (misfire within the one
/// hour grace window) must still close/plan the day it was scheduled for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobRunContext {
    pub fire_time: Timestamp,
    pub local_date: Date,
}

impl JobRunContext {
    pub fn at(fire_time: Timestamp, timezone: &str) -> Self {
        let tz = parse_timezone(timezone);
        Self {
            fire_time,
            local_date: fire_time.to_zoned_datetime(tz).date(),
        }
    }

    pub fn now(timezone: &str) -> Self {
        Self::at(Timestamp::now(), timezone)
    }
}

pub type JobFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
pub type JobRunner = Arc<dyn Fn(Arc<AppState>, JobRunContext) -> JobFuture + Send + Sync>;

/// Wrap an async closure into a [`JobRunner`].
pub fn job_runner<F, Fut>(f: F) -> JobRunner
where
    F: Fn(Arc<AppState>, JobRunContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), String>> + Send + 'static,
{
    Arc::new(move |state, run| Box::pin(f(state, run)))
}

/// A registered scheduled job.
#[derive(Clone)]
pub struct JobSpec {
    pub id: String,
    pub trigger: TriggerKind,
    pub trigger_kwargs: Map<String, Value>,
    pub lock_ttl: u64,
    pub heartbeat: bool,
    pub runner: JobRunner,
}

impl JobSpec {
    pub fn new(
        id: impl Into<String>,
        runner: JobRunner,
        trigger: TriggerKind,
        trigger_kwargs: Map<String, Value>,
    ) -> Self {
        Self {
            id: id.into(),
            trigger,
            trigger_kwargs,
            lock_ttl: 300,
            heartbeat: true,
            runner,
        }
    }
}

impl fmt::Debug for JobSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobSpec")
            .field("id", &self.id)
            .field("trigger", &self.trigger)
            .field("trigger_kwargs", &self.trigger_kwargs)
            .field("lock_ttl", &self.lock_ttl)
            .field("heartbeat", &self.heartbeat)
            .finish()
    }
}

fn registry() -> &'static RwLock<BTreeMap<String, JobSpec>> {
    static REGISTRY: OnceLock<RwLock<BTreeMap<String, JobSpec>>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(BTreeMap::new()))
}

/// Jobs known to have no active `scheduler.job_failed` alert in the DB so
/// healthy ticks avoid opening an empty write transaction every few seconds.
fn clean_jobs() -> &'static Mutex<HashSet<String>> {
    static CLEAN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    CLEAN.get_or_init(|| Mutex::new(HashSet::new()))
}

fn mark_job_dirty(job_id: &str) {
    if let Ok(mut guard) = clean_jobs().lock() {
        guard.remove(job_id);
    }
}

fn mark_job_clean(job_id: &str) {
    if let Ok(mut guard) = clean_jobs().lock() {
        guard.insert(job_id.to_string());
    }
}

fn is_job_clean(job_id: &str) -> bool {
    clean_jobs()
        .lock()
        .map(|guard| guard.contains(job_id))
        .unwrap_or(false)
}

fn clear_clean_jobs() {
    if let Ok(mut guard) = clean_jobs().lock() {
        guard.clear();
    }
}

/// Register (or replace) a scheduled job by id.
pub fn register_job(spec: JobSpec) {
    let mut guard = registry().write().unwrap_or_else(|e| e.into_inner());
    mark_job_dirty(&spec.id);
    guard.insert(spec.id.clone(), spec);
}

/// Atomically replace the entire job registry under a single write lock so
/// concurrent health checks never observe an empty or half-populated registry.
pub fn replace_jobs(specs: Vec<JobSpec>) {
    let mut next = BTreeMap::new();
    for spec in specs {
        next.insert(spec.id.clone(), spec);
    }
    let mut guard = registry().write().unwrap_or_else(|e| e.into_inner());
    clear_clean_jobs();
    *guard = next;
}

/// Convenience registration from an async function/closure.
pub fn register_job_fn<F, Fut>(
    job_id: &str,
    trigger: TriggerKind,
    trigger_kwargs: Map<String, Value>,
    lock_ttl: u64,
    heartbeat: bool,
    f: F,
) where
    F: Fn(Arc<AppState>, JobRunContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), String>> + Send + 'static,
{
    register_job(JobSpec {
        id: job_id.to_string(),
        trigger,
        trigger_kwargs,
        lock_ttl,
        heartbeat,
        runner: job_runner(f),
    });
}

/// Drop all registered jobs (test isolation).
pub fn clear_jobs() {
    let mut guard = registry().write().unwrap_or_else(|e| e.into_inner());
    clear_clean_jobs();
    guard.clear();
}

/// Job ids `/health` should watch — keepalive plus every registered job that
/// records a heartbeat.
pub fn heartbeat_job_ids() -> Vec<String> {
    let guard = registry().read().unwrap_or_else(|e| e.into_inner());
    let mut ids = vec![KEEPALIVE_JOB_ID.to_string()];
    ids.extend(
        guard
            .values()
            .filter(|spec| spec.heartbeat)
            .map(|spec| spec.id.clone()),
    );
    ids
}

/// Snapshot of the current registry, sorted by id.
pub fn registry_snapshot() -> Vec<JobSpec> {
    let guard = registry().read().unwrap_or_else(|e| e.into_inner());
    guard.values().cloned().collect()
}

/// Current registry as a map (clone).
pub fn registry_map() -> BTreeMap<String, JobSpec> {
    let guard = registry().read().unwrap_or_else(|e| e.into_inner());
    guard.clone()
}

pub fn get_job(job_id: &str) -> Option<JobSpec> {
    let guard = registry().read().unwrap_or_else(|e| e.into_inner());
    guard.get(job_id).cloned()
}

// ── Schedule helpers ─────────────────────────────────────────────────────────

fn kwargs_value_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn field_is_provided(kwargs: &Map<String, Value>, key: &str) -> bool {
    matches!(kwargs.get(key), Some(v) if !v.is_null())
}

/// Build the croner expression for APScheduler-style cron kwargs.
///
/// APScheduler's `CronTrigger` fills fields before the last explicitly given
/// field with `*` and fields after it with its default values (hour/minute/
/// second 0, month/day 1). That is why `hour=8, day_of_week="mon"` fires once
/// at 08:00 (minute defaults to 0) while `minute=5` alone means every hour at
/// :05 (hour is before the last given field and becomes `*`).
pub fn cron_expression(kwargs: &Map<String, Value>) -> String {
    // APScheduler FIELD_NAMES order with DEFAULT_VALUES for trailing fields.
    let fields: [(&str, &str); 8] = [
        ("year", "*"),
        ("month", "1"),
        ("day", "1"),
        ("week", "*"),
        ("day_of_week", "*"),
        ("hour", "0"),
        ("minute", "0"),
        ("second", "0"),
    ];
    let last_provided = fields
        .iter()
        .rposition(|(key, _)| field_is_provided(kwargs, key));

    let mut values: [String; 8] = std::array::from_fn(|_| String::new());
    for (idx, (key, default_after)) in fields.iter().enumerate() {
        if let Some(value) = kwargs.get(*key).filter(|v| !v.is_null()) {
            values[idx] = kwargs_value_str(value);
        } else if let Some(last) = last_provided {
            values[idx] = if idx > last {
                (*default_after).to_string()
            } else {
                "*".to_string()
            };
        } else {
            values[idx] = "*".to_string();
        }
    }

    // croner order: second minute hour day-of-month month day-of-week [year].
    // APScheduler's `week` (ISO week) has no croner equivalent and is unused
    // by every Vitals job.
    format!(
        "{} {} {} {} {} {}",
        values[7], values[6], values[5], values[2], values[1], values[4]
    )
}

fn parse_cron(kwargs: &Map<String, Value>) -> Result<Cron, String> {
    let expr = cron_expression(kwargs);
    Cron::from_str(&expr).map_err(|e| format!("invalid cron expression {expr:?}: {e}"))
}

fn value_as_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn interval_duration(kwargs: &Map<String, Value>) -> Option<SignedDuration> {
    let get = |key: &str| value_as_f64(kwargs.get(key)).unwrap_or(0.0);
    let seconds = get("weeks") * 7.0 * 86_400.0
        + get("days") * 86_400.0
        + get("hours") * 3_600.0
        + get("minutes") * 60.0
        + get("seconds");
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    let millis = (seconds * 1000.0).round() as i64;
    (millis > 0).then(|| SignedDuration::from_millis(millis))
}

fn parse_timezone(timezone: &str) -> TimeZone {
    TimeZone::get(timezone).unwrap_or(TimeZone::UTC)
}

fn max_gap_seconds(spec: &JobSpec, tz: &TimeZone) -> f64 {
    match spec.trigger {
        TriggerKind::Interval => interval_duration(&spec.trigger_kwargs)
            .map(|d| d.as_millis() as f64 / 1000.0)
            .unwrap_or(DEFAULT_GAP_SECONDS),
        TriggerKind::Cron => {
            let Ok(cron) = parse_cron(&spec.trigger_kwargs) else {
                return DEFAULT_GAP_SECONDS;
            };
            let now = Timestamp::now().to_zoned_datetime(tz.clone());
            let mut fires: Vec<ZonedDateTime> = Vec::with_capacity(FIRE_SAMPLES);
            let mut previous = now;
            for _ in 0..FIRE_SAMPLES {
                match cron.find_next_occurrence(&previous, false) {
                    Ok(next) => {
                        fires.push(next.clone());
                        previous = next;
                    }
                    Err(_) => break,
                }
            }
            let mut widest: Option<f64> = None;
            for pair in fires.windows(2) {
                let gap = (pair[1].timestamp().as_millisecond()
                    - pair[0].timestamp().as_millisecond()) as f64
                    / 1000.0;
                widest = Some(match widest {
                    Some(current) => current.max(gap),
                    None => gap,
                });
            }
            widest.unwrap_or(DEFAULT_GAP_SECONDS)
        }
    }
}

/// How stale each watched job's heartbeat may get before `/health` calls the
/// scheduler unhealthy, in seconds.
pub fn heartbeat_budgets(timezone: &str) -> BTreeMap<String, f64> {
    let tz = parse_timezone(timezone);
    let mut budgets = BTreeMap::new();
    budgets.insert(KEEPALIVE_JOB_ID.to_string(), KEEPALIVE_BUDGET_SECONDS);
    for spec in registry_snapshot() {
        if spec.heartbeat {
            budgets.insert(
                spec.id.clone(),
                max_gap_seconds(&spec, &tz) + BUDGET_SLACK_SECONDS,
            );
        }
    }
    budgets
}

/// Seed every monitored heartbeat at startup so `/health` is green immediately
/// (the first interval tick is up to a minute out).
pub async fn seed_heartbeats(redis: &vitals_runtime::RedisHandle) {
    for job_id in heartbeat_job_ids() {
        record_scheduler_heartbeat(redis, &job_id).await;
    }
}

// ── Job outcome tracking ─────────────────────────────────────────────────────

fn truncate_detail(error: &str) -> String {
    let detail: String = error.chars().take(200).collect();
    if detail.is_empty() {
        "Error".to_string()
    } else {
        detail
    }
}

fn job_needs_locale(job_id: &str) -> bool {
    !matches!(
        job_id,
        "environment_poll"
            | "environment_rollup"
            | "environment_cubic"
            | "raw_payload_sweep"
            | "share_purge"
    )
}

async fn record_job_outcome(state: &AppState, job_id: &str, error: Option<String>) {
    if error.is_none() && is_job_clean(job_id) {
        return;
    }
    if error.is_some() {
        mark_job_dirty(job_id);
    }
    let alert_key = format!("{JOB_FAILED_KEY_PREFIX}:{job_id}");
    let result: Result<(), vitals_core::CoreError> = async {
        let mut conn = state.db.acquire().await?;
        conn.begin().await?;
        let outcome = async {
            match &error {
                None => {
                    alerts_service::resolve_by_key(&mut conn, &alert_key, "").await?;
                }
                Some(detail) => {
                    let lang = vitals_settings::language_service::get_language(
                        &mut conn,
                        Some(&state.redis),
                    )
                    .await;
                    let message = i18n::t_lang(
                        &lang,
                        "alert.job_failed",
                        &[("job", job_id.to_string()), ("error", detail.clone())],
                    );
                    alerts_service::raise_alert(
                        &mut conn,
                        Domain::System.as_str(),
                        Severity::Warn.as_str(),
                        &message,
                        &alert_key,
                        "",
                        false,
                    )
                    .await?;
                }
            }
            Ok::<(), vitals_core::CoreError>(())
        }
        .await;
        match outcome {
            Ok(()) => conn.commit().await,
            Err(e) => {
                let _ = conn.rollback().await;
                Err(e)
            }
        }
    }
    .await;
    match result {
        Ok(()) if error.is_none() => mark_job_clean(job_id),
        Ok(()) => {}
        Err(e) => {
            // Alert bookkeeping must never break the tick that reported the failure.
            tracing::error!(job_id, error = %e, "Could not record outcome of scheduled job");
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobTickOutcome {
    Ran,
    LockBusy,
    Failed(String),
}

async fn run_spec_tick_inner(
    state: &Arc<AppState>,
    spec: &JobSpec,
    run: JobRunContext,
) -> JobTickOutcome {
    let runner = spec.runner.clone();
    let runner_state = state.clone();
    let language = if job_needs_locale(&spec.id) {
        match state.db.acquire().await {
            Ok(mut conn) => {
                vitals_settings::language_service::get_language(&mut conn, Some(&state.redis)).await
            }
            Err(_) => "en".to_string(),
        }
    } else {
        "en".to_string()
    };
    let heartbeat = spec.heartbeat;
    let job_id_for_hb = spec.id.clone();
    let redis_for_hb = state.redis.clone();
    let result = vitals_core::i18n::with_lang(language, async {
        with_scheduler_lock(Some(&state.redis), &spec.id, spec.lock_ttl, || async {
            // Stamp liveness only after acquiring the lock so a wedged job
            // cannot keep reporting a healthy heartbeat.
            if heartbeat {
                record_scheduler_heartbeat(&redis_for_hb, &job_id_for_hb).await;
            }
            (runner)(runner_state, run).await
        })
        .await
    })
    .await;
    match result {
        Err(error) => {
            // A Redis failure is not a busy lock: the job did not run and the
            // failure must surface (job_failed alert), never resolve it.
            tracing::error!(job_id = %spec.id, error = %error, "Scheduler lock failed");
            let detail = truncate_detail(&format!("scheduler lock error: {error}"));
            record_job_outcome(state, &spec.id, Some(detail.clone())).await;
            JobTickOutcome::Failed(detail)
        }
        Ok(None) => {
            // The job did not run; leave any existing failure alert active.
            JobTickOutcome::LockBusy
        }
        Ok(Some(Ok(()))) => {
            record_job_outcome(state, &spec.id, None).await;
            JobTickOutcome::Ran
        }
        Ok(Some(Err(error))) => {
            tracing::error!(job_id = %spec.id, error = %error, "Scheduled job failed");
            let detail = truncate_detail(&error);
            record_job_outcome(state, &spec.id, Some(detail.clone())).await;
            JobTickOutcome::Failed(detail)
        }
    }
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

async fn handle_joined_tick(
    state: &Arc<AppState>,
    job_id: &str,
    joined: Result<JobTickOutcome, JoinError>,
) -> JobTickOutcome {
    match joined {
        Ok(outcome) => outcome,
        Err(err) => {
            let detail = if err.is_panic() {
                format!("job panicked: {}", panic_payload_message(err.into_panic()))
            } else {
                "job task was cancelled".to_string()
            };
            let detail = truncate_detail(&detail);
            tracing::error!(job_id = %job_id, error = %detail, "Scheduled job panicked");
            record_job_outcome(state, job_id, Some(detail.clone())).await;
            JobTickOutcome::Failed(detail)
        }
    }
}

async fn run_spec_tick(
    state: &Arc<AppState>,
    spec: &JobSpec,
    run: JobRunContext,
) -> JobTickOutcome {
    let inner_state = state.clone();
    let inner_spec = spec.clone();
    let job_id = spec.id.clone();
    let joined =
        tokio::spawn(async move { run_spec_tick_inner(&inner_state, &inner_spec, run).await })
            .await;
    handle_joined_tick(state, &job_id, joined).await
}

/// Execute one tick of a registered job (or the keepalive heartbeat) without
/// starting the timer loop. Mirrors `_make_runner`: heartbeat first, lock,
/// outcome alert; runner errors/panics are recorded as alerts and returned here
/// for tests but never propagate out of the scheduler loop.
pub async fn run_job_once(state: &Arc<AppState>, job_id: &str) -> Result<JobTickOutcome, String> {
    let timezone = state.config().timezone;
    run_job_once_at(state, job_id, Timestamp::now(), &timezone).await
}

/// Run one tick as if it fired at `fire_time` in `timezone`. Used for misfire
/// tests and by jobs that need the scheduled local date rather than wall-clock
/// "today".
pub async fn run_job_once_at(
    state: &Arc<AppState>,
    job_id: &str,
    fire_time: Timestamp,
    timezone: &str,
) -> Result<JobTickOutcome, String> {
    if job_id == KEEPALIVE_JOB_ID {
        record_scheduler_heartbeat(&state.redis, KEEPALIVE_JOB_ID).await;
        return Ok(JobTickOutcome::Ran);
    }
    let spec = get_job(job_id).ok_or_else(|| format!("unknown scheduler job: {job_id}"))?;
    let run = JobRunContext::at(fire_time, timezone);
    Ok(run_spec_tick(state, &spec, run).await)
}

// ── Engine loop ──────────────────────────────────────────────────────────────

struct ScheduleEntry {
    id: String,
    spec: Option<JobSpec>,
    tz: TimeZone,
    cron: Option<Cron>,
    interval: Option<SignedDuration>,
    next_fire: Timestamp,
}

impl ScheduleEntry {
    /// APScheduler coalesces first, then applies the grace period to the last
    /// missed fire. Preserve the phase of intervals even after a late wakeup.
    fn take_due(&mut self, now: Timestamp) -> Option<JobRunContext> {
        if now < self.next_fire {
            return None;
        }
        let mut fire_time = self.next_fire;
        if let Some(interval) = self.interval {
            let late = (now - fire_time).as_millis();
            let period = interval.as_millis();
            let shift_ms = i64::try_from(late - late % period).unwrap_or(i64::MAX);
            fire_time += SignedDuration::from_millis(shift_ms);
            self.next_fire = fire_time + interval;
        } else {
            let next = self.next_after(fire_time);
            if next.is_some_and(|at| at <= now) {
                let cron = self.cron.as_ref()?;
                if let Ok(last) =
                    cron.find_previous_occurrence(&now.to_zoned_datetime(self.tz.clone()), true)
                {
                    fire_time = last.timestamp();
                }
                self.next_fire = self
                    .next_after(now)
                    .unwrap_or_else(|| now + SignedDuration::from_hours(24));
            } else {
                self.next_fire = next.unwrap_or_else(|| now + SignedDuration::from_hours(24));
            }
        }
        let grace = SignedDuration::from_secs(JOB_DEFAULTS_MISFIRE_GRACE_TIME as i64);
        (now - fire_time <= grace).then(|| JobRunContext {
            fire_time,
            local_date: fire_time.to_zoned_datetime(self.tz.clone()).date(),
        })
    }

    fn next_after(&self, now: Timestamp) -> Option<Timestamp> {
        if let Some(interval) = self.interval {
            return Some(now + interval);
        }
        let cron = self.cron.as_ref()?;
        let local_now = now.to_zoned_datetime(self.tz.clone());
        cron.find_next_occurrence(&local_now, false)
            .ok()
            .map(|next| next.timestamp())
    }
}

fn build_schedules(timezone: &str) -> BTreeMap<String, ScheduleEntry> {
    let tz = parse_timezone(timezone);
    let now = Timestamp::now();
    let mut entries = BTreeMap::new();

    // Always-on keepalive — not in the registry, no lock, fixed 120s budget.
    entries.insert(
        KEEPALIVE_JOB_ID.to_string(),
        ScheduleEntry {
            id: KEEPALIVE_JOB_ID.to_string(),
            spec: None,
            tz: tz.clone(),
            cron: None,
            interval: Some(SignedDuration::from_secs(KEEPALIVE_INTERVAL_SECONDS)),
            next_fire: now + SignedDuration::from_secs(KEEPALIVE_INTERVAL_SECONDS),
        },
    );

    for spec in registry_snapshot() {
        if spec.id == KEEPALIVE_JOB_ID {
            continue;
        }
        let (cron, interval) = match spec.trigger {
            TriggerKind::Cron => match parse_cron(&spec.trigger_kwargs) {
                Ok(cron) => (Some(cron), None),
                Err(error) => {
                    tracing::error!(job_id = %spec.id, error = %error, "Skipping job with invalid cron trigger");
                    continue;
                }
            },
            TriggerKind::Interval => match interval_duration(&spec.trigger_kwargs) {
                Some(interval) => (None, Some(interval)),
                None => {
                    tracing::error!(job_id = %spec.id, "Skipping job with invalid interval trigger");
                    continue;
                }
            },
        };
        let mut entry = ScheduleEntry {
            id: spec.id.clone(),
            spec: Some(spec),
            tz: tz.clone(),
            cron,
            interval,
            next_fire: now,
        };
        match entry.next_after(now) {
            Some(next) => {
                entry.next_fire = next;
                entries.insert(entry.id.clone(), entry);
            }
            None => {
                tracing::error!(job_id = %entry.id, "Skipping job whose schedule has no upcoming fire");
            }
        }
    }
    entries
}

struct EngineShared {
    state: Arc<AppState>,
    timezone: RwLock<String>,
    generation: AtomicU64,
    reload_tx: watch::Sender<u64>,
    shutdown_tx: watch::Sender<bool>,
    reload_lock: tokio::sync::Mutex<()>,
}

pub struct SchedulerEngine {
    shared: Arc<EngineShared>,
    handle: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl SchedulerEngine {
    /// Signal the scheduler loop to stop and wait up to `timeout` for in-flight
    /// job tasks to drain before aborting any remaining tasks.
    pub async fn shutdown(&self, timeout: StdDuration) {
        let _ = self.shared.shutdown_tx.send(true);
        let handle = self.handle.lock().await.take();
        if let Some(handle) = handle {
            if tokio::time::timeout(timeout, handle).await.is_err() {
                tracing::warn!(
                    timeout_ms = timeout.as_millis() as u64,
                    "Scheduler shutdown timed out while draining running jobs"
                );
            }
        }
    }
}

impl Drop for SchedulerEngine {
    fn drop(&mut self) {
        let _ = self.shared.shutdown_tx.send(true);
    }
}

#[async_trait::async_trait]
impl SchedulerReload for SchedulerEngine {
    async fn reload(&self) -> Result<(), String> {
        let _guard = self.shared.reload_lock.lock().await;
        let mut conn = self
            .shared
            .state
            .db
            .acquire()
            .await
            .map_err(|e| e.to_string())?;
        let prefs = vitals_settings::prefs::get_prefs(&mut conn)
            .await
            .map_err(|e| e.to_string())?;
        drop(conn);

        crate::jobs::register_all_jobs(Some(&prefs));
        seed_heartbeats(&self.shared.state.redis).await;

        let timezone = self.shared.state.config().timezone;
        {
            let mut guard = self
                .shared
                .timezone
                .write()
                .map_err(|_| "scheduler timezone lock poisoned".to_string())?;
            *guard = timezone;
        }
        let generation = self.shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.shared
            .reload_tx
            .send(generation)
            .map_err(|_| "scheduler loop is not running".to_string())?;
        Ok(())
    }
}

async fn run_engine(
    shared: Arc<EngineShared>,
    mut reload_rx: watch::Receiver<u64>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut schedules = build_schedules(&read_timezone(&shared));
    let mut jobs_in_flight: JoinSet<(String, JobTickOutcome)> = JoinSet::new();

    loop {
        while let Some(joined) = jobs_in_flight.try_join_next() {
            if let Err(err) = joined {
                let detail = if err.is_panic() {
                    format!("job panicked: {}", panic_payload_message(err.into_panic()))
                } else {
                    "job task was cancelled".to_string()
                };
                tracing::error!(error = %detail, "Scheduled job task ended abnormally");
            }
        }
        if *shutdown_rx.borrow() {
            break;
        }
        let now = Timestamp::now();
        let next_wake = schedules.values().map(|entry| entry.next_fire).min();
        let sleep_ms = match next_wake {
            Some(next) => {
                let delta = (next - now).as_millis();
                if delta <= 0 {
                    0
                } else {
                    u64::try_from(delta).unwrap_or(u64::MAX)
                }
            }
            None => 60_000,
        };

        tokio::select! {
            _ = tokio::time::sleep(StdDuration::from_millis(sleep_ms)) => {}
            Some(joined) = jobs_in_flight.join_next(), if !jobs_in_flight.is_empty() => {
                if let Err(err) = joined {
                    let detail = if err.is_panic() {
                        format!("job panicked: {}", panic_payload_message(err.into_panic()))
                    } else {
                        "job task was cancelled".to_string()
                    };
                    tracing::error!(error = %detail, "Scheduled job task ended abnormally");
                }
                continue;
            }
            changed = reload_rx.changed() => {
                if changed.is_err() {
                    // Handle dropped; treat as shutdown request.
                    break;
                }
                schedules = build_schedules(&read_timezone(&shared));
                continue;
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
        }

        let now = Timestamp::now();
        for entry in schedules.values_mut() {
            let Some(run) = entry.take_due(now) else {
                continue;
            };
            match entry.spec.clone() {
                Some(spec) => {
                    let state = shared.state.clone();
                    let job_id = spec.id.clone();
                    // Single spawn per tick; JoinSet catches panics and drains on shutdown.
                    jobs_in_flight.spawn(async move {
                        let outcome = run_spec_tick_inner(&state, &spec, run).await;
                        (job_id, outcome)
                    });
                }
                None => {
                    let state = shared.state.clone();
                    jobs_in_flight.spawn(async move {
                        record_scheduler_heartbeat(&state.redis, KEEPALIVE_JOB_ID).await;
                        (KEEPALIVE_JOB_ID.to_string(), JobTickOutcome::Ran)
                    });
                }
            }
        }
    }

    if !jobs_in_flight.is_empty() {
        let drain = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
            while let Some(joined) = jobs_in_flight.join_next().await {
                if let Err(err) = joined {
                    tracing::error!(error = %err, "Scheduled job ended abnormally during shutdown");
                }
            }
        })
        .await;
        if drain.is_err() {
            tracing::warn!(
                remaining = jobs_in_flight.len(),
                "Aborting unfinished scheduled jobs after shutdown drain timeout"
            );
            jobs_in_flight.abort_all();
        }
    }
}

fn read_timezone(shared: &EngineShared) -> String {
    shared
        .timezone
        .read()
        .map(|guard| guard.clone())
        .unwrap_or_else(|_| vitals_core::config::DEFAULT_TIMEZONE.to_string())
}

/// Load proactive prefs, register every module job, seed heartbeats, spawn the
/// scheduler loop and return a reload hook that rebuilds the registry/schedule
/// when settings (or timezone) change.
pub async fn start(state: Arc<AppState>) -> Result<Arc<dyn SchedulerReload>, String> {
    let mut conn = state.db.acquire().await.map_err(|e| e.to_string())?;
    let prefs = vitals_settings::prefs::get_prefs(&mut conn)
        .await
        .map_err(|e| e.to_string())?;
    drop(conn);

    crate::jobs::register_all_jobs(Some(&prefs));
    seed_heartbeats(&state.redis).await;

    let timezone = state.config().timezone;
    let (reload_tx, reload_rx) = watch::channel(0u64);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shared = Arc::new(EngineShared {
        state,
        timezone: RwLock::new(timezone),
        generation: AtomicU64::new(0),
        reload_tx,
        shutdown_tx,
        reload_lock: tokio::sync::Mutex::new(()),
    });
    let handle = tokio::spawn(run_engine(shared.clone(), reload_rx, shutdown_rx));
    let engine = Arc::new(SchedulerEngine {
        shared,
        handle: tokio::sync::Mutex::new(Some(handle)),
    });
    Ok(engine)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;
    use serde_json::json;

    fn utc_ts(s: &str) -> Timestamp {
        s.parse::<Timestamp>().expect("valid RFC3339 timestamp")
    }

    fn entry() -> ScheduleEntry {
        ScheduleEntry {
            id: "test".into(),
            spec: None,
            tz: TimeZone::UTC,
            cron: None,
            interval: Some(SignedDuration::from_mins(5)),
            next_fire: utc_ts("2026-01-05T11:00:00Z"),
        }
    }

    #[test]
    fn late_interval_runs_once_and_keeps_its_original_phase() {
        let mut job = entry();
        let start = job.next_fire;
        let now = start + SignedDuration::from_mins(127) + SignedDuration::from_millis(42);
        assert_eq!(
            job.take_due(now).unwrap().fire_time,
            start + SignedDuration::from_mins(125)
        );
        assert_eq!(job.next_fire, start + SignedDuration::from_mins(130));
        assert!(job.take_due(now).is_none());
        assert!(interval_duration(json!({"seconds": 0.00001}).as_object().unwrap()).is_none());
    }

    #[test]
    fn brief_uses_latest_hour_after_a_stall_and_skips_an_expired_window() {
        for (delay, expected) in [
            (125, Some(120)),
            (300, Some(300)),
            (360, Some(300)),
            (361, None),
        ] {
            let mut job = entry();
            job.interval = None;
            job.cron = Some(Cron::from_str("0 0 11-16 * * *").unwrap());
            let start = job.next_fire;
            let now = start + SignedDuration::from_mins(delay);
            assert_eq!(
                job.take_due(now).map(|run| run.fire_time),
                expected.map(|minutes| start + SignedDuration::from_mins(minutes))
            );
            let next = if delay < 300 {
                start + SignedDuration::from_hours(3)
            } else {
                start + SignedDuration::from_hours(24)
            };
            assert_eq!(job.next_fire, next);
            assert!(job.take_due(now).is_none());
        }
    }

    #[test]
    fn dst_spring_forward_gap_fixed_and_hourly_cron_jobs() {
        // Europe/Chisinau (tzdb 2026f: EET-2EEST,M3.5.0/3,M10.5.0/4) springs forward
        // on 2026-03-29 from 03:00 (+02:00) to 04:00 (+03:00) at 01:00Z.
        let tz = parse_timezone("Europe/Chisinau");

        // Fixed-time job at 03:30 local (inside the nonexistent gap hour) fires at the
        // first valid instant after the gap (04:00+03:00 = 01:00Z) and then next day 03:30+03:00.
        let before_gap = utc_ts("2026-03-29T00:30:00Z"); // 2026-03-29 02:30+02:00
        let mut fixed = ScheduleEntry {
            id: "gap_fixed".into(),
            spec: None,
            tz: tz.clone(),
            cron: Some(Cron::from_str("0 30 3 * * *").unwrap()),
            interval: None,
            next_fire: before_gap,
        };
        let first_after = fixed.next_after(before_gap).expect("next fire across gap");
        assert_eq!(first_after, utc_ts("2026-03-29T01:00:00Z"));
        fixed.next_fire = first_after;
        let run = fixed
            .take_due(utc_ts("2026-03-29T01:00:01Z"))
            .expect("due right after gap");
        assert_eq!(run.fire_time, utc_ts("2026-03-29T01:00:00Z"));
        assert_eq!(run.local_date, date(2026, 3, 29));
        // Next occurrence is 2026-03-30 03:30+03:00 = 2026-03-30T00:30:00Z.
        assert_eq!(fixed.next_fire, utc_ts("2026-03-30T00:30:00Z"));

        // Hourly job at :05 skips the nonexistent 03:05 and runs at 04:05+03:00 (1 real hour after 02:05+02:00).
        let at_0205 = utc_ts("2026-03-29T00:05:00Z"); // 2026-03-29 02:05+02:00
        let hourly = ScheduleEntry {
            id: "gap_hourly".into(),
            spec: None,
            tz,
            cron: Some(Cron::from_str("0 5 * * * *").unwrap()),
            interval: None,
            next_fire: at_0205,
        };
        let next_hourly = hourly.next_after(at_0205).expect("hourly across gap");
        assert_eq!(next_hourly, utc_ts("2026-03-29T01:05:00Z")); // 04:05+03:00
        assert_eq!((next_hourly - at_0205).as_secs(), 3600);
    }

    #[test]
    fn dst_fall_back_overlap_fixed_runs_once_and_hourly_runs_both_halves() {
        // Europe/Chisinau (tzdb 2026f) falls back on 2026-10-25 from 04:00 (+03:00) to 03:00 (+02:00) at 01:00Z.
        // Local 03:00..03:59 occurs twice:
        //   earlier (+03:00): 2026-10-25T00:00Z..00:59Z
        //   later   (+02:00): 2026-10-25T01:00Z..01:59Z
        let tz = parse_timezone("Europe/Chisinau");

        // Fixed-time job at 03:30 runs ONCE at the earlier (+03:00) occurrence, then next day 03:30+02:00.
        let before_overlap = utc_ts("2026-10-24T23:30:00Z"); // 2026-10-25 02:30+03:00
        let mut fixed = ScheduleEntry {
            id: "overlap_fixed".into(),
            spec: None,
            tz: tz.clone(),
            cron: Some(Cron::from_str("0 30 3 * * *").unwrap()),
            interval: None,
            next_fire: before_overlap,
        };
        let first = fixed.next_after(before_overlap).expect("earlier 03:30");
        assert_eq!(first, utc_ts("2026-10-25T00:30:00Z")); // 03:30+03:00
        fixed.next_fire = first;
        let run = fixed
            .take_due(utc_ts("2026-10-25T00:30:05Z"))
            .expect("due at earlier 03:30");
        assert_eq!(run.fire_time, utc_ts("2026-10-25T00:30:00Z"));
        assert_eq!(run.local_date, date(2026, 10, 25));
        // Must NOT fire again at 03:30+02:00 (2026-10-25T01:30:00Z); next is 2026-10-26 03:30+02:00.
        assert_eq!(fixed.next_fire, utc_ts("2026-10-26T01:30:00Z"));

        // Hourly job at :05 fires in BOTH halves of the repeated hour (1 real hour apart).
        let at_0205 = utc_ts("2026-10-24T23:05:00Z"); // 02:05+03:00
        let mut hourly = ScheduleEntry {
            id: "overlap_hourly".into(),
            spec: None,
            tz,
            cron: Some(Cron::from_str("0 5 * * * *").unwrap()),
            interval: None,
            next_fire: at_0205,
        };
        let earlier_0305 = hourly.next_after(at_0205).expect("earlier 03:05");
        assert_eq!(earlier_0305, utc_ts("2026-10-25T00:05:00Z")); // 03:05+03:00
        let later_0305 = hourly.next_after(earlier_0305).expect("later 03:05");
        assert_eq!(later_0305, utc_ts("2026-10-25T01:05:00Z")); // 03:05+02:00
        let at_0405 = hourly.next_after(later_0305).expect("04:05");
        assert_eq!(at_0405, utc_ts("2026-10-25T02:05:00Z")); // 04:05+02:00

        // Coalescing misfire that wakes up after the later 03:05 selects the later 03:05.
        hourly.next_fire = earlier_0305;
        let run = hourly
            .take_due(utc_ts("2026-10-25T01:10:00Z"))
            .expect("coalesced overlap run");
        assert_eq!(run.fire_time, later_0305);
        assert_eq!(run.local_date, date(2026, 10, 25));
        assert_eq!(hourly.next_fire, at_0405);
    }

    #[tokio::test]
    async fn reload_reports_error_when_scheduler_loop_is_gone() {
        let db = vitals_core::db::Db::connect_memory()
            .await
            .expect("memory db");
        vitals_core::migrate::migrate(&db).await.expect("migrate");
        let web = vitals_core::config::WebConfig {
            session_secret: "test-session-secret".to_string(),
            auth_username: "tester".to_string(),
            auth_password_hash: String::new(),
            session_ttl: 3600,
            cookie_secure: false,
            cookie_samesite: "lax".to_string(),
            mcp_client_id: "vitals-claude-connector".to_string(),
            mcp_client_secret: String::new(),
            mcp_redirect_hosts: Vec::new(),
            mcp_agent_token: String::new(),
            external_api_token: String::new(),
            public_origin: String::new(),
        };
        let state = AppState::new(
            db,
            vitals_runtime::RedisHandle::memory(),
            vitals_core::config::CoreConfig::defaults(),
            web,
        );
        let (reload_tx, reload_rx) = watch::channel(0u64);
        drop(reload_rx);
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let engine = SchedulerEngine {
            shared: Arc::new(EngineShared {
                state,
                timezone: RwLock::new("UTC".to_string()),
                generation: AtomicU64::new(0),
                reload_tx,
                shutdown_tx,
                reload_lock: tokio::sync::Mutex::new(()),
            }),
            handle: tokio::sync::Mutex::new(None),
        };
        let err = SchedulerReload::reload(&engine)
            .await
            .expect_err("reload with a dead engine loop must not report success");
        assert!(err.contains("not running"), "{err}");
    }
}
