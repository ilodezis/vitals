//! Per-module scheduled-job registration and job adapters.
//!
//! Mirrors `vitals/scheduler/jobs.py` exactly for ids, cron fields, interval
//! kwargs, lock TTLs, heartbeat flags and conditional registration (pulse off,
//! environment station/cubic, weekly digest).
//!
//! Each adapter calls the corresponding domain crate entrypoint and records
//! the same scheduler heartbeat/alert side effects as the Python job.

use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Map, Value};
use vitals_integrations::GarminClient;
use vitals_runtime::AppState;
use vitals_settings::prefs;

#[derive(Clone, PartialEq, Eq)]
struct GarminClientKey {
    email: String,
    password: String,
    token_dir: String,
    timezone: String,
}

type CachedGarminClient = Option<(GarminClientKey, Arc<GarminClient>)>;

fn shared_garmin_client(state: &AppState) -> Arc<GarminClient> {
    static CACHE: OnceLock<Mutex<CachedGarminClient>> = OnceLock::new();
    let config = state.config();
    let key = GarminClientKey {
        email: config.garmin_email.clone(),
        password: config.garmin_password.clone(),
        token_dir: config.garmin_token_dir.clone(),
        timezone: config.timezone.clone(),
    };
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((existing_key, client)) = guard.as_ref() {
        if *existing_key == key {
            return Arc::clone(client);
        }
    }
    let client = Arc::new(GarminClient::from_config(
        &config,
        Some(state.redis.clone()),
    ));
    *guard = Some((key, Arc::clone(&client)));
    client
}

use crate::scheduler::{job_runner, replace_jobs, JobRunContext, JobSpec, TriggerKind};

pub const BRIEF_WAIT_HOURS: i64 = 5;

/// `last_attempt_hour(brief_hour)` from `proactive/brief.py`.
pub fn last_attempt_hour(brief_hour: i64) -> i64 {
    (brief_hour + BRIEF_WAIT_HOURS).min(23)
}

fn kwargs(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn setting_i64(settings: &Value, key: &str, default: i64) -> i64 {
    settings
        .get(key)
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|f| f.trunc() as i64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        })
        .unwrap_or(default)
}

fn setting_bool(settings: &Value, key: &str, default: bool) -> bool {
    match settings.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(default),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" | "" => false,
            _ => default,
        },
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Null) | None => default,
    }
}

fn time_parts(settings: &Value, key: &str, default: &str) -> (u32, u32) {
    settings
        .get(key)
        .and_then(|v| v.as_str())
        .and_then(prefs::hhmm)
        .or_else(|| prefs::hhmm(default))
        .unwrap_or((0, 0))
}

/// Mirrors `CoreConfig.env_station_url` (`VITALS_ENV_STATION_URL`, trimmed).
pub fn env_station_url() -> String {
    vitals_environment::config::station_url()
}

/// Mirrors `CoreConfig.env_poll_seconds` (clamped 5..=60).
pub fn env_poll_seconds() -> i64 {
    vitals_environment::config::poll_seconds()
}

/// Mirrors `CoreConfig.env_cubic_url` (`VITALS_ENV_CUBIC_URL` fallback `VITALS_CUBIC_URL`).
pub fn env_cubic_url() -> String {
    vitals_environment::config::cubic_url()
}

/// Mirrors `CoreConfig.env_cubic_interval_seconds` (clamped 10..=300).
pub fn env_cubic_interval_seconds() -> i64 {
    vitals_environment::config::cubic_interval_seconds()
}

fn build_builtin(
    job_id: &str,
    trigger: TriggerKind,
    trigger_kwargs: Map<String, Value>,
    lock_ttl: u64,
    heartbeat: bool,
) -> JobSpec {
    let id_for_runner = job_id.to_string();
    let runner = job_runner(move |state, run| {
        let job_id = id_for_runner.clone();
        async move { run_builtin(&job_id, state, run).await }
    });
    JobSpec {
        id: job_id.to_string(),
        trigger,
        trigger_kwargs,
        lock_ttl,
        heartbeat,
        runner,
    }
}

/// Register every module's scheduled jobs from `settings` (`None` → defaults).
/// Builds the full table locally and swaps it atomically so concurrent health
/// checks never observe an empty or half-populated registry.
pub fn register_all_jobs(settings: Option<&Value>) {
    let sanitized = prefs::sanitize(settings.cloned().unwrap_or(Value::Null));
    let mut specs = Vec::with_capacity(20);

    // GLP-1 plateau check — daily 06:00 local.
    specs.push(build_builtin(
        "glp1_plateau",
        TriggerKind::Cron,
        kwargs(json!({"hour": 6, "minute": 0})),
        300,
        true,
    ));

    // HRT reminders — daily 07:00 local.
    specs.push(build_builtin(
        "hrt_reminders",
        TriggerKind::Cron,
        kwargs(json!({"hour": 7, "minute": 0})),
        300,
        true,
    ));

    // Nutrition day-end check — daily 23:00 local.
    specs.push(build_builtin(
        "nutrition_day_end",
        TriggerKind::Cron,
        kwargs(json!({"hour": 23, "minute": 0})),
        300,
        true,
    ));

    // Raw-payload sweep — nightly 03:30 local.
    specs.push(build_builtin(
        "raw_payload_sweep",
        TriggerKind::Cron,
        kwargs(json!({"hour": 3, "minute": 30})),
        300,
        true,
    ));

    // Doctor-report cleanup — nightly 04:00 local.
    specs.push(build_builtin(
        "share_purge",
        TriggerKind::Cron,
        kwargs(json!({"hour": 4, "minute": 0})),
        300,
        true,
    ));

    // Hevy sync — every 6h on the clock at :30.
    specs.push(build_builtin(
        "hevy_sync",
        TriggerKind::Cron,
        kwargs(json!({"hour": "*/6", "minute": 30})),
        300,
        true,
    ));

    // Garmin poll — every N hours on the clock at :00 (clamped to valid cron step).
    let sync_hours = setting_i64(&sanitized, "garmin_sync_hours", 6).clamp(1, 23);
    specs.push(build_builtin(
        "garmin_sync",
        TriggerKind::Cron,
        kwargs(json!({"hour": format!("*/{sync_hours}"), "minute": 0})),
        vitals_garmin::garmin_service::PULL_LOCK_TTL,
        true,
    ));

    // Outbound weight export — interval, lock TTL = OPERATION_LOCK_TTL_SECONDS.
    let export_minutes = setting_i64(&sanitized, "garmin_weight_export_minutes", 15).max(1);
    specs.push(build_builtin(
        "garmin_weight_export",
        TriggerKind::Interval,
        kwargs(json!({"minutes": export_minutes})),
        vitals_garmin::garmin_weight_service::OPERATION_LOCK_TTL_SECONDS,
        true,
    ));

    // Morning brief — hourly range from brief_time until last attempt hour.
    let (brief_hour, brief_minute) =
        time_parts(&sanitized, "brief_time", prefs::DEFAULT_BRIEF_TIME);
    specs.push(build_builtin(
        "daily_brief",
        TriggerKind::Cron,
        kwargs(json!({
            "hour": format!("{brief_hour}-{}", last_attempt_hour(brief_hour as i64)),
            "minute": brief_minute,
        })),
        900,
        true,
    ));

    // Evening block — hhmm(evening_time), default 23:45.
    let (evening_hour, evening_minute) =
        time_parts(&sanitized, "evening_time", prefs::DEFAULT_EVENING_TIME);
    specs.push(build_builtin(
        "evening_block",
        TriggerKind::Cron,
        kwargs(json!({"hour": evening_hour, "minute": evening_minute})),
        300,
        true,
    ));

    // Skincare checklist — morning/evening times from settings.
    let (sk_morning_hour, sk_morning_minute) = time_parts(
        &sanitized,
        "skincare_morning_time",
        prefs::DEFAULT_SKINCARE_MORNING_TIME,
    );
    specs.push(build_builtin(
        "skincare_morning",
        TriggerKind::Cron,
        kwargs(json!({"hour": sk_morning_hour, "minute": sk_morning_minute})),
        300,
        true,
    ));
    let (sk_evening_hour, sk_evening_minute) = time_parts(
        &sanitized,
        "skincare_evening_time",
        prefs::DEFAULT_SKINCARE_EVENING_TIME,
    );
    specs.push(build_builtin(
        "skincare_evening",
        TriggerKind::Cron,
        kwargs(json!({"hour": sk_evening_hour, "minute": sk_evening_minute})),
        300,
        true,
    ));

    // Garmin light pulse — only when pulse_seconds is positive (0 disables).
    let pulse_seconds = setting_i64(&sanitized, "pulse_seconds", 900);
    if pulse_seconds > 0 {
        specs.push(build_builtin(
            "garmin_pulse",
            TriggerKind::Interval,
            kwargs(json!({"seconds": pulse_seconds})),
            vitals_garmin::garmin_service::PULL_LOCK_TTL,
            false,
        ));
    }

    // Nudges — hourly at :05.
    specs.push(build_builtin(
        "nudges",
        TriggerKind::Cron,
        kwargs(json!({"minute": 5})),
        300,
        true,
    ));

    // Reminders about plan steps, each at the time set on the step.
    specs.push(build_builtin(
        "plan_steps",
        TriggerKind::Cron,
        kwargs(json!({"minute": "*/15"})),
        300,
        true,
    ));

    // Environment station jobs — registered only when station URL configured.
    if !env_station_url().is_empty() {
        let poll_seconds = env_poll_seconds();
        specs.push(build_builtin(
            "environment_poll",
            TriggerKind::Interval,
            kwargs(json!({"seconds": poll_seconds})),
            30,
            true,
        ));
        specs.push(build_builtin(
            "environment_rollup",
            TriggerKind::Interval,
            kwargs(json!({"minutes": 5})),
            240,
            true,
        ));
        specs.push(build_builtin(
            "environment_alerts",
            TriggerKind::Interval,
            kwargs(json!({"seconds": 30})),
            60,
            true,
        ));
    }

    // HelloCubic broadcast — only when cubic URL configured.
    if !env_cubic_url().is_empty() {
        let cubic_seconds = env_cubic_interval_seconds();
        specs.push(build_builtin(
            "environment_cubic",
            TriggerKind::Interval,
            kwargs(json!({"seconds": cubic_seconds})),
            60,
            true,
        ));
    }

    // Weekly AI digest — Mondays 08:00 local, only when enabled.
    // Read from raw `settings` so string "false"/"0" is not coerced to true by
    // prefs::sanitize's truthiness check.
    let weekly_digest_raw = settings.unwrap_or(&sanitized);
    if setting_bool(weekly_digest_raw, "weekly_digest_enabled", false) {
        specs.push(build_builtin(
            "weekly_digest",
            TriggerKind::Cron,
            kwargs(json!({"day_of_week": "mon", "hour": 8, "minute": 0})),
            300,
            true,
        ));
    }

    replace_jobs(specs);
}

// ── Built-in job adapter dispatch ────────────────────────────────────────────

pub async fn run_builtin(
    job_id: &str,
    state: Arc<AppState>,
    run: JobRunContext,
) -> Result<(), String> {
    match job_id {
        "glp1_plateau" => vitals_therapy::glp1_service::plateau_job_db(&state.db)
            .await
            .map_err(|e| e.to_string()),
        "hrt_reminders" => vitals_therapy::hrt_reminders::reminders_job_db(&state.db)
            .await
            .map_err(|e| e.to_string()),
        "nutrition_day_end" => vitals_fitness::nutrition_service::day_end_job_on(
            &state.db,
            Some(&state.redis),
            Some(run.local_date),
        )
        .await
        .map(|_| ())
        .map_err(|e| e.to_string()),
        "raw_payload_sweep" => raw_payload_sweep(&state).await,
        "share_purge" => share_purge(&state).await,
        "hevy_sync" => vitals_fitness::hevy_service::sync_job(&state.db, Some(&state.redis))
            .await
            .map(|_| ())
            .map_err(|e| e.to_string()),
        "garmin_sync" => garmin_sync(&state).await,
        "garmin_weight_export" => garmin_weight_export(&state).await,
        "garmin_pulse" => garmin_pulse(&state).await,
        "daily_brief" => vitals_proactive::brief::brief_job(&state.db, Some(&state.redis))
            .await
            .map_err(|e| e.to_string()),
        "evening_block" => vitals_proactive::day_plan::evening_job_on(
            &state.db,
            Some(&state.redis),
            Some(run.local_date),
        )
        .await
        .map_err(|e| e.to_string()),
        "skincare_morning" => {
            vitals_proactive::skincare::morning_job(&state.db, Some(&state.redis))
                .await
                .map_err(|e| e.to_string())
        }
        "skincare_evening" => {
            vitals_proactive::skincare::evening_job(&state.db, Some(&state.redis))
                .await
                .map_err(|e| e.to_string())
        }
        "nudges" => vitals_proactive::nudges::nudges_job(&state.db, Some(&state.redis))
            .await
            .map_err(|e| e.to_string()),
        "plan_steps" => vitals_proactive::plan_steps::remind_job(&state.db)
            .await
            .map_err(|e| e.to_string()),
        "weekly_digest" => weekly_digest(&state).await,
        "environment_poll" => environment_poll(&state).await,
        "environment_rollup" => environment_rollup(&state).await,
        "environment_alerts" => environment_alerts(&state).await,
        "environment_cubic" => environment_cubic(&state).await,
        other => Err(format!("unknown scheduler job: {other}")),
    }
}

// ── Implemented adapters ─────────────────────────────────────────────────────

async fn raw_payload_sweep(state: &Arc<AppState>) -> Result<(), String> {
    let mut errors = Vec::new();
    for domain in ["garmin", "hevy"] {
        if let Err(err) = sweep_domain(state, domain).await {
            errors.push(format!("{domain}: {err}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("raw payload sweep failed ({})", errors.join("; ")))
    }
}

async fn sweep_domain(state: &Arc<AppState>, domain: &str) -> Result<(), String> {
    let result: Result<usize, vitals_core::CoreError> = async {
        let mut conn = state.db.acquire().await?;
        conn.begin().await?;
        let sweep_result = if domain == "garmin" {
            vitals_garmin::garmin_service::reparse_pending_default(&mut conn).await
        } else {
            vitals_fitness::hevy_service::reparse_pending_default(&mut conn).await
        };
        match sweep_result {
            Ok(count) => {
                conn.commit().await?;
                Ok(count)
            }
            Err(error) => {
                let _ = conn.rollback().await;
                Err(error)
            }
        }
    }
    .await;
    match result {
        Ok(_) => Ok(()),
        Err(error) => {
            tracing::warn!(domain, error = %error, "raw payload sweep failed for domain");
            Err(error.to_string())
        }
    }
}

async fn share_purge(state: &Arc<AppState>) -> Result<(), String> {
    // Call the platform service's DB entrypoint directly under our own
    // transaction (its purge_job wrapper commits without opening one).
    let mut conn = state.db.acquire().await.map_err(|e| e.to_string())?;
    conn.begin().await.map_err(|e| e.to_string())?;
    match vitals_platform::share_service::purge_expired(&mut conn, None).await {
        Ok(purged) => {
            conn.commit().await.map_err(|e| e.to_string())?;
            if purged > 0 {
                tracing::info!(
                    count = purged,
                    "shared reports: cleared expired snapshot(s)"
                );
            }
            Ok(())
        }
        Err(error) => {
            let _ = conn.rollback().await;
            Err(error.to_string())
        }
    }
}

async fn garmin_sync(state: &Arc<AppState>) -> Result<(), String> {
    let client = shared_garmin_client(state);
    vitals_garmin::garmin_service::sync_job(&state.db, Some(&state.redis), client.as_ref(), 2)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

async fn garmin_weight_export(state: &Arc<AppState>) -> Result<(), String> {
    let state_for_client = Arc::clone(state);
    let redis = Some(state.redis.clone());
    vitals_garmin::garmin_weight_service::export_job_with_factory(
        &state.db,
        redis.as_ref(),
        move || {
            Box::new(GarminClient::clone(&shared_garmin_client(
                &state_for_client,
            )))
        },
    )
    .await
    .map_err(|e| e.to_string())
}

async fn garmin_pulse(state: &Arc<AppState>) -> Result<(), String> {
    let client = shared_garmin_client(state);
    vitals_garmin::garmin_service::pulse_job(&state.db, Some(&state.redis), client.as_ref())
        .await
        .map_err(|e| e.to_string())
}

// ── Proactive / platform job adapters ────────────────────────────────────────

async fn weekly_digest(state: &Arc<AppState>) -> Result<(), String> {
    vitals_proactive::digest_service::digest_job(&state.db, Some(&state.redis))
        .await
        .map_err(|e| e.to_string())
}

async fn environment_poll(state: &Arc<AppState>) -> Result<(), String> {
    vitals_environment::ingest::environment_poll_job(state)
        .await
        .map_err(|e| e.to_string())
}

async fn environment_rollup(state: &Arc<AppState>) -> Result<(), String> {
    vitals_environment::rollup::environment_rollup_job(state)
        .await
        .map_err(|e| e.to_string())
}

async fn environment_alerts(state: &Arc<AppState>) -> Result<(), String> {
    vitals_environment::alerts::environment_alerts_job(state)
        .await
        .map_err(|e| e.to_string())
}

async fn environment_cubic(state: &Arc<AppState>) -> Result<(), String> {
    vitals_environment::cubic::environment_cubic_job(state)
        .await
        .map_err(|e| e.to_string())
}
